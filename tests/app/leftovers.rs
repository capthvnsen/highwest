//! What reviews and walks left open: one test for each fix, named for what a person would see.

use super::*;

// ---- Replies through Mailgun (issue 59). ------------------------------------------------

impl T {
    /// Mailgun connected with no reply-to of its own, so HighWest brings replies in.
    async fn replies_through_mailgun(&self) {
        let mut form: Vec<(&str, &str)> = MAILGUN_FORM.to_vec();
        form.retain(|(k, _)| *k != "reply_to");
        form.push(("reply_to", ""));
        let (status, _, page) = self.email_post("/settings/email", "admin", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }

    async fn mail_settings(&self) -> Value {
        serde_json::from_str(&self.connection().await.unwrap().1).unwrap()
    }

    async fn check_replies_again(&self) -> (StatusCode, String, String) {
        let page = self.page_of_admin("/settings/email").await;
        let body = once::filled(&page, "/settings/email/replies", &[]);
        self.submit("admin", "/settings/email/replies", &body).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_mailgun_never_holds_check_again_for_its_calls_added_up() {
    let (t, fake) = setup_email().await;
    t.replies_through_mailgun().await;
    // Each call is within its own limit; two of them together are not within the page's.
    fake.set(|s| s.slow = Duration::from_secs(8));
    let began = std::time::Instant::now();
    let (status, _, page) = t.check_replies_again().await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    assert!(page.contains("check with Mailgun. Try again"), "{page}");
    assert!(
        began.elapsed() < Duration::from_secs(24),
        "{:?}",
        began.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_that_stop_arriving_are_said_on_today_until_they_arrive_again() {
    let (t, fake) = setup_email().await;
    fake.set(|s| s.mx_valid = true);
    t.replies_through_mailgun().await;
    let today = async |role: &'static str| t.get("/today", Some(&t.person(role))).await.2;
    highwest::recheck_replies(&t.state).await;
    assert!(!today("admin").await.contains("Replies stopped arriving"));

    // The owner moves the domain's mail elsewhere.
    fake.set(|s| s.mx_valid = false);
    let made = fake.state.lock().unwrap().routes.len();
    highwest::recheck_replies(&t.state).await;
    assert!(
        today("admin")
            .await
            .contains("Replies stopped arriving in Conversations.")
    );
    assert!(!today("member").await.contains("Replies stopped arriving"));
    let s = t.mail_settings().await;
    assert_eq!(
        (&s["repliesDns"], &s["repliesLost"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(
        highwest::email::reply_to(&s),
        None,
        "no reply is sent where it would bounce"
    );

    // A Mailgun that can't be asked changes nothing, and the look itself makes no route.
    fake.set(|s| {
        s.routes.clear();
        s.routes_read = 500;
        s.verify_status = 500;
    });
    highwest::recheck_replies(&t.state).await;
    assert_eq!(t.mail_settings().await["repliesLost"], true);
    fake.set(|s| {
        s.routes_read = 200;
        s.verify_status = 200;
        s.mx_valid = true;
    });
    highwest::recheck_replies(&t.state).await;
    assert_eq!(
        fake.state.lock().unwrap().routes.len(),
        0,
        "made {made} before"
    );
    assert_eq!(
        t.mail_settings().await["repliesLost"],
        true,
        "the route is gone"
    );
    assert_eq!(t.check_replies_again().await.0, StatusCode::SEE_OTHER);
    assert!(!today("admin").await.contains("Replies stopped arriving"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_to_the_apps_old_address_is_not_left_in_mailgun() {
    let (t, fake) = setup_email().await;
    t.replies_through_mailgun().await;
    let (_, _, key, _) = t.connection().await.unwrap();
    // As if HighWest had been reached at another address when the route was made.
    let old = format!("https://old.example/h/{key}");
    let plant = async || {
        t.sql(&format!(
            "UPDATE connections SET settings = json_set(settings, '$.repliesHook', '{old}')"
        ))
        .await;
        let old = old.clone();
        fake.set(move |s| {
            s.routes.push(json!({ "id": "0aold", "priority": 0, "description": "HighWest replies",
                "expression": "match_recipient(\"x\")", "actions": [format!("forward(\"{old}\")")] }));
        });
    };
    let forwards = || {
        fake.state
            .lock()
            .unwrap()
            .routes
            .iter()
            .map(|r| r["actions"][0].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let ours = format!("forward(\"{ISS}/h/{key}\")");
    plant().await;
    assert_eq!(t.check_replies_again().await.0, StatusCode::SEE_OTHER);
    assert_eq!(forwards(), std::slice::from_ref(&ours));
    assert_eq!(
        t.mail_settings().await["repliesHook"],
        format!("{ISS}/h/{key}")
    );
    // Removing email takes both.
    plant().await;
    let (status, h, _) = t.email_post("/settings/email/remove", "admin", &[]).await;
    assert_eq!(
        (status, h[header::LOCATION].to_str().unwrap()),
        (StatusCode::SEE_OTHER, "/settings/email?saved=removed")
    );
    assert_eq!(forwards(), Vec::<String>::new());
}

// ---- First run (issue 53) and page scripts (issue 63). ----------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_task_form_the_signed_out_page_and_a_missing_connection_read_right() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    let page = t.page_of_admin(&format!("/contacts/{ada}")).await;
    assert!(
        page.contains("<button class=\"btn btn-sm\" type=\"submit\">Add task</button>")
            && !page.contains("Save task"),
        "{page}"
    );
    // The script is told whose page this is, so it keeps nobody else's words.
    assert!(page.contains("data-who=\"admin@example.com\""), "{page}");
    let (status, _, page) = t.get("/today", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        page.contains("href=\"/today\">Sign in</a>") && !page.contains("Back to Dashboard"),
        "{page}"
    );
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    t.sql(&format!(
        "UPDATE workflows SET draft = json_set(draft, '$.triggers[0]', json('{{\"type\":\"contact_replied\",\"channel\":\"any\"}}')) WHERE id = {id}"
    ))
    .await;
    let page = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
    assert!(
        page.contains("<a href=\"/settings/email\">Connect email or texts first.</a>"),
        "{page}"
    );
}

// ---- Workflow polish (issue 82). --------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_released_while_paused_after_a_restore_sends_nothing_by_itself() {
    let t = setup().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    // The message is the next step, or comes after another wait.
    for first in ["b", "c"] {
        let id = t
            .live_workflow(json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "z", "nodes": {
                "z": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "a", "no": "c" },
                "a": { "type": "wait", "event": { "type": "tag_added", "tag": "paid" }, "limit": { "days": 2 }, "happened": first, "next": null },
                "c": { "type": "wait", "for": { "minutes": 5 }, "next": "b" },
                "b": { "type": "send_email", "subject": "Thanks", "body": "Thanks", "next": null } } }))
            .await;
        t.db.call(move |c| engine::start_by_hand(c, id, ada, ADMIN, T0).map(|_| ()))
            .await
            .unwrap();
    }
    t.drain(T0).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, T0 + 1))
        .await
        .unwrap();
    t.tag_at(ada, "paid", ADMIN, T0 + 2).await;
    t.db.call(|c| engine::resume(c, ADMIN, T0 + 3))
        .await
        .unwrap();
    t.drain(T0 + 3).await;
    t.drain(T0 + 6 * MIN_MS).await;
    assert_eq!(t.outbox().await, ["waiting restore -", "waiting - -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_while_paused_after_a_restore_sends_nothing_by_itself() {
    let t = setup().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    let id = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "reply": { "days": 2 }, "replied": "b", "next": null },
            "b": { "type": "send_email", "subject": "Thanks", "body": "Thanks", "next": null } } }),
        )
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    for contact in [ada, bo] {
        t.db.call(move |c| engine::start_by_hand(c, id, contact, ADMIN, T0).map(|_| ()))
            .await
            .unwrap();
    }
    t.drain(T0).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, T0 + 1))
        .await
        .unwrap();
    t.db.call(move |c| engine::replied(c, ada, T0 + 2, T0 + 2))
        .await
        .unwrap();
    t.db.call(|c| engine::resume(c, ADMIN, T0 + 3))
        .await
        .unwrap();
    // A reply once it is running again is answered by itself.
    t.db.call(move |c| engine::replied(c, bo, T0 + 4, T0 + 4))
        .await
        .unwrap();
    t.drain(T0 + 4).await;
    assert_eq!(t.outbox().await, ["waiting restore -", "queued - -"]);
}

impl T {
    /// Email connected, so a message step makes its message.
    pub(crate) async fn mail_on(&self) {
        self.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    }

