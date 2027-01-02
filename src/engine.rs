//! The workflow engine: definitions and their validator, published
//! versions, runs started from events in the event's own transaction with the cause inherited
//! down a chain, and a scheduler that runs internal steps. All state is in SQLite.
//!
//! Nothing here sends a message. A "Send email" or "Send text" step puts one in the outbox
//! (`send.rs`), or on Today when an agent or an import is behind the run; the sender does the rest.

use crate::db::{self, DbError, Origin};
use crate::{fields, now_ms, time, webstep};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

pub const MAX_NODES: usize = 50;
/// The largest value a "Create deal" step takes, in minor units.
pub const MAX_DEAL_VALUE: i64 = 999_999_999_999;
/// Events at this depth or less start runs: four workflows deep at most.
pub const MAX_DEPTH: i64 = 3;
/// Runs started in the last hour, across the whole app (one app per workspace).
pub const RUNS_PER_HOUR: i64 = 500;
pub const MAX_ACTIVE: i64 = 5_000;
/// One workflow's share of the active places, so it cannot shut out the others.
pub const MAX_ACTIVE_WORKFLOW: i64 = MAX_ACTIVE / 2;
/// A daily start leaves a tenth of the hour to the workflow's other triggers, so a long list
/// never turns away someone who fills in a form meanwhile.
const DAILY_PER_HOUR: i64 = RUNS_PER_HOUR / 10 * 9;
/// The same of the workflow's places.
const DAILY_ACTIVE: i64 = MAX_ACTIVE_WORKFLOW / 10 * 9;
/// Contacts one pass looks at for a daily start, so pages never queue long behind it.
const DAILY_LOOK: usize = 100;
/// The recorded reason for a start refused because the workflow holds all of its places.
pub const REFUSED_FULL: &str = "this workflow already has 2,500 people in it";
/// The recorded reason for a start refused because every place is taken.
pub const REFUSED_ACTIVE: &str = "too many runs active";
/// The recorded reason for a start refused by the hourly cap.
pub const REFUSED_HOURLY: &str = "paused: too many runs this hour";
/// Due runs taken per scheduler pass; other requests get the database between passes.
pub const BATCH: usize = 20;
const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
const MAX_ATTEMPTS: i64 = 3;
const PASS_BUDGET: Duration = Duration::from_millis(1);
const PASS_GAP: Duration = Duration::from_millis(2);
const PAUSED: &str = "paused_after_restore";
/// The result of a wait that a reply ended.
pub const REPLIED: &str = "They replied";
/// The result of a wait that the awaited event ended.
pub const HAPPENED: &str = "It happened";
/// The result of a wait for a tag the contact already had.
pub const HAD_TAG: &str = "They already had the tag";
/// The result of a wait whose window was open.
pub const OPEN_NOW: &str = "It was already time";
/// How the result of an "AI reply" step begins when no reply was made.
pub const HANDED: &str = "Handed to you";
/// The result of a "Create deal" step that moved the deal they had.
pub const MOVED: &str = "Moved their open deal";
pub const GOAL_MAX: usize = 300;
pub const RESTORED_AT: &str = "restored_at";

pub type Problems = Vec<(String, &'static str)>;

pub(crate) fn connected(c: &Connection, channel: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM connections WHERE state != 'removed' AND (?1 = 'any' OR channel = ?1))",
        [channel],
        |r| r.get(0),
    )
}

/// The merge fields and saved values a message step may use, or the sentence saying so.
fn merge_problem(
    c: &Connection,
    def: &Value,
    texts: &[Option<&str>],
    here: &HashSet<&str>,
) -> rusqlite::Result<Option<&'static str>> {
    let texts: Vec<&str> = texts.iter().flatten().copied().collect();
    let fields = fields::usable(c, &texts)?;
    let known = || {
        here.iter()
            .copied()
            .chain(crate::send::CUSTOMER_FIELDS)
            .chain(fields.iter().map(String::as_str))
    };
    let named = |f: &&str| {
        !here.contains(*f)
            && f.starts_with("booking_")
            && texts.iter().any(|t| t.contains(&format!("{{{f}}}")))
    };
    if !crate::alerts::booked(def) && crate::send::CUSTOMER_FIELDS.iter().any(named) {
        return Ok(Some("The booking values need a booking trigger."));
    }
    let left: Vec<String> = texts.iter().map(|t| webstep::filled(t, known())).collect();
    if left.iter().any(|t| t.contains("{business.")) {
        return Ok(Some(NO_BUSINESS_VALUE));
    }
    Ok(left
        .iter()
        .any(|t| crate::send::unknown_fields(t))
        .then_some(
            "Use only {first_name}, {last_name}, {full_name}, {phone}, {email}, {company}, {owner_name}, {business_name}, {review_link}, a saved business value, like {business.meeting}, or a custom field, like {field.size}.",
        ))
}

/// A step of another system that has no match here, kept in its place so it can't be forgotten.
const NOT_MOVED: &str =
    "This couldn't be carried over. Build it another way, then remove this step.";
pub const NO_BUSINESS_VALUE: &str =
    "A {business.} value in this message isn't saved in Settings yet.";
const NO_FIELD: &str = "This names a custom field or a business value that isn't in use.";

/// How many fields one "Update field" step sets.
pub const MOST_FIELDS: usize = 10;

/// The fields an "Update field" step sets and to what: its first, then the rest under `more`.
pub fn field_rows(n: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(n).chain(n["more"].as_array().into_iter().flatten())
}

/// What is wrong with an "Update field" step.
fn fields_problem(
    c: &Connection,
    def: &Value,
    n: &Value,
    here: &HashSet<&str>,
) -> rusqlite::Result<Option<&'static str>> {
    if !n["more"].is_null() && !n["more"].is_array() {
        return Ok(Some("This step can't be read."));
    }
    let mut seen = HashSet::new();
    for row in field_rows(n) {
        if let Some(p) = field_problem(c, def, row, here)? {
            return Ok(Some(p));
        }
        if !seen.insert(row["field"].as_str()) {
            return Ok(Some("Set each field once."));
        }
    }
    Ok((seen.len() > MOST_FIELDS).then_some("Set at most 10 fields in one step."))
}

/// What is wrong with one field and its value. A value with saved values in it is checked when
/// it is known.
fn field_problem(
    c: &Connection,
    def: &Value,
    n: &Value,
    here: &HashSet<&str>,
) -> rusqlite::Result<Option<&'static str>> {
    let Some(field) = fields::by_key(c, n["field"].as_str().unwrap_or(""))? else {
        return Ok(Some("Pick a field."));
    };
    let value = n["value"].as_str().unwrap_or("");
    Ok(if value.trim().is_empty() {
        Some("Type the value.")
    } else if crate::send::unknown_fields(&webstep::filled(value, here.iter().copied()))
        || crate::send::MERGE_FIELDS
            .iter()
            .any(|f| value.contains(&format!("{{{f}}}")))
    {
        Some("Use only saved values in braces here.")
    } else if webstep::uses_saved(def, value) {
        None
    } else {
        field.read(fields::day_of(&field, value)).err()
    })
}

pub(crate) fn tag_of(v: &Value) -> Option<String> {
    let tag = crate::web::tag_name(v.as_str()?);
    (!tag.is_empty() && tag.chars().count() <= 100 && !tag.chars().any(char::is_control))
        .then_some(tag)
}

pub(crate) fn duration_ms(v: &Value) -> Option<i64> {
    let o = v.as_object()?;
    let mut total = 0i64;
    for (unit, n) in o {
        let n = n.as_i64().filter(|n| (0..=1_000_000).contains(n))?;
        total += n * match unit.as_str() {
            "days" => DAY,
            "hours" => 60 * MINUTE,
            "minutes" => MINUTE,
            _ => return None,
        };
    }
    Some(total)
}

fn time_of_day(v: &Value) -> Option<(i8, i8)> {
    let s = v.as_str()?;
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 || !s.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return None;
    }
    let (h, m) = (h.parse::<i8>().ok()?, m.parse::<i8>().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

fn blank(v: &Value) -> bool {
    v.as_str().is_none_or(|s| s.trim().is_empty())
}

fn text(v: &Value, max: usize) -> Option<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= max)
}

/// The keys that point at a following step, in the order they are drawn.
pub fn outputs(n: &Value) -> &'static [&'static str] {
    match n["type"].as_str() {
        Some("if") => &["yes", "no"],
        Some("stop") => &[],
        Some("web_request") => &["next", "failed"],
        Some("ai_reply") => &["next", "handoff"],
        Some("wait") if !n["reply"].is_null() => &["replied", "next"],
        Some("wait") if !n["event"].is_null() => &["happened", "next"],
        _ => &["next"],
    }
}

/// Whether a step is one only a version 2 definition may hold.
pub fn needs_version_2(n: &Value) -> bool {
    match n["type"].as_str() {
        Some(
            "assign_owner" | "create_deal" | "web_request" | "ai_reply" | "alert_team"
            | "update_field" | "opt_out" | "stop_workflow" | "start_workflow",
        ) => true,
        Some("add_task") => ["owner", "fallback", "body"]
            .iter()
            .any(|k| !n[*k].is_null()),
        Some("wait") => ["event", "before", "days", "windowEnd"]
            .iter()
            .any(|k| !n[*k].is_null()),
        Some("if") => ["all", "any"].iter().any(|k| {
            n["when"][k].as_array().is_some_and(|c| {
                c.iter().any(|c| {
                    matches!(
                        c["field"].as_str(),
                        Some("value" | "custom" | "opted_out" | "trigger")
                    ) || c["field"] == "owner" && c["op"] != "is"
                })
            })
        }),
        _ => false,
    }
}

/// The steps whose lines lead to `to`, itself included: a line from `to` to any of them
/// would make a loop.
pub fn leading_to<'a>(nodes: &'a Map<String, Value>, to: &'a str) -> HashSet<&'a str> {
    let mut before: HashMap<&str, Vec<&str>> = HashMap::new();
    for (id, n) in nodes {
        for key in outputs(n) {
            if let Some(next) = n[*key].as_str() {
                before.entry(next).or_default().push(id);
            }
        }
    }
    let (mut seen, mut todo) = (HashSet::from([to]), vec![to]);
    while let Some(id) = todo.pop() {
        for from in before.get(id).into_iter().flatten() {
            if seen.insert(*from) {
                todo.push(from);
            }
        }
    }
    seen
}

fn stage_exists(c: &Connection, v: &Value) -> rusqlite::Result<bool> {
    match v.as_i64() {
        Some(id) => Ok(db::stage(c, id)?.is_some()),
        None => Ok(false),
    }
}

fn workflow_exists(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflows WHERE id = ?1 AND deleted_at IS NULL)",
        [id],
        |r| r.get(0),
    )
}

/// A "Deal created" trigger may name a pipeline, a stage, or both when they agree.
fn deal_created_problem(c: &Connection, t: &Value) -> rusqlite::Result<Option<&'static str>> {
    let (stage, pipeline) = (&t["stageId"], &t["pipelineId"]);
    let stage = match stage.as_i64() {
        _ if stage.is_null() => None,
        Some(id) => match db::stage(c, id)? {
            Some(stage) => Some(stage),
            None => return Ok(Some("Pick a stage.")),
        },
        None => return Ok(Some("Pick a stage.")),
    };
    if pipeline.is_null() {
        return Ok(None);
    }
    if !db::pipelines(c)?.iter().any(|p| *pipeline == p.0) {
        return Ok(Some("Pick a pipeline."));
    }
    Ok(stage
        .filter(|s| *pipeline != s.pipeline_id)
        .map(|_| "That stage is in another pipeline."))
}

/// The longest word or phrase a "Contact replied" trigger looks for.
pub const WORD: usize = 60;

/// Whether a message holds a word or phrase, whole and in any case.
fn holds_word(message: &str, word: &str) -> bool {
    let plain = |s: &str| {
        let s = s.to_lowercase().replace(['\u{2019}', '\''], "");
        let words: Vec<&str> = s
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        format!(" {} ", words.join(" "))
    };
    let word = plain(word);
    !word.trim().is_empty() && plain(message).contains(&word)
}

/// The words live workflows look for that this reply holds. The event keeps these, never the
/// message.
pub(crate) fn words_in(c: &Connection, message: &str) -> rusqlite::Result<Vec<String>> {
    let mut st = c.prepare_cached(
        "SELECT DISTINCT json_extract(t.value, '$.word') FROM workflows w
         JOIN workflow_versions v ON v.id = w.live_version_id, json_each(v.definition, '$.triggers') t
         WHERE w.state = 'on' AND v.definition LIKE '%\"word\"%'
           AND json_extract(t.value, '$.type') = 'contact_replied'
           AND json_type(t.value, '$.word') = 'text'",
    )?;
    let words: Vec<String> = st
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(words
        .into_iter()
        .filter(|w| holds_word(message, w))
        .collect())
}

/// The longest list of values an "is one of" takes.
pub const LIST_CHARS: usize = 500;

/// The values of an "is one of": what stands between its commas.
pub fn listed(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|v| !v.is_empty())
}

fn list_ok(v: &Value) -> bool {
    text(v, LIST_CHARS).is_some_and(|v| listed(v).next().is_some())
}

/// Whether a webhook's "Only when" can be asked of a post: its conditions name places in it.
fn only_when_ok(when: &Value) -> bool {
    let conds = when["all"].as_array().or(when["any"].as_array());
    (when["all"].is_null() || when["any"].is_null())
        && conds.is_some_and(|conds| {
            (1..=10).contains(&conds.len())
                && conds.iter().all(|cond| {
                    cond["field"] == "post"
                        && in_post(&cond["name"])
                        && match cond["op"].as_str() {
                            Some("set") => true,
                            Some("one_of") => list_ok(&cond["value"]),
                            Some("is" | "not") => {
                                text(&cond["value"], webstep::VALUE_CHARS).is_some()
                            }
                            _ => false,
                        }
                })
        })
}

/// Whether this can say where in a post something is.
fn in_post(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|p| p.starts_with('/') && p.len() <= 200)
}

fn condition_ok(c: &Connection, cond: &Value, here: &HashSet<&str>) -> rusqlite::Result<bool> {
    let op = cond["op"].as_str().unwrap_or("");
    Ok(match cond["field"].as_str().unwrap_or("") {
        "value" => {
            cond["name"].as_str().is_some_and(|n| here.contains(n))
                && (op == "set"
                    || op == "one_of" && list_ok(&cond["value"])
                    || matches!(op, "is" | "not" | "contains")
                        && text(&cond["value"], webstep::VALUE_CHARS).is_some())
        }
        "custom" => {
            fields::by_key(c, cond["name"].as_str().unwrap_or(""))?.is_some()
                && (matches!(op, "set" | "unset")
                    || op == "one_of" && list_ok(&cond["value"]) && cond["valueFrom"].is_null()
                    || matches!(op, "is" | "not" | "contains")
                        && match &cond["valueFrom"] {
                            Value::Null => text(&cond["value"], fields::SHORT).is_some(),
                            from => from.as_str().is_some_and(|n| here.contains(n)),
                        })
        }
        "tag" => matches!(op, "has" | "lacks") && tag_of(&cond["value"]).is_some(),
        "email" | "phone" => matches!(op, "set" | "unset"),
        "owner" => op == "is" && cond["value"].is_string() || matches!(op, "set" | "unset"),
        "opted_out" => matches!(op, "any" | "email" | "text" | "none"),
        "trigger" => {
            matches!(op, "is" | "not")
                && crate::workflow_edit::TRIGGERS
                    .iter()
                    .any(|(kind, _)| cond["value"] == *kind)
        }
        "deal_stage" => op == "is" && stage_exists(c, &cond["value"])?,
        "text_consent" | "no_show" => matches!(op, "yes" | "no"),
        "reply" => {
            matches!(op, "none" | "some")
                && cond["value"]
                    .as_i64()
                    .is_some_and(|d| (1..=365).contains(&d))
        }
        _ => false,
    })
}

pub const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Whether a list of days can't be used. No list is every day.
fn days_bad(days: &Value) -> bool {
    let picked = days
        .as_array()
        .map(|d| d.iter().filter_map(Value::as_str).collect::<HashSet<_>>());
    !days.is_null()
        && !picked.is_some_and(|p| {
            (1..=7).contains(&p.len())
                && p.iter().all(|d| DAYS.contains(d))
                && p.len() == days.as_array().map_or(0, Vec::len)
        })
}

fn on_day(days: &Value, day: &str) -> bool {
    days.as_array()
        .is_none_or(|days| days.iter().any(|d| d == day))
}

/// A daily trigger's contacts are picked by what the contact itself says, not by a run's deal or saved values.
fn daily_problem(c: &Connection, t: &Value) -> rusqlite::Result<Option<&'static str>> {
    if time_of_day(&t["at"]).is_none() {
        return Ok(Some("Use a time like 09:00."));
    }
    if days_bad(&t["days"]) {
        return Ok(Some("Pick the days."));
    }
    let conds = t["when"]["all"].as_array().or(t["when"]["any"].as_array());
    let mut ok = conds.is_some_and(|c| (1..=10).contains(&c.len()))
        && (t["when"]["all"].is_null() || t["when"]["any"].is_null());
    for cond in conds.into_iter().flatten() {
        ok =
            ok && !matches!(
                cond["field"].as_str(),
                Some("deal_stage" | "value" | "trigger")
            ) && condition_ok(c, cond, &HashSet::new())?;
    }
    Ok((!ok).then_some("Say who it starts for."))
}

/// What is wrong with one trigger, if anything.
pub fn trigger_problem(c: &Connection, t: &Value) -> rusqlite::Result<Option<&'static str>> {
    Ok(match t["type"].as_str() {
        Some("contact_added" | "started_by_hand" | "website_visited") => None,
        Some("call_missed") => (!connected(c, "text")?).then_some("Connect texts first."),
        Some("call_ended") => {
            if !connected(c, "text")? {
                Some("Connect texts first.")
            } else if !t["voicemail"].is_null() && !t["voicemail"].is_boolean() {
                Some("Say voicemail as true or false.")
            } else if t["voicemail"] == true && !crate::texts::takes_messages(c)? {
                Some("Turn on the AI receptionist first: it is what takes a message.")
            } else {
                None
            }
        }
        Some("tag_added") => tag_of(&t["tag"]).is_none().then_some("Name the tag."),
        Some("deal_moved") => (!stage_exists(c, &t["stageId"])?).then_some("Pick a stage."),
        Some("deal_created") => deal_created_problem(c, t)?,
        Some("form_submitted") => match &t["formId"] {
            Value::Null => None,
            id => match id.as_i64() {
                Some(id) if crate::inbox::form_exists(c, id)? => None,
                _ => Some("That form doesn't exist."),
            },
        },
        Some("contact_replied")
            if !t["word"].is_null()
                && !text(&t["word"], WORD).is_some_and(|w| w.contains(char::is_alphanumeric)) =>
        {
            Some("Type the word to look for, up to 60 characters.")
        }
        Some("contact_replied") => match t["channel"].as_str().unwrap_or("any") {
            ch @ ("email" | "text" | "any") if connected(c, ch)? => None,
            "email" => Some("Connect email first."),
            "text" => Some("Connect texts first."),
            "any" => Some("Connect email or texts first."),
            _ => Some("Pick email, text or either."),
        },
        Some("webhook") => webhook_problem(t),
        Some("daily") => daily_problem(c, t)?,
        Some(
            "booking_made" | "booking_moved" | "booking_cancelled" | "booking_ended"
            | "booking_no_show",
        ) => match &t["typeId"] {
            Value::Null => None,
            id => match id.as_i64() {
                Some(id) if crate::calendar::booking_type(c, id)?.is_some() => None,
                _ => Some("That booking type doesn't exist."),
            },
        },
        _ => Some("Pick a trigger."),
    })
}

/// What is wrong with a webhook trigger's own settings: which fields of a post to read.
fn webhook_problem(t: &Value) -> Option<&'static str> {
    const POINTER: &str = "A field of the post starts with /.";
    if !t["existingOnly"].is_null() && !t["existingOnly"].is_boolean() {
        return Some("Say existingOnly as true or false.");
    }
    if t["email"].is_null() && t["phone"].is_null() {
        return Some("Pick the field that holds the email or the phone.");
    }
    if ["email", "phone", "name", "lastName", "company"]
        .iter()
        .any(|k| !t[*k].is_null() && !in_post(&t[*k]))
    {
        return Some(POINTER);
    }
    if !t["when"].is_null() && !only_when_ok(&t["when"]) {
        return Some("Finish the Only when conditions.");
    }
    if t["save"].is_null() {
        return None;
    }
    let Some(kept) = t["save"].as_array() else {
        return Some("This trigger can't be read.");
    };
    if kept.len() > webstep::MAX_POST_SAVES {
        Some("Save at most 20 values from the post.")
    } else if !kept
        .iter()
        .all(|s| s["name"].as_str().is_some_and(webstep::name_ok))
    {
        Some(
            "Name each saved value with small letters, numbers or _, and not like a contact field.",
        )
    } else if !kept
        .iter()
        .all(|s| s["link"].is_null() || s["link"].is_boolean())
    {
        Some("Say link as true or false.")
    } else {
        (!kept.iter().all(|s| in_post(&s["path"]))).then_some(POINTER)
    }
}

/// What a webhook trigger may not do beside the rest of its workflow.
fn webhook_fits(def: &Value, joins: bool) -> Option<&'static str> {
    let triggers = def["triggers"].as_array()?;
    let hooks = triggers.iter().filter(|t| t["type"] == "webhook").count();
    let t = crate::flowhook::trigger(def)?;
    if hooks > 1 {
        return Some("A workflow has one webhook.");
    }
    if !joins {
        return Some("A webhook needs version 2.");
    }
    let every: Vec<&str> = webstep::every_save(def).collect();
    if webstep::saves(t).any(|(name, _)| every.iter().filter(|n| **n == name).count() > 1) {
        Some("Give each saved value a name of its own.")
    } else {
        (webstep::saves(t).next().is_some() && every.len() > webstep::MAX_WORKFLOW_SAVES)
            .then_some("Keep a workflow to 40 saved values.")
    }
}

/// Whether every way into this workflow is a booking still to come, which "wait until before the
/// booking" needs.
pub fn booking_ahead(def: &Value) -> bool {
    def["triggers"].as_array().is_some_and(|ts| {
        !ts.is_empty()
            && ts
                .iter()
                .all(|t| matches!(t["type"].as_str(), Some("booking_made" | "booking_moved")))
    })
}

