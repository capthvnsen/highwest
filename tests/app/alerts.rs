//! The "Alert the team" step: who it may reach, what it may say, its own caps, and that no
//! crash, restore or STOP lets one go that shouldn't.

use super::canvas::{add, save_step};
use super::fields::{TEXT, some_fields};
use super::texts::text_setup;
use super::*;

const AGENT: &str = "agent:a1:member@example.com";
const BO_PHONE: &str = "+14155550177";

/// Sam is 1 and Bo is 2. Bo has a mobile number saved.
pub(super) async fn staffed(t: &T) {
    t.sql(&format!(
        "DELETE FROM staff;
         INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1);
         INSERT INTO staff (email, name, last_seen_at) VALUES ('bo@example.com', 'Bo', 1);
         UPDATE staff SET mobile = '{BO_PHONE}' WHERE email = 'bo@example.com'"
    ))
    .await;
}

fn alert(channel: &str, people: Value, owner: bool, body: &str) -> Value {
    let mut step = json!({ "type": "alert_team", "channel": channel, "people": people, "toOwner": owner, "body": body, "next": "b" });
    if channel == "email" {
        step["subject"] = "New lead: {full_name}".into();
    }
    json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": step, "b": { "type": "add_tag", "tag": "told", "next": null } } })
}

