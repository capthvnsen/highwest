//! The reply box on Conversations: one send however often it is posted, every refusal in plain
//! words with the typed words kept, email threading, and the same send path as the contact page.

use super::conversations::{filters, href_before};
use super::*;

const TEXT_TO: &str = "+14155550123";

fn enc(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            let v: String = form_urlencoded::byte_serialize(v.as_bytes()).collect();
            format!("{k}={v}")
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// The value of a hidden field on the page.
fn field(page: &str, name: &str) -> Option<String> {
    let rest = page
        .split(&format!("type=\"hidden\" name=\"{name}\" value=\""))
        .nth(1)?;
    Some(rest[..rest.find('"')?].to_owned())
}

/// What the reply form on a page carries, plus what the person types.
pub(super) fn filled(page: &str, typed: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    let start = page
        .find("/reply")
        .unwrap_or_else(|| panic!("no reply form: {page}"));
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    let mut pairs: Vec<(&'static str, String)> = [
        "once", "after", "through", "answers", "to_text", "to_email", "channel", "seen",
    ]
    .into_iter()
    .filter(|name| typed.iter().all(|(k, _)| k != name))
    .filter_map(|name| Some((name, field(form, name)?)))
    .collect();
    pairs.extend(typed.iter().map(|(k, v)| (*k, v.to_string())));
    pairs
}

fn without(pairs: &[(&'static str, String)], name: &str) -> Vec<(&'static str, String)> {
    pairs.iter().filter(|(k, _)| *k != name).cloned().collect()
}

impl T {
    pub(super) async fn thread(&self, role: &str, contact: i64) -> String {
        let (status, _, page) = self
            .get(
                &format!("/conversations/{contact}"),
                Some(&self.person(role)),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page
    }

    pub(super) async fn post_reply(
        &self,
        role: &str,
        contact: i64,
        pairs: &[(&'static str, String)],
    ) -> (StatusCode, String, String) {
        let tok = self.person(role);
        let (status, h, page) = self
            .post_form(
                &format!("/conversations/{contact}/reply"),
                &tok,
                Some(ISS),
                Some("same-origin"),
                &enc(pairs),
            )
            .await;
        let to = h
            .get(header::LOCATION)
            .map_or("", |v| v.to_str().unwrap())
            .to_owned();
        (status, to, page)
    }

    async fn outgoing(&self) -> i64 {
        self.sql_i64(
            "SELECT count(*) FROM messages WHERE direction = 'out' AND state != 'discarded'",
        )
        .await
    }

    pub(super) async fn string(&self, sql: &str) -> String {
        let sql = sql.to_owned();
        self.db
            .call(move |c| c.query_row(&sql, [], |r| r.get::<_, Option<String>>(0)))
            .await
            .unwrap()
            .unwrap_or_default()
    }

    /// A contact with an address on both channels and consent to texts for the number.
    pub(super) async fn both_ways(&self, email: &str) -> i64 {
        let id = self.contact_at(email, ADMIN, highwest::now_ms()).await;
        self.sql(&format!(
            "UPDATE contacts SET phone = '{TEXT_TO}', text_consent = 'yes', text_consent_phone = '{TEXT_TO}',
               text_consent_at = 1, text_consent_note = 'Asked in the shop' WHERE id = {id}"
        ))
        .await;
        id
    }

    /// A text connection row: enough to queue on; nothing is sent through it.
    pub(super) async fn texts_row(&self) {
        self.sql(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
             VALUES ('text', 'twilio', 'tttttttttttttttttttttt', '{\"number\":\"+14155550100\"}', x'00', 'connected',
               'person:admin@example.com', 1, 1)",
        )
        .await;
    }

    /// An email from the contact, filed the way a provider reports it. Returns its row.
    async fn email_in(
        &self,
        from: &str,
        subject: &str,
        id: Option<&str>,
        refs: Option<&str>,
    ) -> i64 {
        let (from, subject) = (from.to_owned(), subject.to_owned());
        let (id, refs) = (id.map(str::to_owned), refs.map(str::to_owned));
        let now = highwest::now_ms();
        self.db
            .call(move |c| {
                highwest::inbox::receive_reply(
                    c,
                    &highwest::inbox::Reply {
                        channel: "email",
                        from: &from,
                        to: "hello@lanebakery.example",
                        subject: &subject,
                        body: "Can you start next week?",
                        in_reply_to: None,
                        mail_id: id.as_deref(),
                        mail_refs: refs.as_deref(),
                        automated: false,
                        auto_reply: false,
                        no_auto: false,
                        at: now,
                        connection_id: None,
                        provider_id: None,
                        checked: false,
                    },
                    now,
                )?;
                Ok(c.last_insert_rowid())
            })
            .await
            .unwrap();
        self.sql_i64("SELECT max(id) FROM messages WHERE direction = 'in'")
            .await
    }

    async fn text_in(&self, body: &str) {
        let body = body.to_owned();
        let now = highwest::now_ms();
        self.db
            .call(move |c| {
                highwest::inbox::receive_reply(
                    c,
                    &highwest::inbox::Reply {
                        channel: "text",
                        from: TEXT_TO,
                        to: "+14155550100",
                        subject: "",
                        body: &body,
                        in_reply_to: None,
                        mail_id: None,
                        mail_refs: None,
                        automated: false,
                        auto_reply: false,
                        no_auto: false,
                        at: now,
                        connection_id: None,
                        provider_id: None,
                        checked: false,
                    },
                    now,
                )
            })
            .await
            .unwrap();
    }

    async fn unhandled(&self, contact: i64) -> i64 {
        self.sql_i64(&format!(
            "SELECT count(*) FROM messages WHERE contact_id = {contact} AND direction = 'in' AND handled_at IS NULL"
        ))
        .await
    }

    /// Rows already sent today, to reach a limit.
    async fn sent_today(&self, contact: Option<i64>, channel: &str, how_many: usize) {
        let contact = contact.map_or("NULL".to_owned(), |c| c.to_string());
        for _ in 0..how_many {
            self.sql(&format!(
                "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
                 VALUES ({contact}, '{channel}', 'out', 'x', 'earlier', 'sent', {now}, {now})",
                now = highwest::now_ms()
            ))
            .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_reply_threads_queues_once_settles_and_is_plain_text() {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let asked = t
        .email_in(
            "ada@example.com",
            "Your <b>quote</b>",
            Some("<abc.123@mail.example.com>"),
            Some("<root@x.example>\r\n <mid@y.example>"),
        )
        .await;
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("Email to <span class=\"mono\">ada@example.com</span>"),
        "{page}"
    );
    assert!(
        page.contains("Subject: Re: Your &lt;b&gt;quote&lt;/b&gt;"),
        "{page}"
    );
    assert!(
        !page.contains("name=\"subject\""),
        "the subject is the email's"
    );
    assert!(!page.contains("type=\"radio\""), "only email is connected");
    let typed =
        "Bcc: eve@evil.example\r\nSubject: other\r\n<script>x()</script> {first_name}\u{202e}";
    let form = filled(&page, &[("body", typed)]);
    let (status, to, answer) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert!(
        to.starts_with(&format!("/conversations/{ada}?sent=")) && to.ends_with("#latest"),
        "{to}"
    );
    assert!(fake.sends().is_empty(), "the handler only queues");
    assert_eq!(t.outbox().await, ["queued - -"]);
    assert_eq!(t.unhandled(ada).await, 0, "needs reply is cleared");
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT last_read_message_id FROM conversation_reads WHERE contact_id = {ada} AND user_email = 'member@example.com'"
        ))
        .await,
        asked
    );
    let after = t.thread("member", ada).await;
    assert!(after.contains("You emailed, waiting to send"), "{after}");
    assert!(
        after.contains("&lt;script&gt;x()") && !after.contains("<script>x()"),
        "{after}"
    );

    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let m = &fake.sends()[0]["msg"];
    assert_eq!(m["subject"], "Re: Your <b>quote</b>");
    assert_eq!(m["h:In-Reply-To"], "<abc.123@mail.example.com>");
    assert_eq!(
        m["h:References"],
        "<root@x.example> <mid@y.example> <abc.123@mail.example.com>"
    );
    assert!(m.get("h:Bcc").is_none() && m.get("bcc").is_none(), "{m}");
    assert!(
        m["text"].as_str().unwrap().starts_with(
            "Bcc: eve@evil.example\nSubject: other\n<script>x()</script> {first_name}\n\n--"
        ),
        "{m}"
    );
    assert!(t.thread("member", ada).await.contains("You emailed, sent "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_well_shaped_ids_reach_a_header_and_re_is_not_doubled() {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in(
        "ada@example.com",
        "RE: Quote\r\nBcc: eve@evil.example",
        Some("<a@b.example>\r\nBcc: <eve@evil.example>"),
        Some("<ok@x.example>\r\nBcc: eve@evil.example <two@x.example>"),
    )
    .await;
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM messages WHERE mail_id IS NOT NULL OR mail_refs IS NOT NULL"
        )
        .await,
        0
    );
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("Subject: RE: QuoteBcc: eve@evil.example"),
        "{page}"
    );
    // An email from before ids were kept: the reply goes, without the headers.
    let (status, _, answer) = t
        .post_reply("member", ada, &filled(&page, &[("body", "Yes")]))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    t.pass(highwest::now_ms()).await;
    let m = &fake.sends()[0]["msg"];
    assert_eq!(m["subject"], "RE: QuoteBcc: eve@evil.example");
    assert!(
        m.get("h:In-Reply-To").is_none() && m.get("h:References").is_none(),
        "{m}"
    );
    // Injected lines in References are dropped id by id when the Message-ID itself is good.
    t.email_in(
        "ada@example.com",
        "Quote",
        Some("<good@b.example>"),
        Some("<ok@x.example>\r\nBcc: eve@evil.example <two@x.example>"),
    )
    .await;
    assert_eq!(
        t.string("SELECT mail_refs FROM messages WHERE mail_id = '<good@b.example>'")
            .await,
        "<ok@x.example> <two@x.example>"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn providers_report_an_emails_ids_and_postmark_sends_them() {
    let fake = Fake::start().await;
    let pm = postmark(&fake);
    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("highwest:hook-pass-123")
    );
    let headers: std::collections::BTreeMap<String, String> = [
        ("content-type".to_owned(), "application/json".to_owned()),
        ("authorization".to_owned(), auth),
    ]
    .into();
    let inbound = json!({ "FromFull": { "Email": "ada@example.com" }, "To": "in@inbound.postmarkapp.com", "Subject": "Hi", "TextBody": "Yes", "MessageID": "pm-uuid", "Headers": [
        { "Name": "Message-ID", "Value": "<theirs@mail.example.com>" },
        { "Name": "References", "Value": "<root@x.example>" } ] })
    .to_string();
    let items = pm
        .read_hook(&held(&headers, inbound.as_bytes(), T0))
        .unwrap()
        .items;
    assert!(
        matches!(&items[..], [Incoming::Reply { mail_id: Some(i), mail_refs: Some(r), .. }]
            if i == "<theirs@mail.example.com>" && r == "<root@x.example>"),
        "{items:?}"
    );
    tokio::task::spawn_blocking(move || {
        use highwest::email::EmailProvider as _;
        let thread =
            em::Thread::answering("<theirs@mail.example.com>", "<root@x.example>").unwrap();
        let mut message = out("AAAAAAAAAAAAAAAAAAAAAA", "ada@example.com");
        message.thread = Some(&thread);
        pm.send(&message).unwrap();
    })
    .await
    .unwrap();
    let headers = fake.sends()[0]["msg"]["Headers"].to_string();
    assert!(
        headers.contains("In-Reply-To")
            && headers.contains("<root@x.example> <theirs@mail.example.com>"),
        "{headers}"
    );
}

#[test]
fn header_ids_are_checked_strictly() {
    for good in ["<a@b>", "<CAF+x=_y.1$z@mail.example.com>", "<x@[10.0.0.1]>"] {
        assert_eq!(em::mail_id(good), Some(good));
    }
    let long = format!("<{}@b>", "a".repeat(250));
    for bad in [
        "",
        "a@b",
        "<ab>",
        "<@b>",
        "<a@>",
        "<a@b@c>",
        "<a b@c>",
        "<a@b>\r\n",
        "<a@b>\nBcc: <c@d>",
        "<a\r@b>",
        "<a@b><c@d>",
        "<a\"@b>",
        "<a,@b>",
        "<é@b>",
        "<a@b>, <c@d>",
        long.as_str(),
    ] {
        assert_eq!(em::mail_id(bad), None, "{bad:?}");
    }
    let many: Vec<String> = (0..200)
        .map(|i| format!("<id-{i:04}@example.com>"))
        .collect();
    let thread = em::Thread::answering("<last@example.com>", &many.join(" ")).unwrap();
    assert!(thread.references.len() <= 900);
    assert!(thread.references.starts_with("<id-0000@example.com> "));
    assert!(
        thread
            .references
            .ends_with(" <id-0199@example.com> <last@example.com>")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_settles_only_what_its_page_showed() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "One", None, None).await;
    let page = t.thread("member", ada).await;
    let late = t.email_in("ada@example.com", "Two", None, None).await;
    let (status, _, answer) = t
        .post_reply("member", ada, &filled(&page, &[("body", "About one")]))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(t.unhandled(ada).await, 1);
    assert_eq!(
        t.sql_i64("SELECT id FROM messages WHERE direction = 'in' AND handled_at IS NULL")
            .await,
        late
    );
    assert!(
        t.sql_i64("SELECT last_read_message_id FROM conversation_reads")
            .await
            < late
    );
    assert_eq!(
        t.string("SELECT subject FROM messages WHERE direction = 'out'")
            .await,
        "Re: One"
    );
    // A made-up marker settles nothing.
    let page = t.thread("member", ada).await;
    let mut form = without(&filled(&page, &[("body", "Again")]), "through");
    form.push(("through", "999999".into()));
    t.post_reply("member", ada, &form).await;
    assert_eq!(t.unhandled(ada).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_from_an_earlier_page_settles_nothing_and_the_newest_page_settles_as_done_does() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let one = t.email_in("ada@example.com", "One", None, None).await;
    // Fifty later messages out push the only one in off the newest page.
    t.sql(&format!(
        "UPDATE messages SET created_at = 100, sent_at = NULL WHERE id = {one};
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50)
         INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
         SELECT {ada}, 'email', 'out', 'x', 'earlier', 'sent', 200 + i, 200 + i FROM n"
    ))
    .await;
    let newest = t.thread("member", ada).await;
    let older = href_before(&newest, ">Earlier").replace("&amp;", "&");
    let (_, _, page) = t.get(&older, Some(&t.person("member"))).await;
    assert!(
        page.contains("Can you start next week?") && !page.contains("class=\"conv-actions\""),
        "{page}"
    );
    let form = filled(&page, &[("body", "From the older page")]);
    assert!(form.contains(&("through", "0".into())), "{form:?}");
    let (status, _, answer) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(t.outgoing().await, 51);
    assert_eq!(t.unhandled(ada).await, 1);
    assert_eq!(
        filters(&t, "reply from an older page").await,
        (vec![ada], vec![ada])
    );
    // The newest page does not show it, but Done there covers it, so a reply there does too.
    let page = t.thread("member", ada).await;
    assert!(!page.contains("Can you start next week?"), "{page}");
    let form = filled(&page, &[("body", "From the newest page")]);
    assert!(form.contains(&("through", one.to_string())), "{form:?}");
    let (status, _, answer) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(t.unhandled(ada).await, 0);
    assert_eq!(
        filters(&t, "reply from the newest page").await,
        (vec![], vec![])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_filters_answer_correctly_as_a_reply_is_queued_sent_or_fails() {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let bo = t.named("bo@example.com", "Bo", highwest::now_ms()).await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    t.email_in("bo@example.com", "Hello", None, None).await;
    assert_eq!(
        filters(&t, "both wrote").await,
        (vec![ada, bo], vec![ada, bo])
    );
    let page = t.thread("member", ada).await;
    t.post_reply("member", ada, &filled(&page, &[("body", "Yes")]))
        .await;
    assert_eq!(filters(&t, "reply queued").await, (vec![bo], vec![bo]));
    t.pass(highwest::now_ms()).await;
    assert_eq!(t.outbox().await, ["sent - -"]);
    assert_eq!(filters(&t, "reply sent").await, (vec![bo], vec![bo]));
    fake.set(|f| f.send_status = 400);
    let page = t.thread("member", bo).await;
    t.post_reply("member", bo, &filled(&page, &[("body", "No")]))
        .await;
    assert_eq!(filters(&t, "second reply queued").await, (vec![], vec![]));
    t.pass(highwest::now_ms()).await;
    assert_eq!(
        t.string("SELECT state FROM messages WHERE body = 'No'")
            .await,
        "failed"
    );
    // It settled when it was queued, and comes back when it didn't go.
    assert_eq!(filters(&t, "reply failed").await, (vec![], vec![bo]));
    t.email_in("bo@example.com", "Again", None, None).await;
    assert_eq!(
        filters(&t, "wrote after the failure").await,
        (vec![bo], vec![bo])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_pages_send_settles_through_its_marker_and_sends_once() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "One", None, None).await;
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    let form = page
        .split(&format!("action=\"/contacts/{ada}/email\""))
        .nth(1)
        .unwrap();
    let after = field(form, "after").unwrap();
    let through = field(form, "through").unwrap();
    t.email_in("ada@example.com", "Two", None, None).await;
    let body = enc(&[
        ("after", after),
        ("through", through),
        ("subject", "Hi".into()),
        ("body", "Hello".into()),
    ]);
    let tok = t.person("member");
    for _ in 0..2 {
        let (status, _, answer) = t
            .post_form(
                &format!("/contacts/{ada}/email"),
                &tok,
                Some(ISS),
                Some("same-origin"),
                &body,
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    }
    assert_eq!(t.outgoing().await, 1);
    assert_eq!(t.unhandled(ada).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_sent_once_by_double_click_back_two_tabs_or_a_restart() {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "One", None, None).await;
    let first = t.thread("member", ada).await;
    let second = t.thread("member", ada).await;
    let a = filled(&first, &[("body", "On my way")]);
    let b = filled(&second, &[("body", "On my way")]);
    assert_ne!(field(&first, "once"), None, "the reply form is keyed");
    // A double click, then Back and send again.
    let (x, y) = tokio::join!(
        t.post_reply("member", ada, &a),
        t.post_reply("member", ada, &a)
    );
    let z = t.post_reply("member", ada, &a).await;
    assert_eq!((x.0, &x.1), (y.0, &y.1), "{}", y.2);
    assert_eq!((x.0, &x.1), (z.0, &z.1), "{}", z.2);
    assert_eq!(t.outgoing().await, 1);
    // The other tab, and a retry that carries no key at all, answer as the first did.
    for form in [&b, &without(&a, "once")] {
        let again = t.post_reply("member", ada, form).await;
        assert_eq!((again.0, &again.1), (x.0, &x.1), "{}", again.2);
    }
    assert_eq!(t.outgoing().await, 1);
    // Other words from an old tab are another message, and so are the same words from a new page.
    t.post_reply("member", ada, &filled(&second, &[("body", "Running late")]))
        .await;
    assert_eq!(t.outgoing().await, 2);
    let fresh = t.thread("member", ada).await;
    t.post_reply("member", ada, &filled(&fresh, &[("body", "On my way")]))
        .await;
    assert_eq!(t.outgoing().await, 3);
    t.pass(highwest::now_ms()).await;
    assert_eq!(fake.sends().len(), 3);
    // After a restart the memory of forms is gone; the message itself still answers.
    t.db.close().await;
    let restarted = setup_at(t.path.clone(), t.key.clone()).await;
    let (status, to, answer) = restarted.post_reply("member", ada, &a).await;
    assert_eq!((status, to), (x.0, x.1.clone()), "{answer}");
    assert_eq!(restarted.outgoing().await, 3);
}

// (channel, what changes after the page opened, the sentence)
const REFUSALS: &[(&str, &str, &str)] = &[
    ("email", "no_connection", "Email isn't connected"),
    ("text", "no_connection_text", "Texts aren't connected"),
    ("email", "no_address", "The email address can't be used"),
    ("email", "bad_address", "The email address can't be used"),
    ("text", "not_textable", "This number can't get texts"),
    ("email", "opted_out", "Unsubscribed from email"),
    ("text", "opted_out_text", "Opted out of texts"),
    ("text", "no_consent", "No consent to texts for this number"),
    ("text", "asked_stop", "May be asking you to stop texting"),
    ("email", "daily_limit", "Today's email limit was reached"),
    ("text", "daily_limit_text", "Today's text limit was reached"),
    ("email", "contact_limit", "Already sent 3 messages today"),
    (
        "email",
        "changed",
        "The address changed since you opened this page",
    ),
    (
        "text",
        "changed_text",
        "The number changed since you opened this page",
    ),
    ("email", "archived", "This contact is archived"),
];

/// A page opened with both ways usable, then `change`, then the post: what comes back.
async fn refused_after(channel: &str, change: &str) -> (T, Fake, i64, Vec<(&'static str, String)>) {
    let (t, fake) = mail_setup().await;
    t.texts_row().await;
    let ada = t.both_ways("ada@example.com").await;
    let page = t.thread("member", ada).await;
    let mut form = filled(
        &page,
        &[
            ("channel", channel),
            ("body", "Keep these words"),
            ("subject", "Kept subject"),
            ("seen", "1"),
        ],
    );
    match change {
        "no_connection" => t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL WHERE channel = 'email'").await,
        "no_connection_text" => t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL WHERE channel = 'text'").await,
        "no_address" => t.sql(&format!("UPDATE contacts SET email = NULL WHERE id = {ada}")).await,
        "bad_address" => {
            t.sql(&format!("UPDATE contacts SET email = 'not-an-address' WHERE id = {ada}")).await;
            form = without(&form, "to_email");
            form.push(("to_email", "not-an-address".into()));
        }
        "not_textable" => {
            t.sql(&format!("UPDATE contacts SET phone = '+442079460000' WHERE id = {ada}")).await;
            form = without(&form, "to_text");
            form.push(("to_text", "+442079460000".into()));
        }
        "opted_out" => t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'ada@example.com', 'out', 'unsubscribe', 1, 1)").await,
        "opted_out_text" => t.sql(&format!("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('text', '{TEXT_TO}', 'out', 'keyword', 1, 1)")).await,
        "no_consent" => t.sql(&format!("UPDATE contacts SET text_consent = 'none' WHERE id = {ada}")).await,
        "asked_stop" => t.text_in("please stop texting me").await,
        "daily_limit" => {
            t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')").await;
            t.sent_today(None, "email", 1).await;
        }
        "daily_limit_text" => {
            t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('text_daily_limit', '1')").await;
            t.sent_today(None, "text", 1).await;
        }
        "contact_limit" => t.sent_today(Some(ada), "email", 3).await,
        "changed" => t.sql(&format!("UPDATE contacts SET email = 'new@example.com' WHERE id = {ada}")).await,
        "changed_text" => t.sql(&format!("UPDATE contacts SET phone = '+14155550999' WHERE id = {ada}")).await,
        "archived" => t.sql(&format!("UPDATE contacts SET archived_at = 1 WHERE id = {ada}")).await,
        other => panic!("{other}"),
    }
    (t, fake, ada, form)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_refusal_is_said_in_the_thread_and_the_words_are_kept() {
    for (channel, change, sentence) in REFUSALS {
        let (t, fake, ada, form) = refused_after(channel, change).await;
        let before = t.outgoing().await;
        let (status, _, answer) = t.post_reply("member", ada, &form).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{change}: {answer}"
        );
        let shown = answer.replace("&#39;", "'").replace("&#x27;", "'");
        assert!(
            shown.contains(&format!("Not sent. {sentence}")),
            "{change}: {shown}"
        );
        assert!(
            answer.contains(">Keep these words</textarea>"),
            "{change}: {answer}"
        );
        assert_eq!(t.outgoing().await, before, "{change}");
        assert!(fake.sends().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_box_says_how_it_sends_and_a_refused_channel_is_never_swapped() {
    let (t, _fake) = mail_setup().await;
    let ada = t.both_ways("ada@example.com").await;
    // Nothing connected for texts yet: email alone, no choice to make.
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("name=\"channel\" value=\"email\"") && !page.contains("Text to "),
        "{page}"
    );
    t.texts_row().await;
    let checked = |page: &str, channel: &str| {
        page.contains(&format!("name=\"channel\" value=\"{channel}\" checked"))
    };
    // Both ways and nothing in: email.
    let page = t.thread("member", ada).await;
    assert!(
        checked(&page, "email")
            && page.contains("Text to <span class=\"mono\">(415) 555-0123</span>"),
        "{page}"
    );
    assert!(
        page.contains("name=\"subject\"")
            && page.contains("id=\"reply-count\"")
            && !page.contains("0 characters, 0 texts"),
        "{page}"
    );
    t.text_in("hello").await;
    assert!(checked(&t.thread("member", ada).await, "text"));
    t.email_in("ada@example.com", "Hi", None, None).await;
    t.sql("UPDATE messages SET created_at = created_at + 1000 WHERE channel = 'email'")
        .await;
    let page = t.thread("member", ada).await;
    assert!(checked(&page, "email"));
    // Email is refused after the page opened: neither way is picked for the person.
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'ada@example.com', 'out', 'unsubscribe', 1, 1)").await;
    let (status, _, answer) = t
        .post_reply(
            "member",
            ada,
            &filled(&page, &[("channel", "email"), ("body", "Words")]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        answer.contains("type=\"radio\" name=\"channel\" value=\"text\" required"),
        "{answer}"
    );
    assert!(
        !checked(&answer, "text")
            && !answer.contains("Email to ")
            && answer.contains("<span>Text instead</span>"),
        "{answer}"
    );
    let (status, _, answer) = t
        .post_reply(
            "member",
            ada,
            &without(&filled(&page, &[("body", "Words")]), "channel"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(answer.contains("Choose Text or Email."), "{answer}");
    assert_eq!(t.outgoing().await, 0);
    // On a fresh page: text only, with the reason email is missing.
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("name=\"channel\" value=\"text\"")
            && page.contains("Unsubscribed from email."),
        "{page}"
    );
    assert!(page.contains("maxlength=\"1600\""), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_way_to_reach_them_there_is_no_box_only_why() {
    let (t, _fake) = mail_setup().await;
    let ada = t.both_ways("ada@example.com").await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    let none = |page: String, why: &str| {
        let page = page.replace("&#39;", "'").replace("&#x27;", "'");
        assert!(
            !page.contains("/reply") && !page.contains("<textarea"),
            "{page}"
        );
        assert!(page.contains(why), "{why}: {page}");
    };
    t.sql(&format!(
        "UPDATE contacts SET email = NULL, phone = NULL WHERE id = {ada}"
    ))
    .await;
    none(
        t.thread("member", ada).await,
        "This contact has no email address or phone number.",
    );
    t.sql(&format!(
        "UPDATE contacts SET phone = '{TEXT_TO}' WHERE id = {ada}"
    ))
    .await;
    none(
        t.thread("member", ada).await,
        "Texts aren't connected. An admin can connect them in Settings.",
    );
    t.sql(&format!(
        "UPDATE contacts SET email = 'ada@example.com', phone = NULL WHERE id = {ada}"
    ))
    .await;
    t.sent_today(Some(ada), "email", 3).await;
    none(
        t.thread("member", ada).await,
        "Already sent 3 messages today.",
    );
    // Stopped both ways for one reason: said once.
    t.sql(&format!(
        "UPDATE contacts SET phone = '{TEXT_TO}' WHERE id = {ada}"
    ))
    .await;
    t.texts_row().await;
    let page = t.thread("member", ada).await;
    assert_eq!(
        page.matches("Already sent 3 messages today.").count(),
        1,
        "{page}"
    );
    t.sql(&format!(
        "UPDATE contacts SET phone = NULL WHERE id = {ada}"
    ))
    .await;
    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL")
        .await;
    none(
        t.thread("member", ada).await,
        "Connect email or texts in Settings to reply.",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_members_and_admins_get_the_box_or_may_post_and_never_from_another_site() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    for role in ["member", "admin"] {
        let page = t.thread(role, ada).await;
        assert!(
            page.contains("/reply") && page.contains("Send reply"),
            "{role}"
        );
    }
    let page = t.thread("viewer", ada).await;
    assert!(
        !page.contains("/reply") && !page.contains("<textarea"),
        "{page}"
    );
    let form = filled(&t.thread("member", ada).await, &[("body", "Hello")]);
    let (status, _, _) = t.post_reply("viewer", ada, &form).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let tok = t.person("member");
    for (origin, site) in [
        ("https://evil.example", "cross-site"),
        ("http://other.localhost:48480", "same-site"),
    ] {
        let (status, _, _) = t
            .post_form(
                &format!("/conversations/{ada}/reply"),
                &tok,
                Some(origin),
                Some(site),
                &enc(&form),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert_eq!(t.outgoing().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_limits_hold_at_their_edges_and_a_huge_paste_is_inert() {
    let (t, _fake) = mail_setup().await;
    t.texts_row().await;
    let ada = t.both_ways("ada@example.com").await;
    let page = t.thread("member", ada).await;
    let long = |n: usize| "a".repeat(n);
    for (channel, subject, body, why) in [
        (
            "email",
            long(1),
            long(10_001),
            "Write a message under 10,000 characters.",
        ),
        (
            "email",
            long(1),
            long(60_000),
            "Write a message under 10,000 characters.",
        ),
        ("email", long(1), "  ".into(), "Write a message."),
        (
            "email",
            long(201),
            long(1),
            "Add a subject under 200 characters.",
        ),
        ("email", String::new(), long(1), "Add a subject."),
        (
            "text",
            String::new(),
            long(1601),
            "Write a text under 1,600 characters.",
        ),
        (
            "text",
            String::new(),
            "😀".repeat(700),
            "Keep it to 10 texts or fewer.",
        ),
    ] {
        let form = filled(
            &page,
            &[
                ("channel", channel),
                ("subject", &subject),
                ("body", &body),
                ("seen", "1"),
            ],
        );
        let (status, _, answer) = t.post_reply("member", ada, &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        assert!(answer.contains(why), "{why}");
        assert!(answer.contains(&format!(">{body}</textarea>")), "{why}");
    }
    let form = filled(
        &page,
        &[
            ("channel", "email"),
            ("subject", "x"),
            ("body", &long(70_000)),
        ],
    );
    assert_eq!(
        t.post_reply("member", ada, &form).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(t.outgoing().await, 0);
    for (channel, subject, body) in [
        ("email", long(200), long(10_000)),
        ("text", String::new(), long(1530)),
    ] {
        let form = filled(
            &page,
            &[
                ("channel", channel),
                ("subject", &subject),
                ("body", &body),
                ("seen", "1"),
            ],
        );
        let (status, _, answer) = t.post_reply("member", ada, &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{channel}: {answer}");
    }
    let page = t.thread("member", ada).await;
    let form = filled(
        &page,
        &[
            ("channel", "email"),
            ("subject", "Hi\r\nBcc: eve@evil.example"),
            ("body", "x"),
        ],
    );
    assert_eq!(
        t.post_reply("member", ada, &form).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.string("SELECT subject FROM messages WHERE body = 'x'")
            .await,
        "Hi Bcc: eve@evil.example"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_shows_its_length_before_it_goes_without_scripts() {
    let (t, fake) = texts::text_setup("twilio").await;
    let ada = t.both_ways("ada@example.com").await;
    t.text_in("are you open?").await;
    let page = t.thread("member", ada).await;
    let form = filled(&page, &[("channel", "text"), ("body", "Yes, until five")]);
    let (status, _, confirm) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::OK, "{confirm}");
    assert!(
        confirm.contains("Send this text?") && confirm.contains("15 characters, 1 text"),
        "{confirm}"
    );
    assert!(
        confirm.contains(TEXT_TO) && confirm.contains(">Cancel</a>"),
        "{confirm}"
    );
    assert!(
        confirm.contains(&format!("href=\"/conversations/{ada}\"")),
        "{confirm}"
    );
    assert_eq!(
        t.outgoing().await,
        0,
        "nothing goes before the length was seen"
    );
    assert_ne!(field(&confirm, "once"), None, "the confirm form is keyed");
    let send = filled(&confirm, &[("body", "Yes, until five")]);
    assert_eq!(field(&confirm, "after"), field(&page, "after"));
    // The saved draft of a signed-out post carries what the page had shown.
    assert!(
        confirm.contains("name=\"after\"") && confirm.contains("data-keep"),
        "{confirm}"
    );
    let (a, b) = tokio::join!(
        t.post_reply("member", ada, &send),
        t.post_reply("member", ada, &send)
    );
    assert_eq!((a.0, a.1.clone()), (b.0, b.1), "{}", a.2);
    assert_eq!(a.0, StatusCode::SEE_OTHER, "{}", a.2);
    assert_eq!(t.outgoing().await, 1);
    assert_eq!(t.unhandled(ada).await, 0);
    assert!(fake.sends().is_empty(), "the handler only queues");
    assert!(
        t.thread("member", ada)
            .await
            .contains("You texted, waiting to send")
    );
    t.pass(highwest::now_ms()).await;
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_scripts_a_number_changed_since_the_box_opened_is_refused_at_send() {
    let (t, fake) = texts::text_setup("twilio").await;
    let ada = t.both_ways("ada@example.com").await;
    let page = t.thread("member", ada).await;
    let form = filled(&page, &[("channel", "text"), ("body", "Yes, until five")]);
    // The number changes, consent and all, before the box's Send reaches the confirm page.
    t.sql(&format!(
        "UPDATE contacts SET phone = '+14155550999', text_consent_phone = '+14155550999' WHERE id = {ada}"
    ))
    .await;
    let (status, _, confirm) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::OK, "{confirm}");
    assert!(confirm.contains("(415) 555-0999"), "{confirm}");
    assert_eq!(field(&confirm, "to_text").as_deref(), Some(TEXT_TO));
    let send = filled(&confirm, &[("body", "Yes, until five")]);
    let (status, _, answer) = t.post_reply("member", ada, &send).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    assert!(
        answer.contains("Not sent. The number changed since you opened this page"),
        "{answer}"
    );
    assert_eq!(t.outgoing().await, 0);
    // The box that answer drew names the new number, and goes through.
    let form = filled(&answer, &[("channel", "text"), ("body", "Yes, until five")]);
    let (_, _, confirm) = t.post_reply("member", ada, &form).await;
    let send = filled(&confirm, &[("body", "Yes, until five")]);
    let (status, _, answer) = t.post_reply("member", ada, &send).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(t.outgoing().await, 1);
    assert!(fake.sends().is_empty(), "the handler only queues");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_reply_says_so_and_can_be_written_again_and_an_unconfirmed_one_links_to_send_again()
 {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    let old = t.thread("member", ada).await;
    t.post_reply("member", ada, &filled(&old, &[("body", "Hello")]))
        .await;
    t.sql("UPDATE messages SET state = 'failed', error_code = 'bounced' WHERE direction = 'out'")
        .await;
    let page = t.thread("member", ada).await;
    assert!(page.contains("You emailed, not sent: it bounced"), "{page}");
    // The tab that never saw the failure does not send again; the page that shows it does.
    t.post_reply(
        "member",
        ada,
        &without(&filled(&old, &[("body", "Hello")]), "once"),
    )
    .await;
    assert_eq!(t.outgoing().await, 1);
    t.post_reply("member", ada, &filled(&page, &[("body", "Hello")]))
        .await;
    assert_eq!(t.outgoing().await, 2);
    t.sql("UPDATE messages SET state = 'unconfirmed' WHERE state = 'queued'")
        .await;
    let id = t
        .sql_i64("SELECT id FROM messages WHERE state = 'unconfirmed'")
        .await;
    let link = format!("href=\"/messages/{id}\">Send again or skip</a>");
    assert!(t.thread("member", ada).await.contains(&link));
    assert!(!t.thread("viewer", ada).await.contains(&link));
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_held_by_exactly_what_holds_a_contact_page_send() {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    // Outside sending hours and under the restore pause a person's message still goes.
    t.sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-00:01');
           INSERT OR REPLACE INTO settings (key, value) VALUES ('paused_after_restore', '1')",
    )
    .await;
    let page = t.thread("member", ada).await;
    t.post_reply("member", ada, &filled(&page, &[("body", "From the box")]))
        .await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "From the contact page")],
    )
    .await;
    t.pass(highwest::now_ms()).await;
    assert_eq!(fake.sends().len(), 2);
    // And the start-up catch-up holds both.
    t.sql("UPDATE settings SET value = '0' WHERE key = 'email_backstop_caught_up_at'; INSERT OR IGNORE INTO settings (key, value) VALUES ('email_backstop_caught_up_at', '0')").await;
    let page = t.thread("member", ada).await;
    t.post_reply("member", ada, &filled(&page, &[("body", "Held")]))
        .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert_eq!(fake.sends().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_threaded_only_under_the_contacts_own_email_at_the_same_address() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.email_in(
        "ada@example.com",
        "Ada quote",
        Some("<ada@mail.example>"),
        None,
    )
    .await;
    let bos = t
        .email_in(
            "bo@example.com",
            "Bo secret",
            Some("<bo@mail.example>"),
            None,
        )
        .await;
    // Naming another contact's email takes neither its subject nor its ids.
    let page = t.thread("member", ada).await;
    let mut form = without(
        &filled(&page, &[("body", "Hi"), ("subject", "Mine")]),
        "answers",
    );
    form.push(("answers", bos.to_string()));
    let (status, _, answer) = t.post_reply("member", ada, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(
        t.string("SELECT subject FROM messages WHERE body = 'Hi'")
            .await,
        "Mine"
    );
    t.pass(highwest::now_ms()).await;
    assert!(fake.sends()[0]["msg"].get("h:In-Reply-To").is_none());
    // A reply waiting to be sent again after the address changed leaves the old thread behind.
    let page = t.thread("member", bo).await;
    t.post_reply("member", bo, &filled(&page, &[("body", "Yes")]))
        .await;
    t.sql(&format!(
        "UPDATE messages SET state = 'unconfirmed' WHERE body = 'Yes';
         UPDATE contacts SET email = 'bo@new.example' WHERE id = {bo}"
    ))
    .await;
    let id = t
        .sql_i64("SELECT id FROM messages WHERE body = 'Yes'")
        .await;
    let (status, _, answer) = t
        .email_post(
            &format!("/messages/{id}/send"),
            "member",
            &[("seen", &t.seen(id).await)],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    t.pass(highwest::now_ms()).await;
    let m = &fake.sends()[1]["msg"];
    assert_eq!(m["to"], "bo@new.example");
    assert!(
        m.get("h:In-Reply-To").is_none() && m.get("h:References").is_none(),
        "{m}"
    );
    // And the box no longer answers an email from the old address.
    let page = t.thread("member", bo).await;
    assert!(
        page.contains("name=\"subject\"") && field(&page, "answers").is_none(),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_persons_same_words_are_their_own_message() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_in("ada@example.com", "Hi", None, None).await;
    let page = t.thread("member", ada).await;
    let form = filled(&page, &[("body", "Thanks")]);
    t.post_reply("member", ada, &form).await;
    t.post_reply("admin", ada, &form).await;
    assert_eq!(t.outgoing().await, 2);
}

/// Serves seeded reply-box screens on 0.0.0.0:48490 for `SCREENS_SECS` seconds: live threads,
/// and each refusal as it came back at `/shot/<name>`. Not a check: run it on purpose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_reply() {
    let mut shots = std::collections::HashMap::new();
    for (channel, change, _) in REFUSALS {
        let (t, _fake, ada, form) = refused_after(channel, change).await;
        let (_, _, page) = t.post_reply("member", ada, &form).await;
        shots.insert(format!("refused-{change}"), page);
    }
    let (t, _fake) = mail_setup().await;
    t.texts_row().await;
    t.sql("UPDATE settings SET value = 'America/New_York' WHERE key = 'time_zone';
           INSERT OR REPLACE INTO staff (email, name, last_seen_at) VALUES ('member@example.com', 'Max Lane', 1)")
        .await;
    let now = highwest::now_ms();
    let ada = t.both_ways("ada.reyes@example.com").await;
    t.email_in(
        "ada.reyes@example.com",
        "Final kitchen quote",
        Some("<q@mail.example>"),
        None,
    )
    .await;
    let bo = t.named("bo.okafor@example.com", "Bo", now).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '+14155550124', text_consent = 'yes', text_consent_phone = '+14155550124', text_consent_at = 1 WHERE id = {bo};
         INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, body, state, author, created_at)
         VALUES ({bo}, 'text', 'in', '+14155550124', '+14155550100', 'Are we still on for Thursday?', 'received', 'provider', {now})"
    ))
    .await;
    let cy = t.named("cy.park@example.com", "Cy", now).await;
    t.email_in("cy.park@example.com", "Stop", None, None).await;
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'cy.park@example.com', 'out', 'unsubscribe', 1, 1)")
        .await;
    let dee = t.named("dee.lane@example.com", "Dee", now).await;
    t.email_in("dee.lane@example.com", "Order", None, None)
        .await;
    for (body, state) in [
        ("The first try.", "failed"),
        ("We may have sent this.", "unconfirmed"),
        ("Your order is ready on Friday.", "queued"),
    ] {
        let page = t.thread("member", dee).await;
        let (status, _, answer) = t
            .post_reply("member", dee, &filled(&page, &[("body", body)]))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
        t.sql(&format!(
            "UPDATE messages SET state = '{state}', error_code = CASE WHEN '{state}' = 'failed' THEN 'bounced' END,
               created_at = created_at - CASE '{state}' WHEN 'failed' THEN 2000 WHEN 'unconfirmed' THEN 1000 ELSE 0 END
             WHERE body = '{body}'"
        ))
        .await;
    }
    let page = t.thread("member", bo).await;
    let (_, _, confirm) = t
        .post_reply(
            "member",
            bo,
            &filled(
                &page,
                &[
                    ("channel", "text"),
                    ("body", "Yes, Thursday at ten still works. See you then."),
                ],
            ),
        )
        .await;
    shots.insert("confirm".into(), confirm);
    let page = t.thread("member", ada).await;
    let (_, _, long) = t
        .post_reply(
            "member",
            ada,
            &filled(
                &page,
                &[
                    ("channel", "text"),
                    ("body", &"😀".repeat(700)),
                    ("seen", "1"),
                ],
            ),
        )
        .await;
    shots.insert("too-many-texts".into(), long);
    println!("ada {ada} bo {bo} cy {cy} dee {dee}");
    let app = t.app.clone();
    let signer = t.key.clone();
    let shots = Arc::new(shots);
    let proxy = Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer, shots) = (app.clone(), signer.clone(), shots.clone());
        async move {
            use axum::response::IntoResponse;
            if let Some(name) = req.uri().path().strip_prefix("/shot/") {
                let page = shots.get(name).cloned().unwrap_or_default();
                return axum::response::Html(page).into_response();
            }
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("member"));
            let h = req.headers_mut();
            h.insert("x-tent-identity", tok.parse().unwrap());
            if h.contains_key(header::ORIGIN) {
                h.insert(header::ORIGIN, ISS.parse().unwrap());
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
