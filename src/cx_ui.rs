//! Settings, then Cx Agent: the OpenRouter key, whether it drafts, what it may
//! help with and what it knows. Admins change it; members and viewers read it.

use crate::auth::{Person, Role};
use crate::calendar::{self, BookingType};
use crate::cx::{self, Entry, Settings};
use crate::email::{self, Secret};
use crate::email_ui::{ALERT, Typed, admin_only, key_ok, problem_notice};
use crate::openrouter::ModelError;
use crate::web::{bare, clean, clean_note, icon, not_found, oops, shell, theme_of};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;
type F = Form<HashMap<String, String>>;
type Q = Query<HashMap<String, String>>;

const HERE: &str = "/settings/cx";
const NOT_HERE: &str = "Cx Agent isn't available yet.";
const PRIVACY: &str = "Messages in a conversation are sent to your AI provider to write replies. HighWest asks OpenRouter for providers that don't train on them or routinely store them. Some may still keep them to check for abuse; your OpenRouter privacy settings can rule those out.";
const ENGLISH_ONLY: &str = "Cx Agent's own word checks read English, so in other languages read drafts yourself. Auto-reply there relies on the second check by your AI provider.";
/// What the owner agrees to before the first reply goes with nobody reading it.
const AUTO_ASKS: &str = "With auto-reply on, an AI writes and sends some replies to your customers with nobody reading them first. It only answers people who wrote to you, only from what you put in Knowledge, and hands off when unsure. It can still be wrong: it may misread a question or phrase something badly, and a sent message cannot be taken back. You pay your AI provider for every answer. You are responsible for what it says in your business's name.";
const AUTO_TELLS: &str = "When it hands one to you, it tells them someone will reply soon.";
const NOT_YET: &str = "To turn on Auto-reply: add Knowledge, save, then use Try it.";
const TRY_FIRST: &str = "To turn on Auto-reply: save, then use Try it below.";
const NO_PROVIDER: &str = "Cx Agent couldn't use this model under the privacy rule. Pick another model if this keeps happening.";
const NO_MODEL: &str = "OpenRouter has no model by that name. Check the model name.";
const KEYS_PAGE: &str = "https://openrouter.ai/settings/keys";

/// What Settings and Today say when the last request found the chosen model unusable.
pub(crate) fn model_problem(code: &str) -> Option<&'static str> {
    match code {
        "no_provider" => Some(NO_PROVIDER),
        "no_model" => Some(NO_MODEL),
        _ => None,
    }
}

/// On the contact page, where a draft that would book isn't put in a box.
pub(crate) fn booking_waits(contact: i64) -> Markup {
    html! {
        p.t-meta { "Cx Agent suggests a booking. " a href=(format!("/conversations/{contact}")) { "Read it in the conversation" } "." }
    }
}

/// What sending a draft would also do. Unticked, only the words go.
pub(crate) fn booking_choice(turn: i64, label: &str, ticked: bool) -> Markup {
    html! {
        label.choice {
            input.check type="checkbox" name="book" value=(turn) checked[ticked];
            span { (label) }
        }
    }
}

/// Rows for a message box that holds `body` without scrolling it, where the browser won't size
/// the box to its words itself.
pub(crate) fn fit(body: &str, least: usize) -> usize {
    // A narrow phone fits about 36 characters a line.
    let rows: usize = body
        .lines()
        .map(|l| l.chars().count().div_ceil(36).max(1))
        .sum();
    rows.clamp(least, 24)
}

/// The label over a draft waiting in a reply box.
pub(crate) fn suggested() -> Markup {
    html! { div.t-meta { "Suggested by " a href=(HERE) { "Cx Agent" } ". Read it before you send it." } }
}

/// Why the agent left a message to a person.
pub(crate) fn handed_off(why: &str) -> Markup {
    html! {
        div.notice.notice-accent role="status" {
            (icon(ALERT))
            div.notice-body { span.notice-title { (why) } }
        }
    }
}

/// Everything the page shows, read in one go.
struct Page {
    settings: Settings,
    key: Option<cx::Key>,
    knowledge: Vec<Entry>,
    types: Vec<BookingType>,
    /// Email and texts connected.
    channels: (bool, bool),
    /// Try it has answered since the last change.
    tried: bool,
}

impl Page {
    /// Whether Auto-reply can be picked. While it is on it stays picked.
    fn can_auto(&self) -> bool {
        self.settings.auto || self.key.is_some() && !self.knowledge.is_empty() && self.tried
    }
}

