//! Testing a workflow with one contact. The real engine and the real
//! sender's checks run on a throwaway copy, in memory, of the few rows they read. So no rule is
//! written twice, the database is only read, and no provider is ever called: nothing here makes
//! the call that would send.

use crate::db::Origin;
use crate::email::{Endpoints, SealKey};
use crate::{db, engine, send, webstep};
use rusqlite::{Connection, OptionalExtension, Params, params, types::Value as Sql};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ops::Deref;

/// Far more turns than 50 steps and their messages can take; only a fault could reach it.
const TURNS: usize = 1_000;

/// The number of a test's run, far past any real one. The copy holds real messages, to count
/// against the limits, each under its run's number: none of them may read as the test's own.
const RUN: i64 = 1 << 62;

pub struct Ask<'a> {
    pub workflow: i64,
    /// The draft or a published version, its lines sound (`engine::lines_start`).
    pub definition: &'a Value,
    /// None is the sample person, who is never saved.
    pub contact: Option<i64>,
    /// The trigger the run is tried as.
    pub trigger: &'a str,
    pub actor: &'a str,
    /// Waits for a reply or for something to happen that are tried as answered; the others
    /// run out of time.
    pub replied: &'a HashSet<String>,
    /// Steps the test may not run, because they have a problem.
    pub stop_at: &'a HashMap<String, Vec<String>>,
}

pub struct Message {
    pub channel: String,
    pub to: String,
    pub subject: String,
    pub body: String,
    /// `sent` here means it would be sent.
    pub state: String,
    pub error: Option<String>,
    pub sent_at: Option<i64>,
    #[cfg_attr(not(test), allow(dead_code))] // Compared with the real run below.
    pub waiting_reason: Option<String>,
}

pub struct Step {
    pub node: String,
    /// What the run history would hold for this step once the run is over.
    pub state: String,
    pub result: String,
    /// When it would run.
    pub at: i64,
    /// When a wait would end by itself.
    pub until: Option<i64>,
    /// The due day of the task it would add.
    pub due: Option<String>,
    /// Why its message would wait on Today, in Today's words.
    pub waits: Option<String>,
    pub message: Option<Message>,
    /// The step as it read for this run, its saved values put in.
    pub shown: Value,
    /// What a web request would send. Header values are never read.
    pub request: Option<Request>,
}

pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<String>,
    pub body: Option<String>,
    /// The values it would save, from the last test request.
    pub saved: Vec<(String, String)>,
}

#[derive(Debug, PartialEq)]
pub enum End {
    Finished,
    StoppedByStep,
    /// The walk reached a step with a problem.
    Problem(String),
    Failed,
}

pub struct Walk {
    pub steps: Vec<Step>,
    pub end: End,
}

/// The real database while a test reads it: SQLite itself refuses every write until this is
/// dropped, however the reading ends.
pub struct ReadOnly<'a>(&'a Connection);

impl<'a> ReadOnly<'a> {
    pub fn new(real: &'a Connection) -> rusqlite::Result<Self> {
        real.pragma_update(None, "query_only", true)?;
        Ok(ReadOnly(real))
    }
}

impl Deref for ReadOnly<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.0
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        // Only a broken connection refuses this, and then nothing could be written anyway.
        let _ = self.0.pragma_update(None, "query_only", false);
    }
}

/// Rows of one table, on their way from the real database into the copy.
struct Rows {
    table: &'static str,
    columns: Vec<String>,
    rows: Vec<Vec<Sql>>,
}

fn read(
    real: &ReadOnly,
    table: &'static str,
    filter: &str,
    args: impl Params,
) -> rusqlite::Result<Rows> {
    let mut st = real.prepare(&format!("SELECT * FROM {table} WHERE {filter}"))?;
    let columns: Vec<String> = st.column_names().map(str::to_owned).collect();
    let n = columns.len();
    let rows = st
        .query_map(args, |r| (0..n).map(|i| r.get(i)).collect())?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Rows {
        table,
        columns,
        rows,
    })
}

fn put(to: &Connection, from: Rows) -> rusqlite::Result<()> {
    let mut write = to.prepare(&format!(
        "INSERT OR REPLACE INTO {} ({}) VALUES ({})",
        from.table,
        from.columns.join(", "),
        vec!["?"; from.columns.len()].join(", ")
    ))?;
    for row in from.rows {
        write.execute(rusqlite::params_from_iter(row))?;
    }
    Ok(())
}

// Each read goes through an index: a plain OR here read every message ever sent, on every test.
const OPT_OUTS: &str = "channel IN ('email', 'text') AND address IN (?1, ?2)";
/// What the limits, the flood bound and "may be asking you to stop" count.
const MESSAGES: &str = "id IN (
    SELECT id FROM messages WHERE direction = 'out' AND sent_at > ?1
    UNION ALL SELECT id FROM messages WHERE state IN ('waiting', 'unconfirmed') AND state = 'waiting'
    UNION ALL SELECT id FROM messages WHERE by_stranger = 1 AND created_at > ?1
    UNION ALL SELECT id FROM messages
      WHERE flag = 'asked_stop' AND flag_done_at IS NULL AND from_addr IN (?2, ?3))";
const COUNTED: &str = "id IN (SELECT run_id FROM messages
    WHERE state IN ('waiting', 'unconfirmed') AND state = 'waiting')";

/// Everything a test takes from the real database: its shape, and only the rows a run for this
/// contact reads.
pub struct Taken {
    /// Each statement of the shape, and whether it is a trigger.
    schema: Vec<(bool, String)>,
    tables: Vec<Rows>,
    /// When the test starts; the sample person is -1.
    start: i64,
    contact: i64,
    /// What a webhook's example would have saved, so no post is needed.
    posted: Map<String, Value>,
}

