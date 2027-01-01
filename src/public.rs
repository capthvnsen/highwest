//! The paths strangers and providers reach without signing in: website forms (`/f/<key>`),
//! unsubscribe links (`/u/<token>`), website visits (`/visit`), provider and workflow webhooks (`/h/<key>`), call posts (`/c/<key>`) and the booking pages
//! (`/b/<key>`, `/b/m/<token>`, drawn by `booking_ui`), safe with nothing in front of HighWest (contract/platform-calls.md). Nothing here reads a cookie or a person's
//! statement, and the secret in a path never reaches a log or a page. What a request does is
//! `inbox::apply`.

use crate::auth::Need;
use crate::flowhook;
use crate::google::Seen;
use crate::inbox::{self, Class, Hooks, Item};
use crate::openrouter::ModelError;
use crate::{AppState, now_ms};
use axum::Json;
use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hyper::body::Frame;
use maud::{DOCTYPE, Markup, PreEscaped, html};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, watch};

/// Requests a minute from one visitor, and to one form or provider connection. Signed webhooks
/// have neither: a provider sends everyone's from the same few addresses, and not every provider
/// sends a refused one again. `HOOK_EACH` holds only posts without a good signature.
const FORM_VISITOR: u32 = 30;
const FORM_EACH: u32 = 600;
const LINK_VISITOR: u32 = 300;
const HOOK_EACH: u32 = 600;
/// Booking pages one visitor opens a minute, and posts an hour.
const BOOK_VIEWS: u32 = 60;
const BOOK_POSTS: u32 = 10;
/// Requests a minute from one visitor that name no webhook key or unsubscribe token HighWest
/// knows: past that, no more of them are looked up.
const MISSES: u32 = 20;
/// OAuth discovery a visitor may ask for a minute, and registration or token posts a minute.
const OAUTH_LOOKUPS: u32 = 60;
const OAUTH_POSTS: u32 = 30;
/// Registration and token posts being applied at once.
const OAUTH_IN_FLIGHT: usize = 8;
/// Public-path database jobs waiting at once, apart from unsubscribes by links HighWest issued,
/// which are always taken.
const WAITING: usize = 256;
/// Connections one address may hold open.
const OPEN_EACH: u32 = 64;
/// Connections held open in all, where the process's own limit on open files cannot be read.
const OPEN_MOST: usize = 768;
/// Form posts, and apart from them booking pages, being applied at once, and webhooks being read
/// or applied. Unsubscribes take no place in either.
const IN_FLIGHT: usize = 50;
/// How long a body may take to arrive.
const BODY_WITHIN: Duration = Duration::from_secs(10);
/// An email with its files, as its provider posts it: the most read, which is 35 MB of files in
/// base64 with room to spare, the most held once the files are let go, and how long it may take.
/// One larger than an ordinary webhook is read at a time: HighWest runs in 64 MB of memory.
const MAIL_MOST: usize = 60 * 1024 * 1024;
const MAIL_HELD: usize = 4 * 1024 * 1024;
const MAIL_WITHIN: Duration = Duration::from_secs(25);
/// How long a post to a workflow's address waits for one of its places.
const PLACE_WITHIN: Duration = Duration::from_secs(5);
/// The most visitors counted in one minute, so counting them cannot grow memory without end.
const VISITORS_MOST: usize = 100_000;
/// The only headers a check reads. Cookies and identity headers go no further than here.
const HEADERS: [&str; 5] = [
    "content-type",
    "authorization",
    "x-twilio-signature",
    "telnyx-signature-ed25519",
    "telnyx-timestamp",
];

/// How often each key was seen in this window of `SECS` seconds.
// shortcut: one window for everyone, held in memory, so twice the limit fits across its edge and
// a restart forgets; a sliding window if that ever matters.
#[derive(Default)]
struct Counts<const SECS: u64 = 60>(Mutex<(Option<Instant>, HashMap<String, u32>)>);

impl<const SECS: u64> Counts<SECS> {
    /// Counts one more for `key` unless it already had `most`.
    fn take(&self, key: String, most: u32) -> bool {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (since, seen) = &mut *held;
        if since.is_none_or(|s| s.elapsed() >= Duration::from_secs(SECS)) {
            *since = Some(Instant::now());
            seen.clear();
        }
        // Past the ceiling a new visitor goes uncounted; the form's own limit still holds.
        if seen.len() >= VISITORS_MOST && !seen.contains_key(&key) {
            return true;
        }
        let n = seen.entry(key).or_insert(0);
        let room = *n < most;
        if room {
            *n += 1;
        }
        room
    }

    fn has(&self, key: &str) -> bool {
        let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let current = held
            .0
            .is_some_and(|s| s.elapsed() < Duration::from_secs(SECS));
        current && held.1.contains_key(key)
    }

    fn give_back(&self, key: &str) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = held.1.get_mut(key) {
            *n = n.saturating_sub(1);
        }
    }
}

const HOUR: Duration = Duration::from_secs(3600);

/// When each visitor posted a booking, by visitor.
type PostTimes = HashMap<String, Vec<Instant>>;

/// The booking posts of the hour just past (and when they were last cleared out), so the limit
/// never resets for everyone at once.
#[derive(Default)]
struct Hourly(Mutex<(Option<Instant>, PostTimes)>);

impl Hourly {
    /// Counts one more for `key` at `now` unless the past hour already holds `most`.
    fn take(&self, key: String, most: u32, now: Instant) -> bool {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (cleared, seen) = &mut *held;
        let recent = |at: &Instant| now.duration_since(*at) < HOUR;
        if cleared.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(60)) {
            *cleared = Some(now);
            seen.retain(|_, posts| posts.last().is_some_and(recent));
        }
        // Past the ceiling a new visitor goes uncounted, as in `Counts`.
        if seen.len() >= VISITORS_MOST && !seen.contains_key(&key) {
            return true;
        }
        let posts = seen.entry(key).or_default();
        posts.retain(recent);
        let room = posts.len() < most as usize;
        if room {
            posts.push(now);
        }
        room
    }
}

/// The unsubscribe tokens, webhook keys and booking links HighWest issued, held in memory so a
/// real one is told from a stranger's guess without the database. It grows only by what HighWest
/// issues.
#[derive(Default)]
pub struct Known(RwLock<HashSet<(Class, String)>>);

impl Known {
    /// Adds everything the database holds.
    pub fn load(&self, c: &Connection) -> rusqlite::Result<()> {
        let mut st = c.prepare(
            "SELECT 0, token FROM unsubscribe_tokens
             UNION ALL SELECT 1, key FROM connections WHERE state != 'removed'
             UNION ALL SELECT 5, key FROM connections WHERE state != 'removed' AND channel = 'text'
             UNION ALL SELECT 2, key FROM workflow_hooks
             UNION ALL SELECT 3, key FROM booking_types
             UNION ALL SELECT 4, token FROM bookings WHERE token IS NOT NULL",
        )?;
        let rows = st.query_map([], |r| {
            let class = match r.get::<_, i64>(0)? {
                0 => Class::Unsubscribe,
                1 => Class::Hook,
                5 => Class::Call,
                2 => Class::Flow,
                3 => Class::Booking,
                _ => Class::Manage,
            };
            Ok((class, r.get(1)?))
        })?;
        let all = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(all);
        Ok(())
    }

    fn holds(&self, class: Class, key: &str) -> bool {
        let held = self.0.read().unwrap_or_else(PoisonError::into_inner);
        held.contains(&(class, key.to_owned()))
    }

    pub(crate) fn set(&self, class: Class, key: &str, real: bool) {
        let mut held = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if real {
            held.insert((class, key.to_owned()));
        } else {
            held.remove(&(class, key.to_owned()));
        }
    }
}

/// The proxies in front of HighWest (`HW_TRUSTED_PROXY`): addresses and ranges, comma separated.
/// Only a connection from one of them has its `x-forwarded-for` read.
#[derive(Default)]
pub struct Proxies(Vec<(u128, u32)>);

