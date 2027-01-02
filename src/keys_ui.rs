//! Settings, then Apps, the keys list: make a key, see it once,
//! revoke it. Admins only, and only where the API is turned on.

use crate::api::{self, Key, Made};
use crate::auth::{Person, Role};
use crate::email_ui::{Typed, admin_only, problem_notice};
use crate::web::{bare, oops};
use crate::webhooks_ui::page;
use crate::{AppState, db, now_ms, time};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const PLUS: &str = "M12 5v14M5 12h14";
const PAUSED: &str = "Keys can be made after you press Resume on the Dashboard.";
const FULL: &str = "You can have 10 keys. Revoke one first.";

pub(crate) struct Keys {
    keys: Vec<Key>,
    staff: Vec<db::StaffRow>,
    zone: String,
}

pub(crate) fn load(c: &Connection) -> rusqlite::Result<Keys> {
    Ok(Keys {
        keys: api::live(c)?,
        staff: db::names_list(c)?,
        zone: db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into()),
    })
}

fn access_words(k: &Key) -> &'static str {
    match (k.writes, k.starts) {
        (false, _) => "Read only",
        (true, false) => "Read and change",
        (true, true) => "Read and change, can start workflows",
    }
}

/// A value a person copies: selectable with scripts off, with Copy once they run.
fn copyable(id: &str, label: &str, value: &str) -> Markup {
    html! {
        div.field {
            div.section-head.copy-head {
                label for=(id) { (label) }
                button.btn.btn-sm type="button" data-copy=(id) aria-label=(format!("Copy {label}")) hidden { "Copy" }
            }
            input.input.mono id=(id) type="text" readonly value=(value);
        }
    }
}

/// Where a key is used, and which address takes it.
fn addresses(origin: &str) -> Markup {
    html! {
        p.t-meta { "Another app sends the key in the Authorization header, after the word Bearer, to the API address." }
        (copyable("api-address", "API address", &format!("{origin}/api/v1")))
        p.t-meta { "An AI tool that lets you paste an address and a key uses the MCP address." }
        (copyable("mcp-address", "MCP address", &format!("{origin}/mcp")))
    }
}

pub(crate) fn section(me: &Person, origin: &str, paused: bool, k: &Keys) -> Markup {
    let can_add = !paused && (k.keys.len() as i64) < api::MOST_LIVE;
    let new = html! { a.btn href="/settings/keys/new" { (crate::web::icon(PLUS)) "New key" } };
    html! {
        section.section id="keys" {
            div.section-head {
                h2.t-section { "Keys" }
                @if can_add && !k.keys.is_empty() { (new) }
            }
            p.t-meta { "Another app uses a key to read and change HighWest." }
            p.t-meta { "A key keeps working when the person who made it leaves. Any admin can revoke it." }
            p.t-meta { a href="/settings/agents" { "See what keys and agents did" } }
            @if !k.keys.is_empty() { (addresses(origin)) }
            @if paused { div.notice role="status" { div.notice-body { span.notice-title { (PAUSED) } } } }
            @if k.keys.is_empty() {
                div.state {
                    h3.t-section { "No keys yet" }
                    @if can_add { div.state-actions { (new) } }
                }
            } @else {
                div.rows {
                    @for key in &k.keys {
                        div.row.inbox-row {
                            div.row-main {
                                span.row-title { span { (key.name) } }
                                span.row-sub.row-to {
                                    span.mono { (key.hint) "…" } " · " (access_words(key))
                                    @if key.oauth_client.is_some() { " · connected tool" }
                                }
                                span.row-sub.row-to {
                                    "Made by " (crate::web::actor_label(&format!("person:{}", key.email), &k.staff))
                                    " on " (time::moment_label(key.created_at, &k.zone))
                                }
                                span.row-sub.row-to {
                                    @match key.used_at {
                                        Some(at) => { "Last used " (time::moment_label(at, &k.zone)) }
                                        None => "Never used",
                                    }
                                }
                            }
                            div.row-end.key-end {
                                a.btn.btn-sm.btn-danger href=(format!("/settings/keys/{}/revoke", key.id)) aria-label=(format!("Revoke {}", key.name)) { "Revoke" }
                            }
                        }
                    }
                }
                p.t-meta { (crate::calendar_ui::zone_line(me, &k.zone)) }
            }
        }
    }
}

