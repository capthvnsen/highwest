//! Settings → Import, "Copy a setup": one file with how this HighWest is set up and nothing of
//! whose it is, and bringing such a file in. A file adds only what is missing by name, through
//! the same functions as made by hand; its workflows arrive as drafts that are off. The file is
//! untrusted, so what may not be in it is taken out again on the way in.

use crate::auth::{Person, Role};
use crate::calendar::{self, TypeFields};
use crate::email_ui::admin_only;
use crate::import_export::PendingImport;
use crate::import_ui::{notice, page, plural, prune_and_insert, take_pending, upload};
use crate::web::{actor_of, clean, oops};
use crate::workflow_ui::step_label;
use crate::{AppState, alerts, db, engine, fields, forms_ui, inbox, now_ms, send, stages};
use axum::extract::{Extension, Form, Multipart, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use maud::{Markup, html};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

type S = State<Arc<AppState>>;

/// Small enough that no JSON in it can take the memory the server has when it is read.
pub const MAX_FILE: usize = 1_000_000;
const VERSION: i64 = 1;
/// Of each kind of thing in one file.
const MOST: usize = 200;
/// Stages: 50 pipelines, each with 20 open stages, Won and Lost.
const MOST_STAGES: usize = 1100;
const SETTINGS: [&str; 3] = ["reentry", "stopOnReply", "stopOnBooking"];

const NAME: &str = "[business name]";
const ADDRESS: &str = "[postal address]";
const LOGO: &str = "[logo]";
const EMAIL: &str = "[email address]";
const PHONE: &str = "[phone number]";
const PERSON: &str = "[name]";
const LINK: &str = "[link]";
const LEFT_OUT: [&str; 7] = [NAME, ADDRESS, LOGO, EMAIL, PHONE, PERSON, LINK];

const NOT_READY: &str = "That setup is no longer ready. Choose the file again.";
const NO_FILE: &str = "Choose a setup file of up to 1 MB.";
const NOT_A_SETUP: &str =
    "This isn't a setup file. Download one from Copy a setup in the other HighWest.";
const NEWER: &str = "This file is from a newer HighWest. Update this one first.";
const TOO_MUCH: &str = "This file holds more than 200 of one kind. It can't be brought in.";
const TOO_MANY_STAGES: &str = "This file holds more than 1,100 stages. It can't be brought in.";

// ---- The file -------------------------------------------------------------------------------

/// Ids and keys are the other HighWest's: they only join the parts of one file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setup {
    highwest_setup: i64,
    #[serde(default)]
    stages: Vec<StageOf>,
    #[serde(default)]
    fields: Vec<FieldOf>,
    #[serde(default)]
    forms: Vec<FormOf>,
    #[serde(default)]
    booking_types: Vec<TypeOf>,
    #[serde(default)]
    saved_values: Vec<(String, String)>,
    #[serde(default)]
    sending_hours: String,
    #[serde(default)]
    workflows: Vec<WorkflowOf>,
}

#[derive(Serialize, Deserialize)]
struct StageOf {
    id: i64,
    name: String,
    kind: String,
    /// A file from before there were several pipelines has neither, and neither does a file of
    /// one pipeline name it: its stages go to the first one here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pipeline_id: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pipeline: String,
}

#[derive(Serialize, Deserialize)]
struct FieldOf {
    key: String,
    name: String,
    kind: String,
    #[serde(default)]
    options: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct FormOf {
    id: i64,
    name: String,
    fields: HashMap<String, String>,
    /// Custom field key to "optional" or "required".
    #[serde(default)]
    custom: HashMap<String, String>,
    #[serde(default)]
    consent: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypeOf {
    id: i64,
    name: String,
    minutes: i64,
    gap_minutes: i64,
    notice_minutes: i64,
    days_ahead: i64,
    details: String,
    place: String,
    take_turns: bool,
}

#[derive(Serialize, Deserialize)]
struct WorkflowOf {
    id: i64,
    name: String,
    #[serde(default)]
    settings: Value,
    definition: Value,
}

/// Reads an uploaded file, or says why it can't be used.
pub fn read(bytes: &[u8]) -> Result<Setup, &'static str> {
    #[derive(Deserialize)]
    struct Mark {
        #[serde(rename = "highwestSetup")]
        version: i64,
    }
    if bytes.len() > MAX_FILE {
        return Err(NO_FILE);
    }
    match serde_json::from_slice::<Mark>(bytes) {
        Ok(Mark { version: VERSION }) => {}
        Ok(Mark { version }) if version > VERSION => return Err(NEWER),
        _ => return Err(NOT_A_SETUP),
    }
    let file: Setup = serde_json::from_slice(bytes).map_err(|_| NOT_A_SETUP)?;
    match file.crowded() {
        Some(why) => Err(why),
        None => Ok(file),
    }
}

impl Setup {
    /// Why the file holds too much to bring in.
    fn crowded(&self) -> Option<&'static str> {
        if self.stages.len() > MOST_STAGES {
            return Some(TOO_MANY_STAGES);
        }
        [
            self.fields.len(),
            self.forms.len(),
            self.booking_types.len(),
            self.saved_values.len(),
            self.workflows.len(),
        ]
        .iter()
        .any(|n| *n > MOST)
        .then_some(TOO_MUCH)
    }
}

// ---- What stays behind ----------------------------------------------------------------------

