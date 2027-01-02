//! Outgoing webhooks: the address rules, signing, the store and the sender.
//!
//! HighWest must never be usable to reach a private address: every attempt checks the address,
//! resolves it, refuses unless every answer is public, and connects only to what it checked.

use crate::db::{self, DbError};
use crate::email::SealKey;
use crate::{AppState, engine, now_ms};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::Mac;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// What a webhook can be told about: type, words, group.
pub const EVENTS: [(&str, &str, &str); 19] = [
    ("contact.created", "New contact", "Contacts"),
    ("contact.updated", "Contact changed", "Contacts"),
    ("contact.tagged", "Contact tagged", "Contacts"),
    ("contact.deleted", "Contact deleted", "Contacts"),
    ("contact.opted_out", "Contact opted out", "Contacts"),
    ("deal.created", "New opportunity", "Opportunities"),
    ("deal.moved", "Opportunity moved", "Opportunities"),
    ("task.created", "New task", "Tasks and notes"),
    ("task.completed", "Task finished", "Tasks and notes"),
    ("note.added", "Note added", "Tasks and notes"),
    ("form.submitted", "Form sent in", "Forms and messages"),
    ("message.received", "Reply received", "Forms and messages"),
    (
        "message.waiting",
        "Message waiting for a person",
        "Forms and messages",
    ),
    ("message.sent", "Message sent", "Forms and messages"),
    ("message.failed", "Message failed", "Forms and messages"),
    ("booking.created", "New booking", "Calendars"),
    ("booking.rescheduled", "Booking moved", "Calendars"),
    ("booking.cancelled", "Booking cancelled", "Calendars"),
    ("workflow.run_ended", "Workflow run ended", "Automation"),
];
pub const EVERYTHING: &str = "*";
pub const TEST: &str = "test.ping";
/// One request is in flight per webhook, so this also bounds how many run at once.
pub const MAX_WEBHOOKS: i64 = 10;
/// A webhook with this many deliveries waiting is turned off.
pub const MAX_WAITING: i64 = 20_000;
/// An import waits at this many, which leaves room for one of its steps and everything else.
pub const NEARLY_FULL: i64 = MAX_WAITING - 2_000;
pub const PAGE: i64 = 50;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// The waits after each failed attempt; the attempt after the last wait is the final one.
pub const RETRIES: [i64; 8] = [
    MINUTE,
    5 * MINUTE,
    30 * MINUTE,
    2 * HOUR,
    6 * HOUR,
    12 * HOUR,
    DAY,
    DAY,
];
pub const ATTEMPTS: i64 = RETRIES.len() as i64 + 1;
const KEPT: i64 = 30 * DAY;
const MAX_BODY: usize = 20 * 1024;
/// Everything read from a receiver: the encrypted set-up and the status and headers.
const MAX_ANSWER: usize = 64 * 1024;
/// At most five a second to one address.
const SPACING: Duration = Duration::from_millis(200);

// ---- Address rules -------------------------------------------------------------

/// The host of an address HighWest may be asked to post to, or the sentence that says why not.
pub fn host_of(url: &str, own: &[String]) -> Result<String, &'static str> {
    const HTTPS: &str = "Use an address that starts with https://.";
    const NUMBER: &str = "Use a name like hooks.example.com, not a number.";
    if url.len() > 2000 {
        return Err("That address is too long.");
    }
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return Err("Check the address. It can't have spaces or unusual characters.");
    }
    let rest = match url.split_at_checked(8) {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https://") => rest,
        _ => return Err(HTTPS),
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return Err("Leave out the name and password before the @.");
    }
    if authority.starts_with('[') {
        return Err(NUMBER);
    }
    let host = match authority.split_once(':') {
        Some((host, "443")) => host,
        Some(_) => return Err("Leave out the number after the colon."),
        None => authority,
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    let named = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && host.contains('.')
        && host.split('.').all(|label| !label.is_empty());
    if !named {
        return Err("Check the address. It needs a full name like hooks.example.com.");
    }
    // Every way of writing a number address ends in a label that is a number, or hex.
    let last = host.rsplit('.').next().unwrap_or_default();
    if last.starts_with("0x") || !last.bytes().any(|b| b.is_ascii_alphabetic()) {
        return Err(NUMBER);
    }
    if own.iter().any(|o| o.trim_end_matches('.') == host) {
        return Err("That address belongs to HighWest. Use your other app's address.");
    }
    Ok(host.to_owned())
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        // A cloud's metadata service on a public-looking number.
        || ip == Ipv4Addr::new(168, 63, 129, 16))
}

fn inner(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let s = ip.segments();
    // NAT64 carries an IPv4 address in its last 32 bits.
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return public_v4(inner(s[6], s[7]));
    }
    // Only global unicast is public: this alone refuses loopback, unspecified, unique-local,
    // link-local, site-local, multicast and the local NAT64 range.
    if s[0] & 0xe000 != 0x2000 {
        return false;
    }
    // 6to4 carries an IPv4 address after its prefix.
    if s[0] == 0x2002 {
        return public_v4(inner(s[1], s[2]));
    }
    // Protocol assignments (Teredo among them) and the documentation ranges.
    let reserved =
        (s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8)) || (s[0] == 0x3fff && s[1] < 0x1000);
    !reserved
}

pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

// ---- The network, and its test stand-in -----------------------------------------------------

pub type Resolve = Arc<dyn Fn(&str) -> io::Result<Vec<IpAddr>> + Send + Sync>;

/// Where a checked address is really connected in a test. It does not exist in a release build.
#[cfg(debug_assertions)]
#[derive(Clone)]
pub struct StandIn {
    pub dial: Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>,
    /// False sends plain HTTP, for a receiver inside the test process.
    pub tls: bool,
}

#[derive(Clone)]
pub struct Net {
    pub resolve: Resolve,
    pub connect: Duration,
    /// The whole attempt, name lookup included.
    pub total: Duration,
    #[cfg(debug_assertions)]
    pub stand_in: Option<StandIn>,
}

