//! What the editor's forms do to a draft. A field sent back as the panel showed it is left as
//! stored, whatever shape it has there, so saving without editing never changes a workflow.

use crate::db::Stage;
pub use crate::engine::outputs;
use crate::engine::{MAX_DEAL_VALUE, leading_to, needs_version_2};
use crate::web::{clean, clean_note, money_input};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

pub type Fields = BTreeMap<String, String>;
type Refused = &'static str;

pub const UNREADABLE: Refused = "That couldn't be saved. Check the step fields.";
pub const NO_STEP: Refused = "That step doesn't exist.";
pub const TWO_PATHS: Refused = "This step has two paths. Choose which one to keep.";
pub const NO_PATH: Refused = "That path doesn't exist.";
pub const ONTO_ITSELF: Refused = "A step can't be moved after itself.";
pub const ALREADY_THERE: Refused = "The step is already there.";
pub const CANT_MOVE: Refused = "Only a step with one path after it can be moved.";
pub const WOULD_BREAK: Refused = "That move would leave steps nothing leads to, or a loop.";
pub const TOO_MANY_TRIGGERS: Refused = "A workflow can have 5 triggers at most.";
pub const REPLIED_FIRST: Refused = "Remove the steps under \u{201c}If they reply\u{201d} first.";
pub const HAPPENED_FIRST: Refused = "Remove the steps under \u{201c}If it happens\u{201d} first.";
pub const LOOP: Refused = "That would make a loop.";
pub const ONLY_AT_END: Refused = "Only the end of a path can join another step.";
pub const NOT_MONEY: Refused = "Type a number, like 1200.";

/// The name of the Stop step the editor starts a new workflow with.
pub const FIRST_STOP: &str = "a";

/// Every key a line can be stored under.
const LINES: [&str; 7] = [
    "next", "yes", "no", "replied", "happened", "failed", "handoff",
];

pub const TRIGGERS: [(&str, &str); 17] = [
    ("contact_added", "Contact added"),
    ("started_by_hand", "Started by hand"),
    ("tag_added", "Tag added"),
    ("deal_moved", "Opportunity moved"),
    ("deal_created", "Opportunity created"),
    ("form_submitted", "Form submitted"),
    ("contact_replied", "Contact replied"),
    ("call_missed", "Missed call"),
    ("website_visited", "Visits the website"),
    ("call_ended", "Incoming call ended"),
    ("webhook", "Webhook received"),
    ("daily", "Every day"),
    ("booking_made", "Booking made"),
    ("booking_moved", "Booking rescheduled"),
    ("booking_cancelled", "Booking cancelled"),
    ("booking_ended", "Booking ended"),
    ("booking_no_show", "Booking no-show"),
];

/// What a wait can wait for.
pub const EVENTS: [(&str, &str); 4] = [
    ("tag_added", "A tag is added"),
    ("deal_moved", "An opportunity is moved"),
    ("form_submitted", "A form is submitted"),
    ("booking_made", "A booking is made"),
];

// ---- What a field shows --------------------------------------------------------------------

/// A value as a one-line box holds it: the browser drops line breaks.
pub fn line(s: &str) -> String {
    s.replace(['\r', '\n'], "").replace('\0', "\u{fffd}")
}

/// A value as a large box holds it: every line break reads as one newline.
pub fn area(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "\u{fffd}")
}

pub fn shown_text(v: &Value) -> String {
    line(v.as_str().unwrap_or(""))
}

/// A new deal's currency: USD when the draft names none.
pub fn shown_currency(n: &Value) -> String {
    match &n["currency"] {
        Value::Null => "USD".into(),
        other => shown_id(other),
    }
}

/// A new deal's value as a person types it.
pub fn shown_value(n: &Value) -> String {
    n["valueCents"].as_i64().filter(|v| *v >= 0).map_or_else(
        || shown_id(&n["valueCents"]),
        |v| money_input(v, &shown_currency(n)),
    )
}

/// A step kept from another currency is read as dollars once a person saves it, having been
/// shown which it was.
fn edit_value(n: &mut Value, form: &Fields) -> Result<(), Refused> {
    let (was, shown) = (shown_currency(n), shown_value(n));
    let value = form.get("value").unwrap_or(&shown);
    if was == "USD" && *value == shown {
        return Ok(());
    }
    if value.is_empty() {
        remove(n, "valueCents");
    } else {
        // The deal form's reader, so "$1,200" is read here too.
        let (cents, _) =
            crate::web::validate_value_currency(value, "USD").map_err(|_| NOT_MONEY)?;
        if cents > MAX_DEAL_VALUE {
            return Err(NOT_MONEY);
        }
        n["valueCents"] = cents.into();
    }
    if was != "USD" {
        remove(n, "currency");
    }
    Ok(())
}

pub fn shown_number(v: &Value) -> String {
    v.as_i64().map_or_else(String::new, |n| n.to_string())
}

/// What a list of ids has selected. Anything unexpected is shown as itself, never swapped for
/// the first choice.
pub fn shown_id(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => line(s),
        other => other.to_string(),
    }
}

pub fn duration_parts(v: &Value) -> (i64, &'static str) {
    let part = |key: &str| v.get(key).and_then(Value::as_i64).unwrap_or(0);
    let total = part("days")
        .saturating_mul(1440)
        .saturating_add(part("hours").saturating_mul(60))
        .saturating_add(part("minutes"));
    if total > 0 && total % 1440 == 0 {
        (total / 1440, "day")
    } else if total > 0 && total % 60 == 0 {
        (total / 60, "hour")
    } else if total > 0 {
        (total, "minute")
    } else {
        (5, "minute")
    }
}

#[derive(PartialEq)]
pub struct Wait {
    pub kind: &'static str,
    pub value: String,
    pub unit: String,
    pub until: String,
    /// Which days, as the list of choices names them: "" is any day.
    pub day: String,
    /// When its window closes, if it has one.
    pub end: String,
}

/// Every weekday from Monday to Friday, as one choice.
pub const WEEKDAYS: &str = "weekdays";

fn shown_day(days: &Value) -> String {
    let days: Vec<&str> = days
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if days == crate::engine::DAYS[..5] {
        WEEKDAYS.into()
    } else {
        days.join(",")
    }
}

/// A time as a time box shows it: nothing for text that is not a time.
fn shown_time(v: &Value) -> String {
    v.as_str()
        .filter(|s| {
            s.len() == 5
                && s.split_once(':').is_some_and(|(h, m)| {
                    h.len() == 2
                        && h.parse::<u8>().is_ok_and(|h| h < 24)
                        && m.parse::<u8>().is_ok_and(|m| m < 60)
                })
        })
        .unwrap_or("")
        .to_owned()
}

/// Where a kind of wait keeps its length.
fn length_key(kind: &str) -> &'static str {
    match kind {
        "reply" => "reply",
        "before" => "before",
        "event" => "limit",
        _ => "for",
    }
}

pub fn shown_wait(n: &Value) -> Wait {
    let kind = if n["until"].is_string() {
        "until"
    } else if !n["reply"].is_null() {
        "reply"
    } else if !n["event"].is_null() {
        "event"
    } else if !n["before"].is_null() {
        "before"
    } else {
        "for"
    };
    let (value, unit) = duration_parts(&n[length_key(kind)]);
    Wait {
        kind,
        value: value.to_string(),
        unit: format!("{unit}s"),
        until: shown_time(&n["until"]),
        day: shown_day(&n["days"]),
        end: shown_time(&n["windowEnd"]),
    }
}

