//! C3: testing a workflow with a sample contact. That the prediction matches the engine is
//! proved beside the code, in src/trial.rs.

use super::canvas::{self, link, store_draft};
use super::*;

/// Every row of every table, byte for byte.
async fn all_rows(t: &T) -> String {
    t.db.call(|c| {
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = String::new();
        for table in tables {
            let mut st = c.prepare(&format!("SELECT * FROM \"{table}\""))?;
            let columns = st.column_count();
            let mut rows = st.query([])?;
            out.push_str(&table);
            while let Some(row) = rows.next()? {
                for i in 0..columns {
                    out.push_str(&format!("{:?};", row.get::<_, rusqlite::types::Value>(i)?));
                }
                out.push('\n');
            }
        }
        Ok(out)
    })
    .await
    .unwrap()
}

async fn changes(t: &T) -> u64 {
    t.db.call(|c| Ok(c.total_changes())).await.unwrap()
}

/// Opens a page and proves that doing so wrote nothing anywhere and called nobody.
pub async fn untouched(t: &T, fake: &Fake, tok: &str, path: &str) -> String {
    // The first sight of a person is remembered; that is signing in, not testing.
    t.get("/workflows", Some(tok)).await;
    let before = (all_rows(t).await, changes(t).await, fake.calls());
    let (status, _, page) = t.get(path, Some(tok)).await;
    assert_eq!(status, StatusCode::OK, "{path} {page}");
    // Anything the request set going has had its turn on the database thread.
    tokio::task::yield_now().await;
    assert_eq!(all_rows(t).await, before.0, "{path}");
    assert_eq!(changes(t).await, before.1, "{path}");
    assert_eq!(fake.calls(), before.2, "{path}");
    page
}

/// The panel alone: the drawing repeats some of its words.
fn panel(page: &str) -> &str {
    let at = page
        .find("id=\"panel\"")
        .unwrap_or_else(|| panic!("no panel: {page}"));
    &page[at..at + page[at..].find("</aside>").unwrap()]
}

fn one(trigger: &str, node: Value) -> Value {
    json!({ "v": 1, "triggers": [{ "type": trigger }], "start": "a", "nodes": { "a": node } })
}

