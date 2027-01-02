//! Notifications on people's phones (Web Push). Each person turns them on for their own phone;
//! its browser gives an address and keys, and what HighWest posts there only that browser can
//! read. The address comes from outside, so it is held to a webhook's rules.

use crate::auth::Person;
use crate::email::SealKey;
use crate::web::{clean, icon, need_member, oops, shell, shown_phone, theme_of, title_of};
use crate::webhooks::{self, Net, Outcome};
use crate::{AppState, assets, calendar, db, now_ms, outbox_ui, sign_in, time};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64};
use hkdf::Hkdf;
use maud::{Markup, html};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::point::AffineCoordinates;
use p256::{PublicKey, SecretKey};
use rusqlite::{Connection, OptionalExtension, ToSql, params};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

type S = State<Arc<AppState>>;

/// What a phone can be told of, each with its own switch on it.
const KINDS: [(&str, &str); 7] = [
    ("messages", "A customer writes"),
    ("leads", "A new lead comes in"),
    ("calls", "You miss a call"),
    ("bookings", "A customer books, moves or cancels"),
    ("approvals", "A message waits for your approval"),
    ("failures", "A message couldn\u{2019}t be sent"),
    ("tasks", "Your tasks for the day, at 8 in the morning"),
];
/// Often many at once, so they ring once and then together.
const TOGETHER: [&str; 3] = ["approvals", "failures", "tasks"];

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Older news is on Today and in Conversations; a phone need not ring for it.
const FRESH: i64 = HOUR;
/// How long a push service keeps one for a phone that is off or has no signal.
const KEPT: Duration = Duration::from_secs(4 * 3600);
const PER_PERSON: i64 = 5;
/// Of each kind, so many to approve never keep a customer's message from ringing.
const PER_HOUR: i64 = 60;
/// How long the next ones of a kind in `TOGETHER` are gathered.
const GATHER: i64 = 15 * MINUTE;
/// When a task that is due today rings, on the business clock.
const TASKS_AT: i8 = 8;
/// A server that was down in the morning still says it until noon.
const TASKS_LATE: i64 = 4 * HOUR;
/// Minutes until each next try.
const RETRIES: [i64; 3] = [1, 5, 15];
const AT_ONCE: usize = 8;
const WORDS: usize = 300;

// ---- What only the phone can read (RFC 8291, RFC 8188) --------------------------------------

fn expand(salt: &[u8], secret: &[u8], info: &[u8], out: &mut [u8]) -> Option<()> {
    Hkdf::<Sha256>::new(Some(salt), secret)
        .expand(info, out)
        .ok()
}

/// None when the phone's keys are no keys.
fn encrypt(
    p256dh: &[u8],
    auth: &[u8],
    once: &SecretKey,
    salt: &[u8; 16],
    plain: &[u8],
) -> Option<Vec<u8>> {
    let theirs = PublicKey::from_sec1_bytes(p256dh).ok()?;
    let ours = once.public_key().to_sec1_bytes();
    let shared = (theirs.to_projective() * *once.to_nonzero_scalar())
        .to_affine()
        .x();
    let info = [&b"WebPush: info\0"[..], p256dh, &ours].concat();
    let (mut ikm, mut key, mut nonce) = ([0; 32], [0; 16], [0; 12]);
    expand(auth, &shared, &info, &mut ikm)?;
    expand(salt, &ikm, b"Content-Encoding: aes128gcm\0", &mut key)?;
    expand(salt, &ikm, b"Content-Encoding: nonce\0", &mut nonce)?;
    let sealed = Aes128Gcm::new(&key.into())
        .encrypt(Nonce::from_slice(&nonce), &[plain, &[2]].concat()[..])
        .ok()?;
    let size = 4096u32.to_be_bytes();
    Some([&salt[..], &size, &[ours.len() as u8], &ours, &sealed].concat())
}

fn once() -> (SecretKey, [u8; 16]) {
    let mut salt = [0; 16];
    getrandom::getrandom(&mut salt).expect("system randomness");
    loop {
        let mut key = [0; 32];
        getrandom::getrandom(&mut key).expect("system randomness");
        if let Ok(key) = SecretKey::from_slice(&key) {
            return (key, salt);
        }
    }
}

/// What HighWest signs its notifications with. It comes from `HW_SECRET`, so a restored copy
/// keeps every phone; with a new secret each phone is turned on again.
fn signer(seal: &SealKey) -> SigningKey {
    (0..=u8::MAX)
        .find_map(|n| SecretKey::from_slice(&seal.derive(&format!("phone notifications {n}"))).ok())
        .expect("nearly every 32 bytes are a key")
        .into()
}

fn public_key(key: &SigningKey) -> String {
    B64.encode(PublicKey::from(key.verifying_key()).to_sec1_bytes())
}

/// The `Authorization` for one push service (RFC 8292).
fn vapid(key: &SigningKey, host: &str, origin: &str, now: i64) -> String {
    let head = B64.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = json!({
        "aud": format!("https://{host}"),
        "exp": (now + 12 * HOUR) / 1000,
        "sub": origin,
    });
    let said = format!("{head}.{}", B64.encode(claims.to_string()));
    let signed: Signature = key.sign(said.as_bytes());
    format!(
        "vapid t={said}.{}, k={}",
        B64.encode(signed.to_bytes()),
        public_key(key)
    )
}

// ---- Sending --------------------------------------------------------------------------------

#[derive(Clone)]
struct Phone {
    endpoint: String,
    p256dh: Vec<u8>,
    auth: Vec<u8>,
}

fn phone_row(r: &rusqlite::Row) -> rusqlite::Result<Phone> {
    Ok(Phone {
        endpoint: r.get(0)?,
        p256dh: r.get(1)?,
        auth: r.get(2)?,
    })
}

