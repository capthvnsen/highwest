//! Email and texts on Today: messages waiting for a person, replies, and what
//! didn't go, plus the routes that settle them. Members and admins act; viewers see.

use crate::auth::Person;
use crate::send::{self, Settled};
use crate::web::{
    actor_label, actor_words, ago, bare, clean_note, email_problem, icon, not_found, oops, shell,
    shown_phone, text_problem, theme_of,
};
use crate::{AppState, cx, cx_ui, db, engine, now_ms, time, webstep};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";
const DOTS: &str = "M12 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2ZM19 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2ZM5 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z";
pub const PAGE: usize = 25;
/// How long after a start an unfinished catch-up is worth a word on Today.
const CATCH_UP_MS: i64 = 2 * 60_000;

pub struct ReplyRow {
    pub id: i64,
    pub channel: String,
    pub contact_id: i64,
    pub name: String,
    pub first_line: String,
    pub at: i64,
    /// Why Cx Agent left this one to a person.
    pub cx: Option<String>,
    /// How many of this person's messages the row stands for.
    pub count: i64,
}

pub struct Trouble {
    pub id: i64,
    pub channel: String,
    pub contact_id: i64,
    pub name: String,
    pub to: String,
    pub code: String,
}

pub struct TodayMail {
    pub waiting: Vec<send::Waiting>,
    pub waiting_count: i64,
    pub waiting_next: Option<i64>,
    /// Web requests held since a restore, the first few, and how many there are.
    pub requests: Vec<webstep::HeldRequest>,
    pub request_count: i64,
    pub replies: Vec<ReplyRow>,
    pub reply_count: i64,
    pub trouble: Vec<Trouble>,
    /// Workflow runs that failed in the last day: the run, the contact and the workflow.
    pub failed_runs: Vec<(i64, String, String)>,
    /// Workflows whose limits turned starts away in the last day: id, name, how many.
    pub turned_away: Vec<(i64, String, i64)>,
    /// Workflows a key or an agent drafted that wait to be published: id, name and who.
    pub drafts: Vec<(i64, String, String)>,
    pub limit_hit: i64,
    pub texts_limit_hit: i64,
    pub flood: bool,
    /// The newest run in the last day whose team alert didn't reach everyone.
    pub alert_missed: Option<i64>,
    pub catching_up: bool,
    pub attention: bool,
    pub texts_attention: bool,
    /// Agents that met a daily limit in the last day: `agent:<id>:<person>`, and what the limit
    /// was on. Shown to admins.
    pub agent_limits: Vec<(String, String)>,
    /// Cx Agent has asked its provider as often as the day allows: when it may again.
    pub cx_limit: Option<String>,
    pub cx_attention: bool,
    /// The code of the last request, where it found the chosen model unusable.
    pub cx_model: Option<String>,
    /// Which of auto-reply's own limits has stopped it.
    pub cx_stopped: Option<String>,
    /// Messages that carried a booking and didn't certainly go.
    pub booked: HashSet<i64>,
    /// Group messages that paused or stopped by themselves: the id and why.
    pub groups: Vec<(i64, String)>,
}

impl TodayMail {
    pub fn is_empty(&self) -> bool {
        self.waiting_count == 0
            && self.request_count == 0
            && self.reply_count == 0
            && self.trouble.is_empty()
            && self.failed_runs.is_empty()
            && self.turned_away.is_empty()
            && self.drafts.is_empty()
            && self.limit_hit == 0
            && self.texts_limit_hit == 0
            && !self.flood
            && self.alert_missed.is_none()
            && !self.catching_up
            && !self.attention
            && !self.texts_attention
            && self.agent_limits.is_empty()
            && self.cx_limit.is_none()
            && !self.cx_attention
            && self.cx_model.is_none()
            && self.cx_stopped.is_none()
            && self.groups.is_empty()
    }
}

/// A message of theirs nobody has marked done. One asking to stop has its own line.
pub(crate) const UNANSWERED: &str = "direction = 'in' AND state = 'received' AND handled_at IS NULL
    AND NOT (coalesce(flag, '') = 'asked_stop' AND flag_done_at IS NULL)";

/// A message somebody is to look at: it failed since `?1`, and nothing after it got through.
pub(crate) const UNSENT: &str = "m.state = 'failed' AND m.handled_at IS NULL
           -- A group message's own page says who it didn't reach.
           AND (m.group_id IS NULL OR m.approved_by IS NOT NULL)
           AND max(m.created_at, coalesce(m.status_at, 0)) > ?1
           AND coalesce(m.error_code, '') != 'daily_limit'
           AND NOT EXISTS (SELECT 1 FROM messages l WHERE l.contact_id = m.contact_id AND l.id > m.id
             AND l.channel = m.channel AND l.direction = 'out' AND l.state IN ('sent', 'delivered'))";