/// Email and texts connected, a webhook listening for everything, and one contact who can be
/// emailed and texted, with a tag and a deal.
pub async fn ready() -> (T, Fake, i64) {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('text', 'twilio', 'AAAAAAAAAAAAAAAAAAAAAA', '{{}}', x'00', 'connected', 'x', 1, 1);
         UPDATE contacts SET phone = '+12025550123', text_consent = 'yes', text_consent_phone = '+12025550123',
           text_consent_at = 1 WHERE id = {ada};
         INSERT INTO contact_tags (contact_id, tag) VALUES ({ada}, 'old');
         INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
           VALUES ({ada}, 'Cake', 100, 'USD', 1, 1.0, 1, 1);
         INSERT INTO webhooks (url, events, secret_sealed, created_by, created_at, updated_at)
           VALUES ('https://example.com/hook', '[\"*\"]', x'00', 'x', 1, 1)"
    ))
    .await;
    (t, fake, ada)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testing_any_kind_of_step_writes_nothing_and_sends_nothing() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let kinds = [
        (
            json!({ "type": "send_email", "subject": "Hi {first_name}", "body": "Hello {first_name}" }),
            "Would email ada@example.com.",
        ),
        (
            json!({ "type": "send_text", "body": "Hello {first_name}" }),
            "Would text +12025550123",
        ),
        (
            json!({ "type": "wait", "for": { "days": 2 } }),
            "Would wait until ",
        ),
        (
            json!({ "type": "wait", "reply": { "days": 1 } }),
            "Would wait for a reply, at most 1 day. Shown: time runs out.",
        ),
        (
            json!({ "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] } }),
            "Takes the Yes path. Checked: email is set.",
        ),
        (
            json!({ "type": "add_tag", "tag": "vip" }),
            "Would add the tag vip.",
        ),
        (
            json!({ "type": "remove_tag", "tag": "old" }),
            "Would remove the tag old.",
        ),
        (
            json!({ "type": "add_task", "title": "Call them", "dueInDays": 0 }),
            "Would add the task \u{201c}Call them\u{201d}, due Today.",
        ),
        (
            json!({ "type": "add_note", "body": "Seen" }),
            "Would add this note.",
        ),
        (
            json!({ "type": "move_deal", "stageId": 2 }),
            "Would move their opportunity to ",
        ),
        (json!({ "type": "stop" }), "Would stop here."),
    ];
    for (node, says) in kinds {
        let def = one("started_by_hand", node);
        let id = t.live_workflow(def).await;
        for version in ["", "&version=live"] {
            for contact in [ada.to_string(), "sample".to_owned()] {
                let path = format!("/workflows/{id}?panel=test{version}&contact={contact}");
                let page = untouched(&t, &fake, &member, &path).await;
                let panel = panel(&page);
                assert!(
                    panel.contains("Nothing was saved or sent."),
                    "{path} {panel}"
                );
                // The sample person has no tags and no deal.
                if contact != "sample" {
                    assert!(panel.contains(says), "{path} {says} {panel}");
                } else if says.starts_with("Would text") {
                    assert!(panel.contains("Would text +12025550100"), "{path} {panel}");
                }
            }
        }
        // Picking and searching read only too.
        untouched(
            &t,
            &fake,
            &member,
            &format!("/workflows/{id}?panel=test&q=Ada"),
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_never_shows_or_sends_what_a_real_run_wrote_to_someone() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    // The workflow really emails Bob, then has an email to Ada still to go.
    let id = t
        .live_workflow(mailer(
            "go",
            "Bob's order",
            "Private words for {first_name}.",
        ))
        .await;
    let now = highwest::now_ms() + 1_000;
    let bob = t.named("bob@example.com", "Bob", now).await;
    t.tag_at(bob, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.pass(now).await, 1);
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["sent - -", "queued - -"]);

    for (node, says) in [
        (json!({ "type": "stop" }), "Would stop here."),
        (
            json!({ "type": "send_email", "subject": "New", "body": "Hello {first_name}" }),
            "Would email sam@example.com.",
        ),
    ] {
        store_draft(&t, id, &one("tag_added", node.clone())).await;
        for contact in ["sample".to_owned(), ada.to_string()] {
            let path = format!("/workflows/{id}?panel=test&contact={contact}");
            let page = untouched(&t, &fake, &member, &path).await;
            let panel = panel(&page);
            for theirs in ["bob@example.com", "Private words", "Bob&#39;s order"] {
                assert!(!panel.contains(theirs), "{path} {node} {theirs}: {panel}");
            }
            if contact == "sample" {
                assert!(panel.contains(says), "{path} {says} {panel}");
            }
        }
    }
    // The real email still goes, once: no test took it.
    assert_eq!(t.pass(now).await, 1);
    assert_eq!(t.outbox().await, ["sent - -", "sent - -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_members_and_admins_test_a_workflow() {
    let (t, fake, ada) = ready().await;
    let id = t.live_workflow(two_tags()).await;
    let paths = [
        format!("/workflows/{id}?panel=test"),
        format!("/workflows/{id}?panel=test&contact={ada}"),
        format!("/workflows/{id}?panel=test&contact=sample&version=live"),
    ];
    for role in ["member", "admin"] {
        let tok = t.person(role);
        let page = t.get(&format!("/workflows/{id}"), Some(&tok)).await.2;
        assert_eq!(
            link(&page, "Test workflow"),
            format!("/workflows/{id}?panel=test")
        );
        for path in &paths {
            untouched(&t, &fake, &tok, path).await;
        }
    }
    let viewer = t.person("viewer");
    let page = t.get(&format!("/workflows/{id}"), Some(&viewer)).await.2;
    assert!(!page.contains("panel=test"), "{page}");
    let mut claims = person_claims("admin");
    claims["aud"] = "install-2".into();
    let stranger = sign(&t.key, head("bw-person+jwt"), claims);
    for (i, path) in paths.iter().enumerate() {
        for (tok, refusal) in [
            (viewer.clone(), StatusCode::FORBIDDEN),
            (t.agent(&format!("t{i}"), "admin"), StatusCode::UNAUTHORIZED),
            (stranger.clone(), StatusCode::UNAUTHORIZED),
        ] {
            let (status, _, page) = t.get(path, Some(&tok)).await;
            assert_eq!(status, refusal, "{path}");
            assert!(!page.contains("ada@example.com"), "{page}");
        }
    }
    let admin = t.person("admin");
    let (status, _, _) = t
        .get(
            &format!("/workflows/987654?panel=test&contact={ada}"),
            Some(&admin),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_tries_the_draft_or_the_published_version_and_says_which() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let id = t
        .live_workflow(one(
            "started_by_hand",
            json!({ "type": "add_tag", "tag": "published" }),
        ))
        .await;
    let at = format!("/workflows/{id}?panel=test&contact={ada}");
    let page = untouched(&t, &fake, &member, &at).await;
    // Nothing to choose between until the two differ.
    assert!(!page.contains("Test version 1"), "{page}");
    store_draft(
        &t,
        id,
        &one(
            "started_by_hand",
            json!({ "type": "add_tag", "tag": "drafted" }),
        ),
    )
    .await;
    let page = untouched(&t, &fake, &member, &at).await;
    assert!(panel(&page).contains("Testing the draft."), "{page}");
    assert!(
        panel(&page).contains("Would add the tag drafted."),
        "{page}"
    );
    // The chip above says "Unpublished changes"; the panel speaks of the draft alone.
    assert!(!panel(&page).contains("published"), "{page}");
    let page = untouched(&t, &fake, &member, &link(&page, "Test version 1")).await;
    assert!(
        panel(&page).contains("Testing version 1, the published one."),
        "{page}"
    );
    let page = untouched(&t, &fake, &member, &format!("{at}&version=live")).await;
    assert!(
        panel(&page).contains("Would add the tag published."),
        "{page}"
    );
    assert!(!page.contains("drafted"), "{page}");
    // The published drawing is not one to edit.
    assert!(!page.contains("class=\"plus"), "{page}");
    let page = untouched(&t, &fake, &member, &link(&page, "Test the draft")).await;
    assert!(panel(&page).contains("Testing the draft."), "{page}");
    // A draft's problems are not marked on the published drawing.
    store_draft(
        &t,
        id,
        &json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "" } } }),
    )
    .await;
    let page = untouched(&t, &fake, &member, &at).await;
    assert!(page.contains("Name the tag."), "{page}");
    let page = untouched(&t, &fake, &member, &format!("{at}&version=live")).await;
    assert!(!page.contains("Name the tag"), "{page}");
    for mark in ["class=\"badge\"", " problem</span>", " problems</span>"] {
        assert!(!page.contains(mark), "{mark} {page}");
    }

    let new = review_workflow(&t, &member, "New", two_tags()).await;
    let page = untouched(
        &t,
        &fake,
        &member,
        &format!("/workflows/{new}?panel=test&version=live&contact={ada}"),
    )
    .await;
    assert!(
        panel(&page).contains("This workflow isn&#39;t published yet.")
            || panel(&page).contains("This workflow isn't published yet."),
        "{page}"
    );
    assert!(!panel(&page).contains("Would "), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_input_gets_a_plain_sentence_and_tries_nothing() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Bad", two_tags()).await;
    let now = highwest::now_ms();
    let gone = t.named("gone@example.com", "Gone", now).await;
    let old = t.named("old@example.com", "Old", now).await;
    t.sql(&format!(
        "DELETE FROM contacts WHERE id = {gone};
         UPDATE contacts SET archived_at = 1 WHERE id = {old}"
    ))
    .await;
    let tried = async |query: &str, says: &str| {
        let path = format!("/workflows/{id}?panel=test&{query}");
        let page = untouched(&t, &fake, &member, &path).await;
        let panel = panel(&page);
        assert!(panel.contains(says), "{path} {says} {panel}");
        assert!(!panel.contains("Would "), "{path} {panel}");
        assert!(!panel.contains("Tried with"), "{path} {panel}");
    };
    for who in ["987654", "-1", "abc", "9999999999999999999999"] {
        tried(&format!("contact={who}"), "exist.").await;
    }
    tried(&format!("contact={gone}"), "exist.").await;
    tried(
        &format!("contact={old}"),
        "That contact is archived. Pick another.",
    )
    .await;
    for (draft, says) in [
        (
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
                "a": { "type": "add_tag", "tag": "x", "next": "b" },
                "b": { "type": "add_tag", "tag": "y", "next": "a" } } }),
            "Fix the lines between the steps before testing.",
        ),
        (
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "gone", "nodes": {
                "a": { "type": "stop" } } }),
            "Fix the lines between the steps before testing.",
        ),
        (
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": null, "nodes": {} }),
            "Add a step first.",
        ),
        (
            json!({ "v": 1, "triggers": [], "start": "a", "nodes": { "a": { "type": "stop" } } }),
            "Choose what starts this workflow before testing.",
        ),
        (
            json!({ "v": 1, "triggers": [{ "type": "moon_rose" }], "start": "a", "nodes": { "a": { "type": "stop" } } }),
            "Choose what starts this workflow before testing.",
        ),
    ] {
        store_draft(&t, id, &draft).await;
        tried(&format!("contact={ada}"), says).await;
    }
    // Nonsense in the rest of the address is ignored.
    store_draft(&t, id, &two_tags()).await;
    let long = "z".repeat(2_000);
    let page = untouched(
        &t,
        &fake,
        &member,
        &format!("/workflows/{id}?panel=test&contact={ada}&version=zzz&starts=99999&replied=,,nope,a&q={long}"),
    )
    .await;
    assert!(
        panel(&page).contains("The enrollment would finish here."),
        "{page}"
    );
    let page = untouched(
        &t,
        &fake,
        &member,
        &format!("/workflows/{id}?panel=test&q={long}"),
    )
    .await;
    assert!(panel(&page).contains("No contacts match."), "{page}");
    // Longer than the database will match at all: cut before it gets there.
    let endless = "z".repeat(60_000);
    let path = format!("/workflows/{id}?panel=test&q=a+{endless}");
    let page = untouched(&t, &fake, &member, &path).await;
    assert!(panel(&page).contains("No contacts match."), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_is_tried_only_as_far_as_its_first_step_with_a_problem() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "b" },
        "b": { "type": "add_tag", "tag": "", "next": "c" },
        "c": { "type": "add_note", "body": "after", "next": null } } });
    let id = review_workflow(&t, &member, "Half", def).await;
    let page = untouched(
        &t,
        &fake,
        &member,
        &format!("/workflows/{id}?panel=test&contact={ada}"),
    )
    .await;
    let panel = panel(&page);
    for words in [
        "Would add the tag one.",
        "The test stops at step 2.",
        "Name the tag.",
    ] {
        assert!(panel.contains(words), "{words} {panel}");
    }
    assert!(!panel.contains("Would add this note."), "{panel}");
    assert!(!panel.contains("would finish"), "{panel}");
    assert_eq!(
        link(&page, "Open step 2"),
        format!("/workflows/{id}?step=b")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_is_picked_and_the_other_path_shown_with_links_and_forms_alone() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }, { "type": "form_submitted" }], "start": "w", "nodes": {
        "w": { "type": "wait", "reply": { "days": 1 }, "replied": "y", "next": "n" },
        "y": { "type": "add_tag", "tag": "answered", "next": null },
        "n": { "type": "send_email", "subject": "Still there?", "body": "Hi {first_name}", "next": null } } });
    let id = review_workflow(&t, &member, "Chase", def).await;
    t.named("bob@example.com", "Bob", highwest::now_ms()).await;
    let open = async |path: &str| untouched(&t, &fake, &member, path).await;
    let page = open(&format!("/workflows/{id}?view=list")).await;
    let page = open(&link(&page, "Test workflow")).await;
    assert!(panel(&page).contains("Sample person"), "{page}");
    assert!(panel(&page).contains("bob@example.com"), "{page}");
    // The search is a plain form; what it sends is the address it opens.
    let mut fields = canvas::browser_fields(&page, "aria-label=\"Search contacts\"");
    canvas::set(&mut fields, "q", "Ada");
    let page = open(&format!("/workflows/{id}?{}", canvas::encode(&fields))).await;
    assert!(page.contains("view-list"), "{page}");
    assert!(!panel(&page).contains("bob@example.com"), "{page}");
    let pick = page
        .split("href=\"")
        .map(|rest| canvas::unescape(&rest[..rest.find('"').unwrap_or(0)]))
        .find(|href| href.contains(&format!("contact={ada}&")))
        .unwrap();
    let page = open(&pick).await;
    for words in [
        "Tried with <strong>Ada</strong>",
        "Shown: time runs out.",
        "Would email ada@example.com",
        "Still there?",
        "Hi Ada",
    ] {
        assert!(panel(&page).contains(words), "{words} {page}");
    }
    assert!(!panel(&page).contains("answered"), "{page}");
    let page = open(&link(&page, "Show the other path")).await;
    assert!(panel(&page).contains("Shown: they reply."), "{page}");
    assert!(
        panel(&page).contains("Would add the tag answered."),
        "{page}"
    );
    assert!(!panel(&page).contains("Still there?"), "{page}");
    let page = open(&link(&page, "Show the other path")).await;
    assert!(panel(&page).contains("Shown: time runs out."), "{page}");
    // Started by a form instead, the same email sends by itself too.
    let page = open(&link(&page, "Form submitted")).await;
    assert!(
        panel(&page).contains("Would email ada@example.com")
            && !panel(&page).contains("Would wait on the Dashboard"),
        "{page}"
    );
    let page = open(&link(&page, "Change")).await;
    let page = open(&link(&page, "Close")).await;
    assert!(!page.contains("id=\"panel\""), "{page}");
    assert!(page.contains("view-list"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_contact_or_a_draft_holds_is_escaped_in_a_test() {
    const HOSTILE: &str = "<script>alert(1)</script>\" onload=\"x";
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "For {first_name} {company}", "body": format!("{HOSTILE} {{first_name}}"), "next": "b" },
        "b": { "type": "add_tag", "tag": HOSTILE, "next": "c" },
        "c": { "type": "add_task", "title": HOSTILE, "next": "d" },
        "d": { "type": "add_note", "body": HOSTILE, "next": null } } });
    let id = review_workflow(&t, &member, "Hostile", def).await;
    t.db.call(move |c| {
        c.execute(
            "UPDATE contacts SET first_name = ?1, company = ?1 WHERE id = ?2",
            params![HOSTILE, ada],
        )
    })
    .await
    .unwrap();
    for query in [
        format!("contact={ada}"),
        "q=%3Cscript%3E".to_owned(),
        "q=%22%3E%3Cscript%3E".to_owned(),
        format!("contact={ada}&replied=%22%3E%3Cscript%3E&q=%22%3E%3Cscript%3E"),
        "contact=%22%3E%3Cscript%3E".to_owned(),
    ] {
        let page = untouched(
            &t,
            &fake,
            &member,
            &format!("/workflows/{id}?panel=test&{query}"),
        )
        .await;
        for raw in ["<script>alert", "onload=\"x", "\"><script>"] {
            assert!(!page.contains(raw), "{query} {raw}: {page}");
        }
        if query == format!("contact={ada}") {
            assert!(panel(&page).contains("&lt;script&gt;alert(1)"), "{page}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_who_types_the_test_address_gets_a_plain_page() {
    let (t, fake, ada) = ready().await;
    let id = t.live_workflow(two_tags()).await;
    let viewer = t.person("viewer");
    t.get("/workflows", Some(&viewer)).await;
    for query in ["panel=test".to_owned(), format!("panel=test&contact={ada}")] {
        let before = (all_rows(&t).await, changes(&t).await, fake.calls());
        let (status, headers, page) = t
            .get(&format!("/workflows/{id}?{query}"), Some(&viewer))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let kind = headers[header::CONTENT_TYPE].to_str().unwrap();
        assert!(kind.starts_with("text/html"), "{kind} {page}");
        assert!(
            page.contains("Only members and admins can test a workflow."),
            "{page}"
        );
        assert_eq!(
            (all_rows(&t).await, changes(&t).await, fake.calls()),
            before
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_person_may_ask_for_only_so_many_tests_in_a_minute() {
    let (t, _, ada) = ready().await;
    let id = t.live_workflow(two_tags()).await;
    let member = t.person("member");
    let test = format!("/workflows/{id}?panel=test&contact={ada}");
    for n in 1..=60 {
        assert_eq!(t.get(&test, Some(&member)).await.0, StatusCode::OK, "{n}");
    }
    let (status, _, page) = t.get(&test, Some(&member)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{page}");
    assert!(
        page.contains("a lot of tests at once. Wait a minute, then try again."),
        "{page}"
    );
    // Everything else still opens, and someone else may still test.
    for path in [
        format!("/workflows/{id}"),
        format!("/workflows/{id}?panel=test"),
    ] {
        assert_eq!(
            t.get(&path, Some(&member)).await.0,
            StatusCode::OK,
            "{path}"
        );
    }
    let admin = t.person("admin");
    assert_eq!(t.get(&test, Some(&admin)).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_says_it_shows_one_workflow_when_a_step_can_start_another() {
    let (t, fake, ada) = ready().await;
    let member = t.person("member");
    for (node, said) in [
        (json!({ "type": "add_tag", "tag": "vip" }), true),
        (json!({ "type": "move_deal", "stageId": 2 }), true),
        (json!({ "type": "remove_tag", "tag": "old" }), false),
        (json!({ "type": "add_note", "body": "Seen" }), false),
        (
            json!({ "type": "send_email", "subject": "Hi", "body": "Hello" }),
            false,
        ),
    ] {
        let id = t.live_workflow(one("started_by_hand", node.clone())).await;
        let path = format!("/workflows/{id}?panel=test&contact={ada}");
        let page = untouched(&t, &fake, &member, &path).await;
        assert_eq!(
            panel(&page).contains(
                "This shows this workflow only. A step that starts another workflow can send more."
            ),
            said,
            "{node} {page}"
        );
    }
}

/// With the only spare thread taken a test cannot walk, and the database answers all the same:
/// the walk runs off the database thread.
#[test]
fn a_test_walks_without_holding_the_database() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (t, _, ada) = ready().await;
        let id = t.live_workflow(two_tags()).await;
        let member = t.person("member");
        let path = format!("/workflows/{id}?panel=test&contact={ada}");
        // Signing in uses that thread the first time.
        assert_eq!(t.get(&path, Some(&member)).await.0, StatusCode::OK);
        let (free, taken) = std::sync::mpsc::channel::<()>();
        let holder = tokio::task::spawn_blocking(move || taken.recv());
        let request = Request::get(&path)
            .header("x-tent-identity", &member)
            .body(Body::empty())
            .unwrap();
        let mut tried = tokio::spawn(t.app.clone().oneshot(request));
        let waited = tokio::time::timeout(Duration::from_secs(2), &mut tried).await;
        assert!(waited.is_err(), "walked without the spare thread");
        tokio::time::timeout(Duration::from_secs(2), t.db.call(|_| Ok(())))
            .await
            .expect("the database is held")
            .unwrap();
        free.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(tried.await.unwrap().unwrap().status(), StatusCode::OK);
    });
}

/// A member, new every 50 requests: one person may not test as often as a bench does.
fn bench_person(t: &T, n: &mut usize) -> String {
    *n += 1;
    let mut claims = person_claims("member");
    let email = format!("bench{}@example.com", *n / 50);
    claims["sub"] = email.clone().into();
    claims["email"] = email.into();
    sign(&t.key, head("bw-person+jwt"), claims)
}

/// How long the shared database is held while a page is built: the longest another caller,
/// asking again and again, waits for it.
async fn held(t: &T, path: &str, tok: &str) -> Duration {
    let (stop, asking) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let probe = tokio::spawn({
        let (db, stop, asking) = (t.db.clone(), stop.clone(), asking.clone());
        async move {
            let mut longest = Duration::ZERO;
            while stop.load(Ordering::SeqCst) == 0 {
                let asked = std::time::Instant::now();
                let got = db.call(|_| Ok(std::time::Instant::now())).await.unwrap();
                longest = longest.max(got - asked);
                asking.store(1, Ordering::SeqCst);
            }
            longest
        }
    });
    while asking.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(t.get(path, Some(tok)).await.0, StatusCode::OK);
    stop.store(1, Ordering::SeqCst);
    probe.await.unwrap()
}

fn p50_p99(mut times: Vec<Duration>) -> (u128, u128) {
    times.sort();
    let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize].as_micros();
    (at(0.5), at(0.99))
}

/// 100,000 messages over two years, a day's sending just under the limits, some waiting on
/// Today and a few asking to stop.
async fn history(t: &T, other: i64, emails: i64, texts: i64) {
    let now = highwest::now_ms();
    t.sql(&format!(
        "DELETE FROM webhooks; DELETE FROM messages; DELETE FROM runs WHERE workflow_id = {other};
         DELETE FROM opt_outs; DELETE FROM settings WHERE key IN ('email_daily_limit', 'text_daily_limit');
         INSERT INTO settings (key, value) VALUES ('email_daily_limit', '2000'), ('text_daily_limit', '500');
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
         INSERT INTO messages (contact_id, channel, direction, our_id, from_addr, to_addr, subject, body, state, created_at, sent_at)
         SELECT 2 + i % 10000, iif(i % 4 = 0, 'text', 'email'), iif(i % 5 = 0, 'in', 'out'), 'old' || i,
                iif(i % 5 = 0, 'person' || (i % 10000) || '@example.com', NULL), 'x@example.com', 'Earlier',
                printf('%.800c', 'x'), iif(i % 5 = 0, 'received', 'delivered'),
                {now} - 172800000 - i * 600000, iif(i % 5 = 0, NULL, {now} - 172800000 - i * 600000)
         FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {emails} + {texts} - 1)
         INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, created_at, sent_at)
         SELECT 2 + i, iif(i < {emails}, 'email', 'text'), 'out', 'today' || i, 'x@example.com', 'Today',
                printf('%.800c', 'x'), 'sent', {now} - 3600000 - i * 1000, {now} - 3600000 - i * 1000
         FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 499)
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         SELECT 'email', 'person' || i || '@example.com', 'out', 'provider', 1, 1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 9)
         INSERT INTO messages (contact_id, channel, direction, our_id, from_addr, to_addr, body, state, flag, created_at)
         SELECT 2 + i, 'text', 'in', 'stop' || i, '+1202555' || (1000 + i), '+12025550000', 'no more', 'received', 'asked_stop', 1
         FROM n;
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 49)
         INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         SELECT 'contact_added', 2 + i, '{{}}', 'import:1', 'system', {now} FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, waiting_for, started_at)
         SELECT {other}, w.live_version_id, e.contact_id, e.id, 'system', 'waiting', 'a', 'person', {now}
         FROM events e JOIN workflows w ON w.id = {other}
         WHERE e.actor = 'import:1' AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.event_id = e.id AND r.workflow_id = {other});
         INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, waiting_reason, run_id, node_id, created_at)
         SELECT contact_id, 'email', 'out', 'wait' || id, 'x@example.com', 'Waiting', printf('%.800c', 'x'), 'waiting', 'form', id, 'a', {now}
         FROM runs WHERE workflow_id = {other} ORDER BY id DESC LIMIT 50"
    ))
    .await;
}

