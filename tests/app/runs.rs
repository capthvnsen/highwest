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

/// Each step of a run, "node state", in order.
async fn steps(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(node_id || ' ' || state, ', ' ORDER BY node_id), '') FROM run_steps WHERE run_id = {run}"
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
    // Today says so too, while it is news.
    let line = "Reached a limit, so it didn't start 1 time";
    t.sql(&format!(
        "UPDATE runs SET started_at = {} WHERE state = 'refused'",
        highwest::now_ms()
    ))
    .await;
    let today = t.page_of_admin("/today").await;
    assert!(today.contains(line), "{today}");
    assert!(today.contains(&format!("/workflows/{busy}/runs?state=refused")));
    t.sql("UPDATE runs SET started_at = 1 WHERE state = 'refused'")
        .await;
    assert!(!t.page_of_admin("/today").await.contains(line));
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

// ---- Try again ------------------------------------------------------------------------------

/// Makes every "Add a task" step fail until `mend`.
async fn break_tasks(t: &T) {
    t.sql(
        "CREATE TEMP TRIGGER crash BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'crash'); END",
    )
    .await;
}

async fn mend(t: &T) {
    t.sql("DROP TRIGGER temp.crash").await;
}

async fn drain_past_retries(t: &T, now: i64) {
    for minute in 0..4 {
        t.drain(now + minute * MIN_MS).await;
    }
}

async fn again(t: &T, run: i64, role: &str) -> (StatusCode, String) {
    t.page_post(&format!("/runs/{run}/retry"), role, "").await
}

