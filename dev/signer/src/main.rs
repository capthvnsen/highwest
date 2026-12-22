//! dev-signer: a test-only stand-in for BlueWest's edge, for running HighWest on this machine.
//! It serves a throwaway key set, lets you pick one of three made-up people, and proxies to
//! HighWest with a signed person statement. On the public paths (`/f/`, `/u/`, `/h/`, `/c/`, `/b/`,
//! `/visit`, `/visit.js` and OAuth's public endpoints) it needs nobody signed in and signs a visitor statement instead, as
//! a host does. `/api/v1` and `/mcp` it forwards without sign-in. It is never in the release
//! image.

use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Request, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

const PEOPLE: [(&str, &str, &str, &str); 3] = [
    ("admin", "ada@example.com", "Ada Admin", "admin"),
    ("member", "max@example.com", "Max Member", "member"),
    ("viewer", "vic@example.com", "Vic Viewer", "viewer"),
];

struct Edge {
    key: SigningKey,
    kid: String,
    issuer: String,
    audience: String,
    upstream: String,
    client: Client<HttpConnector, Body>,
}

/// Only ever an issuer on this machine, so a statement from here can never pass for BlueWest's.
fn local_issuer(iss: &str) -> bool {
    match iss.strip_prefix("http://localhost") {
        Some("") => true,
        Some(port) => port
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A throwaway key for this run only.
fn new_key() -> SigningKey {
    loop {
        let mut b = [0u8; 32];
        getrandom::getrandom(&mut b).expect("random bytes");
        if let Ok(k) = SigningKey::from_slice(&b) {
            return k;
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

impl Edge {
    fn statement(&self, email: &str, name: &str, role: &str) -> String {
        let t = now();
        let h = B64
            .encode(json!({ "alg": "ES256", "typ": "bw-person+jwt", "kid": self.kid }).to_string());
        let c = json!({ "iss": self.issuer, "aud": self.audience, "sub": email, "email": email, "name": name, "role": role, "kind": "person", "iat": t, "exp": t + 300, "jti": random_hex(16) });
        self.signed(&h, &c)
    }

    /// The statement for a signed-out caller. A real host puts a keyed hash of the visitor's
    /// network in `bucket`; here everyone is one.
    fn visitor(&self) -> String {
        let t = now();
        let h = B64.encode(
            json!({ "alg": "ES256", "typ": "bw-visitor+jwt", "kid": self.kid }).to_string(),
        );
        let c = json!({ "iss": self.issuer, "aud": self.audience, "kind": "visitor", "bucket": "dev", "iat": t, "exp": t + 60 });
        self.signed(&h, &c)
    }

    fn signed(&self, h: &str, c: &serde_json::Value) -> String {
        let b = B64.encode(c.to_string());
        let sig: Signature = self.key.sign(format!("{h}.{b}").as_bytes());
        format!("{h}.{b}.{}", B64.encode(sig.to_bytes()))
    }
}

/// The paths a host lets through signed out. HighWest itself matches them exactly.
fn open_path(path: &str) -> bool {
    ["/f/", "/u/", "/h/", "/c/", "/b/"]
        .iter()
        .any(|p| path.starts_with(p))
        || matches!(
            path,
            "/visit"
                | "/visit.js"
                | "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-authorization-server"
                | "/oauth/register"
                | "/oauth/token"
        )
}

fn bar(who: Option<&str>) -> String {
    let who = who.map(|w| format!("<span>{w}</span>")).unwrap_or_default();
    format!(
        r#"<div class="banner" role="note"><strong>Local test sign-in</strong>{who}<a href="/_dev/signin">Switch person</a></div>"#
    )
}

fn person_of(
    req: &Request,
) -> Option<&'static (&'static str, &'static str, &'static str, &'static str)> {
    let cookies = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok());
    let key = cookies
        .flat_map(|c| c.split(';'))
        .find_map(|p| p.trim().strip_prefix("dev_person="))?;
    PEOPLE.iter().find(|p| p.0 == key)
}

/// The edge drops whatever x-tent-* a visitor sends before adding its own statement.
fn drop_tent_headers(h: &mut axum::http::HeaderMap) {
    let drop: Vec<_> = h
        .keys()
        .filter(|k| k.as_str().starts_with("x-tent-"))
        .cloned()
        .collect();
    for k in drop {
        h.remove(k);
    }
}

/// `/api/v1` and `/mcp`: no sign-in, no cookies and a visitor statement. `/api/v1` wants a key
/// before anything is forwarded; `/mcp` goes on without one so HighWest's own 401 can point to
/// OAuth. HighWest checks the key itself and does not need the statement.
async fn public(State(s): State<Arc<Edge>>, mut req: Request) -> Response {
    let keyed = req
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|v| v.as_bytes().starts_with(b"Bearer hw_"));
    if !keyed && req.uri().path() != "/mcp" {
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::WWW_AUTHENTICATE, "Bearer"),
            ],
            r#"{"error":"bad_key"}"#,
        )
            .into_response();
    }
    let pq = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("{}{pq}", s.upstream).parse::<Uri>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *req.uri_mut() = uri;
    let h = req.headers_mut();
    drop_tent_headers(h);
    h.remove(header::HOST);
    h.remove(header::COOKIE);
    h.insert(
        "x-tent-identity",
        HeaderValue::from_str(&s.visitor()).unwrap(),
    );
    match s.client.request(req).await {
        Ok(r) => r.into_response(),
        Err(_) => (StatusCode::BAD_GATEWAY, "HighWest is not answering.").into_response(),
    }
}

