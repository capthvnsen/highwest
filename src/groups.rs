//! Group messages: one email or text to everyone in a chosen group of contacts. An admin confirms
//! it, which writes the people down. The sender (`send::take`) then asks for the next person only
//! when nothing else may go, so a group never goes ahead of an answer, a booking or a workflow,
//! and each message goes out through the one outbox with all its checks.
//!
//! Never twice: a person's row names their message from the moment it is queued, in the same
//! transaction. From there on it is an outbox message like any other.

use crate::send::{self, DAY, Refusal, Written};
use crate::{alerts, db, email, engine, texts};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};
use std::collections::HashMap;

const MINUTE: i64 = 60_000;
/// Time between two group messages on one channel: bounces and complaints get back before many
/// more have gone.
pub const PACE: i64 = 6_000;
/// A group stops by itself once this many messages failed or bounced and they are this share.
const FAILED_LEAST: i64 = 5;
const FAILED_PERCENT: i64 = 5;
/// The same for spam complaints, where mail services start to act at 3 in 1,000.
const COMPLAINED_LEAST: i64 = 2;
const COMPLAINED_PER_1000: i64 = 3;
/// People left out in one go before the database is let go of.
const LOOKS: usize = 100;
const STOP_WORDS: &str = "Reply STOP to opt out.";

#[derive(Clone, Default)]
pub struct Group {
    pub id: i64,
    pub channel: String,
    pub state: String,
    pub q: String,
    pub tag: String,
    /// As `db::ContactFilter` has it.
    pub owner: String,
    pub subject: String,
    pub preview: String,
    pub body: String,
    pub designed: bool,
    pub created_at: i64,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<i64>,
    pub from_addr: Option<String>,
    pub people: i64,
    pub why: Option<String>,
}

const COLUMNS: &str =
    "id, channel, state, q, tag, owner, subject, preview, body, designed, created_at,
    confirmed_by, confirmed_at, from_addr, people, why";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Group> {
    Ok(Group {
        id: r.get(0)?,
        channel: r.get(1)?,
        state: r.get(2)?,
        q: r.get(3)?,
        tag: r.get(4)?,
        owner: r.get(5)?,
        subject: r.get(6)?,
        preview: r.get(7)?,
        body: r.get(8)?,
        designed: r.get(9)?,
        created_at: r.get(10)?,
        confirmed_by: r.get(11)?,
        confirmed_at: r.get(12)?,
        from_addr: r.get(13)?,
        people: r.get(14)?,
        why: r.get(15)?,
    })
}

pub fn get(c: &Connection, id: i64) -> rusqlite::Result<Option<Group>> {
    c.query_row(
        &format!("SELECT {COLUMNS} FROM group_messages WHERE id = ?1"),
        [id],
        row,
    )
    .optional()
}

/// The newest group messages.
pub fn list(c: &Connection) -> rusqlite::Result<Vec<Group>> {
    // shortcut: the newest 100, page through them when somebody has more.
    c.prepare(&format!(
        "SELECT {COLUMNS} FROM group_messages ORDER BY id DESC LIMIT 100"
    ))?
    .query_map([], row)?
    .collect()
}

fn log(c: &Connection, actor: &str, what: &str, id: i64, now: i64) -> rusqlite::Result<()> {
    db::activity(c, actor, what, &format!("group:{id}"), "", now)
}

/// Saves a draft's words and filters: a new one for id 0. None when it is no draft any more.
pub fn save(c: &Connection, g: &Group, actor: &str, now: i64) -> rusqlite::Result<Option<i64>> {
    let id = (g.id != 0).then_some(g.id);
    c.query_row(
        "INSERT INTO group_messages (id, channel, q, tag, owner, subject, preview, body, designed, created_by, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
         WHERE ?1 IS NULL OR EXISTS (SELECT 1 FROM group_messages WHERE id = ?1)
         ON CONFLICT (id) DO UPDATE SET q = excluded.q, tag = excluded.tag, owner = excluded.owner,
           subject = excluded.subject, preview = excluded.preview, body = excluded.body, designed = excluded.designed
         WHERE state = 'draft'
         RETURNING id",
        params![id, g.channel, g.q, g.tag, g.owner, g.subject, g.preview, g.body, g.designed, actor, now],
        |r| r.get(0),
    )
    .optional()
}

