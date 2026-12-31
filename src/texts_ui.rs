//! Settings, then Texts: connect Twilio or Telnyx, replace the key,
//! remove it. Admins only. The key is pasted and sealed; no page ever shows it again.

use crate::auth::{Person, Role};
use crate::email::{self, Conn, SealKey};
use crate::email_ui::{ALERT, Typed, admin_only, hook_url, key_ok, problem_notice};
use crate::texts::{self, PROVIDERS};
use crate::web::{bare, clean, icon, oops, shell, shown_phone, theme_of, typed_phone};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const NOT_HERE: &str = "Texts aren't available yet.";

fn provider_name(kind: &str) -> &'static str {
    PROVIDERS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("Texts", |(_, n)| n)
}

/// The secret field each provider takes, under its label here, and where it goes.
fn key_field(kind: &str) -> (&'static str, &'static str, &'static str) {
    match kind {
        "telnyx" => ("api_key", "API key", "apiKey"),
        _ => ("auth_token", "Auth Token", "authToken"),
    }
}

/// The provider's own page where its keys are found.
fn key_help(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "telnyx" => (
            "https://portal.telnyx.com/#/api-keys",
            "Find these in Telnyx",
        ),
        _ => ("https://console.twilio.com/", "Find these in Twilio"),
    }
}

fn call_hook_url(origin: &str, key: &str) -> String {
    format!("{origin}/c/{key}")
}

/// What was there before, without the addresses themselves: another service's webhook address
/// can carry a token in its query, and the page is not where that secret is repeated.
fn saved_voice_words(saved: &texts::VoiceRouting) -> String {
    let filled = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.is_empty());
    let voice = if filled(&saved.voice_url) {
        let method = saved.voice_method.as_deref().unwrap_or("POST");
        format!("a voice address ({method})")
    } else {
        "no voice address".to_owned()
    };
    let fallback = if filled(&saved.voice_fallback_url) {
        let method = saved.voice_fallback_method.as_deref().unwrap_or("POST");
        format!("a fallback address ({method})")
    } else {
        "no fallback address".to_owned()
    };
    let app = if filled(&saved.voice_application_sid) {
        "a TwiML application"
    } else {
        "no TwiML application"
    };
    format!("{voice}, {fallback}, and {app}")
}

/// The Calls setting. Off is the default; Forward passes the call to the owner's phone and
/// the AI receptionist answers here. Both keep the one saved copy of the number's old routing.
fn calls_card(conn: &Conn, typed: &Typed, types: &[(i64, String)]) -> Markup {
    let forwarding = texts::forwarding(&conn.settings);
    let receptionist = texts::receptionist(&conn.settings);
    let (mode_value, phone_value, ring_value, type_value) = if typed.fields.is_some() {
        (
            typed.get("call_mode").to_owned(),
            typed.get("forward_phone").to_owned(),
            typed.get("ring_seconds").to_owned(),
            typed.get("booking_type").to_owned(),
        )
    } else {
        (
            if forwarding.is_some() {
                "forward"
            } else if receptionist.is_some() {
                "receptionist"
            } else {
                "off"
            }
            .to_owned(),
            forwarding
                .as_ref()
                .map_or(String::new(), |f| shown_phone(&f.to).into_owned()),
            forwarding
                .as_ref()
                .map_or("20".to_owned(), |f| f.ring_seconds.to_string()),
            // The only type there is comes picked, as saving with none picked would pick it.
            receptionist
                .as_ref()
                .map_or(
                    types.first().filter(|_| types.len() == 1).map(|t| t.0),
                    |r| r.booking_type,
                )
                .map_or("none".to_owned(), |id| id.to_string()),
        )
    };
    let forward = mode_value == "forward";
    // What was typed when the save was refused, else what is saved.
    let shown = |field: &str, saved: Option<String>| match typed.fields {
        Some(_) => typed.get(field).to_owned(),
        None => saved.unwrap_or_default(),
    };
    let on = receptionist.as_ref();
    let greeting = shown("greeting", on.map(|r| r.greeting.clone()));
    let instructions = shown("instructions", on.map(|r| r.instructions.clone()));
    let voice_value = shown("voice", on.and_then(|r| r.voice).map(|v| v.id.to_owned()));
    let person = on.and_then(|r| r.transfer.as_ref());
    let person_phone = shown(
        "person_phone",
        person.map(|p| shown_phone(&p.to).into_owned()),
    );
    // The saved copy shows for what the connection is doing, not the mode last typed: it is
    // the promise that turning answering off can put the number back as it was.
    let answering = forwarding.is_some() || receptionist.is_some();
    let mode_words = if forward {
        "Forward to your phone"
    } else if mode_value == "receptionist" {
        "AI receptionist"
    } else {
        "Off"
    };
    let saved_words = texts::saved_voice(&conn.settings)
        .as_ref()
        .map(saved_voice_words);
    html! {
        section.card.section id="calls" {
            div.section-head {
                h2.t-section { "Calls" }
                span.t-meta { (mode_words) }
            }
            @if conn.provider != "twilio" {
                p { "Not available for Telnyx numbers." }
            } @else {
                dl.answers {
                    dt { "Mode" } dd { (mode_words) }
                    @if let Some(f) = &forwarding {
                        dt { "Rings" } dd.mono { (shown_phone(&f.to)) }
                        dt { "Ring time" } dd { (f.ring_seconds) " seconds" }
                    }
                    @if let Some(r) = &receptionist {
                        dt { "Books" }
                        dd {
                            @match r.booking_type.and_then(|id| types.iter().find(|t| t.0 == id)) {
                                Some((_, name)) => (name.clone()),
                                None => "No booking; messages only",
                            }
                        }
                        dt { "Puts callers through to" }
                        dd {
                            @match &r.transfer {
                                Some(to) => span.mono { (shown_phone(&to.to)) },
                                None => "Nobody; takes a message",
                            }
                        }
                        dt { "Voice" } dd { (r.voice.map_or("Standard", |v| v.name)) }
                    }
                }
                @if answering {
                    @match saved_words {
                        Some(words) => p.t-meta { "Saved call setup: " (words) "." },
                        None => div.notice.notice-danger role="alert" {
                            (icon(ALERT))
                            div.notice-body { span.notice-title { "The saved call setup is missing, so HighWest can't put the number back as it was." } }
                        },
                    }
                }
                // Unchecked by the browser: a hidden box it won't take would leave Save dead. The server checks.
                form.stack-sm method="post" action="/settings/texts/calls" novalidate {
                    fieldset.field {
                        legend.field-label { "Calls mode" }
                        label.choice {
                            input.radio type="radio" name="call_mode" value="off" checked[mode_value == "off"];
                            span { "Off" }
                        }
                        label.choice {
                            input.radio type="radio" name="call_mode" value="forward" checked[forward];
                            span { "Forward to your phone" }
                        }
                        label.choice {
                            input.radio type="radio" name="call_mode" value="receptionist" checked[mode_value == "receptionist"];
                            span { "AI receptionist" }
                        }
                    }
                    div.field.for-forward {
                        label for="forward_phone" { "Phone to ring" }
                        input.input.mono id="forward_phone" name="forward_phone" type="tel" autocomplete="off" maxlength="40" value=(phone_value) aria-invalid=[typed.bad("forward_phone")];
                        div.t-meta { "A US or Canadian number, when forwarding." }
                    }
                    div.field.for-forward {
                        label for="ring_seconds" { "Ring time in seconds" }
                        input.input id="ring_seconds" name="ring_seconds" type="number" min="10" max="40" step="1" value=(ring_value) aria-invalid=[typed.bad("ring_seconds")];
                        div.t-meta { "10 to 40 seconds. 20 is the usual choice." }
                    }
                    div.field.for-receptionist {
                        label for="booking_type" { "What the receptionist may book" }
                        select.select id="booking_type" name="booking_type" aria-invalid=[typed.bad("booking_type")] {
                            option value="none" selected[type_value.is_empty() || type_value == "none"] { "No booking; messages only" }
                            @for (id, name) in types {
                                option value=(id) selected[type_value == id.to_string()] { (name) }
                            }
                        }
                        div.t-meta { "Only times HighWest itself would offer. Everything else becomes a message." }
                    }
                    div.field.for-receptionist {
                        label for="greeting" { "How it answers" }
                        textarea.textarea id="greeting" name="greeting" rows="2" maxlength=(texts::GREETING_MAX) placeholder="Hello, this is the automated assistant for your business. How can I help you?" aria-invalid=[typed.bad("greeting")] { (greeting) }
                        div.t-meta { "Leave empty for the usual greeting. Your own must say it's an automated assistant." }
                    }
                    div.field.for-receptionist {
                        label for="instructions" { "How to handle calls" }
                        textarea.textarea id="instructions" name="instructions" rows="5" maxlength=(texts::INSTRUCTIONS_MAX) placeholder="Ask what the job is and the address. If water is leaking, put them through." aria-invalid=[typed.bad("instructions")] { (instructions) }
                        div.t-meta { "What to ask, what to say about common questions, and when to put a caller through. It also knows what Cx Agent settings say about your business." }
                    }
                    div.field.for-receptionist {
                        label for="person_phone" { "Phone to put callers through to" }
                        input.input.mono id="person_phone" name="person_phone" type="tel" autocomplete="off" maxlength="40" value=(person_phone) aria-invalid=[typed.bad("person_phone")];
                        div.t-meta { "Rings for 20 seconds when a caller asks for a person. If nobody picks up, it takes a message. Leave empty to always take a message." }
                    }
                    div.field.for-receptionist {
                        label for="voice" { "Voice" }
                        select.select id="voice" name="voice" aria-invalid=[typed.bad("voice")] {
                            option value="" selected[voice_value.is_empty()] { "Standard" }
                            @for v in &texts::CALL_VOICES {
                                option value=(v.id) selected[voice_value == v.id] { (v.name) }
                            }
                        }
                        div.t-meta { "Used in live calls, which need HighWest on a public https address." }
                    }
                    div.notice.for-forward role="note" {
                        (icon(ALERT))
                        div.notice-body { span.notice-title { "Forward to your phone: HighWest will answer every call to this number and pass it to your phone. Turn this off to put the number back as it was." } }
                    }
                    div.notice.for-receptionist role="note" {
                        (icon(ALERT))
                        div.notice-body { span.notice-title { "AI receptionist: HighWest's assistant answers every call to this number. It says it's an automated assistant. Turn this off to put the number back as it was." } }
                    }
                    div.form-actions { button.btn type="submit" { "Save calls" } }
                }
            }
        }
    }
}

