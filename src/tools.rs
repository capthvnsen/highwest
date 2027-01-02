//! Agent tools (contract/tools.md). An agent acts as one person, at most a
//! member, and never sends: what it writes becomes a draft or an event caused by an agent, so
//! any message that follows waits for a person on Today. A key for another app (src/api.rs) is
//! such an agent too, with its own hourly limits, but it acts for nobody: it belongs to the
//! workspace. No agent may do what a person couldn't undo (`may_not`). `/api/v1` and MCP
//! (src/mcp.rs) both come in through `run_key`.
//!
//! A call runs whole on the database thread: the daily caps, the work and the record of the
//! call, so two calls can never both pass a cap with one place left.

use crate::auth::{Person, Role};
use crate::booking_ui::midnight;
use crate::db::{self, Added, MoveResult, TaskWrite, UpdateResult};
use crate::fields::{self, Field};
use crate::google::{self, Seen};
use crate::web::{self, ContactForm, DealForm, TaskForm, clean, clean_note};
use crate::workflow_ui::{self, Walking};
use crate::{AppState, calendar, conversations, engine, inbox, outbox_ui, send};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use jiff::ToSpan;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// The tools contract this build speaks (contract/VERSION); the relay names its own in
/// `x-bw-contract` on every call.
pub const CONTRACT: &str = "3";
pub const DAY: i64 = 24 * 3_600_000;
/// Contact rows agents may read in a day: for one person's agents, and
/// for the whole app.
pub const CONTACT_ROWS_PERSON: i64 = 2_000;
pub const CONTACT_ROWS_APP: i64 = 5_000;
/// Drafts agents may leave on Today in a day, for one person and for the whole app.
pub const DRAFTS_PERSON: i64 = 50;
pub const DRAFTS_APP: i64 = 200;
/// Changes one key, or one relayed agent for one person, may make in a day that are hard to put
/// back (issue 88): opt-outs added, and bookings moved or cancelled. People and a customer's own
/// unsubscribe are never counted.
pub const HARD_CHANGES_KEY: i64 = 200;
/// Calls one key may make in an hour, refused ones included.
pub const KEY_READS_HOUR: i64 = 600;
pub const KEY_WRITES_HOUR: i64 = 300;
const HOUR: i64 = 3_600_000;
const LIST_MAX: usize = 100;
const LIST_DEFAULT: usize = 50;
/// How much of a contact's timeline `view_contact` returns.
const TIMELINE: usize = 20;
/// Calls are kept this long, then pruned.
const KEEP: i64 = 90 * DAY;
/// A write sent under an `Idempotency-Key` is answered again for this long.
const REPEAT_KEPT: i64 = DAY;
/// The writes that make a second copy when sent again. Without a repeat value, the same call by
/// the same caller within `SAME_WITHIN` is taken to be a retry (issue 88). Changes need no
/// memory: one that changes nothing writes nothing, and A, B, A must all happen.
const COPIES: [&str; 5] = [
    "add_note",
    "add_task",
    "add_deal",
    "draft_message",
    "copy_workflow",
];
const SAME_WITHIN: i64 = 5 * 60_000;
/// Workflow tests one person or key may ask for in a minute, from the editor or a tool.
const TESTS_A_MINUTE: usize = 60;

/// Each caller's tests in the minute that began with the first of them.
// shortcut: held in memory, so a restart forgets; fine for a limit that lasts a minute.
#[derive(Clone, Default)]
pub struct Tests(Arc<Mutex<HashMap<String, (Instant, usize)>>>);

impl Tests {
    pub(crate) fn allow(&self, who: &str, now: Instant) -> bool {
        let Ok(mut all) = self.0.lock() else {
            return false;
        };
        all.retain(|_, (from, _)| now.duration_since(*from) < Duration::from_secs(60));
        let (_, asked) = all.entry(who.to_owned()).or_insert((now, 0));
        *asked += 1;
        *asked <= TESTS_A_MINUTE
    }
}

/// Who is calling: the agent, the person it acts for (nobody, for a key) and the live role.
struct Ctx<'a> {
    /// What this call has heard from Google about people's calendars.
    google: &'a Seen,
    email: String,
    role: Role,
    agent: String,
    via: Via,
    actor: String,
    origin: String,
    now: i64,
    tests: Tests,
}

impl Ctx<'_> {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

/// How the caller got here, which is what decides who may start a workflow.
enum Via {
    /// The platform's relay, with the one call the person approved, if any.
    Relay(Option<Value>),
    /// A key, with its standing "Can start workflows" tick and the call's `Idempotency-Key`.
    Key {
        starts: bool,
        repeat: Option<String>,
    },
}

struct Answer {
    status: StatusCode,
    body: Value,
    contact_rows: i64,
    drafts: i64,
    /// It made a change an agent has only `HARD_CHANGES_KEY` of in a day.
    hard: bool,
    /// Work that makes the body once the database is free for others.
    later: Option<Walking>,
}

fn answer(body: Value) -> Answer {
    Answer {
        status: StatusCode::OK,
        body,
        contact_rows: 0,
        drafts: 0,
        hard: false,
        later: None,
    }
}

enum Fail {
    Db(rusqlite::Error),
    No(Answer),
}

impl From<rusqlite::Error> for Fail {
    fn from(e: rusqlite::Error) -> Self {
        Fail::Db(e)
    }
}

type Out = Result<Answer, Fail>;
type Input = Map<String, Value>;
type Tool = fn(&Connection, &Ctx, &Input) -> Out;
/// (name, writes, the screen it belongs to, the inputs it takes, the tool).
type Entry = (
    &'static str,
    bool,
    &'static str,
    &'static [&'static str],
    Tool,
);

/// A refusal: a code from the contract, one sentence the agent can pass on, and the screen.
fn no(ctx: &Ctx, status: StatusCode, code: &str, message: &str, path: &str) -> Fail {
    let mut a = answer(json!({ "error": code, "message": message, "url": ctx.url(path) }));
    a.status = status;
    Fail::No(a)
}

/// Refuses an agent, a key or a relayed one, what would lose something a person could not put
/// back. `message` is a key's; a relayed agent reads it as its own.
fn may_not(ctx: &Ctx, loses: bool, message: &str, path: &str) -> Result<(), Fail> {
    if loses {
        return Err(never(ctx, message, path));
    }
    Ok(())
}

/// The refusal of `may_not`, for what no agent may ever do.
fn never(ctx: &Ctx, message: &str, path: &str) -> Fail {
    let message = match ctx.via {
        Via::Key { .. } => message.to_owned(),
        Via::Relay(_) => message.replacen("A key ", "An agent ", 1),
    };
    no(ctx, StatusCode::FORBIDDEN, "not_allowed", &message, path)
}

fn bad(ctx: &Ctx, message: &str, path: &str) -> Fail {
    no(
        ctx,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bad_input",
        message,
        path,
    )
}

fn missing(ctx: &Ctx, message: &str, path: &str) -> Fail {
    no(ctx, StatusCode::NOT_FOUND, "not_found", message, path)
}

/// The tools of the contract, for the relay and for keys alike. Anything not here is
/// `unknown_tool`: sending, approving, publishing, switching a workflow, changing connections,
/// consent, archiving, deleting, import, export, settings and removing an opt-out have no tool at
/// all.
const TOOLS: &[Entry] = &[
    (
        "list_contacts",
        false,
        "/contacts",
        &["query", "tag", "owner", "updatedSince", "limit", "cursor"],
        list_contacts,
    ),
    (
        "view_contact",
        false,
        "/contacts",
        &["contactId"],
        view_contact,
    ),
    (
        "add_contact",
        true,
        "/contacts",
        &[
            "firstName",
            "lastName",
            "email",
            "phone",
            "company",
            "fields",
            "tags",
        ],
        add_contact,
    ),
    (
        "update_contact",
        true,
        "/contacts",
        &["contactId", "patch"],
        update_contact,
    ),
    (
        "tag_contact",
        true,
        "/contacts",
        &["contactId", "add", "remove"],
        tag_contact,
    ),
    (
        "add_note",
        true,
        "/contacts",
        &["contactId", "dealId", "body"],
        add_note,
    ),
    (
        "add_task",
        true,
        "/today",
        &["contactId", "dealId", "title", "dueDate", "owner"],
        add_task,
    ),
    ("complete_task", true, "/today", &["taskId"], complete_task),
    (
        "list_deals",
        false,
        "/pipeline",
        &["stageId", "owner", "limit", "cursor"],
        list_deals,
    ),
    (
        "add_deal",
        true,
        "/pipeline",
        &[
            "contactId",
            "title",
            "value",
            "currency",
            "stageId",
            "owner",
        ],
        add_deal,
    ),
    (
        "move_deal",
        true,
        "/pipeline",
        &["dealId", "stageId"],
        move_deal,
    ),
    (
        "list_workflows",
        false,
        "/workflows",
        &["limit", "cursor"],
        list_workflows,
    ),
    (
        "view_workflow",
        false,
        "/workflows",
        &["workflowId"],
        view_workflow,
    ),
    (
        "save_workflow_draft",
        true,
        "/workflows",
        &["workflowId", "name", "definition"],
        save_workflow_draft,
    ),
    (
        "copy_workflow",
        true,
        "/workflows",
        &["workflowId"],
        copy_workflow,
    ),
    (
        "start_workflow",
        true,
        "/workflows",
        &["workflowId", "contactId"],
        start_workflow,
    ),
    (
        "retry_workflow_run",
        true,
        "/workflows",
        &["runId"],
        retry_workflow_run,
    ),
    (
        "list_workflow_runs",
        false,
        "/workflows",
        &["workflowId", "state", "before"],
        list_workflow_runs,
    ),
    (
        "stop_workflow_run",
        true,
        "/workflows",
        &["runId"],
        stop_workflow_run,
    ),
    (
        "draft_message",
        true,
        "/today",
        &["contactId", "channel", "subject", "body"],
        draft_message,
    ),
    (
        "list_messages",
        false,
        "/contacts",
        &["contactId", "limit", "before"],
        list_messages,
    ),
    (
        "list_forms",
        false,
        "/today",
        &["limit", "cursor"],
        list_forms,
    ),
    ("view_form", false, "/today", &["formId"], view_form),
    (
        "list_stages",
        false,
        "/pipeline",
        &["limit", "cursor"],
        list_stages,
    ),
    (
        "list_staff",
        false,
        "/settings",
        &["limit", "cursor"],
        list_staff,
    ),
    (
        "list_tags",
        false,
        "/contacts",
        &["limit", "cursor"],
        list_tags,
    ),
    (
        "list_fields",
        false,
        "/contacts",
        &["limit", "cursor"],
        list_fields,
    ),
    (
        "view_connections",
        false,
        "/settings",
        &[],
        view_connections,
    ),
    ("view_attention", false, "/today", &[], view_attention),
    (
        "list_tasks",
        false,
        "/today",
        &["contactId", "dealId", "owner", "done", "limit", "cursor"],
        list_tasks,
    ),
    (
        "list_conversations",
        false,
        "/conversations",
        &["needsReply", "limit", "cursor"],
        list_conversations,
    ),
    (
        "update_deal",
        true,
        "/pipeline",
        &["dealId", "patch"],
        update_deal,
    ),
    (
        "add_opt_out",
        true,
        "/contacts",
        &["contactId", "channel"],
        add_opt_out,
    ),
    (
        "test_workflow",
        false,
        "/workflows",
        &["workflowId", "contactId", "published", "trigger", "replied"],
        test_workflow,
    ),
    (
        "list_booking_types",
        false,
        "/calendar",
        &["limit", "cursor"],
        list_booking_types,
    ),
    (
        "list_free_times",
        false,
        "/calendar",
        &["typeId", "from", "person", "limit", "cursor"],
        list_free_times,
    ),
    (
        "list_bookings",
        false,
        "/calendar",
        &["from", "person", "contactId", "limit", "cursor"],
        list_bookings,
    ),
    (
        "add_booking",
        true,
        "/calendar",
        &["typeId", "contactId", "start", "person"],
        add_booking,
    ),
    (
        "move_booking",
        true,
        "/calendar",
        &["bookingId", "revision", "start", "person"],
        move_booking,
    ),
    (
        "cancel_booking",
        true,
        "/calendar",
        &["bookingId", "revision"],
        cancel_booking,
    ),
    (
        "mark_no_show",
        true,
        "/calendar",
        &["bookingId", "noShow"],
        mark_no_show,
    ),
];

/// Inputs a key may send that a relayed agent may not.
fn key_takes(name: &str) -> &'static [&'static str] {
    match name {
        "save_workflow_draft" => &["reentry", "stopOnReply", "stopOnBooking"],
        _ => &[],
    }
}

pub fn names() -> impl Iterator<Item = &'static str> {
    TOOLS.iter().map(|t| t.0)
}

/// Whether a call of this name counts toward a key's hour of writes.
pub(crate) fn writes(name: &str) -> bool {
    TOOLS.iter().any(|t| t.0 == name && t.1)
}

/// Each tool's description and the JSON Schema of its input, read by `GET /api/v1` and MCP.
static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tool_schemas.json")).expect("tool_schemas.json")
});

