//! Server-rendered workflow screens: list, canvas editor, publish difference and run history.

use crate::auth::Person;
use crate::db::{self, StaffRow, Stage};
use crate::inbox::Class;
use crate::trial::{self, End};
use crate::web::{
    ALERT, SEARCH, actor_label, actor_of, actor_words, bare, clean, contact_choice_title,
    contact_choices, due_label, format_money, icon, need_member, not_found, oops, shell, theme_of,
    url_encode,
};
use crate::workflow_edit::{self as edit, duration_parts};
use crate::{
    AppState, alerts, assets, canvas, design, engine, flowhook, now_ms, send, time, webstep,
};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

type S = State<Arc<AppState>>;

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn txt(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or("").to_owned()
}

/// The steps in the order they read: top to bottom, every step after all the lines into it,
/// with its indent and the way that led to it. In a tree that is each branch in turn. A step
/// two lines join comes back out a level and names no way.
fn ordered_nodes(def: &Value) -> Vec<(String, usize, &'static str)> {
    let nodes = obj(&def["nodes"]);
    let lines = |id: &str| -> Vec<(&'static str, &str)> {
        let n = &nodes[id];
        edit::outputs(n)
            .iter()
            .filter_map(|key| n[*key].as_str().map(|to| (*key, to)))
            .filter(|(_, to)| nodes.contains_key(*to))
            .collect()
    };
    let start = def["start"].as_str().filter(|s| nodes.contains_key(*s));
    // Every step the first one reaches, depth first, and how many lines from them lead to each.
    let (mut reached, mut seen) = (Vec::new(), HashSet::new());
    let mut todo: Vec<&str> = start.into_iter().collect();
    let mut into: HashMap<&str, usize> = HashMap::new();
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        reached.push(id);
        for (_, to) in lines(id).into_iter().rev() {
            *into.entry(to).or_default() += 1;
            todo.push(to);
        }
    }
    let joins: HashSet<&str> = into
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(id, _)| *id)
        .collect();
    let mut at: HashMap<&str, (usize, &'static str)> = HashMap::new();
    let mut out = Vec::new();
    seen.clear();
    let mut todo: Vec<&str> = start.into_iter().collect();
    let mut stuck = reached.iter();
    // Only a hand-written loop leaves steps whose lines in never all come.
    while let Some(id) = todo
        .pop()
        .or_else(|| stuck.find(|id| !seen.contains(*id)).copied())
    {
        if !seen.insert(id) {
            continue;
        }
        let (mut depth, mut way) = at.get(id).copied().unwrap_or((0, ""));
        if joins.contains(id) {
            (depth, way) = (depth.saturating_sub(1), "");
        }
        out.push((id.to_owned(), depth, way));
        for (key, to) in lines(id).into_iter().rev() {
            let under = depth + usize::from(key != "next");
            let way = if key == "next" {
                ""
            } else {
                line_label(&nodes[id], key)
            };
            let mark = at.entry(to).or_insert((under, way));
            if under < mark.0 {
                *mark = (under, way);
            }
            let left = into.entry(to).or_default();
            *left = left.saturating_sub(1);
            if *left == 0 {
                todo.push(to);
            }
        }
    }
    let mut rest: Vec<&String> = nodes
        .keys()
        .filter(|id| !seen.contains(id.as_str()))
        .collect();
    rest.sort();
    out.extend(rest.into_iter().map(|id| (id.clone(), 0, "")));
    out
}

pub(crate) fn step_label(kind: &str) -> &'static str {
    match kind {
        "wait" => "Wait",
        "send_email" => "Send email",
        "send_text" => "Send text",
        "notify" => "Notify someone",
        "alert_team" => "Alert the team",
        "add_tag" => "Add a tag",
        "remove_tag" => "Remove a tag",
        "add_task" => "Add a task",
        "add_note" => "Add a note",
        "move_deal" => "Move opportunity",
        "assign_owner" => "Assign owner",
        "update_field" => "Update field",
        "create_deal" => "Create opportunity",
        "opt_out" => "Opt out",
        "stop_workflow" => "Stop a workflow",
        "start_workflow" => "Start another workflow",
        "if" => "If",
        "stop" => "Stop",
        "web_request" => "Web request",
        "ai_reply" => "AI reply",
        "not_moved" => "Not carried over",
        _ => "Unknown step",
    }
}

/// What a step does, in a line: under its name in the picker and its panel.
fn step_about(kind: &str) -> &'static str {
    match kind {
        "wait" => "Pauses before the next step.",
        "send_email" => "Emails the contact.",
        "send_text" => "Texts the contact from your number.",
        "alert_team" => "Tells people on your team.",
        "ai_reply" => "Has Cx Agent write back to the contact.",
        "add_tag" => "Puts a tag on the contact.",
        "remove_tag" => "Takes a tag off the contact.",
        "add_task" => "Gives someone a task about them.",
        "add_note" => "Writes a note on the contact.",
        "move_deal" => "Moves their open opportunity to another stage.",
        "create_deal" => "Adds an opportunity for them.",
        "assign_owner" => "Picks who looks after them.",
        "update_field" => "Changes one of their details.",
        "opt_out" => "Stops email or texts to them.",
        "if" => "Splits into a Yes and a No path.",
        "stop" => "Ends the workflow here.",
        "start_workflow" => "Puts them into another workflow.",
        "stop_workflow" => "Takes them out of a workflow.",
        "web_request" => "Sends data to another service.",
        _ => "",
    }
}

fn change_actor_label(actor: &str, staff: &[StaffRow]) -> String {
    actor_words(actor, staff)
}

/// Who else last changed the draft; empty after your own change.
fn changed_by(view: &Value, me: &Person, staff: &[StaffRow]) -> String {
    match view["draftChangedBy"].as_str().unwrap_or("") {
        actor if actor.strip_prefix("person:") == Some(me.email.as_str()) => String::new(),
        actor => change_actor_label(actor, staff),
    }
}

fn position_map(ordered: &[(String, usize, &'static str)]) -> HashMap<String, usize> {
    ordered
        .iter()
        .enumerate()
        .map(|(i, (id, _, _))| (id.clone(), i + 1))
        .collect()
}

fn stage_name(stages: &[Stage], id: i64) -> String {
    stages
        .iter()
        .find(|stage| stage.id == id)
        .map_or("that stage".to_owned(), |stage| stage.label.clone())
}

fn plural(value: i64, unit: &str) -> String {
    if value == 1 {
        format!("{value} {unit}")
    } else {
        format!("{value} {unit}s")
    }
}

fn shown_days(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn op_words(op: &str) -> &str {
    match op {
        "not" => "is not",
        "one_of" => "is one of",
        "set" => "is set",
        op => op,
    }
}

/// Every condition of an If step or a trigger, as it follows "whether" or "only when".
fn all_conditions(n: &Value, parts: &Parts) -> String {
    let (mode, rows) = edit::conditions(n);
    let words: Vec<String> = rows.iter().map(|c| condition_words(c, parts)).collect();
    words.join(if mode == "any" { ", or " } else { ", and " })
}

fn condition_words(cond: &Value, parts: &Parts) -> String {
    let value = &cond["value"];
    match (
        cond["field"].as_str().unwrap_or(""),
        cond["op"].as_str().unwrap_or(""),
    ) {
        ("tag", "has") => format!("they have tag {}", value.as_str().unwrap_or("")),
        ("tag", "lacks") => format!("they don't have tag {}", value.as_str().unwrap_or("")),
        ("email", "set") => "email is set".into(),
        ("email", "unset") => "email is not set".into(),
        ("phone", "set") => "phone is set".into(),
        ("phone", "unset") => "phone is not set".into(),
        ("owner", "is") => format!("owner is {}", value.as_str().unwrap_or("")),
        ("owner", "set") => "they have an owner".into(),
        ("owner", "unset") => "they have no owner".into(),
        ("opted_out", "any") => "opted out of email or texts".into(),
        ("opted_out", "email") => "opted out of email".into(),
        ("opted_out", "text") => "opted out of texts".into(),
        ("opted_out", "none") => "not opted out".into(),
        ("trigger", op @ ("is" | "not")) => format!(
            "started {}by \u{201c}{}\u{201d}",
            if op == "is" { "" } else { "other than " },
            trigger_label(&json!({ "type": value }))
        ),
        ("deal_stage", "is") => format!(
            "opportunity stage is {}",
            stage_name(&parts.stages, value.as_i64().unwrap_or(0))
        ),
        ("text_consent", "yes") => "text consent is yes".into(),
        ("text_consent", "no") => "text consent is no".into(),
        ("no_show", "yes") => "the booking was a no-show".into(),
        ("no_show", "no") => "the booking was not a no-show".into(),
        ("reply", "none") if !value.is_null() => format!("no reply in {} days", shown_days(value)),
        ("reply", "some") if !value.is_null() => format!("replied in {} days", shown_days(value)),
        ("custom", "set") => format!("{} is set", parts.field_name(&txt(cond, "name"))),
        ("custom", "unset") => format!("{} is not set", parts.field_name(&txt(cond, "name"))),
        ("custom", op @ ("is" | "not" | "one_of" | "contains")) => format!(
            "{} {} {}",
            parts.field_name(&txt(cond, "name")),
            op_words(op),
            match cond["valueFrom"].as_str() {
                Some(from) => format!("{{{from}}}"),
                None => value.as_str().unwrap_or("").to_owned(),
            }
        ),
        (field @ ("value" | "post"), op @ ("is" | "not" | "one_of" | "contains" | "set")) => {
            let name = txt(cond, "name");
            let name = if field == "post" {
                readable(&name)
            } else {
                name
            };
            let value = value.as_str().filter(|_| op != "set").unwrap_or("");
            format!("{name} {} {value}", op_words(op))
                .trim_end()
                .to_owned()
        }
        _ => "a condition is true".into(),
    }
}

/// What a wait is waiting for, as it follows "Wait for".
fn awaited_words(e: &Value, parts: &Parts) -> String {
    let named = |rows: &[(String, String)], id: &Value| {
        let id = edit::shown_id(id);
        rows.iter()
            .find(|(row, _)| *row == id)
            .map(|(_, name)| name.clone())
    };
    match e["type"].as_str().unwrap_or("") {
        "tag_added" => match txt(e, "tag") {
            tag if tag.is_empty() => "a tag".into(),
            tag if e["already"] == true => format!("tag {tag}, now or later"),
            tag => format!("tag {tag}"),
        },
        "deal_moved" => match e["stageId"].as_i64() {
            Some(id) => format!("an opportunity moved to {}", stage_name(&parts.stages, id)),
            None => "a moved opportunity".into(),
        },
        "form_submitted" if e["formId"].is_null() => "any form".into(),
        "form_submitted" => named(&parts.forms, &e["formId"])
            .map_or("a form that is gone".into(), |name| format!("form {name}")),
        "booking_made" if e["typeId"].is_null() => "any booking".into(),
        "booking_made" => named(&parts.bookings, &e["typeId"])
            .map_or("a booking of a type that is gone".into(), |name| {
                format!("a booking: {name}")
            }),
        _ => "something".into(),
    }
}

/// "09:00" as it is read.
fn clock(time: &str) -> String {
    time.parse::<jiff::civil::Time>().map_or_else(
        |_| time.to_owned(),
        |t| t.strftime(crate::time::CLOCK).to_string(),
    )
}

const DAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// Which days a wait names: "" for any day.
fn days_words(days: &Value) -> String {
    let rows = days.as_array().map_or(&[][..], Vec::as_slice);
    if rows.len() == 5 && rows.iter().zip(engine::DAYS).all(|(d, day)| d == day) {
        return "a weekday".into();
    }
    engine::DAYS
        .iter()
        .zip(DAY_NAMES)
        .filter(|(d, _)| rows.iter().any(|row| row == **d))
        .map(|(_, name)| name)
        .collect::<Vec<_>>()
        .join(" or ")
}

fn step_sentence(n: &Value, parts: &Parts) -> String {
    let stages = &parts.stages;
    match n["type"].as_str().unwrap_or("") {
        "wait" => {
            if !n["before"].is_null() {
                let (value, unit) = duration_parts(&n["before"]);
                format!("Wait until {} before the booking", plural(value, unit))
            } else if n["until"] == "" {
                "Wait until a time".into()
            } else if let Some(time) = n["until"].as_str() {
                let day = match days_words(&n["days"]) {
                    day if day.is_empty() => day,
                    day => format!("{day} "),
                };
                match n["windowEnd"].as_str() {
                    Some(end) => {
                        format!("Wait until {day}between {} and {}", clock(time), clock(end))
                    }
                    None => format!("Wait until {day}{}", clock(time)),
                }
            } else if !n["reply"].is_null() {
                let (value, unit) = duration_parts(&n["reply"]);
                format!("Wait up to {} for a reply", plural(value, unit))
            } else if !n["event"].is_null() {
                let (value, unit) = duration_parts(&n["limit"]);
                format!(
                    "Wait up to {} for {}",
                    plural(value, unit),
                    awaited_words(&n["event"], parts)
                )
            } else {
                let (value, unit) = duration_parts(&n["for"]);
                format!("Wait {}", plural(value, unit))
            }
        }
        "if" => {
            let conds = n["when"]["all"]
                .as_array()
                .or_else(|| n["when"]["any"].as_array());
            match conds.and_then(|rows| rows.first()) {
                Some(cond) => {
                    let more = conds.map_or(0, |rows| rows.len().saturating_sub(1));
                    if more == 0 {
                        format!("If {}", condition_words(cond, parts))
                    } else {
                        format!("If {} and {} more", condition_words(cond, parts), more)
                    }
                }
                None => "If".into(),
            }
        }
        "add_tag" => format!("Add a tag{}", suffix_text(txt(n, "tag"))),
        "remove_tag" => format!("Remove a tag{}", suffix_text(txt(n, "tag"))),
        "add_task" => format!("Add a task{}", suffix_text(txt(n, "title"))),
        "send_email" => format!("Send email{}", suffix_text(txt(n, "subject"))),
        "send_text" => format!("Send text{}", suffix_text(first_words(&txt(n, "body")))),
        "alert_team" => format!("Alert the team{}", suffix_text(alerted(n, parts))),
        "add_note" => format!("Add a note{}", suffix_text(first_words(&txt(n, "body")))),
        "move_deal" => format!(
            "Move opportunity to {}",
            stage_name(stages, n["stageId"].as_i64().unwrap_or(0))
        ),
        "assign_owner" => match txt(n, "owner") {
            owner if owner.is_empty() => "Assign owner".into(),
            owner => format!("Assign owner: {}", owner_name(&owner, parts)),
        },
        "update_field" => match txt(n, "field") {
            key if key.is_empty() => "Update field".into(),
            key => format!(
                "Update field: {} to {}{}",
                parts.field_name(&key),
                first_words(&txt(n, "value")),
                match engine::field_rows(n).count() - 1 {
                    0 => String::new(),
                    more => format!(" and {more} more"),
                }
            ),
        },
        // The stage goes first: lists and canvas cards cut the end off a long line.
        "create_deal" => format!(
            "Create opportunity: {}{}{}",
            stage_name(stages, n["stageId"].as_i64().unwrap_or(0)),
            if n["ifOpen"] == "move" {
                " (or move theirs)"
            } else {
                ""
            },
            match txt(n, "title") {
                title if title.is_empty() => title,
                title => format!(", {title}"),
            }
        ),
        "web_request" => match webstep::host(n) {
            Some(host) => format!("Web request: {} {host}", txt(n, "method")),
            None => "Web request".into(),
        },
        "ai_reply" => format!("AI reply{}", suffix_text(txt(n, "goal"))),
        "not_moved" => format!("Not carried over{}", suffix_text(txt(n, "title"))),
        "opt_out" => format!("Opt out of {}", channel_words(&n["channel"])),
        "stop_workflow" => match edit::shown_id(&n["workflowId"]) {
            id if id.is_empty() => "Stop a workflow".into(),
            id => format!("Stop a workflow: {}", parts.workflow_name(&id)),
        },
        "start_workflow" => match edit::shown_id(&n["workflowId"]) {
            id if id.is_empty() => "Start another workflow".into(),
            id => format!("Start a workflow: {}", parts.workflow_name(&id)),
        },
        kind => step_label(kind).into(),
    }
}

fn channel_words(channel: &Value) -> &'static str {
    match channel.as_str() {
        Some("email") => "email",
        Some("text") => "texts",
        _ => "email and texts",
    }
}

/// Who an "Alert the team" step tells, and how: "Ada, Bo and the contact's owner, by text".
fn alerted(n: &Value, parts: &Parts) -> String {
    let mut who = alert_people(&n["people"], parts);
    if n["toOwner"] == true {
        who.push("the contact's owner".into());
    }
    let last = who.pop().unwrap_or_default();
    if last.is_empty() {
        return String::new();
    }
    let by = if n["channel"] == "text" {
        "text"
    } else {
        "email"
    };
    if who.is_empty() {
        format!("{last}, by {by}")
    } else {
        format!("{} and {last}, by {by}", who.join(", "))
    }
}

fn alert_people(ids: &Value, parts: &Parts) -> Vec<String> {
    ids.as_array()
        .into_iter()
        .flatten()
        .map(|id| {
            parts
                .team
                .iter()
                .find(|p| id.as_i64() == Some(p.id) && !p.gone)
                .map_or("someone who is gone".into(), |p| p.shown().to_owned())
        })
        .collect()
}

fn owner_name(email: &str, parts: &Parts) -> String {
    parts
        .staff
        .iter()
        .find(|p| p.email == email && !p.name.is_empty())
        .map_or_else(|| email.to_owned(), |p| p.name.clone())
}

/// The start of a long text, on one line.
fn first_words(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(60) {
        Some((end, _)) => format!("{}\u{2026}", &line[..end]),
        None => line,
    }
}

/// What an added message says: its subject and first lines.
fn message_words(n: &Value, parts: &Parts) -> String {
    let body = n["body"].as_str().unwrap_or("").trim();
    let mut lines = body.lines().filter(|l| !l.trim().is_empty());
    let mut said: Vec<String> = lines.by_ref().take(3).map(str::to_owned).collect();
    let mut cut = lines.next().is_some();
    let mut words = said.join("\n");
    if let Some((end, _)) = words.char_indices().nth(300) {
        words.truncate(end);
        cut = true;
    }
    if cut {
        words.push('\u{2026}');
    }
    said.clear();
    if n["type"] == "alert_team" {
        said.push(format!("To: {}", alerted(n, parts)));
    }
    if n["type"] == "send_email" || n["type"] == "alert_team" && n["channel"] != "text" {
        said.push(format!("Subject: {}", txt(n, "subject")));
    }
    if n["type"] == "send_email" && design::is(n) {
        said.push("Look: Designed".into());
        if !txt(n, "preview").is_empty() {
            said.push(format!("Preview text: {}", txt(n, "preview")));
        }
    }
    said.push(words);
    said.join("\n")
}

fn suffix_text(text: String) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

pub(crate) fn sentence_case(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn problems(view: &Value) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for p in view["problems"].as_array().into_iter().flatten() {
        let node = txt(p, "node");
        let message = txt(p, "message");
        out.entry(node).or_default().push(message);
    }
    out
}

/// A problem's words, linked to where it is fixed for the person who can fix it.
fn problem_words(message: &str, admin: bool) -> Markup {
    html! {
        @match fixed_at(message).filter(|_| admin) {
            Some(to) => a href=(to) { (message) },
            None => (message),
        }
    }
}

/// Where a problem fixed outside the workflow is fixed.
fn fixed_at(message: &str) -> Option<&'static str> {
    match message {
        "Connect email first." | "Connect email or texts first." => Some("/settings/email"),
        "Connect texts first." => Some("/settings/texts"),
        alerts::NO_MOBILE => Some("/settings/alerts"),
        "Turn on Cx Agent first." => Some("/settings/cx"),
        "Add a custom field first." => Some("/settings/fields"),
        engine::NO_BUSINESS_VALUE | NO_BUSINESS_NAME | NO_REVIEW_LINK => Some("/settings"),
        "Turn on the AI receptionist first: it is what takes a message." => Some("/settings/texts"),
        _ => None,
    }
}

const NO_BUSINESS_NAME: &str = "{business_name} is empty until your business name is in Settings.";
const NO_REVIEW_LINK: &str = "This message is skipped until your review link is in Settings.";

/// What a message uses that Settings doesn't hold. The workflow can still be published.
fn unfilled<'a>(n: &'a Value, parts: &'a Parts) -> impl Iterator<Item = &'static str> + 'a {
    let sends = matches!(n["type"].as_str(), Some("send_email" | "send_text"));
    parts.unset.iter().filter_map(move |(value, words)| {
        let used = ["subject", "body", "preview"]
            .iter()
            .any(|k| n[*k].as_str().is_some_and(|t| t.contains(value)));
        (sends && used).then_some(*words)
    })
}

/// On the publish page a problem leads to its step, or to wherever else it is fixed.
fn publish_problem(id: i64, node: &str, message: &str) -> Markup {
    let to = fixed_at(message)
        .map(str::to_owned)
        .unwrap_or_else(|| match node {
            "" | "trigger" => format!("/workflows/{id}"),
            step => format!("/workflows/{id}?step={}", url_encode(step)),
        });
    html! { a href=(to) { (message) } }
}

fn problem_markup(map: &HashMap<String, Vec<String>>, node: &str, admin: bool) -> Markup {
    html! {
        @for message in map.get(node).into_iter().flatten() {
            div.step-problem role="alert" { (problem_words(message, admin)) }
        }
    }
}

fn run_filter(id: i64, now: &str) -> Markup {
    let options = [
        ("", "All enrollments"),
        ("waiting", "Waiting"),
        ("done", "Finished"),
        ("stopped", "Stopped"),
        ("refused", "Not started"),
        ("trouble", "Needs attention"),
    ]
    .map(|(state, words)| {
        let query = if state.is_empty() { "" } else { "?state=" };
        (
            format!("/workflows/{id}/runs{query}{state}"),
            words,
            state == now,
        )
    });
    crate::web::pick("Enrollments", &options)
}

fn tabs(id: i64, active: &str, at: At) -> Markup {
    let tab = |name: &str| (active == name).then_some("page");
    html! {
        nav.tabs aria-label="Workflow" {
            a href=(at.page(id, &Panel::Closed)) aria-current=[tab("builder")] { "Builder" }
            a href=(at.page(id, &Panel::Settings)) aria-current=[tab("settings")] { "Settings" }
            a href=(format!("/workflows/{id}/runs")) aria-current=[tab("runs")] { "Enrollment history" }
        }
    }
}

fn workflow_name(contact: &Value) -> String {
    let name = format!(
        "{} {}",
        txt(contact, "contactFirstName"),
        txt(contact, "contactLastName")
    )
    .trim()
    .to_owned();
    if !name.is_empty() {
        return name;
    }
    for key in ["contactEmail", "contactPhone"] {
        let value = txt(contact, key);
        if !value.is_empty() {
            return value;
        }
    }
    "Unnamed contact".to_owned()
}

fn state_word(state: &str) -> &'static str {
    match state {
        "running" => "Running",
        "waiting" => "Waiting",
        "done" => "Finished",
        "stopped" => "Stopped",
        "failed" => "Needs attention",
        "refused" => "Not started",
        "skipped" => "Skipped",
        _ => "Not started",
    }
}

fn cause_label(cause: &str) -> &'static str {
    match cause {
        "agent" => "an agent",
        "form" => "a form",
        "inbound" => "an inbound message",
        _ => "the app",
    }
}

fn start_text(run: &Value, staff: &[StaffRow]) -> String {
    let actor = txt(run, "eventActor");
    // Its own post, or the contact its post made.
    if actor.starts_with("hook:") {
        return "Started by a webhook".into();
    }
    if txt(run, "eventType") == "call_missed" {
        return "Started when a call was missed".into();
    }
    if txt(run, "eventType") == "website_visited" {
        return "Started when they visited the website".into();
    }
    if txt(run, "eventType") == "call_ended" {
        return "Started when a call ended".into();
    }
    // Who started it is the start's own cause: a later event can make the run's stricter.
    let cause = txt(run, "eventCause");
    if txt(run, "eventType") == "workflow_started" {
        return "Started by another workflow".into();
    }
    if cause == "agent" && actor.starts_with("agent:") {
        return format!("Started by {}", actor_words(&actor, staff));
    }
    if cause == "form" && actor.starts_with("booking:") {
        return "Started by an online booking".into();
    }
    if cause != "person" {
        return format!("Started by {}", cause_label(&cause));
    }
    if txt(run, "eventType") == "started_by_hand" {
        return "Started by hand".into();
    }
    let actor = txt(run, "eventActor");
    let person = if actor.starts_with("person:") {
        actor_label(&actor, staff)
    } else {
        "a person".into()
    };
    match txt(run, "eventType").as_str() {
        "deal_moved" => format!("Started when {person} moved an opportunity"),
        "deal_created" => format!("Started when {person} added an opportunity"),
        "tag_added" => format!("Started when {person} added a tag"),
        "contact_added" => format!("Started when {person} added a contact"),
        "form_submitted" => format!("Started when {person} sent a form"),
        "daily" => "Started by the daily schedule".into(),
        "booking_made" => format!("Started when {person} made a booking"),
        "booking_moved" => format!("Started when {person} rescheduled a booking"),
        "booking_cancelled" => format!("Started when {person} cancelled a booking"),
        "booking_ended" => "Started when a booking ended".into(),
        "booking_no_show" => format!("Started when {person} marked a no-show"),
        _ => "Started by a person".into(),
    }
}

fn new_workflow() -> Markup {
    html! {
        form method="post" action="/workflows" {
            button.btn.btn-primary type="submit" { (icon("M12 5v14M5 12h14")) "Create workflow" }
        }
    }
}

/// Published (or paused) once it is on, else a draft; and whether what is on is behind the
/// draft.
fn status_chips(on: bool, paused: bool, differs: bool) -> Markup {
    html! {
        span class=(if on && !paused { "state-chip state-running" } else { "state-chip" }) {
            @if !on { "Draft" } @else if paused { "Paused" } @else { "Published" }
        }
        @if on && differs { " " span.state-chip.state-changed { "Unpublished changes" } }
    }
}

/// What the list shows of a workflow that `engine::list` doesn't say.
struct Listed {
    created: i64,
    differs: bool,
    total: i64,
    active: i64,
}

/// One read for the whole list. An enrollment is a run that was not refused.
fn listed(c: &rusqlite::Connection) -> rusqlite::Result<HashMap<i64, Listed>> {
    let mut st = c.prepare(
        "SELECT w.id, w.created_at, w.draft, v.definition, coalesce(r.total, 0), coalesce(r.active, 0)
         FROM workflows w
         LEFT JOIN workflow_versions v ON v.id = w.live_version_id
         LEFT JOIN (SELECT workflow_id, count(*) FILTER (WHERE state != 'refused') AS total,
                           count(*) FILTER (WHERE state IN ('running', 'waiting')) AS active
                    FROM runs GROUP BY workflow_id) r ON r.workflow_id = w.id
         WHERE w.deleted_at IS NULL",
    )?;
    let read = |s: &str| serde_json::from_str::<Value>(s).ok();
    st.query_map([], |r| {
        let draft: String = r.get(2)?;
        let live: Option<String> = r.get(3)?;
        let listed = Listed {
            created: r.get(1)?,
            differs: live.is_some_and(|v| read(&v) != read(&draft)),
            total: r.get(4)?,
            active: r.get(5)?,
        };
        Ok((r.get(0)?, listed))
    })?
    .collect()
}

/// "Today, 8:02 AM", else the day.
fn day_label(at: i64, zone: &str, now: i64) -> String {
    let day = |at: i64| {
        jiff::Timestamp::from_millisecond(at)
            .ok()
            .and_then(|t| t.in_tz(zone).ok())
    };
    match (day(at), day(now)) {
        (Some(then), Some(now)) if then.date() == now.date() => {
            format!("Today, {}", then.strftime(time::CLOCK))
        }
        (Some(then), _) => then.strftime("%-d %b %Y").to_string(),
        _ => String::new(),
    }
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    show: Option<String>,
    q: Option<String>,
}

