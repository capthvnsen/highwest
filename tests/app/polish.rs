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
        workflows.matches("New workflow</button>").count(),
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
