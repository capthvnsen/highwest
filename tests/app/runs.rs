//! What ends a run, what keeps one from starting, and trying a failed one again.

use super::past_run::run_page;
use super::*;

fn by_hand(nodes: Value) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": nodes })
}

async fn start(t: &T, workflow: i64, contact: i64, at: i64) -> i64 {
    t.db.call(
        move |c| match engine::start_by_hand(c, workflow, contact, ADMIN, at)? {
            engine::HandStart::Started { run, .. } => Ok(run),
            _ => panic!("did not start"),
        },
    )
    .await
    .unwrap()
}

/// "state reason" of a run.
async fn stands(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT state || ' ' || coalesce(end_reason, '-') FROM runs WHERE id = {run}"
    ))
    .await
}

// ---- Archiving a contact --------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archiving_a_contact_ends_their_runs_and_bringing_them_back_starts_nothing() {
    let t = setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 1 }, "next": "b" },
            "b": { "type": "add_task", "title": "Call them", "next": null } })))
        .await;
    let now = highwest::now_ms();
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    let (hers, his) = (start(&t, wf, ada, now).await, start(&t, wf, bo, now).await);
    t.drain(now).await;
    let (status, _) = t
        .page_post(&format!("/contacts/{ada}/archive"), "member", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(stands(&t, hers).await, "stopped contact archived");
    assert_eq!(stands(&t, his).await, "waiting -");
    assert!(run_page(&t, hers).await.contains(">Contact archived<"));
    let (status, _) = t
        .page_post(&format!("/contacts/{ada}/restore"), "member", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.drain(now + 2 * DAY_MS).await;
    assert_eq!(stands(&t, hers).await, "stopped contact archived");
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 2);
    assert_eq!(
        t.sql_text("SELECT group_concat(contact_id) FROM tasks")
            .await,
        bo.to_string()
    );
}

// ---- Places ---------------------------------------------------------------------------------

/// `n` more runs of a workflow that wait for days, started long ago.
async fn crowd(t: &T, workflow: i64, n: i64) {
    t.sql(&format!(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
           SELECT 'crowd{workflow}', 1, '{{}}', 'system', 'system', 0 FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at)
           SELECT {workflow}, (SELECT live_version_id FROM workflows WHERE id = {workflow}), 1, id, 'system', 'waiting', 'a', {T0} * 2, 0
           FROM events WHERE type = 'crowd{workflow}'"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_workflow_holds_at_most_half_of_the_active_places_and_says_why() {
    let t = setup().await;
    let waits = |tag: &str| {
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": tag }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 9 }, "next": null } } })
    };
    t.contact_at("ada@example.com", ADMIN, T0).await;
    let busy = t.live_workflow(waits("busy")).await;
    let other = t.live_workflow(waits("other")).await;
    crowd(&t, busy, 2_499).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    let cy = t.contact_at("cy@example.com", ADMIN, T0).await;
    for contact in [bo, cy] {
        t.tag_at(contact, "busy", ADMIN, T0).await;
    }
    t.tag_at(cy, "other", ADMIN, T0).await;
    let said = async |workflow: i64, contact: i64| {
        t.sql_text(&format!(
            "SELECT state || ' ' || coalesce(end_reason, '-') FROM runs WHERE workflow_id = {workflow} AND contact_id = {contact}"
        ))
        .await
    };
    assert_eq!(said(busy, bo).await, "running -", "the last place");
    assert_eq!(
        said(busy, cy).await,
        "refused this workflow already has 2,500 people in it"
    );
    assert_eq!(said(other, cy).await, "running -", "the rest are free");
    let page = t.page_of_admin(&format!("/workflows/{busy}/runs")).await;
    assert!(
        page.contains("This workflow already has 2,500 people in it"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_waits_for_places_and_turns_nobody_away() {
    let t = setup().await;
    let day = T0 / DAY_MS * DAY_MS + DAY_MS;
    t.contact_at("ada@example.com", ADMIN, day - DAY_MS).await;
    let bo = t.contact_at("bo@example.com", ADMIN, day - DAY_MS).await;
    t.tag_at(bo, "lead", ADMIN, day - DAY_MS).await;
    let wf = t
        .live_workflow(json!({ "v": 1, "start": "a",
            "triggers": [{ "type": "daily", "at": "09:00", "when": { "all": [{ "field": "tag", "op": "has", "value": "lead" }] } }],
            "nodes": { "a": { "type": "wait", "for": { "days": 9 }, "next": null } } }))
        .await;
    crowd(&t, wf, 2_250).await;
    let nine = day + 9 * 60 * MIN_MS;
    let bos = format!("SELECT count(*) FROM runs WHERE contact_id = {bo}");
    t.drain(nine).await;
    assert_eq!(t.sql_i64(&bos).await, 0);
    let line = "The daily start has more people to reach.";
    let page = format!("/workflows/{wf}/runs");
    assert!(t.page_of_admin(&page).await.contains(line));
    t.sql("UPDATE runs SET state = 'done', ended_at = 1, due_at = NULL WHERE id = 1")
        .await;
    t.drain(nine + 60 * MIN_MS).await;
    assert_eq!(t.sql_i64(&bos).await, 1);
    assert!(!t.page_of_admin(&page).await.contains(line));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'refused'")
            .await,
        0
    );
}
