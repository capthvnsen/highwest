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
    db::migrate(&mut c, &path, &db::MIGRATIONS[..db::MIGRATIONS.len() - 1]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('Ada', 'manual', 1, 1);
         INSERT INTO deals (contact_id, title, stage_id, position, created_at, updated_at)
         VALUES (1, 'Roof', 2, 1024, 1, 1);",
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
            "SELECT d.title || ' ' || s.name || ' ' || p.name FROM deals d
             JOIN stages s ON s.id = d.stage_id JOIN pipelines p ON p.id = s.pipeline_id"
        ),
        "Roof Talking Sales"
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
        "Won Lost New"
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
    let board = t.page_of_admin(&format!("/pipeline?stage={won}")).await;
    assert!(board.contains(&format!("data-deal-id=\"{id}\"")), "{board}");

    // Not while it holds a deal, or a workflow names it.
    t.sql("DELETE FROM workflows").await;
    let remove = format!("{PIPELINES}/{jobs}/remove");
    refused(&t, &remove, "", "This pipeline has deals.").await;
    t.sql("DELETE FROM deals").await;
    let used = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "deal_created", "pipelineId": jobs }],
            "start": "a", "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    refused(&t, &remove, "", "A workflow uses this pipeline.").await;
    t.sql(&format!("DELETE FROM workflows WHERE id = {used}"))
        .await;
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
    let said = "SELECT result FROM run_steps WHERE node_id = 'a' AND result != '' ORDER BY rowid DESC LIMIT 1";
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
        format!("{a} done, {b} done, {a} done, {b} done, {a} refused")
    );
}
