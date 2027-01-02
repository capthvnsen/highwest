//! A1 and A2: keys, `/api/v1`, its list of tools and repeat-safe writes. Requests here go straight at the app with a key and nothing else, the
//! way another app reaches HighWest on its owner's own server. No provider is reached.

use super::a5::{NOW, slot};
use super::import_export::every_table_dump;
use super::once::filled;
use super::tools::{World, world};
use super::*;
use axum::http::HeaderMap;
use highwest::api::{self, Made};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const EMAIL: &str = "admin@example.com";
const HOUR: i64 = 3_600_000;

fn platform_key_claims(
    jti: &str,
    use_: &str,
    role: &str,
    agent: &str,
    access: Option<&str>,
    keep: Option<&str>,
) -> Value {
    let t = now();
    let mut claims = json!({
        "iss": ISS,
        "aud": AUD,
        "sub": "bluewest",
        "use": use_,
        "kind": "platform",
        "iat": t,
        "exp": t + 60,
        "jti": jti,
        "email": EMAIL,
        "name": "Ada Lane",
        "role": role,
        "act": { "id": agent, "name": "Hermes" },
    });
    if let Some(access) = access {
        claims["access"] = json!(access);
    }
    if let Some(keep) = keep {
        claims["keep"] = json!(keep);
    }
    claims
}

async fn platform_key_post(t: &T, path: &str, claims: Value) -> (StatusCode, Value, String) {
    let token = sign(&t.key, head("bw-platform+jwt"), claims);
    let (status, _, body) = t
        .raw("POST", path, &[("x-tent-identity", token.as_str())], "")
        .await;
    (
        status,
        serde_json::from_str(&body).unwrap_or(Value::Null),
        body,
    )
}

async fn make_key_answer(t: &T, jti: &str, agent: &str) -> Value {
    let claims = platform_key_claims(jti, "make-key", "admin", agent, Some("change"), None);
    let (status, out, body) = platform_key_post(t, "/_bw/keys", claims).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    out
}

type Dump = std::collections::BTreeMap<String, Vec<Vec<String>>>;

impl T {
    /// A key as the admin makes one: the key itself and its id.
    pub(super) async fn key(&self, name: &str, writes: bool, starts: bool) -> (String, String) {
        self.key_by(EMAIL, name, writes, starts).await
    }

    pub(super) async fn key_by(
        &self,
        maker: &str,
        name: &str,
        writes: bool,
        starts: bool,
    ) -> (String, String) {
        let (owned, maker) = (name.to_owned(), maker.to_owned());
        let hashes = self.state.key_hashes.clone();
        let made = self
            .db
            .call(move |c| {
                api::make(
                    c,
                    &hashes,
                    &owned,
                    writes,
                    starts,
                    &maker,
                    None,
                    highwest::now_ms(),
                )
            })
            .await
            .unwrap();
        let Made::Yes(made) = made else {
            panic!("no key made")
        };
        let key = made.key;
        let id = self
            .sql_text("SELECT id FROM api_keys ORDER BY rowid DESC LIMIT 1")
            .await;
        (key, id)
    }

    /// One request under `/api/v1`, with exactly these headers.
    pub(super) async fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> (StatusCode, HeaderMap, String) {
        let mut r = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            r = r.header(*name, *value);
        }
        self.send(r.body(body.into()).unwrap()).await
    }

    pub(super) async fn v1(&self, key: &str, tool: &str, input: Value) -> (StatusCode, Value) {
        let bearer = format!("Bearer {key}");
        let (status, _, body) = self
            .raw(
                "POST",
                &format!("/api/v1/{tool}"),
                &[
                    ("authorization", &bearer),
                    ("content-type", "application/json"),
                ],
                input.to_string(),
            )
            .await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    /// Everything stored but the record of calls and the keys' "last used".
    pub(super) async fn records(&self) -> Dump {
        let mut dump = self.everything().await;
        dump.remove("agent_calls");
        dump.remove("api_keys");
        dump
    }

    pub(super) async fn everything(&self) -> Dump {
        self.db.call(|c| Ok(every_table_dump(c))).await.unwrap()
    }

    /// `n` calls of `tool` already made with the key at `at`.
    pub(super) async fn called(&self, id: &str, tool: &str, n: usize, at: i64) {
        self.sql(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
             INSERT INTO agent_calls (at, agent, person, tool, result) SELECT {at}, '{id}', '{EMAIL}', '{tool}', 'ok' FROM n"
        ))
        .await;
    }

    pub(super) async fn revoke(&self, id: &str) {
        let (id, hashes) = (id.to_owned(), self.state.key_hashes.clone());
        self.db
            .call(move |c| api::revoke(c, &hashes, &id, ADMIN, highwest::now_ms()))
            .await
            .unwrap();
    }

    /// Every activity line a person reads with this action, oldest first.
    pub(super) async fn lines(&self, action: &str) -> String {
        self.sql_text(&format!(
            "SELECT coalesce(group_concat(detail, ' | ' ORDER BY id), '') FROM activity WHERE action = '{action}'"
        ))
        .await
    }

    /// A refused call: the one sentence it was told, with nothing changed.
    pub(super) async fn refused(&self, key: &str, tool: &str, input: Value) -> String {
        let before = self.records().await;
        let (status, out) = self.v1(key, tool, input.clone()).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_allowed")),
            "{tool} {input}: {out}"
        );
        assert_eq!(self.records().await, before, "{tool} {input}");
        out["message"].as_str().unwrap().to_owned()
    }

    pub(super) async fn calls_by(&self, id: &str) -> i64 {
        self.sql_i64(&format!(
            "SELECT count(*) FROM agent_calls WHERE agent = '{id}'"
        ))
        .await
    }

    pub(super) async fn restarted(self, public_api: bool) -> T {
        self.db.close().await;
        let mut t = setup_parts(
            self.path.clone(),
            self.key.clone(),
            KeyTiming::default(),
            closed_endpoints(),
            Some(TEST_SECRET),
            false,
        )
        .await;
        if !public_api {
            let s = &t.state;
            t.state = Arc::new(AppState {
                db: t.db.clone(),
                statements: Statements::new(ISS.into(), AUD.into(), t.keys.url.clone()),
                origin: s.origin.clone(),
                log: false,
                restore_marker: s.restore_marker.clone(),
                wake: Arc::default(),
                seal: highwest::email::SealKey::from_secret(TEST_SECRET),
                endpoints: closed_endpoints(),
                outbox: Arc::default(),
                pending_imports: Default::default(),
                moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
                pending_texts: Default::default(),
                hooks: offline_hooks(),
                cx: offline_cx(),
                tests: Default::default(),
                stopped_at: Default::default(),
                voice: Default::default(),
                home_url: None,
                public_api: false,
                key_hashes: s.key_hashes.clone(),
                proxies: Default::default(),
                known: Default::default(),
                google: Default::default(),
            });
            t.app = app(t.state.clone());
        }
        t
    }

    /// The restore marker the platform, or whoever restores the backup, leaves; then a start.
    async fn restore(&self) {
        let marker = self.state.restore_marker.clone();
        std::fs::write(&marker, "restored").unwrap();
        self.db
            .call(move |c| engine::pause_if_restored(c, &marker, highwest::now_ms()))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_add_contact_returns_the_existing_contact_on_a_match() {
    let t = setup().await;
    let (key, _) = t.key("Writer", true, false).await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '+14155550123' WHERE id = {ada}"
    ))
    .await;
    for input in [
        json!({ "firstName": "Someone", "email": " ADA@example.com " }),
        json!({ "firstName": "Someone", "phone": "(415) 555-0123" }),
    ] {
        let before = t.sql_i64("SELECT count(*) FROM contacts").await;
        let (status, out) = t.v1(&key, "add_contact", input).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["contact"], json!({ "id": ada, "created": false }));
        assert_eq!(out["url"], format!("{ISS}/contacts/{ada}"));
        let message = out["message"].as_str().unwrap();
        assert!(message.contains("Nothing was changed: use"), "{message}");
        assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, before);
    }
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 1 WHERE id = {ada}"
    ))
    .await;
    let (_, out) = t
        .v1(&key, "add_contact", json!({ "email": "ada@example.com" }))
        .await;
    let message = out["message"].as_str().unwrap();
    assert!(message.contains("Only a person can restore"), "{message}");
}

// ---- The table in CRM 5.2: every tool, through a key of each kind --------------------------

pub(super) const READS: &[&str] = &[
    "list_contacts",
    "view_contact",
    "list_deals",
    "list_workflows",
    "view_workflow",
    "list_workflow_runs",
    "list_messages",
    "list_forms",
    "view_form",
    "list_stages",
    "list_staff",
    "list_tags",
    "list_fields",
    "view_connections",
    "view_attention",
    "list_tasks",
    "list_conversations",
    "list_booking_types",
    "list_free_times",
    "list_bookings",
    // A read, though only a key that may change things gets it, as on the screen only a member does.
    "test_workflow",
];

