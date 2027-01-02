//! Booking emails. The wording is fixed and holds nothing a visitor typed,
//! so they send without approval. The customer's wait in the outbox. The outbox holds only mail
//! to a contact, so the assigned person's wait in `booking_notices`. The one sender (`send.rs`)
//! takes both.

use crate::calendar::{self, Entry};
use crate::db::{self, Origin};
use crate::{email, engine, send};
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
/// Booking emails strangers' bookings may cause in an hour and in a day. Past that
/// the booking stands and no email is made.
pub const VISITOR_HOUR: i64 = 30;
pub const VISITOR_DAY: i64 = 100;
/// The setting holding HighWest's own address, written at start, for the links in emails.
pub const ORIGIN: &str = "public_origin";
/// Stands for the booking's private link in a kept customer email; the sender fills it in, so
/// no screen, export, key or model that reads the outbox can change or cancel the booking.
pub const MANAGE: &str = "[private link]";

pub enum Change<'a> {
    Made,
    /// A new time, a new person or both; `from` is the booking as it was.
    Moved {
        from: &'a Entry,
    },
    Cancelled,
}

/// Queues the emails for one booking write, inside its transaction. `tell` is the "Email the
/// customer" box.
pub fn changed(
    c: &Connection,
    id: i64,
    change: Change,
    tell: bool,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(e) = calendar::entry(c, id)? else {
        return Ok(());
    };
    // Who hears: the assigned person, and the customer unless only the person changed.
    let mut staff: Vec<(&str, &str, &str)> = Vec::new();
    let customer = match change {
        Change::Made => {
            staff.push((&e.person, "new", "You have a new booking."));
            Some("booked")
        }
        Change::Moved { from } => {
            if from.person == e.person {
                staff.push((&e.person, "moved", "A booking of yours has a new time."));
            } else {
                staff.push((&from.person, "moved", "A booking is no longer with you."));
                staff.push((&e.person, "new", "You have a new booking."));
            }
            (from.start != e.start).then_some("moved")
        }
        Change::Cancelled => {
            staff.push((&e.person, "cancelled", "A booking of yours was cancelled."));
            Some("cancelled")
        }
    };
    // Cx Agent books only as a person sends its words, and those words are what the customer
    // hears. Any other agent's mail waits for a person, and a notice has nowhere to wait.
    let cx = by.actor == crate::cx::ACTOR;
    if by.cause == "agent" && !cx {
        staff.clear();
    }
    if customer.is_some() {
        c.execute(
            "UPDATE messages SET state = 'discarded' WHERE booking_id = ?1 AND state IN ('waiting', 'queued')",
            [id],
        )?;
    }
    // Nothing to say about a booking that is over, and nothing to send it with.
    if e.end <= now || email::active(c, "email")?.is_none() {
        return Ok(());
    }
    // After a restore the mail is held until a person has checked the bookings and resumed.
    let due = (!engine::paused(c)?).then_some(now);
    if tell
        && !cx
        && let Some(mail) = customer
    {
        to_customer(c, &e, mail, by, due, now)?;
    }
    for (to, mail, said) in staff {
        to_person(c, &e, to, mail, said, by, due, now)?;
    }
    Ok(())
}

/// Whether a visitor may still cause an email. Anyone else always may.
fn room(c: &Connection, by: &Origin, now: i64) -> rusqlite::Result<bool> {
    if by.cause != "form" {
        return Ok(true);
    }
    let (hour, day): (i64, i64) = c.query_row(
        "SELECT count(*) FILTER (WHERE at > ?1), count(*) FROM (
           SELECT created_at AS at FROM messages WHERE author = 'calendar:visitor' AND created_at > ?2
           UNION ALL SELECT created_at FROM booking_notices WHERE visitor = 1 AND created_at > ?2)",
        params![now - HOUR, now - 24 * HOUR],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(hour < VISITOR_HOUR && day < VISITOR_DAY)
}