fn offers(page: &str, run: i64) -> bool {
    page.contains(&format!("action=\"/runs/{run}/retry\"")) && page.contains(">Try again<")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_goes_on_from_the_step_that_failed_and_repeats_none_before_it() {
    let t = setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_note", "body": "First", "next": "b" },
            "b": { "type": "add_task", "title": "Call them", "next": "c" },
            "c": { "type": "add_tag", "tag": "called", "next": null } })))
        .await;
    let now = highwest::now_ms() - DAY_MS;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let run = start(&t, wf, ada, now).await;
    break_tasks(&t).await;
    drain_past_retries(&t, now).await;
    mend(&t).await;
    assert_eq!(stands(&t, run).await, "failed step error");
    assert!(offers(&run_page(&t, run).await, run));
    let viewer = t
        .get(&format!("/runs/{run}"), Some(&t.person("viewer")))
        .await
        .2;
    assert!(!offers(&viewer, run));
    assert_eq!(again(&t, run, "viewer").await.0, StatusCode::FORBIDDEN);
    let path = format!("/api/runs/{run}/retry");
    let (status, _) = t.api_post(&path, &t.person("viewer"), json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(stands(&t, run).await, "failed step error");

    let (status, to) = again(&t, run, "member").await;
    assert_eq!(
        (status, to),
        (StatusCode::SEE_OTHER, format!("/runs/{run}"))
    );
    // Clicked twice, it goes on once.
    let (status, why) = again(&t, run, "member").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        why.contains("hasn't failed") || why.contains("hasn&#39;t failed"),
        "{why}"
    );
    t.drain(highwest::now_ms() + 1_000).await;
    assert_eq!(stands(&t, run).await, "done finished");
    assert_eq!(steps(&t, run).await, "a done, b done, c done");
    for table in ["notes", "tasks", "runs"] {
        assert_eq!(
            t.sql_i64(&format!("SELECT count(*) FROM {table}")).await,
            1,
            "{table}"
        );
    }
    assert_eq!(t.tags(ada).await, ["called"]);
    assert!(!offers(&run_page(&t, run).await, run));
    assert_eq!(again(&t, 999, "member").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_not_tried_again_where_it_could_not_have_started_or_gone_on() {
    let t = setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_task", "title": "Call them", "next": null } })))
        .await;
    let now = highwest::now_ms() - DAY_MS;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let run = start(&t, wf, ada, now).await;
    break_tasks(&t).await;
    drain_past_retries(&t, now).await;
    mend(&t).await;
    // What the world must look like for each refusal, and how to put it back.
    for (change, back, why) in [
        (
            format!("UPDATE workflows SET state = 'off' WHERE id = {wf}"),
            format!("UPDATE workflows SET state = 'on' WHERE id = {wf}"),
            "Turn the workflow on first.",
        ),
        (
            "UPDATE contacts SET archived_at = 1".into(),
            "UPDATE contacts SET archived_at = NULL".into(),
            "This contact is archived.",
        ),
        (
            format!(
                "INSERT INTO messages (contact_id, channel, direction, state, to_addr, body, run_id, node_id, created_at)
                 VALUES ({ada}, 'email', 'out', 'unconfirmed', 'ada@example.com', 'Hi', {run}, 'a', 1)"
            ),
            "DELETE FROM messages".into(),
            "it could happen twice",
        ),
    ] {
        t.sql(&change).await;
        let (status, said) = again(&t, run, "admin").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        assert!(said.contains(why), "{why}: {said}");
        assert!(!offers(&run_page(&t, run).await, run), "{why}");
        assert_eq!(stands(&t, run).await, "failed step error");
        t.sql(&back).await;
    }
    // What would have ended the run had it still been going, where the workflow says so.
    let settings = |on: bool| {
        format!(
            "UPDATE workflows SET settings = '{{\"stopOnReply\":{on},\"stopOnBooking\":{on}}}' WHERE id = {wf}"
        )
    };
    let since = now + 60 * MIN_MS;
    for (change, table, why) in [
        (
            format!(
                "INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, sender_checked, created_at)
                 VALUES ({ada}, 'email', 'in', 'ada@example.com', 'Hi', 'received', 1, {since})"
            ),
            "messages",
            "They replied since",
        ),
        (
            format!(
                "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
                 VALUES ('booking_made', {ada}, '{{}}', 'system', 'person', {since})"
            ),
            "events",
            "They booked since",
        ),
    ] {
        t.sql(&settings(true)).await;
        t.sql(&change).await;
        let (status, said) = again(&t, run, "admin").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        assert!(said.contains(why), "{why}: {said}");
        t.sql(&settings(false)).await;
        let no = t.db.call(move |c| engine::retry_refused(c, run)).await;
        assert_eq!(no.unwrap(), None, "{why}");
        t.sql(&format!("DELETE FROM {table} WHERE created_at = {since}"))
            .await;
    }
    // Full, as for a start. The crowd is one contact many times.
    t.sql("UPDATE workflows SET settings = '{\"reentry\":true}'")
        .await;
    crowd(&t, wf, 2_500).await;
    let (_, said) = again(&t, run, "admin").await;
    assert!(said.contains("Too many people are in workflows"), "{said}");
    t.sql("DELETE FROM runs WHERE state = 'waiting'; UPDATE workflows SET settings = '{\"reentry\":false}'")
        .await;
    // They have started it again since: two at once is what a start refuses too.
    let newer = start(&t, wf, ada, now + DAY_MS).await;
    let (_, said) = again(&t, run, "admin").await;
    assert!(
        said.contains("This contact is already in the workflow."),
        "{said}"
    );
    t.drain(now + DAY_MS).await;
    assert_eq!(stands(&t, newer).await, "done finished");
    assert_eq!(again(&t, run, "admin").await.0, StatusCode::SEE_OTHER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_that_was_over_is_not_waited_again() {
    let t = setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 3 }, "next": "b" },
            "b": { "type": "add_tag", "tag": "after", "next": null } })))
        .await;
    let now = highwest::now_ms() - 4 * DAY_MS;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let run = start(&t, wf, ada, now).await;
    t.drain(now).await;
    t.sql("CREATE TEMP TRIGGER crash BEFORE UPDATE OF node_id ON runs BEGIN SELECT RAISE(ABORT, 'crash'); END")
        .await;
    drain_past_retries(&t, now + 3 * DAY_MS).await;
    mend(&t).await;
    assert_eq!(stands(&t, run).await, "failed step error");
    assert_eq!(again(&t, run, "member").await.0, StatusCode::SEE_OTHER);
    t.drain(highwest::now_ms() + 1_000).await;
    assert_eq!(stands(&t, run).await, "done finished");
    assert_eq!(t.tags(ada).await, ["after"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_run_tried_again_sends_waits_for_a_person_where_an_agent_or_a_restore_is_behind_it()
{
    let (t, fake) = mail_setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_task", "title": "Call them", "next": "b" },
            "b": { "type": "send_email", "subject": "Hello", "body": "Your order is ready.", "next": null } })))
        .await;
    let now = highwest::now_ms() - 60 * MIN_MS;
    let mut runs = Vec::new();
    for who in ["ada", "bo", "cy"] {
        let contact = t
            .contact_at(&format!("{who}@example.com"), ADMIN, now)
            .await;
        runs.push(start(&t, wf, contact, now).await);
    }
    break_tasks(&t).await;
    drain_past_retries(&t, now).await;
    mend(&t).await;
    let [person, agent, restored] = runs[..] else {
        panic!()
    };
    // As for a start: a key needs its tick, and a relayed agent its person's yes to this call.
    let (change, _) = t.key("Changer", true, false).await;
    let (starter, _) = t.key("Starter", true, true).await;
    let input = json!({ "runId": agent });
    let relayed = async |approved: Value| {
        let mut claims = t.agent_claims("member");
        claims["approved"] = approved;
        t.call_with(
            "retry_workflow_run",
            &t.agent_token(claims),
            Some(highwest::tools::CONTRACT),
            &input,
        )
        .await
    };
    assert_eq!(
        t.v1(&change, "retry_workflow_run", input.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    for approved in [
        Value::Null,
        json!({ "tool": "retry_workflow_run", "runId": person }),
        json!({ "tool": "start_workflow", "runId": agent }),
    ] {
        assert_eq!(relayed(approved).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(stands(&t, agent).await, "failed step error");
    let (status, out) = relayed(json!({ "tool": "retry_workflow_run", "runId": agent })).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = t.v1(&starter, "retry_workflow_run", input.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{out}");
    assert_eq!(out["error"], "not_started");

    assert_eq!(again(&t, person, "member").await.0, StatusCode::SEE_OTHER);
    t.drain(highwest::now_ms() + 1_000).await;
    // It failed before a restore, which may have undone a try that did send.
    t.sql(&format!(
        "INSERT INTO settings (key, value) SELECT 'restored_at', ended_at FROM runs WHERE id = {restored}"
    ))
    .await;
    assert_eq!(again(&t, restored, "member").await.0, StatusCode::SEE_OTHER);
    t.drain(highwest::now_ms() + 1_000).await;
    let sent = t
        .sql_text("SELECT group_concat(run_id || ' ' || state || ' ' || coalesce(waiting_reason, '-'), ', ' ORDER BY run_id) FROM messages")
        .await;
    assert_eq!(
        sent,
        format!("{person} queued -, {agent} waiting -, {restored} waiting restore")
    );
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_about_a_booking_that_moved_since_is_not_tried_again() {
    let t = setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_task", "title": "Call them", "next": null } })))
        .await;
    let now = highwest::now_ms() - DAY_MS;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let run = start(&t, wf, ada, now).await;
    break_tasks(&t).await;
    drain_past_retries(&t, now).await;
    mend(&t).await;
    t.diary(ada).await;
    t.sql(&format!(
        "UPDATE runs SET booking_id = 1 WHERE id = {run};
         INSERT INTO events (type, contact_id, data, actor, cause, created_at)
           VALUES ('booking_moved', {ada}, '{{\"typeId\":1,\"bookingId\":1}}', 'system', 'person', 1)"
    ))
    .await;
    let (_, said) = again(&t, run, "admin").await;
    assert!(said.contains("moved or cancelled"), "{said}");
    t.sql("DELETE FROM events WHERE type = 'booking_moved'")
        .await;
    assert_eq!(again(&t, run, "admin").await.0, StatusCode::SEE_OTHER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tried_again_in_a_paused_workflow_it_moves_only_at_resume() {
    let (t, fake) = mail_setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_task", "title": "Call them", "next": "b" },
            "b": { "type": "send_email", "subject": "Hello", "body": "Your order is ready.", "next": null } })))
        .await;
    let now = highwest::now_ms() - DAY_MS;
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let run = start(&t, wf, ada, now).await;
    break_tasks(&t).await;
    drain_past_retries(&t, now).await;
    mend(&t).await;
    t.hold(wf, true, now + 60 * MIN_MS).await;
    assert_eq!(again(&t, run, "member").await.0, StatusCode::SEE_OTHER);
    let later = highwest::now_ms() + 60 * MIN_MS;
    t.drain(later).await;
    assert_eq!(stands(&t, run).await, "running -");
    assert_eq!(steps(&t, run).await, "", "nothing ran");
    assert_eq!(t.sql_i64("SELECT count(*) FROM tasks").await, 0);
    let wake = t.db.call(move |c| engine::next_wake(c, later)).await;
    assert_eq!(wake.unwrap(), None);
    assert!(run_page(&t, run).await.contains("Its workflow is paused"));
    t.hold(wf, false, later).await;
    t.drain(later).await;
    assert_eq!(stands(&t, run).await, "done finished");
    assert_eq!(steps(&t, run).await, "a done, b done");
    assert_eq!(
        t.sql_text("SELECT group_concat(state) FROM messages").await,
        "queued"
    );
    assert!(fake.sends().is_empty());

    // One deleted since has nothing to go on in.
    t.sql(&format!(
        "UPDATE runs SET state = 'failed' WHERE id = {run};
         DELETE FROM messages;
         UPDATE run_steps SET state = 'failed', error_code = 'step_error' WHERE node_id = 'b'"
    ))
    .await;
    t.db.call(move |c| {
        engine::switch(c, wf, false, ADMIN, later)?;
        engine::delete(c, wf, ADMIN, later).map(drop)
    })
    .await
    .unwrap();
    let (status, why) = again(&t, run, "member").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(why.contains("This workflow was deleted."), "{why}");
}

/// A person archived in a pause is out for good: neither Resume nor bringing them back goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archiving_a_contact_in_a_pause_ends_their_runs_and_resume_brings_none_back() {
    let (t, fake) = mail_setup().await;
    let wf = t
        .live_workflow(by_hand(json!({
            "a": { "type": "send_email", "subject": "Hello", "body": "Your order is ready.", "next": "b" },
            "b": { "type": "wait", "for": { "hours": 1 }, "next": "c" },
            "c": { "type": "add_tag", "tag": "went on", "next": null } })))
        .await;
    let now = highwest::now_ms();
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    let (hers, his) = (start(&t, wf, ada, now).await, start(&t, wf, bo, now).await);
    t.drain(now).await;
    t.hold(wf, true, now).await;
    let path = format!("/contacts/{ada}/archive");
    assert_eq!(
        t.page_post(&path, "member", "").await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(stands(&t, hers).await, "stopped contact archived");
    assert_eq!(stands(&t, his).await, "waiting -");
    // Nor is it one to try again.
    let (status, why) = again(&t, hers, "admin").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
    let path = format!("/contacts/{ada}/restore");
    assert_eq!(
        t.page_post(&path, "member", "").await.0,
        StatusCode::SEE_OTHER
    );
    let later = now + 2 * 60 * MIN_MS;
    t.hold(wf, false, later).await;
    t.drain(later).await;
    assert_eq!(stands(&t, hers).await, "stopped contact archived");
    assert_eq!(stands(&t, his).await, "done finished");
    assert!(t.tags(ada).await.is_empty());
    assert_eq!(
        t.sql_text("SELECT group_concat(contact_id || ' ' || state, ', ' ORDER BY contact_id) FROM messages")
            .await,
        format!("{ada} discarded, {bo} queued")
    );
    assert!(fake.sends().is_empty());
}
