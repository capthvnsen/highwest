//! Forms settings and the snippet, and the Today rows for form answers
//! and replies that need a person.

use crate::auth::{Person, Role};
use crate::fields::{self, Field};
use crate::inbox::{self, Choice, Form, FormEdit, Resolved};
use crate::web::{ago, bare, clean, icon, oops, shell, shown_phone, theme_of};
use crate::{AppState, flowhook, now_ms};
use axum::extract::{Extension, Form as Posted, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::OptionalExtension as _;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

type S = State<Arc<AppState>>;

const PLUS: &str = "M12 5v14M5 12h14";
const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";
const LABELS: [&str; 5] = ["Name", "Email", "Phone", "Company", "Message"];

fn admin_only() -> Response {
    bare(StatusCode::FORBIDDEN, "Only an admin can open Settings.")
}

pub(crate) fn settings_tabs(active: &str) -> Markup {
    html! {
        nav.tabs.settings-tabs aria-label="Settings" {
            a href="/settings" aria-current=[(active == "business").then_some("page")] { "Business" }
            a href="/settings/forms" aria-current=[(active == "forms").then_some("page")] { "Forms" }
            a href="/settings/email" aria-current=[(active == "email").then_some("page")] { "Email" }
            a href="/settings/texts" aria-current=[(active == "texts").then_some("page")] { "Texts" }
            a href="/settings/cx" aria-current=[(active == "cx").then_some("page")] { "Cx Agent" }
            // Short, so all seven share a phone's one line; page titles and crumbs say the same.
            a href="/settings/import-export" aria-current=[(active == "import-export").then_some("page")] { "Import" }
            a href="/settings/apps" aria-current=[(active == "apps").then_some("page")] { "Apps" }
        }
    }
}

fn page(
    me: &Person,
    h: &HeaderMap,
    title: &str,
    crumbs: &[(&str, &str)],
    body: Markup,
) -> Response {
    shell(
        me,
        theme_of(h),
        crumbs.last().map_or("/settings", |c| c.1),
        title,
        crumbs,
        body,
    )
    .into_response()
}

fn add_form_button() -> Markup {
    html! {
        form method="post" action="/settings/forms" {
            button.btn.btn-primary type="submit" { (icon(PLUS)) "Add form" }
        }
    }
}

pub async fn forms_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Ok(forms) = s.db.call(|c| inbox::forms(c)).await else {
        return oops();
    };
    let now = now_ms();
    let body = html! {
        main.page.page-form {
            div.page-head {
                h1.t-page { "Settings" }
                @if !forms.is_empty() { (add_form_button()) }
            }
            (settings_tabs("forms"))
            @if q.get("saved").is_some_and(|v| v == "deleted") { p.notice role="status" { "Form deleted." } }
            @if forms.is_empty() {
                div.state {
                    h2.t-section { "No forms yet" }
                    p.t-meta { "Add a form to your website and new people land in Contacts." }
                    div.state-actions { (add_form_button()) }
                }
            } @else {
                div.rows {
                    @for f in &forms {
                        a.row href=(format!("/settings/forms/{}", f.id)) {
                            div.row-main {
                                span.row-title { span { (f.name) } }
                                span.row-sub { @if f.enabled { "On" } @else { "Off" } }
                            }
                            span.row-end.t-meta {
                                @match f.last_at { Some(at) => (ago(now, at)), None => "No answers yet" }
                            }
                        }
                    }
                }
            }
        }
    };
    page(
        &me,
        &h,
        "Forms",
        &[("Settings", "/settings"), ("Forms", "/settings/forms")],
        body,
    )
}

pub async fn add_form(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let made = s.db.call(move |c| {
        let forms = inbox::forms(c)?;
        // Numbered from the second on, so two forms never read the same.
        let name = std::iter::once("Website form".to_owned())
            .chain((2..).map(|n: u32| format!("Website form {n}")))
            .find(|name| forms.iter().all(|f| f.name != *name))
            .unwrap_or_default();
        inbox::create_form(c, &name, &actor, now_ms())
    });
    match made.await {
        // Straight to its name, to be changed.
        Ok(id) => Redirect::to(&format!("/settings/forms/{id}?new")).into_response(),
        Err(_) => oops(),
    }
}

fn form_tabs(id: i64, active: &str) -> Markup {
    html! {
        nav.tabs aria-label="Form" {
            a href=(format!("/settings/forms/{id}")) aria-current=[(active == "settings").then_some("page")] { "Settings" }
            a href=(format!("/settings/forms/{id}/snippet")) aria-current=[(active == "snippet").then_some("page")] { "Add to your website" }
        }
    }
}

