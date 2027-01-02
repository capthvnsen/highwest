use crate::auth::{Checked, Need, Person, need_for};
use crate::db::{
    self, Added, Contact, ContactFilter, DealUpdate, DealWrite, MoveResult, NewContact, TaskWrite,
    UpdateResult,
};
use crate::{AppState, assets, engine, fields, now_ms, time};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Form, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use maud::{DOCTYPE, Markup, html};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

type S = State<Arc<AppState>>;

pub(crate) const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Security headers on every answer, and a log line with no personal data in it.
pub async fn frame(State(s): S, req: Request, next: Next) -> Response {
    let t = Instant::now();
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .or_else(|| crate::public::route(req.uri().path()).map(str::to_owned));
    // A person's browser asking for a page, by the address bar or a reload.
    let asked = (method == Method::GET
        && need_for(req.uri().path()) == Need::Person
        && req
            .headers()
            .get(header::ACCEPT)
            .is_some_and(|v| v.to_str().is_ok_and(|v| v.contains("text/html"))))
    .then(|| req.uri().path().to_owned());
    let mut res = next.run(req).await;
    // A form's own address has no page of its own: the one above it has.
    if res.status() == StatusCode::METHOD_NOT_ALLOWED
        && let Some(path) = &asked
    {
        let up = path.rsplit_once('/').map_or("", |(up, _)| up);
        res = Redirect::to(if up.is_empty() { "/" } else { up }).into_response();
    }
    // axum's own refusals (body too large, unreadable form) answer in developer text.
    let plain = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/plain"));
    if res.status().is_client_error() && plain {
        let msg = match res.status() {
            StatusCode::PAYLOAD_TOO_LARGE => "That's too much to send at once.",
            _ => "That couldn't be read. Try again.",
        };
        res = bare(res.status(), msg);
    }
    let h = res.headers_mut();
    // The public pages bring their own, tighter one.
    h.entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(CSP));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // A booking page's address can hold a manage link, and the address Google returns to holds
    // its code: no other address, not even the app's own, is told more than where HighWest is.
    // `no-referrer` would also blank the `Origin` their own posts are checked by.
    let private = route
        .as_deref()
        .is_some_and(|r| r.starts_with("/b/") || r == "/calendar/google/return");
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static(if private {
            "strict-origin"
        } else {
            "same-origin"
        }),
    );
    // hw.js uses this app-only marker to tell a followed save redirect from a sign-in page.
    h.insert("x-highwest", HeaderValue::from_static("1"));
    if s.log {
        eprintln!(
            "{method} {} {} {}us",
            route.as_deref().unwrap_or("-"),
            res.status().as_u16(),
            t.elapsed().as_micros()
        );
    }
    res
}

/// Every request but /healthz carries a statement of the kind its path takes.
pub async fn guard(State(s): S, mut req: Request, next: Next) -> Response {
    let need = need_for(req.uri().path());
    if matches!(need, Need::Nothing | Need::Key) {
        return next.run(req).await;
    }
    let now = now_ms() / 1000;
    let built_in = s.statements.built_in() && need == Need::Person;
    if built_in && crate::sign_in::public(req.uri().path()) {
        return next.run(req).await;
    }
    let mut again = None;
    let checked = if built_in {
        match crate::sign_in::person(&s, req.headers()).await {
            Ok(found) => found.map(|(person, cookie)| {
                again = cookie;
                Checked {
                    person: Some(person),
                    platform: None,
                    once: None,
                    bucket: None,
                }
            }),
            Err(_) => return oops(),
        }
    } else {
        let token = req
            .headers()
            .get("x-tent-identity")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        match token {
            Some(t) => s.statements.check(&t, need, now).await,
            None => None,
        }
    };
    let Some(checked) = checked else {
        if built_in {
            return crate::sign_in::signed_out();
        }
        return signed_out(need);
    };
    if let Some((jti, exp)) = checked.once {
        let fresh =
            s.db.call(move |c| db::remember_statement(c, &jti, exp, now))
                .await;
        if !matches!(fresh, Ok(true)) {
            return signed_out(need);
        }
    }
    if need == Need::Person
        && !matches!(*req.method(), Method::GET | Method::HEAD)
        && !same_origin(req.headers(), &s.origin)
    {
        return bare(
            StatusCode::FORBIDDEN,
            "This came from another site, so nothing was saved.",
        );
    }
    if let Some(platform) = checked.platform {
        req.extensions_mut().insert(platform);
    }
    let asked = (
        checked.person.clone(),
        theme_of(req.headers()),
        req.uri().path().to_owned(),
        req.method() == Method::GET,
    );
    if let Some(p) = checked.person {
        let email = p.email.clone();
        let name = p.name.clone();
        let agent = p.agent.as_ref().map(|a| (a.id.clone(), a.name.clone()));
        if s.db
            .call(move |c| {
                db::touch_staff(c, &email, &name, now_ms())?;
                match agent {
                    Some((id, name)) => db::touch_agent(c, &id, &name, now_ms()),
                    None => Ok(()),
                }
            })
            .await
            .is_err()
        {
            return oops();
        }
        req.extensions_mut().insert(p);
    }
    let write = req.method() == Method::POST;
    let mut res = next.run(req).await;
    if let (Some(me), theme, path, get) = &asked {
        res = framed(res, me, *theme, path, *get);
    }
    if let Some(cookie) = again {
        res.headers_mut().append(header::SET_COOKIE, cookie);
    }
    if write {
        s.wake.notify_one();
        s.outbox.notify_one();
        s.hooks.wake.notify_one();
        s.hooks.photos.notify_one();
        s.hooks.phones.notify_one();
        s.cx.wake.notify_one();
    }
    res
}

/// App hosts share a parent domain, so the gate cookie rides along on a sibling app's POST.
pub(crate) fn same_origin(h: &HeaderMap, origin: &str) -> bool {
    let site_ok = h.get("sec-fetch-site").is_none_or(|v| v == "same-origin");
    site_ok
        && h.get(header::ORIGIN)
            .is_some_and(|o| o.as_bytes() == origin.as_bytes())
}

fn signed_out(need: Need) -> Response {
    match need {
        // Signed out, Today is the way to signing in, so the button says that.
        Need::Person => bare_with(StatusCode::UNAUTHORIZED, "You're signed out.", "Sign in"),
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "signed_out" })),
        )
            .into_response(),
    }
}

pub fn panicked(_: Box<dyn std::any::Any + Send>) -> Response {
    bare(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
}

pub(crate) fn oops() -> Response {
    bare(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
}

pub async fn not_found() -> Response {
    bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
}

/// The platform asks before it puts HighWest to sleep (contract/platform-calls.md).
pub async fn wake_at(State(s): S) -> Response {
    let now = now_ms();
    let due = move |c: &mut rusqlite::Connection| {
        let next = engine::next_wake(c, now)?;
        let moving = crate::move_data::next_wake(c, now)?;
        Ok(next.into_iter().chain(moving).min())
    };
    match s.db.call(due).await {
        Ok(at) => {
            // A webhook or model request in flight is a step executing now.
            let at = if s.hooks.sending() || s.cx.asking() {
                Some(now)
            } else {
                at
            };
            let at = at.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
            Json(serde_json::json!({ "at": at.map(|t| t.to_string()) })).into_response()
        }
        Err(_) => oops(),
    }
}

#[cfg(debug_assertions)]
pub async fn test_panic() -> Response {
    panic!("test panic")
}

/// What a plain page said, so a signed-in person can get it inside the app's frame.
#[derive(Clone)]
struct Said(String);

/// A missing page or a refusal, in the app's frame, with the way back to the part it is in.
fn framed(res: Response, me: &Person, theme: Theme, path: &str, get: bool) -> Response {
    let plain = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/plain"));
    let (status, msg) = match res.extensions().get::<Said>() {
        // An address that can't be read, such as `/workflows/new`, is a page that isn't there.
        _ if get && plain && res.status() == StatusCode::BAD_REQUEST => {
            (StatusCode::NOT_FOUND, "This page doesn't exist.".to_owned())
        }
        Some(Said(msg))
            if matches!(res.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) =>
        {
            (res.status(), msg.clone())
        }
        _ => return res,
    };
    let admin = me.role == crate::auth::Role::Admin;
    let (part, href) = match path.split('/').nth(1).unwrap_or("") {
        "conversations" | "messages" => ("Conversations", "/conversations"),
        "contacts" => ("Contacts", "/contacts"),
        "pipeline" => ("Pipeline", "/pipeline"),
        "calendar" => ("Calendar", "/calendar"),
        "workflows" | "runs" => ("Workflows", "/workflows"),
        "settings" if admin => ("Settings", "/settings"),
        _ => ("Today", "/today"),
    };
    let forbidden = status == StatusCode::FORBIDDEN;
    let body = html! {
        main.state {
            h1.t-section { (msg) }
            @if forbidden { p.t-meta { "Ask an admin if you need this." } }
            div.state-actions { a.btn.btn-primary href=(href) { "Back to " (part) } }
        }
    };
    let title = if forbidden { "No access" } else { "Not found" };
    let back = if get { path } else { href };
    (status, shell(me, theme, back, title, &[(part, href)], body)).into_response()
}

pub(crate) fn bare(status: StatusCode, msg: &str) -> Response {
    bare_with(status, msg, "Back to Today")
}

fn bare_with(status: StatusCode, msg: &str, way: &str) -> Response {
    let page = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "HighWest" }
                link rel="icon" href=(assets::url("logo-tile.svg"));
                link rel="stylesheet" href=(assets::url("bw.css"));
                link rel="stylesheet" href=(assets::url("hw.css"));
            }
            body {
                main.state {
                    h1.t-section { (msg) }
                    div.state-actions { a.btn.btn-primary href="/today" { (way) } }
                }
            }
        }
    };
    let mut res = (status, page).into_response();
    res.extensions_mut().insert(Said(msg.to_owned()));
    res
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Light,
    Dark,
    Device,
}

pub(crate) fn theme_of(h: &HeaderMap) -> Theme {
    let cookies = h
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok());
    for pair in cookies.flat_map(|c| c.split(';')) {
        match pair.trim() {
            "hw_theme=light" => return Theme::Light,
            "hw_theme=dark" => return Theme::Dark,
            _ => {}
        }
    }
    Theme::Device
}

const USERS: &str = "M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM2 20a7 7 0 0 1 14 0M16 3.5a4 4 0 0 1 0 7.5M18 13.5a7 7 0 0 1 4 6.5";
const PLUS: &str = "M12 5v14M5 12h14";
pub(crate) const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";
const CHEVRON: &str = "m9 6 6 6-6 6";
const DOWN: &str = "m6 9 6 6 6-6";
pub(crate) const SEARCH: &str = "m21 21-4.3-4.3M17 10.5a6.5 6.5 0 1 1-13 0 6.5 6.5 0 0 1 13 0Z";
pub(crate) const DOTS: &str = "M12 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2ZM19 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2ZM5 13a1 1 0 1 0 0-2 1 1 0 0 0 0 2Z";
const BOARD: &str = "M4 5h5v14H4zM10 5h5v9h-5zM16 5h4v12h-4z";
const MENU: &str = "M4 7h16M4 12h16M4 17h16";
const CHECK: &str = "m5 12 4 4L19 6";
const CALENDAR: &str = "M5 6h14v14H5zM5 10h14M9 4v4M15 4v4";
const GEAR: &str = "M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6Zm8-3a8 8 0 0 1-.1 1.2l2 1.5-2 3.4-2.3-.9a8 8 0 0 1-2 1.2L15 21h-4l-.6-2.6a8 8 0 0 1-2-1.2l-2.3.9-2-3.4 2-1.5A8 8 0 0 1 6 12a8 8 0 0 1 .1-1.2l-2-1.5 2-3.4 2.3.9a8 8 0 0 1 2-1.2L11 3h4l.6 2.6a8 8 0 0 1 2 1.2l2.3-.9 2 3.4-2 1.5A8 8 0 0 1 20 12Z";

pub(crate) fn icon(d: &str) -> Markup {
    html! { svg.i viewBox="0 0 24 24" aria-hidden="true" { path d=(d) {} } }
}

/// A filter or switcher that applies when picked: a menu of links, so it needs no button and
/// no script. `options` are address, words, and whether it is the one shown now.
pub(crate) fn pick(label: &str, options: &[(String, &str, bool)]) -> Markup {
    let now = options.iter().find(|o| o.2).or(options.first());
    html! {
        details.actions-menu.pick {
            summary.btn { span.sr { (label) ": " } span { (now.map_or("", |o| o.1)) } (icon(DOWN)) }
            nav.menu aria-label=(label) {
                @for (href, words, current) in options {
                    a.menu-item href=(href) aria-current=[current.then_some("true")] { (words) }
                }
            }
        }
    }
}

fn logo() -> Markup {
    html! { img src=(assets::url("logo-tile.svg")) width="24" height="24" alt=""; }
}

fn profile(me: &Person, theme: Theme, back: &str) -> Markup {
    let initial: String = me
        .name
        .chars()
        .chain(me.email.chars())
        .take(1)
        .flat_map(char::to_uppercase)
        .collect();
    html! {
        details.profile {
            summary.avatar aria-label="Profile" { (initial) }
            div.menu {
                div.menu-head { span { (me.name) } span.t-meta { (me.email) } }
                div.menu-sep {}
                // No `back`: the page shows something once, and switching would load it away.
                @if back.is_empty() {
                    div.menu-head { span.t-meta { "Change the theme once you leave this page." } }
                } @else {
                    form method="post" action="/theme" {
                        input type="hidden" name="back" value=(back);
                        @for (t, value, label) in [(Theme::Light, "light", "Light"), (Theme::Dark, "dark", "Dark"), (Theme::Device, "device", "Device")] {
                            button.menu-item type="submit" name="theme" value=(value) aria-pressed=(t == theme) { (label) }
                        }
                    }
                }
                div.menu-sep {}
                @if me.role.can_write() { a.menu-item href="/phone" { "Phone notifications" } }
                @if me.own_session {
                    @if me.role == crate::auth::Role::Admin {
                        a.menu-item href="/settings/people" { "People" }
                    }
                    form method="post" action="/sign-out" {
                        button.menu-item type="submit" { "Sign out" }
                    }
                } @else {
                    a.menu-item href="/back-to-bluewest" { "Back to BlueWest" }
                    // The platform's own address on this host: it ends the sign-in.
                    a.menu-item href="/_tent/signout" { "Sign out" }
                }
            }
        }
    }
}

/// Every destination, once: the desktop sidebar and the phone sheet both draw this.
fn menu(me: &Person, active: &str) -> Markup {
    html! {
        nav.nav aria-label="HighWest" {
            a href="/today" aria-current=[(active == "Today").then_some("page")] { (icon(CHECK)) span.name { "Today" } }
            a href="/conversations" aria-current=[(active == "Conversations").then_some("page")] { (icon("M4 5h16v11H8l-4 4V5Z")) span.name { "Conversations" } }
            a href="/contacts" aria-current=[(active == "Contacts").then_some("page")] { (icon(USERS)) span.name { "Contacts" } }
            a href="/pipeline" aria-current=[(active == "Pipeline").then_some("page")] { (icon(BOARD)) span.name { "Pipeline" } }
            a href="/calendar" aria-current=[(active == "Calendar").then_some("page")] { (icon(CALENDAR)) span.name { "Calendar" } }
            a href="/workflows" aria-current=[(active == "Workflows").then_some("page")] { (icon("M4 5a2 2 0 1 0 0 4 2 2 0 0 0 0-4Zm0 9a2 2 0 1 0 0 4 2 2 0 0 0 0-4Zm13-9a3 3 0 1 0 0 6 3 3 0 0 0 0-6ZM6 7h6a3 3 0 0 1 3 3M6 16h6a3 3 0 0 0 3-3")) span.name { "Workflows" } }
            @if me.role == crate::auth::Role::Admin {
                a href="/settings" aria-current=[(active == "Settings").then_some("page")] { (icon(GEAR)) span.name { "Settings" } }
            }
        }
    }
}

/// The frame: sidebar, top bar with breadcrumbs and profile, and the page inside the surface.
pub(crate) fn shell(
    me: &Person,
    theme: Theme,
    back: &str,
    title: &str,
    crumbs: &[(&str, &str)],
    body: Markup,
) -> Markup {
    shell_parts(me, theme, back, title, crumbs, body, true)
}

/// The same frame for a page that has no use for the app script at all.
pub(crate) fn shell_without_script(
    me: &Person,
    theme: Theme,
    back: &str,
    title: &str,
    crumbs: &[(&str, &str)],
    body: Markup,
) -> Markup {
    shell_parts(me, theme, back, title, crumbs, body, false)
}

fn shell_parts(
    me: &Person,
    theme: Theme,
    back: &str,
    title: &str,
    crumbs: &[(&str, &str)],
    body: Markup,
    script: bool,
) -> Markup {
    let data_theme = match theme {
        Theme::Light => Some("light"),
        Theme::Dark => Some("dark"),
        Theme::Device => None,
    };
    // --surface in bw.css.
    const LIGHT: &str = "#ffffff";
    const DARK: &str = "#0a0a0a";
    let bars: &[(&str, Option<&str>)] = match theme {
        Theme::Light => &[(LIGHT, None)],
        Theme::Dark => &[(DARK, None)],
        Theme::Device => &[
            (LIGHT, Some("(prefers-color-scheme: light)")),
            (DARK, Some("(prefers-color-scheme: dark)")),
        ],
    };
    let active = crumbs.first().map(|(label, _)| *label).unwrap_or("");
    html! {
        (DOCTYPE)
        // hw.js drops what it kept for anyone else in this tab.
        html lang="en" data-theme=[data_theme] data-who=(me.email) {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover";
                // The phone's status bar takes the top bar's colour.
                @for (colour, media) in bars {
                    meta name="theme-color" content=(colour) media=[*media];
                }
                meta name="apple-mobile-web-app-title" content="HighWest";
                title { (title) " · HighWest" }
                // Asked for with the sign-in, which browsers leave out unless told.
                link rel="manifest" href="/app.webmanifest" crossorigin="use-credentials";
                link rel="icon" href=(assets::url("logo-tile.svg"));
                link rel="stylesheet" href=(assets::url("bw.css"));
                link rel="stylesheet" href=(assets::url("hw.css"));
                @if script {
                    script src=(assets::url("hw.js")) defer {}
                    script src=(assets::url("app.js")) defer {}
                }
            }
            body {
                a.btn.skip href="#content" { "Skip to content" }
                div.app {
                    aside.side {
                        (menu(me, active))
                        div.side-foot { div.ws { (logo()) span { "HighWest" } } }
                    }
                    div.main {
                        div.surface {
                            header.top {
                                nav.crumbs aria-label="Breadcrumbs" {
                                    @for (i, (label, href)) in crumbs.iter().enumerate() {
                                        @if i > 0 { span.sep { (icon(CHEVRON)) } }
                                        @if i + 1 == crumbs.len() { span aria-current="page" { (label) } }
                                        @else { a href=(href) { (label) } }
                                    }
                                }
                                div.top-end { (profile(me, theme, back)) }
                            }
                            header.mobile-top {
                                span.logo { (logo()) "HighWest" }
                                div.top-end {
                                    (profile(me, theme, back))
                                    details.phone-menu {
                                        summary.btn.btn-icon aria-label="Menu" { (icon(MENU)) }
                                        (menu(me, active))
                                    }
                                }
                            }
                            span.sr id="content" tabindex="-1" {}
                            (body)
                        }
                    }
                }
            }
        }
    }
}

/// BlueWest's dashboard: the address the platform signs statements as (`HW_ISSUER`).
pub async fn back_to_bluewest(State(s): S) -> Redirect {
    Redirect::to(s.home_url.as_deref().unwrap_or(&s.statements.issuer))
}

#[derive(Deserialize)]
pub struct ThemeForm {
    theme: String,
    back: String,
}

pub async fn set_theme(State(s): S, Form(f): Form<ThemeForm>) -> Response {
    let value = match f.theme.as_str() {
        "light" | "dark" | "device" => f.theme.as_str(),
        _ => return bare(StatusCode::BAD_REQUEST, "Pick Light, Dark or Device."),
    };
    let secure = if s.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("hw_theme={value}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly{secure}");
    // Only a path on this site, never another site.
    // Browsers drop tabs and line breaks, so "/\t/x" would become "//x": printable ASCII only.
    let back = if f.back.starts_with('/')
        && !f.back.starts_with("//")
        && f.back
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'\\')
    {
        f.back.as_str()
    } else {
        "/contacts"
    };
    ([(header::SET_COOKIE, cookie)], Redirect::to(back)).into_response()
}

pub(crate) fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    from: Option<String>,
    before: Option<String>,
    #[serde(default)]
    q: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    state: String,
    saved: Option<String>,
}

pub(crate) fn initials(first: &str, last: &str, fallback: &str) -> String {
    let pick: String = match (first.chars().next(), last.chars().next()) {
        (Some(a), Some(b)) => [a, b].into_iter().collect(),
        // A number or address with no letters has no initials.
        _ if !fallback.chars().any(char::is_alphabetic) => "#".into(),
        _ => fallback
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(2)
            .collect(),
    };
    pick.to_uppercase()
}

