//! Clients: other HighWests in one list, and the tool that says how much needs a person. Every
//! other HighWest is inside this process, behind the webhook tests' stand-in for the network.

use super::webhooks::{Dns, GOOD, Receiver, SLOW, boot};
use super::*;

const HOME: &str = "/settings/clients";
const THIRD: &str = "93.184.215.16";
const KEY: &str = "hw_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// An app that knows each name at its receiver, and one name at a private address.
async fn asking(clients: &[(&str, &str, std::net::SocketAddr)]) -> (T, Dns) {
    let dns = Dns::default();
    for (name, ip, at) in clients {
        dns.name(name, &[&[*ip]]);
        dns.at(ip, *at);
    }
    dns.name("inside.example", &[&["10.0.0.5"]]);
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    (t, dns)
}

fn says(unanswered: i64, waiting: i64) -> String {
    json!({
        "url": "https://elsewhere.example/today", "unanswered": unanswered, "waiting": waiting,
        "failedMessages": 0, "failedRuns": 0, "emailNeedsAttention": false,
        "textsNeedAttention": false, "canChange": false, "note": "<b>SAID-THIS</b>",
    })
    .to_string()
}

impl T {
    async fn add_client(&self, name: &str, url: &str, key: &str) -> (StatusCode, String) {
        let form = form_body(&[("name", name), ("url", url), ("key", key)]);
        let (status, page) = self.page_post(HOME, "admin", &form).await;
        (status, page.replace("&#39;", "'"))
    }

