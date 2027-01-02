//! Settings, then Pipeline stages: an admin adds, renames, reorders and removes pipelines and
//! their open stages. Each pipeline's Won and Lost stay, one of each and always last. No tool for
//! agents does any of this.

use crate::auth::{Person, Role};
use crate::db::{self, Stage};
use crate::email_ui::{Typed, admin_only, problem_notice};
use crate::web::{bare, clean, oops, shell_tabbed, theme_of};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Path, Query, State};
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
const MOST_PIPELINES: usize = 50;
const NO_PIPELINE: Refused = "This pipeline doesn't exist.";
const NAME_MAX: usize = 60;
const GONE: Refused = "This stage doesn't exist.";
const HOLDS_DEALS: Refused =
    "This pipeline has opportunities. Move them to another pipeline before removing it.";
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

/// The stages of one pipeline, in order.
fn stages_of(c: &Connection, pipeline: i64) -> rusqlite::Result<Vec<Stage>> {
    let mut all = db::stage_list(c)?;
    all.retain(|s| s.pipeline_id == pipeline);
    Ok(all)
}

/// Adds an open stage to a pipeline.
pub(crate) fn create(
    c: &Connection,
    pipeline: i64,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let (name, all) = (clean(name), stages_of(c, pipeline)?);
    // Every pipeline has its Won and Lost.
    if all.is_empty() {
        return Ok(Err(NO_PIPELINE));
    }
    let mut open = open_ids(&all);
    if open.len() >= MOST_OPEN {
        return Ok(Err("There is room for 20 open stages."));
    }
    if let Some(problem) = name_problem(&all, None, &name) {
        return Ok(Err(problem));
    }
    let tx = db::unit(c)?;
    c.execute(
        "INSERT INTO stages (name, position, kind, pipeline_id) VALUES (?1, 0, 'open', ?2)",
        params![name, pipeline],
    )?;
    open.push(c.last_insert_rowid());
    put_in_order(c, &open, &all)?;
    db::activity(c, actor, "added a stage", "settings", &name, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

pub(crate) fn rename(
    c: &Connection,
    id: i64,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let name = clean(name);
    let Some(was) = db::stage(c, id)? else {
        return Ok(Err(GONE));
    };
    let all = stages_of(c, was.pipeline_id)?;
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
    let Some(stage) = db::stage(c, id)? else {
        return Ok(());
    };
    let all = stages_of(c, stage.pipeline_id)?;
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

/// Whether a definition names one of these stages, or the pipeline, anywhere: a trigger, a step,
/// a wait or a condition.
fn names(v: &Value, stages: &[i64], pipeline: Option<i64>) -> bool {
    let stage = |v: &Value| v.as_i64().is_some_and(|id| stages.contains(&id));
    match v {
        Value::Object(o) => {
            o.get("stageId").is_some_and(stage)
                || o.get("pipelineId")
                    .is_some_and(|p| p.as_i64().is_some() && p.as_i64() == pipeline)
                || o.get("field").is_some_and(|f| f == "deal_stage")
                    && o.get("value").is_some_and(stage)
                || o.values().any(|v| names(v, stages, pipeline))
        }
        Value::Array(a) => a.iter().any(|v| names(v, stages, pipeline)),
        _ => false,
    }
}

/// The workflows whose draft or published version names one of these, or whose older version
/// does while someone is partway through it: id and name.
fn users(
    c: &Connection,
    stages: &[i64],
    pipeline: Option<i64>,
) -> rusqlite::Result<Vec<(i64, String)>> {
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
        if names(&def, stages, pipeline) && !out.contains(&workflow) {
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
    let Some(stage) = db::stage(c, id)? else {
        return Ok(Err(GONE));
    };
    let all = stages_of(c, stage.pipeline_id)?;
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
    if !users(c, &[id], None)?.is_empty() {
        return Ok(Err(IN_USE));
    }
    let mut detail = stage.name.clone();
    let deals = deal_count(c, id)?;
    if deals > 0 {
        let Some(to) = others.iter().find(|s| Some(s.id) == to) else {
            return Ok(Err("Pick the stage its opportunities move to."));
        };
        // `updated_at` stays, so "their latest deal" is still the one somebody last worked on.
        c.execute(
            "UPDATE deals SET stage_id = ?1, position = position
               + (SELECT coalesce(max(position), 0) FROM deals WHERE stage_id = ?1)
             WHERE stage_id = ?2",
            params![to.id, id],
        )?;
        detail = format!("{detail}, its opportunities ({deals}) moved to {}", to.name);
    }
    c.execute("DELETE FROM stages WHERE id = ?1", [id])?;
    db::activity(c, actor, "removed a stage", "settings", &detail, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

fn pipeline_problem(all: &[(i64, String)], own: Option<i64>, name: &str) -> Option<Refused> {
    if name.is_empty() {
        Some("Name the pipeline.")
    } else if name.chars().count() > NAME_MAX {
        Some("Keep the name to 60 characters.")
    } else {
        all.iter()
            .any(|p| Some(p.0) != own && p.1.to_lowercase() == name.to_lowercase())
            .then_some("There is already a pipeline with that name.")
    }
}

/// A new pipeline, last, with its Won and Lost and no open stage yet: the caller adds those.
pub(crate) fn add_pipeline(
    c: &Connection,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<i64, Refused>> {
    let (name, all) = (clean(name), db::pipelines(c)?);
    if all.len() >= MOST_PIPELINES {
        return Ok(Err("There is room for 50 pipelines."));
    }
    if let Some(problem) = pipeline_problem(&all, None, &name) {
        return Ok(Err(problem));
    }
    let tx = db::unit(c)?;
    c.execute(
        "INSERT INTO pipelines (name, position)
         SELECT ?1, coalesce(max(position), 0) + 1024 FROM pipelines",
        [&name],
    )?;
    let id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO stages (name, position, kind, pipeline_id)
         VALUES ('Won', 1024, 'won', ?1), ('Lost', 2048, 'lost', ?1)",
        [id],
    )?;
    db::activity(c, actor, "added a pipeline", "settings", &name, now)?;
    tx.commit()?;
    Ok(Ok(id))
}

fn rename_pipeline(
    c: &Connection,
    id: i64,
    name: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let (name, all) = (clean(name), db::pipelines(c)?);
    let Some((_, was)) = all.iter().find(|p| p.0 == id) else {
        return Ok(Err(NO_PIPELINE));
    };
    if let Some(problem) = pipeline_problem(&all, Some(id), &name) {
        return Ok(Err(problem));
    }
    if *was != name {
        let tx = db::unit(c)?;
        c.execute(
            "UPDATE pipelines SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        let detail = format!("{was} to {name}");
        db::activity(c, actor, "renamed a pipeline", "settings", &detail, now)?;
        tx.commit()?;
    }
    Ok(Ok(()))
}

fn shift_pipeline(
    c: &Connection,
    id: i64,
    up: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let mut all: Vec<i64> = db::pipelines(c)?.into_iter().map(|p| p.0).collect();
    let Some(at) = all.iter().position(|had| *had == id) else {
        return Ok(());
    };
    let to = if up { at.wrapping_sub(1) } else { at + 1 };
    if to >= all.len() {
        return Ok(());
    }
    all.swap(at, to);
    let tx = db::unit(c)?;
    for (n, id) in all.iter().enumerate() {
        c.execute(
            "UPDATE pipelines SET position = ?1 WHERE id = ?2",
            params![((n + 1) * 1024) as f64, id],
        )?;
    }
    db::activity(c, actor, "reordered the pipelines", "settings", "", now)?;
    tx.commit()
}

/// Removes a pipeline with its stages, one that holds no deal and that no workflow uses.
fn remove_pipeline(
    c: &Connection,
    id: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), Refused>> {
    let tx = db::unit(c)?;
    let all = db::pipelines(c)?;
    let Some((_, name)) = all.iter().find(|p| p.0 == id) else {
        return Ok(Err(NO_PIPELINE));
    };
    if all.len() == 1 {
        return Ok(Err("Keep at least one pipeline."));
    }
    let stages: Vec<i64> = stages_of(c, id)?.iter().map(|s| s.id).collect();
    for stage in &stages {
        if deal_count(c, *stage)? > 0 {
            return Ok(Err(HOLDS_DEALS));
        }
    }
    if !users(c, &stages, Some(id))?.is_empty() {
        return Ok(Err("A workflow uses this pipeline. Change it there first."));
    }
    // Deals from before events kept the kind: give it to them while the stages can still say.
    c.execute(
        "UPDATE events SET data = json_set(data,
           '$.fromKind', (SELECT kind FROM stages WHERE id = json_extract(events.data, '$.fromStage')),
           '$.toKind', (SELECT kind FROM stages WHERE id = coalesce(
             json_extract(events.data, '$.toStage'), json_extract(events.data, '$.stage'))))
         WHERE type IN ('deal_moved', 'deal_created') AND json_extract(data, '$.toKind') IS NULL",
        [],
    )?;
    c.execute("DELETE FROM stages WHERE pipeline_id = ?1", [id])?;
    c.execute("DELETE FROM pipelines WHERE id = ?1", [id])?;
    db::activity(c, actor, "removed a pipeline", "settings", name, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

// ---- The pages ------------------------------------------------------------------------------

/// The Pipelines tab of Opportunities.
fn page(me: &Person, h: &HeaderMap, here: Option<(&str, &str)>, body: Markup) -> Response {
    let (title, path) = here.unwrap_or(("Pipeline stages", HOME));
    let tabs = [
        ("Opportunities", "/pipeline", false),
        ("Pipelines", HOME, true),
    ];
    let section = crate::board_ui::TITLE;
    shell_tabbed(me, theme_of(h), path, title, section, &tabs, body).into_response()
}

fn name_input(id: &str, name: &str) -> Markup {
    html! {
        div.field {
            label for=(id) { "Name" }
            input.input id=(id) name="name" type="text" autocomplete="off" required maxlength=(NAME_MAX) value=(name);
        }
    }
}

fn deals_words(n: i64) -> String {
    match n {
        0 => "No opportunities".into(),
        1 => "1 opportunity".into(),
        n => format!("{n} opportunities"),
    }
}

fn arrow(action: &str, name: &str, to: &str, words: &str, sign: &str, off: bool) -> Markup {
    html! {
        form method="post" action=(action) {
            input type="hidden" name="to" value=(to);
            button.btn.btn-icon type="submit" aria-label=(format!("Move {name} {words}")) disabled[off] { (sign) }
        }
    }
}

/// The list of one pipeline's stages: with one pipeline, plain `HOME`.
fn home_of(c: &Connection, pipeline: i64) -> rusqlite::Result<String> {
    Ok(if db::pipelines(c)?.len() > 1 {
        format!("{HOME}?pipeline={pipeline}")
    } else {
        HOME.to_owned()
    })
}

/// Which form of the list a refusal is about.
#[derive(Clone, Copy, PartialEq)]
enum About {
    Stage,
    Pipeline,
    NewPipeline,
}

async fn list(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    pipeline: Option<i64>,
    about: About,
    typed: Typed<'_>,
) -> Response {
    let read = s.db.call(move |c| {
        let pipelines = db::pipelines(c)?;
        let chosen = pipeline
            .filter(|id| pipelines.iter().any(|p| p.0 == *id))
            .or_else(|| pipelines.first().map(|p| p.0))
            .unwrap_or(0);
        let all = stages_of(c, chosen)?;
        let ids: Vec<i64> = all.iter().map(|s| s.id).collect();
        let all = all
            .into_iter()
            .map(|s| Ok((deal_count(c, s.id)?, s)))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((pipelines, chosen, all, users(c, &ids, Some(chosen))?))
    });
    let Ok((pipelines, chosen, all, users)) = read.await else {
        return oops();
    };
    let open = all.iter().filter(|(_, s)| s.kind == "open").count();
    let many = pipelines.len() > 1;
    let at = pipelines.iter().position(|p| p.0 == chosen).unwrap_or(0);
    let name = pipelines.get(at).map_or("", |p| p.1.as_str());
    let refused = typed.problem.is_some();
    let kept = |which: About| {
        if about == which {
            typed.fields.and_then(|f| f.get("name")).map(String::as_str)
        } else {
            None
        }
    };
    let path = format!("/settings/pipelines/{chosen}");
    let body = html! {
        main.page.page-form {
            div.page-head { h2.t-page { "Pipeline stages" } }
            p.t-meta { "The columns of your pipeline, in order. Open one to rename or remove it." }
            (problem_notice(&typed))
            @if many {
                nav.tabs aria-label="Pipeline" {
                    @for (id, name) in &pipelines {
                        a.tab href=(format!("{HOME}?pipeline={id}")) aria-current=[(*id == chosen).then_some("page")] { (name) }
                    }
                }
            }
            div.rows {
                @for (i, (deals, stage)) in all.iter().enumerate() {
                    @let closed = stage.kind != "open";
                    @let action = format!("{HOME}/{}/move", stage.id);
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
                                (arrow(&action, &stage.name, "up", "up", "↑", i == 0))
                                (arrow(&action, &stage.name, "down", "down", "↓", i + 1 == open))
                            }
                        }
                    }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Add a stage" } }
                @if open < MOST_OPEN || kept(About::Stage).is_some() {
                    form.stack method="post" action=(HOME) {
                        @if many { input type="hidden" name="pipeline" value=(chosen); }
                        (name_input("name", kept(About::Stage).unwrap_or("")))
                        div.form-actions { button.btn.btn-primary type="submit" { "Add stage" } }
                    }
                } @else {
                    p.t-meta { "There is room for 20 open stages. Remove one to add another." }
                }
            }
            section.card.section {
                div.section-head {
                    h2.t-section { "This pipeline" }
                    @if many {
                        div.row-end {
                            (arrow(&format!("{path}/move"), name, "up", "earlier", "←", at == 0))
                            (arrow(&format!("{path}/move"), name, "down", "later", "→", at + 1 == pipelines.len()))
                        }
                    }
                }
                form.stack method="post" action=(path) {
                    (name_input("pipeline-name", kept(About::Pipeline).unwrap_or(name)))
                    div.form-actions { button.btn type="submit" { "Rename pipeline" } }
                }
                @if many {
                    @if !users.is_empty() {
                        p { "It can't be removed while a workflow uses it. Change these first, and publish if it is on:" }
                        ul.plain-list {
                            @for (workflow, name) in &users { li { a href=(format!("/workflows/{workflow}")) { (name) } } }
                        }
                    } @else if all.iter().any(|(deals, _)| *deals > 0) {
                        p.t-meta { (HOLDS_DEALS) }
                    } @else {
                        form method="post" action=(format!("{path}/remove")) {
                            button.btn.btn-danger type="submit" { "Remove pipeline" }
                        }
                    }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Add a pipeline" } }
                p.t-meta { "Another board, with stages of its own." }
                form.stack method="post" action="/settings/pipelines" {
                    (name_input("new-pipeline", kept(About::NewPipeline).unwrap_or("")))
                    div.form-actions { button.btn type="submit" { "Add pipeline" } }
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
    let read = s.db.call(move |c| {
        let all = db::stage_list(c)?;
        Ok((all, deal_count(c, id)?, users(c, &[id], None)?))
    });
    let Ok((all, deals, users)) = read.await else {
        return oops();
    };
    let Some(stage) = all.iter().find(|s| s.id == id) else {
        return bare(StatusCode::NOT_FOUND, GONE);
    };
    let others: Vec<&Stage> = all
        .iter()
        .filter(|s| s.kind == "open" && s.id != id && s.pipeline_id == stage.pipeline_id)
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
                (name_input("name", name))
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

#[derive(serde::Deserialize)]
pub struct Shown {
    pipeline: Option<i64>,
}

pub async fn stages_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<Shown>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    list(&s, &me, &h, q.pipeline, About::Stage, PLAIN).await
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
    let asked: Option<i64> = f.get("pipeline").and_then(|p| p.parse().ok());
    let done = s.db.call(move |c| {
        let first = db::pipelines(c)?.first().map_or(0, |p| p.0);
        let pipeline = asked.unwrap_or(first);
        let done = create(c, pipeline, &name, &actor, now_ms())?;
        Ok((done, home_of(c, pipeline)?))
    });
    match done.await {
        Ok((Ok(()), to)) => Redirect::to(&to).into_response(),
        Ok((Err(problem), _)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(&f),
            };
            list(&s, &me, &h, asked, About::Stage, typed).await
        }
        Err(_) => oops(),
    }
}

pub async fn new_pipeline(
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
    let done = s.db.call(move |c| {
        let now = now_ms();
        let tx = db::unit(c)?;
        let id = match add_pipeline(c, &name, &actor, now)? {
            Ok(id) => id,
            Err(problem) => return Ok(Err(problem)),
        };
        if let Err(problem) = create(c, id, "New", &actor, now)? {
            return Ok(Err(problem));
        }
        tx.commit()?;
        Ok(Ok(id))
    });
    match done.await {
        Ok(Ok(id)) => Redirect::to(&format!("{HOME}?pipeline={id}")).into_response(),
        Ok(Err(problem)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(&f),
            };
            list(&s, &me, &h, None, About::NewPipeline, typed).await
        }
        Err(_) => oops(),
    }
}

/// Renames, moves or removes the pipeline, then shows it, or the first once it is gone.
async fn change_pipeline(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    f: &HashMap<String, String>,
    change: impl FnOnce(&Connection, &str) -> rusqlite::Result<Result<(), Refused>> + Send + 'static,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let done = s.db.call(move |c| {
        let done = change(c, &actor)?;
        Ok((done, home_of(c, id)?))
    });
    match done.await {
        Ok((Ok(()), to)) => Redirect::to(&to).into_response(),
        Ok((Err(problem), _)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(f),
            };
            list(s, me, h, Some(id), About::Pipeline, typed).await
        }
        Err(_) => oops(),
    }
}

pub async fn save_pipeline(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Posted,
) -> Response {
    let name = f.get("name").cloned().unwrap_or_default();
    let change = move |c: &Connection, actor: &str| rename_pipeline(c, id, &name, actor, now_ms());
    change_pipeline(&s, &me, &h, id, &f, change).await
}

pub async fn move_pipeline(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Posted,
) -> Response {
    let up = f.get("to").is_some_and(|to| to == "up");
    let change =
        move |c: &Connection, actor: &str| shift_pipeline(c, id, up, actor, now_ms()).map(Ok);
    change_pipeline(&s, &me, &h, id, &f, change).await
}

pub async fn drop_pipeline(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let change = move |c: &Connection, actor: &str| remove_pipeline(c, id, actor, now_ms());
    change_pipeline(&s, &me, &h, id, &HashMap::new(), change).await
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
    let done = s.db.call(move |c| {
        let pipeline = db::stage(c, id)?.map_or(0, |s| s.pipeline_id);
        let done = rename(c, id, &name, &actor, now_ms())?;
        Ok((done, home_of(c, pipeline)?))
    });
    let done = done.await;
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
    let done = s.db.call(move |c| {
        shift(c, id, up, &actor, now_ms())?;
        Ok(match db::stage(c, id)? {
            Some(stage) => home_of(c, stage.pipeline_id)?,
            None => HOME.to_owned(),
        })
    });
    match done.await {
        Ok(to) => Redirect::to(&to).into_response(),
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
    let done = s.db.call(move |c| {
        let pipeline = db::stage(c, id)?.map_or(0, |s| s.pipeline_id);
        let done = remove(c, id, to, &actor, now_ms())?;
        Ok((done, home_of(c, pipeline)?))
    });
    let done = done.await;
    answer(&s, &me, &h, id, &f, done).await
}

/// Back to the list, or the stage's own page saying why not.
async fn answer(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    f: &HashMap<String, String>,
    done: Result<(Result<(), Refused>, String), db::DbError>,
) -> Response {
    match done {
        Ok((Ok(()), to)) => Redirect::to(&to).into_response(),
        Ok((Err(problem), _)) => {
            let typed = Typed {
                problem: Some(("", problem)),
                fields: Some(f),
            };
            one(s, me, h, id, typed).await
        }
        Err(_) => oops(),
    }
}