/// `POST /_bw/tools/<name>`: only ever with an agent statement (the guard checks it).
pub async fn call(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(agent) = me.agent.clone() else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "signed_out" })),
        )
            .into_response();
    };
    let actor = format!("agent:{}:{}", agent.id, me.email);
    let (origin, now, tests) = (s.origin.clone(), s.call_time(), s.tests.clone());
    let contract = h
        .get("x-bw-contract")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let home = TOOLS.iter().find(|t| t.0 == name).map_or("/today", |t| t.2);
    let url = format!("{origin}{home}");
    let seen = if writes(&name) {
        Seen::fresh()
    } else {
        Seen::default()
    };
    let done = google::with(&s, seen, move |c, google| {
        let ctx = Ctx {
            google,
            actor: actor.clone(),
            email: me.email.clone(),
            role: me.role,
            agent: agent.id.clone(),
            via: Via::Relay(agent.approved.clone()),
            origin: origin.clone(),
            now,
            tests: tests.clone(),
        };
        run(c, &ctx, &name, contract.as_deref(), &body)
    })
    .await;
    let done = match done {
        Ok(a) => walked(a.body, a.later)
            .await
            .map(|body| (a.status, Json(body))),
        Err(_) => None,
    };
    match done {
        Some(done) => done.into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "try_again", "message": "Something went wrong. Try again.", "url": url })),
        )
            .into_response(),
    }
}

/// An answer's body, doing off the database what the tool left to do. None: that failed.
pub(crate) async fn walked(body: Value, later: Option<Walking>) -> Option<Value> {
    match later {
        None => Some(body),
        Some(later) => tokio::task::spawn_blocking(later).await.ok()?.ok(),
    }
}

/// A key as a caller: a viewer for a read-only key, otherwise a member, never more. No person:
/// what a key does is recorded under the key's name alone, and all keys share one daily
/// allowance that revoking and making another does not renew.
fn key_ctx<'a>(
    key: &crate::api::Key,
    repeat: Option<String>,
    origin: String,
    now: i64,
    google: &'a Seen,
) -> Ctx<'a> {
    Ctx {
        google,
        actor: format!("agent:{}:", key.id),
        email: String::new(),
        role: if key.writes {
            Role::Member
        } else {
            Role::Viewer
        },
        agent: key.id.clone(),
        via: Via::Key {
            starts: key.starts,
            repeat,
        },
        origin,
        now,
        tests: Tests::default(),
    }
}

/// A key's answer: status, body and what is left to do for the body (`walked`).
pub(crate) type Reply = (StatusCode, Value, Option<Walking>);

/// One call with a key, from `/api/v1` or MCP.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_key(
    c: &mut Connection,
    key: &crate::api::Key,
    name: &str,
    body: &[u8],
    repeat: Option<String>,
    origin: String,
    tests: Tests,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<Reply> {
    let ctx = Ctx {
        tests,
        ..key_ctx(key, repeat, origin, now, google)
    };
    run(c, &ctx, name, Some(CONTRACT), body).map(|a| (a.status, a.body, a.later))
}

/// The tools this key may call, in the table's order, for `GET /api/v1` and MCP's `tools/list`.
/// Asking is a read toward the key's hour.
pub(crate) fn list_for_key(
    c: &mut Connection,
    key: &crate::api::Key,
    origin: String,
    now: i64,
) -> rusqlite::Result<Reply> {
    let google = Seen::ignore();
    let ctx = key_ctx(key, None, origin, now, &google);
    let tx = c.transaction()?;
    if let Some(a) = over_hour(&tx, &ctx, false)? {
        return Ok((a.status, a.body, None));
    }
    let tools: Vec<Value> = TOOLS
        .iter()
        .filter(|t| {
            (!t.1 || key.writes)
                && match t.0 {
                    "start_workflow" | "retry_workflow_run" => key.starts,
                    // A read that is for members, as the editor's test is.
                    "test_workflow" => key.writes,
                    // Refused to every agent (`stop_workflow_run`).
                    "stop_workflow_run" => false,
                    _ => true,
                }
        })
        .map(|t| {
            json!({
                "name": t.0,
                "writes": t.1,
                "description": SCHEMAS[t.0]["description"],
                "inputSchema": SCHEMAS[t.0]["inputSchema"],
            })
        })
        .collect();
    let a = answer(json!({ "url": ctx.url("/today"), "tools": tools }));
    record(&tx, &ctx, "list_tools", &a)?;
    tx.commit()?;
    Ok((a.status, a.body, None))
}

/// When a key that has used up its hour may call again.
fn hour_full(c: &Connection, ctx: &Ctx, writes: bool) -> rusqlite::Result<Option<i64>> {
    let writing: Value = TOOLS.iter().filter(|t| t.1).map(|t| t.0).collect();
    let (count, first): (i64, Option<i64>) = c.query_row(
        "SELECT count(*), min(at) FROM agent_calls
         WHERE agent = ?1 AND at > ?2 AND (tool IN (SELECT value FROM json_each(?3))) = ?4",
        params![ctx.agent, ctx.now - HOUR, writing.to_string(), writes],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let most = if writes {
        KEY_WRITES_HOUR
    } else {
        KEY_READS_HOUR
    };
    Ok(first.filter(|_| count >= most).map(|at| at + HOUR))
}

pub(crate) const RATE_LIMITED: &str = "rate_limited";

/// What a key that has used up its hour is told.
pub(crate) fn hour_refusal(origin: &str, next: i64) -> (StatusCode, Value) {
    let body = json!({
        "error": RATE_LIMITED,
        "message": "This key has made too many calls this hour.",
        "url": format!("{origin}/today"),
        "nextAt": when(next),
    });
    (StatusCode::TOO_MANY_REQUESTS, body)
}

/// The refusal for a key that has used up its hour. A call over the hour is not recorded, so a
/// loop cannot fill the disk or push its own next try further off.
fn over_hour(c: &Connection, ctx: &Ctx, writes: bool) -> rusqlite::Result<Option<Answer>> {
    Ok(hour_full(c, ctx, writes)?.map(|next| {
        let (status, body) = hour_refusal(&ctx.origin, next);
        let mut a = answer(body);
        a.status = status;
        a
    }))
}

/// Where a write's answer is kept for repeating it: whose, under what value, and for how long.
struct Repeat {
    owner: String,
    value: String,
    asked: Vec<u8>,
    within: i64,
}

fn digest(name: &str, body: &[u8]) -> Vec<u8> {
    Sha256::new()
        .chain_update(name)
        .chain_update([0])
        .chain_update(body)
        .finalize()
        .to_vec()
}

/// A write that came with no repeat value, remembered by what it asked. The owner is the actor,
/// which no key id looks like, so these never meet a value a caller chose.
fn same_call(ctx: &Ctx, name: &str, input: &Input) -> Repeat {
    // Written back out, so spacing and the order of fields don't make it a different call.
    let asked = digest(name, Value::Object(input.clone()).to_string().as_bytes());
    Repeat {
        owner: ctx.actor.clone(),
        value: asked.iter().map(|b| format!("{b:02x}")).collect(),
        asked,
        within: SAME_WITHIN,
    }
}

/// What this write was answered before, or the refusal if its value was used for a different
/// call.
fn repeated(c: &Connection, ctx: &Ctx, tool: &str, r: &Repeat) -> rusqlite::Result<Option<Answer>> {
    let kept: Option<(Vec<u8>, u16, String)> = c
        .query_row(
            "SELECT request, status, answer FROM api_idempotency
             WHERE key_id = ?1 AND value = ?2 AND at > ?3",
            params![r.owner, r.value, ctx.now - r.within],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((request, status, body)) = kept else {
        return Ok(None);
    };
    if request != r.asked {
        let Fail::No(a) = no(
            ctx,
            StatusCode::UNPROCESSABLE_ENTITY,
            "idempotency_mismatch",
            "This Idempotency-Key was used for a different call. Send a new one.",
            "/today",
        ) else {
            unreachable!("`no` is a refusal")
        };
        return Ok(Some(a));
    }
    let mut a = answer(serde_json::from_str(&body).unwrap_or(Value::Null));
    a.status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    // What was kept has none of the words, so it says what it is.
    a.body["repeated"] = true.into();
    if matches!(tool, "save_workflow_draft" | "copy_workflow") && a.status.is_success() {
        a.body["message"] = "This draft was already saved, so nothing was saved again. Read the workflow with view_workflow to see its problems.".into();
    }
    Ok(Some(a))
}

/// Everything a person or a stranger wrote is under `untrusted`, and none of it is kept: a repeat
/// needs the ids and the result. So a deleted contact leaves no words here, and a kept answer is
/// small, which with the hourly write limit bounds what one key can make HighWest keep.
fn without_words(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("untrusted");
            m.values_mut().for_each(without_words);
        }
        Value::Array(a) => a.iter_mut().for_each(without_words),
        _ => {}
    }
}

/// Whether the draft a remembered answer made has since been thrown away: asking again then
/// makes a new one.
fn thrown_away(c: &Connection, a: &Answer) -> rusqlite::Result<bool> {
    let Some(id) = a.body["draft"]["id"].as_i64() else {
        return Ok(false);
    };
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND state = 'discarded')",
        [id],
        |r| r.get(0),
    )
}

fn remember(c: &Connection, ctx: &Ctx, r: &Repeat, a: &Answer) -> rusqlite::Result<()> {
    let mut body = a.body.clone();
    without_words(&mut body);
    c.execute(
        "INSERT OR REPLACE INTO api_idempotency (key_id, value, request, status, answer, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            r.owner,
            r.value,
            r.asked,
            a.status.as_u16(),
            body.to_string(),
            ctx.now
        ],
    )?;
    Ok(())
}

fn consent_key(key: &str) -> bool {
    key.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .contains("consent")
}

/// A key anywhere in the input that names consent, however it is spelled or nested.
fn names_consent(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().any(|(k, v)| consent_key(k) || names_consent(v)),
        Value::Array(a) => a.iter().any(names_consent),
        _ => false,
    }
}

fn run(
    c: &mut Connection,
    ctx: &Ctx,
    name: &str,
    contract: Option<&str>,
    body: &[u8],
) -> rusqlite::Result<Answer> {
    let keyed = matches!(ctx.via, Via::Key { .. });
    let tool = TOOLS.iter().find(|t| t.0 == name);
    // The tool's writes and its record commit together, so `try_again` means nothing changed.
    // A refusal still commits: a refused start is kept for the run history.
    let tx = c.transaction()?;
    let writing = tool.is_some_and(|t| t.1);
    if keyed && let Some(a) = over_hour(&tx, ctx, writing)? {
        return Ok(a);
    }
    // Whatever a key's caller put in the address in place of a tool name is not kept.
    let kept = match tool {
        None if keyed => "unknown",
        _ => name,
    };
    // A write under an `Idempotency-Key` is looked up, done and its answer kept in this one
    // transaction: two at once go one after the other, and a crash leaves all of it or nothing.
    let repeat = match &ctx.via {
        Via::Key {
            repeat: Some(value),
            ..
        } if writing => Some(Repeat {
            owner: ctx.agent.clone(),
            value: value.clone(),
            asked: digest(name, body),
            within: REPEAT_KEPT,
        }),
        _ => None,
    };
    if let Some(r) = &repeat
        && let Some(a) = repeated(&tx, ctx, name, r)?
    {
        record(&tx, ctx, kept, &a)?;
        tx.commit()?;
        return Ok(a);
    }
    let mut same = None;
    let out = (|| -> Out {
        if contract != Some(CONTRACT) {
            let mut a = no(
                ctx,
                StatusCode::CONFLICT,
                "contract_mismatch",
                "HighWest's tools have changed. Load them again.",
                "/today",
            );
            if let Fail::No(a) = &mut a {
                a.body["version"] = CONTRACT.into();
            }
            return Err(a);
        }
        let Some(&(_, writes, home, takes, tool)) = tool else {
            return Err(no(
                ctx,
                StatusCode::NOT_FOUND,
                "unknown_tool",
                "HighWest has no tool by that name.",
                "/today",
            ));
        };
        if writes && !ctx.role.can_write() {
            return Err(no(
                ctx,
                StatusCode::FORBIDDEN,
                "not_allowed",
                "You can see HighWest but not change it.",
                home,
            ));
        }
        let mut input = if body.iter().all(u8::is_ascii_whitespace) {
            Map::new()
        } else {
            match serde_json::from_slice::<Value>(body) {
                Ok(Value::Object(m)) => m,
                _ => return Err(bad(ctx, "Send the input as one JSON object.", home)),
            }
        };
        if names_consent(&Value::Object(input.clone())) {
            return Err(no(
                ctx,
                StatusCode::FORBIDDEN,
                "not_allowed",
                "Agents can't set consent to texts.",
                home,
            ));
        }
        // A relayed agent has no header to name a write by, so the writes that copy take a value.
        let more: &[&str] = match () {
            () if keyed => key_takes(name),
            () if COPIES.contains(&name) => &["requestId"],
            () => &[],
        };
        only(ctx, &input, &[takes, more].concat(), home)?;
        // An input sent as null is one left out: `next` is null on a last page.
        input.retain(|_, v| !v.is_null());
        if !keyed
            && input
                .get("requestId")
                .is_some_and(|v| !v.as_str().is_some_and(|v| (1..=200).contains(&v.len())))
        {
            return Err(bad(ctx, "Send requestId as 1 to 200 characters.", home));
        }
        if repeat.is_none() && COPIES.contains(&name) {
            let r = same_call(ctx, name, &input);
            if let Some(a) = repeated(&tx, ctx, name, &r)?
                && !thrown_away(&tx, &a)?
            {
                return Ok(a);
            }
            same = Some(r);
        }
        tool(&tx, ctx, &input)
    })();
    let answer = match out {
        Ok(a) => a,
        Err(Fail::No(a)) => a,
        Err(Fail::Db(e)) => return Err(e),
    };
    // Google is to be asked first: nothing is kept, and the call runs again with its answer.
    if ctx.google.waiting() {
        return Ok(answer);
    }
    // A limit, or a calendar that couldn't be checked, did nothing and says to try again later,
    // so the same call may be.
    if let Some(r) = &repeat
        && answer.status != StatusCode::TOO_MANY_REQUESTS
        && answer.body["error"] != "try_again"
    {
        remember(&tx, ctx, r, &answer)?;
    }
    // Only what was done: a refused call sent again is tried again.
    if let Some(r) = &same
        && answer.status.is_success()
    {
        remember(&tx, ctx, r, &answer)?;
    }
    record(&tx, ctx, kept, &answer)?;
    tx.commit()?;
    Ok(answer)
}

