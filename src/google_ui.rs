//! Connecting a person's own Google Calendar: the section under
//! their hours, the trip to Google and back, and disconnecting. Nobody does any of it for anyone
//! else. The address Google sends people back to is never written anywhere.

use crate::auth::Person;
use crate::calendar_ui::{plain_page, viewer_refused};
use crate::email::Secret;
use crate::google::{self, Linked, Said, Unusable};
use crate::web::{CSP, actor_of, bare, oops, url_encode};
use crate::{AppState, inbox, now_ms};
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::sync::Arc;

type S = State<Arc<AppState>>;

/// What to do about any other failure to read Google.
const CHECK: &str =
    "If that doesn't help, ask whoever set up HighWest to check its Google settings.";
const OLD_LINK: &str = "This Google connection link isn't valid any more. Start again from Hours.";
const NOT_CONNECTED: &str = "Google Calendar wasn't connected.";
const COOKIE: &str = "hw_google";

/// What the hours page shows about one person's calendar.
pub(crate) struct Section {
    pub linked: Option<Linked>,
    /// The connection stands but Google couldn't be read just now.
    pub unread: bool,
    /// The viewer's own page, which alone has buttons.
    pub own: bool,
    /// This server can reach Google at all.
    pub set: bool,
    /// Google can be connected right now.
    pub connectable: bool,
}

pub(crate) fn section(v: &Section, name: &str) -> Markup {
    let connect = |words: &str, primary: bool| {
        html! {
            @if v.own && v.connectable {
                form method="post" action="/calendar/google/connect" data-native {
                    button.btn.btn-primary[primary] type="submit" { (words) }
                }
            }
        }
    };
    let disconnect = html! {
        @if v.own {
            form method="post" action="/calendar/google/disconnect" {
                button.btn type="submit" { "Disconnect" }
            }
        }
    };
    html! {
        @match &v.linked {
            None if v.own && v.connectable => {
                section.stack-sm aria-label="Google Calendar" {
                    h2.t-section { "Google Calendar" }
                    div.form-actions { (connect("Connect Google Calendar", false)) }
                }
            }
            None => {}
            Some(l) => {
                section.stack-sm aria-label="Google Calendar" {
                    h2.t-section { "Google Calendar" }
                    @if v.set && l.state == "connected" && !v.unread {
                        p { "Connected as " (l.account) }
                        div.form-actions { (disconnect) }
                    } @else if v.set && l.state == "connected" {
                        div.notice.notice-danger role="status" {
                            div.notice-body {
                                span.notice-title {
                                    "HighWest can\u{2019}t see "
                                    @if v.own { "your" } @else { "their" }
                                    " Google Calendar, so new bookings aren\u{2019}t offered for "
                                    @if v.own { "you." } @else { (name) "." }
                                }
                                span {
                                    @if !v.own { "Ask them to reconnect. " } @else if v.connectable { "Reconnect. " }
                                    (CHECK)
                                }
                            }
                        }
                        div.form-actions { (connect("Reconnect", true)) (disconnect) }
                    } @else {
                        div.notice.notice-danger role="status" {
                            div.notice-body { span.notice-title {
                                // Someone who can't reconnect isn't told it needs it.
                                @if v.own && !v.connectable && v.set { "HighWest can\u{2019}t see your Google Calendar. " }
                                @else { "Google Calendar needs reconnecting. " }
                                "New bookings aren't offered for "
                                @if v.own { "you" } @else { (name) }
                                // With this server's Google settings gone, only Disconnect can be offered.
                                @if !v.set { " until " @if v.own { "you disconnect" } @else { "they disconnect" } " or Google is set up here again." }
                                @else if v.connectable { " until you reconnect or disconnect." }
                                @else if v.own { " until you disconnect." }
                                @else { " until they reconnect or disconnect." }
                            } }
                        }
                        div.form-actions { (connect("Reconnect", true)) (disconnect) }
                    }
                }
            }
        }
    }
}

/// The hours page may send its connect form on to Google, and nowhere else.
pub(crate) fn allow_google(res: &mut Response, auth: &str) {
    let origin = auth.split('/').take(3).collect::<Vec<_>>().join("/");
    let policy = CSP.replace(
        "form-action 'self'",
        &format!("form-action 'self' {origin}"),
    );
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        res.headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
}

fn cookie(s: &AppState, value: &str, age: i64) -> String {
    let secure = if s.origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    format!(
        "{COOKIE}={value}; Path=/calendar/google; HttpOnly; SameSite=Lax; Max-Age={age}{secure}"
    )
}

/// What this browser was given when it started a connection.
fn held(h: &HeaderMap) -> String {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|c| c.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .unwrap_or_default()
        .to_owned()
}

fn gone() -> Response {
    bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
}

fn page(me: &Person, h: &HeaderMap, status: StatusCode, body: Markup) -> Response {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Google Calendar" } }
            (body)
        }
    };
    let crumbs = [("Calendars", "/calendar"), ("Hours", "/calendar/hours")];
    (status, plain_page(me, h, "/calendar/hours", &crumbs, body)).into_response()
}

fn problem(me: &Person, h: &HeaderMap, status: StatusCode, words: &str) -> Response {
    let body = html! {
        div.notice.notice-danger role="alert" { div.notice-body { span.notice-title { (words) } } }
        div.form-actions { a.btn href="/calendar/hours" { "Back to Hours" } }
    };
    page(me, h, status, body)
}