pub async fn workflows_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Response {
    let (rows_value, mut more, time_zone, drafts, staff) = match s
        .db
        .call(|c| {
            Ok((
                engine::list(c)?,
                listed(c)?,
                db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
                engine::agent_drafts(c)?,
                db::names_list(c)?,
            ))
        })
        .await
    {
        Ok(parts) => parts,
        Err(_) => return oops(),
    };
    let rows = rows_value["workflows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let can_write = me.role.can_write();
    let show = query
        .show
        .as_deref()
        .filter(|v| matches!(*v, "published" | "draft"))
        .unwrap_or("");
    let q = query.q.as_deref().unwrap_or("").trim();
    let wanted = q.to_lowercase();
    let shown: Vec<&Value> = rows
        .iter()
        .filter(|row| show.is_empty() || (row["state"] == "on") == (show == "published"))
        .filter(|row| txt(row, "name").to_lowercase().contains(&wanted))
        .collect();
    let now = now_ms();
    let tab = |to: &str| {
        let mut parts = Vec::new();
        if !to.is_empty() {
            parts.push(format!("show={to}"));
        }
        if !q.is_empty() {
            parts.push(format!("q={}", url_encode(q)));
        }
        match parts.is_empty() {
            true => "/workflows".to_owned(),
            false => format!("/workflows?{}", parts.join("&")),
        }
    };
    let body = html! {
        main.page.workflow-list {
            link rel="stylesheet" href=(assets::url("canvas.css"));
            div.page-head {
                h1.t-page { "Automation" }
            }
            @if rows.is_empty() {
                div.state {
                    h2.t-section { "No workflows yet" }
                    @if can_write { div.state-actions { (new_workflow()) } }
                }
            } @else {
                div.list-tools {
                    nav.seg aria-label="Show" {
                        @for (to, words) in [("", "All"), ("published", "Published"), ("draft", "Draft")] {
                            a href=(tab(to)) aria-current=[(show == to).then_some("page")] { (words) }
                        }
                    }
                    form.list-search method="get" action="/workflows" role="search" {
                        @if !show.is_empty() { input type="hidden" name="show" value=(show); }
                        div.search {
                            (icon(SEARCH))
                            input.input type="search" name="q" value=(q) maxlength="100" autocomplete="off" aria-label="Search workflows" placeholder="Search workflows";
                        }
                    }
                    @if can_write { (new_workflow()) }
                }
                table.table.flow-table {
                    thead {
                        tr {
                            @for head in ["Name", "Status", "Total enrolled", "Active enrolled", "Last updated", "Created"] {
                                th scope="col" { (head) }
                            }
                        }
                    }
                    tbody {
                        @for row in &shown {
                            @let listed = row["id"].as_i64().and_then(|id| more.remove(&id));
                            @if let Some(listed) = listed {
                                tr {
                                    td.flow-name {
                                        a href=(format!("/workflows/{}", row["id"])) { (txt(row, "name")) }
                                        @if let Some((_, _, by)) = drafts.iter().find(|d| row["id"] == d.0) {
                                            span.t-meta { "Drafted by " (crate::web::actor_label(by, &staff)) ", not published" }
                                        }
                                        @if let Some(n @ 1..) = row["troubleRuns"].as_i64() {
                                            span.state-chip.state-warn { (n) @if n == 1 { " needs attention" } @else { " need attention" } }
                                        }
                                    }
                                    td { (status_chips(row["state"] == "on", row["paused"] == true, listed.differs)) }
                                    td data-label="Total enrolled" { (listed.total) }
                                    td data-label="Active enrolled" { (listed.active) }
                                    td data-label="Last updated" { (day_label(row["updatedAt"].as_i64().unwrap_or(0), &time_zone, now)) }
                                    td data-label="Created" { (day_label(listed.created, &time_zone, now)) }
                                }
                            }
                        }
                    }
                }
                @if shown.is_empty() { p.t-meta { "No workflows match." } }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        "/workflows",
        "Automation",
        &[("Automation", "/workflows")],
        body,
    )
    .into_response()
}

pub async fn create_workflow_page(State(s): S, Extension(me): Extension<Person>) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let def = json!({
        "v": 1,
        "triggers": [{ "type": "started_by_hand" }],
        "start": edit::FIRST_STOP,
        "nodes": { edit::FIRST_STOP: { "type": "stop" } }
    });
    let actor = me.email.clone();
    match s
        .db
        .call(move |c| {
            let tx = db::unit(c)?;
            let made = engine::create(
                &tx,
                "Untitled workflow",
                &def,
                &format!("person:{actor}"),
                now_ms(),
            )?;
            engine::stop_on_reply_by_itself(&tx, made.0)?;
            tx.commit()?;
            Ok(made)
        })
        .await
    {
        Ok((id, _)) => Redirect::to(&format!("/workflows/{id}")).into_response(),
        Err(_) => oops(),
    }
}

// ---- The editor: canvas, list and side panel ----------------------------

/// What the forms say the person saw: a save or a change made against anything else is refused.
fn seal(v: &Value) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(v.to_string().as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Calls {
    #[default]
    Off,
    TurnedAway,
    Forwarded,
    Receptionist,
}

#[derive(Default)]
struct Parts {
    view: Value,
    stages: Vec<Stage>,
    pipelines: Vec<(i64, String)>,
    staff: Vec<StaffRow>,
    /// Who an "Alert the team" step may name.
    team: Vec<alerts::Person>,
    /// (id, name) of every website form.
    forms: Vec<(String, String)>,
    /// (id, name) of every booking type.
    bookings: Vec<(String, String)>,
    /// (id, name) of every workflow.
    workflows: Vec<(String, String)>,
    /// Its row on the page of workflows moved from the old system, and how much of it is still
    /// to check.
    moved: Option<(i64, usize)>,
    /// Every custom field, archived ones too.
    fields: Vec<crate::fields::Field>,
    /// The names of the saved business values.
    business: Vec<String>,
    /// The values that are empty because Settings has none, and what to say about each.
    unset: Vec<(&'static str, &'static str)>,
    /// What the panel was drawn again for: "cond.2" is a condition row just added, "2" a choice
    /// that canvas.js reloaded for.
    added: String,
    /// How incoming calls are answered.
    calls: Calls,
    /// People with a run that has not ended.
    partway: i64,
    /// Whether a daily start has begun and has more people to look at.
    daily: bool,
    /// Messages of its runs still to go.
    queued: i64,
    trigger_problems: Vec<Option<&'static str>>,
    email: bool,
    text: bool,
    /// Cx Agent is on with a key.
    agent: bool,
    /// The published version starts from a form that was deleted.
    form_gone: bool,
    /// What the last test request of each web request step in the draft answered.
    examples: HashMap<String, webstep::Example>,
    /// The example of the draft's webhook, and its address for an admin to see.
    hook: flowhook::Panel,
    hook_key: Option<String>,
    origin: String,
    zone: String,
}

impl Parts {
    fn stage_rows(&self) -> Vec<(String, String)> {
        self.stages
            .iter()
            .map(|s| (s.id.to_string(), s.label.clone()))
            .collect()
    }

    fn pipeline_rows(&self) -> Vec<(String, String)> {
        self.pipelines
            .iter()
            .map(|(id, name)| (id.to_string(), name.clone()))
            .collect()
    }

    fn pipeline_name(&self, id: i64) -> String {
        self.pipelines
            .iter()
            .find(|p| p.0 == id)
            .map_or("that pipeline".to_owned(), |p| p.1.clone())
    }

    /// The custom fields in use, by key.
    fn field_rows(&self) -> Vec<(String, String)> {
        self.fields
            .iter()
            .filter(|f| !f.archived)
            .map(|f| (f.key.clone(), f.name.clone()))
            .collect()
    }

    /// Who a task or a deal may be for.
    fn people(&self) -> Vec<(String, String)> {
        self.staff
            .iter()
            .filter(|p| !p.email.starts_with("agent:"))
            .map(|p| (p.email.clone(), p.name.clone()))
            .collect()
    }

    fn workflow_name(&self, id: &str) -> String {
        self.workflows
            .iter()
            .find(|(row, _)| row == id)
            .map_or("one that is gone".into(), |(_, name)| name.clone())
    }

    fn field_name(&self, key: &str) -> String {
        self.fields
            .iter()
            .find(|f| f.key == key)
            .map_or_else(|| key.to_owned(), |f| f.name.clone())
    }
}

fn read_parts(c: &rusqlite::Connection, id: i64) -> rusqlite::Result<Option<Parts>> {
    let Some(view) = engine::view(c, id)? else {
        return Ok(None);
    };
    let trigger_problems = view["draft"]["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| engine::trigger_problem(c, t))
        .collect::<rusqlite::Result<_>>()?;
    let (email, text) = channels_connected(c)?;
    let mut examples = HashMap::new();
    for (node, n) in view["draft"]["nodes"].as_object().into_iter().flatten() {
        if n["type"] == "web_request" {
            examples.insert(node.clone(), webstep::example(c, id, node)?);
        }
    }
    let mut unset = Vec::new();
    for (setting, value, words) in [
        ("business_name", "{business_name}", NO_BUSINESS_NAME),
        ("review_link", "{review_link}", NO_REVIEW_LINK),
    ] {
        if db::setting(c, setting)?.is_none_or(|v| v.trim().is_empty()) {
            unset.push((value, words));
        }
    }
    let (mut hook, mut hook_key) = Default::default();
    if flowhook::trigger(&view["draft"]).is_some() {
        hook = flowhook::panel(c, id)?;
        hook_key = flowhook::key_of(c, id)?;
    } else if live_only_hook(&view) {
        hook_key = flowhook::key_of(c, id)?;
    }
    Ok(Some(Parts {
        examples,
        hook,
        hook_key,
        origin: String::new(),
        zone: db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
        stages: db::stage_list(c)?,
        pipelines: db::pipelines(c)?,
        staff: db::names_list(c)?,
        team: alerts::staff(c)?,
        forms: crate::inbox::forms(c)?
            .into_iter()
            .map(|f| (f.id.to_string(), f.name))
            .collect(),
        trigger_problems,
        moved: crate::move_workflows_ui::to_check(c, id)?,
        fields: crate::fields::all(c)?,
        workflows: workflow_names(c, false)?,
        business: send::business_values(c)?.into_iter().map(|v| v.0).collect(),
        unset,
        added: String::new(),
        calls: match crate::email::active(c, "text")? {
            Some(x) if crate::texts::receptionist(&x.settings).is_some() => Calls::Receptionist,
            Some(x) if crate::texts::forwarding(&x.settings).is_some() => Calls::Forwarded,
            Some(x) if x.provider == "telnyx" => Calls::TurnedAway,
            _ => Calls::Off,
        },
        partway: engine::partway(c, id)?,
        daily: engine::daily_partway(c, id)?,
        queued: engine::queued(c, id)?,
        bookings: booking_names(c)?,
        form_gone: engine::workflows_missing_a_form(c)?
            .iter()
            .any(|w| w.0 == id),
        email,
        text,
        agent: crate::cx::ready(c)?,
        view,
    }))
}

fn booking_names(c: &rusqlite::Connection) -> rusqlite::Result<Vec<(String, String)>> {
    Ok(crate::calendar::booking_types(c)?
        .into_iter()
        .map(|t| (t.id.to_string(), t.fields.name))
        .collect())
}

/// `deleted` ones too for what already happened.
fn workflow_names(
    c: &rusqlite::Connection,
    deleted: bool,
) -> rusqlite::Result<Vec<(String, String)>> {
    c.prepare_cached(
        "SELECT id, name FROM workflows WHERE deleted_at IS NULL OR ?1 ORDER BY name, id",
    )?
    .query_map([deleted], |r| {
        Ok((r.get::<_, i64>(0)?.to_string(), r.get(1)?))
    })?
    .collect()
}

/// Only what step sentences name: stages, people, forms, booking types and workflows.
fn names(c: &rusqlite::Connection) -> rusqlite::Result<Parts> {
    Ok(Parts {
        stages: db::stage_list(c)?,
        pipelines: db::pipelines(c)?,
        staff: db::names_list(c)?,
        team: alerts::staff(c)?,
        forms: crate::inbox::form_names(c)?,
        bookings: booking_names(c)?,
        fields: crate::fields::all(c)?,
        workflows: workflow_names(c, true)?,
        ..Default::default()
    })
}

async fn workflow_parts(s: &AppState, id: i64) -> Option<Parts> {
    let mut parts = s.db.call(move |c| read_parts(c, id)).await.ok()??;
    parts.origin = s.origin.clone();
    Some(parts)
}

#[derive(Deserialize, Default)]
pub struct PageQuery {
    step: Option<String>,
    trigger: Option<usize>,
    after: Option<String>,
    key: Option<String>,
    panel: Option<String>,
    remove: Option<String>,
    #[serde(rename = "move")]
    moving: Option<String>,
    zoom: Option<String>,
    view: Option<String>,
    rotate: Option<String>,
    saved: Option<String>,
    added: Option<String>,
    published: Option<String>,
    version: Option<String>,
    contact: Option<String>,
    starts: Option<String>,
    replied: Option<String>,
    q: Option<String>,
}

enum Panel {
    Closed,
    Step {
        id: String,
        removing: bool,
    },
    /// Choosing where a step goes: no panel, the canvas and list offer the places.
    Move {
        id: String,
    },
    Trigger(usize),
    /// Asking before a webhook's address is replaced.
    NewAddress(usize),
    Add {
        after: String,
        key: String,
    },
    AddTrigger,
    Settings,
    Discard,
    /// Asking before turning off with people partway.
    Off,
    Delete,
    Test(Test),
}

/// What a test was asked to try. It is all in the address: a test saves nothing.
#[derive(Clone, Default)]
struct Test {
    /// The published version rather than the draft.
    live: bool,
    /// A contact's id or "sample"; empty while one is being picked.
    contact: String,
    /// Which of the triggers it is tried as.
    starts: usize,
    /// The waits for a reply tried as answered.
    replied: BTreeSet<String>,
    q: String,
}

impl Test {
    fn query(&self) -> String {
        let mut out = "panel=test".to_owned();
        if self.live {
            out.push_str("&version=live");
        }
        if !self.contact.is_empty() {
            out.push_str(&format!("&contact={}", url_encode(&self.contact)));
        }
        if self.starts > 0 {
            out.push_str(&format!("&starts={}", self.starts));
        }
        if !self.replied.is_empty() {
            let ids: Vec<&str> = self.replied.iter().map(String::as_str).collect();
            out.push_str(&format!("&replied={}", url_encode(&ids.join(","))));
        }
        if !self.q.is_empty() {
            out.push_str(&format!("&q={}", url_encode(&self.q)));
        }
        out
    }
}

impl Panel {
    fn of(q: &PageQuery) -> Panel {
        if let Some(id) = &q.step {
            if q.moving.is_some() {
                return Panel::Move { id: id.clone() };
            }
            Panel::Step {
                id: id.clone(),
                removing: q.remove.is_some(),
            }
        } else if let Some(n) = q.trigger {
            match q.rotate {
                Some(_) => Panel::NewAddress(n),
                None => Panel::Trigger(n),
            }
        } else if let Some(key) = &q.key {
            Panel::Add {
                after: q.after.clone().unwrap_or_default(),
                key: key.clone(),
            }
        } else {
            match q.panel.as_deref() {
                Some("settings") => Panel::Settings,
                Some("trigger") => Panel::AddTrigger,
                Some("discard") => Panel::Discard,
                Some("off") => Panel::Off,
                Some("delete") => Panel::Delete,
                Some("test") => Panel::Test(Test {
                    live: q.version.as_deref() == Some("live"),
                    contact: q.contact.clone().unwrap_or_default(),
                    starts: q
                        .starts
                        .as_deref()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0),
                    replied: q
                        .replied
                        .iter()
                        .flat_map(|ids| ids.split(','))
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    q: q.q.clone().unwrap_or_default(),
                }),
                _ => Panel::Closed,
            }
        }
    }

    fn query(&self) -> String {
        match self {
            Panel::Closed => String::new(),
            Panel::Step { id, removing } => {
                let remove = if *removing { "&remove=1" } else { "" };
                format!("step={}{remove}", url_encode(id))
            }
            Panel::Move { id } => format!("step={}&move=1", url_encode(id)),
            Panel::Trigger(n) => format!("trigger={n}"),
            Panel::NewAddress(n) => format!("trigger={n}&rotate=true"),
            Panel::Add { after, key } => {
                format!("after={}&key={}", url_encode(after), url_encode(key))
            }
            Panel::AddTrigger => "panel=trigger".into(),
            Panel::Settings => "panel=settings".into(),
            Panel::Discard => "panel=discard".into(),
            Panel::Off => "panel=off".into(),
            Panel::Delete => "panel=delete".into(),
            Panel::Test(test) => test.query(),
        }
    }
}

/// How the person is looking at the workflow, carried on every link so it works without scripts.
#[derive(Clone, Copy, Default)]
struct At {
    /// None is 100%; "fit", "50" or "75".
    zoom: Option<&'static str>,
    /// None picks by the width of the screen: the list on a phone.
    view: Option<&'static str>,
}

impl At {
    fn of(q: &PageQuery) -> At {
        At {
            zoom: ["fit", "50", "75"]
                .into_iter()
                .find(|z| q.zoom.as_deref() == Some(z)),
            view: ["canvas", "list"]
                .into_iter()
                .find(|v| q.view.as_deref() == Some(v)),
        }
    }

    fn url(&self, path: String, query: &str) -> String {
        let mut parts = vec![query.to_owned()];
        parts.extend(self.zoom.map(|z| format!("zoom={z}")));
        parts.extend(self.view.map(|v| format!("view={v}")));
        parts.retain(|p| !p.is_empty());
        if parts.is_empty() {
            path
        } else {
            format!("{path}?{}", parts.join("&"))
        }
    }

    fn page(&self, id: i64, panel: &Panel) -> String {
        self.url(format!("/workflows/{id}"), &panel.query())
    }

    fn post(&self, id: i64, action: &str) -> String {
        self.url(format!("/workflows/{id}/{action}"), "")
    }
}

fn add_panel(after: &str, key: &str) -> Panel {
    Panel::Add {
        after: after.into(),
        key: key.into(),
    }
}

fn step_panel(id: &str) -> Panel {
    Panel::Step {
        id: id.into(),
        removing: false,
    }
}

/// The two outputs' names, as drawn on the lines. A single output has none.
fn line_label(n: &Value, key: &str) -> &'static str {
    match key {
        "yes" => "Yes",
        "no" => "No",
        "replied" => "They replied",
        "happened" => engine::HAPPENED,
        "failed" => "It failed",
        "next" if n["type"] == "web_request" => "It worked",
        "next" if n["type"] == "ai_reply" => "Replied",
        "handoff" => "Handed to you",
        "next" if edit::outputs(n).len() > 1 => "Time ran out",
        _ => "",
    }
}

fn then_label(n: &Value, key: &str) -> &'static str {
    match key {
        "yes" => "If yes",
        "no" => "If no",
        "replied" => "If they reply",
        "happened" => "If it happens",
        "failed" => "If it fails",
        "handoff" => "If it hands to you",
        _ if n["type"] == "web_request" => "If it works",
        _ if n["type"] == "ai_reply" => "If it replies",
        _ if edit::outputs(n).len() > 1 => "If time runs out",
        _ => "Then",
    }
}

fn trigger_label(t: &Value) -> &'static str {
    edit::TRIGGERS
        .iter()
        .find(|(kind, _)| t["type"] == *kind)
        .map_or("Unknown trigger", |(_, label)| label)
}

fn daily_line(t: &Value) -> String {
    let at = txt(t, "at");
    match t["days"].as_array() {
        None => format!("At {at}"),
        Some(days) => format!(
            "At {at} on {}",
            days.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn trigger_line(t: &Value, parts: &Parts) -> String {
    let (stages, forms) = (&parts.stages, &parts.forms);
    match t["type"].as_str().unwrap_or("") {
        "contact_added" => "Any new contact".into(),
        "started_by_hand" => "One contact at a time".into(),
        "tag_added" => match txt(t, "tag") {
            tag if tag.is_empty() => "Name the tag".into(),
            tag => format!("Tag {tag}"),
        },
        "deal_moved" => match t["stageId"].as_i64() {
            Some(id) => format!("To {}", stage_name(stages, id)),
            None => "Pick a stage".into(),
        },
        "deal_created" => match (t["stageId"].as_i64(), t["pipelineId"].as_i64()) {
            (Some(id), _) => format!("In {}", stage_name(stages, id)),
            (None, Some(id)) => format!("In the {} pipeline", parts.pipeline_name(id)),
            (None, None) => "Any new opportunity".into(),
        },
        "form_submitted" => match edit::shown_id(&t["formId"]) {
            id if id.is_empty() => "Any form".into(),
            id => forms
                .iter()
                .find(|(f, _)| *f == id)
                .map_or("A form that is gone".into(), |(_, name)| name.clone()),
        },
        "call_missed" => "A call is missed".into(),
        "website_visited" => "Known contacts only".into(),
        "call_ended" if t["voicemail"] == true => "They left a message".into(),
        "call_ended" => "Answered or missed".into(),
        "contact_replied" => {
            let by = match edit::shown_channel(&t["channel"]).as_str() {
                "email" => "By email",
                "text" => "By text",
                _ => "By email or text",
            };
            match txt(t, "word") {
                word if word.is_empty() => by.into(),
                word => format!("{by}, says \u{201c}{word}\u{201d}"),
            }
        }
        "webhook" => webhook_line(t, parts),
        "daily" => daily_line(t),
        "booking_made" | "booking_moved" | "booking_cancelled" | "booking_ended"
        | "booking_no_show" => match edit::shown_id(&t["typeId"]) {
            id if id.is_empty() => "Any booking type".into(),
            id => parts
                .bookings
                .iter()
                .find(|(b, _)| *b == id)
                .map_or("A booking type that is gone".into(), |(_, name)| {
                    name.clone()
                }),
        },
        _ => "Pick a trigger".into(),
    }
}

/// The contact's details a webhook can read from a post.
const HOOK_FIELDS: [(&str, &str); 5] = [
    ("email", "Email"),
    ("phone", "Phone"),
    ("name", "Name"),
    ("lastName", "Last name"),
    ("company", "Company"),
];

/// A webhook on its card: how many fields it reads, where a list of paths would be a wall.
fn webhook_count(t: &Value) -> String {
    let read = HOOK_FIELDS.iter().filter(|(f, _)| t[*f].is_string());
    match read.count() + webstep::saves(t).count() {
        0 => "Pick the fields".into(),
        n => plural(n as i64, "field"),
    }
}

/// Which fields of a post a webhook reads, so a change to any shows before publishing.
fn webhook_line(t: &Value, parts: &Parts) -> String {
    let mut said: Vec<String> = HOOK_FIELDS
        .iter()
        .filter_map(|(field, label)| Some(format!("{label} {}", t[*field].as_str()?)))
        .collect();
    let def = json!({ "triggers": [t] });
    let links = webstep::team_links(&def);
    let saved: Vec<String> = webstep::saves(t)
        .map(|(name, path)| {
            let link = if links.contains(&name) {
                " (a link for your team)"
            } else {
                ""
            };
            format!("{{{name}}} {path}{link}")
        })
        .collect();
    if !saved.is_empty() {
        said.push(format!("saves {}", saved.join(" ")));
    }
    if said.is_empty() {
        return "Pick the fields".into();
    }
    if t["existingOnly"] == true {
        said.push("only contacts you have".into());
    }
    if !t["when"].is_null() {
        said.push(format!("only when {}", all_conditions(t, parts)));
    }
    said.join(", ")
}

fn problem_count(label: &mut String, count: usize) {
    if count > 0 {
        let word = if count == 1 { "problem" } else { "problems" };
        label.push_str(&format!(", {count} {word}"));
    }
}

/// Everything the canvas and the list say about a workflow's draft, in flow order.
struct Flow {
    ordered: Vec<(String, usize, &'static str)>,
    positions: HashMap<String, usize>,
    nodes: Map<String, Value>,
    triggers: Vec<canvas::Card>,
    steps: Vec<canvas::Card>,
}

fn flow(
    id: i64,
    parts: &Parts,
    draft: &Value,
    problems: &HashMap<String, Vec<String>>,
    panel: &Panel,
    at: At,
) -> Flow {
    let nodes = obj(&draft["nodes"]);
    let ordered = ordered_nodes(draft);
    let positions = position_map(&ordered);
    let to_step = |to: Option<&str>| {
        to.filter(|to| !to.is_empty()).map(|to| {
            positions
                .get(to)
                .map_or("a removed step".to_owned(), |n| format!("step {n}"))
        })
    };
    let start = to_step(draft["start"].as_str());
    let triggers = draft["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(n, t)| {
            let line = match t["type"].as_str() {
                Some("webhook") => webhook_count(t),
                _ => trigger_line(t, parts),
            };
            let name = trigger_label(t);
            let count = usize::from(parts.trigger_problems.get(n).is_some_and(Option::is_some));
            let mut label = format!("Trigger, {name}, {line}");
            if let Some(start) = &start {
                label.push_str(&format!(", then {start}"));
            }
            problem_count(&mut label, count);
            let own = Panel::Trigger(n);
            canvas::Card {
                link: canvas::Link {
                    href: at.page(id, &own),
                    label,
                    selected: matches!(panel, Panel::Trigger(open) if *open == n),
                },
                icon: "trigger",
                name: name.into(),
                line,
                problems: count,
                ..Default::default()
            }
        })
        .collect();
    let steps = ordered
        .iter()
        .enumerate()
        .map(|(i, (node, _, _))| {
            let n = &nodes[node];
            let kind = n["type"].as_str().unwrap_or("");
            let sentence = step_sentence(n, parts);
            let count = problems.get(node).map_or(0, Vec::len);
            let mut label = format!("Step {}, {sentence}", i + 1);
            for key in edit::outputs(n) {
                let next = to_step(n[*key].as_str()).unwrap_or_else(|| "the enrollment ends".into());
                match line_label(n, key) {
                    "" => label.push_str(&format!(", then {next}")),
                    way => label.push_str(&format!(", {way}: {next}")),
                }
            }
            problem_count(&mut label, count);
            canvas::Card {
                link: canvas::Link {
                    href: at.page(id, &step_panel(node)),
                    label,
                    selected: matches!(panel, Panel::Step { id, .. } | Panel::Move { id } if id == node),
                },
                icon: canvas::icon_for(kind),
                name: format!("{}  {}", i + 1, step_label(kind)),
                line: sentence,
                problems: count,
                ..Default::default()
            }
        })
        .collect();
    Flow {
        ordered,
        positions,
        nodes,
        triggers,
        steps,
    }
}

/// Where on the workflow a line is, in words.
fn place_words(f: &Flow, after: &str, key: &str) -> String {
    if key == "start" {
        return "before step 1".into();
    }
    let n = f.positions.get(after).copied().unwrap_or(0);
    match line_label(&f.nodes[after], key) {
        "" => format!("after step {n}"),
        way => format!("after step {n}, {way}"),
    }
}

/// The lines a step could be moved onto, in flow order: exactly those the move accepts.
fn places<'a>(
    draft: &'a Value,
    f: &'a Flow,
    id: &'a str,
) -> impl Iterator<Item = (&'a str, &'static str)> {
    let one_way = f.nodes.get(id).is_some_and(|n| edit::outputs(n).len() == 1);
    std::iter::once(("", "start"))
        .chain(f.ordered.iter().flat_map(|(node, _, _)| {
            edit::outputs(&f.nodes[node])
                .iter()
                .map(move |key| (node.as_str(), *key))
        }))
        .filter(move |(after, key)| {
            one_way && edit::move_step(&mut draft.clone(), id, after, key).is_ok()
        })
}

/// A step being moved and the places it can go.
struct Moving<'a> {
    id: &'a str,
    places: Vec<(&'a str, &'static str)>,
}

impl Moving<'_> {
    /// What the "Put it here" button for a line sends, if the step can go there.
    fn value(&self, after: &str, key: &str) -> Option<String> {
        self.places
            .contains(&(after, key))
            .then(|| format!("{key}:{after}"))
    }
}

/// The + for one line: where it leads and what it is called.
fn plus(id: i64, f: &Flow, after: &str, key: &str, panel: &Panel, at: At) -> canvas::Link {
    let label = if key == "start" && f.ordered.is_empty() {
        "Add the first step".to_owned()
    } else {
        format!("Add a step {}", place_words(f, after, key))
    };
    canvas::Link {
        href: at.page(id, &add_panel(after, key)),
        label,
        selected: matches!(panel, Panel::Add { after: a, key: k } if a == after && k == key),
    }
}

fn add_trigger_link(id: i64, panel: &Panel, at: At) -> canvas::Link {
    canvas::Link {
        href: at.page(id, &Panel::AddTrigger),
        label: "Add trigger".into(),
        selected: matches!(panel, Panel::AddTrigger),
    }
}

fn drawing(
    id: i64,
    start: Option<&str>,
    f: &Flow,
    panel: &Panel,
    at: At,
    can_write: bool,
    moving: Option<&Moving>,
) -> Markup {
    let steps: Vec<canvas::Step<'_>> = f
        .ordered
        .iter()
        .map(|(node, _, _)| canvas::Step {
            id: node,
            outs: edit::outputs(&f.nodes[node])
                .iter()
                .map(|key| {
                    (
                        *key,
                        f.nodes[node][*key].as_str().filter(|to| !to.is_empty()),
                    )
                })
                .collect(),
        })
        .collect();
    // The card that adds another trigger, last in their row.
    let add = (can_write && moving.is_none() && f.triggers.len() < 5)
        .then(|| add_trigger_link(id, panel, at));
    let layout = canvas::layout(&steps, start, f.triggers.len() + usize::from(add.is_some()));
    let mark = |after: &str, key: &str| match moving {
        Some(moving) => moving.value(after, key).map(|value| canvas::Mark::Put {
            value,
            label: format!("Put it here, {}", place_words(f, after, key)),
        }),
        None => can_write.then(|| canvas::Mark::Add(plus(id, f, after, key, panel, at))),
    };
    let wires: Vec<(Option<canvas::Mark>, &'static str)> = layout
        .lines
        .iter()
        .map(|line| match line.from {
            canvas::From::Trigger => (line.at.and_then(|_| mark("", "start")), ""),
            canvas::From::Out(i, key) => {
                let node = &f.ordered[i].0;
                (mark(node, key), line_label(&f.nodes[node], key))
            }
        })
        .collect();
    canvas::draw(&canvas::Drawing {
        layout: &layout,
        triggers: &f.triggers,
        add,
        steps: &f.steps,
        wires: &wires,
        zoom: match at.zoom {
            Some("fit") => None,
            Some(z) => z.parse().ok(),
            None => Some(100),
        },
    })
}

/// The workflow top to bottom, each row opening the same panel. The phone and screen reader view.
fn list_view(
    f: &Flow,
    moving: Option<&Moving>,
    add_trigger: Option<canvas::Link>,
    add: impl Fn(&str, &str) -> Option<canvas::Link>,
) -> Markup {
    let row = |card: &canvas::Card, depth: usize, number: String, edge: &str, text: &str| {
        html! {
            li class=(format!("flow-row depth-{}", depth.min(4))) {
                a href=(card.link.href) aria-label=(card.link.label) aria-current=[card.link.selected.then_some("true")] {
                    span.flow-text {
                        @if !edge.is_empty() { span.branch { (edge) } " " }
                        (number) (text)
                    }
                    @if card.problems > 0 {
                        span.state-chip.state-bad { (card.problems) @if card.problems == 1 { " problem" } @else { " problems" } }
                    }
                }
            }
        }
    };
    // What a line offers: a place for the step being moved, or else a new step.
    let line = |after: &str, key: &str, depth: usize, way: &str| {
        let class = format!("flow-row depth-{}", depth.min(4));
        html! {
            @if let Some(moving) = moving {
                @if let Some(value) = moving.value(after, key) {
                    li class=(class) {
                        button.picker-button type="submit" name="to" value=(value) {
                            span.picker-title { "Put it here" }
                            span.picker-note { (place_words(f, after, key)) }
                        }
                    }
                }
            } @else if let Some(add) = add(after, key) {
                li class=(class) {
                    a.add-here href=(add.href) aria-label=(add.label) aria-current=[add.selected.then_some("true")] {
                        @if !way.is_empty() { span.branch { (way) } }
                        "+ Add a step"
                    }
                }
            }
        }
    };
    let mut led_to = HashSet::new();
    let joined: HashSet<&str> = f
        .nodes
        .values()
        .flat_map(|n| edit::outputs(n).iter().filter_map(|key| n[*key].as_str()))
        .filter(|to| f.nodes.contains_key(*to) && !led_to.insert(*to))
        .collect();
    // What one way out of a step shows: where it goes if the order cannot, and its +.
    let out = |node: &str, key: &str, depth: usize| {
        let way = line_label(&f.nodes[node], key);
        html! {
            // A line into a step others lead to too says so.
            @if let Some(to) = f.nodes[node][key].as_str().filter(|to| joined.contains(to)) {
                li class=(format!("flow-row depth-{}", depth.min(4))) {
                    p.t-meta {
                        @if !way.is_empty() { (way) ": " }
                        "goes to step " (f.positions.get(to).copied().unwrap_or(0))
                    }
                }
            }
            (line(node, key, depth, way))
        }
    };
    // Each way out sits just above the steps it leads to. One whose steps come later waits for
    // them; one that leads nowhere new waits until the path above it has ended.
    let mut held: Vec<(usize, Option<&str>, &str, &str)> = Vec::new();
    let mut steps = Vec::new();
    for (i, ((node, depth, edge), card)) in f.ordered.iter().zip(&f.steps).enumerate() {
        let mut due = Vec::new();
        held.retain(|&(d, to, from, key)| {
            let now = to.map_or(*depth <= d, |to| to == node);
            if now {
                due.push((from, key, d));
            }
            !now
        });
        steps.extend(
            due.into_iter()
                .rev()
                .map(|(from, key, d)| out(from, key, d)),
        );
        steps.push(row(card, *depth, format!("{}. ", i + 1), edge, &card.line));
        let n = &f.nodes[node];
        let follows = f.ordered.get(i + 1).map(|(id, _, _)| id.as_str());
        let keys = edit::outputs(n);
        let (mut here, mut into_next) = (Vec::new(), Vec::new());
        for key in keys {
            let to = n[*key].as_str().filter(|to| f.nodes.contains_key(*to));
            let own = to.filter(|to| !joined.contains(to));
            if to.is_some() && to == follows {
                into_next.push(out(node, key, *depth));
            } else if own.is_none()
                && (into_next.is_empty() || (keys.contains(&"next") && *key != "next"))
            {
                here.push(out(node, key, *depth));
            } else {
                held.push((*depth, own, node.as_str(), *key));
            }
        }
        steps.append(&mut here);
        steps.append(&mut into_next);
    }
    steps.extend(
        held.into_iter()
            .rev()
            .map(|(d, _, from, key)| out(from, key, d)),
    );
    html! {
        ol.flow-list aria-label="Steps" {
            @for card in &f.triggers {
                (row(card, 0, String::new(), "When", &format!("{}: {}", card.name, card.line)))
            }
            @if let Some(add) = &add_trigger {
                li.flow-row {
                    a.add-here href=(add.href) aria-current=[add.selected.then_some("true")] { "+ Add new trigger" }
                }
            }
            @if !f.ordered.is_empty() { (line("", "start", 0, "")) }
            @for item in &steps { (item) }
        }
    }
}

fn view_tools(page: impl Fn(At) -> String, at: At) -> Markup {
    let zoom = |z: Option<&'static str>| page(At { zoom: z, ..at });
    let (out, in_) = match at.zoom {
        None => (Some("75"), None),
        Some("75") => (Some("50"), None),
        Some("50") => (Some("50"), Some("75")),
        _ => (Some("50"), None),
    };
    let view = |v: &'static str| {
        page(At {
            view: Some(v),
            ..at
        })
    };
    html! {
        nav.flow-tools aria-label="View" {
            div.zoom {
                a.btn href=(zoom(out)) data-zoom="out" aria-label="Zoom out" { "\u{2212}" }
                a.btn href=(zoom(in_)) data-zoom="in" aria-label="Zoom in" { "+" }
                a.btn href=(zoom(Some("fit"))) data-zoom="fit" { "Fit" }
            }
            div.views {
                a.btn.to-canvas href=(view("canvas")) aria-current=[(at.view == Some("canvas")).then_some("true")] { "Canvas" }
                a.btn.to-list href=(view("list")) aria-current=[(at.view == Some("list")).then_some("true")] { "List" }
            }
        }
    }
}

