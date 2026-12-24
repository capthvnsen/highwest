//! Settings → Import → Move to HighWest.

use crate::auth::{Person, Role};
use crate::email::Secret;
use crate::move_client::plain_id;
use crate::move_data::{self as mv, At, Data, Move};
use crate::web::{bare, icon, oops, shell, theme_of};
use crate::{AppState, db, now_ms, time};
use axum::extract::{Extension, Form, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const HERE: &str = "/settings/move";
const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";

/// Each permission the key needs, as the old account names it, and what it is for.
const PERMISSIONS: [(&str, &str); 9] = [
    ("locations.readonly", "the account's name"),
    ("locations/customFields.readonly", "custom fields"),
    ("users.readonly", "whose contacts are whose"),
    ("contacts.readonly", "contacts, notes, tasks and opt-outs"),
    ("opportunities.readonly", "pipelines and deals"),
    ("conversations/message.readonly", "emails and texts"),
    ("calendars.readonly", "calendars"),
    ("calendars/events.readonly", "appointments"),
    (
        "workflows.readonly",
        "workflows, which move on their own page",
    ),
];

fn refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "Only an admin can move an account in.",
    )
}

fn framed(me: &Person, h: &HeaderMap, status: StatusCode, reload: bool, body: Markup) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Move to HighWest" } }
            (body)
        }
    };
    let crumbs = [
        ("Settings", "/settings"),
        ("Import", "/settings/import-export"),
        ("Move to HighWest", HERE),
    ];
    let page = shell(me, theme_of(h), HERE, "Move to HighWest", &crumbs, body);
    let mut res = (status, page).into_response();
    if reload {
        res.headers_mut()
            .insert(header::REFRESH, HeaderValue::from_static("10"));
    }
    res
}

fn notice(problem: Option<&str>) -> Markup {
    html! {
        @if let Some(problem) = problem {
            div.notice.notice-danger role="alert" {
                (icon(ALERT))
                div.notice-body { span.notice-title { (problem) } }
            }
        }
    }
}

fn grouped(n: i64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn count(n: i64, one: &str, many: &str) -> String {
    format!("{} {}", grouped(n), if n == 1 { one } else { many })
}

fn row(words: &str) -> Markup {
    html! { div.row { div.row-main { span.row-title { (words) } } } }
}

/// A form of one button.
fn press(action: &str, label: &str, main: bool) -> Markup {
    html! {
        form method="post" action=(format!("{HERE}/{action}")) data-native {
            button.btn.btn-primary[main] type="submit" { (label) }
        }
    }
}

fn first_page(problem: Option<&str>, location: &str) -> Markup {
    html! {
        (notice(problem))
        section.card.section {
            div.section-head { h2.t-section { "Connect your GoHighLevel account" } }
            p { "HighWest only reads the old account. It changes nothing there, and nothing is written here until you have seen what will come." }
            ol.stack-sm {
                li { "1. In GoHighLevel, open the account you're moving, not the agency. Go to Settings, then Business Profile, and copy the Location ID." }
                li { "2. Go to Settings, then Private Integrations, and create a new one. Any name will do." }
                li.stack-sm {
                    "3. Tick these permissions and no others:"
                    div.rows.rows-compact {
                        @for (scope, what) in PERMISSIONS {
                            div.row { div.row-main { span.row-title { (scope) } span.row-sub.row-to { (what) } } }
                        }
                    }
                }
                li { "4. Copy the token it shows. It shows it only once. Paste both here." }
            }
            form.stack method="post" action="/settings/move/check" data-native {
                div.field {
                    label for="location" { "Location ID" }
                    input.input id="location" name="location" value=(location) required maxlength="100" autocomplete="off" spellcheck="false";
                }
                (token_field(true))
                div.form-actions { button.btn.btn-primary type="submit" { "Check the account" } }
            }
        }
        (stays_behind())
    }
}

fn token_field(required: bool) -> Markup {
    html! {
        div.field {
            label for="token" { "Private integration token" }
            input.input id="token" name="token" type="password" required[required] maxlength="500" autocomplete="off" aria-describedby="kept";
            p.t-meta id="kept" { "Kept sealed, never shown again, and deleted when you finish or cancel." }
        }
    }
}

/// What never comes, whatever the account holds.
fn stays_behind() -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "What stays in the old account" } }
            ul.stack-sm {
                li { "Messages older than 12 months, and all but the newest " (grouped(mv::MOST_TEXTS)) " texts and " (grouped(mv::MOST_EMAILS)) " emails." }
                li { "Calls, recordings, and messages from Facebook, Instagram and WhatsApp." }
                li { "Files and pictures, on contacts and in messages." }
                li { "Past appointments, and those more than 12 months away." }
                li { "Finished tasks." }
                li { "Addresses, websites, birthdays and second emails or phone numbers, which contacts here have no place for." }
                li { "Records of who agreed to texts. Ask again, or note it on the contact." }
            }
        }
    }
}