/// A test of a short and of the longest workflow beside 10,000 contacts and their messages,
/// release build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_workflow_test() {
    let (t, _, ada) = ready().await;
    t.db.call(|c| {
        let tx = c.transaction()?;
        for i in 0..10_000 {
            tx.execute(
                "INSERT INTO contacts (first_name, last_name, email, company, source, created_at, updated_at)
                 VALUES (?1, 'Bench', ?2, '', 'manual', 1, 1)",
                (format!("First{i}"), format!("person{i}@example.com")),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let other = t.live_workflow(two_tags()).await;
    let mut ids = Vec::new();
    for steps in [5, 50] {
        let mut nodes = serde_json::Map::new();
        for i in 0..steps {
            let next = (i < steps - 1).then(|| format!("n{}", i + 1));
            let node = match i % 5 {
                0 => {
                    json!({ "type": "send_email", "subject": "Hi", "body": "Hello {first_name}", "next": next })
                }
                1 => json!({ "type": "wait", "for": { "days": 1 }, "next": next }),
                2 => json!({ "type": "add_tag", "tag": format!("t{i}"), "next": next }),
                3 => json!({ "type": "add_task", "title": "Call", "next": next }),
                _ => json!({ "type": "add_note", "body": "Seen", "next": next }),
            };
            nodes.insert(format!("n{i}"), node);
        }
        let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "n0", "nodes": nodes });
        ids.push((steps, t.live_workflow(def).await));
    }
    let mut n = 0;
    for (day, emails, texts) in [("default", 250, 90), ("highest", 1900, 450)] {
        history(&t, other, emails, texts).await;
        for &(steps, id) in &ids {
            let path = format!("/workflows/{id}?panel=test&contact={ada}");
            let page = t.get(&path, Some(&bench_person(&t, &mut n))).await.2;
            assert!(page.contains("The enrollment would finish here."), "{page}");
            let (mut whole, mut waited) = (Vec::new(), Vec::new());
            for _ in 0..300 {
                let tok = bench_person(&t, &mut n);
                let start = std::time::Instant::now();
                assert_eq!(t.get(&path, Some(&tok)).await.0, StatusCode::OK);
                whole.push(start.elapsed());
            }
            for _ in 0..300 {
                let tok = bench_person(&t, &mut n);
                waited.push(held(&t, &path, &tok).await);
            }
            let ((h50, h99), (w50, w99)) = (p50_p99(waited), p50_p99(whole));
            println!(
                "BENCH workflow test, {steps} steps, a day at {day} limits: database held p50 {h50} us, p99 {h99} us; whole test p50 {w50} us, p99 {w99} us"
            );
        }
    }
}