async fn load(s: &AppState) -> Result<Page, crate::db::DbError> {
    s.db.call(|c| {
        Ok(Page {
            settings: cx::settings(c)?,
            key: cx::key(c)?,
            knowledge: cx::knowledge(c)?,
            types: calendar::booking_types(c)?,
            channels: (
                email::active(c, "email")?.is_some(),
                email::active(c, "text")?.is_some(),
            ),
            tried: cx::tried(c)?,
        })
    })
    .await
}

fn framed(me: &Person, h: &HeaderMap, title: &str, last: Option<&str>, body: Markup) -> Response {
    // Only an admin has the rest of Settings to go back to.
    let mut crumbs = Vec::new();
    if me.role == Role::Admin {
        crumbs.push(("Settings", "/settings"));
    }
    crumbs.push(("Cx Agent", HERE));
    if let Some(last) = last {
        crumbs.push((last, ""));
    }
    shell(me, theme_of(h), HERE, title, &crumbs, body).into_response()
}

fn key_form(typed: &Typed, label: &str) -> Markup {
    html! {
        form.stack-sm method="post" action="/settings/cx/key" {
            div.field {
                label for="key" { "OpenRouter key" }
                // Never filled in again: a key is pasted, sealed and not shown.
                input.input.mono id="key" name="key" type="password" required autocomplete="off" spellcheck="false" maxlength="200" aria-invalid=[typed.bad("key")];
            }
            div { a href=(KEYS_PAGE) target="_blank" rel="noopener noreferrer" { "Find your key in OpenRouter" } }
            div.form-actions { button.btn.btn-primary type="submit" { (label) } }
        }
    }
}

fn model_card(p: &Page, admin: bool, typed: &Typed) -> Markup {
    html! {
        section.card.section {
            div.section-head { h2.t-section { "Connection" } }
            @if typed.bad("key").is_some() { (problem_notice(typed)) }
            @match &p.key {
                None => {
                    @if admin { (key_form(typed, "Connect")) } @else { div { "Not connected." } }
                }
                Some(k) => {
                    @if k.attention {
                        div.notice.notice-danger role="status" {
                            (icon(ALERT))
                            div.notice-body { span.notice-title { "Needs attention. Paste the key again." } }
                        }
                    } @else if admin {
                        div { "Connected. OpenRouter key ending " span.mono { (k.last4) } "." }
                    } @else {
                        div { "Connected." }
                    }
                    @if let Some(words) = k.error.as_deref().and_then(model_problem) {
                        div.notice.notice-danger role="status" {
                            (icon(ALERT))
                            div.notice-body { span.notice-title { (words) } }
                        }
                    } @else if let Some(code) = &k.error {
                        div.t-meta { "Last problem: " (cx::trouble(code)) "." }
                    }
                    @if admin {
                        @if k.attention {
                            (key_form(typed, "Replace key"))
                        } @else {
                            details.reveal open[typed.bad("key").is_some()] {
                                summary.btn { "Replace key" }
                                (key_form(typed, "Replace key"))
                            }
                        }
                        div { a.btn.btn-danger href="/settings/cx/key/remove" { "Remove key" } }
                    }
                }
            }
        }
    }
}

/// The Booking switch and the types it may offer.
fn booking_fields(p: &Page, typed: &Typed, ticked: impl Fn(&str, bool) -> bool) -> Markup {
    let s = &p.settings;
    html! {
        label.choice {
            input.check type="checkbox" name="booking" value="yes" checked[ticked("booking", s.booking)] disabled[p.types.is_empty()] aria-invalid=[typed.bad("booking")];
            span { "Booking" }
        }
        @if p.types.is_empty() {
            span.t-meta { "Add a " a href="/calendar/types" { "booking type" } " first." }
        } @else {
            // The style sheet shows these only while Booking is ticked.
            div.booking-types {
                @for t in &p.types {
                    @let name = format!("type_{}", t.id);
                    label.choice {
                        // The only type is ticked already, so ticking Booking is enough.
                        @let only = !s.booking && p.types.len() == 1;
                        input.check type="checkbox" name=(name) value="yes" checked[ticked(&name, only || s.booking_types.contains(&t.id))];
                        span { (t.fields.name) @if !t.fields.enabled { span.t-meta { " Off." } } }
                    }
                }
                span.t-meta { "Offers free times from the ticked types; their names and those times go to your AI provider. Auto-reply may send the times, but only a person's Send or your booking page books one." }
            }
        }
    }
}