/// A list of choices. A stored value that is not among them stays chosen, never swapped.
fn choices(rows: &[(String, String)], shown: &str, none: &str, gone: &str) -> Markup {
    html! {
        option value="" selected[shown.is_empty()] { (none) }
        @if !shown.is_empty() && !rows.iter().any(|(value, _)| value == shown) {
            option value=(shown) selected { (gone) }
        }
        @for (value, label) in rows {
            option value=(value) selected[value == shown] { (label) }
        }
    }
}

/// A select with no empty choice of its own.
fn options(rows: &[(&str, &str)], shown: &str) -> Markup {
    html! {
        @if !rows.iter().any(|(value, _)| *value == shown) {
            option value=(shown) selected { "Choose" }
        }
        @for (value, label) in rows {
            option value=(value) selected[*value == shown] { (label) }
        }
    }
}

/// A large box. The parser drops one newline after the tag, so one is written for it.
fn area_field(name: &str, label: &str, value: &str, can_write: bool) -> Markup {
    html! {
        label.field { span.field-label { (label) }
            textarea.textarea rows="6" name=(name) maxlength="10000" disabled[!can_write] { "\n" (edit::area(value)) }
        }
    }
}

fn line_field(name: &str, label: &str, value: &Value, max: usize, can_write: bool) -> Markup {
    html! {
        label.field { span.field-label { (label) }
            input.input type="text" name=(name) value=(edit::shown_text(value)) maxlength=(max) disabled[!can_write];
        }
    }
}

const ONE_OF_HINT: &str = "Values, with commas between";

/// One condition of a webhook's "Only when": a place in the post, picked from the example.
fn post_row(
    c: usize,
    cond: &Value,
    rows: &[(String, String)],
    added: &str,
    can_write: bool,
) -> Markup {
    let shown = edit::shown_condition(Some(cond));
    let name = |part: &str| format!("cond.{c}.{part}");
    let paths: Vec<(String, String)> = rows
        .iter()
        .map(|(path, _)| (path.clone(), readable(path)))
        .collect();
    let listed = shown.op == "one_of";
    html! {
        div.condition-row.scroll-here[added == format!("cond.{c}")] {
            select.select name=(name("name")) disabled[!can_write] aria-label="Field of the post" {
                (choices(&paths, &shown.name, "Choose a field", &readable(&shown.name)))
            }
            input type="hidden" name=(name("field")) value="post";
            select.select name=(name("op")) disabled[!can_write] aria-label="Condition" data-reload="" {
                (options(edit::operations("post"), &shown.op))
            }
            @if shown.op != "set" {
                span.condition-value {
                    input.input type="text" name=(name("valueText")) value=(shown.text) maxlength=(if listed { engine::LIST_CHARS } else { webstep::VALUE_CHARS }) placeholder=(if listed { ONE_OF_HINT } else { "Value" }) disabled[!can_write] aria-label="Condition value";
                }
            }
            @if can_write {
                button.icon-button.condition-remove type="submit" name="cond" value=(format!("remove:{c}")) aria-label="Remove this condition" { "×" }
            }
        }
    }
}

/// "Only when": which posts start the workflow at all.
fn only_when_fields(
    t: &Value,
    posted: &[(String, String)],
    added: &str,
    can_write: bool,
) -> Markup {
    let (mode, rows) = edit::conditions(t);
    html! {
        @if can_write || !rows.is_empty() {
            span.field-label { "Only when (optional)" }
            @if rows.len() >= 2 {
                select.select.when-mode name="whenMode" disabled[!can_write] aria-label="When" {
                    (options(&[("all", "all of these are true"), ("any", "any of these is true")], mode))
                }
            }
            @if !rows.is_empty() {
                div.condition-list {
                    @for (c, cond) in rows.iter().enumerate() { (post_row(c, cond, posted, added, can_write)) }
                }
            }
            @if can_write && rows.len() < 10 {
                button.btn.condition-add type="submit" name="cond" value="add" { "Add condition" }
            }
            p.t-meta { "Any other post does nothing and makes no contact." }
        }
    }
}

fn condition_row(
    c: usize,
    cond: Option<&Value>,
    parts: &Parts,
    values: &[&str],
    // In a run there is a deal and a start to ask about.
    in_run: bool,
    can_write: bool,
) -> Markup {
    let shown = edit::shown_condition(cond);
    let draft = &parts.view["draft"];
    let starts: Vec<(&str, &str)> = edit::TRIGGERS
        .into_iter()
        .filter(|(kind, _)| {
            let triggers = draft["triggers"].as_array();
            triggers.is_some_and(|ts| ts.iter().any(|t| t["type"] == *kind))
        })
        .collect();
    let name = |part: &str| format!("cond.{c}.{part}");
    let saved = !values.is_empty() || shown.field == "value";
    let customs = parts.field_rows();
    let custom = !customs.is_empty() || shown.field == "custom";
    let saved_label = format!("A value from {}", saved_from(draft));
    let fields: Vec<(&str, &str)> = edit::CONDITION_FIELDS
        .into_iter()
        .filter(|(field, _)| *field != "value" || saved)
        .filter(|(field, _)| *field != "custom" || custom)
        .filter(|(field, _)| *field != "deal_stage" || in_run)
        .filter(|(field, _)| {
            *field != "trigger" || in_run && starts.len() > 1 || shown.field == "trigger"
        })
        .map(|(field, label)| match field {
            "value" => (field, saved_label.as_str()),
            _ => (field, label),
        })
        .collect();
    let listed = shown.op == "one_of";
    let compares =
        shown.field == "custom" && !matches!(shown.op.as_str(), "set" | "unset" | "one_of");
    // What a choice or a yes or no field can hold, picked instead of typed.
    let holds: Vec<(String, String)> = parts
        .fields
        .iter()
        .find(|f| compares && shown.op != "contains" && f.key == shown.name)
        .map(|f| match f.kind.as_str() {
            "choice" => f.options.clone(),
            "yesno" => vec!["yes".into(), "no".into()],
            _ => Vec::new(),
        })
        .unwrap_or_default()
        .into_iter()
        .map(|option| (option.clone(), option))
        .collect();
    let from: Vec<(String, String)> = values
        .iter()
        .map(|v| {
            (
                (*v).to_owned(),
                format!("{{{v}}} from {}", saved_from(draft)),
            )
        })
        .collect();
    let names: Vec<(String, String)> = values
        .iter()
        .map(|v| ((*v).to_owned(), (*v).to_owned()))
        .collect();
    let ops = json!(
        edit::CONDITION_FIELDS
            .iter()
            .map(|(field, _)| (*field, edit::operations(field)))
            .collect::<std::collections::BTreeMap<_, _>>()
    )
    .to_string();
    html! {
        div.condition-row.scroll-here[parts.added == format!("cond.{c}")] data-condition-field=(shown.field) data-ops=(ops) {
            // Redrawn: the script knows only some of the fields.
            select.select name=(name("field")) disabled[!can_write] aria-label="Condition field" data-condition-field-select="" data-reload="blank" {
                (options(&fields, &shown.field))
            }
            @if shown.field == "value" {
                select.select name=(name("name")) disabled[!can_write] aria-label="Which saved value" {
                    (choices(&names, &shown.name, "Choose a value", "A value that isn't set here"))
                }
            }
            @if shown.field == "custom" {
                select.select name=(name("name")) disabled[!can_write] aria-label="Which custom field" data-reload="" {
                    (choices(&customs, &shown.name, "Choose a field", "A field that isn't in use"))
                }
            }
            select.select name=(name("op")) disabled[!can_write] aria-label="Condition" data-condition-op="" data-reload=[matches!(shown.field.as_str(), "owner" | "custom" | "value").then_some("")] {
                (options(edit::operations(&shown.field), &shown.op))
            }
            @if shown.field == "trigger" {
                span.condition-value {
                    select.select name=(name("valueText")) disabled[!can_write] aria-label="Which trigger" { (options(&starts, &shown.text)) }
                }
            }
            @if compares && (!from.is_empty() || !shown.from.is_empty()) {
                span.condition-value {
                    select.select name=(name("from")) disabled[!can_write] aria-label="Compare with" data-reload="" {
                        (choices(&from, &shown.from, if holds.is_empty() { "What I type" } else { "What I pick" }, "A value that isn't set here"))
                    }
                }
            }
            @if !holds.is_empty() && shown.from.is_empty() {
                span.condition-value {
                    select.select name=(name("valueText")) disabled[!can_write] aria-label="Condition value" {
                        (choices(&holds, &shown.text, "Choose", &shown.text))
                    }
                }
            } @else if shown.field != "trigger" && shown.from.is_empty() { span.condition-value data-condition-text hidden[!(matches!(shown.field.as_str(), "tag" | "value" | "custom" | "reply") || shown.field == "owner" && shown.op == "is")] {
                input.input type="text" name=(name("valueText")) value=(shown.text) maxlength=(if listed { engine::LIST_CHARS } else { 200 }) placeholder=(if listed { ONE_OF_HINT } else { "Value" }) disabled[!can_write] aria-label="Condition value";
            } }
            span.condition-value data-condition-stage hidden[shown.field != "deal_stage"] {
                select.select name=(name("valueStage")) disabled[!can_write] aria-label="Stage" {
                    (choices(&parts.stage_rows(), &shown.stage, "Choose a stage", "A stage that is gone"))
                }
            }
            @if can_write {
                button.icon-button.condition-remove type="submit" name="cond" value=(format!("remove:{c}")) aria-label="Remove this condition" { "×" }
            }
        }
    }
}

/// Where the values a draft saves come from, as it follows "A value from".
fn saved_from(draft: &Value) -> &'static str {
    let posted = flowhook::trigger(draft).is_some_and(|t| webstep::saves(t).next().is_some());
    let answered = webstep::every_save(draft).count()
        > flowhook::trigger(draft).map_or(0, |t| webstep::saves(t).count());
    match (posted, answered) {
        (true, true) => "the post or a web request",
        (false, true) => "a web request",
        _ => "the post",
    }
}

/// Which links a step leaves out: the box would show them, and nothing would arrive.
fn link_note(kind: &str, draft: &Value, values: &[&str]) -> Option<String> {
    let links = webstep::team_links(draft);
    let (marked, plain): (Vec<&str>, Vec<&str>) = values.iter().partition(|v| links.contains(v));
    let named = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| format!("{{{n}}}")).collect();
        names.join(" ")
    };
    match kind {
        "alert_team" | "add_task" if !plain.is_empty() => {
            let mark = if flowhook::trigger(draft).is_some() {
                " To show your team one from the post, open the trigger and mark it as a link."
            } else {
                ""
            };
            Some(format!("A link in {} is left out.{mark}", named(&plain)))
        }
        "send_email" | "send_text" | "add_note" | "create_deal" if !values.is_empty() => {
            Some(format!("A link in {} is left out here.", named(values)))
        }
        "update_field" if !marked.is_empty() => Some(format!(
            "{} is a link for your team only, so it is left out here.",
            named(&marked)
        )),
        _ => None,
    }
}

/// The saved values set on every way to a step of the draft.
fn values_here<'a>(draft: &'a Value, node: &str) -> Vec<&'a str> {
    let (Some(nodes), Some(start)) = (draft["nodes"].as_object(), draft["start"].as_str()) else {
        return Vec::new();
    };
    let mut here: Vec<&str> = webstep::available(draft, nodes, start)
        .remove(node)
        .into_iter()
        .flatten()
        .collect();
    here.sort_unstable();
    here
}

fn step_fields(n: &Value, node: &str, parts: &Parts, can_write: bool) -> Markup {
    let kind = n["type"].as_str().unwrap_or("");
    let values = values_here(&parts.view["draft"], node);
    let named: Vec<String> = values.iter().map(|v| format!("{{{v}}}")).collect();
    html! {
        @if kind == "add_tag" || kind == "remove_tag" {
            (line_field("tag", "Tag", &n["tag"], 100, can_write))
        }
        @if kind == "send_email" {
            (line_field("subject", "Subject", &n["subject"], 200, can_write))
            label.field { span.field-label { "Look" }
                select.select name="layout" disabled[!can_write] data-reload="" {
                    (options(&[("plain", "Plain"), ("designed", "Designed")], if design::is(n) { "designed" } else { "plain" }))
                }
            }
            @if design::is(n) {
                (line_field("preview", "Preview text (optional)", &n["preview"], design::PREVIEW_MAX, can_write))
            }
        }
        @if kind == "send_email" || kind == "send_text" {
            (area_field("body", "Message", n["body"].as_str().unwrap_or(""), can_write))
        }
        @if kind == "send_email" && design::is(n) {
            (design_help(&edit::shown_id(&parts.view["id"]), node, can_write))
        }
        @if kind == "alert_team" {
            (alert_fields(n, parts, &named, can_write))
        }
        @if kind == "add_task" {
            (line_field("title", "Task", &n["title"], 200, can_write))
            label.field { span.field-label { "Due in days (today if empty)" }
                input.input type="number" min="0" max="365" name="dueInDays" value=(edit::shown_number(&n["dueInDays"])) disabled[!can_write];
            }
            (owner_field(n, parts, can_write))
            (fallback_field(n, parts, can_write))
            (more(!n["body"].is_null(), area_field("body", "Description", n["body"].as_str().unwrap_or(""), can_write)))
        }
        @if kind == "opt_out" {
            label.field { span.field-label { "Opt them out of" }
                select.select name="channel" disabled[!can_write] {
                    (options(&[("email", "Email"), ("text", "Texts"), ("both", "Email and texts")], &edit::shown_text(&n["channel"])))
                }
            }
            p.t-meta { "Nothing in a workflow can opt them back in." }
        }
        @if kind == "stop_workflow" {
            @let own = edit::shown_id(&parts.view["id"]);
            @let others: Vec<(String, String)> = parts.workflows.iter().filter(|(id, _)| *id != own).cloned().collect();
            label.field { span.field-label { "Workflow" }
                select.select name="workflowId" disabled[!can_write] {
                    (choices(&others, &edit::shown_id(&n["workflowId"]), "Choose a workflow", "A workflow that is gone"))
                }
            }
            p.t-meta { "Stops it for this contact, with any message it still had to send." }
        }
        @if kind == "start_workflow" {
            @let own = edit::shown_id(&parts.view["id"]);
            @let others: Vec<(String, String)> = parts.workflows.iter().filter(|(id, _)| *id != own).cloned().collect();
            label.field { span.field-label { "Workflow" }
                select.select name="workflowId" disabled[!can_write] {
                    (choices(&others, &edit::shown_id(&n["workflowId"]), "Choose a workflow", "A workflow that is gone"))
                }
            }
            p.t-meta { "Starts it for this contact, if it is on and not paused. Its own rule on going through it again still holds." }
        }
        @if kind == "not_moved" {
            p { (txt(n, "title")) }
        }
        @if kind == "add_note" {
            (area_field("body", "Note", n["body"].as_str().unwrap_or(""), can_write))
        }
        @if kind == "move_deal" {
            label.field { span.field-label { "Stage" }
                select.select name="stageId" disabled[!can_write] {
                    (choices(&parts.stage_rows(), &edit::shown_id(&n["stageId"]), "Choose a stage", "A stage that is gone"))
                }
            }
            p.t-meta { "Skipped for someone with no open opportunity. Create opportunity can move one or make one." }
        }
        @if kind == "create_deal" {
            (line_field("title", "Opportunity title", &n["title"], 200, can_write))
            @let currency = edit::shown_currency(n);
            label.field { span.field-label { "Value (optional)" }
                input.input type="text" inputmode="decimal" name="value" value=(edit::shown_value(n)) maxlength="32" disabled[!can_write];
            }
            @if currency != "USD" {
                p.t-meta { "Typed in " (currency) ". Opportunities are in US dollars now: check the value and save." }
            }
            label.field { span.field-label { "Stage" }
                select.select name="stageId" disabled[!can_write] {
                    (choices(&parts.stage_rows(), &edit::shown_id(&n["stageId"]), "Choose a stage", "A stage that is gone"))
                }
            }
            label.field { span.field-label { "If they already have an open opportunity" }
                select.select name="ifOpen" disabled[!can_write] data-reload="" {
                    @let shown = edit::shown_text(&n["ifOpen"]);
                    // Written out, the default stays written out.
                    @let another = if shown == "another" { "another" } else { "" };
                    (options(&[(another, "Make another"), ("move", "Move it to this stage")], &shown))
                }
            }
            @if n["ifOpen"] == "move" { p.t-meta { "Moves the one that changed last, and keeps its title, value and owner." } }
            (owner_field(n, parts, can_write))
            (fallback_field(n, parts, can_write))
        }
        @if kind == "assign_owner" {
            label.field { span.field-label { "Owner" }
                select.select name="owner" disabled[!can_write] {
                    (choices(&parts.people(), &edit::shown_text(&n["owner"]), "Choose someone", &edit::shown_text(&n["owner"])))
                }
            }
        }
        @if kind == "update_field" {
            (field_fields(n, parts, can_write))
        }
        @if kind == "wait" {
            @let wait = edit::shown_wait(n);
            div.wait-row data-wait-row {
                label.field { span.field-label { "How to wait" }
                    select.select name="waitKind" disabled[!can_write] data-wait-kind="" data-reload="blank" {
                        @let before = (wait.kind == "before" || engine::booking_ahead(&parts.view["draft"]))
                            .then_some(("before", "Wait until this long before the booking"));
                        (options(&[("for", "Wait for"), ("until", "Wait until a day or time"), ("reply", "Wait until they reply, at most"), ("event", "Wait until something happens, at most")].into_iter().chain(before).collect::<Vec<_>>(), wait.kind))
                    }
                }
                div.wait-fields data-wait-for hidden[wait.kind == "until"] {
                    input.input type="number" min="1" max="525600" name="waitValue" value=(wait.value) disabled[!can_write] aria-label="How long";
                    select.select name="waitUnit" disabled[!can_write] aria-label="Unit" {
                        (options(&[("minutes", "minutes"), ("hours", "hours"), ("days", "days")], &wait.unit))
                    }
                }
                div data-wait-until hidden[wait.kind != "until"] {
                    div.wait-fields {
                        @let days: Vec<(String, String)> = engine::DAYS.into_iter().zip(DAY_NAMES).chain([(edit::WEEKDAYS, "Weekdays")]).map(|(d, name)| (d.into(), name.into())).collect();
                        select.select name="day" disabled[!can_write] aria-label="Day" {
                            (choices(&days, &wait.day, "Any day", &days_words(&n["days"])))
                        }
                        input.input type="time" name="until" value=(wait.until) disabled[!can_write] aria-label="Time of day";
                    }
                    (more(!wait.end.is_empty(), html! {
                        label.field { span.field-label { "Or any time from then until" }
                            input.input type="time" name="windowEnd" value=(wait.end) disabled[!can_write];
                        }
                        p.t-meta { "Someone who gets here between the two goes straight on. " (time::zone_words(&parts.zone)) "." }
                    }))
                }
            }
            @if wait.kind == "event" {
                (event_fields(&n["event"], parts, can_write))
            }
        }
        @if kind == "if" {
            @let (mode, rows) = edit::conditions(n);
            @if rows.len() >= 2 {
                select.select.when-mode name="whenMode" disabled[!can_write] aria-label="When" {
                    (options(&[("all", "all of these are true"), ("any", "any of these is true")], mode))
                }
            }
            div.condition-list {
                @for c in 0..rows.len().max(1) {
                    (condition_row(c, rows.get(c), parts, &values, true, can_write))
                }
            }
            @if can_write && rows.len() < 10 {
                button.btn.condition-add type="submit" name="cond" value="add" { "Add condition" }
            }
        }
        @if kind == "notify" {
            p.t-meta { "This step is not ready yet." }
        }
        @if kind == "web_request" {
            (web_fields(n, &named, can_write))
        }
        @if kind == "ai_reply" {
            (line_field("goal", "Goal (optional)", &n["goal"], engine::GOAL_MAX, can_write))
            p.t-meta { "Cx Agent drafts a reply to their latest message. It sends one only where auto-reply may." }
        }
        @if matches!(kind, "send_email" | "send_text") {
            p.t-meta.web-note { "Values you can use: " (fillable(&parts.view["draft"], &named)) }
            @let booked = alerts::booked(&parts.view["draft"]);
            details.web-answer {
                summary { "More values" }
                p.t-meta.web-note { (send::CUSTOMER_FIELDS.iter().filter(|f| booked || !f.starts_with("booking_")).map(|f| format!("{{{f}}}")).collect::<Vec<_>>().join(" ")) }
                @if booked { p.t-meta { "{booking_link} is where they change or cancel their own booking." } }
            }
        } @else if matches!(kind, "add_task" | "create_deal") {
            p.t-meta.web-note { "Values you can use: {full_name} {phone} {email} {company} " (named.join(" ")) }
        } @else if !named.is_empty() && matches!(kind, "add_note" | "update_field") {
            p.t-meta.web-note { "Values from " (saved_from(&parts.view["draft"])) ": " (named.join(" ")) }
        }
        @if let Some(note) = link_note(kind, &parts.view["draft"], &values) {
            p.t-meta.web-note { (note) }
        }
        @if matches!(kind, "send_email" | "send_text" | "alert_team" | "add_note" | "add_task" | "create_deal") {
            @let customs = parts.field_rows();
            @if !customs.is_empty() {
                p.t-meta.web-note { "Custom fields you can use: " (customs.iter().map(|(key, _)| format!("{{field.{key}}}")).collect::<Vec<_>>().join(" ")) }
            }
            @if parts.business.is_empty() {
                p.t-meta.web-note { "A link you use a lot can be saved in " a href="/settings" { "Settings" } " and used here, like {business.meeting_link}." }
            } @else {
                p.t-meta.web-note { "Business values you can use: " (parts.business.iter().map(|name| format!("{{business.{name}}}")).collect::<Vec<_>>().join(" ")) }
            }
        }
    }
}

/// What the box of a designed email understands, and where to see the result.
fn design_help(id: &str, node: &str, can_write: bool) -> Markup {
    html! {
        (design_words(", {booking_link}"))
        @if can_write { a.btn.panel-add href=(format!("/workflows/{id}/email/{node}")) { "See how it looks" } }
    }
}

/// How to write a designed email. `booking` names the value only a booking's workflow has.
pub(crate) fn design_words(booking: &str) -> Markup {
    html! {
        details.web-answer {
            summary { "How to add headings, links and pictures" }
            p.msg-body {
                "# A heading\n**bold** and *italic*\n[a link](https://example.com)\n- a list\n"
                "![A loaf of bread](https://example.com/loaf.jpg)\n[Button: Book a table](https://example.com/book)"
            }
            p.t-meta { "Put a picture or a button on a line of its own. A link or button can also go to {review_link}" (booking) " or one saved in Settings, like {business.meeting_link}." }
        }
    }
}

/// The choices few workflows need, closed until one is made.
fn more(open: bool, body: Markup) -> Markup {
    html! { details.web-answer open[open] { summary { "More" } (body) } }
}

/// Who a new task or deal is for.
fn owner_field(n: &Value, parts: &Parts, can_write: bool) -> Markup {
    let shown = edit::shown_text(&n["owner"]);
    html! {
        label.field { span.field-label { "For" }
            select.select name="owner" disabled[!can_write] {
                (choices(&parts.people(), &shown, "The contact's owner", &shown))
            }
        }
    }
}

fn fallback_field(n: &Value, parts: &Parts, can_write: bool) -> Markup {
    let shown = edit::shown_text(&n["fallback"]);
    html! {
        label.field { span.field-label { "If they have no owner" }
            select.select name="fallback" disabled[!can_write] {
                (choices(&parts.people(), &shown, "Nobody", &shown))
            }
        }
    }
}

/// A tick box, with word that the panel had one.
fn switch_field(key: &str, label: &str, on: bool, can_write: bool) -> Markup {
    html! {
        input type="hidden" name=(format!("{key}Shown")) value="1";
        label.choice {
            input.check type="checkbox" name=(key) value="true" checked[on] disabled[!can_write];
            span { (label) }
        }
    }
}

/// What this number's setup can tell of a call, in words.
fn call_fields(t: &Value, parts: &Parts, can_write: bool) -> Markup {
    html! {
        // Only the receptionist takes a message, so elsewhere there is nothing to pick.
        @if t["voicemail"] == true || matches!(parts.calls, Calls::Receptionist) {
            (switch_field("voicemail", "Only when they left a message", t["voicemail"] == true, can_write))
        }
        p.t-meta {
            @match parts.calls {
                Calls::Receptionist => "The AI receptionist answers your calls. A message is one it took. Someone who hangs up without a word counts only if you already have them as a contact.",
                Calls::Forwarded => "Your calls ring your own phone. HighWest can't tell your phone's voicemail from you answering, so both count as answered.",
                Calls::TurnedAway => "HighWest turns every call to this number away, so each one counts as missed.",
                Calls::Off => "HighWest doesn't answer this number. It hears of a call once it is over, if the number reports to it, and can't tell a voicemail from you answering.",
            }
        }
    }
}

/// Which fields a step sets, and to what.
fn field_fields(n: &Value, parts: &Parts, can_write: bool) -> Markup {
    let count = engine::field_rows(n).count();
    html! {
        @for (i, row) in engine::field_rows(n).enumerate() {
            (field_row(i, row, parts, can_write))
            @if can_write && count > 1 {
                button.btn type="submit" name="row" value=(format!("remove:{i}")) { "Remove this field" }
            }
        }
        p.t-meta { @if count > 1 { "These replace what the fields hold." } @else { "This replaces what the field holds." } }
        @if can_write && count < engine::MOST_FIELDS {
            button.btn.condition-add type="submit" name="row" value="add" { "Set another field" }
        }
    }
}

fn field_row(i: usize, n: &Value, parts: &Parts, can_write: bool) -> Markup {
    let name = |key: &str| edit::field_box(i, key);
    let key = edit::shown_text(&n["field"]);
    let field = parts.fields.iter().find(|f| f.key == key);
    let value = n["value"].as_str().unwrap_or("");
    html! {
        label.field { span.field-label { "Field" }
            select.select name=(name("field")) disabled[!can_write] data-reload="" {
                (choices(&parts.field_rows(), &key, "Choose a field", "A field that isn't in use"))
            }
        }
        @if field.is_some_and(|f| f.kind == "long") {
            label.field { span.field-label { "Set it to" }
                textarea.textarea rows="6" name=(name("value")) maxlength=(crate::fields::LONG) disabled[!can_write] { "\n" (edit::area(value)) }
            }
        } @else {
            (line_field(&name("value"), "Set it to", &n["value"], crate::fields::SHORT, can_write))
        }
        @match field.map(|f| f.kind.as_str()) {
            Some("choice") => p.t-meta.web-note { "One of: " (field.map_or(String::new(), |f| f.options.join(", "))) },
            Some("yesno") => p.t-meta { "yes or no" },
            Some("date") => p.t-meta { "Like 2026-12-31. A time after it is dropped." },
            _ => {}
        }
    }
}

fn alert_fields(n: &Value, parts: &Parts, named: &[String], can_write: bool) -> Markup {
    let ids = alerts::chosen(n);
    let text = n["channel"] == "text";
    let people: Vec<&alerts::Person> = parts.team.iter().filter(|p| !p.gone).collect();
    let booked = alerts::booked(&parts.view["draft"]);
    let extra: Vec<String> = alerts::FIELDS
        .iter()
        .chain(alerts::BOOKING_FIELDS.iter().filter(|_| booked))
        .map(|f| format!("{{{f}}}"))
        .chain(named.iter().cloned())
        .collect();
    html! {
        label.field { span.field-label { "Send by" }
            select.select name="channel" disabled[!can_write] data-reload="" {
                (options(&[("email", "Email"), ("text", "Text")], if text { "text" } else { "email" }))
            }
        }
        div.field role="group" aria-label="Who gets it" {
            span.field-label { "Who gets it" }
            input type="hidden" name="peopleShown" value="1";
            @for p in &people {
                label.choice {
                    input.check type="checkbox" name=(format!("person.{}", p.id)) value="true" checked[ids.contains(&p.id)] disabled[!can_write];
                    span { (p.shown()) @if text && p.mobile.is_none() { span.t-meta { " (no mobile number)" } } }
                }
            }
            label.choice {
                input.check type="checkbox" name="toOwner" value="true" checked[n["toOwner"] == true] disabled[!can_write];
                span { "The contact's owner" }
            }
        }
        @if text { p.t-meta { "An admin adds mobile numbers in " a href="/settings/alerts" { "Settings, Team alerts" } "." } }
        @if !text { (line_field("subject", "Subject", &n["subject"], 200, can_write)) }
        (area_field("body", "Message", n["body"].as_str().unwrap_or(""), can_write))
        // A booking's time is listed with its date, the way alerts write it.
        p.t-meta.web-note { "Values you can use: " (fillable(&json!({}), &extra)) }
        p.t-meta { "Sends by itself at any hour, with a link to the contact." }
    }
}

