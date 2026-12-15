//! The third walk, its second half: what building a workflow, reading what happened and the
//! settings pages left unsaid. The page scripts' share is in tests/pages.

use super::canvas::{add, link, post, save_step, store_draft};
use super::*;
use highwest::engine;

async fn page(t: &T, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

/// A draft, whatever it still lacks.
async fn draft(t: &T, def: Value) -> i64 {
    t.db.call(move |c| Ok(engine::create(c, "Test", &def, ADMIN, T0)?.0))
        .await
        .unwrap()
}

fn by_hand(start: &str, nodes: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": start, "nodes": nodes })
}

fn between<'a>(page: &'a str, from: &str, to: &str) -> &'a str {
    let at = page
        .find(from)
        .unwrap_or_else(|| panic!("no {from}: {page}"));
    &page[at..at + page[at..].find(to).unwrap()]
}

/// Finding 4: the sender looked before the workflow had made the message, then slept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflows_message_goes_at_once_not_at_the_senders_next_look() {
    let (t, fake) = mail_setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
        "nodes": { "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": null } } }),
    )
    .await;
    engine::spawn(
        t.db.clone(),
        t.state.wake.clone(),
        t.state.after_tick(),
        t.state.outbox.clone(),
    );
    highwest::send::spawn(t.state.clone());
    // The sender has looked, found nothing and gone to sleep.
    tokio::time::sleep(Duration::from_secs(1)).await;
    t.contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    // Only the scheduler is told, as when its own pass makes the message.
    t.state.wake.notify_one();
    eventually("the email goes", async || !fake.sends().is_empty()).await;
}

/// Findings 5 and 6.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_boxes_have_room_and_say_what_fills_them() {
    let t = setup().await;
    let nodes = json!({
        "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": "b" },
        "b": { "type": "send_text", "body": "Hello", "next": null } });
    let id = draft(&t, by_hand("a", nodes.clone())).await;
    for step in ["a", "b"] {
        let panel = page(&t, &format!("/workflows/{id}?step={step}")).await;
        assert!(
            panel.contains("<textarea class=\"textarea\" rows=\"6\" name=\"body\""),
            "{panel}"
        );
        assert!(
            panel.contains("Values you can use: {first_name} {last_name}")
                && !panel.contains("{booking_time}"),
            "{panel}"
        );
    }
    // A booking's time only where a booking starts it.
    let booked = json!({ "v": 2, "triggers": [{ "type": "booking_made" }], "start": "a",
        "nodes": nodes });
    let id = draft(&t, booked).await;
    assert!(
        page(&t, &format!("/workflows/{id}?step=a"))
            .await
            .contains("{booking_time}")
    );
}

/// Findings 7 and 23.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_changes_shows_the_words_and_every_trigger() {
    let t = setup().await;
    let def = json!({ "v": 2, "start": "a",
        "triggers": [{ "type": "started_by_hand" }, { "type": "contact_added" }],
        "nodes": {
            "a": { "type": "send_email", "subject": "Your cake", "body": "It is nearly ready.", "next": "b" },
            "b": { "type": "send_text", "body": "Come and get it", "next": null } } });
    let id = draft(&t, def).await;
    let publish = page(&t, &format!("/workflows/{id}/publish")).await;
    for words in [
        "Subject: Your cake",
        "It is nearly ready.",
        "Come and get it",
        "Started by hand",
        "Contact added",
    ] {
        assert!(publish.contains(words), "{words}: {publish}");
    }
    assert_eq!(publish.matches("Starts on").count(), 1, "{publish}");
    assert!(publish.contains(") or Contact added"), "{publish}");
    // A problem sits in the notice, not in a second red box inside it.
    let id = draft(
        &t,
        json!({ "v": 2, "triggers": [], "start": null, "nodes": {} }),
    )
    .await;
    let publish = page(&t, &format!("/workflows/{id}/publish")).await;
    let notice = between(&publish, "notice-bad", "diff-actions");
    assert!(
        notice.contains("can't be published yet") || notice.contains("can&#39;t be published yet"),
        "{publish}"
    );
    assert!(!notice.contains("step-problem"), "{publish}");
}