/// The settings form. `typed` is what a refused save held; without it, what is saved shows.
fn settings_form(p: &Page, admin: bool, typed: &Typed) -> Markup {
    let s = &p.settings;
    let posted = typed.fields.filter(|f| f.contains_key("mode"));
    let value = |name: &str, saved: &str| {
        posted
            .and_then(|f| f.get(name))
            .map_or_else(|| saved.to_owned(), String::clone)
    };
    let ticked = |name: &str, saved: bool| posted.map_or(saved, |f| f.contains_key(name));
    let connected = p.key.is_some();
    let saved = match (s.on, s.auto) {
        (false, _) => "off",
        (true, false) => "suggest",
        (true, true) => "auto",
    };
    let picked = posted
        .and_then(|f| f.get("mode"))
        .map(String::as_str)
        .filter(|m| *m != "auto" || p.can_auto())
        .unwrap_or(saved);
    let channel = |name: &str, label: &str, there: bool, saved: bool| {
        html! {
            label.choice {
                input.check type="checkbox" name=(name) value="yes" checked[there && ticked(name, saved)] disabled[!there];
                span { (label) @if !there { span.t-meta { " Not connected." } } }
            }
        }
    };
    let fields = html! {
        div.field {
            span.field-label id="mode-label" { "Mode" }
            div {
                div.seg role="radiogroup" aria-labelledby="mode-label" {
                    label { input type="radio" name="mode" value="off" checked[picked == "off"]; span { "Off" } }
                    label { input type="radio" name="mode" value="suggest" checked[picked == "suggest"] disabled[!connected]; span { "Suggest" } }
                    label { input type="radio" name="mode" value="auto" checked[picked == "auto"] disabled[!p.can_auto()]; span { "Auto-reply" } }
                }
            }
            span.t-meta {
                @if connected { "Suggest writes a draft in the reply box. A person reads it and sends it. Auto-reply sends some by itself, to people someone here has written to before; anything it isn't sure of stays a draft." }
                @else { "Connect a key first." }
            }
            @if connected && !p.can_auto() {
                span.t-meta { @if p.knowledge.is_empty() { (NOT_YET) } @else { (TRY_FIRST) } }
            }
        }
        @if s.model != cx::DEFAULT_MODEL || typed.bad("model").is_some() || p.key.as_ref().is_some_and(|k| k.error.as_deref().and_then(model_problem).is_some()) {
            div.field {
                label for="model" { "Model name" }
                input.input.mono id="model" name="model" type="text" autocomplete="off" spellcheck="false" maxlength="100" value=(value("model", &s.model)) aria-invalid=[typed.bad("model")];
                span.t-meta { "As OpenRouter writes it. The usual one is " (cx::DEFAULT_MODEL) "." }
            }
        } @else {
            input type="hidden" name="model" value=(s.model);
        }
        fieldset.field {
            legend.field-label { "Can help with" }
            label.choice {
                input.check type="checkbox" name="questions" value="yes" checked[ticked("questions", s.questions)];
                span { "Questions" }
            }
            label.choice {
                input.check type="checkbox" name="sales" value="yes" checked[ticked("sales", s.sales)];
                span { "Sales questions" }
            }
            (booking_fields(p, typed, ticked))
        }
        div.field {
            label for="about" { "About the business" }
            textarea.textarea id="about" name="about" rows="4" maxlength=(cx::ABOUT_MAX) placeholder="Who you are, your hours, the area you serve" aria-invalid=[typed.bad("about")] { (value("about", &s.about)) }
        }
        div.field {
            label for="never" { "Never discuss" }
            textarea.textarea id="never" name="never" rows="3" aria-invalid=[typed.bad("never")] { (value("never", &s.never)) }
            span.t-meta { "One topic a line. A message that mentions one comes to you." }
        }
        fieldset.field {
            legend.field-label { "Channels" }
            (channel("email", "Email", p.channels.0, s.email))
            (channel("texts", "Texts", p.channels.1, s.texts))
        }
        div.field {
            label for="daily" { "Daily limit" }
            input.input id="daily" name="daily" type="number" min="1" max=(cx::MAX_DAILY) value=(value("daily", &s.daily_limit.to_string())) aria-invalid=[typed.bad("daily")];
            span.t-meta { "The most times a day your AI provider is asked: drafts, auto-reply's second check and Try it. It limits requests, not what you spend." }
        }
        div.field {
            label for="quiet" { "Days to stay quiet after a person replies" }
            input.input id="quiet" name="quiet" type="number" min="1" max=(cx::MAX_QUIET_DAYS) value=(value("quiet", &s.quiet_days.to_string())) aria-invalid=[typed.bad("quiet")];
            span.t-meta { "One it hands to you also waits until you reply or press Done." }
        }
    };
    html! {
        section.card.section {
            div.section-head { h2.t-section { "How it helps" } }
            @if typed.bad("key").is_none() { (problem_notice(typed)) }
            @if admin {
                form.stack method="post" action=(HERE) {
                    (fields)
                    div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
                }
            } @else {
                fieldset.stack disabled { (fields) }
            }
        }
    }
}