    /// Starts as from a copy at `at`; an admin presses Resume at `on`.
    pub(crate) async fn come_back(&self, at: i64, on: i64) {
        let marker = self.path.with_file_name(".restored-at");
        std::fs::write(&marker, "x").unwrap();
        self.db
            .call(move |c| {
                engine::pause_if_restored(c, &marker, at)?;
                engine::resume(c, ADMIN, on)
            })
            .await
            .unwrap();
    }

    /// An email from a contact, written at `at` and taken in at `now`.
    async fn wrote_at(&self, from: &'static str, at: i64, now: i64) {
        self.db
            .call(move |c| {
                let reply = highwest::inbox::Reply {
                    channel: "email",
                    from,
                    to: "hello@example.com",
                    subject: "Re: Hi",
                    body: "Yes please",
                    in_reply_to: None,
                    mail_id: None,
                    mail_refs: None,
                    automated: false,
                    auto_reply: false,
                    no_auto: false,
                    at,
                    connection_id: None,
                    provider_id: None,
                    checked: true,
                };
                highwest::inbox::receive_reply(c, &reply, now).map(drop)
            })
            .await
            .unwrap();
    }
}

/// Stopped at any point between a message being made and its step being recorded, a run makes it
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_step_cut_off_before_it_is_recorded_makes_one_message() {
    let t = setup().await;
    t.mail_on().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": "b" }, "b": { "type": "stop" } } }),
    )
    .await;
    t.contact_at("ada@example.com", ADMIN, T0).await;
    let points = [
        "AFTER INSERT ON messages",
        "BEFORE INSERT ON run_steps",
        "AFTER INSERT ON run_steps",
        "BEFORE UPDATE OF node_id ON runs",
    ];
    for (i, point) in points.iter().enumerate() {
        t.sql(&format!(
            "CREATE TEMP TRIGGER crash {point} BEGIN SELECT RAISE(ABORT, 'crash'); END;"
        ))
        .await;
        t.drain(T0 + i as i64 * MIN_MS).await;
        assert_eq!(t.outbox().await, Vec::<String>::new(), "{point}");
        t.sql("DROP TRIGGER temp.crash; UPDATE runs SET attempt = 0")
            .await;
    }
    t.drain(T0 + 10 * MIN_MS).await;
    t.drain(T0 + 20 * MIN_MS).await;
    assert_eq!(t.outbox().await, ["queued - -"]);
}

