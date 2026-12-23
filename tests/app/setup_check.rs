//! The Setup check page: admin only, each item done, not done or failed, and its buttons.

use super::*;
use highwest::setup::{Check, Mark};

impl T {
    async fn check(&self) -> Check {
        self.db.call(|c| highwest::setup::check(c)).await.unwrap()
    }

    async fn setup_page(&self) -> String {
        let (status, _, page) = self.get("/setup", Some(&self.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page
    }

    async fn test_text_to(&self, phone: &str) -> (StatusCode, String) {
        self.page_post("/setup/text", "admin", &form_body(&[("phone", phone)]))
            .await
    }

    async fn count(&self, sql: &str) -> i64 {
        self.sql_i64(sql).await
    }
}

const FOLLOW_UP: &str = "Follow up with new leads";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_opens_setup_check_or_presses_its_buttons() {
    let t = setup().await;
    for role in ["member", "viewer"] {
        let (status, _, _) = t.get("/setup", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
        for path in [
            "/setup/email",
            "/setup/text",
            "/setup/booking",
            "/setup/workflow",
        ] {
            let (status, _) = t
                .page_post(path, role, &form_body(&[("phone", "415-555-0123")]))
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    assert_eq!(t.count("SELECT count(*) FROM booking_types").await, 0);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM workflows WHERE name = '{FOLLOW_UP}'"
        ))
        .await,
        0
    );
    assert_eq!(t.count("SELECT count(*) FROM contacts").await, 0);
    let (status, _, _) = t.get("/setup", None).await;
    assert_ne!(status, StatusCode::OK);
    let page = t.setup_page().await;
    assert!(page.contains("Setup check"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_and_today_link_to_setup_check_for_admins_while_something_is_undone() {
    let t = setup().await;
    let admin = t.person("admin");
    let (_, _, settings) = t.get("/settings", Some(&admin)).await;
    assert!(settings.contains("href=\"/setup\""), "{settings}");
    let (_, _, today) = t.get("/today", Some(&admin)).await;
    assert!(today.contains("href=\"/setup\""), "{today}");
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!today.contains("href=\"/setup\""), "{today}");
    // With no email connected, the three records say so once, not three times.
    let page = t.setup_page().await;
    assert_eq!(
        page.matches("Email isn&#39;t connected yet.").count()
            + page.matches("Email isn't connected yet.").count(),
        1,
        "{page}"
    );
    assert!(page.contains("SPF, DKIM and DMARC"), "{page}");

    // Everything that can be checked is done: the reminder goes, the link in Settings stays.
    // Postmark's records are the person's to check, so they never keep the reminder on.
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'postmark', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1),
                  ('text', 'twilio', 'BBBBBBBBBBBBBBBBBBBBBB', '{}', x'00', 'connected', 'x', 1, 1);
         INSERT INTO messages (channel, direction, to_addr, body, state, created_at)
           VALUES ('text', 'out', '+14155550199', 'Test', 'sent', 1);
         INSERT INTO activity (at, actor, action, object, detail)
           VALUES (1, 'person:admin@example.com', 'sent a test text', 'message:1', '')",
    )
    .await;
    assert_eq!(
        t.page_post("/setup/booking", "admin", "").await.0,
        StatusCode::SEE_OTHER
    );
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "stop" } } }),
    )
    .await;
    assert!(t.check().await.undone(), "no form yet");
    let (status, to) = t
        .sends("/settings/forms", "admin", &[("name", "Contact us")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let c = t.check().await;
    assert!(!c.undone());
    let (_, _, today) = t.get("/today", Some(&admin)).await;
    assert!(!today.contains("href=\"/setup\""), "{today}");
    let (_, _, settings) = t.get("/settings", Some(&admin)).await;
    assert!(settings.contains("href=\"/setup\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_records_are_not_done_until_checked_then_done_or_failed_as_mailgun_says() {
    let (t, fake) = setup_email().await;
    let admin = t.person("admin");
    // Nothing connected: both records wait on email, with the link to connect it.
    let c = t.check().await;
    assert_eq!((c.spf.state, c.dkim.state), (Mark::NotDone, Mark::NotDone));
    let page = t.setup_page().await;
    assert!(page.contains("href=\"/settings/email\"") && page.contains("Connect email"));
    assert!(!page.contains("Check email records"));

    let (status, _, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let c = t.check().await;
    assert_eq!((c.spf.state, c.dkim.state), (Mark::NotDone, Mark::NotDone));
    assert!(c.can_check_records && c.undone());
    assert!(t.setup_page().await.contains("Check email records"));
    // Opening the page asks the provider nothing.
    assert!(!fake.calls().iter().any(|c| c.contains("/verify")));

    // SPF is in place, DKIM is not: one done, one failed with a fix and a link.
    fake.set(|s| (s.spf_valid, s.dkim_valid) = (true, false));
    let (status, to) = t.page_post("/setup/email", "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/setup?saved=records")
    );
    let c = t.check().await;
    assert_eq!((c.spf.state, c.dkim.state), (Mark::Done, Mark::Failed));
    assert!(c.dkim.said.contains("DKIM") && c.dkim.said.contains(MG_DOMAIN));
    assert_eq!(c.dkim.fix.as_ref().unwrap().1, "/settings/email");
    // Only the provider's own host was asked.
    assert!(
        fake.calls()
            .iter()
            .any(|c| c == &format!("PUT /v4/domains/{MG_DOMAIN}/verify"))
    );

    // DMARC is never looked up: it is the person's to check, with the record to add.
    assert_eq!(c.dmarc.state, Mark::Yourself);
    let (_, _, page) = t.get("/setup?saved=records", Some(&admin)).await;
    assert!(page.contains("Check this yourself"), "{page}");
    assert!(
        page.contains(&format!("_dmarc.{MG_DOMAIN}")) && page.contains("v=DMARC1"),
        "{page}"
    );
    assert!(page.contains("Failed") && page.contains("Done") && page.contains("Checked just now"));

    fake.set(|s| s.dkim_valid = true);
    t.page_post("/setup/email", "admin", "").await;
    let c = t.check().await;
    assert_eq!((c.spf.state, c.dkim.state), (Mark::Done, Mark::Done));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_cannot_be_asked_leaves_the_records_as_they_were() {
    let (t, fake) = setup_email().await;
    t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    fake.set(|s| s.redirect = Some("http://127.0.0.1:9/elsewhere".into()));
    let (status, page) = t.page_post("/setup/email", "admin", "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(page.contains("ask the email provider"), "{page}");
    let c = t.check().await;
    assert_eq!((c.spf.state, c.dkim.state), (Mark::NotDone, Mark::NotDone));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_records_are_the_persons_to_check() {
    let (t, fake) = setup_email().await;
    t.email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    let c = t.check().await;
    assert_eq!(
        (c.spf.state, c.dkim.state, c.dmarc.state),
        (Mark::Yourself, Mark::Yourself, Mark::Yourself)
    );
    assert!(!c.can_check_records);
    let page = t.setup_page().await;
    assert!(page.contains("Sender Signatures") && !page.contains("Check email records"));
    // Asking anyway changes nothing and calls nobody.
    let before = fake.calls().len();
    let (status, _) = t.page_post("/setup/email", "admin", "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(fake.calls().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_text_needs_a_connection_and_a_number_it_may_text() {
    let t = setup().await;
    let c = t.check().await;
    assert_eq!(c.text.state, Mark::NotDone);
    assert_eq!(c.text.fix.as_ref().unwrap().1, "/settings/texts");
    assert!(!c.can_send_text);
    let (status, page) = t.test_text_to("(415) 555-0123").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Not sent"), "{page}");
    // Nothing was made on the way to the refusal.
    assert_eq!(t.count("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(t.count("SELECT count(*) FROM messages").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_text_goes_through_the_outbox_once_and_three_an_hour_at_most() {
    let (t, fake) = texts::text_setup("twilio").await;
    let c = t.check().await;
    assert_eq!(c.text.state, Mark::NotDone);
    assert!(c.can_send_text);
    assert!(t.setup_page().await.contains("name=\"phone\""));

    let (status, to) = t.test_text_to("(415) 555-0199").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/setup?saved=text")
    );
    // It is in the normal outbox, from a person, to a contact made for the number.
    assert_eq!(t.outbox().await, ["queued - -"]);
    assert_eq!(
        t.sql_text("SELECT author || ' ' || to_addr FROM messages")
            .await,
        format!("{ADMIN} +14155550199")
    );
    assert_eq!(
        t.sql_text("SELECT first_name || ' ' || last_name || ' ' || text_consent FROM contacts")
            .await,
        "Setup test yes"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM activity WHERE action = 'sent a test text'")
            .await,
        1
    );
    // Still on its way: not done.
    assert_eq!(t.check().await.text.state, Mark::NotDone);

    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let sent = &fake.sends()[0]["msg"];
    assert_eq!(
        (sent["To"].as_str(), sent["From"].as_str()),
        (Some("+14155550199"), Some("+14155550100"))
    );
    assert!(
        sent["Body"].as_str().unwrap().contains("test text"),
        "{sent}"
    );
    let c = t.check().await;
    assert_eq!(c.text.state, Mark::Done);
    assert!(t.setup_page().await.contains("(415) 555-0199"));

    // Two more fill the hour; the fourth is refused before it makes a contact or a message.
    for n in ["0198", "0197"] {
        assert_eq!(
            t.test_text_to(&format!("415-555-{n}")).await.0,
            StatusCode::SEE_OTHER
        );
    }
    let (status, page) = t.test_text_to("415-555-0196").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("3 test texts in the last hour"), "{page}");
    assert!(page.contains("415-555-0196"), "the number stays in the box");
    assert_eq!(t.outbox().await.len(), 3);
    assert_eq!(
        t.count("SELECT count(*) FROM contacts WHERE phone = '+14155550196'")
            .await,
        0
    );
    // An hour on, it can send again.
    t.sql("UPDATE activity SET at = at - 3700000 WHERE action = 'sent a test text'")
        .await;
    assert_eq!(
        t.test_text_to("415-555-0196").await.0,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_text_keeps_the_normal_stop_and_consent_rules() {
    let (t, fake) = texts::text_setup("twilio").await;
    // A number HighWest knows without consent is not given consent by a test.
    let ada = t
        .texter("ada@example.com", "Ada", texts::ADA_PHONE, false)
        .await;
    let (status, page) = t.test_text_to(texts::ADA_PHONE).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("consent"), "{page}");
    assert_eq!(
        t.sql_text(&format!(
            "SELECT text_consent FROM contacts WHERE id = {ada}"
        ))
        .await,
        "none"
    );
    // A number that said stop is never texted.
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('text', '+14155550177', 'out', 'keyword', 1, 1)").await;
    let (status, page) = t.test_text_to("415-555-0177").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Opted out"), "{page}");
    // Not a number it may text.
    for bad in ["12", "900-555-0123", "911"] {
        assert_eq!(
            t.test_text_to(bad).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    assert_eq!(t.outbox().await, Vec::<String>::new());
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert_eq!(fake.sends().len(), 0);
    assert_eq!(
        t.count("SELECT count(*) FROM activity WHERE action = 'sent a test text'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_test_text_says_what_to_fix() {
    let (t, fake) = texts::text_setup("twilio").await;
    fake.refuse_as_opted_out();
    assert_eq!(
        t.test_text_to("415-555-0199").await.0,
        StatusCode::SEE_OTHER
    );
    t.pass(highwest::now_ms()).await;
    let c = t.check().await;
    assert_eq!(c.text.state, Mark::Failed, "{:?}", t.outbox().await);
    assert_eq!(c.text.fix.as_ref().unwrap().1, "/settings/texts");
    assert!(c.text.said.contains("opted out"), "{}", c.text.said);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_booking_button_makes_one_booking_page_when_pressed_twice() {
    let t = setup().await;
    let c = t.check().await;
    assert_eq!(c.booking.state, Mark::NotDone);
    assert!(c.make_booking);
    assert!(
        t.setup_page()
            .await
            .contains("Create a 30-minute booking page")
    );
    for _ in 0..2 {
        assert_eq!(
            t.page_post("/setup/booking", "admin", "").await,
            (StatusCode::SEE_OTHER, "/setup?saved=booking".to_owned())
        );
    }
    assert_eq!(t.count("SELECT count(*) FROM booking_types").await, 1);
    assert_eq!(
        t.sql_text("SELECT minutes || ' ' || enabled || ' ' || (SELECT group_concat(email) FROM booking_type_people)
                    FROM booking_types").await,
        "30 1 admin@example.com"
    );
    // The person on it has the usual hours, so a customer can book at once.
    assert_eq!(
        t.count("SELECT count(*) FROM calendar_people WHERE takes_bookings = 1")
            .await,
        1
    );
    let key = t.sql_text("SELECT key FROM booking_types").await;
    let (status, _, page) = t.get(&format!("/b/{key}"), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let c = t.check().await;
    assert_eq!(c.booking.state, Mark::Done);
    assert!(!c.make_booking);
    assert!(
        !t.setup_page()
            .await
            .contains("Create a 30-minute booking page")
    );
    // A type that already exists, whoever made it, means there is nothing to make.
    t.page_post("/setup/booking", "admin", "").await;
    assert_eq!(t.count("SELECT count(*) FROM booking_types").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_workflow_button_makes_one_draft_that_stays_a_draft() {
    let t = setup().await;
    // The starter drafts the app ships with are drafts, so none of them is done.
    assert!(t.count("SELECT count(*) FROM workflows").await > 0);
    let c = t.check().await;
    assert_eq!(c.workflow.state, Mark::NotDone);
    assert!(c.make_workflow);
    for _ in 0..2 {
        assert_eq!(
            t.page_post("/setup/workflow", "admin", "").await,
            (StatusCode::SEE_OTHER, "/setup?saved=workflow".to_owned())
        );
    }
    let made = format!("SELECT count(*) FROM workflows WHERE name = '{FOLLOW_UP}'");
    assert_eq!(t.count(&made).await, 1);
    // Never published, never on, whoever looks.
    assert_eq!(
        t.sql_text(&format!("SELECT state || ' ' || coalesce(live_version_id, 'none') || ' ' || draft_changed_by FROM workflows WHERE name = '{FOLLOW_UP}'")).await,
        format!("off none {ADMIN}")
    );
    assert_eq!(t.count("SELECT count(*) FROM workflow_versions").await, 0);
    assert_eq!(
        t.count("SELECT count(*) FROM workflows WHERE state = 'on'")
            .await,
        0
    );
    // The page now points at the draft instead of offering another.
    let c = t.check().await;
    assert_eq!(c.workflow.state, Mark::NotDone);
    assert!(!c.make_workflow);
    let id = t
        .sql_i64(&format!(
            "SELECT id FROM workflows WHERE name = '{FOLLOW_UP}'"
        ))
        .await;
    assert_eq!(
        c.workflow.fix.as_ref().unwrap().1,
        format!("/workflows/{id}")
    );
    assert!(
        t.setup_page()
            .await
            .contains(&format!("href=\"/workflows/{id}\""))
    );
    // The draft is a sound one: nothing in it needs fixing before it is published.
    let problems =
        t.db.call(move |c| {
            let draft: String =
                c.query_row("SELECT draft FROM workflows WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            Ok(engine::validate(c, &serde_json::from_str(&draft).unwrap())?.len())
        })
        .await
        .unwrap();
    // Email is not connected here, so the only thing it may ask for is that.
    assert!(problems <= 1, "{problems}");

    // Once any workflow is on, the item is done and the button is gone.
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "stop" } } }),
    )
    .await;
    let c = t.check().await;
    assert_eq!(c.workflow.state, Mark::Done);
    t.page_post("/setup/workflow", "admin", "").await;
    assert_eq!(t.count(&made).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn importing_contacts_and_a_first_form_are_ticked_once_done() {
    let t = setup().await;
    let c = t.check().await;
    assert_eq!(
        (c.contacts.state, c.form.state),
        (Mark::NotDone, Mark::NotDone)
    );
    let page = t.setup_page().await;
    for words in [
        "Import your contacts</h2>",
        "Make your first form</h2>",
        "href=\"/settings/import-export\"",
        "href=\"/settings/forms\"",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }

    // One added by hand is not an import.
    t.named("ada@example.com", "Ada", 1).await;
    assert_eq!(t.check().await.contacts.state, Mark::NotDone);
    t.sql("INSERT INTO activity (at, actor, action, object, detail) VALUES (1, 'import:admin@example.com', 'imported contacts', 'settings', '1 added')").await;
    assert_eq!(t.check().await.contacts.state, Mark::Done);

    let (status, to) = t
        .sends("/settings/forms", "admin", &[("name", "Contact us")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let c = t.check().await;
    assert_eq!(c.form.state, Mark::Done);
    assert!(c.form.said.contains("Contact us"), "{}", c.form.said);
}