/// What the settings form shows: the saved form, or what the person typed when it was refused.
pub(crate) struct Shown {
    name: String,
    fields: Map<String, Value>,
    custom: Map<String, Value>,
    consent_on: bool,
    consent_text: String,
    enabled: bool,
}

fn shown_of(f: &Form) -> Shown {
    Shown {
        name: f.name.clone(),
        fields: f.fields.clone(),
        custom: f
            .custom
            .iter()
            .map(|(field, required)| {
                let shown = if *required { "required" } else { "optional" };
                (field.key.clone(), shown.into())
            })
            .collect(),
        consent_on: f.consent.is_some(),
        consent_text: f
            .consent
            .as_ref()
            .map_or(inbox::CONSENT.to_owned(), |(_, t)| t.clone()),
        enabled: f.enabled,
    }
}

/// `title`: the saved name, which heads the page even while a typed one is refused.
#[allow(clippy::too_many_arguments)]
fn settings_markup(
    me: &Person,
    h: &HeaderMap,
    id: i64,
    title: &str,
    v: &Shown,
    custom: &[Field],
    problem: Option<(&str, &str)>,
    saved: bool,
    new: bool,
) -> Response {
    let bad = |name: &str| problem.is_some_and(|(p, _)| p == name).then_some("true");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            (form_tabs(id, "settings"))
            @if saved { p.notice role="status" { "Saved." } }
            @if let Some((_, msg)) = problem {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
            }
            form.stack method="post" action=(format!("/settings/forms/{id}")) {
                div.field {
                    label for="name" { "Form name" }
                    input.input id="name" name="name" type="text" autocomplete="off" maxlength="100" value=(v.name) aria-invalid=[bad("name")] autofocus[new || bad("name").is_some()];
                }
                fieldset.form-fields {
                    legend.field-label { "Fields" }
                    @let fixed = inbox::FIELDS.iter().zip(LABELS).map(|(f, label)| ((*f).to_owned(), label, v.fields.get(*f)));
                    @let own = custom.iter().map(|f| (f.input(), f.name.as_str(), v.custom.get(&f.key)));
                    @for (f, label, value) in fixed.chain(own) {
                        @let value = value.and_then(Value::as_str).unwrap_or("off");
                        div.switch-row {
                            label for=(format!("field_{f}")) { (label) }
                            select.select id=(format!("field_{f}")) name=(format!("field_{f}")) aria-invalid=[bad(&format!("field_{f}"))] {
                                option value="off" selected[value == "off"] { "Not shown" }
                                option value="optional" selected[value == "optional"] { "Optional" }
                                option value="required" selected[value == "required"] { "Required" }
                            }
                        }
                    }
                    p.t-meta { "Anything else to ask for? Add " a href="/settings/fields" { "custom fields" } "." }
                }
                label.choice {
                    input.check type="checkbox" name="consent_on" value="yes" checked[v.consent_on];
                    span { "Ask for consent to texts" }
                }
                div.field.consent-wording {
                    label for="consent_text" { "Consent wording" }
                    textarea.textarea id="consent_text" name="consent_text" maxlength="500" aria-invalid=[bad("consent_text")] { (v.consent_text) }
                }
                label.switch-row {
                    span { "Taking answers" }
                    input.switch type="checkbox" name="enabled" value="yes" checked[v.enabled];
                }
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
            p { a.btn.btn-danger href=(format!("/settings/forms/{id}/delete")) { "Delete form" } }
        }
    };
    page(
        me,
        h,
        title,
        &[
            ("Settings", "/settings"),
            ("Forms", "/settings/forms"),
            (title, &format!("/settings/forms/{id}")),
        ],
        body,
    )
}

#[derive(Deserialize)]
pub struct FormQuery {
    saved: Option<String>,
    new: Option<String>,
}

pub async fn form_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<FormQuery>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let loaded = s.db.call(move |c| {
        // The wording last used, so asking again after a spell without the box brings it back.
        let last = c
            .query_row(
                "SELECT text FROM form_consents WHERE form_id = ?1 ORDER BY id DESC LIMIT 1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok((inbox::form(c, id)?, last, fields::active(c)?))
    });
    match loaded.await {
        Ok((Some(f), last, custom)) => {
            let mut shown = shown_of(&f);
            if let Some(last) = last.filter(|_| !shown.consent_on) {
                shown.consent_text = last;
            }
            let new = q.new.is_some();
            settings_markup(
                &me,
                &h,
                id,
                &f.name,
                &shown,
                &custom,
                None,
                q.saved.is_some(),
                new,
            )
        }
        Ok((None, ..)) => bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
        Err(_) => oops(),
    }
}

