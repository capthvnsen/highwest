//! Calls people make and take in HighWest, in their browser or on their own cell.
//!
//! HighWest starts every call to a person and a browser only ever answers one, so its login can
//! call nobody. A caller waits in a room of their own, hearing it ring, while everyone who takes
//! calls is rung at once. The first to answer joins the room. When nobody does in time, the
//! caller is sent on to what would have answered without people. Each step is one `UPDATE` from
//! the state it needs, so a repeated, late or second post finds nothing left to do.

use crate::auth::Person;
use crate::email::{Conn, Incoming, ProviderError, SealKey, random_token};
use crate::texts::{self, CALL_SECONDS, LegPost, OutCall, Ring, TextProvider, VoicePost, xml};
use crate::web::{
    CSP, actor_of, bare, need_member, oops, shell, shown_phone, theme_of, title_of, typed_phone,
};
use crate::{AppState, assets, db, inbox, now_ms, send};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

type S = State<Arc<AppState>>;

const SECOND: i64 = 1000;
const HOUR: i64 = 3600 * SECOND;
const DAY: i64 = 24 * HOUR;
/// How long people ring before the call goes on, when nothing else was picked.
pub const RING_SECONDS: u32 = 15;
/// Tapping Answer holds the caller this long: a phone needs time to open and connect.
const HELD: i64 = 30 * SECOND;
/// Calls started, for one person and for everyone, in an hour and in a day.
const PERSON_LIMITS: [(i64, i64); 2] = [(HOUR, 30), (DAY, 150)];
const ALL_LIMITS: [(i64, i64); 2] = [(HOUR, 120), (DAY, 500)];
/// Cells rung for callers in an hour, for everyone.
const CELLS_HOUR: i64 = 120;
/// How long a page's question is held until something changes; the server gives up at 30 s.
const HOLD: Duration = Duration::from_secs(20);
/// A page asks again well within this, so after it nobody has one open.
const PAGE_OPEN: i64 = 45 * SECOND;
/// Tries to send a caller on while the provider can't be reached, two seconds apart.
const TRIES: i64 = 8;

/// What wakes the ringing and the pages that wait to hear of it.
pub struct Calls {
    wake: Notify,
    changes: watch::Sender<u64>,
    stopping: AtomicBool,
    /// One at a time reads and writes what HighWest made in the provider account.
    making: tokio::sync::Mutex<()>,
}

impl Default for Calls {
    fn default() -> Calls {
        Calls {
            wake: Notify::new(),
            changes: watch::channel(0).0,
            stopping: AtomicBool::new(false),
            making: Default::default(),
        }
    }
}

impl Calls {
    pub(crate) fn changed(&self) {
        self.wake.notify_one();
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Answers every page that waits, so they don't hold up a stop.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.changed();
    }
}

// ---- What is turned on ------------------------------------------------------------------------

/// The `people` part of a text connection's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct People {
    /// People ring before anything else answers, for this many seconds.
    pub ring: bool,
    pub seconds: u32,
    /// People can call customers from HighWest.
    pub out: bool,
}

pub fn people(settings: &Value) -> People {
    let p = &settings["people"];
    People {
        ring: p["ring"] == true,
        seconds: p["seconds"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (10..=40).contains(n))
            .unwrap_or(RING_SECONDS),
        out: p["out"] == true,
    }
}

/// What calls can do for the person a page is drawn for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calling {
    /// Whose hosts the page may reach.
    telnyx: bool,
    pub out: bool,
    /// They gave their cell, so it can be rung.
    pub cell: bool,
}

impl Calling {
    /// The page's policy, with the provider's own hosts for the call itself.
    pub(crate) fn policy(self) -> &'static str {
        static TELNYX: LazyLock<String> = LazyLock::new(|| {
            format!(
                "{CSP}; connect-src 'self' wss://rtc.telnyx.com https://rtc.telnyx.com wss://*.rtc.telnyx.com https://*.rtc.telnyx.com"
            )
        });
        static TWILIO: LazyLock<String> = LazyLock::new(|| {
            format!(
                "{CSP}; connect-src 'self' wss://voice-js.roaming.twilio.com https://eventgw.twilio.com https://sdk.twilio.com; media-src 'self' mediastream: https://sdk.twilio.com"
            )
        });
        if self.telnyx { &TELNYX } else { &TWILIO }
    }
}

/// None when calls are off here. Asked with every page, so it reads little.
pub(crate) fn calling(c: &Connection, email: &str) -> rusqlite::Result<Option<Calling>> {
    c.prepare_cached(
        "SELECT provider = 'telnyx', coalesce(settings ->> '$.people.out', 0),
           EXISTS (SELECT 1 FROM callers WHERE email = ?1 AND cell IS NOT NULL)
         FROM connections WHERE channel = 'text' AND state = 'connected'
           AND (settings ->> '$.people.out' OR settings ->> '$.people.ring')",
    )?
    .query_row([email], |r| {
        Ok(Calling {
            telnyx: r.get(0)?,
            out: r.get(1)?,
            cell: r.get(2)?,
        })
    })
    .optional()
}

fn made_label(connection: i64) -> String {
    format!("calls {connection}")
}

fn made(c: &Connection, seal: &SealKey, connection: i64) -> rusqlite::Result<Value> {
    let sealed: Option<Vec<u8>> = c
        .query_row(
            "SELECT made_sealed FROM call_setup WHERE connection_id = ?1",
            [connection],
            |r| r.get(0),
        )
        .optional()?;
    Ok(sealed
        .and_then(|sealed| seal.unseal_as(&made_label(connection), &sealed))
        .and_then(|plain| serde_json::from_slice(&plain).ok())
        .unwrap_or_else(|| json!({})))
}

fn keep_made(
    c: &Connection,
    seal: &SealKey,
    connection: i64,
    made: &Value,
) -> rusqlite::Result<()> {
    if made.as_object().is_none_or(|m| m.is_empty()) {
        c.execute(
            "DELETE FROM call_setup WHERE connection_id = ?1",
            [connection],
        )?;
        return Ok(());
    }
    c.execute(
        "INSERT INTO call_setup (connection_id, made_sealed) VALUES (?1, ?2)
         ON CONFLICT (connection_id) DO UPDATE SET made_sealed = excluded.made_sealed",
        params![
            connection,
            seal.seal_as(&made_label(connection), made.to_string().as_bytes())
        ],
    )?;
    Ok(())
}

/// The provider as it is connected now, and what HighWest made in the account.
struct Line {
    conn: Conn,
    provider: Arc<dyn TextProvider>,
    made: Value,
}

async fn line(s: &AppState) -> Result<Option<Line>, db::DbError> {
    let seal = s.seal.clone();
    let read =
        s.db.call(move |c| {
            let (Some(seal), Some(mut conn)) = (seal, crate::email::active(c, "text")?) else {
                return Ok(None);
            };
            let secret = crate::email::unsealed(c, &mut conn, Some(&seal), now_ms())?;
            let made = made(c, &seal, conn.id)?;
            Ok(secret.map(|secret| (conn, secret, made)))
        })
        .await?;
    Ok(read.and_then(|(conn, secret, made)| {
        let provider = texts::provider(&conn.provider, &conn.settings, &secret, &s.endpoints)?;
        Some(Line {
            conn,
            provider: Arc::from(provider),
            made,
        })
    }))
}

