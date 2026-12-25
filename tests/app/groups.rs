//! Group messages: one email or text to everyone in a chosen group. Nobody gets it twice, nobody
//! who opted out gets it at all, and it never goes ahead of anything written for one person.

use super::texts::{ADA_PHONE, TextFake, text_setup};
use super::*;
use highwest::groups::{self, PACE, Results};

const HOUR_MS: i64 = 60 * MIN_MS;
const OPEN_HOURS: &str =
    "INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-23:59')";
const ADDRESS: &str =
    "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_footer', '1 High Street')";

/// Email connected, an address saved, and sending open all day.
async fn ready() -> (T, Fake) {
    let (t, fake) = mail_setup().await;
    t.sql(OPEN_HOURS).await;
    t.sql(ADDRESS).await;
    (t, fake)
}

impl T {
    /// `n` more contacts tagged "past", `g<i>@example.com`, all with a number that agreed to texts.
    async fn crowd(&self, n: i64) {
        let from = self
            .sql_i64("SELECT coalesce(max(id), 0) FROM contacts")
            .await;
        self.sql(&format!(
            "WITH RECURSIVE i(n) AS (SELECT {from} + 1 UNION ALL SELECT n + 1 FROM i WHERE n < {from} + {n})
             INSERT INTO contacts (id, first_name, email, phone, text_consent, text_consent_phone, text_consent_at, source, created_at, updated_at)
               SELECT n, 'P' || n, 'g' || n || '@example.com', '+1415' || (5560000 + n), 'yes', '+1415' || (5560000 + n), 1, 'manual', 1, 1 FROM i;
             INSERT INTO contact_tags (contact_id, tag) SELECT id, 'past' FROM contacts WHERE id > {from};"
        ))
        .await;
    }