/// Every key a form post may carry; anything else is ignored.
pub(crate) type FormPost = HashMap<String, String>;

#[allow(clippy::result_large_err)]
pub(crate) fn read_post(
    p: &FormPost,
    custom: &[Field],
) -> Result<FormEdit, (Shown, &'static str, &'static str)> {
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    let mut fields = Map::new();
    for f in inbox::FIELDS {
        let v = match get(&format!("field_{f}")) {
            v @ ("optional" | "required") => v,
            _ => "off",
        };
        fields.insert(f.into(), v.into());
    }
    let custom: Map<String, Value> = custom
        .iter()
        .filter_map(|f| match get(&format!("field_{}", f.input())) {
            v @ ("optional" | "required") => Some((f.key.clone(), v.into())),
            _ => None,
        })
        .collect();
    let name = clean(get("name"));
    let consent_text = clean(get("consent_text"));
    let shown = Shown {
        name: name.clone(),
        fields: fields.clone(),
        custom: custom.clone(),
        consent_on: get("consent_on") == "yes",
        consent_text: consent_text.clone(),
        enabled: get("enabled") == "yes",
    };
    let off = |f: &str| fields[f] == "off";
    let problem = if name.is_empty() {
        Some(("name", "Give the form a name."))
    } else if name.chars().count() > 100 {
        Some(("name", "Name the form in 100 characters or fewer."))
    } else if off("email") && off("phone") {
        Some((
            "field_email",
            "Show email or phone so answers can find their contact.",
        ))
    } else if shown.consent_on && off("phone") {
        Some((
            "field_phone",
            "Show the phone field to ask for consent to texts.",
        ))
    } else if shown.consent_on && consent_text.is_empty() {
        Some(("consent_text", "Write what people agree to."))
    } else if shown.consent_on && consent_text.chars().count() > 500 {
        Some((
            "consent_text",
            "Write the consent wording in 500 characters or fewer.",
        ))
    } else {
        None
    };
    if let Some((field, msg)) = problem {
        return Err((shown, field, msg));
    }
    Ok(FormEdit {
        name,
        fields,
        custom,
        consent: shown.consent_on.then_some(consent_text),
        enabled: shown.enabled,
    })
}

pub async fn save_form(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Posted(p): Posted<FormPost>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Ok(custom) = s.db.call(|c| fields::active(c)).await else {
        return oops();
    };
    let edit = match read_post(&p, &custom) {
        Ok(e) => e,
        Err((shown, field, msg)) => {
            let title = match s.db.call(move |c| inbox::form(c, id)).await {
                Ok(Some(f)) => f.name,
                Ok(None) => return bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
                Err(_) => return oops(),
            };
            let problem = Some((field, msg));
            let mut res =
                settings_markup(&me, &h, id, &title, &shown, &custom, problem, false, false);
            *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
            return res;
        }
    };
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| inbox::save_form(c, id, &edit, &actor, now_ms()))
        .await
    {
        Ok(true) => Redirect::to(&format!("/settings/forms/{id}?saved=1")).into_response(),
        Ok(false) => bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
        Err(_) => oops(),
    }
}

/// The question before a form goes, or the published workflows that keep it.
fn delete_markup(
    me: &Person,
    h: &HeaderMap,
    id: i64,
    name: &str,
    used: &[(i64, String)],
) -> Response {
    let back = format!("/settings/forms/{id}");
    let at = format!("{back}/delete");
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Delete form" } }
            @if used.is_empty() {
                form.stack method="post" action=(at) {
                    p { "Delete " strong { (name) } "? It stops taking answers from your website. Answers it already took stay." }
                    div.form-actions {
                        button.btn.btn-danger-solid type="submit" { "Delete form" }
                        a.btn href=(back) { "Cancel" }
                    }
                }
            } @else {
                div.notice.notice-danger role="alert" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "This form can't be deleted while a published workflow starts from it." } }
                }
                ul {
                    @for (workflow, title) in used {
                        li { a href=(format!("/workflows/{workflow}")) { (title) } }
                    }
                }
                p { "Change the trigger and publish, then delete the form." }
                p { a.btn href=(back) { "Back to the form" } }
            }
        }
    };
    page(
        me,
        h,
        "Delete form",
        &[
            ("Settings", "/settings"),
            ("Forms", "/settings/forms"),
            (name, &back),
            ("Delete", &at),
        ],
        body,
    )
}