impl Default for Net {
    fn default() -> Net {
        Net {
            resolve: Arc::new(|host| Ok((host, 443).to_socket_addrs()?.map(|a| a.ip()).collect())),
            connect: Duration::from_secs(5),
            total: Duration::from_secs(15),
            #[cfg(debug_assertions)]
            stand_in: None,
        }
    }
}

/// The sender's shared state.
#[derive(Default)]
pub struct Hooks {
    pub net: Net,
    /// Tells the sender a delivery may be waiting.
    pub wake: Arc<Notify>,
    /// Webhooks with a request in flight.
    busy: Mutex<HashSet<i64>>,
    /// The "Web request" step's worker shares the network and the shutdown.
    pub web: crate::webstep::Flights,
    /// Tells the fetcher a text may have come with a photo; it shares the network too.
    pub photos: Arc<Notify>,
    /// Tells the notifier a phone may have something to hear.
    pub phones: Arc<Notify>,
    pub(crate) stopping: AtomicBool,
}

impl Hooks {
    pub fn new(net: Net) -> Hooks {
        Hooks {
            net,
            ..Hooks::default()
        }
    }

    pub fn sending(&self) -> bool {
        !self.busy.lock().unwrap().is_empty() || self.web.sending()
    }

    /// On shutdown: nothing new starts, and what is in flight gets a moment to be recorded,
    /// so a receiver that answered is not sent the same event again after the restart.
    pub async fn drain(&self, most: Duration) {
        self.stopping.store(true, Ordering::SeqCst);
        let until = Instant::now() + most;
        while self.sending() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The hosts HighWest must never post to: its own and the sign-in's.
pub fn own_hosts(s: &AppState) -> Vec<String> {
    [s.origin.as_str(), s.statements.url()]
        .iter()
        .filter_map(|url| url.split_once("://"))
        .map(|(_, rest)| {
            let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
            let host = authority.rsplit('@').next().unwrap_or_default();
            host.split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A status and, for 429 and 503, how long the receiver asked us to wait.
    Answered(u16, Option<i64>),
    Unreachable,
    TooSlow,
    NotPublic,
    Certificate,
    /// The signing secret could not be opened.
    NoSecret,
}

impl Outcome {
    fn code(self) -> String {
        match self {
            Outcome::Answered(status, _) => status.to_string(),
            Outcome::Unreachable => "unreachable".into(),
            Outcome::TooSlow => "timeout".into(),
            Outcome::NotPublic => "private".into(),
            Outcome::Certificate => "certificate".into(),
            Outcome::NoSecret => "secret".into(),
        }
    }
}

/// The addresses a name has, only if every one of them is public.
fn checked(net: &Net, host: &str) -> Result<Vec<SocketAddr>, Outcome> {
    let ips = (net.resolve)(host).map_err(|_| Outcome::Unreachable)?;
    if ips.is_empty() {
        return Err(Outcome::Unreachable);
    }
    if !ips.iter().all(|ip| public(*ip)) {
        return Err(Outcome::NotPublic);
    }
    Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, 443)).collect())
}

/// The check made when an address is saved. Every attempt makes it again.
pub async fn check_address(s: &AppState, url: &str) -> Result<(), &'static str> {
    const NOT_FOUND: &str =
        "HighWest couldn't find that address. Check the spelling and try again.";
    let host = host_of(url, &own_hosts(s))?;
    let net = s.hooks.net.clone();
    let limit = net.total;
    let looked = tokio::task::spawn_blocking(move || checked(&net, &host));
    match tokio::time::timeout(limit, looked).await {
        Ok(Ok(Ok(_))) => Ok(()),
        Ok(Ok(Err(Outcome::NotPublic))) => {
            Err("HighWest can't send there because the address isn't a public one.")
        }
        _ => Err(NOT_FOUND),
    }
}

/// The connection's bytes, held to a deadline and a size however slowly or much a receiver sends.
#[derive(Debug)]
struct Bounded {
    io: Box<dyn ureq::ReadWrite>,
    until: Instant,
    left: usize,
}

impl Bounded {
    fn time_left(&self) -> io::Result<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(left)
    }
}

impl Read for Bounded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let time = self.time_left()?;
        if let Some(socket) = self.io.socket() {
            socket.set_read_timeout(Some(time))?;
        }
        if self.left == 0 {
            return Err(io::Error::other("answer too large"));
        }
        let most = buf.len().min(self.left);
        let n = self.io.read(&mut buf[..most])?;
        self.left -= n;
        Ok(n)
    }
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let time = self.time_left()?;
        if let Some(socket) = self.io.socket() {
            socket.set_write_timeout(Some(time))?;
        }
        self.io.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }
}

impl ureq::ReadWrite for Bounded {
    fn socket(&self) -> Option<&std::net::TcpStream> {
        self.io.socket()
    }
}

/// The bundled root certificates, as the provider calls use.
static ROOTS: LazyLock<Arc<ureq::rustls::ClientConfig>> = LazyLock::new(|| {
    use ureq::rustls;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
    .expect("ring supports TLS 1.2 and 1.3")
    .with_root_certificates(roots)
    .with_no_client_auth();
    Arc::new(config)
});

struct Tls {
    until: Instant,
    most: usize,
}

impl ureq::TlsConnector for Tls {
    fn connect(
        &self,
        name: &str,
        io: Box<dyn ureq::ReadWrite>,
    ) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        let io = Box::new(Bounded {
            io,
            until: self.until,
            left: self.most,
        });
        ureq::TlsConnector::connect(&*ROOTS, name, io)
    }
}

