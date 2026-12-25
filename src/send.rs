//! Sending email and texts. Every path (a person on a contact page, a
//! workflow step, a message a person approved on Today) ends in the one outbox, and only the
//! sender here calls a provider. Its checks run in the transaction that marks a message
//! `sending`, so nothing (approval included) gets around consent, an opt-out, a limit, sending
//! hours or the start-up catch-up.
//!
//! Never twice: the `sending` mark is committed before the provider call. A row still marked
//! after a crash is looked up with `find`; only `Found` counts as sent, anything else waits for
//! a person. None of the four providers takes an idempotency key for sends.

use crate::db::{self, DbError};
use crate::email::{self, EmailProvider, Found, ProviderError, SealKey};
use crate::texts::{self, OutText, TextProvider};
use crate::web::{clean, clean_note};
use crate::{AppState, alerts, booking_mail, calendar, design, groups, inbox, now_ms};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

const MINUTE: i64 = 60_000;
pub const DAY: i64 = 24 * 60 * MINUTE;
pub const MERGE_FIELDS: [&str; 7] = [
    "first_name",
    "last_name",
    "company",
    "owner_name",
    "business_name",
    "booking_time",
    "review_link",
];
/// What else a message to a customer may use. `booking_link` is their own booking's private link.
pub const CUSTOMER_FIELDS: [&str; 6] = [
    "full_name",
    "phone",
    "email",
    "booking_date",
    "booking_place",
    "booking_link",
];
/// What a customer reads when their booking has no page of its own to change it on.
const NO_BOOKING_LINK: &str = "reply to this message";
const REVIEW_LINK_MAX: usize = 300;
/// The longest email a step writes once its fields are filled in, in characters.
pub(crate) const BODY_MAX: usize = 50_000;

/// A business's review link: one https address with a host and no spaces or control characters.
pub fn review_link_ok(v: &str) -> bool {
    v.chars().count() <= REVIEW_LINK_MAX && !v.contains('#') && web_address(v)
}

/// An https address with a host, no spaces or control characters and nothing left to fill in.
pub fn web_address(v: &str) -> bool {
    let host = v
        .strip_prefix("https://")
        .and_then(|r| r.split(['/', '?', '#']).next());
    !v.contains(['{', '}'])
        && !v.chars().any(|c| c.is_whitespace() || c.is_control())
        && host.is_some_and(|h| h.contains('.') && !h.starts_with('.') && !h.contains('@'))
}
/// How many values a business saves in Settings, and the longest one.
pub const BUSINESS_VALUES: usize = 10;
const BUSINESS_VALUE_MAX: usize = 300;

/// The business's own saved values, such as a meeting link: name and value. An admin wrote them.
pub fn business_values(c: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    Ok(db::setting(c, "business_values")?
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default())
}

/// What is wrong with a list of business values, if anything, and which row it is in.
pub fn business_problem(values: &[(String, String)]) -> Option<(usize, &'static str)> {
    let name_ok = |n: &str| {
        (1..=30).contains(&n.len())
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    if values.len() > BUSINESS_VALUES {
        Some((BUSINESS_VALUES, "Saved values: keep 10 at most."))
    } else if let Some(i) = values.iter().position(|(n, _)| !name_ok(n)) {
        Some((
            i,
            "Saved values: name each with small letters, numbers or _, like meeting_link.",
        ))
    } else if let Some(i) =
        (0..values.len()).find(|&i| values[..i].iter().any(|(n, _)| *n == values[i].0))
    {
        Some((i, "Saved values: give each a name of its own."))
    } else {
        values
            .iter()
            .position(|(_, v)| {
                v.is_empty() || v.chars().count() > BUSINESS_VALUE_MAX || v.contains(['{', '}'])
            })
            .map(|i| {
                (
                    i,
                    "Saved values: give each a value of up to 300 characters, without { or }.",
                )
            })
    }
}
/// Messages one contact gets in a day, across both channels.
pub const PER_CONTACT_DAY: i64 = 3;
pub const DEFAULT_DAILY: i64 = 300;
pub const MAX_DAILY: i64 = 2_000;
pub const DEFAULT_TEXTS_DAILY: i64 = 100;
pub const MAX_TEXTS_DAILY: i64 = 500;
pub const CHANNELS: [&str; 2] = ["email", "text"];
/// Workflow messages strangers may set off that send by themselves in an hour, in the whole app;
/// more wait on Today.
pub const STRANGER_HOUR: i64 = 60;
/// How long a workflow's message is put off at a daily limit before a person decides.
const LIMIT_WAIT: i64 = 3 * DAY;
/// Messages held for another reason that forms may start waiting on Today in an hour, and
/// messages waiting there in all.
pub const FORM_WAITING_HOUR: i64 = 30;
pub const WAITING_MAX: i64 = 200;
pub const FLOOD_SKIP: &str = "Skipped: too many form follow-ups at once";
/// Minutes between tries after a temporary failure; then it fails.
const RETRY_MIN: [i64; 4] = [1, 5, 30, 120];
/// Messages one sender pass takes before it yields.
const PASS_MAX: usize = 20;
/// Due messages `take` looks at in one go.
const PAGE: usize = 50;

// ---- Merge fields ---------------------------------------------------------------------------

/// A link, an address or a host name: `://`, `www.`, `@`, or a dotted name such as
/// `evil.example`. Merge values that look like one are dropped whole.
pub fn looks_like_link(v: &str) -> bool {
    let lower = v.to_lowercase();
    if lower.contains("://") || lower.contains("www.") || lower.contains('@') {
        return true;
    }
    lower
        .split(|c: char| !(c.is_alphanumeric() || c == '.' || c == '-'))
        .any(dotted_host)
}

/// `name.tld`: something before a dot and at least two letters after the last one.
pub fn dotted_host(word: &str) -> bool {
    let word = word.trim_matches(|c: char| c == '.' || c == '-');
    match word.rsplit_once('.') {
        Some((before, tld)) => {
            !before.is_empty()
                && tld.chars().count() >= 2
                && tld.chars().all(|c| c.is_alphabetic())
                && before.chars().any(char::is_alphanumeric)
        }
        None => false,
    }
}

/// A value a stranger may have written, made safe to merge: no control characters or line
/// breaks, at most 60 characters, and nothing at all when it looks like a link.
pub fn merge_value(raw: &str) -> String {
    merge_upto(raw, 60)
}

/// `merge_value` for a value that may be longer.
pub(crate) fn merge_upto(raw: &str, max: usize) -> String {
    let v: String = clean(raw).chars().take(max).collect();
    if looks_like_link(&v) {
        String::new()
    } else {
        v
    }
}

/// One line: no control characters (so no line break reaches a header), spaces collapsed.
pub fn one_line(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !crate::web::invisible(*c))
        .collect::<String>()
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// The `{field}` names a template uses that are not merge fields.
pub fn unknown_fields(template: &str) -> bool {
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        match after.find('}') {
            Some(j) if !MERGE_FIELDS.contains(&&after[..j]) => return true,
            Some(j) => rest = &after[j + 1..],
            None => return false,
        }
    }
    false
}

/// One pass over the template: a merged value is never read again, so a name such as
/// `{last_name}.{company}` cannot pull two clean values together into a link.
pub fn render(template: &str, values: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    pieces(template, values, |_, text| out.push_str(text));
    out
}

/// The pieces of a template in order: its own words, and each value with its name.
pub fn pieces<'a>(
    template: &str,
    values: &'a [(&str, String)],
    mut piece: impl FnMut(Option<&'a str>, &str),
) {
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        piece(None, &rest[..i]);
        let after = &rest[i + 1..];
        match values
            .iter()
            .find(|(k, _)| after.strip_prefix(*k).is_some_and(|r| r.starts_with('}')))
        {
            Some((k, v)) => {
                piece(Some(*k), v);
                rest = &after[k.len() + 1..];
            }
            None => {
                piece(None, "{");
                rest = after;
            }
        }
    }
    piece(None, rest);
}

pub fn values_for(
    c: &Connection,
    contact: &db::Contact,
) -> rusqlite::Result<Vec<(&'static str, String)>> {
    let owner: Option<String> = match &contact.owner_email {
        Some(e) => c
            .query_row("SELECT name FROM staff WHERE email = ?1", [e], |r| r.get(0))
            .optional()?,
        None => None,
    };
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    Ok(vec![
        ("first_name", merge_value(&contact.first_name)),
        ("last_name", merge_value(&contact.last_name)),
        ("company", merge_value(&contact.company)),
        ("owner_name", merge_value(owner.as_deref().unwrap_or(""))),
        ("business_name", merge_value(&business)),
        // Filled by `step_message` for a run about a booking.
        ("booking_time", String::new()),
        // Set by a person in Settings and checked there, so it is not run through `merge_value`,
        // which drops anything that looks like a link.
        (
            "review_link",
            db::setting(c, "review_link")?
                .filter(|v| review_link_ok(v))
                .unwrap_or_default(),
        ),
    ])
}

// ---- Checks ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoConnection,
    NoAddress,
    OptedOut,
    NoConsent,
    /// A text from this number may mean stop, and no person has decided yet.
    AskedStop,
    DailyLimit,
    ContactLimit,
    /// The reply box named an address the contact no longer has. Never an outbox code.
    Changed,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::NoConnection => "no_connection",
            Refusal::NoAddress => "bad_address",
            Refusal::OptedOut => "opted_out",
            Refusal::NoConsent => "no_consent",
            Refusal::AskedStop => "asked_stop",
            Refusal::DailyLimit => "daily_limit",
            Refusal::ContactLimit => "contact_limit",
            Refusal::Changed => "changed",
        }
    }
}

/// Words for an error code, on Today and the contact page.
pub fn reason(channel: &str, code: &str) -> &'static str {
    let text = channel == "text";
    match code {
        "no_connection" if text => "Texts aren't connected",
        "no_connection" => "Email isn't connected",
        "bad_address" if text => "This number can't get texts",
        "bad_address" => "The email address can't be used",
        "opted_out" if text => "Opted out of texts",
        "opted_out" => "Unsubscribed from email",
        "no_consent" => "No consent to texts for this number",
        "asked_stop" => "May be asking you to stop texting",
        "address_changed" => "The contact's email address has changed since",
        "daily_limit" if text => "Today's text limit was reached",
        "daily_limit" => "Today's email limit was reached",
        "contact_limit" => "Already sent 3 messages today",
        "changed" if text => "The number changed since you opened this page",
        "changed" => "The address changed since you opened this page",
        "suppressed" => "Your provider won't send to this address",
        "opted_out_at_provider" => "Your provider says this number opted out",
        "bad_number" => "Your provider says this number can't get texts",
        "bounced" => "It bounced",
        "sender_not_ready" if text => "Your provider hasn't approved your number for texts",
        "sender_not_ready" => "Your provider hasn't approved the from address",
        "too_long" => "The text is too long",
        "bad_photo" => "Your provider couldn't use the photo",
        "bad_key" => "The provider key stopped working",
        _ => "Your provider couldn't send it",
    }
}