pub async fn delete_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let found =
        s.db.call(move |c| {
            let Some(f) = inbox::form(c, id)? else {
                return Ok(None);
            };
            Ok(Some((f.name, crate::engine::workflows_using_form(c, id)?)))
        })
        .await;
    match found {
        Ok(Some((name, used))) => delete_markup(&me, &h, id, &name, &used),
        Ok(None) => bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
        Err(_) => oops(),
    }
}

pub async fn delete_form(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let done =
        s.db.call(move |c| {
            let name = inbox::form(c, id)?.map(|f| f.name).unwrap_or_default();
            Ok((name, inbox::delete_form(c, id, &actor, now_ms())?))
        })
        .await;
    match done {
        // Gone already, as asked.
        Ok((_, inbox::Deleted::Yes | inbox::Deleted::Missing)) => {
            Redirect::to("/settings/forms?saved=deleted").into_response()
        }
        Ok((name, inbox::Deleted::Used(used))) => {
            let mut res = delete_markup(&me, &h, id, &name, &used);
            *res.status_mut() = StatusCode::CONFLICT;
            res
        }
        Err(_) => oops(),
    }
}

/// The plain HTML a person pastes into a website: no script, no style, nothing loaded
/// from HighWest. It posts straight to HighWest's `/f/<key>`.
pub fn snippet(f: &Form, origin: &str) -> String {
    html! {
        form method="post" action=(format!("{origin}/f/{}", f.key)) accept-charset="utf-8" {
            (form_fields(f, None))
            "\n"
        }
    }
    .into_string()
}

/// The snippet's fields and Send button, holding what a visitor typed when given.
pub(crate) fn form_fields(f: &Form, typed: Option<&BTreeMap<String, String>>) -> Markup {
    let typed_in = |name: &str| typed.and_then(|t| t.get(name));
    let input = |name: &str, label: &str, kind: &str, auto: &str, max: usize| {
        let field = f.field(name);
        html! {
            @if field != "off" {
                "\n  " p { label { (label) " " input name=(name) type=(kind) autocomplete=(auto) maxlength=(max) required[field == "required"] value=[typed_in(name)]; } }
            }
        }
    };
    let message = f.field("message");
    html! {
        (input("name", "Name", "text", "name", inbox::FIELD_MAX[0]))
        (input("email", "Email", "email", "email", inbox::FIELD_MAX[1]))
        (input("phone", "Phone", "tel", "tel", inbox::FIELD_MAX[2]))
        (input("company", "Company", "text", "organization", inbox::FIELD_MAX[3]))
        @if message != "off" {
            "\n  " p { label { "Message " textarea name="message" maxlength=(inbox::FIELD_MAX[4]) required[message == "required"] { (typed_in("message").map_or("", String::as_str)) } } }
        }
        @for (field, required) in &f.custom {
            @let name = field.input();
            @let had = typed_in(&name).map_or("", String::as_str);
            "\n  " p { label { (field.name) " "
                @match field.kind.as_str() {
                    "long" => { textarea name=(name) maxlength=(inbox::FIELD_MAX[4]) required[*required] { (had) } },
                    "choice" | "yesno" => {
                        select name=(name) required[*required] {
                            option value="" { "Choose" }
                            @for (value, label) in field.choices() { option value=(value) selected[had == value] { (label) } }
                        }
                    },
                    "number" => { input name=(name) type="number" step="any" required[*required] value=[typed_in(&name)]; },
                    "date" => { input name=(name) type="date" required[*required] value=[typed_in(&name)]; },
                    _ => { input name=(name) type="text" maxlength=(fields::SHORT) required[*required] value=[typed_in(&name)]; },
                }
            } }
        }
        @if let Some((id, text)) = &f.consent {
            "\n  " p { label { input type="checkbox" name="consent" value=(id) checked[typed_in("consent").is_some()]; " " (text) } }
        }
        // Only on a form shown again: `visit.js` is not on that page to add it.
        @if let Some(token) = typed_in(crate::visits::FIELD) { input type="hidden" name=(crate::visits::FIELD) value=(token); }
        "\n  " p hidden { label { "Leave this empty " input name=(inbox::HONEYPOT) tabindex="-1" autocomplete="off"; } }
        "\n  " p { button type="submit" { "Send" } }
    }
}

