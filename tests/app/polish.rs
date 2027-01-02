//! Polish from the second walk and the removals review: empty pages that explain themselves, one
//! control for one choice, numbers read one way, and nothing offered that can't be used.
//! Made-up people; nothing is sent.

use super::calendar::{booking_form, day, team_with};
use super::once::filled;
use super::*;

async fn seen(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

async fn contact(t: &T, name: &str) -> i64 {
    t.sql(&format!(
        "INSERT INTO contacts (first_name, last_name, phone, company, source, created_at, updated_at)
         VALUES ('{name}', '', NULL, '', 'manual', 1, 1)"
    ))
    .await;
    t.sql_i64("SELECT max(id) FROM contacts").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_list_offers_its_button_once_and_says_what_goes_there() {
    let t = setup().await;
    let forms = seen(&t, "admin", "/settings/forms").await;
    assert_eq!(forms.matches("Add form</button>").count(), 1, "{forms}");
    let workflows = seen(&t, "admin", "/workflows").await;
    assert_eq!(
        workflows.matches("Create workflow</button>").count(),
        1,
        "{workflows}"
    );
    let types = seen(&t, "admin", "/calendar/types").await;
    assert_eq!(types.matches("Add booking type</a>").count(), 1, "{types}");
    assert!(
        types.contains("A booking type is something people book, like a call or a visit."),
        "{types}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_contact_list_needs_no_search_beside_it() {
    let t = setup().await;
    team_with(&t, "sam@example.com").await;
    contact(&t, "Ada").await;
    contact(&t, "Grace").await;
    for path in ["/pipeline/deals/new", "/calendar/new"] {
        let page = seen(&t, "member", path).await;
        assert!(!page.contains("name=\"contact_q\""), "{path}: {page}");
        // A search under way keeps its box, so it can be cleared.
        let page = seen(&t, "member", &format!("{path}?contact_q=Ada")).await;
        assert!(page.contains("name=\"contact_q\""), "{path}: {page}");
    }
    t.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at)
         SELECT 'Person' || i, '', '', 'manual', 1, 1 FROM n",
    )
    .await;
    for path in ["/pipeline/deals/new", "/calendar/new"] {
        let page = seen(&t, "member", path).await;
        assert!(page.contains("name=\"contact_q\""), "{path}: {page}");
    }
    // Boxes for a new person sit together, so an existing one can put them away.
    let page = seen(&t, "member", "/calendar/new").await;
    assert!(page.contains("<div class=\"new-contact\">"), "{page}");
    assert!(
        include_str!("../../assets/hw.css")
            .contains(".new-contact:not(:has(input:not(:placeholder-shown)))")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_outside_working_hours_says_so_once_made() {
    let t = setup().await;
    let kind = team_with(&t, "sam@example.com").await;
    for (ahead, time, outside) in [(7, "10:00", false), (8, "20:00", true)] {
        let body = booking_form(kind, "sam@example.com", day(ahead), time, "Ada");
        let (status, to, page) = t.submit("admin", "/calendar/new", &body).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{time}: {page}");
        assert_eq!(to.contains("saved=outside"), outside, "{time}: {to}");
        let week = seen(&t, "admin", &to).await;
        assert_eq!(
            week.contains("This booking is outside working hours."),
            outside,
            "{time}: {week}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_shows_only_for_the_number_it_was_given_for() {
    let t = setup().await;
    let ada = contact(&t, "Ada").await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '+13035550142', text_consent = 'yes', text_consent_phone = '+13035550142',
           text_consent_at = 1000, text_consent_note = 'Website form form, version 2' WHERE id = {ada}"
    ))
    .await;
    let path = format!("/contacts/{ada}");
    let page = seen(&t, "member", &path).await;
    // The wording is in the history, so the card doesn't say it again. The box under "Change
    // consent" still holds the record as it is stored.
    assert!(
        page.contains("value=\"Website form form, version 2\"")
            && !page.contains(">Website form, version 2<"),
        "{page}"
    );
    let edit = seen(&t, "member", &format!("{path}/edit")).await;
    assert!(edit.contains("value=\"(303) 555-0142\""), "{edit}");

    t.sql(&format!(
        "UPDATE contacts SET phone = '+13035550199' WHERE id = {ada}"
    ))
    .await;
    let page = seen(&t, "member", &path).await;
    assert!(page.contains("No consent for this number"), "{page}");
    assert!(!page.contains("Website form, version 2"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_page_of_lines_said_elsewhere_still_shows_them() {
    let t = setup().await;
    let ada = contact(&t, "Ada").await;
    t.sql(&format!(
        "INSERT INTO activity (at, actor, action, object) VALUES (100, 'form:1', 'created contact', 'contact:{ada}');
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30)
         INSERT INTO activity (at, actor, action, object)
         SELECT 1000 + i, 'person:admin@example.com', 'edited contact', 'contact:{ada}' FROM n"
    ))
    .await;
    let first = seen(&t, "admin", &format!("/contacts/{ada}")).await;
    let end = first
        .find("\">Older</a>")
        .unwrap_or_else(|| panic!("no Older link: {first}"));
    let start = first[..end].rfind("href=\"").unwrap() + "href=\"".len();
    let older = first[start..end].replace("&amp;", "&");
    let page = seen(&t, "admin", &older).await;
    assert!(page.contains("added this contact"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asking_for_consent_again_brings_back_the_wording_last_used() {
    let t = setup().await;
    let new = "/settings/forms";
    let body = filled(&t.page_of_admin(new).await, new, &[]);
    let (status, to, page) = t.submit("admin", new, &body).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let path = to.split('?').next().unwrap().to_owned();
    for consent in ["yes", ""] {
        let body = filled(
            &t.page_of_admin(&path).await,
            &path,
            &[
                ("name", "Contact us"),
                ("field_email", "required"),
                ("field_phone", "optional"),
                ("consent_on", consent),
                ("consent_text", "Text me about my cake."),
                ("enabled", "yes"),
            ],
        );
        let (status, _, page) = t.submit("admin", &path, &body).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    let page = t.page_of_admin(&path).await;
    assert!(page.contains("Text me about my cake.</textarea>"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_who_cannot_change_a_thing_is_not_shown_a_box_for_it() {
    let t = setup().await;
    let new = "/workflows";
    let body = filled(&t.page_of_admin(new).await, new, &[]);
    let (status, to, page) = t.submit("admin", new, &body).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let path = to.split('?').next().unwrap().to_owned();

    let viewer = seen(&t, "viewer", &path).await;
    assert!(!viewer.contains("input workflow-name"), "{viewer}");
    assert!(
        viewer.contains("You can see workflows but not change them."),
        "{viewer}"
    );
    let member = seen(&t, "member", &format!("{path}?panel=settings")).await;
    assert!(member.contains("Only an admin changes these."), "{member}");

    // A viewer's task has nothing that looks like a box to tick.
    let ada = contact(&t, "Ada").await;
    t.sql(&format!(
        "INSERT INTO tasks (contact_id, title, due_date, owner_email, created_by, created_at)
         VALUES ({ada}, 'Ring the baker', '2000-01-01', 'viewer@example.com', 'person:admin@example.com', 1)"
    ))
    .await;
    let today = seen(&t, "viewer", "/today").await;
    assert!(today.contains("Ring the baker"), "{today}");
    assert!(!today.contains("task-check"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_page_can_be_skipped_to_and_a_dead_end_has_its_icon() {
    let t = setup().await;
    let page = seen(&t, "member", "/contacts").await;
    assert!(
        page.contains("href=\"#content\">Skip to content</a>") && page.contains("id=\"content\""),
        "{page}"
    );
    let (status, _, page) = t.get("/contacts/999", Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("logo-tile.svg"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticked_task_lands_back_on_its_list() {
    let t = setup().await;
    let ada = contact(&t, "Ada").await;
    let (status, to) = t
        .sends(
            &format!("/contacts/{ada}/tasks"),
            "member",
            &[("title", "Call back"), ("due_date", "2026-01-05")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    t.sql(&format!(
        "INSERT INTO deals (contact_id, stage_id, title, position, created_at, updated_at)
         SELECT {ada}, min(id), 'Roof', 1, 1, 1 FROM stages"
    ))
    .await;
    for path in [format!("/contacts/{ada}"), "/today".to_owned()] {
        let page = seen(&t, "member", &path).await;
        assert!(
            page.contains("data-land=\"?saved=task#tasks\""),
            "{path}: {page}"
        );
    }
    // The address it lands on is a page with the list in it.
    for path in [
        format!("/contacts/{ada}"),
        "/today".to_owned(),
        "/pipeline/deals/1".to_owned(),
    ] {
        let page = seen(&t, "member", &format!("{path}?saved=task")).await;
        assert_eq!(page.matches("id=\"tasks\"").count(), 1, "{path}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_deal_with_nobody_to_pick_leads_to_adding_a_contact() {
    let t = setup().await;
    let hint = "Add a <a href=\"/contacts/new\">contact</a> first.";
    let page = seen(&t, "member", "/pipeline/deals/new").await;
    assert!(page.contains(hint), "{page}");
    // A search that finds nobody is not an empty list of contacts.
    let page = seen(&t, "member", "/pipeline/deals/new?contact_q=Zed").await;
    assert!(!page.contains(hint), "{page}");
    contact(&t, "Ada").await;
    let page = seen(&t, "member", "/pipeline/deals/new").await;
    assert!(!page.contains(hint), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_box_is_marked_so_the_cursor_goes_to_it() {
    let t = setup().await;
    let ada = contact(&t, "Ada").await;
    let marked = |page: &str, name: &str| {
        page.split('<').any(|tag| {
            tag.contains(&format!("name=\"{name}\"")) && tag.contains("aria-invalid=\"true\"")
        })
    };
    let (status, page) = t
        .sends(
            &format!("/contacts/{ada}/tags"),
            "member",
            &[("action", "add"), ("tag", " ")],
        )
        .await;
    assert_ne!(status, StatusCode::SEE_OTHER);
    assert!(marked(&page, "tag"), "{page}");
    t.sql(&format!(
        "INSERT INTO deals (contact_id, stage_id, title, position, created_at, updated_at)
         SELECT {ada}, min(id), 'Roof', 1, 1, 1 FROM stages"
    ))
    .await;
    for (title, value, bad, good) in [("", "5", "title", "value"), ("Roof", "x", "value", "title")]
    {
        let (status, page) = t
            .sends(
                "/pipeline/deals/1",
                "member",
                &[("title", title), ("value", value), ("owner_email", "")],
            )
            .await;
        assert_ne!(status, StatusCode::SEE_OTHER);
        assert!(marked(&page, bad) && !marked(&page, good), "{bad}: {page}");
    }
}

#[test]
fn boxes_a_choice_makes_pointless_are_put_away() {
    let css = include_str!("../../assets/hw.css");
    for rule in [
        "form:has([name=\"call_mode\"]:checked):not(:has([value=\"forward\"]:checked)) .for-forward",
        "form:has([name=\"call_mode\"]:checked):not(:has([value=\"receptionist\"]:checked)) .for-receptionist",
        ".choice:has([name=\"everything\"]:checked) ~ fieldset",
        "form:has(#kind option:checked:not([value=\"choice\"])) .field:has(#options) { display: none; }",
    ] {
        assert!(css.contains(rule), "{rule}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_deal_marks_only_the_boxes_that_hold_the_deals_own_words() {
    let t = setup().await;
    let ada = contact(&t, "Ada").await;
    t.sql(&format!(
        "INSERT INTO deals (contact_id, stage_id, title, value_cents, position, created_at, updated_at)
         SELECT {ada}, min(id), 'Roof', 5000, 1, 1, 1 FROM stages"
    ))
    .await;
    // Which of title, value and owner Escape may close over unless they change.
    let own = |page: &str| {
        ["deal-title", "deal-value", "deal-owner"].map(|id| {
            page.contains(&format!(
                "<div class=\"field\" data-saved><label for=\"{id}\""
            ))
        })
    };
    assert_eq!(
        own(&seen(&t, "member", "/pipeline/deals/1").await),
        [true, true, true]
    );
    for (title, value, kept) in [
        ("", "50.00", [false, true, true]),
        ("New roof", "x", [false, false, true]),
    ] {
        let (status, page) = t
            .sends(
                "/pipeline/deals/1",
                "member",
                &[("title", title), ("value", value), ("owner_email", "")],
            )
            .await;
        assert_ne!(status, StatusCode::SEE_OTHER);
        assert_eq!(own(&page), kept, "{page}");
    }
}

#[test]
fn a_contact_reads_in_the_order_it_is_drawn() {
    let css = include_str!("../../assets/hw.css");
    assert!(!css.contains("order: -1"));
}
