//! OAuth sign-in for MCP tools: registration, approval, PKCE and the key the flow makes.
//! Requests go straight at the app, as a tool and as the signed-in person approving it.

use super::*;
use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub(super) const REDIRECT: &str = "https://tool.example/callback";
pub(super) const VERIFIER: &str = "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijk";
const STATE: &str = "a state with spaces";
const RESOURCE: &str = "http://localhost:48480/mcp";

pub(super) fn challenge() -> String {
    B64.encode(Sha256::digest(VERIFIER.as_bytes()))
}

pub(super) fn encode(fields: &[(&str, &str)]) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        out.append_pair(name, value);
    }
    out.finish()
}

pub(super) fn auth_fields<'a>(
    client: &'a str,
    redirect: &'a str,
    challenge: &'a str,
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", redirect),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", STATE),
        ("resource", RESOURCE),
    ]
}

pub(super) fn location_fields(h: &HeaderMap) -> HashMap<String, String> {
    let location = h[header::LOCATION].to_str().unwrap();
    let query = location.split_once('?').unwrap().1;
    form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

async fn register(t: &T, name: &str, redirects: &[&str]) -> (StatusCode, Value) {
    let body = json!({ "client_name": name, "redirect_uris": redirects }).to_string();
    let (status, _, out) = t
        .raw(
            "POST",
            "/oauth/register",
            &[("content-type", "application/json")],
            body,
        )
        .await;
    (status, serde_json::from_str(&out).unwrap_or(Value::Null))
}

pub(super) async fn client(t: &T) -> String {
    let (status, out) = register(t, "Test Tool", &[REDIRECT]).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["client_name"], "Test Tool");
    assert_eq!(out["token_endpoint_auth_method"], "none");
    out["client_id"].as_str().unwrap().to_owned()
}

async fn approve(t: &T, role: &str, client: &str, access: &str) -> (StatusCode, HeaderMap, String) {
    let challenge = challenge();
    let fields = auth_fields(client, REDIRECT, &challenge);
    let person = t.person(role);
    let mut form = fields.clone();
    form.push(("access", access));
    form.push(("decision", "approve"));
    t.post_form(
        "/oauth/authorize",
        &person,
        Some(ISS),
        Some("same-origin"),
        &encode(&form),
    )
    .await
}

async fn code_for(t: &T, client: &str, access: &str) -> String {
    let (status, h, body) = approve(t, "admin", client, access).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let fields = location_fields(&h);
    assert_eq!(fields.get("state").map(String::as_str), Some(STATE));
    assert_eq!(fields.get("iss").map(String::as_str), Some(ISS));
    fields.get("code").unwrap().to_owned()
}

pub(super) async fn token_answer(
    t: &T,
    client: &str,
    code: &str,
    verifier: &str,
) -> (StatusCode, HeaderMap, Value) {
    let body = encode(&[
        ("grant_type", "authorization_code"),
        ("client_id", client),
        ("redirect_uri", REDIRECT),
        ("code", code),
        ("code_verifier", verifier),
        ("resource", RESOURCE),
    ]);
    let (status, h, out) = t
        .raw(
            "POST",
            "/oauth/token",
            &[("content-type", "application/x-www-form-urlencoded")],
            body,
        )
        .await;
    (status, h, serde_json::from_str(&out).unwrap_or(Value::Null))
}

async fn connected(t: &T, access: &str) -> (String, String) {
    let client = client(t).await;
    let code = code_for(t, &client, access).await;
    let (status, h, out) = token_answer(t, &client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let token = out["access_token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("hw_"));
    assert_eq!(out["token_type"], "Bearer");
    assert!(out.get("refresh_token").is_none(), "{out}");
    (client, token)
}

async fn mcp_list(t: &T, key: &str) -> (StatusCode, HeaderMap, Value) {
    let bearer = format!("Bearer {key}");
    let body = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/list",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": {},
        } },
    })
    .to_string();
    let (status, h, out) = t
        .raw(
            "POST",
            "/mcp",
            &[
                ("authorization", &bearer),
                ("content-type", "application/json"),
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/list"),
            ],
            body,
        )
        .await;
    (status, h, serde_json::from_str(&out).unwrap_or(Value::Null))
}