fn record(c: &Connection, ctx: &Ctx, tool: &str, a: &Answer) -> rusqlite::Result<()> {
    // Today tells admins of every `limit_reached`; a minute's tests used up is not a day's limit.
    let result = match a.body["error"].as_str() {
        Some("limit_reached") if a.body["message"] == workflow_ui::TOO_MANY_TESTS => {
            "too_many_tests"
        }
        result => result.unwrap_or("ok"),
    };
    let tool: String = tool.chars().take(64).collect();
    c.execute(
        "INSERT INTO agent_calls (at, agent, person, tool, result, contact_rows, drafts, hard)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            ctx.now,
            ctx.agent,
            ctx.email,
            tool,
            result,
            a.contact_rows,
            a.drafts,
            a.hard
        ],
    )?;
    c.execute("DELETE FROM agent_calls WHERE at < ?1", [ctx.now - KEEP])?;
    c.execute(
        "DELETE FROM api_idempotency WHERE at <= ?1",
        [ctx.now - REPEAT_KEPT],
    )?;
    Ok(())
}

// ---- Daily caps --------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Cap {
    ContactRows,
    Drafts,
}

/// How many more a cap allows now, and when the oldest counted call stops counting. A call
/// counts for 24 hours from when it was recorded, and a call recorded "later" than now (the clock
/// was turned back) still counts, so neither a restart nor a clock change forgets one.
fn left(c: &Connection, ctx: &Ctx, cap: Cap) -> rusqlite::Result<(i64, Option<i64>)> {
    let (column, person_cap, app_cap) = match cap {
        Cap::ContactRows => ("contact_rows", CONTACT_ROWS_PERSON, CONTACT_ROWS_APP),
        Cap::Drafts => ("drafts", DRAFTS_PERSON, DRAFTS_APP),
    };
    let sql = format!(
        "SELECT coalesce(sum({column}) FILTER (WHERE person = ?2), 0), coalesce(sum({column}), 0),
                min(at) FILTER (WHERE person = ?2), min(at)
         FROM agent_calls WHERE at > ?1 AND {column} > 0"
    );
    let (mine, all, mine_from, all_from): (i64, i64, Option<i64>, Option<i64>) =
        c.query_row(&sql, params![ctx.now - DAY, ctx.email], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
    let (mine_left, all_left) = (person_cap - mine, app_cap - all);
    let from = if mine_left <= all_left {
        mine_from
    } else {
        all_from
    };
    Ok((mine_left.min(all_left).max(0), from.map(|at| at + DAY)))
}

fn limited(c: &Connection, ctx: &Ctx, cap: Cap, path: &str) -> Result<i64, Fail> {
    let (left, next) = left(c, ctx, cap)?;
    if left > 0 {
        return Ok(left);
    }
    let message = match cap {
        Cap::ContactRows => "You've reached today's limit for reading contacts.",
        Cap::Drafts => "You've reached today's limit for drafts.",
    };
    Err(reached(ctx, message, next, path))
}

/// A daily cap, used up until `next`.
fn reached(ctx: &Ctx, message: &str, next: Option<i64>, path: &str) -> Fail {
    let mut refused = no(
        ctx,
        StatusCode::TOO_MANY_REQUESTS,
        "limit_reached",
        message,
        path,
    );
    if let Fail::No(a) = &mut refused {
        a.body["nextAt"] = next
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map(|t| t.to_string())
            .into();
    }
    refused
}

/// Refuses a caller that has made its day's hard-to-undo changes: a key, or a relayed agent for
/// one person (its person approves only `start_workflow` and `retry_workflow_run`, call by call).
fn hard_room(c: &Connection, ctx: &Ctx, path: &str) -> Result<(), Fail> {
    let (made, from): (i64, Option<i64>) = c.query_row(
        "SELECT count(*), min(at) FROM agent_calls
         WHERE agent = ?1 AND person = ?2 AND at > ?3 AND hard = 1",
        params![ctx.agent, ctx.email, ctx.now - DAY],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if made < HARD_CHANGES_KEY {
        return Ok(());
    }
    let message = match ctx.via {
        Via::Key { .. } => {
            "This key has reached today's limit for opt-outs and for moving or cancelling bookings."
        }
        Via::Relay(_) => {
            "You've reached today's limit for opt-outs and for moving or cancelling bookings."
        }
    };
    Err(reached(ctx, message, from.map(|at| at + DAY), path))
}

// ---- Input ---------------------------------------------------------------------------------

fn only(ctx: &Ctx, i: &Input, keys: &[&str], path: &str) -> Result<(), Fail> {
    match i.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(_) => {
            let takes = match keys {
                [] => "It takes none.".to_owned(),
                keys => format!("It takes {}.", keys.join(", ")),
            };
            let message = format!("That input isn't one this tool takes. {takes}");
            Err(bad(ctx, &message, path))
        }
        None => Ok(()),
    }
}

/// Refuses a patch's field that can't change, and says which can.
fn not_in_patch(ctx: &Ctx, takes: &[&str], path: &str) -> Fail {
    let message = format!("That field can't change. These can: {}.", takes.join(", "));
    bad(ctx, &message, path)
}

fn no_such_owner(ctx: &Ctx, path: &str) -> Fail {
    let message = "Nobody on the team has that email. Ask list_staff for the owner's email.";
    bad(ctx, message, path)
}

fn id_of(i: &Input, key: &str) -> Option<i64> {
    i.get(key).and_then(Value::as_i64).filter(|id| *id > 0)
}

fn need_id(ctx: &Ctx, i: &Input, key: &str, path: &str) -> Result<i64, Fail> {
    id_of(i, key).ok_or_else(|| bad(ctx, &format!("Send {key} as a number."), path))
}

/// An id that may be left out; anything but a positive whole number is refused, never ignored.
fn opt_id(ctx: &Ctx, i: &Input, key: &str, path: &str) -> Result<Option<i64>, Fail> {
    match i.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => need_id(ctx, i, key, path).map(Some),
    }
}

/// An optional text input of at most `max` characters: a longer one is refused, not cut.
fn short_of(ctx: &Ctx, i: &Input, key: &str, max: usize, path: &str) -> Result<String, Fail> {
    let text = text_of(ctx, i, key, path)?.unwrap_or_default();
    if text.chars().count() > max {
        return Err(bad(ctx, &format!("Send a shorter {key}."), path));
    }
    Ok(text)
}

/// An optional yes or no; anything but true or false is refused.
fn flag_of(ctx: &Ctx, i: &Input, key: &str, path: &str) -> Result<Option<bool>, Fail> {
    match i.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(on)) => Ok(Some(*on)),
        Some(_) => Err(bad(ctx, &format!("Send {key} as true or false."), path)),
    }
}

/// An optional text input; anything but a string is refused.
fn text_of(ctx: &Ctx, i: &Input, key: &str, path: &str) -> Result<Option<String>, Fail> {
    match i.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad(ctx, &format!("Send {key} as text."), path)),
    }
}

fn limit_of(ctx: &Ctx, i: &Input, path: &str) -> Result<usize, Fail> {
    match i.get("limit") {
        None => Ok(LIST_DEFAULT),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=LIST_MAX as u64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| bad(ctx, "Send a limit from 1 to 100.", path)),
    }
}

/// What was sent as tags: a list, or one text, which many apps send. Each may still hold several.
fn tags_sent<'a>(ctx: &Ctx, i: &'a Input, key: &str, path: &str) -> Result<Vec<&'a str>, Fail> {
    match i.get(key) {
        None => Some(Vec::new()),
        Some(Value::Array(list)) => list.iter().map(Value::as_str).collect(),
        Some(v) => v.as_str().map(|one| vec![one]),
    }
    .ok_or_else(|| bad(ctx, "Send tags as a list of texts.", path))
}

fn when(ms: i64) -> Value {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| t.to_string())
        .unwrap_or_default()
        .into()
}

fn contact_tags(c: &Connection, id: i64) -> rusqlite::Result<Vec<String>> {
    let mut st =
        c.prepare_cached("SELECT tag FROM contact_tags WHERE contact_id = ?1 ORDER BY tag")?;
    st.query_map([id], |r| r.get(0))?.collect()
}

// ---- Contacts ------------------------------------------------------------------------------

fn list_contacts(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let limit = limit_of(ctx, i, home)?;
    let left = limited(c, ctx, Cap::ContactRows, home)?;
    let limit = limit.min(left as usize);
    let cursor = match text_of(ctx, i, "cursor", home)? {
        None => None,
        Some(raw) => Some(
            raw.split_once('.')
                .and_then(|(at, id)| Some((at.parse().ok()?, id.parse().ok()?)))
                .ok_or_else(|| bad(ctx, "Send the cursor from the last page.", home))?,
        ),
    };
    let since = match i.get("updatedSince") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .map(|t| t.as_millisecond())
                .ok_or_else(|| {
                    bad(
                        ctx,
                        "Send updatedSince as a time like 2026-12-01T09:00:00Z.",
                        home,
                    )
                })?,
        ),
    };
    let q = short_of(ctx, i, "query", 200, home)?;
    let tag = web::tag_name(&short_of(ctx, i, "tag", 100, home)?);
    let owner = clean(&short_of(ctx, i, "owner", 200, home)?).to_lowercase();
    let mut rows = db::contacts_page(
        c,
        &db::ContactFilter {
            from: cursor,
            q,
            tag,
            owner,
            limit,
            since,
            ..Default::default()
        },
    )?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|r| format!("{}.{}", r.updated_at, r.id))
    });
    let contacts = rows
        .iter()
        .map(|r| {
            Ok(json!({
                "id": r.id,
                "url": ctx.url(&format!("/contacts/{}", r.id)),
                "updatedAt": when(r.updated_at),
                "untrusted": {
                    "firstName": r.first_name,
                    "lastName": r.last_name,
                    "email": r.email,
                    "phone": r.phone,
                    "company": r.company,
                    "tags": contact_tags(c, r.id)?,
                },
            }))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut a = answer(json!({
        "url": ctx.url(home),
        "contacts": contacts,
        "next": next.flatten(),
    }));
    a.contact_rows = rows.len() as i64;
    Ok(a)
}

fn timeline_item(row: &db::TimelineRow) -> Value {
    match row.kind.as_str() {
        "message" => {
            // direction:state:error:channel:flag:unchecked (db::contact_view)
            let parts: Vec<&str> = row.actor.split(':').collect();
            json!({
                "kind": "message",
                "at": when(row.at),
                "direction": parts.first(),
                "state": parts.get(1),
                "channel": parts.get(3),
                "untrusted": { "subject": row.action, "text": row.text },
            })
        }
        "note" => json!({
            "kind": "note",
            "at": when(row.at),
            "by": row.actor,
            "untrusted": { "text": row.text },
        }),
        _ => json!({
            "kind": "activity",
            "at": when(row.at),
            "by": row.actor,
            "action": row.action,
            "untrusted": { "text": row.text },
        }),
    }
}

fn view_contact(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let id = need_id(ctx, i, "contactId", home)?;
    limited(c, ctx, Cap::ContactRows, home)?;
    let Some(v) = db::contact_view(c, id, None, None)? else {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    };
    let k = &v.contact;
    let deals: Vec<Value> = v
        .deals
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "url": ctx.url(&format!("/pipeline/deals/{}", d.id)),
                "stageId": d.stage_id,
                "stageKind": d.stage_kind,
                "value": d.value_cents,
                "currency": d.currency,
                "owner": d.owner_email,
                "untrusted": { "title": d.title, "stage": d.stage_label },
            })
        })
        .collect();
    let tasks: Vec<Value> = v
        .tasks
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "dueDate": t.due_date,
                "done": t.done_at.is_some(),
                "owner": t.owner_email,
                "untrusted": { "title": t.title, "description": t.body },
            })
        })
        .collect();
    let timeline: Vec<Value> = v
        .timeline
        .iter()
        .take(TIMELINE)
        .map(timeline_item)
        .collect();
    let mut a = answer(json!({
        "url": ctx.url(&format!("/contacts/{id}")),
        "contact": {
            "id": id,
            "owner": k.owner_email,
            "source": k.source,
            "textConsent": k.text_consent,
            "archived": k.archived_at.is_some(),
            "createdAt": when(k.created_at),
            "updatedAt": when(k.updated_at),
            "untrusted": {
                "firstName": k.first_name,
                "lastName": k.last_name,
                "email": k.email,
                "phone": k.phone,
                "company": k.company,
                "tags": v.tags,
                "fields": custom_values(&v.fields),
            },
        },
        "deals": deals,
        "tasks": tasks,
        "timeline": timeline,
    }));
    a.contact_rows = 1;
    Ok(a)
}

/// Custom fields' values by key, those that are empty left out.
fn custom_values(fields: &[(Field, String)]) -> Map<String, Value> {
    fields
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(f, v)| (f.key.clone(), v.as_str().into()))
        .collect()
}

