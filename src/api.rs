//! Keys for other apps and `/api/v1` (MCP is in src/mcp.rs). A key is, to the rest of HighWest, an
//! agent: its call goes through the same tools, role check, caps, record and waiting for a person.
//! A key proves itself: nothing here reads a statement or a cookie, so a request that reaches
//! HighWest directly works the same as one a platform forwards.

use crate::auth::{KeyAccess, Platform, PlatformAction, Role};
use crate::db::{self, DbError};
use crate::google::{self, Seen};
use crate::{AppState, engine, tools};
use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};

/// A key is this and 32 random bytes in base64url.
const PREFIX: &str = "hw_";
pub const MOST_LIVE: i64 = 10;
pub(crate) const BODY_MAX: usize = 64 * 1024;
/// "Last used" is written at most this often.
const USED_EVERY: i64 = 60_000;
/// How long Today says that a restore turned keys off, unless a new key is made first.
const RESTORE_SAID: i64 = 7 * tools::DAY;

type Hash = [u8; 32];

/// A live key: never the key itself, which is not kept.
pub struct Key {
    pub id: String,
    pub name: String,
    pub hint: String,
    pub writes: bool,
    pub starts: bool,
    /// The admin who made it, for the list. The key never acts as them: it belongs to the
    /// workspace, and what it does is recorded under its own name.
    pub email: String,
    /// The platform agent this key belongs to, when one made it.
    pub for_agent: Option<String>,
    /// The OAuth client that connected this key, when one did.
    pub oauth_client: Option<String>,
    pub created_at: i64,
    pub used_at: Option<i64>,
}

const COLUMNS: &str = "k.id, k.name, k.hint, k.writes, k.starts, k.created_by, k.for_agent, k.created_at, k.used_at, k.hash, k.oauth_client";

fn row(r: &rusqlite::Row) -> rusqlite::Result<(Key, Vec<u8>)> {
    Ok((
        Key {
            id: r.get(0)?,
            name: r.get(1)?,
            hint: r.get(2)?,
            writes: r.get(3)?,
            starts: r.get(4)?,
            email: r.get(5)?,
            for_agent: r.get(6)?,
            created_at: r.get(7)?,
            used_at: r.get(8)?,
            oauth_client: r.get(10)?,
        },
        r.get(9)?,
    ))
}

fn live_rows(c: &Connection) -> rusqlite::Result<Vec<(Key, Vec<u8>)>> {
    c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM api_keys k WHERE k.revoked_at IS NULL ORDER BY k.created_at, k.id"
    ))?
    .query_map([], row)?
    .collect()
}

pub fn live(c: &Connection) -> rusqlite::Result<Vec<Key>> {
    Ok(live_rows(c)?.into_iter().map(|(k, _)| k).collect())
}

pub fn one(c: &Connection, id: &str) -> rusqlite::Result<Option<Key>> {
    Ok(live(c)?.into_iter().find(|k| k.id == id))
}

/// Takes as long wherever two hashes first differ.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    let differ = a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
    a.len() == b.len() && std::hint::black_box(differ) == 0
}

/// The live key with this hash. Every live key (at most ten) is compared, found or not.
fn find(c: &Connection, hash: &Hash) -> rusqlite::Result<Option<Key>> {
    let mut found = None;
    for (key, kept) in live_rows(c)? {
        if same(&kept, hash) {
            found = Some(key);
        }
    }
    Ok(found)
}

/// The hashes of the live keys, held in memory so a wrong key never costs a database job. A
/// match is still confirmed in the database, in the same job as the call.
#[derive(Clone)]
pub struct Hashes(Arc<RwLock<Vec<Live>>>);

struct Live {
    hash: Vec<u8>,
    /// For reads and for writes: until when the database last said this key's hour is full, so a
    /// flood from it never costs a database job either. Forgotten when the keys are read again
    /// (a key made or revoked, a start), after which the database says so once more.
    full: [i64; 2],
}

impl Hashes {
    /// What is stored now: at start, after anything a restore turned off.
    pub fn read(c: &Connection) -> rusqlite::Result<Hashes> {
        let hashes = Hashes(Arc::default());
        hashes.reread(c)?;
        Ok(hashes)
    }

