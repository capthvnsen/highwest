//! What a published workflow sends with nobody clicking, what still waits for a person, and what
//! stops a message that is queued but has not gone.

use super::texts::{ADA_PHONE, text_setup};
use super::*;

const AGENT: &str = "agent:a1:member@example.com";

impl T {
    /// Finished runs' messages, queued at night for the morning: when they are due.
    async fn overnight(&self) -> (i64, i64) {
        let night = highwest::now_ms() + 12 * 3_600_000;
        assert_eq!(self.pass(night).await, 0);
        let due = self
            .sql_i64("SELECT max(due_at) FROM messages WHERE state = 'queued'")
            .await;
        assert!(due > night && due - night < DAY_MS);
        (night, due)
    }

    async fn approvals(&self) -> i64 {
        self.sql_i64("SELECT count(*) FROM messages WHERE approved_by IS NOT NULL")
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_lead_gets_an_email_with_nobody_clicking() {
    let (t, fake) = mail_setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": form }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Thanks", "body": "We got it.", "next": null } } }))
        .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[("name", "Ada"), ("email", "ada@example.com")],
    );
    w.arrive(&t).await;
    t.drain(highwest::now_ms() + 1_000).await;
    assert_eq!(t.pass(highwest::now_ms() + 1_000).await, 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "ada@example.com");
    assert_eq!(t.outbox().await, ["sent - -"]);
    assert_eq!(t.approvals().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_lead_gets_a_text_only_with_consent_and_no_opt_out() {
    let (t, fake) = text_setup("twilio").await;
    let (form, key, consent) = form_with_phone_and_consent(&t).await;
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": form }], "start": "a", "nodes": {
        "a": { "type": "send_text", "body": "Thanks, we got it.", "next": null } } }))
        .await;
    let consent = consent.to_string();
    let mut w = Strangers::new();
    for (name, email, phone, agreed) in [
        ("Ada", "ada@example.com", ADA_PHONE, true),
        ("Bo", "bo@example.com", "+14155550177", false),
        ("Cy", "cy@example.com", "+14155550178", true),
    ] {
        let mut pairs = vec![("name", name), ("email", email), ("phone", phone)];
        if agreed {
            pairs.push(("consent", &consent));
        }
        w.form(&key, ago_ms(1_000), &pairs);
    }
    w.arrive(&t).await;
    let now = highwest::now_ms() + 1_000;
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["queued - -"; 2]);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM run_steps WHERE result = 'No consent to texts'")
            .await,
        1
    );
    // Cy opts out between the message being queued and it going.
    t.db.call(move |c| inbox::opt_out(c, "text", "+14155550178", "provider", now, now))
        .await
        .unwrap();
    while t.pass(now).await > 0 {}
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(t.outbox().await, ["sent - -", "failed - opted_out"]);
    assert_eq!(t.approvals().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_what_an_agent_an_import_or_an_unknown_actor_causes_waits() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    // (who, the message, whether it counts as a stranger's)
    for (actor, wanted, stranger) in [
        (ADMIN, "queued - -", 0),
        ("form:1", "queued - -", 1),
        ("hook:1", "queued - -", 1),
        ("booking:1", "queued - -", 1),
        ("provider", "queued - -", 1),
        ("schedule", "queued - -", 0),
        (AGENT, "waiting agent -", 0),
        ("cx", "waiting agent -", 0),
        ("voice", "waiting agent -", 0),
        ("import:admin@example.com", "waiting - -", 0),
        ("something:new", "waiting - -", 0),
    ] {
        let n = t.sql_i64("SELECT count(*) FROM contacts").await;
        let id = t.named(&format!("p{n}@example.com"), "P", now).await;
        t.tag_at(id, "go", actor, now).await;
        t.drain(now).await;
        assert_eq!(t.outbox().await.last().unwrap(), wanted, "{actor}");
        assert_eq!(
            t.sql_i64("SELECT by_stranger IS 1 FROM messages ORDER BY id DESC LIMIT 1")
                .await,
            stranger,
            "{actor}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_is_held_down_a_chain_of_workflows_and_when_it_joins_midway() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms();
    // One passes the contact on at once; the other waits for a tag first.
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "first" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "go", "next": null } } }))
        .await;
    t.live_workflow(json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "later" }], "start": "w", "nodes": {
        "w": { "type": "wait", "event": { "type": "tag_added", "tag": "paid" }, "limit": { "days": 2 }, "happened": "a", "next": null },
        "a": { "type": "add_tag", "tag": "go", "next": null } } }))
        .await;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let import = "import:admin@example.com";
    for (tags, wanted) in [
        (vec![("first", ADMIN)], "queued - -"),
        (vec![("first", import)], "waiting - -"),
        (vec![("later", ADMIN), ("paid", ADMIN)], "queued - -"),
        (vec![("later", ADMIN), ("paid", import)], "waiting - -"),
        (vec![("later", import), ("paid", ADMIN)], "waiting - -"),
        (
            vec![("later", "form:1"), ("paid", AGENT)],
            "waiting agent -",
        ),
    ] {
        let n = t.sql_i64("SELECT count(*) FROM contacts").await;
        let id = t.named(&format!("p{n}@example.com"), "P", now).await;
        for (tag, actor) in &tags {
            t.tag_at(id, tag, actor, now).await;
            t.drain(now).await;
        }
        assert_eq!(t.outbox().await.len() as i64, n + 1, "{tags:?}");
        assert_eq!(t.outbox().await.last().unwrap(), wanted, "{tags:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outside_sending_hours_a_forms_message_waits_for_morning() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", "form:1", now).await;
    t.drain(now).await;
    let (_, due) = t.overnight().await;
    assert_eq!(t.outbox().await, ["queued - -"]);
    assert_eq!(t.pass(due).await, 1);
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_a_limit_a_workflows_message_is_put_off_and_holds_up_nobody() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    // Ada has had her three today, the first an hour ago.
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
         SELECT {ada}, 'email', 'out', 'ada@example.com', 'x', 'sent', {at}, {at} FROM (VALUES (1), (2), (3))",
        at = now - 3_600_000
    ))
    .await;
    t.tag_at(ada, "go", "form:1", now).await;
    t.tag_at(bo, "go", "form:1", now).await;
    t.drain(now).await;
    let now = highwest::now_ms();
    while t.pass(now).await > 0 {}
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "bo@example.com");
    // The scheduler sleeps until then instead of looking again and again.
    let due = t
        .sql_i64("SELECT due_at FROM messages WHERE state = 'queued'")
        .await;
    assert!(due >= now + 60_000 && due < now + DAY_MS, "{due} {now}");
    assert_eq!(
        t.db.call(move |c| engine::next_wake(c, now)).await.unwrap(),
        Some(due)
    );
    assert_eq!(t.pass(due).await, 1);
    assert_eq!(fake.sends()[1]["msg"]["to"], "ada@example.com");

    // The app's own limit is reached: put off, then sent once it lifts.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')")
        .await;
    let cy = t.named("cy@example.com", "Cy", due).await;
    t.tag_at(cy, "go", "form:1", due).await;
    t.drain(due).await;
    assert_eq!(t.pass(due).await, 0);
    assert_eq!(t.outbox().await.last().unwrap(), "queued - -");
    let lifts = t
        .sql_i64("SELECT due_at FROM messages WHERE state = 'queued'")
        .await;
    assert!(lifts > due);
    // Sending hours count again when it lifts.
    let mut at = lifts;
    while t.pass(at).await == 0 {
        let next = t
            .sql_i64("SELECT due_at FROM messages WHERE state = 'queued'")
            .await;
        assert!(next > at && next < due + 3 * DAY_MS, "{next} {at}");
        at = next;
    }
    assert_eq!(fake.sends().len(), 3);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state = 'failed'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_put_off_for_three_days_waits_for_a_person() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')")
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
         VALUES ({bo}, 'email', 'out', 'bo@example.com', 'x', 'sent', {now}, {now})"
    ))
    .await;
    t.tag_at(ada, "go", "form:1", now).await;
    t.drain(now).await;
    t.sql(&format!(
        "UPDATE messages SET created_at = created_at - {} WHERE state = 'queued'",
        5 * DAY_MS / 2
    ))
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(t.outbox().await[1], "waiting late -");
    let today = t.get("/today", Some(&t.person("member"))).await.2;
    assert!(today.contains("ada@example.com"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_sixty_an_hour_a_strangers_message_waits_and_a_persons_does_not() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO messages (channel, direction, our_id, to_addr, body, state, created_at, by_stranger)
         SELECT 'email', 'out', printf('s%021d', i), 'x@example.net', 'x', 'discarded', {now}, 1 FROM n"
    ))
    .await;
    for (at, actor, wanted) in [
        (now, "form:1", "waiting form -"),
        (now, "provider", "waiting - -"),
        (now, ADMIN, "queued - -"),
        (now, "schedule", "queued - -"),
        (now + 3_600_000, "form:1", "queued - -"),
    ] {
        let n = t.sql_i64("SELECT count(*) FROM contacts").await;
        let id = t.named(&format!("p{n}@example.com"), "P", at).await;
        t.tag_at(id, "go", actor, at).await;
        t.drain(at).await;
        assert_eq!(t.outbox().await.last().unwrap(), wanted, "{actor} {at}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_a_stop_an_archive_or_turning_off_takes_a_finished_runs_message_back() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    let wf = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let keeps = t.live_workflow(mailer("keep", "Hi", "Hello")).await;
    t.sql(&format!(
        "UPDATE workflows SET settings = '{{\"reentry\":false,\"stopOnReply\":false}}' WHERE id = {keeps}"
    ))
    .await;
    let mut ids = Vec::new();
    for (email, tag) in [
        ("reply@example.com", "go"),
        ("keep@example.com", "keep"),
        ("stop@example.com", "go"),
        ("archive@example.com", "go"),
        ("sending@example.com", "go"),
        ("off@example.com", "go"),
    ] {
        let id = t.named(email, "P", now).await;
        t.tag_at(id, tag, "form:1", now).await;
        t.drain(now).await;
        ids.push(id);
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'done'")
            .await,
        6
    );
    let (night, due) = t.overnight().await;
    let state = async |contact: i64| {
        t.sql_text(&format!(
            "SELECT state FROM messages WHERE contact_id = {contact}"
        ))
        .await
    };
    let [reply, keep, stop, archive, sending, off] = ids[..] else {
        unreachable!()
    };
    t.sql(&format!(
        "UPDATE messages SET state = 'sending' WHERE contact_id = {sending}"
    ))
    .await;
    let run = t
        .sql_i64(&format!("SELECT id FROM runs WHERE contact_id = {stop}"))
        .await;
    // The run's page offers to stop it while its message is still to go.
    let member = t.person("member");
    let page = t.get(&format!("/runs/{run}"), Some(&member)).await.2;
    assert!(page.contains(&format!("/runs/{run}/stop")), "{page}");
    t.db.call(move |c| {
        for id in [reply, keep, sending] {
            engine::replied(c, id, night)?;
        }
        assert!(matches!(
            engine::stop_run(c, run, ADMIN, night)?,
            engine::RunStopped::Yes
        ));
        assert!(matches!(
            engine::stop_run(c, run, ADMIN, night)?,
            engine::RunStopped::AlreadyEnded
        ));
        db::archive_contact(c, archive, ADMIN, night)?;
        Ok(())
    })
    .await
    .unwrap();
    // Restored before morning, the archived contact is still not written to.
    t.sql(&format!(
        "UPDATE contacts SET archived_at = NULL WHERE id = {archive}"
    ))
    .await;
    let page = t.get(&format!("/runs/{run}"), Some(&member)).await.2;
    assert!(!page.contains(&format!("/runs/{run}/stop")), "{page}");
    assert_eq!(state(reply).await, "discarded");
    assert_eq!(state(keep).await, "queued");
    assert_eq!(state(stop).await, "discarded");
    assert_eq!(state(archive).await, "discarded");
    assert_eq!(state(sending).await, "sending");
    assert_eq!(state(off).await, "queued");
    // Off and on again before morning.
    for on in [false, true] {
        t.db.call(move |c| engine::switch(c, wf, on, ADMIN, night))
            .await
            .unwrap();
    }
    assert_eq!(state(off).await, "discarded");
    t.sql(&format!(
        "UPDATE messages SET state = 'discarded' WHERE contact_id = {sending}"
    ))
    .await;
    assert_eq!(t.pass(due).await, 1);
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "keep@example.com");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_is_told_messages_send_by_themselves_before_turning_a_workflow_on() {
    let (t, _fake) = mail_setup().await;
    let told = "Once this workflow is on, its messages send by themselves, except those an agent or an import causes.";
    let admin = t.person("admin");
    let sends = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let tags = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "x" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "y", "next": null } } }))
        .await;
    for (id, says) in [(sends, true), (tags, false)] {
        let path = format!("/workflows/{id}");
        let page = t.get(&path, Some(&admin)).await.2;
        assert!(!page.contains(told), "already on: {page}");
        t.db.call(move |c| engine::switch(c, id, false, ADMIN, highwest::now_ms()))
            .await
            .unwrap();
        let page = t.get(&path, Some(&admin)).await.2;
        assert_eq!(page.contains(told), says, "{page}");
        let page = t.get(&format!("{path}/publish"), Some(&admin)).await.2;
        assert_eq!(page.contains(told), says, "{page}");
    }
}