/// Why a request got no status, from the chain of errors under it.
pub(crate) fn failure(e: &(dyn std::error::Error + 'static)) -> Outcome {
    let mut next = Some(e);
    while let Some(e) = next {
        if let Some(io) = e.downcast_ref::<io::Error>() {
            if matches!(
                io.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                return Outcome::TooSlow;
            }
            if let Some(ureq::rustls::Error::InvalidCertificate(_)) = io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<ureq::rustls::Error>())
            {
                return Outcome::Certificate;
            }
        }
        next = e.source();
    }
    Outcome::Unreachable
}

/// A one-use agent for `url` on `host`: the name is looked up now, refused unless every answer is
/// public, and connected to nowhere else. At most `most` bytes are read over TLS. Returns the
/// address to ask, which only a test's stand-in changes.
pub(crate) fn pinned(
    net: &Net,
    host: &str,
    url: &str,
    started: Instant,
    most: usize,
) -> Result<(ureq::Agent, String), Outcome> {
    let to = checked(net, host)?;
    let left = net.total.saturating_sub(started.elapsed());
    if left.is_zero() {
        return Err(Outcome::TooSlow);
    }
    #[cfg(debug_assertions)]
    let (to, url) = match &net.stand_in {
        Some(stand) => (
            to.into_iter().map(|a| (stand.dial)(a)).collect::<Vec<_>>(),
            if stand.tls {
                url.to_owned()
            } else {
                format!("http://{}", &url[8..])
            },
        ),
        None => (to, url.to_owned()),
    };
    #[cfg(not(debug_assertions))]
    let url = url.to_owned();
    // A fresh agent each time: no pooled connection, no proxy, no redirect, and a resolver
    // that answers only with what was checked, so a second lookup cannot swap the address.
    let agent = ureq::AgentBuilder::new()
        .resolver(move |_: &str| Ok(to.clone()))
        .try_proxy_from_env(false)
        .redirects(0)
        .max_idle_connections(0)
        .timeout_connect(net.connect.min(left))
        .timeout(left)
        .tls_connector(Arc::new(Tls {
            until: started + net.total,
            most,
        }))
        .user_agent("HighWest")
        .build();
    Ok((agent, url))
}

/// One attempt, blocking: check the address, then post to the addresses just checked and to
/// nothing else. The answer's body is never read.
fn attempt(
    net: &Net,
    own: &[String],
    url: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Outcome {
    let started = Instant::now();
    let Ok(host) = host_of(url, own) else {
        return Outcome::NotPublic;
    };
    let (agent, url) = match pinned(net, &host, url, started, MAX_ANSWER) {
        Ok(ready) => ready,
        Err(why) => return why,
    };
    let mut request = agent.post(&url).set("Content-Type", "application/json");
    for (name, value) in headers {
        request = request.set(name, value);
    }
    match request.send_string(body) {
        Ok(res) | Err(ureq::Error::Status(_, res)) => {
            let status = res.status();
            let after = matches!(status, 429 | 503)
                .then(|| res.header("retry-after")?.trim().parse::<u32>().ok())
                .flatten()
                .map(|seconds| (i64::from(seconds) * 1000).min(DAY));
            Outcome::Answered(status, after)
        }
        Err(ureq::Error::Transport(t)) => failure(&t),
    }
}

// ---- Signing (the Standard Webhooks scheme) -------------------------------------

pub fn new_secret() -> String {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).expect("system randomness");
    format!("whsec_{}", B64.encode(b))
}

/// The `webhook-signature` value for one attempt.
pub fn signature(secret: &str, id: &str, seconds: i64, body: &str) -> Option<String> {
    let key = B64.decode(secret.strip_prefix("whsec_")?).ok()?;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key).ok()?;
    mac.update(format!("{id}.{seconds}.{body}").as_bytes());
    Some(format!("v1,{}", B64.encode(mac.finalize().into_bytes())))
}

fn label(webhook: i64) -> String {
    format!("webhook:{webhook}")
}

// ---- The store ------------------------------------------------------------------------------

pub struct Webhook {
    pub id: i64,
    pub url: String,
    pub events: Vec<String>,
    pub on: bool,
    pub off_reason: Option<String>,
}

const SELECT: &str = "SELECT id, url, events, state = 'on', off_reason FROM webhooks";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Webhook> {
    Ok(Webhook {
        id: r.get(0)?,
        url: r.get(1)?,
        events: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
        on: r.get(3)?,
        off_reason: r.get(4)?,
    })
}

pub fn all(c: &Connection) -> rusqlite::Result<Vec<Webhook>> {
    c.prepare(&format!("{SELECT} ORDER BY id"))?
        .query_map([], row)?
        .collect()
}

pub fn one(c: &Connection, id: i64) -> rusqlite::Result<Option<Webhook>> {
    c.query_row(&format!("{SELECT} WHERE id = ?1"), [id], row)
        .optional()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    Yes(i64),
    Taken,
    Full,
    Missing,
}

fn note(c: &Connection, actor: &str, what: &str, id: i64, now: i64) -> rusqlite::Result<()> {
    // The address itself stays out of the activity log: many carry a password of their own.
    db::activity(c, actor, what, &format!("webhook:{id}"), "", now)
}

fn duplicate(r: rusqlite::Result<usize>) -> rusqlite::Result<Option<usize>> {
    match r {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Ok(None)
        }
        r => r.map(Some),
    }
}

/// Saves a checked address with its secret sealed under its own row id, in one transaction.
pub fn add(
    c: &Connection,
    url: &str,
    events: &[String],
    secret: &str,
    seal: &SealKey,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Saved> {
    let tx = c.unchecked_transaction()?;
    let count: i64 = tx.query_row("SELECT count(*) FROM webhooks", [], |r| r.get(0))?;
    if count >= MAX_WEBHOOKS {
        return Ok(Saved::Full);
    }
    let made = tx.execute(
        "INSERT INTO webhooks (url, events, secret_sealed, created_by, created_at, updated_at)
         VALUES (?1, ?2, x'00', ?3, ?4, ?4)",
        params![url, json!(events).to_string(), actor, now],
    );
    if duplicate(made)?.is_none() {
        return Ok(Saved::Taken);
    }
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE webhooks SET secret_sealed = ?1 WHERE id = ?2",
        params![seal.seal_as(&label(id), secret.as_bytes()), id],
    )?;
    note(&tx, actor, "added a webhook", id, now)?;
    tx.commit()?;
    Ok(Saved::Yes(id))
}