fn checking(m: &Move, zone: &str) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Looking at the old account" } }
            p role="status" { "Nothing is written yet. This page reloads by itself." }
            (waiting(m, zone))
            div.form-actions { (press("finish", "Cancel", false)) }
        }
    }
}

fn waiting(m: &Move, zone: &str) -> Markup {
    html! {
        @if let Some(at) = m.data.resume_at.filter(|at| *at > now_ms()) {
            p {
                @if m.data.tries > 0 { "The old account didn't answer. " } @else { "The old account asked HighWest to wait. " }
                "It goes on by itself, " (time::moment_label(at, zone)) "."
            }
        }
    }
}

/// People there who are nobody here, by email.
fn strangers(data: &Data, team: &HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = data
        .people
        .values()
        .filter(|p| !team.contains(&p.email))
        .map(|p| format!("{} {}", p.name, p.email).trim().to_owned())
        .collect();
    out.sort();
    out
}

fn preview(m: &Move, team: &HashSet<String>, problem: Option<&str>) -> Markup {
    let d = &m.data;
    let coming: i64 = d.calendars.iter().map(|c| c.coming).sum();
    let kept = d.fields.iter().filter(|f| f.kind.is_some()).count() as i64;
    let left: Vec<&str> = (d.fields.iter().filter(|f| f.kind.is_none()))
        .map(|f| f.name.as_str())
        .collect();
    let away = strangers(d, team);
    html! {
        (notice(problem))
        section.card.section {
            div.section-head { h2.t-section {
                @if d.name.is_empty() { "What will come" } @else { "What will come from " (d.name) }
            } }
            @if d.last.is_some() {
                p { "Only what isn't here yet is added. Empty details are filled, tags and opt-outs are added, and nothing you changed here is replaced." }
            }
            div.rows {
                (row(&count(d.contacts, "contact, with notes and open tasks", "contacts, with their notes and open tasks")))
                @if d.do_not_contact > 0 {
                    (row(&count(d.do_not_contact, "of them is marked do not contact", "of them are marked do not contact")))
                }
                (row(&count(kept, "custom field", "custom fields")))
                @if d.pipelines.len() == 1 {
                    (row(&count(d.pipelines[0].deals, "deal", "deals")))
                }
                (row(&format!("About {}", count(d.texts, "text", "texts"))))
                (row(&format!("About {}", count(d.emails, "email or email thread", "emails and email threads"))))
                (row(&count(coming, "coming appointment", "coming appointments")))
            }
            p { "Moving in sends nothing, starts no workflows and tells nobody." }
            p { "Any do-not-contact mark, on the contact, in a tag or in a custom field, becomes an opt-out here. One that isn't clear counts as opted out of email and texts." }
            @if !left.is_empty() {
                p { "Custom fields that don't come, because they hold files, signatures or users: " (left.join(", ")) "." }
            }
            @if !away.is_empty() {
                p {
                    "Not on your team here: " (away.iter().take(10).map(String::as_str).collect::<Vec<_>>().join(", "))
                    @if away.len() > 10 { " and " (away.len() - 10) " more" }
                    ". What they had comes with no owner, and their appointments go in your calendar. To keep them, have each sign in here once with that email, then look again."
                }
            }
            @if coming > 0 {
                p { "Each calendar becomes a booking type that is off until you turn it on. The old account may still send its own reminders." }
            }
            @if d.pipelines.iter().any(|p| p.deals > 0) {
                p { "The pipeline's stages are added after yours. Won deals go to Won, lost and abandoned ones to Lost. Amounts are taken as US dollars, because the old account doesn't give the currency." }
            }
            form.stack #move-start method="post" action="/settings/move/start" data-native {
                @if d.pipelines.len() > 1 {
                    fieldset.field {
                        legend { "HighWest has one pipeline. Which one comes?" }
                        @for p in &d.pipelines {
                            label.choice {
                                input type="radio" name="pipeline" value=(p.id) required;
                                span { (p.name) ", " (count(p.deals, "deal", "deals")) }
                            }
                        }
                    }
                }
            }
            div.form-actions {
                button.btn.btn-primary type="submit" form="move-start" { "Move it in" }
                (press("again", "Look again", false))
                (press("finish", "Cancel", false))
            }
        }
        (stays_behind())
    }
}

