//! What a person does to a whole workflow: copies it, deletes it, pauses it.

use super::public::from;
use super::*;
use axum::http::Method;

const HAND: &str = "started_by_hand";

fn flow(kind: Value, nodes: Value) -> Value {
    json!({ "v": 2, "triggers": [kind], "start": "a", "nodes": nodes })
}

fn by_hand(nodes: Value) -> Value {
    flow(json!({ "type": HAND }), nodes)
}

fn note(body: &str) -> Value {
    json!({ "type": "add_note", "body": body })
}

async fn page(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

/// The API as `role`: the status, and the error code if it refused.
async fn does(t: &T, role: &str, path: &str) -> (u16, String) {
    let (status, body) = t.api_post(path, &t.person(role), json!({})).await;
    (
        status.as_u16(),
        body["error"].as_str().unwrap_or("").to_owned(),
    )
}

async fn start(t: &T, workflow: i64, contact: i64, now: i64) -> engine::HandStart {
    t.db.call(move |c| engine::start_by_hand(c, workflow, contact, ADMIN, now))
        .await
        .unwrap()
}

// ---- Copy ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_is_off_and_has_its_own_name_and_address() {
    let t = setup().await;
    let id = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": HAND },
            { "type": "webhook", "email": "/email" }], "start": "a",
            "nodes": { "a": note("Hello") } }))
        .await;
    let (status, _) = t
        .api_post(
            &format!("/api/workflows/{id}/settings"),
            &t.person("admin"),
            json!({ "stopOnReply": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    start(&t, id, ada, T0).await;
    let path = format!("/workflows/{id}?panel=settings");
    t.creates_once(
        &path,
        &format!("/workflows/{id}/copy"),
        &[],
        "SELECT count(*) FROM workflows",
    )
    .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(name || ' ' || state || ' ' || (live_version_id IS NULL) || ' '
               || (draft = (SELECT draft FROM workflows WHERE id = {id})) || ' '
               || (SELECT count(*) FROM runs r WHERE r.workflow_id = w.id) || ' '
               || json_extract(settings, '$.stopOnReply'), '|')
             FROM (SELECT * FROM workflows WHERE id > {id} ORDER BY id) w"
        ))
        .await,
        "Test (copy) off 1 1 0 0|Test (copy 2) off 1 1 0 0"
    );
    assert_eq!(
        t.sql_i64("SELECT count(DISTINCT key) FROM workflow_hooks")
            .await,
        3
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_does_not_take_a_secret_header() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({ "a": note("Hello") })))
        .await;
    let step = |headers: Value| {
        json!({ "type": "web_request", "method": "POST", "url": "https://hooks.example.com/x",
        "headers": headers })
    };
    let def = by_hand(json!({ "a": step(json!([{ "name": "Authorization", "secret": 7 }])) }));
    t.sql(&format!(
        "UPDATE workflows SET draft = '{def}' WHERE id = {id}"
    ))
    .await;
    let copy = format!("/api/workflows/{id}/copy");
    // Only an admin adds a web request to a workflow, so only an admin copies one.
    assert_eq!(does(&t, "member", &copy).await, (403, "not_allowed".into()));
    assert_eq!(does(&t, "admin", &copy).await.0, 201);
    let copied = t
        .sql_text("SELECT draft FROM workflows ORDER BY id DESC LIMIT 1")
        .await;
    assert!(copied.contains("Authorization"), "{copied}");
    assert!(!copied.contains("secret"), "{copied}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_may_copy_and_delete() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({ "a": note("Hello") })))
        .await;
    let (copy, delete) = (
        format!("/api/workflows/{id}/copy"),
        format!("/api/workflows/{id}/delete"),
    );
    assert_eq!(does(&t, "viewer", &copy).await.0, 403);
    assert_eq!(does(&t, "member", &copy).await.0, 201);
    for role in ["viewer", "member"] {
        assert_eq!(does(&t, role, &delete).await.0, 403, "{role}");
        let (status, _, _) = t.submit(role, &format!("/workflows/{id}/delete"), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    }
    let (status, _, _) = t
        .submit("viewer", &format!("/workflows/{id}/copy"), "")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(does(&t, "admin", "/api/workflows/999/copy").await.0, 404);
    assert_eq!(does(&t, "admin", "/api/workflows/999/delete").await.0, 404);
    // An agent copies: the copy is only a draft. It has no tool that deletes.
    let made = t
        .tool_ok("copy_workflow", json!({ "workflowId": id }))
        .await;
    let new = made["workflow"]["id"].as_i64().unwrap();
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state || ' ' || (live_version_id IS NULL) FROM workflows WHERE id = {new}"
        ))
        .await,
        "off 1"
    );
    // Sent again in a moment, it is the same call.
    let again = t
        .tool_ok("copy_workflow", json!({ "workflowId": id }))
        .await;
    assert_eq!(again["workflow"]["id"], new);
    let (status, _) = t
        .tool("copy_workflow", "viewer", json!({ "workflowId": id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, said) = t
        .tool("delete_workflow", "member", json!({ "workflowId": id }))
        .await;
    assert_eq!(said["error"], "unknown_tool");
}

// ---- Delete -------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_workflow_is_gone_but_its_history_is_not() {
    let t = setup().await;
    let id = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": HAND },
            { "type": "webhook", "email": "/email" }], "start": "a",
            "nodes": { "a": note("Hello from the past") } }))
        .await;
    let key = t.sql_text("SELECT key FROM workflow_hooks").await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    start(&t, id, ada, T0).await;
    t.drain(T0).await;
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let post = || {
        from(
            "203.0.113.9",
            Method::POST,
            &format!("/h/{key}"),
            "application/json",
            b"{\"email\":\"bo@example.com\"}",
        )
    };
    assert_eq!(t.send(post()).await.0, StatusCode::OK);

    // On, it stays.
    let delete = format!("/workflows/{id}/delete");
    let settings = page(&t, "admin", &format!("/workflows/{id}?panel=settings")).await;
    assert!(settings.contains("Turn it off to delete it."), "{settings}");
    let (status, _, said) = t.submit("admin", &delete, "").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        said.contains("Turn the workflow off before deleting it."),
        "{said}"
    );
    assert_eq!(
        does(&t, "admin", &format!("/api/workflows/{id}/off"))
            .await
            .0,
        200
    );

    let asked = page(&t, "admin", &format!("/workflows/{id}?panel=delete")).await;
    assert!(
        asked.contains("Delete this workflow?") && asked.contains("Yes, delete"),
        "{asked}"
    );
    let (status, to, _) = t.submit("admin", &delete, "").await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, "/workflows"));

    let list = page(&t, "admin", "/workflows").await;
    assert!(!list.contains(&format!("/workflows/{id}\"")), "{list}");
    for path in [
        format!("/workflows/{id}"),
        format!("/workflows/{id}/runs"),
        format!("/api/workflows/{id}"),
    ] {
        let (status, _, _) = t.get(&path, Some(&t.person("admin"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    for act in ["publish", "on", "copy", "delete", "start"] {
        let (status, said) = t
            .api_post(
                &format!("/api/workflows/{id}/{act}"),
                &t.person("admin"),
                json!({ "contactId": ada }),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{act} {said}");
    }
    assert_eq!(t.send(post()).await.0, StatusCode::NOT_FOUND);

    // What it did still shows, under its name.
    let old = page(&t, "admin", &format!("/runs/{run}")).await;
    assert!(
        old.contains("Test (deleted)") && old.contains("Hello from the past"),
        "{old}"
    );
    assert!(!old.contains(&format!("\"/workflows/{id}")), "{old}");
    let contact = page(&t, "admin", &format!("/contacts/{ada}")).await;
    assert!(contact.contains("Hello from the past"), "{contact}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_another_one_stops_is_not_deleted() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({ "a": note("Hello") })))
        .await;
    let other = t
        .live_workflow(by_hand(
            json!({ "a": { "type": "stop_workflow", "workflowId": id } }),
        ))
        .await;
    t.sql(&format!(
        "UPDATE workflows SET state = 'off' WHERE id = {id};
         UPDATE workflows SET name = 'Goodbye' WHERE id = {other}"
    ))
    .await;
    let delete = format!("/api/workflows/{id}/delete");
    assert_eq!(does(&t, "admin", &delete).await, (409, "in_use".into()));
    // Out of the draft, but people still get the published one.
    let draft = by_hand(json!({ "a": note("Bye") }));
    t.sql(&format!(
        "UPDATE workflows SET draft = '{draft}' WHERE id = {other}"
    ))
    .await;
    let (status, _, said) = t
        .submit("admin", &format!("/workflows/{id}/delete"), "")
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        said.contains("“Goodbye” has a step that stops this workflow."),
        "{said}"
    );
    assert_eq!(
        does(&t, "admin", &format!("/api/workflows/{other}/publish"))
            .await
            .0,
        200
    );
    assert_eq!(does(&t, "admin", &delete).await.0, 200);
}