fn to_customer(
    c: &Connection,
    e: &Entry,
    mail: &str,
    by: &Origin,
    due: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    // A public booking's mail goes to the address typed for it, a staff booking's to the contact.
    let (address, token, zone, place): (Option<String>, Option<String>, Option<String>, String) = c
        .query_row(
            "SELECT coalesce(b.email, k.email), b.token, b.visitor_zone, coalesce(t.place, '')
             FROM bookings b JOIN contacts k ON k.id = b.contact_id
             LEFT JOIN booking_types t ON t.id = b.type_id WHERE b.id = ?1",
            [e.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    let Some(address) = address else {
        return Ok(());
    };
    let Some(connection): Option<i64> = email::active(c, "email")?.map(|x| x.id) else {
        return Ok(());
    };
    if !room(c, by, now)? {
        return Ok(());
    }
    let tz = zone_of(c, zone.as_deref())?;
    let (word, said) = match mail {
        "booked" => ("Booked", "Your booking is confirmed."),
        "moved" => ("Rescheduled", "Your booking has a new time."),
        _ => ("Cancelled", "Your booking is cancelled."),
    };
    let mut body = format!(
        "{said}\n\n{}\n{}",
        e.type_name,
        calendar::moment(e.start, &tz)
    );
    if !place.is_empty() {
        body += &format!("\nWhere: {place}");
    }
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    if !business.is_empty() {
        body += &format!("\n\n{business}");
    }
    body += &match token {
        Some(_) if mail == "cancelled" => format!("\n\nBook again: {MANAGE}"),
        Some(_) => format!("\n\nChange or cancel: {MANAGE}"),
        None if mail == "cancelled" => String::new(),
        None => "\n\nTo change or cancel, reply to this email.".to_owned(),
    };
    // An agent's booking waits for a person, as its workflow mail would.
    let waits = by.cause == "agent";
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, connection_id, our_id, to_addr, subject, body,
           state, waiting_reason, author, created_at, due_at, booking_id, booking_mail, booking_revision, booking_at)
         VALUES (?1, 'email', 'out', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            e.contact_id,
            connection,
            email::random_token(),
            address,
            send::one_line(&format!("{word}: {}", e.type_name), 200),
            body,
            if waits { "waiting" } else { "queued" },
            waits.then_some("agent"),
            if by.cause == "form" {
                "calendar:visitor"
            } else {
                "calendar:staff"
            },
            now,
            due,
            e.id,
            mail,
            e.revision,
            e.start
        ],
    )?;
    Ok(())
}

/// A sent or maybe-sent notice counts toward the day's limit as any email does: a row no screen
/// shows.
pub(crate) fn counted(c: &Connection, notice: i64, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO messages (channel, direction, to_addr, body, state, author, created_at, sent_at)
         SELECT 'email', 'out', to_addr, '', 'discarded', 'calendar:notice', ?2, ?2
         FROM booking_notices WHERE id = ?1",
        params![notice, now],
    )?;
    Ok(())
}

/// The zone a booking's customer picked their time in, else the business's.
pub(crate) fn zone_of(c: &Connection, named: Option<&str>) -> rusqlite::Result<TimeZone> {
    Ok(match named.and_then(|z| TimeZone::get(z).ok()) {
        Some(tz) => tz,
        None => calendar::zone(c)?,
    })
}

#[allow(clippy::too_many_arguments)]
fn to_person(
    c: &Connection,
    e: &Entry,
    to: &str,
    mail: &str,
    said: &str,
    by: &Origin,
    due: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    if !room(c, by, now)? {
        return Ok(());
    }
    let word = match mail {
        "new" => "New booking",
        "moved" => "Booking moved",
        _ => "Booking cancelled",
    };
    let body = format!(
        "{said}\n\n{}\n{}\n\nSee it: {}/calendar/bookings/{}",
        e.type_name,
        calendar::moment(e.start, &calendar::zone(c)?),
        db::setting(c, ORIGIN)?.unwrap_or_default(),
        e.id
    );
    c.execute(
        "INSERT OR IGNORE INTO booking_notices
           (booking_id, mail, revision, to_addr, subject, body, visitor, due_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            e.id,
            mail,
            e.revision,
            to,
            send::one_line(&format!("{word}: {}", e.type_name), 200),
            body,
            by.cause == "form",
            due,
            now
        ],
    )?;
    Ok(())
}

