//! OAuth 2.1 sign-in for MCP tools. HighWest is resource server and authorization server in
//! one: a tool registers as a public client, an admin approves it on a page, and the code
//! exchange makes an ordinary key, so the key's role, caps, revocation and record are unchanged.
//! Codes, verifiers and tokens are never written to a log.

use crate::api::{self, BODY_MAX, Made};
use crate::auth::{Person, Role};
use crate::web::{bare, oops, shell_without_script, theme_of};
use crate::{AppState, now_ms};
use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CLIENTS_MOST: i64 = 100;
const CLIENT_NAME_MOST: usize = 100;
const REDIRECTS_MOST: usize = 5;
const REDIRECT_MOST: usize = 2_000;
const CLIENT_DAY: i64 = 24 * 3_600_000;
const CODE_LIVE: i64 = 10 * 60_000;
const CONNECTED: &str = " (connected tool)";
const KEY_NAME_MOST: usize = 60;

fn answer(status: StatusCode, body: Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn error(status: StatusCode, code: &str) -> Response {
    answer(status, json!({ "error": code }))
}

fn closed(s: &AppState) -> Option<Response> {
    (!s.public_api).then(|| error(StatusCode::NOT_FOUND, "not_found"))
}

// ---- Discovery -------------------------------------------------------------------------------

/// `GET /.well-known/oauth-protected-resource` (RFC 9728): where `/mcp` is and who signs for it.
pub async fn protected_resource(State(s): State<Arc<AppState>>) -> Response {
    if let Some(no) = closed(&s) {
        return no;
    }
    answer(
        StatusCode::OK,
        json!({
            "resource": format!("{}/mcp", s.origin),
            "authorization_servers": [s.origin],
            "bearer_methods_supported": ["header"],
        }),
    )
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414): only the public-client code flow.
pub async fn authorization_server(State(s): State<Arc<AppState>>) -> Response {
    if let Some(no) = closed(&s) {
        return no;
    }
    answer(
        StatusCode::OK,
        json!({
            "issuer": s.origin,
            "authorization_endpoint": format!("{}/oauth/authorize", s.origin),
            "token_endpoint": format!("{}/oauth/token", s.origin),
            "registration_endpoint": format!("{}/oauth/register", s.origin),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "token_endpoint_auth_methods_supported": ["none"],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

// ---- Clients ---------------------------------------------------------------------------------

struct Client {
    id: String,
    name: String,
    redirects: Vec<String>,
}

fn client_row(r: &rusqlite::Row) -> rusqlite::Result<(String, String, String)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
}

fn parse_client((id, name, text): (String, String, String)) -> rusqlite::Result<Client> {
    let redirects = serde_json::from_str(&text).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(Client {
        id,
        name,
        redirects,
    })
}

fn client_by_id(c: &Connection, id: &str) -> rusqlite::Result<Option<Client>> {
    c.prepare_cached("SELECT id, name, redirects FROM oauth_clients WHERE id = ?1")?
        .query_row([id], client_row)
        .optional()?
        .map(parse_client)
        .transpose()
}

/// Clients that never finished a code exchange live only a day. Cleanup is opportunistic: an
/// OAuth write does it, so no request ever waits on a timer for it.
fn prune_clients(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM oauth_clients WHERE token_at IS NULL AND created_at < ?1",
        [now - CLIENT_DAY],
    )?;
    // A code a day past its expiry can no longer be exchanged or replayed to any effect.
    c.execute(
        "DELETE FROM oauth_codes WHERE expires_at < ?1",
        [now - CLIENT_DAY],
    )?;
    Ok(())
}

/// At the cap, the oldest client with no live key makes room, so a burst of registrations
/// cannot shut out a real tool for a day. Only clients whose keys all still work are kept.
fn make_room(c: &Connection) -> rusqlite::Result<bool> {
    let gone = c.execute(
        "DELETE FROM oauth_clients WHERE id = (
           SELECT id FROM oauth_clients o WHERE NOT EXISTS (
             SELECT 1 FROM api_keys k WHERE k.oauth_client = o.id AND k.revoked_at IS NULL)
           ORDER BY created_at, id LIMIT 1)",
        [],
    )?;
    Ok(gone == 1)
}

fn host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let host = &authority[..=end];
        let after = &authority[end + 1..];
        if after.is_empty() {
            (host, None)
        } else {
            (host, Some(after.strip_prefix(':')?))
        }
    } else {
        if authority.matches(':').count() > 1 {
            return None;
        }
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port_ok = port.is_none_or(|p| {
        !p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u16>().is_ok_and(|p| p > 0)
    });
    (port_ok && !host.is_empty()).then_some((host, port))
}

fn authority(uri: &str) -> Option<&str> {
    let rest = uri.split_once("://")?.1;
    rest.split(['/', '?']).next().filter(|a| !a.is_empty())
}

/// The redirect URIs a tool may register: https anywhere, or http only on loopback. No
/// fragment, credentials or whitespace, so the exact string cannot hide where it goes.
fn redirect_ok(uri: &str) -> bool {
    if uri.is_empty()
        || uri.chars().count() > REDIRECT_MOST
        || uri.contains('#')
        || uri.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some((scheme, _)) = uri.split_once("://") else {
        return false;
    };
    let Some(authority) = authority(uri) else {
        return false;
    };
    if authority.contains('@') {
        return false;
    }
    let Some((host, _)) = host_port(authority) else {
        return false;
    };
    let plain = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .map_or_else(
            || {
                host.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            },
            |v6| v6.bytes().all(|b| b.is_ascii_hexdigit() || b == b':'),
        );
    if !plain {
        return false;
    }
    match scheme {
        "https" => true,
        "http" => host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]",
        _ => false,
    }
}