fn key_inputs(kind: &str, typed: &Typed) -> Markup {
    let (name, label, _) = key_field(kind);
    let (help, help_text) = key_help(kind);
    html! {
        @if kind == "twilio" {
            div.field {
                label for="account" { "Account SID" }
                input.input.mono id="account" name="account" type="text" required autocomplete="off" spellcheck="false" maxlength="64" value=(typed.get("account")) aria-invalid=[typed.bad("account")];
            }
        }
        div.field {
            label for=(name) { (label) }
            // Never filled in again: a key is pasted, sealed and not shown.
            input.input.mono id=(name) name=(name) type="password" required autocomplete="off" spellcheck="false" maxlength="200" aria-invalid=[typed.bad(name)];
            @if kind == "twilio" { span.t-meta { "Twilio shows it under your Account SID." } }
        }
        @if kind == "telnyx" {
            div.field {
                label for="public_key" { "Public key" }
                input.input.mono id="public_key" name="public_key" type="text" required autocomplete="off" spellcheck="false" maxlength="100" value=(typed.get("public_key")) aria-invalid=[typed.bad("public_key")];
            }
        }
        div { a href=(help) target="_blank" rel="noopener noreferrer" { (help_text) } }
    }
}

fn connect_form(kind: &str, typed: &Typed) -> Markup {
    html! {
        div {
            form.seg method="get" action="/settings/texts" aria-label="Provider" {
                @for (k, name) in PROVIDERS {
                    button type="submit" name="provider" value=(k) aria-pressed=(if k == kind { "true" } else { "false" }) { (name) }
                }
            }
        }
        (problem_notice(typed))
        form.stack-sm method="post" action="/settings/texts" {
            input type="hidden" name="provider" value=(kind);
            (key_inputs(kind, typed))
            div.field {
                label for="number" { "Phone number" }
                input.input.mono id="number" name="number" type="tel" required autocomplete="off" maxlength="40" value=(typed.get("number")) aria-invalid=[typed.bad("number")] aria-describedby="number_help";
                div.t-meta id="number_help" { "Type it, or find the numbers already in the account and pick one." }
            }
            div.form-actions {
                button.btn.btn-primary type="submit" { "Connect texts" }
                button.btn type="submit" formaction="/settings/texts/numbers" formnovalidate { "Find numbers" }
            }
        }
    }
}