/// What tells whose HighWest this is, to take out of the words in the file.
#[derive(Default)]
struct Private {
    /// What to look for, what stands in for it, and whether the rest of a link goes with it.
    words: Vec<(Vec<char>, &'static str, bool)>,
    /// The last ten digits of each phone number.
    phones: Vec<String>,
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn same(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

impl Private {
    fn load(c: &Connection, origin: &str) -> rusqlite::Result<Private> {
        let mut p = Private::default();
        let setting = |key: &str| db::setting(c, key).map(Option::unwrap_or_default);
        p.hide(origin, LINK, true);
        p.hide(&setting("email_logo")?, LOGO, true);
        let footer = setting("email_footer")?;
        p.hide(&footer, ADDRESS, false);
        p.hide(&setting("business_name")?, NAME, false);
        // "1 High Street" is the address without the town after it too.
        for part in footer.split([',', '\n']) {
            if part.trim().chars().count() > 5 && part.contains(|c: char| c.is_ascii_digit()) {
                p.hide(part, ADDRESS, false);
            }
        }
        for person in alerts::staff(c)? {
            p.hide(&person.email, EMAIL, false);
            // A first name alone is too often a plain word: "Will", "May".
            if person.name.trim().contains(' ') {
                p.hide(&person.name, PERSON, false);
            }
            p.phone(person.mobile.as_deref().unwrap_or(""));
        }
        let mut st = c.prepare("SELECT settings FROM connections")?;
        for settings in st.query_map([], |r| r.get::<_, String>(0))? {
            p.connection(&serde_json::from_str(&settings?).unwrap_or(Value::Null));
        }
        Ok(p)
    }

    fn hide(&mut self, what: &str, label: &'static str, link: bool) {
        let what: Vec<char> = what.trim().chars().collect();
        if what.len() > 1 {
            self.words.push((what, label, link));
        }
    }

    fn phone(&mut self, number: &str) {
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        if digits.len() >= 7 {
            let from = digits.len().saturating_sub(10);
            self.phones.push(digits[from..].to_owned());
        }
    }

    /// The addresses and numbers a connection sends from, answers to and calls.
    fn connection(&mut self, v: &Value) {
        match v {
            Value::String(s) if s.contains('@') => self.hide(s, EMAIL, false),
            Value::String(s) if s.starts_with('+') => self.phone(s),
            Value::Array(all) => all.iter().for_each(|v| self.connection(v)),
            Value::Object(all) => all.values().for_each(|v| self.connection(v)),
            _ => {}
        }
    }

    /// The words without anything private. `{…}` names and other links stay as they are.
    fn out(&self, text: &str, name: &'static str) -> String {
        let t: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < t.len() {
            let until =
                |stop: fn(char) -> bool| (i..t.len()).find(|j| stop(t[*j])).unwrap_or(t.len());
            let link_end = until(|c| c.is_whitespace() || "()<>\"'".contains(c));
            let mut end = i + 1;
            let mut put = None;
            if i == 0 || !in_word(t[i - 1]) {
                let found = self.words.iter().find(|(word, _, link)| {
                    let after = i + word.len();
                    after <= t.len()
                        && word.iter().zip(&t[i..]).all(|(a, b)| same(*a, *b))
                        && (*link || after == t.len() || !in_word(t[after]))
                });
                if let Some((word, label, link)) = found {
                    end = i + word.len();
                    // "acme.com" is an address, which another business's name can't be put into.
                    let host = t.get(end) == Some(&'.')
                        && t.get(end + 1).is_some_and(|c| c.is_alphanumeric());
                    let named = *label == NAME && !host;
                    put = Some(if named { name } else { *label });
                    if *link {
                        end = end.max(link_end);
                    }
                } else if t[i] == '+' || t[i] == '(' || t[i].is_ascii_digit() {
                    let run = until(|c| !c.is_ascii_digit() && !" ()+.-".contains(c));
                    let digits: String = t[i..run].iter().filter(|c| c.is_ascii_digit()).collect();
                    if self.phones.iter().any(|p| digits.contains(p.as_str())) {
                        put = Some(PHONE);
                        let last = (i..run).rfind(|j| t[*j].is_ascii_digit());
                        end = last.map_or(run, |j| j + 1);
                    }
                }
            }
            if put.is_none() {
                if t[i] == '{' {
                    let close = until(|c| c == '}' || c.is_whitespace());
                    if t.get(close) == Some(&'}') {
                        end = close + 1;
                    }
                } else if ["http://", "https://"].iter().any(|scheme| {
                    t[i..].len() > scheme.len()
                        && scheme.chars().zip(&t[i..]).all(|(a, b)| same(a, *b))
                }) {
                    end = link_end;
                }
            }
            match put {
                Some(label) => out.push_str(label),
                None => out.extend(&t[i..end]),
            }
            i = end;
        }
        out
    }
}

/// Calls `f` with each text a person typed into a definition, and whether `{business_name}`
/// may stand in it.
fn each_text(v: &mut Value, key: &str, merges: bool, f: &mut dyn FnMut(&mut String, bool)) {
    const TYPED: [&str; 8] = [
        "subject", "body", "title", "preview", "goal", "value", "tag", "word",
    ];
    match v {
        Value::String(s) if TYPED.contains(&key) => f(s, merges),
        Value::Array(all) => {
            for v in all {
                each_text(v, key, merges, f);
            }
        }
        Value::Object(o) => {
            let message = matches!(
                o.get("type").and_then(Value::as_str),
                Some("send_email" | "send_text" | "alert_team")
            );
            for (key, v) in o.iter_mut() {
                let merges = message && matches!(key.as_str(), "subject" | "body" | "preview");
                each_text(v, key, merges, f);
            }
        }
        _ => {}
    }
}

/// Takes the people, and where web requests go and what they carry, out of a definition. Each
/// leaves something the workflow's own checks ask for before it can be published.
fn strip(def: &mut Value) {
    if let Some(nodes) = def.get_mut("nodes").and_then(Value::as_object_mut) {
        for n in nodes.values_mut().filter_map(Value::as_object_mut) {
            for who in ["owner", "fallback"] {
                if let Some(v) = n.get_mut(who).filter(|v| !v.is_null()) {
                    *v = "".into();
                }
            }
            match n.get("type").and_then(Value::as_str) {
                Some("web_request") => {
                    n.remove("headers");
                    n.insert("url".into(), "".into());
                    let rows = n.get_mut("send").and_then(Value::as_array_mut);
                    for v in rows
                        .into_iter()
                        .flatten()
                        .filter_map(|row| row.get_mut("value"))
                    {
                        // A typed value may be a password; one that only names a field can't.
                        if !v.as_str().is_some_and(only_names) {
                            *v = "".into();
                        }
                    }
                }
                Some("alert_team") => {
                    if let Some(v) = n.get_mut("people")
                        && v.as_array().is_none_or(|p| !p.is_empty())
                    {
                        *v = json!([0]);
                    }
                }
                _ => {}
            }
        }
    }
    no_owner_named(def);
}

fn only_names(value: &str) -> bool {
    let mut rest = value.trim();
    while let Some(after) = rest.strip_prefix('{') {
        let Some((_, left)) = after.split_once('}') else {
            return false;
        };
        rest = left.trim_start();
    }
    rest.is_empty()
}

/// Takes the person out of each "Owner is" condition.
fn no_owner_named(v: &mut Value) {
    match v {
        Value::Array(all) => all.iter_mut().for_each(no_owner_named),
        Value::Object(o) => {
            if o.get("field").is_some_and(|f| f == "owner") && o.contains_key("value") {
                o.insert("value".into(), Value::Null);
            }
            o.values_mut().for_each(no_owner_named);
        }
        _ => {}
    }
}

/// Gives a second thing of the same name a number, since the other end tells them apart by name.
fn own_name(had: &mut BTreeSet<String>, name: String) -> String {
    let short: String = name.chars().take(90).collect();
    let name = std::iter::once(name.clone())
        .chain((2..).map(|n: u32| format!("{short} ({n})")))
        .find(|n| !had.contains(&n.to_lowercase()))
        .unwrap_or(name);
    had.insert(name.to_lowercase());
    name
}

fn collect(c: &Connection, origin: &str) -> rusqlite::Result<Setup> {
    let private = Private::load(c, origin)?;
    let say = |text: &str| private.out(text, NAME);
    let pipelines = db::pipelines(c)?;
    let stages = (db::stage_list(c)?.into_iter())
        .map(|s| StageOf {
            id: s.id,
            name: say(&s.name),
            kind: s.kind,
            pipeline_id: Some(s.pipeline_id),
            pipeline: (pipelines.iter())
                .find(|p| pipelines.len() > 1 && p.0 == s.pipeline_id)
                .map_or_else(String::new, |p| say(&p.1)),
        })
        .collect();
    let fields = (fields::active(c)?.into_iter())
        .map(|f| FieldOf {
            name: say(&f.name),
            options: f.options.iter().map(|o| say(o)).collect(),
            key: f.key,
            kind: f.kind,
        })
        .collect();
    let mut had = BTreeSet::new();
    let mut forms = Vec::new();
    for f in inbox::forms(c)? {
        let Some(f) = inbox::form(c, f.id)? else {
            continue;
        };
        let level = |required| if required { "required" } else { "optional" };
        forms.push(FormOf {
            id: f.id,
            name: own_name(&mut had, say(&f.name)),
            fields: (inbox::FIELDS.iter())
                .map(|k| ((*k).to_owned(), f.field(k).to_owned()))
                .collect(),
            custom: (f.custom.iter())
                .map(|(field, required)| (field.key.clone(), level(*required).to_owned()))
                .collect(),
            consent: f.consent.map(|(_, text)| say(&text)),
        });
    }
    let mut had = BTreeSet::new();
    let booking_types = (calendar::booking_types(c)?.into_iter())
        .map(|t| TypeOf {
            id: t.id,
            name: own_name(&mut had, say(&t.fields.name)),
            minutes: t.fields.minutes,
            gap_minutes: t.fields.gap_minutes,
            notice_minutes: t.fields.notice_minutes,
            days_ahead: t.fields.days_ahead,
            details: say(&t.fields.details),
            place: say(&t.fields.place),
            take_turns: t.fields.take_turns,
        })
        .collect();
    let saved_values = (send::business_values(c)?.into_iter())
        .map(|(name, value)| (name, say(&value)))
        .collect();
    let mut had = BTreeSet::new();
    let mut st = c.prepare(
        "SELECT id, name, settings, draft FROM workflows WHERE deleted_at IS NULL ORDER BY id",
    )?;
    let workflows = st
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .map(|row| {
            let (id, name, settings, draft) = row?;
            let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
            let (settings, mut definition) = (parse(&settings), parse(&draft));
            strip(&mut definition);
            each_text(&mut definition, "", false, &mut |s, merges| {
                *s = private.out(s, if merges { "{business_name}" } else { NAME });
            });
            Ok(WorkflowOf {
                id,
                name: own_name(&mut had, say(&name)),
                settings: (SETTINGS.iter())
                    .map(|k| (*k, settings[*k].clone()))
                    .collect(),
                definition,
            })
        })
        .collect::<rusqlite::Result<_>>()?;
    Ok(Setup {
        highwest_setup: VERSION,
        stages,
        fields,
        forms,
        booking_types,
        saved_values,
        sending_hours: db::setting(c, "sending_hours")?.unwrap_or_default(),
        workflows,
    })
}

// ---- Bringing it in -------------------------------------------------------------------------

enum Did {
    Added(&'static str),
    Here,
    /// Not added, and why.
    No(String),
}

struct Line {
    what: &'static str,
    name: String,
    did: Did,
}

/// One workflow that was added, and what to check in it.
struct Check {
    id: i64,
    name: String,
    checks: Vec<String>,
}

#[derive(Default)]
struct Report {
    lines: Vec<Line>,
    checks: Vec<Check>,
    tags: BTreeSet<String>,
}

impl Report {
    fn line(&mut self, what: &'static str, name: &str, did: Did) {
        let name: String = clean(name).chars().take(100).collect();
        self.lines.push(Line { what, name, did });
    }

    fn added(&self) -> usize {
        (self.lines.iter())
            .filter(|l| matches!(l.did, Did::Added(_)))
            .count()
    }
}

/// What each id and key in the file is here. One that is missing leads nowhere, which the
/// workflow's own checks then say.
#[derive(Default)]
struct Here {
    pipelines: HashMap<i64, i64>,
    stages: HashMap<i64, i64>,
    forms: HashMap<i64, i64>,
    types: HashMap<i64, i64>,
    workflows: HashMap<i64, i64>,
    fields: HashMap<String, String>,
}

impl Here {
    fn field(&self, v: &mut Value) {
        let key = v.as_str().and_then(|key| self.fields.get(key));
        *v = key.map_or("", String::as_str).into();
    }

    fn put(&self, v: &mut Value) {
        match v {
            Value::String(s) if s.contains("{field.") => {
                let mut parts = s.split("{field.");
                let mut out = parts.next().unwrap_or("").to_owned();
                for part in parts {
                    out.push_str("{field.");
                    match part.split_once('}') {
                        Some((key, rest)) => {
                            out.push_str(self.fields.get(key).map_or("", String::as_str));
                            out.push('}');
                            out.push_str(rest);
                        }
                        None => out.push_str(part),
                    }
                }
                *s = out;
            }
            Value::Array(all) => all.iter_mut().for_each(|v| self.put(v)),
            Value::Object(o) => {
                let place = |map: &HashMap<i64, i64>, v: &mut Value| {
                    if !v.is_null() {
                        let id = v.as_i64().and_then(|id| map.get(&id));
                        *v = id.copied().unwrap_or(0).into();
                    }
                };
                for (key, map) in [
                    ("pipelineId", &self.pipelines),
                    ("stageId", &self.stages),
                    ("formId", &self.forms),
                    ("typeId", &self.types),
                    ("workflowId", &self.workflows),
                ] {
                    if let Some(v) = o.get_mut(key) {
                        place(map, v);
                    }
                }
                // Only a condition has an "op": a custom field may have the key "custom" itself.
                if o.contains_key("op") {
                    let field = o.get("field").and_then(Value::as_str).unwrap_or("");
                    if field == "deal_stage" {
                        if let Some(v) = o.get_mut("value") {
                            place(&self.stages, v);
                        }
                    } else if field == "custom"
                        && let Some(v) = o.get_mut("name")
                    {
                        self.field(v);
                    }
                }
                if o.get("type").is_some_and(|t| t == "update_field") {
                    if let Some(v) = o.get_mut("field") {
                        self.field(v);
                    }
                    let more = o.get_mut("more").and_then(Value::as_array_mut);
                    for row in more.into_iter().flatten() {
                        if let Some(v) = row.get_mut("field") {
                            self.field(v);
                        }
                    }
                }
                o.values_mut().for_each(|v| self.put(v));
            }
            _ => {}
        }
    }
}

/// Every tag a definition names, as contacts would have it.
fn tags_of(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Array(all) => all.iter().for_each(|v| tags_of(v, out)),
        Value::Object(o) => {
            let tested = o.get("field").is_some_and(|f| f == "tag");
            let named = o.get(if tested { "value" } else { "tag" });
            out.extend(named.and_then(engine::tag_of));
            o.values().for_each(|v| tags_of(v, out));
        }
        _ => {}
    }
}

/// The hosts of the links in a text.
fn hosts(text: &str, out: &mut BTreeSet<String>) {
    for part in text.split("://").skip(1) {
        let host: String = part
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '.' | '-'))
            .take(80)
            .collect();
        if host.contains('.') {
            out.insert(host.trim_end_matches('.').to_lowercase());
        }
    }
}

/// What a person has to look at in a workflow that was brought in, beside its own checks.
fn to_check(def: &mut Value) -> Vec<String> {
    let mut out = Vec::new();
    let has = |def: &Value, list: &str, kind: &str| match &def[list] {
        Value::Array(all) => all.iter().any(|v| v["type"] == kind),
        Value::Object(all) => all.values().any(|v| v["type"] == kind),
        _ => false,
    };
    if has(def, "nodes", "web_request") {
        out.push(
            "Web request: its address, headers and typed values were left out. Fill them in."
                .to_owned(),
        );
    }
    let mut steps = def["nodes"].as_object().into_iter().flatten();
    if steps.any(|(_, n)| !alerts::chosen(n).is_empty()) {
        out.push("Alert the team: pick who gets it.".to_owned());
    }
    if has(def, "triggers", "webhook") {
        out.push(
            "Webhook received: it has a new address here. Give that to whatever posts to it."
                .to_owned(),
        );
    }
    let (mut links, mut blanks) = (BTreeSet::new(), BTreeSet::new());
    each_text(def, "", false, &mut |s, _| {
        hosts(s, &mut links);
        blanks.extend(LEFT_OUT.into_iter().filter(|b| s.contains(b)));
    });
    if !blanks.is_empty() {
        let blanks: Vec<&str> = blanks.into_iter().collect();
        out.push(format!("Fill in {}.", blanks.join(", ")));
    }
    if !links.is_empty() {
        let shown: Vec<&str> = links.iter().take(5).map(String::as_str).collect();
        let more = if links.len() > 5 { " and others" } else { "" };
        out.push(format!(
            "Links to {}{more}: they may lead to the other business.",
            shown.join(", ")
        ));
    }
    out
}

/// The id of the one named the same, if there is one.
fn by_name<T>(all: impl IntoIterator<Item = (T, String)>, name: &str) -> Option<T> {
    let name = clean(name).to_lowercase();
    all.into_iter()
        .find(|(_, n)| n.to_lowercase() == name)
        .map(|(id, _)| id)
}

/// The pipeline of that name here, added when it isn't there, and whether it was. No name is the
/// first pipeline. Names taken out of the file can leave two alike: the second gets a number.
fn pipeline_here(
    c: &Connection,
    name: &str,
    taken: &[i64],
    actor: &str,
    now: i64,
    report: &mut Report,
) -> rusqlite::Result<Option<(i64, bool)>> {
    const WHAT: &str = "Pipeline";
    let all = db::pipelines(c)?;
    if name.is_empty() {
        return Ok(all.first().map(|p| (p.0, false)));
    }
    let base: String = name.chars().take(56).collect();
    let mut named = name.to_owned();
    for n in 2.. {
        match by_name(all.clone(), &named) {
            None => break,
            Some(id) if taken.contains(&id) => named = format!("{} {n}", base.trim()),
            Some(id) => {
                report.line(WHAT, &named, Did::Here);
                return Ok(Some((id, false)));
            }
        }
    }
    Ok(match stages::add_pipeline(c, &named, actor, now)? {
        Ok(id) => {
            report.line(WHAT, &named, Did::Added(""));
            Some((id, true))
        }
        Err(why) => {
            report.line(WHAT, &named, Did::No(why.into()));
            None
        }
    })
}

/// Adds what `file` has and this HighWest lacks. The preview runs it too, and rolls it back.
fn bring(c: &Connection, file: Setup, me: &str, now: i64) -> rusqlite::Result<Report> {
    let actor = format!("person:{me}");
    let (mut report, mut here) = (Report::default(), Here::default());

    // By the file's own pipeline, so that each is looked up, and reported, once.
    let mut landed: HashMap<(Option<i64>, &str), Option<i64>> = HashMap::new();
    for s in &file.stages {
        const WHAT: &str = "Pipeline stage";
        let theirs = (s.pipeline_id, s.pipeline.as_str());
        let pipeline = match landed.get(&theirs) {
            Some(had) => *had,
            None => {
                let taken: Vec<i64> = landed.values().filter_map(|had| *had).collect();
                let had = pipeline_here(c, &s.pipeline, &taken, &actor, now, &mut report)?;
                // A pipeline just added takes the file's names for its Won and Lost, before any
                // open stage can want one of the words they start with.
                if let Some((id, true)) = had {
                    let ends = file.stages.iter().filter(|e| {
                        (e.pipeline_id, e.pipeline.as_str()) == theirs
                            && matches!(e.kind.as_str(), "won" | "lost")
                    });
                    for end in ends {
                        let all = db::stage_list(c)?;
                        if let Some(own) = all
                            .iter()
                            .find(|had| had.pipeline_id == id && had.kind == end.kind)
                            && let Err(why) = stages::rename(c, own.id, &end.name, &actor, now)?
                        {
                            report.line(WHAT, &end.name, Did::No(why.into()));
                        }
                    }
                }
                let had = had.map(|had| had.0);
                landed.insert(theirs, had);
                had
            }
        };
        let Some(pipeline) = pipeline else {
            continue;
        };
        here.pipelines
            .extend(s.pipeline_id.map(|id| (id, pipeline)));
        let stages = |c: &Connection| -> rusqlite::Result<Vec<db::Stage>> {
            let mut all = db::stage_list(c)?;
            all.retain(|had| had.pipeline_id == pipeline);
            Ok(all)
        };
        let find = |c: &Connection| -> rusqlite::Result<Option<i64>> {
            let all = stages(c)?.into_iter();
            Ok(by_name(all.map(|s| (s.id, s.name)), &s.name))
        };
        // Won and Lost are always there, whatever they are called.
        let id = if matches!(s.kind.as_str(), "won" | "lost") {
            stages(c)?
                .iter()
                .find(|had| had.kind == s.kind)
                .map(|had| had.id)
        } else if let Some(id) = find(c)? {
            report.line(WHAT, &s.name, Did::Here);
            Some(id)
        } else {
            match stages::create(c, pipeline, &s.name, &actor, now)? {
                Ok(()) => report.line(WHAT, &s.name, Did::Added("")),
                Err(why) => report.line(WHAT, &s.name, Did::No(why.into())),
            }
            find(c)?
        };
        here.stages.extend(id.map(|id| (s.id, id)));
    }

    for f in &file.fields {
        const WHAT: &str = "Custom field";
        let all = fields::active(c)?;
        let had = by_name(all.iter().map(|had| (had, had.name.clone())), &f.name);
        let field = if let Some(had) = had {
            let fits = had.kind == f.kind;
            let did = if fits {
                Did::Here
            } else {
                Did::No("A field here has that name and holds something else.".into())
            };
            report.line(WHAT, &f.name, did);
            fits.then(|| had.key.clone())
        } else {
            let options = f.options.join("\n");
            match fields::create(c, &f.name, &f.kind, &options, &actor, now)? {
                Ok(field) => {
                    report.line(WHAT, &f.name, Did::Added(""));
                    Some(field.key)
                }
                Err(why) => {
                    report.line(WHAT, &f.name, Did::No(why.into()));
                    None
                }
            }
        };
        here.fields.extend(field.map(|key| (f.key.clone(), key)));
    }

    let known = fields::active(c)?;
    for f in &file.forms {
        const WHAT: &str = "Form";
        if let Some(id) = by_name(inbox::form_names(c)?, &f.name) {
            report.line(WHAT, &f.name, Did::Here);
            here.forms.extend(id.parse().ok().map(|id| (f.id, id)));
            continue;
        }
        // As the form's own page would post it, so the same rules read it.
        let mut post: HashMap<String, String> = HashMap::from([("name".into(), f.name.clone())]);
        for (name, level) in &f.fields {
            post.insert(format!("field_{name}"), level.clone());
        }
        for (key, level) in &f.custom {
            if let Some(key) = here.fields.get(key) {
                post.insert(format!("field_{}{key}", fields::PREFIX), level.clone());
            }
        }
        if let Some(text) = &f.consent {
            post.insert("consent_on".into(), "yes".into());
            post.insert("consent_text".into(), text.clone());
        }
        match forms_ui::read_post(&post, &known) {
            Ok(edit) => {
                let id = inbox::create_form(c, &edit.name, &actor, now)?;
                inbox::save_form(c, id, &edit, &actor, now)?;
                here.forms.insert(f.id, id);
                report.line(WHAT, &f.name, Did::Added("Off until you turn it on."));
            }
            Err((_, _, why)) => report.line(WHAT, &f.name, Did::No(why.into())),
        }
    }

    for t in &file.booking_types {
        const WHAT: &str = "Booking type";
        let all = calendar::booking_types(c)?.into_iter();
        if let Some(id) = by_name(all.map(|had| (had.id, had.fields.name)), &t.name) {
            report.line(WHAT, &t.name, Did::Here);
            here.types.insert(t.id, id);
            continue;
        }
        let fields = TypeFields {
            name: clean(&t.name),
            minutes: t.minutes,
            gap_minutes: t.gap_minutes,
            notice_minutes: t.notice_minutes,
            days_ahead: t.days_ahead,
            details: crate::web::clean_note(&t.details),
            place: clean(&t.place),
            enabled: false,
            people: vec![me.to_owned()],
            take_turns: t.take_turns,
        };
        match calendar::save_type(c, None, &fields, &actor, now)? {
            Ok(id) => {
                here.types.insert(t.id, id);
                let did = Did::Added("Off, and only with you. Check who, where and the details.");
                report.line(WHAT, &t.name, did);
            }
            Err(refused) => report.line(WHAT, &t.name, Did::No(refused.message)),
        }
    }

    let mut values = send::business_values(c)?;
    let had = values.len();
    for (name, value) in &file.saved_values {
        const WHAT: &str = "Saved value";
        if values.iter().any(|(n, _)| n == name) {
            report.line(WHAT, name, Did::Here);
            continue;
        }
        values.push((name.clone(), clean(value)));
        if let Some((_, why)) = send::business_problem(&values) {
            values.pop();
            report.line(WHAT, name, Did::No(why.into()));
        } else {
            let did = Did::Added("From the other business. Check it in Settings, Business.");
            report.line(WHAT, name, did);
        }
    }
    if values.len() > had {
        db::set_setting(c, "business_values", &json!(values).to_string())?;
    }

    if let Some((from, to)) = send::parse_hours(&file.sending_hours) {
        const WHAT: &str = "Sending hours";
        let clock = |m: i32| format!("{:02}:{:02}", m / 60, m % 60);
        let hours = format!("{}-{}", clock(from), clock(to));
        let had = db::setting(c, "sending_hours")?.unwrap_or_default();
        // Hours chosen here can equal the ones every HighWest starts with, so none are replaced.
        let did = if had == hours {
            Did::Here
        } else {
            Did::No(format!("Your hours are not changed: {had}."))
        };
        report.line(WHAT, &hours, did);
    }

    bring_workflows(c, file.workflows, here, &actor, now, &mut report)?;
    Ok(report)
}

/// Why a definition can't be kept as a draft, by the rules a tool's draft is held to.
fn unusable(def: &Value) -> Option<&'static str> {
    if !engine::opens(def) {
        Some("This workflow can't be read.")
    } else if def.to_string().len() > engine::DRAFT_BYTES {
        Some("This workflow is too long.")
    } else {
        None
    }
}