pub const CONDITION_FIELDS: [(&str, &str); 12] = [
    ("tag", "Tag"),
    ("email", "Email"),
    ("phone", "Phone"),
    ("owner", "Owner"),
    ("deal_stage", "Opportunity stage"),
    ("text_consent", "Text consent"),
    ("reply", "Reply"),
    ("no_show", "Booking"),
    ("opted_out", "Opted out"),
    // Offered only where there is more than one trigger.
    ("trigger", "What started it"),
    // Offered only once Settings has one.
    ("custom", "A custom field"),
    // Offered only where a step before saves one; the panel says where from.
    ("value", "A saved value"),
];

pub fn operations(field: &str) -> &'static [(&'static str, &'static str)] {
    match field {
        "tag" => &[("has", "has"), ("lacks", "does not have")],
        "email" | "phone" => &[("set", "is set"), ("unset", "is not set")],
        "owner" => &[("is", "is"), ("set", "has one"), ("unset", "has none")],
        "deal_stage" => &[("is", "is")],
        "opted_out" => &[
            ("any", "of email or texts"),
            ("email", "of email"),
            ("text", "of texts"),
            ("none", "of neither"),
        ],
        "trigger" => &[("is", "is"), ("not", "is not")],
        "text_consent" => &[("yes", "is yes"), ("no", "is no")],
        "no_show" => &[("yes", "was a no-show"), ("no", "was not a no-show")],
        "reply" => &[("none", "no reply in days:"), ("some", "replied in days:")],
        "value" => &[
            ("is", "is"),
            ("not", "is not"),
            ("one_of", "is one of"),
            ("contains", "contains"),
            ("set", "is set"),
        ],
        // Only a webhook's "Only when" asks about the post itself.
        "post" => &[
            ("is", "is"),
            ("not", "is not"),
            ("one_of", "is one of"),
            ("set", "is set"),
        ],
        "custom" => &[
            ("is", "is"),
            ("not", "is not"),
            ("one_of", "is one of"),
            ("contains", "contains"),
            ("set", "is set"),
            ("unset", "is not set"),
        ],
        _ => &[],
    }
}

#[derive(PartialEq)]
pub struct Condition {
    pub field: String,
    pub op: String,
    pub text: String,
    pub stage: String,
    /// Which saved value, the custom field's key, or where in a post.
    pub name: String,
    /// The saved value a custom field is compared with, instead of `text`.
    pub from: String,
}

pub fn shown_condition(cond: Option<&Value>) -> Condition {
    let get = |key: &str| cond.and_then(|c| c[key].as_str()).filter(|s| !s.is_empty());
    let field = line(get("field").unwrap_or("tag"));
    let op = line(get("op").unwrap_or_else(|| operations(&field).first().map_or("", |o| o.0)));
    let value = cond.map_or(String::new(), |c| shown_id(&c["value"]));
    let when = |yes: bool| if yes { value.clone() } else { String::new() };
    Condition {
        text: when(matches!(
            field.as_str(),
            "tag" | "owner" | "value" | "custom" | "post" | "reply" | "trigger"
        )),
        stage: when(field == "deal_stage"),
        name: line(get("name").unwrap_or("")),
        from: line(get("valueFrom").unwrap_or("")),
        field,
        op,
    }
}

/// The condition rows of an If step or a trigger, and whether all or any of them must hold.
pub fn conditions(n: &Value) -> (&'static str, &[Value]) {
    let all = n["when"]["all"].as_array();
    match all.or_else(|| n["when"]["any"].as_array()) {
        Some(rows) if all.is_none() => ("any", rows),
        Some(rows) => ("all", rows),
        None => ("all", &[]),
    }
}

// ---- Saving ----------------------------------------------------------------------------------

fn cut(s: &str, max: usize) -> Result<String, Refused> {
    if s.chars().count() > max {
        Err(UNREADABLE)
    } else {
        Ok(clean(s))
    }
}

fn number(raw: &str) -> Result<i64, Refused> {
    if raw.len() > 10 {
        return Err(UNREADABLE);
    }
    raw.parse().map_err(|_| UNREADABLE)
}

fn edit_line(n: &mut Value, key: &str, form: &Fields, max: usize) -> Result<(), Refused> {
    if let Some(sent) = form.get(key)
        && *sent != shown_text(&n[key])
    {
        n[key] = cut(sent, max)?.into();
    }
    Ok(())
}

fn edit_area(n: &mut Value, key: &str, form: &Fields, max: usize) -> Result<(), Refused> {
    if let Some(sent) = form.get(key)
        && area(sent) != area(n[key].as_str().unwrap_or(""))
    {
        if sent.replace("\r\n", "\n").chars().count() > max {
            return Err(UNREADABLE);
        }
        n[key] = clean_note(sent).into();
    }
    Ok(())
}

fn remove(n: &mut Value, key: &str) {
    if let Some(o) = n.as_object_mut() {
        o.remove(key);
    }
}

/// A stage or form picked from a list: "" takes the key away.
fn edit_id(
    n: &mut Value,
    key: &str,
    form: &Fields,
    exists: impl Fn(i64) -> bool,
) -> Result<(), Refused> {
    if let Some(sent) = form.get(key)
        && *sent != shown_id(&n[key])
    {
        if sent.is_empty() {
            remove(n, key);
        } else {
            let id = number(sent)?;
            if !exists(id) {
                return Err(UNREADABLE);
            }
            n[key] = id.into();
        }
    }
    Ok(())
}

/// A tick box. Its "<key>Shown" says the panel had one: an empty box sends nothing of its own.
fn edit_switch(n: &mut Value, key: &str, form: &Fields) {
    let on = form.contains_key(key);
    if form.contains_key(&format!("{key}Shown")) && on != (n[key] == true) {
        n[key] = on.into();
    }
}

/// A line that is taken away when it is emptied.
fn edit_optional(n: &mut Value, key: &str, form: &Fields, max: usize) -> Result<(), Refused> {
    edit_line(n, key, form, max)?;
    if n[key] == "" {
        remove(n, key);
    }
    Ok(())
}

/// The ids a list may be set to.
pub struct Picks<'a> {
    pub stages: &'a [Stage],
    pub forms: &'a [i64],
    pub bookings: &'a [i64],
    pub workflows: &'a [i64],
}

