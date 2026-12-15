//! Conversations reading side: personal unread, shared needs-reply, paging, escaping and POST safety.

use super::*;
use rusqlite::OptionalExtension;

fn enc_form(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn contact(
    t: &T,
    first: &str,
    last: &str,
    email: Option<&str>,
    phone: Option<&str>,
    company: &str,
) -> i64 {
    let first = first.to_owned();
    let last = last.to_owned();
    let email = email.map(str::to_owned);
    let phone = phone.map(str::to_owned);
    let company = company.to_owned();
    t.db.call(move |c| {
        c.execute(
            "INSERT INTO contacts (first_name, last_name, email, phone, company, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'manual', 1, 1)",
            params![first, last, email, phone, company],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn message(
    t: &T,
    contact: Option<i64>,
    channel: &str,
    direction: &str,
    state: &str,
    body: &str,
    created: i64,
    sent: Option<i64>,
) -> i64 {
    let channel = channel.to_owned();
    let direction = direction.to_owned();
    let state = state.to_owned();
    let body = body.to_owned();
    t.db.call(move |c| {
        let inbound = direction == "in";
        c.execute(
            "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, subject, body, state, author, created_at, sent_at, sender_checked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                contact,
                channel,
                direction,
                inbound.then_some("ada@example.com"),
                (!inbound).then_some("ada@example.com"),
                if channel == "email" { Some("Subject") } else { None },
                body,
                state,
                if inbound { "provider" } else { "person:member@example.com" },
                created,
                sent,
                1
            ],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
    .unwrap()
}

async fn set_message(t: &T, id: i64, sql_values: &str) {
    let sql = format!("UPDATE messages SET {sql_values} WHERE id = {id}");
    t.sql(&sql).await;
}

async fn activity_row(t: &T, contact: i64) -> Option<(i64, i64)> {
    t.db.call(move |c| {
        c.query_row(
            "SELECT activity_at, message_id FROM conversation_activity WHERE contact_id = ?1",
            [contact],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
    })
    .await
    .unwrap()
}

fn rows_in(body: &str) -> usize {
    body.matches("class=\"row conv-row\"").count()
}

pub(super) fn href_before<'a>(body: &'a str, text: &str) -> &'a str {
    let at = body
        .find(text)
        .unwrap_or_else(|| panic!("missing {text}: {body}"));
    let before = &body[..at];
    let start = before.rfind("href=\"").unwrap() + 6;
    let end = before[start..].find('"').unwrap() + start;
    &before[start..end]
}

async fn post_ok(
    t: &T,
    role: &str,
    path: &str,
    form: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    t.post_form(path, &t.person(role), Some(ISS), Some("same-origin"), form)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_markers_are_personal_and_delete_with_the_contact() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let one = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let two = message(&t, Some(ada), "email", "in", "received", "two", 200, None).await;
    t.db.call(move |c| {
        db::mark_conversation_read(c, ada, "member@example.com", one, 300)?;
        db::mark_conversation_read(c, ada, "admin@example.com", two, 300)?;
        let member: i64 = c.query_row(
            "SELECT last_read_message_id FROM conversation_reads WHERE contact_id = ?1 AND user_email = 'member@example.com'",
            [ada], |r| r.get(0),
        )?;
        let admin: i64 = c.query_row(
            "SELECT last_read_message_id FROM conversation_reads WHERE contact_id = ?1 AND user_email = 'admin@example.com'",
            [ada], |r| r.get(0),
        )?;
        assert_eq!((member, admin), (one, two));
        // Read markers never move backward.
        db::mark_conversation_read(c, ada, "admin@example.com", one, 400)?;
        let admin_after: i64 = c.query_row(
            "SELECT last_read_message_id FROM conversation_reads WHERE contact_id = ?1 AND user_email = 'admin@example.com'",
            [ada], |r| r.get(0),
        )?;
        assert_eq!(admin_after, two);
        c.execute("DELETE FROM contacts WHERE id = ?1", [ada])?;
        let markers: i64 = c.query_row("SELECT count(*) FROM conversation_reads", [], |r| r.get(0))?;
        let messages: i64 = c.query_row("SELECT count(*) FROM messages WHERE contact_id = ?1", [ada], |r| r.get(0))?;
        assert_eq!((markers, messages), (0, 0));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversations_order_by_sent_or_written_and_hide_archived_unknown_and_discarded() {
    let t = setup().await;
    let ada = contact(
        &t,
        "Alice",
        "Customer",
        Some("ada@example.com"),
        None,
        "Bakery",
    )
    .await;
    let bo = contact(&t, "Bo", "Smith", Some("bo@example.com"), None, "Studio").await;
    let cy = contact(&t, "Cy", "Jones", Some("cy@example.com"), None, "Hidden").await;
    let zed = contact(
        &t,
        "Zed",
        "Zero",
        Some("zed@example.com"),
        None,
        "Discarded",
    )
    .await;
    message(
        &t,
        Some(ada),
        "text",
        "in",
        "received",
        "Ada newest written",
        1_000,
        None,
    )
    .await;
    message(
        &t,
        Some(bo),
        "email",
        "out",
        "sent",
        "Bo old write sent later",
        500,
        Some(1_200),
    )
    .await;
    message(
        &t,
        Some(cy),
        "email",
        "in",
        "received",
        "archived",
        2_000,
        None,
    )
    .await;
    message(
        &t,
        None,
        "email",
        "in",
        "received",
        "unknown sender",
        3_000,
        None,
    )
    .await;
    message(
        &t,
        Some(zed),
        "email",
        "out",
        "discarded",
        "discarded",
        4_000,
        None,
    )
    .await;
    t.db.call(move |c| {
        c.execute("UPDATE contacts SET archived_at = 1 WHERE id = ?1", [cy])
            .map(|_| ())
    })
    .await
    .unwrap();
    let (status, _, page) = t.get("/conversations", Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(rows_in(&page), 2, "{page}");
    assert!(
        page.find("Bo Smith").unwrap() < page.find("Alice Customer").unwrap(),
        "{page}"
    );
    for absent in ["Cy Jones", "unknown sender", "Zed Zero"] {
        assert!(!page.contains(absent), "{absent} appeared: {page}");
    }
    let (status, h, _) = t
        .get(&format!("/conversations/{cy}"), Some(&t.person("member")))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], format!("/contacts/{cy}").as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_ties_use_the_highest_message_id() {
    let t = setup().await;
    let low = contact(&t, "Tie", "Low", Some("tie-low@example.com"), None, "").await;
    let high = contact(&t, "Tie", "High", Some("tie-high@example.com"), None, "").await;
    let same = contact(&t, "Tie", "Same", Some("tie-same@example.com"), None, "").await;
    message(
        &t,
        Some(low),
        "email",
        "in",
        "received",
        "tie low",
        5_000,
        None,
    )
    .await;
    message(
        &t,
        Some(high),
        "email",
        "in",
        "received",
        "tie high",
        5_000,
        None,
    )
    .await;
    message(
        &t,
        Some(same),
        "email",
        "in",
        "received",
        "same contact older id",
        4_000,
        None,
    )
    .await;
    message(
        &t,
        Some(same),
        "email",
        "in",
        "received",
        "same contact newer id",
        4_000,
        None,
    )
    .await;
    let (_, _, page) = t.get("/conversations", Some(&t.person("member"))).await;
    assert!(
        page.find("Tie High").unwrap() < page.find("Tie Low").unwrap(),
        "{page}"
    );
    assert!(page.contains("same contact newer id"), "{page}");
    assert!(!page.contains("same contact older id"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_activity_tracks_late_updates_discards_moves_and_deletes() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let bo = contact(&t, "Bo", "Smith", Some("bo@example.com"), None, "Studio").await;
    let first = message(&t, Some(ada), "email", "in", "received", "first", 100, None).await;
    let older = message(&t, Some(ada), "email", "in", "received", "older", 90, None).await;
    assert_eq!(activity_row(&t, ada).await, Some((100, first)));
    set_message(&t, older, "sent_at = 110").await;
    assert_eq!(activity_row(&t, ada).await, Some((110, older)));
    set_message(&t, older, "state = 'discarded'").await;
    assert_eq!(activity_row(&t, ada).await, Some((100, first)));
    set_message(&t, first, &format!("contact_id = {bo}")).await;
    assert_eq!(activity_row(&t, ada).await, None);
    assert_eq!(activity_row(&t, bo).await, Some((100, first)));
    t.sql(&format!("DELETE FROM messages WHERE id = {first}"))
        .await;
    assert_eq!(activity_row(&t, bo).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_unread_and_needs_reply_are_correct_for_each_role() {
    let t = setup().await;
    let fresh = contact(&t, "Fresh", "Reply", Some("fresh@example.com"), None, "A").await;
    let handled = contact(
        &t,
        "Handled",
        "Reply",
        Some("handled@example.com"),
        None,
        "B",
    )
    .await;
    let asked = contact(&t, "Asked", "Stop", None, Some("+14155550111"), "C").await;
    let outbound = contact(&t, "Only", "Outbound", Some("out@example.com"), None, "D").await;
    let fresh_id = message(
        &t,
        Some(fresh),
        "email",
        "in",
        "received",
        "fresh",
        100,
        None,
    )
    .await;
    let handled_id = message(
        &t,
        Some(handled),
        "email",
        "in",
        "received",
        "handled",
        110,
        None,
    )
    .await;
    let asked_id = message(
        &t,
        Some(asked),
        "text",
        "in",
        "received",
        "please stop?",
        120,
        None,
    )
    .await;
    message(
        &t,
        Some(outbound),
        "email",
        "out",
        "sent",
        "out",
        130,
        Some(130),
    )
    .await;
    t.db.call(move |c| {
        c.execute(
            "UPDATE messages SET handled_at = 200 WHERE id = ?1",
            [handled_id],
        )?;
        c.execute(
            "UPDATE messages SET flag = 'asked_stop' WHERE id = ?1",
            [asked_id],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let member = t.person("member");
    let (_, _, all) = t.get("/conversations", Some(&member)).await;
    assert_eq!(rows_in(&all), 4, "{all}");
    let (_, _, unread) = t.get("/conversations?filter=unread", Some(&member)).await;
    assert_eq!(rows_in(&unread), 3, "{unread}");
    assert!(
        unread.contains("Fresh Reply")
            && unread.contains("Handled Reply")
            && unread.contains("Asked Stop")
    );
    let (_, _, needs) = t.get("/conversations?filter=needs", Some(&member)).await;
    assert_eq!(rows_in(&needs), 1, "{needs}");
    assert!(
        needs.contains("Fresh Reply")
            && !needs.contains("Handled Reply")
            && !needs.contains("Asked Stop")
    );

    // An unresolved asked-stop is outside the partial-index predicate; deciding it makes it need reply.
    t.db.call(move |c| {
        c.execute(
            "UPDATE messages SET flag_done_at = 300 WHERE id = ?1",
            [asked_id],
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    let (_, _, needs) = t.get("/conversations?filter=needs", Some(&member)).await;
    assert!(needs.contains("Asked Stop"), "{needs}");

    // Viewers have no personal Unread filter and no unread badges.
    let viewer = t.person("viewer");
    let (_, _, viewer_unread) = t.get("/conversations?filter=unread", Some(&viewer)).await;
    assert_eq!(rows_in(&viewer_unread), 4, "{viewer_unread}");
    assert!(!viewer_unread.contains("badge-accent"), "{viewer_unread}");
    // Reading settles only the member's own unread state.
    post_ok(
        &t,
        "member",
        &format!("/conversations/{fresh}/read"),
        &format!("through={fresh_id}"),
    )
    .await;
    let (_, _, member_unread) = t.get("/conversations?filter=unread", Some(&member)).await;
    assert!(!member_unread.contains("Fresh Reply"), "{member_unread}");
    let (_, _, admin_unread) = t
        .get("/conversations?filter=unread", Some(&t.person("admin")))
        .await;
    assert!(admin_unread.contains("Fresh Reply"), "{admin_unread}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_matches_name_email_phone_and_company_but_not_message_bodies() {
    let t = setup().await;
    let ada = contact(
        &t,
        "Zebra",
        "Person",
        Some("zebra-mail@example.com"),
        Some("+14155550999"),
        "Stripe Co",
    )
    .await;
    let other = contact(
        &t,
        "Other",
        "Person",
        Some("other@example.com"),
        None,
        "Other Co",
    )
    .await;
    message(
        &t,
        Some(ada),
        "email",
        "in",
        "received",
        "aardvark body only",
        100,
        None,
    )
    .await;
    message(
        &t,
        Some(other),
        "email",
        "in",
        "received",
        "zebra body only",
        110,
        None,
    )
    .await;
    let member = t.person("member");
    for q in ["Zebra", "zebra-mail", "4155550999", "Stripe"] {
        let (status, _, page) = t
            .get(&format!("/conversations?q={}", enc_form(q)), Some(&member))
            .await;
        assert_eq!(status, StatusCode::OK, "{q}: {page}");
        assert!(page.contains("Zebra Person"), "{q}: {page}");
        assert!(!page.contains("Other Person"), "{q}: {page}");
    }
    let (_, _, body_search) = t.get("/conversations?q=aardvark", Some(&member)).await;
    assert!(
        !body_search.contains("Zebra Person"),
        "message bodies must not be searched"
    );
    let (_, _, body_search) = t.get("/conversations?q=zebra%20body", Some(&member)).await;
    assert!(
        !body_search.contains("Other Person"),
        "message bodies must not be searched"
    );
    for q in ["%", "_", "*", "\" OR 1=1 --", "héllo"] {
        let (status, _, _) = t
            .get(&format!("/conversations?q={}", enc_form(q)), Some(&member))
            .await;
        assert_eq!(status, StatusCode::OK, "{q}");
    }
    let long = "x".repeat(500);
    let (status, _, page) = t
        .get(&format!("/conversations?q={long}"), Some(&member))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("maxlength=\"100\""), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fifty_first_conversation_is_on_the_next_keyset_page() {
    let t = setup().await;
    t.db.call(|c| {
        let tx = c.unchecked_transaction()?;
        for i in 0..51 {
            tx.execute(
                "INSERT INTO contacts (first_name, last_name, email, source, created_at, updated_at)
                 VALUES (?1, 'Person', ?2, 'manual', 1, 1)",
                params![format!("Person {i:03}"), format!("person{i}@example.com")],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, author, created_at, sender_checked)
                 VALUES (?1, 'email', 'in', ?2, 'hello', 'received', 'provider', ?3, 1)",
                params![id, format!("person{i}@example.com"), 1_000 + i],
            )?;
        }
        tx.commit()
    }).await.unwrap();
    let member = t.person("member");
    let (_, _, first) = t.get("/conversations", Some(&member)).await;
    assert_eq!(rows_in(&first), 50, "{first}");
    assert!(first.contains("More conversations"), "{first}");
    assert!(
        first.contains("Person 050") && !first.contains("Person 000"),
        "{first}"
    );
    let next = href_before(&first, "More conversations").replace("&amp;", "&");
    let (_, _, second) = t.get(&next, Some(&member)).await;
    assert_eq!(rows_in(&second), 1, "{second}");
    assert!(second.contains("Person 000"), "{second}");
    assert!(!second.contains("More conversations"), "{second}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn email_and_text_interleave_in_stable_order_with_actor_state_and_new_words() {
    let t = setup().await;
    let ada = contact(
        &t,
        "Ada",
        "Lane",
        Some("ada@example.com"),
        Some("+14155550123"),
        "Bakery",
    )
    .await;
    let one = message(
        &t,
        Some(ada),
        "text",
        "in",
        "received",
        "first-text",
        100,
        None,
    )
    .await;
    let two = message(
        &t,
        Some(ada),
        "email",
        "out",
        "sent",
        "second-email",
        150,
        Some(300),
    )
    .await;
    let three = message(
        &t,
        Some(ada),
        "text",
        "in",
        "received",
        "third-text",
        300,
        None,
    )
    .await;
    let four = message(
        &t,
        Some(ada),
        "text",
        "out",
        "queued",
        "fourth-queued",
        350,
        None,
    )
    .await;
    t.db.call(move |c| {
        c.execute(
            "UPDATE messages SET author = 'workflow:1' WHERE id = ?1",
            [four],
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    let (status, _, page) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("member")))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let thread_at = page.find("class=\"conv-thread\"").unwrap();
    let thread = &page[thread_at..];
    let positions = ["first-text", "second-email", "third-text", "fourth-queued"].map(|needle| {
        thread
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle}: {thread}"))
    });
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "{positions:?}: {thread}"
    );
    assert!(page.contains("Ada by text,"), "{page}");
    assert!(page.contains("You emailed, sent"), "{page}");
    assert!(
        page.contains("A workflow texted, waiting to send"),
        "{page}"
    );
    assert!(page.contains(">New<"), "{page}");
    // Opening it was reading it: no button for that, and the next visit marks nothing new.
    assert!(
        !page.contains("Mark read") && page.contains("Done"),
        "{page}"
    );
    let (_, _, again) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("member")))
        .await;
    assert!(!again.contains(">New<"), "{again}");
    let (_, _, viewer) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("viewer")))
        .await;
    assert!(!viewer.contains(">New<"), "{viewer}");
    assert!(
        !viewer.contains("Mark read") && !viewer.contains("Done"),
        "{viewer}"
    );
    assert!(one < two && two < three);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_mail_is_inert_bounded_and_the_whole_message_is_separate() {
    let t = setup().await;
    let ada = contact(
        &t,
        "www.evil.example",
        "",
        Some("ada@example.com"),
        None,
        "Bakery",
    )
    .await;
    let hostile = format!(
        "<script>alert('x')</script>\"quoted\"\u{202e} https://evil.example/login\n{}{}{}",
        "A".repeat(550),
        "TAIL-MARKER",
        "B".repeat(1_000_000)
    );
    t.db.call(move |c| {
        highwest::inbox::receive_reply(
            c,
            &highwest::inbox::Reply {
                channel: "email",
                from: "ada@example.com",
                to: "us@example.com",
                subject: "<img src=x onerror=alert(1)>",
                body: &hostile,
                in_reply_to: None,
                mail_id: None,
                mail_refs: None,
                automated: false,
                auto_reply: false,
                no_auto: false,
                at: 100,
                connection_id: None,
                provider_id: Some("raw-provider-payload-token"),
                checked: false,
            },
            100,
        )?;
        let len: i64 = c.query_row("SELECT length(body) FROM messages", [], |r| r.get(0))?;
        assert_eq!(len, 60_000);
        Ok(())
    })
    .await
    .unwrap();
    let (status, _, page) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("member")))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("&lt;script&gt;alert"), "{page}");
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(
        !page.contains('\u{202e}'),
        "direction mark survived: {page}"
    );
    assert!(!page.contains("href=\"https://evil.example"), "{page}");
    assert!(page.contains("Sender not confirmed"), "{page}");
    assert!(!page.contains("TAIL-MARKER"), "{page}");
    assert!(page.contains("Whole message"), "{page}");
    assert!(
        page.len() < 100_000,
        "thread page is unbounded: {}",
        page.len()
    );
    assert!(!page.contains("raw-provider-payload-token"), "{page}");
    let id = t.sql_i64("SELECT id FROM messages").await;
    let (status, _, whole) = t
        .get(
            &format!("/conversations/{ada}/messages/{id}"),
            Some(&t.person("member")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{whole}");
    assert!(whole.contains("TAIL-MARKER"), "{whole}");
    assert!(
        whole.len() < 100_000,
        "whole page is unbounded: {}",
        whole.len()
    );
    assert!(
        whole.contains("&lt;img src=x onerror=alert(1)&gt;"),
        "{whole}"
    );
    // A different contact or a discarded message has no whole-message page.
    let other = contact(&t, "Other", "Person", Some("other@example.com"), None, "").await;
    assert_eq!(
        t.get(
            &format!("/conversations/{other}/messages/{id}"),
            Some(&t.person("member"))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    set_message(&t, id, "state = 'discarded'").await;
    assert_eq!(
        t.get(
            &format!("/conversations/{ada}/messages/{id}"),
            Some(&t.person("member"))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_hundred_messages_make_four_keyset_pages_of_fifty() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    t.db.call(move |c| {
        let tx = c.unchecked_transaction()?;
        for i in 0..200 {
            let inbound = i % 2 == 0;
            tx.execute(
                "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, body, state, author, created_at, sender_checked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'received', 'provider', ?7, 1)",
                params![
                    ada,
                    if i % 3 == 0 { "text" } else { "email" },
                    if inbound { "in" } else { "out" },
                    inbound.then_some("ada@example.com"),
                    (!inbound).then_some("ada@example.com"),
                    format!("message-{i:03}"),
                    1_000 + i
                ],
            )?;
        }
        tx.commit()
    }).await.unwrap();
    let member = t.person("member");
    let mut path = format!("/conversations/{ada}");
    let mut pages = Vec::new();
    for _ in 0..4 {
        let (status, _, page) = t.get(&path, Some(&member)).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page.matches("conv-message").count(), 50, "{page}");
        pages.push(page.clone());
        if let Some(at) = page.find("Earlier") {
            let href = href_before(&page[..at + 7], "Earlier").replace("&amp;", "&");
            path = href;
        } else {
            break;
        }
    }
    assert_eq!(pages.len(), 4, "expected four pages");
    assert!(pages[0].contains("message-199") && pages[0].contains("message-150"));
    assert!(pages[3].contains("message-049") && pages[3].contains("message-000"));
    assert!(
        pages[3].contains(">New<"),
        "the first unread label appears when paging back"
    );
    assert!(
        !pages[3].contains("Earlier"),
        "oldest page still pages backward"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_never_writes_and_the_role_matrix_is_exact() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let inbound = message(&t, Some(ada), "email", "in", "received", "hello", 100, None).await;
    for role in ["viewer", "member", "admin"] {
        for path in ["/conversations".to_owned(), format!("/conversations/{ada}")] {
            let before_reads = t.sql_i64("SELECT count(*) FROM conversation_reads").await;
            let before_handled = t
                .sql_i64("SELECT count(*) FROM messages WHERE handled_at IS NOT NULL")
                .await;
            let (status, _, _) = t.get(&path, Some(&t.person(role))).await;
            assert_eq!(status, StatusCode::OK, "{role} {path}");
            // The one thing a visit writes: opening a thread reads it, never for a viewer.
            let read = i64::from(role != "viewer" && path != "/conversations");
            assert_eq!(
                t.sql_i64("SELECT count(*) FROM conversation_reads").await,
                before_reads + read,
                "{role} {path}"
            );
            assert_eq!(
                t.sql_i64("SELECT count(*) FROM messages WHERE handled_at IS NOT NULL")
                    .await,
                before_handled
            );
        }
    }
    assert_eq!(
        t.get("/conversations", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        t.get("/conversations", Some(&t.agent("conv-agent", "member")))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    for action in ["read", "done"] {
        let path = format!("/conversations/{ada}/{action}");
        let (viewer, _, body) = post_ok(&t, "viewer", &path, &format!("through={inbound}")).await;
        assert_eq!(viewer, StatusCode::FORBIDDEN, "{body}");
        for role in ["member", "admin"] {
            let (status, _, _) = post_ok(&t, role, &path, &format!("through={inbound}")).await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{role} {action}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_is_shared_bounded_by_through_safe_twice_and_cross_site_posts_write_nothing() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let first = message(&t, Some(ada), "email", "in", "received", "first", 100, None).await;
    // The page rendered through `first`; this newer row arrives before the POST.
    let newer = message(&t, Some(ada), "email", "in", "received", "newer", 200, None).await;
    let path = format!("/conversations/{ada}/done");
    let form = format!("through={first}");
    let (status, _, _) = post_ok(&t, "member", &path, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM messages WHERE id = {first} AND handled_at IS NOT NULL"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM messages WHERE id = {newer} AND handled_at IS NULL"
        ))
        .await,
        1
    );
    assert_eq!(t.sql_i64(&format!("SELECT last_read_message_id FROM conversation_reads WHERE contact_id = {ada} AND user_email = 'member@example.com'")).await, first);
    let (_, _, page) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("member")))
        .await;
    assert!(
        page.contains("Needs reply"),
        "the newer reply still needs the team: {page}"
    );
    // Double click/retry is a no-op: one marker row, no duplicate writes or errors.
    let (again, _, _) = post_ok(&t, "member", &path, &form).await;
    assert_eq!(again, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_reads").await,
        1
    );
    // Cross-site and sibling-site posts are refused before the handler and write nothing.
    let before_reads = t.sql_i64("SELECT count(*) FROM conversation_reads").await;
    let before_handled = t
        .sql_i64("SELECT count(*) FROM messages WHERE handled_at IS NOT NULL")
        .await;
    for (origin, site) in [
        (Some("https://evil.example"), Some("cross-site")),
        (Some("http://localhost:48481"), Some("same-site")),
    ] {
        let (status, _, _) = t
            .post_form(
                &path,
                &t.person("member"),
                origin,
                site,
                &format!("through={newer}"),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_reads").await,
        before_reads
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE handled_at IS NOT NULL")
            .await,
        before_handled
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_user_fields_and_bad_through_values_never_change_state() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let other = contact(
        &t,
        "Other",
        "Lane",
        Some("other@example.com"),
        None,
        "Bakery",
    )
    .await;
    let inbound = message(&t, Some(ada), "email", "in", "received", "hello", 100, None).await;
    let outbound = message(&t, Some(ada), "email", "out", "sent", "out", 110, Some(110)).await;
    let wrong_contact = message(
        &t,
        Some(other),
        "email",
        "in",
        "received",
        "other",
        120,
        None,
    )
    .await;
    let path = format!("/conversations/{ada}/read");
    let form = format!("through={inbound}&user_email=admin@example.com&role=admin");
    let (status, _, _) = post_ok(&t, "member", &path, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM conversation_reads WHERE user_email = 'member@example.com'"
        )
        .await,
        1
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_reads WHERE user_email = 'admin@example.com'")
            .await,
        0
    );
    for through in [outbound, wrong_contact, -1, inbound + 999] {
        let before = t.sql_i64("SELECT count(*) FROM conversation_reads").await;
        let (status, _, _) = post_ok(&t, "member", &path, &format!("through={through}")).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "through {through}"
        );
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM conversation_reads").await,
            before
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_keys_tokens_payloads_and_secrets_do_not_render() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    message(
        &t,
        Some(ada),
        "email",
        "in",
        "received",
        "ordinary reply",
        100,
        None,
    )
    .await;
    t.sql("INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES ('token-should-not-show1', 'email', 'ada@example.com', 1)").await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at) VALUES ('email', 'mailgun', 'key-should-not-show-1x', '{}', x'0102', 'connected', 'admin@example.com', 1, 1)").await;
    let member = t.person("member");
    for path in ["/conversations".to_owned(), format!("/conversations/{ada}")] {
        let (status, _, page) = t.get(&path, Some(&member)).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        for secret in [
            "token-should-not-show1",
            "key-should-not-show-1x",
            TEST_SECRET,
            "secret_sealed",
            "provider_id",
        ] {
            assert!(!page.contains(secret), "{secret} appeared on {path}");
        }
    }
}

/// Conversations page speed at 10,000 contacts and a 200-message thread, release build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_conversations() {
    let t = setup().await;
    t.db.call(|c| {
        let tx = c.unchecked_transaction()?;
        for i in 0..10_000 {
            tx.execute(
                "INSERT INTO contacts (first_name, last_name, email, phone, company, source, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'manual', 1, 1)",
                params![
                    format!("Bench{i}"),
                    "Person",
                    format!("bench{i}@example.com"),
                    format!("+1415556{i:04}"),
                    format!("Bench Co {i}")
                ],
            )?;
            let contact = tx.last_insert_rowid();
            let messages = if i == 0 { 200 } else { 1 };
            for n in 0..messages {
                let inbound = n % 2 == 0;
                tx.execute(
                    "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, subject, body, state, author, created_at, sent_at, sender_checked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1)",
                    params![
                        contact,
                        if n % 3 == 0 { "text" } else { "email" },
                        if inbound { "in" } else { "out" },
                        inbound.then(|| format!("bench{i}@example.com")),
                        (!inbound).then(|| format!("bench{i}@example.com")),
                        (n % 3 != 0).then(|| format!("Bench subject {n}")),
                        format!("Bench message {n} with enough ordinary text to look like a real reply."),
                        if inbound { "received" } else { "sent" },
                        if inbound { "provider" } else { "person:member@example.com" },
                        1_700_000_000_000i64 + n,
                        (!inbound).then_some(1_700_000_000_000i64 + n)
                    ],
                )?;
            }
        }
        tx.commit()
    })
    .await
    .unwrap();
    let tok = t.person("member");
    let (p50, p99, gzip) = measure_page(&t, "/conversations", &tok).await;
    println!(
        "BENCH conversations list, 10000 contacts: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
    );
    assert!(p50 < 2_000, "list p50 {p50} us");
    assert!(p99 < 10_000, "list p99 {p99} us");
    assert!(gzip < 15_000, "list gzip {gzip} bytes");
    let first: i64 = t
        .sql_i64("SELECT id FROM contacts ORDER BY id LIMIT 1")
        .await;
    let thread = format!("/conversations/{first}");
    let (p50, p99, gzip) = measure_page(&t, &thread, &tok).await;
    println!(
        "BENCH conversation thread, 200 messages, newest 50: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
    );
    assert!(p50 < 2_000, "thread p50 {p50} us");
    assert!(p99 < 10_000, "thread p99 {p99} us");
    assert!(gzip < 15_000, "thread gzip {gzip} bytes");
    // Worst case for the two filters: nothing matches, so every conversation is looked at.
    t.sql("UPDATE messages SET handled_at = 1 WHERE direction = 'in'")
        .await;
    // Five people have read everything, so the unread test has a team's worth of names to pass.
    for who in ["admin", "ada", "bo", "cy", "member"] {
        t.sql(&format!("INSERT INTO conversation_reads (contact_id, user_email, last_read_message_id, read_at) SELECT id, '{who}@example.com', 1000000000, 1 FROM contacts")).await;
    }
    for filter in ["needs", "unread"] {
        let (p50, p99, gzip) =
            measure_page(&t, &format!("/conversations?filter={filter}"), &tok).await;
        println!(
            "BENCH conversations {filter} filter, 10000 contacts, none match: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
        );
        assert!(p50 < 2_000, "{filter} p50 {p50} us");
        assert!(p99 < 10_000, "{filter} p99 {p99} us");
    }
}

/// Serves seeded Conversations screens on 0.0.0.0:48490 for `SCREENS_SECS` seconds.
/// `SCREENS_EMPTY=1` serves the no-message empty state. Not a check: run it on purpose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_conversations() {
    let t = setup().await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('time_zone', 'America/New_York');
           INSERT OR REPLACE INTO staff (email, name, last_seen_at) VALUES ('member@example.com', 'Max Lane', 1);")
        .await;
    if std::env::var("SCREENS_EMPTY").ok().as_deref() != Some("1") {
        let now = highwest::now_ms();
        let ada = contact(
            &t,
            "Ada",
            "Reyes",
            Some("ada.reyes@example.com"),
            Some("+14155550123"),
            "Lane Bakery",
        )
        .await;
        let bo = contact(
            &t,
            "Bo",
            "Okafor",
            Some("bo.okafor@example.com"),
            Some("+14155550124"),
            "North Pier",
        )
        .await;
        let cy = contact(
            &t,
            "Cy",
            "Park",
            Some("cy.park@example.com"),
            None,
            "Park Dental",
        )
        .await;
        let dee = contact(
            &t,
            "Dee",
            "Lane",
            Some("dee.lane@example.com"),
            None,
            "Lane Bakery",
        )
        .await;
        let first = message(&t, Some(ada), "email", "in", "received", "Hi — could you send the final kitchen quote?\n\nWe are ready to compare it this afternoon.", now - 52 * 60_000, None).await;
        set_message(&t, first, "subject = 'Final kitchen quote'").await;
        message(
            &t,
            Some(ada),
            "email",
            "out",
            "sent",
            "Hi Ada,\n\nYes — I am checking the final numbers now and will send them today.\n\nMax",
            now - 49 * 60_000,
            Some(now - 48 * 60_000),
        )
        .await;
        message(
            &t,
            Some(ada),
            "text",
            "in",
            "received",
            "Thanks! A text is fine when it is ready.",
            now - 8 * 60_000,
            None,
        )
        .await;
        message(
            &t,
            Some(bo),
            "text",
            "out",
            "queued",
            "Hi Bo, confirming your appointment for Thursday.",
            now - 15 * 60_000,
            None,
        )
        .await;
        let failed = message(
            &t,
            Some(cy),
            "email",
            "out",
            "failed",
            "Hi Cy, here is the invoice we discussed.",
            now - 3 * 3_600_000,
            None,
        )
        .await;
        set_message(&t, failed, "error_code = 'bounced'").await;
        let old = message(
            &t,
            Some(dee),
            "email",
            "in",
            "received",
            "Can you confirm the order?",
            now - 26 * 3_600_000,
            None,
        )
        .await;
        set_message(&t, old, "handled_at = 1").await;
        // The customer's question is older than the newest page of replies.
        let eve = contact(
            &t,
            "Eve",
            "Hart",
            Some("eve.hart@example.com"),
            None,
            "Hart Studio",
        )
        .await;
        message(
            &t,
            Some(eve),
            "email",
            "in",
            "received",
            "Could we move Friday to 2pm?",
            now - 5 * 3_600_000,
            None,
        )
        .await;
        for n in 0..50 {
            let at = now - 4 * 3_600_000 + n * 60_000;
            message(
                &t,
                Some(eve),
                "email",
                "out",
                "sent",
                &format!("Update {} on the plan.", n + 1),
                at,
                Some(at),
            )
            .await;
        }
    }
    let app = t.app.clone();
    let signer = t.key.clone();
    let proxy = Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer) = (app.clone(), signer.clone());
        async move {
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("member"));
            req.headers_mut()
                .insert("x-tent-identity", tok.parse().unwrap());
            let uri = req.uri().to_string();
            for theme in ["light", "dark"] {
                let q = format!("hw_theme={theme}");
                if uri.contains(&q) {
                    let clean = uri
                        .replace(&format!("?{q}"), "")
                        .replace(&format!("&{q}"), "");
                    *req.uri_mut() = clean.parse().unwrap();
                    req.headers_mut()
                        .insert(header::COOKIE, format!("hw_theme={theme}").parse().unwrap());
                }
            }
            app.oneshot(req).await.unwrap()
        }
    });
    let l = tokio::net::TcpListener::bind("0.0.0.0:48490")
        .await
        .unwrap();
    let secs = std::env::var("SCREENS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    tokio::select! {
        _ = async { axum::serve(l, proxy).await.unwrap() } => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn address_cursors_that_do_not_parse_are_dropped_and_archived_whole_messages_redirect() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let inbound = message(&t, Some(ada), "email", "in", "received", "hello", 100, None).await;
    // A line break in the address must not reach the Location header.
    let (status, headers, body) = post_ok(
        &t,
        "member",
        &format!("/conversations/{ada}/read?from=%0A&before=%0D"),
        &format!("through={inbound}"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(
        headers.get("location").unwrap(),
        &format!("/conversations/{ada}")
    );
    // A cursor smuggling extra fields is not carried into the page's links.
    let (status, _, page) = t
        .get(
            &format!("/conversations/{ada}?from=1.2.3%26filter%3Dunread&before=x%26q%3Dz"),
            Some(&t.person("member")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(!page.contains("from=1.2.3&amp;filter"), "{page}");
    assert!(!page.contains("before=x"), "{page}");
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 1 WHERE id = {ada}"
    ))
    .await;
    let (status, headers, _) = t
        .get(
            &format!("/conversations/{ada}/messages/{inbound}"),
            Some(&t.person("member")),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers.get("location").unwrap(),
        &format!("/contacts/{ada}")
    );
}

// ---- The filters' stored values against the obviously-right query --------------------------------

const PEOPLE: [&str; 3] = ["member@example.com", "admin@example.com", "new@example.com"];

/// A message in (`m`) behind a reply a person wrote later that didn't go, with nothing a person
/// wrote after that reply having reached the contact: the failed half of Needs reply.
const UNSENT: &str = "coalesce(m.flag, '') != 'stop' AND EXISTS (SELECT 1 FROM messages f
   WHERE f.contact_id = m.contact_id AND f.id > m.id AND f.direction = 'out' AND f.state = 'failed'
     AND f.handled_at IS NULL AND substr(f.author, 1, 7) = 'person:'
     AND NOT EXISTS (SELECT 1 FROM messages g WHERE g.contact_id = f.contact_id AND g.id > f.id
                     AND g.direction = 'out' AND g.state IN ('sent', 'delivered')
                     AND substr(g.author, 1, 7) = 'person:'))";

/// The filter answered the slow way, straight from the messages: contact ids in list order.
fn slow(c: &rusqlite::Connection, user: &str, mode: db::ConversationMode) -> Vec<i64> {
    let unhandled = format!(
        "?1 IS NOT NULL AND ((m.handled_at IS NULL AND NOT (coalesce(m.flag, '') = 'asked_stop' AND m.flag_done_at IS NULL))
           OR ({UNSENT}))"
    );
    let wanted = if mode == db::ConversationMode::Unread {
        "coalesce(m.flag, '') != 'stop' AND m.id > coalesce((SELECT last_read_message_id FROM conversation_reads r
           WHERE r.contact_id = c.id AND r.user_email = ?1), 0)"
    } else {
        &unhandled
    };
    let sql = format!(
        "SELECT c.id FROM contacts c
         JOIN messages l ON l.id = (SELECT id FROM messages WHERE contact_id = c.id AND state != 'discarded'
                                    ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1)
         WHERE c.archived_at IS NULL
           AND EXISTS (SELECT 1 FROM messages m WHERE m.contact_id = c.id AND m.direction = 'in' AND m.state = 'received' AND {wanted})
         ORDER BY coalesce(l.sent_at, l.created_at) DESC, l.id DESC"
    );
    let mut st = c.prepare(&sql).unwrap();
    st.query_map([user], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn fast(
    c: &rusqlite::Connection,
    user: &str,
    mode: db::ConversationMode,
    from: Option<(i64, i64, i64)>,
) -> Vec<db::ConversationRow> {
    let filter = db::ConversationFilter {
        from,
        q: String::new(),
        mode,
        user_email: user.to_owned(),
    };
    db::conversations_page(c, &filter).unwrap()
}

/// Both filters for everyone, their second keyset page, and each thread's own answers.
fn assert_filters_exact(c: &rusqlite::Connection, step: &str) {
    let ids: Vec<i64> = {
        let mut st = c.prepare("SELECT id FROM contacts").unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(ids.len() <= db::PAGE, "one page must hold every contact");
    for user in PEOPLE {
        for (mode, name) in [
            (db::ConversationMode::Unread, "unread"),
            (db::ConversationMode::NeedsReply, "needs reply"),
        ] {
            let want = slow(c, user, mode);
            let rows = fast(c, user, mode, None);
            let got: Vec<i64> = rows.iter().map(|r| r.contact_id).collect();
            assert_eq!(got, want, "{name} for {user} after {step}");
            for row in &rows {
                if mode == db::ConversationMode::NeedsReply {
                    assert!(row.needs_reply, "row fact after {step}");
                } else {
                    assert!(row.unread > 0, "row count after {step}");
                }
            }
            if let Some(first) = rows.first() {
                let from = (first.activity_at, first.message_id, first.contact_id);
                let rest: Vec<i64> = fast(c, user, mode, Some(from))
                    .iter()
                    .map(|r| r.contact_id)
                    .collect();
                assert_eq!(rest, want[1..], "{name} next page after {step}");
            }
        }
        for &id in &ids {
            let thread = db::conversation_thread(c, id, None, Some(user))
                .unwrap()
                .unwrap();
            let (needs, newest): (bool, i64) = c
                .query_row(
                    &format!(
                        "SELECT coalesce(max((m.handled_at IS NULL AND NOT (coalesce(m.flag, '') = 'asked_stop' AND m.flag_done_at IS NULL))
                                  OR ({UNSENT})), 0),
                                coalesce(max(CASE WHEN coalesce(m.flag, '') != 'stop'
                                  OR (m.handled_at IS NULL) THEN m.id END), 0)
                         FROM messages m WHERE m.contact_id = ?1 AND m.direction = 'in' AND m.state = 'received'"
                    ),
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(thread.needs_reply, needs, "thread {id} after {step}");
            assert_eq!(thread.through, Some(newest), "through {id} after {step}");
        }
    }
}

/// Checks the stored answers against the slow query, then returns (unread for member, needs reply).
pub(super) async fn filters(t: &T, step: &'static str) -> (Vec<i64>, Vec<i64>) {
    t.db.call(move |c| {
        assert_filters_exact(c, step);
        let ids = |mode| {
            let mut ids: Vec<i64> = fast(c, PEOPLE[0], mode, None)
                .iter()
                .map(|r| r.contact_id)
                .collect();
            ids.sort();
            ids
        };
        Ok((
            ids(db::ConversationMode::Unread),
            ids(db::ConversationMode::NeedsReply),
        ))
    })
    .await
    .unwrap()
}

async fn two_contacts(t: &T) -> (i64, i64) {
    let ada = contact(t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let bo = contact(t, "Bo", "Smith", Some("bo@example.com"), None, "Studio").await;
    (ada, bo)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_a_message_arriving() {
    let t = setup().await;
    let (ada, _) = two_contacts(&t).await;
    assert_eq!(filters(&t, "nothing").await, (vec![], vec![]));
    let first = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    assert_eq!(filters(&t, "first arrival").await, (vec![ada], vec![ada]));
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], first, 0, 150))
        .await
        .unwrap();
    assert_eq!(filters(&t, "done").await, (vec![], vec![]));
    message(&t, Some(ada), "email", "in", "received", "two", 200, None).await;
    assert_eq!(filters(&t, "second arrival").await, (vec![ada], vec![ada]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_a_message_being_sent() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let theirs = message(&t, Some(bo), "email", "in", "received", "two", 110, None).await;
    t.db.call(move |c| db::finish_conversation(c, bo, PEOPLE[0], theirs, 0, 120))
        .await
        .unwrap();
    let out = message(&t, Some(ada), "email", "out", "queued", "reply", 200, None).await;
    let other = message(&t, Some(bo), "email", "out", "queued", "reply", 210, None).await;
    assert_eq!(filters(&t, "queued").await, (vec![ada], vec![ada]));
    for id in [out, other] {
        set_message(&t, id, "state = 'sending', sent_at = 300").await;
        assert_eq!(filters(&t, "sending").await, (vec![ada], vec![ada]));
        set_message(&t, id, "state = 'sent', status_at = 310").await;
        assert_eq!(filters(&t, "sent").await, (vec![ada], vec![ada]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_archive_and_restore() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    message(&t, Some(bo), "email", "in", "received", "two", 110, None).await;
    t.db.call(move |c| db::archive_contact(c, ada, "person:member@example.com", 200))
        .await
        .unwrap();
    assert_eq!(filters(&t, "archive").await, (vec![bo], vec![bo]));
    // A reply to an archived contact is stored and shows once the contact is back.
    message(&t, Some(ada), "email", "in", "received", "three", 210, None).await;
    t.db.call(move |c| db::restore_contact(c, ada, "person:member@example.com", 300))
        .await
        .unwrap();
    assert_eq!(filters(&t, "restore").await, (vec![ada, bo], vec![ada, bo]));
}

/// HighWest has no contact merge yet; these are the two ways messages change contact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_messages_merged_onto_a_contact() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    let mine = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], mine, 0, 150))
        .await
        .unwrap();
    message(&t, Some(bo), "email", "in", "received", "two", 200, None).await;
    t.sql(&format!(
        "UPDATE messages SET contact_id = {ada} WHERE contact_id = {bo}"
    ))
    .await;
    assert_eq!(filters(&t, "merge").await, (vec![ada], vec![ada]));
    t.db.call(move |c| db::delete_contact(c, bo, "person:member@example.com", 300))
        .await
        .unwrap();
    assert_eq!(filters(&t, "merge, delete").await, (vec![ada], vec![ada]));
    let unknown = message(&t, None, "email", "in", "received", "who", 400, None).await;
    set_message(&t, unknown, "from_addr = 'cy@example.com'").await;
    let cy = t
        .db
        .call(move |c| highwest::inbox::add_sender(c, unknown, "person:member@example.com", 500))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        filters(&t, "add sender").await,
        (vec![ada, cy], vec![ada, cy])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_deleted_messages_markers_and_contacts() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    let older = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], older, 0, 150))
        .await
        .unwrap();
    let newer = message(&t, Some(ada), "email", "in", "received", "two", 200, None).await;
    let theirs = message(&t, Some(bo), "email", "in", "received", "three", 300, None).await;
    t.db.call(move |c| db::mark_conversation_read(c, bo, PEOPLE[0], theirs, 350))
        .await
        .unwrap();
    t.sql(&format!("DELETE FROM messages WHERE id = {newer}"))
        .await;
    assert_eq!(filters(&t, "message delete").await, (vec![], vec![bo]));
    t.sql(&format!(
        "DELETE FROM conversation_reads WHERE contact_id = {bo}"
    ))
    .await;
    assert_eq!(filters(&t, "marker delete").await, (vec![bo], vec![bo]));
    // A conversation whose only message is discarded leaves the list of someone with markers.
    let cy = contact(&t, "Cy", "Park", Some("cy@example.com"), None, "Dental").await;
    let only = message(&t, Some(cy), "email", "in", "received", "only", 360, None).await;
    assert_eq!(filters(&t, "third").await, (vec![bo, cy], vec![bo, cy]));
    set_message(&t, only, "state = 'discarded'").await;
    assert_eq!(filters(&t, "only discarded").await, (vec![bo], vec![bo]));
    for id in [ada, bo] {
        t.db.call(move |c| db::delete_contact(c, id, "person:member@example.com", 400))
            .await
            .unwrap();
    }
    assert_eq!(filters(&t, "contact delete").await, (vec![], vec![]));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_activity")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_mark_read() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    // Someone's first mark must not make their other conversations read.
    message(&t, Some(bo), "email", "in", "received", "other", 50, None).await;
    let one = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let two = message(&t, Some(ada), "email", "in", "received", "two", 200, None).await;
    t.db.call(move |c| db::mark_conversation_read(c, ada, PEOPLE[0], one, 300))
        .await
        .unwrap();
    assert_eq!(
        filters(&t, "read part").await,
        (vec![ada, bo], vec![ada, bo])
    );
    t.db.call(move |c| db::mark_conversation_read(c, ada, PEOPLE[0], two, 400))
        .await
        .unwrap();
    assert_eq!(filters(&t, "read all").await, (vec![bo], vec![ada, bo]));
    let (_, _, admin) = t
        .get("/conversations?filter=unread", Some(&t.person("admin")))
        .await;
    assert_eq!(rows_in(&admin), 2, "read is personal: {admin}");
    // Someone's first ever mark can settle everything at once.
    t.db.call(move |c| db::mark_conversation_read(c, ada, PEOPLE[1], two, 500))
        .await
        .unwrap();
    assert_eq!(
        filters(&t, "first mark reads all").await,
        (vec![bo], vec![ada, bo])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_reply_returns_to_needs_reply_until_a_later_send_or_done() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    let asked = message(
        &t,
        Some(ada),
        "email",
        "in",
        "received",
        "price?",
        100,
        None,
    )
    .await;
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], asked, 0, 150))
        .await
        .unwrap();
    let reply = message(&t, Some(ada), "email", "out", "queued", "50", 200, None).await;
    assert_eq!(filters(&t, "reply queued").await.1, Vec::<i64>::new());
    set_message(&t, reply, "state = 'failed', error_code = 'bounced'").await;
    assert_eq!(filters(&t, "reply failed").await.1, vec![ada]);
    // Writing again is not enough; it leaves once that one goes.
    let again = message(&t, Some(ada), "email", "out", "queued", "50!", 300, None).await;
    assert_eq!(filters(&t, "second try queued").await.1, vec![ada]);
    // Nothing automated that gets through answers for the person, approved or not.
    for (author, approved) in [
        ("workflow:1", "NULL"),
        ("agent", "'person:member@example.com'"),
        ("agent:a1:max@example.com", "NULL"),
    ] {
        let id = message(&t, Some(ada), "email", "out", "queued", "auto", 305, None).await;
        let sets = format!(
            "author = '{author}', approved_by = {approved}, state = 'delivered', sent_at = 306"
        );
        set_message(&t, id, &sets).await;
        assert_eq!(
            filters(&t, "automated delivered").await.1,
            vec![ada],
            "{author}"
        );
    }
    set_message(&t, again, "state = 'delivered', sent_at = 310").await;
    assert_eq!(
        filters(&t, "second try delivered").await.1,
        Vec::<i64>::new()
    );
    // It bounces after all: back, and Done on the page that shows it takes it off.
    set_message(&t, again, "state = 'failed'").await;
    assert_eq!(filters(&t, "second try bounced").await.1, vec![ada]);
    let path = format!("/conversations/{ada}");
    let (_, _, page) = t.get(&path, Some(&t.person("member"))).await;
    assert!(
        page.contains(&format!("name=\"failed\" value=\"{again}\"")) && page.contains(">Done<"),
        "{page}"
    );
    // One that fails after that page was shown is not settled by it.
    let late = message(&t, Some(ada), "email", "out", "failed", "late", 400, None).await;
    let done = |failed: i64| format!("through={asked}&failed={failed}");
    post_ok(&t, "member", &format!("{path}/done"), &done(again)).await;
    assert_eq!(filters(&t, "done, one failed since").await.1, vec![ada]);
    post_ok(&t, "member", &format!("{path}/done"), &done(late)).await;
    assert_eq!(filters(&t, "done").await.1, Vec::<i64>::new());

    // The neighbouring rules stand: a workflow's or an agent's failure puts nothing back, nor
    // does a failed message to someone who never wrote.
    for author in ["workflow:1", "agent:a1:max@example.com"] {
        let id = message(&t, Some(ada), "email", "out", "queued", "auto", 500, None).await;
        set_message(&t, id, &format!("author = '{author}', state = 'failed'")).await;
    }
    message(&t, Some(bo), "email", "out", "failed", "hello", 600, None).await;
    assert_eq!(filters(&t, "not replies").await.1, Vec::<i64>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_done() {
    let t = setup().await;
    let (ada, _) = two_contacts(&t).await;
    let one = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let two = message(&t, Some(ada), "email", "in", "received", "two", 200, None).await;
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], one, 0, 300))
        .await
        .unwrap();
    assert_eq!(filters(&t, "done part").await, (vec![ada], vec![ada]));
    t.db.call(move |c| db::finish_conversation(c, ada, PEOPLE[0], two, 0, 400))
        .await
        .unwrap();
    assert_eq!(filters(&t, "done all").await, (vec![], vec![]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_follow_stop_words_today_decisions_and_discards() {
    let t = setup().await;
    let (ada, bo) = two_contacts(&t).await;
    let asked = message(&t, Some(ada), "text", "in", "received", "stop?", 100, None).await;
    set_message(&t, asked, "flag = 'asked_stop'").await;
    assert_eq!(filters(&t, "asked to stop").await, (vec![ada], vec![]));
    set_message(&t, asked, "flag_done_at = 150").await;
    assert_eq!(filters(&t, "ask decided").await, (vec![ada], vec![ada]));
    t.db.call(move |c| highwest::send::handled(c, asked, 160))
        .await
        .unwrap();
    assert_eq!(filters(&t, "done on Today").await, (vec![ada], vec![]));
    set_message(&t, asked, "flag = 'stop'").await;
    assert_eq!(filters(&t, "stop word").await, (vec![], vec![]));
    let gone = message(&t, Some(bo), "email", "in", "received", "spam", 200, None).await;
    message(&t, Some(bo), "email", "out", "sent", "out", 210, Some(210)).await;
    set_message(&t, gone, "state = 'discarded'").await;
    assert_eq!(filters(&t, "discard").await, (vec![], vec![]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_match_the_slow_query_over_random_histories() {
    for seed in 1..=6u64 {
        let t = setup().await;
        t.db.call(move |c| {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut below = move |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % n as u64) as usize
            };
            let ids = |c: &rusqlite::Connection, sql: &str| -> Vec<i64> {
                let mut st = c.prepare(sql).unwrap();
                st.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            for step in 0..250 {
                let contacts = ids(c, "SELECT id FROM contacts ORDER BY id");
                if contacts.len() < 4 {
                    c.execute(
                        "INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at)
                         VALUES ('C', '', '', 'manual', 1, 1)",
                        [],
                    )?;
                    continue;
                }
                let who = contacts[below(contacts.len())];
                let other = contacts[below(contacts.len())];
                let user = PEOPLE[below(2)];
                let inbound = ids(c, "SELECT id FROM messages WHERE direction = 'in' ORDER BY id");
                let any = ids(c, "SELECT id FROM messages ORDER BY id");
                let own = ids(c, &format!("SELECT id FROM messages WHERE contact_id = {who} AND direction = 'in' AND state = 'received' ORDER BY id"));
                let through = if own.is_empty() { 0 } else { own[below(own.len())] };
                // Times collide and run backward on purpose: activity order is not id order.
                let at = below(60) as i64;
                let now = 1_000 + step;
                let failed = ids(c, &format!("SELECT id FROM messages WHERE contact_id = {who} AND direction = 'out' AND state = 'failed' ORDER BY id"));
                let failed = if failed.is_empty() || below(4) == 0 { 0 } else { failed[below(failed.len())] };
                let op = below(19);
                match op {
                    0..=3 => {
                        let flag = [None, None, Some("stop"), Some("asked_stop"), Some("start")][below(5)];
                        c.execute(
                            "INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at, flag, handled_at)
                             VALUES (?1, 'text', 'in', 'x', 'b', 'received', ?2, ?3, ?4)",
                            params![who, at, flag, (flag == Some("stop") && below(4) > 0).then_some(now)],
                        )?;
                    }
                    4 => {
                        c.execute(
                            "INSERT INTO messages (contact_id, channel, direction, body, state, created_at)
                             VALUES (?1, 'email', 'out', 'b', 'queued', ?2)",
                            params![who, at],
                        )?;
                    }
                    5 => {
                        c.execute(
                            "UPDATE messages SET state = ?1, sent_at = ?2 WHERE direction = 'out'
                               AND id = (SELECT id FROM messages WHERE direction = 'out' AND state != 'discarded' ORDER BY id LIMIT 1)",
                            params![["sending", "sent", "discarded"][below(3)], at],
                        )?;
                    }
                    6 => {
                        db::mark_conversation_read(c, who, user, through, now)?;
                    }
                    7 => {
                        db::finish_conversation(c, who, user, through, failed, now)?;
                    }
                    8 if !inbound.is_empty() => {
                        highwest::send::handled(c, inbound[below(inbound.len())], now)?;
                    }
                    9 if !inbound.is_empty() => {
                        c.execute(
                            "UPDATE messages SET flag_done_at = ?1 WHERE id = ?2",
                            params![(below(2) == 0).then_some(now), inbound[below(inbound.len())]],
                        )?;
                    }
                    10 => {
                        if below(2) == 0 {
                            db::archive_contact(c, who, "person:a@example.com", now)?;
                        } else {
                            db::restore_contact(c, who, "person:a@example.com", now)?;
                        }
                    }
                    11 if who != other => {
                        c.execute(
                            "UPDATE messages SET contact_id = ?1 WHERE contact_id = ?2",
                            params![who, other],
                        )?;
                        db::delete_contact(c, other, "person:a@example.com", now)?;
                    }
                    12 if !any.is_empty() => {
                        c.execute("DELETE FROM messages WHERE id = ?1", [any[below(any.len())]])?;
                    }
                    13 if below(3) == 0 => {
                        db::delete_contact(c, who, "person:a@example.com", now)?;
                    }
                    14 if !inbound.is_empty() => {
                        c.execute(
                            "UPDATE messages SET state = 'discarded' WHERE id = ?1",
                            [inbound[below(inbound.len())]],
                        )?;
                    }
                    15 => {
                        c.execute(
                            "DELETE FROM conversation_reads WHERE contact_id = ?1 AND user_email = ?2",
                            params![who, user],
                        )?;
                    }
                    // Replies a person or a workflow wrote, and where any of them ends up.
                    16 => {
                        let author = ["person:a@example.com", "workflow:1"][below(4) / 3];
                        c.execute(
                            "INSERT INTO messages (contact_id, channel, direction, body, state, author, created_at)
                             VALUES (?1, 'email', 'out', 'b', ?2, ?3, ?4)",
                            params![who, ["queued", "failed", "sent"][below(3)], author, at],
                        )?;
                    }
                    17 | 18 if !any.is_empty() => {
                        c.execute(
                            "UPDATE messages SET state = ?1 WHERE direction = 'out' AND id = ?2",
                            params![
                                ["queued", "sending", "sent", "delivered", "failed", "discarded"][below(6)],
                                any[below(any.len())]
                            ],
                        )?;
                    }
                    _ => {}
                }
                assert_filters_exact(c, &format!("seed {seed} step {step} op {op}"));
            }
            Ok(())
        })
        .await
        .unwrap();
    }
}

/// Done on a long conversation reads no thread once per message, and removing a message looks up
/// its conversation by index instead of reading every conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_upkeep_does_not_grow_with_the_square_of_a_thread_or_the_whole_list() {
    let t = setup().await;
    let (ada, _) = two_contacts(&t).await;
    t.db.call(move |c| {
        c.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
             INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at)
             SELECT {ada}, 'email', 'in', 'x', 'b', 'received', i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
             INSERT INTO contacts (first_name, source, created_at, updated_at) SELECT 'C', 'manual', 1, 1 FROM n;
             INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at)
             SELECT id, 'email', 'in', 'x', 'b', 'received', 1 FROM contacts WHERE first_name = 'C';"
        ))?;
        let status = |sql: &str, kind| -> rusqlite::Result<i32> {
            let mut st = c.prepare(sql)?;
            st.execute([])?;
            Ok(st.get_status(kind))
        };
        let steps = status(
            &format!("UPDATE messages SET handled_at = 1 WHERE contact_id = {ada}"),
            rusqlite::StatementStatus::VmStep,
        )?;
        assert!(steps < 200_000, "settling 400 messages took {steps} steps");
        let scanned = status(
            &format!("DELETE FROM messages WHERE id = (SELECT min(id) FROM messages WHERE contact_id = {ada})"),
            rusqlite::StatementStatus::FullscanStep,
        )?;
        assert!(scanned < 100, "removing one message scanned {scanned} rows");
        Ok(())
    })
    .await
    .unwrap();
}

#[test]
fn upgrading_fills_the_filter_values_for_existing_conversations() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let before = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("CREATE TABLE conversation_unread"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..before]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, source, created_at, updated_at)
           VALUES ('Read', 'manual', 1, 1), ('Unread', 'manual', 1, 1), ('Handled', 'manual', 1, 1), ('Stop', 'manual', 1, 1),
             ('Unsent', 'manual', 1, 1);
         INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at, handled_at, flag)
           VALUES (1, 'email', 'in', 'x', 'b', 'received', 10, NULL, NULL),
                  (2, 'email', 'in', 'x', 'b', 'received', 20, NULL, NULL),
                  (2, 'email', 'in', 'x', 'b', 'received', 30, NULL, NULL),
                  (3, 'email', 'in', 'x', 'b', 'received', 40, 41, NULL),
                  (4, 'text', 'in', 'x', 'b', 'received', 50, 51, 'stop'),
                  (4, 'text', 'in', 'x', 'b', 'received', 60, NULL, 'asked_stop'),
                  (5, 'email', 'in', 'x', 'b', 'received', 5, 6, NULL);
         INSERT INTO messages (contact_id, channel, direction, body, state, author, created_at)
           VALUES (5, 'email', 'out', 'b', 'failed', 'person:member@example.com', 7);
         INSERT INTO conversation_reads (contact_id, user_email, last_read_message_id, read_at)
           VALUES (1, 'member@example.com', 1, 1), (1, 'admin@example.com', 1, 1), (2, 'member@example.com', 2, 1), (3, 'admin@example.com', 4, 1);",
    )
    .unwrap();
    let failing = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("messages_failed_reply"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..failing]).unwrap();
    // One more reply that had yet to go when the upgrade came.
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, body, state, author, created_at)
         VALUES (3, 'email', 'out', 'later', 'queued', 'person:member@example.com', 70)",
        [],
    )
    .unwrap();
    let needing = |c: &rusqlite::Connection| -> Vec<i64> {
        let mut st = c
            .prepare("SELECT contact_id FROM conversation_activity WHERE reply_id > 0 ORDER BY 1")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before_upgrade = needing(&c);
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    assert_filters_exact(&c, "upgrade");
    // The reply that had already failed brings nothing back, then or when its conversation changes.
    assert_eq!(needing(&c), before_upgrade);
    c.execute(
        "INSERT INTO messages (contact_id, channel, direction, body, state, author, created_at)
         VALUES (5, 'email', 'out', 'news', 'sent', 'workflow:1', 80)",
        [],
    )
    .unwrap();
    assert_eq!(needing(&c), before_upgrade);
    assert!(!before_upgrade.contains(&5) && !before_upgrade.contains(&3));
    let unread: Vec<i64> = fast(&c, PEOPLE[0], db::ConversationMode::Unread, None)
        .iter()
        .map(|r| r.contact_id)
        .collect();
    assert_eq!(unread, [5, 3, 4, 2]);
    // One that fails after the upgrade does come back.
    c.execute(
        "UPDATE messages SET state = 'failed' WHERE body = 'later'",
        [],
    )
    .unwrap();
    assert!(needing(&c).contains(&3));
    assert_filters_exact(&c, "failed after the upgrade");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_read_and_done_cover_replies_older_than_the_newest_page_and_hide_on_older_pages() {
    let t = setup().await;
    let (ada, _) = two_contacts(&t).await;
    let asked = message(
        &t,
        Some(ada),
        "email",
        "in",
        "received",
        "older question",
        100,
        None,
    )
    .await;
    for n in 0..50 {
        message(
            &t,
            Some(ada),
            "email",
            "out",
            "sent",
            "out",
            200 + n,
            Some(200 + n),
        )
        .await;
    }
    let member = t.person("member");
    let (_, _, newest) = t.get(&format!("/conversations/{ada}"), Some(&member)).await;
    assert!(
        newest.contains("Mark read") && newest.contains(">Done<"),
        "{newest}"
    );
    assert_eq!(
        newest
            .matches(&format!("name=\"through\" value=\"{asked}\""))
            .count(),
        2,
        "{newest}"
    );
    let older = href_before(&newest, ">Earlier").replace("&amp;", "&");
    let (_, _, page) = t.get(&older, Some(&member)).await;
    assert!(page.contains("older question"), "{page}");
    assert!(!page.contains("class=\"conv-actions\""), "{page}");
    let (status, _, _) = post_ok(
        &t,
        "member",
        &format!("/conversations/{ada}/done"),
        &format!("through={asked}"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        filters(&t, "done from the newest page").await,
        (vec![], vec![])
    );
    let (_, _, settled) = t.get(&format!("/conversations/{ada}"), Some(&member)).await;
    assert!(!settled.contains("class=\"conv-actions\""), "{settled}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_back_link_looks_like_a_way_back_and_a_stale_page_says_so() {
    let t = setup().await;
    let (ada, _) = two_contacts(&t).await;
    message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let (_, _, page) = t
        .get(
            &format!("/conversations/{ada}?filter=needs"),
            Some(&t.person("member")),
        )
        .await;
    assert!(
        page.contains("<a class=\"btn btn-sm conv-back\" href=\"/conversations?filter=needs\"><svg class=\"i\""),
        "{page}"
    );
    let (status, _, stale) = post_ok(
        &t,
        "member",
        &format!("/conversations/{ada}/done"),
        "through=999",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        stale.contains("This page is out of date. Go back and reload it."),
        "{stale}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_fetched_ahead_or_previewed_marks_nothing_read() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    let open = |header: Option<(&'static str, &'static str)>| {
        let mut r = Request::get(format!("/conversations/{ada}"))
            .header("x-tent-identity", t.person("member"));
        if let Some((name, value)) = header {
            r = r.header(name, value);
        }
        t.send(r.body(Body::empty()).unwrap())
    };
    for header in [
        ("sec-purpose", "prefetch;prerender"),
        ("purpose", "prefetch"),
        ("x-purpose", "preview"),
        ("x-moz", "prefetch"),
    ] {
        assert_eq!(open(Some(header)).await.0, StatusCode::OK);
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM conversation_reads").await,
            0,
            "{header:?}"
        );
    }
    open(None).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_reads").await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_from_a_page_that_has_not_seen_a_message_moved_here_since_settles_nothing() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    // Written first, by a sender nobody knew yet.
    let theirs = message(&t, None, "email", "in", "received", "older", 100, None).await;
    let shown = message(&t, Some(ada), "email", "in", "received", "newer", 200, None).await;
    let page = t.page_of_admin(&format!("/conversations/{ada}")).await;
    assert!(page.contains("name=\"open\" value=\"1\""), "{page}");
    t.sql(&format!(
        "UPDATE messages SET contact_id = {ada} WHERE id = {theirs}"
    ))
    .await;
    let path = format!("/conversations/{ada}/done");
    let (status, _, body) = post_ok(&t, "member", &path, &format!("through={shown}&open=1")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE handled_at IS NOT NULL")
            .await,
        0
    );
    let (status, _, body) = post_ok(&t, "member", &path, &format!("through={shown}&open=2")).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_unseen_for_ninety_days_keeps_no_unread_list_until_they_come_back() {
    let t = setup().await;
    let ada = contact(&t, "Ada", "Lane", Some("ada@example.com"), None, "Bakery").await;
    let bo = contact(&t, "Bo", "Oak", Some("bo@example.com"), None, "Bakery").await;
    let one = message(&t, Some(ada), "email", "in", "received", "one", 100, None).await;
    message(&t, Some(bo), "email", "in", "received", "two", 200, None).await;
    const GONE: &str = "gone@example.com";
    let day: i64 = 86_400_000;
    t.db.call(move |c| {
        db::touch_staff(c, GONE, "Gone", day)?;
        db::mark_conversation_read(c, ada, GONE, one, day)?;
        Ok(())
    })
    .await
    .unwrap();
    let kept =
        "SELECT (SELECT count(*) FROM conversation_readers WHERE user_email = 'gone@example.com')
        || ' ' || (SELECT count(*) FROM conversation_unread WHERE user_email = 'gone@example.com')";
    assert_eq!(t.sql_text(kept).await, "1 1");
    let seen =
        |email: &'static str, at: i64| t.db.call(move |c| db::touch_staff(c, email, "N", at));
    seen("other@example.com", 90 * day).await.unwrap();
    assert_eq!(t.sql_text(kept).await, "1 1", "89 days is not yet gone");
    seen("other@example.com", 92 * day).await.unwrap();
    assert_eq!(t.sql_text(kept).await, "0 0");
    // Back again: what they had read stays read.
    seen(GONE, 93 * day).await.unwrap();
    assert_eq!(t.sql_text(kept).await, "1 1");
}