/// The only part of a test that touches the real database, so the only part others wait for.
pub fn take(real: &ReadOnly, ask: &Ask, start: i64) -> rusqlite::Result<Taken> {
    let schema: Vec<(bool, String)> = real
        .prepare(
            "SELECT type = 'trigger', sql FROM sqlite_schema
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite@_%' ESCAPE '@'
               AND name NOT IN (SELECT name FROM pragma_table_list WHERE type = 'shadow')
             ORDER BY rowid",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tables = Vec::new();
    for table in [
        "settings",
        "staff",
        "people",
        "pipelines",
        "stages",
        "connections",
        "inbox_state",
    ] {
        tables.push(read(real, table, "1", [])?);
    }
    tables.push(read(real, "workflows", "id = ?1", [ask.workflow])?);
    tables.push(read(
        real,
        "workflow_examples",
        "workflow_id = ?1",
        [ask.workflow],
    )?);
    let (contact, email, phone) = match ask.contact {
        Some(id) => {
            for (table, column) in [
                ("contacts", "id"),
                ("contact_tags", "contact_id"),
                ("contact_fields", "contact_id"),
                ("deals", "contact_id"),
                ("bookings", "contact_id"),
            ] {
                tables.push(read(real, table, &format!("{column} = ?1"), [id])?);
            }
            let k = db::contact(real, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            (id, k.email, k.phone)
        }
        None => (-1, None, None),
    };
    tables.push(read(real, "custom_fields", "1", [])?);
    tables.push(read(real, "opt_outs", OPT_OUTS, params![email, phone])?);
    tables.push(read(
        real,
        "messages",
        MESSAGES,
        params![start - send::DAY, email, phone],
    )?);
    tables.push(read(
        real,
        "team_alerts",
        "created_at > ?1",
        [start - send::DAY],
    )?);
    tables.push(read(real, "runs", COUNTED, [])?);
    tables.push(read(
        real,
        "events",
        &format!("id IN (SELECT event_id FROM runs WHERE {COUNTED})"),
        [],
    )?);
    let posted = crate::flowhook::example_values(real, ask.workflow, ask.definition)?;
    Ok(Taken {
        schema,
        tables,
        start,
        contact,
        posted,
    })
}

/// The throwaway database, in memory, and the run in it to be walked.
fn scratch(taken: Taken, ask: &Ask, seal: &SealKey) -> rusqlite::Result<(Connection, i64)> {
    let Taken {
        schema,
        tables,
        start: now,
        contact,
        posted,
    } = taken;
    let c = Connection::open_in_memory()?;
    c.execute_batch("PRAGMA foreign_keys = OFF;")?;
    for (_, sql) in schema.iter().filter(|(trigger, _)| !trigger) {
        c.execute_batch(sql)?;
    }
    for rows in tables {
        put(&c, rows)?;
    }
    if ask.contact.is_none() {
        c.execute(
            "INSERT INTO contacts (id, first_name, last_name, email, phone, company, source, created_at, updated_at,
               text_consent, text_consent_phone, text_consent_at)
             VALUES (?1, 'Sam', 'Sample', 'sam@example.com', '+12025550100', 'Sample Company', 'manual', ?2, ?2,
               'yes', '+12025550100', ?2)",
            [contact, now],
        )?;
    }
    // Other people's runs are here only to be counted: none of them may move.
    c.execute(
        "UPDATE runs SET state = 'done', ended_at = 0, due_at = NULL, waiting_for = NULL",
        [],
    )?;
    // Nor may their messages go.
    c.execute(
        "UPDATE messages SET state = 'discarded' WHERE state = 'queued'",
        [],
    )?;
    c.execute(
        "UPDATE team_alerts SET state = 'sent' WHERE state IN ('queued', 'sending')",
        [],
    )?;
    // A booking trigger is tried with a pretend booking, a week past the longest wait before it.
    let booking = if ask.trigger.starts_with("booking_") {
        let before = ask.definition["nodes"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, n)| engine::duration_ms(&n["before"]))
            .max()
            .unwrap_or(0);
        let starts = now.saturating_add(before).saturating_add(7 * send::DAY);
        c.execute(
            "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, created_at, updated_at, token, no_show_at)
             VALUES ('booking', 0, 'sample@example.com', ?1, ?2, ?2 + 1800000, 'staff', ?3, ?3, ?4, ?5)",
            params![contact, starts, now, crate::inbox::random_key(), (ask.trigger == "booking_no_show").then_some(now)],
        )?;
        Some(c.last_insert_rowid())
    } else {
        None
    };
    for (_, sql) in schema.iter().filter(|(trigger, _)| *trigger) {
        c.execute_batch(sql)?;
    }

    // The start-up catch-up is taken as done, and a restore pause as lifted.
    c.execute("UPDATE inbox_state SET texts_caught_up_at = ?1", [now])?;
    c.execute(
        "DELETE FROM settings WHERE key IN ('paused_after_restore', 'email_backstop_caught_up_at')",
        [],
    )?;
    // The sender's checks need a key that opens. This one holds nothing and calls nobody.
    let connections: Vec<i64> = c
        .prepare("SELECT id FROM connections WHERE state = 'connected'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in connections {
        c.execute(
            "UPDATE connections SET secret_sealed = ?1 WHERE id = ?2",
            params![seal.seal(id, b"{}"), id],
        )?;
    }

    // Only this workflow is on, so nothing the run does can start another.
    c.execute(
        "INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at)
         VALUES (1, ?1, 1, ?2, ?3, ?4)",
        params![ask.workflow, ask.definition.to_string(), ask.actor, now],
    )?;
    c.execute(
        "UPDATE workflows SET state = 'on', paused_at = NULL, resumed_at = NULL, live_version_id = 1",
        [],
    )?;
    let actor = match ask.trigger {
        "form_submitted" => "form:0",
        "contact_replied" | "call_ended" => "provider",
        "webhook" => "hook:0",
        "website_visited" => "visit",
        "daily" | "booking_ended" => "schedule",
        // A booking a stranger made is the stricter way: their messages are counted.
        "booking_made" | "booking_moved" | "booking_cancelled" => "booking:0",
        _ => ask.actor,
    };
    let cause = Origin::of(actor).cause;
    let data = match ask.trigger {
        "webhook" => json!({ "values": posted }),
        _ => json!({}),
    };
    c.execute(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![ask.trigger, contact, data.to_string(), actor, cause, now],
    )?;
    c.execute(
        "INSERT INTO runs (id, workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at, booking_id)
         VALUES (?8, ?1, 1, ?2, ?3, ?4, 'running', ?5, ?6, ?6, ?7)",
        params![
            ask.workflow,
            contact,
            c.last_insert_rowid(),
            cause,
            engine::lines_start(ask.definition),
            now,
            booking,
            RUN
        ],
    )?;
    let run = c.last_insert_rowid();
    Ok((c, run))
}

struct At {
    state: String,
    node: String,
    due: Option<i64>,
    waiting_for: Option<String>,
    end_reason: Option<String>,
}

fn at(c: &Connection, run: i64) -> rusqlite::Result<At> {
    c.query_row(
        "SELECT state, node_id, due_at, waiting_for, end_reason FROM runs WHERE id = ?1",
        [run],
        |r| {
            Ok(At {
                state: r.get(0)?,
                node: r.get(1)?,
                due: r.get(2)?,
                waiting_for: r.get(3)?,
                end_reason: r.get(4)?,
            })
        },
    )
}

