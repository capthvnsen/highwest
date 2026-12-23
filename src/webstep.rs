//! The "Web request" step: what it may hold, the values saved from an answer, the sealed header
//! values, and the worker that sends it. It reaches the network only through the webhook
//! sender's address rules (`webhooks::host_of` and `webhooks::pinned`).
//!
//! A header value is typed by a person, sealed with the workflow and host it was typed for, and
//! opened only to send it there. Nothing here logs, and nothing here has a `Debug` form.

use crate::db::{self, DbError};
use crate::email::SealKey;
use crate::webhooks::{self, Net, Outcome};
use crate::{AppState, engine, now_ms, send, web};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

pub const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
pub const MAX_HEADERS: usize = 5;
pub const MAX_FIELDS: usize = 20;
pub const MAX_SAVES: usize = 10;
/// Values kept from one post. Their bytes have a bound of their own (`flowhook`).
pub const MAX_POST_SAVES: usize = 20;
/// Room for a full post beside two full web requests.
pub const MAX_WORKFLOW_SAVES: usize = 40;
/// Characters kept of one saved value.
pub const VALUE_CHARS: usize = 150;
/// Characters of a post's value kept whole where it is marked as a link for the team. A longer
/// one is left out: cut short, it would lead somewhere else.
pub const LINK_CHARS: usize = 500;
/// Bytes of saved values one step keeps.
const MAX_OUTPUT: usize = 4096;
/// Bytes of a test answer's fields kept, under the column's bound with the words beside them.
const MAX_EXAMPLE: usize = 3900;
/// Bytes of an answer that are read.
pub const MAX_ANSWER: usize = 64 * 1024;
/// The longest one request may take, name lookup included.
const TOTAL: Duration = Duration::from_secs(10);

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// The waits before each further attempt.
pub const RETRIES: [i64; 3] = [MINUTE, 5 * MINUTE, 30 * MINUTE];
pub const ATTEMPTS: i64 = RETRIES.len() as i64 + 1;
/// Requests in flight in the app, and to one host, so a slow service leaves room for others.
pub const IN_FLIGHT: usize = 4;
const PER_HOST: usize = 2;
pub const PER_WORKFLOW_MINUTE: i64 = 60;
pub const PER_APP_MINUTE: i64 = 120;
pub const PER_APP_DAY: i64 = 10_000;
/// One workflow's share of each of the app's allowances, so it cannot shut out the others.
pub const PER_WORKFLOW_DAY: i64 = PER_APP_DAY / 2;
/// Saved values are cleared this long after their run ended.
const VALUES_KEPT: i64 = 90 * DAY;

pub const UNCONFIRMED: &str = "Couldn't confirm it happened";
const BAD_HEADER: &str = "A header value couldn't be used";
const BAD_ADDRESS: &str = "The address couldn't be used";
/// Marks a failed step none of whose requests ever left; its words alone can't say so.
const NEVER_LEFT: &str = "never_left";

/// The names a web request may use besides saved values.
pub const BUILT_IN: [&str; 7] = [
    "first_name",
    "last_name",
    "company",
    "owner_name",
    "business_name",
    "email",
    "phone",
];

pub const UNSET: &str = "This uses a value that isn't set on every way here.";

// ---- The definition -------------------------------------------------------------------------

/// A name a saved value may have.
pub fn name_ok(name: &str) -> bool {
    (1..=30).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !BUILT_IN.contains(&name)
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// The values a step or a webhook trigger saves: name and where in the answer or the post.
pub fn saves(n: &Value) -> impl Iterator<Item = (&str, &str)> {
    let list = if n["type"] == "web_request" || n["type"] == "webhook" {
        rows(&n["save"])
    } else {
        &[]
    };
    list.iter()
        .filter_map(|s| Some((s["name"].as_str()?, s["path"].as_str()?)))
        .filter(|(name, _)| name_ok(name))
}

/// The values of a post marked "This is a link, shown to your team only".
pub fn team_links(def: &Value) -> Vec<&str> {
    let hook = crate::flowhook::trigger(def);
    hook.into_iter()
        .flat_map(|t| rows(&t["save"]))
        .filter(|s| s["link"] == true)
        .filter_map(|s| s["name"].as_str())
        .collect()
}

/// Everything that saves values in a definition: its triggers and its steps.
fn savers(def: &Value) -> impl Iterator<Item = &Value> {
    let steps = def["nodes"].as_object().into_iter().flatten().map(|n| n.1);
    rows(&def["triggers"]).iter().chain(steps)
}

/// Every value name the workflow saves, as often as it is saved.
pub fn every_save(def: &Value) -> impl Iterator<Item = &str> {
    savers(def).flat_map(|n| saves(n).map(|(name, _)| name))
}

/// Every value name the workflow saves, once each, in order.
pub fn all_names(def: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = every_save(def).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// For every step the first one leads to, the values that are set on every way there. A step's
/// own values count only on its "worked" line, and a trigger's only if every trigger saves them.
pub fn available<'a>(
    def: &'a Value,
    nodes: &'a Map<String, Value>,
    start: &'a str,
) -> HashMap<&'a str, HashSet<&'a str>> {
    let first = rows(&def["triggers"])
        .iter()
        .map(|t| saves(t).map(|(name, _)| name).collect::<HashSet<_>>())
        .reduce(|a, b| &a & &b)
        .unwrap_or_default();
    let mut at: HashMap<&str, HashSet<&str>> = HashMap::from([(start, first)]);
    // Sets only ever shrink once made, so this settles; the bound is for a hand-written loop.
    for _ in 0..=nodes.len() {
        let mut changed = false;
        for (id, n) in nodes {
            let Some(here) = at.get(id.as_str()).cloned() else {
                continue;
            };
            for key in engine::outputs(n) {
                let Some((to, _)) = n[*key].as_str().and_then(|to| nodes.get_key_value(to)) else {
                    continue;
                };
                if to == start {
                    continue;
                }
                let mut there = here.clone();
                if *key == "next" {
                    there.extend(saves(n).map(|(name, _)| name));
                }
                match at.get_mut(to.as_str()) {
                    Some(old) => {
                        let before = old.len();
                        old.retain(|name| there.contains(name));
                        changed |= old.len() != before;
                    }
                    None => {
                        at.insert(to, there);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    at
}

fn names_value(template: &str, name: &str) -> bool {
    template.contains(&format!("{{{name}}}"))
}

/// Whether a template names a saved value that isn't set on every way to its step.
pub fn unset(template: &str, all: &[&str], here: &HashSet<&str>) -> bool {
    all.iter()
        .any(|name| !here.contains(name) && names_value(template, name))
}

/// The template with each of these names filled, so what is left can be checked as before.
/// "x" is in no merge field, so a name wrapped in more braces still reads as unknown.
pub fn filled<'a>(template: &str, names: impl IntoIterator<Item = &'a str>) -> String {
    names.into_iter().fold(template.to_owned(), |t, name| {
        t.replace(&format!("{{{name}}}"), "x")
    })
}

/// What is wrong with a template of a web request, which may also use the email and phone.
fn template_problem(t: &str, all: &[&str], here: &HashSet<&str>) -> Option<&'static str> {
    let known = filled(t, here.iter().copied().chain(["email", "phone"]));
    if !send::unknown_fields(&known) {
        None
    } else if unset(t, all, here) {
        Some(UNSET)
    } else {
        Some(
            "Use only {first_name}, {last_name}, {company}, {owner_name}, {business_name}, {email}, {phone} or a saved value.",
        )
    }
}

/// What is wrong with an address, apart from the values it uses.
pub fn url_problem(url: &str, own: &[String]) -> Option<&'static str> {
    if url.contains('#') {
        return Some("Leave out the # and what follows it.");
    }
    let base = url.split_once('?').map_or(url, |(base, _)| base);
    if base.contains(['{', '}']) {
        return Some("Values can only go after the ? in the address.");
    }
    webhooks::host_of(url, own).err()
}

/// The host a web request step sends to, when its address is one that can be used.
pub fn host(n: &Value) -> Option<String> {
    let url = n["url"].as_str()?;
    url_problem(url, &[])
        .is_none()
        .then(|| webhooks::host_of(url, &[]).unwrap_or_default())
}

/// A header HighWest sets itself or that would change how the request travels.
fn header_refused(name: &str) -> bool {
    // Many servers and proxies read `_` as `-`, so `X_Tent_Identity` is refused too.
    let name = name.to_ascii_lowercase().replace('_', "-");
    [
        "host",
        "content-length",
        "content-type",
        "transfer-encoding",
        "connection",
        "upgrade",
        "te",
        "trailer",
        "expect",
        "cookie",
        "idempotency-key",
    ]
    .contains(&name.as_str())
        || ["proxy-", "x-tent-", "x-bw-"]
            .iter()
            .any(|p| name.starts_with(p))
}

pub fn header_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some("A header name uses letters, numbers and dashes.")
    } else if header_refused(name) {
        Some("HighWest sets that header itself. Choose another.")
    } else {
        None
    }
}

/// One line of ordinary characters: nothing that could start another header.
pub fn header_value_ok(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= 2000
        && value.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// What is wrong with a web request step. `here` holds the values set on every way to it.
pub fn problem(
    c: &Connection,
    workflow: Option<i64>,
    def: &Value,
    id: &str,
    here: &HashSet<&str>,
) -> rusqlite::Result<Option<&'static str>> {
    let n = &def["nodes"][id];
    let all = all_names(def);
    let method = n["method"].as_str().unwrap_or("");
    if !METHODS.contains(&method) {
        return Ok(Some("Pick a method."));
    }
    let url = n["url"].as_str().unwrap_or("").trim();
    if url.is_empty() {
        return Ok(Some("Add the address."));
    }
    if let Some(p) = url_problem(n["url"].as_str().unwrap_or(""), &[]) {
        return Ok(Some(p));
    }
    let query = url.split_once('?').map_or("", |(_, q)| q);
    if let Some(p) = template_problem(query, &all, here) {
        return Ok(Some(p));
    }
    if ["headers", "send", "save"]
        .iter()
        .any(|k| !n[*k].is_null() && !n[*k].is_array())
    {
        return Ok(Some("This step can't be read."));
    }
    let host = host(n).unwrap_or_default();
    let headers = rows(&n["headers"]);
    if headers.len() > MAX_HEADERS {
        return Ok(Some("Use at most 5 headers."));
    }
    let mut seen = HashSet::new();
    for h in headers {
        let name = h["name"].as_str().unwrap_or("");
        if let Some(p) = header_name_problem(name) {
            return Ok(Some(p));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Ok(Some("Use each header name once."));
        }
        let bound = match (h["secret"].as_i64(), workflow) {
            (Some(secret), Some(workflow)) => secret_host(c, secret, workflow)?,
            _ => None,
        };
        match bound {
            None => return Ok(Some("Type a value for each header.")),
            Some(bound) if bound != host => {
                return Ok(Some(
                    "Type each header value again. It was saved for another address.",
                ));
            }
            Some(_) => {}
        }
    }
    let fields = rows(&n["send"]);
    if method == "GET" && !fields.is_empty() {
        return Ok(Some("A GET request can't send fields."));
    }
    if fields.len() > MAX_FIELDS {
        return Ok(Some("Send at most 20 fields."));
    }
    let mut seen = HashSet::new();
    for f in fields {
        let name = f["name"].as_str().unwrap_or("");
        if name.trim().is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control)
        {
            return Ok(Some("Name each field to send, in 64 characters or fewer."));
        }
        if !seen.insert(name) {
            return Ok(Some("Use each field name once."));
        }
        let Some(value) = f["value"].as_str().filter(|v| v.chars().count() <= 500) else {
            return Ok(Some("Keep each field to 500 characters."));
        };
        if let Some(p) = template_problem(value, &all, here) {
            return Ok(Some(p));
        }
    }
    let kept = rows(&n["save"]);
    if kept.len() > MAX_SAVES {
        return Ok(Some("Save at most 10 values from one step."));
    }
    for s in kept {
        if !s["name"].as_str().is_some_and(name_ok) {
            return Ok(Some(
                "Name each saved value with small letters, numbers or _, and not like a contact field.",
            ));
        }
        if !s["path"]
            .as_str()
            .is_some_and(|p| p.starts_with('/') && p.len() <= 200)
        {
            return Ok(Some(
                "Say where in the answer each saved value is, like /id.",
            ));
        }
    }
    let total: Vec<&str> = every_save(def).collect();
    if saves(n).any(|(name, _)| total.iter().filter(|t| **t == name).count() > 1) {
        return Ok(Some("Use each saved value name once."));
    }
    if !kept.is_empty() && total.len() > MAX_WORKFLOW_SAVES {
        return Ok(Some("Keep a workflow to 40 saved values."));
    }
    Ok(None)
}

