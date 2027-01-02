//! The Contacts table: saved lists, paging by name, and what can be done to ticked contacts.

use super::*;

async fn named(t: &T, n: u32) {
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < {n})
         INSERT INTO contacts (first_name, last_name, email, source, created_at, updated_at)
         SELECT 'P' || printf('%03d', i), '', 'p' || i || '@example.com', 'manual', {n} - i, {n} - i
         FROM n"
    ))
    .await;
}

/// The names drawn, in the order they are drawn.
fn names(page: &str) -> Vec<String> {
    page.split("class=\"who-name\">")
        .skip(1)
        .map(|s| s[..s.find('<').unwrap()].to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_lists_are_shared_validated_and_kept_from_viewers() {
    let t = setup().await;
    named(&t, 2).await;
    t.sql("INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'vip')")
        .await;
    let add = "name=Best&tag=VIP&sort=name";
    let (status, _) = t.page_post("/contacts/lists", "viewer", add).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, to) = t.page_post("/contacts/lists", "member", add).await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/contacts?tag=vip&sort=name")
    );
    let page = t.page_of_admin(&to).await;
    assert_eq!(names(&page), ["P001"]);
    assert!(
        page.contains("<a href=\"/contacts?tag=vip&amp;sort=name\" aria-current=\"page\">Best</a>"),
        "{page}"
    );
    for (form, why) in [
        ("name=best&tag=vip", "already a list with that name"),
        ("name=Everyone", "Search, filter or sort"),
        ("name=&tag=vip", "Give the list a name"),
        (
            "name=Theirs&owner=nobody%40example.com",
            "Pick someone in Owner.",
        ),
    ] {
        let (status, page) = t.page_post("/contacts/lists", "member", form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{form}: {page}");
        assert!(page.contains(why), "{why}: {page}");
    }
    let id = t.sql_i64("SELECT id FROM contact_lists").await;
    let delete = format!("/contacts/lists/{id}/delete");
    assert_eq!(
        t.page_post(&delete, "viewer", "").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_post(&delete, "member", "").await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contact_lists").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sorting_by_name_or_age_pages_both_ways() {
    let t = setup().await;
    named(&t, 60).await;
    let link = |page: &str, words: &str| {
        let at = page
            .find(&format!("\">{words}</a>"))
            .unwrap_or_else(|| panic!("no {words}: {page}"));
        let start = page[..at].rfind("href=\"").unwrap() + 6;
        page[start..at].replace("&amp;", "&")
    };
    // P001 is the newest.
    for sort in ["name", "newest"] {
        let first = t.page_of_admin(&format!("/contacts?sort={sort}")).await;
        assert!(first.contains(">60 contacts</span>"), "{first}");
        assert_eq!(names(&first)[0], "P001", "{sort}");
        let second = t.page_of_admin(&link(&first, "Next page")).await;
        assert_eq!(names(&second)[0], "P051", "{sort}");
        assert_eq!(names(&second).len(), 10, "{sort}");
        let back = link(&second, "Previous page");
        assert!(back.contains(&format!("sort={sort}")), "{back}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ticked_contacts_are_changed_together_after_a_person_is_told_what_starts() {
    let t = setup().await;
    t.live_workflow(tagger("vip", "hot")).await;
    let a = t.contact_at("a@example.com", ADMIN, T0).await;
    let b = t.contact_at("b@example.com", ADMIN, T0).await;
    let post = async |role: &str, rest: &str| {
        t.page_post(
            "/contacts/bulk",
            role,
            &format!("id={a}&id={b}&back=%2Fcontacts%3Fsort%3Dname&{rest}"),
        )
        .await
    };
    let tagged = "SELECT count(*) FROM contact_tags WHERE tag = 'vip'";

    assert_eq!(
        post("viewer", "action=tag&bulk_tag=vip&sure=1").await.0,
        StatusCode::FORBIDDEN
    );
    let (status, asked) = post("member", "action=tag&bulk_tag=VIP").await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    assert!(asked.contains("Add the tag vip to 2 contacts?"), "{asked}");
    assert!(asked.contains("<li>Test</li>"), "{asked}");
    assert_eq!(t.sql_i64(tagged).await, 0, "asking changes nothing");
    let (status, to) = post("member", "action=tag&bulk_tag=vip&sure=1").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/contacts?sort=name")
    );
    assert_eq!(t.sql_i64(tagged).await, 2);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 2);
    post("member", "action=untag&bulk_tag=vip").await;
    assert_eq!(t.sql_i64(tagged).await, 0);

    let (status, page) = post("member", "action=owner&bulk_owner=nobody%40example.com").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    post("member", "action=owner&bulk_owner=__none").await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE owner_email IS NULL")
            .await,
        2
    );

    let (_, asked) = post("member", "action=archive").await;
    assert!(asked.contains("Archive 2 contacts?"), "{asked}");
    let archived = "SELECT count(*) FROM contacts WHERE archived_at IS NOT NULL";
    assert_eq!(t.sql_i64(archived).await, 0);
    post("member", "action=archive&sure=1").await;
    assert_eq!(t.sql_i64(archived).await, 2);

    let (status, _) = t
        .page_post("/contacts/bulk", "member", "action=archive&sure=1")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Only ever back to Contacts.
    let (_, to) = t
        .page_post(
            "/contacts/bulk",
            "member",
            &format!("id={a}&action=untag&bulk_tag=x&back=https%3A%2F%2Fexample.com"),
        )
        .await;
    assert_eq!(to, "/contacts");
}