/// Whether the customer's email about this booking as it now stands is on its way, as far as
/// anyone may tell a stranger: only what holds for every address counts, so a public page never
/// says who has opted out.
pub fn emailing(c: &Connection, id: i64, now: i64) -> rusqlite::Result<bool> {
    let state: Option<String> = c
        .query_row(
            // About the time it has now, and the cancellation once cancelled: a change of person
            // alone writes the customer nothing new.
            "SELECT m.state || ' ' || coalesce(m.error_code, '') FROM messages m JOIN bookings b
               ON b.id = m.booking_id AND b.start_at = m.booking_at
               AND (m.booking_mail = 'cancelled') = (b.cancelled_at IS NOT NULL)
             WHERE m.booking_id = ?1 ORDER BY m.id DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match state.as_deref().and_then(|s| s.split_once(' ')) {
        None | Some(("discarded", _)) => false,
        Some(("sent" | "delivered" | "sending" | "unconfirmed" | "waiting", _)) => true,
        Some((_, "daily_limit" | "no_connection" | "bad_key")) => false,
        Some(_) => {
            email::active(c, "email")?.is_some_and(|x| x.state == "connected")
                && sent_today(c, now)? < send::daily_limit(c)?
        }
    })
}

/// Whether the customer's email about this booking as it now stands is a visitor's, held back as
/// the address has had its three a day.
pub fn held(c: &Connection, id: i64, now: i64) -> rusqlite::Result<bool> {
    let latest: Option<(i64, String, bool)> = c
        .query_row(
            "SELECT m.id, m.to_addr, m.author = 'calendar:visitor' FROM messages m JOIN bookings b
               ON b.id = m.booking_id AND b.start_at = m.booking_at
               AND (m.booking_mail = 'cancelled') = (b.cancelled_at IS NOT NULL)
             WHERE m.booking_id = ?1 ORDER BY m.id DESC LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match latest {
        Some((own, address, true)) => visitor_over(c, own, &address, now),
        _ => Ok(false),
    }
}

/// Booking emails visitors cause stop at three a day to one address (owner, 10 Dec). Every one
/// made before `own` counts, sent or not, so the answer is the same whether the address opted out.
pub(crate) fn visitor_over(
    c: &Connection,
    own: i64,
    address: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT count(*) >= ?4 FROM messages WHERE author = 'calendar:visitor' AND id < ?1
           AND lower(to_addr) = lower(?2) AND created_at > ?3",
        params![own, address, now - send::DAY, send::PER_CONTACT_DAY],
        |r| r.get(0),
    )
}

fn sent_today(c: &Connection, now: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM messages WHERE sent_at > ?1 AND channel = 'email' AND direction = 'out'",
        [now - send::DAY],
        |r| r.get(0),
    )
}