pub(super) fn input_for(tool: &str, w: &World, run: i64) -> Value {
    match tool {
        "list_booking_types" => json!({}),
        "list_bookings" => json!({}),
        // These need `T::diary`: its one booking type and booking are the first of each.
        "list_free_times" => json!({ "typeId": 1 }),
        "add_booking" => json!({ "typeId": 1, "contactId": w.ada, "start": slot(5, 9) }),
        "move_booking" => json!({ "bookingId": 1, "revision": 1, "start": slot(4, 11) }),
        "cancel_booking" => json!({ "bookingId": 1, "revision": 1 }),
        // The diary's second booking is a past one.
        "mark_no_show" => json!({ "bookingId": 2, "noShow": true }),
        "list_contacts" | "list_deals" | "list_workflows" | "list_forms" | "list_stages"
        | "list_staff" | "list_tags" | "list_fields" | "view_connections" | "view_attention"
        | "list_tasks" | "list_conversations" => {
            json!({})
        }
        "update_deal" => json!({ "dealId": w.deal, "patch": { "title": "Three tier cake" } }),
        "add_opt_out" => json!({ "contactId": w.ada, "channel": "email" }),
        "test_workflow" => json!({ "workflowId": w.hand, "contactId": w.ada }),
        "view_contact" | "list_messages" => json!({ "contactId": w.ada }),
        "view_workflow" | "list_workflow_runs" => json!({ "workflowId": w.hand }),
        "view_form" => json!({ "formId": w.form }),
        "add_contact" => json!({ "firstName": "Bo", "email": "bo@example.com" }),
        "update_contact" => json!({ "contactId": w.ada, "patch": { "company": "Lane Bakery" } }),
        "tag_contact" => json!({ "contactId": w.ada, "add": ["vip"] }),
        "add_note" => json!({ "contactId": w.ada, "body": "Prefers mornings." }),
        "add_task" => json!({ "contactId": w.ada, "title": "Send photos" }),
        "complete_task" => json!({ "taskId": w.task }),
        "add_deal" => json!({ "contactId": w.ada, "title": "Wedding cake", "stageId": 1 }),
        "move_deal" => json!({ "dealId": w.deal, "stageId": 2 }),
        "save_workflow_draft" => json!({ "name": "From the app", "definition":
            { "v": 1, "triggers": [], "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "x", "next": null } } } }),
        "copy_workflow" => json!({ "workflowId": w.hand }),
        "start_workflow" => json!({ "workflowId": w.hand, "contactId": w.ada }),
        "stop_workflow_run" | "retry_workflow_run" => json!({ "runId": run }),
        "draft_message" => {
            json!({ "contactId": w.ada, "channel": "email", "subject": "Hello", "body": "Your order is ready." })
        }
        other => panic!("no input for {other}"),
    }
}

/// Reads: yes for both kinds of key. Writes: never for Read only, which changes nothing; yes for
/// Read and change, except starting a workflow or trying a run again, which also needs the tick,
/// and stopping a run, which no key does: nothing puts a stopped run back.
async fn follows_the_role_table(tool: &str) {
    let (t, fake) = mail_setup().await;
    let w = world(&t).await;
    let mut run = 0;
    if tool == "stop_workflow_run" || tool == "retry_workflow_run" {
        let (wf, ada) = (w.hand, w.ada);
        t.db.call(move |c| engine::start_by_hand(c, wf, ada, ADMIN, NOW))
            .await
            .unwrap();
        run = t.sql_i64("SELECT max(id) FROM runs").await;
    }
    if tool == "retry_workflow_run" {
        t.sql(&format!(
            "INSERT INTO run_steps (run_id, node_id, state, started_at, ended_at, result, error_code)
               SELECT id, node_id, 'failed', 1, 1, 'This step could not run', 'step_error' FROM runs WHERE id = {run};
             UPDATE runs SET state = 'failed', ended_at = 1, due_at = NULL, end_reason = 'step error' WHERE id = {run}"
        ))
        .await;
    }
    t.diary(w.ada).await;
    let input = input_for(tool, &w, run);
    let (read, _) = t.key("Reader", false, false).await;
    let (change, _) = t.key("Changer", true, false).await;
    let (starter, _) = t.key("Starter", true, true).await;
    if tool == "test_workflow" {
        let before = t.records().await;
        t.refused(&read, tool, input.clone()).await;
        for key in [&change, &starter] {
            let (status, out) = t.v1(key, tool, input.clone()).await;
            assert_eq!(status, StatusCode::OK, "{out}");
            assert_eq!(out["test"]["end"], "finished", "{out}");
        }
        assert_eq!(t.records().await, before, "a test changed something");
    } else if READS.contains(&tool) {
        for key in [&read, &change] {
            let (status, out) = t.v1(key, tool, input.clone()).await;
            assert_eq!(status, StatusCode::OK, "{tool}: {out}");
            assert!(out["url"].as_str().unwrap().starts_with(ISS), "{out}");
        }
    } else if tool == "stop_workflow_run" {
        for key in [&read, &change, &starter] {
            t.refused(key, tool, input.clone()).await;
        }
    } else {
        let mut refused = vec![&read];
        let starts = matches!(tool, "start_workflow" | "retry_workflow_run");
        if starts {
            refused.push(&change);
        }
        let before = t.records().await;
        for key in refused {
            let (status, out) = t.v1(key, tool, input.clone()).await;
            assert_eq!(
                (status, out["error"].as_str()),
                (StatusCode::FORBIDDEN, Some("not_allowed")),
                "{tool}: {out}"
            );
        }
        assert_eq!(
            t.records().await,
            before,
            "{tool}: a refused key changed something"
        );
        let key = if starts { &starter } else { &change };
        let (status, out) = t.v1(key, tool, input).await;
        assert!(status.is_success(), "{tool}: {status} {out}");
        assert_ne!(t.records().await, before, "{tool} changed nothing");
    }
    assert!(fake.sends().is_empty());
}

macro_rules! role_table {
    ($($test:ident => $tool:literal,)*) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $test() {
                follows_the_role_table($tool).await;
            }
        )*
        const TESTED: &[&str] = &[$($tool),*];
    };
}

role_table! {
    a_key_list_contacts_follows_the_role_table => "list_contacts",
    a_key_view_contact_follows_the_role_table => "view_contact",
    a_key_add_contact_follows_the_role_table => "add_contact",
    a_key_update_contact_follows_the_role_table => "update_contact",
    a_key_tag_contact_follows_the_role_table => "tag_contact",
    a_key_add_note_follows_the_role_table => "add_note",
    a_key_add_task_follows_the_role_table => "add_task",
    a_key_complete_task_follows_the_role_table => "complete_task",
    a_key_list_deals_follows_the_role_table => "list_deals",
    a_key_add_deal_follows_the_role_table => "add_deal",
    a_key_move_deal_follows_the_role_table => "move_deal",
    a_key_list_workflows_follows_the_role_table => "list_workflows",
    a_key_view_workflow_follows_the_role_table => "view_workflow",
    a_key_save_workflow_draft_follows_the_role_table => "save_workflow_draft",
    a_key_copy_workflow_follows_the_role_table => "copy_workflow",
    a_key_start_workflow_follows_the_role_table => "start_workflow",
    a_key_retry_workflow_run_follows_the_role_table => "retry_workflow_run",
    a_key_list_workflow_runs_follows_the_role_table => "list_workflow_runs",
    a_key_stop_workflow_run_follows_the_role_table => "stop_workflow_run",
    a_key_draft_message_follows_the_role_table => "draft_message",
    a_key_list_messages_follows_the_role_table => "list_messages",
    a_key_list_forms_follows_the_role_table => "list_forms",
    a_key_view_form_follows_the_role_table => "view_form",
    a_key_list_stages_follows_the_role_table => "list_stages",
    a_key_list_staff_follows_the_role_table => "list_staff",
    a_key_list_tags_follows_the_role_table => "list_tags",
    a_key_list_fields_follows_the_role_table => "list_fields",
    a_key_view_connections_follows_the_role_table => "view_connections",
    a_key_view_attention_follows_the_role_table => "view_attention",
    a_key_list_tasks_follows_the_role_table => "list_tasks",
    a_key_list_conversations_follows_the_role_table => "list_conversations",
    a_key_update_deal_follows_the_role_table => "update_deal",
    a_key_add_opt_out_follows_the_role_table => "add_opt_out",
    a_key_test_workflow_follows_the_role_table => "test_workflow",
    a_key_list_booking_types_follows_the_role_table => "list_booking_types",
    a_key_list_free_times_follows_the_role_table => "list_free_times",
    a_key_list_bookings_follows_the_role_table => "list_bookings",
    a_key_add_booking_follows_the_role_table => "add_booking",
    a_key_move_booking_follows_the_role_table => "move_booking",
    a_key_cancel_booking_follows_the_role_table => "cancel_booking",
    a_key_mark_no_show_follows_the_role_table => "mark_no_show",
}

#[test]
fn every_tool_has_a_role_table_test() {
    let mut tools: Vec<&str> = highwest::tools::names().collect();
    let mut tested = TESTED.to_vec();
    tools.sort_unstable();
    tested.sort_unstable();
    assert_eq!(tools, tested);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_deletes_publishes_connects_or_sets_consent() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Everything", true, true).await;
    let before = t.records().await;
    for tool in [
        "delete_contact",
        "delete_deal",
        "delete_task",
        "delete_note",
        "archive_contact",
        "export_contacts",
        "approve_message",
        "send_message",
        "publish_workflow",
        "remove_opt_out",
        "create_key",
        "add_webhook",
        "connect_email",
    ] {
        let (status, out) = t.v1(&key, tool, json!({ "contactId": w.ada })).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("unknown_tool")),
            "{tool}"
        );
    }
    let (status, out) = t
        .v1(
            &key,
            "update_contact",
            json!({ "contactId": w.ada, "patch": { "Text-Consent": "yes" } }),
        )
        .await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_allowed"))
    );
    // The screens that do these things take a person, never a key.
    let bearer = format!("Bearer {key}");
    for (method, path) in [
        ("POST", format!("/contacts/{}/delete", w.ada)),
        ("POST", format!("/contacts/{}/archive", w.ada)),
        ("POST", format!("/workflows/{}/publish", w.hand)),
        ("POST", format!("/api/workflows/{}/publish", w.hand)),
        ("POST", "/settings/keys".to_owned()),
        ("POST", "/settings/apps".to_owned()),
        ("POST", "/settings/import-export/export".to_owned()),
        ("GET", "/contacts".to_owned()),
        ("GET", "/today".to_owned()),
        ("GET", "/api/workflows".to_owned()),
        ("GET", "/_bw/wake-at".to_owned()),
        ("POST", "/_bw/tools/list_contacts".to_owned()),
    ] {
        let (status, _, body) = t
            .raw(
                method,
                &path,
                &[
                    ("authorization", &bearer),
                    ("origin", ISS),
                    ("content-type", "application/x-www-form-urlencoded"),
                ],
                "name=Ada",
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(!body.contains("ada@example.com"), "{path}: {body}");
    }
    assert_eq!(t.records().await, before);
}

