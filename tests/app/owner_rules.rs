//! A typed answer past the contact's daily limit, and deleting forms that published workflows
//! start from.

use super::once::filled;
use super::*;

const LIMIT: &str = "Already sent 3 messages today";
const TEXT_TO: &str = "+14155550123";

impl T {
    /// A message in from the contact, received `ago` ago, from a sender the provider vouched
    /// for or not.
    async fn wrote(&self, channel: &'static str, ago: i64, checked: bool) {
        self.received(channel, ago, checked, (false, false)).await;
    }

    /// `wrote`, saying too whether the mail is marked automated and whether it is an auto-reply.
    async fn received(
        &self,
        channel: &'static str,
        ago: i64,
        checked: bool,
        (automated, auto_reply): (bool, bool),
    ) {
        let now = highwest::now_ms();
        self.db
            .call(move |c| {
                let from = if channel == "text" {
                    TEXT_TO
                } else {
                    "ada@example.com"
                };
                highwest::inbox::receive_reply(
                    c,
                    &highwest::inbox::Reply {
                        channel,
                        from,
                        to: "shop@example.com",
                        subject: "",
                        body: "One more question",
                        in_reply_to: None,
                        mail_id: None,
                        mail_refs: None,
                        at: now - ago,
                        connection_id: None,
                        provider_id: None,
                        checked,
                        automated,
                        auto_reply,
                        no_auto: false,
                    },
                    now,
                )
            })
            .await
            .unwrap();
    }

    /// `how_many` messages that went to the contact an hour ago.
    async fn already(&self, contact: i64, how_many: usize) {
        let at = highwest::now_ms() - 3_600_000;
        for _ in 0..how_many {
            self.sql(&format!(
                "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
                 VALUES ({contact}, 'email', 'out', 'ada@example.com', 'earlier', 'sent', {at}, {at})"
            ))
            .await;
        }
    }

    /// Whether the conversation and the contact page offer to write on `channel`; the two
    /// always agree.
    async fn offers(&self, contact: i64, channel: &str) -> bool {
        let thread = self
            .page_of_admin(&format!("/conversations/{contact}"))
            .await;
        let page = self.page_of_admin(&format!("/contacts/{contact}")).await;
        let in_thread = thread.contains(&format!("name=\"to_{channel}\""));
        let on_contact = page.contains(&format!("action=\"/contacts/{contact}/{channel}\""));
        assert_eq!(in_thread, on_contact, "{channel}: {thread}\n{page}");
        in_thread
    }

    /// A reply typed in the conversation's box, from the page as it is now.
    async fn types(&self, contact: i64, channel: &str) -> (StatusCode, String) {
        let page = self
            .page_of_admin(&format!("/conversations/{contact}"))
            .await;
        let reply = format!("/conversations/{contact}/reply");
        // A box that is no longer offered is posted as a page opened earlier would.
        let to = if channel == "text" {
            ("to_text", TEXT_TO)
        } else {
            ("to_email", "ada@example.com")
        };
        let typed = [
            ("channel", channel),
            ("subject", "Re"),
            ("body", "Yes, we can"),
            ("seen", "1"),
            to,
        ];
        let body = if page.contains(&reply) {
            filled(&page, &reply, &typed)
        } else {
            // Nothing newer than this page, so the same words are not taken for a second click.
            let mut all = vec![("after", "999999"), ("through", "0")];
            all.extend(typed);
            form_body(&all)
        };
        let (status, _, page) = self.submit("member", &reply, &body).await;
        (status, page)
    }

    /// An email typed in the contact page's composer.
    async fn composes(&self, contact: i64, body: &str) -> (StatusCode, String) {
        let (status, _, page) = self
            .email_post(
                &format!("/contacts/{contact}/email"),
                "member",
                &[("subject", "Hi"), ("body", body)],
            )
            .await;
        (status, page)
    }

    async fn last_out(&self) -> String {
        self.outbox().await.pop().unwrap()
    }
}