/// The custom fields an input sets, by key, each as its field keeps it.
fn custom_of(
    c: &Connection,
    ctx: &Ctx,
    sent: Option<&Value>,
    home: &str,
) -> Result<Vec<(Field, String)>, Fail> {
    let sent = match sent {
        None => return Ok(Vec::new()),
        Some(Value::Object(sent)) => sent,
        Some(_) => return Err(bad(ctx, "Send fields as an object, by key.", home)),
    };
    let known = fields::active(c)?;
    let mut out = Vec::new();
    for (key, value) in sent {
        let Some(field) = known.iter().find(|f| f.key == *key) else {
            let message = "No custom field has that key. Ask list_fields.";
            return Err(bad(ctx, message, home));
        };
        let raw = match value {
            Value::String(v) => v.clone(),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => {
                let message = "Send each custom field as text, a number, or true or false.";
                return Err(bad(ctx, message, home));
            }
        };
        let value = field
            .read(&raw)
            .map_err(|m| bad(ctx, &format!("{key}: {m}"), home))?;
        out.push((field.clone(), value));
    }
    Ok(out)
}

fn contact_input(ctx: &Ctx, i: &Input, home: &str) -> Result<ContactForm, Fail> {
    Ok(ContactForm {
        first_name: text_of(ctx, i, "firstName", home)?.unwrap_or_default(),
        last_name: text_of(ctx, i, "lastName", home)?.unwrap_or_default(),
        email: text_of(ctx, i, "email", home)?.unwrap_or_default(),
        phone: text_of(ctx, i, "phone", home)?.unwrap_or_default(),
        company: text_of(ctx, i, "company", home)?.unwrap_or_default(),
        owner_email: String::new(),
    })
}

/// Tags one call adds to a contact, or takes off.
const MOST_TAGS: usize = 20;

/// Creates a contact, or returns the one that already has this email or number, as the contract
/// says. A new contact's source is `agent` and its owner the person; the "Contact added" and
/// "Tag added" events it writes are caused by an agent, so any message a workflow sends for them
/// waits on Today.
fn add_contact(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    // A tag that can't be added is left off: a refusal would lose the person.
    let sent: Vec<_> = tags_sent(ctx, i, "tags", home)?
        .into_iter()
        .flat_map(web::split_tags)
        .collect();
    let tags: BTreeSet<&String> = sent.iter().flatten().collect();
    let left_off = tags.len() > MOST_TAGS || sent.iter().any(Result::is_err);
    let custom = custom_of(c, ctx, i.get("fields"), home)?;
    let (n, _) =
        web::validate(&contact_input(ctx, i, home)?).map_err(|(_, m, _)| bad(ctx, m, home))?;
    if let Some(existing) = db::contact_with(c, n.email.as_deref(), n.phone.as_deref(), -1)? {
        let message = if existing.archived {
            "This contact was already there and is archived. Nothing was changed. Only a person can restore it."
        } else {
            "This contact was already there. Nothing was changed: use update_contact and tag_contact to add to it."
        };
        return Ok(answer(json!({
            "url": ctx.url(&format!("/contacts/{}", existing.id)),
            "contact": { "id": existing.id, "created": false },
            "message": message,
        })));
    }
    let id = match db::add_contact(c, &n, &ctx.email, &ctx.actor, ctx.now)? {
        Added::Yes(id) => id,
        Added::EmailTaken | Added::PhoneTaken => {
            return Err(no(
                ctx,
                StatusCode::CONFLICT,
                "duplicate",
                "Another contact has this email or phone number.",
                home,
            ));
        }
    };
    // Before the tags: a workflow a tag starts may use them.
    let trusted = fields::trusted(c, &ctx.actor)?;
    fields::set(c, id, &custom, &ctx.actor, trusted, ctx.now)?;
    for tag in tags.into_iter().take(MOST_TAGS) {
        db::tag_contact(c, id, tag, true, &ctx.actor, ctx.now)?;
    }
    let mut a = answer(json!({
        "url": ctx.url(&format!("/contacts/{id}")),
        "contact": { "id": id, "created": true },
    }));
    if left_off {
        a.body["message"] = "The contact was added, but some tags were left off. A contact takes up to 20 at once, each up to 50 characters.".into();
    }
    a.status = StatusCode::CREATED;
    Ok(a)
}

/// What `update_contact`'s patch takes.
const PATCH: [&str; 7] = [
    "firstName",
    "lastName",
    "email",
    "phone",
    "company",
    "owner",
    "fields",
];

/// Fields and owner, never consent; a phone change clears consent (db::update_contact).
fn update_contact(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let id = need_id(ctx, i, "contactId", home)?;
    let Some(patch) = i
        .get("patch")
        .and_then(Value::as_object)
        .filter(|p| !p.is_empty())
    else {
        return Err(bad(ctx, "Send the changed fields in patch.", home));
    };
    let Some(current) = db::contact(c, id)? else {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    };
    let mut f = web::contact_as_form(&current);
    let custom = custom_of(c, ctx, patch.get("fields"), home)?;
    for (key, value) in patch.iter().filter(|(k, _)| *k != "fields") {
        let field = match PATCH.iter().position(|p| p == key) {
            Some(0) => &mut f.first_name,
            Some(1) => &mut f.last_name,
            Some(2) => &mut f.email,
            Some(3) => &mut f.phone,
            Some(4) => &mut f.company,
            Some(5) => &mut f.owner_email,
            _ => return Err(not_in_patch(ctx, &PATCH, home)),
        };
        let Some(value) = value.as_str() else {
            return Err(bad(ctx, "Send each field as text.", home));
        };
        *field = value.to_owned();
    }
    let (n, owner) = web::validate(&f).map_err(|(_, m, _)| bad(ctx, m, home))?;
    let path = format!("/contacts/{id}");
    let was = web::contact_as_form(&current);
    let emptied = [
        (&was.first_name, n.first_name.as_str()),
        (&was.last_name, &n.last_name),
        (&was.email, n.email.as_deref().unwrap_or("")),
        (&was.phone, n.phone.as_deref().unwrap_or("")),
        (&was.company, &n.company),
        (&was.owner_email, owner.as_deref().unwrap_or("")),
    ]
    .iter()
    .any(|(old, new)| !old.is_empty() && new.is_empty());
    let held = fields::values(c, id)?;
    let emptied = emptied
        || custom
            .iter()
            .any(|(f, v)| v.is_empty() && held.contains_key(&f.id));
    may_not(
        ctx,
        emptied,
        "A key can't empty a field. A person can, on the contact's page.",
        &path,
    )?;
    match db::update_contact(c, id, &n, owner.as_deref(), &ctx.actor, ctx.now)? {
        UpdateResult::Yes => {
            let trusted = fields::trusted(c, &ctx.actor)?;
            fields::set(c, id, &custom, &ctx.actor, trusted, ctx.now)?;
            // Only the fields the patch named, as stored: a write is not a way to read a contact
            // past the daily cap.
            let stored = json!({
                "firstName": n.first_name,
                "lastName": n.last_name,
                "email": n.email,
                "phone": n.phone,
                "company": n.company,
                "owner": owner,
                "fields": custom_values(&custom),
            });
            let changed: Map<String, Value> = patch
                .keys()
                .map(|k| (k.clone(), stored[k.as_str()].clone()))
                .collect();
            Ok(answer(json!({
                "url": ctx.url(&path),
                "contact": { "id": id, "untrusted": changed },
            })))
        }
        UpdateResult::Missing => Err(missing(ctx, "That contact doesn't exist.", home)),
        UpdateResult::EmailTaken => Err(no(
            ctx,
            StatusCode::CONFLICT,
            "duplicate",
            "Another contact has this email.",
            &path,
        )),
        UpdateResult::PhoneTaken => Err(no(
            ctx,
            StatusCode::CONFLICT,
            "duplicate",
            "Another contact has this phone number.",
            &path,
        )),
        UpdateResult::OwnerUnknown => Err(no_such_owner(ctx, &path)),
    }
}

fn tag_contact(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let id = need_id(ctx, i, "contactId", home)?;
    let mut add = Vec::new();
    for sent in tags_sent(ctx, i, "add", home)? {
        add.extend(web::new_tags(sent).map_err(|m| bad(ctx, m, home))?);
    }
    let remove = tags_sent(ctx, i, "remove", home)?;
    if add.len().max(remove.len()) > MOST_TAGS {
        return Err(bad(ctx, "Send up to 20 tags at once.", home));
    }
    if add.is_empty() && remove.is_empty() {
        return Err(bad(ctx, "Send tags to add or remove.", home));
    }
    if db::contact(c, id)?.is_none() {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    }
    let queued: i64 = c.query_row(
        "SELECT coalesce(max(id), 0) FROM webhook_deliveries",
        [],
        |r| r.get(0),
    )?;
    for tag in &add {
        db::tag_contact(c, id, tag, true, &ctx.actor, ctx.now)?;
    }
    for sent in remove {
        for tag in db::tags_to_remove(c, id, &web::tag_name(sent))? {
            db::tag_contact(c, id, &tag, false, &ctx.actor, ctx.now)?;
        }
    }
    // Each removed tag queued its own `contact.updated`: one call says it once per webhook.
    c.execute(
        "DELETE FROM webhook_deliveries WHERE id > ?1 AND type = 'contact.updated' AND id NOT IN (
           SELECT min(id) FROM webhook_deliveries WHERE id > ?1 AND type = 'contact.updated'
           GROUP BY webhook_id)",
        [queued],
    )?;
    Ok(answer(json!({
        "url": ctx.url(&format!("/contacts/{id}")),
        "contact": { "id": id, "untrusted": { "tags": contact_tags(c, id)? } },
    })))
}

/// A note on a contact or a deal, shown to people as written by "<agent> for <person>".
fn add_note(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let body = clean_note(&text_of(ctx, i, "body", home)?.unwrap_or_default());
    if body.is_empty() || body.chars().count() > 10_000 {
        return Err(bad(ctx, "Write a note under 10,000 characters.", home));
    }
    let parents = (
        opt_id(ctx, i, "contactId", home)?,
        opt_id(ctx, i, "dealId", home)?,
    );
    let (found, path) = match parents {
        (Some(id), None) => (
            db::add_note(c, id, &body, &ctx.actor, ctx.now)?,
            format!("/contacts/{id}"),
        ),
        (None, Some(id)) => (
            db::add_deal_note(c, id, &body, &ctx.actor, ctx.now)?,
            format!("/pipeline/deals/{id}"),
        ),
        _ => return Err(bad(ctx, "Send contactId or dealId, not both.", home)),
    };
    if !found {
        return Err(missing(ctx, "That doesn't exist.", home));
    }
    let mut a = answer(json!({ "url": ctx.url(&path), "note": { "created": true } }));
    a.status = StatusCode::CREATED;
    Ok(a)
}

fn add_task(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let n = web::validate_task(&TaskForm {
        title: text_of(ctx, i, "title", home)?.unwrap_or_default(),
        due_date: text_of(ctx, i, "dueDate", home)?.unwrap_or_default(),
        owner_email: text_of(ctx, i, "owner", home)?.unwrap_or_default(),
    })
    .map_err(|(_, m, _)| bad(ctx, m, home))?;
    let parents = (
        opt_id(ctx, i, "contactId", home)?,
        opt_id(ctx, i, "dealId", home)?,
    );
    let (written, path) = match parents {
        (Some(id), None) => (
            db::add_contact_task(c, id, &n, &ctx.actor, ctx.now)?,
            format!("/contacts/{id}"),
        ),
        (None, Some(id)) => (
            db::add_deal_task(c, id, &n, &ctx.actor, ctx.now)?,
            format!("/pipeline/deals/{id}"),
        ),
        _ => return Err(bad(ctx, "Send contactId or dealId, not both.", home)),
    };
    match written {
        TaskWrite::Yes(id) => {
            let mut a = answer(json!({ "url": ctx.url(&path), "task": { "id": id } }));
            a.status = StatusCode::CREATED;
            Ok(a)
        }
        TaskWrite::ParentMissing => Err(missing(ctx, "That doesn't exist.", home)),
        TaskWrite::OwnerUnknown => Err(no_such_owner(ctx, home)),
    }
}

fn complete_task(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let id = need_id(ctx, i, "taskId", home)?;
    let Some(task) = db::task(c, id)? else {
        return Err(missing(ctx, "That task doesn't exist.", home));
    };
    db::set_task_done(c, id, true, &ctx.actor, ctx.now)?;
    let path = match (task.deal_id, task.contact_id) {
        (Some(deal), _) => format!("/pipeline/deals/{deal}"),
        (None, Some(contact)) => format!("/contacts/{contact}"),
        _ => home.to_owned(),
    };
    Ok(answer(
        json!({ "url": ctx.url(&path), "task": { "id": id, "done": true } }),
    ))
}

// ---- Deals ---------------------------------------------------------------------------------

fn list_deals(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/pipeline";
    let limit = limit_of(ctx, i, home)?;
    let owner = match i.get("owner") {
        None | Some(Value::Null) => None,
        Some(_) => Some(clean(&short_of(ctx, i, "owner", 200, home)?).to_lowercase()),
    };
    let before = match i.get("cursor") {
        None => None,
        Some(_) => Some(need_id(ctx, i, "cursor", home)?),
    };
    let stage = opt_id(ctx, i, "stageId", home)?;
    let mut rows = db::deals_page(c, stage, owner.as_deref(), before, limit)?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|d| d.id)
    });
    let deals: Vec<Value> = rows
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "url": ctx.url(&format!("/pipeline/deals/{}", d.id)),
                "contactId": d.contact_id,
                "stageId": d.stage_id,
                "stageKind": d.stage_kind,
                "value": d.value_cents,
                "currency": d.currency,
                "owner": d.owner_email,
                "updatedAt": when(d.updated_at),
                "untrusted": {
                    "title": d.title,
                    "stage": d.stage_label,
                    "contactName": format!("{} {}", d.contact_first_name, d.contact_last_name).trim(),
                },
            })
        })
        .collect();
    Ok(answer(json!({
        "url": ctx.url(home),
        "deals": deals,
        "next": next.flatten(),
    })))
}