pub async fn connect(State(s): S, Extension(me): Extension<Person>) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let (Some(client), Some(auth)) = (s.google.client(&s.origin).await, s.google.auth()) else {
        return gone();
    };
    // The platform reads its own name off the front to bring the person back here.
    let state = format!("{}.{}", s.statements.audience, inbox::random_key());
    let verifier = inbox::random_key() + &inbox::random_key();
    let (kept, held, email) = (state.clone(), verifier.clone(), me.email.clone());
    let now = now_ms();
    if s.db
        .call(move |c| google::start(c, &kept, &email, &held, now))
        .await
        .is_err()
    {
        return oops();
    }
    let query: String = [
        ("client_id", client.id.as_str()),
        ("redirect_uri", &client.redirect),
        ("response_type", "code"),
        ("scope", google::SCOPES),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("state", &state),
        ("code_challenge", &google::challenge(&verifier)),
        ("code_challenge_method", "S256"),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", url_encode(v)))
    .collect::<Vec<_>>()
    .join("&");
    (
        [(header::SET_COOKIE, cookie(&s, &verifier, 600))],
        Redirect::to(&format!("{auth}?{query}")),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
pub struct Back {
    #[serde(default)]
    state: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    error: String,
}

/// Where Google sends the person back. It changes nothing: a link from anywhere can open it.
pub async fn returned(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<Back>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    if !s.google.is_set() {
        return gone();
    }
    let (state, verifier, email) = (q.state.clone(), held(&h), me.email.clone());
    let now = now_ms();
    match s
        .db
        .call(move |c| google::started(c, &state, &email, &verifier, now))
        .await
    {
        Ok(true) => {}
        Ok(false) => return problem(&me, &h, StatusCode::BAD_REQUEST, OLD_LINK),
        Err(_) => return oops(),
    }
    if !q.error.is_empty() || q.code.is_empty() {
        return problem(&me, &h, StatusCode::OK, NOT_CONNECTED);
    }
    let body = html! {
        p { "One more step to connect it." }
        form method="post" action="/calendar/google/return" data-native {
            input type="hidden" name="state" value=(q.state);
            input type="hidden" name="code" value=(q.code);
            div.form-actions {
                button.btn.btn-primary type="submit" { "Finish connecting" }
                a.btn href="/calendar/hours" { "Cancel" }
            }
        }
    };
    page(&me, &h, StatusCode::OK, body)
}

/// "Finish connecting": the only thing that stores a connection.
pub async fn finish(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(b): Form<Back>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let (Some(client), Some(_)) = (s.google.client(&s.origin).await, s.seal.as_ref()) else {
        return gone();
    };
    let verifier = held(&h);
    let (state, kept, email) = (b.state, verifier.clone(), me.email.clone());
    let now = now_ms();
    // Used up before Google is asked, so a second press finds nothing.
    match s
        .db
        .call(move |c| google::finish(c, &state, &email, &kept, now))
        .await
    {
        Ok(true) => {}
        Ok(false) => return problem(&me, &h, StatusCode::BAD_REQUEST, OLD_LINK),
        Err(_) => return oops(),
    }
    const UNFINISHED: &str = "Google didn't finish connecting. Start again from Hours.";
    let answer = match s.google.exchange(b.code, verifier, client.redirect).await {
        Said::Yes(answer) => answer,
        _ => return problem(&me, &h, StatusCode::BAD_GATEWAY, UNFINISHED),
    };
    let (refresh, account) = match google::granted(&answer) {
        Ok(granted) => granted,
        Err(why) => {
            // Google keeps a grant until told otherwise, so let go of one that isn't kept.
            let handed = ["refresh_token", "access_token"]
                .iter()
                .find_map(|k| answer[*k].as_str().filter(|t| !t.is_empty()));
            if let Some(token) = handed {
                s.google.revoke(Secret(token.to_owned())).await;
            }
            let words = match why {
                Unusable::NotTicked => {
                    "Not connected. Tick the box that lets HighWest see when you're busy, then try again."
                }
                Unusable::TooMuch => {
                    "Not connected. Google offered more access than HighWest asks for, so nothing was saved."
                }
                Unusable::Incomplete => UNFINISHED,
            };
            return problem(&me, &h, StatusCode::UNPROCESSABLE_ENTITY, words);
        }
    };
    let Some(key) = s.seal.as_ref() else {
        return gone();
    };
    let sealed = google::seal(key, &me.email, &refresh.0);
    let (email, actor) = (me.email.clone(), actor_of(&me));
    if s.db
        .call(move |c| google::connect(c, &email, &account, &sealed, &actor, now_ms()))
        .await
        .is_err()
    {
        return oops();
    }
    s.google.forget(&me.email);
    (
        [(header::SET_COOKIE, cookie(&s, "", 0))],
        Redirect::to("/calendar/hours"),
    )
        .into_response()
}

/// Anyone may take their own connection away, a viewer too.
pub async fn disconnect(State(s): S, Extension(me): Extension<Person>) -> Response {
    let (email, actor) = (me.email.clone(), actor_of(&me));
    let had =
        s.db.call(move |c| google::disconnect(c, &email, &actor, now_ms()))
            .await;
    let Ok(had) = had else {
        return oops();
    };
    drop_token(&s, &me.email, had).await;
    let back = if me.role.can_write() {
        "/calendar/hours"
    } else {
        "/calendar"
    };
    Redirect::to(back).into_response()
}

/// Lets go of a token already removed here: from memory, and at Google (best effort).
pub(crate) async fn drop_token(s: &AppState, person: &str, sealed: Option<Vec<u8>>) {
    s.google.forget(person);
    let token = sealed
        .zip(s.seal.as_ref())
        .and_then(|(sealed, key)| google::opened(key, person, &sealed));
    if let Some(token) = token {
        s.google.revoke(token).await;
    }
}