/// Finding 9: the deal form's own reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_deal_takes_money_written_as_people_write_it() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = draft(&t, by_hand("a", json!({ "a": { "type": "stop" } }))).await;
    assert_eq!(
        add(&t, &admin, id, "", "start", "create_deal").await,
        StatusCode::SEE_OTHER
    );
    let step = review_draft(&t, id).await["start"]
        .as_str()
        .unwrap()
        .to_owned();
    let value = async |typed: &str| {
        let (status, _, said) = save_step(&t, &admin, id, &step, &[("value", typed)]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{typed}: {said}");
        review_draft(&t, id).await["nodes"][&step]["value"].clone()
    };
    assert_eq!(value("$1,200").await, value("1200").await);
}

/// Finding 13: a failed run is on Today for a day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_reaches_today() {
    let t = setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 2 }, "next": null } } }),
    )
    .await;
    t.contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.drain(highwest::now_ms()).await;
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let line = format!("href=\"/runs/{run}\"");
    assert!(
        !page(&t, "/today")
            .await
            .contains("This run needs attention")
    );
    t.sql(&format!(
        "UPDATE runs SET state = 'failed', due_at = NULL, ended_at = {}",
        highwest::now_ms()
    ))
    .await;
    let today = page(&t, "/today").await;
    assert!(
        today.contains("This run needs attention") && today.contains(&line),
        "{today}"
    );
    // Once, and not for ever.
    assert_eq!(today.matches("This run needs attention").count(), 1);
    t.sql("UPDATE runs SET ended_at = 1").await;
    assert!(
        !page(&t, "/today")
            .await
            .contains("This run needs attention")
    );
}

/// Finding 15: nothing is told off before anything is typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trigger_just_added_and_a_wait_just_switched_are_not_told_off() {
    let t = setup().await;
    let admin = t.person("admin");
    let nodes = json!({ "a": { "type": "wait", "until": "", "next": null } });
    let id = draft(&t, by_hand("a", nodes)).await;
    let adding = link(&page(&t, &format!("/workflows/{id}")).await, "Add trigger");
    let fields = super::canvas::browser_fields(&page(&t, &adding).await, "value=\"tag_added\"");
    let (status, h, said) =
        post(&t, &admin, &format!("/workflows/{id}/add-trigger"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let added = h[header::LOCATION].to_str().unwrap().to_owned();
    assert!(page(&t, &added).await.contains("just-added"), "{added}");
    // Opened again later, it says what is missing.
    assert!(
        !page(&t, &format!("/workflows/{id}?trigger=1"))
            .await
            .contains("just-added")
    );
    // The page script reloads with added=2 after a kind is switched.
    for at in ["step=a", "trigger=1"] {
        let switched = page(&t, &format!("/workflows/{id}?{at}&saved=1&added=2")).await;
        assert!(switched.contains("just-added"), "{at}: {switched}");
        assert!(switched.contains("data-reload=\"blank\""), "{at}");
    }
}

/// Finding 17.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cards_do_not_say_their_title_twice_and_a_wait_says_which_kind() {
    let t = setup().await;
    let nodes = json!({
        "a": { "type": "send_email", "subject": "Welcome", "body": "Hi", "next": "b" },
        "b": { "type": "wait", "until": "", "next": "c" },
        "c": { "type": "add_note", "body": "Rang them", "next": "d" },
        "d": { "type": "stop" } });
    let id = draft(&t, by_hand("a", nodes)).await;
    let builder = page(&t, &format!("/workflows/{id}?step=b")).await;
    let canvas = between(&builder, "class=\"flow-svg", "<ol class=\"flow-list\"");
    for words in [">Welcome</text>", ">Rang them</text>"] {
        assert!(canvas.contains(words), "{words}: {canvas}");
    }
    assert!(
        !canvas.contains("y=\"52\">Send email") && !canvas.contains("y=\"52\">Stop<"),
        "{canvas}"
    );
    assert!(builder.contains("Wait until a time"), "{builder}");
    assert!(builder.contains("How to wait"), "{builder}");
}

/// Finding 19.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_triggers_says_why_there_is_no_sixth() {
    let t = setup().await;
    let four = [
        "contact_added",
        "contact_added",
        "contact_added",
        "contact_added",
    ];
    let mut triggers: Vec<Value> = four.iter().map(|k| json!({ "type": k })).collect();
    let id = draft(
        &t,
        json!({ "v": 2, "triggers": triggers, "start": null, "nodes": {} }),
    )
    .await;
    let said = "Five triggers is the most.";
    assert!(!page(&t, &format!("/workflows/{id}")).await.contains(said));
    triggers.push(json!({ "type": "started_by_hand" }));
    let id = draft(
        &t,
        json!({ "v": 2, "triggers": triggers, "start": null, "nodes": {} }),
    )
    .await;
    assert!(page(&t, &format!("/workflows/{id}")).await.contains(said));
}