/// IPv4 as its IPv6-mapped form, so one comparison serves both.
fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(a) => u128::from(a.to_ipv6_mapped()),
        IpAddr::V6(a) => u128::from(a),
    }
}

impl Proxies {
    /// None when an entry is neither an address nor `address/length`.
    pub fn parse(list: &str) -> Option<Proxies> {
        let entries = list.split(',').map(str::trim).filter(|e| !e.is_empty());
        let ranges = entries.map(|e| {
            let (address, length) = match e.split_once('/') {
                Some((a, l)) => (a, Some(l)),
                None => (e, None),
            };
            let address: IpAddr = address.parse().ok()?;
            let width = if address.is_ipv4() { 32 } else { 128 };
            let length: u32 = match length {
                Some(l) => l.parse().ok().filter(|l| *l <= width)?,
                None => width,
            };
            Some((bits(address), length + 128 - width))
        });
        ranges.collect::<Option<_>>().map(Proxies)
    }

    pub fn trusts(&self, ip: IpAddr) -> bool {
        let ip = bits(ip);
        self.0
            .iter()
            .any(|&(net, length)| (ip ^ net).checked_shr(128 - length).unwrap_or(0) == 0)
    }

    /// The visitor's address: `peer`, unless it is a trusted proxy. Then the right-most address
    /// in `x-forwarded-for` that is not one, which is the last a stranger could not write.
    fn visitor(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        if !self.trusts(peer) {
            return peer;
        }
        headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .flat_map(|v| v.to_str().unwrap_or("unreadable").rsplit(','))
            .map(|entry| entry.trim().parse::<IpAddr>().ok())
            .find(|ip| ip.is_none_or(|ip| !self.trusts(ip)))
            .flatten()
            .unwrap_or(peer)
    }
}

/// Connections open now, in all and by the network each came from.
#[derive(Clone)]
pub(crate) struct Open {
    held: Arc<Mutex<(usize, HashMap<String, u32>)>>,
    most: usize,
}

/// One open connection's place, given back when dropped.
pub(crate) struct Place(Open, Option<String>);

/// Three quarters of the process's limit on open files (`/proc/self/limits`), so some are left
/// for the database and the providers.
fn most_open(limits: &str) -> usize {
    limits
        .lines()
        .find_map(|l| {
            let soft = l
                .strip_prefix("Max open files")?
                .split_whitespace()
                .next()?;
            soft.parse::<usize>().ok()
        })
        .map_or(OPEN_MOST, |n| n.saturating_mul(3) / 4)
}

impl Open {
    pub(crate) fn new(most: usize) -> Open {
        Open {
            held: Arc::default(),
            most,
        }
    }

    pub(crate) fn within_this_process() -> Open {
        let limits = std::fs::read_to_string("/proc/self/limits").unwrap_or_default();
        Open::new(most_open(&limits))
    }

    /// A place for one more connection, or None past a cap. `from` is None for a trusted proxy,
    /// which carries many visitors, so only the total holds it.
    pub(crate) fn take(&self, from: Option<IpAddr>) -> Option<Place> {
        let from = from.map(network);
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (all, each) = &mut *held;
        if *all >= self.most {
            return None;
        }
        if let Some(from) = &from {
            let n = each.entry(from.clone()).or_insert(0);
            if *n >= OPEN_EACH {
                return None;
            }
            *n += 1;
        }
        *all += 1;
        Some(Place(self.clone(), from))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut held = self.0.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (all, each) = &mut *held;
        *all -= 1;
        if let Some(from) = &self.1
            && let Some(n) = each.get_mut(from)
        {
            *n -= 1;
            if *n == 0 {
                each.remove(from);
            }
        }
    }
}

/// A reply that grows line by line.
struct Lines(mpsc::UnboundedReceiver<String>);

impl HttpBody for Lines {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let line = self.0.poll_recv(cx);
        line.map(|l| l.map(|l| Ok(Frame::data(Bytes::from(l)))))
    }
}

/// A model that has not begun to answer a live call by now is asked again. Most begin sooner.
const SLOW_START: Duration = Duration::from_millis(900);

/// Two askings of one question, of which the first to begin is heard.
#[derive(Default)]
struct Race {
    first: Option<u8>,
    running: u8,
}

impl Race {
    fn of(race: &Mutex<Race>) -> MutexGuard<'_, Race> {
        race.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn leads(&mut self, me: u8) -> bool {
        *self.first.get_or_insert(me) == me
    }
}

/// How the model's answer ends, telling `so_far` what has come whenever there is more.
async fn thought(
    mut thinking: crate::voice::Thinking,
    mut so_far: impl FnMut(&str),
) -> Result<Value, ModelError> {
    let end = async {
        loop {
            {
                let now = thinking.borrow_and_update();
                so_far(&now.0);
                if let Some(done) = &now.1 {
                    return done.clone();
                }
            }
            if thinking.changed().await.is_err() {
                return Err(ModelError::Permanent("failed"));
            }
        }
    };
    let slow = Err(ModelError::Temporary("timeout"));
    tokio::time::timeout(Duration::from_secs(10), end)
        .await
        .unwrap_or(slow)
}

pub struct Gate {
    app: Arc<AppState>,
    visitors: Counts,
    /// Forms and connections, apart from visitors so no crowd of visitors can push them out.
    targets: Counts,
    misses: Counts,
    booked: Hourly,
    /// Signed webhooks taken this minute, by what they carried.
    taken: Counts,
    /// The unlisted-proxy warning is kept at most once an hour.
    warned: Counts<3600>,
    bookings: Semaphore,
    forms: Semaphore,
    hooks: Semaphore,
    /// The one email with large files being read, among the webhooks.
    large: Semaphore,
    /// OAuth registration, token and discovery requests, apart from the paths strangers use.
    oauth: Counts,
    oauth_places: Semaphore,
    /// The built-in sign-in pages, by visitor.
    sign_in: Counts,
    /// Posts to workflow addresses: counted and placed apart, so a flood of them leaves the
    /// providers' replies and STOP texts their room.
    flows: Counts,
    flow_places: Semaphore,
    /// Posts a minute's limit turned away and not yet written down, by key.
    lost: Mutex<HashMap<String, i64>>,
    waiting: Arc<Semaphore>,
}

impl Gate {
    pub fn new(app: Arc<AppState>) -> Arc<Gate> {
        Arc::new(Gate {
            app,
            visitors: Counts::default(),
            targets: Counts::default(),
            misses: Counts::default(),
            booked: Hourly::default(),
            taken: Counts::default(),
            warned: Counts::default(),
            oauth: Counts::default(),
            oauth_places: Semaphore::new(OAUTH_IN_FLIGHT),
            sign_in: Counts::default(),
            bookings: Semaphore::new(IN_FLIGHT),
            forms: Semaphore::new(IN_FLIGHT),
            hooks: Semaphore::new(IN_FLIGHT),
            large: Semaphore::new(1),
            flows: Counts::default(),
            flow_places: Semaphore::new(flowhook::IN_FLIGHT),
            lost: Mutex::default(),
            waiting: Arc::new(Semaphore::new(WAITING)),
        })
    }
}

/// A public path, matched on whole segments as sent: nothing is decoded, merged or resolved, and
/// a key holds only letters, digits, `-` and `_`.
pub fn matched(path: &str) -> Option<(Class, &str)> {
    let (class, key) = path.strip_prefix('/')?.split_once('/')?;
    let (class, key) = match class {
        "f" => (Class::Form, key),
        "u" => (Class::Unsubscribe, key),
        "h" => (Class::Hook, key),
        "c" => (Class::Call, key),
        "b" => match key.strip_prefix("m/") {
            Some(token) => (Class::Manage, token),
            None => (Class::Booking, key),
        },
        _ => return None,
    };
    inbox::token_ok(key).then_some((class, key))
}