fn edit_wait(n: &mut Value, form: &Fields, picks: &Picks) -> Result<(), Refused> {
    let Some(kind) = form.get("waitKind") else {
        return Ok(());
    };
    let shown = shown_wait(n);
    let or = |key: &str, was: &str| form.get(key).map_or(was, String::as_str).to_owned();
    let mut value = or("waitValue", &shown.value);
    let mut unit = or("waitUnit", &shown.unit);
    let until = or("until", &shown.until);
    let same = *kind == shown.kind
        && if kind == "until" {
            until == shown.until
        } else {
            value == shown.value && unit == shown.unit
        };
    if !same {
        if !matches!(
            kind.as_str(),
            "for" | "until" | "reply" | "event" | "before"
        ) {
            return Err(UNREADABLE);
        }
        // The 5 minutes a new wait starts with are far too short for a person to do anything.
        if n["for"] == default_wait()
            && matches!(kind.as_str(), "reply" | "event" | "before")
            && value == shown.value
            && unit == shown.unit
        {
            (value, unit) = ("1".into(), "days".into());
        }
        let event = n.get("event").filter(|e| e.is_object()).cloned();
        for key in ["for", "until", "reply", "limit", "event", "before"] {
            remove(n, key);
        }
        if kind == "until" {
            n["until"] = cut(&until, 5)?.into();
        } else {
            if !matches!(unit.as_str(), "minutes" | "hours" | "days") {
                return Err(UNREADABLE);
            }
            let mut length = Map::new();
            if !value.is_empty() {
                length.insert(unit, number(&value)?.into());
            }
            n[length_key(kind)] = Value::Object(length);
        }
        if kind == "event" {
            n["event"] = event.unwrap_or_else(|| default_event("tag_added"));
        }
        if kind != "until" {
            remove(n, "days");
            remove(n, "windowEnd");
        }
        for (of, line) in [("reply", "replied"), ("event", "happened")] {
            if kind != of {
                remove(n, line);
            } else if n.get(line).is_none() {
                n[line] = Value::Null;
            }
        }
    }
    if kind == "until" {
        if let Some(sent) = form.get("day").filter(|sent| **sent != shown.day) {
            let days = &crate::engine::DAYS;
            match sent.as_str() {
                "" => remove(n, "days"),
                WEEKDAYS => n["days"] = json!(days[..5]),
                day if days.contains(&day) => n["days"] = json!([day]),
                _ => return Err(UNREADABLE),
            }
        }
        if let Some(sent) = form.get("windowEnd").filter(|sent| **sent != shown.end) {
            if sent.is_empty() {
                remove(n, "windowEnd");
            } else {
                n["windowEnd"] = cut(sent, 5)?.into();
            }
        }
    }
    // The settings of what is waited for, once the panel has shown them.
    if kind == "event" && shown.kind == "event" {
        edit_event(n, form, picks)?;
    }
    Ok(())
}

fn edit_event(n: &mut Value, form: &Fields, picks: &Picks) -> Result<(), Refused> {
    let Some(kind) = form.get("event") else {
        return Ok(());
    };
    if *kind != shown_text(&n["event"]["type"]) {
        if !EVENTS.iter().any(|(k, _)| k == kind) {
            return Err(UNREADABLE);
        }
        // The old kind's settings mean nothing to the new one.
        n["event"] = default_event(kind);
        return Ok(());
    }
    let mut e = n["event"].clone();
    match kind.as_str() {
        "tag_added" => {
            edit_line(&mut e, "tag", form, 100)?;
            edit_switch(&mut e, "already", form);
        }
        "deal_moved" => edit_id(&mut e, "stageId", form, |id| {
            picks.stages.iter().any(|s| s.id == id)
        })?,
        "form_submitted" => edit_id(&mut e, "formId", form, |id| picks.forms.contains(&id))?,
        "booking_made" => edit_id(&mut e, "typeId", form, |id| picks.bookings.contains(&id))?,
        _ => {}
    }
    n["event"] = e;
    Ok(())
}

fn condition(sent: &Condition) -> Result<Value, Refused> {
    let ops = operations(&sent.field);
    let Some(first) = ops.first() else {
        return Err(UNREADABLE);
    };
    // Without scripts the list of operations is still the old field's.
    let op = ops.iter().find(|o| o.0 == sent.op).map_or(first.0, |o| o.0);
    let mut out = json!({ "field": sent.field, "op": op });
    match sent.field.as_str() {
        "owner" if op != "is" => {}
        "tag" | "owner" | "trigger" => out["value"] = cut(&sent.text, 200)?.into(),
        // Just picked, the days are still empty: unfinished, not wrong.
        "reply" => {
            out["value"] = match sent.text.as_str() {
                "" => Value::Null,
                raw => number(raw)?.into(),
            }
        }
        "value" | "custom" | "post" => {
            let longest = if sent.field == "post" { 200 } else { 40 };
            out["name"] = cut(&sent.name, longest)?.into();
            let from = sent.field == "custom" && !sent.from.is_empty();
            match op {
                "set" | "unset" => {}
                "one_of" => {
                    out["value"] = cut(&sent.text, crate::engine::LIST_CHARS)?.into();
                }
                _ if from => out["valueFrom"] = cut(&sent.from, 40)?.into(),
                _ => out["value"] = cut(&sent.text, crate::webstep::VALUE_CHARS)?.into(),
            }
        }
        "deal_stage" => {
            out["value"] = match sent.stage.as_str() {
                "" => Value::Null,
                raw => number(raw)?.into(),
            }
        }
        _ => {}
    }
    Ok(out)
}

fn edit_conditions(n: &mut Value, form: &Fields) -> Result<(), Refused> {
    let (mode, rows) = conditions(n);
    let mut out = Vec::new();
    let mut sent_rows = 0;
    while sent_rows < 100 {
        let get = |part: &str| form.get(&format!("cond.{sent_rows}.{part}"));
        let Some(field) = get("field") else {
            break;
        };
        let or = |part: &str| get(part).cloned().unwrap_or_default();
        let sent = Condition {
            field: field.clone(),
            op: or("op"),
            text: or("valueText"),
            stage: or("valueStage"),
            name: or("name"),
            from: or("from"),
        };
        let was = rows.get(sent_rows);
        if sent != shown_condition(was) {
            out.push(condition(&sent)?);
        } else if let Some(was) = was {
            out.push(was.clone());
        }
        sent_rows += 1;
    }
    if sent_rows == 0 {
        return Ok(());
    }
    out.extend(rows.iter().skip(sent_rows).cloned());
    let picked = form.get("whenMode").map_or(mode, String::as_str);
    if !matches!(picked, "all" | "any") {
        return Err(UNREADABLE);
    }
    if out != rows || picked != mode {
        let mut when = Map::new();
        when.insert(picked.into(), out.into());
        n["when"] = Value::Object(when);
    }
    Ok(())
}

/// "Add condition" and the × beside a row.
fn change_conditions(n: &mut Value, action: &str) -> Result<(), Refused> {
    let post = n["type"] == "webhook";
    let empty = || match post {
        true => json!({ "field": "post", "name": "", "op": "is", "value": "" }),
        false => json!({ "field": "tag", "op": "has", "value": "" }),
    };
    let (mode, rows) = conditions(n);
    let mut rows = rows.to_vec();
    if action == "add" {
        // The one empty row the panel shows for no conditions counts. "Only when" shows none.
        if rows.is_empty() && !post {
            rows.push(empty());
        }
        if rows.len() >= 10 {
            return Err(UNREADABLE);
        }
        rows.push(empty());
    } else {
        let index = action
            .strip_prefix("remove:")
            .and_then(|i| i.parse::<usize>().ok())
            .ok_or(UNREADABLE)?;
        if index < rows.len() {
            rows.remove(index);
        } else if !rows.is_empty() {
            return Err(UNREADABLE);
        }
    }
    if post && rows.is_empty() {
        remove(n, "when");
        return Ok(());
    }
    let mut when = Map::new();
    when.insert(mode.into(), rows.into());
    n["when"] = Value::Object(when);
    Ok(())
}

/// Rows of two boxes, saved under `key`. An untouched row is left as stored; a cleared one goes.
fn edit_rows(
    n: &mut Value,
    key: &str,
    form: &Fields,
    parts: [(&str, usize); 2],
) -> Result<(), Refused> {
    let was = n[key].as_array().cloned().unwrap_or_default();
    let [(a, a_max), (b, b_max)] = parts;
    let mut out = Vec::new();
    let mut sent = 0;
    while sent < 50 {
        let Some(first) = form.get(&format!("{key}.{sent}.{a}")) else {
            break;
        };
        let second = form
            .get(&format!("{key}.{sent}.{b}"))
            .map_or("", String::as_str);
        match was.get(sent) {
            Some(row) if *first == shown_text(&row[a]) && second == shown_text(&row[b]) => {
                out.push(row.clone());
            }
            _ if first.trim().is_empty() && second.trim().is_empty() => {}
            _ => out.push(json!({ a: cut(first, a_max)?, b: cut(second, b_max)? })),
        }
        sent += 1;
    }
    out.extend(was.iter().skip(sent).cloned());
    if sent > 0 && out != was {
        set_rows(n, key, out);
    }
    Ok(())
}

