//! C5 and C6: lines that join, and the steps Assign owner, Create deal and Wait until
//! something happens. A fake clock drives every timed test; nothing is sent.

use super::canvas::{self, add, browser_fields, post, save_step, step_form, store_draft};
use super::*;
use super::{past_run, trial};

/// One workflow's steps from `a`, version 2, started by hand.
fn two(nodes: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": nodes })
}

fn note(body: &str, next: Value) -> Value {
    json!({ "type": "add_note", "body": body, "next": next })
}

/// Waits two days for the tag "paid", then notes which way it went.
fn paid_or_not() -> Value {
    two(json!({
        "a": { "type": "wait", "event": { "type": "tag_added", "tag": "paid" }, "limit": { "days": 2 }, "happened": "b", "next": "c" },
        "b": note("paid", Value::Null),
        "c": note("not paid", Value::Null),
    }))
}

const KIM: &str = "kim@example.com";

async fn team() -> T {
    let t = setup().await;
    t.sql(&format!(
        "INSERT OR IGNORE INTO staff (email, name, last_seen_at) VALUES ('{KIM}', 'Kim Roe', 1)"
    ))
    .await;
    t
}

async fn by_hand(t: &T, workflow: i64, contact: i64, actor: &'static str, at: i64) -> i64 {
    t.db.call(
        move |c| match engine::start_by_hand(c, workflow, contact, actor, at)? {
            engine::HandStart::Started { run, .. } => Ok(run),
            _ => panic!("did not start"),
        },
    )
    .await
    .unwrap()
}

/// A new contact, their run of `workflow`, and everything due at T0 done.
async fn started(t: &T, workflow: i64) -> (i64, i64) {
    let n = t.sql_i64("SELECT count(*) FROM contacts").await;
    let contact = t.contact_at(&format!("j{n}@example.com"), ADMIN, T0).await;
    let run = by_hand(t, workflow, contact, ADMIN, T0).await;
    t.drain(T0).await;
    (run, contact)
}

/// The run's state, why it waits and its step.
async fn stands(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT state || ' ' || coalesce(waiting_for, '-') || ' ' || node_id FROM runs WHERE id = {run}"
    ))
    .await
}

/// Each step the run recorded: node, state, result and the line it left by.
async fn record(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(node_id || ' ' || state || ' ' || coalesce(result, '') || ' ' || coalesce(took, '-'), '; ' ORDER BY node_id), '')
         FROM run_steps WHERE run_id = {run}"
    ))
    .await
}

async fn notes(t: &T, contact: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(body, ', ' ORDER BY id), '') FROM notes WHERE contact_id = {contact}"
    ))
    .await
}

async fn problems(t: &T, def: Value) -> Vec<String> {
    let mut found: Vec<String> =
        t.db.call(move |c| engine::validate(c, &def))
            .await
            .unwrap()
            .into_iter()
            .map(|(node, message)| format!("{node}: {message}"))
            .collect();
    found.sort();
    found
}

async fn publish(t: &T, id: i64) -> (StatusCode, Value) {
    t.api_post(
        &format!("/api/workflows/{id}/publish"),
        &t.person("admin"),
        json!({}),
    )
    .await
}