/// What was typed into Try it and what came of it.
type Trial<'a> = (&'a str, Option<&'a cx::Tried>);

fn try_card((message, tried): Trial) -> Markup {
    html! {
        section.card.section id="try" {
            div.section-head { h2.t-section { "Try it" } }
            // Not through hw.js, which would drop the place on the page the answer is at.
            form.stack-sm method="post" action="/settings/cx/try#try" data-native="" {
                div.field {
                    label for="message" { "A customer's message" }
                    textarea.textarea id="message" name="message" rows="3" required maxlength=(cx::INBOUND_MAX) { (message) }
                    span.t-meta { "Shows what Cx Agent would draft from what is saved. Nothing is sent, booked or kept. " (cx::TRY_DAILY) " asks a day, counted in the daily limit." }
                }
                div.form-actions { button.btn type="submit" { "Ask" } }
            }
            @match tried {
                None => {}
                Some(cx::Tried::Draft(text, from)) => {
                    div.stack-sm role="status" {
                        div.t-meta { "Cx Agent would draft:" }
                        div.note-body { (text) }
                        @if !from.is_empty() { div.t-meta { "From Knowledge: " (from.join(", ")) "." } }
                    }
                }
                Some(cx::Tried::HandOff(why)) => (handed_off(&format!("Cx Agent would hand this to you: {}.", cx::why(why)))),
                Some(cx::Tried::Trouble(code)) => (handed_off(&format!("Cx Agent couldn't answer: {}.", cx::trouble(code)))),
                Some(cx::Tried::NoKey) => (handed_off("Connect a key first.")),
            }
        }
    }
}

pub(crate) fn thousands(n: usize) -> String {
    match n {
        0..1_000 => n.to_string(),
        _ => format!("{},{:03}", n / 1_000, n % 1_000),
    }
}

fn knowledge_card(p: &Page, admin: bool) -> Markup {
    let used: usize = p.knowledge.iter().map(Entry::chars).sum();
    html! {
        section.card.section id="knowledge" {
            div.section-head {
                h2.t-section { "Knowledge" }
                span.t-meta { (thousands(used)) " of 40,000 characters" }
            }
            @if p.knowledge.is_empty() {
                div.tertiary { "Nothing yet. Cx Agent only answers from what is written here." }
            }
            @for e in &p.knowledge {
                @if admin {
                    div.switch-row {
                        div.row-main {
                            span.row-title { span { (e.title) } }
                            span.row-sub { (if e.qa { "Question" } else { "Text" }) ", " (e.chars()) " characters" }
                        }
                        div.row-end {
                            a.btn.btn-sm href=(format!("/settings/cx/knowledge/{}", e.id)) aria-label=(format!("Edit {}", e.title)) { "Edit" }
                            a.btn.btn-sm.btn-danger href=(format!("/settings/cx/knowledge/{}/remove", e.id)) aria-label=(format!("Remove {}", e.title)) { "Remove" }
                        }
                    }
                } @else {
                    details.original {
                        summary { (e.title) }
                        div.note-body { (e.body) }
                    }
                }
            }
            @if admin {
                div.form-actions {
                    a.btn href="/settings/cx/knowledge/new?kind=text" { "Add text" }
                    a.btn href="/settings/cx/knowledge/new?kind=qa" { "Add question" }
                }
            }
        }
    }
}