fn set_rows(n: &mut Value, key: &str, rows: Vec<Value>) {
    if rows.is_empty() {
        remove(n, key);
    } else {
        n[key] = rows.into();
    }
}

/// Header rows: a name, and the number of a value just sealed (`header.N.secret`, put there by
/// the server alone) or the one already stored. Clearing the name drops the header.
fn edit_headers(n: &mut Value, form: &Fields) -> Result<(), Refused> {
    let was = n["headers"].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    let mut sent = 0;
    // Named rows so far: where this one is stored once blank rows above it have closed up.
    let mut kept = 0;
    while sent < 50 {
        let Some(name) = form.get(&format!("header.{sent}.name")) else {
            break;
        };
        let typed = form
            .get(&format!("header.{sent}.secret"))
            .and_then(|s| s.parse::<i64>().ok());
        // Blank rows are dropped as they save, so a name may have moved up since the page was
        // drawn: its own row first, else this place's, which then is being renamed, else the
        // place it closed up to.
        let named = |n: &str| {
            (0..50).any(|i| {
                form.get(&format!("header.{i}.name"))
                    .is_some_and(|v| v == n)
            })
        };
        let renamed = |r: &&Value| !named(&shown_text(&r["name"]));
        let row = was
            .get(sent)
            .filter(|r| *name == shown_text(&r["name"]))
            .or_else(|| was.iter().find(|r| *name == shown_text(&r["name"])))
            .or_else(|| was.get(sent).filter(renamed))
            .or_else(|| was.get(kept).filter(renamed));
        if !name.trim().is_empty() {
            kept += 1;
        }
        match row {
            Some(row) if typed.is_none() && *name == shown_text(&row["name"]) => {
                out.push(row.clone());
            }
            _ if typed.is_none() && name.trim().is_empty() => {}
            _ => {
                let mut new = json!({ "name": cut(name, 64)? });
                if let Some(secret) = typed.or_else(|| row?["secret"].as_i64()) {
                    new["secret"] = secret.into();
                }
                out.push(new);
            }
        }
        sent += 1;
    }
    out.extend(was.iter().skip(sent).cloned());
    if sent > 0 && out != was {
        set_rows(n, "headers", out);
    }
    Ok(())
}

/// A name suggested for a field of an answer, from where it is.
pub fn suggested_name(path: &str) -> String {
    let last = path
        .rsplit('/')
        .find(|part| part.parse::<usize>().is_err())
        .unwrap_or("");
    let name: String = last
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(30)
        .collect();
    // A reserved word, like "email", is still the best name once told apart.
    [name.clone(), format!("{name}_value")]
        .into_iter()
        .find(|n| !name.is_empty() && crate::webstep::name_ok(n))
        .unwrap_or_else(|| "value".into())
}

/// The fields of the test answer a person ticked, each added as a value to save while there is
/// room for `most`.
fn add_picked(n: &mut Value, form: &Fields, most: usize) -> Result<(), Refused> {
    let mut rows = n["save"].as_array().cloned().unwrap_or_default();
    let before = rows.len();
    for i in 0..100 {
        let Some(path) = form.get(&format!("pick.{i}")) else {
            continue;
        };
        if rows.len() >= most || rows.iter().any(|r| r["path"] == path.as_str()) {
            continue;
        }
        let typed = form.get(&format!("pickname.{i}")).map_or("", |s| s.trim());
        let name = if typed.is_empty() {
            suggested_name(path)
        } else {
            cut(typed, 30)?
        };
        rows.push(json!({ "name": name, "path": cut(path, 200)? }));
    }
    if rows.len() > before {
        set_rows(n, "save", rows);
    }
    Ok(())
}

/// The boxes beside the values of a post, "This is a link, shown to your team only". Each goes
/// by the value's name, so a box drawn for one value never marks another.
fn edit_links(t: &mut Value, form: &Fields) {
    let rows = t.get_mut("save").and_then(Value::as_array_mut);
    for row in rows.into_iter().flatten() {
        let key = format!("link.{}", shown_text(&row["name"]));
        if form.contains_key(&format!("{key}Shown")) {
            if form.contains_key(&key) {
                row["link"] = true.into();
            } else {
                remove(row, "link");
            }
        }
    }
}

/// The fields an "Update field" step sets: the first is the step's own, as it was when a step
/// had only one, and the rest are under `more`.
fn edit_field_rows(n: &mut Value, form: &Fields) -> Result<(), Refused> {
    let mut rows = n["more"].as_array().cloned().unwrap_or_default();
    for (i, row) in std::iter::once(&mut *n).chain(&mut rows).enumerate() {
        let sent: Fields = ["field", "value"]
            .into_iter()
            .filter_map(|key| Some((key.into(), form.get(&field_box(i, key))?.clone())))
            .collect();
        edit_line(row, "field", &sent, 40)?;
        edit_area(row, "value", &sent, crate::fields::LONG)?;
    }
    match form.get("row").map(String::as_str) {
        None => {}
        Some("add") if rows.len() + 1 < crate::engine::MOST_FIELDS => {
            rows.push(json!({ "field": "", "value": "" }));
        }
        Some(action) => {
            let index: usize = action
                .strip_prefix("remove:")
                .and_then(|i| i.parse().ok())
                .filter(|i| *i <= rows.len() && !rows.is_empty())
                .ok_or(UNREADABLE)?;
            if index > 0 {
                rows.remove(index - 1);
            } else {
                let next = rows.remove(0);
                n["field"] = next["field"].clone();
                n["value"] = next["value"].clone();
            }
        }
    }
    if n["more"].as_array().map_or(&[][..], Vec::as_slice) != rows {
        set_rows(n, "more", rows);
    }
    Ok(())
}

/// The name of a box in row `i` of an "Update field" step.
pub fn field_box(i: usize, key: &str) -> String {
    match i {
        0 => key.to_owned(),
        i => format!("more.{i}.{key}"),
    }
}

