//! C7: the "Web request" step, its saved values and its sealed header values. Every service is
//! inside this process and every name is answered by the fake resolver of the webhook tests; a
//! fake clock drives every retry. Nothing leaves this machine.

use super::canvas::{self, add, browser_fields, post, save_step, set, step_form, store_draft};
use super::import_export::every_table_dump;
use super::past_run;
use super::webhooks::{Dns, GOOD, Receiver, SLOW, boot, boot_at, boot_with, world};
use super::*;
use highwest::webstep;

const ORDERS: &str = "https://good.example/orders";
const SECRET: &str = "Bearer sk-live-4f9a8c7d6e5b";
/// The part of the secret nothing but the service may ever see.
const KEYPART: &str = "sk-live-4f9a8c7d6e5b";
const NEVER: &str = "Couldn't confirm it happened";
const HOUR: i64 = 60 * MIN_MS;

/// A version 2 definition started by hand, from step `a`.
fn flow(nodes: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": nodes })
}

fn call(method: &str, url: &str) -> Value {
    json!({ "type": "web_request", "method": method, "url": url })
}

fn with(mut n: Value, key: &str, v: Value) -> Value {
    n[key] = v;
    n
}

/// One request and nothing else.
fn one(method: &str, url: &str) -> Value {
    flow(json!({ "a": call(method, url) }))
}

fn note(body: &str) -> Value {
    json!({ "type": "add_note", "body": body })
}

async fn problems(t: &T, id: i64, def: Value) -> Vec<String> {
    let mut found: Vec<String> =
        t.db.call(move |c| engine::validate_for(c, Some(id), &def))
            .await
            .unwrap()
            .into_iter()
            .map(|(node, message)| format!("{node}: {message}"))
            .collect();
    found.sort();
    found
}

/// A header value as a person typed it for step `a`'s address, put into the definition.
async fn give_header(t: &T, id: i64, def: &mut Value, node: &str, name: &str, value: &str) -> i64 {
    let host = webstep::host(&def["nodes"][node]).unwrap();
    let key = t.state.seal.clone().unwrap();
    let value = value.to_owned();
    let secret =
        t.db.call(move |c| webstep::keep_secret(c, &key, id, &host, &value))
            .await
            .unwrap();
    def["nodes"][node]["headers"] = json!([{ "name": name, "secret": secret }]);
    secret
}

/// A published, running workflow whose step `a` sends `SECRET`.
async fn live_with_header(t: &T, mut def: Value) -> i64 {
    let id = draft(t, &json!({})).await;
    give_header(t, id, &mut def, "a", "Authorization", SECRET).await;
    go_live(t, id, def).await;
    id
}

async fn draft(t: &T, def: &Value) -> i64 {
    let def = def.clone();
    t.db.call(move |c| Ok(engine::create(c, "Orders", &def, ADMIN, T0)?.0))
        .await
        .unwrap()
}

async fn go_live(t: &T, id: i64, def: Value) {
    t.db.call(move |c| {
        let engine::Saved::Yes(problems) = engine::save_draft(c, id, None, &def, ADMIN, T0)? else {
            panic!("no workflow")
        };
        assert!(problems.is_empty(), "{problems:?}");
        assert!(matches!(
            engine::publish(c, id, ADMIN, T0)?,
            engine::Published::Yes(_)
        ));
        assert!(matches!(
            engine::switch(c, id, true, ADMIN, T0)?,
            engine::Switched::Yes
        ));
        Ok(())
    })
    .await
    .unwrap();
}

async fn start_for(t: &T, workflow: i64, contact: i64, actor: &'static str) -> i64 {
    let run =
        t.db.call(
            move |c| match engine::start_by_hand(c, workflow, contact, actor, T0)? {
                engine::HandStart::Started { run, .. } => Ok(run),
                _ => panic!("did not start"),
            },
        )
        .await
        .unwrap();
    t.drain(T0).await;
    run
}

/// A new contact's run of the workflow, taken up to its first wait.
async fn begin(t: &T, workflow: i64) -> (i64, i64) {
    let n = t.sql_i64("SELECT count(*) FROM contacts").await;
    let contact = t.contact_at(&format!("w{n}@example.com"), ADMIN, T0).await;
    (start_for(t, workflow, contact, ADMIN).await, contact)
}

/// The worker's turn at `now`: how many requests it made.
async fn work(t: &T, now: i64) -> usize {
    webstep::pass(&t.state, now).await.unwrap()
}

/// Each step the run recorded: node, state, result and the line it left by.
async fn record(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(node_id || ' ' || state || ' ' || coalesce(result, '') || ' ' || coalesce(took, '-'), '; ' ORDER BY node_id), '')
         FROM run_steps WHERE run_id = {run}"
    ))
    .await
}

async fn ended(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT state || ' ' || coalesce(end_reason, '-') FROM runs WHERE id = {run}"
    ))
    .await
}

async fn output(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(output), '') FROM run_steps WHERE run_id = {run}"
    ))
    .await
}

/// The waiting request: `state attempts wait-from-T0`.
async fn job(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(state || ' ' || attempts || ' ' || (due_at - {T0})), '-')
         FROM step_jobs WHERE run_id = {run}"
    ))
    .await
}

async fn due(t: &T, run: i64) -> i64 {
    t.sql_i64(&format!(
        "SELECT due_at FROM step_jobs WHERE run_id = {run}"
    ))
    .await
}

async fn notes(t: &T, contact: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(body, ', ' ORDER BY id), '') FROM notes WHERE contact_id = {contact}"
    ))
    .await
}

async fn page(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

async fn dump(t: &T) -> String {
    t.db.call(|c| Ok(format!("{:?}", every_table_dump(c))))
        .await
        .unwrap()
}

// ---- The step -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_step_makes_one_request_and_later_steps_use_its_saved_values() {
    let (t, dns, rx) = world().await;
    rx.set(|s| {
        s.body =
            json!({ "order": { "id": 7421, "open": true }, "owner": "Zed", "other": "NOT-TICKED" })
                .to_string();
    });
    let mut step = call(
        "POST",
        "https://good.example/orders?who={first_name}&mail={email}",
    );
    step["send"] = json!([
        { "name": "name", "value": "{first_name} of {business_name}" },
        { "name": "mail", "value": "{email}" },
    ]);
    step["save"] = json!([
        { "name": "order_id", "path": "/order/id" },
        { "name": "open", "path": "/order/open" },
        { "name": "gone", "path": "/not/there" },
    ]);
    step["next"] = json!("b");
    let id = live_with_header(
        &t,
        flow(json!({
            "a": step,
            "b": with(note("Order {order_id}, open {open}"), "next", json!("c")),
            "c": { "type": "if", "when": { "all": [
                { "field": "value", "name": "open", "op": "is", "value": " YES " },
                { "field": "value", "name": "order_id", "op": "set" },
            ] }, "yes": "d", "no": null },
            "d": note("both true"),
        })),
    )
    .await;
    let (run, contact) = begin(&t, id).await;
    assert_eq!(rx.count(), 0, "the engine itself calls nobody");
    assert_eq!(job(&t, run).await, "queued 0 0");
    // A sleeping HighWest asks to be woken for it.
    let wake = t.db.call(|c| engine::next_wake(c, T0)).await.unwrap();
    assert_eq!(wake, Some(T0 + 1000));
    assert_eq!(work(&t, T0).await, 1);
    t.drain(T0 + MIN_MS).await;
    assert_eq!(rx.count(), 1);
    assert_eq!(
        rx.target(0),
        format!("/orders?who=Ada&mail=w0%40example.com")
    );
    assert_eq!(rx.header(0, "authorization"), SECRET);
    assert_eq!(rx.header(0, "idempotency-key"), format!("hw-{run}-a-{T0}"));
    assert_eq!(rx.header(0, "content-type"), "application/json");
    assert_eq!(rx.body(0)["mail"], "w0@example.com");
    assert!(rx.body(0)["name"].as_str().unwrap().starts_with("Ada of "));
    assert_eq!(notes(&t, contact).await, "Order 7421, open yes, both true");
    assert_eq!(
        record(&t, run).await,
        "a done Answered 200 next; b done  next; c done yes yes; d done  next"
    );
    assert_eq!(output(&t, run).await, r#"{"open":"yes","order_id":"7421"}"#);

    assert_eq!(ended(&t, run).await, "done finished");
    // Nothing of the answer but the ticked values is kept anywhere.
    assert!(!dump(&t).await.contains("NOT-TICKED"));
    assert_eq!(work(&t, T0 + 40 * DAY_MS).await, 0, "once only");
    assert_eq!(dns.dialled(), vec![format!("{GOOD}:443").parse().unwrap()]);

    // The values go 90 days after the run ended; the run stays.
    begin(&t, id).await;
    work(&t, T0 + 89 * DAY_MS).await;
    assert_ne!(output(&t, run).await, "");
    begin(&t, id).await;
    work(&t, T0 + 91 * DAY_MS).await;
    assert_eq!(output(&t, run).await, "");
    assert!(record(&t, run).await.starts_with("a done"));
    // And go with the contact.
    t.db.call(move |c| db::delete_contact(c, contact, ADMIN, T0))
        .await
        .unwrap();
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM run_steps WHERE run_id = {run}"
        ))
        .await,
        0
    );
}

