//! Settings, then Apps, Agent activity: what each key and agent did, who approved
//! the messages they drafted, and a way to put back a field they changed. Admins only, like the
//! keys list, and only where the API is turned on.

use crate::auth::{Person, Role};
use crate::db::{self, DealEdit, DealUpdate, NewContact, UpdateResult};
use crate::email_ui::admin_only;
use crate::web::{action_words, actor_label, actor_of, bare, money_record, oops};
use crate::webhooks_ui::page as framed;
use crate::{AppState, now_ms, time};
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const PAGE: usize = 50;
const HERE: &str = "/settings/agents";
const EMPTY: &str = "(empty)";
const CONTACT_FIELDS: [&str; 6] = [
    "first name",
    "last name",
    "email",
    "phone",
    "company",
    "owner",
];
const DEAL_FIELDS: [&str; 3] = ["title", "value", "owner"];

fn closed(s: &AppState, me: &Person) -> Option<Response> {
    if me.role != Role::Admin {
        return Some(admin_only());
    }
    (!s.public_api).then(|| bare(StatusCode::NOT_FOUND, "This page doesn't exist."))
}

// ---- One field an agent changed ------------------------------------------------------------

/// What an agent's "edited contact" or "edited deal" line says: one field, from one value to
/// another. The line is the only record of the old value, so a line that is cut short, or whose
/// values hold the arrow, is not put back.
struct Edit {
    deal: bool,
    id: i64,
    field: String,
    from: String,
    to: String,
}

fn parse(action: &str, object: &str, detail: &str) -> Option<Edit> {
    let (deal, fields, prefix) = match action {
        "edited contact" => (false, &CONTACT_FIELDS[..], "contact:"),
        "edited deal" => (true, &DEAL_FIELDS[..], "deal:"),
        _ => return None,
    };
    let id = object.strip_prefix(prefix)?.parse().ok()?;
    let (field, values) = detail.split_once(": ")?;
    let (from, to) = values.split_once(" → ")?;
    (fields.contains(&field) && !to.contains(" → ") && detail.chars().count() < 1024).then(|| {
        Edit {
            deal,
            id,
            field: field.into(),
            from: from.into(),
            to: to.into(),
        }
    })
}

/// "USD 1,200.00" as its currency and minor units.
fn money(words: &str) -> Option<(String, i64)> {
    let (currency, amount) = words.split_once(' ')?;
    let digits: String = amount.chars().filter(|c| *c != ',' && *c != '.').collect();
    Some((currency.into(), digits.parse().ok()?))
}

/// What the field holds now, in the words the line used.
fn holds(c: &Connection, e: &Edit) -> rusqlite::Result<Option<String>> {
    let was = |v: &Option<String>| v.clone().unwrap_or_default();
    Ok(if e.deal {
        db::deal(c, e.id)?.map(|d| match e.field.as_str() {
            "title" => d.title,
            "value" => money_record(d.value_cents, &d.currency),
            _ => d.owner_email.unwrap_or_else(|| EMPTY.into()),
        })
    } else {
        db::contact(c, e.id)?.map(|k| match e.field.as_str() {
            "first name" => k.first_name,
            "last name" => k.last_name,
            "email" => was(&k.email),
            "phone" => was(&k.phone),
            "company" => k.company,
            _ => was(&k.owner_email),
        })
    })
}

enum Undone {
    Yes,
    /// Not an edit that can be put back, or what it edited is gone.
    Cannot,
    Changed,
    Refused,
}