pub fn save(
    c: &Connection,
    id: i64,
    url: &str,
    events: &[String],
    actor: &str,
    now: i64,
) -> rusqlite::Result<Saved> {
    let tx = c.unchecked_transaction()?;
    // A new address has had no success of its own yet.
    let changed = tx.execute(
        "UPDATE webhooks SET succeeded_at = CASE WHEN url = ?1 THEN succeeded_at END,
           url = ?1, events = ?2, updated_at = ?3 WHERE id = ?4",
        params![url, json!(events).to_string(), now, id],
    );
    match duplicate(changed)? {
        None => Ok(Saved::Taken),
        Some(0) => Ok(Saved::Missing),
        Some(_) => {
            note(&tx, actor, "changed a webhook", id, now)?;
            tx.commit()?;
            Ok(Saved::Yes(id))
        }
    }
}

fn stop(c: &Connection, id: i64, why: &str, now: i64) -> rusqlite::Result<bool> {
    let n = c.execute(
        "UPDATE webhooks SET state = 'off', off_reason = ?1, updated_at = ?2 WHERE id = ?3 AND state = 'on'",
        params![why, now, id],
    )?;
    c.execute(
        "UPDATE webhook_deliveries SET state = 'not_sent', due_at = NULL WHERE webhook_id = ?1 AND state = 'waiting'",
        [id],
    )?;
    Ok(n == 1)
}

/// The webhooks HighWest turned off itself, which Today tells admins about.
pub fn stopped(c: &Connection) -> rusqlite::Result<Vec<i64>> {
    c.prepare_cached("SELECT id FROM webhooks WHERE off_reason != 'person' ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect()
}

/// Turns off every webhook whose queue has reached the cap, one with a request in flight too.
// shortcut: counts up to the cap each time; keep a count per webhook if long queues slow claiming.
fn stop_full(c: &Connection, now: i64) -> rusqlite::Result<()> {
    let full: Vec<i64> = c
        .prepare_cached(
            "SELECT w.id FROM webhooks w WHERE w.state = 'on' AND EXISTS (SELECT 1 FROM webhook_deliveries d
               WHERE d.webhook_id = w.id AND d.state = 'waiting' LIMIT 1 OFFSET ?1)",
        )?
        .query_map([MAX_WAITING - 1], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in full {
        if stop(c, id, "full", now)? {
            note(
                c,
                "system",
                "turned off a webhook with too many messages waiting",
                id,
                now,
            )?;
        }
    }
    Ok(())
}

/// Whether an import that began at `since` may queue more without filling a queue. It waits for a
/// webhook with a long queue until an hour has passed with nothing getting through; that one is
/// then left to fill up and be turned off.
pub fn has_room(c: &Connection, since: i64, now: i64) -> rusqlite::Result<bool> {
    c.prepare_cached(
        "SELECT NOT EXISTS (SELECT 1 FROM webhooks w WHERE w.state = 'on'
           AND max(coalesce(w.succeeded_at, 0), ?1) > ?2
           AND EXISTS (SELECT 1 FROM webhook_deliveries d
             WHERE d.webhook_id = w.id AND d.state = 'waiting' LIMIT 1 OFFSET ?3))",
    )?
    .query_row(params![since, now - HOUR, NEARLY_FULL - 1], |r| r.get(0))
}

/// The newest delivery there is, for `one_each`.
pub fn newest(c: &Connection) -> rusqlite::Result<i64> {
    c.prepare_cached("SELECT coalesce(max(id), 0) FROM webhook_deliveries")?
        .query_row([], |r| r.get(0))
}

/// Of what an imported row queued after `newest`, keeps the first delivery to each webhook about
/// a contact: its body, built when it is sent, has all the row gave them, tags included. That
/// they opted out is not in it, so it stays a delivery of its own.
pub fn one_each(c: &Connection, newest: i64) -> rusqlite::Result<()> {
    if self::newest(c)? == newest {
        return Ok(());
    }
    c.prepare_cached(
        "DELETE FROM webhook_deliveries WHERE id > ?1 AND id NOT IN (
           SELECT min(id) FROM webhook_deliveries WHERE id > ?1
           GROUP BY webhook_id, contact_id, type = 'contact.opted_out')",
    )?
    .execute([newest])?;
    Ok(())
}

/// Tells no webhook of what the same transaction wrote after `newest`.
pub fn say_nothing(c: &Connection, newest: i64) -> rusqlite::Result<()> {
    c.prepare_cached("DELETE FROM webhook_deliveries WHERE id > ?1")?
        .execute([newest])?;
    Ok(())
}

pub fn turn_off(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    if stop(&tx, id, "person", now)? {
        note(&tx, actor, "turned off a webhook", id, now)?;
    }
    tx.commit()
}

/// Starts again with new events: what was waiting when it stopped stays unsent.
pub fn turn_on(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE webhooks SET state = 'on', off_reason = NULL, updated_at = ?1 WHERE id = ?2 AND state = 'off'",
        params![now, id],
    )?;
    if n == 1 {
        note(&tx, actor, "turned on a webhook", id, now)?;
    }
    tx.commit()
}

pub fn delete(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    if tx.execute("DELETE FROM webhooks WHERE id = ?1", [id])? == 1 {
        note(&tx, actor, "deleted a webhook", id, now)?;
    }
    tx.commit()
}

