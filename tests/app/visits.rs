//! The "Visits the website" trigger: who becomes known, what a visit starts, and that nobody
//! outside learns or changes anything by it.

use super::public::{from, with};
use super::*;
use axum::http::Method;
use highwest::visits;

const HOUR_MS: i64 = 60 * MIN_MS;
const COUNT: &str = "SELECT count(*) FROM visit_tokens";
const RUNS: &str = "SELECT count(*) FROM runs";
const VISITS: &str = "SELECT count(*) FROM events WHERE type = 'website_visited'";

fn token(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

fn returns(step: Value) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "website_visited" }], "start": "a", "nodes": { "a": step } })
}

fn task() -> Value {
    returns(json!({ "type": "add_task", "title": "Call them", "next": null }))
}

async fn send_form(t: &T, key: &str, email: &str, token: &str) -> (StatusCode, String) {
    let body = format!("email={}&hw_visit={token}", email.replace('@', "%40"));
    let kind = "application/x-www-form-urlencoded";
    let req = from(
        "203.0.113.1",
        Method::POST,
        &format!("/f/{key}"),
        kind,
        body.as_bytes(),
    );
    let (status, _, page) = t.send(req).await;
    (status, page)
}

fn visit(body: &str) -> Request<Body> {
    let req = from(
        "203.0.113.1",
        Method::POST,
        "/visit",
        "text/plain;charset=UTF-8",
        body.as_bytes(),
    );
    let req = with(req, "origin", "https://a-customer.example");
    with(req, "sec-fetch-site", "cross-site")
}

/// Moves every token and visit this far into the past.
async fn later(t: &T, by: i64) {
    t.sql(&format!(
        "UPDATE visit_tokens SET made_at = made_at - {by}, seen_at = seen_at - {by};
         UPDATE events SET created_at = created_at - {by} WHERE type = 'website_visited';"
    ))
    .await;
}

async fn visited(t: &T, token: &str, now: i64) -> bool {
    let token = token.to_owned();
    t.db.call(move |c| visits::visited(c, &token, now))
        .await
        .unwrap()
}