fn bring_workflows(
    c: &Connection,
    workflows: Vec<WorkflowOf>,
    mut here: Here,
    actor: &str,
    now: i64,
    report: &mut Report,
) -> rusqlite::Result<()> {
    const WHAT: &str = "Workflow";
    let mut st = c.prepare("SELECT id, name FROM workflows WHERE deleted_at IS NULL")?;
    let mut had = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    let mut added = Vec::new();
    // All of them first, empty: one may name another that comes after it.
    for mut w in workflows {
        if let Some(id) = by_name(had.iter().cloned(), &w.name) {
            report.line(WHAT, &w.name, Did::Here);
            here.workflows.insert(w.id, id);
            continue;
        }
        let name = clean(&w.name);
        strip(&mut w.definition);
        let problem = if name.is_empty() || name.chars().count() > 100 {
            Some("Name it in under 100 characters.")
        } else {
            unusable(&w.definition)
        };
        if let Some(why) = problem {
            report.line(WHAT, &w.name, Did::No(why.into()));
            continue;
        }
        let empty = json!({ "v": w.definition["v"], "triggers": [], "nodes": {} });
        let (id, _) = engine::create(c, &name, &empty, actor, now)?;
        report.line(WHAT, &name, Did::Added("Off, as a draft."));
        here.workflows.insert(w.id, id);
        had.push((id, name.clone()));
        added.push((id, name, w));
    }
    for (id, name, mut w) in added {
        here.put(&mut w.definition);
        tags_of(&w.definition, &mut report.tags);
        let mut checks = to_check(&mut w.definition);
        // The names its fields have here can be longer than the ones it came with.
        if let Some(why) = unusable(&w.definition) {
            checks = vec![format!("{why} It came in empty.")];
        } else if let engine::Saved::Yes(problems) =
            engine::save_draft(c, id, None, &w.definition, actor, now)?
        {
            for (at, problem) in problems {
                let check = match w.definition["nodes"][&at]["type"].as_str() {
                    Some(kind) => format!("{}: {problem}", step_label(kind)),
                    None => problem.to_owned(),
                };
                if !checks.contains(&check) {
                    checks.push(check);
                }
            }
        }
        for key in SETTINGS {
            match &w.settings[key] {
                Value::Bool(on) => {
                    engine::set_switch(c, id, key, *on, actor, now)?;
                }
                auto if key == "stopOnReply" && auto == "auto" => {
                    engine::stop_on_reply_by_itself(c, id)?;
                }
                _ => {}
            }
        }
        report.checks.push(Check { id, name, checks });
    }
    Ok(())
}