    pub(crate) fn reread(&self, c: &Connection) -> rusqlite::Result<()> {
        let live = live_rows(c)?
            .into_iter()
            .map(|(_, hash)| Live { hash, full: [0; 2] })
            .collect();
        *self.0.write().expect("keys lock") = live;
        Ok(())
    }

    fn holds(&self, hash: &Hash) -> bool {
        let live = self.0.read().expect("keys lock");
        live.iter()
            .fold(false, |found, kept| same(&kept.hash, hash) | found)
    }

    /// When this key may next call, if its hour of reads or of writes is known to be full.
    fn full_until(&self, hash: &Hash, writes: bool, now: i64) -> Option<i64> {
        let live = self.0.read().expect("keys lock");
        let key = live.iter().find(|k| same(&k.hash, hash))?;
        Some(key.full[usize::from(writes)]).filter(|next| *next > now)
    }

    fn fill(&self, hash: &Hash, writes: bool, next: i64) {
        let mut live = self.0.write().expect("keys lock");
        if let Some(key) = live.iter_mut().find(|k| same(&k.hash, hash)) {
            key.full[usize::from(writes)] = next;
        }
    }
}

pub struct MadeKey {
    pub id: String,
    /// The key itself, to be shown once and then forgotten.
    pub key: String,
}

pub enum Made {
    Yes(MadeKey),
    Full,
    /// Restored and not yet resumed: a key made now would be turned off at the next start.
    Paused,
}

pub(crate) fn random(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("system randomness");
    B64.encode(b)
}

#[allow(clippy::too_many_arguments)]
pub fn make(
    c: &mut Connection,
    hashes: &Hashes,
    name: &str,
    writes: bool,
    starts: bool,
    email: &str,
    for_agent: Option<&str>,
    now: i64,
) -> rusqlite::Result<Made> {
    let tx = c.transaction()?;
    let made = make_inner(&tx, name, writes, starts, email, for_agent, None, now)?;
    tx.commit()?;
    hashes.reread(c)?;
    Ok(made)
}

/// The key insert, inside the caller's transaction so OAuth can make its code one-use in the
/// same write. `hashes` is read again by that caller after the commit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_inner(
    c: &Connection,
    name: &str,
    writes: bool,
    starts: bool,
    email: &str,
    for_agent: Option<&str>,
    oauth_client: Option<&str>,
    now: i64,
) -> rusqlite::Result<Made> {
    if engine::paused(c)? {
        return Ok(Made::Paused);
    }
    let count: i64 = c.query_row(
        "SELECT count(*) FROM api_keys WHERE revoked_at IS NULL",
        [],
        |r| r.get(0),
    )?;
    if count >= MOST_LIVE {
        return Ok(Made::Full);
    }
    let key = format!("{PREFIX}{}", random(32));
    let id = format!("key-{}", random(9));
    let hash: Hash = Sha256::digest(&key).into();
    c.execute(
        "INSERT INTO api_keys (id, name, hash, hint, writes, starts, created_by, for_agent, created_at, oauth_client)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            name,
            hash.as_slice(),
            &key[..6],
            writes,
            starts,
            email,
            for_agent,
            now,
            oauth_client
        ],
    )?;
    db::touch_agent(c, &id, name, now)?;
    db::activity(
        c,
        &format!("person:{email}"),
        "made a key",
        &format!("key:{id}"),
        name,
        now,
    )?;
    Ok(Made::Yes(MadeKey { id, key }))
}

pub fn revoke(
    c: &mut Connection,
    hashes: &Hashes,
    id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    revoke_inner(&tx, id, actor, now)?;
    tx.commit()?;
    hashes.reread(c)
}

/// The revocation itself, inside the caller's transaction; answers whether a live key changed.
pub(crate) fn revoke_inner(
    c: &Connection,
    id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let changed = c.execute(
        "UPDATE api_keys SET revoked_at = ?2, revoked_why = 'person' WHERE id = ?1 AND revoked_at IS NULL",
        params![id, now],
    )?;
    if changed == 1 {
        db::activity(c, actor, "revoked a key", &format!("key:{id}"), "", now)?;
    }
    Ok(changed == 1)
}