/// Queues a delivery that was not made once more, as the same message: the same `webhook-id`,
/// type, time and ids, to wherever the webhook points now. A delivery already waiting or made is
/// left alone, so asking twice sends once. False when the webhook is off or gone.
pub fn send_again(c: &Connection, webhook: i64, delivery: i64, now: i64) -> rusqlite::Result<bool> {
    let on = one(c, webhook)?.is_some_and(|w| w.on);
    if on {
        c.execute(
            "UPDATE webhook_deliveries SET state = 'waiting', attempts = 0, result = NULL, due_at = ?1, queued_at = ?1
             WHERE id = ?2 AND webhook_id = ?3 AND state IN ('gave_up', 'not_sent')",
            params![now, delivery, webhook],
        )?;
    }
    Ok(on)
}

pub fn queue_test(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO webhook_deliveries (webhook_id, msg_id, type, actor, created_at, due_at)
         SELECT id, 'msg_' || lower(hex(randomblob(16))), ?1, ?2, ?3, ?3 FROM webhooks WHERE id = ?4 AND state = 'on'",
        params![TEST, actor, now, id],
    )?;
    Ok(())
}

/// Whether a delivery has had no answer yet and one is still to be expected.
pub fn unanswered(c: &Connection, delivery: i64) -> rusqlite::Result<bool> {
    Ok(!crate::engine::paused(c)?
        && c.query_row(
            "SELECT result IS NULL AND state = 'waiting' FROM webhook_deliveries WHERE id = ?1",
            [delivery],
            |r| r.get(0),
        )?)
}

/// The webhooks whose last answered delivery did not get through.
pub fn failing(c: &Connection) -> rusqlite::Result<HashSet<i64>> {
    c.prepare(
        "SELECT w.id FROM webhooks w WHERE (
           SELECT d.state != 'delivered' FROM webhook_deliveries d
           WHERE d.webhook_id = w.id AND d.result IS NOT NULL ORDER BY d.id DESC LIMIT 1)",
    )?
    .query_map([], |r| r.get(0))?
    .collect()
}

pub struct Delivery {
    pub id: i64,
    pub kind: String,
    pub created_at: i64,
    pub state: String,
    pub attempts: i64,
    pub due_at: Option<i64>,
    pub result: Option<String>,
    pub contact_id: Option<i64>,
    /// The contact's name now; none once they are deleted. The log itself keeps no name.
    pub contact: Option<String>,
}

/// One page of a webhook's log, newest first, and one more row when there are older ones.
pub fn log(c: &Connection, webhook: i64, before: i64) -> rusqlite::Result<Vec<Delivery>> {
    c.prepare(
        "SELECT d.id, d.type, d.created_at, d.state, d.attempts, d.due_at, d.result, d.contact_id,
           CASE WHEN k.id IS NOT NULL THEN
             coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, 'Contact') END
         FROM webhook_deliveries d LEFT JOIN contacts k ON k.id = d.contact_id
         WHERE d.webhook_id = ?1 AND d.id < ?2 ORDER BY d.id DESC LIMIT ?3",
    )?
    .query_map(params![webhook, before, PAGE + 1], |r| {
        Ok(Delivery {
            id: r.get(0)?,
            kind: r.get(1)?,
            created_at: r.get(2)?,
            state: r.get(3)?,
            attempts: r.get(4)?,
            due_at: r.get(5)?,
            result: r.get(6)?,
            contact_id: r.get(7)?,
            contact: r.get(8)?,
        })
    })?
    .collect()
}

/// The earliest delivery waiting at a webhook that is on and has nothing in flight.
fn next_due_of(c: &Connection, busy: &HashSet<i64>) -> rusqlite::Result<Option<i64>> {
    let mut st = c.prepare_cached(
        "SELECT w.id, (SELECT min(due_at) FROM webhook_deliveries d WHERE d.webhook_id = w.id AND d.state = 'waiting')
         FROM webhooks w WHERE w.state = 'on'",
    )?;
    let rows = st.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
    })?;
    let mut earliest: Option<i64> = None;
    for r in rows {
        let (id, due) = r?;
        if let Some(due) = due
            && !busy.contains(&id)
        {
            earliest = Some(earliest.map_or(due, |e| e.min(due)));
        }
    }
    Ok(earliest)
}

/// For `/_bw/wake-at`: the earliest delivery or retry waiting to be made.
pub fn next_due(c: &Connection) -> rusqlite::Result<Option<i64>> {
    next_due_of(c, &HashSet::new())
}

// ---- Payload -------------------------------------------------------------------

/// Everything about a customer that leaves in a webhook is chosen here, and only here.
/// Never message, note or form text, and never a key or secret.
fn contact_data(c: &Connection, id: i64) -> rusqlite::Result<Value> {
    let Some(k) = db::contact(c, id)? else {
        return Ok(json!({ "id": id }));
    };
    let tags = c
        .prepare_cached("SELECT tag FROM contact_tags WHERE contact_id = ?1 ORDER BY tag")?
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "id": id, "untrusted": {
        "firstName": k.first_name, "lastName": k.last_name, "email": k.email,
        "phone": k.phone, "company": k.company, "tags": tags,
    } }))
}

fn deal_data(c: &Connection, id: i64) -> rusqlite::Result<Value> {
    let Some(deal) = db::deal(c, id)? else {
        return Ok(json!({ "id": id }));
    };
    let kind = db::stage(c, deal.stage_id)?.map(|s| s.kind);
    Ok(
        json!({ "id": id, "stageId": deal.stage_id, "stageKind": kind, "untrusted": { "title": deal.title } }),
    )
}

/// What is said about a task, note, message, booking or run: ids, a message's channel, and how a
/// run ended. Never a title, text or time. A record that is gone is its id alone.
fn record_data(c: &Connection, of: &str, id: i64) -> rusqlite::Result<Value> {
    let found = match of {
        "message" => c
            .query_row("SELECT channel FROM messages WHERE id = ?1", [id], |r| {
                Ok(json!({ "id": id, "channel": r.get::<_, String>(0)? }))
            })
            .optional()?,
        "run" => c
            .query_row(
                "SELECT workflow_id, state FROM runs WHERE id = ?1",
                [id],
                |r| {
                    Ok(json!({ "id": id, "workflowId": r.get::<_, i64>(0)?, "state": r.get::<_, String>(1)? }))
                },
            )
            .optional()?,
        _ => None,
    };
    Ok(found.unwrap_or_else(|| json!({ "id": id })))
}