pub fn delete(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    Ok(c.execute(
        "DELETE FROM group_messages WHERE id = ?1 AND state = 'draft'",
        [id],
    )? == 1)
}

// ---- Who -----------------------------------------------------------------------------------

/// One contact, and why they get nothing.
type Person = (i64, Option<&'static str>);

fn people(
    c: &Connection,
    channel: &str,
    f: &db::ContactFilter,
    only: Option<i64>,
) -> rusqlite::Result<Vec<Person>> {
    let text = channel == "text";
    let mut sql = format!(
        "SELECT c.id, c.archived_at IS NOT NULL, coalesce({address}, ''),
                EXISTS (SELECT 1 FROM opt_outs o WHERE o.channel = '{kind}' AND o.address = {address} AND o.state = 'out'),
                {rest}
         FROM contacts c WHERE c.id {which}",
        address = if text { "c.phone" } else { "c.email" },
        kind = if text { "text" } else { "email" },
        rest = if text {
            "c.text_consent = 'yes' AND c.text_consent_phone IS c.phone AND c.text_consent_at IS NOT NULL,
             EXISTS (SELECT 1 FROM messages m WHERE m.flag = 'asked_stop' AND m.flag_done_at IS NULL
               AND m.contact_id IS NOT NULL AND m.direction = 'in' AND m.from_addr = c.phone), 0"
        } else {
            "1, 0, c.email_from_agent"
        },
        which = if only.is_some() { "= ?" } else { "> 0" },
    );
    let mut args: Vec<rusqlite::types::Value> = only.map(Into::into).into_iter().collect();
    db::contact_where(f, &mut sql, &mut args);
    sql.push_str(" ORDER BY c.id");
    c.prepare_cached(&sql)?
        .query_map(params_from_iter(args), |r| {
            let address: String = r.get(2)?;
            let usable = if text {
                texts::textable(&address)
            } else {
                crate::email_ui::plain_address(&address)
            };
            let why = if r.get(1)? {
                Some("archived")
            } else if !usable {
                Some(Refusal::NoAddress.code())
            } else if r.get(3)? {
                Some(Refusal::OptedOut.code())
            } else if !r.get::<_, bool>(4)? {
                Some(Refusal::NoConsent.code())
            } else if r.get(5)? {
                Some(Refusal::AskedStop.code())
            } else if r.get(6)? {
                // Nobody has looked at this address, and a count can't show it.
                Some("agent_address")
            } else {
                None
            };
            Ok((r.get(0)?, why))
        })?
        .collect()
}

/// Who a draft would go to now, and how many it leaves out by reason.
pub struct Who {
    pub ids: Vec<i64>,
    pub left_out: Vec<(&'static str, i64)>,
}

pub fn who(c: &Connection, g: &Group) -> rusqlite::Result<Who> {
    let filter = db::ContactFilter {
        q: g.q.clone(),
        tag: g.tag.clone(),
        owner: g.owner.clone(),
        // The archived are counted among those left out.
        state: "all".into(),
        ..Default::default()
    };
    let (mut ids, mut left) = (Vec::new(), HashMap::new());
    for (id, why) in people(c, &g.channel, &filter, None)? {
        match why {
            None => ids.push(id),
            Some(why) => *left.entry(why).or_insert(0) += 1,
        }
    }
    let mut left_out: Vec<_> = left.into_iter().collect();
    left_out.sort_unstable();
    Ok(Who { ids, left_out })
}

/// Why somebody was left out, in words. A reason their message couldn't be written is a sentence.
pub fn left_words<'a>(channel: &str, code: &'a str) -> &'a str {
    match code {
        "archived" => "Archived",
        "bad_address" if channel == "text" => "No number that can get texts",
        "bad_address" => "No email address",
        "agent_address" => "An agent added the address and nobody has checked it",
        "same_address" => "The address already got this message",
        "opted_out" | "no_consent" | "asked_stop" | "address_changed" => {
            send::reason(channel, code)
        }
        other => other,
    }
}