pub fn daily_limit(c: &Connection) -> rusqlite::Result<i64> {
    limit_of(c, "email")
}

/// The day's limit for a channel: what an admin set, else the default.
pub fn limit_of(c: &Connection, channel: &str) -> rusqlite::Result<i64> {
    let (key, max, default) = if channel == "text" {
        ("text_daily_limit", MAX_TEXTS_DAILY, DEFAULT_TEXTS_DAILY)
    } else {
        ("email_daily_limit", MAX_DAILY, DEFAULT_DAILY)
    };
    Ok(db::setting(c, key)?
        .and_then(|v| v.parse().ok())
        .filter(|n| (1..=max).contains(n))
        .unwrap_or(default))
}

/// Consent to texts recorded for exactly this number on this contact.
pub fn consented(c: &Connection, contact_id: i64, number: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM contacts WHERE id = ?1 AND text_consent = 'yes'
           AND text_consent_phone = ?2 AND phone = ?2 AND text_consent_at IS NOT NULL)",
        params![contact_id, number],
        |r| r.get(0),
    )
}

/// Whether a text from this number may mean stop, and no person has decided yet.
pub(crate) fn asked_stop(c: &Connection, number: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE flag = 'asked_stop' AND flag_done_at IS NULL
               AND contact_id IS NOT NULL AND direction = 'in' AND from_addr = ?1)",
        [number],
        |r| r.get(0),
    )
}

/// What stops this message going to this address now: the address, an opt-out, consent to
/// texts, a limit.
pub fn refusal(
    c: &Connection,
    channel: &str,
    contact_id: Option<i64>,
    address: &str,
    now: i64,
) -> rusqlite::Result<Option<Refusal>> {
    let text = channel == "text";
    let usable = if text {
        texts::textable(address)
    } else {
        crate::email_ui::plain_address(address)
    };
    if !usable {
        return Ok(Some(Refusal::NoAddress));
    }
    let out: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM opt_outs WHERE channel = ?1 AND address = ?2 AND state = 'out')",
        params![channel, address],
        |r| r.get(0),
    )?;
    if out {
        return Ok(Some(Refusal::OptedOut));
    }
    // No text goes to a number without consent recorded for it, whoever starts it.
    if text && !contact_id.map_or(Ok(false), |id| consented(c, id, address))? {
        return Ok(Some(Refusal::NoConsent));
    }
    if text && asked_stop(c, address)? {
        return Ok(Some(Refusal::AskedStop));
    }
    let today: i64 = c.query_row(
        "SELECT count(*) FROM messages WHERE sent_at > ?1 AND channel = ?2 AND direction = 'out'",
        params![now - DAY, channel],
        |r| r.get(0),
    )?;
    if today >= limit_of(c, channel)? {
        return Ok(Some(Refusal::DailyLimit));
    }
    if let Some(id) = contact_id {
        let theirs: i64 = c.query_row(
            "SELECT count(*) FROM messages WHERE sent_at > ?1 AND contact_id = ?2 AND direction = 'out'",
            params![now - DAY, id],
            |r| r.get(0),
        )?;
        if theirs >= PER_CONTACT_DAY {
            return Ok(Some(Refusal::ContactLimit));
        }
    }
    Ok(None)
}

/// A message a signed-in person typed: not a workflow's, an agent's or one approved on Today.
const TYPED: &str = "approved_by IS NULL AND coalesce(substr(author, 1, 7), '') = 'person:'";

/// Whether the contact has written on this channel since the last message to them there. A
/// message to them is one that went or may have, or a typed one still to go, never a group's,
/// which answers nobody; `own` is the message being asked about. A sender the provider didn't vouch for opens nothing, nor does a
/// machine's answer such as an out-of-office.
fn wrote_since(
    c: &Connection,
    channel: &str,
    contact_id: i64,
    own: Option<i64>,
) -> rusqlite::Result<bool> {
    // Newer both ways: stored after our message was written, and sent after it went. A reply held
    // while HighWest slept is stored late; a provider's clock can run ahead.
    c.query_row(
        &format!(
            "WITH ours AS (
               SELECT coalesce(max(id), 0) AS id, coalesce(max(coalesce(sent_at, created_at)), -1) AS at
               FROM messages WHERE contact_id = ?1 AND channel = ?2 AND direction = 'out' AND id IS NOT ?3
                 AND group_id IS NULL AND (sent_at IS NOT NULL OR state = 'queued' AND {TYPED}))
             SELECT EXISTS (SELECT 1 FROM messages m, ours WHERE m.contact_id = ?1 AND m.channel = ?2
               AND m.direction = 'in' AND m.state = 'received' AND m.sender_checked = 1
               AND m.auto_reply IS NULL AND m.id > ours.id AND m.created_at > ours.at)"
        ),
        params![contact_id, channel, own],
        |r| r.get(0),
    )
}

/// `refusal` for a message a signed-in person typed: the contact's daily limit lets one answer
/// through for each time they write. Everything else decides as it does for any message.
pub fn typed_refusal(
    c: &Connection,
    channel: &str,
    contact_id: i64,
    address: &str,
    own: Option<i64>,
    now: i64,
) -> rusqlite::Result<Option<Refusal>> {
    Ok(match refusal(c, channel, Some(contact_id), address, now)? {
        // The contact's limit is the last check, so passing it skips no other.
        Some(Refusal::ContactLimit) if wrote_since(c, channel, contact_id, own)? => None,
        r => r,
    })
}

/// `refusal` for a booking email: the customer is owed word of their own
/// booking, so the contact's daily limit doesn't stop it; it keeps the booking limits and the
/// day's. Naming no contact skips that one check, which for email is all a contact decides. A
/// visitor's also stop at three a day to one address (`booking_mail::visitor_over`).
pub fn booking_refusal(
    c: &Connection,
    address: &str,
    now: i64,
) -> rusqlite::Result<Option<Refusal>> {
    refusal(c, "email", None, address, now)
}

/// Sending hours as minutes of the day, start and end.
pub fn hours(c: &Connection) -> rusqlite::Result<(i32, i32)> {
    let raw = db::setting(c, "sending_hours")?.unwrap_or_default();
    Ok(parse_hours(&raw).unwrap_or((8 * 60, 20 * 60)))
}

pub fn parse_hours(raw: &str) -> Option<(i32, i32)> {
    let (a, b) = raw.split_once('-')?;
    let minutes = |s: &str| -> Option<i32> {
        let (h, m) = s.split_once(':')?;
        let (h, m) = (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?);
        (h.to_string().len() <= 2
            && (0..24).contains(&h)
            && (0..60).contains(&m)
            && m.to_string().len() <= 2)
            .then_some(h * 60 + m)
    };
    let (a, b) = (minutes(a)?, minutes(b)?);
    (a < b).then_some((a, b))
}

fn minute_of_day(now: i64, zone: &str) -> Option<i32> {
    let t = jiff::Timestamp::from_millisecond(now)
        .ok()?
        .in_tz(zone)
        .ok()?;
    Some(i32::from(t.hour()) * 60 + i32::from(t.minute()))
}

/// None when `now` is inside sending hours, else when they next open.
pub fn outside_hours(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    let (start, end) = hours(c)?;
    let Some(m) = minute_of_day(now, &zone) else {
        return Ok(None);
    };
    if (start..end).contains(&m) {
        return Ok(None);
    }
    let (h, m) = ((start / 60) as i8, (start % 60) as i8);
    // The hour a fall-back repeats opens again in its second round, not only the next day.
    let again = crate::time::last_time_today_ms(now, &zone, h, m).filter(|at| *at > now);
    Ok(crate::time::next_time_of_day_ms(now, &zone, h, m)
        .into_iter()
        .chain(again)
        .min()
        .or(Some(now + 60 * MINUTE)))
}

/// One token per address and channel, made once and reused; 128 random bits, never derived
/// from anything, so links in sent mail keep working after a move.
pub fn unsubscribe_token(
    c: &Connection,
    channel: &str,
    address: &str,
    now: i64,
) -> rusqlite::Result<String> {
    if let Some(t) = c
        .query_row(
            "SELECT token FROM unsubscribe_tokens WHERE channel = ?1 AND address = ?2",
            params![channel, address],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok(t);
    }
    let token = email::random_token();
    c.execute(
        "INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![token, channel, address, now],
    )?;
    Ok(token)
}

// ---- Queuing --------------------------------------------------------------------------------

pub(crate) fn insert(c: &Connection, m: &NewMessage, now: i64) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, connection_id, our_id, to_addr, subject, body, state,
           waiting_reason, author, run_id, node_id, created_at, due_at)
         VALUES (?1, ?13, 'out', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            m.contact_id,
            m.connection_id,
            email::random_token(),
            m.to,
            m.subject,
            m.body,
            m.state,
            m.reason,
            m.author,
            m.run_id,
            m.node_id,
            now,
            m.channel
        ],
    )?;
    Ok(c.last_insert_rowid())
}

pub(crate) struct NewMessage<'a> {
    pub channel: &'a str,
    pub contact_id: i64,
    pub connection_id: i64,
    pub to: &'a str,
    pub subject: Option<&'a str>,
    pub body: &'a str,
    pub state: &'a str,
    pub reason: Option<&'a str>,
    pub author: &'a str,
    pub run_id: Option<i64>,
    pub node_id: Option<&'a str>,
}

pub(crate) fn connection_id(c: &Connection, channel: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT id FROM connections WHERE channel = ?1 AND state != 'removed'",
        [channel],
        |r| r.get(0),
    )
    .optional()
}

/// What Cx Agent queues by itself: words answering the message `answers`, back to the address
/// it came from.
pub struct Agents<'a> {
    pub channel: &'a str,
    pub contact_id: i64,
    pub to: &'a str,
    pub subject: Option<&'a str>,
    pub body: &'a str,
    pub answers: i64,
    /// The turn's own name. The column is unique, so one turn can never make two messages.
    pub our_id: &'a str,
}

/// An agent's message with no person: every check in `refusal`, none of them eased.
pub fn queue_agent(c: &Connection, m: &Agents, now: i64) -> rusqlite::Result<Result<i64, Refusal>> {
    let tx = db::unit(c)?;
    let Some(conn) = connection_id(&tx, m.channel)? else {
        return Ok(Err(Refusal::NoConnection));
    };
    let Some(contact) = db::contact(&tx, m.contact_id)?.filter(|k| k.archived_at.is_none()) else {
        return Ok(Err(Refusal::NoAddress));
    };
    let theirs = if m.channel == "text" {
        contact.phone
    } else {
        contact.email
    };
    if theirs.as_deref() != Some(m.to) {
        return Ok(Err(Refusal::Changed));
    }
    if let Some(r) = refusal(&tx, m.channel, Some(m.contact_id), m.to, now)? {
        return Ok(Err(r));
    }
    let id = insert(
        &tx,
        &NewMessage {
            channel: m.channel,
            contact_id: m.contact_id,
            connection_id: conn,
            to: m.to,
            subject: m.subject,
            body: m.body,
            state: "queued",
            reason: None,
            author: crate::cx::ACTOR,
            run_id: None,
            node_id: None,
        },
        now,
    )?;
    tx.execute(
        "UPDATE messages SET our_id = ?1, answers = ?2 WHERE id = ?3",
        params![m.our_id, m.answers, id],
    )?;
    tx.commit()?;
    Ok(Ok(id))
}

