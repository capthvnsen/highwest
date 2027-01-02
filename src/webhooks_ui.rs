//! Settings, then Apps: add a webhook, read its log, test it,
//! turn it off and delete it. Admins only. The signing secret is on one answer, once.

use crate::auth::{Person, Role};
use crate::email_ui::{Typed, admin_only, problem_notice};
use crate::web::{bare, icon, oops, shell, theme_of};
use crate::webhooks::{self, Delivery, EVENTS, EVERYTHING, Saved, Webhook};
use crate::{AppState, db, engine, now_ms, time};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

type S = State<Arc<AppState>>;
type Posted = Form<HashMap<String, String>>;

const PLUS: &str = "M12 5v14M5 12h14";
const HELP: &str = "HighWest sends a signed message to this address when these happen. A message can arrive more than once or out of order.";
const PAUSED: &str =
    "Webhooks are paused because this app was restored. Press Resume on the Dashboard.";
const NO_SECRET: &str = "Webhooks can't be added on this server yet.";
const OFF: &str = "Turn the webhook on, then send it again.";

pub(crate) fn page(me: &Person, h: &HeaderMap, here: (&str, &str), body: Markup) -> Markup {
    let mut crumbs = vec![("Settings", "/settings"), ("Apps", "/settings/apps")];
    if here.1 != "/settings/apps" {
        crumbs.push(here);
    }
    shell(me, theme_of(h), here.1, here.0, &crumbs, body)
}

/// A page holding a secret shown once: it has no theme switch, which would reload it away.
pub(crate) fn once_page(me: &Person, h: &HeaderMap, title: &str, body: Markup) -> Markup {
    let crumbs = [
        ("Settings", "/settings"),
        ("Apps", "/settings/apps"),
        (title, ""),
    ];
    shell(me, theme_of(h), "", title, &crumbs, body)
}

fn off_words(why: Option<&str>) -> &'static str {
    match why {
        Some("failing") => "Off: messages kept failing",
        Some("full") => "Off: too many messages were waiting",
        Some("gone") => "Off: the other app said this address is gone",
        Some("secret") => "Off: HighWest can't sign for it any more. Delete it and add it again.",
        _ => "Off",
    }
}

fn state_words(w: &Webhook, failing: bool) -> &'static str {
    match (w.on, failing) {
        (true, true) => "On, last delivery failed",
        (true, false) => "On",
        (false, _) => off_words(w.off_reason.as_deref()),
    }
}

// ---- The form -------------------------------------------------------------------------------

fn events_of(f: &HashMap<String, String>) -> Vec<String> {
    if f.contains_key("everything") {
        return vec![EVERYTHING.into()];
    }
    EVENTS
        .iter()
        .filter(|(kind, ..)| f.contains_key(*kind))
        .map(|(kind, ..)| (*kind).into())
        .collect()
}

fn fields(url: &str, events: &[String], typed: &Typed) -> Markup {
    let ticked = |kind: &str| events.iter().any(|e| e == kind);
    let mut groups: Vec<&str> = EVENTS.iter().map(|(_, _, group)| *group).collect();
    groups.dedup();
    html! {
        div.field {
            label for="url" { "Address" }
            input.input.mono id="url" name="url" type="text" inputmode="url" autocomplete="off" spellcheck="false" maxlength="2000" placeholder="https://" value=(url) aria-invalid=[typed.bad("url")];
        }
        label.choice { input.check type="checkbox" name="everything" checked[ticked(EVERYTHING)]; span { "Everything" } }
        @for group in groups {
            fieldset.field {
                legend.label { (group) }
                @for (kind, words, _) in EVENTS.iter().filter(|e| e.2 == group) {
                    label.choice { input.check type="checkbox" name=(kind) checked[ticked(kind)]; span { (words) } }
                }
            }
        }
        p.t-meta { (HELP) }
    }
}

/// The address and the ticks, checked: or the field and sentence to show.
async fn read(
    s: &AppState,
    f: &HashMap<String, String>,
) -> Result<(String, Vec<String>), (&'static str, &'static str)> {
    let url = f.get("url").map_or("", |u| u.trim()).to_owned();
    webhooks::check_address(s, &url)
        .await
        .map_err(|msg| ("url", msg))?;
    let events = events_of(f);
    if events.is_empty() {
        return Err(("", "Pick at least one event."));
    }
    Ok((url, events))
}

// ---- The list -------------------------------------------------------------------------------

