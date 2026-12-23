//! The sender under strain: a pause, a database that will not write, a contact edited while a
//! message waits, and failures that come long after the message was written.

use super::*;

async fn today(t: &T) -> String {
    t.get("/today", Some(&t.person("member"))).await.2
}

/// A workflow's message a person approved before pressing Resume stays due, and the sender must
/// not ask for it again and again until they do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_held_by_a_restore_pause_does_not_keep_the_sender_spinning() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.sql("INSERT INTO settings (key, value) VALUES ('paused_after_restore', '1')")
        .await;
    let (sent, next) = highwest::send::pass(&t.state, now + MIN_MS).await.unwrap();
    assert_eq!((sent, t.outbox().await), (0, vec!["queued - -".into()]));
    assert!(next.is_some_and(|at| at > now + MIN_MS), "{next:?}");
    // What a person typed still goes, and the held one goes once they resume.
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.email_post(
        &format!("/contacts/{bo}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(now + MIN_MS).await, 1);
    t.sql("DELETE FROM settings WHERE key = 'paused_after_restore'")
        .await;
    assert_eq!(t.pass(now + 2 * MIN_MS).await, 1);
    assert_eq!(fake.sends().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_queued_for_an_address_the_contact_no_longer_has_never_goes() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@old.example", "Ada", now).await;
    let bo = t.named("bo@old.example", "Bo", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.email_post(
        &format!("/contacts/{bo}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    t.sql(&format!(
        "UPDATE contacts SET email = 'ada@new.example' WHERE id = {ada};
         UPDATE contacts SET email = NULL WHERE id = {bo}"
    ))
    .await;
    assert_eq!(t.pass(now + MIN_MS).await, 0);
    assert!(fake.sends().is_empty(), "{:?}", fake.sends());
    assert_eq!(
        t.outbox().await,
        ["failed - address_changed", "failed - address_changed"]
    );
    let page = today(&t).await;
    assert!(
        page.contains("Having trouble") && page.contains("email address has changed since"),
        "{page}"
    );
}

/// Written days ago, sent and failed just now: today is when somebody has to hear of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_written_days_ago_that_fails_now_shows_on_today() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    let written = now - 5 * DAY_MS;
    let ada = t.named("ada@example.com", "Ada", written).await;
    let bo = t.named("bo@example.com", "Bo", written).await;
    let old = |id: i64, to: &str| {
        let our = format!("{id:022}");
        format!(
            "INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, author, approved_by, created_at, due_at)
             VALUES ({id}, 'email', 'out', '{our}', '{to}', 'Hi', 'Hello', 'queued', 'agent:a1:max@example.com', '{ADMIN}', {written}, {written});"
        )
    };
    t.sql(&old(ada, "ada@example.com")).await;
    t.db.call(|c| inbox::opt_out(c, "email", "ada@example.com", "unsubscribe", 1, 1))
        .await
        .unwrap();
    assert_eq!(t.pass(now).await, 0);
    assert_eq!(t.outbox().await, ["failed - opted_out"]);
    let page = today(&t).await;
    assert!(
        page.contains("Having trouble") && page.contains("unsubscribed from email"),
        "{page}"
    );
    // The day's limit says so too.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')")
        .await;
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
         VALUES ({ada}, 'email', 'out', 'ada@example.com', 'x', 'discarded', {now}, {now})"
    ))
    .await;
    t.sql(&old(bo, "bo@example.com")).await;
    assert_eq!(t.pass(now).await, 0);
    let page = today(&t).await;
    assert!(page.contains("Today's email limit was reached"), "{page}");
}

/// The provider took it, then the database would not write that down (a full disk, a lock).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_could_not_be_written_down_is_looked_up_without_a_restart() {
    let (t, fake) = mail_setup().await;
    t.sql(
        "CREATE TRIGGER full_disk BEFORE UPDATE OF state ON messages WHEN NEW.state = 'sent'
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    fake.set(|s| s.find_visible = true);
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    highwest::send::spawn(t.state.clone());
    eventually("the email goes", async || !fake.sends().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(t.outbox().await, ["sending - -"]);
    t.sql("DROP TRIGGER full_disk").await;
    t.state.outbox.notify_one();
    eventually("it is found at the provider", async || {
        t.outbox().await == ["sent - -"]
    })
    .await;
    assert_eq!(fake.sends().len(), 1);
}

fn at(utc: &str) -> i64 {
    utc.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

/// However many approved workflow messages a restore pause holds, what a person types goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_page_of_held_messages_never_keeps_a_typed_one_waiting() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    t.sql(
        "INSERT INTO settings (key, value) VALUES ('paused_after_restore', '1');
         WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 59)
         INSERT INTO messages (contact_id, channel, direction, connection_id, our_id, to_addr, subject, body, state, author, approved_by, run_id, node_id, created_at, due_at)
         SELECT contact_id, channel, direction, connection_id, printf('%022d', i), to_addr, subject, body, state, author, 'person:a', run_id, printf('n%d', i), created_at, due_at
         FROM messages, n WHERE state = 'queued'",
    )
    .await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.email_post(
        &format!("/contacts/{bo}/email"),
        "member",
        &[("subject", "Typed"), ("body", "Hello")],
    )
    .await;
    t.sql("UPDATE messages SET due_at = due_at + 5000 WHERE run_id IS NULL")
        .await;
    assert_eq!(t.pass(now + MIN_MS).await, 1);
    assert_eq!(fake.sends()[0]["msg"]["subject"], "Typed");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state = 'queued'")
            .await,
        60
    );
}