/// What a message is filled with: the contact's own, a booking's time where a booking starts
/// it, and the values saved on the way here.
pub(crate) fn fillable(draft: &Value, named: &[String]) -> String {
    let booked = alerts::booked(draft);
    crate::send::MERGE_FIELDS
        .iter()
        .filter(|f| booked || **f != "booking_time")
        .map(|f| format!("{{{f}}}"))
        .chain(named.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rows of two boxes with one empty row to add the next.
fn web_rows(
    title: &str,
    key: &str,
    n: &Value,
    parts: [(&str, &str, usize); 2],
    most: usize,
    can_write: bool,
) -> Markup {
    let rows = n[key].as_array().map_or(&[][..], Vec::as_slice);
    // Every row is on the page (the style sheet shows one empty one): an autosave redraws nothing.
    let shown = if can_write {
        most.max(rows.len())
    } else {
        rows.len()
    };
    html! {
        @if shown > 0 {
            div.web-rows role="group" aria-label=(title) {
                span.field-label { (title) }
                @for i in 0..shown {
                    div.web-row {
                        @for (part, hint, max) in parts {
                            input.input type="text" name=(format!("{key}.{i}.{part}")) value=(rows.get(i).map_or(String::new(), |r| edit::shown_text(&r[part]))) maxlength=(max) placeholder=(hint) aria-label=(format!("{title}, {hint} {}", i + 1)) autocomplete="off" spellcheck="false" disabled[!can_write];
                        }
                    }
                }
            }
        }
    }
}

fn web_fields(n: &Value, named: &[String], can_write: bool) -> Markup {
    let headers = n["headers"].as_array().map_or(&[][..], Vec::as_slice);
    let shown = if can_write {
        webstep::MAX_HEADERS.max(headers.len())
    } else {
        headers.len()
    };
    let methods: Vec<(&str, &str)> = webstep::METHODS.iter().map(|m| (*m, *m)).collect();
    let usable: Vec<String> = webstep::BUILT_IN
        .iter()
        .map(|v| format!("{{{v}}}"))
        .chain(named.iter().cloned())
        .collect();
    html! {
        label.field { span.field-label { "Method" }
            select.select name="method" disabled[!can_write] { (options(&methods, &edit::shown_text(&n["method"]))) }
        }
        label.field { span.field-label { "Address" }
            input.input type="text" inputmode="url" name="url" data-late="" value=(edit::shown_text(&n["url"])) maxlength="2000" placeholder="https://api.example.com/orders" autocomplete="off" spellcheck="false" disabled[!can_write];
        }
        @if shown > 0 {
            div.web-rows role="group" aria-label="Headers" {
                span.field-label { "Headers" }
                @for i in 0..shown {
                    @let row = headers.get(i);
                    @let saved = row.is_some_and(|h| h["secret"].is_i64());
                    div.web-row {
                        input.input type="text" name=(format!("header.{i}.name")) data-late="" value=(row.map_or(String::new(), |h| edit::shown_text(&h["name"]))) maxlength="64" placeholder="Name" aria-label=(format!("Header name {}", i + 1)) autocomplete="off" spellcheck="false" disabled[!can_write];
                        // Never filled: a saved value is not shown to anyone again.
                        input.input type="password" name=(format!("header.{i}.value")) data-late="" maxlength="2000" placeholder=(if saved { "Saved" } else { "Value" }) aria-label=(format!("Header value {}", i + 1)) autocomplete="new-password" disabled[!can_write];
                    }
                }
            }
        }
        (web_rows("Fields to send", "send", n, [("name", "Name", 64), ("value", "Value", 500)], webstep::MAX_FIELDS, can_write))
        @if can_write { p.t-meta.web-note { "Values you can use: " (usable.join(" ")) } }
        (web_rows("Values to save from the answer", "save", n, [("name", "Name", 30), ("path", "Path, like /id", 200)], webstep::MAX_SAVES, can_write))
    }
}

/// "Send a test request", what the last one said, and the fields of its answer to tick.
fn test_request_fields(id: i64, node: &str, n: &Value, parts: &Parts, at: At) -> Markup {
    let none = webstep::Example::default();
    let example = parts.examples.get(node).unwrap_or(&none);
    html! {
        div.web-test {
            button.btn type="submit" formaction=(at.post(id, "try-request")) data-first="" { "Send a test request" }
            p.t-meta { "This really calls the address." }
            @if !example.result.is_empty() { p { "Last test: " (example.result) "." } }
            @if !example.rows.is_empty() {
                (pick_fields("Fields in the answer", &example.rows, n, webstep::MAX_SAVES, &parts.added))
            }
        }
    }
}

/// "/order/id" as a person reads it: "order \u{203a} id".
fn readable(path: &str) -> String {
    path.split('/')
        .skip(1)
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(" \u{203a} ")
}

/// The fields of an example, each to tick and name as a value to save.
fn pick_fields(
    title: &str,
    rows: &[(String, String)],
    saver: &Value,
    most: usize,
    added: &str,
) -> Markup {
    let saved: HashSet<&str> = webstep::saves(saver).map(|(_, path)| path).collect();
    let kept = saver["save"].as_array().map_or(0, Vec::len);
    let full = kept >= most;
    // Just ticked one, so open still, at the next: most people pick several.
    let picking = added == "2" && !saved.is_empty();
    let next = rows
        .iter()
        .position(|(path, _)| !saved.contains(path.as_str()));
    html! {
        details.web-answer open[saved.is_empty() || picking] {
            summary { (title) ", " (kept) " of " (most) " picked" }
            p.t-meta { (if full { "Empty a row above to pick another." } else { "Tick a field to use it in later steps." }) }
            @if !full { div.web-pick.t-meta aria-hidden="true" { span { "Field" } span { "Save as" } } }
            @for (i, (path, _)) in rows.iter().enumerate() {
                @if !full && !saved.contains(path.as_str()) {
                    div.web-pick.scroll-here[picking && next == Some(i)] {
                        label.choice { input.check type="checkbox" name=(format!("pick.{i}")) value=(path) data-reload="blank"; span { (readable(path)) } }
                        input.input type="text" name=(format!("pickname.{i}")) value=(edit::suggested_name(path)) maxlength="30" aria-label=(format!("Save {} as", readable(path))) autocomplete="off" spellcheck="false";
                    }
                }
            }
        }
    }
}

/// The published version starts from a webhook and the draft no longer does, so no trigger
/// panel shows its address.
fn live_only_hook(view: &Value) -> bool {
    flowhook::trigger(&view["draft"]).is_none()
        && flowhook::trigger(&view["live"]["definition"]).is_some()
}

/// The webhook's address, shown to admins alone: whoever has it can start the workflow.
/// When a daily trigger starts, and for which contacts.
fn daily_fields(t: &Value, parts: &Parts, can_write: bool) -> Markup {
    let (mode, rows) = edit::conditions(t);
    let days = t["days"].as_array();
    let on = |d: &str| days.is_none_or(|days| days.iter().any(|x| x == d));
    html! {
        label.field { span.field-label { "Time" }
            input.input type="time" name="at" value=(edit::shown_text(&t["at"])) disabled[!can_write] required;
        }
        p.t-meta { (time::zone_words(&parts.zone)) ". Starts once a day for each contact below." }
        fieldset.field {
            legend.field-label { "On" }
            input type="hidden" name="daysShown" value="1";
            @for (d, label) in engine::DAYS.into_iter().zip(["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]) {
                label.choice { input.check type="checkbox" name=(format!("day.{d}")) value="true" checked[on(d)] disabled[!can_write]; span { (label) } }
            }
        }
        span.field-label { "Contacts" }
        @if rows.len() >= 2 {
            select.select.when-mode name="whenMode" disabled[!can_write] aria-label="When" {
                (options(&[("all", "all of these are true"), ("any", "any of these is true")], mode))
            }
        }
        div.condition-list {
            @for c in 0..rows.len().max(1) {
                (condition_row(c, rows.get(c), parts, &[], false, can_write))
            }
        }
        @if can_write && rows.len() < 10 {
            button.btn.condition-add type="submit" name="cond" value="add" { "Add condition" }
        }
    }
}

fn address_fields(id: i64, index: usize, parts: &Parts, at: At, is_admin: bool) -> Markup {
    html! {
        div.web-test {
            @if !is_admin {
                p.t-meta { "Only an admin can see the address." }
            } @else if let Some(key) = &parts.hook_key {
                (crate::email_ui::copied("hook-address", "Address", &crate::email_ui::hook_url(&parts.origin, key)))
                p.t-meta { "Anyone with this address can start this workflow." }
                div.panel-foot { a.btn href=(at.page(id, &Panel::NewAddress(index))) { "New address" } }
            }
        }
    }
}

/// The line a business puts on its website, and who it counts.
fn visit_fields(origin: &str) -> Markup {
    let src = format!("{origin}{}", crate::public::VISIT_SCRIPT);
    let code = html! { script src=(src) defer {} }.into_string();
    html! {
        (crate::email_ui::copied("visit-code", "Paste this into every page of your website", &code))
        p.t-meta { "Starts when someone who sent a HighWest form on your website comes back, 30 minutes or more later. At most once a day for each contact." }
        p.t-meta { "Say in your privacy or cookie notice that your website recognises people who sent a form." }
    }
}

/// Which fields of a post are the contact's, and which to save.
fn webhook_fields(t: &Value, parts: &Parts, can_write: bool) -> Markup {
    let rows = &parts.hook.rows;
    let saved: HashSet<&str> = webstep::saves(t).map(|(_, path)| path).collect();
    let unmatched = parts.hook.unmatched;
    html! {
        @if rows.is_empty() { p.t-meta { "Send a post to the address and reload this page, or paste an example below. Then pick its fields." } }
        @for (field, label) in HOOK_FIELDS {
            @let chosen = edit::shown_text(&t[field]);
            label.field { span.field-label { (label) " is in" }
                select.select name=(format!("map.{field}")) disabled[!can_write] {
                    option value="" selected[chosen.is_empty()] { "Not used" }
                    @if !chosen.is_empty() && !rows.iter().any(|(path, _)| *path == chosen) {
                        option value=(chosen) selected { (readable(&chosen)) }
                    }
                    @for (path, _) in rows {
                        // A post's values may be private, so everyone sees field names alone.
                        option value=(path) selected[*path == chosen] { (readable(path)) }
                    }
                }
            }
        }
        (only_when_fields(t, rows, &parts.added, can_write))
        (web_rows("Values from the post", "save", t, [("name", "Name", 30), ("path", "Path, like /id", 200)], webstep::MAX_POST_SAVES, can_write))
        // Drawn again after a save, so a value just named gets its box.
        div data-live="links" {
            @let links = webstep::team_links(&parts.view["draft"]);
            // Only for a value that is ticked, looks like a link, or has no example to go by.
            @let asked: Vec<&str> = webstep::saves(t)
                .filter(|(name, path)| links.contains(name)
                    || rows.iter().find(|(at, _)| at == path).is_none_or(|(_, held)| {
                        held.trim_start().get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                    }))
                .map(|(name, _)| name)
                .collect();
            @for name in &asked {
                (switch_field(&format!("link.{name}"), &format!("{{{name}}}: This is a link, shown to your team only"), links.contains(name), can_write))
            }
            @if !asked.is_empty() {
                p.t-meta { "Links are left out unless you tick this. A ticked one, a single https address, shows in team alerts and tasks, never in a message to the contact or a contact field." }
            }
        }
        @if can_write && rows.iter().any(|(path, _)| !saved.contains(path.as_str())) {
            (pick_fields("Fields in the post", rows, t, webstep::MAX_POST_SAVES, &parts.added))
        }
        (more(t["existingOnly"] == true, switch_field("existingOnly", "Only for contacts you already have", t["existingOnly"] == true, can_write)))
        p.t-meta { "Only what is picked here is kept with an enrollment. The last post is kept for 7 days to pick fields from." }
        @let why = if t["existingOnly"] == true { "matched no contact" } else { "had no email or phone" };
        @let why = if t["when"].is_null() { why.to_owned() } else { format!("{why}, or failed Only when") };
        @if unmatched == 1 { p.t-meta { "1 post " (why) ", so nothing happened." } }
        @if unmatched > 1 { p.t-meta { (unmatched) " posts " (why) ", so nothing happened." } }
    }
}

/// What a wait waits for, and the one thing to know about it.
fn event_fields(e: &Value, parts: &Parts, can_write: bool) -> Markup {
    let kind = edit::shown_text(&e["type"]);
    html! {
        label.field { span.field-label { "What happens" }
            select.select name="event" disabled[!can_write] data-reload="blank" {
                (options(&edit::EVENTS, &kind))
            }
        }
        @if kind == "tag_added" {
            (line_field("tag", "Tag", &e["tag"], 100, can_write))
            (switch_field("already", "Go straight on if they already have it", e["already"] == true, can_write))
        }
        @if kind == "deal_moved" {
            label.field { span.field-label { "Stage" }
                select.select name="stageId" disabled[!can_write] {
                    (choices(&parts.stage_rows(), &edit::shown_id(&e["stageId"]), "Choose a stage", "A stage that is gone"))
                }
            }
        }
        @if kind == "form_submitted" {
            label.field { span.field-label { "Form" }
                select.select name="formId" disabled[!can_write] {
                    (choices(&parts.forms, &edit::shown_id(&e["formId"]), "Any form", "A form that is gone"))
                }
            }
        }
        @if kind == "booking_made" {
            label.field { span.field-label { "Booking type" }
                select.select name="typeId" disabled[!can_write] {
                    (choices(&parts.bookings, &edit::shown_id(&e["typeId"]), "Any booking", "A booking type that is gone"))
                }
            }
        }
        @if e["already"] != true { p.t-meta { "Only what happens after someone reaches this step counts." } }
    }
}

/// Where each output goes, with a + to put a step on that line.
fn then_fields(
    id: i64,
    draft: &Value,
    node: &str,
    f: &Flow,
    panel: &Panel,
    at: At,
    can_write: bool,
) -> Markup {
    let n = &f.nodes[node];
    // A list never offers a loop.
    let open = edit::joinable(draft, node);
    html! {
        @for key in edit::outputs(n) {
            @let shown = edit::shown_text(&n[*key]);
            div.then-row {
                label.field { span.field-label { (then_label(n, key)) }
                    select.select name=(key) disabled[!can_write] data-reload="" {
                        option value="" selected[shown.is_empty()] { "Stop here" }
                        @if !shown.is_empty() && (shown == node || !f.nodes.contains_key(&shown)) {
                            option value=(shown) selected { "Choose where this goes" }
                        }
                        @for (i, (other, _, _)) in f.ordered.iter().enumerate() {
                            @if other != node && (*other == shown || open.contains(other.as_str())) {
                                option value=(other) selected[*other == shown] {
                                    // The whole sentence: two alerts differ in who gets them and how.
                                    "Step " (i + 1) ": " (first_words(&f.steps[i].line))
                                }
                            }
                        }
                    }
                }
                @if can_write {
                    @let add = plus(id, f, node, key, panel, at);
                    a.icon-link href=(add.href) aria-label=(add.label) { "+" }
                }
            }
        }
    }
}

/// Where canvas.js says that typing was saved; inside the form it saves.
fn save_status(can_write: bool) -> Markup {
    html! {
        @if can_write { span.t-meta data-save-status="" aria-live="polite" {} }
    }
}

/// The bottom of a panel. What is typed saves by itself, so the other button only closes.
fn save_foot(can_write: bool, form: &str, words: &str, close: &str) -> Markup {
    html! {
        @if can_write {
            div.save-foot {
                a.btn href=(close) data-close="" { "Close" }
                button.btn.btn-primary type="submit" form=(form) { (words) }
            }
        }
    }
}

/// Enter in a box presses a form's first button, which must be Save and not a × beside a row.
fn enter_saves(can_write: bool) -> Markup {
    html! {
        @if can_write { button.sr type="submit" tabindex="-1" aria-hidden="true" data-first="" { "Save" } }
    }
}

/// Every step the add menu offers, by group. `add_step` takes these and no other.
const MENU: &[(&str, &[&str])] = &[
    (
        "Messages",
        &["send_email", "send_text", "alert_team", "ai_reply"],
    ),
    ("Opportunities", &["create_deal", "move_deal"]),
    (
        "Contacts",
        &[
            "add_tag",
            "remove_tag",
            "add_task",
            "add_note",
            "opt_out",
            "assign_owner",
            "update_field",
        ],
    ),
    (
        "Timing and logic",
        &["wait", "if", "stop", "start_workflow", "stop_workflow"],
    ),
    ("Other", &["web_request"]),
];

/// What a step still needs connected before its workflow can be published.
fn unconnected(kind: &str, email: bool, text: bool, agent: bool) -> Option<&'static str> {
    match kind {
        "send_email" if !email => Some("Connect email first."),
        "send_text" if !text => Some("Connect texts first."),
        "alert_team" if !email && !text => Some("Connect email or texts first."),
        "ai_reply" if !agent => Some("Turn on Cx Agent first."),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn side_panel(
    id: i64,
    parts: &Parts,
    f: &Flow,
    problems: &HashMap<String, Vec<String>>,
    panel: &Panel,
    at: At,
    me: &Person,
    held: bool,
) -> Option<Markup> {
    let can_write = me.role.can_write();
    let is_admin = me.role == crate::auth::Role::Admin;
    let draft = &parts.view["draft"];
    let close = at.page(id, &Panel::Closed);
    let (title, body) = match panel {
        // `test_panel` draws the test, from what was tried.
        Panel::Closed | Panel::Move { .. } | Panel::Test(_) => return None,
        Panel::Step { id: node, removing } => {
            let n = f.nodes.get(node)?;
            let number = *f.positions.get(node)?;
            let title = format!("{number}  {}", step_label(n["type"].as_str().unwrap_or("")));
            if *removing && can_write {
                let keep = at.page(id, &step_panel(node));
                let used = edit::paths(draft, node);
                let confirm = |path: Option<&str>, words: Markup| {
                    html! {
                        form method="post" action=(at.post(id, "remove")) {
                            input type="hidden" name="step" value=(node);
                            input type="hidden" name="seen" value=(seal(draft));
                            @if let Some(path) = path { input type="hidden" name="keep" value=(path); }
                            button.btn.btn-danger-solid type="submit" { (words) }
                        }
                    }
                };
                let body = html! {
                    @if used.len() > 1 {
                        p { (edit::TWO_PATHS) }
                        @for (key, _) in &used {
                            @let label = line_label(n, key);
                            @let others = edit::branch_loss(draft, node, key).map_or(0, |(_, gone)| gone.len());
                            div.keep-path {
                                (confirm(Some(key), html! {
                                    "Keep the "
                                    @if label.contains(' ') { "\u{201c}" (label) "\u{201d}" } @else { (label) }
                                    " path"
                                }))
                                p.t-meta {
                                    "Removes this step"
                                    @if others == 1 { " and 1 other" } @else if others > 1 { " and " (others) " others" }
                                    "."
                                }
                            }
                        }
                        div.panel-foot { a.btn href=(keep) { "Cancel" } }
                    } @else {
                        p {
                            @match edit::heir(draft, node).ok().flatten().and_then(|to| f.positions.get(&to).copied()) {
                                Some(to) => { "Anything leading here will go on to step " (to) "." }
                                None => { "Anything leading here will stop instead." }
                            }
                        }
                        div.panel-foot {
                            (confirm(None, html! { "Yes, remove" }))
                            a.btn href=(keep) { "Keep" }
                        }
                    }
                };
                (format!("Remove step {number}?"), body)
            } else {
                let web = n["type"] == "web_request";
                // A web request sends customer data outside: only an admin sets it up.
                let sets = can_write && (!web || is_admin);
                let body = html! {
                    p.t-meta { (step_about(n["type"].as_str().unwrap_or(""))) }
                    div data-live="problems" {
                        (problem_markup(problems, node, is_admin))
                        @for words in unfilled(n, parts) { p.step-problem { (problem_words(words, is_admin)) } }
                    }
                    @if web && !is_admin { p.t-meta { "Only an admin can change this step." } }
                    form id="step-form" method="post" action=(at.post(id, "step")) data-autosave[sets] {
                        (enter_saves(can_write))
                        input type="hidden" name="step" value=(node);
                        input type="hidden" name="seen" value=(seal(n));
                        (step_fields(n, node, parts, sets))
                        @if web && sets { (test_request_fields(id, node, n, parts, at)) }
                        (then_fields(id, draft, node, f, panel, at, can_write))
                        (save_status(can_write))
                    }
                    @if sets {
                        div.panel-foot {
                            @if places(draft, f, node).next().is_some() {
                                a.btn href=(at.page(id, &Panel::Move { id: node.clone() })) { "Move" }
                            }
                            a.btn.btn-danger href=(at.page(id, &Panel::Step { id: node.clone(), removing: true })) { "Remove step" }
                        }
                    }
                    (save_foot(can_write, "step-form", "Save step", &close))
                };
                (title, body)
            }
        }
        Panel::NewAddress(index) => {
            let drafted = draft["triggers"][*index]["type"] == "webhook";
            if !is_admin || !(drafted || live_only_hook(&parts.view)) {
                return None;
            }
            let back = if drafted {
                Panel::Trigger(*index)
            } else {
                Panel::Settings
            };
            let body = html! {
                p { "The old address stops working at once. Update the other service with the new one." }
                form method="post" action=(at.post(id, "new-address")) {
                    @if drafted { input type="hidden" name="n" value=(index); }
                    div.panel-foot {
                        button.btn.btn-danger-solid type="submit" { "Yes, new address" }
                        a.btn href=(at.page(id, &back)) { "Keep" }
                    }
                }
            };
            ("New address?".to_owned(), body)
        }
        Panel::Trigger(index) => {
            let t = draft["triggers"].get(*index)?;
            let kind = edit::shown_text(&t["type"]);
            let hook = kind == "webhook";
            let body = html! {
                div data-live="problems" {
                    @if let Some(Some(problem)) = parts.trigger_problems.get(*index) {
                        div.step-problem role="alert" { (problem_words(problem, is_admin)) }
                    }
                }
                form id="trigger-form" method="post" action=(at.post(id, "trigger")) data-autosave[can_write] {
                    (enter_saves(can_write))
                    input type="hidden" name="n" value=(index);
                    input type="hidden" name="seen" value=(seal(t));
                    label.field { span.field-label { "Starts when" }
                        select.select name="type" disabled[!can_write] data-reload="blank" {
                            (options(&edit::TRIGGERS, &kind))
                        }
                    }
                    @if kind == "tag_added" { (line_field("tag", "Tag", &t["tag"], 100, can_write)) }
                    @if kind == "deal_moved" {
                        label.field { span.field-label { "Stage" }
                            select.select name="stageId" disabled[!can_write] {
                                (choices(&parts.stage_rows(), &edit::shown_id(&t["stageId"]), "Choose a stage", "A stage that is gone"))
                            }
                        }
                    }
                    @if kind == "deal_created" {
                        @if parts.pipelines.len() > 1 || !t["pipelineId"].is_null() {
                            label.field { span.field-label { "Pipeline" }
                                select.select name="pipelineId" disabled[!can_write] {
                                    (choices(&parts.pipeline_rows(), &edit::shown_id(&t["pipelineId"]), "Any pipeline", "A pipeline that is gone"))
                                }
                            }
                        }
                        label.field { span.field-label { "Stage" }
                            select.select name="stageId" disabled[!can_write] {
                                (choices(&parts.stage_rows(), &edit::shown_id(&t["stageId"]), "Any stage", "A stage that is gone"))
                            }
                        }
                    }
                    @if kind == "form_submitted" {
                        label.field { span.field-label { "Form" }
                            select.select name="formId" disabled[!can_write] {
                                (choices(&parts.forms, &edit::shown_id(&t["formId"]), "Any form", "A form that is gone"))
                            }
                        }
                    }
                    @if kind.starts_with("booking_") {
                        label.field { span.field-label { "Booking type" }
                            select.select name="typeId" disabled[!can_write] {
                                (choices(&parts.bookings, &edit::shown_id(&t["typeId"]), "Any booking type", "A booking type that is gone"))
                            }
                        }
                        @if kind == "booking_made" && parts.email {
                            p.t-meta { "HighWest already emails a confirmation for bookings made online. Use this for what comes next, like a reminder." }
                        }
                    }
                    @if kind == "contact_replied" {
                        label.field { span.field-label { "By" }
                            select.select name="channel" disabled[!can_write] {
                                (options(&[("any", "Email or text"), ("email", "Email"), ("text", "Text")], &edit::shown_channel(&t["channel"])))
                            }
                        }
                    }
                    @if kind == "contact_replied" {
                        (more(!t["word"].is_null(), html! {
                            (line_field("word", "Only when they say", &t["word"], engine::WORD, can_write))
                            p.t-meta { "A word or a phrase, in capitals or not." }
                        }))
                    }
                    @if kind == "call_ended" { (call_fields(t, parts, can_write)) }
                    @if kind == "daily" { (daily_fields(t, parts, can_write)) }
                    @if kind == "website_visited" { (visit_fields(&parts.origin)) }
                    @if hook {
                        (address_fields(id, *index, parts, at, is_admin))
                        (webhook_fields(t, parts, can_write))
                    }
                    (save_status(can_write))
                }
                @if hook && can_write {
                    details.web-answer open[parts.hook.rows.is_empty()] {
                        summary { "Paste an example" }
                        form method="post" action=(at.post(id, "example")) data-guard="" {
                            input type="hidden" name="n" value=(index);
                            textarea.textarea.mono name="example" rows="5" maxlength=(flowhook::BODY_CAP) aria-label="Example post" placeholder="{\"email\": \"sam@example.com\"}" spellcheck="false" required {}
                            button.btn type="submit" { "Use this example" }
                        }
                    }
                }
                // The trigger's form still, so a save on its way hands its new seal to this too.
                @if can_write {
                    button.btn.btn-danger.panel-remove type="submit" form="trigger-form" formaction=(at.post(id, "remove-trigger")) { "Remove trigger" }
                }
                @if can_write {
                    @let add = plus(id, f, "", "start", panel, at);
                    a.btn.panel-add href=(add.href) { (add.label) }
                }
                (save_foot(can_write, "trigger-form", "Save trigger", &close))
            };
            ("Trigger".to_owned(), body)
        }
        Panel::Add { after, key } => {
            if !can_write {
                return None;
            }
            let open = edit::line_target(draft, after, key).ok()?.is_none();
            let missing = |kind: &str| match kind {
                "update_field" if parts.field_rows().is_empty() => {
                    Some("Add a custom field first.")
                }
                "web_request" if !is_admin => Some("Only an admin can add this step."),
                _ => None,
            };
            let seen = seal(draft);
            // The end of a path may go on to a step that is already there.
            let joins: Vec<(usize, &str)> = if open && key != "start" {
                let can = edit::joinable(draft, after);
                f.ordered
                    .iter()
                    .enumerate()
                    .filter(|(_, (node, _, _))| can.contains(node.as_str()))
                    .map(|(i, (node, _, _))| (i, node.as_str()))
                    .collect()
            } else {
                Vec::new()
            };
            let body = html! {
                div.picker-list {
                    @for (group, kinds) in MENU {
                        h3.picker-group { (group) }
                        @for kind in *kinds {
                            @let label = step_label(kind);
                            @if *kind != "stop" || open {
                                @if let Some(missing) = missing(kind) {
                                    // A row with a way out is not marked as dead.
                                    div.picker-row.picker-disabled aria-disabled=[(!is_admin).then_some("true")] {
                                        span.picker-title { (label) }
                                        span.picker-note { (problem_words(missing, is_admin)) }
                                    }
                                } @else {
                                    form.picker-row method="post" action=(at.post(id, "add")) {
                                        input type="hidden" name="after" value=(after);
                                        input type="hidden" name="key" value=(key);
                                        input type="hidden" name="type" value=(kind);
                                        // Kept over a lost send, or the resend is a second step.
                                        input type="hidden" name="seen" value=(seen) data-keep="";
                                        button.picker-button type="submit" {
                                            span.picker-main {
                                                span.picker-title { (label) }
                                                span.picker-note { (step_about(kind)) }
                                            }
                                            @if let Some(later) = unconnected(kind, parts.email, parts.text, parts.agent) {
                                                span.picker-note { (later.trim_end_matches(" first.")) " to publish" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    @if !joins.is_empty() {
                        h3.picker-group { "Join an existing step" }
                        @for (i, node) in &joins {
                            form.picker-row method="post" action=(at.post(id, "join")) {
                                input type="hidden" name="after" value=(after);
                                input type="hidden" name="key" value=(key);
                                input type="hidden" name="to" value=(node);
                                input type="hidden" name="seen" value=(seen);
                                button.picker-button type="submit" {
                                    span.picker-title { "Step " (i + 1) ": " (step_label(f.nodes[*node]["type"].as_str().unwrap_or(""))) }
                                    span.picker-note { (f.steps[*i].line) }
                                }
                            }
                        }
                    }
                }
            };
            ("Add a step".to_owned(), body)
        }
        Panel::AddTrigger => {
            if !can_write || f.triggers.len() >= 5 {
                return None;
            }
            let seen = seal(draft);
            let body = html! {
                div.picker-list {
                    @for (kind, label) in edit::TRIGGERS {
                        form.picker-row method="post" action=(at.post(id, "add-trigger")) {
                            input type="hidden" name="type" value=(kind);
                            input type="hidden" name="seen" value=(seen) data-keep="";
                            button.picker-button type="submit" { span.picker-title { (label) } }
                        }
                    }
                }
            };
            ("Add a trigger".to_owned(), body)
        }
        Panel::Discard => {
            if !can_write || !unpublished(&parts.view) {
                return None;
            }
            let body = html! {
                p { "The draft goes back to the published version." }
                div.panel-foot {
                    form method="post" action=(at.post(id, "discard")) {
                        input type="hidden" name="seen" value=(seal(draft));
                        button.btn.btn-danger-solid type="submit" { "Yes, discard" }
                    }
                    a.btn href=(close) { "Keep" }
                }
            };
            ("Discard changes?".to_owned(), body)
        }
        Panel::Off => {
            if !is_admin || parts.view["state"] != "on" {
                return None;
            }
            let body = html! {
                p {
                    @match parts.partway {
                        // The last one finished between the click and this page.
                        0 => { "Nobody is partway through now." }
                        1 => { "1 person is partway through. They will be stopped. Turning it on again won't bring them back." }
                        n => { (n) " people are partway through. They will be stopped. Turning it on again won't bring them back." }
                    }
                }
                div.panel-foot {
                    form method="post" action=(at.post(id, "off")) {
                        // Unconfirmed when nobody was named, so someone who joins since is asked about.
                        @if parts.partway > 0 { input type="hidden" name="confirm" value="yes"; }
                        button.btn.btn-danger-solid type="submit" { "Yes, turn off" }
                    }
                    a.btn href=(close) { "Keep on" }
                }
            };
            ("Turn off?".to_owned(), body)
        }
        Panel::Delete => {
            if !is_admin || parts.view["state"] == "on" {
                return None;
            }
            let body = html! {
                p { "It can't be brought back. Messages it sent, and the enrollments of people it ran for, still show." }
                @if parts.hook_key.is_some() { p { "Its webhook address stops working." } }
                div.panel-foot {
                    form method="post" action=(at.post(id, "delete")) {
                        button.btn.btn-danger-solid type="submit" { "Yes, delete" }
                    }
                    a.btn href=(close) { "Keep" }
                }
            };
            ("Delete this workflow?".to_owned(), body)
        }
        Panel::Settings => {
            let settings = &parts.view["settings"];
            let body = html! {
                form.reentry-form method="post" action=(format!("/workflows/{id}/settings")) data-autosave[is_admin] {
                    label.choice {
                        input.check type="checkbox" name="reentry" value="true" checked[settings["reentry"] == true] disabled[!is_admin];
                        span { "Start again even when they are already in this workflow" }
                    }
                    label.choice {
                        input.check type="checkbox" name="stopOnReply" value="true" checked[settings["stopOnReply"] != false] disabled[!is_admin];
                        span { "Stop when they reply" }
                    }
                    label.choice {
                        input.check type="checkbox" name="stopOnBooking" value="true" checked[settings["stopOnBooking"] == true] disabled[!is_admin];
                        span { "Stop when they book" }
                    }
                    @if is_admin {
                        div.panel-foot {
                            button.btn type="submit" { "Save" }
                            span.t-meta data-save-status="" aria-live="polite" {}
                        }
                    } @else {
                        p.t-meta { "Only an admin changes these." }
                    }
                }
                @if is_admin && live_only_hook(&parts.view) {
                    p { "The published version still starts from a webhook, at this address." }
                    (address_fields(id, 0, parts, at, is_admin))
                }
                @if can_write {
                    div.panel-foot {
                        form method="post" action=(format!("/workflows/{id}/copy")) {
                            button.btn type="submit" { "Copy workflow" }
                        }
                        @if is_admin && parts.view["state"] != "on" {
                            a.btn href=(at.page(id, &Panel::Delete)) { "Delete workflow" }
                        } @else if is_admin {
                            span.t-meta { "Turn it off to delete it." }
                        }
                    }
                }
            };
            ("Settings".to_owned(), body)
        }
    };
    Some(panel_frame(&title, &close, held, body))
}

/// `held`: a refused save drawn again, so Escape must not close over what was typed (hw.js
/// presses a `held` close only once no typed words are left).
fn panel_frame(title: &str, close: &str, held: bool, body: Markup) -> Markup {
    html! {
        aside.panel id="panel" role="region" aria-labelledby="panel-title" tabindex="-1" autofocus {
            div.panel-head {
                h2.t-section id="panel-title" { (title) }
                a.icon-link href=(close) aria-label="Close" data-close=(if held { "held" } else { "" }) { "\u{d7}" }
            }
            (body)
        }
    }
}

/// A sentence above the workflow: what was saved, or why nothing was.
struct Notice {
    text: Cow<'static, str>,
    refused: bool,
}

/// Whether the draft differs from a published version.
fn unpublished(view: &Value) -> bool {
    view["live"].is_object() && view["draft"] != view["live"]["definition"]
}

const CHANGED: &str =
    "This workflow changed in another tab. Reload the page and make your edit again.";

#[allow(clippy::too_many_arguments)]
fn editor(
    me: &Person,
    h: &HeaderMap,
    id: i64,
    parts: &Parts,
    panel: &Panel,
    at: At,
    notice: Option<Notice>,
    fresh: bool,
    tested: Option<&Tested>,
) -> Markup {
    let view = &parts.view;
    let draft = &view["draft"];
    let can_write = me.role.can_write();
    let is_admin = me.role == crate::auth::Role::Admin;
    // A test shows what it tried, which may be the published version, and edits nothing on it.
    let shown = tested.map_or(draft, |t| &t.definition);
    let live = tested.is_some_and(|t| t.version.is_some());
    let problems = if live { HashMap::new() } else { problems(view) };
    let mut f = flow(id, parts, shown, &problems, panel, at);
    let edits = can_write && tested.is_none();
    let held = notice.as_ref().is_some_and(|n| n.refused);
    let side = match (panel, tested) {
        (Panel::Test(test), Some(tested)) => {
            if live {
                f.triggers.iter_mut().for_each(|card| card.problems = 0);
            }
            colour(id, &mut f, test, tested, parts, at);
            Some(panel_frame(
                "Test",
                &at.page(id, &Panel::Closed),
                held,
                test_panel(id, parts, &f, &problems, test, tested, at, is_admin),
            ))
        }
        _ => side_panel(id, parts, &f, &problems, panel, at, me, held),
    };
    // A person's own edits need no byline; a key's or an agent's do.
    let by_person = view["draftChangedBy"]
        .as_str()
        .is_some_and(|a| a.starts_with("person:"));
    let changed = match by_person {
        true => String::new(),
        false => changed_by(view, me, &parts.staff),
    };
    let has_live = view["live"].is_object();
    let differs = !has_live || unpublished(view);
    let moving = match panel {
        Panel::Move { id: node } if can_write => Some(Moving {
            id: node,
            places: places(draft, &f, node).collect(),
        })
        .filter(|m| !m.places.is_empty()),
        _ => None,
    };
    let views = html! {
        div.canvas data-canvas="" { (drawing(id, shown["start"].as_str(), &f, panel, at, edits, moving.as_ref())) }
        (list_view(
            &f,
            moving.as_ref(),
            (edits && moving.is_none() && f.triggers.len() < 5).then(|| add_trigger_link(id, panel, at)),
            |after, key| edits.then(|| plus(id, &f, after, key, panel, at)),
        ))
    };
    let on = txt(view, "state") == "on";
    let paused = on && view["paused"] == true;
    let name = txt(view, "name");
    // Problems that belong to no box.
    let whole: Vec<&String> = problems
        .get("")
        .into_iter()
        .chain(problems.get("trigger").filter(|_| f.triggers.is_empty()))
        .flatten()
        // The empty state already says it.
        .filter(|message| !(f.ordered.is_empty() && *message == "Add a step."))
        .collect();
    let mut body_class = "flow-body".to_owned();
    if side.is_some() {
        body_class.push_str(" has-panel");
    }
    if fresh {
        body_class.push_str(" just-added");
    }
    let body = html! {
        main class=(format!("page flow-page view-{}", at.view.unwrap_or("auto"))) {
            link rel="stylesheet" href=(assets::url("canvas.css"));
            script src=(assets::url("canvas.js")) defer {}
            h1.sr { (name) }
            div.flow-top {
                @if can_write {
                    form.name-form method="post" action=(at.post(id, "name")) data-autosave {
                        input type="hidden" name="seen" value=(seal(&Value::from(name.as_str())));
                        // Wraps, where a one-line box would cut a long name off on a phone.
                        textarea.input.workflow-name rows="1" name="name" maxlength="100" aria-label="Name" { (edit::line(&name)) }
                        button.btn type="submit" { "Rename" }
                        span.t-meta data-save-status="" aria-live="polite" {}
                    }
                } @else {
                    // Someone who can't rename it gets the name, not a box.
                    strong.name-form { (name) }
                }
                (status_chips(on, paused, unpublished(view)))
                @if !changed.is_empty() { span.t-meta { "Changed by " (changed) } }
                (tabs(id, if matches!(panel, Panel::Settings) { "settings" } else { "builder" }, at))
                div.workflow-actions data-live="actions" {
                    @if can_write { a.btn href=(at.page(id, &Panel::Test(Test::default()))) { "Test workflow" } }
                    @if can_write && unpublished(view) {
                        a.btn href=(at.page(id, &Panel::Discard)) { "Discard" }
                    }
                    @if !can_write {
                        span.t-meta { "You can see workflows but not change them." }
                    } @else if !is_admin {
                        span.t-meta { @if !has_live || differs { "An admin publishes this." } @else { "An admin publishes changes." } }
                    }
                    @if is_admin && has_live {
                        @if differs {
                            a.btn.btn-primary href=(format!("/workflows/{id}/publish")) { "Publish changes" }
                        }
                        @if on {
                            form method="post" action=(at.post(id, if paused { "resume" } else { "pause" })) {
                                button class=(if paused && !differs { "btn btn-primary" } else { "btn" }) type="submit" { @if paused { "Resume" } @else { "Pause" } }
                            }
                        }
                    }
                    @if can_write && starts_by_hand(view) {
                        // The one thing left to do with a published workflow that waits to be started.
                        a class=(if differs { "btn" } else { "btn btn-primary" }) href=(format!("/workflows/{id}/start")) { "Start for a contact" }
                    }
                    // A face on the same three things: publish (the review page), on and off.
                    @if is_admin {
                        div.publish {
                            span.is-on[!on] aria-hidden="true" { "Draft" }
                            @if !has_live {
                                a.flow-switch href=(format!("/workflows/{id}/publish")) { "Publish" }
                            } @else {
                                form method="post" action=(at.post(id, if on { "off" } else { "on" })) {
                                    button.flow-switch.on[on] type="submit" { @if on { "Turn off" } @else { "Turn on" } }
                                }
                            }
                            span.is-on[on] aria-hidden="true" { "Publish" }
                        }
                    }
                }
            }
            @if is_admin && has_live && !on {
                (sends_itself(&view["live"]["definition"]))
                @if differs { p { "Turning it on runs the version published before, without your changes since." } }
            }
            @if paused { (paused_notice(parts)) }
            (moved_notice(parts, is_admin))
            @if parts.form_gone {
                div.notice.notice-danger role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "A form that starts this workflow was deleted, so nothing starts it from that form. Change the trigger and publish." } }
                }
            }
            @if let Some(notice) = &notice {
                @if notice.refused {
                    p.notice.notice-bad role="alert" data-refusal="" { (notice.text) }
                } @else {
                    p.notice role="status" { (notice.text) }
                }
            }
            div class=(body_class) {
                div.flow-main {
                    (view_tools(|at| at.page(id, panel), at))
                    @if edits && f.triggers.len() >= 5 { p.t-meta { "Five triggers is the most." } }
                    @if let Some(moving) = &moving {
                        div.move-bar tabindex="-1" autofocus {
                            p { "Choose where step " (f.positions.get(moving.id).copied().unwrap_or(0)) " goes." }
                            a.btn href=(at.page(id, &step_panel(moving.id))) data-close="" { "Cancel" }
                        }
                    }
                    div.flow data-live="flow" {
                        @for message in &whole { div.step-problem role="alert" { (problem_words(message, is_admin)) } }
                        @if f.ordered.is_empty() {
                            div.flow-empty {
                                h2.t-section { "No steps yet" }
                                @if edits {
                                    a.btn href=(at.page(id, &add_panel("", "start"))) { "Add the first step" }
                                }
                            }
                        }
                        @if let Some(moving) = &moving {
                            form.flow-move method="post" action=(at.post(id, "move")) {
                                input type="hidden" name="step" value=(moving.id);
                                input type="hidden" name="seen" value=(seal(draft));
                                (views)
                            }
                        } @else {
                            (views)
                        }
                    }
                }
                @if let Some(side) = side { (side) }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &at.page(id, panel),
        &name,
        &[("Automation", "/workflows"), (&name, "")],
        body,
    )
}

/// What a pause holds, and what Resume then does.
fn paused_notice(parts: &Parts) -> Markup {
    html! {
        div.notice role="status" {
            div.notice-body {
                span.notice-title { "This workflow is paused." }
                span {
                    "Nobody starts and no messages go. "
                    @match parts.queued {
                        0 => {}
                        1 => { "1 message is held. " }
                        n => { (n) " messages are held. " }
                    }
                    @match parts.partway {
                        0 => {}
                        1 => { "1 person keeps their place. " }
                        n => { (n) " people keep their place. " }
                    }
                    "On Resume, waits that ran out carry on within your sending hours and limits, and booking reminders whose time has passed are skipped. People who would have started during the pause don't start later."
                    @if parts.daily { " The daily start already under way goes on to the rest of its people." }
                }
            }
        }
    }
}

/// On, and what is published waits for a person to start it.
/// What the move from the old system left to check, so a draft can't look finished before it is.
fn moved_notice(parts: &Parts, admin: bool) -> Markup {
    html! {
        @if let Some((row, left)) = parts.moved.filter(|m| m.1 > 0) {
            p.notice {
                span {
                    "Moved from your old system, with "
                    @if admin { a href=(format!("/settings/move/workflows/{row}")) { (plural(left as i64, "thing")) " to check" } }
                    @else { (plural(left as i64, "thing")) " to check" }
                    "."
                }
            }
        }
    }
}

/// A draft step by step, in words: its id, its number and sentence, and what is wrong with it.
pub(crate) struct Outline {
    pub starts: String,
    pub steps: Vec<(String, String, String)>,
    pub problems: HashMap<String, Vec<String>>,
}

pub(crate) fn outline(c: &rusqlite::Connection, id: i64) -> rusqlite::Result<Option<Outline>> {
    let Some(parts) = read_parts(c, id)? else {
        return Ok(None);
    };
    let draft = &parts.view["draft"];
    let steps = diff_lines(draft, None, &parts)
        .into_iter()
        .filter(|l| !l.key.is_empty())
        .map(|l| {
            (
                l.key,
                l.label,
                format!("{}\n{}", sentence_case(&l.text), l.detail),
            )
        })
        .collect();
    Ok(Some(Outline {
        starts: trigger_words(draft, &parts),
        steps,
        problems: problems(&parts.view),
    }))
}

fn starts_by_hand(view: &Value) -> bool {
    view["state"] == "on"
        && view["paused"] != true
        && view["live"]["definition"]["triggers"]
            .as_array()
            .is_some_and(|triggers| triggers.iter().any(|t| t["type"] == "started_by_hand"))
}

#[derive(Deserialize, Default)]
pub struct StartForm {
    #[serde(default)]
    contact_id: String,
    /// What is typed in "Find a contact"; it only narrows the list.
    #[serde(default)]
    contact_q: String,
}

fn start_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see workflows but not change them.",
    )
}

async fn start_form(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    f: &StartForm,
    problem: Option<&str>,
) -> Response {
    let Some(parts) = workflow_parts(s, id).await else {
        return not_found().await;
    };
    let (q, chosen) = (f.contact_q.trim().to_owned(), f.contact_id.parse().ok());
    let Ok((contacts, search)) = s.db.call(move |c| contact_choices(c, q, chosen)).await else {
        return oops();
    };
    let name = txt(&parts.view, "name");
    let ready = starts_by_hand(&parts.view);
    let problem = problem.or_else(|| {
        (!ready).then_some(if parts.view["state"] != "on" {
            "Turn the workflow on first."
        } else {
            "This workflow does not start by hand."
        })
    });
    let back = format!("/workflows/{id}");
    let here = format!("/workflows/{id}/start");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Start for a contact" } }
            @if let Some(problem) = problem {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (problem) } } }
            }
            @if ready {
                form.stack method="post" action=(here) {
                    // Enter anywhere still starts it, though Search comes first.
                    button type="submit" hidden {}
                    @if search {
                        div.field {
                            label for="contact_q" { "Find a contact" }
                            div.toolbar {
                                div.search {
                                    (icon(SEARCH))
                                    input.input id="contact_q" type="search" name="contact_q" value=(f.contact_q) autocomplete="off" data-find="find-contact";
                                }
                                button.btn id="find-contact" type="submit" formmethod="get" formaction=(here) { "Search" }
                            }
                        }
                    }
                    div.field {
                        label for="contact_id" { "Contact" }
                        select.select id="contact_id" name="contact_id" {
                            option value="" selected[f.contact_id.is_empty()] { "Choose a contact" }
                            @for c in &contacts {
                                option value=(c.id) selected[c.id.to_string() == f.contact_id] { (contact_choice_title(c)) }
                            }
                        }
                    }
                    div.form-actions {
                        button.btn.btn-primary type="submit" { "Start" }
                        a.btn href=(back) { "Cancel" }
                    }
                }
            } @else {
                div.form-actions { a.btn href=(back) { "Back to the workflow" } }
            }
        }
    };
    let status = if problem.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let page = shell(
        me,
        theme_of(h),
        &here,
        "Start for a contact",
        &[
            ("Automation", "/workflows"),
            (&name, &back),
            ("Start for a contact", &here),
        ],
        body,
    );
    (status, page).into_response()
}

pub async fn start_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(f): Query<StartForm>,
) -> Response {
    if !me.role.can_write() {
        return start_refused();
    }
    start_form(&s, &me, &h, id, &f, None).await
}

/// The page's way to the one start by hand there is, so every rule of a run applies.
pub async fn start_for_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<StartForm>,
) -> Response {
    if !me.role.can_write() {
        return start_refused();
    }
    let Some(contact) = f.contact_id.parse::<i64>().ok().filter(|c| *c > 0) else {
        return start_form(&s, &me, &h, id, &f, Some("Pick a contact.")).await;
    };
    let actor = actor_of(&me);
    let now = now_ms();
    let started =
        s.db.call(move |c| engine::start_by_hand(c, id, contact, &actor, now))
            .await;
    let problem: String = match started {
        // A start the engine refused is a run too, and its page says why: sent again, the form
        // gets the same answer instead of recording a second one.
        Ok(engine::HandStart::Started { run, .. } | engine::HandStart::Refused { run, .. }) => {
            return Redirect::to(&format!("/runs/{run}")).into_response();
        }
        Ok(engine::HandStart::MissingWorkflow) => return not_found().await,
        Ok(engine::HandStart::MissingContact) => "That contact doesn't exist.".into(),
        Ok(engine::HandStart::NotOn) => "Turn the workflow on first.".into(),
        Ok(engine::HandStart::Paused) => "This workflow is paused. Resume it first.".into(),
        Ok(engine::HandStart::WrongTrigger) => "This workflow does not start by hand.".into(),
        Ok(engine::HandStart::AlreadyRunning) => "This contact is already in the workflow.".into(),
        Err(_) => return oops(),
    };
    start_form(&s, &me, &h, id, &f, Some(&problem)).await
}

pub async fn workflow_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Response {
    let panel = Panel::of(&q);
    let test = match &panel {
        Panel::Test(test) => {
            if !me.role.can_write() {
                return bare(StatusCode::FORBIDDEN, ONLY_TESTERS);
            }
            // Picking a contact tries nothing yet.
            if !test.contact.is_empty() && !s.tests.allow(&me.email, Instant::now()) {
                return bare(StatusCode::TOO_MANY_REQUESTS, TOO_MANY_TESTS);
            }
            Some(test.clone())
        }
        _ => None,
    };
    let actor = format!("person:{}", me.email);
    // The page and what a test takes are read in one call, so they show the same workflow.
    let read =
        s.db.call(move |c| match test {
            None => Ok(read_parts(c, id)?.map(|parts| (parts, None))),
            Some(test) => {
                let real = trial::ReadOnly::new(c)?;
                let Some(parts) = read_parts(&real, id)? else {
                    return Ok(None);
                };
                let tried = try_out(&real, id, &parts.view, &test, &actor, now_ms())?;
                Ok(Some((parts, Some(tried))))
            }
        })
        .await;
    let (mut parts, tried) = match read {
        Ok(Some(read)) => read,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => return oops(),
    };
    parts.origin = s.origin.clone();
    if me.role == crate::auth::Role::Admin
        && matches!(panel, Panel::Trigger(_))
        && flowhook::trigger(&parts.view["draft"]).is_some()
    {
        // A draft stored before it had one gets its address here.
        if parts.hook_key.is_none() {
            let made =
                s.db.call(move |c| {
                    flowhook::ensure(c, id)?;
                    flowhook::key_of(c, id)
                })
                .await;
            let Ok(made) = made else { return oops() };
            parts.hook_key = made;
        }
        if let Some(key) = &parts.hook_key {
            s.known.set(Class::Flow, key, true);
        }
    }
    let tested = match tried {
        None => None,
        Some((tested, None)) => Some(tested),
        // The walk needs only what was taken, so others have the database while it runs.
        Some((tested, Some(pending))) => {
            match tokio::task::spawn_blocking(move || pending.run(tested)).await {
                Ok(Ok(tested)) => Some(tested),
                _ => return oops(),
            }
        }
    };
    let notice = if q.published.is_some() {
        Some(match parts.view["state"] == "on" {
            true => "Published.",
            false => "Published, but still off. Turn it on when you are ready.",
        })
    } else {
        // A new step shows itself; a banner would only push the canvas down.
        (q.saved.is_some() && q.added.is_none()).then_some("Draft saved.")
    }
    .map(|text| Notice {
        text: text.into(),
        refused: false,
    });
    // "2" is canvas.js after a kind was switched, "cond.N" a new condition: either has fields
    // with nothing in them yet.
    parts.added = q.added.clone().unwrap_or_default();
    let switched = parts.added == "2" || parts.added.starts_with("cond.");
    let fresh = q.added.is_some()
        && match &panel {
            Panel::Step {
                id,
                removing: false,
            } => switched || edit::untouched(&parts.view["draft"]["nodes"][id], &parts.stages),
            Panel::Trigger(i) => {
                switched || edit::untouched_trigger(&parts.view["draft"]["triggers"][*i])
            }
            _ => false,
        };
    editor(
        &me,
        &h,
        id,
        &parts,
        &panel,
        At::of(&q),
        notice,
        fresh,
        tested.as_ref(),
    )
    .into_response()
}

// ---- Test with a sample contact ---------------------------------------

/// Contacts offered at once while one is being picked.
const OFFERED: usize = 8;
pub(crate) const TOO_MANY_TESTS: &str =
    "That's a lot of tests at once. Wait a minute, then try again.";
pub(crate) const ONLY_TESTERS: &str = "Only members and admins can test a workflow.";
/// Said when a step makes something another workflow can start on; the test runs no other.
const THIS_ONE_ONLY: &str =
    "This shows this workflow only. A step that starts another workflow can send more.";

struct Tested {
    /// What is on the canvas: the draft, or the published version being tried.
    definition: Value,
    /// The published version's number; None is the draft.
    version: Option<i64>,
    /// Why nothing was tried.
    refusal: Option<&'static str>,
    /// The trigger it was tried as, kept inside the triggers there are.
    starts: usize,
    trial: Trial,
    zone: String,
    now: i64,
}

enum Trial {
    Nothing,
    Pick(Vec<db::ContactRow>),
    Ran { name: String, walk: trial::Walk },
}

fn contact_name(first: &str, last: &str, email: Option<&str>, phone: Option<&str>) -> String {
    crate::web::title_of(first, last, email, phone)
}

/// A test that has read all it needs and has yet to walk.
struct Pending {
    taken: trial::Taken,
    name: String,
    workflow: i64,
    contact: Option<i64>,
    trigger: String,
    actor: String,
    replied: HashSet<String>,
    stop_at: HashMap<String, Vec<String>>,
}

impl Pending {
    fn run(self, mut tested: Tested) -> rusqlite::Result<Tested> {
        let walk = trial::run(
            self.taken,
            &trial::Ask {
                workflow: self.workflow,
                definition: &tested.definition,
                contact: self.contact,
                trigger: &self.trigger,
                actor: &self.actor,
                replied: &self.replied,
                stop_at: &self.stop_at,
            },
        )?;
        tested.trial = Trial::Ran {
            name: self.name,
            walk,
        };
        Ok(tested)
    }
}

/// Reads what a test needs; walking it comes after, off the database.
fn try_out(
    c: &trial::ReadOnly,
    id: i64,
    view: &Value,
    test: &Test,
    actor: &str,
    now: i64,
) -> rusqlite::Result<(Tested, Option<Box<Pending>>)> {
    let published = view["live"].is_object();
    let live = test.live && published;
    let definition = if live {
        view["live"]["definition"].clone()
    } else {
        view["draft"].clone()
    };
    let triggers: Vec<&str> = definition["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["type"].as_str().unwrap_or(""))
        .collect();
    let starts = if test.starts < triggers.len() {
        test.starts
    } else {
        0
    };
    let trigger = triggers
        .get(starts)
        .filter(|kind| edit::TRIGGERS.iter().any(|(known, _)| known == *kind))
        .map(|kind| (*kind).to_owned());
    let mut tested = Tested {
        version: live.then(|| view["live"]["version"].as_i64().unwrap_or(0)),
        refusal: None,
        starts,
        trial: Trial::Nothing,
        zone: db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
        now,
        definition,
    };
    tested.refusal = if test.live && !published {
        Some("This workflow isn't published yet.")
    } else if tested.definition["nodes"]
        .as_object()
        .is_none_or(Map::is_empty)
    {
        Some("Add a step first.")
    } else if engine::lines_start(&tested.definition).is_none() {
        Some("Fix the lines between the steps before testing.")
    } else if trigger.is_none() {
        Some("Choose what starts this workflow before testing.")
    } else {
        None
    };
    let (Some(trigger), None) = (trigger, tested.refusal) else {
        return Ok((tested, None));
    };
    let contact = match test.contact.as_str() {
        "" => None,
        "sample" => Some((None, "Sample person".to_owned())),
        raw => match raw.parse().ok().map(|id| db::contact(c, id)).transpose()? {
            Some(Some(k)) if k.archived_at.is_none() => Some((
                Some(k.id),
                contact_name(
                    &k.first_name,
                    &k.last_name,
                    k.email.as_deref(),
                    k.phone.as_deref(),
                ),
            )),
            Some(Some(_)) => {
                tested.refusal = Some("That contact is archived. Pick another.");
                None
            }
            _ => {
                tested.refusal = Some("That contact doesn't exist.");
                None
            }
        },
    };
    let Some((contact, name)) = contact else {
        let mut rows = db::contacts_page(
            c,
            &db::ContactFilter {
                q: test.q.chars().take(200).collect(),
                limit: OFFERED,
                ..Default::default()
            },
        )?;
        rows.truncate(OFFERED);
        tested.trial = Trial::Pick(rows);
        return Ok((tested, None));
    };
    // A draft with a problem on a step can't be published, so the test goes no further than it.
    // A published version is tried as the engine would run it today.
    let mut stop_at: HashMap<String, Vec<String>> = HashMap::new();
    if !live {
        for (node, problem) in engine::validate_for(c, Some(id), &tested.definition)? {
            if tested.definition["nodes"].get(&node).is_some() {
                stop_at.entry(node).or_default().push(problem.to_owned());
            }
        }
    }
    let replied: HashSet<String> = test.replied.iter().cloned().collect();
    let taken = trial::take(
        c,
        &trial::Ask {
            workflow: id,
            definition: &tested.definition,
            contact,
            trigger: &trigger,
            actor,
            replied: &replied,
            stop_at: &stop_at,
        },
        now,
    )?;
    let pending = Pending {
        taken,
        name,
        workflow: id,
        contact,
        trigger,
        actor: actor.to_owned(),
        replied,
        stop_at,
    };
    Ok((tested, Some(Box::new(pending))))
}

/// A test asked for by a tool.
pub(crate) struct DryRun {
    pub workflow: i64,
    pub contact: i64,
    pub published: bool,
    pub trigger: usize,
    pub replied: BTreeSet<String>,
}

/// What is left of a tool's test once the database has been read.
pub(crate) type Walking = Box<dyn FnOnce() -> rusqlite::Result<Value> + Send>;

/// The editor's own test, answered as data, with the address that shows it: `Err` is the
/// sentence the screen would show instead.
pub(crate) fn dry_run(
    c: &rusqlite::Connection,
    ask: DryRun,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Option<Result<(String, Walking), &'static str>>> {
    let real = trial::ReadOnly::new(c)?;
    let Some(view) = engine::view(&real, ask.workflow)? else {
        return Ok(None);
    };
    let test = Test {
        live: ask.published,
        contact: ask.contact.to_string(),
        starts: ask.trigger,
        replied: ask.replied,
        q: String::new(),
    };
    let (tested, pending) = try_out(&real, ask.workflow, &view, &test, actor, now)?;
    let Some(pending) = pending else {
        return Ok(Some(Err(tested
            .refusal
            .unwrap_or("That contact doesn't exist."))));
    };
    let parts = names(&real)?;
    let walk: Walking = Box::new(move || Ok(told(&pending.run(tested)?, &parts)));
    Ok(Some(Ok((test.query(), walk))))
}

/// A finished test as a tool's answer. Step ids and every sentence that quotes the workflow or
/// the contact are under `untrusted`.
fn told(tested: &Tested, parts: &Parts) -> Value {
    let Trial::Ran { name, walk } = &tested.trial else {
        return Value::Null;
    };
    let nodes = &tested.definition["nodes"];
    let steps: Vec<Value> = walk
        .steps
        .iter()
        .map(|step| {
            let n = &nodes[&step.node];
            let w = would(step, &step.shown, parts, &tested.zone);
            json!({
                "node": step.node,
                "type": n["type"],
                "would": w.mark,
                "says": w.long,
                "at": jiff::Timestamp::from_millisecond(step.at).ok().map(|t| t.to_string()),
                "message": step.message.as_ref().map(|m| json!({
                    "channel": m.channel,
                    "to": m.to,
                    "subject": m.subject,
                    "body": m.body,
                })),
                "request": step.request.as_ref().map(|r| json!({
                    "method": r.method,
                    "url": r.url,
                    "headers": r.headers,
                    "body": r.body,
                })),
            })
        })
        .collect();
    let (end, stopped_at) = match &walk.end {
        End::Finished => ("finished", None),
        End::StoppedByStep => ("stopped_by_a_step", None),
        End::Failed => ("failed", None),
        End::Problem(node) => ("step_has_a_problem", Some(node)),
    };
    json!({
        "version": tested.version,
        "trigger": tested.definition["triggers"][tested.starts]["type"],
        "end": end,
        "note": starts_others(&tested.definition).then_some(THIS_ONE_ONLY),
        "untrusted": { "contactName": name, "problemStep": stopped_at, "steps": steps },
    })
}

/// A tag, a deal added or moved, or a step that names it: what a step starts another workflow with.
fn starts_others(definition: &Value) -> bool {
    definition["nodes"]
        .as_object()
        .into_iter()
        .flat_map(Map::values)
        .any(|n| {
            matches!(
                n["type"].as_str(),
                Some("add_tag" | "create_deal" | "move_deal" | "start_workflow")
            )
        })
}

/// What one tried step says: its box's colour and line, and the sentence in the panel.
struct Would {
    mark: &'static str,
    short: String,
    long: String,
}

fn would(step: &trial::Step, n: &Value, parts: &Parts, zone: &str) -> Would {
    let stages = &parts.stages;
    let say = |mark, short: &str, long: String| Would {
        mark,
        short: short.to_owned(),
        long,
    };
    if n["type"] == "not_moved" {
        return say(
            "would",
            "Not carried over",
            "Does nothing until you rebuild it.".into(),
        );
    }
    if n["type"] == "ai_reply" {
        let (short, shown) = if step.result.starts_with(engine::HANDED) {
            ("Handed to you", "it hands to you")
        } else {
            ("Would ask the Cx Agent", "it replies")
        };
        return say(
            "would",
            short,
            format!("Would ask the Cx Agent. Shown: {shown}."),
        );
    }
    if n["type"] == "stop_workflow" {
        let name = parts.workflow_name(&edit::shown_id(&n["workflowId"]));
        return say(
            "would",
            "Would stop it",
            format!("Would stop \u{201c}{name}\u{201d} for them if it is running."),
        );
    }
    if n["type"] == "start_workflow" {
        let name = parts.workflow_name(&edit::shown_id(&n["workflowId"]));
        return say(
            "would",
            "Would start it",
            format!("Would start \u{201c}{name}\u{201d} for them if it is on."),
        );
    }
    if n["type"] == "web_request" {
        let to = webstep::host(n).unwrap_or_else(|| "the address".into());
        let (mark, short, shown) = if step.state == "failed" {
            ("fails", "It fails", "it fails")
        } else {
            ("would", "It works", "it works")
        };
        return say(mark, short, format!("Would call {to}. Shown: {shown}."));
    }
    if n["type"] == "alert_team" && step.message.is_some() {
        // The copy's sender said "Sent"; nothing was.
        let by = if n["channel"] == "text" {
            "text"
        } else {
            "email"
        };
        let mut said = step.result.replace("Sent to", &format!("Would {by}"));
        if said.contains("Sending to") {
            said = said.replace("Sending to", &format!("Would {by}"));
            said += &format!(" once the {by} connection is working again");
        }
        let mark = if step.state == "failed" {
            "fails"
        } else {
            "would"
        };
        return say(mark, &said, format!("{said}."));
    }
    if step.state == "failed" {
        return say(
            "fails",
            "Would fail",
            format!("Would fail: {}.", step.result),
        );
    }
    if step.state == "skipped" && step.message.is_none() {
        return say(
            "skipped",
            &format!("Skipped: {}", people_say(&step.result)),
            format!("Would be skipped: {}.", people_say(&step.result)),
        );
    }
    let tag = txt(n, "tag").trim().to_lowercase();
    let (short, long) = match n["type"].as_str().unwrap_or("") {
        "wait" if !n["reply"].is_null() => {
            if step.result == engine::REPLIED {
                (
                    "They reply".to_owned(),
                    "Would wait for a reply. Shown: they reply.".to_owned(),
                )
            } else {
                let (value, unit) = duration_parts(&n["reply"]);
                (
                    "Time runs out".to_owned(),
                    format!(
                        "Would wait for a reply, at most {}. Shown: time runs out.",
                        plural(value, unit)
                    ),
                )
            }
        }
        "wait" if !n["event"].is_null() => {
            let (value, unit) = duration_parts(&n["limit"]);
            let (short, shown) = if step.result == engine::HAD_TAG {
                let has = "They have it already";
                return say(
                    "would",
                    has,
                    format!("{has}, so they would go straight on."),
                );
            } else if step.result == engine::HAPPENED {
                ("It happens", "it happens")
            } else {
                ("Time runs out", "time runs out")
            };
            (
                short.to_owned(),
                format!(
                    "Would wait for {}, at most {}. Shown: {shown}.",
                    awaited_words(&n["event"], parts),
                    plural(value, unit)
                ),
            )
        }
        "wait" if step.result == engine::OPEN_NOW => (
            "Goes straight on".to_owned(),
            "It is already time, so they would go straight on.".to_owned(),
        ),
        "wait" => {
            let until = step
                .until
                .map(|at| time::moment_label(at, zone))
                .unwrap_or_default();
            (
                "Would wait".to_owned(),
                format!("Would wait until {until}."),
            )
        }
        "if" => {
            let way = if step.result == "yes" { "Yes" } else { "No" };
            (
                format!("Takes {way}"),
                format!(
                    "Takes the {way} path. Checked: {}.",
                    all_conditions(n, parts)
                ),
            )
        }
        "stop" => ("Would stop here".into(), "Would stop here.".into()),
        "add_tag" => (
            "Would add the tag".into(),
            format!("Would add the tag {tag}."),
        ),
        "remove_tag" => (
            "Would remove the tag".into(),
            format!("Would remove the tag {tag}."),
        ),
        "add_task" => {
            let due = step.due.as_deref().map_or(String::new(), |due| {
                format!(", due {}", due_label(due, step.at, zone))
            });
            (
                "Would add the task".into(),
                format!(
                    "Would add the task \u{201c}{}\u{201d}{due}.",
                    txt(n, "title").trim()
                ),
            )
        }
        "add_note" => ("Would add a note".into(), "Would add this note.".into()),
        "assign_owner" => (
            "Would assign the owner".into(),
            format!(
                "Would make {} their owner.",
                owner_name(&txt(n, "owner"), parts)
            ),
        ),
        "update_field" => (
            "Would update the field".into(),
            format!(
                "Would set {}.",
                engine::field_rows(n)
                    .map(|row| format!(
                        "{} to \u{201c}{}\u{201d}",
                        parts.field_name(&txt(row, "field")),
                        first_words(&txt(row, "value"))
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        "opt_out" => (
            "Would opt them out".into(),
            format!("Would opt them out of {}.", channel_words(&n["channel"])),
        ),
        "create_deal" if step.result == engine::MOVED => (
            "Would move the opportunity".into(),
            format!(
                "Would move their open opportunity to {}.",
                stage_name(stages, n["stageId"].as_i64().unwrap_or(0))
            ),
        ),
        "create_deal" => (
            "Would create the opportunity".into(),
            format!(
                "Would create the opportunity \u{201c}{}\u{201d} in {}.",
                txt(n, "title").trim(),
                stage_name(stages, n["stageId"].as_i64().unwrap_or(0))
            ),
        ),
        "move_deal" => (
            "Would move the opportunity".into(),
            format!(
                "Would move their opportunity to {}.",
                stage_name(stages, n["stageId"].as_i64().unwrap_or(0))
            ),
        ),
        _ => return would_send(step, zone),
    };
    Would {
        mark: "would",
        short,
        long,
    }
}

/// A message step: what the step decides, then what the sender's checks would do with it.
fn would_send(step: &trial::Step, zone: &str) -> Would {
    let Some(m) = &step.message else {
        return Would {
            mark: "skipped",
            short: format!("Skipped: {}", step.result),
            long: format!("Would be skipped: {}.", step.result),
        };
    };
    let text = m.channel == "text";
    let verb = if text { "text" } else { "email" };
    let (mark, short, fate) = match (m.state.as_str(), m.sent_at) {
        ("sent", Some(sent)) if sent > step.at => (
            "would",
            format!("Would {verb} {}", m.to),
            format!(
                "Would {verb} {} on {}, when sending hours and daily limits allow.",
                m.to,
                time::moment_label(sent, zone)
            ),
        ),
        ("sent", _) => (
            "would",
            format!("Would {verb} {}", m.to),
            format!("Would {verb} {}.", m.to),
        ),
        ("failed", _) => {
            let why = send::reason(&m.channel, m.error.as_deref().unwrap_or(""));
            (
                "skipped",
                format!("Not sent: {why}"),
                format!("Would not {verb} {}: {why}.", m.to),
            )
        }
        ("discarded", _) => (
            "skipped",
            "Would not send".to_owned(),
            format!(
                "Would not {verb} {}: they reply, or the booking starts, before it can go.",
                m.to
            ),
        ),
        ("waiting", _) => (
            "waits",
            "Waits on the Dashboard".to_owned(),
            format!(
                "Would wait on the Dashboard: daily limits hold this {verb} to {} for more than 3 days.",
                m.to
            ),
        ),
        _ => (
            "waits",
            "Would be held".to_owned(),
            format!(
                "Would {verb} {} once the {verb} connection is working again.",
                m.to
            ),
        ),
    };
    match &step.waits {
        Some(why) => Would {
            mark: "waits",
            short: "Waits on the Dashboard".into(),
            long: format!(
                "Would wait on the Dashboard: {why}. The test goes on as if a person sent it at once. {fate}"
            ),
        },
        None => Would {
            mark,
            short,
            long: fate,
        },
    }
}

// A test and a past run colour the canvas the same way.

/// Nothing reached yet but the trigger the run starts by, and the line from it.
fn start_colouring(f: &mut Flow, trigger: Option<usize>) {
    if let Some(card) = trigger.and_then(|n| f.triggers.get_mut(n)) {
        card.mark = "would";
        card.took = Some("start");
    }
    for card in &mut f.steps {
        card.mark = "unreached";
    }
}

/// One reached step's box: its colour, the line the run left it by, and what happened there.
fn paint(
    card: &mut canvas::Card,
    number: usize,
    mark: &'static str,
    took: Option<&'static str>,
    short: String,
    long: &str,
) {
    card.mark = mark;
    card.took = took;
    card.link.label = format!("Step {number}, {}. {long}", card.line);
    card.line = short;
}

/// Colours the boxes and lines with what was tried.
fn colour(id: i64, f: &mut Flow, test: &Test, tested: &Tested, parts: &Parts, at: At) {
    let here = at.page(id, &Panel::Test(test.clone()));
    for card in f.triggers.iter_mut().chain(f.steps.iter_mut()) {
        card.link.href = here.clone();
    }
    let Trial::Ran { walk, .. } = &tested.trial else {
        return;
    };
    start_colouring(f, Some(tested.starts));
    for step in &walk.steps {
        let Some(i) = f.positions.get(&step.node).map(|n| n - 1) else {
            continue;
        };
        let n = &f.nodes[&step.node];
        let w = would(step, &step.shown, parts, &tested.zone);
        let kind = n["type"].as_str().unwrap_or("");
        let card = &mut f.steps[i];
        card.link.href = format!("{here}#t-{}", i + 1);
        let took = engine::followed(kind, &step.state, &step.result);
        paint(card, i + 1, w.mark, took, w.short, &w.long);
    }
    if let End::Problem(node) = &walk.end
        && let Some(i) = f.positions.get(node).map(|n| n - 1)
    {
        f.steps[i].mark = "fails";
    }
}

#[allow(clippy::too_many_arguments)]
fn test_panel(
    id: i64,
    parts: &Parts,
    f: &Flow,
    problems: &HashMap<String, Vec<String>>,
    test: &Test,
    tested: &Tested,
    at: At,
    is_admin: bool,
) -> Markup {
    let view = &parts.view;
    let page = |change: Test| at.page(id, &Panel::Test(change));
    // Another version or trigger is another run: which waits were answered starts over.
    let fresh = || Test {
        replied: BTreeSet::new(),
        ..test.clone()
    };
    let published = view["live"].is_object();
    let number = view["live"]["version"].as_i64().unwrap_or(0);
    let triggers: Vec<&str> = tested.definition["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(trigger_label)
        .collect();
    html! {
        p {
            @match tested.version {
                Some(n) => { "Testing version " (n) ", the published one." }
                None => { "Testing the draft." }
            }
        }
        @if tested.version.is_some() {
            a.btn.panel-add href=(page(Test { live: false, ..fresh() })) { "Test the draft" }
        } @else if published && view["draft"] != view["live"]["definition"] {
            a.btn.panel-add href=(page(Test { live: true, ..fresh() })) { "Test version " (number) }
        }
        @if triggers.len() > 1 {
            nav.test-starts aria-label="As if started by" {
                span.t-meta { "As if started by" }
                @for (i, label) in triggers.iter().enumerate() {
                    a.btn href=(page(Test { starts: i, ..fresh() })) aria-current=[(i == tested.starts).then_some("true")] { (label) }
                }
            }
        } @else if let Some(label) = triggers.first() {
            p.t-meta { "As if started by: " (label) }
        }
        @if let Some(refusal) = tested.refusal {
            div.step-problem role="alert" { (refusal) }
        }
        @match &tested.trial {
            Trial::Nothing => {}
            Trial::Pick(rows) => {
                form.test-search method="get" action=(format!("/workflows/{id}")) {
                    input type="hidden" name="panel" value="test";
                    @if test.live { input type="hidden" name="version" value="live"; }
                    @if tested.starts > 0 { input type="hidden" name="starts" value=(tested.starts); }
                    @if let Some(zoom) = at.zoom { input type="hidden" name="zoom" value=(zoom); }
                    @if let Some(view) = at.view { input type="hidden" name="view" value=(view); }
                    input.input type="search" name="q" value=(test.q) maxlength="200" autocomplete="off" aria-label="Search contacts" placeholder="Search contacts";
                    button.btn type="submit" { "Search" }
                }
                div.picker-list {
                    @let pick = |contact: String| page(Test { contact, q: String::new(), ..fresh() });
                    a.picker-button href=(pick("sample".into())) {
                        span.picker-title { "Sample person" }
                        span.picker-note { "Never saved. Agrees to texts." }
                    }
                    @for row in rows {
                        a.picker-button href=(pick(row.id.to_string())) {
                            span.picker-title { (contact_name(&row.first_name, &row.last_name, row.email.as_deref(), row.phone.as_deref())) }
                            span.picker-note { (crate::web::shown_phone(row.email.as_deref().or(row.phone.as_deref()).unwrap_or(""))) }
                        }
                    }
                }
                @if rows.is_empty() && !test.q.is_empty() { p.t-meta { "No contacts match." } }
            }
            Trial::Ran { name, walk } => {
                div.test-who {
                    p { "Tried with " strong { (name) } }
                    a.btn href=(page(Test { contact: String::new(), ..fresh() })) { "Change" }
                }
                ol.test-steps {
                    @for step in &walk.steps {
                        @if let Some(&number) = f.positions.get(&step.node) {
                            @let n = &step.shown;
                            @let w = would(step, n, parts, &tested.zone);
                            li id=(format!("t-{number}")) class=(w.mark) {
                                strong { (number) "  " (step_label(n["type"].as_str().unwrap_or(""))) }
                                @if step.at > tested.now { span.t-meta { (time::moment_label(step.at, &tested.zone)) } }
                                p { (w.long) }
                                @if let Some(m) = &step.message {
                                    @if !m.subject.is_empty() { p.test-subject { (m.subject) } }
                                    p.msg-body { (m.body) }
                                    @if n["type"] == "send_email" && design::is(n) {
                                        a.btn href=(format!("/workflows/{id}/email/{}{}", step.node, if test.live { "?version=live" } else { "" })) { "See how it looks" }
                                    }
                                }
                                @if n["type"] == "add_note" { p.msg-body { (txt(n, "body")) } }
                                @if let Some(r) = &step.request {
                                    p.msg-body { (r.method) " " (r.url) }
                                    @if !r.headers.is_empty() { p.t-meta { "Headers, values hidden: " (r.headers.join(", ")) } }
                                    @if let Some(body) = &r.body { p.msg-body { (body) } }
                                    (saved_values(&r.saved))
                                    @if step.state == "done" && r.saved.is_empty() && webstep::saves(n).next().is_some() {
                                        p.t-meta { "Send a test request from this step to see its values here." }
                                    }
                                }
                                @if matches!(n["type"].as_str(), Some("wait" | "web_request" | "ai_reply")) && edit::outputs(n).len() > 1 {
                                    @let mut replied = test.replied.clone();
                                    @let answered = !replied.insert(step.node.clone());
                                    @if answered { @let _ = replied.remove(&step.node); }
                                    a.btn href=(page(Test { replied, ..test.clone() })) { "Show the other path" }
                                }
                            }
                        }
                    }
                }
                @match &walk.end {
                    End::Finished => { p { "The enrollment would finish here." } }
                    // The step itself already reads "Would stop here."
                    End::StoppedByStep => {}
                    End::Failed => { div.step-problem role="alert" { "The enrollment would need attention." } }
                    End::Problem(node) => {
                        @let number = f.positions.get(node).copied().unwrap_or(0);
                        p { "The test stops at step " (number) "." }
                        (problem_markup(problems, node, is_admin))
                        a.btn.panel-add href=(at.page(id, &step_panel(node))) { "Open step " (number) }
                    }
                }
                @if starts_others(&tested.definition) { p { (THIS_ONE_ONLY) } }
                p.t-meta { "Nothing was saved or sent." }
            }
        }
    }
}

// ---- Seeing a designed email ----------------------------------------------------------------

#[derive(Deserialize)]
pub struct PreviewQuery {
    /// "live" for the published version, else the draft.
    version: Option<String>,
}

type Preview = (String, String, Result<design::Email, &'static str>);

/// A step's designed email for a made-up contact: the workflow's name, the subject, the email.
async fn preview_of(
    s: &AppState,
    id: i64,
    node: String,
    live: bool,
) -> Result<Option<Preview>, db::DbError> {
    s.db.call(move |c| {
        let Some(view) = engine::view(c, id)? else {
            return Ok(None);
        };
        let def = if live {
            &view["live"]["definition"]
        } else {
            &view["draft"]
        };
        let n = &def["nodes"][&node];
        if n["type"] != "send_email" || !design::is(n) {
            return Ok(None);
        }
        let (subject, email) = design::sample(c, def, n)?;
        Ok(Some((txt(&view, "name"), subject, email)))
    })
    .await
}

pub async fn email_preview_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path((id, node)): Path<(i64, String)>,
    Query(q): Query<PreviewQuery>,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "Only a member or an admin can see this.",
        );
    }
    let live = q.version.as_deref() == Some("live");
    let (name, subject, email) = match preview_of(&s, id, node.clone(), live).await {
        Ok(Some(found)) => found,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => return oops(),
    };
    let here = format!("/workflows/{id}/email/{node}");
    let frame = format!("{here}/frame{}", if live { "?version=live" } else { "" });
    let body = html! {
        main.page {
            div.page-head {
                h1.t-page { "How it looks" }
                a.btn href=(format!("/workflows/{id}?step={node}")) { "Back to the step" }
            }
            @if subject.is_empty() { p { "No subject yet" } } @else { p { "Subject: " strong { (subject) } } }
            p.t-meta { "Shown for a made-up contact. Your logo, colour and address are in " a href="/settings" { "Settings" } "." }
            @match email {
                Ok(_) => iframe src=(frame) title="The email" width="100%" height="900" frameborder="0" sandbox="" {},
                Err(why) => p.step-problem role="alert" { (why) },
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &here,
        "How it looks",
        &[
            ("Automation", "/workflows"),
            (&name, &format!("/workflows/{id}")),
            ("How it looks", ""),
        ],
        body,
    )
    .into_response()
}

/// The email itself, exactly as it is sent, shut in: no script, no form, nothing but https
/// images, and only HighWest's own pages may show it.
pub(crate) const EMAIL_CSP: &str = "default-src 'none'; img-src https:; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'; sandbox";

pub async fn email_preview_frame(
    State(s): S,
    Extension(me): Extension<Person>,
    Path((id, node)): Path<(i64, String)>,
    Query(q): Query<PreviewQuery>,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "Only a member or an admin can see this.",
        );
    }
    let live = q.version.as_deref() == Some("live");
    match preview_of(&s, id, node, live).await {
        Ok(Some((_, _, Ok(email)))) => (
            [(header::CONTENT_SECURITY_POLICY, EMAIL_CSP)],
            axum::response::Html(email.html(
                Some(&format!("{}/b/m/sample", s.origin)),
                &format!("{}/u/sample", s.origin),
            )),
        )
            .into_response(),
        Ok(_) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => oops(),
    }
}

// ---- Changing the draft -------------------------------------------------------------------

enum Change {
    /// Saved, or nothing to save: the new seal, and what to show next.
    Done(String, Panel),
    /// Done, and the panel shows the step this added.
    Added(String, Panel),
    /// Done, and this condition row is new and empty.
    Row(String, Panel, usize),
    Stale(Panel),
    Refused(&'static str, Panel),
    Missing,
}

/// One change to a draft. Read, check and write happen in one call on the database thread, so
/// nothing can move between the check and the write.
async fn change(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    q: &PageQuery,
    apply: impl FnOnce(&mut rusqlite::Connection, &Value, &str) -> rusqlite::Result<Change>
    + Send
    + 'static,
) -> Response {
    if let Some(no) = need_member(me) {
        return no;
    }
    let actor = format!("person:{}", me.email);
    let admin = me.role == crate::auth::Role::Admin;
    let result =
        s.db.call(move |c| match engine::view(c, id)? {
            Some(view) if admin => apply(c, &view, &actor),
            Some(view) => keeping_web_steps(c, id, &view, |c| apply(c, &view, &actor)),
            None => Ok(Change::Missing),
        })
        .await;
    answer_change(s, me, h, id, q, result).await
}

const ADMINS_STEP: &str = "Only an admin can change a web request step.";

/// A change by someone who is not an admin: undone if it adds, changes or removes a web
/// request's settings. Going back to what an admin published is allowed.
fn keeping_web_steps(
    c: &mut rusqlite::Connection,
    id: i64,
    view: &Value,
    apply: impl FnOnce(&mut rusqlite::Connection) -> rusqlite::Result<Change>,
) -> rusqlite::Result<Change> {
    c.execute_batch("SAVEPOINT web_steps")?;
    let done = apply(c).and_then(|done| {
        let after = engine::view(c, id)?.map(|v| v["draft"].clone());
        let refused = after.is_some_and(|after| {
            webstep::changed(&view["draft"], &after) && after != view["live"]["definition"]
        });
        Ok(match done {
            Change::Done(_, panel) | Change::Added(_, panel) | Change::Row(_, panel, _)
                if refused =>
            {
                (Change::Refused(ADMINS_STEP, panel), true)
            }
            done => (done, false),
        })
    });
    match &done {
        Ok((_, false)) => c.execute_batch("RELEASE web_steps")?,
        _ => c.execute_batch("ROLLBACK TO web_steps; RELEASE web_steps")?,
    }
    done.map(|(done, _)| done)
}

/// The page or redirect that says how a change went.
async fn answer_change(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    q: &PageQuery,
    result: Result<Change, db::DbError>,
) -> Response {
    let at = At::of(q);
    let added = match &result {
        Ok(Change::Added(..)) => "&added=1".to_owned(),
        Ok(Change::Row(_, _, row)) => format!("&added=cond.{row}"),
        _ => String::new(),
    };
    let (status, text, panel) = match result {
        Ok(
            Change::Done(seen, panel) | Change::Added(seen, panel) | Change::Row(seen, panel, _),
        ) => {
            // canvas.js saves as the person types and carries the new seal on.
            if h.contains_key("x-hw-auto") {
                return (StatusCode::NO_CONTENT, [("x-hw-seen", seen)]).into_response();
            }
            let to = match &panel {
                Panel::Closed => at.page(id, &panel),
                _ => at.url(
                    format!("/workflows/{id}"),
                    &format!("{}&saved=1{added}", panel.query()),
                ),
            };
            return ([("x-hw-seen", seen)], Redirect::to(&to)).into_response();
        }
        Ok(Change::Stale(panel)) => (StatusCode::CONFLICT, CHANGED, panel),
        Ok(Change::Refused(text, panel)) => (StatusCode::UNPROCESSABLE_ENTITY, text, panel),
        Ok(Change::Missing) => return bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => return oops(),
    };
    let Some(parts) = workflow_parts(s, id).await else {
        return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
    };
    let notice = Notice {
        text: text.into(),
        refused: true,
    };
    let page = editor(me, h, id, &parts, &panel, at, Some(notice), false, None);
    (status, page).into_response()
}

pub async fn copy_page(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    match crate::web::copied(&s, &me, id).await {
        Ok(engine::Copied::Yes(new, _)) => {
            Redirect::to(&format!("/workflows/{new}")).into_response()
        }
        Ok(engine::Copied::Missing) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Ok(engine::Copied::AdminsStep) => bare(StatusCode::FORBIDDEN, ADMINS_STEP),
        Err(_) => oops(),
    }
}

pub async fn delete_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Response {
    if let Some(no) = admin_page(&me) {
        return no;
    }
    let text = match crate::web::deleted(&s, &me, id).await {
        Ok(engine::Deleted::Yes(_)) => return Redirect::to("/workflows").into_response(),
        Ok(engine::Deleted::Missing) => {
            return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
        }
        Ok(refused) => crate::web::kept_because(&refused),
        Err(_) => return oops(),
    };
    let Some(parts) = workflow_parts(&s, id).await else {
        return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
    };
    let notice = Notice {
        text: text.into(),
        refused: true,
    };
    let (at, panel) = (At::of(&q), Panel::Closed);
    let page = editor(&me, &h, id, &parts, &panel, at, Some(notice), false, None);
    (StatusCode::CONFLICT, page).into_response()
}

/// A builder tab opened before the canvas still sends to the old addresses.
pub async fn old_builder_page() -> Response {
    bare(
        StatusCode::CONFLICT,
        "HighWest was updated while this page was open. Reload the page and make your edit again.",
    )
}

/// The old builder's "Add a step" link.
pub async fn old_add_link(Path(id): Path<i64>) -> Response {
    Redirect::to(&format!("/workflows/{id}")).into_response()
}

fn field(form: &edit::Fields, name: &str) -> String {
    form.get(name).cloned().unwrap_or_default()
}

/// Seals each header value just typed and leaves only its number in the form. A number sent by
/// the browser is thrown away first.
fn seal_typed(
    c: &rusqlite::Connection,
    key: Option<&crate::email::SealKey>,
    workflow: i64,
    form: &mut edit::Fields,
) -> rusqlite::Result<Result<(), &'static str>> {
    form.retain(|name, _| !(name.starts_with("header.") && name.ends_with(".secret")));
    let host = webstep::host(&json!({ "url": clean(&field(form, "url")) }));
    for i in 0..webstep::MAX_HEADERS {
        let Some(typed) = form.remove(&format!("header.{i}.value")) else {
            continue;
        };
        let value = typed.trim();
        if value.is_empty() {
            continue;
        }
        if field(form, &format!("header.{i}.name")).trim().is_empty() {
            return Ok(Err("Name the header before typing its value."));
        }
        if !webstep::header_value_ok(value) {
            return Ok(Err(
                "A header value is one line of ordinary characters, with no accents or symbols outside the keyboard.",
            ));
        }
        let Some(host) = &host else {
            return Ok(Err("Finish the address before typing a header value."));
        };
        let Some(key) = key else {
            return Ok(Err(
                "Header values can't be saved until HighWest has its secret key.",
            ));
        };
        let id = webstep::keep_secret(c, key, workflow, host, value)?;
        form.insert(format!("header.{i}.secret"), id.to_string());
    }
    Ok(Ok(()))
}

/// One step's panel, saved.
fn save_step(
    c: &mut rusqlite::Connection,
    key: Option<&crate::email::SealKey>,
    id: i64,
    view: &Value,
    mut form: edit::Fields,
    actor: &str,
) -> rusqlite::Result<Change> {
    let (node, seen) = (field(&form, "step"), field(&form, "seen"));
    let mut draft = view["draft"].clone();
    let panel = step_panel(&node);
    let Some(was) = draft["nodes"]
        .get(&node)
        .filter(|n| seal(n) == seen)
        .cloned()
    else {
        return Ok(Change::Stale(panel));
    };
    let stages = db::stage_list(c)?;
    let forms: Vec<i64> = crate::inbox::forms(c)?.iter().map(|f| f.id).collect();
    let bookings: Vec<i64> = crate::calendar::booking_types(c)?
        .iter()
        .map(|t| t.id)
        .collect();
    let workflows: Vec<i64> = workflow_names(c, false)?
        .iter()
        .filter_map(|(id, _)| id.parse().ok())
        .collect();
    let picks = edit::Picks {
        stages: &stages,
        forms: &forms,
        bookings: &bookings,
        workflows: &workflows,
    };
    // The sealed values are kept only if the step is.
    let tx = db::unit(c)?;
    if was["type"] == "web_request"
        && let Err(text) = seal_typed(&tx, key, id, &mut form)?
    {
        return Ok(Change::Refused(text, panel));
    }
    let new = match edit::apply_step(&obj(&draft["nodes"]), &node, &form, &picks) {
        Ok(new) => new,
        Err(text) => return Ok(Change::Refused(text, panel)),
    };
    let seen = seal(&new);
    let rows = edit::conditions(&new).1.len();
    // Nothing changed, nothing written: not even who changed the draft last.
    if new != was {
        draft["nodes"][&node] = new;
        edit::drop_first_stop(&mut draft, &was);
        edit::upgrade(&mut draft, &node, &was);
        engine::save_draft(&tx, id, None, &draft, actor, now_ms())?;
    }
    tx.commit()?;
    Ok(saved(&form, rows, seen, panel))
}

/// Saved. After "Add condition" the last of the `rows` is the new one.
fn saved(form: &edit::Fields, rows: usize, seen: String, panel: Panel) -> Change {
    match form.get("cond").is_some_and(|action| action == "add") {
        true => Change::Row(seen, panel, rows - 1),
        false => Change::Done(seen, panel),
    }
}

pub async fn save_step_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    let key = s.seal.clone();
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        save_step(c, key.as_ref(), id, view, form, actor)
    })
    .await
}

/// "Send a test request": saves what the panel holds, then really calls the address once.
pub async fn try_request_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return bare(StatusCode::FORBIDDEN, ADMINS_STEP);
    }
    let node = field(&form, "step");
    let (key, actor) = (s.seal.clone(), format!("person:{}", me.email));
    let saved =
        s.db.call(move |c| match engine::view(c, id)? {
            Some(view) => save_step(c, key.as_ref(), id, &view, form, &actor),
            None => Ok(Change::Missing),
        })
        .await;
    if !matches!(saved, Ok(Change::Done(..))) {
        return answer_change(&s, &me, &h, id, &q, saved).await;
    }
    let refused = match webstep::test_request(&s, id, node.clone(), now_ms()).await {
        // The panel says what it answered.
        Ok(webstep::Tried::Said { .. }) => {
            let at = At::of(&q);
            let to = at.url(
                format!("/workflows/{id}"),
                &format!("{}&saved=1", step_panel(&node).query()),
            );
            return Redirect::to(&to).into_response();
        }
        Ok(webstep::Tried::NotReady(why)) => why,
        Ok(webstep::Tried::TooMany) => "Too many web requests just now. Try again in a minute.",
        Err(_) => return oops(),
    };
    let refused = Ok(Change::Refused(refused, step_panel(&node)));
    answer_change(&s, &me, &h, id, &q, refused).await
}

pub async fn save_trigger_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let Ok(index) = field(&form, "n").parse::<usize>() else {
            return Ok(Change::Refused(edit::UNREADABLE, Panel::Closed));
        };
        let seen = field(&form, "seen");
        let mut draft = view["draft"].clone();
        let panel = Panel::Trigger(index);
        let Some(was) = draft["triggers"]
            .get(index)
            .filter(|t| seal(t) == seen)
            .cloned()
        else {
            return Ok(Change::Stale(panel));
        };
        let stages = db::stage_list(c)?;
        let forms: Vec<i64> = crate::inbox::forms(c)?.iter().map(|f| f.id).collect();
        let bookings: Vec<i64> = crate::calendar::booking_types(c)?
            .iter()
            .map(|t| t.id)
            .collect();
        let picks = edit::Picks {
            stages: &stages,
            forms: &forms,
            bookings: &bookings,
            workflows: &[],
        };
        let new = match edit::apply_trigger(&was, &form, &picks) {
            Ok(new) => new,
            Err(text) => return Ok(Change::Refused(text, panel)),
        };
        let seen = seal(&new);
        let rows = edit::conditions(&new).1.len();
        if new != was {
            draft["triggers"][index] = new;
            edit::fit_version(&mut draft);
            engine::save_draft(c, id, None, &draft, actor, now_ms())?;
        }
        Ok(saved(&form, rows, seen, panel))
    })
    .await
}