/// Revokes every live key belonging to one platform agent but `keep`; answers how many.
pub fn revoke_for_agent(
    c: &mut Connection,
    hashes: &Hashes,
    agent: &str,
    keep: Option<&str>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<usize> {
    let tx = c.transaction()?;
    let ids = tx
        .prepare_cached(
            "SELECT id FROM api_keys
             WHERE for_agent = ?1 AND revoked_at IS NULL AND (?2 IS NULL OR id <> ?2)
             ORDER BY created_at, id",
        )?
        .query_map(params![agent, keep], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut count = 0;
    for id in ids {
        count += tx.execute(
            "UPDATE api_keys SET revoked_at = ?2, revoked_why = 'person' WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now],
        )?;
        db::activity(&tx, actor, "revoked a key", &format!("key:{id}"), "", now)?;
    }
    tx.commit()?;
    hashes.reread(c)?;
    Ok(count)
}

/// A restored copy may bring back a key revoked since it was taken, so every key goes off.
pub fn revoke_for_restore(c: &Connection, now: i64) -> rusqlite::Result<()> {
    let changed = c.execute(
        "UPDATE api_keys SET revoked_at = ?1, revoked_why = 'restore' WHERE revoked_at IS NULL",
        [now],
    )?;
    if changed > 0 {
        db::activity(
            c,
            "system",
            "turned off keys after a restore",
            "keys",
            "",
            now,
        )?;
    }
    Ok(())
}

/// Whether Today should say a restore turned keys off: until there is a key again, for a week.
pub fn off_after_restore(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM api_keys WHERE revoked_why = 'restore' AND revoked_at > ?1)
           AND NOT EXISTS (SELECT 1 FROM api_keys WHERE revoked_at IS NULL)",
        [now - RESTORE_SAID],
        |r| r.get(0),
    )
}

/// The hash of the key sent as `Authorization: Bearer hw_…`, the only place a key is read from.
fn presented(h: &HeaderMap) -> Option<Hash> {
    let mut all = h.get_all(header::AUTHORIZATION).iter();
    let (value, None) = (all.next()?, all.next()) else {
        return None;
    };
    let (scheme, key) = value.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| Sha256::digest(key).into())
}

/// The hash of a live key the request carries, checked in memory only: before the body is read,
/// and so a flood of wrong keys never queues behind real work.
pub(crate) fn live_hash(s: &AppState, h: &HeaderMap) -> Option<Hash> {
    presented(h).filter(|h| s.key_hashes.holds(h))
}

/// Runs `work` for the key, confirmed live in the database in the same job. `None`: revoked.
/// A key already told its hour of this kind (`writes`) is full is told again from memory.
pub(crate) async fn with_key(
    s: &AppState,
    hash: Hash,
    writes: bool,
    now: i64,
    mut work: impl FnMut(&mut Connection, &Key, &Seen) -> rusqlite::Result<tools::Reply>
    + Send
    + 'static,
) -> Result<Option<(StatusCode, Value)>, DbError> {
    if let Some(next) = s.key_hashes.full_until(&hash, writes, now) {
        return Ok(Some(tools::hour_refusal(&s.origin, next)));
    }
    let seen = if writes {
        Seen::fresh()
    } else {
        Seen::default()
    };
    // Run again with Google's answers, if the call turns out to need any.
    let done = google::with(s, seen, move |c, google| {
            let Some(key) = find(c, &hash)? else {
                return Ok(None);
            };
            c.execute(
                "UPDATE api_keys SET used_at = ?2 WHERE id = ?1 AND (used_at IS NULL OR used_at <= ?2 - ?3)",
                params![key.id, now, USED_EVERY],
            )?;
            work(c, &key, google).map(Some)
    })
    .await;
    // What the call wrote may have started a run, queued a message or a webhook.
    s.wake.notify_one();
    s.outbox.notify_one();
    s.hooks.wake.notify_one();
    let done = match done? {
        Some((status, body, later)) => match tools::walked(body, later).await {
            Some(body) => Ok(Some((status, body))),
            None => Err(DbError::Gone),
        },
        None => Ok(None),
    };
    if let Ok(Some((_, body))) = &done
        && body["error"] == tools::RATE_LIMITED
        && let Some(next) = next_at(body)
    {
        s.key_hashes.fill(&hash, writes, next);
    }
    done
}