/// One post, blocking: the address is checked again and nothing else is connected to.
fn post(
    net: &Net,
    own: &[String],
    key: &SigningKey,
    origin: &str,
    phone: &Phone,
    said: &Value,
    ttl: Duration,
) -> Outcome {
    let started = Instant::now();
    let Ok(host) = webhooks::host_of(&phone.endpoint, own) else {
        return Outcome::NotPublic;
    };
    let (once, salt) = once();
    let Some(body) = encrypt(
        &phone.p256dh,
        &phone.auth,
        &once,
        &salt,
        said.to_string().as_bytes(),
    ) else {
        return Outcome::NoSecret;
    };
    let (agent, url) = match webhooks::pinned(net, &host, &phone.endpoint, started, 64 * 1024) {
        Ok(ready) => ready,
        Err(why) => return why,
    };
    let sent = agent
        .post(&url)
        .set("Authorization", &vapid(key, &host, origin, now_ms()))
        .set("Content-Encoding", "aes128gcm")
        .set("Content-Type", "application/octet-stream")
        .set("TTL", &ttl.as_secs().to_string())
        .set("Urgency", "high")
        .send_bytes(&body);
    match sent {
        Ok(res) | Err(ureq::Error::Status(_, res)) => Outcome::Answered(res.status(), None),
        Err(ureq::Error::Transport(t)) => webhooks::failure(&t),
    }
}

/// Phones that may hear: not given up by their push service, signed in still, and no viewer's.
/// Where people are removed in another sign-in HighWest is never told, so there two weeks unseen
/// counts as gone. With its own sign-in the session says it. sw.js asks for a page's number after
/// each push, which counts as being seen, so whoever only reads notifications keeps them.
const ON: &str = "FROM phones p JOIN staff s ON s.email = p.email
    WHERE NOT p.gone AND (p.session IS NOT NULL OR s.last_seen_at > ?1 - 14 * 86400000)
      AND (p.session IS NULL OR EXISTS (SELECT 1 FROM sessions e WHERE e.hash = p.session AND e.expires_at > ?1))
      AND NOT EXISTS (SELECT 1 FROM people w WHERE w.email = p.email AND w.removed_at IS NULL AND w.role = 'viewer')";

/// The phones `pick` leaves (`?2` is `about`) that have any of these kinds on.
fn listening(
    c: &Connection,
    pick: &str,
    about: &dyn ToSql,
    kinds: &[&str],
    now: i64,
) -> rusqlite::Result<Vec<i64>> {
    c.prepare_cached(&format!(
        "SELECT p.id {ON} {pick} AND EXISTS (SELECT 1 FROM json_each(?3) k
           WHERE k.value NOT IN (SELECT q.value FROM json_each(p.quiet) q)) ORDER BY p.id"
    ))?
    .query_map(params![now, about, json!(kinds).to_string()], |r| r.get(0))?
    .collect()
}

/// Whose phones ring for a contact of this owner: the owner's; without one who listens, the people
/// live workflows alert; without any of those, everyone who turned notifications on.
fn who(
    c: &Connection,
    owner: &Option<String>,
    kinds: &[&str],
    now: i64,
) -> rusqlite::Result<Vec<i64>> {
    let picks = [
        "AND p.email = ?2",
        "AND ?2 IS ?2 AND s.id IN (
           SELECT who.value FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id,
             json_each(v.definition, '$.nodes') n, json_each(n.value, '$.people') who
           WHERE w.state = 'on' AND w.paused_at IS NULL AND v.definition LIKE '%\"alert_team\"%'
             AND n.value ->> 'type' = 'alert_team')",
        "AND ?2 IS ?2",
    ];
    for pick in picks {
        let phones = listening(c, pick, owner, kinds, now)?;
        if !phones.is_empty() {
            return Ok(phones);
        }
    }
    Ok(Vec::new())
}

/// An archived contact's tasks wait for it to come back, as on Today.
const LIVE_TASK: &str = "t.done_at IS NULL
    AND NOT EXISTS (SELECT 1 FROM contacts a WHERE a.id = t.contact_id AND a.archived_at IS NOT NULL)";

/// The business's zone and its date now.
fn today(c: &Connection, now: i64) -> rusqlite::Result<(String, jiff::civil::Date)> {
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let date = time::date_at_ms(now, &zone).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok((zone, date))
}

/// The number on the app's icon: customers to answer, messages to approve and messages that
/// failed, for contacts whose notifications this person gets, and their own tasks that are due.
fn waiting(c: &Connection, email: &str, now: i64) -> rusqlite::Result<i64> {
    const THEIRS: &str = "EXISTS (SELECT 1 FROM contacts k WHERE k.id = m.contact_id
        AND (k.owner_email IS NULL OR k.owner_email = ?2
          OR NOT EXISTS (SELECT 1 FROM phones p WHERE p.email = k.owner_email AND NOT p.gone)))";
    let (unanswered, unsent) = (outbox_ui::UNANSWERED, outbox_ui::UNSENT);
    c.prepare_cached(&format!(
        "SELECT (SELECT count(DISTINCT m.contact_id) FROM messages m WHERE m.contact_id IS NOT NULL AND {unanswered} AND {THEIRS})
           + (SELECT count(DISTINCT m.from_addr) FROM messages m
              WHERE m.contact_id IS NULL AND m.direction = 'in' AND m.state = 'received' AND m.handled_at IS NULL)
           + (SELECT count(*) FROM messages m WHERE m.state IN ('waiting', 'unconfirmed') AND {THEIRS})
           + (SELECT count(*) FROM messages m WHERE {unsent} AND {THEIRS})
           + (SELECT count(*) FROM tasks t WHERE t.due_date <= ?3 AND t.owner_email = ?2 AND {LIVE_TASK})"
    ))?
    .query_row(
        params![now - DAY, email, time::date_string(today(c, now)?.1)],
        |r| r.get(0),
    )
}

#[derive(Clone, Copy)]
enum About {
    Message(i64),
    Event(i64),
    Task(i64),
}

fn notice(c: &Connection, phone: i64, about: About, kind: &str, now: i64) -> rusqlite::Result<()> {
    let (message, event, task) = match about {
        About::Message(id) => (Some(id), None, None),
        About::Event(id) => (None, Some(id), None),
        About::Task(id) => (None, None, Some(id)),
    };
    c.prepare_cached(
        "INSERT OR IGNORE INTO phone_notices (phone_id, message_id, event_id, task_id, kind, approval, due_at, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?5 = 'approvals', max(?6, iif(?7, coalesce((SELECT max(created_at) FROM phone_notices
             WHERE phone_id = ?1 AND kind = ?5 AND due_at IS NULL) + ?8, 0), 0)), ?6
         WHERE (SELECT count(*) FROM phone_notices WHERE phone_id = ?1 AND kind = ?5 AND created_at > ?6 - 3600000) < ?9",
    )?
    .execute(params![
        phone,
        message,
        event,
        task,
        kind,
        now,
        TOGETHER.contains(&kind),
        GATHER,
        PER_HOUR
    ])?;
    Ok(())
}