pub async fn save_name_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let was = txt(view, "name");
        if field(&form, "seen") != seal(&Value::from(was.as_str())) {
            return Ok(Change::Stale(Panel::Closed));
        }
        let sent = field(&form, "name")
            .lines()
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_owned();
        if sent.chars().count() > 100 {
            return Ok(Change::Refused(
                "Name it in under 100 characters.",
                Panel::Closed,
            ));
        }
        let name = clean(&sent);
        if name.is_empty() {
            return Ok(Change::Refused("Give it a name.", Panel::Closed));
        }
        if sent == edit::line(&was) {
            return Ok(Change::Done(seal(&Value::from(was)), Panel::Closed));
        }
        engine::save_draft(c, id, Some(&name), &view["draft"], actor, now_ms())?;
        Ok(Change::Done(seal(&Value::from(name)), Panel::Closed))
    })
    .await
}

/// "New address": the old one stops at once.
pub async fn new_address(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return bare(
            StatusCode::FORBIDDEN,
            "Only an admin can change the address.",
        );
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| flowhook::rotate(c, id, &actor, now_ms()))
        .await
    {
        Ok(Some((old, new))) => {
            s.known.set(Class::Flow, &old, false);
            s.known.set(Class::Flow, &new, true);
            let panel = field(&form, "n")
                .parse()
                .map_or(Panel::Settings, Panel::Trigger);
            Redirect::to(&At::of(&q).page(id, &panel)).into_response()
        }
        Ok(None) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => oops(),
    }
}

