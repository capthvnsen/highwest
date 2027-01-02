//! Pipeline stages, and what the largest rebuild still needed (issue #59).

use super::canvas::{add, browser_fields, post, save_step, save_trigger, store_draft};
use super::fields::some_fields;
use super::rebuild::{arrive, draft, made, problem, steps};
use super::*;
use highwest::flowhook;

const STAGES: &str = "/settings/stages";

/// Every stage in order, as "name:kind".
async fn board(t: &T) -> String {
    t.sql_text("SELECT group_concat(name || ':' || kind, ' ' ORDER BY position, id) FROM stages")
        .await
}

/// Every deal, as "title in stage".
async fn deals(t: &T) -> String {
    t.sql_text(
        "SELECT coalesce(group_concat(d.title || ' in ' || s.name, '; ' ORDER BY d.id), '')
         FROM deals d JOIN stages s ON s.id = d.stage_id",
    )
    .await
}

async fn stage_id(t: &T, name: &str) -> i64 {
    t.sql_i64(&format!("SELECT id FROM stages WHERE name = '{name}'"))
        .await
}

async fn deal(t: &T, contact: i64, title: &str, stage: i64, at: i64) -> i64 {
    let n = db::NewDeal {
        contact_id: contact,
        title: title.into(),
        value_cents: 1200,
        currency: "USD".into(),
        stage_id: stage,
        owner_email: None,
    };
    t.db.call(move |c| match db::add_deal(c, &n, ADMIN, at)? {
        db::DealWrite::Yes(id) => Ok(id),
        _ => panic!("the deal was refused"),
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_adds_renames_and_reorders_stages() {
    let t = setup().await;
    let before = stage_ids(&t).await;
    assert_eq!(board(&t).await, "New:open Talking:open Won:won Lost:lost");
    let (status, to) = t.page_post(STAGES, "admin", "name=Meeting+booked").await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, STAGES));
    assert_eq!(
        board(&t).await,
        "New:open Talking:open Meeting booked:open Won:won Lost:lost"
    );
    let new = stage_id(&t, "Meeting booked").await;
    let (won, lost) = (stage_id(&t, "Won").await, stage_id(&t, "Lost").await);
    let up = format!("{STAGES}/{new}/move");
    for want in [
        "New:open Meeting booked:open Talking:open Won:won Lost:lost",
        "Meeting booked:open New:open Talking:open Won:won Lost:lost",
        "Meeting booked:open New:open Talking:open Won:won Lost:lost",
    ] {
        assert_eq!(
            t.page_post(&up, "admin", "to=up").await.0,
            StatusCode::SEE_OTHER
        );
        assert_eq!(board(&t).await, want);
    }
    // Won and Lost stay last, whatever is asked.
    t.page_post(&format!("{STAGES}/{won}/move"), "admin", "to=up")
        .await;
    for _ in 0..4 {
        t.page_post(&up, "admin", "to=down").await;
    }
    assert_eq!(
        board(&t).await,
        "New:open Talking:open Meeting booked:open Won:won Lost:lost"
    );
    // They can be renamed, and keep their kind and number.
    t.page_post(&format!("{STAGES}/{won}"), "admin", "name=Signed")
        .await;
    assert!(board(&t).await.ends_with("Signed:won Lost:lost"));
    for (id, name) in &before {
        let now = t
            .sql_i64(&format!("SELECT count(*) FROM stages WHERE id = {id}"))
            .await;
        assert_eq!(now, 1, "{name} keeps its id");
    }
    // An empty pipeline draws no columns, so give the board something to stand them around.
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
         SELECT {ada}, 'Site', 0, 'USD', min(id), 1, 1, 1 FROM stages"
    ))
    .await;
    let page = t.page_of_admin("/pipeline").await;
    t.sql("DELETE FROM deals").await;
    assert!(
        page.contains("Meeting booked") && page.contains("Signed") && page.contains(STAGES),
        "{page}"
    );
    // A blank name, a name in use, and more than there is room for are refused in words.
    for (form, want) in [
        ("name=", "Name the stage."),
        ("name=talking", "There is already a stage with that name."),
    ] {
        let (status, page) = t.page_post(STAGES, "admin", form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains(want), "{page}");
    }
    let (status, page) = t
        .page_post(&format!("{STAGES}/{lost}"), "admin", "name=Signed")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("There is already a stage"), "{page}");
    for n in 0..17 {
        let form = format!("name=Stage+{n}");
        assert_eq!(
            t.page_post(STAGES, "admin", &form).await.0,
            StatusCode::SEE_OTHER
        );
    }
    let (status, page) = t.page_post(STAGES, "admin", "name=One+more").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("There is room for 20 open stages."), "{page}");
    // Nobody else, and no agent.
    for role in ["member", "viewer"] {
        for path in [
            STAGES.to_owned(),
            format!("{STAGES}/{new}"),
            up.clone(),
            format!("{STAGES}/{new}/remove"),
        ] {
            let (status, _) = t.page_post(&path, role, "name=X&to=up").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
        let (status, _, _) = t.get(STAGES, Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (_, _, page) = t.get("/pipeline", Some(&t.person("member"))).await;
    assert!(!page.contains(STAGES), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_stage_that_holds_deals_asks_where_they_go() {
    let t = setup().await;
    // The starter draft "Quiet deal" uses Talking.
    t.sql("DELETE FROM workflows").await;
    let (new, talking) = (stage_id(&t, "New").await, stage_id(&t, "Talking").await);
    let won = stage_id(&t, "Won").await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    deal(&t, ada, "First", new, T0).await;
    deal(&t, ada, "Second", talking, T0 + 1).await;
    deal(&t, ada, "Third", talking, T0 + 2).await;
    // A workflow that starts from the stage they go to does not start: nothing happened to a deal.
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": new }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "Moved" } } }),
    )
    .await;
    let page = t.page_of_admin(&format!("{STAGES}/{talking}")).await;
    assert!(page.contains("Move its 2 opportunities to"), "{page}");
    let events = t.sql_i64("SELECT count(*) FROM events").await;
    let remove = format!("{STAGES}/{talking}/remove");
    // Not said, not there, itself, or a closed one: nothing changes.
    for to in ["", "999", &talking.to_string(), &won.to_string(), "x"] {
        let (status, page) = t
            .page_post(&remove, "admin", &format!("deals_to={to}"))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{to}");
        assert!(
            page.contains("Pick the stage its opportunities move to."),
            "{page}"
        );
    }
    assert_eq!(
        deals(&t).await,
        "First in New; Second in Talking; Third in Talking"
    );
    let (status, to) = t
        .page_post(&remove, "admin", &format!("deals_to={new}"))
        .await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, STAGES));
    assert_eq!(board(&t).await, "New:open Won:won Lost:lost");
    assert_eq!(deals(&t).await, "First in New; Second in New; Third in New");
    assert_eq!(
        t.sql_text("SELECT group_concat(title || updated_at, ' ' ORDER BY position) FROM deals")
            .await,
        format!("First{T0} Second{} Third{}", T0 + 1, T0 + 2)
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM events").await, events);
    t.drain(T0 + DAY_MS).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    // The last open stage, Won and Lost stay.
    for (id, want) in [
        (new, "Keep at least one open stage."),
        (won, "Won and Lost stay."),
    ] {
        let (status, page) = t
            .page_post(&format!("{STAGES}/{id}/remove"), "admin", "")
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains(want), "{page}");
    }
    assert_eq!(
        t.page_post(&remove, "admin", "").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stage_a_workflow_uses_is_not_removed_and_the_workflow_is_named() {
    let t = setup().await;
    let talking = stage_id(&t, "Talking").await;
    let remove = format!("{STAGES}/{talking}/remove");
    let refused = async |name: &str| {
        let (status, page) = t.page_post(&remove, "admin", "").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(page.contains(name), "{name}: {page}");
    };
    refused("Quiet deal").await;
    let one = |node: Value| json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": node } });
    let plain = one(json!({ "type": "add_note", "body": "x" }));
    let uses = [
        json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": talking }], "start": "a", "nodes": { "a": { "type": "stop" } } }),
        one(json!({ "type": "move_deal", "stageId": talking })),
        one(json!({ "type": "create_deal", "title": "D", "stageId": talking })),
        one(
            json!({ "type": "wait", "event": { "type": "deal_moved", "stageId": talking }, "limit": { "days": 1 } }),
        ),
        one(
            json!({ "type": "if", "when": { "any": [{ "field": "deal_stage", "op": "is", "value": talking }] }, "yes": null, "no": null }),
        ),
    ];
    t.sql("DELETE FROM workflows").await;
    let id = t.live_workflow(plain.clone()).await;
    t.sql("UPDATE workflows SET name = 'Follow <up>'").await;
    for def in &uses {
        // In the draft alone.
        store_draft(&t, id, def).await;
        refused("Follow &lt;up&gt;").await;
    }
    // In the published version alone, on or off.
    t.db.call(move |c| engine::publish(c, id, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    store_draft(&t, id, &plain).await;
    refused("Follow &lt;up&gt;").await;
    t.sql("UPDATE workflows SET state = 'off'").await;
    refused("Follow &lt;up&gt;").await;
    t.sql("UPDATE workflows SET state = 'on'").await;
    // In a version someone is still partway through.
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let wait = one(json!({ "type": "wait", "for": { "days": 1 }, "next": "b" }));
    let mut wait = wait;
    wait["nodes"]["b"] = json!({ "type": "move_deal", "stageId": talking });
    store_draft(&t, id, &wait).await;
    let plain_now = plain.clone();
    t.db.call(move |c| {
        engine::publish(c, id, ADMIN, T0)?;
        engine::start_by_hand(c, id, ada, ADMIN, T0)?;
        engine::save_draft(c, id, None, &plain_now, ADMIN, T0)?;
        engine::publish(c, id, ADMIN, T0).map(|_| ())
    })
    .await
    .unwrap();
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 1);
    refused("Follow &lt;up&gt;").await;
    t.sql("UPDATE runs SET state = 'done', due_at = NULL, waiting_for = NULL, ended_at = 1")
        .await;
    assert_eq!(
        t.page_post(&remove, "admin", "").await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(board(&t).await, "New:open Won:won Lost:lost");
}

/// A post's workflow: what it saves, and its steps from "a".
fn hooked(save: Value, nodes: Value) -> Value {
    json!({ "v": 2, "start": "a", "nodes": nodes,
        "triggers": [{ "type": "webhook", "email": "/email", "save": save }] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_step_moves_the_open_deal_instead_of_making_another() {
    let t = setup().await;
    let (new, talking) = (stage_id(&t, "New").await, stage_id(&t, "Talking").await);
    let won = stage_id(&t, "Won").await;
    let step = |stage: i64, more: Value| {
        let mut n = json!({ "type": "create_deal", "title": "Lead", "valueCents": 500, "stageId": stage, "next": null });
        n.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        n
    };
    let by_tag = |tag: &str, n: Value| json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": tag }], "start": "a", "nodes": { "a": n } });
    assert_ne!(
        problem(&t, by_tag("x", step(new, json!({ "ifOpen": "close" })))).await,
        ""
    );
    t.live_workflow(by_tag("again", step(new, json!({})))).await;
    t.live_workflow(by_tag("make", step(new, json!({ "ifOpen": "another" }))))
        .await;
    t.live_workflow(by_tag("move", step(talking, json!({ "ifOpen": "move" }))))
        .await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let tag = async |contact: i64, name: &str, at: i64| {
        t.tag_at(contact, name, ADMIN, at).await;
        t.drain(at).await;
        steps(&t).await
    };
    // None open: one is made, even beside a closed one.
    deal(&t, ada, "Old", won, now).await;
    assert_eq!(tag(ada, "move", now + 1).await, "a:done:");
    assert_eq!(deals(&t).await, "Old in Won; Lead in Talking");
    // By default, and as old definitions do, another is made.
    tag(ada, "again", now + 2).await;
    tag(ada, "make", now + 3).await;
    let all = "Old in Won; Lead in Talking; Lead in New; Lead in New";
    assert_eq!(deals(&t).await, all);
    // Of several, the one changed last is moved, and nothing else about it changes.
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    let first = deal(&t, bo, "First", new, now + 10).await;
    deal(&t, bo, "Second", new, now + 5).await;
    t.sql(&format!(
        "UPDATE deals SET owner_email = NULL, value_cents = 77 WHERE id = {first}"
    ))
    .await;
    assert_eq!(
        tag(bo, "move", now + 20).await,
        "a:done:Moved their open deal"
    );
    assert_eq!(
        deals(&t).await,
        format!("{all}; First in Talking; Second in New")
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT title || value_cents || coalesce(owner_email, '-') || updated_at FROM deals WHERE id = {first}"
        ))
        .await,
        format!("First77-{}", now + 20)
    );
    // Already there: said, and nothing moves.
    t.sql(&format!("DELETE FROM contact_tags WHERE contact_id = {bo}"))
        .await;
    let moves = "SELECT count(*) FROM events WHERE type = 'deal_moved'";
    let before = t.sql_i64(moves).await;
    assert_eq!(
        tag(bo, "move", now + 30).await,
        "a:skipped:Their open deal is already in this stage"
    );
    assert_eq!(t.sql_i64(moves).await, before);
    // The run's page says which happened.
    for (run, want) in [
        ("done", "Moved their open opportunity to Talking."),
        (
            "skipped",
            "Skipped: Their open opportunity is already in this stage.",
        ),
    ] {
        let id = t
            .sql_i64(&format!(
                "SELECT run_id FROM run_steps WHERE state = '{run}' ORDER BY run_id DESC LIMIT 1"
            ))
            .await;
        let page = t.page_of_admin(&format!("/runs/{id}")).await;
        assert!(page.contains(want), "{page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_posts_for_one_person_at_once_leave_one_deal_that_moved() {
    let t = setup().await;
    let (new, talking) = (stage_id(&t, "New").await, stage_id(&t, "Talking").await);
    let to = |stage: i64, title: &str| json!({ "type": "create_deal", "title": title, "stageId": stage, "ifOpen": "move", "next": null });
    let id = t
        .live_workflow(hooked(
            json!([{ "name": "event", "path": "/event" }]),
            json!({
                "a": { "type": "if", "when": { "all": [
                    { "field": "value", "name": "event", "op": "is", "value": "interested" }] }, "yes": "b", "no": "c" },
                "b": to(new, "Interested"), "c": to(talking, "Meeting") }),
        ))
        .await;
    t.db.call(move |c| engine::set_switch(c, id, "reentry", true, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    let key = t.sql_text("SELECT key FROM workflow_hooks").await;
    let now = highwest::now_ms() + 1_000;
    // Both are in before either run takes a step.
    for (n, event) in ["interested", "meeting_request"].into_iter().enumerate() {
        let (key, body) = (
            key.clone(),
            json!({ "email": "ada@example.com", "event": event }),
        );
        t.db.call(move |c| {
            flowhook::receive(
                c,
                &key,
                body.to_string().as_bytes(),
                &body,
                0,
                now + n as i64,
            )
        })
        .await
        .unwrap();
    }
    t.drain(now + 5).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 2);
    assert_eq!(deals(&t).await, "Interested in Talking");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_that_fails_only_when_makes_no_contact_and_no_run() {
    let t = setup().await;
    let def = |when: Value| {
        let mut def = hooked(
            json!([]),
            json!({ "a": { "type": "add_note", "body": "x" } }),
        );
        def["triggers"][0]["when"] = when;
        def
    };
    let is = |path: &str, op: &str, value: Value| json!({ "field": "post", "name": path, "op": op, "value": value });
    for bad in [
        json!({ "all": [] }),
        json!({ "all": [is("event", "is", "x".into())] }),
        json!({ "all": [is("/event", "is", "".into())] }),
        json!({ "all": [is("/event", "one_of", " , ".into())] }),
        json!({ "all": [is("/event", "contains", "x".into())] }),
        json!({ "all": [{ "field": "tag", "op": "has", "value": "x" }] }),
        json!({ "all": [is("/event", "set", Value::Null)], "any": [is("/event", "set", Value::Null)] }),
        json!("x"),
    ] {
        assert_eq!(
            problem(&t, def(bad.clone())).await,
            "Finish the Only when conditions.",
            "{bad}"
        );
    }
    // Only a post has a path to ask about.
    let mut step = def(Value::Null);
    step["nodes"]["a"] = json!({ "type": "if", "when": { "all": [is("/event", "is", "x".into())] }, "yes": null, "no": null });
    assert_ne!(problem(&t, step).await, "");

    let counts = "SELECT (SELECT count(*) FROM contacts) || ' ' || (SELECT count(*) FROM runs) || ' ' || (SELECT unmatched FROM workflow_hooks ORDER BY workflow_id DESC LIMIT 1)";
    let now = highwest::now_ms() + 1_000;
    let mut at = now;
    let cases = [
        // The post's event, the conditions, and whether it goes on.
        (
            json!("Interested "),
            json!({ "all": [is("/event", "is", "interested".into())] }),
            true,
        ),
        (
            json!("opened"),
            json!({ "all": [is("/event", "is", "interested".into())] }),
            false,
        ),
        (
            json!("opened"),
            json!({ "all": [is("/event", "one_of", "interested, Meeting,".into())] }),
            false,
        ),
        (
            json!("meeting"),
            json!({ "all": [is("/event", "one_of", "interested, Meeting,".into())] }),
            true,
        ),
        (
            json!("opened"),
            json!({ "all": [is("/event", "not", "opened".into())] }),
            false,
        ),
        (
            json!(null),
            json!({ "all": [is("/event", "not", "opened".into())] }),
            true,
        ),
        (
            json!(null),
            json!({ "all": [is("/event", "set", Value::Null)] }),
            false,
        ),
        (
            json!(""),
            json!({ "all": [is("/event", "set", Value::Null)] }),
            false,
        ),
        (
            json!(0),
            json!({ "all": [is("/event", "set", Value::Null)] }),
            true,
        ),
        (
            json!(true),
            json!({ "all": [is("/event", "is", "yes".into())] }),
            true,
        ),
        (
            json!("x"),
            json!({ "any": [is("/event", "is", "y".into()), is("/email", "set", Value::Null)] }),
            true,
        ),
        (
            json!("x"),
            json!({ "all": [is("/event", "is", "y".into()), is("/email", "set", Value::Null)] }),
            false,
        ),
    ];
    for (n, (event, when, on)) in cases.into_iter().enumerate() {
        t.sql("DELETE FROM contacts").await;
        let id = t.live_workflow(def(when.clone())).await;
        at += DAY_MS;
        let body = json!({ "email": format!("c{n}@example.com"), "event": event });
        arrive(&t, id, body, at).await;
        let want = if on { "1 1 0" } else { "0 0 1" };
        assert_eq!(t.sql_text(counts).await, want, "{event} {when}");
        t.sql("DELETE FROM runs").await;
    }
    // Over the network it is taken like any other.
    let key = t
        .sql_text("SELECT key FROM workflow_hooks ORDER BY workflow_id DESC LIMIT 1")
        .await;
    let req = super::public::from(
        "203.0.113.9",
        axum::http::Method::POST,
        &format!("/h/{key}"),
        "application/json",
        json!({ "email": "new@example.com", "event": "x" })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(t.send(req).await.0, StatusCode::OK);
    assert_eq!(t.sql_text(counts).await, "0 0 2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_when_is_built_by_its_buttons_and_shown() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = t
        .live_workflow(hooked(
            json!([]),
            json!({ "a": { "type": "add_note", "body": "x" } }),
        ))
        .await;
    let before = draft(&t, id).await;
    save_trigger(&t, &admin, id, 0, &[]).await;
    assert_eq!(draft(&t, id).await, before);
    arrive(
        &t,
        id,
        json!({ "email": "ada@example.com", "event": "opened" }),
        highwest::now_ms(),
    )
    .await;
    save_trigger(&t, &admin, id, 0, &[("cond", "add")]).await;
    let panel = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
    assert!(
        panel.contains("Only when")
            && panel.contains("Finish the Only when conditions.")
            && panel.contains("<option value=\"/event\""),
        "{panel}"
    );
    save_trigger(
        &t,
        &admin,
        id,
        0,
        &[
            ("cond.0.name", "/event"),
            ("cond.0.op", "one_of"),
            ("cond.0.valueText", "interested, meeting"),
        ],
    )
    .await;
    assert_eq!(
        draft(&t, id).await["triggers"][0]["when"],
        json!({ "all": [{ "field": "post", "name": "/event", "op": "one_of", "value": "interested, meeting" }] })
    );
    let publish = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
    assert!(
        publish.contains("only when event is one of interested, meeting"),
        "{publish}"
    );
    // Its last row removed, it is as it was.
    save_trigger(&t, &admin, id, 0, &[("cond", "remove:0")]).await;
    assert_eq!(draft(&t, id).await, before);
    // A daily trigger's own button adds a row too.
    let mut daily = before.clone();
    daily["triggers"][0] = json!({ "type": "daily", "at": "09:00", "when": { "all": [{ "field": "tag", "op": "has", "value": "x" }] } });
    store_draft(&t, id, &daily).await;
    save_trigger(&t, &admin, id, 0, &[("cond", "add")]).await;
    let rows = draft(&t, id).await["triggers"][0]["when"]["all"].clone();
    assert_eq!(rows.as_array().map(Vec::len), Some(2), "{rows}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_one_of_compares_a_posted_value_and_a_field_the_way_is_does() {
    let t = setup().await;
    some_fields(&t).await;
    let def = |list: &str| {
        hooked(
            json!([{ "name": "kind", "path": "/kind" }]),
            json!({
                "a": { "type": "if", "when": { "all": [{ "field": "value", "name": "kind", "op": "one_of", "value": list }] }, "yes": "b", "no": null },
                "b": { "type": "add_note", "body": "{kind}", "next": "c" },
                "c": { "type": "if", "when": { "all": [{ "field": "custom", "name": "budget", "op": "one_of", "value": "4, 5.0" }] }, "yes": "d", "no": "e" },
                "d": { "type": "add_note", "body": "five" },
                "e": { "type": "update_field", "field": "budget", "value": "5" }
            }),
        )
    };
    assert_ne!(problem(&t, def(" ,")).await, "");
    let mut from = def("a");
    from["nodes"]["c"]["when"]["all"][0] =
        json!({ "field": "custom", "name": "budget", "op": "one_of", "valueFrom": "kind" });
    assert_ne!(problem(&t, from).await, "");
    let id = t.live_workflow(def("Lead, booked call")).await;
    let now = highwest::now_ms() + 1_000;
    for (n, kind) in ["lead", "spam", "Booked Call", "", "lead, booked call"]
        .into_iter()
        .enumerate()
    {
        let body = json!({ "email": "ada@example.com", "kind": kind });
        arrive(&t, id, body, now + n as i64).await;
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(body, '|') FROM notes")
            .await,
        "lead|Booked Call|five"
    );
    // An If in the history says what it checked.
    let run = t.sql_i64("SELECT min(id) FROM runs").await;
    let page = t.page_of_admin(&format!("/runs/{run}")).await;
    assert!(
        page.contains("Took the Yes path. It checked whether kind is one of Lead, booked call."),
        "{page}"
    );
    // By clicking: a choice field takes a typed list.
    let admin = t.person("admin");
    let picked = [
        ("cond.0.name", "size"),
        ("cond.0.op", "one_of"),
        ("cond.0.valueText", "Small, Large"),
    ];
    save_step(&t, &admin, id, "c", &picked).await;
    assert_eq!(
        draft(&t, id).await["nodes"]["c"]["when"]["all"][0],
        json!({ "field": "custom", "name": "size", "op": "one_of", "value": "Small, Large" })
    );
    let page = t.page_of_admin(&format!("/workflows/{id}?step=c")).await;
    assert!(
        page.contains("value=\"Small, Large\"") && !page.contains("aria-label=\"Compare with\""),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_keeps_twenty_values_and_picking_stops_there() {
    let t = setup().await;
    let rows = |n: usize| -> Value {
        (0..n)
            .map(|i| json!({ "name": format!("v{i}"), "path": format!("/v{i}") }))
            .collect()
    };
    let note = json!({ "a": { "type": "add_note", "body": "{v19}" } });
    assert_eq!(problem(&t, hooked(rows(20), note.clone())).await, "");
    assert_eq!(
        problem(&t, hooked(rows(21), json!({ "a": { "type": "stop" } }))).await,
        "Save at most 20 values from the post."
    );
    let id = t
        .live_workflow(hooked(rows(18), json!({ "a": { "type": "stop" } })))
        .await;
    let mut post_body: serde_json::Map<String, Value> = (0..25)
        .map(|i| (format!("v{i}"), Value::from(format!("value {i}"))))
        .collect();
    post_body.insert("email".into(), "ada@example.com".into());
    arrive(&t, id, post_body.clone().into(), highwest::now_ms()).await;
    let page = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
    assert!(
        page.contains("18 of 20 picked") && page.contains("type=\"checkbox\" name=\"pick."),
        "{page}"
    );
    // Without scripts several go at once: the first two fit, and nothing is refused.
    let admin = t.person("admin");
    let mut fields = browser_fields(&page, "name=\"n\"");
    for i in 0..60 {
        if fields.iter().any(|(k, _)| *k == format!("pickname.{i}"))
            && page.contains(&format!("name=\"pick.{i}\" value=\"/v2"))
        {
            let path = page
                .split(&format!("name=\"pick.{i}\" value=\""))
                .nth(1)
                .unwrap();
            fields.push((
                format!("pick.{i}"),
                path.split('"').next().unwrap().to_owned(),
            ));
        }
    }
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/trigger"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let kept = draft(&t, id).await["triggers"][0]["save"].clone();
    assert_eq!(kept.as_array().unwrap().len(), 20, "{kept}");
    let page = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
    assert!(
        page.contains("20 of 20 picked") && !page.contains("name=\"pick."),
        "{page}"
    );
    // All twenty reach a run.
    let all: String = (0..20).map(|i| format!("{{v{i}}}")).collect();
    let id = t
        .live_workflow(hooked(
            rows(20),
            json!({ "a": { "type": "add_note", "body": all } }),
        ))
        .await;
    arrive(&t, id, post_body.into(), highwest::now_ms() + 5).await;
    let want: String = (0..20).map(|i| format!("value {i}")).collect();
    assert_eq!(t.sql_text("SELECT max(body) FROM notes").await, want);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_steps_are_drafted_before_anything_is_connected_and_never_published() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = made(&t).await;
    for (kind, connect, at) in [
        ("send_email", "Connect email first.", "/settings/email"),
        ("send_text", "Connect texts first.", "/settings/texts"),
        ("alert_team", "Connect email first.", "/settings/email"),
        ("ai_reply", "Turn on Cx Agent first.", "/settings/cx"),
    ] {
        store_draft(
            &t,
            id,
            &json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
        assert_eq!(
            add(&t, &admin, id, "", "start", kind).await,
            StatusCode::SEE_OTHER,
            "{kind}"
        );
        let node = draft(&t, id).await["start"].as_str().unwrap().to_owned();
        let words = if kind == "ai_reply" { "goal" } else { "body" };
        let (status, _, page) = save_step(&t, &admin, id, &node, &[(words, "Hello")]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(draft(&t, id).await["nodes"][&node][words], "Hello");
        let link = format!("<a href=\"{at}\">{connect}</a>");
        let publish = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
        assert!(
            publish.contains(&link) && publish.contains("type=\"submit\" disabled>Publish"),
            "{publish}"
        );
        let seen = browser_fields(&publish, "name=\"seen\"");
        let (status, _, _) = post(&t, &admin, &format!("/workflows/{id}/publish"), &seen).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
        let (status, _, _) = post(&t, &admin, &format!("/workflows/{id}/on"), &[]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
    }
    assert_eq!(
        t.sql_i64("SELECT (SELECT count(*) FROM messages) + (SELECT count(*) FROM team_alerts) + (SELECT count(*) FROM runs)")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deal_steps_name_their_stage_wherever_they_are_listed() {
    let t = setup().await;
    let (new, talking) = (stage_id(&t, "New").await, stage_id(&t, "Talking").await);
    let made = |stage: i64, more: &str| json!({ "type": "create_deal", "title": "{full_name}, a long title that fills the whole line of the list", "stageId": stage, "ifOpen": more, "next": null });
    let id = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "c" },
            "b": made(new, "another"), "c": made(talking, "move") } }))
        .await;
    let page = t.page_of_admin(&format!("/workflows/{id}?step=a")).await;
    let then = &page[page.find("name=\"yes\"").unwrap()..];
    let then = &then[..then.find("</select>").unwrap()];
    assert!(
        then.contains("Create opportunity: New, ")
            && then.contains("Create opportunity: Talking (or move theirs), "),
        "{then}"
    );
    // The choice, by clicking: put back to the default it leaves no trace.
    let admin = t.person("admin");
    save_step(&t, &admin, id, "c", &[("ifOpen", "")]).await;
    assert!(draft(&t, id).await["nodes"]["c"]["ifOpen"].is_null());
    save_step(&t, &admin, id, "c", &[("ifOpen", "move")]).await;
    assert_eq!(draft(&t, id).await["nodes"]["c"]["ifOpen"], "move");
    let before = draft(&t, id).await;
    save_step(&t, &admin, id, "b", &[]).await;
    assert_eq!(draft(&t, id).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reordering_a_deal_inside_its_stage_is_not_a_move() {
    let t = setup().await;
    let (new, talking) = (stage_id(&t, "New").await, stage_id(&t, "Talking").await);
    let flow = json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": talking }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "Welcome", "next": null } } });
    let id = t.live_workflow(flow).await;
    t.db.call(move |c| engine::set_switch(c, id, "reentry", true, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    let first = deal(&t, ada, "First", talking, T0).await;
    let second = deal(&t, bo, "Second", new, T0).await;
    let order = "SELECT group_concat(title, ' ' ORDER BY position) FROM deals";
    let path = format!("/pipeline/deals/{second}/move");
    let mut now = highwest::now_ms();
    for (place, want) in [
        (String::new(), "First Second"),
        (format!("&before={first}"), "Second First"),
        (format!("&after={first}"), "First Second"),
        (String::new(), "First Second"),
    ] {
        let (status, _) = t
            .page_post(&path, "admin", &format!("stage_id={talking}{place}"))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(t.sql_text(order).await, want);
        now += MIN_MS;
        t.drain(now).await;
        assert_eq!(t.sql_i64("SELECT count(*) FROM notes").await, 1, "{place}");
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE action = 'moved deal'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_true_or_false_answer_passes_a_condition_that_says_true_or_yes() {
    let t = setup().await;
    super::fields::field(&t, "Paid", "yesno", "").await;
    let is = |field: &str, name: &str, op: &str, value: &str| json!({ "all": [{ "field": field, "name": name, "op": op, "value": value }] });
    let mut def = hooked(
        json!([{ "name": "paid", "path": "/paid" }]),
        json!({
            "a": { "type": "if", "when": is("value", "paid", "is", "True"), "yes": "b", "no": "e" },
            "b": { "type": "update_field", "field": "paid", "value": "yes", "next": "c" },
            "c": { "type": "if", "when": is("custom", "paid", "one_of", "maybe, true"), "yes": "d", "no": "e" },
            "d": { "type": "add_note", "body": "paid" },
            "e": { "type": "add_note", "body": "not paid" } }),
    );
    def["triggers"][0]["when"] = is("post", "/paid", "not", "false");
    let id = t.live_workflow(def).await;
    let now = highwest::now_ms() + 1_000;
    for (n, paid) in [
        json!(true),
        json!(false),
        json!("true"),
        json!("yes"),
        json!(1),
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({ "email": format!("p{n}@example.com"), "paid": paid });
        arrive(&t, id, body, now + n as i64).await;
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(body, '|' ORDER BY id) FROM notes")
            .await,
        "paid|paid|paid|not paid"
    );
}