/// What an "AI reply" with no message to answer needs doing. With a "Contact replied" start
/// among others, it is the others that bring none.
fn no_message(def: &Value) -> &'static str {
    let kinds: Vec<&str> = def["triggers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["type"].as_str())
        .collect();
    if !kinds.contains(&"contact_replied") {
        "Put this after Contact replied or They replied."
    } else if kinds.contains(&"started_by_hand") {
        "Remove the Started by hand trigger: AI reply needs a message to answer."
    } else {
        "Remove the triggers other than Contact replied: AI reply needs a message to answer."
    }
}

/// The steps some way reaches with no message of the contact's to answer: neither from a
/// "Contact replied" start nor past a "They replied" line.
fn unasked<'a>(def: &Value, nodes: &'a Map<String, Value>, start: &'a str) -> HashSet<&'a str> {
    let replies = def["triggers"]
        .as_array()
        .is_some_and(|ts| !ts.is_empty() && ts.iter().all(|t| t["type"] == "contact_replied"));
    let mut seen = HashSet::new();
    let mut todo = Vec::from_iter((!replies).then_some(start));
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        let n = &nodes[id];
        for key in outputs(n) {
            let replied = *key == "replied" && n["type"] == "wait" && !n["reply"].is_null();
            if let Some(to) = n[*key].as_str().filter(|to| nodes.contains_key(*to))
                && !replied
            {
                todo.push(to);
            }
        }
    }
    seen
}

/// What is wrong with the thing a wait waits for. Three of them are triggers too.
fn awaited_problem(c: &Connection, e: &Value) -> rusqlite::Result<Option<&'static str>> {
    Ok(match e["type"].as_str() {
        Some("tag_added") if !e["already"].is_null() && !e["already"].is_boolean() => {
            Some("Say already as true or false.")
        }
        Some("tag_added" | "deal_moved" | "form_submitted" | "booking_made") => {
            trigger_problem(c, e)?
        }
        _ => Some("Pick what to wait for."),
    })
}

/// A title for a task or a deal.
fn title_problem(v: &Value) -> Option<&'static str> {
    text(v, 200).is_none().then_some(if blank(v) {
        "Add a title."
    } else {
        "Keep the title under 200 characters."
    })
}

/// What is wrong with who a new task or deal is for.
fn assignee_problem(c: &Connection, n: &Value) -> rusqlite::Result<Option<&'static str>> {
    for key in ["owner", "fallback"] {
        let who = &n[key];
        if !who.is_null() && !db::owner_known(c, Some(who.as_str().unwrap_or("")))? {
            return Ok(Some("Pick who it is for."));
        }
    }
    Ok(None)
}

/// Checks a definition that belongs to no stored workflow yet, so it can name no sealed value.
pub fn validate(c: &Connection, def: &Value) -> rusqlite::Result<Problems> {
    validate_for(c, None, def)
}

/// Checks a definition. Errors are per node; "trigger" and "" name the
/// triggers and the workflow as a whole. A draft saves with problems; publishing needs none.
pub fn validate_for(
    c: &Connection,
    workflow: Option<i64>,
    def: &Value,
) -> rusqlite::Result<Problems> {
    let mut out: Problems = Vec::new();
    let Some(joins) = joins_allowed(def) else {
        out.push((String::new(), "This workflow can't be read."));
        return Ok(out);
    };
    match def["triggers"].as_array() {
        Some(triggers) if !triggers.is_empty() && triggers.len() <= 5 => {
            for t in triggers {
                if let Some(p) = trigger_problem(c, t)? {
                    out.push(("trigger".into(), p));
                }
            }
        }
        _ => out.push(("trigger".into(), "Pick a trigger.")),
    }
    if let Some(p) = webhook_fits(def, joins) {
        out.push(("trigger".into(), p));
    }
    let (nodes, start) = match steps_of(def) {
        Ok(steps) => steps,
        Err(problem) => {
            out.push((String::new(), problem));
            return Ok(out);
        }
    };
    let mut parents: HashMap<&str, usize> = HashMap::new();
    let available = webstep::available(def, nodes, start);
    let saved = webstep::all_names(def);
    let nothing = HashSet::new();
    let unasked = unasked(def, nodes, start);
    for (id, n) in nodes {
        line_problems(id, n, nodes, &mut parents, &mut out);
        let here = available.get(id.as_str()).unwrap_or(&nothing);
        // A saved value used where some way here doesn't set it.
        let unset = |keys: &[&str]| {
            keys.iter()
                .any(|k| webstep::unset(n[*k].as_str().unwrap_or(""), &saved, here))
        };
        let problem = match n["type"].as_str().unwrap_or("") {
            _ if !joins && needs_version_2(n) => Some("This step needs version 2."),
            "send_email" | "send_text" | "alert_team" | "add_note" | "add_task" | "create_deal"
                if unset(&["subject", "body", "title", "preview"]) =>
            {
                Some(webstep::UNSET)
            }
            "update_field"
                if field_rows(n).any(|row| {
                    webstep::unset(row["value"].as_str().unwrap_or(""), &saved, here)
                }) =>
            {
                Some(webstep::UNSET)
            }
            "update_field" => fields_problem(c, def, n, here)?,
            "add_note" | "add_task" | "create_deal"
                if fields::unknown(c, &["body", "title"].map(|k| n[k].as_str().unwrap_or("")))? =>
            {
                Some(NO_FIELD)
            }
            "web_request" => webstep::problem(c, workflow, def, id, here)?,
            "alert_team" => crate::alerts::problem(c, def, n, here)?,
            "ai_reply" => {
                let goal = &n["goal"];
                if !crate::cx::ready(c)? {
                    Some("Turn on Cx Agent first.")
                } else if unasked.contains(id.as_str()) {
                    Some(no_message(def))
                } else {
                    let ok = goal.is_null()
                        || goal.as_str().is_some_and(|g| g.chars().count() <= GOAL_MAX);
                    (!ok).then_some("Keep the goal under 300 characters.")
                }
            }
            "wait" if !n["event"].is_null() => {
                let long =
                    duration_ms(&n["limit"]).is_some_and(|ms| (MINUTE..=365 * DAY).contains(&ms));
                if ["reply", "for", "until", "before"]
                    .iter()
                    .any(|k| !n[*k].is_null())
                {
                    Some("Pick one kind of wait.")
                } else if let Some(p) = awaited_problem(c, &n["event"])? {
                    Some(p)
                } else {
                    (!long).then_some("Wait between a minute and a year.")
                }
            }
            "wait" if !n["before"].is_null() => {
                let long =
                    duration_ms(&n["before"]).is_some_and(|ms| (MINUTE..=365 * DAY).contains(&ms));
                if ["reply", "for", "until"].iter().any(|k| !n[*k].is_null()) {
                    Some("Pick one kind of wait.")
                } else if !booking_ahead(def) {
                    Some("This wait needs a booking trigger.")
                } else {
                    (!long).then_some("Wait between a minute and a year.")
                }
            }
            "wait" => {
                let timed = !n["days"].is_null() || !n["windowEnd"].is_null();
                if timed && (n["until"].is_null() || !n["reply"].is_null() || !n["for"].is_null()) {
                    Some("Days and an end time go with a time of day.")
                } else if !n["reply"].is_null() {
                    let ok = duration_ms(&n["reply"])
                        .is_some_and(|ms| (MINUTE..=365 * DAY).contains(&ms));
                    if !connected(c, "any")? {
                        Some("Connect email or texts first.")
                    } else {
                        (!ok).then_some("Wait between a minute and a year.")
                    }
                } else if !n["for"].is_null() {
                    let ok =
                        duration_ms(&n["for"]).is_some_and(|ms| (MINUTE..=365 * DAY).contains(&ms));
                    (!ok).then_some("Wait between a minute and a year.")
                } else if !n["until"].is_null() {
                    let (from, to) = (time_of_day(&n["until"]), time_of_day(&n["windowEnd"]));
                    if from.is_none() || to.is_none() && !n["windowEnd"].is_null() {
                        Some("Use a time like 09:00.")
                    } else if days_bad(&n["days"]) {
                        Some("Pick the days.")
                    } else {
                        (to.is_some() && to <= from).then_some("End later than it starts.")
                    }
                } else {
                    Some("Say how long to wait.")
                }
            }
            "if" => {
                let all = n["when"]["all"].as_array();
                let conds = all.or(n["when"]["any"].as_array());
                let mut ok = conds.is_some_and(|c| (1..=10).contains(&c.len()))
                    && (n["when"]["all"].is_null() || n["when"]["any"].is_null());
                let mut missing = false;
                for cond in conds.into_iter().flatten() {
                    ok = ok && condition_ok(c, cond, here)?;
                    let used = if cond["field"] == "value" {
                        &cond["name"]
                    } else {
                        &cond["valueFrom"]
                    };
                    missing |= used
                        .as_str()
                        .is_some_and(|n| saved.contains(&n) && !here.contains(n));
                }
                if missing {
                    Some(webstep::UNSET)
                } else {
                    (!ok).then_some("Finish the condition.")
                }
            }
            "stop" => None,
            "not_moved" => Some(NOT_MOVED),
            "add_tag" => match tag_of(&n["tag"]) {
                None => Some("Name the tag."),
                // One contacts already have, from before the limit, can still be published.
                Some(tag) if db::tag_in_use(c, &tag)? => None,
                Some(tag) => crate::web::new_tags(&tag).err(),
            },
            "remove_tag" => tag_of(&n["tag"]).is_none().then_some("Name the tag."),
            "add_task" => {
                let due_ok = n["dueInDays"].is_null()
                    || n["dueInDays"]
                        .as_i64()
                        .is_some_and(|d| (0..=365).contains(&d));
                let long = !n["body"].is_null()
                    && n["body"]
                        .as_str()
                        .is_none_or(|b| b.chars().count() > db::TASK_BODY);
                title_problem(&n["title"])
                    .or((!due_ok).then_some("Due within a year."))
                    .or(long.then_some("Keep the description under 2,000 characters."))
                    .or(assignee_problem(c, n)?)
            }
            "add_note" => text(&n["body"], 10_000)
                .is_none()
                .then_some("Write the note."),
            "move_deal" => (!stage_exists(c, &n["stageId"])?).then_some("Pick a stage."),
            "assign_owner" => (!db::owner_known(c, Some(n["owner"].as_str().unwrap_or("")))?)
                .then_some("Pick who owns them."),
            "create_deal" => {
                let value = &n["valueCents"];
                let currency = &n["currency"];
                if let Some(p) = title_problem(&n["title"]) {
                    Some(p)
                } else if !value.is_null()
                    && !value
                        .as_i64()
                        .is_some_and(|v| (0..=MAX_DEAL_VALUE).contains(&v))
                {
                    Some("Type a smaller value, or leave it empty.")
                } else if !currency.is_null() && currency != "USD" {
                    Some("Opportunities are in US dollars. Save this step.")
                } else if !stage_exists(c, &n["stageId"])? {
                    Some("Pick a stage.")
                } else if !matches!(n["ifOpen"].as_str(), None | Some("another" | "move"))
                    || !n["ifOpen"].is_null() && !n["ifOpen"].is_string()
                {
                    Some("Pick what to do if they already have an open opportunity.")
                } else {
                    assignee_problem(c, n)?
                }
            }
            "opt_out" => (!matches!(n["channel"].as_str(), Some("email" | "text" | "both")))
                .then_some("Pick email, texts or both."),
            "stop_workflow" => match n["workflowId"].as_i64() {
                None => Some("Pick a workflow to stop."),
                id if id == workflow => Some("A workflow can't stop itself. Add a Stop step."),
                Some(id) => (!workflow_exists(c, id)?).then_some("That workflow doesn't exist."),
            },
            "start_workflow" => match n["workflowId"].as_i64() {
                None => Some("Pick a workflow to start."),
                id if id == workflow => Some("A workflow can't start itself."),
                Some(id) => (!workflow_exists(c, id)?).then_some("That workflow doesn't exist."),
            },
            "send_email" => {
                let connected: bool = c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = 'email' AND state != 'removed')",
                    [],
                    |r| r.get(0),
                )?;
                let (subject, body) = (text(&n["subject"], 200), text(&n["body"], 10_000));
                if !connected {
                    Some("Connect email first.")
                } else if subject.is_none() && blank(&n["subject"]) {
                    Some("Add a subject.")
                } else if subject.is_none() {
                    Some("Add a subject under 200 characters.")
                } else if body.is_none() {
                    Some("Write the message.")
                } else if !(n["layout"].is_null() || n["layout"] == "plain" || crate::design::is(n))
                {
                    Some("Pick plain or designed.")
                } else if !n["preview"].is_null()
                    && n["preview"]
                        .as_str()
                        .is_none_or(|p| p.chars().count() > crate::design::PREVIEW_MAX)
                {
                    Some("Keep the preview text to 200 characters.")
                } else if let Some(p) =
                    merge_problem(c, def, &[subject, body, n["preview"].as_str()], here)?
                {
                    Some(p)
                } else {
                    body.filter(|_| crate::design::is(n))
                        .and_then(crate::design::problem)
                }
            }
            "send_text" => {
                let body = text(&n["body"], 1600);
                if !connected(c, "text")? {
                    Some("Connect texts first.")
                } else if body.is_none() && blank(&n["body"]) {
                    Some("Write the text.")
                } else if body.is_none() {
                    Some("Write the text, under 1,600 characters.")
                } else if body
                    .is_some_and(|b| crate::texts::segments(b).1 > crate::texts::MAX_SEGMENTS)
                {
                    Some("Keep the text to 10 texts or fewer.")
                } else {
                    merge_problem(c, def, &[body], here)?
                }
            }
            _ => Some("This step isn't available yet."),
        };
        if let Some(p) = problem {
            out.push((id.clone(), p));
        }
    }
    shape_problems(nodes, start, &parents, joins, &mut out);
    Ok(out)
}

/// Whether this version of definition lets lines join, when it is a version this build reads.
fn joins_allowed(def: &Value) -> Option<bool> {
    match def["v"].as_i64() {
        Some(1) => Some(false),
        Some(2) => Some(true),
        _ => None,
    }
}

/// The steps and the first one, when there are steps to look at at all.
fn steps_of(def: &Value) -> Result<(&Map<String, Value>, &str), &'static str> {
    let Some(nodes) = def["nodes"].as_object().filter(|n| !n.is_empty()) else {
        return Err("Add a step.");
    };
    if nodes.len() > MAX_NODES {
        return Err("Keep a workflow to 50 steps.");
    }
    match def["start"].as_str().filter(|s| nodes.contains_key(*s)) {
        Some(start) => Ok((nodes, start)),
        None => Err("Choose the first step."),
    }
}

/// One step's name and lines: every line leads to a step there is. Counts who leads where.
fn line_problems<'a>(
    id: &str,
    n: &'a Value,
    nodes: &'a Map<String, Value>,
    parents: &mut HashMap<&'a str, usize>,
    out: &mut Problems,
) {
    let ok_id = !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !ok_id {
        out.push((id.to_owned(), "This step's name can't be used."));
    }
    for key in outputs(n) {
        match &n[*key] {
            Value::Null => {}
            Value::String(to) if nodes.contains_key(to) => {
                *parents.entry(to.as_str()).or_default() += 1;
            }
            _ => out.push((
                id.to_owned(),
                if n["type"] == "if" && matches!(*key, "yes" | "no") {
                    "Choose where this goes"
                } else {
                    "This step leads to a step that doesn't exist."
                },
            )),
        }
    }
}

/// Version 1 is a tree: one line into each step. Version 2 lets lines join and never loop.
/// Either way nothing leads back to the first step and every step is reached from it.
fn shape_problems(
    nodes: &Map<String, Value>,
    start: &str,
    parents: &HashMap<&str, usize>,
    joins: bool,
    out: &mut Problems,
) {
    if parents.contains_key(start) {
        out.push((start.into(), "The first step can't follow another step."));
    }
    if !joins {
        for (id, n) in parents {
            if *n > 1 {
                out.push(((*id).into(), "Only one step can lead here."));
            }
        }
    }
    let mut seen = vec![start];
    let mut todo = vec![start];
    while let Some(id) = todo.pop() {
        for key in outputs(&nodes[id]) {
            if let Some(to) = nodes[id][*key]
                .as_str()
                .filter(|to| nodes.contains_key(*to) && !seen.contains(to))
            {
                seen.push(to);
                todo.push(to);
            }
        }
    }
    for (id, n) in nodes {
        if !seen.contains(&id.as_str()) {
            out.push((id.clone(), "Nothing leads to this step."));
        }
        if joins {
            let before = leading_to(nodes, id);
            if outputs(n)
                .iter()
                .any(|key| n[*key].as_str().is_some_and(|to| before.contains(to)))
            {
                out.push((id.clone(), "This step is part of a loop."));
            }
        }
    }
}

/// The first step, when the lines are ones the definition's version allows, whatever the
/// steps say.
pub fn lines_start(def: &Value) -> Option<&str> {
    let joins = joins_allowed(def)?;
    let (nodes, start) = steps_of(def).ok()?;
    let (mut parents, mut out) = (HashMap::new(), Problems::new());
    for (id, n) in nodes {
        line_problems(id, n, nodes, &mut parents, &mut out);
    }
    shape_problems(nodes, start, &parents, joins, &mut out);
    out.is_empty().then_some(start)
}

pub fn problems_json(p: &Problems) -> Value {
    Value::Array(
        p.iter()
            .map(|(node, message)| json!({ "node": node, "message": message }))
            .collect(),
    )
}

/// Published workflows, on or off, with a trigger naming a form `which` matches: id and name.
fn form_workflows(
    c: &Connection,
    which: &str,
    args: impl rusqlite::Params,
) -> rusqlite::Result<Vec<(i64, String)>> {
    c.prepare(&format!(
        "SELECT w.id, w.name FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE EXISTS (SELECT 1 FROM json_each(v.definition, '$.triggers') t
           WHERE json_extract(t.value, '$.type') = 'form_submitted'
             AND json_type(t.value, '$.formId') = 'integer' AND {which})
         ORDER BY w.name, w.id"
    ))?
    .query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))?
    .collect()
}

pub fn workflows_using_form(c: &Connection, form: i64) -> rusqlite::Result<Vec<(i64, String)>> {
    form_workflows(c, "json_extract(t.value, '$.formId') = ?1", [form])
}

/// Published workflows that start from a form that is no longer there.
pub fn workflows_missing_a_form(c: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    form_workflows(
        c,
        "NOT EXISTS (SELECT 1 FROM forms f
           WHERE f.id = json_extract(t.value, '$.formId') AND f.removed_at IS NULL)",
        [],
    )
}

// ---- Starting runs ---------------------------------------------------------------------

fn matches(t: &Value, workflow_id: i64, kind: &str, data: &Value) -> bool {
    match t["type"].as_str().unwrap_or("") {
        "contact_added" => {
            kind == "contact_added" && !matches!(data["source"].as_str(), Some("inbound" | "call"))
        }
        "call_missed" => kind == "call_missed",
        "website_visited" => kind == "website_visited",
        "call_ended" => {
            kind == "call_ended" && (t["voicemail"] != true || data["voicemail"] == true)
        }
        "tag_added" => {
            kind == "tag_added"
                && tag_of(&t["tag"]).is_some_and(|tag| {
                    data["tag"] == tag
                        || crate::web::tag_parts(&tag).any(|part| data["tag"] == part)
                })
        }
        "deal_moved" => {
            kind == "deal_moved" && t["stageId"].is_i64() && data["toStage"] == t["stageId"]
        }
        "deal_created" => {
            kind == "deal_created"
                && (t["stageId"].is_null() || data["stage"] == t["stageId"])
                && (t["pipelineId"].is_null() || data["pipeline"] == t["pipelineId"])
        }
        "form_submitted" => {
            kind == "form_submitted" && (t["formId"].is_null() || data["formId"] == t["formId"])
        }
        "started_by_hand" => kind == "started_by_hand" && data["workflowId"] == workflow_id,
        "daily" => kind == "daily" && data["workflowId"] == workflow_id,
        "webhook" => kind == "webhook" && data["workflowId"] == workflow_id,
        "contact_replied" => {
            kind == "contact_replied"
                && (t["word"].is_null()
                    || data["words"]
                        .as_array()
                        .is_some_and(|w| w.contains(&t["word"])))
                && match t["channel"].as_str().unwrap_or("any") {
                    "any" => true,
                    ch => data["channel"] == ch,
                }
        }
        booking @ ("booking_made" | "booking_moved" | "booking_cancelled" | "booking_ended"
        | "booking_no_show") => {
            kind == booking && (t["typeId"].is_null() || data["typeId"] == t["typeId"])
        }
        _ => false,
    }
}

/// `matches`, where a tag with a comma also needs the contact to have all it parts into by now.
fn happened(
    c: &Connection,
    contact_id: i64,
    t: &Value,
    workflow_id: i64,
    kind: &str,
    data: &Value,
) -> rusqlite::Result<bool> {
    if !matches(t, workflow_id, kind, data) {
        return Ok(false);
    }
    match tag_of(&t["tag"]) {
        Some(tag) if kind == "tag_added" && data["tag"] != tag => {
            Ok(db::tags_held(c, contact_id, &tag)?.0)
        }
        _ => Ok(true),
    }
}

/// Which of a version's triggers an event of this kind started the run by: the first that matches.
pub fn started_by(def: &Value, workflow_id: i64, kind: &str, data: &Value) -> Option<usize> {
    def["triggers"]
        .as_array()?
        .iter()
        .position(|t| matches(t, workflow_id, kind, data))
}