/// Whether a person could write to this contact on a channel now, by the checks queueing makes.
pub enum Reach {
    NotConnected,
    NoAddress,
    Refused(Refusal),
    /// A daily limit, said with when it lifts.
    Limited(String),
    Ready(String),
}

pub fn reach(
    c: &Connection,
    channel: &str,
    contact: &db::Contact,
    now: i64,
) -> rusqlite::Result<Reach> {
    if connection_id(c, channel)?.is_none() {
        return Ok(Reach::NotConnected);
    }
    let to = if channel == "text" {
        &contact.phone
    } else {
        &contact.email
    };
    let Some(to) = to else {
        return Ok(Reach::NoAddress);
    };
    Ok(
        match typed_refusal(c, channel, contact.id, to, None, now)? {
            Some(r @ (Refusal::DailyLimit | Refusal::ContactLimit)) => {
                // A person owed an answer waits only for the app's own limit.
                let owed = wrote_since(c, channel, contact.id, None)?;
                let at = lifts_at(c, channel, contact.id, owed, now)?;
                let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
                Reach::Limited(format!(
                    "{}. You can {} again from {}.",
                    reason(channel, r.code()),
                    if channel == "text" { "text" } else { "email" },
                    crate::time::moment_label(at, &zone)
                ))
            }
            Some(r) => Reach::Refused(r),
            None => Reach::Ready(to.clone()),
        },
    )
}

/// A limit on the contact closes both ways until the same minute: the two notes then differ only
/// by their verb, and are said once, naming neither.
pub fn said_once(email: &str, text: &str) -> Option<String> {
    let either = email.replace(" You can email again ", " You can send again ");
    (either == text.replace(" You can text again ", " You can send again ")).then_some(either)
}

/// The first whole minute at which neither daily limit stops this contact on this channel:
/// each counts what was sent in the 24 hours before. The contact's own is passed over for an
/// `owed` answer.
pub(crate) fn lifts_at(
    c: &Connection,
    channel: &str,
    contact_id: i64,
    owed: bool,
    now: i64,
) -> rusqlite::Result<i64> {
    // The send that has to age out is the limit-th newest.
    let theirs: Option<i64> = if owed {
        None
    } else {
        c.query_row(
            "SELECT sent_at FROM messages WHERE sent_at > ?1 AND contact_id = ?2 AND direction = 'out'
             ORDER BY sent_at DESC LIMIT 1 OFFSET ?3",
            params![now - DAY, contact_id, PER_CONTACT_DAY - 1],
            |r| r.get(0),
        )
        .optional()?
    };
    let all: Option<i64> = c
        .query_row(
            "SELECT sent_at FROM messages WHERE sent_at > ?1 AND channel = ?2 AND direction = 'out'
             ORDER BY sent_at DESC LIMIT 1 OFFSET ?3",
            params![now - DAY, channel, limit_of(c, channel)? - 1],
            |r| r.get(0),
        )
        .optional()?;
    let at = theirs.max(all).map_or(now, |sent| sent + DAY);
    Ok((at + 59_999).div_euclid(60_000) * 60_000)
}

/// What the page a person wrote on was showing.
#[derive(Default)]
pub struct Shown {
    /// The contact's newest message then. The same words from the same person queued since are
    /// this send again (a second click, Back, another tab), whatever happened to the process.
    pub after: Option<i64>,
    /// The newest message in then: the reply settles that one and those before it, none later.
    pub through: i64,
    /// The address the reply box named; a contact page's box names none.
    pub to: Option<String>,
    /// The email the reply box answers.
    pub answers: Option<i64>,
}

/// A person's own message from a contact page or a conversation: checked now, then queued. It
/// goes once this start has caught up; sending hours are for workflows, not people. `subject` is
/// for email.
#[allow(clippy::too_many_arguments)]
pub fn queue_person(
    c: &Connection,
    channel: &str,
    contact_id: i64,
    subject: Option<&str>,
    body: &str,
    actor: &str,
    shown: &Shown,
    now: i64,
) -> rusqlite::Result<Result<i64, Refusal>> {
    let tx = db::unit(c)?;
    if let Some(after) = shown.after {
        let again: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE contact_id = ?1 AND id > ?2 AND direction = 'out' AND author = ?3
                   AND channel = ?4 AND coalesce(subject, '') = ?5 AND body = ?6 AND state != 'discarded' ORDER BY id LIMIT 1",
                params![contact_id, after, actor, channel, subject.unwrap_or(""), body],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = again {
            return Ok(Ok(id));
        }
    }
    let Some(conn) = connection_id(&tx, channel)? else {
        return Ok(Err(Refusal::NoConnection));
    };
    let Some(contact) = db::contact(&tx, contact_id)?.filter(|k| k.archived_at.is_none()) else {
        return Ok(Err(Refusal::NoAddress));
    };
    let to = if channel == "text" {
        contact.phone
    } else {
        contact.email
    };
    let Some(to) = to else {
        return Ok(Err(Refusal::NoAddress));
    };
    if shown.to.as_ref().is_some_and(|seen| *seen != to) {
        return Ok(Err(Refusal::Changed));
    }
    // Only a person's own words get past the contact's limit, never an agent's.
    let stops = if actor.starts_with("person:") {
        typed_refusal(&tx, channel, contact_id, &to, None, now)?
    } else {
        refusal(&tx, channel, Some(contact_id), &to, now)?
    };
    if let Some(r) = stops {
        return Ok(Err(r));
    }
    let id = insert(
        &tx,
        &NewMessage {
            channel,
            contact_id,
            connection_id: conn,
            to: &to,
            subject,
            body,
            state: "queued",
            reason: None,
            author: actor,
            run_id: None,
            node_id: None,
        },
        now,
    )?;
    if let Some(answered) = shown.answers {
        tx.execute(
            "UPDATE messages SET answers = ?1 WHERE id = ?2",
            params![answered, id],
        )?;
    }
    let email = actor.strip_prefix("person:").unwrap_or(actor);
    db::settle_through(&tx, contact_id, email, shown.through, now)?;
    tx.commit()?;
    Ok(Ok(id))
}

pub enum StepOutcome {
    Skipped(&'static str),
    Queued,
    Waiting,
}

/// A message's words with the contact's values filled in.
pub(crate) struct Written {
    /// Empty for a text.
    pub subject: String,
    pub body: String,
    pub design: Option<design::Email>,
}

/// Writes a message for one contact from a step's templates, or says why it can't be written.
/// `values` are the contact's and the booking's; the custom fields and saved values join here.
pub(crate) fn write_out(
    c: &Connection,
    text: bool,
    n: &Value,
    contact: &db::Contact,
    values: Vec<(&str, String)>,
) -> rusqlite::Result<Result<Written, &'static str>> {
    let designed = !text && design::is(n);
    let templates: &[&str] = if designed {
        &["subject", "body", "preview"]
    } else {
        &["subject", "body"]
    };
    let uses_link = templates
        .iter()
        .any(|k| n[*k].as_str().is_some_and(|t| t.contains("{review_link}")));
    if uses_link
        && values
            .iter()
            .any(|v| v.0 == "review_link" && v.1.is_empty())
    {
        return Ok(Err("No review link in Settings"));
    }
    let fields = crate::fields::merged(c, contact.id)?;
    let mut values: Vec<(&str, String)> = values;
    values.extend(fields.iter().map(|(k, v)| (k.as_str(), v.clone())));
    // Taken out of Settings since: its braces are not for a customer to read.
    let gone = templates.iter().any(|k| {
        let names = fields.iter().map(|(name, _)| name.as_str());
        crate::webstep::filled(n[*k].as_str().unwrap_or(""), names).contains("{business.")
    });
    if gone {
        return Ok(Err("A business value isn't in Settings"));
    }
    let subject = one_line(&render(n["subject"].as_str().unwrap_or(""), &values), 200);
    let laid_out = if designed {
        // Its saved values come apart from its words (`webstep::with_values`), and last: one that a
        // webhook saves as `review_link` must not say where a link goes.
        let saved = n["saved"].as_object().into_iter().flatten();
        let values: Vec<(&str, String)> = values
            .iter()
            .cloned()
            .chain(saved.map(|(k, v)| (k.as_str(), v.as_str().unwrap_or("").to_owned())))
            .collect();
        let of = |k: &str| n[k].as_str().unwrap_or("");
        match design::write(of("body"), of("preview"), &values, design::look(c)?) {
            Ok(email) => Some(email),
            Err(why) => return Ok(Err(why)),
        }
    } else {
        None
    };
    let body = match &laid_out {
        Some(email) => email.text(None),
        None => clean_note(&render(n["body"].as_str().unwrap_or(""), &values)),
    };
    // Long fields, or one named over and over, can outgrow what a message holds.
    if !text && body.chars().count() > BODY_MAX {
        return Ok(Err("Email is too long"));
    }
    if let Some(email) = &laid_out
        && email.too_big(&db::setting(c, booking_mail::ORIGIN)?.unwrap_or_default())
    {
        return Ok(Err("Email is too big for an inbox to show"));
    }
    if text && texts::segments(&body).1 > texts::MAX_SEGMENTS {
        return Ok(Err("Text is too long"));
    }
    Ok(Ok(Written {
        subject,
        body,
        design: laid_out,
    }))
}

/// Keeps a designed email's look with its message, for the sender to make the HTML from.
pub(crate) fn keep_design(c: &Connection, id: i64, email: &design::Email) -> rusqlite::Result<()> {
    let kept = serde_json::to_string(email).expect("a designed email is plain values");
    c.execute(
        "UPDATE messages SET design = ?1 WHERE id = ?2",
        params![kept, id],
    )?;
    Ok(())
}