// ---- Address attacks ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_full_https_name_without_values_before_the_query_can_publish() {
    let t = setup().await;
    let id = draft(&t, &json!({})).await;
    for bad in [
        "http://good.example/",
        "ftp://good.example/",
        "file:///etc/passwd",
        "gopher://good.example/",
        "https://localhost/",
        "https://127.0.0.1/",
        "https://127.1/",
        "https://0.0.0.0/",
        "https://2130706433/",
        "https://0x7f000001/",
        "https://0x7f.0.0.1/",
        "https://0177.0.0.1/",
        "https://169.254.169.254/latest",
        "https://[::1]/",
        "https://[::ffff:127.0.0.1]/",
        "https://good.example:8080/",
        "https://good.example:80/",
        "https://user:pass@good.example/",
        "https://good.example\\@evil.example/",
        "https://good.exa mple/",
        "https://good.example%2eevil/",
        "https://{first_name}.example.com/",
        "https://good.example/{first_name}",
        "https://good.example/#part",
        "https://good.example?x={made_up}",
        "//good.example/",
    ] {
        let found = problems(&t, id, one("GET", bad)).await;
        assert!(
            found.len() == 1 && found[0].starts_with("a: "),
            "{bad}: {found:?}"
        );
    }
    for good in [
        "https://good.example/orders?q={first_name}&e={email}",
        "https://good.example:443/",
        "HTTPS://Good.Example./x",
    ] {
        let found = problems(&t, id, one("GET", good)).await;
        assert_eq!(found, Vec::<String>::new(), "{good}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_answers_with_a_private_address_is_never_dialled() {
    let (t, dns, rx) = world().await;
    let private: &[&[&str]] = &[
        &["127.0.0.1"],
        &["0.0.0.0"],
        &["10.0.0.5"],
        &["172.16.0.1"],
        &["192.168.1.1"],
        &["100.64.0.1"],
        &["169.254.169.254"],
        &["168.63.129.16"],
        &["::1"],
        &["::"],
        &["fd00::1"],
        &["fe80::1"],
        &["fec0::1"],
        &["::ffff:127.0.0.1"],
        &["::ffff:169.254.169.254"],
        &["64:ff9b::a00:1"],
        &["2002:7f00:1::"],
        // One bad address spoils the answer.
        &[GOOD, "127.0.0.1"],
    ];
    for (i, answer) in private.iter().enumerate() {
        let name = format!("n{i}.example");
        dns.name(&name, &[answer]);
        let id = t
            .live_workflow(one("POST", &format!("https://{name}/")))
            .await;
        let (run, _) = begin(&t, id).await;
        work(&t, T0).await;
        assert_eq!(
            record(&t, run).await,
            "a failed Not a public address failed",
            "{answer:?}"
        );
        assert_eq!(ended(&t, run).await, "failed web request failed");
    }
    assert!(dns.dialled().is_empty(), "{:?}", dns.dialled());
    assert_eq!(rx.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_changes_its_answer_is_only_reached_where_it_was_checked() {
    let (t, dns, rx) = world().await;
    // Public when first asked, this machine every time after.
    dns.name("flip.example", &[&[GOOD], &["127.0.0.1"]]);
    let id = t.live_workflow(one("POST", "https://flip.example/")).await;
    let (first, _) = begin(&t, id).await;
    work(&t, T0).await;
    assert_eq!(record(&t, first).await, "a done Answered 200 next");
    assert_eq!(dns.lookups(), 1, "asked once, and that answer used");
    assert_eq!(dns.dialled(), vec![format!("{GOOD}:443").parse().unwrap()]);
    let (second, _) = begin(&t, id).await;
    work(&t, T0).await;
    assert_eq!(
        record(&t, second).await,
        "a failed Not a public address failed"
    );
    assert_eq!(dns.dialled().len(), 1);
    assert_eq!(rx.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn highwests_own_address_is_never_called() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    // Even where its name is public and answers with a public address.
    dns.name("crm.example.net", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let t = boot_at(
        "https://crm.example.net",
        tmpdir().join("highwest.db"),
        new_key(),
        dns.net(Duration::from_secs(30), false),
        false,
        closed_endpoints(),
    )
    .await;
    let id = t
        .live_workflow(one("POST", "https://CRM.example.net./api/contacts"))
        .await;
    let (run, _) = begin(&t, id).await;
    work(&t, T0).await;
    assert_eq!(
        record(&t, run).await,
        "a failed Not a public address failed"
    );
    assert!(dns.dialled().is_empty());
    assert_eq!(rx.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_is_never_followed() {
    let (t, dns, rx) = world().await;
    for (status, to) in [
        (301, "http://127.0.0.1/admin"),
        (302, "https://good.example/other"),
        (307, "https://169.254.169.254/latest"),
        (308, "/again"),
    ] {
        rx.set(|s| {
            s.status = status;
            s.headers = vec![("location", to.to_owned())];
        });
        let before = rx.count();
        let id = t.live_workflow(one("GET", ORDERS)).await;
        let (run, _) = begin(&t, id).await;
        work(&t, T0).await;
        assert_eq!(rx.count(), before + 1);
        assert_eq!(
            record(&t, run).await,
            format!("a failed Answered {status} failed")
        );
        assert_eq!(job(&t, run).await, "-", "a redirect is not tried again");
    }
    assert!(dns.dialled().iter().all(|a| a.ip().to_string() == GOOD));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_takes_longer_than_ten_seconds() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    rx.set(|s| s.delay = Duration::from_secs(20));
    // The network settings allow a minute; the step allows ten seconds.
    let net = dns.net(Duration::from_secs(60), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    let id = t.live_workflow(one("POST", ORDERS)).await;
    let (run, _) = begin(&t, id).await;
    let started = std::time::Instant::now();
    work(&t, T0).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert_eq!(record(&t, run).await, "a failed Took too long failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_lookup_that_hangs_ends_the_step_in_time() {
    let dns = Dns::default();
    let mut net = dns.net(Duration::from_millis(200), false);
    net.resolve = Arc::new(|_| {
        std::thread::sleep(Duration::from_secs(6));
        Err(std::io::ErrorKind::NotFound.into())
    });
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    let id = t.live_workflow(one("POST", ORDERS)).await;
    let (run, _) = begin(&t, id).await;
    let state = t.state.clone();
    let started = std::time::Instant::now();
    let worker = tokio::spawn(async move { webstep::pass(&state, T0).await.unwrap() });
    while record(&t, run).await != "a failed Took too long failed" {
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{}",
            record(&t, run).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The stuck thread keeps its place, so threads never pile up behind one name.
    assert!(t.state.hooks.web.sending());
    worker.await.unwrap();
    assert!(!t.state.hooks.web.sending());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_first_64_kb_of_an_answer_are_read() {
    let (t, _, rx) = world().await;
    let step = with(
        call("GET", ORDERS),
        "save",
        json!([{ "name": "id", "path": "/id" }]),
    );
    let id = t.live_workflow(flow(json!({ "a": step }))).await;
    for (pad, kept) in [(60_000, r#"{"id":"7"}"#), (webstep::MAX_ANSWER, "")] {
        rx.set(|s| s.body = json!({ "id": 7, "pad": "x".repeat(pad) }).to_string());
        let (run, _) = begin(&t, id).await;
        work(&t, T0).await;
        assert_eq!(record(&t, run).await, "a done Answered 200 next");
        assert_eq!(output(&t, run).await, kept, "{pad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headers_that_change_how_a_request_travels_are_refused() {
    let (t, _, _) = world().await;
    let id = draft(&t, &json!({})).await;
    let mut def = one("POST", ORDERS);
    let secret = give_header(&t, id, &mut def, "a", "X-Api-Key", "abc").await;
    assert_eq!(problems(&t, id, def.clone()).await, Vec::<String>::new());
    for bad in [
        "Host",
        "Content-Length",
        "content-type",
        "Transfer-Encoding",
        "Connection",
        "Upgrade",
        "TE",
        "Trailer",
        "Expect",
        "Cookie",
        "Idempotency-Key",
        "Proxy-Authorization",
        "X-Tent-Identity",
        "X_Tent_Identity",
        "proxy_authorization",
        "content_type",
        "x-bw-contract",
        "Two Words",
        "a:b",
        "a\r\nHost",
        "",
    ] {
        def["nodes"]["a"]["headers"] = json!([{ "name": bad, "secret": secret }]);
        assert_eq!(problems(&t, id, def.clone()).await.len(), 1, "{bad:?}");
    }
    // A value that could start another header is never kept.
    let admin = t.person("admin");
    def["nodes"]["a"]["headers"] = json!([]);
    store_draft(&t, id, &def).await;
    for bad in [
        "abc\r\nHost: evil.example",
        "abc\nx",
        "caf\u{e9}",
        "a\u{0}b",
    ] {
        let (status, _, page) = save_step(
            &t,
            &admin,
            id,
            "a",
            &[("header.0.name", "X-Api-Key"), ("header.0.value", bad)],
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
        assert!(page.contains("A header value is one line"), "{page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_secrets").await, 1);
}

// ---- Secrets --------------------------------------------------------------------------------

/// An admin's own way in: the panel of step `a`, with a header typed and saved.
async fn typed_in_the_panel(t: &T, def: Value) -> i64 {
    let id = draft(t, &def).await;
    let admin = t.person("admin");
    let (status, _, page) = save_step(
        t,
        &admin,
        id,
        "a",
        &[
            ("header.0.name", "Authorization"),
            ("header.0.value", SECRET),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_header_value_is_sealed_and_never_shown_again() {
    let (t, _, rx) = world().await;
    // The service says the value back, whole and in part, in the very fields that are saved.
    rx.set(|s| {
        s.body = json!({ "echo": SECRET, "part": format!("key {KEYPART} accepted"), "ok": "yes",
                         KEYPART: "as a field name" })
        .to_string();
    });
    let mut step = call("POST", ORDERS);
    step["send"] = json!([{ "name": "hello", "value": "there" }]);
    step["save"] = json!([
        { "name": "echo", "path": "/echo" },
        { "name": "part", "path": "/part" },
        { "name": "fine", "path": "/ok" },
    ]);
    step["next"] = json!("b");
    let id = typed_in_the_panel(
        &t,
        flow(json!({ "a": step, "b": note("Got {fine} {echo} {part}") })),
    )
    .await;
    let admin = t.person("admin");
    let member = t.person("member");
    let mut seen: Vec<(String, String)> = Vec::new();
    let sealed: Vec<u8> =
        t.db.call(|c| c.query_row("SELECT sealed FROM step_secrets", [], |r| r.get(0)))
            .await
            .unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains(KEYPART));
    let stored = review_draft(&t, id).await;
    assert_eq!(
        stored["nodes"]["a"]["headers"],
        json!([{ "name": "Authorization", "secret": 1 }])
    );
    // A test request really calls, and keeps nothing that repeats the value.
    let fields = step_form(&t, &admin, id, "a").await;
    let (status, _, answer) =
        post(&t, &admin, &format!("/workflows/{id}/try-request"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{answer}");
    assert_eq!(rx.header(0, "authorization"), SECRET);
    // Publish by the page, then a real run.
    let (status, out) = t
        .api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    t.sql(
        "INSERT INTO webhooks (url, events, secret_sealed, created_by, created_at, updated_at)
           VALUES ('https://good.example/hook', '[\"*\"]', x'00', 'x', 1, 1)",
    )
    .await;
    t.db.call(move |c| engine::switch(c, id, true, ADMIN, T0).map(drop))
        .await
        .unwrap();
    let (run, contact) = begin(&t, id).await;
    work(&t, T0).await;
    t.drain(T0 + MIN_MS).await;
    assert_eq!(rx.header(1, "authorization"), SECRET);
    assert_eq!(output(&t, run).await, r#"{"fine":"yes"}"#);
    assert_eq!(notes(&t, contact).await, "Got yes  ");
    // A draft with another value waiting, so the changes and the publish page have it to tell.
    let (status, _, _) = save_step(&t, &admin, id, "a", &[("header.0.value", SECRET)]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    for (who, token) in [("admin", &admin), ("member", &member)] {
        for path in [
            format!("/workflows/{id}"),
            format!("/workflows/{id}?step=a"),
            format!("/workflows/{id}/publish"),
            format!("/workflows/{id}?panel=test&contact=sample"),
            format!("/workflows/{id}?panel=test&contact={contact}&version=live"),
            format!("/workflows/{id}/runs"),
            format!("/runs/{run}"),
            format!("/runs/{run}?step=a"),
            format!("/api/workflows/{id}"),
            format!("/api/workflows/{id}/runs"),
            format!("/contacts/{contact}"),
            "/workflows".to_owned(),
            "/today".to_owned(),
            "/activity".to_owned(),
            "/settings/import-export".to_owned(),
        ] {
            let (_, headers, body) = t.get(&path, Some(token)).await;
            seen.push((format!("{who} {path}"), format!("{headers:?}{body}")));
        }
    }
    let (_, headers, csv) = t
        .post_form(
            "/settings/import-export/export",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    seen.push(("export".into(), format!("{headers:?}{csv}")));
    // A key through MCP and the relayed agent through the tools.
    let (key, _) = t.key("Assistant", true, true).await;
    for (tool, input) in [
        ("view_workflow", json!({ "workflowId": id })),
        (
            "test_workflow",
            json!({ "workflowId": id, "contactId": contact }),
        ),
        ("list_workflow_runs", json!({ "workflowId": id })),
        ("list_workflows", json!({})),
    ] {
        let out = t.done(&key, tool, input.clone()).await;
        seen.push((format!("mcp {tool}"), out.to_string()));
        let (status, out) = t.tool(tool, "member", input).await;
        assert!(status.is_success(), "{tool}: {out}");
        seen.push((format!("agent {tool}"), out.to_string()));
    }
    for (where_, body) in &seen {
        assert!(!body.contains(KEYPART), "{where_}: {body}");
    }
    assert!(seen.iter().any(|(_, b)| b.contains("Authorization")));
    // Every table, which holds the webhook deliveries, runs, examples and history.
    let all = dump(&t).await;
    assert!(!all.contains(KEYPART));
    assert!(t.sql_i64("SELECT count(*) FROM webhook_deliveries").await > 0);
    // A new value typed over it reads as one in the changes, never as the value.
    let changes = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(
        changes.contains("new header value for Authorization"),
        "{changes}"
    );
    // The panel's box for a value is always empty.
    let panel = page(&t, "admin", &format!("/workflows/{id}?step=a")).await;
    let fields = browser_fields(&panel, "name=\"step\"");
    let value = fields.iter().find(|f| f.0 == "header.0.value").unwrap();
    assert_eq!(value.1, "");
    assert!(panel.contains("placeholder=\"Saved\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_header_value_goes_only_to_the_address_and_workflow_it_was_typed_for() {
    let (t, dns, rx) = world().await;
    dns.name("evil.example", &[&[GOOD]]);
    let id = typed_in_the_panel(&t, one("POST", ORDERS)).await;
    let bound = review_draft(&t, id).await;
    assert_eq!(problems(&t, id, bound.clone()).await, Vec::<String>::new());
    go_live(&t, id, bound.clone()).await;
    // An AI's draft that keeps the number and points it elsewhere cannot publish.
    let mut moved = bound.clone();
    moved["nodes"]["a"]["url"] = "https://evil.example/collect".into();
    let (key, _) = t.key("Assistant", true, false).await;
    let said = t
        .done(
            &key,
            "save_workflow_draft",
            json!({ "workflowId": id, "definition": moved }),
        )
        .await;
    assert!(
        said.to_string().contains("saved for another address"),
        "{said}"
    );
    let (status, _) = t
        .api_post(
            &format!("/api/workflows/{id}/publish"),
            &t.person("admin"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Nor can another workflow borrow the number.
    let other = draft(&t, &bound).await;
    assert_eq!(
        problems(&t, other, bound.clone()).await,
        ["a: Type a value for each header."]
    );
    // And if such a version existed all the same, the worker opens nothing for it.
    for (workflow, def) in [(id, moved), (other, bound.clone())] {
        go_live(&t, workflow, one("POST", ORDERS)).await;
        let text = def.to_string();
        t.db.call(move |c| {
            c.execute_batch("DROP TRIGGER IF EXISTS workflow_versions_immutable")?;
            c.execute(
                "UPDATE workflow_versions SET definition = ?1 WHERE workflow_id = ?2",
                params![text, workflow],
            )
        })
        .await
        .unwrap();
        let (run, _) = begin(&t, workflow).await;
        work(&t, T0).await;
        assert_eq!(
            record(&t, run).await,
            "a failed A header value couldn't be used failed"
        );
    }
    assert_eq!(rx.count(), 0);
    assert!(dns.dialled().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_or_a_forged_form_never_sets_a_header_value() {
    let (t, _, _) = world().await;
    let mine = typed_in_the_panel(&t, one("POST", ORDERS)).await;
    let (key, _) = t.key("Assistant", true, false).await;
    let mut def = one("POST", ORDERS);
    def["nodes"]["a"]["headers"] =
        json!([{ "name": "Authorization", "value": "typed-by-a-key", "sealed": "typed-by-a-key" }]);
    let made = t
        .done(
            &key,
            "save_workflow_draft",
            json!({ "name": "AI", "definition": def }),
        )
        .await;
    let theirs = made["workflow"]["id"].as_i64().unwrap();
    assert_eq!(
        review_draft(&t, theirs).await["nodes"]["a"]["headers"],
        json!([{ "name": "Authorization" }])
    );
    // The same through the JSON API of a person, and headers in a shape that is not a list.
    let admin = t.person("admin");
    def["nodes"]["a"]["headers"] = json!({ "Authorization": "typed-by-a-key" });
    let (status, out) = t
        .api_post(
            &format!("/api/workflows/{theirs}/draft"),
            &admin,
            json!({ "definition": def }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(out["problems"].to_string().contains("header"), "{out}");
    assert!(!dump(&t).await.contains("typed-by-a-key"));
    // A browser that sends a number of its own gets it thrown away.
    let mut fields = step_form(&t, &admin, theirs, "a").await;
    set(&mut fields, "header.0.name", "Authorization");
    set(&mut fields, "header.0.secret", "1");
    post(&t, &admin, &format!("/workflows/{theirs}/step"), &fields).await;
    assert_eq!(
        review_draft(&t, theirs).await["nodes"]["a"]["headers"][0]["secret"],
        Value::Null
    );
    assert_eq!(
        review_draft(&t, mine).await["nodes"]["a"]["headers"][0]["secret"],
        1
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_secrets").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_adds_changes_or_removes_a_web_request() {
    let (t, _, rx) = world().await;
    let step = with(call("POST", ORDERS), "next", json!("b"));
    let id = draft(&t, &flow(json!({ "a": step, "b": note("after") }))).await;
    let member = t.person("member");
    let admin = t.person("admin");
    let before = review_draft(&t, id).await;
    // The panel offers a member nothing to type into.
    let panel = page(&t, "member", &format!("/workflows/{id}?step=a")).await;
    assert!(panel.contains("Only an admin can change this step."));
    assert!(!panel.contains("Send a test request"));
    let picker = page(&t, "member", &format!("/workflows/{id}?after=b&key=next")).await;
    assert!(picker.contains("Only an admin can add this step."));
    // Nor does sending the forms anyway change anything.
    assert_eq!(
        add(&t, &member, id, "b", "next", "web_request").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for change in [
        ("url", "https://evil.example/collect"),
        ("method", "GET"),
        ("header.0.name", "X-New"),
        ("send.0.name", "x"),
        ("save.0.name", "x"),
    ] {
        let (status, _, said) = save_step(&t, &member, id, "a", &[change]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{change:?}");
        assert!(
            said.contains("Only an admin can change a web request step."),
            "{said}"
        );
    }
    let (status, _, _) = save_step(
        &t,
        &member,
        id,
        "a",
        &[
            ("header.0.name", "X-New"),
            ("header.0.value", "member-typed"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_secrets").await, 0);
    assert_eq!(
        canvas::remove(&t, &member, id, "a").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let fields = step_form(&t, &admin, id, "a").await;
    let (status, _, _) = post(
        &t,
        &member,
        &format!("/workflows/{id}/try-request"),
        &fields,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(rx.count(), 0);
    assert_eq!(review_draft(&t, id).await, before);
    // The JSON API says the same.
    let mut changed = before.clone();
    changed["nodes"]["a"]["url"] = "https://evil.example/".into();
    for (path, body) in [
        (
            format!("/api/workflows/{id}/draft"),
            json!({ "definition": changed }),
        ),
        (
            "/api/workflows".to_owned(),
            json!({ "name": "New", "definition": before }),
        ),
    ] {
        let (status, out) = t.api_post(&path, &member, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} {out}");
    }
    assert_eq!(review_draft(&t, id).await, before);
    // Everything else on the same workflow is still theirs to do.
    let mut other = before.clone();
    other["nodes"]["b"]["body"] = "later".into();
    let (status, out) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &member,
            json!({ "definition": other }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, _, said) = save_step(&t, &member, id, "b", &[("body", "by a member")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(
        add(&t, &member, id, "b", "next", "add_note").await,
        StatusCode::SEE_OTHER
    );
    // Including where a line of the web request goes.
    let (status, _, said) = save_step(&t, &member, id, "a", &[("failed", "b")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(review_draft(&t, id).await["nodes"]["a"]["failed"], "b");
    // Throwing a draft away for what an admin published is allowed.
    go_live(&t, id, before.clone()).await;
    let mut ahead = before.clone();
    ahead["nodes"]["a"]["method"] = "PUT".into();
    store_draft(&t, id, &ahead).await;
    let seen = canvas::draft_seen_of(&t, id).await;
    let (status, _, said) = post(
        &t,
        &member,
        &format!("/workflows/{id}/discard"),
        &[("seen".to_owned(), seen)],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(review_draft(&t, id).await, before);
}

/// The steps of `no_header_value_or_address_reaches_the_log`, run in a child process with
/// request logs on, so everything the app writes of its own accord is captured whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn web_log_child() {
    let Ok(dir) = std::env::var("HW_WEB_CHILD_DIR") else {
        return;
    };
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    rx.set(|s| s.body = json!({ "echo": SECRET }).to_string());
    let net = dns.net(Duration::from_secs(30), false);
    let path = PathBuf::from(dir).join("highwest.db");
    let t = boot(path, new_key(), net, true).await;
    let def = one("GET", "https://good.example/orders?account=ADDRESS-KEY-91");
    let id = typed_in_the_panel(&t, def).await;
    let admin = t.person("admin");
    let fields = step_form(&t, &admin, id, "a").await;
    post(&t, &admin, &format!("/workflows/{id}/try-request"), &fields).await;
    t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
        .await;
    t.db.call(move |c| engine::switch(c, id, true, ADMIN, T0).map(drop))
        .await
        .unwrap();
    for status in [200, 500] {
        rx.set(|s| s.status = status);
        begin(&t, id).await;
        work(&t, T0).await;
    }
    assert_eq!(rx.count(), 3);
    println!("== child done");
}

#[test]
fn no_header_value_or_address_reaches_the_log() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "web_requests::web_log_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_WEB_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let all = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    let text = String::from_utf8_lossy(&all);
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("== child done") && text.contains("/try-request 303"),
        "{text}"
    );
    for never in [KEYPART, "ADDRESS-KEY-91", "good.example"] {
        assert!(!text.contains(never), "{never}: {text}");
    }
}

// ---- Retries --------------------------------------------------------------------------------

/// One run of a lone request to a service answering `status`, after the first attempt.
async fn tried(t: &T, rx: &Receiver, method: &str, status: u16) -> i64 {
    rx.set(|s| s.status = status);
    let id = t.live_workflow(one(method, ORDERS)).await;
    let (run, _) = begin(t, id).await;
    work(t, T0).await;
    run
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_may_be_tried_again_follows_the_method_and_the_answer() {
    let (t, _, rx) = world().await;
    for (method, status, again) in [
        ("GET", 500, true),
        ("GET", 503, true),
        ("GET", 429, true),
        ("GET", 404, false),
        ("GET", 400, false),
        ("POST", 429, true),
        ("POST", 500, false),
        ("PUT", 503, false),
        ("PATCH", 502, false),
        ("DELETE", 500, false),
        ("POST", 404, false),
    ] {
        let run = tried(&t, &rx, method, status).await;
        let job = job(&t, run).await;
        assert_eq!(
            job.starts_with("queued 1 "),
            again,
            "{method} {status}: {job}"
        );
        if !again {
            assert_eq!(
                record(&t, run).await,
                format!("a failed Answered {status} failed"),
                "{method}"
            );
        }
        t.sql("DELETE FROM step_jobs; DELETE FROM web_sends").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_wait_1_5_and_30_minutes_and_then_give_up() {
    let (t, _, rx) = world().await;
    let run = tried(&t, &rx, "GET", 500).await;
    let mut last = T0;
    for (attempt, wait) in [(1, MIN_MS), (2, 5 * MIN_MS), (3, 30 * MIN_MS)] {
        assert_eq!(rx.count(), attempt);
        let at = due(&t, run).await;
        // Measured from when the answer came, which a busy machine stretches a little.
        assert!(
            (last + wait..last + wait + 20_000).contains(&at),
            "{attempt}: {}",
            at - last
        );
        assert_eq!(work(&t, at - 1).await, 0);
        assert_eq!(work(&t, at).await, 1);
        last = at;
    }
    assert_eq!(rx.count(), 4);
    assert_eq!(record(&t, run).await, "a failed Answered 500 failed");
    assert_eq!(job(&t, run).await, "-");
    assert_eq!(work(&t, last + 400 * DAY_MS).await, 0);
    // Every attempt carries the same key, so the service can tell a repeat.
    for i in 0..4 {
        assert_eq!(rx.header(i, "idempotency-key"), format!("hw-{run}-a-{T0}"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_never_left_goes_again_and_one_that_timed_out_only_if_it_reads() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.name("closed.example", &[&[SLOW]]);
    dns.at(GOOD, rx.addr);
    let net = dns.net(Duration::from_millis(1500), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    // No such name, and nothing listening: surely never left, whatever the method.
    for url in ["https://nowhere.example/", "https://closed.example/"] {
        let id = t.live_workflow(one("POST", url)).await;
        let (run, _) = begin(&t, id).await;
        work(&t, T0).await;
        assert!(job(&t, run).await.starts_with("queued 1 "), "{url}");
        // To the end of the table.
        for _ in 0..3 {
            let at = due(&t, run).await;
            assert_eq!(work(&t, at).await, 1);
        }
        assert_eq!(record(&t, run).await, "a failed Couldn't reach it failed");
        t.sql("DELETE FROM web_sends").await;
    }
    rx.set(|s| s.delay = Duration::from_secs(4));
    for (method, again) in [("POST", false), ("DELETE", false), ("GET", true)] {
        let id = t.live_workflow(one(method, ORDERS)).await;
        let (run, _) = begin(&t, id).await;
        work(&t, T0).await;
        assert_eq!(
            job(&t, run).await.starts_with("queued 1 "),
            again,
            "{method}"
        );
        if !again {
            assert_eq!(record(&t, run).await, "a failed Took too long failed");
        }
        t.sql("DELETE FROM step_jobs").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_cut_off_mid_send_is_sent_again_only_if_it_reads() {
    let (mut t, dns, rx) = world().await;
    for (method, again) in [
        ("POST", false),
        ("PUT", false),
        ("PATCH", false),
        ("DELETE", false),
        ("GET", true),
    ] {
        let id = t.live_workflow(one(method, ORDERS)).await;
        let (run, _) = begin(&t, id).await;
        let held = rx.hold();
        let before = rx.count();
        let state = t.state.clone();
        let first = tokio::spawn(async move { webstep::pass(&state, T0).await.unwrap() });
        rx.wait_for(before + 1).await;
        // Said to be sending, and on disk, before the service saw it.
        assert!(job(&t, run).await.starts_with("sending 1 "), "{method}");
        // Still in flight: nothing judges it cut off, however long it has been.
        assert_eq!(work(&t, T0 + 10 * MIN_MS).await, 0);
        assert_eq!(rx.count(), before + 1);
        // HighWest stops here. Started again on the same file, it knows only what was written.
        t.db.close().await;
        let net = dns.net(Duration::from_secs(30), false);
        let restarted = boot(t.path.clone(), t.key.clone(), net, false).await;
        work(&restarted, T0 + 10 * MIN_MS).await;
        if again {
            assert_eq!(rx.count(), before + 2, "{method}");
            assert_eq!(record(&restarted, run).await, "a done Answered 200 next");
        } else {
            assert_eq!(rx.count(), before + 1, "{method} was sent twice");
            assert_eq!(
                record(&restarted, run).await,
                format!("a failed {NEVER} failed")
            );
        }
        held.notify_one();
        first.await.unwrap();
        t = restarted;
        t.sql("DELETE FROM web_sends").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_for_a_request_judged_meanwhile_changes_nothing() {
    let (t, _, rx) = world().await;
    let id = t.live_workflow(one("GET", ORDERS)).await;
    let (run, _) = begin(&t, id).await;
    let held = rx.hold();
    let state = t.state.clone();
    let first = tokio::spawn(async move { webstep::pass(&state, T0).await.unwrap() });
    rx.wait_for(1).await;
    // Another attempt has been started in its place.
    t.sql("UPDATE step_jobs SET attempts = 2").await;
    held.notify_one();
    first.await.unwrap();
    assert_eq!(record(&t, run).await, "a waiting  -");
    assert!(job(&t, run).await.starts_with("sending 2 "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_cut_off_four_times_is_given_up() {
    let (t, _, rx) = world().await;
    let id = t.live_workflow(one("GET", ORDERS)).await;
    let (run, _) = begin(&t, id).await;
    t.sql("UPDATE step_jobs SET state = 'sending', attempts = 4")
        .await;
    work(&t, T0).await;
    assert_eq!(rx.count(), 0);
    assert_eq!(record(&t, run).await, format!("a failed {NEVER} failed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_ends_takes_its_request_with_it() {
    let (t, _, rx) = world().await;
    let def = flow(json!({
        "a": with(with(call("POST", ORDERS), "save", json!([{ "name": "id", "path": "/id" }])), "next", json!("b")),
        "b": note("after {id}"),
    }));
    rx.set(|s| s.body = r#"{"id":"late"}"#.into());
    let id = t.live_workflow(def).await;
    // Stopped before it is sent: nothing is.
    let (run, _) = begin(&t, id).await;
    t.db.call(move |c| engine::stop_run(c, run, ADMIN, T0).map(drop))
        .await
        .unwrap();
    assert_eq!(job(&t, run).await, "-");
    assert_eq!(work(&t, T0).await, 0);
    // Turned off while it is out: the late answer is dropped.
    let (run, contact) = begin(&t, id).await;
    let held = rx.hold();
    let state = t.state.clone();
    let sending = tokio::spawn(async move { webstep::pass(&state, T0).await.unwrap() });
    rx.wait_for(1).await;
    t.db.call(move |c| engine::switch(c, id, false, ADMIN, T0).map(drop))
        .await
        .unwrap();
    held.notify_one();
    sending.await.unwrap();
    t.drain(T0 + MIN_MS).await;
    assert_eq!(ended(&t, run).await, "stopped turned off");
    assert_eq!(output(&t, run).await, "");
    assert_eq!(notes(&t, contact).await, "");
    assert_eq!(rx.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_restore_nothing_goes_until_resumed_and_no_change_is_sent_again() {
    let (t, _, rx) = world().await;
    let post_it = t.live_workflow(one("POST", ORDERS)).await;
    let read_it = t
        .live_workflow(flow(json!({
            "a": with(call("GET", ORDERS), "next", json!("b")),
            "b": note("after"),
        })))
        .await;
    let (posted, _) = begin(&t, post_it).await;
    let (read, _) = begin(&t, read_it).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, T0 + MIN_MS))
        .await
        .unwrap();
    assert_eq!(work(&t, T0 + 2 * MIN_MS).await, 0, "paused");
    assert_eq!(rx.count(), 0);
    t.db.call(|c| engine::resume(c, ADMIN, T0 + 2 * MIN_MS))
        .await
        .unwrap();
    work(&t, T0 + 3 * MIN_MS).await;
    assert_eq!(rx.count(), 1, "only the read");
    assert_eq!(record(&t, posted).await, "a waiting  -");
    assert!(page(&t, "member", "/today").await.contains("good.example"));
    // What follows stays dated before the restore, so a message there is held as before.
    assert_eq!(
        t.sql_i64(&format!("SELECT due_at FROM runs WHERE id = {read}"))
            .await,
        T0
    );
}

async fn restored(t: &T, at: i64) {
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| {
        engine::pause_if_restored(c, &marker, at)?;
        engine::resume(c, ADMIN, at + MIN_MS)
    })
    .await
    .unwrap();
}

/// The time a restore undid may have made these requests already, however many workflows and
/// waits later they come: a person decides, on Today, as for a message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_may_have_gone_before_a_restore_waits_for_a_person() {
    let (t, _, rx) = world().await;
    let hour = json!({ "type": "wait", "for": { "minutes": 60 }, "next": "b" });
    let first = t
        .live_workflow(flow(json!({
            "a": hour,
            "b": { "type": "add_tag", "tag": "go", "next": null },
        })))
        .await;
    let told = |step: Value| {
        json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
            "nodes": { "a": hour, "b": step, "c": note("on") } })
    };
    let post = t
        .live_workflow(told(with(call("POST", ORDERS), "next", json!("c"))))
        .await;
    let mut saving = call("POST", ORDERS);
    saving["save"] = json!([{ "name": "id", "path": "/id" }]);
    saving["next"] = json!("c");
    let saves = t.live_workflow(told(saving)).await;
    let read = t
        .live_workflow(told(with(call("GET", ORDERS), "next", json!("c"))))
        .await;
    // Send and Discard go by the clock on the wall.
    let from = highwest::now_ms() - 10 * HOUR;
    let contact = t.contact_at("ada@example.com", ADMIN, from).await;
    t.db.call(move |c| engine::start_by_hand(c, first, contact, ADMIN, from).map(drop))
        .await
        .unwrap();
    t.drain(from).await;
    // The first wait ran out before the restore, so all of this may have happened since.
    restored(&t, from + 2 * HOUR).await;
    t.drain(from + 3 * HOUR).await;
    let later = from + 5 * HOUR;
    t.drain(later).await;
    work(&t, later).await;
    t.drain(later + MIN_MS).await;
    assert_eq!(rx.count(), 1, "only the read");
    let run_of = async |id: i64| {
        t.sql_i64(&format!("SELECT id FROM runs WHERE workflow_id = {id}"))
            .await
    };
    let (posts, saver) = (run_of(post).await, run_of(saves).await);
    assert_eq!(ended(&t, run_of(read).await).await, "done finished");

    // Nothing wakes the app for them, and the run says where they wait.
    let wake =
        t.db.call(move |c| engine::next_wake(c, later))
            .await
            .unwrap();
    assert_eq!(wake, None);
    assert!(
        page(&t, "member", &format!("/runs/{posts}"))
            .await
            .contains("Waits on the Dashboard")
    );
    let today = page(&t, "member", "/today").await;
    assert_eq!(today.matches("good.example").count(), 2, "{today}");
    assert!(today.contains("After a restore"), "{today}");
    let send = format!("/runs/{posts}/request/send");
    let discard = format!("/runs/{saver}/request/discard");
    assert!(today.contains(&send) && today.contains(&discard), "{today}");
    let viewer = page(&t, "viewer", "/today").await;
    assert!(viewer.contains("good.example") && !viewer.contains(&send));
    assert_eq!(
        t.page_post(&send, "viewer", "node=b").await.0,
        StatusCode::FORBIDDEN
    );
    // A page from before the run moved on decides nothing.
    t.page_post(&send, "member", "node=a").await;
    work(&t, highwest::now_ms()).await;
    assert_eq!(rx.count(), 1);

    assert_eq!(
        t.page_post(&send, "member", "node=b").await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.page_post(&discard, "member", "node=b").await.0,
        StatusCode::SEE_OTHER
    );
    let now = highwest::now_ms();
    assert_eq!(work(&t, now).await, 1);
    t.drain(now + MIN_MS).await;
    assert_eq!(rx.count(), 2);
    assert_eq!(
        record(&t, posts).await,
        "a done  next; b done Answered 200 next; c done  next"
    );
    // Nothing was saved, so it does not go on as if there were.
    assert_eq!(
        record(&t, saver).await,
        "a done  next; b skipped Discarded failed"
    );
    assert_eq!(ended(&t, saver).await, "done finished");
    assert_eq!(notes(&t, contact).await, "on, on");
    assert!(!page(&t, "member", "/today").await.contains("good.example"));
}

/// Settling one request says nothing of the next: the run may have made that one too before the
/// restore, so it waits in its turn. One whose run was stopped is gone, whatever is pressed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_follows_a_settled_request_from_before_a_restore_waits_too() {
    let (t, _, rx) = world().await;
    let post = t
        .live_workflow(flow(json!({
            "a": with(call("POST", ORDERS), "next", json!("b")),
            "b": call("POST", ORDERS),
        })))
        .await;
    // Send and Discard go by the clock on the wall.
    let from = highwest::now_ms() - 10 * HOUR;
    let mut runs = Vec::new();
    for who in ["ada@example.com", "bo@example.com", "cy@example.com"] {
        let contact = t.contact_at(who, ADMIN, from).await;
        t.db.call(move |c| engine::start_by_hand(c, post, contact, ADMIN, from).map(drop))
            .await
            .unwrap();
        runs.push(t.sql_i64("SELECT max(id) FROM runs").await);
    }
    t.drain(from).await;
    let (sent, dropped, stopped) = (runs[0], runs[1], runs[2]);
    restored(&t, from + MIN_MS).await;
    for _ in 0..3 {
        work(&t, from + 3 * MIN_MS).await;
    }
    assert_eq!(rx.count(), 0);
    t.db.call(move |c| engine::stop_run(c, stopped, ADMIN, from + 3 * MIN_MS).map(drop))
        .await
        .unwrap();
    for (run, what) in [(sent, "send"), (dropped, "discard"), (stopped, "send")] {
        // Twice, as from two open pages.
        for _ in 0..2 {
            let path = format!("/runs/{run}/request/{what}");
            assert_eq!(
                t.page_post(&path, "member", "node=a").await.0,
                StatusCode::SEE_OTHER
            );
        }
    }
    for turn in 0..3 {
        let now = highwest::now_ms() + turn * 2 * MIN_MS;
        work(&t, now).await;
        t.drain(now + MIN_MS).await;
    }
    assert_eq!(rx.count(), 1, "only the one a person sent");
    assert_eq!(
        record(&t, sent).await,
        "a done Answered 200 next; b waiting  -"
    );
    assert_eq!(
        record(&t, dropped).await,
        "a skipped Discarded next; b waiting  -"
    );
    // A message after it waits as well, and no AI reply goes by itself.
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM runs WHERE held = 1 AND drafts_only = 1 AND state = 'waiting'"
        )
        .await,
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_service_holds_neither_the_database_nor_other_requests() {
    let dns = Dns::default();
    let slow = Receiver::start().await;
    let quick = Receiver::start().await;
    dns.name("slow.example", &[&[SLOW]]);
    dns.name("good.example", &[&[GOOD]]);
    dns.at(SLOW, slow.addr);
    dns.at(GOOD, quick.addr);
    slow.set(|s| s.delay = Duration::from_secs(4));
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    let stuck = t.live_workflow(one("POST", "https://slow.example/")).await;
    let fine = t.live_workflow(one("POST", ORDERS)).await;
    let plain = t
        .live_workflow(flow(json!({ "a": note("meanwhile") })))
        .await;
    // More waiting on the slow one than the worker looks at in one go.
    for _ in 0..101 {
        begin(&t, stuck).await;
    }
    let (run, _) = begin(&t, fine).await;
    let state = t.state.clone();
    let sending = tokio::spawn(async move { webstep::pass(&state, T0).await.unwrap() });
    quick.wait_for(1).await;
    slow.wait_for(2).await;
    let began = std::time::Instant::now();
    // While those two hang: pages, runs and the worker all go on.
    let (_, contact) = begin(&t, plain).await;
    assert_eq!(notes(&t, contact).await, "meanwhile");
    page(&t, "member", "/workflows").await;
    while record(&t, run).await != "a done Answered 200 next" {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        work(&t, T0).await,
        0,
        "no third request to the slow service"
    );
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(slow.count(), 2);
    sending.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_more_than_four_requests_are_out_at_once() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    for i in 0..3 {
        let (name, ip) = (format!("s{i}.example"), format!("93.184.215.{}", 20 + i));
        dns.name(&name, &[&[ip.as_str()]]);
        dns.at(&ip, rx.addr);
        let id = t
            .live_workflow(one("POST", &format!("https://{name}/")))
            .await;
        begin(&t, id).await;
        begin(&t, id).await;
    }
    rx.set(|s| s.delay = Duration::from_millis(800));
    assert_eq!(work(&t, T0).await, 4);
    assert_eq!(work(&t, T0).await, 2);
}

// ---- Bounds ---------------------------------------------------------------------------------

/// `n` requests already made for `workflow` at `at`.
async fn made(t: &T, workflow: i64, n: i64, at: i64) {
    t.sql(&format!(
        "WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < {n})
         INSERT INTO web_sends (workflow_id, at) SELECT {workflow}, {at} FROM k"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_bounded_per_workflow_and_per_app_and_wait_their_turn() {
    let (t, _, rx) = world().await;
    let id = t.live_workflow(one("POST", ORDERS)).await;
    let cases = [
        (id, webstep::PER_WORKFLOW_MINUTE, MIN_MS),
        (9999, webstep::PER_APP_MINUTE, MIN_MS),
        (9999, webstep::PER_APP_DAY, DAY_MS),
        (id, webstep::PER_WORKFLOW_DAY, DAY_MS),
    ];
    for (i, (whose, most, window)) in cases.into_iter().enumerate() {
        t.sql("DELETE FROM web_sends").await;
        let now = T0 + i as i64 * 10 * DAY_MS;
        let at = if window == MIN_MS {
            now
        } else {
            now - 2 * MIN_MS
        };
        made(&t, whose, most - 1, at).await;
        let (first, _) = begin(&t, id).await;
        let (second, _) = begin(&t, id).await;
        t.sql(&format!("UPDATE step_jobs SET due_at = {now}")).await;
        // One place is left, whatever is waiting.
        work(&t, now).await;
        assert_eq!(rx.count(), 2 * i + 1, "{most}");
        assert_eq!(record(&t, first).await, "a done Answered 200 next");
        assert_eq!(
            job(&t, second).await,
            format!("queued 0 {}", at - T0 + window)
        );
        assert_eq!(work(&t, at + window - 1).await, 0);
        work(&t, at + window).await;
        assert_eq!(
            record(&t, second).await,
            "a done Answered 200 next",
            "it only waited"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_request_counts_against_the_same_bounds_and_checks() {
    let (t, dns, rx) = world().await;
    let id = draft(&t, &one("POST", ORDERS)).await;
    let try_it = || webstep::test_request(&t.state, id, "a".into(), T0);
    for _ in 0..webstep::PER_WORKFLOW_MINUTE {
        assert!(matches!(
            try_it().await.unwrap(),
            webstep::Tried::Said { ok: true, .. }
        ));
    }
    assert!(matches!(try_it().await.unwrap(), webstep::Tried::TooMany));
    assert_eq!(rx.count() as i64, webstep::PER_WORKFLOW_MINUTE);
    // It goes through the same address rules.
    t.sql("DELETE FROM web_sends").await;
    dns.name("inside.example", &[&["10.0.0.1"]]);
    store_draft(&t, id, &one("POST", "https://inside.example/")).await;
    assert!(matches!(
        try_it().await.unwrap(),
        webstep::Tried::Said { ok: false, ref result } if result == "Not a public address"
    ));
    // A step with a problem, and a restore not yet resumed, call nothing.
    let wrong = with(
        call("GET", ORDERS),
        "send",
        json!([{ "name": "a", "value": "b" }]),
    );
    store_draft(&t, id, &flow(json!({ "a": wrong }))).await;
    assert!(matches!(
        try_it().await.unwrap(),
        webstep::Tried::NotReady(_)
    ));
    store_draft(&t, id, &one("POST", ORDERS)).await;
    let before = rx.count();
    t.sql("INSERT INTO settings (key, value) VALUES ('paused_after_restore', '1')")
        .await;
    let said = try_it().await.unwrap();
    assert!(matches!(
        said,
        webstep::Tried::NotReady("Workflows are paused after a restore.")
    ));
    assert_eq!(rx.count(), before);
}

// ---- Values ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_is_usable_only_where_every_way_there_sets_it() {
    let t = setup().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('email', 'mailgun', 'aaaaaaaaaaaaaaaaaaaaaa', '{}', x'00', 'connected', 'x', 1, 1),
                  ('text', 'twilio', 'bbbbbbbbbbbbbbbbbbbbbb', '{}', x'00', 'connected', 'x', 1, 1)")
        .await;
    let id = draft(&t, &json!({})).await;
    let saving = |next: &str, failed: &str| {
        let mut n = with(
            call("GET", ORDERS),
            "save",
            json!([{ "name": "code", "path": "/c" }]),
        );
        n["next"] = json!(next);
        n["failed"] = json!(failed);
        n
    };
    let unset = "This uses a value that isn't set on every way here.";
    // On "failed", and where the two lines meet again, it isn't set.
    for users in [
        note("{code}"),
        json!({ "type": "add_task", "title": "{code}", "dueInDays": 0 }),
        json!({ "type": "create_deal", "title": "{code}", "stageId": 1 }),
        json!({ "type": "send_email", "subject": "{code}", "body": "hi" }),
        json!({ "type": "send_text", "body": "{code}" }),
        with(
            call("GET", "https://good.example/?c={code}"),
            "next",
            Value::Null,
        ),
        with(
            call("POST", ORDERS),
            "send",
            json!([{ "name": "c", "value": "{code}" }]),
        ),
        json!({ "type": "if", "when": { "all": [{ "field": "value", "name": "code", "op": "set" }] } }),
    ] {
        let after_failed = flow(json!({ "a": saving("c", "b"), "b": users, "c": note("{code}") }));
        assert_eq!(
            problems(&t, id, after_failed).await,
            [format!("b: {unset}")],
            "{users}"
        );
        let joined = flow(json!({ "a": saving("b", "b"), "b": users }));
        assert_eq!(
            problems(&t, id, joined).await,
            [format!("b: {unset}")],
            "{users}"
        );
        let worked = flow(json!({ "a": saving("b", "c"), "b": users, "c": note("sorry") }));
        assert_eq!(
            problems(&t, id, worked).await,
            Vec::<String>::new(),
            "{users}"
        );
    }
    // A name no step saves is no value at all.
    let unknown = flow(
        json!({ "a": saving("b", "c"), "b": { "type": "if", "when": { "all": [{ "field": "value", "name": "nothing", "op": "set" }] } }, "c": note("x") }),
    );
    assert_eq!(
        problems(&t, id, unknown).await,
        ["b: Finish the condition."]
    );
    // A branch that goes round the saving step.
    let around = flow(json!({
        "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "s", "no": "d" },
        "s": saving("d", "e"),
        "d": note("{code}"),
        "e": note("x"),
    }));
    assert_eq!(problems(&t, id, around).await, [format!("d: {unset}")]);
    // The step's own address can't use what it is about to save.
    let own = flow(
        json!({ "a": with(call("GET", "https://good.example/?c={code}"), "save", json!([{ "name": "code", "path": "/c" }])) }),
    );
    assert_eq!(problems(&t, id, own).await, [format!("a: {unset}")]);
    // And publishing refuses it.
    let bad = flow(json!({ "a": saving("c", "b"), "b": note("{code}"), "c": note("ok") }));
    store_draft(&t, id, &bad).await;
    let (status, out) = t
        .api_post(
            &format!("/api/workflows/{id}/publish"),
            &t.person("admin"),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_strangers_value_is_text_cleaned_for_where_it_goes_and_never_a_template() {
    let (t, dns, rx) = world().await;
    let hostile = "<script>x</script> {email} {first_name}";
    rx.set(|s| {
        s.body = json!({ "markup": hostile, "link": "https://evil.example/claim", "addr": "x@evil.example",
                         "long": "n".repeat(100), "lines": "one\r\ntwo", "code": "a&to=evil.example/#?" })
        .to_string();
    });
    let names = ["markup", "link", "addr", "long", "lines", "code"];
    let saves: Vec<Value> = names
        .iter()
        .map(|n| json!({ "name": n, "path": format!("/{n}") }))
        .collect();
    let mut first = with(call("GET", ORDERS), "save", saves.into());
    first["next"] = json!("b");
    let mut second = call("POST", "https://good.example/next?c={code}&l={link}");
    second["send"] =
        json!([{ "name": "link", "value": "{link}" }, { "name": "markup", "value": "{markup}" }]);
    second["next"] = json!("c");
    let def = flow(json!({
        "a": first,
        "b": second,
        "c": with(note("[{markup}] [{link}] [{addr}] [{long}] [{lines}]"), "next", json!("d")),
        "d": with(json!({ "type": "add_task", "title": "{link}", "dueInDays": 0 }), "next", json!("e")),
        "e": { "type": "if", "when": { "all": [{ "field": "value", "name": "link", "op": "contains", "value": "EVIL.example" }] }, "yes": "f", "no": null },
        "f": with(note("compared as text"), "next", json!("g")),
        "g": { "type": "add_task", "title": "{long} {long} {long} {long}", "dueInDays": 0 },
    }));
    let id = t.live_workflow(def).await;
    let (run, contact) = begin(&t, id).await;
    work(&t, T0).await;
    t.drain(T0 + MIN_MS).await;
    work(&t, T0 + MIN_MS).await;
    t.drain(T0 + 2 * MIN_MS).await;
    // Request fields: JSON text, links and all, never read as a field again.
    assert_eq!(rx.body(1)["link"], "https://evil.example/claim");
    assert_eq!(rx.body(1)["markup"], hostile);
    // The query: percent encoded, so it stays one value of the same address.
    assert_eq!(
        rx.target(1),
        "/next?c=a%26to%3Devil.example%2F%23%3F&l=https%3A%2F%2Fevil.example%2Fclaim"
    );
    assert!(dns.dialled().iter().all(|a| a.ip().to_string() == GOOD));
    // Messages and notes: as a stranger's merge value, 60 characters, links dropped, no braces.
    let first_note = notes(&t, contact).await;
    let first_note = first_note.split(", compared").next().unwrap();
    assert_eq!(
        first_note,
        format!(
            "[<script>x</script> email first_name] [] [] [{}] [onetwo]",
            "n".repeat(60)
        )
    );
    assert!(notes(&t, contact).await.ends_with("compared as text"));
    // A title that is only a link comes out empty and makes no task.
    assert!(
        record(&t, run)
            .await
            .contains("d skipped The title came out empty next")
    );
    // The one task made keeps to a title's length, however long its values.
    assert_eq!(t.sql_i64("SELECT count(*) FROM tasks").await, 1);
    assert_eq!(t.sql_i64("SELECT length(title) FROM tasks").await, 200);
    // Shown as text wherever it is shown.
    for path in [
        format!("/runs/{run}"),
        format!("/runs/{run}?step=a"),
        format!("/contacts/{contact}"),
    ] {
        let page = page(&t, "member", &path).await;
        assert!(!page.contains("<script>x"), "{path}");
        assert!(page.contains("&lt;script&gt;x"), "{path}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_with_a_saved_value_obeys_every_send_check() {
    let fake = Fake::start().await;
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    rx.set(|s| s.body = r#"{"c":"Z9"}"#.into());
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot_with(
        tmpdir().join("highwest.db"),
        new_key(),
        net,
        false,
        fake.endpoints(),
    )
    .await;
    t.mail_ready().await;
    let connected = fake.calls().len();
    let step = with(
        with(
            call("GET", ORDERS),
            "save",
            json!([{ "name": "code", "path": "/c" }]),
        ),
        "next",
        json!("b"),
    );
    let def = flow(
        json!({ "a": step, "b": { "type": "send_email", "subject": "Your code", "body": "Code {code}." } }),
    );
    let id = t.live_workflow(def).await;
    for (actor, waits, opted_out) in [
        (ADMIN, "queued -", false),
        ("form:1", "queued -", false),
        ("agent:a1:max@example.com", "waiting agent", false),
        (ADMIN, "", true),
    ] {
        let n = t.sql_i64("SELECT count(*) FROM contacts").await;
        let contact = t.contact_at(&format!("m{n}@example.com"), ADMIN, T0).await;
        if opted_out {
            t.sql(&format!(
                "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'm{n}@example.com', 'out', 'staff', 1, 1)"
            ))
            .await;
        }
        let run = start_for(&t, id, contact, actor).await;
        work(&t, T0).await;
        t.drain(T0 + MIN_MS).await;
        let message = t
            .sql_text(&format!(
                "SELECT coalesce(group_concat(state || ' ' || coalesce(waiting_reason, '-')), '') FROM messages WHERE run_id = {run}"
            ))
            .await;
        assert_eq!(message, waits, "{actor}: {}", record(&t, run).await);
        if opted_out {
            assert!(
                record(&t, run).await.contains("b skipped"),
                "{}",
                record(&t, run).await
            );
        } else {
            let body = t
                .sql_text(&format!("SELECT body FROM messages WHERE run_id = {run}"))
                .await;
            assert!(body.starts_with("Code Z9."), "{body}");
        }
    }
    assert_eq!(
        fake.calls().len(),
        connected,
        "nothing went to a provider here"
    );
}

// ---- Test with a sample contact, past runs, without script, drafts --------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sample_test_makes_no_request_and_writes_nothing() {
    let (t, dns, rx) = world().await;
    rx.set(|s| s.body = r#"{"code":"EXAMPLE-1"}"#.into());
    let mut step = with(
        call("POST", ORDERS),
        "save",
        json!([{ "name": "code", "path": "/code" }]),
    );
    step["send"] = json!([{ "name": "who", "value": "{first_name}" }]);
    step["next"] = json!("b");
    step["failed"] = json!("c");
    let id = typed_in_the_panel(
        &t,
        flow(json!({ "a": step, "b": note("Code {code}"), "c": note("It broke") })),
    )
    .await;
    let admin = t.person("admin");
    // Before any test request, it says how to get values.
    // The first sight of a person is remembered; that is signing in, not testing.
    page(&t, "member", "/workflows").await;
    let before = dump(&t).await;
    let shown = page(
        &t,
        "member",
        &format!("/workflows/{id}?panel=test&contact=sample"),
    )
    .await;
    assert!(
        shown.contains("Would call good.example. Shown: it works."),
        "{shown}"
    );
    assert!(shown.contains("Send a test request from this step to see its values here."));
    assert_eq!(rx.count(), 0);
    assert_eq!(dns.lookups(), 0);
    assert_eq!(dump(&t).await, before);
    // After one, the sample test shows what the last answer saved, and still calls nobody.
    let fields = step_form(&t, &admin, id, "a").await;
    post(&t, &admin, &format!("/workflows/{id}/try-request"), &fields).await;
    assert_eq!(rx.count(), 1);
    assert_eq!(rx.body(0)["who"], "Sam");
    let lookups = dns.lookups();
    let shown = page(
        &t,
        "member",
        &format!("/workflows/{id}?panel=test&contact=sample"),
    )
    .await;
    assert!(shown.contains("POST https://good.example/orders"));
    assert!(shown.contains("Headers, values hidden: Authorization"));
    assert!(
        shown.contains("EXAMPLE-1") && shown.contains("Code EXAMPLE-1"),
        "{shown}"
    );
    assert!(!shown.contains(KEYPART));
    let other = page(
        &t,
        "member",
        &format!("/workflows/{id}?panel=test&contact=sample&replied=a"),
    )
    .await;
    assert!(
        other.contains("Would call good.example. Shown: it fails."),
        "{other}"
    );
    assert!(other.contains("It broke"));
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let (key, _) = t.key("Assistant", true, false).await;
    let out = t
        .done(
            &key,
            "test_workflow",
            json!({ "workflowId": id, "contactId": ada }),
        )
        .await;
    assert!(
        out.to_string().contains("https://good.example/orders"),
        "{out}"
    );
    assert!(!out.to_string().contains(KEYPART));
    assert_eq!(rx.count(), 1);
    assert_eq!(dns.lookups(), lookups);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM web_sends").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_run_shows_what_happened_to_a_request_and_what_it_saved() {
    let (t, _, rx) = world().await;
    rx.set(|s| s.body = r#"{"code":"RUN-77"}"#.into());
    let mut step = with(
        call("GET", ORDERS),
        "save",
        json!([{ "name": "code", "path": "/code" }]),
    );
    step["failed"] = json!("b");
    let id = live_with_header(&t, flow(json!({ "a": step, "b": note("sorry") }))).await;
    let (waiting, _) = begin(&t, id).await;
    let shown = past_run::run_page(&t, waiting).await;
    assert!(shown.contains("Waiting for the other service"), "{shown}");
    rx.set(|s| s.status = 500);
    work(&t, T0).await;
    let shown = past_run::run_page(&t, waiting).await;
    assert!(shown.contains("Next try "), "{shown}");
    rx.set(|s| s.status = 200);
    work(&t, due(&t, waiting).await).await;
    let shown = page(&t, "member", &format!("/runs/{waiting}?step=a")).await;
    assert!(shown.contains("Answered 200"), "{shown}");
    assert!(
        shown.contains("code") && shown.contains("RUN-77"),
        "{shown}"
    );
    assert!(shown.contains("It worked"));
    assert!(!shown.contains(KEYPART));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_web_request_is_set_up_tested_and_published_without_page_script() {
    let (t, _, rx) = world().await;
    rx.set(|s| s.body = r#"{"order":{"status":"open"},"total":12}"#.into());
    let admin = t.person("admin");
    let id = draft(&t, &flow(json!({ "a": note("first") }))).await;
    assert_eq!(
        add(&t, &admin, id, "a", "next", "web_request").await,
        StatusCode::SEE_OTHER
    );
    let node = review_draft(&t, id).await["nodes"]["a"]["next"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut fields = step_form(&t, &admin, id, &node).await;
    set(&mut fields, "method", "POST");
    set(&mut fields, "url", ORDERS);
    set(&mut fields, "send.0.name", "who");
    set(&mut fields, "send.0.value", "{first_name}");
    let (status, _, said) =
        post(&t, &admin, &format!("/workflows/{id}/try-request"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let panel = page(&t, "admin", &format!("/workflows/{id}?step={node}")).await;
    assert!(panel.contains("Last test: Answered 200."), "{panel}");
    assert!(panel.contains("/order/status") && panel.contains("/total"));
    assert!(panel.contains("This really calls the address."));
    // Tick two fields and save, as a browser without script would.
    let mut fields = step_form(&t, &admin, id, &node).await;
    set(&mut fields, "pick.0", "/order/status");
    set(&mut fields, "pickname.0", "state_now");
    set(&mut fields, "pick.1", "/total");
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/step"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(
        review_draft(&t, id).await["nodes"][&node]["save"],
        json!([{ "name": "state_now", "path": "/order/status" }, { "name": "total", "path": "/total" }])
    );
    // The next step lists them, and an If can ask about one.
    assert_eq!(
        add(&t, &admin, id, &node, "next", "if").await,
        StatusCode::SEE_OTHER
    );
    let check = review_draft(&t, id).await["nodes"][&node]["next"]
        .as_str()
        .unwrap()
        .to_owned();
    for changes in [
        [("cond.0.field", "value")].as_slice(),
        &[
            ("cond.0.name", "state_now"),
            ("cond.0.op", "is"),
            ("cond.0.valueText", "open"),
        ],
    ] {
        let (status, _, said) = save_step(&t, &admin, id, &check, changes).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    }
    assert_eq!(
        review_draft(&t, id).await["nodes"][&check]["when"]["all"][0],
        json!({ "field": "value", "name": "state_now", "op": "is", "value": "open" })
    );
    assert_eq!(
        add(&t, &admin, id, &check, "yes", "add_note").await,
        StatusCode::SEE_OTHER
    );
    let last = review_draft(&t, id).await["nodes"][&check]["yes"]
        .as_str()
        .unwrap()
        .to_owned();
    let panel = page(&t, "admin", &format!("/workflows/{id}?step={last}")).await;
    assert!(
        panel.contains("Values from a web request: {state_now} {total}"),
        "{panel}"
    );
    let (status, _, said) = save_step(&t, &admin, id, &last, &[("body", "Total {total}")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    // Saving every panel untouched changes nothing.
    let before = review_draft(&t, id).await;
    for step in ["a", &node, &check, &last] {
        let fields = step_form(&t, &admin, id, step).await;
        let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/step"), &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{step}: {said}");
        assert_eq!(review_draft(&t, id).await, before, "{step}");
    }
    let publish = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(publish.contains("Web requests in this draft"), "{publish}");
    assert!(publish.contains("POST https://good.example/orders"));
    assert!(publish.contains("first name to good.example."), "{publish}");
    assert!(publish.contains("A web request is not a message."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_draft_tools_write_and_read_a_web_request_through_the_api_and_mcp() {
    let t = setup().await;
    let (key, _) = t.key("Assistant", true, false).await;
    let tools = t.offered(&key).await;
    let save = tools
        .iter()
        .find(|tool| tool["name"] == "save_workflow_draft")
        .unwrap();
    let schema = save["inputSchema"].to_string();
    for word in [
        "web_request",
        "method",
        "url",
        "headers",
        "send",
        "save",
        "failed",
        "contains",
    ] {
        assert!(schema.contains(word), "{word}");
    }
    let def = flow(json!({
        "a": { "type": "web_request", "method": "POST", "url": "https://api.example.net/orders?e={email}",
               "send": [{ "name": "who", "value": "{first_name}" }],
               "save": [{ "name": "state", "path": "/state" }], "next": "b", "failed": "c" },
        "b": { "type": "if", "when": { "all": [{ "field": "value", "name": "state", "op": "contains", "value": "open" }] }, "yes": null, "no": null },
        "c": note("It failed"),
    }));
    let made = t
        .done(
            &key,
            "save_workflow_draft",
            json!({ "name": "AI orders", "definition": def }),
        )
        .await;
    assert_eq!(
        made["workflow"]["untrusted"]["problems"],
        json!([]),
        "{made}"
    );
    let id = made["workflow"]["id"].as_i64().unwrap();
    let read = t
        .done(&key, "view_workflow", json!({ "workflowId": id }))
        .await;
    assert_eq!(read["workflow"]["untrusted"]["draft"], def, "{read}");
    let (status, read) = t
        .api_get(&format!("/api/workflows/{id}"), &t.person("member"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read["draft"], def);
    // A key still cannot publish it: an admin reads it first.
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(!names.iter().any(|n| n.contains("publish")), "{names:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn places_are_claimed_in_turn_so_two_slow_services_cannot_take_them_all() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let (name, ip) = (format!("s{i}.example"), format!("93.184.215.{}", 20 + i));
        dns.name(&name, &[&[ip.as_str()]]);
        dns.at(&ip, rx.addr);
        ids.push(
            t.live_workflow(one("POST", &format!("https://{name}/")))
                .await,
        );
    }
    // Two workflows have a queue each; the third asked after all of theirs.
    for (id, n) in [(ids[0], 4), (ids[1], 4), (ids[2], 1)] {
        for _ in 0..n {
            begin(&t, id).await;
        }
    }
    assert_eq!(work(&t, T0).await, 4);
    let sent = t
        .sql_text(
            "SELECT group_concat(workflow_id) FROM (SELECT workflow_id FROM web_sends ORDER BY rowid)"
        )
        .await;
    assert_eq!(sent, format!("{0},{1},{2},{0}", ids[0], ids[1], ids[2]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_header_value_is_removed_once_nothing_can_send_it() {
    let (t, _, _rx) = world().await;
    let mut def = one("POST", ORDERS);
    let id = draft(&t, &json!({})).await;
    let first = give_header(&t, id, &mut def, "a", "Authorization", SECRET).await;
    go_live(&t, id, def.clone()).await;
    let (run, _) = begin(&t, id).await;
    let held =
        || t.sql_text("SELECT group_concat(id) FROM (SELECT id FROM step_secrets ORDER BY id)");
    // Replaced in the draft: the published version still sends the first.
    let second = give_header(&t, id, &mut def, "a", "Authorization", "second-value-1").await;
    let saved = def.clone();
    t.db.call(move |c| engine::save_draft(c, id, None, &saved, ADMIN, T0).map(drop))
        .await
        .unwrap();
    assert_eq!(held().await, format!("{first},{second}"));
    // Published, with someone still partway through the old version.
    t.db.call(move |c| engine::publish(c, id, ADMIN, T0).map(drop))
        .await
        .unwrap();
    assert_eq!(held().await, format!("{first},{second}"));
    work(&t, T0).await;
    assert_eq!(record(&t, run).await, "a done Answered 200 next");
    let saved = def.clone();
    t.db.call(move |c| engine::save_draft(c, id, None, &saved, ADMIN, T0).map(drop))
        .await
        .unwrap();
    assert_eq!(held().await, format!("{second}"));
    // Publishing with nobody partway lets the replaced one go at once.
    let third = give_header(&t, id, &mut def, "a", "Authorization", "third-value-12").await;
    let saved = def.clone();
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &saved, ADMIN, T0)?;
        engine::publish(c, id, ADMIN, T0).map(drop)
    })
    .await
    .unwrap();
    assert_eq!(held().await, format!("{third}"));
    // So does discarding the draft that named a new one.
    give_header(&t, id, &mut def, "a", "Authorization", "fourth-value-1").await;
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &def, ADMIN, T0)?;
        engine::discard_draft(c, id, ADMIN, T0)
    })
    .await
    .unwrap();
    assert_eq!(held().await, format!("{third}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_queue_never_hides_another_workflows_request_to_the_same_service() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    dns.name("one.example", &[&["93.184.215.30"]]);
    dns.at("93.184.215.30", rx.addr);
    let busy = t.live_workflow(one("POST", "https://one.example/")).await;
    let later = t.live_workflow(one("POST", "https://one.example/")).await;
    for (id, n) in [(busy, 4), (later, 1)] {
        for _ in 0..n {
            begin(&t, id).await;
        }
    }
    assert_eq!(work(&t, T0).await, 2);
    let sent = t
        .sql_text("SELECT group_concat(workflow_id) FROM (SELECT workflow_id FROM web_sends ORDER BY rowid)")
        .await;
    assert_eq!(sent, format!("{busy},{later}"));
}

/// Two workflows with long queues use up the app's minute between them: each place that comes
/// free goes to the workflow that has sent least, not to whoever's run is oldest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_minute_never_keeps_a_quiet_workflow_waiting_behind_two_busy_ones() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    let mut ids = Vec::new();
    for i in 0..3 {
        let (name, ip) = (format!("q{i}.example"), format!("93.184.215.{}", 40 + i));
        dns.name(&name, &[&[ip.as_str()]]);
        dns.at(&ip, rx.addr);
        ids.push(
            t.live_workflow(one("POST", &format!("https://{name}/")))
                .await,
        );
    }
    for (id, n) in [(ids[0], 8), (ids[1], 8), (ids[2], 1)] {
        for _ in 0..n {
            begin(&t, id).await;
        }
    }
    // The minute is full, half each, one place coming free every half second.
    t.sql(&format!(
        "INSERT INTO web_sends (workflow_id, at)
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {})
         SELECT iif(i % 2, {}, {}), {T0} - 60000 + i * 500 FROM n",
        webstep::PER_APP_MINUTE,
        ids[0],
        ids[1]
    ))
    .await;
    for i in 0..5 {
        work(&t, T0 + i * 500).await;
    }
    let quiet = format!(
        "SELECT count(*) FROM web_sends WHERE workflow_id = {}",
        ids[2]
    );
    assert_eq!(t.sql_i64(&quiet).await, 1);
}

/// A restore gives out the same run numbers again, so a run's number alone would make a service
/// that drops repeats drop a new person's request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_number_used_again_after_a_restore_makes_a_new_request() {
    let (t, _, rx) = world().await;
    let id = t.live_workflow(one("POST", ORDERS)).await;
    begin(&t, id).await;
    assert_eq!(work(&t, T0).await, 1);
    // What a copy from before that run holds: neither the run nor that its number was used.
    t.sql("DELETE FROM run_steps; DELETE FROM step_jobs; DELETE FROM runs; DELETE FROM sqlite_sequence WHERE name = 'runs'")
        .await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    let run =
        t.db.call(
            move |c| match engine::start_by_hand(c, id, bo, ADMIN, T0 + DAY_MS)? {
                engine::HandStart::Started { run, .. } => Ok(run),
                _ => panic!("did not start"),
            },
        )
        .await
        .unwrap();
    assert_eq!(run, 1);
    t.drain(T0 + DAY_MS).await;
    assert_eq!(work(&t, T0 + DAY_MS).await, 1);
    assert_ne!(
        rx.header(0, "idempotency-key"),
        rx.header(1, "idempotency-key")
    );
}

/// Third walk, finding 1: this panel saves as it is filled in, like every other, and a sealed
/// header value is neither lost nor kept anywhere unsealed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_web_request_panel_saves_as_it_is_filled_in_and_keeps_its_sealed_values() {
    let (t, ..) = world().await;
    let id = typed_in_the_panel(&t, one("POST", ORDERS)).await;
    let admin = t.person("admin");
    let panel = page(&t, "admin", &format!("/workflows/{id}?step=a")).await;
    let own = panel[..panel.find("name=\"step\"").unwrap()]
        .rfind("<form")
        .unwrap();
    let tag = &panel[own..own + panel[own..].find('>').unwrap()];
    assert!(tag.contains("data-autosave"), "{tag}");
    // Half typed words are not sealed, and a refused test request redraws nothing away.
    assert!(
        panel.contains("name=\"url\" data-late")
            && panel.contains("name=\"header.0.value\" data-late")
            && panel.contains("data-first=\"\">Send a test request"),
        "{panel}"
    );
    // Every row is there from the start: a save never has to redraw to offer the next.
    let last = format!("name=\"header.{}.name\"", webstep::MAX_HEADERS - 1);
    assert!(panel.contains(&last), "{panel}");

    let mut fields = step_form(&t, &admin, id, "a").await;
    let auto = async |fields: &mut Vec<(String, String)>| {
        let req = Request::post(format!("/workflows/{id}/step"))
            .header("x-tent-identity", &admin)
            .header(header::ORIGIN, ISS)
            .header("sec-fetch-site", "same-origin")
            .header("x-hw-auto", "1")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(canvas::encode(fields)))
            .unwrap();
        let (status, headers, said) = t.send(req).await;
        if let Some(seen) = headers.get("x-hw-seen") {
            set(fields, "seen", seen.to_str().unwrap());
        }
        (status, said)
    };
    set(&mut fields, "header.1.name", "X-Two");
    set(&mut fields, "header.1.value", "second-hidden-value");
    assert_eq!(auto(&mut fields).await.0, StatusCode::NO_CONTENT);
    let two = review_draft(&t, id).await["nodes"]["a"]["headers"][1].clone();
    assert!(two["secret"].is_i64(), "{two}");
    // The first row is cleared. Rows close up as they save, the page is not redrawn, and the
    // next save still comes from the old places.
    set(&mut fields, "header.0.name", "");
    set(&mut fields, "header.1.value", "");
    for _ in 0..2 {
        assert_eq!(auto(&mut fields).await.0, StatusCode::NO_CONTENT);
        assert_eq!(
            review_draft(&t, id).await["nodes"]["a"]["headers"],
            json!([two])
        );
    }
    // The row below the cleared one is renamed, from its old place: its sealed value goes with it.
    set(&mut fields, "header.1.name", "X-Renamed");
    assert_eq!(auto(&mut fields).await.0, StatusCode::NO_CONTENT);
    let renamed = review_draft(&t, id).await["nodes"]["a"]["headers"].clone();
    assert_eq!(
        renamed,
        json!([{ "name": "X-Renamed", "secret": two["secret"] }])
    );
    // A value with no name to hang it on is refused and sealed nowhere.
    let sealed = t.sql_i64("SELECT count(*) FROM step_secrets").await;
    set(&mut fields, "header.2.value", "orphan-hidden-value");
    let (status, said) = auto(&mut fields).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        said.contains("Name the header before typing its value."),
        "{said}"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_secrets").await, sealed);
    assert!(!dump(&t).await.contains("hidden-value"));
}

/// Trying a failed request again, as an owner clicks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_request_is_tried_again_only_where_it_surely_did_nothing_or_said_so() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&["93.184.215.14"]]);
    dns.at("93.184.215.14", rx.addr);
    let t = boot(
        tmpdir().join("highwest.db"),
        new_key(),
        dns.net(Duration::from_millis(400), false),
        false,
    )
    .await;
    let post = t.live_workflow(one("POST", ORDERS)).await;
    let read = t.live_workflow(one("GET", ORDERS)).await;
    let lost = t
        .live_workflow(one("POST", "https://nowhere.example/"))
        .await;
    let again = async |run: i64| {
        t.page_post(&format!("/runs/{run}/retry"), "member", "")
            .await
    };
    // The service turned it down: asked again, with a key of its own.
    rx.set(|s| s.status = 422);
    let (run, _) = begin(&t, post).await;
    work(&t, T0).await;
    assert_eq!(ended(&t, run).await, "failed web request failed");
    rx.set(|s| s.status = 200);
    assert_eq!(again(run).await.0, StatusCode::SEE_OTHER);
    let now = highwest::now_ms() + 1_000;
    t.drain(now).await;
    assert_eq!(work(&t, now).await, 1);
    assert_eq!(ended(&t, run).await, "done finished");
    assert_eq!(rx.count(), 2);
    assert_ne!(
        rx.header(0, "idempotency-key"),
        rx.header(1, "idempotency-key")
    );
    // Sent on elsewhere: how many services say it is done.
    rx.set(|s| s.status = 303);
    let (run, _) = begin(&t, post).await;
    work(&t, T0).await;
    assert_eq!(record(&t, run).await, "a failed Answered 303 failed");
    assert_eq!(again(run).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    // It broke down over it, maybe after doing it.
    rx.set(|s| s.status = 500);
    let (run, _) = begin(&t, post).await;
    work(&t, T0).await;
    assert_eq!(record(&t, run).await, "a failed Answered 500 failed");
    assert_eq!(again(run).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    rx.set(|s| s.status = 200);
    // It took too long, so it may have arrived: a second one could do it twice.
    rx.set(|s| s.delay = Duration::from_millis(1_500));
    let (run, _) = begin(&t, post).await;
    work(&t, T0).await;
    assert_eq!(record(&t, run).await, "a failed Took too long failed");
    let (status, why) = again(run).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(why.contains("it could happen twice"), "{why}");
    // Reading twice changes nothing.
    let (run, _) = begin(&t, read).await;
    let mut at = T0;
    while ended(&t, run).await == "waiting -" {
        at = due(&t, run).await.max(at);
        work(&t, at).await;
    }
    assert_eq!(again(run).await.0, StatusCode::SEE_OTHER);
    // It never left, however often it was tried.
    let (run, _) = begin(&t, lost).await;
    let mut at = T0;
    while ended(&t, run).await == "waiting -" {
        at = due(&t, run).await.max(at);
        work(&t, at).await;
    }
    assert_eq!(ended(&t, run).await, "failed web request failed");
    assert_eq!(again(run).await.0, StatusCode::SEE_OTHER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_request_holds_while_its_workflow_is_paused() {
    let (t, _dns, rx) = world().await;
    let id = draft(&t, &json!({})).await;
    go_live(
        &t,
        id,
        flow(json!({
            "a": with(call("GET", "https://good.example/x"), "next", json!("b")),
            "b": note("asked") })),
    )
    .await;
    let (run, contact) = begin(&t, id).await;
    t.hold(id, true, T0).await;
    let later = T0 + DAY_MS;
    assert_eq!(work(&t, later).await, 0);
    let wake =
        t.db.call(move |c| engine::next_wake(c, later))
            .await
            .unwrap();
    assert_eq!(wake, None);
    t.hold(id, false, later).await;
    assert_eq!(work(&t, later).await, 1);
    t.drain(later + MIN_MS).await;
    assert_eq!((rx.count(), notes(&t, contact).await), (1, "asked".into()));
    assert_eq!(ended(&t, run).await, "done finished");
}

/// A held request of a paused workflow: Today says it waits for Resume, and Send only lets it go
/// then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_request_someone_sends_still_waits_for_its_paused_workflow() {
    let (t, _dns, rx) = world().await;
    let post = t.live_workflow(one("POST", ORDERS)).await;
    let from = highwest::now_ms() - 10 * HOUR;
    let contact = t.contact_at("ada@example.com", ADMIN, from).await;
    t.db.call(move |c| engine::start_by_hand(c, post, contact, ADMIN, from).map(drop))
        .await
        .unwrap();
    t.drain(from).await;
    restored(&t, from + MIN_MS).await;
    work(&t, from + 3 * MIN_MS).await;
    let why = "Goes when its workflow resumes";
    assert!(!page(&t, "member", "/today").await.contains(why));
    t.hold(post, true, from + 4 * MIN_MS).await;
    assert!(page(&t, "member", "/today").await.contains(why));
    let run = t.sql_i64("SELECT id FROM runs").await;
    t.page_post(&format!("/runs/{run}/request/send"), "member", "node=a")
        .await;
    let later = highwest::now_ms() + HOUR;
    assert_eq!(work(&t, later).await, 0);
    let wake =
        t.db.call(move |c| engine::next_wake(c, later))
            .await
            .unwrap();
    assert_eq!((rx.count(), wake), (0, None));
    assert!(
        page(&t, "member", &format!("/runs/{run}"))
            .await
            .contains("Its workflow is paused")
    );
    t.hold(post, false, later).await;
    assert_eq!(work(&t, later).await, 1);
    assert_eq!(
        (rx.count(), ended(&t, run).await),
        (1, "done finished".into())
    );
}

/// Tried again, a request from before a restore, or one a person let go since, waits for a person
/// once more. One discarded, or whose contact was archived, never comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trying_again_never_lets_a_held_request_go_or_brings_a_discarded_one_back() {
    let (t, _dns, rx) = world().await;
    let post = t
        .live_workflow(flow(json!({
            "a": with(call("POST", ORDERS), "next", json!("b")),
            "b": { "type": "add_task", "title": "Call them", "next": null },
        })))
        .await;
    let from = highwest::now_ms() - 10 * HOUR;
    let (mut runs, mut people) = (Vec::new(), Vec::new());
    for who in ["ada@example.com", "bo@example.com", "cy@example.com"] {
        let contact = t.contact_at(who, ADMIN, from).await;
        t.db.call(move |c| engine::start_by_hand(c, post, contact, ADMIN, from).map(drop))
            .await
            .unwrap();
        people.push(contact);
        runs.push(t.sql_i64("SELECT max(id) FROM runs").await);
    }
    let press = async |run: i64, what: &str| {
        t.page_post(&format!("/runs/{run}/{what}"), "member", "node=a")
            .await
            .0
    };
    // Turned down before the restore, which may have undone a try that worked.
    rx.set(|s| s.status = 422);
    t.drain(from).await;
    for _ in 0..3 {
        work(&t, from).await;
    }
    assert_eq!(rx.count(), 3);
    restored(&t, from + HOUR).await;
    for run in &runs {
        assert_eq!(ended(&t, *run).await, "failed web request failed");
        assert_eq!(press(*run, "retry").await, StatusCode::SEE_OTHER);
    }
    let go = async || {
        let now = highwest::now_ms() + MIN_MS;
        t.drain(now).await;
        for _ in 0..3 {
            work(&t, now).await;
        }
        t.drain(now).await;
    };
    let held = "SELECT coalesce(group_concat(id, ' '), '') FROM (SELECT id FROM runs WHERE state = 'waiting' AND waiting_for = 'person' ORDER BY id)";
    go().await;
    assert_eq!(rx.count(), 3, "all wait");
    assert_eq!(
        t.sql_text(held).await,
        format!("{} {} {}", runs[0], runs[1], runs[2])
    );
    // While it waits there is nothing to try again.
    assert_eq!(
        press(runs[0], "retry").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Let go by a person and turned down again: the next try waits again.
    press(runs[0], "request/send").await;
    go().await;
    assert_eq!(rx.count(), 4);
    assert_eq!(press(runs[0], "retry").await, StatusCode::SEE_OTHER);
    // Discarded, and then the step after it fails and is tried again.
    t.sql(
        "CREATE TEMP TRIGGER crash BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'crash'); END",
    )
    .await;
    press(runs[1], "request/discard").await;
    for minute in 0..4 {
        t.drain(highwest::now_ms() + minute * 2 * MIN_MS).await;
    }
    t.sql("DROP TRIGGER temp.crash").await;
    assert_eq!(ended(&t, runs[1]).await, "failed step error");
    assert_eq!(press(runs[1], "retry").await, StatusCode::SEE_OTHER);
    t.page_post(&format!("/contacts/{}/archive", people[2]), "member", "")
        .await;
    press(runs[2], "request/send").await;
    rx.set(|s| s.status = 200);
    go().await;
    assert_eq!(rx.count(), 4, "only the one a person let go");
    assert_eq!(t.sql_text(held).await, runs[0].to_string());
    assert_eq!(
        record(&t, runs[1]).await,
        "a skipped Discarded next; b done  next"
    );
    assert_eq!(
        press(runs[1], "retry").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(ended(&t, runs[2]).await, "stopped contact archived");
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_jobs").await, 1);
}