/// One step's panel, saved. The step keeps its kind.
pub fn apply_step(
    nodes: &Map<String, Value>,
    id: &str,
    form: &Fields,
    picks: &Picks,
) -> Result<Value, Refused> {
    let stages = picks.stages;
    let was = nodes.get(id).filter(|n| n.is_object()).ok_or(NO_STEP)?;
    let mut n = was.clone();
    match n["type"].as_str().unwrap_or("") {
        "add_tag" | "remove_tag" => edit_line(&mut n, "tag", form, 100)?,
        "send_email" => {
            edit_line(&mut n, "subject", form, 200)?;
            edit_area(&mut n, "body", form, 10_000)?;
            edit_optional(&mut n, "preview", form, crate::design::PREVIEW_MAX)?;
            match form.get("layout").map(String::as_str) {
                None => {}
                Some("designed") => n["layout"] = "designed".into(),
                // Plain as a step written before there was a choice.
                Some("plain") if crate::design::is(&n) => {
                    remove(&mut n, "layout");
                    remove(&mut n, "preview");
                }
                Some("plain") => {}
                Some(_) => return Err(UNREADABLE),
            }
        }
        "send_text" => edit_area(&mut n, "body", form, 1600)?,
        "alert_team" => {
            if let Some(sent) = form.get("channel") {
                if !matches!(sent.as_str(), "email" | "text") {
                    return Err(UNREADABLE);
                }
                n["channel"] = sent.as_str().into();
            }
            edit_line(&mut n, "subject", form, 200)?;
            if n["channel"] == "text" {
                remove(&mut n, "subject");
            } else if n["subject"].is_null() {
                n["subject"] = "".into();
            }
            edit_area(&mut n, "body", form, 10_000)?;
            if form.contains_key("peopleShown") {
                let people: Vec<i64> = form
                    .keys()
                    .filter_map(|k| k.strip_prefix("person.")?.parse().ok())
                    .collect();
                n["people"] = json!(people);
                n["toOwner"] = form.contains_key("toOwner").into();
            }
        }
        "add_task" => {
            edit_line(&mut n, "title", form, 200)?;
            if let Some(sent) = form.get("dueInDays")
                && *sent != shown_number(&n["dueInDays"])
            {
                if sent.is_empty() {
                    remove(&mut n, "dueInDays");
                } else {
                    n["dueInDays"] = number(sent)?.into();
                }
            }
            edit_area(&mut n, "body", form, crate::db::TASK_BODY)?;
            if n["body"] == "" {
                remove(&mut n, "body");
            }
            edit_optional(&mut n, "owner", form, 254)?;
            edit_optional(&mut n, "fallback", form, 254)?;
        }
        "opt_out" => edit_line(&mut n, "channel", form, 5)?,
        "stop_workflow" | "start_workflow" => {
            edit_id(&mut n, "workflowId", form, |id| {
                picks.workflows.contains(&id)
            })?;
        }
        "add_note" => edit_area(&mut n, "body", form, 5000)?,
        "update_field" => edit_field_rows(&mut n, form)?,
        "move_deal" => edit_id(&mut n, "stageId", form, |id| {
            stages.iter().any(|s| s.id == id)
        })?,
        "assign_owner" => edit_line(&mut n, "owner", form, 254)?,
        "create_deal" => {
            edit_line(&mut n, "title", form, 200)?;
            edit_value(&mut n, form)?;
            edit_id(&mut n, "stageId", form, |id| {
                stages.iter().any(|s| s.id == id)
            })?;
            // An empty choice is the default, as steps from before there was one have it.
            edit_optional(&mut n, "ifOpen", form, 10)?;
            edit_optional(&mut n, "owner", form, 254)?;
            edit_optional(&mut n, "fallback", form, 254)?;
        }
        "wait" => edit_wait(&mut n, form, picks)?,
        "web_request" => {
            edit_line(&mut n, "method", form, 6)?;
            edit_line(&mut n, "url", form, 2000)?;
            edit_headers(&mut n, form)?;
            edit_rows(&mut n, "send", form, [("name", 64), ("value", 500)])?;
            edit_rows(&mut n, "save", form, [("name", 30), ("path", 200)])?;
            add_picked(&mut n, form, crate::webstep::MAX_SAVES)?;
        }
        "ai_reply" => {
            edit_line(&mut n, "goal", form, crate::engine::GOAL_MAX)?;
            if n["goal"] == "" {
                remove(&mut n, "goal");
            }
        }
        "if" => {
            edit_conditions(&mut n, form)?;
            if let Some(action) = form.get("cond") {
                change_conditions(&mut n, action)?;
            }
        }
        _ => {}
    }
    // Leaving a kind of wait would strand whatever hangs under its own line.
    for (line, refusal) in [("replied", REPLIED_FIRST), ("happened", HAPPENED_FIRST)] {
        if !outputs(&n).contains(&line)
            && outputs(was).contains(&line)
            && was[line].as_str().is_some_and(|to| nodes.contains_key(to))
        {
            return Err(refusal);
        }
    }
    // The "Then" lists, for the outputs the panel showed.
    for key in outputs(was) {
        if !outputs(&n).contains(key) {
            continue;
        }
        if let Some(sent) = form.get(*key)
            && *sent != shown_text(&was[*key])
        {
            n[*key] = if sent.is_empty() {
                Value::Null
            } else if sent == id || !nodes.contains_key(sent) {
                return Err(NO_STEP);
            } else if leading_to(nodes, id).contains(sent.as_str()) {
                return Err(LOOP);
            } else {
                sent.as_str().into()
            };
        }
    }
    Ok(n)
}

/// One trigger's panel, saved.
pub fn apply_trigger(was: &Value, form: &Fields, picks: &Picks) -> Result<Value, Refused> {
    let kind = form.get("type").ok_or(UNREADABLE)?;
    let mut t = was.clone();
    if *kind != shown_text(&was["type"]) {
        if !TRIGGERS.iter().any(|(k, _)| k == kind) {
            return Err(UNREADABLE);
        }
        // The old kind's settings mean nothing to the new one.
        return Ok(default_trigger(kind));
    }
    match kind.as_str() {
        "tag_added" => edit_line(&mut t, "tag", form, 100)?,
        "deal_moved" => edit_id(&mut t, "stageId", form, |id| {
            picks.stages.iter().any(|s| s.id == id)
        })?,
        "deal_created" => {
            edit_id(&mut t, "pipelineId", form, |id| {
                picks.stages.iter().any(|s| s.pipeline_id == id)
            })?;
            edit_id(&mut t, "stageId", form, |id| {
                picks.stages.iter().any(|s| s.id == id)
            })?;
        }
        "form_submitted" => edit_id(&mut t, "formId", form, |id| picks.forms.contains(&id))?,
        "booking_made" | "booking_moved" | "booking_cancelled" | "booking_ended"
        | "booking_no_show" => edit_id(&mut t, "typeId", form, |id| picks.bookings.contains(&id))?,
        "contact_replied" => {
            if let Some(sent) = form.get("channel")
                && *sent != shown_channel(&was["channel"])
            {
                if !matches!(sent.as_str(), "any" | "email" | "text") {
                    return Err(UNREADABLE);
                }
                t["channel"] = sent.as_str().into();
            }
            edit_optional(&mut t, "word", form, crate::engine::WORD)?;
        }
        "call_ended" => edit_switch(&mut t, "voicemail", form),
        "daily" => {
            edit_line(&mut t, "at", form, 5)?;
            if form.contains_key("daysShown") {
                let days: Vec<&str> = crate::engine::DAYS
                    .into_iter()
                    .filter(|d| form.contains_key(&format!("day.{d}")))
                    .collect();
                if days.len() == 7 {
                    remove(&mut t, "days");
                } else {
                    t["days"] = json!(days);
                }
            }
            edit_conditions(&mut t, form)?;
            if let Some(action) = form.get("cond") {
                change_conditions(&mut t, action)?;
            }
        }
        "webhook" => {
            for field in ["email", "phone", "name", "lastName", "company"] {
                if let Some(sent) = form.get(&format!("map.{field}"))
                    && *sent != shown_text(&was[field])
                {
                    if sent.is_empty() {
                        remove(&mut t, field);
                    } else {
                        t[field] = cut(sent, 200)?.into();
                    }
                }
            }
            edit_rows(&mut t, "save", form, [("name", 30), ("path", 200)])?;
            add_picked(&mut t, form, crate::webstep::MAX_POST_SAVES)?;
            edit_links(&mut t, form);
            edit_switch(&mut t, "existingOnly", form);
            edit_conditions(&mut t, form)?;
            if let Some(action) = form.get("cond") {
                change_conditions(&mut t, action)?;
            }
        }
        _ => {}
    }
    Ok(t)
}

/// A webhook and the values it saves are read only by version 2.
pub fn fit_version(def: &mut Value) {
    if crate::flowhook::trigger(def).is_some() {
        def["v"] = 2.into();
    }
}

