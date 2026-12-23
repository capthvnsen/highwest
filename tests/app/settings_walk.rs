//! The Settings and Setup check walk: a secret shown once stays on screen, nothing offers a
//! form that can't save, and each refusal names its box. Made-up people; nothing is sent.

use super::*;

async fn without_secret() -> T {
    setup_parts(
        tmpdir().join("highwest.db"),
        new_key(),
        KeyTiming::default(),
        closed_endpoints(),
        None,
        false,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_key_is_not_lost_to_a_theme_switch() {
    let t = setup().await;
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(apps.contains("action=\"/theme\""), "{apps}");
    let (status, page) = t
        .page_post("/settings/keys", "admin", "name=Zapier&access=read")
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Key made"), "{page}");
    assert!(!page.contains("action=\"/theme\""), "{page}");
    assert!(
        page.contains("Change the theme once you leave this page."),
        "{page}"
    );
    // The name box refuses a long name out loud instead of cutting it.
    let form = t.page_of_admin("/settings/keys/new").await;
    assert!(!form.contains("maxlength=\"60\""), "{form}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_secret_settings_say_what_the_server_needs() {
    let t = without_secret().await;
    let needs = "HighWest needs the HW_SECRET setting";
    let apps = t.page_of_admin("/settings/apps").await;
    assert!(apps.contains(needs), "{apps}");
    assert!(!apps.contains("href=\"/settings/apps/new\""), "{apps}");
    let new = t.page_of_admin("/settings/apps/new").await;
    assert!(
        new.contains(needs) && !new.contains("name=\"url\""),
        "{new}"
    );
    let (status, page) = t
        .page_post(
            "/settings/apps",
            "admin",
            "url=https%3A%2F%2Fexample.com%2Fhook&contact.created=on",
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        page.contains(needs) && !page.contains("name=\"url\""),
        "{page}"
    );
    for path in ["/settings/email", "/settings/texts", "/settings/cx"] {
        let page = t.page_of_admin(path).await;
        assert!(page.contains(needs), "{path}: {page}");
    }
    // Only an admin can do anything about it.
    let (_, _, cx) = t.get("/settings/cx", Some(&t.person("member"))).await;
    assert!(!cx.contains("HW_SECRET"), "{cx}");
    // Setup check says it too, instead of a button back to a page that can't connect.
    let check = t.page_of_admin("/setup").await;
    assert!(check.contains(needs), "{check}");
    assert!(
        !check.contains("Connect email</a>") && !check.contains("Connect texts</a>"),
        "{check}"
    );
    // With the secret, the buttons are there.
    let t = setup().await;
    let check = t.page_of_admin("/setup").await;
    assert!(
        check.contains("Connect email</a>") && !check.contains("HW_SECRET"),
        "{check}"
    );
    assert!(
        t.page_of_admin("/settings/apps")
            .await
            .contains("href=\"/settings/apps/new\"")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_form_name_keeps_the_saved_name_in_the_headings() {
    let t = setup().await;
    let (status, to) = t.page_post("/settings/forms", "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/forms/1?new")
    );
    let fresh = t.page_of_admin(&to).await;
    assert!(fresh.contains("autofocus"), "{fresh}");
    assert!(
        !t.page_of_admin("/settings/forms/1")
            .await
            .contains("autofocus")
    );
    let (status, page) = t
        .page_post("/settings/forms/1", "admin", "name=&field_email=required")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Give the form a name."), "{page}");
    assert!(
        page.contains("<h1 class=\"t-page\">Website form</h1>"),
        "{page}"
    );
    assert!(
        page.contains("<title>Website form · HighWest</title>"),
        "{page}"
    );
    assert!(
        page.contains("<span aria-current=\"page\">Website form</span>"),
        "{page}"
    );
    // Only the name box is marked, not the Name field's own picker.
    assert_eq!(page.matches("aria-invalid=\"true\"").count(), 1, "{page}");
    let (status, page) = t
        .page_post(
            "/settings/forms/1",
            "admin",
            "name=Quote&field_email=required&field_phone=optional&consent_on=yes&consent_text=",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Write what people agree to."), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn business_settings_show_every_problem_and_name_its_box() {
    let t = setup().await;
    let (status, page) = t
        .page_post(
            "/settings",
            "admin",
            "time_zone=UTC&business_name=Shop&hours_from=&hours_until=&email_limit=99999&text_limit=900",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for words in [
        "Sending times: pick a time to send messages from and until.",
        "Emails a day: use a number from 1 to 2,000.",
        "Texts a day: use a number from 1 to 500.",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
    // Both time boxes, both limits.
    assert_eq!(page.matches("aria-invalid=\"true\"").count(), 4, "{page}");
    assert!(
        page.contains("<title>Business · HighWest</title>"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabs_titles_and_breadcrumbs_use_one_name() {
    let t = setup().await;
    for (path, name) in [
        ("/settings", "Business"),
        ("/settings/apps", "Apps"),
        ("/settings/import-export", "Import"),
    ] {
        let page = t.page_of_admin(path).await;
        assert!(
            page.contains(&format!("<title>{name} · HighWest</title>"))
                && page.contains(&format!("<span aria-current=\"page\">{name}</span>")),
            "{path}: {page}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_with_nothing_to_add_says_so_and_names_its_rows() {
    let t = setup().await;
    let admin = t.person("admin");
    let (status, _, page) = t
        .post_csv(
            "/settings/import-export/preview",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            b"name,email\nPat Lee,bad-email\n",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("<td>Pat Lee</td>"), "{page}");
    assert!(
        page.contains("Nothing in this file can be imported."),
        "{page}"
    );
    assert!(!page.contains("Import contacts</button>"), "{page}");
    let form = t.page_of_admin("/settings/import-export").await;
    assert!(form.contains("Up to 5 MB and 50,000 rows."), "{form}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_check_sits_under_settings_and_says_done_once() {
    let t = setup().await;
    let page = t.page_of_admin("/setup").await;
    assert!(
        page.contains("<a href=\"/settings\" aria-current=\"page\">"),
        "{page}"
    );
    assert!(
        page.contains("<a href=\"/settings\">Settings</a>"),
        "{page}"
    );
    // Every card is one heading with its state.
    assert!(!page.contains("<h3"), "{page}");
    assert_eq!(
        page.matches("<h2 class=\"t-section\">").count(),
        6,
        "{page}"
    );
    // Said through `saved`, which the script takes off the address.
    let (status, to) = t.page_post("/setup/workflow", "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/setup?saved=workflow")
    );
    assert!(include_str!("../../assets/hw.js").contains("location.search.includes(\"saved=\")"));
    let (status, _, page) = t.get("/setup", Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(page.contains("Ask an admin"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_hears_no_before_anything_about_the_form_and_is_not_told_to_write() {
    let t = setup().await;
    let (status, _) = t
        .page_post("/contacts/1/opt-out/remove", "viewer", "")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, _, page) = t.get("/conversations", Some(&t.person("viewer"))).await;
    assert!(
        page.contains("No conversations yet.") && !page.contains("Open a contact to write."),
        "{page}"
    );
    let (_, _, page) = t.get("/conversations", Some(&t.person("member"))).await;
    assert!(page.contains("Open a contact to write."), "{page}");
}