/// Works out whose phones hear of each new thing.
fn sort(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM phone_notices WHERE created_at < ?1",
        [now - DAY],
    )?;
    let mut news: Vec<(About, String, Option<i64>, Option<String>)> = c
        .prepare_cached(
            "SELECT m.id, NULL, CASE WHEN m.direction = 'in' THEN 'messages' WHEN m.state = 'failed' THEN 'failures' ELSE 'approvals' END,
               m.contact_id, (SELECT owner_email FROM contacts WHERE id = m.contact_id)
             FROM phone_news n JOIN messages m ON m.id = n.message_id
             WHERE n.at > ?1 AND (m.created_at > ?1 OR m.state = 'failed') AND coalesce(m.flag, '') != 'stop' AND m.auto_reply IS NULL
               AND (m.contact_id IS NOT NULL OR m.channel = 'text')
             UNION ALL
             SELECT NULL, e.id, CASE e.type WHEN 'contact_added' THEN 'leads' WHEN 'call_missed' THEN 'calls' ELSE 'bookings' END,
               e.contact_id, (SELECT owner_email FROM contacts WHERE id = e.contact_id)
             FROM phone_news n JOIN events e ON e.id = n.event_id WHERE n.at > ?1
             ORDER BY 1, 2",
        )?
        .query_map([now - FRESH], |r| {
            let about = match r.get(0)? {
                Some(id) => About::Message(id),
                None => About::Event(r.get(1)?),
            };
            Ok((about, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // A new customer who calls or books rings once, for the call or the booking.
    news.sort_by_key(|(_, kind, ..)| kind == "leads");
    let mut told = HashSet::new();
    // A whole queue can fail at once: whose phones ring is looked up once for each owner and kind.
    let mut rings = HashMap::new();
    for (about, kind, contact, owner) in news {
        let kind = kind.as_str();
        // Somebody new who texts is in Contacts only once a person adds them: a lead already.
        let kinds: &[&str] = if contact.is_none() {
            &["messages", "leads"]
        } else {
            &[kind]
        };
        let phones = match rings.entry((owner, kinds.join(" "))) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let phones = who(c, &new.key().0, kinds, now)?;
                new.insert(phones)
            }
        };
        for &mut phone in phones {
            if kind == "leads" && told.contains(&(phone, contact)) {
                continue;
            }
            if !TOGETHER.contains(&kind) {
                told.insert((phone, contact));
            }
            notice(c, phone, about, kind, now)?;
        }
    }
    c.execute("DELETE FROM phone_news", [])?;
    let (zone, date) = today(c, now)?;
    let morning = time::time_on_ms(date, &zone, TASKS_AT, 0);
    let Some(morning) = morning.filter(|at| *at <= now && zone != time::UNCHOSEN_ZONE) else {
        return Ok(());
    };
    // One made later in the day for the same day rings then, unless they made it themselves.
    let tasks: Vec<(i64, String)> = c
        .prepare_cached(&format!(
            "SELECT t.id, t.owner_email FROM tasks t
             WHERE t.due_date = ?1 AND t.owner_email IS NOT NULL AND max(t.created_at, ?2) > ?3
               AND (t.created_at < ?2 OR t.created_by != 'person:' || t.owner_email) AND {LIVE_TASK} ORDER BY t.id"
        ))?
        .query_map(
            params![time::date_string(date), morning, now - TASKS_LATE],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    for (task, owner) in tasks {
        for phone in listening(c, "AND p.email = ?2", &owner, &["tasks"], now)? {
            notice(c, phone, About::Task(task), "tasks", now)?;
        }
    }
    Ok(())
}

/// When a phone is next to be told something.
pub fn next_due(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    let queued: Option<i64> = c.query_row(
        "SELECT min(at) FROM (SELECT min(at) AS at FROM phone_news UNION ALL SELECT min(due_at) FROM phone_notices)",
        [],
        |r| r.get(0),
    )?;
    let anyone: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM phones WHERE NOT gone)",
        [],
        |r| r.get(0),
    )?;
    let (zone, date) = today(c, now)?;
    if !anyone || zone == time::UNCHOSEN_ZONE {
        return Ok(queued);
    }
    let rung = time::time_on_ms(date, &zone, TASKS_AT, 0).is_some_and(|at| at <= now);
    // Written out, so that the index on the date serves it.
    let after = if rung { ">" } else { ">=" };
    let task: Option<String> = c
        .prepare_cached(&format!(
            "SELECT min(t.due_date) FROM tasks t WHERE t.due_date {after} ?1
               AND EXISTS (SELECT 1 FROM phones p WHERE p.email = t.owner_email AND NOT p.gone) AND {LIVE_TASK}"
        ))?
        .query_row([time::date_string(date)], |r| r.get(0))?;
    let task = task
        .and_then(|date| time::date_from_input(&date).ok())
        .and_then(|date| time::time_on_ms(date, &zone, TASKS_AT, 0));
    Ok(queued.into_iter().chain(task).min())
}

struct Due {
    phone_id: i64,
    phone: Phone,
    /// More than one when those of a kind go together; none for one past the queue.
    notices: Vec<i64>,
    said: Value,
}

