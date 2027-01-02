//! Notifications on people's phones (Web Push). Each person turns them on for their own phone;
//! its browser gives an address and keys, and what HighWest posts there only that browser can
//! read. The address comes from outside, so it is held to a webhook's rules.

use crate::auth::Person;
use crate::email::SealKey;
use crate::web::{clean, need_member, oops, shell, shown_phone, theme_of, title_of};
use crate::webhooks::{self, Net, Outcome};
use crate::{AppState, assets, db, now_ms, sign_in, time};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64};
use hkdf::Hkdf;
use maud::html;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::point::AffineCoordinates;
use p256::{PublicKey, SecretKey};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

type S = State<Arc<AppState>>;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Older news is on Today and in Conversations; a phone need not ring for it.
const FRESH: i64 = HOUR;
const PER_PERSON: i64 = 5;
/// Of each kind, so many to approve never keep a customer's message from ringing.
const PER_HOUR: i64 = 60;
/// Messages to approve often come many at once, so they ring once and then together.
const APPROVALS: i64 = 15 * MINUTE;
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

/// One post, blocking: the address is checked again and nothing else is connected to.
fn post(
    net: &Net,
    own: &[String],
    key: &SigningKey,
    origin: &str,
    phone: &Phone,
    said: &Value,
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
        .set("TTL", &(FRESH / 1000).to_string())
        .set("Urgency", "high")
        .send_bytes(&body);
    match sent {
        Ok(res) | Err(ureq::Error::Status(_, res)) => Outcome::Answered(res.status(), None),
        Err(ureq::Error::Transport(t)) => webhooks::failure(&t),
    }
}

/// Phones that may hear: signed in still, no viewer's, and used lately. Where people are removed
/// in another sign-in HighWest is never told, so two weeks unseen counts as gone.
const ON: &str = "FROM phones p JOIN staff s ON s.email = p.email
    WHERE s.last_seen_at > ?1 - 14 * 86400000
      AND (p.session IS NULL OR EXISTS (SELECT 1 FROM sessions e WHERE e.hash = p.session AND e.expires_at > ?1))
      AND NOT EXISTS (SELECT 1 FROM people w WHERE w.email = p.email AND w.removed_at IS NULL AND w.role = 'viewer')";

/// Whose phones ring for this contact: the owner's; without one who listens, the people live
/// workflows alert; without any of those, everyone who turned notifications on.
fn who(c: &Connection, contact: Option<i64>, now: i64) -> rusqlite::Result<Vec<i64>> {
    let picks = [
        "AND p.email = (SELECT owner_email FROM contacts WHERE id = ?2)",
        "AND ?2 IS ?2 AND s.id IN (
           SELECT who.value FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id,
             json_each(v.definition, '$.nodes') n, json_each(n.value, '$.people') who
           WHERE w.state = 'on' AND w.paused_at IS NULL AND v.definition LIKE '%\"alert_team\"%'
             AND n.value ->> 'type' = 'alert_team')",
        "AND ?2 IS ?2",
    ];
    for pick in picks {
        let phones = c
            .prepare_cached(&format!("SELECT p.id {ON} {pick} ORDER BY p.id"))?
            .query_map(params![now, contact], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        if !phones.is_empty() {
            return Ok(phones);
        }
    }
    Ok(Vec::new())
}

/// Works out whose phones hear of each new message.
fn sort(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM phone_notices WHERE created_at < ?1",
        [now - DAY],
    )?;
    let news: Vec<(i64, bool, Option<i64>)> = c
        .prepare_cached(
            "SELECT m.id, m.direction = 'out', m.contact_id FROM phone_news n JOIN messages m ON m.id = n.message_id
             WHERE m.created_at > ?1 AND n.at > ?1 AND coalesce(m.flag, '') != 'stop' AND m.auto_reply IS NULL
               AND (m.contact_id IS NOT NULL OR m.channel = 'text') ORDER BY m.id",
        )?
        .query_map([now - FRESH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (message, approval, contact) in news {
        for phone in who(c, contact, now)? {
            c.prepare_cached(
                "INSERT OR IGNORE INTO phone_notices (phone_id, message_id, approval, due_at, created_at)
                 SELECT ?1, ?2, ?3, max(?4, iif(?3, coalesce((SELECT max(created_at) FROM phone_notices
                     WHERE phone_id = ?1 AND approval AND due_at IS NULL) + ?5, 0), 0)), ?4
                 WHERE (SELECT count(*) FROM phone_notices WHERE phone_id = ?1 AND approval = ?3 AND created_at > ?4 - 3600000) < ?6",
            )?
            .execute(params![phone, message, approval, now, APPROVALS, PER_HOUR])?;
        }
    }
    c.execute("DELETE FROM phone_news", [])?;
    Ok(())
}

/// When a phone is next to be told something.
pub fn next_due(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(at) FROM (SELECT min(at) AS at FROM phone_news UNION ALL SELECT min(due_at) FROM phone_notices)",
        [],
        |r| r.get(0),
    )
}