pub async fn snippet_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let f = match s.db.call(move |c| inbox::form(c, id)).await {
        Ok(Some(f)) => f,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
        Err(_) => return oops(),
    };
    let code = snippet(&f, &s.origin);
    let body = html! {
        main.page.page-form {
            div.page-head {
                h1.t-page { (f.name) }
                button.btn.btn-primary type="button" data-copy="snippet" hidden { "Copy" }
            }
            (form_tabs(id, "snippet"))
            @if !f.enabled {
                div.notice role="status" { (icon(ALERT)) div.notice-body { span.notice-title { "This form is off. Answers sent to it are not kept." } } }
            }
            div.field {
                label for="snippet" { "Paste this into your website" }
                textarea.textarea.mono.snippet id="snippet" readonly rows="14" spellcheck="false" { (code) }
            }
        }
    };
    page(
        &me,
        &h,
        &f.name,
        &[
            ("Settings", "/settings"),
            ("Forms", "/settings/forms"),
            (&f.name, &format!("/settings/forms/{id}")),
        ],
        body,
    )
}

// ---- Today ----------------------------------------------------------------------------------

fn initials(s: &str) -> String {
    if !s.chars().any(char::is_alphabetic) {
        return "#".into();
    }
    s.chars()
        .filter(|c| c.is_alphabetic())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

fn answer<'a>(a: &'a Map<String, Value>, k: &str) -> &'a str {
    a.get(k).and_then(Value::as_str).unwrap_or("")
}

/// A webhook post whose contact a person has to choose.
fn hook_row(r: &flowhook::Review, can_write: bool, now: i64) -> Markup {
    let said = ["name", "email", "phone"].map(|k| answer(&r.answers, k));
    let title = said
        .into_iter()
        .find(|t| !t.is_empty())
        .unwrap_or("No name");
    let addresses: Vec<&str> = said[1..]
        .iter()
        .copied()
        .filter(|t| !t.is_empty())
        .collect();
    let returning = matches!(r.matches.as_slice(), [(_, _, true)]);
    html! {
        div.row.row-dense.inbox-row {
            span.tile { (initials(title)) }
            div.row-main {
                span.row-title { (title) }
                @if !addresses.is_empty() { span.row-sub.mono { (addresses.join("  ")) } }
                span.row-sub {
                    "A webhook post to " (r.workflow_name) ". "
                    @match r.matches.as_slice() {
                        [] => "Check the email or phone.",
                        [(id, _, true)] => { a href=(format!("/contacts/{id}")) { "Archived contact" } "." },
                        [(id, name, false)] => { "Matches " a href=(format!("/contacts/{id}")) { (name) } "." },
                        [(x, xn, _), (y, yn, _), ..] => {
                            "Matches " a href=(format!("/contacts/{x}")) { (xn) } " and " a href=(format!("/contacts/{y}")) { (yn) } "."
                        },
                    }
                }
            }
            div.row-end.inbox-actions {
                span.t-meta { (ago(now, r.received_at)) }
                @if can_write {
                    form.inbox-actions method="post" action=(format!("/today/hooks/{}", r.id)) {
                        @if returning {
                            button.btn.btn-sm type="submit" name="choice" value=(format!("contact-{}", r.matches[0].0)) { "Restore and start" }
                        } @else {
                            @for (id, name, gone) in &r.matches {
                                button.btn.btn-sm type="submit" name="choice" value=(format!("contact-{id}")) {
                                    @if *gone { "Restore and start for " } @else { "Start for " }
                                    (name.chars().take(30).collect::<String>())
                                }
                            }
                        }
                        @if r.matches.is_empty() {
                            button.btn.btn-sm type="submit" name="choice" value="new" { "Add as contact" }
                        }
                        button.btn.btn-sm.btn-ghost type="submit" name="choice" value="ignore" { "Ignore" }
                    }
                }
            }
        }
    }
}