/// The definition as it may be stored: a header is a name and the number of a sealed value,
/// so a value written in any other way is never kept.
pub fn scrubbed(def: &Value) -> Cow<'_, Value> {
    let has = def["nodes"]
        .as_object()
        .is_some_and(|nodes| nodes.values().any(|n| !n["headers"].is_null()));
    if !has {
        return Cow::Borrowed(def);
    }
    let mut def = def.clone();
    for n in def["nodes"].as_object_mut().into_iter().flatten() {
        let Some(headers) = n.1.get_mut("headers").filter(|h| !h.is_null()) else {
            continue;
        };
        let kept: Vec<Value> = match headers.as_array() {
            Some(list) => list
                .iter()
                .map(|h| {
                    let mut row = Map::new();
                    if let Some(name) = h["name"].as_str() {
                        row.insert("name".into(), name.into());
                    }
                    if let Some(secret) = h["secret"].as_i64() {
                        row.insert("secret".into(), secret.into());
                    }
                    row.into()
                })
                .collect(),
            // Kept as one empty row, which the validator names, instead of silently as none.
            None => vec![json!({})],
        };
        *headers = kept.into();
    }
    Cow::Owned(def)
}

/// A web request step's settings, without its lines: what only an admin may change.
fn settings(n: &Value) -> Option<Value> {
    if n["type"] != "web_request" {
        return None;
    }
    let mut n = n.clone();
    if let Some(n) = n.as_object_mut() {
        n.remove("next");
        n.remove("failed");
    }
    Some(n)
}

/// Whether going from one definition to another adds, changes or removes a web request's
/// settings.
pub fn changed(before: &Value, after: &Value) -> bool {
    let steps = |def: &Value| -> HashMap<String, Value> {
        def["nodes"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, n)| Some((id.clone(), settings(n)?)))
            .collect()
    };
    steps(before) != steps(after)
}

// ---- Sealed header values --------------------------------------------------------------------

fn label(id: i64) -> String {
    format!("workflow_secret:{id}")
}

/// Removes the header values nothing can send any more: neither the draft, the published
/// version nor a version someone is partway through names them.
pub fn drop_replaced(c: &Connection, workflow: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM step_secrets WHERE workflow_id = ?1 AND id NOT IN (
           SELECT t.value FROM (
             SELECT draft AS def FROM workflows WHERE id = ?1
             UNION ALL
             SELECT v.definition FROM workflows w JOIN workflow_versions v ON v.workflow_id = w.id
             WHERE w.id = ?1 AND (v.id = w.live_version_id OR v.id IN (
               SELECT version_id FROM runs WHERE workflow_id = ?1 AND state IN ('running', 'waiting')))
           ) kept, json_tree(kept.def) t
           WHERE t.key = 'secret' AND t.type = 'integer')",
        [workflow],
    )?;
    Ok(())
}

/// Seals a value a person typed, for one workflow and one host. A new value is a new row:
/// published versions keep naming the one they were published with.
pub fn keep_secret(
    c: &Connection,
    key: &SealKey,
    workflow: i64,
    host: &str,
    value: &str,
) -> rusqlite::Result<i64> {
    let tx = db::unit(c)?;
    tx.execute(
        "INSERT INTO step_secrets (workflow_id, host, sealed) VALUES (?1, ?2, x'')",
        params![workflow, host],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE step_secrets SET sealed = ?1 WHERE id = ?2",
        params![key.seal_as(&label(id), value.as_bytes()), id],
    )?;
    tx.commit()?;
    Ok(id)
}

