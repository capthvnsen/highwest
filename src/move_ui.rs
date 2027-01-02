//! Settings → Import → Move to HighWest.

use crate::auth::{Person, Role};
use crate::email::Secret;
use crate::move_client::{OLD_NAME, plain_id};
use crate::move_data::{self as mv, At, Data, Move};
use crate::move_workflows_ui::{Tally, WHY_OFF, tally};
use crate::web::{bare, clean, icon, oops, shell, theme_of};
use crate::{AppState, db, now_ms, time};
use axum::extract::{Extension, Form, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

type S = State<Arc<AppState>>;

const HERE: &str = "/settings/move";
const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";

/// Each permission the key needs, as the old account names it, and what it is for.
const PERMISSIONS: [(&str, &str); 10] = [
    ("locations.readonly", "the account's name"),
    ("locations/customFields.readonly", "custom fields"),
    ("users.readonly", "whose contacts are whose"),
    ("contacts.readonly", "contacts, notes, tasks and opt-outs"),
    ("opportunities.readonly", "pipelines and opportunities"),
    ("conversations/message.readonly", "emails and texts"),
    ("calendars.readonly", "calendars"),
    ("calendars/events.readonly", "appointments"),
    ("forms.readonly", "which form starts which workflow"),
    ("workflows.readonly", "workflows"),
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
            div.section-head { h2.t-section { "Connect your " (OLD_NAME) " account" } }
            p { "HighWest only reads the old account. It changes nothing there, and nothing is written here until you have seen what will come." }
            ol.stack-sm {
                li { "1. In the old system, open the account you're moving, not the agency. Go to Settings, then Business Profile, and copy the Location ID." }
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
                li { "Who agreed to texts, unless you pick the tag or custom field that says so, before you move in." }
                li { "A country with no other part of an address." }
                li { "Pipelines you leave unticked." }
            }
            div.section-head { h2.t-section { "What to set up again by hand" } }
            ul.stack-sm {
                li { "Forms: make each one in Settings, Forms, and put the new one on your website." }
                li { "Emails kept as templates: copy their words into the workflow step that sends them." }
                li { "Opening hours: set them in Calendars, Hours, before you turn a booking type on." }
                li { "Other apps that send to or read from the old account: give each its new webhook address or key." }
                li { "Website pages, funnels and payments: HighWest has none, so keep them where they are or move them elsewhere." }
            }
        }
    }
}

fn checking(m: &Move, zone: &str) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section {
                @if m.data.consent.is_some() { "Counting who agreed to texts" } @else { "Looking at the old account" }
            } }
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

fn preview(m: &Move, team: &HashSet<String>, dailies: &[String], problem: Option<&str>) -> Markup {
    let d = &m.data;
    let coming: i64 = d.calendars.iter().map(|c| c.coming).sum();
    let kept = d.fields.iter().filter(|f| f.kind.is_some()).count() as i64;
    let left: Vec<&str> = (d.fields.iter().filter(|f| f.kind.is_none()))
        .map(|f| f.name.as_str())
        .collect();
    let away = strangers(d, team);
    let agreed = d.consent.as_ref().and_then(|w| w.found);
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
                    (row(&count(d.pipelines[0].deals, "opportunity", "opportunities")))
                }
                (row(&format!("About {}", count(d.texts, "text", "texts"))))
                (row(&format!("About {}", count(d.emails, "email or email thread", "emails and email threads"))))
                (row(&count(coming, "coming appointment", "coming appointments")))
                @if !d.workflows.is_empty() && !d.workflows_off {
                    (row(&count(d.workflows.len() as i64, "workflow, as a draft that is off", "workflows, as drafts that are off")))
                }
                @if let Some(n) = agreed {
                    (row(&count(n, "text consent to record, if you tick the box", "text consents to record, if you tick the box")))
                }
            }
            p { "The move itself sends nothing, starts no workflows and tells nobody." }
            @if !dailies.is_empty() {
                div.notice role="status" {
                    (icon(ALERT))
                    div.notice-body { span {
                        "On and running every day: " (dailies.join(", "))
                        ". Nobody is started while the move is running: a start that falls due then waits until the move has ended. After that, the contacts that moved in are looked at too, as after importing a file, and can be written to. If the move stops partway or you cancel it, some of their messages may not be here. If you don't want that, turn the workflow off before you move in."
                    } }
                }
            }
            p { "Any do-not-contact mark, on the contact, in a tag or in a custom field, becomes an opt-out here. One that isn't clear counts as opted out of email and texts." }
            p { "Addresses, websites, birthdays and other emails or phone numbers go into custom fields, each added only if a contact has one." }
            @if d.workflows_off {
                p { (WHY_OFF) " Their names go on a list with instructions for it." }
            }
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
                p { "Each pipeline comes with its stages and opportunities. One named like a pipeline here joins it. Won opportunities go to their pipeline's Won, lost and abandoned ones to its Lost. Amounts are taken as US dollars, because the old account doesn't give the currency." }
            }
            form.stack #move-start method="post" action="/settings/move/start" data-native {
                @if d.pipelines.len() > 1 {
                    fieldset.field {
                        legend { "Which pipelines come?" }
                        @for p in &d.pipelines {
                            label.choice {
                                input.check type="checkbox" name=(format!("pipeline_{}", p.id)) value="yes" checked;
                                span { (p.name) ", " (count(p.deals, "opportunity", "opportunities")) }
                            }
                        }
                    }
                }
                @if let Some(consent) = d.consent.as_ref().filter(|_| agreed.unwrap_or(0) > 0) {
                    div.stack-sm {
                        input type="hidden" name="consent_field" value=(consent.field.as_deref().unwrap_or(""));
                        input type="hidden" name="consent_yes" value=(consent.yes);
                        label.choice {
                            input.check type="checkbox" name="consent" value="yes";
                            span { "These people agreed to get texts from this business. In the old account, " (consent.source(d)) " is our record of it." }
                        }
                        p.t-meta { "If you leave this empty, consent isn't recorded, and workflows won't text them until it is." }
                    }
                } @else {
                    p { "No consent to texts comes over unless you pick it below, before you move in. Workflows only text people whose consent is recorded." }
                }
            }
            div.form-actions {
                button.btn.btn-primary type="submit" form="move-start" { "Move it in" }
                (press("again", "Look again", false))
                (press("finish", "Cancel", false))
            }
        }
        (consent_card(d))
        (stays_behind())
    }
}

