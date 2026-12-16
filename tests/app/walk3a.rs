//! The third walk, first half: each finding it named.

use super::reply::filled;
use super::texts::text_setup;
use super::*;

/// The `href` of the link reading `label`.
pub(super) fn link(page: &str, label: &str) -> String {
    let end = page
        .find(&format!(">{label}</a>"))
        .unwrap_or_else(|| panic!("no {label}: {page}"));
    let from = page[..end].rfind("href=\"").unwrap() + 6;
    let rest = &page[from..];
    rest[..rest.find('"').unwrap()].replace("&amp;", "&")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_message_looks_failed_says_why_and_puts_its_words_back() {
    let (t, _) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let page = t.thread("member", ada).await;
    t.post_reply(
        "member",
        ada,
        &filled(
            &page,
            &[("subject", "Roof"), ("body", "Gutters are included")],
        ),
    )
    .await;
    let message = t
        .sql_i64("SELECT id FROM messages WHERE direction = 'out'")
        .await;
    t.sql("UPDATE messages SET state = 'failed', error_code = 'bounced' WHERE direction = 'out'")
        .await;
    let member = t.person("member");

    let page = t.thread("member", ada).await;
    assert!(page.contains("notice notice-danger failed"), "{page}");
    assert!(page.contains("You emailed, not sent: it bounced"), "{page}");
    let list = t.get("/conversations", Some(&member)).await.2;
    assert!(
        list.contains("conv-failure") && list.contains("Not sent: it bounced"),
        "{list}"
    );

    let again = link(&page, "Try again").replace("#latest", "");
    let (status, _, retried) = t.get(&again, Some(&member)).await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert!(
        retried.contains("value=\"Roof\"") && retried.contains(">Gutters are included</textarea>"),
        "{retried}"
    );
    assert!(!retried.contains("role=\"alert\""), "{retried}");

    let contact = t.get(&format!("/contacts/{ada}"), Some(&member)).await.2;
    assert!(contact.contains("Not sent: it bounced"), "{contact}");
    assert_eq!(
        link(&contact, "Try again"),
        format!("/conversations/{ada}?retry={message}#latest")
    );
    let viewer = t.thread("viewer", ada).await;
    assert!(
        viewer.contains("not sent: it bounced") && !viewer.contains("Try again"),
        "{viewer}"
    );

    // The next step fits the reason, and there is none against someone's no.
    for (code, step) in [
        ("no_consent", "Change consent"),
        ("bad_address", "Edit contact"),
    ] {
        t.sql(&format!("UPDATE messages SET error_code = '{code}'"))
            .await;
        let page = t.thread("member", ada).await;
        assert!(
            page.contains(&format!(">{step}</a>")) && !page.contains("Try again"),
            "{page}"
        );
    }
    t.sql("UPDATE messages SET error_code = 'opted_out'").await;
    let page = t.thread("member", ada).await;
    assert!(!page.contains("Try again"), "{page}");
    // A booking email's words aren't a person's: its booking is the place to look.
    t.sql("PRAGMA foreign_keys = OFF; UPDATE messages SET error_code = 'bounced', booking_id = 77")
        .await;
    let page = t.thread("member", ada).await;
    assert_eq!(link(&page, "Open booking"), "/calendar/bookings/77");
    let (status, h, _) = t
        .get(
            &format!("/conversations/{ada}?retry={message}"),
            Some(&member),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/calendar/bookings/77");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn having_trouble_reads_whole_clears_with_done_and_drops_once_a_later_one_goes() {
    let (t, _) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    let member = t.person("member");
    let failed = |channel: &str, to: &str| {
        format!(
            "INSERT INTO messages (contact_id, channel, direction, state, error_code, to_addr, body, author, created_at)
             VALUES ({ada}, '{channel}', 'out', 'failed', 'bounced', '{to}', 'Hi', 'person:member@example.com', {now})"
        )
    };
    t.sql(&failed("text", "+13035550777")).await;
    let id = t.sql_i64("SELECT max(id) FROM messages").await;
    let today = t.get("/today", Some(&member)).await.2;
    assert!(
        today.contains("(303) 555-0777") && !today.contains("+13035550777"),
        "{today}"
    );
    assert!(
        today.contains("row-sub row-to"),
        "the reason wraps: {today}"
    );
    let done = format!("/messages/{id}/done");
    assert!(today.contains(&done), "{today}");
    let viewer = t.get("/today", Some(&t.person("viewer"))).await.2;
    assert!(
        viewer.contains("Having trouble") && !viewer.contains(&done),
        "{viewer}"
    );
    let post = |role: &'static str| {
        let tok = t.person(role);
        let (t, done) = (&t, done.clone());
        async move {
            t.post_form(&done, &tok, Some(ISS), Some("same-origin"), "")
                .await
                .0
        }
    };
    assert_eq!(post("viewer").await, StatusCode::FORBIDDEN);
    assert_eq!(post("member").await, StatusCode::SEE_OTHER);
    let today = t.get("/today", Some(&member)).await.2;
    assert!(!today.contains("Having trouble"), "{today}");

    // A later message of the same kind that goes takes the old trouble with it.
    t.sql(&failed("email", "ada@example.com")).await;
    t.sql(&failed("text", "+13035550777")).await;
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, state, to_addr, body, author, created_at)
         VALUES ({ada}, 'text', 'out', 'sent', '+13035550777', 'Hi again', 'person:member@example.com', {now})"
    ))
    .await;
    let today = t.get("/today", Some(&member)).await.2;
    assert!(
        today.contains("Having trouble") && today.contains("ada@example.com"),
        "an email still stands: {today}"
    );
    assert!(!today.contains("(303) 555-0777"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_time_texter_is_answered_from_the_thread_and_texted_only_with_consent() {
    let (t, _) = text_setup("twilio").await;
    let now = highwest::now_ms();
    t.sql(&format!(
        "INSERT INTO messages (channel, direction, state, from_addr, to_addr, body, created_at)
         VALUES ('text', 'in', 'received', '+13035550777', '+14155550100', 'Do you do roofs?', {now})"
    ))
    .await;
    let message = t.sql_i64("SELECT max(id) FROM messages").await;
    let member = t.person("member");
    let add = format!("/today/senders/{message}");
    let (status, to) = t.page_post(&add, "member", "choice=add").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let ada = t
        .sql_i64("SELECT contact_id FROM messages WHERE direction = 'in'")
        .await;
    assert_eq!(to, format!("/conversations/{ada}#latest"));

    // No consent yet: said first, with its fix, and nothing to text with.
    let page = t.thread("member", ada).await;
    assert!(page.contains("No consent to texts"), "{page}");
    assert!(!page.contains("no email address"), "{page}");
    assert!(!page.contains("name=\"body\""), "{page}");
    let consent = link(&page, "Change consent");
    assert_eq!(
        consent,
        format!("/contacts/{ada}?compose=consent&back=thread")
    );
    let form = t.get(&consent, Some(&member)).await.2;
    assert!(form.contains("name=\"back\" value=\"thread\""), "{form}");
    let save = format!("/contacts/{ada}/consent");
    let (status, refused) = t
        .page_post(&save, "member", "consent=yes&note=&back=thread")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.contains("name=\"back\" value=\"thread\""),
        "{refused}"
    );
    let (status, to) = t
        .page_post(
            &save,
            "member",
            "consent=yes&note=Texted+us+first&back=thread",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(to, format!("/conversations/{ada}#latest"));
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("name=\"channel\" value=\"text\"") && page.contains("name=\"body\""),
        "{page}"
    );

    // From the contact page, saving leaves the Text box open.
    let (_, to) = t.page_post(&save, "member", "consent=yes&note=Asked").await;
    assert_eq!(to, format!("/contacts/{ada}?compose=text"));
    let page = t.get(&to, Some(&member)).await.2;
    assert!(page.contains("id=\"text\" open"), "{page}");

    // They have an email too: with consent gone, email is offered but never picked for them.
    t.sql(&format!(
        "UPDATE contacts SET email = 'ada@example.com', text_consent = 'none' WHERE id = {ada};
         INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'postmark', 'eeeeeeeeeeeeeeeeeeeeee', '{{\"from_email\":\"us@example.com\"}}', x'00', 'connected', 'person:admin@example.com', 1, 1)"
    ))
    .await;
    let page = t.thread("member", ada).await;
    assert!(page.contains("Email instead"), "{page}");
    assert!(!page.contains("value=\"email\" checked"), "{page}");
    assert!(
        page.find("No consent to texts").unwrap() < page.find("name=\"body\"").unwrap(),
        "{page}"
    );
    // An email thread says nothing about texts.
    t.sql("UPDATE messages SET channel = 'email', from_addr = 'ada@example.com' WHERE direction = 'in'")
        .await;
    let page = t.thread("member", ada).await;
    assert!(!page.contains("No consent to texts"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_task_with_no_date_is_on_today_after_the_dated_ones() {
    let t = setup().await;
    let member = t.person("member");
    let now = highwest::now_ms();
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO tasks (title, contact_id, created_by, created_at)
           SELECT 'Someday ' || i, {ada}, 'person:a', {now} FROM n;
         INSERT INTO tasks (title, due_date, contact_id, created_by, created_at)
           VALUES ('Chase deposit', '2020-01-01', {ada}, 'person:a', {now}),
             ('Far off', '2999-01-01', {ada}, 'person:a', {now})"
    ))
    .await;
    let today = t.get("/today", Some(&member)).await.2;
    assert!(!today.contains("Nothing needs you"), "{today}");
    assert!(!today.contains("Far off"), "{today}");
    assert!(
        today.find("Chase deposit").unwrap() < today.find("Someday 1<").unwrap(),
        "{today}"
    );
    let more = link(&today, "More tasks");
    let rest = t.get(&more, Some(&member)).await.2;
    assert!(
        rest.contains("Someday 60<") && !rest.contains("Chase deposit"),
        "{rest}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_pipeline_opens_where_the_deals_are_and_counts_every_stage() {
    let t = setup().await;
    let member = t.person("member");
    let first = t
        .sql_i64("SELECT id FROM stages ORDER BY position LIMIT 1")
        .await;
    let second = t
        .sql_i64("SELECT id FROM stages ORDER BY position LIMIT 1 OFFSET 1")
        .await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    let (status, to) = t
        .page_post(
            "/pipeline/deals",
            "member",
            &format!(
                "title=Roof&value=&currency=USD&stage_id={second}&contact_id={ada}&owner_email="
            ),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let board = t.get("/pipeline", Some(&member)).await.2;
    let nav = &board
        [board.find("class=\"stage-switch\"").unwrap()..board.find("class=\"board\"").unwrap()];
    assert!(
        nav.contains(&format!("stage={second}\" aria-current=\"page\">")),
        "{nav}"
    );
    assert!(nav.contains("<span class=\"t-meta num\">1</span>"), "{nav}");
    assert!(nav.contains("<span class=\"t-meta num\">0</span>"), "{nav}");
    // A stage that was asked for is shown, deals or not.
    let asked = t
        .get(&format!("/pipeline?stage={first}"), Some(&member))
        .await
        .2;
    assert!(
        asked.contains(&format!("stage={first}\" aria-current=\"page\">")),
        "{asked}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_workspace_asks_its_admin_for_the_business_name() {
    let t = setup().await;
    let (admin, member) = (t.person("admin"), t.person("member"));
    let today = t.get("/today", Some(&admin)).await.2;
    assert_eq!(link(&today, "Add business name"), "/settings");
    assert!(
        !t.get("/today", Some(&member))
            .await
            .2
            .contains("Add business name")
    );
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('business_name', 'Reyes Roofing')")
        .await;
    assert!(
        !t.get("/today", Some(&admin))
            .await
            .2
            .contains("Add business name")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_form_keeps_a_phone_it_cannot_read_and_says_so() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(form, &[("phone", "optional")], None, true)
        .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Bad Number"),
            ("email", "bad@example.com"),
            ("phone", "12"),
            ("message", "Roof leak"),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT body FROM notes").await,
        "Phone as typed, not saved: 12\n\nRoof leak"
    );
    let today = t.get("/today", Some(&t.person("member"))).await.2;
    assert!(
        today.contains("Check the phone, typed \u{201c}12\u{201d}. Roof leak"),
        "{today}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_task_is_mine_unless_changed_and_add_task_gives_way_to_its_form() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let member = t.person("member");
    let page = t.get(&format!("/contacts/{ada}"), Some(&member)).await.2;
    assert!(
        page.contains("details class=\"reveal reveal-once\""),
        "{page}"
    );
    assert!(
        page.contains("<option value=\"member@example.com\" selected>"),
        "{page}"
    );
    assert!(
        include_str!("../../assets/hw.css")
            .contains(".reveal-once[open] > summary { display: none; }")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_deleted_or_removed_is_said_on_the_page_after() {
    let t = setup().await;
    for (path, said) in [
        ("/contacts?saved=deleted", "Contact deleted."),
        ("/settings/forms?saved=deleted", "Form deleted."),
        ("/settings/email?saved=removed", "Email removed."),
        ("/settings/texts?saved=removed", "Texts removed."),
    ] {
        let page = t.page_of_admin(path).await;
        assert!(page.contains(said), "{said}: {page}");
        let plain = t.page_of_admin(path.split('?').next().unwrap()).await;
        assert!(!plain.contains(said), "{plain}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_pages_say_what_will_be_there_and_import_keeps_its_place() {
    let t = setup().await;
    for (path, said) in [
        (
            "/contacts",
            "People you add or import, and form answers, show here.",
        ),
        (
            "/settings/apps",
            "A webhook tells another app when something changes here.",
        ),
    ] {
        let page = t.page_of_admin(path).await;
        assert!(page.contains(said), "{path}: {page}");
    }
    t.sql("UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone'")
        .await;
    t.calendar(&["sam@example.com"], &["sam@example.com"]).await;
    let page = t.page_of_admin("/calendar").await;
    assert!(
        page.contains("Bookings and blocked time show here."),
        "{page}"
    );
    let (status, result) = super::import_export::import_csv(&t, "first_name\nAda\n").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(
        result.contains(">Settings</h1>") && result.contains(">Import finished</h2>"),
        "{result}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_new_is_listed_by_name_and_words_and_added_under_that_name() {
    let (t, _) = mail_setup().await;
    let (_, _, key, _) = t.connection().await.unwrap();
    let ts = (highwest::now_ms() / 1000).to_string();
    let reply = form_body(&[
        ("timestamp", &ts),
        ("token", "new-1"),
        ("signature", &mailgun_signature(MG_SIGNING, &ts, "new-1")),
        ("sender", "sam@elsewhere.test"),
        ("from", "Sam Stranger <sam@elsewhere.test>"),
        ("subject", "Roof inspection"),
        ("stripped-text", "Can you come Friday?"),
        ("Message-Id", "<n1@elsewhere.test>"),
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
    let today = t.page_of_admin("/today").await;
    assert!(
        today.contains("Sam Stranger")
            && today.contains("sam@elsewhere.test")
            && today.contains("Can you come Friday?"),
        "{today}"
    );
    let id = t
        .sql_i64("SELECT id FROM messages WHERE direction = 'in'")
        .await;
    let (status, to) = t
        .page_post(&format!("/today/senders/{id}"), "member", "choice=add")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(
        t.sql_text(
            "SELECT first_name || ' ' || last_name FROM contacts WHERE email = 'sam@elsewhere.test'"
        )
        .await,
        "Sam Stranger"
    );
    let contact = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'sam@elsewhere.test'")
        .await;
    let today = t.page_of_admin("/today").await;
    assert!(
        today.contains(&format!("href=\"/conversations/{contact}#latest\"")),
        "{today}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nameless_texter_reads_once_with_no_made_up_initials() {
    let (t, _) = text_setup("twilio").await;
    t.sql(
        "INSERT INTO contacts (first_name, last_name, phone, company, owner_email, source, created_at, updated_at)
             VALUES ('', '', '+13035550777', '', 'member@example.com', 'inbound', 1, 1)",
    )
    .await;
    let id = t.sql_i64("SELECT id FROM contacts").await;
    t.sql(&format!(
        "INSERT INTO messages (contact_id, direction, channel, state, from_addr, subject, body, created_at)
             VALUES ({id}, 'in', 'text', 'received', '+13035550777', '', 'Do you do roofs?', {})",
        highwest::now_ms()
    ))
    .await;
    let member = t.person("member");
    for path in [format!("/contacts/{id}"), format!("/conversations/{id}")] {
        let page = t.get(&path, Some(&member)).await.2;
        assert!(
            page.contains("class=\"tile tile-40\">#</span>"),
            "{path}: {page}"
        );
        assert!(
            !page.contains("class=\"mono\">(303) 555-0777<"),
            "{path}: {page}"
        );
    }
    let page = t.get(&format!("/contacts/{id}"), Some(&member)).await.2;
    assert!(
        page.contains("Text received") && !page.contains("Reply by text"),
        "{page}"
    );
    // "Done" sits with the thread's other actions, not alone under the messages.
    let thread = t
        .get(&format!("/conversations/{id}"), Some(&member))
        .await
        .2;
    let at = |what: &str| {
        thread
            .find(what)
            .unwrap_or_else(|| panic!("{what}: {thread}"))
    };
    assert!(
        at("class=\"conv-actions\"") < at("class=\"conv-thread\""),
        "{thread}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_move_page_already_has_the_next_stage_chosen() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    t.sql(&format!(
        "INSERT INTO deals (contact_id, stage_id, title, value_cents, currency, position, created_at, updated_at)
             VALUES ({contact}, {}, 'Roof', 0, 'USD', 1, 1, 1)",
        stages[0].0
    ))
    .await;
    let deal = t.sql_i64("SELECT id FROM deals").await;
    let move_page = format!("/pipeline/deals/{deal}/move");
    let page = t.page_of_admin(&move_page).await;
    assert!(
        page.contains(&format!("value=\"{}\" selected", stages[1].0)),
        "{page}"
    );
    // Where it is now is said, on the page and in the list.
    assert!(page.contains("Now in <span class=\"badge\">"), "{page}");
    assert_eq!(page.matches(" (now)").count(), 1, "{page}");
    let last = stages.len() - 1;
    t.sql(&format!("UPDATE deals SET stage_id = {}", stages[last].0))
        .await;
    let page = t.page_of_admin(&move_page).await;
    assert!(
        page.contains(&format!("value=\"{}\" selected", stages[last - 1].0)),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_not_arriving_reads_as_trouble_and_the_dns_wait_goes_once_they_do() {
    let (t, fake) = setup_email().await;
    // With no reply-to of its own, replies are routed back once the DNS is there.
    let form: Vec<(&str, &str)> = MAILGUN_FORM
        .iter()
        .copied()
        .filter(|(name, _)| *name != "reply_to")
        .collect();
    let (status, _, page) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let page = t.page_of_admin("/settings/email?checked=1").await;
    assert!(page.contains("notice notice-danger"), "{page}");
    assert!(
        page.contains("New DNS records can take a day or two."),
        "{page}"
    );
    fake.set(|s| s.mx_valid = true);
    t.check_replies().await;
    let page = t.page_of_admin("/settings/email?checked=1").await;
    assert!(
        page.contains("Checked just now.") && !page.contains("a day or two"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_note_marks_its_box_and_a_blocks_note_says_it_is_optional() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let (status, page) = t
        .page_post(&format!("/contacts/{ada}/notes"), "member", "body=")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("aria-label=\"Note\" aria-invalid=\"true\""),
        "{page}"
    );
    assert!(include_str!("../../assets/hw.css").contains(".textarea[aria-invalid=\"true\"]"));
    t.sql("UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone'")
        .await;
    t.calendar(&["sam@example.com"], &["sam@example.com"]).await;
    let page = t.page_of_admin("/calendar/block").await;
    assert!(page.contains(">Note (optional)</label>"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_with_nothing_to_write_with_says_why() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let contact = format!("/contacts/{ada}");
    let admin = t.page_of_admin(&contact).await;
    assert!(
        admin.contains("Email isn&#39;t connected.") || admin.contains("Email isn't connected."),
        "{admin}"
    );
    assert_eq!(link(&admin, "Connect email"), "/settings/email");
    let member = t.get(&contact, Some(&t.person("member"))).await.2;
    assert!(
        member.contains("An admin can connect it in Settings."),
        "{member}"
    );
    let viewer = t.get(&contact, Some(&t.person("viewer"))).await.2;
    assert!(
        viewer.contains("You can see contacts but not change them."),
        "{viewer}"
    );
    let thread = t.thread("viewer", ada).await;
    assert!(
        thread.contains("You can read conversations but not reply."),
        "{thread}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_keeps_numbers_outside_the_us_as_text_that_imports_back() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, last_name, phone, company, source, created_at, updated_at)
             VALUES ('Uk', '', '+442079460000', '', 'manual', 1, 1), ('Nz', '', '+6495550100', '', 'manual', 1, 1),
                    ('Ie', '', '+35315550100', '', 'manual', 1, 1), ('Ru', '', '+74955550100', '', 'manual', 1, 1)",
    )
    .await;
    let (status, _, csv) = t
        .post_form(
            "/settings/import-export/export",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{csv}");
    for number in [
        "(+44) 2079460000",
        "(+64) 95550100",
        "(+353) 15550100",
        "(+7) 4955550100",
    ] {
        assert!(csv.contains(&format!(",{number},")), "{number}: {csv}");
    }
    let (status, result) = super::import_export::import_csv(&t, &csv).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        t.sql_text("SELECT group_concat(phone, ' ') FROM (SELECT phone FROM contacts ORDER BY id)")
            .await,
        "+442079460000 +6495550100 +35315550100 +74955550100"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_calendar_keeps_its_title_and_main_button_on_one_line() {
    let t = setup().await;
    t.sql("UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone'")
        .await;
    t.calendar(&["sam@example.com"], &["sam@example.com"]).await;
    let page = t.page_of_admin("/calendar").await;
    assert!(
        page.contains("details class=\"actions-menu cal-more\""),
        "{page}"
    );
    for item in ["Block time", "Booking types", "Hours"] {
        assert!(
            page.contains(&format!(">{item}</a></"))
                || page.contains(&format!(">{item}</a><a class=\"menu-item\"")),
            "{item}: {page}"
        );
    }
    let css = include_str!("../../assets/hw.css");
    let narrow = css.split(".cal-more { display: none; }").nth(1).unwrap();
    assert!(
        narrow.contains("@media (max-width: 899px)")
            && narrow.contains(".cal-aside { display: none; }")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_forms_address_says_what_it_is() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let (status, _, page) = t.get(&format!("/f/{key}"), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        page.contains("This address receives answers from a form."),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_said_that_nobody_needs() {
    let (t, _) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.sql("UPDATE contacts SET phone = '+13035550142', owner_email = 'admin@example.com'")
        .await;
    let admin = t.person("admin");
    for path in ["/settings/forms", "/settings/email", "/settings/texts"] {
        let page = t.get(path, Some(&admin)).await.2;
        assert!(!page.contains("while it is running"), "{path}: {page}");
    }
    let list = t.get("/conversations", Some(&admin)).await.2;
    assert!(!list.contains("Choose a conversation"), "{list}");

    let path = format!("/contacts/{ada}");
    let page = t.get(&path, Some(&admin)).await.2;
    assert!(!page.contains("Change consent"), "{page}");
    assert!(!page.contains(">admin@example.com</div>"), "{page}");
    t.sql(
        "UPDATE contacts SET text_consent = 'yes', text_consent_phone = phone,
           text_consent_note = 'Said so on the phone'",
    )
    .await;
    let page = t.get(&path, Some(&admin)).await.2;
    assert!(
        page.contains("Change consent") && !page.contains(">Said so on the phone<"),
        "{page}"
    );
}