/// A claimed attempt: everything the request needs, built from the data as it is now.
struct Job {
    webhook: i64,
    delivery: i64,
    url: String,
    sealed: Vec<u8>,
    msg_id: String,
    body: String,
    attempts: i64,
}

fn body_of(c: &Connection, delivery: i64, origin: &str) -> rusqlite::Result<(String, String)> {
    let (msg_id, kind, contact, deal, form, channel, actor, at, record) = c.query_row(
        "SELECT msg_id, type, contact_id, deal_id, form_id, channel, coalesce(nullif(actor, ''), 'system'), created_at, record_id
         FROM webhook_deliveries WHERE id = ?1",
        [delivery],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<i64>>(8)?,
            ))
        },
    )?;
    let created = jiff::Timestamp::from_second(at / 1000)
        .map(|t| t.to_string())
        .unwrap_or_default();
    let mut body =
        json!({ "id": msg_id, "type": kind, "createdAt": created, "by": actor, "data": {} });
    if let Some(id) = contact {
        body["url"] = format!("{origin}/contacts/{id}").into();
        body["data"]["contact"] = contact_data(c, id)?;
    }
    if let Some(id) = deal {
        body["data"]["deal"] = deal_data(c, id)?;
    }
    if let Some(id) = form {
        body["data"]["form"] = json!({ "id": id });
    }
    if let Some(channel) = channel {
        // Only a reply whose sender the provider vouched for writes the event.
        body["data"]["message"] = json!({ "channel": channel, "senderChecked": true });
    }
    if let Some(record) = record {
        // The type names its record, except a run's.
        let of = match kind.split('.').next().unwrap_or_default() {
            "workflow" => "run",
            of => of,
        };
        body["data"][of] = record_data(c, of, record)?;
    }
    if body.to_string().len() > MAX_BODY {
        for (key, id) in [("contact", contact), ("deal", deal)] {
            if let Some(id) = id {
                body["data"][key] = json!({ "id": id });
            }
        }
    }
    Ok((msg_id, body.to_string()))
}

// ---- The sender ----------------------------------------------------------------

/// Takes the next due delivery of every webhook with nothing in flight. The attempt is counted
/// and the next one scheduled before anything is sent, so a crash mid-request waits its turn.
fn claim(
    c: &Connection,
    busy: &mut HashSet<i64>,
    origin: &str,
    now: i64,
) -> rusqlite::Result<Vec<Job>> {
    let tx = c.unchecked_transaction()?;
    // Before the hold below: events keep queueing while nothing is sent.
    stop_full(&tx, now)?;
    // Held after a restore until an admin resumes (CRM 6.6).
    if engine::paused(&tx)? {
        tx.commit()?;
        return Ok(Vec::new());
    }
    tx.execute(
        "DELETE FROM webhook_deliveries WHERE state != 'waiting' AND created_at < ?1",
        [now - KEPT],
    )?;
    let due: Vec<(i64, i64, i64, String, Vec<u8>)> = tx
        .prepare_cached(
            "SELECT w.id, d.id, d.attempts, w.url, w.secret_sealed FROM webhooks w
             JOIN webhook_deliveries d ON d.id = (SELECT id FROM webhook_deliveries
               WHERE webhook_id = w.id AND state = 'waiting' AND due_at <= ?1 ORDER BY due_at, id LIMIT 1)
             WHERE w.state = 'on'",
        )?
        .query_map([now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut jobs = Vec::new();
    for (webhook, delivery, attempts, url, sealed) in due {
        if busy.contains(&webhook) {
            continue;
        }
        // The last attempt was cut off before its answer was recorded.
        if attempts >= ATTEMPTS {
            give_up(&tx, webhook, delivery, &url, now)?;
            continue;
        }
        let attempts = attempts + 1;
        let wait = RETRIES
            .get(attempts as usize - 1)
            .copied()
            .unwrap_or(MINUTE);
        tx.execute(
            "UPDATE webhook_deliveries SET attempts = ?1, due_at = ?2 WHERE id = ?3",
            params![attempts, now + wait, delivery],
        )?;
        let (msg_id, body) = body_of(&tx, delivery, origin)?;
        jobs.push(Job {
            webhook,
            delivery,
            url,
            sealed,
            msg_id,
            body,
            attempts,
        });
    }
    tx.commit()?;
    busy.extend(jobs.iter().map(|j| j.webhook));
    Ok(jobs)
}

/// A delivery that will not be tried again, and the webhook with it when nothing has got
/// through to that address since the delivery was queued.
fn give_up(
    c: &Connection,
    webhook: i64,
    delivery: i64,
    url: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let n = c.execute(
        "UPDATE webhook_deliveries SET state = 'gave_up', due_at = NULL WHERE id = ?1 AND state = 'waiting'",
        [delivery],
    )?;
    let dead: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM webhooks w JOIN webhook_deliveries d ON d.webhook_id = w.id
         WHERE w.id = ?1 AND w.url = ?2 AND d.id = ?3 AND coalesce(w.succeeded_at, -1) < coalesce(d.queued_at, d.created_at))",
        params![webhook, url, delivery],
        |r| r.get(0),
    )?;
    if n == 1 && dead && stop(c, webhook, "failing", now)? {
        note(
            c,
            "system",
            "turned off a webhook that kept failing",
            webhook,
            now,
        )?;
    }
    Ok(())
}

