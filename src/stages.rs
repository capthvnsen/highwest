//! Settings, then Pipeline stages: an admin adds, renames, reorders and removes the open stages.
//! Won and Lost stay, one of each and always last. No tool for agents does any of this.

use crate::auth::{Person, Role};
use crate::db::{self, Stage};
use crate::email_ui::{Typed, admin_only, problem_notice};
use crate::web::{bare, clean, oops, shell, theme_of};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;
type Posted = Form<HashMap<String, String>>;
type Refused = &'static str;

pub(crate) const HOME: &str = "/settings/stages";
/// Open stages a pipeline may have. The board reads each with a query of its own.
const MOST_OPEN: usize = 20;
const NAME_MAX: usize = 60;
const GONE: Refused = "This stage doesn't exist.";
const IN_USE: Refused = "A workflow uses this stage. Pick another stage there first.";

// ---- What a change does ---------------------------------------------------------------------

fn name_problem(all: &[Stage], own: Option<i64>, name: &str) -> Option<Refused> {
    if name.is_empty() {
        Some("Name the stage.")
    } else if name.chars().count() > NAME_MAX {
        Some("Keep the name to 60 characters.")
    } else {
        all.iter()
            .any(|s| Some(s.id) != own && s.name.to_lowercase() == name.to_lowercase())
            .then_some("There is already a stage with that name.")
    }
}

/// Numbers the stages again: the open ones in this order, then the closed ones as they were.
fn put_in_order(c: &Connection, open: &[i64], all: &[Stage]) -> rusqlite::Result<()> {
    let closed = all.iter().filter(|s| s.kind != "open").map(|s| s.id);
    for (n, id) in open.iter().copied().chain(closed).enumerate() {
        c.execute(
            "UPDATE stages SET position = ?1 WHERE id = ?2",
            params![((n + 1) * 1024) as f64, id],
        )?;
    }
    Ok(())
}

fn open_ids(all: &[Stage]) -> Vec<i64> {
    let open = all.iter().filter(|s| s.kind == "open");
    open.map(|s| s.id).collect()
}

pub(crate) fn create(
    c: &Connection,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let (name, all) = (clean(name), db::stage_list(c)?);
    let mut open = open_ids(&all);
    if open.len() >= MOST_OPEN {
        return Ok(Err("There is room for 20 open stages."));
    }
    if let Some(problem) = name_problem(&all, None, &name) {
        return Ok(Err(problem));
    }
    let tx = db::unit(c)?;
    c.execute(
        "INSERT INTO stages (name, position, kind) VALUES (?1, 0, 'open')",
        [&name],
    )?;
    open.push(c.last_insert_rowid());
    put_in_order(c, &open, &all)?;
    db::activity(c, actor, "added a stage", "settings", &name, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

fn rename(
    c: &Connection,
    id: i64,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let (name, all) = (clean(name), db::stage_list(c)?);
    let Some(was) = all.iter().find(|s| s.id == id) else {
        return Ok(Err(GONE));
    };
    if let Some(problem) = name_problem(&all, Some(id), &name) {
        return Ok(Err(problem));
    }
    if was.name != name {
        let tx = db::unit(c)?;
        c.execute(
            "UPDATE stages SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        let detail = format!("{} to {name}", was.name);
        db::activity(c, actor, "renamed a stage", "settings", &detail, now)?;
        tx.commit()?;
    }
    Ok(Ok(()))
}

/// Moves an open stage one place. Won, Lost and a stage at the end stay where they are.
fn shift(c: &Connection, id: i64, up: bool, actor: &str, now: i64) -> rusqlite::Result<()> {
    let all = db::stage_list(c)?;
    let mut open = open_ids(&all);
    let Some(at) = open.iter().position(|open| *open == id) else {
        return Ok(());
    };
    let to = if up { at.wrapping_sub(1) } else { at + 1 };
    if to >= open.len() {
        return Ok(());
    }
    open.swap(at, to);
    let tx = db::unit(c)?;
    put_in_order(c, &open, &all)?;
    db::activity(c, actor, "reordered the stages", "settings", "", now)?;
    tx.commit()
}

/// Whether a definition names a stage anywhere: a trigger, a step, a wait or a condition.
fn names_stage(v: &Value, id: i64) -> bool {
    match v {
        Value::Object(o) => {
            o.get("stageId").is_some_and(|s| *s == id)
                || o.get("field").is_some_and(|f| f == "deal_stage")
                    && o.get("value").is_some_and(|s| *s == id)
                || o.values().any(|v| names_stage(v, id))
        }
        Value::Array(a) => a.iter().any(|v| names_stage(v, id)),
        _ => false,
    }
}

/// The workflows whose draft or published version names a stage, or whose older version does
/// while someone is partway through it: id and name.
fn users(c: &Connection, id: i64) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut st = c.prepare(
        "SELECT id, name, draft FROM workflows
         UNION ALL
         SELECT w.id, w.name, v.definition FROM workflow_versions v JOIN workflows w ON w.id = v.workflow_id
         WHERE v.id = w.live_version_id
            OR v.id IN (SELECT version_id FROM runs WHERE state IN ('running', 'waiting'))
         ORDER BY 2, 1",
    )?;
    let mut rows = st.query([])?;
    let mut out: Vec<(i64, String)> = Vec::new();
    while let Some(r) = rows.next()? {
        let def = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null);
        let workflow = (r.get(0)?, r.get(1)?);
        if names_stage(&def, id) && !out.contains(&workflow) {
            out.push(workflow);
        }
    }
    Ok(out)
}

fn deal_count(c: &Connection, stage: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM deals WHERE stage_id = ?1",
        [stage],
        |r| r.get(0),
    )
}