/// The host a sealed value of this workflow was typed for.
pub fn secret_host(c: &Connection, id: i64, workflow: i64) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT host FROM step_secrets WHERE id = ?1 AND workflow_id = ?2",
        params![id, workflow],
        |r| r.get(0),
    )
    .optional()
}

// ---- Values ---------------------------------------------------------------------------------

/// The values the post that started a run, and its steps so far, have saved.
pub fn run_values(c: &Connection, run_id: i64) -> rusqlite::Result<HashMap<String, String>> {
    let kept: Vec<String> = c
        .prepare_cached(
            "SELECT saved FROM (
               SELECT json_extract(e.data, '$.values') AS saved, 0 AS at
                 FROM runs r JOIN events e ON e.id = r.event_id
                 WHERE r.id = ?1 AND e.type = 'webhook'
               UNION ALL
               SELECT output, started_at FROM run_steps WHERE run_id = ?1
             ) WHERE saved IS NOT NULL ORDER BY at",
        )?
        .query_map([run_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(kept
        .iter()
        .filter_map(|o| serde_json::from_str::<HashMap<String, String>>(o).ok())
        .flatten()
        .collect())
}

/// A saved value made safe for a message, a note or a title: as a stranger's merge value, and
/// with no braces, so it is never read as a field itself.
fn message_value(raw: &str, max: usize) -> String {
    send::merge_upto(&raw.replace(['{', '}'], ""), max)
}

/// A value marked as a link, as the team reads it: whole when it is one https address and
/// nothing else, which also rules out braces, spaces, quotes and a name before an `@`.
fn team_value(raw: &str) -> Option<String> {
    let v = raw.trim();
    (v.chars().count() <= LINK_CHARS && crate::design::address_ok(v)).then(|| v.to_owned())
}

/// Whether a step's text takes a saved value, which may be a stranger's words.
pub fn uses_saved(def: &Value, text: &str) -> bool {
    all_names(def).iter().any(|name| names_value(text, name))
}

/// The step as it reads for this run: saved values put into the text of a message, task, note,
/// deal or field, and custom fields into a task, note or deal. In a message the contact's own
/// fields are left for the send path, which treats them as before.
pub fn with_values<'a>(
    c: &Connection,
    run_id: i64,
    def: &Value,
    n: &'a Value,
) -> rusqlite::Result<Cow<'a, Value>> {
    if n["type"] == "send_email" && crate::design::is(n) {
        // Its markup is read before anything is filled in, so its values go beside it.
        let (mut plain, mut out) = (n.clone(), n.clone());
        plain["layout"] = Value::Null;
        out["subject"] = with_values(c, run_id, def, &plain)?["subject"].clone();
        let saved = run_values(c, run_id)?;
        out["saved"] = all_names(def)
            .into_iter()
            .map(|name| {
                let raw = saved.get(name).map_or("", String::as_str);
                (name.to_owned(), Value::from(message_value(raw, 60)))
            })
            .collect::<Map<_, _>>()
            .into();
        return Ok(Cow::Owned(out));
    }
    let keys: &[(&str, usize)] = match n["type"].as_str() {
        Some("send_email" | "alert_team") => &[("subject", 10_000), ("body", 20_000)],
        Some("send_text") => &[("body", 20_000)],
        Some("add_note") => &[("body", 10_000)],
        Some("add_task") => &[("title", 200), ("body", crate::db::TASK_BODY)],
        Some("create_deal") => &[("title", 200)],
        Some("update_field") => &[("value", crate::fields::LONG + 1)],
        _ => return Ok(Cow::Borrowed(n)),
    };
    let names = all_names(def);
    let kind = n["type"].as_str().unwrap_or("");
    let contact = || {
        c.query_row("SELECT contact_id FROM runs WHERE id = ?1", [run_id], |r| {
            r.get::<_, i64>(0)
        })
    };
    let fields = if matches!(kind, "add_note" | "add_task" | "create_deal")
        && keys
            .iter()
            .any(|(key, _)| n[*key].as_str().is_some_and(crate::fields::names_any))
    {
        crate::fields::merged(c, contact()?)?
    } else {
        Vec::new()
    };
    // Only staff read a task or a deal, so it may say whose it is as an alert does.
    let theirs = if matches!(kind, "add_task" | "create_deal")
        && keys
            .iter()
            .any(|(key, _)| n[*key].as_str().is_some_and(|t| t.contains('{')))
        && let Some(contact) = crate::db::contact(c, contact()?)?
    {
        crate::alerts::values(c, run_id, &contact)?
    } else {
        Vec::new()
    };
    if names.is_empty() && fields.is_empty() && theirs.is_empty() {
        return Ok(Cow::Borrowed(n));
    }
    let saved = run_values(c, run_id)?;
    // The team reads a saved value whole; a customer gets no more of one than of a name.
    let max = if kind == "alert_team" {
        VALUE_CHARS
    } else {
        60
    };
    let links = team_links(def);
    let values: Vec<(&str, String)> = names
        .iter()
        .map(|name| {
            let raw = saved.get(*name).map_or("", String::as_str);
            let link = links.contains(name);
            // The two steps only the team reads. Everywhere else the link is dropped below.
            let shown = link && matches!(kind, "alert_team" | "add_task");
            let safe = if let Some(link) = team_value(raw).filter(|_| shown) {
                link
            } else if kind == "update_field" && link {
                // A field reaches messages, which a link for the team never may.
                message_value(raw, LINK_CHARS)
            } else if kind == "update_field" {
                // A field keeps the value whole; what reads it later makes it safe.
                raw.to_owned()
            } else {
                message_value(raw, max)
            };
            (*name, safe)
        })
        .chain(fields.iter().map(|(name, value)| {
            let value = if kind == "add_note" {
                value.clone()
            } else {
                send::one_line(value, 200)
            };
            (name.as_str(), value)
        }))
        // A value the workflow saved goes before a contact's own of the same name.
        .chain(theirs)
        .collect();
    let mut out = n.clone();
    let fill = |n: &mut Value| {
        for (key, most) in keys {
            if let Some(t) = n[*key].as_str() {
                n[*key] = send::render(t, &values)
                    .chars()
                    .take(*most)
                    .collect::<String>()
                    .into();
            }
        }
    };
    fill(&mut out);
    if kind == "update_field" {
        out["more"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .for_each(fill);
    }
    Ok(Cow::Owned(out))
}

/// Whether a saved value of this run is, is not, holds, or is set, compared as plain text.
pub fn holds(c: &Connection, run_id: i64, cond: &Value) -> rusqlite::Result<bool> {
    let saved = run_values(c, run_id)?;
    let have = cond["name"].as_str().and_then(|name| saved.get(name));
    Ok(says(have.map_or("", String::as_str), cond))
}

/// Whether a value passes a condition, compared as plain text whatever its capitals. A true or
/// false answer is kept as yes or no, so a condition may say either.
fn says(have: &str, cond: &Value) -> bool {
    use crate::fields::yes_or_no;
    let have = have.trim().to_lowercase();
    let want = cond["value"].as_str().unwrap_or("").trim().to_lowercase();
    let same = |want: &str| yes_or_no(&have) == yes_or_no(want);
    match cond["op"].as_str().unwrap_or("") {
        "set" => !have.is_empty(),
        "is" => same(&want),
        "not" => !same(&want),
        "contains" => !want.is_empty() && have.contains(&want),
        "one_of" => engine::listed(&want).any(same),
        _ => false,
    }
}

/// Whether a post passes a webhook trigger's "Only when". One without it takes every post.
pub fn passes(trigger: &Value, post: &Value) -> bool {
    let (mode, conds) = crate::workflow_edit::conditions(trigger);
    // A version published before there was an "Only when" may hold other words here, never read.
    if !conds.iter().any(|cond| cond["field"] == "post") {
        return true;
    }
    let holds = |cond: &Value| {
        let have = cond["name"].as_str().and_then(|path| post.pointer(path));
        let have = have.and_then(|v| plain(v, usize::MAX, &[]));
        says(&have.unwrap_or_default(), cond)
    };
    if mode == "all" {
        conds.iter().all(holds)
    } else {
        conds.iter().any(holds)
    }
}