/// The key in the address Twilio opens a live call's connection at.
fn live_call(path: &str) -> Option<&str> {
    let key = path.strip_prefix("/c/")?.strip_suffix("/live")?;
    inbox::token_ok(key).then_some(key)
}

/// The script a business puts on its website, and where that script says a browser is back.
pub(crate) const VISIT_SCRIPT: &str = "/visit.js";
const VISIT: &str = "/visit";

/// What a log line names in place of the path.
pub fn route(path: &str) -> Option<&'static str> {
    if let Some(fixed) = [VISIT_SCRIPT, VISIT].into_iter().find(|p| *p == path) {
        return Some(fixed);
    }
    if live_call(path).is_some() {
        return Some("/c/{key}/live");
    }
    Some(match matched(path)?.0 {
        Class::Form => "/f/{key}",
        Class::Unsubscribe => "/u/{token}",
        Class::Hook | Class::Flow => "/h/{key}",
        Class::Call => "/c/{key}",
        Class::Booking => "/b/{key}",
        Class::Manage => "/b/m/{token}",
        Class::Visit => VISIT,
    })
}

/// The OAuth paths anyone may reach, and their one-minute limit for one visitor.
fn oauth_path(path: &str) -> Option<(&'static str, u32)> {
    Some(match path {
        "/.well-known/oauth-protected-resource" | "/.well-known/oauth-authorization-server" => {
            ("oauth metadata", OAUTH_LOOKUPS)
        }
        "/oauth/register" | "/oauth/token" => ("oauth posts", OAUTH_POSTS),
        _ => return None,
    })
}

fn oauth_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "error": "temporarily_unavailable" })),
    )
        .into_response()
}

fn oauth_busy() -> Response {
    let mut res = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(serde_json::json!({ "error": "rate_limited" })),
    )
        .into_response();
    res.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    res
}

/// Answers the public paths itself; every other request goes on to the sign-in check.
pub async fn serve(State(gate): State<Arc<Gate>>, req: Request, next: Next) -> Response {
    if gate.app.statements.built_in() && crate::sign_in::public(req.uri().path()) {
        let who = gate.visitor(&req).await;
        if !gate.sign_in.take(who, crate::sign_in::PER_VISITOR) {
            return refuse(
                Class::Form,
                StatusCode::TOO_MANY_REQUESTS,
                "Please try again in a minute.",
            );
        }
        return next.run(req).await;
    }
    if let Some((kind, most)) = oauth_path(req.uri().path()) {
        // With the API off the handlers answer their ordinary 404; counting strangers then
        // would tell them nothing useful and could only get in the way of turning it on.
        if !gate.app.public_api {
            return next.run(req).await;
        }
        let who = gate.visitor(&req).await;
        if !gate.oauth.take(format!("{kind} {who}"), most) {
            return oauth_busy();
        }
        let posting = matches!(req.uri().path(), "/oauth/register" | "/oauth/token");
        // Read before a place is taken, so posts that arrive slowly hold nobody else's.
        let req = if posting {
            let (parts, body) = req.into_parts();
            match crate::oauth::limited_body(body).await {
                Ok(body) => Request::from_parts(parts, Body::from(body)),
                Err(res) => return res,
            }
        } else {
            req
        };
        let place = posting.then(|| gate.oauth_places.try_acquire());
        if matches!(place, Some(Err(_))) {
            return oauth_unavailable();
        }
        let res = next.run(req).await;
        drop(place);
        return res;
    }
    match req.uri().path() {
        VISIT_SCRIPT => return visit_script(req.method()),
        VISIT => return gate.visit(req).await,
        // Anyone else asking finds no such page.
        crate::voice::TURN if gate.app.voice.asks(req.headers()) => {
            return gate.voice_turn(req).await;
        }
        _ => {}
    }
    if let Some(key) = live_call(req.uri().path()) {
        let key = key.to_owned();
        return gate.open_live(key, req).await;
    }
    let Some((class, key)) = matched(req.uri().path()) else {
        return next.run(req).await;
    };
    let key = key.to_owned();
    match class {
        Class::Form => gate.form(key, req).await,
        Class::Unsubscribe => gate.unsubscribe(key, req).await,
        Class::Hook | Class::Flow => gate.hook(key, req).await,
        Class::Call => gate.call(key, req).await,
        Class::Booking | Class::Manage => gate.booking(class, key, req).await,
        Class::Visit => gate.visit(req).await,
    }
}

fn visit_script(method: &Method) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return refuse(Class::Visit, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
    }
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_str!("../assets/visit.js"),
    )
        .into_response()
}

const BUSY_FORM: &str = "This form is busy. Please try again in a few minutes.";
const AGAIN: &str = "That didn't go through. Please try again.";
const UNREAD: &str = "That couldn't be read. Try again.";
const NOT_A_PAGE: &str = "There's no page here. This address receives answers from a form.";

