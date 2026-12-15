//! Things the second walk called bloat: gone, with nothing a person works with gone beside them.

use super::*;

async fn seen(t: &T, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

async fn post(t: &T, path: &str, form: &str) -> (StatusCode, String) {
    t.page_post(path, "admin", form).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_filter_shows_only_when_it_can_narrow_the_list() {
    let t = setup().await;
    t.sql("INSERT INTO contacts (first_name, email, source, created_at, updated_at)
           VALUES ('Ada', 'ada@example.com', 'manual', 1, 1), ('Bo', 'bo@example.com', 'manual', 1, 1)")
        .await;
    let has =
        |page: &str| ["tag", "owner", "state"].map(|n| page.contains(&format!("name=\"{n}\"")));
    let page = seen(&t, "/contacts").await;
    assert_eq!(has(&page), [false; 3], "{page}");
    assert!(page.contains("name=\"q\""), "search stays");
    // A filter that is narrowing the list stays, so it can be put back.
    assert_eq!(
        has(&seen(&t, "/contacts?owner=mine").await),
        [false, true, false]
    );
    t.sql("INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'vip')")
        .await;
    t.sql("UPDATE contacts SET owner_email = 'admin@example.com' WHERE id = 1")
        .await;
    t.sql("UPDATE contacts SET archived_at = 5 WHERE id = 2")
        .await;
    assert_eq!(has(&seen(&t, "/contacts").await), [true; 3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_range_shows_only_where_one_is_saved() {
    let t = setup().await;
    let who = "who=admin%40example.com&takes=on&day0=on&a0from=09%3A00&a0to=12%3A00";
    let page = seen(&t, "/calendar/hours").await;
    assert!(!page.contains("second from"), "{page}");
    // Hours that already have two ranges are still shown, kept and cleared.
    let split = format!("{who}&b0from=13%3A00&b0to=17%3A00");
    assert_eq!(
        post(&t, "/calendar/hours", &split).await.0,
        StatusCode::SEE_OTHER
    );
    let page = seen(&t, "/calendar/hours").await;
    assert_eq!(page.matches(" second from\"").count(), 1, "{page}");
    assert!(page.contains("name=\"b0from\" value=\"13:00\""), "{page}");
    // A refused save gives back the second range as it was typed.
    let (status, page) = post(
        &t,
        "/calendar/hours",
        &format!("{who}&b0from=11%3A00&b0to="),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("name=\"b0from\" value=\"11:00\""), "{page}");
    let cleared = format!("{who}&b0from=&b0to=");
    assert_eq!(
        post(&t, "/calendar/hours", &cleared).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM hours").await, 1);
    assert!(!seen(&t, "/calendar/hours").await.contains("second from"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_apply_on_pick_with_no_show_button() {
    let t = setup().await;
    assert_eq!(post(&t, "/workflows", "").await.0, StatusCode::SEE_OTHER);
    let id = t.sql_i64("SELECT max(id) FROM workflows").await;
    seen(&t, "/contacts").await;
    // With one person there is nobody to pick between on Hours.
    t.sql("INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam Poe', 1)")
        .await;
    for (path, link) in [
        ("/calendar".to_owned(), "&amp;who=me\">Me</a>".to_owned()),
        (
            "/calendar/hours".to_owned(),
            "href=\"/calendar/hours?who=admin%40example.com\" aria-current=\"true\"".to_owned(),
        ),
        (
            format!("/workflows/{id}/runs?state=done"),
            format!("href=\"/workflows/{id}/runs?state=done\" aria-current=\"true\">Finished</a>"),
        ),
    ] {
        let page = seen(&t, &path).await;
        assert!(page.contains(&link), "{path}: {page}");
        assert!(!page.contains(">Show</button>"), "{path}");
    }
    // Nothing waits, so the list says only whether it is on.
    let list = seen(&t, "/workflows").await;
    assert!(!list.contains("Waiting"), "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_moves_from_its_card_not_from_a_second_block_in_its_panel() {
    let t = setup().await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let (status, to) = post(
        &t,
        "/pipeline/deals",
        &format!("contact_id={ada}&title=Order&value=5&currency=USD&owner_email=&stage_id=1"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let panel = seen(&t, &to).await;
    assert!(!panel.contains("Move to"), "{panel}");
    assert!(
        panel.contains(&format!("href=\"{to}/move\">Move</a>")),
        "{panel}"
    );
    assert!(
        seen(&t, &format!("{to}/move"))
            .await
            .contains("name=\"stage_id\"")
    );
    // Once its card is past the first page of the column, the panel itself offers the move.
    t.sql("INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 25)
           SELECT 1, 'Earlier ' || i, 5, 'USD', 1, i, 1, 1 FROM n")
        .await;
    let panel = seen(&t, &to).await;
    let own = format!("href=\"{to}/move\">Move</a>");
    assert_eq!(panel.matches(&own).count(), 1, "{panel}");
    let sheet = &panel[panel.find("deal-sheet").unwrap()..];
    assert!(sheet.contains(&own), "{panel}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_says_its_address_once_unless_the_box_no_longer_holds_it() {
    let t = setup().await;
    let seal = t.state.seal.clone().unwrap();
    t.db.call(move |c| {
        highwest::webhooks::add(
            c,
            "https://hooks.example.com/ok",
            &["*".to_owned()],
            "whsec_x",
            &seal,
            ADMIN,
            T0,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    let page = seen(&t, "/settings/apps/1").await;
    assert_eq!(page.matches("hooks.example.com/ok").count(), 1, "{page}");
    let (status, page) = post(&t, "/settings/apps/1", "url=nonsense&all=on").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("hooks.example.com/ok") && page.contains("nonsense"),
        "{page}"
    );
}

#[test]
fn the_consent_wording_is_hidden_only_while_consent_is_not_asked() {
    let css = include_str!("../../assets/hw.css");
    assert!(css.contains(
        ".choice:has(> [name=\"consent_on\"]:not(:checked)) + .consent-wording { display: none; }"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_without_consent_still_carries_its_wording() {
    let t = setup().await;
    let (id, _) = t.form_at("Contact us").await;
    let page = seen(&t, &format!("/settings/forms/{id}")).await;
    // Hidden by the style rule, which needs the box right after the tick.
    assert!(
        page.contains(
            "Ask for consent to texts</span></label><div class=\"field consent-wording\">"
        ),
        "{page}"
    );
    assert!(page.contains("name=\"consent_text\""));
}