/// Last activity as a short relative time.
pub fn ago(now: i64, at: i64) -> String {
    let s = (now - at).max(0) / 1000;
    let (n, unit) = match s {
        0..60 => return "Just now".into(),
        60..3600 => (s / 60, "minute"),
        3600..86_400 => (s / 3600, "hour"),
        86_400..2_592_000 => (s / 86_400, "day"),
        2_592_000..31_536_000 => (s / 2_592_000, "month"),
        _ => (s / 31_536_000, "year"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn contact_title(c: &Contact) -> String {
    title_of(
        &c.first_name,
        &c.last_name,
        c.email.as_deref(),
        c.phone.as_deref(),
    )
}

/// What a contact is called: the name, else the email, else the number as it is read.
pub(crate) fn title_of(
    first: &str,
    last: &str,
    email: Option<&str>,
    phone: Option<&str>,
) -> String {
    let name = format!("{first} {last}").trim().to_owned();
    let found = [Some(name.as_str()), email, phone]
        .into_iter()
        .flatten()
        .find(|t| !t.is_empty())
        .unwrap_or("Unnamed contact");
    shown_phone(found).into_owned()
}

fn list_path(q: &str, tag: &str, owner: &str, state: &str, from: Option<&str>) -> String {
    let mut parts = Vec::new();
    if !q.is_empty() {
        parts.push(format!("q={}", url_encode(q)));
    }
    if !tag.is_empty() {
        parts.push(format!("tag={}", url_encode(tag)));
    }
    if !owner.is_empty() {
        parts.push(format!("owner={}", url_encode(owner)));
    }
    if !state.is_empty() {
        parts.push(format!("state={}", url_encode(state)));
    }
    if let Some(from) = from {
        parts.push(format!("from={from}"));
    }
    if parts.is_empty() {
        "/contacts".into()
    } else {
        format!("/contacts?{}", parts.join("&"))
    }
}

/// The way in while there is nobody yet: Contacts and an empty Today both lead with it.
fn first_contact_actions(me: &Person) -> Markup {
    html! {
        @if me.role.can_write() {
            div.state-actions {
                a.btn.btn-primary href="/contacts/new" { (icon(PLUS)) "Add contact" }
                @if me.role == crate::auth::Role::Admin { a.link-quiet href="/settings/import-export" { "Import" } }
            }
        }
    }
}

pub async fn contacts(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if q.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    let cursor = |f: &str| {
        let (at, id) = f.split_once('.')?;
        Some((at.parse().ok()?, id.parse().ok()?))
    };
    let before = q.before.as_deref().and_then(cursor);
    let from = before.or_else(|| q.from.as_deref().and_then(cursor));
    let filter = ContactFilter {
        from,
        before: before.is_some(),
        q: q.q.trim().to_owned(),
        tag: tag_name(&q.tag),
        owner: match q.owner.as_str() {
            "mine" => me.email.clone(),
            other => other.to_owned(),
        },
        state: match q.state.as_str() {
            "archived" | "all" => q.state.clone(),
            _ => String::new(),
        },
        ..Default::default()
    };
    let result =
        s.db.call(move |c| {
            let rows = db::contacts_page(c, &filter)?;
            let tags = db::tags_in_use(c)?;
            let staff = db::staff_list(c)?;
            Ok((
                rows,
                tags,
                staff,
                db::any_contact(c)?,
                db::contact_spread(c)?,
            ))
        })
        .await;
    let Ok((mut rows, tags, staff, any, (owners_differ, archived))) = result else {
        return oops();
    };
    if before.is_some() {
        // Nothing before these: they are the first page.
        if rows.len() <= db::PAGE {
            return Redirect::to(&list_path(&q.q, &q.tag, &q.owner, &q.state, None))
                .into_response();
        }
        rows.truncate(db::PAGE);
        rows.reverse();
    }
    let more = before.is_some() || rows.len() > db::PAGE;
    rows.truncate(db::PAGE);
    let next = rows.last().filter(|_| more).map(|last| {
        let f = format!("{}.{}", last.updated_at, last.id);
        list_path(&q.q, &q.tag, &q.owner, &q.state, Some(&f))
    });
    let previous = from.map(|_| {
        let first = list_path(&q.q, &q.tag, &q.owner, &q.state, None);
        match rows.first() {
            Some(r) => {
                let and = if first.contains('?') { '&' } else { '?' };
                format!("{first}{and}before={}.{}", r.updated_at, r.id)
            }
            None => first,
        }
    });
    let now = now_ms();
    let can_write = me.role.can_write();
    let filtering =
        !q.q.trim().is_empty() || !q.tag.is_empty() || !q.owner.is_empty() || !q.state.is_empty();
    let empty = rows.is_empty() && from.is_none() && !filtering;
    let no_match = rows.is_empty() && filtering;
    let back = list_path(&q.q, &q.tag, &q.owner, &q.state, q.from.as_deref());
    let body = html! {
        main.page {
            div.page-head {
                h1.t-page { "Contacts" }
                @if can_write && !empty { a.btn.btn-primary href="/contacts/new" { (icon(PLUS)) "Add contact" } }
            }
            @if q.saved.as_deref() == Some("deleted") { p.notice role="status" { "Contact deleted." } }
            // Nothing to search until there is someone, archived or not.
            @if any || filtering { form.toolbar method="get" action="/contacts" {
                div.search {
                    (icon(SEARCH))
                    input.input type="search" name="q" value=(q.q) autocomplete="off" aria-label="Search" placeholder="Search contacts";
                }
                // A filter shows once it can narrow the list, and stays while it is narrowing it.
                @if !tags.is_empty() || !q.tag.is_empty() {
                    select.select.toolbar-select name="tag" aria-label="Tag" {
                        option value="" selected[q.tag.is_empty()] { "All tags" }
                        @for tag in &tags {
                            option value=(tag) selected[*tag == q.tag] { (tag) }
                        }
                    }
                }
                @if owners_differ || !q.owner.is_empty() {
                    select.select.toolbar-select name="owner" aria-label="Owner" {
                        option value="" selected[q.owner.is_empty()] { "Everyone" }
                        option value="mine" selected[q.owner == "mine"] { "Mine" }
                        option value="__none" selected[q.owner == "__none"] { "Unassigned" }
                        @for person in &staff {
                            @if person.email != me.email {
                                option value=(person.email) selected[person.email == q.owner] { (person.name) }
                            }
                        }
                    }
                }
                @if archived || !q.state.is_empty() {
                    select.select.toolbar-select name="state" aria-label="State" {
                        option value="" selected[q.state.is_empty()] { "Active" }
                        option value="archived" selected[q.state == "archived"] { "Archived" }
                        option value="all" selected[q.state == "all"] { "All" }
                    }
                }
                button.btn type="submit" { "Search" }
            } }
            @if !empty && !no_match && q.state != "archived" && me.role == crate::auth::Role::Admin && me.agent.is_none() {
                p.t-meta {
                    @if filtering {
                        a.link-quiet href=(crate::groups_ui::new_path("", &q.q, &q.tag, &q.owner)) { "Message this group" }
                    } @else { a.link-quiet href="/groups" { "Group messages" } }
                }
            }
            @if empty {
                div.state {
                    h2.t-section { "No contacts yet" }
                    p.t-meta { "People you add or import, and form answers, show here." }
                    (first_contact_actions(&me))
                }
            } @else if no_match {
                div.state {
                    h2.t-section { "No contacts match" }
                    div.state-actions { a.btn href="/contacts" { "Clear search" } }
                }
            } @else {
                div.rows {
                    @for r in &rows {
                        @let name = format!("{} {}", r.first_name, r.last_name).trim().to_owned();
                        @let title = [Some(name.as_str()), r.email.as_deref(), r.phone.as_deref()].into_iter().flatten().find(|t| !t.is_empty()).unwrap_or("");
                        @let sub = [Some(r.company.as_str()), r.email.as_deref(), r.phone.as_deref()].into_iter().flatten().find(|t| !t.is_empty() && *t != title);
                        @let (title, sub) = (shown_phone(title), sub.map(shown_phone));
                        a.row href=(format!("/contacts/{}", r.id)) {
                            span.tile { (initials(&r.first_name, &r.last_name, &title)) }
                            div.row-main {
                                span.row-title { span { (title) } }
                                @if let Some(sub) = sub { span.row-sub { (sub) } }
                            }
                            span.row-end.t-meta { (ago(now, r.updated_at)) }
                        }
                    }
                }
                @if previous.is_some() || next.is_some() {
                    div.pager {
                        @if let Some(previous) = previous { a.btn href=(previous) { "Previous page" } }
                        @if let Some(next) = next { a.btn href=(next) { "Next page" } }
                    }
                }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &back,
        "Contacts",
        &[("Contacts", "/contacts")],
        body,
    )
    .into_response()
}

#[derive(Deserialize, Default, Clone)]
pub struct ContactForm {
    #[serde(default)]
    pub(crate) first_name: String,
    #[serde(default)]
    pub(crate) last_name: String,
    #[serde(default)]
    pub(crate) email: String,
    #[serde(default)]
    pub(crate) phone: String,
    #[serde(default)]
    pub(crate) company: String,
    #[serde(default)]
    pub(crate) owner_email: String,
}

/// A field name and the sentence shown for it.
pub(crate) type Problem = (&'static str, &'static str, Option<i64>);

/// Unicode format characters (Cf) that can hide or reorder text, except the zero-width
/// joiner and non-joiner, which Indic and Persian names need.
pub(crate) fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

pub(crate) fn clean(s: &str) -> String {
    // Control characters, and the invisible direction and width marks that can disguise a name.
    s.chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn clean_note(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| (*c == '\n' || !c.is_control()) && !invisible(*c))
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn valid_email(e: &str) -> bool {
    let Some((local, domain)) = e.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !e.chars().any(char::is_whitespace)
}

/// E.164: + then 8 to 15 digits, the first not zero. Spaces, dashes, dots and brackets are dropped.
pub(crate) fn e164(p: &str) -> Result<Option<String>, ()> {
    let p: String = p
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')'))
        .collect();
    if p.is_empty() {
        return Ok(None);
    }
    // A UK-style trunk written as +44 (0)20 is the international number +44 20.
    let p = if let Some(rest) = p.strip_prefix("+440") {
        format!("+44{rest}")
    } else {
        p
    };
    let digits = p.strip_prefix('+').ok_or(())?;
    let ok = (8..=15).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0');
    if ok { Ok(Some(p)) } else { Err(()) }
}

fn bare_number(p: &str) -> String {
    clean(p)
        .chars()
        .filter(|c| !(c.is_whitespace() || matches!(c, '-' | '.' | '(' | ')')))
        .collect()
}

/// A US or Canadian number the way it is read; any other text, other numbers included, as it is.
/// Only what `typed_phone` takes back: the edit box and the export show this.
pub(crate) fn shown_phone(p: &str) -> std::borrow::Cow<'_, str> {
    match p.strip_prefix("+1") {
        Some(n) if typed_phone(n) == Ok(Some(p.to_owned())) => {
            format!("({}) {}-{}", &n[..3], &n[3..6], &n[6..]).into()
        }
        _ => p.into(),
    }
}

/// A number as a person writes it, kept as E.164. With no country code, a ten-digit US or
/// Canadian number (or one led by 1) is read as +1: the only country HighWest texts, and a
/// business has no country of its own. Anything else must start with +. This decides what may
/// be saved; who may be texted is `texts::textable`.
pub(crate) fn typed_phone(p: &str) -> Result<Option<String>, ()> {
    let p = bare_number(p);
    if p.is_empty() || p.starts_with('+') {
        return e164(&p);
    }
    let ten = p.strip_prefix('1').unwrap_or(&p);
    let b = ten.as_bytes();
    // Area codes and exchanges never start with 0 or 1.
    if b.len() == 10 && b.iter().all(u8::is_ascii_digit) && b[0] >= b'2' && b[3] >= b'2' {
        Ok(Some(format!("+1{ten}")))
    } else {
        Err(())
    }
}

pub(crate) const CHECK_PHONE: &str =
    "Check the phone number. Outside the US and Canada, start with + and the country code.";

/// Validated contact fields plus the requested owner. Add ignores the owner input;
/// the person adding the contact is always its first owner.
pub(crate) fn validate(f: &ContactForm) -> Result<(NewContact, Option<String>), Problem> {
    let fields = [
        ("first_name", &f.first_name),
        ("last_name", &f.last_name),
        ("email", &f.email),
        ("phone", &f.phone),
        ("company", &f.company),
        ("owner_email", &f.owner_email),
    ];
    for (name, v) in fields {
        if v.chars().count() > 200 {
            return Err((name, "Keep each field under 200 characters.", None));
        }
    }
    let email = clean(&f.email).to_lowercase();
    if !email.is_empty() && !valid_email(&email) {
        return Err(("email", "Check the email address.", None));
    }
    let owner = clean(&f.owner_email).to_lowercase();
    if !owner.is_empty() && !valid_email(&owner) {
        return Err(("owner_email", "Check the owner email.", None));
    }
    let phone = typed_phone(&f.phone).map_err(|_| ("phone", CHECK_PHONE, None))?;
    let n = NewContact {
        first_name: clean(&f.first_name),
        last_name: clean(&f.last_name),
        email: (!email.is_empty()).then_some(email),
        phone,
        company: clean(&f.company),
    };
    if n.first_name.is_empty() && n.last_name.is_empty() && n.email.is_none() && n.phone.is_none() {
        return Err(("first_name", "Add a name, email or phone.", None));
    }
    Ok((n, (!owner.is_empty()).then_some(owner)))
}

pub(crate) fn actor_of(me: &Person) -> String {
    match &me.agent {
        Some(agent) => format!("agent:{}:{}", agent.id, me.email),
        None => format!("person:{}", me.email),
    }
}

fn contact_form(
    me: &Person,
    h: &HeaderMap,
    f: &ContactForm,
    problem: Option<Problem>,
    edit: Option<(i64, &[db::StaffRow])>,
) -> Markup {
    let field = |name: &str, label: &str, value: &str, kind: &str, auto: &str| {
        let bad = problem.is_some_and(|(p, _, _)| p == name);
        html! {
            div.field {
                label for=(name) { (label) }
                input.input id=(name) name=(name) type=(kind) autocomplete=(auto) value=(value) aria-invalid=[bad.then_some("true")];
            }
        }
    };
    let (title, action, submit, cancel, editing) = match edit {
        Some((id, _)) => (
            "Edit contact",
            format!("/contacts/{id}/edit"),
            "Save",
            format!("/contacts/{id}"),
            true,
        ),
        None => (
            "Add contact",
            "/contacts".into(),
            "Add contact",
            "/contacts".into(),
            false,
        ),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            @if let Some((_, msg, duplicate)) = problem {
                div.notice.notice-danger role="alert" {
                    (icon(ALERT))
                    div.notice-body {
                        span.notice-title {
                            (msg)
                            @if let Some(id) = duplicate {
                                " "
                                a href=(format!("/contacts/{id}")) {
                                    @if msg.starts_with("An archived contact") { "Open archived contact" } @else { "Open contact" }
                                }
                                @if msg.starts_with("An archived contact") { " and restore it." }
                            }
                        }
                    }
                }
            }
            form.stack method="post" action=(action) {
                (field("first_name", "First name", &f.first_name, "text", "off"))
                (field("last_name", "Last name", &f.last_name, "text", "off"))
                (field("email", "Email", &f.email, "email", "off"))
                (field("phone", "Phone", &f.phone, "tel", "off"))
                (field("company", "Company", &f.company, "text", "off"))
                @if editing {
                    div.field {
                        label for="owner_email" { "Owner" }
                        select.select id="owner_email" name="owner_email" aria-invalid=[problem.is_some_and(|(p, _, _)| p == "owner_email").then_some("true")] {
                            option value="" selected[f.owner_email.is_empty()] { "Unassigned" }
                            @if let Some((_, staff)) = edit {
                                @if !f.owner_email.is_empty() && !staff.iter().any(|person| person.email == f.owner_email) {
                                    option value=(f.owner_email) selected { (f.owner_email) }
                                }
                                @for person in staff {
                                    option value=(person.email) selected[person.email == f.owner_email] { (person.name) }
                                }
                            }
                        }
                    }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { (submit) }
                    a.btn href=(cancel) { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &cancel,
        title,
        &[("Contacts", "/contacts"), (title, &action)],
        body,
    )
}

pub(crate) fn contact_as_form(c: &Contact) -> ContactForm {
    ContactForm {
        first_name: c.first_name.clone(),
        last_name: c.last_name.clone(),
        email: c.email.clone().unwrap_or_default(),
        phone: c.phone.clone().unwrap_or_default(),
        company: c.company.clone(),
        owner_email: c.owner_email.clone().unwrap_or_default(),
    }
}

fn viewer_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see contacts but not change them.",
    )
}

fn pipeline_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see the pipeline but not change it.",
    )
}

fn admin_refused() -> Response {
    bare(StatusCode::FORBIDDEN, "Only an admin can delete a contact.")
}

fn duplicate_problem(duplicate: &db::ContactDuplicate) -> Problem {
    let msg = match (duplicate.archived, duplicate.field) {
        (true, "email") => "An archived contact has this email.",
        (true, _) => "An archived contact has this phone number.",
        (false, "email") => "Another contact has this email.",
        (false, _) => "Another contact has this phone number.",
    };
    (duplicate.field, msg, Some(duplicate.id))
}

async fn archived_duplicate(
    s: &AppState,
    n: &NewContact,
    except: i64,
) -> Option<(i64, &'static str)> {
    let email = n.email.clone();
    let phone = n.phone.clone();
    let check_email = email.clone();
    let row = s
        .db
        .call(move |c| db::archived_contact_with(c, email.as_deref(), phone.as_deref(), except))
        .await
        .ok()
        .flatten()?;
    let field = if row.1 == check_email {
        "email"
    } else {
        "phone"
    };
    Some((row.0, field))
}

pub async fn new_contact(Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    contact_form(&me, &h, &ContactForm::default(), None, None).into_response()
}

pub async fn add_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<ContactForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let (n, _) = match validate(&f) {
        Ok(n) => n,
        Err(p) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                contact_form(&me, &h, &f, Some(p), None),
            )
                .into_response();
        }
    };
    let archived = archived_duplicate(&s, &n, -1).await;
    let owner = me.email.clone();
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| {
            if let Some(duplicate) =
                db::contact_with(c, n.email.as_deref(), n.phone.as_deref(), -1)?
            {
                return Ok((Some(duplicate), None));
            }
            db::add_contact(c, &n, &owner, &actor, now).map(|added| (None, Some(added)))
        })
        .await
    {
        Ok((Some(duplicate), _)) => (
            StatusCode::CONFLICT,
            contact_form(&me, &h, &f, Some(duplicate_problem(&duplicate)), None),
        )
            .into_response(),
        Ok((None, Some(Added::Yes(id)))) => {
            Redirect::to(&format!("/contacts/{id}")).into_response()
        }
        Ok((None, Some(Added::EmailTaken))) => {
            let p = match archived.filter(|(_, field)| *field == "email") {
                Some((id, _)) => ("email", "An archived contact has this email.", Some(id)),
                None => ("email", "Another contact has this email.", None),
            };
            (
                StatusCode::CONFLICT,
                contact_form(&me, &h, &f, Some(p), None),
            )
                .into_response()
        }
        Ok((None, Some(Added::PhoneTaken))) => {
            let p = match archived.filter(|(_, field)| *field == "phone") {
                Some((id, _)) => (
                    "phone",
                    "An archived contact has this phone number.",
                    Some(id),
                ),
                None => ("phone", "Another contact has this phone number.", None),
            };
            (
                StatusCode::CONFLICT,
                contact_form(&me, &h, &f, Some(p), None),
            )
                .into_response()
        }
        Ok((None, None)) => oops(),
        Err(_) => oops(),
    }
}

async fn load_contact_page(
    s: &AppState,
    id: i64,
    from: Option<(i64, i64, i64)>,
    task_from: Option<db::TaskCursor>,
) -> Result<Option<db::ContactView>, db::DbError> {
    s.db.call(move |c| db::contact_view(c, id, from, task_from))
        .await
}

async fn load_contact(s: &AppState, id: i64) -> Result<Option<db::ContactView>, db::DbError> {
    load_contact_page(s, id, None, None).await
}