// ---- Words ---------------------------------------------------------------------------------

/// The message as a workflow's step, for the checks and the writing they share.
fn step(g: &Group) -> Value {
    json!({
        "type": if g.channel == "text" { "send_text" } else { "send_email" },
        "subject": g.subject, "body": g.body, "preview": g.preview,
        "layout": if g.designed { "designed" } else { "plain" }, "next": null,
    })
}

/// Whether a text's own words tell people to reply or text STOP. The word alone may mean
/// anything: "STOP by today!"
fn says_stop(body: &str) -> bool {
    let words: Vec<&str> = body.split_whitespace().collect();
    words.iter().enumerate().any(|(i, w)| {
        let before = |n: usize| {
            i.checked_sub(n)
                .map_or(String::new(), |at| words[at].to_lowercase())
        };
        w.trim_matches(|c: char| !c.is_alphanumeric()) == "STOP"
            && (matches!(before(1).as_str(), "reply" | "text")
                || before(1) == "with" && before(2) == "reply")
    })
}

/// A text's words with how to opt out.
fn text_body(g: &Group) -> String {
    if says_stop(&g.body) {
        g.body.clone()
    } else {
        format!("{}\n{STOP_WORDS}", g.body.trim_end())
    }
}

/// What is wrong with the words, if anything.
pub fn problem(c: &Connection, g: &Group) -> rusqlite::Result<Option<&'static str>> {
    let uses = |what: &str| {
        [&g.subject, &g.body, &g.preview]
            .iter()
            .any(|t| t.contains(what))
    };
    if uses("{booking_") {
        return Ok(Some("A group message can't use booking values."));
    }
    if uses("{review_link}") && db::setting(c, "review_link")?.is_none_or(|v| v.is_empty()) {
        return Ok(Some("Add your review link in Settings first."));
    }
    let def = json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "group" }],
                      "start": "a", "nodes": { "a": step(g) } });
    let wrong = engine::validate(c, &def)?
        .into_iter()
        .find(|(node, _)| node == "a")
        .map(|(_, p)| p);
    let long = || g.channel == "text" && texts::segments(&text_body(g)).1 > texts::MAX_SEGMENTS;
    Ok(wrong.or_else(|| {
        long().then_some("Keep the text to 10 texts or fewer, with the line on how to opt out.")
    }))
}

/// The message for one contact: a plain email ends with the postal address, as a designed one
/// does, and a text says how to opt out.
pub(crate) fn written(
    c: &Connection,
    g: &Group,
    contact: &db::Contact,
) -> rusqlite::Result<Result<Written, &'static str>> {
    let text = g.channel == "text";
    let mut n = step(g);
    if text {
        n["body"] = text_body(g).into();
    } else if !g.designed
        && let Some(foot) = db::setting(c, "email_footer")?
    {
        n["body"] = format!("{}\n\n{foot}", g.body.trim_end()).into();
    }
    let mut values = send::values_for(c, contact)?;
    let [name, phone, email] = alerts::who(contact);
    values.extend([("full_name", name), ("phone", phone), ("email", email)]);
    send::write_out(c, text, &n, contact, values)
}

// ---- Whether it may go ------------------------------------------------------------------------