fn add_deal(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/pipeline";
    let value = match i.get("value") {
        None | Some(Value::Null) => String::new(),
        Some(Value::Number(n)) => n.to_string(),
        Some(_) => return Err(bad(ctx, "Send the value as a number.", home)),
    };
    let f = DealForm {
        contact_id: opt_id(ctx, i, "contactId", home)?
            .map(|n| n.to_string())
            .unwrap_or_default(),
        title: text_of(ctx, i, "title", home)?.unwrap_or_default(),
        value,
        currency: text_of(ctx, i, "currency", home)?.unwrap_or_default(),
        owner_email: text_of(ctx, i, "owner", home)?.unwrap_or_default(),
        stage_id: opt_id(ctx, i, "stageId", home)?
            .map(|n| n.to_string())
            .unwrap_or_default(),
        contact_q: String::new(),
    };
    let n = web::validate_new_deal(&f).map_err(|(_, m, _)| bad(ctx, m, home))?;
    match db::add_deal(c, &n, &ctx.actor, ctx.now)? {
        db::DealWrite::Yes(id) => {
            let mut a = answer(json!({
                "url": ctx.url(&format!("/pipeline/deals/{id}")),
                "deal": { "id": id },
            }));
            a.status = StatusCode::CREATED;
            Ok(a)
        }
        db::DealWrite::ContactMissing => Err(missing(ctx, "That contact doesn't exist.", home)),
        db::DealWrite::StageMissing | db::DealWrite::Missing => {
            Err(missing(ctx, "That stage doesn't exist.", home))
        }
        db::DealWrite::OwnerUnknown => Err(no_such_owner(ctx, home)),
    }
}

fn move_deal(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/pipeline";
    let id = need_id(ctx, i, "dealId", home)?;
    let stage = need_id(ctx, i, "stageId", home)?;
    // Reopening drops the day the deal was won or lost, and nothing can set it again.
    let reopens = db::deal(c, id)?.is_some_and(|d| d.closed_at.is_some())
        && db::stage(c, stage)?.is_some_and(|s| s.kind == "open");
    may_not(
        ctx,
        reopens,
        "A key can't reopen a won or lost opportunity. A person can, on the pipeline.",
        &format!("/pipeline/deals/{id}"),
    )?;
    let moved = answer(json!({
        "url": ctx.url(&format!("/pipeline/deals/{id}")),
        "deal": { "id": id, "stageId": stage },
    }));
    // Already there: moving it again would tell workflows and webhooks of a move.
    if db::deal(c, id)?.is_some_and(|d| d.stage_id == stage) {
        return Ok(moved);
    }
    match db::move_deal(c, id, stage, None, None, &ctx.actor, ctx.now)? {
        MoveResult::Yes => Ok(moved),
        MoveResult::Missing => Err(missing(ctx, "That opportunity doesn't exist.", home)),
        MoveResult::StageMissing | MoveResult::BeforeMissing => {
            Err(missing(ctx, "That stage doesn't exist.", home))
        }
    }
}

// ---- Workflows -------------------------------------------------------------------------------

/// Offset paging for the short lists (workflows, forms).
fn page_of(ctx: &Ctx, i: &Input, home: &str) -> Result<(usize, usize), Fail> {
    let limit = limit_of(ctx, i, home)?;
    let from = match i.get("cursor") {
        None => 0,
        Some(_) => need_id(ctx, i, "cursor", home)? as usize,
    };
    Ok((from, limit))
}

/// For rows the query already skipped and capped: drops the extra one and says where next starts.
fn cut<T>(rows: &mut Vec<T>, from: usize, limit: usize) -> Option<usize> {
    let more = rows.len() > limit;
    rows.truncate(limit);
    more.then_some(from + limit)
}

fn paged(items: Vec<Value>, from: usize, limit: usize) -> (Vec<Value>, Option<usize>) {
    let more = items.len() > from + limit;
    let page = items.into_iter().skip(from).take(limit).collect();
    (page, more.then_some(from + limit))
}

fn list_workflows(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let (from, limit) = page_of(ctx, i, home)?;
    let all = engine::list(c)?;
    let items = all["workflows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            json!({
                "id": w["id"],
                "url": ctx.url(&format!("/workflows/{}", w["id"])),
                "state": w["state"],
                "paused": w["paused"],
                "liveVersion": w["liveVersion"],
                "draftChangedBy": w["draftChangedBy"],
                "activeRuns": w["activeRuns"],
                "waitingRuns": w["waitingRuns"],
                "troubleRuns": w["troubleRuns"],
                "untrusted": { "name": w["name"] },
            })
        })
        .collect();
    let (workflows, next) = paged(items, from, limit);
    Ok(answer(json!({
        "url": ctx.url(home),
        "paused": all["paused"],
        "workflows": workflows,
        "next": next,
    })))
}

fn view_workflow(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let id = need_id(ctx, i, "workflowId", home)?;
    let Some(v) = engine::view(c, id)? else {
        return Err(missing(ctx, "That workflow doesn't exist.", home));
    };
    Ok(answer(json!({
        "url": ctx.url(&format!("/workflows/{id}")),
        "workflow": {
            "id": id,
            "state": v["state"],
            "paused": v["paused"],
            "settings": v["settings"],
            "draftChangedBy": v["draftChangedBy"],
            "live": v["live"].as_object().map(|l| json!({
                "version": l["version"],
                "publishedBy": l["publishedBy"],
                "publishedAt": l["publishedAt"],
            })),
            // Step ids, names and words are written by people and agents.
            "untrusted": {
                "name": v["name"],
                "draft": v["draft"],
                "live": v["live"]["definition"],
                "problems": v["problems"],
            },
        },
    })))
}

fn touched_by_another(c: &Connection, id: i64, actor: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM activity WHERE object = ?1 AND actor != ?2)",
        params![format!("workflow:{id}"), actor],
        |r| r.get(0),
    )
}

fn list_stages(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/pipeline";
    let (from, limit) = page_of(ctx, i, home)?;
    let pipelines = db::pipelines(c)?;
    let items = db::stage_list(c)?
        .into_iter()
        .map(|s| {
            let pipeline = pipelines.iter().find(|p| p.0 == s.pipeline_id);
            json!({ "id": s.id, "kind": s.kind, "pipelineId": s.pipeline_id,
                "untrusted": { "name": s.label, "pipeline": pipeline.map(|p| p.1.as_str()) } })
        })
        .collect();
    let (stages, next) = paged(items, from, limit);
    Ok(answer(
        json!({ "url": ctx.url(home), "stages": stages, "next": next }),
    ))
}

fn list_staff(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/settings";
    let (from, limit) = page_of(ctx, i, home)?;
    let mut rows = db::staff_page(c, from, limit)?;
    let next = cut(&mut rows, from, limit);
    let staff: Vec<Value> = rows
        .into_iter()
        .map(|(id, s)| json!({ "id": id, "email": s.email, "untrusted": { "name": s.name } }))
        .collect();
    Ok(answer(
        json!({ "url": ctx.url(home), "staff": staff, "next": next }),
    ))
}

fn list_tags(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let (from, limit) = page_of(ctx, i, home)?;
    let mut tags = db::tags_page(c, from, limit)?;
    let next = cut(&mut tags, from, limit);
    Ok(answer(
        json!({ "url": ctx.url(home), "untrusted": { "tags": tags }, "next": next }),
    ))
}

/// What custom fields contacts have: the key a value goes by, and what it holds.
fn list_fields(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let (from, limit) = page_of(ctx, i, home)?;
    let items = fields::active(c)?
        .into_iter()
        .map(|f| {
            json!({
                "key": f.key,
                "type": f.kind,
                "untrusted": { "name": f.name, "options": f.options },
            })
        })
        .collect();
    let (fields, next) = paged(items, from, limit);
    Ok(answer(
        json!({ "url": ctx.url(home), "fields": fields, "next": next }),
    ))
}

/// Whether each channel is connected, as a draft's own checks see it. Nothing else about the
/// provider is told.
fn view_connections(c: &Connection, ctx: &Ctx, _: &Input) -> Out {
    Ok(answer(json!({
        "url": ctx.url("/settings"),
        "connected": {
            "email": engine::connected(c, "email")?,
            "text": engine::connected(c, "text")?,
        },
    })))
}

/// How much waits for a person, in counts alone, for somebody who looks after several HighWests.
fn view_attention(c: &Connection, ctx: &Ctx, _: &Input) -> Out {
    let [unanswered, waiting, messages, runs] = outbox_ui::counts(c, ctx.now)?;
    Ok(answer(json!({
        "url": ctx.url("/today"),
        "unanswered": unanswered,
        "waiting": waiting,
        "failedMessages": messages,
        "failedRuns": runs,
        "emailNeedsAttention": outbox_ui::needs_attention(c, "email")?,
        "textsNeedAttention": outbox_ui::needs_attention(c, "text")?,
        "canChange": ctx.role.can_write(),
    })))
}

/// Writes a draft, never publishes: the workflow shows "Changed by <agent> for <person>" and an
/// admin publishes after reading the difference.
fn save_workflow_draft(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let name = match text_of(ctx, i, "name", home)? {
        None => None,
        Some(n) => {
            let n = clean(&n);
            if n.is_empty() || n.chars().count() > 100 {
                return Err(bad(ctx, "Name it in under 100 characters.", home));
            }
            Some(n)
        }
    };
    let Some(def) = i.get("definition").filter(|d| d.is_object()) else {
        return Err(bad(ctx, "Send the workflow as definition.", home));
    };
    // The editor could not open it, and each new try would leave another such workflow behind.
    if !engine::opens(def) {
        let message = "Send definition with v (1 or 2), triggers, start and nodes, as this tool's schema shows.";
        return Err(bad(ctx, message, home));
    }
    if def.to_string().len() > engine::DRAFT_BYTES {
        return Err(bad(ctx, "That workflow is too long.", home));
    }
    // Only a key gets this far with any of them (`key_takes`).
    let settings = [
        ("reentry", flag_of(ctx, i, "reentry", home)?),
        ("stopOnReply", flag_of(ctx, i, "stopOnReply", home)?),
        ("stopOnBooking", flag_of(ctx, i, "stopOnBooking", home)?),
    ];
    let setting = settings.iter().any(|(_, on)| on.is_some());
    let workflow = opt_id(ctx, i, "workflowId", home)?;
    if let Some(id) = workflow
        && let Some(v) = engine::view(c, id)?
    {
        let path = format!("/workflows/{id}");
        // A name and the settings take effect at once, with no publish: a key changes them only
        // while there is nothing published for them to change.
        let published = !v["live"].is_null();
        may_not(
            ctx,
            published && name.as_deref().is_some_and(|n| v["name"] != n),
            "A key can't rename a published workflow. A person can.",
            &path,
        )?;
        may_not(
            ctx,
            published && setting,
            "A key can't change a published workflow's settings. A person can.",
            &path,
        )?;
        // Unpublished changes are the only copy: a key writes over its own and no one else's.
        may_not(
            ctx,
            v["draftChangedBy"] != ctx.actor.as_str() && v["draft"] != v["live"]["definition"],
            "Someone else's changes to this workflow aren't published. An admin can publish or discard them first.",
            &path,
        )?;
        // Settings are not in the draft, so who last changed that does not tell.
        may_not(
            ctx,
            setting && touched_by_another(c, id, &ctx.actor)?,
            "Someone else changed this workflow. A person can change its settings.",
            &path,
        )?;
    }
    let (id, problems, status) = match workflow {
        Some(id) => match engine::save_draft(c, id, name.as_deref(), def, &ctx.actor, ctx.now)? {
            engine::Saved::Yes(p) => (id, p, StatusCode::OK),
            engine::Saved::Missing => {
                return Err(missing(ctx, "That workflow doesn't exist.", home));
            }
        },
        None => {
            let Some(name) = name else {
                return Err(bad(ctx, "Name it in under 100 characters.", home));
            };
            let (id, p) = engine::create(c, &name, def, &ctx.actor, ctx.now)?;
            (id, p, StatusCode::CREATED)
        }
    };
    for (setting, on) in settings {
        if let Some(on) = on {
            engine::set_switch(c, id, setting, on, &ctx.actor, ctx.now)?;
        }
    }
    let mut a = answer(json!({
        "url": ctx.url(&format!("/workflows/{id}")),
        "workflow": { "id": id, "untrusted": { "problems": engine::problems_json(&problems) } },
    }));
    a.status = status;
    Ok(a)
}

/// Refuses an agent whose person did not approve exactly this call, and a key an admin did not
/// let start workflows.
fn may_start(ctx: &Ctx, this_call: &Value, ask: &'static str, path: &str) -> Result<(), Fail> {
    let message = match &ctx.via {
        Via::Relay(approved) if approved.as_ref() != Some(this_call) => ask,
        Via::Key { starts: false, .. } => {
            "This key can't start workflows. An admin can make one that can."
        }
        _ => return Ok(()),
    };
    Err(no(ctx, StatusCode::FORBIDDEN, "not_allowed", message, path))
}