/// Whether text from an answer repeats a header value that was sent: whole, a long part of it,
/// or either in base64.
// shortcut: a service that answers with the value encoded or split another way is not caught;
// only ticked values are ever kept.
fn echoes(text: &str, secrets: &[String]) -> bool {
    let text = text.to_lowercase();
    let said = |part: &str| {
        let bytes = part.as_bytes();
        [
            part.to_owned(),
            STANDARD_NO_PAD.encode(bytes),
            URL_SAFE_NO_PAD.encode(bytes),
        ]
        .iter()
        .any(|form| text.contains(&form.to_lowercase()))
    };
    secrets.iter().any(|s| {
        let s = s.trim();
        (!s.is_empty() && said(s))
            || s.split_whitespace()
                .any(|part| part.len() >= 6 && said(part))
    })
}

/// A leaf of an answer as plain text, unless it repeats a header value.
pub(crate) fn plain(v: &Value, most: usize, secrets: &[String]) -> Option<String> {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
        _ => return None,
    };
    // Checked whole, before anything is cut off.
    if echoes(&text, secrets) {
        return None;
    }
    Some(web::clean(&text).chars().take(most).collect())
}

/// The values a step keeps from an answer, as stored: nothing else of the answer is kept.
fn extract(saves: &[(String, String)], answer: &[u8], secrets: &[String]) -> Option<String> {
    let answer = serde_json::from_slice(answer).ok()?;
    picked(saves, &[], &answer, secrets, MAX_OUTPUT).map(|kept| Value::Object(kept).to_string())
}

