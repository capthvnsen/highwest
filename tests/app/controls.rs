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

// ---- Pause --------------------------------------------------------------------------------------

const HOUR_MS: i64 = 3_600_000;

impl T {
    /// Pauses a workflow, or resumes it, as an admin does.
    pub(super) async fn hold(&self, workflow: i64, on: bool, now: i64) {
        let done = self
            .db
            .call(move |c| engine::pause(c, workflow, on, ADMIN, now))
            .await
            .unwrap();
        assert!(matches!(done, engine::Switched::Yes));
    }

    async fn wakes_at(&self, now: i64) -> Option<i64> {
        self.db
            .call(move |c| engine::next_wake(c, now))
            .await
            .unwrap()
    }
}

fn tagging(nodes: Value) -> Value {
    flow(json!({ "type": "tag_added", "tag": "go" }), nodes)
}

fn tag(name: &str, next: Value) -> Value {
    json!({ "type": "add_tag", "tag": name, "next": next })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_in_a_wait_outlives_a_restart_and_starts_nobody() {
    let t = setup().await;
    let id = t
        .live_workflow(tagging(json!({
            "a": tag("one", json!("w")),
            "w": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
            "b": tag("two", Value::Null),
        })))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(t.wakes_at(T0).await, Some(T0 + HOUR_MS));
    t.hold(id, true, T0 + MIN_MS).await;
    t.hold(id, true, T0 + 2 * MIN_MS).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0 + MIN_MS).await;
    t.tag_at(bo, "go", ADMIN, T0 + 3 * MIN_MS).await;
    assert_eq!(t.drain(T0 + 2 * HOUR_MS).await, 0);
    // Nothing of it is due: HighWest may sleep.
    assert_eq!(t.wakes_at(T0 + 2 * HOUR_MS).await, None);

    let t = t.restarted(true).await;
    assert_eq!(t.drain(T0 + 3 * HOUR_MS).await, 0);
    assert_eq!(t.tags(ada).await, ["go", "one"]);
    assert_eq!(
        t.sql_text("SELECT group_concat(contact_id || ' ' || state) FROM runs")
            .await,
        format!("{ada} waiting"),
    );

    t.hold(id, false, T0 + 3 * HOUR_MS).await;
    assert_eq!(t.wakes_at(T0 + 3 * HOUR_MS).await, Some(T0 + 3 * HOUR_MS));
    t.drain(T0 + 3 * HOUR_MS).await;
    assert_eq!(t.tags(ada).await, ["go", "one", "two"]);
    // Whoever came during the pause was not kept for later.
    assert_eq!(t.tags(bo).await, ["go"]);
    let cy = t.contact_at("cy@example.com", ADMIN, T0).await;
    t.tag_at(cy, "go", ADMIN, T0 + 3 * HOUR_MS).await;
    t.drain(T0 + 3 * HOUR_MS).await;
    assert_eq!(t.tags(cy).await, ["go", "one"]);
    assert_eq!(
        t.sql_text("SELECT group_concat(action, ', ' ORDER BY id) FROM activity WHERE action LIKE '%paused%' OR action LIKE '%resumed%'")
            .await,
        "paused workflow, resumed workflow"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_between_two_steps_repeats_and_loses_none() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(
            json!({ "a": { "type": "add_note", "body": "first", "next": "b" }, "b": note("second") }),
        ))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    start(&t, id, ada, T0).await;
    let notes = "SELECT coalesce(group_concat(body, ', ' ORDER BY id), '') FROM notes";
    // One pass takes one step of a run.
    t.db.call(|c| engine::tick(c, T0)).await.unwrap();
    assert_eq!(t.sql_text(notes).await, "first");
    t.hold(id, true, T0).await;
    let t = t.restarted(true).await;
    t.drain(T0 + DAY_MS).await;
    assert_eq!(t.sql_text(notes).await, "first");
    t.hold(id, false, T0 + 3 * DAY_MS).await;
    t.drain(T0 + 3 * DAY_MS).await;
    assert_eq!(t.sql_text(notes).await, "first, second");
    assert_eq!(t.sql_text("SELECT state FROM runs").await, "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_message_holds_and_goes_once_at_resume() {
    let (t, fake) = mail_setup().await;
    let id = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let other = t.live_workflow(mailer("also", "Hey", "Hello")).await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["queued - -"]);
    t.hold(id, true, now).await;
    // Another workflow's mail goes as ever.
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    t.tag_at(bo, "also", ADMIN, now).await;
    t.drain(now).await;
    t.pass(now).await;
    t.pass(now + MIN_MS).await;
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(t.outbox().await[0], "queued - -");
    assert_eq!(t.wakes_at(now + MIN_MS).await, None, "no spinning on it");
    let _ = other;
    // Two days on, at the same time of day, it is not left for a person as a late one.
    let later = now + 2 * DAY_MS;
    t.hold(id, false, later).await;
    t.pass(later).await;
    t.pass(later + MIN_MS).await;
    assert_eq!(fake.sends().len(), 2);
    assert_eq!(t.outbox().await[0], "sent - -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overdue_message_step_carries_on_at_resume() {
    let (t, fake) = mail_setup().await;
    let mut def = mailer("go", "Hi", "Hello");
    def["start"] = json!("w");
    def["nodes"]["w"] = json!({ "type": "wait", "for": { "hours": 1 }, "next": "a" });
    let id = t.live_workflow(def).await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.hold(id, true, now).await;
    let later = now + 3 * DAY_MS;
    t.hold(id, false, later).await;
    t.drain(later).await;
    t.pass(later).await;
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(t.outbox().await, ["sent - -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_stops_people_still_stops_them_during_a_pause() {
    let t = setup().await;
    let waits = |event: Value| {
        json!({
            "w": { "type": "wait", "event": event, "limit": { "hours": 1 }, "happened": "b", "next": "c" },
            "b": tag("happened", Value::Null),
            "c": tag("gave-up", Value::Null),
        })
    };
    let mut replies = tagging(json!({
        "w": { "type": "wait", "for": { "hours": 1 }, "next": "b" }, "b": tag("chased", Value::Null) }));
    replies["start"] = json!("w");
    let chase = t.live_workflow(replies).await;
    let mut events = tagging(waits(json!({ "type": "tag_added", "tag": "paid" })));
    events["start"] = json!("w");
    let pays = t.live_workflow(events).await;
    let stopper = t
        .live_workflow(flow(
            json!({ "type": "tag_added", "tag": "enough" }),
            json!({ "a": { "type": "stop_workflow", "workflowId": chase } }),
        ))
        .await;
    let (ada, bo) = (
        t.contact_at("ada@example.com", ADMIN, T0).await,
        t.contact_at("bo@example.com", ADMIN, T0).await,
    );
    for id in [ada, bo] {
        t.tag_at(id, "go", ADMIN, T0).await;
    }
    t.drain(T0).await;
    for id in [chase, pays] {
        t.hold(id, true, T0).await;
    }
    let runs = |t: &T| {
        let sql = format!(
            "SELECT group_concat(contact_id || ' ' || state || ' ' || coalesce(end_reason, '-'), ', ' ORDER BY id)
             FROM runs WHERE workflow_id = {chase}"
        );
        let db = t.db.clone();
        async move {
            db.call(move |c| c.query_row(&sql, [], |r| r.get::<_, String>(0)))
                .await
                .unwrap()
        }
    };
    let day = T0 + DAY_MS;
    t.db.call(move |c| engine::replied(c, ada, day, day))
        .await
        .unwrap();
    assert_eq!(
        runs(&t).await,
        format!("{ada} stopped they replied, {bo} waiting -")
    );
    t.tag_at(bo, "enough", ADMIN, day).await;
    t.drain(day).await;
    assert!(!runs(&t).await.contains("waiting"), "{}", runs(&t).await);
    let _ = stopper;
    // What they waited for happened, though its limit ran out while nothing could move.
    t.tag_at(bo, "paid", ADMIN, day).await;
    t.drain(day).await;
    assert!(!t.tags(bo).await.contains(&"happened".to_owned()));
    t.hold(pays, false, day + MIN_MS).await;
    t.drain(day + MIN_MS).await;
    assert!(t.tags(bo).await.contains(&"happened".to_owned()));
    assert!(!t.tags(bo).await.contains(&"gave-up".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_missed_in_a_pause_is_not_made_up() {
    let t = setup().await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('time_zone', 'Etc/UTC')")
        .await;
    let id = t
        .live_workflow(flow(
            json!({ "type": "daily", "at": "09:00", "when": { "all": [{ "field": "email", "op": "set" }] } }),
            json!({ "a": note("Morning") }),
        ))
        .await;
    t.contact_at("ada@example.com", ADMIN, T0).await;
    let nine = |day: i64| (T0 / DAY_MS + day) * DAY_MS + 9 * HOUR_MS;
    t.hold(id, true, nine(2) - HOUR_MS).await;
    t.drain(nine(2) + MIN_MS).await;
    t.hold(id, false, nine(2) + HOUR_MS).await;
    t.drain(nine(2) + 2 * HOUR_MS).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    t.drain(nine(3)).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_during_a_pause_saves_the_contact_and_starts_nobody() {
    let t = setup().await;
    let id = t
        .live_workflow(flow(
            json!({ "type": "webhook", "email": "/email" }),
            json!({ "a": note("Hello") }),
        ))
        .await;
    let key = t.sql_text("SELECT key FROM workflow_hooks").await;
    t.hold(id, true, T0).await;
    let req = from(
        "203.0.113.9",
        Method::POST,
        &format!("/h/{key}"),
        "application/json",
        b"{\"email\":\"bo@example.com\"}",
    );
    assert_eq!(t.send(req).await.0, StatusCode::OK);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'bo@example.com'")
            .await,
        1
    );
    t.hold(id, false, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_pauses_and_the_pages_say_so() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 1 }, "next": "b" }, "b": note("Hello") })))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    start(&t, id, ada, T0).await;
    t.drain(T0).await;
    let (pause, resume) = (
        format!("/api/workflows/{id}/pause"),
        format!("/api/workflows/{id}/resume"),
    );
    for role in ["viewer", "member"] {
        for path in [&pause, &resume] {
            assert_eq!(does(&t, role, path).await.0, 403, "{role} {path}");
            let (status, _, _) = t.submit(role, path.strip_prefix("/api").unwrap(), "").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    let editor = format!("/workflows/{id}");
    let before = page(&t, "admin", &editor).await;
    assert!(before.contains(">Pause<") && !before.contains("This workflow is paused"));
    let (status, to, _) = t.submit("admin", &format!("{editor}/pause"), "").await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, &*editor));
    let held = page(&t, "admin", &editor).await;
    for said in [
        ">Resume<",
        ">Turn off<",
        "This workflow is paused",
        "Nobody starts and no messages go",
        "1 person keeps their place",
    ] {
        assert!(held.contains(said), "{said}: {held}");
    }
    assert!(!page(&t, "member", &editor).await.contains(">Resume<"));
    let list = page(&t, "member", "/workflows").await;
    assert!(list.contains("Paused"), "{list}");
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let where_ada_is = page(&t, "member", &format!("/runs/{run}")).await;
    assert!(where_ada_is.contains("paused"), "{where_ada_is}");
    let (_, view) = t
        .api_get(&format!("/api/workflows/{id}"), &t.person("viewer"))
        .await;
    assert_eq!(
        (&view["state"], &view["paused"]),
        (&json!("on"), &json!(true))
    );
    let seen = t
        .tool_ok("view_workflow", json!({ "workflowId": id }))
        .await;
    assert_eq!(seen["workflow"]["paused"], true, "{seen}");

    // Nobody starts someone by hand meanwhile, a person or an agent.
    assert!(matches!(
        start(&t, id, bo, T0).await,
        engine::HandStart::Paused
    ));
    let (status, said) = t
        .api_post(
            &format!("/api/workflows/{id}/start"),
            &t.person("member"),
            json!({ "contactId": bo }),
        )
        .await;
    assert_eq!(
        (status, &said["error"]),
        (StatusCode::CONFLICT, &json!("paused"))
    );
    for tool in ["pause_workflow", "resume_workflow"] {
        let (_, said) = t.tool(tool, "member", json!({ "workflowId": id })).await;
        assert_eq!(said["error"], "unknown_tool");
    }
    // Publishing a change leaves it paused.
    assert_eq!(
        does(&t, "admin", &format!("/api/workflows/{id}/publish"))
            .await
            .0,
        200
    );
    assert_eq!(t.drain(highwest::now_ms()).await, 0);

    assert_eq!(does(&t, "admin", &resume).await.0, 200);
    assert_eq!(does(&t, "admin", &resume).await.0, 200);
    assert!(!page(&t, "admin", &editor).await.contains("is paused"));

    // Turned off while paused, it is simply off, and on again afterwards.
    does(&t, "admin", &pause).await;
    does(&t, "admin", &format!("/api/workflows/{id}/off")).await;
    assert_eq!(does(&t, "admin", &pause).await, (409, "not_on".into()));
    does(&t, "admin", &format!("/api/workflows/{id}/on")).await;
    assert!(matches!(
        start(&t, id, bo, highwest::now_ms()).await,
        engine::HandStart::Started { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_keeps_to_the_hours_and_to_what_people_did_meanwhile() {
    let (t, fake) = mail_setup().await;
    let id = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let now = highwest::now_ms() + 1_000;
    let mut people = Vec::new();
    for name in ["ada", "out", "wrote", "gone"] {
        let who = t
            .contact_at(&format!("{name}@example.com"), ADMIN, now)
            .await;
        t.tag_at(who, "go", ADMIN, now).await;
        people.push(who);
    }
    t.drain(now).await;
    t.hold(id, true, now).await;
    let (wrote, gone) = (people[2], people[3]);
    t.db.call(move |c| {
        inbox::opt_out(c, "email", "out@example.com", "unsubscribe", now, now)?;
        engine::replied(c, wrote, now, now)?;
        db::archive_contact(c, gone, ADMIN, now)
    })
    .await
    .unwrap();
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-00:01')")
        .await;
    t.hold(id, false, now + 2 * MIN_MS).await;
    let shut =
        t.db.call(move |c| highwest::send::outside_hours(c, now + 2 * MIN_MS))
            .await
            .unwrap();
    if let Some(opens) = shut {
        while t.pass(now + 2 * MIN_MS).await > 0 {}
        assert!(fake.sends().is_empty());
        while t.pass(opens).await > 0 {}
    } else {
        while t.pass(now + 2 * MIN_MS).await > 0 {}
    }
    let to: Vec<Value> = fake
        .sends()
        .iter()
        .map(|s| s["msg"]["to"].clone())
        .collect();
    assert_eq!(to, ["ada@example.com"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_person_sends_or_the_provider_gives_back_waits_for_resume() {
    let (t, fake) = mail_setup().await;
    let id = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    fake.set(|s| s.send_status = 429);
    t.pass(now).await;
    fake.set(|s| s.send_status = 200);
    t.tag_at(bo, "go", "agent:a1:member@example.com", now).await;
    t.drain(now).await;
    assert_eq!(t.outbox().await[1], "waiting agent -");
    t.hold(id, true, now).await;
    let today = page(&t, "member", "/today").await;
    assert!(today.contains("Goes when its workflow resumes"), "{today}");
    t.db.call(move |c| {
        let waits = c.query_row("SELECT id FROM messages WHERE state = 'waiting'", [], |r| {
            r.get(0)
        })?;
        let seen = highwest::send::waiting(c, waits)?.unwrap().seen();
        highwest::send::approve(c, waits, &seen, None, ADMIN, now).map(|_| ())
    })
    .await
    .unwrap();
    let later = now + 10 * MIN_MS;
    t.drain(later).await;
    assert_eq!(t.pass(later).await, 0);
    assert!(fake.sends().is_empty());
    let held = page(&t, "admin", &format!("/workflows/{id}")).await;
    assert!(
        held.contains("2 messages are held.") && held.contains("1 person keeps their place."),
        "{held}"
    );
    t.hold(id, false, later).await;
    while t.pass(later).await > 0 {}
    assert_eq!(fake.sends().len(), 2);
}