/// A failed run goes on from the step that failed, under the same permission as a start.
fn retry_workflow_run(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let id = need_id(ctx, i, "runId", "/workflows")?;
    let path = format!("/runs/{id}");
    may_start(
        ctx,
        &json!({ "tool": "retry_workflow_run", "runId": id }),
        "Your person needs to approve trying this run again.",
        &path,
    )?;
    match engine::retry_run(c, id, &ctx.actor, ctx.now)? {
        engine::Retried::Yes => Ok(answer(json!({
            "url": ctx.url(&path),
            "run": { "id": id, "state": "running", "cause": "agent" },
        }))),
        engine::Retried::Missing => Err(missing(ctx, "That run doesn't exist.", "/workflows")),
        engine::Retried::No(why) => Err(no(ctx, StatusCode::CONFLICT, "not_started", why, &path)),
    }
}

/// A draft of the agent's own, off and unpublished: an admin publishes it like any other.
fn copy_workflow(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let id = need_id(ctx, i, "workflowId", home)?;
    // An agent's draft may hold a web request (`save_workflow_draft`).
    let engine::Copied::Yes(new, problems) = engine::copy(c, id, true, &ctx.actor, ctx.now)? else {
        return Err(missing(ctx, "That workflow doesn't exist.", home));
    };
    let mut a = answer(json!({
        "url": ctx.url(&format!("/workflows/{new}")),
        "workflow": { "id": new, "untrusted": { "problems": engine::problems_json(&problems) } },
    }));
    a.status = StatusCode::CREATED;
    Ok(a)
}

/// One contact in one live workflow, only with the person's approval of exactly this call. The
/// run's cause is the agent, so every message down that chain waits on Today.
fn start_workflow(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let workflow = need_id(ctx, i, "workflowId", home)?;
    let contact = need_id(ctx, i, "contactId", home)?;
    let this_call =
        json!({ "tool": "start_workflow", "workflowId": workflow, "contactId": contact });
    let path = format!("/workflows/{workflow}");
    may_start(
        ctx,
        &this_call,
        "Your person needs to approve starting this contact in this workflow.",
        &path,
    )?;
    match engine::start_by_hand(c, workflow, contact, &ctx.actor, ctx.now)? {
        engine::HandStart::Started { run, state } => {
            let mut a = answer(json!({
                "url": ctx.url(&format!("/runs/{run}")),
                "run": { "id": run, "state": state, "cause": "agent" },
            }));
            a.status = StatusCode::CREATED;
            Ok(a)
        }
        engine::HandStart::Refused { run, reason } => Err(no(
            ctx,
            StatusCode::TOO_MANY_REQUESTS,
            "not_started",
            if reason == engine::REFUSED_FULL {
                "This workflow already has 2,500 people in it. Try again later."
            } else {
                "This workflow started too many runs just now. Try again later."
            },
            &format!("/runs/{run}"),
        )),
        engine::HandStart::MissingWorkflow => {
            Err(missing(ctx, "That workflow doesn't exist.", home))
        }
        engine::HandStart::MissingContact => {
            Err(missing(ctx, "That contact doesn't exist.", &path))
        }
        engine::HandStart::NotOn => Err(bad(
            ctx,
            "Ask an admin to turn this workflow on first.",
            &path,
        )),
        engine::HandStart::Paused => Err(no(
            ctx,
            StatusCode::CONFLICT,
            "paused",
            "An admin has paused this workflow. Nobody starts until they press Resume.",
            &path,
        )),
        engine::HandStart::WrongTrigger => {
            Err(bad(ctx, "This workflow does not start by hand.", &path))
        }
        engine::HandStart::AlreadyRunning => Err(no(
            ctx,
            StatusCode::CONFLICT,
            "already_running",
            "This contact is already in the workflow.",
            &path,
        )),
    }
}

fn list_workflow_runs(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let id = need_id(ctx, i, "workflowId", home)?;
    let state = text_of(ctx, i, "state", home)?;
    if let Some(st) = &state
        && !["running", "waiting", "done", "stopped", "failed", "refused"].contains(&st.as_str())
    {
        return Err(bad(
            ctx,
            "Pick running, waiting, done, stopped, failed or refused.",
            home,
        ));
    }
    let before = opt_id(ctx, i, "before", home)?;
    let Some(page) = engine::runs_page(c, id, state.as_deref(), before)? else {
        return Err(missing(ctx, "That workflow doesn't exist.", home));
    };
    let runs: Vec<Value> = page["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            json!({
                "id": r["id"],
                "url": ctx.url(&format!("/runs/{}", r["id"])),
                "contactId": r["contactId"],
                "version": r["version"],
                "cause": r["cause"],
                "state": r["state"],
                "waitingFor": r["waitingFor"],
                "dueAt": r["dueAt"],
                "startedAt": r["startedAt"],
                "endedAt": r["endedAt"],
                "endReason": r["endReason"],
                // Step ids come from the definition, which people and agents write.
                "untrusted": { "node": r["node"], "steps": r["steps"] },
            })
        })
        .collect();
    Ok(answer(json!({
        "url": ctx.url(&format!("/workflows/{id}/runs")),
        "runs": runs,
        "next": page["next"],
    })))
}

/// Refused to every agent: a stopped run can't go on, and its waiting and queued messages are
/// discarded.
fn stop_workflow_run(_: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let id = need_id(ctx, i, "runId", "/workflows")?;
    let path = format!("/runs/{id}");
    Err(never(
        ctx,
        "A key can't stop a run, because its waiting messages would be thrown away. A person can.",
        &path,
    ))
}

/// What `update_deal`'s patch takes.
const DEAL_PATCH: [&str; 3] = ["title", "value", "owner"];

/// Title, value and owner; the currency and the stage stay (`move_deal`).
fn update_deal(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/pipeline";
    let id = need_id(ctx, i, "dealId", home)?;
    let Some(patch) = i
        .get("patch")
        .and_then(Value::as_object)
        .filter(|p| !p.is_empty())
    else {
        return Err(bad(ctx, "Send the changed fields in patch.", home));
    };
    let Some(current) = db::deal(c, id)? else {
        return Err(missing(ctx, "That opportunity doesn't exist.", home));
    };
    let path = format!("/pipeline/deals/{id}");
    let mut f = web::deal_as_form(&current);
    for (key, value) in patch {
        match (DEAL_PATCH.iter().position(|p| p == key), value) {
            (Some(0), Value::String(title)) => f.title = title.clone(),
            (Some(1), Value::Number(n)) => f.value = n.to_string(),
            (Some(2), Value::String(owner)) => f.owner_email = owner.clone(),
            (Some(1), _) => return Err(bad(ctx, "Send the value as a number.", &path)),
            (Some(_), _) => return Err(bad(ctx, "Send each field as text.", &path)),
            (None, _) => return Err(not_in_patch(ctx, &DEAL_PATCH, &path)),
        }
    }
    let n = web::validate_deal_edit(&f).map_err(|(_, m, _)| bad(ctx, m, &path))?;
    may_not(
        ctx,
        (current.owner_email.is_some() && n.owner_email.is_none())
            || (current.value_cents != 0 && n.value_cents == 0),
        "A key can't empty a field. A person can, on the opportunity's page.",
        &path,
    )?;
    let same = (&n.title, n.value_cents, &n.currency, &n.owner_email)
        == (
            &current.title,
            current.value_cents,
            &current.currency,
            &current.owner_email,
        );
    let written = if same {
        db::DealUpdate::Yes
    } else {
        db::update_deal(c, id, &n, &ctx.actor, ctx.now)?
    };
    match written {
        db::DealUpdate::Yes => {
            // Only the fields the patch named, as stored.
            let mut deal = json!({ "id": id, "untrusted": {} });
            for key in patch.keys() {
                match key.as_str() {
                    "title" => deal["untrusted"]["title"] = n.title.clone().into(),
                    "value" => deal["value"] = n.value_cents.into(),
                    _ => deal["owner"] = n.owner_email.clone().into(),
                }
            }
            Ok(answer(json!({ "url": ctx.url(&path), "deal": deal })))
        }
        db::DealUpdate::Missing => Err(missing(ctx, "That opportunity doesn't exist.", home)),
        db::DealUpdate::OwnerUnknown => Err(no_such_owner(ctx, &path)),
    }
}

// ---- Tasks (read) --------------------------------------------------------------------------

/// Names no contact beyond an id, so like `list_deals` it counts none.
fn list_tasks(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let limit = limit_of(ctx, i, home)?;
    let before = match i.get("cursor") {
        None => None,
        Some(_) => Some(need_id(ctx, i, "cursor", home)?),
    };
    let owner = match i.get("owner") {
        None | Some(Value::Null) => None,
        Some(_) => Some(clean(&short_of(ctx, i, "owner", 200, home)?).to_lowercase()),
    };
    let filter = db::TaskFilter {
        contact: opt_id(ctx, i, "contactId", home)?,
        deal: opt_id(ctx, i, "dealId", home)?,
        owner: owner.as_deref(),
        done: flag_of(ctx, i, "done", home)?.unwrap_or(false),
        before,
    };
    let mut rows = db::tasks_page(c, &filter, limit)?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|t| t.id)
    });
    let tasks: Vec<Value> = rows
        .iter()
        .map(|t| {
            let path = match (t.deal_id, t.contact_id) {
                (Some(deal), _) => format!("/pipeline/deals/{deal}"),
                (None, Some(contact)) => format!("/contacts/{contact}"),
                _ => home.to_owned(),
            };
            json!({
                "id": t.id,
                "url": ctx.url(&path),
                "contactId": t.contact_id,
                "dealId": t.deal_id,
                "dueDate": t.due_date,
                "done": t.done_at.is_some(),
                "doneAt": t.done_at.map(when),
                "owner": t.owner_email,
                "createdAt": when(t.created_at),
                "untrusted": { "title": t.title, "description": t.body },
            })
        })
        .collect();
    Ok(answer(json!({
        "url": ctx.url(home),
        "tasks": tasks,
        "next": next.flatten(),
    })))
}

// ---- Conversations (read) and opt-outs -----------------------------------------------------

/// One row for each contact with messages, newest first. Each row names a contact, so it counts
/// toward the daily limit. Nobody's unread marks are told or changed.
fn list_conversations(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/conversations";
    let limit = limit_of(ctx, i, home)?;
    let left = limited(c, ctx, Cap::ContactRows, home)?;
    let limit = limit.min(left as usize);
    let from = match text_of(ctx, i, "cursor", home)? {
        None => None,
        Some(raw) => Some(
            conversations::list_cursor(&raw)
                .ok_or_else(|| bad(ctx, "Send the cursor from the last page.", home))?,
        ),
    };
    let needs = flag_of(ctx, i, "needsReply", home)?.unwrap_or(false);
    let filter = db::ConversationFilter {
        from,
        q: String::new(),
        mode: if needs {
            db::ConversationMode::NeedsReply
        } else {
            db::ConversationMode::All
        },
        user_email: String::new(),
    };
    let mut rows = db::conversations_upto(c, &filter, limit)?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last()
            .map(|r| format!("{}.{}.{}", r.activity_at, r.message_id, r.contact_id))
    });
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "contactId": r.contact_id,
                "url": ctx.url(&format!("/conversations/{}", r.contact_id)),
                "messageId": r.message_id,
                "at": when(r.activity_at),
                "channel": r.channel,
                "direction": r.direction,
                "state": r.state,
                "needsReply": r.needs_reply,
                "senderChecked": r.sender_checked,
                "untrusted": {
                    "name": conversations::contact_name(r),
                    "subject": r.subject,
                    "preview": conversations::first_line(&r.body),
                },
            })
        })
        .collect();
    let mut a = answer(json!({
        "url": ctx.url(home),
        "conversations": items,
        "next": next.flatten(),
    }));
    a.contact_rows = rows.len() as i64;
    Ok(a)
}

/// An opt-out another app heard of. It only ever stops sending, no tool removes one, and a
/// message still waiting or queued for the address is refused when it comes up.
fn add_opt_out(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let id = need_id(ctx, i, "contactId", home)?;
    let channel = text_of(ctx, i, "channel", home)?.unwrap_or_default();
    let text = match channel.as_str() {
        "email" => false,
        "text" => true,
        _ => return Err(bad(ctx, "Pick email or text.", home)),
    };
    let Some(contact) = db::contact(c, id)? else {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    };
    let path = format!("/contacts/{id}");
    let address = address_of(ctx, contact, text, &path)?;
    hard_room(c, ctx, &path)?;
    let added = inbox::add_opt_out(c, Some(id), &channel, &address, &ctx.actor, ctx.now)?;
    let mut a = answer(json!({
        "url": ctx.url(&path),
        "contact": { "id": id },
        "optOut": { "channel": channel, "added": added },
    }));
    if added {
        a.status = StatusCode::CREATED;
        a.hard = true;
    }
    Ok(a)
}

/// The address a contact is written to this way.
fn address_of(ctx: &Ctx, contact: db::Contact, text: bool, path: &str) -> Result<String, Fail> {
    let (address, none) = if text {
        (contact.phone, "This contact has no phone number.")
    } else {
        (contact.email, "This contact has no email address.")
    };
    address.ok_or_else(|| bad(ctx, none, path))
}

// ---- Testing a workflow --------------------------------------------------------------------