/// The ticked values of an answer or a post, within `most` bytes as stored. Those named in
/// `links` are kept whole or not at all.
pub(crate) fn picked(
    saves: &[(String, String)],
    links: &[&str],
    answer: &Value,
    secrets: &[String],
    most: usize,
) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    for (name, path) in saves {
        let link = links.contains(&name.as_str());
        let max = if link { LINK_CHARS + 1 } else { VALUE_CHARS };
        let found = answer.pointer(path);
        // A line break taken out of the middle would join two addresses into one.
        let whole = |v: &str| {
            let sent = found.and_then(Value::as_str);
            v.chars().count() <= LINK_CHARS && sent.is_none_or(|sent| sent.trim() == v.trim())
        };
        let Some(v) = found
            .and_then(|v| plain(v, max, secrets))
            .filter(|v| !link || whole(v))
        else {
            continue;
        };
        out.insert(name.clone(), v.into());
        if Value::Object(out.clone()).to_string().len() > most {
            out.remove(name);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The fields of an answer a person may choose from: where each is and what it held. At most
/// 100, five levels down, the first of a list.
pub(crate) fn example_rows(answer: &Value, secrets: &[String]) -> Vec<(String, String)> {
    fn walk(
        v: &Value,
        path: &str,
        depth: usize,
        secrets: &[String],
        out: &mut Vec<(String, String)>,
    ) {
        if out.len() >= 100 || path.len() > 200 {
            return;
        }
        match v {
            Value::Object(o) if depth < 5 => {
                for (key, v) in o {
                    if echoes(key, secrets) || key.chars().any(char::is_control) {
                        continue;
                    }
                    let key = key.replace('~', "~0").replace('/', "~1");
                    walk(v, &format!("{path}/{key}"), depth + 1, secrets, out);
                }
            }
            Value::Array(a) if depth < 5 => {
                if let Some(first) = a.first() {
                    walk(first, &format!("{path}/0"), depth + 1, secrets, out);
                }
            }
            leaf => {
                if !path.is_empty()
                    && let Some(sample) = plain(leaf, 60, secrets)
                {
                    out.push((path.to_owned(), sample));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(answer, "", 0, secrets, &mut out);
    let mut size = 2;
    out.retain(|(path, sample)| {
        size += json!([path, sample]).to_string().len() + 1;
        size <= MAX_EXAMPLE
    });
    out
}

/// What a step's last test request said, and the fields of its last good answer.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Example {
    pub result: String,
    /// Where each field is and what it held.
    pub rows: Vec<(String, String)>,
}

pub fn example(c: &Connection, workflow: i64, node: &str) -> rusqlite::Result<Example> {
    let kept: Option<String> = c
        .query_row(
            "SELECT answer FROM workflow_examples WHERE workflow_id = ?1 AND node_id = ?2",
            params![workflow, node],
            |r| r.get(0),
        )
        .optional()?;
    Ok(kept
        .and_then(|k| serde_json::from_str(&k).ok())
        .unwrap_or_default())
}

/// The values a step would save from its example answer.
pub fn example_values(
    c: &Connection,
    workflow: i64,
    node: &str,
    n: &Value,
) -> rusqlite::Result<Map<String, Value>> {
    let rows = example(c, workflow, node)?.rows;
    Ok(saves(n)
        .filter_map(|(name, path)| {
            let (_, sample) = rows.iter().find(|(p, _)| p == path)?;
            Some((name.to_owned(), sample.clone().into()))
        })
        .collect())
}

// ---- The request ----------------------------------------------------------------------------

/// The contact's fields a web request may use, as they are, without control characters.
pub fn contact_values(
    c: &Connection,
    contact: &db::Contact,
) -> rusqlite::Result<HashMap<String, String>> {
    let owner: Option<String> = match &contact.owner_email {
        Some(e) => c
            .query_row("SELECT name FROM staff WHERE email = ?1", [e], |r| r.get(0))
            .optional()?,
        None => None,
    };
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    let raw = [
        contact.first_name.as_str(),
        &contact.last_name,
        &contact.company,
        owner.as_deref().unwrap_or(""),
        &business,
        contact.email.as_deref().unwrap_or(""),
        contact.phone.as_deref().unwrap_or(""),
    ];
    Ok(BUILT_IN
        .iter()
        .zip(raw)
        .map(|(name, v)| ((*name).to_owned(), web::clean(v)))
        .collect())
}

fn percent(v: &str) -> String {
    v.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A request with its values filled in. Header values are still sealed.
pub struct Request {
    pub method: String,
    pub url: String,
    /// Name, number of the sealed value, and the sealed value.
    pub headers: Vec<(String, i64, Vec<u8>)>,
    /// The fields to send, as a flat object of text.
    pub body: Option<String>,
    pub saves: Vec<(String, String)>,
}

/// The address and the fields with the values in: percent-encoded after the ?, text in fields.
/// A value is put in once and never read as a template.
pub fn fill(
    n: &Value,
    names: &[&str],
    values: &HashMap<String, String>,
) -> (String, Option<String>) {
    let value = |name: &str| values.get(name).cloned().unwrap_or_default();
    let names: Vec<&str> = BUILT_IN.iter().chain(names).copied().collect();
    let url = n["url"].as_str().unwrap_or("");
    let url = match url.split_once('?') {
        Some((base, query)) => {
            let encoded: Vec<(&str, String)> = names
                .iter()
                .map(|name| (*name, percent(&value(name))))
                .collect();
            format!("{base}?{}", send::render(query, &encoded))
        }
        None => url.to_owned(),
    };
    let text: Vec<(&str, String)> = names.iter().map(|name| (*name, value(name))).collect();
    let fields: Map<String, Value> = rows(&n["send"])
        .iter()
        .filter_map(|f| {
            let filled: String = send::render(f["value"].as_str()?, &text)
                .chars()
                .filter(|c| !c.is_control())
                .take(2000)
                .collect();
            Some((f["name"].as_str()?.to_owned(), filled.into()))
        })
        .collect();
    let body = (!fields.is_empty()).then(|| Value::Object(fields).to_string());
    (url, body)
}

/// Everything one attempt needs, or why it can't be made. The sealed header values must be this
/// workflow's and have been typed for the host this address names.
pub fn request(
    c: &Connection,
    workflow: i64,
    def: &Value,
    node: &str,
    values: &HashMap<String, String>,
) -> rusqlite::Result<Result<Request, &'static str>> {
    let n = &def["nodes"][node];
    let Some(host) = host(n) else {
        return Ok(Err(BAD_ADDRESS));
    };
    let mut headers = Vec::new();
    for h in rows(&n["headers"]) {
        let (Some(name), Some(secret)) = (h["name"].as_str(), h["secret"].as_i64()) else {
            return Ok(Err(BAD_HEADER));
        };
        let sealed: Option<Vec<u8>> = c
            .query_row(
                "SELECT sealed FROM step_secrets WHERE id = ?1 AND workflow_id = ?2 AND host = ?3",
                params![secret, workflow, host],
                |r| r.get(0),
            )
            .optional()?;
        match sealed {
            Some(sealed) if header_name_problem(name).is_none() => {
                headers.push((name.to_owned(), secret, sealed));
            }
            _ => return Ok(Err(BAD_HEADER)),
        }
    }
    let (url, body) = fill(n, &all_names(def), values);
    let method = n["method"].as_str().unwrap_or("");
    if !METHODS.contains(&method) {
        return Ok(Err(BAD_ADDRESS));
    }
    Ok(Ok(Request {
        method: method.to_owned(),
        url,
        headers,
        body: body.filter(|_| method != "GET"),
        saves: saves(n)
            .map(|(name, path)| (name.to_owned(), path.to_owned()))
            .collect(),
    }))
}

/// What came of one attempt.
enum Reply {
    /// A status, and as much of the answer as is read.
    Answered(u16, Vec<u8>),
    /// The request surely never left.
    NeverLeft(Outcome),
    /// It may or may not have arrived, or it will never be allowed to.
    Failed(Outcome),
}

/// One attempt, blocking. The address is checked, looked up and connected to only as checked;
/// a redirect is an answer like any other and is not followed.
fn attempt(
    net: &Net,
    own: &[String],
    request: &Request,
    headers: &[(String, String)],
    key: &str,
) -> Reply {
    let started = Instant::now();
    let Ok(host) = webhooks::host_of(&request.url, own) else {
        return Reply::Failed(Outcome::NotPublic);
    };
    let (agent, url) = match webhooks::pinned(net, &host, &request.url, started, 3 * MAX_ANSWER) {
        Ok(ready) => ready,
        Err(Outcome::NotPublic) => return Reply::Failed(Outcome::NotPublic),
        Err(why) => return Reply::NeverLeft(why),
    };
    let mut r = agent.request(&request.method, &url);
    for (name, value) in headers {
        r = r.set(name, value);
    }
    r = r.set("Idempotency-Key", key);
    let sent = match &request.body {
        Some(body) => r.set("Content-Type", "application/json").send_string(body),
        None if request.method == "GET" => r.call(),
        None => r.send_bytes(&[]),
    };
    match sent {
        Ok(res) | Err(ureq::Error::Status(_, res)) => {
            let status = res.status();
            let mut answer = Vec::new();
            if (200..300).contains(&status) {
                // What arrived before an error is kept; a cut-off answer saves nothing.
                let _ = res
                    .into_reader()
                    .take(MAX_ANSWER as u64)
                    .read_to_end(&mut answer);
            }
            Reply::Answered(status, answer)
        }
        Err(ureq::Error::Transport(t)) => {
            let why = webhooks::failure(&t);
            match t.kind() {
                ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => Reply::NeverLeft(why),
                _ => Reply::Failed(why),
            }
        }
    }
}

fn phrase(why: Outcome) -> &'static str {
    match why {
        Outcome::TooSlow => "Took too long",
        Outcome::NotPublic => "Not a public address",
        Outcome::Certificate => "Certificate problem",
        _ => "Couldn't reach it",
    }
}

/// Whether a failed step may be done again without happening twice: it reads, it never reached
/// the service, or the service turned it down. An error at the service may come after its work, and
/// a redirect is how many say it is done.
pub fn may_repeat(n: &Value, result: &str, code: Option<&str>) -> bool {
    n["method"] == "GET"
        || code == Some(NEVER_LEFT)
        || [
            BAD_HEADER,
            BAD_ADDRESS,
            phrase(Outcome::NotPublic),
            phrase(Outcome::Certificate),
        ]
        .contains(&result)
        || result
            .strip_prefix("Answered ")
            .and_then(|status| status.parse::<u16>().ok())
            .is_some_and(|status| (400..500).contains(&status))
}

/// How a step stands after an attempt.
pub struct Done {
    pub ok: bool,
    /// Worth another try, if any are left.
    pub retry: bool,
    pub result: String,
    /// The request surely never left.
    unsent: bool,
    answer: Vec<u8>,
    /// The header values sent, so an answer that repeats one is not kept.
    secrets: Vec<String>,
}

impl Done {
    fn failed(result: &str, retry: bool) -> Done {
        Done {
            ok: false,
            retry,
            result: result.to_owned(),
            unsent: false,
            answer: Vec::new(),
            secrets: Vec::new(),
        }
    }

    pub fn values(&self, saves: &[(String, String)]) -> Option<String> {
        extract(saves, &self.answer, &self.secrets)
    }

    pub fn example(&self) -> Vec<(String, String)> {
        serde_json::from_slice(&self.answer)
            .map(|v| example_rows(&v, &self.secrets))
            .unwrap_or_default()
    }
}

/// The retry table: a request that surely never left, or was told to slow down, may go again;
/// one that may have arrived goes again only when asking twice changes nothing (GET).
fn judge(method: &str, reply: Reply) -> Done {
    let read = method == "GET";
    match reply {
        Reply::Answered(status, answer) => Done {
            ok: (200..300).contains(&status),
            retry: status == 429 || (read && status >= 500),
            result: format!("Answered {status}"),
            unsent: false,
            answer,
            secrets: Vec::new(),
        },
        Reply::NeverLeft(why) => Done {
            unsent: true,
            ..Done::failed(phrase(why), true)
        },
        Reply::Failed(why) => Done::failed(
            phrase(why),
            read && matches!(why, Outcome::TooSlow | Outcome::Unreachable),
        ),
    }
}

/// Opens the header values and makes one attempt off the async threads, within its time. The
/// second part is a thread still running past it.
async fn make(s: &AppState, request: Request, key: String) -> (Done, Option<JoinHandle<Done>>) {
    let mut headers = Vec::new();
    for (name, id, sealed) in &request.headers {
        let value = s
            .seal
            .as_ref()
            .and_then(|k| k.unseal_as(&label(*id), sealed))
            .and_then(|plain| String::from_utf8(plain).ok())
            .filter(|v| header_value_ok(v));
        let Some(value) = value else {
            return (Done::failed(BAD_HEADER, false), None);
        };
        headers.push((name.clone(), value));
    }
    let mut net = s.hooks.net.clone();
    net.total = net.total.min(TOTAL);
    // The request's own limits end first; this one also covers a name lookup that hangs.
    let limit = net.total + Duration::from_secs(1);
    let own = webhooks::own_hosts(s);
    let method = request.method.clone();
    let mut task = tokio::task::spawn_blocking(move || {
        let reply = attempt(&net, &own, &request, &headers, &key);
        let mut done = judge(&request.method, reply);
        done.secrets = headers.into_iter().map(|(_, v)| v).collect();
        done
    });
    match tokio::time::timeout(limit, &mut task).await {
        Ok(done) => (
            done.unwrap_or_else(|_| judge(&method, Reply::Failed(Outcome::Unreachable))),
            None,
        ),
        Err(_) => (judge(&method, Reply::Failed(Outcome::TooSlow)), Some(task)),
    }
}

// ---- The worker -----------------------------------------------------------------------------

type Busy = HashMap<(i64, String), (String, i64)>;

/// What the worker has in flight.
#[derive(Default)]
pub struct Flights {
    /// Tells the worker a request may be waiting.
    pub wake: Arc<Notify>,
    /// The run and step of each request in flight, with its host and workflow.
    busy: Mutex<Busy>,
}

impl Flights {
    pub fn sending(&self) -> bool {
        !self.busy.lock().unwrap().is_empty()
    }
}

/// A run reached a web request: it waits while the worker sends it.
pub fn queue(
    c: &Connection,
    run_id: i64,
    workflow: i64,
    node: &str,
    n: &Value,
    since: i64,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO step_jobs (run_id, node_id, workflow_id, host, method, due_at, since)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run_id,
            node,
            workflow,
            host(n).unwrap_or_default(),
            n["method"].as_str().unwrap_or(""),
            now,
            since
        ],
    )?;
    // A run held since a restore passes that on however late the request comes (see
    // `engine::hold_undone`).
    let held: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM settings s, runs r
         WHERE s.key = ?1 AND r.id = ?2 AND (r.held = 1 OR ?3 <= CAST(s.value AS INTEGER)))",
        params![engine::RESTORED_AT, run_id, since],
        |r| r.get(0),
    )?;
    if held && n["method"] != "GET" {
        hold(c, run_id, node)?;
    }
    Ok(())
}

