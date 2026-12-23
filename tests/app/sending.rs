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
