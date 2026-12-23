//! Designed emails (issue #50): what goes out, what a person reads, and what a stranger's words
//! can never do.

use super::canvas::save_step;
use super::*;
use highwest::flowhook::{self, Got};

const NEWS: &str = "# Fresh this week\n\nHi {first_name}, **new loaves** are in. See [the menu]({business.menu}).\n\n- Rye\n- {field.size}\n\n![A loaf of bread](https://img.example/loaf.jpg)\n\n[Button: Book a table]({review_link})\n\nYour order: {order}. Yours: {field.site}";
const EVIL: &str =
    "\"><img src=x> [pay](https://evil.example) **b** ![x](https://evil.example/x) \u{202e}";

fn step(body: &str) -> Value {
    json!({ "type": "send_email", "layout": "designed", "preview": "Bread, {first_name}",
            "subject": "News for {first_name}", "body": body, "next": null })
}

fn one(step: Value) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": { "a": step } })
}

/// Mail connected, a look, a menu link, a review link and two custom fields.
async fn ready() -> (T, Fake) {
    let (t, fake) = mail_setup().await;
    let (status, _, page) = t
        .email_post(
            "/settings",
            "admin",
            &[
                ("time_zone", "Etc/UTC"),
                ("business_name", "Lane & Co"),
                ("review_link", "https://r.example/lane"),
                ("value.0.name", "menu"),
                ("value.0.value", "https://lane.example/menu?a=1&b=2"),
                ("email_logo", "https://img.example/logo.png"),
                ("email_colour", "#0f766e"),
                ("email_footer", "1 High Street"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-23:59')")
        .await;
    t.db.call(|c| {
        for name in ["Size", "Site"] {
            highwest::fields::create(c, name, "text", "", ADMIN, T0)?.unwrap();
        }
        Ok(())
    })
    .await
    .unwrap();
    (t, fake)
}

fn count(html: &str, what: &str) -> usize {
    html.matches(what).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_strangers_words_are_only_words_and_the_owners_links_work() {
    let (t, fake) = ready().await;
    let def = json!({ "v": 2, "triggers": [{ "type": "webhook", "email": "/email", "name": "/name",
        "save": [{ "name": "order", "path": "/order" }, { "name": "review_link", "path": "/order" }] }], "start": "a", "nodes": { "a": step(NEWS) } });
    let id = t.live_workflow(def).await;
    let key = t
        .sql_text(&format!(
            "SELECT key FROM workflow_hooks WHERE workflow_id = {id}"
        ))
        .await;
    let now = highwest::now_ms() + 1_000;
    let mut pages = Vec::new();
    for (email, name, order) in [
        ("ada@example.com", "Ada", "Z9"),
        (
            "bea@example.com",
            "**Bea**<b>",
            "[x] <i>*y*</i> {review_link}",
        ),
        ("cy@example.com", EVIL, EVIL),
    ] {
        let (key, body) = (
            key.clone(),
            json!({ "email": email, "name": name, "order": order }),
        );
        let got = t
            .db
            .call(move |c| flowhook::receive(c, &key, body.to_string().as_bytes(), &body, 0, now))
            .await
            .unwrap();
        assert!(matches!(got, Got::Taken));
        // What a form may have written, and what a person did.
        t.sql(
            "INSERT INTO contact_fields (contact_id, field_id, value, trusted)
               SELECT max(id), 1, '# Big [b](https://evil.example)', 0 FROM contacts;
             INSERT INTO contact_fields (contact_id, field_id, value, trusted)
               SELECT max(id), 2, 'https://ada.example/me', 1 FROM contacts",
        )
        .await;
        t.drain(now).await;
        assert_eq!(t.pass(now).await, 1);
        pages.push(fake.sends().last().unwrap()["msg"].clone());
    }
    let html = |i: usize| pages[i]["html"].as_str().unwrap();
    let (first, unsubscribe) = (html(0), pages[0]["h:List-Unsubscribe"].as_str().unwrap());
    for part in [
        "Hi Ada, <strong>new loaves</strong>",
        "href=\"https://lane.example/menu?a=1&amp;b=2\"",
        "href=\"https://r.example/lane\"",
        "href=\"https://ada.example/me\"",
        "src=\"https://img.example/logo.png\" alt=\"Lane &amp; Co\"",
        ">Bread, Ada</div>",
        "#0f766e",
        "1 High Street",
        &format!("href=\"{}\"", unsubscribe.trim_matches(['<', '>'])),
    ] {
        assert!(first.contains(part), "{part}\n{first}");
    }
    let text = pages[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Fresh this week\n\nHi Ada, new loaves are in. See the menu (https://lane.example/menu?a=1&b=2).\n\n- Rye\n\n(Image: A loaf of bread)\n\nBook a table: https://r.example/lane\n\nYour order: Z9. Yours: https://ada.example/me\n\n--\n1 High Street\nUnsubscribe: "),
        "{text}"
    );
    assert_eq!(pages[0]["o:tracking"], "no");
    for (i, page) in pages.iter().enumerate().skip(1) {
        for tag in [
            "<a ", "<img", "<h1", "<table", "<strong>", "<em>", "<li", "<",
        ] {
            assert_eq!(count(html(i), tag), count(first, tag), "{tag}\n{}", html(i));
        }
        assert!(!html(i).contains("evil.example"), "{}", html(i));
        assert!(!page["text"].as_str().unwrap().contains("evil.example"));
    }
    assert!(html(1).contains("Hi **Bea**&lt;b&gt;,"), "{}", html(1));
    assert!(
        html(1).contains("[x] &lt;i&gt;*y*&lt;/i&gt; review_link"),
        "{}",
        html(1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_designed_email_reads_as_words_and_goes_as_it_was_seen() {
    let (t, fake) = ready().await;
    let body = "# Hello\n**Hi** {first_name}\n[Button: Our menu]({business.menu})";
    t.live_workflow(one(step(body))).await;
    let now = highwest::now_ms();
    let words = "Hello\n\nHi Ada\n\nOur menu: https://lane.example/menu?a=1&b=2";
    let mut ids = Vec::new();
    for n in 0..3 {
        let ada = t.named(&format!("ada{n}@example.com"), "Ada", now).await;
        t.tag_at(ada, "go", "agent:a1:member@example.com", now)
            .await;
        t.drain(now).await;
        ids.push(t.sql_i64("SELECT max(id) FROM messages").await);
        assert_eq!(
            t.sql_text("SELECT body FROM messages ORDER BY id DESC LIMIT 1")
                .await,
            words
        );
        for path in ["/today".to_owned(), format!("/contacts/{ada}")] {
            let page = t.page_of_admin(&path).await;
            assert!(page.contains("Our menu: https://lane.example"), "{path}");
            assert!(
                !page.contains("[Button") && !page.contains("**Hi"),
                "{path}"
            );
        }
    }
    // The look is as it was when the person read it.
    t.sql("UPDATE settings SET value = 'Later St' WHERE key = 'email_footer'")
        .await;
    let edit = t.page_of_admin(&format!("/messages/{}", ids[0])).await;
    assert!(edit.contains("it goes as plain text"), "{edit}");
    // Sent as it is, with another subject, and with other words. A browser sends CRLF.
    let crlf = words.replace('\n', "\r\n");
    for (id, subject, typed) in [
        (ids[0], None, None),
        (ids[1], Some("Mine"), Some(crlf.as_str())),
        (ids[2], Some("Mine"), Some("My own words")),
    ] {
        let seen = t.seen(id).await;
        let mut form = vec![("seen", seen.as_str())];
        form.extend(subject.map(|s| ("subject", s)));
        form.extend(typed.map(|b| ("body", b)));
        let (status, _, page) = t
            .email_post(&format!("/messages/{id}/send"), "admin", &form)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    while t.pass(highwest::now_ms() + 1_000).await > 0 {}
    let sends = fake.sends();
    let msg = |i: usize| &sends[i]["msg"];
    for (i, subject) in [(0, "News for Ada"), (1, "Mine")] {
        assert_eq!(msg(i)["subject"], subject);
        let html = msg(i)["html"].as_str().unwrap();
        assert!(html.contains("<strong>Hi</strong> Ada") && html.contains("1 High Street"));
        assert!(msg(i)["text"].as_str().unwrap().starts_with(words));
    }
    assert!(msg(2)["html"].is_null());
    assert!(
        msg(2)["text"]
            .as_str()
            .unwrap()
            .starts_with("My own words\n\n--\nUnsubscribe: ")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_email_goes_as_it_always_did() {
    let (t, fake) = ready().await;
    let now = highwest::now_ms();
    let typed = "# Hi {first_name}\n**bold** [a](https://x.example)\n- one";
    for (n, layout) in [json!(null), json!("plain")].into_iter().enumerate() {
        let tag = format!("go{n}");
        let mut def = mailer(&tag, "Hi", typed);
        if !layout.is_null() {
            def["nodes"]["a"]["layout"] = layout;
        }
        t.live_workflow(def).await;
        let ada = t.named(&format!("ada{n}@example.com"), "Ada", now).await;
        t.tag_at(ada, &tag, ADMIN, now).await;
        t.drain(now).await;
        assert_eq!(t.pass(now).await, 1);
        let msg = fake.sends().last().unwrap()["msg"].clone();
        assert!(msg["html"].is_null(), "{msg}");
        let url = msg["h:List-Unsubscribe"].as_str().unwrap();
        assert_eq!(
            msg["text"],
            format!(
                "# Hi Ada\n**bold** [a](https://x.example)\n- one\n\n--\nUnsubscribe: {}",
                url.trim_matches(['<', '>'])
            )
        );
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE design IS NOT NULL")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_with_a_bad_address_says_so() {
    let (t, _fake) = ready().await;
    let problem = async |step: Value| -> String {
        let def = one(step);
        t.db.call(move |c| highwest::engine::validate(c, &def))
            .await
            .unwrap()
            .first()
            .map_or(String::new(), |p| p.1.to_owned())
    };
    assert_eq!(problem(step("[a]({business.menu})")).await, "");
    for (body, want) in [
        ("[a](http://x.example)", "starts with https://"),
        ("[a]({field.site})", "can only go to"),
        ("[a](https://x.example?q={first_name})", "can only go to"),
        ("![a]({business.menu})", "Give each image"),
        // Which kind of value it is, not a list of every one there is.
        ("[a]({business.gone})", "isn't saved in Settings yet."),
        (&"[Button: a](https://a.example)\n".repeat(300), "too big"),
    ] {
        let said = problem(step(body)).await;
        assert!(said.contains(want), "{body:.40}: {said}");
    }
    let mut odd = step("x");
    odd["layout"] = "fancy".into();
    assert_eq!(problem(odd).await, "Pick plain or designed.");
    let mut long = step("x");
    long["preview"] = "x".repeat(201).into();
    assert!(problem(long).await.contains("200 characters"));
    // Changed since it was published: the step is skipped, with why.
    let id = t.live_workflow(one(step("[a]({business.menu})"))).await;
    t.sql(
        "UPDATE settings SET value = '[[\"menu\",\"see the wall\"]]' WHERE key = 'business_values'",
    )
    .await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT s.state || ': ' || s.result FROM run_steps s JOIN runs r ON r.id = s.run_id WHERE r.workflow_id = {id}"
        ))
        .await,
        "skipped: A link's address doesn't start with https://"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_offers_the_look_and_shows_the_real_email_shut_in() {
    let (t, fake) = ready().await;
    let admin = t.person("admin");
    let plain = json!({ "type": "send_email", "subject": "Hi {first_name}", "body": "# Hello {first_name}", "next": null });
    let id = t.live_workflow(one(plain.clone())).await;
    let draft = async || -> Value {
        let sql = format!("SELECT draft FROM workflows WHERE id = {id}");
        serde_json::from_str::<Value>(&t.sql_text(&sql).await).unwrap()["nodes"]["a"].clone()
    };
    let (panel, look) = (
        format!("/workflows/{id}?step=a"),
        format!("/workflows/{id}/email/a"),
    );
    // Plain, saved untouched, stays as it was written, and has nothing to look at.
    save_step(&t, &admin, id, "a", &[]).await;
    assert_eq!(draft().await, plain);
    assert!(!t.page_of_admin(&panel).await.contains("name=\"preview\""));
    assert_eq!(t.get(&look, Some(&admin)).await.0, StatusCode::NOT_FOUND);
    save_step(&t, &admin, id, "a", &[("layout", "designed")]).await;
    let page = t.page_of_admin(&panel).await;
    assert!(
        page.contains("name=\"preview\"") && page.contains(&look),
        "{page}"
    );
    save_step(&t, &admin, id, "a", &[("preview", "Bread & more")]).await;
    let mut want = plain.clone();
    want["layout"] = "designed".into();
    want["preview"] = "Bread & more".into();
    assert_eq!(draft().await, want);

    let page = t.page_of_admin(&look).await;
    assert!(
        page.contains("Hi Sam") && page.contains(" sandbox=\"\"") && page.contains("/frame\""),
        "{page}"
    );
    let frame = format!("{look}/frame");
    let (status, headers, html) = t.get(&frame, Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(
        csp.starts_with("default-src 'none'; img-src https:;") && csp.ends_with("; sandbox"),
        "{csp}"
    );
    assert!(html.contains("Hello Sam</h1>") && html.contains("Bread &amp; more"));
    for path in [&look, &frame] {
        assert_eq!(
            t.get(path, Some(&t.person("member"))).await.0,
            StatusCode::OK
        );
        assert_eq!(
            t.get(path, Some(&t.person("viewer"))).await.0,
            StatusCode::FORBIDDEN
        );
    }
    let test = t
        .page_of_admin(&format!("/workflows/{id}?panel=test&contact=sample"))
        .await;
    assert!(test.contains("Hello Sam") && test.contains(&look), "{test}");
    let publish = t.page_of_admin(&format!("/workflows/{id}/publish")).await;
    assert!(
        publish.contains("Look changed from plain to designed"),
        "{publish}"
    );
    // Back to plain is the step as it began.
    save_step(&t, &admin, id, "a", &[("layout", "plain")]).await;
    assert_eq!(draft().await, plain);
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_refuse_a_look_that_cant_be_used() {
    let (t, _fake) = ready().await;
    for (key, value, said) in [
        ("email_logo", "http://img.example/a.png", "Logo address"),
        ("email_logo", "https://img.example/\"a", "Logo address"),
        ("email_colour", "red;}", "Colour"),
        ("email_footer", &"x".repeat(201), "Postal address"),
    ] {
        let (status, _, page) = t
            .email_post(
                "/settings",
                "admin",
                &[("time_zone", "Etc/UTC"), (key, value)],
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{key}");
        assert!(page.contains(said), "{page}");
    }
    // A form without the boxes leaves the look alone.
    t.email_post("/settings", "admin", &[("time_zone", "Etc/UTC")])
        .await;
    let kept = "SELECT group_concat(value, ' ' ORDER BY key) FROM settings WHERE key LIKE 'email\\_%' ESCAPE '\\' AND key IN ('email_logo', 'email_colour', 'email_footer')";
    assert_eq!(
        t.sql_text(kept).await,
        "#0f766e 1 High Street https://img.example/logo.png"
    );
}