fn now_at(d: &Data) -> String {
    match &d.at {
        None | Some(At::Fields) => "Custom fields".into(),
        Some(At::Contacts(_)) => format!(
            "Contacts: {} of {}",
            grouped(d.count("read")),
            grouped(d.contacts.max(d.count("read")))
        ),
        Some(At::Notes(_)) => "Notes and tasks, one contact at a time".into(),
        Some(At::Stages | At::Deals(_)) => "Deals".into(),
        Some(At::Messages { email: false, .. }) => "Texts".into(),
        Some(At::Messages { .. }) => "Emails".into(),
        Some(At::Appointments(_)) => "Appointments".into(),
    }
}

fn came(d: &Data) -> Markup {
    let rows = [
        ("contacts", "contact added", "contacts added"),
        (
            "matched",
            "contact was here already",
            "contacts were here already",
        ),
        ("opt-outs", "opt-out recorded", "opt-outs recorded"),
        ("fields", "custom field added", "custom fields added"),
        ("notes", "note", "notes"),
        ("tasks", "open task", "open tasks"),
        ("stages", "stage added", "stages added"),
        ("deals", "deal", "deals"),
        ("texts", "text", "texts"),
        ("emails", "email", "emails"),
        (
            "booking types",
            "booking type added, off for now",
            "booking types added, off for now",
        ),
        ("appointments", "appointment", "appointments"),
    ];
    html! {
        div.rows {
            @for (key, one, many) in rows {
                @if d.count(key) > 0 || key == "contacts" { (row(&count(d.count(key), one, many))) }
            }
        }
    }
}

fn didnt(d: &Data) -> Markup {
    html! {
        @if !d.missed.is_empty() {
            section.card.section {
                div.section-head { h2.t-section { "Look at these" } }
                div.rows {
                    @for (why, m) in &d.missed {
                        div.row { div.row-main {
                            span.row-title.diff-text { (why) @if m.count > 1 { " (" (grouped(m.count)) ")" } }
                            @if !m.names.is_empty() {
                                span.row-sub.row-to.diff-text {
                                    (m.names.join("; "))
                                    @if m.count > m.names.len() as i64 { ", and others" }
                                }
                            }
                        } }
                    }
                }
            }
        }
    }
}

fn moving(m: &Move, zone: &str) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Moving in" } }
            p role="status" { (now_at(&m.data)) }
            (waiting(m, zone))
            p { "You can leave this page: it goes on by itself, and picks up where it was after a restart. This page reloads by itself." }
            (came(&m.data))
            div.form-actions { (press("finish", "Cancel the move", false)) }
            p.t-meta { "Cancelling keeps what has come so far and deletes the key." }
        }
    }
}

fn stopped(m: &Move, problem: Option<&str>) -> Markup {
    html! {
        (notice(problem.or(m.problem.as_deref())))
        section.card.section {
            div.section-head { h2.t-section { "The move stopped" } }
            @if m.data.at.is_some() {
                p { "What came so far is kept. Carrying on adds nothing twice." }
                (came(&m.data))
            } @else {
                p { "Nothing was written." }
            }
            form.stack #move-on method="post" action="/settings/move/carry-on" data-native {
                (token_field(false))
                p.t-meta { "Leave it empty to use the same key." }
            }
            div.form-actions {
                button.btn.btn-primary type="submit" form="move-on" { "Carry on" }
                (press("finish", "Cancel the move", false))
            }
        }
    }
}

fn done(m: &Move) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Your account has moved in" } }
            (came(&m.data))
            p { "Bring in changes to add what is new in the old account since. Finish when you're done there: it deletes the key." }
            div.form-actions {
                (press("finish", "Finish", true))
                (press("again", "Bring in changes", false))
            }
            p.t-meta { "Bringing in changes doesn't move or edit deals, tasks or appointments that already came." }
        }
        (didnt(&m.data))
    }
}