/// Starts every run an event triggers, inside the event's own transaction.
/// The one writer means the checks cannot race; unique (workflow, event) makes a
/// redelivered event start nothing.
pub fn start_runs(c: &Connection, event_id: i64, now: i64) -> rusqlite::Result<()> {
    let Some((kind, contact_id, data, actor, cause, depth)) = c
        .query_row(
            "SELECT type, contact_id, data, actor, cause, depth FROM events WHERE id = ?1",
            [event_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(());
    };
    let Some(contact_id) = contact_id else {
        return Ok(());
    };
    let data: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
    // An import never messages the list it brought in, nor does an actor this build doesn't
    // know, however many workflows later.
    let held = cause == "system" && actor != "schedule" && !actor.starts_with("workflow:")
        || c.query_row(
            // A step due before a restore may have led to this in the time it undid.
            "SELECT EXISTS (SELECT 1 FROM events e JOIN runs r ON r.id = e.cause_run_id
             WHERE e.id = ?1 AND (r.held = 1 OR r.due_at <=
               (SELECT CAST(value AS INTEGER) FROM settings WHERE key = ?2)))",
            params![event_id, RESTORED_AT],
            |r| r.get(0),
        )?;
    let released = release_waits(c, contact_id, &kind, &data, &cause, held, now)?;
    let live: Vec<(i64, i64, String, String)> = {
        // A booking that ended in a workflow's pause starts nobody there, however late it is told.
        let mut st = c.prepare_cached(
            "SELECT w.id, v.id, v.definition, w.settings FROM workflows w
             JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.state = 'on' AND w.paused_at IS NULL
               AND NOT (?1 = 'booking_ended' AND coalesce(w.resumed_at >=
                 (SELECT end_at FROM bookings WHERE id = json_extract(?2, '$.bookingId')), 0))
             ORDER BY w.id",
        )?;
        st.query_map(params![kind, data.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    for (workflow_id, version_id, definition, settings) in live {
        let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
        // Another workflow's step names the one it starts, whatever that one's triggers are.
        let mut hit = kind == "workflow_started" && data["workflowId"] == workflow_id;
        for t in def["triggers"].as_array().into_iter().flatten() {
            hit = hit || happened(c, contact_id, t, workflow_id, &kind, &data)?;
        }
        // A workflow never starts itself, whatever its triggers say. A post to its address
        // starts it once, by the post: not also by the contact it made.
        if !hit
            || actor == format!("workflow:{workflow_id}")
            || (kind != "webhook" && actor == format!("hook:{workflow_id}"))
        {
            continue;
        }
        let Some(start) = def["start"].as_str() else {
            continue;
        };
        // A missed call is a finished one too: one call starts a workflow once.
        if let Some(call) = data["call"].as_str()
            && c.prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM runs r JOIN events e ON e.id = r.event_id
                 WHERE r.workflow_id = ?1 AND r.contact_id = ?2 AND e.type IN ('call_missed', 'call_ended')
                   AND json_extract(e.data, '$.call') = ?3)",
            )?
            .query_row(params![workflow_id, contact_id, call], |r| r.get::<_, bool>(0))?
        {
            continue;
        }
        let reentry = serde_json::from_str::<Value>(&settings).is_ok_and(|s| s["reentry"] == true);
        // A run this very event moved on was still going when it happened, even if that ended it.
        let active: bool = released.contains(&workflow_id)
            || c.prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM runs WHERE workflow_id = ?1 AND contact_id = ?2
                 AND state IN ('running', 'waiting'))",
            )?
            .query_row(params![workflow_id, contact_id], |r| r.get::<_, bool>(0))?;
        if active && !reentry {
            continue;
        }
        // Each workflow has its own hourly cap, so one noisy workflow cannot starve the others.
        // A post taken in is under its own hourly limit already, and must not be lost here.
        let most = match kind.as_str() {
            "webhook" => crate::flowhook::PER_HOUR,
            _ => RUNS_PER_HOUR,
        };
        let last_hour: i64 = c
            .prepare_cached(
                "SELECT count(*) FROM runs WHERE workflow_id = ?1 AND started_at > ?2 AND state != 'refused'",
            )?
            .query_row(params![workflow_id, now - 60 * MINUTE], |r| r.get(0))?;
        let (running, here) = active_runs(c, workflow_id)?;
        // A refused start is kept as a run that never ran, so run history and Today can show it.
        // Workflows that start each other, by a step or a new deal, run once each in a chain.
        let again = matches!(kind.as_str(), "workflow_started" | "deal_created")
            && c.prepare_cached(
                "WITH RECURSIVE chain(run) AS (
                   SELECT cause_run_id FROM events WHERE id = ?1
                   UNION
                   SELECT e.cause_run_id FROM chain JOIN runs r ON r.id = chain.run
                   JOIN events e ON e.id = r.event_id)
                 SELECT EXISTS (SELECT 1 FROM chain JOIN runs r ON r.id = chain.run
                   WHERE r.workflow_id = ?2)",
            )?
            .query_row(params![event_id, workflow_id], |r| r.get::<_, bool>(0))?;
        let refused = if again {
            Some("it already ran in this chain")
        } else if depth > MAX_DEPTH {
            Some("too many workflows in a row")
        } else if last_hour >= most {
            Some(REFUSED_HOURLY)
        } else if here >= MAX_ACTIVE_WORKFLOW {
            Some(REFUSED_FULL)
        } else if running >= MAX_ACTIVE {
            Some(REFUSED_ACTIVE)
        } else {
            None
        };
        match refused {
            None => c.prepare_cached(
                "INSERT OR IGNORE INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at, booking_id, held)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?7, ?8, ?9)",
            )?
            .execute(params![workflow_id, version_id, contact_id, event_id, cause, start, now, data["bookingId"].as_i64(), held])?,
            Some(why) => c.prepare_cached(
                "INSERT OR IGNORE INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'refused', ?6, ?7, ?7, ?8)",
            )?
            .execute(params![workflow_id, version_id, contact_id, event_id, cause, start, now, why])?,
        };
    }
    Ok(())
}

/// The runs going on: of every workflow, and of this one.
fn active_runs(c: &Connection, workflow: i64) -> rusqlite::Result<(i64, i64)> {
    c.prepare_cached(
        "SELECT count(*), coalesce(sum(workflow_id = ?1), 0) FROM runs WHERE state IN ('running', 'waiting')",
    )?
    .query_row([workflow], |r| Ok((r.get(0)?, r.get(1)?)))
}

/// A higher number is held more tightly by the sender: an agent's messages wait for a person, a
/// stranger's are counted.
fn strictness(cause: &str) -> u8 {
    match cause {
        "person" => 0,
        "agent" => 3,
        "form" => 2,
        _ => 1,
    }
}

/// Moves on every wait of this contact's that the event answers, before it starts anything,
/// and says which workflows those runs are of.
/// The event's cause carries over when it is the stricter one, and so does being held, so an agent
/// or an import can never release a run into sending by itself. A wait past its limit has run out,
/// whether or not the scheduler has got to it, unless a pause stopped it from moving on.
fn release_waits(
    c: &Connection,
    contact_id: i64,
    kind: &str,
    data: &Value,
    cause: &str,
    held: bool,
    now: i64,
) -> rusqlite::Result<HashSet<i64>> {
    let mut released = HashSet::new();
    let waiting: Vec<(i64, i64, i64, String)> = {
        let mut st = c.prepare_cached(
            "SELECT id, workflow_id, version_id, node_id FROM runs
             WHERE contact_id = ?1 AND state = 'waiting' AND waiting_for = 'time' AND (due_at > ?2
               OR workflow_id IN (SELECT id FROM workflows WHERE paused_at IS NOT NULL))
             ORDER BY id",
        )?;
        st.query_map(params![contact_id, now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let undone = undone_since(c, now)?;
    // Many runs may stand on one version: it is read and parsed once.
    let mut versions: HashMap<i64, Value> = HashMap::new();
    for (id, workflow_id, version_id, node) in waiting {
        let def = match versions.entry(version_id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let text: String = c
                    .prepare_cached("SELECT definition FROM workflow_versions WHERE id = ?1")?
                    .query_row([version_id], |r| r.get(0))?;
                e.insert(serde_json::from_str(&text).unwrap_or(Value::Null))
            }
        };
        let n = &def["nodes"][&node];
        if n["type"] != "wait" || !happened(c, contact_id, &n["event"], workflow_id, kind, data)? {
            continue;
        }
        let Some(mut run) = load_run(c, id)? else {
            continue;
        };
        c.execute(
            "UPDATE run_steps SET state = 'done', ended_at = ?1, result = ?2, took = 'happened'
             WHERE run_id = ?3 AND node_id = ?4 AND state = 'waiting'",
            params![now, HAPPENED, id, node],
        )?;
        if strictness(cause) > strictness(&run.cause) {
            run.cause = cause.to_owned();
            c.execute(
                "UPDATE runs SET cause = ?1 WHERE id = ?2",
                params![cause, id],
            )?;
        }
        if held {
            c.execute("UPDATE runs SET held = 1 WHERE id = ?1", [id])?;
        }
        // Whatever the run's own cause, an AI reply after this is never sent by itself.
        if !matches!(cause, "person" | "inbound") {
            c.execute("UPDATE runs SET drafts_only = 1 WHERE id = ?1", [id])?;
        }
        run.due_at = undone.map_or(run.due_at, |at| at.min(run.due_at));
        advance(c, &run, &n["happened"], now)?;
        if let Some(at) = undone {
            hold_undone(c, "id", id, at)?;
        }
        released.insert(workflow_id);
    }
    Ok(released)
}

// ---- Running steps ---------------------------------------------------------------------

struct Run {
    id: i64,
    workflow_id: i64,
    contact_id: i64,
    deal_id: Option<i64>,
    cause: String,
    depth: i64,
    node_id: String,
    due_at: i64,
    definition: String,
    workflow_on: bool,
    workflow_paused: bool,
    /// Who caused the event that started the run.
    started_by: String,
}

fn load_run(c: &Connection, id: i64) -> rusqlite::Result<Option<Run>> {
    // What fell due in a pause is due when the pause ended, but one from before a restore stays so.
    c.query_row(
        "SELECT r.id, r.workflow_id, r.contact_id, e.deal_id, r.cause, e.depth, r.node_id,
                iif(r.due_at < w.resumed_at AND r.due_at > coalesce((SELECT CAST(value AS INTEGER)
                  FROM settings WHERE key = ?2), -1), w.resumed_at, r.due_at),
                v.definition, w.state = 'on', e.actor, w.paused_at IS NOT NULL
         FROM runs r JOIN events e ON e.id = r.event_id
         JOIN workflow_versions v ON v.id = r.version_id
         JOIN workflows w ON w.id = r.workflow_id
         WHERE r.id = ?1 AND r.due_at IS NOT NULL",
        params![id, RESTORED_AT],
        |r| {
            Ok(Run {
                id: r.get(0)?,
                workflow_id: r.get(1)?,
                contact_id: r.get(2)?,
                deal_id: r.get(3)?,
                cause: r.get(4)?,
                depth: r.get(5)?,
                node_id: r.get(6)?,
                due_at: r.get(7)?,
                definition: r.get(8)?,
                workflow_on: r.get(9)?,
                started_by: r.get(10)?,
                workflow_paused: r.get(11)?,
            })
        },
    )
    .optional()
}

/// The output a run follows from a step that ended this way: none while it waits, when it
/// failed and at a Stop. Steps recorded before `run_steps.took` are read through this too.
pub fn followed(kind: &str, state: &str, result: &str) -> Option<&'static str> {
    if kind == "web_request" && state == "failed" {
        return Some("failed");
    }
    // An alert that didn't reach someone holds up nothing.
    if kind == "alert_team" && state == "failed" {
        return Some("next");
    }
    if !matches!(state, "done" | "skipped") || kind == "stop" {
        return None;
    }
    if kind == "ai_reply" {
        return Some(if result.starts_with(HANDED) {
            "handoff"
        } else {
            "next"
        });
    }
    Some(match result {
        "yes" => "yes",
        "no" => "no",
        REPLIED => "replied",
        HAPPENED | HAD_TAG => "happened",
        _ => "next",
    })
}

fn record(
    c: &Connection,
    run: &Run,
    n: &Value,
    state: &str,
    result: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let ended = (state != "waiting").then_some(now);
    c.execute(
        "INSERT INTO run_steps (run_id, node_id, state, started_at, ended_at, late_ms, result, took)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run.id,
            run.node_id,
            state,
            now,
            ended,
            (now - run.due_at).max(0),
            result,
            followed(n["type"].as_str().unwrap_or(""), state, result)
        ],
    )?;
    Ok(())
}

fn end(c: &Connection, run_id: i64, state: &str, reason: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE runs SET state = ?1, end_reason = ?2, ended_at = ?3, due_at = NULL, waiting_for = NULL
         WHERE id = ?4",
        params![state, reason, now, run_id],
    )?;
    Ok(())
}

/// Archiving a contact ends their runs, so they hold no places and no alert goes out about
/// them. Restoring the contact starts none again.
pub fn archived(c: &Connection, contact: i64, now: i64) -> rusqlite::Result<()> {
    let runs: Vec<i64> = c
        .prepare_cached(
            "SELECT id FROM runs WHERE contact_id = ?1 AND state IN ('running', 'waiting')",
        )?
        .query_map([contact], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in runs {
        crate::alerts::stop(c, id, 0)?;
        crate::cx::hold_replies(c, id, 0)?;
        end(c, id, "stopped", "contact archived", now)?;
    }
    Ok(())
}

/// Moving or cancelling a booking ends the runs it started, so no follow-up chases a booking
/// that is no longer so.
pub fn booking_changed(
    c: &Connection,
    booking: i64,
    reason: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let runs: Vec<i64> = c
        .prepare_cached(
            "SELECT id FROM runs WHERE booking_id = ?1 AND state IN ('running', 'waiting')",
        )?
        .query_map([booking], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in runs {
        crate::cx::hold_replies(c, id, 0)?;
        end(c, id, "stopped", reason, now)?;
    }
    // A finished run's unsent message would chase it just the same.
    c.execute(
        "UPDATE messages INDEXED BY messages_deadline SET state = 'discarded'
         WHERE run_id IS NOT NULL AND state IN ('waiting', 'queued')
           AND (SELECT booking_id FROM runs WHERE id = messages.run_id) = ?1",
        [booking],
    )?;
    Ok(())
}

/// Ends whatever a no-show mark started, other workflows it set off included, and drops what they
/// had still to send, team alerts too. True when there was anything to end or drop.
pub fn no_show_undone(c: &Connection, booking: i64, now: i64) -> rusqlite::Result<bool> {
    // A finished run whose message is with the provider ends too: given back, it must not go.
    let runs: Vec<(i64, bool)> = c
        .prepare_cached(
            "WITH RECURSIVE led (id) AS (
               SELECT r.id FROM bookings b JOIN events e ON e.contact_id = b.contact_id
                 JOIN runs r ON r.event_id = e.id
               WHERE b.id = ?1 AND e.type = 'booking_no_show' AND json_extract(e.data, '$.bookingId') = ?1
               UNION
               SELECT r.id FROM led JOIN events e ON e.cause_run_id = led.id JOIN runs r ON r.event_id = e.id)
             SELECT r.id, r.state IN ('running', 'waiting')
                 OR EXISTS (SELECT 1 FROM messages m WHERE m.run_id = r.id AND m.state = 'sending')
             FROM led JOIN runs r ON r.id = led.id",
        )?
        .query_map([booking], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut ended = false;
    for (id, going) in runs {
        if going {
            crate::cx::hold_replies(c, id, 0)?;
            end(c, id, "stopped", "no-show undone", now)?;
        }
        let dropped = c.execute(
            "UPDATE messages SET state = 'discarded' WHERE run_id = ?1 AND state IN ('waiting', 'queued')",
            [id],
        )? + crate::alerts::stop(c, id, 0)?;
        ended |= going || dropped > 0;
    }
    Ok(ended)
}

/// Whether the contact booking ends this workflow's runs: off unless a person turned it on.
pub fn stops_on_booking(settings: &str) -> bool {
    serde_json::from_str::<Value>(settings).is_ok_and(|s| s["stopOnBooking"] == true)
}

/// A contact booked: ends their runs of every workflow set to stop then, and drops what those
/// had still to send. Called before the booking's own event, so it never ends a run that starts;
/// a run waiting for just this booking goes on by its own line.
pub fn booked(c: &Connection, contact: i64, data: &Value, now: i64) -> rusqlite::Result<()> {
    let runs: Vec<(i64, i64, bool, String, String, String)> = c
        .prepare_cached(
            "SELECT r.id, r.workflow_id, r.state IN ('running', 'waiting'), coalesce(r.node_id, ''),
                    v.definition, w.settings
             FROM runs r JOIN workflows w ON w.id = r.workflow_id
             JOIN workflow_versions v ON v.id = r.version_id
             WHERE r.contact_id = ?1 AND w.settings LIKE '%stopOnBooking%'
               AND (r.state IN ('running', 'waiting')
                 OR EXISTS (SELECT 1 FROM messages m WHERE m.run_id = r.id AND m.state = 'queued'))",
        )?
        .query_map([contact], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, workflow, active, node, definition, settings) in runs {
        if !stops_on_booking(&settings) {
            continue;
        }
        if active {
            let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
            if matches(
                &def["nodes"][&node]["event"],
                workflow,
                "booking_made",
                data,
            ) {
                continue;
            }
            crate::cx::hold_replies(c, id, 0)?;
            end(c, id, "stopped", "they booked", now)?;
        }
        c.execute(
            "UPDATE messages SET state = 'discarded' WHERE run_id = ?1 AND state IN ('waiting', 'queued')",
            [id],
        )?;
    }
    Ok(())
}

/// When the booking a run is about starts, while it is still booked.
fn booking_start(c: &Connection, run_id: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT b.start_at FROM runs r JOIN bookings b ON b.id = r.booking_id
         WHERE r.id = ?1 AND b.cancelled_at IS NULL",
        [run_id],
        |r| r.get(0),
    )
    .optional()
}

const BOOKING_BEGUN: &str = "booking started";
const BEGUN_STEP: &str = "The booking had started";

/// Messages written for before a booking that has now begun: dropped, and a run waiting on one
/// for a person moves on.
fn drop_late_messages(c: &Connection, now: i64) -> rusqlite::Result<()> {
    let late: Vec<(i64, i64, String, bool)> = c
        .prepare_cached(
            "SELECT id, run_id, node_id, state = 'waiting' FROM messages
             WHERE run_id IS NOT NULL AND state IN ('waiting', 'queued') AND booking_at <= ?1
             LIMIT ?2",
        )?
        .query_map(params![now, BATCH as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, run, node, waiting) in late {
        c.execute(
            "UPDATE messages SET state = 'discarded' WHERE id = ?1",
            [id],
        )?;
        if waiting {
            release(c, run, &node, "skipped", BEGUN_STEP, now)?;
        }
    }
    Ok(())
}

/// Moves on after a node has just run. A version that loops back (only a hand-edited one
/// can) ends the run, or it would never end.
fn advance(c: &Connection, run: &Run, next: &Value, now: i64) -> rusqlite::Result<()> {
    if let Some(to) = next.as_str()
        && recorded(c, run.id, to)?
    {
        return end(c, run.id, "failed", "bad step", now);
    }
    move_to(c, run, next, now)
}

fn move_to(c: &Connection, run: &Run, next: &Value, now: i64) -> rusqlite::Result<()> {
    match next.as_str() {
        Some(next) => {
            // The next step is due when this one was, not when the scheduler got to it, so a
            // send after a wait that HighWest slept through still counts as late (6.3.8).
            c.execute(
                "UPDATE runs SET node_id = ?1, state = 'running', waiting_for = NULL, due_at = ?2, attempt = 0
                 WHERE id = ?3",
                params![next, run.due_at.min(now), run.id],
            )?;
        }
        None => end(c, run.id, "done", "finished", now)?,
    }
    Ok(())
}

fn recorded(c: &Connection, run_id: i64, node: &str) -> rusqlite::Result<bool> {
    c.prepare_cached("SELECT EXISTS (SELECT 1 FROM run_steps WHERE run_id = ?1 AND node_id = ?2)")?
        .query_row(params![run_id, node], |r| r.get(0))
}

/// The run's own deal. A run with none takes the contact's latest open deal in the pipeline of
/// the stage asked about, never another's.
fn deal_of(c: &Connection, run: &Run, stage: i64) -> rusqlite::Result<Option<db::Deal>> {
    if let Some(id) = run.deal_id {
        return db::deal(c, id);
    }
    open_deal(c, run.contact_id, Some(stage))
}

/// The contact's open deal that changed last, in the pipeline of `stage` when one is given.
fn open_deal(
    c: &Connection,
    contact: i64,
    stage: Option<i64>,
) -> rusqlite::Result<Option<db::Deal>> {
    let id: Option<i64> = c
        .query_row(
            "SELECT id FROM deals WHERE contact_id = ?1 AND closed_at IS NULL
               AND (?2 IS NULL OR stage_id IN (SELECT id FROM stages WHERE pipeline_id =
                 (SELECT pipeline_id FROM stages WHERE id = ?2)))
             ORDER BY updated_at DESC, id DESC LIMIT 1",
            params![contact, stage],
            |r| r.get(0),
        )
        .optional()?;
    id.map_or(Ok(None), |id| db::deal(c, id))
}

/// Whether the conditions of an "If" step or a daily trigger hold for a contact. Without a run,
/// the deal's stage and saved values are not there to ask about.
fn when_holds(
    c: &Connection,
    run: Option<&Run>,
    contact: &db::Contact,
    when: &Value,
    now: i64,
) -> rusqlite::Result<bool> {
    let (conds, all) = match when["all"].as_array() {
        Some(conds) => (conds.as_slice(), true),
        None => (when["any"].as_array().map_or(&[][..], Vec::as_slice), false),
    };
    let mut yes = all;
    for cond in conds {
        let held = holds(c, run, contact, cond, now)?;
        yes = if all { yes && held } else { yes || held };
    }
    Ok(yes)
}

fn holds(
    c: &Connection,
    run: Option<&Run>,
    contact: &db::Contact,
    cond: &Value,
    now: i64,
) -> rusqlite::Result<bool> {
    let op = cond["op"].as_str().unwrap_or("");
    Ok(match cond["field"].as_str().unwrap_or("") {
        "tag" => {
            let tag = tag_of(&cond["value"]).unwrap_or_default();
            let (all, any) = db::tags_held(c, contact.id, &tag)?;
            if op == "has" { all } else { !any }
        }
        "email" => contact.email.is_some() == (op == "set"),
        "phone" => contact.phone.is_some() == (op == "set"),
        "owner" if op != "is" => contact.owner_email.is_some() == (op == "set"),
        "opted_out" => {
            let out = |channel: &str, address: &Option<String>| match address {
                Some(a) => crate::inbox::opted_out(c, channel, a),
                None => Ok(false),
            };
            match op {
                "email" => out("email", &contact.email)?,
                "text" => out("text", &contact.phone)?,
                _ => {
                    (out("email", &contact.email)? || out("text", &contact.phone)?) == (op == "any")
                }
            }
        }
        "trigger" => match run {
            Some(run) => {
                let kind: String = c.query_row(
                    "SELECT e.type FROM runs r JOIN events e ON e.id = r.event_id WHERE r.id = ?1",
                    [run.id],
                    |r| r.get(0),
                )?;
                (cond["value"] == kind) == (op == "is")
            }
            None => false,
        },
        "owner" => {
            let owner = contact.owner_email.as_deref().unwrap_or("");
            owner.eq_ignore_ascii_case(cond["value"].as_str().unwrap_or(""))
        }
        "deal_stage" => match run {
            Some(run) => deal_of(c, run, cond["value"].as_i64().unwrap_or(0))?
                .is_some_and(|d| cond["value"] == d.stage_id),
            None => false,
        },
        "text_consent" => (contact.text_consent == "yes") == (op == "yes"),
        // The run's own booking, else their latest one that has started.
        "no_show" => {
            let missed: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM bookings WHERE no_show_at IS NOT NULL AND id = coalesce(
                   (SELECT booking_id FROM runs WHERE id = ?1),
                   (SELECT id FROM bookings WHERE contact_id = ?2 AND kind = 'booking'
                      AND cancelled_at IS NULL AND start_at <= ?3 ORDER BY start_at DESC, id DESC LIMIT 1)))",
                params![run.map(|r| r.id), contact.id, now],
                |r| r.get(0),
            )?;
            missed == (op == "yes")
        }
        "value" => match run {
            Some(run) => webstep::holds(c, run.id, cond)?,
            None => false,
        },
        "custom" => match (cond["valueFrom"].as_str(), run) {
            (None, _) => fields::holds(c, contact.id, cond)?,
            (Some(_), None) => false,
            (Some(from), Some(run)) => {
                let posted = webstep::run_values(c, run.id)?.remove(from);
                let posted = posted.as_deref().unwrap_or("").trim();
                // A value the post left out is like nothing, so it is never taken for a repeat.
                if posted.is_empty() {
                    return Ok(op == "not");
                }
                // As the field would keep it: a day of a timestamp, or "yes" for "true".
                let kept = fields::by_key(c, cond["name"].as_str().unwrap_or(""))?
                    .and_then(|f| f.read(fields::day_of(&f, posted)).ok());
                let mut cond = cond.clone();
                cond["value"] = kept.unwrap_or_else(|| posted.to_owned()).into();
                fields::holds(c, contact.id, &cond)?
            }
        },
        // An automatic reply is not one: the same test that keeps it from ending a run. What they
        // wrote in an old account that moved in counts, at the time they wrote it there.
        "reply" => {
            let since = now - cond["value"].as_i64().unwrap_or(0) * DAY;
            let wrote: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE contact_id = ?1 AND direction = 'in'
                 AND (state = 'received' OR moved = 1) AND sender_checked = 1 AND auto_reply IS NULL
                 AND created_at > ?2)",
                params![contact.id, since],
                |r| r.get(0),
            )?;
            wrote == (op == "some")
        }
        _ => false,
    })
}