struct Due {
    phone_id: i64,
    phone: Phone,
    /// More than one when messages to approve go together.
    notices: Vec<i64>,
    said: Value,
}

/// What the notification says. The name only, unless the person chose the words too.
fn words(c: &Connection, message: i64, approval: bool, shown: bool) -> rusqlite::Result<Value> {
    c.query_row(
        "SELECT m.contact_id, coalesce(t.first_name, ''), coalesce(t.last_name, ''), t.email, t.phone,
                m.from_addr, m.channel, m.subject, substr(m.body, 1, 2000)
         FROM messages m LEFT JOIN contacts t ON t.id = m.contact_id WHERE m.id = ?1",
        [message],
        |r| {
            let contact: Option<i64> = r.get(0)?;
            let (first, last): (String, String) = (r.get(1)?, r.get(2)?);
            let (email, phone): (Option<String>, Option<String>) = (r.get(3)?, r.get(4)?);
            let from: Option<String> = r.get(5)?;
            let (channel, subject, body): (String, Option<String>, String) =
                (r.get(6)?, r.get(7)?, r.get(8)?);
            let title = if contact.is_some() {
                title_of(&first, &last, email.as_deref(), phone.as_deref())
            } else {
                shown_phone(&from.unwrap_or_default()).into_owned()
            };
            let what = match (approval, channel.as_str()) {
                (true, _) => "Waiting for your approval",
                (false, "text") => "New text",
                (false, _) => "New email",
            };
            let body = if shown {
                let said = format!("{} {body}", subject.unwrap_or_default());
                let said = clean(&said.split_whitespace().collect::<Vec<_>>().join(" "));
                let said: String = said.chars().take(WORDS).collect();
                if approval { format!("{what}: {said}") } else { said }
            } else {
                what.to_owned()
            };
            let url = match contact {
                _ if approval => format!("/messages/{message}"),
                Some(id) => format!("/conversations/{id}#latest"),
                None => "/today".to_owned(),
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
        let next: Option<(i64, i64, bool)> = tx
            .prepare_cached(
                "SELECT id, phone_id, approval FROM phone_notices WHERE due_at <= ?1 ORDER BY due_at, id LIMIT 1",
            )?
            .query_row([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((id, phone_id, approval)) = next else {
            break;
        };
        let notices: Vec<i64> = tx
            .prepare_cached(
                "SELECT id FROM phone_notices WHERE id = ?1 OR ?3 AND approval AND phone_id = ?2 AND due_at <= ?4",
            )?
            .query_map(params![id, phone_id, approval, now], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let listed = json!(notices).to_string();
        // Somebody may have answered, approved or read it on another screen by now.
        let still: Vec<(i64, i64)> = tx
            .prepare_cached(
                "SELECT q.id, m.id FROM phone_notices q JOIN messages m ON m.id = q.message_id JOIN phones p ON p.id = q.phone_id
                 WHERE q.id IN (SELECT value FROM json_each(?1)) AND q.created_at > ?2
                   AND iif(q.approval, m.state = 'waiting', m.handled_at IS NULL AND NOT EXISTS (
                     SELECT 1 FROM conversation_reads r WHERE r.contact_id = m.contact_id
                       AND r.user_email = p.email AND r.last_read_message_id >= m.id)) ORDER BY m.id",
            )?
            .query_map(params![listed, now - FRESH], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let phone: Option<(Phone, bool)> = tx
            .query_row(
                &format!("SELECT p.endpoint, p.p256dh, p.auth, p.words {ON} AND p.id = ?2"),
                params![now, phone_id],
                |r| {
                    let phone = Phone {
                        endpoint: r.get(0)?,
                        p256dh: r.get(1)?,
                        auth: r.get(2)?,
                    };
                    Ok((phone, r.get(3)?))
                },
            )
            .optional()?;
        settle(&tx, &notices)?;
        let (Some(&(_, message)), Some((phone, shown))) = (still.first(), phone) else {
            continue;
        };
        let said = if still.len() == 1 {
            words(&tx, message, approval, shown)?
        } else {
            json!({
                "title": format!("{} messages wait for your approval", still.len()),
                "body": "", "tag": "/today", "url": "/today",
            })
        };
        let notices: Vec<i64> = still.into_iter().map(|(id, _)| id).collect();
        for (attempt, wait) in RETRIES.iter().enumerate() {
            tx.execute(
                "UPDATE phone_notices SET due_at = ?1 WHERE attempt = ?2 AND id IN (SELECT value FROM json_each(?3))",
                params![now + wait * MINUTE, attempt as i64, json!(notices).to_string()],
            )?;
        }
        tx.execute(
            "UPDATE phone_notices SET attempt = attempt + 1 WHERE id IN (SELECT value FROM json_each(?1))",
            [json!(notices).to_string()],
        )?;
        out.push(Due {
            phone_id,
            phone,
            notices,
            said,
        });
    }
    tx.commit()?;
    Ok(out)
}

fn sent(c: &Connection, due: &Due, outcome: Outcome) -> rusqlite::Result<()> {
    match outcome {
        // The browser dropped it, or it was turned on under another HW_SECRET: it never comes back.
        Outcome::Answered(403 | 404 | 410, _) => {
            c.execute("DELETE FROM phones WHERE id = ?1", [due.phone_id])?;
            Ok(())
        }
        Outcome::Answered(408 | 429 | 500.., _)
        | Outcome::Unreachable
        | Outcome::TooSlow
        | Outcome::Certificate => Ok(()),
        Outcome::Answered(..) | Outcome::NotPublic | Outcome::NoSecret => settle(c, &due.notices),
    }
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
        let posts: Vec<_> = batch
            .into_iter()
            .map(|due| {
                let (net, own) = (s.hooks.net.clone(), webhooks::own_hosts(s));
                let (key, origin) = (key.clone(), s.origin.clone());
                tokio::task::spawn_blocking(move || {
                    let outcome = post(&net, &own, &key, &origin, &due.phone, &due.said);
                    (due, outcome)
                })
            })
            .collect();
        for done in posts {
            if let Ok((due, outcome)) = done.await {
                s.db.call(move |c| sent(c, &due, outcome)).await?;
            }
        }
    }
}

/// Test copy only: tells one person's phones something now.
pub async fn now(s: &Arc<AppState>, email: String, said: Value) -> Vec<String> {
    let Some(key) = s.seal.as_ref().map(signer) else {
        return Vec::new();
    };
    let phones =
        s.db.call(move |c| {
            c.prepare("SELECT endpoint, p256dh, auth FROM phones WHERE email = ?1")?
                .query_map([email], |r| {
                    Ok(Phone {
                        endpoint: r.get(0)?,
                        p256dh: r.get(1)?,
                        auth: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap_or_default();
    let (net, own, origin) = (
        s.hooks.net.clone(),
        webhooks::own_hosts(s),
        s.origin.clone(),
    );
    tokio::task::spawn_blocking(move || {
        phones
            .iter()
            .map(|p| match post(&net, &own, &key, &origin, p, &said) {
                Outcome::Answered(status, _) => format!("answered {status}"),
                _ => "not reached".to_owned(),
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let next = match pass(&s, now_ms()).await {
                Ok(_) => s.db.call(|c| next_due(c)).await,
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
}

fn mine(c: &Connection, email: &str) -> rusqlite::Result<Vec<Mine>> {
    c.prepare_cached(
        "SELECT id, name, endpoint, words, created_at FROM phones WHERE email = ?1 ORDER BY id",
    )?
    .query_map([email], |r| {
        Ok(Mine {
            id: r.get(0)?,
            name: r.get(1)?,
            endpoint: r.get(2)?,
            words: r.get(3)?,
            at: r.get(4)?,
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

async fn show(s: &AppState, me: &Person, h: &HeaderMap, problem: Option<&str>) -> Response {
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
    let on: BTreeMap<&str, bool> = phones
        .iter()
        .map(|p| (p.endpoint.as_str(), p.words))
        .collect();
    let body = html! {
        // An iPhone asks for this picture without signing in, so the page carries it.
        link rel="apple-touch-icon" href=(data(ICONS[0].1));
        script src=(assets::url("phone.js")) defer {}
        main.page.page-form {
            div.page-head { h1.t-page { "Phone notifications" } }
            p.t-meta { "HighWest can tell this phone when a customer writes, or when a message waits for your approval. You hear about your own contacts, and about contacts nobody owns or whose owner has this off." }
            @if let Some(problem) = problem {
                div.notice.notice-danger role="alert" { div.notice-body { span.notice-title { (problem) } } }
            }
            @if let Some(seal) = &s.seal {
                form.card.section method="post" action="/phone" data-native data-phone=(public_key(&signer(seal))) data-on=(json!(on)) {
                    h2.t-section { "This phone" }
                    p role="status" { "Notifications can't be turned on here. Follow the steps below." }
                    input type="hidden" name="endpoint";
                    input type="hidden" name="p256dh";
                    input type="hidden" name="auth";
                    label.choice {
                        input.check type="checkbox" name="words" value="yes";
                        span { "Show the message too, not only the name. Anyone who sees the phone can read it, even when it is locked." }
                    }
                    div { button.btn.btn-primary type="submit" hidden { "Turn on notifications" } }
                }
            } @else {
                p.notice { "Notifications need HW_SECRET set on the server. Ask whoever runs HighWest for you." }
            }
            section.card.section {
                h2.t-section { "On an iPhone or iPad" }
                ol.numbered {
                    li { "Open this page in Safari." }
                    li { "Tap Share, then Add to Home Screen, then Add." }
                    li { "Open HighWest from your Home Screen. Sign in if it asks." }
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
                                    span.row-sub.row-to { "On since " (time::moment_label(p.at, &zone)) }
                                }
                                form.row-end method="post" action={ "/phone/" (p.id) "/remove" } {
                                    button.btn.btn-sm type="submit" aria-label={ "Turn off for " (p.name) } { "Turn off" }
                                }
                            }
                        }
                    }
                    p.t-meta { "It also turns off when you sign out, or when you haven't opened HighWest for 14 days." }
                }
            }
        }
    };
    let status = if problem.is_some() {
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

pub async fn page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    show(&s, &me, &h, None).await
}

#[derive(Deserialize)]
pub struct TurnOn {
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    p256dh: String,
    #[serde(default)]
    auth: String,
    words: Option<String>,
}

pub async fn turn_on(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<TurnOn>,
) -> Response {
    const UNREADABLE: &str = "This browser didn't give HighWest what it needs. Try again.";
    const REFUSED: &str = "This phone's notification service didn't answer. Try again.";
    if let Some(no) = need_member(&me) {
        return no;
    }
    let Some(key) = s.seal.as_ref().map(signer) else {
        return show(&s, &me, &h, None).await;
    };
    let keys = (B64.decode(&f.p256dh), B64.decode(&f.auth));
    let (Ok(p256dh), Ok(auth)) = keys else {
        return show(&s, &me, &h, Some(UNREADABLE)).await;
    };
    if p256dh.len() != 65 || auth.len() != 16 || PublicKey::from_sec1_bytes(&p256dh).is_err() {
        return show(&s, &me, &h, Some(UNREADABLE)).await;
    }
    // Nobody typed the address, so what is wrong with it is not theirs to put right.
    if webhooks::check_address(&s, &f.endpoint).await.is_err() {
        return show(&s, &me, &h, Some(REFUSED)).await;
    }
    let phone = Phone {
        endpoint: f.endpoint,
        p256dh,
        auth,
    };
    let (email, address) = (me.email.clone(), phone.endpoint.clone());
    let known = s
        .db
        .call(move |c| {
            c.query_row(
                "SELECT count(*) FILTER (WHERE endpoint != ?2), count(*) FILTER (WHERE endpoint = ?2)
                 FROM phones WHERE email = ?1",
                params![email, address],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? > 0)),
            )
        })
        .await;
    let known = match known {
        Ok((others, _)) if others >= PER_PERSON => {
            let full = "You have it on in 5 places already. Turn one off first.";
            return show(&s, &me, &h, Some(full)).await;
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
            "body": "HighWest will tell you here.", "tag": "/phone", "url": "/conversations",
        });
        let said =
            tokio::task::spawn_blocking(move || post(&net, &own, &key, &origin, &to, &hello)).await;
        if !matches!(said, Ok(Outcome::Answered(200..300, _))) {
            return show(&s, &me, &h, Some(REFUSED)).await;
        }
    }
    let (name, email) = (device(&h), me.email.clone());
    let session = me
        .own_session
        .then(|| sign_in::session_hash(&s.origin, &h))
        .flatten();
    let saved = s
        .db
        .call(move |c| {
            // Whoever uses this phone now hears on it, and nobody who used it before.
            c.execute(
                "INSERT INTO phones (email, session, name, endpoint, p256dh, auth, words, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (endpoint) DO UPDATE SET email = excluded.email, session = excluded.session,
                   name = excluded.name, p256dh = excluded.p256dh, auth = excluded.auth, words = excluded.words",
                params![
                    email,
                    session.as_ref().map(|h| h.as_slice()),
                    name,
                    phone.endpoint,
                    phone.p256dh,
                    phone.auth,
                    f.words.is_some(),
                    now_ms()
                ],
            )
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
        "id": "/", "name": "HighWest", "short_name": "HighWest", "start_url": "/conversations",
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
