//! Workflows a business brings from another CRM (issues #48 and #49), built and run whole.

use super::canvas::{save_step, save_trigger};
use super::texts::{ADA_PHONE, hold_twilio_call, text_setup, twilio_call_status};
use super::*;

const NY: &str = "America/New_York";
/// Fri 8 March 2030, 09:00 in New York. Clocks go forward on Sunday the 10th at 02:00.
const FRI_9: i64 = 1_899_208_800_000;
const HOUR: i64 = 60 * MIN_MS;
/// Tue 12 and Thu 14 March 2030, 09:00 and 08:00 local, an hour earlier in universal time.
const TUE_9: i64 = 1_899_550_800_000;
const THU_8: i64 = TUE_9 + 2 * DAY_MS - HOUR;

async fn zone(t: &T, name: &str) {
    t.sql(&format!(
        "UPDATE settings SET value = '{name}' WHERE key = 'time_zone';
         INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-23:59')"
    ))
    .await;
}

async fn team(t: &T) {
    t.sql(
        "DELETE FROM staff;
         INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1);
         INSERT INTO staff (email, name, last_seen_at) VALUES ('bo@example.com', 'Bo', 1)",
    )
    .await;
}

async fn runs(t: &T, workflow: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(state || ' ' || coalesce(end_reason, '-'), '; ' ORDER BY id), '')
         FROM runs WHERE workflow_id = {workflow}"
    ))
    .await
}

async fn steps(t: &T, workflow: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(s.node_id || ':' || s.state || ':' || coalesce(s.result, ''), '; ' ORDER BY r.id, s.started_at, s.node_id), '')
         FROM run_steps s JOIN runs r ON r.id = s.run_id WHERE r.workflow_id = {workflow}"
    ))
    .await
}

fn call(w: &mut Strangers, key: &str, at: i64, from: &str, sid: &str, status: &str) {
    hold_twilio_call(w, key, at, &twilio_call_status(from, sid, status), None);
}

async fn problem(t: &T, def: Value) -> String {
    t.db.call(move |c| engine::validate(c, &def))
        .await
        .unwrap()
        .first()
        .map_or(String::new(), |p| p.1.to_owned())
}

