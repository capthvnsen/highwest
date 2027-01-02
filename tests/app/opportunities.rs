//! The Opportunities board and list: search, filters, sort and status.

use super::*;

/// An opportunity in one of the first pipeline's stages (1 New, 2 Talking, 3 Won, 4 Lost).
async fn put(t: &T, contact: i64, title: &str, stage: i64, dollars: i64, owner: Option<&str>) {
    let owner = owner.map_or("NULL".to_owned(), |o| format!("'{o}'"));
    let cents = dollars * 100;
    t.sql(&format!(
        "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, owner_email, position, created_at, updated_at)
         VALUES ({contact}, '{title}', {cents}, 'USD', {stage}, {owner}, {cents}, {cents}, {cents})"
    ))
    .await;
}

/// The titles drawn, in the order they are drawn.
fn titles(page: &str) -> Vec<String> {
    page.split("class=\"deal-title\" href=\"")
        .skip(1)
        .map(|s| s[s.find('>').unwrap() + 1..s.find('<').unwrap()].to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_board_and_list_narrow_by_search_filters_and_status_with_matching_totals() {
    let t = setup().await;
    let tok = t.person("admin");
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET source = 'form', phone = '+15550100142' WHERE id = {bo}"
    ))
    .await;
    put(&t, ada, "Kitchen", 1, 4800, Some("admin@example.com")).await;
    put(&t, bo, "Roof", 2, 12000, None).await;
    put(&t, bo, "Deck", 3, 1600, None).await;
    put(&t, ada, "Fence", 4, 900, None).await;
    let page = async |query: &str| {
        let (status, _, page) = t.get(&format!("/pipeline{query}"), Some(&tok)).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        page
    };
    let total = |page: &str, n: &str| {
        assert!(
            page.contains(&format!("<span class=\"secondary num\">{n}</span>")),
            "{n}: {page}"
        );
    };

    // Open: the open stages' cards, and Won and Lost as places to drop with their totals.
    let open = page("").await;
    assert_eq!(titles(&open), ["Kitchen", "Roof"]);
    total(&open, "2 opportunities");
    assert_eq!(open.matches("class=\"stage-col stage-closed\"").count(), 2);
    assert!(
        open.contains("<span>1</span><strong>$1,600</strong>"),
        "{open}"
    );
    assert!(open.contains("href=\"tel:+15550100142\""));

    for (query, drawn, n) in [
        ("?status=won", &["Deck"][..], "1 opportunity"),
        ("?status=lost", &["Fence"], "1 opportunity"),
        (
            "?status=all",
            &["Kitchen", "Roof", "Deck", "Fence"],
            "4 opportunities",
        ),
        ("?owner=mine", &["Kitchen"], "1 opportunity"),
        ("?owner=__none", &["Roof"], "1 opportunity"),
        ("?source=form", &["Roof"], "1 opportunity"),
        ("?q=kitch", &["Kitchen"], "1 opportunity"),
        ("?q=bo%40example.com", &["Roof"], "1 opportunity"),
        ("?q=%28555%29+010-0142", &["Roof"], "1 opportunity"),
        ("?q=zzz", &[], "0 opportunities"),
        (
            "?sort=value&view=list",
            &["Roof", "Kitchen"],
            "2 opportunities",
        ),
        (
            "?sort=name&view=list&status=all",
            &["Deck", "Fence", "Kitchen", "Roof"],
            "4 opportunities",
        ),
    ] {
        let shown = page(query).await;
        assert_eq!(titles(&shown), drawn, "{query}");
        total(&shown, n);
    }

    // The search and filters go along to the sheet and back, and through a move.
    let mine = page("?owner=mine&view=list").await;
    let id = t
        .sql_i64("SELECT id FROM deals WHERE title = 'Kitchen'")
        .await;
    assert!(
        mine.contains(&format!(
            "href=\"/pipeline/deals/{id}?view=list&amp;owner=mine\""
        )),
        "{mine}"
    );
    let sheet = t
        .get(
            &format!("/pipeline/deals/{id}?view=list&owner=mine"),
            Some(&tok),
        )
        .await
        .2;
    assert!(
        sheet.contains(
            "href=\"/pipeline?stage=1&amp;view=list&amp;owner=mine\" aria-label=\"Close\""
        ),
        "{sheet}"
    );
    let (status, to) = t
        .page_post(
            &format!("/pipeline/deals/{id}/move?owner=mine"),
            "admin",
            "stage_id=2",
        )
        .await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/pipeline?stage=2&owner=mine")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paging_keeps_the_filter_and_the_sort() {
    let t = setup().await;
    let tok = t.person("admin");
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    for n in 1..=60 {
        put(&t, ada, &format!("Job {n:02}"), 1, n, None).await;
    }
    put(&t, ada, "Mine", 1, 1000, Some("admin@example.com")).await;
    let next = |page: &str, words: &str| {
        let before = &page[..page.find(words).expect(words)];
        let from = before.rfind("href=\"").unwrap() + 6;
        before[from..from + before[from..].find('"').unwrap()].replace("&amp;", "&")
    };

    for (query, words, size) in [
        ("?owner=__none&sort=value", "Show more", 25),
        ("?owner=__none&sort=value&view=list", "Next page", 50),
    ] {
        let first = t.get(&format!("/pipeline{query}"), Some(&tok)).await.2;
        let top = titles(&first);
        assert_eq!((top.len(), top[0].as_str()), (size, "Job 60"), "{query}");
        let href = next(&first, words);
        assert!(
            href.contains("owner=__none") && href.contains("sort=value"),
            "{href}"
        );
        let second = titles(&t.get(&href, Some(&tok)).await.2);
        assert_eq!(second[0], format!("Job {:02}", 60 - size), "{href}");
        assert!(!second.contains(&"Mine".to_owned()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_shows_what_waits_and_a_viewer_gets_no_way_to_change_it() {
    let t = setup().await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    put(&t, ada, "Kitchen", 1, 4800, None).await;
    let id = t.sql_i64("SELECT id FROM deals").await;
    t.sql(&format!(
        "INSERT INTO tasks (contact_id, deal_id, title, created_by, created_at)
         VALUES ({ada}, {id}, 'Measure', '{ADMIN}', 1)"
    ))
    .await;
    let board = t.page_of_admin("/pipeline").await;
    assert!(board.contains("aria-label=\"Tasks, 1 waiting\""), "{board}");
    assert!(board.contains(&format!("href=\"/calendar/new?contact_id={ada}\"")));
    assert!(!board.contains("aria-label=\"Call\""), "no phone to call");
    let viewer = t.get("/pipeline", Some(&t.person("viewer"))).await.2;
    for gone in [
        "Book a time",
        "deal-move",
        "draggable",
        "Add opportunity",
        "href=\"/settings/import-export\"",
        ">Pipelines<",
    ] {
        assert!(!viewer.contains(gone), "{gone}: {viewer}");
    }
}