/// The provider's list brings in replies from the time a restore undid. They were answered then,
/// so whatever they start or move on, however many steps later, waits for a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_from_before_a_restore_leads_to_nothing_sent_by_itself() {
    let t = setup().await;
    t.mail_on().await;
    let send = |subject: &str| json!({ "type": "send_email", "subject": subject, "body": "Hello", "next": null });
    let waits = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "reply": { "days": 2 }, "replied": "b", "next": null },
            "b": { "type": "add_tag", "tag": "keen", "next": "c" },
            "c": { "type": "wait", "for": { "minutes": 5 }, "next": "d" },
            "d": send("Waited") } }),
        )
        .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_replied" }], "start": "a", "nodes": { "a": send("Replied") } }),
    )
    .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "keen" }], "start": "a", "nodes": { "a": send("Tagged") } }),
    )
    .await;
    let people = [
        "paused@example.com",
        "resumed@example.com",
        "new@example.com",
    ];
    for email in people {
        let contact = t.contact_at(email, ADMIN, T0).await;
        t.db.call(move |c| engine::start_by_hand(c, waits, contact, ADMIN, T0).map(drop))
            .await
            .unwrap();
    }
    t.drain(T0).await;
    let back = T0 + 60 * MIN_MS;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, back))
        .await
        .unwrap();
    t.wrote_at(people[0], back - MIN_MS, back + 1).await;
    t.db.call(move |c| engine::resume(c, ADMIN, back + 2))
        .await
        .unwrap();
    t.wrote_at(people[1], back - MIN_MS, back + 3).await;
    t.wrote_at(people[2], back + 4, back + 4).await;
    t.drain(back + 4).await;
    t.drain(back + 6 * MIN_MS).await;
    let of = |state: &str| {
        format!(
            "SELECT group_concat(to_addr || ' ' || subject, ', ' ORDER BY to_addr, subject) FROM messages WHERE state = '{state}'"
        )
    };
    assert_eq!(
        t.sql_text(&of("queued")).await,
        "new@example.com Replied, new@example.com Tagged, new@example.com Waited"
    );
    assert_eq!(
        t.sql_text(&of("waiting")).await,
        "paused@example.com Replied, paused@example.com Tagged, paused@example.com Waited, \
         resumed@example.com Replied, resumed@example.com Tagged, resumed@example.com Waited"
    );
}