impl Gate {
    async fn form(&self, key: String, req: Request) -> Response {
        let class = Class::Form;
        let who = self.visitor(&req);
        if !self.visitors.take(format!("f {}", who.await), FORM_VISITOR) {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, BUSY_FORM);
        }
        // A person who opens the address in a browser is told what it is.
        if req.method() != Method::POST {
            return refuse(class, StatusCode::METHOD_NOT_ALLOWED, NOT_A_PAGE);
        }
        let wanted = key.clone();
        let found = self
            .job(class, false, move |c| {
                let Some(form) = inbox::form_by_key(c, &wanted)? else {
                    return Ok(None);
                };
                let business = crate::db::setting(c, "business_name")?.unwrap_or_default();
                Ok(Some((form, business)))
            })
            .await;
        let (form, business) = match found {
            Ok(Some(found)) => found,
            Ok(None) => {
                return refuse(
                    class,
                    StatusCode::NOT_FOUND,
                    "This form isn't taking answers.",
                );
            }
            Err(res) => return res,
        };
        if !self.targets.take(format!("f {}", form.id), FORM_EACH) {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, BUSY_FORM);
        }
        // Read before a place is taken, so posts that arrive slowly hold nobody else's.
        let item = match self.read(class, key, req).await {
            Ok(item) => item,
            Err(res) => return res,
        };
        let Ok(_place) = self.forms.try_acquire() else {
            return refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        };
        let typed = inbox::first_values(&item.body);
        let again = |problem: &str| refill(&form, &business, &typed, problem);
        match self.apply(item, false).await {
            Ok("unknown_form") => refuse(
                class,
                StatusCode::NOT_FOUND,
                "This form isn't taking answers.",
            ),
            Ok("not_a_form") => refuse(class, StatusCode::UNSUPPORTED_MEDIA_TYPE, UNREAD),
            // Dropped past the form's ceiling: say so rather than thank them.
            Ok("limited") => refuse(class, StatusCode::TOO_MANY_REQUESTS, BUSY_FORM),
            Ok("off") => refuse(
                class,
                StatusCode::FORBIDDEN,
                "This form isn't taking answers right now.",
            ),
            Ok("empty") => again("Type your email or phone, so they can reply."),
            Ok("bad_email") => again("Check your email address."),
            // Spam is thanked too, so a bot learns nothing.
            Ok(_) => page(
                StatusCode::OK,
                html! {
                    @if !business.is_empty() { p { (business) } }
                    h1 { "Thanks. Your answer was sent." }
                },
            ),
            Err(res) => res,
        }
    }

    /// A browser back on the business's website, on any page of any site. The answer never tells
    /// whether its token is known.
    async fn visit(&self, req: Request) -> Response {
        let class = Class::Visit;
        if req.method() != Method::POST {
            return refuse(class, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
        }
        let who = self.visitor(&req).await;
        if !self.visitors.take(format!("v {who}"), LINK_VISITOR)
            || !self.targets.take("v".into(), FORM_EACH)
        {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        }
        let item = match self.read(class, String::new(), req).await {
            Ok(item) => item,
            Err(res) => return res,
        };
        let started = self
            .job(class, false, move |c| {
                let token = std::str::from_utf8(&item.body).unwrap_or("");
                crate::visits::visited(c, token, item.received_at)
            })
            .await;
        if matches!(started, Ok(true)) {
            self.nudge();
        }
        StatusCode::NO_CONTENT.into_response()
    }

    async fn unsubscribe(&self, token: String, req: Request) -> Response {
        let class = Class::Unsubscribe;
        let who = self.visitor(&req).await;
        let within = self.visitors.take(format!("u {who}"), LINK_VISITOR);
        let busy = || {
            refuse(
                class,
                StatusCode::TOO_MANY_REQUESTS,
                "Please try again in a minute.",
            )
        };
        // A GET is a person or a mail scanner opening the link: one button, and nothing changes.
        if matches!(*req.method(), Method::GET | Method::HEAD) {
            if !within {
                return busy();
            }
            if crate::photos::is_link(&token) {
                return self.photo(token, &who).await;
            }
            return page(
                StatusCode::OK,
                html! {
                    h1 { "Unsubscribe from these emails?" }
                    // No action: it posts back to this address, so the token is never written out.
                    form method="post" { button type="submit" { "Unsubscribe" } }
                },
            );
        }
        if req.method() != Method::POST {
            return refuse(class, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
        }
        // Never refused for the visitor's limits: a link HighWest issued is always honoured, so
        // nobody sharing an address can be kept from unsubscribing.
        let item = match self.read(class, token.clone(), req).await {
            Ok(item) => item,
            Err(res) => return res,
        };
        let Some(known) = self.admit(class, &token, &who) else {
            return busy();
        };
        let done = self.apply(item, known).await;
        let real = done.as_ref().ok().map(|outcome| *outcome == "opted_out");
        self.found(class, &token, &who, known, real);
        match done {
            Ok("opted_out") => said(StatusCode::OK, "You're unsubscribed."),
            Ok(_) if !within => busy(),
            Ok(_) => refuse(
                class,
                StatusCode::NOT_FOUND,
                "This link doesn't work. Reply to the email and ask to be removed.",
            ),
            Err(res) => res,
        }
    }

    /// A text provider fetching the photo of a text it is sending. A wrong or old link is one
    /// more guess, and is told no more than that there is nothing here.
    async fn photo(&self, token: String, who: &str) -> Response {
        let class = Class::Unsubscribe;
        if !self.misses.take(who.to_owned(), MISSES) {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        }
        let now = crate::now_ms();
        let found = self
            .job(class, false, move |c| crate::photos::linked(c, &token, now))
            .await;
        match found {
            Ok(Some(photo)) => {
                self.misses.give_back(who);
                let mut res = crate::photos::answer(&self.app, photo);
                res.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                res
            }
            Ok(None) => refuse(class, StatusCode::NOT_FOUND, "There's nothing here."),
            Err(res) => res,
        }
    }

    async fn hook(&self, key: String, req: Request) -> Response {
        let class = Class::Hook;
        if req.method() != Method::POST {
            return refuse(class, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
        }
        if self.app.known.holds(Class::Flow, &key) {
            return self.flow(key, req).await;
        }
        let who = self.visitor(&req).await;
        let Some(known) = self.admit(class, &key, &who) else {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        };
        // Looked up before the body is read: only a caller who knows a connection's key can
        // take a place among the webhooks in flight.
        let wanted = key.clone();
        let found = self
            .job(class, false, move |c| {
                let conn = crate::email::by_key(c, &wanted)?;
                let flow = conn.is_none() && flowhook::exists(c, &wanted)?;
                Ok((conn, flow))
            })
            .await;
        if matches!(found, Ok((_, true))) {
            // A workflow's address heard of for the first time, which is no guess.
            if !known {
                self.misses.give_back(&who);
            }
            self.app.known.set(Class::Flow, &key, true);
            return self.flow(key, req).await;
        }
        let real = found.as_ref().ok().map(|found| found.0.is_some());
        self.found(class, &key, &who, known, real);
        let conn = match found {
            Ok((Some(conn), _)) => conn,
            Ok(_) => return refuse(class, StatusCode::NOT_FOUND, UNREAD),
            Err(res) => return res,
        };
        let Ok(_place) = self.hooks.try_acquire() else {
            return refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        };
        let read = if conn.channel == "text" {
            self.read(class, key, req).await.map(|item| (item, None))
        } else {
            self.read_mail(key, req).await
        };
        let (item, _large) = match read {
            Ok(read) => read,
            Err(res) => return res,
        };
        // A signed post is held to no limit, unless it was already taken this minute: a provider
        // doesn't resend what was answered, so that one is a replay.
        let once = inbox::signed(&conn, &item, &self.checks()).then(|| carried(conn.id, &item));
        if once.as_ref().is_none_or(|post| self.taken.has(post))
            && !self.targets.take(format!("h {}", conn.id), HOOK_EACH)
        {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        }
        let done = self.apply(item, false).await;
        if matches!(done, Ok("applied" | "repeat"))
            && let Some(post) = once
        {
            self.taken.take(post, 1);
        }
        match done {
            // Twilio reads the answer to a text as instructions; this one says to do nothing.
            Ok("applied" | "repeat") => (
                [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
                "<Response/>",
            )
                .into_response(),
            Ok("no_connection") => refuse(class, StatusCode::NOT_FOUND, UNREAD),
            Ok("bad_signature") => refuse(class, StatusCode::FORBIDDEN, UNREAD),
            // The key cannot be opened until an admin reconnects: the provider should try again.
            Ok(_) => refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN),
            Err(res) => res,
        }
    }

    /// A text provider's call post. The record is made first; a manually configured Telnyx
    /// call's rejection command runs after its 200, while Twilio's rejection is the response.
    async fn call(self: &Arc<Self>, key: String, req: Request) -> Response {
        let class = Class::Call;
        if req.method() != Method::POST {
            return refuse(class, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
        }
        let who = self.visitor(&req).await;
        let conn = match self.called(&key, who).await {
            Ok(conn) => conn,
            Err(res) => return res,
        };
        let Ok(_place) = self.hooks.try_acquire() else {
            return refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        };
        let item = match self.read(class, key, req).await {
            Ok(item) => item,
            Err(res) => return res,
        };
        // The same signed-post discipline as `/h/`: good posts are unlimited, while an exact
        // replay already answered this minute counts against the connection.
        let once =
            inbox::signed_call(&conn, &item, &self.checks()).then(|| carried(conn.id, &item));
        if once.as_ref().is_none_or(|post| self.taken.has(post))
            && !self.targets.take(format!("c {}", conn.id), HOOK_EACH)
        {
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        }
        let done = self.apply_call(item).await;
        if matches!(
            done.as_ref().map(|done| done.outcome),
            Ok("applied" | "repeat")
        ) && let Some(post) = once
        {
            self.taken.take(post, 1);
        }
        let done = match done {
            Ok(done) => done,
            Err(res) => return res,
        };
        if let Some(mut voice) = done.voice {
            // Only a call not yet in a plain conversation can go to the program.
            voice.live = voice.turn.is_none() && self.app.voice.running();
            return self.answer_voice(voice).await;
        }
        let inbox::CallDone {
            outcome,
            answer,
            reject,
            ..
        } = done;
        if let Some((provider, reject)) = reject {
            tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || provider.reject_call(&reject)).await;
            });
        }
        match outcome {
            "applied" | "repeat" => match answer {
                Some(crate::texts::CallAnswer::RejectBusy) => (
                    [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
                    crate::texts::REJECT_BUSY_TWIML,
                )
                    .into_response(),
                Some(crate::texts::CallAnswer::EmptyTwiml) => (
                    [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
                    "<Response/>",
                )
                    .into_response(),
                Some(crate::texts::CallAnswer::Twiml(twiml)) => {
                    ([(header::CONTENT_TYPE, "text/xml; charset=utf-8")], twiml).into_response()
                }
                _ => StatusCode::OK.into_response(),
            },
            "no_connection" => refuse(class, StatusCode::NOT_FOUND, UNREAD),
            "bad_signature" => refuse(class, StatusCode::FORBIDDEN, UNREAD),
            _ => refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN),
        }
    }

    /// The text connection a call address belongs to.
    async fn called(&self, key: &str, who: String) -> Result<crate::email::Conn, Response> {
        let class = Class::Call;
        let Some(known) = self.admit(class, key, &who) else {
            return Err(refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN));
        };
        let wanted = key.to_owned();
        let found = self
            .job(class, false, move |c| {
                Ok(crate::email::by_key(c, &wanted)?.filter(|conn| conn.channel == "text"))
            })
            .await;
        let real = found.as_ref().ok().map(|conn| conn.is_some());
        self.found(class, key, &who, known, real);
        found?.ok_or_else(|| refuse(class, StatusCode::NOT_FOUND, UNREAD))
    }

    /// Twilio opening the connection of a live call, which goes on to the `voice` program once
    /// its signature is checked.
    async fn open_live(&self, key: String, req: Request) -> Response {
        let class = Class::Call;
        let who = self.visitor(&req).await;
        let conn = match self.called(&key, who).await {
            Ok(conn) => conn,
            Err(res) => return res,
        };
        let (mut parts, _) = req.into_parts();
        let asked = item(class, key.clone(), &parts, Vec::new());
        // What `voice` repeats with each question, to say which call it is.
        let mut line = key.clone();
        let opens = if conn.provider == "telnyx" {
            let pass = asked.query.strip_prefix("pass=").unwrap_or("").to_owned();
            let id = conn.id;
            let taken = self.job(class, false, move |c| {
                crate::receptionist::take_pass(c, id, &pass)
            });
            match taken.await {
                Ok(Some(call)) => {
                    line = format!("{key}/{call}");
                    true
                }
                Ok(None) => false,
                Err(res) => return res,
            }
        } else {
            inbox::opens_live(&conn, &asked, &self.checks())
        };
        if !opens {
            if !self.targets.take(format!("c {}", conn.id), HOOK_EACH) {
                return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
            }
            return refuse(class, StatusCode::FORBIDDEN, UNREAD);
        }
        match self.app.voice.connect(&line, &mut parts).await {
            Some(res) => res,
            None => refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN),
        }
    }

    /// One turn of a live call, asked by the `voice` program.
    async fn voice_turn(self: &Arc<Self>, req: Request) -> Response {
        let read = to_bytes(req.into_body(), 16 * 1024);
        let Ok(Ok(body)) = tokio::time::timeout(BODY_WITHIN, read).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Ok(turn) = serde_json::from_slice::<crate::receptionist::LiveTurn>(&body) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let at = self.app.call_time();
        if turn.guess {
            let (seal, origin) = (self.app.seal.clone(), self.app.origin.clone());
            let asked = self
                .job(Class::Call, false, move |c| {
                    crate::receptionist::guess(c, &turn, &origin, seal.as_ref(), at)
                })
                .await;
            if let Ok(Some(ask)) = asked {
                let ask = Arc::new(*ask);
                let question = ask.prompt.user.clone();
                let voice = &self.app.voice;
                voice.guessed(ask.call_id, question, self.think(&ask));
            }
            return StatusCode::NO_CONTENT.into_response();
        }
        let post = self
            .job(Class::Call, false, move |c| {
                crate::receptionist::live_turn(c, &turn, at)
            })
            .await;
        match post {
            Ok(Some(post)) => self.answer_voice(post).await,
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(res) => res,
        }
    }

    /// A post to a workflow's address. The address is all it needs, so the limits are what
    /// holds a flood: past them nothing is read and the database hears of it once a minute.
    async fn flow(&self, key: String, req: Request) -> Response {
        let class = Class::Flow;
        if !self.flows.take(key.clone(), flowhook::PER_MINUTE)
            || !self.flows.take(String::new(), flowhook::APP_MINUTE)
        {
            self.turned_away(key).await;
            return refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN);
        }
        // Read before a place is taken, so posts that arrive slowly hold nobody else's.
        let item = match self.read(class, key.clone(), req).await {
            Ok(item) => item,
            Err(res) => {
                if res.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    self.unread(key).await;
                }
                return res;
            }
        };
        // A burst waits its turn: many senders never try a refused post again.
        let place = tokio::time::timeout(PLACE_WITHIN, self.flow_places.acquire());
        let Ok(Ok(_place)) = place.await else {
            self.turned_away(item.key).await;
            return refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        };
        let kind = item.headers.get("content-type").map_or("", String::as_str);
        let post = match flowhook::parse(kind, &item.body) {
            Ok(post) => post,
            Err(status) => {
                self.unread(key).await;
                return refuse(class, status, UNREAD);
            }
        };
        let lost = self.take_lost(&item.key);
        let key = item.key.clone();
        let done = self
            .job(class, false, move |c| {
                flowhook::receive(c, &item.key, &item.body, &post, lost, item.received_at)
            })
            .await;
        match done {
            Ok(flowhook::Got::Taken) => {
                self.nudge();
                StatusCode::OK.into_response()
            }
            Ok(flowhook::Got::Limited) => refuse(class, StatusCode::TOO_MANY_REQUESTS, AGAIN),
            Ok(flowhook::Got::Gone) => {
                self.app.known.set(class, &key, false);
                refuse(class, StatusCode::NOT_FOUND, UNREAD)
            }
            Err(res) => res,
        }
    }

    /// Today says a workflow gets posts nobody can read; best effort, the sender is told anyway.
    async fn unread(&self, key: String) {
        let now = now_ms();
        let _ = self
            .job(Class::Flow, false, move |c| flowhook::unread(c, &key, now))
            .await;
    }

    fn take_lost(&self, key: &str) -> i64 {
        let mut lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        lost.remove(key).unwrap_or(0)
    }

    // shortcut: what a flood turns away after its first post of a minute is written with the
    // next post of that address, so Today can show a little less than was dropped.
    async fn turned_away(&self, key: String) {
        *self
            .lost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key.clone())
            .or_insert(0) += 1;
        if !self.flows.take(format!("!{key}"), 1) {
            return;
        }
        let n = self.take_lost(&key);
        let now = now_ms();
        let _ = self
            .job(Class::Flow, false, move |c| {
                flowhook::turned_away(c, &key, n, now)
            })
            .await;
    }

    async fn booking(&self, class: Class, key: String, req: Request) -> Response {
        let forwarded = self.unlisted_proxy(&req);
        let who = self.visitor(&req).await;
        // Everyone behind such a proxy counts as one visitor.
        let shared = forwarded && !who.starts_with("signed ");
        let busy = || {
            refuse(
                class,
                StatusCode::TOO_MANY_REQUESTS,
                "Please try again in a few minutes.",
            )
        };
        let looking = matches!(*req.method(), Method::GET | Method::HEAD);
        if !looking {
            if req.method() != Method::POST {
                return refuse(class, StatusCode::METHOD_NOT_ALLOWED, UNREAD);
            }
            // Before the count, so another site cannot use up a visitor's posts for them.
            if !crate::web::same_origin(req.headers(), &self.app.origin) {
                return refuse(
                    class,
                    StatusCode::FORBIDDEN,
                    "This came from another site, so nothing was saved.",
                );
            }
        }
        let within = if looking {
            self.visitors.take(format!("b {who}"), BOOK_VIEWS)
        } else {
            self.booked.take(who.clone(), BOOK_POSTS, Instant::now())
        };
        if !within {
            if shared && self.warned.take(String::new(), 1) {
                let _ = self
                    .job(class, false, |c| {
                        crate::calendar::shared_limit_hit(c, now_ms())
                    })
                    .await;
            }
            return busy();
        }
        // A link HighWest doesn't know is a guess until the database says otherwise.
        let Some(known) = self.admit(class, &key, &who) else {
            return busy();
        };
        if !known {
            let wanted = key.clone();
            let found = self
                .job(class, false, move |c| {
                    crate::booking_ui::unmade(c, class, &wanted)
                })
                .await;
            let real = found.as_ref().ok().map(Option::is_none);
            self.found(class, &key, &who, known, real);
            match found {
                Ok(None) => {}
                Ok(Some(res)) | Err(res) => return res,
            }
        }
        let full = || refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        if looking {
            let Ok(_place) = self.bookings.try_acquire() else {
                return full();
            };
            let query = req.uri().query().unwrap_or("").to_owned();
            let look = move |c: &mut Connection, google: &Seen| {
                // One transaction, so a page is drawn from one moment and can write nothing.
                let tx = c.transaction()?;
                crate::booking_ui::look(&tx, class, &key, &query, now_ms(), google)
            };
            return self
                .asking(class, Seen::default(), look)
                .await
                .unwrap_or_else(|res| res);
        }
        // Read before a place is taken, so posts that arrive slowly hold nobody else's.
        let item = match self.read(class, key, req).await {
            Ok(item) => item,
            Err(res) => return res,
        };
        let Ok(_place) = self.bookings.try_acquire() else {
            return full();
        };
        let send = move |c: &mut Connection, google: &Seen| {
            crate::booking_ui::send(
                c,
                item.class,
                &item.key,
                &item.body,
                item.received_at,
                google,
            )
        };
        match self.asking(class, Seen::fresh(), send).await {
            Ok((res, wrote)) => {
                // A new booking's own link is known from the start.
                if let Some(to) = res.headers().get(header::LOCATION)
                    && let Ok(to) = to.to_str()
                    && let Some((Class::Manage, token)) =
                        matched(to.split('?').next().unwrap_or(""))
                {
                    self.app.known.set(Class::Manage, token, true);
                }
                if wrote {
                    self.nudge();
                }
                res
            }
            Err(res) => res,
        }
    }

    /// Whether this came through a proxy `HW_TRUSTED_PROXY` does not list: a forwarded request
    /// from an address only the owner's own network can use, so a stranger can't claim it.
    fn unlisted_proxy(&self, req: &Request) -> bool {
        req.headers().contains_key("x-forwarded-for")
            && req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .is_some_and(|ConnectInfo(a)| {
                    !self.app.proxies.trusts(a.ip()) && local_network(a.ip())
                })
    }

    /// Something was written that may have started a run or queued a delivery.
    fn nudge(&self) {
        let s = &self.app;
        s.wake.notify_one();
        s.outbox.notify_one();
        s.hooks.wake.notify_one();
        s.cx.wake.notify_one();
    }

    /// Whether this webhook key or unsubscribe token may be looked up, and whether HighWest
    /// knows it. One it doesn't takes one of the visitor's `MISSES` before the lookup, so
    /// requests arriving together cannot pass the count.
    fn admit(&self, class: Class, key: &str, who: &str) -> Option<bool> {
        let known = self.app.known.holds(class, key);
        (known || self.misses.take(who.to_owned(), MISSES)).then_some(known)
    }

    /// What the lookup of an admitted request found, None if it never answered. Only one that
    /// named nothing stays counted.
    fn found(&self, class: Class, key: &str, who: &str, known: bool, real: Option<bool>) {
        if !known && real != Some(false) {
            self.misses.give_back(who);
        }
        if let Some(real) = real
            && real != known
        {
            self.app.known.set(class, key, real);
        }
    }

    /// `job`, run again with Google's answers until it needs no more. `work` saves nothing
    /// while `seen` is waiting.
    async fn asking<T, F>(&self, class: Class, mut seen: Seen, mut work: F) -> Result<T, Response>
    where
        T: Send + 'static,
        F: FnMut(&mut Connection, &Seen) -> rusqlite::Result<T> + Send + 'static,
    {
        loop {
            let run = move |c: &mut Connection| {
                let out = work(c, &seen)?;
                Ok((out, seen, work))
            };
            let (out, back, again) = self.job(class, false, run).await?;
            (seen, work) = (back, again);
            if !seen.waiting() {
                return Ok(out);
            }
            self.app.google.fill(&self.app, &mut seen).await;
        }
    }

    /// A database job for a public path, among at most `WAITING`. `always` is for an
    /// unsubscribe by a link HighWest issued, which others waiting never turn away.
    async fn job<T: Send + 'static>(
        &self,
        class: Class,
        always: bool,
        work: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, Response> {
        let busy = || refuse(class, StatusCode::SERVICE_UNAVAILABLE, AGAIN);
        let place = if always {
            None
        } else {
            let place = self.waiting.clone().try_acquire_owned();
            Some(place.map_err(|_| busy())?)
        };
        // The place goes with the job: a caller who hangs up leaves it waiting all the same.
        let done = self.app.db.call(move |c| {
            let _place = place;
            work(c)
        });
        done.await.map_err(|_| busy())
    }

    fn checks(&self) -> Hooks {
        let s = &self.app;
        Hooks {
            seal: s.seal.clone(),
            endpoints: s.endpoints.clone(),
            origin: s.origin.clone(),
        }
    }

    /// Reads the body, within its cap and its time.
    async fn read(&self, class: Class, key: String, req: Request) -> Result<Item, Response> {
        let (parts, body): (_, Body) = req.into_parts();
        let body = match tokio::time::timeout(BODY_WITHIN, to_bytes(body, class.cap())).await {
            Ok(Ok(body)) => body.to_vec(),
            Ok(Err(_)) => {
                return Err(refuse(
                    class,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "That's too much to send at once.",
                ));
            }
            Err(_) => return Err(refuse(class, StatusCode::REQUEST_TIMEOUT, AGAIN)),
        };
        Ok(item(class, key, &parts, body))
    }

    /// Reads an email provider's post, letting its files go as they arrive. A large one comes
    /// with the place it holds.
    async fn read_mail(
        &self,
        key: String,
        req: Request,
    ) -> Result<(Item, Option<SemaphorePermit<'_>>), Response> {
        let class = Class::Hook;
        let too_much = || {
            refuse(
                class,
                StatusCode::PAYLOAD_TOO_LARGE,
                "That's too much to send at once.",
            )
        };
        let (parts, mut body) = req.into_parts();
        let kind = parts.headers.get(header::CONTENT_TYPE);
        let mut slim = crate::email::Slim::new(kind.and_then(|k| k.to_str().ok()).unwrap_or(""));
        let (mut came, mut large) = (0, None);
        let read = async {
            while let Some(frame) =
                std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
            {
                let frame = frame.map_err(|_| refuse(class, StatusCode::BAD_REQUEST, AGAIN))?;
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                came += data.len();
                if came > class.cap() && large.is_none() {
                    // The next waits its turn, within its own time.
                    large = self.large.acquire().await.ok();
                }
                slim.take(&data);
                if came > MAIL_MOST || slim.left.len() > MAIL_HELD {
                    return Err(too_much());
                }
            }
            Ok::<(), Response>(())
        };
        match tokio::time::timeout(MAIL_WITHIN, read).await {
            Ok(read) => read?,
            Err(_) => return Err(refuse(class, StatusCode::REQUEST_TIMEOUT, AGAIN)),
        }
        Ok((item(class, key, &parts, slim.left), large))
    }

    /// Applies what was read, in one database job.
    async fn apply(&self, item: Item, always: bool) -> Result<&'static str, Response> {
        let (class, now, hooks) = (item.class, item.received_at, self.checks());
        let outcome = self
            .job(class, always, move |c| inbox::apply(c, &item, now, &hooks))
            .await?;
        // It may have started a run, moved one waiting for a reply, or stopped a message.
        if matches!(
            outcome,
            "applied" | "opted_out" | "created" | "filled" | "needs_review"
        ) {
            self.nudge();
        }
        Ok(outcome)
    }

    /// Applies an incoming call in one database job.
    async fn apply_call(&self, item: Item) -> Result<inbox::CallDone, Response> {
        let (class, now, hooks) = (item.class, item.received_at, self.checks());
        let done = self
            .job(class, false, move |c| {
                inbox::apply_call(c, &item, now, &hooks)
            })
            .await?;
        if done.outcome == "applied" {
            self.nudge();
        }
        Ok(done)
    }

    /// Answers one checked voice post for a number in AI receptionist mode. The model is asked
    /// with the database free, as in Cx Agent's passes; Twilio is never left waiting longer
    /// than a short answer takes, even when the model is slow.
    async fn answer_voice(self: &Arc<Self>, post: crate::texts::VoicePost) -> Response {
        use crate::receptionist::Prepare;
        let kind = if post.live && post.turn.is_some() {
            "application/json"
        } else {
            "text/xml; charset=utf-8"
        };
        let id = post.connection_id;
        let voice = if kind == "application/json" {
            None
        } else {
            let found = self
                .job(Class::Call, false, move |c| {
                    crate::receptionist::say_voice(c, id)
                })
                .await;
            found.ok().flatten()
        };
        let xml = |body: String| {
            let body = crate::receptionist::said_in(&body, voice.as_deref());
            ([(header::CONTENT_TYPE, kind)], body).into_response()
        };
        if let Some(session) = post.session.clone().filter(|_| !post.status_callback) {
            let origin = self.app.origin.clone();
            let at = self.app.call_time();
            let next = self
                .job(Class::Call, false, move |c| {
                    crate::receptionist::after_session(c, &post, &session, &origin, at)
                })
                .await;
            return next.map_or_else(|res| res, xml);
        }
        let mut waits = 0u32;
        let ask = loop {
            let seal = self.app.seal.clone();
            let origin = self.app.origin.clone();
            let voice = post.clone();
            let at = self.app.call_time();
            match self
                .job(Class::Call, false, move |c| {
                    crate::receptionist::prepare(c, &voice, &origin, seal.as_ref(), at)
                })
                .await
            {
                Err(res) => return res,
                Ok(Prepare::Answer(twiml)) => return xml(twiml),
                Ok(Prepare::Empty) => return xml("<Response/>".to_owned()),
                Ok(Prepare::Ask(ask)) => break ask,
                Ok(Prepare::Wait) => {
                    waits += 1;
                    if waits > 8 {
                        return xml("<Response/>".to_owned());
                    }
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
            }
        };
        let mut ask = *ask;
        let guess = self.app.voice.guess(ask.call_id, &ask.prompt.user);
        ask.guessed = guess.is_some();
        let ask = Arc::new(ask);
        let (began, guessed) = (Instant::now(), ask.guessed);
        let thinking = guess.unwrap_or_else(|| self.think(&ask));
        if !ask.live {
            let result = thought(thinking, |_| ()).await;
            return self.finish_turn(ask, result).await.map_or_else(|r| r, xml);
        }
        // The program reads lines: what may be spoken already, then how the turn ends.
        let (tell, lines) = mpsc::unbounded_channel();
        let gate = self.clone();
        tokio::spawn(async move {
            let mut said = String::new();
            let result = thought(thinking, |so_far| {
                if let Some((all, whole)) = crate::receptionist::early(so_far, &ask, &said) {
                    let then = if whole { "said" } else { "more" };
                    let line = json!({ "say": all[said.len()..].trim_start(), "then": then });
                    let _ = tell.send(format!("{line}\n"));
                    eprintln!(
                        "phone turn: words at {} ms, guessed {guessed}",
                        began.elapsed().as_millis()
                    );
                    said = all;
                }
            })
            .await;
            let failed = result.as_ref().err().map(|e| e.code());
            eprintln!(
                "phone turn: model done at {} ms, guessed {guessed}, {failed:?}",
                began.elapsed().as_millis()
            );
            let _ = ask.early.set(said);
            // Without a last line the program knows that it failed.
            if let Ok(answer) = gate.finish_turn(ask, result).await {
                let _ = tell.send(answer + "\n");
            }
        });
        ([(header::CONTENT_TYPE, kind)], Body::new(Lines(lines))).into_response()
    }

    /// Asks the model, which goes on by itself. When it has not begun to answer a live call in
    /// time it is asked once more, and the one that begins first is heard.
    fn think(&self, ask: &Arc<crate::receptionist::Ask>) -> crate::voice::Thinking {
        let (tell, hear) = watch::channel((String::new(), None));
        let race = Arc::new(Mutex::new(Race::default()));
        let chat = self.app.cx.chat.clone();
        let asked = ask.clone();
        let once = move |me: u8| {
            let (tell, race) = (tell.clone(), race.clone());
            let (chat, ask) = (chat.clone(), asked.clone());
            Race::of(&race).running += 1;
            tokio::task::spawn_blocking(move || {
                let done = chat.answer_aloud(
                    &ask.key,
                    &ask.model,
                    &ask.prompt,
                    &crate::receptionist::schema(),
                    crate::receptionist::MAX_TOKENS,
                    &mut |so_far| {
                        if !so_far.is_empty() && Race::of(&race).leads(me) {
                            tell.send_modify(|t| so_far.clone_into(&mut t.0));
                        }
                    },
                );
                let mut race = Race::of(&race);
                race.running -= 1;
                // One that fails before it began leaves the turn to the other.
                if (done.is_ok() || race.running == 0 || race.first == Some(me)) && race.leads(me) {
                    tell.send_modify(|t| t.1 = Some(done));
                }
            });
        };
        once(1);
        if ask.live {
            let mut begun = hear.clone();
            tokio::spawn(async move {
                let wait = begun.wait_for(|t| !t.0.is_empty() || t.1.is_some());
                if tokio::time::timeout(SLOW_START, wait).await.is_err() {
                    once(2);
                }
            });
        }
        hear
    }

    /// Writes a turn down and says what the caller hears of it.
    async fn finish_turn(
        &self,
        ask: Arc<crate::receptionist::Ask>,
        result: Result<Value, ModelError>,
    ) -> Result<String, Response> {
        let origin = self.app.origin.clone();
        let clock = self.app.clone();
        let work = move |c: &mut Connection, google: &Seen| {
            crate::receptionist::finalize(
                c,
                &ask,
                result.clone(),
                &origin,
                clock.call_time(),
                google,
            )
        };
        self.asking(Class::Call, Seen::fresh(), work).await
    }

    /// Who is asking, for the visitor limits: the bucket of a host's signed visitor statement,
    /// else the network that opened the connection, or the one a trusted proxy names. No other
    /// header is believed. Reads the request at once, so the answer borrows nothing from it.
    fn visitor(&self, req: &Request) -> impl Future<Output = String> + Send + use<'_> {
        let token = req
            .headers()
            .get("x-tent-identity")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map_or_else(
                || "unknown".into(),
                |ConnectInfo(a)| network(self.app.proxies.visitor(a.ip(), req.headers())),
            );
        async move {
            if let Some(token) = token
                && let Some(checked) = self
                    .app
                    .statements
                    .check(&token, Need::Visitor, now_ms() / 1000)
                    .await
                && let Some(bucket) = checked.bucket
            {
                return format!("signed {bucket}");
            }
            peer
        }
    }
}