/// The way to the page that walks through bringing a number over.
fn move_card() -> Markup {
    html! {
        section.card.section id="keep-number" {
            div.section-head { h2.t-section { "Keep your current number" } }
            p { "If it is already in your own Twilio or Telnyx account, connect that account and pick it; no move is needed. If it is anywhere else, it has to move there first." }
            div { a.btn href="/settings/texts/move" { "Move a number" } }
        }
    }
}

fn connected_markup(conn: &Conn, origin: &str, typed: &Typed, types: &[(i64, String)]) -> Markup {
    let attention = conn.state == "needs_attention";
    html! {
        @if attention {
            div.notice.notice-danger role="alert" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Texts need attention. Paste the key again to reconnect." } }
            }
        }
        (problem_notice(typed))
        section.card.section {
            div.section-head {
                h2.t-section { (provider_name(&conn.provider)) }
                span.t-meta { @if attention { "Needs attention" } @else { "Connected" } }
            }
            dl.answers {
                dt { "Number" } dd.mono { (shown_phone(conn.settings["number"].as_str().unwrap_or(""))) }
            }
        }
        // Closed once set up, never gone: a provider can accept it and still deliver elsewhere.
        // Connections from before call-status setup have no marker; their call setup is manual.
        @let before_call_status_setup = conn.settings["callStatusElsewhere"].is_null();
        @let manual = conn.settings["hookManual"] != false
            || conn.settings["callHookManual"] != false
            || before_call_status_setup;
        details.card.note-box open[manual] {
            summary { "Addresses for your provider" }
            @if manual {
                div { "HighWest set up only what it could without changing call handling. Paste the remaining addresses as the notes below explain." }
            } @else {
                div.t-meta { "HighWest gave your provider these addresses. If incoming texts or call reports don't arrive, check them there yourself." }
            }
            div.field {
                label for="hook" { "Incoming texts" }
                input.input.mono id="hook" type="text" readonly value=(hook_url(origin, &conn.key));
                div { button.btn.btn-sm type="button" data-copy="hook" hidden { "Copy" } }
            }
            div.field {
                label for="call-hook" { "Calls" }
                input.input.mono id="call-hook" type="text" readonly value=(call_hook_url(origin, &conn.key));
                div { button.btn.btn-sm type="button" data-copy="call-hook" hidden { "Copy" } }
            }
        }
        @if conn.provider == "twilio" {
            p.t-meta { "While Calls is off, HighWest never changes how this number's voice calls are routed. It uses Twilio's final call-status reports for missed calls, and sets the report address only when it is empty or already HighWest's; only a final busy or no-answer status is a missed call. Forwarding in Calls is the only setting that makes HighWest answer calls." }
            @if conn.settings["callStatusElsewhere"] == true {
                p.t-meta { "The number already has another Status Callback URL. HighWest left it unchanged. If the other service no longer needs it, paste the call-status address there yourself as the number's Status Callback URL." }
            } @else if conn.settings["callHookManual"] != false || before_call_status_setup {
                p.t-meta { "If missed calls are not reported, paste the call-status address as the number's Status Callback URL." }
            }
            p.t-meta { "If this number is only for texts, you may instead paste the call-status address as its voice address; HighWest will turn calls away as busy and text back." }
        } @else {
            p.t-meta { "HighWest never changes how this number's calls are handled. It writes no Telnyx call webhook itself: Telnyx documents no automatic setup that only reports calls without changing call handling or writing the voice address." }
            @if conn.settings["callHookManual"] != false || before_call_status_setup {
                p.t-meta { "A number that takes calls has no non-destructive missed-call setup with Telnyx." }
            }
            p.t-meta { "If this number is only for texts, point its Call Control application's webhook (webhook API version 2) at the call-status address; HighWest will turn calls away as busy and text back. If the number takes calls, leave its voice setup as it is." }
            p.t-meta { "If Telnyx can't get a text through to HighWest, only a number it blocked after STOP can be read back. An ordinary reply, START or \u{201c}please stop\u{201d} is lost, so look in Telnyx if a reply seems to be missing." }
        }
        (calls_card(conn, typed, types))
        section.card.section {
            div.section-head { h2.t-section { @if attention { "Reconnect" } @else { "Replace key" } } }
            form.stack-sm method="post" action="/settings/texts/key" {
                (key_inputs(&conn.provider, typed))
                div.form-actions {
                    @if attention {
                        button.btn.btn-primary type="submit" { "Reconnect" }
                    } @else {
                        button.btn type="submit" { "Replace key" }
                    }
                }
            }
        }
        section.card.section {
            div.section-head { h2.t-section { "Moving a number" } }
            p { "Bring a number over from another phone service, or see where US texting registration stands." }
            div { a.btn href="/settings/texts/move" { "Move a number" } }
        }
        div { a.btn.btn-danger href="/settings/texts/remove" { "Remove texts" } }
    }
}

fn page(me: &Person, h: &HeaderMap, body: Markup) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("texts"))
            (body)
        }
    };
    shell(
        me,
        theme_of(h),
        "/settings/texts",
        "Texts",
        &[("Settings", "/settings"), ("Texts", "/settings/texts")],
        body,
    )
}

/// Loads the text connection and its key, marking it as needing attention when that key no longer opens.
pub(crate) async fn load_with_secret(
    s: &Arc<AppState>,
) -> Result<Option<(Conn, Option<Value>)>, crate::db::DbError> {
    let seal = s.seal.clone();
    s.db.call(move |c| {
        let Some(mut conn) = email::active(c, "text")? else {
            return Ok(None);
        };
        let secret = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
        Ok(Some((conn, secret)))
    })
    .await
}

/// Loads the text connection, marking it as needing attention when its key no longer opens.
async fn load(s: &Arc<AppState>) -> Result<Option<Conn>, crate::db::DbError> {
    Ok(load_with_secret(s).await?.map(|(conn, _)| conn))
}

#[derive(Deserialize, Default)]
pub struct PickQuery {
    provider: Option<String>,
    /// Texts were just connected.
    saved: Option<String>,
}

fn picked(raw: Option<&str>) -> &'static str {
    match raw {
        Some("telnyx") => "telnyx",
        _ => "twilio",
    }
}