/// When a request is due that a person has to send: never.
pub(crate) const HELD: i64 = i64::MAX;

/// A change may have been made already in the time a restore undid, so it waits on Today. So may
/// whatever the run does after it, once a person has settled this one.
fn hold(c: &Connection, run: i64, node: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE step_jobs SET state = 'queued', due_at = ?1 WHERE run_id = ?2 AND node_id = ?3",
        params![HELD, run, node],
    )?;
    c.execute(
        "UPDATE runs SET waiting_for = 'person', held = 1, drafts_only = 1 WHERE id = ?1",
        [run],
    )?;
    Ok(())
}

/// A request held for a person, for its row on Today.
pub struct HeldRequest {
    pub run: i64,
    pub node: String,
    pub method: String,
    pub host: String,
    pub workflow: String,
    pub contact_id: i64,
    pub name: String,
    /// Its workflow is paused: sent, it still goes only once that resumes.
    pub paused: bool,
}

/// The first `most` of them, and how many there are.
pub fn held(c: &Connection, most: usize) -> rusqlite::Result<(Vec<HeldRequest>, i64)> {
    let all = c.query_row(
        "SELECT count(*) FROM step_jobs WHERE state = 'queued' AND due_at = ?1",
        [HELD],
        |r| r.get(0),
    )?;
    let rows = c
        .prepare_cached(
            "SELECT j.run_id, j.node_id, j.method, j.host, w.name, k.id,
                    coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, ''),
                    w.paused_at IS NOT NULL
             FROM step_jobs j JOIN runs r ON r.id = j.run_id JOIN contacts k ON k.id = r.contact_id
             JOIN workflows w ON w.id = r.workflow_id
             WHERE j.state = 'queued' AND j.due_at = ?1 ORDER BY j.run_id LIMIT ?2",
        )?
        .query_map(params![HELD, most as i64], |r| {
            Ok(HeldRequest {
                run: r.get(0)?,
                node: r.get(1)?,
                method: r.get(2)?,
                host: r.get(3)?,
                workflow: r.get(4)?,
                contact_id: r.get(5)?,
                name: r.get(6)?,
                paused: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((rows, all))
}

/// A person sends or discards a held request. One that no longer waits is left alone.
pub fn settle(
    c: &Connection,
    run: i64,
    node: &str,
    send: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    // Dated now, so it is no longer from before the restore.
    let held = tx.execute(
        "UPDATE step_jobs SET due_at = ?1, since = ?1 WHERE run_id = ?2 AND node_id = ?3 AND due_at = ?4",
        params![now, run, node, HELD],
    )? == 1;
    if !held {
        return Ok(());
    }
    if send {
        tx.execute("UPDATE runs SET waiting_for = NULL WHERE id = ?1", [run])?;
    } else {
        engine::web_discarded(&tx, run, node, now)?;
    }
    let did = if send {
        "approved web request"
    } else {
        "discarded web request"
    };
    db::activity(&tx, actor, did, &format!("run:{run}"), "", now)?;
    tx.commit()
}

/// For `/_bw/wake-at` and the scheduler: the earliest request waiting to be made. Never sooner
/// than a second from now, so one held back by those in flight is not asked about in a loop.
pub fn next_due(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(due_at) FROM step_jobs WHERE due_at < ?1 AND (state != 'queued'
           OR workflow_id NOT IN (SELECT id FROM workflows WHERE paused_at IS NOT NULL))",
        [HELD],
        |r| r.get::<_, Option<i64>>(0),
    )
    .map(|at| at.map(|at| at.max(now + 1000)))
}

/// Whether a request of this workflow may be made now: None, or when to look again.
fn held_until(c: &Connection, workflow: i64, now: i64) -> rusqlite::Result<Option<i64>> {
    let bounds: [(&str, i64, i64, i64); 4] = [
        ("workflow_id = ?1", workflow, MINUTE, PER_WORKFLOW_MINUTE),
        ("workflow_id = ?1", workflow, DAY, PER_WORKFLOW_DAY),
        ("?1 IS NOT NULL", 0, MINUTE, PER_APP_MINUTE),
        ("?1 IS NOT NULL", 0, DAY, PER_APP_DAY),
    ];
    for (which, arg, window, most) in bounds {
        let (n, oldest): (i64, Option<i64>) = c
            .prepare_cached(&format!(
                "SELECT count(*), min(at) FROM web_sends WHERE {which} AND at > ?2"
            ))?
            .query_row(params![arg, now - window], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if n >= most {
            return Ok(Some(oldest.unwrap_or(now) + window));
        }
    }
    Ok(None)
}

fn counted(c: &Connection, workflow: i64, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO web_sends (workflow_id, at) VALUES (?1, ?2)",
        params![workflow, now],
    )?;
    Ok(())
}

/// Which attempt of which step is out, and what to keep of its answer.
struct Ticket {
    run: i64,
    node: String,
    attempts: i64,
    since: i64,
    saves: Vec<(String, String)>,
}

struct Job {
    ticket: Ticket,
    request: Request,
}

/// Ends a step that is not going to be tried again, with nothing saved.
fn fail(
    c: &Connection,
    run: i64,
    node: &str,
    since: i64,
    why: &str,
    now: i64,
) -> rusqlite::Result<()> {
    engine::web_done(c, run, node, false, why, None, since, now)
}

/// Old saved values go; the run and its steps stay.
fn forget_old(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE run_steps SET output = NULL WHERE output IS NOT NULL
           AND run_id IN (SELECT id FROM runs WHERE ended_at < ?1)",
        [now - VALUES_KEPT],
    )?;
    // What a post saved sits on its event; it goes once no run it started is recent.
    c.execute(
        "UPDATE events SET data = json_remove(data, '$.values')
         WHERE type = 'webhook' AND created_at < ?1 AND json_type(data, '$.values') IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.event_id = events.id
                             AND (r.ended_at IS NULL OR r.ended_at >= ?1))",
        [now - VALUES_KEPT],
    )?;
    c.execute("DELETE FROM web_sends WHERE at <= ?1", [now - DAY])?;
    Ok(())
}

