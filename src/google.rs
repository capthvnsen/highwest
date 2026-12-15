//! Google Calendar free and busy times. HighWest asks only whether a
//! connected person is busy, never for titles, guests or details. Google is never called on the
//! database thread: a job notes what it needs, the answers are fetched, and the job runs again.
//! A connected person Google can't answer for is left out, never taken to be free.

use crate::email::{SealKey, Secret, json_of};
use crate::{AppState, db, now_ms};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The one thing HighWest may see of a calendar.
const FREE_BUSY: &str = "https://www.googleapis.com/auth/calendar.freebusy";
/// What is asked for: who they are, and when they are busy.
pub const SCOPES: &str = "openid email https://www.googleapis.com/auth/calendar.freebusy";
/// One call to Google, and all one request waits for it.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How long a view may reuse an answer, and one that failed.
const KEPT: Duration = Duration::from_secs(60);
const KEPT_FAILED: Duration = Duration::from_secs(15);
const DAY: i64 = 86_400_000;
/// A view asks for at least this much, so the next week or the next view needs no new call.
const VIEW_SPAN: i64 = 42 * DAY;
/// What anyone reads when nobody's calendar can be checked.
pub const UNAVAILABLE: &str =
    "Online booking isn't available right now. Please try again in a few minutes.";

type Busy = Vec<(i64, i64)>;

/// Where Google lives: the real addresses, except in tests.
#[derive(Clone)]
pub struct Endpoints {
    pub auth: String,
    pub token: String,
    pub revoke: String,
    pub free_busy: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            auth: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            revoke: "https://oauth2.googleapis.com/revoke".into(),
            free_busy: "https://www.googleapis.com/calendar/v3/freeBusy".into(),
        }
    }
}

/// Whose Google client signs people in.
pub enum Via {
    /// The operator's own (`HW_GOOGLE_CLIENT_ID` and `HW_GOOGLE_CLIENT_SECRET`).
    Own { id: String, secret: Secret },
    /// A platform's, reached through its signed relay (`HW_PLATFORM_URL`, `HW_PLATFORM_KEY`).
    Platform { url: String, key: [u8; 32] },
}

/// The client a connection starts with.
#[derive(Clone)]
pub struct Client {
    pub id: String,
    pub redirect: String,
}

/// Google as this server is set up to reach it. The default is not at all.
#[derive(Clone, Default)]
pub struct Google(Option<Arc<Setup>>);

struct Setup {
    via: Via,
    ends: Endpoints,
    /// The platform's answer about its client, and until when it stands.
    client: Mutex<Option<(Instant, Option<Client>)>>,
    /// Per person: holding one's lock is the one request in flight for them.
    people: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Memory>>>>,
}

/// Held in memory only: never the database, never a page.
#[derive(Default)]
struct Memory {
    connection: i64,
    access: Option<(Secret, Instant)>,
    kept: Vec<Kept>,
}

struct Kept {
    from: i64,
    to: i64,
    asked: Instant,
    busy: Option<Busy>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// The signature on a call to the platform (contract/platform-calls.md).
pub fn sign(
    key: &[u8; 32],
    method: &str,
    path: &str,
    time: i64,
    nonce: &str,
    body: &[u8],
) -> String {
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).expect("any key length");
    mac.update(
        format!(
            "bw-platform:v1\n{method}\n{path}\n{time}\n{nonce}\n{}",
            hex(&Sha256::digest(body))
        )
        .as_bytes(),
    );
    hex(&mac.finalize().into_bytes())
}

fn agent() -> ureq::Agent {
    // No redirects: a signature or a token must never follow one to another host.
    ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .redirects(0)
        .user_agent("HighWest")
        .build()
}

fn signed(r: ureq::Request, key: &[u8; 32], path: &str, body: &str) -> ureq::Request {
    let (time, nonce) = (now_ms() / 1000, crate::inbox::random_key());
    let signature = sign(key, r.method(), path, time, &nonce, body.as_bytes());
    r.set("x-tent-platform-time", &time.to_string())
        .set("x-tent-platform-nonce", &nonce)
        .set("x-tent-platform-signature", &signature)
}

/// What Google's token address said.
pub enum Said {
    Yes(Value),
    /// The refresh token no longer works: only connecting again helps.
    Revoked,
    /// No usable answer.
    No,
}