/// What is kept of a request that was read.
fn item(class: Class, key: String, parts: &Parts, body: Vec<u8>) -> Item {
    let headers: BTreeMap<String, String> = HEADERS
        .iter()
        .filter_map(|name| {
            let value = parts.headers.get(*name)?.to_str().ok()?;
            Some(((*name).to_owned(), value.to_owned()))
        })
        .collect();
    Item {
        class,
        key,
        received_at: now_ms(),
        method: parts.method.as_str().to_owned(),
        query: if class == Class::Call {
            parts.uri.query().unwrap_or("").to_owned()
        } else {
            String::new()
        },
        headers,
        body,
    }
}

/// A digest of what a webhook carried: the connection, the headers a check reads and the body.
fn carried(connection: i64, item: &Item) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("{connection} {} {:?}\n", item.query, item.headers));
    hash.update(&item.body);
    STANDARD.encode(hash.finalize())
}

/// Loopback, private and link-local addresses, and the range shared inside a provider.
fn local_network(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => {
            let [first, second, ..] = a.octets();
            a.is_loopback()
                || a.is_private()
                || a.is_link_local()
                || (first == 100 && second & 0xc0 == 64)
        }
        IpAddr::V6(a) => {
            let top = a.segments()[0];
            a.is_loopback() || top & 0xfe00 == 0xfc00 || top & 0xffc0 == 0xfe80
        }
    }
}

