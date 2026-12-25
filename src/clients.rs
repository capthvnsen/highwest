//! Settings → Apps → Clients: other HighWests an admin here looks after, with how much in each
//! needs a person. Each is asked with a key of its own that can only read, for counts and nothing
//! else (`view_attention`), and only at the address the admin typed. What it answers is untrusted:
//! numbers and yes or no are kept, never words.

use crate::auth::{Person, Role};
use crate::email::SealKey;
use crate::email_ui::{Typed, admin_only, needs_secret, problem_notice};
use crate::web::{actor_of, ago, clean, icon, oops};
use crate::webhooks::{self, Net};
use crate::{AppState, db, now_ms, origin_of, webhooks_ui};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

type S = State<Arc<AppState>>;
type Posted = Form<HashMap<String, String>>;

pub(crate) const HOME: &str = "/settings/clients";
const NEW: &str = "/settings/clients/new";
const PLUS: &str = "M12 5v14M5 12h14";
const MOST: i64 = 50;
/// An answer this new is shown without asking again.
const FRESH: i64 = 30_000;
/// One request, from the name lookup to the last byte.
const TOTAL: Duration = Duration::from_secs(6);
/// How long the page waits for answers before it shows the last ones it has.
const WAIT: Duration = Duration::from_secs(4);
const MAX_ANSWER: u64 = 64 * 1024;
/// Requests at once, whoever opened the page.
static SLOTS: Semaphore = Semaphore::const_new(4);

const NO_SECRET: &str = "Clients can't be added on this server yet.";
const ADDRESS: &str = "Use its https address, like https://crm.example.com, with nothing after it.";

// ---- What a client says ---------------------------------------------------------------------

/// The answer of `view_attention`, as the other HighWest gives it and as it is kept.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    unanswered: i64,
    waiting: i64,
    failed_messages: i64,
    failed_runs: i64,
    email_needs_attention: bool,
    texts_need_attention: bool,
    can_change: bool,
}

impl Counts {
    /// What needs a person now, in words, the most pressing first.
    fn needs(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.email_needs_attention {
            out.push("Email needs attention".to_owned());
        }
        if self.texts_need_attention {
            out.push("Texts need attention".to_owned());
        }
        for (n, one, many) in [
            (
                self.unanswered,
                "unanswered conversation",
                "unanswered conversations",
            ),
            (
                self.waiting,
                "message waiting for approval",
                "messages waiting for approval",
            ),
            (self.failed_messages, "failed message", "failed messages"),
            (
                self.failed_runs,
                "failed workflow run",
                "failed workflow runs",
            ),
        ] {
            if n > 0 {
                out.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        }
        out
    }

    fn total(&self) -> i64 {
        self.unanswered
            + self.waiting
            + self.failed_messages
            + self.failed_runs
            + i64::from(self.email_needs_attention)
            + i64::from(self.texts_need_attention)
    }
}

/// Reads an answer, or the code of what is wrong with it.
fn read(status: u16, body: &str) -> Result<Counts, &'static str> {
    let error = || {
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        body["error"].as_str().unwrap_or("").to_owned()
    };
    match status {
        200 => {
            let mut counts: Counts = serde_json::from_str(body).map_err(|_| "strange")?;
            for n in [
                &mut counts.unanswered,
                &mut counts.waiting,
                &mut counts.failed_messages,
                &mut counts.failed_runs,
            ] {
                *n = (*n).clamp(0, 1_000_000);
            }
            Ok(counts)
        }
        401 => Err("key"),
        404 if error() == "unknown_tool" => Err("old"),
        404 if error() == "not_found" => Err("off"),
        429 => Err("busy"),
        _ => Err("strange"),
    }
}

fn problem_words(code: &str) -> &'static str {
    match code {
        "old" => "Update this one to see it here.",
        "key" => "Its key no longer works. Remove it here, then add it again with a new key.",
        "off" => "Keys are turned off there.",
        "busy" => "It was asked too often. It answers again within the hour.",
        "strange" => "What answers at this address isn't a HighWest.",
        "writes" => {
            "Its key can change things there. Revoke that key there, remove it here and add it again with one that can only read."
        }
        "seal" => "Its key can't be read any more. Remove it here, then add it again.",
        _ => "It can't be reached.",
    }
}