/// The workflow's "Send email" and "Send text" steps. An admin published the workflow and has it
/// on, so its message is queued to send by itself. It waits for a person on Today when an agent
/// or an import is behind the run, when it is more than a day late or from before a restore, when
/// nobody has checked the address, and past `STRANGER_HOUR`. A text with no consent for the
/// number is skipped at once.
#[allow(clippy::too_many_arguments)]
pub fn step_message(
    c: &Connection,
    channel: &str,
    run_id: i64,
    workflow_id: i64,
    cause: &str,
    due_at: i64,
    node_id: &str,
    n: &Value,
    contact: &db::Contact,
    now: i64,
) -> rusqlite::Result<StepOutcome> {
    let text = channel == "text";
    // The booking a run is about: the address typed on it, its time, and the zone it was picked in.
    #[allow(clippy::type_complexity)]
    let booked: Option<(Option<String>, i64, Option<String>, String, bool)> = c
        .query_row(
            "SELECT b.email, b.start_at, b.visitor_zone, coalesce(t.place, ''),
                    b.token IS NOT NULL AND b.contact_id = r.contact_id
             FROM runs r JOIN bookings b ON b.id = r.booking_id
             LEFT JOIN booking_types t ON t.id = b.type_id WHERE r.id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    // An email about a booking goes to the address typed on it. A text goes to the contact's
    // number, which is where consent is held.
    let typed = booked.as_ref().and_then(|b| b.0.as_ref());
    let to = if text {
        contact.phone.as_ref()
    } else {
        typed.or(contact.email.as_ref())
    };
    let Some(to) = to else {
        return Ok(StepOutcome::Skipped(if text {
            "No phone number"
        } else {
            "No email address"
        }));
    };
    if text && !texts::textable(to) {
        return Ok(StepOutcome::Skipped("This number can't get texts"));
    }
    let out: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM opt_outs WHERE channel = ?1 AND address = ?2 AND state = 'out')",
        params![channel, to],
        |r| r.get(0),
    )?;
    if out {
        return Ok(StepOutcome::Skipped("Opted out"));
    }
    if text && !consented(c, contact.id, to)? {
        return Ok(StepOutcome::Skipped("No consent to texts"));
    }
    let Some(conn) = connection_id(c, channel)? else {
        return Ok(StepOutcome::Skipped(if text {
            "Texts aren't connected"
        } else {
            "Email isn't connected"
        }));
    };
    // An address only an agent has written: even a person's workflow waits for someone to look.
    let agent_address: bool = !text
        && contact.email.as_ref() == Some(to)
        && c.query_row(
            "SELECT email_from_agent FROM contacts WHERE id = ?1",
            [contact.id],
            |r| r.get(0),
        )?;
    // An address a visitor typed on a booking that the contact doesn't hold: a stranger may have
    // typed someone's phone and their own address, so a person looks first whoever caused it.
    let typed_only = !text && contact.email.as_ref() != Some(to);
    let late = now - due_at > DAY;
    let restored = db::setting(c, crate::engine::RESTORED_AT)?
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|at| due_at <= at);
    let (held, public): (bool, bool) = c.query_row(
        "SELECT r.held IS 1, EXISTS (SELECT 1 FROM bookings b WHERE b.id = r.booking_id AND b.source = 'public')
         FROM runs r WHERE r.id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let reason = match cause {
        _ if late => Some("late"),
        _ if restored => Some("restore"),
        "person" if agent_address => Some("agent"),
        "person" => None,
        "agent" => Some("agent"),
        "form" => Some("form"),
        // Any other cause that waits does so under a plain "Waiting for you".
        _ => None,
    };
    let looked_at = late || restored || held || cause == "agent" || agent_address || typed_only;
    // The end of a visitor's booking comes from the schedule.
    let stranger = matches!(cause, "form" | "inbound") || cause == "system" && public;
    let over = !looked_at
        && stranger
        && c.query_row(
            "SELECT count(*) FROM messages WHERE by_stranger = 1 AND created_at > ?1",
            [now - 60 * MINUTE],
            |r| r.get::<_, i64>(0),
        )? >= STRANGER_HOUR;
    let waits = looked_at || over;
    // Every cause but a person or an agent counts toward the burst bound.
    if waits && !matches!(cause, "person" | "agent") {
        // A burst of form posts, or an import, cannot pile up messages for a person to wade through.
        let (hour, all): (i64, i64) = c.query_row(
            "SELECT count(*) FILTER (WHERE (m.waiting_reason = 'form' OR EXISTS (
               SELECT 1 FROM runs r JOIN events e ON e.id = r.event_id
               WHERE r.id = m.run_id AND e.actor LIKE 'import:%'
             )) AND m.created_at > ?1), count(*)
             FROM messages m WHERE m.state = 'waiting'",
            [now - 60 * MINUTE],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // One past the hour's own sends waits however many do, up to the bound on all.
        if !over && hour >= FORM_WAITING_HOUR || all >= WAITING_MAX {
            return Ok(StepOutcome::Skipped(FLOOD_SKIP));
        }
    }
    let mut values: Vec<(&str, String)> = values_for(c, contact)?;
    let [mut date, mut place, mut link] = <[String; 3]>::default();
    if let Some((_, start, zone, at, has_link)) = &booked {
        let zone = booking_mail::zone_of(c, zone.as_deref())?;
        let when = calendar::moment(*start, &zone);
        for value in values.iter_mut().filter(|v| v.0 == "booking_time") {
            value.1.clone_from(&when);
        }
        date = calendar::zoned(*start, &zone)
            .strftime("%a %-d %b %Y")
            .to_string();
        // An admin's own words, so a place may be a link.
        place = one_line(at, 200);
        // The link itself is written only into what goes out (`take`), never kept.
        link = if *has_link {
            booking_mail::MANAGE
        } else {
            NO_BOOKING_LINK
        }
        .to_owned();
    }
    let [name, phone, email] = alerts::who(contact);
    values.extend(
        CUSTOMER_FIELDS
            .into_iter()
            .zip([name, phone, email, date, place, link]),
    );
    let Written {
        subject,
        body,
        design: laid_out,
    } = match write_out(c, text, n, contact, values)? {
        Ok(written) => written,
        Err(why) => return Ok(StepOutcome::Skipped(why)),
    };
    let author = format!("workflow:{workflow_id}");
    let id = insert(
        c,
        &NewMessage {
            channel,
            contact_id: contact.id,
            connection_id: conn,
            to,
            subject: (!text).then_some(subject.as_str()),
            body: &body,
            state: if waits { "waiting" } else { "queued" },
            reason: reason.filter(|_| waits),
            author: &author,
            run_id: Some(run_id),
            node_id: Some(node_id),
        },
        now,
    )?;
    if let Some(email) = &laid_out {
        keep_design(c, id, email)?;
    }
    if stranger && !waits {
        c.execute("UPDATE messages SET by_stranger = 1 WHERE id = ?1", [id])?;
    }
    Ok(if waits {
        StepOutcome::Waiting
    } else {
        StepOutcome::Queued
    })
}

pub enum Settled {
    Yes,
    Gone,
    /// The words or the contact's address changed after the page showed them; nothing was done.
    Changed,
}

pub(crate) fn digest(parts: &[&str]) -> String {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    for part in parts {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    h.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The pieces `Waiting::seen` is made of: recipient address, contact name, subject, words,
/// why it waits and who wrote it, and consent to texts.
pub const SHOWN: usize = 6;

/// A message waiting for a person exactly as every approval page shows it, going to the
/// contact's address today, not the one it had when the message was made.
pub struct Waiting {
    pub id: i64,
    pub state: String,
    pub run_id: Option<i64>,
    pub node_id: Option<String>,
    pub channel: String,
    pub contact_id: i64,
    pub name: String,
    /// Empty when the contact no longer has an address on this channel.
    pub to: String,
    pub subject: String,
    pub body: String,
    /// Why it waits and who wrote or caused it, in the page's words.
    pub why: String,
    /// It has a look beside its words.
    pub designed: bool,
    /// The state of exactly the shown number, repeated beside it.
    pub text_out: bool,
    pub text_consented: bool,
    pub text_consent_note: String,
}

impl Waiting {
    /// A digest of everything an approval page shows. The page sends it back with Send, and
    /// Send refuses when any of it differs. One digest a piece, so Look again can mark which.
    pub fn seen(&self) -> String {
        let (length, consent) = if self.channel == "text" {
            (
                texts::length_words(&self.body),
                crate::outbox_ui::text_consent_words(
                    self.text_out,
                    self.text_consented,
                    &self.text_consent_note,
                ),
            )
        } else {
            Default::default()
        };
        let pieces: [String; SHOWN] = [
            digest(&[&self.channel, &self.to]),
            digest(&[&self.name]),
            digest(&[&self.subject]),
            digest(&[&self.body, &length]),
            digest(&[&self.why]),
            digest(&[&consent]),
        ];
        pieces.join(".")
    }

    /// Which pieces differ from the page `seen` came from; none when it names no page.
    pub fn changed(&self, seen: &str) -> [bool; SHOWN] {
        let old: Vec<&str> = seen.split('.').collect();
        let now = self.seen();
        let mut changed = [false; SHOWN];
        if old.len() == SHOWN {
            for (i, (a, b)) in old.iter().zip(now.split('.')).enumerate() {
                changed[i] = *a != b;
            }
        }
        changed
    }
}

/// Waiting messages with an id above `after` and at most `upto`, oldest first.
pub fn waiting_list(
    c: &Connection,
    after: i64,
    upto: i64,
    limit: usize,
) -> rusqlite::Result<Vec<Waiting>> {
    let staff = db::names_list(c)?;
    let mut st = c.prepare_cached(
        "SELECT m.id, m.state, m.run_id, m.node_id, m.channel, m.contact_id,
                coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, ''),
                coalesce(CASE WHEN m.channel = 'text' THEN k.phone ELSE coalesce(
                  (SELECT b.email FROM bookings b WHERE b.id = coalesce(m.booking_id, r.booking_id)),
                  k.email) END, ''),
                coalesce(m.subject, ''), m.body, m.waiting_reason, e.actor, m.author,
                m.created_at <= coalesce((SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'restored_at'), -1),
                EXISTS (SELECT 1 FROM opt_outs o WHERE o.channel = 'text' AND o.address = k.phone AND o.state = 'out'),
                (k.text_consent = 'yes' AND k.text_consent_phone = k.phone AND k.phone IS NOT NULL AND k.text_consent_at IS NOT NULL),
                coalesce(k.text_consent_note, ''),
                EXISTS (SELECT 1 FROM messages o WHERE o.contact_id = m.contact_id AND o.id > m.id
                  AND o.direction = 'out' AND o.state IN ('queued', 'sending', 'sent', 'delivered', 'unconfirmed')
                  AND (o.approved_by IS NULL AND substr(o.author, 1, 7) = 'person:' OR substr(o.approved_by, 1, 7) = 'person:')),
                m.design IS NOT NULL, w.paused_at IS NOT NULL
         FROM messages m JOIN contacts k ON k.id = m.contact_id
         LEFT JOIN runs r ON r.id = m.run_id LEFT JOIN events e ON e.id = r.event_id
         LEFT JOIN workflows w ON w.id = r.workflow_id
         WHERE m.direction = 'out' AND m.state IN ('waiting', 'unconfirmed') AND m.id > ?1 AND m.id <= ?2
         ORDER BY m.id LIMIT ?3",
    )?;
    st.query_map(params![after, upto, limit as i64], |r| {
        let state: String = r.get(1)?;
        let (reason, actor, author): (Option<String>, Option<String>, Option<String>) =
            (r.get(10)?, r.get(11)?, r.get(12)?);
        let mut why = crate::outbox_ui::reason_words(
            &crate::outbox_ui::Cause {
                unconfirmed: state == "unconfirmed",
                reason: reason.as_deref(),
                actor: actor.as_deref(),
                author: author.as_deref(),
                before_restore: r.get(13)?,
            },
            &staff,
        );
        // Sending it as well would answer twice. In `seen`, so a page from before the reply refuses.
        if r.get(17)? {
            why += " · Answered since";
        }
        if r.get(19)? {
            why += " · Goes when its workflow resumes";
        }
        Ok(Waiting {
            id: r.get(0)?,
            state,
            run_id: r.get(2)?,
            node_id: r.get(3)?,
            channel: r.get(4)?,
            contact_id: r.get(5)?,
            name: r.get(6)?,
            to: r.get(7)?,
            subject: r.get(8)?,
            body: r.get(9)?,
            why,
            text_out: r.get(14)?,
            text_consented: r.get(15)?,
            text_consent_note: r.get(16)?,
            designed: r.get(18)?,
        })
    })?
    .collect()
}

pub fn waiting(c: &Connection, id: i64) -> rusqlite::Result<Option<Waiting>> {
    Ok(waiting_list(c, id.saturating_sub(1), id, 1)?.pop())
}

fn noun(channel: &str) -> &'static str {
    if channel == "text" {
        "a text"
    } else {
        "an email"
    }
}