async fn render(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    typed: Typed<'_>,
    status: StatusCode,
    saved: bool,
    trial: Trial<'_>,
) -> Response {
    let Ok(p) = load(s).await else {
        return oops();
    };
    let admin = me.role == Role::Admin;
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { @if admin { "Settings" } @else { "Cx Agent" } } }
            @if admin { (crate::forms_ui::settings_tabs("cx")) }
            @else { p.t-meta { "Only an admin can change these." } }
            @if saved { p.notice role="status" { "Saved." } }
            @if s.seal.is_none() {
                (crate::email_ui::needs_secret(NOT_HERE, admin))
            } @else {
                (model_card(&p, admin, &typed))
                (settings_form(&p, admin, &typed))
                (knowledge_card(&p, admin))
                @if admin && p.key.as_ref().is_some_and(|k| !k.attention) { (try_card(trial)) }
                p.t-meta { (PRIVACY) }
            }
        }
    };
    let title = "Cx Agent";
    (status, framed(me, h, title, None, body)).into_response()
}

pub async fn page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Q,
) -> Response {
    let saved = q.contains_key("saved");
    let typed = Typed::default();
    render(&s, &me, &h, typed, StatusCode::OK, saved, ("", None)).await
}

async fn refused(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    f: &HashMap<String, String>,
    problem: (&'static str, &'static str),
    status: StatusCode,
) -> Response {
    let typed = Typed {
        problem: Some(problem),
        fields: Some(f),
    };
    render(s, me, h, typed, status, false, ("", None)).await
}

/// The settings as posted, or the first thing wrong with them.
fn read(f: &HashMap<String, String>) -> Result<Settings, (&'static str, &'static str)> {
    let get = |name: &str| f.get(name).map_or("", String::as_str);
    let model = match get("model").trim() {
        "" => cx::DEFAULT_MODEL,
        m => m,
    };
    if !cx::model_ok(model) {
        return Err((
            "model",
            "Write the model as OpenRouter does, like anthropic/claude-haiku-5.5.",
        ));
    }
    let about = clean_note(get("about"));
    if about.chars().count() > cx::ABOUT_MAX {
        return Err(("about", "Keep About the business under 1,000 characters."));
    }
    let topics: Vec<String> = clean_note(get("never"))
        .lines()
        .map(clean)
        .filter(|l| !l.is_empty())
        .collect();
    if topics.len() > cx::NEVER_LINES || topics.iter().any(|l| l.chars().count() > cx::NEVER_LINE) {
        return Err((
            "never",
            "Never discuss holds 20 lines of up to 80 characters.",
        ));
    }
    let number = |name: &str, most: i64| {
        get(name)
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|n| (1..=most).contains(n))
    };
    let Some(daily_limit) = number("daily", cx::MAX_DAILY) else {
        return Err(("daily", "Use a number from 1 to 2,000."));
    };
    let Some(quiet_days) = number("quiet", cx::MAX_QUIET_DAYS) else {
        return Err(("quiet", "Use a number of days from 1 to 30."));
    };
    let booking_types: Vec<i64> = f
        .keys()
        .filter_map(|k| k.strip_prefix("type_")?.parse().ok())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if f.contains_key("booking") && booking_types.is_empty() {
        return Err(("booking", "Tick at least one booking type."));
    }
    Ok(Settings {
        on: matches!(get("mode"), "suggest" | "auto"),
        auto: get("mode") == "auto",
        questions: f.contains_key("questions"),
        sales: f.contains_key("sales"),
        booking: f.contains_key("booking"),
        booking_types,
        email: f.contains_key("email"),
        texts: f.contains_key("texts"),
        model: model.to_owned(),
        about,
        never: topics.join("\n"),
        daily_limit,
        quiet_days,
    })
}

