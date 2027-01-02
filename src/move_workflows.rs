//! A workflow of the old system, read from its definition file, as a draft of HighWest's own.
//!
//! Pure: it reads no database and no network. What it can't carry over is never left out quietly.
//! A step, a start or a sending rule with no match here becomes a `not_moved` step, which stops
//! the draft from being published, and everything else worth a look becomes a note.
//!
//! The old system documents only some of its step types. A name marked `false` in the tables
//! below is a plain-word reading of a key its guide doesn't describe, so every step read that way
//! is also named in one note that asks a person to compare it with the original.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

const MOST_STEPS: usize = 200;
const MOST_TRIGGERS: usize = 5;
/// The longest definition the editor and the tools take.
const MOST_CHARS: usize = 60_000;

/// What this HighWest has for a definition to point at.
#[derive(Default)]
pub struct Here {
    /// Each stage's id, and its name after its pipeline's when there are several.
    pub stages: Vec<(i64, String)>,
    /// Each stage's id, its pipeline's and its own name.
    pub stage_names: Vec<(i64, i64, String)>,
    pub pipelines: Vec<(i64, String)>,
    pub forms: Vec<(i64, String)>,
    pub bookings: Vec<(i64, String)>,
    pub workflows: Vec<(i64, String)>,
    /// Custom fields: key and name.
    pub fields: Vec<(String, String)>,
    /// Staff: id, email and name.
    pub staff: Vec<(i64, String, String)>,
    /// The names of the saved business values.
    pub business: Vec<String>,
    /// The old system's names by its ids (an email for a person), where they are known. A
    /// definition holds ids; without this only a name written in it can be matched.
    pub old_names: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    /// The step's name in the old system, or what the note is about.
    pub about: String,
    /// The step of the draft it belongs to.
    #[serde(default)]
    pub node: Option<String>,
    pub text: String,
    #[serde(default)]
    pub done: bool,
}

#[derive(Debug)]
pub struct Moved {
    pub name: String,
    /// The old system's own id, when the file says it.
    pub old_id: Option<String>,
    pub definition: Value,
    pub reentry: bool,
    pub stop_on_reply: bool,
    pub notes: Vec<Note>,
}

#[derive(Clone, Copy, PartialEq)]
enum Do {
    Text,
    Email,
    AddTag,
    RemoveTag,
    If,
    Wait,
    WebRequest,
    Fields,
    Task,
    Note,
    NewDeal,
    MoveDeal,
    Alert,
    Leave,
    Join,
    OptOut,
    Owner,
    /// Looks up, or makes, the contact a webhook is about: `true` only looks up.
    Contact(bool),
}

/// The old system's step types. `true` where its guide shows the step and its settings.
const STEPS: [(&str, Do, bool); 29] = [
    ("sms", Do::Text, true),
    ("add_contact_tag", Do::AddTag, true),
    ("if_else", Do::If, true),
    ("wait", Do::Wait, true),
    ("webhook", Do::WebRequest, true),
    // The guide names these two but not their settings.
    ("send_email", Do::Email, false),
    ("email", Do::Email, false),
    ("remove_contact_tag", Do::RemoveTag, false),
    ("update_contact_field", Do::Fields, false),
    ("update_custom_field", Do::Fields, false),
    ("add_task", Do::Task, false),
    ("create_task", Do::Task, false),
    ("add_note", Do::Note, false),
    ("add_notes", Do::Note, false),
    ("create_opportunity", Do::NewDeal, false),
    ("update_opportunity", Do::MoveDeal, false),
    ("internal_notification", Do::Alert, false),
    ("remove_from_workflow", Do::Leave, false),
    ("add_to_workflow", Do::Join, false),
    ("dnd", Do::OptOut, false),
    ("dnd_contact", Do::OptOut, false),
    ("assign_user", Do::Owner, false),
    ("assign_to_user", Do::Owner, false),
    ("find_contact", Do::Contact(true), false),
    ("create_contact", Do::Contact(false), false),
    ("create_update_contact", Do::Contact(false), false),
    ("create_or_update_contact", Do::Contact(false), false),
    ("custom_webhook", Do::WebRequest, false),
    ("send_sms", Do::Text, false),
];

#[derive(Clone, Copy, PartialEq)]
enum Starts {
    Contact,
    Tag,
    Form,
    Stage,
    Reply,
    Call,
    Booking,
    /// A key that says by itself which booking event it is.
    BookingMade,
    Hook,
}

/// The old system's trigger types, marked the same way.
const TRIGGERS: [(&str, Starts, bool); 16] = [
    ("contact_created", Starts::Contact, true),
    ("contact_tag", Starts::Tag, false),
    ("tag_added", Starts::Tag, false),
    ("form_submission", Starts::Form, false),
    ("form_submitted", Starts::Form, false),
    ("pipeline_stage_updated", Starts::Stage, false),
    ("pipeline_stage_changed", Starts::Stage, false),
    ("opportunity_stage_changed", Starts::Stage, false),
    ("customer_reply", Starts::Reply, false),
    ("customer_replied", Starts::Reply, false),
    ("call_status", Starts::Call, false),
    ("appointment", Starts::Booking, false),
    ("appointment_status", Starts::Booking, false),
    ("customer_appointment", Starts::Booking, false),
    ("customer_booked_appointment", Starts::BookingMade, false),
    ("inbound_webhook", Starts::Hook, false),
];

/// Values in braces, by the old system's name for them. A contact's other values are custom
/// fields.
const FILLED: [(&str, &str); 22] = [
    ("contact.first_name", "first_name"),
    ("contact.last_name", "last_name"),
    ("contact.name", "full_name"),
    ("contact.full_name", "full_name"),
    ("contact.email", "email"),
    ("contact.phone", "phone"),
    ("contact.company_name", "company"),
    ("contact.company", "company"),
    ("user.name", "owner_name"),
    ("user.full_name", "owner_name"),
    ("location.name", "business_name"),
    ("appointment.start_time", "booking_time"),
    ("appointment.only_start_time", "booking_time"),
    ("appointment.start_date", "booking_date"),
    ("appointment.only_start_date", "booking_date"),
    ("appointment.meeting_location", "booking_place"),
    ("appointment.location", "booking_place"),
    ("appointment.cancellation_link", "booking_link"),
    ("appointment.cancel_link", "booking_link"),
    ("appointment.reschedule_link", "booking_link"),
    ("appointment.notes", "booking_notes"),
    ("appointment.title", "booking_type"),
];

/// A key without its case, dots and underscores, so `pipelineStageId` is `pipeline_stage_id`.
fn plain(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn clip(s: &str, max: usize) -> String {
    let s = crate::web::clean(s);
    if s.chars().count() <= max {
        return s;
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// One value or a list of them. None for anything with more inside.
fn scalars(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(rows) => rows.iter().map(scalar).collect(),
        one => scalar(one).map(|s| vec![s]),
    }
}

fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// An object's settings, which remembers the ones that were read. What is left at the end is
/// told, so a setting nobody thought of can't vanish.
struct Bag<'a> {
    rows: Vec<(&'a str, &'a Value)>,
}

impl<'a> Bag<'a> {
    fn new(v: &'a Value) -> Bag<'a> {
        let rows = v.as_object().into_iter().flatten();
        Bag {
            rows: rows
                .filter(|(_, v)| !empty(v))
                .map(|(k, v)| (k.as_str(), v))
                .collect(),
        }
    }

    /// Takes the first setting with one of these names whose value `read` can use.
    fn take<T>(&mut self, names: &[&str], read: impl Fn(&'a Value) -> Option<T>) -> Option<T> {
        for name in names {
            for i in 0..self.rows.len() {
                if plain(self.rows[i].0) == *name
                    && let Some(found) = read(self.rows[i].1)
                {
                    self.rows.remove(i);
                    return Some(found);
                }
            }
        }
        None
    }

    fn text(&mut self, names: &[&str]) -> Option<String> {
        self.take(names, scalar)
    }

    fn list(&mut self, names: &[&str]) -> Vec<String> {
        self.take(names, scalars).unwrap_or_default()
    }

    fn any(&mut self, names: &[&str]) -> Option<&'a Value> {
        self.take(names, Some)
    }

    fn rows_of(&mut self, names: &[&str]) -> Option<&'a Vec<Value>> {
        self.take(names, Value::as_array)
    }

    /// The names of what nothing read. Names only: a value may be a password.
    fn left(self) -> Option<String> {
        let names: Vec<String> = self.rows.iter().map(|(k, _)| clip(k, 40)).collect();
        (!names.is_empty()).then(|| clip(&names.join(", "), 300))
    }
}

/// The one row with this name or id, whatever its case. Two that fit are no match.
fn one<T>(rows: &[T], fits: impl Fn(&T) -> bool) -> Option<&T> {
    let mut found = rows.iter().filter(|r| fits(r));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn stuck(title: &str) -> Value {
    json!({ "type": "not_moved", "title": clip(title, 200) })
}

/// A length such as `{"type": "days", "value": 2}`, and whether it had to be rounded up.
fn length(unit: &str, value: &Value) -> Option<(Value, bool)> {
    let n: i64 = scalar(value)?.trim().parse().ok().filter(|n| *n >= 0)?;
    Some(match plain(unit).as_str() {
        "second" | "seconds" => (json!({ "minutes": n.checked_add(59)? / 60 }), n % 60 != 0),
        "minute" | "minutes" => (json!({ "minutes": n }), false),
        "hour" | "hours" => (json!({ "hours": n }), false),
        "day" | "days" => (json!({ "days": n }), false),
        _ => return None,
    })
}

fn clock(v: &Value) -> Option<String> {
    let s = v.as_str()?.trim();
    let (h, m) = s.split_once(':')?;
    let ok = (1..=2).contains(&h.len())
        && m.len() == 2
        && h.parse::<u8>().ok()? < 24
        && m.parse::<u8>().ok()? < 60;
    ok.then(|| format!("{h:0>2}:{m}"))
}

/// The wait that holds something until a window such as `settings.window` opens. Someone who
/// gets there while it is open goes straight on.
fn window_wait(v: &Value) -> Result<Value, &'static str> {
    const UNCLEAR: &str = "its days or times can't be read";
    let mut bag = Bag::new(v);
    let condition = bag.text(&["condition"]).unwrap_or_default();
    let start = bag.take(&["start"], clock).ok_or(UNCLEAR)?;
    let end = bag.take(&["end"], clock);
    let mut days = Vec::new();
    for day in bag.list(&["days"]) {
        // The old system counts from Sunday, 0.
        let n: usize = day.parse().ok().filter(|n| *n < 7).ok_or(UNCLEAR)?;
        days.push((n + 6) % 7);
    }
    days.sort_unstable();
    days.dedup();
    let mut wait = json!({ "type": "wait", "until": start });
    match condition.as_str() {
        "wait" | "when" => {
            let end = end.ok_or(UNCLEAR)?;
            if end <= start {
                return Err("it runs past midnight, and a wait here ends the same day");
            }
            wait["windowEnd"] = end.into();
        }
        "exact" => {}
        "if" => {
            return Err("it skips messages outside its hours, and a workflow here waits instead");
        }
        _ => return Err(UNCLEAR),
    }
    if bag.left().is_some() {
        return Err(UNCLEAR);
    }
    if !days.is_empty() && days.len() < 7 {
        wait["days"] = days.iter().map(|d| crate::engine::DAYS[*d]).collect();
    }
    Ok(wait)
}

#[derive(Clone)]
enum Seen {
    New,
    /// Its own lines are being followed: a line back to it is a loop.
    Open,
    Done(Option<String>),
}

struct Mover<'a> {
    here: &'a Here,
    actions: Vec<&'a Value>,
    by_id: HashMap<&'a str, usize>,
    /// Where each step leads: the step and the branch the line is for.
    out: HashMap<&'a str, Vec<(&'a str, &'a str)>>,
    into: HashMap<&'a str, Vec<&'a str>>,
    seen: Vec<Seen>,
    nodes: Map<String, Value>,
    notes: Vec<Note>,
    /// Steps and triggers read by plain words, not by the old system's guide.
    compare: Vec<String>,
    window: Option<Value>,
    own_id: Option<String>,
    /// Whether a contact may have more than one deal, when the definition says.
    many_deals: Option<bool>,
    hooked: bool,
    booked: bool,
    /// Which fields of a post a webhook trigger reads, and the values it keeps: name and place.
    hook: Map<String, Value>,
    saves: Vec<(String, String)>,
    /// Marked steps put before the first one: a start or a rule that can't be carried over
    /// changes the whole workflow.
    blocked: Vec<String>,
}