/// One IPv4 address, or the /64 an IPv6 customer is usually given whole.
fn network(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => format!("{}/64", Ipv6Addr::from(u128::from(a) & (!0u128 << 64))),
    }
}

pub(crate) const STYLE: &str = "body{margin:0;font:16px/1.5 system-ui,sans-serif;background:#fff;color:#111}main{max-width:420px;margin:15vh auto;padding:0 16px;text-align:center}h1{font-size:22px;font-weight:600;letter-spacing:-.02em;margin:0 0 24px}button{font:inherit;font-weight:500;color:#1c1100;background:#e39b2d;border:1px solid #8a4e00;border-radius:6px;padding:10px 20px;min-height:44px;cursor:pointer}button:hover,button:active{filter:brightness(.9)}button:focus-visible{outline:2px solid #8a4e00;outline-offset:2px}@media (prefers-color-scheme:dark){body{background:#0b0b0b;color:#f2f2f2}button{background:#f2b048;border-color:#f5be63}button:focus-visible{outline-color:#f5be63}}";

/// These pages load nothing: the app's own styles are behind sign-in.
static CSP: LazyLock<HeaderValue> = LazyLock::new(|| policy(STYLE, None));

/// The content policy of a page that holds its own style, and at most one script of its own.
pub(crate) fn policy(style: &str, script: Option<&str>) -> HeaderValue {
    let hash = |text: &str| STANDARD.encode(Sha256::digest(text));
    let script = script.map_or_else(String::new, |s| {
        format!(" script-src 'sha256-{}';", hash(s))
    });
    HeaderValue::from_str(&format!(
        "default-src 'none'; style-src 'sha256-{}';{script} img-src data:; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        hash(style)
    ))
    .expect("a policy is printable")
}