/// Asks one HighWest, blocking: only the address given, with no redirect, as webhooks are sent.
fn ask(net: &Net, own: &[String], url: &str, key: &str) -> Result<Counts, &'static str> {
    const AWAY: &str = "away";
    let started = Instant::now();
    let url = format!("{url}/api/v1/view_attention");
    let host = webhooks::host_of(&url, own).map_err(|_| AWAY)?;
    let most = 3 * MAX_ANSWER as usize;
    let (agent, url) = webhooks::pinned(net, &host, &url, started, most).map_err(|_| AWAY)?;
    let sent = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .send_string("{}");
    let answer = match sent {
        Ok(answer) | Err(ureq::Error::Status(_, answer)) => answer,
        Err(_) => return Err(AWAY),
    };
    let (status, mut body) = (answer.status(), Vec::new());
    answer
        .into_reader()
        .take(MAX_ANSWER)
        .read_to_end(&mut body)
        .map_err(|_| AWAY)?;
    read(status, &String::from_utf8_lossy(&body))
}

/// The same off the server's own threads, a few at a time.
async fn answer_of(s: &AppState, url: String, key: String) -> Result<Counts, &'static str> {
    let mut net = s.hooks.net.clone();
    net.total = net.total.min(TOTAL);
    let own = webhooks::own_hosts(s);
    let limit = net.total + Duration::from_secs(1);
    let Ok(slot) = SLOTS.acquire().await else {
        return Err("away");
    };
    // The slot goes with the thread: a name lookup that hangs still counts as one of the few.
    let asked = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        ask(&net, &own, &url, &key)
    });
    match tokio::time::timeout(limit, asked).await {
        Ok(Ok(answer)) => answer,
        _ => Err("away"),
    }
}

// ---- The store ------------------------------------------------------------------------------

struct Client {
    id: i64,
    url: String,
    name: String,
    seen_at: i64,
    counts: Option<Counts>,
    problem: Option<String>,
}

impl Client {
    /// Who needs a person first, then who can't be seen, then the rest.
    fn order(&self) -> (u8, i64, String) {
        let total = self.counts.as_ref().map_or(0, Counts::total);
        let group = match (total > 0, self.problem.is_some()) {
            (true, _) => 0,
            (false, true) => 1,
            (false, false) => 2,
        };
        (group, -total, self.name.to_lowercase())
    }
}

fn label(id: i64) -> String {
    format!("client:{id}")
}

pub(crate) fn any(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS (SELECT 1 FROM clients)", [], |r| r.get(0))
}