/// The provider and the address or number messages go out from.
pub fn sender(c: &Connection, channel: &str) -> rusqlite::Result<Option<(String, String)>> {
    let key = if channel == "text" {
        "number"
    } else {
        "fromAddress"
    };
    Ok(email::active(c, channel)?.map(|conn| {
        let from = conn.settings[key].as_str().unwrap_or("").to_owned();
        (conn.provider, from)
    }))
}

/// What keeps any group message on this channel from going: a code for `why_words`.
pub fn blocked(c: &Connection, channel: &str) -> rusqlite::Result<Option<&'static str>> {
    let Some((provider, _)) = sender(c, channel)? else {
        return Ok(Some("no_connection"));
    };
    Ok(if channel == "text" {
        None
    } else if provider == "postmark" {
        // HighWest sends through its transactional stream, which Postmark keeps bulk mail out of.
        Some("postmark")
    } else if db::setting(c, "email_footer")?.is_none_or(|v| v.trim().is_empty()) {
        Some("address")
    } else {
        None
    })
}

/// Why a group message can't go, paused or stopped by itself.
pub fn why_words(code: &str) -> &'static str {
    match code {
        "no_connection" => "Connect email or texts in Settings first.",
        "postmark" => {
            "Postmark doesn't allow group emails on the connection HighWest uses. To email a group, connect Mailgun."
        }
        "address" => {
            "Group emails need your postal address. Add it in Settings, under Look of designed emails."
        }
        "restore" => "A group message is paused because HighWest was restored from a backup.",
        "sender" => {
            "A group message is paused because the address or number it goes out from changed."
        }
        "failed" => "A group message stopped by itself: too many messages failed or bounced.",
        "complaints" => "A group message stopped by itself: people reported it as spam.",
        _ => "A group message is paused.",
    }
}

