//! What strangers and providers send in on the public paths (contract/platform-calls.md):
//! website forms, unsubscribes, provider webhooks and replies. `public.rs` answers the requests.
//! Nothing here sends.

use crate::db::{self, Added, NewContact, Origin};
use crate::fields::{self, Field};
use crate::time;
use crate::visits;
use crate::web::{clean, clean_note, e164, typed_phone, valid_email};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const HOUR: i64 = 3_600_000;
/// Submissions one form applies per hour of receipt time; more are held whole for a person.
/// The count lives in the database, so a restart cannot reset it.
pub const FORM_PER_HOUR: i64 = 60;
/// Held submissions kept per form; past this, new ones are dropped and Today says so.
pub const HELD_MAX: i64 = 500;
/// Answer-less rows (spam, dropped) kept per form in 30 days, so posting cannot fill the disk.
pub const MARKS_MAX: i64 = 1_000;
/// A held submission nobody acted on is removed this long after it arrived.
pub const HELD_FOR: i64 = 30 * 24 * HOUR;
/// The snippet's hidden field: people never see it, bots that fill every field do.
pub const HONEYPOT: &str = "website";
pub const FIELDS: [&str; 5] = ["name", "email", "phone", "company", "message"];
/// Longest answer kept per field, in characters. With JSON escaping at most 4 bytes a
/// character, the answers always fit the 16 KB column.
pub const FIELD_MAX: [usize; 5] = [200, 254, 40, 200, 3000];
/// What `submissions.answers` holds.
const ANSWERS_MAX: usize = 16_384;
pub const TODAY_PAGE: usize = 25;
/// New form answers shown on Today before "Show all".
const FRESH_FIRST: usize = 5;

/// Which public path a request came in on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    /// `/f/<key>`
    Form,
    /// `/u/<token>`
    Unsubscribe,
    /// `/h/<key>`
    Hook,
    /// `/c/<key>`, a text provider's call post.
    Call,
    /// `/h/<key>` too, when the key is a workflow's own address.
    Flow,
    /// `/b/<key>`, a booking type's public page.
    Booking,
    /// `/b/m/<token>`, a booking's manage link.
    Manage,
    /// `/visit`, a browser that is back on the business's website.
    Visit,
}

impl Class {
    /// The largest body read, in bytes.
    pub fn cap(self) -> usize {
        match self {
            Class::Form => 16 * 1024,
            Class::Unsubscribe | Class::Visit => 1024,
            Class::Hook | Class::Call => 64 * 1024,
            Class::Flow => crate::flowhook::BODY_CAP,
            Class::Booking | Class::Manage => 4 * 1024,
        }
    }
}

/// One public request: the path's secret, when it arrived, and what was sent.
pub struct Item {
    pub class: Class,
    pub key: String,
    pub received_at: i64,
    pub method: String,
    /// The raw query of the request, without `?`: a provider signature covers it too.
    pub query: String,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// The shape of every key and token HighWest issues for a public path.
pub(crate) fn token_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// On every start, before the listener opens: nothing may be sent on a channel until this
/// start has caught up with what its provider holds (`send::catch_up`).
pub fn mark_start(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE inbox_state SET started_at = ?1, texts_caught_up_at = NULL",
        [now],
    )?;
    // The email marker lives in settings (no schema change); 0 means this start's backstop has
    // not finished. A missing marker is only a database from before the backstop existed.
    crate::db::set_setting(c, "email_backstop_caught_up_at", "0")?;
    prune_held(c, now)
}

/// Held submissions and drop markers older than 30 days go. Screens also hide them by age,
/// so nothing older shows even before this runs.
fn prune_held(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM submissions WHERE outcome IN ('held', 'limited') AND received_at <= ?1",
        [now - HELD_FOR],
    )?;
    Ok(())
}

/// What reading a provider webhook needs: the sealing key, the provider addresses, and
/// HighWest's own origin, whose `/h/<key>` the provider signed.
#[derive(Clone)]
pub struct Hooks {
    pub seal: Option<crate::email::SealKey>,
    pub endpoints: crate::email::Endpoints,
    pub origin: String,
}

/// Applies one public request in one transaction, so a failure leaves nothing behind (not even
/// a provider's one-time value). Returns what became of it.
pub fn apply(
    c: &mut Connection,
    item: &Item,
    now: i64,
    hooks: &Hooks,
) -> rusqlite::Result<&'static str> {
    let tx = c.transaction()?;
    let outcome = match item.class {
        Class::Form => {
            prune_held(&tx, now)?;
            form_item(&tx, item, now)?
        }
        Class::Unsubscribe => unsubscribe_item(&tx, item, now)?,
        Class::Hook => hook_item(&tx, item, now, hooks)?,
        // Booking pages answer in `booking_ui`, visits in `visits`; they leave nothing here.
        Class::Booking | Class::Manage | Class::Flow | Class::Call | Class::Visit => "not_inbox",
    };
    tx.commit()?;
    Ok(outcome)
}

// ---- Provider webhooks --------------------------------------------------------------------

/// The provider's own reading of a webhook: its signature checked over the address HighWest
/// gave out and the raw body, against the receipt time. None for a provider HighWest can't ask.
fn read_hook(
    conn: &crate::email::Conn,
    secret: &Value,
    item: &Item,
    hooks: &Hooks,
) -> Option<Result<crate::email::Hook, crate::email::ProviderError>> {
    let url = format!("{}/h/{}", hooks.origin, conn.key);
    let held = crate::email::HeldRequest {
        url: &url,
        method: &item.method,
        headers: &item.headers,
        body: &item.body,
        received_at: item.received_at,
    };
    if conn.channel == "text" {
        crate::texts::provider(&conn.provider, &conn.settings, secret, &hooks.endpoints)
            .map(|p| p.read_hook(&held))
    } else {
        crate::email::provider(&conn.provider, &conn.settings, secret, &hooks.endpoints)
            .map(|p| p.read_hook(&held))
    }
}

/// The provider's own reading of a call post, signed for `/c/<key>`.
fn read_call(
    conn: &crate::email::Conn,
    secret: &Value,
    item: &Item,
    hooks: &Hooks,
) -> Option<Result<crate::texts::CallHook, crate::email::ProviderError>> {
    if conn.channel != "text" {
        return None;
    }
    let mut url = format!("{}/c/{}", hooks.origin, conn.key);
    if !item.query.is_empty() {
        url.push('?');
        url.push_str(&item.query);
    }
    let held = crate::email::HeldRequest {
        url: &url,
        method: &item.method,
        headers: &item.headers,
        body: &item.body,
        received_at: item.received_at,
    };
    crate::texts::provider(&conn.provider, &conn.settings, secret, &hooks.endpoints)
        .map(|p| p.read_call(&held))
}

/// Whether Twilio signed this request to open a live call at `/c/<key>/live`. Changes nothing.
pub(crate) fn opens_live(conn: &crate::email::Conn, item: &Item, hooks: &Hooks) -> bool {
    let socket = hooks.origin.replacen("https://", "wss://", 1);
    let url = format!("{socket}/c/{}/live", conn.key);
    let held = crate::email::HeldRequest {
        url: &url,
        method: &item.method,
        headers: &item.headers,
        body: &item.body,
        received_at: item.received_at,
    };
    crate::email::opened(conn, hooks.seal.as_ref())
        .and_then(|secret| {
            crate::texts::provider(&conn.provider, &conn.settings, &secret, &hooks.endpoints)
        })
        .is_some_and(|p| p.opens_live(&held))
}

/// Whether a webhook carries its provider's good signature. Changes nothing.
pub(crate) fn signed(conn: &crate::email::Conn, item: &Item, hooks: &Hooks) -> bool {
    crate::email::opened(conn, hooks.seal.as_ref())
        .and_then(|secret| read_hook(conn, &secret, item, hooks))
        .is_some_and(|read| read.is_ok())
}

/// The same for a call post.
pub(crate) fn signed_call(conn: &crate::email::Conn, item: &Item, hooks: &Hooks) -> bool {
    crate::email::opened(conn, hooks.seal.as_ref())
        .and_then(|secret| read_call(conn, &secret, item, hooks))
        .is_some_and(|read| read.is_ok())
}

/// A provider's webhook: found by its connection's key, then checked by the provider's own
/// signature over the address HighWest gave out and the raw body, against the receipt time.
fn hook_item(
    c: &Connection,
    item: &Item,
    now: i64,
    hooks: &Hooks,
) -> rusqlite::Result<&'static str> {
    let Some(mut conn) = crate::email::by_key(c, &item.key)? else {
        return Ok("no_connection");
    };
    let Some(secret) = crate::email::unsealed(c, &mut conn, hooks.seal.as_ref(), now)? else {
        return Ok("cannot_check");
    };
    let Some(read) = read_hook(&conn, &secret, item, hooks) else {
        return Ok("cannot_check");
    };
    let Ok(hook) = read else {
        return Ok("bad_signature");
    };
    if let Some(once) = hook
        .once
        .as_deref()
        .filter(|o| !o.is_empty() && o.len() <= 200)
    {
        let fresh = c.execute(
            "INSERT OR IGNORE INTO seen_hook_tokens (connection_id, token, at) VALUES (?1, ?2, ?3)",
            params![conn.id, once, now],
        )? == 1;
        if !fresh {
            return Ok("repeat");
        }
        c.execute(
            "DELETE FROM seen_hook_tokens WHERE at < ?1",
            [now - 30 * 24 * HOUR],
        )?;
    }
    apply_incoming(c, &conn, &hook.items, now)?;
    Ok("applied")
}

/// What applying a call post leaves for its answer: the outcome, the synchronous
/// answer where the provider takes one, and the rejection command where it takes one afterwards.
pub struct CallDone {
    pub outcome: &'static str,
    pub answer: Option<crate::texts::CallAnswer>,
    pub reject: Option<(
        Box<dyn crate::texts::TextProvider>,
        crate::texts::CallReject,
    )>,
    /// A signed voice or speech post for a number in AI receptionist mode. Nothing of it is
    /// applied here: the receptionist's own tables answer it, outside this transaction.
    pub voice: Option<crate::texts::VoicePost>,
}

fn call_done(outcome: &'static str) -> CallDone {
    CallDone {
        outcome,
        answer: None,
        reject: None,
        voice: None,
    }
}

/// Whether a live workflow has this trigger. `voicemail`: one only for calls with a message counts
/// too. `paused`: so does one that starts nobody for now.
pub(crate) fn workflow_on(
    c: &Connection,
    kind: &str,
    voicemail: bool,
    paused: bool,
) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id
           WHERE w.state = 'on' AND (?3 OR w.paused_at IS NULL) AND EXISTS (
             SELECT 1 FROM json_each(v.definition, '$.triggers') t
             WHERE json_extract(t.value, '$.type') = ?1
               AND (?2 OR json_extract(t.value, '$.voicemail') IS NOT 1)))
        ",
        params![kind, voicemail, paused],
        |r| r.get(0),
    )
}