/// Makes what calls need in the provider account, or removes what was made. What came of a try
/// that broke off is kept, so the next one goes on from there.
pub(crate) async fn set_up(
    s: &Arc<AppState>,
    voice_url: String,
    on: bool,
) -> Result<(), ProviderError> {
    const OOPS: ProviderError = ProviderError::Temporary("unreadable");
    let _one = s.calls.making.lock().await;
    let Some(l) = line(s).await.map_err(|_| OOPS)? else {
        return Err(ProviderError::BadKey);
    };
    let (provider, mut made, id) = (l.provider, l.made, l.conn.id);
    if !on && made.as_object().is_none_or(|m| m.is_empty()) {
        return Ok(());
    }
    let (done, made) = tokio::task::spawn_blocking(move || {
        let done = if on {
            provider.make_calls(&voice_url, &mut made)
        } else {
            provider.unmake_calls(&voice_url, &mut made)
        };
        (done, made)
    })
    .await
    .map_err(|_| OOPS)?;
    let seal = s.seal.clone().ok_or(OOPS)?;
    s.db.call(move |c| keep_made(c, &seal, id, &made))
        .await
        .map_err(|_| OOPS)?;
    done
}

/// A login for this person's browser, and the script that uses it. Their credential is made the
/// first time.
async fn login(s: &Arc<AppState>, email: &str) -> Option<Value> {
    let _one = s.calls.making.lock().await;
    let Line {
        conn,
        provider,
        mut made,
    } = line(s).await.ok()??;
    if !made["people"][email].is_object() {
        let (maker, from) = (provider.clone(), made.clone());
        let caller = tokio::task::spawn_blocking(move || maker.make_caller(&from))
            .await
            .ok()?
            .ok()?;
        made["people"][email] = caller;
        let (seal, id, keep) = (s.seal.clone()?, conn.id, made.clone());
        s.db.call(move |c| keep_made(c, &seal, id, &keep))
            .await
            .ok()?;
    }
    let token = provider.login(&made, &made["people"][email], now_ms())?;
    let script = match conn.provider.as_str() {
        "telnyx" => "telnyx.js",
        _ => "twilio.js",
    };
    Some(json!({ "kind": conn.provider, "token": token, "script": assets::url(script) }))
}

// ---- Who is called, and the state of a call ---------------------------------------------------

struct Call {
    id: i64,
    incoming: bool,
    phone: String,
    sid: Option<String>,
    room: String,
    state: String,
    person: Option<String>,
    rings: Vec<String>,
    handed: bool,
    created_at: i64,
    answered_at: Option<i64>,
}

const CALL: &str = "c.id, c.direction = 'in', c.phone, c.provider_sid, c.room, c.state, c.person,
    c.rings, c.handed, c.created_at, c.answered_at";

fn call_row(r: &Row) -> rusqlite::Result<Call> {
    Ok(Call {
        id: r.get(0)?,
        incoming: r.get(1)?,
        phone: r.get(2)?,
        sid: r.get(3)?,
        room: r.get(4)?,
        state: r.get(5)?,
        person: r.get(6)?,
        rings: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
        handed: r.get(8)?,
        created_at: r.get(9)?,
        answered_at: r.get(10)?,
    })
}

fn call_by_id(c: &Connection, id: i64) -> rusqlite::Result<Option<Call>> {
    c.query_row(
        &format!("SELECT {CALL} FROM calls c WHERE c.id = ?1"),
        [id],
        call_row,
    )
    .optional()
}

/// What the other side is called, and their contact.
fn who(c: &Connection, phone: &str) -> rusqlite::Result<(String, Option<i64>)> {
    if phone.is_empty() {
        return Ok(("Unknown caller".into(), None));
    }
    let known = c
        .query_row(
            "SELECT first_name, last_name, email, id FROM contacts WHERE phone = ?1",
            [phone],
            |r| {
                let email: Option<String> = r.get(2)?;
                let (first, last): (String, String) = (r.get(0)?, r.get(1)?);
                let name = title_of(&first, &last, email.as_deref(), Some(phone));
                Ok((name, Some(r.get(3)?)))
            },
        )
        .optional()?;
    Ok(known.unwrap_or_else(|| (shown_phone(phone).into_owned(), None)))
}

/// Who takes calls and can hear one now: a page of theirs is open, their phone gets
/// notifications, or their cell rings. Viewers, people who were removed, and people not seen for
/// two weeks are left out.
const TAKES: &str = "FROM staff s LEFT JOIN callers k ON k.email = s.email
    WHERE coalesce(k.ring, 1) AND s.last_seen_at > ?1 - 14 * 86400000
      AND (coalesce(k.page_at, 0) > ?1 - 45000 OR (k.ring_cell AND k.cell IS NOT NULL)
        OR EXISTS (SELECT 1 FROM phones p WHERE p.email = s.email AND NOT p.gone))
      AND (NOT EXISTS (SELECT 1 FROM people w WHERE w.email = s.email)
        OR EXISTS (SELECT 1 FROM people w WHERE w.email = s.email AND w.removed_at IS NULL AND w.role != 'viewer'))";