/// Where the old account says who agreed to texts. Nothing is picked for the person, and nothing
/// else there is taken for consent.
fn consent_card(d: &Data) -> Markup {
    let picked = d.consent.as_ref();
    let tag = picked.filter(|w| w.field.is_none());
    let field = picked.and_then(|w| w.field.as_deref());
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Who agreed to texts" } }
            p { "If the old account records who agreed to get texts, name the tag, or the custom field and the value in it that means yes." }
            @if let Some(n) = picked.and_then(|w| w.found) {
                p role="status" { (count(n, "person", "people")) " can be recorded. People who opted out, who have a decision here already, or whose number can't get texts aren't counted." }
                @if picked.is_some_and(|w| w.cut) {
                    p { "The old account's list of contacts didn't come to an end, so reading it stopped and there may be more. Count them again to look for the rest." }
                }
            }
            form.stack method="post" action="/settings/move/consent" data-native {
                div.field {
                    label for="tag" { "Tag" }
                    input.input id="tag" name="tag" value=(tag.map_or("", |w| &w.yes)) maxlength="200" autocomplete="off" aria-describedby="tag-help";
                    p.t-meta id="tag-help" { "Spelled as in the old account." }
                }
                div.field {
                    label for="field" { "Or a custom field" }
                    select.select id="field" name="field" {
                        option value="" { "None" }
                        @for f in d.fields.iter().filter(|f| f.kind.is_some()) {
                            option value=(f.id) selected[field == Some(f.id.as_str())] { (f.name) }
                        }
                    }
                }
                div.field {
                    label for="yes" { "Its value that means yes" }
                    input.input id="yes" name="yes" value=(picked.filter(|_| field.is_some()).map_or("", |w| &w.yes)) maxlength="200" autocomplete="off";
                }
                div.form-actions { button.btn type="submit" { "Count them" } }
            }
        }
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
        Some(At::Consents(_)) => "Who agreed to texts".into(),
        Some(At::Notes(_)) => "Notes and tasks, one contact at a time".into(),
        Some(At::Stages | At::Deals(_)) => "Opportunities".into(),
        Some(At::Messages { email: false, .. }) => "Texts".into(),
        Some(At::Messages { .. }) => "Emails".into(),
        Some(At::Appointments(_)) => "Appointments".into(),
        Some(At::Workflows(n)) => format!("Workflows: {n} of {}", d.workflows.len()),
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
        (
            "consents",
            "text consent recorded",
            "text consents recorded",
        ),
        ("fields", "custom field added", "custom fields added"),
        ("notes", "note", "notes"),
        ("tasks", "open task", "open tasks"),
        ("pipelines", "pipeline added", "pipelines added"),
        ("stages", "stage added", "stages added"),
        ("deals", "opportunity", "opportunities"),
        ("texts", "text", "texts"),
        ("emails", "email", "emails"),
        (
            "booking types",
            "booking type added, off for now",
            "booking types added, off for now",
        ),
        ("appointments", "appointment", "appointments"),
        (
            "workflows",
            "workflow, as a draft that is off",
            "workflows, as drafts that are off",
        ),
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

