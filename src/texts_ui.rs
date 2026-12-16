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
        _ => ("auth_token", "Auth key", "authToken"),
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

/// How to keep a number the business already uses, in the one place those providers are named.
fn keep_number_card() -> Markup {
    html! {
        section.card.section id="keep-number" {
            div.section-head { h2.t-section { "Keep your current number" } }
            p { "If it is already in your own Twilio or Telnyx account, connect that account and pick it; no move is needed." }
            p { "If it is in GoHighLevel or LeadConnector Phone, ask the current provider for the account number and any port-out PIN, the exact account name and service address, a recent bill or Customer Service Record, and its port-out instructions. For a move from LeadConnector Phone to Twilio, GoHighLevel says its support coordinates the move. Otherwise open a port request with Twilio or Telnyx and sign its Letter of Authorization." }
            p { "Keep the old service active until the move completes; texting and calling stay with the old provider until then. Twilio says standard US ports usually take 5–15 days once the needed information is in, longer after a rejection. Telnyx estimates 7 business days for a simple US port, and 15 business days or more for a non-simple one." }
            div {
                a href="https://www.twilio.com/docs/numbers-and-senders/port-host" target="_blank" rel="noopener noreferrer" { "Twilio porting guide" }
                " · "
                a href="https://support.telnyx.com/en/articles/1130630-porting-policy-procedure" target="_blank" rel="noopener noreferrer" { "Telnyx porting guide" }
            }
        }
    }
}

fn connected_markup(conn: &Conn, origin: &str, typed: &Typed) -> Markup {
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
            p.t-meta { "HighWest never changes how this number's voice calls are routed. It uses Twilio's final call-status reports for missed calls, and sets the report address only when it is empty or already HighWest's; only a final busy or no-answer status is a missed call." }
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

/// Loads the text connection, marking it as needing attention when its key no longer opens.
async fn load(s: &Arc<AppState>) -> Result<Option<Conn>, crate::db::DbError> {
    let seal = s.seal.clone();
    s.db.call(move |c| {
        let Some(mut conn) = email::active(c, "text")? else {
            return Ok(None);
        };
        email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
        Ok(Some(conn))
    })
    .await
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
    let body = match &conn {
        Some(conn) => connected_markup(conn, &s.origin, &typed),
        None if s.seal.is_none() => html! { div.state { h2.t-section { (NOT_HERE) } } },
        None => html! { (connect_form(kind, &typed)) (keep_number_card()) },
    };
    let body = html! {
        @if saved.is_some() && conn.is_some() { p.notice role="status" { "Saved." } }
        @if saved == Some("removed") && conn.is_none() { p.notice role="status" { "Texts removed." } }
        (body)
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

/// Twilio account ids are AC and 32 hex characters; Telnyx public keys are 32 bytes, base64.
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
        let ok = account.len() == 34
            && account.starts_with("AC")
            && account[2..].bytes().all(|b| b.is_ascii_hexdigit());
        if !ok {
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

pub async fn remove(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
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