/// The contact's owner when they take calls, else everyone who does.
fn takers(c: &Connection, phone: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    let all: Vec<String> = c
        .prepare_cached(&format!("SELECT s.email {TAKES} ORDER BY s.email"))?
        .query_map([now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let owner: Option<String> = c
        .query_row(
            "SELECT owner_email FROM contacts WHERE phone = ?1 AND phone != ''",
            [phone],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(match owner.filter(|o| all.contains(o)) {
        Some(owner) => vec![owner],
        None => all,
    })
}

/// "2 min 5 s".
fn length(seconds: i64) -> String {
    match (seconds.max(0) / 60, seconds.max(0) % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// How a call that reached nobody ended, as its contact's history and the page say it.
fn why(outcome: &str) -> &'static str {
    match outcome {
        "busy" => "busy",
        "no_answer" => "no answer",
        "no_cell" => "your own cell didn\u{2019}t pick up",
        "stopped" => "stopped before an answer",
        _ => "couldn\u{2019}t be connected",
    }
}

/// Ends a call once, however many posts say so, and writes what stays of it.
fn finish(
    c: &Connection,
    conn: &Conn,
    call: &Call,
    outcome: &str,
    seconds: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    let ended = c.execute(
        "UPDATE calls SET state = 'over', outcome = ?1, ended_at = ?2, deadline_at = NULL
         WHERE id = ?3 AND state != 'over'",
        params![outcome, now, call.id],
    )?;
    if ended == 0 {
        return Ok(());
    }
    let person = call.person.as_deref().unwrap_or("");
    let by = format!("person:{person}");
    let lasted = seconds.unwrap_or_else(|| (now - call.answered_at.unwrap_or(now)) / SECOND);
    let (sid, to) = (
        call.sid.clone().unwrap_or_default(),
        conn.settings["number"].as_str().unwrap_or("").to_owned(),
    );
    if call.incoming && outcome == "missed" {
        // As every missed call, and never twice.
        let fresh = c.execute(
            "INSERT OR IGNORE INTO seen_hook_tokens (connection_id, token, at) VALUES (?1, ?2, ?3)",
            params![conn.id, sid, now],
        )?;
        if fresh == 1 {
            let missed = Incoming::MissedCall {
                from: call.phone.clone(),
                to,
                provider_id: Some(sid),
                at: call.created_at,
            };
            inbox::apply_incoming(c, conn, &[missed], now)?;
        }
        return Ok(());
    }
    if outcome == "passed" || call.phone.is_empty() {
        return Ok(());
    }
    let provider = db::Origin::of("provider");
    let Some(contact) = inbox::caller(c, &call.phone, &provider, now)? else {
        return Ok(());
    };
    let (action, detail) = match (call.incoming, outcome) {
        (true, _) => ("answered a call", length(lasted)),
        (false, "talked") => ("called", length(lasted)),
        (false, _) => ("called", why(outcome).to_owned()),
    };
    db::activity(
        c,
        &by,
        action,
        &format!("contact:{contact}"),
        &detail,
        call.created_at,
    )?;
    c.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, contact],
    )?;
    if call.incoming {
        let ended = Incoming::CallEnded {
            from: call.phone.clone(),
            to,
            provider_id: sid,
        };
        inbox::apply_incoming(c, conn, &[ended], now)?;
    }
    Ok(())
}

// ---- What the provider is told ----------------------------------------------------------------

fn document(inner: &str) -> String {
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Response>{inner}</Response>"#)
}

fn hang_up(say: &str) -> String {
    if say.is_empty() {
        return document("<Hangup/>");
    }
    document(&format!("<Say>{}</Say><Hangup/>", xml(say)))
}

/// Puts a line in the call's room. The caller only waits there; a person opens it, and either
/// leaving ends it for both.
fn room(call: &Call, caller: Option<&str>) -> String {
    let (waits, most) = match caller {
        Some(origin) => (
            format!(
                r#" startConferenceOnEnter="false" waitUrl="{}{RING_XML}" waitMethod="GET""#,
                xml(origin)
            ),
            CALL_SECONDS + 120,
        ),
        None => (r#" startConferenceOnEnter="true""#.to_owned(), CALL_SECONDS),
    };
    document(&format!(
        r#"<Dial timeLimit="{most}"><Conference{waits} endConferenceOnExit="true" beep="false">{}</Conference></Dial><Hangup/>"#,
        xml(&call.room)
    ))
}

fn leg_url(here: &str, token: &str, at: &str) -> String {
    format!("{here}?leg={token}&at={at}")
}

/// Rings the customer, and lets whoever started the call hear it.
fn dial(call: &Call, number: &str, here: &str, token: &str) -> String {
    document(&format!(
        r#"<Dial callerId="{}" timeout="30" timeLimit="{CALL_SECONDS}" action="{}" method="POST"><Number statusCallbackEvent="answered" statusCallback="{}" statusCallbackMethod="POST">{}</Number></Dial>"#,
        xml(number),
        xml(&leg_url(here, token, "done")),
        xml(&leg_url(here, token, "picked")),
        xml(&call.phone),
    ))
}

/// Only a person presses a key, so a cell's voicemail never takes a call.
fn press_one(say: &str, here: &str, token: &str) -> String {
    let say = xml(say);
    document(&format!(
        r#"<Gather numDigits="1" timeout="8" action="{}" method="POST"><Say>{say}</Say><Say>{say}</Say></Gather><Hangup/>"#,
        xml(&leg_url(here, token, "key"))
    ))
}

/// What becomes of a post about a caller's own line.
pub(crate) enum Caller {
    /// It is none of this module's: everything goes as it would without people.
    Old,
    /// The same, for a caller people were rung for first. Their line is already picked up.
    Passed,
    Answer(String),
}

fn known(c: &Connection, post: &VoicePost, conn: &Conn) -> rusqlite::Result<Option<Call>> {
    c.query_row(
        &format!("SELECT {CALL} FROM calls c WHERE c.connection_id = ?1 AND c.provider_sid = ?2"),
        params![conn.id, post.sid],
        call_row,
    )
    .optional()
}

/// A checked post about a call to the business's number: its first, its end, or the one that
/// comes back for what answers after people.
pub(crate) fn caller_post(
    c: &Connection,
    conn: &Conn,
    post: &VoicePost,
    origin: &str,
    now: i64,
) -> rusqlite::Result<Caller> {
    if post.turn.is_some() || post.session.is_some() {
        return Ok(Caller::Old);
    }
    let call = known(c, post, conn)?;
    if post.status_callback {
        let Some(call) = call else {
            return Ok(Caller::Old);
        };
        return match call.state.as_str() {
            "passed" if call.handed => {
                finish(c, conn, &call, "passed", None, now)?;
                Ok(Caller::Passed)
            }
            "over" => Ok(Caller::Answer(document(""))),
            "talking" => {
                finish(c, conn, &call, "talked", None, now)?;
                Ok(Caller::Answer(document("")))
            }
            _ => {
                finish(c, conn, &call, "missed", None, now)?;
                Ok(Caller::Answer(document("")))
            }
        };
    }
    if let Some(call) = call {
        return match call.state.as_str() {
            "passed" => {
                c.execute(
                    "UPDATE calls SET handed = 1, deadline_at = NULL WHERE id = ?1",
                    [call.id],
                )?;
                Ok(Caller::Passed)
            }
            "over" => Ok(Caller::Answer(hang_up(""))),
            _ => Ok(Caller::Answer(room(&call, Some(origin)))),
        };
    }
    let on = people(&conn.settings);
    // shortcut: HighWest's one set of business hours is the sending hours.
    if !on.ring || send::outside_hours(c, now)?.is_some() {
        return Ok(Caller::Old);
    }
    let phone = inbox::address("text", &post.from).unwrap_or_default();
    let rings = takers(c, &phone, now)?;
    if rings.is_empty() {
        return Ok(Caller::Old);
    }
    c.execute(
        "INSERT INTO calls (connection_id, direction, phone, provider_sid, room, state, rings, deadline_at, created_at)
         VALUES (?1, 'in', ?2, ?3, ?4, 'ringing', ?5, ?6, ?7)",
        params![
            conn.id,
            phone,
            post.sid,
            format!("hw-{}", random_token()),
            json!(rings).to_string(),
            now + i64::from(on.seconds) * SECOND,
            now
        ],
    )?;
    Ok(match call_by_id(c, c.last_insert_rowid())? {
        Some(call) => Caller::Answer(room(&call, Some(origin))),
        None => Caller::Old,
    })
}

struct Leg {
    id: i64,
    person: String,
    cell: bool,
    token: String,
    sid: Option<String>,
    state: String,
}

const LEG: &str = "l.id, l.person, l.way = 'cell', l.token, l.provider_sid, l.state";

fn leg_row(r: &Row, at: usize) -> rusqlite::Result<Leg> {
    Ok(Leg {
        id: r.get(at)?,
        person: r.get(at + 1)?,
        cell: r.get(at + 2)?,
        token: r.get(at + 3)?,
        sid: r.get(at + 4)?,
        state: r.get(at + 5)?,
    })
}

fn changed(c: &Connection, sql: &str, args: impl rusqlite::Params) -> rusqlite::Result<bool> {
    Ok(c.execute(sql, args)? > 0)
}

/// Joins a person who picked up to their call, if it is still theirs to take. Asked again, it
/// says the same again.
fn connect(
    c: &Connection,
    conn: &Conn,
    (call, leg): (&Call, &Leg),
    here: &str,
    now: i64,
) -> rusqlite::Result<String> {
    let taken = match (call.incoming, leg.cell) {
        (true, true) => changed(
            c,
            "UPDATE calls SET state = 'talking', person = ?1, answered_at = ?2, deadline_at = NULL
             WHERE id = ?3 AND state = 'ringing' AND EXISTS (SELECT 1 FROM json_each(rings) WHERE value = ?1)",
            params![leg.person, now, call.id],
        )?,
        (true, false) => changed(
            c,
            "UPDATE calls SET state = 'talking', answered_at = ?2, deadline_at = NULL
             WHERE id = ?3 AND state = 'claimed' AND person = ?1",
            params![leg.person, now, call.id],
        )?,
        (false, _) => changed(
            c,
            "UPDATE calls SET state = 'dialling' WHERE id = ?1 AND state = 'starting'",
            [call.id],
        )?,
    };
    let again = leg.state == "up" && matches!(call.state.as_str(), "talking" | "dialling");
    if !taken && !again {
        return Ok(hang_up(if leg.cell && call.incoming {
            "This call was already taken, or the caller hung up. Goodbye."
        } else {
            ""
        }));
    }
    c.execute("UPDATE call_legs SET state = 'up' WHERE id = ?1", [leg.id])?;
    let number = conn.settings["number"].as_str().unwrap_or("");
    Ok(if call.incoming {
        room(call, None)
    } else {
        dial(call, number, here, &leg.token)
    })
}

/// One of HighWest's own calls to a person ended, or could not be made.
fn leg_over(
    c: &Connection,
    conn: &Conn,
    (call, leg): (&Call, &Leg),
    now: i64,
) -> rusqlite::Result<()> {
    if !changed(
        c,
        "UPDATE call_legs SET state = 'over' WHERE id = ?1 AND state != 'over'",
        [leg.id],
    )? {
        return Ok(());
    }
    let theirs = call.person.as_deref() == Some(leg.person.as_str());
    match (call.incoming, call.state.as_str()) {
        (true, "talking") if leg.state != "ringing" => finish(c, conn, call, "talked", None, now),
        // Their browser was lost before it connected: the caller waits no longer for it.
        (true, "claimed") if theirs && !leg.cell => c
            .execute(
                "UPDATE calls SET deadline_at = ?1 WHERE id = ?2",
                [now, call.id],
            )
            .map(drop),
        (true, _) => Ok(()),
        (false, "talking") => finish(c, conn, call, "talked", None, now),
        (false, "dialling") => finish(c, conn, call, "stopped", None, now),
        (false, _) => {
            let outcome = if leg.cell { "no_cell" } else { "failed" };
            finish(c, conn, call, outcome, None, now)
        }
    }
}

fn is_over(status: &str) -> bool {
    matches!(
        status,
        "completed" | "busy" | "no-answer" | "failed" | "canceled"
    )
}

/// A checked post about one of HighWest's own calls to a person, and what it does next.
pub(crate) fn leg_post(
    c: &Connection,
    conn: &Conn,
    post: &LegPost,
    origin: &str,
    now: i64,
) -> rusqlite::Result<String> {
    let found = c
        .query_row(
            &format!(
                "SELECT {CALL}, {LEG} FROM call_legs l JOIN calls c ON c.id = l.call_id
                 WHERE l.token = ?1 AND c.connection_id = ?2"
            ),
            params![post.token, conn.id],
            |r| Ok((call_row(r)?, leg_row(r, 11)?)),
        )
        .optional()?;
    let Some((call, leg)) = found else {
        return Ok(hang_up(""));
    };
    let here = format!("{origin}/c/{}", conn.key);
    // The customer's line, which has an id of its own, picked up.
    if post.step == "picked" {
        if !is_over(&post.status) {
            c.execute(
                "UPDATE calls SET state = 'talking', answered_at = ?1 WHERE id = ?2 AND state = 'dialling'",
                [now, call.id],
            )?;
        }
        return Ok(document(""));
    }
    if leg.sid.is_none() && !post.sid.is_empty() {
        c.execute(
            "UPDATE call_legs SET provider_sid = ?1 WHERE id = ?2",
            params![post.sid, leg.id],
        )?;
    }
    if post.step == "status" {
        if is_over(&post.status) {
            leg_over(c, conn, (&call, &leg), now)?;
        }
        return Ok(document(""));
    }
    if post.step == "done" {
        let outcome = match post.dialled.as_str() {
            "completed" | "answered" => "talked",
            "busy" => "busy",
            "no-answer" => "no_answer",
            _ => "failed",
        };
        finish(c, conn, &call, outcome, post.seconds, now)?;
        return Ok(hang_up(match outcome {
            "talked" => "",
            "busy" => "The line is busy. Goodbye.",
            "no_answer" => "Nobody answered. Goodbye.",
            _ => "The call couldn't be connected. Goodbye.",
        }));
    }
    if matches!(leg.state.as_str(), "over" | "hang") {
        return Ok(hang_up(""));
    }
    if post.step == "key" {
        return if post.digits == "1" {
            connect(c, conn, (&call, &leg), &here, now)
        } else {
            Ok(hang_up(""))
        };
    }
    if !leg.cell {
        return connect(c, conn, (&call, &leg), &here, now);
    }
    let (name, _) = who(c, &call.phone)?;
    Ok(match (call.incoming, call.state.as_str()) {
        (true, "ringing") => press_one(
            &format!("{name} is calling. Press 1 to take the call."),
            &here,
            &leg.token,
        ),
        (false, "starting") => press_one(&format!("Press 1 to call {name}."), &here, &leg.token),
        _ => hang_up(""),
    })
}

// ---- Ringing, and going on without people -----------------------------------------------------

/// What is to be done at the provider and on phones, written down as done before it is tried.
#[derive(Default)]
struct Due {
    /// Who, which call, and whose phones.
    pushes: Vec<(String, i64, String)>,
    cells: Vec<i64>,
    ends: Vec<String>,
    /// Callers to send on: the call, its line and how often it was tried.
    passes: Vec<(i64, String, i64)>,
    any: bool,
}

fn due(c: &Connection, now: i64) -> rusqlite::Result<Due> {
    let tx = db::unit(c)?;
    tx.execute(
        "DELETE FROM calls WHERE state = 'over' AND created_at < ?1",
        [now - 2 * DAY],
    )?;
    let conn = crate::email::active(&tx, "text")?;
    // Left behind by a stop or a restore, or by a provider that never said how it ended.
    tx.execute(
        "UPDATE calls SET state = 'over', outcome = 'failed', ended_at = ?1, deadline_at = NULL
         WHERE state != 'over' AND (connection_id IS NOT ?2 OR created_at < ?1 - 10800000
           OR (state = 'starting' AND created_at < ?1 - 120000)
           OR (state IN ('ringing', 'claimed', 'passed') AND NOT handed AND created_at < ?1 - 300000))",
        params![now, conn.as_ref().map(|conn| conn.id)],
    )?;
    let mut due = Due::default();
    let new: Vec<Call> = tx
        .prepare_cached(&format!(
            "SELECT {CALL} FROM calls c WHERE c.state = 'ringing' AND NOT c.rung"
        ))?
        .query_map([], call_row)?
        .collect::<rusqlite::Result<_>>()?;
    for call in new {
        tx.execute("UPDATE calls SET rung = 1 WHERE id = ?1", [call.id])?;
        let (name, _) = who(&tx, &call.phone)?;
        for person in &call.rings {
            due.pushes.push((person.clone(), call.id, name.clone()));
            let rung = tx.execute(
                "INSERT INTO call_legs (call_id, person, way, token, state, created_at)
                 SELECT ?1, email, 'cell', ?3, 'ringing', ?4 FROM callers
                 WHERE email = ?2 AND ring_cell AND cell IS NOT NULL
                   AND (SELECT count(*) FROM call_legs l JOIN calls k ON k.id = l.call_id
                        WHERE l.way = 'cell' AND k.direction = 'in' AND l.created_at > ?4 - 3600000) < ?5",
                params![call.id, person, random_token(), now, CELLS_HOUR],
            )?;
            if rung == 1 {
                due.cells.push(tx.last_insert_rowid());
            }
        }
    }
    due.any = tx.execute(
        "UPDATE calls SET state = 'passed', person = NULL, deadline_at = ?1
         WHERE state IN ('ringing', 'claimed') AND deadline_at <= ?1",
        [now],
    )? > 0;
    due.passes = tx
        .prepare_cached(
            "UPDATE calls SET tries = tries + 1, deadline_at = ?1 + 15000
             WHERE state = 'passed' AND NOT handed AND deadline_at <= ?1
             RETURNING id, provider_sid, tries",
        )?
        .query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // Whatever still rings for a call that is no longer theirs to take.
    tx.execute(
        "UPDATE call_legs SET state = 'hang' WHERE state = 'ringing' AND EXISTS (
           SELECT 1 FROM calls k WHERE k.id = call_legs.call_id AND CASE
             WHEN k.direction = 'out' THEN k.state = 'over'
             WHEN call_legs.way = 'cell' THEN k.state != 'ringing'
               OR NOT EXISTS (SELECT 1 FROM json_each(k.rings) WHERE value = call_legs.person)
             ELSE k.state != 'claimed' OR k.person != call_legs.person END)",
        [],
    )?;
    due.ends = tx
        .prepare_cached(
            "UPDATE call_legs SET state = 'over' WHERE state = 'hang' AND provider_sid IS NOT NULL
             RETURNING provider_sid",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.commit()?;
    Ok(due)
}

/// When a call next goes on by itself.
fn next(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(deadline_at) FROM calls WHERE state != 'over'",
        [],
        |r| r.get(0),
    )
}

/// Does what is due at `now`. What goes to the provider runs on by itself, so a slow answer about
/// one call never holds up another.
pub async fn pass(s: &Arc<AppState>, now: i64) -> Result<JoinSet<()>, db::DbError> {
    let mut work = JoinSet::new();
    let due = s.db.call(move |c| due(c, now)).await?;
    if due.any {
        s.calls.changed();
    }
    for (email, id, name) in due.pushes {
        let s = s.clone();
        work.spawn(async move {
            let (title, url) = (format!("{name} is calling"), format!("/calls/{id}"));
            let tag = format!("call-{id}");
            let keep = Duration::from_secs(30);
            let _ = crate::push::ring(&s, &email, &title, "Tap to answer.", &url, &tag, keep).await;
        });
    }
    if due.cells.is_empty() && due.ends.is_empty() && due.passes.is_empty() {
        return Ok(work);
    }
    let Some(l) = line(s).await? else {
        return Ok(work);
    };
    let l = Arc::new(l);
    for leg in due.cells {
        let (s, l) = (s.clone(), l.clone());
        work.spawn(async move {
            ring_person(&s, &l, leg).await;
        });
    }
    for sid in due.ends {
        let l = l.clone();
        work.spawn_blocking(move || {
            let _ = l.provider.change_call(&l.made, &sid, None);
        });
    }
    for (id, sid, tries) in due.passes {
        let (s, l) = (s.clone(), l.clone());
        work.spawn(async move { pass_on(&s, l, id, sid, tries).await });
    }
    Ok(work)
}

/// Sends a caller nobody took on to what answers without people.
async fn pass_on(s: &Arc<AppState>, l: Arc<Line>, id: i64, sid: String, tries: i64) {
    let url = format!("{}/c/{}?after=people", s.origin, l.conn.key);
    let (at, line) = (l.clone(), sid.clone());
    let sent =
        tokio::task::spawn_blocking(move || at.provider.change_call(&at.made, &line, Some(&url)))
            .await
            .unwrap_or(Err(ProviderError::Temporary("unreadable")));
    let again = match sent {
        Ok(()) => return,
        Err(ProviderError::Permanent(_)) => false,
        Err(_) => tries < TRIES,
    };
    if !again {
        // The caller is gone, or can't be sent anywhere: nobody is left listening to it ring.
        let at = l.clone();
        let _ = tokio::task::spawn_blocking(move || at.provider.change_call(&at.made, &sid, None))
            .await;
    }
    let _ =
        s.db.call(move |c| {
            let now = now_ms();
            if again {
                return c
                    .execute(
                        "UPDATE calls SET deadline_at = ?1 WHERE id = ?2 AND state = 'passed' AND NOT handed",
                        [now + 2 * SECOND, id],
                    )
                    .map(drop);
            }
            match call_by_id(c, id)? {
                Some(call) if call.state == "passed" && !call.handed => {
                    let tx = db::unit(c)?;
                    finish(&tx, &l.conn, &call, "missed", None, now)?;
                    tx.commit()
                }
                _ => Ok(()),
            }
        })
        .await;
    s.calls.changed();
}

/// Starts HighWest's call to a person. False when the provider would not.
async fn ring_person(s: &Arc<AppState>, l: &Arc<Line>, leg: i64) -> bool {
    let read = s.db.call(move |c| {
        c.query_row(
            &format!(
                "SELECT {LEG}, k.cell, c.deadline_at, c.direction = 'in' FROM call_legs l
                 JOIN calls c ON c.id = l.call_id LEFT JOIN callers k ON k.email = l.person WHERE l.id = ?1"
            ),
            [leg],
            |r| {
                let end: Option<i64> = r.get(7)?;
                Ok((leg_row(r, 0)?, r.get::<_, Option<String>>(6)?, end, r.get::<_, bool>(8)?))
            },
        )
        .optional()
    });
    let Ok(Some((leg, cell, end, incoming))) = read.await else {
        return false;
    };
    let here = format!("{}/c/{}", s.origin, l.conn.key);
    let (at, id) = (l.clone(), leg.id);
    let started = tokio::task::spawn_blocking(move || {
        let to = match (&cell, leg.cell) {
            (Some(cell), true) => Ring::Cell(cell),
            (None, true) => return Err(ProviderError::Permanent("refused")),
            (_, false) => Ring::Browser(&at.made["people"][&leg.person]),
        };
        // A cell rings no longer than the caller waits for it; providers take 5 seconds or more.
        let left = end
            .filter(|_| incoming && leg.cell)
            .map(|end| (end - now_ms()) / SECOND);
        at.provider.start_call(
            &at.made,
            &OutCall {
                to,
                url: &leg_url(&here, &leg.token, "answer"),
                status_url: &leg_url(&here, &leg.token, "status"),
                ring_seconds: left.unwrap_or(30).clamp(5, 60),
            },
        )
    })
    .await
    .unwrap_or(Err(ProviderError::Temporary("unreadable")));
    let l = l.clone();
    let ok = started.is_ok();
    let _ =
        s.db.call(move |c| {
            let tx = db::unit(c)?;
            match started {
                Ok(Some(sid)) => {
                    tx.execute(
                        "UPDATE call_legs SET provider_sid = coalesce(provider_sid, ?1) WHERE id = ?2",
                        params![sid, id],
                    )?;
                }
                Ok(None) => {}
                // No call came of it, as far as anyone can tell.
                Err(_) => {
                    let found = tx
                        .query_row(
                            &format!("SELECT {CALL}, {LEG} FROM call_legs l JOIN calls c ON c.id = l.call_id WHERE l.id = ?1"),
                            [id],
                            |r| Ok((call_row(r)?, leg_row(r, 11)?)),
                        )
                        .optional()?;
                    if let Some((call, leg)) = found {
                        leg_over(&tx, &l.conn, (&call, &leg), now_ms())?;
                    }
                }
            }
            tx.commit()
        })
        .await;
    // Its id may be what ending it waited for.
    s.calls.changed();
    ok
}

pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let wait = match pass(&s, now_ms()).await {
                Ok(mut work) => {
                    work.detach_all();
                    match s.db.call(|c| next(c)).await {
                        Ok(Some(at)) => (at - now_ms()).clamp(50, 60 * SECOND),
                        _ => 60 * SECOND,
                    }
                }
                Err(_) => 5 * SECOND,
            };
            tokio::select! {
                () = s.calls.wake.notified() => {}
                () = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
            }
        }
    });
}