fn kind_of(a: &Value) -> Option<(Do, bool)> {
    if a["isMarketplaceAction"] == true || !empty(&a["workflowsActionType"]) {
        return None;
    }
    let kind = a["type"].as_str()?;
    STEPS.iter().find(|s| s.0 == kind).map(|s| (s.1, s.2))
}

fn messages(a: &Value) -> bool {
    matches!(kind_of(a), Some((Do::Text | Do::Email, _)))
}

fn label(v: &Value) -> String {
    let name = v["name"].as_str().filter(|n| !n.trim().is_empty());
    clip(name.or(v["type"].as_str()).unwrap_or("A step"), 80)
}

impl<'a> Mover<'a> {
    fn note(&mut self, about: &str, text: impl Into<String>) {
        let note = Note {
            about: about.to_owned(),
            node: None,
            text: text.into(),
            done: false,
        };
        // The same value twice in one message is one thing to check.
        if self.notes.last() != Some(&note) {
            self.notes.push(note);
        }
    }

    fn left(&mut self, about: &str, bag: Bag) {
        if let Some(names) = bag.left() {
            self.note(
                about,
                format!("These settings weren't carried over: {names}. Look at them in the old system and set up here what you still need."),
            );
        }
    }

    fn next_id(&mut self) -> String {
        // Reserved at once, so an id is never given twice while a branch is followed.
        let id = format!("s{}", self.nodes.len() + 1);
        self.nodes.insert(id.clone(), Value::Null);
        id
    }

    /// A step that stops the draft from being published, for a way that can't be followed.
    fn dead_end(&mut self, about: &str, why: &str) -> String {
        let id = self.next_id();
        self.nodes
            .insert(id.clone(), stuck(&format!("{about}: {why}")));
        self.notes.push(Note {
            about: about.to_owned(),
            node: Some(id.clone()),
            text: format!("{why}. Build this part by hand, then remove the marked step."),
            done: false,
        });
        id
    }

    fn unmoved(&mut self, about: &str, why: &str) -> Value {
        self.note(
            about,
            format!("This step couldn't be carried over: {why}. Rebuild it another way, then remove the marked step."),
        );
        stuck(about)
    }

    fn block(&mut self, about: &str, why: &str) {
        let id = self.dead_end(about, why);
        self.blocked.push(id);
    }

    fn name_of<'b>(&'b self, raw: &'b str) -> &'b str {
        self.here.old_names.get(raw).map_or(raw, String::as_str)
    }

    fn find(&self, rows: &[(i64, String)], raw: &str) -> Option<i64> {
        let name = self.name_of(raw);
        one(rows, |r| same(&r.1, name)).map(|r| r.0)
    }

    /// The stage an old one is here: the only one of that name, in the old pipeline's when the
    /// file names that. A pipeline that is not here has no stage here either.
    fn find_stage(&self, raw: &str, pipeline: Option<&str>) -> Option<i64> {
        let pipeline = match pipeline {
            Some(named) => Some(self.find(&self.here.pipelines, named)?),
            None => None,
        };
        let there = |stage: &(i64, i64, String)| pipeline.is_none_or(|p| stage.1 == p);
        let labelled = self
            .find(&self.here.stages, raw)
            .filter(|id| self.here.stage_names.iter().any(|s| s.0 == *id && there(s)));
        labelled.or_else(|| {
            let name = self.name_of(raw);
            one(&self.here.stage_names, |s| same(&s.2, name) && there(s)).map(|s| s.0)
        })
    }

    fn person(&self, raw: &str) -> Option<(i64, String)> {
        let name = self.name_of(raw);
        one(&self.here.staff, |p| same(&p.1, name) || same(&p.2, name)).map(|p| (p.0, p.1.clone()))
    }

    fn field(&self, raw: &str) -> Option<String> {
        let name = self.name_of(raw);
        let name = name.strip_prefix("contact.").unwrap_or(name);
        let rows = &self.here.fields;
        one(rows, |f| f.0 == name)
            .or_else(|| one(rows, |f| same(&f.1, name)))
            .map(|f| f.0.clone())
    }

    // ---- Values in braces ----------------------------------------------------------------

    /// Where in a post `inboundWebhookRequest.a.b` is.
    fn in_post(name: &str) -> Option<String> {
        let path = name.strip_prefix("inboundWebhookRequest.")?;
        let ok = !path.is_empty()
            && path.split('.').all(|p| !p.is_empty())
            && !path.contains(['{', '|', ' ']);
        ok.then(|| {
            format!(
                "/{}",
                path.replace('~', "~0").replace('/', "~1").replace('.', "/")
            )
        })
    }

