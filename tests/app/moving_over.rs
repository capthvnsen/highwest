//! Moving the business's number and sending address here: the message for the old system's
//! support, what the providers say of the number and the records, and the test email.

use super::texts::{TextFake, text_setup};
use super::*;

const SID: &str = "ACaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MOVE: &str = "/settings/texts/move";

fn move_form<'a>(with: &[(&'a str, &'a str)]) -> String {
    let mut form = vec![
        ("account", SID),
        ("location", "ve9EPM428h8vShlRW1KT"),
        (
            "numbers",
            "(415) 555-0123\r\n+1 415 555 0124, 415-555-0123\r\n",
        ),
        ("when", "Tuesday after 7 pm Eastern"),
    ];
    for (k, v) in with {
        form.iter_mut().find(|f| f.0 == *k).unwrap().1 = v;
    }
    form_body(&form)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_move_form_writes_the_message_and_never_takes_a_token() {
    let t = setup().await;
    let (_, _, page) = t.get(MOVE, Some(&t.person("admin"))).await;
    for said in [
        "port-out PIN",
        "Registration does not come along",
        "Twilio porting guide",
        "Telnyx porting guide",
        "don't delete, release or disconnect",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }
    assert!(!page.contains("id=\"message-text\""));
    let (status, page) = t.page_post(MOVE, "admin", &move_form(&[])).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for said in [
        "Direction: LC Phone to Twilio",
        &format!("Gaining Twilio Account SID: {SID}"),
        "Location ID of the sub-account: ve9EPM428h8vShlRW1KT",
        "Numbers:\n+14155550123\n+14155550124\nPreferred time: Tuesday after 7 pm Eastern",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }

    // A token in any box is refused and not shown back.
    let token = "0123456789abcdef0123456789abcdef";
    for field in ["account", "location", "numbers", "when"] {
        let (status, page) = t
            .page_post(MOVE, "admin", &move_form(&[(field, token)]))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
        assert!(page.contains("Auth Token. Never send it"), "{field}");
        assert!(!page.contains(token), "{field}");
    }
    for (field, bad) in [
        ("account", "AC123"),
        ("location", "two words"),
        ("numbers", "+1 800 555 0123"),
        ("numbers", "+44 20 7946 0000"),
        ("numbers", " \n "),
        ("when", ""),
    ] {
        let (status, page) = t
            .page_post(MOVE, "admin", &move_form(&[(field, bad)]))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field} {bad}");
        assert!(!page.contains("id=\"message-text\""), "{field} {bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_moves_a_number_or_an_address() {
    let t = setup().await;
    for role in ["member", "viewer"] {
        let (status, _, _) = t.get(MOVE, Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for path in [
            MOVE,
            "/settings/texts/registration",
            "/settings/email/records",
            "/settings/email/test",
        ] {
            let (status, _) = t.page_post(path, role, &move_form(&[])).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_twilio_account_is_filled_in_and_its_registration_is_left_to_twilio() {
    let (t, fake) = text_setup("twilio").await;
    let (_, _, page) = t.get(MOVE, Some(&t.person("admin"))).await;
    let account = t
        .sql_text("SELECT settings ->> 'account' FROM connections")
        .await;
    assert!(page.contains(&format!("value=\"{account}\"")), "{page}");
    assert!(
        page.contains("can't see whether (415) 555-0100 is registered"),
        "{page}"
    );
    // Asking anyway calls nobody.
    let before = fake.calls().len();
    let (status, _) = t
        .page_post("/settings/texts/registration", "admin", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(fake.calls().len(), before);
}

async fn asked(t: &T, fake: &TextFake, status: u16, body: Value) -> (StatusCode, String) {
    fake.campaign(status, body);
    t.page_post("/settings/texts/registration", "admin", "")
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telnyx_says_whether_the_number_is_on_a_campaign() {
    let (t, fake) = text_setup("telnyx").await;
    let before = fake.calls().len();
    let (_, _, page) = t.get(MOVE, Some(&t.person("admin"))).await;
    assert!(page.contains("Ask Telnyx about (415) 555-0100"), "{page}");
    assert_eq!(fake.calls().len(), before, "opening the page asks nothing");
    let on = "is on a texting campaign";
    for body in [
        json!({ "assignmentStatus": "ASSIGNED" }),
        json!({ "data": { "assignmentStatus": "ASSIGNED" } }),
    ] {
        let (status, page) = asked(&t, &fake, 200, body).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(on), "{page}");
    }
    for (code, body, said) in [
        (404, json!({}), "doesn't have (415) 555-0100"),
        (
            200,
            json!({ "assignmentStatus": "PENDING_ASSIGNMENT" }),
            "still adding",
        ),
        (
            200,
            json!({ "assignmentStatus": "FAILED_ASSIGNMENT" }),
            "couldn't add",
        ),
        (
            200,
            json!({ "assignmentStatus": "PENDING_UNASSIGNMENT" }),
            "taking (415) 555-0100 off",
        ),
        // No answer is never taken for a yes or a no.
        (200, json!({}), "couldn't ask Telnyx"),
        (500, json!({}), "couldn't ask Telnyx"),
    ] {
        let (_, page) = asked(&t, &fake, code, body).await;
        assert!(page.contains(said) && !page.contains(on), "{said}: {page}");
    }
}

async fn email_page(t: &T) -> String {
    t.get("/settings/email", Some(&t.person("admin"))).await.2
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_email_page_lists_mailguns_records_and_whether_each_is_seen() {
    let (t, fake) = setup_email().await;
    let page = email_page(&t).await;
    assert!(
        page.contains("Moving your sending address here") && page.contains("Never remove the MX"),
        "{page}"
    );
    t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    let page = email_page(&t).await;
    assert!(page.contains("Get the records") && !page.contains("Not seen yet"));
    fake.set(|s| (s.spf_valid, s.dkim_valid) = (true, false));
    let (status, to) = t.page_post("/settings/email/records", "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (
            StatusCode::SEE_OTHER,
            "/settings/email?saved=records#records"
        )
    );
    let page = email_page(&t).await;
    // SPF and the tracking record are seen, DKIM is not.
    assert_eq!(page.matches(">Seen<").count(), 2, "{page}");
    assert_eq!(page.matches(">Not seen yet<").count(), 1, "{page}");
    for said in [
        "value=\"v=spf1 include:mailgun.org ~all\"",
        &format!("value=\"k1._domainkey.{MG_DOMAIN}\""),
        "data-copy=\"rec1-name\"",
        "data-copy=\"rec1-value\"",
        "Only one SPF record",
        "You can skip it",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }
    // A provider that can't be asked leaves what was known.
    fake.set(|s| s.redirect = Some("http://127.0.0.1:9/elsewhere".into()));
    let (status, page) = t.page_post("/settings/email/records", "admin", "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(page.matches(">Seen<").count(), 2, "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmarks_records_are_looked_at_in_postmark() {
    let (t, fake) = setup_email().await;
    t.email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    let page = email_page(&t).await;
    assert!(
        page.contains("DKIM and Return-Path should both say Verified"),
        "{page}"
    );
    assert!(!page.contains("Get the records") && !page.contains(">Seen<"));
    let before = fake.calls().len();
    let (status, _) = t.page_post("/settings/email/records", "admin", "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(fake.calls().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_email_goes_through_the_outbox_and_its_reply_is_noticed() {
    let (t, fake) = setup_email().await;
    t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    let send = async |to: &str| {
        t.page_post("/settings/email/test", "admin", &form_body(&[("to", to)]))
            .await
    };
    let (status, page) = send("not an address").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Check the email address."), "{page}");
    // An address that unsubscribed gets no test either.
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'gone@example.com', 'out', 'unsubscribe', 1, 1)").await;
    let (status, page) = send("gone@example.com").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Unsubscribed from email"), "{page}");

    let (status, to) = send("Me@Example.com").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/email?saved=test#test")
    );
    assert!(email_page(&t).await.contains("on its way"));
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let sent = &fake.sends()[0]["msg"];
    assert_eq!(sent["to"], "me@example.com");
    assert!(sent["subject"].as_str().unwrap().starts_with("Test email"));
    let page = email_page(&t).await;
    assert!(
        page.contains("A test email went to me@example.com. No reply from there has arrived yet."),
        "{page}"
    );
    // This connection has its own reply-to, so the page says to look there.
    assert!(
        page.contains("The reply goes to") && page.contains("hello@lanebakery.example"),
        "{page}"
    );
    t.sql("INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, body, state, created_at)
           SELECT contact_id, 'email', 'in', to_addr, 'x@example.com', 'Got it', 'received', 2 FROM messages WHERE direction = 'out'").await;
    assert!(
        email_page(&t)
            .await
            .contains("A reply from there has arrived.")
    );

    // Two more fill the hour.
    for to in ["a@example.com", "b@example.com"] {
        assert_eq!(send(to).await.0, StatusCode::SEE_OTHER);
    }
    let (status, page) = send("c@example.com").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("3 test emails in the last hour"), "{page}");
}