fn default_trigger(kind: &str) -> Value {
    let mut t = json!({ "type": kind });
    if kind == "tag_added" {
        t["tag"] = "".into();
    }
    if kind == "contact_replied" {
        t["channel"] = "any".into();
    }
    if kind == "daily" {
        t["at"] = "09:00".into();
        t["when"] = json!({ "all": [{ "field": "tag", "op": "has", "value": "" }] });
    }
    t
}

/// What a wait starts out waiting for. A tag they have already is as good as one added later.
fn default_event(kind: &str) -> Value {
    let mut e = default_trigger(kind);
    if kind == "tag_added" {
        e["already"] = true.into();
    }
    e
}

/// A trigger still as it was added.
pub fn untouched_trigger(t: &Value) -> bool {
    *t == default_trigger(t["type"].as_str().unwrap_or(""))
}

/// Adds a trigger and says where it landed.
pub fn add_trigger(def: &mut Value, kind: &str) -> Result<usize, Refused> {
    if !def.is_object() || !TRIGGERS.iter().any(|(k, _)| *k == kind) {
        return Err(UNREADABLE);
    }
    if def["triggers"].is_null() {
        def["triggers"] = json!([]);
    }
    let rows = def["triggers"].as_array_mut().ok_or(UNREADABLE)?;
    if rows.len() >= 5 {
        return Err(TOO_MANY_TRIGGERS);
    }
    rows.push(default_trigger(kind));
    let at = rows.len() - 1;
    if kind == "webhook" {
        fit_version(def);
    }
    Ok(at)
}

pub fn shown_channel(v: &Value) -> String {
    if v.is_null() {
        "any".into()
    } else {
        shown_id(v)
    }
}

// ---- Adding and removing steps ---------------------------------------------------------------

fn default_wait() -> Value {
    json!({ "minutes": 5 })
}

fn default_node(kind: &str, stages: &[Stage]) -> Value {
    let mut n = json!({ "type": kind });
    match kind {
        "add_tag" | "remove_tag" => n["tag"] = "".into(),
        "add_task" => n["title"] = "".into(),
        "add_note" | "send_text" => n["body"] = "".into(),
        "send_email" => {
            n["subject"] = "".into();
            n["body"] = "".into();
        }
        "alert_team" => {
            n["channel"] = "email".into();
            n["people"] = json!([]);
            n["toOwner"] = false.into();
            n["subject"] = "".into();
            n["body"] = "".into();
        }
        "assign_owner" => n["owner"] = "".into(),
        "opt_out" => n["channel"] = "email".into(),
        "update_field" => {
            n["field"] = "".into();
            n["value"] = "".into();
        }
        "create_deal" => n["title"] = "".into(),
        "wait" => n["for"] = default_wait(),
        "web_request" => {
            n["method"] = "POST".into();
            n["url"] = "".into();
        }
        "if" => n["when"] = json!({ "all": [] }),
        _ => {}
    }
    if matches!(kind, "move_deal" | "create_deal")
        && let Some(stage) = stages
            .iter()
            .find(|s| s.kind == "open")
            .or_else(|| stages.first())
    {
        n["stageId"] = stage.id.into();
    }
    for key in outputs(&n) {
        n[*key] = Value::Null;
    }
    n
}

/// A step still as it was added, whatever its lines lead to: nobody has filled anything in.
pub fn untouched(node: &Value, stages: &[Stage]) -> bool {
    let filled = |mut n: Value| {
        if let Some(fields) = n.as_object_mut() {
            // Steps added while deals had a choice carry a currency nobody typed.
            fields.retain(|key, _| !LINES.contains(&key.as_str()) && key != "currency");
        }
        n
    };
    let kind = node["type"].as_str().unwrap_or("");
    filled(node.clone()) == filled(default_node(kind, stages))
}

/// Random, and never a name some line still points at: a new step must not pick up an old
/// broken line.
fn fresh_id(def: &Value) -> String {
    loop {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("system randomness");
        let id = format!("s{:08x}", u32::from_le_bytes(b));
        let used = def["start"] == id.as_str()
            || def["nodes"].get(&id).is_some()
            || def["nodes"].as_object().is_some_and(|nodes| {
                nodes
                    .values()
                    .any(|n| LINES.iter().any(|k| n[*k] == id.as_str()))
            });
        if !used {
            return id;
        }
    }
}

/// Whether the line out of `after` (or into the first step, for "start") leads to a step.
pub fn line_target<'a>(def: &'a Value, after: &str, key: &str) -> Result<Option<&'a str>, Refused> {
    let value = if key == "start" && after.is_empty() {
        &def["start"]
    } else {
        let parent = def["nodes"]
            .get(after)
            .filter(|n| n.is_object())
            .ok_or(NO_STEP)?;
        if !outputs(parent).contains(&key) {
            return Err(NO_STEP);
        }
        &parent[key]
    };
    Ok(value.as_str().filter(|to| def["nodes"].get(*to).is_some()))
}

/// Adds a step on a line. What the line led to hangs off the new step's first output.
pub fn add_step(
    def: &mut Value,
    after: &str,
    key: &str,
    kind: &str,
    stages: &[Stage],
) -> Result<String, Refused> {
    let old = line_target(def, after, key)?.map(str::to_owned);
    if !def["nodes"].is_object() {
        def["nodes"] = json!({});
    }
    let id = fresh_id(def);
    let mut node = default_node(kind, stages);
    if let Some(old) = old {
        // A Stop on a line would cut off everything after it.
        let first = match kind {
            "if" => "yes",
            "stop" => return Err("Stop can only go at the end of a path."),
            _ => "next",
        };
        node[first] = old.into();
    }
    def["nodes"][&id] = node;
    if key == "start" && after.is_empty() {
        def["start"] = id.as_str().into();
    } else {
        def["nodes"][after][key] = id.as_str().into();
    }
    upgrade(def, &id, &Value::Null);
    Ok(id)
}

/// Takes away the Stop a new workflow starts with, once pointing a line elsewhere has left
/// nothing leading to it: it blocked Publish, and the end of a path stops by itself. Every step
/// a person adds has another kind of name, so it stays for them to see.
pub fn drop_first_stop(def: &mut Value, was: &Value) {
    let leads = |n: &Value| outputs(n).iter().any(|k| n[*k] == FIRST_STOP);
    let nodes = &def["nodes"];
    if leads(was)
        && nodes[FIRST_STOP] == json!({ "type": "stop" })
        && def["start"] != FIRST_STOP
        && !nodes.as_object().is_some_and(|all| all.values().any(leads))
    {
        remove(&mut def["nodes"], FIRST_STOP);
    }
}

/// Makes a version 1 draft version 2 once step `id`, which was `was`, holds something only
/// version 2 allows: a new kind of step, or a line into a step another line already leads to.
/// Never the other way, and never for what the draft already held.
pub fn upgrade(def: &mut Value, id: &str, was: &Value) {
    if def["v"] != 1 {
        return;
    }
    let n = &def["nodes"][id];
    let lines_into = |to: &str| {
        def["nodes"]
            .as_object()
            .into_iter()
            .flatten()
            .flat_map(|(_, from)| outputs(from).iter().map(|k| &from[*k]))
            .filter(|line| line.as_str() == Some(to))
            .count()
    };
    let joined = outputs(n)
        .iter()
        .any(|k| n[*k] != was[*k] && n[*k].as_str().is_some_and(|to| lines_into(to) > 1));
    if joined || (needs_version_2(n) && !needs_version_2(was)) {
        def["v"] = 2.into();
    }
}

