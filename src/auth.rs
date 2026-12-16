//! Signed statements: who is asking, checked on every request (contract/statements.md).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Member,
    Admin,
}

impl Role {
    pub fn can_write(self) -> bool {
        self != Role::Viewer
    }
    pub fn word(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Member => "member",
            Role::Admin => "admin",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub name: String,
    /// The one call the person approved, when the relay asked them (contract/tools.md).
    pub approved: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct Person {
    pub email: String,
    pub name: String,
    pub role: Role,
    /// Present when an agent acts as this person; empty for a person's own browser request.
    pub agent: Option<Agent>,
    /// Signed in by HighWest itself (`HW_SIGN_IN=built-in`), so it signs them out too.
    pub own_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAccess {
    Read,
    Change,
}

/// What a platform statement asks for one agent's keys.
#[derive(Clone, Debug)]
pub enum PlatformAction {
    MakeKey {
        access: KeyAccess,
        agent_name: String,
    },
    RevokeKey {
        keep: Option<String>,
    },
}

/// The person a platform says clicked, and the agent their key is for.
#[derive(Clone, Debug)]
pub struct Platform {
    pub email: String,
    pub name: String,
    pub role: Role,
    pub agent_id: String,
    pub action: PlatformAction,
}

/// What a path accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    Person,
    Agent,
    Platform(&'static str),
    /// A host's word on who a signed-out visitor is: read only by the public paths, and opens
    /// nothing.
    Visitor,
    /// `/api/v1` and `/mcp`: no statement is read; the handler checks the key itself.
    Key,
    Nothing,
}

pub fn need_for(path: &str) -> Need {
    match path {
        "/healthz" => Need::Nothing,
        "/.well-known/oauth-protected-resource"
        | "/.well-known/oauth-authorization-server"
        | "/oauth/register"
        | "/oauth/token" => Need::Nothing,
        "/api/v1" | "/mcp" => Need::Key,
        p if p.starts_with("/api/v1/") => Need::Key,
        "/_bw/wake-at" => Need::Platform("wake-at"),
        "/_bw/keys" => Need::Platform("make-key"),
        "/_bw/keys/revoke" => Need::Platform("revoke-key"),
        p if p.starts_with("/_bw/tools/") => Need::Agent,
        // Any other /_bw/ path takes no statement at all, so it is always refused.
        p if p.starts_with("/_bw/") => Need::Platform(""),
        _ => Need::Person,
    }
}

#[derive(Debug)]
pub struct Checked {
    pub person: Option<Person>,
    /// Set for the platform statements that make or revoke a key.
    pub platform: Option<Platform>,
    /// Set for agent and platform statements, which may be used once.
    pub once: Option<(String, i64)>,
    /// Set for visitor statements: which visitor this is, as far as limits care.
    pub bucket: Option<String>,
}

pub struct Statements {
    pub issuer: String,
    pub audience: String,
    keys: KeySet,
    /// `HW_SIGN_IN=built-in`: no statement is ever accepted, and people have sessions instead.
    built_in: bool,
}

fn platform_agent_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with("key-")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn platform_key_id(id: &str) -> bool {
    id.len() == 16
        && id.starts_with("key-")
        && id.as_bytes()[4..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

impl Statements {
    /// Where the sign-in keys come from.
    pub fn url(&self) -> &str {
        &self.keys.url
    }

    /// No signer at all: every statement is refused and people sign in with HighWest itself.
    pub fn without_signer() -> Self {
        Statements {
            built_in: true,
            ..Self::new(String::new(), String::new(), String::new())
        }
    }

    /// Whether people sign in with HighWest itself (`HW_SIGN_IN=built-in`).
    pub fn built_in(&self) -> bool {
        self.built_in
    }

    pub fn new(issuer: String, audience: String, identity_url: String) -> Self {
        Self::with_timing(issuer, audience, identity_url, KeyTiming::default())
    }

    pub fn with_timing(
        issuer: String,
        audience: String,
        identity_url: String,
        timing: KeyTiming,
    ) -> Self {
        Statements {
            issuer,
            audience,
            keys: KeySet::new(identity_url, timing),
            built_in: false,
        }
    }

    /// Every check of a statement except the jti repeat, which needs the database.
    /// Any failure is `None`: signed out.
    pub async fn check(&self, token: &str, need: Need, now: i64) -> Option<Checked> {
        if self.built_in {
            return None;
        }
        let mut parts = token.split('.');
        let (h, b, s) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let header: Value = serde_json::from_slice(&B64.decode(h).ok()?).ok()?;
        let claims: Value = serde_json::from_slice(&B64.decode(b).ok()?).ok()?;
        if header["alg"] != "ES256" {
            return None;
        }
        let (kind, typ, lifetime) = match need {
            Need::Person => ("person", "bw-person+jwt", 300),
            Need::Agent => ("agent", "bw-agent+jwt", 60),
            Need::Platform(_) => ("platform", "bw-platform+jwt", 60),
            Need::Visitor => ("visitor", "bw-visitor+jwt", 60),
            Need::Key | Need::Nothing => return None,
        };
        if header["typ"] != typ || claims["kind"] != kind {
            return None;
        }
        let kid = header["kid"].as_str()?;
        let sig = Signature::from_slice(&B64.decode(s).ok()?).ok()?;
        let key = self.keys.key(kid).await?;
        key.verify(format!("{h}.{b}").as_bytes(), &sig).ok()?;

        if claims["iss"] != self.issuer.as_str() || claims["aud"] != self.audience.as_str() {
            return None;
        }
        let exp = claims["exp"].as_i64()?;
        let iat = claims["iat"].as_i64()?;
        if exp <= now || iat > now + 60 || exp - iat > lifetime {
            return None;
        }

        let person = || -> Option<Person> {
            let role = match claims["role"].as_str()? {
                "viewer" => Role::Viewer,
                "member" => Role::Member,
                "admin" => Role::Admin,
                _ => return None,
            };
            Some(Person {
                email: claims["email"]
                    .as_str()
                    .filter(|e| !e.is_empty())?
                    .to_lowercase(),
                name: claims["name"].as_str()?.to_owned(),
                role,
                agent: None,
                own_session: false,
            })
        };
        let once = || -> Option<(String, i64)> {
            let jti = claims["jti"]
                .as_str()
                .filter(|j| !j.is_empty() && j.len() <= 128)?;
            Some((jti.to_owned(), exp))
        };
        match need {
            Need::Person => Some(Checked {
                person: Some(person()?),
                platform: None,
                once: None,
                bucket: None,
            }),
            Need::Agent => {
                let mut p = person()?;
                let act = &claims["act"];
                // Ids starting `key-` are HighWest's own keys: a relayed agent cannot be one.
                let id = act["id"]
                    .as_str()
                    .filter(|i| !i.is_empty() && i.len() <= 128 && !i.starts_with("key-"))?
                    .to_owned();
                let name = act["name"].as_str()?.to_owned();
                let approved = match &claims["approved"] {
                    Value::Null => None,
                    v @ Value::Object(_) => Some(v.clone()),
                    _ => return None,
                };
                // An agent acts as its person, capped at member.
                if p.role == Role::Admin {
                    return None;
                }
                p.agent = Some(Agent { id, name, approved });
                Some(Checked {
                    person: Some(p),
                    platform: None,
                    once: Some(once()?),
                    bucket: None,
                })
            }
            Need::Platform(want) => {
                if claims["sub"] != "bluewest" || want.is_empty() || claims["use"] != want {
                    return None;
                }
                let platform = match want {
                    "make-key" | "revoke-key" => {
                        let p = person()?;
                        let act = &claims["act"];
                        let agent_id = act["id"]
                            .as_str()
                            .filter(|id| platform_agent_id(id))?
                            .to_owned();
                        let action = if want == "make-key" {
                            let agent_name = crate::web::clean(act["name"].as_str()?);
                            if agent_name.is_empty() {
                                return None;
                            }
                            let access = match claims["access"].as_str()? {
                                "read" => KeyAccess::Read,
                                "change" => KeyAccess::Change,
                                _ => return None,
                            };
                            PlatformAction::MakeKey { access, agent_name }
                        } else {
                            let keep = match &claims["keep"] {
                                Value::Null => None,
                                Value::String(id) if platform_key_id(id) => Some(id.clone()),
                                _ => return None,
                            };
                            PlatformAction::RevokeKey { keep }
                        };
                        Some(Platform {
                            email: p.email,
                            name: p.name,
                            role: p.role,
                            agent_id,
                            action,
                        })
                    }
                    _ => None,
                };
                Some(Checked {
                    person: None,
                    platform,
                    once: Some(once()?),
                    bucket: None,
                })
            }
            // Not once only: remembering it would be a write for every stranger's request, and a
            // replay only puts the replayer under that visitor's limits.
            Need::Visitor => Some(Checked {
                person: None,
                platform: None,
                once: None,
                bucket: Some(
                    claims["bucket"]
                        .as_str()
                        .filter(|b| !b.is_empty() && b.len() <= 128)?
                        .to_owned(),
                ),
            }),
            Need::Key | Need::Nothing => None,
        }
    }
}

/// The issuer's public keys, read only from HW_IDENTITY_URL (see KeyTiming).
struct KeySet {
    url: String,
    timing: KeyTiming,
    // Never held across an await, so a request with a known key never waits behind a fetch.
    state: Arc<Mutex<KeyState>>,
    /// Bumped each time a fetch ends; requests waiting for one watch it.
    ended: Arc<watch::Sender<u64>>,
}

#[derive(Default)]
struct KeyState {
    keys: HashMap<String, VerifyingKey>,
    /// When the keys were last read successfully.
    good: Option<Instant>,
    /// When the last fetch ended; the next waits from here.
    ended: Option<Instant>,
    failures: u32,
    fetching: bool,
}

impl KeyState {
    fn usable(&self, kid: &str, max_age: Duration, now: Instant) -> Option<VerifyingKey> {
        let young = self
            .good
            .is_some_and(|g| now.saturating_duration_since(g) < max_age);
        self.keys.get(kid).copied().filter(|_| young)
    }
}

/// Where the key cache reads the time: the machine's clock, or one a test moves by hand.
#[derive(Clone, Debug, Default)]
pub struct Clock(Option<Arc<watch::Sender<Instant>>>);

impl Clock {
    /// A clock that moves only when `advance` is called.
    pub fn stopped() -> Self {
        Clock(Some(Arc::new(watch::channel(Instant::now()).0)))
    }

    /// Moves a stopped clock; the machine's clock cannot be moved.
    pub fn advance(&self, by: Duration) {
        if let Some(at) = &self.0 {
            at.send_modify(|at| *at += by);
        }
    }

    fn now(&self) -> Instant {
        self.0.as_ref().map_or_else(Instant::now, |at| *at.borrow())
    }

    /// Returns once this clock reads `then` or later.
    async fn reaches(&self, then: Instant) {
        match &self.0 {
            None => tokio::time::sleep_until(then.into()).await,
            Some(at) => drop(at.subscribe().wait_for(|now| *now >= then).await),
        }
    }
}

/// How the key set is cached and refetched.
#[derive(Clone, Debug)]
pub struct KeyTiming {
    /// Keys younger than this are used without asking again.
    pub fresh: Duration,
    /// The shortest time between two fetches, so unknown kids cannot force a storm.
    pub gap: Duration,
    /// The longest wait between retries while fetches fail.
    pub max_backoff: Duration,
    /// Keys older than this are never used, even while the set cannot be read.
    pub max_stale: Duration,
    /// The longest one fetch may take, name lookup and connect included.
    pub limit: Duration,
    /// The HTTP client's own limit on one fetch, which does not cover the name lookup.
    pub call: Duration,
    /// What the ages, gaps and `limit` above are measured on; `call` is always real time.
    pub clock: Clock,
}

impl Default for KeyTiming {
    fn default() -> Self {
        KeyTiming {
            fresh: Duration::from_secs(300),
            gap: Duration::from_secs(2),
            max_backoff: Duration::from_secs(30),
            // A day's rotation plus the day a retired key stays published.
            max_stale: Duration::from_secs(25 * 3600),
            limit: Duration::from_secs(3),
            call: Duration::from_secs(2),
            clock: Clock::default(),
        }
    }
}

impl KeySet {
    fn new(url: String, timing: KeyTiming) -> Self {
        KeySet {
            url,
            timing,
            state: Arc::default(),
            ended: Arc::new(watch::channel(0).0),
        }
    }

    async fn key(&self, kid: &str) -> Option<VerifyingKey> {
        let t = &self.timing;
        let mut ended = self.ended.subscribe();
        {
            let mut s = self.state.lock().unwrap();
            let now = t.clock.now();
            if let Some(k) = s.usable(kid, t.fresh, now) {
                return Some(k);
            }
            // Stale keys or an unknown kid: refetch, at most once a gap after the last fetch
            // ended, backing off while fetches fail.
            let wait = match s.failures {
                0 => t.gap,
                n => t
                    .gap
                    .saturating_mul(1 << (n - 1).min(16))
                    .min(t.max_backoff),
            };
            if !s.fetching
                && s.ended
                    .is_none_or(|e| now.saturating_duration_since(e) >= wait)
            {
                s.fetching = true;
                self.spawn_fetch();
            }
            // A stale key still in its window answers now; only an unknown kid waits for a fetch.
            let known = s.usable(kid, t.max_stale, now);
            if known.is_some() || !s.fetching {
                return known;
            }
        }
        let _ = ended.changed().await;
        let s = self.state.lock().unwrap();
        s.usable(kid, t.max_stale, t.clock.now())
    }

    /// The fetch belongs to no request, so a request that goes away cannot throw its result away.
    fn spawn_fetch(&self) {
        let (url, state, ended, timing) = (
            self.url.clone(),
            self.state.clone(),
            self.ended.clone(),
            self.timing.clone(),
        );
        // Read before the fetch starts, so a stopped clock moved during it counts in full.
        let cut_off = timing.clock.now() + timing.limit;
        tokio::spawn(async move {
            let call = timing.call;
            let fetch = tokio::task::spawn_blocking(move || fetch_keys(&url, call));
            // ureq's own timeout leaves out the name lookup, so the whole fetch is bounded here.
            let keys = tokio::select! {
                done = fetch => done.ok().flatten(),
                () = timing.clock.reaches(cut_off) => None,
            };
            {
                let mut s = state.lock().unwrap();
                match keys {
                    Some(keys) => {
                        s.keys = keys;
                        s.good = Some(timing.clock.now());
                        s.failures = 0;
                    }
                    None => s.failures = s.failures.saturating_add(1),
                }
                s.ended = Some(timing.clock.now());
                s.fetching = false;
            }
            ended.send_modify(|n| *n += 1);
        });
    }
}

fn fetch_keys(url: &str, limit: Duration) -> Option<HashMap<String, VerifyingKey>> {
    let body = ureq::get(url)
        .timeout(limit)
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let set: Value = serde_json::from_str(&body).ok()?;
    let mut keys = HashMap::new();
    for k in set["keys"].as_array()? {
        if k["kty"] != "EC" || k["crv"] != "P-256" {
            continue;
        }
        let (Some(kid), Some(x), Some(y)) = (k["kid"].as_str(), k["x"].as_str(), k["y"].as_str())
        else {
            continue;
        };
        let (Ok(x), Ok(y)) = (B64.decode(x), B64.decode(y)) else {
            continue;
        };
        if x.len() != 32 || y.len() != 32 {
            continue;
        }
        let point = [&[4u8][..], &x, &y].concat();
        if let Ok(key) = VerifyingKey::from_sec1_bytes(&point) {
            keys.insert(kid.to_owned(), key);
        }
    }
    Some(keys)
}
