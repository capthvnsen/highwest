//! "Alert the team": a workflow step that emails or texts the business's own people. They have no
//! contact, which the outbox needs, so alerts wait in `team_alerts`; the one sender (`send.rs`)
//! takes both.
//!
//! A step names people by their number in `staff`, so no address typed in a workflow or written
//! by a contact, a form, a webhook or an agent is ever sent to: where an alert goes is read from
//! `staff` when it goes. Alerts reach no customer, so consent, sending hours and the customers'
//! limits don't hold them, whoever set the run off. What they could do is flood a colleague:
//! each person has an hour's and a day's worth, and outsiders and agents only a share of it.

use crate::web::{clean_note, shown_phone};
use crate::{booking_mail, calendar, db, email_ui, engine, fields, inbox, send, texts, webstep};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashSet;

const HOUR: i64 = 3_600_000;
/// Alerts one person gets on one channel in an hour and a day; more are dropped, and say so.
pub const PER_PERSON: (i64, i64) = (60, 300);
/// How many of those outsiders may cause, and agents.
pub const FROM_OUTSIDE: (i64, i64) = (30, 150);
pub const FROM_AGENTS: (i64, i64) = (10, 50);
pub const MOST_PEOPLE: usize = 10;

/// What an alert may use beside `send::MERGE_FIELDS`.
pub const FIELDS: [&str; 3] = ["full_name", "phone", "email"];
pub const BOOKING_FIELDS: [&str; 5] = [
    "booking_date",
    "booking_time",
    "booking_type",
    "booking_place",
    "booking_notes",
];

#[derive(Clone)]
pub struct Person {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub mobile: Option<String>,
    /// Removed from the business's people since they last opened HighWest.
    pub gone: bool,
}

impl Person {
    pub fn shown(&self) -> &str {
        if self.name.is_empty() {
            &self.email
        } else {
            &self.name
        }
    }
}

/// Everyone who has opened HighWest, by name.
pub fn staff(c: &Connection) -> rusqlite::Result<Vec<Person>> {
    let mut st = c.prepare_cached(
        "SELECT id, email, name, mobile,
                EXISTS (SELECT 1 FROM people p WHERE p.email = s.email)
                  AND NOT EXISTS (SELECT 1 FROM people p WHERE p.email = s.email AND p.removed_at IS NULL)
         FROM staff s ORDER BY name, email",
    )?;
    st.query_map([], |r| {
        Ok(Person {
            id: r.get(0)?,
            email: r.get(1)?,
            name: r.get(2)?,
            mobile: r.get(3)?,
            gone: r.get(4)?,
        })
    })?
    .collect()
}

/// Where an alert to this person goes now, or the code of what stops it.
fn address(
    c: &Connection,
    channel: &str,
    p: &Person,
) -> rusqlite::Result<Result<String, &'static str>> {
    let text = channel == "text";
    let to = if text {
        p.mobile.as_ref()
    } else {
        Some(&p.email)
    };
    let Some(to) = to.filter(|_| !p.gone) else {
        return Ok(Err(if p.gone { "gone" } else { "no_mobile" }));
    };
    let usable = if text {
        texts::textable(to)
    } else {
        email_ui::plain_address(to)
    };
    Ok(if !usable {
        Err("bad_address")
    } else if inbox::opted_out(c, channel, to)? {
        Err("opted_out")
    } else if text && send::asked_stop(c, to)? {
        Err("asked_stop")
    } else {
        Ok(to.clone())
    })
}

fn why(channel: &str, code: &str) -> &'static str {
    match code {
        "gone" => "No longer on the team",
        "no_mobile" => "No mobile number in Settings",
        "opted_out" if channel == "text" => "They texted STOP",
        "too_many" => "Too many alerts at once",
        "late" => "More than a day late",
        "stopped" => "The workflow was stopped first",
        "booking" => "The booking changed or began first",
        "restore" => "It was from before a restore",
        code => send::reason(channel, code),
    }
}

