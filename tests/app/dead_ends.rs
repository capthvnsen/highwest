//! Four things a first walk through the app ran into: Mailgun replies that never arrive, a
//! workflow "started by hand" with no way to start it, a daily limit said only after typing, and
//! a new website lead that appeared nowhere.

use super::once::filled;
use super::*;

const REPLIES: &str = "replies@mg.lanebakery.example";
const DAY: i64 = 24 * 3_600_000;

/// MAILGUN_FORM with the reply-to box left as given.
fn mailgun_form(reply_to: &str) -> Vec<(&str, &str)> {
    let mut form: Vec<(&str, &str)> = MAILGUN_FORM.to_vec();
    form.retain(|(k, _)| *k != "reply_to");
    form.push(("reply_to", reply_to));
    form
}

impl T {
    async fn connect_mailgun(&self, reply_to: &str) {
        let (status, _, page) = self
            .email_post("/settings/email", "admin", &mailgun_form(reply_to))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }

    async fn remove_email(&self) -> (StatusCode, axum::http::HeaderMap) {
        let (status, h, _) = self
            .email_post("/settings/email/remove", "admin", &[])
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        (status, h)
    }

    async fn email_settings(&self) -> Value {
        serde_json::from_str(&self.connection().await.unwrap().1).unwrap()
    }

    pub(super) async fn check_replies(&self) -> (StatusCode, String, String) {
        let body = filled(
            &self.page_of_admin("/settings/email").await,
            "/settings/email/replies",
            &[],
        );
        self.submit("admin", "/settings/email/replies", &body).await
    }
}

fn routes(fake: &Fake) -> Vec<Value> {
    fake.state.lock().unwrap().routes.clone()
}

fn route(description: &str, expression: &str, action: &str) -> Value {
    json!({ "id": format!("0a{}", description.len() + expression.len()), "priority": 0,
        "description": description, "expression": expression, "actions": [action] })
}

fn calls_to(fake: &Fake, call: &str) -> usize {
    fake.calls().iter().filter(|c| c.starts_with(call)).count()
}