const NAME: &str =
    "coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, '')";

fn first_line(s: &str) -> String {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

fn queued(c: &Connection, channel: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE state = 'queued' AND channel = ?1)
           OR EXISTS (SELECT 1 FROM team_alerts WHERE state = 'queued' AND channel = ?1)",
        [channel],
        |r| r.get(0),
    )
}

/// Whether Today asks to reconnect a channel: its connection fails and something waits for it.
pub(crate) fn needs_attention(c: &Connection, channel: &str) -> rusqlite::Result<bool> {
    let failing: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = ?1 AND state = 'needs_attention')",
        [channel],
        |r| r.get(0),
    )?;
    Ok(failing && queued(c, channel)?)
}

/// How much of what Today shows needs a person: contacts nobody has answered, messages that wait,
/// messages that failed and workflow runs that failed.
pub(crate) fn counts(c: &Connection, now: i64) -> rusqlite::Result<[i64; 4]> {
    c.query_row(
        &format!(
            "SELECT
               (SELECT count(DISTINCT contact_id) FROM messages WHERE contact_id IS NOT NULL AND {UNANSWERED}),
               (SELECT count(*) FROM messages WHERE state IN ('waiting', 'unconfirmed')),
               (SELECT count(*) FROM messages m JOIN contacts k ON k.id = m.contact_id WHERE {UNSENT}),
               (SELECT count(*) FROM workflows w JOIN runs r ON r.workflow_id = w.id AND r.state = 'failed'
                 JOIN contacts k ON k.id = r.contact_id WHERE r.ended_at > ?1)"
        ),
        [now - send::DAY],
        |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
    )
}