/// The contact with a caller's number: an unknown caller becomes one, for the signed call itself
/// is the lead. No consent to texts is recorded.
fn caller(c: &Connection, phone: &str, by: &Origin, now: i64) -> rusqlite::Result<Option<i64>> {
    if let Some(id) = contact_with(c, "phone", Some(phone))? {
        return Ok(Some(id));
    }
    let n = NewContact {
        first_name: String::new(),
        last_name: String::new(),
        email: None,
        phone: Some(phone.to_owned()),
        company: String::new(),
    };
    match db::insert_contact(c, &n, None, "call", by, now)? {
        Added::Yes(id) => Ok(Some(id)),
        Added::PhoneTaken => contact_with(c, "phone", Some(phone)),
        Added::EmailTaken => Ok(None),
    }
}

/// Tells workflows that an incoming call is over, once however many reports of it come. With no
/// workflow to hear it, nothing is kept. `contact` is who the receptionist wrote the call down
/// for; with no `add`, a caller nobody knows stays unknown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn call_ended(
    c: &Connection,
    connection: i64,
    call: &str,
    from: &str,
    contact: Option<i64>,
    add: bool,
    voicemail: bool,
    now: i64,
) -> rusqlite::Result<()> {
    if call.is_empty() || !workflow_on(c, "call_ended", voicemail, true)? {
        return Ok(());
    }
    let by = Origin::of("provider");
    let phone = address("text", from);
    let contact = match (contact, &phone) {
        (Some(id), _) => Some(id),
        (None, Some(phone)) if add => caller(c, phone, &by, now)?,
        (None, phone) => contact_with(c, "phone", phone.as_deref())?,
    };
    let Some(contact) = contact else {
        return Ok(());
    };
    let fresh = c.execute(
        "INSERT OR IGNORE INTO seen_hook_tokens (connection_id, token, at) VALUES (?1, ?2, ?3)",
        params![connection, format!("ended:{call}"), now],
    )? == 1;
    if fresh {
        let data = json!({ "phone": phone, "call": call, "voicemail": voicemail }).to_string();
        db::event(c, "call_ended", contact, None, data, &by, now)?;
    }
    Ok(())
}

/// Whether the missed-call answer may promise a text: consent for exactly this number,
/// no text opt-out, and a live `call_missed` workflow. Its text still keeps the
/// ordinary sending rules.
fn caller_can_be_told(c: &Connection, from: &str) -> rusqlite::Result<bool> {
    let Some(phone) = address("text", from) else {
        return Ok(false);
    };
    let id: Option<i64> = c
        .query_row("SELECT id FROM contacts WHERE phone = ?1", [&phone], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(id) = id else {
        return Ok(false);
    };
    let opted_out: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM opt_outs WHERE channel = 'text' AND address = ?1 AND state = 'out')",
        [&phone],
        |r| r.get(0),
    )?;
    Ok(crate::send::consented(c, id, &phone)?
        && !opted_out
        && workflow_on(c, "call_missed", true, false)?)
}

fn hook_call_item(
    c: &Connection,
    item: &Item,
    now: i64,
    hooks: &Hooks,
) -> rusqlite::Result<CallDone> {
    let Some(mut conn) = crate::email::by_key(c, &item.key)? else {
        return Ok(call_done("no_connection"));
    };
    if conn.channel != "text" {
        return Ok(call_done("no_connection"));
    }
    let Some(secret) = crate::email::unsealed(c, &mut conn, hooks.seal.as_ref(), now)? else {
        return Ok(call_done("cannot_check"));
    };
    let Some(read) = read_call(&conn, &secret, item, hooks) else {
        return Ok(call_done("cannot_check"));
    };
    let Ok(hook) = read else {
        return Ok(call_done("bad_signature"));
    };
    if let Some(mut voice) = hook.voice.clone() {
        // A call the receptionist already answered is finished by it even when the mode was
        // turned off or switched mid-call; anything else answers only while the mode is on.
        let known: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM voice_calls WHERE connection_id = ?1 AND provider_sid = ?2)",
            params![conn.id, voice.sid],
            |r| r.get(0),
        )?;
        if crate::texts::receptionist(&conn.settings).is_some() || known {
            voice.connection_id = conn.id;
            voice.key = item.key.clone();
            return Ok(CallDone {
                outcome: "applied",
                answer: None,
                reject: None,
                voice: Some(voice),
            });
        }
    }
    let provider =
        crate::texts::provider(&conn.provider, &conn.settings, &secret, &hooks.endpoints);
    let dial_missed_from = if matches!(&hook.answer, crate::texts::CallAnswer::DialResult) {
        hook.items.iter().find_map(|incoming| match incoming {
            crate::email::Incoming::MissedCall { from, .. } => Some(from.clone()),
            _ => None,
        })
    } else {
        None
    };
    let mut outcome = "applied";
    if let Some(once) = hook
        .once
        .as_deref()
        .filter(|o| !o.is_empty() && o.len() <= 200)
    {
        let fresh = c.execute(
            "INSERT OR IGNORE INTO seen_hook_tokens (connection_id, token, at) VALUES (?1, ?2, ?3)",
            params![conn.id, once, now],
        )? == 1;
        if !fresh {
            outcome = "repeat";
        } else {
            c.execute(
                "DELETE FROM seen_hook_tokens WHERE at < ?1",
                [now - 30 * 24 * HOUR],
            )?;
        }
    }
    if outcome == "applied" {
        apply_incoming(c, &conn, &hook.items, now)?;
    }
    let answer = if matches!(&hook.answer, crate::texts::CallAnswer::DialResult) {
        let missed = dial_missed_from.is_some();
        let text_back = match dial_missed_from.as_deref() {
            Some(from) => caller_can_be_told(c, from)?,
            None => false,
        };
        crate::texts::CallAnswer::Twiml(crate::texts::dial_result_twiml(missed, text_back))
    } else {
        hook.answer
    };
    Ok(CallDone {
        outcome,
        answer: Some(answer),
        reject: match (provider, hook.reject) {
            (Some(provider), Some(reject)) => Some((provider, reject)),
            _ => None,
        },
        voice: None,
    })
}

/// A provider's call post, in the same one-transaction discipline as its others.
pub fn apply_call(
    c: &mut Connection,
    item: &Item,
    now: i64,
    hooks: &Hooks,
) -> rusqlite::Result<CallDone> {
    let tx = c.transaction()?;
    let done = hook_call_item(&tx, item, now, hooks)?;
    tx.commit()?;
    Ok(done)
}