/// A person sends a message that was waiting (possibly edited), exactly as the page showed it:
/// `seen` is the digest of that page, and anything shown that changed since refuses. It is
/// queued, never sent here: the sender's checks still apply. "Send again" on an unconfirmed
/// message takes a new id, so `find` can tell the two tries apart. The message keeps who wrote
/// it and why it waited; an earlier try still counts toward the daily limits.
pub fn approve(
    c: &Connection,
    id: i64,
    seen: &str,
    edited: Option<(&str, &str)>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Settled> {
    let tx = c.unchecked_transaction()?;
    let Some(w) = waiting(&tx, id)? else {
        return Ok(Settled::Gone);
    };
    if w.seen() != seen {
        return Ok(Settled::Changed);
    }
    if w.to.is_empty() {
        // The contact no longer has an address on this channel: nothing to send it to.
        tx.execute(
            "UPDATE messages SET state = 'failed', error_code = 'bad_address', status_at = ?2 WHERE id = ?1",
            [id, now],
        )?;
        if let (Some(run), Some(node)) = (w.run_id, &w.node_id) {
            crate::engine::release(
                &tx,
                run,
                node,
                "skipped",
                reason(&w.channel, "bad_address"),
                now,
            )?;
        }
        tx.commit()?;
        return Ok(Settled::Yes);
    }
    let text = w.channel == "text";
    if let Some((subject, body)) = edited
        && (body != w.body || (!text && subject != w.subject))
    {
        // The words as they were before the first edit stay readable. Changed words go plain: the
        // design holds the old ones.
        tx.execute(
            "UPDATE messages SET
               original_subject = CASE WHEN original_body IS NULL THEN subject ELSE original_subject END,
               original_body = coalesce(original_body, body),
               edited_by = ?4, edited_at = ?5,
               design = CASE WHEN body = ?2 THEN design END,
               subject = CASE WHEN channel = 'text' THEN NULL ELSE ?1 END, body = ?2
             WHERE id = ?3",
            params![subject, body, id, actor, now],
        )?;
        db::activity(
            &tx,
            actor,
            &format!("edited {}", noun(&w.channel)),
            &format!("message:{id}"),
            "",
            now,
        )?;
    }
    // A try the provider may have taken keeps counting toward the limits: the next try
    // overwrites `sent_at`, so the earlier one is left behind as a row no screen shows.
    tx.execute(
        "INSERT INTO messages (contact_id, channel, direction, connection_id, to_addr, body, state, created_at, sent_at)
         SELECT contact_id, channel, direction, connection_id, to_addr, '', 'discarded', created_at, sent_at
         FROM messages WHERE id = ?1 AND sent_at IS NOT NULL",
        [id],
    )?;
    // The person saw this address and sent to it.
    tx.execute(
        "UPDATE contacts SET email_from_agent = 0
         WHERE id = (SELECT contact_id FROM messages WHERE id = ?1) AND email = ?2",
        params![id, w.to],
    )?;
    tx.execute(
        "UPDATE messages SET state = 'queued', due_at = ?1, approved_by = ?2, sent_at = NULL,
           our_id = CASE WHEN ?3 THEN ?4 ELSE our_id END, attempt = 0, error_code = NULL, to_addr = ?6
         WHERE id = ?5",
        params![now, actor, w.state == "unconfirmed", email::random_token(), id, w.to],
    )?;
    db::activity(
        &tx,
        actor,
        &format!("approved {}", noun(&w.channel)),
        &format!("message:{id}"),
        "",
        now,
    )?;
    if let (Some(run), Some(node)) = (w.run_id, &w.node_id) {
        crate::engine::release(&tx, run, node, "done", "Approved", now)?;
    }
    tx.commit()?;
    Ok(Settled::Yes)
}

pub fn discard(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<Settled> {
    let tx = c.unchecked_transaction()?;
    let Some(Waiting {
        run_id,
        node_id,
        channel,
        ..
    }) = waiting(&tx, id)?
    else {
        return Ok(Settled::Gone);
    };
    tx.execute(
        "UPDATE messages SET state = 'discarded' WHERE id = ?1",
        [id],
    )?;
    db::activity(
        &tx,
        actor,
        &format!("discarded {}", noun(&channel)),
        &format!("message:{id}"),
        "",
        now,
    )?;
    if let (Some(run), Some(node)) = (run_id, node_id) {
        crate::engine::release(&tx, run, &node, "skipped", "Discarded", now)?;
    }
    tx.commit()?;
    Ok(Settled::Yes)
}

/// A reply a person has read.
pub fn handled(c: &Connection, id: i64, now: i64) -> rusqlite::Result<bool> {
    Ok(c.execute(
        "UPDATE messages SET handled_at = ?1 WHERE id = ?2 AND direction = 'in' AND handled_at IS NULL",
        params![now, id],
    )? == 1)
}

// ---- The sender -----------------------------------------------------------------------------

/// A provider ready to call, for one channel.
pub enum Prov {
    Email(Box<dyn EmailProvider>),
    Text(Box<dyn TextProvider>),
}

/// Where a message waits. The assigned person's booking notices and the team's alerts have no
/// contact, which `messages` needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queue {
    Messages,
    Notices,
    Alerts,
}

/// One message marked `sending` and ready for the provider call.
pub struct Job {
    /// Its row in the table of its queue.
    pub id: i64,
    pub queue: Queue,
    pub our_id: String,
    pub to: String,
    pub subject: String,
    pub text: String,
    /// A designed email's HTML, beside its plain copy.
    pub html: Option<String>,
    pub unsubscribe_url: String,
    /// Where a text's provider reports its outcome: HighWest's hook address.
    pub hook_url: String,
    /// Where the provider fetches a text's photo, for an hour.
    pub media_url: Option<String>,
    /// The email this one answers, when it is a reply to one.
    pub thread: Option<email::Thread>,
    pub provider: Prov,
    pub settings: Value,
}

// One is made per send and consumed at once.
#[allow(clippy::large_enum_variant)]
pub enum Take {
    Send(Job),
    /// Nothing to send now; the next queued time, if any.
    Wait(Option<i64>),
}

fn table(queue: Queue) -> &'static str {
    match queue {
        Queue::Messages => "messages",
        Queue::Notices => "booking_notices",
        Queue::Alerts => "team_alerts",
    }
}

/// Whether an email waits for an address that is neither its contact's now nor the one typed on
/// the booking its run is about. A text to an old number has no consent, so it stops anyway.
fn address_gone(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT m.to_addr IS NOT k.email AND m.to_addr IS NOT
                  (SELECT b.email FROM runs r JOIN bookings b ON b.id = r.booking_id WHERE r.id = m.run_id)
         FROM messages m JOIN contacts k ON k.id = m.contact_id WHERE m.id = ?1",
        [id],
        |r| r.get(0),
    )
}

fn fail(c: &Connection, queue: Queue, id: i64, code: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        &format!(
            "UPDATE {} SET state = 'failed', error_code = ?1 WHERE id = ?2",
            table(queue)
        ),
        params![code, id],
    )?;
    // Today shows a failure by when it failed, however long ago the message was written.
    if queue == Queue::Messages {
        c.execute(
            "UPDATE messages SET status_at = ?1 WHERE id = ?2",
            [now, id],
        )?;
    }
    Ok(())
}

pub struct Opened {
    pub provider: Prov,
    pub settings: Value,
    pub key: String,
    pub created_at: i64,
}

/// The connection ready to call, or None while it is missing, needs attention or will not open.
pub fn open(
    c: &Connection,
    channel: &str,
    seal: Option<&SealKey>,
    endpoints: &email::Endpoints,
    now: i64,
) -> rusqlite::Result<Option<Opened>> {
    let Some(mut conn) = email::active(c, channel)? else {
        return Ok(None);
    };
    let secret = email::unsealed(c, &mut conn, seal, now)?;
    if conn.state != "connected" {
        return Ok(None);
    }
    let created_at: i64 = c.query_row(
        "SELECT created_at FROM connections WHERE id = ?1",
        [conn.id],
        |r| r.get(0),
    )?;
    Ok(secret.and_then(|s| {
        let provider = if channel == "text" {
            texts::provider(&conn.provider, &conn.settings, &s, endpoints).map(Prov::Text)
        } else {
            email::provider(&conn.provider, &conn.settings, &s, endpoints).map(Prov::Email)
        }?;
        Some(Opened {
            provider,
            settings: conn.settings.clone(),
            key: conn.key.clone(),
            created_at,
        })
    }))
}

/// Texts and Mailgun email also wait for the start-up look at the provider's own list
///. A missing email marker belongs to a database from before the backstop existed;
/// `mark_start` writes 0 before this process may send, so a real start never inherits it.
pub fn caught_up(c: &Connection, channel: &str) -> rusqlite::Result<bool> {
    if channel == "text" {
        c.query_row(
            "SELECT texts_caught_up_at IS NOT NULL FROM inbox_state",
            [],
            |r| r.get(0),
        )
    } else {
        Ok(match db::setting(c, EMAIL_DONE)? {
            None => true,
            Some(v) => v.parse::<i64>().unwrap_or(0) > 0,
        })
    }
}