fn moving(m: &Move, zone: &str, list: &Tally) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Moving in" } }
            p role="status" { (now_at(&m.data)) }
            (waiting(m, zone))
            p { "You can leave this page: it goes on by itself, and picks up where it was after a restart. This page reloads by itself." }
            (came(&m.data))
            div.form-actions { (press("finish", "Cancel the move", false)) }
            p.t-meta {
                "Cancelling keeps what has come so far and deletes the key."
                @if !m.data.workflows_off && !list.waiting.is_empty() { " Workflows come last: " (not_moved(list)) " so far." }
            }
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

/// How many workflows are still to move, with a few names.
fn not_moved(list: &Tally) -> Markup {
    let n = list.waiting.len();
    html! {
        (count(n as i64, "workflow hasn't moved", "workflows haven't moved")) " ("
        (list.waiting.iter().take(5).map(String::as_str).collect::<Vec<_>>().join(", "))
        @if n > 5 { ", and " (n - 5) " more" }
        ")"
    }
}

/// HighWest does nothing around an appointment that came, so the old account has to.
fn appointments_there() -> Markup {
    html! {
        p { "Leave reminders and follow-ups for the appointments that moved in on in the old account until those appointments have passed. No workflow here starts when one ends, unless it is rescheduled here." }
    }
}

fn done(m: &Move, list: &Tally, appointments: bool) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Your account has moved in" } }
            (came(&m.data))
            @if appointments { (appointments_there()) }
            p { "Bring in changes to add what is new in the old account since. Finish when you're done there: it deletes the key." }
            @if !list.waiting.is_empty() {
                div.notice role="status" {
                    (icon(ALERT))
                    div.notice-body { span {
                        "Before you finish: " (not_moved(list)) ". "
                        @if m.data.workflows_off { (WHY_OFF) } @else {
                            "Once the key is deleted, HighWest can't read them. Bring in changes tries again."
                        }
                        " " a href="/settings/move/workflows" { "See the list and the instructions for an agent" }
                    } }
                }
            }
            div.form-actions {
                (press("finish", "Finish", true))
                (press("again", "Bring in changes", false))
            }
            p.t-meta { "Bringing in changes doesn't move or edit opportunities, tasks or appointments that already came." }
        }
        (didnt(&m.data))
    }
}

/// What a move is made of, and where each part stands: on every state of the page, so what is left
/// to do is always in sight.
fn parts(held: Option<&Move>, list: &Tally, connected: &[Option<bool>; 2]) -> Markup {
    let whole = held.is_some_and(|m| m.data.last.is_some());
    let history = match held.map_or("finished", |m| m.state.as_str()) {
        "checking" => "Looking at the old account",
        "ready" => "Ready to move in",
        "moving" => "Moving in now",
        "stopped" => "Stopped. See why below",
        "done" => "Moved in. Finish below to delete the key",
        _ if whole => "Moved in",
        _ if held.is_some_and(|m| m.data.at.is_some()) => "Cancelled partway. Start again below",
        _ => "Not started. Begin below",
    };
    let waiting = list.waiting.len() as i64;
    let mut workflows = Vec::new();
    if waiting > 0 {
        workflows.push(format!("{} of {} not moved", grouped(waiting), list.all));
    }
    if list.drafts > 0 {
        let n = list.drafts as i64;
        workflows.push(count(
            n,
            "draft to check and publish",
            "drafts to check and publish",
        ));
    }
    let workflows = match (list.all, workflows.is_empty()) {
        (0, _) => match held.map_or(0, |m| m.data.workflows.len()) {
            0 => "None on the list yet".to_owned(),
            n => format!("{n} found in the old account"),
        },
        (_, true) => "Nothing left to do".to_owned(),
        _ => workflows.join(", "),
    };
    let stands = |on: Option<bool>, name: &str| match on {
        Some(true) => format!("{name} connected here. See the steps for moving yours"),
        Some(false) => format!("{name} connected, but something is wrong. Look at it"),
        None => format!("{name} not connected here yet"),
    };
    let rows = [
        ("Contacts and history", None, history.to_owned()),
        ("Workflows", Some("/settings/move/workflows"), workflows),
        (
            "Phone number",
            Some("/settings/texts/move"),
            stands(connected[0], "Texts are"),
        ),
        (
            "Email",
            Some("/settings/email#moving"),
            stands(connected[1], "Email is"),
        ),
    ];
    html! {
        section.section {
            div.section-head { h2.t-section { "What there is to move" } }
            div.rows {
                @for (name, to, state) in rows {
                    div.row { div.row-main {
                        span.row-title { @if let Some(to) = to { a href=(to) { (name) } } @else { (name) } }
                        span.row-sub { (state) }
                    } }
                }
            }
        }
    }
}