async fn mcp_add_contact(t: &T, key: &str) -> Value {
    let bearer = format!("Bearer {key}");
    let body = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "add_contact",
            "arguments": { "firstName": "OAuth" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    })
    .to_string();
    let (_, _, out) = t
        .raw(
            "POST",
            "/mcp",
            &[
                ("authorization", &bearer),
                ("content-type", "application/json"),
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/call"),
                ("mcp-name", "add_contact"),
            ],
            body,
        )
        .await;
    serde_json::from_str(&out).unwrap_or(Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_the_whole_flow_makes_a_key_that_mcp_can_use() {
    let t = setup().await;
    let (status, _, body) = t
        .raw("GET", "/.well-known/oauth-protected-resource", &[], "")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resource: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(resource["resource"], format!("{ISS}/mcp"));
    assert_eq!(resource["authorization_servers"], json!([ISS]));

    let (status, _, body) = t
        .raw("GET", "/.well-known/oauth-authorization-server", &[], "")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let metadata: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(metadata["issuer"], ISS);
    assert_eq!(
        metadata["authorization_endpoint"],
        format!("{ISS}/oauth/authorize")
    );
    assert_eq!(metadata["token_endpoint"], format!("{ISS}/oauth/token"));
    assert_eq!(
        metadata["registration_endpoint"],
        format!("{ISS}/oauth/register")
    );
    assert_eq!(metadata["response_types_supported"], json!(["code"]));
    assert_eq!(
        metadata["grant_types_supported"],
        json!(["authorization_code"])
    );
    assert_eq!(
        metadata["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
    assert_eq!(
        metadata["code_challenge_methods_supported"],
        json!(["S256"])
    );

    let client = client(&t).await;
    let query = encode(&auth_fields(&client, REDIRECT, &challenge()));
    let admin = t.person("admin");
    let (status, _, page) = t
        .get(&format!("/oauth/authorize?{query}"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Test Tool"));
    assert!(page.contains("gave this name itself"), "{page}");
    assert!(page.contains("tool.example"), "{page}");
    assert!(
        page.contains("Read only") && page.contains("Read and change"),
        "{page}"
    );
    assert!(
        page.contains("Approve") && page.contains("Cancel"),
        "{page}"
    );
    assert!(!page.contains("<script"), "{page}");

    let code = code_for(&t, &client, "change").await;
    let (status, _, out) = token_answer(&t, &client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let token = out["access_token"].as_str().unwrap();
    assert!(token.starts_with("hw_"));
    assert_eq!(out.as_object().unwrap().len(), 2, "{out}");

    let (status, _, out) = mcp_list(&t, token).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(
        out["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "add_note")
    );
    let row = t
        .sql_text(&format!(
            "SELECT name || '|' || created_by || '|' || writes || '|' || coalesce(oauth_client, '') FROM api_keys WHERE oauth_client = '{client}'"
        ))
        .await;
    assert_eq!(
        row,
        format!("Test Tool (connected tool)|admin@example.com|1|{client}")
    );

    let (status, _, page) = t.get("/settings/apps", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Test Tool (connected tool)"), "{page}");
    assert!(page.contains("connected tool"), "{page}");
    assert!(page.contains("Revoke"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_viewer_or_member_is_refused_at_authorize() {
    let t = setup().await;
    let client = client(&t).await;
    let query = encode(&auth_fields(&client, REDIRECT, &challenge()));
    for role in ["viewer", "member"] {
        let person = t.person(role);
        let (status, _, page) = t
            .get(&format!("/oauth/authorize?{query}"), Some(&person))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {page}");
        assert!(
            page.contains("Ask an admin to connect this tool."),
            "{page}"
        );
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM oauth_codes").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_wrong_verifier_makes_no_token() {
    let t = setup().await;
    let client = client(&t).await;
    let code = code_for(&t, &client, "change").await;
    let wrong = format!("{VERIFIER}x");
    let (status, _, out) = token_answer(&t, &client, &code, &wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["error"], "invalid_grant");
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_reused_code_revokes_the_token_it_made() {
    let t = setup().await;
    let client = client(&t).await;
    let code = code_for(&t, &client, "change").await;
    let (status, _, out) = token_answer(&t, &client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let token = out["access_token"].as_str().unwrap().to_owned();
    assert_eq!(mcp_list(&t, &token).await.0, StatusCode::OK);

    let (status, _, out) = token_answer(&t, &client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["error"], "invalid_grant");
    let (status, h, out) = mcp_list(&t, &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{out}");
    assert_eq!(out["error"], "bad_key");
    assert_eq!(
        h[header::WWW_AUTHENTICATE],
        format!("Bearer resource_metadata=\"{ISS}/.well-known/oauth-protected-resource\"")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_an_expired_code_is_refused() {
    let t = setup().await;
    let client = client(&t).await;
    let code = code_for(&t, &client, "change").await;
    t.sql("UPDATE oauth_codes SET expires_at = 1").await;
    let (status, _, out) = token_answer(&t, &client, &code, VERIFIER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["error"], "invalid_grant");
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_mismatched_redirect_is_an_error_page_and_never_redirected_to() {
    let t = setup().await;
    let client = client(&t).await;
    let query = encode(&auth_fields(
        &client,
        "https://evil.example/callback",
        &challenge(),
    ));
    let admin = t.person("admin");
    let (status, h, page) = t
        .get(&format!("/oauth/authorize?{query}"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    assert!(!h.contains_key(header::LOCATION));
    assert!(page.contains("redirect"), "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM oauth_codes").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_non_https_redirect_is_refused_unless_it_is_loopback() {
    let t = setup().await;
    for redirect in ["http://tool.example/callback", "http://192.0.2.1/callback"] {
        let (status, out) = register(&t, "Test Tool", &[redirect]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{redirect}: {out}");
        assert_eq!(out["error"], "invalid_redirect_uri");
    }
    for redirect in [
        "http://127.0.0.1:3000/callback",
        "http://[::1]:3000/callback",
        "http://localhost:3000/callback",
    ] {
        assert_eq!(
            register(&t, "Test Tool", &[redirect]).await.0,
            StatusCode::CREATED
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_clients_are_capped_at_one_hundred() {
    let t = setup().await;
    let mut inserts = String::new();
    let now = highwest::now_ms();
    for n in 0..100 {
        inserts.push_str(&format!(
            "INSERT INTO oauth_clients (id, name, redirects, created_at) VALUES ('client-{n:022}', 'Tool', '[\"https://tool.example/callback\"]', {now});\n"
        ));
    }
    t.sql(&inserts).await;
    // A burst cannot shut a real tool out: the oldest client with no live key makes room.
    let (status, out) = register(&t, "One more", &[REDIRECT]).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM oauth_clients").await, 100);
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM oauth_clients WHERE id = 'client-{:022}'",
            0
        ))
        .await,
        0
    );
    // Only when every client holds a working key is the next one refused.
    t.sql("UPDATE oauth_clients SET token_at = 1").await;
    t.sql(
        "INSERT INTO api_keys (id, name, hash, hint, writes, starts, created_by, created_at, oauth_client)
         SELECT 'key-' || printf('%012d', rowid), 'Tool', randomblob(32), 'hw_abc', 0, 0, 'a@example.com', 1, id
         FROM oauth_clients",
    )
    .await;
    let (status, out) = register(&t, "One too many", &[REDIRECT]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert_eq!(out["error"], "client_cap");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_read_only_token_refuses_a_write_tool() {
    let t = setup().await;
    let (_, token) = connected(&t, "read").await;
    let before = t.records().await;
    let out = mcp_add_contact(&t, &token).await;
    assert_eq!(out["result"]["isError"], true, "{out}");
    assert_eq!(
        out["result"]["structuredContent"]["error"], "not_allowed",
        "{out}"
    );
    assert_eq!(t.records().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_revoking_the_key_stops_the_token() {
    let t = setup().await;
    let (client, token) = connected(&t, "change").await;
    assert_eq!(mcp_list(&t, &token).await.0, StatusCode::OK);
    let id = t
        .sql_text(&format!(
            "SELECT id FROM api_keys WHERE oauth_client = '{client}'"
        ))
        .await;
    t.revoke(&id).await;
    let (status, _, out) = mcp_list(&t, &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{out}");
    assert_eq!(out["error"], "bad_key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_without_a_valid_credential_points_to_the_protected_resource_metadata() {
    let t = setup().await;
    for authorization in [None, Some("Bearer hw_wrong")] {
        let mut headers = vec![("content-type", "application/json")];
        if let Some(authorization) = authorization {
            headers.push(("authorization", authorization));
        }
        let (status, h, body) = t.raw("POST", "/mcp", &headers, "{}").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(
            h[header::WWW_AUTHENTICATE],
            format!("Bearer resource_metadata=\"{ISS}/.well-known/oauth-protected-resource\"")
        );
        let out: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(out, json!({ "error": "bad_key" }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_a_tool_that_also_names_refresh_tokens_is_registered_without_them() {
    let t = setup().await;
    let ask = async |grants: Value| {
        let body = json!({
            "client_name": "Test Tool",
            "redirect_uris": [REDIRECT],
            "grant_types": grants,
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        let json = [("content-type", "application/json")];
        let (status, _, out) = t
            .raw("POST", "/oauth/register", &json, body.to_string())
            .await;
        (status, serde_json::from_str::<Value>(&out).unwrap())
    };
    let (status, out) = ask(json!(["authorization_code", "refresh_token"])).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["grant_types"], json!(["authorization_code"]));
    for no in [
        json!(["refresh_token"]),
        json!([]),
        json!("authorization_code"),
    ] {
        let (status, out) = ask(no).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{out}");
        assert_eq!(out["error"], "invalid_client_metadata");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_posts_that_arrive_slowly_hold_nobody_elses_place() {
    let t = setup().await;
    let at = super::public::served(&t).await;
    let mut slow = Vec::new();
    for n in 1..=12 {
        let source = format!("127.0.3.{n}");
        slow.push(super::public::raw(at, &source, "/oauth/token", "", 100, "").await);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let post = super::public::raw(at, "127.0.4.1", "/oauth/token", "", 3, "a=b").await;
    assert_eq!(
        super::public::answer(post).await,
        "HTTP/1.1 400 Bad Request"
    );
}