// ---- The ringing sound ------------------------------------------------------------------------

/// What a waiting caller hears. Anyone may ask for it: a provider does, with nothing to show.
pub(crate) const RING_XML: &str = "/ring.xml";
pub(crate) const RING_WAV: &str = "/ring.wav";

/// The North American ringing tone: 440 and 480 Hz, two seconds on and four off.
fn ring_wav() -> Vec<u8> {
    const RATE: u32 = 8000;
    let samples = RATE * 6;
    let bytes = samples * 2;
    let mut wav = Vec::with_capacity(bytes as usize + 44);
    wav.extend(b"RIFF");
    wav.extend((bytes + 36).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    // Plain samples, one channel.
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for i in 0..samples {
        let t = f64::from(i) / f64::from(RATE) * std::f64::consts::TAU;
        let on = i < RATE * 2;
        let sound = if on {
            ((t * 440.0).sin() + (t * 480.0).sin()) * 4000.0
        } else {
            0.0
        };
        wav.extend((sound as i16).to_le_bytes());
    }
    wav
}

pub(crate) fn ring_sound(path: &str, origin: &str) -> Response {
    static WAV: LazyLock<Vec<u8>> = LazyLock::new(ring_wav);
    let keep = (header::CACHE_CONTROL, "public, max-age=3600");
    if path == RING_WAV {
        return ([(header::CONTENT_TYPE, "audio/wav"), keep], WAV.as_slice()).into_response();
    }
    // Longer than anybody is kept waiting.
    let doc = document(&format!(
        r#"<Play loop="20">{}{RING_WAV}</Play>"#,
        xml(origin)
    ));
    let kind = (header::CONTENT_TYPE, "text/xml; charset=utf-8");
    ([kind, keep], doc).into_response()
}

// ---- What pages ask ---------------------------------------------------------------------------

fn no(status: StatusCode, words: &str) -> Response {
    (status, Json(json!({ "error": words }))).into_response()
}

/// Only a person, and no viewer, makes or takes a call.
fn refused(me: &Person) -> Option<Response> {
    if me.agent.is_some() {
        return Some(no(StatusCode::FORBIDDEN, "Only a person can make a call."));
    }
    need_member(me)
}

fn names(row: &Call, c: &Connection) -> rusqlite::Result<Value> {
    let (name, contact) = who(c, &row.phone)?;
    Ok(json!({
        "id": row.id,
        "who": name,
        "phone": shown_phone(&row.phone),
        "contact": contact,
        "state": row.state,
        "in": row.incoming,
        "since": row.answered_at,
    }))
}

/// What a page shows of calls: those that ring this person, the one they are on, and how their
/// last one ended, for a moment.
fn look(c: &Connection, me: &str, now: i64) -> rusqlite::Result<Value> {
    let ring = c
        .prepare_cached(&format!(
            "SELECT {CALL} FROM calls c WHERE c.state = 'ringing'
               AND EXISTS (SELECT 1 FROM json_each(c.rings) WHERE value = ?1) ORDER BY c.id"
        ))?
        .query_map([me], call_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mine = c
        .query_row(
            &format!(
                "SELECT {CALL}, EXISTS (SELECT 1 FROM call_legs l WHERE l.call_id = c.id AND l.person = ?1
                   AND l.way = 'cell') FROM calls c
                 WHERE c.person = ?1 AND c.state NOT IN ('over', 'ringing', 'passed') ORDER BY c.id DESC LIMIT 1"
            ),
            [me],
            |r| Ok((call_row(r)?, r.get::<_, bool>(11)?)),
        )
        .optional()?;
    let last = c
        .query_row(
            "SELECT id, outcome, (ended_at - answered_at) / 1000 FROM calls
             WHERE person = ?1 AND state = 'over' AND ended_at > ?2 ORDER BY ended_at DESC LIMIT 1",
            params![me, now - 20 * SECOND],
            |r| {
                let (outcome, lasted): (String, Option<i64>) = (r.get(1)?, r.get(2)?);
                let words = match outcome.as_str() {
                    "talked" => format!("Call ended, {}", length(lasted.unwrap_or(0))),
                    "missed" => "The caller hung up".into(),
                    "stopped" => "Call ended".into(),
                    other => format!("Call ended: {}", why(other)),
                };
                Ok(json!({ "id": r.get::<_, i64>(0)?, "words": words }))
            },
        )
        .optional()?;
    let mine = match mine {
        Some((call, cell)) => {
            let mut v = names(&call, c)?;
            v["cell"] = cell.into();
            v
        }
        None => Value::Null,
    };
    Ok(json!({
        "ring": ring.iter().map(|call| names(call, c)).collect::<rusqlite::Result<Vec<_>>>()?,
        "mine": mine,
        "last": last,
    }))
}

/// Answers at once when there is news since `seen`, else as soon as there is. Asking is also how
/// HighWest knows that a page of this person's is open.
pub async fn now(
    State(s): S,
    Extension(me): Extension<Person>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let seen = q.get("seen").cloned().unwrap_or_default();
    let mut changes = s.calls.changes.subscribe();
    let until = Instant::now() + HOLD;
    let mut first = true;
    loop {
        changes.borrow_and_update();
        let email = me.email.clone();
        let read =
            s.db.call(move |c| {
                let now = now_ms();
                if first {
                    c.prepare_cached(
                        "INSERT INTO callers (email, page_at) VALUES (?1, ?2)
                         ON CONFLICT (email) DO UPDATE SET page_at = excluded.page_at
                         WHERE page_at < excluded.page_at - 10000",
                    )?
                    .execute(params![email, now])?;
                }
                look(c, &email, now)
            })
            .await;
        first = false;
        let Ok(mut said) = read else {
            return oops();
        };
        let mark: String = Sha256::digest(said.to_string())[..6]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let stop = s.calls.stopping.load(Ordering::Relaxed);
        if mark != seen || stop || Instant::now() >= until {
            said["seen"] = mark.into();
            return ([(header::CACHE_CONTROL, "no-store")], Json(said)).into_response();
        }
        let _ = tokio::time::timeout_at(until, changes.changed()).await;
    }
}

const ON_ONE: &str = "You\u{2019}re already on a call. End it first.";

/// Whether this person has a call going.
const BUSY: &str = "SELECT 1 FROM calls b WHERE b.person = ?1
    AND b.state IN ('claimed', 'starting', 'dialling', 'talking')";

/// Starts a call to a customer: the page signs in and says when it is ready, or the person's own
/// cell rings at once.
pub async fn start(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let typed = f.get("to").map(String::as_str).unwrap_or_default();
    let phone = match typed_phone(typed) {
        Ok(Some(phone)) if texts::textable(&phone) => phone,
        _ => {
            return no(
                StatusCode::UNPROCESSABLE_ENTITY,
                "HighWest calls ordinary US and Canadian numbers only.",
            );
        }
    };
    let cell = f.get("way").is_some_and(|way| way == "cell");
    let email = me.email.clone();
    let begun = s
        .db
        .call(move |c| {
            let now = now_ms();
            let tx = db::unit(c)?;
            let Some(conn) = crate::email::active(&tx, "text")?
                .filter(|conn| conn.state == "connected" && people(&conn.settings).out)
            else {
                return Ok(Err("Calls are off. An admin can turn them on in Settings, Texts."));
            };
            if conn.settings["number"] == phone.as_str() {
                return Ok(Err("That\u{2019}s your business\u{2019}s own number."));
            }
            let own: Option<String> = tx
                .query_row("SELECT cell FROM callers WHERE email = ?1", [&email], |r| r.get(0))
                .optional()?
                .flatten();
            if cell && own.is_none() {
                return Ok(Err("Save your cell number under Phone notifications first."));
            }
            if cell && own.as_deref() == Some(phone.as_str()) {
                return Ok(Err("That\u{2019}s your own cell."));
            }
            if tx.query_row(&format!("SELECT EXISTS ({BUSY})"), [&email], |r| r.get(0))? {
                return Ok(Err(ON_ONE));
            }
            for (limits, person) in [(PERSON_LIMITS, Some(&email)), (ALL_LIMITS, None)] {
                for (within, most) in limits {
                    let made: i64 = tx.query_row(
                        "SELECT count(*) FROM calls WHERE direction = 'out' AND created_at > ?1
                           AND (?2 IS NULL OR person = ?2)",
                        params![now - within, person],
                        |r| r.get(0),
                    )?;
                    if made >= most {
                        return Ok(Err(if person.is_some() {
                            "You\u{2019}ve made a lot of calls. Wait a while, then try again."
                        } else {
                            "Your business has made a lot of calls. Wait a while, then try again."
                        }));
                    }
                }
            }
            tx.execute(
                "INSERT INTO calls (connection_id, direction, phone, room, state, person, created_at)
                 VALUES (?1, 'out', ?2, ?3, 'starting', ?4, ?5)",
                params![conn.id, phone, format!("hw-{}", random_token()), email, now],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(Ok(id))
        })
        .await;
    let id = match begun {
        Ok(Ok(id)) => id,
        Ok(Err(words)) => return no(StatusCode::CONFLICT, words),
        Err(_) => return oops(),
    };
    s.calls.changed();
    let login = if cell {
        reach(&s, &me.email, id, "cell")
            .await
            .then_some(Value::Null)
    } else {
        login(&s, &me.email).await
    };
    let Some(login) = login else {
        give_up(&s, &me.email, id).await;
        return no(StatusCode::BAD_GATEWAY, NOT_NOW);
    };
    Json(json!({ "id": id, "login": login })).into_response()
}

const NOT_NOW: &str = "Your phone provider couldn\u{2019}t start the call. Try again.";

/// Rings this person for their call, once.
async fn reach(s: &Arc<AppState>, email: &str, id: i64, way: &'static str) -> bool {
    let email = email.to_owned();
    let leg =
        s.db.call(move |c| {
            let rung = c.execute(
                "INSERT INTO call_legs (call_id, person, way, token, state, created_at)
                 SELECT id, ?2, ?3, ?4, 'ringing', ?5 FROM calls
                 WHERE id = ?1 AND person = ?2 AND state IN ('claimed', 'starting')
                   AND NOT EXISTS (SELECT 1 FROM call_legs WHERE call_id = ?1 AND person = ?2 AND way = ?3
                     AND state != 'over')",
                params![id, email, way, random_token(), now_ms()],
            )?;
            Ok((rung == 1).then(|| c.last_insert_rowid()))
        })
        .await;
    let Ok(Some(leg)) = leg else {
        return false;
    };
    let Ok(Some(l)) = line(s).await else {
        return false;
    };
    ring_person(s, &Arc::new(l), leg).await
}

/// This person lets a call go: a caller rings on to what comes next, and their own call ends.
async fn give_up(s: &Arc<AppState>, email: &str, id: i64) {
    let email = email.to_owned();
    let _ =
        s.db.call(move |c| {
            let now = now_ms();
            let tx = db::unit(c)?;
            let call = call_by_id(&tx, id)?
                .filter(|call| call.person.as_deref() == Some(email.as_str()));
            let conn = crate::email::active(&tx, "text")?;
            if let (Some(call), Some(conn)) = (call, conn) {
                match call.state.as_str() {
                    "claimed" => {
                        tx.execute("UPDATE calls SET deadline_at = ?1 WHERE id = ?2", [now, id])?;
                    }
                    "starting" => finish(&tx, &conn, &call, "stopped", None, now)?,
                    _ => {}
                }
                tx.execute(
                    "UPDATE call_legs SET state = 'hang' WHERE call_id = ?1 AND person = ?2 AND state != 'over'",
                    params![id, email],
                )?;
            }
            tx.commit()
        })
        .await;
    s.calls.changed();
}

/// Answer, tapped: the first to get here has the caller.
pub async fn take(State(s): S, Extension(me): Extension<Person>, Path(id): Path<i64>) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let email = me.email.clone();
    let took =
        s.db.call(move |c| {
            if c.query_row(&format!("SELECT EXISTS ({BUSY})"), [&email], |r| r.get(0))? {
                return Ok(Err(ON_ONE));
            }
            let took = changed(
                c,
                "UPDATE calls SET state = 'claimed', person = ?1, deadline_at = ?2
                 WHERE id = ?3 AND state = 'ringing' AND EXISTS (SELECT 1 FROM json_each(rings) WHERE value = ?1)",
                params![email, now_ms() + HELD, id],
            )?;
            Ok(if took {
                Ok(())
            } else {
                Err("This call was already taken, or the caller hung up.")
            })
        })
        .await;
    match took {
        Ok(Ok(())) => s.calls.changed(),
        Ok(Err(words)) => return no(StatusCode::CONFLICT, words),
        Err(_) => return oops(),
    }
    match login(&s, &me.email).await {
        Some(login) => Json(json!({ "id": id, "login": login })).into_response(),
        None => {
            give_up(&s, &me.email, id).await;
            no(StatusCode::BAD_GATEWAY, NOT_NOW)
        }
    }
}

/// The page is signed in and can be rung.
pub async fn ready(State(s): S, Extension(me): Extension<Person>, Path(id): Path<i64>) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    if reach(&s, &me.email, id, "browser").await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        give_up(&s, &me.email, id).await;
        no(
            StatusCode::CONFLICT,
            "The call couldn\u{2019}t be connected.",
        )
    }
}