/// Executes a run's current node in one savepoint: its change, its `run_steps` row and the
/// move to the next node are kept together or not at all.
fn step(outer: &mut rusqlite::Transaction<'_>, run_id: i64, now: i64) -> rusqlite::Result<()> {
    let tx = outer.savepoint()?;
    let Some(run) = load_run(&tx, run_id)? else {
        // Due but its version, workflow or event is gone: end it, or every pass takes it again.
        end(&tx, run_id, "failed", "bad step", now)?;
        return tx.commit();
    };
    if run.due_at > now || run.workflow_paused {
        return Ok(());
    }
    if !run.workflow_on {
        end(&tx, run.id, "stopped", "turned off", now)?;
        return tx.commit();
    }
    let def: Value = serde_json::from_str(&run.definition).unwrap_or(Value::Null);
    let n = &def["nodes"][&run.node_id];
    let prior: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT state, result FROM run_steps WHERE run_id = ?1 AND node_id = ?2",
            params![run.id, run.node_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match prior {
        // A node already recorded is never applied twice: only its outcome is followed again.
        Some((state, result)) if state == "done" || state == "skipped" => {
            let kind = n["type"].as_str().unwrap_or("");
            match followed(kind, &state, result.as_deref().unwrap_or("")) {
                Some(key) => move_to(&tx, &run, &n[key], now)?,
                None => end(&tx, run.id, "done", "stopped by a step", now)?,
            }
        }
        Some((state, _)) if state == "waiting" && n["type"] == "wait" => {
            if !n["before"].is_null() {
                // Woken late: still worth doing until the booking starts, never after.
                let Some(start) = booking_start(&tx, run.id)?.filter(|start| *start > now) else {
                    tx.execute(
                        "UPDATE run_steps SET state = 'skipped', ended_at = ?1, result = ?2
                         WHERE run_id = ?3 AND node_id = ?4",
                        params![now, BEGUN_STEP, run.id, run.node_id],
                    )?;
                    end(&tx, run.id, "stopped", BOOKING_BEGUN, now)?;
                    return tx.commit();
                };
                if let Some(ms) = duration_ms(&n["before"])
                    && missed_in_pause(&tx, run.id, start - ms)?
                {
                    miss(&tx, &run, n, start - ms, now)?;
                    return tx.commit();
                }
                tx.execute(
                    "UPDATE runs SET booking_by = ?1 WHERE id = ?2",
                    params![start, run.id],
                )?;
            }
            // Woken after its window closed: it waits for the next one.
            if !n["windowEnd"].is_null()
                && let Some(next) = wait_until(n, &zone_of(&tx)?, now).filter(|at| *at > now)
            {
                tx.execute(
                    "UPDATE runs SET due_at = ?1 WHERE id = ?2",
                    params![next, run.id],
                )?;
                return tx.commit();
            }
            tx.execute(
                "UPDATE run_steps SET state = 'done', ended_at = ?1, late_ms = ?2, took = 'next'
                 WHERE run_id = ?3 AND node_id = ?4",
                params![now, (now - run.due_at).max(0), run.id, run.node_id],
            )?;
            advance(&tx, &run, &n["next"], now)?;
        }
        Some(_) => {
            // Waiting for a person, or failed: not the scheduler's to move.
            tx.execute("UPDATE runs SET due_at = NULL WHERE id = ?1", [run.id])?;
        }
        None => execute(&tx, &run, n, now)?,
    }
    tx.commit()
}

fn zone_of(c: &Connection) -> rusqlite::Result<String> {
    Ok(db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into()))
}

/// When a wait for a time of day ends, on the business clock.
fn wait_until(n: &Value, zone: &str, now: i64) -> Option<i64> {
    let from = time_of_day(&n["until"])?;
    let days = DAYS.map(|d| on_day(&n["days"], d));
    time::next_window_ms(now, zone, days, from, time_of_day(&n["windowEnd"]))
}

/// Who a new task or deal is for: the person the step names or the contact's owner, else its
/// fallback, else nobody.
fn assignee(c: &Connection, contact: &db::Contact, n: &Value) -> rusqlite::Result<Option<String>> {
    let first = n["owner"].as_str().or(contact.owner_email.as_deref());
    for who in [first, n["fallback"].as_str()].into_iter().flatten() {
        if db::owner_known(c, Some(who))? {
            return Ok(Some(who.to_owned()));
        }
    }
    Ok(None)
}

/// Adds the contact's opt-outs a step asks for, or says why it did nothing. It lifts none.
fn opt_out(
    c: &Connection,
    contact: &db::Contact,
    channel: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<&'static str> {
    let (mut had, mut added) = (false, false);
    for (one, address) in [("email", &contact.email), ("text", &contact.phone)] {
        if let Some(address) = address
            && (channel == one || channel == "both")
        {
            had = true;
            added |= crate::inbox::add_opt_out(c, Some(contact.id), one, address, actor, now)?;
        }
    }
    Ok(match (had, added) {
        (_, true) => "",
        (true, false) => "Already opted out",
        (false, false) => "No address to opt out",
    })
}

/// Stops the contact's runs of another workflow as a person would, and says when there were none.
fn stop_others(
    c: &Connection,
    contact: i64,
    workflow: i64,
    own: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<&'static str> {
    if workflow == own {
        return Ok("A workflow can't stop itself");
    }
    let runs: Vec<i64> = c
        .prepare_cached(
            "SELECT id FROM runs r WHERE contact_id = ?1 AND workflow_id = ?2
               AND (state IN ('running', 'waiting')
                 OR EXISTS (SELECT 1 FROM messages m WHERE m.run_id = r.id AND m.state = 'queued')
                 OR EXISTS (SELECT 1 FROM team_alerts a WHERE a.run_id = r.id AND a.state = 'queued'))",
        )?
        .query_map([contact, workflow], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &runs {
        stop_run(c, *id, actor, now)?;
    }
    Ok(if runs.is_empty() {
        "It wasn't running for them"
    } else {
        ""
    })
}

/// Starts the contact in another workflow, or says why not. It is an event like any other, so the
/// same limits hold: re-entry, the hourly cap, and no workflow twice in one chain.
fn start_other(
    c: &Connection,
    run: &Run,
    workflow: i64,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<String> {
    if workflow == run.workflow_id {
        return Ok("A workflow can't start itself".into());
    }
    let Some((state, paused, live)) = c
        .query_row(
            "SELECT w.state, w.paused_at IS NOT NULL, v.definition FROM workflows w
             LEFT JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.id = ?1 AND w.deleted_at IS NULL",
            [workflow],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok("That workflow is gone".into());
    };
    let Some(live) = live.filter(|_| state == "on") else {
        return Ok("That workflow is off".into());
    };
    if paused {
        return Ok("That workflow is paused".into());
    }
    let def: Value = serde_json::from_str(&live).unwrap_or(Value::Null);
    if let Ok((nodes, start)) = steps_of(&def)
        && unasked(&Value::Null, nodes, start)
            .iter()
            .any(|id| nodes[*id]["type"] == "ai_reply")
    {
        return Ok("It answers a reply, so a workflow can't start it".into());
    }
    let booking: Option<i64> =
        c.query_row("SELECT booking_id FROM runs WHERE id = ?1", [run.id], |r| {
            r.get(0)
        })?;
    if booking.is_none() && crate::alerts::booked(&def) {
        return Ok("It needs a booking".into());
    }
    let event = db::event(
        c,
        "workflow_started",
        run.contact_id,
        run.deal_id,
        // The booking goes along, so cancelling it stops this run too.
        json!({ "workflowId": workflow, "bookingId": booking }).to_string(),
        by,
        now,
    )?;
    let refused: Option<Option<String>> = c
        .query_row(
            "SELECT iif(state = 'refused', end_reason, '') FROM runs
             WHERE workflow_id = ?1 AND event_id = ?2",
            params![workflow, event],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match refused {
        None => "They are already in it".into(),
        Some(why) => match why.unwrap_or_default() {
            why if why.is_empty() => why,
            why => format!("Not started: {why}"),
        },
    })
}

fn execute(c: &Connection, run: &Run, n: &Value, now: i64) -> rusqlite::Result<()> {
    let Some(contact) = db::contact(c, run.contact_id)? else {
        return end(c, run.id, "stopped", "contact deleted", now);
    };
    let actor = format!("workflow:{}", run.workflow_id);
    let by = Origin {
        actor: &actor,
        cause: &run.cause,
        run_id: Some(run.id),
        depth: run.depth + 1,
    };
    let zone = zone_of(c)?;
    let def: Value = serde_json::from_str(&run.definition).unwrap_or(Value::Null);
    let filled = webstep::with_values(c, run.id, &def, n)?;
    let n: &Value = &filled;
    match n["type"].as_str().unwrap_or("") {
        "wait" if !n["before"].is_null() => wait_before_booking(c, run, n, now),
        "web_request" => {
            record(c, run, n, "waiting", "", now)?;
            // The worker moves the run on (see `web_done`).
            c.execute(
                "UPDATE runs SET state = 'waiting', waiting_for = NULL, due_at = NULL, attempt = 0 WHERE id = ?1",
                [run.id],
            )?;
            webstep::queue(c, run.id, run.workflow_id, &run.node_id, n, run.due_at, now)
        }
        "ai_reply" => {
            record(c, run, n, "waiting", "", now)?;
            let goal = n["goal"].as_str().unwrap_or("");
            crate::cx::ask_for(c, run.id, &run.node_id, run.contact_id, goal, run.due_at)?;
            // Cx Agent moves the run on (see `answered`).
            c.execute(
                "UPDATE runs SET state = 'waiting', waiting_for = NULL, due_at = NULL, attempt = 0 WHERE id = ?1",
                [run.id],
            )?;
            Ok(())
        }
        "wait" => {
            if n["event"]["type"] == "tag_added" && n["event"]["already"] == true {
                let tag = json!({ "field": "tag", "op": "has", "value": n["event"]["tag"] });
                if holds(c, Some(run), &contact, &tag, now)? {
                    record(c, run, n, "done", HAD_TAG, now)?;
                    return advance(c, run, &n["happened"], now);
                }
            }
            let reply = duration_ms(&n["reply"]);
            // A wait for something to happen gives up at its limit.
            let length = duration_ms(&n["for"]).or_else(|| duration_ms(&n["limit"]));
            // One due before a restore ends when it did in the time that was undone.
            let from = match restored_at(c)? {
                Some(at) if run.due_at <= at => run.due_at,
                _ => now,
            };
            let until = match reply.or(length) {
                Some(ms) => Some(from + ms),
                None => wait_until(n, &zone, from),
            };
            let Some(until) = until else {
                record(c, run, n, "failed", "This wait can't be read", now)?;
                return end(c, run.id, "failed", "bad step", now);
            };
            if until <= now {
                record(c, run, n, "done", OPEN_NOW, now)?;
                return advance(c, run, &n["next"], now);
            }
            record(c, run, n, "waiting", "", now)?;
            // Until they reply or something happens: that moves the run on (see `replied` and
            // `release_waits`); at `until` it gives up.
            c.execute(
                "UPDATE runs SET state = 'waiting', waiting_for = ?1, due_at = ?2, attempt = 0 WHERE id = ?3",
                params![if reply.is_some() { "reply" } else { "time" }, until, run.id],
            )?;
            Ok(())
        }
        "if" => {
            let yes = when_holds(c, Some(run), &contact, &n["when"], now)?;
            let branch = if yes { "yes" } else { "no" };
            record(c, run, n, "done", branch, now)?;
            advance(c, run, &n[branch], now)
        }
        "stop" => {
            record(c, run, n, "done", "", now)?;
            end(c, run.id, "done", "stopped by a step", now)
        }
        kind @ ("add_tag" | "remove_tag") => {
            let (tag, add) = (tag_of(&n["tag"]).unwrap_or_default(), kind == "add_tag");
            let tags = if !add {
                db::tags_to_remove(c, contact.id, &tag)?
            } else if db::tag_in_use(c, &tag)? {
                vec![tag]
            } else {
                crate::web::tag_parts(&tag).collect()
            };
            for tag in &tags {
                db::tag_contact_in(c, contact.id, tag, add, &by, now)?;
            }
            record(c, run, n, "done", "", now)?;
            advance(c, run, &n["next"], now)
        }
        "add_note" if blank(&n["body"]) => outcome(c, run, n, "The note came out empty", now),
        "create_deal"
            if n["ifOpen"] == "move"
                && let Some(deal) = open_deal(c, contact.id, n["stageId"].as_i64())? =>
        {
            let stage = n["stageId"].as_i64().unwrap_or(0);
            if deal.stage_id == stage {
                return outcome(c, run, n, "Their open deal is already in this stage", now);
            }
            match db::move_deal_in(c, deal.id, stage, None, None, &by, now)? {
                db::MoveResult::Yes => {
                    record(c, run, n, "done", MOVED, now)?;
                    advance(c, run, &n["next"], now)
                }
                _ => outcome(c, run, n, "The stage is gone", now),
            }
        }
        "add_task" | "create_deal" if blank(&n["title"]) => {
            outcome(c, run, n, "The title came out empty", now)
        }
        "add_note" => {
            db::add_note_in(c, contact.id, n["body"].as_str().unwrap_or(""), &actor, now)?;
            record(c, run, n, "done", "", now)?;
            advance(c, run, &n["next"], now)
        }
        "add_task" => {
            // With no due date the task is due today, so it shows on Today.
            let days = n["dueInDays"].as_i64().unwrap_or(0);
            let due = time::date_at_ms(now, &zone)
                .ok()
                .and_then(|d| d.checked_add(jiff::Span::new().days(days)).ok())
                .map(time::date_string)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let task = db::NewTask {
                title: n["title"].as_str().unwrap_or("").trim().to_owned(),
                due_date: Some(due),
                owner_email: assignee(c, &contact, n)?,
                body: n["body"].as_str().unwrap_or("").trim().to_owned(),
            };
            db::add_task_inner(c, contact.id, None, &task, &actor, now)?;
            record(c, run, n, "done", "", now)?;
            advance(c, run, &n["next"], now)
        }
        "move_deal" => {
            let to = n["stageId"].as_i64().unwrap_or(0);
            let result = match deal_of(c, run, to)? {
                None if db::stage(c, to)?.is_none() => "The stage is gone",
                None => "No open deal",
                Some(deal) => {
                    let stage = n["stageId"].as_i64().unwrap_or(0);
                    if deal.stage_id == stage {
                        "Already there"
                    } else {
                        match db::move_deal_in(c, deal.id, stage, None, None, &by, now)? {
                            db::MoveResult::Yes => "",
                            _ => "The stage is gone",
                        }
                    }
                }
            };
            outcome(c, run, n, result, now)
        }
        "assign_owner" => {
            let owner = n["owner"].as_str().unwrap_or("");
            let result = if contact.owner_email.as_deref() == Some(owner) {
                "Already theirs"
            } else {
                let same = db::NewContact {
                    first_name: contact.first_name.clone(),
                    last_name: contact.last_name.clone(),
                    email: contact.email.clone(),
                    phone: contact.phone.clone(),
                    company: contact.company.clone(),
                };
                match db::update_contact(c, contact.id, &same, Some(owner), &actor, now)? {
                    db::UpdateResult::Yes => "",
                    db::UpdateResult::OwnerUnknown => "That person is gone",
                    // Nothing else about the contact changes, so nothing else can refuse it.
                    _ => return Err(rusqlite::Error::InvalidQuery),
                }
            };
            outcome(c, run, n, result, now)
        }
        "update_field" => {
            const SAME: &str = "It already has this value";
            let mut set = false;
            // Each field that was not set, and why.
            let mut left: Vec<(String, &str)> = Vec::new();
            for (row, typed) in field_rows(n).zip(field_rows(&def["nodes"][&run.node_id])) {
                let key = row["field"].as_str().unwrap_or("");
                let value = row["value"].as_str().unwrap_or("");
                let field = fields::by_key(c, key)?;
                let name = field.as_ref().map_or(key, |f| &f.name).to_owned();
                let result = match field.map(|f| (f.read(fields::day_of(&f, value)), f)) {
                    None => "The field is archived",
                    Some((Err(_), _)) => "The field can't hold this value",
                    Some((Ok(v), _)) if v.is_empty() => "The value came out empty",
                    Some((Ok(v), field)) => {
                        let typed = typed["value"].as_str().unwrap_or("");
                        let trusted = !webstep::uses_saved(&def, typed);
                        if fields::set(c, contact.id, &[(field, v)], &actor, trusted, now)? {
                            set = true;
                            continue;
                        }
                        SAME
                    }
                };
                left.push((name, result));
            }
            let failed = || left.iter().filter(|(_, why)| *why != SAME);
            if !set {
                let why = failed()
                    .next()
                    .or(left.first())
                    .map_or(SAME, |(_, why)| *why);
                return outcome(c, run, n, why, now);
            }
            let not_set: Vec<String> = failed()
                .map(|(name, why)| format!("Not set: {name}. {why}"))
                .collect();
            let said: String = not_set.join(". ").chars().take(200).collect();
            record(c, run, n, "done", &said, now)?;
            advance(c, run, &n["next"], now)
        }
        "create_deal" => {
            // A step published in another currency keeps making its deals as stored; only saving
            // it again turns it to dollars.
            let deal = db::NewDeal {
                contact_id: contact.id,
                title: n["title"].as_str().unwrap_or("").trim().to_owned(),
                value_cents: n["valueCents"].as_i64().unwrap_or(0),
                currency: n["currency"].as_str().unwrap_or("USD").to_owned(),
                stage_id: n["stageId"].as_i64().unwrap_or(0),
                owner_email: assignee(c, &contact, n)?,
            };
            let result = match db::add_deal_in(c, &deal, &by, now)? {
                db::DealWrite::Yes(_) => "",
                db::DealWrite::StageMissing => "The stage is gone",
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            outcome(c, run, n, result, now)
        }
        "opt_out" => {
            let channel = n["channel"].as_str().unwrap_or("");
            let result = opt_out(c, &contact, channel, &actor, now)?;
            outcome(c, run, n, result, now)
        }
        "stop_workflow" => {
            let other = n["workflowId"].as_i64().unwrap_or(0);
            let result = stop_others(c, contact.id, other, run.workflow_id, &actor, now)?;
            outcome(c, run, n, result, now)
        }
        "start_workflow" => {
            let other = n["workflowId"].as_i64().unwrap_or(0);
            let result = start_other(c, run, other, &by, now)?;
            outcome(c, run, n, &result, now)
        }
        "alert_team" | "send_email" | "send_text" if past_its_moment(c, run.id, now)? => {
            outcome(c, run, n, PAUSED_PAST, now)
        }
        "alert_team" => {
            let why = crate::alerts::step(
                c,
                run.id,
                &run.node_id,
                &run.cause,
                run.due_at,
                n,
                &contact,
                now,
            )?;
            outcome(c, run, n, why.unwrap_or(""), now)?;
            if why.is_none() {
                crate::alerts::tell(c, run.id, &run.node_id)?;
            }
            Ok(())
        }
        kind @ ("send_email" | "send_text") => {
            use crate::send::StepOutcome;
            let wrote = crate::send::step_message(
                c,
                if kind == "send_text" { "text" } else { "email" },
                run.id,
                run.workflow_id,
                &run.cause,
                run.due_at,
                &run.node_id,
                n,
                &contact,
                now,
            )?;
            c.execute(
                "UPDATE messages SET booking_at = (SELECT booking_by FROM runs WHERE id = ?1)
                 WHERE run_id = ?1 AND node_id = ?2",
                params![run.id, run.node_id],
            )?;
            match wrote {
                StepOutcome::Skipped(why) => {
                    record(c, run, n, "skipped", why, now)?;
                    advance(c, run, &n["next"], now)
                }
                StepOutcome::Queued => {
                    record(c, run, n, "done", "Queued", now)?;
                    advance(c, run, &n["next"], now)
                }
                StepOutcome::Waiting => {
                    // A person started this run and an agent's change released a wait in it:
                    // the sender's "agent" would read as "this address is an agent's".
                    if run.cause == "agent" && run.started_by.starts_with("person:") {
                        c.execute(
                            "UPDATE messages SET waiting_reason = NULL
                             WHERE run_id = ?1 AND node_id = ?2 AND waiting_reason = 'agent'
                               AND NOT (channel = 'email' AND (SELECT email_from_agent FROM contacts WHERE id = ?3))",
                            params![run.id, run.node_id, contact.id],
                        )?;
                    }
                    record(c, run, n, "waiting", "Waiting for a person on Today", now)?;
                    c.execute(
                        "UPDATE runs SET state = 'waiting', waiting_for = 'person', due_at = NULL WHERE id = ?1",
                        [run.id],
                    )?;
                    Ok(())
                }
            }
        }
        _ => {
            record(c, run, n, "failed", "This step isn't available", now)?;
            end(c, run.id, "failed", "bad step", now)
        }
    }
}

/// "Wait until before the booking": ends the run when the booking is gone, has started, or was
/// made inside the wait, so nothing meant for beforehand goes late.
fn wait_before_booking(c: &Connection, run: &Run, n: &Value, now: i64) -> rusqlite::Result<()> {
    let Some(ms) = duration_ms(&n["before"]) else {
        record(c, run, n, "failed", "This wait can't be read", now)?;
        return end(c, run.id, "failed", "bad step", now);
    };
    // A start already past waits for a moment already past, and ends as a late wake does.
    let (why, reason) = match booking_start(c, run.id)? {
        None => ("There is no booking", "no booking"),
        Some(start) if start > now && missed_in_pause(c, run.id, start - ms)? => {
            return miss(c, run, n, start - ms, now);
        }
        Some(start) if start - ms <= run.due_at => (
            "Booked too close to the start",
            "booked too close to the start",
        ),
        Some(start) => {
            record(c, run, n, "waiting", "", now)?;
            c.execute(
                "UPDATE runs SET state = 'waiting', waiting_for = 'time', due_at = ?1, attempt = 0 WHERE id = ?2",
                params![start - ms, run.id],
            )?;
            return Ok(());
        }
    };
    record(c, run, n, "skipped", why, now)?;
    end(c, run.id, "stopped", reason, now)
}

const PAUSED_PAST: &str = "Its time passed while the workflow was paused";

/// Whether a moment before a booking came and went for this run while its workflow was paused.
fn missed_in_pause(c: &Connection, run: i64, moment: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT r.started_at < ?2 AND ?2 <= coalesce(w.resumed_at, 0)
         FROM runs r JOIN workflows w ON w.id = r.workflow_id WHERE r.id = ?1",
        params![run, moment],
        |r| r.get(0),
    )
}

/// Goes on past a wait whose moment was missed: what it was for is written for a moment already
/// gone, so no message of it goes, up to the next such wait.
fn miss(c: &Connection, run: &Run, n: &Value, moment: i64, now: i64) -> rusqlite::Result<()> {
    // The wait may have begun already.
    let begun = c.execute(
        "UPDATE run_steps SET state = 'skipped', ended_at = ?1, result = ?2
         WHERE run_id = ?3 AND node_id = ?4",
        params![now, PAUSED_PAST, run.id, run.node_id],
    )?;
    if begun == 0 {
        record(c, run, n, "skipped", PAUSED_PAST, now)?;
    }
    c.execute(
        "UPDATE runs SET booking_by = ?1 WHERE id = ?2",
        params![moment, run.id],
    )?;
    advance(c, run, &n["next"], now)
}

/// Whether this run is past a moment before its booking that a pause made it miss.
fn past_its_moment(c: &Connection, run: i64, now: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM runs r JOIN bookings b ON b.id = r.booking_id
         WHERE r.id = ?1 AND r.booking_by <= ?2 AND b.start_at > ?2)",
        params![run, now],
        |r| r.get(0),
    )
}