pub fn today(c: &Connection, from: Option<i64>, now: i64) -> rusqlite::Result<TodayMail> {
    let waiting_count: i64 = c.query_row(
        "SELECT count(*) FROM messages WHERE state IN ('waiting', 'unconfirmed')",
        [],
        |r| r.get(0),
    )?;
    let mut waiting = send::waiting_list(c, from.unwrap_or(0), i64::MAX, PAGE + 1)?;
    let waiting_next = (waiting.len() > PAGE).then(|| {
        waiting.truncate(PAGE);
        waiting[PAGE - 1].id
    });
    let (requests, request_count) = webstep::held(c, PAGE)?;
    // One row for each person, showing their newest message.
    let reply_count: i64 = c.query_row(
        &format!("SELECT count(DISTINCT contact_id) FROM messages WHERE contact_id IS NOT NULL AND {UNANSWERED}"),
        [],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached(&format!(
        "SELECT m.id, m.contact_id, {NAME},
                CASE WHEN trim(m.body) != '' THEN substr(m.body, 1, 200) ELSE coalesce(m.subject, '') END, m.created_at,
                m.channel, g.n
         FROM (SELECT max(id) AS id, count(*) AS n FROM messages
               WHERE contact_id IS NOT NULL AND {UNANSWERED}
               GROUP BY contact_id ORDER BY 1 DESC LIMIT ?1) g
         JOIN messages m ON m.id = g.id JOIN contacts k ON k.id = m.contact_id
         ORDER BY m.id DESC"
    ))?;
    let replies = st
        .query_map([PAGE as i64], |r| {
            let (id, contact_id) = (r.get(0)?, r.get(1)?);
            Ok(ReplyRow {
                id,
                cx: cx::handed_off(c, contact_id, id, now)?,
                contact_id,
                name: shown_phone(&r.get::<_, String>(2)?).into_owned(),
                first_line: first_line(&r.get::<_, String>(3)?),
                at: r.get(4)?,
                channel: r.get(5)?,
                count: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut st = c.prepare_cached(&format!(
        "SELECT r.id, {NAME}, w.name
         FROM workflows w JOIN runs r ON r.workflow_id = w.id AND r.state = 'failed'
         JOIN contacts k ON k.id = r.contact_id
         WHERE r.ended_at > ?1
         ORDER BY r.id DESC LIMIT 10"
    ))?;
    let failed_runs = st
        .query_map([now - send::DAY], |r| {
            Ok((
                r.get(0)?,
                shown_phone(&r.get::<_, String>(1)?).into_owned(),
                r.get(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let turned_away = c
        .prepare_cached(
            "SELECT w.id, w.name, count(*) FROM workflows w
             JOIN runs r ON r.workflow_id = w.id AND r.state = 'refused' AND r.started_at > ?1
             WHERE w.deleted_at IS NULL AND r.end_reason IN (?2, ?3, ?4)
             GROUP BY w.id ORDER BY w.name, w.id LIMIT 10",
        )?
        .query_map(
            params![
                now - send::DAY,
                engine::REFUSED_FULL,
                engine::REFUSED_ACTIVE,
                engine::REFUSED_HOURLY
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut st = c.prepare_cached(&format!(
        "SELECT m.contact_id, {NAME}, coalesce(m.to_addr, ''), coalesce(m.error_code, ''), m.channel, m.id
         FROM messages m JOIN contacts k ON k.id = m.contact_id
         WHERE {UNSENT}
         ORDER BY m.id DESC LIMIT 10"
    ))?;
    let trouble = st
        .query_map([now - send::DAY], |r| {
            Ok(Trouble {
                contact_id: r.get(0)?,
                name: shown_phone(&r.get::<_, String>(1)?).into_owned(),
                to: r.get(2)?,
                code: r.get(3)?,
                channel: r.get(4)?,
                id: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (limit_hit, texts_limit_hit): (i64, i64) = c.query_row(
        "SELECT count(*) FILTER (WHERE channel = 'email'), count(*) FILTER (WHERE channel = 'text')
         FROM messages WHERE state = 'failed' AND error_code = 'daily_limit'
           AND max(created_at, coalesce(status_at, 0)) > ?1",
        [now - send::DAY],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let flood: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM run_steps WHERE result = ?1 AND started_at > ?2)",
        params![send::FLOOD_SKIP, now - send::DAY],
        |r| r.get(0),
    )?;
    let (email_queued, text_queued) = (queued(c, "email")?, queued(c, "text")?);
    let started: i64 = c.query_row("SELECT started_at FROM inbox_state", [], |r| r.get(0))?;
    let catching_up = now - started > CATCH_UP_MS
        && ((email_queued && !send::caught_up(c, "email")?)
            || (text_queued && !send::caught_up(c, "text")?));
    let attention = needs_attention(c, "email")?;
    let texts_attention = needs_attention(c, "text")?;
    let mut st = c.prepare_cached(
        "SELECT 'agent:' || agent || ':' || person,
                CASE WHEN tool = 'draft_message' THEN 'drafts'
                  WHEN tool IN ('add_opt_out', 'move_booking', 'cancel_booking')
                    THEN 'opt-outs and booking changes'
                  ELSE 'reading contacts' END AS on_what
         FROM agent_calls WHERE result = 'limit_reached' AND at > ?1 GROUP BY agent, person, on_what
         ORDER BY min(at) LIMIT 10",
    )?;
    let agent_limits = st
        .query_map([now - send::DAY], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let agent = cx::notices(c, now)?;
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    Ok(TodayMail {
        cx_limit: agent.limit.then(|| {
            agent
                .lifts
                .map_or_else(String::new, |at| time::moment_label(at, &zone))
        }),
        drafts: engine::agent_drafts(c)?,
        failed_runs,
        turned_away,
        cx_attention: agent.attention,
        cx_model: agent.model,
        cx_stopped: agent.stopped,
        booked: cx::booked_unsent(c)?,
        groups: crate::groups::trouble(c, now)?,
        agent_limits,
        waiting,
        waiting_count,
        waiting_next,
        requests,
        request_count,
        replies,
        reply_count,
        trouble,
        limit_hit,
        texts_limit_hit,
        flood,
        alert_missed: crate::alerts::missed(c, now)?,
        catching_up,
        attention,
        texts_attention,
    })
}

fn notice(text: &str) -> Markup {
    html! {
        div.notice.notice-accent role="status" {
            (icon(ALERT))
            div.notice-body { span.notice-title { (text) } }
        }
    }
}

/// What decides the words saying why a message waits.
pub(crate) struct Cause<'a> {
    pub unconfirmed: bool,
    pub reason: Option<&'a str>,
    /// Who caused it: the event that started its run.
    pub actor: Option<&'a str>,
    /// Who wrote it: a person, an agent's draft, or a workflow.
    pub author: Option<&'a str>,
    /// Waiting since before a restore: it may have been sent in the timeline the restore undid.
    pub before_restore: bool,
}

pub(crate) fn reason_words(w: &Cause, staff: &[db::StaffRow]) -> String {
    let words = cause_words(w, staff);
    if w.before_restore && w.reason != Some("restore") {
        format!("{words} · After a restore")
    } else {
        words
    }
}

fn cause_words(w: &Cause, staff: &[db::StaffRow]) -> String {
    if w.unconfirmed {
        return "Not confirmed".into();
    }
    if let Some(author) = w.author.filter(|a| a.starts_with("agent:")) {
        return format!("Written by {}", actor_words(author, staff));
    }
    if w.author == Some(crate::cx::ACTOR) {
        return "Written by Cx Agent, held back".into();
    }
    if w.actor.is_some_and(|a| a.starts_with("import:")) {
        return "Caused by an import".into();
    }
    match w.reason {
        Some("agent") => match w.actor {
            Some(a) if a.starts_with("agent:") => format!("From {}", actor_words(a, staff)),
            // A person's workflow, to an address only an agent wrote.
            Some(a) if a.starts_with("person:") => "To an address an agent wrote".into(),
            _ => "From an agent".into(),
        },
        Some("form") if w.actor.is_some_and(|a| a.starts_with("hook:")) => "From a webhook".into(),
        Some("form") if w.actor.is_some_and(|a| a.starts_with("booking:")) => {
            "From an online booking".into()
        }
        Some("form") if w.actor == Some("visit") => "From a website visit".into(),
        Some("form") => "From a form".into(),
        Some("late") => "Late".into(),
        Some("restore") => "After a restore".into(),
        _ => "Waiting for you".into(),
    }
}

/// The state of exactly the shown number, in the words the contact page uses.
pub(crate) fn text_consent_words(out: bool, consented: bool, note: &str) -> String {
    if out {
        "Opted out of texts".into()
    } else if consented && !note.is_empty() {
        format!("Consented — {note}")
    } else if consented {
        "Consented".into()
    } else {
        "No consent".into()
    }
}

/// The whole message as it would go: to whom, why it waits, the subject and every word, and for
/// a text how many texts it takes. What a person reads here is what Send sends.
fn whole_message(w: &send::Waiting) -> Markup {
    html! {
        span.row-sub.row-to {
            @if w.to.is_empty() {
                (if w.channel == "text" { "No phone number" } else { "No email address" })
            } @else { span.mono { (shown_phone(&w.to)) } }
            @if w.channel == "text" {
                " · " (text_consent_words(w.text_out, w.text_consented, &w.text_consent_note))
            }
            " · " (w.why)
        }
        @if w.channel != "text" { span.msg-subject { (w.subject) } }
        span.msg-body { (w.body) }
        @if w.channel == "text" { span.row-sub.t-meta { "Text, " (crate::texts::length_words(&w.body)) } }
    }
}

fn tile(name: &str) -> String {
    if !name.chars().any(char::is_alphabetic) {
        return "#".into();
    }
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

fn held_request(r: &webstep::HeldRequest, can_write: bool) -> Markup {
    let to = |what: &str| format!("/runs/{}/request/{what}", r.run);
    html! {
        div.row.inbox-row {
            span.tile { (tile(&r.name)) }
            div.row-main {
                span.row-title { a href=(format!("/contacts/{}", r.contact_id)) { (shown_phone(&r.name)) } }
                span.row-sub.row-to { span.mono { (r.host) } " · After a restore" @if r.paused { " · Goes when its workflow resumes" } }
                span.msg-body {
                    (r.method) " web request in " a href=(format!("/runs/{}", r.run)) { (r.workflow) }
                }
            }
            @if can_write {
                div.row-end.row-actions {
                    form method="post" action=(to("send")) {
                        input type="hidden" name="node" value=(r.node);
                        button.btn.btn-sm type="submit" { "Send" }
                    }
                    details.actions-menu {
                        summary.btn.btn-icon.btn-sm aria-label="More actions" { (icon(DOTS)) }
                        div.menu {
                            form method="post" action=(to("discard")) {
                                input type="hidden" name="node" value=(r.node);
                                button.menu-item type="submit" { "Discard" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The notices and email sections of Today, in order.
pub fn sections(
    m: &TodayMail,
    staff: &[db::StaffRow],
    can_write: bool,
    admin: bool,
    now: i64,
) -> Markup {
    html! {
        @if m.catching_up { (notice("Messages are waiting for this app to catch up.")) }
        @if m.attention {
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Email needs attention. Messages wait until it's reconnected." } }
                @if admin { a.btn href="/settings/email" { "Reconnect" } }
            }
        }
        @if m.texts_attention {
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Texts need attention. Texts wait until they're reconnected." } }
                @if admin { a.btn href="/settings/texts" { "Reconnect" } }
            }
        }
        @if m.limit_hit > 0 {
            (notice(&format!(
                "Today's email limit was reached. {} {} sent.",
                m.limit_hit,
                if m.limit_hit == 1 { "message wasn't" } else { "messages weren't" }
            )))
        }
        @if m.texts_limit_hit > 0 {
            (notice(&format!(
                "Today's text limit was reached. {} {} sent.",
                m.texts_limit_hit,
                if m.texts_limit_hit == 1 { "text wasn't" } else { "texts weren't" }
            )))
        }
        @if m.cx_attention {
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Cx Agent needs attention. The key has to be pasted again." } }
                @if admin { a.btn href="/settings/cx" { "Open Cx Agent" } }
            }
        }
        @if let Some(words) = m.cx_model.as_deref().and_then(cx_ui::model_problem) {
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { (words) } }
                @if admin { a.btn href="/settings/cx" { "Open Cx Agent" } }
            }
        }
        @if let Some(lifts) = &m.cx_limit {
            div.notice.notice-accent role="status" {
                (icon(ALERT))
                div.notice-body {
                    span.notice-title { "Cx Agent reached today's limit." }
                    @if !lifts.is_empty() { span { "It starts again on " (lifts) "." } }
                }
                a.btn href="/settings/cx" { "Open Cx Agent" }
            }
        }
        @for (id, name, by) in &m.drafts {
            div.notice.notice-accent role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { (actor_label(by, staff)) " drafted \u{201c}" (name) "\u{201d}." } }
                a.btn href=(format!("/workflows/{id}/publish")) { "Review" }
            }
        }
        @if let Some(line) = &m.cx_stopped { (notice(line)) }
        @for (id, why) in &m.groups {
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { (crate::groups::why_words(why)) } }
                @if admin { a.btn href=(format!("/groups/{id}")) { "Open group message" } }
            }
        }
        @if m.flood { (notice("Some form follow-ups were skipped because of a burst of submissions.")) }
        @if let Some(run) = m.alert_missed {
            div.notice.notice-accent role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "A team alert didn't reach everyone in the last day." } }
                a.btn href=(format!("/runs/{run}")) { "See why" }
            }
        }
        @if admin {
            @for (agent, on_what) in &m.agent_limits {
                (notice(&format!(
                    "{} reached today's limit for {on_what}.",
                    actor_label(agent, staff)
                )))
            }
        }
        // An empty card says nothing: Today only names what needs doing.
        @let waits = m.waiting_count + m.request_count;
        @if waits > 0 || !m.waiting.is_empty() {
            section.card.section aria-label="Waiting for you" {
                div.section-head {
                    h2.t-section { "Waiting for you" }
                    @if waits > 0 { span.t-meta { (waits) } }
                }
                div.rows {
                    @for w in &m.waiting {
                        // On a phone the buttons go under the words, which get the whole width.
                        div.row.inbox-row {
                            span.tile { (tile(&w.name)) }
                            div.row-main {
                                span.row-title { a href=(format!("/contacts/{}", w.contact_id)) { (shown_phone(&w.name)) } }
                                (whole_message(w))
                                @if m.booked.contains(&w.id) { div.t-meta { (cx::STANDS) } }
                            }
                            @if can_write {
                                div.row-end.row-actions {
                                    form method="post" action=(format!("/messages/{}/send", w.id)) {
                                        input type="hidden" name="seen" value=(w.seen());
                                        button.btn.btn-sm type="submit" { @if w.state == "unconfirmed" { "Send again" } @else { "Send" } }
                                    }
                                    details.actions-menu {
                                        summary.btn.btn-icon.btn-sm aria-label="More actions" { (icon(DOTS)) }
                                        div.menu {
                                            @if w.state != "unconfirmed" {
                                                a.menu-item href=(format!("/messages/{}", w.id)) { "Edit" }
                                            }
                                            form method="post" action=(format!("/messages/{}/discard", w.id)) {
                                                button.menu-item type="submit" { @if w.state == "unconfirmed" { "Skip" } @else { "Discard" } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Any more come up as these are settled.
                    @for r in &m.requests { (held_request(r, can_write)) }
                }
                @if m.waiting.iter().any(|w| w.state == "unconfirmed") {
                    div.t-meta { "We couldn't confirm these were sent. Send again or skip?" }
                }
                @if let Some(next) = m.waiting_next {
                    div.pager { a.btn href=(format!("/today?waiting={next}")) { "More messages" } }
                }
            }
        }
        @if !m.replies.is_empty() {
            section.card.section aria-label="Replies" {
                div.section-head {
                    h2.t-section { "Replies" }
                    span.t-meta { (m.reply_count) }
                }
                div.rows {
                    @for r in &m.replies {
                        div.row {
                            span.tile { (tile(&r.name)) }
                            div.row-main {
                                span.row-title { a href=(format!("/conversations/{}#latest", r.contact_id)) { (r.name) } }
                                span.row-sub { (r.first_line) }
                                @if let Some(why) = &r.cx { span.row-sub.row-to { (why) } }
                                span.row-sub.t-meta {
                                    (if r.channel == "text" { "Text, " } else { "Email, " }) (ago(now, r.at).to_lowercase())
                                    @if r.count > 1 { " \u{00b7} " (r.count) " messages" }
                                }
                            }
                            @if can_write {
                                form.row-end method="post" action=(format!("/messages/{}/done", r.id)) {
                                    button.btn.btn-sm type="submit" { "Done" }
                                }
                            }
                        }
                    }
                }
            }
        }
        @if !m.trouble.is_empty() || !m.failed_runs.is_empty() || !m.turned_away.is_empty() {
            section.card.section aria-label="Having trouble" {
                div.section-head { h2.t-section { "Having trouble" } }
                div.rows {
                    @for (run, name, workflow) in &m.failed_runs {
                        a.row href=(format!("/runs/{run}")) {
                            span.tile { (tile(name)) }
                            div.row-main {
                                span.row-title { span { (name) } }
                                span.row-sub.row-to { (workflow) " \u{00b7} This run needs attention" }
                            }
                        }
                    }
                    @for (workflow, name, n) in &m.turned_away {
                        a.row href=(format!("/workflows/{workflow}/runs?state=refused")) {
                            span.tile { (tile(name)) }
                            div.row-main {
                                span.row-title { span { (name) } }
                                span.row-sub.row-to { "Reached a limit, so it didn't start " @if *n == 1 { "1 time" } @else { (n) " times" } }
                            }
                        }
                    }
                    @for t in &m.trouble {
                        @let to = shown_phone(&t.to);
                        div.row {
                            span.tile { (tile(&t.name)) }
                            div.row-main {
                                span.row-title { a href=(format!("/conversations/{}#latest", t.contact_id)) { (t.name) } }
                                span.row-sub.row-to {
                                    @if to != t.name.as_str() { span.mono { (to) } " · " }
                                    "Not sent: " (send::reason(&t.channel, &t.code).to_lowercase())
                                }
                                @if m.booked.contains(&t.id) { span.row-sub.row-to { (cx::STANDS) } }
                            }
                            @if can_write {
                                form.row-end method="post" action=(format!("/messages/{}/done", t.id)) {
                                    button.btn.btn-sm type="submit" { "Done" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn member_only() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see the Dashboard but not change it.",
    )
}

fn actor_of(me: &Person) -> String {
    format!("person:{}", me.email)
}

/// "Changed" beside a field that differs from the page the person saw.
fn mark(changed: bool) -> Markup {
    html! { @if changed { " " span.changed { "Changed" } } }
}

/// Who it goes to, and why it waits, with whatever of that changed marked.
fn recipient(w: &send::Waiting, changed: [bool; send::SHOWN]) -> Markup {
    let [to, name, _, _, why, consent] = changed;
    html! {
        div.field {
            label { "To" (mark(to || name || consent)) }
            div { (shown_phone(&w.name)) }
            div.mono.wrap { (shown_phone(&w.to)) }
            @if w.channel == "text" {
                div.t-meta { (text_consent_words(w.text_out, w.text_consented, &w.text_consent_note)) }
            }
            div.t-meta { (w.why) (mark(why)) }
        }
    }
}

/// A waiting message, and the sentence when Send was refused or the edit was not right.
fn edit_markup(
    me: &Person,
    h: &HeaderMap,
    id: i64,
    w: &send::Waiting,
    seen: &str,
    problem: Option<&str>,
    changed: [bool; send::SHOWN],
) -> Markup {
    let text = w.channel == "text";
    let title = if text { "Edit text" } else { "Edit email" };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            @if let Some(msg) = problem {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
            }
            form.stack-sm method="post" action=(format!("/messages/{id}/send")) {
                input type="hidden" name="seen" value=(seen);
                (recipient(w, changed))
                @if text {
                    div.field {
                        label for="body" { "Text" (mark(changed[3])) }
                        textarea.textarea id="body" name="body" rows="5" maxlength="1600" data-text-count="text-count" { (w.body) }
                    }
                    output.t-meta id="text-count" aria-live="polite" { (crate::texts::length_words(&w.body)) }
                } @else {
                    div.field {
                        label for="subject" { "Subject" (mark(changed[2])) }
                        input.input id="subject" name="subject" value=(w.subject) maxlength="200" autocomplete="off";
                    }
                    div.field {
                        label for="body" { "Message" (mark(changed[3])) }
                        textarea.textarea id="body" name="body" rows="10" maxlength="10000" { (w.body) }
                        @if w.designed { span.t-meta { "This is a designed email. If you change the words, it goes as plain text." } }
                    }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Send" }
                    a.btn href="/today" { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &format!("/messages/{id}"),
        title,
        &[("Dashboard", "/today"), (title, "")],
        body,
    )
}

/// Send was refused because something shown changed after the person saw it: the message as it
/// is now, whole, with what changed marked, to read before sending.
fn look_again(me: &Person, h: &HeaderMap, id: i64, w: &send::Waiting, saw: &str) -> Markup {
    let changed = w.changed(saw);
    let text = w.channel == "text";
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Look again" } }
            (notice("This message changed after you saw it."))
            form.stack-sm method="post" action=(format!("/messages/{id}/send")) {
                input type="hidden" name="seen" value=(w.seen());
                (recipient(w, changed))
                @if !text { div.field { label { "Subject" (mark(changed[2])) } div { (w.subject) } } }
                div.field { label { (if text { "Text" } else { "Message" }) (mark(changed[3])) } div.msg-body { (w.body) } }
                @if text { div.t-meta { (crate::texts::length_words(&w.body)) } }
                div.form-actions {
                    button.btn.btn-primary type="submit" { @if w.state == "unconfirmed" { "Send again" } @else { "Send" } }
                    @if w.state == "waiting" { a.btn href=(format!("/messages/{id}")) { "Edit" } }
                    a.btn href="/today" { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/today",
        "Look again",
        &[("Dashboard", "/today"), ("Look again", "")],
        body,
    )
}

fn editable(c: &Connection, id: i64) -> rusqlite::Result<Option<send::Waiting>> {
    Ok(send::waiting(c, id)?.filter(|w| w.state == "waiting"))
}

pub async fn message_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    match s.db.call(move |c| editable(c, id)).await {
        Ok(Some(w)) => {
            edit_markup(&me, &h, id, &w, &w.seen(), None, Default::default()).into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct EditForm {
    subject: Option<String>,
    body: Option<String>,
    #[serde(default)]
    seen: String,
}

/// Send (from Today, or after Edit). Queued, never sent here: every check still applies. It
/// sends what the page showed, and only that.
pub async fn approve_message(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<EditForm>,
) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    let edited = match &f.body {
        Some(body) => {
            let w = match s.db.call(move |c| editable(c, id)).await {
                Ok(Some(w)) => w,
                Ok(None) => return Redirect::to("/today").into_response(),
                Err(_) => return oops(),
            };
            let subject = f.subject.clone().unwrap_or_default();
            let (subject_line, text) = (send::one_line(&subject, 200), clean_note(body));
            let problem = if w.channel == "text" {
                text_problem(body, &text)
            } else {
                email_problem(&subject, &subject_line, &text)
            };
            if let Some(problem) = problem {
                let typed = send::Waiting {
                    subject,
                    body: body.clone(),
                    ..w
                };
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    edit_markup(
                        &me,
                        &h,
                        id,
                        &typed,
                        &f.seen,
                        Some(problem),
                        Default::default(),
                    ),
                )
                    .into_response();
            }
            Some((subject_line, text))
        }
        _ => None,
    };
    let actor = actor_of(&me);
    let now = now_ms();
    let seen = f.seen.clone();
    let was_edit = edited.is_some();
    let done =
        s.db.call(move |c| {
            let edited = edited.as_ref().map(|(a, b)| (a.as_str(), b.as_str()));
            Ok(match send::approve(c, id, &seen, edited, &actor, now)? {
                Settled::Changed => send::waiting(c, id)?,
                _ => None,
            })
        })
        .await;
    match done {
        Ok(None) => {
            s.outbox.notify_one();
            s.wake.notify_one();
            Redirect::to("/today").into_response()
        }
        Ok(Some(now_shown)) => {
            let page = if was_edit && now_shown.state == "waiting" {
                edit_markup(
                    &me,
                    &h,
                    id,
                    &now_shown,
                    &now_shown.seen(),
                    Some("This message changed after you saw it."),
                    now_shown.changed(&f.seen),
                )
            } else {
                look_again(&me, &h, id, &now_shown, &f.seen)
            };
            (StatusCode::CONFLICT, page).into_response()
        }
        Err(_) => oops(),
    }
}

pub async fn discard_message(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    let actor = actor_of(&me);
    match s
        .db
        .call(move |c| send::discard(c, id, &actor, now_ms()))
        .await
    {
        Ok(_) => {
            s.wake.notify_one();
            Redirect::to("/today").into_response()
        }
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct RequestForm {
    /// The step the page showed: a run that has moved on is left alone.
    node: String,
}

async fn settle_request(s: &AppState, me: &Person, run: i64, node: String, send: bool) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    let actor = actor_of(me);
    match s
        .db
        .call(move |c| webstep::settle(c, run, &node, send, &actor, now_ms()))
        .await
    {
        Ok(()) => {
            s.hooks.web.wake.notify_one();
            s.wake.notify_one();
            Redirect::to("/today").into_response()
        }
        Err(_) => oops(),
    }
}

pub async fn send_request(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(run): Path<i64>,
    Form(f): Form<RequestForm>,
) -> Response {
    settle_request(&s, &me, run, f.node, true).await
}

pub async fn discard_request(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(run): Path<i64>,
    Form(f): Form<RequestForm>,
) -> Response {
    settle_request(&s, &me, run, f.node, false).await
}

/// A person decides on a text that may mean stop: stop texting this number, or keep texting.
async fn settle_ask(s: &AppState, me: &Person, id: i64, stop: bool) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    let actor = actor_of(me);
    match s
        .db
        .call(move |c| crate::inbox::settle_ask(c, id, stop, &actor, now_ms()))
        .await
    {
        Ok(_) => Redirect::to("/today").into_response(),
        Err(_) => oops(),
    }
}

pub async fn stop_texts(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    settle_ask(&s, &me, id, true).await
}

pub async fn keep_texting(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    settle_ask(&s, &me, id, false).await
}

pub async fn reply_done(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return member_only();
    }
    let actor = format!("person:{}", me.email);
    let done = s.db.call(move |c| {
        let (tx, now) = (db::unit(c)?, now_ms());
        // A message that didn't go leaves "Having trouble"; nothing else about it changes.
        tx.execute(
            "UPDATE messages SET handled_at = ?1 WHERE id = ?2 AND direction = 'out'
               AND state = 'failed' AND handled_at IS NULL",
            params![now, id],
        )?;
        // The row stood for this message and the person's earlier ones.
        let earlier = tx
            .prepare(&format!(
                "SELECT id FROM messages WHERE id < ?1 AND {UNANSWERED}
                   AND contact_id = (SELECT contact_id FROM messages WHERE id = ?1)"
            ))?
            .query_map([id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let handled = send::handled(&tx, id, now)?;
        if handled {
            for id in earlier {
                send::handled(&tx, id, now)?;
            }
        }
        if handled
            && let Some(contact) =
                tx.query_row("SELECT contact_id FROM messages WHERE id = ?1", [id], |r| {
                    r.get::<_, Option<i64>>(0)
                })?
        {
            // Done ends a hand-off's silence for this conversation too.
            cx::done(&tx, contact, &actor, now)?;
        }
        tx.commit()
    });
    match done.await {
        Ok(_) => Redirect::to("/today").into_response(),
        Err(_) => oops(),
    }
}

#[cfg(test)]
mod tests {
    use super::text_consent_words;

    #[test]
    fn consent_words_name_every_state_and_an_opt_out_wins() {
        assert_eq!(
            text_consent_words(true, true, "Said yes"),
            "Opted out of texts"
        );
        assert_eq!(text_consent_words(true, false, ""), "Opted out of texts");
        assert_eq!(
            text_consent_words(false, true, "Said yes"),
            "Consented — Said yes"
        );
        assert_eq!(text_consent_words(false, true, ""), "Consented");
        assert_eq!(text_consent_words(false, false, "Said yes"), "No consent");
        let shown = maud::html! { (text_consent_words(false, true, "<b>yes</b>")) }.into_string();
        assert_eq!(shown, "Consented — &lt;b&gt;yes&lt;/b&gt;");
    }
}