pub async fn settle_hook(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Posted(f): Posted<ChoiceForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let choice = match f.choice.as_str() {
        "new" => flowhook::Choice::New,
        "ignore" => flowhook::Choice::Ignore,
        other => match other.strip_prefix("contact-").and_then(|n| n.parse().ok()) {
            Some(contact) => flowhook::Choice::Contact(contact),
            None => return bare(StatusCode::UNPROCESSABLE_ENTITY, "Pick one of the choices."),
        },
    };
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| flowhook::resolve(c, id, choice, &actor, now_ms()))
        .await
    {
        Ok(flowhook::Resolved::Yes | flowhook::Resolved::Gone) => {
            s.wake.notify_one();
            Redirect::to("/today").into_response()
        }
        Ok(flowhook::Resolved::Refused) => bare(
            StatusCode::CONFLICT,
            "That choice no longer works. Open the Dashboard again.",
        ),
        Ok(flowhook::Resolved::Off) => bare(
            StatusCode::CONFLICT,
            "Turn the workflow on first. The post is kept on the Dashboard.",
        ),
        Err(_) => oops(),
    }
}

/// The Today sections for H7: form answers that need a person, and replies from someone new.
pub(crate) fn today_sections(v: &inbox::TodayInbox, can_write: bool, now: i64) -> Markup {
    html! {
        @if !v.unknowns.is_empty() {
            section.card.section aria-label="Replies from someone new" {
                div.section-head { h2.t-section { "Replies from someone new" } span.t-meta { (v.unknown_count) } }
                div.rows.rows-compact {
                    @for u in &v.unknowns {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(if u.name.is_empty() { &u.from } else { &u.name })) }
                            div.row-main {
                                @if u.name.is_empty() {
                                    span.row-title.mono { (shown_phone(&u.from)) }
                                } @else {
                                    span.row-title { (u.name) }
                                    span.row-sub.mono { (u.from) }
                                }
                                span.row-sub { (u.first_line) }
                            }
                            div.row-end.inbox-actions {
                                span.t-meta { (if u.channel == "text" { "Text" } else { "Email" }) ", " (ago(now, u.at).to_lowercase()) }
                                @if can_write {
                                    form.inbox-actions method="post" action=(format!("/today/senders/{}", u.id)) {
                                        button.btn.btn-sm type="submit" name="choice" value="add" { "Add as contact" }
                                        button.btn.btn-sm.btn-ghost type="submit" name="choice" value="ignore" { "Ignore" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if let Some(next) = v.unknown_next {
                    div.pager { a.btn href=(format!("/today?senders={next}")) { "More replies" } }
                }
            }
        }
        @if !v.looks.is_empty() || !v.floods.is_empty() || !v.asks.is_empty() || v.hooks.review_count > 0 || !v.hooks.dropped.is_empty() || !v.hooks.unread.is_empty() {
            section.card.section aria-label="Needs a look" {
                div.section-head { h2.t-section { "Needs a look" } span.t-meta { (v.look_count + v.floods.len() as i64 + v.ask_count + v.hooks.review_count + (v.hooks.dropped.len() + v.hooks.unread.len()) as i64) } }
                div.rows.rows-compact {
                    @for a in &v.asks {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(&a.name)) }
                            div.row-main {
                                span.row-title { a href=(format!("/contacts/{}", a.contact_id)) { (a.name) } }
                                span.row-sub { (a.first_line) }
                                span.row-sub.row-to { span.mono { (a.from) } " · May be asking you to stop texting" }
                            }
                            div.row-end.inbox-actions {
                                span.t-meta { (ago(now, a.at)) }
                                @if can_write {
                                    form method="post" action=(format!("/messages/{}/stop", a.id)) {
                                        button.btn.btn-sm type="submit" { "Stop texts" }
                                    }
                                    form method="post" action=(format!("/messages/{}/keep", a.id)) {
                                        button.btn.btn-sm.btn-ghost type="submit" { "Keep texting" }
                                    }
                                }
                            }
                        }
                    }
                    @for f in &v.floods {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(&f.form_name)) }
                            div.row-main {
                                span.row-title { (f.form_name) " is getting a lot of answers." }
                                span.row-sub.row-to {
                                    @if f.held == 1 { "1 is waiting." } @else if f.held > 1 { (f.held) " are waiting." }
                                    @if f.dropped > 0 { @if f.held > 0 { " " } "More arrived than we could keep." }
                                }
                            }
                            div.row-end.inbox-actions {
                                a.btn.btn-sm href=(format!("/today/held/{}", f.form_id)) { "Review" }
                            }
                        }
                    }
                    @for (workflow, name, n) in &v.hooks.dropped {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(name)) }
                            div.row-main {
                                span.row-title { (name) " got too many posts." }
                                span.row-sub { @if *n == 1 { "1 was dropped." } @else { (n) " were dropped." } }
                            }
                            div.row-end.inbox-actions {
                                a.btn.btn-sm href=(format!("/workflows/{workflow}")) { "Open" }
                            }
                        }
                    }
                    @for (workflow, name, n) in &v.hooks.unread {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(name)) }
                            div.row-main {
                                span.row-title { (name) " got posts it couldn't read." }
                                span.row-sub.row-to { @if *n == 1 { "1 was left out." } @else { (n) " were left out." } " A post is JSON or form fields, up to 16 KB." }
                            }
                            div.row-end.inbox-actions {
                                a.btn.btn-sm href=(format!("/workflows/{workflow}")) { "Open" }
                            }
                        }
                    }
                    @for r in &v.hooks.reviews { (hook_row(r, can_write, now)) }
                    @for l in &v.looks {
                        @let a = &l.answers;
                        @let title = [answer(a, "name"), answer(a, "email"), answer(a, "phone")].into_iter().find(|t| !t.is_empty()).unwrap_or("No name");
                        @let addresses = [answer(a, "email"), answer(a, "phone")].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  ");
                        @let returning = matches!(l.matches.as_slice(), [(_, _, true)]);
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(title)) }
                            div.row-main {
                                span.row-title { (title) }
                                @if !addresses.is_empty() { span.row-sub.mono { (addresses) } }
                                span.row-sub {
                                    (l.form_name) ". "
                                    @match l.matches.as_slice() {
                                        [] => "Check the email or phone.",
                                        [(id, _, true)] => { a href=(format!("/contacts/{id}")) { "Archived contact" } " wrote again." },
                                        [(id, name, false)] => { "Matches " a href=(format!("/contacts/{id}")) { (name) } "." },
                                        [(x, xn, _), (y, yn, _), ..] => {
                                            "Matches " a href=(format!("/contacts/{x}")) { (xn) } " and " a href=(format!("/contacts/{y}")) { (yn) } "."
                                        },
                                    }
                                }
                            }
                            div.row-end.inbox-actions {
                                span.t-meta { (ago(now, l.received_at)) }
                                @if can_write {
                                    form.inbox-actions method="post" action=(format!("/today/answers/{}", l.id)) {
                                        @if returning {
                                            button.btn.btn-sm type="submit" name="choice" value=(format!("contact-{}", l.matches[0].0)) { "Restore and add" }
                                        } @else {
                                            @for (id, name, gone) in &l.matches {
                                                button.btn.btn-sm type="submit" name="choice" value=(format!("contact-{id}")) {
                                                    @if *gone { "Restore and add to " } @else { "Add to " }
                                                    (name.chars().take(30).collect::<String>())
                                                }
                                            }
                                        }
                                        @if l.matches.is_empty() {
                                            button.btn.btn-sm type="submit" name="choice" value="new" { "Add as contact" }
                                        }
                                        button.btn.btn-sm.btn-ghost type="submit" name="choice" value="ignore" { "Ignore" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if let Some(next) = v.look_next {
                    div.pager { a.btn href=(format!("/today?looks={next}")) { "More answers" } }
                }
            }
        }
        // After "Needs a look", so a flood's one line is never under a page of answers.
        @if !v.answers.is_empty() {
            section.card.section aria-label="New form answers" {
                div.section-head { h2.t-section { "New form answers" } span.t-meta { (v.answer_count) } }
                div.rows.rows-compact {
                    @for a in &v.answers {
                        div.row.row-dense.inbox-row {
                            span.tile { (initials(&a.name)) }
                            div.row-main {
                                span.row-title { a href=(format!("/contacts/{}", a.contact_id)) { (a.name) } }
                                @if !a.first_line.is_empty() { span.row-sub { (a.first_line) } }
                                span.row-sub { (a.form_name) }
                            }
                            div.row-end.inbox-actions {
                                span.t-meta { (ago(now, a.received_at)) }
                                @if can_write {
                                    form method="post" action=(format!("/today/answers/{}", a.id)) {
                                        button.btn.btn-sm type="submit" name="choice" value="done" { "Done" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if let Some(next) = v.answer_next {
                    div.pager {
                        a.btn href=(format!("/today?answers={next}")) {
                            @if next == 0 { "Show all " (v.answer_count) } @else { "Older answers" }
                        }
                    }
                }
            }
        }
    }
}

/// Every held answer to one form, a page at a time, each to add or ignore (ruling on review I5).
pub async fn held_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(form): Path<i64>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    let from = q.get("from").and_then(|f| f.parse().ok());
    let now = now_ms();
    let page_data = match s
        .db
        .call(move |c| inbox::held_page(c, form, from, now))
        .await
    {
        Ok(Some(p)) => p,
        Ok(None) => return bare(StatusCode::NOT_FOUND, "This form doesn't exist."),
        Err(_) => return oops(),
    };
    let can_write = me.role.can_write();
    let back = format!("/today/held/{form}");
    let body = html! {
        main.page {
            div.page-head {
                h1.t-page { (page_data.form_name) }
                @if can_write && page_data.count > 0 {
                    form method="post" action=(format!("/today/held/{form}/ignore")) {
                        button.btn type="submit" { "Ignore all" }
                    }
                }
            }
            p.t-meta { "Answers waiting here are removed 30 days after they arrive." }
            @if page_data.rows.is_empty() {
                div.state { h2.t-section { "Nothing is waiting" } }
            } @else {
                div.rows {
                    @for r in &page_data.rows {
                        @let a = &r.answers;
                        @let title = [answer(a, "name"), answer(a, "email"), answer(a, "phone")].into_iter().find(|t| !t.is_empty()).unwrap_or("No name");
                        @let addresses = [answer(a, "email"), answer(a, "phone")].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  ");
                        div.row.inbox-row {
                            span.tile { (initials(title)) }
                            div.row-main {
                                span.row-title { (title) }
                                @if !addresses.is_empty() { span.row-sub.mono { (addresses) } }
                                @if !answer(a, "message").is_empty() {
                                    span.row-sub { (answer(a, "message").lines().next().unwrap_or("").chars().take(120).collect::<String>()) }
                                }
                            }
                            div.row-end.inbox-actions {
                                span.t-meta { (ago(now, r.received_at)) }
                                @if can_write {
                                    form.inbox-actions method="post" action=(format!("/today/answers/{}", r.id)) {
                                        input type="hidden" name="back" value=(back);
                                        button.btn.btn-sm type="submit" name="choice" value="release" { "Add as contact" }
                                        button.btn.btn-sm.btn-ghost type="submit" name="choice" value="ignore" { "Ignore" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if let Some(next) = page_data.next {
                    div.pager { a.btn href=(format!("{back}?from={next}")) { "More answers" } }
                }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &back,
        &page_data.form_name,
        &[("Dashboard", "/today"), (&page_data.form_name, &back)],
        body,
    )
    .into_response()
}

pub async fn ignore_held(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(form): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| inbox::ignore_held(c, form, &actor, now_ms()))
        .await
    {
        Ok(_) => Redirect::to("/today").into_response(),
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct ChoiceForm {
    choice: String,
    #[serde(default)]
    back: String,
}

fn viewer_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see the Dashboard but not change it.",
    )
}

pub async fn settle_answer(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Posted(f): Posted<ChoiceForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let choice = match f.choice.as_str() {
        "new" => Choice::New,
        "ignore" => Choice::Ignore,
        "release" => Choice::Release,
        "done" => Choice::Done,
        other => match other.strip_prefix("contact-").and_then(|n| n.parse().ok()) {
            Some(cid) => Choice::Contact(cid),
            None => return bare(StatusCode::UNPROCESSABLE_ENTITY, "Pick one of the choices."),
        },
    };
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| inbox::resolve(c, id, choice, &actor, now_ms()))
        .await
    {
        Ok(Resolved::Yes | Resolved::Gone) => {
            // Back to the held list only; anything else posted goes to Today.
            let held = f
                .back
                .strip_prefix("/today/held/")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            Redirect::to(if held { &f.back } else { "/today" }).into_response()
        }
        Ok(Resolved::Refused) => bare(StatusCode::UNPROCESSABLE_ENTITY, "Pick one of the choices."),
        Err(_) => oops(),
    }
}

pub async fn settle_sender(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Posted(f): Posted<ChoiceForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = format!("person:{}", me.email);
    let now = now_ms();
    let done = match f.choice.as_str() {
        "add" => {
            s.db.call(move |c| inbox::add_sender(c, id, &actor, now))
                .await
                .map(|added| added.map(|cid| format!("/conversations/{cid}#latest")))
        }
        "ignore" => {
            s.db.call(move |c| inbox::ignore_sender(c, id, &actor, now))
                .await
                .map(|_| Some("/today".to_owned()))
        }
        _ => return bare(StatusCode::UNPROCESSABLE_ENTITY, "Pick one of the choices."),
    };
    match done {
        Ok(to) => Redirect::to(to.as_deref().unwrap_or("/today")).into_response(),
        Err(_) => oops(),
    }
}