/// Postmark says a soft bounce is temporary: an email it then delivers did arrive, and "Try again"
/// would send it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_after_a_soft_bounce_stands_and_an_older_one_does_not() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let our = t.sql_text("SELECT our_id FROM messages").await;
    let report = async |delivered: bool, at: i64| {
        let item = Incoming::Status {
            provider_id: None,
            our_id: Some(our.clone()),
            delivered,
            error_code: (!delivered).then_some("bounced"),
            at,
        };
        t.db.call(move |c| {
            let conn = highwest::email::active(c, "email")?.unwrap();
            inbox::apply_incoming(c, &conn, &[item], at)
        })
        .await
        .unwrap();
    };
    let now = highwest::now_ms();
    report(false, now).await;
    assert_eq!(t.outbox().await, ["failed - bounced"]);
    report(true, now - 1).await;
    assert_eq!(t.outbox().await, ["failed - bounced"]);
    report(true, now + 1).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
    report(false, now + 2).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
}

/// New York, 2030: 10 March has no 2:00 to 2:59, 3 November has 1:00 to 1:59 twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sending_hours_open_on_the_business_clock_when_the_clocks_change() {
    let (t, fake) = mail_setup().await;
    t.sql("UPDATE settings SET value = 'America/New_York' WHERE key = 'time_zone'")
        .await;
    for (hours, now, opens) in [
        // The usual morning is an hour earlier in universal time, then an hour later.
        (
            "08:00-20:00",
            "2030-03-10T06:30:00Z",
            Some("2030-03-10T12:00:00Z"),
        ),
        (
            "08:00-20:00",
            "2030-11-03T05:30:00Z",
            Some("2030-11-03T13:00:00Z"),
        ),
        ("08:00-20:00", "2030-03-10T12:00:00Z", None),
        (
            "08:00-20:00",
            "2030-11-03T12:59:59Z",
            Some("2030-11-03T13:00:00Z"),
        ),
        // Hours that start inside the skipped hour open just after it.
        (
            "02:30-20:00",
            "2030-03-10T06:59:00Z",
            Some("2030-03-10T07:30:00Z"),
        ),
        ("02:30-20:00", "2030-03-10T07:00:00Z", None),
        // Hours all inside it have no such day: the next one.
        (
            "02:15-02:45",
            "2030-03-10T07:30:00Z",
            Some("2030-03-11T06:15:00Z"),
        ),
        // Hours that start inside the repeated hour open in its first round, shut as the clock
        // goes back, and open again twenty minutes later, not a day later.
        (
            "01:30-20:00",
            "2030-11-03T04:30:00Z",
            Some("2030-11-03T05:30:00Z"),
        ),
        ("01:30-20:00", "2030-11-03T05:45:00Z", None),
        (
            "01:30-20:00",
            "2030-11-03T06:10:00Z",
            Some("2030-11-03T06:30:00Z"),
        ),
        ("01:30-20:00", "2030-11-03T06:30:00Z", None),
        // Hours that end inside it have shut in both rounds: the next day.
        (
            "00:00-01:30",
            "2030-11-03T06:45:00Z",
            Some("2030-11-04T05:00:00Z"),
        ),
    ] {
        t.sql(&format!(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '{hours}')"
        ))
        .await;
        let asked = at(now);
        let got =
            t.db.call(move |c| highwest::send::outside_hours(c, asked))
                .await
                .unwrap();
        assert_eq!(got, opens.map(at), "{hours} at {now}");
    }
    // A workflow's email caught by the repeated hour goes when it opens again, once.
    t.sql("UPDATE settings SET value = '01:30-20:00' WHERE key = 'sending_hours'")
        .await;
    let now = at("2030-11-03T06:10:00Z");
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.pass(now).await, 0);
    assert_eq!(t.pass(at("2030-11-03T06:29:59Z")).await, 0);
    assert_eq!(t.pass(at("2030-11-03T06:30:00Z")).await, 1);
    assert_eq!(t.pass(at("2030-11-04T06:30:00Z")).await, 0);
    assert_eq!(fake.sends().len(), 1);
}

/// "A day" for the limits is 24 real hours, on the short day and the long one alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daily_limits_lift_after_24_hours_when_the_clocks_change() {
    for sent in ["2030-03-09T20:00:00Z", "2030-11-02T19:00:00Z"] {
        for (setting, theirs) in [("300", 3), ("1", 1)] {
            let (t, fake) = mail_setup().await;
            t.sql(&format!(
                "UPDATE settings SET value = 'America/New_York' WHERE key = 'time_zone';
                 INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '{setting}')"
            ))
            .await;
            let sent = at(sent);
            t.live_workflow(mailer("go", "Hi", "Hello")).await;
            let ada = t.named("ada@example.com", "Ada", sent).await;
            for _ in 0..theirs {
                t.sql(&format!(
                    "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
                     VALUES ({ada}, 'email', 'out', 'ada@example.com', 'x', 'sent', {sent}, {sent})"
                ))
                .await;
            }
            let now = sent + MIN_MS;
            t.tag_at(ada, "go", ADMIN, now).await;
            t.drain(now).await;
            let (none, next) = highwest::send::pass(&t.state, now).await.unwrap();
            assert_eq!((none, next), (0, Some(sent + DAY_MS)));
            assert_eq!(t.pass(sent + DAY_MS - 1).await, 0);
            assert_eq!(t.pass(sent + DAY_MS).await, 1);
            assert_eq!(fake.sends().len(), 1);
        }
    }
}