pub async fn apps_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let (api, sealed) = (s.public_api, s.seal.is_some());
    let Ok((hooks, failing, paused, keys)) =
        s.db.call(move |c| {
            let keys = api.then(|| crate::keys_ui::load(c)).transpose()?;
            Ok((
                webhooks::all(c)?,
                webhooks::failing(c)?,
                engine::paused(c)?,
                keys,
            ))
        })
        .await
    else {
        return oops();
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("apps"))
            @if q.contains_key("deleted") { p.notice role="status" { "Webhook deleted." } }
            @if q.contains_key("revoked") { p.notice role="status" { "Key revoked." } }
            @if paused { div.notice role="status" { div.notice-body { span.notice-title { (PAUSED) } } } }
            section.section {
                div.section-head {
                    h2.t-section { "Webhooks" }
                    @if sealed && !hooks.is_empty() { a.btn href="/settings/apps/new" { (icon(PLUS)) "Add webhook" } }
                }
                @if !sealed {
                    (crate::email_ui::needs_secret(NO_SECRET, true))
                } @else if hooks.is_empty() {
                    div.state {
                        h3.t-section { "No webhooks yet" }
                        p.t-meta { "A webhook tells another app when something changes here." }
                        div.state-actions { a.btn href="/settings/apps/new" { (icon(PLUS)) "Add webhook" } }
                    }
                }
                @if !hooks.is_empty() {
                    div.rows {
                        @for w in &hooks {
                            a.row href=(format!("/settings/apps/{}", w.id)) {
                                div.row-main {
                                    span.row-title { span.mono { (w.url) } }
                                    span.row-sub.row-to { (state_words(w, failing.contains(&w.id))) }
                                }
                            }
                        }
                    }
                }
            }
            @if let Some(keys) = &keys { (crate::keys_ui::section(&me, &s.origin, paused, keys)) }
            p.t-meta { "Looking after other businesses with their own HighWest? " a.link href=(crate::clients::HOME) { "See your clients" } "." }
        }
    };
    page(&me, &h, ("Apps", "/settings/apps"), body).into_response()
}

// ---- Adding ---------------------------------------------------------------------------------

fn new_markup(me: &Person, h: &HeaderMap, url: &str, events: &[String], typed: &Typed) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Add webhook" } }
            (problem_notice(typed))
            form.stack method="post" action="/settings/apps" {
                (fields(url, events, typed))
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Save" }
                    a.btn href="/settings/apps" { "Cancel" }
                }
            }
        }
    };
    page(me, h, ("Add webhook", "/settings/apps/new"), body)
}

/// In place of a form that could never save.
fn no_secret_markup(me: &Person, h: &HeaderMap) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Add webhook" } }
            (crate::email_ui::needs_secret(NO_SECRET, true))
            div { a.btn href="/settings/apps" { "Back to Apps" } }
        }
    };
    page(me, h, ("Add webhook", "/settings/apps/new"), body)
}

pub async fn new_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    if s.seal.is_none() {
        return no_secret_markup(&me, &h).into_response();
    }
    new_markup(&me, &h, "", &[], &Typed::default()).into_response()
}

pub async fn add(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Posted,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let refuse = |problem| {
        let typed = Typed {
            problem: Some(problem),
            fields: None,
        };
        let url = f.get("url").map_or("", String::as_str);
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            new_markup(&me, &h, url, &events_of(&f), &typed),
        )
            .into_response()
    };
    let Some(seal) = s.seal.clone() else {
        return (StatusCode::CONFLICT, no_secret_markup(&me, &h)).into_response();
    };
    let (url, events) = match read(&s, &f).await {
        Ok(read) => read,
        Err(p) => return refuse(p),
    };
    let secret = webhooks::new_secret();
    let (actor, kept) = (format!("person:{}", me.email), secret.clone());
    let saved =
        s.db.call(move |c| webhooks::add(c, &url, &events, &kept, &seal, &actor, now_ms()))
            .await;
    let id = match saved {
        Ok(Saved::Yes(id)) => id,
        Ok(Saved::Taken) => return refuse(("url", "That address is already added.")),
        Ok(Saved::Full) => return refuse(("", "You can have 10 webhooks. Delete one first.")),
        Ok(Saved::Missing) | Err(_) => return oops(),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Webhook added" } }
            section.card.section {
                div.section-head {
                    h2.t-section { "Signing secret" }
                    button.btn.btn-sm type="button" data-copy="secret" hidden { "Copy" }
                }
                input.input.mono id="secret" type="text" readonly value=(secret) aria-label="Signing secret";
                p { "Copy it now. HighWest won't show it again. Your other app uses it to check that a message came from HighWest." }
            }
            div { a.btn.btn-primary href=(format!("/settings/apps/{id}")) { "Done" } }
        }
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        once_page(&me, &h, "Webhook added", body),
    )
        .into_response()
}

// ---- One webhook ----------------------------------------------------------------------------

fn event_words(kind: &str) -> &str {
    if kind == webhooks::TEST {
        return "Test";
    }
    EVENTS.iter().find(|e| e.0 == kind).map_or(kind, |e| e.1)
}