/// A whole page for a stranger, never kept by anything on the way.
pub(crate) fn document(
    status: StatusCode,
    title: &str,
    style: &'static str,
    script: Option<&'static str>,
    csp: HeaderValue,
    body: Markup,
) -> Response {
    let page = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="robots" content="noindex";
                title { (title) }
                // An empty icon, or Firefox asks for /favicon.ico and logs that the policy refused it.
                link rel="icon" href="data:,";
                style { (PreEscaped(style)) }
            }
            body {
                main { (body) }
                @if let Some(script) = script { script { (PreEscaped(script)) } }
            }
        }
    };
    let mut res = (status, page).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_SECURITY_POLICY, csp);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn page(status: StatusCode, body: Markup) -> Response {
    document(status, "HighWest", STYLE, None, CSP.clone(), body)
}

pub(crate) fn said(status: StatusCode, sentence: &str) -> Response {
    page(status, html! { h1 { (sentence) } })
}

/// A form answer refused for something the visitor can fix: the form again, holding what they
/// typed. It posts back to the address it came from, so the page never holds the form's key.
fn refill(
    form: &inbox::Form,
    business: &str,
    typed: &BTreeMap<String, String>,
    problem: &str,
) -> Response {
    let title = if business.is_empty() {
        &form.name
    } else {
        business
    };
    let body = html! {
        @if !business.is_empty() { p.mut { (business) } }
        h1 { "Check your answer" }
        p.notice role="alert" { (problem) }
        form method="post" accept-charset="utf-8" { (crate::forms_ui::form_fields(form, Some(typed))) }
    };
    document(
        StatusCode::UNPROCESSABLE_ENTITY,
        title,
        crate::booking_ui::STYLE,
        None,
        crate::booking_ui::PLAIN.clone(),
        body,
    )
}

