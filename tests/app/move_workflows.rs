//! Workflows moved from the old system: each fixture is a definition of a made-up business. The
//! ones for step types the old system's guide doesn't describe follow a plain reading of it.

use super::texts::text_setup;
use super::*;
use highwest::move_workflows::{Here, Moved, convert};

const HOME: &str = "/settings/move/workflows";

pub fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/moves/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// A HighWest that has what the fixtures name, under names of its own.
fn here() -> Here {
    let names = [
        ("form-quote", "Quote form"),
        ("cal-survey", "Roof survey"),
        ("user-ana", "ana@example.com"),
        ("stage-talking", "Talking"),
        ("pipe-1", "Sales"),
    ];
    Here {
        stages: vec![(1, "New".into()), (9, "Talking".into())],
        stage_names: vec![(1, 1, "New".into()), (9, 1, "Talking".into())],
        pipelines: vec![(1, "Sales".into())],
        forms: vec![(7, "Quote form".into())],
        bookings: vec![(3, "Roof survey".into())],
        workflows: Vec::new(),
        fields: vec![
            ("campaign".into(), "Campaign".into()),
            ("last_reply".into(), "Last reply".into()),
            ("job_type".into(), "Job type".into()),
        ],
        staff: vec![(1, "ana@example.com".into(), "Ana".into())],
        business: Vec::new(),
        old_names: names.map(|(a, b)| (a.into(), b.into())).into(),
    }
}

/// The same things in a real database, with email and texts connected.
async fn ready() -> T {
    let (t, _) = text_setup("twilio").await;
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'BBBBBBBBBBBBBBBBBBBBBB', '{}', x'00', 'connected', 'x', 1, 1);
         DELETE FROM staff;
         INSERT INTO staff (id, email, name, last_seen_at, mobile) VALUES (1, 'ana@example.com', 'Ana', 1, '+14155550123');
         INSERT INTO stages (id, name, kind, position) VALUES (9, 'Talking', 'open', 99);
         INSERT INTO forms (id, key, name, fields, created_at, updated_at) VALUES (7, 'AAAAAAAAAAAAAAAAAAAAAA', 'Quote form', '{}', 1, 1);
         INSERT INTO booking_types (id, key, name, minutes, created_at, updated_at) VALUES (3, 'CCCCCCCCCCCCCCCCCCCCCC', 'Roof survey', 30, 1, 1)",
    )
    .await;
    t.db.call(|c| {
        for name in ["Campaign", "Last reply", "Job type"] {
            highwest::fields::create(c, name, "text", "", ADMIN, 1)?.unwrap();
        }
        Ok(())
    })
    .await
    .unwrap();
    t
}

async fn problems(t: &T, def: &Value) -> Vec<String> {
    let def = def.clone();
    t.db.call(move |c| engine::validate(c, &def))
        .await
        .unwrap()
        .into_iter()
        .map(|(node, why)| format!("{node}: {why}"))
        .collect()
}

fn moved(name: &str) -> Moved {
    convert(&fixture(name), &here()).unwrap()
}

/// The draft as one line a step, from the first on, in the order the lines go.
fn told(def: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo = vec![def["start"].as_str().unwrap().to_owned()];
    let mut seen = Vec::new();
    while let Some(id) = todo.pop() {
        if seen.contains(&id) {
            continue;
        }
        let n = &def["nodes"][&id];
        out.push(n["type"].as_str().unwrap().to_owned());
        for key in ["next", "no", "yes"] {
            todo.extend(n[key].as_str().map(str::to_owned));
        }
        seen.push(id);
    }
    out
}

/// The one step of a kind.
fn only<'a>(def: &'a Value, kind: &str) -> &'a Value {
    let mut found = def["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|n| n["type"] == kind);
    let first = found.next().unwrap();
    assert!(found.next().is_none(), "{kind}: {def}");
    first
}

