//! A form that creates something creates it once, however often it is sent: a double click, or
//! Back and send again. Each such form is served with its own key; the same form sent again
//! unchanged gets the first answer back instead of running again. A page that shows a value once
//! is never kept: sending its form again is only told it was done. Bookings key themselves (K1).

use crate::auth::Person;
use crate::web::{bare, oops};
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Every page POST that creates something. A new creating form belongs here.
const CREATES: &[&str] = &[
    "/contacts",
    "/contacts/lists",
    "/contacts/{id}/notes",
    "/contacts/{id}/tasks",
    "/contacts/{id}/tags",
    "/contacts/{id}/consent",
    "/contacts/{id}/email",
    "/contacts/{id}/text",
    "/conversations/{id}/reply",
    "/pipeline/deals",
    "/pipeline/deals/{id}/notes",
    "/pipeline/deals/{id}/tasks",
    "/calendar/block",
    "/calendar/types",
    "/settings/forms",
    "/settings/email",
    "/settings/email/replies",
    "/settings/texts",
    "/settings/apps",
    "/settings/apps/{id}/test",
    "/settings/apps/{id}/again",
    "/settings/cx/knowledge",
    "/settings/cx/try",
    "/settings/keys",
    "/settings/clients",
    "/settings/import-export/import",
    "/groups",
    "/groups/{id}/test",
    "/settings/import-export/setup/bring",
    "/today/senders/{id}",
    "/workflows",
    "/workflows/{id}/add",
    "/workflows/{id}/copy",
    "/workflows/{id}/add-trigger",
    "/workflows/{id}/start",
];

/// Creating forms whose answer shows a value once, with what sending one again is told instead.
/// A new page like that belongs here as well as above.
const SHOWN_ONCE: &[(&str, &str)] = &[
    (
        "/settings/apps",
        "That webhook is already added. Its signing secret is shown only once. If you didn't copy it, delete the webhook and add it again.",
    ),
    (
        "/settings/keys",
        "That key is already made. A key is shown only once. If you didn't copy it, revoke it and make a new one.",
    ),
];

const FIELD: &str = "once";
const KEEP_MS: i64 = 24 * 3_600_000;
/// The most forms remembered at once, and the largest answer kept for one, so sending many
/// cannot grow memory without end.
const KEEP_MOST: usize = 2_000;
const KEEP_BYTES: usize = 64 * 1024;