/// Makes what a wait waits for happen to the contact in the copy, through the real writes, so
/// the real engine releases the wait. A form or a booking is a stranger's: the stricter way, for their messages are counted.
fn happen(
    c: &Connection,
    run: i64,
    contact: i64,
    e: &Value,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let kind = e["type"].as_str().unwrap_or("");
    let by = Origin::of(match kind {
        "form_submitted" => "form:0",
        "booking_made" => "booking:0",
        _ => actor,
    });
    let tag = engine::tag_of(&e["tag"]).unwrap_or_default();
    match kind {
        "tag_added" => {
            db::tag_contact_in(c, contact, &tag, true, &by, now)?;
        }
        "deal_moved" => {
            let open: Option<i64> = c
                .query_row(
                    "SELECT id FROM deals WHERE contact_id = ?1 AND closed_at IS NULL
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    [contact],
                    |r| r.get(0),
                )
                .optional()?;
            if let (Some(deal), Some(stage)) = (open, e["stageId"].as_i64()) {
                db::move_deal_in(c, deal, stage, None, None, &by, now)?;
            }
        }
        _ => {}
    }
    // Nothing there to change (the tag was on, no deal to move): the event alone.
    if at(c, run)?.waiting_for.as_deref() == Some("time") {
        let data = json!({ "tag": tag, "toStage": e["stageId"], "formId": e["formId"], "typeId": e["typeId"] });
        db::event(c, kind, contact, None, data.to_string(), &by, now)?;
    }
    Ok(())
}