/// The Reply-To of one more email, sent from the contact page.
async fn reply_to_of_a_send(t: &T, fake: &Fake, contact: i64) -> Value {
    let (status, _, page) = t
        .email_post(
            &format!("/contacts/{contact}/email"),
            "member",
            &[("subject", "Hi"), ("body", "Hello")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    fake.sends().last().unwrap()["msg"]["h:Reply-To"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_gets_a_reply_route_and_uses_the_address_only_once_its_dns_is_there() {
    let (t, fake) = setup_email().await;
    t.mail_ready().await;
    // MAILGUN_FORM's reply-to is on another domain: nothing to route.
    assert!(routes(&fake).is_empty() && calls_to(&fake, "GET /v3/routes") == 0);
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("hello@lanebakery.example</span>, the reply-to address you gave."),
        "{page}"
    );
    assert!(!page.contains("Check again") && !page.contains("mxa.mailgun.org"));

    t.remove_email().await;
    assert_eq!(calls_to(&fake, "GET /v3/routes"), 0);
    t.connect_mailgun("").await;
    let (_, _, key, _) = t.connection().await.unwrap();
    let made = routes(&fake);
    assert_eq!(made.len(), 1, "{made:?}");
    assert_eq!(made[0]["description"], "HighWest replies");
    assert_eq!(
        made[0]["expression"],
        r#"match_recipient("^replies@mg\.lanebakery\.example$")"#
    );
    assert_eq!(
        made[0]["actions"],
        json!([format!("forward(\"{ISS}/h/{key}\")")])
    );
    let s = t.email_settings().await;
    assert_eq!(
        (&s["repliesRoute"], &s["repliesDns"]),
        (&json!(true), &json!(false))
    );
    let page = t.page_of_admin("/settings/email").await;
    for needed in [
        "Replies don&#x27;t arrive in Conversations yet.",
        "mxa.mailgun.org",
        "mxb.mailgun.org",
        "priority 10",
        "Check again",
    ] {
        assert!(
            page.contains(needed) || page.contains(&needed.replace("&#x27;", "'")),
            "{needed}: {page}"
        );
    }
    assert!(!page.contains("route isn't in place") && !page.contains("Filter expression"));
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    // Until mail to it comes back, no customer is told to write there.
    assert_eq!(reply_to_of_a_send(&t, &fake, ada).await, Value::Null);

    fake.set(|s| s.mx_valid = true);
    let (status, to, page) = t.check_replies().await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(to, "/settings/email?checked=1#replies");
    assert_eq!(
        routes(&fake).len(),
        1,
        "the route it made is found, not made again"
    );
    let page = t.page_of_admin("/settings/email?checked=1").await;
    assert!(
        page.contains("</span> arrive in Conversations.") && page.contains("Checked just now."),
        "{page}"
    );
    assert!(page.contains("7 MB of files") && page.contains("open Logs in Mailgun."));
    assert!(!page.contains("mxa.mailgun.org"));
    assert_eq!(reply_to_of_a_send(&t, &fake, ada).await, json!(REPLIES));

    // And what a customer writes there lands in Conversations.
    let (_, _, key, _) = t.connection().await.unwrap();
    let ts = (highwest::now_ms() / 1000).to_string();
    let reply = form_body(&[
        ("timestamp", &ts),
        ("token", "route-1"),
        ("signature", &mailgun_signature(MG_SIGNING, &ts, "route-1")),
        ("sender", "ada@example.com"),
        ("from", "ada@example.com"),
        ("recipient", REPLIES),
        ("subject", "Re: Hi"),
        ("stripped-text", "Yes please"),
        ("Message-Id", "<r1@mail.example.com>"),
    ]);
    let mut w = Strangers::new();
    w.hold(
        "hook",
        &key,
        highwest::now_ms() - 1_000,
        "POST",
        "application/x-www-form-urlencoded",
        reply.as_bytes(),
    );
    w.arrive(&t).await;
    assert!(t.thread("member", ada).await.contains("Yes please"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_may_not_make_routes_gets_the_values_to_copy_and_a_route_made_by_hand_counts() {
    let (t, fake) = setup_email().await;
    fake.set(|s| {
        s.routes_write = 403;
        // It may not ask for a fresh look either: what Mailgun saw last is read.
        s.verify_status = 403;
        s.mx_valid = true;
    });
    t.connect_mailgun("").await;
    let s = t.email_settings().await;
    assert_eq!(
        (&s["repliesRoute"], &s["repliesDns"]),
        (&json!(false), &json!(true))
    );
    let (_, _, key, _) = t.connection().await.unwrap();
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("Filter expression")
            && page.contains(
                r#"value="match_recipient(&quot;^replies@mg\.lanebakery\.example$&quot;)""#
            )
            && page.contains(&format!("value=\"{ISS}/h/{key}\"")),
        "{page}"
    );
    assert!(!page.contains("mxa.mailgun.org"), "the records are there");

    // The owner makes one in Mailgun, their own way, after a page of other routes.
    fake.set(|s| {
        for n in 0..100 {
            s.routes.push(route(
                "other",
                &format!("match_recipient(\"{n}@x.example\")"),
                "stop()",
            ));
        }
        s.routes.push(route(
            "mine",
            &format!("match_recipient(\"{REPLIES}\")"),
            &format!("forward(\"{ISS}/h/{key}\")"),
        ));
    });
    let (status, _, page) = t.check_replies().await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.email_settings().await["repliesRoute"], true);
    assert_eq!(routes(&fake).len(), 101);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_that_cannot_ask_mailgun_says_so_and_keeps_what_was_known() {
    let (t, fake) = setup_email().await;
    fake.set(|s| s.mx_valid = true);
    t.connect_mailgun("").await;
    fake.set(|s| s.routes_read = 403);
    let (status, _, page) = t.check_replies().await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("check with Mailgun. Try again"), "{page}");
    assert_eq!(t.email_settings().await["repliesRoute"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_again_sent_twice_asks_mailgun_once() {
    let (t, fake) = setup_email().await;
    fake.set(|s| s.routes_write = 403);
    t.connect_mailgun("").await;
    fake.set(|s| s.routes_write = 200);
    let before = calls_to(&fake, "PUT /v4/domains/");
    let body = filled(
        &t.page_of_admin("/settings/email").await,
        "/settings/email/replies",
        &[],
    );
    let send = || t.submit("admin", "/settings/email/replies", &body);
    let (a, b) = tokio::join!(send(), send());
    let later = send().await;
    assert_eq!(a.0, StatusCode::SEE_OTHER, "{}", a.2);
    assert_eq!((a.0, &a.1), (b.0, &b.1));
    assert_eq!((a.0, &a.1), (later.0, &later.1));
    assert_eq!(calls_to(&fake, "PUT /v4/domains/"), before + 1);
    assert_eq!(routes(&fake).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_domain_mailgun_lists_no_incoming_records_for_is_not_ready() {
    let (t, fake) = setup_email().await;
    fake.set(|s| s.mx_none = true);
    t.connect_mailgun("").await;
    assert_eq!(t.email_settings().await["repliesDns"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_id_that_is_not_an_id_is_never_put_in_an_address() {
    let (t, fake) = setup_email().await;
    t.connect_mailgun("").await;
    fake.set(|s| s.routes[0]["id"] = json!("../domains/mg.lanebakery.example"));
    let (_, h) = t.remove_email().await;
    assert_eq!(h[header::LOCATION], "/settings/email?route=left");
    assert_eq!(calls_to(&fake, "DELETE "), 0, "{:?}", fake.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_eu_region_the_eu_records_are_shown() {
    let (t, _fake) = setup_email().await;
    let mut form = mailgun_form("");
    form.retain(|(k, _)| *k != "api_key");
    form.push(("api_key", MG_KEY_EU));
    let (status, _, page) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("mxa.eu.mailgun.org") && page.contains("mxb.eu.mailgun.org"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_email_deletes_the_route_highwest_made_and_no_other() {
    let (t, fake) = setup_email().await;
    t.connect_mailgun("").await;
    let (_, _, key, _) = t.connection().await.unwrap();
    fake.set(|s| {
        s.routes.push(route(
            "kept by hand",
            "catch_all()",
            &format!("forward(\"{ISS}/h/{key}\")"),
        ));
        s.routes.push(route(
            "HighWest replies",
            "catch_all()",
            "forward(\"https://elsewhere.example/h/x\")",
        ));
    });
    let page = t.page_of_admin("/settings/email/remove").await;
    assert!(
        page.contains("deletes the reply route it made in Mailgun"),
        "{page}"
    );
    let (_, h) = t.remove_email().await;
    assert_eq!(h[header::LOCATION], "/settings/email?saved=removed");
    assert!(t.connection().await.is_none());
    let left: Vec<String> = routes(&fake)
        .iter()
        .map(|r| r["description"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(left, ["kept by hand", "HighWest replies"]);

    // Mailgun refusing does not keep email connected; the screen says what may be left.
    t.connect_mailgun("").await;
    fake.set(|s| s.routes_write = 403);
    let (_, h) = t.remove_email().await;
    assert_eq!(h[header::LOCATION], "/settings/email?route=left");
    assert!(t.connection().await.is_none());
    let page = t.page_of_admin("/settings/email?route=left").await;
    assert!(
        page.contains("route named HighWest replies, delete it there."),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_says_where_replies_go_the_same_way() {
    let (t, fake) = setup_email().await;
    let (status, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("f00d@inbound.postmarkapp.com</span> arrive in Conversations."),
        "{page}"
    );
    assert!(page.contains("7 MB of files") && page.contains("marks it Inbound Error."));
    t.remove_email().await;
    fake.set(|s| s.setup_status = 403);
    let (status, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("set this up. Replies arrive in Conversations once"),
        "{page}"
    );
    t.remove_email().await;
    let mut form = POSTMARK_FORM.to_vec();
    form.push(("reply_to", "ada@lanebakery.example"));
    let (status, _, _) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = t.page_of_admin("/settings/email").await;
    assert!(
        page.contains("ada@lanebakery.example</span>, the reply-to address you gave."),
        "{page}"
    );
}

fn by_hand() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "wait", "for": { "days": 3 }, "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_started_by_hand_is_started_for_a_contact_once() {
    let t = setup().await;
    let wf = t.live_workflow(by_hand()).await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.named("bo@other.example", "Bo", T0).await;
    let start = format!("/workflows/{wf}/start");
    let link = format!("href=\"{start}\"");
    for (role, shown) in [("admin", true), ("member", true), ("viewer", false)] {
        let (_, _, page) = t
            .get(&format!("/workflows/{wf}"), Some(&t.person(role)))
            .await;
        assert_eq!(page.contains(&link), shown, "{role}");
    }
    let (status, _, page) = t.get(&start, Some(&t.person("viewer"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!page.contains(">Bo</option>"));
    let (status, _, _) = t
        .submit("viewer", &start, &format!("contact_id={ada}"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);

    // Search narrows the list and keeps the one already picked.
    let page = t
        .page_of_admin(&format!("{start}?contact_q=bo%40other"))
        .await;
    assert!(
        page.contains(">Bo</option>") && !page.contains(">Ada</option>"),
        "{page}"
    );
    let page = t
        .page_of_admin(&format!("{start}?contact_q=bo%40other&contact_id={ada}"))
        .await;
    assert!(
        page.contains(&format!("<option value=\"{ada}\" selected>Ada</option>")),
        "{page}"
    );

    let (status, _, page) = t.submit("member", &start, "contact_id=").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Pick a contact."), "{page}");

    let body = filled(
        &t.page_of_admin(&start).await,
        &start,
        &[("contact_id", &ada.to_string())],
    );
    t.once(&start, &body, "SELECT count(*) FROM runs").await;
    let run = t.sql_i64("SELECT id FROM runs").await;
    assert_eq!(
        t.sql_text("SELECT cause || ' ' || actor FROM events WHERE type = 'started_by_hand'")
            .await,
        "person person:admin@example.com"
    );
    let (status, _, page) = t
        .submit("member", &start, &format!("contact_id={ada}&again=1"))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("This contact is already in the workflow."),
        "{page}"
    );
    t.db.call(move |c| engine::stop_run(c, run, ADMIN, highwest::now_ms()))
        .await
        .unwrap();
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 1 WHERE id = {ada}"
    ))
    .await;
    let (status, _, page) = t
        .submit("member", &start, &format!("contact_id={ada}"))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("contact doesn") && !page.contains(">Ada</option>"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_past_the_hourly_cap_is_recorded_once_and_its_page_says_why() {
    let t = setup().await;
    let wf = t.live_workflow(by_hand()).await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let now = highwest::now_ms();
    t.sql(&format!(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {})
         SELECT 'deal_moved', {ada}, '{{}}', 'person:member@example.com', 'person', {now} FROM n",
        engine::RUNS_PER_HOUR
    ))
    .await;
    t.sql(&format!(
        "INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
         SELECT {wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {ada}, id, 'person', 'done', 'a', {now}, {now}, 'finished'
         FROM events WHERE type = 'deal_moved'"
    ))
    .await;
    let start = format!("/workflows/{wf}/start");
    let body = filled(
        &t.page_of_admin(&start).await,
        &start,
        &[("contact_id", &ada.to_string())],
    );
    t.once(
        &start,
        &body,
        "SELECT count(*) FROM runs WHERE state = 'refused'",
    )
    .await;
    let (status, to, _) = t.submit("admin", &start, &body).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = t.page_of_admin(&to).await;
    assert!(
        page.contains("Not started") && page.contains("Paused: too many runs this hour"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_is_offered_only_when_it_can_work() {
    let t = setup().await;
    let wf = t.live_workflow(by_hand()).await;
    let other = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
            "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE workflows SET state = 'off' WHERE id = {wf}"
    ))
    .await;
    for (id, why) in [
        (wf, "Turn the workflow on first."),
        (other, "This workflow does not start by hand."),
    ] {
        let page = t.page_of_admin(&format!("/workflows/{id}")).await;
        assert!(!page.contains(&format!("/workflows/{id}/start")), "{why}");
        let (status, _, page) = t
            .get(&format!("/workflows/{id}/start"), Some(&t.person("member")))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains(why) && !page.contains("<select"), "{page}");
        let (status, _, page) = t
            .submit(
                "member",
                &format!("/workflows/{id}/start"),
                &format!("contact_id={ada}"),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains(why), "{page}");
    }
}

impl T {
    /// A row sent on `channel` at exactly `at`.
    async fn sent_at(&self, contact: Option<i64>, channel: &str, at: i64) {
        let contact = contact.map_or("NULL".to_owned(), |c| c.to_string());
        self.sql(&format!(
            "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
             VALUES ({contact}, '{channel}', 'out', 'x', 'earlier', 'sent', {at}, {at})"
        ))
        .await;
    }

    /// The limit sentence for a lift at `at`, rounded up to the minute, in the business zone.
    async fn lifts(&self, said: &str, verb: &str, at: i64) -> String {
        let zone = self
            .sql_text("SELECT value FROM settings WHERE key = 'time_zone'")
            .await;
        let minute = (at + 59_999) / 60_000 * 60_000;
        format!(
            "{said}. You can {verb} again from {}.",
            highwest::time::moment_label(minute, &zone)
        )
    }

    async fn stopped(&self, contact: i64, at: i64) -> bool {
        self.db
            .call(move |c| {
                highwest::send::refusal(c, "email", Some(contact), "ada@example.com", at)
            })
            .await
            .unwrap()
            .is_some()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daily_limit_is_said_before_typing_with_when_it_lifts() {
    let (t, _fake) = mail_setup().await;
    t.texts_row().await;
    let ada = t.both_ways("ada@example.com").await;
    let contact = format!("/contacts/{ada}");
    // A page opened while there was still room.
    let open = t.page_of_admin(&contact).await;
    assert!(open.contains("Send email") && !open.contains("again from"));

    let now = highwest::now_ms() / 60_000 * 60_000;
    // Four sent: the third newest is the one that has to age out.
    for hours in [5, 3, 2, 1] {
        t.sent_at(Some(ada), "email", now - hours * 3_600_000 + 1)
            .await;
    }
    let lift = now - 3 * 3_600_000 + 1 + DAY;
    // One sentence for both ways: neither "email" nor "text" alone.
    let said = t.lifts("Already sent 3 messages today", "send", lift).await;
    let page = t.page_of_admin(&contact).await;
    assert_eq!(page.matches(&said).count(), 1, "{said}: {page}");
    for gone in ["name=\"body\" rows=\"5\"", "id=\"text-body\"", "Send email"] {
        assert!(!page.contains(gone), "{gone}: {page}");
    }
    assert!(
        page.contains("btn btn-primary\" type=\"submit\">Save note"),
        "{page}"
    );
    let thread = t.thread("member", ada).await;
    assert_eq!(thread.matches(&said).count(), 1, "{thread}");
    // The sentence is true to the minute.
    let minute = (lift + 59_999) / 60_000 * 60_000;
    assert!(t.stopped(ada, lift - 1).await && !t.stopped(ada, minute).await);

    // Words sent from the page that was open are kept.
    let (status, _, page) = t
        .email_post(
            &format!("{contact}/email"),
            "member",
            &[("subject", "Kept subject"), ("body", "Keep these words")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Not sent. Already sent 3 messages today.")
            && page.contains("Keep these words")
            && page.contains("Kept subject")
            && page.contains(&said),
        "{page}"
    );

    // The business's own daily limit lifts later here, so its time is the one given.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '2')")
        .await;
    t.sent_at(None, "email", now - 600_000).await;
    let lift = now - 3_600_000 + 1 + DAY;
    let said = t
        .lifts("Today's email limit was reached", "email", lift)
        .await;
    let said = said.replace('\'', "&#39;");
    let page = t.page_of_admin(&contact).await;
    let plain = page.replace("&#39;", "'").replace("&#x27;", "'");
    assert!(
        plain.contains(&said.replace("&#39;", "'")),
        "{said}: {page}"
    );
}

fn lead<'a>(name: &'a str, email: &'a str, message: &'a str) -> [(&'a str, &'a str); 3] {
    [("name", name), ("email", email), ("message", message)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_website_lead_shows_on_today_until_marked_done() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(2_000),
        &lead("Grace Hopper", "grace@example.com", "A cake for Friday?"),
    );
    w.arrive(&t).await;
    let grace = first_contact_id(&t).await;
    let (_, _, page) = t.get("/today", Some(&t.person("viewer"))).await;
    for needed in [
        "New form answers",
        "Grace Hopper",
        "A cake for Friday?",
        "Contact us",
        &format!("href=\"/contacts/{grace}\""),
    ] {
        assert!(page.contains(needed), "{needed}: {page}");
    }
    assert!(!page.contains("Nothing needs you") && !page.contains("value=\"done\""));
    let path = "/today/answers/1";
    assert_eq!(
        t.page_post(path, "viewer", "choice=done").await.0,
        StatusCode::FORBIDDEN
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("value=\"done\""), "{page}");
    for _ in 0..2 {
        assert_eq!(
            t.page_post(path, "member", "choice=done").await,
            (StatusCode::SEE_OTHER, "/today".into())
        );
    }
    assert_eq!(
        t.sql_text("SELECT outcome || ' ' || resolved_by FROM submissions")
            .await,
        "created person:member@example.com"
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(actor) FROM activity WHERE action = 'marked a form answer done' AND object = 'form:{form}'"
        ))
        .await,
        "person:member@example.com"
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        !page.contains("New form answers") && page.contains("Nothing needs you"),
        "{page}"
    );

    // A second answer from the same person fills the contact and shows again; not once the
    // contact is archived, and not after 30 days.
    w.form(
        &key,
        ago_ms(1_000),
        &lead("Grace Hopper", "grace@example.com", "And bread"),
    );
    w.arrive(&t).await;
    let today = || async { t.get("/today", Some(&t.person("member"))).await.2 };
    assert!(today().await.contains("And bread"));
    t.sql("UPDATE contacts SET archived_at = 1").await;
    assert!(!today().await.contains("New form answers"));
    t.sql("UPDATE contacts SET archived_at = NULL").await;
    t.sql(&format!(
        "UPDATE submissions SET received_at = {}",
        highwest::now_ms() - 31 * DAY
    ))
    .await;
    assert!(!today().await.contains("New form answers"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_answers_is_paged_and_the_held_ones_stay_one_line() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    let from = highwest::now_ms() - 10_000;
    for n in 0..62 {
        let (name, email) = (format!("Lead{n:02}"), format!("l{n}@example.com"));
        w.form(&key, from + n, &lead(&name, &email, "Hello"));
    }
    w.arrive(&t).await;
    // Done settles only an answer that reached its contact: a held one is untouched.
    let held = t
        .sql_i64("SELECT min(id) FROM submissions WHERE outcome = 'held'")
        .await;
    t.page_post(&format!("/today/answers/{held}"), "member", "choice=done")
        .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM submissions WHERE resolved_at IS NOT NULL")
            .await,
        0
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    // A few, so tasks stay in sight; the rest on request.
    assert_eq!(page.matches("value=\"done\"").count(), 5, "{page}");
    assert!(
        page.contains("New form answers</h2><span class=\"t-meta\">60<")
            && page.contains("href=\"/today?answers=0\">Show all 60</a>"),
        "{page}"
    );
    let flood = page
        .find("2 are waiting.")
        .expect("the held ones, in one line");
    assert!(flood < page.find("New form answers").unwrap());
    let (_, _, page) = t.get("/today?answers=0", Some(&t.person("member"))).await;
    assert_eq!(page.matches("value=\"done\"").count(), 25, "{page}");
    let next = page
        .split("href=\"/today?answers=")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .expect("a way to the older ones");
    assert_eq!(next, "36");
    let (_, _, page) = t.get("/today?answers=11", Some(&t.person("member"))).await;
    assert_eq!(page.matches("value=\"done\"").count(), 10, "{page}");
    assert!(!page.contains("/today?answers="));
}