async fn render(
    s: &Arc<AppState>,
    me: &Person,
    h: &HeaderMap,
    kind: &str,
    typed: Typed<'_>,
    status: StatusCode,
    saved: Option<&str>,
) -> Response {
    let conn = match load(s).await {
        Ok(conn) => conn,
        Err(_) => return oops(),
    };
    let types = match s
        .db
        .call(|c| {
            Ok(crate::calendar::booking_types(c)?
                .into_iter()
                .filter(|t| t.fields.enabled && t.staffed)
                .map(|t| (t.id, t.fields.name.clone()))
                .collect::<Vec<_>>())
        })
        .await
    {
        Ok(types) => types,
        Err(_) => return oops(),
    };
    let body = match &conn {
        Some(conn) => connected_markup(conn, &s.origin, &typed, &types),
        None if s.seal.is_none() => crate::email_ui::needs_secret(NOT_HERE, true),
        None => html! { (connect_form(kind, &typed)) (move_card()) },
    };
    let body = html! {
        @if saved.is_some() && conn.is_some() { p.notice role="status" { "Saved." } }
        @if saved == Some("removed") && conn.is_none() { p.notice role="status" { "Texts removed." } }
        (body)
        section.card.section {
            div.section-head { h2.t-section { "Team alerts" } }
            p { "A workflow can text your own people. Add their mobile numbers first." }
            div { a.btn href="/settings/alerts" { "Team mobile numbers" } }
        }
    };
    (status, page(me, h, body)).into_response()
}

pub async fn texts_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<PickQuery>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let kind = picked(q.provider.as_deref());
    let saved = q.saved.as_deref();
    render(&s, &me, &h, kind, Typed::default(), StatusCode::OK, saved).await
}

/// The secret for a provider from a post; refuses a missing or odd one.
fn secret_of(
    kind: &str,
    f: &HashMap<String, String>,
) -> Result<Value, (&'static str, &'static str)> {
    let (name, _, field) = key_field(kind);
    let v = f.get(name).map_or("", |v| v.trim());
    if !key_ok(v) {
        return Err((name, "Paste the key."));
    }
    Ok(json!({ field: v }))
}

/// The sending number from the picker, or typed instead.
fn number_of(f: &HashMap<String, String>) -> Result<String, (&'static str, &'static str)> {
    let picked = f.get("number").map_or(String::new(), |v| clean(v));
    let typed = f.get("typed_number").map_or(String::new(), |v| clean(v));
    let raw = if typed.is_empty() { picked } else { typed };
    match typed_phone(&raw) {
        Ok(Some(n)) if texts::textable(&n) => Ok(n),
        _ => Err((
            "number",
            "Use your US or Canadian texting number, like +1 415 555 0123.",
        )),
    }
}