/// Group messages that wait for an admin, or stopped by themselves in the last day.
pub fn trouble(c: &Connection, now: i64) -> rusqlite::Result<Vec<(i64, String)>> {
    c.prepare_cached(
        "SELECT id, coalesce(why, '') FROM group_messages
         WHERE state = 'paused' OR state = 'stopped' AND why IS NOT NULL AND ended_at > ?1
         ORDER BY id DESC LIMIT 5",
    )?
    .query_map([now - DAY], |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

/// The part of the day's limit groups may use: a fifth stays for everything else.
fn share(c: &Connection, channel: &str) -> rusqlite::Result<i64> {
    Ok((send::limit_of(c, channel)? * 4 / 5).max(1))
}

fn sent_today(c: &Connection, channel: &str, now: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM messages WHERE sent_at > ?1 AND channel = ?2 AND direction = 'out'",
        params![now - DAY, channel],
        |r| r.get(0),
    )
}

/// About how long `n` more messages take at today's limits, in words.
pub fn takes(c: &Connection, channel: &str, n: i64, now: i64) -> rusqlite::Result<String> {
    let ahead: i64 = c.query_row(
        "SELECT count(*) FROM group_people p JOIN group_messages g ON g.id = p.group_id
         WHERE g.state = 'sending' AND g.channel = ?1 AND p.message_id IS NULL AND p.skipped IS NULL",
        [channel],
        |r| r.get(0),
    )?;
    let (total, share) = (n + ahead, share(c, channel)?);
    let room = (share - sent_today(c, channel, now)?).max(0);
    let (from, to) = send::hours(c)?;
    let open = i64::from(to - from) * MINUTE;
    let long = total * PACE;
    let time = |m: i32| format!("{:02}:{:02}", m / 60, m % 60);
    let hours = format!("between {} and {}", time(from), time(to));
    if total <= room
        && long < open
        && send::outside_hours(c, now)?.is_none()
        && send::outside_hours(c, now + long)?.is_none()
    {
        let minutes = (long + MINUTE - 1) / MINUTE;
        return Ok(match (minutes, (minutes + 30) / 60) {
            (1, _) => "About a minute.".into(),
            (..90, _) => format!("About {minutes} minutes."),
            (_, hours) => format!("About {hours} hours."),
        });
    }
    let a_day = share.min(open / PACE).max(1);
    let days =
        1 + (total - room).max(0).div_euclid(a_day) + i64::from((total - room).max(0) % a_day > 0);
    Ok(if days == 1 {
        format!("Within a day, {hours}.")
    } else {
        format!("About {days} days: at most {a_day} a day, {hours}.")
    })
}

// ---- Confirming and stopping -----------------------------------------------------------------

/// A digest of all the last page shows. Confirming sends it back, and refuses when any differs.
pub fn seen(c: &Connection, g: &Group, who: &Who) -> rusqlite::Result<String> {
    let ids: Vec<String> = who.ids.iter().map(i64::to_string).collect();
    let (_, from) = sender(c, &g.channel)?.unwrap_or_default();
    Ok(send::digest(&[
        &g.channel,
        &g.subject,
        &g.preview,
        &g.body,
        if g.designed { "designed" } else { "plain" },
        &from,
        &db::setting(c, "email_footer")?.unwrap_or_default(),
        &ids.join(","),
    ]))
}

pub enum Confirmed {
    Yes,
    /// It isn't a draft any more: someone, or an earlier press, already confirmed it.
    Already,
    /// Something on the page changed since it was shown, or it can't go.
    Changed,
}

/// An admin confirms a draft exactly as the last page showed it: its people are written down and
/// it starts.
pub fn confirm(
    c: &Connection,
    id: i64,
    saw: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Confirmed> {
    let tx = c.unchecked_transaction()?;
    let Some(g) = get(&tx, id)?.filter(|g| g.state == "draft") else {
        return Ok(Confirmed::Already);
    };
    let who = who(&tx, &g)?;
    if who.ids.is_empty()
        || blocked(&tx, &g.channel)?.is_some()
        || problem(&tx, &g)?.is_some()
        || seen(&tx, &g, &who)? != saw
    {
        return Ok(Confirmed::Changed);
    }
    {
        let mut st =
            tx.prepare("INSERT INTO group_people (group_id, contact_id) VALUES (?1, ?2)")?;
        for person in &who.ids {
            st.execute([id, *person])?;
        }
    }
    let from = sender(&tx, &g.channel)?.map(|s| s.1);
    tx.execute(
        "UPDATE group_messages SET state = 'sending', confirmed_by = ?2, confirmed_at = ?3, from_addr = ?4, people = ?5
         WHERE id = ?1",
        params![id, actor, now, from, who.ids.len() as i64],
    )?;
    log(&tx, actor, "sent a group message", id, now)?;
    tx.commit()?;
    Ok(Confirmed::Yes)
}

/// Ends one that is going or paused. What the provider has stays sent; nobody else gets it, nor
/// does one that waits on Today since a restore.
fn end(c: &Connection, id: i64, why: Option<&str>, now: i64) -> rusqlite::Result<bool> {
    let ended = c.execute(
        "UPDATE group_messages SET state = 'stopped', why = ?2, ended_at = ?3
         WHERE id = ?1 AND state IN ('sending', 'paused')",
        params![id, why, now],
    )? == 1;
    if ended {
        c.execute(
            "UPDATE messages SET state = 'discarded'
             WHERE group_id = ?1 AND state IN ('waiting', 'queued')",
            [id],
        )?;
    }
    Ok(ended)
}

pub fn stop(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    if end(&tx, id, None, now)? {
        log(&tx, actor, "stopped a group message", id, now)?;
    }
    tx.commit()
}

/// An admin lets a paused one go on, from the address there is now. False: it still can't go.
pub fn resume(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let Some(g) = get(&tx, id)?.filter(|g| g.state == "paused") else {
        return Ok(true);
    };
    if blocked(&tx, &g.channel)?.is_some() {
        return Ok(false);
    }
    let from = sender(&tx, &g.channel)?.map(|s| s.1);
    tx.execute(
        "UPDATE group_messages SET state = 'sending', why = NULL, from_addr = ?2 WHERE id = ?1",
        params![id, from],
    )?;
    log(&tx, actor, "resumed a group message", id, now)?;
    tx.commit()?;
    Ok(true)
}

fn pause(c: &Connection, id: i64, why: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE group_messages SET state = 'paused', why = ?2 WHERE id = ?1 AND state = 'sending'",
        params![id, why],
    )?;
    Ok(())
}

/// After a restore nothing more goes until an admin resumes each one. The message it had in the
/// outbox waits on Today, as every queued one does then.
pub(crate) fn restored(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE group_messages SET state = 'paused', why = 'restore' WHERE state = 'sending'",
        [],
    )?;
    Ok(())
}