/// A run that stood on a step due before the restore: what it did next in the undone time, by
/// itself or through another workflow, is not sent a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_due_before_a_restore_catches_up_without_sending_by_itself() {
    let t = setup().await;
    t.mail_on().await;
    let send = |subject: &str, next: Value| json!({ "type": "send_email", "subject": subject, "body": "Hello", "next": next });
    let wait = |minutes: i64, next: &str| json!({ "type": "wait", "for": { "minutes": minutes }, "next": next });
    t.live_workflow(
        json!({ "v": 2, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": wait(10, "b"),
            "b": { "type": "add_tag", "tag": "keen", "next": "c" },
            "c": wait(20, "d"),
            "d": send("Undone", Value::Null) } }),
    )
    .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "keen" }], "start": "a", "nodes": { "a": send("Tagged", Value::Null) } }),
    )
    .await;
    // Its message was due only after the restore, so nobody has had it.
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": wait(10, "b"), "b": wait(80, "c"), "c": send("New", Value::Null) } }),
    )
    .await;
    t.contact_at("ada@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    let back = T0 + 60 * MIN_MS;
    t.come_back(back, back + MIN_MS).await;
    let sent = "SELECT group_concat(subject || ' ' || state, ', ' ORDER BY subject) FROM messages";
    t.drain(back + MIN_MS).await;
    assert_eq!(t.sql_text(sent).await, "Tagged waiting, Undone waiting");
    // 90 minutes after it started, as if nothing had happened.
    t.drain(T0 + 90 * MIN_MS).await;
    assert_eq!(
        t.sql_text(sent).await,
        "New queued, Tagged waiting, Undone waiting"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_date_is_read_in_one_shape_weekday_first() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.sql(&format!(
        "INSERT INTO tasks (contact_id, title, due_date, created_by, created_at) VALUES ({ada}, 'Call', '2031-03-10', 'person:member@example.com', 1)"
    ))
    .await;
    assert!(
        t.page_of_admin(&format!("/contacts/{ada}"))
            .await
            .contains(">Mon 10 Mar 2031<")
    );
    let week = t.page_of_admin("/calendar?week=2031-03-10").await;
    assert!(week.contains("Week of Mon 10 Mar 2031"), "{week}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_on_a_contact_with_a_thousand_waits_is_saved_quickly() {
    let t = setup().await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.db.call(move |c| {
        for n in 0..1000 {
            let def = json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
                "a": { "type": "wait", "event": { "type": "tag_added", "tag": format!("t{n}") }, "limit": { "days": 2 }, "happened": null, "next": null } } });
            let (id, _) = engine::create(c, "Waits", &def, ADMIN, T0)?;
            engine::publish(c, id, ADMIN, T0)?;
            engine::switch(c, id, true, ADMIN, T0)?;
            engine::start_by_hand(c, id, ada, ADMIN, T0)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    t.drain(T0).await;
    let waiting = "SELECT count(*) FROM runs WHERE state = 'waiting'";
    assert_eq!(t.sql_i64(waiting).await, 1000);
    let began = std::time::Instant::now();
    t.tag_at(ada, "t7", ADMIN, T0 + 1).await;
    let took = began.elapsed();
    println!("MEASURE one event, 1000 waits: {took:?}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    t.drain(T0 + 1).await;
    assert_eq!(t.sql_i64(waiting).await, 999);
}

// ---- Today's bookings (issue 104). ------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn todays_bookings_show_on_today_earliest_first() {
    let t = setup().await;
    let id = super::calendar::team_with(&t, "sam@example.com").await;
    // The business is in UTC here, so its today starts at a whole day of milliseconds.
    let midnight = highwest::now_ms() / DAY_MS * DAY_MS;
    let contact = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let row = |kind: &str, start: i64, cancelled: &str| {
        let (type_id, contact) = match kind {
            "booking" => (id.to_string(), contact.to_string()),
            _ => ("NULL".into(), "NULL".into()),
        };
        format!(
            "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, gap_minutes,
               revision, note, source, cancelled_at, created_at, updated_at)
             VALUES ('{kind}', {type_id}, 'sam@example.com', {contact}, {start}, {start} + 1800000, 0,
               1, '', 'staff', {cancelled}, 1, 1)"
        )
    };
    const HOUR: i64 = 3_600_000;
    t.sql(&row("booking", midnight + 15 * HOUR, "NULL")).await;
    t.sql(&row("booking", midnight + 9 * HOUR, "NULL")).await;
    t.sql(&row("booking", midnight + 11 * HOUR, "1")).await;
    t.sql(&row("block", midnight + 12 * HOUR, "NULL")).await;
    t.sql(&row("booking", midnight + 33 * HOUR, "NULL")).await;
    t.sql(&row("booking", midnight - 3 * HOUR, "NULL")).await;
    for role in ["member", "viewer"] {
        let page = t.page_of("/today", role).await.1;
        let shown: Vec<&str> = page
            .match_indices("href=\"/calendar/bookings/")
            .map(|(i, m)| page[i + m.len()..].split('"').next().unwrap())
            .collect();
        assert_eq!(shown, ["2", "1"], "{page}");
        assert!(
            page.contains("9:00 AM") && !page.contains("Nothing needs you"),
            "{page}"
        );
    }
}

// ---- US dollars only (issue 20). --------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_deals_are_in_dollars_and_a_stored_one_keeps_its_own_currency() {
    const NO: &str = "Opportunities are in US dollars.";
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let stage = t.sql_i64("SELECT min(id) FROM stages").await;
    let admin = t.person("admin");
    let post = async |path: &str, body: String| {
        t.post_form(path, &admin, Some(ISS), Some("same-origin"), &body)
            .await
    };
    let add = |more: &str| format!("contact_id={ada}&title=Roof&value=12&stage_id={stage}{more}");
    assert!(
        !t.page_of("/pipeline/deals/new", "admin")
            .await
            .1
            .contains("name=\"currency\"")
    );
    let (status, _, page) = post("/pipeline/deals", add("&currency=EUR")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains(NO), "{page}");
    let (status, out) = t
        .tool(
            "add_deal",
            "member",
            json!({ "contactId": ada, "title": "Roof", "stageId": stage, "currency": "EUR" }),
        )
        .await;
    assert!(!status.is_success() && out["message"] == NO, "{out}");
    let (status, _, page) = post("/pipeline/deals", add("")).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        t.string("SELECT group_concat(currency) FROM deals").await,
        "USD"
    );

    // One from before: its sheet offers no choice, and saving it keeps its code.
    t.sql("UPDATE deals SET currency = 'EUR'").await;
    let sheet = t.page_of("/pipeline/deals/1", "admin").await.1;
    assert!(
        sheet.contains("EUR 12.00") && !sheet.contains("name=\"currency\""),
        "{sheet}"
    );
    let (status, _, page) = post(
        "/pipeline/deals/1",
        "title=Roofing&value=%E2%82%AC15&owner_email=&currency=USD".into(),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        t.string("SELECT title || ' ' || value_cents || ' ' || currency FROM deals")
            .await,
        "Roofing 1500 EUR"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_step_from_another_currency_is_never_read_as_dollars_unseen() {
    let t = setup().await;
    let stage = t.sql_i64("SELECT min(id) FROM stages").await;
    let step = json!({ "type": "create_deal", "title": "Site", "valueCents": 1200, "stageId": stage, "next": null });
    let def = json!({ "v": 2, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": step } });
    // Published before the change: it keeps making its deal as stored.
    t.live_workflow(def.clone()).await;
    t.sql(
        "DROP TRIGGER workflow_versions_immutable;
         UPDATE workflow_versions SET definition = json_set(definition, '$.nodes.a.currency', 'JPY')",
    )
        .await;
    t.contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(
        t.string("SELECT value_cents || ' ' || currency FROM deals")
            .await,
        "1200 JPY"
    );

    // A draft says so, and saving the step takes the number as read there.
    let mut old = def;
    old["nodes"]["a"]["currency"] = "JPY".into();
    let (id, problems) =
        t.db.call(move |c| highwest::engine::create(c, "Old", &old, ADMIN, T0))
            .await
            .unwrap();
    assert!(
        format!("{problems:?}").contains("Opportunities are in US dollars. Save this step."),
        "{problems:?}"
    );
    let admin = t.person("admin");
    let panel = t
        .page_of(&format!("/workflows/{id}?step=a"), "admin")
        .await
        .1;
    assert!(
        panel.contains("Typed in JPY.") && !panel.contains("name=\"currency\""),
        "{panel}"
    );
    let (status, _, said) = crate::canvas::save_step(&t, &admin, id, "a", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let draft = t
        .string(&format!("SELECT draft FROM workflows WHERE id = {id}"))
        .await;
    assert!(
        !draft.contains("currency") && draft.contains("120000"),
        "{draft}"
    );
}

// ---- One call, one change (issue 57). ---------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn taking_several_tags_off_in_one_call_tells_each_webhook_once() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.tool_ok(
        "tag_contact",
        json!({ "contactId": ada, "add": ["one", "two", "three"] }),
    )
    .await;
    for url in ["https://a.example.com/hook", "https://b.example.com/hook"] {
        t.sql(&format!(
            "INSERT INTO webhooks (url, secret_sealed, events, state, created_by, created_at, updated_at)
             VALUES ('{url}', x'00', '[\"*\"]', 'on', 'person:admin@example.com', 1, 1)"
        ))
        .await;
    }
    t.tool_ok(
        "tag_contact",
        json!({ "contactId": ada, "remove": ["one", "two", "three"] }),
    )
    .await;
    assert_eq!(
        t.string(
            "SELECT group_concat(webhook_id || ' ' || type || ' ' || (actor != ''), ', ' ORDER BY id)
             FROM webhook_deliveries"
        )
        .await,
        "1 contact.updated 1, 2 contact.updated 1"
    );
}