/// A new login for a call that outlasts the one it began with.
pub async fn renew(State(s): S, Extension(me): Extension<Person>, Path(id): Path<i64>) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let email = me.email.clone();
    let on = s.db.call(move |c| {
        c.query_row(
            &format!("SELECT EXISTS ({BUSY} AND b.id = ?2)"),
            params![email, id],
            |r| r.get::<_, bool>(0),
        )
    });
    match on.await {
        Ok(true) => {}
        Ok(false) => return no(StatusCode::CONFLICT, "This call is over."),
        Err(_) => return oops(),
    }
    match login(&s, &me.email).await {
        Some(login) => Json(json!({ "id": id, "login": login })).into_response(),
        None => no(StatusCode::BAD_GATEWAY, NOT_NOW),
    }
}

pub async fn end(State(s): S, Extension(me): Extension<Person>, Path(id): Path<i64>) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    give_up(&s, &me.email, id).await;
    StatusCode::NO_CONTENT.into_response()
}

/// It stops ringing for this person. Once nobody is left, the caller waits no longer.
pub async fn decline(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let done =
        s.db.call(move |c| {
            c.execute(
                "UPDATE calls SET rings = (SELECT json_group_array(value) FROM json_each(rings) WHERE value != ?1)
                 WHERE id = ?2 AND state = 'ringing'",
                params![me.email, id],
            )?;
            c.execute(
                "UPDATE calls SET deadline_at = ?1 WHERE id = ?2 AND state = 'ringing' AND rings = '[]'",
                [now_ms(), id],
            )
        })
        .await;
    if done.is_err() {
        return oops();
    }
    s.calls.changed();
    StatusCode::NO_CONTENT.into_response()
}

