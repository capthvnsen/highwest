//! Test copy only: a call held by the browser, to learn what an iPhone's home screen app allows.

use crate::auth::{Person, Role};
use crate::web::{CSP, bare, oops};
use crate::{AppState, assets, db, push};
use axum::extract::{Extension, Form, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use maud::{DOCTYPE, html};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<AppState>>;
const ACCOUNT: &str = "fcdd3da0-5cc2-4f7b-86e3-ed977bfa90cd";
const CALLER_APP: &str = "3128028916120291163";
const NUMBER: &str = "+18888086065";

/// One request to Telnyx with the saved key.
pub async fn telnyx(
    s: &Arc<AppState>,
    method: String,
    path: String,
    body: String,
) -> Option<(u16, String)> {
    let seal = s.seal.clone();
    let key =
        s.db.call(move |c| {
            let (id, sealed): (i64, Vec<u8>) = c.query_row(
                "SELECT id, secret_sealed FROM connections WHERE provider = 'telnyx'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(seal
                .and_then(|k| k.unseal(id, &sealed))
                .and_then(|p| serde_json::from_slice::<serde_json::Value>(&p).ok())
                .and_then(|v| v["apiKey"].as_str().map(str::to_owned)))
        })
        .await
        .ok()??;
    tokio::task::spawn_blocking(move || {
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
                Some((r.status(), r.into_string().unwrap_or_default()))
            }
            Err(_) => None,
        }
    })
    .await
    .ok()?
}

/// The browser's Telnyx credential: its id and its SIP name.
async fn credential(s: &Arc<AppState>) -> Option<(String, String)> {
    let kept = s.db.call(|c| db::setting(c, "test_phone")).await.ok()??;
    let (id, sip) = kept.split_once(' ')?;
    Some((id.to_owned(), sip.to_owned()))
}

pub async fn page(Extension(me): Extension<Person>, RawQuery(q): RawQuery) -> Response {
    if me.role != Role::Admin {
        return bare(StatusCode::FORBIDDEN, "Admins only.");
    }
    let ringing = q.is_some_and(|q| q.contains("ring"));
    let page = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "Phone test" }
                link rel="stylesheet" href=(assets::url("bw.css"));
                link rel="stylesheet" href=(assets::url("hw.css"));
                script src=(assets::url("telnyx.js")) defer {}
                script src=(assets::url("ringtest.js")) defer {}
            }
            body {
                main {
                    h1 { @if ringing { "Incoming test call" } @else { "Phone test" } }
                    p { "Talks to the AI agent. These test calls are recorded." }
                    p id="state" role="status" { "Ready." }
                    p { button.btn.btn-primary id="go" type="button" { @if ringing { "Answer" } @else { "Call" } } }
                    p { button.btn id="hang" type="button" hidden { "Hang up" } }
                    p { button.btn id="later" type="button" { "Ring me in 12 seconds" } }
                    audio id="far" autoplay playsinline {}
                    pre id="log" {}
                    p { a href="/today" { "Back to HighWest" } }
                }
            }
        }
    };
    let csp = format!("{CSP}; connect-src 'self' wss://*.telnyx.com https://*.telnyx.com");
    ([(header::CONTENT_SECURITY_POLICY, csp)], page).into_response()
}

pub async fn token(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return bare(StatusCode::FORBIDDEN, "Admins only.");
    }
    let Some((id, _)) = credential(&s).await else {
        return oops();
    };
    let path = format!("/v2/telephony_credentials/{id}/token");
    match telnyx(&s, "POST".into(), path, "{}".into()).await {
        Some((200..=299, token)) => token.into_response(),
        got => {
            eprintln!("phone test: no token, {:?}", got.map(|g| g.0));
            oops()
        }
    }
}

pub async fn ring(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return bare(StatusCode::FORBIDDEN, "Admins only.");
    }
    let Some((_, sip)) = credential(&s).await else {
        return oops();
    };
    let then = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><Dial callerId="{NUMBER}"><Number>{NUMBER}</Number></Dial></Response>"#
    );
    let body = json!({
        "ApplicationSid": CALLER_APP, "From": NUMBER, "To": format!("sip:{sip}@sip.telnyx.com"),
        "Texml": then, "Record": true, "RecordingChannels": "dual", "RecordingTrack": "both", "TimeLimit": 180,
    });
    let path = format!("/v2/texml/Accounts/{ACCOUNT}/Calls");
    match telnyx(&s, "POST".into(), path, body.to_string()).await {
        Some((200..=299, _)) => "Ringing.".into_response(),
        Some((status, said)) => {
            eprintln!("phone test: call refused {status} {said}");
            bare(StatusCode::BAD_GATEWAY, "Telnyx refused the call.")
        }
        None => oops(),
    }
}

/// Rings in 12 seconds, time enough to lock the phone.
pub async fn push(State(s): S, Extension(me): Extension<Person>) -> Response {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(12)).await;
        let told = push::ring(
            &s,
            &me.email,
            "Incoming call",
            "Test caller. Tap to answer.",
            "/settings/cx/phone?ring",
            "call",
            Duration::from_secs(30),
        )
        .await
        .map_err(|_| "could not look up the phones");
        eprintln!("phone test: push {told:?}");
    });
    "Soon.".into_response()
}

pub async fn log(Extension(me): Extension<Person>, Form(f): Form<HashMap<String, String>>) {
    if me.role == Role::Admin {
        let said: String = f
            .get("log")
            .map_or("", String::as_str)
            .chars()
            .take(6000)
            .collect();
        eprintln!("phone test log:\n{said}");
    }
}