/// A token of this contact's, made at `at`.
async fn known(t: &T, token: &str, contact: i64, at: i64) {
    let hash: String = <sha2::Sha256 as sha2::Digest>::digest(token)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    t.sql(&format!(
        "INSERT INTO visit_tokens (token_hash, contact_id, made_at) VALUES (x'{hash}', {contact}, {at})"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_who_comes_back_starts_the_workflow_once_a_day_as_an_outsider() {
    let t = setup().await;
    t.live_workflow(task()).await;
    let (_, key) = t.form_at("Contact us").await;
    let ada = token(1);
    assert_eq!(
        send_form(&t, &key, "ada@example.com", &ada).await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM visit_tokens WHERE length(token_hash) = 32 AND contact_id = 1 AND seen_at IS NULL").await,
        1
    );
    let consent = "SELECT text_consent || updated_at FROM contacts";
    let before = t.sql_text(consent).await;
    // Still the same visit as the form.
    t.send(visit(&ada)).await;
    later(&t, 29 * MIN_MS).await;
    t.send(visit(&ada)).await;
    assert_eq!(t.sql_i64(RUNS).await, 0);
    later(&t, MIN_MS).await;
    for _ in 0..3 {
        t.send(visit(&ada)).await;
    }
    assert_eq!(t.sql_i64(RUNS).await, 1);
    assert_eq!(
        t.sql_text("SELECT e.type || ' ' || e.actor || ' ' || r.cause || ' ' || e.data FROM runs r JOIN events e ON e.id = r.event_id").await,
        "website_visited visit form {}"
    );
    assert_eq!(t.sql_text(consent).await, before);
    t.drain(highwest::now_ms()).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM tasks WHERE title = 'Call them'")
            .await,
        1
    );
    let (_, _, page) = t.get("/runs/1", Some(&t.person("admin"))).await;
    assert!(
        page.contains("Started when they visited the website"),
        "{page}"
    );

    // Another browser of theirs has no day of its own.
    let phone = token(2);
    send_form(&t, &key, "ada@example.com", &phone).await;
    later(&t, 23 * HOUR_MS).await;
    t.send(visit(&ada)).await;
    t.send(visit(&phone)).await;
    assert_eq!(t.sql_i64(RUNS).await, 1);
    later(&t, HOUR_MS).await;
    t.send(visit(&phone)).await;
    t.send(visit(&ada)).await;
    assert_eq!(t.sql_i64(RUNS).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_token_gets_the_same_empty_answer_and_a_stranger_leaves_nothing() {
    let t = setup().await;
    t.live_workflow(task()).await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bob = t.contact_at("bob@example.com", ADMIN, T0).await;
    let start = highwest::now_ms() - HOUR_MS;
    known(&t, &token(1), ada, start).await;
    known(&t, &token(2), bob, start).await;
    t.db.call(move |c| db::archive_contact(c, bob, ADMIN, T0))
        .await
        .unwrap();
    let rows = "SELECT (SELECT count(*) FROM contacts) + (SELECT count(*) FROM activity)
                + (SELECT count(*) FROM submissions) + (SELECT count(*) FROM visit_tokens)";
    let before = t.sql_i64(rows).await;
    let mut answers = Vec::new();
    for body in [token(1), token(2), token(3), "x".into(), String::new()] {
        let req = with(visit(&body), "x-tent-identity", &t.person("admin"));
        let (status, mut h, page) = t.send(with(req, "cookie", "session=1")).await;
        h.remove(header::DATE);
        answers.push((status, format!("{h:?}"), page));
    }
    assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    assert_eq!(
        (answers[0].0, answers[0].2.as_str()),
        (StatusCode::NO_CONTENT, "")
    );
    // Another site can send, and can read nothing.
    assert!(!answers[0].1.contains("access-control") && !answers[0].1.contains("set-cookie"));
    assert_eq!(t.sql_i64(rows).await, before);
    assert_eq!(t.sql_i64(RUNS).await, 1);
    assert_eq!(t.sql_i64(VISITS).await, 1);

    for method in [Method::GET, Method::OPTIONS, Method::PUT] {
        let req = from("203.0.113.1", method, "/visit", "text/plain", b"");
        assert_eq!(t.send(req).await.0, StatusCode::METHOD_NOT_ALLOWED);
    }
    let (status, _, _) = t.send(visit(&"a".repeat(2000))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // Known or not, the visitor's limit is the same.
    let mut last = StatusCode::OK;
    for _ in 0..300 {
        last = t.send(visit(&token(3))).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(t.send(visit(&token(1))).await.0, last);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_ties_a_token_only_to_the_contact_it_was_applied_to() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let whose = "SELECT coalesce(max(contact_id), 0) FROM visit_tokens";
    // Refused: nothing kept, and the page shown again still carries it.
    let (status, page) = send_form(&t, &key, "nobody", &token(1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains(&format!("name=\"hw_visit\" value=\"{}\"", token(1))),
        "{page}"
    );
    // Spam, a token of another shape, and an answer a person has to look at.
    let spam = format!("ada@example.com&website=x&a={}", token(1));
    send_form(&t, &key, &spam, &token(1)).await;
    send_form(&t, &key, "ada@example.com", "short").await;
    assert_eq!(t.sql_i64(COUNT).await, 0);
    let gone = t.contact_at("gone@example.com", ADMIN, T0).await;
    t.db.call(move |c| db::archive_contact(c, gone, ADMIN, T0))
        .await
        .unwrap();
    send_form(&t, &key, "gone@example.com", &token(1)).await;
    assert_eq!(t.sql_i64(COUNT).await, 0);

    // Somebody types Ada's email: it changes nothing of hers and shows them nothing.
    let hers = "SELECT first_name || email || coalesce(phone, '-') || text_consent || coalesce(owner_email, '-') FROM contacts WHERE email = 'ada@example.com'";
    let before = t.sql_text(hers).await;
    let (_, page) = send_form(&t, &key, "ada@example.com", &token(1)).await;
    assert!(!page.contains("Ada") && !page.contains(&token(1)), "{page}");
    assert_eq!(t.sql_i64(whose).await, ada);
    assert_eq!(t.sql_text(hers).await, before);
    // The answers never hold the token, and the pasted form never does.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM submissions WHERE answers LIKE '%hw_visit%'")
            .await,
        0
    );
    let path = format!("/settings/forms/{form}/snippet");
    assert!(
        !t.get(&path, Some(&t.person("admin")))
            .await
            .2
            .contains("hw_visit")
    );
    // The browser belongs to whoever it named last, and Ada's day is not theirs to reset.
    t.live_workflow(task()).await;
    later(&t, HOUR_MS).await;
    t.send(visit(&token(1))).await;
    send_form(&t, &key, "new@example.com", &token(1)).await;
    assert_ne!(t.sql_i64(whose).await, ada);
    send_form(&t, &key, "ada@example.com", &token(1)).await;
    later(&t, HOUR_MS).await;
    t.send(visit(&token(1))).await;
    assert_eq!(t.sql_i64(RUNS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visit_is_forgotten_unless_it_starts_something() {
    let t = setup().await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    known(&t, &token(1), ada, T0).await;
    let seen = "SELECT coalesce(max(seen_at), 0) FROM visit_tokens";
    let now = T0 + HOUR_MS;
    assert!(!visited(&t, &token(1), now).await);
    assert_eq!(t.sql_i64(seen).await, 0);

    let wait = json!({ "type": "wait", "for": { "days": 3 }, "next": null });
    let flow = t.live_workflow(returns(wait)).await;
    t.db.call(move |c| engine::switch(c, flow, false, ADMIN, T0))
        .await
        .unwrap();
    assert!(!visited(&t, &token(1), now).await);
    assert_eq!(t.sql_i64(seen).await, 0);
    t.db.call(move |c| engine::switch(c, flow, true, ADMIN, T0))
        .await
        .unwrap();
    assert!(visited(&t, &token(1), now).await);
    t.drain(now).await;
    // Still in the workflow, which takes nobody twice: no second run and no record of the visit.
    assert!(!visited(&t, &token(1), now + DAY_MS).await);
    assert_eq!((t.sql_i64(RUNS).await, t.sql_i64(VISITS).await), (1, 1));
    assert_eq!(t.sql_i64(seen).await, now + DAY_MS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokens_end_with_the_contact_or_a_year_and_a_restore_starts_nothing_twice() {
    let t = setup().await;
    t.live_workflow(task()).await;
    let mut ids = Vec::new();
    for n in 1..=4u8 {
        let id = t.contact_at(&format!("c{n}@example.com"), ADMIN, T0).await;
        known(&t, &token(n), id, T0).await;
        ids.push(id);
    }
    let (archived, deleted) = (ids[0], ids[1]);
    t.db.call(move |c| {
        db::archive_contact(c, archived, ADMIN, T0)?;
        db::restore_contact(c, archived, ADMIN, T0)?;
        db::delete_contact(c, deleted, ADMIN, T0)
    })
    .await
    .unwrap();
    assert_eq!(t.sql_i64(COUNT).await, 2);
    assert!(!visited(&t, &token(1), T0 + HOUR_MS).await);
    assert!(!visited(&t, &token(2), T0 + HOUR_MS).await);
    // A year from the last visit, not from the form.
    assert!(visited(&t, &token(3), T0 + 364 * DAY_MS).await);
    t.drain(T0 + 364 * DAY_MS).await;
    assert!(!visited(&t, &token(4), T0 + 365 * DAY_MS).await);
    assert!(visited(&t, &token(3), T0 + 700 * DAY_MS).await);
    t.drain(T0 + 700 * DAY_MS).await;

    // The restored copy may be from before today's start.
    let now = T0 + 702 * DAY_MS;
    t.sql(&format!(
        "INSERT INTO settings (key, value) VALUES ('restored_at', '{now}')"
    ))
    .await;
    assert!(!visited(&t, &token(3), now + 23 * HOUR_MS).await);
    assert!(visited(&t, &token(3), now + DAY_MS).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trigger_shows_the_line_to_paste_and_the_script_is_open_to_any_site() {
    let t = setup().await;
    let flow = t.live_workflow(task()).await;
    let (_, _, page) = t
        .get(
            &format!("/workflows/{flow}?trigger=0"),
            Some(&t.person("admin")),
        )
        .await;
    let line = format!("&lt;script src=&quot;{ISS}/visit.js&quot; defer&gt;&lt;/script&gt;");
    assert!(page.contains(&line), "{page}");
    assert!(page.contains("privacy or cookie notice"));
    let (status, h, script) = t
        .send(from(
            "203.0.113.1",
            Method::GET,
            "/visit.js",
            "text/plain",
            b"",
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
    assert!(!h.contains_key("cross-origin-resource-policy"));
    assert_eq!(script, include_str!("../../assets/visit.js"));
    assert!(script.len() < 2048, "{}", script.len());
}

/// A new contact with a token, back on the website at `now`.
async fn returning(t: &T, n: u8, now: i64) -> i64 {
    let id = t.named(&format!("v{n}@example.com"), "V", now).await;
    known(t, &token(n), id, now - HOUR_MS).await;
    assert!(visited(t, &token(n), now).await);
    t.drain(now).await;
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alert_a_visit_sets_off_counts_as_an_outsiders() {
    let (t, _fake) = mail_setup().await;
    t.sql(
        "DELETE FROM staff;
         INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1)",
    )
    .await;
    t.live_workflow(json!({ "v": 2, "start": "a",
        "triggers": [{ "type": "website_visited" }, { "type": "tag_added", "tag": "go" }],
        "nodes": { "a": { "type": "alert_team", "channel": "email", "people": [1], "toOwner": false,
            "subject": "Back on the site", "body": "{full_name}", "next": null } } }))
        .await;
    let now = highwest::now_ms();
    let last = "SELECT cause || ' ' || state || ' ' || coalesce(error_code, '-') FROM team_alerts ORDER BY id DESC LIMIT 1";
    let most = highwest::alerts::FROM_OUTSIDE.0 as u8;
    for n in 1..=most {
        returning(&t, n, now).await;
    }
    assert_eq!(t.sql_text(last).await, "outside queued -");
    let over = returning(&t, most + 1, now).await;
    assert_eq!(t.sql_text(last).await, "outside failed too_many");
    // Only the outsiders' share is used up.
    t.tag_at(over, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.sql_text(last).await, "team queued -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_a_visit_sets_off_keeps_to_the_strangers_hour() {
    let (t, _fake) = mail_setup().await;
    t.live_workflow(returns(
        json!({ "type": "send_email", "subject": "Hi", "body": "Welcome back", "next": null }),
    ))
    .await;
    let now = highwest::now_ms();
    let most = highwest::send::STRANGER_HOUR as u8;
    for n in 1..=most {
        returning(&t, n, now).await;
    }
    assert_eq!(t.outbox().await, vec!["queued - -"; most.into()]);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE by_stranger = 1")
            .await,
        i64::from(most)
    );
    returning(&t, most + 1, now).await;
    assert_eq!(t.outbox().await.last().unwrap(), "waiting form -");
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(today.contains("From a website visit"), "{today}");
    returning(&t, most + 2, now + HOUR_MS).await;
    assert_eq!(t.outbox().await.last().unwrap(), "queued - -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_condition_tells_a_visit_from_the_other_triggers() {
    let t = setup().await;
    let flow = t
        .live_workflow(json!({ "v": 2, "start": "a",
            "triggers": [{ "type": "website_visited" }, { "type": "tag_added", "tag": "go" }],
            "nodes": {
                "a": { "type": "if", "when": { "all": [{ "field": "trigger", "op": "is", "value": "website_visited" }] }, "yes": "b", "no": "c" },
                "b": { "type": "add_tag", "tag": "visited", "next": null },
                "c": { "type": "add_tag", "tag": "tagged", "next": null } } }))
        .await;
    let now = highwest::now_ms();
    let ada = returning(&t, 1, now).await;
    assert_eq!(t.tags(ada).await, ["visited"]);
    let bob = t.contact_at("bob@example.com", ADMIN, now).await;
    t.tag_at(bob, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.tags(bob).await, ["go", "tagged"]);
    let (_, _, page) = t
        .get(
            &format!("/workflows/{flow}?step=a"),
            Some(&t.person("admin")),
        )
        .await;
    assert!(
        page.contains("<option value=\"website_visited\" selected>Visits the website</option>"),
        "{page}"
    );
    assert!(
        page.contains("started by \u{201c}Visits the website\u{201d}"),
        "{page}"
    );
}