    async fn group(&self, channel: &str, body: &str) -> i64 {
        let (status, _, page) = self
            .email_post(
                "/groups",
                "admin",
                &[
                    ("channel", channel),
                    ("tag", "past"),
                    ("subject", "Hello {first_name}"),
                    ("body", body),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        self.sql_i64("SELECT max(id) FROM group_messages").await
    }

    async fn see(&self, path: &str) -> String {
        let (status, _, page) = self.get(path, Some(&self.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        page
    }

    async fn confirm_group(&self, id: i64) {
        let at = format!("/groups/{id}/confirm");
        let seen = seen_of(&self.see(&at).await);
        let (status, _, page) = self.email_post(&at, "admin", &[("seen", &seen)]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(self.group_state(id).await, "sending");
    }

    async fn group_state(&self, id: i64) -> String {
        self.sql_text(&format!(
            "SELECT state || coalesce(' ' || why, '') FROM group_messages WHERE id = {id}"
        ))
        .await
    }

    async fn went(&self, id: i64) -> Results {
        self.db
            .call(move |c| groups::results(c, &groups::get(c, id)?.unwrap()))
            .await
            .unwrap()
    }

    /// `n` turns of the sender, each a pace after the one before; when the last one was.
    async fn sender_turns(&self, from: i64, n: i64) -> i64 {
        for i in 0..n {
            self.pass(from + i * PACE).await;
        }
        from + (n - 1) * PACE
    }

    async fn restored(&self) {
        let marker = self.state.restore_marker.clone();
        std::fs::write(&marker, "restored").unwrap();
        self.db
            .call(move |c| engine::pause_if_restored(c, &marker, highwest::now_ms()))
            .await
            .unwrap();
    }
}

fn soon() -> i64 {
    highwest::now_ms() + 1_000
}

fn to_of(sends: &[Value]) -> Vec<String> {
    sends
        .iter()
        .map(|s| s["msg"]["to"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_email_reaches_each_person_once_with_the_address_and_a_way_out() {
    let (t, fake) = ready().await;
    t.crowd(5).await;
    // One of each who is left out, and one who isn't in the group.
    t.sql("UPDATE contacts SET archived_at = 1 WHERE id = 3; UPDATE contacts SET email = NULL WHERE id = 4").await;
    t.db.call(|c| inbox::opt_out(c, "email", "g5@example.com", "unsubscribe", 1, 1))
        .await
        .unwrap();
    t.named("other@example.com", "Other", 1).await;
    let id = t
        .group("email", "Hi {first_name}, we are open again.")
        .await;
    let page = t.see(&format!("/groups/{id}")).await;
    assert!(
        page.contains("Hello P1") && page.contains("Hi P1, we are open again."),
        "{page}"
    );
    let last = t.see(&format!("/groups/{id}/confirm")).await;
    for said in [
        "Send this email to 2 people?",
        "3 left out:",
        "1 · Archived",
        "1 · No email address",
        "hello@mg.lanebakery.example",
        "About a minute.",
    ] {
        assert!(last.contains(said), "{said}: {last}");
    }
    let now = soon();
    assert_eq!(t.pass(now).await, 0, "a draft sends nothing");
    t.confirm_group(id).await;
    // Someone tagged afterwards isn't in it.
    t.crowd(1).await;
    assert_eq!(t.pass(now).await, 1);
    assert_eq!(t.pass(now + 1_000).await, 0, "one at a time, at its pace");
    t.sender_turns(now + PACE, 4).await;
    let sent = fake.sends();
    assert_eq!(to_of(&sent), ["g1@example.com", "g2@example.com"]);
    let m = &sent[0]["msg"];
    assert_eq!(m["subject"], "Hello P1");
    let text = m["text"].as_str().unwrap();
    assert!(
        text.starts_with("Hi P1, we are open again.") && text.contains("1 High Street"),
        "{text}"
    );
    let link = m["h:List-Unsubscribe"]
        .as_str()
        .unwrap()
        .trim_matches(['<', '>']);
    assert!(text.contains(link) && link.contains("/u/"), "{text}");
    assert_eq!(t.group_state(id).await, "done");
    // What came of it.
    t.sql("UPDATE messages SET state = 'delivered' WHERE to_addr = 'g1@example.com'")
        .await;
    t.sql("INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at) VALUES (1, 'email', 'in', 'g1@example.com', 'Great', 'received', 9)").await;
    let at = now + HOUR_MS;
    t.db.call(move |c| inbox::opt_out(c, "email", "g2@example.com", "unsubscribe", at, at))
        .await
        .unwrap();
    assert_eq!(
        t.went(id).await,
        Results {
            sent: 2,
            delivered: 1,
            replied: 1,
            opted_out: 1,
            ..Default::default()
        }
    );
    let page = t.see(&format!("/groups/{id}")).await;
    assert!(
        page.contains("Finished") && !page.contains("Stop</button>"),
        "{page}"
    );
    assert!(t.see("/groups").await.contains("Hello {first_name}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_presses_and_two_admins_at_once_send_it_once() {
    let (t, fake) = ready().await;
    t.crowd(3).await;
    let id = t.group("email", "Hi").await;
    let at = format!("/groups/{id}/confirm");
    let seen = seen_of(&t.see(&at).await);
    let press = || async { t.email_post(&at, "admin", &[("seen", &seen)]).await.0 };
    let all = tokio::join!(press(), press(), press());
    assert_eq!(
        [all.0, all.1, all.2],
        [StatusCode::SEE_OTHER; 3],
        "a second press lands on the same page"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM group_people").await, 3);
    let now = soon();
    for i in 0..6 {
        tokio::join!(t.pass(now + i * PACE), t.pass(now + i * PACE));
    }
    let mut to = to_of(&fake.sends());
    to.sort();
    assert_eq!(to, ["g1@example.com", "g2@example.com", "g3@example.com"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_refuses_when_anything_changed_since_the_page_was_shown() {
    let (t, fake) = ready().await;
    t.crowd(2).await;
    let id = t.group("email", "Hi").await;
    let at = format!("/groups/{id}/confirm");
    let seen = seen_of(&t.see(&at).await);
    t.crowd(1).await;
    let (status, _, page) = t.email_post(&at, "admin", &[("seen", &seen)]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        page.contains("Something changed since you saw this page")
            && page.contains("Send this email to 3 people?"),
        "{page}"
    );
    // Another admin's change of the words.
    let seen = seen_of(&page);
    let change = [("tag", "past"), ("subject", "New"), ("body", "New words")];
    t.email_post(&format!("/groups/{id}"), "admin", &change)
        .await;
    let (status, _, _) = t.email_post(&at, "admin", &[("seen", &seen)]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(t.group_state(id).await, "draft");
    t.pass(soon()).await;
    assert!(fake.sends().is_empty());
    // Once it is going its words stay.
    t.confirm_group(id).await;
    t.email_post(
        &format!("/groups/{id}"),
        "admin",
        &[("subject", "Late"), ("body", "Late")],
    )
    .await;
    assert_eq!(
        t.sql_text("SELECT body FROM group_messages").await,
        "New words"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_in_the_middle_of_a_send_never_sends_twice() {
    let (t, fake) = ready().await;
    t.crowd(3).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    t.pass(now).await;
    // The next one is handed to the provider, and the app dies before it hears back.
    let s = t.state.clone();
    let took =
        t.db.call(move |c| {
            highwest::send::take(
                c,
                "email",
                s.seal.as_ref(),
                &s.endpoints,
                &s.origin,
                now + PACE,
            )
            .map(|t| matches!(t, highwest::send::Take::Send(_)))
        })
        .await
        .unwrap();
    assert!(took);
    // The provider doesn't know it, so a person decides; the group goes on without it.
    highwest::send::reconcile(&t.state, now + PACE)
        .await
        .unwrap();
    t.sender_turns(now + 2 * PACE, 5).await;
    assert_eq!(
        to_of(&fake.sends()),
        ["g1@example.com", "g3@example.com"],
        "the one in doubt isn't sent again by itself"
    );
    assert_eq!(t.went(id).await.unconfirmed, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE group_id > 0")
            .await,
        3
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opting_out_after_the_confirm_is_kept_to_until_the_moment_of_sending() {
    let (t, fake) = ready().await;
    t.crowd(4).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    let out = async |address: &'static str| {
        t.db.call(move |c| inbox::opt_out(c, "email", address, "unsubscribe", now, now))
            .await
            .unwrap();
    };
    out("g1@example.com").await;
    t.sql("UPDATE contacts SET archived_at = 1 WHERE id = 2")
        .await;
    // Already in the outbox, waiting to be tried again.
    fake.set(|s| s.send_status = 429);
    t.pass(now).await;
    let waits = t.outbox().await;
    assert!(
        waits.len() == 1 && waits[0].starts_with("queued "),
        "{waits:?}"
    );
    out("g3@example.com").await;
    fake.set(|s| s.send_status = 200);
    t.sender_turns(now + HOUR_MS, 4).await;
    assert_eq!(to_of(&fake.sends()), ["g4@example.com"]);
    let mut left = t.went(id).await.left_out;
    left.sort();
    assert_eq!(
        left,
        [("archived".to_owned(), 1), ("opted_out".to_owned(), 2)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_text_goes_only_where_consent_holds_and_says_how_to_stop() {
    let (t, fake): (T, TextFake) = text_setup("twilio").await;
    t.sql(OPEN_HOURS).await;
    t.crowd(3).await;
    let ada = t.named("ada@example.com", "Ada", 1).await;
    t.tag_at(ada, "past", ADMIN, 1).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '{ADA_PHONE}' WHERE id = {ada}"
    ))
    .await;
    let id = t.group("text", "Hi {first_name}, we are open.").await;
    let last = t.see(&format!("/groups/{id}/confirm")).await;
    assert!(
        last.contains("Send this text to 3 people?") && last.contains("1 left out:"),
        "{last}"
    );
    t.confirm_group(id).await;
    t.sql("UPDATE contacts SET text_consent = 'none' WHERE id = 2")
        .await;
    t.sender_turns(soon(), 5).await;
    let said: Vec<Value> = fake
        .sends()
        .iter()
        .map(|s| s["msg"]["Body"].clone())
        .collect();
    assert_eq!(
        said,
        [
            "Hi P1, we are open.\nReply STOP to opt out.",
            "Hi P3, we are open.\nReply STOP to opt out."
        ]
    );
    // Words of their own for it aren't doubled.
    let own = t.group("text", "Open. Text STOP to end.").await;
    let page = t.see(&format!("/groups/{own}")).await;
    assert!(!page.contains("Text STOP to end.\nReply STOP"), "{page}");
}

// The phones and their services are in debug builds only, as the stand-in network is.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_text_rings_no_phone_and_takes_no_photo_but_a_reply_to_it_rings() {
    let (t, fake): (T, TextFake) = text_setup("twilio").await;
    t.sql(OPEN_HOURS).await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    t.tag_at(ada, "past", ADMIN, 1).await;
    let max = super::push::Phone::start("push-j.example", "93.184.216.70").await;
    t.has_on("max@example.com", &max, false).await;
    // Somebody has a photo in the reply box for the same person.
    t.sql(&format!(
        "INSERT INTO photos (contact_id, state, created_at, kind, size, bytes) VALUES ({ada}, 'kept', 1, 'image/png', 1, x'00')"
    ))
    .await;
    let id = t.group("text", "We are open.").await;
    t.confirm_group(id).await;
    t.sender_turns(soon(), 2).await;
    let sends = fake.sends();
    assert_eq!(sends.len(), 1);
    assert!(sends[0]["msg"].get("MediaUrl").is_none(), "{sends:?}");
    // One that came to wait on Today is the group's still.
    t.sql(
        "UPDATE messages SET state = 'waiting', waiting_reason = 'late' WHERE group_id IS NOT NULL",
    )
    .await;
    assert_eq!(t.tell(0).await, 0);
    t.message(Some(ada), "received", "see you there").await;
    assert_eq!(t.tell(0).await, 1);
    assert_eq!(max.titles(), ["Ada"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_days_limit_and_the_sending_hours_hold() {
    let (t, fake) = ready().await;
    t.crowd(12).await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '10')")
        .await;
    let limit =
        t.db.call(|c| highwest::send::limit_of(c, "email"))
            .await
            .unwrap();
    assert_eq!(limit, 10, "the setting's name");
    let id = t.group("email", "Hi").await;
    let last = t.see(&format!("/groups/{id}/confirm")).await;
    assert!(last.contains("About 2 days: at most 8 a day"), "{last}");
    t.confirm_group(id).await;
    let now = soon();
    let end = t.sender_turns(now, 12).await;
    assert_eq!(
        fake.sends().len(),
        8,
        "a fifth of the day's limit stays for the rest"
    );
    // The app is woken when there is room again.
    let wake =
        t.db.call(move |c| engine::next_wake(c, end))
            .await
            .unwrap()
            .unwrap();
    assert!(
        (now + DAY_MS..now + DAY_MS + MIN_MS).contains(&wake),
        "{}",
        wake - now
    );
    // Closed at that time.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '02:00-02:01'); UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone'").await;
    let noon = (now / DAY_MS + 3) * DAY_MS + 12 * HOUR_MS;
    t.sender_turns(noon, 3).await;
    assert_eq!(fake.sends().len(), 8);
    let two = noon + 14 * HOUR_MS;
    let wake =
        t.db.call(move |c| engine::next_wake(c, noon))
            .await
            .unwrap();
    assert_eq!(wake, Some(two));
    t.pass(two).await;
    assert_eq!(fake.sends().len(), 9);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typed_answer_and_a_workflow_go_ahead_of_a_large_group() {
    let (t, fake) = ready().await;
    t.crowd(300).await;
    let bo = t.named("bo@example.com", "Bo", 1).await;
    let cy = t.named("cy@example.com", "Cy", 1).await;
    t.live_workflow(mailer("go", "Welcome", "Hi")).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    let end = t.sender_turns(now, 3).await;
    let (status, _, page) = t
        .email_post(
            &format!("/contacts/{bo}/email"),
            "member",
            &[("subject", "Answer"), ("body", "Yes")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    t.tag_at(cy, "go", ADMIN, end).await;
    t.drain(end).await;
    t.pass(end + PACE).await;
    let to = to_of(&fake.sends());
    assert_eq!(
        to[..3],
        ["g1@example.com", "g2@example.com", "g3@example.com"]
    );
    let mut next = to[3..5].to_vec();
    next.sort();
    assert_eq!(next, ["bo@example.com", "cy@example.com"], "{to:?}");
    assert!(to.len() <= 6, "the group goes on at its pace: {to:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_stops_by_itself_when_failures_run_high() {
    let (t, fake) = ready().await;
    t.crowd(40).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    let end = t.sender_turns(now, 10).await;
    let bounce = async |n: i64| {
        t.sql(&format!("UPDATE messages SET state = 'failed', error_code = 'bounced' WHERE group_id = {id} AND contact_id <= {n}")).await;
    };
    bounce(4).await;
    t.pass(end + PACE).await;
    assert_eq!(t.group_state(id).await, "sending", "four can be bad luck");
    bounce(5).await;
    t.sender_turns(end + 2 * PACE, 3).await;
    assert_eq!(t.group_state(id).await, "stopped failed");
    assert_eq!(fake.sends().len(), 11);
    let page = t.see(&format!("/groups/{id}")).await;
    assert!(
        page.contains("too many messages failed or bounced") && page.contains("Not sent"),
        "{page}"
    );
    let today = t.see("/today").await;
    assert!(
        today.contains("too many messages failed or bounced"),
        "{today}"
    );
}

/// What Mailgun tells of one email in a group, read as its webhook or, `listed`, as its list of
/// events, and applied.
async fn mailgun_says(t: &T, fake: &Fake, event: &str, to: &str, listed: bool, at: i64) {
    let id = async |which: &str| {
        t.sql_text(&format!(
            "SELECT {which} FROM messages WHERE to_addr = '{to}' ORDER BY id DESC"
        ))
        .await
    };
    let (our, theirs) = (id("our_id").await, id("provider_id").await);
    let post = mailgun_event(event, at / 1000, "tok", MG_SIGNING);
    let mut post: Value = serde_json::from_slice(&post).unwrap();
    post["event-data"]["recipient"] = to.into();
    post["event-data"]["user-variables"]["our_id"] = our.into();
    post["event-data"]["message"]["headers"]["message-id"] = theirs.into();
    fake.set(|s| s.events = vec![post["event-data"].clone()]);
    let mg = mailgun(fake);
    let items = off(move || {
        if listed {
            return mg.since(at - 1_000, None).unwrap().unwrap().0;
        }
        let headers = [("content-type".to_owned(), "application/json".to_owned())].into();
        let body = post.to_string().into_bytes();
        mg.read_hook(&held(&headers, &body, at)).unwrap().items
    })
    .await;
    assert!(!items.is_empty());
    t.db.call(move |c| {
        let conn = highwest::email::active(c, "email")?.unwrap();
        inbox::apply_incoming(c, &conn, &items, at)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spam_complaints_stop_it_and_ordinary_unsubscribes_do_not() {
    let (t, fake) = ready().await;
    t.crowd(40).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let end = t.sender_turns(soon(), 5).await;
    for n in 1..4 {
        mailgun_says(
            &t,
            &fake,
            "unsubscribed",
            &format!("g{n}@example.com"),
            n == 1,
            end,
        )
        .await;
    }
    t.pass(end + PACE).await;
    assert_eq!(
        t.group_state(id).await,
        "sending",
        "leaving isn't complaining"
    );
    // They pressed the link first, and reported it as spam after that.
    t.db.call(move |c| inbox::opt_out(c, "email", "g4@example.com", "unsubscribe", end + 9, end))
        .await
        .unwrap();
    mailgun_says(&t, &fake, "complained", "g4@example.com", false, end).await;
    t.pass(end + 2 * PACE).await;
    assert_eq!(t.group_state(id).await, "sending", "one can be bad luck");
    mailgun_says(&t, &fake, "complained", "g5@example.com", true, end).await;
    t.sender_turns(end + 3 * PACE, 3).await;
    assert_eq!(t.group_state(id).await, "stopped complaints");
    assert_eq!(fake.sends().len(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_after_a_restore_takes_the_message_that_waits_on_today() {
    let (t, fake) = ready().await;
    t.crowd(3).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    // One is in the outbox, to be tried again, when the backup is restored.
    fake.set(|s| s.send_status = 429);
    t.pass(now).await;
    fake.set(|s| s.send_status = 200);
    t.restored().await;
    t.sql("UPDATE inbox_state SET started_at = 1").await;
    let waits = "SELECT count(*) FROM messages WHERE state = 'waiting'";
    assert_eq!(t.sql_i64(waits).await, 1);
    t.page_post(&format!("/groups/{id}/stop"), "admin", "")
        .await;
    assert_eq!(t.sql_i64(waits).await, 0);
    t.sender_turns(now + HOUR_MS, 3).await;
    assert!(fake.sends().is_empty());
    assert_eq!(t.went(id).await.to_go, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_is_told_apart_from_one_that_only_shouts_stop_and_keeps_room_for_the_line() {
    let (t, _fake): (T, TextFake) = text_setup("twilio").await;
    t.crowd(1).await;
    for (body, added) in [
        ("STOP by today!", true),
        ("Reply now. STOP waiting", true),
        ("Open. Reply STOP to end.", false),
        ("Open. Reply with \"STOP\" to end.", false),
    ] {
        let id = t.group("text", body).await;
        let page = t.see(&format!("/groups/{id}")).await;
        assert_eq!(
            page.contains("\nReply STOP to opt out."),
            added,
            "{body}: {page}"
        );
    }
    // Ten texts hold 1,530 characters, the added line's 23 among them.
    let post = async |n: usize| {
        let body = "a".repeat(n);
        t.email_post("/groups", "admin", &[("channel", "text"), ("body", &body)])
            .await
    };
    assert_eq!(post(1_507).await.0, StatusCode::SEE_OTHER);
    let (status, _, page) = post(1_508).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("with the line on how to opt out"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_leaves_the_rest_unsent() {
    let (t, fake) = ready().await;
    t.crowd(5).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    t.sender_turns(now, 2).await;
    // The third is in the outbox, to be tried again.
    fake.set(|s| s.send_status = 429);
    t.pass(now + 2 * PACE).await;
    fake.set(|s| s.send_status = 200);
    let page = t.see(&format!("/groups/{id}")).await;
    assert!(
        page.contains("2 of 5") && page.contains("Stop</button>"),
        "{page}"
    );
    let (status, _) = t
        .page_post(&format!("/groups/{id}/stop"), "admin", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.sender_turns(now + HOUR_MS, 4).await;
    assert_eq!(fake.sends().len(), 2);
    let went = t.went(id).await;
    assert_eq!((went.sent, went.to_go), (2, 3));
    assert_eq!(t.group_state(id).await, "stopped");
    // Stopped is for good.
    t.page_post(&format!("/groups/{id}/resume"), "admin", "")
        .await;
    assert_eq!(t.group_state(id).await, "stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_group_email_goes_without_an_address_or_through_postmark() {
    let (t, fake) = ready().await;
    t.crowd(3).await;
    let id = t.group("email", "Hi").await;
    let at = format!("/groups/{id}/confirm");
    let seen = seen_of(&t.see(&at).await);
    t.sql("DELETE FROM settings WHERE key = 'email_footer'")
        .await;
    let page = t.see(&at).await;
    assert!(
        page.contains("need your postal address") && seen_of(&page).is_empty(),
        "{page}"
    );
    let (status, _, _) = t.email_post(&at, "admin", &[("seen", &seen)]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    t.sql(ADDRESS).await;
    t.confirm_group(id).await;
    // Taken out while it goes: it pauses, and Resume needs the address back.
    t.sql("DELETE FROM settings WHERE key = 'email_footer'")
        .await;
    let now = soon();
    t.pass(now).await;
    assert_eq!(t.group_state(id).await, "paused address");
    t.page_post(&format!("/groups/{id}/resume"), "admin", "")
        .await;
    assert_eq!(t.group_state(id).await, "paused address");
    t.sql(ADDRESS).await;
    t.page_post(&format!("/groups/{id}/resume"), "admin", "")
        .await;
    t.pass(now + PACE).await;
    assert_eq!(fake.sends().len(), 1);
    t.sql("UPDATE connections SET provider = 'postmark'").await;
    t.pass(now + 2 * PACE).await;
    assert_eq!(t.group_state(id).await, "paused postmark");
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_restore_nothing_more_goes_until_an_admin_resumes_it() {
    let (t, fake) = ready().await;
    t.crowd(3).await;
    let id = t.group("email", "Hi").await;
    t.confirm_group(id).await;
    let now = soon();
    t.pass(now).await;
    t.restored().await;
    t.sql("UPDATE inbox_state SET started_at = 1").await;
    t.sender_turns(now + PACE, 3).await;
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(t.group_state(id).await, "paused restore");
    let page = t.see(&format!("/groups/{id}")).await;
    assert!(
        page.contains("restored from a backup") && page.contains("Resume"),
        "{page}"
    );
    assert!(t.see("/today").await.contains("restored from a backup"));
    // Workflows going on doesn't start it.
    t.page_post("/workflows/resume", "admin", "").await;
    t.pass(now + 5 * PACE).await;
    assert_eq!(fake.sends().len(), 1);
    t.page_post(&format!("/groups/{id}/resume"), "admin", "")
        .await;
    t.sender_turns(now + 6 * PACE, 3).await;
    assert_eq!(fake.sends().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_gets_near_a_group_message() {
    let (t, fake) = ready().await;
    t.crowd(2).await;
    let id = t.group("email", "Hi").await;
    let at = |rest: &str| format!("/groups/{id}{rest}");
    let seen = seen_of(&t.see(&at("/confirm")).await);
    for role in ["member", "viewer"] {
        for path in [
            "/groups".to_owned(),
            "/groups/new".into(),
            at(""),
            at("/frame"),
            at("/confirm"),
        ] {
            let (status, _, _) = t.get(&path, Some(&t.person(role))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
        for path in [
            "/groups".to_owned(),
            at(""),
            at("/test"),
            at("/confirm"),
            at("/stop"),
            at("/resume"),
            at("/delete"),
        ] {
            let form = [
                ("seen", seen.as_str()),
                ("to", "me@example.com"),
                ("subject", "S"),
                ("body", "B"),
            ];
            let (status, _, _) = t.email_post(&path, role, &form).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
        let (_, _, page) = t.get("/contacts?tag=past", Some(&t.person(role))).await;
        assert!(!page.contains("/groups"), "{role}");
    }
    let (status, _, _) = t.get(&at("/confirm"), Some(&t.agent("j1", "admin"))).await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(t.group_state(id).await, "draft");
    t.pass(soon()).await;
    assert!(fake.sends().is_empty());
    let page = t.see("/contacts?tag=past").await;
    assert!(page.contains("/groups/new?tag=past"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_reaches_only_the_person_who_asked() {
    let (t, fake) = ready().await;
    t.crowd(2).await;
    let id = t.group("email", "Hi {first_name}").await;
    let at = format!("/groups/{id}/test?n=1");
    let (status, _, page) = t.email_post(&at, "admin", &[("to", "nonsense")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("value=\"nonsense\""), "{page}");
    let (status, _, page) = t
        .email_post(&at, "admin", &[("to", "me@example.com")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    t.sender_turns(soon(), 3).await;
    let sent = fake.sends();
    assert_eq!(to_of(&sent), ["me@example.com"]);
    assert!(
        sent[0]["msg"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Hi P2")
    );
    assert_eq!(t.group_state(id).await, "draft");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_designed_group_email_keeps_its_look_and_a_bad_draft_keeps_its_words() {
    let (t, fake) = ready().await;
    t.crowd(1).await;
    let form = [
        ("tag", "past"),
        ("subject", "News"),
        ("layout", "designed"),
        ("body", "# Hello {first_name}\n\nWe moved."),
    ];
    let (status, _, _) = t.email_post("/groups", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let frame = t.see("/groups/1/frame").await;
    assert!(
        frame.contains("Hello P1") && frame.contains("1 High Street"),
        "{frame}"
    );
    t.confirm_group(1).await;
    t.pass(soon()).await;
    let html = fake.sends()[0]["msg"]["html"].as_str().unwrap().to_owned();
    assert!(
        html.contains("Hello P1") && html.contains("1 High Street") && html.contains("/u/"),
        "{html}"
    );
    let bad = [
        ("tag", "past"),
        ("subject", "S"),
        ("body", "See {booking_date} <b>"),
    ];
    let (status, _, page) = t.email_post("/groups", "admin", &bad).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("See {booking_date} &lt;b&gt;")
            && page.contains("can&#39;t use booking values")
            || page.contains("can't use booking values"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_thousand_contacts_stay_quick() {
    let (t, fake) = ready().await;
    t.crowd(10_000).await;
    let id = t.group("email", "Hi").await;
    let started = std::time::Instant::now();
    let last = t.see(&format!("/groups/{id}/confirm")).await;
    assert!(last.contains("Send to 10,000 people"), "{last}");
    let shown = started.elapsed();
    t.confirm_group(id).await;
    let confirmed = started.elapsed();
    let now = soon();
    t.sender_turns(now, 20).await;
    let sent = started.elapsed();
    t.see(&format!("/groups/{id}")).await;
    let all = started.elapsed();
    println!("shown {shown:?}, confirmed {confirmed:?}, 20 sent {sent:?}, results {all:?}");
    assert_eq!(fake.sends().len(), 20);
    // A debug build on a busy machine; a scan for every message would take far longer.
    assert!(all < Duration::from_secs(20), "{all:?}");
}