/// A person gets a sentence; a provider only reads the status.
fn refuse(class: Class, status: StatusCode, sentence: &str) -> Response {
    let mut res = match class {
        Class::Hook | Class::Call | Class::Flow | Class::Visit => status.into_response(),
        _ => said(status, sentence),
    };
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booking_posts_are_counted_over_the_hour_just_past() {
        let posts = Hourly::default();
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        for s in 0..3 {
            assert!(posts.take("a".into(), 3, at(s * 600)));
        }
        assert!(!posts.take("a".into(), 3, at(3599)));
        assert!(posts.take("b".into(), 3, at(3599)));
        // Room comes back one post at a time, an hour after each.
        assert!(posts.take("a".into(), 3, at(3600)));
        assert!(!posts.take("a".into(), 3, at(4199)));
        assert!(posts.take("a".into(), 3, at(4200)));
    }

    #[test]
    fn a_visitor_is_one_ipv4_address_or_one_ipv6_64() {
        let net = |a: &str| network(a.parse().unwrap());
        assert_eq!(net("203.0.113.7"), "203.0.113.7");
        assert_eq!(net("::ffff:203.0.113.7"), "203.0.113.7");
        assert_eq!(net("2001:db8:1:2:aaaa::1"), net("2001:db8:1:2:bbbb::9"));
        assert_ne!(net("2001:db8:1:2::1"), net("2001:db8:1:3::1"));
    }

    #[test]
    fn a_trusted_proxy_list_takes_addresses_and_ranges_and_nothing_else() {
        let ip = |a: &str| a.parse::<IpAddr>().unwrap();
        let p = Proxies::parse(" 127.0.0.1, 10.0.0.0/8,2001:db8::/32,").unwrap();
        for a in [
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "10.200.3.4",
            "2001:db8:9::1",
        ] {
            assert!(p.trusts(ip(a)), "{a}");
        }
        for a in ["127.0.0.2", "11.0.0.1", "2001:db9::1", "::1"] {
            assert!(!p.trusts(ip(a)), "{a}");
        }
        assert!(!Proxies::default().trusts(ip("127.0.0.1")));
        assert!(
            !Proxies::parse("0.0.0.0/0")
                .unwrap()
                .trusts(ip("2001:db8::1"))
        );
        assert!(Proxies::parse("::/0").unwrap().trusts(ip("2001:db8::1")));
        for bad in [
            "proxy",
            "10.0.0.0/33",
            "::/129",
            "10.0.0.1/x",
            "10.0.0.1:80",
        ] {
            assert!(Proxies::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn open_connections_are_held_to_a_total_taken_from_the_limit_on_open_files() {
        let limits = "Limit  Soft Limit  Hard Limit  Units\nMax open files            1024                 524288               files\n";
        assert_eq!(most_open(limits), 768);
        assert_eq!(most_open(&limits.replace("1024", "4096")), 3072);
        assert_eq!(most_open(&limits.replace("1024", "unlimited")), OPEN_MOST);
        assert_eq!(most_open(""), OPEN_MOST);

        let open = Open::new(3);
        let from = |n: u8| Some(IpAddr::from([192, 0, 2, n]));
        let held: Vec<_> = [from(1), from(2), None].map(|f| open.take(f)).into();
        assert!(held.iter().all(Option::is_some));
        assert!(open.take(from(3)).is_none() && open.take(None).is_none());
        drop(held);
        assert!(open.take(from(3)).is_some());
        assert_eq!(open.held.lock().unwrap().0, 0);
        assert!(open.held.lock().unwrap().1.is_empty());
    }

    #[test]
    fn counting_visitors_never_grows_past_its_ceiling() {
        let c: Counts = Counts::default();
        for n in 0..VISITORS_MOST + 10 {
            assert!(c.take(n.to_string(), 1));
        }
        assert_eq!(c.0.lock().unwrap().1.len(), VISITORS_MOST);
        // Counted ones are still held to their limit.
        assert!(!c.take("0".into(), 1));
    }
}