/// "Use this example": fields to pick from without waiting for a post.
pub async fn paste_example(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let text = field(&form, "example");
    let read = (text.len() <= flowhook::BODY_CAP)
        .then(|| flowhook::parse("application/json", text.as_bytes()).ok())
        .flatten();
    let Some(post) = read else {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That example couldn't be read. Paste what the other service sends, up to 100 fields and 5 levels.",
        );
    };
    let done =
        s.db.call(move |c| {
            // Pasting makes the address, so only a workflow that shows one may.
            let hooked = engine::view(c, id)?.map(|v| flowhook::trigger(&v["draft"]).is_some());
            if hooked == Some(true) {
                flowhook::paste(c, id, &post, now_ms())?;
            }
            Ok(hooked)
        })
        .await;
    match done {
        Ok(Some(true)) => {
            let panel = Panel::Trigger(field(&form, "n").parse().unwrap_or(0));
            Redirect::to(&At::of(&q).page(id, &panel)).into_response()
        }
        Ok(Some(false)) => bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This workflow doesn't start from a webhook.",
        ),
        Ok(None) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => oops(),
    }
}

/// Whether email and texts are connected.
fn channels_connected(c: &rusqlite::Connection) -> rusqlite::Result<(bool, bool)> {
    let on = |channel: &str| -> rusqlite::Result<bool> {
        c.query_row(
            "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = ?1 AND state != 'removed')",
            [channel],
            |r| r.get(0),
        )
    };
    Ok((on("email")?, on("text")?))
}