/// Finding 20: each way out sits just above the steps it leads to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_keeps_a_branchs_two_ways_with_their_own_steps() {
    let t = setup().await;
    let nodes = json!({
        "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "c" },
        "b": { "type": "add_note", "body": "Has one", "next": "c" },
        "c": { "type": "add_note", "body": "Both", "next": null } });
    let id = draft(&t, by_hand("a", nodes)).await;
    let builder = page(&t, &format!("/workflows/{id}")).await;
    let list = between(&builder, "<ol class=\"flow-list\"", "</ol>");
    let at = |words: &str| {
        list.find(words)
            .unwrap_or_else(|| panic!("no {words}: {list}"))
    };
    let order = [
        at("Add a step after step 1, Yes"),
        at("2. "),
        at("No: goes to step 3"),
        at("Add a step after step 1, No"),
        at("3. "),
    ];
    assert!(order.is_sorted(), "{order:?} {list}");
}

/// Finding 21.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_whose_message_has_not_gone_is_not_finished() {
    let (t, _fake) = mail_setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
        "nodes": { "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": null } } }),
    )
    .await;
    t.contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.drain(highwest::now_ms()).await;
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let shown = page(&t, &format!("/runs/{run}?step=a")).await;
    assert!(shown.contains("Not sent yet"), "{shown}");
    assert!(shown.contains("state-chip state-waiting"), "{shown}");
}

/// Finding 37.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keys_draft_is_on_today_and_marked_in_the_list() {
    let t = setup().await;
    let def = by_hand("a", json!({ "a": { "type": "add_note", "body": "Seen" } }));
    let id = draft(&t, def.clone()).await;
    let said = |page: &str| page.contains("not published") || page.contains(" drafted ");
    assert!(!said(&page(&t, "/workflows").await));
    assert!(!said(&page(&t, "/today").await));
    store_draft(&t, id, &def).await;
    let list = page(&t, "/workflows").await;
    assert!(
        list.contains("Drafted by ") && list.contains(", not published"),
        "{list}"
    );
    let today = page(&t, "/today").await;
    assert!(
        today.contains(" drafted \u{201c}Test\u{201d}.")
            && today.contains(&format!("href=\"/workflows/{id}/publish\"")),
        "{today}"
    );
    // A key's or an agent's draft still names itself in the editor.
    assert!(
        page(&t, &format!("/workflows/{id}"))
            .await
            .contains("Changed by ")
    );
}

/// Finding 38.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forms_address_opened_by_itself_leads_back_to_its_page() {
    let t = setup().await;
    let id = draft(&t, by_hand("a", json!({ "a": { "type": "stop" } }))).await;
    let open = async |path: &str| {
        let req = Request::get(path)
            .header("x-tent-identity", t.person("admin"))
            .header(header::ACCEPT, "text/html,application/xhtml+xml");
        let (status, h, _) = t.send(req.body(Body::empty()).unwrap()).await;
        let to = h
            .get(header::LOCATION)
            .map_or(String::new(), |v| v.to_str().unwrap().to_owned());
        (status, to)
    };
    for (path, back) in [
        ("/settings/cx/key".to_owned(), "/settings/cx".to_owned()),
        (format!("/workflows/{id}/add"), format!("/workflows/{id}")),
    ] {
        assert_eq!(open(&path).await, (StatusCode::SEE_OTHER, back), "{path}");
    }
    // Anything that is not a person's page keeps its plain answer.
    let (status, ..) = t.get("/settings/cx/key", Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

/// Bloat: the sample run says it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_that_stops_says_so_once() {
    let t = setup().await;
    let id = draft(&t, by_hand("a", json!({ "a": { "type": "stop" } }))).await;
    let shown = page(&t, &format!("/workflows/{id}?panel=test&contact=sample")).await;
    assert!(shown.contains("Would stop here."), "{shown}");
    assert!(!shown.contains("A step stops the run here."), "{shown}");
}