/// Who may be on these pages: an admin, where the API is on.
fn closed(s: &AppState, me: &Person) -> Option<Response> {
    if me.role != Role::Admin {
        return Some(admin_only());
    }
    (!s.public_api).then(|| bare(StatusCode::NOT_FOUND, "This page doesn't exist."))
}

// ---- Making ----------------------------------------------------------------------------------

fn new_markup(me: &Person, h: &HeaderMap, typed: &Typed) -> Markup {
    let change = typed.get("access") == "change";
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "New key" } }
            (problem_notice(typed))
            form.stack method="post" action="/settings/keys" {
                div.field {
                    label for="name" { "Name" }
                    input.input id="name" name="name" type="text" autocomplete="off" value=(typed.get("name")) aria-invalid=[typed.bad("name")];
                }
                fieldset.field {
                    legend.label { "What it may do" }
                    label.choice { input.radio type="radio" name="access" value="read" checked[!change]; span { "Read only" } }
                    label.choice { input.radio type="radio" name="access" value="change" checked[change]; span { "Read and change" } }
                }
                label.choice { input.check type="checkbox" name="starts" checked[!typed.get("starts").is_empty()]; span { "Can start workflows" } }
                p.t-meta { "Messages it causes still wait for a person on the Dashboard. It can't delete anything." }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Create key" }
                    a.btn href="/settings/apps" { "Cancel" }
                }
            }
        }
    };
    page(me, h, ("New key", "/settings/keys/new"), body)
}

pub async fn new_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    new_markup(&me, &h, &Typed::default()).into_response()
}

pub async fn add(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    let refuse = |problem| {
        let typed = Typed {
            problem: Some(problem),
            fields: Some(&f),
        };
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            new_markup(&me, &h, &typed),
        )
            .into_response()
    };
    let name = crate::web::clean(f.get("name").map_or("", String::as_str));
    if name.is_empty() {
        return refuse(("name", "Give the key a name."));
    }
    if name.chars().count() > 60 {
        return refuse(("name", "Name the key in 60 characters or fewer."));
    }
    let writes = match f.get("access").map(String::as_str) {
        Some("read") => false,
        Some("change") => true,
        _ => return refuse(("", "Pick what it may do.")),
    };
    let starts = f.contains_key("starts");
    if starts && !writes {
        return refuse(("", "Pick Read and change to let a key start workflows."));
    }
    let (email, hashes) = (me.email.clone(), s.key_hashes.clone());
    let key = match s
        .db
        .call(move |c| api::make(c, &hashes, &name, writes, starts, &email, None, now_ms()))
        .await
    {
        Ok(Made::Yes(made)) => made.key,
        Ok(Made::Full) => return refuse(("", FULL)),
        Ok(Made::Paused) => return refuse(("", PAUSED)),
        Err(_) => return oops(),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Key made" } }
            section.card.section {
                (copyable("key", "Key", &key))
                p { "Copy it now. HighWest won't show it again." }
                (addresses(&s.origin))
            }
            div { a.btn.btn-primary href="/settings/apps" { "Done" } }
        }
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        crate::webhooks_ui::once_page(&me, &h, "Key made", body),
    )
        .into_response()
}

// ---- Revoking --------------------------------------------------------------------------------

pub async fn revoke_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    let wanted = id.clone();
    let key = match s.db.call(move |c| api::one(c, &wanted)).await {
        Ok(Some(key)) => key,
        Ok(None) => return Redirect::to("/settings/apps").into_response(),
        Err(_) => return oops(),
    };
    let at = format!("/settings/keys/{id}/revoke");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Revoke key" } }
            form.stack method="post" action=(at) {
                p.hook-address { (key.name) " · " span.mono { (key.hint) "…" } }
                p { "An app using this key stops working at once." }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Revoke key" }
                    a.btn href="/settings/apps" { "Cancel" }
                }
            }
        }
    };
    page(&me, &h, ("Revoke key", &at), body).into_response()
}

pub async fn revoke(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<String>,
) -> Response {
    if let Some(no) = closed(&s, &me) {
        return no;
    }
    let (actor, hashes) = (format!("person:{}", me.email), s.key_hashes.clone());
    match s
        .db
        .call(move |c| api::revoke(c, &hashes, &id, &actor, now_ms()))
        .await
    {
        Ok(()) => Redirect::to("/settings/apps?revoked").into_response(),
        Err(_) => oops(),
    }
}