fn result_words(code: &str) -> String {
    match code {
        "unreachable" => "Couldn't reach it".into(),
        "timeout" => "Took too long".into(),
        "private" => "Not a public address".into(),
        "certificate" => "Certificate problem".into(),
        "secret" => "Couldn't sign it".into(),
        status => format!("Answered {status}"),
    }
}

fn delivery_words(d: &Delivery, zone: &str, paused: bool) -> String {
    let state = match d.state.as_str() {
        "delivered" => "Delivered".into(),
        "gave_up" => "Gave up".into(),
        "not_sent" => "Not sent".into(),
        _ => match d.due_at {
            Some(at) if d.result.is_some() && !paused => {
                format!("Retrying {}", time::moment_label(at, zone))
            }
            _ => "Waiting".into(),
        },
    };
    let mut words = vec![state];
    if let Some(code) = &d.result {
        words.push(result_words(code));
        words.push(match d.attempts {
            1 => "1 try".into(),
            n => format!("{n} tries"),
        });
    }
    words.join(" · ")
}

struct Shown {
    webhook: Webhook,
    log: Vec<Delivery>,
    failing: bool,
    zone: String,
    paused: bool,
}

async fn render(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    // Where the log starts, and the test just sent.
    (before, tested): (i64, Option<i64>),
    typed: Typed<'_>,
    status: StatusCode,
) -> Response {
    let shown =
        s.db.call(move |c| {
            let Some(webhook) = webhooks::one(c, id)? else {
                return Ok(None);
            };
            Ok(Some(Shown {
                webhook,
                log: webhooks::log(c, id, before)?,
                failing: webhooks::failing(c)?.contains(&id),
                zone: db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into()),
                paused: engine::paused(c)?,
            }))
        })
        .await;
    let Shown {
        webhook: w,
        mut log,
        failing,
        zone,
        paused,
    } = match shown {
        Ok(Some(shown)) => shown,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => return oops(),
    };
    let older = log.len() as i64 > webhooks::PAGE;
    log.truncate(webhooks::PAGE as usize);
    let at = format!("/settings/apps/{id}");
    // After a refused save the form keeps what was typed.
    let url = typed.fields.map_or(w.url.as_str(), |_| typed.get("url"));
    let events = typed.fields.map_or_else(|| w.events.clone(), events_of);
    let host = w.url.split_once("//").map_or(&*w.url, |(_, rest)| rest);
    let title = format!(
        "Webhook to {}",
        host.split(['/', '?', '#']).next().unwrap_or(host)
    );
    let sent = tested.and_then(|test| log.iter().find(|d| d.id == test));
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            // The Address box shows it, except after a refused save, when it holds what was typed.
            @if url != w.url { p.mono.hook-address { (w.url) } }
            p { "Status: " (state_words(&w, failing)) }
            @if let Some(d) = sent {
                p.notice role="status" {
                    "Test sent. "
                    @match &d.result {
                        Some(code) => { (result_words(code)) "." }
                        None => "No answer yet. The log below will show it.",
                    }
                }
            }
            @if paused { div.notice role="status" { div.notice-body { span.notice-title { (PAUSED) } } } }
            div.hook-actions {
                @if w.on {
                    form method="post" action=(format!("{at}/test")) { button.btn type="submit" { "Send test" } }
                    form method="post" action=(format!("{at}/off")) { button.btn type="submit" { "Turn off" } }
                } @else {
                    form method="post" action=(format!("{at}/on")) { button.btn type="submit" { "Turn on" } }
                }
                a.btn.btn-danger href=(format!("{at}/delete")) { "Delete" }
            }
            (problem_notice(&typed))
            form.stack method="post" action=(at) {
                (fields(url, &events, &typed))
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
            section.section {
                div.section-head { h2.t-section { "Log" } }
                @if log.is_empty() {
                    p.t-meta { "Nothing sent yet" }
                } @else {
                    div.rows {
                        @for d in &log {
                            div.row.inbox-row {
                                div.row-main {
                                    span.row-title { span { (event_words(&d.kind)) } }
                                    span.row-sub.row-to { (delivery_words(d, &zone, paused)) }
                                    span.row-sub.row-to {
                                        (time::moment_label(d.created_at, &zone))
                                        @if let Some(contact) = d.contact_id {
                                            " · "
                                            @match &d.contact {
                                                Some(name) => a href=(format!("/contacts/{contact}")) { (name) },
                                                None => "Deleted contact",
                                            }
                                        }
                                    }
                                }
                                @if w.on && matches!(d.state.as_str(), "gave_up" | "not_sent") {
                                    form.row-end.hook-again method="post" action=(format!("{at}/again")) {
                                        input type="hidden" name="delivery" value=(d.id);
                                        button.btn.btn-sm type="submit" { "Send again" }
                                    }
                                }
                            }
                        }
                    }
                    p.t-meta { (crate::calendar_ui::zone_line(me, &zone)) }
                }
                @if older {
                    @if let Some(last) = log.last() { div { a.btn href=(format!("{at}?before={}", last.id)) { "Older" } } }
                }
            }
        }
    };
    (status, page(me, h, ("Webhook", &at), body)).into_response()
}

