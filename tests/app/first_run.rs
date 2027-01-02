//! A new customer's first ten minutes, and the words and polish around them.

use super::*;

async fn page(t: &T, role: &str, path: &str) -> String {
    t.get(path, Some(&t.person(role))).await.2
}

async fn send(t: &T, role: &str, path: &str, form: &str) -> (StatusCode, String, String) {
    let tok = t.person(role);
    let (status, h, body) = t
        .post_form(path, &tok, Some(ISS), Some("same-origin"), form)
        .await;
    let to = h
        .get(header::LOCATION)
        .map_or(String::new(), |v| v.to_str().unwrap().to_owned());
    (status, to, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_today_leads_to_the_first_contact() {
    let t = setup().await;
    let admin = page(&t, "admin", "/today").await;
    assert!(admin.contains("No contacts yet"), "{admin}");
    assert!(admin.contains("href=\"/contacts/new\""));
    assert!(admin.contains("class=\"link-quiet\" href=\"/settings/import-export\""));
    assert!(!admin.contains("Nothing needs you"));
    assert!(!admin.contains("Waiting for you"), "{admin}");

    let member = page(&t, "member", "/today").await;
    assert!(member.contains("href=\"/contacts/new\""));
    assert!(!member.contains("class=\"link-quiet\" href=\"/settings/import-export\""));

    let viewer = page(&t, "viewer", "/today").await;
    assert!(viewer.contains("Nothing needs you"));
    assert!(!viewer.contains("href=\"/contacts/new\""));
    let list = page(&t, "viewer", "/contacts").await;
    assert!(!list.contains("href=\"/contacts/new\""), "{list}");

    t.add("member", "first_name=Ada").await;
    let later = page(&t, "admin", "/today").await;
    assert!(later.contains("Nothing needs you"), "{later}");
    assert!(!later.contains("No contacts yet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adding_a_contact_opens_it() {
    let t = setup().await;
    let (status, h, _) = t.add("member", "first_name=Ada").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let id = t.sql_i64("SELECT id FROM contacts").await;
    assert_eq!(h[header::LOCATION], format!("/contacts/{id}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_contact_page_has_one_primary_action_and_folds_its_forms() {
    let t = setup().await;
    t.add("member", "first_name=Ada&email=ada%40example.com")
        .await;
    let id = t.sql_i64("SELECT id FROM contacts").await;
    let at = format!("/contacts/{id}");
    // A recorded consent keeps its card, texts connected or not.
    t.sql("UPDATE contacts SET text_consent = 'yes'").await;
    let fresh = page(&t, "member", &at).await;
    assert!(
        fresh.contains("<details class=\"card note-box\" open>"),
        "{fresh}"
    );
    assert!(fresh.contains("<button class=\"btn btn-primary\" type=\"submit\">Save note</button>"));
    assert_eq!(fresh.matches("btn-primary").count(), 1, "{fresh}");
    for (class, summary) in [
        ("reveal reveal-once", "Add task"),
        ("reveal", "Change consent"),
    ] {
        let folded =
            format!("<details class=\"{class}\"><summary class=\"btn btn-sm\">{summary}</summary>");
        assert!(fresh.contains(&folded), "{summary}: {fresh}");
    }

    // A refused form comes back open, with what is wrong in view.
    let (status, _, body) = send(&t, "member", &format!("{at}/tasks"), "title=&due_date=").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains(
            "<details class=\"reveal reveal-once\" open><summary class=\"btn btn-sm\">Add task"
        ),
        "{body}"
    );
    let (_, _, body) = send(&t, "member", &format!("{at}/consent"), "consent=yes&note=").await;
    assert!(
        body.contains(
            "<details class=\"reveal\" open><summary class=\"btn btn-sm\">Change consent"
        ),
        "{body}"
    );
    assert!(body.contains("Say how they agreed."));
    let (_, _, body) = send(&t, "member", &format!("{at}/consent"), "consent=none&note=").await;
    assert!(body.contains("Say what changed."), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn once_email_is_connected_it_leads_the_contact_page() {
    let (t, _fake) = mail_setup().await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    let seen = page(&t, "member", &format!("/contacts/{id}")).await;
    assert!(
        seen.contains("<button class=\"btn\" type=\"submit\">Save note</button>"),
        "{seen}"
    );
    // The Email box is the one way in: no second button above it.
    assert!(seen.contains("<summary>Email</summary>"), "{seen}");
    assert!(!seen.contains("compose=email"), "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_the_business_says_saved_and_stages_have_no_card() {
    let t = setup().await;
    let before = page(&t, "admin", "/settings").await;
    assert!(!before.contains("Saved."));
    assert!(!before.contains("Pipeline</h2>"), "{before}");
    assert!(!before.contains("Stages are fixed"));
    let (status, to, body) = send(
        &t,
        "admin",
        "/settings",
        "business_name=Lane&time_zone=America%2FDenver&currency=USD",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(to, "/settings?saved=1");
    let after = page(&t, "admin", &to).await;
    assert!(
        after.contains("<p class=\"notice\" role=\"status\">Saved.</p>"),
        "{after}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_profile_menu_leads_back_and_signs_out() {
    let t = setup().await;
    let seen = page(&t, "viewer", "/today").await;
    assert!(
        seen.contains("href=\"/back-to-bluewest\">Back to BlueWest</a>"),
        "{seen}"
    );
    assert!(seen.contains("href=\"/_tent/signout\">Sign out</a>"));
    let tok = t.person("viewer");
    let (status, h, _) = t.get("/back-to-bluewest", Some(&tok)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], ISS);
    assert_eq!(
        t.get("/back-to-bluewest", None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn the_chosen_theme_is_marked_in_the_menu() {
    // What the menus do is run in tests/pages/pages.test.mjs.
    let css = include_str!("../../assets/hw.css");
    assert!(css.contains(".menu-item[aria-pressed=\"true\"]::after"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_ends_lead_back_to_today() {
    let t = setup().await;
    // Or back to the part of the app they are in.
    for (path, back) in [
        ("/contacts/999", "href=\"/contacts\">Back to Contacts</a>"),
        ("/settings", "href=\"/today\">Back to Dashboard</a>"),
    ] {
        let seen = page(&t, "member", path).await;
        assert!(seen.contains(back), "{path}: {seen}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_is_told_who_publishes() {
    let t = setup().await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } });
    let (_, v) = t
        .api_post(
            "/api/workflows",
            &t.person("member"),
            json!({ "name": "Draft", "definition": def }),
        )
        .await;
    let at = format!("/workflows/{}", v["id"].as_i64().unwrap());
    assert!(
        page(&t, "member", &at)
            .await
            .contains("An admin publishes this.")
    );
    assert!(
        !page(&t, "admin", &at)
            .await
            .contains("An admin publishes this.")
    );
    assert!(
        !page(&t, "viewer", &at)
            .await
            .contains("An admin publishes this.")
    );

    // Published and unchanged: nothing is waiting for anyone.
    let id = t.live_workflow(def).await;
    let live = format!("/workflows/{id}");
    assert!(
        !page(&t, "member", &live)
            .await
            .contains("An admin publishes this.")
    );
    let admin = page(&t, "admin", &live).await;
    assert!(
        admin.contains("<span class=\"state-chip state-running\">Published</span>"),
        "{admin}"
    );
    assert!(
        admin.contains("<button class=\"flow-switch on\" type=\"submit\">Turn off</button>"),
        "{admin}"
    );

    let longer = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 2 }, "next": null } } });
    let (status, v) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &t.person("admin"),
            json!({ "definition": longer }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(
        page(&t, "member", &live)
            .await
            .contains("An admin publishes this.")
    );
}

#[test]
fn a_refused_choice_looks_refused() {
    assert!(include_str!("../../assets/hw.css").contains(".select[aria-invalid=\"true\"]"));
}

fn required(page: &str, name: &str) -> bool {
    let at = page
        .find(&format!("name=\"{name}\" type="))
        .unwrap_or_else(|| panic!("no {name}: {page}"));
    let tag = &page[at..at + page[at..].find('>').unwrap()];
    tag.contains(" required")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_needed_connect_box_is_required() {
    let fake = Fake::start().await;
    let t = setup_parts(
        tmpdir().join("highwest.db"),
        new_key(),
        KeyTiming::default(),
        fake.endpoints(),
        Some(TEST_SECRET),
        false,
    )
    .await;
    let mailgun = page(&t, "admin", "/settings/email?provider=mailgun").await;
    for name in ["domain", "api_key", "signing_key", "from_address"] {
        assert!(required(&mailgun, name), "{name}");
    }
    assert!(!required(&mailgun, "from_name"));
    assert!(!required(&mailgun, "reply_to"));
    assert!(mailgun.contains(">Signing key</label>"), "{mailgun}");
    assert!(!mailgun.contains("Webhook signing key"));
    let postmark = page(&t, "admin", "/settings/email?provider=postmark").await;
    assert!(required(&postmark, "server_token"));
    let twilio = page(&t, "admin", "/settings/texts?provider=twilio").await;
    for name in ["account", "auth_token", "number"] {
        assert!(required(&twilio, name), "{name}");
    }
    let telnyx = page(&t, "admin", "/settings/texts?provider=telnyx").await;
    for name in ["api_key", "public_key", "number"] {
        assert!(required(&telnyx, name), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_step_links_to_where_it_is_connected_and_publish_waits() {
    let (t, _fake) = {
        let fake = Fake::start().await;
        let t = setup_parts(
            tmpdir().join("highwest.db"),
            new_key(),
            KeyTiming::default(),
            fake.endpoints(),
            Some(TEST_SECRET),
            false,
        )
        .await;
        (t, fake)
    };
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "send_email", "subject": "Hi", "body": "Hi", "next": "b" },
                   "b": { "type": "add_task", "title": "Call them back", "next": null } } });
    let (_, v) = t
        .api_post(
            "/api/workflows",
            &t.person("admin"),
            json!({ "name": "Hello", "definition": def }),
        )
        .await;
    let at = format!("/workflows/{}", v["id"].as_i64().unwrap());
    let link = "<a href=\"/settings/email\">Connect email first.</a>";
    for path in [format!("{at}?step=a"), format!("{at}/publish")] {
        let seen = page(&t, "admin", &path).await;
        assert!(seen.contains(link), "{path}: {seen}");
    }
    // Only an admin can open Settings, so nobody else is sent there.
    let member = page(&t, "member", &format!("{at}?step=a")).await;
    assert!(member.contains("Connect email first.") && !member.contains(link));
    // The picker still marks what only an admin can add.
    let member = page(&t, "member", &format!("{at}?after=b&key=next")).await;
    let dead = "picker-disabled\" aria-disabled=\"true\"";
    assert!(member.contains(dead), "{member}");
    let picker = page(&t, "admin", &format!("{at}?after=b&key=next")).await;
    assert!(!picker.contains(dead), "{picker}");
    let publish = page(&t, "admin", &format!("{at}/publish")).await;
    assert!(
        publish.contains("<button class=\"btn btn-primary\" type=\"submit\" disabled>Publish"),
        "{publish}"
    );
    assert!(publish.contains("Add a task: Call them back"), "{publish}");
    // At the top, and on the step's own row.
    assert_eq!(publish.matches(link).count(), 2, "{publish}");

    assert_eq!(
        t.email_post("/settings/email", "admin", MAILGUN_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let publish = page(&t, "admin", &format!("{at}/publish")).await;
    assert!(
        publish.contains("<button class=\"btn btn-primary\" type=\"submit\">Publish"),
        "{publish}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_names_the_problem_of_a_step_that_did_not_change() {
    let (t, _fake) = mail_setup().await;
    let def = |days: u8| {
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "send_email", "subject": "Hi", "body": "Hi", "next": "b" },
                       "b": { "type": "wait", "for": { "days": days }, "next": null } } })
    };
    let id = t.live_workflow(def(1)).await;
    let (status, v) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &t.person("admin"),
            json!({ "definition": def(2) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, ..) = t.email_post("/settings/email/remove", "admin", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let seen = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    let link = "<a href=\"/settings/email\">Connect email first.</a>";
    assert_eq!(seen.matches(link).count(), 1, "{seen}");

    // A problem of the workflow as a whole is said once, not again beside the trigger's row.
    let bare =
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": null, "nodes": {} });
    let (status, v) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &t.person("admin"),
            json!({ "definition": bare }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let seen = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert_eq!(seen.matches("Add a step.").count(), 1, "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_step_title_is_asked_for_in_plain_words() {
    let t = setup().await;
    for (title, words) in [
        ("  ".to_owned(), "Add a title."),
        ("x".repeat(201), "Keep the title under 200 characters."),
    ] {
        let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "add_task", "title": title, "next": null } } });
        let (_, v) = t
            .api_post(
                "/api/workflows",
                &t.person("admin"),
                json!({ "name": "Task", "definition": def }),
            )
            .await;
        assert_eq!(v["problems"][0]["message"], words, "{v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_step_is_named_in_what_changes() {
    let t = setup().await;
    let task = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_task", "title": "Send the quote", "next": null } } });
    let id = t.live_workflow(task).await;
    let wait = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "b",
        "nodes": { "b": { "type": "wait", "for": { "days": 2 }, "next": null } } });
    let (status, v) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &t.person("admin"),
            json!({ "definition": wait }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let seen = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(seen.contains("Add a task: Send the quote"), "{seen}");
    assert!(seen.contains("Wait 2 days"), "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switches_save_by_themselves() {
    let t = setup().await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } });
    let id = t.live_workflow(def).await;
    let seen = page(&t, "admin", &format!("/workflows/{id}?panel=settings")).await;
    assert!(
        seen.contains(&format!(
            "<form class=\"reentry-form\" method=\"post\" action=\"/workflows/{id}/settings\" data-autosave>"
        )),
        "{seen}"
    );
    let req = Request::post(format!("/workflows/{id}/settings"))
        .header("x-tent-identity", t.person("admin"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ORIGIN, ISS)
        .header("sec-fetch-site", "same-origin")
        .header("x-hw-auto", "1")
        .body(Body::from("reentry=true"))
        .unwrap();
    assert_eq!(t.send(req).await.0, StatusCode::NO_CONTENT);
    // Saved, not only answered.
    let kept = page(&t, "admin", &format!("/workflows/{id}?panel=settings")).await;
    assert!(
        kept.contains("name=\"reentry\" value=\"true\" checked"),
        "{kept}"
    );
    let member = page(&t, "member", &format!("/workflows/{id}?panel=settings")).await;
    assert!(
        member.contains(&format!("action=\"/workflows/{id}/settings\">")),
        "{member}"
    );
    assert!(
        include_str!("../../assets/canvas.css")
            .contains(".flow-page.saves form[data-autosave]:not(.unsaved) .panel-foot button")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dates_read_one_way() {
    let t = setup().await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } });
    let id = t.live_workflow(def).await;
    let list = page(&t, "admin", "/workflows").await;
    assert!(
        list.contains("data-label=\"Total enrolled\">0</td>"),
        "{list}"
    );
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let (status, started) = t
        .api_post(
            &format!("/api/workflows/{id}/start"),
            &t.person("admin"),
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    t.sql("UPDATE runs SET started_at = 1900000000000").await;
    t.sql("UPDATE workflows SET created_at = 1900000000000")
        .await;
    let list = page(&t, "admin", "/workflows").await;
    assert!(
        list.contains("data-label=\"Total enrolled\">1</td>"),
        "{list}"
    );
    assert!(
        list.contains("data-label=\"Created\">17 Mar 2030</td>"),
        "{list}"
    );
    let runs = page(&t, "admin", &format!("/workflows/{id}/runs")).await;
    assert!(runs.contains("Sun 17 Mar 2030 at 5:46 PM"), "{runs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_reads_like_a_person_wrote_it() {
    let t = setup().await;
    t.add("member", "first_name=Ada&phone=%2B13035550142").await;
    let id = t.sql_i64("SELECT id FROM contacts").await;
    let seen = page(&t, "admin", &format!("/contacts/{id}")).await;
    assert!(seen.contains("(303) 555-0142"), "{seen}");
    assert!(seen.contains("added this contact"), "{seen}");
    assert!(!seen.contains("created contact"));
    assert!(
        page(&t, "admin", "/contacts")
            .await
            .contains("(303) 555-0142")
    );
    // The box holds it the same way; saving reads it back to the same number.
    assert!(
        page(&t, "admin", &format!("/contacts/{id}/edit"))
            .await
            .contains("value=\"(303) 555-0142\"")
    );
    // Only a whole US or Canadian number is rewritten.
    for other in ["+4520123456", "+1303555014", "+1303-555-01"] {
        t.sql(&format!("UPDATE contacts SET phone = '{other}'"))
            .await;
        let seen = page(&t, "admin", &format!("/contacts/{id}")).await;
        assert!(seen.contains(other), "{other}: {seen}");
    }
    t.sql("UPDATE activity SET actor = 'import:1' WHERE action = 'created contact'")
        .await;
    let seen = page(&t, "admin", &format!("/contacts/{id}")).await;
    assert!(seen.contains("Added by import"), "{seen}");
    assert!(!seen.contains("An import added"));
    let gone = page(&t, "admin", &format!("/contacts/{id}/delete")).await;
    assert!(
        gone.contains("the contact, notes, tags and tasks with their history."),
        "{gone}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_card_has_a_move_button() {
    let t = setup().await;
    t.add("member", "first_name=Ada").await;
    let id = t.sql_i64("SELECT id FROM contacts").await;
    let stage = t
        .sql_i64("SELECT id FROM stages WHERE kind = 'open' ORDER BY position LIMIT 1")
        .await;
    send(
        &t,
        "member",
        "/pipeline/deals",
        &format!("title=Site&contact_id={id}&value=10&currency=USD&stage_id={stage}&owner_email="),
    )
    .await;
    let deal = t.sql_i64("SELECT id FROM deals").await;
    let move_to =
        format!("<a class=\"btn btn-sm deal-move\" href=\"/pipeline/deals/{deal}/move\">Move</a>");
    assert!(page(&t, "member", "/pipeline").await.contains(&move_to));
    assert!(!page(&t, "viewer", "/pipeline").await.contains(&move_to));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contacts_offers_search_only_when_there_is_someone() {
    let t = setup().await;
    let empty = page(&t, "admin", "/contacts").await;
    assert!(!empty.contains("type=\"search\""), "{empty}");
    // A search that found nothing keeps the box it was typed in.
    let searched = page(&t, "admin", "/contacts?q=zed").await;
    assert!(searched.contains("type=\"search\""), "{searched}");
    t.add("member", "first_name=Ada").await;
    let some = page(&t, "admin", "/contacts").await;
    assert!(some.contains("placeholder=\"Search contacts\""), "{some}");
    t.sql("UPDATE contacts SET archived_at = 1").await;
    let archived = page(&t, "admin", "/contacts").await;
    assert!(archived.contains("type=\"search\""), "{archived}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_forms_page_says_what_a_form_is_for() {
    let t = setup().await;
    let seen = page(&t, "admin", "/settings/forms").await;
    assert!(
        seen.contains("Add a form to your website and new people land in Contacts."),
        "{seen}"
    );
}

#[test]
fn rough_edges_stay_smoothed() {
    let css = include_str!("../../assets/hw.css");
    let canvas = include_str!("../../assets/canvas.css");
    // R2: finished and unavailable read in the secondary colour, not faded.
    assert!(!css.contains(".state-done {"));
    assert!(css.contains(".state-running { color: var(--accent-text);"));
    assert!(!canvas.contains("opacity: .6"));
    assert!(canvas.contains(".picker-disabled .picker-title { color: var(--text-2); }"));
    // R3, R4, R6
    assert!(css.contains(".rows-compact > .row { padding-left: var(--s2);"));
    assert!(css.contains(".task-row .row-title > span:first-child { white-space: normal;"));
    assert!(css.contains(".stack > .field, .stack-sm > .field { margin: 0; }"));
    // R8
    let phone = css.rsplit("@media (max-width: 639px)").next().unwrap();
    for needed in [
        ".state-actions .link-quiet",
        ".deal-title",
        ".deal-contact",
        ".choice",
        ".menu-item",
        ".seg button",
        ".t-meta > a[href^=\"/settings\"]",
        ".note-box > summary, .step-problem a",
        "min-height: 44px",
    ] {
        assert!(phone.contains(needed), "{needed}");
    }
    assert!(canvas.contains(".picker-disabled, .picker-note a { min-height: 44px; }"));
}