/// The page as things stand, with a problem to show on it if there is one.
async fn show(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    problem: Option<&str>,
    typed: &str,
) -> Response {
    let read = |c: &mut rusqlite::Connection| {
        let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
        let team: HashSet<String> = c
            .prepare("SELECT email FROM staff")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((mv::load(c)?, zone, team))
    };
    let Ok((held, zone, team)) = s.db.call(read).await else {
        return oops();
    };
    let state = held.as_ref().map_or("finished", |m| m.state.as_str());
    let body = match &held {
        Some(m) if state == "checking" => checking(m, &zone),
        Some(m) if state == "ready" => preview(m, &team, problem),
        Some(m) if state == "moving" => moving(m, &zone),
        Some(m) if state == "stopped" => stopped(m, problem),
        Some(m) if state == "done" => done(m),
        held => html! {
            (first_page(problem, typed))
            @if let Some(m) = held.as_ref().filter(|m| m.data.at.is_some()) {
                section.card.section {
                    div.section-head { h2.t-section { "The last move" } }
                    p { "The key is deleted. Running it again adds nothing twice." }
                    (came(&m.data))
                }
                (didnt(&m.data))
            }
        },
    };
    let status = if problem.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    framed(me, h, status, matches!(state, "checking" | "moving"), body)
}

pub async fn page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    show(&s, &me, &h, None, "").await
}

#[derive(Deserialize)]
pub struct CheckForm {
    #[serde(default)]
    location: String,
    #[serde(default)]
    token: String,
}

/// A key as pasted, or why it can't be one: it goes in a header, so only what fits there.
fn token_of(typed: &str) -> Result<Secret, &'static str> {
    let token = typed.trim();
    if (8..=500).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()) {
        Ok(Secret(token.to_owned()))
    } else {
        Err("Check the private integration token. Copy it whole.")
    }
}

pub async fn check(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<CheckForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let location = f.location.trim().to_owned();
    if !plain_id(&location) {
        let why = "Check the Location ID. It is letters and numbers only.";
        return show(&s, &me, &h, Some(why), &location).await;
    }
    let token = match token_of(&f.token) {
        Ok(token) => token,
        Err(why) => return show(&s, &me, &h, Some(why), &location).await,
    };
    let Some(seal) = s.seal.clone() else {
        let why = "This server has no HW_SECRET, so HighWest can't keep a key safely.";
        return show(&s, &me, &h, Some(why), &location).await;
    };
    let by = me.email.clone();
    let began =
        s.db.call(move |c| mv::begin(c, &seal, &location, &token, &by, now_ms()))
            .await;
    gone(&s, began.is_ok())
}

/// Back to the page, with the move told there may be work.
fn gone(s: &AppState, fine: bool) -> Response {
    if !fine {
        return oops();
    }
    s.moving.wake.notify_one();
    Redirect::to(HERE).into_response()
}

#[derive(Deserialize)]
pub struct StartForm {
    pipeline: Option<String>,
}

pub async fn start(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<StartForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let by = me.email.clone();
    let started =
        s.db.call(move |c| mv::start(c, f.pipeline.as_deref(), &by, now_ms()))
            .await;
    match started {
        Ok(Err(why)) => show(&s, &me, &h, Some(why), "").await,
        started => gone(&s, started.is_ok()),
    }
}

pub async fn again(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let done = s.db.call(|c| mv::again(c, now_ms())).await;
    gone(&s, done.is_ok())
}

#[derive(Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    token: String,
}

pub async fn carry_on(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<KeyForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let mut sealed = None;
    if !f.token.trim().is_empty() {
        let token = match token_of(&f.token) {
            Ok(token) => token,
            Err(why) => return show(&s, &me, &h, Some(why), "").await,
        };
        let Ok(held) = s.db.call(|c| mv::load(c)).await else {
            return oops();
        };
        sealed = held.and_then(|m| mv::seal_for(&s, &m.location, &token));
    }
    let done = s.db.call(move |c| mv::carry_on(c, sealed, now_ms())).await;
    gone(&s, done.is_ok())
}

/// Finish and Cancel: either way the key goes and what came stays.
pub async fn finish(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let done = s.db.call(|c| mv::finish(c, now_ms())).await;
    gone(&s, done.is_ok())
}