/// The steps the end of a path out of `after` may go on to: any but the first and the ones
/// that would make a loop.
pub fn joinable<'a>(def: &'a Value, after: &'a str) -> HashSet<&'a str> {
    let Some(nodes) = def["nodes"].as_object().filter(|n| n.contains_key(after)) else {
        return HashSet::new();
    };
    let before = leading_to(nodes, after);
    nodes
        .keys()
        .map(String::as_str)
        .filter(|to| !before.contains(to) && def["start"] != *to)
        .collect()
}

/// Leads the open end of a line on to a step that is already there.
pub fn join(def: &mut Value, after: &str, key: &str, to: &str) -> Result<(), Refused> {
    if key == "start" || line_target(def, after, key)?.is_some() {
        return Err(ONLY_AT_END);
    }
    if def["nodes"].get(to).is_none() {
        return Err(NO_STEP);
    }
    if !joinable(def, after).contains(to) {
        return Err(LOOP);
    }
    let was = def["nodes"][after].clone();
    def["nodes"][after][key] = to.into();
    upgrade(def, after, &was);
    Ok(())
}

/// Whether any line leads back to a step it came from.
fn looped(def: &Value) -> bool {
    let Some(nodes) = def["nodes"].as_object() else {
        return false;
    };
    fn lines<'a>(nodes: &'a Map<String, Value>, id: &str) -> impl Iterator<Item = &'a str> {
        let n = nodes.get(id);
        n.into_iter()
            .flat_map(|n| outputs(n).iter().filter_map(|k| n[*k].as_str()))
            .filter(|to| nodes.contains_key(*to))
    }
    let mut into: BTreeMap<&str, usize> = nodes.keys().map(|id| (id.as_str(), 0)).collect();
    for id in nodes.keys() {
        for to in lines(nodes, id) {
            *into.entry(to).or_default() += 1;
        }
    }
    let mut free: Vec<&str> = into
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut done = 0;
    while let Some(id) = free.pop() {
        done += 1;
        for to in lines(nodes, id) {
            let left = into.entry(to).or_default();
            *left -= 1;
            if *left == 0 {
                free.push(to);
            }
        }
    }
    done < nodes.len()
}

/// The lines out of a step that lead to a different step, one for each step led to.
pub fn paths<'a>(def: &'a Value, id: &str) -> Vec<(&'static str, &'a str)> {
    let node = &def["nodes"][id];
    let mut used: Vec<(&'static str, &str)> = outputs(node)
        .iter()
        .filter_map(|k| node[*k].as_str().map(|to| (*k, to)))
        .filter(|(_, to)| *to != id && def["nodes"].get(*to).is_some())
        .collect();
    used.dedup_by_key(|(_, to)| *to);
    used
}

/// Where the lines into a step go once it is gone: its one used path, or nowhere. A step with
/// two used paths cannot be removed this way, since one of them would be lost.
pub fn heir(def: &Value, id: &str) -> Result<Option<String>, Refused> {
    def["nodes"].get(id).ok_or(NO_STEP)?;
    match paths(def, id)[..] {
        [] => Ok(None),
        [(_, one)] => Ok(Some(one.to_owned())),
        _ => Err(TWO_PATHS),
    }
}

/// Every step reached from `roots` without going through `not`, and whether any was reached
/// twice (a loop, or two lines into one step).
fn reach<'a>(
    def: &'a Value,
    roots: impl IntoIterator<Item = &'a str>,
    not: &str,
) -> (HashSet<&'a str>, bool) {
    let mut seen = HashSet::new();
    let mut twice = false;
    let mut todo: Vec<&str> = roots.into_iter().collect();
    while let Some(id) = todo.pop() {
        let Some(node) = def["nodes"].get(id).filter(|_| id != not) else {
            continue;
        };
        if !seen.insert(id) {
            twice = true;
            continue;
        }
        todo.extend(outputs(node).iter().filter_map(|k| node[*k].as_str()));
    }
    (seen, twice)
}

/// Removing a two-path step while keeping the `keep` path: where the lines into the step go,
/// and every other step that goes with it. A step anything else still leads to stays.
pub fn branch_loss(def: &Value, id: &str, keep: &str) -> Result<(String, Vec<String>), Refused> {
    def["nodes"].get(id).ok_or(NO_STEP)?;
    let used = paths(def, id);
    let Some(&(_, kept)) = used.iter().find(|(k, _)| *k == keep && used.len() > 1) else {
        return Err(NO_PATH);
    };
    let others = used.iter().filter(|(k, _)| *k != keep).map(|(_, to)| *to);
    let dropped = reach(def, others, id).0;
    let outside = def["nodes"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name.as_str())
        .filter(|name| !dropped.contains(name));
    let spared = reach(def, outside.chain([kept]).chain(def["start"].as_str()), id).0;
    let gone = dropped.difference(&spared).map(|s| (*s).to_owned());
    Ok((kept.to_owned(), gone.collect()))
}

/// Removes a step. One with two used paths needs `keep`: the other path goes with it.
pub fn remove_step(def: &mut Value, id: &str, keep: Option<&str>) -> Result<(), Refused> {
    let (heir, gone) = match keep {
        Some(keep) => branch_loss(def, id, keep).map(|(kept, gone)| (Some(kept), gone))?,
        None => (heir(def, id)?, Vec::new()),
    };
    let to = |from: &str| match &heir {
        Some(heir) if heir != from => Value::from(heir.as_str()),
        _ => Value::Null,
    };
    let Some(nodes) = def["nodes"].as_object_mut() else {
        return Err(NO_STEP);
    };
    nodes.remove(id);
    for name in gone {
        nodes.remove(&name);
    }
    for (name, n) in nodes.iter_mut() {
        for key in LINES {
            if n.get(key).and_then(Value::as_str) == Some(id) {
                n[key] = to(name);
            }
        }
    }
    if def["start"] == id {
        def["start"] = to("");
    }
    Ok(())
}

// ---- Moving a step ---------------------------------------------------------------------------