/// Records a step that did its work, or why it was skipped, and moves on.
fn outcome(c: &Connection, run: &Run, n: &Value, why: &str, now: i64) -> rusqlite::Result<()> {
    let state = if why.is_empty() { "done" } else { "skipped" };
    record(c, run, n, state, why, now)?;
    advance(c, run, &n["next"], now)
}

/// A step whose transaction failed changed nothing. Try again a minute later, then fail.
fn retry_or_fail(c: &Connection, run_id: i64, now: i64) -> rusqlite::Result<()> {
    let attempt: Option<i64> = c
        .query_row(
            "UPDATE runs SET attempt = attempt + 1, due_at = ?1
             WHERE id = ?2 AND due_at IS NOT NULL RETURNING attempt",
            params![now + MINUTE, run_id],
            |r| r.get(0),
        )
        .optional()?;
    if attempt.is_some_and(|a| a >= MAX_ATTEMPTS) {
        // Best effort: the failing write may be this very row, and the run must end anyway.
        let _ = c.execute(
            "INSERT INTO run_steps (run_id, node_id, state, started_at, ended_at, result, error_code)
             SELECT id, node_id, 'failed', ?2, ?2, 'This step could not run', 'step_error' FROM runs WHERE id = ?1
             ON CONFLICT (run_id, node_id) DO UPDATE SET state = 'failed', ended_at = excluded.ended_at,
               result = excluded.result, error_code = excluded.error_code, took = NULL",
            params![run_id, now],
        );
        end(c, run_id, "failed", "step error", now)?;
    }
    Ok(())
}

/// The version a run waits on at `node`, while it still does.
fn waiting_at(c: &Connection, run_id: i64, node: &str) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT v.definition FROM runs r JOIN workflow_versions v ON v.id = r.version_id
         WHERE r.id = ?1 AND r.state = 'waiting' AND r.node_id = ?2",
        params![run_id, node],
        |r| r.get(0),
    )
    .optional()
}

/// Takes a run on from a step something outside the scheduler finished, along line `key`; where
/// that leads nowhere it ends as `last` (state, reason). `since` is when the step was due; one
/// from before a restore passes that on, so a send after it is held.
#[allow(clippy::too_many_arguments)]
fn carry_on(
    c: &Connection,
    run_id: i64,
    definition: &str,
    node: &str,
    key: &str,
    last: (&str, &str),
    since: i64,
    now: i64,
) -> rusqlite::Result<()> {
    let due = match restored_at(c)? {
        Some(at) if since <= at => since,
        _ => now,
    };
    let def: Value = serde_json::from_str(definition).unwrap_or(Value::Null);
    match def["nodes"][node][key].as_str() {
        Some(next) if recorded(c, run_id, next)? => end(c, run_id, "failed", "bad step", now),
        Some(next) => {
            c.execute(
                "UPDATE runs SET node_id = ?1, state = 'running', waiting_for = NULL, due_at = ?2, attempt = 0
                 WHERE id = ?3",
                params![next, due, run_id],
            )?;
            Ok(())
        }
        None => end(c, run_id, last.0, last.1, now),
    }
}

/// A web request came to an end: record the step with the values it saved and follow "worked"
/// or "failed".
#[allow(clippy::too_many_arguments)]
pub(crate) fn web_done(
    c: &Connection,
    run_id: i64,
    node: &str,
    ok: bool,
    result: &str,
    output: Option<&str>,
    since: i64,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM step_jobs WHERE run_id = ?1 AND node_id = ?2",
        params![run_id, node],
    )?;
    let Some(definition) = waiting_at(c, run_id, node)? else {
        return Ok(());
    };
    let (state, key, last) = if ok {
        ("done", "next", ("done", "finished"))
    } else {
        ("failed", "failed", ("failed", "web request failed"))
    };
    c.execute(
        "UPDATE run_steps SET state = ?1, ended_at = ?2, result = ?3, output = ?4, took = ?5
         WHERE run_id = ?6 AND node_id = ?7",
        params![state, now, result, output, key, run_id, node],
    )?;
    carry_on(c, run_id, &definition, node, key, last, since, now)
}

/// A person discarded a held web request: the run goes on, by "failed" where later steps would
/// want values this one never saved.
pub(crate) fn web_discarded(
    c: &Connection,
    run_id: i64,
    node: &str,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM step_jobs WHERE run_id = ?1 AND node_id = ?2",
        params![run_id, node],
    )?;
    let Some(definition) = waiting_at(c, run_id, node)? else {
        return Ok(());
    };
    let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
    let key = match webstep::saves(&def["nodes"][node]).next() {
        Some(_) => "failed",
        None => "next",
    };
    c.execute(
        "UPDATE run_steps SET state = 'skipped', ended_at = ?1, result = 'Discarded', took = ?2
         WHERE run_id = ?3 AND node_id = ?4",
        params![now, key, run_id, node],
    )?;
    let last = ("done", "finished");
    carry_on(c, run_id, &definition, node, key, last, now, now)
}

/// Cx Agent is through with an "AI reply" step: record it and follow "replied", or "handed to
/// you" where `result` begins with `HANDED`. `state` is done or skipped.
pub(crate) fn answered(
    c: &Connection,
    run_id: i64,
    node: &str,
    state: &str,
    result: &str,
    since: i64,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM step_asks WHERE run_id = ?1 AND node_id = ?2",
        params![run_id, node],
    )?;
    let Some(definition) = waiting_at(c, run_id, node)? else {
        return Ok(());
    };
    let key = followed("ai_reply", state, result).unwrap_or("handoff");
    c.execute(
        "UPDATE run_steps SET state = ?1, ended_at = ?2, result = ?3, took = ?4
         WHERE run_id = ?5 AND node_id = ?6",
        params![state, now, result, key, run_id, node],
    )?;
    carry_on(
        c,
        run_id,
        &definition,
        node,
        key,
        ("done", "finished"),
        since,
        now,
    )
}

/// A person settled the message a run waited on: record the step and move on.
pub fn release(
    c: &Connection,
    run_id: i64,
    node: &str,
    state: &str,
    result: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let row: Option<(String, String, String)> = c
        .query_row(
            "SELECT r.state, r.node_id, v.definition FROM runs r
             JOIN workflow_versions v ON v.id = r.version_id WHERE r.id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run_state, at, definition)) = row else {
        return Ok(());
    };
    if run_state != "waiting" || at != node {
        return Ok(());
    }
    // An approval after the booking began sent nothing (the deadline trigger dropped it).
    let begun: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE run_id = ?1 AND node_id = ?2 AND booking_at <= ?3)",
        params![run_id, node, now],
        |r| r.get(0),
    )?;
    let (state, result) = if begun {
        ("skipped", BEGUN_STEP)
    } else {
        (state, result)
    };
    c.execute(
        "UPDATE run_steps SET state = ?1, ended_at = ?2, result = ?3, took = 'next'
         WHERE run_id = ?4 AND node_id = ?5",
        params![state, now, result, run_id, node],
    )?;
    let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
    match def["nodes"][node]["next"].as_str() {
        Some(next) => {
            c.execute(
                "UPDATE runs SET node_id = ?1, state = 'running', waiting_for = NULL, due_at = ?2, attempt = 0
                 WHERE id = ?3",
                params![next, now, run_id],
            )?;
        }
        None => end(c, run_id, "done", "finished", now)?,
    }
    Ok(())
}

