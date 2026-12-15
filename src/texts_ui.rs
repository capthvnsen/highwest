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
                input.input.mono id="number" name="number" type="tel" required autocomplete="off" maxlength="40" value=(typed.get("number")) aria-invalid=[typed.bad("number")];
            }
            div.form-actions { button.btn.btn-primary type="submit" { "Connect texts" } }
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
        @let manual = conn.settings["hookManual"] != false;
        details.card.note-box open[manual] {
            summary { "Address for your provider" }
            @if manual {
                div { "Paste this address where your provider sends incoming texts." }
            } @else {
                div.t-meta { "HighWest gave your provider this address. If incoming texts don't arrive, paste it there yourself." }
            }
            input.input.mono id="hook" type="text" readonly value=(hook_url(origin, &conn.key)) aria-label="Address for your provider";
            div { button.btn.btn-sm type="button" data-copy="hook" hidden { "Copy" } }
        }
        @if conn.provider == "telnyx" {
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
        None => connect_form(kind, &typed),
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

/// Twilio account ids are AC and 32 hex characters; Telnyx public keys are 32 bytes, base64.
fn settings_of(
    kind: &str,
    f: &HashMap<String, String>,
    old: Option<&Value>,
) -> Result<Value, (&'static str, &'static str)> {
    let get = |k: &str| f.get(k).map_or(String::new(), |v| clean(v));
    let mut settings = old
        .cloned()
        .unwrap_or_else(|| json!({ "hookManual": false }));
    if old.is_none() {
        let number = match typed_phone(&get("number")) {
            Ok(Some(n)) if texts::textable(&n) => n,
            _ => {
                return Err((
                    "number",
                    "Use your US or Canadian texting number, like +1 415 555 0123.",
                ));
            }
        };
        settings["number"] = number.into();
    }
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
    let automatic = tokio::task::spawn_blocking(move || p.set_up(&url))
        .await
        .is_ok_and(|r| r.is_ok_and(|done| done.automatic));
    let _ =
        s.db.call(move |c| email::set_setting(c, id, "hookManual", (!automatic).into()))
            .await;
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
    let settings = match settings_of(kind, &f, None) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    let secret = match secret_of(kind, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    if let Err(p) = check(&s, kind, &settings, &secret).await {
        return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let actor = format!("person:{}", me.email);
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