/// One step, started by the tag "go".
fn one(step: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": { "a": step } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn case_a_a_finished_call_waits_for_a_tag_then_tells_the_team() {
    let (t, _fake) = text_setup("twilio").await;
    team(&t).await;
    fields::some_fields(&t).await;
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)",
    )
    .await;
    let workflow = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "call_ended" }], "start": "w", "nodes": {
            "w": { "type": "wait", "event": { "type": "tag_added", "tag": "qualified", "already": true },
                   "limit": { "days": 1 }, "happened": "i", "next": null },
            "i": { "type": "if", "when": { "any": [
                    { "field": "opted_out", "op": "any" }, { "field": "tag", "op": "has", "value": "do not call" } ] },
                   "yes": null, "no": "t" },
            "t": { "type": "alert_team", "channel": "email", "people": [1], "toOwner": false,
                   "subject": "Call from {full_name}", "body": "Size {field.size}, {phone}", "next": "r" },
            "r": { "type": "remove_tag", "tag": "qualified", "next": "n" },
            "n": { "type": "add_tag", "tag": "handed over", "next": null } } }))
        .await;
    let key = t.text_key().await;
    let at = highwest::now_ms() - 1_000;
    let ada = t.named("ada@example.com", "Ada", at).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada};
         INSERT INTO contact_fields (contact_id, field_id, value, trusted) VALUES ({ada}, 4, 'Large', 1)"
    ))
    .await;
    let mut w = Strangers::new();
    call(&mut w, &key, at, ADA_PHONE, "CA1", "completed");
    // The provider says it twice: one run.
    call(&mut w, &key, at + 1, ADA_PHONE, "CA1", "completed");
    w.arrive(&t).await;
    let now = highwest::now_ms() + 1_000;
    t.drain(now).await;
    assert_eq!(runs(&t, workflow).await, "waiting -");
    t.tag_at(ada, "qualified", ADMIN, now + 1_000).await;
    t.drain(now + 1_000).await;
    assert_eq!(t.tags(ada).await, ["handed over"]);
    assert_eq!(
        t.sql_text("SELECT subject || ' | ' || body FROM team_alerts")
            .await
            .split("\n\n")
            .next()
            .unwrap(),
        "Call from Ada | Size Large, (415) 555-0123"
    );

    // Already tagged when the next call ends: straight on. Opted out of texts alone: no alert.
    t.tag_at(ada, "qualified", ADMIN, now + 2_000).await;
    t.sql(&format!(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note) VALUES ('text', '{ADA_PHONE}', 'out', 'keyword', 1, 1, 'x')"
    ))
    .await;
    let mut w = Strangers::new();
    call(
        &mut w,
        &key,
        highwest::now_ms(),
        ADA_PHONE,
        "CA2",
        "completed",
    );
    w.arrive(&t).await;
    t.drain(now + 3_000).await;
    assert!(
        steps(&t, workflow)
            .await
            .contains("w:done:They already had the tag"),
        "{}",
        steps(&t, workflow).await
    );
    assert_eq!(t.tags(ada).await, ["handed over", "qualified"]);
    assert_eq!(t.sql_i64("SELECT count(*) FROM team_alerts").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_starts_a_workflow_once_and_only_a_message_is_a_voicemail() {
    let (t, _fake) = text_setup("twilio").await;
    let key = t.text_key().await;
    let at = highwest::now_ms();
    // Nobody listens: an answered call makes no contact.
    let mut w = Strangers::new();
    call(&mut w, &key, at, "+14155550160", "CA0", "completed");
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);

    let def = |triggers: Value| json!({ "v": 1, "triggers": triggers, "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "called" } } });
    // Nothing takes a message on this number, so a voicemail start says so.
    let voicemail = json!([{ "type": "call_ended", "voicemail": true }]);
    assert_eq!(
        problem(&t, def(voicemail)).await,
        "Turn on the AI receptionist first: it is what takes a message."
    );
    let both = t
        .live_workflow(def(
            json!([{ "type": "call_missed" }, { "type": "call_ended" }]),
        ))
        .await;
    let missed = t
        .live_workflow(def(json!([{ "type": "call_missed" }])))
        .await;
    let mut w = Strangers::new();
    call(&mut w, &key, at, "+14155550161", "CA1", "no-answer");
    call(&mut w, &key, at, "+14155550162", "CA2", "completed");
    w.arrive(&t).await;
    t.drain(highwest::now_ms() + 1_000).await;
    // The missed call is a finished one too, and starts the workflow with both starts once.
    assert_eq!(runs(&t, both).await, "done finished; done finished");
    assert_eq!(runs(&t, missed).await, "done finished");
    assert_eq!(
        t.sql_text("SELECT group_concat(source || ' ' || text_consent) FROM contacts")
            .await,
        "call none,call none"
    );
}

/// Case B as the editor saves it.
fn case_b() -> Value {
    json!({ "v": 2, "start": "i",
        "triggers": [{ "type": "call_ended" }, { "type": "tag_added", "tag": "call back" }, { "type": "contact_replied" }],
        "nodes": {
            "i": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "cooldown" }] }, "yes": null, "no": "a" },
            "a": { "type": "add_tag", "tag": "cooldown", "next": "t" },
            "t": { "type": "add_task", "title": "Call {full_name}", "body": "They got in touch. Ring {phone}.",
                   "dueInDays": 0, "fallback": "bo@example.com", "next": "w" },
            "w": { "type": "wait", "for": { "days": 7 }, "next": "r" },
            "r": { "type": "remove_tag", "tag": "cooldown", "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn case_b_a_call_a_tag_or_a_reply_makes_one_task_a_week_for_the_right_person() {
    let (t, _fake) = text_setup("twilio").await;
    team(&t).await;
    let workflow = t.live_workflow(case_b()).await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}', owner_email = 'sam@example.com' WHERE id = {ada}"
    ))
    .await;
    let bea = t.named("bea@example.com", "Bea", now).await;
    let key = t.text_key().await;
    let mut w = Strangers::new();
    call(
        &mut w,
        &key,
        highwest::now_ms(),
        ADA_PHONE,
        "CA1",
        "completed",
    );
    w.arrive(&t).await;
    t.tag_at(bea, "call back", ADMIN, now).await;
    t.drain(now).await;
    let tasks = "SELECT group_concat(title || ' / ' || body || ' / ' || owner_email, '; ' ORDER BY id) FROM tasks";
    let first = t.sql_text(tasks).await;
    assert!(
        first.contains("Call Ada / They got in touch. Ring (415) 555-0123. / sam@example.com")
            && first.contains("Call Bea / They got in touch. Ring . / bo@example.com"),
        "{first}"
    );
    let (_, _, page) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(
        page.contains("They got in touch. Ring (415) 555-0123."),
        "{page}"
    );

    // In the week nothing new comes of it; after it, the tag is off and the next one counts.
    t.tag_at(ada, "call back", ADMIN, now + DAY_MS).await;
    t.drain(now + DAY_MS).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM tasks").await, 2);
    t.drain(now + 7 * DAY_MS).await;
    assert_eq!(t.tags(ada).await, ["call back"]);
    assert!(!runs(&t, workflow).await.contains("waiting"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn case_c_a_post_acts_only_on_a_known_contact_and_opts_a_bounce_out_of_email() {
    let t = setup().await;
    team(&t).await;
    fields::some_fields(&t).await;
    fields::field(&t, "Last sent", "date", "").await;
    let stage = stage_ids(&t).await[0].0;
    let workflow = t
        .live_workflow(json!({ "v": 2, "start": "d",
            "triggers": [{ "type": "webhook", "email": "/email", "existingOnly": true,
                "save": [{ "name": "event", "path": "/event" }, { "name": "at", "path": "/at" }] }],
            "nodes": {
                "d": { "type": "update_field", "field": "last_sent", "value": "{at}", "next": "i" },
                "i": { "type": "if", "when": { "any": [
                        { "field": "value", "name": "event", "op": "is", "value": "unsubscribed" },
                        { "field": "value", "name": "event", "op": "is", "value": "bounced" } ] }, "yes": "o", "no": "c" },
                "o": { "type": "opt_out", "channel": "email", "next": null },
                "c": { "type": "create_deal", "title": "Reply", "stageId": stage, "owner": "bo@example.com", "next": "t" },
                "t": { "type": "add_task", "title": "Answer {first_name}", "dueInDays": 1, "owner": "sam@example.com", "next": null } } }))
        .await;
    let key = t
        .sql_text(&format!(
            "SELECT key FROM workflow_hooks WHERE workflow_id = {workflow}"
        ))
        .await;
    let now = highwest::now_ms() + 1_000;
    let arrive = async |email: &str, event: &str, now: i64| {
        let body = json!({ "email": email, "event": event, "at": "2026-12-21T23:30:00.000-05:00" });
        let key = key.clone();
        t.db.call(move |c| {
            highwest::flowhook::receive(c, &key, body.to_string().as_bytes(), &body, 0, now)
        })
        .await
        .unwrap();
        t.drain(now).await;
    };
    arrive("stranger@example.com", "replied", now).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(runs(&t, workflow).await, "");

    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada}"
    ))
    .await;
    arrive("ada@example.com", "replied", now + 1).await;
    // A full timestamp keeps the day it was written with.
    assert_eq!(
        t.sql_text("SELECT value FROM contact_fields").await,
        "2026-12-21"
    );
    assert_eq!(
        t.sql_text("SELECT title || ' ' || owner_email FROM deals")
            .await,
        "Reply bo@example.com"
    );
    assert_eq!(
        t.sql_text("SELECT title || ' ' || owner_email FROM tasks")
            .await,
        "Answer Ada sam@example.com"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM opt_outs").await, 0);
    for (n, event) in ["unsubscribed", "bounced"].into_iter().enumerate() {
        arrive("ada@example.com", event, now + 2 + n as i64).await;
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(channel || ' ' || address || ' ' || note) FROM opt_outs")
            .await,
        format!("email ada@example.com workflow:{workflow}")
    );
    let all = steps(&t, workflow).await;
    assert!(all.ends_with("o:skipped:Already opted out"), "{all}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_weekday_wait_keeps_business_time_over_the_clock_change_and_goes_on_inside_its_window() {
    let t = setup().await;
    zone(&t, NY).await;
    let flow = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
            "a": { "type": "wait", "until": "09:00", "days": ["tue"], "next": "b" },
            "b": { "type": "add_tag", "tag": "tuesday", "next": "c" },
            "c": { "type": "wait", "until": "08:00", "days": ["thu"], "windowEnd": "09:00", "next": "d" },
            "d": { "type": "add_tag", "tag": "thursday", "next": null } } }))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, FRI_9).await;
    t.tag_at(ada, "go", ADMIN, FRI_9).await;
    t.drain(FRI_9).await;
    t.drain(TUE_9 - MIN_MS).await;
    assert_eq!(t.tags(ada).await, ["go"]);
    t.drain(TUE_9).await;
    assert_eq!(t.tags(ada).await, ["go", "tuesday"]);
    t.drain(THU_8 - MIN_MS).await;
    assert_eq!(t.tags(ada).await, ["go", "tuesday"]);
    t.drain(THU_8).await;
    assert_eq!(t.tags(ada).await, ["go", "thursday", "tuesday"]);

    let window = |then: &str| {
        json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": then }], "start": "a", "nodes": {
            "a": { "type": "wait", "until": "08:00", "days": ["thu"], "windowEnd": "09:00", "next": "b" },
            "b": { "type": "add_tag", "tag": format!("{then} sent"), "next": null } } })
    };
    // Inside the window: straight on. At its end: next week's.
    let inside = t.live_workflow(window("in")).await;
    t.tag_at(ada, "in", ADMIN, THU_8 + 59 * MIN_MS).await;
    t.drain(THU_8 + 59 * MIN_MS).await;
    assert_eq!(
        steps(&t, inside).await,
        "a:done:It was already time; b:done:"
    );
    let ended = t.live_workflow(window("out")).await;
    t.tag_at(ada, "out", ADMIN, THU_8 + HOUR).await;
    t.drain(THU_8 + HOUR).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT due_at FROM runs WHERE workflow_id = {ended}"
        ))
        .await,
        THU_8 + 7 * DAY_MS
    );
    // The app was off until after the window: it waits for the next one, never sending late.
    t.drain(THU_8 + 7 * DAY_MS + 3 * HOUR).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT due_at FROM runs WHERE workflow_id = {ended}"
        ))
        .await,
        THU_8 + 14 * DAY_MS
    );
    t.drain(THU_8 + 14 * DAY_MS + 30 * MIN_MS).await;
    assert_eq!(runs(&t, ended).await, "done finished");
    assert_eq!(runs(&t, flow).await, "done finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_a_tag_they_have_goes_on_only_when_the_step_says_so() {
    let t = setup().await;
    let wait = |event: Value| {
        json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
            "a": { "type": "wait", "event": event, "limit": { "days": 1 }, "happened": "b", "next": null },
            "b": { "type": "add_note", "body": "on", "next": null } } })
    };
    let old = t
        .live_workflow(wait(json!({ "type": "tag_added", "tag": "vip" })))
        .await;
    let new = t
        .live_workflow(wait(
            json!({ "type": "tag_added", "tag": "vip", "already": true }),
        ))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "vip", ADMIN, T0).await;
    t.tag_at(ada, "go", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(runs(&t, old).await, "waiting -");
    assert_eq!(runs(&t, new).await, "done finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opt_out_step_only_adds_and_says_when_there_was_nothing_to_do() {
    let t = setup().await;
    let workflow = t
        .live_workflow(one(json!({ "type": "opt_out", "channel": "both" })))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bare = t.contact_at("bare@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada};
         UPDATE contacts SET email = NULL WHERE id = {bare};
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note) VALUES ('text', '{ADA_PHONE}', 'out', 'keyword', 1, 1, 'theirs')"
    ))
    .await;
    for id in [ada, bare] {
        t.tag_at(id, "go", ADMIN, T0).await;
    }
    t.drain(T0).await;
    let outs = "SELECT group_concat(channel || ' ' || note, '; ' ORDER BY channel) FROM opt_outs";
    let want = format!("email workflow:{workflow}; text theirs");
    assert_eq!(t.sql_text(outs).await, want, "one it had is left as it was");
    assert!(steps(&t, workflow).await.contains("No address to opt out"));
    for bad in [json!("none"), json!(false), Value::Null] {
        assert_eq!(
            problem(&t, one(json!({ "type": "opt_out", "channel": bad }))).await,
            "Pick email, texts or both."
        );
    }
    // An agent's tool offers the step with nothing that lifts an opt-out.
    let schemas = include_str!("../../src/tool_schemas.json");
    assert!(schemas.contains("opt_out") && !schemas.contains("opt_in"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_another_workflow_drops_what_it_had_still_to_send_and_never_itself() {
    let (t, fake) = mail_setup().await;
    team(&t).await;
    zone(&t, "Etc/UTC").await;
    let now = highwest::now_ms() + 1_000;
    let other = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "drip" }], "start": "a", "nodes": {
            "a": { "type": "alert_team", "channel": "email", "people": [1], "toOwner": false, "subject": "Hi", "body": "Hi", "next": "b" },
            "b": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": "c" },
            "c": { "type": "wait", "for": { "days": 1 }, "next": "d" },
            "d": { "type": "add_tag", "tag": "late", "next": null } } }))
        .await;
    let stopper = t
        .live_workflow(one(json!({ "type": "stop_workflow", "workflowId": other })))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bea = t.named("bea@example.com", "Bea", now).await;
    for id in [ada, bea] {
        t.tag_at(id, "drip", ADMIN, now).await;
    }
    t.drain(now).await;
    t.tag_at(ada, "go", ADMIN, now + 1).await;
    t.drain(now + 1).await;
    while t.pass(now + 2).await > 0 {}
    let to: Vec<String> = fake
        .sends()
        .iter()
        .map(|s| s["msg"]["to"].as_str().unwrap().to_owned())
        .collect();
    assert!(!to.contains(&"ada@example.com".to_owned()), "{to:?}");
    assert!(to.contains(&"bea@example.com".to_owned()), "{to:?}");
    assert_eq!(
        to.iter().filter(|a| *a == "sam@example.com").count(),
        1,
        "Ada's alert is dropped, Bea's goes: {to:?}"
    );
    t.drain(now + 2 * DAY_MS).await;
    assert_eq!(t.tags(ada).await, ["drip", "go"]);
    assert_eq!(t.tags(bea).await, ["drip", "late"]);
    assert_eq!(runs(&t, stopper).await, "done finished");
    // Not running for them: it says so and goes on.
    t.tag_at(bea, "go", ADMIN, now + 2 * DAY_MS).await;
    t.drain(now + 2 * DAY_MS).await;
    assert!(
        steps(&t, stopper)
            .await
            .ends_with("It wasn't running for them")
    );

    let itself = one(json!({ "type": "stop_workflow", "workflowId": stopper }));
    let problems =
        t.db.call(move |c| engine::validate_for(c, Some(stopper), &itself))
            .await
            .unwrap();
    assert_eq!(
        problems[0].1,
        "A workflow can't stop itself. Add a Stop step."
    );
    assert_eq!(
        problem(
            &t,
            one(json!({ "type": "stop_workflow", "workflowId": 999 }))
        )
        .await,
        "That workflow doesn't exist."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_starts_a_workflow_only_with_its_word_in_what_they_wrote() {
    let (t, _fake) = text_setup("twilio").await;
    let def = |word: Option<&str>, tag: &str| {
        let mut trigger = json!({ "type": "contact_replied" });
        if let Some(word) = word {
            trigger["word"] = word.into();
        }
        json!({ "v": 1, "triggers": [trigger], "start": "a", "nodes": { "a": { "type": "add_tag", "tag": tag } } })
    };
    t.live_workflow(def(Some("Price"), "asked")).await;
    t.live_workflow(def(None, "wrote")).await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bea = t.named("bea@example.com", "Bea", now).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada};
         UPDATE contacts SET phone = '+14155550124' WHERE id = {bea}"
    ))
    .await;
    let key = t.text_key().await;
    let mut w = Strangers::new();
    for (from, words, sid) in [
        (ADA_PHONE, "What's the PRICE?", "SM1"),
        ("+14155550124", "priceless, thanks", "SM2"),
    ] {
        texts::hold_twilio(&mut w, &key, now, &texts::twilio_in(from, words, sid), None);
    }
    w.arrive(&t).await;
    t.drain(highwest::now_ms() + 1_000).await;
    assert_eq!(t.tags(ada).await, ["asked", "wrote"]);
    assert_eq!(t.tags(bea).await, ["wrote"]);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE data GLOB '*PRICE*' OR data GLOB '*thanks*'")
            .await,
        0,
        "the event never keeps the message"
    );
    for bad in ["", "?!", &"x".repeat(61)] {
        assert_eq!(
            problem(&t, def(Some(bad), "x")).await,
            "Type the word to look for, up to 60 characters."
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditions_know_the_owner_the_opt_outs_and_what_started_the_run() {
    let t = setup().await;
    team(&t).await;
    let owner = json!([{ "field": "owner", "op": "set" }, { "field": "trigger", "op": "is", "value": "tag_added" }]);
    let workflow = t
        .live_workflow(json!({ "v": 2, "start": "a",
            "triggers": [{ "type": "tag_added", "tag": "go" }, { "type": "contact_added" }],
            "nodes": {
                "a": { "type": "if", "when": { "all": owner }, "yes": "b", "no": "c" },
                "b": { "type": "add_tag", "tag": "owned", "next": null },
                "c": { "type": "add_tag", "tag": "not", "next": null } } }))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(t.tags(ada).await, ["not"], "a new contact started it");
    t.sql(&format!(
        "UPDATE contacts SET owner_email = 'sam@example.com' WHERE id = {ada}; DELETE FROM contact_tags"
    ))
    .await;
    t.tag_at(ada, "go", ADMIN, T0 + 1).await;
    t.drain(T0 + 1).await;
    assert_eq!(t.tags(ada).await, ["go", "owned"]);
    assert_eq!(runs(&t, workflow).await, "done finished; done finished");
    let bad = one(
        json!({ "type": "if", "when": { "all": [{ "field": "opted_out", "op": "in" }] }, "yes": null, "no": null }),
    );
    assert_ne!(problem(&t, bad).await, "");
}

/// Saves the Business settings with these saved values.
async fn save_values(t: &T, role: &str, values: &[(&str, &str)]) -> (StatusCode, String) {
    let mut form: Vec<(String, String)> = vec![
        ("time_zone".into(), "Etc/UTC".into()),
        ("business_name".into(), "Lane Bakery".into()),
    ];
    for (i, (name, value)) in values.iter().enumerate() {
        form.push((format!("value.{i}.name"), (*name).into()));
        form.push((format!("value.{i}.value"), (*value).into()));
    }
    let form: Vec<(&str, &str)> = form.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    let (status, _, page) = t.email_post("/settings", role, &form).await;
    (status, page)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_uses_the_contacts_own_details_and_the_saved_business_values() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    let link = "https://meet.example.com/lane";
    let (status, page) = save_values(&t, "admin", &[("meeting", link), ("", "")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    zone(&t, "Etc/UTC").await;
    let words = "{full_name}, we have {phone} and {email}. Meet: {business.meeting}";
    t.live_workflow(mailer("go", "For {full_name}", words))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada}"
    ))
    .await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.pass(now).await, 1);
    let sent = fake.sends()[0]["msg"].clone();
    assert_eq!(sent["subject"], "For Ada");
    let text = sent["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!(
            "Ada, we have (415) 555-0123 and ada@example.com. Meet: {link}"
        )),
        "{text}"
    );

    // Only an admin saves them, and each refusal is a sentence.
    assert_eq!(
        save_values(&t, "member", &[]).await.0,
        StatusCode::FORBIDDEN
    );
    for (name, value) in [("Meeting link", "x"), ("a", ""), ("", "x")] {
        let (status, page) = save_values(&t, "admin", &[(name, value)]).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{name}={value} {page}"
        );
    }
    assert_eq!(
        t.sql_text("SELECT value FROM settings WHERE key = 'business_values'")
            .await,
        format!("[[\"meeting\",\"{link}\"]]")
    );
    // Gone since: the message is not sent with a hole in it, and a draft naming it can't go live.
    save_values(&t, "admin", &[("", "")]).await;
    t.tag_at(ada, "again", ADMIN, now).await;
    t.sql("DELETE FROM contact_tags WHERE tag = 'go'").await;
    t.tag_at(ada, "go", ADMIN, now + 1).await;
    t.drain(now + 1).await;
    assert_eq!(t.pass(now + 1).await, 0);
    assert!(
        t.sql_text("SELECT group_concat(result) FROM run_steps")
            .await
            .contains("A business value isn't in Settings")
    );
    assert_ne!(problem(&t, mailer("go", "x", words)).await, "");
    // A booking's values need a booking.
    assert_eq!(
        problem(&t, mailer("go", "x", "Change it: {booking_link}")).await,
        "The booking values need a booking trigger."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_step_refuses_what_it_cant_read_with_a_sentence() {
    let t = setup().await;
    team(&t).await;
    for (step, want) in [
        (
            json!({ "type": "wait", "until": "09:00", "days": ["tuesday"] }),
            "Pick the days.",
        ),
        (
            json!({ "type": "wait", "until": "09:00", "windowEnd": "08:00" }),
            "End later than it starts.",
        ),
        (
            json!({ "type": "wait", "for": { "days": 1 }, "days": ["tue"] }),
            "Days and an end time go with a time of day.",
        ),
        (
            json!({ "type": "add_task", "title": "x", "dueInDays": 0, "owner": "nobody@example.com" }),
            "Pick who it is for.",
        ),
        (
            json!({ "type": "add_task", "title": "x", "dueInDays": 0, "body": "x".repeat(2_001) }),
            "Keep the description under 2,000 characters.",
        ),
    ] {
        assert_eq!(problem(&t, one(step.clone())).await, want, "{step}");
        // The older format never held these.
        let mut old = one(step.clone());
        old["v"] = 1.into();
        assert_ne!(problem(&t, old).await, "", "{step}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_saves_each_new_choice_and_a_panel_saved_untouched_changes_nothing() {
    let (t, _fake) = text_setup("twilio").await;
    team(&t).await;
    let admin = t.person("admin");
    let id = t.live_workflow(case_b()).await;
    let draft = async || -> Value {
        serde_json::from_str(
            &t.sql_text(&format!("SELECT draft FROM workflows WHERE id = {id}"))
                .await,
        )
        .unwrap()
    };
    let before = draft().await;
    for node in ["i", "a", "t", "w", "r"] {
        let (status, _, page) = save_step(&t, &admin, id, node, &[]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{node}: {page}");
        assert_eq!(draft().await, before, "{node}");
    }
    for n in 0..3 {
        let (status, _, page) = save_trigger(&t, &admin, id, n, &[]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{n}: {page}");
        assert_eq!(draft().await, before, "trigger {n}");
    }
    // Each choice made in its panel is what the draft then holds.
    let w = [
        ("waitKind", "until"),
        ("until", "08:00"),
        ("day", "thu"),
        ("windowEnd", "09:00"),
    ];
    save_step(&t, &admin, id, "w", &w).await;
    let want = json!({ "type": "wait", "until": "08:00", "days": ["thu"], "windowEnd": "09:00", "next": "r" });
    assert_eq!(draft().await["nodes"]["w"], want);
    save_step(&t, &admin, id, "t", &[("owner", "sam@example.com")]).await;
    assert_eq!(draft().await["nodes"]["t"]["owner"], "sam@example.com");
    save_trigger(&t, &admin, id, 2, &[("word", "price")]).await;
    assert_eq!(draft().await["triggers"][2]["word"], "price");
    // A business with no receptionist is told what a call's end can't show it.
    let page = t.page_of_admin(&format!("/workflows/{id}?trigger=0")).await;
    assert!(!page.contains("name=\"voicemail\""), "{page}");
}