// ---- Pages ------------------------------------------------------------------------------------

/// The call buttons for one number; nothing when this person can't call, or it can't be called.
pub(crate) fn buttons(me: &Person, phone: Option<&str>) -> Markup {
    let on = me.calls.filter(|on| on.out);
    html! {
        @if let (Some(on), Some(phone)) = (on, phone.filter(|p| texts::textable(p))) {
            a.btn href=(format!("/call?to={}", crate::web::url_encode(phone))) data-call=(phone) { "Call" }
            @if on.cell {
                a.btn href=(format!("/call?to={}", crate::web::url_encode(phone))) data-call=(phone) data-way="cell" { "Call from my cell" }
            }
        }
    }
}

/// The dial pad.
pub async fn page(
    State(_s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let Some(on) = me.calls.filter(|on| on.out) else {
        return bare(
            StatusCode::NOT_FOUND,
            "Calls from HighWest are off. An admin can turn them on in Settings, Texts.",
        );
    };
    let to = q.get("to").map(String::as_str).unwrap_or_default();
    let shown = typed_phone(to).ok().flatten();
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Call" } }
            form.card.section.stack-sm.dial-pad data-dial {
                div.field {
                    label for="to" { "Phone number" }
                    input.input.mono id="to" name="to" type="tel" autocomplete="off" maxlength="40" required aria-describedby="to_help"
                        value=(shown.as_deref().map_or(to.into(), shown_phone));
                    div.t-meta id="to_help" { "Any ordinary US or Canadian number. They see your business\u{2019}s number." }
                }
                div.keys role="group" aria-label="Dial pad" {
                    @for key in KEYS { button.btn type="button" data-key=(key) { (key) } }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Call" }
                    @if on.cell { button.btn type="submit" name="way" value="cell" { "Call from my cell" } }
                }
                @if on.cell {
                    p.t-meta { "Call uses this device\u{2019}s microphone. Call from my cell rings your cell first; press 1 and it calls them." }
                } @else {
                    p.t-meta { "Call uses this device\u{2019}s microphone. To call from your own cell too, save its number under " a href="/phone" { "Phone notifications" } "." }
                }
                noscript { p.field-error { "Calls need JavaScript turned on." } }
            }
        }
    };
    let crumbs = [("Call", "/call")];
    shell(&me, theme_of(&h), "/call", "Call", &crumbs, body).into_response()
}