/// What a person's change to this booking will not email, and why, to say on the spot. `told`:
/// the customer was meant to hear. A provider that fails later shows on the booking and Today.
pub fn unsent(c: &Connection, id: i64, told: bool, now: i64) -> rusqlite::Result<Vec<String>> {
    let Some(e) = calendar::entry(c, id)?.filter(|e| e.contact_id.is_some()) else {
        return Ok(Vec::new());
    };
    let Some(connection) = email::active(c, "email")? else {
        // Only where an email was asked for: unticked, nothing was expected to go.
        return Ok(told
            .then(|| "No email was sent: email isn't connected.".into())
            .into_iter()
            .collect());
    };
    if e.end <= now {
        return Ok(vec![
            "No email was sent: this booking is already over.".into(),
        ]);
    }
    let rows: Vec<(Option<String>, String, String, String, bool)> = c
        .prepare(
            "SELECT NULL, booking_mail, to_addr, state || ' ' || coalesce(error_code, ''),
               due_at IS NULL FROM messages WHERE booking_id = ?1 AND booking_revision = ?2
             UNION ALL SELECT coalesce(nullif(s.name, ''), n.to_addr), n.mail, n.to_addr,
               n.state || ' ' || coalesce(n.error_code, ''), n.due_at IS NULL
             FROM booking_notices n LEFT JOIN staff s ON s.email = n.to_addr
             WHERE n.booking_id = ?1 AND n.revision = ?2",
        )?
        .query_map(params![id, e.revision], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut said = Vec::new();
    if told && !rows.iter().any(|r| r.0.is_none()) {
        let address: Option<String> = c.query_row(
            "SELECT coalesce(b.email, k.email) FROM bookings b JOIN contacts k ON k.id = b.contact_id
             WHERE b.id = ?1",
            [id],
            |r| r.get(0),
        )?;
        if address.is_none() {
            said.push("The customer wasn't emailed: this contact has no email address.".into());
        }
    }
    // shortcut: of the day's limit, only this change's own mail is counted ahead of itself; mail
    // already queued for others is not. A refusal then still shows on the booking and Today.
    let mut going = sent_today(c, now)?;
    for (person, mail, address, state, held) in rows {
        let (state, code) = state.split_once(' ').unwrap_or((&state, ""));
        let why = match state {
            "failed" => Some((false, send::reason("email", code))),
            "queued" if held => Some((
                true,
                "sending is paused until an admin presses Resume on the Dashboard",
            )),
            "queued" if connection.state != "connected" => {
                Some((true, "email needs attention under Settings, Email"))
            }
            "queued" => match send::booking_refusal(c, &address, now)? {
                Some(r) => Some((false, send::reason("email", r.code()))),
                None if going >= send::daily_limit(c)? => {
                    Some((false, send::reason("email", "daily_limit")))
                }
                None => {
                    going += 1;
                    None
                }
            },
            _ => None,
        };
        let Some((waits, why)) = why else {
            continue;
        };
        let what = match (person, mail.as_str()) {
            (Some(name), _) => format!("The email to {name}"),
            (None, "booked") => "The confirmation to the customer".into(),
            (None, "moved") => "The new time email to the customer".into(),
            (None, _) => "The cancellation email to the customer".into(),
        };
        let not = if waits {
            "has not been sent yet"
        } else {
            "was not sent"
        };
        // Mid-sentence, as every reason starts with a plain word.
        let mut why = why.to_owned();
        why[..1].make_ascii_lowercase();
        said.push(format!("{what} {not}: {why}."));
    }
    Ok(said)
}

/// The booking's emails, sent or refused, oldest first: what each was and what happened.
pub fn lines(c: &Connection, id: i64) -> rusqlite::Result<Vec<(String, String)>> {
    let mut st = c.prepare_cached(
        "SELECT what, state, coalesce(error_code, ''), at FROM (
           SELECT 'To the customer: ' || CASE booking_mail WHEN 'booked' THEN 'booked'
               WHEN 'moved' THEN 'new time' ELSE 'cancelled' END AS what,
             state, error_code, coalesce(sent_at, created_at) AS at, created_at, 0 AS staff, id
           FROM messages WHERE booking_id = ?1
           UNION ALL SELECT 'To ' || coalesce(nullif(s.name, ''), n.to_addr) || ': ' ||
               CASE n.mail WHEN 'new' THEN 'new booking' WHEN 'moved' THEN 'moved' ELSE 'cancelled' END,
             n.state, n.error_code, coalesce(n.sent_at, n.created_at), n.created_at, 1, n.id
           FROM booking_notices n LEFT JOIN staff s ON s.email = n.to_addr WHERE n.booking_id = ?1)
         WHERE state != 'discarded' ORDER BY created_at, staff, id",
    )?;
    let tz = calendar::zone(c)?;
    st.query_map([id], |r| {
        let (what, state, code, at): (String, String, String, i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let happened = match state.as_str() {
            "sent" | "delivered" => format!("Sent {}", calendar::moment(at, &tz)),
            "queued" | "sending" => "Waiting to send".to_owned(),
            "waiting" => "Waiting for you on the Dashboard".to_owned(),
            "unconfirmed" => "May not have sent".to_owned(),
            _ => format!("Not sent: {}", send::reason("email", &code)),
        };
        Ok((what, happened))
    })?
    .collect()
}

/// A person resumed after a restore: held mail goes, except about a booking already begun.
pub fn resumed(c: &Connection, now: i64) -> rusqlite::Result<()> {
    for table in ["messages", "booking_notices"] {
        c.execute(
            &format!(
                "UPDATE {table} SET state = 'discarded' WHERE state = 'queued' AND due_at IS NULL
                   AND booking_id IN (SELECT id FROM bookings WHERE start_at <= ?1)"
            ),
            [now],
        )?;
        c.execute(
            &format!(
                "UPDATE {table} SET due_at = ?1 WHERE state = 'queued' AND due_at IS NULL AND booking_id IS NOT NULL"
            ),
            [now],
        )?;
    }
    Ok(())
}

/// A restore: a notice queued or mid-send may have gone in the time the copy undid, so it is
/// never sent from the copy.
pub fn restored(c: &Connection) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE booking_notices SET state = 'unconfirmed' WHERE state IN ('queued', 'sending')",
        [],
    )?;
    Ok(())
}

pub fn next_due(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(due_at) FROM booking_notices WHERE state = 'queued'",
        [],
        |r| r.get(0),
    )
}