pub async fn save(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): F,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    if s.seal.is_none() {
        return bare(StatusCode::CONFLICT, NOT_HERE);
    }
    let actor = format!("person:{}", me.email);
    let settings = match read(&f) {
        Ok(v) => v,
        Err(p) => {
            let mode = f.get("mode").cloned().unwrap_or_default();
            if matches!(mode.as_str(), "off" | "suggest") {
                let off =
                    s.db.call(move |c| cx::stop_auto(c, &mode, &actor, now_ms()))
                        .await;
                if off.is_err() {
                    return oops();
                }
            }
            return refused(&s, &me, &h, &f, p, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    let confirmed = f.get("confirm").is_some_and(|v| v == "yes");
    let saved =
        s.db.call(move |c| {
            let mut v = settings;
            let connected = cx::key(c)?.is_some();
            if v.on && !connected {
                return Ok(Save::Refused("Connect a key first."));
            }
            // A channel with nothing connected can't be ticked.
            v.email &= email::active(c, "email")?.is_some();
            v.texts &= email::active(c, "text")?.is_some();
            // Only types that exist.
            let types = calendar::booking_types(c)?;
            v.booking_types
                .retain(|id| types.iter().any(|t| t.id == *id));
            v.booking &= !v.booking_types.is_empty();
            let before = cx::settings(c)?;
            if v.auto && !before.auto {
                // Only over exactly what was saved and tried.
                let known = !cx::knowledge(c)?.is_empty();
                if !known || !cx::tried(c)? || !cx::same_but_mode(&v, &before) {
                    return Ok(Save::Refused(if known { TRY_FIRST } else { NOT_YET }));
                }
                if !confirmed {
                    return Ok(Save::Ask);
                }
            }
            cx::save_settings(c, &v, &actor, now_ms())?;
            Ok(Save::Done)
        })
        .await;
    match saved {
        Ok(Save::Done) => Redirect::to("/settings/cx?saved=1").into_response(),
        Ok(Save::Ask) => confirm_auto(&me, &h, &f),
        Ok(Save::Refused(why)) => {
            let p = ("mode", why);
            refused(&s, &me, &h, &f, p, StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(_) => oops(),
    }
}

enum Save {
    Done,
    /// Auto-reply is asked for: say what it means first.
    Ask,
    Refused(&'static str),
}

/// Holds what was posted while the owner reads what auto-reply does.
fn confirm_auto(me: &Person, h: &HeaderMap, f: &HashMap<String, String>) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Turn on auto-reply" } }
            form.stack method="post" action=(HERE) {
                p { (AUTO_ASKS) }
                p { (AUTO_TELLS) }
                p { (ENGLISH_ONLY) }
                @for (name, value) in f.iter().filter(|(name, _)| *name != "confirm") {
                    input type="hidden" name=(name) value=(value);
                }
                input type="hidden" name="confirm" value="yes";
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Turn on auto-reply" }
                    a.btn href=(HERE) { "Cancel" }
                }
            }
        }
    };
    framed(me, h, "Turn on auto-reply", Some("Auto-reply"), body)
}

/// Checks a pasted key with OpenRouter, which costs nothing, and seals it.
pub async fn connect(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): F,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Some(seal) = s.seal.clone() else {
        return bare(StatusCode::CONFLICT, NOT_HERE);
    };
    // Nothing of what was posted is shown again.
    let none = HashMap::new();
    let key = f.get("key").map_or("", |k| k.trim()).to_owned();
    let unfit = StatusCode::UNPROCESSABLE_ENTITY;
    let wrong = ("key", "That key didn't work.");
    if !key_ok(&key) || key.len() < 8 {
        return refused(&s, &me, &h, &none, wrong, unfit).await;
    }
    let (chat, secret) = (s.cx.chat.clone(), Secret(key.clone()));
    let checked = tokio::task::spawn_blocking(move || chat.check(&secret)).await;
    let problem = match checked {
        Ok(Ok(())) => None,
        Ok(Err(ModelError::BadKey)) => Some(wrong),
        _ => Some(("key", "OpenRouter couldn't be reached. Try again.")),
    };
    if let Some(problem) = problem {
        return refused(&s, &me, &h, &none, problem, unfit).await;
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| cx::store_key(c, &seal, &key, &actor, now_ms()))
        .await
    {
        Ok(()) => Redirect::to(HERE).into_response(),
        Err(_) => oops(),
    }
}

/// What Cx Agent would draft for a message typed here. Asks the provider, sends nothing.
pub async fn try_it(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): F,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    if s.seal.is_none() {
        return bare(StatusCode::CONFLICT, NOT_HERE);
    }
    let message = clean_note(f.get("message").map_or("", String::as_str));
    let Ok(tried) = cx::try_it(&s, message.clone(), now_ms()).await else {
        return oops();
    };
    let typed = Typed::default();
    render(
        &s,
        &me,
        &h,
        typed,
        StatusCode::OK,
        false,
        (&message, Some(&tried)),
    )
    .await
}

