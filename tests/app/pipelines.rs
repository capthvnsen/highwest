//! Several pipelines, the "Deal created" trigger and the "Start another workflow" step.

use super::canvas::store_draft;
use super::*;

const STAGES: &str = "/settings/stages";
const PIPELINES: &str = "/settings/pipelines";

async fn pipeline_id(t: &T, name: &str) -> i64 {
    t.sql_i64(&format!("SELECT id FROM pipelines WHERE name = '{name}'"))
        .await
}

async fn stage_in(t: &T, pipeline: i64, name: &str) -> i64 {
    t.sql_i64(&format!(
        "SELECT id FROM stages WHERE pipeline_id = {pipeline} AND name = '{name}'"
    ))
    .await
}

async fn add_pipeline(t: &T, name: &str) -> i64 {
    let (status, to) = t
        .page_post(PIPELINES, "admin", &format!("name={}", fe(name)))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    pipeline_id(t, name).await
}

async fn deal(t: &T, contact: i64, stage: i64, at: i64) -> i64 {
    let n = db::NewDeal {
        contact_id: contact,
        title: "Roof".into(),
        value_cents: 100,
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

async fn refused(t: &T, path: &str, form: &str, want: &str) {
    let (status, page) = t.page_post(path, "admin", form).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {page}");
    assert!(page.contains(want), "{want}: {page}");
}

#[test]
fn stages_and_deals_already_here_go_into_the_first_pipeline() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let adds = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("CREATE TABLE pipelines"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..adds]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('Ada', 'manual', 1, 1);
         UPDATE stages SET name = 'Signed' WHERE kind = 'won';
         UPDATE stages SET name = 'Gone' WHERE kind = 'lost';
         INSERT INTO deals (contact_id, title, stage_id, position, created_at, updated_at)
         VALUES (1, 'Roof', 2, 1024, 1, 1),
           (1, 'Porch', (SELECT id FROM stages WHERE kind = 'won'), 1024, 1, 1),
           (1, 'Shed', (SELECT id FROM stages WHERE kind = 'lost'), 1024, 1, 1);",
    )
    .unwrap();
    let all = "SELECT group_concat(id || name || kind || position, ' ' ORDER BY id) FROM stages";
    let text = |c: &rusqlite::Connection, sql: &str| {
        c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap()
    };
    let before = text(&c, all);
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    assert_eq!(text(&c, all), before);
    assert_eq!(
        text(
            &c,
            "SELECT group_concat(d.title || ' ' || s.name || ' ' || p.name, ', ' ORDER BY d.id)
             FROM deals d JOIN stages s ON s.id = d.stage_id JOIN pipelines p ON p.id = s.pipeline_id"
        ),
        "Roof Talking Sales, Porch Signed Sales, Shed Gone Sales"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_pipeline_has_its_own_board_won_and_lost() {
    let t = setup().await;
    let board = t.page_of_admin("/pipeline").await;
    assert!(
        !board.contains("?pipeline="),
        "no switcher with one: {board}"
    );
    let sales = pipeline_id(&t, "Sales").await;
    refused(
        &t,
        &format!("{PIPELINES}/{sales}/remove"),
        "",
        "Keep at least one pipeline.",
    )
    .await;
    let jobs = add_pipeline(&t, "Jobs").await;
    refused(
        &t,
        PIPELINES,
        "name=jobs",
        "There is already a pipeline with that name.",
    )
    .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(name, ' ' ORDER BY position) FROM stages WHERE pipeline_id = {jobs}"
        ))
        .await,
        "New Won Lost"
    );
    // The same stage name is fine in another pipeline, and comes after that one's own.
    let (status, to) = t
        .page_post(STAGES, "admin", &format!("name=Talking&pipeline={jobs}"))
        .await;
    assert_eq!(
        (status, to),
        (StatusCode::SEE_OTHER, format!("{STAGES}?pipeline={jobs}"))
    );
    let board = t.page_of_admin(&format!("/pipeline?pipeline={jobs}")).await;
    assert!(
        board.contains(&format!("?pipeline={sales}")) && board.contains(">Jobs</a>"),
        "{board}"
    );
    let form = t.page_of_admin("/pipeline/deals/new").await;
    assert!(
        form.contains("Jobs: Talking") && form.contains("Sales: Talking"),
        "{form}"
    );

    // A deal moves over by picking a stage there, and then wins in that pipeline's Won.
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let id = deal(&t, ada, stage_in(&t, sales, "New").await, T0).await;
    let won = stage_in(&t, jobs, "Won").await;
    for stage in [stage_in(&t, jobs, "Talking").await, won] {
        let (status, to) = t
            .page_post(
                &format!("/pipeline/deals/{id}/move"),
                "admin",
                &format!("stage_id={stage}"),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    }
    assert_eq!(
        t.sql_i64("SELECT stage_id FROM deals WHERE closed_at IS NOT NULL")
            .await,
        won
    );
    let board = t
        .page_of_admin(&format!("/pipeline?stage={won}&status=won"))
        .await;
    assert!(board.contains(&format!("data-deal-id=\"{id}\"")), "{board}");

    // Not while it holds a deal, or a workflow names it.
    t.sql("DELETE FROM workflows").await;
    let remove = format!("{PIPELINES}/{jobs}/remove");
    refused(&t, &remove, "", "This pipeline has opportunities.").await;
    t.sql("DELETE FROM deals").await;
    let used = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "deal_created", "pipelineId": jobs }],
            "start": "a", "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    refused(&t, &remove, "", "A workflow uses this pipeline.").await;
    t.db.call(move |c| {
        engine::switch(c, used, false, ADMIN, T0)?;
        engine::delete(c, used, ADMIN, T0).map(drop)
    })
    .await
    .unwrap();
    assert_eq!(
        t.page_post(&remove, "admin", "").await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM stages WHERE pipeline_id = {jobs}"
        ))
        .await,
        0
    );
    let (status, _) = t.page_post(PIPELINES, "member", "name=Mine").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_deal_starts_the_workflows_for_its_pipeline_and_stage() {
    let t = setup().await;
    t.sql("DELETE FROM workflows").await;
    let sales = pipeline_id(&t, "Sales").await;
    let jobs = add_pipeline(&t, "Jobs").await;
    let (talking, new) = (
        stage_in(&t, sales, "Talking").await,
        stage_in(&t, jobs, "New").await,
    );
    let on = |trigger: Value| json!({ "v": 2, "triggers": [trigger], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let any = t.live_workflow(on(json!({ "type": "deal_created" }))).await;
    let in_jobs = t
        .live_workflow(on(json!({ "type": "deal_created", "pipelineId": jobs })))
        .await;
    let in_talking = t
        .live_workflow(on(json!({ "type": "deal_created", "stageId": talking })))
        .await;
    assert_eq!(
        super::rebuild::problem(
            &t,
            on(json!({ "type": "deal_created", "pipelineId": sales, "stageId": new }))
        )
        .await,
        "That stage is in another pipeline."
    );
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let started = async || {
        t.sql_text(
            "SELECT coalesce(group_concat(workflow_id, ' ' ORDER BY workflow_id), '') FROM runs",
        )
        .await
    };
    deal(&t, ada, new, T0).await;
    assert_eq!(started().await, format!("{any} {in_jobs}"));
    t.drain(T0).await;
    t.sql("DELETE FROM runs").await;
    deal(&t, ada, talking, T0 + 1).await;
    assert_eq!(started().await, format!("{any} {in_talking}"));
}

fn starts(workflow: i64) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
        "nodes": { "a": { "type": "start_workflow", "workflowId": workflow } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_starts_another_workflow_only_when_it_is_on_and_not_paused() {
    let t = setup().await;
    let other = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "add_note", "body": "Started" } } }),
        )
        .await;
    t.live_workflow(starts(other)).await;
    let runs = format!("SELECT count(*) FROM runs WHERE workflow_id = {other}");
    let said = "SELECT result FROM run_steps WHERE node_id = 'a' AND result != '' ORDER BY run_id DESC LIMIT 1";
    let go = async |email: &str| {
        let id = t.contact_at(email, ADMIN, T0).await;
        t.tag_at(id, "go", ADMIN, T0).await;
        t.drain(T0).await;
    };
    go("ada@example.com").await;
    assert_eq!(t.sql_i64(&runs).await, 1);
    t.sql(&format!(
        "UPDATE workflows SET paused_at = 1 WHERE id = {other}"
    ))
    .await;
    go("bo@example.com").await;
    assert_eq!(t.sql_text(said).await, "That workflow is paused");
    t.sql(&format!(
        "UPDATE workflows SET paused_at = NULL, state = 'off' WHERE id = {other}"
    ))
    .await;
    go("cy@example.com").await;
    assert_eq!(t.sql_text(said).await, "That workflow is off");
    assert_eq!(t.sql_i64(&runs).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workflows_that_start_each_other_stop_and_say_so() {
    let t = setup().await;
    let b = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    let a = t.live_workflow(starts(b)).await;
    let mut back = starts(a);
    back["triggers"] = json!([{ "type": "started_by_hand" }]);
    store_draft(&t, b, &back).await;
    t.db.call(move |c| engine::publish(c, b, ADMIN, T0).map(drop))
        .await
        .unwrap();
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    let runs = "SELECT group_concat(workflow_id || ' ' || state, ', ' ORDER BY id) FROM runs";
    assert_eq!(
        t.sql_text(runs).await,
        format!("{a} done, {b} done, {a} refused")
    );
}

fn noting(next: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "Started", "next": next } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starting_someone_already_in_it_follows_re_entry() {
    let t = setup().await;
    let other = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "in" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "minutes": 60 }, "next": null } } }),
        )
        .await;
    t.live_workflow(starts(other)).await;
    let runs = format!("SELECT count(*) FROM runs WHERE workflow_id = {other}");
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "in", ADMIN, T0).await;
    t.drain(T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(t.sql_i64(&runs).await, 1);
    assert_eq!(
        t.sql_text("SELECT result FROM run_steps WHERE result LIKE 'They%'")
            .await,
        "They are already in it"
    );
    t.db.call(move |c| engine::set_switch(c, other, "reentry", true, ADMIN, T0).map(drop))
        .await
        .unwrap();
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    t.tag_at(bo, "in", ADMIN, T0).await;
    t.drain(T0).await;
    t.tag_at(bo, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(t.sql_i64(&runs).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_deal_does_not_start_a_workflow_already_in_the_chain() {
    let t = setup().await;
    t.sql("DELETE FROM workflows").await;
    let open = t
        .sql_i64("SELECT id FROM stages WHERE name = 'Talking'")
        .await;
    let adds = |trigger: Value| {
        json!({ "v": 2, "triggers": [trigger], "start": "a",
        "nodes": { "a": { "type": "create_deal", "title": "Next", "stageId": open, "ifOpen": "another" } } })
    };
    let a = t
        .live_workflow(adds(json!({ "type": "tag_added", "tag": "go" })))
        .await;
    let b = t
        .live_workflow(adds(json!({ "type": "deal_created" })))
        .await;
    // A's deal starts B; B's deal may not start B again or A.
    let mut both = adds(json!({ "type": "tag_added", "tag": "go" }));
    both["triggers"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "deal_created" }));
    store_draft(&t, a, &both).await;
    t.db.call(move |c| engine::publish(c, a, ADMIN, T0).map(drop))
        .await
        .unwrap();
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(
        t.sql_text("SELECT group_concat(workflow_id || ' ' || state, ', ' ORDER BY id) FROM runs")
            .await,
        format!("{a} done, {b} done, {a} refused")
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM deals").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_run_keeps_the_booking_and_a_booking_workflow_needs_one() {
    let t = setup().await;
    let reminder = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "booking_made" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "minutes": 60 }, "next": null } } }),
        )
        .await;
    t.live_workflow(starts(reminder)).await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(
        t.sql_text("SELECT result FROM run_steps WHERE result != '' LIMIT 1")
            .await,
        "It needs a booking"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {reminder}"
        ))
        .await,
        0
    );
    // From a run that has a booking, the started one has it too.
    let other = t.live_workflow(noting(Value::Null)).await;
    let first = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "booked" }], "start": "w",
            "nodes": { "w": { "type": "wait", "for": { "minutes": 1 }, "next": "a" },
                "a": { "type": "start_workflow", "workflowId": other } } }),
        )
        .await;
    t.tag_at(ada, "booked", ADMIN, T0).await;
    t.drain(T0).await;
    t.sql(&format!(
        "INSERT INTO booking_types (id, key, name, minutes, created_at, updated_at)
           VALUES (1, 'abcdefghijklmnopqrstuv', 'Visit', 30, 1, 1);
         INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, created_at, updated_at)
           VALUES ('booking', 1, 'sam@example.com', {ada}, {T0} + 86400000, {T0} + 90000000, 'staff', {T0}, {T0});
         UPDATE runs SET booking_id = last_insert_rowid() WHERE workflow_id = {first}"
    ))
    .await;
    t.drain(T0 + 120_000).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs r JOIN bookings b ON b.id = r.booking_id WHERE r.workflow_id = {other}"
        ))
        .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_win_counts_once_and_stays_when_its_pipeline_goes() {
    let t = setup().await;
    t.sql("DELETE FROM workflows").await;
    let sales = pipeline_id(&t, "Sales").await;
    let jobs = add_pipeline(&t, "Jobs").await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let id = deal(&t, ada, stage_in(&t, jobs, "New").await, T0).await;
    let (won, there) = (
        stage_in(&t, jobs, "Won").await,
        stage_in(&t, sales, "Won").await,
    );
    for stage in [won, there] {
        t.db.call(move |c| db::move_deal(c, id, stage, None, None, ADMIN, T0).map(drop))
            .await
            .unwrap();
    }
    let wins = async || {
        t.db.call(|c| highwest::report::numbers(c, T0))
            .await
            .unwrap()
            .this
            .won
    };
    assert_eq!(wins().await, 1);
    t.sql("UPDATE events SET data = json_remove(data, '$.fromKind', '$.toKind') WHERE type LIKE 'deal%'")
        .await;
    let (status, _) = t
        .page_post(&format!("{PIPELINES}/{jobs}/remove"), "admin", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(wins().await, 1);
}