/// Twilio account ids are AC and 32 hex characters.
pub(crate) fn account_ok(account: &str) -> bool {
    account.len() == 34
        && account.starts_with("AC")
        && account[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Telnyx public keys are 32 bytes, base64.
fn settings_of(
    kind: &str,
    f: &HashMap<String, String>,
    old: Option<&Value>,
) -> Result<Value, (&'static str, &'static str)> {
    let get = |k: &str| f.get(k).map_or(String::new(), |v| clean(v));
    let mut settings = old
        .cloned()
        .unwrap_or_else(|| json!({ "hookManual": false, "callHookManual": false }));
    if kind == "twilio" {
        let account = get("account");
        if !account_ok(&account) {
            return Err(("account", "Check the Account SID."));
        }
        settings["account"] = account.into();
    } else {
        use base64::Engine;
        let key = get("public_key");
        let ok = base64::engine::general_purpose::STANDARD
            .decode(&key)
            .ok()
            .and_then(|k| <[u8; 32]>::try_from(k).ok())
            .and_then(|k| ed25519_dalek::VerifyingKey::from_bytes(&k).ok())
            .is_some_and(|k| !k.is_weak());
        if !ok {
            return Err(("public_key", "Check the public key."));
        }
        settings["publicKey"] = key.into();
    }
    settings["hookManual"] = true.into();
    settings["callHookManual"] = true.into();
    settings["callStatusElsewhere"] = false.into();
    Ok(settings)
}

fn check_problem(e: email::ProviderError) -> (&'static str, &'static str) {
    match e {
        email::ProviderError::BadKey => ("key", "That key didn't work."),
        email::ProviderError::Permanent("unknown_number") => {
            ("number", "That number isn't in this account.")
        }
        _ => ("", "Your provider couldn't be reached. Try again."),
    }
}

/// Checks the key and the number, off the async threads, at the provider's fixed host.
async fn check(
    s: &Arc<AppState>,
    kind: &str,
    settings: &Value,
    secret: &Value,
) -> Result<(), (&'static str, &'static str)> {
    let Some(p) = texts::provider(kind, settings, secret, &s.endpoints) else {
        return Err(("", "Pick a provider."));
    };
    match tokio::task::spawn_blocking(move || p.check()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(check_problem(e)),
        Err(_) => Err(("", "Your provider couldn't be reached. Try again.")),
    }
}

async fn set_up(s: &Arc<AppState>, id: i64, kind: &str, settings: Value, secret: Value, key: &str) {
    let Some(p) = texts::provider(kind, &settings, &secret, &s.endpoints) else {
        return;
    };
    let url = hook_url(&s.origin, key);
    let call_url = call_hook_url(&s.origin, key);
    let done = tokio::task::spawn_blocking(move || p.set_up(&url, &call_url))
        .await
        .ok()
        .and_then(Result::ok);
    let texts_manual = done.as_ref().is_none_or(|done| !done.texts_automatic);
    let calls_manual = done.as_ref().is_none_or(|done| !done.calls_automatic);
    let status_elsewhere = done.as_ref().is_some_and(|done| done.call_status_elsewhere);
    let _ =
        s.db.call(move |c| {
            email::set_setting(c, id, "hookManual", texts_manual.into())?;
            email::set_setting(c, id, "callHookManual", calls_manual.into())?;
            email::set_setting(c, id, "callStatusElsewhere", status_elsewhere.into())
        })
        .await;
}

const RESTORE_FAILED: &str =
    "Twilio would not restore the old call setup. The saved setup is still here; try again.";
const RESTORE_KEY: &str = "Paste the key again before HighWest can restore the old call setup.";
const CHANGE_KEY: &str = "Paste the key again before HighWest can change this number's call setup.";
const MISSING_SAVED: &str =
    "The saved call setup is missing, so HighWest can't put the number back as it was.";

/// Writes the connection's whole settings object and the audit line with it. The saved voice
/// routing's only durable copy is in those settings, so callers order provider writes carefully.
fn save_call_settings(
    c: &rusqlite::Connection,
    id: i64,
    settings: &Value,
    actor: &str,
    action: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let changed = tx.execute(
        "UPDATE connections SET settings = ?1, updated_at = ?2 WHERE id = ?3 AND state != 'removed'",
        params![settings.to_string(), now, id],
    )? == 1;
    if changed {
        crate::db::activity(&tx, actor, action, &format!("connection:{id}"), "", now)?;
    }
    tx.commit()?;
    Ok(changed)
}

/// Restores the saved voice routing if this connection has one. `Ok(false)` means there was
/// nothing to restore. A refusal changes no settings, so the saved copy is never lost.
async fn restore_saved_voice(
    s: &Arc<AppState>,
    conn: &Conn,
    secret: Option<Value>,
) -> Result<bool, &'static str> {
    let has_calls = !conn.settings["calls"].is_null();
    let Some(saved) = texts::saved_voice(&conn.settings) else {
        return if has_calls {
            Err(MISSING_SAVED)
        } else {
            Ok(false)
        };
    };
    if conn.provider != "twilio" {
        return Err("Not available for Telnyx numbers.");
    }
    let Some(secret) = secret else {
        return Err(RESTORE_KEY);
    };
    let Some(p) = texts::provider(&conn.provider, &conn.settings, &secret, &s.endpoints) else {
        return Err(RESTORE_FAILED);
    };
    match tokio::task::spawn_blocking(move || p.restore_voice(&saved)).await {
        Ok(Ok(())) => Ok(true),
        _ => Err(RESTORE_FAILED),
    }
}

fn forward_phone_of(f: &HashMap<String, String>) -> Result<String, (&'static str, &'static str)> {
    let raw = f.get("forward_phone").map_or(String::new(), |v| clean(v));
    match typed_phone(&raw) {
        Ok(Some(n)) if texts::textable(&n) => Ok(n),
        _ => Err((
            "forward_phone",
            "Use a US or Canadian phone number, like +1 415 555 0123.",
        )),
    }
}

/// The receptionist's own words, voice and person, each only when given.
fn receptionist_extras(
    f: &HashMap<String, String>,
    own: Option<&str>,
) -> Result<Vec<(&'static str, serde_json::Value)>, (&'static str, &'static str)> {
    let text = |k: &str| crate::web::clean_note(f.get(k).map_or("", String::as_str));
    let mut out = Vec::new();
    let greeting = text("greeting").replace('\n', " ");
    if greeting.chars().count() > texts::GREETING_MAX {
        return Err(("greeting", "Keep the greeting to 300 characters."));
    }
    if !greeting.is_empty() {
        if !crate::cx::says_it_is_a_machine(&greeting) || crate::cx::claims_human(&greeting) {
            return Err((
                "greeting",
                "Say in the greeting that this is an automated assistant.",
            ));
        }
        out.push(("greeting", greeting.into()));
    }
    let instructions = text("instructions");
    if instructions.chars().count() > texts::INSTRUCTIONS_MAX {
        return Err((
            "instructions",
            "Keep how to handle calls to 2,000 characters.",
        ));
    }
    if !instructions.is_empty() {
        out.push(("instructions", instructions.into()));
    }
    let voice = f.get("voice").map_or("", String::as_str);
    if !voice.is_empty() {
        if !texts::CALL_VOICES.iter().any(|v| v.id == voice) {
            return Err(("voice", "Pick a voice."));
        }
        out.push(("voice", voice.into()));
    }
    let phone = f.get("person_phone").map_or(String::new(), |v| clean(v));
    if !phone.is_empty() {
        match typed_phone(&phone) {
            Ok(Some(n)) if own == Some(n.as_str()) => {
                return Err((
                    "person_phone",
                    "Use a different phone from the texting number.",
                ));
            }
            Ok(Some(n)) if texts::textable(&n) => out.push(("transferTo", n.into())),
            _ => {
                return Err((
                    "person_phone",
                    "Use a US or Canadian phone number, like +1 415 555 0123.",
                ));
            }
        }
    }
    Ok(out)
}

fn ring_seconds_of(f: &HashMap<String, String>) -> Result<u32, (&'static str, &'static str)> {
    let raw = f.get("ring_seconds").map_or(String::new(), |v| clean(v));
    let seconds = if raw.is_empty() {
        Some(20)
    } else {
        raw.parse::<u32>().ok()
    };
    match seconds {
        Some(n) if (10..=40).contains(&n) => Ok(n),
        _ => Err(("ring_seconds", "Use a ring time from 10 to 40 seconds.")),
    }
}

fn voice_problem(e: email::ProviderError) -> (&'static str, &'static str) {
    match e {
        email::ProviderError::Permanent("trunked") => (
            "",
            "A SIP trunk answers this number in Twilio, so HighWest can't take over its calls.",
        ),
        email::ProviderError::Permanent("unknown_number") => {
            ("", "That number isn't in this Twilio account.")
        }
        _ => (
            "",
            "Twilio wouldn't change this number's call setup. Nothing was saved; try again.",
        ),
    }
}

/// What pointing a calls mode at HighWest came to.
enum Pointed {
    Done,
    /// The connection went meanwhile; nothing was written.
    Gone,
    /// The database would not answer.
    Oops,
    Refused(&'static str, &'static str),
}

/// Writes `calls` into the connection's settings (its saved copy of the old routing filled in
/// here) and points the number's voice routing at HighWest. A mode already on holds the one
/// saved copy, which switching between modes never reads again or overwrites. A failure after
/// the settings write puts the routing just read back and rolls the settings back, so the copy
/// is never lost; a mode already on keeps its routing, which never moved.
async fn point_calls_here(
    s: &Arc<AppState>,
    conn: &Conn,
    secret: Option<Value>,
    mut calls: Value,
    actor: &str,
) -> Pointed {
    let Some(secret_value) = secret else {
        return Pointed::Refused("", CHANGE_KEY);
    };
    let Some(p) = texts::provider(&conn.provider, &conn.settings, &secret_value, &s.endpoints)
    else {
        return Pointed::Refused("", "Pick a provider.");
    };
    let already_answering = texts::calls_answered(&conn.settings);
    let voice_url = call_hook_url(&s.origin, &conn.key);
    let p: Arc<dyn texts::TextProvider> = Arc::from(p);
    let saved_voice = if already_answering {
        match texts::saved_voice(&conn.settings) {
            Some(saved) => saved,
            None => return Pointed::Refused("", MISSING_SAVED),
        }
    } else {
        let reader = p.clone();
        match tokio::task::spawn_blocking(move || reader.read_voice()).await {
            Ok(Ok(saved)) => saved,
            Ok(Err(e)) => {
                let (field, message) = voice_problem(e);
                return Pointed::Refused(field, message);
            }
            Err(_) => {
                return Pointed::Refused(
                    "",
                    "Twilio wouldn't read this number's call setup. Nothing was saved; try again.",
                );
            }
        }
    };

    // The saved routing is durable before HighWest asks Twilio to point the number here.
    // If the database will not take it, the provider is never touched.
    calls["savedVoice"] = saved_voice.to_settings();
    let previous_settings = conn.settings.clone();
    let mut settings = conn.settings.clone();
    settings["calls"] = calls;
    let id = conn.id;
    let action = if already_answering {
        "changed call answering"
    } else {
        "turned on call answering"
    };
    let write_settings = settings.clone();
    let write_actor = actor.to_owned();
    let saved = s
        .db
        .call(move |c| save_call_settings(c, id, &write_settings, &write_actor, action, now_ms()))
        .await;
    match saved {
        Ok(true) => {}
        Ok(false) => return Pointed::Gone,
        Err(_) => return Pointed::Oops,
    }

    let expected_voice = voice_url.clone();
    let writer = p.clone();
    let pointed = tokio::task::spawn_blocking(move || writer.point_voice(&voice_url)).await;
    let mut problem = match pointed {
        Ok(Ok(())) => None,
        Ok(Err(email::ProviderError::Permanent("trunked"))) => Some((
            "",
            "A SIP trunk answers this number in Twilio, so HighWest can't take over its calls.",
        )),
        Ok(Err(email::ProviderError::Permanent("unknown_number"))) => {
            Some(("", "That number isn't in this Twilio account."))
        }
        Ok(Err(_)) | Err(_) => Some((
            "",
            "Twilio wouldn't change this number's call setup. The old call setup is safe; try again.",
        )),
    };
    if problem.is_none() {
        // A TwiML application supersedes the voice address whether or not Twilio's
        // answer admits that clearing it failed. Read the number back before saying
        // the mode is on.
        let checker = p.clone();
        let expected = expected_voice.clone();
        let effective = match tokio::task::spawn_blocking(move || {
            checker.read_voice().map(|now| {
                now.voice_url.as_deref() == Some(expected.as_str())
                    && now
                        .voice_method
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case("POST"))
                    && matches!(now.voice_application_sid.as_deref(), None | Some(""))
            })
        })
        .await
        {
            Ok(Ok(effective)) => effective,
            _ => false,
        };
        if !effective {
            problem = Some((
                "",
                "Twilio did not leave this number pointed at HighWest. The old call setup is safe; try again.",
            ));
        }
    }
    if let Some(problem) = problem {
        // A failed write can still have reached Twilio. Put the routing we just read back;
        // only when that succeeds is it safe for the settings to forget the copy again.
        if !already_answering {
            let restorer = p.clone();
            let restore = saved_voice.clone();
            let restored = matches!(
                tokio::task::spawn_blocking(move || restorer.restore_voice(&restore)).await,
                Ok(Ok(()))
            );
            if restored {
                let rollback_settings = previous_settings.clone();
                let rollback_actor = actor.to_owned();
                let _ =
                    s.db.call(move |c| {
                        save_call_settings(
                            c,
                            id,
                            &rollback_settings,
                            &rollback_actor,
                            "could not turn on call answering",
                            now_ms(),
                        )
                    })
                    .await;
            }
        }
        return Pointed::Refused(problem.0, problem.1);
    }
    Pointed::Done
}