async fn keys(State(s): State<Arc<Edge>>) -> Response {
    let p = s.key.verifying_key().to_sec1_point(false);
    let set = json!({ "keys": [{ "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": s.kid, "x": B64.encode(p.x().unwrap()), "y": B64.encode(p.y().unwrap()) }] });
    (
        [(header::CONTENT_TYPE, "application/json")],
        set.to_string(),
    )
        .into_response()
}

async fn signin_page() -> Html<String> {
    let buttons: String = PEOPLE
        .iter()
        .map(|(k, email, name, role)| {
            format!(r#"<p><button name="person" value="{k}">{name}, {role} ({email})</button></p>"#)
        })
        .collect();
    Html(format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Local test sign-in</title><body>{}<h1>Sign in as</h1><form method="post" action="/_dev/signin">{buttons}</form></body></html>"#,
        bar(None)
    ))
}

async fn signin(Form(f): Form<HashMap<String, String>>) -> Response {
    match f
        .get("person")
        .and_then(|k| PEOPLE.iter().find(|p| p.0 == k))
    {
        Some(p) => (
            [(
                header::SET_COOKIE,
                format!("dev_person={}; Path=/; HttpOnly; SameSite=Lax", p.0),
            )],
            Redirect::to("/"),
        )
            .into_response(),
        None => (StatusCode::BAD_REQUEST, "Pick a person.").into_response(),
    }
}

async fn proxy(State(s): State<Arc<Edge>>, mut req: Request) -> Response {
    let open = open_path(req.uri().path());
    let person = person_of(&req).filter(|_| !open);
    if !open && person.is_none() {
        return Redirect::to("/_dev/signin").into_response();
    }
    let pq = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("{}{pq}", s.upstream).parse::<Uri>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *req.uri_mut() = uri;
    let h = req.headers_mut();
    // Like a host: whatever x-tent-* a visitor sends is dropped, and on a public path the
    // cookies too.
    drop_tent_headers(h);
    h.remove(header::HOST);
    h.remove(header::ACCEPT_ENCODING);
    let statement = match person {
        Some(&(_, email, name, role)) => s.statement(email, name, role),
        None => {
            h.remove(header::COOKIE);
            s.visitor()
        }
    };
    h.insert(
        "x-tent-identity",
        HeaderValue::from_str(&statement).unwrap(),
    );

    let res = match s.client.request(req).await {
        Ok(r) => r,
        Err(_) => return (StatusCode::BAD_GATEWAY, "HighWest is not answering.").into_response(),
    };
    let Some(&(_, _, name, role)) = person else {
        return res.into_response();
    };
    let (mut parts, body) = res.into_parts();
    let html = parts
        .headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if !html {
        return Response::from_parts(parts, Body::new(body));
    }
    let Ok(bytes) = body.collect().await.map(|b| b.to_bytes()) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let mut page = String::from_utf8_lossy(&bytes).into_owned();
    let tag = format!("{name}, {role}");
    if let Some(at) = page
        .find("<body")
        .and_then(|i| page[i..].find('>').map(|j| i + j + 1))
    {
        page.insert_str(at, &bar(Some(&tag)));
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(page))
}

#[tokio::main]
async fn main() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
    let issuer = env("SIGNER_ISSUER");
    if !local_issuer(&issuer) {
        eprintln!(
            "dev-signer refuses to start: SIGNER_ISSUER must be http://localhost or http://localhost:<port>"
        );
        std::process::exit(2);
    }
    let s = Arc::new(Edge {
        key: new_key(),
        kid: random_hex(8),
        issuer,
        audience: env("SIGNER_AUDIENCE"),
        upstream: env("SIGNER_UPSTREAM").trim_end_matches('/').to_owned(),
        client: Client::builder(TokioExecutor::new()).build_http(),
    });
    let app = Router::new()
        .route("/.well-known/tent-identity", get(keys))
        .route("/api/v1", any(public))
        .route("/api/v1/{*rest}", any(public))
        .route("/mcp", any(public))
        .route("/_dev/signin", get(signin_page).post(signin))
        .fallback(proxy)
        .with_state(s);
    let listen = std::env::var("SIGNER_LISTEN").unwrap_or_else(|_| "0.0.0.0:8081".into());
    let l = tokio::net::TcpListener::bind(&listen)
        .await
        .expect("listen");
    eprintln!("dev-signer: local test sign-in on {listen}");
    axum::serve(l, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::{local_issuer, open_path};

    #[test]
    fn only_the_public_paths_go_through_signed_out() {
        for path in [
            "/f/abc",
            "/u/abc",
            "/h/abc",
            "/c/abc",
            "/b/abc",
            "/b/m/abc",
            "/visit",
            "/visit.js",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
            "/oauth/register",
            "/oauth/token",
        ] {
            assert!(open_path(path), "{path}");
        }
        for path in [
            "/",
            "/contacts",
            "/f",
            "//f/abc",
            "/_bw/wake-at",
            "/fx/abc",
            "/c",
            "/cx/abc",
            "/b",
            "/bx/abc",
            "/visits",
            "/oauth/authorize",
            "/oauth/register/",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            assert!(!open_path(path), "{path}");
        }
    }

    #[test]
    fn refuses_any_issuer_but_localhost() {
        assert!(local_issuer("http://localhost"));
        assert!(local_issuer("http://localhost:48480"));
        for bad in [
            "https://localhost",
            "http://localhost.evil.example",
            "http://localhost:",
            "http://localhost:80/x",
            "http://localhost@evil.example",
            "https://tents.dev",
            "http://127.0.0.1:48480",
        ] {
            assert!(!local_issuer(bad), "{bad}");
        }
    }
}