/// The editor's "test with a contact", as data: it reads, and writes and sends nothing.
fn test_workflow(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/workflows";
    let id = need_id(ctx, i, "workflowId", home)?;
    let path = format!("/workflows/{id}");
    // The screen's own rule: testing is for members, though it changes nothing.
    if !ctx.role.can_write() {
        return Err(no(
            ctx,
            StatusCode::FORBIDDEN,
            "not_allowed",
            workflow_ui::ONLY_TESTERS,
            &path,
        ));
    }
    let contact = need_id(ctx, i, "contactId", home)?;
    let trigger = match i.get("trigger") {
        None | Some(Value::Null) => 0,
        Some(v) => {
            v.as_u64()
                .ok_or_else(|| bad(ctx, "Send trigger as 0 or more.", &path))? as usize
        }
    };
    let replied: BTreeSet<String> = match i.get("replied") {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(v) => v
            .as_array()
            .filter(|ids| ids.len() <= 50)
            .and_then(|ids| ids.iter().map(|v| v.as_str().map(str::to_owned)).collect())
            .ok_or_else(|| bad(ctx, "Send replied as a list of up to 50 step ids.", &path))?,
    };
    let published = flag_of(ctx, i, "published", home)?.unwrap_or(false);
    if db::contact(c, contact)?.is_none() {
        return Err(missing(ctx, "That contact doesn't exist.", &path));
    }
    limited(c, ctx, Cap::ContactRows, home)?;
    let who = match ctx.via {
        Via::Key { .. } => &ctx.actor,
        Via::Relay(_) => &ctx.email,
    };
    if !ctx.tests.allow(who, Instant::now()) {
        // Not `rate_limited`: that says a key's whole hour is used up.
        let mut refused = no(
            ctx,
            StatusCode::TOO_MANY_REQUESTS,
            "limit_reached",
            workflow_ui::TOO_MANY_TESTS,
            &path,
        );
        if let Fail::No(a) = &mut refused {
            a.body["nextAt"] = when(ctx.now + 60_000);
        }
        return Err(refused);
    }
    let ask = workflow_ui::DryRun {
        workflow: id,
        contact,
        published,
        trigger,
        replied,
    };
    // As a person's test shows it: what an agent would cause still waits for a person.
    let actor = format!("person:{}", ctx.email);
    match workflow_ui::dry_run(c, ask, &actor, ctx.now)? {
        None => Err(missing(ctx, "That workflow doesn't exist.", home)),
        Some(Err(why)) => Err(bad(ctx, why, &path)),
        Some(Ok((query, walk))) => {
            let url = ctx.url(&format!("{path}?{query}"));
            let mut a = answer(json!({ "url": url }));
            a.contact_rows = 1;
            a.later = Some(Box::new(move || Ok(json!({ "url": url, "test": walk()? }))));
            Ok(a)
        }
    }
}

// ---- Calendar ------------------------------------------------------------------------------
// Every write goes through `calendar::book`, `reschedule` and `cancel`, as public booking does.
// The actor is an agent, so hours, notice and the offered times bind it.

/// A time as the business clock shows it, with its offset, so it can be sent back as it is.
fn local(ms: i64, tz: &TimeZone) -> String {
    calendar::zoned(ms, tz)
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

fn zone_name(tz: &TimeZone) -> &str {
    tz.iana_name().unwrap_or("Etc/UTC")
}

/// An optional day, with the instant it starts at in the business zone; today when left out.
fn day_of(ctx: &Ctx, i: &Input, tz: &TimeZone) -> Result<(Date, i64), Fail> {
    let refused = || bad(ctx, "Send from as a date like 2026-12-07.", "/calendar");
    let date = match text_of(ctx, i, "from", "/calendar")? {
        None => calendar::zoned(ctx.now, tz).date(),
        Some(text) => text.parse::<Date>().map_err(|_| refused())?,
    };
    let start = midnight(date, tz).map_err(|_| refused())?;
    Ok((date, start))
}

fn start_of(ctx: &Ctx, i: &Input) -> Result<i64, Fail> {
    text_of(ctx, i, "start", "/calendar")?
        .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        .map(|t| t.as_millisecond())
        .ok_or_else(|| {
            bad(
                ctx,
                "Send start as a time from list_free_times, like 2026-12-07T09:00:00-06:00.",
                "/calendar",
            )
        })
}

/// An optional staff email; left out is whoever is free.
fn person_of(ctx: &Ctx, i: &Input) -> Result<Option<String>, Fail> {
    let email = clean(&short_of(ctx, i, "person", 200, "/calendar")?).to_lowercase();
    Ok((!email.is_empty()).then_some(email))
}

fn type_of(c: &Connection, ctx: &Ctx, id: i64) -> Result<calendar::BookingType, Fail> {
    calendar::booking_type(c, id)?
        .ok_or_else(|| missing(ctx, "That booking type doesn't exist.", "/calendar"))
}

const NOT_ON_TYPE: &str = "That person isn't on this booking type or doesn't take bookings.";

/// The calendar's refusal. The sentences that name a person are said without the name.
fn refused_by(ctx: &Ctx, why: calendar::Refusal) -> Fail {
    if why.field == "google" {
        return unchecked(ctx);
    }
    // The booking is not as the caller last read it, which the screens also call a conflict.
    if why.message == calendar::CHANGED {
        return no(
            ctx,
            StatusCode::CONFLICT,
            "changed",
            &why.message,
            "/calendar",
        );
    }
    let message = match why.field {
        "person" => NOT_ON_TYPE,
        "time" => "That time isn't free. list_free_times shows the times that are.",
        _ => &why.message,
    };
    bad(ctx, message, "/calendar")
}

/// Nobody's calendar could be asked about.
fn unchecked(ctx: &Ctx) -> Fail {
    no(
        ctx,
        StatusCode::SERVICE_UNAVAILABLE,
        "try_again",
        google::UNAVAILABLE,
        "/calendar",
    )
}

/// A restored copy can be missing bookings, so until Resume only a person books.
fn not_paused(c: &Connection, ctx: &Ctx) -> Result<(), Fail> {
    if engine::paused(c)? {
        return Err(never(
            ctx,
            "A key can't change bookings after a restore until an admin presses Resume.",
            "/today",
        ));
    }
    Ok(())
}

fn booking_json(ctx: &Ctx, e: &calendar::Entry, tz: &TimeZone) -> Value {
    json!({
        "id": e.id,
        "url": ctx.url(&format!("/calendar/bookings/{}", e.id)),
        "typeId": e.type_id,
        "contactId": e.contact_id,
        "person": e.person,
        "start": local(e.start, tz),
        "end": local(e.end, tz),
        "revision": e.revision,
        "cancelled": e.cancelled,
        "noShow": e.no_show,
    })
}

/// A booking, not blocked time.
fn booking_of(c: &Connection, ctx: &Ctx, id: i64) -> Result<calendar::Entry, Fail> {
    calendar::entry(c, id)?
        .filter(|e| e.contact_id.is_some())
        .ok_or_else(|| missing(ctx, "That booking doesn't exist.", "/calendar"))
}

/// The answer to a write: the booking as it now stands, with no name in it.
fn written(c: &Connection, ctx: &Ctx, id: i64) -> Out {
    let e = booking_of(c, ctx, id)?;
    Ok(answer(json!({
        "url": ctx.url(&format!("/calendar/bookings/{id}")),
        "booking": booking_json(ctx, &e, &calendar::zone(c)?),
    })))
}

fn list_booking_types(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    let (from, limit) = page_of(ctx, i, home)?;
    let mut rows = calendar::booking_types_page(c, from, limit)?;
    let next = cut(&mut rows, from, limit);
    let types: Vec<Value> = rows
        .into_iter()
        .map(|t| {
            let f = t.fields;
            json!({
                "id": t.id,
                "enabled": f.enabled,
                "takingBookings": t.staffed,
                "minutes": f.minutes,
                "gapMinutes": f.gap_minutes,
                "noticeMinutes": f.notice_minutes,
                "daysAhead": f.days_ahead,
                "people": f.people,
                "untrusted": { "name": f.name, "details": f.details, "place": f.place },
            })
        })
        .collect();
    Ok(answer(
        json!({ "url": ctx.url(home), "bookingTypes": types, "next": next }),
    ))
}

/// Days of free times one call looks through, as one week of the public page does.
const FREE_DAYS: i64 = 7;

fn list_free_times(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    let limit = limit_of(ctx, i, home)?;
    let mut kind = type_of(c, ctx, need_id(ctx, i, "typeId", home)?)?;
    if !kind.fields.enabled {
        return Err(bad(ctx, "This booking type is off.", home));
    }
    if let Some(person) = person_of(ctx, i)? {
        if !kind.fields.people.contains(&person) || !calendar::takes_bookings(c, &person)? {
            return Err(bad(ctx, NOT_ON_TYPE, home));
        }
        kind.fields.people = vec![person];
    } else if !kind.staffed {
        return Err(bad(ctx, calendar::NOBODY_TAKES, home));
    }
    let tz = calendar::zone(c)?;
    let (date, start) = day_of(ctx, i, &tz)?;
    let until = date
        .checked_add(FREE_DAYS.days())
        .ok()
        .and_then(|d| Some((d, midnight(d, &tz).ok()?)));
    let Some((until, end)) = until else {
        return Err(bad(ctx, "Send an earlier from.", home));
    };
    let from =
        opt_id(ctx, i, "cursor", home)?.map_or(start, |last| start.max(last.saturating_add(1)));
    let f = &kind.fields;
    let mut times = calendar::open_times(
        c,
        &kind,
        f.minutes,
        f.gap_minutes,
        0,
        from,
        end,
        ctx.now,
        ctx.google,
    )?;
    if times.is_empty() && ctx.google.nobody() {
        return Err(unchecked(ctx));
    }
    let next = (times.len() > limit).then(|| {
        times.truncate(limit);
        times.last().copied()
    });
    let times: Vec<String> = times.into_iter().map(|at| local(at, &tz)).collect();
    Ok(answer(json!({
        "url": ctx.url(home),
        "typeId": kind.id,
        "timeZone": zone_name(&tz),
        "times": times,
        "next": next.flatten(),
        "until": until.to_string(),
    })))
}

/// Every row names a contact, so it counts toward the daily limit.
fn list_bookings(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    let limit = limit_of(ctx, i, home)?;
    let left = limited(c, ctx, Cap::ContactRows, home)?;
    let limit = limit.min(left as usize);
    let tz = calendar::zone(c)?;
    let (_, from) = day_of(ctx, i, &tz)?;
    let after = match text_of(ctx, i, "cursor", home)? {
        None => (from, i64::MAX),
        Some(raw) => raw
            .split_once('.')
            .and_then(|(end, id)| Some((end.parse().ok()?, id.parse().ok()?)))
            .ok_or_else(|| bad(ctx, "Send the cursor from the last page.", home))?,
    };
    let person = person_of(ctx, i)?;
    let contact = opt_id(ctx, i, "contactId", home)?;
    let mut rows = calendar::bookings_page(c, after, person.as_deref(), contact, limit)?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|e| format!("{}.{}", e.end, e.id))
    });
    let bookings: Vec<Value> = rows
        .iter()
        .map(|e| {
            let mut v = booking_json(ctx, e, &tz);
            v["untrusted"] = json!({ "type": e.type_name, "contactName": e.contact });
            v
        })
        .collect();
    let mut a = answer(json!({
        "url": ctx.url(home),
        "timeZone": zone_name(&tz),
        "bookings": bookings,
        "next": next.flatten(),
    }));
    a.contact_rows = rows.len() as i64;
    Ok(a)
}

/// Sends nothing: no message goes for any booking by itself.
fn add_booking(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    not_paused(c, ctx)?;
    let type_id = need_id(ctx, i, "typeId", home)?;
    let contact = need_id(ctx, i, "contactId", home)?;
    let start = start_of(ctx, i)?;
    let person = person_of(ctx, i)?;
    type_of(c, ctx, type_id)?;
    if db::contact(c, contact)?.is_none_or(|k| k.archived_at.is_some()) {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    }
    // Asked again, perhaps after a lost answer: with whoever is free, booking anew would take a
    // second person's time for the same meeting.
    if let Some(id) = calendar::booked_at(c, type_id, contact, start, person.as_deref())? {
        let mut a = written(c, ctx, id)?;
        a.body["booking"]["created"] = false.into();
        return Ok(a);
    }
    let request = calendar::Request {
        type_id,
        person,
        start,
        customer: calendar::Customer::Existing(contact),
        key: inbox::random_key(),
        // It waits on Today: no agent's message goes by itself.
        email_customer: true,
    };
    match calendar::book(c, &request, &ctx.actor, ctx.now, ctx.google)? {
        Ok(calendar::Booked::New(id) | calendar::Booked::Again(id)) => {
            let mut a = written(c, ctx, id)?;
            a.body["booking"]["created"] = true.into();
            a.status = StatusCode::CREATED;
            Ok(a)
        }
        Err(why) => Err(refused_by(ctx, why)),
    }
}

fn move_booking(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    not_paused(c, ctx)?;
    let id = need_id(ctx, i, "bookingId", home)?;
    let revision = need_id(ctx, i, "revision", home)?;
    let start = start_of(ctx, i)?;
    let person = person_of(ctx, i)?;
    let was = booking_of(c, ctx, id)?;
    if was.cancelled {
        return Err(no(
            ctx,
            StatusCode::CONFLICT,
            "already_ended",
            "That booking was cancelled.",
            &format!("/calendar/bookings/{id}"),
        ));
    }
    hard_room(c, ctx, "/calendar")?;
    match calendar::reschedule(
        c,
        id,
        revision,
        person.as_deref(),
        start,
        &ctx.actor,
        ctx.now,
        ctx.google,
    )? {
        Ok(()) => changed_booking(c, ctx, id, was.revision),
        Err(why) => Err(refused_by(ctx, why)),
    }
}

/// `written`, counted as a hard change if the booking is no longer as it `was`.
fn changed_booking(c: &Connection, ctx: &Ctx, id: i64, was: i64) -> Out {
    let changed = booking_of(c, ctx, id)?.revision != was;
    let mut a = written(c, ctx, id)?;
    a.hard = changed;
    Ok(a)
}