const CLIENT_PATH: &str = "/_tent/platform/google";
const TOKEN_PATH: &str = "/_tent/platform/google/token";

impl Setup {
    /// One call to the token address. `form` is the grant alone; the operator's own client adds
    /// itself, and the platform adds its own.
    fn token<'a>(&'a self, mut form: Vec<(&str, &'a str)>) -> Said {
        if let Via::Own { id, secret } = &self.via {
            form.extend([("client_id", id.as_str()), ("client_secret", &secret.0)]);
        }
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let request = match &self.via {
            Via::Own { .. } => agent().post(&self.ends.token),
            Via::Platform { url, key } => signed(
                agent().post(&format!("{url}{TOKEN_PATH}")),
                key,
                TOKEN_PATH,
                &body,
            ),
        };
        match request
            .set("Content-Type", "application/x-www-form-urlencoded")
            .send_string(&body)
        {
            Ok(res) if res.status() == 200 => Said::Yes(json_of(res)),
            Err(ureq::Error::Status(400, res)) => match json_of(res)["error"].as_str() {
                Some("invalid_grant") => Said::Revoked,
                _ => Said::No,
            },
            _ => Said::No,
        }
    }

    /// Whether Google is reachable as a client at all, from the platform.
    fn platform_client(url: &str, key: &[u8; 32]) -> (Duration, Option<Client>) {
        let long = Duration::from_secs(600);
        let short = Duration::from_secs(30);
        let request = signed(
            agent().get(&format!("{url}{CLIENT_PATH}")),
            key,
            CLIENT_PATH,
            "",
        );
        match request.call() {
            Ok(res) if res.status() == 200 => {
                let v = json_of(res);
                let word = |name: &str| v[name].as_str().filter(|s| !s.is_empty());
                match (word("clientId"), word("redirectUri")) {
                    (Some(id), Some(redirect)) => (
                        long,
                        Some(Client {
                            id: id.to_owned(),
                            redirect: redirect.to_owned(),
                        }),
                    ),
                    _ => (short, None),
                }
            }
            // The platform says it has no Google to offer.
            Err(ureq::Error::Status(404, _)) => (long, None),
            _ => (short, None),
        }
    }

    /// Google's busy times in `[from, to)`. `Err(true)` is a refused access token.
    fn free_busy(&self, access: &str, from: i64, to: i64) -> Result<Busy, bool> {
        let at = |ms: i64| jiff::Timestamp::from_millisecond(ms).map(|t| t.to_string());
        let (Ok(from), Ok(to)) = (at(from), at(to)) else {
            return Err(false);
        };
        let body = json!({ "timeMin": from, "timeMax": to, "items": [{ "id": "primary" }] });
        let res = agent()
            .post(&self.ends.free_busy)
            .set("Authorization", &format!("Bearer {access}"))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        let v = match res {
            Ok(res) if res.status() == 200 => json_of(res),
            Err(ureq::Error::Status(401, _)) => return Err(true),
            _ => return Err(false),
        };
        busy_in(&v).ok_or(false)
    }
}

/// The primary calendar's busy times; anything short of a clean list is no answer.
fn busy_in(v: &Value) -> Option<Busy> {
    let calendar = v["calendars"]["primary"].as_object()?;
    if calendar.contains_key("errors") {
        return None;
    }
    calendar
        .get("busy")?
        .as_array()?
        .iter()
        .map(|b| {
            let at = |name: &str| {
                let t: jiff::Timestamp = b[name].as_str()?.parse().ok()?;
                Some(t.as_millisecond())
            };
            Some((at("start")?, at("end")?)).filter(|(start, end)| start <= end)
        })
        .collect()
}

fn overlapping(busy: &Busy, from: i64, to: i64) -> Busy {
    busy.iter()
        .copied()
        .filter(|&(start, end)| start < to && from < end)
        .collect()
}

impl Google {
    pub fn new(via: Via, ends: Endpoints) -> Google {
        Google(Some(Arc::new(Setup {
            via,
            ends,
            client: Mutex::default(),
            people: Mutex::default(),
        })))
    }