fn abouts(m: &Moved) -> Vec<&str> {
    m.notes.iter().map(|n| n.about.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_fixture_becomes_a_draft_that_passes_the_publish_check() {
    let t = ready().await;
    // What stays a note in each, by what it is about.
    let want: [(&str, &[&str]); 8] = [
        ("new_lead", &["Send the guide", "Compare"]),
        ("booking_reminder", &["A day before", "Compare"]),
        ("no_show", &["Compare"]),
        ("missed_call", &["Compare"]),
        ("team_alert", &["Compare"]),
        ("cold_email", &["Find the contact", "Webhook", "Compare"]),
        (
            "nested_if",
            &[
                "Is it a customer?: Customer",
                "What job?: Roof",
                "What job?: Gutter or repair",
                "Compare",
            ],
        ),
        ("weekday_wait", &["Settings"]),
    ];
    for (name, notes) in want {
        let m = moved(name);
        assert_eq!(
            problems(&t, &m.definition).await,
            Vec::<String>::new(),
            "{name}: {}",
            m.definition
        );
        assert_eq!(abouts(&m), notes, "{name}: {:?}", m.notes);
        assert!(m.reentry && m.stop_on_reply, "{name}");
    }
}

#[test]
fn each_fixture_says_what_the_old_workflow_said() {
    let m = moved("new_lead");
    let d = &m.definition;
    assert_eq!(
        d["triggers"],
        json!([{ "type": "form_submitted", "formId": 7 }])
    );
    assert_eq!(
        told(d),
        ["send_text", "wait", "send_email", "add_tag", "add_tag"]
    );
    assert_eq!(
        only(d, "send_text")["body"],
        "Hi {first_name}, thanks for asking {business_name} for a quote. When suits you for a call?"
    );
    assert_eq!(only(d, "wait")["for"], json!({ "days": 1 }));
    let mail = only(d, "send_email");
    assert_eq!(mail["layout"], "designed");
    assert_eq!(mail["subject"], "Your quote, {first_name}");
    assert_eq!(
        mail["body"],
        "# What happens next\n\nHi {first_name},\nwe’ll look at **your roof** first.\n\n- We visit\n- You get a price\n\n[Button: Read the guide](https://fernhill-roofing.example/guide)"
    );

    let d = moved("booking_reminder").definition;
    // New and confirmed are both a booking made: one start, not two.
    assert_eq!(
        d["triggers"],
        json!([{ "type": "booking_made", "typeId": 3 }])
    );
    assert_eq!(told(&d), ["send_text", "wait", "send_text"]);
    assert_eq!(only(&d, "wait")["before"], json!({ "hours": 24 }));

    let d = moved("no_show").definition;
    assert_eq!(
        d["triggers"],
        json!([{ "type": "booking_no_show", "typeId": 3 }])
    );
    let task = only(&d, "add_task");
    assert_eq!(
        (&task["title"], &task["owner"], &task["dueInDays"]),
        (
            &json!("Rebook {full_name}"),
            &json!("ana@example.com"),
            &json!(1)
        )
    );

    let d = moved("missed_call").definition;
    assert_eq!(d["triggers"], json!([{ "type": "call_missed" }]));

    let d = moved("team_alert").definition;
    let alerts = d["nodes"].as_object().unwrap();
    assert_eq!(
        alerts["s1"],
        json!({ "type": "alert_team", "channel": "email", "people": [1], "toOwner": true,
        "subject": "New lead: {full_name}", "body": "{full_name} on {phone}\n\nRota (https://fernhill-roofing.example/rota)", "next": "s2" })
    );
    assert_eq!(alerts["s2"]["channel"], "text");

    let d = moved("cold_email").definition;
    assert_eq!(
        d["triggers"],
        json!([{ "type": "webhook", "email": "/lead/email", "existingOnly": true, "save": [
            { "name": "campaign_name", "path": "/campaign/name" }, { "name": "reply_text", "path": "/reply_text" }] }])
    );
    assert_eq!(told(&d), ["update_field", "add_tag", "move_deal"]);
    let set = only(&d, "update_field");
    assert_eq!(
        (&set["field"], &set["value"], &set["more"]),
        (
            &json!("campaign"),
            &json!("{campaign_name}"),
            &json!([{ "field": "last_reply", "value": "{reply_text}" }])
        )
    );
    assert_eq!(only(&d, "move_deal")["stageId"], 9);

    let d = moved("nested_if").definition;
    let first = &d["nodes"][d["start"].as_str().unwrap()];
    assert_eq!(
        first["when"],
        json!({ "all": [{ "field": "tag", "op": "has", "value": "customer" }, { "field": "email", "op": "set" }] })
    );
    let second = &d["nodes"][first["no"].as_str().unwrap()];
    assert_eq!(
        second["when"],
        json!({ "all": [{ "field": "custom", "name": "job_type", "op": "is", "value": "Roof" }] })
    );
    let third = &d["nodes"][second["no"].as_str().unwrap()];
    assert_eq!(third["when"]["any"][1]["value"], "Repair");
    assert_eq!(
        d["nodes"][third["no"].as_str().unwrap()]["type"],
        "add_note"
    );
    // Every way meets at one text.
    only(&d, "send_text");

    let d = moved("weekday_wait").definition;
    assert_eq!(told(&d), ["wait", "wait", "send_text", "add_tag"]);
    let window = &d["nodes"]["s2"];
    assert_eq!(
        *window,
        json!({ "type": "wait", "until": "09:00", "windowEnd": "17:00", "days": ["mon", "tue", "wed", "thu", "fri"], "next": "s3" })
    );
}

fn def(triggers: Value, actions: Value, edges: Value) -> Value {
    json!({ "name": "Try", "triggers": triggers, "actions": actions, "edges": edges,
            "settings": { "allowReEntry": true, "stopOnResponse": true } })
}

fn made() -> Value {
    json!([{ "type": "contact_created" }])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_unknown_is_left_out_or_looks_finished() {
    let t = ready().await;
    let text =
        |id: &str| json!({ "id": id, "type": "sms", "name": id, "attributes": { "body": "Hi" } });
    let iff = |cond: Value| {
        json!({ "id": "a", "type": "if_else", "name": "Check", "attributes": { "version": 2, "conditionName": "x",
            "operator": "and", "if": true, "noneBranchName": "no", "branches": [{ "id": "b1", "name": "Yes", "operator": "and",
            "segments": [{ "operator": "and", "conditions": [cond] }] }] } })
    };
    let wait = |a: Value| json!([{ "id": "a", "type": "wait", "name": "Hold", "attributes": a }]);
    let step = |kind: &str, a: Value| json!([{ "id": "a", "type": kind, "name": "Old one", "attributes": a }]);
    let none = || json!([]);
    // Each can't be published, and a note names it.
    let cases = [
        (
            "Old one",
            def(made(), step("voicemail", json!({ "file": "x" })), none()),
        ),
        (
            "Old one",
            def(
                made(),
                step("add_to_workflow", json!({ "workflowId": "x" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step("dnd_contact", json!({ "status": "disable" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step(
                    "internal_notification",
                    json!({ "type": "notification", "body": "x" }),
                ),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step("send_email", json!({ "subject": "x", "templateId": "t1" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step("sms", json!({ "body": "{{contact.shoe_size}}" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step("add_task", json!({ "title": "{{opportunity.name}}" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step("update_opportunity", json!({ "stageId": "nowhere" })),
                none(),
            ),
        ),
        (
            "Old one",
            def(
                made(),
                step(
                    "webhook",
                    json!({ "method": "POST", "url": "https://example.com/x", "headers": [{ "key": "X-Api-Key", "value": "hunter2" }] }),
                ),
                none(),
            ),
        ),
        (
            "Trigger Old start",
            def(
                json!([{ "type": "contact_created", "name": "Old start", "conditions": [{ "field": "source", "operator": "eq", "value": "ads" }] }]),
                json!([text("a")]),
                none(),
            ),
        ),
        (
            "Trigger Old start",
            def(
                json!([{ "type": "contact_created" }, { "type": "birthday_reminder", "name": "Old start" }]),
                json!([text("a")]),
                none(),
            ),
        ),
        (
            "Old start",
            def(
                json!([{ "type": "form_submitted", "name": "Old start", "conditions": [{ "field": "form", "operator": "is", "value": "gone" }] }]),
                json!([text("a")]),
                none(),
            ),
        ),
        (
            "Check: Yes",
            def(
                made(),
                json!([iff(
                    json!({ "conditionType": "contact_detail", "conditionSubType": "tags", "conditionOperator": "index-of-true", "conditionValue": ["vip"] })
                )]),
                none(),
            ),
        ),
        (
            "Check: Yes",
            def(
                made(),
                json!([iff(
                    json!({ "conditionType": "opportunity", "conditionSubType": "status", "conditionOperator": "is", "conditionValue": "open" })
                )]),
                none(),
            ),
        ),
        (
            "Hold",
            def(made(), wait(json!({ "type": "reply" })), none()),
        ),
        (
            "Hold",
            def(
                made(),
                wait(
                    json!({ "type": "time", "startAfter": { "when": "before", "type": "days", "value": 1 } }),
                ),
                none(),
            ),
        ),
        // A loop, two ways out, and a step nothing leads to.
        (
            "a",
            def(
                made(),
                json!([text("s"), text("a"), text("b")]),
                json!([{ "from": "s", "to": "a" }, { "from": "a", "to": "b" }, { "from": "b", "to": "a", "goto": true }]),
            ),
        ),
        (
            "a",
            def(
                made(),
                json!([text("a"), text("b"), text("c")]),
                json!([{ "from": "a", "to": "b" }, { "from": "a", "to": "c" }]),
            ),
        ),
        ("b", def(made(), json!([text("a"), text("b")]), none())),
    ];
    for (about, old) in cases {
        let m = convert(&old, &here()).unwrap();
        let said = format!("{old}\n{}\n{:?}", m.definition, m.notes);
        assert!(abouts(&m).contains(&about), "{said}");
        assert!(!problems(&t, &m.definition).await.is_empty(), "{said}");
        assert!(
            !said.split('\n').skip(1).any(|l| l.contains("hunter2")),
            "{said}"
        );
        // A note never points at a step that isn't there.
        for note in &m.notes {
            assert!(
                note.node
                    .as_ref()
                    .is_none_or(|n| m.definition["nodes"][n].is_object()),
                "{said}"
            );
        }
    }
    // Sending times that can't be kept stop the draft too.
    for window in [
        json!({ "condition": "if", "start": "09:00", "end": "17:00", "days": [] }),
        json!({ "condition": "wait", "start": "22:00", "end": "06:00", "days": [] }),
    ] {
        let mut old = def(made(), json!([text("a")]), none());
        old["settings"]["window"] = window;
        let m = convert(&old, &here()).unwrap();
        assert!(abouts(&m).contains(&"Sending times"), "{:?}", m.notes);
        assert_eq!(told(&m.definition), ["not_moved", "send_text"]);
    }
    // A setting nobody read is named, without its value.
    let old = def(
        made(),
        step("sms", json!({ "body": "Hi", "mediaKey": "hunter2" })),
        none(),
    );
    let m = convert(&old, &here()).unwrap();
    assert!(m.notes[0].text.contains("mediaKey") && !m.notes[0].text.contains("hunter2"));
    assert_eq!(m.notes[0].node.as_deref(), Some("s1"));
    for bad in [
        json!([]),
        json!({ "name": "x" }),
        json!({ "definition": {} }),
    ] {
        assert!(convert(&bad, &here()).is_err());
    }
}

/// Posts a definition as the page's form does.
async fn upload(t: &T, role: &str, bytes: &[u8]) -> (StatusCode, String, String) {
    let who = t.person(role);
    let (status, headers, page) = t
        .post_csv(
            HOME,
            &who,
            Some(ISS),
            Some("same-origin"),
            "one.json",
            bytes,
        )
        .await;
    let to = headers
        .get(header::LOCATION)
        .map_or("", |v| v.to_str().unwrap());
    (status, to.to_owned(), page)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_becomes_one_draft_that_is_off_with_its_notes_beside_it() {
    let t = ready().await;
    let admin = t.person("admin");
    let (status, _, _) = t
        .post_form(
            &format!("{HOME}/names"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "names=New+website+lead%0D%0ASomething+else%0D%0Asomething+ELSE",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let list = t.page_of_admin(HOME).await;
    assert_eq!(list.matches("Not moved").count(), 2, "{list}");
    assert!(
        list.contains("- Something else"),
        "the agent is told which: {list}"
    );

    let file = serde_json::to_vec(&fixture("new_lead")).unwrap();
    let (status, to, page) = upload(&t, "admin", &file).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM workflows WHERE state = 'on' OR live_version_id IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        t.sql_i64("SELECT (SELECT count(*) FROM runs) + (SELECT count(*) FROM messages)")
            .await,
        0
    );
    // The old form's id says nothing here, so its trigger waits for a person.
    let one = t.page_of_admin(&to).await;
    for says in [
        "There is no form",
        "That form doesn&#39;t exist.",
        "Compare",
        "Send email",
    ] {
        assert!(
            one.contains(says) || one.contains(&says.replace("&#39;", "'")),
            "{says}: {one}"
        );
    }
    let list = t.page_of_admin(HOME).await;
    assert!(list.contains("Draft, with 4 things to check"), "{list}");
    assert_eq!(list.matches("Not moved").count(), 1);
    let id = t.sql_i64("SELECT max(id) FROM workflows").await;
    for path in [
        format!("/workflows/{id}"),
        format!("/workflows/{id}/publish"),
    ] {
        assert!(t.page_of_admin(&path).await.contains("4 things to check"));
    }

    // Again it changes nothing, even after a person worked on the draft.
    t.sql(&format!("UPDATE workflows SET draft = json_set(draft, '$.triggers', json('[{{\"type\":\"contact_added\"}}]')) WHERE id = {id}")).await;
    let (_, again, _) = upload(&t, "admin", &file).await;
    assert_eq!(again, format!("{to}?again=1"));
    // The six a new HighWest starts with, and this one.
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflows").await, 7);
    // Ticking every note leaves nothing to check.
    for i in 0..3 {
        let (status, _, _) = t
            .post_form(
                &format!("{to}/note"),
                &admin,
                Some(ISS),
                Some("same-origin"),
                &format!("note={i}&done=true"),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    let list = t.page_of_admin(HOME).await;
    assert!(list.contains("Draft, ready to publish"), "{list}");
    // One an agent built under the name on the list counts as moved.
    let admin_actor = ADMIN;
    t.db.call(move |c| {
        engine::create(
            c,
            "Something else",
            &tagger("a", "b"),
            admin_actor,
            highwest::now_ms(),
        )
    })
    .await
    .unwrap();
    assert!(!t.page_of_admin(HOME).await.contains("Not moved"));
    // A deleted draft says so, and comes again only from its file.
    t.db.call(move |c| engine::delete(c, id, ADMIN, 5).map(|_| ()))
        .await
        .unwrap();
    let list = t.page_of_admin(HOME).await;
    assert_eq!(list.matches("Deleted here").count(), 1, "{list}");
    assert!(!list.contains("Not moved"), "{list}");
    let (_, to, _) = upload(&t, "admin", &file).await;
    assert!(!to.contains("again"), "{to}");

    for bad in [&b"nope"[..], b"{}", b""] {
        let (status, _, page) = upload(&t, "admin", bad).await;
        assert!(
            status == StatusCode::OK && page.contains("role=\"alert\""),
            "{page}"
        );
    }
    let (status, _, _) = upload(&t, "member", &file).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = t.get(HOME, Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_can_build_every_trigger_and_step_and_mark_what_it_cant() {
    let t = ready().await;
    // Cx Agent and the receptionist are switches of the owner's, so their two are tried off.
    let (key, _) = t.key("Mover", true, false).await;
    let triggers = json!([
        { "type": "contact_added" }, { "type": "started_by_hand" }, { "type": "tag_added", "tag": "lead" },
        { "type": "deal_moved", "stageId": 9 }, { "type": "form_submitted", "formId": 7 },
        { "type": "contact_replied", "channel": "text" }, { "type": "call_missed" }, { "type": "call_ended" },
        { "type": "website_visited" }, { "type": "booking_made", "typeId": 3 }, { "type": "booking_moved" },
        { "type": "booking_cancelled" }, { "type": "booking_ended" }, { "type": "booking_no_show" },
        { "type": "webhook", "email": "/email" }, { "type": "deal_created", "stageId": 9 },
        { "type": "daily", "at": "09:00", "when": { "all": [{ "field": "tag", "op": "has", "value": "x" }] } }
    ]);
    let steps = json!([
        { "type": "send_email", "layout": "designed", "subject": "Hi", "body": "# Hi" }, { "type": "send_text", "body": "Hi" },
        { "type": "add_tag", "tag": "a" }, { "type": "remove_tag", "tag": "a" },
        { "type": "update_field", "field": "campaign", "value": "x" }, { "type": "add_task", "title": "Call" },
        { "type": "add_note", "body": "x" }, { "type": "assign_owner", "owner": "ana@example.com" },
        { "type": "create_deal", "title": "x", "stageId": 9 }, { "type": "move_deal", "stageId": 9 },
        { "type": "wait", "until": "09:00", "windowEnd": "17:00", "days": ["mon"] },
        { "type": "if", "when": { "any": [{ "field": "custom", "name": "campaign", "op": "is", "value": "x" }] } },
        { "type": "stop" }, { "type": "web_request", "method": "POST", "url": "https://example.com/x" },
        { "type": "alert_team", "channel": "text", "people": [1], "body": "x" }, { "type": "opt_out", "channel": "text" },
        { "type": "start_workflow", "workflowId": 1 }
    ]);
    let schema: Value = serde_json::from_str(include_str!("../../src/tool_schemas.json")).unwrap();
    let def =
        &schema["save_workflow_draft"]["inputSchema"]["properties"]["definition"]["properties"];
    let listed = |v: &Value| v["type"]["enum"].as_array().unwrap().len();
    // Every one but ai_reply, stop_workflow and not_moved, which are tried below.
    assert_eq!(
        listed(&def["triggers"]["items"]["properties"]),
        triggers.as_array().unwrap().len()
    );
    assert_eq!(
        listed(&def["nodes"]["additionalProperties"]["properties"]),
        steps.as_array().unwrap().len() + 3
    );
    let save = async |trigger: &Value, step: &Value| {
        let def = json!({ "v": 2, "triggers": [trigger], "start": "a", "nodes": { "a": step } });
        let made = t
            .done(
                &key,
                "save_workflow_draft",
                json!({ "name": "Built", "definition": def }),
            )
            .await;
        let id = made["workflow"]["id"].as_i64().unwrap();
        (id, made["workflow"]["untrusted"]["problems"].clone())
    };
    for trigger in triggers.as_array().unwrap() {
        assert_eq!(save(trigger, &steps[2]).await.1, json!([]), "{trigger}");
    }
    let mut last = 0;
    for step in steps.as_array().unwrap() {
        let (id, problems) = save(&triggers[0], step).await;
        assert_eq!(problems, json!([]), "{step}");
        last = id;
    }
    assert_eq!(
        save(
            &triggers[0],
            &json!({ "type": "stop_workflow", "workflowId": last })
        )
        .await
        .1,
        json!([])
    );
    let (_, off) = save(&triggers[5], &json!({ "type": "ai_reply" })).await;
    assert_eq!(off[0]["message"], "Turn on Cx Agent first.");
    let (id, why) = save(
        &triggers[0],
        &json!({ "type": "not_moved", "title": "Voicemail drop" }),
    )
    .await;
    assert_eq!(why.as_array().unwrap().len(), 1, "{why}");
    let read = t
        .done(&key, "view_workflow", json!({ "workflowId": id }))
        .await;
    assert_eq!(
        read["workflow"]["untrusted"]["draft"]["nodes"]["a"]["title"],
        "Voicemail drop"
    );
    let page = t.page_of_admin(&format!("/workflows/{id}?step=a")).await;
    assert!(page.contains("Voicemail drop"), "{page}");
    let (status, _) = t
        .api_post(
            &format!("/api/workflows/{id}/publish"),
            &t.person("admin"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}