/// A confirmed reply from a contact: a run waiting until they reply takes its
/// "replied" path now; any other active run of theirs ends when its workflow stops on reply
/// (the default). Called before the reply's own event, so it never ends a run it starts.
/// `at` is when they wrote it.
pub fn replied(c: &Connection, contact_id: i64, at: i64, now: i64) -> rusqlite::Result<()> {
    let runs: Vec<(i64, String, Option<String>, String, String)> = {
        let mut st = c.prepare_cached(
            "SELECT r.id, r.node_id, r.waiting_for, v.definition, w.settings FROM runs r
             JOIN workflow_versions v ON v.id = r.version_id JOIN workflows w ON w.id = r.workflow_id
             WHERE r.contact_id = ?1 AND r.state IN ('running', 'waiting')",
        )?;
        st.query_map([contact_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let undone = undone_since(c, at)?;
    for (id, node, waiting_for, definition, settings) in runs {
        if waiting_for.as_deref() == Some("reply") {
            let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
            c.execute(
                "UPDATE run_steps SET state = 'done', ended_at = ?1, result = ?4, took = 'replied'
                 WHERE run_id = ?2 AND node_id = ?3",
                params![now, id, node, REPLIED],
            )?;
            match def["nodes"][&node]["replied"].as_str() {
                Some(next) => {
                    c.execute(
                        "UPDATE runs SET node_id = ?1, state = 'running', waiting_for = NULL, due_at = ?2, attempt = 0
                         WHERE id = ?3",
                        params![next, now, id],
                    )?;
                    if let Some(at) = undone {
                        hold_undone(c, "id", id, at)?;
                    }
                }
                None => end(c, id, "done", "they replied", now)?,
            }
        } else if stops_on_reply(&settings, &definition) {
            end(c, id, "stopped", "they replied", now)?;
        }
    }
    // A run that has finished, or goes on now they replied, may have left a message still to go.
    let queued: Vec<(i64, String, String)> = c
        .prepare_cached(
            "SELECT m.id, w.settings, v.definition FROM messages m JOIN runs r ON r.id = m.run_id
             JOIN workflow_versions v ON v.id = r.version_id
             JOIN workflows w ON w.id = r.workflow_id WHERE m.contact_id = ?1 AND m.state = 'queued'",
        )?
        .query_map([contact_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, ..) in queued.iter().filter(|(_, s, def)| stops_on_reply(s, def)) {
        c.execute(
            "UPDATE messages SET state = 'discarded' WHERE id = ?1",
            [id],
        )?;
    }
    Ok(())
}

/// "Stop when they reply" of a workflow nobody has set it for: on once it messages the contact.
/// Only the editor's own new workflows hold it; one that holds nothing at all stops, as before.
const BY_ITSELF: &str = "auto";

/// Whether any step sends the contact something.
fn messages_contact(def: &Value) -> bool {
    def["nodes"].as_object().is_some_and(|nodes| {
        nodes.values().any(|n| {
            matches!(
                n["type"].as_str(),
                Some("send_email" | "send_text" | "ai_reply")
            )
        })
    })
}

/// Stop on reply is on unless a person turned it off, or the workflow sends the contact nothing
/// and nobody has chosen.
pub fn stops_on_reply(settings: &str, definition: &str) -> bool {
    let read = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
    match &read(settings)["stopOnReply"] {
        Value::Bool(on) => *on,
        auto if auto == BY_ITSELF => messages_contact(&read(definition)),
        _ => true,
    }
}

/// The daily triggers of live workflows: (workflow, when its version went live, index, trigger).
pub(crate) fn live_dailies(c: &Connection) -> rusqlite::Result<Vec<(i64, i64, usize, Value)>> {
    let mut st = c.prepare_cached(
        "SELECT w.id, max(v.published_at, coalesce(w.resumed_at, 0)), v.definition FROM workflows w
         JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE w.state = 'on' AND w.paused_at IS NULL AND v.definition LIKE '%\"daily\"%' ORDER BY w.id",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<Vec<(i64, i64, String)>>>()?;
    let mut out = Vec::new();
    for (id, live_at, definition) in rows {
        let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
        for (i, t) in def["triggers"].as_array().into_iter().flatten().enumerate() {
            if t["type"] == "daily" {
                out.push((id, live_at, i, t.clone()));
            }
        }
    }
    Ok(out)
}

/// Each daily trigger of a live workflow whose time today has come: its workflow, its place
/// among the triggers, and the day.
fn dailies_due(c: &Connection, now: i64) -> rusqlite::Result<Vec<(i64, i64, String)>> {
    let zone = zone_of(c)?;
    let Ok(date) = time::date_at_ms(now, &zone) else {
        return Ok(Vec::new());
    };
    let day = time::date_string(date);
    let weekday = DAYS[date.weekday().to_monday_zero_offset() as usize];
    Ok(live_dailies(c)?
        .into_iter()
        .filter_map(|(id, live_at, index, t)| {
            let (h, m) = time_of_day(&t["at"])?;
            let at = time::time_on_ms(date, &zone, h, m)?;
            (now >= at && live_at <= at && on_day(&t["days"], weekday))
                .then(|| (id, index as i64, day.clone()))
        })
        .collect())
}

/// How many more runs a daily start of this workflow may make now, and, where the hour is what
/// holds it, when to look again.
fn daily_room(c: &Connection, workflow: i64, now: i64) -> rusqlite::Result<(i64, Option<i64>)> {
    let hour = 60 * MINUTE;
    let (started, first): (i64, Option<i64>) = c
        .prepare_cached(
            "SELECT count(*), min(started_at) FROM runs
             WHERE workflow_id = ?1 AND started_at > ?2 AND state != 'refused'",
        )?
        .query_row(params![workflow, now - hour], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let (active, here) = active_runs(c, workflow)?;
    let places = (MAX_ACTIVE - active).min(DAILY_ACTIVE - here);
    if places <= 0 {
        return Ok((0, None));
    }
    let left = DAILY_PER_HOUR - started;
    if left <= 0 {
        return Ok((0, first.map(|at| at + hour)));
    }
    Ok((left.min(places), None))
}

/// Whether a daily start of this workflow has begun and has more people to look at.
pub fn daily_partway(c: &Connection, workflow: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM daily_fires WHERE workflow_id = ?1 AND up_to IS NOT NULL)",
        [workflow],
        |r| r.get(0),
    )
}

/// Whether a daily start of this workflow has more people to start and waits for the limits.
pub fn daily_waits(c: &Connection, workflow: i64, now: i64) -> rusqlite::Result<bool> {
    let going = dailies_going(c)?.iter().any(|d| d.0 == workflow);
    Ok(going && daily_room(c, workflow, now)?.0 == 0)
}

/// Starts, for each daily trigger whose time today has come, one run per contact it picks. The
/// list is worked through in order of id, a few at a time and within the limits, for as long as
/// it takes: `daily_fires` keeps how far it got, written with the runs, so nobody is started
/// twice or passed over, whatever restarts. A start missed while HighWest was off is made up the
/// same day; a workflow published or turned on after today's time waits for tomorrow. The next
/// start takes the place of a list still going, and begins with the people that one had not
/// reached. One a pause stopped goes on at Resume. Whether it looked at anyone.
///
/// While an old account moves in, nobody starts: a contact is here before their messages are, so
/// they would look like someone who never wrote.
fn fire_daily(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    if crate::move_data::holds_dailies(c, now)?.is_some() {
        return Ok(false);
    }
    for (workflow, index, day) in dailies_due(c, now)? {
        let fresh = c
            .prepare_cached(
                "INSERT OR IGNORE INTO daily_fires (workflow_id, trigger, day, fired_at, up_to, began)
                 SELECT ?1, ?2, ?3, ?4, got, got FROM (SELECT coalesce(max(up_to), 0) AS got
                   FROM daily_fires WHERE workflow_id = ?1 AND trigger = ?2 AND up_to IS NOT NULL)",
            )?
            .execute(params![workflow, index, day, now])?;
        if fresh == 1 {
            c.execute(
                "UPDATE daily_fires SET up_to = NULL
                 WHERE workflow_id = ?1 AND trigger = ?2 AND up_to IS NOT NULL AND day != ?3",
                params![workflow, index, day],
            )?;
        }
    }
    let restored = restored_at(c)?;
    let zone = zone_of(c)?;
    let mut looked = false;
    for (workflow, index, t, day, fired_at, up_to, began) in dailies_going(c)? {
        let (mut room, _) = daily_room(c, workflow, now)?;
        if room == 0 {
            continue;
        }
        looked = true;
        // When it was due, however late it goes on: after a restore, the time it undid may have
        // started the rest.
        let at = time::date_from_input(&day)
            .ok()
            .zip(time_of_day(&t["at"]))
            .and_then(|(date, (h, m))| time::time_on_ms(date, &zone, h, m))
            .map_or(fired_at, |at| at.min(fired_at));
        // To the last contact, then round from the first to where it began.
        let round = up_to < began;
        let last = if round { began } else { i64::MAX };
        let ids: Vec<i64> = c
            .prepare_cached(
                "SELECT id FROM contacts WHERE id > ?1 AND id <= ?2 AND created_at <= ?3
                   AND archived_at IS NULL ORDER BY id LIMIT ?4",
            )?
            .query_map(params![up_to, last, fired_at, DAILY_LOOK as i64], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut reached = match ids.get(DAILY_LOOK - 1) {
            Some(&id) if id < last => Some(id),
            _ => (!round && began > 0).then_some(0),
        };
        let data = json!({ "workflowId": workflow, "day": day }).to_string();
        let by = Origin::of("schedule");
        for id in ids {
            if room == 0 {
                reached = Some(id - 1);
                break;
            }
            let Some(contact) = db::contact(c, id)? else {
                continue;
            };
            if when_holds(c, None, &contact, &t["when"], now)? {
                let event = db::event(c, "daily", id, None, data.clone(), &by, now)?;
                if restored.is_some_and(|restored| at <= restored) {
                    hold_undone(c, "event_id", event, at)?;
                }
                room -= 1;
            }
        }
        c.prepare_cached(
            "UPDATE daily_fires SET up_to = ?1 WHERE workflow_id = ?2 AND trigger = ?3 AND day = ?4",
        )?
        .execute(params![reached, workflow, index, day])?;
    }
    Ok(looked)
}

/// Each daily start still going: its workflow, its place among the triggers, the trigger as
/// published now, its day, when it began, the last contact it reached and the one it began after.
#[allow(clippy::type_complexity)]
fn dailies_going(
    c: &Connection,
) -> rusqlite::Result<Vec<(i64, i64, Value, String, i64, i64, i64)>> {
    let rows: Vec<(i64, i64, String, i64, i64, i64)> = c
        .prepare_cached(
            "SELECT workflow_id, trigger, day, fired_at, up_to, began FROM daily_fires
             WHERE up_to IS NOT NULL ORDER BY workflow_id, trigger",
        )?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let live = live_dailies(c)?;
    Ok(rows
        .into_iter()
        .filter_map(|(workflow, index, day, fired_at, up_to, began)| {
            let t = live
                .iter()
                .find(|(id, _, i, _)| *id == workflow && *i as i64 == index)?;
            Some((workflow, index, t.3.clone(), day, fired_at, up_to, began))
        })
        .collect())
}

/// When the oldest live "Booking ended" workflow went live, if any is on.
fn booking_ended_since(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(v.published_at) FROM workflows w
         JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE w.state = 'on' AND v.definition LIKE '%\"booking_ended\"%'",
        [],
        |r| r.get(0),
    )
}

/// Writes one "booking_ended" event for each booking whose end has passed and not been told of
/// at that end. The (booking, end) row is written with the event, so a restart or another pass
/// finds it; a booking moved to a new end gets a new row, a cancelled one none. Only ends from
/// the last day or since a workflow went live count, so old bookings are never asked about.
fn fire_booking_ends(c: &Connection, now: i64) -> rusqlite::Result<()> {
    let Some(since) = booking_ended_since(c)? else {
        return Ok(());
    };
    let ended: Vec<(i64, i64, i64, i64)> = {
        let mut st = c.prepare_cached(
            "SELECT id, contact_id, type_id, end_at FROM bookings b
             WHERE kind = 'booking' AND cancelled_at IS NULL AND end_at <= ?1 AND end_at > ?2
               AND NOT EXISTS (SELECT 1 FROM booking_ends e WHERE e.booking_id = b.id AND e.end_at = b.end_at)
               AND NOT EXISTS (SELECT 1 FROM moved m WHERE m.kind = 'booking' AND m.new_id = b.id AND m.made = 1)
             ORDER BY end_at LIMIT ?3",
        )?;
        st.query_map(params![now, since.max(now - DAY), BATCH as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let restored = restored_at(c)?;
    for (id, contact, kind, end_at) in ended {
        c.execute(
            "INSERT INTO booking_ends (booking_id, end_at, fired_at) VALUES (?1, ?2, ?3)",
            params![id, end_at, now],
        )?;
        let data = json!({ "typeId": kind, "bookingId": id }).to_string();
        // The end of a booking an agent made or moved is the agent's doing too.
        let agents: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM events WHERE contact_id = ?1 AND cause = 'agent'
               AND type IN ('booking_made', 'booking_moved') AND json_extract(data, '$.bookingId') = ?2)",
            [contact, id],
            |r| r.get(0),
        )?;
        let mut by = Origin::of("schedule");
        if agents {
            by.cause = "agent";
        }
        let event = db::event(c, "booking_ended", contact, None, data, &by, now)?;
        if restored.is_some_and(|restored| end_at <= restored) {
            hold_undone(c, "event_id", event, end_at)?;
        }
    }
    Ok(())
}

/// When this app last came back from a restore.
fn restored_at(c: &Connection) -> rusqlite::Result<Option<i64>> {
    Ok(db::setting(c, RESTORED_AT)?.and_then(|at| at.parse().ok()))
}

/// When the restore was, if something that happened at `at` may already have been acted on in the
/// time it undid: it had happened by then, or everything is still paused.
pub(crate) fn undone_since(c: &Connection, at: i64) -> rusqlite::Result<Option<i64>> {
    let still = paused(c)?;
    Ok(restored_at(c)?.filter(|restored| still || at <= *restored))
}

/// Holds the runs whose `column` is `id` like anything due before the restore, at `at`: whatever
/// they lead to from here on, by themselves or through another workflow, waits for a person.
pub(crate) fn hold_undone(c: &Connection, column: &str, id: i64, at: i64) -> rusqlite::Result<()> {
    c.execute(
        &format!(
            "UPDATE runs SET held = 1, drafts_only = 1, due_at = min(due_at, ?1)
             WHERE {column} = ?2 AND due_at IS NOT NULL"
        ),
        params![at, id],
    )?;
    Ok(())
}

/// SQL for whether the run whose id is in column `run` is of a workflow an admin has paused.
pub(crate) fn on_hold(run: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM runs hr JOIN workflows hw ON hw.id = hr.workflow_id
           WHERE hr.id = {run} AND hw.paused_at IS NOT NULL)"
    )
}

pub fn paused(c: &Connection) -> rusqlite::Result<bool> {
    Ok(db::setting(c, PAUSED)?.is_some())
}

/// One scheduler pass: up to `BATCH` steps of due runs, oldest first, committed once
/// (one disk sync a pass, not one a step), and no longer than about `PASS_BUDGET` so pages
/// never queue long behind it. Returns how many steps it ran, and never 0 while there is more
/// to do at once.
pub fn tick(c: &mut Connection, now: i64) -> rusqlite::Result<usize> {
    tick_within(c, now, PASS_BUDGET, std::time::Instant::now)
}

fn tick_within(
    c: &mut Connection,
    now: i64,
    budget: Duration,
    clock: impl Fn() -> std::time::Instant,
) -> rusqlite::Result<usize> {
    let mut tx = c.transaction()?;
    if paused(&tx)? {
        return Ok(0);
    }
    drop_late_messages(&tx, now)?;
    let looked = fire_daily(&tx, now)?;
    fire_booking_ends(&tx, now)?;
    let due: Vec<i64> = {
        let mut st = tx.prepare_cached(
            "SELECT id FROM runs WHERE due_at IS NOT NULL AND due_at <= ?1
               AND workflow_id NOT IN (SELECT id FROM workflows WHERE paused_at IS NOT NULL)
             ORDER BY due_at, id LIMIT ?2",
        )?;
        st.query_map(params![now, BATCH as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let started = clock();
    let mut ran_steps = 0;
    for &due_id in &due {
        // Always at least one: a busy machine must not turn a pass with due runs into "nothing due".
        // `>=`: with no budget it stops here even if the clock has not moved since the pass began.
        if ran_steps > 0 && clock() - started >= budget {
            break;
        }
        let Some(id) = first_in_line(&tx, due_id, now)? else {
            continue;
        };
        ran_steps += 1;
        // A panicking step fails like an erroring one (its savepoint rolls back as it unwinds),
        // instead of taking the pass and the scheduler task down with it.
        let ran = catch_unwind(AssertUnwindSafe(|| step(&mut tx, id, now)));
        if !matches!(ran, Ok(Ok(()))) {
            retry_or_fail(&tx, id, now)?;
        }
    }
    tx.commit()?;
    // A daily start that looked at people may have more to look at.
    Ok(ran_steps.max(usize::from(looked)))
}

/// The run whose turn it is when `run` is due: the earliest one due now of the same workflow and
/// contact, so events act in the order they arrived. One that waits is not due, and holds nobody.
/// None when `run` itself is no longer due, moved on by an earlier step of the same pass.
/// shortcut: reads every open run this contact has in the workflow, index by `due_at` too once
/// one contact has thousands.
fn first_in_line(c: &Connection, run: i64, now: i64) -> rusqlite::Result<Option<i64>> {
    c.prepare_cached(
        "SELECT e.id FROM runs r JOIN runs e INDEXED BY runs_active
           ON e.workflow_id = r.workflow_id AND e.contact_id = r.contact_id
         WHERE r.id = ?1 AND r.due_at <= ?2 AND e.state IN ('running', 'waiting') AND e.due_at <= ?2
         ORDER BY e.id LIMIT 1",
    )?
    .query_row(params![run, now], |r| r.get(0))
    .optional()
}

/// When the platform should wake HighWest: the earliest due run, message,
/// webhook delivery, web request or "AI reply" step, never
/// earlier than now, so a step that is due answers now. Nothing while paused after a
/// restore or with no timed run. Runs waiting for a person need no alarm.
pub fn next_wake(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    if paused(c)? {
        // A group message is resumed by itself.
        let mut groups = None;
        for channel in crate::send::CHANNELS {
            groups = groups
                .into_iter()
                .chain(crate::groups::next_due(c, channel, now)?)
                .min();
        }
        return Ok(groups);
    }
    let at: Option<i64> = c.query_row(
        "SELECT min(due_at) FROM runs WHERE due_at IS NOT NULL
           AND workflow_id NOT IN (SELECT id FROM workflows WHERE paused_at IS NOT NULL)",
        [],
        |r| r.get(0),
    )?;
    let mut mail: Option<i64> = None;
    for channel in crate::send::CHANNELS {
        let mut due: Option<i64> = c.query_row(
            &format!(
                "SELECT min(due_at) FROM messages WHERE state = 'queued' AND channel = ?1 AND NOT {}",
                on_hold("messages.run_id")
            ),
            [channel],
            |r| r.get(0),
        )?;
        due = due
            .into_iter()
            .chain(crate::alerts::next_due(c, channel)?)
            .chain(crate::groups::next_due(c, channel, now)?)
            .min();
        if channel == "email" {
            due = due
                .into_iter()
                .chain(crate::booking_mail::next_due(c)?)
                .min();
        }
        // Before the start-up catch-up, queued mail cannot go anyway; asking for "now" would
        // only keep HighWest awake.
        if !crate::send::caught_up(c, channel)? {
            due = due.map(|d| d.max(now + 5 * MINUTE));
        }
        mail = mail.into_iter().chain(due).min();
    }
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let daily = live_dailies(c)?
        .iter()
        .filter_map(|(_, _, _, t)| {
            let (h, m) = time_of_day(&t["at"])?;
            time::next_time_of_day_ms(now, &zone, h, m)
        })
        .min();
    // A daily start with more people to reach goes on as soon as the limits let it.
    let mut going: Option<i64> = None;
    if let Some(until) = crate::move_data::holds_dailies(c, now)? {
        going = daily.map(|_| until);
    } else {
        for (workflow, ..) in dailies_going(c)? {
            let at = match daily_room(c, workflow, now)? {
                (0, at) => at,
                _ => Some(now),
            };
            going = going.into_iter().chain(at).min();
        }
    }
    let ending: Option<i64> = match booking_ended_since(c)? {
        Some(_) => c.query_row(
            "SELECT min(end_at) FROM bookings WHERE kind = 'booking' AND cancelled_at IS NULL AND end_at > ?1",
            [now],
            |r| r.get(0),
        )?,
        None => None,
    };
    let hooks = crate::webhooks::next_due(c)?;
    let calls = webstep::next_due(c, now)?;
    let photos = crate::photos::next_due(c)?;
    let phones = crate::push::next_due(c, now)?;
    // Cx Agent answers these at once; one still here is waiting for it.
    let asks: bool = c.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM step_asks WHERE NOT {})",
            on_hold("step_asks.run_id")
        ),
        [],
        |r| r.get(0),
    )?;
    Ok([
        at,
        mail,
        hooks,
        calls,
        photos,
        phones,
        daily,
        going,
        ending,
        asks.then_some(now + MINUTE),
    ]
    .into_iter()
    .flatten()
    .min()
    .map(|at| at.max(now)))
}

/// On start: the platform leaves `/data/.restored-at` after restoring the disk (6.6).
/// Runs keep their place, and no step runs until a person resumes.
pub fn pause_if_restored(c: &Connection, marker: &Path, now: i64) -> rusqlite::Result<()> {
    // A marker that cannot be checked counts as a restore: pause rather than run.
    if marker.try_exists().unwrap_or(true) {
        let tx = c.unchecked_transaction()?;
        db::set_setting(&tx, PAUSED, &now.to_string())?;
        // A send step due before this moment may have run in the timeline the restore undid.
        db::set_setting(&tx, RESTORED_AT, &now.to_string())?;
        // The copy may predate sends that happened since: anything queued or mid-send waits for
        // a person. Messages already waiting keep their reason (who caused them); Today adds
        // that they come from before the restore.
        let told: i64 = tx.query_row(
            "SELECT coalesce(max(id), 0) FROM webhook_deliveries",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE messages SET state = 'waiting', waiting_reason = 'restore'
             WHERE direction = 'out' AND state IN ('queued', 'sending')",
            [],
        )?;
        // Parking them is the restore's doing, not news: no webhook hears of it (owner).
        tx.execute("DELETE FROM webhook_deliveries WHERE id > ?1", [told])?;
        crate::booking_mail::restored(&tx)?;
        crate::alerts::restored(&tx)?;
        crate::groups::restored(&tx)?;
        crate::api::revoke_for_restore(&tx, now)?;
        crate::sign_in::forget_after_restore(&tx)?;
        db::activity(
            &tx,
            "system",
            "paused workflows after a restore",
            "workflows",
            "",
            now,
        )?;
        tx.commit()?;
    }
    Ok(())
}

pub fn resume(c: &Connection, actor: &str, now: i64) -> rusqlite::Result<()> {
    if c.execute("DELETE FROM settings WHERE key = ?1", [PAUSED])? == 1 {
        crate::booking_mail::resumed(c, now)?;
        db::activity(c, actor, "resumed workflows", "workflows", "", now)?;
    }
    Ok(())
}

/// How long ended runs, their steps, events and delivery records are kept.
const HISTORY_KEPT: i64 = 90 * DAY;
const HISTORY_PRUNE_EVERY: u64 = DAY as u64;
/// Rows of each kind one pruning pass deletes at most, so pages never queue long behind it.
const PRUNE_BATCH: usize = 500;
/// Off until the owner decides: pruning removes run history a person can see on a workflow.
pub const PRUNE_HISTORY: bool = false;

/// Deletes one batch of history older than 90 days; true while more may be left. Messages,
/// activity, opt-outs and consent records are never deleted here.
///
/// A run that owns any message stays, with its event: deleting it would detach the message
/// (`ON DELETE SET NULL`), making queued workflow mail look like a person's and losing where
/// any message came from. Each workflow's newest run stays too: the list shows when it ran.
pub fn prune(c: &mut Connection, now: i64) -> rusqlite::Result<bool> {
    let tx = c.transaction()?;
    // After a restore nothing is deleted until a person has looked and resumed.
    if paused(&tx)? {
        return Ok(false);
    }
    let mut more = false;
    for sql in [
        // Its steps go with it.
        "DELETE FROM runs WHERE id IN (SELECT r.id FROM runs r WHERE r.ended_at < ?1
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.run_id = r.id)
           AND (r.state = 'refused' OR EXISTS (SELECT 1 FROM runs n WHERE n.workflow_id = r.workflow_id
                  AND n.state != 'refused' AND n.started_at > r.started_at))
           LIMIT ?2)",
        // A run goes with its event, so an event a run names stays.
        "DELETE FROM events WHERE id IN (SELECT e.id FROM events e WHERE e.created_at < ?1
           AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.event_id = e.id) LIMIT ?2)",
        // Spam, and ignored answers that reached no contact and ticked no consent box.
        "DELETE FROM submissions WHERE id IN (SELECT id FROM submissions WHERE received_at < ?1
           AND (outcome = 'spam' OR (outcome = 'ignored' AND contact_id IS NULL AND consent_id IS NULL))
           LIMIT ?2)",
    ] {
        more |= tx.execute(sql, params![now - HISTORY_KEPT, PRUNE_BATCH as i64])? == PRUNE_BATCH;
    }
    tx.commit()?;
    Ok(more)
}

/// The scheduler: one task in the process. It sleeps until the earliest due run, or until a
/// write might have started one, and never polls faster than that. With `PRUNE_HISTORY` on it
/// also prunes old history, at its start and then daily.
/// `sender` hears only of a pass that ran something: it wakes the scheduler itself while it is
/// still catching up, and the two must not keep each other going.
pub fn spawn(db: db::Db, wake: Arc<Notify>, after: Vec<Arc<Notify>>, sender: Arc<Notify>) {
    tokio::spawn(async move {
        let mut pruned_at = 0;
        loop {
            let now = now_ms();
            let ticked = db.call(move |c| tick(c, now)).await;
            // A step, or whatever woke the scheduler, may have queued a webhook or a web request.
            for waiting in &after {
                waiting.notify_one();
            }
            match ticked {
                // A backlog drains in short passes with a gap between, so pages keep their budget.
                Ok(n) if n > 0 => {
                    // A send step's message goes now, not when the sender next happens to look.
                    sender.notify_one();
                    tokio::time::sleep(PASS_GAP).await;
                    continue;
                }
                Ok(_) => {}
                Err(DbError::Gone) => return,
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
            // A clock turned back counts too, so pruning is never put off for longer than a day.
            if PRUNE_HISTORY && now.abs_diff(pruned_at) >= HISTORY_PRUNE_EVERY {
                match db.call(move |c| prune(c, now)).await {
                    Ok(true) => {
                        tokio::time::sleep(PASS_GAP).await;
                        continue;
                    }
                    Err(DbError::Gone) => return,
                    // A failed pass is tried again tomorrow; nothing depends on it today.
                    Ok(false) | Err(_) => pruned_at = now,
                }
            }
            let next = db.call(move |c| next_wake(c, now_ms())).await;
            let wait = match next {
                Ok(Some(at)) => (at - now_ms()).clamp(0, 5 * MINUTE),
                Ok(None) => 5 * MINUTE,
                Err(DbError::Gone) => return,
                Err(_) => MINUTE,
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = wake.notified() => {}
            }
        }
    });
}

// ---- Definitions, versions and history --------------------------------------------------

/// The most bytes of a definition a draft made outside the editor may have.
pub(crate) const DRAFT_BYTES: usize = 60_000;

/// Whether the editor could open a definition at all, whatever its steps say.
pub(crate) fn opens(def: &Value) -> bool {
    joins_allowed(def).is_some() && def["triggers"].is_array() && def["nodes"].is_object()
}

pub enum Saved {
    Yes(Problems),
    Missing,
}

/// A workflow with a webhook trigger has an address from the moment it is saved.
fn address(c: &Connection, id: i64, def: &Value) -> rusqlite::Result<()> {
    match crate::flowhook::trigger(def) {
        Some(_) => crate::flowhook::ensure(c, id),
        None => Ok(()),
    }
}

pub fn create(
    c: &Connection,
    name: &str,
    def: &Value,
    actor: &str,
    now: i64,
) -> rusqlite::Result<(i64, Problems)> {
    let def = &*webstep::scrubbed(def);
    let tx = db::unit(c)?;
    tx.execute(
        "INSERT INTO workflows (name, draft, draft_changed_by, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![name, def.to_string(), actor, now],
    )?;
    let id = tx.last_insert_rowid();
    address(&tx, id, def)?;
    db::activity(
        &tx,
        actor,
        "created workflow",
        &format!("workflow:{id}"),
        name,
        now,
    )?;
    let problems = validate_for(&tx, Some(id), def)?;
    tx.commit()?;
    Ok((id, problems))
}

/// Makes a new workflow stop on a reply only once it messages the contact, until a person says.
pub fn stop_on_reply_by_itself(c: &Connection, id: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE workflows SET settings = json_set(settings, '$.stopOnReply', ?1) WHERE id = ?2",
        params![BY_ITSELF, id],
    )?;
    Ok(())
}

pub fn save_draft(
    c: &Connection,
    id: i64,
    name: Option<&str>,
    def: &Value,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Saved> {
    let def = &*webstep::scrubbed(def);
    let n = c.execute(
        "UPDATE workflows SET draft = ?1, name = coalesce(?2, name), draft_changed_by = ?3, updated_at = ?4
         WHERE id = ?5 AND deleted_at IS NULL",
        params![def.to_string(), name, actor, now, id],
    )?;
    if n == 0 {
        return Ok(Saved::Missing);
    }
    address(c, id, def)?;
    webstep::drop_replaced(c, id)?;
    Ok(Saved::Yes(validate_for(c, Some(id), def)?))
}

/// How many of a workflow's messages are queued to go.
pub fn queued(c: &Connection, id: i64) -> rusqlite::Result<i64> {
    // CROSS keeps the few queued messages first: a workflow may have run a hundred thousand times.
    c.query_row(
        "SELECT count(*) FROM messages m CROSS JOIN runs r ON r.id = m.run_id
         WHERE m.state = 'queued' AND r.workflow_id = ?1",
        [id],
        |r| r.get(0),
    )
}

/// How many people a workflow is partway through right now.
pub fn partway(c: &Connection, id: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(DISTINCT contact_id) FROM runs
         WHERE workflow_id = ?1 AND state IN ('running', 'waiting')",
        [id],
        |r| r.get(0),
    )
}

/// Puts the draft back to the published version, byte for byte. Does nothing to a workflow
/// that was never published. The live version and its runs are not touched.
pub fn discard_draft(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE workflows SET draft = v.definition, draft_changed_by = ?1, updated_at = ?2
         FROM workflow_versions v WHERE v.id = workflows.live_version_id AND workflows.id = ?3",
        params![actor, now, id],
    )?;
    webstep::drop_replaced(c, id)?;
    Ok(())
}

pub enum Published {
    Yes(i64),
    Missing,
    Invalid(Problems),
}