// ---- Sending ---------------------------------------------------------------------------------

/// When a group may next put a message in the outbox on this channel; None when none is going or
/// one is in the outbox still, which has its own time.
pub(crate) fn next_due(c: &Connection, channel: &str, now: i64) -> rusqlite::Result<Option<i64>> {
    let going: Option<Option<i64>> = c
        .prepare_cached(
            "SELECT min((SELECT coalesce(min(p.try_at), 0) FROM group_people p
                         WHERE p.group_id = g.id AND p.message_id IS NULL AND p.skipped IS NULL))
             FROM group_messages g WHERE g.state = 'sending' AND g.channel = ?1",
        )?
        .query_row([channel], |r| r.get(0))
        .optional()?;
    let Some(Some(tried)) = going else {
        return Ok(None);
    };
    let ready: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = ?1 AND state = 'connected')
           AND NOT EXISTS (SELECT 1 FROM messages WHERE state = 'queued' AND channel = ?1 AND group_id IS NOT NULL)",
        [channel],
        |r| r.get(0),
    )?;
    if !ready {
        return Ok(None);
    }
    let fed: i64 = c.query_row(
        "SELECT max(fed_at) FROM group_messages WHERE channel = ?1",
        [channel],
        |r| r.get(0),
    )?;
    // A clock set back never holds a group longer than its pace.
    let paced = (fed + PACE).min(now + PACE);
    // The send that has to be a day old before groups have room again.
    let room: Option<i64> = c
        .query_row(
            "SELECT sent_at FROM messages WHERE sent_at > ?1 AND channel = ?2 AND direction = 'out'
             ORDER BY sent_at DESC LIMIT 1 OFFSET ?3",
            params![now - DAY, channel, share(c, channel)? - 1],
            |r| r.get(0),
        )
        .optional()?;
    let at = now
        .max(tried)
        .max(paced)
        .max(room.map_or(now, |sent| sent + DAY));
    Ok(Some(send::outside_hours(c, at)?.unwrap_or(at)))
}

pub(crate) enum Fed {
    /// The next person's message is in the outbox.
    Queued,
    /// Nothing now; when to ask again.
    Next(Option<i64>),
}