/// What the notification says. The name only, unless the person chose the words too.
fn words(c: &Connection, notice: i64, kind: &str, shown: bool) -> rusqlite::Result<Value> {
    let tz = calendar::zone(c)?;
    c.query_row(
        "SELECT k.id, coalesce(k.first_name, ''), coalesce(k.last_name, ''), k.email, k.phone,
                m.id, m.from_addr, m.channel, m.subject, substr(m.body, 1, 2000), e.type, b.id, b.start_at, coalesce(y.name, 'Booking'), t.title
         FROM phone_notices q LEFT JOIN messages m ON m.id = q.message_id LEFT JOIN events e ON e.id = q.event_id
           LEFT JOIN tasks t ON t.id = q.task_id
           LEFT JOIN contacts k ON k.id = coalesce(m.contact_id, e.contact_id, t.contact_id)
           LEFT JOIN bookings b ON b.id = e.data ->> 'bookingId' LEFT JOIN booking_types y ON y.id = b.type_id
         WHERE q.id = ?1",
        [notice],
        |r| {
            let contact: Option<i64> = r.get(0)?;
            let (first, last): (String, String) = (r.get(1)?, r.get(2)?);
            let (email, phone): (Option<String>, Option<String>) = (r.get(3)?, r.get(4)?);
            let message: Option<i64> = r.get(5)?;
            let from: Option<String> = r.get(6)?;
            let (channel, event): (Option<String>, Option<String>) = (r.get(7)?, r.get(10)?);
            let booking: Option<i64> = r.get(11)?;
            let title = if contact.is_some() {
                title_of(&first, &last, email.as_deref(), phone.as_deref())
            } else {
                from.map_or("HighWest".into(), |from| shown_phone(&from).into_owned())
            };
            let what = match (kind, event.as_deref(), channel.as_deref()) {
                ("approvals", ..) => "Waiting for your approval",
                ("failures", ..) => "Message not sent",
                ("leads", ..) => "New lead",
                ("calls", ..) => "Missed call",
                ("tasks", ..) => "Task due today",
                (_, Some("booking_made"), _) => "New booking",
                (_, Some("booking_moved"), _) => "Moved their booking",
                (_, Some(_), _) => "Cancelled their booking",
                (_, _, Some("text")) => "New text",
                _ => "New email",
            };
            let more = if !shown {
                String::new()
            } else if message.is_some() {
                let (subject, body): (Option<String>, String) = (r.get(8)?, r.get(9)?);
                format!("{} {body}", subject.unwrap_or_default())
            } else if booking.is_some() {
                let (start, name): (i64, String) = (r.get(12)?, r.get(13)?);
                format!("{name}, {}", calendar::moment(start, &tz))
            } else {
                r.get::<_, Option<String>>(14)?.unwrap_or_default()
            };
            let more = clean(&more.split_whitespace().collect::<Vec<_>>().join(" "));
            let more: String = more.chars().take(WORDS).collect();
            let body = match (more.is_empty(), kind) {
                (true, _) => what.to_owned(),
                (_, "messages") => more,
                _ => format!("{what}: {more}"),
            };
            let url = match (kind, contact, message, booking) {
                ("approvals" | "failures", _, Some(id), _) => format!("/messages/{id}"),
                ("leads" | "calls", Some(id), ..) => format!("/contacts/{id}"),
                ("bookings", _, _, Some(id)) => format!("/calendar/bookings/{id}"),
                ("messages", Some(id), ..) => format!("/conversations/{id}#latest"),
                _ => "/today".to_owned(),
            };
            Ok(json!({ "title": title, "body": body, "tag": url, "url": url }))
        },
    )
}

fn settle(c: &Connection, notices: &[i64]) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE phone_notices SET due_at = NULL WHERE id IN (SELECT value FROM json_each(?1))",
        [json!(notices).to_string()],
    )?;
    Ok(())
}