/// What a provider reported, from a checked webhook or the start-up backstop: status, opt-outs
/// and messages in. Each is safe to apply twice.
pub fn apply_incoming(
    c: &Connection,
    conn: &crate::email::Conn,
    items: &[crate::email::Incoming],
    now: i64,
) -> rusqlite::Result<()> {
    let channel = if conn.channel == "text" {
        "text"
    } else {
        "email"
    };
    for incoming in items {
        match incoming {
            crate::email::Incoming::Status {
                provider_id,
                our_id,
                delivered,
                error_code,
                at,
            } => {
                // Status only moves forward: a sent (or unconfirmed) message becomes delivered
                // or failed, never back. A soft bounce the provider then got past is the one
                // exception: its later delivery stands.
                let state = if *delivered { "delivered" } else { "failed" };
                let known = c.execute(
                    "UPDATE messages SET state = ?1, error_code = CASE WHEN ?1 = 'failed' THEN coalesce(?2, error_code) END, status_at = ?3,
                       waiting_reason = nullif(waiting_reason, 'unconfirmed'), provider_id = coalesce(provider_id, ?4)
                     WHERE direction = 'out' AND channel = ?7
                       AND (state IN ('sent', 'unconfirmed', 'sending')
                         OR ?1 = 'delivered' AND state = 'failed' AND error_code = 'bounced' AND status_at < ?3)
                       AND ((?5 IS NOT NULL AND our_id = ?5) OR (?4 IS NOT NULL AND connection_id = ?6 AND provider_id = ?4))",
                    params![state, error_code, at, provider_id, our_id, conn.id, channel],
                )?;
                // It can beat the provider's own answer to the send, which carries the id it
                // names, and it comes once: kept for `send::recorded`.
                if known == 0
                    && let Some(pid) = provider_id
                {
                    c.execute(
                        "INSERT OR IGNORE INTO seen_hook_tokens (connection_id, token, at)
                         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM messages
                           WHERE state = 'sending' AND connection_id = ?1 AND sent_at > ?4)",
                        params![
                            conn.id,
                            format!("early:{pid}:{state}:{}", error_code.unwrap_or("")),
                            now,
                            now - 24 * HOUR
                        ],
                    )?;
                }
            }
            crate::email::Incoming::OptOut { address: a, at } => {
                if let Some(a) = address(channel, a) {
                    opt_out(c, channel, &a, "provider", *at, now)?;
                }
            }
            crate::email::Incoming::Complained {
                provider_id,
                our_id,
                at,
            } => {
                c.execute(
                    "UPDATE messages SET complained_at = ?1
                     WHERE direction = 'out' AND channel = ?5 AND complained_at IS NULL
                       AND ((?2 IS NOT NULL AND our_id = ?2) OR (?3 IS NOT NULL AND connection_id = ?4 AND provider_id = ?3))",
                    params![at, our_id, provider_id, conn.id, channel],
                )?;
            }
            crate::email::Incoming::CallEnded {
                from,
                to,
                provider_id,
            } => {
                let ours = conn.channel == "text"
                    && address("text", to).is_some_and(|t| conn.settings["number"] == t.as_str());
                if ours {
                    call_ended(c, conn.id, provider_id, from, None, true, false, now)?;
                }
            }
            crate::email::Incoming::MissedCall {
                from,
                to,
                at,
                provider_id,
            } => {
                // A call counts only when it was made to the business's own number.
                let ours = conn.channel == "text"
                    && address("text", to).is_some_and(|t| conn.settings["number"] == t.as_str());
                if !ours {
                    continue;
                }
                let Some(phone) = address("text", from) else {
                    continue;
                };
                let by = Origin::of("provider");
                let Some(id) = caller(c, &phone, &by, now)? else {
                    continue;
                };
                db::activity(
                    c,
                    "provider",
                    "called",
                    &format!("contact:{id}"),
                    "missed",
                    *at,
                )?;
                c.execute(
                    "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
                let call = provider_id.as_deref().unwrap_or("");
                let mut data = json!({ "phone": phone });
                if !call.is_empty() {
                    data["call"] = call.into();
                }
                db::event(c, "call_missed", id, None, data.to_string(), &by, now)?;
                call_ended(c, conn.id, call, from, Some(id), true, false, now)?;
            }
            crate::email::Incoming::Reply {
                from,
                name,
                to,
                subject,
                body,
                in_reply_to,
                mail_id,
                mail_refs,
                automated,
                auto_reply,
                no_auto,
                provider_id,
                at,
                media,
                files,
                checked,
            } => {
                let repeat: bool = c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages WHERE connection_id = ?1 AND direction = 'in' AND provider_id = ?2)",
                    params![conn.id, provider_id],
                    |r| r.get(0),
                )?;
                // A text counts only when it was sent to the business's own number.
                let ours = channel == "email"
                    || address("text", to).is_some_and(|t| conn.settings["number"] == t.as_str());
                // A signed stop word to another number in the same account still opts out:
                // the person asked this business to stop, whichever of its numbers they wrote to.
                if !repeat
                    && !ours
                    && *checked
                    && crate::texts::keyword(body) == Some(crate::texts::Keyword::Stop)
                    && let Some(f) = address("text", from)
                {
                    opt_out(c, "text", &f, "keyword", *at, now)?;
                }
                if !repeat && ours {
                    let reply = Reply {
                        channel,
                        from,
                        to,
                        subject,
                        body,
                        in_reply_to: in_reply_to.as_deref(),
                        mail_id: mail_id.as_deref(),
                        mail_refs: mail_refs.as_deref(),
                        automated: *automated,
                        auto_reply: *auto_reply,
                        no_auto: *no_auto,
                        at: *at,
                        connection_id: Some(conn.id),
                        provider_id: provider_id.as_deref(),
                        checked: *checked,
                    };
                    receive_reply(c, &reply, now)?;
                    let kept_as = provider_id.as_deref().map(|p| cut(p, 300));
                    crate::photos::arrived(c, conn.id, kept_as.as_deref(), media, now)?;
                    // What they call themselves, kept for showing; it decides nothing.
                    let name = cut(&clean(name), 100);
                    if !name.is_empty() {
                        c.execute(
                            "UPDATE messages SET from_name = ?1
                             WHERE connection_id = ?2 AND direction = 'in' AND provider_id = ?3",
                            params![name, conn.id, provider_id.as_deref().map(|p| cut(p, 300))],
                        )?;
                    }
                    // Above the words, where a long email's cut never hides it, and only now: a
                    // file's name is no word of theirs that starts a workflow.
                    if let Some(said) = files_said(files) {
                        c.execute(
                            "UPDATE messages SET body = ?1 || iif(body = '', '', char(10, 10) || body)
                             WHERE connection_id = ?2 AND direction = 'in' AND provider_id = ?3",
                            params![said, conn.id, kept_as],
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// How the line about an email's files ends. With no words after it, the email had none.
pub(crate) const NOT_KEPT: &str = "Ask them to text a photo or share a link.";

/// What a conversation says of the files that came with an email. Their names are a stranger's:
/// only plain characters of them, cut in the middle, and of the first five.
fn files_said(files: &[String]) -> Option<String> {
    let names: Vec<String> = files
        .iter()
        .map(|name| {
            let name: String = clean(name)
                .chars()
                .filter(|c| c.is_alphanumeric() || " .-_()".contains(*c))
                .collect();
            let name = name.trim();
            match name.chars().count() {
                n if n > 40 => {
                    let end: String = name.chars().skip(n - 9).collect();
                    format!("{}…{end}", cut(name, 30))
                }
                _ => name.to_owned(),
            }
        })
        .filter(|name| !name.is_empty())
        .take(5)
        .collect();
    let named = match (names.join(", "), files.len() - names.len()) {
        (names, _) if names.is_empty() => names,
        (names, 0) => format!(": {names}"),
        (names, more) => format!(": {names} and {more} more"),
    };
    Some(match files.len() {
        0 => return None,
        1 => format!("1 file came with this email and wasn't kept{named}. {NOT_KEPT}"),
        n => format!("{n} files came with this email and weren't kept{named}. {NOT_KEPT}"),
    })
}

// ---- Unsubscribes -------------------------------------------------------------------------

fn unsubscribe_item(c: &Connection, item: &Item, now: i64) -> rusqlite::Result<&'static str> {
    // A GET is a mail scanner opening the link; only the button or one-click POST unsubscribes.
    if item.method != "POST" {
        return Ok("not_post");
    }
    let found: Option<(String, String)> = c
        .query_row(
            "SELECT channel, address FROM unsubscribe_tokens WHERE token = ?1",
            [&item.key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((channel, address)) = found else {
        return Ok("unknown_token");
    };
    // Nothing reopens an email address by an event's time, so a repeat click writes nothing:
    // whoever holds a link cannot fill the disk with it. The first click on one an agent added
    // writes: it is their own word, which no admin may remove.
    let already: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM opt_outs
         WHERE channel = ?1 AND address = ?2 AND state = 'out' AND note IS NULL)",
        params![channel, address],
        |r| r.get(0),
    )?;
    if !(already && channel == "email") {
        opt_out(c, &channel, &address, "unsubscribe", item.received_at, now)?;
    }
    Ok("opted_out")
}

/// Records an opt-out at the time it happened. The latest event wins, and on a tie "out" wins,
/// so an unsubscribe delivered late never undoes a later opt-in, nor the reverse. Their own word
/// always takes over one an agent added (`add_opt_out`), whenever it was.
pub fn opt_out(
    c: &Connection,
    channel: &str,
    address: &str,
    source: &str,
    event_at: i64,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         VALUES (?1, ?2, 'out', ?3, ?4, ?5)
         ON CONFLICT (channel, address) DO UPDATE SET state = 'out', source = excluded.source,
           event_at = max(excluded.event_at, opt_outs.event_at), created_at = excluded.created_at,
           note = NULL
         WHERE excluded.event_at > opt_outs.event_at
            OR (excluded.event_at = opt_outs.event_at AND opt_outs.state = 'in')
            OR (opt_outs.state = 'out' AND opt_outs.note GLOB 'agent:*')",
        params![channel, address, source, event_at, now],
    )?;
    db::activity(
        c,
        "system",
        "applied an unsubscribe",
        "opt_outs",
        channel,
        now,
    )
}

/// An opt-out in an imported list, on the timeline of whoever has the address. One HighWest
/// already holds is left exactly as it is, and `note` names the import, so no admin can remove it.
/// False: it was already opted out.
pub(crate) fn import_opt_out(
    c: &Connection,
    channel: &str,
    address: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    if opted_out(c, channel, address)? {
        return Ok(false);
    }
    let (email, phone) = match channel {
        "email" => (Some(address), None),
        _ => (None, Some(address)),
    };
    let contact = db::contact_with(c, email, phone, 0)?.map(|k| k.id);
    add_opt_out(c, contact, channel, address, actor, now)
}

/// An opt-out an agent heard of somewhere else. `note` names the agent, which is what lets an
/// admin remove it; one HighWest already holds stays whose it was, only no older than now.
/// False: it was already opted out.
pub(crate) fn add_opt_out(
    c: &Connection,
    contact: Option<i64>,
    channel: &str,
    address: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let held = c.execute(
        "UPDATE opt_outs SET event_at = max(event_at, ?3)
         WHERE channel = ?1 AND address = ?2 AND state = 'out'",
        params![channel, address, now],
    )?;
    if held > 0 {
        return Ok(false);
    }
    c.execute(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note)
         VALUES (?1, ?2, 'out', 'staff', ?3, ?3, ?4)
         ON CONFLICT (channel, address) DO UPDATE SET state = 'out', source = excluded.source,
           event_at = max(excluded.event_at, opt_outs.event_at), created_at = excluded.created_at,
           note = excluded.note",
        params![channel, address, now, actor],
    )?;
    // With no contact, no address: a line about one goes when they are deleted, this one stays.
    let (object, detail) = match contact {
        Some(id) => (format!("contact:{id}"), format!("{channel}: {address}")),
        None => ("opt_outs".to_owned(), channel.to_owned()),
    };
    db::activity(c, actor, "recorded an opt-out", &object, &detail, now)?;
    // The table does not say who changed it, so the waiting webhook lines are told here.
    c.execute(
        "UPDATE webhook_deliveries SET actor = ?1 WHERE actor = '' AND +state = 'waiting'",
        [actor],
    )?;
    Ok(true)
}

/// The opt-outs on a contact's addresses now that an agent added: the channel and the agent.
pub(crate) fn agent_opt_outs(
    c: &Connection,
    contact: i64,
) -> rusqlite::Result<Vec<(String, String)>> {
    let mut st = c.prepare_cached(
        "SELECT o.channel, o.note FROM contacts k JOIN opt_outs o
           ON (o.channel = 'email' AND o.address = k.email) OR (o.channel = 'text' AND o.address = k.phone)
         WHERE k.id = ?1 AND o.state = 'out' AND o.note GLOB 'agent:*' ORDER BY o.channel",
    )?;
    st.query_map([contact], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// An admin undoes an opt-out an agent added. Their own opt-outs are never removed here.
pub(crate) fn remove_agent_opt_out(
    c: &Connection,
    contact: i64,
    channel: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let address: Option<String> = tx
        .query_row(
            "DELETE FROM opt_outs WHERE channel = ?2 AND state = 'out' AND note GLOB 'agent:*'
               AND address = (SELECT CASE ?2 WHEN 'email' THEN email WHEN 'text' THEN phone END
                              FROM contacts WHERE id = ?1)
             RETURNING address",
            params![contact, channel],
            |r| r.get(0),
        )
        .optional()?;
    let Some(address) = address else {
        return Ok(false);
    };
    db::activity(
        &tx,
        actor,
        "removed an opt-out",
        &format!("contact:{contact}"),
        &format!("{channel}: {address}"),
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn opted_out(c: &Connection, channel: &str, address: &str) -> rusqlite::Result<bool> {
    c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM opt_outs WHERE channel = ?1 AND address = ?2 AND state = 'out')",
    )?
    .query_row([channel, address], |r| r.get(0))
}

/// A start word undoes a stop, at the time it happened: the latest event wins and on a tie the
/// stop does, so a stop and a start delivered out of order end the way they happened. It never
/// makes a number textable by itself: only a number someone consented for, or a
/// colleague's number an admin saved for alerts, is opted back in.
pub fn opt_in(
    c: &Connection,
    channel: &str,
    address: &str,
    source: &str,
    event_at: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    let consented: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM contacts WHERE text_consent = 'yes' AND text_consent_phone = ?1)
             OR EXISTS (SELECT 1 FROM staff WHERE mobile = ?1)",
        [address],
        |r| r.get(0),
    )?;
    if channel != "text" || !consented {
        return Ok(false);
    }
    c.execute(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         VALUES (?1, ?2, 'in', ?3, ?4, ?5)
         ON CONFLICT (channel, address) DO UPDATE SET state = 'in', source = excluded.source,
           event_at = excluded.event_at, created_at = excluded.created_at, note = NULL
         WHERE excluded.event_at > opt_outs.event_at",
        params![channel, address, source, event_at, now],
    )?;
    db::activity(c, "system", "applied a start", "opt_outs", channel, now)?;
    Ok(true)
}

// ---- Forms --------------------------------------------------------------------------------

pub struct Form {
    pub id: i64,
    pub key: String,
    pub name: String,
    /// Field name to "off", "optional" or "required".
    pub fields: Map<String, Value>,
    /// The custom fields it shows, and whether each is required.
    pub custom: Vec<(Field, bool)>,
    pub consent: Option<(i64, String)>,
    pub enabled: bool,
}

impl Form {
    pub fn field(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("off")
    }
}

const FORM_SELECT: &str =
    "SELECT f.id, f.key, f.name, f.fields, f.consent_id, fc.text, f.enabled, f.custom
     FROM forms f LEFT JOIN form_consents fc ON fc.id = f.consent_id WHERE f.removed_at IS NULL";

fn form_where(
    c: &Connection,
    column: &str,
    value: impl rusqlite::ToSql,
) -> rusqlite::Result<Option<Form>> {
    let found = c
        .query_row(
            &format!("{FORM_SELECT} AND f.{column} = ?1"),
            [value],
            |r| Ok((form_row(r)?, r.get::<_, String>(7)?)),
        )
        .optional()?;
    let Some((mut form, custom)) = found else {
        return Ok(None);
    };
    form.custom = fields::shown(c, &object(&custom))?;
    Ok(Some(form))
}

fn form_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Form> {
    let fields: String = r.get(3)?;
    let consent = match (r.get::<_, Option<i64>>(4)?, r.get::<_, Option<String>>(5)?) {
        (Some(id), Some(text)) => Some((id, text)),
        _ => None,
    };
    Ok(Form {
        id: r.get(0)?,
        key: r.get(1)?,
        name: r.get(2)?,
        fields: serde_json::from_str::<Value>(&fields)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        custom: Vec::new(),
        consent,
        enabled: r.get(6)?,
    })
}

pub fn form(c: &Connection, id: i64) -> rusqlite::Result<Option<Form>> {
    form_where(c, "id", id)
}

pub(crate) fn form_by_key(c: &Connection, key: &str) -> rusqlite::Result<Option<Form>> {
    form_where(c, "key", key)
}

pub struct FormSummary {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub last_at: Option<i64>,
}

pub fn forms(c: &Connection) -> rusqlite::Result<Vec<FormSummary>> {
    let mut st = c.prepare(
        "SELECT f.id, f.name, f.enabled,
           (SELECT max(received_at) FROM submissions s WHERE s.form_id = f.id AND s.outcome NOT IN ('spam', 'limited', 'held'))
         FROM forms f WHERE f.removed_at IS NULL ORDER BY f.name, f.id",
    )?;
    st.query_map([], |r| {
        Ok(FormSummary {
            id: r.get(0)?,
            name: r.get(1)?,
            enabled: r.get(2)?,
            last_at: r.get(3)?,
        })
    })?
    .collect()
}

/// Each form's id and name, without reading what was sent to it.
pub fn form_names(c: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    c.prepare_cached("SELECT id, name FROM forms WHERE removed_at IS NULL ORDER BY name, id")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?.to_string(), r.get(1)?)))?
        .collect()
}