/// The headers that put a reply under the email it answers: only while it still goes to the
/// address that email came from.
fn answered(c: &Connection, id: i64) -> rusqlite::Result<Option<email::Thread>> {
    let ids: Option<(String, String)> = c
        .query_row(
            "SELECT a.mail_id, coalesce(a.mail_refs, '') FROM messages m JOIN messages a
               ON a.id = m.answers AND a.contact_id = m.contact_id AND a.from_addr = m.to_addr
             WHERE m.id = ?1 AND a.direction = 'in' AND a.channel = 'email' AND a.mail_id IS NOT NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(ids.and_then(|(id, refs)| email::Thread::answering(&id, &refs)))
}

/// The design a message was written with; None for a plain one.
fn designed(c: &Connection, id: i64) -> rusqlite::Result<Option<design::Email>> {
    let kept: Option<String> =
        c.query_row("SELECT design FROM messages WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
    Ok(kept.and_then(|d| serde_json::from_str(&d).ok()))
}

/// Takes the next message on a channel that may go now and marks it `sending`, in one
/// transaction. Staff booking notices are email like any other. Every check is here, in this order: a connection, the provider
/// catch-up, a restore pause, lateness, sending hours, the address, an opt-out, consent, the
/// limits. Cx Agent's own are held to lateness and sending hours like a workflow's, after
/// `cx::still_goes` where nobody has approved them. A workflow's message a daily limit stops is
/// put off until the limit lifts, not failed.
pub fn take(
    c: &Connection,
    channel: &str,
    seal: Option<&SealKey>,
    endpoints: &email::Endpoints,
    origin: &str,
    now: i64,
) -> rusqlite::Result<Take> {
    let tx = c.unchecked_transaction()?;
    if connection_id(&tx, channel)?.is_none() {
        tx.execute(
            "UPDATE messages SET state = 'failed', error_code = 'no_connection', status_at = ?2
             WHERE state = 'queued' AND channel = ?1",
            params![channel, now],
        )?;
        if channel == "email" {
            tx.execute(
                "UPDATE booking_notices SET state = 'failed', error_code = 'no_connection' WHERE state = 'queued'",
                [],
            )?;
        }
        alerts::no_connection(&tx, channel)?;
        tx.commit()?;
        return Ok(Take::Wait(None));
    }
    // Nothing goes until what the provider kept while HighWest was off (a STOP, a complaint) is in.
    if !caught_up(&tx, channel)? {
        tx.commit()?;
        return Ok(Take::Wait(None));
    }
    let Some(opened) = open(&tx, channel, seal, endpoints, now)? else {
        tx.commit()?;
        return Ok(Take::Wait(None));
    };
    let paused = crate::engine::paused(&tx)?;
    // The team's alerts first: they keep to none of the customers' hours or limits below, and
    // their own caps (`alerts.rs`) keep them few.
    if !paused && let Some(next) = alerts::take(&tx, channel, now)? {
        tx.commit()?;
        return Ok(Take::Send(Job {
            id: next.id,
            queue: Queue::Alerts,
            our_id: email::random_token(),
            to: next.to,
            subject: next.subject,
            text: next.body,
            html: None,
            unsubscribe_url: String::new(),
            hook_url: format!("{origin}/h/{}", opened.key),
            media_url: None,
            thread: None,
            provider: opened.provider,
            settings: opened.settings,
        }));
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        Option<i64>,
        Option<i64>,
        String,
        String,
        String,
        i64,
        String,
        bool,
        bool,
        bool,
        Option<String>,
        String,
        bool,
        bool,
        bool,
        i64,
    )> = {
        let mut st = tx.prepare_cached(&format!(
            "SELECT m.id, m.contact_id, m.run_id, m.to_addr, coalesce(m.subject, ''), m.body, m.due_at, m.our_id,
                    k.archived_at IS NOT NULL OR coalesce(w.state = 'off', 0)
                      OR (coalesce(r.state = 'stopped', 0) OR coalesce(g.state = 'stopped', 0))
                        AND m.approved_by IS NULL, {TYPED},
                    m.run_id IS NOT NULL AND m.booking_at <= ?1,
                    coalesce(b.token, (SELECT own.token FROM bookings own
                      WHERE own.id = r.booking_id AND own.contact_id = m.contact_id)),
                    coalesce(m.author, ''), m.approved_by IS NOT NULL, 0, m.booking_mail IS NOT NULL,
                    -- What a pause holds comes last, so it never fills the page ahead of the rest.
                    ?3 AND (m.run_id IS NOT NULL OR coalesce(m.author, '') = '{}'),
                    -- Then a group's, after everything written for one person.
                    coalesce(m.group_id, 0)
             FROM messages m JOIN contacts k ON k.id = m.contact_id
             LEFT JOIN runs r ON r.id = m.run_id LEFT JOIN workflows w ON w.id = r.workflow_id
             LEFT JOIN bookings b ON b.id = m.booking_id
             LEFT JOIN group_messages g ON g.id = m.group_id
             WHERE m.state = 'queued' AND m.channel = ?2 AND m.due_at <= ?1 AND w.paused_at IS NULL
             UNION ALL
             SELECT n.id, NULL, NULL, n.to_addr, n.subject, n.body, n.due_at, '',
                    -- A later change to the booking has its own notice.
                    n.revision != b.revision, 0, 0, NULL, '', 0, 1, 0, 0, 0
             FROM booking_notices n JOIN bookings b ON b.id = n.booking_id
             WHERE n.state = 'queued' AND ?2 = 'email' AND n.due_at <= ?1
             ORDER BY 17, 18, 7, 15, 1 LIMIT {PAGE}",
            crate::cx::ACTOR
        ))?;
        st.query_map(params![now, channel, paused], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get::<_, Option<bool>>(10)?.unwrap_or(false),
                r.get(11)?,
                r.get(12)?,
                r.get(13)?,
                r.get(14)?,
                r.get(15)?,
                r.get(17)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    // A full page may have more behind it, and all of it goes before a group's next message.
    let more = rows.len() == PAGE && !paused;
    for (
        id,
        contact_id,
        run_id,
        to,
        subject,
        body,
        due_at,
        our_id,
        gone,
        typed,
        begun,
        token,
        author,
        approved,
        notice,
        booking,
        group,
    ) in rows
    {
        let queue = if notice {
            Queue::Notices
        } else {
            Queue::Messages
        };
        // An archived contact, a workflow turned off or a run stopped since the message was queued
        // (a try under way then may have come back to be tried again), or a message meant for
        // before a booking that has begun (the engine may not have looked yet).
        if gone || begun {
            tx.execute(
                &format!(
                    "UPDATE {} SET state = 'discarded' WHERE id = ?1",
                    table(queue)
                ),
                [id],
            )?;
            continue;
        }
        let agents = author == crate::cx::ACTOR;
        if agents && !approved && !crate::cx::still_goes(&tx, id, now)? {
            continue;
        }
        let from_workflow = run_id.is_some() || agents;
        // One a person sent again on Today is theirs: a failure shows there.
        let in_group = group > 0 && !approved;
        if from_workflow && paused {
            continue;
        }
        if from_workflow && now - due_at > DAY {
            tx.execute(
                "UPDATE messages SET state = 'waiting', waiting_reason = 'late' WHERE id = ?1",
                [id],
            )?;
            continue;
        }
        if (from_workflow || group > 0)
            && let Some(opens) = outside_hours(&tx, now)?
        {
            tx.execute(
                "UPDATE messages SET due_at = ?1 WHERE id = ?2",
                params![opens, id],
            )?;
            continue;
        }
        // The booking's private link is written only into what goes to the customer, never kept.
        let manage = token.map(|token| format!("{origin}/b/m/{token}"));
        let body = match &manage {
            Some(link) => body.replace(crate::booking_mail::MANAGE, link),
            None => body,
        };
        if channel == "text" && texts::segments(&body).1 > texts::MAX_SEGMENTS {
            fail(&tx, queue, id, "too_long", now)?;
            continue;
        }
        if channel == "email" && !notice && !booking && address_gone(&tx, id)? {
            if in_group {
                groups::leave_out(&tx, id, "address_changed")?;
            } else {
                fail(&tx, queue, id, "address_changed", now)?;
            }
            continue;
        }
        let visitor = booking && author == "calendar:visitor";
        let mut stops = match contact_id {
            _ if booking => booking_refusal(&tx, &to, now)?,
            Some(contact) if typed => typed_refusal(&tx, channel, contact, &to, Some(id), now)?,
            _ => refusal(&tx, channel, contact_id, &to, now)?,
        };
        if stops.is_none() && visitor && booking_mail::visitor_over(&tx, id, &to, now)? {
            stops = Some(Refusal::ContactLimit);
        }
        if let (Some(Refusal::DailyLimit | Refusal::ContactLimit), true, Some(contact)) =
            (stops, run_id.is_some() || group > 0, contact_id)
        {
            // Always later than now, so the queue moves on to the next message.
            let lifts = lifts_at(&tx, channel, contact, false, now)?.max(now + MINUTE);
            tx.execute(
                "UPDATE messages SET due_at = ?1 WHERE id = ?2",
                params![lifts, id],
            )?;
            tx.execute(
                "UPDATE messages SET state = 'waiting', waiting_reason = 'late'
                 WHERE id = ?1 AND state = 'queued' AND due_at > created_at + ?2",
                params![id, LIMIT_WAIT],
            )?;
            continue;
        }
        if let Some(r) = stops {
            if in_group {
                groups::leave_out(&tx, id, r.code())?;
            } else {
                fail(&tx, queue, id, r.code(), now)?;
            }
            continue;
        }
        tx.execute(
            &format!(
                "UPDATE {} SET state = 'sending', sent_at = ?1, attempt = attempt + 1 WHERE id = ?2",
                table(queue)
            ),
            params![now, id],
        )?;
        let (text, html, unsubscribe_url) = if channel == "text" {
            // Texts carry no link: the provider answers STOP itself.
            (body, None, String::new())
        } else {
            let token = unsubscribe_token(&tx, "email", &to, now)?;
            let url = format!("{origin}/u/{token}");
            let laid_out = if notice { None } else { designed(&tx, id)? };
            match laid_out {
                Some(email) => (
                    email.plain(manage.as_deref(), &url),
                    Some(email.html(manage.as_deref(), &url)),
                    url,
                ),
                None => (format!("{body}\n\n--\nUnsubscribe: {url}"), None, url),
            }
        };
        let (our_id, thread) = if notice {
            (email::random_token(), None)
        } else {
            (our_id, answered(&tx, id)?)
        };
        let media_url = if channel == "text" {
            crate::photos::link(&tx, id, origin, now)?
        } else {
            None
        };
        tx.commit()?;
        return Ok(Take::Send(Job {
            id,
            media_url,
            queue,
            our_id,
            text,
            html,
            to,
            subject,
            unsubscribe_url,
            thread,
            hook_url: format!("{origin}/h/{}", opened.key),
            provider: opened.provider,
            settings: opened.settings,
        }));
    }
    // Only once nothing else may go now does a group's next person get their message.
    let group = if more {
        None
    } else {
        match groups::feed(&tx, channel, now)? {
            groups::Fed::Queued => {
                tx.commit()?;
                return take(c, channel, seal, endpoints, origin, now);
            }
            groups::Fed::Next(at) => at,
        }
    };
    let mut next: Option<i64> = tx.query_row(
        &format!(
            "SELECT min(due_at) FROM messages WHERE state = 'queued' AND channel = ?1 AND NOT {}",
            crate::engine::on_hold("messages.run_id")
        ),
        [channel],
        |r| r.get(0),
    )?;
    next = next
        .into_iter()
        .chain(alerts::next_due(&tx, channel)?)
        .min();
    if channel == "email" {
        next = next
            .into_iter()
            .chain(crate::booking_mail::next_due(&tx)?)
            .min();
    }
    if paused {
        // What the pause holds stays due: asking again at once would spin until somebody resumes.
        next = next.map(|at| at.max(now + MINUTE));
    }
    next = next.into_iter().chain(group).min();
    tx.commit()?;
    Ok(Take::Wait(next))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Sent(String),
    Failed(&'static str),
    /// Nothing was accepted; try again later.
    Retry(&'static str),
    /// The provider may have it; a person decides.
    Unconfirmed,
    /// The key stopped working: the message waits, the connection needs attention.
    BadKey,
}

fn out_text<'a>(job: &'a Job) -> OutText<'a> {
    OutText {
        from: job.settings["number"].as_str().unwrap_or(""),
        to: &job.to,
        body: &job.text,
        media_url: job.media_url.as_deref(),
        status_url: &job.hook_url,
    }
}

/// The provider call for one job, off the async threads. A send whose outcome is unknown is
/// looked up once; only `Found` counts as sent.
pub fn call(job: &Job, sent_at: i64) -> Outcome {
    let s = &job.settings;
    let (sent, find): (Result<String, ProviderError>, Box<dyn Fn() -> Found + '_>) =
        match &job.provider {
            Prov::Email(p) => {
                let reply = email::reply_to(s);
                let out = email::OutEmail {
                    our_id: &job.our_id,
                    from_name: s["fromName"].as_str().unwrap_or(""),
                    from_address: s["fromAddress"].as_str().unwrap_or(""),
                    reply_to: reply.as_deref(),
                    to: &job.to,
                    subject: &job.subject,
                    text: &job.text,
                    html: job.html.as_deref(),
                    unsubscribe_url: &job.unsubscribe_url,
                    thread: job.thread.as_ref(),
                };
                (p.send(&out), Box::new(|| p.find(&job.our_id)))
            }
            Prov::Text(p) => (
                p.send(&out_text(job)),
                Box::new(move || p.find(&out_text(job), sent_at)),
            ),
        };
    match sent {
        Ok(id) => Outcome::Sent(id),
        Err(ProviderError::BadKey) => Outcome::BadKey,
        Err(ProviderError::Temporary(code)) => Outcome::Retry(code),
        Err(ProviderError::Permanent(code)) => Outcome::Failed(code),
        Err(ProviderError::Unknown(_)) => match find() {
            Found::Found(id) => Outcome::Sent(id),
            Found::NotSent | Found::CannotTell => Outcome::Unconfirmed,
        },
    }
}

/// Records what the provider said, in the second transaction.
pub fn record(c: &Connection, id: i64, outcome: &Outcome, now: i64) -> rusqlite::Result<()> {
    recorded(c, Queue::Messages, id, outcome, now)
}

pub(crate) fn recorded(
    c: &Connection,
    queue: Queue,
    id: i64,
    outcome: &Outcome,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    let from = table(queue);
    let channel = if queue == Queue::Notices {
        "'email'"
    } else {
        "channel"
    };
    let row: Option<(i64, String, String)> = tx
        .query_row(
            &format!(
                "SELECT attempt, to_addr, {channel} FROM {from} WHERE id = ?1 AND state = 'sending'"
            ),
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((attempt, to, channel)) = row else {
        // Its report came first and named it: it went all the same.
        if queue == Queue::Messages && matches!(outcome, Outcome::Sent(_)) {
            crate::cx::went(&tx, id, now)?;
        }
        return tx.commit();
    };
    // Twilio is searched by the words alone, so it can answer with an earlier text that said the
    // same: that one is no proof that this one went.
    let outcome = match outcome {
        Outcome::Sent(pid) if queue == Queue::Messages && another_has(&tx, id, pid)? => {
            &Outcome::Unconfirmed
        }
        outcome => outcome,
    };
    match outcome {
        Outcome::Sent(_) if queue != Queue::Messages => {
            tx.execute(
                &format!(
                    "UPDATE {from} SET state = 'sent', error_code = NULL, sent_at = ?1 WHERE id = ?2"
                ),
                params![now, id],
            )?;
            if queue == Queue::Notices {
                booking_mail::counted(&tx, id, now)?;
            }
        }
        Outcome::Sent(pid) => {
            tx.execute(
                "UPDATE messages SET state = 'sent', provider_id = ?1, status_at = ?2, error_code = NULL WHERE id = ?3",
                params![pid, now, id],
            )?;
            crate::cx::went(&tx, id, now)?;
            reported_early(&tx, id, pid)?;
        }
        Outcome::Retry(code) if (attempt as usize) <= RETRY_MIN.len() => {
            // `messages` is named in full, so the test that counts what can queue one sees it.
            let sql = if queue == Queue::Messages {
                "UPDATE messages SET state = 'queued', sent_at = NULL, error_code = ?1, due_at = ?2 WHERE id = ?3"
            } else {
                &format!(
                    "UPDATE {from} SET state = 'queued', sent_at = NULL, error_code = ?1, due_at = ?2 WHERE id = ?3"
                )
            };
            tx.execute(
                sql,
                params![code, now + RETRY_MIN[attempt as usize - 1] * MINUTE, id],
            )?;
        }
        Outcome::Retry(code) | Outcome::Failed(code) => {
            fail(&tx, queue, id, code, now)?;
            tx.execute(
                &format!("UPDATE {from} SET sent_at = NULL WHERE id = ?1"),
                [id],
            )?;
            if matches!(*code, "suppressed" | "opted_out_at_provider") {
                inbox::opt_out(&tx, &channel, &to, "provider", now, now)?;
            }
        }
        Outcome::Unconfirmed if queue != Queue::Messages => {
            tx.execute(
                &format!("UPDATE {from} SET state = 'unconfirmed' WHERE id = ?1"),
                [id],
            )?;
            if queue == Queue::Notices {
                booking_mail::counted(&tx, id, now)?;
            }
        }
        Outcome::Unconfirmed => {
            tx.execute(
                "UPDATE messages SET state = 'unconfirmed', waiting_reason = coalesce(waiting_reason, 'unconfirmed')
                 WHERE id = ?1",
                [id],
            )?;
        }
        Outcome::BadKey => {
            let sql = if queue == Queue::Messages {
                "UPDATE messages SET state = 'queued', sent_at = NULL, attempt = attempt - 1 WHERE id = ?1"
            } else {
                &format!(
                    "UPDATE {from} SET state = 'queued', sent_at = NULL, attempt = attempt - 1 WHERE id = ?1"
                )
            };
            tx.execute(sql, [id])?;
            tx.execute(
                "UPDATE connections SET state = 'needs_attention', last_error_code = 'bad_key', updated_at = ?1
                 WHERE channel = ?2 AND state = 'connected'",
                params![now, channel],
            )?;
        }
    }
    if queue == Queue::Alerts {
        alerts::told(&tx, id)?;
    }
    tx.commit()
}

/// Whether another message already holds this provider id.
fn another_has(c: &Connection, id: i64, pid: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE direction = 'out' AND provider_id = ?1 AND id != ?2
           AND connection_id = (SELECT connection_id FROM messages WHERE id = ?2))",
        params![pid, id],
        |r| r.get(0),
    )
}

/// Applies a report on this send that came before the provider's answer (`inbox::apply_incoming`).
fn reported_early(c: &Connection, id: i64, pid: &str) -> rusqlite::Result<()> {
    let early = format!("early:{pid}:");
    let found: Option<(String, i64)> = c
        .query_row(
            "SELECT substr(token, length(?1) + 1), at FROM seen_hook_tokens
             WHERE connection_id = (SELECT connection_id FROM messages WHERE id = ?2)
               AND token >= ?1 AND token < ?3 ORDER BY token LIMIT 1",
            params![early, id, format!("early:{pid};")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((report, at)) = found
        && let Some((state, code)) = report.split_once(':')
    {
        c.execute(
            "UPDATE messages SET state = ?1, error_code = nullif(?2, ''), status_at = ?3 WHERE id = ?4",
            params![state, code, at, id],
        )?;
    }
    Ok(())
}

/// Messages left `sending` by a crash, sleep or kill, or by a database that would not write what
/// the provider said: each is looked up with `find`. Only
/// `Found` moves on; anything else waits on Today, never sent blind.
pub async fn reconcile(s: &AppState, now: i64) -> Result<usize, DbError> {
    // A staff notice or alert left `sending` has nothing to be looked up by: it is never sent again.
    let mut n =
        s.db.call(move |c| {
            let mut n = 0;
            for queue in [Queue::Notices, Queue::Alerts] {
                let left: Vec<i64> = c
                    .prepare(&format!(
                        "SELECT id FROM {} WHERE state = 'sending'",
                        table(queue)
                    ))?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for &id in &left {
                    recorded(c, queue, id, &Outcome::Unconfirmed, now)?;
                }
                n += left.len();
            }
            Ok(n)
        })
        .await?;
    for channel in CHANNELS {
        let (seal, endpoints) = (s.seal.clone(), s.endpoints.clone());
        let manage = format!("{}/b/m/", s.origin);
        type Pending = (i64, String, String, String, i64);
        let (rows, opened) =
            s.db.call(move |c| {
                let rows: Vec<Pending> = c
                    .prepare(
                        // A text's private link went filled in, as `take` fills it.
                        "SELECT m.id, m.our_id, m.to_addr, replace(m.body, ?2, coalesce(
                                  (SELECT ?3 || own.token FROM runs r JOIN bookings own ON own.id = r.booking_id
                                   WHERE r.id = m.run_id AND own.contact_id = m.contact_id), ?2)),
                                coalesce(m.sent_at, 0) FROM messages m
                         WHERE m.state = 'sending' AND m.channel = ?1",
                    )?
                    .query_map(params![channel, booking_mail::MANAGE, manage], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let opened = if rows.is_empty() {
                    None
                } else {
                    open(c, channel, seal.as_ref(), &endpoints, now)?
                };
                Ok((rows, opened))
            })
            .await?;
        n += rows.len();
        let opened = opened.map(Arc::new);
        for (id, our_id, to, body, sent_at) in rows {
            let found = match opened.clone() {
                Some(o) => tokio::task::spawn_blocking(move || match &o.provider {
                    Prov::Email(p) => p.find(&our_id),
                    Prov::Text(p) => p.find(
                        &OutText {
                            from: o.settings["number"].as_str().unwrap_or(""),
                            to: &to,
                            body: &body,
                            media_url: None,
                            status_url: "",
                        },
                        sent_at,
                    ),
                })
                .await
                .unwrap_or(Found::CannotTell),
                None => Found::CannotTell,
            };
            let outcome = match found {
                Found::Found(pid) => Outcome::Sent(pid),
                _ => Outcome::Unconfirmed,
            };
            s.db.call(move |c| record(c, id, &outcome, now)).await?;
        }
    }
    Ok(n)
}

/// How far back the start-up look reaches before the last one.
const OVERLAP: i64 = 5 * MINUTE;
const TEXT_CURSOR: &str = "text_backstop_cursor";
const EMAIL_CURSOR: &str = "email_backstop_cursor";
const EMAIL_DONE: &str = "email_backstop_caught_up_at";

fn cursor_key(channel: &str) -> &'static str {
    if channel == "text" {
        TEXT_CURSOR
    } else {
        EMAIL_CURSOR
    }
}

/// Whether this provider keeps the list the backstop needs. Postmark's bounces and complaints
/// come through its webhooks.
fn backstop_list(channel: &str, provider: &str) -> bool {
    matches!(
        (channel, provider),
        ("text", "twilio" | "telnyx") | ("email", "mailgun")
    )
}

fn mark_caught_up(c: &Connection, channel: &str, now: i64) -> rusqlite::Result<()> {
    if channel == "text" {
        c.execute("UPDATE inbox_state SET texts_caught_up_at = ?1", [now])?;
    } else {
        db::set_setting(c, EMAIL_DONE, &now.to_string())?;
    }
    Ok(())
}

/// Pages of a provider's list read in one attempt: a long list takes several, and the sender
/// is never held by one for long.
const PAGES_A_TRY: usize = 10;

fn walk_key(channel: &str) -> &'static str {
    if channel == "text" {
        "text_backstop_walk"
    } else {
        "email_backstop_walk"
    }
}

/// Where a walk of a provider's list has got to. It is saved with each page applied, so the
/// next attempt in this start goes on from there however long the list is.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Walk {
    connection: i64,
    /// A page belongs to the account, domain or number it was read from.
    settings: Value,
    /// The start (`inbox_state.started_at`) the walk began under.
    start: i64,
    since: i64,
    began: i64,
    /// None for the first page.
    page: Option<String>,
}

fn started_at(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("SELECT started_at FROM inbox_state", [], |r| r.get(0))
}

/// The unfinished walk of this connection's list, or a new one from the cursor.
fn walk(
    c: &Connection,
    channel: &str,
    conn: &email::Conn,
    connected_at: i64,
    now: i64,
) -> rusqlite::Result<Walk> {
    // A page saved under an earlier start may be days old, or from a restored copy of the
    // database, and a provider may answer a stale one as the end of its list: start again.
    let start = started_at(c)?;
    let saved = db::setting(c, walk_key(channel))?
        .and_then(|v| serde_json::from_str::<Walk>(&v).ok())
        .filter(|w| w.connection == conn.id && w.settings == conn.settings && w.start == start);
    if let Some(w) = saved {
        return Ok(w);
    }
    let cursor = db::setting(c, cursor_key(channel))?.and_then(|v| v.parse::<i64>().ok());
    Ok(Walk {
        connection: conn.id,
        settings: conn.settings.clone(),
        start,
        since: cursor.map_or(connected_at, |at| at - OVERLAP),
        began: now,
        page: None,
    })
}

/// Applies one page and saves where the walk is, together or not at all. Returns what is left
/// to walk; None once the channel is caught up.
fn apply_page(
    c: &Connection,
    channel: &str,
    conn: &email::Conn,
    at: Walk,
    (items, next): email::Page,
    now: i64,
) -> rusqlite::Result<Option<Walk>> {
    let tx = c.unchecked_transaction()?;
    inbox::apply_incoming(&tx, conn, &items, now)?;
    let left = if next.is_some() {
        let left = Walk { page: next, ..at };
        let saved = serde_json::to_string(&left).expect("a walk is plain values");
        db::set_setting(&tx, walk_key(channel), &saved)?;
        Some(left)
    } else {
        // The next look reaches back to when this walk began: what came in during it may not
        // have been on the pages still to come.
        db::set_setting(&tx, cursor_key(channel), &at.began.to_string())?;
        db::set_setting(&tx, walk_key(channel), "")?;
        mark_caught_up(&tx, channel, now)?;
        None
    };
    tx.commit()?;
    Ok(left)
}

/// The start-up backstop: before anything goes after a start, ask Twilio, Telnyx
/// and Mailgun for what came in since the last look, so a STOP, unsubscribe, bounce or complaint
/// whose webhook was refused or missed is still applied. Returns false when a provider with such a
/// list could not be read to its end yet; sends then keep waiting.
pub async fn catch_up(s: &AppState, now: i64) -> Result<bool, DbError> {
    let mut all = true;
    for channel in CHANNELS {
        let (seal, endpoints) = (s.seal.clone(), s.endpoints.clone());
        type Found = (bool, bool, Option<(Opened, email::Conn, Walk)>);
        let found =
            s.db.call(move |c| {
                if caught_up(c, channel)? {
                    return Ok(None);
                }
                let conn = email::active(c, channel)?;
                let opened = open(c, channel, seal.as_ref(), &endpoints, now)?;
                let present = conn.is_some();
                let list = conn
                    .as_ref()
                    .is_some_and(|conn| backstop_list(channel, &conn.provider));
                let ready = match (opened, conn) {
                    (Some(o), Some(conn)) => {
                        let at = walk(c, channel, &conn, o.created_at, now)?;
                        Some((o, conn, at))
                    }
                    _ => None,
                };
                Ok(Some((present, list, ready)))
            })
            .await?;
        let Some((present, list, ready)): Option<Found> = found else {
            continue;
        };
        if !present || !list {
            s.db.call(move |c| mark_caught_up(c, channel, now)).await?;
            continue;
        }
        let Some((o, conn, at)) = ready else {
            // The key is missing or stopped opening. Sends wait for the same reason; when it is
            // reconnected the backstop still has to finish before anything goes.
            all = false;
            continue;
        };
        let (o, conn) = (Arc::new(o), Arc::new(conn));
        let mut left = Some(at);
        for _ in 0..PAGES_A_TRY {
            let Some(at) = left.clone() else { break };
            let (asked, since, page) = (o.clone(), at.since, at.page.clone());
            let got = tokio::task::spawn_blocking(move || match &asked.provider {
                Prov::Text(p) => p.since(since, page.as_deref()),
                Prov::Email(p) => p.since(since, page.as_deref()),
            })
            .await
            .unwrap_or(Some(Err(ProviderError::Temporary("no_answer"))));
            match got {
                Some(Ok(page)) => {
                    let conn = conn.clone();
                    left =
                        s.db.call(move |c| apply_page(c, channel, &conn, at, page, now))
                            .await?;
                }
                Some(Err(e)) => {
                    // A saved page the provider now refuses would be asked for for ever: the
                    // next attempt starts again from the cursor.
                    if matches!(e, ProviderError::Permanent(_)) && at.page.is_some() {
                        s.db.call(move |c| db::set_setting(c, walk_key(channel), ""))
                            .await?;
                    }
                    break;
                }
                None => {
                    s.db.call(move |c| mark_caught_up(c, channel, now)).await?;
                    left = None;
                }
            }
        }
        all &= left.is_none();
    }
    Ok(all)
}

/// One pass of the sender: up to `PASS_MAX` messages, one at a time. Returns how many were
/// handed to the provider and when the next queued one is due.
pub async fn pass(s: &AppState, now: i64) -> Result<(usize, Option<i64>), DbError> {
    let mut sent = 0;
    let mut next: Option<i64> = None;
    for channel in CHANNELS {
        loop {
            if sent >= PASS_MAX {
                return Ok((sent, Some(now)));
            }
            let (seal, endpoints, origin) = (s.seal.clone(), s.endpoints.clone(), s.origin.clone());
            let take =
                s.db.call(move |c| take(c, channel, seal.as_ref(), &endpoints, &origin, now))
                    .await?;
            let job = match take {
                Take::Wait(at) => {
                    next = match (next, at) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    break;
                }
                Take::Send(job) => job,
            };
            // Before it goes, so its link is never taken for a stranger's guess (public.rs).
            if let Some((_, token)) = job.unsubscribe_url.rsplit_once("/u/") {
                s.known.set(inbox::Class::Unsubscribe, token, true);
            }
            let (queue, id) = (job.queue, job.id);
            let outcome = tokio::task::spawn_blocking(move || call(&job, now))
                .await
                .unwrap_or(Outcome::Unconfirmed);
            s.db.call(move |c| recorded(c, queue, id, &outcome, now))
                .await?;
            sent += 1;
        }
    }
    Ok((sent, next))
}

/// The sender task: first the crash check, then passes whenever something may be due.
pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        let (mut settled, mut caught) = (false, false);
        loop {
            // Nothing is under way here, so a row still `sending` was never written down.
            if !settled {
                settled = match reconcile(&s, now_ms()).await {
                    Ok(_) => true,
                    Err(DbError::Gone) => return,
                    Err(_) => false,
                };
            }
            // Until the start-up look at the providers succeeds, try again each minute.
            if !caught {
                caught = match catch_up(&s, now_ms()).await {
                    Ok(done) => done,
                    Err(DbError::Gone) => return,
                    Err(_) => false,
                };
                // A reply it found may have moved a run on.
                s.wake.notify_one();
            }
            let most = if caught { 5 * MINUTE } else { MINUTE };
            let wait = match pass(&s, now_ms()).await {
                Ok((n, _)) if n > 0 => 0,
                Ok((_, Some(at))) => (at - now_ms()).clamp(0, most),
                Ok((_, None)) => most,
                Err(DbError::Gone) => return,
                Err(_) => {
                    settled = false;
                    MINUTE
                }
            };
            if wait == 0 {
                tokio::task::yield_now().await;
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = s.outbox.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_like_merge_values_are_dropped_and_names_kept() {
        for bad in [
            "Your invoice: https://evil.example/pay",
            "www.evil.example",
            "evil.example/pay",
            "Pay at evil.co",
            "ada@evil.example",
            "Mr.Smith",
        ] {
            assert_eq!(merge_value(bad), "", "{bad}");
        }
        for good in [
            "Ada",
            "St. John",
            "J.R.R. Tolkien",
            "O'Brien-Lane",
            "Zoë",
            "Acme Ltd.",
        ] {
            assert_eq!(merge_value(good), good, "{good}");
        }
        assert_eq!(merge_value("Ada\r\nBcc: x\u{202e}"), "AdaBcc: x");
        assert_eq!(merge_value(&"a".repeat(100)).len(), 60);
    }

    #[test]
    fn a_line_break_never_reaches_a_subject() {
        let subject = one_line(
            &render(
                "Hi {first_name}\r\nBcc: x@y.z",
                &[("first_name", "Ada\nX".into())],
            ),
            200,
        );
        assert_eq!(subject, "Hi Ada X Bcc: x@y.z");
        assert!(!subject.contains(['\r', '\n']));
        // A merged value is never merged again.
        let values = [
            ("first_name", merge_value("{last_name}.{company}/pay")),
            ("last_name", merge_value("evil")),
            ("company", merge_value("example")),
        ];
        assert_eq!(
            render("Hi {first_name}, {last_name} {x} {company", &values),
            "Hi {last_name}.{company}/pay, evil {x} {company"
        );
        assert!(unknown_fields("Hi {email}") && !unknown_fields("Hi {first_name} {business_name}"));
    }

    #[test]
    fn sending_hours_parse_strictly() {
        assert_eq!(parse_hours("08:00-20:00"), Some((480, 1200)));
        for bad in ["20:00-08:00", "8-20", "08:00-24:00", "x", "08:00-08:00"] {
            assert_eq!(parse_hours(bad), None, "{bad}");
        }
    }
}