/// What to send now. Each is put off to its next try first, so a stop in the middle can only
/// say it twice, and the second takes the first one's place on the phone.
fn due(c: &Connection, now: i64) -> rusqlite::Result<Vec<Due>> {
    let tx = c.unchecked_transaction()?;
    sort(&tx, now)?;
    let mut out = Vec::new();
    while out.len() < AT_ONCE {
        let next: Option<(i64, i64, String)> = tx
            .prepare_cached(
                "SELECT id, phone_id, kind FROM phone_notices WHERE due_at <= ?1 ORDER BY due_at, id LIMIT 1",
            )?
            .query_row([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((id, phone_id, kind)) = next else {
            break;
        };
        let kind = kind.as_str();
        let notices: Vec<i64> = tx
            .prepare_cached(
                "SELECT id FROM phone_notices WHERE id = ?1 OR ?3 AND kind = ?5 AND phone_id = ?2 AND due_at <= ?4",
            )?
            .query_map(
                params![id, phone_id, TOGETHER.contains(&kind), now, kind],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        // Somebody may have answered, approved or read it on another screen by now.
        let still: Vec<i64> = tx
            .prepare_cached(
                "SELECT q.id FROM phone_notices q JOIN phones p ON p.id = q.phone_id LEFT JOIN messages m ON m.id = q.message_id
                   LEFT JOIN events e ON e.id = q.event_id LEFT JOIN tasks t ON t.id = q.task_id
                 WHERE q.id IN (SELECT value FROM json_each(?1)) AND q.created_at > ?2 AND CASE q.kind
                   WHEN 'messages' THEN m.handled_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM conversation_reads r WHERE r.contact_id = m.contact_id
                       AND r.user_email = p.email AND r.last_read_message_id >= m.id)
                   WHEN 'approvals' THEN m.state = 'waiting'
                   WHEN 'failures' THEN m.state = 'failed' AND m.handled_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM messages l WHERE l.contact_id = m.contact_id AND l.id > m.id
                       AND l.channel = m.channel AND l.direction = 'out' AND l.state IN ('sent', 'delivered'))
                   WHEN 'tasks' THEN t.done_at IS NULL
                   WHEN 'bookings' THEN e.type = 'booking_cancelled' OR EXISTS (
                     SELECT 1 FROM bookings b WHERE b.id = e.data ->> 'bookingId' AND b.cancelled_at IS NULL)
                   ELSE 1 END ORDER BY q.id",
            )?
            .query_map(params![json!(notices).to_string(), now - FRESH], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let phone: Option<(Phone, bool, String)> = tx
            .query_row(
                &format!(
                    "SELECT p.endpoint, p.p256dh, p.auth, p.words, p.email {ON} AND p.id = ?2"
                ),
                params![now, phone_id],
                |r| Ok((phone_row(r)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        settle(&tx, &notices)?;
        let (Some(&first), Some((phone, shown, email))) = (still.first(), phone) else {
            continue;
        };
        let n = still.len();
        let together = match kind {
            _ if n == 1 => None,
            "approvals" => Some(format!("{n} messages wait for your approval")),
            "failures" => Some(format!("{n} messages weren't sent")),
            _ => Some(format!("{n} tasks are due today")),
        };
        let mut said = match together {
            None => words(&tx, first, kind, shown)?,
            Some(title) => json!({ "title": title, "body": "", "tag": kind, "url": "/today" }),
        };
        said["waiting"] = waiting(&tx, &email, now)?.into();
        let listed = json!(still).to_string();
        for (attempt, wait) in RETRIES.iter().enumerate() {
            tx.execute(
                "UPDATE phone_notices SET due_at = ?1 WHERE attempt = ?2 AND id IN (SELECT value FROM json_each(?3))",
                params![now + wait * MINUTE, attempt as i64, listed],
            )?;
        }
        tx.execute(
            "UPDATE phone_notices SET attempt = attempt + 1 WHERE id IN (SELECT value FROM json_each(?1))",
            [&listed],
        )?;
        out.push(Due {
            phone_id,
            phone,
            notices: still,
            said,
        });
    }
    tx.commit()?;
    Ok(out)
}

fn sent(c: &Connection, due: &Due, outcome: Outcome) -> rusqlite::Result<()> {
    let now = now_ms();
    if matches!(outcome, Outcome::Answered(200..300, _)) {
        c.execute(
            "UPDATE phones SET reached_at = ?1, failed_at = NULL WHERE id = ?2",
            [now, due.phone_id],
        )?;
        return settle(c, &due.notices);
    }
    c.execute(
        "UPDATE phones SET failed_at = ?1 WHERE id = ?2",
        [now, due.phone_id],
    )?;
    match outcome {
        // The browser dropped it, or it was turned on under another HW_SECRET: this address never
        // comes back. What it didn't show goes to whoever is next.
        Outcome::Answered(403 | 404 | 410, _) => {
            // Unless it came back under a new address while this was on its way.
            c.execute(
                "UPDATE phones SET gone = 1 WHERE id = ?1 AND endpoint = ?2",
                params![due.phone_id, due.phone.endpoint],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO phone_news (message_id, event_id, at) SELECT message_id, event_id, ?1
                 FROM phone_notices WHERE task_id IS NULL AND id IN (SELECT value FROM json_each(?2))",
                params![now, json!(due.notices).to_string()],
            )?;
            settle(c, &due.notices)
        }
        Outcome::Answered(408 | 429 | 500.., _)
        | Outcome::Unreachable
        | Outcome::TooSlow
        | Outcome::Certificate => Ok(()),
        Outcome::Answered(..) | Outcome::NotPublic | Outcome::NoSecret => settle(c, &due.notices),
    }
}

/// Posts these at once and keeps how each went. Returns how many their push services took.
async fn tell(
    s: &Arc<AppState>,
    key: &SigningKey,
    batch: Vec<Due>,
    ttl: Duration,
) -> Result<usize, db::DbError> {
    let posts: Vec<_> = batch
        .into_iter()
        .map(|due| {
            let (net, own) = (s.hooks.net.clone(), webhooks::own_hosts(s));
            let (key, origin) = (key.clone(), s.origin.clone());
            tokio::task::spawn_blocking(move || {
                let outcome = post(&net, &own, &key, &origin, &due.phone, &due.said, ttl);
                (due, outcome)
            })
        })
        .collect();
    let mut took = 0;
    for done in posts {
        if let Ok((due, outcome)) = done.await {
            took += usize::from(matches!(outcome, Outcome::Answered(200..300, _)));
            s.db.call(move |c| sent(c, &due, outcome)).await?;
        }
    }
    Ok(took)
}

/// Rings one person now, past the queue and their switches: one post to each phone they have
/// notifications on for, never tried again. For what is over in seconds, such as a call. A later
/// one with the same `tag` takes its place. Returns how many push services took it.
pub async fn ring(
    s: &Arc<AppState>,
    email: &str,
    title: &str,
    body: &str,
    url: &str,
    tag: &str,
    ttl: Duration,
) -> Result<usize, db::DbError> {
    let said = json!({ "title": title, "body": body, "tag": tag, "url": url });
    ring_on(s, email, None, said, ttl).await
}

/// `only` is the one phone to ring, by its address.
async fn ring_on(
    s: &Arc<AppState>,
    email: &str,
    only: Option<String>,
    mut said: Value,
    ttl: Duration,
) -> Result<usize, db::DbError> {
    let Some(key) = s.seal.as_ref().map(signer) else {
        return Ok(0);
    };
    let email = email.to_owned();
    let batch = s
        .db
        .call(move |c| {
            let now = now_ms();
            said["waiting"] = waiting(c, &email, now)?.into();
            c.prepare_cached(&format!(
                "SELECT p.endpoint, p.p256dh, p.auth, p.id {ON} AND p.email = ?2 AND (?3 IS NULL OR p.endpoint = ?3)"
            ))?
            .query_map(params![now, email, only], |r| {
                Ok(Due {
                    phone_id: r.get(3)?,
                    phone: phone_row(r)?,
                    notices: Vec::new(),
                    said: said.clone(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    tell(s, &key, batch, ttl).await
}

/// Tells every phone that is due. Returns how many it posted to.
pub async fn pass(s: &Arc<AppState>, now: i64) -> Result<usize, db::DbError> {
    let Some(key) = s.seal.as_ref().map(signer) else {
        s.db.call(|c| c.execute_batch("DELETE FROM phone_news; DELETE FROM phone_notices;"))
            .await?;
        return Ok(0);
    };
    let mut told = 0;
    loop {
        let batch = s.db.call(move |c| due(c, now)).await?;
        if batch.is_empty() {
            return Ok(told);
        }
        told += batch.len();
        tell(s, &key, batch, KEPT).await?;
    }
}

pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let next = match pass(&s, now_ms()).await {
                Ok(_) => s.db.call(|c| next_due(c, now_ms())).await,
                Err(e) => Err(e),
            };
            let wait = match next {
                Ok(at) => at.map_or(5 * MINUTE, |at| (at - now_ms()).clamp(1_000, 5 * MINUTE)),
                Err(db::DbError::Gone) => return,
                Err(_) => MINUTE,
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = s.hooks.phones.notified() => {}
            }
        }
    });
}

// ---- Turning it on --------------------------------------------------------------------------

struct Mine {
    id: i64,
    name: String,
    endpoint: String,
    words: bool,
    at: i64,
    quiet: String,
    reached: Option<i64>,
    failed: Option<i64>,
    gone: bool,
}

fn mine(c: &Connection, email: &str) -> rusqlite::Result<Vec<Mine>> {
    c.prepare_cached(
        "SELECT id, name, endpoint, words, created_at, quiet, reached_at, failed_at, gone FROM phones WHERE email = ?1 ORDER BY id",
    )?
    .query_map([email], |r| {
        Ok(Mine {
            id: r.get(0)?,
            name: r.get(1)?,
            endpoint: r.get(2)?,
            words: r.get(3)?,
            at: r.get(4)?,
            quiet: r.get(5)?,
            reached: r.get(6)?,
            failed: r.get(7)?,
            gone: r.get(8)?,
        })
    })?
    .collect()
}

fn device(h: &HeaderMap) -> &'static str {
    let agent = h
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    [
        ("iPhone", "iPhone"),
        ("iPad", "iPad"),
        ("Android", "Android phone"),
        ("Macintosh", "Mac"),
        ("Windows", "Windows computer"),
    ]
    .into_iter()
    .find(|(sign, _)| agent.contains(sign))
    .map_or("Browser", |(_, name)| name)
}

const SHARE: &str = "M12 15V3M8 7l4-4 4 4M8 10H5v11h14V10h-3";
const ADD: &str =
    "M5 4h14a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1ZM12 8v8M8 12h8";

/// The way onto an iPhone's Home Screen, each step with the sign Safari shows for it.
fn iphone_steps() -> Markup {
    html! {
        li { "Tap Share " (icon(SHARE)) ". If you don\u{2019}t see it, tap the three dots first." }
        li { "Tap Add to Home Screen " (icon(ADD)) ", then Add." }
        li { "Open HighWest from your Home Screen. Sign in if it asks." }
    }
}

/// An iPhone asks for this picture without signing in, so the page carries it.
fn touch_icon() -> Markup {
    html! { link rel="apple-touch-icon" href=(data(ICONS[0].1)); }
}

/// On Today, and hidden until phone.js or app.js finds one of them true: HighWest isn't on this
/// phone's Home Screen yet, or it is and notifications are off.
pub(crate) fn invitations(s: &AppState, me: &Person) -> Markup {
    let key = s.seal.as_ref().filter(|_| me.role.can_write()).map(signer);
    html! {
        (touch_icon())
        script src=(assets::url("phone.js")) defer {}
        section.notice data-install hidden aria-label="Home Screen" {
            div.notice-body.stack-sm {
                span.notice-title { "Put HighWest on your Home Screen" }
                span { "It opens like an app" @if key.is_some() { " and can tell you when a customer writes" } "." }
                ol.numbered { (iphone_steps()) }
                div.form-actions {
                    button.btn.btn-primary type="button" data-add hidden { "Add to Home Screen" }
                    button.btn type="button" data-later="hw-install" { "Not now" }
                }
            }
        }
        @if let Some(key) = key {
            form.notice method="post" action="/phone" data-native data-phone=(public_key(&key)) data-on="{}" data-invite hidden {
                div.notice-body.stack-sm {
                    span.notice-title { "Turn on notifications" }
                    span role="status" { "HighWest can tell this phone when a customer writes, calls or books." }
                    (subscription())
                    div.form-actions {
                        button.btn.btn-primary type="submit" { "Turn on notifications" }
                        button.btn type="button" data-later="hw-invite" { "Not now" }
                    }
                }
            }
        }
    }
}

/// What phone.js fills in from the browser. `old` is the address this phone had before.
fn subscription() -> Markup {
    html! {
        @for name in ["endpoint", "p256dh", "auth", "old"] { input type="hidden" name=(name); }
    }
}

/// `note`: whether it is good news, and what it says.
async fn show(s: &AppState, me: &Person, h: &HeaderMap, note: Option<(bool, &str)>) -> Response {
    let email = me.email.clone();
    let read =
        s.db.call(move |c| {
            let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
            Ok((mine(c, &email)?, zone))
        })
        .await;
    let Ok((phones, zone)) = read else {
        return oops();
    };
    let on: BTreeMap<&str, Value> = phones
        .iter()
        .filter(|p| !p.gone)
        .map(|p| {
            let quiet: Value = serde_json::from_str(&p.quiet).unwrap_or_default();
            let chosen = json!({ "words": p.words, "quiet": quiet });
            (p.endpoint.as_str(), chosen)
        })
        .collect();
    let when = |at: i64| time::moment_label(at, &zone);
    let body = html! {
        (touch_icon())
        script src=(assets::url("phone.js")) defer {}
        main.page.page-form {
            div.page-head { h1.t-page { "Phone notifications" } }
            p.t-meta { "HighWest can tell this phone when something needs you. You hear about your own contacts, and about contacts nobody owns or whose owner has this off." }
            @if let Some((good, note)) = note {
                div.notice.(if good { "notice-accent" } else { "notice-danger" }) role=(if good { "status" } else { "alert" }) {
                    div.notice-body { span.notice-title { (note) } }
                }
            }
            @if let Some(seal) = &s.seal {
                section.card.section {
                    h2.t-section { "This phone" }
                    form.stack-sm method="post" action="/phone" data-native data-phone=(public_key(&signer(seal))) data-on=(json!(on)) {
                        p role="status" { "Notifications can't be turned on here. Follow the steps below." }
                        (subscription())
                        input type="hidden" name="kinds" value="yes";
                        fieldset.field {
                            legend.label { "Tell me when" }
                            @for (kind, words) in KINDS {
                                label.choice {
                                    input.check type="checkbox" name=(kind) value="yes" checked;
                                    span { (words) }
                                }
                            }
                        }
                        label.choice {
                            input.check type="checkbox" name="words" value="yes";
                            span { "Show the words too, not only the name. Anyone who sees the phone can read them, even when it is locked." }
                        }
                        div { button.btn.btn-primary type="submit" hidden { "Turn on notifications" } }
                    }
                    form method="post" action="/phone/test" data-test hidden {
                        input type="hidden" name="endpoint";
                        button.btn type="submit" { "Send me a test" }
                    }
                }
            } @else {
                p.notice { "Notifications need HW_SECRET set on the server. Ask whoever runs HighWest for you." }
            }
            section.card.section {
                h2.t-section { "On an iPhone or iPad" }
                ol.numbered {
                    li { "Open this page in Safari." }
                    (iphone_steps())
                    li { "Tap your letter at the top, then Phone notifications." }
                    li { "Tap Turn on notifications, then Allow." }
                }
                h2.t-section { "On an Android phone" }
                ol.numbered {
                    li { "Open this page in Chrome." }
                    li { "Tap Turn on notifications, then Allow." }
                    li { "To keep HighWest on your home screen, tap the three dots, then Add to home screen." }
                }
            }
            @if !phones.is_empty() {
                section.card.section {
                    h2.t-section { "Where you have it on" }
                    div.rows {
                        @for p in &phones {
                            div.row.inbox-row {
                                div.row-main {
                                    span.row-title { span { (p.name) } }
                                    span.row-sub.row-to { "On since " (when(p.at)) }
                                    @if let Some(at) = p.reached { span.row-sub.row-to { "Last reached " (when(at)) } }
                                    @if p.gone {
                                        span.field-error { "Stopped working. Open HighWest on that phone to put it right." }
                                    } @else if let Some(at) = p.failed {
                                        span.field-error { "The last one didn\u{2019}t get through, " (when(at)) }
                                    }
                                }
                                form.row-end method="post" action={ "/phone/" (p.id) "/remove" } data-endpoint=(p.endpoint) {
                                    button.btn.btn-sm type="submit" aria-label={ "Turn off for " (p.name) } { "Turn off" }
                                }
                            }
                        }
                    }
                    @if me.own_session {
                        p.t-meta { "It also turns off when you sign out, or when you haven't opened HighWest or had a notification for 30 days." }
                    } @else {
                        p.t-meta { "It also turns off when you haven't opened HighWest or had a notification for 14 days." }
                    }
                }
            }
        }
    };
    let status = if matches!(note, Some((false, _))) {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let page = shell(
        me,
        theme_of(h),
        "/phone",
        "Phone notifications",
        &[("Phone notifications", "/phone")],
        body,
    );
    (status, page).into_response()
}

pub async fn page(
    State(s): S,
    Extension(me): Extension<Person>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Response {
    const TOOK: &str = "Sent. This phone\u{2019}s notification service took it, so it should ring in a few seconds. If it doesn\u{2019}t, look in the phone\u{2019}s settings whether HighWest may notify you, and whether Focus or Do Not Disturb is on.";
    const NOT: &str = "This phone\u{2019}s notification service didn\u{2019}t take it. Try again in a minute. If it keeps failing, turn it off below, then on again.";
    if let Some(no) = need_member(&me) {
        return no;
    }
    let note = match q.get("test").map(String::as_str) {
        Some("sent") => Some((true, TOOK)),
        Some("failed") => Some((false, NOT)),
        _ => None,
    };
    show(&s, &me, &h, note).await
}

/// Rings the phone it is pressed on, and says whether that phone's push service took it.
pub async fn test(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let said = json!({
        "title": "This is a test", "body": "Notifications reach this phone.", "tag": "/phone", "url": "/phone",
    });
    let only = f.get("endpoint").cloned().unwrap_or_default();
    match ring_on(&s, &me.email, Some(only), said, KEPT).await {
        Ok(0) => Redirect::to("/phone?test=failed").into_response(),
        Ok(_) => Redirect::to("/phone?test=sent").into_response(),
        Err(_) => oops(),
    }
}

/// What app.js asks each time HighWest is opened from the Home Screen, and sw.js after each push:
/// the number for the icon, and which of this person's phones still work.
pub async fn state(State(s): S, Extension(me): Extension<Person>) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let read =
        s.db.call(move |c| Ok((waiting(c, &me.email, now_ms())?, mine(c, &me.email)?)))
            .await;
    let Ok((waiting, phones)) = read else {
        return oops();
    };
    let on: BTreeMap<&str, bool> = phones
        .iter()
        .map(|p| (p.endpoint.as_str(), !p.gone))
        .collect();
    let key = s.seal.as_ref().map(|seal| public_key(&signer(seal)));
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "waiting": waiting, "key": key, "on": on })),
    )
        .into_response()
}

/// The address and keys a browser gave; None when they are no such thing.
fn phone_of(f: &HashMap<String, String>) -> Option<Phone> {
    let of = |name: &str| f.get(name).map(String::as_str).unwrap_or_default();
    let p256dh = B64.decode(of("p256dh")).ok()?;
    let auth = B64.decode(of("auth")).ok()?;
    let fine =
        p256dh.len() == 65 && auth.len() == 16 && PublicKey::from_sec1_bytes(&p256dh).is_ok();
    fine.then(|| Phone {
        endpoint: of("endpoint").to_owned(),
        p256dh,
        auth,
    })
}

/// A phone's browser changed its address, or lost it: the phone keeps its place and its choices.
/// One that was turned off or signed out has no place, so nothing is turned on here.
pub async fn renew(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let Some(phone) = phone_of(&f) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if webhooks::check_address(&s, &phone.endpoint).await.is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let old = f.get("old").cloned().unwrap_or_default();
    let session = session_of(&s, &me, &h);
    let kept =
        s.db.call(move |c| {
            // Whoever had the new address before no longer uses this phone.
            c.execute(
                "UPDATE OR REPLACE phones SET endpoint = ?1, p256dh = ?2, auth = ?3, session = ?4, gone = 0, failed_at = NULL
                 WHERE endpoint = ?5 AND email = ?6",
                params![phone.endpoint, phone.p256dh, phone.auth, session, old, me.email],
            )
        })
        .await;
    match kept {
        Ok(0) => StatusCode::NOT_FOUND.into_response(),
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => oops(),
    }
}

fn session_of(s: &AppState, me: &Person, h: &HeaderMap) -> Option<Vec<u8>> {
    me.own_session
        .then(|| sign_in::session_hash(&s.origin, h))
        .flatten()
        .map(|hash| hash.to_vec())
}

pub async fn turn_on(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    const UNREADABLE: &str = "This browser didn't give HighWest what it needs. Try again.";
    const REFUSED: &str = "This phone's notification service didn't answer. Try again.";
    if let Some(no) = need_member(&me) {
        return no;
    }
    let Some(key) = s.seal.as_ref().map(signer) else {
        return show(&s, &me, &h, None).await;
    };
    let Some(phone) = phone_of(&f) else {
        return show(&s, &me, &h, Some((false, UNREADABLE))).await;
    };
    // Nobody typed the address, so what is wrong with it is not theirs to put right.
    if webhooks::check_address(&s, &phone.endpoint).await.is_err() {
        return show(&s, &me, &h, Some((false, REFUSED))).await;
    }
    let old = f.get("old").cloned().unwrap_or_default();
    let (email, address, before) = (me.email.clone(), phone.endpoint.clone(), old.clone());
    let known = s
        .db
        .call(move |c| {
            c.query_row(
                "SELECT count(*) FILTER (WHERE endpoint NOT IN (?2, ?3)), count(*) FILTER (WHERE endpoint = ?2)
                 FROM phones WHERE email = ?1 AND NOT gone",
                params![email, address, before],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? > 0)),
            )
        })
        .await;
    let known = match known {
        Ok((others, _)) if others >= PER_PERSON => {
            let full = "You have it on in 5 places already. Turn one off first.";
            return show(&s, &me, &h, Some((false, full))).await;
        }
        Ok((_, known)) => known,
        Err(_) => return oops(),
    };
    // Kept only once the phone's own service has taken one.
    if !known {
        let (net, own, origin) = (
            s.hooks.net.clone(),
            webhooks::own_hosts(&s),
            s.origin.clone(),
        );
        let to = phone.clone();
        let hello = json!({
            "title": "Notifications are on",
            "body": "HighWest will tell you here.", "tag": "/phone", "url": "/today",
        });
        let said =
            tokio::task::spawn_blocking(move || post(&net, &own, &key, &origin, &to, &hello, KEPT))
                .await;
        if !matches!(said, Ok(Outcome::Answered(200..300, _))) {
            return show(&s, &me, &h, Some((false, REFUSED))).await;
        }
    }
    let (name, email) = (device(&h), me.email.clone());
    let session = session_of(&s, &me, &h);
    // Unticked boxes aren't sent: `kinds` says the boxes were there to untick.
    let quiet: Vec<&str> = KINDS
        .iter()
        .map(|(kind, _)| *kind)
        .filter(|kind| f.contains_key("kinds") && !f.contains_key(*kind))
        .collect();
    let (quiet, words) = (json!(quiet).to_string(), f.contains_key("words"));
    let saved = s
        .db
        .call(move |c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM phones WHERE email = ?1 AND endpoint = ?2 AND endpoint != ?3",
                params![email, old, phone.endpoint],
            )?;
            // Whoever uses this phone now hears on it, and nobody who used it before.
            tx.execute(
                "INSERT INTO phones (email, session, name, endpoint, p256dh, auth, words, quiet, created_at, reached_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT (endpoint) DO UPDATE SET email = excluded.email, session = excluded.session,
                   name = excluded.name, p256dh = excluded.p256dh, auth = excluded.auth, words = excluded.words,
                   quiet = excluded.quiet, gone = 0",
                params![
                    email,
                    session,
                    name,
                    phone.endpoint,
                    phone.p256dh,
                    phone.auth,
                    words,
                    quiet,
                    now_ms()
                ],
            )?;
            tx.commit()
        })
        .await;
    match saved {
        Ok(_) => Redirect::to("/phone").into_response(),
        Err(_) => oops(),
    }
}