/// Puts the old value back as `actor`, if the field still holds what the agent wrote. The
/// database serves one job at a time, so nothing changes between the look and the write.
fn put_back(c: &Connection, activity: i64, actor: &str, now: i64) -> rusqlite::Result<Undone> {
    let line: Option<(String, String, String, String)> = c
        .query_row(
            "SELECT actor, action, object, coalesce(detail, '') FROM activity WHERE id = ?1",
            [activity],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((by, action, object, detail)) = line else {
        return Ok(Undone::Cannot);
    };
    let Some(e) = parse(&action, &object, &detail).filter(|_| by.starts_with("agent:")) else {
        return Ok(Undone::Cannot);
    };
    let Some(now_holds) = holds(c, &e)? else {
        return Ok(Undone::Cannot);
    };
    if now_holds != e.to {
        return Ok(Undone::Changed);
    }
    let old = (e.from != EMPTY).then(|| e.from.clone());
    if e.deal {
        let Some(d) = db::deal(c, e.id)? else {
            return Ok(Undone::Cannot);
        };
        let mut n = DealEdit {
            title: d.title,
            value_cents: d.value_cents,
            currency: d.currency,
            owner_email: d.owner_email,
        };
        match e.field.as_str() {
            "title" => n.title = e.from.clone(),
            "value" => {
                let Some((currency, cents)) = money(&e.from) else {
                    return Ok(Undone::Cannot);
                };
                (n.currency, n.value_cents) = (currency, cents);
            }
            _ => n.owner_email = old,
        }
        return Ok(match db::update_deal(c, e.id, &n, actor, now)? {
            DealUpdate::Yes => Undone::Yes,
            DealUpdate::Missing => Undone::Cannot,
            DealUpdate::OwnerUnknown => Undone::Refused,
        });
    }
    let Some(k) = db::contact(c, e.id)? else {
        return Ok(Undone::Cannot);
    };
    let (mut owner, unseen): (_, bool) = (
        k.owner_email.clone(),
        c.query_row(
            "SELECT email_from_agent FROM contacts WHERE id = ?1",
            [e.id],
            |r| r.get(0),
        )?,
    );
    let mut n = NewContact {
        first_name: k.first_name,
        last_name: k.last_name,
        email: k.email,
        phone: k.phone,
        company: k.company,
    };
    // Written back as typed, so the empty state is empty and not the word for it.
    let text = old.clone().unwrap_or_default();
    match e.field.as_str() {
        "first name" => n.first_name = text,
        "last name" => n.last_name = text,
        "email" => n.email = old,
        "phone" => n.phone = old,
        "company" => n.company = text,
        _ => owner = old,
    }
    let result = db::update_contact(c, e.id, &n, owner.as_deref(), actor, now)?;
    if matches!(result, UpdateResult::Yes) && unseen && e.field != "email" {
        // Saving as a person says the address was looked at; putting back a name did not look.
        c.execute(
            "UPDATE contacts SET email_from_agent = 1 WHERE id = ?1",
            [e.id],
        )?;
    }
    Ok(match result {
        UpdateResult::Yes => Undone::Yes,
        UpdateResult::Missing => Undone::Cannot,
        UpdateResult::EmailTaken => Undone::Refused,
        UpdateResult::PhoneTaken => Undone::Refused,
        UpdateResult::OwnerUnknown => Undone::Refused,
    })
}

// ---- The list -------------------------------------------------------------------------------

/// The state, who approved it, when it went, and its contact.
type Drafted = (String, Option<String>, Option<i64>, Option<i64>);

struct Line {
    id: i64,
    at: i64,
    actor: String,
    action: String,
    object: String,
    detail: String,
    /// The drafted message: its state, who approved it, when it went, and its contact.
    message: Option<Drafted>,
    /// Who discarded it, and when.
    discarded: Option<(String, i64)>,
    /// What it was done to: where to open it, and its name.
    on: Option<(String, String)>,
    undo: Option<bool>,
}

struct View {
    lines: Vec<Line>,
    next: Option<(i64, i64)>,
    agents: Vec<(String, String)>,
    made_by: HashMap<String, String>,
    staff: Vec<db::StaffRow>,
    zone: String,
}

fn name_of(c: &Connection, contact: i64) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT trim(first_name || ' ' || last_name) FROM contacts WHERE id = ?1",
        [contact],
        |r| r.get(0),
    )
    .optional()
}

fn on(
    c: &Connection,
    object: &str,
    contact: Option<i64>,
) -> rusqlite::Result<Option<(String, String)>> {
    let said = |name: String, fallback: &str| {
        if name.is_empty() {
            fallback.to_owned()
        } else {
            name
        }
    };
    if let Some(id) = object
        .strip_prefix("deal:")
        .and_then(|n| n.parse::<i64>().ok())
    {
        return Ok(db::deal(c, id)?.map(|d| {
            (
                format!("/pipeline/deals/{id}"),
                format!("Opportunity {}", said(d.title, "(no title)")),
            )
        }));
    }
    let id = match object
        .strip_prefix("contact:")
        .and_then(|n| n.parse::<i64>().ok())
    {
        Some(id) => id,
        None => match contact {
            Some(id) => id,
            None => return Ok(None),
        },
    };
    Ok(name_of(c, id)?.map(|name| (format!("/contacts/{id}"), said(name, "(no name)"))))
}