/// Saves the Calls mode. Turning answering on first saves what Twilio had, then points the
/// number here; turning it off writes that saved routing back before the settings forget it.
pub async fn save_calls(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Some((conn, secret)) = (match load_with_secret(&s).await {
        Ok(found) => found,
        Err(_) => return oops(),
    }) else {
        return Redirect::to("/settings/texts").into_response();
    };
    let kind = conn.provider.clone();
    let refuse = |problem, status| {
        let s = s.clone();
        let (me, h, f, kind) = (&me, &h, &f, kind.clone());
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            render(&s, me, h, &kind, typed, status, None).await
        }
    };
    if conn.provider != "twilio" {
        return refuse(
            ("", "Not available for Telnyx numbers."),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let mode = f.get("call_mode").map_or("", String::as_str);
    let actor = format!("person:{}", me.email);
    match mode {
        "off" => {
            if conn.settings["calls"].is_null() {
                return Redirect::to("/settings/texts?saved=calls").into_response();
            }
            if let Err(message) = restore_saved_voice(&s, &conn, secret).await {
                return refuse(("", message), StatusCode::UNPROCESSABLE_ENTITY).await;
            }
            let mut settings = conn.settings.clone();
            if let Some(o) = settings.as_object_mut() {
                o.remove("calls");
            }
            let id = conn.id;
            let saved =
                s.db.call(move |c| {
                    save_call_settings(
                        c,
                        id,
                        &settings,
                        &actor,
                        "turned off call answering",
                        now_ms(),
                    )
                })
                .await;
            match saved {
                Ok(_) => Redirect::to("/settings/texts?saved=calls").into_response(),
                Err(_) => oops(),
            }
        }
        "forward" => {
            let phone = match forward_phone_of(&f) {
                Ok(phone) => phone,
                Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
            };
            if conn.settings["number"].as_str() == Some(phone.as_str()) {
                // Forwarding a number to itself would ring HighWest's own answer again.
                return refuse(
                    (
                        "forward_phone",
                        "Use a different phone from the texting number.",
                    ),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .await;
            }
            let ring_seconds = match ring_seconds_of(&f) {
                Ok(n) => n,
                Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
            };
            let calls = json!({
                "mode": "forward",
                "forwardTo": phone,
                "ringSeconds": ring_seconds,
            });
            match point_calls_here(&s, &conn, secret, calls, &actor).await {
                Pointed::Done => Redirect::to("/settings/texts?saved=calls").into_response(),
                Pointed::Gone => Redirect::to("/settings/texts").into_response(),
                Pointed::Oops => oops(),
                Pointed::Refused(field, message) => {
                    refuse((field, message), StatusCode::UNPROCESSABLE_ENTITY).await
                }
            }
        }
        "receptionist" => {
            let raw_type = f.get("booking_type").map_or("", String::as_str).trim();
            let wanted_type: Option<i64> = if matches!(raw_type, "" | "none") {
                None
            } else {
                match raw_type.parse() {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return refuse(
                            ("booking_type", "Pick a booking type."),
                            StatusCode::UNPROCESSABLE_ENTITY,
                        )
                        .await;
                    }
                }
            };
            let seal = s.seal.clone();
            let checked =
                s.db.call(move |c| {
                    let key_there = crate::cx::open_key(c, seal.as_ref())?.is_some();
                    let types = crate::calendar::booking_types(c)?
                        .into_iter()
                        .filter(|t| t.fields.enabled && t.staffed)
                        .collect::<Vec<_>>();
                    Ok((key_there, types))
                })
                .await;
            let (key_there, types) = match checked {
                Ok(found) => found,
                Err(_) => return oops(),
            };
            if !key_there {
                return refuse(
                    (
                        "",
                        "The AI receptionist needs an OpenRouter key. Set one up in Settings, Cx Agent first.",
                    ),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .await;
            }
            // Nothing sent is the only booking type when there is just one, messages only
            // otherwise; "none" is always messages only. A picked type must be one HighWest can still book.
            let booking_type = match wanted_type {
                Some(id) if types.iter().any(|t| t.id == id) => Some(id),
                Some(_) => {
                    return refuse(
                        (
                            "booking_type",
                            "That booking type is off or has nobody to take it. Pick another.",
                        ),
                        StatusCode::UNPROCESSABLE_ENTITY,
                    )
                    .await;
                }
                None if raw_type.is_empty() && types.len() == 1 => Some(types[0].id),
                None => None,
            };
            let extras = match receptionist_extras(&f, conn.settings["number"].as_str()) {
                Ok(extras) => extras,
                Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
            };
            let mut calls = json!({ "mode": "receptionist" });
            for (name, value) in extras {
                calls[name] = value;
            }
            if let Some(id) = booking_type {
                calls["bookingType"] = id.into();
            }
            match point_calls_here(&s, &conn, secret, calls, &actor).await {
                Pointed::Done => Redirect::to("/settings/texts?saved=calls").into_response(),
                Pointed::Gone => Redirect::to("/settings/texts").into_response(),
                Pointed::Oops => oops(),
                Pointed::Refused(field, message) => {
                    refuse((field, message), StatusCode::UNPROCESSABLE_ENTITY).await
                }
            }
        }
        _ => {
            refuse(
                ("call_mode", "Pick a calls mode."),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
    }
}

/// Ten minutes is long enough to choose; a restart or a later post simply asks again.
const PENDING_KEEP_MS: i64 = 10 * 60_000;

fn pending_aad(token: &str) -> String {
    format!("text-connect:{token}")
}

fn number_picker(kind: &str, token: &str, numbers: &[String], typed: &Typed) -> Markup {
    html! {
        (problem_notice(typed))
        section.card.section {
            div.section-head {
                h2.t-section { "Choose your number" }
                span.t-meta { (provider_name(kind)) }
            }
            form.stack-sm method="post" action="/settings/texts" {
                input type="hidden" name="pending" value=(token);
                input type="hidden" name="provider" value=(kind);
                @if numbers.is_empty() {
                    p { "No texting numbers came back from this account. Type the number instead." }
                } @else {
                    div.field {
                        label for="number" { "Phone number" }
                        select.input.mono id="number" name="number" {
                            option value="" { "Choose a number" }
                            @for n in numbers {
                                option value=(n) { (shown_phone(n)) }
                            }
                        }
                    }
                }
                div.field {
                    label for="typed_number" { @if numbers.is_empty() { "Phone number" } @else { "Or type it" } }
                    input.input.mono id="typed_number" name="typed_number" type="tel" autocomplete="off" maxlength="40";
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Connect texts" }
                    a.btn href="/settings/texts" { "Cancel" }
                }
            }
        }
    }
}

/// Lists the account's numbers after its keys are entered. The keys are sealed in memory under
/// the one-time token in the answer; they are never written into the page or the database.
pub async fn numbers(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let kind = picked(f.get("provider").map(String::as_str));
    let refuse = |problem, status| {
        let s = s.clone();
        let (me, h, f) = (&me, &h, &f);
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            render(&s, me, h, kind, typed, status, None).await
        }
    };
    let Some(seal) = s.seal.clone() else {
        return refuse(("", NOT_HERE), StatusCode::CONFLICT).await;
    };
    match load(&s).await {
        Ok(Some(_)) => return Redirect::to("/settings/texts").into_response(),
        Ok(None) => {}
        Err(_) => return oops(),
    }
    let settings = match settings_of(kind, &f, None) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    let secret = match secret_of(kind, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    let Some(p) = texts::provider(kind, &settings, &secret, &s.endpoints) else {
        return refuse(("", "Pick a provider."), StatusCode::UNPROCESSABLE_ENTITY).await;
    };
    let listed = match tokio::task::spawn_blocking(move || p.numbers()).await {
        Ok(Ok(numbers)) => numbers,
        Ok(Err(e)) => {
            return refuse(check_problem(e), StatusCode::UNPROCESSABLE_ENTITY).await;
        }
        Err(_) => {
            return refuse(
                ("", "Your provider couldn't be reached. Try again."),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }
    };
    let token = crate::inbox::random_key();
    let pending = texts::PendingTextConnection {
        provider: kind.to_owned(),
        settings,
        secret_sealed: seal.seal_as(&pending_aad(&token), secret.to_string().as_bytes()),
        numbers: listed.clone(),
        actor: format!("person:{}", me.email),
        at: now_ms(),
    };
    {
        let Ok(mut map) = s.pending_texts.lock() else {
            return oops();
        };
        let now = now_ms();
        map.retain(|_, p| now.saturating_sub(p.at) <= PENDING_KEEP_MS);
        map.insert(token.clone(), pending);
    }
    (
        StatusCode::OK,
        page(
            &me,
            &h,
            number_picker(kind, &token, &listed, &Typed::default()),
        ),
    )
        .into_response()
}

/// The provider and numbers of a choice still held for this person, without taking it.
fn held_choice(s: &AppState, token: &str, actor: &str) -> Option<(&'static str, Vec<String>)> {
    let map = s.pending_texts.lock().ok()?;
    let p = map
        .get(token)
        .filter(|p| p.actor == actor && now_ms().saturating_sub(p.at) <= PENDING_KEEP_MS)?;
    Some((picked(Some(p.provider.as_str())), p.numbers.clone()))
}

fn take_pending(s: &AppState, token: &str, actor: &str) -> Option<texts::PendingTextConnection> {
    let mut map = s.pending_texts.lock().ok()?;
    let now = now_ms();
    map.retain(|_, p| now.saturating_sub(p.at) <= PENDING_KEEP_MS);
    let pending = map.remove(token)?;
    (pending.actor == actor).then_some(pending)
}

pub async fn connect(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let kind = picked(f.get("provider").map(String::as_str));
    let refuse = |problem, status| {
        let s = s.clone();
        let (me, h, f) = (&me, &h, &f);
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            render(&s, me, h, kind, typed, status, None).await
        }
    };
    let Some(seal) = s.seal.clone() else {
        return refuse(("", NOT_HERE), StatusCode::CONFLICT).await;
    };
    let actor = format!("person:{}", me.email);
    let token = f.get("pending").map_or(String::new(), |v| clean(v));
    // Before the held keys are taken, so a missed pick shows the same choice again.
    let number = match number_of(&f) {
        Ok(n) => n,
        Err(p) => {
            if let Some((kind, numbers)) = held_choice(&s, &token, &actor) {
                let typed = Typed {
                    problem: Some(p),
                    fields: None,
                };
                let picker = number_picker(kind, &token, &numbers, &typed);
                return (StatusCode::UNPROCESSABLE_ENTITY, page(&me, &h, picker)).into_response();
            }
            return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
    };
    let (kind, mut settings, secret) = if token.is_empty() {
        let settings = match settings_of(kind, &f, None) {
            Ok(v) => v,
            Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
        };
        let secret = match secret_of(kind, &f) {
            Ok(v) => v,
            Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
        };
        (kind, settings, secret)
    } else {
        let Some(pending) = take_pending(&s, &token, &actor) else {
            return refuse(
                ("", "Find the numbers again; this choice is no longer held."),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        };
        let kind = match pending.provider.as_str() {
            "telnyx" => "telnyx",
            _ => "twilio",
        };
        let secret = seal
            .unseal_as(&pending_aad(&token), &pending.secret_sealed)
            .and_then(|plain| serde_json::from_slice::<Value>(&plain).ok());
        let Some(secret) = secret else {
            return refuse(
                ("", "Find the numbers again; this choice is no longer held."),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        };
        (kind, pending.settings, secret)
    };
    settings["number"] = number.into();
    if let Err(p) = check(&s, kind, &settings, &secret).await {
        return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let (st, se) = (settings.clone(), secret.clone());
    let saved =
        s.db.call(move |c| {
            let saved = email::save_new(c, "text", kind, &st, &se, &seal, &actor, now_ms())?;
            Ok(match saved {
                email::Saved::Yes(id) => Some((id, email::active(c, "text")?.map(|c| c.key))),
                email::Saved::Taken => None,
            })
        })
        .await;
    match saved {
        Ok(Some((id, Some(key)))) => {
            // Known from the start, so a stranger's guesses can't turn its first post away.
            s.known.set(crate::inbox::Class::Hook, &key, true);
            s.known.set(crate::inbox::Class::Call, &key, true);
            set_up(&s, id, kind, settings, secret, &key).await;
            Redirect::to("/settings/texts?saved=1").into_response()
        }
        Ok(_) => refuse(("", "Texts are already connected."), StatusCode::CONFLICT).await,
        Err(_) => oops(),
    }
}

pub async fn replace_key(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Some(seal): Option<SealKey> = s.seal.clone() else {
        return bare(StatusCode::CONFLICT, NOT_HERE);
    };
    let conn = match load(&s).await {
        Ok(Some(conn)) => conn,
        Ok(None) => return Redirect::to("/settings/texts").into_response(),
        Err(_) => return oops(),
    };
    let refuse = |problem| {
        let s = s.clone();
        let (me, h, f, kind) = (&me, &h, &f, conn.provider.clone());
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            render(&s, me, h, &kind, typed, status, None).await
        }
    };
    // The number stays; the key, and the account or public key that go with it, are new.
    let settings = match settings_of(&conn.provider, &f, Some(&conn.settings)) {
        Ok(v) => v,
        Err(p) => return refuse(p).await,
    };
    let secret = match secret_of(&conn.provider, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p).await,
    };
    if let Err(p) = check(&s, &conn.provider, &settings, &secret).await {
        return refuse(p).await;
    }
    let actor = format!("person:{}", me.email);
    let (id, st, se) = (conn.id, settings.clone(), secret.clone());
    match s
        .db
        .call(move |c| email::save_key(c, id, &st, &se, &seal, &actor, now_ms()))
        .await
    {
        Ok(true) => {
            set_up(&s, id, &conn.provider, settings, secret, &conn.key).await;
            Redirect::to("/settings/texts").into_response()
        }
        Ok(false) => Redirect::to("/settings/texts").into_response(),
        Err(_) => oops(),
    }
}

pub async fn remove_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let conn = match load(&s).await {
        Ok(Some(conn)) => conn,
        Ok(None) => return Redirect::to("/settings/texts").into_response(),
        Err(_) => return oops(),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Remove texts" } }
            form.stack method="post" action="/settings/texts/remove" {
                p { "HighWest forgets the " (provider_name(&conn.provider)) " key and stops sending texts. Texts already sent and opt-outs are kept." }
                @if texts::forwarding(&conn.settings).is_some() {
                    p { "The number's saved call setup is restored before texts are removed. If that fails, nothing is removed." }
                }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Remove texts" }
                    a.btn href="/settings/texts" { "Cancel" }
                }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        "/settings/texts",
        "Remove texts",
        &[
            ("Settings", "/settings"),
            ("Texts", "/settings/texts"),
            ("Remove", ""),
        ],
        body,
    )
    .into_response()
}

pub async fn remove(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Some((conn, secret)) = (match load_with_secret(&s).await {
        Ok(found) => found,
        Err(_) => return oops(),
    }) else {
        return Redirect::to("/settings/texts").into_response();
    };
    // HighWest cannot forget the only copy of the routing it has to put back. Restore first,
    // and leave the connection in place if Twilio refuses it.
    if let Err(message) = restore_saved_voice(&s, &conn, secret).await {
        let typed = Typed {
            problem: Some(("", message)),
            fields: None,
        };
        return render(
            &s,
            &me,
            &h,
            &conn.provider,
            typed,
            StatusCode::CONFLICT,
            None,
        )
        .await;
    }
    let actor = format!("person:{}", me.email);
    match s
        .db
        .call(move |c| email::remove(c, "text", &actor, now_ms()))
        .await
    {
        Ok(_) => Redirect::to("/settings/texts?saved=removed").into_response(),
        Err(_) => oops(),
    }
}