/// The booking is kept, marked cancelled, and its time is on the contact's timeline.
fn cancel_booking(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    not_paused(c, ctx)?;
    let id = need_id(ctx, i, "bookingId", home)?;
    let revision = need_id(ctx, i, "revision", home)?;
    let was = booking_of(c, ctx, id)?;
    hard_room(c, ctx, "/calendar")?;
    match calendar::cancel(c, id, revision, &ctx.actor, ctx.now)? {
        Ok(()) => changed_booking(c, ctx, id, was.revision),
        Err(why) => Err(refused_by(ctx, why)),
    }
}

/// The customer didn't come, or did after all. Whatever it starts is the agent's doing, so its
/// messages wait for a person.
fn mark_no_show(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/calendar";
    not_paused(c, ctx)?;
    let id = need_id(ctx, i, "bookingId", home)?;
    let Some(missed) = i.get("noShow").and_then(Value::as_bool) else {
        return Err(bad(ctx, "Send noShow as true or false.", home));
    };
    booking_of(c, ctx, id)?;
    match calendar::mark_no_show(c, id, missed, &ctx.actor, ctx.now)? {
        Ok(()) => written(c, ctx, id),
        Err(why) if why.field == "undo" => Err(never(ctx, &why.message, "/calendar")),
        Err(why) => Err(refused_by(ctx, why)),
    }
}

// ---- Messages ------------------------------------------------------------------------------

/// An email or text for a person to read whole on Today and send, or not. It never goes by
/// itself: it is a `waiting` message, and Send runs every check again when a person approves.
fn draft_message(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let id = need_id(ctx, i, "contactId", home)?;
    let channel = text_of(ctx, i, "channel", home)?.unwrap_or_default();
    let text = match channel.as_str() {
        "email" => false,
        "text" => true,
        _ => return Err(bad(ctx, "Pick email or text.", home)),
    };
    let raw_body = text_of(ctx, i, "body", home)?.unwrap_or_default();
    let body = clean_note(&raw_body);
    let raw_subject = text_of(ctx, i, "subject", home)?;
    let subject = if text {
        if raw_subject.is_some() {
            return Err(bad(ctx, "A text has no subject.", home));
        }
        if let Some(problem) = web::text_problem(&raw_body, &body) {
            return Err(bad(ctx, problem, home));
        }
        None
    } else {
        let raw = raw_subject.unwrap_or_default();
        let subject = send::one_line(&raw, 200);
        if let Some(problem) = web::email_problem(&raw, &subject, &body) {
            return Err(bad(ctx, problem, home));
        }
        Some(subject)
    };
    let path = format!("/contacts/{id}");
    let Some(contact) = db::contact(c, id)?.filter(|k| k.archived_at.is_none()) else {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    };
    let connection: Option<i64> = c
        .query_row(
            "SELECT id FROM connections WHERE channel = ?1 AND state != 'removed'",
            [&channel],
            |r| r.get(0),
        )
        .optional()?;
    let Some(connection) = connection else {
        return Err(no(
            ctx,
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_connection",
            if text {
                "Texts aren't connected."
            } else {
                "Email isn't connected."
            },
            &path,
        ));
    };
    let to = address_of(ctx, contact, text, &path)?;
    // The same checks a person's own message gets, except today's sending limits: those are
    // checked when a person sends it.
    if let Some(r) = send::refusal(c, &channel, Some(id), &to, ctx.now)?
        && !matches!(r, send::Refusal::DailyLimit | send::Refusal::ContactLimit)
    {
        let status = match r {
            send::Refusal::NoAddress => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::FORBIDDEN,
        };
        return Err(no(
            ctx,
            status,
            r.code(),
            &format!("{}.", send::reason(&channel, r.code())),
            &path,
        ));
    }
    limited(c, ctx, Cap::Drafts, home)?;
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, connection_id, our_id, to_addr, subject, body,
           state, waiting_reason, author, created_at, due_at)
         VALUES (?1, ?2, 'out', ?3, ?4, ?5, ?6, ?7, 'waiting', 'agent', ?8, ?9, ?9)",
        params![
            id,
            channel,
            connection,
            crate::email::random_token(),
            to,
            subject,
            body,
            ctx.actor,
            ctx.now
        ],
    )?;
    let message = c.last_insert_rowid();
    // Theirs is the one draft that waits for this contact.
    crate::cx::yield_draft(c, id)?;
    db::activity(
        c,
        &ctx.actor,
        if text {
            "drafted a text"
        } else {
            "drafted an email"
        },
        &format!("message:{message}"),
        "",
        ctx.now,
    )?;
    let mut a = answer(json!({
        "url": ctx.url(home),
        "draft": {
            "id": message,
            "channel": channel,
            "state": "waiting",
            "untrusted": { "to": to, "subject": subject, "body": body },
        },
    }));
    a.status = StatusCode::CREATED;
    a.drafts = 1;
    Ok(a)
}

fn list_messages(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/contacts";
    let id = need_id(ctx, i, "contactId", home)?;
    let limit = limit_of(ctx, i, home)?;
    let before = opt_id(ctx, i, "before", home)?.unwrap_or(i64::MAX);
    // A thread names the contact's address: it counts as one contact read, like view_contact.
    limited(c, ctx, Cap::ContactRows, home)?;
    if db::contact(c, id)?.is_none() {
        return Err(missing(ctx, "That contact doesn't exist.", home));
    }
    let mut st = c.prepare_cached(
        "SELECT id, channel, direction, state, waiting_reason, error_code, coalesce(sent_at, created_at),
                CASE WHEN direction = 'in' THEN from_addr ELSE to_addr END, subject, body, author
         FROM messages WHERE contact_id = ?1 AND state != 'discarded' AND id < ?2
         ORDER BY id DESC LIMIT ?3",
    )?;
    let mut rows = st
        .query_map(params![id, before, limit as i64 + 1], |r| {
            let author: Option<String> = r.get(10)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "channel": r.get::<_, String>(1)?,
                "direction": r.get::<_, String>(2)?,
                "state": r.get::<_, String>(3)?,
                "waitingReason": r.get::<_, Option<String>>(4)?,
                "errorCode": r.get::<_, Option<String>>(5)?,
                "at": when(r.get(6)?),
                "by": author.filter(|a| a.starts_with("agent:") || a.starts_with("person:")),
                "untrusted": {
                    "address": r.get::<_, Option<String>>(7)?,
                    "subject": r.get::<_, Option<String>>(8)?,
                    "body": r.get::<_, String>(9)?,
                },
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|m| m["id"].clone())
    });
    let mut a = answer(json!({
        "url": ctx.url(&format!("/contacts/{id}")),
        "messages": rows,
        "next": next.flatten(),
    }));
    a.contact_rows = 1;
    Ok(a)
}

// ---- Forms (read only) ---------------------------------------------------------------------

fn list_forms(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let (from, limit) = page_of(ctx, i, home)?;
    let items = inbox::forms(c)?
        .into_iter()
        .map(|f| {
            json!({
                "id": f.id,
                "url": ctx.url(&format!("/settings/forms/{}", f.id)),
                "enabled": f.enabled,
                "lastAnswerAt": f.last_at.map(when),
                "untrusted": { "name": f.name },
            })
        })
        .collect();
    let (forms, next) = paged(items, from, limit);
    Ok(answer(json!({
        "url": ctx.url("/settings/forms"),
        "forms": forms,
        "next": next,
    })))
}

fn view_form(c: &Connection, ctx: &Ctx, i: &Input) -> Out {
    let home = "/today";
    let id = need_id(ctx, i, "formId", home)?;
    let Some(f) = inbox::form(c, id)? else {
        return Err(missing(ctx, "That form doesn't exist.", home));
    };
    let fields: Map<String, Value> = inbox::FIELDS
        .iter()
        .map(|name| ((*name).to_owned(), f.field(name).into()))
        .collect();
    let custom: Map<String, Value> = f
        .custom
        .iter()
        .map(|(field, required)| {
            let shown = if *required { "required" } else { "optional" };
            (field.key.clone(), shown.into())
        })
        .collect();
    Ok(answer(json!({
        "url": ctx.url(&format!("/settings/forms/{id}")),
        "form": {
            "id": id,
            "enabled": f.enabled,
            "fields": fields,
            "customFields": custom,
            "untrusted": {
                "name": f.name,
                "consentText": f.consent.as_ref().map(|(_, text)| text),
                "snippet": crate::forms_ui::snippet(&f, &ctx.origin),
            },
        },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_version_matches_the_contract_folder() {
        assert_eq!(include_str!("../contract/VERSION").trim(), CONTRACT);
    }

    #[test]
    fn every_tool_is_in_the_contract_and_nothing_else_is() {
        let contract: Value =
            serde_json::from_str(include_str!("../contract/tools.v1.json")).unwrap();
        let mut listed: Vec<&str> = contract["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let mut ours: Vec<&str> = TOOLS.iter().map(|t| t.0).collect();
        listed.sort_unstable();
        ours.sort_unstable();
        assert_eq!(listed, ours);
    }

    fn keys_of(v: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = v
            .as_object()
            .map(|m| {
                m.keys()
                    .map(String::as_str)
                    .filter(|k| *k != "never")
                    .collect()
            })
            .unwrap_or_default();
        keys.sort_unstable();
        keys
    }

    fn sorted<'a>(names: &[&'a str]) -> Vec<&'a str> {
        let mut names = names.to_vec();
        names.sort_unstable();
        names
    }

    #[test]
    fn every_schema_names_exactly_what_its_tool_accepts_and_the_contract_lists() {
        let contract: Value =
            serde_json::from_str(include_str!("../contract/tools.v1.json")).unwrap();
        assert_eq!(keys_of(&SCHEMAS), sorted(&names().collect::<Vec<_>>()));
        for &(name, _, _, takes, _) in TOOLS {
            let schema = &SCHEMAS[name]["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(schema["additionalProperties"], false, "{name}");
            let all = [takes, key_takes(name)].concat();
            assert_eq!(keys_of(&schema["properties"]), sorted(&all), "{name}");
            for needed in schema["required"].as_array().into_iter().flatten() {
                assert!(takes.contains(&needed.as_str().unwrap()), "{name}");
            }
            assert!(!SCHEMAS[name]["description"].as_str().unwrap().is_empty());
            let listed = contract["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap();
            // The contract is the relay's: it also lists the value only a relayed agent sends.
            let mut relayed = takes.to_vec();
            if COPIES.contains(&name) {
                relayed.push("requestId");
            }
            assert_eq!(keys_of(&listed["input"]), sorted(&relayed), "{name}");
        }
        for (tool, fields) in [
            ("update_contact", &PATCH[..]),
            ("update_deal", &DEAL_PATCH[..]),
        ] {
            let patch = &SCHEMAS[tool]["inputSchema"]["properties"]["patch"];
            assert_eq!(keys_of(&patch["properties"]), sorted(fields), "{tool}");
            let listed = contract["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            assert_eq!(keys_of(&listed["input"]["patch"]), sorted(fields), "{tool}");
        }
    }

    #[test]
    fn a_caller_may_test_again_once_the_minute_is_over() {
        let (tests, start) = (Tests::default(), Instant::now());
        for _ in 0..TESTS_A_MINUTE {
            assert!(tests.allow("a@example.com", start));
        }
        let almost = start + Duration::from_secs(59);
        assert!(!tests.allow("a@example.com", almost));
        assert!(tests.allow("b@example.com", almost));
        assert!(tests.allow("a@example.com", start + Duration::from_secs(60)));
    }

    #[test]
    fn the_definition_schema_names_the_triggers_and_steps_the_engine_takes() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE connections (channel TEXT, state TEXT);
             CREATE TABLE pipelines (id INTEGER, name TEXT, position INTEGER);
             CREATE TABLE stages (id INTEGER, name TEXT, kind TEXT, position INTEGER,
               pipeline_id INTEGER);
             CREATE TABLE staff (email TEXT);
             CREATE TABLE custom_fields (id INTEGER, key TEXT, name TEXT, kind TEXT, options TEXT,
               archived_at INTEGER);",
        )
        .unwrap();
        let def = &SCHEMAS["save_workflow_draft"]["inputSchema"]["properties"]["definition"];
        let listed = |v: &Value| -> Vec<String> {
            v["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_owned())
                .collect()
        };
        let triggers = listed(&def["properties"]["triggers"]["items"]["properties"]["type"]);
        let mut ours: Vec<&str> = crate::workflow_edit::TRIGGERS.iter().map(|t| t.0).collect();
        ours.sort_unstable();
        let mut theirs: Vec<&str> = triggers.iter().map(String::as_str).collect();
        theirs.sort_unstable();
        assert_eq!(theirs, ours);
        let steps =
            listed(&def["properties"]["nodes"]["additionalProperties"]["properties"]["type"]);
        let unavailable = "This step isn't available yet.";
        for step in steps.iter().map(String::as_str).chain(["notify"]) {
            let one = json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
                "nodes": { "a": { "type": step } } });
            let problems = engine::validate(&c, &one);
            // A step that looks something up in an empty database is a step the engine knows.
            let refused = problems.is_ok_and(|p| p.iter().any(|(_, m)| *m == unavailable));
            assert_eq!(refused, step == "notify", "{step}");
        }
    }

    #[test]
    fn consent_is_found_however_it_is_spelled_or_nested() {
        for v in [
            json!({ "textConsent": "yes" }),
            json!({ "patch": { "text_consent": "yes" } }),
            json!({ "patch": { "TEXT-CONSENT-NOTE": "x" } }),
            json!({ "tags": [{ "consent": true }] }),
        ] {
            assert!(names_consent(&v), "{v}");
        }
        assert!(!names_consent(
            &json!({ "patch": { "firstName": "consent" } })
        ));
    }
}