// ---- Pages ----------------------------------------------------------------------------------

/// The part of Settings, Import that copies a setup.
pub fn section() -> Markup {
    html! {
        section.card.section #setup {
            div.section-head { h2.t-section { "Copy a setup" } }
            p.t-meta { "One file with this HighWest's pipeline stages, custom fields, forms, booking types, saved values, sending hours and workflows, to use in another HighWest." }
            p.t-meta { "Left out: customers, messages, keys, connections, staff emails, phone numbers and full names, and this business's name, logo, sending addresses and numbers, and the postal address in your email footer." }
            p.t-meta { "Anything else typed into messages, saved values, booking details, links and field names goes along as it is, so read the file before you send it to anyone." }
            form method="post" action="/settings/import-export/setup" data-native {
                button.btn type="submit" { "Download setup" }
            }
            form.stack method="post" action="/settings/import-export/setup/preview" enctype="multipart/form-data" {
                div.field {
                    label for="setup-file" { "Setup file from another HighWest" }
                    input.input id="setup-file" name="file" type="file" accept=".json,application/json" required aria-describedby="setup-what";
                    p.t-meta id="setup-what" { "You see what it adds first. It adds only what is missing by name and changes nothing you have. Workflows come in as drafts, turned off." }
                }
                div.form-actions { button.btn type="submit" { "Preview setup" } }
            }
        }
    }
}