async fn page(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

/// The "Join an existing step" form for the line `key` out of `after`, leading to `to`.
async fn join_form(t: &T, id: i64, after: &str, key: &str, to: &str) -> Vec<(String, String)> {
    let picker = page(
        t,
        "admin",
        &format!("/workflows/{id}?after={after}&key={key}"),
    )
    .await;
    browser_fields(&picker, &format!("name=\"to\" value=\"{to}\""))
}

// ---- C5: joins --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loop_is_refused_by_the_validator_the_publish_and_the_editor() {
    let t = team().await;
    let member = t.person("member");
    let if_yes = json!({ "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "c" });
    let round = two(json!({ "a": if_yes, "b": note("b", json!("c")), "c": note("c", json!("b")) }));
    assert_eq!(
        problems(&t, round.clone()).await,
        [
            "b: This step is part of a loop.",
            "c: This step is part of a loop."
        ]
    );
    let own = two(json!({ "a": note("a", json!("b")), "b": note("b", json!("b")) }));
    assert_eq!(problems(&t, own).await, ["b: This step is part of a loop."]);
    let back = two(json!({ "a": note("a", json!("b")), "b": note("b", json!("a")) }));
    assert_eq!(
        problems(&t, back).await,
        [
            "a: The first step can't follow another step.",
            "a: This step is part of a loop.",
            "b: This step is part of a loop.",
        ]
    );
    let id = review_workflow(&t, &member, "Round", round).await;
    assert_eq!(publish(&t, id).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    // The editor offers no loop, and refuses one that is sent anyway.
    let chain = two(
        json!({ "a": note("a", json!("b")), "b": note("b", json!("c")), "c": note("c", Value::Null) }),
    );
    store_draft(&t, id, &chain).await;
    let picker = page(&t, "member", &format!("/workflows/{id}?after=c&key=next")).await;
    assert!(!picker.contains("Join an existing step"), "{picker}");
    let panel = page(&t, "member", &format!("/workflows/{id}?step=b")).await;
    let then = &panel[panel
        .find("<select class=\"select\" name=\"next\"")
        .unwrap()..];
    let then = &then[..then.find("</select>").unwrap()];
    assert!(
        then.contains("value=\"c\"") && !then.contains("value=\"a\""),
        "{then}"
    );
    let before = review_draft(&t, id).await;
    let (status, _, said) = save_step(&t, &member, id, "c", &[("next", "b")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(said.contains("That would make a loop."), "{said}");
    let seen = canvas::draft_seen_of(&t, id).await;
    for (after, to, sentence) in [
        ("c", "b", "That would make a loop."),
        ("c", "c", "That would make a loop."),
        ("c", "a", "That would make a loop."),
        ("a", "c", "Only the end of a path can join another step."),
        ("c", "zz", "That step doesn&#39;t exist."),
    ] {
        let fields = [
            ("after", after),
            ("key", "next"),
            ("to", to),
            ("seen", &seen),
        ]
        .map(|(n, v)| (n.to_owned(), v.to_owned()));
        let (status, _, said) = post(&t, &member, &format!("/workflows/{id}/join"), &fields).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{after} {to}");
        let sentence = sentence.replace("&#39;", "'");
        assert!(
            said.contains(&sentence) || said.contains(&sentence.replace('\'', "&#39;")),
            "{sentence}: {said}"
        );
    }
    assert_eq!(review_draft(&t, id).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_branches_reach_a_joined_step_and_it_runs_once() {
    let t = team().await;
    let def = two(json!({
        "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "vip" }] }, "yes": "b", "no": "c" },
        "b": note("yes", json!("d")),
        "c": note("no", json!("d")),
        "d": note("both", Value::Null),
    }));
    assert_eq!(problems(&t, def.clone()).await, Vec::<String>::new());
    let id = t.live_workflow(def).await;
    let vip = t.contact_at("vip@example.com", ADMIN, T0).await;
    t.tag_at(vip, "vip", ADMIN, T0).await;
    let plain = t.contact_at("plain@example.com", ADMIN, T0).await;
    let first = by_hand(&t, id, vip, ADMIN, T0).await;
    let second = by_hand(&t, id, plain, ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(notes(&t, vip).await, "yes, both");
    assert_eq!(notes(&t, plain).await, "no, both");
    assert_eq!(
        record(&t, first).await,
        "a done yes yes; b done  next; d done  next"
    );
    assert_eq!(
        record(&t, second).await,
        "a done no no; c done  next; d done  next"
    );
    for run in [first, second] {
        assert_eq!(stands(&t, run).await, "done - d");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_1_stays_a_tree_until_a_draft_first_uses_something_new() {
    let t = team().await;
    let member = t.person("member");
    let tree = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": null },
        "b": note("b", Value::Null) } });
    // Version 1 still refuses what only version 2 may hold.
    let mut joined = tree.clone();
    joined["nodes"]["a"]["no"] = "b".into();
    assert_eq!(
        problems(&t, joined).await,
        ["b: Only one step can lead here."]
    );
    for new in [
        json!({ "type": "assign_owner", "owner": KIM, "next": null }),
        json!({ "type": "create_deal", "title": "T", "stageId": 1, "next": null }),
        paid_or_not()["nodes"]["a"].clone(),
    ] {
        let mut def = tree.clone();
        def["nodes"]["a"]["no"] = "c".into();
        def["nodes"]["c"] = new;
        def["nodes"]["c"]["happened"] = Value::Null;
        def["nodes"]["c"]["next"] = Value::Null;
        assert_eq!(problems(&t, def).await, ["c: This step needs version 2."]);
    }

    let id = review_workflow(&t, &member, "Tree", tree.clone()).await;
    // Ordinary edits leave it version 1.
    assert_eq!(
        save_step(&t, &member, id, "b", &[("body", "B")]).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        add(&t, &member, id, "b", "next", "add_tag").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(review_draft(&t, id).await["v"], 1);
    // Each new thing makes it version 2: a join from the picker, from "Then", a new step, a
    // wait for something.
    store_draft(&t, id, &tree).await;
    let fields = join_form(&t, id, "a", "no", "b").await;
    assert_eq!(
        post(&t, &member, &format!("/workflows/{id}/join"), &fields)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let draft = review_draft(&t, id).await;
    assert_eq!(
        (&draft["v"], &draft["nodes"]["a"]["no"]),
        (&json!(2), &json!("b"))
    );
    // Sent again, it is a stale page and nothing more.
    assert_eq!(
        post(&t, &member, &format!("/workflows/{id}/join"), &fields)
            .await
            .0,
        StatusCode::CONFLICT
    );
    for (node, changes) in [("a", &[("no", "b")][..]), ("a", &[("no", "")][..])] {
        store_draft(&t, id, &tree).await;
        assert_eq!(
            save_step(&t, &member, id, node, changes).await.0,
            StatusCode::SEE_OTHER
        );
        let expected = if changes[0].1.is_empty() { 1 } else { 2 };
        assert_eq!(review_draft(&t, id).await["v"], expected, "{changes:?}");
    }
    for kind in ["assign_owner", "create_deal"] {
        store_draft(&t, id, &tree).await;
        assert_eq!(
            add(&t, &member, id, "b", "next", kind).await,
            StatusCode::SEE_OTHER
        );
        assert_eq!(review_draft(&t, id).await["v"], 2, "{kind}");
    }
    store_draft(&t, id, &tree).await;
    assert_eq!(
        add(&t, &member, id, "b", "next", "wait").await,
        StatusCode::SEE_OTHER
    );
    let draft = review_draft(&t, id).await;
    assert_eq!(draft["v"], 1);
    let wait = draft["nodes"]["b"]["next"].as_str().unwrap().to_owned();
    assert_eq!(
        save_step(&t, &member, id, &wait, &[("waitKind", "event")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(review_draft(&t, id).await["v"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_started_before_the_upgrade_finishes_on_the_version_it_started_on() {
    let t = team().await;
    let member = t.person("member");
    let tree = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "wait", "for": { "days": 1 }, "next": "b" },
        "b": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "c", "no": "d" },
        "c": note("old", Value::Null),
        "d": note("shared", Value::Null) } });
    let id = t.live_workflow(tree).await;
    let (old, contact) = started(&t, id).await;
    assert_eq!(stands(&t, old).await, "waiting time a");
    // The new version joins both ways to one step.
    let fields = join_form(&t, id, "c", "next", "d").await;
    assert_eq!(
        post(&t, &member, &format!("/workflows/{id}/join"), &fields)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(publish(&t, id).await.0, StatusCode::OK);
    let (new, other) = started(&t, id).await;
    t.drain(T0 + DAY_MS).await;
    assert_eq!(notes(&t, contact).await, "old");
    assert_eq!(notes(&t, other).await, "old, shared");
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(v.number || json_extract(v.definition, '$.v'), ',' ORDER BY r.id)
             FROM runs r JOIN workflow_versions v ON v.id = r.version_id WHERE r.id IN ({old}, {new})"
        ))
        .await,
        "11,22"
    );
}

// ---- C6: the new steps ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assign_owner_and_create_deal_each_act_once_whatever_is_retried_or_crashes() {
    let t = team().await;
    let id = t
        .live_workflow(two(json!({
            "a": { "type": "assign_owner", "owner": KIM, "next": "b" },
            "b": { "type": "create_deal", "title": "Website", "valueCents": 125000, "stageId": 1, "next": "c" },
            "c": note("done", Value::Null),
        })))
        .await;
    let crash = |node: &str| {
        format!(
            "CREATE TRIGGER crash BEFORE INSERT ON run_steps WHEN NEW.node_id = '{node}' BEGIN SELECT RAISE(ABORT, 'crash'); END"
        )
    };
    t.sql(&crash("a")).await;
    let (run, contact) = started(&t, id).await;
    let owned =
        format!("SELECT count(*) FROM contacts WHERE id = {contact} AND owner_email = '{KIM}'");
    // A step that dies before it is recorded changed nothing.
    assert_eq!(t.sql_i64(&owned).await, 0);
    assert_eq!(stands(&t, run).await, "running - a");
    t.sql(&format!("DROP TRIGGER crash; {}", crash("b"))).await;
    t.drain(T0 + MIN_MS).await;
    assert_eq!(t.sql_i64(&owned).await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM deals").await, 0);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'deal_created'")
            .await,
        0
    );
    t.sql("DROP TRIGGER crash").await;
    t.drain(T0 + 2 * MIN_MS).await;
    assert_eq!(stands(&t, run).await, "done - c");
    let made = "SELECT group_concat(json_array(title, value_cents, currency, stage_id, owner_email)) FROM deals";
    let wanted = format!("[\"Website\",125000,\"USD\",1,\"{KIM}\"]");
    assert_eq!(t.sql_text(made).await, wanted);
    // Told to run a recorded step again, the run only follows what it did.
    for node in ["a", "b"] {
        t.sql(&format!(
            "UPDATE runs SET state = 'running', node_id = '{node}', due_at = {T0}, ended_at = NULL, end_reason = NULL WHERE id = {run}"
        ))
        .await;
        t.drain(T0 + 3 * MIN_MS).await;
        assert_eq!(stands(&t, run).await, "done - c");
    }
    assert_eq!(t.sql_text(made).await, wanted);
    assert_eq!(notes(&t, contact).await, "done");
    // The writes carry the run: the workflow's name, one step deeper than its start.
    assert_eq!(
        t.sql_text(
            "SELECT actor || ' ' || cause || ' ' || depth FROM events WHERE type = 'deal_created'"
        )
        .await,
        format!("workflow:{id} person 1")
    );
    // Again for the same contact: already theirs, and a second run makes its own deal.
    let again = by_hand(&t, id, contact, ADMIN, T0 + 4 * MIN_MS).await;
    t.drain(T0 + 4 * MIN_MS).await;
    assert!(
        record(&t, again)
            .await
            .starts_with("a skipped Already theirs next")
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM deals").await, 2);
    // A person and a stage that are gone are skipped, and the run goes on.
    t.sql(
        "INSERT INTO stages (id, name, position, kind) VALUES (90, 'Short lived', 9000.0, 'open')",
    )
    .await;
    let id = t
        .live_workflow(two(json!({
            "a": { "type": "assign_owner", "owner": KIM, "next": "b" },
            "b": { "type": "create_deal", "title": "T", "stageId": 90, "next": "c" },
            "c": note("done", Value::Null),
        })))
        .await;
    t.sql(&format!(
        "DELETE FROM stages WHERE id = 90; DELETE FROM staff WHERE email = '{KIM}'"
    ))
    .await;
    let (run, contact) = started(&t, id).await;
    assert_eq!(
        record(&t, run).await,
        "a skipped That person is gone next; b skipped The stage is gone next; c done  next"
    );
    assert_eq!(notes(&t, contact).await, "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_something_is_released_once_by_the_event_or_not_at_all() {
    let t = team().await;
    let id = t.live_workflow(paid_or_not()).await;
    let (run, contact) = started(&t, id).await;
    assert_eq!(stands(&t, run).await, "waiting time a");
    // A release that fails takes the event with it: neither the tag nor the move is kept.
    t.sql("CREATE TRIGGER crash BEFORE UPDATE ON run_steps WHEN NEW.result = 'It happened' BEGIN SELECT RAISE(ABORT, 'crash'); END").await;
    let failed =
        t.db.call(move |c| db::tag_contact(c, contact, "paid", true, ADMIN, T0 + 1))
            .await;
    assert!(failed.is_err());
    assert_eq!(t.tags(contact).await, Vec::<String>::new());
    assert_eq!(stands(&t, run).await, "waiting time a");
    t.sql("DROP TRIGGER crash").await;
    t.tag_at(contact, "paid", ADMIN, T0 + 2).await;
    assert_eq!(stands(&t, run).await, "running - b");
    // Added again before and after the scheduler gets there: nothing more.
    for at in [T0 + 3, T0 + 5] {
        t.db.call(move |c| db::tag_contact(c, contact, "paid", false, ADMIN, at))
            .await
            .unwrap();
        t.tag_at(contact, "paid", ADMIN, at).await;
        t.drain(at).await;
    }
    t.drain(T0 + 3 * DAY_MS).await;
    assert_eq!(
        record(&t, run).await,
        "a done It happened happened; b done  next"
    );
    assert_eq!(notes(&t, contact).await, "paid");
    // Told to run the released wait again, the run follows the line it took.
    t.sql(&format!(
        "UPDATE runs SET state = 'running', node_id = 'a', due_at = {T0}, ended_at = NULL, end_reason = NULL WHERE id = {run}"
    ))
    .await;
    t.drain(T0 + 3 * DAY_MS).await;
    assert_eq!(stands(&t, run).await, "done - b");
    assert_eq!(notes(&t, contact).await, "paid");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_releases_only_its_own_contacts_waits_and_only_ones_after_they_arrive() {
    let t = team().await;
    let id = t.live_workflow(paid_or_not()).await;
    // The tag was on before the run got there: that does not count.
    let early = t.contact_at("early@example.com", ADMIN, T0).await;
    t.tag_at(early, "paid", ADMIN, T0).await;
    let first = by_hand(&t, id, early, ADMIN, T0).await;
    t.drain(T0).await;
    let (second, other) = started(&t, id).await;
    let (third, paying) = started(&t, id).await;
    t.tag_at(paying, "unpaid", ADMIN, T0 + 1).await;
    assert_eq!(stands(&t, third).await, "waiting time a");
    t.tag_at(paying, "paid", ADMIN, T0 + 2).await;
    assert_eq!(stands(&t, third).await, "running - b");
    for run in [first, second] {
        assert_eq!(stands(&t, run).await, "waiting time a");
    }
    t.drain(T0 + 2).await;
    // The others give up at their limit, not a moment before.
    t.drain(T0 + 2 * DAY_MS - 1).await;
    assert_eq!(stands(&t, second).await, "waiting time a");
    // At the limit it has run out, whether or not the scheduler has been round.
    t.tag_at(other, "paid", ADMIN, T0 + 2 * DAY_MS).await;
    assert_eq!(stands(&t, second).await, "waiting time a");
    t.drain(T0 + 2 * DAY_MS).await;
    for (run, contact) in [(first, early), (second, other)] {
        assert_eq!(record(&t, run).await, "a done  next; c done  next");
        assert_eq!(notes(&t, contact).await, "not paid");
    }
    assert_eq!(notes(&t, paying).await, "paid");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_deal_and_a_sent_form_release_the_waits_that_name_them() {
    let t = team().await;
    let wait = |event: Value| {
        two(json!({
            "a": { "type": "wait", "event": event, "limit": { "days": 2 }, "happened": "b", "next": null },
            "b": note("it", Value::Null) }))
    };
    t.sql("INSERT INTO forms (id, key, name, fields, created_at, updated_at) VALUES (7, 'AAAAAAAAAAAAAAAAAAAAAA', 'Contact us', '{}', 1, 1)")
        .await;
    let moved = t
        .live_workflow(wait(json!({ "type": "deal_moved", "stageId": 3 })))
        .await;
    let sent = t
        .live_workflow(wait(json!({ "type": "form_submitted", "formId": 7 })))
        .await;
    let (on_deal, contact) = started(&t, moved).await;
    let on_form = by_hand(&t, sent, contact, ADMIN, T0).await;
    t.drain(T0).await;
    let emit = |kind: &'static str, data: Value, actor: &'static str| {
        t.db.call(move |c| {
            db::event(
                c,
                kind,
                contact,
                None,
                data.to_string(),
                &db::Origin::of(actor),
                T0 + 1,
            )
        })
    };
    emit("deal_moved", json!({ "toStage": 2 }), ADMIN)
        .await
        .unwrap();
    emit("form_submitted", json!({ "formId": 8 }), "form:8")
        .await
        .unwrap();
    for run in [on_deal, on_form] {
        assert_eq!(stands(&t, run).await, "waiting time a");
    }
    // The real writes: a deal added elsewhere and moved there.
    t.sql(&format!("INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at) VALUES ({contact}, 'D', 0, 'USD', 1, 1.0, 1, 1)")).await;
    t.db.call(move |c| {
        let tx = c.unchecked_transaction()?;
        db::move_deal_in(&tx, 1, 3, None, None, &db::Origin::of(ADMIN), T0 + 2)?;
        tx.commit()
    })
    .await
    .unwrap();
    assert_eq!(stands(&t, on_deal).await, "running - b");
    assert_eq!(stands(&t, on_form).await, "waiting time a");
    emit("form_submitted", json!({ "formId": 7 }), "form:7")
        .await
        .unwrap();
    assert_eq!(stands(&t, on_form).await, "running - b");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_that_ends_a_wait_does_not_also_start_that_workflow_again() {
    let t = team().await;
    let mut def = two(
        json!({ "a": { "type": "wait", "event": { "type": "tag_added", "tag": "go" }, "limit": { "days": 2 }, "happened": null, "next": null } }),
    );
    def["triggers"] = json!([{ "type": "tag_added", "tag": "go" }]);
    let id = t.live_workflow(def).await;
    let contact = t.contact_at("go@example.com", ADMIN, T0).await;
    let runs = "SELECT count(*) FROM runs";
    t.tag_at(contact, "go", ADMIN, T0).await;
    t.drain(T0).await;
    for (at, wanted) in [(T0 + 1, 1), (T0 + 2, 2)] {
        t.db.call(move |c| db::tag_contact(c, contact, "go", false, ADMIN, at))
            .await
            .unwrap();
        t.tag_at(contact, "go", ADMIN, at).await;
        assert_eq!(t.sql_i64(runs).await, wanted, "{at} {id}");
        t.drain(at).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_from_an_agent_or_an_unknown_actor_makes_a_run_wait_for_approval() {
    let t = team().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    let mut def = paid_or_not();
    def["nodes"]["b"] =
        json!({ "type": "send_email", "subject": "Thanks", "body": "Thanks", "next": "d" });
    def["nodes"]["d"] =
        json!({ "type": "send_email", "subject": "More", "body": "More", "next": null });
    let id = t.live_workflow(def).await;
    // (who started it, who added the tag, the run's cause after, the messages' state and why)
    for (starter, tagger, cause, wanted) in [
        (ADMIN, ADMIN, "person", "queued -"),
        (ADMIN, "agent:a1", "agent", "waiting -"),
        (ADMIN, "form:1", "form", "queued -"),
        (ADMIN, "something:1", "system", "waiting -"),
        ("agent:a1", ADMIN, "agent", "waiting agent"),
        ("agent:a1", "form:1", "agent", "waiting agent"),
        ("form:1", ADMIN, "form", "queued -"),
        ("form:1", "something:1", "form", "waiting form"),
        ("form:1", "agent:a1", "agent", "waiting agent"),
    ] {
        let n = t.sql_i64("SELECT count(*) FROM contacts").await;
        let contact = t.contact_at(&format!("s{n}@example.com"), ADMIN, T0).await;
        let run = if starter.starts_with("form:") {
            // No form starts a run by hand: the same run, held as a form's.
            let run = by_hand(&t, id, contact, ADMIN, T0).await;
            t.sql(&format!("UPDATE runs SET cause = 'form' WHERE id = {run}; UPDATE events SET cause = 'form', actor = 'form:1' WHERE id = (SELECT event_id FROM runs WHERE id = {run})")).await;
            run
        } else {
            by_hand(&t, id, contact, starter, T0).await
        };
        t.drain(T0).await;
        t.tag_at(contact, "paid", tagger, T0 + 1).await;
        // However much later a person touches the contact, the run stays as strict.
        t.drain(T0 + 1).await;
        if wanted.starts_with("waiting") {
            let message = t
                .sql_i64(&format!("SELECT id FROM messages WHERE run_id = {run}"))
                .await;
            assert_eq!(
                t.sql_text(&format!("SELECT state || ' ' || coalesce(waiting_reason, '-') FROM messages WHERE id = {message}")).await,
                wanted,
                "{starter} {tagger}"
            );
            assert_eq!(
                stands(&t, run).await,
                "waiting person b",
                "{starter} {tagger}"
            );
        } else {
            assert_eq!(
                t.sql_text(&format!("SELECT group_concat(state || ' ' || coalesce(waiting_reason, '-'), ', ') FROM messages WHERE run_id = {run}")).await,
                "queued -, queued -"
            );
        }
        assert_eq!(
            t.sql_text(&format!("SELECT cause FROM runs WHERE id = {run}"))
                .await,
            cause,
            "{starter} {tagger}"
        );
    }
    // Today never blames an address no agent wrote, and the run still says who started it.
    let today = page(&t, "admin", "/today").await;
    assert!(today.contains("Waiting for you"), "{today}");
    assert!(!today.contains("To an address an agent wrote"), "{today}");
    let stricter = t
        .sql_i64("SELECT min(r.id) FROM runs r WHERE r.cause = 'form'")
        .await;
    let run = page(&t, "member", &format!("/runs/{stricter}")).await;
    assert!(run.contains("Started by hand"), "{run}");
}

// ---- Built, read and tried without page script ------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_new_steps_and_a_join_are_built_and_read_with_links_and_forms_alone() {
    let t = team().await;
    let member = t.person("member");
    let id = review_workflow(
        &t,
        &member,
        "Built",
        two(json!({ "a": note("start", Value::Null) })),
    )
    .await;
    let id_of = |draft: Value, from: &str, key: &str| {
        draft["nodes"][from][key].as_str().unwrap().to_owned()
    };
    // Assign owner, then Create deal, then a wait for a tag.
    assert_eq!(
        add(&t, &member, id, "a", "next", "assign_owner").await,
        StatusCode::SEE_OTHER
    );
    let owner = id_of(review_draft(&t, id).await, "a", "next");
    let panel = page(&t, "member", &format!("/workflows/{id}?step={owner}")).await;
    assert!(
        panel.contains("Pick who owns them.") && panel.contains("Kim Roe"),
        "{panel}"
    );
    assert_eq!(
        save_step(&t, &member, id, &owner, &[("owner", KIM)])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        add(&t, &member, id, &owner, "next", "create_deal").await,
        StatusCode::SEE_OTHER
    );
    let deal = id_of(review_draft(&t, id).await, &owner, "next");
    assert!(review_draft(&t, id).await["nodes"][&deal]["currency"].is_null());
    for (value, sentence) in [
        ("lots", "Type a number, like 1200."),
        ("-5", "Type a number, like 1200."),
        ("99999999999", "Type a number, like 1200."),
    ] {
        let (status, _, said) = save_step(&t, &member, id, &deal, &[("value", value)]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert!(said.contains(sentence), "{value} {said}");
    }
    let fields = [
        ("title", "Website"),
        ("value", "1,250.50"),
        ("stageId", "2"),
    ];
    assert_eq!(
        save_step(&t, &member, id, &deal, &fields).await.0,
        StatusCode::SEE_OTHER
    );
    let saved = review_draft(&t, id).await["nodes"][&deal].clone();
    assert_eq!(
        saved,
        json!({ "type": "create_deal", "title": "Website", "valueCents": 125050, "stageId": 2, "next": null })
    );
    assert_eq!(
        add(&t, &member, id, &deal, "next", "wait").await,
        StatusCode::SEE_OTHER
    );
    let wait = id_of(review_draft(&t, id).await, &deal, "next");
    let fields = [
        ("waitKind", "event"),
        ("waitValue", "2"),
        ("waitUnit", "days"),
    ];
    assert_eq!(
        save_step(&t, &member, id, &wait, &fields).await.0,
        StatusCode::SEE_OTHER
    );
    let panel = page(&t, "member", &format!("/workflows/{id}?step={wait}")).await;
    for says in [
        "Go straight on if they already have it",
        "If it happens",
        "If time runs out",
        "Name the tag.",
    ] {
        assert!(panel.contains(says), "{says}: {panel}");
    }
    assert_eq!(
        save_step(&t, &member, id, &wait, &[("tag", "paid")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        add(&t, &member, id, &wait, "happened", "add_tag").await,
        StatusCode::SEE_OTHER
    );
    let tagged = id_of(review_draft(&t, id).await, &wait, "happened");
    assert_eq!(
        save_step(&t, &member, id, &tagged, &[("tag", "won")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    // Leaving the wait would strand the step under "If it happens".
    let (status, _, said) = save_step(&t, &member, id, &wait, &[("waitKind", "for")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        said.contains("Remove the steps under \u{201c}If it happens\u{201d} first."),
        "{said}"
    );
    // "Time ran out" goes on to the same step: the picker's last group.
    let picker = page(
        &t,
        "member",
        &format!("/workflows/{id}?after={wait}&key=next"),
    )
    .await;
    assert!(picker.contains("Join an existing step"), "{picker}");
    assert!(
        !picker.contains(&format!("name=\"to\" value=\"{owner}\"")),
        "{picker}"
    );
    let fields = join_form(&t, id, &wait, "next", &tagged).await;
    assert_eq!(
        post(&t, &member, &format!("/workflows/{id}/join"), &fields)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    // What a save sends unedited changes nothing.
    let before = review_draft(&t, id).await;
    for node in [&owner, &deal, &wait, &tagged] {
        let fields = step_form(&t, &member, id, node).await;
        assert_eq!(
            post(&t, &member, &format!("/workflows/{id}/step"), &fields)
                .await
                .0,
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(review_draft(&t, id).await, before);

    let reader = page(&t, "viewer", &format!("/workflows/{id}?view=list")).await;
    let list = &reader[reader.find("<ol class=\"flow-list").unwrap()..];
    for says in [
        "Assign owner: Kim Roe",
        "Create opportunity: Talking, Website",
        "Wait up to 2 days for tag paid, now or later",
        "It happened: goes to step 5",
        "Time ran out: goes to step 5",
        "Add a tag: won",
    ] {
        assert!(list.contains(says), "{says}: {list}");
    }
    let changes = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(
        changes.contains("Wait up to 2 days for tag paid, now or later"),
        "{changes}"
    );
    let fields = browser_fields(&changes, "name=\"seen\"");
    assert_eq!(
        post(
            &t,
            &t.person("admin"),
            &format!("/workflows/{id}/publish"),
            &fields
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    // A changed setting reads in words on the next publish page.
    assert_eq!(
        save_step(&t, &member, id, &deal, &[("value", "10")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        save_step(&t, &member, id, &wait, &[("event", "booking_made")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let changes = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    for says in [
        "Value changed from USD 1,250.50 to USD 10.00",
        "Waits for changed from tag paid, now or later to any booking",
    ] {
        assert!(changes.contains(says), "{says}: {changes}");
    }
    assert!(!changes.contains("Links in this draft"), "{changes}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testing_a_joined_workflow_walks_the_new_steps_and_writes_and_sends_nothing() {
    let (t, fake, ada) = trial::ready().await;
    let tok = t.person("admin");
    let id = review_workflow(
        &t,
        &tok,
        "Tried",
        two(json!({
            "a": { "type": "assign_owner", "owner": KIM, "next": "b" },
            "b": { "type": "create_deal", "title": "Website", "stageId": 2, "next": "c" },
            "c": { "type": "wait", "event": { "type": "tag_added", "tag": "paid" }, "limit": { "days": 2 }, "happened": "d", "next": "d" },
            "d": note("done", Value::Null) })),
    )
    .await;
    t.sql(&format!(
        "INSERT OR IGNORE INTO staff (email, name, last_seen_at) VALUES ('{KIM}', 'Kim Roe', 1)"
    ))
    .await;
    let path = format!("/workflows/{id}?panel=test&contact={ada}");
    let first = trial::untouched(&t, &fake, &tok, &path).await;
    for says in [
        "Would make Kim Roe their owner.",
        "Would create the opportunity \u{201c}Website\u{201d} in Talking.",
        "Would wait for tag paid, at most 2 days. Shown: time runs out.",
        "Show the other path",
    ] {
        assert!(first.contains(says), "{says}: {first}");
    }
    let other = canvas::link(&first, "Show the other path");
    let second = trial::untouched(&t, &fake, &tok, &other).await;
    assert!(
        second.contains("Would wait for tag paid, at most 2 days. Shown: it happens."),
        "{second}"
    );
    // The same test as a tool names the owner and the stage, and takes the wait either way.
    let (key, _) = t.key("Assistant", true, false).await;
    for (replied, says) in [(json!([]), "time runs out"), (json!(["c"]), "it happens")] {
        let told = t
            .done(
                &key,
                "test_workflow",
                json!({ "workflowId": id, "contactId": ada, "replied": replied }),
            )
            .await
            .to_string();
        for says in ["Would make Kim Roe their owner.", "in Talking.", says] {
            assert!(told.contains(says), "{says}: {told}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_run_draws_the_new_steps_and_the_way_it_took_into_a_join() {
    let t = team().await;
    let id = t
        .live_workflow(two(json!({
            "a": { "type": "assign_owner", "owner": KIM, "next": "b" },
            "b": { "type": "create_deal", "title": "Website", "stageId": 1, "next": "c" },
            "c": { "type": "wait", "event": { "type": "tag_added", "tag": "paid" }, "limit": { "days": 2 }, "happened": "d", "next": "d" },
            "d": note("done", Value::Null) })))
        .await;
    let (run, contact) = started(&t, id).await;
    let waiting = past_run::run_page(&t, run).await;
    assert!(
        waiting.contains("Waiting for it to happen until "),
        "{waiting}"
    );
    t.tag_at(contact, "paid", ADMIN, T0 + 1).await;
    t.drain(T0 + 1).await;
    let done = past_run::run_page(&t, run).await;
    for says in [
        "Assign owner: Kim Roe",
        "Assigned the owner",
        "Create opportunity: New, Website",
        "Created the opportunity",
        "Wait up to 2 days for tag paid",
        "It happened",
    ] {
        assert!(done.contains(says), "{says}: {done}");
    }
    assert!(done.contains("<svg"), "{done}");
    let (run, _) = started(&t, id).await;
    t.drain(T0 + 2 * DAY_MS).await;
    let out = past_run::run_page(&t, run).await;
    assert!(out.contains("Time ran out"), "{out}");
}

// ---- Through the API and MCP ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_draft_tools_write_and_read_every_new_step_through_the_api_and_mcp() {
    let t = team().await;
    let (key, _) = t.key("Assistant", true, false).await;
    let offered = json!(t.offered(&key).await).to_string();
    for says in [
        "assign_owner",
        "create_deal",
        "booking_made",
        "happened",
        "valueCents",
    ] {
        assert!(offered.contains(says), "{says}");
    }
    let schema: Value = serde_json::from_str(include_str!("../../src/tool_schemas.json")).unwrap();
    let def = two(json!({
        "a": { "type": "assign_owner", "owner": KIM, "next": "b" },
        "b": { "type": "create_deal", "title": "Website", "valueCents": 500, "currency": "USD", "stageId": 1, "next": "c" },
        "c": { "type": "wait", "event": { "type": "form_submitted" }, "limit": { "hours": 2 }, "happened": "d", "next": "e" },
        "d": { "type": "wait", "event": { "type": "deal_moved", "stageId": 2 }, "limit": { "days": 1 }, "happened": null, "next": "e" },
        "e": { "type": "wait", "event": { "type": "booking_made" }, "limit": { "days": 1 }, "happened": null, "next": null } }));
    // MCP writes it as a draft and reads the same thing back.
    let made = t
        .done(
            &key,
            "save_workflow_draft",
            json!({ "name": "Built", "definition": def }),
        )
        .await;
    assert_eq!(
        made["workflow"]["untrusted"]["problems"],
        json!([]),
        "{made}"
    );
    let id = made["workflow"]["id"].as_i64().unwrap();
    let read = t
        .done(&key, "view_workflow", json!({ "workflowId": id }))
        .await;
    assert_eq!(read["workflow"]["untrusted"]["draft"], def, "{read}");
    // So does the API, and a person can publish what it built.
    let admin = t.person("admin");
    let made = review_workflow(&t, &admin, "Again", def.clone()).await;
    let (status, read) = t.api_get(&format!("/api/workflows/{made}"), &admin).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert!(read.to_string().contains("\"booking_made\""), "{read}");
    assert_eq!(review_draft(&t, made).await, def);
    assert_eq!(publish(&t, id).await.0, StatusCode::OK);
    // Each example in the schema is one the engine accepts.
    let mut examples = Vec::new();
    find(&schema, &mut examples);
    assert!(examples.len() >= 2, "{examples:?}");
    for example in examples {
        assert_eq!(
            problems(&t, example.clone()).await,
            Vec::<String>::new(),
            "{example}"
        );
    }
}

/// Every workflow definition among the schema file's examples.
fn find(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(o) => {
            if let Some(rows) = o.get("examples").and_then(Value::as_array) {
                out.extend(rows.iter().filter(|e| e["nodes"].is_object()).cloned());
            }
            o.values().for_each(|v| find(v, out));
        }
        Value::Array(rows) => rows.iter().for_each(|v| find(v, out)),
        _ => {}
    }
}

/// An event looks only at its own contact's timed waits, however many runs there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finding_the_waits_an_event_may_release_uses_an_index() {
    let t = setup().await;
    let plan: String = t
        .db
        .call(|c| {
            c.query_row(
                "EXPLAIN QUERY PLAN SELECT id, workflow_id, version_id, node_id FROM runs
                 WHERE contact_id = ?1 AND state = 'waiting' AND waiting_for = 'time' AND due_at > ?2
                 ORDER BY id",
                [1, 1],
                |r| r.get(3),
            )
        })
        .await
        .unwrap();
    assert!(
        plan.contains("USING INDEX runs_waiting_event (contact_id=?)"),
        "{plan}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_releases_only_waits_for_its_kind_of_booking() {
    let t = setup().await;
    let intro = super::calendar::team_with(&t, "sam@example.com").await;
    t.sql(&format!(
        "CREATE TEMP TABLE other AS SELECT * FROM booking_types WHERE id = {intro};
         UPDATE other SET id = 90, name = 'Other', key = 'BBBBBBBBBBBBBBBBBBBBBB';
         INSERT INTO booking_types SELECT * FROM other;
         DROP TABLE other"
    ))
    .await;
    let wait = |event: Value| {
        two(
            json!({ "a": { "type": "wait", "event": event, "limit": { "days": 30 }, "happened": null, "next": null } }),
        )
    };
    let this = t
        .live_workflow(wait(json!({ "type": "booking_made", "typeId": intro })))
        .await;
    let other = t
        .live_workflow(wait(json!({ "type": "booking_made", "typeId": 90 })))
        .await;
    let any = t
        .live_workflow(wait(json!({ "type": "booking_made" })))
        .await;
    let now = highwest::now_ms();
    let contact = t.contact_at("book@example.com", ADMIN, now).await;
    let mut runs = Vec::new();
    for workflow in [this, other, any] {
        runs.push(by_hand(&t, workflow, contact, ADMIN, now).await);
    }
    t.drain(now).await;
    let day = super::calendar::day(3);
    t.db.call(move |c| {
        let start = highwest::calendar::clock(day, 600, &jiff::tz::TimeZone::UTC).unwrap();
        let ask = highwest::calendar::Request {
            type_id: intro,
            person: None,
            start,
            customer: highwest::calendar::Customer::Existing(contact),
            key: "join-test-request-0001".into(),
            email_customer: true,
        };
        let made = highwest::calendar::book(c, &ask, ADMIN, now + 1, &Default::default())?;
        assert!(made.is_ok(), "{:?}", made.err().map(|why| why.message));
        Ok(())
    })
    .await
    .unwrap();
    for (run, wanted) in runs.iter().zip(["done", "waiting", "done"]) {
        assert!(stands(&t, *run).await.starts_with(wanted), "{run} {wanted}");
    }
    // From the public page it is a stranger's doing, and the run it releases is held so.
    let again = by_hand(&t, this, contact, ADMIN, now + 2).await;
    t.drain(now + 2).await;
    t.db.call(move |c| {
        let start = highwest::calendar::clock(day, 720, &jiff::tz::TimeZone::UTC).unwrap();
        let ask = highwest::calendar::Request {
            type_id: intro,
            person: None,
            start,
            customer: highwest::calendar::Customer::Visitor {
                notes: String::new(),
                name: "Ada".into(),
                email: "book@example.com".into(),
                phone: String::new(),
                consent: false,
                zone: "UTC".into(),
            },
            key: "join-test-request-0002".into(),
            email_customer: true,
        };
        let actor = highwest::calendar::visitor_actor(intro);
        let made = highwest::calendar::book(c, &ask, &actor, now + 2, &Default::default())?;
        assert!(made.is_ok(), "{:?}", made.err().map(|why| why.message));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state || ' ' || cause FROM runs WHERE id = {again}"
        ))
        .await,
        "done form"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_new_steps_may_not_say_stops_publishing() {
    let t = team().await;
    let wait = |extra: Value| {
        let mut n = json!({ "type": "wait", "event": { "type": "booking_made" }, "limit": { "days": 1 }, "happened": null, "next": null });
        n.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        n
    };
    let deal = |extra: Value| {
        let mut n = json!({ "type": "create_deal", "title": "T", "stageId": 1, "next": null });
        n.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        n
    };
    for (node, says) in [
        (
            wait(json!({ "for": { "days": 1 } })),
            "Pick one kind of wait.",
        ),
        (
            wait(json!({ "reply": { "days": 1 } })),
            "Pick one kind of wait.",
        ),
        (
            wait(json!({ "event": { "type": "contact_added" } })),
            "Pick what to wait for.",
        ),
        (
            wait(json!({ "event": { "type": "tag_added", "tag": " " } })),
            "Name the tag.",
        ),
        (
            wait(json!({ "event": { "type": "booking_made", "typeId": 999 } })),
            "That booking type doesn't exist.",
        ),
        (
            wait(json!({ "limit": null })),
            "Wait between a minute and a year.",
        ),
        (
            wait(json!({ "limit": { "days": 366 } })),
            "Wait between a minute and a year.",
        ),
        (
            json!({ "type": "assign_owner", "owner": "nobody@example.com", "next": null }),
            "Pick who owns them.",
        ),
        (
            json!({ "type": "assign_owner", "owner": "", "next": null }),
            "Pick who owns them.",
        ),
        (deal(json!({ "title": "" })), "Add a title."),
        (
            deal(json!({ "valueCents": -1 })),
            "Type a smaller value, or leave it empty.",
        ),
        (
            deal(json!({ "valueCents": 1_000_000_000_000_i64 })),
            "Type a smaller value, or leave it empty.",
        ),
        (
            deal(json!({ "currency": "EUR" })),
            "Deals are in US dollars. Save this step.",
        ),
        (deal(json!({ "stageId": 999 })), "Pick a stage."),
    ] {
        assert_eq!(
            problems(&t, two(json!({ "a": node }))).await,
            [format!("a: {says}")],
            "{node}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_address_still_says_so_and_a_gone_owner_does_not_stop_a_deal() {
    let t = team().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    let mut def = paid_or_not();
    def["nodes"]["b"] =
        json!({ "type": "send_email", "subject": "Thanks", "body": "Thanks", "next": "d" });
    def["nodes"]["d"] = json!({ "type": "create_deal", "title": "T", "stageId": 1, "next": null });
    let id = t.live_workflow(def).await;
    let contact = t.contact_at("wrote@example.com", "agent:a1", T0).await;
    t.sql(&format!(
        "UPDATE contacts SET owner_email = 'gone@example.com' WHERE id = {contact}"
    ))
    .await;
    let run = by_hand(&t, id, contact, ADMIN, T0).await;
    t.drain(T0).await;
    t.tag_at(contact, "paid", "agent:a1", T0 + 1).await;
    t.drain(T0 + 1).await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state || ' ' || waiting_reason FROM messages WHERE run_id = {run}"
        ))
        .await,
        "waiting agent"
    );
    // The other way through, to the deal.
    t.sql(&format!(
        "UPDATE runs SET state = 'done', ended_at = 1, due_at = NULL, waiting_for = NULL WHERE id = {run}"
    ))
    .await;
    let run = by_hand(&t, id, contact, ADMIN, T0 + 2).await;
    t.sql(&format!("UPDATE runs SET node_id = 'd' WHERE id = {run}"))
        .await;
    t.drain(T0 + 2).await;
    assert!(
        record(&t, run).await.starts_with("d done "),
        "{}",
        record(&t, run).await
    );
    assert_eq!(
        t.sql_text("SELECT coalesce(owner_email, '-') FROM deals")
            .await,
        "-"
    );
}
