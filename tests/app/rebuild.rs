//! What a tester hit rebuilding a real business's workflows by clicking (issue #57).

use super::alerts::staffed;
use super::canvas::{add, browser_fields, post, save_step, save_trigger, set};
use super::fields::{field, some_fields};
use super::*;
use highwest::{flowhook, webstep};

pub(super) async fn draft(t: &T, id: i64) -> Value {
    let text = t
        .sql_text(&format!("SELECT draft FROM workflows WHERE id = {id}"))
        .await;
    serde_json::from_str(&text).unwrap()
}

/// A workflow made with the New workflow button.
pub(super) async fn made(t: &T) -> i64 {
    let to = post(t, &t.person("admin"), "/workflows", &[]).await;
    assert_eq!(to.0, StatusCode::SEE_OTHER, "{}", to.2);
    t.sql_i64("SELECT max(id) FROM workflows").await
}

pub(super) async fn problem(t: &T, def: Value) -> String {
    t.db.call(move |c| engine::validate(c, &def))
        .await
        .unwrap()
        .first()
        .map_or(String::new(), |p| p.1.to_owned())
}

/// Posts `body` to a running workflow's own address, and lets everything due happen.
pub(super) async fn arrive(t: &T, id: i64, body: Value, now: i64) {
    let key = t
        .sql_text(&format!(
            "SELECT key FROM workflow_hooks WHERE workflow_id = {id}"
        ))
        .await;
    t.db.call(move |c| flowhook::receive(c, &key, body.to_string().as_bytes(), &body, 0, now))
        .await
        .unwrap();
    t.drain(now).await;
}

/// Every step of the newest run, "id:state:result", in order.
pub(super) async fn steps(t: &T) -> String {
    t.sql_text(
        "SELECT coalesce(group_concat(node_id || ':' || state || ':' || coalesce(result, ''), '; ' ORDER BY node_id), '')
         FROM run_steps WHERE run_id = (SELECT max(id) FROM runs)",
    )
    .await
}