fn record(c: &Connection, job: &Job, outcome: Outcome, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    // False when Send again queued the delivery afresh while this try was out: only an answer
    // that it arrived still counts for it.
    let current = tx.execute(
        "UPDATE webhook_deliveries SET result = ?1 WHERE id = ?2 AND attempts = ?3",
        params![outcome.code(), job.delivery, job.attempts],
    )? == 1;
    // What is said about an address that has since been changed says nothing about the new one.
    let same: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM webhooks WHERE id = ?1 AND url = ?2)",
        params![job.webhook, job.url],
        |r| r.get(0),
    )?;
    match outcome {
        Outcome::Answered(200..300, _) => {
            // True even if the webhook was turned off while the request was out.
            tx.execute(
                "UPDATE webhook_deliveries SET state = 'delivered', due_at = NULL, result = ?2 WHERE id = ?1",
                params![job.delivery, outcome.code()],
            )?;
            tx.execute(
                "UPDATE webhooks SET succeeded_at = ?1 WHERE id = ?2 AND url = ?3",
                params![now, job.webhook, job.url],
            )?;
        }
        Outcome::Answered(410, _) if same => {
            tx.execute(
                "UPDATE webhook_deliveries SET state = 'gave_up', due_at = NULL WHERE id = ?1 AND state = 'waiting'",
                [job.delivery],
            )?;
            if stop(&tx, job.webhook, "gone", now)? {
                note(
                    &tx,
                    "system",
                    "turned off a webhook whose address is gone",
                    job.webhook,
                    now,
                )?;
            }
        }
        Outcome::NoSecret => {
            if stop(&tx, job.webhook, "secret", now)? {
                note(
                    &tx,
                    "system",
                    "turned off a webhook it could not sign for",
                    job.webhook,
                    now,
                )?;
            }
        }
        _ if !current => {}
        _ if job.attempts >= ATTEMPTS => give_up(&tx, job.webhook, job.delivery, &job.url, now)?,
        _ => {
            let wait = RETRIES[job.attempts as usize - 1];
            let mut b = [0u8; 4];
            getrandom::getrandom(&mut b).expect("system randomness");
            let jitter = i64::from(u32::from_le_bytes(b)) % (wait / 10);
            let asked = match outcome {
                Outcome::Answered(_, Some(after)) => after,
                _ => 0,
            };
            tx.execute(
                "UPDATE webhook_deliveries SET due_at = ?1 WHERE id = ?2 AND state = 'waiting'",
                params![now + (wait + jitter).max(asked), job.delivery],
            )?;
        }
    }
    tx.commit()
}

/// Frees the webhook when its attempt ends, however it ends.
struct InFlight(Arc<AppState>, i64);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.hooks.busy.lock().unwrap().remove(&self.1);
        self.0.hooks.wake.notify_one();
    }
}

async fn deliver(s: Arc<AppState>, job: Job, now: i64, flight: InFlight) {
    let started = Instant::now();
    let secret = s
        .seal
        .as_ref()
        .and_then(|k| k.unseal_as(&label(job.webhook), &job.sealed))
        .and_then(|plain| String::from_utf8(plain).ok());
    let seconds = now / 1000;
    let signed = secret.and_then(|k| signature(&k, &job.msg_id, seconds, &job.body));
    let mut running = None;
    let outcome = match signed {
        None => Outcome::NoSecret,
        Some(signed) => {
            let headers = [
                ("webhook-id", job.msg_id.clone()),
                ("webhook-timestamp", seconds.to_string()),
                ("webhook-signature", signed),
            ];
            let net = s.hooks.net.clone();
            // The request's own limits end first; this one also covers a name lookup that hangs.
            let limit = net.total + Duration::from_secs(1);
            let (own, url, body) = (own_hosts(&s), job.url.clone(), job.body.clone());
            let mut task =
                tokio::task::spawn_blocking(move || attempt(&net, &own, &url, &headers, &body));
            match tokio::time::timeout(limit, &mut task).await {
                Ok(done) => done.unwrap_or(Outcome::Unreachable),
                Err(_) => {
                    running = Some(task);
                    Outcome::TooSlow
                }
            }
        }
    };
    let at = now + started.elapsed().as_millis() as i64;
    // If this fails the claim already scheduled the next attempt.
    let _ = s.db.call(move |c| record(c, &job, outcome, at)).await;
    // A thread still stuck keeps its webhook busy, so threads never pile up behind one address.
    if let Some(task) = running {
        let _ = task.await;
    }
    tokio::time::sleep(SPACING.saturating_sub(started.elapsed())).await;
    drop(flight);
}

async fn start_due(s: &Arc<AppState>, now: i64) -> Result<Vec<JoinHandle<()>>, DbError> {
    if s.hooks.stopping.load(Ordering::SeqCst) {
        return Ok(Vec::new());
    }
    let shared = s.clone();
    let jobs =
        s.db.call(move |c| {
            claim(
                c,
                &mut shared.hooks.busy.lock().unwrap(),
                &shared.origin,
                now,
            )
        })
        .await?;
    Ok(jobs
        .into_iter()
        .map(|job| {
            let flight = InFlight(s.clone(), job.webhook);
            tokio::spawn(deliver(s.clone(), job, now, flight))
        })
        .collect())
}

/// One due delivery for every webhook, waited for. Returns how many were attempted.
pub async fn pass(s: &Arc<AppState>, now: i64) -> Result<usize, DbError> {
    let started = start_due(s, now).await?;
    let n = started.len();
    for task in started {
        let _ = task.await;
    }
    Ok(n)
}