type Answer = (StatusCode, HeaderMap, axum::body::Bytes);
/// What a form sent again gets: the first answer, or a sentence where that answer is not kept.
#[derive(Clone)]
enum Kept {
    Answer(Answer),
    Said(&'static str),
}
type Slot = Arc<tokio::sync::Mutex<Option<Kept>>>;
type Forms = HashMap<[u8; 32], (i64, Slot)>;

/// The forms already sent, by what was sent, with when and the answer.
// shortcut: held in memory, so Back and send again after a restart creates again; keeping them
// longer needs a table.
#[derive(Clone, Default)]
pub struct Sent(Arc<Mutex<Forms>>);

fn creates(path: &str) -> bool {
    CREATES.iter().any(|pattern| {
        let mut parts = path.split('/');
        pattern
            .split('/')
            .all(|want| parts.next().is_some_and(|p| want == "{id}" || want == p))
            && parts.next().is_none()
    })
}

/// Gives every creating form on a page its own key. `data-keep` has hw.js put it back after a
/// send that got no answer, so sending again from the reloaded page is still the same send.
fn keyed(page: &str) -> String {
    let mut out = String::with_capacity(page.len() + 512);
    let mut rest = page;
    // Everything a person typed is escaped, so these only ever match the page's own markup.
    while let Some(start) = rest.find("<form ") {
        let Some(end) = rest[start..].find('>').map(|n| start + n + 1) else {
            break;
        };
        let tag = &rest[start..end];
        out.push_str(&rest[..end]);
        let action = tag
            .split(" action=\"")
            .nth(1)
            .and_then(|a| a.split(['"', '?', '#']).next());
        if tag.contains(" method=\"post\"") && action.is_some_and(creates) {
            out.push_str(&format!(
                "<input type=\"hidden\" name=\"{FIELD}\" value=\"{}\" data-keep=\"\">",
                crate::inbox::random_key()
            ));
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

pub async fn once(State(sent): State<Sent>, req: Request, next: Next) -> Response {
    let res = if req.method() == Method::POST && creates(req.uri().path()) {
        first_answer(sent, req, next).await
    } else {
        next.run(req).await
    };
    let html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if !html {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(body) = to_bytes(body, usize::MAX).await else {
        return oops();
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(keyed(&String::from_utf8_lossy(&body))))
}

async fn first_answer(sent: Sent, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(body) = to_bytes(body, 64 * 1024).await else {
        return bare(
            StatusCode::PAYLOAD_TOO_LARGE,
            "That's too much to send at once.",
        );
    };
    if !form_urlencoded::parse(&body).any(|(k, v)| k == FIELD && !v.is_empty()) {
        return next.run(Request::from_parts(parts, Body::from(body))).await;
    }
    let mut hash = Sha256::new();
    if let Some(who) = parts.extensions.get::<Person>() {
        hash.update(format!("{}\0{:?}\0", who.email, who.role));
    }
    hash.update(parts.uri.path());
    hash.update([0]);
    hash.update(&body);
    let slot = {
        let Ok(mut map) = sent.0.lock() else {
            return oops();
        };
        let now = crate::now_ms();
        map.retain(|_, (at, _)| now - *at <= KEEP_MS);
        let key: [u8; 32] = hash.finalize().into();
        // Full: the oldest makes room, so one person filling it cannot switch this off.
        if map.len() >= KEEP_MOST
            && !map.contains_key(&key)
            && let Some(oldest) = map.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| *k)
        {
            map.remove(&oldest);
        }
        map.entry(key).or_insert((now, Slot::default())).1.clone()
    };
    let said = SHOWN_ONCE
        .iter()
        .find(|(path, _)| *path == parts.uri.path())
        .map(|(_, said)| *said);
    let req = Request::from_parts(parts, Body::from(body));
    // On its own task: a browser drops the first of two clicks, and the write it started must
    // still be remembered for the second.
    tokio::spawn(async move {
        let mut first = slot.lock().await;
        match first.clone() {
            Some(Kept::Answer(answer)) => return answer.into_response(),
            Some(Kept::Said(said)) => return bare(StatusCode::CONFLICT, said),
            None => {}
        }
        let (parts, body) = next.run(req).await.into_parts();
        let Ok(body) = to_bytes(body, usize::MAX).await else {
            return oops();
        };
        // A refusal or a failure is not remembered: sending it again tries again.
        // Nor is an answer too large to keep.
        if parts.status.is_success() || parts.status.is_redirection() {
            if let Some(said) = said {
                *first = Some(Kept::Said(said));
            } else if body.len() <= KEEP_BYTES {
                *first = Some(Kept::Answer((
                    parts.status,
                    parts.headers.clone(),
                    body.clone(),
                )));
            }
        }
        Response::from_parts(parts, Body::from(body))
    })
    .await
    .unwrap_or_else(|_| oops())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::middleware::from_fn_with_state;
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    #[tokio::test]
    async fn when_full_the_oldest_is_forgotten_and_a_new_form_is_still_remembered() {
        let runs = Arc::new(AtomicUsize::new(0));
        let handler = {
            let runs = runs.clone();
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                StatusCode::SEE_OTHER
            }
        };
        let sent = Sent::default();
        let app = Router::new()
            .route("/contacts", post(handler))
            .layer(from_fn_with_state(sent.clone(), once));
        let send = |key: String| {
            let req = Request::post("/contacts")
                .body(Body::from(format!("once={key}")))
                .unwrap();
            app.clone().oneshot(req)
        };
        send("oldest".into()).await.unwrap();
        // Remembered longer ago than all the rest, whatever the clock does.
        sent.0
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|v| v.0 -= 1_000);
        for n in 1..KEEP_MOST {
            send(n.to_string()).await.unwrap();
        }
        // A double click once it is full still runs once.
        for _ in 0..2 {
            let status = send("new".into()).await.unwrap().status();
            assert_eq!(status, StatusCode::SEE_OTHER);
        }
        assert_eq!(runs.load(Ordering::SeqCst), KEEP_MOST + 1);
        assert_eq!(sent.0.lock().unwrap().len(), KEEP_MOST);
        send("oldest".into()).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), KEEP_MOST + 2);
    }

    #[tokio::test]
    async fn an_answer_too_large_to_keep_is_not_remembered() {
        for (size, ran) in [(KEEP_BYTES, 1), (KEEP_BYTES + 1, 2)] {
            let runs = Arc::new(AtomicUsize::new(0));
            let handler = {
                let runs = runs.clone();
                move || async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    "x".repeat(size)
                }
            };
            let app = Router::new()
                .route("/contacts", post(handler))
                .layer(from_fn_with_state(Sent::default(), once));
            for _ in 0..2 {
                let req = Request::post("/contacts")
                    .body(Body::from("once=k"))
                    .unwrap();
                let res = app.clone().oneshot(req).await.unwrap();
                let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
                assert_eq!(body.len(), size);
            }
            assert_eq!(runs.load(Ordering::SeqCst), ran, "{size}");
        }
    }

    #[tokio::test]
    async fn a_first_click_the_browser_drops_still_counts() {
        let runs = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let handler = {
            let (runs, started, finish) = (runs.clone(), started.clone(), finish.clone());
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                finish.notified().await;
                StatusCode::SEE_OTHER
            }
        };
        let app = Router::new()
            .route("/contacts", post(handler))
            .layer(from_fn_with_state(Sent::default(), once));
        let send = || {
            let req = Request::post("/contacts")
                .body(Body::from("once=k&first_name=Ada"))
                .unwrap();
            app.clone().oneshot(req)
        };
        let first = tokio::spawn(send());
        started.notified().await;
        first.abort();
        assert!(first.await.is_err());
        finish.notify_one();
        // One permit: it ends the first run, or a second one that should not exist.
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), send()).await;
        assert_eq!(second.unwrap().unwrap().status(), StatusCode::SEE_OTHER);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