pub async fn turn_off(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let gone =
        s.db.call(move |c| {
            c.execute(
                "DELETE FROM phones WHERE id = ?1 AND email = ?2",
                params![id, me.email],
            )
        })
        .await;
    match gone {
        Ok(_) => Redirect::to("/phone").into_response(),
        Err(_) => oops(),
    }
}

// ---- The app on the home screen -------------------------------------------------------------

/// Drawn from logo-tile.svg, edge to edge so a phone can round it.
const ICONS: [(&str, &[u8]); 2] = [
    ("192x192", include_bytes!("../assets/icon-192.png")),
    ("512x512", include_bytes!("../assets/icon-512.png")),
];

fn data(png: &[u8]) -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

/// Phones ask for the icons without signing in, so the manifest, which they ask for signed in,
/// carries them.
pub async fn manifest() -> Response {
    let icons: Vec<Value> = ICONS
        .iter()
        .map(|(sizes, png)| {
            json!({ "src": data(png), "sizes": sizes, "type": "image/png", "purpose": "any maskable" })
        })
        .collect();
    let said = json!({
        "id": "/", "name": "HighWest", "short_name": "HighWest", "start_url": "/today",
        "scope": "/", "display": "standalone", "background_color": "#ffffff", "theme_color": "#ffffff",
        "icons": icons,
    });
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        said.to_string(),
    )
        .into_response()
}