// ---- What a step may hold -------------------------------------------------------------------

/// Whether a booking can start this workflow, so there is one to tell about.
pub fn booked(def: &Value) -> bool {
    def["triggers"].as_array().is_some_and(|ts| {
        ts.iter().any(|t| {
            t["type"]
                .as_str()
                .is_some_and(|k| k.starts_with("booking_"))
        })
    })
}

/// The people a step names, in its order.
pub fn chosen(n: &Value) -> Vec<i64> {
    n["people"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

/// What is wrong with an "Alert the team" step. `here` holds the values set on every way to it.
pub fn problem(
    c: &Connection,
    def: &Value,
    n: &Value,
    here: &HashSet<&str>,
) -> rusqlite::Result<Option<&'static str>> {
    let Some(channel @ ("email" | "text")) = n["channel"].as_str() else {
        return Ok(Some("Pick email or text."));
    };
    let text = channel == "text";
    if !engine::connected(c, channel)? {
        return Ok(Some(if text {
            "Connect texts first."
        } else {
            "Connect email first."
        }));
    }
    let ids = chosen(n);
    let rows = n["people"].as_array().map_or(0, Vec::len);
    if !n["people"].is_null() && !n["people"].is_array()
        || rows != ids.len()
        || !n["toOwner"].is_null() && !n["toOwner"].is_boolean()
    {
        return Ok(Some(
            "Name people by their id, and toOwner as true or false.",
        ));
    }
    if ids.is_empty() && n["toOwner"] != true {
        return Ok(Some("Pick who gets this alert."));
    }
    if ids.len() > MOST_PEOPLE {
        return Ok(Some("Pick at most 10 people."));
    }
    let staff = staff(c)?;
    for id in ids {
        match staff.iter().find(|p| p.id == id && !p.gone) {
            None => return Ok(Some("Someone this alert goes to is gone. Pick again.")),
            Some(p) if text && p.mobile.is_none() => return Ok(Some(NO_MOBILE)),
            Some(_) => {}
        }
    }
    let (subject, body) = (
        n["subject"].as_str().unwrap_or(""),
        n["body"].as_str().unwrap_or(""),
    );
    let most = if text { 1600 } else { 10_000 };
    if !text && subject.trim().is_empty() {
        return Ok(Some("Add a subject."));
    }
    if !text && subject.chars().count() > 200 {
        return Ok(Some("Add a subject under 200 characters."));
    }
    if body.trim().is_empty() {
        return Ok(Some("Write the message."));
    }
    if body.chars().count() > most || text && texts::segments(body).1 > texts::MAX_SEGMENTS {
        return Ok(Some("Write a shorter message."));
    }
    let used = if text {
        body.to_owned()
    } else {
        format!("{subject}\n{body}")
    };
    if !booked(def)
        && BOOKING_FIELDS
            .iter()
            .any(|f| used.contains(&format!("{{{f}}}")))
    {
        return Ok(Some("The booking values need a booking trigger."));
    }
    let custom = fields::usable(c, &[&used])?;
    let known = webstep::filled(
        &used,
        here.iter()
            .copied()
            .chain(FIELDS)
            .chain(BOOKING_FIELDS)
            .chain(custom.iter().map(String::as_str)),
    );
    Ok(send::unknown_fields(&known).then_some(
        "Use only {full_name}, {first_name}, {last_name}, {phone}, {email}, {company}, {owner_name}, {business_name}, {review_link}, {booking_date}, {booking_time}, {booking_type}, {booking_place}, {booking_notes}, a saved value or a custom field, like {field.size}.",
    ))
}

pub const NO_MOBILE: &str = "Add a mobile number for everyone this texts.";

// ---- The step -------------------------------------------------------------------------------

/// A contact's full name, phone and email as a message may show them (`FIELDS`).
pub(crate) fn who(contact: &db::Contact) -> [String; 3] {
    let (first, last) = (
        send::merge_value(&contact.first_name),
        send::merge_value(&contact.last_name),
    );
    let phone = contact.phone.as_deref().unwrap_or("");
    let email = contact.email.as_deref().unwrap_or("");
    [
        format!("{first} {last}").trim().to_owned(),
        send::one_line(&shown_phone(phone), 60),
        if email_ui::plain_address(email) {
            email.to_owned()
        } else {
            String::new()
        },
    ]
}

/// The contact's and the booking's details for an alert. What a stranger may have typed is one
/// line and never a link; an address or a number is only ever that contact's own.
pub(crate) fn values(
    c: &Connection,
    run_id: i64,
    contact: &db::Contact,
) -> rusqlite::Result<Vec<(&'static str, String)>> {
    let mut out = send::values_for(c, contact)?;
    out.retain(|(name, _)| *name != "booking_time");
    let [name, phone, email] = who(contact);
    out.push((
        "full_name",
        if name.is_empty() {
            "No name".into()
        } else {
            name
        },
    ));
    out.push(("phone", phone));
    out.push(("email", email));
    let booking: Option<(i64, String, String, String)> = c
        .query_row(
            "SELECT b.start_at, coalesce(t.name, ''), coalesce(t.place, ''), coalesce(b.note, '')
             FROM runs r JOIN bookings b ON b.id = r.booking_id
             LEFT JOIN booking_types t ON t.id = b.type_id WHERE r.id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let [mut date, mut time, mut kind, mut place, mut notes] =
        <[String; BOOKING_FIELDS.len()]>::default();
    if let Some((start, booked, at, note)) = booking {
        // On the business's clock: a customer's own zone is for the customer's messages.
        let start = calendar::zoned(start, &calendar::zone(c)?);
        date = start.strftime("%a %-d %b %Y").to_string();
        time = start.strftime("%-I:%M %p %Z").to_string();
        // An admin's own words, so a place may be a link.
        kind = send::one_line(&booked, 200);
        place = send::one_line(&at, 200);
        notes = send::merge_upto(&send::one_line(&note, 200), 200);
        if notes.is_empty() && !note.trim().is_empty() {
            notes = "Has a link. Open the booking to read it.".into();
        }
    }
    out.extend(
        BOOKING_FIELDS
            .into_iter()
            .zip([date, time, kind, place, notes]),
    );
    Ok(out)
}

/// The words of one alert, its subject and body, with the way to the contact at the end.
fn words(
    c: &Connection,
    run_id: i64,
    n: &Value,
    contact: &db::Contact,
) -> rusqlite::Result<(String, String)> {
    let custom = fields::merged(c, contact.id)?;
    let mut values: Vec<(&str, String)> = values(c, run_id, contact)?;
    values.extend(custom.iter().map(|(k, v)| (k.as_str(), v.clone())));
    let of = |key: &str| send::render(n[key].as_str().unwrap_or(""), &values);
    let text = n["channel"] == "text";
    let mut body = clean_note(&of("body"));
    // The person a test makes up has no page.
    let link = match db::setting(c, booking_mail::ORIGIN)? {
        Some(origin) if !origin.is_empty() && contact.id > 0 => {
            format!("\n\nOpen in HighWest: {origin}/contacts/{}", contact.id)
        }
        _ => String::new(),
    };
    if text {
        body = body.chars().take(1600).collect();
        while texts::segments(&format!("{body}{link}")).1 > texts::MAX_SEGMENTS {
            body.pop();
        }
        return Ok((String::new(), (body + &link).trim_start().to_owned()));
    }
    let room = send::BODY_MAX - link.chars().count();
    let body: String = body.chars().take(room).collect();
    let subject = match send::one_line(&of("subject"), 200) {
        s if s.is_empty() => "Alert from HighWest".into(),
        s => s,
    };
    Ok((subject, (body + &link).trim_start().to_owned()))
}

/// What each step of a run told the team, by step: who, the subject and the words. Everyone a
/// step alerts gets the same.
pub fn said(c: &Connection, run_id: i64) -> rusqlite::Result<Value> {
    let mut st = c.prepare_cached(
        "SELECT a.node_id, group_concat(coalesce(nullif(s.name, ''), a.person), ', '),
                max(a.subject), max(a.body)
         FROM team_alerts a LEFT JOIN staff s ON s.email = a.person
         WHERE a.run_id = ?1 GROUP BY a.node_id",
    )?;
    let rows = st.query_map([run_id], |r| {
        let said = json!({
            "to": r.get::<_, String>(1)?,
            "subject": r.get::<_, String>(2)?,
            "body": r.get::<_, String>(3)?,
        });
        Ok((r.get::<_, String>(0)?, said))
    })?;
    Ok(Value::Object(rows.collect::<rusqlite::Result<_>>()?))
}

/// Whether this person has had their share of alerts on this channel.
fn full(
    c: &Connection,
    person: &str,
    channel: &str,
    cause: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let (all, theirs): ((i64, i64), (i64, i64)) = c
        .prepare_cached(
            "SELECT count(*) FILTER (WHERE created_at > ?4), count(*),
                    count(*) FILTER (WHERE created_at > ?4 AND cause = ?3), count(*) FILTER (WHERE cause = ?3)
             FROM team_alerts WHERE person = ?1 AND channel = ?2 AND created_at > ?5
               AND coalesce(error_code, '') != 'too_many'",
        )?
        .query_row(
            params![person, channel, cause, now - HOUR, now - send::DAY],
            |r| Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?))),
        )?;
    let share = match cause {
        "agent" => FROM_AGENTS,
        "outside" => FROM_OUTSIDE,
        _ => PER_PERSON,
    };
    let over = |had: (i64, i64), most: (i64, i64)| had.0 >= most.0 || had.1 >= most.1;
    Ok(over(all, PER_PERSON) || over(theirs, share))
}