fn load(c: &Connection, by: &str, before: Option<(i64, i64)>) -> rusqlite::Result<View> {
    let (from, to) = (format!("agent:{by}:"), format!("agent:{by};"));
    let mut st = c.prepare(
        "SELECT a.id, a.at, a.actor, a.action, a.object, coalesce(a.detail, ''),
                m.state, m.approved_by, m.sent_at, m.contact_id
         FROM activity a
         LEFT JOIN messages m ON m.id = CASE WHEN a.action LIKE 'drafted%' THEN CAST(substr(a.object, 9) AS INTEGER) END
         WHERE substr(a.actor, 1, 6) = 'agent:'
           AND (?1 = '' OR (a.actor >= ?2 AND a.actor < ?3))
           AND (?4 IS NULL OR a.at < ?4 OR (a.at = ?4 AND a.id < ?5))
         ORDER BY a.at DESC, a.id DESC LIMIT ?6",
    )?;
    let mut lines = st
        .query_map(
            params![
                by,
                from,
                to,
                before.map(|b| b.0),
                before.map_or(0, |b| b.1),
                PAGE as i64 + 1
            ],
            |r| {
                let state: Option<String> = r.get(6)?;
                Ok(Line {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    actor: r.get(2)?,
                    action: r.get(3)?,
                    object: r.get(4)?,
                    detail: r.get(5)?,
                    message: match state {
                        Some(s) => Some((s, r.get(7)?, r.get(8)?, r.get(9)?)),
                        None => None,
                    },
                    discarded: None,
                    on: None,
                    undo: None,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = (lines.len() > PAGE).then(|| {
        lines.truncate(PAGE);
        let last = &lines[PAGE - 1];
        (last.at, last.id)
    });
    for l in &mut lines {
        l.on = on(c, &l.object, l.message.as_ref().and_then(|m| m.3))?;
        if matches!(&l.message, Some((s, ..)) if s == "discarded") {
            l.discarded = c
                .query_row(
                    "SELECT actor, at FROM activity WHERE object = ?1 AND action LIKE 'discarded%'
                     ORDER BY at DESC, id DESC LIMIT 1",
                    [&l.object],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
        }
        if let Some(e) = parse(&l.action, &l.object, &l.detail) {
            l.undo = holds(c, &e)?.map(|now| now == e.to);
        }
    }
    let agents = c
        .prepare("SELECT id, name FROM agents ORDER BY name, id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let made_by = c
        .prepare("SELECT id, created_by FROM api_keys")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(View {
        lines,
        next,
        agents,
        made_by,
        staff: db::names_list(c)?,
        zone: db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into()),
    })
}

fn message_state(l: &Line, v: &View) -> Markup {
    let who = |actor: &str| actor_label(actor, &v.staff);
    let when = |at: i64| time::moment_label(at, &v.zone);
    html! {
        @match &l.message {
            None => {}
            Some((state, approved, sent, _)) => {
                span.row-sub.row-to {
                    @match state.as_str() {
                        "waiting" | "unconfirmed" => "Waiting for a person on the Dashboard",
                        "discarded" => {
                            "Discarded"
                            @if let Some((by, at)) = &l.discarded { " by " (who(by)) " on " (when(*at)) }
                        }
                        _ => {
                            @let approver = approved.as_deref().map(who);
                            @match (sent, state.as_str()) {
                                (Some(at), "sent" | "delivered") => { "Sent on " (when(*at)) }
                                (_, "failed") => "Sending failed",
                                _ => "Approved, sending",
                            }
                            @if let Some(name) = approver { ", approved by " (name) }
                        }
                    }
                }
            }
        }
    }
}

fn link_to(by: &str, before: Option<(i64, i64)>) -> String {
    let mut q = form_urlencoded::Serializer::new(String::new());
    if !by.is_empty() {
        q.append_pair("by", by);
    }
    if let Some((at, id)) = before {
        q.append_pair("before", &format!("{at}.{id}"));
    }
    let q = q.finish();
    if q.is_empty() {
        HERE.into()
    } else {
        format!("{HERE}?{q}")
    }
}

async fn show(s: &AppState, me: &Person, h: &HeaderMap, q: &HashMap<String, String>) -> Response {
    let by = q.get("by").cloned().unwrap_or_default();
    let before = q.get("before").and_then(|b| {
        let (at, id) = b.split_once('.')?;
        Some((at.parse().ok()?, id.parse().ok()?))
    });
    let wanted = by.clone();
    let Ok(v) = s.db.call(move |c| load(c, &wanted, before)).await else {
        return oops();
    };
    let said = match q.get("said").map(String::as_str) {
        Some("undone") => Some("Put back."),
        Some("changed") => Some("Changed since. Open the contact."),
        Some("cannot") => Some("That change can't be put back."),
        Some("other") => Some("Not put back. Open the contact."),
        _ => None,
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Agent activity" } }
            p.t-meta { "What each key and agent did, newest first. A message an agent wrote still waits for a person on the Dashboard." }
            @if let Some(said) = said { p.notice role="status" { (said) } }
            @if v.agents.len() > 1 {
                div.toolbar { (who_filter(&v.agents, &by)) }
            }
            @if v.lines.is_empty() {
                div.state { h2.t-section { "Nothing yet" } p.t-meta { "Nothing has been done by a key or an agent." } }
            } @else {
                div.rows {
                    @for l in &v.lines {
                        div.row.inbox-row {
                            div.row-main {
                                span.row-title { span { (actor_label(&l.actor, &v.staff)) " " (action_words(&l.action)) } }
                                @if !l.detail.is_empty() { span.row-sub.row-to { (l.detail) } }
                                @if let Some((href, name)) = &l.on {
                                    span.row-sub.row-to { "On " a href=(href) { (name) } }
                                }
                                (message_state(l, &v))
                                span.row-sub.row-to {
                                    (time::moment_label(l.at, &v.zone))
                                    @if let Some(maker) = l.actor.strip_prefix("agent:").and_then(|r| r.rsplit_once(':')).and_then(|(id, _)| v.made_by.get(id)) {
                                        " · key made by " (actor_label(&format!("person:{maker}"), &v.staff))
                                    }
                                }
                            }
                            @match l.undo {
                                Some(true) => {
                                    form.row-end method="post" action="/settings/agents/undo" {
                                        input type="hidden" name="id" value=(l.id);
                                        button.btn.btn-sm type="submit" { "Undo" }
                                    }
                                }
                                Some(false) => { div.row-end { span.t-meta { "Changed since" } } }
                                None => {}
                            }
                        }
                    }
                }
            }
            @if let Some(next) = v.next { div.pager { a.btn href=(link_to(&by, Some(next))) { "Older" } } }
            p.t-meta { (crate::calendar_ui::zone_line(me, &v.zone)) }
        }
    };
    framed(me, h, ("Agent activity", HERE), body).into_response()
}

pub async fn page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    show(&s, &me, &h, &q).await
}

pub async fn undo(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    let Some(id) = f.get("id").and_then(|i| i.parse::<i64>().ok()) else {
        return bare(StatusCode::BAD_REQUEST, "That isn't a change to put back.");
    };
    let actor = actor_of(&me);
    let said = match s.db.call(move |c| put_back(c, id, &actor, now_ms())).await {
        Ok(Undone::Yes) => "undone",
        Ok(Undone::Changed) => "changed",
        Ok(Undone::Cannot) => "cannot",
        Ok(Undone::Refused) => "other",
        Err(_) => return oops(),
    };
    Redirect::to(&format!("{HERE}?said={said}")).into_response()
}

/// The house picker; two keys may share a name, so the id tells them apart.
fn who_filter(agents: &[(String, String)], by: &str) -> Markup {
    let words: Vec<String> = agents
        .iter()
        .map(
            |(id, name)| match agents.iter().filter(|(_, n)| n == name).count() {
                1 => name.clone(),
                _ => format!("{name} ({id})"),
            },
        )
        .collect();
    let mut options = vec![(HERE.to_owned(), "Everyone", by.is_empty())];
    for ((id, _), words) in agents.iter().zip(&words) {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("by", id)
            .finish();
        options.push((format!("{HERE}?{query}"), words, id == by));
    }
    crate::web::pick("Who", &options)
}