pub async fn add_step(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let (after, key, kind) = (
            field(&form, "after"),
            field(&form, "key"),
            field(&form, "type"),
        );
        // What is not connected yet stops Publish, never drafting.
        if !MENU.iter().any(|(_, kinds)| kinds.contains(&kind.as_str())) {
            return Ok(Change::Refused(
                "That step is not ready yet.",
                Panel::Closed,
            ));
        }
        let mut draft = view["draft"].clone();
        if field(&form, "seen") != seal(&draft) {
            return Ok(Change::Stale(Panel::Closed));
        }
        let stages = db::stage_list(c)?;
        match edit::add_step(&mut draft, &after, &key, &kind, &stages) {
            Ok(new) => {
                engine::save_draft(c, id, None, &draft, actor, now_ms())?;
                Ok(Change::Added(seal(&draft), step_panel(&new)))
            }
            Err(text) => Ok(Change::Refused(text, add_panel(&after, &key))),
        }
    })
    .await
}

/// "Join an existing step": the open end of a path goes on to a step that is already there.
pub async fn join_step(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let (after, key, to) = (
            field(&form, "after"),
            field(&form, "key"),
            field(&form, "to"),
        );
        let mut draft = view["draft"].clone();
        if field(&form, "seen") != seal(&draft) {
            return Ok(Change::Stale(Panel::Closed));
        }
        if let Err(text) = edit::join(&mut draft, &after, &key, &to) {
            return Ok(Change::Refused(text, add_panel(&after, &key)));
        }
        engine::save_draft(c, id, None, &draft, actor, now_ms())?;
        Ok(Change::Done(seal(&draft), step_panel(&after)))
    })
    .await
}

pub async fn remove_step(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let node = field(&form, "step");
        let mut draft = view["draft"].clone();
        let panel = Panel::Step {
            id: node.clone(),
            removing: true,
        };
        if field(&form, "seen") != seal(&draft) {
            return Ok(Change::Stale(step_panel(&node)));
        }
        let keep = form.get("keep").map(String::as_str);
        if let Err(text) = edit::remove_step(&mut draft, &node, keep) {
            return Ok(Change::Refused(text, panel));
        }
        engine::save_draft(c, id, None, &draft, actor, now_ms())?;
        Ok(Change::Done(seal(&draft), Panel::Closed))
    })
    .await
}

pub async fn move_step(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let (node, to) = (field(&form, "step"), field(&form, "to"));
        let mut draft = view["draft"].clone();
        if field(&form, "seen") != seal(&draft) {
            return Ok(Change::Stale(step_panel(&node)));
        }
        let moved = to
            .split_once(':')
            .ok_or(edit::UNREADABLE)
            .and_then(|(key, after)| edit::move_step(&mut draft, &node, after, key));
        if let Err(text) = moved {
            return Ok(Change::Refused(text, Panel::Move { id: node }));
        }
        engine::save_draft(c, id, None, &draft, actor, now_ms())?;
        Ok(Change::Done(seal(&draft), step_panel(&node)))
    })
    .await
}

pub async fn add_trigger(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let mut draft = view["draft"].clone();
        if field(&form, "seen") != seal(&draft) {
            return Ok(Change::Stale(Panel::Closed));
        }
        match edit::add_trigger(&mut draft, &field(&form, "type")) {
            Ok(index) => {
                engine::save_draft(c, id, None, &draft, actor, now_ms())?;
                Ok(Change::Added(seal(&draft), Panel::Trigger(index)))
            }
            Err(text) => Ok(Change::Refused(text, Panel::Closed)),
        }
    })
    .await
}

/// Sent from the trigger's own panel, so what the person saw is that trigger.
pub async fn remove_trigger(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        let Ok(index) = field(&form, "n").parse::<usize>() else {
            return Ok(Change::Refused(edit::UNREADABLE, Panel::Closed));
        };
        let seen = field(&form, "seen");
        let mut draft = view["draft"].clone();
        let Some(rows) = draft
            .get_mut("triggers")
            .and_then(Value::as_array_mut)
            .filter(|rows| rows.get(index).is_some_and(|t| seal(t) == seen))
        else {
            return Ok(Change::Stale(Panel::Trigger(index)));
        };
        rows.remove(index);
        engine::save_draft(c, id, None, &draft, actor, now_ms())?;
        Ok(Change::Done(seal(&draft), Panel::Closed))
    })
    .await
}

/// "Discard changes": the draft goes back to the published version.
pub async fn discard_changes(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    change(&s, &me, &h, id, &q, move |c, view, actor| {
        if field(&form, "seen") != seal(&view["draft"]) {
            return Ok(Change::Stale(Panel::Closed));
        }
        if !view["live"].is_object() {
            return Ok(Change::Refused(
                "There is no published version to go back to.",
                Panel::Closed,
            ));
        }
        if unpublished(view) {
            engine::discard_draft(c, id, actor, now_ms())?;
        }
        Ok(Change::Done(
            seal(&view["live"]["definition"]),
            Panel::Closed,
        ))
    })
    .await
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "nothing".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => {
            let s = other.to_string();
            s.chars().take(120).collect()
        }
    }
}

struct DiffLine {
    kind: &'static str,
    key: String,
    label: String,
    text: String,
    /// An added message's subject and first lines.
    detail: String,
}

fn added_step(n: &Value, key: &str, label: String, parts: &Parts) -> DiffLine {
    let message = matches!(
        n["type"].as_str(),
        Some("send_email" | "send_text" | "alert_team")
    );
    DiffLine {
        kind: "Added step",
        key: key.to_owned(),
        label,
        text: match message {
            true => step_label(n["type"].as_str().unwrap_or("")).into(),
            false => step_sentence(n, parts),
        },
        detail: if message {
            message_words(n, parts)
        } else {
            String::new()
        },
    }
}

fn position_labels(def: &Value) -> HashMap<String, usize> {
    position_map(&ordered_nodes(def))
}

fn step_position(positions: &HashMap<String, usize>, id: &str, prefix: &str) -> String {
    positions.get(id).map_or_else(
        || prefix.trim_end().to_owned(),
        |pos| format!("{prefix}{pos}"),
    )
}

fn diff_link_text(
    v: &Value,
    draft_positions: &HashMap<String, usize>,
    live_positions: &HashMap<String, usize>,
    draft_nodes: &Map<String, Value>,
    live_nodes: &Map<String, Value>,
) -> String {
    let Some(id) = v.as_str().filter(|id| !id.is_empty()) else {
        return "Stop here".into();
    };
    let position = draft_positions.get(id).or_else(|| live_positions.get(id));
    let kind = draft_nodes
        .get(id)
        .or_else(|| live_nodes.get(id))
        .map_or("", |node| node["type"].as_str().unwrap_or(""));
    position.map_or_else(
        || "a removed step".to_owned(),
        |pos| format!("Step {pos}: {}", step_label(kind)),
    )
}

fn diff_value_text(field: &str, v: &Value, node: &Value, parts: &Parts) -> String {
    // Before the rest, which would name a stage or a length of time that is not there.
    if v.is_null() && !matches!(field, "layout" | "ifOpen") {
        return value_text(v);
    }
    match field {
        "stageId" => stage_name(&parts.stages, v.as_i64().unwrap_or(0)),
        "pipelineId" => parts.pipeline_name(v.as_i64().unwrap_or(0)),
        "ifOpen" if v == "move" => "move it to this stage".into(),
        "ifOpen" => "make another".into(),
        "when" => "the conditions".into(),
        "for" | "reply" | "limit" => {
            let (value, unit) = duration_parts(v);
            plural(value, unit)
        }
        "event" => awaited_words(v, parts),
        "days" => days_words(v),
        "channel" if node["type"] == "opt_out" => channel_words(v).into(),
        "workflowId" => parts.workflow_name(&edit::shown_id(v)),
        "people" if alerts::chosen(node).is_empty() => "nobody".into(),
        "people" => alert_people(v, parts).join(", "),
        "toOwner" => if v == true { "yes" } else { "no" }.into(),
        "layout" => if v == "designed" { "designed" } else { "plain" }.into(),
        "headers" | "send" | "save" => row_words(field, v),
        "more" => {
            let set = v.as_array().into_iter().flatten().map(|row| {
                let name = parts.field_name(&txt(row, "field"));
                format!("{name} to {}", txt(row, "value"))
            });
            set.collect::<Vec<_>>().join(", ")
        }
        "valueCents" => v.as_i64().map_or_else(
            || value_text(v),
            |cents| format_money(cents, &edit::shown_currency(node)),
        ),
        "field" => v
            .as_str()
            .map_or_else(|| value_text(v), |key| parts.field_name(key)),
        "owner" | "fallback" => v
            .as_str()
            .map_or_else(|| value_text(v), |owner| owner_name(owner, parts)),
        _ => value_text(v),
    }
}

/// A web request's rows, in words. A header's value is never among them.
fn row_words(field: &str, v: &Value) -> String {
    let rows: Vec<String> = v
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| match field {
            "send" => format!("{}: {}", txt(row, "name"), txt(row, "value")),
            "save" => format!("{} from {}", txt(row, "name"), txt(row, "path")),
            _ => txt(row, "name"),
        })
        .collect();
    if rows.is_empty() {
        "nothing".into()
    } else {
        rows.join(", ")
    }
}

fn diff_field_label<'a>(field: &'a str, kind: &str) -> &'a str {
    match field {
        "next" if kind == "web_request" => "if it works",
        "next" if kind == "ai_reply" => "if it replies",
        "handoff" => "if it hands to you",
        "next" => "then",
        "failed" => "if it fails",
        "url" => "address",
        "more" => "the other fields",
        "send" => "fields sent",
        "save" => "values saved",
        "yes" => "if yes",
        "no" => "if no",
        "stageId" => "stage",
        "pipelineId" => "pipeline",
        "ifOpen" => "if they already have an open opportunity",
        "dueInDays" => "due in days",
        "when" => "conditions",
        "for" => "wait",
        "reply" => "wait for a reply, at most",
        "replied" => "if they reply",
        "event" => "waits for",
        "limit" => "at most",
        "happened" => "if it happens",
        "valueCents" => "value",
        "channel" if kind == "opt_out" => "out of",
        "channel" => "by",
        "people" => "who gets it",
        "toOwner" => "to the contact's owner",
        "until" => "time",
        "days" => "days",
        "windowEnd" => "or any time until",
        "workflowId" => "workflow",
        "fallback" => "if they have no owner",
        "owner" if matches!(kind, "add_task" | "create_deal") => "for",
        "body" if kind == "add_task" => "description",
        "tag" => "tag",
        "owner" => "owner",
        "subject" => "subject",
        "layout" => "look",
        "preview" => "preview text",
        "title" if kind == "create_deal" => "title",
        "title" => "task",
        "body" if kind == "add_note" => "note",
        "body" => "message",
        other => other,
    }
}

/// A definition's triggers in the words the editor uses.
fn trigger_words(def: &Value, parts: &Parts) -> String {
    let words: Vec<String> = def["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let line = trigger_line(t, parts);
            format!("{} ({line})", trigger_label(t))
        })
        .collect();
    if words.is_empty() {
        "nothing".into()
    } else {
        words.join(" or ")
    }
}

fn diff_lines(draft: &Value, live: Option<&Value>, parts: &Parts) -> Vec<DiffLine> {
    let draft_positions = position_labels(draft);
    let mut out = Vec::new();
    let Some(live) = live else {
        if draft["triggers"].as_array().is_some_and(|t| !t.is_empty()) {
            out.push(DiffLine {
                kind: "Starts on",
                key: String::new(),
                label: "Trigger".into(),
                text: trigger_words(draft, parts),
                detail: String::new(),
            });
        }
        for (id, _, _) in ordered_nodes(draft) {
            let label = step_position(&draft_positions, &id, "Step ");
            out.push(added_step(&draft["nodes"][&id], &id, label, parts));
        }
        return out;
    };
    let live_positions = position_labels(live);
    let draft_nodes = obj(&draft["nodes"]);
    let live_nodes = obj(&live["nodes"]);
    if draft["triggers"] != live["triggers"] {
        out.push(DiffLine {
            kind: "Changed trigger",
            key: String::new(),
            label: "Trigger".into(),
            text: format!(
                "Starts on {}, was {}",
                trigger_words(draft, parts),
                trigger_words(live, parts)
            ),
            detail: String::new(),
        });
    }
    let keys: BTreeSet<String> = live_nodes
        .keys()
        .chain(draft_nodes.keys())
        .cloned()
        .collect();
    for id in keys {
        match (live_nodes.get(&id), draft_nodes.get(&id)) {
            (None, Some(n)) => {
                let label = step_position(&draft_positions, &id, "Step ");
                out.push(added_step(n, &id, label, parts));
            }
            (Some(n), None) => out.push(DiffLine {
                kind: "Removed step",
                key: id.clone(),
                label: step_position(&live_positions, &id, "Was step "),
                text: step_sentence(n, parts),
                detail: String::new(),
            }),
            (Some(old), Some(new)) if old != new => {
                let mut changes = Vec::new();
                if old["type"] != new["type"] {
                    changes.push(format!(
                        "kind changed from {} to {}",
                        step_label(old["type"].as_str().unwrap_or("")),
                        step_label(new["type"].as_str().unwrap_or(""))
                    ));
                }
                let fields: BTreeSet<String> =
                    obj(old).keys().chain(obj(new).keys()).cloned().collect();
                for field in fields {
                    // Read through the node: a setting one side lacks is null, not a missing key.
                    let (was, now) = (&old[field.as_str()], &new[field.as_str()]);
                    if matches!(
                        field.as_str(),
                        "type"
                            | "next"
                            | "yes"
                            | "no"
                            | "replied"
                            | "happened"
                            | "failed"
                            | "handoff"
                    ) || was == now
                    {
                        continue;
                    }
                    // Same names with another value reads as no change, so it is said.
                    if field == "headers" && row_words("headers", was) == row_words("headers", now)
                    {
                        changes.push(format!(
                            "a new header value for {}",
                            row_words("headers", now)
                        ));
                        continue;
                    }
                    changes.push(format!(
                        "{} changed from {} to {}",
                        diff_field_label(&field, new["type"].as_str().unwrap_or("")),
                        diff_value_text(&field, was, old, parts),
                        diff_value_text(&field, now, new, parts)
                    ));
                }
                for key in [
                    "next", "yes", "no", "replied", "happened", "failed", "handoff",
                ] {
                    if old[key] != new[key] {
                        changes.push(format!(
                            "{} changed from {} to {}",
                            diff_field_label(key, new["type"].as_str().unwrap_or("")),
                            diff_link_text(
                                &old[key],
                                &draft_positions,
                                &live_positions,
                                &draft_nodes,
                                &live_nodes
                            ),
                            diff_link_text(
                                &new[key],
                                &draft_positions,
                                &live_positions,
                                &draft_nodes,
                                &live_nodes
                            )
                        ));
                    }
                }
                if changes.is_empty() {
                    changes.push("the step changed".into());
                }
                out.push(DiffLine {
                    kind: "Changed step",
                    key: id.clone(),
                    label: step_position(&draft_positions, &id, "Step "),
                    text: changes.join("; "),
                    detail: String::new(),
                });
            }
            _ => {}
        }
    }
    let old_order: Vec<String> = ordered_nodes(live)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    let new_order: Vec<String> = ordered_nodes(draft)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    if old_order == new_order && out.is_empty() {
        out.push(DiffLine {
            kind: "No changes",
            key: String::new(),
            label: String::new(),
            text: "The draft is the same as the live workflow".into(),
            detail: String::new(),
        });
    }
    out
}

fn links_in(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::String(s) => {
            for word in s.split_whitespace() {
                let clean = word
                    .trim_matches(|c| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\''));
                // Bare domains too ("evil.example/pay"), by the merge-field cleaning rule.
                let host = clean.split('/').next().unwrap_or("");
                if (clean.starts_with("https://")
                    || clean.starts_with("http://")
                    || clean.starts_with("www.")
                    || crate::send::dotted_host(host.trim_end_matches(['.', '!', '?', ':'])))
                    && clean.len() <= 500
                {
                    out.insert(clean.to_owned());
                }
            }
        }
        Value::Array(rows) => rows.iter().for_each(|v| links_in(v, out)),
        // An owner is a team member's address, which publishing checks, not a link anyone is sent.
        Value::Object(o) => o
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "owner" | "fallback"))
            .for_each(|(_, v)| links_in(v, out)),
        _ => {}
    }
}

/// Why a run ended, where that says more than its state. Reaching the end, by running out of
/// steps or through a Stop step, is just "Finished".
fn end_reason(run: &Value) -> Option<&str> {
    run["endReason"]
        .as_str()
        .filter(|r| !matches!(*r, "" | "finished" | "stopped by a step"))
}

fn admin_page(me: &Person) -> Option<Response> {
    (me.role != crate::auth::Role::Admin).then(|| {
        bare(
            StatusCode::FORBIDDEN,
            "Only an admin can publish, pause or delete workflows, or turn them on and off.",
        )
    })
}

/// The contact's own details a web request sends, in words: an owner reads this, not `{email}`.
fn shared_fields(n: &Value) -> Vec<&'static str> {
    let mut texts = vec![txt(n, "url")];
    texts.extend(
        n["send"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| txt(f, "value")),
    );
    [
        ("first_name", "first name"),
        ("last_name", "last name"),
        ("company", "company"),
        ("email", "email"),
        ("phone", "phone"),
    ]
    .into_iter()
    .filter(|(name, _)| texts.iter().any(|t| t.contains(&format!("{{{name}}}"))))
    .map(|(_, words)| words)
    .collect()
}

/// Every place the draft sends customer data, whoever wrote it, and what publishing can't do.
fn web_requests_section(draft: &Value) -> Markup {
    let steps: Vec<(usize, &Value)> = ordered_nodes(draft)
        .iter()
        .enumerate()
        .filter_map(|(i, (id, _, _))| {
            let n = draft["nodes"].get(id)?;
            (n["type"] == "web_request").then_some((i + 1, n))
        })
        .collect();
    html! {
        @if !steps.is_empty() {
            section.builder-section {
                h2.t-section { "Web requests in this draft" }
                ul.plain-list {
                    @for (number, n) in steps {
                        li {
                            p { "Step " (number) ": " (txt(n, "method")) " " (txt(n, "url")) }
                            @let shared = shared_fields(n);
                            @if !shared.is_empty() { p { "Sends each person's " (shared.join(", ")) " to " (webstep::host(n).unwrap_or_default()) "." } }
                            @for (key, label) in [("headers", "Headers"), ("send", "Sends"), ("save", "Saves")] {
                                @if n[key].as_array().is_some_and(|rows| !rows.is_empty()) {
                                    p.t-meta { (label) ": " (row_words(key, &n[key])) }
                                }
                            }
                        }
                    }
                }
                p { "A web request is not a message. HighWest can't apply opt outs, consent or approval to what the other service does, and enrollments started by a form, a webhook or an agent make it without anyone approving." }
            }
        }
    }
}

/// Every "AI reply" step in the draft, with its goal, and when one sends with nobody reading.
fn ai_replies_section(draft: &Value) -> Markup {
    let steps: Vec<(usize, &Value)> = ordered_nodes(draft)
        .iter()
        .enumerate()
        .filter_map(|(i, (id, _, _))| {
            let n = draft["nodes"].get(id)?;
            (n["type"] == "ai_reply").then_some((i + 1, n))
        })
        .collect();
    html! {
        @if !steps.is_empty() {
            section.builder-section {
                h2.t-section { "AI replies in this draft" }
                ul.plain-list {
                    @for (number, n) in steps {
                        li { p { "Step " (number) ": " @if txt(n, "goal").is_empty() { "no goal" } @else { "goal \u{201c}" (txt(n, "goal")) "\u{201d}" } } }
                    }
                }
                p { "Each reply waits as a draft unless auto-reply is on and its rules allow it. In enrollments started or moved on by a form, a webhook, a booking page, a key or an agent, it always waits." }
            }
        }
    }
}

/// Every "Alert the team" step in the draft: who it tells, how, and what holds it back.
fn alerts_section(draft: &Value, parts: &Parts) -> Markup {
    let steps: Vec<(usize, &Value)> = ordered_nodes(draft)
        .iter()
        .enumerate()
        .filter_map(|(i, (id, _, _))| {
            let n = draft["nodes"].get(id)?;
            (n["type"] == "alert_team").then_some((i + 1, n))
        })
        .collect();
    let (hour, _) = alerts::PER_PERSON;
    let ((outside, _), (agents, _)) = (alerts::FROM_OUTSIDE, alerts::FROM_AGENTS);
    html! {
        @if !steps.is_empty() {
            section.builder-section {
                h2.t-section { "Team alerts in this draft" }
                ul.plain-list {
                    @for (number, n) in steps {
                        @let who = alerted(n, parts);
                        li { p { "Step " (number) ": " @if who.is_empty() { "nobody yet" } @else { (who) } } }
                    }
                }
                p { "Alerts go only to your own people, by themselves and at any hour, whoever or whatever starts the workflow. They don't count toward the limits on messages to customers." }
                p.t-meta { "One person gets at most " (hour) " an hour by email and " (hour) " by text: at most " (outside) " of them set off by forms, webhooks, visitors and your own keys, and " (agents) " by agents and connected apps. More are dropped, and the enrollment and Today say so." }
            }
        }
    }
}

/// What turning a workflow on lets happen, where one of its steps sends.
fn sends_itself(def: &Value) -> Markup {
    let sends = def["nodes"].as_object().is_some_and(|nodes| {
        nodes
            .values()
            .any(|n| n["type"] == "send_email" || n["type"] == "send_text")
    });
    html! {
        @if sends { p { "Once this workflow is on, its messages send by themselves, except those an agent or a key causes." } }
    }
}

/// Who stops partway, and what happens to those already in it.
fn who_leaves(id: i64, parts: &Parts) -> Markup {
    let view = &parts.view;
    // As the engine reads them: unsaid, a reply stops it and a booking doesn't.
    let on_reply = view["settings"]["stopOnReply"] != false;
    let what = match (on_reply, view["settings"]["stopOnBooking"] == true) {
        (true, true) => Some("replies or books"),
        (true, false) => Some("replies"),
        (false, true) => Some("books"),
        (false, false) => None,
    };
    let waits = view["draft"]["nodes"]
        .as_object()
        .is_some_and(|nodes| nodes.values().any(|n| !n["reply"].is_null()));
    html! {
        @if let Some(what) = what {
            p {
                "It stops for anyone who " (what)
                @if waits && on_reply { ", except a reply that a step is waiting for" }
                ". " a href=(format!("/workflows/{id}?panel=settings")) { "Change this" }
            }
        }
        @if view["live"].is_object() && parts.partway > 0 {
            p {
                @if parts.partway == 1 { "1 person is partway through and finishes" }
                @else { (parts.partway) " people are partway through and finish" }
                " on the version they started."
            }
        }
    }
}

fn publish_page_markup(id: i64, parts: &Parts, me: &Person) -> Markup {
    let (view, staff) = (&parts.view, &parts.staff);
    let draft = &view["draft"];
    let live = view["live"]["definition"]
        .as_object()
        .map(|_| &view["live"]["definition"]);
    let lines = diff_lines(draft, live, parts);
    let problem_map = problems(view);
    let positions = position_labels(draft);
    // The trigger first, then the steps in the order they read.
    let mut listed: Vec<_> = problem_map
        .iter()
        .map(|(node, messages)| {
            let at = positions.get(node).copied().unwrap_or(0);
            let (name, to) = match (node.as_str(), at) {
                ("trigger", _) => ("Trigger".to_owned(), "?trigger=0".to_owned()),
                (_, 0) => ("Workflow".to_owned(), String::new()),
                (step, at) => {
                    let kind = step_label(draft["nodes"][step]["type"].as_str().unwrap_or(""));
                    (
                        format!("Step {at}, {kind}"),
                        format!("?step={}", url_encode(step)),
                    )
                }
            };
            (at, name, format!("/workflows/{id}{to}"), messages)
        })
        .collect();
    listed.sort();
    let changed = changed_by(view, me, staff);
    // Every link in the draft, whoever last saved it: a person's save must not hide a link an
    // agent wrote earlier.
    let mut links = BTreeSet::new();
    links_in(draft, &mut links);
    html! {
        div.workflow-top {
            div.workflow-title {
                h1.t-page { "Review and publish" }
                // A phone shows no breadcrumb, so the page says whose changes these are.
                span.t-meta { (txt(view, "name")) }
                @if !changed.is_empty() { span.t-meta { "Changed by " (changed) } }
            }
        }
        (tabs(id, "publish", At::default()))
        (moved_notice(parts, true))
        @if !problem_map.is_empty() {
            div.notice.notice-bad {
                div {
                    p { "This draft can't be published yet." }
                    @for (_, name, to, messages) in listed {
                        @for message in messages {
                            p { a href=(to) { (name) } ": " (problem_words(message, true)) }
                        }
                    }
                }
            }
        }
        @for (node, _, _) in ordered_nodes(draft) {
            @for words in unfilled(&draft["nodes"][&node], parts) {
                p.notice {
                    span { "Step " (positions.get(&node).copied().unwrap_or(0)) ": " (problem_words(words, true)) }
                }
            }
        }
        h2.t-section { "What changes" }
        div.diff-list {
            @for line in &lines {
                div.diff-row {
                    span.diff-kind { (line.kind) }
                    div.diff-main {
                        span.diff-node { (line.label) }
                        span.diff-text { (sentence_case(&line.text)) }
                        @if !line.detail.is_empty() { span.diff-detail { (line.detail) } }
                        @for message in problem_map.get(&line.key).into_iter().flatten().filter(|_| !line.key.is_empty()) {
                            div.step-problem role="alert" { (publish_problem(id, &line.key, message)) }
                        }
                    }
                }
            }
        }
        (sends_itself(draft))
        (who_leaves(id, parts))
        @if flowhook::trigger(draft).is_some() {
            section.builder-section {
                h2.t-section { "Webhook" }
                p { "Anyone with the webhook's address can start this workflow." }
            }
        }
        (web_requests_section(draft))
        (ai_replies_section(draft))
        (alerts_section(draft, parts))
        @if !links.is_empty() {
            section.builder-section {
                h2.t-section { "Links in this draft" }
                ul.plain-list {
                    @for link in links.iter().take(20) { li { (link) } }
                }
            }
        }
        div.diff-actions {
            form method="post" action=(format!("/workflows/{id}/publish")) {
                input type="hidden" name="seen" value=(seal(draft));
                button.btn.btn-primary type="submit" disabled[!problem_map.is_empty()] { "Publish" }
            }
            a.btn href=(format!("/workflows/{id}")) { "Back" }
        }
    }
}

pub async fn publish_diff_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = admin_page(&me) {
        return no;
    }
    let Some(parts) = workflow_parts(&s, id).await else {
        return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
    };
    let view = &parts.view;
    let body = html! { main.page.builder-page { (publish_page_markup(id, &parts, &me)) } };
    shell(
        &me,
        theme_of(&h),
        &format!("/workflows/{id}/publish"),
        "Review and publish",
        &[
            ("Automation", "/workflows"),
            (&txt(view, "name"), &format!("/workflows/{id}")),
            ("Publish", ""),
        ],
        body,
    )
    .into_response()
}