/// A new immutable version from the draft. Running runs keep the version they started on.
pub fn publish(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<Published> {
    let tx = c.unchecked_transaction()?;
    let Some(draft) = tx
        .query_row(
            "SELECT draft FROM workflows WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(Published::Missing);
    };
    let def: Value = serde_json::from_str(&draft).unwrap_or(Value::Null);
    let problems = validate_for(&tx, Some(id), &def)?;
    if !problems.is_empty() {
        return Ok(Published::Invalid(problems));
    }
    address(&tx, id, &def)?;
    // Publishing an unchanged draft (a double click, a retry) keeps the live version.
    let live = tx
        .query_row(
            "SELECT v.number, v.definition FROM workflows w
             JOIN workflow_versions v ON v.id = w.live_version_id WHERE w.id = ?1",
            [id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let was = live.as_ref().map_or(Value::Null, |(_, definition)| {
        serde_json::from_str(definition).unwrap_or(Value::Null)
    });
    if let Some((number, _)) = live
        && was == def
    {
        return Ok(Published::Yes(number));
    }
    let number: i64 = tx.query_row(
        "SELECT coalesce(max(number), 0) + 1 FROM workflow_versions WHERE workflow_id = ?1",
        [id],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, number, def.to_string(), actor, now],
    )?;
    tx.execute(
        "UPDATE workflows SET live_version_id = ?1, updated_at = ?2 WHERE id = ?3",
        params![tx.last_insert_rowid(), now, id],
    )?;
    // Today's start was let go by when it was turned on late; a time still to come counts again.
    tx.execute(
        "DELETE FROM daily_fires WHERE workflow_id = ?1 AND up_to IS NULL AND NOT EXISTS (
           SELECT 1 FROM runs r JOIN events e ON e.id = r.event_id
           WHERE r.workflow_id = ?1 AND e.type = 'daily'
             AND json_extract(e.data, '$.day') = daily_fires.day)",
        [id],
    )?;
    db::activity(
        &tx,
        actor,
        "published workflow",
        &format!("workflow:{id}"),
        &format!("version {number}"),
        now,
    )?;
    // A daily start still going goes on with the new version, unless its trigger is gone or
    // another one has moved into its place.
    let triggers = |def: &Value| def["triggers"].as_array().cloned().unwrap_or_default();
    let (before, after) = (triggers(&was), triggers(&def));
    for (i, old) in before.iter().enumerate() {
        let goes_on = after
            .get(i)
            .is_some_and(|new| new["type"] == "daily" && (new == old || !before.contains(new)));
        if !goes_on {
            tx.execute(
                "UPDATE daily_fires SET up_to = NULL
                 WHERE workflow_id = ?1 AND trigger = ?2 AND up_to IS NOT NULL",
                params![id, i as i64],
            )?;
        }
    }
    webstep::drop_replaced(&tx, id)?;
    tx.commit()?;
    Ok(Published::Yes(number))
}

pub enum Switched {
    Yes,
    Missing,
    NotPublished,
    /// Only a workflow that is on is paused or resumed.
    NotOn,
}

/// Turning a workflow off stops new runs and ends its active ones now, history kept.
pub fn switch(
    c: &Connection,
    id: i64,
    on: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Switched> {
    let tx = c.unchecked_transaction()?;
    let Some((live, was_on, paused)) = tx
        .query_row(
            "SELECT live_version_id, state = 'on', paused_at IS NOT NULL FROM workflows
             WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Switched::Missing);
    };
    if on && live.is_none() {
        return Ok(Switched::NotPublished);
    }
    if on && paused {
        drop(tx);
        return pause(c, id, false, actor, now);
    }
    let told_since = booking_ended_since(&tx)?;
    tx.execute(
        "UPDATE workflows SET state = ?1, paused_at = NULL, updated_at = ?2 WHERE id = ?3",
        params![if on { "on" } else { "off" }, now, id],
    )?;
    if on && !was_on {
        // What came due while it was off is not made up: today's daily start (one due this very
        // moment still goes), and bookings that ended before any workflow asked about them.
        for (workflow, index, day) in dailies_due(&tx, now - 1)? {
            if workflow == id {
                tx.execute(
                    "INSERT OR IGNORE INTO daily_fires (workflow_id, trigger, day, fired_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, index, day, now],
                )?;
            }
        }
        tx.execute(
            "UPDATE daily_fires SET up_to = NULL WHERE workflow_id = ?1 AND up_to IS NOT NULL",
            [id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO booking_ends (booking_id, end_at, fired_at)
             SELECT id, end_at, ?1 FROM bookings
             WHERE kind = 'booking' AND cancelled_at IS NULL AND end_at > ?2 AND end_at <= ?3",
            params![now, now - DAY, told_since.unwrap_or(now)],
        )?;
    }
    if !on {
        crate::cx::hold_replies(&tx, 0, id)?;
        tx.execute(
            "UPDATE runs SET state = 'stopped', end_reason = 'turned off', ended_at = ?1, due_at = NULL,
               waiting_for = NULL
             WHERE workflow_id = ?2 AND state IN ('running', 'waiting')",
            params![now, id],
        )?;
        // Nor does a finished run's message go once the workflow is on again.
        tx.execute(
            "UPDATE messages SET state = 'discarded' WHERE state IN ('waiting', 'queued')
               AND run_id IN (SELECT id FROM runs WHERE workflow_id = ?1)",
            [id],
        )?;
        crate::alerts::stop(&tx, 0, id)?;
    }
    db::activity(
        &tx,
        actor,
        if on {
            "turned on workflow"
        } else {
            "turned off workflow"
        },
        &format!("workflow:{id}"),
        "",
        now,
    )?;
    tx.commit()?;
    Ok(Switched::Yes)
}

/// Pauses a workflow that is on (`hold`), or resumes it. Paused, it starts nobody, moves nobody on
/// and sends nothing, and everyone partway keeps their place. Resumed, what fell due meanwhile
/// carries on within the ordinary limits and hours; a reminder whose moment has passed is
/// skipped, and nobody starts for what happened during the pause.
pub fn pause(
    c: &Connection,
    id: i64,
    hold: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Switched> {
    let tx = db::unit(c)?;
    let Some((on, held)) = tx
        .query_row(
            "SELECT state = 'on', paused_at IS NOT NULL FROM workflows
             WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()?
    else {
        return Ok(Switched::Missing);
    };
    if !on {
        return Ok(Switched::NotOn);
    }
    if hold == held {
        return Ok(Switched::Yes);
    }
    if hold {
        crate::cx::hold_replies(&tx, 0, id)?;
        tx.execute(
            "UPDATE workflows SET paused_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
    } else {
        tx.execute(
            "UPDATE workflows SET paused_at = NULL, resumed_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        tx.execute(
            "UPDATE messages SET due_at = ?1 WHERE state = 'queued' AND due_at < ?1
               AND run_id IN (SELECT id FROM runs WHERE workflow_id = ?2)",
            params![now, id],
        )?;
    }
    let did = if hold {
        "paused workflow"
    } else {
        "resumed workflow"
    };
    db::activity(&tx, actor, did, &format!("workflow:{id}"), "", now)?;
    tx.commit()?;
    Ok(Switched::Yes)
}

/// What a workflow is called, given one that already is: "Welcome (copy)", "Welcome (copy 2)".
fn copy_name(c: &Connection, name: &str) -> rusqlite::Result<String> {
    for n in 1.. {
        let end = match n {
            1 => " (copy)".to_owned(),
            n => format!(" (copy {n})"),
        };
        let start: String = name.chars().take(100 - end.len()).collect();
        let new = format!("{}{end}", start.trim_end());
        let taken: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM workflows WHERE name = ?1 AND deleted_at IS NULL)",
            [&new],
            |r| r.get(0),
        )?;
        if !taken {
            return Ok(new);
        }
    }
    unreachable!()
}

pub enum Copied {
    Yes(i64, Problems),
    Missing,
    /// It holds a web request, which only an admin adds to a workflow.
    AdminsStep,
}

/// A new workflow, off and never published, from another's draft and settings. Its webhook gets
/// an address of its own. A typed header value stays with the workflow it was typed for, so the
/// copy's web requests ask for theirs again. `web_steps`: whether `actor` may add those.
pub fn copy(
    c: &Connection,
    id: i64,
    web_steps: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Copied> {
    let tx = db::unit(c)?;
    let Some(from) = view(&tx, id)? else {
        return Ok(Copied::Missing);
    };
    if !web_steps && webstep::changed(&Value::Null, &from["draft"]) {
        return Ok(Copied::AdminsStep);
    }
    let mut def = from["draft"].clone();
    for (_, n) in def["nodes"].as_object_mut().into_iter().flatten() {
        let headers = n.get_mut("headers").and_then(Value::as_array_mut);
        for h in headers.into_iter().flatten() {
            h.as_object_mut().map(|h| h.remove("secret"));
        }
    }
    let name = copy_name(&tx, from["name"].as_str().unwrap_or(""))?;
    let (new, problems) = create(&tx, &name, &def, actor, now)?;
    tx.execute(
        "UPDATE workflows SET settings = (SELECT settings FROM workflows WHERE id = ?1) WHERE id = ?2",
        params![id, new],
    )?;
    tx.commit()?;
    Ok(Copied::Yes(new, problems))
}

pub enum Deleted {
    /// With the webhook address that is gone, if it had one.
    Yes(Option<String>),
    Missing,
    On,
    /// A step of this workflow, by name, stops it.
    Used(String),
}

/// Deletes a workflow that is off. The row, its versions and its runs stay for history; the
/// draft, the webhook address, the posts it kept and any typed header values go.
pub fn delete(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<Deleted> {
    let tx = db::unit(c)?;
    let Some((name, on)) = tx
        .query_row(
            "SELECT name, state = 'on' FROM workflows WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()?
    else {
        return Ok(Deleted::Missing);
    };
    if on {
        return Ok(Deleted::On);
    }
    let used: Option<String> = tx
        .query_row(
            "SELECT w.name FROM workflows w LEFT JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.id != ?1 AND (
               EXISTS (SELECT 1 FROM json_tree(w.draft) t WHERE t.key = 'workflowId' AND t.atom = ?1)
               OR EXISTS (SELECT 1 FROM json_tree(v.definition) t WHERE t.key = 'workflowId' AND t.atom = ?1))
             ORDER BY w.name LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(other) = used {
        return Ok(Deleted::Used(other));
    }
    let address = crate::flowhook::key_of(&tx, id)?;
    tx.execute(
        "UPDATE workflows SET deleted_at = ?1, updated_at = ?1, live_version_id = NULL,
           draft = '{}', draft_changed_by = NULL WHERE id = ?2",
        params![now, id],
    )?;
    webstep::drop_replaced(&tx, id)?;
    for table in ["workflow_hooks", "hook_reviews", "workflow_examples"] {
        tx.execute(&format!("DELETE FROM {table} WHERE workflow_id = ?1"), [id])?;
    }
    db::activity(
        &tx,
        actor,
        "deleted workflow",
        &format!("workflow:{id}"),
        &name,
        now,
    )?;
    tx.commit()?;
    Ok(Deleted::Yes(address))
}

pub enum SettingSaved {
    Yes,
    Missing,
}

/// Re-entry, stop on reply and stop on booking are workflow settings, not the immutable published definition.
/// Only the named setting changes; every other key in the stored settings is kept.
pub fn set_reentry(
    c: &Connection,
    id: i64,
    reentry: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<SettingSaved> {
    set_switch(c, id, "reentry", reentry, actor, now)
}

pub fn set_switch(
    c: &Connection,
    id: i64,
    key: &str,
    on: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<SettingSaved> {
    let tx = db::unit(c)?;
    let Some((settings, draft)) = tx
        .query_row(
            "SELECT settings, draft FROM workflows WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(SettingSaved::Missing);
    };
    let mut settings = serde_json::from_str::<Value>(&settings).unwrap_or(json!({}));
    if !settings.is_object() {
        settings = json!({});
    }
    let key = match key {
        "stopOnReply" | "stopOnBooking" => key,
        _ => "reentry",
    };
    // Saving another setting sends this one along as it was shown, which is no choice.
    let shown = settings[key] == BY_ITSELF && stops_on_reply(&settings.to_string(), &draft) == on;
    if settings[key] == on || shown {
        return Ok(SettingSaved::Yes);
    }
    settings[key] = on.into();
    tx.execute(
        "UPDATE workflows SET settings = ?1, updated_at = ?2 WHERE id = ?3",
        params![settings.to_string(), now, id],
    )?;
    db::activity(
        &tx,
        actor,
        match (key, on) {
            ("reentry", true) => "let people re-enter workflow",
            ("reentry", false) => "stopped people re-entering workflow",
            ("stopOnBooking", true) => "set workflow to stop when they book",
            ("stopOnBooking", false) => "set workflow to keep going when they book",
            (_, true) => "set workflow to stop when they reply",
            (_, false) => "set workflow to keep going when they reply",
        },
        &format!("workflow:{id}"),
        "",
        now,
    )?;
    tx.commit()?;
    Ok(SettingSaved::Yes)
}

pub enum RunStopped {
    Yes,
    Missing,
    AlreadyEnded,
}

/// A person stops an active run, or a finished one whose message is still to go. The step it
/// waits on is never applied afterwards; its recorded steps stay as history.
pub fn stop_run(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<RunStopped> {
    let tx = db::unit(c)?;
    let Some((state, workflow_id)) = tx
        .query_row(
            "SELECT state, workflow_id FROM runs WHERE id = ?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(RunStopped::Missing);
    };
    let alerts = crate::alerts::stop(&tx, id, 0)?;
    if state != "running" && state != "waiting" {
        let unsent = tx.execute(
            "UPDATE messages SET state = 'discarded' WHERE run_id = ?1 AND state = 'queued'",
            [id],
        )?;
        if unsent + alerts == 0 {
            return Ok(RunStopped::AlreadyEnded);
        }
    }
    crate::cx::hold_replies(&tx, id, 0)?;
    // One that had finished keeps how it ended.
    tx.execute(
        "UPDATE runs SET state = 'stopped', end_reason = ?1, ended_at = ?2, due_at = NULL, waiting_for = NULL
         WHERE id = ?3 AND state IN ('running', 'waiting')",
        params![format!("stopped by {actor}"), now, id],
    )?;
    db::activity(
        &tx,
        actor,
        "stopped workflow run",
        &format!("run:{id}"),
        &format!("workflow:{workflow_id}"),
        now,
    )?;
    tx.commit()?;
    Ok(RunStopped::Yes)
}

pub enum Retried {
    Yes,
    Missing,
    /// Why not, in words for the person who asked.
    No(&'static str),
}

/// Why a run can't go on from the step that failed, or None when it can: only where that step
/// surely did nothing yet, and only where the run could start now. None too when there is no
/// such run.
pub fn retry_refused(c: &Connection, id: i64) -> rusqlite::Result<Option<&'static str>> {
    let Some((state, workflow, contact, node, definition, on, settings, archived, gone, ended)) = c
        .query_row(
            "SELECT r.state, r.workflow_id, r.contact_id, r.node_id, v.definition, w.state = 'on',
                    w.settings, k.archived_at IS NOT NULL, w.deleted_at IS NOT NULL, r.ended_at
             FROM runs r JOIN workflow_versions v ON v.id = r.version_id
             JOIN workflows w ON w.id = r.workflow_id JOIN contacts k ON k.id = r.contact_id
             WHERE r.id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, bool>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, bool>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    if state != "failed" {
        return Ok(Some("That run hasn't failed."));
    }
    // Whether the step had a record from before it failed, and whether it wrote a message,
    // whatever became of that.
    let failed: Option<(String, Option<String>, bool, bool)> = c
        .query_row(
            "SELECT coalesce(result, ''), error_code, started_at < ended_at,
                    EXISTS (SELECT 1 FROM messages WHERE run_id = ?1 AND node_id = ?2)
             FROM run_steps WHERE run_id = ?1 AND node_id = ?2 AND state = 'failed'",
            params![id, node],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((result, code, earlier, wrote)) = failed else {
        return Ok(Some("This run can't go on from where it ended."));
    };
    let def: Value = serde_json::from_str(&definition).unwrap_or(Value::Null);
    let n = &def["nodes"][&node];
    let undone = match code.as_deref() {
        // Its change was undone with it, unless the step had ended before.
        Some("step_error") => !earlier || n["type"] == "wait",
        code => n["type"] != "web_request" || webstep::may_repeat(n, &result, code),
    };
    if wrote || !undone {
        return Ok(Some(
            "This step may have gone through already, and it could happen twice.",
        ));
    }
    if gone {
        return Ok(Some("This workflow was deleted."));
    }
    if !on {
        return Ok(Some("Turn the workflow on first."));
    }
    if archived {
        return Ok(Some("This contact is archived."));
    }
    let rebooked: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM runs r JOIN events e ON e.contact_id = r.contact_id AND e.id > r.event_id
         WHERE r.id = ?1 AND r.booking_id IS NOT NULL AND e.type IN ('booking_moved', 'booking_cancelled')
           AND json_extract(e.data, '$.bookingId') = r.booking_id)",
        [id],
        |r| r.get(0),
    )?;
    if rebooked {
        return Ok(Some("The booking was moved or cancelled since."));
    }
    // Undoing a no-show ended whatever it had led to, this run's workflow or one before it.
    let undone: bool = c.query_row(
        "WITH RECURSIVE led (event) AS (
           SELECT event_id FROM runs WHERE id = ?1
           UNION
           SELECT r.event_id FROM led JOIN events e ON e.id = led.event JOIN runs r ON r.id = e.cause_run_id)
         SELECT EXISTS (SELECT 1 FROM led JOIN events e ON e.id = led.event
           JOIN bookings b ON b.id = json_extract(e.data, '$.bookingId')
           WHERE e.type = 'booking_no_show'
             AND (b.no_show_at IS NULL OR b.start_at != json_extract(e.data, '$.startAt')))",
        [id],
        |r| r.get(0),
    )?;
    if undone {
        return Ok(Some("The no-show was undone since."));
    }
    // Either would have ended the run, had it still been going.
    let (wrote, booked): (bool, bool) = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE contact_id = ?1 AND direction = 'in'
             AND state = 'received' AND sender_checked = 1 AND auto_reply IS NULL AND created_at > ?2),
           EXISTS (SELECT 1 FROM events WHERE contact_id = ?1 AND type = 'booking_made' AND created_at > ?2)",
        params![contact, ended],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if wrote && stops_on_reply(&settings, &definition) {
        return Ok(Some("They replied since, and this workflow stops then."));
    }
    if booked && stops_on_booking(&settings) {
        return Ok(Some("They booked since, and this workflow stops then."));
    }
    let reentry = serde_json::from_str::<Value>(&settings).is_ok_and(|s| s["reentry"] == true);
    let already: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE workflow_id = ?1 AND contact_id = ?2
         AND state IN ('running', 'waiting'))",
        params![workflow, contact],
        |r| r.get(0),
    )?;
    if already && !reentry {
        return Ok(Some("This contact is already in the workflow."));
    }
    let (running, here) = active_runs(c, workflow)?;
    if running >= MAX_ACTIVE || here >= MAX_ACTIVE_WORKFLOW {
        return Ok(Some(
            "Too many people are in workflows now. Try again later.",
        ));
    }
    Ok(None)
}

/// Takes a failed run on from the step that failed, on the version it ran on. Steps before it
/// keep their records, so none runs again. In a paused workflow it goes on at Resume.
pub fn retry_run(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<Retried> {
    let tx = db::unit(c)?;
    if let Some(why) = retry_refused(&tx, id)? {
        return Ok(Retried::No(why));
    }
    let Some((workflow, node, cause, ended)) = tx
        .query_row(
            "SELECT workflow_id, node_id, cause, ended_at FROM runs WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Retried::Missing);
    };
    // Only a wait has a record from before it failed (`retry_refused`): it is over, and is not
    // waited again.
    tx.execute(
        "UPDATE run_steps SET state = 'waiting', ended_at = NULL, result = '', error_code = NULL
         WHERE run_id = ?1 AND node_id = ?2 AND error_code = 'step_error' AND started_at < ended_at",
        params![id, node],
    )?;
    tx.execute(
        "DELETE FROM run_steps WHERE run_id = ?1 AND node_id = ?2 AND state = 'failed'",
        params![id, node],
    )?;
    let by = db::Origin::of(actor).cause;
    let cause = if strictness(by) > strictness(&cause) {
        by
    } else {
        &cause
    };
    tx.execute(
        "UPDATE runs SET state = 'running', attempt = 0, due_at = ?1, ended_at = NULL,
           end_reason = NULL, cause = ?2, drafts_only = max(drafts_only, ?3) WHERE id = ?4",
        params![now, cause, by != "person", id],
    )?;
    // One that failed before a restore may have been tried again in the time the restore undid.
    if undone_since(&tx, ended)?.is_some() {
        hold_undone(&tx, "id", id, ended)?;
    }
    db::activity(
        &tx,
        actor,
        "tried workflow run again",
        &format!("run:{id}"),
        &format!("workflow:{workflow}"),
        now,
    )?;
    tx.commit()?;
    Ok(Retried::Yes)
}

pub enum HandStart {
    Started {
        run: i64,
        state: String,
    },
    /// Kept as a refused run for run history, but the caller is told it did not start.
    Refused {
        run: i64,
        reason: String,
    },
    MissingWorkflow,
    MissingContact,
    NotOn,
    Paused,
    WrongTrigger,
    AlreadyRunning,
}

/// Starts one contact by hand. The event and any run it starts commit together, so the
/// history always shows why the run exists; its cause is the person who asked.
pub fn start_by_hand(
    c: &Connection,
    workflow_id: i64,
    contact_id: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<HandStart> {
    let tx = db::unit(c)?;
    let Some((state, live, settings, held)) = tx
        .query_row(
            "SELECT w.state, v.definition, w.settings, w.paused_at IS NOT NULL FROM workflows w
             LEFT JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.id = ?1 AND w.deleted_at IS NULL",
            [workflow_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(HandStart::MissingWorkflow);
    };
    if state != "on" || live.is_none() {
        return Ok(HandStart::NotOn);
    }
    if held {
        return Ok(HandStart::Paused);
    }
    let contact_ok: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM contacts WHERE id = ?1 AND archived_at IS NULL)",
        [contact_id],
        |r| r.get(0),
    )?;
    if !contact_ok {
        return Ok(HandStart::MissingContact);
    }
    let definition: Value =
        serde_json::from_str(live.as_deref().unwrap_or("")).unwrap_or(Value::Null);
    let takes_hand = definition["triggers"]
        .as_array()
        .is_some_and(|triggers| triggers.iter().any(|t| t["type"] == "started_by_hand"));
    if !takes_hand {
        return Ok(HandStart::WrongTrigger);
    }
    let reentry = serde_json::from_str::<Value>(&settings).is_ok_and(|s| s["reentry"] == true);
    let active: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM runs WHERE workflow_id = ?1 AND contact_id = ?2
         AND state IN ('running', 'waiting'))",
        params![workflow_id, contact_id],
        |r| r.get(0),
    )?;
    if active && !reentry {
        return Ok(HandStart::AlreadyRunning);
    }
    let event = db::event(
        &tx,
        "started_by_hand",
        contact_id,
        None,
        json!({ "workflowId": workflow_id }).to_string(),
        &db::Origin::of(actor),
        now,
    )?;
    let started = tx
        .query_row(
            "SELECT id, state, end_reason FROM runs WHERE workflow_id = ?1 AND event_id = ?2",
            params![workflow_id, event],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((run, state, reason)) = started else {
        return Err(rusqlite::Error::InvalidQuery);
    };
    tx.commit()?;
    if state == "refused" {
        return Ok(HandStart::Refused {
            run,
            reason: reason.unwrap_or_default(),
        });
    }
    Ok(HandStart::Started { run, state })
}

pub fn list(c: &Connection) -> rusqlite::Result<Value> {
    let mut st = c.prepare(
        "SELECT w.id, w.name, w.state, v.number, w.draft_changed_by, w.updated_at,
                (SELECT count(*) FROM runs WHERE workflow_id = w.id AND state IN ('running', 'waiting')),
                (SELECT count(*) FROM runs WHERE workflow_id = w.id AND state = 'waiting'),
                (SELECT started_at FROM runs WHERE workflow_id = w.id AND state != 'refused'
                 ORDER BY started_at DESC LIMIT 1),
                ((SELECT count(*) FROM runs WHERE workflow_id = w.id AND state = 'failed') +
                 (SELECT count(*) FROM runs rr WHERE rr.workflow_id = w.id AND rr.state = 'refused'
                  AND rr.started_at > coalesce((
                    SELECT max(rs.started_at) FROM runs rs
                    WHERE rs.workflow_id = w.id AND rs.state = 'done'
                  ), 0))), w.paused_at IS NOT NULL
         FROM workflows w
         LEFT JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE w.deleted_at IS NULL ORDER BY w.name, w.id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "name": r.get::<_, String>(1)?,
                "state": r.get::<_, String>(2)?,
                "liveVersion": r.get::<_, Option<i64>>(3)?,
                "draftChangedBy": r.get::<_, Option<String>>(4)?,
                "updatedAt": r.get::<_, i64>(5)?,
                "activeRuns": r.get::<_, i64>(6)?,
                "waitingRuns": r.get::<_, i64>(7)?,
                "lastRunAt": r.get::<_, Option<i64>>(8)?,
                "troubleRuns": r.get::<_, i64>(9)?,
                "paused": r.get::<_, bool>(10)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({ "workflows": rows, "paused": paused(c)? }))
}

/// Workflows a key or an agent drafted that nobody has published yet: id, name and who.
pub fn agent_drafts(c: &Connection) -> rusqlite::Result<Vec<(i64, String, String)>> {
    let mut st = c.prepare_cached(
        "SELECT w.id, w.name, w.draft_changed_by, w.draft, v.definition
         FROM workflows w LEFT JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE w.draft_changed_by LIKE 'agent:%'
         ORDER BY w.updated_at DESC",
    )?;
    let read = |s: &str| serde_json::from_str::<Value>(s).ok();
    st.query_map([], |r| {
        let live: Option<String> = r.get(4)?;
        let draft: String = r.get(3)?;
        let differs = live.is_none_or(|v| read(&v) != read(&draft));
        Ok(differs.then_some((r.get(0)?, r.get(1)?, r.get(2)?)))
    })?
    .filter_map(Result::transpose)
    .collect()
}

pub fn view(c: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    let row = c
        .query_row(
            "SELECT w.name, w.state, w.draft, w.draft_changed_by, w.settings, v.number, v.definition,
                    v.published_by, v.published_at, w.paused_at IS NOT NULL
             FROM workflows w LEFT JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.id = ?1 AND w.deleted_at IS NULL",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, bool>(9)?,
                ))
            },
        )
        .optional()?;
    let Some((name, state, draft, changed_by, settings, number, live, by, at, held)) = row else {
        return Ok(None);
    };
    let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
    let mut shown = parse(&settings);
    if shown["stopOnReply"] == BY_ITSELF {
        shown["stopOnReply"] = stops_on_reply(&settings, &draft).into();
    }
    let draft = parse(&draft);
    Ok(Some(json!({
        "id": id,
        "name": name,
        "state": state,
        "paused": held,
        "settings": shown,
        "draft": draft,
        "draftChangedBy": changed_by,
        "problems": problems_json(&validate_for(c, Some(id), &draft)?),
        "live": number.map(|n| json!({
            "version": n,
            "definition": live.as_deref().map(parse),
            "publishedBy": by,
            "publishedAt": at,
        })),
    })))
}

pub const RUN_PAGE: i64 = 50;

fn run_steps_json(c: &Connection, run_id: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached(
        "SELECT node_id, state, started_at, ended_at, late_ms, result, error_code FROM run_steps
         WHERE run_id = ?1 ORDER BY started_at, node_id",
    )?;
    st.query_map([run_id], |s| {
        Ok(json!({
            "node": s.get::<_, String>(0)?,
            "state": s.get::<_, String>(1)?,
            "startedAt": s.get::<_, i64>(2)?,
            "endedAt": s.get::<_, Option<i64>>(3)?,
            "lateMs": s.get::<_, Option<i64>>(4)?,
            "result": s.get::<_, Option<String>>(5)?,
            "errorCode": s.get::<_, Option<String>>(6)?,
        }))
    })?
    .collect()
}

/// A run's steps for its screen: also the output each followed, and what became of its message.
/// A run records a step once, so a published version bounds the rows. The last column is no time
/// for a request held for a person (`webstep::HELD`).
pub(crate) const SCREEN_STEPS: &str =
    "SELECT s.node_id, s.state, s.started_at, s.ended_at, s.late_ms, s.result, s.took,
            m.channel, m.state, m.error_code, m.sent_at, s.output, nullif(j.due_at, 9223372036854775807)
     FROM run_steps s LEFT JOIN messages m ON m.run_id = s.run_id AND m.node_id = s.node_id
     LEFT JOIN step_jobs j ON j.run_id = s.run_id AND j.node_id = s.node_id
       AND j.state = 'queued' AND j.attempts > 0
     WHERE s.run_id = ?1 ORDER BY s.started_at, s.node_id LIMIT ?2";

fn screen_steps(c: &Connection, run_id: i64) -> rusqlite::Result<Vec<Value>> {
    let mut st = c.prepare_cached(SCREEN_STEPS)?;
    st.query_map(params![run_id, MAX_NODES as i64], |s| {
        let message = s.get::<_, Option<String>>(7)?;
        Ok(json!({
            "node": s.get::<_, String>(0)?,
            "state": s.get::<_, String>(1)?,
            "startedAt": s.get::<_, i64>(2)?,
            "endedAt": s.get::<_, Option<i64>>(3)?,
            "lateMs": s.get::<_, Option<i64>>(4)?,
            "result": s.get::<_, Option<String>>(5)?,
            "took": s.get::<_, Option<String>>(6)?,
            // The values a web request saved: another service's text.
            "values": s.get::<_, Option<String>>(11)?
                .and_then(|o| serde_json::from_str::<Value>(&o).ok()),
            "nextTry": s.get::<_, Option<i64>>(12)?,
            "message": match message {
                Some(channel) => json!({
                    "channel": channel,
                    "state": s.get::<_, String>(8)?,
                    "error": s.get::<_, Option<String>>(9)?,
                    "sentAt": s.get::<_, Option<i64>>(10)?,
                }),
                None => Value::Null,
            },
        }))
    })?
    .collect()
}

fn run_json(c: &Connection, r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: i64 = r.get(0)?;
    let steps = run_steps_json(c, id)?;
    let mut o = Map::new();
    o.insert("id".into(), id.into());
    o.insert("workflowId".into(), r.get::<_, i64>(1)?.into());
    o.insert("version".into(), r.get::<_, i64>(2)?.into());
    o.insert("contactId".into(), r.get::<_, i64>(3)?.into());
    o.insert("cause".into(), r.get::<_, String>(4)?.into());
    o.insert("state".into(), r.get::<_, String>(5)?.into());
    o.insert("node".into(), r.get::<_, String>(6)?.into());
    o.insert("dueAt".into(), r.get::<_, Option<i64>>(7)?.into());
    o.insert("waitingFor".into(), r.get::<_, Option<String>>(8)?.into());
    o.insert("startedAt".into(), r.get::<_, i64>(9)?.into());
    o.insert("endedAt".into(), r.get::<_, Option<i64>>(10)?.into());
    o.insert("endReason".into(), r.get::<_, Option<String>>(11)?.into());
    o.insert("steps".into(), Value::Array(steps));
    Ok(Value::Object(o))
}

const RUN_COLUMNS: &str =
    "r.id, r.workflow_id, v.number, r.contact_id, r.cause, r.state, r.node_id, r.due_at,
    r.waiting_for, r.started_at, r.ended_at, r.end_reason
    FROM runs r JOIN workflow_versions v ON v.id = r.version_id";

/// Run history for one workflow, newest first, 50 a page; `before` is the last id seen.
pub fn runs_page(
    c: &Connection,
    workflow_id: i64,
    state: Option<&str>,
    before: Option<i64>,
) -> rusqlite::Result<Option<Value>> {
    if !workflow_exists(c, workflow_id)? {
        return Ok(None);
    }
    let mut st = c.prepare(&format!(
        "SELECT {RUN_COLUMNS} WHERE r.workflow_id = ?1 AND r.id < ?2 AND (?3 IS NULL OR r.state = ?3)
         ORDER BY r.id DESC LIMIT ?4"
    ))?;
    let mut rows = st.query(params![
        workflow_id,
        before.unwrap_or(i64::MAX),
        state,
        RUN_PAGE + 1
    ])?;
    let mut runs = Vec::new();
    while let Some(r) = rows.next()? {
        runs.push(run_json(c, r)?);
    }
    let next = (runs.len() as i64 > RUN_PAGE).then(|| {
        runs.pop();
        runs.last().map(|r| r["id"].clone())
    });
    Ok(Some(json!({ "runs": runs, "next": next.flatten() })))
}

pub fn run(c: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    let mut st = c.prepare(&format!("SELECT {RUN_COLUMNS} WHERE r.id = ?1"))?;
    let mut rows = st.query([id])?;
    match rows.next()? {
        Some(r) => Ok(Some(run_json(c, r)?)),
        None => Ok(None),
    }
}

/// Run rows for the screen: one bounded page with the contact display fields.
pub fn runs_screen(
    c: &Connection,
    workflow_id: i64,
    state: Option<&str>,
    before: Option<i64>,
) -> rusqlite::Result<Option<Value>> {
    if !workflow_exists(c, workflow_id)? {
        return Ok(None);
    }
    let filter = match state {
        Some("waiting") => "AND r.state = 'waiting'",
        Some("done") => "AND r.state = 'done'",
        Some("stopped") => "AND r.state = 'stopped'",
        Some("refused") => "AND r.state = 'refused'",
        Some("trouble") => "AND r.state IN ('failed', 'refused')",
        _ => "",
    };
    let sql = format!(
        "SELECT r.id, r.workflow_id, v.number, r.contact_id, r.cause, r.state, r.node_id,
                r.due_at, r.waiting_for, r.started_at, r.ended_at, r.end_reason,
                c.first_name, c.last_name, c.email, c.phone, e.type, e.actor, e.cause,
                (SELECT count(*) FROM run_steps s
                 LEFT JOIN messages m ON m.run_id = s.run_id AND m.node_id = s.node_id
                 WHERE s.run_id = r.id AND (s.state = 'skipped' OR m.state = 'failed')
                   AND json_extract(v.definition, '$.nodes.\"' || s.node_id || '\".type')
                       IN ('send_email', 'send_text'))
         FROM runs r JOIN workflow_versions v ON v.id = r.version_id
         JOIN contacts c ON c.id = r.contact_id
         JOIN events e ON e.id = r.event_id
         WHERE r.workflow_id = ?1 AND r.id < ?2 {filter}
         ORDER BY r.id DESC LIMIT ?3"
    );
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params![
        workflow_id,
        before.unwrap_or(i64::MAX),
        RUN_PAGE + 1
    ])?;
    let mut runs = Vec::new();
    while let Some(r) = rows.next()? {
        runs.push(json!({
            "id": r.get::<_, i64>(0)?,
            "workflowId": r.get::<_, i64>(1)?,
            "version": r.get::<_, i64>(2)?,
            "contactId": r.get::<_, i64>(3)?,
            "cause": r.get::<_, String>(4)?,
            "state": r.get::<_, String>(5)?,
            "node": r.get::<_, String>(6)?,
            "dueAt": r.get::<_, Option<i64>>(7)?,
            "waitingFor": r.get::<_, Option<String>>(8)?,
            "startedAt": r.get::<_, i64>(9)?,
            "endedAt": r.get::<_, Option<i64>>(10)?,
            "endReason": r.get::<_, Option<String>>(11)?,
            "contactFirstName": r.get::<_, String>(12)?,
            "contactLastName": r.get::<_, String>(13)?,
            "contactEmail": r.get::<_, Option<String>>(14)?,
            "contactPhone": r.get::<_, Option<String>>(15)?,
            "eventType": r.get::<_, String>(16)?,
            "eventActor": r.get::<_, String>(17)?,
            "eventCause": r.get::<_, String>(18)?,
            "notSent": r.get::<_, i64>(19)?,
        }));
    }
    let next = (runs.len() as i64 > RUN_PAGE).then(|| {
        runs.pop();
        runs.last().map(|r| r["id"].as_i64().unwrap_or(0))
    });
    Ok(Some(json!({ "runs": runs, "next": next.flatten() })))
}

/// One run for its screen: its step history plus the contact, workflow, starting event and the
/// definition of the version it ran on.
pub fn run_screen(c: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    let row = c
        .query_row(
            "SELECT r.id, r.workflow_id, v.number, r.contact_id, r.cause, r.state, r.node_id,
                    r.due_at, r.waiting_for, r.started_at, r.ended_at, r.end_reason,
                    c.first_name, c.last_name, c.email, c.phone,
                    w.name || iif(w.deleted_at IS NULL, '', ' (deleted)'), v.definition,
                    e.type, e.actor, e.data, e.cause, w.paused_at IS NOT NULL
             FROM runs r JOIN workflow_versions v ON v.id = r.version_id
             JOIN contacts c ON c.id = r.contact_id
             JOIN workflows w ON w.id = r.workflow_id
             JOIN events e ON e.id = r.event_id
             WHERE r.id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, String>(16)?,
                    r.get::<_, String>(17)?,
                    r.get::<_, String>(18)?,
                    r.get::<_, String>(19)?,
                    r.get::<_, String>(20)?,
                    r.get::<_, String>(21)?,
                    r.get::<_, bool>(22)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        workflow_id,
        version,
        contact_id,
        cause,
        state,
        node,
        due_at,
        waiting_for,
        started_at,
        ended_at,
        end_reason,
        first,
        last,
        email,
        phone,
        workflow,
        definition,
        event_type,
        event_actor,
        event_data,
        event_cause,
        workflow_paused,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(json!({
        "id": id,
        "workflowId": workflow_id,
        "version": version,
        "contactId": contact_id,
        "cause": cause,
        "state": state,
        "node": node,
        "dueAt": due_at,
        "waitingFor": waiting_for,
        "startedAt": started_at,
        "endedAt": ended_at,
        "endReason": end_reason,
        "contactFirstName": first,
        "contactLastName": last,
        "contactEmail": email,
        "contactPhone": phone,
        "workflowName": workflow,
        "workflowGone": !workflow_exists(c, workflow_id)?,
        "workflowPaused": workflow_paused,
        "definition": definition,
        "eventType": event_type,
        "eventActor": event_actor,
        "eventData": event_data,
        "eventCause": event_cause,
        "steps": screen_steps(c, id)?,
        "alerts": crate::alerts::said(c, id)?,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pass_with_no_time_left_still_runs_one_due_step() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c, Path::new(":memory:"), db::MIGRATIONS).unwrap();
        let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
            "nodes": { "a": { "type": "add_tag", "tag": "x", "next": null } } });
        let (id, _) = create(&c, "Test", &def, "person:a@example.com", 1).unwrap();
        publish(&c, id, "person:a@example.com", 1).unwrap();
        switch(&c, id, true, "person:a@example.com", 1).unwrap();
        for n in 0..2 {
            let new = db::NewContact {
                first_name: "Ada".into(),
                last_name: String::new(),
                email: Some(format!("a{n}@example.com")),
                phone: None,
                company: String::new(),
            };
            db::add_contact(&c, &new, "", "person:a@example.com", 1).unwrap();
        }
        // A stopped clock: no time passes during the step, and the pass still stops after one.
        let stopped = std::time::Instant::now();
        assert_eq!(
            tick_within(&mut c, 1, Duration::ZERO, || stopped).unwrap(),
            1
        );
    }

    /// A running webhook workflow people may be in twice. The first time through it tags and adds
    /// a task; then an "interested" post goes to step e and any other to f.
    fn first_time(e: Value, f: Value) -> (Connection, String) {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c, Path::new(":memory:"), db::MIGRATIONS).unwrap();
        let by = "person:a@example.com";
        let mut def = json!({ "v": 2, "start": "a",
            "triggers": [{ "type": "webhook", "email": "/email", "save": [{ "name": "event", "path": "/event" }] }],
            "nodes": {
                "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "lead" }] }, "yes": "d", "no": "b" },
                "b": { "type": "add_tag", "tag": "lead", "next": "c" },
                "c": { "type": "add_task", "title": "Call them", "next": "d" },
                "d": { "type": "if", "when": { "all": [{ "field": "value", "name": "event", "op": "is", "value": "interested" }] }, "yes": "e", "no": "f" },
                "e": e, "f": f,
            } });
        if def["nodes"]["e"]["type"] == "wait" {
            def["nodes"]["g"] = json!({ "type": "add_note", "body": "later", "next": null });
        }
        let (id, problems) = create(&c, "Test", &def, by, 1).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        publish(&c, id, by, 1).unwrap();
        switch(&c, id, true, by, 1).unwrap();
        set_reentry(&c, id, true, by, 1).unwrap();
        let key = c
            .query_row("SELECT key FROM workflow_hooks", [], |r| r.get(0))
            .unwrap();
        (c, key)
    }

    fn post(c: &Connection, key: &str, who: usize, event: &str, now: i64) {
        let body = json!({ "email": format!("p{who}@example.com"), "event": event });
        crate::flowhook::receive(c, key, body.to_string().as_bytes(), &body, 0, now).unwrap();
    }

    fn number(c: &Connection, from: &str) -> i64 {
        c.query_row(&format!("SELECT count(*) FROM {from}"), [], |r| r.get(0))
            .unwrap()
    }

    /// Passes until nothing is due, with time for a full batch in each or for one step only.
    fn drain(c: &mut Connection, now: i64, budget: Duration) {
        let mut passes = 0;
        while tick_within(c, now, budget, std::time::Instant::now).unwrap() > 0 {
            passes += 1;
            assert!(passes < 500, "the passes never end");
        }
    }

    #[test]
    fn two_events_at_once_act_in_the_order_they_arrived() {
        let now = 1_700_000_000_000;
        for budget in [Duration::from_secs(60), Duration::ZERO] {
            for order in [
                ["interested", "meeting_request"],
                ["meeting_request", "interested"],
            ] {
                let to = |stage: i64| json!({ "type": "create_deal", "title": "Lead", "stageId": stage, "ifOpen": "move", "next": null });
                let (mut c, key) = first_time(to(1), to(2));
                // More people than one pass takes, and both of each one's posts in before any step.
                for event in order {
                    for who in 0..BATCH + 5 {
                        post(&c, &key, who, event, now);
                    }
                }
                let people = (BATCH + 5) as i64;
                drain(&mut c, now, budget);
                assert_eq!(
                    number(&c, "runs WHERE state = 'done'"),
                    2 * people,
                    "{order:?}"
                );
                assert_eq!(number(&c, "tasks"), people, "{order:?}");
                assert_eq!(number(&c, "deals"), people, "{order:?}");
                let last = if order[1] == "interested" { 1 } else { 2 };
                assert_eq!(
                    number(&c, &format!("deals WHERE stage_id = {last}")),
                    people,
                    "{order:?}"
                );
                assert_eq!(number(&c, "runs WHERE due_at IS NOT NULL"), 0);
            }
        }
    }

    #[test]
    fn a_run_in_a_real_wait_holds_nobody_back() {
        let now = 1_700_000_000_000;
        let note = json!({ "type": "add_note", "body": "meeting", "next": null });
        let wait = json!({ "type": "wait", "for": { "days": 1 }, "next": "g" });
        let (mut c, key) = first_time(wait, note);
        post(&c, &key, 1, "interested", now);
        post(&c, &key, 1, "meeting_request", now);
        drain(&mut c, now, Duration::from_secs(60));
        assert_eq!(number(&c, "notes WHERE body = 'meeting'"), 1);
        assert_eq!(number(&c, "tasks"), 1);
        // Only the wait is left, and it is what HighWest is woken for: no pass runs before it.
        assert_eq!(next_wake(&c, now).unwrap(), Some(now + DAY));
        drain(&mut c, now + DAY, Duration::from_secs(60));
        assert_eq!(number(&c, "notes WHERE body = 'later'"), 1);
        assert_eq!(number(&c, "runs WHERE state = 'done'"), 2);
        // Nor does one with no time to wake at: here, a run a person has to move on.
        post(&c, &key, 2, "interested", now + DAY);
        c.execute(
            "UPDATE runs SET state = 'waiting', due_at = NULL WHERE state = 'running'",
            [],
        )
        .unwrap();
        post(&c, &key, 2, "meeting_request", now + DAY);
        drain(&mut c, now + DAY, Duration::from_secs(60));
        assert_eq!(number(&c, "notes WHERE body = 'meeting'"), 2);
    }

    #[test]
    fn a_run_page_reads_its_steps_and_messages_only_through_keys() {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate(&mut c, Path::new(":memory:"), db::MIGRATIONS).unwrap();
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {SCREEN_STEPS}"))
            .unwrap()
            .query_map(params![1, 50], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .all(|line| !line.starts_with("SCAN") && !line.contains("AUTOMATIC")),
            "{plan:?}"
        );
        assert!(
            plan.iter().any(|line| line.starts_with("SEARCH m ")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_reply_holds_a_word_whole_and_in_any_case() {
        for (message, word) in [
            ("YES please", "yes"),
            ("ok, call me back!", "Call me"),
            ("I don\u{2019}t know", "don't"),
        ] {
            assert!(holds_word(message, word), "{message}");
        }
        for (message, word) in [
            ("yesterday", "yes"),
            ("call. Not me", "call me"),
            ("hi", "?"),
        ] {
            assert!(!holds_word(message, word), "{message}");
        }
    }

    #[test]
    fn durations_and_times_of_day_are_strict() {
        assert_eq!(duration_ms(&json!({ "days": 3 })), Some(3 * DAY));
        assert_eq!(
            duration_ms(&json!({ "hours": 1, "minutes": 30 })),
            Some(90 * MINUTE)
        );
        assert_eq!(duration_ms(&json!({ "weeks": 1 })), None);
        assert_eq!(duration_ms(&json!({ "days": -1 })), None);
        assert_eq!(time_of_day(&json!("09:00")), Some((9, 0)));
        for bad in ["9:00", "24:00", "09:60", "0900", "+9:00", " 9:00"] {
            assert_eq!(time_of_day(&json!(bad)), None, "{bad}");
        }
    }
}