/// Whether what came back says to stop.
fn gone_wrong(c: &Connection, g: &Group) -> rusqlite::Result<Option<&'static str>> {
    let (tried, failed, complained): (i64, i64, i64) = c
        .prepare_cached(
            "SELECT count(*) FILTER (WHERE state NOT IN ('waiting', 'queued', 'discarded')),
                    count(*) FILTER (WHERE state IN ('failed', 'unconfirmed')), count(complained_at)
             FROM messages WHERE group_id = ?1",
        )?
        .query_row([g.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if failed >= FAILED_LEAST && failed * 100 >= tried * FAILED_PERCENT {
        return Ok(Some("failed"));
    }
    Ok(
        (complained >= COMPLAINED_LEAST && complained * 1000 >= tried * COMPLAINED_PER_1000)
            .then_some("complaints"),
    )
}

/// Queues the next person's message when a group may send one. The sender calls it with nothing
/// else to send, in the transaction that then decides when to wake.
pub(crate) fn feed(c: &Connection, channel: &str, now: i64) -> rusqlite::Result<Fed> {
    match next_due(c, channel, now)? {
        Some(at) if at <= now => {}
        later => return Ok(Fed::Next(later)),
    }
    let going: Vec<Group> = c
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM group_messages WHERE state = 'sending' AND channel = ?1
             ORDER BY confirmed_at, id"
        ))?
        .query_map([channel], row)?
        .collect::<rusqlite::Result<_>>()?;
    let mut looks = 0;
    for g in going {
        if let Some(why) = blocked(c, channel)? {
            pause(c, g.id, why)?;
            continue;
        }
        if sender(c, channel)?.map(|s| s.1) != g.from_addr {
            pause(c, g.id, "sender")?;
            continue;
        }
        if let Some(why) = gone_wrong(c, &g)? {
            end(c, g.id, Some(why), now)?;
            continue;
        }
        loop {
            let next: Option<(i64, i64)> = c
                .prepare_cached(
                    "SELECT contact_id, try_at FROM group_people
                     WHERE group_id = ?1 AND message_id IS NULL AND skipped IS NULL
                     ORDER BY try_at, contact_id LIMIT 1",
                )?
                .query_row([g.id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let Some((contact, try_at)) = next else {
                c.execute(
                    "UPDATE group_messages SET state = 'done', ended_at = ?2 WHERE id = ?1",
                    [g.id, now],
                )?;
                break;
            };
            if try_at > now {
                break;
            }
            if looks == LOOKS {
                return Ok(Fed::Next(Some(now)));
            }
            looks += 1;
            if queue(c, &g, contact, now)? {
                return Ok(Fed::Queued);
            }
        }
    }
    Ok(Fed::Next(next_due(c, channel, now)?))
}

/// One person's turn: their message goes in the outbox (true), or they are left out or put off.
/// Consent, opt-outs and the address are looked at as they are now.
fn queue(c: &Connection, g: &Group, contact: i64, now: i64) -> rusqlite::Result<bool> {
    let skip = |why: &str| {
        c.execute(
            "UPDATE group_people SET skipped = ?3 WHERE group_id = ?1 AND contact_id = ?2",
            params![g.id, contact, why],
        )
        .map(|_| false)
    };
    let all = db::ContactFilter {
        state: "all".into(),
        ..Default::default()
    };
    if let Some(&(_, Some(why))) = people(c, &g.channel, &all, Some(contact))?.first() {
        return skip(why);
    }
    let (Some(k), Some(connection_id)) = (
        db::contact(c, contact)?,
        send::connection_id(c, &g.channel)?,
    ) else {
        return skip(Refusal::NoAddress.code());
    };
    let to = if g.channel == "text" {
        &k.phone
    } else {
        &k.email
    };
    let to = to.as_deref().unwrap_or("");
    // An address moved to another contact in the group since is still one inbox.
    let had: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE group_id = ?1 AND to_addr = ?2)",
        params![g.id, to],
        |r| r.get(0),
    )?;
    if had {
        return skip("same_address");
    }
    match send::refusal(c, &g.channel, Some(contact), to, now)? {
        None => {}
        Some(Refusal::DailyLimit | Refusal::ContactLimit) => {
            let at = send::lifts_at(c, &g.channel, contact, false, now)?.max(now + MINUTE);
            c.execute(
                "UPDATE group_people SET try_at = ?3 WHERE group_id = ?1 AND contact_id = ?2",
                [g.id, contact, at],
            )?;
            return Ok(false);
        }
        Some(r) => return skip(r.code()),
    }
    let w = match written(c, g, &k)? {
        Ok(w) => w,
        Err(why) => return skip(why),
    };
    let id = send::insert(
        c,
        &send::NewMessage {
            channel: &g.channel,
            contact_id: contact,
            connection_id,
            to,
            subject: (g.channel != "text").then_some(w.subject.as_str()),
            body: &w.body,
            state: "queued",
            reason: None,
            author: &format!("group:{}", g.id),
            run_id: None,
            node_id: None,
        },
        now,
    )?;
    c.execute(
        "UPDATE messages SET group_id = ?1 WHERE id = ?2",
        [g.id, id],
    )?;
    if let Some(design) = &w.design {
        send::keep_design(c, id, design)?;
    }
    c.execute(
        "UPDATE group_people SET message_id = ?3 WHERE group_id = ?1 AND contact_id = ?2",
        [g.id, contact, id],
    )?;
    c.execute(
        "UPDATE group_messages SET fed_at = ?2 WHERE id = ?1",
        [g.id, now],
    )?;
    Ok(true)
}