pub(crate) fn is_json(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// A value a write can be repeated under: 1 to 255 printable ASCII characters.
pub(crate) fn plain(v: &[u8]) -> Option<String> {
    ((1..=255).contains(&v.len()) && v.iter().all(|b| (b' '..=b'~').contains(b)))
        .then(|| String::from_utf8_lossy(v).into_owned())
}

/// The optional `Idempotency-Key`: sent once, plain.
fn repeat_of(h: &HeaderMap) -> Result<Option<String>, ()> {
    let mut all = h.get_all("idempotency-key").iter();
    match (all.next(), all.next()) {
        (None, _) => Ok(None),
        (Some(v), None) => plain(v.as_bytes()).map(Some).ok_or(()),
        _ => Err(()),
    }
}

/// One answer for a missing, malformed, unknown or revoked key.
pub(crate) fn bad_key() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "bad_key" })),
    )
        .into_response()
}

pub(crate) fn refuse(s: &AppState, status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({ "error": code, "message": message, "url": format!("{}/today", s.origin) });
    (status, Json(body)).into_response()
}

/// The most of an agent's name a key's own name has room for: 60 less " (BlueWest agent)".
const PLATFORM_AGENT_NAME_MAX: usize = 43;

fn platform_error(status: StatusCode, code: &str) -> Response {
    let mut res = (status, Json(json!({ "error": code }))).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn platform_answer(body: Value) -> Response {
    let mut res = (StatusCode::OK, Json(body)).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn platform_closed(s: &AppState, platform: &Platform) -> Option<Response> {
    if !s.public_api {
        return Some(platform_error(StatusCode::NOT_FOUND, "not_found"));
    }
    (platform.role != Role::Admin).then(|| platform_error(StatusCode::FORBIDDEN, "not_admin"))
}

/// `POST /_bw/keys`: the hosting platform makes one key for one of its agents.
pub async fn platform_make(
    State(s): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
) -> Response {
    if let Some(no) = platform_closed(&s, &platform) {
        return no;
    }
    let PlatformAction::MakeKey { access, agent_name } = platform.action else {
        return platform_error(StatusCode::UNAUTHORIZED, "signed_out");
    };
    let agent_name = agent_name
        .chars()
        .take(PLATFORM_AGENT_NAME_MAX)
        .collect::<String>();
    let name = format!("{} (BlueWest agent)", agent_name.trim_end());
    let writes = access == KeyAccess::Change;
    let (hashes, email, agent) = (s.key_hashes.clone(), platform.email, platform.agent_id);
    match s
        .db
        .call(move |c| {
            make(
                c,
                &hashes,
                &name,
                writes,
                false,
                &email,
                Some(&agent),
                crate::now_ms(),
            )
        })
        .await
    {
        Ok(Made::Yes(made)) => platform_answer(json!({
            "id": made.id,
            "key": made.key,
            "mcpUrl": format!("{}/mcp", s.origin),
        })),
        Ok(Made::Full) => platform_error(StatusCode::CONFLICT, "full"),
        Ok(Made::Paused) => platform_error(StatusCode::CONFLICT, "paused"),
        Err(_) => platform_error(StatusCode::SERVICE_UNAVAILABLE, "try_again"),
    }
}

/// `POST /_bw/keys/revoke`: the hosting platform revokes an agent's keys but the one to keep.
pub async fn platform_revoke(
    State(s): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
) -> Response {
    if let Some(no) = platform_closed(&s, &platform) {
        return no;
    }
    let PlatformAction::RevokeKey { keep } = platform.action else {
        return platform_error(StatusCode::UNAUTHORIZED, "signed_out");
    };
    let (hashes, agent, actor) = (
        s.key_hashes.clone(),
        platform.agent_id,
        format!("person:{}", platform.email),
    );
    match s
        .db
        .call(move |c| {
            revoke_for_agent(c, &hashes, &agent, keep.as_deref(), &actor, crate::now_ms())
        })
        .await
    {
        Ok(revoked) => platform_answer(json!({ "revoked": revoked })),
        Err(_) => platform_error(StatusCode::SERVICE_UNAVAILABLE, "try_again"),
    }
}

fn try_again(s: &AppState) -> Response {
    refuse(
        s,
        StatusCode::SERVICE_UNAVAILABLE,
        "try_again",
        "Something went wrong. Try again.",
    )
}

/// Every request under `/api/v1`. No CORS header is ever sent, so a page in a browser on another
/// site cannot call it with a key.
pub async fn call(State(s): State<Arc<AppState>>, req: Request) -> Response {
    let mut res = answer(&s, req).await;
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn answer(s: &AppState, req: Request) -> Response {
    if !s.public_api {
        return refuse(
            s,
            StatusCode::NOT_FOUND,
            "not_found",
            "The API is not turned on here.",
        );
    }
    let (parts, body) = req.into_parts();
    let Some(hash) = live_hash(s, &parts.headers) else {
        return bad_key();
    };
    let (origin, now) = (s.origin.clone(), s.call_time());
    // `GET /api/v1` lists what the key may call; it is also how an app tests its key.
    let list = parts.uri.path() == "/api/v1";
    if list && parts.method == Method::GET {
        let done = with_key(s, hash, false, now, move |c, key, _| {
            tools::list_for_key(c, key, origin.clone(), now)
        })
        .await;
        return finish(s, done, now);
    }
    if parts.method != Method::POST {
        let mut res = refuse(
            s,
            StatusCode::METHOD_NOT_ALLOWED,
            "wrong_method",
            "Send a POST.",
        );
        res.headers_mut().insert(
            header::ALLOW,
            HeaderValue::from_static(if list { "GET" } else { "POST" }),
        );
        return res;
    }
    if !is_json(&parts.headers) {
        return refuse(
            s,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "not_json",
            "Send the input as application/json.",
        );
    }
    let Ok(repeat) = repeat_of(&parts.headers) else {
        return refuse(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
            "Send one Idempotency-Key of 1 to 255 plain characters.",
        );
    };
    let Ok(body) = to_bytes(body, BODY_MAX).await else {
        return refuse(
            s,
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "Send less than 64 KB.",
        );
    };
    let name = parts
        .uri
        .path()
        .strip_prefix("/api/v1/")
        .unwrap_or("")
        .to_owned();
    let tests = s.tests.clone();
    let done = with_key(s, hash, tools::writes(&name), now, move |c, key, google| {
        let (repeat, origin, tests) = (repeat.clone(), origin.clone(), tests.clone());
        tools::run_key(c, key, &name, &body, repeat, origin, tests, now, google)
    })
    .await;
    finish(s, done, now)
}

fn finish(s: &AppState, done: Result<Option<(StatusCode, Value)>, DbError>, now: i64) -> Response {
    let (status, body) = match done {
        Ok(Some(done)) => done,
        Ok(None) => return bad_key(),
        Err(_) => return try_again(s),
    };
    let retry = (status == StatusCode::TOO_MANY_REQUESTS)
        .then(|| retry_after(&body, now))
        .flatten();
    let mut res = (status, Json(body)).into_response();
    if let Some(seconds) = retry {
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
    res
}

fn next_at(body: &Value) -> Option<i64> {
    let next: jiff::Timestamp = body["nextAt"].as_str()?.parse().ok()?;
    Some(next.as_millisecond())
}

pub(crate) fn retry_after(body: &Value, now: i64) -> Option<i64> {
    Some(((next_at(body)? - now + 999) / 1000).max(1))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_full_hour_is_remembered_for_its_key_and_kind_until_it_ends() {
        let hash = [7u8; 32];
        let hashes = super::Hashes(Default::default());
        hashes.0.write().unwrap().push(super::Live {
            hash: hash.to_vec(),
            full: [0; 2],
        });
        assert_eq!(hashes.full_until(&hash, false, 0), None);
        hashes.fill(&hash, false, 1_000);
        assert_eq!(hashes.full_until(&hash, false, 999), Some(1_000));
        assert_eq!(hashes.full_until(&hash, false, 1_000), None);
        assert_eq!(hashes.full_until(&hash, true, 999), None);
        assert_eq!(hashes.full_until(&[8u8; 32], false, 999), None);
    }

    #[test]
    fn hashes_compare_whole() {
        let a = [7u8; 32];
        let mut last = a;
        last[31] = 8;
        let mut first = a;
        first[0] = 8;
        assert!(super::same(&a, &a));
        assert!(!super::same(&a, &last));
        assert!(!super::same(&a, &first));
        assert!(!super::same(&a, &a[..31]));
    }
}