    /// From the environment. A half or unreadable pair, or no `HW_SECRET` to seal with, leaves
    /// Google off and says why. The operator's own client wins over a platform's.
    pub fn from_env(var: impl Fn(&str) -> String, sealed: bool) -> Google {
        let pair = |a: &str, b: &str| {
            let (x, y) = (var(a), var(b));
            if x.is_empty() != y.is_empty() {
                eprintln!("{a} and {b} are only used together; one is not set");
            }
            (!x.is_empty() && !y.is_empty()).then_some((x, y))
        };
        let own =
            pair("HW_GOOGLE_CLIENT_ID", "HW_GOOGLE_CLIENT_SECRET").map(|(id, secret)| Via::Own {
                id,
                secret: Secret(secret),
            });
        let platform = pair("HW_PLATFORM_URL", "HW_PLATFORM_KEY").and_then(|(url, key)| {
            let found = crate::origin_of(&url).zip(unhex(&key));
            if found.is_none() {
                eprintln!(
                    "HW_PLATFORM_URL must be scheme://host[:port] and HW_PLATFORM_KEY 64 hex characters"
                );
            }
            found.map(|(url, key)| Via::Platform { url, key })
        });
        match own.or(platform) {
            Some(via) if sealed => Google::new(via, Endpoints::default()),
            Some(_) => {
                eprintln!("HW_SECRET is not set; Google Calendar cannot be connected");
                Google::default()
            }
            None => Google::default(),
        }
    }

    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Where people agree to the connection.
    pub fn auth(&self) -> Option<&str> {
        self.0.as_deref().map(|s| s.ends.auth.as_str())
    }

    /// The client to connect with; `None` hides connecting.
    pub async fn client(&self, origin: &str) -> Option<Client> {
        let setup = self.0.clone()?;
        let (url, key) = match &setup.via {
            Via::Own { id, .. } => {
                return Some(Client {
                    id: id.clone(),
                    redirect: format!("{origin}/calendar/google/return"),
                });
            }
            Via::Platform { url, key } => (url.clone(), *key),
        };
        if let Some((until, client)) = &*lock(&setup.client)
            && Instant::now() < *until
        {
            return client.clone();
        }
        let (stands, client) =
            tokio::task::spawn_blocking(move || Setup::platform_client(&url, &key))
                .await
                .ok()?;
        *lock(&setup.client) = Some((Instant::now() + stands, client.clone()));
        client
    }

    /// Trades the code a person came back with for tokens.
    pub async fn exchange(&self, code: String, verifier: String, redirect: String) -> Said {
        let Some(setup) = self.0.clone() else {
            return Said::No;
        };
        tokio::task::spawn_blocking(move || {
            let mut form = vec![
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
            ];
            if matches!(setup.via, Via::Own { .. }) {
                form.push(("redirect_uri", &redirect));
            }
            setup.token(form)
        })
        .await
        .unwrap_or(Said::No)
    }