const KEYS: [&str; 12] = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "*", "0", "#"];

/// The page a ringing phone's notification opens: one tap on Answer and the caller is there.
pub async fn answer_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let email = me.email.clone();
    let read =
        s.db.call(move |c| {
            let Some(call) = call_by_id(c, id)?.filter(|call| {
                call.incoming
                    && (call.rings.contains(&email) || call.person.as_deref() == Some(&email))
            }) else {
                return Ok(None);
            };
            let taker = match &call.person {
                Some(p) => c
                    .query_row("SELECT name FROM staff WHERE email = ?1", [p], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                    .filter(|name| !name.is_empty())
                    .or_else(|| Some(p.clone())),
                None => None,
            };
            let (name, contact) = who(c, &call.phone)?;
            Ok(Some((call, name, contact, taker)))
        })
        .await;
    let (call, name, contact, taker) = match read {
        Ok(Some(found)) => found,
        // Calls are kept two days, and a declined one is no longer this person's.
        Ok(None) => return Redirect::to("/conversations").into_response(),
        Err(_) => return oops(),
    };
    let mine = call.person.as_deref() == Some(me.email.as_str());
    let words = match call.state.as_str() {
        "ringing" => "Calling your business now.".to_owned(),
        "claimed" | "talking" if mine => "You have this call.".to_owned(),
        "passed" => "Nobody took this call in time, so it was answered without you.".to_owned(),
        _ => match taker {
            Some(_) if mine => "You took this call. It\u{2019}s over.".to_owned(),
            Some(taker) => format!("{taker} took this call."),
            None => "This call is over.".to_owned(),
        },
    };
    let body = html! {
        main.page.page-form data-answer=(id) {
            section.card.section.stack-sm.answer {
                h1.t-page { (name) }
                @if !call.phone.is_empty() && shown_phone(&call.phone) != name { p.mono { (shown_phone(&call.phone)) } }
                p role="status" { (words) }
                @if call.state == "ringing" {
                    div.form-actions {
                        button.btn.btn-primary type="button" data-take=(id) { "Answer" }
                        button.btn type="button" data-decline=(id) { "Decline" }
                    }
                } @else if let Some(contact) = contact {
                    div.form-actions { a.btn href=(format!("/conversations/{contact}")) { "Open conversation" } }
                }
            }
        }
    };
    let here = format!("/calls/{id}");
    shell(&me, theme_of(&h), &here, &name, &[("Call", "")], body).into_response()
}