fn all(c: &Connection) -> rusqlite::Result<Vec<Client>> {
    let mut st = c.prepare("SELECT id, url, name, seen_at, answer, problem FROM clients")?;
    let mut clients = st
        .query_map([], |r| {
            let answer: Option<String> = r.get(4)?;
            Ok(Client {
                id: r.get(0)?,
                url: r.get(1)?,
                name: r.get(2)?,
                seen_at: r.get(3)?,
                counts: answer.and_then(|a| serde_json::from_str(&a).ok()),
                problem: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    clients.sort_by_cached_key(Client::order);
    Ok(clients)
}

/// Keeps an answer. Without one the old counts go: they would read as what needs a person now.
fn keep(
    c: &Connection,
    id: i64,
    answer: &Result<Counts, &'static str>,
    now: i64,
) -> rusqlite::Result<()> {
    let (counts, problem) = match answer {
        Ok(counts) if counts.can_change => (Some(counts), Some("writes")),
        Ok(counts) => (Some(counts), None),
        Err(problem) => (None, Some(*problem)),
    };
    let seen = counts.is_some() || problem == Some("old");
    c.execute(
        "UPDATE clients SET answer = ?1, problem = ?2, seen_at = CASE WHEN ?3 THEN ?4 ELSE seen_at END
         WHERE id = ?5",
        params![
            counts.and_then(|counts| serde_json::to_string(counts).ok()),
            problem,
            seen,
            now,
            id
        ],
    )?;
    Ok(())
}

enum Added {
    Yes,
    Taken,
    Full,
}

fn insert(
    c: &Connection,
    (url, name, key): (&str, &str, &str),
    seal: &SealKey,
    answer: &Result<Counts, &'static str>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Added> {
    let tx = db::unit(c)?;
    let count: i64 = tx.query_row("SELECT count(*) FROM clients", [], |r| r.get(0))?;
    if count >= MOST {
        return Ok(Added::Full);
    }
    let made = tx.execute(
        "INSERT INTO clients (url, name, key_sealed, added_by, created_at, asked_at, seen_at)
         VALUES (?1, ?2, x'00', ?3, ?4, ?4, ?4) ON CONFLICT (url) DO NOTHING",
        params![url, name, actor, now],
    )?;
    if made == 0 {
        return Ok(Added::Taken);
    }
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE clients SET key_sealed = ?1 WHERE id = ?2",
        params![seal.seal_as(&label(id), key.as_bytes()), id],
    )?;
    keep(&tx, id, answer, now)?;
    db::activity(&tx, actor, "added a client", "settings", name, now)?;
    tx.commit()?;
    Ok(Added::Yes)
}

/// Asks everyone whose answer is not fresh, and waits a little for the answers. One that comes
/// later is kept for the next time the page is opened.
async fn refresh(s: &Arc<AppState>, seal: &SealKey) -> Result<(), db::DbError> {
    let now = now_ms();
    let due = s.db.call(move |c| {
        c.prepare("UPDATE clients SET asked_at = ?1 WHERE abs(?1 - asked_at) > ?2 RETURNING id, url, key_sealed")?
            .query_map([now, FRESH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(i64, String, Vec<u8>)>>>()
    });
    let mut asked = Vec::new();
    for (id, url, sealed) in due.await? {
        let key = seal.unseal_as(&label(id), &sealed);
        let key = key.and_then(|key| String::from_utf8(key).ok());
        let s = s.clone();
        asked.push(tokio::spawn(async move {
            let answer = match key {
                Some(key) => answer_of(&s, url, key).await,
                None => Err("seal"),
            };
            // Nobody is left to tell when this fails; the next visit asks again.
            let _ = s.db.call(move |c| keep(c, id, &answer, now_ms())).await;
        }));
    }
    let answers = async {
        for one in asked {
            let _ = one.await;
        }
    };
    let _ = tokio::time::timeout(WAIT, answers).await;
    Ok(())
}

// ---- Pages ----------------------------------------------------------------------------------

fn page(me: &Person, h: &HeaderMap, here: (&str, &str), body: Markup) -> Response {
    webhooks_ui::page(me, h, here, body).into_response()
}

fn row(client: &Client, now: i64) -> Markup {
    let needs = client.counts.as_ref().map(Counts::needs);
    html! {
        div.row {
            div.row-main {
                span.row-title {
                    a href=(client.url) target="_blank" rel="noopener noreferrer" { (client.name) }
                }
                @if let Some(needs) = &needs {
                    span.row-sub.row-to { @if needs.is_empty() { "Nothing needs a person." } @else { (needs.join(", ")) } }
                }
                @if let Some(problem) = &client.problem { span.row-sub.row-to { (problem_words(problem)) } }
                span.row-sub.row-to { "Last seen " (ago(now, client.seen_at).to_lowercase()) }
            }
            div.row-end {
                a.btn.btn-sm href=(format!("{HOME}/{}/remove", client.id)) aria-label=(format!("Remove {}", client.name)) { "Remove" }
            }
        }
    }
}

pub async fn clients_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    if let Some(seal) = &s.seal
        && refresh(&s, seal).await.is_err()
    {
        return oops();
    }
    let Ok(clients) = s.db.call(|c| all(c)).await else {
        return oops();
    };
    let now = now_ms();
    let add = html! { a.btn href=(NEW) { (icon(PLUS)) "Add client" } };
    let body = html! {
        main.page.page-form {
            div.page-head.cal-head {
                h1.t-page { "Clients" }
                @if !clients.is_empty() { div.cal-actions { (add) } }
            }
            @if q.contains_key("removed") { p.notice role="status" { "Client removed. Its key still works there until an admin revokes it." } }
            @if clients.is_empty() {
                div.state {
                    h2.t-section { "No clients yet" }
                    p.t-meta { "If you look after other businesses that each have a HighWest of their own, add them to see here which ones need a person." }
                    div.state-actions { (add) }
                }
            } @else {
                div.rows { @for client in &clients { (row(client, now)) } }
                p.t-meta { "Who needs a person comes first. Each is asked when you open this page. This page only reads: to act on something, open that HighWest." }
            }
        }
    };
    page(&me, &h, ("Clients", HOME), body)
}

fn new_markup(me: &Person, h: &HeaderMap, sealed: bool, typed: &Typed) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Add client" } }
            @if !sealed {
                (needs_secret(NO_SECRET, true))
                div { a.btn href=(HOME) { "Back to Clients" } }
            } @else {
                (problem_notice(typed))
                form.stack method="post" action=(HOME) {
                    div.field {
                        label for="name" { "Name" }
                        input.input id="name" name="name" type="text" autocomplete="off" required maxlength="100" value=(typed.get("name")) aria-invalid=[typed.bad("name")];
                    }
                    div.field {
                        label for="url" { "Address of its HighWest" }
                        input.input.mono id="url" name="url" type="text" inputmode="url" autocomplete="off" spellcheck="false" required maxlength="300" placeholder="https://" value=(typed.get("url")) aria-invalid=[typed.bad("url")];
                    }
                    div.field {
                        label for="key" { "Key" }
                        input.input.mono id="key" name="key" type="password" autocomplete="off" required maxlength="200" aria-invalid=[typed.bad("key")] aria-describedby="key-what";
                        p.t-meta id="key-what" { "Make it there, in Settings, Apps, with Read only picked. It is kept sealed and never shown again." }
                    }
                    div.form-actions {
                        button.btn.btn-primary type="submit" { "Add client" }
                        a.btn href=(HOME) { "Cancel" }
                    }
                }
            }
        }
    };
    page(me, h, ("Add client", NEW), body)
}

pub async fn new_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    new_markup(&me, &h, s.seal.is_some(), &Typed::default())
}