async fn at_the_limit() -> (T, Fake, i64) {
    let (t, fake) = mail_setup().await;
    t.texts_row().await;
    let ada = t.both_ways("ada@example.com").await;
    t.already(ada, 3).await;
    (t, fake, ada)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typed_answer_passes_the_daily_limit_once_for_each_time_the_customer_writes() {
    let (t, fake, ada) = at_the_limit().await;
    assert!(!t.offers(ada, "email").await && !t.offers(ada, "text").await);
    let page = t.page_of_admin(&format!("/contacts/{ada}")).await;
    assert!(page.contains(LIMIT), "{page}");

    t.wrote("email", 0, true).await;
    assert!(t.offers(ada, "email").await);
    // Only on the channel they wrote on.
    assert!(!t.offers(ada, "text").await);
    let (status, page) = t.types(ada, "text").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains(&format!("Not sent. {LIMIT}")), "{page}");

    let (status, page) = t.types(ada, "email").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    // One answer: the second is refused while the first has yet to go, and after.
    assert!(!t.offers(ada, "email").await);
    let (status, page) = t.composes(ada, "And another thing").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains(&format!("Not sent. {LIMIT}")), "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(t.last_out().await, "sent - -");
    assert!(!t.offers(ada, "email").await);

    // They write again: the contact page's composer takes one.
    tokio::time::sleep(Duration::from_millis(5)).await;
    t.wrote("email", 0, true).await;
    assert!(t.offers(ada, "email").await);
    let (status, page) = t.composes(ada, "Glad to").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(fake.sends().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_reply_is_not_the_customer_writing_back() {
    let (t, _fake, ada) = at_the_limit().await;
    let on = |trigger: Value, nodes: Value| json!({ "v": 2, "triggers": [trigger], "start": "a", "nodes": nodes });
    let tagged = json!({ "type": "tag_added", "tag": "go" });
    let note = json!({ "type": "add_note", "body": "n", "next": null });
    // Waits for a reply; stops on one; starts from one.
    t.live_workflow(on(
        tagged.clone(),
        json!({ "a": { "type": "wait", "reply": { "days": 7 }, "replied": "n", "next": null },
            "n": note }),
    ))
    .await;
    t.live_workflow(on(
        tagged,
        json!({ "a": { "type": "wait", "for": { "days": 7 }, "next": null } }),
    ))
    .await;
    t.live_workflow(on(
        json!({ "type": "contact_replied" }),
        json!({ "a": note }),
    ))
    .await;
    t.tag_at(ada, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    let runs = "SELECT group_concat(state, ' ') FROM (SELECT state FROM runs ORDER BY workflow_id)";
    let replied = "SELECT count(*) FROM events WHERE type = 'contact_replied'";
    assert_eq!(t.sql_text(runs).await, "waiting waiting");

    t.received("email", 0, true, (true, true)).await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.sql_text(runs).await, "waiting waiting");
    assert_eq!(t.sql_i64(replied).await, 0);
    assert!(!t.offers(ada, "email").await);
    assert_eq!(
        t.types(ada, "email").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // It may be a person's mail with the mark: it still waits on Needs reply and on Today.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_activity WHERE reply_id > 0")
            .await,
        1
    );
    assert!(
        t.page_of_admin("/today")
            .await
            .contains("One more question")
    );

    // List or shared-address mail is marked automated but is the customer writing back.
    t.received("email", 0, true, (true, false)).await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.sql_text(runs).await, "done stopped done");
    assert_eq!(t.sql_i64(replied).await, 1);
    assert!(t.offers(ada, "email").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_opens_no_answer_past_the_limit() {
    let (t, _fake, ada) = at_the_limit().await;
    // A sender the provider didn't vouch for.
    t.wrote("email", 0, false).await;
    assert!(!t.offers(ada, "email").await);
    // A message they sent before ours went, handed over only now.
    t.wrote("email", 2 * 3_600_000, true).await;
    assert!(!t.offers(ada, "email").await);
    // A provider whose clock runs ahead still opens only one.
    t.wrote("email", -3_600_000, true).await;
    assert_eq!(t.types(ada, "email").await.0, StatusCode::SEE_OTHER);
    assert_eq!(
        t.types(ada, "email").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Something else reaches them before the answer goes: it is not sent after all.
    let (t, fake, ada) = at_the_limit().await;
    t.wrote("email", 1_000, true).await;
    assert_eq!(t.types(ada, "email").await.0, StatusCode::SEE_OTHER);
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at, sent_at)
         VALUES ({ada}, 'email', 'out', 'ada@example.com', 'x', 'sent', {now}, {now})",
        now = highwest::now_ms()
    ))
    .await;
    t.pass(highwest::now_ms()).await;
    assert_eq!(t.last_out().await, "sent - -");
    assert!(
        t.outbox()
            .await
            .contains(&"failed - contact_limit".to_owned()),
        "{:?}",
        t.outbox().await
    );
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_limit_still_holds_for_everyone_else_and_every_other_check_still_decides() {
    let (t, fake) = mail_setup().await;
    let ada = t.both_ways("ada@example.com").await;
    t.already(ada, 2).await;
    t.wrote("email", 1_000, true).await;
    assert_eq!(t.types(ada, "email").await.0, StatusCode::SEE_OTHER);
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    // The typed answer counts: a workflow's message after it is the fourth, whoever wrote last.
    t.wrote("email", -1_000, true).await;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    t.tag_at(ada, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.last_out().await, "queued - -");
    // Waiting to go, it takes nothing from the person owed an answer.
    let page = t.page_of_admin(&format!("/contacts/{ada}")).await;
    assert!(page.contains("Send email"), "{page}");
    t.pass(highwest::now_ms()).await;
    // Put off until the first of the three is a day old, not lost.
    assert_eq!(t.last_out().await, "queued - -");
    let due = t
        .sql_i64("SELECT due_at FROM messages ORDER BY id DESC LIMIT 1")
        .await;
    assert!(due > highwest::now_ms() + 60_000, "{due}");

    // An agent's draft, approved by a person, is still capped.
    t.tool_ok(
        "draft_message",
        json!({ "contactId": ada, "channel": "email", "subject": "Hi", "body": "From an agent" }),
    )
    .await;
    let id = t.sql_i64("SELECT max(id) FROM messages").await;
    let seen = t.seen(id).await;
    let (status, to) = t
        .page_post(
            &format!("/messages/{id}/send"),
            "member",
            &format!("seen={seen}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    t.pass(highwest::now_ms()).await;
    assert_eq!(t.last_out().await, "failed agent contact_limit");
    assert_eq!(fake.sends().len(), 1);

    // The app's own daily limit, and an opt-out, still stop a typed answer.
    assert!(
        t.page_of_admin(&format!("/contacts/{ada}"))
            .await
            .contains("Send email")
    );
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')")
        .await;
    let (status, page) = t.composes(ada, "Over the app's limit").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Not sent. Today&#39;s email limit was reached")
            || page.contains("Not sent. Today's email limit was reached"),
        "{page}"
    );
    t.sql("DELETE FROM settings WHERE key = 'email_daily_limit'")
        .await;
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'ada@example.com', 'out', 'unsubscribe', 1, 1)").await;
    let before = t.outbox().await;
    let (status, page) = t.composes(ada, "After they left").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Unsubscribed from email"), "{page}");
    assert_eq!(t.outbox().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_what_a_person_typed_just_now_is_let_through() {
    let (t, fake, ada) = at_the_limit().await;
    t.wrote("email", 1_000, true).await;
    // The same send under an agent's name.
    let refused =
        t.db.call(move |c| {
            let shown = highwest::send::Shown::default();
            let actor = "agent:a1:max@example.com";
            highwest::send::queue_person(
                c,
                "email",
                ada,
                Some("Hi"),
                "x",
                actor,
                &shown,
                highwest::now_ms(),
            )
        })
        .await
        .unwrap();
    assert_eq!(refused, Err(highwest::send::Refusal::ContactLimit));

    // A typed answer a restore parked, then approved on Today, is capped like any approval.
    assert_eq!(t.types(ada, "email").await.0, StatusCode::SEE_OTHER);
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, highwest::now_ms()))
        .await
        .unwrap();
    let id = t.sql_i64("SELECT max(id) FROM messages").await;
    let seen = t.seen(id).await;
    let (status, to) = t
        .page_post(
            &format!("/messages/{id}/send"),
            "member",
            &format!("seen={seen}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    t.pass(highwest::now_ms()).await;
    assert_eq!(t.last_out().await, "failed restore contact_limit");
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_owed_an_answer_waits_only_for_the_apps_own_limit() {
    let (t, _fake, ada) = at_the_limit().await;
    let now = highwest::now_ms();
    let older = now - 5 * 3_600_000;
    t.sql(&format!(
        "INSERT INTO messages (channel, direction, to_addr, body, state, created_at, sent_at)
         VALUES ('email', 'out', 'x', 'x', 'sent', {older}, {older})"
    ))
    .await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '4')")
        .await;
    let lifts = async || {
        t.db.call(move |c| {
            let contact = db::contact(c, ada)?.unwrap();
            let zone = db::setting(c, "time_zone")?.unwrap();
            let reach = highwest::send::reach(c, "email", &contact, now)?;
            let highwest::send::Reach::Limited(note) = reach else {
                panic!("not limited");
            };
            Ok((note, zone))
        })
        .await
        .unwrap()
    };
    let at = |sent: i64, zone: &str| {
        highwest::time::moment_label((sent + 24 * 3_600_000 + 59_999) / 60_000 * 60_000, zone)
    };
    // Nobody wrote: the contact's own limit lifts last.
    let (note, zone) = lifts().await;
    let theirs = t
        .sql_i64("SELECT min(sent_at) FROM messages WHERE contact_id IS NOT NULL")
        .await;
    assert!(note.ends_with(&format!("{}.", at(theirs, &zone))), "{note}");
    // They wrote: only the app's limit is left to wait for.
    t.wrote("email", 0, true).await;
    let (note, zone) = lifts().await;
    assert!(note.ends_with(&format!("{}.", at(older, &zone))), "{note}");
}

/// `typed_refusal` lets a person's answer through on `ContactLimit` alone, which skips nothing
/// only while that is the last thing `refusal` checks.
#[test]
fn the_contacts_daily_limit_is_the_last_check_in_refusal() {
    let source = include_str!("../../src/send.rs");
    let (_, from) = source.split_once("pub fn refusal(").unwrap();
    let (body, _) = from.split_once("\n}\n").unwrap();
    let (_, after) = body.split_once("Refusal::ContactLimit").unwrap();
    assert_eq!(
        after.split_whitespace().collect::<String>(),
        "));}}Ok(None)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_past_the_limit_still_meets_every_earlier_refusal() {
    use highwest::send::Refusal;
    let (t, _fake, ada) = at_the_limit().await;
    t.wrote("text", 0, true).await;
    let stops = async || {
        t.db.call(move |c| {
            let now = highwest::now_ms();
            highwest::send::typed_refusal(c, "text", ada, TEXT_TO, None, now)
        })
        .await
        .unwrap()
    };
    assert_eq!(stops().await, None);
    // Each is added on top of the one before and is checked ahead of it.
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('text_daily_limit', '1')")
        .await;
    t.sql(&format!(
        "INSERT INTO messages (channel, direction, to_addr, body, state, created_at, sent_at)
         VALUES ('text', 'out', 'x', 'x', 'sent', {now}, {now})",
        now = highwest::now_ms() - 3_600_000
    ))
    .await;
    assert_eq!(stops().await, Some(Refusal::DailyLimit));
    t.sql("UPDATE messages SET flag = 'asked_stop' WHERE channel = 'text' AND direction = 'in'")
        .await;
    assert_eq!(stops().await, Some(Refusal::AskedStop));
    t.sql(&format!(
        "UPDATE contacts SET text_consent_phone = '+14155550199' WHERE id = {ada}"
    ))
    .await;
    assert_eq!(stops().await, Some(Refusal::NoConsent));
    t.sql(&format!(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         VALUES ('text', '{TEXT_TO}', 'out', 'unsubscribe', 1, 1)"
    ))
    .await;
    assert_eq!(stops().await, Some(Refusal::OptedOut));
    // No provider connected comes before any of them.
    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL WHERE channel = 'text'")
        .await;
    let refused =
        t.db.call(move |c| {
            let shown = highwest::send::Shown::default();
            let actor = "person:member@example.com";
            let now = highwest::now_ms();
            highwest::send::queue_person(c, "text", ada, None, "x", actor, &shown, now)
        })
        .await
        .unwrap();
    assert_eq!(refused, Err(Refusal::NoConnection));
}

// ---- Deleting forms -------------------------------------------------------------------------

fn from_form(form: Option<i64>) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": form }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "lead", "next": null } } })
}

const GONE: &str = "A form that starts this workflow was deleted";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_a_published_workflow_starts_from_cannot_be_deleted() {
    let t = setup().await;
    let (used, key) = t.form_at("Quote request").await;
    let (spare, _) = t.form_at("Spare").await;
    let flow = t.live_workflow(from_form(Some(used))).await;
    // Neither "any form" nor a draft nobody published holds a form.
    t.live_workflow(from_form(None)).await;
    t.db.call(move |c| engine::create(c, "Draft only", &from_form(Some(spare)), ADMIN, T0))
        .await
        .unwrap();

    let delete = format!("/settings/forms/{used}/delete");
    let link = format!("<a href=\"/workflows/{flow}\">Test</a>");
    let kept = "SELECT count(*) FROM forms WHERE removed_at IS NULL";
    // Off or on, it is published.
    for state in ["on", "off"] {
        t.sql(&format!(
            "UPDATE workflows SET state = '{state}' WHERE id = {flow}"
        ))
        .await;
        let page = t.page_of_admin(&delete).await;
        assert!(
            page.contains(&link) && !page.contains(">Delete form</button>"),
            "{page}"
        );
        let (status, page) = t.page_post(&delete, "admin", "").await;
        assert_eq!(status, StatusCode::CONFLICT, "{page}");
        assert!(page.contains(&link), "{page}");
        assert_eq!(t.sql_i64(kept).await, 2);
    }

    let spare_delete = format!("/settings/forms/{spare}/delete");
    assert!(
        t.page_of_admin(&spare_delete)
            .await
            .contains(">Delete form</button>")
    );
    assert_eq!(t.sql_i64(kept).await, 2, "looking deletes nothing");
    assert_eq!(
        t.page_post(&spare_delete, "member", "").await.0,
        StatusCode::FORBIDDEN
    );
    let (status, to) = t.page_post(&spare_delete, "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/forms?saved=deleted")
    );
    assert_eq!(t.sql_i64(kept).await, 1);

    // Publish without it, and it goes: the answers it took and its wording stay, its address
    // takes nothing more, and no workflow can name it again.
    t.edit_form(used, &[], Some("Text me."), true).await;
    t.start_now().await;
    let mut w = Strangers::new();
    w.form(
        &key,
        highwest::now_ms() - 2_000,
        &[("name", "Ada"), ("email", "ada@example.com")],
    );
    w.arrive(&t).await;
    t.db.call(move |c| {
        engine::save_draft(c, flow, None, &from_form(None), ADMIN, T0)?;
        engine::publish(c, flow, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        t.page_post(&delete, "admin", "").await.0,
        StatusCode::SEE_OTHER
    );
    let list = t.page_of_admin("/settings/forms").await;
    assert!(!list.contains("Contact us"), "{list}");
    let (status, _, _) = t
        .get(
            &format!("/settings/forms/{used}/snippet"),
            Some(&t.person("admin")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    w.form(
        &key,
        highwest::now_ms() - 1_000,
        &[("name", "Bo"), ("email", "bo@example.com")],
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM submissions WHERE contact_id IS NOT NULL")
            .await,
        1
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM form_consents").await, 1);
    let problems =
        t.db.call(move |c| engine::validate(c, &from_form(Some(used))))
            .await
            .unwrap();
    assert_eq!(
        problems,
        [("trigger".to_owned(), "That form doesn't exist.")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_workflow_whose_form_is_already_gone_says_so() {
    let t = setup().await;
    let (form, _) = t.form_at("Quote request").await;
    let (other, _) = t.form_at("Other").await;
    let lost = t.live_workflow(from_form(Some(form))).await;
    let fine = t.live_workflow(from_form(Some(other))).await;
    let any = t.live_workflow(from_form(None)).await;
    let warns = format!("href=\"/workflows/{lost}\">Open workflow");
    assert!(
        !t.page_of_admin("/today")
            .await
            .contains("form that was deleted")
    );
    t.sql(&format!(
        "UPDATE forms SET removed_at = 1 WHERE id = {form}"
    ))
    .await;
    let today = t.page_of_admin("/today").await;
    assert!(
        today.contains("Test starts from a form that was deleted.") && today.contains(&warns),
        "{today}"
    );
    assert!(
        !today.contains(&format!("href=\"/workflows/{fine}\"")),
        "{today}"
    );
    assert!(
        !today.contains(&format!("href=\"/workflows/{any}\"")),
        "{today}"
    );
    // Today's line is for admins.
    let (_, _, member) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!member.contains("form that was deleted"), "{member}");
    assert!(
        t.page_of_admin(&format!("/workflows/{lost}"))
            .await
            .contains(GONE)
    );
    assert!(
        !t.page_of_admin(&format!("/workflows/{fine}"))
            .await
            .contains(GONE)
    );
}