    /// Tells Google a token is no longer wanted. Best effort: ours is already gone.
    pub async fn revoke(&self, token: Secret) {
        let Some(setup) = self.0.clone() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _ = agent()
                .post(&setup.ends.revoke)
                .send_form(&[("token", &token.0)]);
        })
        .await;
    }

    /// Drops everything held in memory about a person.
    pub fn forget(&self, person: &str) {
        if let Some(setup) = &self.0 {
            lock(&setup.people).remove(person);
        }
    }

    /// Asks Google everything `seen` found it needs, at once, within the request's five seconds.
    pub async fn fill(&self, s: &AppState, seen: &mut Seen) {
        seen.rounds += 1;
        // No honest page needs this many; whatever is still unknown then stays unknown.
        let give_up = seen.rounds > 24;
        let (since, fresh) = (seen.since, seen.fresh);
        let mut running = Vec::new();
        for a in seen.wanted.take() {
            let mut got = Got {
                person: a.person.clone(),
                connection: a.connection,
                from: a.from,
                to: a.to,
                busy: None,
            };
            let task = (!give_up).then(|| self.ask(s, a, since, fresh)).flatten();
            running.push(async move {
                if let Some(task) = task {
                    got.busy = task.await.ok().flatten();
                }
                got
            });
        }
        // The asks are tasks already, so waiting for them in turn waits no longer than the slowest.
        for one in running {
            seen.got.push(one.await);
        }
        seen.blind.set(false);
        seen.checked.set(false);
    }

    /// One person's busy times, as a task that gives up at the request's deadline. The call to
    /// Google itself runs on to its own timeout, still holding the person's lock.
    fn ask(
        &self,
        s: &AppState,
        a: Asked,
        since: Instant,
        fresh: bool,
    ) -> Option<tokio::task::JoinHandle<Option<Busy>>> {
        let setup = self.0.clone()?;
        let token = s
            .seal
            .as_ref()
            .and_then(|k| opened(k, &a.person, &a.sealed));
        let db = s.db.clone();
        let memory = lock(&setup.people)
            .entry(a.person.clone())
            .or_default()
            .clone();
        let deadline = tokio::time::Instant::from_std(since + TIMEOUT);
        Some(tokio::spawn(async move {
            let Some(token) = token else {
                // A new `HW_SECRET` after a move or reinstall: connecting again is the only way.
                mark(&db, a.connection, "cannot_open_key").await;
                return None;
            };
            let mut m = tokio::time::timeout_at(deadline, memory.lock_owned())
                .await
                .ok()?;
            if m.connection != a.connection {
                *m = Memory {
                    connection: a.connection,
                    ..Memory::default()
                };
            }
            m.kept.retain(|k| k.asked.elapsed() < KEPT);
            let covers = |k: &&Kept| k.from <= a.from && a.to <= k.to;
            let held = if fresh {
                // A write takes an answer asked after it arrived. A young older one will do only
                // to refuse, so confirms sent again and again don't each call Google.
                m.kept.iter().rev().find(covers).filter(|k| {
                    k.asked >= since
                        || k.asked.elapsed() < KEPT_FAILED
                            && k.busy
                                .as_ref()
                                .is_none_or(|b| !overlapping(b, a.from, a.to).is_empty())
                })
            } else {
                // A view takes anything young.
                m.kept
                    .iter()
                    .rev()
                    .filter(covers)
                    .find(|k| k.busy.is_some() || k.asked.elapsed() < KEPT_FAILED)
            };
            if let Some(k) = held {
                return k.busy.as_ref().map(|b| overlapping(b, a.from, a.to));
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            let (from, to) = if fresh {
                (a.from, a.to)
            } else {
                let from = a.from.div_euclid(DAY) * DAY;
                (
                    from,
                    ((a.to.div_euclid(DAY) + 1) * DAY).max(from + VIEW_SPAN),
                )
            };
            let work = tokio::spawn(async move {
                let asked = Instant::now();
                let busy = fetch(&setup, &db, a.connection, token, &mut m.access, from, to).await;
                noted(&db, a.connection, busy.is_some()).await;
                let answer = busy.as_ref().map(|b| overlapping(b, a.from, a.to));
                if m.kept.len() >= 32 {
                    m.kept.remove(0);
                }
                m.kept.push(Kept {
                    from,
                    to,
                    asked,
                    busy,
                });
                answer
            });
            tokio::time::timeout_at(deadline, work).await.ok()?.ok()?
        }))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn fetch(
    setup: &Arc<Setup>,
    db: &db::Db,
    connection: i64,
    refresh: Secret,
    access: &mut Option<(Secret, Instant)>,
    from: i64,
    to: i64,
) -> Option<Busy> {
    let refresh = Arc::new(refresh);
    // A second round only after a refused access token.
    for _ in 0..2 {
        let token = match access.take().filter(|(_, until)| Instant::now() < *until) {
            Some(held) => held,
            None => {
                let (setup, refresh) = (setup.clone(), refresh.clone());
                let said = tokio::task::spawn_blocking(move || {
                    setup.token(vec![
                        ("grant_type", "refresh_token"),
                        ("refresh_token", &refresh.0),
                    ])
                })
                .await
                .ok()?;
                match said {
                    Said::Yes(v) => {
                        let token = v["access_token"].as_str().filter(|t| !t.is_empty())?;
                        let lasts = v["expires_in"].as_u64().unwrap_or(0).min(3600);
                        let until = Instant::now() + Duration::from_secs(lasts.saturating_sub(60));
                        (Secret(token.to_owned()), until)
                    }
                    Said::Revoked => {
                        mark(db, connection, "invalid_grant").await;
                        return None;
                    }
                    Said::No => return None,
                }
            }
        };
        let setup = setup.clone();
        let (token, answer) = tokio::task::spawn_blocking(move || {
            let answer = setup.free_busy(&token.0.0, from, to);
            (token, answer)
        })
        .await
        .ok()?;
        match answer {
            Ok(busy) => {
                *access = Some(token);
                return Some(busy);
            }
            Err(true) => {}
            Err(false) => {
                *access = Some(token);
                return None;
            }
        }
    }
    None
}

async fn mark(db: &db::Db, connection: i64, code: &'static str) {
    let now = now_ms();
    let _ = db
        .call(move |c| needs_attention(c, connection, code, now))
        .await;
}

/// Keeps whether the last question about a connection that still stands was answered, so Today
/// and Hours can say when it can't be read: Google's calendar service off, a quota, a wrong
/// client. A refused token is `needs_attention`'s. Writes only when that changes.
async fn noted(db: &db::Db, connection: i64, read: bool) {
    let code = (!read).then_some("unread");
    let _ = db
        .call(move |c| {
            c.execute(
                "UPDATE google_connections SET last_error_code = ?1
                 WHERE id = ?2 AND state = 'connected' AND last_error_code IS NOT ?1",
                params![code, connection],
            )
        })
        .await;
}

// ---- What a database job knows of Google -----------------------------------------------------

struct Asked {
    person: String,
    connection: i64,
    sealed: Vec<u8>,
    from: i64,
    to: i64,
}

struct Got {
    person: String,
    connection: i64,
    from: i64,
    to: i64,
    busy: Option<Busy>,
}

/// What one request has heard from Google, and what it found it still needs. A job that is
/// `waiting` saves nothing: it runs again once the answers are in.
pub struct Seen {
    ignore: bool,
    /// For a write: nothing asked before the request arrived will do.
    fresh: bool,
    since: Instant,
    rounds: u8,
    got: Vec<Got>,
    wanted: RefCell<Vec<Asked>>,
    blind: Cell<bool>,
    checked: Cell<bool>,
}

/// For views: answers up to a minute old do.
impl Default for Seen {
    fn default() -> Self {
        Seen {
            ignore: false,
            fresh: false,
            since: Instant::now(),
            rounds: 0,
            got: Vec::new(),
            wanted: RefCell::default(),
            blind: Cell::default(),
            checked: Cell::default(),
        }
    }
}

impl Seen {
    /// For booking and moving: asked now.
    pub fn fresh() -> Seen {
        Seen {
            fresh: true,
            ..Seen::default()
        }
    }

    /// For reading something that offers no time and takes none.
    pub fn ignore() -> Seen {
        Seen {
            ignore: true,
            ..Seen::default()
        }
    }

    pub fn waiting(&self) -> bool {
        !self.wanted.borrow().is_empty()
    }

    /// Someone had to be left out and nobody could be checked.
    pub fn nobody(&self) -> bool {
        self.blind.get() && !self.checked.get()
    }

    /// When a person is busy in Google within `[from, to)`: nothing for someone with no calendar
    /// connected. `None` is no answer, yet or at all: leave them out.
    pub fn busy(
        &self,
        c: &Connection,
        person: &str,
        from: i64,
        to: i64,
    ) -> rusqlite::Result<Option<Vec<(i64, i64)>>> {
        let answer = self.look(c, person, from, to)?;
        match answer {
            Some(_) => self.checked.set(true),
            None => self.blind.set(true),
        }
        Ok(answer)
    }

    fn look(
        &self,
        c: &Connection,
        person: &str,
        from: i64,
        to: i64,
    ) -> rusqlite::Result<Option<Busy>> {
        if self.ignore {
            return Ok(Some(Vec::new()));
        }
        let heard = || self.got.iter().filter(|g| g.person == person);
        let Some(now) = linked(c, person)? else {
            // Disconnected since Google was asked: this request no longer knows.
            return Ok(heard().next().is_none().then(Vec::new));
        };
        if now.state != "connected" || heard().any(|g| g.connection != now.id || g.busy.is_none()) {
            return Ok(None);
        }
        if let Some(busy) = heard()
            .find(|g| g.from <= from && to <= g.to)
            .and_then(|g| g.busy.as_ref())
        {
            return Ok(Some(overlapping(busy, from, to)));
        }
        self.wanted.borrow_mut().push(Asked {
            person: person.to_owned(),
            connection: now.id,
            sealed: now.sealed,
            from,
            to,
        });
        Ok(None)
    }
}

/// Runs `work` on the database thread, fetching from Google between runs until it needs nothing
/// more. `work` must save nothing while `seen` is waiting.
pub async fn with<T, F>(s: &AppState, mut seen: Seen, mut work: F) -> Result<T, db::DbError>
where
    T: Send + 'static,
    F: FnMut(&mut Connection, &Seen) -> rusqlite::Result<T> + Send + 'static,
{
    loop {
        let (out, back, again) =
            s.db.call(move |c| {
                let out = work(c, &seen)?;
                Ok((out, seen, work))
            })
            .await?;
        (seen, work) = (back, again);
        if !seen.waiting() {
            return Ok(out);
        }
        s.google.fill(s, &mut seen).await;
    }
}

// ---- Connections ------------------------------------------------------------------------------

pub struct Linked {
    pub id: i64,
    pub account: String,
    pub state: String,
    pub sealed: Vec<u8>,
}

fn label(person: &str) -> String {
    format!("google-refresh:{person}")
}

pub fn seal(key: &SealKey, person: &str, refresh: &str) -> Vec<u8> {
    key.seal_as(&label(person), refresh.as_bytes())
}

pub fn opened(key: &SealKey, person: &str, sealed: &[u8]) -> Option<Secret> {
    key.unseal_as(&label(person), sealed)
        .and_then(|plain| String::from_utf8(plain).ok())
        .map(Secret)
}

pub fn linked(c: &Connection, person: &str) -> rusqlite::Result<Option<Linked>> {
    c.prepare_cached(
        "SELECT id, account_email, state, secret_sealed FROM google_connections
         WHERE person_email = ?1",
    )?
    .query_row([person], |r| {
        Ok(Linked {
            id: r.get(0)?,
            account: r.get(1)?,
            state: r.get(2)?,
            sealed: r.get(3)?,
        })
    })
    .optional()
}

/// The people whose connection isn't working, and whether only connecting again helps: all of
/// them when this server has no Google. Someone switched off is offered to nobody, so a failed
/// read or a removed token of theirs asks nothing of anyone.
pub fn needing(c: &Connection, set: bool) -> rusqlite::Result<Vec<(String, bool)>> {
    c.prepare_cached(
        "SELECT g.person_email, g.state != 'connected' OR NOT ?1
         FROM google_connections g LEFT JOIN calendar_people p ON p.email = g.person_email
         WHERE (g.state != 'connected' OR NOT ?1 OR g.last_error_code IS NOT NULL)
           AND (coalesce(p.takes_bookings, 0) = 1
             OR NOT (g.last_error_code IS 'removed' OR (?1 AND g.state = 'connected')))
         ORDER BY g.person_email",
    )?
    .query_map([set], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// An admin saved someone else as not taking bookings, which is all HighWest ever hears of a
/// person leaving: their token goes. The row stays, needing reconnecting, so switching them on
/// again never offers a time nobody checked. Answers with the token that was sealed.
pub fn let_go(
    c: &Connection,
    person: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Option<Vec<u8>>> {
    let tx = db::unit(c)?;
    tx.execute(
        "DELETE FROM google_states WHERE person_email = ?1",
        [person],
    )?;
    let had = linked(&tx, person)?
        .map(|l| l.sealed)
        .filter(|sealed| !sealed.is_empty());
    if had.is_some() {
        tx.execute(
            "UPDATE google_connections SET secret_sealed = x'', state = 'needs_attention',
               last_error_code = 'removed' WHERE person_email = ?1",
            [person],
        )?;
        db::activity(
            &tx,
            actor,
            "removed Google Calendar access",
            "calendar",
            person,
            now,
        )?;
    }
    tx.commit()?;
    Ok(had)
}

/// Replaces whatever the person had.
pub fn connect(
    c: &Connection,
    person: &str,
    account: &str,
    sealed: &[u8],
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = db::unit(c)?;
    tx.execute(
        "DELETE FROM google_connections WHERE person_email = ?1",
        [person],
    )?;
    tx.execute(
        "INSERT INTO google_connections (person_email, account_email, secret_sealed, connected_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![person, account, sealed, now],
    )?;
    db::activity(
        &tx,
        actor,
        "connected Google Calendar",
        "calendar",
        person,
        now,
    )?;
    tx.commit()
}

/// Removes the connection and anything started, answering with what was sealed.
pub fn disconnect(
    c: &Connection,
    person: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Option<Vec<u8>>> {
    let tx = db::unit(c)?;
    let had = linked(&tx, person)?.map(|l| l.sealed);
    tx.execute(
        "DELETE FROM google_states WHERE person_email = ?1",
        [person],
    )?;
    if had.is_some() {
        tx.execute(
            "DELETE FROM google_connections WHERE person_email = ?1",
            [person],
        )?;
        db::activity(
            &tx,
            actor,
            "disconnected Google Calendar",
            "calendar",
            person,
            now,
        )?;
    }
    tx.commit()?;
    Ok(had)
}

fn needs_attention(c: &Connection, id: i64, code: &str, now: i64) -> rusqlite::Result<()> {
    let tx = db::unit(c)?;
    let person: Option<String> = tx
        .query_row(
            "UPDATE google_connections SET state = 'needs_attention', last_error_code = ?1
             WHERE id = ?2 AND state = 'connected' RETURNING person_email",
            params![code, id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(person) = person {
        db::activity(
            &tx,
            "system",
            "marked Google Calendar as needing reconnecting",
            "calendar",
            &person,
            now,
        )?;
    }
    tx.commit()
}

// ---- Connecting -------------------------------------------------------------------------------

/// How long someone has to come back from Google.
pub const STARTED_FOR: i64 = 10 * 60_000;

fn state_hash(state: &str) -> Vec<u8> {
    Sha256::digest(state.as_bytes()).to_vec()
}

pub fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Keeps a started connection: one for each person, the newest.
pub fn start(
    c: &Connection,
    state: &str,
    person: &str,
    verifier: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = db::unit(c)?;
    tx.execute(
        "DELETE FROM google_states WHERE person_email = ?1 OR expires_at <= ?2",
        params![person, now],
    )?;
    tx.execute(
        "INSERT INTO google_states (hash, person_email, challenge, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            state_hash(state),
            person,
            challenge(verifier),
            now + STARTED_FOR
        ],
    )?;
    tx.commit()
}

/// Whether this person, in the browser holding `verifier`, started the connection `state` names
/// and still has time. Changes nothing.
pub fn started(
    c: &Connection,
    state: &str,
    person: &str,
    verifier: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM google_states
           WHERE hash = ?1 AND person_email = ?2 AND challenge = ?3 AND expires_at > ?4)",
        params![state_hash(state), person, challenge(verifier), now],
        |r| r.get(0),
    )
}

/// `started`, and then never again.
pub fn finish(
    c: &Connection,
    state: &str,
    person: &str,
    verifier: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let n = c.execute(
        "DELETE FROM google_states
         WHERE hash = ?1 AND person_email = ?2 AND challenge = ?3 AND expires_at > ?4",
        params![state_hash(state), person, challenge(verifier), now],
    )?;
    Ok(n == 1)
}

/// Why Google's answer to a connection cannot be used.
pub enum Unusable {
    /// The busy-times box was left unticked.
    NotTicked,
    /// More was granted than is asked for.
    TooMuch,
    Incomplete,
}

/// The refresh token and the account's address, if exactly what was asked for was granted.
pub fn granted(answer: &Value) -> Result<(Secret, String), Unusable> {
    let scopes: Vec<&str> = answer["scope"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let known = [
        "openid",
        "email",
        "https://www.googleapis.com/auth/userinfo.email",
        FREE_BUSY,
    ];
    if !scopes.iter().all(|s| known.contains(s)) {
        return Err(Unusable::TooMuch);
    }
    if !scopes.contains(&FREE_BUSY) {
        return Err(Unusable::NotTicked);
    }
    let refresh = answer["refresh_token"].as_str().filter(|t| !t.is_empty());
    // Read, not verified: it came straight from the token address (OpenID Connect 3.1.3.7).
    let account = answer["id_token"]
        .as_str()
        .and_then(|t| t.split('.').nth(1))
        .and_then(|part| URL_SAFE_NO_PAD.decode(part).ok())
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|claims| claims["email"].as_str().map(str::to_owned))
        .filter(|a| !a.is_empty() && a.len() <= 320);
    match (refresh, account) {
        (Some(refresh), Some(account)) if refresh.len() <= 2048 => {
            Ok((Secret(refresh.to_owned()), account))
        }
        _ => Err(Unusable::Incomplete),
    }
}