/// The name, address and key as typed, checked: or the field and sentence to show.
fn typed_client(
    f: &HashMap<String, String>,
    own: &[String],
) -> Result<(String, String, String), (&'static str, &'static str)> {
    let get = |k: &str| f.get(k).map_or("", String::as_str);
    let name = clean(get("name"));
    if name.is_empty() || name.chars().count() > 100 {
        return Err(("name", "Give it a name of up to 100 characters."));
    }
    let url = origin_of(get("url")).filter(|url| webhooks::host_of(url, &[]).is_ok());
    let url = url.ok_or(("url", ADDRESS))?;
    if webhooks::host_of(&url, own).is_err() {
        return Err(("url", "That is this HighWest's own address."));
    }
    let key = get("key").trim().to_owned();
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    if !key.starts_with("hw_") || key.len() > 200 || !key.bytes().all(plain) {
        return Err(("key", "That isn't a HighWest key. It starts with hw_."));
    }
    Ok((name, url, key))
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
            fields: Some(&f),
        };
        let page = new_markup(&me, &h, true, &typed);
        (StatusCode::UNPROCESSABLE_ENTITY, page).into_response()
    };
    let Some(seal) = s.seal.clone() else {
        return new_markup(&me, &h, false, &Typed::default());
    };
    let (name, url, key) = match typed_client(&f, &webhooks::own_hosts(&s)) {
        Ok(typed) => typed,
        Err(problem) => return refuse(problem),
    };
    let answer = answer_of(&s, url.clone(), key.clone()).await;
    match &answer {
        Ok(counts) if counts.can_change => {
            return refuse((
                "key",
                "That key can change things there. Make one with Read only picked, and revoke this one.",
            ));
        }
        Ok(_) | Err("old") => {}
        Err("key") => {
            return refuse((
                "key",
                "That key doesn't work there. Check it, or make a new one.",
            ));
        }
        Err(problem) => return refuse(("url", problem_words(problem))),
    }
    let actor = actor_of(&me);
    let added = s.db.call(move |c| {
        let client = (url.as_str(), name.as_str(), key.as_str());
        insert(c, client, &seal, &answer, &actor, now_ms())
    });
    match added.await {
        Ok(Added::Yes) => Redirect::to(HOME).into_response(),
        Ok(Added::Taken) => refuse(("url", "That address is already in Clients.")),
        Ok(Added::Full) => refuse(("", "There is room for 50 clients. Remove one first.")),
        Err(_) => oops(),
    }
}

fn name_of(c: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT name FROM clients WHERE id = ?1", [id], |r| r.get(0))
        .optional()
}

pub async fn remove_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let name = match s.db.call(move |c| name_of(c, id)).await {
        Ok(Some(name)) => name,
        Ok(None) => return Redirect::to(HOME).into_response(),
        Err(_) => return oops(),
    };
    let at = format!("{HOME}/{id}/remove");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Remove client" } }
            form.stack method="post" action=(at) {
                p { (name) " is no longer listed here, and its key is forgotten. Nothing changes in its own HighWest." }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Remove client" }
                    a.btn href=(HOME) { "Cancel" }
                }
            }
        }
    };
    page(&me, &h, ("Remove client", &at), body)
}

pub async fn remove(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = actor_of(&me);
    let removed = s.db.call(move |c| {
        let tx = db::unit(c)?;
        if let Some(name) = name_of(&tx, id)? {
            tx.execute("DELETE FROM clients WHERE id = ?1", [id])?;
            db::activity(&tx, &actor, "removed a client", "settings", &name, now_ms())?;
        }
        tx.commit()
    });
    match removed.await {
        Ok(()) => Redirect::to("/settings/clients?removed=1").into_response(),
        Err(_) => oops(),
    }
}