/// Removes an open stage; its deals go to the end of the open stage `to`. Tidying the board is
/// not a deal moving on, so it makes no event: no workflow starts and no webhook is told.
fn remove(
    c: &Connection,
    id: i64,
    to: Option<i64>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let tx = db::unit(c)?;
    let all = db::stage_list(c)?;
    let Some(stage) = all.iter().find(|s| s.id == id) else {
        return Ok(Err(GONE));
    };
    let others: Vec<&Stage> = all
        .iter()
        .filter(|s| s.kind == "open" && s.id != id)
        .collect();
    if stage.kind != "open" {
        return Ok(Err("Won and Lost stay. You can rename them."));
    }
    if others.is_empty() {
        return Ok(Err("Keep at least one open stage."));
    }
    if !users(c, id)?.is_empty() {
        return Ok(Err(IN_USE));
    }
    let mut detail = stage.name.clone();
    let deals = deal_count(c, id)?;
    if deals > 0 {
        let Some(to) = others.iter().find(|s| Some(s.id) == to) else {
            return Ok(Err("Pick the stage its deals move to."));
        };
        // `updated_at` stays, so "their latest deal" is still the one somebody last worked on.
        c.execute(
            "UPDATE deals SET stage_id = ?1, position = position
               + (SELECT coalesce(max(position), 0) FROM deals WHERE stage_id = ?1)
             WHERE stage_id = ?2",
            params![to.id, id],
        )?;
        detail = format!("{detail}, its deals ({deals}) moved to {}", to.name);
    }
    c.execute("DELETE FROM stages WHERE id = ?1", [id])?;
    db::activity(c, actor, "removed a stage", "settings", &detail, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

// ---- The pages ------------------------------------------------------------------------------

fn page(me: &Person, h: &HeaderMap, here: Option<(&str, &str)>, body: Markup) -> Response {
    let mut crumbs = vec![("Settings", "/settings"), ("Pipeline stages", HOME)];
    crumbs.extend(here);
    let (title, path) = here.unwrap_or(("Pipeline stages", HOME));
    shell(me, theme_of(h), path, title, &crumbs, body).into_response()
}

fn name_input(name: &str) -> Markup {
    html! {
        div.field {
            label for="name" { "Name" }
            input.input id="name" name="name" type="text" autocomplete="off" required maxlength=(NAME_MAX) value=(name);
        }
    }
}

fn deals_words(n: i64) -> String {
    match n {
        0 => "No deals".into(),
        1 => "1 deal".into(),
        n => format!("{n} deals"),
    }
}

fn arrow(id: i64, name: &str, to: &str, sign: &str, off: bool) -> Markup {
    html! {
        form method="post" action=(format!("{HOME}/{id}/move")) {
            input type="hidden" name="to" value=(to);
            button.btn.btn-icon type="submit" aria-label=(format!("Move {name} {to}")) disabled[off] { (sign) }
        }
    }
}

async fn list(s: &AppState, me: &Person, h: &HeaderMap, typed: Typed<'_>) -> Response {
    let read = s.db.call(|c| {
        db::stage_list(c)?
            .into_iter()
            .map(|s| Ok((deal_count(c, s.id)?, s)))
            .collect::<rusqlite::Result<Vec<_>>>()
    });
    let Ok(all) = read.await else {
        return oops();
    };
    let open = all.iter().filter(|(_, s)| s.kind == "open").count();
    let refused = typed.problem.is_some();
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Pipeline stages" } a.btn href="/pipeline" { "Pipeline" } }
            p.t-meta { "The columns of your pipeline, in order. Open one to rename or remove it." }
            (problem_notice(&typed))
            div.rows {
                @for (i, (deals, stage)) in all.iter().enumerate() {
                    @let closed = stage.kind != "open";
                    div.row {
                        div.row-main {
                            div.row-title { a href=(format!("{HOME}/{}", stage.id)) { (stage.name) } }
                            span.row-sub {
                                (deals_words(*deals))
                                @if closed { (if stage.kind == "won" { " · Counts as won" } else { " · Counts as lost" }) ", always last" }
                            }
                        }
                        @if !closed && open > 1 {
                            div.row-end {
                                (arrow(stage.id, &stage.name, "up", "↑", i == 0))
                                (arrow(stage.id, &stage.name, "down", "↓", i + 1 == open))
                            }
                        }
                    }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Add a stage" } }
                @if open < MOST_OPEN || refused {
                    form.stack method="post" action=(HOME) {
                        (name_input(typed.get("name")))
                        div.form-actions { button.btn.btn-primary type="submit" { "Add stage" } }
                    }
                } @else {
                    p.t-meta { "There is room for 20 open stages. Remove one to add another." }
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

async fn one(s: &AppState, me: &Person, h: &HeaderMap, id: i64, typed: Typed<'_>) -> Response {
    let read =
        s.db.call(move |c| Ok((db::stage_list(c)?, deal_count(c, id)?, users(c, id)?)));
    let Ok((all, deals, users)) = read.await else {
        return oops();
    };
    let Some(stage) = all.iter().find(|s| s.id == id) else {
        return bare(StatusCode::NOT_FOUND, GONE);
    };
    let others: Vec<&Stage> = all
        .iter()
        .filter(|s| s.kind == "open" && s.id != id)
        .collect();
    let refused = typed.problem.is_some();
    let name = match typed.fields.and_then(|f| f.get("name")) {
        Some(name) => name,
        None => &stage.name,
    };
    let path = format!("{HOME}/{id}");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (stage.name) } }
            (problem_notice(&typed))
            form.stack method="post" action=(path) {
                (name_input(name))
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
            section.card.section {
                div.section-head { h2.t-section { "Remove this stage" } }
                @if stage.kind != "open" {
                    p.t-meta { "Won and Lost stay, always last. You can rename them." }
                } @else if others.is_empty() {
                    p.t-meta { "This is the only open stage. Add another before removing it." }
                } @else if !users.is_empty() {
                    p { "It can't be removed while a workflow uses it. Pick another stage there first, and publish if it is on:" }
                    ul.plain-list {
                        @for (workflow, name) in &users { li { a href=(format!("/workflows/{workflow}")) { (name) } } }
                    }
                } @else {
                    form.stack method="post" action=(format!("{path}/remove")) {
                        @if deals > 0 {
                            div.field {
                                label for="deals_to" { "Move its " (deals_words(deals)) " to" }
                                select.select id="deals_to" name="deals_to" required {
                                    option value="" { "Choose a stage" }
                                    @for to in &others { option value=(to.id) { (to.name) } }
                                }
                            }
                            p.t-meta { "Moving them this way starts no workflow." }
                        }
                        div { button.btn.btn-danger type="submit" { "Remove stage" } }
                    }
                }
            }
        }
    };
    let mut res = page(me, h, Some((&stage.name, &path)), body);
    if refused {
        *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    res
}

const PLAIN: Typed<'static> = Typed {
    problem: None,
    fields: None,
};

pub async fn stages_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    list(&s, &me, &h, PLAIN).await
}

pub async fn stage_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    one(&s, &me, &h, id, PLAIN).await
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
    let name = f.get("name").cloned().unwrap_or_default();
    match s.db.call(move |c| create(c, &name, &actor, now_ms())).await {
        Ok(Ok(())) => Redirect::to(HOME).into_response(),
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
    let name = f.get("name").cloned().unwrap_or_default();
    let done =
        s.db.call(move |c| rename(c, id, &name, &actor, now_ms()))
            .await;
    answer(&s, &me, &h, id, &f, done).await
}

pub async fn shift_page(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Form(f): Posted,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let up = f.get("to").is_some_and(|to| to == "up");
    match s.db.call(move |c| shift(c, id, up, &actor, now_ms())).await {
        Ok(()) => Redirect::to(HOME).into_response(),
        Err(_) => oops(),
    }
}

pub async fn remove_page(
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
    let to = f.get("deals_to").and_then(|to| to.parse().ok());
    let done =
        s.db.call(move |c| remove(c, id, to, &actor, now_ms()))
            .await;
    answer(&s, &me, &h, id, &f, done).await
}

/// Back to the list, or the stage's own page saying why not.
async fn answer(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    f: &HashMap<String, String>,
    done: Result<Result<(), Refused>, db::DbError>,
) -> Response {
    match done {
        Ok(Ok(())) => Redirect::to(HOME).into_response(),
        Ok(Err(problem)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(f),
            };
            one(s, me, h, id, typed).await
        }
        Err(_) => oops(),
    }
}