// ---- Who is asking --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_missing_or_revoked_key_gets_one_answer_and_nothing_is_written() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", true, false).await;
    let (gone, gone_id) = t.key("Old", true, false).await;
    t.revoke(&gone_id).await;
    // Another HighWest: its own database, so another business's key means nothing here.
    let other = setup().await;
    let (foreign, _) = other.key("Theirs", true, false).await;
    let mut last = key.clone();
    last.pop();
    last.push(if key.ends_with('A') { 'B' } else { 'A' });
    let b = |k: &str| format!("Bearer {k}");
    let refused: Vec<Vec<(&str, String)>> = vec![
        vec![],
        vec![("authorization", b(&gone))],
        vec![("authorization", b(&foreign))],
        vec![("authorization", b(&last))],
        vec![("authorization", b(&key[..45]))],
        vec![("authorization", b(&format!("{key}x")))],
        vec![("authorization", b(&format!("xx_{}", &key[3..])))],
        vec![("authorization", format!("Basic {key}"))],
        vec![("authorization", key.clone())],
        vec![("authorization", b("hw_"))],
        vec![("authorization", b(&key)), ("authorization", b(&key))],
        vec![("x-api-key", key.clone())],
        vec![("cookie", format!("authorization=Bearer%20{key}"))],
    ];
    let before = t.everything().await;
    let mut answers = std::collections::BTreeSet::new();
    for headers in &refused {
        for path in ["/api/v1/list_contacts", "/api/v1/nothing", "/api/v1"] {
            let mut headers: Vec<(&str, &str)> =
                headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            headers.push(("content-type", "application/json"));
            let (status, h, body) = t.raw("POST", path, &headers, "{}").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{headers:?}");
            assert_eq!(h[header::WWW_AUTHENTICATE], "Bearer");
            answers.insert(body);
        }
    }
    // Never read from the address or the body.
    for (path, body) in [
        (format!("/api/v1/list_contacts?key={key}"), "{}".to_owned()),
        (
            "/api/v1/list_contacts".to_owned(),
            json!({ "key": key, "authorization": b(&key) }).to_string(),
        ),
    ] {
        let (status, _, body) = t
            .raw("POST", &path, &[("content-type", "application/json")], body)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        answers.insert(body);
    }
    // The key is judged before anything else about the request.
    for key in [&gone, &foreign] {
        let bearer = b(key);
        let (status, _, body) = t
            .raw(
                "GET",
                "/api/v1/list_contacts",
                &[("authorization", &bearer)],
                "",
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        answers.insert(body);
    }
    assert_eq!(
        answers.into_iter().collect::<Vec<_>>(),
        [r#"{"error":"bad_key"}"#]
    );
    assert_eq!(t.everything().await, before);
    assert_eq!(t.calls_by(&id).await, 0);
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_is_never_a_key_and_a_key_is_never_a_sign_in() {
    let t = setup().await;
    let (key, id) = t.key("Reader", false, false).await;
    let person = t.person("admin");
    let agent = t.agent("a1-cookie", "member");
    let platform = t.platform("p1-cookie", "wake-at");
    let visitor = {
        let n = now();
        sign(
            &t.key,
            head("bw-visitor+jwt"),
            json!({ "iss": ISS, "aud": AUD, "kind": "visitor", "bucket": "b", "iat": n, "exp": n + 60 }),
        )
    };
    let before = t.everything().await;
    for statement in [&person, &agent, &platform, &visitor] {
        let (status, _, body) = t
            .raw(
                "POST",
                "/api/v1/add_contact",
                &[
                    ("x-tent-identity", statement),
                    ("cookie", "tent_session=anything"),
                    ("origin", ISS),
                    ("sec-fetch-site", "same-origin"),
                    ("content-type", "application/json"),
                ],
                r#"{"firstName":"Bo"}"#,
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, r#"{"error":"bad_key"}"#);
    }
    assert_eq!(t.everything().await, before);
    // With the key, what else rides along changes nothing: the key's role holds, whoever the
    // statement names, and no same-origin rule applies.
    let bearer = format!("Bearer {key}");
    for statement in [&person, &visitor] {
        let headers = [
            ("authorization", bearer.as_str()),
            ("x-tent-identity", statement.as_str()),
            ("origin", "https://elsewhere.example"),
            ("sec-fetch-site", "cross-site"),
            ("content-type", "application/json"),
        ];
        let (status, _, body) = t
            .raw(
                "POST",
                "/api/v1/add_contact",
                &headers,
                r#"{"firstName":"Bo"}"#,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, _, _) = t.raw("POST", "/api/v1/list_contacts", &headers, "{}").await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM staff").await, 0);
    assert_eq!(t.calls_by(&id).await, 4);
    // A visitor statement opens nothing else.
    for path in [
        "/today",
        "/contacts",
        "/api/workflows",
        "/settings/apps",
        "/_bw/wake-at",
        "/_bw/inbox",
        "/_bw/tools/list_contacts",
    ] {
        let (status, _, _) = t.get(path, Some(&visitor)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_site_in_a_browser_gets_no_permission_to_call() {
    let t = setup().await;
    let (key, _) = t.key("Reader", false, false).await;
    let other = ("origin", "https://elsewhere.example");
    // The preflight a browser sends before any request with an Authorization header.
    let (status, h, _) = t
        .raw(
            "OPTIONS",
            "/api/v1/list_contacts",
            &[other, ("access-control-request-headers", "authorization")],
            "",
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let none = |h: &HeaderMap| !h.keys().any(|k| k.as_str().starts_with("access-control-"));
    assert!(none(&h), "{h:?}");
    let bearer = format!("Bearer {key}");
    let (status, h, _) = t
        .raw(
            "POST",
            "/api/v1/list_contacts",
            &[
                other,
                ("authorization", &bearer),
                ("content-type", "application/json"),
            ],
            "{}",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(none(&h), "{h:?}");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_agent_cannot_take_a_keys_name() {
    let t = setup().await;
    let (_, id) = t.key("Zapier", true, false).await;
    let n = now();
    for (jti, agent, expected) in [
        ("k1", id.as_str(), StatusCode::UNAUTHORIZED),
        ("k2", "key-made-up", StatusCode::UNAUTHORIZED),
        ("k3", "monkey-1", StatusCode::OK),
    ] {
        let token = sign(
            &t.key,
            head("bw-agent+jwt"),
            json!({ "iss": ISS, "aud": AUD, "email": EMAIL, "name": "Max", "role": "member", "kind": "agent",
                    "act": { "id": agent, "name": "Claude" }, "iat": n, "exp": n + 60, "jti": jti }),
        );
        let (status, _, _) = t
            .raw(
                "POST",
                "/_bw/tools/list_contacts",
                &[
                    ("x-tent-identity", &token),
                    ("x-bw-contract", highwest::tools::CONTRACT),
                ],
                "{}",
            )
            .await;
        assert_eq!(status, expected, "{agent}");
    }
    assert_eq!(
        t.sql_text(&format!("SELECT name FROM agents WHERE id = '{id}'"))
            .await,
        "Zapier"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_path_under_the_api_reaches_anything_else() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, id) = t.key("Everything", true, true).await;
    let bearer = format!("Bearer {key}");
    let headers = [
        ("authorization", bearer.as_str()),
        ("content-type", "application/json"),
    ];
    let before = t.records().await;
    for path in [
        "/api/v1".to_owned(),
        "/api/v1/".to_owned(),
        "/api/v1/../workflows".to_owned(),
        format!("/api/v1/../contacts/{}/delete", w.ada),
        "/api/v1/..%2F..%2Fcontacts".to_owned(),
        "/api/v1/%2e%2e/workflows".to_owned(),
        "/api/v1/%ff".to_owned(),
        "/api/v1//list_contacts".to_owned(),
        "/api/v1/list_contacts/".to_owned(),
        "/api/v1/list%5Fcontacts".to_owned(),
        "/api/v1/LIST_CONTACTS".to_owned(),
        format!("/api/v1/{key}"),
    ] {
        let (status, _, body) = t.raw("POST", &path, &headers, "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"],
            "unknown_tool",
            "{path}"
        );
        // Without a key the same path is the same closed door.
        let (status, _, body) = t.raw("POST", &path, &[], "{}").await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::UNAUTHORIZED, r#"{"error":"bad_key"}"#),
            "{path}"
        );
    }
    // Spelled any other way it is not the API, and wants a sign-in like every page.
    for path in [
        "/API/v1/list_contacts",
        "/api/V1/list_contacts",
        "/api/v1%2Flist_contacts",
        "/api/v10/list_contacts",
        "//api/v1/list_contacts",
    ] {
        let (status, _, body) = t.raw("POST", path, &headers, "{}").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert!(!body.contains("bad_key"), "{path}");
    }
    assert_eq!(t.records().await, before);
    // What was put where a tool name goes is not kept.
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(DISTINCT tool) FROM agent_calls WHERE agent = '{id}'"
        ))
        .await,
        "unknown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_method_type_size_or_body_is_a_plain_json_error_that_changes_nothing() {
    let t = setup().await;
    let (key, id) = t.key("Changer", true, false).await;
    let bearer = format!("Bearer {key}");
    let auth = ("authorization", bearer.as_str());
    let json_type = ("content-type", "application/json");
    let path = "/api/v1/add_contact";
    let good = r#"{"firstName":"Bo"}"#;
    let big = format!(r#"{{"firstName":"{}"}}"#, "x".repeat(64 * 1024));
    let before = t.everything().await;
    let plain = |status: StatusCode, h: &HeaderMap, body: &str, want: StatusCode, code: &str| {
        assert_eq!(status, want, "{body}");
        assert!(
            h[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{h:?}"
        );
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["error"], code);
        assert!(v["message"].is_string() && v["url"].is_string(), "{v}");
    };
    for method in ["GET", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        let (status, h, body) = t.raw(method, path, &[auth, json_type], good).await;
        plain(
            status,
            &h,
            &body,
            StatusCode::METHOD_NOT_ALLOWED,
            "wrong_method",
        );
        assert_eq!(h[header::ALLOW], "POST");
    }
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        Some("application/jsonp"),
        Some("multipart/form-data; boundary=x"),
    ] {
        let mut headers = vec![auth];
        if let Some(c) = content_type {
            headers.push(("content-type", c));
        }
        let (status, h, body) = t.raw("POST", path, &headers, good).await;
        plain(
            status,
            &h,
            &body,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "not_json",
        );
    }
    let (status, h, body) = t.raw("POST", path, &[auth, json_type], big).await;
    plain(
        status,
        &h,
        &body,
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
    );
    // None of these reached a tool: not even a call was recorded or the key marked used.
    assert_eq!(t.everything().await, before);

    // These reach the tool, which refuses them: recorded and counted, nothing else changed.
    let records = t.records().await;
    let deep = format!("{}{}", r#"{"a":"#.repeat(5_000), "1");
    for body in [
        "{",
        "[]",
        "[{\"firstName\":\"Bo\"}]",
        "\"Bo\"",
        "firstName=Bo",
        deep.as_str(),
        r#"{"firstName":"Bo","role":"admin"}"#,
        r#"{"firstName":7}"#,
    ] {
        let (status, h, out) = t
            .raw("POST", path, &[auth, json_type], body.to_owned())
            .await;
        plain(
            status,
            &h,
            &out,
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
        );
    }
    assert_eq!(t.records().await, records);
    assert_eq!(t.calls_by(&id).await, 8);
    let (status, _, _) = t
        .raw(
            "POST",
            path,
            &[auth, ("content-type", "Application/JSON; charset=utf-8")],
            good,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_revoked_while_its_request_is_arriving_does_nothing() {
    let t = setup().await;
    let (key, id) = t.key("Changer", true, false).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router = t.app.clone();
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let body = r#"{"firstName":"Bo"}"#;
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(
        format!(
            "POST /api/v1/add_contact HTTP/1.1\r\nhost: x\r\nconnection: close\r\nauthorization: Bearer {key}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    // Time to pass the first look at the key; the body has not come yet.
    tokio::time::sleep(Duration::from_millis(500)).await;
    t.revoke(&id).await;
    conn.write_all(body.as_bytes()).await.unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

// ---- Limits ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_has_its_hour_of_reads_and_of_writes_through_a_restart() {
    let t = setup().await;
    let (key, id) = t.key("Changer", true, false).await;
    let (other, _) = t.key("Other", true, false).await;
    let at = highwest::now_ms() - 60_000;
    t.called(&id, "list_deals", 599, at).await;
    assert_eq!(t.v1(&key, "list_deals", json!({})).await.0, StatusCode::OK);
    let before = t.calls_by(&id).await;
    let bearer = format!("Bearer {key}");
    let (status, h, body) = t
        .raw(
            "POST",
            "/api/v1/list_deals",
            &[
                ("authorization", &bearer),
                ("content-type", "application/json"),
            ],
            "{}",
        )
        .await;
    let out: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    let next: jiff::Timestamp = out["nextAt"].as_str().unwrap().parse().unwrap();
    assert_eq!(next.as_millisecond(), at + HOUR);
    let retry: i64 = h[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((3_500..=3_540).contains(&retry), "{retry}");
    assert_eq!(
        t.calls_by(&id).await,
        before,
        "a call over the hour is not kept"
    );
    // Writes are counted apart, and each key apart.
    assert_eq!(
        t.v1(&key, "add_contact", json!({ "firstName": "Bo" }))
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        t.v1(&other, "list_deals", json!({})).await.0,
        StatusCode::OK
    );
    // 299 more writes, refused ones among them: the next is one too many.
    t.called(&id, "add_note", 298, at).await;
    assert_eq!(
        t.v1(&key, "add_note", json!({})).await.1["error"],
        "bad_input"
    );
    let contacts = t.sql_i64("SELECT count(*) FROM contacts").await;
    assert_eq!(
        t.v1(&key, "add_contact", json!({ "firstName": "Cy" }))
            .await
            .1["error"],
        "rate_limited"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, contacts);
    let t = t.restarted(true).await;
    for tool in ["list_deals", "add_contact", "no_such_tool"] {
        assert_eq!(
            t.v1(&key, tool, json!({ "firstName": "Cy" })).await.1["error"],
            "rate_limited",
            "{tool}"
        );
    }
    // A clock turned back does not forget; an hour later the calls no longer count. The record is
    // rewritten behind the program's back here, so each time it starts again to read it.
    t.sql(&format!(
        "UPDATE agent_calls SET at = {} WHERE agent = '{id}'",
        highwest::now_ms() + 24 * HOUR
    ))
    .await;
    let t = t.restarted(true).await;
    assert_eq!(
        t.v1(&key, "list_deals", json!({})).await.1["error"],
        "rate_limited"
    );
    t.sql(&format!(
        "UPDATE agent_calls SET at = {} WHERE agent = '{id}'",
        highwest::now_ms() - HOUR - 1
    ))
    .await;
    let t = t.restarted(true).await;
    assert_eq!(t.v1(&key, "list_deals", json!({})).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_at_once_never_pass_the_hour() {
    let t = setup().await;
    let (key, id) = t.key("Changer", true, false).await;
    t.called(&id, "add_note", 280, highwest::now_ms()).await;
    let t = Arc::new(t);
    let mut all = tokio::task::JoinSet::new();
    for i in 0..40 {
        let (t, key) = (t.clone(), key.clone());
        all.spawn(async move {
            t.v1(&key, "add_contact", json!({ "firstName": format!("P{i}") }))
                .await
                .0
        });
    }
    let done = all.join_all().await;
    assert_eq!(
        done.iter().filter(|s| **s == StatusCode::CREATED).count(),
        20
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_keys_share_one_daily_allowance_apart_from_any_persons_and_under_the_apps() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    t.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
           INSERT INTO contacts (first_name, source, created_at, updated_at) SELECT 'P' || i, 'manual', i, i FROM n",
    )
    .await;
    let (one, _) = t.key("One", true, false).await;
    let (two, _) = t.key("Two", true, false).await;
    let now = highwest::now_ms();
    let read = |agent: &str, person: &str, rows: i64| {
        format!(
            "INSERT INTO agent_calls (at, agent, person, tool, result, contact_rows) VALUES ({now}, '{agent}', '{person}', 'list_contacts', 'ok', {rows});"
        )
    };
    // People's agents have read all but ten of the app's rows: a key gets those.
    t.sql(&(read("a1", EMAIL, 1995) + &read("a9", "zoe@example.com", 2995)))
        .await;
    let (_, out) = t.v1(&one, "list_contacts", json!({ "limit": 50 })).await;
    assert_eq!(out["contacts"].as_array().unwrap().len(), 10, "{out}");
    // Keys have read 1,990 rows and drafted 49. What the maker's own agent read is not theirs.
    t.sql("DELETE FROM agent_calls").await;
    t.sql(&(read("a1", EMAIL, 1000) + &read("key-first0000", "", 1990)))
        .await;
    for _ in 0..49 {
        t.sql(&format!(
            "INSERT INTO agent_calls (at, agent, person, tool, result, drafts) VALUES ({now}, 'key-first0000', '', 'draft_message', 'ok', 1)"
        ))
        .await;
    }
    let (_, out) = t.v1(&one, "list_contacts", json!({ "limit": 50 })).await;
    assert_eq!(out["contacts"].as_array().unwrap().len(), 10, "{out}");
    // Another key, or a new one from another admin, has no allowance of its own.
    let (fresh, _) = t.key_by("zoe@example.com", "Three", true, false).await;
    for (key, tool) in [(&two, "list_contacts"), (&fresh, "view_contact")] {
        let input = if tool == "view_contact" {
            json!({ "contactId": w.ada })
        } else {
            json!({})
        };
        let (status, out) = t.v1(key, tool, input).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("limit_reached")),
            "{tool}"
        );
        assert!(out["nextAt"].is_string(), "{out}");
    }
    let draft = input_for("draft_message", &w, 0);
    assert_eq!(
        t.v1(&one, "draft_message", draft.clone()).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        t.v1(&two, "draft_message", draft).await.1["error"],
        "limit_reached"
    );
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(today.contains("Two reached today"), "{today}");
}

// ---- Nothing is sent without a person --------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatever_a_key_causes_waits_for_a_person_two_workflows_deep() {
    let (t, fake) = mail_setup().await;
    // Tag "lead" adds "hot", which emails; a moved deal emails; a start by hand emails.
    t.live_workflow(tagger("lead", "hot")).await;
    t.live_workflow(mailer("hot", "Hot", "Hello")).await;
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": 2 }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Moved", "body": "Hello", "next": null } } }))
        .await;
    let hand = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "send_email", "subject": "By hand", "body": "Hello", "next": null } } }),
        )
        .await;
    let (key, _) = t.key("Zapier", true, true).await;
    let (status, out) = t
        .v1(
            &key,
            "add_contact",
            json!({ "firstName": "Bo", "email": "bo@example.com", "tags": ["lead"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let bo = out["contact"]["id"].as_i64().unwrap();
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.v1(
        &key,
        "tag_contact",
        json!({ "contactId": ada, "add": ["lead"] }),
    )
    .await;
    let (_, out) = t
        .v1(
            &key,
            "add_deal",
            json!({ "contactId": ada, "title": "Cake", "stageId": 1 }),
        )
        .await;
    t.v1(
        &key,
        "move_deal",
        json!({ "dealId": out["deal"]["id"], "stageId": 2 }),
    )
    .await;
    let (status, out) = t
        .v1(
            &key,
            "start_workflow",
            json!({ "workflowId": hand, "contactId": bo }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["run"]["cause"], "agent");
    let (status, out) = t
        .v1(
            &key,
            "draft_message",
            json!({ "contactId": ada, "channel": "email", "subject": "Draft", "body": "Hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let now = highwest::now_ms() + 1_000;
    t.drain(now).await;
    let waiting = t.outbox().await;
    assert_eq!(waiting.len(), 5, "{waiting:?}");
    assert!(
        waiting.iter().all(|m| m.starts_with("waiting agent")),
        "{waiting:?}"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(DISTINCT cause) FROM runs")
            .await,
        "agent"
    );
    assert_eq!(t.pass(now).await, 0);
    assert!(fake.sends().is_empty());
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    for words in ["From Zapier", "Written by Zapier"] {
        assert!(today.contains(words), "{words}: {today}");
    }
    assert!(!today.contains("Zapier for "), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_a_key_wrote_is_not_mailed_unseen_by_a_persons_workflow() {
    let (t, fake) = mail_setup().await;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let (key, _) = t.key("Zapier", true, false).await;
    t.v1(
        &key,
        "update_contact",
        json!({ "contactId": ada, "patch": { "email": "someone.else@example.com" } }),
    )
    .await;
    t.tag_at(ada, "go", ADMIN, highwest::now_ms()).await;
    let now = highwest::now_ms() + 1_000;
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["waiting agent -"]);
    assert_eq!(t.pass(now).await, 0);
    assert!(fake.sends().is_empty());
}

// ---- Nothing is lost through a key -----------------------------------------------------------

/// Ada with every field filled, who has said yes to texts.
async fn full_contact(t: &T) -> i64 {
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.sql(&format!(
        "UPDATE contacts SET last_name = 'Lane', phone = '+14155550100', company = 'Bakery',
           owner_email = 'old@example.com' WHERE id = {ada}"
    ))
    .await;
    t.db.call(move |c| {
        db::set_consent(
            c,
            ada,
            true,
            "Said yes at the till",
            ADMIN,
            highwest::now_ms(),
        )
    })
    .await
    .unwrap();
    // The admin has signed in, so can own a contact.
    t.page_of_admin("/today").await;
    ada
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_key_replaces_is_kept_where_a_person_reads_it() {
    let t = setup().await;
    let ada = full_contact(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let long = "b".repeat(200);
    let patch = json!({ "firstName": "Bo", "lastName": "Ng", "email": "bo@example.com",
        "phone": "+14155550101", "company": long, "owner": EMAIL });
    let (status, out) = t
        .v1(
            &key,
            "update_contact",
            json!({ "contactId": ada, "patch": patch }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        t.lines("edited contact").await,
        format!(
            "first name: Ada → Bo | last name: Lane → Ng | email: ada@example.com → bo@example.com \
             | phone: +14155550100 → +14155550101 | company: Bakery → {long} | owner: old@example.com → {EMAIL}"
        )
    );
    assert!(
        t.lines("cleared text consent")
            .await
            .ends_with("phone changed; they had consented: Said yes at the till")
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT text_consent FROM contacts WHERE id = {ada}"
        ))
        .await,
        "none"
    );
    let page = t.page_of_admin(&format!("/contacts/{ada}")).await;
    for words in [
        "Zapier edited contact: email: ada@example.com → bo@example.com",
        "Zapier edited contact: phone: +14155550100 → +14155550101",
        "they had consented: Said yes at the till",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
    // Once: the line with the old and new address is the whole story.
    assert!(!page.contains("Zapier changed email"), "{page}");
    // Filling an empty field says it was empty.
    t.sql(&format!(
        "UPDATE contacts SET company = '' WHERE id = {ada}"
    ))
    .await;
    t.v1(
        &key,
        "update_contact",
        json!({ "contactId": ada, "patch": { "company": "Cafe" } }),
    )
    .await;
    assert!(
        t.lines("edited contact")
            .await
            .ends_with("company: (empty) → Cafe")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_cannot_empty_a_field_that_has_a_value() {
    let t = setup().await;
    let ada = full_contact(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    for field in [
        "firstName",
        "lastName",
        "email",
        "phone",
        "company",
        "owner",
    ] {
        for blank in ["", "  "] {
            let patch = json!({ field: blank });
            let message = t
                .refused(
                    &key,
                    "update_contact",
                    json!({ "contactId": ada, "patch": patch }),
                )
                .await;
            assert_eq!(
                message,
                "A key can't empty a field. A person can, on the contact's page."
            );
        }
    }
    // One emptied field refuses the whole patch.
    t.refused(
        &key,
        "update_contact",
        json!({ "contactId": ada, "patch": { "firstName": "Bo", "email": "" } }),
    )
    .await;
    // A field that was empty may be sent empty.
    t.sql(&format!(
        "UPDATE contacts SET company = '' WHERE id = {ada}"
    ))
    .await;
    let (status, out) = t
        .v1(
            &key,
            "update_contact",
            json!({ "contactId": ada, "patch": { "company": "" } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_never_writes_over_changes_that_are_not_its_own_and_not_published() {
    let t = setup().await;
    let tag = |tag: &str| json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "add_tag", "tag": tag, "next": null } } });
    let wf = t.live_workflow(tag("published")).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let (other, _) = t.key("Make", true, false).await;
    let save = |name: Option<&str>, def: Value| {
        let mut input = json!({ "workflowId": wf, "definition": def });
        if let Some(name) = name {
            input["name"] = name.into();
        }
        input
    };
    let saved = |key: &str, input: Value| {
        let (t, key) = (&t, key.to_owned());
        async move {
            let (status, out) = t.v1(&key, "save_workflow_draft", input).await;
            assert_eq!(status, StatusCode::OK, "{out}");
        }
    };
    // Nothing unpublished: the key may write, and then write over its own.
    saved(&key, save(None, tag("one"))).await;
    saved(&key, save(Some("Test"), tag("two"))).await;
    let message = t
        .refused(&other, "save_workflow_draft", save(None, tag("x")))
        .await;
    assert!(message.starts_with("Someone else's changes"), "{message}");
    let mine = tag("mine");
    t.db.call(move |c| engine::save_draft(c, wf, None, &mine, ADMIN, highwest::now_ms()))
        .await
        .unwrap();
    t.refused(&key, "save_workflow_draft", save(None, tag("x")))
        .await;
    t.db.call(move |c| engine::publish(c, wf, ADMIN, highwest::now_ms()))
        .await
        .unwrap();
    // A name is not part of what is published, so a key never changes a published one's.
    let message = t
        .refused(&key, "save_workflow_draft", save(Some("Renamed"), tag("x")))
        .await;
    assert_eq!(
        message,
        "A key can't rename a published workflow. A person can."
    );
    saved(&key, save(None, tag("three"))).await;
    // A person's workflow that was never published is all unpublished.
    let def = tag("new");
    let (draft, _) =
        t.db.call(move |c| engine::create(c, "New", &def, ADMIN, highwest::now_ms()))
            .await
            .unwrap();
    t.refused(
        &key,
        "save_workflow_draft",
        json!({ "workflowId": draft, "definition": tag("x") }),
    )
    .await;
    // One the key made itself is its own.
    let (_, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            json!({ "name": "Its own", "definition": tag("a") }),
        )
        .await;
    let (status, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            json!({ "workflowId": out["workflow"]["id"], "definition": tag("b") }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_stops_no_run_so_its_waiting_message_stays() {
    let (t, _fake) = mail_setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": null } } }),
    )
    .await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let (key, _) = t.key("Zapier", true, true).await;
    t.v1(
        &key,
        "tag_contact",
        json!({ "contactId": ada, "add": ["go"] }),
    )
    .await;
    t.drain(highwest::now_ms() + 1_000).await;
    assert_eq!(t.outbox().await, ["waiting agent -"]);
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let message = t
        .refused(&key, "stop_workflow_run", json!({ "runId": run }))
        .await;
    assert!(message.starts_with("A key can't stop a run"), "{message}");
    assert_eq!(t.outbox().await, ["waiting agent -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_reopens_no_closed_deal() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let won = t.sql_i64("SELECT id FROM stages WHERE kind = 'won'").await;
    let lost = t.sql_i64("SELECT id FROM stages WHERE kind = 'lost'").await;
    let to = |stage: i64| json!({ "dealId": w.deal, "stageId": stage });
    let closed = || t.sql_i64("SELECT coalesce(closed_at, 0) FROM deals ORDER BY id DESC LIMIT 1");
    assert_eq!(t.v1(&key, "move_deal", to(won)).await.0, StatusCode::OK);
    let when = closed().await;
    assert!(when > 0);
    let message = t.refused(&key, "move_deal", to(1)).await;
    assert_eq!(
        message,
        "A key can't reopen a won or lost opportunity. A person can, on the pipeline."
    );
    // Between closed stages the day is kept.
    assert_eq!(t.v1(&key, "move_deal", to(lost)).await.0, StatusCode::OK);
    assert_eq!(closed().await, when);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_else_a_key_takes_off_is_named_on_the_timeline() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    for (tool, input) in [
        ("tag_contact", json!({ "contactId": w.ada, "add": ["vip"] })),
        (
            "tag_contact",
            json!({ "contactId": w.ada, "remove": ["vip"] }),
        ),
        ("move_deal", json!({ "dealId": w.deal, "stageId": 2 })),
        ("complete_task", json!({ "taskId": w.task })),
    ] {
        let (status, out) = t.v1(&key, tool, input).await;
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    let page = t.page_of_admin(&format!("/contacts/{}", w.ada)).await;
    for words in [
        "Zapier removed tag: vip",
        "Zapier moved opportunity: Cake order from ",
        "Zapier finished task: Call Ada",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
}

// ---- A key belongs to the workspace ----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_key_does_is_never_put_down_to_its_maker() {
    const MAKER: &str = "maker@example.com";
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    t.db.call(|c| db::touch_staff(c, MAKER, "Mo Maker", highwest::now_ms()))
        .await
        .unwrap();
    let (key, id) = t.key_by(MAKER, "Zapier", true, true).await;
    t.diary(w.ada).await;
    for &tool in TESTED {
        // No run has failed here.
        if !matches!(tool, "stop_workflow_run" | "retry_workflow_run") {
            let mut input = input_for(tool, &w, 0);
            // Moved just before, so it is the second revision that is cancelled.
            if tool == "cancel_booking" {
                input["revision"] = 2.into();
            }
            let (status, out) = t.v1(&key, tool, input).await;
            assert!(status.is_success(), "{tool}: {out}");
        }
    }
    t.drain(NOW + 1_000).await;
    // A contact a key adds is nobody's.
    assert_eq!(
        t.sql_i64("SELECT owner_email IS NULL FROM contacts WHERE email = 'bo@example.com'")
            .await,
        1
    );
    // The maker is named by the key's own row and by the line saying they made it, nowhere else.
    for (table, rows) in t.everything().await {
        for row in rows {
            let row = row.join(" ");
            if row.contains(MAKER) && table != "staff" {
                assert!(
                    table == "api_keys" || (table == "activity" && row.contains("made a key")),
                    "{table}: {row}"
                );
            }
        }
    }
    for path in ["/today".to_owned(), format!("/contacts/{}", w.ada)] {
        let page = t.page_of_admin(&path).await;
        assert!(page.contains("Zapier"), "{path}: {page}");
        assert!(!page.contains("for Mo Maker"), "{path}: {page}");
    }
    // The list says who made it and when it was used, and any admin can revoke it.
    let apps = t.page_of_admin("/settings/apps").await;
    for words in ["Made by Mo Maker on ", "Last used "] {
        assert!(apps.contains(words), "{words}: {apps}");
    }
    assert_eq!(
        t.page_post(&format!("/settings/keys/{id}/revoke"), "admin", "")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
}

// ---- Wrong keys ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_wrong_keys_issues_no_database_job() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", false, false).await;
    let (gone, gone_id) = t.key("Gone", false, false).await;
    t.revoke(&gone_id).await;
    // The database thread is held: anything that queued a job for it would never be answered.
    let (held, holding) = tokio::sync::oneshot::channel();
    let (let_go, wait) = std::sync::mpsc::channel::<()>();
    let db = t.db.clone();
    let job = tokio::spawn(async move {
        db.call(move |_| {
            let _ = held.send(());
            let _ = wait.recv();
            Ok(())
        })
        .await
    });
    holding.await.unwrap();
    let wrong = (0..200).map(|n| format!("hw_{n:043}")).chain([gone]);
    for wrong in wrong {
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            t.v1(&wrong, "list_contacts", json!({})),
        )
        .await
        .expect("a wrong key waited for the database");
        assert_eq!(answer.0, StatusCode::UNAUTHORIZED);
    }
    let_go.send(()).unwrap();
    job.await.unwrap().unwrap();
    // Guessing locks nobody out.
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
}

// ---- Migrations ------------------------------------------------------------------------------

#[test]
fn the_migration_list_is_the_files_in_strictly_ascending_number_order() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<(u32, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|f| {
            let f = f.unwrap();
            let name = f.file_name().into_string().unwrap();
            let number = name.split('_').next().unwrap().parse().unwrap();
            (number, std::fs::read_to_string(f.path()).unwrap())
        })
        .collect();
    files.sort();
    assert!(
        files.windows(2).all(|two| two[0].0 < two[1].0),
        "two migrations share a number"
    );
    assert_eq!(
        db::MIGRATIONS,
        files.iter().map(|f| f.1.as_str()).collect::<Vec<_>>()
    );
}

// ---- After a restore -------------------------------------------------------------------------

const NOTICE: &str = "Keys were turned off because this app was restored. Make new ones.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_turns_every_key_off_and_new_ones_come_after_resume() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", true, false).await;
    let (second, _) = t.key("Make", false, false).await;
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(!today.contains(NOTICE));
    t.restore().await;
    let t = t.restarted(true).await;
    for key in [&key, &second] {
        let (status, out) = t.v1(key, "list_contacts", json!({})).await;
        assert_eq!(
            (status, out),
            (StatusCode::UNAUTHORIZED, json!({ "error": "bad_key" }))
        );
    }
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(today.contains(NOTICE), "{today}");
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!today.contains(NOTICE));
    // It is said for a week.
    let week = 7 * 24 * HOUR;
    t.sql(&format!(
        "UPDATE api_keys SET revoked_at = revoked_at - {week}"
    ))
    .await;
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(!today.contains(NOTICE), "{today}");
    t.sql(&format!(
        "UPDATE api_keys SET revoked_at = revoked_at + {week}"
    ))
    .await;
    // Until Resume the marker stays and every start would turn a new key off again.
    let (status, page) = t
        .page_post("/settings/keys", "admin", "name=New&access=read")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Keys can be made after you press Resume on the Dashboard."),
        "{page}"
    );
    assert!(!page.contains("hw_"), "{page}");
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(!apps.contains("href=\"/settings/keys/new\""), "{apps}");
    assert_eq!(
        t.page_post("/workflows/resume", "admin", "").await.0,
        StatusCode::SEE_OTHER
    );
    let (new, _) = t.key("New", false, false).await;
    // An ordinary start afterwards keeps it; the old ones stay off.
    let marker = t.state.restore_marker.clone();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, highwest::now_ms()))
        .await
        .unwrap();
    assert_eq!(
        t.v1(&new, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(!today.contains(NOTICE), "{today}");
    assert_eq!(
        t.sql_text(&format!(
            "SELECT revoked_why FROM api_keys WHERE id = '{id}'"
        ))
        .await,
        "restore"
    );
}

// ---- The screens -----------------------------------------------------------------------------

fn shown_key(page: &str) -> String {
    let rest = page.split("value=\"hw_").nth(1).expect("a key");
    format!("hw_{}", rest.split('"').next().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_makes_a_key_sees_it_once_and_revokes_it() {
    let t = setup().await;
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(apps.contains("No keys yet"), "{apps}");
    // No address before there is a key to use it with.
    assert!(
        !apps.contains("/api/v1") && !apps.contains("/mcp"),
        "{apps}"
    );
    let form = t.page_of_admin("/settings/keys/new").await;
    let body = filled(
        &form,
        "/settings/keys",
        &[
            ("name", "Zapier <b>"),
            ("access", "change"),
            ("starts", "on"),
        ],
    );
    let tok = t.person("admin");
    let (status, h, page) = t
        .post_form(
            "/settings/keys",
            &tok,
            Some(ISS),
            Some("same-origin"),
            &body,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert!(page.contains("Copy it now. HighWest won't show it again."));
    // Which address takes the key, and how it is sent, said beside them.
    assert!(
        page.contains("in the Authorization header, after the word Bearer")
            && page.contains("lets you paste an address and a key uses the MCP address"),
        "{page}"
    );
    let key = shown_key(&page);
    assert_eq!(key.len(), 46);
    // Sent again, the same form makes nothing and shows nothing.
    let (status, _, again) = t
        .post_form(
            "/settings/keys",
            &tok,
            Some(ISS),
            Some("same-origin"),
            &body,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert!(again.contains("That key is already made."), "{again}");
    assert!(!again.contains("hw_"), "{again}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 1);
    assert_eq!(
        t.sql_text("SELECT hex(hash) || ' ' || hint || ' ' || writes || starts FROM api_keys")
            .await,
        format!(
            "{} {} 11",
            {
                use sha2::Digest;
                sha2::Sha256::digest(&key)
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<String>()
            },
            &key[..6]
        )
    );
    let apps = t.page_of_admin("/settings/apps").await;
    for words in [
        &format!("value=\"{ISS}/api/v1\""),
        &format!("value=\"{ISS}/mcp\""),
        "Zapier &lt;b&gt;",
        "Read and change, can start workflows",
        "Made by Ada Lane on ",
        "Never used",
        &key[..6],
    ] {
        assert!(apps.contains(words), "{words}: {apps}");
    }
    assert!(!apps.contains(&key));
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(
        apps.contains("Last used ") && !apps.contains("Never used"),
        "{apps}"
    );
    let id = t.sql_text("SELECT id FROM api_keys").await;
    let revoke = format!("/settings/keys/{id}/revoke");
    let confirm = t.page_of_admin(&revoke).await;
    assert!(
        confirm.contains(">Revoke key</button>") && confirm.contains(">Cancel</a>"),
        "{confirm}"
    );
    // Looking at the question revokes nothing.
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.page_post(&revoke, "admin", "").await,
        (StatusCode::SEE_OTHER, "/settings/apps?revoked".to_owned())
    );
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        t.page_of_admin("/settings/apps?revoked")
            .await
            .contains("Key revoked.")
    );
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(
        apps.contains("No keys yet") && !apps.contains("Zapier"),
        "{apps}"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(actor || ' ' || action, '; ') FROM activity WHERE object LIKE 'key:%'")
            .await,
        format!("{ADMIN} made a key; {ADMIN} revoked a key")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_form_is_checked_and_ten_keys_is_the_most() {
    let t = setup().await;
    let long = "x".repeat(61);
    for (form, words) in [
        ("name=&access=read".to_owned(), "Give the key a name."),
        (
            format!("name={long}&access=read"),
            "Name the key in 60 characters or fewer.",
        ),
        ("name=A".to_owned(), "Pick what it may do."),
        ("name=A&access=admin".to_owned(), "Pick what it may do."),
        (
            "name=A&access=read&starts=on".to_owned(),
            "Pick Read and change to let a key start workflows.",
        ),
    ] {
        let (status, page) = t.page_post("/settings/keys", "admin", &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{form}");
        assert!(page.contains(words), "{form}: {page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
    for i in 0..10 {
        t.key(&format!("K{i}"), false, false).await;
    }
    let (status, page) = t
        .page_post("/settings/keys", "admin", "name=A&access=read")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("You can have 10 keys. Revoke one first."),
        "{page}"
    );
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(!apps.contains("href=\"/settings/keys/new\""));
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_from_this_site_manages_keys() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", false, false).await;
    let revoke = format!("/settings/keys/{id}/revoke");
    for role in ["viewer", "member"] {
        for path in ["/settings/keys/new", revoke.as_str()] {
            let (status, _, _) = t.get(path, Some(&t.person(role))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
        for path in ["/settings/keys", revoke.as_str()] {
            let (status, page) = t.page_post(path, role, "name=A&access=change").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
            assert!(!page.contains("hw_"));
        }
    }
    let agent = t.agent("keys-1", "member");
    let (status, _, _) = t.get("/settings/keys/new", Some(&agent)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let admin = t.person("admin");
    for path in ["/settings/keys", revoke.as_str()] {
        for (origin, site) in [
            (Some("https://other.example"), None),
            (Some(ISS), Some("same-site")),
            (None, None),
        ] {
            let (status, _, _) = t
                .post_form(path, &admin, origin, site, "name=A&access=change")
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} {origin:?}");
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 1);
    assert_eq!(
        t.v1(&key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_key_statements_are_refused_for_the_wrong_use_time_install_agent_or_access() {
    let t = setup().await;
    let time = now();
    let good = || {
        platform_key_claims(
            "pk-good",
            "make-key",
            "admin",
            "agent-1",
            Some("change"),
            None,
        )
    };
    let mut expired = good();
    expired["jti"] = json!("pk-expired");
    expired["exp"] = json!(time - 1);
    let mut wrong_aud = good();
    wrong_aud["jti"] = json!("pk-wrong-aud");
    wrong_aud["aud"] = json!("install-2");
    let cases = [
        (
            "wrong use",
            "/_bw/keys",
            platform_key_claims(
                "pk-wrong-use",
                "wake-at",
                "admin",
                "agent-1",
                Some("change"),
                None,
            ),
        ),
        ("expired", "/_bw/keys", expired),
        ("wrong aud", "/_bw/keys", wrong_aud),
        (
            "key id as agent",
            "/_bw/keys",
            platform_key_claims(
                "pk-key-agent",
                "make-key",
                "admin",
                "key-agent",
                Some("change"),
                None,
            ),
        ),
        (
            "unsafe agent characters",
            "/_bw/keys",
            platform_key_claims(
                "pk-unsafe-agent",
                "make-key",
                "admin",
                "agent/1",
                Some("change"),
                None,
            ),
        ),
        (
            "bad access",
            "/_bw/keys",
            platform_key_claims(
                "pk-bad-access",
                "make-key",
                "admin",
                "agent-1",
                Some("write"),
                None,
            ),
        ),
        (
            "no access",
            "/_bw/keys",
            platform_key_claims("pk-no-access", "make-key", "admin", "agent-1", None, None),
        ),
        (
            "wrong use on revoke",
            "/_bw/keys/revoke",
            platform_key_claims(
                "pk-revoke-wrong-use",
                "make-key",
                "admin",
                "agent-1",
                Some("change"),
                None,
            ),
        ),
    ];
    for (name, path, claims) in cases {
        let (status, out, body) = platform_key_post(&t, path, claims).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}: {body}");
        assert_eq!(out, json!({ "error": "signed_out" }), "{name}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_clickers_statement_makes_or_revokes_a_platform_key() {
    let t = setup().await;
    for role in ["viewer", "member"] {
        for (path, use_, access) in [
            ("/_bw/keys", "make-key", Some("change")),
            ("/_bw/keys/revoke", "revoke-key", None),
        ] {
            let claims = platform_key_claims(
                &format!("pk-{role}-{use_}"),
                use_,
                role,
                "agent-1",
                access,
                None,
            );
            let (status, out, body) = platform_key_post(&t, path, claims).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {use_}: {body}");
            assert_eq!(out, json!({ "error": "not_admin" }));
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_key_is_made_once_works_on_mcp_and_is_listed_as_the_clickers() {
    let t = setup().await;
    // The clicker is already known to the key list by their own signed-in pages.
    t.page_of_admin("/settings/apps").await;
    let mut claims = platform_key_claims(
        "pk-made",
        "make-key",
        "admin",
        "agent-1",
        Some("change"),
        None,
    );
    // Spaces, control characters and invisible direction marks go, as in a hand-made key name.
    claims["act"]["name"] = json!("  \u{202E}Her\u{7}mes\u{200B}  ");
    let (status, out, body) = platform_key_post(&t, "/_bw/keys", claims.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(out.as_object().unwrap().len(), 3, "{out}");
    let (id, key) = (out["id"].as_str().unwrap(), out["key"].as_str().unwrap());
    assert!(id.starts_with("key-") && key.starts_with("hw_"), "{out}");
    assert_eq!(out["mcpUrl"], json!(format!("{ISS}/mcp")));
    assert_eq!(key.len(), 46);
    let stored: (String, String, Option<String>, bool, bool) =
        t.db.call(|c| {
            c.query_row(
                "SELECT name, created_by, for_agent, writes, starts FROM api_keys",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        stored,
        (
            "Hermes (BlueWest agent)".to_owned(),
            EMAIL.to_owned(),
            Some("agent-1".to_owned()),
            true,
            false
        )
    );
    // A replay of the statement makes nothing and shows nothing.
    let (status, out, _) = platform_key_post(&t, "/_bw/keys", claims).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(out, json!({ "error": "signed_out" }));
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 1);

    let hello = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } },
    })
    .to_string();
    let bearer = format!("Bearer {key}");
    let (status, _, answer) = t
        .raw(
            "POST",
            "/mcp",
            &[
                ("authorization", bearer.as_str()),
                ("content-type", "application/json"),
            ],
            hello,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["result"]["serverInfo"]["name"], "HighWest");
    let call = json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "tools/call",
        "params": { "name": "list_contacts", "arguments": {} },
    })
    .to_string();
    let (status, _, answer) = t
        .raw(
            "POST",
            "/mcp",
            &[
                ("authorization", bearer.as_str()),
                ("content-type", "application/json"),
                ("mcp-protocol-version", "2025-11-25"),
            ],
            call,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["result"]["isError"], false, "{answer}");

    let apps = t.page_of_admin("/settings/apps").await;
    for words in [
        "Hermes (BlueWest agent)",
        "Made by Ada Lane",
        "Read and change",
        "Last used ",
        &format!("href=\"/settings/keys/{id}/revoke\""),
    ] {
        assert!(apps.contains(words), "{words}: {apps}");
    }
    assert!(!apps.contains(key), "the key itself is never listed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_key_is_full_at_ten_and_paused_after_a_restore() {
    let t = setup().await;
    for i in 0..10 {
        t.key(&format!("K{i}"), false, false).await;
    }
    let claims = platform_key_claims(
        "pk-full",
        "make-key",
        "admin",
        "agent-1",
        Some("change"),
        None,
    );
    let (status, out, body) = platform_key_post(&t, "/_bw/keys", claims).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(out, json!({ "error": "full" }));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM api_keys WHERE revoked_at IS NULL")
            .await,
        10
    );

    let t = setup().await;
    t.restore().await;
    let t = t.restarted(true).await;
    let claims = platform_key_claims(
        "pk-paused",
        "make-key",
        "admin",
        "agent-1",
        Some("change"),
        None,
    );
    let (status, out, body) = platform_key_post(&t, "/_bw/keys", claims).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(out, json!({ "error": "paused" }));
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_platform_key_reads_and_never_writes() {
    let t = setup().await;
    let claims = platform_key_claims(
        "pk-read",
        "make-key",
        "admin",
        "agent-read",
        Some("read"),
        None,
    );
    let (status, out, body) = platform_key_post(&t, "/_bw/keys", claims).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let key = out["key"].as_str().unwrap();
    assert_eq!(
        t.sql_text("SELECT writes || ' ' || starts FROM api_keys")
            .await,
        "0 0"
    );
    assert_eq!(
        t.v1(key, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.v1(key, "add_contact", json!({ "firstName": "Bo" }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoke_key_keeps_one_agent_key_and_touches_no_other_keys() {
    let t = setup().await;
    let first = make_key_answer(&t, "pk-first", "agent-1").await;
    let kept = make_key_answer(&t, "pk-kept", "agent-1").await;
    let third = make_key_answer(&t, "pk-third", "agent-1").await;
    let other = make_key_answer(&t, "pk-other", "agent-2").await;
    let (hand, hand_id) = t.key("Zapier", true, false).await;
    let kept_id = kept["id"].as_str().unwrap();
    let claims = platform_key_claims(
        "pk-revoke",
        "revoke-key",
        "admin",
        "agent-1",
        None,
        Some(kept_id),
    );
    let (status, out, body) = platform_key_post(&t, "/_bw/keys/revoke", claims).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(out, json!({ "revoked": 2 }));

    for (made, live) in [
        (&first, false),
        (&kept, true),
        (&third, false),
        (&other, true),
    ] {
        let id = made["id"].as_str().unwrap();
        let state = t
            .sql_text(&format!(
                "SELECT coalesce(for_agent, '-') || ':' || (revoked_at IS NULL) FROM api_keys WHERE id = '{id}'"
            ))
            .await;
        let agent = if id == other["id"].as_str().unwrap() {
            "agent-2"
        } else {
            "agent-1"
        };
        assert_eq!(state, format!("{agent}:{}", i64::from(live)), "{id}");
        let answer = t
            .v1(made["key"].as_str().unwrap(), "list_contacts", json!({}))
            .await
            .0;
        assert_eq!(
            answer,
            if live {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            },
            "{id}"
        );
    }
    assert_eq!(
        t.sql_text(&format!(
            "SELECT coalesce(for_agent, '-') || ':' || (revoked_at IS NULL) FROM api_keys WHERE id = '{hand_id}'"
        ))
        .await,
        "-:1"
    );
    assert_eq!(
        t.v1(&hand, "list_contacts", json!({})).await.0,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_key_calls_answer_not_found_without_the_switch() {
    let t = setup().await.restarted(false).await;
    for (path, use_, access) in [
        ("/_bw/keys", "make-key", Some("change")),
        ("/_bw/keys/revoke", "revoke-key", None),
    ] {
        let claims = platform_key_claims(
            &format!("pk-off-{use_}"),
            use_,
            "admin",
            "agent-1",
            access,
            None,
        );
        let (status, out, body) = platform_key_post(&t, path, claims).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(out, json!({ "error": "not_found" }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_switch_there_are_no_keys_and_no_api() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", true, false).await;
    let t = t.restarted(false).await;
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(
        apps.contains("Webhooks") && !apps.contains("Keys") && !apps.contains("Zapier"),
        "{apps}"
    );
    for path in [
        "/settings/keys/new".to_owned(),
        format!("/settings/keys/{id}/revoke"),
    ] {
        let (status, _, _) = t.get(&path, Some(&t.person("admin"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        t.page_post("/settings/keys", "admin", "name=A&access=read")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, out) = t
        .v1(&key, "add_contact", json!({ "firstName": "Bo" }))
        .await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found"))
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM api_keys").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_used_is_written_at_most_once_a_minute() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", false, false).await;
    let used = || t.sql_i64("SELECT coalesce(used_at, 0) FROM api_keys");
    for (ago, moves) in [(30_000, false), (61_000, true)] {
        let then = highwest::now_ms() - ago;
        t.sql(&format!(
            "UPDATE api_keys SET used_at = {then} WHERE id = '{id}'"
        ))
        .await;
        t.v1(&key, "list_deals", json!({})).await;
        assert_eq!(used().await != then, moves, "{ago}");
    }
}

// ---- A2: what a key may call ----------------------------------------------------------------

async fn listed(t: &T, key: &str) -> (StatusCode, HeaderMap, Value) {
    let bearer = format!("Bearer {key}");
    let (status, h, body) = t
        .raw("GET", "/api/v1", &[("authorization", &bearer)], "")
        .await;
    (status, h, serde_json::from_str(&body).unwrap())
}

fn names(list: &Value) -> Vec<&str> {
    list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_api_v1_lists_what_each_key_may_call_with_its_schemas() {
    let t = setup().await;
    let (read, id) = t.key("Reader", false, false).await;
    let (change, _) = t.key("Changer", true, false).await;
    let (starter, _) = t.key("Starter", true, true).await;
    let all: Vec<&str> = highwest::tools::names().collect();
    let without =
        |not: &[&str]| -> Vec<&str> { all.iter().copied().filter(|n| !not.contains(n)).collect() };
    for (key, expected) in [
        (
            &read,
            all.iter()
                .copied()
                .filter(|n| READS.contains(n) && *n != "test_workflow")
                .collect(),
        ),
        (
            &change,
            without(&["start_workflow", "retry_workflow_run", "stop_workflow_run"]),
        ),
        (&starter, without(&["stop_workflow_run"])),
    ] {
        let (status, _, list) = listed(&t, key).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["url"], format!("{ISS}/today"));
        assert_eq!(names(&list), expected);
        for tool in list["tools"].as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
            assert!(!tool["description"].as_str().unwrap().is_empty(), "{tool}");
            assert_eq!(
                tool["writes"],
                !READS.contains(&tool["name"].as_str().unwrap()),
                "{tool}"
            );
        }
    }
    // It is also how an app tests its key: a read like any other, within the hour.
    assert_eq!(
        t.sql_text(&format!(
            "SELECT tool || ' ' || result FROM agent_calls WHERE agent = '{id}'"
        ))
        .await,
        "list_tools ok"
    );
    t.called(&id, "list_deals", 599, highwest::now_ms()).await;
    let (status, h, out) = listed(&t, &read).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited"))
    );
    assert!(h.contains_key(header::RETRY_AFTER));
    t.revoke(&id).await;
    let (status, _, out) = listed(&t, &read).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(out, json!({ "error": "bad_key" }));
}

pub(super) const NOT_TAKEN: &str = "That input isn't one this tool takes.";

fn not_taken(out: &Value) -> bool {
    out["message"]
        .as_str()
        .is_some_and(|m| m.starts_with(NOT_TAKEN))
}

/// Every input a schema names is one the API takes, and no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_takes_exactly_the_inputs_each_schema_names() {
    let t = setup().await;
    let (key, _) = t.key("Everything", true, true).await;
    let (_, _, list) = listed(&t, &key).await;
    let mut asked = 0;
    for tool in list["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let (_, out) = t.v1(&key, name, json!({ "somethingElse": null })).await;
        assert!(not_taken(&out), "{name}: {out}");
        for property in tool["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
        {
            let (_, out) = t.v1(&key, name, json!({ property: null })).await;
            assert!(!not_taken(&out), "{name} {property}");
            asked += 1;
        }
    }
    assert!(asked > 30, "{asked}");
}

// ---- A2: Idempotency-Key ---------------------------------------------------------------------

impl T {
    /// A call under `Idempotency-Key: value`, its body sent byte for byte.
    pub(super) async fn repeatable(
        &self,
        key: &str,
        value: &str,
        tool: &str,
        body: &str,
    ) -> (StatusCode, Value) {
        let bearer = format!("Bearer {key}");
        let (status, _, out) = self
            .raw(
                "POST",
                &format!("/api/v1/{tool}"),
                &[
                    ("authorization", &bearer),
                    ("content-type", "application/json"),
                    ("idempotency-key", value),
                ],
                body.to_owned(),
            )
            .await;
        (status, serde_json::from_str(&out).unwrap_or(Value::Null))
    }

    async fn contacts(&self) -> i64 {
        self.sql_i64("SELECT count(*) FROM contacts").await
    }

    async fn kept(&self) -> i64 {
        self.sql_i64("SELECT count(*) FROM api_idempotency").await
    }
}

const BO: &str = r#"{"firstName":"Bo"}"#;

/// A repeated answer without the mark that says it is one, which it must carry.
pub(super) fn first_heard((status, mut out): (StatusCode, Value)) -> (StatusCode, Value) {
    let marked = out.as_object_mut().and_then(|o| o.remove("repeated"));
    assert_eq!(marked, Some(true.into()), "{out}");
    (status, out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_idempotency_key_sent_at_once_makes_one_row() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", true, false).await;
    let (other, _) = t.key("Make", true, false).await;
    let t = Arc::new(t);
    let mut all = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let (t, key) = (t.clone(), key.clone());
        all.spawn(async move { t.repeatable(&key, "order-1", "add_contact", BO).await });
    }
    let (mut done, again): (Vec<_>, Vec<_>) = all
        .join_all()
        .await
        .into_iter()
        .partition(|d| d.1["repeated"].is_null());
    assert_eq!((done.len(), again.len()), (1, 19));
    assert_eq!(done[0].0, StatusCode::CREATED, "{}", done[0].1);
    done.extend(again.into_iter().map(first_heard));
    assert!(done.iter().all(|d| *d == done[0]), "{done:?}");
    assert_eq!(t.contacts().await, 1);
    assert_eq!(t.kept().await, 1);
    // Each was a call all the same: recorded and counted in the hour.
    assert_eq!(t.calls_by(&id).await, 20);
    // The value is each key's own, and another value is another call.
    for (key, value) in [(&other, "order-1"), (&key, "order-2")] {
        let (status, out) = t.repeatable(key, value, "add_contact", BO).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_ne!(out, done[0].1);
    }
    assert_eq!(t.contacts().await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_different_call_under_a_used_idempotency_key_is_refused() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", true, false).await;
    let first = t.repeatable(&key, "a", "add_contact", BO).await;
    assert_eq!(first.0, StatusCode::CREATED);
    let before = t.records().await;
    for (tool, body) in [
        ("add_contact", r#"{"firstName":"Cy"}"#),
        ("add_contact", r#"{"firstName": "Bo"}"#),
        ("add_note", BO),
    ] {
        let (status, out) = t.repeatable(&key, "a", tool, body).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Some("idempotency_mismatch")
            ),
            "{tool} {body}"
        );
        assert!(
            out["message"].is_string() && out["url"].is_string(),
            "{out}"
        );
    }
    assert_eq!(t.records().await, before);
    assert_eq!(
        first_heard(t.repeatable(&key, "a", "add_contact", BO).await),
        first
    );
    // A refusal is an answer too: the same call hears it again, a corrected one needs a new value.
    let wrong = t
        .repeatable(&key, "b", "add_contact", r#"{"nope":1}"#)
        .await;
    assert_eq!(wrong.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        first_heard(
            t.repeatable(&key, "b", "add_contact", r#"{"nope":1}"#)
                .await
        ),
        wrong
    );
    assert_eq!(
        t.repeatable(&key, "b", "add_contact", BO).await.1["error"],
        "idempotency_mismatch"
    );
    // A read changes nothing, so the value means nothing to it.
    assert_eq!(
        t.repeatable(&key, "a", "list_contacts", "{}").await.0,
        StatusCode::OK
    );
    assert_eq!(t.contacts().await, 1);
}

/// The claim, the write and the kept answer are one transaction: whatever stops it part way, a
/// crash included, leaves none of them, and the same call made again makes one row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_cut_off_while_claiming_leaves_nothing_and_the_retry_makes_one_row() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", true, false).await;
    // Fails as the answer is kept, then as the call is recorded after it: both after the write.
    for table in ["api_idempotency", "agent_calls"] {
        t.sql(&format!(
            "CREATE TRIGGER cut BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'cut'); END"
        ))
        .await;
        let before = t.records().await;
        let (status, out) = t.repeatable(&key, "order-1", "add_contact", BO).await;
        assert_eq!(
            (status, out["error"].as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, Some("try_again")),
            "{table}"
        );
        assert_eq!(t.records().await, before, "{table}");
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM agent_calls").await,
            0,
            "{table}"
        );
        t.sql("DROP TRIGGER cut").await;
    }
    let first = t.repeatable(&key, "order-1", "add_contact", BO).await;
    assert_eq!(first.0, StatusCode::CREATED);
    // The answer lost on the way, and HighWest started again: the retry hears the same.
    let t = t.restarted(true).await;
    assert_eq!(
        first_heard(t.repeatable(&key, "order-1", "add_contact", BO).await),
        first
    );
    assert_eq!(t.contacts().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idempotency_key_lasts_a_day_and_then_its_row_is_gone() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", true, false).await;
    let first = t.repeatable(&key, "a", "add_contact", BO).await;
    t.repeatable(&key, "b", "add_contact", BO).await;
    let aged = |ms: i64| {
        format!(
            "UPDATE api_idempotency SET at = {}",
            highwest::now_ms() - ms
        )
    };
    t.sql(&aged(24 * HOUR - 60_000)).await;
    assert_eq!(
        first_heard(t.repeatable(&key, "a", "add_contact", BO).await),
        first
    );
    assert_eq!(t.contacts().await, 2);
    t.sql(&aged(24 * HOUR + 1)).await;
    let again = t.repeatable(&key, "a", "add_contact", BO).await;
    assert_ne!(again, first);
    assert_eq!(t.contacts().await, 3);
    // "b" went with the same call: nothing older than a day is kept.
    assert_eq!(t.kept().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_a_limit_turned_away_leaves_its_idempotency_key_unused() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    let (key, id) = t.key("Zapier", true, false).await;
    let draft = input_for("draft_message", &w, 0).to_string();
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
           INSERT INTO agent_calls (at, agent, person, tool, result, drafts)
           SELECT {}, 'key-first0000', '', 'draft_message', 'ok', 1 FROM n",
        highwest::now_ms()
    ))
    .await;
    let (_, out) = t.repeatable(&key, "a", "draft_message", &draft).await;
    assert_eq!(out["error"], "limit_reached", "{out}");
    assert_eq!(t.kept().await, 0);
    t.sql("DELETE FROM agent_calls").await;
    assert_eq!(
        t.repeatable(&key, "a", "draft_message", &draft).await.0,
        StatusCode::CREATED
    );
    t.called(&id, "add_note", 300, highwest::now_ms()).await;
    let (_, out) = t.repeatable(&key, "b", "add_contact", BO).await;
    assert_eq!(out["error"], "rate_limited");
    assert_eq!(t.kept().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idempotency_key_that_is_not_plain_is_refused_before_anything_happens() {
    let t = setup().await;
    let (key, id) = t.key("Zapier", true, false).await;
    let long = "x".repeat(256);
    let bearer = format!("Bearer {key}");
    let auth = ("authorization", bearer.as_str());
    let json_type = ("content-type", "application/json");
    for values in [
        vec![""],
        vec![long.as_str()],
        vec!["a\tb"],
        vec!["caf\u{e9}"],
        vec!["a", "a"],
    ] {
        let mut headers = vec![auth, json_type];
        headers.extend(values.iter().map(|v| ("idempotency-key", *v)));
        let (status, _, out) = t.raw("POST", "/api/v1/add_contact", &headers, BO).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{values:?}: {out}"
        );
        assert!(out.contains("Idempotency-Key"), "{out}");
    }
    assert_eq!((t.contacts().await, t.calls_by(&id).await), (0, 0));
    let longest = "x".repeat(255);
    assert_eq!(
        t.repeatable(&key, &longest, "add_contact", BO).await.0,
        StatusCode::CREATED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_contact_leaves_none_of_their_words_in_a_kept_answer() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let patch = json!({ "contactId": w.ada, "patch": { "company": "Lane Bakery" } }).to_string();
    let tags = json!({ "contactId": w.ada, "add": ["sourdough"] }).to_string();
    let draft = input_for("draft_message", &w, 0).to_string();
    let changed = t.repeatable(&key, "a", "update_contact", &patch).await;
    let tagged = t.repeatable(&key, "b", "tag_contact", &tags).await;
    let first = t.repeatable(&key, "c", "draft_message", &draft).await;
    assert_eq!(first.1["draft"]["untrusted"]["to"], "ada@example.com");
    // Their words are never kept, not even before the contact goes.
    let words = "SELECT count(*) FROM api_idempotency
                 WHERE answer LIKE '%untrusted%' OR answer LIKE '%Lane Bakery%'
                    OR answer LIKE '%sourdough%' OR answer LIKE '%ada@example.com%'
                    OR answer LIKE '%Your order is ready%'";
    assert_eq!((t.sql_i64(words).await, t.kept().await), (0, 3));
    // So deleting them rewrites no kept answer.
    t.sql("CREATE TRIGGER rewritten BEFORE UPDATE ON api_idempotency BEGIN SELECT RAISE(ABORT, 'rewritten'); END")
        .await;
    let ada = w.ada;
    assert!(
        t.db.call(move |c| db::delete_contact(c, ada, ADMIN, highwest::now_ms()))
            .await
            .unwrap()
    );
    assert_eq!(t.sql_i64(words).await, 0);
    // Each call is still known as done, and its ids come back.
    let (status, again) = first_heard(t.repeatable(&key, "a", "update_contact", &patch).await);
    assert_eq!(
        (status, again),
        (
            changed.0,
            json!({ "url": changed.1["url"], "contact": { "id": ada } })
        )
    );
    assert_eq!(
        t.repeatable(&key, "b", "tag_contact", &tags).await.1["contact"]["id"],
        tagged.1["contact"]["id"]
    );
    let (status, again) = first_heard(t.repeatable(&key, "c", "draft_message", &draft).await);
    assert_eq!(status, first.0);
    assert_eq!(
        again,
        json!({ "url": first.1["url"], "draft":
            { "id": first.1["draft"]["id"], "channel": "email", "state": "waiting" } })
    );
    assert_eq!(t.kept().await, 3);
}

/// What one key can make HighWest keep is bounded: whatever a write sent or answered, the row
/// kept for repeating it is small.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_kept_for_a_repeat_is_small_however_long_the_answer_was() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, true).await;
    let mut sent = 0;
    t.diary(w.ada).await;
    for tool in highwest::tools::names().filter(|n| !READS.contains(n)) {
        let mut input = input_for(tool, &w, 1);
        match tool {
            "add_note" => input["body"] = "n".repeat(10_000).into(),
            "draft_message" => input["body"] = "d".repeat(10_000).into(),
            "tag_contact" => {
                input["add"] = (0..20)
                    .map(|n| format!("{n:0>99}"))
                    .collect::<Vec<_>>()
                    .into();
            }
            _ => {}
        }
        t.repeatable(&key, tool, tool, &input.to_string()).await;
        sent += 1;
    }
    // A step name this long comes back in the problems.
    let long = "x".repeat(55_000);
    let body = json!({ "name": "Long", "definition": { "v": 1, "triggers": [], "start": "a",
        "nodes": { "a": { "type": "stop" }, long: { "type": "stop" } } } })
    .to_string();
    let (status, out) = t
        .repeatable(&key, "long", "save_workflow_draft", &body)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(out.to_string().len() > 55_000);
    let (status, again) = t
        .repeatable(&key, "long", "save_workflow_draft", &body)
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // It says it is a repeat and where the problems are: none here is not "no problems".
    assert_eq!(
        again,
        json!({ "url": out["url"], "workflow": { "id": out["workflow"]["id"] }, "repeated": true,
            "message": "This draft was already saved, so nothing was saved again. Read the workflow with view_workflow to see its problems." })
    );
    assert_eq!(t.kept().await, sent + 1);
    assert!(
        t.sql_i64("SELECT max(length(answer)) FROM api_idempotency")
            .await
            < 320
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows WHERE name = 'Long'")
            .await,
        1
    );
}

// ---- Reads for writing a workflow -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_reads_stages_staff_tags_and_what_is_connected() {
    let t = setup().await;
    let (key, _) = t.key("Reader", false, false).await;
    t.sql(
        "DELETE FROM staff;
         INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1)",
    )
    .await;
    let (_, out) = t.v1(&key, "list_stages", json!({})).await;
    assert_eq!(
        out["stages"][2],
        json!({ "id": 3, "kind": "won", "pipelineId": 1, "untrusted": { "name": "Won", "pipeline": "Sales" } }),
        "{out}"
    );
    assert_eq!(out["stages"].as_array().unwrap().len(), 4);
    let (_, out) = t.v1(&key, "list_staff", json!({})).await;
    assert_eq!(
        out["staff"],
        json!([{ "id": 1, "email": "sam@example.com", "untrusted": { "name": "Sam" } }]),
        "{out}"
    );
    let (_, out) = t.v1(&key, "view_connections", json!({})).await;
    assert_eq!(out["connected"], json!({ "email": false, "text": false }));
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 120)
           INSERT INTO contact_tags (contact_id, tag) SELECT {ada}, printf('t%03d', i) FROM n"
    ))
    .await;
    // Capped like the other lists: 50 unless asked, never more than 100, the rest by cursor.
    let (_, out) = t.v1(&key, "list_tags", json!({})).await;
    assert_eq!(out["untrusted"]["tags"].as_array().unwrap().len(), 50);
    assert_eq!(out["next"], 50);
    let (_, out) = t
        .v1(&key, "list_tags", json!({ "limit": 100, "cursor": 100 }))
        .await;
    assert_eq!(out["untrusted"]["tags"][0], "t101");
    assert_eq!(out["untrusted"]["tags"].as_array().unwrap().len(), 20);
    assert_eq!(out["next"], Value::Null);
    for tool in ["list_stages", "list_staff", "list_tags", "list_fields"] {
        let (_, out) = t.v1(&key, tool, json!({ "limit": 101 })).await;
        assert_eq!(out["error"], "bad_input", "{tool}");
    }
    let (t, _fake) = mail_setup().await;
    let (key, _) = t.key("Reader", false, false).await;
    let (_, out) = t.v1(&key, "view_connections", json!({})).await;
    assert_eq!(out["connected"], json!({ "email": true, "text": false }));
}

/// The relay has every tool a key has; only these two inputs are a key's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_does_not_take_a_keys_workflow_settings() {
    let t = setup().await;
    for setting in ["reentry", "stopOnReply"] {
        let mut input = json!({ "name": "Relayed", "definition": { "v": 1 } });
        input[setting] = true.into();
        let (_, out) = t.tool("save_workflow_draft", "member", input).await;
        assert!(not_taken(&out), "{out}");
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows WHERE name = 'Relayed'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_renames_and_sets_only_a_workflow_that_was_never_published() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", true, false).await;
    let (other, _) = t.key("Make", true, false).await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_tag", "tag": "x", "next": null } } });
    let save = |id: &Value, more: Value| {
        let mut input = json!({ "definition": def });
        if !id.is_null() {
            input["workflowId"] = id.clone();
        }
        for (k, v) in more.as_object().unwrap() {
            input[k] = v.clone();
        }
        input
    };
    let (status, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            save(
                &Value::Null,
                json!({ "name": "First", "reentry": true, "stopOnReply": false }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let id = out["workflow"]["id"].clone();
    let view = json!({ "workflowId": id });
    let (_, out) = t.v1(&key, "view_workflow", view.clone()).await;
    assert_eq!(
        out["workflow"]["settings"],
        json!({ "reentry": true, "stopOnReply": false })
    );
    let (status, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            save(&id, json!({ "name": "Second", "reentry": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (_, out) = t.v1(&key, "view_workflow", view.clone()).await;
    assert_eq!(out["workflow"]["untrusted"]["name"], "Second");
    assert_eq!(
        out["workflow"]["settings"],
        json!({ "reentry": false, "stopOnReply": false })
    );
    let (_, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            save(&id, json!({ "reentry": "yes" })),
        )
        .await;
    assert_eq!(out["error"], "bad_input", "{out}");
    // Another key's draft stays its own.
    let message = t
        .refused(
            &other,
            "save_workflow_draft",
            save(&id, json!({ "reentry": true })),
        )
        .await;
    assert!(message.starts_with("Someone else's changes"), "{message}");
    // A person sets one: the draft is still the key's to write, the settings no longer.
    let flow = id.as_i64().unwrap();
    t.db.call(move |c| engine::set_switch(c, flow, "stopOnReply", true, ADMIN, highwest::now_ms()))
        .await
        .unwrap();
    let message = t
        .refused(
            &key,
            "save_workflow_draft",
            save(&id, json!({ "stopOnReply": false })),
        )
        .await;
    assert_eq!(
        message,
        "Someone else changed this workflow. A person can change its settings."
    );
    let (status, _) = t
        .v1(&key, "save_workflow_draft", save(&id, json!({})))
        .await;
    assert_eq!(status, StatusCode::OK);
    // Published, the name and settings are a person's, even on the key's own workflow.
    t.db.call(move |c| engine::publish(c, flow, ADMIN, highwest::now_ms()))
        .await
        .unwrap();
    let message = t
        .refused(
            &key,
            "save_workflow_draft",
            save(&id, json!({ "name": "Third" })),
        )
        .await;
    assert_eq!(
        message,
        "A key can't rename a published workflow. A person can."
    );
    for setting in [json!({ "reentry": true }), json!({ "stopOnReply": false })] {
        let message = t
            .refused(&key, "save_workflow_draft", save(&id, setting))
            .await;
        assert_eq!(
            message,
            "A key can't change a published workflow's settings. A person can."
        );
    }
    let (status, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            save(&id, json!({ "name": "Second" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_cannot_rename_a_never_published_workflow_a_person_renamed() {
    let t = setup().await;
    let (key, _) = t.key("Zapier", true, false).await;
    let def = json!({ "v": 1, "triggers": [], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let (_, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            json!({ "name": "Mine", "definition": def }),
        )
        .await;
    let id = out["workflow"]["id"].as_i64().unwrap();
    let theirs = def.clone();
    // What the screen's name box does: the draft as it was, under the new name.
    t.db.call(move |c| {
        engine::save_draft(c, id, Some("Theirs"), &theirs, ADMIN, highwest::now_ms())
    })
    .await
    .unwrap();
    t.refused(
        &key,
        "save_workflow_draft",
        json!({ "workflowId": id, "name": "Mine", "definition": def }),
    )
    .await;
    assert_eq!(
        t.sql_text(&format!("SELECT name FROM workflows WHERE id = {id}"))
            .await,
        "Theirs"
    );
}

/// Serves the keys screens for screenshots on 0.0.0.0:48490 for `SCREENS_SECS` seconds, signed
/// in as the admin. Not a check: run it on purpose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_a1() {
    use tower::ServiceExt;
    let t = setup().await;
    let app = t.app.clone();
    let signer = t.key.clone();
    let proxy = axum::Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer) = (app.clone(), signer.clone());
        async move {
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("admin"));
            let h = req.headers_mut();
            h.insert("x-tent-identity", tok.parse().unwrap());
            h.insert(header::ORIGIN, ISS.parse().unwrap());
            h.insert("sec-fetch-site", "same-origin".parse().unwrap());
            app.oneshot(req).await.unwrap()
        }
    });
    let l = tokio::net::TcpListener::bind("0.0.0.0:48490")
        .await
        .unwrap();
    let secs = std::env::var("SCREENS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    tokio::select! {
        _ = async { axum::serve(l, proxy).await.unwrap() } => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

// ---- Agent activity ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_activity_lists_a_keys_writes_and_drafts_with_their_state_and_filters_by_key() {
    let (t, _fake) = mail_setup().await;
    let w = world(&t).await;
    let (key, id) = t.key("Zapier <b>", true, false).await;
    let (other, other_id) = t.key("Sheets", true, false).await;
    let hostile = "<script>alert(1)</script>";
    let (status, out) = t
        .v1(
            &key,
            "update_contact",
            json!({ "contactId": w.ada, "patch": { "company": hostile } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mut drafts = vec![];
    for n in 1..=3 {
        let (status, out) = t
            .v1(
                &key,
                "draft_message",
                json!({ "contactId": w.ada, "channel": "email", "subject": format!("S{n}"), "body": "Hi" }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{out}");
        drafts.push(out["draft"]["id"].as_i64().unwrap());
    }
    let (status, out) = t
        .v1(
            &other,
            "update_deal",
            json!({ "dealId": w.deal, "patch": { "title": "Tiered" } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let seen = t.seen(drafts[0]).await;
    let (status, _) = t
        .page_post(
            &format!("/messages/{}/discard", drafts[0]),
            "admin",
            &format!("seen={seen}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.sql(&format!(
        "UPDATE messages SET state = 'sent', approved_by = '{ADMIN}', sent_at = {} WHERE id = {}",
        highwest::now_ms(),
        drafts[1]
    ))
    .await;
    let page = t.page_of_admin("/settings/agents").await;
    for words in [
        "Zapier &lt;b&gt; drafted an email",
        "Waiting for a person on the Dashboard",
        "Discarded by",
        "Sent on",
        ", approved by",
        "key made by",
        "edited opportunity",
        "Undo",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
    assert!(!page.contains(hostile) && page.contains("&lt;script&gt;alert(1)"));
    // The newest line is first.
    assert!(page.find("edited opportunity").unwrap() < page.find("edited contact").unwrap());
    let mine = t.page_of_admin(&format!("/settings/agents?by={id}")).await;
    assert!(mine.contains("drafted an email") && !mine.contains("edited opportunity"));
    let theirs = t
        .page_of_admin(&format!("/settings/agents?by={other_id}"))
        .await;
    assert!(theirs.contains("edited opportunity") && !theirs.contains("drafted an email"));
    // Fifty to a page, the rest behind "Older".
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO activity (at, actor, action, object, detail) SELECT i, 'agent:{id}:', 'added note', 'contact:{}', '' FROM n",
        w.ada
    ))
    .await;
    let first = t.page_of_admin(&format!("/settings/agents?by={id}")).await;
    assert_eq!(first.matches("class=\"row inbox-row\"").count(), 50);
    let next = first
        .split("class=\"pager\"><a class=\"btn\" href=\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap()
        .replace("&amp;", "&");
    let second = t.page_of_admin(&next).await;
    assert!(second.contains("added note") && !second.contains("class=\"pager\""));
    // Only an admin, from this site, reads it.
    for role in ["viewer", "member"] {
        let (status, _, _) = t.get("/settings/agents", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_puts_back_an_agents_field_only_while_it_holds_the_agents_value() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let edit = |patch: Value| json!({ "contactId": w.ada, "patch": patch });
    t.v1(
        &key,
        "update_contact",
        edit(json!({ "company": "Cafe", "lastName": "Ng" })),
    )
    .await;
    t.v1(
        &key,
        "update_deal",
        json!({ "dealId": w.deal, "patch": { "title": "Tiered", "value": 150.5 } }),
    )
    .await;
    let line = |action: &'static str, field: &'static str| {
        format!(
            "SELECT id FROM activity WHERE action = '{action}' AND detail LIKE '{field}:%' ORDER BY id DESC LIMIT 1"
        )
    };
    let ada = w.ada;
    let field = |col: &'static str| format!("SELECT {col} FROM contacts WHERE id = {ada}");
    let undo = |id: i64| format!("id={id}");
    // A field changed since stays as it is.
    let company = t.sql_i64(&line("edited contact", "company")).await;
    t.sql(&format!(
        "UPDATE contacts SET company = 'Bistro' WHERE id = {ada}"
    ))
    .await;
    let (status, to) = t
        .page_post("/settings/agents/undo", "admin", &undo(company))
        .await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/agents?said=changed")
    );
    assert_eq!(t.sql_text(&field("company")).await, "Bistro");
    let page = t.page_of_admin("/settings/agents").await;
    assert!(page.contains("Changed since"), "{page}");
    // One that still holds the agent's value is put back, as the person who pressed it.
    let last = t.sql_i64(&line("edited contact", "last name")).await;
    let (_, to) = t
        .page_post("/settings/agents/undo", "admin", &undo(last))
        .await;
    assert_eq!(to, "/settings/agents?said=undone");
    assert_eq!(t.sql_text(&field("last_name")).await, "");
    assert_eq!(
        t.sql_text("SELECT actor || ' ' || detail FROM activity WHERE action = 'edited contact' ORDER BY id DESC LIMIT 1")
            .await,
        format!("{ADMIN} last name")
    );
    // Pressed again, it is changed since.
    let (_, to) = t
        .page_post("/settings/agents/undo", "admin", &undo(last))
        .await;
    assert_eq!(to, "/settings/agents?said=changed");
    // A deal's title and value.
    for what in ["title", "value"] {
        let id = t.sql_i64(&line("edited deal", what)).await;
        let (_, to) = t
            .page_post("/settings/agents/undo", "admin", &undo(id))
            .await;
        assert_eq!(to, "/settings/agents?said=undone", "{what}");
    }
    assert_eq!(
        t.sql_text(&format!(
            "SELECT title || ' ' || value_cents || ' ' || currency FROM deals WHERE id = {}",
            w.deal
        ))
        .await,
        "Cake order 12000 USD"
    );
    // Not an edit, not an agent's, not there.
    t.sql("INSERT INTO activity (at, actor, action, object, detail) VALUES (1, 'person:admin@example.com', 'edited contact', 'contact:1', 'company: A → B')")
        .await;
    let person = t.sql_i64("SELECT max(id) FROM activity").await;
    let note = t
        .sql_i64(
            "SELECT id FROM activity WHERE actor LIKE 'agent:%' AND action = 'edited deal' LIMIT 1",
        )
        .await;
    t.sql(&format!(
        "UPDATE activity SET action = 'added note' WHERE id = {note}"
    ))
    .await;
    for id in [person, note, 99_999] {
        let (_, to) = t
            .page_post("/settings/agents/undo", "admin", &undo(id))
            .await;
        assert_eq!(to, "/settings/agents?said=cannot", "{id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_for_an_admin_from_this_site_and_leaves_an_unseen_address_unseen() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Zapier", true, false).await;
    t.v1(
        &key,
        "update_contact",
        json!({ "contactId": w.ada, "patch": { "email": "new@example.com", "company": "Cafe" } }),
    )
    .await;
    let company = t
        .sql_i64("SELECT id FROM activity WHERE detail LIKE 'company:%'")
        .await;
    let form = format!("id={company}");
    for role in ["viewer", "member"] {
        let (status, _) = t.page_post("/settings/agents/undo", role, &form).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    }
    let admin = t.person("admin");
    for (origin, site) in [
        (Some("https://other.example"), None),
        (Some(ISS), Some("same-site")),
        (None, None),
    ] {
        let (status, _, _) = t
            .post_form("/settings/agents/undo", &admin, origin, site, &form)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin:?}");
    }
    let held = format!("SELECT company FROM contacts WHERE id = {}", w.ada);
    assert_eq!(t.sql_text(&held).await, "Cafe");
    t.page_post("/settings/agents/undo", "admin", &form).await;
    assert_eq!(t.sql_text(&held).await, "");
    // Putting a company back is not a look at the address the key wrote.
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT email_from_agent FROM contacts WHERE id = {}",
            w.ada
        ))
        .await,
        1
    );
}