    async fn clients(&self) -> String {
        let (status, _, page) = self.get(HOME, Some(&self.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page.replace("&#39;", "'")
    }

    /// Two messages from one person, one waiting, one failed, a failed run, and email in trouble.
    async fn trouble(&self) {
        let form = "first_name=Zelda&email=zelda%40example.com";
        let (status, ..) = self.add("admin", form).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        self.db
            .call(|c| {
                let def = json!({ "v": 1, "triggers": [], "nodes": {} });
                engine::create(c, "Zelda's flow", &def, ADMIN, T0)
            })
            .await
            .unwrap();
        let now = highwest::now_ms();
        self.sql(&format!(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
               VALUES ('email', 'postmark', 'AAAAAAAAAAAAAAAAAAAAAA', '{{}}', x'00', 'needs_attention', 'x', 1, 1);
             INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at)
               VALUES (1, 'email', 'in', 'zelda@example.com', 'Hello', 'received', {now}),
                      (1, 'email', 'in', 'zelda@example.com', 'Hello?', 'received', {now});
             INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, error_code, created_at)
               VALUES (1, 'email', 'out', 'zelda@example.com', 'Hi', 'waiting', NULL, {now}),
                      (1, 'email', 'out', 'zelda@example.com', 'Hi', 'queued', NULL, {now}),
                      (1, 'email', 'out', 'zelda@example.com', 'Hi', 'failed', 'bounced', {now}),
                      (1, 'email', 'out', 'zelda@example.com', 'Hi', 'failed', 'daily_limit', {now}),
                      (1, 'email', 'out', 'zelda@example.com', 'Hi', 'failed', 'bounced', 1);
             INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at)
               VALUES (1, 1, 1, 1, 'person', 'failed', 'a', {now}, {now}), (1, 1, 1, 2, 'person', 'failed', 'a', 1, 1);
             PRAGMA foreign_keys = ON;"
        ))
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_needs_a_person_is_told_in_counts_alone() {
    let t = setup().await;
    let (read, _) = t.key("Reader", false, false).await;
    let (change, _) = t.key("Changer", true, false).await;
    let quiet = json!({
        "url": format!("{ISS}/today"), "unanswered": 0, "waiting": 0, "failedMessages": 0,
        "failedRuns": 0, "emailNeedsAttention": false, "textsNeedAttention": false, "canChange": false,
    });
    let (status, out) = t.v1(&read, "view_attention", json!({})).await;
    assert_eq!((status, &out), (StatusCode::OK, &quiet));
    t.trouble().await;
    let (_, out) = t.v1(&read, "view_attention", json!({})).await;
    let mut told = quiet;
    told["unanswered"] = 1.into();
    told["waiting"] = 1.into();
    told["failedMessages"] = 1.into();
    told["failedRuns"] = 1.into();
    told["emailNeedsAttention"] = true.into();
    assert_eq!(out, told);
    let (_, out) = t.v1(&change, "view_attention", json!({})).await;
    assert_eq!(out["canChange"], true);

    // Email is said to need attention exactly when Today says it: only while something waits to go.
    let warned = "Email needs attention.";
    let admin = t.person("admin");
    assert!(t.get("/today", Some(&admin)).await.2.contains(warned));
    t.sql("UPDATE messages SET state = 'sent' WHERE state = 'queued'")
        .await;
    assert!(!t.get("/today", Some(&admin)).await.2.contains(warned));
    let (_, out) = t.v1(&read, "view_attention", json!({})).await;
    assert_eq!(out["emailNeedsAttention"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_is_added_with_a_key_that_can_only_read() {
    let other = setup().await;
    other.trouble().await;
    let (read, id) = other.key("List", false, false).await;
    let (change, _) = other.key("Changer", true, false).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap();
    let serve = other.app.clone();
    tokio::spawn(async move { axum::serve(l, serve).await.unwrap() });
    let (t, _) = asking(&[("lane.example", GOOD, at)]).await;

    let admin = t.person("admin");
    let (_, _, settings) = t.get("/settings", Some(&admin)).await;
    assert!(!settings.contains(HOME));
    let (_, _, apps) = t.get("/settings/apps", Some(&admin)).await;
    assert!(apps.contains(HOME));
    assert!(t.clients().await.contains("No clients yet"));

    let url = "https://lane.example";
    for (key, said) in [
        (change.as_str(), "That key can change things there."),
        (KEY, "That key doesn't work there."),
        ("whsec_nope", "That isn't a HighWest key."),
    ] {
        let (status, page) = t.add_client("Lane Dental", url, key).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
        assert!(page.contains(said), "{said} is not in {page}");
        assert!(!page.contains(key), "{page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM clients").await, 0);

    let added = t
        .add_client("Lane Dental", "https://Lane.example/", &read)
        .await;
    assert_eq!(added, (StatusCode::SEE_OTHER, HOME.to_owned()));
    let page = t.clients().await;
    let said = "Email needs attention, 1 unanswered conversation, 1 message waiting for approval, 1 failed message, 1 failed workflow run";
    for said in [
        said,
        "Lane Dental",
        "href=\"https://lane.example\"",
        "Last seen just now",
    ] {
        assert!(page.contains(said), "{said} is not in {page}");
    }
    assert!(!page.contains(&read) && !page.contains("Zelda"), "{page}");
    let kept = "SELECT hex(key_sealed) || ' ' || url || ' ' || answer FROM clients";
    let kept = t.sql_text(kept).await;
    let plain: String = read.bytes().map(|b| format!("{b:02X}")).collect();
    assert!(!kept.contains(&plain) && !kept.contains(&read));
    let (_, _, settings) = t.get("/settings", Some(&admin)).await;
    assert!(settings.contains(HOME));

    let (status, page) = t.add_client("Again", url, &read).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("already in Clients"), "{page}");

    // Its key is revoked there: said, and what it last told is gone.
    let revoke = format!("/settings/keys/{id}/revoke");
    let (status, _) = other.page_post(&revoke, "admin", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.sql("UPDATE clients SET asked_at = 1").await;
    let page = t.clients().await;
    assert!(page.contains("Its key no longer works."), "{page}");
    assert!(!page.contains("unanswered"), "{page}");

    let (status, to) = t.page_post(&format!("{HOME}/1/remove"), "admin", "").await;
    assert_eq!(
        (status, to),
        (StatusCode::SEE_OTHER, format!("{HOME}?removed=1"))
    );
    assert!(t.clients().await.contains("No clients yet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_is_asked_only_at_a_public_address_and_its_answer_is_not_trusted() {
    let rx = Receiver::start().await;
    let (t, dns) = asking(&[("lane.example", GOOD, rx.addr)]).await;
    for url in [
        "http://lane.example",
        "https://lane.example/today",
        "https://lane.example?x=1",
        "https://a:b@lane.example",
        "https://lane.example:8443",
        "https://127.0.0.1",
        "https://localhost",
        "lane.example",
    ] {
        let (status, page) = t.add_client("Lane", url, KEY).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
        assert!(page.contains("Use its https address"), "{url}: {page}");
    }
    assert_eq!(dns.lookups(), 0);
    let (_, page) = t.add_client("Lane", "https://inside.example", KEY).await;
    assert!(page.contains("It can't be reached."), "{page}");
    assert!(dns.dialled().is_empty());

    let strange = "What answers at this address isn't a HighWest.";
    let huge = "x".repeat(200_000);
    let wrong = says(1, 1).replace("\"waiting\":1", "\"waiting\":\"<b>many</b>\"");
    for (status, body, said) in [
        (302, "", strange),
        (200, "<b>SAID-THIS</b>", strange),
        (200, "{}", strange),
        (200, wrong.as_str(), strange),
        (200, huge.as_str(), strange),
        (500, "", strange),
        (
            404,
            "{\"error\":\"not_found\"}",
            "Keys are turned off there.",
        ),
        (404, "nothing", strange),
        (429, "", "It was asked too often."),
    ] {
        rx.set(|s| {
            s.status = status;
            s.body = body.into();
            s.headers = vec![("location", "https://inside.example/".into())];
        });
        let before = rx.count();
        let (_, page) = t.add_client("Lane", "https://lane.example", KEY).await;
        assert!(page.contains(said), "{status}: {page}");
        assert!(!page.contains("SAID-THIS"));
        assert_eq!(rx.count(), before + 1, "a redirect was followed");
    }
    assert_eq!(rx.target(0), "/api/v1/view_attention");
    assert_eq!(rx.header(0, "authorization"), format!("Bearer {KEY}"));
    assert_eq!(t.sql_i64("SELECT count(*) FROM clients").await, 0);

    // Numbers beyond reason are held in, and words beside them are left behind.
    rx.set(|s| {
        s.status = 200;
        s.body = says(i64::MAX, -5);
    });
    t.add_client("<i>Lane</i>", "https://lane.example", KEY)
        .await;
    let page = t.clients().await;
    assert!(page.contains("1000000 unanswered conversations"), "{page}");
    assert!(page.contains("&lt;i&gt;Lane&lt;/i&gt;") && !page.contains("SAID-THIS"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_client_holds_up_nobody_and_who_needs_a_person_comes_first() {
    let (busy, old, slow) = (
        Receiver::start().await,
        Receiver::start().await,
        Receiver::start().await,
    );
    let (t, _) = asking(&[
        ("busy.example", GOOD, busy.addr),
        ("old.example", THIRD, old.addr),
        ("slow.example", SLOW, slow.addr),
    ])
    .await;
    for rx in [&busy, &slow] {
        rx.set(|s| s.body = says(0, 0));
    }
    old.set(|s| {
        s.status = 404;
        s.body = "{\"error\":\"unknown_tool\",\"message\":\"There is no such tool.\"}".into();
    });
    for (name, url) in [
        ("A slow one", "https://slow.example"),
        ("Busy", "https://busy.example"),
        ("Old", "https://old.example"),
    ] {
        let (status, page) = t.add_client(name, url, KEY).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    let order = |page: &str| -> Vec<&'static str> {
        let mut found: Vec<(usize, &str)> = ["A slow one", "Busy", "Old"]
            .into_iter()
            .map(|name| (page.find(&format!(">{name}<")).unwrap(), name))
            .collect();
        found.sort_unstable();
        found.into_iter().map(|(_, name)| name).collect()
    };
    let page = t.clients().await;
    assert_eq!(order(&page), ["Old", "A slow one", "Busy"]);
    assert!(page.contains("Update this one to see it here."), "{page}");
    assert_eq!(page.matches("Nothing needs a person.").count(), 2);
    // Looking again at once asks nobody.
    assert_eq!((busy.count(), old.count(), slow.count()), (1, 1, 1));

    busy.set(|s| s.body = says(2, 0));
    slow.set(|s| {
        s.body = says(9, 0);
        s.delay = Duration::from_secs(5);
    });
    t.sql("UPDATE clients SET asked_at = 1, seen_at = seen_at - 7200000")
        .await;
    let page = t.clients().await;
    assert!(!page.contains("9 unanswered"), "the page waited: {page}");
    assert_eq!(order(&page), ["Busy", "Old", "A slow one"]);
    assert!(page.contains("2 unanswered conversations"), "{page}");
    assert!(page.contains("Last seen 2 hours ago"), "{page}");
    // The late answer is there the next time.
    eventually("the late answer was not kept", async || {
        t.clients().await.contains("9 unanswered conversations")
    })
    .await;
    assert_eq!(order(&t.clients().await), ["A slow one", "Busy", "Old"]);

    // One that stops answering says so, and its old counts go.
    busy.set(|s| s.status = 401);
    t.sql("UPDATE clients SET asked_at = 1 WHERE name = 'Busy'")
        .await;
    let page = t.clients().await;
    assert!(page.contains("Its key no longer works."), "{page}");
    assert!(!page.contains("2 unanswered conversations"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_sees_clients() {
    let rx = Receiver::start().await;
    let (t, _) = asking(&[("lane.example", GOOD, rx.addr)]).await;
    rx.set(|s| s.body = says(0, 0));
    t.add_client("Lane", "https://lane.example", KEY).await;
    let member = t.person("member");
    let remove = format!("{HOME}/1/remove");
    for path in [HOME, "/settings/clients/new", remove.as_str()] {
        let (status, _, page) = t.get(path, Some(&member)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert!(!page.contains("lane.example"));
    }
    for path in [HOME, remove.as_str()] {
        let (status, _) = t.page_post(path, "member", "name=x").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM clients").await, 1);
    assert_eq!(rx.count(), 1);
}