/// A queued message its person may not get any more: they opted out while it waited to be tried
/// again.
pub(crate) fn leave_out(c: &Connection, message: i64, why: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE group_people SET skipped = ?2
         WHERE (group_id, contact_id) = (SELECT group_id, contact_id FROM messages WHERE id = ?1)",
        params![message, why],
    )?;
    c.execute(
        "UPDATE messages SET state = 'discarded' WHERE id = ?1",
        [message],
    )?;
    Ok(())
}

// ---- Results ---------------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq)]
pub struct Results {
    /// Taken by the provider, whatever came of it.
    pub sent: i64,
    pub delivered: i64,
    pub failed: i64,
    /// The provider may have it; Today asks a person.
    pub unconfirmed: i64,
    pub replied: i64,
    pub opted_out: i64,
    /// In the outbox or still to come; once it ended, whoever it never reached.
    pub to_go: i64,
    pub left_out: Vec<(String, i64)>,
}

pub fn results(c: &Connection, g: &Group) -> rusqlite::Result<Results> {
    let mut out = c.query_row(
        "SELECT count(*) FILTER (WHERE m.state IN ('sent', 'delivered') OR m.state = 'failed' AND m.sent_at IS NOT NULL),
                count(*) FILTER (WHERE m.state = 'delivered'), count(*) FILTER (WHERE m.state = 'failed'),
                count(*) FILTER (WHERE m.state = 'unconfirmed'),
                count(*) FILTER (WHERE m.sent_at IS NOT NULL AND EXISTS (SELECT 1 FROM messages r
                  WHERE r.contact_id = p.contact_id AND r.channel = m.channel AND r.direction = 'in' AND r.state = 'received'
                    AND r.id > m.id AND r.auto_reply IS NULL AND coalesce(r.flag, '') != 'stop')),
                count(*) FILTER (WHERE m.sent_at IS NOT NULL AND EXISTS (SELECT 1 FROM opt_outs o
                  WHERE o.channel = m.channel AND o.address = m.to_addr AND o.state = 'out' AND o.event_at >= m.created_at)),
                count(*) FILTER (WHERE p.skipped IS NULL AND (m.id IS NULL OR m.state IN ('waiting', 'queued', 'sending')
                  OR ?2 AND m.state = 'discarded'))
         FROM group_people p LEFT JOIN messages m ON m.id = p.message_id WHERE p.group_id = ?1",
        params![g.id, matches!(g.state.as_str(), "stopped" | "done")],
        |r| {
            Ok(Results {
                sent: r.get(0)?,
                delivered: r.get(1)?,
                failed: r.get(2)?,
                unconfirmed: r.get(3)?,
                replied: r.get(4)?,
                opted_out: r.get(5)?,
                to_go: r.get(6)?,
                left_out: Vec::new(),
            })
        },
    )?;
    out.left_out = c
        .prepare(
            "SELECT skipped, count(*) FROM group_people WHERE group_id = ?1 AND skipped IS NOT NULL
             GROUP BY skipped ORDER BY 2 DESC, 1",
        )?
        .query_map([g.id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(out)
}