pub async fn worker() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../assets/sw.js"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in RFC 8291, Appendix A.
    #[test]
    fn a_message_is_sealed_as_the_standard_shows() {
        let of = |s: &str| B64.decode(s).unwrap();
        let once = SecretKey::from_slice(&of("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"));
        let sealed = encrypt(
            &of(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            ),
            &of("BTBZMqHH6r4Tts7J_aSIgg"),
            &once.unwrap(),
            &of("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
            b"When I grow up, I want to be a watermelon",
        );
        assert_eq!(
            sealed.unwrap(),
            [
                of("DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"),
                of("8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ"),
            ]
            .concat()
        );
    }

    #[test]
    fn a_signature_names_the_push_service_and_checks_out() {
        use p256::ecdsa::signature::Verifier;
        let key = signer(&SealKey::from_secret("a secret long enough").unwrap());
        let said = vapid(&key, "push.example", "https://hw.example", 0);
        let (jwt, public) = said["vapid t=".len()..].split_once(", k=").unwrap();
        let (signed, signature) = jwt.rsplit_once('.').unwrap();
        let signature = Signature::from_slice(&B64.decode(signature).unwrap()).unwrap();
        assert!(
            key.verifying_key()
                .verify(signed.as_bytes(), &signature)
                .is_ok()
        );
        assert_eq!(public, public_key(&key));
        let claims = B64.decode(signed.split_once('.').unwrap().1).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&claims).unwrap(),
            json!({ "aud": "https://push.example", "exp": 43_200, "sub": "https://hw.example" })
        );
    }
}