/// Whether a channel is connected, and works.
fn connected(c: &rusqlite::Connection, channel: &str) -> rusqlite::Result<Option<bool>> {
    use rusqlite::OptionalExtension;
    c.query_row(
        "SELECT state = 'connected' FROM connections WHERE channel = ?1 AND state != 'removed'",
        [channel],
        |r| r.get(0),
    )
    .optional()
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
        let on = [connected(c, "text")?, connected(c, "email")?];
        let left = mv::appointments_left(c, now_ms())?;
        Ok((
            mv::load(c)?,
            zone,
            team,
            tally(c)?,
            on,
            left,
            mv::dailies(c)?,
        ))
    };
    let Ok((held, zone, team, list, on, appointments, dailies)) = s.db.call(read).await else {
        return oops();
    };
    let state = held.as_ref().map_or("finished", |m| m.state.as_str());
    let body = match &held {
        Some(m) if state == "checking" => checking(m, &zone),
        Some(m) if state == "ready" => preview(m, &team, &dailies, problem),
        Some(m) if state == "moving" => moving(m, &zone, &list),
        Some(m) if state == "stopped" => stopped(m, problem),
        Some(m) if state == "done" => done(m, &list, appointments),
        held => html! {
            (first_page(problem, typed))
            @if let Some(m) = held.as_ref().filter(|m| m.data.at.is_some()) {
                section.card.section {
                    div.section-head { h2.t-section { "The last move" } }
                    p { "The key is deleted. Running it again adds nothing twice." }
                    (came(&m.data))
                    @if appointments { (appointments_there()) }
                }
                (didnt(&m.data))
            }
        },
    };
    let body = html! { (parts(held.as_ref(), &list, &on)) (body) };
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
    /// A `pipeline_<old id>` for each one ticked.
    #[serde(flatten)]
    ticked: HashMap<String, String>,
    consent: Option<String>,
    /// The field, if any, and the tag or value the page asked about.
    #[serde(default)]
    consent_field: String,
    #[serde(default)]
    consent_yes: String,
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
    let vouched = (f.consent.as_deref() == Some("yes")).then(|| {
        let field = Some(f.consent_field).filter(|id| !id.is_empty());
        (field, f.consent_yes)
    });
    let picked: Vec<String> = (f.ticked.keys())
        .filter_map(|k| k.strip_prefix("pipeline_").map(str::to_owned))
        .collect();
    let started =
        s.db.call(move |c| mv::start(c, &picked, vouched, &by, now_ms()))
            .await;
    match started {
        Ok(Err(why)) => show(&s, &me, &h, Some(why), "").await,
        started => gone(&s, started.is_ok()),
    }
}

#[derive(Deserialize)]
pub struct ConsentForm {
    #[serde(default)]
    tag: String,
    #[serde(default)]
    field: String,
    #[serde(default)]
    yes: String,
}

/// Counts who the tag or field says agreed to texts. Nothing is recorded by it.
pub async fn consent(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<ConsentForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let (tag, yes) = (clean(&f.tag), clean(&f.yes));
    let picked = match (tag.is_empty(), f.field.is_empty()) {
        (true, true) => Err("Type the tag, or pick the custom field."),
        (false, false) => Err("Use the tag or the custom field, not both."),
        (false, true) => Ok((None, tag)),
        (true, false) if yes.is_empty() => {
            Err("Type the value of the custom field that means yes.")
        }
        (true, false) => Ok((Some(f.field), yes)),
    };
    let picked = picked.and_then(|p| {
        if p.1.chars().count() > 200 {
            Err("Keep it to 200 characters or fewer.")
        } else {
            Ok(p)
        }
    });
    let (field, yes) = match picked {
        Ok(picked) => picked,
        Err(why) => return show(&s, &me, &h, Some(why), "").await,
    };
    let known = field.clone();
    let asked =
        s.db.call(move |c| {
            let fields = mv::load(c)?.map(|m| m.data.fields).unwrap_or_default();
            if known.is_some_and(|id| !fields.iter().any(|f| f.id == id)) {
                return Ok(false);
            }
            mv::count_consent(c, field, yes, now_ms())
        })
        .await;
    gone(&s, asked.is_ok())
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