/// Moves a step with one way out onto a line: the lines into it go on to what followed it, and
/// what the chosen line led to now follows it.
pub fn move_step(def: &mut Value, id: &str, after: &str, key: &str) -> Result<(), Refused> {
    let node = def["nodes"]
        .get(id)
        .filter(|n| n.is_object())
        .ok_or(NO_STEP)?;
    let &[out] = outputs(node) else {
        return Err(CANT_MOVE);
    };
    let old = line_target(def, after, key)?.map(str::to_owned);
    if after == id {
        return Err(ONTO_ITSELF);
    }
    if old.as_deref() == Some(id) {
        return Err(ALREADY_THERE);
    }
    let mut node = node.clone();
    let mut new = def.clone();
    remove_step(&mut new, id, None)?;
    node[out] = old.map_or(Value::Null, Value::from);
    new["nodes"][id] = node;
    if key == "start" && after.is_empty() {
        new["start"] = id.into();
    } else {
        new["nodes"][after][key] = id.into();
    }
    let was = reach(def, def["start"].as_str(), "").0;
    let (now, twice) = reach(&new, new["start"].as_str(), "");
    // Two lines into a step are a join in version 2 and a break in version 1.
    let broken = if def["v"] == 2 { looped(&new) } else { twice };
    if broken || !now.contains(id) || !was.is_subset(&now) {
        return Err(WOULD_BREAK);
    }
    *def = new;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn below(seed: &mut u64, n: usize) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed % n as u64) as usize
    }

    /// A valid tree of up to 14 steps of every shape of way out.
    fn tree(seed: &mut u64) -> Value {
        let count = 1 + below(seed, 14);
        let mut nodes = Map::new();
        let mut open: Vec<(String, &str)> = Vec::new();
        for i in 0..count {
            let id = format!("n{i}");
            let mut n = match below(seed, 5) {
                0 => json!({ "type": "if", "when": { "all": [] }, "yes": null, "no": null }),
                1 => {
                    json!({ "type": "wait", "reply": { "days": 1 }, "replied": null, "next": null })
                }
                2 if i > 0 => json!({ "type": "stop" }),
                _ => json!({ "type": "add_tag", "tag": id, "next": null }),
            };
            n["mark"] = i.into();
            if i > 0 {
                if open.is_empty() {
                    break;
                }
                let (parent, key) = open.remove(below(seed, open.len()));
                nodes[&parent][key] = id.as_str().into();
            }
            open.extend(outputs(&n).iter().map(|k| (id.clone(), *k)));
            nodes.insert(id, n);
        }
        json!({ "v": 1, "triggers": [], "start": "n0", "nodes": nodes })
    }

    /// Every step is reached from the first exactly once, and no line leads to nothing.
    fn assert_tree(def: &Value) {
        let nodes = def["nodes"].as_object().unwrap();
        let (seen, twice) = reach(def, def["start"].as_str(), "");
        assert!(!twice && seen.len() == nodes.len(), "{def}");
        for n in nodes.values() {
            for key in outputs(n) {
                assert!(
                    n[*key].is_null() || nodes.contains_key(n[*key].as_str().unwrap()),
                    "{def}"
                );
            }
        }
    }

    /// A step without its lines: what an edit elsewhere must never change.
    fn settings(n: &Value) -> Value {
        let mut n = n.clone();
        for key in LINES {
            remove(&mut n, key);
        }
        n
    }

    fn lines_of(def: &Value) -> Vec<(String, &'static str)> {
        std::iter::once((String::new(), "start"))
            .chain(
                def["nodes"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .flat_map(|(id, n)| outputs(n).iter().map(|k| (id.clone(), *k))),
            )
            .collect()
    }

    fn target(def: &Value, after: &str, key: &str) -> Value {
        match key {
            "start" => def["start"].clone(),
            _ => def["nodes"][after][key].clone(),
        }
    }

    #[test]
    fn every_move_on_random_trees_leaves_a_tree_and_every_refusal_changes_nothing() {
        let mut seed = 0x2545_f491_4f6c_dd1d;
        let (mut moved, mut refused) = (0, 0);
        for _ in 0..400 {
            let def = tree(&mut seed);
            let ids: Vec<String> = def["nodes"].as_object().unwrap().keys().cloned().collect();
            for id in &ids {
                for (after, key) in lines_of(&def) {
                    let mut new = def.clone();
                    let old = target(&def, &after, key);
                    let allowed =
                        outputs(&def["nodes"][id]).len() == 1 && after != *id && old != id.as_str();
                    let result = move_step(&mut new, id, &after, key);
                    assert_eq!(
                        result.is_ok(),
                        allowed,
                        "{id} {after} {key} {result:?} {def}"
                    );
                    if !allowed {
                        assert_eq!(new, def);
                        refused += 1;
                        continue;
                    }
                    moved += 1;
                    assert_tree(&new);
                    assert_eq!(target(&new, &after, key), id.as_str(), "{def}");
                    assert_eq!(new["nodes"][id]["next"], old, "{def}");
                    let was = &def["nodes"][id]["next"];
                    for (name, n) in def["nodes"].as_object().unwrap() {
                        assert_eq!(settings(&new["nodes"][name]), settings(n));
                        for k in outputs(n) {
                            if name == id || (*name == after && *k == key) {
                                continue;
                            }
                            // Lines into the step go on to what followed it; every other stays.
                            let expect = if n[*k] == id.as_str() { was } else { &n[*k] };
                            assert_eq!(&new["nodes"][name][*k], expect, "{id} {after} {key} {def}");
                        }
                    }
                }
            }
        }
        assert!(moved > 1000 && refused > 1000, "{moved} {refused}");
    }

    #[test]
    fn keeping_either_path_of_random_trees_leaves_it_intact_and_removes_only_the_other() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let mut kept_paths = 0;
        for _ in 0..2000 {
            let def = tree(&mut seed);
            let nodes = def["nodes"].as_object().unwrap();
            for id in nodes.keys() {
                let used = paths(&def, id);
                if used.len() < 2 {
                    let mut new = def.clone();
                    assert_eq!(remove_step(&mut new, id, Some("yes")), Err(NO_PATH));
                    assert_eq!(new, def);
                    remove_step(&mut new, id, None).unwrap();
                    if !new["nodes"].as_object().unwrap().is_empty() {
                        assert_tree(&new);
                    }
                    continue;
                }
                let mut new = def.clone();
                assert_eq!(remove_step(&mut new, id, None), Err(TWO_PATHS));
                assert_eq!(new, def);
                for &(key, kept) in &used {
                    kept_paths += 1;
                    let other = used.iter().find(|u| u.0 != key).unwrap().1;
                    let lost = reach(&def, [other], "").0;
                    let mut new = def.clone();
                    remove_step(&mut new, id, Some(key)).unwrap();
                    assert_tree(&new);
                    for (name, n) in nodes {
                        if name == id || lost.contains(name.as_str()) {
                            assert!(new["nodes"].get(name).is_none(), "{name} {key} {def}");
                            continue;
                        }
                        let mut expect = n.clone();
                        for k in outputs(n) {
                            if expect[*k] == id.as_str() {
                                expect[*k] = kept.into();
                            }
                        }
                        assert_eq!(new["nodes"][name], expect, "{id} {key} {def}");
                    }
                    let start = if def["start"] == id.as_str() {
                        kept.into()
                    } else {
                        def["start"].clone()
                    };
                    assert_eq!(new["start"], start);
                }
            }
        }
        assert!(kept_paths > 500, "{kept_paths}");
    }

    #[test]
    fn a_broken_draft_never_loses_a_step_something_else_leads_to_and_a_move_into_it_is_refused() {
        // "shared" is led to from the dropped path and from a step nothing leads to; "back" in
        // the dropped path loops to the first step.
        let def = json!({ "start": "top", "nodes": {
            "top": { "type": "add_tag", "next": "i" },
            "i": { "type": "if", "yes": "kept", "no": "lost" },
            "kept": { "type": "stop" },
            "lost": { "type": "if", "yes": "shared", "no": "back" },
            "back": { "type": "add_tag", "next": "top" },
            "shared": { "type": "stop" },
            "orphan": { "type": "add_tag", "next": "shared" } } });
        let (_, mut gone) = branch_loss(&def, "i", "yes").unwrap();
        gone.sort();
        assert_eq!(gone, ["back", "lost"]);

        // A move onto a line nothing leads to would take the step out of the workflow.
        let def = json!({ "start": "a", "nodes": {
            "a": { "type": "add_tag", "next": "b" }, "b": { "type": "stop" },
            "orphan": { "type": "add_tag", "next": null } } });
        let mut new = def.clone();
        assert_eq!(move_step(&mut new, "a", "orphan", "next"), Err(WOULD_BREAK));
        assert_eq!(new, def);
        // A loop already there is never moved into.
        let def = json!({ "start": "a", "nodes": {
            "a": { "type": "add_tag", "next": "b" }, "b": { "type": "add_tag", "next": "a" },
            "c": { "type": "add_tag", "next": null } } });
        let mut new = def.clone();
        assert_eq!(move_step(&mut new, "c", "b", "next"), Err(WOULD_BREAK));
        assert_eq!(new, def);
    }
}