/// Test copy only: asks Telnyx for the few things the automatic test caller needs.
pub async fn robot(State(s): S, Extension(me): Extension<Person>, Form(f): F) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    let (method, path, body) = (get("method"), get("path"), get("body"));
    if let Some(attributes) = f.get("relay").cloned() {
        let saved =
            s.db.call(move |c| crate::db::set_setting(c, "test_relay", &attributes))
                .await;
        return format!("{:?}", saved.is_ok()).into_response();
    }
    if let Some(phone) = f.get("phone").cloned() {
        let saved =
            s.db.call(move |c| crate::db::set_setting(c, "test_phone", &phone))
                .await;
        return format!("{:?}", saved.is_ok()).into_response();
    }
    let allowed = [
        "/v2/whoami",
        "/v2/texml/Accounts/",
        "/v2/texml_applications",
        "/v2/outbound_voice_profiles",
        "/v2/recordings",
        "/v2/call_events",
        "/v2/balance",
        "/v2/credential_connections",
        "/v2/telephony_credentials",
    ];
    if !allowed.iter().any(|a| path.starts_with(a)) || path.contains("..") {
        return bare(StatusCode::FORBIDDEN, "Not one of those.");
    }
    let seal = s.seal.clone();
    let key =
        s.db.call(move |c| {
            let id: i64 = c.query_row(
                "SELECT id FROM connections WHERE provider = 'telnyx'",
                [],
                |r| r.get(0),
            )?;
            let sealed: Vec<u8> = c.query_row(
                "SELECT secret_sealed FROM connections WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            Ok(seal
                .and_then(|k| k.unseal(id, &sealed))
                .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p).ok())
                .and_then(|v| v["apiKey"].as_str().map(str::to_owned)))
        })
        .await;
    let Ok(Some(key)) = key else { return oops() };
    let out = tokio::task::spawn_blocking(move || {
        let req = crate::email::agent()
            .request(&method, &format!("https://api.telnyx.com{path}"))
            .set("Authorization", &format!("Bearer {key}"));
        let res = if body.is_empty() {
            req.call()
        } else {
            req.set("Content-Type", "application/json")
                .send_string(&body)
        };
        match res {
            Ok(r) | Err(ureq::Error::Status(_, r)) => {
                format!("{} {}", r.status(), r.into_string().unwrap_or_default())
            }
            Err(e) => format!("no answer: {}", e.kind()),
        }
    })
    .await;
    out.unwrap_or_default().into_response()
}

/// Test copy only.
pub async fn bench(
    State(s): S,
    Extension(me): Extension<Person>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let seal = s.seal.clone();
    let Ok(Some((key, _))) = s.db.call(move |c| cx::open_key(c, seal.as_ref())).await else {
        return oops();
    };
    let out = tokio::task::spawn_blocking(move || {
        let model = q.get("model").map_or(cx::DEFAULT_MODEL, String::as_str);
        let extra = q
            .get("extra")
            .and_then(|e| serde_json::from_str(e).ok())
            .unwrap_or_default();
        (0..3)
            .map(|_| crate::openrouter::bench(&key, model, &extra))
            .collect::<String>()
    })
    .await;
    out.unwrap_or_default().into_response()
}

/// A page that asks before something typed or pasted is thrown away.
fn confirm(me: &Person, h: &HeaderMap, title: &str, what: &str, action: &str) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            form.stack method="post" action=(action) {
                p { (what) }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { (title) }
                    a.btn href=(HERE) { "Cancel" }
                }
            }
        }
    };
    framed(me, h, title, Some("Remove"), body)
}

pub async fn remove_key_page(Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    confirm(
        &me,
        &h,
        "Remove key",
        "HighWest forgets the OpenRouter key and turns Cx Agent off. Your settings and knowledge are kept.",
        "/settings/cx/key/remove",
    )
}

pub async fn remove_key(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| cx::remove_key(c, &actor, now_ms()))
        .await
    {
        Ok(()) => Redirect::to(HERE).into_response(),
        Err(_) => oops(),
    }
}

fn entry_page(me: &Person, h: &HeaderMap, e: &Entry, typed: &Typed) -> Response {
    let (title, label, body_label) = match (e.id, e.qa) {
        (0, false) => ("Add text", "Title", "Text"),
        (0, true) => ("Add question", "Question", "Answer"),
        (_, false) => ("Edit text", "Title", "Text"),
        (_, true) => ("Edit question", "Question", "Answer"),
    };
    let action = match e.id {
        0 => "/settings/cx/knowledge".to_owned(),
        id => format!("/settings/cx/knowledge/{id}"),
    };
    let max = if e.qa {
        cx::QUESTION_MAX
    } else {
        cx::TITLE_MAX
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            (problem_notice(typed))
            form.stack method="post" action=(action) {
                @if e.id == 0 { input type="hidden" name="kind" value=(if e.qa { "qa" } else { "text" }); }
                div.field {
                    label for="title" { (label) }
                    input.input id="title" name="title" type="text" required autocomplete="off" maxlength=(max) value=(e.title) aria-invalid=[typed.bad("title")];
                }
                div.field {
                    label for="body" { (body_label) }
                    // No `maxlength`: a browser would cut a long paste without a word.
                    textarea.textarea id="body" name="body" rows="12" required aria-invalid=[typed.bad("body")] aria-describedby="body-count" data-text-count="body-count" data-max=(thousands(cx::BODY_MAX)) { (e.body) }
                    span.t-meta id="body-count" {
                        @match e.body.chars().count() {
                            0 => { "Up to " (thousands(cx::BODY_MAX)) " characters." }
                            n => { (thousands(n)) " of " (thousands(cx::BODY_MAX)) " characters." }
                        }
                    }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Save" }
                    a.btn href=(HERE) { "Cancel" }
                }
            }
        }
    };
    let response = framed(me, h, title, Some(title), body);
    match typed.problem {
        Some(_) => (StatusCode::UNPROCESSABLE_ENTITY, response).into_response(),
        None => response,
    }
}