fn report_markup(report: &Report, pending: Option<&str>) -> Markup {
    let done = pending.is_none();
    let added = report.added();
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { @if done { "Setup brought in" } @else { "Copy a setup" } } }
                p {
                    @if added == 0 { "Nothing to add: everything that can come from this file is already here." }
                    @else if done { (plural(added, "thing was added", "things were added")) ". Nothing you had was changed, and nothing was sent." }
                    @else { (plural(added, "thing will be added", "things will be added")) ". Nothing you have is changed, and nothing is sent." }
                }
                @if !report.lines.is_empty() {
                    table.table {
                        thead { tr { th { "What" } th { "Name" } th { @if done { "What happened" } @else { "What will happen" } } } }
                        tbody {
                            @for line in &report.lines {
                                tr {
                                    td { (line.what) }
                                    td.diff-text { (line.name) }
                                    td {
                                        @match &line.did {
                                            Did::Added(note) => {
                                                @if done { "Added. " } @else { "Will be added. " }
                                                (note)
                                            }
                                            Did::Here => "Already here, left as it is.",
                                            Did::No(why) => { "Not added. " (why) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                @if !done && report.lines.iter().any(|l| matches!(l.did, Did::Here)) {
                    p.t-meta { "To bring in something whose name is already here, such as a starter workflow the other business changed, rename one of the two first." }
                }
                @if !report.tags.is_empty() {
                    p { "Tags these workflows use: " (report.tags.iter().take(50).map(String::as_str).collect::<Vec<_>>().join(", ")) @if report.tags.len() > 50 { " and " (report.tags.len() - 50) " more" } }
                }
                @if !report.checks.is_empty() {
                    h3.t-section { "Check these workflows before you turn them on" }
                    div.rows {
                        @for w in &report.checks {
                            div.row {
                                div.row-main {
                                    span.row-title {
                                        @if done { a href=(format!("/workflows/{}", w.id)) { (w.name) } } @else { span { (w.name) } }
                                    }
                                    ul.plain-list {
                                        @for check in &w.checks { li { (check) } }
                                        @if w.checks.is_empty() { li { "Read it through, then publish it." } }
                                    }
                                }
                            }
                        }
                    }
                }
                div.form-actions {
                    @if let Some(id) = pending {
                        @if added > 0 {
                            form method="post" action="/settings/import-export/setup/bring" data-native {
                                input type="hidden" name="import" value=(id);
                                button.btn.btn-primary type="submit" { "Bring it in" }
                            }
                        }
                        form method="post" action="/settings/import-export/cancel" {
                            input type="hidden" name="import" value=(id);
                            button.btn type="submit" { "Cancel" }
                        }
                    } @else {
                        a.btn.btn-primary href="/workflows" { "Automation" }
                        a.btn href="/settings/import-export" { "Import" }
                    }
                }
            }
        }
    }
}

fn refused(me: &Person, h: &HeaderMap, problem: &str) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (forms_ui::settings_tabs("import-export"))
            (notice(Some(problem)))
            (section())
        }
    };
    page(me, h, "Copy a setup", body)
}

pub async fn download(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let (origin, actor) = (s.origin.clone(), actor_of(&me));
    let made = s.db.call(move |c| {
        let tx = c.transaction()?;
        let setup = collect(&tx, &origin)?;
        let bytes = serde_json::to_vec(&setup).unwrap_or_default();
        if setup.crowded().is_some() || bytes.is_empty() || bytes.len() > MAX_FILE {
            return Ok(None);
        }
        db::activity(&tx, &actor, "downloaded setup", "settings", "", now_ms())?;
        tx.commit()?;
        Ok(Some(bytes))
    });
    let bytes = match made.await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return refused(&me, &h, "This setup is too large to copy in one file."),
        Err(_) => return oops(),
    };
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"highwest-setup.json\"",
            ),
        ],
        bytes,
    )
        .into_response()
}