/// What a web request step would send for this run, filled as the worker fills it.
fn would_ask(
    c: &Connection,
    run: i64,
    contact: i64,
    def: &Value,
    node: &str,
) -> rusqlite::Result<Option<Request>> {
    let n = &def["nodes"][node];
    if n["type"] != "web_request" {
        return Ok(None);
    }
    let Some(contact) = db::contact(c, contact)? else {
        return Ok(None);
    };
    let mut values = webstep::contact_values(c, &contact)?;
    values.extend(webstep::run_values(c, run)?);
    let (url, body) = webstep::fill(n, &webstep::all_names(def), &values);
    Ok(Some(Request {
        method: n["method"].as_str().unwrap_or("").to_owned(),
        url,
        headers: n["headers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["name"].as_str().map(str::to_owned))
            .collect(),
        body: body.filter(|_| n["method"] != "GET"),
        saved: Vec::new(),
    }))
}

/// What a step would tell the team, to people by name: a test never shows a colleague's number.
fn alert(c: &Connection, run: i64, node: &str) -> rusqlite::Result<Option<Message>> {
    c.query_row(
        "SELECT a.channel, group_concat(coalesce(nullif(s.name, ''), a.person), ', '), a.subject, max(a.body)
         FROM team_alerts a LEFT JOIN staff s ON s.email = a.person
         WHERE a.run_id = ?1 AND a.node_id = ?2 GROUP BY a.node_id",
        params![run, node],
        |r| {
            Ok(Message {
                channel: r.get(0)?,
                to: r.get(1)?,
                subject: r.get(2)?,
                body: r.get(3)?,
                state: "sent".into(),
                error: None,
                sent_at: None,
                waiting_reason: None,
            })
        },
    )
    .optional()
}

/// What the run would do, step by step. Needs no real database: it walks the throwaway copy.
/// A wait takes no time here, and a message that waits on Today is taken as sent at once by a
/// person, so the steps after it show.
pub fn run(taken: Taken, ask: &Ask) -> rusqlite::Result<Walk> {
    let seal = SealKey::from_secret("a throwaway key for a test run")
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let nowhere = Endpoints {
        mailgun_us: String::new(),
        mailgun_eu: String::new(),
        postmark: String::new(),
        twilio: String::new(),
        telnyx: String::new(),
    };
    let mut now = taken.start;
    let (mut c, run) = scratch(taken, ask, &seal)?;
    let mut steps: Vec<Step> = Vec::new();
    let mut problem = None;
    for _ in 0..TURNS {
        // Everything the engine does at this moment.
        for _ in 0..TURNS {
            let was = at(&c, run)?;
            // A web request is answered here, from the last test request: nothing is called.
            // "The other path" is the one where it fails.
            let n = &ask.definition["nodes"][&was.node];
            if was.state == "waiting" && was.waiting_for.is_none() && n["type"] == "web_request" {
                let saved = webstep::example_values(&c, ask.workflow, &was.node, n)?;
                let ok = !ask.replied.contains(&was.node);
                if let Some(request) = steps
                    .iter_mut()
                    .find(|s| s.node == was.node)
                    .and_then(|s| s.request.as_mut())
                    && ok
                {
                    request.saved = saved
                        .iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                        .collect();
                }
                webstep::answer_in_copy(&c, run, &was.node, saved, ok, now)?;
                continue;
            }
            // No model is asked in a test. "The other path" is the one where it hands off.
            if was.state == "waiting" && was.waiting_for.is_none() && n["type"] == "ai_reply" {
                let result = if ask.replied.contains(&was.node) {
                    format!("{}: shown", engine::HANDED)
                } else {
                    "Would ask the Cx Agent".to_owned()
                };
                engine::answered(&c, run, &was.node, "done", &result, now, now)?;
                continue;
            }
            if ask.replied.contains(&was.node) {
                let contact = ask.contact.unwrap_or(-1);
                let event = &ask.definition["nodes"][&was.node]["event"];
                match was.waiting_for.as_deref() {
                    Some("reply") => {
                        engine::replied(&c, contact, now, now)?;
                        continue;
                    }
                    Some("time") if !event.is_null() => {
                        happen(&c, run, contact, event, ask.actor, now)?;
                        continue;
                    }
                    _ => {}
                }
            }
            if was.due.is_none_or(|due| due > now) {
                break;
            }
            let new = !steps.iter().any(|s| s.node == was.node);
            if new && ask.stop_at.contains_key(&was.node) {
                problem = Some(was.node);
                break;
            }
            let contact = ask.contact.unwrap_or(-1);
            let shown =
                webstep::with_values(&c, run, ask.definition, &ask.definition["nodes"][&was.node])?
                    .into_owned();
            let request = would_ask(&c, run, contact, ask.definition, &was.node)?;
            engine::tick(&mut c, now)?;
            let recorded: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM run_steps WHERE run_id = ?1 AND node_id = ?2)",
                params![run, was.node],
                |r| r.get(0),
            )?;
            if !new || !recorded {
                continue;
            }
            let is = at(&c, run)?;
            let kind = ask.definition["nodes"][&was.node]["type"]
                .as_str()
                .unwrap_or("");
            let due = if kind == "add_task" {
                c.query_row(
                    "SELECT due_date FROM tasks ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .flatten()
            } else {
                None
            };
            let waits = if is.waiting_for.as_deref() == Some("person") {
                let id: i64 = c.query_row(
                    "SELECT id FROM messages WHERE run_id = ?1 AND node_id = ?2",
                    params![run, was.node],
                    |r| r.get(0),
                )?;
                let shown = send::waiting(&c, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                send::approve(&c, id, &shown.seen(), None, ask.actor, now)?;
                Some(shown.why)
            } else {
                None
            };
            steps.push(Step {
                until: (kind == "wait").then_some(is.due).flatten(),
                node: was.node,
                state: String::new(),
                result: String::new(),
                at: now,
                due,
                waits,
                message: None,
                shown,
                request,
            });
        }
        // Then what the sender does: its own checks, short of the call to the provider.
        for channel in send::CHANNELS {
            while let send::Take::Send(job) =
                send::take(&c, channel, Some(&seal), &nowhere, "", now)?
            {
                let id = send::Outcome::Sent(format!("test-{}", job.id));
                send::recorded(&c, job.queue, job.id, &id, now)?;
            }
        }
        let run_due = at(&c, run)?.due;
        let send_due: Option<i64> = c.query_row(
            "SELECT min(due_at) FROM messages WHERE state = 'queued' AND due_at > ?1",
            [now],
            |r| r.get(0),
        )?;
        match [run_due, send_due]
            .into_iter()
            .flatten()
            .filter(|t| *t > now)
            .min()
        {
            Some(next) => now = next,
            None => break,
        }
    }
    for step in &mut steps {
        (step.state, step.result) = c.query_row(
            "SELECT state, coalesce(result, '') FROM run_steps WHERE run_id = ?1 AND node_id = ?2",
            params![run, step.node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        step.message = c
            .query_row(
                "SELECT channel, to_addr, coalesce(subject, ''), body, state, error_code, sent_at, waiting_reason
                 FROM messages WHERE run_id = ?1 AND node_id = ?2",
                params![run, step.node],
                |r| {
                    Ok(Message {
                        channel: r.get(0)?,
                        to: r.get(1)?,
                        subject: r.get(2)?,
                        body: r.get(3)?,
                        state: r.get(4)?,
                        error: r.get(5)?,
                        sent_at: r.get(6)?,
                        waiting_reason: r.get(7)?,
                    })
                },
            )
            .optional()?;
        if step.shown["type"] == "alert_team" {
            step.message = alert(&c, run, &step.node)?;
        }
    }
    let ran = at(&c, run)?;
    let end = match problem {
        Some(node) => End::Problem(node),
        None if ran.state != "done" => End::Failed,
        None if ran.end_reason.as_deref() == Some("stopped by a step") => End::StoppedByStep,
        None => End::Finished,
    };
    Ok(Walk { steps, end })
}

/// Both halves at once, as the tests below try a workflow.
#[cfg(test)]
fn walk(real: &Connection, ask: &Ask, start: i64) -> rusqlite::Result<Walk> {
    run(take(&ReadOnly::new(real)?, ask, start)?, ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const HOUR: i64 = 3_600_000;
    const PERSON: &str = "person:me@example.com";
    const SEALED: &str = "the real database's own key";

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
        fn one(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }
        fn pick<T: Clone>(&mut self, of: &[T]) -> T {
            of[self.below(of.len())].clone()
        }
    }

    fn folder() -> PathBuf {
        let d = std::env::temp_dir().join(format!("highwest-trial-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn template() -> PathBuf {
        let path = folder().join("template.db");
        let _ = std::fs::remove_file(&path);
        let mut c = Connection::open(&path).unwrap();
        db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
        path
    }

    /// Every row of every table, so "nothing was written" means byte for byte.
    fn everything(c: &Connection) -> Vec<(String, Vec<Vec<Sql>>)> {
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        tables
            .into_iter()
            .map(|table| {
                let mut st = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
                let n = st.column_count();
                let rows = st
                    .query_map([], |r| (0..n).map(|i| r.get(i)).collect())
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                (table, rows)
            })
            .collect()
    }

    fn stages(c: &Connection) -> Vec<i64> {
        db::stage_list(c).unwrap().iter().map(|s| s.id).collect()
    }

    fn condition(r: &mut Rng, stages: &[i64]) -> Value {
        match r.below(9) {
            6 => json!({ "field": "opted_out", "op": r.pick(&["any", "email", "text", "none"]) }),
            7 => json!({ "field": "owner", "op": r.pick(&["set", "unset"]) }),
            8 => {
                json!({ "field": "trigger", "op": r.pick(&["is", "not"]), "value": r.pick(&["tag_added", "started_by_hand"]) })
            }
            0 => {
                json!({ "field": "tag", "op": r.pick(&["has", "lacks"]), "value": r.pick(&["a", "b"]) })
            }
            1 => json!({ "field": "email", "op": r.pick(&["set", "unset"]) }),
            2 => json!({ "field": "phone", "op": r.pick(&["set", "unset"]) }),
            3 => {
                json!({ "field": "owner", "op": "is", "value": r.pick(&["o@example.com", "x@example.com"]) })
            }
            4 => json!({ "field": "deal_stage", "op": "is", "value": r.pick(stages) }),
            _ => json!({ "field": "text_consent", "op": r.pick(&["yes", "no"]) }),
        }
    }

    fn step(r: &mut Rng, stages: &[i64]) -> Value {
        match r.below(27) {
            22 => json!({ "type": "opt_out", "channel": r.pick(&["email", "text", "both"]) }),
            23 => {
                json!({ "type": "wait", "until": "09:00", "days": r.pick(&[json!(["tue"]), json!(["mon", "thu"])]) })
            }
            24 => json!({ "type": "wait", "until": "09:00", "windowEnd": "18:00" }),
            25 => {
                json!({ "type": "wait", "event": { "type": "tag_added", "tag": "a", "already": true }, "limit": { "days": 1 } })
            }
            26 => {
                json!({ "type": "add_task", "title": "Call {full_name}", "body": "On {phone}", "fallback": "o@example.com" })
            }
            16 => {
                json!({ "type": "assign_owner", "owner": r.pick(&["o@example.com", "o@example.com", "gone@example.com"]) })
            }
            17 => {
                let stage = if r.one(8) { 999 } else { r.pick(stages) };
                json!({ "type": "create_deal", "title": "New deal", "valueCents": r.pick(&[0, 1200]), "stageId": stage })
            }
            18..=21 => {
                let event = r.pick(&[
                    json!({ "type": "tag_added", "tag": "a" }),
                    json!({ "type": "tag_added", "tag": " C" }),
                    json!({ "type": "deal_moved", "stageId": stages[0] }),
                    json!({ "type": "deal_moved", "stageId": stages[1] }),
                    json!({ "type": "form_submitted" }),
                    json!({ "type": "booking_made" }),
                ]);
                json!({ "type": "wait", "event": event, "limit": r.pick(&[json!({ "hours": 2 }), json!({ "days": 2 })]) })
            }
            0 => {
                json!({ "type": "wait", "for": r.pick(&[json!({ "minutes": 5 }), json!({ "hours": 11 }), json!({ "days": 2 })]) })
            }
            1 => json!({ "type": "wait", "until": r.pick(&["03:00", "09:30", "22:15"]) }),
            2 => json!({ "type": "wait", "reply": { "days": 1 } }),
            3 | 4 => {
                let conds: Vec<Value> = (0..1 + r.below(2)).map(|_| condition(r, stages)).collect();
                let mut when = serde_json::Map::new();
                when.insert(r.pick(&["all", "any"]).into(), conds.into());
                json!({ "type": "if", "when": when })
            }
            5 => json!({ "type": "stop" }),
            6 => json!({ "type": r.pick(&["add_tag", "remove_tag"]), "tag": r.pick(&["a", "B "]) }),
            7 => {
                json!({ "type": "add_task", "title": "Call", "dueInDays": r.pick(&[json!(null), json!(0), json!(3)]) })
            }
            8 => json!({ "type": "add_note", "body": "Noted {first_name}" }),
            9 => {
                let stage = if r.one(8) { 999 } else { r.pick(stages) };
                json!({ "type": "move_deal", "stageId": stage })
            }
            look @ 10..=12 => {
                json!({ "type": "send_email", "subject": "Hi {first_name}", "body": "From {business_name} and {owner_name} to {company}",
                        "layout": if look == 12 { "designed" } else { "plain" } })
            }
            _ => {
                let body = if r.one(8) {
                    "x".repeat(1600)
                } else {
                    "Hi {first_name}".into()
                };
                json!({ "type": "send_text", "body": body })
            }
        }
    }

    fn definition(r: &mut Rng, stages: &[i64], trigger: &Value) -> Value {
        let mut nodes: Vec<Value> = (0..1 + r.below(14)).map(|_| step(r, stages)).collect();
        // Few stops and early ifs, so runs get far.
        let mut open: Vec<(usize, &str)> = Vec::new();
        let mut linked = 0;
        for i in 0..nodes.len() {
            if i > 0 {
                if open.is_empty() {
                    break;
                }
                let (parent, key) = open.remove(r.below(open.len()));
                nodes[parent][key] = format!("n{i}").into();
            }
            linked = i + 1;
            for key in engine::outputs(&nodes[i]) {
                open.push((i, *key));
            }
        }
        nodes.truncate(linked);
        // Version 2: some open ends join a later step, which can never make a loop.
        let mut joins = false;
        for (parent, key) in open {
            if parent + 1 < linked && nodes[parent]["type"] != "stop" && r.one(3) {
                let to = parent + 1 + r.below(linked - parent - 1);
                if nodes[parent][key].is_null() {
                    nodes[parent][key] = format!("n{to}").into();
                    joins = true;
                }
            }
        }
        let v = if joins || nodes.iter().any(engine::needs_version_2) {
            2
        } else {
            1
        };
        let nodes: serde_json::Map<String, Value> = nodes
            .into_iter()
            .enumerate()
            .map(|(i, n)| (format!("n{i}"), n))
            .collect();
        json!({ "v": v, "triggers": [trigger], "start": "n0", "nodes": nodes })
    }

    fn contact(c: &Connection, r: &mut Rng, id: i64, now: i64) {
        let email = (!r.one(5)).then(|| {
            if r.one(10) {
                format!("not an address {id}")
            } else {
                format!("c{id}@example.com")
            }
        });
        let phone = (!r.one(4)).then(|| {
            if r.one(6) {
                format!("+4420712345{id:02}")
            } else {
                format!("+120255501{id:02}")
            }
        });
        let consent = phone.is_some() && !r.one(4);
        c.execute(
            "INSERT INTO contacts (id, first_name, last_name, email, phone, company, owner_email, source,
               text_consent, text_consent_at, text_consent_phone, email_from_agent, created_at, updated_at)
             VALUES (?1, ?2, 'Lane', ?3, ?4, ?5, ?6, 'manual', ?7, ?8, ?9, ?10, ?11, ?11)",
            params![
                id,
                r.pick(&["Ada", "evil.example", "Zoë\n"]),
                email,
                phone,
                r.pick(&["Acme", "www.evil.example", ""]),
                (!r.one(3)).then_some("o@example.com"),
                if consent { "yes" } else { "none" },
                consent.then_some(now),
                phone.as_ref().filter(|_| consent),
                r.one(5),
                now - HOUR,
            ],
        )
        .unwrap();
    }

    fn message(
        c: &Connection,
        contact: i64,
        channel: &str,
        state: &str,
        sent: Option<i64>,
        created: i64,
        run: Option<i64>,
    ) {
        c.execute(
            "INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, body, state, waiting_reason, run_id, node_id, created_at, sent_at)
             VALUES (?1, ?2, 'out', ?3, 'x@example.com', 'Earlier', ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                contact,
                channel,
                crate::email::random_token(),
                state,
                (state == "waiting").then_some("form"),
                run,
                run.map(|_| crate::email::random_token()),
                created,
                sent,
            ],
        )
        .unwrap();
    }

    /// Everything a run can read, made at random.
    fn world(c: &Connection, r: &mut Rng, now: i64) {
        let set = |key: &str, value: &str| db::set_setting(c, key, value).unwrap();
        set(
            "time_zone",
            r.pick(&["Etc/UTC", "America/New_York", "Australia/Adelaide"]),
        );
        set("business_name", "Corner Shop");
        if r.one(2) {
            set(
                "sending_hours",
                r.pick(&["09:00-10:00", "00:00-23:59", "12:00-18:30"]),
            );
        }
        if r.one(5) {
            set("email_daily_limit", r.pick(&["1", "2"]));
        }
        if r.one(5) {
            set("text_daily_limit", "1");
        }
        c.execute(
            "INSERT INTO staff (email, name, last_seen_at) VALUES ('o@example.com', 'Olive Owner', 1)",
            [],
        )
        .unwrap();
        c.execute("UPDATE inbox_state SET texts_caught_up_at = 1", [])
            .unwrap();
        let seal = SealKey::from_secret(SEALED).unwrap();
        for (channel, provider) in [("email", "mailgun"), ("text", "twilio")] {
            if r.one(7) {
                continue;
            }
            let state = if r.one(9) {
                "needs_attention"
            } else {
                "connected"
            };
            c.execute(
                "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
                 VALUES (?1, ?2, ?3, '{}', x'00', ?4, 'x', 1, 1)",
                params![channel, provider, crate::email::random_token(), state],
            )
            .unwrap();
            let id = c.last_insert_rowid();
            c.execute(
                "UPDATE connections SET secret_sealed = ?1 WHERE id = ?2",
                params![seal.seal(id, b"{}"), id],
            )
            .unwrap();
        }
        // Contact 1 is tried; 2 is someone else, whose rows only count against the limits.
        contact(c, r, 1, now);
        contact(c, r, 2, now);
        for tag in ["a", "b"] {
            if r.one(2) {
                c.execute(
                    "INSERT INTO contact_tags (contact_id, tag) VALUES (1, ?1)",
                    [tag],
                )
                .unwrap();
            }
        }
        let all = db::stage_list(c).unwrap();
        for n in 0..r.below(4) {
            let stage = &all[r.below(all.len())];
            c.execute(
                "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at, closed_at)
                 VALUES (1, 'Deal', 0, 'USD', ?1, ?2, 1, ?3, ?4)",
                params![stage.id, (n + 1) as f64, now - HOUR * (1 + r.below(3) as i64), (stage.kind != "open").then_some(now - HOUR)],
            )
            .unwrap();
        }
        for (channel, column) in [("email", "email"), ("text", "phone")] {
            if r.one(8) {
                c.execute(
                    &format!("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
                              SELECT ?1, {column}, 'out', 'provider', 1, 1 FROM contacts WHERE id = 1 AND {column} IS NOT NULL"),
                    [channel],
                )
                .unwrap();
            }
        }
        if r.one(10) {
            c.execute(
                "INSERT INTO messages (contact_id, channel, direction, our_id, from_addr, to_addr, body, state, flag, created_at)
                 SELECT 2, 'text', 'in', 'stop', phone, '+12025550000', 'no more', 'received', 'asked_stop', 1
                 FROM contacts WHERE id = 1 AND phone IS NOT NULL",
                [],
            )
            .unwrap();
        }
        // Sent in the last day, some of it about to age out during a wait.
        for who in [1, 2] {
            for _ in 0..r.below(4) {
                let at = now - HOUR * r.below(30) as i64;
                message(
                    c,
                    who,
                    r.pick(&["email", "text"]),
                    "sent",
                    Some(at),
                    at,
                    None,
                );
            }
        }
        // The hour's own sends to strangers are used up.
        if r.one(8) {
            for _ in 0..send::STRANGER_HOUR {
                message(c, 2, "email", "discarded", None, now - 1000, None);
            }
            c.execute(
                "UPDATE messages SET by_stranger = 1 WHERE state = 'discarded'",
                [],
            )
            .unwrap();
        }
        // A flood of messages waiting on Today: from forms in the last hour, or from an import.
        if r.one(12) {
            let run = r.one(2).then(|| {
                c.execute(
                    "INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at) VALUES (2, 1, '{}', 'x', 1)",
                    [],
                )
                .unwrap();
                let version = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO events (type, contact_id, data, actor, cause, created_at) VALUES ('contact_added', 2, '{}', 'import:1', 'system', 1)",
                    [],
                )
                .unwrap();
                let event = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, waiting_for, started_at)
                     VALUES (2, ?1, 2, ?2, 'system', 'waiting', 'a', 'person', 1)",
                    params![version, event],
                )
                .unwrap();
                c.last_insert_rowid()
            });
            if r.one(2) {
                for _ in 0..send::FORM_WAITING_HOUR {
                    message(c, 2, "email", "waiting", None, now - 1000, run);
                }
            } else {
                for _ in 0..send::WAITING_MAX {
                    message(c, 2, "email", "waiting", None, now - 40 * HOUR, run);
                }
            }
        }
    }

    type Row = (String, String, String, i64);
    type Sent = (
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
    );

    struct Real {
        steps: Vec<Row>,
        messages: Vec<Sent>,
        wait_ends: Vec<(String, i64)>,
        due: Vec<Option<String>>,
        state: String,
        reason: Option<String>,
    }

    /// What a wait waits for, really done to the contact by `actor` or the stranger.
    fn does(c: &Connection, e: &Value, actor: &str, now: i64) {
        let person = Origin::of(actor);
        match e["type"].as_str().unwrap() {
            "tag_added" => {
                let tag = e["tag"].as_str().unwrap().trim().to_lowercase();
                db::tag_contact_in(c, 1, &tag, false, &person, now).unwrap();
                db::tag_contact_in(c, 1, &tag, true, &person, now).unwrap();
            }
            "deal_moved" => {
                let stage = e["stageId"].as_i64().unwrap();
                let open: Option<(i64, i64)> = c
                    .query_row(
                        "SELECT id, stage_id FROM deals WHERE contact_id = 1 AND closed_at IS NULL
                         ORDER BY updated_at DESC, id DESC LIMIT 1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .unwrap();
                match open {
                    Some((id, at)) if at != stage => {
                        db::move_deal_in(c, id, stage, None, None, &person, now).unwrap();
                    }
                    _ => {
                        let data = json!({ "toStage": stage }).to_string();
                        db::event(c, "deal_moved", 1, None, data, &person, now).unwrap();
                    }
                }
            }
            "form_submitted" => {
                let data = json!({ "formId": 7 }).to_string();
                db::event(
                    c,
                    "form_submitted",
                    1,
                    None,
                    data,
                    &Origin::of("form:7"),
                    now,
                )
                .unwrap();
            }
            kind => {
                let data = json!({ "typeId": 3 }).to_string();
                db::event(c, kind, 1, None, data, &Origin::of("booking:3"), now).unwrap();
            }
        }
    }

    /// The same workflow really run: published, on, started by its event, a fake clock walked
    /// forward, waiting messages sent by a person at once and the sender run to the provider.
    fn really(
        c: &mut Connection,
        workflow: i64,
        trigger: &Value,
        by: &str,
        replied: &HashSet<String>,
        now: i64,
    ) -> Real {
        let kind = trigger["type"].as_str().unwrap();
        let (actor, data) = match kind {
            "form_submitted" => ("form:7", json!({ "formId": 7 })),
            "contact_replied" => ("provider", json!({ "channel": "email" })),
            "tag_added" => (by, json!({ "tag": "a" })),
            "deal_moved" => (by, json!({ "toStage": trigger["stageId"] })),
            "started_by_hand" => (by, json!({ "workflowId": workflow })),
            _ => (by, json!({ "source": "manual" })),
        };
        db::event(c, kind, 1, None, data.to_string(), &Origin::of(actor), now).unwrap();
        let run: i64 = c
            .query_row(
                "SELECT id FROM runs WHERE workflow_id = ?1",
                [workflow],
                |r| r.get(0),
            )
            .unwrap();
        let seal = SealKey::from_secret(SEALED).unwrap();
        let endpoints = Endpoints::default();
        let mut now = now;
        loop {
            while engine::tick(c, now).unwrap() > 0 {}
            let is = at(c, run).unwrap();
            if is.waiting_for.as_deref() == Some("reply") && replied.contains(&is.node) {
                engine::replied(c, 1, now, now).unwrap();
                continue;
            }
            if is.waiting_for.as_deref() == Some("time") && replied.contains(&is.node) {
                let definition: String = c
                    .query_row(
                        "SELECT definition FROM workflow_versions WHERE id = 500",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let definition: Value = serde_json::from_str(&definition).unwrap();
                let event = &definition["nodes"][&is.node]["event"];
                if !event.is_null() {
                    does(c, event, by, now);
                    continue;
                }
            }
            if is.waiting_for.as_deref() == Some("person") {
                let id: i64 = c
                    .query_row(
                        "SELECT id FROM messages WHERE run_id = ?1 AND node_id = ?2",
                        params![run, is.node],
                        |r| r.get(0),
                    )
                    .unwrap();
                let shown = send::waiting(c, id).unwrap().unwrap();
                send::approve(c, id, &shown.seen(), None, PERSON, now).unwrap();
                continue;
            }
            for channel in send::CHANNELS {
                while let send::Take::Send(job) =
                    send::take(c, channel, Some(&seal), &endpoints, "", now).unwrap()
                {
                    send::record(c, job.id, &send::Outcome::Sent(format!("p{}", job.id)), now)
                        .unwrap();
                }
            }
            let next: Option<i64> = c
                .query_row(
                    "SELECT min(at) FROM (SELECT due_at AS at FROM runs WHERE id = ?1
                       UNION ALL SELECT due_at FROM messages WHERE state = 'queued') WHERE at > ?2",
                    params![run, now],
                    |r| r.get(0),
                )
                .unwrap();
            match next {
                Some(next) => now = next,
                None => break,
            }
        }
        let steps = c
            .prepare("SELECT node_id, state, coalesce(result, ''), started_at FROM run_steps WHERE run_id = ?1 ORDER BY node_id")
            .unwrap()
            .query_map([run], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let messages = c
            .prepare("SELECT node_id, channel, to_addr, coalesce(subject, ''), body, state, error_code, sent_at, waiting_reason FROM messages WHERE run_id = ?1 ORDER BY node_id")
            .unwrap()
            .query_map([run], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let wait_ends = c
            .prepare("SELECT node_id, ended_at FROM run_steps WHERE run_id = ?1 AND result = '' AND ended_at > started_at ORDER BY node_id")
            .unwrap()
            .query_map([run], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let due = c
            .prepare("SELECT due_date FROM tasks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let ran = at(c, run).unwrap();
        Real {
            steps,
            messages,
            wait_ends,
            due,
            state: ran.state,
            reason: ran.end_reason,
        }
    }

    #[test]
    fn nothing_can_be_written_while_a_test_reads_and_everything_can_afterwards() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c, std::path::Path::new("unused"), db::MIGRATIONS).unwrap();
        const WRITE: &str = "UPDATE settings SET value = value";
        let refused = |r: rusqlite::Result<usize>| {
            assert_eq!(
                r.unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::ReadOnly)
            );
        };
        let real = ReadOnly::new(&c).unwrap();
        refused(real.execute(WRITE, []));
        drop(real);
        c.execute(WRITE, []).unwrap();
        // Nor does a failure or a panic leave it that way.
        let failed = || -> rusqlite::Result<()> {
            let real = ReadOnly::new(&c)?;
            real.execute(WRITE, [])?;
            Ok(())
        };
        assert!(failed().is_err());
        c.execute(WRITE, []).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _real = ReadOnly::new(&c).unwrap();
            panic!("midway");
        }));
        assert!(panicked.is_err());
        c.execute(WRITE, []).unwrap();
    }

    #[test]
    fn a_test_reads_only_through_indexes() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c, std::path::Path::new("unused"), db::MIGRATIONS).unwrap();
        for (table, filter) in [
            ("opt_outs", OPT_OUTS),
            ("messages", MESSAGES),
            ("runs", COUNTED),
            (
                "events",
                &format!("id IN (SELECT event_id FROM runs WHERE {COUNTED})"),
            ),
        ] {
            let sql = format!("EXPLAIN QUERY PLAN SELECT * FROM {table} WHERE {filter}");
            let mut st = c.prepare(&sql).unwrap();
            for i in 1..=st.parameter_count() {
                st.raw_bind_parameter(i, "x").unwrap();
            }
            let mut rows = st.raw_query();
            while let Some(row) = rows.next().unwrap() {
                let step: String = row.get(3).unwrap();
                assert!(
                    !step.starts_with("SCAN") || step.contains("USING"),
                    "{table}: {step}"
                );
            }
        }
    }

    #[test]
    fn a_run_that_is_due_elsewhere_is_counted_and_never_moved() {
        let path = folder().join("elsewhere.db");
        let _ = std::fs::remove_file(&path);
        let mut c = Connection::open(&path).unwrap();
        db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
        let now = 1_800_000_000_000;
        let def = json!({ "v": 1, "triggers": [{ "type": "form_submitted" }], "start": "a", "nodes": {
            "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": null } } });
        c.execute_batch(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
               VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1);
             INSERT INTO contacts (id, first_name, last_name, email, company, source, created_at, updated_at)
               VALUES (1, 'A', '', 'a@example.com', '', 'manual', 1, 1), (2, 'B', '', 'b@example.com', '', 'manual', 1, 1);
             INSERT INTO workflows (id, name, draft, created_at, updated_at) VALUES (200, 'Other', '{}', 1, 1), (100, 'Tried', '{}', 1, 1);
             INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at)
               VALUES (700, 200, 1, '{}', 'x', 1);
             INSERT INTO events (id, type, contact_id, data, actor, cause, created_at)
               VALUES (700, 'contact_added', 2, '{}', 'import:1', 'system', 1);
             -- Only an agent wrote the address, so the message would wait.
             UPDATE contacts SET email_from_agent = 1 WHERE id = 1",
        )
        .unwrap();
        c.execute(
            "INSERT INTO runs (id, workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at)
             VALUES (700, 200, 700, 2, 700, 'system', 'running', 'a', ?1, 1)",
            [now - 1000],
        )
        .unwrap();
        for _ in 0..send::WAITING_MAX {
            message(&c, 2, "email", "waiting", None, now - 40 * HOUR, Some(700));
        }
        let walk = walk(
            &c,
            &Ask {
                workflow: 100,
                definition: &def,
                contact: Some(1),
                trigger: "form_submitted",
                actor: PERSON,
                replied: &HashSet::new(),
                stop_at: &HashMap::new(),
            },
            now,
        )
        .unwrap();
        // Moved without its published steps, that run would end and its messages stop counting.
        assert_eq!(walk.steps[0].result, send::FLOOD_SKIP);
    }

    #[test]
    fn the_prediction_is_what_the_engine_and_sender_then_do() {
        let template = template();
        let (path, copied) = (folder().join("world.db"), folder().join("copy.db"));
        let mut seen = BTreeSet::new();
        for seed in 1..=600u64 {
            let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            for _ in 0..8 {
                r.below(2);
            }
            // Some day in 2027, at any hour of it.
            let now = 1_800_000_000_000 + (r.below(400) as i64) * HOUR + r.below(3_600_000) as i64;
            std::fs::copy(&template, &path).unwrap();
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA synchronous = OFF").unwrap();
            world(&c, &mut r, now);
            let stages = stages(&c);
            let trigger = match r.below(6) {
                0 => json!({ "type": "contact_added" }),
                1 => json!({ "type": "tag_added", "tag": "a" }),
                2 => json!({ "type": "deal_moved", "stageId": stages[0] }),
                3 => json!({ "type": "form_submitted" }),
                4 => json!({ "type": "contact_replied", "channel": "any" }),
                _ => json!({ "type": "started_by_hand" }),
            };
            let def = definition(&mut r, &stages, &trigger);
            c.execute(
                "INSERT INTO workflows (id, name, draft, created_at, updated_at) VALUES (100, 'Tried', ?1, 1, 1)",
                [def.to_string()],
            )
            .unwrap();
            let replied: HashSet<String> = def["nodes"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, n)| (!n["reply"].is_null() || !n["event"].is_null()) && r.one(2))
                .map(|(id, _)| id.clone())
                .collect();
            let actor = if r.one(5) {
                "agent:a1:o@example.com"
            } else {
                PERSON
            };

            let (before, changes) = (everything(&c), c.total_changes());
            let walk = walk(
                &c,
                &Ask {
                    workflow: 100,
                    definition: &def,
                    contact: Some(1),
                    trigger: trigger["type"].as_str().unwrap(),
                    actor,
                    replied: &replied,
                    stop_at: &HashMap::new(),
                },
                now,
            )
            .unwrap();
            assert_eq!(c.total_changes(), changes, "seed {seed}: the test wrote");
            assert!(
                everything(&c) == before,
                "seed {seed}: the test changed a row"
            );

            let _ = std::fs::remove_file(&copied);
            c.execute("VACUUM INTO ?1", [copied.to_str().unwrap()])
                .unwrap();
            let mut copy = Connection::open(&copied).unwrap();
            copy.execute_batch("PRAGMA synchronous = OFF").unwrap();
            copy.execute(
                "INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at) VALUES (500, 100, 1, ?1, 'x', 1)",
                [def.to_string()],
            )
            .unwrap();
            copy.execute(
                "UPDATE workflows SET live_version_id = 500, state = 'on' WHERE id = 100",
                [],
            )
            .unwrap();
            let real = really(&mut copy, 100, &trigger, actor, &replied, now);

            let context = format!("seed {seed}: {def}");
            let mut steps: Vec<Row> = walk
                .steps
                .iter()
                .map(|s| (s.node.clone(), s.state.clone(), s.result.clone(), s.at))
                .collect();
            steps.sort();
            assert_eq!(steps, real.steps, "{context}");
            let mut messages: Vec<Sent> = walk
                .steps
                .iter()
                .filter_map(|s| s.message.as_ref().map(|m| (s.node.clone(), m)))
                .map(|(node, m)| {
                    (
                        node,
                        m.channel.clone(),
                        m.to.clone(),
                        m.subject.clone(),
                        m.body.clone(),
                        m.state.clone(),
                        m.error.clone(),
                        m.sent_at,
                        m.waiting_reason.clone(),
                    )
                })
                .collect();
            messages.sort();
            assert_eq!(messages, real.messages, "{context}");
            let mut wait_ends: Vec<(String, i64)> = walk
                .steps
                .iter()
                .filter(|s| s.result.is_empty())
                .filter_map(|s| s.until.map(|until| (s.node.clone(), until)))
                .collect();
            wait_ends.sort();
            assert_eq!(wait_ends, real.wait_ends, "{context}");
            let due: Vec<Option<String>> = walk
                .steps
                .iter()
                .filter(|s| def["nodes"][&s.node]["type"] == "add_task")
                .map(|s| s.due.clone())
                .collect();
            assert_eq!(due, real.due, "{context}");
            let end = match real.state.as_str() {
                "done" if real.reason.as_deref() == Some("stopped by a step") => End::StoppedByStep,
                "done" => End::Finished,
                _ => End::Failed,
            };
            assert_eq!(walk.end, end, "{context}");

            for s in &walk.steps {
                let node = &def["nodes"][&s.node];
                let kind = node["type"].as_str().unwrap();
                let how = if !node["reply"].is_null() {
                    " reply"
                } else if !node["event"].is_null() {
                    " event"
                } else {
                    ""
                };
                seen.insert(format!("{kind}{how}: {} {}", s.state, s.result));
                if let Some(m) = &s.message {
                    // Sending hours open every day, so only a limit holds one for longer.
                    if m.sent_at.is_some_and(|sent| sent > s.at + 24 * HOUR) {
                        seen.insert("put off by a limit".to_owned());
                    }
                    let later = m.sent_at.is_some_and(|sent| sent > s.at);
                    seen.insert(format!(
                        "fate {} {} {} later={later}",
                        m.state,
                        m.error.as_deref().unwrap_or(""),
                        m.waiting_reason.as_deref().unwrap_or("")
                    ));
                }
            }
            // A step two lines lead to was run.
            if walk.steps.iter().any(|s| {
                walk.steps
                    .iter()
                    .filter_map(|from| {
                        let n = &def["nodes"][&from.node];
                        engine::followed(n["type"].as_str().unwrap(), &from.state, &from.result)
                            .map(|key| &n[key])
                    })
                    .any(|to| *to == s.node.as_str())
                    && def["nodes"]
                        .as_object()
                        .unwrap()
                        .values()
                        .flat_map(|n| engine::outputs(n).iter().map(move |k| &n[*k]))
                        .filter(|to| **to == s.node.as_str())
                        .count()
                        > 1
            }) {
                seen.insert("joined".to_owned());
            }
            seen.insert(format!("end {:?}", walk.end));
        }
        let _ = std::fs::remove_dir_all(folder());
        // The worlds really did reach every outcome.
        for wanted in [
            "wait: done ",
            "wait reply: done ",
            "wait reply: done They replied",
            "wait event: done ",
            "wait event: done It happened",
            "assign_owner: done ",
            "assign_owner: skipped Already theirs",
            "assign_owner: skipped That person is gone",
            "create_deal: done ",
            "create_deal: skipped The stage is gone",
            "joined",
            "if: done yes",
            "if: done no",
            "stop: done ",
            "add_tag: done ",
            "remove_tag: done ",
            "add_task: done ",
            "add_note: done ",
            "move_deal: done ",
            "move_deal: skipped No open deal",
            "move_deal: skipped Already there",
            "move_deal: skipped The stage is gone",
            "send_email: done Queued",
            "send_email: done Approved",
            "send_email: skipped No email address",
            "send_email: skipped Opted out",
            "send_email: skipped Email isn't connected",
            "send_email: skipped Skipped: too many form follow-ups at once",
            "send_text: done Queued",
            "send_text: done Approved",
            "send_text: skipped No phone number",
            "send_text: skipped This number can't get texts",
            "send_text: skipped No consent to texts",
            "send_text: skipped Texts aren't connected",
            "send_text: skipped Text is too long",
            "fate sent   later=false",
            "fate sent   later=true",
            "fate sent  form later=false",
            "fate sent  agent later=false",
            "fate queued   later=false",
            "fate failed bad_address  later=false",
            "put off by a limit",
            "fate failed asked_stop  later=false",
            "end Finished",
            "end StoppedByStep",
        ] {
            assert!(seen.contains(wanted), "never reached {wanted:?}: {seen:#?}");
        }
    }
}