pub async fn new_entry(Extension(me): Extension<Person>, h: HeaderMap, Query(q): Q) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let entry = Entry {
        id: 0,
        qa: q.get("kind").is_some_and(|k| k == "qa"),
        title: String::new(),
        body: String::new(),
    };
    entry_page(&me, &h, &entry, &Typed::default())
}

async fn find(s: &AppState, id: i64) -> Result<Option<Entry>, crate::db::DbError> {
    s.db.call(move |c| Ok(cx::knowledge(c)?.into_iter().find(|e| e.id == id)))
        .await
}

pub async fn edit_entry(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match find(&s, id).await {
        Ok(Some(e)) => entry_page(&me, &h, &e, &Typed::default()),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

async fn put(s: &AppState, me: &Person, h: &HeaderMap, mut e: Entry) -> Response {
    let (title_max, long_title) = if e.qa {
        (cx::QUESTION_MAX, "Keep the question under 300 characters.")
    } else {
        (cx::TITLE_MAX, "Keep the title under 100 characters.")
    };
    e.title = clean(&e.title);
    e.body = clean_note(&e.body);
    let problem = if e.title.is_empty() {
        Some((
            "title",
            if e.qa {
                "Add the question."
            } else {
                "Add a title."
            },
        ))
    } else if e.title.chars().count() > title_max {
        Some(("title", long_title))
    } else if e.body.is_empty() {
        Some((
            "body",
            if e.qa {
                "Add the answer."
            } else {
                "Add the text."
            },
        ))
    } else if e.body.chars().count() > cx::BODY_MAX {
        Some(("body", "Keep this under 4,000 characters."))
    } else {
        None
    };
    if problem.is_some() {
        let typed = Typed {
            problem,
            fields: None,
        };
        return entry_page(me, h, &e, &typed);
    }
    let actor = format!("person:{}", me.email);
    let entry = e.clone();
    match s
        .db
        .call(move |c| cx::save_entry(c, &entry, &actor, now_ms()))
        .await
    {
        Ok(Some(Ok(()))) => Redirect::to("/settings/cx#knowledge").into_response(),
        Ok(Some(Err(why))) => {
            let typed = Typed {
                problem: Some(("body", why)),
                fields: None,
            };
            entry_page(me, h, &e, &typed)
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

fn posted(f: &HashMap<String, String>, id: i64, qa: bool) -> Entry {
    let get = |name: &str| f.get(name).cloned().unwrap_or_default();
    Entry {
        id,
        qa,
        title: get("title"),
        body: get("body"),
    }
}

pub async fn add_entry(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): F,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let qa = f.get("kind").is_some_and(|k| k == "qa");
    put(&s, &me, &h, posted(&f, 0, qa)).await
}

pub async fn save_entry(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): F,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match find(&s, id).await {
        Ok(Some(e)) => put(&s, &me, &h, posted(&f, id, e.qa)).await,
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn remove_entry_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match find(&s, id).await {
        Ok(Some(e)) => confirm(
            &me,
            &h,
            "Remove from Knowledge",
            &format!(
                "\u{201c}{}\u{201d} is deleted. Cx Agent stops answering from it.",
                e.title
            ),
            &format!("/settings/cx/knowledge/{id}/remove"),
        ),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn remove_entry(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| cx::remove_entry(c, id, &actor, now_ms()))
        .await
    {
        Ok(_) => Redirect::to("/settings/cx#knowledge").into_response(),
        Err(_) => oops(),
    }
}
