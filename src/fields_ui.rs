//! Settings, then Custom fields: add, rename and archive what contacts can hold.

use crate::auth::{Person, Role};
use crate::email_ui::{Typed, admin_only, problem_notice};
use crate::fields::{self, Field};
use crate::web::{bare, oops, shell, shell_tabbed, theme_of};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;
type Posted = Form<HashMap<String, String>>;

const HOME: &str = "/settings/fields";

fn page(me: &Person, h: &HeaderMap, here: Option<(&str, &str)>, body: Markup) -> Response {
    let mut crumbs = vec![("Settings", "/settings"), ("Custom fields", HOME)];
    crumbs.extend(here);
    let (title, path) = here.unwrap_or(("Custom fields", HOME));
    // The list is a tab of Contacts; one field's pages keep the way back.
    if here.is_none() {
        let tabs = crate::contacts_ui::tabs(me, HOME);
        return shell_tabbed(me, theme_of(h), path, title, "Contacts", &tabs, body).into_response();
    }
    shell(me, theme_of(h), path, title, &crumbs, body).into_response()
}

fn name_input(name: &str) -> Markup {
    html! {
        div.field {
            label for="name" { "Name" }
            input.input id="name" name="name" type="text" autocomplete="off" required maxlength=(fields::NAME_MAX) value=(name);
        }
    }
}

fn options_input(label: &str, options: &str) -> Markup {
    html! {
        div.field {
            label for="options" { (label) }
            textarea.textarea id="options" name="options" { (options) }
        }
    }
}

fn row(f: &Field) -> Markup {
    html! {
        a.row href=(format!("{HOME}/{}", f.id)) {
            div.row-main {
                span.row-title { span { (f.name) } }
                span.row-sub { (fields::kind_name(&f.kind)) }
            }
            span.row-end.t-meta.mono { "{" (f.input()) "}" }
        }
    }
}

async fn list(s: &AppState, me: &Person, h: &HeaderMap, typed: Typed<'_>) -> Response {
    let Ok(all) = s.db.call(|c| fields::all(c)).await else {
        return oops();
    };
    let (archived, active): (Vec<_>, Vec<_>) = all.iter().partition(|f| f.archived);
    let refused = typed.problem.is_some();
    let body = html! {
        main.page.page-form {
            div.page-head { h2.t-page { "Custom fields" } }
            p.t-meta { "Keep more about each contact. Show fields on forms, fill them from a file, and use them in workflows and messages. " (fields::UNSAFE_NOTE) }
            (problem_notice(&typed))
            @if active.is_empty() {
                div.state { h2.t-section { "No custom fields yet" } }
            } @else {
                div.rows { @for f in active { (row(f)) } }
            }
            section.card.section {
                div.section-head { h2.t-section { "Add a field" } }
                form.stack method="post" action=(HOME) {
                    (name_input(typed.get("name")))
                    div.field {
                        label for="kind" { "What it holds" }
                        select.select id="kind" name="kind" {
                            @for (kind, label) in fields::KINDS { option value=(kind) selected[typed.get("kind") == kind] { (label) } }
                        }
                    }
                    (options_input("For a choice: what to choose from, one on each line", typed.get("options")))
                    div.form-actions { button.btn.btn-primary type="submit" { "Add field" } }
                }
            }
            @if !archived.is_empty() {
                section.stack-sm {
                    h2.t-section { "Archived" }
                    div.rows { @for f in archived { (row(f)) } }
                }
            }
        }
    };
    let mut res = page(me, h, None, body);
    if refused {
        *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    res
}

pub async fn fields_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let typed = Typed {
        problem: None,
        fields: None,
    };
    list(&s, &me, &h, typed).await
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
    let actor = format!("person:{}", me.email);
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    let (name, kind, options) = (get("name"), get("kind"), get("options"));
    let made =
        s.db.call(move |c| fields::create(c, &name, &kind, &options, &actor, now_ms()))
            .await;
    match made {
        Ok(Ok(_)) => Redirect::to(HOME).into_response(),
        Ok(Err(problem)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(&f),
            };
            list(&s, &me, &h, typed).await
        }
        Err(_) => oops(),
    }
}

async fn one(s: &AppState, me: &Person, h: &HeaderMap, id: i64, typed: Typed<'_>) -> Response {
    let Ok(all) = s.db.call(|c| fields::all(c)).await else {
        return oops();
    };
    let Some(f) = all.iter().find(|f| f.id == id) else {
        return bare(StatusCode::NOT_FOUND, "This field doesn't exist.");
    };
    let refused = typed.problem.is_some();
    let had = f.options.join("\n");
    let (name, options) = match typed.fields {
        Some(_) => (typed.get("name"), typed.get("options")),
        None => (f.name.as_str(), had.as_str()),
    };
    let path = format!("{HOME}/{id}");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (f.name) @if f.archived { " " span.badge { "Archived" } } } }
            (problem_notice(&typed))
            form.stack method="post" action=(path) {
                (name_input(name))
                @if f.kind == "choice" {
                    (options_input("Choices, one on each line", options))
                    p.t-meta { "Contacts keep a choice you take off the list until someone changes it." }
                }
                p.t-meta { (fields::kind_name(&f.kind)) ". Messages use it as " span.mono { "{" (f.input()) "}" } ", which stays the same when you rename it." }
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
            @if f.archived {
                form method="post" action=(format!("{path}/restore")) { button.btn type="submit" { "Restore field" } }
            } @else {
                form.stack-sm method="post" action=(format!("{path}/archive")) {
                    p.t-meta { "Archiving hides the field everywhere. Contacts keep their values, and restoring it brings them back." }
                    div { button.btn type="submit" { "Archive field" } }
                }
            }
        }
    };
    let mut res = page(me, h, Some((&f.name, &path)), body);
    if refused {
        *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    res
}

pub async fn field_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let typed = Typed {
        problem: None,
        fields: None,
    };
    one(&s, &me, &h, id, typed).await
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
    let actor = format!("person:{}", me.email);
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    let (name, options) = (get("name"), get("options"));
    let saved =
        s.db.call(move |c| fields::save(c, id, &name, &options, &actor, now_ms()))
            .await;
    match saved {
        Ok(Ok(())) => Redirect::to(HOME).into_response(),
        Ok(Err(problem)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(&f),
            };
            one(&s, &me, &h, id, typed).await
        }
        Err(_) => oops(),
    }
}

async fn put_away(s: &AppState, me: &Person, id: i64, away: bool) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let done =
        s.db.call(move |c| fields::archive(c, id, away, &actor, now_ms()))
            .await;
    match done {
        Ok(()) => Redirect::to(HOME).into_response(),
        Err(_) => oops(),
    }
}

pub async fn archive(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    put_away(&s, &me, id, true).await
}

pub async fn restore(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    put_away(&s, &me, id, false).await
}