/// Runs a file and keeps what it did only when `keep` is set.
async fn run(s: &Arc<AppState>, file: Setup, me: &Person, keep: bool) -> Result<Report, ()> {
    let (state, email) = (s.clone(), me.email.clone());
    s.db.call(move |c| {
        let tx = db::unit(c)?;
        let now = now_ms();
        let report = bring(&tx, file, &email, now)?;
        if keep {
            let detail = plural(report.added(), "thing", "things");
            let actor = format!("person:{email}");
            db::activity(&tx, &actor, "brought in a setup", "settings", &detail, now)?;
            tx.commit()?;
            // New booking types and webhook triggers have public addresses of their own.
            state.known.load(c)?;
        }
        Ok(report)
    })
    .await
    .map_err(|_| ())
}

pub async fn preview(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    multipart: Multipart,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Ok((filename, content)) = upload(multipart).await else {
        return refused(&me, &h, NO_FILE);
    };
    let file = match read(&content) {
        Ok(file) => file,
        Err(problem) => return refused(&me, &h, problem),
    };
    let Ok(report) = run(&s, file, &me, false).await else {
        return oops();
    };
    let id = crate::email::random_token();
    let markup = report_markup(&report, Some(&id));
    let pending = PendingImport {
        filename,
        content,
        custom: HashMap::new(),
        actor: format!("setup:{}", me.email),
        at: now_ms(),
    };
    if !prune_and_insert(&s, id, pending) {
        return oops();
    }
    page(&me, &h, "Copy a setup", markup)
}

pub async fn commit(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let mine = format!("setup:{}", me.email);
    let pending = take_pending(&s, f.get("import").map_or("", String::as_str));
    let Some(pending) = pending.filter(|p| p.actor == mine) else {
        return refused(&me, &h, NOT_READY);
    };
    let Ok(file) = read(&pending.content) else {
        return refused(&me, &h, NOT_A_SETUP);
    };
    match run(&s, file, &me, true).await {
        Ok(report) => page(&me, &h, "Setup brought in", report_markup(&report, None)),
        Err(()) => oops(),
    }
}