/// The sender task. Each webhook's request runs on its own, so a slow receiver delays only itself.
pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        while !s.hooks.stopping.load(Ordering::SeqCst) {
            let shared = s.clone();
            let next = match start_due(&s, now_ms()).await {
                Ok(_) => {
                    s.db.call(move |c| {
                        if engine::paused(c)? {
                            return Ok(None);
                        }
                        next_due_of(c, &shared.hooks.busy.lock().unwrap())
                    })
                    .await
                }
                Err(e) => Err(e),
            };
            let wait = match next {
                Ok(Some(at)) => (at - now_ms()).clamp(0, 5 * MINUTE),
                Ok(None) => 5 * MINUTE,
                Err(DbError::Gone) => return,
                Err(_) => 1000,
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = s.hooks.wake.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_match_the_published_standard_webhooks_example() {
        assert_eq!(
            signature(
                "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
                "msg_p5jXN8AQM9LWM0D4loKWxJek",
                1_614_265_330,
                r#"{"test": 2432232314}"#,
            )
            .unwrap(),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
    }

    fn refused(ips: &[&str]) {
        for ip in ips {
            assert!(!public(ip.parse().unwrap()), "{ip} must be refused");
        }
    }

    #[test]
    fn loopback_addresses_are_refused() {
        refused(&["127.0.0.1", "127.255.255.254", "::1"]);
    }

    #[test]
    fn private_addresses_are_refused() {
        refused(&["10.0.0.1", "172.16.0.1", "172.31.255.255", "192.168.1.1"]);
    }

    #[test]
    fn link_local_addresses_are_refused() {
        refused(&["169.254.0.1", "fe80::1", "febf::1", "fec0::1"]);
    }

    #[test]
    fn unique_local_addresses_are_refused() {
        refused(&["fc00::1", "fd12:3456::1"]);
    }

    #[test]
    fn carrier_nat_addresses_are_refused() {
        refused(&["100.64.0.1", "100.127.255.255"]);
    }

    #[test]
    fn multicast_and_broadcast_addresses_are_refused() {
        refused(&["224.0.0.1", "239.255.255.255", "255.255.255.255", "ff02::1"]);
    }

    #[test]
    fn unspecified_addresses_are_refused() {
        refused(&["0.0.0.0", "0.1.2.3", "::"]);
    }

    #[test]
    fn metadata_addresses_are_refused() {
        refused(&[
            "169.254.169.254",
            "169.254.170.2",
            "100.100.100.200",
            "168.63.129.16",
            "fd00:ec2::254",
        ]);
    }

    #[test]
    fn reserved_and_documentation_addresses_are_refused() {
        refused(&[
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.7",
            "203.0.113.7",
            "240.0.0.1",
            "100::1",
            "2001:db8::1",
            "2001::1",
            "3fff::1",
            "5f00::1",
        ]);
    }

    #[test]
    fn private_addresses_mapped_into_ipv6_are_refused() {
        refused(&[
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
        ]);
    }

    #[test]
    fn private_addresses_inside_nat64_and_6to4_are_refused() {
        refused(&[
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::808:808",
            "2002:7f00:1::",
            "2002:c0a8:101::1",
        ]);
    }

    #[test]
    fn public_addresses_are_allowed() {
        for ip in [
            "8.8.8.8",
            "93.184.215.14",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn only_https_to_a_public_looking_name_is_accepted() {
        let own = vec!["crm.example.com".to_owned()];
        for good in [
            "https://hooks.example.net",
            "HTTPS://Hooks.Example.net:443/a/b?c=d",
            "https://hooks.example.net./x",
            "https://xn--bcher-kva.example/x",
        ] {
            assert!(host_of(good, &own).is_ok(), "{good}");
        }
        assert_eq!(
            host_of("https://user@hooks.example.net", &own),
            Err("Leave out the name and password before the @.")
        );
        let long = format!("https://hooks.example.net/{}", "a".repeat(2000));
        for bad in [
            "http://hooks.example.net",
            "ftp://hooks.example.net",
            "hooks.example.net",
            "https://",
            "https:///x",
            "https://user@hooks.example.net",
            "https://user:pass@hooks.example.net",
            "https://hooks.example.net:8443",
            "https://hooks.example.net:80/",
            "https://127.0.0.1/",
            "https://8.8.8.8/",
            "https://[::1]/",
            "https://[2606:4700::1]:443/",
            "https://2130706433/",
            "https://0x7f000001/",
            "https://127.1/",
            "https://0x7f.0.0.1/",
            "https://127.0.0.0x1/",
            "https://0177.0.0.01/",
            "https://127.0.0.1./",
            "https://localhost/",
            "https://metadata/",
            "https://a..example.net/",
            "https://%31%32%37.0.0.1/",
            "https://hooks.example.net\\@evil.example/",
            "https://hooks.exa mple.net/",
            "https://hööks.example.net/",
            // Past the name too: nothing that could end a line or be read two ways.
            "https://hooks.example.net/a b",
            "https://hooks.example.net/a\r\nX-Y: z",
            "https://hooks.example.net/a\\b",
            "https://crm.example.com/x",
            "https://CRM.Example.com./x",
            long.as_str(),
        ] {
            assert!(host_of(bad, &own).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_receiver_cannot_send_more_than_the_cap_or_past_the_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let _ = stream.unwrap().write_all(&vec![0u8; 2 * MAX_ANSWER]);
            }
        });
        let open = |until| Bounded {
            io: Box::new(std::net::TcpStream::connect(addr).unwrap()),
            until,
            left: MAX_ANSWER,
        };
        // Reads that do not divide the cap, so the last one must be cut short.
        let mut io = open(Instant::now() + Duration::from_secs(5));
        let (mut got, mut buf) = (0, [0u8; 1000]);
        let end = loop {
            match io.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => got += n,
                Err(e) => break Err(e),
            }
        };
        assert!(end.is_err());
        assert_eq!(got, MAX_ANSWER);
        let late = open(Instant::now()).read(&mut [0u8; 8]);
        assert_eq!(late.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_bad_certificate_is_named_as_one() {
        use ureq::rustls::{CertificateError, Error};
        let bad = io::Error::new(
            io::ErrorKind::InvalidData,
            Error::InvalidCertificate(CertificateError::Expired),
        );
        assert_eq!(failure(&bad), Outcome::Certificate);
        let slow = io::Error::from(io::ErrorKind::TimedOut);
        assert_eq!(failure(&slow), Outcome::TooSlow);
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert_eq!(failure(&refused), Outcome::Unreachable);
    }
}
