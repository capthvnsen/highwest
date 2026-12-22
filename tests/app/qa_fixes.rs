//! The QA walk of the signed-in pages: Today, Contacts, Pipeline, Calendar, Workflows and the
//! pages that say no. Made-up people; nothing is sent.

use super::canvas::{browser_fields, post};
use super::*;
use highwest::engine;

async fn seen(t: &T, role: &str, path: &str) -> (StatusCode, String) {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    (status, page)
}

async fn ok(t: &T, role: &str, path: &str) -> String {
    let (status, page) = seen(t, role, path).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

async fn contact(t: &T, form: &str) -> i64 {
    let (status, _, page) = t.add("admin", form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    t.sql_i64("SELECT max(id) FROM contacts").await
}

async fn sam(t: &T) {
    t.sql(
        "INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam Stone', 1)",
    )
    .await;
}

fn edit_form(first: &str, email: &str, phone: &str, owner: &str) -> String {
    format!(
        "first_name={first}&last_name=&email={}&phone={}&company=&owner_email={}",
        fe(email),
        fe(phone),
        fe(owner)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_names_each_owner_dates_old_tasks_with_their_year_and_drops_archived_contacts() {
    let t = setup().await;
    sam(&t).await;
    let ada = contact(&t, "first_name=Ada").await;
    let bo = contact(&t, "first_name=Bo").await;
    for (id, title, owner) in [(ada, "Call Ada", "sam%40example.com"), (bo, "Call Bo", "")] {
        let form = format!(
            "title={}&due_date=2020-01-01&owner_email={owner}",
            fe(title)
        );
        let (status, _) = t
            .page_post(&format!("/contacts/{id}/tasks"), "admin", &form)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    let today = ok(&t, "member", "/today").await;
    for words in [
        "Call Ada",
        "Sam Stone",
        "Call Bo",
        "Unassigned",
        "Overdue · Wed 1 Jan 2020",
    ] {
        assert!(today.contains(words), "{words}: {today}");
    }
    let (status, _) = t
        .page_post(&format!("/contacts/{ada}/archive"), "admin", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let today = ok(&t, "member", "/today").await;
    assert!(!today.contains("Call Ada"), "{today}");
    assert!(today.contains("Call Bo"), "{today}");
    assert!(today.contains("<span class=\"t-meta\">1</span>"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mistyped_address_or_a_refusal_is_a_page_in_the_app_with_the_way_back() {
    let t = setup().await;
    for (path, back) in [
        ("/workflows/new", "Back to Workflows"),
        ("/workflows/abc", "Back to Workflows"),
        ("/contacts/abc", "Back to Contacts"),
        ("/settings/forms/99999999999999999999", "Back to Settings"),
        ("/nope", "Back to Today"),
    ] {
        let (status, page) = seen(&t, "admin", path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {page}");
        for words in [
            "This page doesn",
            "Not found · HighWest",
            back,
            "Skip to content",
        ] {
            assert!(page.contains(words), "{path} {words}: {page}");
        }
        assert!(!page.contains("Try again"), "{path}: {page}");
    }
    let (status, page) = seen(&t, "member", "/settings").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for words in ["No access · HighWest", "Ask an admin", "Back to Today"] {
        assert!(page.contains(words), "{words}: {page}");
    }
    let (status, page) = seen(&t, "viewer", "/pipeline/deals/new").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for words in [
        "You can see the pipeline but not change it.",
        "Back to Pipeline",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
    // A form sent to a bad address still says it couldn't be read.
    let (status, _) = t.page_post("/contacts/abc/notes", "admin", "body=Hi").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_to_another_contacts_email_or_phone_links_to_that_contact() {
    let t = setup().await;
    let ada = contact(
        &t,
        "first_name=Ada&email=ada%40example.com&phone=5035550100",
    )
    .await;
    let bo = contact(&t, "first_name=Bo").await;
    let edit = format!("/contacts/{bo}/edit");
    for form in [
        edit_form("Bo", "ada@example.com", "", ""),
        edit_form("Bo", "", "(503) 555-0100", ""),
    ] {
        let (status, page) = t.page_post(&edit, "admin", &form).await;
        assert_eq!(status, StatusCode::CONFLICT, "{page}");
        assert!(
            page.contains(&format!("<a href=\"/contacts/{ada}\">Open contact</a>")),
            "{page}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_already_there_is_said_and_commas_and_long_tags_are_refused() {
    let t = setup().await;
    let ada = contact(&t, "first_name=Ada").await;
    let tags = format!("/contacts/{ada}/tags");
    assert_eq!(
        t.page_post(&tags, "admin", "tag=VIP&action=add").await.0,
        StatusCode::SEE_OTHER
    );
    let (status, page) = t.page_post(&tags, "admin", "tag=vip&action=add").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(page.contains("It already has this tag."), "{page}");
    let (status, page) = t.page_post(&tags, "admin", "tag=a%2Cb&action=add").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Tags can"), "{page}");
    let long = "x".repeat(51);
    let (status, page) = t
        .page_post(&tags, "admin", &format!("tag={long}&action=add"))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Keep tags to 50 characters."), "{page}");
    // One made before the rule still comes off.
    t.sql(&format!(
        "INSERT INTO contact_tags (contact_id, tag) VALUES ({ada}, 'a,b')"
    ))
    .await;
    assert_eq!(
        t.page_post(&tags, "admin", "tag=a%2Cb&action=remove")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(t.tags(ada).await, ["vip"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_takes_the_name_in_any_case() {
    let t = setup().await;
    let ada = contact(&t, "first_name=Ada&last_name=Lane").await;
    let (status, to) = t
        .page_post(
            &format!("/contacts/{ada}/delete"),
            "admin",
            "name=+ada+LANE+",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_list_goes_back_a_page() {
    let t = setup().await;
    t.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 120)
         INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at)
         SELECT 'P' || printf('%03d', i), '', '', 'manual', i, i FROM n",
    )
    .await;
    let link = |page: &str, words: &str| {
        let at = page
            .find(&format!("\">{words}</a>"))
            .unwrap_or_else(|| panic!("no {words}: {page}"));
        let start = page[..at].rfind("href=\"").unwrap() + 6;
        page[start..at].replace("&amp;", "&")
    };
    let first = ok(&t, "admin", "/contacts").await;
    assert!(!first.contains("Previous page"), "{first}");
    let second = ok(&t, "admin", &link(&first, "Next page")).await;
    let third = ok(&t, "admin", &link(&second, "Next page")).await;
    assert!(third.contains("P020") && !third.contains("P021"), "{third}");
    let back = ok(&t, "admin", &link(&third, "Previous page")).await;
    assert!(back.contains("P070") && back.contains("P021"), "{back}");
    assert!(!back.contains("P071") && !back.contains("P020"), "{back}");
    assert_eq!(link(&back, "Next page"), link(&second, "Next page"));
    // Back from the second page is the first page itself.
    let path = link(&second, "Previous page");
    let (status, h, _) = t.get(&path, Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h.get(header::LOCATION).unwrap(), "/contacts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_owner_is_named_on_the_timeline() {
    let t = setup().await;
    sam(&t).await;
    let ada = contact(&t, "first_name=Ada").await;
    let (status, _) = t
        .page_post(
            &format!("/contacts/{ada}/edit"),
            "admin",
            &edit_form("Ada", "", "", "sam@example.com"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = ok(&t, "admin", &format!("/contacts/{ada}")).await;
    assert!(
        page.contains("Ada Lane changed the owner to Sam Stone"),
        "{page}"
    );
    assert!(!page.contains("edited contact"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_note_is_folded_on_the_timeline() {
    let t = setup().await;
    let ada = contact(&t, "first_name=Ada").await;
    let body = "word ".repeat(200);
    let (status, _) = t
        .page_post(
            &format!("/contacts/{ada}/notes"),
            "admin",
            &format!("body={}", fe(&body)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let page = ok(&t, "admin", &format!("/contacts/{ada}")).await;
    assert!(page.contains("details class=\"long-note\""), "{page}");
    assert!(
        page.contains("word\u{2026} <span class=\"link\">Show all</span>"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_publish_problem_leads_to_its_step_and_an_empty_name_is_refused() {
    let t = setup().await;
    let admin = t.person("admin");
    let def = json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_task", "title": "", "next": null } } });
    let id =
        t.db.call(move |c| Ok(engine::create(c, "Test", &def, ADMIN, T0)?.0))
            .await
            .unwrap();
    let publish = ok(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(publish.contains("Review and publish"), "{publish}");
    assert!(
        publish.contains(&format!("<a href=\"/workflows/{id}?step=a\">")),
        "{publish}"
    );
    // The top lists every problem in order, each with its step, and the settings that fix one.
    let two = json!({ "v": 2, "triggers": [], "start": "b", "nodes": {
        "b": { "type": "send_email", "subject": "Hi", "body": "Hi", "purpose": "service", "next": "a" },
        "a": { "type": "add_task", "title": "", "next": null } } });
    let other =
        t.db.call(move |c| Ok(engine::create(c, "Two", &two, ADMIN, T0)?.0))
            .await
            .unwrap();
    let publish = ok(&t, "admin", &format!("/workflows/{other}/publish")).await;
    let top = publish.split("What changes").next().unwrap();
    let said: Vec<&str> = [
        format!("<p><a href=\"/workflows/{other}?trigger=0\">Trigger</a>: Pick a trigger.</p>"),
        format!("<p><a href=\"/workflows/{other}?step=b\">Step 1, Send email</a>: <a href=\"/settings/email\">Connect email first.</a></p>"),
        format!("<p><a href=\"/workflows/{other}?step=a\">Step 2, Add a task</a>: "),
    ]
    .iter()
    .map(|line| top.split_once(line).unwrap_or_else(|| panic!("{line}: {top}")).0)
    .collect();
    assert!(said.is_sorted_by_key(|before| before.len()), "{top}");
    // Each step still says its own below.
    assert_eq!(publish.matches("class=\"step-problem\"").count(), 2);
    let editor = ok(&t, "admin", &format!("/workflows/{id}")).await;
    let mut fields = browser_fields(&editor, "aria-label=\"Name\"");
    fields.retain(|(name, _)| name != "name");
    fields.push(("name".into(), "  ".into()));
    let (status, _, page) = post(&t, &admin, &format!("/workflows/{id}/name"), &fields).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Give it a name."), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn this_weeks_calendar_marks_today() {
    let t = setup().await;
    super::calendar::team_with(&t, "sam@example.com").await;
    let now = highwest::now_ms();
    t.sql(&format!(
        "INSERT INTO bookings (kind, person_email, start_at, end_at, source, created_at, updated_at)
           VALUES ('block', 'sam@example.com', {now} - 60000, {now} + 60000, 'staff', 1, 1)"
    ))
    .await;
    let page = ok(&t, "member", "/calendar").await;
    assert_eq!(page.matches("aria-current=\"date\"").count(), 1, "{page}");
    assert!(page.contains("badge badge-accent\">Today"), "{page}");
    let page = ok(&t, "member", "/calendar?week=2020-01-06").await;
    assert!(!page.contains("aria-current=\"date\""), "{page}");
}