impl T {
    /// Each step's own record, oldest first.
    async fn said(&self) -> Vec<String> {
        self.db
            .call(|c| {
                c.prepare("SELECT state || ': ' || result FROM run_steps WHERE node_id = 'a' ORDER BY run_id")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .await
            .unwrap()
    }

    async fn wrong(&self, def: Value) -> String {
        self.db
            .call(move |c| engine::validate(c, &def))
            .await
            .unwrap()
            .first()
            .map_or(String::new(), |p| p.1.to_owned())
    }

    /// One alert marked `sending` and handed to the provider, then a crash before the record.
    async fn crash_mid_send(&self, now: i64) {
        let s = self.state.clone();
        let job = self
            .db
            .call(move |c| {
                highwest::send::take(c, "email", s.seal.as_ref(), &s.endpoints, &s.origin, now)
            })
            .await
            .unwrap();
        let highwest::send::Take::Send(job) = job else {
            panic!("nothing to send")
        };
        tokio::task::spawn_blocking(move || highwest::send::call(&job, now))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alert_reaches_the_chosen_people_and_the_owner_and_is_no_message_to_the_contact() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    let now = highwest::now_ms() + 1_000;
    // Nobody is up: the team is told all the same.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-00:01')")
        .await;
    t.live_workflow(alert(
        "email",
        json!([1]),
        true,
        "Call {full_name} at {phone} or {email}.",
    ))
    .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!("UPDATE contacts SET phone = '+14155550123', owner_email = 'bo@example.com' WHERE id = {ada}")).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.said().await, ["done: Sending to Bo, Sam"]);
    assert_eq!(t.tags(ada).await, ["go", "told"], "the run moved on");
    assert_eq!(t.pass(now).await, 2);
    assert_eq!(t.pass(now).await, 0);
    assert_eq!(t.said().await, ["done: Sent to Bo, Sam"]);
    let sends = fake.sends();
    let to: Vec<&str> = sends
        .iter()
        .map(|s| s["msg"]["to"].as_str().unwrap())
        .collect();
    assert_eq!(to, ["bo@example.com", "sam@example.com"]);
    let m = &sends[0]["msg"];
    assert_eq!(m["subject"], "New lead: Ada");
    let words = m["text"].as_str().unwrap();
    assert!(
        words.starts_with("Call Ada at (415) 555-0123 or ada@example.com."),
        "{words}"
    );
    assert!(!words.contains("Unsubscribe") && m["h:List-Unsubscribe"].is_null());
    // Nothing in the conversation, and nothing used of the customers' limits.
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_names_only_known_people_and_only_alerts_use_the_extra_fields() {
    let (t, _) = mail_setup().await;
    staffed(&t).await;
    for (def, wanted) in [
        (alert("email", json!([1]), false, "Hi"), ""),
        (alert("email", json!([]), true, "Hi"), ""),
        (
            alert("email", json!([]), false, "Hi"),
            "Pick who gets this alert.",
        ),
        (
            alert("email", json!(["evil@example.net"]), false, "Hi"),
            "Name people by their id, and toOwner as true or false.",
        ),
        (
            alert("email", json!([1, "+14155550199"]), false, "Hi"),
            "Name people by their id, and toOwner as true or false.",
        ),
        (
            alert("email", json!([99]), false, "Hi"),
            "Someone this alert goes to is gone. Pick again.",
        ),
        (
            alert("text", json!([2]), false, "Hi"),
            "Connect texts first.",
        ),
        (
            alert("email", json!([1]), false, "{booking_notes}"),
            "The booking values need a booking trigger.",
        ),
    ] {
        assert_eq!(t.wrong(def.clone()).await, wanted, "{def}");
    }
    assert!(
        t.wrong(alert("email", json!([1]), false, "{secret}"))
            .await
            .starts_with("Use only {full_name}")
    );
    let mut booked = alert("email", json!([1]), false, "{booking_notes}");
    booked["triggers"] = json!([{ "type": "booking_made" }]);
    assert_eq!(t.wrong(booked).await, "");
    assert!(
        t.wrong(mailer("go", "Hi", "{booking_notes}"))
            .await
            .starts_with("Use only {first_name}")
    );
    // Someone removed from the business's people can't be told, nor stay in a published draft.
    t.sql(
        "INSERT INTO people (email, role, added_by, added_at, removed_at)
           VALUES ('sam@example.com', 'member', 'x', 1, 2)",
    )
    .await;
    assert_eq!(
        t.wrong(alert("email", json!([1]), false, "Hi")).await,
        "Someone this alert goes to is gone. Pick again."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_stranger_typed_is_one_line_never_a_link_and_never_read_twice() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    let now = highwest::now_ms() + 1_000;
    let mut def = alert(
        "email",
        json!([1]),
        false,
        "{booking_type} {booking_date} {booking_time} at {booking_place}. {booking_notes}|{company}",
    );
    def["triggers"] = json!([{ "type": "booking_made" }]);
    t.live_workflow(def).await;
    t.sql(
        "INSERT INTO booking_types (id, key, name, place, minutes, created_at, updated_at)
           VALUES (7, 'k000000000000000000000', 'Consult', '12 Main Street', 30, 1, 1)",
    )
    .await;
    for (n, name, note, wanted) in [
        (
            1,
            "Ada\nBcc: x@example.net",
            "Left knee\r\nBcc: me",
            "Left knee Bcc: me|",
        ),
        (
            2,
            "{email}",
            "see evil.example/pay",
            "Has a link. Open the booking to read it.|",
        ),
    ] {
        let id = t.named(&format!("c{n}@example.com"), name, now).await;
        t.sql(&format!(
            "UPDATE contacts SET company = 'www.evil.example' WHERE id = {id};
             INSERT INTO bookings (id, kind, type_id, person_email, contact_id, start_at, end_at, note, source, created_at, updated_at)
               VALUES ({n}, 'booking', 7, 'sam@example.com', {id}, 1900000000000 + {n} * 86400000, 1900001800000 + {n} * 86400000, '{note}', 'public', 1, 1)"
        ))
        .await;
        t.db.call(move |c| {
            db::event(
                c,
                "booking_made",
                id,
                None,
                json!({ "bookingId": n, "typeId": 7 }).to_string(),
                &db::Origin::of("booking:7"),
                now,
            )
        })
        .await
        .unwrap();
        t.drain(now).await;
        assert_eq!(t.pass(now).await, 1);
        let m = fake.sends().last().unwrap()["msg"].clone();
        let words = m["text"].as_str().unwrap();
        assert!(
            words.starts_with("Consult ") && words.contains(" at 12 Main Street. "),
            "{words}"
        );
        assert!(words.contains(wanted), "{words}");
        assert!(!words.contains("evil"), "{words}");
        let subject = m["subject"].as_str().unwrap();
        assert!(!subject.contains(['\r', '\n', '@']), "{subject}");
    }
    assert_eq!(
        fake.sends()[1]["msg"]["subject"],
        "New lead: {email}",
        "a merged value is not merged again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alerts_go_whoever_caused_them_up_to_each_ones_share_and_apart_from_customers() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    // The customers' limit is used up, and holds up no alert.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1');
           INSERT INTO messages (channel, direction, to_addr, body, state, created_at, sent_at)
             VALUES ('email', 'out', 'x@example.com', '', 'discarded', unixepoch() * 1000, unixepoch() * 1000)")
        .await;
    t.live_workflow(alert("email", json!([1]), false, "Hi"))
        .await;
    let now = highwest::now_ms() + 1_000;
    let mut n = 0;
    for (actor, share) in [
        (AGENT, 10),
        ("form:1", 30),
        // What is left of the person's hour.
        (ADMIN, 20),
    ] {
        for _ in 0..share + 1 {
            n += 1;
            let id = t.named(&format!("p{n}@example.com"), "P", now).await;
            t.tag_at(id, "go", actor, now).await;
        }
        t.drain(now).await;
        let said = t.said().await;
        assert_eq!(
            said.last().unwrap(),
            "failed: Not sent to Sam: Too many alerts at once",
            "{actor}"
        );
        assert_eq!(said[said.len() - 2], "done: Sending to Sam", "{actor}");
    }
    while t.pass(now).await > 0 {}
    assert_eq!(fake.sends().len(), 60);
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        today.contains("A team alert didn't reach everyone"),
        "{today}"
    );
    // Room again an hour later, and still a day's end to it.
    let later = now + 60 * MIN_MS + 1;
    let id = t.named("later@example.com", "P", later).await;
    t.tag_at(id, "go", AGENT, later).await;
    t.drain(later).await;
    assert_eq!(t.said().await.last().unwrap(), "done: Sending to Sam");
    t.sql("UPDATE team_alerts SET created_at = created_at - 7200000 WHERE error_code IS NULL;
           INSERT INTO team_alerts (run_id, node_id, channel, person, subject, body, cause, state, due_at, created_at)
             WITH RECURSIVE i(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM i WHERE n < 40)
             SELECT 1, 'x' || n, 'email', 'sam@example.com', '', '', 'agent', 'sent', 1, unixepoch() * 1000 - 7200000 FROM i")
        .await;
    let id = t.named("day@example.com", "P", later).await;
    t.tag_at(id, "go", AGENT, later).await;
    t.drain(later).await;
    assert_eq!(
        t.said().await.last().unwrap(),
        "failed: Not sent to Sam: Too many alerts at once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_never_sends_an_alert_twice_and_a_retry_sends_it_once() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    t.live_workflow(alert("email", json!([1]), false, "Hi"))
        .await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.crash_mid_send(now).await;
    assert_eq!(
        highwest::send::reconcile(&t.state, now).await.unwrap(),
        1,
        "looked at once"
    );
    assert_eq!(highwest::send::reconcile(&t.state, now).await.unwrap(), 0);
    assert_eq!(t.pass(now + DAY_MS / 2).await, 0);
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(t.said().await, ["failed: Not sure it reached Sam"]);

    // The provider is down, then up.
    let bo = t.named("cy@example.com", "Cy", now).await;
    fake.set(|s| s.send_status = 429);
    t.tag_at(bo, "go", ADMIN, now).await;
    t.drain(now).await;
    t.pass(now).await;
    let state = "SELECT state FROM team_alerts ORDER BY id DESC LIMIT 1";
    assert_eq!(t.sql_text(state).await, "queued");
    fake.set(|s| s.send_status = 200);
    assert_eq!(t.pass(now).await, 0, "not before its next try");
    assert_eq!(t.pass(now + 2 * MIN_MS).await, 1);
    assert_eq!(t.sql_text(state).await, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_queued_or_due_before_a_restore_goes_after_it() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    t.live_workflow(alert("email", json!([1]), false, "Hi"))
        .await;
    let now = highwest::now_ms();
    for (n, drained) in [(1, true), (2, false)] {
        let id = t.named(&format!("p{n}@example.com"), "P", now).await;
        t.tag_at(id, "go", ADMIN, now).await;
        if drained {
            t.drain(now).await;
        }
    }
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    let at = now + 1_000;
    t.db.call(move |c| engine::pause_if_restored(c, &marker, at))
        .await
        .unwrap();
    assert_eq!(t.pass(at).await, 0);
    t.db.call(move |c| engine::resume(c, ADMIN, at))
        .await
        .unwrap();
    t.drain(at + 1_000).await;
    assert_eq!(t.pass(at + 1_000).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(
        t.said().await,
        [
            "failed: Not sure it reached Sam",
            "skipped: It was from before a restore"
        ]
    );
    // What happens from now on is news again. A late one is not.
    for (n, due, wanted) in [
        (3, at + 2_000, 1),
        (4, at + 3_000, 0), // looked at two days late
    ] {
        let id = t.named(&format!("p{n}@example.com"), "P", due).await;
        t.tag_at(id, "go", ADMIN, due).await;
        let run = if wanted == 1 { due } else { due + 2 * DAY_MS };
        t.drain(run).await;
        assert_eq!(t.pass(run).await, wanted, "{n}");
    }
    assert_eq!(
        t.said().await.last().unwrap(),
        "skipped: More than a day late"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_alert_goes_nowhere_once_the_run_is_stopped_or_the_workflow_is_off() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    let id = t
        .live_workflow(alert("email", json!([1]), false, "Hi"))
        .await;
    let now = highwest::now_ms() + 1_000;
    for n in 1..=2 {
        let contact = t.named(&format!("p{n}@example.com"), "P", now).await;
        t.tag_at(contact, "go", ADMIN, now).await;
    }
    t.drain(now).await;
    let run = t.sql_i64("SELECT min(id) FROM runs").await;
    t.db.call(move |c| engine::stop_run(c, run, ADMIN, now))
        .await
        .unwrap();
    t.db.call(move |c| {
        engine::switch(c, id, false, ADMIN, now)?;
        engine::switch(c, id, true, ADMIN, now)
    })
    .await
    .unwrap();
    assert_eq!(t.pass(now).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(
        t.said().await,
        ["failed: Not sent to Sam: The workflow was stopped first"; 2]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_goes_only_to_a_saved_number_that_has_not_said_stop() {
    let (t, fake) = text_setup("twilio").await;
    staffed(&t).await;
    assert_eq!(
        t.wrong(alert("text", json!([1]), false, "Hi")).await,
        "Add a mobile number for everyone this texts."
    );
    t.live_workflow(alert("text", json!([2]), true, "New lead: {full_name}"))
        .await;
    let now = highwest::now_ms() + 1_000;
    let tell = async |n: i64, at: i64| {
        let id = t.named(&format!("p{n}@example.com"), "Ada", at).await;
        t.sql(&format!(
            "UPDATE contacts SET owner_email = 'sam@example.com' WHERE id = {id}"
        ))
        .await;
        t.tag_at(id, "go", "form:1", at).await;
        t.drain(at).await;
    };
    tell(1, now).await;
    while t.pass(now).await > 0 {}
    let sends = fake.sends();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["msg"]["To"], BO_PHONE);
    assert!(
        sends[0]["msg"]["Body"]
            .as_str()
            .unwrap()
            .starts_with("New lead: Ada")
    );
    assert_eq!(
        t.said().await,
        ["failed: Not sent to Sam: No mobile number in Settings. Sent to Bo"]
    );
    // STOP between the alert being queued and it going, then one after it.
    tell(2, now).await;
    t.db.call(move |c| inbox::opt_out(c, "text", BO_PHONE, "provider", now, now))
        .await
        .unwrap();
    assert_eq!(t.pass(now).await, 0);
    tell(3, now).await;
    assert_eq!(t.pass(now).await, 0);
    for said in &t.said().await[1..] {
        assert!(said.contains("Not sent to Bo: They texted STOP"), "{said}");
    }
    // Their own START brings alerts back, though no contact ever consented with that number.
    t.db.call(move |c| inbox::opt_in(c, "text", BO_PHONE, "provider", now + 1, now + 1))
        .await
        .unwrap();
    tell(4, now).await;
    assert_eq!(t.pass(now).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_saves_a_number_and_only_one_that_can_be_texted() {
    let t = setup().await;
    staffed(&t).await;
    for role in ["member", "viewer"] {
        let (status, _) = t
            .page_post("/settings/alerts", role, "person=1&mobile=4155550123")
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = t.get("/settings/alerts", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let kept = "SELECT coalesce(mobile, '-') || ' ' || coalesce(mobile_by, '-') FROM staff WHERE email = 'sam@example.com'";
    assert_eq!(t.sql_text(kept).await, "- -");
    let (status, page) = t
        .page_post(
            "/settings/alerts",
            "admin",
            "person=1&mobile=%2B442071234567",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Use a US or Canadian mobile number"),
        "{page}"
    );
    let (status, _) = t
        .page_post("/settings/alerts", "admin", "person=1&mobile=415-555-0123")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_text(kept).await, format!("+14155550123 {ADMIN}"));
    let (_, _, page) = t.get("/settings/alerts", Some(&t.person("admin"))).await;
    assert!(page.contains("(415) 555-0123") && page.contains("has agreed to get work alerts"));
    t.page_post("/settings/alerts", "admin", "person=1&mobile=")
        .await;
    assert!(t.sql_text(kept).await.starts_with("- "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_the_test_and_the_publish_page_say_who_is_told() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    let tok = t.person("member");
    let (id, _) =
        t.db.call(|c| {
            engine::create(
                c,
                "Leads",
                &json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": null, "nodes": {} }),
                ADMIN,
                T0,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        add(&t, &tok, id, "", "start", "alert_team").await,
        StatusCode::SEE_OTHER
    );
    let node = t
        .sql_text(&format!(
            "SELECT draft ->> 'start' FROM workflows WHERE id = {id}"
        ))
        .await;
    let (status, _, page) = save_step(
        &t,
        &tok,
        id,
        &node,
        &[
            ("person.1", "true"),
            ("toOwner", "true"),
            ("subject", "New lead: {full_name}"),
            ("body", "Call {phone}"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        t.sql_text(&format!(
            "SELECT json_extract(draft, '$.v') || (draft -> '$.nodes.{node}' ->> 'people') || (draft -> '$.nodes.{node}' ->> 'toOwner') FROM workflows WHERE id = {id}"
        ))
        .await,
        "2[1]1"
    );
    some_fields(&t).await;
    let page = t
        .page_of_admin(&format!("/workflows/{id}?step={node}"))
        .await;
    assert!(
        page.contains("Custom fields you can use: {field.alert_subject} {field.alert_text}"),
        "{page}"
    );
    let page = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
    for words in [
        "Team alerts in this draft",
        "Step 1: Sam and the contact's owner, by email",
        "Subject: New lead: {full_name}",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
    let page = t
        .page_of_admin(&format!("/workflows/{id}?panel=test&contact=sample"))
        .await;
    assert!(page.contains("Would email Sam"), "{page}");
    assert!(page.contains("New lead: Sam Sample"), "{page}");
    assert!(fake.sends().is_empty());
    assert_eq!(t.sql_i64("SELECT count(*) FROM team_alerts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_draft_names_people_by_id_and_waits_for_an_admin() {
    let (t, _) = mail_setup().await;
    staffed(&t).await;
    let (key, _) = t.key("Sync", true, false).await;
    let (_, out) = t.v1(&key, "list_staff", json!({})).await;
    assert_eq!(out["staff"][0]["id"], 2, "{out}");
    assert!(!out.to_string().contains(BO_PHONE), "{out}");
    let draft = |people: Value| json!({ "name": "Told", "definition": alert("email", people, false, "Hi {phone}") });
    let (status, out) = t.v1(&key, "save_workflow_draft", draft(json!([2]))).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(out["workflow"]["untrusted"]["problems"], json!([]), "{out}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows WHERE name = 'Told' AND live_version_id IS NULL")
            .await,
        1
    );
    let mut typed = draft(json!(["evil@example.net"]));
    typed["name"] = "Typed".into();
    let (_, out) = t.v1(&key, "save_workflow_draft", typed).await;
    assert_eq!(
        out["workflow"]["untrusted"]["problems"][0]["message"],
        "Name people by their id, and toOwner as true or false.",
        "{out}"
    );
}

/// A key an admin made by hand writes both fields, then adds the tag that starts the workflow.
async fn told_by_key(t: &T, key: &str, contact: i64, subject: &str, text: &str) {
    for (tool, input) in [
        (
            "tag_contact",
            json!({ "contactId": contact, "remove": ["go"] }),
        ),
        (
            "update_contact",
            json!({ "contactId": contact, "patch": { "fields": { "alert_subject": subject, "alert_text": text } } }),
        ),
        (
            "tag_contact",
            json!({ "contactId": contact, "add": ["go"] }),
        ),
    ] {
        let (status, out) = t.v1(key, tool, input).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {out}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_made_keys_own_words_reach_the_team_whole_and_a_strangers_do_not() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    some_fields(&t).await;
    let mut def = alert("email", json!([1]), false, "{field.alert_text}");
    def["nodes"]["a"]["subject"] = "{field.alert_subject}".into();
    let id = t.live_workflow(def.clone()).await;
    let now = highwest::now_ms() + 10_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let (key, _) = t.key("Alerts", true, false).await;
    told_by_key(&t, &key, ada, "Leak at Ada's", TEXT).await;
    t.drain(now).await;
    assert_eq!(t.pass(now).await, 1);
    let link = format!("\n\nOpen in HighWest: {ISS}/contacts/{ada}");
    let last = || {
        let m = fake.sends().last().unwrap()["msg"].clone();
        ["subject", "text"].map(|k| m[k].as_str().unwrap().to_owned())
    };
    assert_eq!(
        last(),
        ["Leak at Ada's".to_owned(), format!("{TEXT}{link}")]
    );
    assert_eq!(
        t.sql_text("SELECT cause FROM team_alerts").await,
        "outside",
        "a key an admin made by hand has the outsiders' share, not the agents'"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);

    // The test shows the same words, with nothing written.
    let page = t
        .page_of_admin(&format!("/workflows/{id}?panel=test&contact={ada}"))
        .await;
    assert!(page.contains("Roof leak at 5 High St"), "{page}");
    assert!(!page.contains("{field.alert_text}\u{201d}"), "{page}");

    // A value is filled in once, never read as a template itself.
    told_by_key(&t, &key, ada, "{email}", "{phone} {field.alert_subject}").await;
    t.drain(now).await;
    t.pass(now).await;
    assert_eq!(
        last(),
        [
            "{email}".to_owned(),
            format!("{{phone}} {{field.alert_subject}}{link}")
        ]
    );

    // The same words from a form, say: one line, and none with a link. The team is told all the
    // same, with the way to the contact.
    for (text, wanted) in [
        ("One\nTwo", format!("OneTwo{link}")),
        (TEXT, link.trim_start().to_owned()),
    ] {
        t.sql(&format!(
            "UPDATE contact_fields SET trusted = 0, value = iif(field_id = 1, 'Hello', '{text}');
             DELETE FROM contact_tags"
        ))
        .await;
        t.tag_at(ada, "go", "form:1", now).await;
        t.drain(now).await;
        assert_eq!(t.pass(now).await, 1);
        assert_eq!(last(), ["Hello".to_owned(), wanted]);
    }

    // Archived since it was published: still filled in, never shown as braces, and no new draft
    // may name it.
    t.sql("DELETE FROM contact_fields").await;
    told_by_key(&t, &key, ada, "Still here", TEXT).await;
    t.sql(
        "UPDATE custom_fields SET archived_at = 1; DELETE FROM contact_fields WHERE field_id = 1",
    )
    .await;
    t.drain(now).await;
    t.pass(now).await;
    assert_eq!(
        last(),
        ["Alert from HighWest".to_owned(), format!("{TEXT}{link}")]
    );
    assert!(
        t.wrong(def)
            .await
            .ends_with("or a custom field, like {field.size}.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_field_is_cut_and_never_costs_an_alert_its_link() {
    let long = "é{ ~ ".repeat(1_000);
    let (t, fake) = text_setup("twilio").await;
    staffed(&t).await;
    some_fields(&t).await;
    t.live_workflow(alert(
        "text",
        json!([2]),
        false,
        &"{field.alert_text}".repeat(3),
    ))
    .await;
    let now = highwest::now_ms() + 10_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let (key, _) = t.key("Alerts", true, false).await;
    let link = format!("\n\nOpen in HighWest: {ISS}/contacts/{ada}");
    for text in [&long, &"\u{1f6a8}".repeat(5_000)] {
        told_by_key(&t, &key, ada, "x", text).await;
        t.drain(now).await;
        assert_eq!(t.pass(now).await, 1, "{:?}", t.said().await);
        let sent = fake.sends().last().unwrap()["msg"]["Body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(sent.ends_with(&link), "{sent}");
        assert_eq!(highwest::texts::segments(&sent).1, 10);
    }

    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    // The first half can take longer than the ten seconds on a busy machine.
    let now = highwest::now_ms() + 10_000;
    some_fields(&t).await;
    t.live_workflow(alert(
        "email",
        json!([1]),
        false,
        &"{field.alert_text}".repeat(20),
    ))
    .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let (key, _) = t.key("Alerts", true, false).await;
    told_by_key(&t, &key, ada, "x", &long).await;
    t.drain(now).await;
    assert_eq!(t.pass(now).await, 1);
    let m = fake.sends().last().unwrap()["msg"].clone();
    let sent = m["text"].as_str().unwrap();
    assert_eq!(sent.chars().count(), 50_000);
    assert!(
        sent.ends_with(&format!("/contacts/{ada}")),
        "{}",
        &sent[sent.len() - 80..]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_alert_holds_while_its_workflow_is_paused() {
    let (t, fake) = mail_setup().await;
    staffed(&t).await;
    let now = highwest::now_ms() + 1_000;
    let id = t
        .live_workflow(alert("email", json!([1]), false, "New"))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.hold(id, true, now).await;
    t.pass(now).await;
    assert!(fake.sends().is_empty());
    let wake = t.db.call(move |c| engine::next_wake(c, now)).await.unwrap();
    assert_eq!(wake, None);
    t.hold(id, false, now + MIN_MS).await;
    t.pass(now + MIN_MS).await;
    assert_eq!(fake.sends().len(), 1);
}
