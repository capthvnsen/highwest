//! The fourth walk, first half: each finding it named.

use super::reply::filled;
use super::walk3a::link;
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_message_goes_calm_once_the_same_words_have_gone() {
    let (t, _) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let member = t.person("member");
    let send = async |page: &str| {
        let form = filled(
            page,
            &[("subject", "Roof"), ("body", "Gutters are included")],
        );
        t.post_reply("member", ada, &form).await;
    };
    send(&t.thread("member", ada).await).await;
    t.sql("UPDATE messages SET state = 'failed', error_code = 'bounced'")
        .await;

    let again = link(&t.thread("member", ada).await, "Try again").replace("#latest", "");
    send(&t.get(&again, Some(&member)).await.2).await;
    // Still on its way: the failure stands.
    let page = t.thread("member", ada).await;
    assert!(page.contains(">Try again</a>"), "{page}");

    t.sql("UPDATE messages SET state = 'sent', sent_at = created_at WHERE state = 'queued'")
        .await;
    for path in [format!("/conversations/{ada}"), format!("/contacts/{ada}")] {
        let page = t.get(&path, Some(&member)).await.2;
        assert!(
            !page.contains("Try again") && !page.contains("notice-danger"),
            "{page}"
        );
        assert!(
            page.to_lowercase().contains("not sent: it bounced"),
            "{page}"
        );
    }
    // A page opened before the words went cannot put them back for a second send.
    let stale = t.get(&again, Some(&member)).await.2;
    assert!(
        !stale.contains(">Gutters are included</textarea>"),
        "{stale}"
    );
}