pub async fn publish_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    if let Some(no) = admin_page(&me) {
        return no;
    }
    let actor = format!("person:{}", me.email);
    let seen = form.get("seen").cloned().unwrap_or_default();
    // One call on the database thread, so nothing can change the draft between the check and the publish.
    let result =
        s.db.call(move |c| {
            let Some(view) = engine::view(c, id)? else {
                return Ok(None);
            };
            if seal(&view["draft"]) != seen {
                return Ok(Some(Err(())));
            }
            engine::publish(c, id, &actor, now_ms()).map(|p| Some(Ok(p)))
        })
        .await;
    let changed = matches!(result, Ok(Some(Err(()))));
    match result {
        Ok(Some(Ok(engine::Published::Yes(_)))) => {
            Redirect::to(&format!("/workflows/{id}?published=1")).into_response()
        }
        Ok(Some(Err(()) | Ok(engine::Published::Invalid(_)))) => {
            let Some(parts) = workflow_parts(&s, id).await else {
                return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
            };
            let view = &parts.view;
            let body = html! { main.page.builder-page {
                @if changed { p.notice.notice-bad role="alert" { "This draft changed. Check what changes again." } }
                (publish_page_markup(id, &parts, &me))
            } };
            (
                if changed {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::UNPROCESSABLE_ENTITY
                },
                shell(
                    &me,
                    theme_of(&h),
                    &format!("/workflows/{id}/publish"),
                    "Review and publish",
                    &[
                        ("Automation", "/workflows"),
                        (&txt(view, "name"), &format!("/workflows/{id}")),
                        ("Publish", ""),
                    ],
                    body,
                ),
            )
                .into_response()
        }
        Ok(None | Some(Ok(engine::Published::Missing))) => {
            bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
        }
        Err(_) => oops(),
    }
}

pub async fn workflow_switch(
    State(s): S,
    Extension(me): Extension<Person>,
    Path((id, on)): Path<(i64, String)>,
    Query(q): Query<PageQuery>,
    Form(form): Form<edit::Fields>,
) -> Response {
    if let Some(no) = admin_page(&me) {
        return no;
    }
    if !matches!(on.as_str(), "on" | "off" | "pause" | "resume") {
        return bare(StatusCode::NOT_FOUND, "This page doesn't exist.");
    }
    let actor = format!("person:{}", me.email);
    let confirmed = form.get("confirm").is_some_and(|v| v == "yes");
    let at = At::of(&q);
    // One call, so nobody can join between the count and the switch.
    let result =
        s.db.call(move |c| {
            let now = now_ms();
            match on.as_str() {
                "pause" | "resume" => engine::pause(c, id, on == "pause", &actor, now),
                "off" if !confirmed && engine::partway(c, id)? > 0 => return Ok(None),
                _ => engine::switch(c, id, on == "on", &actor, now),
            }
            .map(Some)
        })
        .await;
    match result {
        // People are partway through: ask first, change nothing.
        Ok(None) => Redirect::to(&at.page(id, &Panel::Off)).into_response(),
        Ok(Some(engine::Switched::Yes)) => {
            Redirect::to(&at.page(id, &Panel::Closed)).into_response()
        }
        Ok(Some(engine::Switched::NotPublished)) => {
            bare(StatusCode::UNPROCESSABLE_ENTITY, "Publish it first.")
        }
        Ok(Some(engine::Switched::NotOn)) => bare(StatusCode::CONFLICT, crate::web::NOT_ON),
        Ok(Some(engine::Switched::Missing)) => {
            bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
        }
        Err(_) => oops(),
    }
}

pub async fn save_settings_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    // Re-entry changes how the live workflow behaves without a publish, so it is an admin's call.
    if let Some(no) = admin_page(&me) {
        return no;
    }
    let reentry = form.get("reentry").is_some_and(|v| v == "true");
    let on = |key: &str| form.get(key).is_some_and(|v| v == "true");
    let stops = ["stopOnReply", "stopOnBooking"].map(|key| (key, on(key)));
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| {
            let now = now_ms();
            for (key, on) in stops {
                engine::set_switch(c, id, key, on, &actor, now)?;
            }
            engine::set_switch(c, id, "reentry", reentry, &actor, now)
        })
        .await
    {
        Ok(engine::SettingSaved::Yes) if h.contains_key("x-hw-auto") => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(engine::SettingSaved::Yes) => Redirect::to(&format!("/workflows/{id}")).into_response(),
        Ok(engine::SettingSaved::Missing) => {
            bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
        }
        Err(_) => oops(),
    }
}

#[derive(Deserialize, Default)]
pub struct RunsQuery {
    state: Option<String>,
    before: Option<i64>,
}

pub async fn run_history_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<RunsQuery>,
) -> Response {
    let state = q
        .state
        .as_deref()
        .filter(|v| matches!(*v, "waiting" | "done" | "stopped" | "refused" | "trouble"))
        .map(str::to_owned);
    let before = q.before;
    let state_for_query = state.clone();
    let result =
        s.db.call(move |c| {
            let Some(view) = engine::view(c, id)? else {
                return Ok(None);
            };
            let page = engine::runs_screen(c, id, state_for_query.as_deref(), before)?;
            let time_zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
            let staff = db::names_list(c)?;
            let more = engine::daily_waits(c, id, now_ms())?;
            Ok(Some((view, page, time_zone, staff, more)))
        })
        .await;
    let Ok(Some((view, page, time_zone, staff, more))) = result else {
        return if matches!(result, Ok(None)) {
            bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
        } else {
            oops()
        };
    };
    let rows = page
        .as_ref()
        .and_then(|p| p["runs"].as_array())
        .cloned()
        .unwrap_or_default();
    let next = page.as_ref().and_then(|p| p["next"].as_i64());
    let state_now = state.as_deref().unwrap_or("");
    let body = html! {
        main.page {
            div.page-head {
                h1.t-page { (txt(&view, "name")) }
            }
            (tabs(id, "runs", At::default()))
            div.toolbar { (run_filter(id, state_now)) }
            @if more { p.t-meta { "The daily start has more people to reach. They start as places free up." } }
            @if rows.is_empty() {
                div.state {
                    h2.t-section { "No enrollments" }
                    @if state_now.is_empty() { p.t-meta { "Each time someone goes into this workflow, it shows here." } }
                }
            } @else {
                div.rows.run-rows {
                    @for run in &rows {
                        a.row.run-row href=(format!("/runs/{}", run["id"])) {
                            div.row-main {
                                span.row-title { span { (workflow_name(run)) } }
                                span.row-sub {
                                    (start_text(run, &staff))
                                    " · " (time::moment_label(run["startedAt"].as_i64().unwrap_or(0), &time_zone))
                                }
                                @if let Some(reason) = end_reason(run) {
                                    span.row-sub.run-reason { (end_reason_text(reason, &staff)) }
                                }
                                @match run["notSent"].as_i64().unwrap_or(0) {
                                    0 => {}
                                    n => span.row-sub.run-reason { (plural(n, "message")) " not sent" }
                                }
                            }
                            span class=(format!("state-chip state-{}", txt(run, "state"))) { (state_word(&txt(run, "state"))) }
                        }
                    }
                }
                @if let Some(next) = next {
                    @let state_part = if state_now.is_empty() { String::new() } else { format!("&state={state_now}") };
                    div.pager { a.btn href=(format!("/workflows/{id}/runs?before={next}{state_part}")) { "Next page" } }
                }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &format!("/workflows/{id}/runs"),
        "Enrollment history",
        &[
            ("Automation", "/workflows"),
            (&txt(&view, "name"), &format!("/workflows/{id}")),
            ("Enrollment history", ""),
        ],
        body,
    )
    .into_response()
}

fn end_reason_text(reason: &str, staff: &[StaffRow]) -> String {
    if let Some(actor) = reason.strip_prefix("stopped by ") {
        return format!("Stopped by {}", change_actor_label(actor, staff));
    }
    sentence_case(reason)
}

// ---- A past run -------------------------------------------------------

/// How long something took, in words short enough for a box.
fn lasted(ms: i64) -> String {
    let (minutes, hours, days) = (ms / 60_000, ms / 3_600_000, ms / 86_400_000);
    let and = |first: String, rest: i64, unit: &str| match rest {
        0 => first,
        _ => format!("{first} {}", plural(rest, unit)),
    };
    if ms < 1_000 {
        "under a second".into()
    } else if minutes == 0 {
        plural(ms / 1_000, "second")
    } else if hours == 0 {
        plural(minutes, "minute")
    } else if hours < 10 {
        and(plural(hours, "hour"), minutes % 60, "minute")
    } else if hours < 48 {
        plural(hours, "hour")
    } else {
        and(plural(days, "day"), hours % 24, "hour")
    }
}

/// What a past run shows for one step of the version it ran on.
#[derive(Default)]
struct Past {
    /// The box's colour class.
    mark: &'static str,
    /// The line the run left it by.
    followed: Option<&'static str>,
    /// What happened, for the box; None keeps the step's own sentence.
    short: Option<String>,
    long: String,
    /// How long it took, or has been waiting.
    took: String,
    late: Option<String>,
    started: Option<i64>,
    /// The state chip beside it in the list.
    chip: String,
    /// What a web request saved from the answer.
    values: Vec<(String, String)>,
    /// Who an alert told, its subject and its words.
    alert: Value,
}

/// A step's recorded result in the words of the pages: what is stored, and read by other
/// programs, keeps "deal".
fn people_say(result: &str) -> String {
    result.replace("open deal", "open opportunity")
}

/// What became of the message a send step made: the run only records that it was queued.
fn message_fate(m: &Value, zone: &str) -> (&'static str, String, String) {
    let say = |mark, short: &str, long: &str| (mark, short.to_owned(), long.to_owned());
    match m["state"].as_str().unwrap_or("") {
        "sent" | "delivered" => {
            let when = m["sentAt"].as_i64().map_or(String::new(), |at| {
                format!(" {}", time::moment_label(at, zone))
            });
            say("would", "Sent", &format!("Sent{when}."))
        }
        "queued" | "sending" => say("waits", "Not sent yet", "Not sent yet."),
        "waiting" | "unconfirmed" => say(
            "waits",
            "Waits on the Dashboard",
            "Waits for a person on the Dashboard.",
        ),
        "failed" => {
            let why = send::reason(&txt(m, "channel"), &txt(m, "error"));
            let said = format!("Not sent: {why}");
            say("fails", &said, &format!("{said}."))
        }
        _ => say("skipped", "Not sent", "It was not sent."),
    }
}

/// What happened at the step `node`, from the run's record of it, if it has one.
fn past_step(run: &Value, node: &str, n: &Value, parts: &Parts, zone: &str, now: i64) -> Past {
    let active = matches!(run["state"].as_str(), Some("running" | "waiting"));
    let here = run["node"] == node;
    let row = run["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["node"] == node);
    let Some(row) = row else {
        let (mark, short, long) = match run["state"].as_str() {
            Some("running") if here => ("waits", Some("Up next"), "This step runs next."),
            Some("failed") if here => (
                "fails",
                Some("Needs attention"),
                "The enrollment needs attention at this step.",
            ),
            _ => ("unreached", None, "Not reached."),
        };
        return Past {
            mark,
            short: short.map(str::to_owned),
            long: long.into(),
            chip: txt(run, "state"),
            ..Default::default()
        };
    };
    let kind = n["type"].as_str().unwrap_or("");
    let (state, result) = (txt(row, "state"), txt(row, "result"));
    let started = row["startedAt"].as_i64().unwrap_or(0);
    // Steps recorded before `took` was kept are read from how they ended.
    let followed = row["took"]
        .as_str()
        .and_then(|took| edit::outputs(n).iter().copied().find(|key| *key == took))
        .or_else(|| engine::followed(kind, &state, &result));
    let mut past = Past {
        followed,
        started: Some(started),
        // A step that failed after its retries is recorded only at the end: no time to tell.
        took: row["endedAt"]
            .as_i64()
            .filter(|ended| state != "failed" || *ended > started)
            .map_or(String::new(), |ended| {
                format!("Took {}", lasted(ended - started))
            }),
        late: row["lateMs"]
            .as_i64()
            .filter(|ms| *ms >= 60_000)
            .map(|ms| format!("Ran {} late", lasted(ms))),
        chip: state.clone(),
        values: row["values"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, v)| (name.clone(), v.as_str().unwrap_or("").to_owned()))
            .collect(),
        alert: run["alerts"][node].clone(),
        ..Default::default()
    };
    let said = |mark, short: String| {
        let long = format!("{short}.");
        (mark, short, long)
    };
    let (mark, short, long) = match state.as_str() {
        "waiting" if !(active && here) => {
            let ended = run["endedAt"].as_i64().unwrap_or(now);
            past.took = format!("Waited {}", lasted(ended - started));
            past.chip = "stopped".into();
            (
                "skipped",
                "Stopped while waiting".into(),
                "The enrollment ended while this step was waiting.".into(),
            )
        }
        "waiting" if kind == "ai_reply" => {
            past.took = format!("Waiting {}", lasted(now - started));
            said("waits", "Waiting for the Cx Agent".into())
        }
        "waiting" if kind == "web_request" && run["waitingFor"] != "person" => {
            past.took = format!("Waiting {}", lasted(now - started));
            match row["nextTry"].as_i64() {
                Some(at) => (
                    "waits",
                    format!("Next try {}", time::short_moment_label(at, zone)),
                    format!(
                        "It didn't get through. The next try is {}.",
                        time::moment_label(at, zone)
                    ),
                ),
                None => said("waits", "Waiting for the other service".into()),
            }
        }
        "waiting" => {
            past.took = format!("Waiting {}", lasted(now - started));
            let due = run["dueAt"].as_i64();
            match (run["waitingFor"].as_str(), due) {
                (Some("person"), _) => (
                    "waits",
                    "Waits on the Dashboard".into(),
                    "Waits for a person on the Dashboard.".into(),
                ),
                (waiting, Some(due)) => {
                    let what = if waiting == Some("reply") {
                        "Waiting for a reply"
                    } else if !n["event"].is_null() {
                        "Waiting for it to happen"
                    } else {
                        "Waiting"
                    };
                    (
                        "waits",
                        format!("Until {}", time::short_moment_label(due, zone)),
                        format!("{what} until {}.", time::moment_label(due, zone)),
                    )
                }
                _ => said("waits", "Waiting".into()),
            }
        }
        "failed" => said("fails", format!("Failed: {result}")),
        "skipped" => said("skipped", format!("Skipped: {result}")),
        _ if row["message"].is_object() => message_fate(&row["message"], zone),
        _ => match kind {
            "wait" if result == engine::REPLIED => said("would", engine::REPLIED.into()),
            "wait" if result == engine::HAPPENED || result == engine::HAD_TAG => {
                said("would", result.clone())
            }
            "wait" if edit::outputs(n).len() > 1 => said("would", "Time ran out".into()),
            "wait" => said("would", "Waited".into()),
            "if" => {
                let way = if result == "yes" { "Yes" } else { "No" };
                (
                    "would",
                    format!("Took {way}"),
                    format!(
                        "Took the {way} path. It checked whether {}.",
                        all_conditions(n, parts)
                    ),
                )
            }
            "stop" => said("would", "Stopped the enrollment".into()),
            "add_tag" => said("would", "Added the tag".into()),
            "remove_tag" => said("would", "Removed the tag".into()),
            "add_task" => said("would", "Added the task".into()),
            "add_note" => said("would", "Added a note".into()),
            "move_deal" => said("would", "Moved the opportunity".into()),
            "assign_owner" => said("would", "Assigned the owner".into()),
            "update_field" if !result.is_empty() => (
                "would",
                "Updated some of the fields".into(),
                format!("Updated some of the fields. {result}."),
            ),
            "update_field" => said(
                "would",
                match engine::field_rows(n).count() {
                    1 => "Updated the field".into(),
                    _ => "Updated the fields".into(),
                },
            ),
            "create_deal" if result == engine::MOVED => {
                let stage = stage_name(&parts.stages, n["stageId"].as_i64().unwrap_or(0));
                said("would", format!("{result} to {stage}"))
            }
            "create_deal" => said("would", "Created the opportunity".into()),
            "opt_out" => said("would", "Opted them out".into()),
            "stop_workflow" => said("would", "Stopped the workflow".into()),
            "start_workflow" => said("would", "Started the workflow".into()),
            _ if result.is_empty() => said("would", "Done".into()),
            _ => said("would", result.clone()),
        },
    };
    // A step that made a message is not "Finished" while the message is still to go.
    if row["message"].is_object() {
        past.chip = match mark {
            "waits" => "waiting".into(),
            "fails" => "failed".into(),
            _ => past.chip,
        };
    }
    Past {
        mark,
        short: Some(people_say(&short)),
        long: people_say(&long),
        ..past
    }
}

/// Values a web request saved, as the plain text they are.
fn saved_values(values: &[(String, String)]) -> Markup {
    html! {
        @for (name, value) in values {
            span.t-meta.web-note { "Saved " (name) ": " (value) }
        }
    }
}

/// What an alert said, as the plain text it was sent as.
fn alert_said(alert: &Value) -> Markup {
    let subject = txt(alert, "subject");
    html! {
        @if alert.is_object() {
            p.t-meta { "To " (txt(alert, "to")) }
            @if !subject.is_empty() { p.test-subject { (subject) } }
            p.msg-body { (txt(alert, "body")) }
        }
    }
}

/// The run as a list, in the order its steps ran: the phone's view, and the screen reader's.
fn run_list(run: &Value, f: &Flow, past: &[Past], zone: &str) -> Markup {
    let ran = run["steps"].as_array().into_iter().flatten();
    // The step a run stands on without a record of it is listed too, as the canvas marks it.
    let stands = Some(txt(run, "node")).filter(|node| {
        f.positions.get(node).is_some_and(|n| {
            let p = &past[n - 1];
            p.started.is_none() && p.mark != "unreached"
        })
    });
    let mut listed = ran.map(|row| txt(row, "node")).chain(stands).peekable();
    html! {
        div.flow-list.step-flow.run-steps {
            @if listed.peek().is_none() { p.t-meta { "This enrollment didn't reach a step." } }
            @for node in listed {
                @if let Some(&number) = f.positions.get(&node) {
                    @let p = &past[number - 1];
                    div.step-card.run-step {
                        div.step-head {
                            span.step-kind { (number) "  " (step_label(f.nodes[&node]["type"].as_str().unwrap_or(""))) }
                            span class=(format!("state-chip state-{}", p.chip)) { (state_word(&p.chip)) }
                        }
                        div.run-step-detail {
                            @if let Some(at) = p.started { span.t-meta { (time::moment_label(at, zone)) } }
                            @if !p.took.is_empty() { span.t-meta { (p.took) } }
                            @if let Some(late) = &p.late { span.t-meta { (late) } }
                            span class=(if p.mark == "fails" { "run-reason" } else { "t-meta" }) { (p.long) }
                            (saved_values(&p.values))
                            (alert_said(&p.alert))
                        }
                    }
                }
            }
        }
    }
}

pub async fn run_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Response {
    // Every read is by key, so a long history costs this page nothing.
    let (run, parts, zone, no_retry) = match s
        .db
        .call(move |c| {
            let Some(run) = engine::run_screen(c, id)? else {
                return Ok(None);
            };
            let parts = names(c)?;
            let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
            let no_retry = engine::retry_refused(c, id)?;
            Ok(Some((run, parts, zone, no_retry)))
        })
        .await
    {
        Ok(Some(read)) => read,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => return oops(),
    };
    // The version the run is pinned to, never the draft: it is what this run followed.
    let definition: Value =
        serde_json::from_str(run["definition"].as_str().unwrap_or("{}")).unwrap_or(Value::Null);
    let workflow_id = run["workflowId"].as_i64().unwrap_or(0);
    let state = txt(&run, "state");
    // A finished run can still have a message to go, held for sending hours or a limit.
    let unsent = run["steps"]
        .as_array()
        .is_some_and(|steps| steps.iter().any(|s| s["message"]["state"] == "queued"));
    let can_stop =
        me.role.can_write() && (matches!(state.as_str(), "running" | "waiting") || unsent);
    let failed = me.role.can_write() && state == "failed";
    let started = run["startedAt"].as_i64().unwrap_or(0);
    let at = At::of(&q);
    let panel = Panel::of(&q);
    let page = |at: At, panel: &Panel| at.url(format!("/runs/{id}"), &panel.query());

    let mut f = flow(
        workflow_id,
        &parts,
        &definition,
        &HashMap::new(),
        &panel,
        at,
    );
    let kind = txt(&run, "eventType");
    let data = serde_json::from_str(&txt(&run, "eventData")).unwrap_or(Value::Null);
    let trigger = engine::started_by(&definition, workflow_id, &kind, &data);
    start_colouring(&mut f, trigger);
    for (n, card) in f.triggers.iter_mut().enumerate() {
        card.link.href = page(at, &Panel::Trigger(n));
        card.link.label = format!("Trigger, {}, {}", card.name, card.line);
        if trigger == Some(n) {
            card.link.label.push_str(". The enrollment started here.");
            // A start that was refused went no further.
            if state == "refused" {
                card.took = None;
            }
        }
    }
    let now = now_ms();
    let past: Vec<Past> = f
        .ordered
        .iter()
        .map(|(node, _, _)| past_step(&run, node, &f.nodes[node], &parts, &zone, now))
        .collect();
    let sentences: Vec<String> = f.steps.iter().map(|card| card.line.clone()).collect();
    for (i, (card, p)) in f.steps.iter_mut().zip(&past).enumerate() {
        card.link.href = page(at, &step_panel(&f.ordered[i].0));
        let short = p.short.clone().unwrap_or_else(|| card.line.clone());
        paint(card, i + 1, p.mark, p.followed, short, &p.long);
        card.foot = p.took.clone();
        card.badge = match p.mark {
            "would" => Some("done"),
            "waits" => Some("waiting"),
            _ => None,
        };
    }

    let close = page(at, &Panel::Closed);
    // A deleted workflow has no page to go to.
    let workflow_href = match run["workflowGone"] == true {
        true => "/workflows".to_owned(),
        false => format!("/workflows/{workflow_id}"),
    };
    let side = match &panel {
        Panel::Step { id: node, .. } => f.positions.get(node).map(|&number| {
            let p = &past[number - 1];
            let title = format!(
                "{number}  {}",
                step_label(f.nodes[node]["type"].as_str().unwrap_or(""))
            );
            panel_frame(
                &title,
                &close,
                false,
                html! {
                    p { (sentences[number - 1]) }
                    @if p.mark == "fails" { div.step-problem role="alert" { (p.long) } } @else { p { (p.long) } }
                    @if let Some(at) = p.started { p.t-meta { "Started " (time::moment_label(at, &zone)) } }
                    @if !p.took.is_empty() { p.t-meta { (p.took) } }
                    @if let Some(late) = &p.late { p.t-meta { (late) } }
                    @for (name, value) in &p.values { p.t-meta.web-note { "Saved " (name) ": " (value) } }
                    (alert_said(&p.alert))
                },
            )
        }),
        Panel::Trigger(n) => definition["triggers"].get(*n).map(|t| {
            panel_frame(
                "Trigger",
                &close,
                false,
                html! {
                    p { (trigger_label(t)) ": " (trigger_line(t, &parts)) }
                    @if trigger == Some(*n) {
                        @let by = start_text(&run, &parts.staff);
                        // By hand, the trigger's own name has already said it.
                        @if by != trigger_label(t) { p { (by) } }
                        p.t-meta { "Started " (time::moment_label(started, &zone)) }
                        @for (name, value) in data["values"].as_object().into_iter().flatten() {
                            p.t-meta.web-note { "Saved " (name) ": " (value.as_str().unwrap_or("")) }
                        }
                    } @else {
                        p { "The enrollment did not start here." }
                    }
                },
            )
        }),
        _ => None,
    };

    let body = html! {
        main class=(format!("page flow-page run-page view-{}", at.view.unwrap_or("auto"))) {
            link rel="stylesheet" href=(assets::url("canvas.css"));
            script src=(assets::url("canvas.js")) defer {}
            div.page-head {
                h1.t-page { (workflow_name(&run)) }
                @if can_stop {
                    form method="post" action=(format!("/runs/{id}/stop")) {
                        button.btn type="submit" { "Stop enrollment" }
                    }
                }
                @if failed && no_retry.is_none() {
                    form method="post" action=(format!("/runs/{id}/retry")) {
                        button.btn type="submit" { "Try again" }
                    }
                }
            }
            div.run-summary {
                span class=(format!("state-chip state-{state}")) { (state_word(&state)) }
                span.t-meta { (start_text(&run, &parts.staff)) }
                span.t-meta { "Started " (time::moment_label(started, &zone)) }
                span.t-meta { "Version " (run["version"]) }
                @if let Some(reason) = end_reason(&run) {
                    span.run-reason { (end_reason_text(reason, &parts.staff)) }
                }
                @if let Some(why) = no_retry.filter(|_| failed) {
                    span.t-meta { "Can't try again. " (why) }
                }
                @if run["workflowPaused"] == true && matches!(state.as_str(), "running" | "waiting") {
                    span.t-meta { "Its workflow is paused" }
                } @else if state == "waiting" {
                    @if let Some(due) = run["dueAt"].as_i64() {
                        span.t-meta { "Next at " (time::moment_label(due, &zone)) }
                    }
                }
            }
            div class=(if side.is_some() { "flow-body has-panel" } else { "flow-body" }) {
                div.flow-main {
                    (view_tools(|at| page(at, &panel), at))
                    div.flow {
                        div.canvas data-canvas="" {
                            (drawing(workflow_id, definition["start"].as_str(), &f, &panel, at, false, None))
                        }
                        (run_list(&run, &f, &past, &zone))
                    }
                }
                @if let Some(side) = side { (side) }
            }
            @if run["workflowGone"] != true {
                div.pager { a.btn href=(format!("/workflows/{workflow_id}/runs")) { "All enrollments" } }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &format!("/runs/{id}"),
        &workflow_name(&run),
        &[
            ("Automation", "/workflows"),
            (&txt(&run, "workflowName"), &workflow_href),
            ("Enrollment", ""),
        ],
        body,
    )
    .into_response()
}

pub async fn stop_run_page(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| engine::stop_run(c, id, &actor, now_ms()))
        .await
    {
        Ok(engine::RunStopped::Yes) => Redirect::to(&format!("/runs/{id}")).into_response(),
        Ok(engine::RunStopped::AlreadyEnded) => bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "That enrollment has already ended.",
        ),
        Ok(engine::RunStopped::Missing) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => oops(),
    }
}

pub async fn retry_run_page(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = need_member(&me) {
        return no;
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| engine::retry_run(c, id, &actor, now_ms()))
        .await
    {
        Ok(engine::Retried::Yes) => Redirect::to(&format!("/runs/{id}")).into_response(),
        Ok(engine::Retried::No(why)) => bare(StatusCode::UNPROCESSABLE_ENTITY, why),
        Ok(engine::Retried::Missing) => bare(StatusCode::NOT_FOUND, "This page doesn't exist."),
        Err(_) => oops(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn how_long_a_step_took_is_said_in_words_that_fit_a_box() {
        const HOUR: i64 = 3_600_000;
        for (ms, words) in [
            (-5, "under a second"),
            (999, "under a second"),
            (1_000, "1 second"),
            (59_999, "59 seconds"),
            (60_000, "1 minute"),
            (HOUR, "1 hour"),
            (9 * HOUR + 59 * 60_000, "9 hours 59 minutes"),
            (10 * HOUR + 59 * 60_000, "10 hours"),
            (47 * HOUR, "47 hours"),
            (48 * HOUR, "2 days"),
            (365 * 24 * HOUR + 23 * HOUR, "365 days 23 hours"),
        ] {
            assert_eq!(lasted(ms), words, "{ms}");
            assert!(format!("Waiting {words}").len() <= 26, "{words}");
        }
        // A box reads the clock as the rest of the page does, and the longest moment still fits.
        let longest = time::short_moment_label(1_798_462_740_000, "Etc/UTC");
        assert_eq!(longest, "28 Dec at 12:59 PM");
        assert!(format!("Until {longest}").len() <= 25);
    }

    /// Every step kind carrying every shape of settings, and nodes that are not steps at all.
    fn every_shape() -> Vec<Value> {
        let kinds = [
            "wait",
            "send_email",
            "send_text",
            "alert_team",
            "notify",
            "add_tag",
            "remove_tag",
            "add_task",
            "add_note",
            "move_deal",
            "assign_owner",
            "update_field",
            "create_deal",
            "if",
            "stop",
            "webhook",
        ];
        let settings = [
            json!({}),
            json!({ "next": "b" }),
            json!({ "for": { "days": 3 }, "next": null }),
            json!({ "for": "junk" }),
            json!({ "until": "09:00" }),
            json!({ "reply": { "days": 3 }, "replied": "b", "next": null }),
            json!({ "reply": 7 }),
            json!({ "event": { "type": "tag_added", "tag": "x" }, "limit": { "days": 1 }, "happened": "b", "next": null }),
            json!({ "event": 7, "limit": "soon" }),
            json!({ "title": "Deal", "valueCents": 1200, "currency": "JPY", "stageId": 3 }),
            json!({ "valueCents": "x", "currency": 5 }),
            json!({ "when": { "all": [] }, "yes": "b", "no": null }),
            json!({ "tag": "lead" }),
            json!({ "subject": "Hi", "body": "There" }),
            json!({ "body": "x".repeat(200) }),
            json!({ "title": "Call", "dueInDays": 2 }),
            json!({ "stageId": 3 }),
            json!({ "stageId": "3" }),
            json!({ "owner": "a@example.com" }),
            json!({ "channel": "text", "to": [1], "extra": { "kept": true } }),
            json!({ "tag": null, "for": null, "next": 5 }),
        ];
        let mut out = vec![json!(null), json!(5), json!("x"), json!([]), json!({})];
        for kind in kinds {
            for set in &settings {
                let mut n = set.clone();
                n["type"] = kind.into();
                out.push(n);
            }
        }
        out
    }

    fn one(n: &Value) -> Value {
        json!({ "triggers": [], "start": "a",
            "nodes": { "a": n, "b": { "type": "stop" } } })
    }

    #[test]
    fn any_step_compares_with_any_other() {
        let shapes = every_shape();
        for old in &shapes {
            for new in &shapes {
                let lines = diff_lines(&one(new), Some(&one(old)), &Parts::default());
                assert!(!lines.is_empty(), "{old} {new}");
                assert_eq!(
                    lines.iter().any(|l| l.kind == "Changed step"),
                    old != new,
                    "{old} {new}"
                );
                assert!(lines.iter().all(|l| !l.text.is_empty()), "{old} {new}");
            }
        }
    }

    #[test]
    fn a_setting_a_step_gains_or_loses_reads_as_nothing_on_the_other_side() {
        let said = |old: Value, new: Value| {
            diff_lines(&one(&new), Some(&one(&old)), &Parts::default())[0]
                .text
                .clone()
        };
        let timed = json!({ "type": "wait", "for": { "days": 3 } });
        let reply = json!({ "type": "wait", "reply": { "hours": 4 } });
        assert_eq!(
            said(timed.clone(), reply.clone()),
            "wait changed from 3 days to nothing; wait for a reply, at most changed from nothing to 4 hours"
        );
        assert_eq!(
            said(reply, timed),
            "wait changed from nothing to 3 days; wait for a reply, at most changed from 4 hours to nothing"
        );
        assert_eq!(
            said(
                json!({ "type": "move_deal" }),
                json!({ "type": "move_deal", "stageId": 3 })
            ),
            "stage changed from nothing to that stage"
        );
    }
}