    /// The name a value of the post is kept under.
    fn saved(&mut self, path: &str) -> String {
        if let Some((name, _)) = self.saves.iter().find(|s| s.1 == path) {
            return name.clone();
        }
        let mut name = slug(path);
        if !crate::webstep::name_ok(&name) || name.starts_with("booking_") {
            name = format!("post_{name}").chars().take(30).collect();
        }
        let base: String = name.chars().take(26).collect();
        let mut n = 2;
        while self.saves.iter().any(|s| s.0 == name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        self.saves.push((name.clone(), path.to_owned()));
        name
    }

    /// `{{contact.first_name}}` as `{first_name}`. One with no match becomes a custom field that
    /// isn't there, which the draft's own check refuses in every step until someone deals with it.
    fn fill(&mut self, about: &str, text: &str) -> String {
        let (mut out, mut rest) = (String::new(), text);
        while let Some((before, after)) = rest.split_once("{{") {
            out.push_str(before);
            let Some((name, tail)) = after.split_once("}}") else {
                rest = &rest[before.len()..];
                break;
            };
            let name = name.trim();
            if let Some((_, ours)) = FILLED.iter().find(|f| f.0 == name) {
                out.push_str(&format!("{{{ours}}}"));
            } else if let Some(path) = Self::in_post(name).filter(|_| self.hooked) {
                let saved = self.saved(&path);
                out.push_str(&format!("{{{saved}}}"));
            } else if let Some(key) = name.strip_prefix("contact.").and_then(|f| self.field(f)) {
                out.push_str(&format!("{{field.{key}}}"));
            } else if let Some(value) = name
                .strip_prefix("custom_values.")
                .and_then(|v| one(&self.here.business, |b| *b == v))
            {
                out.push_str(&format!("{{business.{value}}}"));
            } else {
                let ours = match name.strip_prefix("custom_values.") {
                    Some(value) => format!("{{business.{}}}", slug(value)),
                    None => format!(
                        "{{field.{}}}",
                        slug(name.strip_prefix("contact.").unwrap_or(name))
                    ),
                };
                self.note(
                    about,
                    format!("\u{201c}{{{{{}}}}}\u{201d} has no match here, so it says {ours}. Add a custom field or business value with that name, or write something else in its place.", clip(name, 80)),
                );
                out.push_str(&ours);
            }
            rest = tail;
        }
        out + rest
    }

    /// Values a step here shows as typed, because only messages fill them in.
    fn unfilled(&mut self, about: &str, text: &str, ok: &[&str]) {
        let shown: Vec<String> = crate::send::MERGE_FIELDS
            .iter()
            .chain(&crate::send::CUSTOMER_FIELDS)
            .chain(&["booking_type", "booking_notes"])
            .filter(|f| !ok.contains(f))
            .map(|f| format!("{{{f}}}"))
            .filter(|f| text.contains(f.as_str()))
            .collect();
        if !shown.is_empty() {
            self.note(
                about,
                format!("This kind of step can't fill in {} and would show it as typed. Write something else in its place.", shown.join(", ")),
            );
        }
    }

    // ---- Steps ----------------------------------------------------------------------------

    /// One old step as the steps that do the same here, in a row.
    fn step(&mut self, a: &'a Value, about: &str) -> Vec<Value> {
        let kind = a["type"].as_str().unwrap_or("");
        let Some((what, documented)) = kind_of(a) else {
            let mut why = format!(
                "HighWest doesn't know the step type \u{201c}{}\u{201d}",
                clip(kind, 60)
            );
            if let Some(names) = Bag::new(&a["attributes"]).left() {
                why.push_str(&format!(" (its settings were {names})"));
            }
            return vec![self.unmoved(about, &why)];
        };
        if !a["attributes"].is_null() && !a["attributes"].is_object() {
            return vec![self.unmoved(about, "its settings can't be read")];
        }
        if !documented {
            self.compare.push(about.to_owned());
        }
        let mut bag = Bag::new(&a["attributes"]);
        let mut steps = match what {
            Do::Text => {
                let body = bag.text(&["body", "message"]).unwrap_or_default();
                vec![json!({ "type": "send_text", "body": self.fill(about, &body) })]
            }
            Do::Email => vec![self.email(&mut bag, about)],
            Do::AddTag | Do::RemoveTag => {
                let kind = if what == Do::AddTag {
                    "add_tag"
                } else {
                    "remove_tag"
                };
                let mut tags = bag.list(&["tags", "tag"]);
                if tags.is_empty() {
                    // The draft's own check asks for the tag.
                    tags.push(String::new());
                }
                if tags.iter().any(|t| t.contains("{{")) {
                    self.note(
                        about,
                        "A tag here can't have a value filled in. Type the tag itself.",
                    );
                }
                tags.iter()
                    .map(|t| json!({ "type": kind, "tag": t }))
                    .collect()
            }
            Do::Wait => self.wait(&mut bag, about),
            Do::WebRequest => vec![self.web_request(&mut bag, about)],
            Do::Fields => self.fields(&mut bag, about),
            Do::Task => vec![self.task(&mut bag, about)],
            Do::Note => {
                let body = bag
                    .text(&["body", "note", "notes", "text"])
                    .unwrap_or_default();
                let body = self.fill(about, &body);
                self.unfilled(about, &body, &[]);
                vec![json!({ "type": "add_note", "body": body })]
            }
            Do::NewDeal | Do::MoveDeal => vec![self.deal(&mut bag, about, what == Do::NewDeal)],
            Do::Alert => vec![self.alert(&mut bag, about)],
            Do::Leave => self.leave(&mut bag, about),
            Do::Join => self.join(&mut bag, about),
            Do::OptOut => vec![self.opt_out(&mut bag, about)],
            Do::Owner => {
                let people = bag.list(&["user", "userid", "users", "userids", "assignedto"]);
                match &people[..] {
                    [_, _, ..] => vec![self.unmoved(
                        about,
                        "it shares contacts between several people, and a step here assigns one",
                    )],
                    _ => {
                        let raw = people.first().map_or("", String::as_str);
                        vec![json!({ "type": "assign_owner", "owner": self.email_of(about, raw) })]
                    }
                }
            }
            Do::Contact(only) => self.contact(&mut bag, about, a, only),
            // `go` follows a branch itself.
            Do::If => Vec::new(),
        };
        self.left(about, bag);
        if let Some(wait) = self.window.clone().filter(|_| messages(a)) {
            // Straight after another message the window is still open.
            let open = !wait["windowEnd"].is_null()
                && a["id"]
                    .as_str()
                    .and_then(|id| self.into.get(id))
                    .is_some_and(|from| {
                        from.iter().all(|f| {
                            self.by_id
                                .get(f)
                                .is_some_and(|i| messages(self.actions[*i]))
                        })
                    });
            if !open {
                steps.insert(0, wait);
            }
        }
        steps
    }

    fn email(&mut self, bag: &mut Bag, about: &str) -> Value {
        let subject = bag.text(&["subject"]).unwrap_or_default();
        let subject = self.fill(about, &subject);
        let body = bag
            .text(&["html", "body", "message", "content"])
            .unwrap_or_default();
        if body.is_empty() {
            self.note(about, "The file doesn't hold this email's words, which may be in a template. Copy them from the old system.");
        }
        let preview = bag.text(&["previewtext", "preheader"]).unwrap_or_default();
        let (body, mut designed, lost) = marks(&body, false);
        if !lost.is_empty() {
            self.note(
                about,
                format!("This email's look is simpler here: {}. Compare it with the original in the preview.", lost.join("; ")),
            );
        }
        let mut n =
            json!({ "type": "send_email", "subject": subject, "body": self.fill(about, &body) });
        if !preview.is_empty() {
            n["preview"] = self.fill(about, &preview).into();
            designed = true;
        }
        if designed {
            n["layout"] = "designed".into();
        }
        n
    }

    fn wait(&mut self, bag: &mut Bag, about: &str) -> Vec<Value> {
        const ONLY: &str = "HighWest can only read a wait for a length of time";
        let kind = bag.text(&["type"]).unwrap_or_default();
        let after = bag.any(&["startafter"]);
        let window = bag.any(&["window"]);
        let Some(after) = after.filter(|_| matches!(kind.as_str(), "time" | "appointment")) else {
            return vec![self.unmoved(about, ONLY)];
        };
        let mut inner = Bag::new(after);
        let when = inner.text(&["when"]).unwrap_or_else(|| "after".into());
        let unit = inner.text(&["type"]).unwrap_or_default();
        let value = inner.any(&["value"]).unwrap_or(&Value::Null);
        self.left(about, inner);
        let read = length(&unit, value);
        let mut out = match (when.as_str(), read) {
            ("now", _) => {
                self.note(about, "This wait had no length, so it was left out.");
                Vec::new()
            }
            ("after", Some((long, rounded))) if kind == "time" => {
                if rounded {
                    self.note(about, "The shortest wait here is a minute, so this one was rounded up.");
                }
                vec![json!({ "type": "wait", "for": long })]
            }
            ("before", Some((long, _))) if self.booked => {
                self.compare.push(about.to_owned());
                self.note(about, "This waits until that long before the booking starts. Check that it is what the old wait counted back from.");
                vec![json!({ "type": "wait", "before": long })]
            }
            ("before", Some(_)) => vec![self.unmoved(about, "it counts back from a date, which here needs every start of the workflow to be a booking made or moved")],
            _ => vec![self.unmoved(about, ONLY)],
        };
        match window.map(window_wait) {
            Some(Ok(wait)) => out.push(wait),
            Some(Err(why)) => {
                let step = self.unmoved(about, &format!("the wait has a time window, and {why}"));
                out.push(step);
            }
            None => {}
        }
        out
    }

    fn web_request(&mut self, bag: &mut Bag, about: &str) -> Value {
        let method = bag.text(&["method"]).unwrap_or_default().to_uppercase();
        let url = bag.text(&["url"]).unwrap_or_default();
        let url = self.fill(about, url.trim());
        let mut pairs = |names: &[&str]| {
            bag.take(names, |v| {
                v.as_array()?
                    .iter()
                    .map(|r| Some((scalar(&r["key"])?, scalar(&r["value"]).unwrap_or_default())))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default()
        };
        let (headers, data) = (pairs(&["headers"]), pairs(&["customdata"]));
        if !headers.is_empty() {
            // Never the value: it is often a password.
            self.note(about, "Type each header's value again in this step. Values aren't copied, because they are often passwords.");
        }
        self.note(about, "This sends contact details to another system. Check the address and that system still wants them.");
        let send: Vec<Value> = data
            .iter()
            .map(|(k, v)| json!({ "name": k, "value": self.fill(about, v) }))
            .collect();
        let headers: Vec<Value> = headers.iter().map(|(k, _)| json!({ "name": k })).collect();
        json!({ "type": "web_request", "method": method, "url": url, "headers": headers, "send": send, "save": [] })
    }

    /// Rows of a field and its value, as a list or as the step's own two settings.
    fn pairs(bag: &mut Bag) -> Vec<(String, String)> {
        let read = |v: &Value| {
            let mut row = Bag::new(v);
            let key = row.text(&["field", "fieldkey", "key", "id", "name"])?;
            let value = row.text(&["value", "fieldvalue"]).unwrap_or_default();
            row.left().is_none().then_some((key, value))
        };
        if let Some(rows) = bag.take(&["fields", "customfields"], |v| {
            v.as_array()?.iter().map(read).collect::<Option<Vec<_>>>()
        }) {
            return rows;
        }
        match bag.text(&["field", "fieldkey", "fieldid"]) {
            Some(key) => vec![(key, bag.text(&["value", "fieldvalue"]).unwrap_or_default())],
            None => Vec::new(),
        }
    }

    fn fields(&mut self, bag: &mut Bag, about: &str) -> Vec<Value> {
        let mut rows = Vec::new();
        for (raw, value) in Self::pairs(bag) {
            let field = self.field(&raw);
            if field.is_none() {
                self.note(
                    about,
                    format!("It set \u{201c}{}\u{201d}, which isn't a custom field here. Add the field in Settings, or remove it from this step.", clip(self.name_of(&raw), 80)),
                );
            }
            // The draft's own check refuses an empty field.
            rows.push(
                json!({ "field": field.unwrap_or_default(), "value": self.fill(about, &value) }),
            );
        }
        if rows.is_empty() {
            rows.push(json!({ "field": "", "value": "" }));
        }
        rows.chunks(crate::engine::MOST_FIELDS)
            .map(|rows| {
                let mut n = rows[0].clone();
                n["type"] = "update_field".into();
                if rows.len() > 1 {
                    n["more"] = rows[1..].to_vec().into();
                }
                n
            })
            .collect()
    }

    /// A staff member's email, or the old words when nobody here fits, which the draft refuses.
    fn email_of(&mut self, about: &str, raw: &str) -> String {
        if let Some((_, email)) = self.person(raw) {
            return email;
        }
        self.note(
            about,
            format!(
                "Nobody here matches \u{201c}{}\u{201d}. Pick the person.",
                clip(self.name_of(raw), 80)
            ),
        );
        "someone".into()
    }

    fn task(&mut self, bag: &mut Bag, about: &str) -> Value {
        const TITLE: [&str; 5] = ["full_name", "first_name", "last_name", "phone", "email"];
        let ok = [&TITLE[..], &["company"]].concat();
        let title = bag.text(&["title", "name"]).unwrap_or_default();
        let mut n = json!({ "type": "add_task", "title": self.fill(about, &title) });
        if let Some(body) = bag.text(&["body", "description"]) {
            n["body"] = self.fill(about, &body).into();
        }
        let words = format!("{} {}", n["title"], n["body"]);
        self.unfilled(about, &words, &ok);
        let days = bag.take(&["dueindays", "duedate"], |v| {
            let unit = v["type"].as_str().unwrap_or("days");
            let value = if v.is_object() { &v["value"] } else { v };
            matches!(unit, "day" | "days").then_some(())?;
            scalar(value)?.parse::<i64>().ok()
        });
        if let Some(days) = days {
            n["dueInDays"] = days.into();
        }
        if let Some(who) = bag.text(&["assignedto", "userid", "user"]) {
            n["owner"] = self.email_of(about, &who).into();
        }
        n
    }

    fn deal(&mut self, bag: &mut Bag, about: &str, new: bool) -> Value {
        let stage = bag.text(&["pipelinestageid", "stageid", "pipelinestage", "stage"]);
        let pipeline = bag.text(&["pipelineid", "pipeline"]);
        let found = stage
            .as_deref()
            .and_then(|s| self.find_stage(s, pipeline.as_deref()));
        if let (Some(stage), None) = (&stage, found) {
            self.note(
                about,
                format!(
                    "There is no stage \u{201c}{}\u{201d} here. Pick one.",
                    clip(self.name_of(stage), 80)
                ),
            );
        }
        if !new {
            return json!({ "type": "move_deal", "stageId": found });
        }
        let title = bag
            .text(&["name", "title", "opportunityname"])
            .unwrap_or_default();
        let title = self.fill(about, &title);
        self.unfilled(
            about,
            &title,
            &[
                "full_name",
                "first_name",
                "last_name",
                "phone",
                "email",
                "company",
            ],
        );
        let mut n = json!({ "type": "create_deal", "title": title, "stageId": found });
        let cents = bag.take(&["monetaryvalue", "value"], |v| {
            let value: f64 = scalar(v)?.trim().parse().ok()?;
            let cents = (value * 100.0).round();
            (0.0..=crate::engine::MAX_DEAL_VALUE as f64)
                .contains(&cents)
                .then_some(cents as i64)
        });
        if let Some(cents) = cents {
            n["valueCents"] = cents.into();
        }
        bag.take(&["status"], |v| (v == "open").then_some(()));
        if let Some(who) = bag.text(&["assignedto", "userid", "user"]) {
            n["owner"] = self.email_of(about, &who).into();
        }
        match self.many_deals {
            Some(false) => n["ifOpen"] = "move".into(),
            Some(true) => {}
            None => self.note(about, "This makes a new opportunity every time. If someone with an open one should keep it, choose that in this step."),
        }
        n
    }

    fn alert(&mut self, bag: &mut Bag, about: &str) -> Value {
        let kind = bag
            .text(&["type", "channel", "notificationtype"])
            .unwrap_or_default();
        let channel = match plain(&kind).as_str() {
            "email" => "email",
            "sms" | "text" => "text",
            _ => return self.unmoved(about, "an alert here goes by email or text only"),
        };
        let mut n = json!({ "type": "alert_team", "channel": channel, "toOwner": false });
        if channel == "email" {
            let subject = bag.text(&["subject"]).unwrap_or_default();
            n["subject"] = self.fill(about, &subject).into();
        }
        let body = bag.text(&["html", "body", "message"]).unwrap_or_default();
        // An alert is plain words, so a designed one keeps only those.
        let body = if channel == "email" {
            marks(&body, true).0
        } else {
            body
        };
        n["body"] = self.fill(about, &body).into();
        let mut people = Vec::new();
        for raw in bag.list(&[
            "users",
            "userids",
            "user",
            "userid",
            "to",
            "selectedusers",
            "selecteduser",
        ]) {
            if matches!(
                plain(&raw).as_str(),
                "assigneduser" | "assignedto" | "owner"
            ) {
                n["toOwner"] = true.into();
            } else if let Some((id, _)) = self.person(&raw) {
                if !people.contains(&id) {
                    people.push(id);
                }
            } else {
                self.note(
                    about,
                    format!("It also went to \u{201c}{}\u{201d}, who isn't on the team here. Add them to the team and to this alert, or leave them out.", clip(self.name_of(&raw), 80)),
                );
            }
        }
        n["people"] = json!(people);
        n
    }

    fn leave(&mut self, bag: &mut Bag, about: &str) -> Vec<Value> {
        let named = bag.list(&["workflowid", "workflowids", "workflow", "workflows"]);
        if named.is_empty() {
            self.note(about, "The file doesn't say which workflow this leaves. Pick it, or use a Stop step if it is this one.");
            return vec![json!({ "type": "stop_workflow" })];
        }
        let (own, others): (Vec<_>, Vec<_>) = named
            .iter()
            .partition(|w| self.own_id.as_deref() == Some(w.as_str()));
        let mut out = Vec::new();
        for raw in others {
            let mut n = json!({ "type": "stop_workflow" });
            match self.find(&self.here.workflows, raw) {
                Some(id) => n["workflowId"] = id.into(),
                None => self.note(
                    about,
                    format!("It leaves \u{201c}{}\u{201d}, which isn't here yet. Move that workflow, then pick it in this step.", clip(self.name_of(raw), 80)),
                ),
            }
            out.push(n);
        }
        if !own.is_empty() {
            out.push(json!({ "type": "stop" }));
        }
        out
    }

    fn join(&mut self, bag: &mut Bag, about: &str) -> Vec<Value> {
        let named = bag.list(&["workflowid", "workflowids", "workflow", "workflows"]);
        if named.is_empty() {
            self.note(
                about,
                "The file doesn't say which workflow this starts. Pick it.",
            );
            return vec![json!({ "type": "start_workflow" })];
        }
        let mut out = Vec::new();
        for raw in &named {
            if self.own_id.as_deref() == Some(raw.as_str()) {
                out.push(self.unmoved(
                    about,
                    "it starts this same workflow again, which a workflow here can't do",
                ));
                continue;
            }
            let mut n = json!({ "type": "start_workflow" });
            match self.find(&self.here.workflows, raw) {
                Some(id) => n["workflowId"] = id.into(),
                None => self.note(
                    about,
                    format!("It starts \u{201c}{}\u{201d}, which isn't here yet. Move that workflow, then pick it in this step.", clip(self.name_of(raw), 80)),
                ),
            }
            out.push(n);
        }
        out
    }

    fn opt_out(&mut self, bag: &mut Bag, about: &str) -> Value {
        let state = bag.text(&["enable", "enabled", "status", "action", "type", "dnd"]);
        let state = plain(state.as_deref().unwrap_or(""));
        if matches!(
            state.as_str(),
            "false" | "disable" | "disabled" | "off" | "inactive" | "remove"
        ) {
            return self.unmoved(about, "it turned messages back on, and nothing here undoes an opt-out except the person or an admin");
        }
        let channels = bag.list(&["channels", "channel"]);
        let has = |names: &[&str]| channels.iter().any(|c| names.contains(&plain(c).as_str()));
        let known = channels
            .iter()
            .all(|c| matches!(plain(c).as_str(), "email" | "sms" | "text"));
        let channel = match (has(&["email"]), has(&["sms", "text"])) {
            (true, false) if known => "email",
            (false, true) if known => "text",
            (true, true) if known => "both",
            _ => {
                self.note(about, "It isn't clear which messages this stops, so it opts them out of both email and texts.");
                "both"
            }
        };
        json!({ "type": "opt_out", "channel": channel })
    }

    /// A webhook's first step that finds its contact is part of the trigger here.
    fn contact(&mut self, bag: &mut Bag, about: &str, a: &Value, only: bool) -> Vec<Value> {
        let first = a["id"]
            .as_str()
            .is_some_and(|id| !self.into.contains_key(id));
        let mut rows = Self::pairs(bag);
        for key in [
            "email",
            "phone",
            "firstname",
            "lastname",
            "name",
            "companyname",
        ] {
            if let Some(value) = bag.text(&[key]) {
                rows.push((key.into(), value));
            }
        }
        if !self.hooked || !first {
            return vec![self.unmoved(about, "HighWest finds or adds the contact in the trigger, so only the first step after a webhook can do this")];
        }
        for (key, value) in rows {
            let ours = match plain(key.strip_prefix("contact.").unwrap_or(&key)).as_str() {
                "email" => "email",
                "phone" => "phone",
                "firstname" | "name" | "fullname" => "name",
                "lastname" => "lastName",
                "companyname" | "company" => "company",
                _ => "",
            };
            let path = value
                .trim()
                .strip_prefix("{{")
                .and_then(|v| v.strip_suffix("}}"))
                .and_then(|v| Self::in_post(v.trim()));
            match path.filter(|_| !ours.is_empty() && !self.hook.contains_key(ours)) {
                Some(path) => {
                    self.hook.insert(ours.into(), path.into());
                }
                None => self.note(
                    about,
                    format!("The trigger can't set \u{201c}{}\u{201d} on the contact. Use an Update field step for it.", clip(&key, 80)),
                ),
            }
        }
        self.hook.insert("existingOnly".into(), only.into());
        self.note(
            about,
            if only {
                "The webhook trigger does this here: a post that matches no contact does nothing."
            } else {
                "The webhook trigger does this here: a post that matches no contact adds one."
            },
        );
        Vec::new()
    }

    // ---- Lines ----------------------------------------------------------------------------

    fn line(&mut self, about: &str, to: &str) -> Option<String> {
        match self.by_id.get(to) {
            Some(i) => self.go(*i),
            None => Some(self.dead_end(about, "It led to a step that isn't in the file")),
        }
    }

    /// Where a branch goes, when at most one line leaves it.
    fn way(&mut self, about: &str, to: &[&'a str]) -> Option<String> {
        match to {
            [] => None,
            [one] => self.line(about, one),
            _ => Some(self.dead_end(
                about,
                "It led to several steps at once, and a step here leads to one",
            )),
        }
    }

    /// Writes a step and everything after it, and says where it begins.
    fn go(&mut self, i: usize) -> Option<String> {
        let a = self.actions[i];
        let about = label(a);
        match &self.seen[i] {
            Seen::Done(head) => return head.clone(),
            Seen::Open => {
                return Some(self.dead_end(
                    &about,
                    "The workflow went back to this step, and a workflow here never repeats a step",
                ));
            }
            Seen::New => self.seen[i] = Seen::Open,
        }
        let outs = a["id"]
            .as_str()
            .and_then(|id| self.out.get(id))
            .cloned()
            .unwrap_or_default();
        let from = self.notes.len();
        let mut known = Bag::new(a);
        for key in [
            "id",
            "type",
            "name",
            "attributes",
            "position",
            "metadata",
            "workflowsactiontype",
            "ismarketplaceaction",
        ] {
            known.any(&[key]);
        }
        self.left(&about, known);
        let head = if matches!(kind_of(a), Some((Do::If, _))) {
            self.branch(a, &about, &outs, from)
        } else {
            let steps = self.step(a, &about);
            let ids: Vec<String> = steps.iter().map(|_| self.next_id()).collect();
            self.tie(from, ids.last());
            let ends = steps.last().is_some_and(|s| s["type"] == "stop");
            let next = match &outs[..] {
                _ if ends => None,
                [(to, "")] => self.line(&about, to),
                [] => None,
                _ => Some(self.dead_end(
                    &about,
                    "It led to several steps or had branches of its own, which can't be read",
                )),
            };
            for (n, mut step) in steps.into_iter().enumerate() {
                if step["type"] != "stop" {
                    let to = ids.get(n + 1).or(next.as_ref());
                    step["next"] = json!(to);
                    if step["type"] == "web_request" {
                        // A failed call doesn't stop what follows it.
                        step["failed"] = json!(to);
                    }
                }
                self.nodes.insert(ids[n].clone(), step);
            }
            ids.into_iter().next().or(next)
        };
        self.seen[i] = Seen::Done(head.clone());
        head
    }

    /// Ties the notes written since `from` to the step they are about.
    fn tie(&mut self, from: usize, node: Option<&String>) {
        for note in &mut self.notes[from..] {
            if note.node.is_none() {
                note.node = node.cloned();
            }
        }
    }

    /// An if/else with several branches is several If steps, each asked when the one before
    /// says no.
    fn branch(
        &mut self,
        a: &'a Value,
        about: &str,
        outs: &[(&'a str, &'a str)],
        from: usize,
    ) -> Option<String> {
        let mut bag = Bag::new(&a["attributes"]);
        bag.any(&["conditionname"]);
        bag.any(&["nonebranchname"]);
        bag.take(&["if"], |v| (v == true).then_some(()));
        bag.take(&["operator"], |v| (v == "and").then_some(()));
        let readable = bag
            .take(&["version"], |v| (*v == 2).then_some(()))
            .is_some();
        let branches = bag.rows_of(&["branches"]).map_or(&[][..], Vec::as_slice);
        self.left(about, bag);
        let mut left: Vec<(&str, &str)> = outs.to_vec();
        let mut take = |id: &str| -> Vec<&'a str> {
            let mine = left.iter().filter(|o| o.1 == id).map(|o| o.0).collect();
            left.retain(|o| o.1 != id);
            mine
        };
        let mut rows: Vec<(String, Value, Vec<&'a str>)> = Vec::new();
        for b in branches {
            let named = format!("{about}: {}", label(b));
            let id = b["id"].as_str().filter(|id| !id.is_empty());
            let when = if readable { self.when(b, &named) } else { None };
            rows.push((
                named,
                when.unwrap_or(Value::Null),
                id.map_or(Vec::new(), &mut take),
            ));
        }
        let no = take("no");
        if rows.is_empty() {
            rows.push((about.to_owned(), Value::Null, Vec::new()));
        }
        if !left.is_empty() {
            self.note(about, "One of its lines belongs to a branch the file doesn't describe. Steps nothing leads to are kept on the page: join them where they belong.");
        }
        let ids: Vec<String> = rows.iter().map(|_| self.next_id()).collect();
        for (n, (named, when, _)) in rows.iter().enumerate() {
            if when.is_null() {
                let raw = branches.get(n).map_or(String::new(), said);
                self.note(
                    named,
                    format!(
                        "This condition couldn't be read, so it is empty. Set it by hand.{raw}"
                    ),
                );
            }
            self.tie(from, Some(&ids[n]));
        }
        let last = self.way(about, &no);
        for (n, (named, when, to)) in rows.into_iter().enumerate() {
            let yes = self.way(&named, &to);
            let when = if when.is_null() {
                json!({ "all": [] })
            } else {
                when
            };
            let no = ids.get(n + 1).or(last.as_ref());
            self.nodes.insert(
                ids[n].clone(),
                json!({ "type": "if", "when": when, "yes": yes, "no": no }),
            );
        }
        ids.into_iter().next()
    }

    /// A branch's conditions, all of them or none: half a condition would mean something else.
    fn when(&mut self, branch: &Value, about: &str) -> Option<Value> {
        let how = |v: &Value| match v["operator"].as_str() {
            Some("and") => Some("all"),
            Some("or") => Some("any"),
            _ => None,
        };
        let mut bag = Bag::new(branch);
        bag.any(&["id"]);
        bag.any(&["name"]);
        bag.any(&["operator"]);
        let segments = bag.rows_of(&["segments"])?;
        let mut used = Vec::new();
        let mut conds = Vec::new();
        for s in segments {
            let rows = s["conditions"].as_array()?;
            let mut rest = Bag::new(s);
            rest.any(&["conditions"]);
            rest.any(&["operator"]);
            rest.any(&["id"]);
            if rest.left().is_some() || rows.is_empty() {
                return None;
            }
            if rows.len() > 1 {
                used.push(how(s)?);
            }
            for row in rows {
                conds.push(self.condition(row)?);
            }
        }
        if segments.len() > 1 {
            used.push(how(branch)?);
        }
        // "A and (B or C)" fits in no one If step here.
        if bag.left().is_some()
            || !(1..=10).contains(&conds.len())
            || used.windows(2).any(|w| w[0] != w[1])
        {
            return None;
        }
        if conds.iter().any(|c| !c.1) {
            self.note(
                about,
                format!("The old system's guide doesn't describe this condition, so it was read by its words. Check it means the same.{}", said(branch)),
            );
        }
        let rows: Vec<Value> = conds.into_iter().map(|c| c.0).collect();
        Some(match used.first() {
            Some(&"any") => json!({ "any": rows }),
            _ => json!({ "all": rows }),
        })
    }

    /// One condition, and whether the old system's guide shows it. Only words that can mean one
    /// thing are read; an operator such as `index-of-true` is left to a person.
    fn condition(&self, v: &Value) -> Option<(Value, bool)> {
        let mut bag = Bag::new(v);
        bag.any(&["id"]);
        let kind = bag.text(&["conditiontype"])?;
        let about = bag.text(&["conditionsubtype"])?;
        let op = bag.text(&["conditionoperator"])?;
        let values = bag.list(&["conditionvalue"]);
        if kind != "contact_detail"
            || bag.left().is_some()
            || values.len() > 1
            || values.iter().any(|v| v.contains("{{"))
        {
            return None;
        }
        let op = match plain(&op).as_str() {
            "hasvalue" | "isnotempty" => "set",
            "hasnovalue" | "isempty" => "unset",
            "is" | "eq" | "equals" => "is",
            "isnot" | "noteq" | "notequals" => "not",
            "contains" | "has" | "includes" => "contains",
            "notcontains" | "doesnotcontain" => "lacks",
            _ => return None,
        };
        let value = values.first();
        // An operator that needs a value and has none, or the other way about, isn't understood.
        if matches!(op, "set" | "unset") != value.is_none() {
            return None;
        }
        let cond = match (plain(&about).as_str(), op) {
            (field @ ("email" | "phone"), "set" | "unset") => {
                return Some((
                    json!({ "field": field, "op": op }),
                    field == "email" && op == "set",
                ));
            }
            ("tag" | "tags", "is" | "contains") => {
                json!({ "field": "tag", "op": "has", "value": value })
            }
            ("tag" | "tags", "not" | "lacks") => {
                json!({ "field": "tag", "op": "lacks", "value": value })
            }
            (_, "lacks") => return None,
            _ => {
                let key = self.field(&about)?;
                let mut cond = json!({ "field": "custom", "name": key, "op": op });
                if let Some(value) = value {
                    cond["value"] = value.as_str().into();
                }
                cond
            }
        };
        Some((cond, false))
    }

    // ---- Triggers -------------------------------------------------------------------------

    /// The triggers here that start for the same people, or why there are none. One filter that
    /// isn't understood refuses the whole trigger: without it, it would start for more people.
    fn trigger(&mut self, t: &'a Value, about: &str) -> Result<Vec<Value>, String> {
        let kind = t["type"].as_str().unwrap_or("");
        let found = TRIGGERS.iter().find(|r| r.0 == kind);
        let Some((_, starts, documented)) = found
            .filter(|_| empty(&t["workflowsTriggerType"]) && empty(&t["integrationAccountId"]))
        else {
            return Err(format!(
                "HighWest doesn't know the trigger type \u{201c}{}\u{201d}",
                clip(kind, 60)
            ));
        };
        let mut known = Bag::new(t);
        for key in [
            "id",
            "type",
            "name",
            "position",
            "testresponse",
            "metadata",
            "mastertype",
        ] {
            known.any(&[key]);
        }
        let conditions = known
            .rows_of(&["conditions"])
            .map_or(&[][..], Vec::as_slice);
        if let Some(names) = known.left() {
            return Err(format!("it has settings HighWest can't read ({names})"));
        }
        let mut filters: Vec<(String, Vec<String>)> = Vec::new();
        for row in conditions {
            let mut bag = Bag::new(row);
            // Labels of the screen it was made on.
            for key in ["id", "title", "type"] {
                bag.any(&[key]);
            }
            let field = bag.text(&["field"]).unwrap_or_default();
            let op = bag.text(&["operator"]).unwrap_or_default();
            let values = bag.list(&["value"]);
            let is = op == "=="
                || matches!(
                    plain(&op).as_str(),
                    "is" | "eq" | "equals" | "in" | "isanyof"
                );
            if !is || field.is_empty() || values.is_empty() || bag.left().is_some() {
                return Err(format!(
                    "its filter on \u{201c}{}\u{201d} can't be read",
                    clip(&field, 60)
                ));
            }
            filters.push((plain(&field), values));
        }
        let mut filter = |names: &[&str]| {
            let at = filters.iter().position(|f| names.contains(&f.0.as_str()))?;
            Some(filters.remove(at).1)
        };
        let out: Vec<Value> = match starts {
            Starts::Contact => vec![json!({ "type": "contact_added" })],
            Starts::Hook => vec![json!({ "type": "webhook" })],
            Starts::Tag => filter(&["tag", "tags", "tagadded", "tagsadded"])
                .ok_or("it doesn't name a tag that is added")?
                .iter()
                .map(|t| json!({ "type": "tag_added", "tag": t }))
                .collect(),
            Starts::Form => match filter(&["form", "formid"]) {
                None => vec![json!({ "type": "form_submitted" })],
                Some(forms) => {
                    let mut out = Vec::new();
                    for raw in forms {
                        let id = self.find(&self.here.forms, &raw);
                        if id.is_none() {
                            self.note(about, format!("There is no form \u{201c}{}\u{201d} here. Make it in Settings, Forms, and pick it in the trigger.", clip(self.name_of(&raw), 80)));
                        }
                        // No form at all would mean any form: 0 is one that doesn't exist.
                        out.push(json!({ "type": "form_submitted", "formId": id.unwrap_or(0) }));
                    }
                    out
                }
            },
            Starts::Stage => {
                let pipeline = filter(&["pipeline", "pipelineid"]);
                let pipeline = pipeline.as_ref().and_then(|p| p.first());
                let stages = filter(&["stage", "stageid", "pipelinestage", "pipelinestageid"])
                    .ok_or("it doesn't name a stage")?;
                let mut out = Vec::new();
                for raw in stages {
                    let id = self.find_stage(&raw, pipeline.map(String::as_str));
                    if id.is_none() {
                        self.note(about, format!("There is no stage \u{201c}{}\u{201d} here. Pick one in the trigger.", clip(self.name_of(&raw), 80)));
                    }
                    out.push(json!({ "type": "deal_moved", "stageId": id }));
                }
                out
            }
            Starts::Reply => match filter(&["channel", "replychannel"]) {
                None => vec![json!({ "type": "contact_replied", "channel": "any" })],
                Some(channels) => channels
                    .iter()
                    .map(|c| match plain(c).as_str() {
                        "sms" | "text" => {
                            Ok(json!({ "type": "contact_replied", "channel": "text" }))
                        }
                        "email" => Ok(json!({ "type": "contact_replied", "channel": "email" })),
                        _ => Err("it waits for a reply on a channel HighWest doesn't have"),
                    })
                    .collect::<Result<_, _>>()?,
            },
            Starts::Call => {
                let statuses =
                    filter(&["status", "callstatus"]).ok_or("it doesn't say which calls")?;
                if !statuses
                    .iter()
                    .all(|s| matches!(plain(s).as_str(), "noanswer" | "missed"))
                {
                    return Err("a call can start a workflow here only when it was missed".into());
                }
                match filter(&["direction", "calldirection"]) {
                    None => self.note(
                        about,
                        "A missed call here is one a customer made to you, never one you made.",
                    ),
                    Some(d) if d.iter().all(|d| plain(d) == "inbound") => {}
                    Some(_) => {
                        return Err(
                            "only a call a customer made to you can start a workflow here".into(),
                        );
                    }
                }
                vec![json!({ "type": "call_missed" })]
            }
            Starts::Booking | Starts::BookingMade => {
                let mut kinds: Vec<&str> = Vec::new();
                match filter(&["status", "appointmentstatus"]) {
                    None if *starts == Starts::BookingMade => kinds.push("booking_made"),
                    None => return Err("it doesn't say which appointment status".into()),
                    Some(statuses) => {
                        for s in &statuses {
                            kinds.push(match plain(s).as_str() {
                                "new" | "confirmed" => "booking_made",
                                "cancelled" => "booking_cancelled",
                                "noshow" => "booking_no_show",
                                _ => return Err(format!("no start here matches the appointment status \u{201c}{}\u{201d}", clip(s, 40))),
                            });
                        }
                    }
                }
                let calendars = filter(&["calendar", "calendarid"]);
                let mut out = Vec::new();
                for kind in kinds {
                    for raw in calendars.iter().flatten() {
                        let id = self.find(&self.here.bookings, raw);
                        if id.is_none() {
                            self.note(about, format!("There is no booking type \u{201c}{}\u{201d} here. Make it in Calendar, and pick it in the trigger.", clip(self.name_of(raw), 80)));
                        }
                        out.push(json!({ "type": kind, "typeId": id.unwrap_or(0) }));
                    }
                    if calendars.is_none() {
                        out.push(json!({ "type": kind }));
                    }
                }
                out
            }
        };
        if let Some((field, _)) = filters.first() {
            return Err(format!(
                "its filter on \u{201c}{}\u{201d} can't be read",
                clip(field, 60)
            ));
        }
        if !documented {
            self.compare.push(about.to_owned());
        }
        Ok(out)
    }

    fn settings(&mut self, v: &'a Value) -> (bool, bool) {
        const ABOUT: &str = "Settings";
        let mut bag = Bag::new(v);
        let flag = |v: &Value| v.as_bool();
        let again = bag.take(&["allowreentry"], flag);
        let stops = bag.take(&["stoponresponse"], flag);
        self.many_deals = bag.take(&["allowmultipleopportunities"], flag);
        if again != Some(true) {
            self.note(ABOUT, "A contact went through this at most once in the old system. Here they can start again after they finish. If that matters, add a tag at the end and an If step at the start that checks for it.");
        }
        if stops.is_none() {
            self.note(ABOUT, "The file doesn't say whether a reply stops this workflow. Here it does. Change that in its Settings if it shouldn't.");
        }
        if bag.take(&["isconversationsmarkasread"], flag) == Some(true) {
            self.note(
                ABOUT,
                "It marked conversations as read. A workflow here never does.",
            );
        }
        if let Some(zone) = bag.text(&["timezone"])
            && zone != "account"
        {
            self.note(ABOUT, "It used each contact's own time zone. Every time here is in your business's time zone.");
        }
        if bag.any(&["senderaddress"]).is_some() {
            self.note(ABOUT, "It had a sender name, address or number of its own. Messages here go from the ones in Settings.");
        }
        match bag.any(&["window"]).map(window_wait) {
            None => {}
            Some(Ok(wait)) => {
                self.window = Some(wait);
                self.note(ABOUT, "It sent messages only at certain times, so a wait for those times was added before its emails and texts.");
            }
            Some(Err(why)) => self.block("Sending times", &sentence(why)),
        }
        self.left(ABOUT, bag);
        (again == Some(true), stops.unwrap_or(true))
    }
}

/// A condition or branch in the old system's own words, for a person to read.
fn said(branch: &Value) -> String {
    let rows: Vec<String> = branch["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["conditions"].as_array().into_iter().flatten())
        .map(|c| {
            [
                "conditionType",
                "conditionSubType",
                "conditionOperator",
                "conditionValue",
            ]
            .iter()
            .filter_map(|k| scalars(&c[*k]))
            .map(|v| v.join(", "))
            .collect::<Vec<_>>()
            .join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    format!(" The old one said: {}.", clip(&rows.join("; "), 300))
}

fn sentence(why: &str) -> String {
    crate::workflow_ui::sentence_case(why)
}

fn slug(s: &str) -> String {
    let words: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    let slug = words.split_whitespace().collect::<Vec<_>>().join("_");
    let slug: String = slug.chars().take(30).collect();
    if slug.is_empty() {
        "value".into()
    } else {
        slug
    }
}

/// Reads one definition, bare or as the old system's API answers it.
pub fn convert(input: &Value, here: &Here) -> Result<Moved, &'static str> {
    const NOT_ONE: &str =
        "That isn't a workflow definition. It needs name, triggers, actions and edges.";
    let def = if input["definition"].is_object() {
        &input["definition"]
    } else {
        input
    };
    let (Some(triggers), Some(actions), Some(edges)) = (
        def["triggers"].as_array(),
        def["actions"].as_array(),
        def["edges"].as_array(),
    ) else {
        return Err(NOT_ONE);
    };
    if actions.len() > MOST_STEPS || triggers.len() > 50 || edges.len() > 4 * MOST_STEPS {
        return Err("That workflow has too many steps to move in one piece. Move it in parts.");
    }
    let name = clip(def["name"].as_str().unwrap_or(""), 100);
    if name.is_empty() {
        return Err(NOT_ONE);
    }
    let mut by_id = HashMap::new();
    for (i, a) in actions.iter().enumerate() {
        let id = a["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(NOT_ONE)?;
        if by_id.insert(id, i).is_some() {
            return Err("Two steps in that file have the same id, so its lines can't be followed.");
        }
    }
    let old_id = [&input["workflowId"], &def["workflowId"]]
        .into_iter()
        .find_map(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 200)
        .map(str::to_owned);
    let mut m = Mover {
        here,
        actions: actions.iter().collect(),
        by_id,
        out: HashMap::new(),
        into: HashMap::new(),
        seen: vec![Seen::New; actions.len()],
        nodes: Map::new(),
        notes: Vec::new(),
        compare: Vec::new(),
        window: None,
        own_id: old_id.clone(),
        many_deals: None,
        hooked: triggers.iter().any(|t| t["type"] == "inbound_webhook"),
        booked: false,
        hook: Map::new(),
        saves: Vec::new(),
        blocked: Vec::new(),
    };
    let mut lines = HashSet::new();
    for e in edges {
        let branch = e["branch"].as_str().unwrap_or("");
        let (Some(from), Some(to)) = (e["from"].as_str(), e["to"].as_str()) else {
            return Err(NOT_ONE);
        };
        if !m.by_id.contains_key(from) {
            m.note("Lines", "A line in the file starts at a step that isn't in it. Compare the order of the steps with the original.");
        } else if lines.insert((from, to, branch)) {
            m.out.entry(from).or_default().push((to, branch));
            m.into.entry(to).or_default().push(from);
        }
    }

    let (reentry, stop_on_reply) = m.settings(&def["settings"]);
    let mut top = Bag::new(def);
    for key in [
        "name",
        "triggers",
        "actions",
        "edges",
        "settings",
        "source",
        "version",
        "workflowid",
        // HighWest keeps no folders; the page says so.
        "foldername",
        "folderpath",
        "createfolderifmissing",
    ] {
        top.any(&[key]);
    }
    if top
        .take(&["triggerrelation"], |v| (v == "or").then_some(()))
        .is_none()
        && top.any(&["triggerrelation"]).is_some()
        && triggers.len() > 1
    {
        m.block(
            "Triggers",
            "It started only when all its triggers fit, and here any one of them starts it",
        );
    }
    m.left("Workflow", top);

    let mut starts: Vec<Value> = Vec::new();
    for t in triggers {
        let about = label(t);
        match m.trigger(t, &about) {
            Ok(found) => {
                for t in found {
                    if !starts.contains(&t) {
                        starts.push(t);
                    }
                }
            }
            Err(why) => m.block(&format!("Trigger {about}"), &sentence(&why)),
        }
    }
    if starts.len() > MOST_TRIGGERS {
        starts.truncate(MOST_TRIGGERS);
        m.block(
            "Triggers",
            "It has more than five ways to start, and only the first five were kept",
        );
    }
    if triggers.is_empty() {
        m.note("Triggers", "The old workflow had no trigger: another workflow or a person started it. Pick what starts it here.");
    }
    m.booked = crate::engine::booking_ahead(&json!({ "triggers": starts }));

    // What nothing leads to comes first. The first of those is the workflow; the rest, and
    // whatever only a broken line would reach, stay on the page for a person to join up.
    let first = (0..actions.len())
        .find(|i| {
            actions[*i]["id"]
                .as_str()
                .is_some_and(|id| !m.into.contains_key(id))
        })
        .or((!actions.is_empty()).then_some(0));
    let mut start = first.and_then(|i| m.go(i));
    for (i, a) in actions.iter().enumerate() {
        if matches!(m.seen[i], Seen::New) {
            let head = m.go(i);
            m.notes.push(Note {
                about: label(a),
                node: head,
                text:
                    "Nothing led to this step in the file. Join it where it belongs, or remove it."
                        .into(),
                done: false,
            });
        }
    }
    for id in m.blocked.iter().rev() {
        m.nodes[id]["next"] = json!(start);
        start = Some(id.clone());
    }
    let start = start.unwrap_or_else(|| {
        let id = m.next_id();
        m.nodes.insert(id.clone(), json!({ "type": "stop" }));
        id
    });

    for t in starts.iter_mut().filter(|t| t["type"] == "webhook") {
        for (key, value) in &m.hook {
            t[key] = value.clone();
        }
        t["save"] = m
            .saves
            .iter()
            .map(|(name, path)| json!({ "name": name, "path": path }))
            .collect();
    }
    if m.hooked {
        m.note("Webhook", "This workflow gets a new address. Copy it from the trigger and put it in whatever posted to the old one, once this is on.");
    }
    if !m.compare.is_empty() {
        let mut seen = HashSet::new();
        m.compare.retain(|name| seen.insert(name.clone()));
        let names = clip(&m.compare.join(", "), 1_000);
        m.note("Compare", format!("The old system's guide doesn't describe the settings of these, so they were read by their names. Compare each with the original: {names}."));
    }
    let definition = json!({ "v": 2, "triggers": starts, "start": start, "nodes": m.nodes });
    if definition.to_string().len() > MOST_CHARS {
        return Err("That workflow is too long to move in one piece. Move it in parts.");
    }
    Ok(Moved {
        name,
        old_id,
        definition,
        reentry,
        stop_on_reply,
        notes: m.notes,
    })
}

// ---- HTML -------------------------------------------------------------------------------------

#[derive(Clone, Default, PartialEq)]
struct Look {
    bold: bool,
    italic: bool,
    /// Where a link goes, and whether it was drawn as a button.
    link: Option<(String, bool)>,
}

#[derive(Default)]
struct Page {
    only_words: bool,
    /// Inside a link that is left out, words and all.
    skip: bool,
    out: String,
    runs: Vec<(String, Look)>,
    look: Look,
    heading: bool,
    item: bool,
    /// How many line breaks belong before the next block.
    gap: usize,
    was_item: bool,
    designed: bool,
    lost: Vec<&'static str>,
}

impl Page {
    fn lose(&mut self, what: &'static str) {
        if !self.lost.contains(&what) {
            self.lost.push(what);
        }
    }

    fn put(&mut self, text: &str) {
        if self.skip {
            return;
        }
        for c in text.chars() {
            let space = c.is_whitespace();
            let ends = self.runs.last().is_none_or(|r| r.0.ends_with([' ', '\n']));
            if space && ends {
                continue;
            }
            let c = if space { ' ' } else { c };
            match self.runs.last_mut() {
                Some((words, look)) if *look == self.look => words.push(c),
                _ => self.runs.push((c.into(), self.look.clone())),
            }
        }
    }

    fn line_out(&mut self, line: &str, item: bool) {
        if !self.out.is_empty() {
            let gap = if item && self.was_item {
                1
            } else {
                self.gap.clamp(1, 2)
            };
            self.out.push_str(&"\n".repeat(gap));
        }
        self.out.push_str(line.trim_end());
        (self.gap, self.was_item) = (0, item);
    }

    /// Ends a block: what was gathered becomes a line, with `gap` breaks before the next.
    fn end(&mut self, gap: usize) {
        let mut runs = std::mem::take(&mut self.runs);
        while let Some(last) = runs.last_mut() {
            last.0.truncate(last.0.trim_end().len());
            if !last.0.is_empty() {
                break;
            }
            runs.pop();
        }
        if !runs.is_empty() {
            let line = match &runs[..] {
                [
                    (
                        words,
                        Look {
                            link: Some((to, true)),
                            ..
                        },
                    ),
                ] if !self.only_words => {
                    self.designed = true;
                    format!("[Button: {}]({to})", bracketless(words))
                }
                _ => {
                    let mut line = String::new();
                    for (words, look) in &runs {
                        line.push_str(&self.marked(words, look));
                    }
                    line
                }
            };
            let line = if self.heading || self.item {
                self.designed = true;
                let mark = match (self.heading, self.only_words) {
                    (true, true) => "",
                    (true, false) => "# ",
                    _ => "- ",
                };
                format!("{mark}{}", line.replace('\n', " "))
            } else {
                line
            };
            self.line_out(&line, self.item && !self.heading);
        }
        self.gap = self.gap.max(gap);
    }

    fn marked(&mut self, words: &str, look: &Look) -> String {
        if self.only_words {
            return match &look.link {
                Some((to, _)) => format!("{} ({to}) ", words.trim_end()),
                None => words.to_owned(),
            };
        }
        // A mark touches its words, so the spaces go outside.
        let inner = words.trim();
        if inner.is_empty() || *look == Look::default() {
            if words.contains(['*', '[']) {
                self.lose("a * or [ in its words may read as formatting");
            }
            return words.to_owned();
        }
        self.designed = true;
        let start = words.len() - words.trim_start().len();
        let (before, after) = (&words[..start], &words[start + inner.len()..]);
        let mut out = match &look.link {
            Some((to, _)) => format!("[{}]({to})", bracketless(inner)),
            None => inner.replace('\n', " "),
        };
        if look.italic {
            out = format!("*{out}*");
        }
        if look.bold {
            out = format!("**{out}**");
        }
        format!("{before}{out}{after}")
    }
}

/// The words of a link, which can't hold brackets or breaks of their own.
fn bracketless(s: &str) -> String {
    s.trim()
        .replace('[', "(")
        .replace(']', ")")
        .replace('\n', " ")
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "hellip" => '…',
        "bull" => '•',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "euro" => '€',
        "pound" => '£',
        "zwnj" | "zwj" | "shy" => '\u{200b}',
        _ => {
            let n = name.strip_prefix('#')?;
            let n = match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(n).filter(|c| !c.is_control())?
        }
    })
}

fn decoded(s: &str) -> String {
    let (mut out, mut rest) = (String::new(), s);
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        match rest.split_once(';').filter(|(n, _)| n.len() <= 8) {
            Some((name, tail)) if entity(name).is_some() => {
                out.extend(entity(name).filter(|c| *c != '\u{200b}'));
                rest = tail;
            }
            _ => out.push('&'),
        }
    }
    out + rest
}

/// A tag's name in small letters, whether it closes, and its attributes.
fn tag(s: &str) -> (String, bool, HashMap<String, String>) {
    let (close, s) = match s.strip_prefix('/') {
        Some(s) => (true, s),
        None => (false, s),
    };
    let end = s
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(s.len());
    let (name, mut rest) = (
        s[..end].to_lowercase(),
        s[end..].trim_start_matches('/').trim(),
    );
    let mut attrs = HashMap::new();
    while let Some(at) = rest.find(|c: char| c.is_whitespace() || c == '=') {
        let key = rest[..at].to_lowercase();
        rest = rest[at..].trim_start();
        let Some(value) = rest.strip_prefix('=').map(str::trim_start) else {
            continue;
        };
        let (value, tail) = match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split_once(q).unwrap_or((&value[1..], "")),
            _ => value.split_once(char::is_whitespace).unwrap_or((value, "")),
        };
        attrs.entry(key).or_insert_with(|| decoded(value));
        rest = tail.trim_start();
    }
    (name, close, attrs)
}

/// Where a tag that starts at `<` ends, past any `>` in its quotes. It looks no further than the
/// next `<`, so a file made of broken tags is still read in one pass.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    let own = s[1..].find('<').map_or(s, |i| &s[..=i]);
    own.char_indices()
        .skip(1)
        .find_map(|(i, c)| match (quote, c) {
            (None, '>') => Some(i),
            (None, '"' | '\'') => {
                quote = Some(c);
                None
            }
            (Some(q), c) if q == c => {
                quote = None;
                None
            }
            _ => None,
        })
}

/// An email's HTML as the marks of a designed email: the words, whether they need a designed
/// email at all, and what of the look was lost. Text that isn't HTML comes back as it was.
/// `only_words` is for a message that can't be designed: a link's address follows its words.
fn marks(html: &str, only_words: bool) -> (String, bool, Vec<&'static str>) {
    const COLOURS: &str =
        "colours, fonts and columns are gone, and the look comes from Settings, Email";
    let begins = |s: &str| {
        s[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!')
            && tag_end(s).is_some()
    };
    if !html.match_indices('<').any(|(i, _)| begins(&html[i..])) {
        return (html.to_owned(), false, Vec::new());
    }
    let (mut page, mut rest) = (
        Page {
            only_words,
            ..Page::default()
        },
        html,
    );
    while !rest.is_empty() {
        let at = rest.find('<').unwrap_or(rest.len());
        page.put(&decoded(&rest[..at]));
        rest = &rest[at..];
        if rest.is_empty() {
            break;
        }
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |c| c.1);
            continue;
        }
        if !begins(rest) {
            page.put("<");
            rest = &rest[1..];
            continue;
        }
        let end = tag_end(rest).unwrap_or(rest.len() - 1);
        let (name, close, attrs) = tag(&rest[1..end]);
        rest = &rest[end + 1..];
        let style = attrs.get("style").map_or("", String::as_str).to_lowercase();
        if !style.is_empty() {
            page.lose(COLOURS);
        }
        match name.as_str() {
            "style" | "script" | "head" | "title" | "template" if !close => {
                if name != "title" && name != "head" {
                    page.lose(COLOURS);
                }
                // To its own end tag: what is inside is not words.
                let shut = rest.match_indices("</").find(|(i, _)| {
                    let inner = rest.as_bytes().get(i + 2..i + 2 + name.len());
                    inner.is_some_and(|n| n.eq_ignore_ascii_case(name.as_bytes()))
                });
                rest = shut.map_or("", |(i, _)| &rest[i..]);
            }
            "b" | "strong" => page.look.bold = !close,
            "i" | "em" => page.look.italic = !close,
            "br" => match page.runs.last_mut() {
                Some((words, _)) => {
                    words.truncate(words.trim_end_matches(' ').len());
                    words.push('\n');
                }
                None => page.gap = 2,
            },
            "a" if close => (page.look.link, page.skip) = (None, false),
            "a" => {
                let to = attrs.get("href").map_or("", |h| h.trim()).to_owned();
                let low = to.to_lowercase();
                if to.contains("unsubscribe") {
                    page.skip = true;
                    page.lose("its own unsubscribe link was left out, because HighWest adds one to every email");
                } else if ["https://", "http://", "www.", "{{"]
                    .iter()
                    .any(|p| low.starts_with(p))
                {
                    let to = to
                        .replace(char::is_whitespace, "")
                        .replace('(', "%28")
                        .replace(')', "%29");
                    let class = attrs.get("class").map_or("", String::as_str);
                    let button = style.contains("background")
                        || class.contains("btn")
                        || class.contains("button");
                    page.look.link = Some((to, button));
                } else if !to.is_empty() {
                    page.lose("a link that isn't to a web page is only words now");
                }
            }
            "img" => {
                let link = page.look.link.take();
                page.end(1);
                let src = attrs.get("src").map_or("", |s| s.trim());
                let alt = bracketless(attrs.get("alt").map_or("", String::as_str));
                if !only_words && src.starts_with("https://") && !src.contains(['{', '(', ')', ' '])
                {
                    page.designed = true;
                    page.line_out(&format!("![{alt}]({src})"), false);
                    page.gap = 1;
                    if link.is_some() {
                        page.lose("a picture that was a link is only a picture now");
                    }
                } else {
                    page.lose("a picture without an https address was left out");
                }
                page.look.link = link;
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                page.end(2);
                page.heading = !close;
            }
            "li" => {
                page.end(1);
                page.item = !close;
            }
            "ul" | "ol" => {
                if name == "ol" {
                    page.lose("a numbered list has dots now");
                }
                page.end(2);
            }
            "p" | "table" | "blockquote" | "hr" => {
                if name == "table" {
                    page.lose(COLOURS);
                }
                // A list's own words are often in a paragraph.
                page.end(if page.item { 1 } else { 2 });
            }
            "div" | "tr" | "td" | "th" | "section" | "center" | "body" | "header" | "footer" => {
                page.end(1);
            }
            "html" | "span" | "font" | "tbody" | "thead" | "u" | "small" | "head" | "meta"
            | "link" | "title" | "style" | "script" | "!doctype" | "template" => {}
            _ => page
                .lose("some parts of its HTML have no match here, and only their words were kept"),
        }
    }
    page.end(0);
    let (body, designed, lost) = (page.out, page.designed, page.lost);
    (body, designed, lost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_becomes_marks_and_never_shows_as_code() {
        for (html, want, designed) in [
            ("Hi <3 you", "Hi <3 you", false),
            ("<p>One</p><p>Two<br>three</p>", "One\n\nTwo\nthree", false),
            (
                "<div>a &amp; b &#8212; c</div><div>d</div>",
                "a & b \u{2014} c\nd",
                false,
            ),
            ("<p>so<b> very </b>big</p>", "so **very** big", true),
            ("<p><b><i>x</i></b></p>", "***x***", true),
            (
                "<p>See <a href='https://a.example/x?y=(1)'>the [menu]</a>.</p>",
                "See [the (menu)](https://a.example/x?y=%281%29).",
                true,
            ),
            (
                "<h1>Hi</h1><ul><li><p>a</p></li><li>b</li></ul>c",
                "# Hi\n\n- a\n- b\n\nc",
                true,
            ),
            (
                "<head><title>t</title></head><STYLE>p > a {}</STYLE ><script>if (a<b) x()</script><!-- <p>no</p> -->yes<img src=\"https://i.example/a.png\" alt=\"A > B\">",
                "yes\n![A > B](https://i.example/a.png)",
                true,
            ),
            ("<p>Call <a href=\"tel:1\">us</a></p>", "Call us", false),
            (
                "<p>Bye</p><p><a href=\"https://x.example/unsubscribe\">Stop</a></p>",
                "Bye",
                false,
            ),
        ] {
            let (body, is, _) = marks(html, false);
            assert_eq!((body.as_str(), is), (want, designed), "{html}");
        }
        assert_eq!(
            marks(
                "<h1>A</h1><b>b</b> <a href=\"https://x.example\">c</a>",
                true
            )
            .0,
            "A\n\nb c (https://x.example)"
        );
        // Broken and huge, it still ends, and soon.
        for piece in ["<a \"", "<style>", "</", "<!--", "&#x;", "<é>"] {
            marks(&piece.repeat(200_000), false);
        }
    }

    #[test]
    fn a_window_becomes_a_wait_with_the_right_days() {
        let window = |days: Value| json!({ "condition": "wait", "start": "9:00", "end": "17:30", "days": days });
        assert_eq!(
            window_wait(&window(json!([0, "6"]))).unwrap(),
            json!({ "type": "wait", "until": "09:00", "windowEnd": "17:30", "days": ["sat", "sun"] })
        );
        assert!(window_wait(&window(json!([]))).unwrap()["days"].is_null());
        assert!(window_wait(&window(json!([7]))).is_err());
        assert!(
            window_wait(&json!({ "condition": "exact", "start": "09:00" })).unwrap()["windowEnd"]
                .is_null()
        );
    }
}
