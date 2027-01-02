//! C8: the "Webhook received" trigger. Every caller is inside this process, every service a web
//! request step names is faked, and nothing leaves this machine.

use super::canvas::{browser_fields, post, set, step_form, store_draft};
use super::public::{answer, from, live, raw, served, unsubscribe_token};
use super::texts::{ADA_PHONE, hold_twilio, text_setup, twilio_in};
use super::trial::untouched;
use super::webhooks::world;
use super::*;
use axum::http::Method;
use highwest::flowhook::{self, Got};
use highwest::webstep;

const JSON: &str = "application/json";
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
const PHONE: &str = "+12025550123";

/// A webhook trigger that reads the three fields and saves one value.
fn hook() -> Value {
    json!({ "type": "webhook", "email": "/email", "phone": "/phone", "name": "/name",
            "save": [{ "name": "order", "path": "/order" }] })
}

fn flow(nodes: Value) -> Value {
    json!({ "v": 2, "triggers": [hook()], "start": "a", "nodes": nodes })
}

fn noting() -> Value {
    flow(json!({ "a": { "type": "add_note", "body": "Order {order}" } }))
}

async fn key_of(t: &T, id: i64) -> String {
    t.sql_text(&format!(
        "SELECT key FROM workflow_hooks WHERE workflow_id = {id}"
    ))
    .await
}

/// A published, running workflow and the secret part of its address.
async fn running(t: &T, def: Value) -> (i64, String) {
    let id = t.live_workflow(def).await;
    (id, key_of(t, id).await)
}

/// One post taken in at `now`, as the public path takes it in.
async fn deliver(t: &T, key: &str, body: Value, now: i64) -> Got {
    let key = key.to_owned();
    t.db.call(move |c| {
        let raw = body.to_string().into_bytes();
        flowhook::receive(c, &key, &raw, &body, 0, now)
    })
    .await
    .unwrap()
}

/// Delivers and lets the engine do everything due.
async fn arrive(t: &T, key: &str, body: Value, now: i64) {
    assert!(matches!(deliver(t, key, body, now).await, Got::Taken));
    t.drain(now).await;
}

fn sent(peer: &str, key: &str, kind: &str, body: &str) -> Request<Body> {
    from(
        peer,
        Method::POST,
        &format!("/h/{key}"),
        kind,
        body.as_bytes(),
    )
}

async fn code(t: &T, key: &str, kind: &str, body: &str) -> StatusCode {
    t.send(sent("203.0.113.9", key, kind, body)).await.0
}

/// Each contact: name, email, phone, owner, source, consent.
async fn contacts(t: &T) -> String {
    t.sql_text(
        "SELECT coalesce(group_concat(first_name || '|' || last_name || '|' || coalesce(email, '-')
           || '|' || coalesce(phone, '-') || '|' || coalesce(owner_email, '-') || '|' || source
           || '|' || text_consent, '; ' ORDER BY id), '') FROM contacts",
    )
    .await
}

async fn count(t: &T, table: &str) -> i64 {
    t.sql_i64(&format!("SELECT count(*) FROM {table}")).await
}

async fn person(t: &T, first: &str, email: Option<&str>, phone: Option<&str>) -> i64 {
    let quoted = |v: Option<&str>| v.map_or("NULL".into(), |v| format!("'{v}'"));
    t.sql(&format!(
        "INSERT INTO contacts (first_name, last_name, company, email, phone, owner_email, source, created_at, updated_at)
         VALUES ('{first}', '', '', {}, {}, NULL, 'manual', 1, 1)",
        quoted(email),
        quoted(phone)
    ))
    .await;
    t.sql_i64("SELECT max(id) FROM contacts").await
}

/// The contacts a run was started for, in order.
async fn ran_for(t: &T) -> String {
    t.sql_text(
        "SELECT coalesce(group_concat(contact_id || ' ' || cause, ', ' ORDER BY id), '') FROM runs",
    )
    .await
}

async fn page(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

async fn notes(t: &T) -> String {
    t.sql_text("SELECT coalesce(group_concat(body, '; ' ORDER BY id), '') FROM notes")
        .await
}

async fn mail_row(t: &T) {
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)",
    )
    .await;
}

async fn messages(t: &T) -> String {
    t.sql_text(
        "SELECT coalesce(group_concat(state || ' ' || coalesce(waiting_reason, '-'), ', ' ORDER BY id), '')
         FROM messages WHERE direction = 'out'",
    )
    .await
}