pub async fn edit_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    match load_contact(&s, id).await {
        Ok(Some(view)) => {
            let mut f = contact_as_form(&view.contact);
            // Read as it is typed; saving turns it back.
            f.phone = shown_phone(&f.phone).into_owned();
            contact_form(&me, &h, &f, None, Some((id, &view.staff))).into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

fn edit_problem_response(
    me: &Person,
    h: &HeaderMap,
    id: i64,
    staff: &[db::StaffRow],
    f: &ContactForm,
    status: StatusCode,
    problem: Problem,
) -> Response {
    (
        status,
        contact_form(me, h, f, Some(problem), Some((id, staff))),
    )
        .into_response()
}

pub async fn update_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<ContactForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let staff = match s.db.call(|c| db::staff_list(c)).await {
        Ok(staff) => staff,
        Err(_) => return oops(),
    };
    let (n, owner) = match validate(&f) {
        Ok(v) => v,
        Err(p) => {
            return edit_problem_response(
                &me,
                &h,
                id,
                &staff,
                &f,
                StatusCode::UNPROCESSABLE_ENTITY,
                p,
            );
        }
    };
    let (email, phone) = (n.email.clone(), n.phone.clone());
    let duplicate =
        s.db.call(move |c| db::contact_with(c, email.as_deref(), phone.as_deref(), id))
            .await
            .ok()
            .flatten();
    let actor = actor_of(&me);
    let now = now_ms();
    let owner_for_db = owner.clone();
    let result =
        s.db.call(move |c| db::update_contact(c, id, &n, owner_for_db.as_deref(), &actor, now))
            .await;
    match result {
        Ok(UpdateResult::Yes) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(UpdateResult::Missing) => not_found().await,
        Ok(UpdateResult::EmailTaken | UpdateResult::PhoneTaken) => {
            let taken = matches!(result, Ok(UpdateResult::EmailTaken));
            let problem = match duplicate.filter(|d| (d.field == "email") == taken) {
                Some(d) => duplicate_problem(&d),
                None if taken => ("email", "Another contact has this email.", None),
                None => ("phone", "Another contact has this phone number.", None),
            };
            edit_problem_response(&me, &h, id, &staff, &f, StatusCode::CONFLICT, problem)
        }
        Ok(UpdateResult::OwnerUnknown) => edit_problem_response(
            &me,
            &h,
            id,
            &staff,
            &f,
            StatusCode::UNPROCESSABLE_ENTITY,
            ("owner_email", "Pick someone in Owner.", None),
        ),
        Err(_) => oops(),
    }
}

pub(crate) fn actor_label(actor: &str, staff: &[db::StaffRow]) -> String {
    let person_name = |email: &str| {
        staff
            .iter()
            .find(|person| person.email == email)
            .map(|person| person.name.clone())
            .unwrap_or_else(|| email.to_owned())
    };
    if let Some(email) = actor.strip_prefix("person:") {
        person_name(email)
    } else if let Some(rest) = actor.strip_prefix("agent:") {
        let (agent, person) = rest.rsplit_once(':').unwrap_or((rest, "unknown"));
        let agent = staff
            .iter()
            .find(|row| row.email.strip_prefix("agent:") == Some(agent))
            .map_or("An agent", |row| row.name.as_str());
        // A key acts for nobody, so nobody is named beside it.
        if person.is_empty() {
            agent.to_owned()
        } else {
            format!("{agent} for {}", person_name(person))
        }
    } else if actor.starts_with("workflow:") {
        "A workflow".to_owned()
    } else if actor.starts_with("group:") {
        "A group message".to_owned()
    } else if actor.starts_with("form:") {
        "A form".to_owned()
    } else if actor.starts_with("hook:") {
        "A webhook".to_owned()
    } else if actor.starts_with("booking:") {
        "A visitor".to_owned()
    } else if actor.starts_with("calendar:") {
        "Calendar".to_owned()
    } else if actor.starts_with("import:") {
        "An import".to_owned()
    } else if actor == "cx" {
        "Cx Agent".to_owned()
    } else if actor == "voice" {
        "AI receptionist".to_owned()
    } else if actor == "provider" {
        "They".to_owned()
    } else {
        actor.to_owned()
    }
}

/// `actor_label` inside a sentence: "an agent for Ada" when the agent's name isn't known.
pub(crate) fn actor_words(actor: &str, staff: &[db::StaffRow]) -> String {
    let label = actor_label(actor, staff);
    match label.strip_prefix("An agent") {
        Some(rest) => format!("an agent{rest}"),
        None => label,
    }
}

#[derive(Clone, Default)]
struct ContactFeedback<'a> {
    note: Option<(&'static str, &'a str)>,
    /// A refused email: the sentence, and the subject and message as typed.
    email: Option<(String, &'a str, &'a str)>,
    /// A refused text: the sentence, and the text as typed.
    text: Option<(String, &'a str)>,
    compose_consent: bool,
    /// Asked for from the conversation, which is where saving goes back to.
    consent_back: bool,
    compose_text: bool,
    tag: Option<(&'static str, &'a str)>,
    /// A refused custom field: the sentence, and every field as typed.
    fields: Option<(String, &'a HashMap<String, String>)>,
    consent: Option<(&'static str, &'a str, &'a str)>,
    task: Option<(&'static str, &'a str, &'a str, &'a str)>,
}

/// A custom field's input on the contact page, holding `value`.
fn field_input(field: &fields::Field, value: &str) -> Markup {
    let name = field.input();
    html! {
        div.field {
            label for=(name) { (field.name) }
            @match field.kind.as_str() {
                "long" => { textarea.textarea id=(name) name=(name) maxlength=(fields::LONG) { (value) } },
                "choice" | "yesno" => {
                    @let choices = field.choices();
                    select.select id=(name) name=(name) {
                        option value="" { "Not set" }
                        // One since taken off the list stays until it is changed.
                        @if !value.is_empty() && choices.iter().all(|(v, _)| *v != value) {
                            option value=(value) selected { (value) }
                        }
                        @for (v, label) in &choices { option value=(v) selected[*v == value] { (label) } }
                    }
                },
                "date" => { input.input id=(name) name=(name) type="date" value=(value); },
                "number" => { input.input id=(name) name=(name) type="text" inputmode="decimal" autocomplete="off" maxlength=(fields::SHORT) value=(value); },
                _ => { input.input id=(name) name=(name) type="text" autocomplete="off" maxlength=(fields::SHORT) value=(value); },
            }
        }
    }
}

fn custom_fields(
    view: &db::ContactView,
    can_write: bool,
    id: i64,
    refused: Option<&(String, &HashMap<String, String>)>,
) -> Markup {
    html! {
        @if !view.fields.is_empty() {
            section.card.section {
                div.section-head { h2.t-section { "Custom fields" } }
                @if let Some((msg, _)) = refused {
                    div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                }
                @if view.fields.iter().all(|(_, v)| v.is_empty()) {
                    div.tertiary { "Nothing yet" }
                } @else {
                    dl.answers {
                        @for (field, value) in view.fields.iter().filter(|(_, v)| !v.is_empty()) {
                            dt { (field.name) }
                            dd {
                                @match long_head(value) {
                                    Some(head) => details.long-note {
                                        summary { (head) "\u{2026} " span.link { "Show all" } }
                                        div { (value) }
                                    },
                                    None => (field.shown(value)),
                                }
                            }
                        }
                    }
                }
                @if can_write {
                    details.reveal open[refused.is_some()] {
                        summary.btn.btn-sm { "Edit fields" }
                        form.stack-sm method="post" action=(format!("/contacts/{id}/fields")) {
                            @for (field, value) in &view.fields {
                                @let typed = refused.and_then(|(_, typed)| typed.get(&field.input()));
                                (field_input(field, typed.unwrap_or(value)))
                            }
                            button.btn.btn-sm type="submit" { "Save" }
                        }
                    }
                }
            }
        }
    }
}

/// The opt-outs on this contact that an agent added. Only these can be removed, and only by an
/// admin: one the person gave stays.
fn added_opt_outs(view: &db::ContactView, admin: bool, id: i64) -> Markup {
    html! {
        @if !view.agent_opt_outs.is_empty() {
            section.card.section {
                div.section-head { h2.t-section { "Opt-outs added by apps" } }
                @for (channel, actor) in &view.agent_opt_outs {
                    @let what = if channel == "text" { "Texts" } else { "Email" };
                    div { (what) ", added by " (actor_words(actor, &view.names)) }
                    @if admin {
                        details.reveal {
                            summary.btn.btn-sm { "Remove " (what.to_lowercase().trim_end_matches('s')) " opt-out" }
                            form.stack-sm method="post" action=(format!("/contacts/{id}/opt-out/remove")) {
                                input type="hidden" name="channel" value=(channel);
                                p.t-meta { "Remove it only if they never asked to stop." }
                                div.form-actions { button.btn.btn-sm.btn-danger-solid type="submit" { "Yes, remove" } }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn inspector(
    view: &db::ContactView,
    me: &str,
    can_write: bool,
    admin: bool,
    id: i64,
    feedback: ContactFeedback<'_>,
    cursors: (Option<(i64, i64, i64)>, Option<db::TaskCursor>),
) -> Markup {
    let typed_tag = feedback.tag.map(|(_, typed)| typed).unwrap_or("");
    // Consent is for one number. After the number changes, this card agrees with the header and
    // the text box: what was given for the old one doesn't count.
    let said_yes = view.contact.text_consent == "yes";
    let consented = said_yes && view.contact.text_consent_phone == view.contact.phone;
    let old_number = said_yes && !consented;
    let consent_choice = feedback
        .consent
        .map(|(_, choice, _)| choice)
        .unwrap_or(if consented { "yes" } else { "none" });
    let consent_note = feedback.consent.map(|(_, _, note)| note).unwrap_or(
        view.contact
            .text_consent_note
            .as_deref()
            .filter(|_| !old_number)
            .unwrap_or(""),
    );
    html! {
        aside.stack-sm {
            section.card.section {
                div.section-head { h2.t-section { "Owner" } }
                @if let Some(email) = view.contact.owner_email.as_deref() {
                    div { (owner_label(Some(email), &view.staff)) }
                } @else {
                    div.tertiary { "Unassigned" }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Tags" } }
                @if let Some((msg, _)) = feedback.tag {
                    div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                }
                @if view.tags.is_empty() {
                    div.tertiary { "No tags" }
                } @else {
                    div.tag-list {
                        @for tag in &view.tags {
                            div.tag-pill {
                                span { (tag) }
                                @if can_write {
                                    form method="post" action=(format!("/contacts/{id}/tags")) {
                                        input type="hidden" name="tag" value=(tag);
                                        button.tag-remove type="submit" name="action" value="remove" aria-label=(format!("Remove {tag}")) { "×" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if can_write {
                    form.inline-form method="post" action=(format!("/contacts/{id}/tags")) {
                        input.input type="text" name="tag" value=(typed_tag) autocomplete="off" maxlength="200" aria-label="Tag" aria-invalid=[feedback.tag.map(|_| "true")];
                        input type="hidden" name="action" value="add";
                        button.btn.btn-sm type="submit" { "Add tag" }
                    }
                }
            }
            (custom_fields(view, can_write, id, feedback.fields.as_ref()))
            section.card.section {
                div.section-head {
                    h2.t-section { "Deals" }
                    @if view.deal_count as usize > view.deals.len() {
                        span.t-meta { (format!("{} of {}", view.deals.len(), view.deal_count)) }
                    }
                }
                @if view.deals.is_empty() {
                    div.tertiary { "No deals" }
                } @else {
                    div.rows.rows-compact {
                        @for deal in &view.deals {
                            a.row.row-dense href=(format!("/pipeline/deals/{}", deal.id)) {
                                div.row-main {
                                    span.row-title { span { (deal.title) } }
                                    span.row-sub { (deal.stage_label) }
                                }
                                span.row-end.num { (format_money(deal.value_cents, &deal.currency)) }
                            }
                        }
                    }
                }
                @if can_write {
                    div { a.btn.btn-sm href=(format!("/pipeline/deals/new?contact={id}")) { "Add deal" } }
                }
            }
            section.card.section id="tasks" {
                div.section-head {
                    h2.t-section { "Tasks" }
                    @if view.task_count as usize > view.tasks.len() {
                        span.t-meta { (format!("{} of {}", view.tasks.len(), view.task_count)) }
                    }
                }
                @if view.tasks.is_empty() {
                    div.tertiary { "No tasks" }
                } @else {
                    (task_rows(&view.tasks, &view.staff, now_ms(), &view.time_zone, &format!("/contacts/{id}"), can_write, false))
                    @if let Some(next) = view.task_next.clone() {
                        div.pager { a.btn href=(contact_href(id, cursors.0, Some(next))) { "More tasks" } }
                    }
                }
                @if can_write {
                    details.reveal.reveal-once open[feedback.task.is_some()] {
                        summary.btn.btn-sm { "Add task" }
                        (task_form(&format!("/contacts/{id}/tasks"), &view.staff, me, feedback.task.map(|(_, title, due, owner)| (title, due, owner)), feedback.task.map(|(msg, _, _, _)| msg)))
                    }
                }
            }
            (added_opt_outs(view, admin, id))
            // Before texts are connected there is nothing here to say, unless something was recorded.
            @if view.text_on || said_yes || view.texts_out.is_some() || view.asked_stop > 0 || feedback.consent.is_some() || feedback.compose_consent {
                section.card.section {
                    div.section-head { h2.t-section { "Texts" } }
                    @if let Some((msg, _, _)) = feedback.consent {
                        div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                    }
                    @if consented {
                        div {
                            "Consented"
                            @if let Some(at) = view.contact.text_consent_at.filter(|at| *at > 0) { ", " (time::moment_label(at, &view.time_zone)) }
                        }
                    } @else if old_number {
                        div { "No consent for this number" }
                    } @else {
                        div { "No consent" }
                    }
                    @if let Some(at) = view.texts_out {
                        div.flag { "Opted out of texts, " (time::moment_label(at, &view.time_zone)) }
                    }
                    @if view.asked_stop > 0 {
                        div.flag { a href="/today" { "May be asking you to stop texting" } }
                    }
                    @if let Some(phone) = view.contact.phone.as_deref().filter(|p| !crate::texts::textable(p)) {
                        div.t-meta { span.mono { (shown_phone(phone)) } " can't get texts." }
                    }
                    @if can_write {
                        details.reveal open[feedback.consent.is_some() || feedback.compose_consent] {
                            summary.btn.btn-sm { "Change consent" }
                            form.stack-sm method="post" action=(format!("/contacts/{id}/consent")) {
                                @if feedback.consent_back { input type="hidden" name="back" value="thread"; }
                                div.field {
                                    label for="consent" { "Consent" }
                                    select.select id="consent" name="consent" autofocus[feedback.compose_consent] required {
                                        // Nothing chosen for them: "No consent" already there would Save no change.
                                        @let unchosen = feedback.consent.is_none() && !consented;
                                        @if unchosen { option value="" selected disabled { "Choose" } }
                                        option value="none" selected[!unchosen && consent_choice != "yes"] { "No consent" }
                                        option value="yes" selected[consent_choice == "yes"] { "Consented" }
                                    }
                                }
                                div.field {
                                    label for="consent_note" { "Note" }
                                    input.input id="consent_note" name="note" value=(consent_note) autocomplete="off" aria-invalid=[feedback.consent.map(|_| "true")];
                                }
                                button.btn.btn-sm type="submit" { "Save" }
                            }
                        }
                    }
                }
            }
            @if !view.answers.is_empty() {
                section.card.section {
                    div.section-head { h2.t-section { "Form answers" } }
                    @for (form, at, answers) in &view.answers {
                        div.t-meta { (form) ", " (ago(now_ms(), *at).to_lowercase()) }
                        dl.answers {
                            // The message is in the timeline, under the form's name.
                            @for (field, label) in crate::inbox::FIELDS.iter().zip(["Name", "Email", "Phone", "Company"]) {
                                @if let Some(v) = answers.get(*field).and_then(Value::as_str) {
                                    dt { (label) }
                                    dd { (v) }
                                }
                            }
                            @for (field, _) in &view.fields {
                                @if let Some(v) = answers.get(&field.input()).and_then(Value::as_str) {
                                    dt { (field.name) }
                                    dd { (field.shown(v)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A form's consent record adds "form" to its name; a name that already ends in it reads twice.
fn consent_note_shown(note: &str) -> std::borrow::Cow<'_, str> {
    match note.split_once(" form, ") {
        Some((name, rest)) if name.to_lowercase().ends_with(" form") => {
            format!("{name}, {rest}").into()
        }
        _ => note.into(),
    }
}

fn timeline(
    view: &db::ContactView,
    now: i64,
    id: i64,
    cursors: (Option<(i64, i64, i64)>, Option<db::TaskCursor>),
    writes: bool,
) -> Markup {
    html! {
        section.timeline aria-label="Timeline" {
            @if view.timeline.is_empty() {
                div.card.tertiary { "Nothing yet" }
            }
            // Lines another row on the page already says. A page of nothing else shows them, so
            // "Older" never opens an empty timeline.
            @let said_twice = |row: &db::TimelineRow| row.actor.starts_with("form:")
                && (row.action.as_deref() == Some("created contact")
                    || (row.action.as_deref() == Some("sent answers")
                        && view.timeline.iter().any(|r| r.kind == "note" && r.actor == row.actor && r.at == row.at)));
            @let hide = !view.timeline.iter().all(said_twice);
            @for row in &view.timeline {
                @let form = row.actor.starts_with("form:");
                // The other half of the same answer: its message note, or its "sent answers" line.
                @let twin = |kind: &str| view.timeline.iter().find(|r| {
                    r.kind == kind && r.actor == row.actor && r.at == row.at
                        && (kind == "note" || r.action.as_deref() == Some("sent answers"))
                });
                @if hide && said_twice(row) {
                } @else if row.kind == "message" {
                    (message_card(row, view.edits.get(&row.id), &view.names, now, writes.then_some(id)))
                } @else if row.kind == "note" {
                    article.card.timeline-note {
                        div.timeline-head {
                            @match twin("activity").filter(|_| form) {
                                Some(answer) => span { (answer.text) },
                                None => span { (actor_label(&row.actor, &view.names)) },
                            }
                            span.t-meta { (ago(now, row.at)) }
                        }
                        @match long_head(&row.text) {
                            Some(head) => details.long-note {
                                summary.note-body { (head) "\u{2026} " span.link { "Show all" } }
                                div.note-body { (row.text) }
                            },
                            None => div.note-body { (row.text) },
                        }
                    }
                } @else {
                    div.timeline-quiet {
                        span {
                            @let action = row.action.as_deref().unwrap_or("changed");
                            @let missed_call = action == "called" && row.text == "missed";
                            // The page is about this contact, so "created contact" says it twice.
                            @if missed_call {
                                "Missed call"
                            } @else if action == "created contact" && row.actor.starts_with("import:") {
                                "Added by import"
                            } @else if action == "changed owner" {
                                (actor_label(&row.actor, &view.names)) " changed the owner to "
                                (owner_label(Some(row.text.as_str()).filter(|t| !t.is_empty()), &view.names))
                            } @else {
                                @let action = if action == "created contact" { "added this contact" } else { action };
                                (format!("{} {action}", actor_label(&row.actor, &view.names)))
                            }
                            @if !row.text.is_empty() && !missed_call && action != "changed owner" {
                                ": "
                                @if form { (consent_note_shown(&row.text)) } @else { (row.text) }
                            }
                        }
                        span.t-meta { (ago(now, row.at)) }
                    }
                }
            }
            @if let Some((at, sort, rowid)) = view.timeline_next {
                div.pager { a.btn href=(contact_href(id, Some((at, sort, rowid)), cursors.1)) { "Older" } }
            }
        }
    }
}

/// The start of a note too long to show whole in the timeline, ending at a space.
fn long_head(text: &str) -> Option<&str> {
    text.char_indices().nth(600)?;
    let head = &text[..text
        .char_indices()
        .nth(400)
        .map_or(text.len(), |(at, _)| at)];
    Some(
        head.rsplit_once(char::is_whitespace)
            .map_or(head, |(start, _)| start)
            .trim_end(),
    )
}

/// A message in the timeline: what it is, where it got to, and its text.
fn message_card(
    row: &db::TimelineRow,
    edit: Option<&db::Edit>,
    names: &[db::StaffRow],
    now: i64,
    // The contact, for a reader who may write to them.
    writes: Option<i64>,
) -> Markup {
    let mut parts = row.actor.splitn(7, ':');
    let (direction, state, code, channel, flag, unchecked) = (
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("email"),
        parts.next().unwrap_or(""),
        parts.next().unwrap_or("") == "unchecked",
    );
    let booking = parts.next().and_then(|id| id.parse().ok());
    let text = channel == "text";
    let word = match state {
        "waiting" => "Waiting for you".to_owned(),
        "queued" => "Waiting to send".to_owned(),
        "sending" => "Sending".to_owned(),
        "sent" => "Sent".to_owned(),
        "delivered" => "Delivered".to_owned(),
        "unconfirmed" => "Not confirmed".to_owned(),
        _ => String::new(),
    };
    let not_sent = || {
        format!(
            "Not sent: {}",
            crate::send::reason(channel, code).to_lowercase()
        )
    };
    // The same words have gone since: said plainly, with nothing to do about it.
    let word = if state == "resent" { not_sent() } else { word };
    let failed = (state == "failed").then(not_sent);
    let subject = row.action.as_deref().unwrap_or("");
    html! {
        article.card.timeline-note {
            div.timeline-head {
                span {
                    @match (direction, text) {
                        ("in", true) => "Text received",
                        ("in", false) => "Email received",
                        (_, true) => "Text",
                        _ => "Email",
                    }
                }
                span.t-meta {
                    @if !word.is_empty() { (word) ", " }
                    (ago(now, row.at).to_lowercase())
                }
            }
            @if let Some(said) = &failed {
                (crate::conversations::failed_notice(said, writes.and_then(|contact| crate::conversations::failed_step(contact, row.id, code, booking))))
            }
            @if !subject.is_empty() { div.row-title { (subject) } }
            div.note-body { (row.text) }
            @if let Some(e) = edit {
                div.t-meta { "Edited by " (actor_label(&e.by, names)) " before sending" }
                details.original {
                    summary { "What it said first" }
                    @if let Some(s) = e.subject.as_deref().filter(|s| !s.is_empty()) { div.row-title { (s) } }
                    div.note-body { (e.body) }
                }
            }
            @if let Some(f) = message_flag(flag, unchecked && !text) { div.t-meta.flag { (f) } }
        }
    }
}

/// The plain words a message in carries, if any.
pub(crate) fn message_flag(flag: &str, unchecked: bool) -> Option<&'static str> {
    match flag {
        "stop" => Some("Opted out of texts"),
        "start" => Some("Asked to get texts again"),
        "asked_stop" => Some("May be asking you to stop texting"),
        _ if unchecked => Some("Sender not confirmed"),
        _ => None,
    }
}

/// A contact page with the box for changing consent open and focused. No #fragment: a browser
/// that has one to scroll to leaves autofocus alone.
pub(crate) fn consent_href(id: i64) -> String {
    format!("/contacts/{id}?compose=consent")
}

const NO_CONSENT: &str = "No consent to texts.";

/// Why this contact can't be texted now, if anything stops it.
fn text_block(view: &db::ContactView) -> Option<&'static str> {
    let c = &view.contact;
    let phone = c.phone.as_deref()?;
    if !crate::texts::textable(phone) {
        Some("This number can't get texts.")
    } else if view.texts_out.is_some() {
        Some("Opted out of texts.")
    } else if c.text_consent != "yes" || c.text_consent_phone.as_deref() != Some(phone) {
        Some(NO_CONSENT)
    } else {
        None
    }
}

/// Where the box for a way of writing would be, while a daily limit has closed it: when it
/// opens again, on show before anyone types. Words already sent from an open page are kept.
fn limited(id: &str, note: Option<&str>, refused: Option<(&str, &str, &str)>) -> Markup {
    html! {
        div.stack-sm id=(id) {
            @if let Some((problem, subject, body)) = refused {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (problem) } } }
                @if !subject.is_empty() { input.input readonly aria-label="Subject" value=(subject); }
                textarea.textarea rows="4" readonly aria-label="Message" { (body) }
            }
            @if let Some(note) = note { p.t-meta { (note) } }
        }
    }
}

/// Cx Agent's draft for this way of writing: its subject and words. Words a refused send kept
/// are never replaced by it.
fn suggested<'a>(view: &'a db::ContactView, channel: &str) -> Option<(&'a str, &'a str)> {
    match &view.cx {
        // One that would also book is sent from the conversation, where that is ticked.
        Some(crate::cx::Note::Draft {
            channel: c,
            subject,
            body,
            book: None,
            ..
        }) if c == channel => Some((subject, body)),
        _ => None,
    }
}

fn text_box(view: &db::ContactView, id: i64, feedback: &ContactFeedback<'_>) -> Markup {
    let draft = suggested(view, "text").filter(|_| feedback.text.is_none());
    let (problem, body) = match &feedback.text {
        Some((msg, body)) => (Some(msg.as_str()), *body),
        None => (None, draft.map_or("", |(_, body)| body)),
    };
    html! {
        details.card.note-box id="text" open[problem.is_some() || draft.is_some() || feedback.compose_text] {
            summary { "Text" }
            @if let Some(why) = text_block(view) {
                div.stack-sm {
                    div.tertiary { (why) }
                    @if why == NO_CONSENT { div { a.btn.btn-sm href=(consent_href(id)) { "Change consent" } } }
                }
            } @else {
                @if let Some(msg) = problem {
                    div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                }
                form.stack-sm method="post" action=(format!("/contacts/{id}/text")) {
                    (shown_fields(Some(view.last_message), view.last_inbound))
                    @if draft.is_some() { (crate::cx_ui::suggested()) }
                    div.field {
                        label for="text-body" { "Message" }
                        textarea.textarea id="text-body" name="body" rows=(crate::cx_ui::fit(body, 3)) data-fit="" maxlength="1600" autocomplete="off" data-text-count="text-count" autofocus[feedback.compose_text] { (body) }
                    }
                    // The script fills this in once it shows the live count; without it, Send shows the count first.
                    input type="hidden" name="seen" value="" data-text-seen="";
                    div.form-actions {
                        output.t-meta id="text-count" aria-live="polite" { (crate::texts::length_words(body)) }
                        button.btn.btn-primary type="submit" { "Send text" }
                    }
                }
            }
        }
    }
}

fn email_box(view: &db::ContactView, id: i64, feedback: &ContactFeedback<'_>) -> Markup {
    let draft = suggested(view, "email").filter(|_| feedback.email.is_none());
    let answering = draft.and_then(|(subject, _)| crate::conversations::reply_subject(subject));
    let (problem, subject, body) = match &feedback.email {
        Some((msg, subject, body)) => (Some(msg.as_str()), *subject, *body),
        None => (
            None,
            answering.as_deref().unwrap_or(""),
            draft.map_or("", |(_, body)| body),
        ),
    };
    html! {
        // Open while nothing else is being written, so one button on the page is highlighted.
        details.card.note-box id="email" open[problem.is_some() || draft.is_some() || (!view.unsubscribed && feedback.text.is_none() && feedback.note.is_none() && suggested(view, "text").is_none())] {
            summary { "Email" }
            @if view.unsubscribed {
                div.tertiary { "Unsubscribed from email" }
            } @else {
                @if let Some(msg) = problem {
                    div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                }
                form.stack-sm method="post" action=(format!("/contacts/{id}/email")) {
                    (shown_fields(Some(view.last_message), view.last_inbound))
                    @if draft.is_some() { (crate::cx_ui::suggested()) }
                    div.field {
                        label for="email-subject" { "Subject" }
                        input.input id="email-subject" name="subject" value=(subject) maxlength="200" autocomplete="off" aria-invalid=[problem.filter(|p| p.starts_with("Add a subject")).map(|_| "true")];
                    }
                    div.field {
                        label for="email-body" { "Message" }
                        textarea.textarea id="email-body" name="body" rows=(crate::cx_ui::fit(body, 5)) data-fit="" maxlength="10000" autocomplete="off" aria-invalid=[problem.filter(|p| p.starts_with("Write a message")).map(|_| "true")] { (body) }
                    }
                    div.form-actions { button.btn.btn-primary type="submit" { "Send email" } }
                }
            }
        }
    }
}

fn contact_page_markup(
    me: &Person,
    h: &HeaderMap,
    view: db::ContactView,
    id: i64,
    feedback: ContactFeedback<'_>,
    cursors: (Option<(i64, i64, i64)>, Option<db::TaskCursor>),
) -> Markup {
    let c = &view.contact;
    let title = contact_title(c);
    let can_write = me.role.can_write();
    let back = format!("/contacts/{id}");
    let page_path = back.clone();
    let now = now_ms();
    let typed_note = feedback.note.map(|(_, typed)| typed).unwrap_or("");
    // An agent gets no message box: it would offer the answer past the limit that only a person gets.
    let can_send = can_write && me.agent.is_none() && c.archived_at.is_none();
    let can_email = can_send && view.email_on && c.email.is_some();
    let can_text = can_send && view.text_on && c.phone.is_some();
    let email_primary = can_email && !view.unsubscribed && view.email_limit.is_none();
    let text_open = can_text && text_block(&view).is_none() && view.text_limit.is_none();
    // A box holding a draft is open, so it counts as writing.
    let composing = feedback.email.is_some()
        || feedback.text.is_some()
        || (email_primary && suggested(&view, "email").is_some())
        || (text_open && suggested(&view, "text").is_some());
    // The note is the primary action until Email or Text leads, or one of their boxes is open.
    let can_message = email_primary || text_open;
    let note_class = if can_message || (composing && (can_email || can_text)) {
        "btn"
    } else {
        "btn btn-primary"
    };
    let body = html! {
        main.page.page-wide {
            div.object-head {
                span.tile.tile-40 { (initials(&c.first_name, &c.last_name, &title)) }
                div.object-id {
                    h1.t-page {
                        (title)
                        @if c.archived_at.is_some() { " " span.badge { "Archived" } }
                    }
                    div.object-sub.t-meta {
                        @if let Some(email) = c.email.as_ref().filter(|e| **e != title) { span.mono { (email) } }
                        @if let Some(phone) = &c.phone {
                            @if shown_phone(phone) != title { span.mono { (shown_phone(phone)) } }
                            // Whether this number may get texts, at a glance (consent is for it alone).
                            @if view.text_on {
                                span {
                                    @if view.texts_out.is_some() { "Opted out of texts" }
                                    @else if c.text_consent == "yes" && c.text_consent_phone.as_deref() == Some(phone) { "Consented to texts" }
                                    @else { "No consent to texts" }
                                }
                            }
                        }
                        @if !c.company.is_empty() { span { (c.company) } }
                    }
                }
                @if can_write {
                    div.object-actions {
                        a.btn href=(format!("/contacts/{id}/edit")) { "Edit" }
                        details.actions-menu {
                            summary.btn.btn-icon aria-label="More actions" { (icon(DOTS)) }
                            div.menu {
                                @if c.archived_at.is_some() {
                                    form method="post" action=(format!("/contacts/{id}/restore")) {
                                        button.menu-item type="submit" { "Restore" }
                                    }
                                } @else {
                                    form method="post" action=(format!("/contacts/{id}/archive")) {
                                        button.menu-item type="submit" { "Archive" }
                                    }
                                }
                                @if me.role == crate::auth::Role::Admin {
                                    a.menu-item.menu-danger href=(format!("/contacts/{id}/delete")) { "Delete" }
                                }
                            }
                        }
                    }
                }
            }
            div.split {
                div.stack {
                    @if let Some(line) = view.cx.as_ref().and_then(crate::cx::Note::line) { (crate::cx_ui::handed_off(line)) }
                    @if let Some(crate::cx::Note::Draft { book: Some(_), .. }) = &view.cx {
                        (crate::cx_ui::booking_waits(id))
                    }
                    @if !can_write { p.t-meta { "You can see contacts but not change them." } }
                    // Nothing to write with because nothing is connected: say so, as the thread does.
                    @if can_send && !can_message {
                        @let off = if c.email.is_some() && !view.email_on {
                            Some(("Email isn't connected.", "An admin can connect it in Settings.", "/settings/email", "Connect email"))
                        } else if c.phone.is_some() && !view.text_on && !can_email {
                            Some(("Texts aren't connected.", "An admin can connect them in Settings.", "/settings/texts", "Connect texts"))
                        } else {
                            None
                        };
                        @if let Some((line, who, href, label)) = off {
                            @if me.role == crate::auth::Role::Admin {
                                div.stack-sm { p.t-meta { (line) } div { a.btn.btn-sm href=(href) { (label) } } }
                            } @else {
                                p.t-meta { (line) " " (who) }
                            }
                        }
                    }
                    // No consent: the header says so and the Texts card changes it. A refused text still shows.
                    @let texts = can_text && (feedback.text.is_some() || text_block(&view) != Some(NO_CONSENT));
                    // The contact's own limit closes both ways: said once, over both.
                    @let both = view.email_limit.as_deref().zip(view.text_limit.as_deref())
                        .filter(|_| can_email && texts)
                        .and_then(|(email, text)| crate::send::said_once(email, text));
                    @if can_email {
                        @if let Some(note) = &view.email_limit {
                            (limited("email", Some(both.as_deref().unwrap_or(note)), feedback.email.as_ref().map(|(p, s, b)| (p.as_str(), *s, *b))))
                        } @else {
                            (email_box(&view, id, &feedback))
                        }
                    }
                    @if texts {
                        @if let Some(note) = &view.text_limit {
                            (limited("text", both.is_none().then_some(note.as_str()), feedback.text.as_ref().map(|(p, b)| (p.as_str(), "", *b))))
                        } @else {
                            (text_box(&view, id, &feedback))
                        }
                    }
                    @if can_write {
                        details.card.note-box open {
                            summary { "Add a note" }
                            @if let Some((message, _)) = feedback.note {
                                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (message) } } }
                            }
                            form.stack-sm method="post" action=(format!("/contacts/{id}/notes")) {
                                textarea.textarea id="note" name="body" rows="3" autocomplete="off" aria-label="Note" aria-invalid=[feedback.note.map(|_| "true")] { (typed_note) }
                                div.form-actions { button class=(note_class) type="submit" { "Save note" } }
                            }
                        }
                    }
                    (timeline(&view, now, id, cursors.clone(), can_send))
                }
                (inspector(&view, &me.email, can_write, me.role == crate::auth::Role::Admin, id, feedback, cursors))
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &back,
        &title,
        &[("Contacts", "/contacts"), (&title, &page_path)],
        body,
    )
}

#[derive(Deserialize, Default)]
pub struct ContactPageQuery {
    timeline_from: Option<String>,
    tasks_from: Option<String>,
    compose: Option<String>,
    back: Option<String>,
}

fn task_cursor(raw: &str) -> Option<db::TaskCursor> {
    let mut parts = raw.split('.');
    let done = parts.next()?.parse().ok()?;
    let undated = parts.next()?.parse().ok()?;
    let due = parts.next()?;
    if time::date_from_input(due).is_err() {
        return None;
    }
    let negative_id = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((done, undated, due.to_owned(), negative_id))
}

fn contact_href(
    id: i64,
    timeline: Option<(i64, i64, i64)>,
    tasks: Option<db::TaskCursor>,
) -> String {
    let mut query = Vec::new();
    if let Some((at, sort, rowid)) = timeline {
        query.push(format!("timeline_from={at}.{sort}.{rowid}"));
    }
    if let Some((done, undated, due, negative_id)) = tasks {
        query.push(format!("tasks_from={done}.{undated}.{due}.{negative_id}"));
    }
    if query.is_empty() {
        format!("/contacts/{id}")
    } else {
        format!("/contacts/{id}?{}", query.join("&"))
    }
}

fn timeline_cursor(raw: &str) -> Option<(i64, i64, i64)> {
    let mut parts = raw.split('.');
    let at = parts.next()?.parse().ok()?;
    let sort = parts.next()?.parse().ok()?;
    let id = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((at, sort, id))
}

pub async fn contact_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ContactPageQuery>,
) -> Response {
    let from = q.timeline_from.as_deref().and_then(timeline_cursor);
    let task_from = q.tasks_from.as_deref().and_then(task_cursor);
    match load_contact_page(&s, id, from, task_from.clone()).await {
        Ok(Some(view)) => contact_page_markup(
            &me,
            &h,
            view,
            id,
            ContactFeedback {
                compose_consent: q.compose.as_deref() == Some("consent"),
                consent_back: q.back.as_deref() == Some("thread"),
                compose_text: q.compose.as_deref() == Some("text"),
                ..Default::default()
            },
            (from, task_from),
        )
        .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

async fn note_problem_response(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    message: &'static str,
    typed: &str,
) -> Response {
    match load_contact(s, id).await {
        Ok(Some(view)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            contact_page_markup(
                me,
                h,
                view,
                id,
                ContactFeedback {
                    note: Some((message, typed)),
                    ..Default::default()
                },
                (None, None),
            ),
        )
            .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

async fn contact_input_problem(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    status: StatusCode,
    feedback: ContactFeedback<'_>,
) -> Response {
    match load_contact(s, id).await {
        Ok(Some(view)) => (
            status,
            contact_page_markup(me, h, view, id, feedback, (None, None)),
        )
            .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct NoteForm {
    body: String,
}

pub async fn add_note(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<NoteForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let body = clean_note(&f.body);
    if body.is_empty() {
        return note_problem_response(&s, &me, &h, id, "Add a note.", &f.body).await;
    }
    if body.chars().count() > 10_000 {
        return note_problem_response(
            &s,
            &me,
            &h,
            id,
            "Keep notes under 10,000 characters.",
            &f.body,
        )
        .await;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::add_note(c, id, &body, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct EmailForm {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    after: Option<i64>,
    #[serde(default)]
    through: i64,
}

/// Saves the custom fields that changed; one left as it was keeps who wrote it.
pub async fn save_fields(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(typed): Form<HashMap<String, String>>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let sent = typed.clone();
    let saved = s.db.call(move |c| {
        if db::contact(c, id)?.is_none() {
            return Ok(None);
        }
        let mut new = Vec::new();
        for (field, held) in fields::on_contact(c, id)? {
            let Some(raw) = sent.get(&field.input()).filter(|raw| **raw != held) else {
                continue;
            };
            match field.read(raw) {
                Ok(value) => new.push((field, value)),
                Err(problem) => return Ok(Some(Err(format!("{}: {problem}", field.name)))),
            }
        }
        let trusted = fields::trusted(c, &actor)?;
        fields::set(c, id, &new, &actor, trusted, now_ms())?;
        Ok(Some(Ok(())))
    });
    match saved.await {
        Ok(Some(Ok(()))) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(Some(Err(problem))) => {
            let feedback = ContactFeedback {
                fields: Some((problem, &typed)),
                ..Default::default()
            };
            contact_input_problem(&s, &me, &h, id, StatusCode::UNPROCESSABLE_ENTITY, feedback).await
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

/// What is wrong with an email as typed, from the contact page or a conversation: `typed` is the
/// subject before it was made one line.
pub(crate) fn email_problem(typed: &str, subject: &str, body: &str) -> Option<&'static str> {
    if subject.is_empty() {
        Some("Add a subject.")
    } else if typed.chars().count() > 200 {
        Some("Add a subject under 200 characters.")
    } else if body.is_empty() {
        Some("Write a message.")
    } else if body.chars().count() > 10_000 {
        Some("Write a message under 10,000 characters.")
    } else {
        None
    }
}

/// The same for a text; `typed` is the text before it was cleaned.
pub(crate) fn text_problem(typed: &str, body: &str) -> Option<&'static str> {
    if body.is_empty() {
        Some("Write a text.")
    } else if typed.chars().count() > 1600 {
        Some("Write a text under 1,600 characters.")
    } else if crate::texts::segments(body).1 > crate::texts::MAX_SEGMENTS {
        Some("Keep it to 10 texts or fewer.")
    } else {
        None
    }
}

/// A person emails a contact from the contact page. It is checked here and again
/// when it goes; it goes once the provider catch-up read at start is done.
pub async fn send_email(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<EmailForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let subject = crate::send::one_line(&f.subject, 200);
    let body = clean_note(&f.body);
    let problem = match email_problem(&f.subject, &subject, &body).map(str::to_owned) {
        Some(p) => Some(p),
        None => {
            let actor = actor_of(&me);
            let now = now_ms();
            let shown = crate::send::Shown {
                after: f.after,
                through: f.through,
                ..Default::default()
            };
            match s
                .db
                .call(move |c| {
                    let subject = Some(subject.as_str());
                    crate::send::queue_person(c, "email", id, subject, &body, &actor, &shown, now)
                })
                .await
            {
                Ok(Ok(_)) => {
                    s.outbox.notify_one();
                    return Redirect::to(&format!("/contacts/{id}")).into_response();
                }
                Ok(Err(r)) => Some(format!(
                    "Not sent. {}.",
                    crate::send::reason("email", r.code())
                )),
                Err(_) => return oops(),
            }
        }
    };
    let message = problem.unwrap_or_default();
    match load_contact(&s, id).await {
        Ok(Some(view)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            contact_page_markup(
                &me,
                &h,
                view,
                id,
                ContactFeedback {
                    email: Some((message, &f.subject, &f.body)),
                    ..Default::default()
                },
                (None, None),
            ),
        )
            .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct TextForm {
    #[serde(default)]
    body: String,
    #[serde(default)]
    seen: String,
    after: Option<i64>,
    #[serde(default)]
    through: i64,
}

/// The step before a text goes when the page could not show its length as it was typed: the
/// number, the text and how many texts it takes, then Send.
pub(crate) struct TextConfirm<'a> {
    pub contact: &'a db::Contact,
    pub texts_out: bool,
    pub body: &'a str,
    /// Where Send posts, with the hidden fields it carries on.
    pub action: &'a str,
    pub fields: Markup,
    /// Where Cancel and the breadcrumb go, under which list.
    pub back: &'a str,
    pub list: (&'a str, &'a str),
}

pub(crate) fn text_confirm(me: &Person, h: &HeaderMap, ask: TextConfirm) -> Markup {
    let contact = ask.contact;
    let title = contact_title(contact);
    let page = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Send this text?" } }
            form.stack-sm method="post" action=(ask.action) data-land=[ask.action.starts_with("/conversations/").then_some("#latest")] {
                div.field {
                    label { "To" }
                    div {
                        @let number = shown_phone(contact.phone.as_deref().unwrap_or(""));
                        (title) @if number != title { " " span.mono { (number) } }
                        div.t-meta {
                            (crate::outbox_ui::text_consent_words(
                                ask.texts_out,
                                contact.text_consent == "yes"
                                    && contact.text_consent_phone == contact.phone
                                    && contact.text_consent_at.is_some(),
                                &consent_note_shown(contact.text_consent_note.as_deref().unwrap_or("")),
                            ))
                        }
                    }
                }
                div.field {
                    label for="body" { "Text" }
                    textarea.textarea id="body" name="body" rows="5" maxlength="1600" { (ask.body) }
                }
                div.t-meta { (crate::texts::length_words(ask.body)) }
                (ask.fields)
                input type="hidden" name="seen" value="1";
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Send text" }
                    a.btn href=(ask.back) { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        ask.back,
        "Send this text?",
        &[ask.list, (&title, ask.back), ("Text", "")],
        page,
    )
}

/// The hidden fields saying what the page showed when a message was written on it.
pub(crate) fn shown_fields(after: Option<i64>, through: i64) -> Markup {
    html! {
        @if let Some(after) = after { input type="hidden" name="after" value=(after) data-keep=""; }
        input type="hidden" name="through" value=(through);
    }
}

/// A person texts a contact from the contact page. The length is shown before it goes; it is
/// checked here (consent, opt-out, number, limits) and again when it goes.
pub async fn send_text(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TextForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let body = clean_note(&f.body);
    let problem = match text_problem(&f.body, &body).map(str::to_owned) {
        Some(p) => Some(p),
        None if f.seen != "1" => {
            return match load_contact(&s, id).await {
                Ok(Some(view)) => {
                    let back = format!("/contacts/{id}");
                    let ask = TextConfirm {
                        contact: &view.contact,
                        texts_out: view.texts_out.is_some(),
                        body: &body,
                        action: &format!("/contacts/{id}/text"),
                        fields: shown_fields(f.after, f.through),
                        back: &back,
                        list: ("Contacts", "/contacts"),
                    };
                    text_confirm(&me, &h, ask).into_response()
                }
                Ok(None) => not_found().await,
                Err(_) => oops(),
            };
        }
        None => {
            let actor = actor_of(&me);
            let now = now_ms();
            let shown = crate::send::Shown {
                after: f.after,
                through: f.through,
                ..Default::default()
            };
            match s
                .db
                .call(move |c| {
                    crate::send::queue_person(c, "text", id, None, &body, &actor, &shown, now)
                })
                .await
            {
                Ok(Ok(_)) => {
                    s.outbox.notify_one();
                    return Redirect::to(&format!("/contacts/{id}")).into_response();
                }
                Ok(Err(r)) => Some(format!(
                    "Not sent. {}.",
                    crate::send::reason("text", r.code())
                )),
                Err(_) => return oops(),
            }
        }
    };
    let message = problem.unwrap_or_default();
    match load_contact(&s, id).await {
        Ok(Some(view)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            contact_page_markup(
                &me,
                &h,
                view,
                id,
                ContactFeedback {
                    text: Some((message, &f.body)),
                    ..Default::default()
                },
                (None, None),
            ),
        )
            .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct TagForm {
    tag: String,
    action: String,
}

pub async fn tag_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TagForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    // Old tags stay removable whatever they hold.
    let adding = f.action == "add";
    let tags = if adding {
        new_tags(&f.tag)
    } else {
        Some(vec![tag_name(&f.tag)])
            .filter(|t| !t[0].is_empty())
            .ok_or("Add a tag.")
    };
    let tags = match tags {
        Ok(tags) => tags,
        Err(msg) => {
            return contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::UNPROCESSABLE_ENTITY,
                ContactFeedback {
                    tag: Some((msg, &f.tag)),
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let add = match f.action.as_str() {
        "add" => true,
        "remove" => false,
        _ => {
            return contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::BAD_REQUEST,
                ContactFeedback {
                    tag: Some(("Pick add or remove.", &f.tag)),
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| {
            let tx = db::unit(c)?;
            let (mut had, mut found) = (true, true);
            for tag in &tags {
                had &= db::has_tag(&tx, id, tag)?;
                found &= db::tag_contact(&tx, id, tag, add, &actor, now)?;
            }
            tx.commit()?;
            Ok((!(add && had)).then_some(found))
        })
        .await
    {
        Ok(Some(true)) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(Some(false)) => not_found().await,
        Ok(None) => {
            contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::CONFLICT,
                ContactFeedback {
                    tag: Some(("It already has this tag.", "")),
                    ..Default::default()
                },
            )
            .await
        }
        Err(_) => oops(),
    }
}

const TAG_MAX: usize = 50;
const LONG_TAG: &str = "Keep tags to 50 characters.";

/// A tag's one spelling: lower case, one space between words.
pub(crate) fn tag_name(typed: &str) -> String {
    let words: Vec<String> = typed
        .split_whitespace()
        .map(clean)
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ").to_lowercase()
}

/// The tags in what was typed or sent. A comma or a semicolon parts two, as in a list or a file.
pub(crate) fn tag_parts(typed: &str) -> impl Iterator<Item = String> {
    typed
        .split([',', ';'])
        .map(tag_name)
        .filter(|t| !t.is_empty())
}

/// `tag_parts`, whoever adds them, each with why it can't be added if it can't.
pub(crate) fn split_tags(
    typed: &str,
) -> impl Iterator<Item = Result<String, (String, &'static str)>> {
    tag_parts(typed).map(|tag| {
        if tag.chars().count() > TAG_MAX {
            Err((tag, LONG_TAG))
        } else {
            Ok(tag)
        }
    })
}

/// `split_tags` where all have to be fine, and there has to be one.
pub(crate) fn new_tags(typed: &str) -> Result<Vec<String>, &'static str> {
    let tags: Vec<String> = split_tags(typed)
        .collect::<Result<_, _>>()
        .map_err(|(_, why)| why)?;
    if tags.is_empty() {
        return Err("Add a tag.");
    }
    Ok(tags)
}

#[derive(Deserialize)]
pub struct ConsentForm {
    consent: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    back: String,
}

pub async fn set_consent(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<ConsentForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let consent_back = f.back == "thread";
    let yes = match f.consent.as_str() {
        "yes" => true,
        "none" => false,
        _ => {
            return contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::BAD_REQUEST,
                ContactFeedback {
                    consent: Some(("Pick Consented or No consent.", &f.consent, &f.note)),
                    consent_back,
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let note = clean(&f.note);
    let problem = if note.is_empty() {
        Some(if yes {
            "Say how they agreed."
        } else {
            "Say what changed."
        })
    } else if note.chars().count() > 500 {
        Some("Keep the note under 500 characters.")
    } else {
        None
    };
    if let Some(msg) = problem {
        return contact_input_problem(
            &s,
            &me,
            &h,
            id,
            StatusCode::UNPROCESSABLE_ENTITY,
            ContactFeedback {
                consent: Some((msg, &f.consent, &f.note)),
                consent_back,
                ..Default::default()
            },
        )
        .await;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::set_consent(c, id, yes, &note, &actor, now))
        .await
    {
        Ok(db::ConsentSet::Yes) => Redirect::to(&if consent_back {
            format!("/conversations/{id}#latest")
        } else if yes {
            format!("/contacts/{id}?compose=text")
        } else {
            format!("/contacts/{id}")
        })
        .into_response(),
        Ok(db::ConsentSet::Missing) => not_found().await,
        Ok(db::ConsentSet::NoPhone) => {
            contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::UNPROCESSABLE_ENTITY,
                ContactFeedback {
                    consent: Some(("Add a phone number first.", &f.consent, &f.note)),
                    consent_back,
                    ..Default::default()
                },
            )
            .await
        }
        Err(_) => oops(),
    }
}

pub async fn add_contact_task(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TaskForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let typed = (
        f.title.as_str(),
        f.due_date.as_str(),
        f.owner_email.as_str(),
    );
    let n = match validate_task(&f) {
        Ok(n) => n,
        Err((_, msg, _)) => {
            return contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::UNPROCESSABLE_ENTITY,
                ContactFeedback {
                    task: Some((msg, typed.0, typed.1, typed.2)),
                    ..Default::default()
                },
            )
            .await;
        }
    };
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::add_contact_task(c, id, &n, &actor, now))
        .await
    {
        Ok(TaskWrite::Yes(_)) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(TaskWrite::ParentMissing) => not_found().await,
        Ok(TaskWrite::OwnerUnknown) => {
            contact_input_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::UNPROCESSABLE_ENTITY,
                ContactFeedback {
                    task: Some(("Pick someone in Owner.", typed.0, typed.1, typed.2)),
                    ..Default::default()
                },
            )
            .await
        }
        Err(_) => oops(),
    }
}

pub async fn archive_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::archive_contact(c, id, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn restore_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::restore_contact(c, id, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct OptOutForm {
    // Defaulted, so anyone but an admin hears why before anything about the form.
    #[serde(default)]
    channel: String,
}

/// An admin undoes an opt-out an agent added.
pub async fn remove_opt_out(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Form(f): Form<OptOutForm>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return bare(
            StatusCode::FORBIDDEN,
            "Only an admin can remove an opt-out.",
        );
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| crate::inbox::remove_agent_opt_out(c, id, &f.channel, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&format!("/contacts/{id}")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

fn delete_page(
    me: &Person,
    h: &HeaderMap,
    c: &Contact,
    deal_count: i64,
    upcoming: i64,
    problem: Option<&'static str>,
) -> Markup {
    let title = contact_title(c);
    let path = format!("/contacts/{}/delete", c.id);
    let removed = match deal_count {
        0 => "notes, tags and tasks".to_owned(),
        1 => "notes, tags, tasks and 1 deal".to_owned(),
        n => format!("notes, tags, tasks and {n} deals"),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Delete contact" } }
            @if let Some(msg) = problem {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
            }
            form.stack method="post" action=(path) {
                p { "Deleting removes the contact, " (removed) " with their history. Archiving instead keeps everything. Their opt-outs are kept." }
                @if upcoming > 0 { p { "It also deletes " (upcoming) (if upcoming == 1 { " upcoming booking." } else { " upcoming bookings." }) } }
                div.field {
                    label for="name" { "Type the contact's name: " strong { (title) } }
                    input.input id="name" name="name" autocomplete="off";
                }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Delete contact" }
                    a.btn href=(format!("/contacts/{}", c.id)) { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &format!("/contacts/{}", c.id),
        "Delete contact",
        &[("Contacts", "/contacts"), ("Delete contact", &path)],
        body,
    )
}

pub async fn delete_contact_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return admin_refused();
    }
    match load_contact(&s, id).await {
        Ok(Some(view)) => delete_page(
            &me,
            &h,
            &view.contact,
            view.deal_count,
            view.upcoming_bookings,
            None,
        )
        .into_response(),
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct DeleteForm {
    name: String,
}

pub async fn delete_contact(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<DeleteForm>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return admin_refused();
    }
    let view = match load_contact(&s, id).await {
        Ok(Some(view)) => view,
        Ok(None) => return not_found().await,
        Err(_) => return oops(),
    };
    let title = contact_title(&view.contact);
    if f.name.trim().to_lowercase() != title.trim().to_lowercase() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            delete_page(
                &me,
                &h,
                &view.contact,
                view.deal_count,
                view.upcoming_bookings,
                Some("Type the contact's name."),
            ),
        )
            .into_response();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::delete_contact(c, id, &actor, now))
        .await
    {
        Ok(true) => Redirect::to("/contacts?saved=deleted").into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

/// ISO 4217 minor units for the currencies that do not use two. `value_cents` is the
/// minor-unit integer for whichever currency the row holds; the name is the schema's.
pub(crate) fn currency_minor_units(currency: &str) -> u32 {
    match currency {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        "CLF" => 4,
        _ => 2,
    }
}

fn safe_back(raw: &str, fallback: &str) -> String {
    if raw.starts_with('/')
        && !raw.starts_with("//")
        && raw
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'\\')
    {
        raw.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn task_contact_title(task: &db::Task) -> String {
    title_of(
        &task.contact_first_name,
        &task.contact_last_name,
        task.contact_email.as_deref(),
        task.contact_phone.as_deref(),
    )
}

fn due_is_overdue(due: &str, now: i64, zone: &str) -> bool {
    let Ok(date) = time::date_from_input(due) else {
        return false;
    };
    let Ok(today) = time::date_at_ms(now, zone) else {
        return false;
    };
    date < today
}

pub(crate) fn due_label(due: &str, now: i64, zone: &str) -> String {
    let Ok(date) = time::date_from_input(due) else {
        return "No date".into();
    };
    let Ok(today) = time::date_at_ms(now, zone) else {
        return "No date".into();
    };
    let when = if date.year() == today.year() {
        date.strftime("%a %-d %b").to_string()
    } else {
        date.strftime("%a %-d %b %Y").to_string()
    };
    if date < today {
        format!("Overdue · {when}")
    } else if date == today {
        "Today".into()
    } else {
        when
    }
}

fn task_check(task: &db::Task, back: &str, can_write: bool) -> Markup {
    // A viewer gets no circle: it would look like a box to tick.
    if !can_write {
        return html! {};
    }
    let done = task.done_at.is_some();
    let action = if done {
        format!("/tasks/{}/reopen", task.id)
    } else {
        format!("/tasks/{}/done", task.id)
    };
    let label = if done {
        format!("Reopen {}", task.title)
    } else {
        format!("Done {}", task.title)
    };
    html! {
        // Back at the list, not the top of the page. `saved` makes it a new address, so it loads.
        form method="post" action=(action) data-land="?saved=task#tasks" {
            input type="hidden" name="back" value=(back);
            button.task-check type="submit" aria-label=(label) aria-pressed=(done) {
                @if done { "✓" }
            }
        }
    }
}

fn task_rows(
    tasks: &[db::Task],
    staff: &[db::StaffRow],
    now: i64,
    zone: &str,
    back: &str,
    can_write: bool,
    context: bool,
) -> Markup {
    html! {
        div.rows.rows-compact {
            @for task in tasks {
                div.task-row.row.row-dense {
                    (task_check(task, back, can_write))
                    div.row-main {
                        span.row-title {
                            span class=[task.done_at.is_some().then_some("task-done")] { (task.title) }
                        }
                        @if !task.body.is_empty() { div.diff-detail { (task.body) } }
                        span.row-sub {
                            @if context {
                                @if let Some(contact) = task.contact_id {
                                    a.link-quiet href=(format!("/contacts/{contact}")) { (task_contact_title(task)) }
                                }
                                @if let (Some(deal), Some(title)) = (task.deal_id, task.deal_title.as_deref()) {
                                    " · "
                                    a.link-quiet href=(format!("/pipeline/deals/{deal}")) { (title) }
                                }
                                " · " (owner_label(task.owner_email.as_deref(), staff))
                            } @else {
                                (owner_label(task.owner_email.as_deref(), staff))
                            }
                        }
                    }
                    @if let Some(due) = task.due_date.as_deref() {
                        span.row-end.task-due data-overdue=(due_is_overdue(due, now, zone)) { (due_label(due, now, zone)) }
                    }
                }
            }
        }
    }
}

#[derive(Deserialize, Default, Clone)]
pub struct TaskForm {
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) due_date: String,
    #[serde(default)]
    pub(crate) owner_email: String,
}

pub(crate) fn validate_task(f: &TaskForm) -> Result<db::NewTask, Problem> {
    let title = validate_deal_title(&f.title)?;
    if f.due_date.chars().count() > 10 {
        return Err(("due_date", "Check the due date.", None));
    }
    let due_date = if f.due_date.is_empty() {
        None
    } else {
        let date = time::date_from_input(&f.due_date)
            .map_err(|_| ("due_date", "Check the due date.", None))?;
        Some(time::date_string(date))
    };
    let owner_email = validate_owner(&f.owner_email)?;
    Ok(db::NewTask {
        title,
        due_date,
        owner_email,
        body: String::new(),
    })
}

fn task_form(
    action: &str,
    staff: &[db::StaffRow],
    me: &str,
    typed: Option<(&str, &str, &str)>,
    message: Option<&'static str>,
) -> Markup {
    // A new task is most often your own; a refused one keeps what was picked.
    let mine = if staff.iter().any(|person| person.email == me) {
        me
    } else {
        ""
    };
    let (title, due, owner) = typed.unwrap_or(("", "", mine));
    html! {
        @if let Some(msg) = message {
            div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
        }
        form.stack-sm method="post" action=(action) {
            div.field {
                label for=(format!("{action}-title")) { "Title" }
                input.input id=(format!("{action}-title")) name="title" type="text" autocomplete="off" value=(title) aria-invalid=[message.is_some().then_some("true")];
            }
            div.field {
                label for=(format!("{action}-due")) { "Due date" }
                input.input id=(format!("{action}-due")) name="due_date" type="date" autocomplete="off" value=(due);
            }
            div.field {
                label for=(format!("{action}-owner")) { "Owner" }
                select.select id=(format!("{action}-owner")) name="owner_email" {
                    option value="" selected[owner.is_empty()] { "Unassigned" }
                    @if !owner.is_empty() && !staff.iter().any(|person| person.email == owner) {
                        option value=(owner) selected { (owner) }
                    }
                    @for person in staff {
                        option value=(person.email) selected[person.email == owner] { (person.name) }
                    }
                }
            }
            // The button that opened this is hidden while it is open.
            button.btn.btn-sm type="submit" { "Add task" }
        }
    }
}

async fn deal_task_problem(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    status: StatusCode,
    msg: &'static str,
    f: &TaskForm,
) -> Response {
    let loaded =
        s.db.call(move |c| {
            let Some(view) = db::deal_view(c, id, None)? else {
                return Ok(None);
            };
            let board = db::pipeline_board(c, Some(view.deal.pipeline_id), &[])?;
            Ok(Some((view, board)))
        })
        .await;
    match loaded {
        Ok(Some((view, board))) => {
            let selected = view.deal.stage_id;
            let sheet = deal_sheet(&view, &board.columns, me, None, None, Some((msg, f)));
            (
                status,
                render_pipeline(me, h, &board, selected, &[], Some(sheet)),
            )
                .into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn add_deal_task(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TaskForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    let n = match validate_task(&f) {
        Ok(n) => n,
        Err((_, msg, _)) => {
            return deal_task_problem(&s, &me, &h, id, StatusCode::UNPROCESSABLE_ENTITY, msg, &f)
                .await;
        }
    };
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::add_deal_task(c, id, &n, &actor, now))
        .await
    {
        Ok(TaskWrite::Yes(_)) => Redirect::to(&format!("/pipeline/deals/{id}")).into_response(),
        Ok(TaskWrite::ParentMissing) => not_found().await,
        Ok(TaskWrite::OwnerUnknown) => {
            deal_task_problem(
                &s,
                &me,
                &h,
                id,
                StatusCode::UNPROCESSABLE_ENTITY,
                "Pick someone in Owner.",
                &f,
            )
            .await
        }
        Err(_) => oops(),
    }
}

fn time_zone_of(c: &rusqlite::Connection) -> rusqlite::Result<String> {
    Ok(db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()))
}

#[derive(Deserialize, Default)]
pub struct TodayQuery {
    from: Option<String>,
    waiting: Option<i64>,
    looks: Option<i64>,
    senders: Option<i64>,
    answers: Option<i64>,
}

fn today_cursor(raw: &str) -> Option<(String, i64)> {
    let (due, id) = raw.split_once('.')?;
    if time::date_from_input(due).is_err() {
        return None;
    }
    Some((due.to_owned(), id.parse().ok()?))
}

#[allow(clippy::too_many_arguments)]
fn today_markup(
    me: &Person,
    h: &HeaderMap,
    view: &db::TodayTasks,
    zone: &str,
    staff: &[db::StaffRow],
    paused: bool,
    inbox: &crate::inbox::TodayInbox,
    mail: &crate::outbox_ui::TodayMail,
    calendar: &crate::calendar_ui::Today,
    stopped_hooks: &[i64],
    formless: &[(i64, String)],
    keys_off: bool,
    replies_lost: bool,
    any_contact: bool,
    unnamed: bool,
    setup_open: bool,
    invitations: Markup,
) -> Markup {
    let now = now_ms();
    let can_write = me.role.can_write();
    let inbox_empty = inbox.answer_count == 0
        && inbox.look_count == 0
        && inbox.unknown_count == 0
        && inbox.floods.is_empty()
        && inbox.ask_count == 0
        && inbox.hooks.review_count == 0
        && inbox.hooks.dropped.is_empty()
        && inbox.hooks.unread.is_empty();
    let body = html! {
        main.page {
            div.page-head {
                h1.t-page { "Today" }
                a.btn href="/report" { "Weekly numbers" }
            }
            (invitations)
            (first_zone(me, zone))
            // The time zone comes from the browser; the name only a person knows.
            @if unnamed {
                div.notice.notice-accent role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "Customers don\u{2019}t see your business name yet." } }
                    a.btn href="/settings" { "Add business name" }
                }
            }
            @if setup_open {
                div.notice.notice-accent role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "Some of setup is still to do." } }
                    a.btn href="/setup" { "Open Setup check" }
                }
            }
            @if paused {
                div.notice.notice-accent role="status" {
                    (icon(ALERT))
                    div.notice-body {
                        span.notice-title { "Workflows are paused because this app was restored." }
                        @if calendar.has_types() { span { "Online booking is closed until then. Check recent bookings before resuming." } }
                        @if inbox.hooks.addresses { span { "A webhook address you replaced since the backup works again. Replace it once more." } }
                    }
                    @if me.role == crate::auth::Role::Admin {
                        form method="post" action="/workflows/resume" {
                            button.btn type="submit" { "Resume" }
                        }
                    }
                }
            }
            @for id in stopped_hooks {
                div.notice.notice-danger role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "A webhook stopped working and was turned off." } }
                    a.btn href=(format!("/settings/apps/{id}")) { "Open webhook" }
                }
            }
            @if keys_off {
                div.notice.notice-accent role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "Keys were turned off because this app was restored. Make new ones." } }
                    a.btn href="/settings/apps" { "Open keys" }
                }
            }
            @if replies_lost {
                div.notice.notice-danger role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "Replies stopped arriving in Conversations." } }
                    a.btn href="/settings/email#replies" { "Open email" }
                }
            }
            @for (id, name) in formless {
                div.notice.notice-danger role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { (name) " starts from a form that was deleted." } }
                    a.btn href=(format!("/workflows/{id}")) { "Open workflow" }
                }
            }
            (calendar.google_notices(can_write))
            @if view.tasks.is_empty() && view.count == 0 && !paused && inbox_empty && mail.is_empty() && calendar.is_empty() && stopped_hooks.is_empty() && formless.is_empty() && !keys_off && !replies_lost {
                section.state.today-empty {
                    @if any_contact || !can_write {
                        h2.t-section { "Nothing needs you" }
                    } @else {
                        h2.t-section { "No contacts yet" }
                        (first_contact_actions(me))
                    }
                }
            }
            (crate::outbox_ui::sections(mail, staff, can_write, me.role == crate::auth::Role::Admin, now))
            (crate::forms_ui::today_sections(inbox, can_write, now))
            (crate::calendar_ui::today_section(calendar, can_write))
            @if !view.tasks.is_empty() {
                section.card.section id="tasks" aria-label="Tasks" {
                    div.section-head {
                        h2.t-section { "Tasks" }
                        span.t-meta { (view.count) }
                    }
                    (task_rows(&view.tasks, staff, now, zone, "/today", can_write, true))
                    @if let Some((due, id)) = &view.next {
                        div.pager { a.btn href=(format!("/today?from={due}.{id}")) { "More tasks" } }
                    }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/today",
        "Today",
        &[("Today", "/today")],
        body,
    )
}

pub async fn today(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<TodayQuery>,
) -> Response {
    let from = q.from.as_deref().and_then(today_cursor);
    let (looks, senders, waiting) = (q.looks, q.senders, q.waiting);
    let answers = q.answers;
    let admin = me.role == crate::auth::Role::Admin;
    let (email, google) = (me.email.clone(), s.google.is_set());
    let api = s.public_api;
    let now = now_ms();
    let loaded =
        s.db.call(move |c| {
            let zone = time_zone_of(c)?;
            let today = time::date_at_ms(now, &zone).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let today = time::date_string(today);
            let view = db::today_tasks(c, &today, from)?;
            let staff = db::names_list(c)?;
            let inbox = crate::inbox::today(c, answers, looks, senders, now)?;
            let mail = crate::outbox_ui::today(c, waiting, now)?;
            let calendar = crate::calendar_ui::today(c, &email, admin, google, now)?;
            let hooks = if admin {
                crate::webhooks::stopped(c)?
            } else {
                Vec::new()
            };
            let formless = if admin {
                engine::workflows_missing_a_form(c)?
            } else {
                Vec::new()
            };
            let paused = engine::paused(c)?;
            let any = db::any_contact(c)?;
            let unnamed =
                admin && db::setting(c, "business_name")?.is_none_or(|name| name.trim().is_empty());
            let keys_off = admin && api && crate::api::off_after_restore(c, now)?;
            let lost = admin
                && crate::email::active(c, "email")?
                    .is_some_and(|conn| conn.settings["repliesLost"] == true);
            let setup_open = admin && crate::setup::check(c)?.undone();
            Ok((
                view, zone, staff, paused, inbox, mail, calendar, hooks, formless, keys_off, lost,
                any, unnamed, setup_open,
            ))
        })
        .await;
    match loaded {
        Ok((
            view,
            zone,
            staff,
            paused,
            inbox,
            mail,
            calendar,
            hooks,
            formless,
            keys_off,
            lost,
            any,
            unnamed,
            setup_open,
        )) => today_markup(
            &me,
            &h,
            &view,
            &zone,
            &staff,
            paused,
            &inbox,
            &mail,
            &calendar,
            &hooks,
            &formless,
            keys_off,
            lost,
            any,
            unnamed,
            setup_open,
            crate::push::invitations(&s, &me),
        )
        .into_response(),
        Err(_) => oops(),
    }
}

/// The Business settings as shown: saved, or as typed when a save was refused.
#[derive(Clone, Default)]
struct Business {
    name: String,
    review: String,
    /// The saved values: name and value.
    values: Vec<(String, String)>,
    /// How designed emails look.
    logo: String,
    colour: String,
    footer: String,
    time_zone: String,
    from: String,
    until: String,
    limit: String,
    texts: String,
    /// Whether there are clients to show the way to.
    clients: bool,
}

fn business_of(c: &rusqlite::Connection) -> rusqlite::Result<Business> {
    let (start, end) = crate::send::hours(c)?;
    let hm = |m: i32| format!("{:02}:{:02}", m / 60, m % 60);
    Ok(Business {
        name: db::setting(c, "business_name")?.unwrap_or_default(),
        review: db::setting(c, "review_link")?.unwrap_or_default(),
        values: crate::send::business_values(c)?,
        logo: db::setting(c, "email_logo")?.unwrap_or_default(),
        colour: db::setting(c, "email_colour")?
            .filter(|v| crate::design::colour_ok(v))
            .unwrap_or_else(|| crate::design::COLOUR.into()),
        footer: db::setting(c, "email_footer")?.unwrap_or_default(),
        // Empty until someone chooses one.
        time_zone: db::setting(c, "time_zone")?
            .filter(|z| z != time::UNCHOSEN_ZONE)
            .unwrap_or_default(),
        from: hm(start),
        until: hm(end),
        limit: crate::send::daily_limit(c)?.to_string(),
        texts: crate::send::limit_of(c, "text")?.to_string(),
        clients: crate::clients::any(c)?,
    })
}

fn settings_markup(
    me: &Person,
    h: &HeaderMap,
    b: &Business,
    problems: &[(&str, &str)],
    saved: bool,
) -> Markup {
    let bad = |name: &str| problems.iter().any(|(p, _)| *p == name).then_some("true");
    let bad_value = crate::send::business_problem(&b.values).map(|(i, _)| i);
    let zones = time::zone_names();
    let body = html! {
        main.page.page-form {
            div.page-head.cal-head {
                h1.t-page { "Settings" }
                div.cal-actions {
                    @if me.own_session { a.btn href="/settings/people" { "People" } }
                    a.btn href="/settings/fields" { "Custom fields" }
                    a.btn href=(crate::stages::HOME) { "Pipeline stages" }
                    a.btn href="/setup" { "Setup check" }
                    @if b.clients { a.btn href=(crate::clients::HOME) { "Clients" } }
                }
            }
            (crate::forms_ui::settings_tabs("business"))
            @if saved { p.notice role="status" { "Saved." } }
            @if !problems.is_empty() {
                div.notice.notice-danger role="alert" {
                    (icon(ALERT))
                    div.notice-body { @for (_, msg) in problems { span.notice-title { (msg) } } }
                }
            }
            form.stack method="post" action="/settings" {
                div.field {
                    label for="business_name" { "Business name" }
                    input.input id="business_name" name="business_name" type="text" autocomplete="off" maxlength="100" value=(b.name) aria-invalid=[bad("business_name")];
                }
                div.field {
                    label for="review_link" { "Review link" }
                    input.input id="review_link" name="review_link" type="url" autocomplete="off" maxlength="300" placeholder="https://" value=(b.review) aria-invalid=[bad("review_link")];
                    span.t-meta { "Where happy customers leave a review. Messages use it as {review_link}." }
                }
                details.original open[!b.values.is_empty() || bad("values").is_some()] {
                    summary { "Saved values" }
                    p.t-meta { "Such as a meeting link. Name it meeting_link and a message uses it as {business.meeting_link}. Empty a row to remove it." }
                    // Two empty rows at a time: saving brings the next.
                    @for i in 0..(b.values.len() + 2).min(crate::send::BUSINESS_VALUES).max(b.values.len()) {
                        @let (name, value) = b.values.get(i).cloned().unwrap_or_default();
                        @let wrong = (bad_value == Some(i)).then_some("true");
                        div.field { div.form-actions {
                            input.input type="text" name=(format!("value.{i}.name")) value=(name) maxlength="30" placeholder=[(i == 0).then_some("meeting_link")] autocomplete="off" spellcheck="false" aria-label=(format!("Name {}", i + 1)) aria-invalid=[wrong];
                            input.input type="text" name=(format!("value.{i}.value")) value=(value) maxlength="300" placeholder=[(i == 0).then_some("https://")] autocomplete="off" aria-label=(format!("Value {}", i + 1)) aria-invalid=[wrong];
                        } }
                    }
                }
                @let look_bad = ["email_logo", "email_colour", "email_footer"].into_iter().any(|k| bad(k).is_some());
                details.original open[look_bad || !b.logo.is_empty() || !b.footer.is_empty()] {
                    summary { "Look of designed emails" }
                    div.field {
                        label for="email_logo" { "Logo address (optional)" }
                        input.input id="email_logo" name="email_logo" type="url" autocomplete="off" maxlength="300" placeholder="https://" value=(b.logo) aria-invalid=[bad("email_logo")];
                        span.t-meta { "The web address of your logo picture. Without one, your business name is at the top." }
                    }
                    div.field {
                        label for="email_colour" { "Colour of buttons and links" }
                        input.input id="email_colour" name="email_colour" type="color" value=(b.colour) aria-invalid=[bad("email_colour")];
                    }
                    div.field {
                        label for="email_footer" { "Postal address" }
                        input.input id="email_footer" name="email_footer" type="text" autocomplete="off" maxlength=(crate::design::FOOTER_MAX) placeholder="Lane Bakery, 1 High Street, Springfield" value=(b.footer) aria-invalid=[bad("email_footer")];
                        span.t-meta { "Small print at the bottom of designed emails and group emails. Group emails can't go without it." }
                    }
                }
                div.field {
                    label for="time_zone" { "Time zone" }
                    select.select id="time_zone" name="time_zone" data-zone-preset[b.time_zone.is_empty()] aria-invalid=[bad("time_zone")] {
                        @if b.time_zone.is_empty() { option value="" selected { "Choose your time zone" } }
                        @if !b.time_zone.is_empty() && !zones.contains(&b.time_zone) {
                            option value=(b.time_zone) selected { (b.time_zone) }
                        }
                        @for zone in &zones {
                            option value=(zone) selected[*zone == b.time_zone] {
                                @if zone == "UTC" { "Universal time" } @else { (zone.replace('_', " ")) }
                            }
                        }
                    }
                    span.t-meta { "Bookings you already have stay at the same moment." }
                }
                div.field {
                    label for="hours_from" { "Send messages from" }
                    input.input id="hours_from" name="hours_from" type="time" value=(b.from) aria-invalid=[bad("hours")];
                }
                div.field {
                    label for="hours_until" { "Send messages until" }
                    input.input id="hours_until" name="hours_until" type="time" value=(b.until) aria-invalid=[bad("hours")];
                }
                div.field {
                    label for="email_limit" { "Emails a day" }
                    input.input id="email_limit" name="email_limit" type="number" min="1" max="2000" value=(b.limit) aria-invalid=[bad("email_limit")];
                }
                div.field {
                    label for="text_limit" { "Texts a day" }
                    input.input id="text_limit" name="text_limit" type="number" min="1" max="500" value=(b.texts) aria-invalid=[bad("text_limit")];
                }
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/settings",
        "Business",
        &[("Settings", "/settings"), ("Business", "/settings")],
        body,
    )
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    saved: Option<String>,
}

pub async fn settings(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<SettingsQuery>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return settings_refused();
    }
    match s.db.call(|c| business_of(c)).await {
        Ok(b) => settings_markup(&me, &h, &b, &[], q.saved.is_some()).into_response(),
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct SettingsForm {
    time_zone: String,
    business_name: Option<String>,
    review_link: Option<String>,
    email_logo: Option<String>,
    email_colour: Option<String>,
    email_footer: Option<String>,
    hours_from: Option<String>,
    hours_until: Option<String>,
    email_limit: Option<String>,
    text_limit: Option<String>,
    /// "value.<n>.name" and "value.<n>.value".
    #[serde(flatten)]
    more: HashMap<String, String>,
}

fn settings_refused() -> Response {
    bare(StatusCode::FORBIDDEN, "Only an admin can open Settings.")
}

pub async fn update_settings(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<SettingsForm>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return settings_refused();
    }
    let saved = match s.db.call(|c| business_of(c)).await {
        Ok(b) => b,
        Err(_) => return oops(),
    };
    let typed = Business {
        name: f.business_name.as_deref().map_or(saved.name.clone(), clean),
        review: f
            .review_link
            .as_deref()
            .map_or(saved.review.clone(), |v| v.trim().to_owned()),
        // A form without the rows leaves the values as they are.
        values: if f.more.contains_key("value.0.name") {
            (0..100)
                .map_while(|i| {
                    let part = |p: &str| f.more.get(&format!("value.{i}.{p}")).map(|v| clean(v));
                    Some((part("name")?, part("value")?))
                })
                .filter(|(name, value)| !name.is_empty() || !value.is_empty())
                .collect()
        } else {
            saved.values.clone()
        },
        logo: f
            .email_logo
            .as_deref()
            .map_or(saved.logo.clone(), |v| v.trim().to_owned()),
        colour: f
            .email_colour
            .as_deref()
            .map_or(saved.colour.clone(), |v| v.trim().to_owned()),
        footer: f
            .email_footer
            .as_deref()
            .map_or(saved.footer.clone(), clean),
        time_zone: clean(&f.time_zone),
        from: f.hours_from.clone().unwrap_or(saved.from.clone()),
        until: f.hours_until.clone().unwrap_or(saved.until.clone()),
        limit: f
            .email_limit
            .as_deref()
            .map_or(saved.limit.clone(), |v| v.trim().to_owned()),
        texts: f
            .text_limit
            .as_deref()
            .map_or(saved.texts.clone(), |v| v.trim().to_owned()),
        clients: saved.clients,
    };
    // An untouched empty box leaves the unchosen zone as it is stored.
    let zone = if f.time_zone.is_empty() && saved.time_zone.is_empty() {
        Some(time::UNCHOSEN_ZONE.to_owned())
    } else {
        time::canonical_time_zone(&f.time_zone)
    };
    let hours = format!("{}-{}", typed.from.trim(), typed.until.trim());
    let limit = typed
        .limit
        .parse::<i64>()
        .ok()
        .filter(|n| (1..=crate::send::MAX_DAILY).contains(n));
    let texts = typed
        .texts
        .parse::<i64>()
        .ok()
        .filter(|n| (1..=crate::send::MAX_TEXTS_DAILY).contains(n));
    // Every problem at once, each naming its box, so one save shows all there is to fix.
    let mut problems = Vec::new();
    if typed.name.chars().count() > 100 {
        problems.push((
            "business_name",
            "Business name: keep it to 100 characters or fewer.",
        ));
    }
    if !typed.review.is_empty() && !crate::send::review_link_ok(&typed.review) {
        problems.push((
            "review_link",
            "Review link: use a web address starting with https:// and no spaces.",
        ));
    }
    if let Some((_, problem)) = crate::send::business_problem(&typed.values) {
        problems.push(("values", problem));
    }
    if !typed.logo.is_empty() && !crate::design::address_ok(&typed.logo) {
        problems.push((
            "email_logo",
            "Logo address: use a web address starting with https:// and no spaces.",
        ));
    }
    if !crate::design::colour_ok(&typed.colour) {
        problems.push(("email_colour", "Colour: use one like #334155."));
    }
    if typed.footer.chars().count() > crate::design::FOOTER_MAX {
        problems.push((
            "email_footer",
            "Postal address: keep it to 200 characters or fewer.",
        ));
    }
    if zone.is_none() {
        problems.push(("time_zone", "Choose a time zone from the list."));
    }
    if typed.from.trim().is_empty() || typed.until.trim().is_empty() {
        problems.push((
            "hours",
            "Sending times: pick a time to send messages from and until.",
        ));
    } else if crate::send::parse_hours(&hours).is_none() {
        problems.push((
            "hours",
            "Sending times: send from a time before the time it stops.",
        ));
    }
    if limit.is_none() {
        problems.push(("email_limit", "Emails a day: use a number from 1 to 2,000."));
    }
    if texts.is_none() {
        problems.push(("text_limit", "Texts a day: use a number from 1 to 500."));
    }
    if !problems.is_empty() {
        let mut shown = typed.clone();
        if shown.time_zone.is_empty() {
            shown.time_zone = saved.time_zone.clone();
        }
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            settings_markup(&me, &h, &shown, &problems, false),
        )
            .into_response();
    }
    let (zone, limit, texts) = (
        zone.unwrap_or_default(),
        limit.unwrap_or_default(),
        texts.unwrap_or_default(),
    );
    let actor = actor_of(&me);
    match s
        .db
        .call(move |c| {
            let tx = c.transaction()?;
            db::set_setting(&tx, "time_zone", &zone)?;
            db::set_setting(&tx, "business_name", &typed.name)?;
            db::set_setting(&tx, "review_link", &typed.review)?;
            let values = serde_json::json!(typed.values).to_string();
            db::set_setting(&tx, "business_values", &values)?;
            db::set_setting(&tx, "email_logo", &typed.logo)?;
            db::set_setting(&tx, "email_colour", &typed.colour)?;
            db::set_setting(&tx, "email_footer", &typed.footer)?;
            db::set_setting(&tx, "sending_hours", &hours)?;
            db::set_setting(&tx, "email_daily_limit", &limit.to_string())?;
            db::set_setting(&tx, "text_daily_limit", &texts.to_string())?;
            db::activity(
                &tx,
                &actor,
                "changed business settings",
                "settings",
                "",
                now_ms(),
            )?;
            tx.commit()
        })
        .await
    {
        Ok(()) => Redirect::to("/settings?saved=1").into_response(),
        Err(_) => oops(),
    }
}

/// Put on a page an admin sees while no time zone is chosen: the script sends the browser's.
pub(crate) fn first_zone(me: &Person, zone: &str) -> Markup {
    html! {
        @if me.role == crate::auth::Role::Admin && zone == time::UNCHOSEN_ZONE {
            div hidden data-first-zone {}
        }
    }
}

#[derive(Deserialize)]
pub struct FirstZoneForm {
    time_zone: String,
}

/// A new workspace takes its zone from the first admin's browser. It never replaces a choice,
/// and does nothing once anything is on the calendar, which would then read at other times.
pub async fn first_time_zone(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<FirstZoneForm>,
) -> Response {
    if me.role != crate::auth::Role::Admin {
        return settings_refused();
    }
    // A browser that hides its zone says universal time, which chooses nothing.
    let Some(zone) = time::canonical_time_zone(&f.time_zone).filter(|z| z.contains('/')) else {
        return StatusCode::OK.into_response();
    };
    let actor = actor_of(&me);
    let now = now_ms();
    let set =
        s.db.call(move |c| {
            let tx = c.transaction()?;
            let free: bool = tx.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM bookings WHERE cancelled_at IS NULL)",
                [],
                |r| r.get(0),
            )?;
            if !free || time_zone_of(&tx)? != time::UNCHOSEN_ZONE {
                return Ok(false);
            }
            db::set_setting(&tx, "time_zone", &zone)?;
            db::activity(
                &tx,
                &actor,
                "changed business settings",
                "settings",
                &zone,
                now,
            )?;
            tx.commit()?;
            Ok(true)
        })
        .await;
    match set {
        // The script reloads the page it is on only when something changed.
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::OK.into_response(),
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct TaskDoneForm {
    #[serde(default)]
    back: String,
}

async fn set_task_finished(s: &AppState, me: &Person, id: i64, done: bool, back: &str) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::set_task_done(c, id, done, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&safe_back(back, "/today")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn finish_task(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Form(f): Form<TaskDoneForm>,
) -> Response {
    set_task_finished(&s, &me, id, true, &f.back).await
}

pub async fn reopen_task(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Form(f): Form<TaskDoneForm>,
) -> Response {
    set_task_finished(&s, &me, id, false, &f.back).await
}

pub(crate) fn format_money(minor: i64, currency: &str) -> String {
    let digits = currency_minor_units(currency);
    let scale = 10i64.pow(digits);
    let whole = minor / scale;
    let part = minor % scale;
    let digits_text = whole.to_string();
    let mut grouped = String::new();
    for (i, c) in digits_text.chars().enumerate() {
        if i > 0 && (digits_text.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    if digits == 0 {
        format!("{currency} {grouped}")
    } else {
        format!(
            "{currency} {grouped}.{part:0width$}",
            width = digits as usize
        )
    }
}

pub(crate) fn money_input(minor: i64, currency: &str) -> String {
    let digits = currency_minor_units(currency);
    let scale = 10i64.pow(digits);
    if digits == 0 {
        (minor / scale).to_string()
    } else {
        format!(
            "{}.{:0width$}",
            minor / scale,
            minor % scale,
            width = digits as usize
        )
    }
}

pub(crate) fn parse_money(s: &str, minor_digits: u32) -> Result<i64, ()> {
    let s = clean(s);
    if s.is_empty() {
        return Ok(0);
    }
    if s.chars().count() > 32 || s.starts_with('-') {
        return Err(());
    }
    let mut parts = s.split('.');
    let whole = parts.next().unwrap_or_default().replace(',', "");
    let frac = parts.next().unwrap_or("");
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > minor_digits as usize
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(());
    }
    let whole: i64 = whole.parse().map_err(|_| ())?;
    let scale = 10i64.pow(minor_digits);
    let frac = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<width$}", width = minor_digits as usize)
            .parse::<i64>()
            .map_err(|_| ())?
    };
    whole
        .checked_mul(scale)
        .and_then(|v| v.checked_add(frac))
        .filter(|v| *v <= 999_999_999_999)
        .ok_or(())
}

fn positive_id(s: &str) -> Option<i64> {
    s.parse::<i64>().ok().filter(|id| *id > 0)
}

#[derive(Deserialize, Default, Clone)]
pub struct DealForm {
    #[serde(default)]
    pub(crate) contact_id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) value: String,
    #[serde(default)]
    pub(crate) currency: String,
    #[serde(default)]
    pub(crate) owner_email: String,
    #[serde(default)]
    pub(crate) stage_id: String,
    /// What is typed in "Find a contact"; it only narrows the list.
    #[serde(default)]
    pub(crate) contact_q: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct DealEditForm {
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) value: String,
    #[serde(default)]
    currency: String,
    #[serde(default)]
    pub(crate) owner_email: String,
}

/// A deal as its edit form would send it unchanged.
pub(crate) fn deal_as_form(d: &db::Deal) -> DealEditForm {
    DealEditForm {
        title: d.title.clone(),
        value: money_input(d.value_cents, &d.currency),
        currency: d.currency.clone(),
        owner_email: d.owner_email.clone().unwrap_or_default(),
    }
}

fn validate_owner(owner: &str) -> Result<Option<String>, Problem> {
    let owner = clean(owner).to_lowercase();
    if owner.chars().count() > 200 {
        return Err((
            "owner_email",
            "Keep the owner email under 200 characters.",
            None,
        ));
    }
    if !owner.is_empty() && !valid_email(&owner) {
        return Err(("owner_email", "Check the owner email.", None));
    }
    Ok((!owner.is_empty()).then_some(owner))
}

/// The active alphabetic codes of ISO 4217, the documented list the currency
/// picker offers. Sums in a stage never mix currencies; a typo here would create
/// a phantom bucket, so anything outside the list is refused.
/// Source: ISO 4217 currency code list (including the precious-metal and fund
/// codes, which cost nothing to carry and keep the list verifiable).
pub const ISO_4217: &[&str] = &[
    "AED", "AFN", "ALL", "AMD", "ANG", "AOA", "ARS", "AUD", "AWG", "AZN", "BAM", "BBD", "BDT",
    "BGN", "BHD", "BIF", "BMD", "BND", "BOB", "BOV", "BRL", "BSD", "BTN", "BWP", "BYN", "BZD",
    "CAD", "CDF", "CHE", "CHF", "CHW", "CLF", "CLP", "CNY", "COP", "COU", "CRC", "CUP", "CVE",
    "CZK", "DJF", "DKK", "DOP", "DZD", "EGP", "ERN", "ETB", "EUR", "FJD", "FKP", "GBP", "GEL",
    "GHS", "GIP", "GMD", "GNF", "GTQ", "GYD", "HKD", "HNL", "HTG", "HUF", "IDR", "ILS", "INR",
    "IQD", "IRR", "ISK", "JMD", "JOD", "JPY", "KES", "KGS", "KHR", "KMF", "KPW", "KRW", "KWD",
    "KYD", "KZT", "LAK", "LBP", "LKR", "LRD", "LSL", "LYD", "MAD", "MDL", "MGA", "MKD", "MMK",
    "MNT", "MOP", "MRU", "MUR", "MVR", "MWK", "MXN", "MXV", "MYR", "MZN", "NAD", "NGN", "NIO",
    "NOK", "NPR", "NZD", "OMR", "PAB", "PEN", "PGK", "PHP", "PKR", "PLN", "PYG", "QAR", "RON",
    "RSD", "RUB", "RWF", "SAR", "SBD", "SCR", "SDG", "SEK", "SGD", "SHP", "SLE", "SOS", "SRD",
    "SSP", "STN", "SVC", "SYP", "SZL", "THB", "TJS", "TMT", "TND", "TOP", "TRY", "TTD", "TWD",
    "TZS", "UAH", "UGX", "USD", "USN", "UYI", "UYU", "UYW", "UZS", "VED", "VES", "VND", "VUV",
    "WST", "XAF", "XAG", "XAU", "XBA", "XBB", "XBC", "XBD", "XCD", "XCG", "XDR", "XOF", "XPD",
    "XPF", "XPT", "XSU", "XTS", "XUA", "YER", "ZAR", "ZMW", "ZWG", "ZWL",
];

/// "$1,200" as people write it. Only the chosen currency's own sign is dropped: "£5" saved as
/// five dollars would be a wrong amount nobody was told about.
fn without_sign<'a>(value: &'a str, currency: &str) -> &'a str {
    let sign = match currency {
        "USD" | "CAD" | "AUD" | "NZD" | "SGD" | "HKD" | "MXN" => '$',
        "EUR" => '€',
        "GBP" => '£',
        "JPY" | "CNY" => '¥',
        "INR" => '₹',
        _ => return value,
    };
    value.strip_prefix(sign).map_or(value, str::trim_start)
}

pub(crate) fn validate_value_currency(
    value: &str,
    currency: &str,
) -> Result<(i64, String), Problem> {
    let currency = clean(currency).to_uppercase();
    let currency = if currency.is_empty() {
        "USD".into()
    } else {
        currency
    };
    if !ISO_4217.contains(&currency.as_str()) {
        return Err(("currency", "Choose a currency.", None));
    }
    let typed = clean(value);
    let number = without_sign(&typed, &currency);
    // An empty box is zero; a sign with nothing after it is not.
    let cents = (typed.is_empty() || !number.is_empty())
        .then(|| parse_money(number, currency_minor_units(&currency)).ok())
        .flatten()
        .ok_or(("value", "Type a number, like 1200.", None))?;
    Ok((cents, currency))
}

fn validate_deal_title(title: &str) -> Result<String, Problem> {
    let title = clean(title);
    if title.is_empty() {
        return Err(("title", "Add a title.", None));
    }
    if title.chars().count() > 200 {
        return Err(("title", "Keep the title under 200 characters.", None));
    }
    Ok(title)
}

pub(crate) fn validate_new_deal(f: &DealForm) -> Result<db::NewDeal, Problem> {
    let contact_id = positive_id(&f.contact_id).ok_or(("contact_id", "Choose a contact.", None))?;
    let stage_id = positive_id(&f.stage_id).ok_or(("stage_id", "Choose a stage.", None))?;
    let title = validate_deal_title(&f.title)?;
    // US dollars only for now. A deal stored in another currency keeps it, but none is made.
    if !matches!(clean(&f.currency).to_uppercase().as_str(), "" | "USD") {
        return Err(("currency", "Deals are in US dollars.", None));
    }
    let (value_cents, currency) = validate_value_currency(&f.value, "USD")?;
    let owner_email = validate_owner(&f.owner_email)?;
    Ok(db::NewDeal {
        contact_id,
        title,
        value_cents,
        currency,
        stage_id,
        owner_email,
    })
}

pub(crate) fn validate_deal_edit(f: &DealEditForm) -> Result<db::DealEdit, Problem> {
    let title = validate_deal_title(&f.title)?;
    let (value_cents, currency) = validate_value_currency(&f.value, &f.currency)?;
    let owner_email = validate_owner(&f.owner_email)?;
    Ok(db::DealEdit {
        title,
        value_cents,
        currency,
        owner_email,
    })
}

pub(crate) fn contact_choice_title(c: &db::ContactRow) -> String {
    title_of(
        &c.first_name,
        &c.last_name,
        c.email.as_deref(),
        c.phone.as_deref(),
    )
}

fn deal_contact_title(d: &db::Deal) -> String {
    title_of(
        &d.contact_first_name,
        &d.contact_last_name,
        d.contact_email.as_deref(),
        d.contact_phone.as_deref(),
    )
}

fn owner_label(email: Option<&str>, staff: &[db::StaffRow]) -> String {
    match email {
        None => "Unassigned".into(),
        Some(email) => staff
            .iter()
            .find(|p| p.email == email)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| email.to_owned()),
    }
}

#[derive(Deserialize, Default)]
pub struct NewDealQuery {
    contact: Option<i64>,
    /// Whose first open stage the form starts on.
    pipeline: Option<i64>,
    /// Present when Search sent the form.
    contact_q: Option<String>,
}

/// Stages, contacts, staff, and whether to offer a search.
type DealFormData = (Vec<db::Stage>, Vec<db::ContactRow>, Vec<db::StaffRow>, bool);

async fn load_deal_form_data(
    s: &AppState,
    q: &str,
    preselect: Option<i64>,
) -> Result<DealFormData, db::DbError> {
    let q = q.trim().to_owned();
    s.db.call(move |c| {
        let stages = db::stage_list(c)?;
        let (contacts, search) = contact_choices(c, q, preselect)?;
        Ok((stages, contacts, db::staff_list(c)?, search))
    })
    .await
}

/// The contacts a "Contact" list offers: a page of those matching `q`, with the one already
/// chosen kept in it. The flag asks for a search box: the list can't show everyone, or one
/// is under way.
pub(crate) fn contact_choices(
    c: &rusqlite::Connection,
    q: String,
    preselect: Option<i64>,
) -> rusqlite::Result<(Vec<db::ContactRow>, bool)> {
    let searching = !q.is_empty();
    let mut contacts = db::contacts_page(
        c,
        &ContactFilter {
            q,
            ..Default::default()
        },
    )?;
    let search = searching || contacts.len() > db::PAGE;
    contacts.truncate(db::PAGE);
    if let Some(id) = preselect
        && !contacts.iter().any(|row| row.id == id)
        && let Some(c) = db::contact(c, id)?
        && c.archived_at.is_none()
    {
        contacts.insert(
            0,
            db::ContactRow {
                id: c.id,
                first_name: c.first_name,
                last_name: c.last_name,
                email: c.email,
                phone: c.phone,
                company: c.company,
                updated_at: c.updated_at,
            },
        );
    }
    Ok((contacts, search))
}

fn deal_form(
    me: &Person,
    h: &HeaderMap,
    f: &DealForm,
    data: &DealFormData,
    problem: Option<Problem>,
) -> Markup {
    let (stages, contacts, staff, search) = data;
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Add deal" } }
            @if let Some((_, msg, _)) = problem {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
            }
            form.stack method="post" action="/pipeline/deals" {
                // Enter anywhere still adds the deal, though Search comes first.
                button type="submit" hidden {}
                @if *search {
                    div.field {
                        label for="contact_q" { "Find a contact" }
                        div.toolbar {
                            div.search {
                                (icon(SEARCH))
                                input.input id="contact_q" type="search" name="contact_q" value=(f.contact_q) autocomplete="off" data-find="find-contact";
                            }
                            // The whole form goes along, so what was typed comes back.
                            button.btn id="find-contact" type="submit" formmethod="get" formaction="/pipeline/deals/new" { "Search" }
                        }
                    }
                }
                div.field {
                    label for="contact_id" { "Contact" }
                    select.select id="contact_id" name="contact_id" aria-invalid=[problem.is_some_and(|(p, _, _)| p == "contact_id").then_some("true")] {
                        option value="" selected[f.contact_id.is_empty()] { "Choose a contact" }
                        @for c in contacts {
                            option value=(c.id) selected[c.id.to_string() == f.contact_id] { (contact_choice_title(c)) }
                        }
                    }
                    @if contacts.is_empty() && !*search { span.t-meta { "Add a " a href="/contacts/new" { "contact" } " first." } }
                }
                div.field {
                    label for="title" { "Title" }
                    input.input id="title" name="title" type="text" autocomplete="off" value=(f.title) aria-invalid=[problem.is_some_and(|(p, _, _)| p == "title").then_some("true")];
                }
                div.field {
                    label for="value" { "Value" }
                    input.input id="value" name="value" type="text" inputmode="decimal" autocomplete="off" value=(f.value) aria-invalid=[problem.is_some_and(|(p, _, _)| p == "value").then_some("true")];
                }
                div.field {
                    label for="owner_email" { "Owner" }
                    select.select id="owner_email" name="owner_email" aria-invalid=[problem.is_some_and(|(p, _, _)| p == "owner_email").then_some("true")] {
                        option value="" selected[f.owner_email.is_empty()] { "Unassigned" }
                        @for person in staff {
                            option value=(person.email) selected[person.email == f.owner_email] { (person.name) }
                        }
                    }
                }
                div.field {
                    label for="stage_id" { "Stage" }
                    select.select id="stage_id" name="stage_id" aria-invalid=[problem.is_some_and(|(p, _, _)| p == "stage_id").then_some("true")] {
                        @for stage in stages {
                            option value=(stage.id) selected[stage.id.to_string() == f.stage_id] { (stage.label) }
                        }
                    }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" { "Add deal" }
                    a.btn href="/pipeline" { "Cancel" }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/pipeline",
        "Add deal",
        &[
            ("Pipeline", "/pipeline"),
            ("Add deal", "/pipeline/deals/new"),
        ],
        body,
    )
}

pub async fn new_deal(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<NewDealQuery>,
    Query(typed): Query<DealForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    // Search sends the whole form, so it comes back as typed; a plain visit starts fresh.
    let mut f = if q.contact_q.is_some() {
        typed
    } else {
        DealForm {
            contact_id: q.contact.map(|id| id.to_string()).unwrap_or_default(),
            owner_email: me.email.clone(),
            ..Default::default()
        }
    };
    let data = match load_deal_form_data(&s, &f.contact_q, positive_id(&f.contact_id)).await {
        Ok(data) => data,
        Err(_) => return oops(),
    };
    if f.contact_id.is_empty() && data.1.len() == 1 {
        f.contact_id = data.1[0].id.to_string();
    }
    let asked = |stage: &&db::Stage| q.pipeline.is_none_or(|p| stage.pipeline_id == p);
    let mut open = data.0.iter().filter(|stage| stage.kind == "open");
    if f.stage_id.is_empty()
        && let Some(stage) = open.clone().find(asked).or_else(|| open.next())
    {
        f.stage_id = stage.id.to_string();
    }
    deal_form(&me, &h, &f, &data, None).into_response()
}

async fn deal_form_problem(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    f: &DealForm,
    status: StatusCode,
    problem: Problem,
) -> Response {
    let preselect = positive_id(&f.contact_id);
    match load_deal_form_data(s, &f.contact_q, preselect).await {
        Ok(data) => (status, deal_form(me, h, f, &data, Some(problem))).into_response(),
        Err(_) => oops(),
    }
}

pub async fn add_deal(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<DealForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    let n = match validate_new_deal(&f) {
        Ok(n) => n,
        Err(p) => {
            return deal_form_problem(&s, &me, &h, &f, StatusCode::UNPROCESSABLE_ENTITY, p).await;
        }
    };
    let actor = actor_of(&me);
    let now = now_ms();
    let for_db = n.clone();
    match s
        .db
        .call(move |c| db::add_deal(c, &for_db, &actor, now))
        .await
    {
        Ok(DealWrite::Yes(id)) => Redirect::to(&format!("/pipeline/deals/{id}")).into_response(),
        Ok(DealWrite::ContactMissing) => {
            deal_form_problem(
                &s,
                &me,
                &h,
                &f,
                StatusCode::UNPROCESSABLE_ENTITY,
                ("contact_id", "Choose a contact.", None),
            )
            .await
        }
        Ok(DealWrite::StageMissing) => {
            deal_form_problem(
                &s,
                &me,
                &h,
                &f,
                StatusCode::UNPROCESSABLE_ENTITY,
                ("stage_id", "Choose a stage.", None),
            )
            .await
        }
        Ok(DealWrite::OwnerUnknown) => {
            deal_form_problem(
                &s,
                &me,
                &h,
                &f,
                StatusCode::UNPROCESSABLE_ENTITY,
                ("owner_email", "Pick someone in Owner.", None),
            )
            .await
        }
        Ok(DealWrite::Missing) | Err(_) => oops(),
    }
}

fn format_totals(totals: &[(String, i64)]) -> String {
    totals
        .iter()
        .map(|(currency, cents)| format_money(*cents, currency))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn board_markup(
    board: &db::Board,
    role: crate::auth::Role,
    selected_stage: i64,
    cursors: &[(i64, f64, i64)],
    sheet_open: bool,
    sheet: Option<Markup>,
) -> Markup {
    let can_write = role.can_write();
    let columns = &board.columns;
    let many = board.pipelines.len() > 1;
    let (stages_page, new_deal) = if many {
        (
            format!("{}?pipeline={}", crate::stages::HOME, board.pipeline),
            format!("/pipeline/deals/new?pipeline={}", board.pipeline),
        )
    } else {
        (
            crate::stages::HOME.to_owned(),
            "/pipeline/deals/new".to_owned(),
        )
    };
    html! {
        main.page.page-wide.page-pipeline {
            div.page-head {
                h1.t-page { "Pipeline" }
                div.cal-actions {
                    @if role == crate::auth::Role::Admin { a.btn href=(stages_page) { "Stages" } }
                    @if can_write {
                        @if sheet_open {
                            a.btn href=(new_deal) { (icon(PLUS)) "Add deal" }
                        } @else {
                            a.btn.btn-primary href=(new_deal) { (icon(PLUS)) "Add deal" }
                        }
                    }
                }
            }
            @if many {
                nav.tabs aria-label="Pipeline" {
                    @for (id, name) in &board.pipelines {
                        a.tab href=(format!("/pipeline?pipeline={id}")) aria-current=[(*id == board.pipeline).then_some("page")] { (name) }
                    }
                }
            }
            nav.stage-switch aria-label="Stage" {
                @for column in columns {
                    a href=(format!("/pipeline?stage={}", column.stage.id)) aria-current=[(column.stage.id == selected_stage).then_some("page")] { (column.stage.name) " " span.t-meta.num { (column.count) } }
                }
            }
            div.board data-board="" {
                @for column in columns {
                    section.stage-col data-stage=(column.stage.id) data-selected=[(column.stage.id == selected_stage).then_some("true")] {
                        header.stage-head {
                            div {
                                h2.t-section { (column.stage.name) }
                                div.t-meta.num {
                                    (column.count)
                                    @if !column.totals.is_empty() {
                                        " · " (format_totals(&column.totals))
                                    }
                                }
                            }
                        }
                        div.stage-cards {
                            @if column.deals.is_empty() { div.board-empty.tertiary { "No deals" } }
                            @for deal in &column.deals {
                                article.deal-card draggable=[can_write.then_some("true")] data-deal-id=(deal.id) {
                                    div.deal-card-main {
                                        a.deal-title href=(format!("/pipeline/deals/{}", deal.id)) { (deal.title) }
                                        a.deal-contact href=(format!("/contacts/{}", deal.contact_id)) { (deal_contact_title(deal)) }
                                        div.deal-value.num { (format_money(deal.value_cents, &deal.currency)) }
                                    }
                                    @if can_write { a.btn.btn-sm.deal-move href=(format!("/pipeline/deals/{}/move", deal.id)) { "Move" } }
                                }
                            }
                            @if let Some((position, id)) = column.next {
                                a.btn.stage-more href=(show_more_href(cursors, column.stage.id, position, id, selected_stage)) { "Show more" }
                            }
                        }
                    }
                }
            }
            @if let Some(sheet) = sheet { (sheet) }
        }
    }
}

fn render_pipeline(
    me: &Person,
    h: &HeaderMap,
    board: &db::Board,
    selected_stage: i64,
    cursors: &[(i64, f64, i64)],
    sheet: Option<Markup>,
) -> Markup {
    let title = if sheet.is_some() { "Deal" } else { "Pipeline" };
    shell(
        me,
        theme_of(h),
        "/pipeline",
        title,
        &[("Pipeline", "/pipeline")],
        board_markup(
            board,
            me.role,
            selected_stage,
            cursors,
            sheet.is_some(),
            sheet,
        ),
    )
}

/// The stage a narrow screen shows: the one asked for, else the first with a deal in it.
fn selected_stage(columns: &[db::BoardColumn], requested: Option<i64>) -> i64 {
    requested
        .filter(|id| columns.iter().any(|column| column.stage.id == *id))
        .or_else(|| columns.iter().find(|c| c.count > 0).map(|c| c.stage.id))
        .unwrap_or_else(|| columns.first().map(|column| column.stage.id).unwrap_or(0))
}

#[derive(Deserialize, Default)]
pub struct PipelineQuery {
    stage: Option<i64>,
    /// Which pipeline to show. A `stage` asked for shows its own.
    pipeline: Option<i64>,
    /// Per-stage keyset cursors: "stage:position:id,stage:position:id".
    #[serde(default)]
    c: String,
}

fn parse_cursors(param: &str) -> Vec<(i64, f64, i64)> {
    param
        .split(',')
        .filter_map(|entry| {
            let mut parts = entry.splitn(3, ':');
            let stage = parts.next()?.parse::<i64>().ok()?;
            let position = parts.next()?.parse::<f64>().ok()?;
            let id = parts.next()?.parse::<i64>().ok()?;
            (stage > 0 && position.is_finite() && id > 0).then_some((stage, position, id))
        })
        .collect()
}

fn encode_cursors(cursors: &[(i64, f64, i64)]) -> String {
    cursors
        .iter()
        .map(|(stage, position, id)| format!("{stage}:{position}:{id}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The board URL with one stage paged to its next keyset cursor, every other
/// stage's expansion preserved, and the mobile stage selection kept.
fn show_more_href(
    cursors: &[(i64, f64, i64)],
    stage: i64,
    position: f64,
    id: i64,
    selected: i64,
) -> String {
    let mut next: Vec<(i64, f64, i64)> = cursors
        .iter()
        .copied()
        .filter(|(s, _, _)| *s != stage)
        .collect();
    next.push((stage, position, id));
    format!("/pipeline?stage={}&c={}", selected, encode_cursors(&next))
}

pub async fn pipeline(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<PipelineQuery>,
) -> Response {
    let cursors = parse_cursors(&q.c);
    let (stage, pipeline) = (q.stage, q.pipeline);
    let load = s.db.call(move |c| {
        let stage = match stage {
            Some(id) => db::stage(c, id)?,
            None => None,
        };
        db::pipeline_board(c, stage.map(|s| s.pipeline_id).or(pipeline), &cursors)
    });
    match load.await {
        Ok(board) => {
            let selected = selected_stage(&board.columns, q.stage);
            render_pipeline(&me, &h, &board, selected, &parse_cursors(&q.c), None).into_response()
        }
        Err(_) => oops(),
    }
}

fn deal_sheet(
    view: &db::DealView,
    columns: &[db::BoardColumn],
    me: &Person,
    edit_feedback: Option<(&DealEditForm, &'static str)>,
    note_feedback: Option<(&'static str, &str)>,
    task_feedback: Option<(&'static str, &TaskForm)>,
) -> Markup {
    let can_write = me.role.can_write();
    let d = &view.deal;
    let title_value = edit_feedback
        .map(|(f, _)| f.title.clone())
        .unwrap_or_else(|| d.title.clone());
    let value_value = edit_feedback
        .map(|(f, _)| f.value.clone())
        .unwrap_or_else(|| money_input(d.value_cents, &d.currency));
    let owner_value = edit_feedback
        .map(|(f, _)| f.owner_email.clone())
        .unwrap_or_else(|| d.owner_email.clone().unwrap_or_default());
    let typed_note = note_feedback.map(|(_, typed)| typed).unwrap_or("");
    // A refused save drawn again: Escape must not close over what was typed (hw.js presses a
    // `held` close only once no typed words are left).
    let held = edit_feedback.is_some() || note_feedback.is_some() || task_feedback.is_some();
    html! {
        aside.deal-sheet aria-label="Deal" tabindex="-1" autofocus {
            div.sheet-head {
                h2.t-object { (d.title) }
                a.btn.btn-icon href=(format!("/pipeline?stage={}", d.stage_id)) aria-label="Close" data-close=(if held { "held" } else { "" }) { "×" }
            }
            div.sheet-meta {
                a.link-quiet href=(format!("/contacts/{}", d.contact_id)) { (deal_contact_title(d)) }
                span.badge { (d.stage_label) }
                span.num { (format_money(d.value_cents, &d.currency)) }
                // Past its column's first page there is no card behind to move it from.
                @if can_write && !columns.iter().flat_map(|c| &c.deals).any(|card| card.id == d.id) {
                    a.btn.btn-sm href=(format!("/pipeline/deals/{}/move", d.id)) { "Move" }
                }
            }
            @if can_write {
                section.card.section {
                    @if let Some((_, msg)) = edit_feedback {
                        div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                    }
                    // `data-saved`: the box holds the deal's own words, so Escape only minds a change.
                    form.stack-sm method="post" action=(format!("/pipeline/deals/{}", d.id)) {
                        div.field data-saved[title_value == d.title] {
                            label for="deal-title" { "Title" }
                            input.input id="deal-title" name="title" type="text" autocomplete="off" value=(title_value) aria-invalid=[edit_feedback.filter(|(_, msg)| msg.contains("title")).map(|_| "true")];
                        }
                        div.field data-saved[value_value == money_input(d.value_cents, &d.currency)] {
                            label for="deal-value" { "Value" }
                            input.input id="deal-value" name="value" type="text" inputmode="decimal" autocomplete="off" value=(value_value) aria-invalid=[edit_feedback.filter(|(_, msg)| msg.contains("number")).map(|_| "true")];
                        }
                        div.field data-saved[owner_value == d.owner_email.as_deref().unwrap_or_default()] {
                            label for="deal-owner" { "Owner" }
                            select.select id="deal-owner" name="owner_email" {
                                option value="" selected[owner_value.is_empty()] { "Unassigned" }
                                @if !owner_value.is_empty() && !view.staff.iter().any(|person| person.email == owner_value) {
                                    option value=(owner_value) selected { (owner_value) }
                                }
                                @for person in &view.staff {
                                    option value=(person.email) selected[person.email == owner_value] { (person.name) }
                                }
                            }
                        }
                        button.btn.btn-primary type="submit" { "Save" }
                    }
                }
            } @else {
                section.card.section {
                    div.section-head { h3.t-section { "Owner" } }
                    div { (owner_label(d.owner_email.as_deref(), &view.staff)) }
                }
            }
            section.card.section id="tasks" {
                div.section-head {
                    h3.t-section { "Tasks" }
                    @if view.task_count as usize > view.tasks.len() {
                        span.t-meta { (format!("{} of {}", view.tasks.len(), view.task_count)) }
                    }
                }
                @if view.tasks.is_empty() {
                    div.tertiary { "No tasks" }
                } @else {
                    (task_rows(&view.tasks, &view.staff, now_ms(), &view.time_zone, &format!("/pipeline/deals/{}", d.id), can_write, false))
                    @if let Some((done, undated, due, negative_id)) = &view.task_next {
                        div.pager { a.btn href=(format!("/pipeline/deals/{}?tasks_from={}.{}.{}.{}", d.id, done, undated, due, negative_id)) { "More tasks" } }
                    }
                }
                @if let Some((msg, f)) = task_feedback {
                    (task_form(&format!("/pipeline/deals/{}/tasks", d.id), &view.staff, &me.email, Some((f.title.as_str(), f.due_date.as_str(), f.owner_email.as_str())), Some(msg)))
                } @else if can_write {
                    (task_form(&format!("/pipeline/deals/{}/tasks", d.id), &view.staff, &me.email, None, None))
                }
            }
            section.card.section {
                div.section-head { h3.t-section { "Notes" } }
                @if can_write {
                    @if let Some((msg, _)) = note_feedback {
                        div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
                    }
                    form.stack-sm method="post" action=(format!("/pipeline/deals/{}/notes", d.id)) {
                        textarea.textarea name="body" rows="3" autocomplete="off" aria-label="Add a note" aria-invalid=[note_feedback.map(|_| "true")] { (typed_note) }
                        button.btn.btn-sm type="submit" { "Save note" }
                    }
                }
                @if view.notes.is_empty() {
                    div.tertiary { "No notes yet" }
                } @else {
                    div.stack-sm {
                        @for note in &view.notes {
                            article.sheet-note {
                                div.timeline-head {
                                    span { (actor_label(&note.actor, &view.names)) }
                                    span.t-meta { (ago(now_ms(), note.at)) }
                                }
                                div.note-body { (note.text) }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn load_deal_page(
    s: &AppState,
    id: i64,
    task_from: Option<db::TaskCursor>,
) -> Result<Option<(db::Board, db::DealView)>, db::DbError> {
    s.db.call(move |c| {
        let Some(view) = db::deal_view(c, id, task_from)? else {
            return Ok(None);
        };
        let board = db::pipeline_board(c, Some(view.deal.pipeline_id), &[])?;
        Ok(Some((board, view)))
    })
    .await
}

#[derive(Deserialize, Default)]
pub struct DealPageQuery {
    tasks_from: Option<String>,
}

pub async fn deal_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<DealPageQuery>,
) -> Response {
    let task_from = q.tasks_from.as_deref().and_then(task_cursor);
    match load_deal_page(&s, id, task_from).await {
        Ok(Some((board, view))) => {
            let selected = view.deal.stage_id;
            let sheet = deal_sheet(&view, &board.columns, &me, None, None, None);
            render_pipeline(&me, &h, &board, selected, &[], Some(sheet)).into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

async fn deal_edit_problem(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    f: &DealEditForm,
    msg: &'static str,
) -> Response {
    match load_deal_page(s, id, None).await {
        Ok(Some((board, view))) => {
            let selected = view.deal.stage_id;
            let sheet = deal_sheet(&view, &board.columns, me, Some((f, msg)), None, None);
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                render_pipeline(me, h, &board, selected, &[], Some(sheet)),
            )
                .into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn update_deal(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(mut f): Form<DealEditForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    match s.db.call(move |c| db::deal(c, id)).await {
        Ok(Some(deal)) => f.currency = deal.currency,
        Ok(None) => return not_found().await,
        Err(_) => return oops(),
    }
    let n = match validate_deal_edit(&f) {
        Ok(n) => n,
        Err((_, msg, _)) => return deal_edit_problem(&s, &me, &h, id, &f, msg).await,
    };
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::update_deal(c, id, &n, &actor, now))
        .await
    {
        Ok(DealUpdate::Yes) => Redirect::to(&format!("/pipeline/deals/{id}")).into_response(),
        Ok(DealUpdate::Missing) => not_found().await,
        Ok(DealUpdate::OwnerUnknown) => {
            deal_edit_problem(&s, &me, &h, id, &f, "Pick someone in Owner.").await
        }
        Err(_) => oops(),
    }
}

fn move_page_markup(me: &Person, h: &HeaderMap, deal: &db::Deal, stages: &[db::Stage]) -> Markup {
    let id = deal.id;
    let page_path = format!("/pipeline/deals/{id}/move");
    // The next stage is chosen already (the one before, from the last), so Move moves.
    let now = stages
        .iter()
        .position(|s| s.id == deal.stage_id)
        .unwrap_or(0);
    // Never into another pipeline unless the person picks it.
    let beside = |i: usize| stages.get(i).filter(|s| s.pipeline_id == deal.pipeline_id);
    let next = beside(now + 1)
        .or_else(|| now.checked_sub(1).and_then(beside))
        .map_or(deal.stage_id, |s| s.id);
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Move deal" } }
            section.card.section {
                div.section-head {
                    div {
                        h2.t-section { (deal.title) }
                        div.t-meta { (deal_contact_title(deal)) }
                    }
                    span.num { (format_money(deal.value_cents, &deal.currency)) }
                }
                @if let Some(stage) = stages.get(now).filter(|s| s.id == deal.stage_id) {
                    p { "Now in " span.badge { (stage.label) } }
                }
                form.stack method="post" action=(format!("/pipeline/deals/{id}/move")) {
                    div.field {
                        label for="stage" { "Move to" }
                        select.select id="stage" name="stage_id" {
                            @for stage in stages {
                                option value=(stage.id) selected[stage.id == next] {
                                    (stage.label) @if stage.id == deal.stage_id { " (now)" }
                                }
                            }
                        }
                    }
                    div.form-actions {
                        button.btn.btn-primary type="submit" { "Move" }
                        a.btn href=(format!("/pipeline/deals/{id}")) { "Cancel" }
                    }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        &format!("/pipeline/deals/{id}"),
        "Move deal",
        &[("Pipeline", "/pipeline"), ("Move deal", &page_path)],
        body,
    )
}

pub async fn move_deal_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    let data =
        s.db.call(move |c| Ok((db::deal(c, id)?, db::stage_list(c)?)))
            .await;
    match data {
        Ok((Some(deal), stages)) => move_page_markup(&me, &h, &deal, &stages).into_response(),
        Ok((None, _)) => not_found().await,
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct MoveDealForm {
    stage_id: String,
    #[serde(default)]
    before: String,
    #[serde(default)]
    after: String,
}

pub async fn move_deal(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Form(f): Form<MoveDealForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    let Some(stage_id) = positive_id(&f.stage_id) else {
        return bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose a stage.");
    };
    let before = if f.before.is_empty() {
        None
    } else {
        match positive_id(&f.before) {
            Some(id) => Some(id),
            None => return bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose where it goes."),
        }
    };
    let after = if f.after.is_empty() {
        None
    } else {
        match positive_id(&f.after) {
            Some(id) => Some(id),
            None => return bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose where it goes."),
        }
    };
    if before.is_some() && after.is_some() {
        return bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose where it goes.");
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::move_deal(c, id, stage_id, before, after, &actor, now))
        .await
    {
        Ok(MoveResult::Yes) => Redirect::to(&format!("/pipeline?stage={stage_id}")).into_response(),
        Ok(MoveResult::Missing) => not_found().await,
        Ok(MoveResult::StageMissing) => bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose a stage."),
        Ok(MoveResult::BeforeMissing) => {
            bare(StatusCode::UNPROCESSABLE_ENTITY, "Choose where it goes.")
        }
        Err(_) => oops(),
    }
}

async fn deal_note_problem(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    id: i64,
    msg: &'static str,
    typed: &str,
) -> Response {
    match load_deal_page(s, id, None).await {
        Ok(Some((board, view))) => {
            let selected = view.deal.stage_id;
            let sheet = deal_sheet(&view, &board.columns, me, None, Some((msg, typed)), None);
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                render_pipeline(me, h, &board, selected, &[], Some(sheet)),
            )
                .into_response()
        }
        Ok(None) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn add_deal_note(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<NoteForm>,
) -> Response {
    if !me.role.can_write() {
        return pipeline_refused();
    }
    let body = clean_note(&f.body);
    if body.is_empty() {
        return deal_note_problem(&s, &me, &h, id, "Add a note.", &f.body).await;
    }
    if body.chars().count() > 10_000 {
        return deal_note_problem(
            &s,
            &me,
            &h,
            id,
            "Keep notes under 10,000 characters.",
            &f.body,
        )
        .await;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| db::add_deal_note(c, id, &body, &actor, now))
        .await
    {
        Ok(true) => Redirect::to(&format!("/pipeline/deals/{id}")).into_response(),
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

fn tool_error(status: StatusCode, code: &'static str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": code, "message": message })),
    )
        .into_response()
}

/// Resume after a restore: an admin's POST clears the marker, then the pause.
pub async fn resume_workflows(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != crate::auth::Role::Admin {
        return bare(StatusCode::FORBIDDEN, "Only an admin can resume workflows.");
    }
    match std::fs::remove_file(&s.restore_marker) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return oops(),
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s.db.call(move |c| engine::resume(c, &actor, now)).await {
        Ok(()) => {
            s.wake.notify_one();
            Redirect::to("/today").into_response()
        }
        Err(_) => oops(),
    }
}

// ---- Workflow API (viewers read, members edit drafts, admins publish and switch)

fn api_error(status: StatusCode, code: &'static str, message: &str) -> Response {
    tool_error(status, code, message)
}

fn api_found(v: Result<Option<Value>, db::DbError>) -> Response {
    match v {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "That workflow doesn't exist.",
        ),
        Err(_) => oops(),
    }
}

pub(crate) fn need_member(me: &Person) -> Option<Response> {
    (!me.role.can_write()).then(|| {
        api_error(
            StatusCode::FORBIDDEN,
            "not_allowed",
            "You can see workflows but not change them.",
        )
    })
}

pub(crate) fn need_admin(me: &Person) -> Option<Response> {
    (me.role != crate::auth::Role::Admin).then(|| {
        api_error(
            StatusCode::FORBIDDEN,
            "not_allowed",
            "Only an admin can publish, pause or delete workflows, or turn them on and off.",
        )
    })
}

/// A draft from a request body: `definition` is required, `name` optional, nothing else.
pub(crate) fn draft_input(body: &[u8]) -> Result<(Option<String>, Value), &'static str> {
    let bad = Err;
    let Ok(Value::Object(input)) = serde_json::from_slice::<Value>(body) else {
        return bad("That couldn't be read.");
    };
    if input.keys().any(|k| k != "name" && k != "definition") {
        return bad("That field can't change.");
    }
    let name = match input.get("name") {
        None => None,
        Some(Value::String(n)) => {
            let n = clean(n);
            if n.is_empty() || n.chars().count() > 100 {
                return bad("Name it in under 100 characters.");
            }
            Some(n)
        }
        Some(_) => return bad("Name it in under 100 characters."),
    };
    let Some(def) = input.get("definition").filter(|d| d.is_object()) else {
        return bad("Send the workflow.");
    };
    if def.to_string().len() > 60_000 {
        return bad("That workflow is too long.");
    }
    Ok((name, def.clone()))
}

/// A web request step sends customer data outside, so only an admin adds, changes or removes one.
fn only_admin_changes_web_steps() -> Response {
    api_error(
        StatusCode::FORBIDDEN,
        "not_allowed",
        "Only an admin can change a web request step.",
    )
}

fn bad_draft(message: &'static str) -> Response {
    api_error(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

pub async fn list_workflows(State(s): S) -> Response {
    match s.db.call(|c| engine::list(c)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => oops(),
    }
}

pub async fn create_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    body: Bytes,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    let (name, def) = match draft_input(&body) {
        Ok((Some(name), def)) => (name, def),
        Ok((None, _)) => return bad_draft("Name it in under 100 characters."),
        Err(message) => return bad_draft(message),
    };
    if me.role != crate::auth::Role::Admin && crate::webstep::changed(&Value::Null, &def) {
        return only_admin_changes_web_steps();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| engine::create(c, &name, &def, &actor, now))
        .await
    {
        Ok((id, problems)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "problems": engine::problems_json(&problems) })),
        )
            .into_response(),
        Err(_) => oops(),
    }
}

pub async fn view_workflow(State(s): S, Path(id): Path<i64>) -> Response {
    api_found(s.db.call(move |c| engine::view(c, id)).await)
}

pub async fn save_workflow_draft(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    let (name, def) = match draft_input(&body) {
        Ok(input) => input,
        Err(message) => return bad_draft(message),
    };
    let actor = actor_of(&me);
    let admin = me.role == crate::auth::Role::Admin;
    let now = now_ms();
    match s
        .db
        .call(move |c| {
            if !admin
                && let Some(v) = engine::view(c, id)?
                && crate::webstep::changed(&v["draft"], &def)
            {
                return Ok(None);
            }
            engine::save_draft(c, id, name.as_deref(), &def, &actor, now).map(Some)
        })
        .await
    {
        Ok(None) => only_admin_changes_web_steps(),
        Ok(Some(engine::Saved::Yes(problems))) => {
            Json(serde_json::json!({ "problems": engine::problems_json(&problems) }))
                .into_response()
        }
        Ok(Some(engine::Saved::Missing)) => api_found(Ok(None)),
        Err(_) => oops(),
    }
}

pub async fn publish_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = need_admin(&me) {
        return refused;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| engine::publish(c, id, &actor, now))
        .await
    {
        Ok(engine::Published::Yes(version)) => {
            Json(serde_json::json!({ "version": version })).into_response()
        }
        Ok(engine::Published::Missing) => api_found(Ok(None)),
        Ok(engine::Published::Invalid(problems)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "invalid",
                "message": "Fix the steps marked before publishing.",
                "problems": engine::problems_json(&problems),
            })),
        )
            .into_response(),
        Err(_) => oops(),
    }
}

async fn switch_workflow(s: &AppState, me: &Person, id: i64, on: bool) -> Response {
    if let Some(refused) = need_admin(me) {
        return refused;
    }
    let actor = actor_of(me);
    let now = now_ms();
    let done =
        s.db.call(move |c| engine::switch(c, id, on, &actor, now))
            .await;
    switched(
        done,
        serde_json::json!({ "state": if on { "on" } else { "off" } }),
    )
}

pub async fn pause_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    hold_workflow(&s, &me, id, true).await
}

pub async fn resume_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    hold_workflow(&s, &me, id, false).await
}

async fn hold_workflow(s: &AppState, me: &Person, id: i64, hold: bool) -> Response {
    if let Some(refused) = need_admin(me) {
        return refused;
    }
    let actor = actor_of(me);
    let now = now_ms();
    let done =
        s.db.call(move |c| engine::pause(c, id, hold, &actor, now))
            .await;
    switched(done, serde_json::json!({ "state": "on", "paused": hold }))
}

fn switched(done: Result<engine::Switched, db::DbError>, now: Value) -> Response {
    match done {
        Ok(engine::Switched::Yes) => Json(now).into_response(),
        Ok(engine::Switched::NotOn) => api_error(StatusCode::CONFLICT, "not_on", NOT_ON),
        Ok(engine::Switched::Missing) => api_found(Ok(None)),
        Ok(engine::Switched::NotPublished) => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_published",
            "Publish it before turning it on.",
        ),
        Err(_) => oops(),
    }
}

pub async fn turn_on_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    switch_workflow(&s, &me, id, true).await
}

pub async fn turn_off_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    switch_workflow(&s, &me, id, false).await
}

pub(crate) async fn copied(
    s: &AppState,
    me: &Person,
    id: i64,
) -> Result<engine::Copied, db::DbError> {
    let (actor, now) = (actor_of(me), now_ms());
    let admin = me.role == crate::auth::Role::Admin;
    s.db.call(move |c| engine::copy(c, id, admin, &actor, now))
        .await
}

pub async fn copy_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    match copied(&s, &me, id).await {
        Ok(engine::Copied::Yes(id, problems)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "id": id, "problems": engine::problems_json(&problems) })),
        )
            .into_response(),
        Ok(engine::Copied::Missing) => api_found(Ok(None)),
        Ok(engine::Copied::AdminsStep) => only_admin_changes_web_steps(),
        Err(_) => oops(),
    }
}

/// Deletes a workflow; its webhook address stops answering at once.
pub(crate) async fn deleted(
    s: &AppState,
    me: &Person,
    id: i64,
) -> Result<engine::Deleted, db::DbError> {
    let (actor, now) = (actor_of(me), now_ms());
    let done =
        s.db.call(move |c| engine::delete(c, id, &actor, now))
            .await?;
    if let engine::Deleted::Yes(Some(address)) = &done {
        s.known.set(crate::inbox::Class::Flow, address, false);
    }
    Ok(done)
}

pub(crate) const NOT_ON: &str = "Only a workflow that is on can be paused.";

/// Why a workflow was not deleted.
pub(crate) fn kept_because(refused: &engine::Deleted) -> String {
    match refused {
        engine::Deleted::Used(name) => format!(
            "\u{201c}{name}\u{201d} has a step that stops this workflow. Remove that step, and publish if it is published, then delete this one."
        ),
        _ => "Turn the workflow off before deleting it.".into(),
    }
}

pub async fn delete_workflow(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = need_admin(&me) {
        return refused;
    }
    match deleted(&s, &me, id).await {
        Ok(engine::Deleted::Yes(_)) => Json(serde_json::json!({ "deleted": true })).into_response(),
        Ok(engine::Deleted::Missing) => api_found(Ok(None)),
        Ok(refused) => {
            let code = match refused {
                engine::Deleted::On => "on",
                _ => "in_use",
            };
            api_error(StatusCode::CONFLICT, code, &kept_because(&refused))
        }
        Err(_) => oops(),
    }
}

fn json_object_input(
    body: &[u8],
    keys: &[&'static str],
) -> Result<serde_json::Map<String, Value>, &'static str> {
    let Ok(Value::Object(input)) = serde_json::from_slice::<Value>(body) else {
        return Err("That couldn't be read.");
    };
    if input.keys().any(|k| !keys.contains(&k.as_str())) {
        return Err("That field can't change.");
    }
    Ok(input)
}

pub async fn save_workflow_settings(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    // Re-entry changes how the live workflow behaves without a publish, so it is an admin's call.
    if let Some(refused) = need_admin(&me) {
        return refused;
    }
    const KEYS: [&str; 3] = ["reentry", "stopOnReply", "stopOnBooking"];
    let input = match json_object_input(&body, &KEYS) {
        Ok(input) => input,
        Err(message) => return bad_draft(message),
    };
    let sent = KEYS.map(|key| (key, input.get(key).map(Value::as_bool)));
    if sent.iter().all(|(_, on)| on.is_none()) || sent.iter().any(|(_, on)| *on == Some(None)) {
        return bad_draft("Choose whether people can re-enter.");
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| {
            use rusqlite::OptionalExtension;
            let mut saved = engine::SettingSaved::Yes;
            for (key, on) in sent {
                if let Some(Some(on)) = on {
                    saved = engine::set_switch(c, id, key, on, &actor, now)?;
                }
            }
            let settings: Option<(String, String)> = c
                .query_row(
                    "SELECT settings, draft FROM workflows WHERE id = ?1 AND deleted_at IS NULL",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok((saved, settings))
        })
        .await
    {
        Ok((engine::SettingSaved::Yes, Some((settings, draft)))) => {
            let v: Value = serde_json::from_str(&settings).unwrap_or(Value::Null);
            Json(serde_json::json!({ "settings": {
                "reentry": v["reentry"] == true,
                "stopOnReply": engine::stops_on_reply(&settings, &draft),
                "stopOnBooking": engine::stops_on_booking(&settings),
            } }))
            .into_response()
        }
        Ok((_, None)) => api_found(Ok(None)),
        Ok((engine::SettingSaved::Missing, _)) => api_found(Ok(None)),
        Err(_) => oops(),
    }
}

pub async fn start_workflow_by_hand(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    let input = match json_object_input(&body, &["contactId"]) {
        Ok(input) => input,
        Err(message) => return bad_draft(message),
    };
    let Some(contact) = input
        .get("contactId")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
    else {
        return bad_draft("Pick a contact.");
    };
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| engine::start_by_hand(c, id, contact, &actor, now))
        .await
    {
        Ok(engine::HandStart::Refused { run, reason }) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "error": "not_started",
                "message": format!("{}.", crate::workflow_ui::sentence_case(&reason)),
                "run": run,
            })),
        )
            .into_response(),
        Ok(engine::HandStart::Started { run, state }) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "run": run, "state": state, "cause": "person" })),
        )
            .into_response(),
        Ok(engine::HandStart::MissingWorkflow) => api_found(Ok(None)),
        Ok(engine::HandStart::MissingContact) => api_error(
            StatusCode::NOT_FOUND,
            "contact_missing",
            "That contact doesn't exist.",
        ),
        Ok(engine::HandStart::NotOn) => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_on",
            "Turn the workflow on first.",
        ),
        Ok(engine::HandStart::Paused) => api_error(
            StatusCode::CONFLICT,
            "paused",
            "This workflow is paused. Resume it first.",
        ),
        Ok(engine::HandStart::WrongTrigger) => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "wrong_trigger",
            "This workflow does not start by hand.",
        ),
        Ok(engine::HandStart::AlreadyRunning) => api_error(
            StatusCode::CONFLICT,
            "already_running",
            "This contact is already in the workflow.",
        ),
        Err(_) => oops(),
    }
}

pub async fn stop_workflow_run(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| engine::stop_run(c, id, &actor, now))
        .await
    {
        Ok(engine::RunStopped::Yes) => {
            Json(serde_json::json!({ "state": "stopped" })).into_response()
        }
        Ok(engine::RunStopped::Missing) => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "That run doesn't exist.",
        ),
        Ok(engine::RunStopped::AlreadyEnded) => api_error(
            StatusCode::CONFLICT,
            "already_ended",
            "That run has already ended.",
        ),
        Err(_) => oops(),
    }
}

pub async fn retry_workflow_run(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(refused) = need_member(&me) {
        return refused;
    }
    let actor = actor_of(&me);
    let now = now_ms();
    match s
        .db
        .call(move |c| engine::retry_run(c, id, &actor, now))
        .await
    {
        Ok(engine::Retried::Yes) => Json(serde_json::json!({ "state": "running" })).into_response(),
        Ok(engine::Retried::Missing) => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "That run doesn't exist.",
        ),
        Ok(engine::Retried::No(why)) => api_error(StatusCode::CONFLICT, "not_started", why),
        Err(_) => oops(),
    }
}

#[derive(Deserialize, Default)]
pub struct RunsQuery {
    state: Option<String>,
    before: Option<i64>,
}

pub async fn workflow_runs(
    State(s): S,
    Path(id): Path<i64>,
    Query(q): Query<RunsQuery>,
) -> Response {
    let state = q.state.filter(|st| {
        ["running", "waiting", "done", "stopped", "failed", "refused"].contains(&st.as_str())
    });
    api_found(
        s.db.call(move |c| engine::runs_page(c, id, state.as_deref(), q.before))
            .await,
    )
}

pub async fn workflow_run(State(s): S, Path(id): Path<i64>) -> Response {
    match s.db.call(move |c| engine::run(c, id)).await {
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "That run doesn't exist.",
        ),
        other => api_found(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Agent statements reach no page today (`auth::need_for`), so the pages are drawn directly.
    #[test]
    fn an_agent_session_is_shown_no_message_box() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        db::migrate(&mut c, std::path::Path::new(":memory:"), db::MIGRATIONS).unwrap();
        c.execute_batch(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
             VALUES ('email', 'postmark', 'eeeeeeeeeeeeeeeeeeeeee', '{}', x'00', 'connected', 'x', 1, 1);
             INSERT INTO contacts (first_name, email, source, created_at, updated_at)
             VALUES ('Ada', 'ada@example.com', 'manual', 1, 1);",
        )
        .unwrap();
        let pages = |agent: Option<crate::auth::Agent>| {
            let me = Person {
                email: "max@example.com".into(),
                name: "Max".into(),
                role: crate::auth::Role::Member,
                agent,
                own_session: false,
            };
            let view = db::contact_view(&c, 1, None, None).unwrap().unwrap();
            let contact = contact_page_markup(
                &me,
                &HeaderMap::new(),
                view,
                1,
                ContactFeedback::default(),
                (None, None),
            );
            [
                crate::conversations::thread_html(&c, &me, 1),
                contact.into_string(),
            ]
        };
        let [thread, contact] = pages(None);
        assert!(thread.contains("name=\"to_email\""), "{thread}");
        assert!(
            contact.contains("action=\"/contacts/1/email\""),
            "{contact}"
        );
        let [thread, contact] = pages(Some(crate::auth::Agent {
            id: "a1".into(),
            name: "Claude".into(),
            approved: None,
        }));
        assert!(!thread.contains("name=\"to_email\""), "{thread}");
        assert!(
            !contact.contains("action=\"/contacts/1/email\""),
            "{contact}"
        );
    }

    #[test]
    fn phone_numbers() {
        assert_eq!(e164("+1 (555) 010-0199"), Ok(Some("+15550100199".into())));
        assert_eq!(e164(""), Ok(None));
        assert_eq!(e164("555 0100"), Err(()));
        assert_eq!(e164("+0123456789"), Err(()));
        assert_eq!(e164("+1234567"), Err(()));
        assert_eq!(e164("+12345abc90"), Err(()));
    }

    #[test]
    fn a_shown_phone_is_typed_back_the_same() {
        for stored in [
            "+13035550142",
            "+15550100199",
            "+11035550142",
            "+442079460000",
            "Ada",
        ] {
            let shown = shown_phone(stored);
            if shown != stored {
                assert_eq!(typed_phone(&shown), Ok(Some(stored.to_owned())), "{stored}");
            }
        }
        assert_eq!(shown_phone("+13035550142"), "(303) 555-0142");
        assert_eq!(shown_phone("+15550100199"), "+15550100199");
    }

    #[test]
    fn phone_numbers_as_people_write_them() {
        for typed in [
            "(303) 555-0142",
            "303-555-0142",
            "303.555.0142",
            "303 555 0142",
            "3035550142",
            "1 (303) 555-0142",
            "1-303-555-0142",
            "+1 303 555 0142",
            "+13035550142",
            "\u{202a}(303)\u{a0}555-0142\u{202c}",
        ] {
            assert_eq!(
                typed_phone(typed),
                Ok(Some("+13035550142".into())),
                "{typed:?}"
            );
        }
        assert_eq!(
            typed_phone("+44 20 7946 0000"),
            Ok(Some("+442079460000".into()))
        );
        assert_eq!(typed_phone("  "), Ok(None));
        for garbage in [
            "555-0142",
            "12345",
            "303 555 01421",
            "2 303 555 0142",
            "(103) 555-0142",
            "(033) 555-0142",
            "1 (103) 555-0142",
            "(303) 155-0142",
            "020 7946 0000",
            "07700 900123",
            "00 44 20 7946 0000",
            "303-555-0142 x12",
            "303-555-O142",
            "call me",
            "303+555+0142",
            "++13035550142",
        ] {
            assert_eq!(typed_phone(garbage), Err(()), "{garbage}");
        }
    }

    #[test]
    fn emails() {
        assert!(valid_email("ada@example.com"));
        for bad in [
            "ada",
            "@example.com",
            "ada@example",
            "ada@@example.com",
            "a da@example.com",
            "ada@.com",
        ] {
            assert!(!valid_email(bad), "{bad}");
        }
    }

    #[test]
    fn relative_times() {
        let m = 60_000;
        assert_eq!(ago(10 * m, 10 * m), "Just now");
        assert_eq!(ago(10 * m, 9 * m), "1 minute ago");
        assert_eq!(ago(200 * m, 0), "3 hours ago");
        assert_eq!(ago(3 * 1440 * m, 0), "3 days ago");
    }
}