/// A person's own settings for calls.
pub(crate) struct Mine {
    /// Callers ring people here.
    rings: bool,
    ring: bool,
    cell: Option<String>,
    ring_cell: bool,
}

/// None while calls are off.
pub(crate) fn mine(c: &Connection, email: &str) -> rusqlite::Result<Option<Mine>> {
    let Some(conn) = crate::email::active(c, "text")? else {
        return Ok(None);
    };
    let on = people(&conn.settings);
    if !on.ring && !on.out {
        return Ok(None);
    }
    let saved = c
        .query_row(
            "SELECT ring, cell, ring_cell FROM callers WHERE email = ?1",
            [email],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (ring, cell, ring_cell) = saved.unwrap_or((true, None, false));
    Ok(Some(Mine {
        rings: on.ring,
        ring,
        cell,
        ring_cell,
    }))
}

/// The card on a person's own page.
pub(crate) fn mine_card(m: &Mine) -> Markup {
    html! {
        section.card.section id="calls" {
            h2.t-section { "Calls" }
            form.stack-sm method="post" action="/phone/calls" {
                @if m.rings {
                    label.choice {
                        input.check type="checkbox" name="ring" value="yes" checked[m.ring];
                        span { "Ring me when a customer calls" }
                    }
                    p.t-meta { "Every open HighWest page rings, and phones with notifications on show one. You hear about your own contacts, and about everyone else\u{2019}s when their owner isn\u{2019}t taking calls." }
                } @else if m.ring {
                    input type="hidden" name="ring" value="yes";
                }
                div.field {
                    label for="cell" { "Your own cell" }
                    input.input.mono id="cell" name="cell" type="tel" autocomplete="tel" maxlength="40" value=(m.cell.as_deref().map_or("".into(), shown_phone));
                    div.t-meta { "For calling customers from it with your business\u{2019}s number. Leave empty for none." }
                }
                @if m.rings {
                    label.choice {
                        input.check type="checkbox" name="ring_cell" value="yes" checked[m.ring_cell];
                        span { "Also ring my cell" }
                    }
                    p.t-meta { "It rings like any call; press 1 to take it. An iPhone can\u{2019}t ring for HighWest like a phone call while it\u{2019}s locked: it only shows a notification. Ringing your cell is the sure way." }
                } @else if m.ring_cell {
                    input type="hidden" name="ring_cell" value="yes";
                }
                div { button.btn type="submit" { "Save" } }
            }
        }
    }
}

pub(crate) const NOT_A_CELL: &str = "cell";
pub(crate) const NO_CELL: &str = "nocell";

pub async fn save_mine(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let on = |name: &str| f.get(name).is_some_and(|v| v == "yes");
    let typed = f.get("cell").map(String::as_str).unwrap_or_default();
    let cell = match typed_phone(typed) {
        Ok(None) => None,
        Ok(Some(n)) if texts::textable(&n) => Some(n),
        _ => return Redirect::to(&format!("/phone?calls={NOT_A_CELL}#calls")).into_response(),
    };
    let (ring, ring_cell) = (on("ring"), on("ring_cell"));
    if ring_cell && cell.is_none() {
        return Redirect::to(&format!("/phone?calls={NO_CELL}#calls")).into_response();
    }
    let saved =
        s.db.call(move |c| {
            // Ringing the business's own number would come straight back here.
            let ours = crate::email::active(c, "text")?
                .is_some_and(|conn| cell.is_some() && conn.settings["number"].as_str() == cell.as_deref());
            if ours {
                return Ok(false);
            }
            c.execute(
                "INSERT INTO callers (email, ring, cell, ring_cell) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (email) DO UPDATE SET ring = excluded.ring, cell = excluded.cell, ring_cell = excluded.ring_cell",
                params![me.email, ring, cell, ring_cell],
            )?;
            db::activity(c, &actor_of(&me), "changed own call settings", "settings", "", now_ms())?;
            Ok(true)
        })
        .await;
    match saved {
        Ok(true) => Redirect::to("/phone?calls=saved#calls").into_response(),
        Ok(false) => Redirect::to(&format!("/phone?calls={NOT_A_CELL}#calls")).into_response(),
        Err(_) => oops(),
    }
}

// ---- In the conversation ----------------------------------------------------------------------

/// One line of a conversation: who called whom and how it went, and when.
pub(crate) struct Line2 {
    pub at: i64,
    pub actor: String,
    pub words: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_read_as_people_say_them() {
        assert_eq!(length(-3), "0 s");
        assert_eq!(length(45), "45 s");
        assert_eq!(length(120), "2 min");
        assert_eq!(length(125), "2 min 5 s");
    }

    #[test]
    fn the_ringing_sound_is_a_whole_wav() {
        let wav = ring_wav();
        assert_eq!(wav.len(), 44 + 8000 * 6 * 2);
        assert_eq!(&wav[..4], b"RIFF");
        assert!(wav[44..44 + 32_000].iter().any(|b| *b != 0));
        assert!(wav[44 + 32_000..].iter().all(|b| *b == 0));
    }
}
