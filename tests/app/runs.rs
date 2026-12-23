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