pub fn form_exists(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM forms WHERE id = ?1 AND removed_at IS NULL)",
        [id],
        |r| r.get(0),
    )
}

pub enum Deleted {
    Yes,
    Missing,
    /// Published workflows that start from it: id and name.
    Used(Vec<(i64, String)>),
}

/// Takes a form out of use for good. Its row stays, with the answers it took and the consent
/// wordings it showed.
pub fn delete_form(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<Deleted> {
    let tx = c.unchecked_transaction()?;
    let Some(f) = form(&tx, id)? else {
        return Ok(Deleted::Missing);
    };
    let used = crate::engine::workflows_using_form(&tx, id)?;
    if !used.is_empty() {
        return Ok(Deleted::Used(used));
    }
    tx.execute(
        "UPDATE forms SET removed_at = ?1, enabled = 0, updated_at = ?1 WHERE id = ?2",
        params![now, id],
    )?;
    db::activity(
        &tx,
        actor,
        "deleted form",
        &format!("form:{id}"),
        &f.name,
        now,
    )?;
    tx.commit()?;
    Ok(Deleted::Yes)
}

/// 22 characters from 128 random bits: the secret part of the form's public address.
pub(crate) fn random_key() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("system randomness");
    URL_SAFE_NO_PAD.encode(b)
}

pub fn default_fields() -> Map<String, Value> {
    let mut m = Map::new();
    for (f, v) in FIELDS
        .iter()
        .zip(["required", "required", "optional", "off", "optional"])
    {
        m.insert((*f).into(), v.into());
    }
    m
}

pub fn create_form(c: &Connection, name: &str, actor: &str, now: i64) -> rusqlite::Result<i64> {
    let tx = db::unit(c)?;
    tx.execute(
        "INSERT INTO forms (key, name, fields, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![
            random_key(),
            name,
            Value::Object(default_fields()).to_string(),
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    db::activity(&tx, actor, "created form", &format!("form:{id}"), name, now)?;
    tx.commit()?;
    Ok(id)
}

pub struct FormEdit {
    pub name: String,
    pub fields: Map<String, Value>,
    /// Custom field key to "optional" or "required".
    pub custom: Map<String, Value>,
    /// The consent box's wording, or None for no box.
    pub consent: Option<String>,
    pub enabled: bool,
}

/// Saves a form. A changed consent wording is a new row; the old one is kept, because
/// snippets already on websites still show it and submissions record which one was ticked.
pub fn save_form(
    c: &Connection,
    id: i64,
    e: &FormEdit,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = db::unit(c)?;
    let Some(old) = form(&tx, id)? else {
        return Ok(false);
    };
    let consent_id = match (&e.consent, &old.consent) {
        (None, _) => None,
        (Some(text), Some((cid, old_text))) if text == old_text => Some(*cid),
        (Some(text), _) => {
            tx.execute(
                "INSERT INTO form_consents (form_id, text, created_at) VALUES (?1, ?2, ?3)",
                params![id, text, now],
            )?;
            Some(tx.last_insert_rowid())
        }
    };
    tx.execute(
        "UPDATE forms SET name = ?1, fields = ?2, consent_id = ?3, enabled = ?4, updated_at = ?5, custom = ?7 WHERE id = ?6",
        params![
            e.name,
            Value::Object(e.fields.clone()).to_string(),
            consent_id,
            e.enabled,
            now,
            id,
            Value::Object(e.custom.clone()).to_string()
        ],
    )?;
    db::activity(
        &tx,
        actor,
        "edited form",
        &format!("form:{id}"),
        &e.name,
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

/// What a submission said, cleaned and cut, limited to the fields the form shows.
pub struct Answers {
    pub first: String,
    pub last: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub message: String,
    /// An email with characters outside ASCII can be a look-alike of a customer's
    /// (a Cyrillic "а" for "a"), so it never matches or creates a contact by itself.
    pub odd_email: bool,
    /// The cleaned text of every shown field that was filled in, as stored.
    pub shown: Map<String, Value>,
}

fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Rebuilds the parsed answers from the stored cleaned text.
fn answers_from(shown: Map<String, Value>) -> Answers {
    let get = |k: &str| {
        shown
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let (name, own_last) = (get("name"), get("lastName"));
    let (first, last) = match name.split_once(char::is_whitespace) {
        // A webhook that gives the last name apart leaves the name whole.
        _ if !own_last.is_empty() => (name, own_last),
        Some((a, b)) => (a.to_owned(), b.trim().to_owned()),
        None => (name, String::new()),
    };
    let email = get("email").to_lowercase();
    Answers {
        first,
        last,
        odd_email: !email.is_ascii(),
        email: valid_email(&email).then_some(email),
        phone: typed_phone(&get("phone")).ok().flatten(),
        company: get("company"),
        message: get("message"),
        shown,
    }
}

/// The phone as typed, where it is not a number a contact can hold. It is never dropped in
/// silence: a person can often read what the check can't.
fn unread_phone(shown: &Map<String, Value>) -> Option<&str> {
    let typed = shown.get("phone")?.as_str()?;
    matches!(typed_phone(typed), Err(())).then_some(typed)
}

fn answers(form: &Form, posted: &BTreeMap<String, String>) -> Answers {
    let mut shown = Map::new();
    for (f, max) in FIELDS.iter().zip(FIELD_MAX) {
        if form.field(f) == "off" {
            continue;
        }
        let raw = posted.get(*f).map(String::as_str).unwrap_or("");
        let v = if *f == "message" {
            cut(&clean_note(raw), max)
        } else {
            cut(&clean(raw), max)
        };
        if !v.is_empty() {
            shown.insert((*f).into(), v.into());
        }
    }
    for (field, _) in &form.custom {
        let raw = posted.get(&field.input()).map_or("", String::as_str);
        let v = if field.kind == "long" {
            cut(&clean_note(raw), FIELD_MAX[4])
        } else {
            cut(&clean(raw), fields::SHORT)
        };
        if v.is_empty() {
            continue;
        }
        shown.insert(field.input(), v.into());
        // shortcut: what a form with several long texts can't store is left out, until `answers` holds more.
        if Value::Object(shown.clone()).to_string().len() > ANSWERS_MAX {
            shown.remove(&field.input());
        }
    }
    answers_from(shown)
}

/// The first value of each field HighWest reads; anything else posted is ignored.
pub(crate) fn first_values(body: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in form_urlencoded::parse(body) {
        if (FIELDS.contains(&k.as_ref())
            || k == "consent"
            || k == HONEYPOT
            || k == visits::FIELD
            || k.starts_with(fields::PREFIX))
            && !out.contains_key(k.as_ref())
        {
            out.insert(k.into_owned(), v.into_owned());
        }
    }
    out
}

enum Match {
    New,
    One(i64),
    /// Needs a person: two different contacts, an archived one, an odd email, or no email or
    /// phone to match on. Holds the contacts the email and the phone matched.
    Review(Option<i64>, Option<i64>),
}

fn contact_with(
    c: &Connection,
    column: &str,
    value: Option<&str>,
) -> rusqlite::Result<Option<i64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    c.query_row(
        &format!("SELECT id FROM contacts WHERE {column} = ?1"),
        [value],
        |r| r.get(0),
    )
    .optional()
}

fn archived(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT archived_at IS NOT NULL FROM contacts WHERE id = ?1",
        [id],
        |r| r.get(0),
    )
}

fn match_contacts(c: &Connection, a: &Answers) -> rusqlite::Result<Match> {
    if a.odd_email || (a.email.is_none() && a.phone.is_none()) {
        return Ok(Match::Review(None, None));
    }
    let by_email = contact_with(c, "email", a.email.as_deref())?;
    let by_phone = contact_with(c, "phone", a.phone.as_deref())?;
    Ok(match (by_email, by_phone) {
        (Some(x), Some(y)) if x != y => Match::Review(Some(x), Some(y)),
        // An archived contact who writes again is shown to a person; a post never restores one.
        (Some(x), _) | (_, Some(x)) if archived(c, x)? => Match::Review(by_email, by_phone),
        (Some(x), _) | (_, Some(x)) => Match::One(x),
        (None, None) => Match::New,
    })
}

struct Submission<'a> {
    id: i64,
    form_id: i64,
    form_name: &'a str,
    answers: Answers,
    consent: Option<(i64, String)>,
    received_at: i64,
}

#[allow(clippy::too_many_arguments)]
fn insert_submission(
    c: &Connection,
    form_id: i64,
    item: &Item,
    matches: (Option<i64>, Option<i64>),
    answers: &str,
    consent: Option<i64>,
    outcome: &str,
) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO submissions (form_id, inbox_id, email_match_id, phone_match_id, answers, consent_id, outcome, received_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![form_id, random_key(), matches.0, matches.1, answers, consent, outcome, item.received_at],
    )?;
    Ok(c.last_insert_rowid())
}