pub async fn webhook_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let before = q
        .get("before")
        .and_then(|b| b.parse().ok())
        .unwrap_or(i64::MAX);
    let tested = q.get("tested").and_then(|t| t.parse().ok());
    render(
        &s,
        &me,
        &h,
        id,
        (before, tested),
        Typed::default(),
        StatusCode::OK,
    )
    .await
}

pub async fn save(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Posted,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let problem = match read(&s, &f).await {
        Err(p) => p,
        Ok((url, events)) => {
            let actor = format!("person:{}", me.email);
            match s
                .db
                .call(move |c| webhooks::save(c, id, &url, &events, &actor, now_ms()))
                .await
            {
                Ok(Saved::Taken) => ("url", "That address is already added."),
                Ok(_) => return Redirect::to(&format!("/settings/apps/{id}")).into_response(),
                Err(_) => return oops(),
            }
        }
    };
    let typed = Typed {
        problem: Some(problem),
        fields: Some(&f),
    };
    render(
        &s,
        &me,
        &h,
        id,
        (i64::MAX, None),
        typed,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await
}

/// A button on the webhook's page: do it, then show the page again.
async fn act(
    s: &AppState,
    me: &Person,
    id: i64,
    back: String,
    what: fn(&rusqlite::Connection, i64, &str, i64) -> rusqlite::Result<()>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    match s.db.call(move |c| what(c, id, &actor, now_ms())).await {
        Ok(()) => Redirect::to(&back).into_response(),
        Err(_) => oops(),
    }
}

/// How long "Send test" waits for the other app before the page says it is still out.
const TEST_WAIT: Duration = Duration::from_millis(2_000);

pub async fn send_test(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let queued =
        s.db.call(move |c| {
            webhooks::queue_test(c, id, &actor, now_ms())?;
            // Nothing is queued for one turned off since the page was drawn.
            Ok((c.changes() > 0).then(|| c.last_insert_rowid()))
        })
        .await;
    let Ok(test) = queued else {
        return oops();
    };
    let Some(test) = test else {
        return Redirect::to(&format!("/settings/apps/{id}")).into_response();
    };
    s.hooks.wake.notify_one();
    let until = Instant::now() + TEST_WAIT;
    while Instant::now() < until {
        let waiting = s.db.call(move |c| webhooks::unanswered(c, test)).await;
        if !matches!(waiting, Ok(true)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Redirect::to(&format!("/settings/apps/{id}?tested={test}")).into_response()
}

pub async fn send_again(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Posted,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let delivery = f.get("delivery").and_then(|d| d.parse().ok()).unwrap_or(0);
    match s
        .db
        .call(move |c| webhooks::send_again(c, id, delivery, now_ms()))
        .await
    {
        Ok(true) => Redirect::to(&format!("/settings/apps/{id}")).into_response(),
        // Off, or gone: the page says which.
        Ok(false) => {
            let typed = Typed {
                problem: Some(("", OFF)),
                fields: None,
            };
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            render(&s, &me, &h, id, (i64::MAX, None), typed, status).await
        }
        Err(_) => oops(),
    }
}

pub async fn turn_on(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    let back = format!("/settings/apps/{id}");
    act(&s, &me, id, back, webhooks::turn_on).await
}

pub async fn turn_off(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    let back = format!("/settings/apps/{id}");
    act(&s, &me, id, back, webhooks::turn_off).await
}

pub async fn delete(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    act(
        &s,
        &me,
        id,
        "/settings/apps?deleted".into(),
        webhooks::delete,
    )
    .await
}

pub async fn delete_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let w = match s.db.call(move |c| webhooks::one(c, id)).await {
        Ok(Some(w)) => w,
        Ok(None) => return Redirect::to("/settings/apps").into_response(),
        Err(_) => return oops(),
    };
    let at = format!("/settings/apps/{id}/delete");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Delete webhook" } }
            form.stack method="post" action=(at) {
                p.mono.hook-address { (w.url) }
                p { "HighWest stops sending to this address and forgets its log." }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Delete webhook" }
                    a.btn href=(format!("/settings/apps/{id}")) { "Cancel" }
                }
            }
        }
    };
    page(&me, &h, ("Delete webhook", &at), body).into_response()
}