/// Takes the requests that may go now. Each is marked as sending, counted and committed before
/// anything leaves, so one cut off by a crash is never mistaken for one not yet made.
fn claim(c: &Connection, busy: &mut Busy, now: i64) -> rusqlite::Result<Vec<Job>> {
    let tx = c.unchecked_transaction()?;
    // Held after a restore until an admin resumes.
    if engine::paused(&tx)? {
        return Ok(Vec::new());
    }
    forget_old(&tx, now)?;
    let restored: Option<i64> =
        db::setting(&tx, engine::RESTORED_AT)?.and_then(|at| at.parse().ok());
    // Marked as sending with nothing sending it: HighWest stopped before recording the answer.
    let cut_off: Vec<(i64, String, String, i64, i64)> = tx
        .prepare_cached(
            "SELECT run_id, node_id, method, attempts, since FROM step_jobs WHERE state = 'sending'",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (run, node, method, attempts, since) in cut_off {
        if busy.contains_key(&(run, node.clone())) {
            continue;
        }
        if method != "GET" && restored.is_some_and(|at| since <= at) {
            hold(&tx, run, &node)?;
        } else if method == "GET" && attempts < ATTEMPTS {
            tx.execute(
                "UPDATE step_jobs SET state = 'queued', due_at = ?1 WHERE run_id = ?2 AND node_id = ?3",
                params![now, run, node],
            )?;
        } else {
            fail(&tx, run, &node, since, UNCONFIRMED, now)?;
        }
    }
    // Two of each host at most can go, so only two of each workflow to a host are looked at: a
    // long queue never hides the others.
    let mut due: Vec<(i64, String, i64, String, String, i64, i64)> = tx
        .prepare_cached(
            "SELECT run_id, node_id, workflow_id, host, method, attempts, since FROM (
               SELECT *, row_number() OVER (PARTITION BY host, workflow_id ORDER BY due_at, run_id) AS place
               FROM step_jobs WHERE state = 'queued' AND due_at <= ?1
                 AND workflow_id NOT IN (SELECT id FROM workflows WHERE paused_at IS NOT NULL))
             WHERE place <= ?2 ORDER BY due_at, run_id LIMIT 100",
        )?
        .query_map(params![now, PER_HOST as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let lately: HashMap<i64, i64> = tx
        .prepare_cached("SELECT workflow_id, count(*) FROM web_sends WHERE at > ?1 GROUP BY 1")?
        .query_map([now - MINUTE], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut jobs: Vec<(Job, (String, i64))> = Vec::new();
    while busy.len() + jobs.len() < IN_FLIGHT {
        let taken = || busy.values().chain(jobs.iter().map(|(_, of)| of));
        // Places go in turn: next the workflow holding the fewest, then the one that sent the
        // fewest this last minute, then the longest waiting.
        let Some(next) = (0..due.len()).min_by_key(|&i| {
            let holds = taken().filter(|of| of.1 == due[i].2).count();
            (holds, lately.get(&due[i].2).copied().unwrap_or(0))
        }) else {
            break;
        };
        let (run, node, workflow, host, method, attempts, since) = due.remove(next);
        if taken().filter(|of| of.0 == host).count() >= PER_HOST {
            continue;
        }
        if method != "GET" && restored.is_some_and(|at| since <= at) {
            hold(&tx, run, &node)?;
            continue;
        }
        if let Some(until) = held_until(&tx, workflow, now)? {
            tx.execute(
                "UPDATE step_jobs SET due_at = ?1 WHERE workflow_id = ?2 AND state = 'queued' AND due_at <= ?3",
                params![until, workflow, now],
            )?;
            continue;
        }
        let ready: Option<(String, i64)> = tx
            .query_row(
                "SELECT v.definition, r.contact_id FROM runs r
                 JOIN workflow_versions v ON v.id = r.version_id
                 WHERE r.id = ?1 AND r.state = 'waiting' AND r.node_id = ?2",
                params![run, node],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let found = match ready {
            Some((definition, contact)) => {
                db::contact(&tx, contact)?.map(|contact| (definition, contact))
            }
            None => None,
        };
        let Some((definition, contact)) = found else {
            tx.execute(
                "DELETE FROM step_jobs WHERE run_id = ?1 AND node_id = ?2",
                params![run, node],
            )?;
            continue;
        };
        let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
        let mut values = contact_values(&tx, &contact)?;
        values.extend(run_values(&tx, run)?);
        let built = if def["nodes"].get(&node).is_some() {
            request(&tx, workflow, &def, &node, &values)?
        } else {
            Err(BAD_ADDRESS)
        };
        let request = match built {
            Ok(request) => request,
            Err(why) => {
                fail(&tx, run, &node, since, why, now)?;
                continue;
            }
        };
        let attempts = attempts + 1;
        tx.execute(
            "UPDATE step_jobs SET state = 'sending', attempts = ?1, due_at = ?2
             WHERE run_id = ?3 AND node_id = ?4",
            params![attempts, now + MINUTE, run, node],
        )?;
        counted(&tx, workflow, now)?;
        let ticket = Ticket {
            run,
            node,
            attempts,
            since,
            saves: request.saves.clone(),
        };
        jobs.push((Job { ticket, request }, (host, workflow)));
    }
    tx.commit()?;
    Ok(jobs
        .into_iter()
        .map(|(job, of)| {
            busy.insert((job.ticket.run, job.ticket.node.clone()), of);
            job
        })
        .collect())
}

fn record(c: &Connection, t: &Ticket, done: &Done, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    // Gone when the run ended while the request was out: the late answer is dropped.
    let current: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM step_jobs WHERE run_id = ?1 AND node_id = ?2
           AND state = 'sending' AND attempts = ?3)",
        params![t.run, t.node, t.attempts],
        |r| r.get(0),
    )?;
    if !current {
        return Ok(());
    }
    if done.retry && t.attempts < ATTEMPTS {
        tx.execute(
            "UPDATE step_jobs SET state = 'queued', due_at = ?1 WHERE run_id = ?2 AND node_id = ?3",
            params![now + RETRIES[t.attempts as usize - 1], t.run, t.node],
        )?;
    } else {
        let output = done.ok.then(|| done.values(&t.saves)).flatten();
        engine::web_done(
            &tx,
            t.run,
            &t.node,
            done.ok,
            &done.result,
            output.as_deref(),
            t.since,
            now,
        )?;
        // Each try before this one never left either, or was told to slow down (`judge`).
        if done.unsent {
            tx.execute(
                "UPDATE run_steps SET error_code = ?1 WHERE run_id = ?2 AND node_id = ?3 AND state = 'failed'",
                params![NEVER_LEFT, t.run, t.node],
            )?;
        }
    }
    tx.commit()
}

/// Frees the place when an attempt ends, however it ends.
struct InFlight(Arc<AppState>, (i64, String));

impl Drop for InFlight {
    fn drop(&mut self) {
        let flights = &self.0.hooks.web;
        flights.busy.lock().unwrap().remove(&self.1);
        flights.wake.notify_one();
    }
}

async fn deliver(s: Arc<AppState>, job: Job, now: i64, flight: InFlight) {
    let started = Instant::now();
    let ticket = job.ticket;
    // The same for every try of this step. When it began is part of it, for a restore gives out
    // the same run numbers again.
    let key = format!("hw-{}-{}-{}", ticket.run, ticket.node, ticket.since);
    let (done, running) = make(&s, job.request, key).await;
    let at = now + started.elapsed().as_millis() as i64;
    // If this fails the job stays marked as sending, and is judged as cut off.
    let _ = s.db.call(move |c| record(c, &ticket, &done, at)).await;
    // The run may have moved on to a step that is due.
    s.wake.notify_one();
    // A thread still stuck keeps its place, so threads never pile up behind one address.
    if let Some(task) = running {
        let _ = task.await;
    }
    drop(flight);
}

async fn start_due(s: &Arc<AppState>, now: i64) -> Result<Vec<JoinHandle<()>>, DbError> {
    if s.hooks.stopping.load(Ordering::SeqCst) {
        return Ok(Vec::new());
    }
    let shared = s.clone();
    let jobs =
        s.db.call(move |c| claim(c, &mut shared.hooks.web.busy.lock().unwrap(), now))
            .await?;
    Ok(jobs
        .into_iter()
        .map(|job| {
            let flight = InFlight(s.clone(), (job.ticket.run, job.ticket.node.clone()));
            tokio::spawn(deliver(s.clone(), job, now, flight))
        })
        .collect())
}

/// The requests that may go now, waited for. Returns how many were attempted.
pub async fn pass(s: &Arc<AppState>, now: i64) -> Result<usize, DbError> {
    let started = start_due(s, now).await?;
    let n = started.len();
    for task in started {
        let _ = task.await;
    }
    Ok(n)
}

/// The worker task. Each request runs on its own, off the database thread.
pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        while !s.hooks.stopping.load(Ordering::SeqCst) {
            let now = now_ms();
            let next = match start_due(&s, now).await {
                Ok(_) => {
                    let full = s.hooks.web.busy.lock().unwrap().len() >= IN_FLIGHT;
                    s.db.call(move |c| {
                        if full || engine::paused(c)? {
                            return Ok(None);
                        }
                        next_due(c, now_ms())
                    })
                    .await
                }
                Err(e) => Err(e),
            };
            let wait = match next {
                Ok(Some(at)) => (at - now_ms()).clamp(0, 5 * MINUTE),
                Ok(None) => 5 * MINUTE,
                Err(DbError::Gone) => return,
                Err(_) => 1000,
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = s.hooks.web.wake.notified() => {}
            }
        }
    });
}