/// Records a submission that keeps no answers, while the form has room for more of them.
fn mark(
    c: &Connection,
    form_id: i64,
    item: &Item,
    outcome: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let marks: i64 = c.query_row(
        "SELECT count(*) FROM submissions
         WHERE form_id = ?1 AND outcome = ?2 AND resolved_at IS NULL AND received_at > ?3",
        params![form_id, outcome, now - HELD_FOR],
        |r| r.get(0),
    )?;
    if marks < MARKS_MAX {
        insert_submission(c, form_id, item, (None, None), "{}", None, outcome)?;
    }
    Ok(())
}

fn form_item(c: &Connection, item: &Item, now: i64) -> rusqlite::Result<&'static str> {
    let Some(form) = form_by_key(c, &item.key)? else {
        return Ok("unknown_form");
    };
    let urlencoded = item.headers.get("content-type").is_some_and(|t| {
        t.to_ascii_lowercase()
            .starts_with("application/x-www-form-urlencoded")
    });
    if item.method != "POST" || !urlencoded {
        return Ok("not_a_form");
    }
    let posted = first_values(&item.body);
    let honeypot = posted.get(HONEYPOT).is_some_and(|v| !v.trim().is_empty());
    if honeypot {
        mark(c, form.id, item, "spam", now)?;
        return Ok("spam");
    }
    // A person is waiting on these three: they are told, and nothing is kept.
    if !form.enabled {
        return Ok("off");
    }
    let a = answers(&form, &posted);
    // The form always shows email or phone (settings refuse otherwise).
    if !a.shown.contains_key("email") && !a.shown.contains_key("phone") {
        return Ok("empty");
    }
    if a.shown.contains_key("email") && a.email.is_none() {
        return Ok("bad_email");
    }
    // Consent counts only when the box is on and was ticked with a wording this form showed.
    let consent = match (&form.consent, posted.get("consent")) {
        (Some(_), Some(v)) => match v.parse::<i64>() {
            Ok(id) => c
                .query_row(
                    "SELECT id, text FROM form_consents WHERE id = ?1 AND form_id = ?2",
                    params![id, form.id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?,
            Err(_) => None,
        },
        _ => None,
    };
    let stored = Value::Object(a.shown.clone()).to_string();
    let consent_id = consent.as_ref().map(|(id, _)| *id);
    let recent: i64 = c.query_row(
        "SELECT count(*) FROM submissions WHERE form_id = ?1 AND received_at > ?2 AND received_at <= ?3
           AND outcome NOT IN ('spam', 'limited', 'held')",
        params![form.id, item.received_at - HOUR, item.received_at],
        |r| r.get(0),
    )?;
    if recent >= FORM_PER_HOUR {
        // A flood must not throw real leads away: past the limit an answer is kept whole but
        // held, changing nothing until a person looks. Past the ceiling it is dropped, and
        // Today says so.
        let held: i64 = c.query_row(
            "SELECT count(*) FROM submissions
             WHERE form_id = ?1 AND outcome = 'held' AND resolved_at IS NULL AND received_at > ?2",
            params![form.id, now - HELD_FOR],
            |r| r.get(0),
        )?;
        if held >= HELD_MAX {
            mark(c, form.id, item, "limited", now)?;
            return Ok("limited");
        }
        insert_submission(c, form.id, item, (None, None), &stored, consent_id, "held")?;
        return Ok("held");
    }
    let id = insert_submission(
        c,
        form.id,
        item,
        (None, None),
        &stored,
        consent_id,
        "filled",
    )?;
    let sub = Submission {
        id,
        form_id: form.id,
        form_name: &form.name,
        answers: a,
        consent,
        received_at: item.received_at,
    };
    let outcome = route(c, &sub, now)?;
    if let Some(token) = posted.get(visits::FIELD) {
        visits::join(c, token, id, now)?;
    }
    Ok(outcome)
}

/// Matches a stored submission and applies it, or leaves it for a person.
fn route(c: &Connection, sub: &Submission, now: i64) -> rusqlite::Result<&'static str> {
    let target = match match_contacts(c, &sub.answers)? {
        Match::Review(x, y) => {
            c.execute(
                "UPDATE submissions SET outcome = 'needs_review', email_match_id = ?1, phone_match_id = ?2 WHERE id = ?3",
                params![x, y, sub.id],
            )?;
            return Ok("needs_review");
        }
        Match::New => None,
        Match::One(id) => Some(id),
    };
    Ok(match apply_submission(c, sub, target, now)? {
        Some((_, outcome)) => outcome,
        None => {
            c.execute(
                "UPDATE submissions SET outcome = 'needs_review' WHERE id = ?1",
                [sub.id],
            )?;
            "needs_review"
        }
    })
}

/// Fills only a blank name, company or custom field; never overwrites, never changes the owner, an address
/// or consent. Anyone who knows a customer's email could otherwise attach their own phone (or,
/// knowing the phone, their own email) and receive what is sent to that customer.
fn fill(
    c: &Connection,
    id: i64,
    a: &Answers,
    custom: &[(Field, String)],
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(old) = db::contact(c, id)? else {
        return Ok(());
    };
    let mut changed: Vec<String> = Vec::new();
    let names = old.first_name.is_empty()
        && old.last_name.is_empty()
        && !(a.first.is_empty() && a.last.is_empty());
    if names {
        changed.push("name".into());
    }
    let company = old.company.is_empty() && !a.company.is_empty();
    if company {
        changed.push("company".into());
    }
    changed.extend(fields::fill(c, id, custom)?);
    c.execute(
        "UPDATE contacts SET
           first_name = CASE WHEN ?1 THEN ?2 ELSE first_name END,
           last_name = CASE WHEN ?1 THEN ?3 ELSE last_name END,
           company = CASE WHEN ?4 THEN ?5 ELSE company END,
           updated_at = ?6
         WHERE id = ?7",
        params![names, a.first, a.last, company, a.company, now, id],
    )?;
    if !changed.is_empty() {
        db::activity(
            c,
            actor,
            "filled in details",
            &format!("contact:{id}"),
            &changed.join(", "),
            now,
        )?;
    }
    Ok(())
}

/// Creates or fills the contact, records consent, the message as a note, and one
/// `form_submitted` event. The cause is always `form`, whoever pressed the button on Today,
/// so whatever a workflow sends because of it counts as a stranger's doing.
/// None when a new contact's email or phone was taken in the meantime.
fn apply_submission(
    c: &Connection,
    sub: &Submission,
    target: Option<i64>,
    now: i64,
) -> rusqlite::Result<Option<(i64, &'static str)>> {
    let actor = format!("form:{}", sub.form_id);
    let by = Origin::of(&actor);
    let a = &sub.answers;
    let (custom, not_held) = fields::answered(c, &a.shown)?;
    let (id, outcome) = match target {
        None => {
            let n = NewContact {
                first_name: a.first.clone(),
                last_name: a.last.clone(),
                email: a.email.clone(),
                phone: a.phone.clone(),
                company: a.company.clone(),
            };
            match db::insert_contact(c, &n, None, "form", &by, now)? {
                Added::Yes(id) => {
                    fields::fill(c, id, &custom)?;
                    (id, "created")
                }
                _ => return Ok(None),
            }
        }
        Some(id) => {
            fill(c, id, a, &custom, &actor, now)?;
            (id, "filled")
        }
    };
    // Consent is for the number typed next to the box, and a form never changes an existing
    // contact's consent: only a contact this submission created takes it.
    if let (Some((_, text)), None) = (&sub.consent, target) {
        let from = format!("{} form", sub.form_name);
        consent_given(
            c,
            id,
            a.phone.as_deref(),
            &from,
            text,
            &actor,
            sub.received_at,
            now,
        )?;
    }
    let odd = unread_phone(&a.shown).map(|typed| format!("Phone as typed, not saved: {typed}"));
    let note = odd
        .into_iter()
        .chain(
            not_held
                .iter()
                .map(|(name, typed)| format!("{name} as typed, not saved: {typed}")),
        )
        .chain([a.message.clone()])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let note = cut(&note, 10_000);
    if !note.is_empty() {
        db::add_note_in(c, id, &note, &actor, now)?;
    }
    db::activity(
        c,
        &actor,
        "sent answers",
        &format!("contact:{id}"),
        sub.form_name,
        now,
    )?;
    c.execute(
        "UPDATE submissions SET contact_id = ?1, outcome = ?2 WHERE id = ?3",
        params![id, outcome, sub.id],
    )?;
    let data = json!({ "formId": sub.form_id, "submissionId": sub.id }).to_string();
    db::event(c, "form_submitted", id, None, data, &by, now)?;
    Ok(Some((id, outcome)))
}

/// The fields a webhook post named, within the lengths a form takes. An email or phone that is
/// too long is dropped, never cut into another one.
pub(crate) fn posted_fields(mut said: Map<String, Value>) -> Map<String, Value> {
    for (field, max) in FIELDS.iter().zip(FIELD_MAX) {
        let Some(v) = said.get(*field).and_then(Value::as_str) else {
            continue;
        };
        if matches!(*field, "name" | "company") {
            let v = cut(v, max);
            said.insert((*field).into(), v.into());
        } else if v.chars().count() > max {
            said.remove(*field);
        }
    }
    if let Some(last) = said.get("lastName").and_then(Value::as_str) {
        let last = cut(last, FIELD_MAX[0]);
        said.insert("lastName".into(), last.into());
    }
    said
}

/// Whom a webhook post is about.
pub(crate) enum Posted {
    /// It names no email or phone that can be used.
    Nothing,
    Contact(i64),
    /// A person has to choose: the contacts its email and phone matched.
    Review(Option<i64>, Option<i64>),
}

fn new_contact(a: &Answers) -> NewContact {
    NewContact {
        first_name: a.first.clone(),
        last_name: a.last.clone(),
        email: a.email.clone(),
        phone: a.phone.clone(),
        company: a.company.clone(),
    }
}