// ---- The contact matching table, one row a test ----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_with_no_email_or_phone_only_counts() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    for body in [
        // Neither field present.
        json!({ "name": "Ada Lane", "order": 1 }),
        // Present and not usable.
        json!({ "email": "not an address", "order": 2 }),
        json!({ "phone": "12", "order": 3 }),
        // There, but not in a field the trigger reads.
        json!({ "mail": "a@example.com", "order": 4 }),
        // Not text.
        json!({ "email": { "address": "a@example.com" }, "order": 5 }),
        json!({ "email": "\u{e9}t\u{e9}", "order": 6 }),
    ] {
        arrive(&t, &key, body, T0).await;
    }
    for table in ["contacts", "runs", "hook_reviews"] {
        assert_eq!(count(&t, table).await, 0, "{table}");
    }
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT unmatched FROM workflow_hooks WHERE workflow_id = {id}"
        ))
        .await,
        6
    );
    let panel = page(&t, "member", &format!("/workflows/{id}?trigger=0")).await;
    assert!(
        panel.contains("6 posts had no email or phone, so nothing happened."),
        "{panel}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_nobody_matches_makes_one_contact_without_owner_or_consent() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    let body = json!({ "email": " Bo@Example.com ", "phone": PHONE, "name": "Bo Peep", "order": 7,
        "owner": "admin@example.com", "consent": true, "text_consent": "yes", "tags": ["vip"] });
    arrive(&t, &key, body, T0).await;
    assert_eq!(
        contacts(&t).await,
        format!("Bo|Peep|bo@example.com|{PHONE}|-|form|none")
    );
    let bo = t.sql_i64("SELECT id FROM contacts").await;
    assert_eq!(ran_for(&t).await, format!("{bo} form"));
    assert_eq!(notes(&t).await, "Order 7");
    assert_eq!(count(&t, "opt_outs").await, 0);
    assert_eq!(count(&t, "contact_tags").await, 0);
    assert_eq!(
        t.sql_text("SELECT actor || ' ' || cause FROM events WHERE type = 'webhook'")
            .await,
        format!("hook:{id} form")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_matching_by_email_fills_only_blanks() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let blank = person(&t, "", Some("blank@example.com"), None).await;
    let named = person(&t, "Ada", Some("ada@example.com"), None).await;
    for (email, order) in [("blank@example.com", 1), ("ADA@example.com", 2)] {
        let body = json!({ "email": email, "phone": PHONE, "name": "Eve Other", "order": order });
        arrive(&t, &key, body, T0).await;
    }
    assert_eq!(
        contacts(&t).await,
        "Eve|Other|blank@example.com|-|-|manual|none; Ada||ada@example.com|-|-|manual|none"
    );
    assert_eq!(ran_for(&t).await, format!("{blank} form, {named} form"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_matching_by_phone_fills_blanks_and_never_gives_an_email() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let id = person(&t, "", None, Some(PHONE)).await;
    let body = json!({ "email": "new@example.com", "phone": PHONE, "name": "Pat Doe" });
    arrive(&t, &key, body, T0).await;
    assert_eq!(
        contacts(&t).await,
        format!("Pat|Doe|-|{PHONE}|-|manual|none")
    );
    assert_eq!(ran_for(&t).await, format!("{id} form"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_whose_email_and_phone_are_one_contact_runs_for_it() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let id = person(&t, "Ada", Some("ada@example.com"), Some(PHONE)).await;
    let body = json!({ "email": "ada@example.com", "phone": PHONE, "name": "Other Name" });
    arrive(&t, &key, body, T0).await;
    assert_eq!(
        contacts(&t).await,
        format!("Ada||ada@example.com|{PHONE}|-|manual|none")
    );
    assert_eq!(ran_for(&t).await, format!("{id} form"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_matching_two_contacts_waits_on_today() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let ada = person(&t, "Ada", Some("ada@example.com"), None).await;
    let pat = person(&t, "", None, Some(PHONE)).await;
    let other = person(&t, "Zed", Some("zed@example.com"), None).await;
    let before = contacts(&t).await;
    let body = json!({ "email": "ada@example.com", "phone": PHONE, "name": "Who <b>", "order": 9 });
    arrive(&t, &key, body, highwest::now_ms()).await;
    assert_eq!(contacts(&t).await, before);
    assert_eq!(count(&t, "runs").await, 0);
    let review = t.sql_i64("SELECT id FROM hook_reviews").await;
    let today = page(&t, "member", "/today").await;
    assert!(
        today.contains(&format!("/today/hooks/{review}"))
            && today.contains(&format!("value=\"contact-{ada}\""))
            && today.contains(&format!("value=\"contact-{pat}\""))
            && today.contains("Who &lt;b&gt;")
            && !today.contains("Who <b>"),
        "{today}"
    );
    assert!(!today.contains("value=\"new\""), "{today}");
    let viewer = page(&t, "viewer", "/today").await;
    assert!(!viewer.contains("/today/hooks/"), "{viewer}");
    let path = format!("/today/hooks/{review}");
    let pick = vec![("choice".to_owned(), format!("contact-{pat}"))];
    assert_eq!(
        post(&t, &t.person("viewer"), &path, &pick).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&t, &t.agent("a1", "member"), &path, &pick).await.0,
        StatusCode::UNAUTHORIZED
    );
    // A contact the post never matched can't be forced in, nor a new one made beside two.
    for forged in [format!("contact-{other}"), "new".to_owned()] {
        // "new" stays refused even once nobody holds that email or phone any more.
        if forged == "new" {
            t.sql(&format!(
                "UPDATE contacts SET email = 'moved' || id || '@example.com', phone = NULL WHERE id IN ({ada}, {pat})"
            ))
            .await;
        }
        let fields = vec![("choice".to_owned(), forged.clone())];
        post(&t, &t.person("member"), &path, &fields).await;
        assert_eq!(count(&t, "runs").await, 0, "{forged}");
        assert_eq!(count(&t, "hook_reviews").await, 1, "{forged}");
    }
    t.sql(&format!(
        "UPDATE contacts SET email = NULL, phone = '{PHONE}' WHERE id = {pat}"
    ))
    .await;
    assert_eq!(
        post(&t, &t.person("member"), &path, &pick).await.0,
        StatusCode::SEE_OTHER
    );
    t.drain(highwest::now_ms()).await;
    // The person's choice does not make the stranger's post a person's: it stays `form`.
    assert_eq!(ran_for(&t).await, format!("{pat} form"));
    assert_eq!(count(&t, "hook_reviews").await, 0);
    assert_eq!(notes(&t).await, "Order 9");
    assert!(contacts(&t).await.contains(&format!("Who|<b>|-|{PHONE}")));
    // Answering it again does nothing.
    post(&t, &t.person("member"), &path, &pick).await;
    assert_eq!(count(&t, "runs").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_matching_an_archived_contact_waits_on_today() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    let old = person(&t, "Ada", Some("ada@example.com"), None).await;
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 5 WHERE id = {old}"
    ))
    .await;
    arrive(
        &t,
        &key,
        json!({ "email": "ada@example.com" }),
        highwest::now_ms(),
    )
    .await;
    assert_eq!(count(&t, "runs").await, 0);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE archived_at = 5")
            .await,
        1,
        "a post never restores a contact"
    );
    let today = page(&t, "admin", "/today").await;
    assert!(today.contains("Restore and start"), "{today}");
    // With the workflow off the answer is kept for later.
    let review = t.sql_i64("SELECT id FROM hook_reviews").await;
    let path = format!("/today/hooks/{review}");
    let pick = vec![("choice".to_owned(), format!("contact-{old}"))];
    t.db.call(move |c| engine::switch(c, id, false, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    let (status, _, said) = post(&t, &t.person("admin"), &path, &pick).await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert_eq!(count(&t, "hook_reviews").await, 1);
    t.db.call(move |c| engine::switch(c, id, true, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    assert_eq!(
        post(&t, &t.person("admin"), &path, &pick).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(count(&t, "runs").await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE archived_at IS NULL")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_with_a_look_alike_email_waits_on_today() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let ada = person(&t, "Ada", Some("ada@example.com"), Some(PHONE)).await;
    // A Cyrillic "а". The phone is Ada's, so a new contact would be refused: Ada is offered.
    let body = json!({ "email": "\u{430}da@example.com", "phone": PHONE });
    arrive(&t, &key, body, highwest::now_ms()).await;
    assert_eq!(count(&t, "runs").await, 0);
    assert_eq!(count(&t, "contacts").await, 1);
    let review = t.sql_i64("SELECT id FROM hook_reviews").await;
    let today = page(&t, "member", "/today").await;
    assert!(
        today.contains(&format!("value=\"contact-{ada}\"")) && !today.contains("value=\"new\""),
        "{today}"
    );
    let path = format!("/today/hooks/{review}");
    let ignore = vec![("choice".to_owned(), "ignore".to_owned())];
    assert_eq!(
        post(&t, &t.person("member"), &path, &ignore).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(count(&t, "hook_reviews").await, 0);
    assert_eq!(count(&t, "runs").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_that_is_not_one_leaves_the_phone_to_match() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let id = person(&t, "Pat", None, Some(PHONE)).await;
    arrive(&t, &key, json!({ "email": "nope", "phone": PHONE }), T0).await;
    assert_eq!(ran_for(&t).await, format!("{id} form"));
    assert_eq!(contacts(&t).await, format!("Pat||-|{PHONE}|-|manual|none"));
    // Nor does a word outside English: it is no look-alike of an email, so nothing waits.
    arrive(&t, &key, json!({ "email": "josé", "phone": PHONE }), T0 + 1).await;
    assert_eq!(count(&t, "hook_reviews").await, 0);
    assert_eq!(ran_for(&t).await, format!("{id} form, {id} form"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlong_fields_are_cut_or_left_out_and_never_fail_the_post() {
    let t = setup().await;
    let mut def = noting();
    def["triggers"][0]["save"] = json!(
        (0..10)
            .map(|i| json!({ "name": if i == 0 { "order".into() } else { format!("v{i}") }, "path": "/big" }))
            .collect::<Vec<_>>()
    );
    let (_, key) = running(&t, def).await;
    person(&t, "", None, Some(PHONE)).await;
    let long = format!("{}@example.com", "a".repeat(300));
    let body = json!({ "email": long, "phone": PHONE, "name": "n".repeat(500), "big": "\u{1F600}".repeat(150) });
    arrive(&t, &key, body, T0).await;
    assert_eq!(count(&t, "runs").await, 1);
    assert_eq!(
        t.sql_text("SELECT length(first_name) || ' ' || coalesce(email, '-') FROM contacts")
            .await,
        "200 -"
    );
    // By itself it names nobody.
    arrive(&t, &key, json!({ "email": long }), T0 + 1).await;
    assert_eq!(count(&t, "contacts").await, 1);
    assert_eq!(count(&t, "hook_reviews").await, 0);
    // What is saved fits beside the event, whole values only.
    assert!(
        t.sql_i64("SELECT length(CAST(data AS BLOB)) FROM events WHERE type = 'webhook'")
            .await
            <= 4096
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_alike_email_alone_waits_and_an_old_wait_is_gone() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    arrive(
        &t,
        &key,
        json!({ "email": "\u{430}da@example.com" }),
        highwest::now_ms(),
    )
    .await;
    assert_eq!(count(&t, "hook_reviews").await, 1);
    assert_eq!(count(&t, "contacts").await, 0);
    let review = t.sql_i64("SELECT id FROM hook_reviews").await;
    let path = format!("/today/hooks/{review}");
    arrive(
        &t,
        &key,
        json!({ "email": "\u{430}nn@example.com" }),
        highwest::now_ms(),
    )
    .await;
    // Aged after the later post, which would otherwise have cleared it.
    t.sql(&format!(
        "UPDATE hook_reviews SET received_at = {} WHERE id = {review}",
        highwest::now_ms() - 30 * DAY - 1
    ))
    .await;
    let today = page(&t, "member", "/today").await;
    assert!(
        today.contains(&format!("/today/hooks/{}", review + 1)) && !today.contains(&path),
        "{today}"
    );
    let add = vec![("choice".to_owned(), "new".to_owned())];
    post(&t, &t.person("member"), &path, &add).await;
    assert_eq!(count(&t, "contacts").await, 0);
    // A day with nothing turned away starts the count again.
    let workflow = t.sql_i64("SELECT workflow_id FROM workflow_hooks").await;
    t.sql("UPDATE workflow_hooks SET dropped = 50, dropped_at = 1")
        .await;
    taken(&t, workflow, 1000, T0).await;
    deliver(&t, &key, json!({ "email": "b@example.com" }), T0).await;
    assert_eq!(t.sql_i64("SELECT dropped FROM workflow_hooks").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_never_changes_consent_opt_out_or_owner() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    person(&t, "", Some("ada@example.com"), Some(PHONE)).await;
    t.sql(&format!(
        "UPDATE contacts SET text_consent = 'yes', text_consent_note = 'asked', text_consent_phone = '{PHONE}',
           text_consent_at = 4, owner_email = 'member@example.com';
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'ada@example.com', 'out', 'unsubscribe', 3, 3)"
    ))
    .await;
    let consent = "SELECT json_array(text_consent, text_consent_note, text_consent_phone, text_consent_at, owner_email, email, phone) FROM contacts";
    let opted = "SELECT json_group_array(json_array(channel, address, state, source, event_at, created_at, note)) FROM opt_outs";
    let before = (t.sql_text(consent).await, t.sql_text(opted).await);
    let body = json!({ "email": "ada@example.com", "phone": PHONE, "name": "A B", "consent": "yes",
        "text_consent": "no", "owner_email": "x@example.com", "unsubscribed": false });
    arrive(&t, &key, body, T0).await;
    assert_eq!((t.sql_text(consent).await, t.sql_text(opted).await), before);
    assert_eq!(count(&t, "runs").await, 1);
}

// ---- Its messages send by themselves -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_message_of_a_webhook_run_sends_through_web_requests_waits_and_joins() {
    let (t, _dns, rx) = world().await;
    mail_row(&t).await;
    let send = |next: Value| json!({ "type": "send_email", "subject": "Order", "body": "About {order}", "next": next });
    let (id, key) = running(
        &t,
        flow(json!({
            "a": { "type": "web_request", "method": "GET", "url": "https://good.example/x", "next": "b", "failed": "b" },
            "b": { "type": "wait", "for": { "hours": 1 }, "next": "c" },
            "c": { "type": "if", "when": { "all": [{ "field": "value", "name": "order", "op": "is", "value": "7" }] },
                   "yes": "d", "no": "d" },
            "d": send(json!("e")),
            "e": send(Value::Null),
        })),
    )
    .await;
    let at = highwest::now_ms();
    arrive(
        &t,
        &key,
        json!({ "email": "bo@example.com", "order": "7" }),
        at,
    )
    .await;
    assert_eq!(webstep::pass(&t.state, at).await.unwrap(), 1);
    t.drain(at + 60_000).await;
    // The web request went without anyone approving it, as the publish page says.
    assert_eq!(rx.count(), 1);
    assert_eq!(messages(&t).await, "");
    t.drain(at + 2 * HOUR).await;
    assert_eq!(messages(&t).await, "queued -, queued -");
    assert_eq!(
        t.sql_text(&format!("SELECT cause FROM runs WHERE workflow_id = {id}"))
            .await,
        "form"
    );
    let run = t.sql_i64("SELECT id FROM runs").await;
    let drawn = page(&t, "member", &format!("/runs/{run}")).await;
    assert!(
        drawn.contains("Started by a webhook") && !drawn.contains(&key),
        "{drawn}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_a_webhook_made_starts_other_workflows_that_send() {
    let t = setup().await;
    mail_row(&t).await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Welcome", "body": "Hello" } } }),
    )
    .await;
    let (_, key) = running(&t, noting()).await;
    arrive(&t, &key, json!({ "email": "bo@example.com" }), T0).await;
    assert_eq!(messages(&t).await, "queued -");
    assert_eq!(count(&t, "runs").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_that_also_starts_on_a_new_contact_starts_once_for_a_post() {
    let t = setup().await;
    let mut def = noting();
    def["triggers"] = json!([{ "type": "contact_added" }, hook()]);
    // `order` is not set when the contact is added by hand, so no step may use it.
    def["nodes"]["a"]["body"] = json!("Hello");
    let (_, key) = running(&t, def).await;
    arrive(&t, &key, json!({ "email": "bo@example.com" }), T0).await;
    assert_eq!(
        t.sql_text("SELECT group_concat(e.type) FROM runs r JOIN events e ON e.id = r.event_id")
            .await,
        "webhook"
    );
    t.contact_at("hand@example.com", ADMIN, T0).await;
    assert_eq!(count(&t, "runs").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_value_is_usable_only_where_every_way_in_sets_it() {
    let t = setup().await;
    let mut def = noting();
    def["triggers"] = json!([hook(), { "type": "started_by_hand" }]);
    let found = |def: Value| {
        let db = t.db.clone();
        async move {
            db.call(move |c| engine::validate(c, &def))
                .await
                .unwrap()
                .into_iter()
                .map(|(node, why)| format!("{node}: {why}"))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(found(noting()).await, Vec::<String>::new());
    assert_eq!(found(def).await, [format!("a: {}", webstep::UNSET)]);
    for (change, why) in [
        (
            json!({ "email": null, "phone": null }),
            "Pick the field that holds the email or the phone.",
        ),
        (
            json!({ "email": "email" }),
            "A field of the post starts with /.",
        ),
        (
            json!({ "save": [{ "name": "email", "path": "/e" }] }),
            "Name each saved value with small letters, numbers or _, and not like a contact field.",
        ),
        (
            json!({ "save": [{ "name": "order", "path": "e" }] }),
            "A field of the post starts with /.",
        ),
    ] {
        let mut def = noting();
        def["nodes"]["a"]["body"] = json!("Hello");
        for (k, v) in change.as_object().unwrap() {
            def["triggers"][0][k] = v.clone();
        }
        assert_eq!(found(def).await, [format!("trigger: {why}")], "{change}");
    }
    for (save, why) in [
        (json!("order"), "This trigger can't be read."),
        (
            json!(
                (0..21)
                    .map(|i| json!({ "name": format!("v{i}"), "path": "/v" }))
                    .collect::<Vec<_>>()
            ),
            "Save at most 20 values from the post.",
        ),
    ] {
        let mut def = noting();
        def["nodes"]["a"]["body"] = json!("Hello");
        def["triggers"][0]["save"] = save;
        assert_eq!(found(def).await, [format!("trigger: {why}")]);
    }
    let ten = |from: usize| {
        (from..from + 10)
            .map(|i| json!({ "name": format!("v{i}"), "path": "/v" }))
            .collect::<Vec<_>>()
    };
    let mut many = noting();
    many["triggers"][0]["save"] = (20..40)
        .map(|i| json!({ "name": format!("v{i}"), "path": "/v" }))
        .collect();
    many["nodes"] = json!({
        "a": { "type": "web_request", "method": "GET", "url": "https://good.example/x", "next": "b", "save": ten(0) },
        "b": { "type": "web_request", "method": "GET", "url": "https://good.example/x", "next": "c", "save": ten(10) },
        "c": { "type": "web_request", "method": "GET", "url": "https://good.example/x", "next": null, "save": [{ "name": "one_more", "path": "/v" }] } });
    assert!(
        found(many)
            .await
            .contains(&"trigger: Keep a workflow to 40 saved values.".to_owned())
    );
    let mut taken = noting();
    taken["nodes"] = json!({
        "a": { "type": "web_request", "method": "GET", "url": "https://good.example/x", "next": null,
               "save": [{ "name": "order", "path": "/o" }] } });
    assert_eq!(
        found(taken).await,
        [
            "a: Use each saved value name once.",
            "trigger: Give each saved value a name of its own."
        ]
    );
    let mut twice = noting();
    twice["triggers"] = json!([hook(), hook()]);
    assert_eq!(found(twice).await, ["trigger: A workflow has one webhook."]);
    let mut old = noting();
    old["v"] = json!(1);
    assert_eq!(found(old).await, ["trigger: A webhook needs version 2."]);
    let mut waits = noting();
    waits["nodes"] =
        json!({ "a": { "type": "wait", "event": { "type": "webhook" }, "limit": { "days": 1 } } });
    assert_eq!(found(waits).await, ["a: Pick what to wait for."]);
}

// ---- Caps and replay --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_that_is_too_big_too_deep_too_wide_or_unreadable_is_refused() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let sized = |n: usize| {
        let body = format!(
            "{{\"email\":\"a@example.com\",\"pad\":\"{}\"}}",
            "x".repeat(n)
        );
        let spare = body.len() - n;
        format!(
            "{{\"email\":\"a@example.com\",\"pad\":\"{}\"}}",
            "x".repeat(n - spare)
        )
    };
    assert_eq!(sized(16 * 1024).len(), 16 * 1024);
    let wide = |n: usize| {
        let mut m: serde_json::Map<String, Value> =
            (0..n - 1).map(|i| (format!("f{i}"), json!(i))).collect();
        m.insert("email".into(), json!("a@example.com"));
        Value::Object(m).to_string()
    };
    let deep = |n: usize| {
        let mut v = json!(1);
        for _ in 0..n - 1 {
            v = json!({ "d": v });
        }
        json!({ "email": "a@example.com", "d": v }).to_string()
    };
    let listed = json!({ "email": "a@example.com", "d": vec![1; 99] }).to_string();
    for (kind, body, status) in [
        (JSON, sized(16 * 1024 + 1), StatusCode::PAYLOAD_TOO_LARGE),
        (JSON, wide(101), StatusCode::BAD_REQUEST),
        (JSON, listed, StatusCode::BAD_REQUEST),
        (JSON, deep(6), StatusCode::BAD_REQUEST),
        (JSON, "[1]".into(), StatusCode::BAD_REQUEST),
        (JSON, "{".into(), StatusCode::BAD_REQUEST),
        (
            "text/plain",
            "{}".into(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            "application/x-www-form-urlencoded",
            (0..101).map(|i| format!("f{i}=1&")).collect::<String>(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "application/x-www-form-urlencoded",
            "f=1&".repeat(101),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        assert_eq!(
            code(&t, &key, kind, &body).await,
            status,
            "{kind} {body:.60}"
        );
    }
    for table in ["contacts", "runs", "hook_posts"] {
        assert_eq!(count(&t, table).await, 0, "{table}");
    }
    for (kind, body) in [
        (JSON, sized(16 * 1024)),
        ("application/json; charset=utf-8", wide(100)),
        (JSON, deep(5)),
        (
            "application/x-www-form-urlencoded",
            "email=b%40example.com&name=B+C&order=3&order=4".into(),
        ),
    ] {
        assert_eq!(code(&t, &key, kind, &body).await, StatusCode::OK, "{kind}");
    }
    assert_eq!(count(&t, "contacts").await, 2);
    assert_eq!(
        t.sql_text("SELECT json_extract(data, '$.values.order') FROM events WHERE type = 'webhook' ORDER BY id DESC")
            .await,
        "3",
        "the first value of a repeated field"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_address_and_the_app_take_only_so_many_posts_a_minute() {
    let t = setup().await;
    let mut keys = Vec::new();
    for _ in 0..3 {
        keys.push(running(&t, noting()).await.1);
    }
    for (n, key) in keys.iter().take(2).enumerate() {
        for i in 0..120 {
            let body = format!("{{\"order\":\"{n}-{i}\"}}");
            assert_eq!(code(&t, key, JSON, &body).await, StatusCode::OK, "{n} {i}");
        }
        let (status, h, _) = t.send(sent("203.0.113.9", key, JSON, "{}")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{n}");
        assert_eq!(h[header::RETRY_AFTER], "60");
    }
    // 240 taken in all: a third address has had none and is still refused.
    assert_eq!(
        code(&t, &keys[2], JSON, "{}").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(count(&t, "hook_posts").await, 240);
    // What the minute turned away is counted for Today.
    assert!(
        t.sql_i64("SELECT dropped FROM workflow_hooks ORDER BY workflow_id LIMIT 1")
            .await
            >= 1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_hour_of_posts_still_sends_only_sixty_messages() {
    let (t, _fake) = super::mail_setup().await;
    let mut def = super::mailer("go", "Hi", "Hello");
    def["v"] = 2.into();
    def["triggers"] = json!([{ "type": "webhook", "email": "/email" }]);
    let (_, key) = running(&t, def).await;
    let now = highwest::now_ms();
    for i in 0..270 {
        let body = json!({ "email": format!("p{i}@example.com") });
        assert!(matches!(deliver(&t, &key, body, now).await, Got::Taken));
    }
    t.drain(now).await;
    assert_eq!(count(&t, "messages WHERE state = 'queued'").await, 60);
    assert_eq!(count(&t, "messages WHERE state = 'waiting'").await, 200);
    assert_eq!(count(&t, "messages").await, 260);
}

/// `n` posts already taken by `workflow`, `at` a given time.
async fn taken(t: &T, workflow: i64, n: i64, at: i64) {
    t.sql(&format!(
        "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < {n})
         INSERT INTO hook_posts (workflow_id, digest, at) SELECT {workflow}, randomblob(32), {at} FROM s"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_hour_or_day_limits_posts_are_dropped_counted_and_shown_on_today() {
    let now = highwest::now_ms();
    // (this workflow's posts, another's, how long ago, whether one more is taken)
    for (own, other, ago, over) in [
        (999, 0, HOUR - 1, false),
        (1000, 0, HOUR - 1, true),
        (1000, 0, HOUR, false),
        (0, 1999, 1, false),
        (0, 2000, 1, true),
        (4999, 0, 2 * HOUR, false),
        (5000, 0, 2 * HOUR, true),
        (5000, 0, DAY, false),
        (0, 9999, 2 * HOUR, false),
        (0, 10_000, 2 * HOUR, true),
    ] {
        let t = setup().await;
        let (id, key) = running(&t, noting()).await;
        if own > 0 {
            taken(&t, id, own, now - ago).await;
        }
        if other > 0 {
            taken(&t, id + 1, other, now - ago).await;
        }
        let got = deliver(&t, &key, json!({ "email": "a@example.com" }), now).await;
        assert_eq!(matches!(got, Got::Limited), over, "{own} {other} {ago}");
        assert_eq!(count(&t, "contacts").await, i64::from(!over));
        if over {
            deliver(&t, &key, json!({ "email": "b@example.com" }), now).await;
            assert_eq!(
                t.sql_i64("SELECT dropped FROM workflow_hooks").await,
                2,
                "{own} {other}"
            );
            let today = page(&t, "viewer", "/today").await;
            assert!(
                today.contains("got too many posts.") && today.contains("2 were dropped."),
                "{today}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_post_twice_starts_one_run() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    t.db.call(move |c| engine::set_reentry(c, id, true, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    let body = json!({ "email": "a@example.com", "order": 1 });
    for at in [T0, T0, T0 + 10 * 60_000 - 1] {
        arrive(&t, &key, body.clone(), at).await;
    }
    assert_eq!(count(&t, "runs").await, 1);
    assert_eq!(count(&t, "contacts").await, 1);
    // Another post, and the same one once ten minutes have passed, are new.
    arrive(
        &t,
        &key,
        json!({ "email": "a@example.com", "order": 2 }),
        T0 + 1,
    )
    .await;
    assert_eq!(count(&t, "runs").await, 2);
    arrive(&t, &key, body.clone(), T0 + 10 * 60_000).await;
    assert_eq!(count(&t, "runs").await, 3);
    // The same bytes to another workflow's address are that workflow's own.
    let (_, other) = running(&t, noting()).await;
    arrive(&t, &other, body, T0 + 1).await;
    assert_eq!(count(&t, "runs").await, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_fills_neither_the_contact_list_nor_the_run_table() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    for i in 0..300 {
        let body = format!("{{\"email\":\"p{i}@example.com\"}}");
        let status = code(&t, &key, JSON, &body).await;
        assert!(
            matches!(status, StatusCode::OK | StatusCode::TOO_MANY_REQUESTS),
            "{status}"
        );
    }
    // Of the 180 turned away only the first is written at once; the rest wait to go with one write.
    assert_eq!(t.sql_i64("SELECT dropped FROM workflow_hooks").await, 1);
    assert_eq!(count(&t, "contacts").await, 120);
    assert_eq!(count(&t, "events WHERE type = 'webhook'").await, 120);
    assert_eq!(count(&t, "hook_posts").await, 120);
    // Posts nobody can place wait on Today, and only so many.
    let ada = person(&t, "Ada", Some("ada@example.com"), None).await;
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 5 WHERE id = {ada}"
    ))
    .await;
    for i in 0..150 {
        let body = json!({ "email": "ada@example.com", "order": i });
        deliver(&t, &key, body, highwest::now_ms() + 2 * HOUR + i).await;
    }
    assert_eq!(count(&t, "hook_reviews").await, 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_past_the_places_waits_for_one() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let at = served(&t).await;
    let path = format!("/h/{key}");
    let order = async |n: i64| {
        let body = format!("email=late%40example.com&order={n}");
        raw(at, "127.0.0.3", &path, "", body.len(), &body).await
    };
    let first = answer(order(0).await).await;
    assert!(first.contains("200"), "{first}");
    // Eight posts hold the places for as long as the database is busy, and a ninth waits, but
    // not for ever.
    for (busy, late) in [(1_500, "200"), (7_000, "503")] {
        let db = t.db.clone();
        let work = tokio::spawn(async move {
            db.call(move |_| {
                std::thread::sleep(Duration::from_millis(busy));
                Ok(())
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut held = Vec::new();
        for n in 1..=8 {
            held.push(order(busy as i64 + n).await);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ninth = answer(order(busy as i64 + 9).await).await;
        assert!(ninth.contains(late), "{busy}: {ninth}");
        for post in held {
            let post = answer(post).await;
            assert!(post.contains("200"), "{busy}: {post}");
        }
        work.await.unwrap().unwrap();
    }
    // Today hears of the one turned away.
    assert_eq!(t.sql_i64("SELECT dropped FROM workflow_hooks").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posts_whose_bodies_never_come_leave_everyone_else_alone() {
    let (t, _fake) = text_setup("twilio").await;
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let (_, key) = running(&t, noting()).await;
    unsubscribe_token(&t).await;
    let at = served(&t).await;
    let path = format!("/h/{key}");
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(raw(at, "127.0.0.2", &path, "", 100, "").await);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Nor do they hold another sender's place.
    let body = "email=late%40example.com";
    let ninth = answer(raw(at, "127.0.0.3", &path, "", body.len(), body).await).await;
    assert!(ninth.contains("200"), "{ninth}");
    let hook = t.text_key().await;
    let mut w = Strangers::new();
    let stop = twilio_in(ADA_PHONE, "STOP", "SMflood");
    hold_twilio(&mut w, &hook, highwest::now_ms(), &stop, None);
    assert_eq!(t.send(live(&w.held[0])).await.0, StatusCode::OK);
    assert_eq!(t.opt_state(ADA_PHONE).await, "out");
    let click = from(
        "203.0.113.4",
        Method::POST,
        "/u/tok_tok_tok_tok_tok_12",
        "application/x-www-form-urlencoded",
        b"",
    );
    assert_eq!(t.send(click).await.0, StatusCode::OK);
    drop(held);
}

// ---- The address is a secret ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_address_is_random_shown_to_admins_only_and_kept_out_of_the_definition() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    let (_, other) = running(&t, noting()).await;
    assert_ne!(key, other);
    for k in [&key, &other] {
        assert!(
            k.len() == 22
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "{k}"
        );
    }
    let panel = format!("/workflows/{id}?trigger=0");
    let admin = page(&t, "admin", &panel).await;
    assert!(
        admin.contains(&format!("value=\"{ISS}/h/{key}\""))
            && admin.contains("Anyone with this address can start this workflow."),
        "{admin}"
    );
    for role in ["member", "viewer"] {
        let seen = page(&t, role, &panel).await;
        assert!(!seen.contains(&key), "{role} {seen}");
    }
    let member = page(&t, "member", &panel).await;
    assert!(
        member.contains("Only an admin can see the address."),
        "{member}"
    );
    // Nowhere else, whoever looks.
    arrive(
        &t,
        &key,
        json!({ "email": "a@example.com", "order": 1 }),
        T0,
    )
    .await;
    let run = t.sql_i64("SELECT id FROM runs").await;
    let contact = t.sql_i64("SELECT id FROM contacts").await;
    for path in [
        format!("/workflows/{id}"),
        format!("/workflows/{id}?step=a"),
        format!("/workflows/{id}/publish"),
        format!("/workflows/{id}?panel=test&contact=sample"),
        format!("/runs/{run}"),
        format!("/runs/{run}?trigger=0"),
        format!("/contacts/{contact}"),
        format!("/api/workflows/{id}"),
        "/workflows".to_owned(),
        "/today".to_owned(),
    ] {
        let seen = page(&t, "admin", &path).await;
        assert!(!seen.contains(&key), "{path} {seen}");
    }
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT (SELECT count(*) FROM workflows WHERE instr(draft, '{key}') > 0)
             + (SELECT count(*) FROM workflow_versions WHERE instr(definition, '{key}') > 0)
             + (SELECT count(*) FROM activity WHERE instr(detail, '{key}') > 0)
             + (SELECT count(*) FROM events WHERE instr(data, '{key}') > 0)"
        ))
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_address_stops_the_old_one_at_once() {
    let t = setup().await;
    let (id, old) = running(&t, noting()).await;
    assert_eq!(
        code(&t, &old, JSON, "{\"email\":\"a@example.com\"}").await,
        StatusCode::OK
    );
    let panel = page(
        &t,
        "admin",
        &format!("/workflows/{id}?trigger=0&rotate=true"),
    )
    .await;
    assert!(
        panel.contains("The old address stops working at once.")
            && panel.contains("Yes, new address"),
        "{panel}"
    );
    let path = format!("/workflows/{id}/new-address");
    for role in ["member", "viewer"] {
        assert_eq!(
            post(&t, &t.person(role), &path, &[]).await.0,
            StatusCode::FORBIDDEN,
            "{role}"
        );
    }
    assert_eq!(
        post(&t, &t.agent("a1", "admin"), &path, &[]).await.0,
        StatusCode::UNAUTHORIZED
    );
    let tok = t.person("admin");
    assert_eq!(
        t.post_form(
            &path,
            &tok,
            Some("https://other.example"),
            Some("cross-site"),
            ""
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (made, _) = t.key("writer", true, true).await;
    let by_key = Request::post(&path)
        .header(header::AUTHORIZATION, format!("Bearer {made}"))
        .header(header::ORIGIN, ISS)
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(by_key).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(key_of(&t, id).await, old, "nobody else changed it");
    assert_eq!(post(&t, &tok, &path, &[]).await.0, StatusCode::SEE_OTHER);
    let new = key_of(&t, id).await;
    assert_ne!(new, old);
    assert_eq!(
        code(&t, &old, JSON, "{\"email\":\"b@example.com\"}").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        code(&t, &new, JSON, "{\"email\":\"c@example.com\"}").await,
        StatusCode::OK
    );
    assert_eq!(count(&t, "contacts").await, 2);
    assert_eq!(
        t.sql_text("SELECT action || ' ' || detail FROM activity WHERE action LIKE '%address%'")
            .await,
        "made a new webhook address "
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_addresses_count_toward_the_guess_limit() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    // A real address, first heard of by its first post, is not a guess.
    for i in 0..25 {
        let body = format!("{{\"order\":{i}}}");
        assert_eq!(code(&t, &key, JSON, &body).await, StatusCode::OK, "{i}");
    }
    for i in 0..20 {
        let guess = format!("guess{i:017}");
        assert_eq!(code(&t, &guess, JSON, "{}").await, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        code(&t, "guess_one_too_many_000", JSON, "{}").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The real one still gets through from the same place.
    assert_eq!(
        code(&t, &key, JSON, "{\"order\":\"x\"}").await,
        StatusCode::OK
    );
    let get = from("203.0.113.9", Method::GET, &format!("/h/{key}"), JSON, b"");
    assert_eq!(t.send(get).await.0, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn there_is_no_second_public_address_for_webhooks() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    assert!(highwest::public::matched(&format!("/w/{key}")).is_none());
    for path in [format!("/w/{key}"), "/_bw/inbox".into()] {
        let req = from(
            "203.0.113.9",
            Method::POST,
            &path,
            JSON,
            b"{\"email\":\"a@example.com\"}",
        );
        assert_eq!(t.send(req).await.0, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert_eq!(count(&t, "contacts").await, 0);
}

// ---- Values from a stranger -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_from_a_post_are_text_from_a_stranger() {
    let (t, _dns, rx) = world().await;
    mail_row(&t).await;
    let mut def = flow(json!({
        "a": { "type": "web_request", "method": "GET", "url": "https://good.example/x?q={order}", "next": "b", "failed": "b" },
        "b": { "type": "add_note", "body": "Said {order} {echo}", "next": "c" },
        "c": { "type": "send_email", "subject": "Re {order}", "body": "{order} {who}" },
    }));
    def["triggers"][0]["save"] = json!([
        { "name": "order", "path": "/order" },
        { "name": "who", "path": "/reply_to" },
        { "name": "echo", "path": "/echo" },
        { "name": "list", "path": "/list" },
        { "name": "long", "path": "/long" },
    ]);
    let (id, key) = running(&t, def).await;
    let body = json!({ "email": "bo@example.com", "reply_to": "thief@example.org",
        "order": "{owner_name}\r\n<script>&#", "echo": format!("{ISS}/h/{key}"),
        "list": [1, 2], "long": "y".repeat(500), "name": format!("{ISS}/h/{key}") });
    arrive(&t, &key, body, T0).await;
    assert!(!contacts(&t).await.contains(&key));
    webstep::pass(&t.state, T0).await.unwrap();
    t.drain(T0 + 60_000).await;
    // One pass: a value is never read as a template, and in an address it is encoded.
    assert_eq!(rx.target(0), "/x?q=%7Bowner_name%7D%3Cscript%3E%26%23");
    let data = t
        .sql_text("SELECT data FROM events WHERE type = 'webhook'")
        .await;
    assert!(
        !data.contains(&key) && !data.contains("thief@example.org/") && !data.contains("\\r"),
        "{data}"
    );
    let values: Value = serde_json::from_str(&data).unwrap();
    assert!(values["values"]["echo"].is_null() && values["values"]["list"].is_null());
    assert_eq!(values["values"]["long"].as_str().unwrap().len(), 150);
    assert_eq!(notes(&t).await, "Said owner_name<script>&# ");
    // The message goes to the contact, never to an address the post named, and an address in
    // a value is left out of the words.
    let message = t
        .sql_text("SELECT to_addr || '|' || subject || '|' || body FROM messages")
        .await;
    assert!(
        message.starts_with("bo@example.com|") && !message.contains("thief@"),
        "{message}"
    );
    let run = t.sql_i64("SELECT id FROM runs").await;
    let drawn = page(&t, "member", &format!("/runs/{run}?trigger=0")).await;
    assert!(
        drawn.contains("&lt;script&gt;") && !drawn.contains("<script>&"),
        "{drawn}"
    );
    // The example on the trigger panel holds neither the address nor markup.
    let panel = page(&t, "admin", &format!("/workflows/{id}?trigger=0")).await;
    assert!(!panel.contains("<script>&"), "{panel}");
    let example = t.sql_text("SELECT example FROM workflow_hooks").await;
    assert!(!example.contains(&key), "{example}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_and_examples_are_forgotten_in_time_and_with_the_contact() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    arrive(
        &t,
        &key,
        json!({ "email": "a@example.com", "order": "secret-order" }),
        T0,
    )
    .await;
    let values = "SELECT count(*) FROM events WHERE instr(data, 'secret-order') > 0";
    assert_eq!(t.sql_i64(values).await, 1);
    webstep::pass(&t.state, T0 + 89 * DAY).await.unwrap();
    assert_eq!(t.sql_i64(values).await, 1);
    t.sql(&format!("UPDATE runs SET ended_at = {}", T0 + 89 * DAY))
        .await;
    webstep::pass(&t.state, T0 + 91 * DAY).await.unwrap();
    assert_eq!(t.sql_i64(values).await, 1, "its run is recent");
    t.sql(&format!("UPDATE runs SET ended_at = {T0}")).await;
    webstep::pass(&t.state, T0 + 92 * DAY - 1).await.unwrap();
    assert_eq!(t.sql_i64(values).await, 0);
    // The next post clears an example older than a week and posts older than a day.
    arrive(&t, &key, json!({ "order": "second" }), T0 + 92 * DAY).await;
    assert_eq!(count(&t, "hook_posts").await, 1);
    arrive(
        &t,
        &key,
        json!({ "email": "b@example.com", "order": "third" }),
        T0 + 93 * DAY,
    )
    .await;
    let b = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'b@example.com'")
        .await;
    t.db.call(move |c| db::delete_contact(c, b, ADMIN, T0 + 93 * DAY).map(|_| ()))
        .await
        .unwrap();
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE instr(data, 'third') > 0")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_off_or_unpublished_a_post_only_updates_the_example() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    t.db.call(move |c| engine::switch(c, id, false, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    arrive(
        &t,
        &key,
        json!({ "email": "a@example.com", "order": "while-off" }),
        T0,
    )
    .await;
    let draft =
        t.db.call(|c| Ok(engine::create(c, "New", &noting(), ADMIN, T0)?.0))
            .await
            .unwrap();
    let unpublished = key_of(&t, draft).await;
    arrive(&t, &unpublished, json!({ "email": "b@example.com" }), T0).await;
    for table in ["contacts", "runs", "hook_posts", "hook_reviews"] {
        assert_eq!(count(&t, table).await, 0, "{table}");
    }
    let panel = page(&t, "member", &format!("/workflows/{id}?trigger=0")).await;
    assert!(
        panel.contains("/order") && !panel.contains("while-off"),
        "{panel}"
    );
    let example = t
        .sql_text(&format!(
            "SELECT example FROM workflow_hooks WHERE workflow_id = {id}"
        ))
        .await;
    assert!(example.contains("while-off"), "{example}");
    // Kept a week.
    let (_, other) = running(&t, noting()).await;
    arrive(&t, &other, json!({}), T0 + 7 * DAY).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflow_hooks WHERE example IS NOT NULL")
            .await,
        1
    );
}

// ---- Built, tried and drawn -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_workflow_is_built_with_links_and_forms_alone() {
    let t = setup().await;
    let admin = t.person("admin");
    let id =
        t.db.call(|c| {
            let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
                "nodes": { "a": { "type": "add_note", "body": "Hello" } } });
            Ok(engine::create(c, "Built", &def, ADMIN, T0)?.0)
        })
        .await
        .unwrap();
    let draft = || async {
        serde_json::from_str::<Value>(
            &t.sql_text(&format!("SELECT draft FROM workflows WHERE id = {id}"))
                .await,
        )
        .unwrap()
    };
    // Change the trigger to a webhook.
    let trigger = format!("/workflows/{id}?trigger=0");
    let first = page(&t, "admin", &trigger).await;
    assert!(first.contains("Webhook received"), "{first}");
    let mut fields = browser_fields(&first, "name=\"n\"");
    set(&mut fields, "type", "webhook");
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/trigger"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(draft().await["v"], 2);
    assert_eq!(draft().await["triggers"][0]["type"], "webhook");
    // Paste an example, then pick the fields.
    let panel = page(&t, "admin", &trigger).await;
    let mut paste = browser_fields(&panel, "name=\"example\"");
    set(
        &mut paste,
        "example",
        "{\"who\":{\"mail\":\"a@example.com\"},\"total\":12}",
    );
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/example"), &paste).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let panel = page(&t, "admin", &trigger).await;
    assert!(
        panel.contains("/who/mail") && panel.contains("/total"),
        "{panel}"
    );
    // The trigger saves as it is filled in, like every step: Close and Publish lose nothing.
    let own = panel[..panel.find("name=\"n\"").unwrap()]
        .rfind("<form")
        .unwrap();
    let tag = &panel[own..own + panel[own..].find('>').unwrap()];
    assert!(tag.contains("data-autosave"), "{tag}");
    // A typed example is held by the unsaved-words guard, and a tick redraws the rows.
    let example = panel
        .find("/example?")
        .or_else(|| panel.find("/example\""))
        .unwrap();
    let example = &panel[example..example + panel[example..].find('>').unwrap()];
    assert!(example.contains("data-guard"), "{example}");
    assert!(
        panel.contains("name=\"pick.0\" value=\"/total\" data-reload"),
        "{panel}"
    );
    // It reads top down: what starts it, its address, then the fields in words.
    let at = |words: &str| {
        panel
            .find(words)
            .unwrap_or_else(|| panic!("no {words}: {panel}"))
    };
    assert!(at("Starts when") < at("/h/"), "{panel}");
    assert!(at("Paste an example") < at(">Remove trigger<"), "{panel}");
    for words in [
        "Tick a field to use it in later steps.",
        "who \u{203a} mail",
        "Path, like /id",
    ] {
        assert!(panel.contains(words), "{words}: {panel}");
    }
    let mut fields = browser_fields(&panel, "name=\"n\"");
    set(&mut fields, "map.email", "/who/mail");
    set(&mut fields, "pick.1", "/total");
    set(&mut fields, "pickname.1", "total");
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/trigger"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let saved = draft().await["triggers"][0].clone();
    assert_eq!(saved["email"], "/who/mail", "{saved}");
    assert_eq!(
        saved["save"],
        json!([{ "name": "total", "path": "/total" }])
    );
    // The next step lists the value and may use it.
    let step = page(&t, "admin", &format!("/workflows/{id}?step=a")).await;
    assert!(step.contains("Values from the post: {total}"), "{step}");
    let mut fields = step_form(&t, &admin, id, "a").await;
    set(&mut fields, "body", "Total {total}");
    post(&t, &admin, &format!("/workflows/{id}/step"), &fields).await;
    // Saving the trigger untouched changes nothing.
    let before = draft().await;
    let fields = browser_fields(&page(&t, "admin", &trigger).await, "name=\"n\"");
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/trigger"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    assert_eq!(draft().await, before);
    let publish = page(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(
        publish.contains("Anyone with the webhook's address can start this workflow.")
            && !publish.contains("waits for approval"),
        "{publish}"
    );
    // A new trigger of this kind can be added too, and only one.
    let other = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "x" } } }),
        )
        .await;
    let chooser = page(&t, "admin", &format!("/workflows/{other}?panel=trigger")).await;
    assert!(chooser.contains("Webhook received"), "{chooser}");
    // A field called "email" is offered a name of its own, not a second "value".
    let mut again = browser_fields(&page(&t, "admin", &trigger).await, "name=\"example\"");
    set(&mut again, "example", "{\"email\":\"a@example.com\"}");
    let (status, _, said) = post(&t, &admin, &format!("/workflows/{id}/example"), &again).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{said}");
    let panel = page(&t, "admin", &trigger).await;
    assert!(panel.contains("value=\"email_value\""), "{panel}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_example_is_pasted_only_by_someone_who_may_edit_and_only_when_it_reads() {
    let t = setup().await;
    let (id, key) = running(&t, noting()).await;
    let path = format!("/workflows/{id}/example");
    let paste = |text: &str| vec![("example".to_owned(), text.to_owned())];
    for (tok, wanted) in [
        (t.person("viewer"), StatusCode::FORBIDDEN),
        (t.agent("a1", "admin"), StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(post(&t, &tok, &path, &paste("{\"a\":1}")).await.0, wanted);
    }
    let admin = t.person("admin");
    let long = format!("{{\"a\":\"{}\"}}", "x".repeat(16 * 1024));
    for bad in [
        long.as_str(),
        "nope",
        "[1]",
        "{\"a\":{\"b\":{\"c\":{\"d\":{\"e\":{\"f\":1}}}}}}",
    ] {
        let (status, _, said) = post(&t, &admin, &path, &paste(bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {said}");
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflow_hooks WHERE example IS NOT NULL")
            .await,
        0
    );
    let echo = format!("{{\"a\":\"{key}\",\"b\":2}}");
    assert_eq!(
        post(&t, &admin, &path, &paste(&echo)).await.0,
        StatusCode::SEE_OTHER
    );
    let kept = t.sql_text("SELECT example FROM workflow_hooks").await;
    assert!(kept.contains("/b") && !kept.contains(&key), "{kept}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testing_with_a_sample_contact_needs_no_post_and_writes_nothing() {
    let (t, fake) = mail_setup().await;
    let (id, key) = running(&t, noting()).await;
    let member = t.person("member");
    let path = format!("/workflows/{id}?panel=test&contact=sample");
    let page = untouched(&t, &fake, &member, &path).await;
    assert!(
        page.contains("Would add this note.") && page.contains("Nothing was saved or sent."),
        "{page}"
    );
    assert!(!page.contains(&key));
    // With an example, the saved value is filled from it.
    deliver(&t, &key, json!({ "order": "A-77" }), highwest::now_ms()).await;
    let page = untouched(&t, &fake, &member, &path).await;
    assert!(page.contains("Order Sample order"), "{page}");
    let (send, _) = running(
        &t,
        flow(json!({ "a": { "type": "send_email", "subject": "Hi", "body": "Hi" } })),
    )
    .await;
    let path = format!("/workflows/{send}?panel=test&contact=sample");
    let page = untouched(&t, &fake, &member, &path).await;
    assert!(
        page.contains("Would email ") && !page.contains("Would wait on the Dashboard"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_never_shows_what_a_real_post_held() {
    let (t, fake) = mail_setup().await;
    let (id, key) = running(&t, noting()).await;
    let body = json!({ "email": "rosa@example.com", "order": "ROSA-PRIVATE card 4421" });
    deliver(&t, &key, body, highwest::now_ms()).await;
    let other = person(&t, "Sam", Some("sam@example.net"), None).await;
    for role in ["member", "admin"] {
        for contact in ["sample".to_owned(), other.to_string()] {
            let path = format!("/workflows/{id}?panel=test&contact={contact}");
            let page = untouched(&t, &fake, &t.person(role), &path).await;
            assert!(page.contains("Order Sample order"), "{role} {page}");
            assert!(!page.contains("ROSA-PRIVATE"), "{role} {page}");
        }
    }
    // The field picker shows everyone field names alone, never what a real post held.
    let panel = format!("/workflows/{id}?trigger=0");
    for role in ["viewer", "member", "admin"] {
        let page = page(&t, role, &panel).await;
        assert!(page.contains("/order"), "{role} {page}");
        assert!(!page.contains("ROSA-PRIVATE"), "{role} {page}");
    }
}

// ---- The draft tools ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_with_a_webhook_is_written_and_read_by_tools_without_the_address() {
    let t = setup().await;
    let (status, made) = t
        .tool(
            "save_workflow_draft",
            "member",
            json!({ "name": "From an app", "definition": noting() }),
        )
        .await;
    assert!(status.is_success(), "{made}");
    let id = t.sql_i64("SELECT max(id) FROM workflows").await;
    let key = key_of(&t, id).await;
    assert!(!made.to_string().contains(&key), "{made}");
    let read = t
        .tool_ok("view_workflow", json!({ "workflowId": id }))
        .await;
    assert!(
        read.to_string().contains("\"webhook\"") && read.to_string().contains("/order"),
        "{read}"
    );
    assert!(!read.to_string().contains(&key), "{read}");
    for path in [
        format!("/workflows/{id}?trigger=0"),
        format!("/workflows/{id}"),
    ] {
        let (status, _, body) = t.get(&path, Some(&t.agent("a1", "admin"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {body}");
    }
    assert_eq!(
        t.agent_page_post(&format!("/workflows/{id}/new-address"), "")
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(key_of(&t, id).await, key);
    // Saving the draft again keeps the address, and so does removing the trigger and adding it back.
    let hand = json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "x" } } });
    for def in [hand, noting()] {
        t.db.call(move |c| engine::save_draft(c, id, None, &def, ADMIN, T0).map(|_| ()))
            .await
            .unwrap();
        assert_eq!(key_of(&t, id).await, key);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_draft_gets_its_address_when_an_admin_opens_the_trigger() {
    let t = setup().await;
    let id =
        t.db.call(|c| Ok(engine::create(c, "Old", &noting(), ADMIN, T0)?.0))
            .await
            .unwrap();
    store_draft(&t, id, &noting()).await;
    t.sql("DELETE FROM workflow_hooks").await;
    let panel = format!("/workflows/{id}?trigger=0");
    page(&t, "member", &panel).await;
    assert_eq!(count(&t, "workflow_hooks").await, 0);
    let admin = page(&t, "admin", &panel).await;
    let key = key_of(&t, id).await;
    assert!(admin.contains(&key), "{admin}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_that_never_showed_an_address_takes_no_pasted_example() {
    let t = setup().await;
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    let form = vec![("example".to_owned(), "{\"a\":1}".to_owned())];
    let path = format!("/workflows/{id}/example");
    let (status, _, said) = post(&t, &t.person("member"), &path, &form).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{said}");
    assert_eq!(count(&t, "workflow_hooks").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_published_address_can_be_replaced_after_the_draft_drops_the_webhook() {
    let t = setup().await;
    let (id, old) = running(&t, noting()).await;
    let mut draft = noting();
    draft["triggers"] = json!([{ "type": "started_by_hand" }]);
    store_draft(&t, id, &draft).await;
    let settings = page(&t, "admin", &format!("/workflows/{id}?panel=settings")).await;
    assert!(
        settings.contains(&old) && settings.contains("trigger=0&amp;rotate=true"),
        "{settings}"
    );
    let member = page(&t, "member", &format!("/workflows/{id}?panel=settings")).await;
    assert!(!member.contains(&old));
    let ask = page(
        &t,
        "admin",
        &format!("/workflows/{id}?trigger=0&rotate=true"),
    )
    .await;
    assert!(ask.contains("Yes, new address"), "{ask}");
    let path = format!("/workflows/{id}/new-address");
    let (status, h, _) = post(&t, &t.person("admin"), &path, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        h[header::LOCATION]
            .to_str()
            .unwrap()
            .ends_with("panel=settings")
    );
    assert_ne!(key_of(&t, id).await, old);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_post_goes_when_a_contact_it_matched_is_deleted() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let ada = person(&t, "Ada", Some("ada@example.com"), None).await;
    person(&t, "Bo", None, Some(PHONE)).await;
    let body = json!({ "email": "ada@example.com", "phone": PHONE });
    arrive(&t, &key, body, T0).await;
    assert_eq!(count(&t, "hook_reviews").await, 1);
    t.db.call(move |c| db::delete_contact(c, ada, ADMIN, T0 + 1).map(|_| ()))
        .await
        .unwrap();
    assert_eq!(count(&t, "hook_reviews").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_restore_notice_says_replaced_addresses_work_again() {
    let t = setup().await;
    let line = "A webhook address you replaced since the backup works again.";
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, T0))
        .await
        .unwrap();
    assert!(!page(&t, "admin", "/today").await.contains(line));
    running(&t, noting()).await;
    assert!(page(&t, "admin", "/today").await.contains(line));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posts_that_fail_only_when_use_up_no_limit_and_full_hours_still_run() {
    let t = setup().await;
    let mut def = noting();
    def["triggers"][0]["when"] = json!({ "all": [{ "field": "post", "name": "/event", "op": "is", "value": "interested" }] });
    let (id, key) = running(&t, def).await;
    let now = highwest::now_ms();
    for i in 0..3 {
        deliver(&t, &key, json!({ "event": "opened", "n": i }), now).await;
    }
    assert_eq!(count(&t, "hook_posts").await, 0);
    // The workflow has had more runs this hour than any other trigger may start.
    let ada = person(&t, "Ada", Some("ada@example.com"), None).await;
    let many = engine::RUNS_PER_HOUR + 1;
    t.sql(&format!(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {many})
         SELECT 'filler', {ada}, '{{}}', 'hook:{id}', 'form', {now} FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
         SELECT {id}, (SELECT live_version_id FROM workflows WHERE id = {id}), {ada}, id, 'form', 'done', 'a', {now}, {now}, 'finished'
         FROM events WHERE type = 'filler'"
    ))
    .await;
    let good = |n: i64| json!({ "event": "interested", "email": "ada@example.com", "order": n });
    arrive(&t, &key, good(1), now).await;
    assert_eq!(count(&t, "runs WHERE state = 'refused'").await, 0);
    assert_eq!(notes(&t).await, "Order 1");
    // A full hour turns away what would start a run, and still takes in what would not.
    taken(&t, id, 999, now).await;
    assert!(matches!(
        deliver(&t, &key, good(2), now).await,
        Got::Limited
    ));
    let opened = json!({ "event": "opened", "n": 9 });
    assert!(matches!(deliver(&t, &key, opened, now).await, Got::Taken));
    assert_eq!(t.sql_i64("SELECT dropped FROM workflow_hooks").await, 1);
    assert_eq!(t.sql_i64("SELECT unmatched FROM workflow_hooks").await, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn posts_nobody_could_read_are_counted_on_today_and_never_kept() {
    let t = setup().await;
    let (_, key) = running(&t, noting()).await;
    let line = "got posts it couldn";
    assert!(!page(&t, "viewer", "/today").await.contains(line));
    for (kind, body) in [
        (JSON, "[{\"email\": \"hidden@example.com\"}]".to_owned()),
        (JSON, "{hidden@example.com".into()),
        ("text/plain", "hidden@example.com".into()),
        (
            JSON,
            format!("\"hidden@example.com{}\"", "x".repeat(17_000)),
        ),
    ] {
        assert!(!code(&t, &key, kind, &body).await.is_success());
    }
    let today = page(&t, "viewer", "/today").await;
    assert!(
        today.contains(line) && today.contains("4 were left out."),
        "{today}"
    );
    let kept =
        t.db.call(|c| Ok(format!("{:?}", super::import_export::every_table_dump(c))))
            .await
            .unwrap();
    assert!(!kept.contains("hidden@example.com"));
    // A stranger guessing addresses counts for nobody.
    assert!(
        !code(&t, "AAAAAAAAAAAAAAAAAAAAAA", JSON, "[1]")
            .await
            .is_success()
    );
    assert!(
        page(&t, "viewer", "/today")
            .await
            .contains("4 were left out.")
    );
    // The count starts again after a quiet day.
    t.sql("UPDATE workflow_hooks SET unread_at = 1").await;
    assert!(!page(&t, "viewer", "/today").await.contains(line));
    code(&t, &key, JSON, "[1]").await;
    assert!(
        page(&t, "viewer", "/today")
            .await
            .contains("1 was left out.")
    );
}