/// A post's workflow: its `save` rows and steps, starting at "a".
fn hooked(save: Value, nodes: Value) -> Value {
    json!({ "v": 2, "start": "a", "nodes": nodes,
        "triggers": [{ "type": "webhook", "email": "/email", "name": "/first", "save": save }] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_step_the_add_menu_offers_can_be_added() {
    // With everything connected, and with nothing: what isn't connected stops Publish alone.
    every_step_can_be_added(&super::cx::world().await.t).await;
    every_step_can_be_added(&setup().await).await;
}

async fn every_step_can_be_added(t: &T) {
    field(t, "Size", "text", "").await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "Hi" } } });
    let id = t.live_workflow(def.clone()).await;
    let menu = t
        .page_of_admin(&format!("/workflows/{id}?after=a&key=next"))
        .await;
    assert!(!menu.contains("picker-disabled"), "{menu}");
    let kinds: Vec<&str> = menu
        .split("name=\"type\" value=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    for known in ["opt_out", "stop_workflow", "ai_reply", "web_request"] {
        assert!(kinds.contains(&known), "{known}: {kinds:?}");
    }
    let admin = t.person("admin");
    for kind in kinds {
        super::canvas::store_draft(t, id, &def).await;
        let page = t
            .page_of_admin(&format!("/workflows/{id}?after=a&key=next"))
            .await;
        let fields = browser_fields(&page, &format!("name=\"type\" value=\"{kind}\""));
        let (status, _, said) = post(t, &admin, &format!("/workflows/{id}/add"), &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{kind}: {said}");
        let now = draft(t, id).await;
        let next = now["nodes"]["a"]["next"].as_str().unwrap_or_default();
        assert_eq!(now["nodes"][next]["type"], *kind, "{now}");
        t.page_of_admin(&format!("/workflows/{id}?step={next}"))
            .await;
    }
    // A kind it does not offer is still refused.
    assert_eq!(
        add(t, &admin, id, "a", "next", "nonsense").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_for_the_team_reaches_the_team_and_nothing_else() {
    let (t, _fake) = mail_setup().await;
    staffed(&t).await;
    some_fields(&t).await;
    let stage = stage_ids(&t).await[0].0;
    let save = json!([
        { "name": "chat", "path": "/chat", "link": true },
        { "name": "other", "path": "/chat" }
    ]);
    let nodes = json!({
        "a": { "type": "alert_team", "channel": "email", "people": [1], "toOwner": false,
               "subject": "Subject [{chat}]", "body": "Alert [{chat}] [{other}]", "next": "b" },
        "b": { "type": "add_task", "title": "Task [{chat}]", "body": "Words [{chat}] [{other}]", "dueInDays": 0, "next": "c" },
        "c": { "type": "send_email", "subject": "S [{chat}]", "body": "Mail [{chat}] [{other}]", "next": "d" },
        "d": { "type": "send_email", "layout": "designed", "subject": "S [{chat}]", "body": "Styled [{chat}] [{other}]", "next": "e" },
        "e": { "type": "add_note", "body": "Note [{chat}] [{other}]", "next": "f" },
        "f": { "type": "create_deal", "title": "Deal [{chat}] [{other}]", "stageId": stage, "next": "g" },
        "g": { "type": "update_field", "field": "alert_text", "value": "Field [{chat}]", "next": "h" },
        "h": { "type": "update_field", "field": "alert_subject", "value": "{chat}", "next": null }
    });
    let id = t.live_workflow(hooked(save, nodes)).await;
    let now = highwest::now_ms() + 1_000;
    let link = "https://team.example.net/chat/1?a=1&b=2";
    arrive(
        &t,
        id,
        json!({ "email": "ada@example.com", "chat": link }),
        now,
    )
    .await;
    // Whole where only the team reads, and only the marked value.
    let team = "SELECT (SELECT subject || '|' || body FROM team_alerts ORDER BY id DESC LIMIT 1)
        || '|' || (SELECT title || '|' || body FROM tasks ORDER BY id DESC LIMIT 1)";
    assert_eq!(
        t.sql_text(team).await,
        format!(
            "Subject [{link}]|Alert [{link}] []\n\nOpen in HighWest: {ISS}/contacts/1|Task [{link}]|Words [{link}] []"
        )
    );
    // Everything the contact could be sent, and everything a later message could take it from.
    let beyond =
        "SELECT (SELECT coalesce(group_concat(m.subject || m.body, '|'), '') FROM messages m)
        || (SELECT coalesce(group_concat(body, '|'), '') FROM notes)
        || (SELECT coalesce(group_concat(title, '|'), '') FROM deals)
        || (SELECT coalesce(group_concat(value, '|'), '') FROM contact_fields)
        || (SELECT group_concat(first_name || last_name || company, '|') FROM contacts)";
    let kept = t.sql_text(beyond).await;
    for (words, there) in [
        ("Mail [] []", true),
        ("Styled [] []", true),
        ("Note [] []", true),
        ("Deal [] []", true),
        ("Field []", true),
        ("team.example.net", false),
    ] {
        assert_eq!(kept.contains(words), there, "{words}: {kept}");
    }
    assert!(
        steps(&t)
            .await
            .ends_with("h:skipped:The value came out empty")
    );
    // The run's history shows the alert, to someone who may open the run.
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let shown = t.page_of_admin(&format!("/runs/{run}")).await;
    let words = link.replace('&', "&amp;");
    assert!(
        shown.contains(&format!("Subject [{words}]"))
            && shown.contains(&format!("Alert [{words}] []"))
            && shown.contains("To Sam"),
        "{shown}"
    );
    assert!(
        !shown.contains(&format!("href=\"{words}")),
        "a stranger's link is never one to press: {shown}"
    );
    // Anything but one whole https address is dropped there too.
    let long = format!(
        "https://team.example.net/{}",
        "x".repeat(webstep::LINK_CHARS)
    );
    for (n, bad) in [
        "see https://team.example.net/chat",
        "https://team.example.net/chat now",
        "http://team.example.net/chat",
        "https://bank.example@team.example.net/chat",
        "javascript:alert(1)//team.example.net",
        "https://team.example.net/{email}",
        "https://team.example.net/\"onclick=x",
        "https://team.example.net/a\nhttps://team.example.net/b",
        &long,
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({ "email": "ada@example.com", "chat": bad });
        arrive(&t, id, body, now + DAY_MS * (n as i64 + 1)).await;
        for said in [t.sql_text(team).await, t.sql_text(beyond).await] {
            assert!(!said.contains("team.example.net"), "{bad}: {said}");
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM team_alerts").await, 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_link_is_no_address_in_an_email_and_is_marked_by_its_own_box() {
    let (t, _fake) = mail_setup().await;
    let nodes = |body: &str| json!({ "a": { "type": "send_email", "layout": "designed", "subject": "S", "body": body } });
    let marked = json!([{ "name": "chat", "path": "/chat", "link": true }]);
    for body in [
        "[Chat]({chat})",
        "[Button: Chat]({chat})",
        "![Chat]({chat})",
        "[Chat](https://example.com/{chat})",
    ] {
        let said = problem(&t, hooked(marked.clone(), nodes(body))).await;
        assert_ne!(said, "", "{body}");
    }
    let odd = json!([{ "name": "chat", "path": "/chat", "link": "yes" }]);
    assert_eq!(
        problem(&t, hooked(odd, nodes("Hi"))).await,
        "Say link as true or false."
    );
    // Off until ticked, by a box of the value's own name.
    let plain = json!([{ "name": "chat", "path": "/chat" }, { "name": "code", "path": "/code" }]);
    let id = t.live_workflow(hooked(plain, nodes("Hi"))).await;
    let admin = t.person("admin");
    let panel = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
    assert!(
        panel.contains("{chat}: This is a link, shown to your team only"),
        "{panel}"
    );
    let before = draft(&t, id).await;
    save_trigger(&t, &admin, id, 0, &[]).await;
    assert_eq!(draft(&t, id).await, before);
    save_trigger(&t, &admin, id, 0, &[("link.chat", "on")]).await;
    let rows = draft(&t, id).await["triggers"][0]["save"].clone();
    assert_eq!(
        rows,
        json!([{ "name": "chat", "path": "/chat", "link": true }, { "name": "code", "path": "/code" }])
    );
    let publish = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
    assert!(publish.contains("(a link for your team)"), "{publish}");
    // The step says what it leaves out.
    let step = t.page_of_admin(&format!("/workflows/{id}?step=a")).await;
    assert!(
        step.contains("A link in {chat} {code} is left out here."),
        "{step}"
    );
    // With an example to go by, only a value that holds a link, or is ticked already, is asked about.
    let asked = |panel: &str, name: &str| panel.contains(&format!("{{{name}}}: This is a link"));
    for (chat, code, want) in [
        (" HTTPS://chat.example/1", "https://a.example", [true, true]),
        ("plain", "42", [true, false]),
    ] {
        t.sql(&format!(
            "UPDATE workflow_hooks SET example = '{}', example_at = {}",
            json!([["/chat", chat], ["/code", code]]),
            highwest::now_ms()
        ))
        .await;
        let panel = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
        assert_eq!(
            [asked(&panel, "chat"), asked(&panel, "code")],
            want,
            "{panel}"
        );
    }
    // Unticked, it is as it was.
    let mut fields = browser_fields(
        &t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await,
        "name=\"n\"",
    );
    fields.retain(|(name, _)| name != "link.chat");
    post(&t, &admin, &format!("/workflows/{id}/trigger"), &fields).await;
    assert_eq!(draft(&t, id).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_title_says_whose_it_is_and_drops_a_strangers_link() {
    let t = setup().await;
    let stage = stage_ids(&t).await[0].0;
    t.live_workflow(json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
        "nodes": { "a": { "type": "create_deal", "title": "{full_name} ({company}) {email}", "stageId": stage } } }))
        .await;
    let now = highwest::now_ms() + 1_000;
    for (n, company, want) in [
        (1, "Lane Bakery", "Ada (Lane Bakery) c1@example.com"),
        (2, "www.evil.example", "Ada () c2@example.com"),
    ] {
        let id = t.named(&format!("c{n}@example.com"), "Ada", now).await;
        t.sql(&format!(
            "UPDATE contacts SET company = '{company}' WHERE id = {id}"
        ))
        .await;
        t.tag_at(id, "go", ADMIN, now).await;
        t.drain(now).await;
        let title = "SELECT title FROM deals ORDER BY id DESC LIMIT 1";
        assert_eq!(t.sql_text(title).await, want);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_stop_a_new_workflow_came_with_goes_when_nothing_leads_to_it() {
    let t = setup().await;
    let admin = t.person("admin");
    // A person's own Stop, left behind the same way, stays.
    for own in [false, true] {
        let id = made(&t).await;
        assert_eq!(
            add(&t, &admin, id, "", "start", "if").await,
            StatusCode::SEE_OTHER
        );
        let check = draft(&t, id).await["start"].as_str().unwrap().to_owned();
        assert_eq!(
            add(&t, &admin, id, &check, "no", "add_note").await,
            StatusCode::SEE_OTHER
        );
        let mut now = draft(&t, id).await;
        let note = now["nodes"][&check]["no"].as_str().unwrap().to_owned();
        if own {
            now["nodes"]["mine"] = json!({ "type": "stop" });
            now["nodes"][&check]["yes"] = "mine".into();
            now["nodes"].as_object_mut().unwrap().remove("a");
            super::canvas::store_draft(&t, id, &now).await;
        } else {
            assert_eq!(now["nodes"][&check]["yes"], "a", "{now}");
        }
        let (status, _, page) = save_step(&t, &admin, id, &check, &[("yes", &note)]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let now = draft(&t, id).await;
        assert_eq!(now["nodes"][&check]["yes"], *note, "{now}");
        assert_eq!(now["nodes"]["mine"].is_object(), own, "{now}");
        assert!(now["nodes"]["a"].is_null(), "{now}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_mark_only_the_saved_value_that_is_wrong() {
    let t = setup().await;
    for (bad, want) in [("Bad Name", 1), ("one", 1)] {
        let form = [
            ("time_zone", "Etc/UTC"),
            ("business_name", "Lane Bakery"),
            ("value.0.name", "one"),
            ("value.0.value", "1"),
            ("value.1.name", bad),
            ("value.1.value", "2"),
            ("value.2.name", "three"),
            ("value.2.value", "3"),
        ];
        let (status, _, page) = t.email_post("/settings", "admin", &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let marked: Vec<usize> = (0..10)
            .filter(|i| {
                page.split('<').any(|tag| {
                    tag.contains(&format!("name=\"value.{i}.name\""))
                        && tag.contains("aria-invalid")
                })
            })
            .collect();
        assert_eq!(marked, [want], "{bad}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_workflow_stops_on_a_reply_only_once_it_messages_them() {
    let t = setup().await;
    let id = made(&t).await;
    let shown = async || {
        let (_, view) = t
            .api_get(&format!("/api/workflows/{id}"), &t.person("admin"))
            .await;
        view["settings"]["stopOnReply"].clone()
    };
    let stored =
        format!("SELECT json_type(settings, '$.stopOnReply') FROM workflows WHERE id = {id}");
    assert_eq!(shown().await, false);
    let mut now = draft(&t, id).await;
    now["nodes"]["a"] = json!({ "type": "send_email", "subject": "Hi", "body": "Hi" });
    super::canvas::store_draft(&t, id, &now).await;
    assert_eq!(shown().await, true);
    assert_eq!(t.sql_text(&stored).await, "text");
    // A person's own choice is kept, whatever the steps do.
    let set = async |on: bool| {
        t.db.call(move |c| engine::set_switch(c, id, "stopOnReply", on, ADMIN, T0))
            .await
            .unwrap()
    };
    set(true).await;
    assert_eq!(t.sql_text(&stored).await, "text", "as shown is no choice");
    set(false).await;
    assert_eq!(t.sql_text(&stored).await, "false");
    assert_eq!(shown().await, false);
    // What holds no setting at all stops, as it always did.
    let quiet = json!({ "nodes": { "a": { "type": "add_note", "body": "x" } } }).to_string();
    for (settings, want) in [
        ("{}", true),
        ("{\"stopOnReply\":true}", true),
        ("{\"stopOnReply\":false}", false),
        ("{\"stopOnReply\":\"auto\"}", false),
    ] {
        assert_eq!(engine::stops_on_reply(settings, &quiet), want, "{settings}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_step_sets_several_fields_and_says_which_it_could_not() {
    let t = setup().await;
    some_fields(&t).await;
    let one = |step: Value| json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": { "a": step } });
    let twice = json!({ "type": "update_field", "field": "budget", "value": "1", "more": [{ "field": "budget", "value": "2" }] });
    assert_eq!(problem(&t, one(twice)).await, "Set each field once.");
    let odd = json!({ "type": "update_field", "field": "budget", "value": "1", "more": "x" });
    assert_eq!(problem(&t, one(odd)).await, "This step can't be read.");
    let bad = json!({ "type": "update_field", "field": "budget", "value": "1", "more": [{ "field": "size", "value": "Huge" }] });
    assert_ne!(problem(&t, one(bad)).await, "");

    // Built by its buttons from an old step with one field, which a plain save leaves alone.
    let old = one(json!({ "type": "update_field", "field": "budget", "value": "5" }));
    let id = t.live_workflow(old.clone()).await;
    let admin = t.person("admin");
    save_step(&t, &admin, id, "a", &[]).await;
    assert_eq!(draft(&t, id).await, old);
    save_step(&t, &admin, id, "a", &[("row", "add")]).await;
    let more = [("more.1.field", "size"), ("more.1.value", "Large")];
    let (status, _, page) = save_step(&t, &admin, id, "a", &more).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        draft(&t, id).await["nodes"]["a"],
        json!({ "type": "update_field", "field": "budget", "value": "5", "more": [{ "field": "size", "value": "Large" }] })
    );
    save_step(&t, &admin, id, "a", &[("row", "remove:0")]).await;
    let left = draft(&t, id).await["nodes"]["a"].clone();
    assert_eq!(
        (&left["field"], &left["value"]),
        (&json!("size"), &json!("Large"))
    );
    assert!(left["more"].is_null(), "{left}");

    // What can't be set is named, and the rest still is.
    let hook = t
        .live_workflow(hooked(
            json!([{ "name": "size", "path": "/size" }, { "name": "budget", "path": "/budget" }]),
            json!({ "a": { "type": "update_field", "field": "size", "value": "{size}",
                "more": [{ "field": "budget", "value": "{budget}" }] } }),
        ))
        .await;
    let now = highwest::now_ms() + 1_000;
    let post = json!({ "email": "ada@example.com", "size": "Huge", "budget": 7 });
    arrive(&t, hook, post, now).await;
    assert_eq!(
        steps(&t).await,
        "a:done:Not set: Size. The field can't hold this value"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(value) FROM contact_fields")
            .await,
        "7"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_fills_the_last_name_and_company_of_someone_new_or_blank() {
    let t = setup().await;
    let mut def = hooked(
        json!([]),
        json!({ "a": { "type": "add_note", "body": "x" } }),
    );
    def["triggers"][0]["lastName"] = "/last".into();
    def["triggers"][0]["company"] = "/firm".into();
    let id = t.live_workflow(def).await;
    let now = highwest::now_ms() + 1_000;
    let post = |first: &str, last: &str, firm: &str| json!({ "email": "bo@example.com", "first": first, "last": last, "firm": firm });
    arrive(&t, id, post("Mary Ann", "van Dyke", "Lane Bakery"), now).await;
    let who = "SELECT first_name || '|' || last_name || '|' || company FROM contacts";
    assert_eq!(t.sql_text(who).await, "Mary Ann|van Dyke|Lane Bakery");
    // Never over what is there.
    arrive(&t, id, post("Eve", "Other", "Elsewhere"), now + 1).await;
    assert_eq!(t.sql_text(who).await, "Mary Ann|van Dyke|Lane Bakery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_event_is_skipped_by_comparing_a_field_with_the_post() {
    let t = setup().await;
    some_fields(&t).await;
    let def = |op: &str| {
        hooked(
            json!([{ "name": "event", "path": "/event" }]),
            json!({
                "a": { "type": "if", "when": { "all": [
                    { "field": "custom", "name": "alert_subject", "op": op, "valueFrom": "event" }] }, "yes": "b", "no": null },
                "b": { "type": "add_note", "body": "New {event}", "next": "c" },
                "c": { "type": "update_field", "field": "alert_subject", "value": "{event}", "next": null }
            }),
        )
    };
    let id = t.live_workflow(def("not")).await;
    let now = highwest::now_ms() + 1_000;
    for (n, event) in ["e1", "e1", "E1", "e2", "", "e2"].into_iter().enumerate() {
        let body = json!({ "email": "ada@example.com", "event": event });
        arrive(&t, id, body, now + n as i64).await;
    }
    // A post that says nothing is never taken for a repeat.
    assert_eq!(
        t.sql_text("SELECT group_concat(body, '|') FROM notes")
            .await,
        "New e1|New e2|New "
    );
    // A name the draft does not save, and a condition with nothing to compare, are refused.
    let mut gone = def("is");
    gone["nodes"]["a"]["when"]["all"][0]["valueFrom"] = "nope".into();
    assert_ne!(problem(&t, gone).await, "");
    let mut none = def("is");
    none["nodes"]["a"]["when"]["all"][0]
        .as_object_mut()
        .unwrap()
        .remove("valueFrom");
    assert_ne!(problem(&t, none).await, "");

    // By clicking: opened and saved it stays, a choice field is picked, and a value typed.
    let admin = t.person("admin");
    let before = draft(&t, id).await;
    save_step(&t, &admin, id, "a", &[]).await;
    assert_eq!(draft(&t, id).await, before);
    save_step(
        &t,
        &admin,
        id,
        "a",
        &[("cond.0.name", "size"), ("cond.0.from", "")],
    )
    .await;
    let panel = t.page_of_admin(&format!("/workflows/{id}?step=a")).await;
    assert!(
        panel.contains("<option value=\"Large\"") && panel.contains("{event} from the post"),
        "{panel}"
    );
    save_step(&t, &admin, id, "a", &[("cond.0.valueText", "Large")]).await;
    assert_eq!(
        draft(&t, id).await["nodes"]["a"]["when"]["all"][0],
        json!({ "field": "custom", "name": "size", "op": "not", "value": "Large" })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_not_tests_a_field_and_a_posted_value() {
    let t = setup().await;
    some_fields(&t).await;
    let id = t
        .live_workflow(hooked(
            json!([{ "name": "kind", "path": "/kind" }]),
            json!({
                "a": { "type": "if", "when": { "all": [
                    { "field": "value", "name": "kind", "op": "not", "value": "Spam" },
                    { "field": "custom", "name": "budget", "op": "not", "value": "5.0" }] }, "yes": "b", "no": null },
                "b": { "type": "add_note", "body": "{kind}", "next": "c" },
                "c": { "type": "update_field", "field": "budget", "value": "5", "next": null }
            }),
        ))
        .await;
    let now = highwest::now_ms() + 1_000;
    for (n, kind) in ["spam", "lead", "lead"].into_iter().enumerate() {
        let body = json!({ "email": "ada@example.com", "kind": kind });
        arrive(&t, id, body, now + n as i64).await;
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(body, '|') FROM notes")
            .await,
        "lead"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_tells_like_steps_apart_and_shows_what_was_hidden() {
    let (t, _fake) = mail_setup().await;
    staffed(&t).await;
    let alert = |who: i64, next: Value| json!({ "type": "alert_team", "channel": "email", "people": [who], "toOwner": false, "subject": "S", "body": "B", "next": next });
    let id = t
        .live_workflow(hooked(
            json!([{ "name": "order", "path": "/order" }]),
            json!({
                "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "c" },
                "b": alert(1, "d".into()), "c": alert(2, "d".into()),
                "d": { "type": "add_task", "title": "Call", "dueInDays": 0, "next": null }
            }),
        ))
        .await;
    let page = t.page_of_admin(&format!("/workflows/{id}?step=a")).await;
    let then = &page[page.find("name=\"yes\"").unwrap()..];
    let then = &then[..then.find("</select>").unwrap()];
    assert!(
        then.contains("Sam") && then.contains("Bo") && then.contains("mail"),
        "{then}"
    );
    // The card counts what a webhook reads: email, name and one value.
    assert!(
        page.contains("Trigger, Webhook received, 3 fields") && !page.contains("Email /email"),
        "{page}"
    );
    let task = t.page_of_admin(&format!("/workflows/{id}?step=d")).await;
    let shown = task.find("If they have no owner").unwrap();
    let open = |tag: &str| task[..shown].matches(tag).count();
    assert_eq!(open("<details"), open("</details"), "{task}");
    assert!(
        task.contains("Values from the post: {order}") || task.contains("{business.meeting_link}"),
        "{task}"
    );
    // A pasted or wrapped name is one line.
    let mut name = browser_fields(&task, "aria-label=\"Name\"");
    set(&mut name, "name", "Calls\r\nto return ");
    post(
        &t,
        &t.person("admin"),
        &format!("/workflows/{id}/name"),
        &name,
    )
    .await;
    assert_eq!(
        t.sql_text(&format!("SELECT name FROM workflows WHERE id = {id}"))
            .await,
        "Calls to return"
    );
}