// ---- A test request -------------------------------------------------------------------------

/// The made-up person a test request and a sample test use.
pub fn sample_values(c: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    Ok(BUILT_IN
        .iter()
        .zip([
            "Sam",
            "Sample",
            "Sample Company",
            "",
            business.as_str(),
            "sam@example.com",
            "+12025550100",
        ])
        .map(|(name, v)| ((*name).to_owned(), v.to_owned()))
        .collect())
}

pub enum Tried {
    /// What the service answered, in the fixed words.
    Said { ok: bool, result: String },
    /// The step isn't ready to be called, and why.
    NotReady(&'static str),
    /// Too many requests just now.
    TooMany,
}

/// Really calls the step's address once, with the sample person and the values from earlier
/// test answers, and keeps the fields of a good answer. The same checks and bounds as a run.
pub async fn test_request(
    s: &Arc<AppState>,
    workflow: i64,
    node: String,
    now: i64,
) -> Result<Tried, DbError> {
    let id = node.clone();
    let built =
        s.db.call(move |c| {
            let draft: Option<String> = c
                .query_row(
                    "SELECT draft FROM workflows WHERE id = ?1",
                    [workflow],
                    |r| r.get(0),
                )
                .optional()?;
            let def: Value = draft
                .and_then(|d| serde_json::from_str(&d).ok())
                .unwrap_or(Value::Null);
            let Some(nodes) = def["nodes"]
                .as_object()
                .filter(|n| n.get(&id).is_some_and(|n| n["type"] == "web_request"))
            else {
                return Ok(Err(Tried::NotReady("That step is gone.")));
            };
            let mut posted = crate::flowhook::example_values(c, workflow, &def)?;
            let problems = engine::validate_for(c, Some(workflow), &def)?;
            if let Some((_, p)) = problems.iter().find(|(at, _)| *at == id) {
                return Ok(Err(Tried::NotReady(p)));
            }
            if engine::paused(c)? {
                return Ok(Err(Tried::NotReady(
                    "Workflows are paused after a restore.",
                )));
            }
            if held_until(c, workflow, now)?.is_some() {
                return Ok(Err(Tried::TooMany));
            }
            let mut values = sample_values(c)?;
            for (other, n) in nodes {
                posted.extend(example_values(c, workflow, other, n)?);
            }
            for (name, v) in posted {
                values.insert(name, v.as_str().unwrap_or("").to_owned());
            }
            let built = request(c, workflow, &def, &id, &values)?;
            if built.is_ok() {
                counted(c, workflow, now)?;
            }
            Ok(built.map_err(Tried::NotReady))
        })
        .await?;
    let request = match built {
        Ok(request) => request,
        Err(why) => return Ok(why),
    };
    let mut b = [0u8; 8];
    getrandom::getrandom(&mut b).expect("system randomness");
    let key = format!("hw-test-{:016x}", u64::from_le_bytes(b));
    let (done, _) = make(s, request, key).await;
    let (ok, result) = (done.ok, done.result.clone());
    s.db.call(move |c| {
        let mut kept = example(c, workflow, &node)?;
        kept.result.clone_from(&done.result);
        // A failed try keeps the fields of the last good answer.
        if done.ok {
            kept.rows = done.example();
        }
        c.execute(
            "INSERT INTO workflow_examples (workflow_id, node_id, answer) VALUES (?1, ?2, ?3)
             ON CONFLICT (workflow_id, node_id) DO UPDATE SET answer = excluded.answer",
            params![workflow, node, json!(kept).to_string()],
        )
        .map(drop)
    })
    .await?;
    Ok(Tried::Said { ok, result })
}

/// A sample test's answer to a web request, in its private copy: nothing is sent.
pub fn answer_in_copy(
    c: &Connection,
    run_id: i64,
    node: &str,
    values: Map<String, Value>,
    ok: bool,
    now: i64,
) -> rusqlite::Result<()> {
    let output = (ok && !values.is_empty()).then(|| Value::Object(values).to_string());
    let result = if ok {
        "Answered 200"
    } else {
        "Couldn't reach it"
    };
    engine::web_done(c, run_id, node, ok, result, output.as_deref(), now, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_value_said_back_in_base64_is_not_kept() {
        let secrets = vec!["Bearer abcdef-123456".to_owned()];
        for said in [
            "QmVhcmVyIGFiY2RlZi0xMjM0NTY",
            "token YWJjZGVmLTEyMzQ1Ng== ok",
        ] {
            assert_eq!(plain(&json!(said), 150, &secrets), None, "{said}");
        }
        assert!(plain(&json!("accepted"), 150, &secrets).is_some());
    }

    #[test]
    fn an_answer_that_repeats_a_header_value_is_not_kept() {
        let secrets = vec!["Bearer sk-12345678".to_owned()];
        let saves: Vec<(String, String)> = ["a", "b", "c", "d"]
            .iter()
            .map(|n| ((*n).to_owned(), format!("/{n}")))
            .collect();
        let long = format!("{}sk-12345678", "z".repeat(145));
        let answer = json!({ "a": "Bearer sk-12345678", "b": "you sent SK-12345678.", "c": long, "d": "fine" });
        assert_eq!(
            extract(&saves, answer.to_string().as_bytes(), &secrets).unwrap(),
            r#"{"d":"fine"}"#
        );
        let rows = example_rows(
            &json!({ "sk-12345678": 1, "ok": [{ "x/y": true }] }),
            &secrets,
        );
        assert_eq!(rows, vec![("/ok/0/x~1y".to_owned(), "yes".to_owned())]);
    }

    #[test]
    fn saved_values_stay_inside_their_bounds() {
        let saves: Vec<(String, String)> = (0..10)
            .map(|i| (format!("v{i}"), "/v".to_owned()))
            .collect();
        let answer = json!({ "v": "\u{1F600}".repeat(1000) }).to_string();
        let kept = extract(&saves, answer.as_bytes(), &[]).unwrap();
        assert!(kept.len() <= MAX_OUTPUT);
        let kept: HashMap<String, String> = serde_json::from_str(&kept).unwrap();
        assert!(kept.values().all(|v| v.chars().count() == VALUE_CHARS));
        let marked = extract(&saves, br#"{"v":"a\u0000\u202eb"}"#, &[]).unwrap();
        assert!(marked.contains(r#""v0":"ab""#), "{marked}");
        assert_eq!(extract(&saves, br#"{"v":{"deep":1}}"#, &[]), None);
        assert_eq!(extract(&saves, b"<html>", &[]), None);
        let wide: Map<String, Value> = (0..300).map(|i| (format!("k{i}"), i.into())).collect();
        assert_eq!(example_rows(&wide.into(), &[]).len(), 100);
        let deep = json!({"a":{"b":{"c":{"d":{"e":{"f":1}}}}}});
        assert!(example_rows(&deep, &[]).is_empty());
    }

    #[test]
    fn a_value_never_leaves_the_query_of_an_address() {
        let n = json!({ "url": "https://api.example.net/p?q={first_name}&e={email}",
                        "send": [{ "name": "n", "value": "{first_name} {made}\r\n\u{1}" }] });
        let values = HashMap::from([
            ("first_name".to_owned(), "a&b=/..#{email}".to_owned()),
            ("email".to_owned(), "x@y.example".to_owned()),
            ("made".to_owned(), "https://evil.example/{email}".to_owned()),
        ]);
        let (url, body) = fill(&n, &["made"], &values);
        assert_eq!(
            url,
            "https://api.example.net/p?q=a%26b%3D%2F..%23%7Bemail%7D&e=x%40y.example"
        );
        assert_eq!(
            body.unwrap(),
            r#"{"n":"a&b=/..#{email} https://evil.example/{email}"}"#
        );
    }
}