/// What a reply says itself: an email's earlier messages are quoted below that.
// shortcut: a mail app that quotes with no mark at all is read whole; cut those once one turns up.
fn unquoted(body: &str) -> String {
    body.lines()
        .take_while(|l| {
            let l = l.trim();
            !l.starts_with('>') && !l.ends_with("wrote:") && !l.contains("Original Message")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The contact of a webhook post, by a form's own rules: found, created or filled where blank,
/// and never given an owner, an address or consent. With `existing_only`, one matching nobody is
/// left alone.
pub(crate) fn posted_contact(
    c: &Connection,
    said: Map<String, Value>,
    by: &Origin,
    existing_only: bool,
    now: i64,
) -> rusqlite::Result<Posted> {
    let mut a = answers_from(said);
    if a.email.is_none() && a.phone.is_none() {
        return Ok(Posted::Nothing);
    }
    // A word that is no email is no look-alike of one: the phone alone decides.
    a.odd_email &= a.email.is_some();
    Ok(match match_contacts(c, &a)? {
        // A look-alike email matches nobody; if the phone is taken, a new contact would be
        // refused, so its owner is offered.
        Match::Review(None, None) => match contact_with(c, "phone", a.phone.as_deref())? {
            None if existing_only => Posted::Nothing,
            found => Posted::Review(None, found),
        },
        Match::Review(x, y) => Posted::Review(x, y),
        Match::One(id) => {
            fill(c, id, &a, &[], by.actor, now)?;
            Posted::Contact(id)
        }
        Match::New if existing_only => Posted::Nothing,
        Match::New => match db::insert_contact(c, &new_contact(&a), None, "form", by, now)? {
            Added::Yes(id) => Posted::Contact(id),
            _ => Posted::Review(None, None),
        },
    })
}

/// The contact a person chose on Today for a webhook post: one it matched, or a new one. None
/// when a new contact's email or phone is taken.
pub(crate) fn chosen_contact(
    c: &Connection,
    said: Map<String, Value>,
    target: Option<i64>,
    person: &str,
    hook: &str,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    let a = answers_from(said);
    let Some(id) = target else {
        let by = Origin::of(hook);
        return Ok(
            match db::insert_contact(c, &new_contact(&a), None, "form", &by, now)? {
                Added::Yes(id) => Some(id),
                _ => None,
            },
        );
    };
    // Restoring is this person's click; nothing a stranger posts restores a contact.
    if archived(c, id)? {
        c.execute(
            "UPDATE contacts SET archived_at = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        db::activity(
            c,
            person,
            "restored contact",
            &format!("contact:{id}"),
            "",
            now,
        )?;
    }
    fill(c, id, &a, &[], hook, now)?;
    Ok(Some(id))
}

/// Records the consent ticked beside a number, on a contact that was just created with it.
#[allow(clippy::too_many_arguments)]
fn consent_given(
    c: &Connection,
    id: i64,
    typed: Option<&str>,
    from: &str,
    text: &str,
    actor: &str,
    at: i64,
    now: i64,
) -> rusqlite::Result<()> {
    let phone: Option<String> =
        c.query_row("SELECT phone FROM contacts WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
    if typed.is_none() || phone.as_deref() != typed {
        return Ok(());
    }
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    let note = format!(
        "{from}, {}: \u{201c}{text}\u{201d}",
        time::moment_label(at, &zone)
    );
    c.execute(
        "UPDATE contacts SET text_consent = 'yes', text_consent_note = ?1, text_consent_phone = phone,
           text_consent_at = ?2, updated_at = ?3 WHERE id = ?4",
        params![note, at, now, id],
    )?;
    db::activity(
        c,
        actor,
        "set text consent",
        &format!("contact:{id}"),
        &note,
        now,
    )
}

/// The wording beside the box on a booking page, and the one a new form starts with.
pub(crate) const CONSENT: &str = "I agree to receive text messages.";

/// The contact of someone who booked on a public page: found, created and filled exactly as a
/// form's sender is, so nothing a stranger types overwrites a contact or gives it an address.
/// Where a form would wait for a person, the booking goes to the contact its email (else its
/// phone) names. What was typed and the contact does not say is kept in a note. `page` is set
/// when the consent box was ticked, and names the page in the consent's note.
pub(crate) fn visitor_contact(
    c: &Connection,
    name: &str,
    email: &str,
    phone: &str,
    page: Option<&str>,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<i64> {
    let shown: Map<String, Value> = [("name", name), ("email", email), ("phone", phone)]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect();
    let mut a = answers_from(shown);
    // An odd email never matches or creates a contact by itself: only the phone does.
    let odd = std::mem::take(&mut a.odd_email);
    if odd {
        a.email = None;
    }
    let found = match match_contacts(c, &a)? {
        Match::New => None,
        Match::One(id) => {
            fill(c, id, &a, &[], by.actor, now)?;
            Some(id)
        }
        Match::Review(by_email, by_phone) => by_email.or(by_phone),
    };
    let id = match found {
        Some(id) => id,
        None => {
            let n = NewContact {
                first_name: a.first.clone(),
                last_name: a.last.clone(),
                email: a.email.clone(),
                phone: a.phone.clone(),
                company: String::new(),
            };
            let Added::Yes(id) = db::insert_contact(c, &n, None, "form", by, now)? else {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            };
            if let Some(page) = page {
                consent_given(c, id, a.phone.as_deref(), page, CONSENT, by.actor, now, now)?;
            }
            id
        }
    };
    let kept = db::contact(c, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let full = format!("{} {}", kept.first_name, kept.last_name);
    let differs: Vec<String> = [
        (
            "name",
            name,
            full.trim() != format!("{} {}", a.first, a.last).trim(),
        ),
        ("email", email, kept.email.as_deref() != Some(email)),
        ("phone", phone, kept.phone.as_deref() != Some(phone)),
    ]
    .into_iter()
    .filter(|(.., differs)| *differs)
    .map(|(what, typed, _)| format!("{what} {typed}"))
    .collect();
    if !differs.is_empty() {
        let note = format!("Booked online with the {}.", differs.join(", the "));
        db::add_note_in(c, id, &note, by.actor, now)?;
    }
    Ok(id)
}

/// A submission waiting for a person: form, form name, its two matches, answers, consent,
/// receipt time, and whether it is held by the hourly limit.
type Pending = (
    i64,
    String,
    Option<i64>,
    Option<i64>,
    String,
    Option<i64>,
    i64,
    bool,
);

pub enum Choice {
    Contact(i64),
    New,
    Ignore,
    /// A held answer: handle it now exactly as if it had just arrived.
    Release,
    /// An answer that already reached its contact: off Today.
    Done,
}

pub enum Resolved {
    Yes,
    /// Already handled, or gone.
    Gone,
    /// Not one of the choices this submission offers.
    Refused,
}

/// A person settles a submission on Today. Only the contacts it matched can receive it.
pub fn resolve(
    c: &Connection,
    id: i64,
    choice: Choice,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Resolved> {
    let tx = c.unchecked_transaction()?;
    if matches!(choice, Choice::Done) {
        let form: Option<i64> = tx
            .query_row(
                "UPDATE submissions SET resolved_by = ?1, resolved_at = ?2
                 WHERE id = ?3 AND outcome IN ('created', 'filled') AND resolved_at IS NULL
                 RETURNING form_id",
                params![actor, now, id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(form) = form else {
            return Ok(Resolved::Gone);
        };
        db::activity(
            &tx,
            actor,
            "marked a form answer done",
            &format!("form:{form}"),
            "",
            now,
        )?;
        tx.commit()?;
        return Ok(Resolved::Yes);
    }
    let row: Option<Pending> = tx
        .query_row(
            "SELECT s.form_id, f.name, s.email_match_id, s.phone_match_id, s.answers, s.consent_id, s.received_at, s.outcome
             FROM submissions s JOIN forms f ON f.id = s.form_id
             WHERE s.id = ?1 AND s.outcome IN ('needs_review', 'held')
               AND (s.outcome = 'needs_review' OR s.received_at > ?2)",
            params![id, now - HELD_FOR],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get::<_, String>(7)? == "held",
                ))
            },
        )
        .optional()?;
    let Some((form_id, form_name, email_match, phone_match, stored, consent_id, received_at, held)) =
        row
    else {
        return Ok(Resolved::Gone);
    };
    let target = match choice {
        Choice::Ignore => {
            tx.execute(
                "UPDATE submissions SET outcome = 'ignored', resolved_by = ?1, resolved_at = ?2 WHERE id = ?3",
                params![actor, now, id],
            )?;
            db::activity(
                &tx,
                actor,
                "ignored a form answer",
                &format!("form:{form_id}"),
                "",
                now,
            )?;
            tx.commit()?;
            return Ok(Resolved::Yes);
        }
        Choice::Release if held => None,
        Choice::Contact(cid) if !held && (Some(cid) == email_match || Some(cid) == phone_match) => {
            Some(cid)
        }
        Choice::New if !held && email_match.is_none() && phone_match.is_none() => None,
        _ => return Ok(Resolved::Refused),
    };
    let consent = match consent_id {
        Some(cid) => tx
            .query_row(
                "SELECT id, text FROM form_consents WHERE id = ?1",
                [cid],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?,
        None => None,
    };
    let shown = serde_json::from_str::<Value>(&stored)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let sub = Submission {
        id,
        form_id,
        form_name: &form_name,
        answers: answers_from(shown),
        consent,
        received_at,
    };
    if held {
        route(&tx, &sub, now)?;
        tx.execute(
            "UPDATE submissions SET resolved_by = ?1, resolved_at = ?2 WHERE id = ?3",
            params![actor, now, id],
        )?;
        db::activity(
            &tx,
            actor,
            "took a held form answer",
            &format!("form:{form_id}"),
            "",
            now,
        )?;
        tx.commit()?;
        return Ok(Resolved::Yes);
    }
    // Restoring is this person's click; nothing a stranger posts restores a contact.
    if let Some(cid) = target
        && archived(&tx, cid)?
    {
        tx.execute(
            "UPDATE contacts SET archived_at = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, cid],
        )?;
        db::activity(
            &tx,
            actor,
            "restored contact",
            &format!("contact:{cid}"),
            "",
            now,
        )?;
    }
    let Some((contact, _)) = apply_submission(&tx, &sub, target, now)? else {
        return Ok(Resolved::Refused);
    };
    tx.execute(
        "UPDATE submissions SET resolved_by = ?1, resolved_at = ?2 WHERE id = ?3",
        params![actor, now, id],
    )?;
    db::activity(
        &tx,
        actor,
        "chose this contact for a form answer",
        &format!("contact:{contact}"),
        &form_name,
        now,
    )?;
    tx.commit()?;
    Ok(Resolved::Yes)
}

/// "Ignore all": every held answer to this form is ignored, and Today stops saying that some
/// were dropped.
pub fn ignore_held(c: &Connection, form_id: i64, actor: &str, now: i64) -> rusqlite::Result<usize> {
    let tx = c.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE submissions SET outcome = 'ignored', resolved_by = ?1, resolved_at = ?2
         WHERE form_id = ?3 AND outcome = 'held' AND resolved_at IS NULL",
        params![actor, now, form_id],
    )?;
    tx.execute(
        "UPDATE submissions SET resolved_by = ?1, resolved_at = ?2
         WHERE form_id = ?3 AND outcome = 'limited' AND resolved_at IS NULL",
        params![actor, now, form_id],
    )?;
    db::activity(
        &tx,
        actor,
        "ignored held form answers",
        &format!("form:{form_id}"),
        &n.to_string(),
        now,
    )?;
    tx.commit()?;
    Ok(n)
}

pub struct Held {
    pub id: i64,
    pub answers: Map<String, Value>,
    pub received_at: i64,
}

pub struct HeldPage {
    pub form_name: String,
    pub rows: Vec<Held>,
    pub count: i64,
    pub next: Option<i64>,
}

fn object(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// One page of a form's held answers, newest first; `from` is the last id of the page before.
pub fn held_page(
    c: &Connection,
    form_id: i64,
    from: Option<i64>,
    now: i64,
) -> rusqlite::Result<Option<HeldPage>> {
    let Some(form_name) = c
        .query_row("SELECT name FROM forms WHERE id = ?1", [form_id], |r| {
            r.get(0)
        })
        .optional()?
    else {
        return Ok(None);
    };
    let count: i64 = c.query_row(
        "SELECT count(*) FROM submissions
         WHERE form_id = ?1 AND outcome = 'held' AND resolved_at IS NULL AND received_at > ?2",
        params![form_id, now - HELD_FOR],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached(
        "SELECT id, answers, received_at FROM submissions
         WHERE form_id = ?1 AND outcome = 'held' AND resolved_at IS NULL AND received_at > ?2 AND id < ?3
         ORDER BY id DESC LIMIT ?4",
    )?;
    let rows = st
        .query_map(
            params![
                form_id,
                now - HELD_FOR,
                from.unwrap_or(i64::MAX),
                TODAY_PAGE as i64 + 1
            ],
            |r| {
                Ok(Held {
                    id: r.get(0)?,
                    answers: object(&r.get::<_, String>(1)?),
                    received_at: r.get(2)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (rows, next) = page(rows, |h| h.id);
    Ok(Some(HeldPage {
        form_name,
        rows,
        count,
        next,
    }))
}

/// Form name, receipt time and answers as typed.
pub type Answered = (String, i64, Map<String, Value>);

/// What a contact sent through forms, newest first, as typed.
pub fn contact_answers(c: &Connection, contact: i64) -> rusqlite::Result<Vec<Answered>> {
    let mut st = c.prepare_cached(
        "SELECT f.name, s.received_at, s.answers FROM submissions s JOIN forms f ON f.id = s.form_id
         WHERE s.contact_id = ?1 ORDER BY s.id DESC LIMIT 5",
    )?;
    st.query_map([contact], |r| {
        Ok((r.get(0)?, r.get(1)?, object(&r.get::<_, String>(2)?)))
    })?
    .collect()
}

// ---- Replies ------------------------------------------------------------------------------

/// A reply a provider reported (H8 and H9 parse them from webhooks).
pub struct Reply<'a> {
    pub channel: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub in_reply_to: Option<&'a str>,
    /// An email's own `Message-ID` and `References`, unchecked.
    pub mail_id: Option<&'a str>,
    pub mail_refs: Option<&'a str>,
    /// An email a machine sent: an auto-reply, a list or bulk mail. Cx Agent answers none.
    pub automated: bool,
    /// An email a machine sent in answer: an out-of-office. It is not the contact writing back.
    pub auto_reply: bool,
    /// An email asking for no automatic answer: it gets a draft, never an auto-reply.
    pub no_auto: bool,
    pub at: i64,
    pub connection_id: Option<i64>,
    pub provider_id: Option<&'a str>,
    /// The sender was confirmed (see `Incoming::Reply`). Only then does a reply act.
    pub checked: bool,
}

fn address(channel: &str, raw: &str) -> Option<String> {
    let raw = clean(raw);
    if channel == "email" {
        let e = raw.to_lowercase();
        (valid_email(&e) && e.len() <= 254).then_some(e)
    } else {
        e164(&raw).ok().flatten()
    }
}

/// Stores a reply. It joins the contact it answers, or the contact with that address. A reply
/// from someone new never becomes a contact by itself: it waits on Today, so
/// spam starts no workflow and gets nothing back. Returns the contact, if any.
///
/// A text's stop or start word is applied at the time it happened. Only a confirmed reply acts:
/// it ends or moves on the contact's runs and may start "Contact replied" workflows. A stop word
/// is not a reply and acts on no workflow; a start word ("Yes") is a reply. Nor is a machine's
/// answer (an out-of-office) the contact writing back; it still waits on Needs reply.
pub fn receive_reply(c: &Connection, r: &Reply, now: i64) -> rusqlite::Result<Option<i64>> {
    let channel = if r.channel == "text" { "text" } else { "email" };
    let Some(from) = address(channel, r.from) else {
        return Ok(None);
    };
    let word = (channel == "text")
        .then(|| crate::texts::keyword(r.body))
        .flatten();
    let mut flag = match word {
        Some(crate::texts::Keyword::Stop) => Some("stop"),
        Some(crate::texts::Keyword::Start) => None,
        None if channel == "text" && crate::texts::asks_to_stop(r.body) => Some("asked_stop"),
        None => None,
    };
    if r.checked {
        match word {
            Some(crate::texts::Keyword::Stop) => opt_out(c, "text", &from, "keyword", r.at, now)?,
            Some(crate::texts::Keyword::Start) => {
                // "Yes", "Start" or "Unstop" is a reply like any other. For a number someone
                // consented for it is also recorded at its own time, so it reopens the number
                // when it came after a STOP, in whatever order the two arrive.
                let was_out = opted_out(c, "text", &from)?;
                opt_in(c, "text", &from, "keyword", r.at, now)?;
                if was_out && !opted_out(c, "text", &from)? {
                    flag = Some("start");
                }
            }
            None => {}
        }
    }
    // A thread header anyone in the thread can copy: it counts only when the sender is the
    // address that message went to (H7 review).
    let by_thread: Option<i64> = match r.in_reply_to.and_then(crate::email::our_id_in) {
        Some(our_id) => c
            .query_row(
                "SELECT contact_id FROM messages WHERE our_id = ?1 AND direction = 'out' AND to_addr = ?2",
                params![our_id, from],
                |row| row.get(0),
            )
            .optional()?
            .flatten(),
        None => None,
    };
    let contact = match by_thread {
        Some(id) => Some(id),
        None => contact_with(
            c,
            if channel == "email" { "email" } else { "phone" },
            Some(&from),
        )?,
    };
    // Only a stop word is not a reply: it needs nobody's answer and, from someone new, is not
    // even shown.
    let keyword = word == Some(crate::texts::Keyword::Stop);
    // What a reply to this email will name: only well-shaped ids are kept.
    let mail_id = r.mail_id.and_then(crate::email::mail_id);
    let mut refs = crate::email::mail_ids(r.mail_refs.unwrap_or(""));
    if refs.is_empty() {
        refs = crate::email::mail_ids(r.in_reply_to.unwrap_or(""));
    }
    let refs = mail_id.map(|_| crate::email::reference_line(refs));
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, subject, body, state, author, created_at,
           connection_id, provider_id, sender_checked, flag, handled_at, mail_id, mail_refs, automated, no_auto, auto_reply)
         VALUES (?1, ?2, 'in', ?3, ?4, ?5, ?6, ?7, 'provider', ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            contact,
            channel,
            from,
            cut(&clean(r.to), 320),
            cut(&clean(r.subject), 1000),
            cut(&clean_note(r.body), 60_000),
            if keyword && contact.is_none() {
                "discarded"
            } else {
                "received"
            },
            r.at,
            r.connection_id,
            r.provider_id.map(|p| cut(p, 300)),
            r.checked,
            flag,
            keyword.then_some(now),
            mail_id,
            refs,
            r.automated.then_some(1),
            r.no_auto.then_some(1),
            r.auto_reply.then_some(1)
        ],
    )?;
    if let Some(id) = contact {
        let first = clean(r.subject);
        db::activity(
            c,
            "provider",
            if channel == "email" {
                "replied by email"
            } else {
                "replied by text"
            },
            &format!("contact:{id}"),
            &first,
            now,
        )?;
        c.execute(
            "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        if r.checked && !keyword && !r.auto_reply {
            // Runs already waiting hear of the reply before it can start new ones.
            crate::engine::replied(c, id, r.at, now)?;
            let mut data = json!({ "channel": channel });
            let words = if channel == "text" && crate::texts::WORDLESS.contains(&r.body) {
                Vec::new()
            } else {
                crate::engine::words_in(c, &unquoted(r.body))?
            };
            if !words.is_empty() {
                data["words"] = words.into();
            }
            let event = db::event(
                c,
                "contact_replied",
                id,
                None,
                data.to_string(),
                &Origin::of("provider"),
                now,
            )?;
            // The provider's list brings in again what was answered in the time a restore undid.
            if let Some(at) = crate::engine::undone_since(c, r.at)?.filter(|at| r.at <= *at) {
                crate::engine::hold_undone(c, "event_id", event, at)?;
            }
        }
    }
    Ok(contact)
}

/// Adds the sender of an unknown reply as a contact, with every message they sent waiting on
/// Today. The source stays `inbound`, so "Contact added" workflows never start from it.
pub fn add_sender(
    c: &Connection,
    message: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    let tx = c.unchecked_transaction()?;
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT channel, from_addr, coalesce(from_name, '') FROM messages
             WHERE id = ?1 AND contact_id IS NULL AND direction = 'in' AND state = 'received'",
            [message],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((channel, from, name)) = row else {
        return Ok(None);
    };
    let column = if channel == "email" { "email" } else { "phone" };
    let id = match contact_with(&tx, column, Some(&from))? {
        Some(id) => id,
        None => {
            let (first, last) = name
                .split_once(char::is_whitespace)
                .unwrap_or((name.as_str(), ""));
            let n = NewContact {
                first_name: first.to_owned(),
                last_name: last.trim().to_owned(),
                email: (channel == "email").then(|| from.clone()),
                phone: (channel == "text").then(|| from.clone()),
                company: String::new(),
            };
            let owner = actor.strip_prefix("person:");
            match db::insert_contact(&tx, &n, owner, "inbound", &Origin::of(actor), now)? {
                Added::Yes(id) => id,
                _ => return Ok(None),
            }
        }
    };
    tx.execute(
        "UPDATE messages SET contact_id = ?1
         WHERE contact_id IS NULL AND direction = 'in' AND channel = ?2 AND from_addr = ?3",
        params![id, channel, from],
    )?;
    tx.commit()?;
    Ok(Some(id))
}

/// A person decides on a text that may mean stop: `stop` opts the number out at the time the
/// text arrived (so a later start word still wins), anything else keeps texting. Either way the
/// text leaves Today.
pub fn settle_ask(
    c: &Connection,
    message: i64,
    stop: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let row: Option<(String, i64, i64)> = tx
        .query_row(
            "SELECT from_addr, created_at, contact_id FROM messages
             WHERE id = ?1 AND flag = 'asked_stop' AND flag_done_at IS NULL AND contact_id IS NOT NULL",
            [message],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((from, at, contact)) = row else {
        return Ok(false);
    };
    // Decided here is read here: it leaves Replies too.
    tx.execute(
        "UPDATE messages SET flag_done_at = ?1, handled_at = coalesce(handled_at, ?1) WHERE id = ?2",
        params![now, message],
    )?;
    if stop {
        opt_out(&tx, "text", &from, "staff", at, now)?;
    }
    db::activity(
        &tx,
        actor,
        if stop {
            "stopped texts after a reply"
        } else {
            "kept texting after a reply"
        },
        &format!("contact:{contact}"),
        "",
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

/// Ignores every waiting reply from that sender. Nothing is sent back.
pub fn ignore_sender(
    c: &Connection,
    message: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT channel, from_addr FROM messages
             WHERE id = ?1 AND contact_id IS NULL AND direction = 'in' AND state = 'received'",
            [message],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((channel, from)) = row else {
        return Ok(false);
    };
    let n = tx.execute(
        "UPDATE messages SET state = 'discarded'
         WHERE contact_id IS NULL AND direction = 'in' AND state = 'received' AND channel = ?1 AND from_addr = ?2",
        params![channel, from],
    )?;
    db::activity(
        &tx,
        actor,
        "ignored replies",
        "messages",
        &n.to_string(),
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

// ---- Today --------------------------------------------------------------------------------

pub struct Look {
    pub id: i64,
    pub form_name: String,
    pub answers: Map<String, Value>,
    /// The contacts it matched: id, display name, archived.
    pub matches: Vec<(i64, String, bool)>,
    pub received_at: i64,
}

pub struct Unknown {
    pub id: i64,
    pub channel: String,
    pub from: String,
    /// What they call themselves; "" when their message carried no name.
    pub name: String,
    pub first_line: String,
    pub at: i64,
}

/// A form past its hourly limit: answers held, and how many were dropped past the ceiling.
pub struct Flood {
    pub form_id: i64,
    pub form_name: String,
    pub held: i64,
    pub dropped: i64,
}

/// A text that may mean "stop texting me", waiting for a person to decide.
pub struct Ask {
    pub id: i64,
    pub contact_id: i64,
    pub name: String,
    pub from: String,
    pub first_line: String,
    pub at: i64,
}

/// A form answer that became or filled a contact, until someone marks it done.
pub struct Fresh {
    pub id: i64,
    pub form_name: String,
    pub contact_id: i64,
    pub name: String,
    pub first_line: String,
    pub received_at: i64,
}

pub struct TodayInbox {
    pub hooks: crate::flowhook::Today,
    pub answers: Vec<Fresh>,
    pub answer_count: i64,
    pub answer_next: Option<i64>,
    pub asks: Vec<Ask>,
    pub ask_count: i64,
    pub floods: Vec<Flood>,
    pub looks: Vec<Look>,
    pub look_count: i64,
    pub look_next: Option<i64>,
    pub unknowns: Vec<Unknown>,
    pub unknown_count: i64,
    pub unknown_next: Option<i64>,
}

fn page<T>(mut rows: Vec<T>, id: impl Fn(&T) -> i64) -> (Vec<T>, Option<i64>) {
    let next = (rows.len() > TODAY_PAGE).then(|| {
        rows.truncate(TODAY_PAGE);
        id(&rows[TODAY_PAGE - 1])
    });
    (rows, next)
}

/// New form answers, form answers waiting for a person and replies from someone new, newest
/// first, one page each; each `_from` is the last id of the previous page.
pub fn today(
    c: &Connection,
    answers_from: Option<i64>,
    looks_from: Option<i64>,
    unknowns_from: Option<i64>,
    now: i64,
) -> rusqlite::Result<TodayInbox> {
    let mut st = c.prepare_cached(
        "SELECT f.id, f.name, sum(s.outcome = 'held'), sum(s.outcome = 'limited')
         FROM submissions s JOIN forms f ON f.id = s.form_id
         WHERE s.resolved_at IS NULL AND s.outcome IN ('held', 'limited') AND s.received_at > ?1
         GROUP BY f.id ORDER BY f.name, f.id",
    )?;
    let floods = st
        .query_map([now - HELD_FOR], |r| {
            Ok(Flood {
                form_id: r.get(0)?,
                form_name: r.get(1)?,
                held: r.get(2)?,
                dropped: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let look_count: i64 = c.query_row(
        "SELECT count(*) FROM submissions WHERE outcome = 'needs_review'",
        [],
        |r| r.get(0),
    )?;
    let name = |alias: &str, column: &str| {
        format!(
            "(SELECT coalesce(nullif(trim({alias}.first_name || ' ' || {alias}.last_name), ''), {alias}.email, {alias}.phone, '')
              FROM contacts {alias} WHERE {alias}.id = s.{column}),
             (SELECT {alias}.archived_at IS NOT NULL FROM contacts {alias} WHERE {alias}.id = s.{column})"
        )
    };
    let mut st = c.prepare_cached(&format!(
        "SELECT s.id, f.name, s.answers, s.email_match_id, {}, s.phone_match_id, {}, s.received_at
         FROM submissions s JOIN forms f ON f.id = s.form_id
         WHERE s.outcome = 'needs_review' AND s.id < ?1
         ORDER BY s.id DESC LIMIT ?2",
        name("ce", "email_match_id"),
        name("cp", "phone_match_id")
    ))?;
    let looks = st
        .query_map(
            params![looks_from.unwrap_or(i64::MAX), TODAY_PAGE as i64 + 1],
            |r| {
                let answers: String = r.get(2)?;
                let mut matches = Vec::new();
                for i in [3, 6] {
                    if let Some(id) = r.get::<_, Option<i64>>(i)?
                        && !matches.iter().any(|(m, _, _)| *m == id)
                    {
                        let name = r.get::<_, Option<String>>(i + 1)?.unwrap_or_default();
                        let gone = r.get::<_, Option<bool>>(i + 2)?.unwrap_or(false);
                        matches.push((id, name, gone));
                    }
                }
                Ok(Look {
                    id: r.get(0)?,
                    form_name: r.get(1)?,
                    answers: serde_json::from_str::<Value>(&answers)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default(),
                    matches,
                    received_at: r.get(9)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (looks, look_next) = page(looks, |l| l.id);
    let unknown_count: i64 = c.query_row(
        "SELECT count(*) FROM messages WHERE contact_id IS NULL AND direction = 'in' AND state = 'received'",
        [],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached(
        "SELECT id, channel, from_addr, CASE WHEN trim(body) != '' THEN substr(body, 1, 200) ELSE coalesce(subject, '') END, created_at,
                coalesce(from_name, '')
         FROM messages WHERE contact_id IS NULL AND direction = 'in' AND state = 'received' AND id < ?1
         ORDER BY id DESC LIMIT ?2",
    )?;
    let unknowns = st
        .query_map(
            params![unknowns_from.unwrap_or(i64::MAX), TODAY_PAGE as i64 + 1],
            |r| {
                let text: String = r.get(3)?;
                Ok(Unknown {
                    id: r.get(0)?,
                    channel: r.get(1)?,
                    from: r.get(2)?,
                    first_line: cut(
                        text.lines().find(|l| !l.trim().is_empty()).unwrap_or(""),
                        120,
                    ),
                    at: r.get(4)?,
                    name: r.get(5)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (unknowns, unknown_next) = page(unknowns, |u| u.id);
    let ask_count: i64 = c.query_row(
        "SELECT count(*) FROM messages WHERE flag = 'asked_stop' AND flag_done_at IS NULL AND contact_id IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached(
        "SELECT m.id, m.contact_id, coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.phone, ''),
                m.from_addr, substr(m.body, 1, 200), m.created_at
         FROM messages m JOIN contacts k ON k.id = m.contact_id
         WHERE m.flag = 'asked_stop' AND m.flag_done_at IS NULL ORDER BY m.id DESC LIMIT ?1",
    )?;
    let asks = st
        .query_map([TODAY_PAGE as i64], |r| {
            let text: String = r.get(4)?;
            Ok(Ask {
                id: r.get(0)?,
                contact_id: r.get(1)?,
                name: r.get(2)?,
                from: r.get(3)?,
                first_line: cut(text.lines().next().unwrap_or(""), 120),
                at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Forms first, so each is read through the index of unsettled answers, never the whole
    // table. A flood stays out: past the hourly limit answers are held, and said in one line.
    // shortcut: at most 30 days of answers are read and sorted; keep an index if that drags.
    const FRESH: &str = "FROM forms f CROSS JOIN submissions s ON s.form_id = f.id
         JOIN contacts k ON k.id = s.contact_id
         WHERE s.resolved_at IS NULL AND s.outcome IN ('created', 'filled')
           AND s.received_at > ?1 AND k.archived_at IS NULL";
    let answer_count: i64 =
        c.query_row(&format!("SELECT count(*) {FRESH}"), [now - HELD_FOR], |r| {
            r.get(0)
        })?;
    let mut st = c.prepare_cached(&format!(
        "SELECT s.id, f.name, k.id,
                coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, ''),
                s.answers, s.received_at
         {FRESH} AND s.id < ?2 ORDER BY s.id DESC LIMIT ?3"
    ))?;
    // Today opens with a few, so tasks stay in sight; 0 asks for all of them, a page at a time.
    let answer_page = match answers_from {
        None => FRESH_FIRST,
        Some(_) => TODAY_PAGE,
    };
    let answers = st
        .query_map(
            params![
                now - HELD_FOR,
                answers_from.filter(|from| *from > 0).unwrap_or(i64::MAX),
                answer_page as i64 + 1
            ],
            |r| {
                let stored: String = r.get(4)?;
                let shown = serde_json::from_str::<Map<String, Value>>(&stored).unwrap_or_default();
                let message = shown.get("message").and_then(Value::as_str).unwrap_or("");
                let said = message.lines().next().unwrap_or("");
                let said = match unread_phone(&shown) {
                    Some(typed) => {
                        format!("Check the phone, typed \u{201c}{typed}\u{201d}. {said}")
                    }
                    None => said.to_owned(),
                };
                Ok(Fresh {
                    id: r.get(0)?,
                    form_name: r.get(1)?,
                    contact_id: r.get(2)?,
                    name: r.get(3)?,
                    first_line: cut(said.trim(), 120),
                    received_at: r.get(5)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (answers, answer_next) = if answers_from.is_some() {
        page(answers, |a| a.id)
    } else {
        let mut first = answers;
        let more = (first.len() > FRESH_FIRST).then_some(0);
        first.truncate(FRESH_FIRST);
        (first, more)
    };
    Ok(TodayInbox {
        hooks: crate::flowhook::today(c, now)?,
        answers,
        answer_count,
        answer_next,
        asks,
        ask_count,
        floods,
        looks,
        look_count,
        look_next,
        unknowns,
        unknown_count,
        unknown_next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_answers_fit_the_column() {
        let form = Form {
            id: 1,
            key: String::new(),
            name: String::new(),
            fields: FIELDS
                .iter()
                .map(|f| ((*f).to_owned(), Value::from("optional")))
                .collect(),
            custom: (0..40)
                .map(|id| {
                    let field = Field {
                        id,
                        key: format!("f{id}"),
                        name: String::new(),
                        kind: "long".into(),
                        options: Vec::new(),
                        archived: false,
                    };
                    (field, false)
                })
                .collect(),
            consent: None,
            enabled: true,
        };
        // Four-byte characters and quotes are the worst cases for the stored JSON.
        for fill in ["\u{1F600}", "\"", "\\"] {
            let posted: BTreeMap<String, String> = FIELDS
                .iter()
                .map(|f| (*f).to_owned())
                .chain((0..40).map(|id| format!("field.f{id}")))
                .map(|f| (f, fill.repeat(10_000)))
                .collect();
            let a = answers(&form, &posted);
            let stored = Value::Object(a.shown).to_string();
            assert!(stored.len() <= ANSWERS_MAX, "{fill}: {}", stored.len());
        }
    }

    #[test]
    fn only_the_first_value_of_a_known_field_is_read() {
        let v = first_values(b"email=a%40x.co&email=b%40x.co&owner=me&tags=vip&consent=1");
        assert_eq!(v.get("email").unwrap(), "a@x.co");
        assert!(!v.contains_key("owner") && !v.contains_key("tags"));
    }
}