fn redirect_host(uri: &str) -> &str {
    authority(uri).unwrap_or(uri)
}

/// Whether the tool can do the one thing offered here. It may name more, as tools that would
/// also take a refresh token do: the answer says what it was given (RFC 7591, 3.2.1).
fn metadata_list(body: &serde_json::Map<String, Value>, name: &str, ours: &str) -> bool {
    match body.get(name) {
        None | Some(Value::Null) => true,
        Some(Value::Array(named)) => named.iter().any(|v| v == ours),
        _ => false,
    }
}

enum Registered {
    Made(String),
    Cap,
}

pub(crate) async fn limited_body(body: axum::body::Body) -> Result<axum::body::Bytes, Response> {
    match tokio::time::timeout(Duration::from_secs(10), to_bytes(body, BODY_MAX)).await {
        Ok(Ok(body)) => Ok(body),
        Ok(Err(_)) => Err(error(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request")),
        Err(_) => Err(error(StatusCode::REQUEST_TIMEOUT, "invalid_request")),
    }
}

/// `POST /oauth/register` (RFC 7591): open registration, capped so it cannot fill the database.
pub async fn register(State(s): State<Arc<AppState>>, req: Request) -> Response {
    if let Some(no) = closed(&s) {
        return no;
    }
    let (parts, body) = req.into_parts();
    if !api::is_json(&parts.headers) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request");
    }
    let body = match limited_body(body).await {
        Ok(body) => body,
        Err(res) => return res,
    };
    let body = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(body)) => body,
        _ => return error(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let redirects = match body.get("redirect_uris") {
        Some(Value::Array(uris)) if !uris.is_empty() && uris.len() <= REDIRECTS_MOST => {
            match uris
                .iter()
                .map(|u| u.as_str().filter(|u| redirect_ok(u)))
                .collect::<Option<Vec<_>>>()
            {
                Some(uris) => uris.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                None => return error(StatusCode::BAD_REQUEST, "invalid_redirect_uri"),
            }
        }
        _ => return error(StatusCode::BAD_REQUEST, "invalid_redirect_uri"),
    };
    let name = match body.get("client_name") {
        None | Some(Value::Null) => "Unnamed tool".to_owned(),
        Some(Value::String(name)) => {
            let name: String = crate::web::clean(name)
                .chars()
                .take(CLIENT_NAME_MOST)
                .collect();
            if name.is_empty() {
                "Unnamed tool".into()
            } else {
                name
            }
        }
        _ => return error(StatusCode::BAD_REQUEST, "invalid_client_metadata"),
    };
    let supported = metadata_list(&body, "grant_types", "authorization_code")
        && metadata_list(&body, "response_types", "code")
        && body
            .get("token_endpoint_auth_method")
            .is_none_or(|v| v == "none");
    if !supported {
        return error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    }
    let text = Value::Array(redirects.iter().map(|r| json!(r)).collect()).to_string();
    let stored_name = name.clone();
    let now = now_ms();
    let done = s
        .db
        .call(move |c| {
            prune_clients(c, now)?;
            let count: i64 = c.query_row("SELECT count(*) FROM oauth_clients", [], |r| r.get(0))?;
            if count >= CLIENTS_MOST && !make_room(c)? {
                return Ok(Registered::Cap);
            }
            let id = format!("client-{}", api::random(16));
            c.execute(
                "INSERT INTO oauth_clients (id, name, redirects, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, stored_name, text, now],
            )?;
            Ok(Registered::Made(id))
        })
        .await;
    match done {
        Ok(Registered::Made(id)) => answer(
            StatusCode::CREATED,
            json!({
                "client_id": id,
                "client_name": name,
                "redirect_uris": redirects,
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "client_id_issued_at": now / 1000,
            }),
        ),
        Ok(Registered::Cap) => error(StatusCode::CONFLICT, "client_cap"),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable"),
    }
}

// ---- Approval --------------------------------------------------------------------------------

struct AuthValid {
    client: Client,
    redirect_uri: String,
    challenge: String,
    state: Option<String>,
    resource: Option<String>,
}

enum AuthCheck {
    Invalid(&'static str),
    Valid(AuthValid),
}

fn pkce_ok(text: &str) -> bool {
    (43..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn check_auth(
    c: &Connection,
    params: &HashMap<String, String>,
    origin: &str,
) -> rusqlite::Result<AuthCheck> {
    let invalid = AuthCheck::Invalid;
    if params.get("response_type").map(String::as_str) != Some("code") {
        return Ok(invalid("That sign-in request isn't valid."));
    }
    let Some(client_id) = params.get("client_id") else {
        return Ok(invalid("That sign-in request isn't valid."));
    };
    let Some(client) = client_by_id(c, client_id)? else {
        return Ok(invalid("This tool isn't registered."));
    };
    let redirect_uri = match params.get("redirect_uri") {
        // OAuth 2.1 lets the address be omitted when exactly one is registered; the one HighWest
        // uses is still an exact registered string and is bound into the code.
        None if client.redirects.len() == 1 => client.redirects[0].clone(),
        Some(redirect_uri)
            if client
                .redirects
                .iter()
                .any(|registered| registered == redirect_uri) =>
        {
            redirect_uri.clone()
        }
        Some(_) => {
            return Ok(invalid(
                "That redirect address doesn't match what the tool registered.",
            ));
        }
        None => return Ok(invalid("That sign-in request isn't valid.")),
    };
    if params.get("code_challenge_method").map(String::as_str) != Some("S256")
        || !params.get("code_challenge").is_some_and(|c| pkce_ok(c))
    {
        return Ok(invalid("That sign-in request isn't valid."));
    }
    let resource = params.get("resource").cloned();
    if resource
        .as_deref()
        .is_some_and(|r| r != format!("{origin}/mcp"))
    {
        return Ok(invalid("This tool asked for somewhere else."));
    }
    Ok(AuthCheck::Valid(AuthValid {
        client,
        redirect_uri,
        challenge: params["code_challenge"].clone(),
        state: params.get("state").cloned(),
        resource,
    }))
}

fn parsed_form(raw: &[u8]) -> Option<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (name, value) in form_urlencoded::parse(raw) {
        if out.insert(name.into_owned(), value.into_owned()).is_some() {
            return None;
        }
    }
    Some(out)
}

fn form_kind(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
}

fn invalid_page(message: &'static str) -> Response {
    let mut res = bare(StatusCode::BAD_REQUEST, message);
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn authorize_markup(me: &Person, h: &HeaderMap, valid: &AuthValid) -> Markup {
    let client = &valid.client;
    let host = redirect_host(&valid.redirect_uri);
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Connect a tool" } }
            form.stack method="post" action="/oauth/authorize" {
                input type="hidden" name="response_type" value="code";
                input type="hidden" name="client_id" value=(client.id);
                input type="hidden" name="redirect_uri" value=(valid.redirect_uri);
                input type="hidden" name="code_challenge" value=(valid.challenge);
                input type="hidden" name="code_challenge_method" value="S256";
                @if let Some(state) = &valid.state { input type="hidden" name="state" value=(state); }
                @if let Some(resource) = &valid.resource { input type="hidden" name="resource" value=(resource); }
                section.card.section {
                    h2.t-section { (client.name) }
                    p.t-meta { "The tool gave this name itself." }
                    p { "It will send you back to " span.mono { (host) } " when you answer." }
                    fieldset.field {
                        legend.label { "What it may do" }
                        label.choice { input.radio type="radio" name="access" value="read" checked; span { "Read only" } }
                        label.choice { input.radio type="radio" name="access" value="change"; span { "Read and change" } }
                    }
                    p.t-meta { "Messages it causes still wait for a person, and a workflow it writes stays a draft." }
                }
                div.form-actions {
                    button.btn.btn-primary type="submit" name="decision" value="approve" { "Approve" }
                    button.btn type="submit" name="decision" value="cancel" { "Cancel" }
                }
            }
        }
    };
    shell_without_script(
        me,
        theme_of(h),
        "/today",
        "Connect a tool",
        &[
            ("Dashboard", "/today"),
            ("Connect a tool", "/oauth/authorize"),
        ],
        body,
    )
}

fn closed_page(s: &AppState, me: &Person) -> Option<Response> {
    if !s.public_api {
        return Some(bare(StatusCode::NOT_FOUND, "This page doesn't exist."));
    }
    (me.role != Role::Admin)
        .then(|| bare(StatusCode::FORBIDDEN, "Ask an admin to connect this tool."))
}

/// `GET /oauth/authorize`: the signed-in admin reads exactly what the tool asked for.
pub async fn authorize_page(State(s): State<Arc<AppState>>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let me = parts
        .extensions
        .get::<Person>()
        .expect("a person is checked")
        .clone();
    if let Some(no) = closed_page(&s, &me) {
        return no;
    }
    let Some(params) = parsed_form(parts.uri.query().unwrap_or("").as_bytes()) else {
        return invalid_page("That sign-in request isn't valid.");
    };
    let origin = s.origin.clone();
    let checked = s.db.call(move |c| check_auth(c, &params, &origin)).await;
    match checked {
        Ok(AuthCheck::Valid(valid)) => {
            let mut res = authorize_markup(&me, &parts.headers, &valid).into_response();
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            // Browsers hold a form's redirect to form-action too, so the tool's origin is allowed.
            let scheme = valid
                .redirect_uri
                .split_once("://")
                .map_or("https", |(s, _)| s);
            let csp = crate::web::CSP.replace(
                "form-action 'self'",
                &format!(
                    "form-action 'self' {scheme}://{}",
                    redirect_host(&valid.redirect_uri)
                ),
            );
            if let Ok(v) = HeaderValue::from_str(&csp) {
                res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
            }
            res
        }
        Ok(AuthCheck::Invalid(message)) => invalid_page(message),
        Err(_) => oops(),
    }
}

fn with_query(uri: &str, fields: &[(&str, &str)]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        query.append_pair(name, value);
    }
    let join = if uri.contains('?') { '&' } else { '?' };
    format!("{uri}{join}{}", query.finish())
}

fn redirect_error(valid: &AuthValid, code: &str, origin: &str) -> String {
    let mut fields = vec![("error", code), ("iss", origin)];
    if let Some(state) = &valid.state {
        fields.push(("state", state));
    }
    with_query(&valid.redirect_uri, &fields)
}

fn redirect_code(valid: &AuthValid, code: &str, origin: &str) -> String {
    let mut fields = vec![("code", code), ("iss", origin)];
    if let Some(state) = &valid.state {
        fields.push(("state", state));
    }
    with_query(&valid.redirect_uri, &fields)
}

enum Approved {
    Invalid(&'static str),
    Cancel(AuthValid),
    Yes(AuthValid, String),
}

/// `POST /oauth/authorize`: approval makes the one-use code; cancel tells the tool so.
pub async fn authorize_answer(State(s): State<Arc<AppState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let me = parts
        .extensions
        .get::<Person>()
        .expect("a person is checked")
        .clone();
    if let Some(no) = closed_page(&s, &me) {
        return no;
    }
    if !form_kind(&parts.headers) {
        return bare(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "That couldn't be read. Try again.",
        );
    }
    let Ok(body) = to_bytes(body, BODY_MAX).await else {
        return bare(
            StatusCode::PAYLOAD_TOO_LARGE,
            "That's too much to send at once.",
        );
    };
    let Some(params) = parsed_form(&body) else {
        return invalid_page("That sign-in request isn't valid.");
    };
    let cancel = match params.get("decision").map(String::as_str) {
        Some("cancel") => true,
        Some("approve") => false,
        _ => return invalid_page("That sign-in request isn't valid."),
    };
    let writes = match params.get("access").map(String::as_str) {
        Some("read") => false,
        Some("change") => true,
        _ if cancel => false,
        _ => return invalid_page("That sign-in request isn't valid."),
    };
    let now = now_ms();
    let origin = s.origin.clone();
    let checked = s
        .db
        .call(move |c| {
            match check_auth(c, &params, &origin)? {
                AuthCheck::Invalid(message) => Ok(Approved::Invalid(message)),
                AuthCheck::Valid(valid) if cancel => Ok(Approved::Cancel(valid)),
                AuthCheck::Valid(valid) => {
                    let code = api::random(32);
                    let hash = Sha256::digest(&code);
                    c.execute(
                        "INSERT INTO oauth_codes (hash, client_id, redirect_uri, challenge, person, writes, created_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            hash.as_slice(),
                            valid.client.id.as_str(),
                            valid.redirect_uri.as_str(),
                            valid.challenge.as_str(),
                            me.email.as_str(),
                            writes,
                            now,
                            now + CODE_LIVE,
                        ],
                    )?;
                    Ok(Approved::Yes(valid, code))
                }
            }
        })
        .await;
    let target = match checked {
        Ok(Approved::Invalid(message)) => return invalid_page(message),
        Ok(Approved::Cancel(valid)) => redirect_error(&valid, "access_denied", &s.origin),
        Ok(Approved::Yes(valid, code)) => redirect_code(&valid, &code, &s.origin),
        Err(_) => return oops(),
    };
    let mut res = Redirect::to(&target).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

// ---- The token --------------------------------------------------------------------------------

struct CodeRow {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    person: String,
    writes: bool,
    expires_at: i64,
    used_at: Option<i64>,
    key_id: Option<String>,
}

enum Exchange {
    Key(String),
    InvalidClient,
    InvalidGrant,
    Unavailable,
}

fn token_error(status: StatusCode, code: &str) -> Response {
    error(status, code)
}

/// `POST /oauth/token`: the PKCE exchange. Success makes no new kind of credential at all:
/// the access token is a key in `api_keys`, with everything a key already means.
pub async fn token(State(s): State<Arc<AppState>>, req: Request) -> Response {
    if let Some(no) = closed(&s) {
        return no;
    }
    let (parts, body) = req.into_parts();
    if !form_kind(&parts.headers) {
        return token_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request");
    }
    let body = match limited_body(body).await {
        Ok(body) => body,
        Err(res) => return res,
    };
    let Some(params) = parsed_form(&body) else {
        return token_error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    match params.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {}
        Some(_) => return token_error(StatusCode::BAD_REQUEST, "unsupported_grant_type"),
        None => return token_error(StatusCode::BAD_REQUEST, "invalid_request"),
    }
    let (Some(code), Some(client_id), Some(verifier)) = (
        params.get("code"),
        params.get("client_id"),
        params.get("code_verifier"),
    ) else {
        return token_error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    // OAuth 2.1 no longer makes the token request repeat the redirect URI. When a client sends
    // one it must be the exact string the code is bound to; when it does not, that binding is enough.
    let redirect_uri = params.get("redirect_uri").cloned();
    if params
        .get("resource")
        .is_some_and(|r| *r != format!("{}/mcp", s.origin))
    {
        return token_error(StatusCode::BAD_REQUEST, "invalid_target");
    }
    if !pkce_ok(verifier) {
        return token_error(StatusCode::BAD_REQUEST, "invalid_grant");
    }
    let (code, client_id, verifier) = (code.clone(), client_id.clone(), verifier.clone());
    let hashes = s.key_hashes.clone();
    let now = now_ms();
    let done = s
        .db
        .call(move |c| {
            prune_clients(c, now)?;
            let tx = c.transaction()?;
            let Some(client) = client_by_id(&tx, &client_id)? else {
                return Ok(Exchange::InvalidClient);
            };
            let hash: [u8; 32] = Sha256::digest(&code).into();
            let row = tx
                .prepare_cached(
                    "SELECT client_id, redirect_uri, challenge, person, writes, expires_at, used_at, key_id
                     FROM oauth_codes WHERE hash = ?1",
                )?
                .query_row([hash.as_slice()], |r| {
                    Ok(CodeRow {
                        client_id: r.get(0)?,
                        redirect_uri: r.get(1)?,
                        challenge: r.get(2)?,
                        person: r.get(3)?,
                        writes: r.get(4)?,
                        expires_at: r.get(5)?,
                        used_at: r.get(6)?,
                        key_id: r.get(7)?,
                    })
                })
                .optional()?;
            let Some(row) = row else {
                return Ok(Exchange::InvalidGrant);
            };
            // OAuth 2.1: a second exchange of a code that made a token revokes that token.
            if row.used_at.is_some() {
                if let Some(key_id) = &row.key_id {
                    api::revoke_inner(&tx, key_id, "system", now)?;
                }
                tx.commit()?;
                hashes.reread(c)?;
                return Ok(Exchange::InvalidGrant);
            }
            let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
            let good = row.client_id == client_id
                && redirect_uri
                    .as_deref()
                    .is_none_or(|sent| sent == row.redirect_uri)
                && row.expires_at > now
                && api::same(challenge.as_bytes(), row.challenge.as_bytes());
            if !good {
                return Ok(Exchange::InvalidGrant);
            }
            // The keys table holds 60 characters, so a long self-given client name is shortened;
            // the exact client is still on the row in `oauth_client` and shown as a connected tool.
            let room = KEY_NAME_MOST - CONNECTED.chars().count();
            let short = client.name.chars().take(room).collect::<String>();
            let name = format!("{}{CONNECTED}", short.trim_end());
            let made = api::make_inner(
                &tx,
                &name,
                row.writes,
                false,
                &row.person,
                None,
                Some(&client.id),
                now,
            )?;
            let Made::Yes(made) = made else {
                return Ok(Exchange::Unavailable);
            };
            let marked = tx.execute(
                "UPDATE oauth_codes SET used_at = ?2, key_id = ?3 WHERE hash = ?1 AND used_at IS NULL",
                params![hash.as_slice(), now, made.id],
            )?;
            if marked != 1 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            tx.execute(
                "UPDATE oauth_clients SET token_at = coalesce(token_at, ?2) WHERE id = ?1",
                params![client.id, now],
            )?;
            tx.commit()?;
            hashes.reread(c)?;
            Ok(Exchange::Key(made.key))
        })
        .await;
    match done {
        // shortcut: no refresh token, because the token lives until revoked exactly like a key.
        Ok(Exchange::Key(key)) => answer(
            StatusCode::OK,
            json!({ "access_token": key, "token_type": "Bearer" }),
        ),
        Ok(Exchange::InvalidClient) => token_error(StatusCode::BAD_REQUEST, "invalid_client"),
        Ok(Exchange::InvalidGrant) => token_error(StatusCode::BAD_REQUEST, "invalid_grant"),
        Ok(Exchange::Unavailable) | Err(_) => {
            token_error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::redirect_ok;

    #[test]
    fn redirect_addresses_follow_the_shape() {
        for good in [
            "https://tool.example/callback",
            "https://tool.example:8443/cb?x=1",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:3000/callback",
            "http://[::1]:3000/callback",
            "http://localhost/callback",
        ] {
            assert!(redirect_ok(good), "{good}");
        }
        for bad in [
            "http://tool.example/callback",
            "http://127.0.0.1.evil.example/callback",
            "https://tool.example/callback#fragment",
            "https://a;script-src/callback",
            "https://a,b.example/callback",
            "https://user@tool.example/callback",
            "https:///callback",
            "ftp://tool.example/callback",
        ] {
            assert!(!redirect_ok(bad), "{bad}");
        }
    }
}