/// Queues one alert for each person the step names, or says why it is skipped. The caller
/// records the step, then calls `tell`.
#[allow(clippy::too_many_arguments)]
pub fn step(
    c: &Connection,
    run_id: i64,
    node_id: &str,
    cause: &str,
    due_at: i64,
    n: &Value,
    contact: &db::Contact,
    now: i64,
) -> rusqlite::Result<Option<&'static str>> {
    let channel = if n["channel"] == "text" {
        "text"
    } else {
        "email"
    };
    // Old news helps nobody, and one from before a restore may have gone already.
    if now - due_at > send::DAY {
        return Ok(Some(why(channel, "late")));
    }
    let restored = db::setting(c, engine::RESTORED_AT)?.and_then(|v| v.parse::<i64>().ok());
    if restored.is_some_and(|at| due_at <= at) {
        return Ok(Some(why(channel, "restore")));
    }
    if send::connection_id(c, channel)?.is_none() {
        return Ok(Some(why(channel, "no_connection")));
    }
    let ids = chosen(n);
    let owner = contact
        .owner_email
        .as_ref()
        .filter(|_| n["toOwner"] == true);
    let to: Vec<Person> = staff(c)?
        .into_iter()
        .filter(|p| ids.contains(&p.id) || owner == Some(&p.email))
        .collect();
    if to.is_empty() {
        return Ok(Some("Nobody to alert: the contact has no owner"));
    }
    let (subject, body) = words(c, run_id, n, contact)?;
    if body.is_empty() {
        return Ok(Some("The alert came out empty"));
    }
    let (held, public, released, actor): (bool, bool, bool, String) = c.query_row(
        "SELECT r.held IS 1, EXISTS (SELECT 1 FROM bookings b WHERE b.id = r.booking_id AND b.source = 'public'),
                r.drafts_only IS 1, e.actor
         FROM runs r JOIN events e ON e.id = r.event_id WHERE r.id = ?1",
        [run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let cause = match cause {
        // A key an admin made by hand is the business's own system, not an agent: a stranger's
        // share. Not when something else moved the run on since, for who isn't kept.
        "agent" if !held && !released && fields::trusted(c, &actor)? => "outside",
        "agent" => "agent",
        _ if held => "agent",
        "form" | "inbound" => "outside",
        "system" if public => "outside",
        _ => "team",
    };
    for p in to {
        let (address, code) = match address(c, channel, &p)? {
            Ok(_) if full(c, &p.email, channel, cause, now)? => (String::new(), Some("too_many")),
            Ok(address) => (address, None),
            Err(code) => (String::new(), Some(code)),
        };
        c.execute(
            "INSERT INTO team_alerts (run_id, node_id, channel, person, to_addr, subject, body, cause, state,
               error_code, due_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            params![
                run_id,
                node_id,
                channel,
                p.email,
                address,
                subject,
                // Nobody reads a dropped one, and a flood drops many.
                if code == Some("too_many") { "" } else { &body },
                cause,
                if code.is_some() { "failed" } else { "queued" },
                code,
                now
            ],
        )?;
    }
    Ok(None)
}

/// Writes what became of a step's alerts into the run's own record of the step.
pub fn tell(c: &Connection, run_id: i64, node_id: &str) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, String, String)> = c
        .prepare_cached(
            "SELECT coalesce(nullif(s.name, ''), a.person), a.state, coalesce(a.error_code, ''), a.channel
             FROM team_alerts a LEFT JOIN staff s ON s.email = a.person
             WHERE a.run_id = ?1 AND a.node_id = ?2 ORDER BY a.id",
        )?
        .query_map(params![run_id, node_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut failed = false;
    // What didn't go is said first: a long list is cut at its end.
    let mut said: Vec<(u8, &str, String, Vec<String>)> = Vec::new();
    for (name, state, code, channel) in rows {
        let (rank, before, after) = match state.as_str() {
            "queued" | "sending" => (2, "Sending to", String::new()),
            "sent" => (3, "Sent to", String::new()),
            "unconfirmed" => (1, "Not sure it reached", String::new()),
            _ => (0, "Not sent to", format!(": {}", why(&channel, &code))),
        };
        failed |= rank < 2;
        let name = send::one_line(&name, 60);
        match said.iter_mut().find(|s| s.1 == before && s.2 == after) {
            Some(same) => same.3.push(name),
            None => said.push((rank, before, after, vec![name])),
        }
    }
    said.sort_by_key(|s| s.0);
    let result = said
        .iter()
        .map(|(_, before, after, names)| format!("{before} {}{after}", names.join(", ")))
        .collect::<Vec<_>>()
        .join(". ");
    c.execute(
        "UPDATE run_steps SET state = ?1, result = ?2 WHERE run_id = ?3 AND node_id = ?4",
        params![
            if failed { "failed" } else { "done" },
            send::one_line(&result, 200),
            run_id,
            node_id
        ],
    )?;
    Ok(())
}

// ---- The queue ------------------------------------------------------------------------------

/// Ends every alert `which` picks that has not gone, and says so on its run. How many there were.
fn drop_queued(
    c: &Connection,
    which: &str,
    args: impl rusqlite::Params,
    state: &str,
    code: &str,
) -> rusqlite::Result<usize> {
    let ended: Vec<i64> = c
        .prepare(&format!(
            "UPDATE team_alerts SET state = '{state}', error_code = '{code}' WHERE {which} RETURNING id"
        ))?
        .query_map(args, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &ended {
        told(c, *id)?;
    }
    Ok(ended.len())
}

/// `tell` for the step one alert belongs to.
pub(crate) fn told(c: &Connection, id: i64) -> rusqlite::Result<()> {
    let (run, node): (i64, String) = c.query_row(
        "SELECT run_id, node_id FROM team_alerts WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    tell(c, run, &node)
}

/// A run stopped, or every run of a workflow turned off: nothing it queued goes any more.
pub fn stop(c: &Connection, run_id: i64, workflow_id: i64) -> rusqlite::Result<usize> {
    drop_queued(
        c,
        "state = 'queued' AND run_id IN (SELECT id FROM runs WHERE id = ?1 OR workflow_id = ?2)",
        [run_id, workflow_id],
        "discarded",
        "stopped",
    )
}

pub(crate) fn no_connection(c: &Connection, channel: &str) -> rusqlite::Result<()> {
    drop_queued(
        c,
        "state = 'queued' AND channel = ?1",
        [channel],
        "failed",
        "no_connection",
    )?;
    Ok(())
}

/// After a restore: the copy may predate sends that happened since, so none of these go.
pub(crate) fn restored(c: &Connection) -> rusqlite::Result<()> {
    drop_queued(
        c,
        "state IN ('queued', 'sending')",
        [],
        "unconfirmed",
        "restore",
    )?;
    Ok(())
}

pub(crate) fn next_due(c: &Connection, channel: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        &format!(
            "SELECT min(due_at) FROM team_alerts WHERE state = 'queued' AND channel = ?1 AND NOT {}",
            engine::on_hold("team_alerts.run_id")
        ),
        [channel],
        |r| r.get(0),
    )
}

pub(crate) struct Next {
    pub id: i64,
    pub to: String,
    pub subject: String,
    pub body: String,
}

/// The next alert that may go now, marked `sending`. For `send::take`, inside its transaction,
/// once the channel is ready to send.
pub(crate) fn take(c: &Connection, channel: &str, now: i64) -> rusqlite::Result<Option<Next>> {
    drop_queued(
        c,
        "state = 'queued' AND channel = ?1 AND created_at < ?2",
        params![channel, now - send::DAY],
        "failed",
        "late",
    )?;
    // Written for before a booking that has since begun, moved or been cancelled.
    drop_queued(
        c,
        "state = 'queued' AND channel = ?1 AND EXISTS (SELECT 1 FROM runs r
           WHERE r.id = team_alerts.run_id AND r.booking_by IS NOT NULL
             AND (r.booking_by <= ?2 OR NOT EXISTS (SELECT 1 FROM bookings b
               WHERE b.id = r.booking_id AND b.cancelled_at IS NULL AND b.start_at = r.booking_by)))",
        params![channel, now],
        "discarded",
        "booking",
    )?;
    loop {
        let next: Option<(i64, String, String, String)> = c
            .query_row(
                &format!(
                    "SELECT id, person, subject, body FROM team_alerts
                     WHERE state = 'queued' AND channel = ?1 AND due_at <= ?2 AND NOT {}
                     ORDER BY due_at, id LIMIT 1",
                    engine::on_hold("team_alerts.run_id")
                ),
                params![channel, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, person, subject, body)) = next else {
            return Ok(None);
        };
        // Asked again: they may have been removed, changed number or texted STOP since.
        let to = match staff(c)?.iter().find(|p| p.email == person) {
            Some(p) => address(c, channel, p)?,
            None => Err("gone"),
        };
        match to {
            Ok(to) => {
                c.execute(
                    "UPDATE team_alerts SET state = 'sending', to_addr = ?1, sent_at = ?2, attempt = attempt + 1
                     WHERE id = ?3",
                    params![to, now, id],
                )?;
                return Ok(Some(Next {
                    id,
                    to,
                    subject,
                    body,
                }));
            }
            Err(code) => {
                drop_queued(c, "id = ?1", [id], "failed", code)?;
            }
        }
    }
}

/// The newest run in the last day whose alert didn't reach everyone, for Today.
pub fn missed(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT max(run_id) FROM team_alerts
         WHERE created_at > ?1 AND state IN ('failed', 'unconfirmed')",
        [now - send::DAY],
        |r| r.get(0),
    )
}
