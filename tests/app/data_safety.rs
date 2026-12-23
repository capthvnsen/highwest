//! What a person's data must live through: an upgrade that is cut short, a spreadsheet as it
//! really comes, and an agent that sends a thing twice or slightly wrong.

use super::api::NOT_TAKEN;
use super::import_export::{every_table_dump, hidden_import, import_csv, previewed};
use super::tools::world;
use super::*;

// ---- Upgrading ---------------------------------------------------------------------------------

/// How many migrations the first published version had. Published ones never change place.
const FIRST_PUBLISHED: usize = 40;

/// A database the first published version left: its newest contact deleted, their history kept.
fn first_published() -> (PathBuf, rusqlite::Connection) {
    let path = tmpdir().join("highwest.db");
    std::fs::write(&path, include_bytes!("../fixtures/h10-highwest.db")).unwrap();
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..FIRST_PUBLISHED]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (id, first_name, source, created_at, updated_at) VALUES (900, 'Gone', 'manual', 1, 1);
         INSERT INTO activity (actor, action, object, detail, at)
           VALUES ('person:a@example.com', 'deleted', 'contact:900', 'Gone', 1);
         DELETE FROM contacts WHERE id = 900;",
    )
    .unwrap();
    (path, c)
}

#[test]
fn an_upgrade_never_gives_a_new_contact_a_deleted_ones_number() {
    let (path, mut c) = first_published();
    let before = every_table_dump(&c);
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let after = every_table_dump(&c);
    for table in [
        "contacts",
        "contact_tags",
        "opt_outs",
        "notes",
        "activity",
        "events",
        "deals",
    ] {
        assert!(!before[table].is_empty(), "{table}");
        assert_eq!(before[table], after[table], "{table}");
    }
    c.execute(
        "INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('New', 'manual', 2, 2)",
        [],
    )
    .unwrap();
    assert_eq!(c.last_insert_rowid(), 901);
}

#[test]
fn an_upgrade_that_runs_out_of_disk_loses_nothing_and_finishes_later() {
    let (path, mut c) = first_published();
    let before = every_table_dump(&c);
    let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
    let mut stopped = std::collections::BTreeSet::new();
    // A little more room each time, so it stops at one step after another.
    for room in (0..).step_by(3) {
        c.query_row(
            &format!("PRAGMA max_page_count = {}", pages + room),
            [],
            |_| Ok(()),
        )
        .unwrap();
        let done = db::migrate(&mut c, &path, db::MIGRATIONS).is_ok();
        let at: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let now = every_table_dump(&c);
        for table in [
            "contact_tags",
            "opt_outs",
            "notes",
            "activity",
            "events",
            "deals",
        ] {
            assert_eq!(before[table], now[table], "{table} at {at}");
        }
        assert_eq!(before["contacts"].len(), now["contacts"].len(), "{at}");
        assert!(
            !now.contains_key("contacts_new"),
            "half a rebuild left at {at}"
        );
        let sound: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sound, "ok", "{at}");
        if done {
            assert_eq!(at as usize, db::MIGRATIONS.len());
            break;
        }
        stopped.insert(at);
    }
    assert!(stopped.len() > 2, "{stopped:?}");
}

// ---- Spreadsheets as they come -----------------------------------------------------------------

/// The preview page for a file sent byte for byte.
async fn preview_of(t: &T, bytes: &[u8]) -> String {
    let (status, _, page) = t
        .post_csv(
            "/settings/import-export/preview",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            bytes,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page
}

const PEOPLE: &str = "SELECT coalesce(group_concat(first_name || '|' || coalesce(email, '') || '|' || company, ' '), '')
     FROM (SELECT * FROM contacts ORDER BY id)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spreadsheets_other_ways_to_save_a_csv_are_read() {
    let commas = "First name,Email,Company\nJosé,jose@example.com,\"Lane, Sons\"\n";
    let semicolons = "First name;Email;Company\r\nJosé;jose@example.com;Lane, Sons\r\n";
    let tabs = "First name\tEmail\tCompany\r\nJosé\tjose@example.com\tLane, Sons\r\n";
    let utf16 = |text: &str, mark: [u8; 2], unit: fn(u16) -> [u8; 2]| {
        let mut out = mark.to_vec();
        out.extend(text.encode_utf16().flat_map(unit));
        out
    };
    for (name, bytes) in [
        ("commas", commas.as_bytes().to_vec()),
        ("no last line break", commas.trim_end().into()),
        ("old line breaks", commas.replace('\n', "\r").into()),
        ("semicolons", semicolons.into()),
        ("tabs", tabs.into()),
        ("sep", format!("sep=;\r\n{semicolons}").into()),
        ("sep tab", format!("sep=\t\r\n{tabs}").into()),
        ("byte mark", format!("\u{feff}{semicolons}").into()),
        ("UTF-16", utf16(tabs, [0xff, 0xfe], u16::to_le_bytes)),
        ("UTF-16 BE", utf16(tabs, [0xfe, 0xff], u16::to_be_bytes)),
    ] {
        let t = setup().await;
        let id = hidden_import(&preview_of(&t, &bytes).await);
        let (status, page) = t
            .sends(
                "/settings/import-export/import",
                "admin",
                &[("import", id.as_str()), ("matches", "skip")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{name}: {page}");
        assert_eq!(
            t.sql_text(PEOPLE).await,
            "José|jose@example.com|Lane, Sons",
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_is_named_by_its_place_in_the_file() {
    let t = setup().await;
    let page = previewed(&t, "Name,Email\nAda,ada@example.com\nBo,not-an-email\n").await;
    assert!(page.contains("<td class=\"num\">3</td>"), "{page}");
    let page = previewed(
        &t,
        "sep=,\nName,Email\nAda,ada@example.com\nBo,not-an-email\n",
    )
    .await;
    assert!(page.contains("<td class=\"num\">4</td>"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quote_never_closed_is_refused_not_read_as_one_long_company() {
    let t = setup().await;
    let page = previewed(
        &t,
        "Name,Email,Company\nAda,ada@example.com,\"Lane\nBo,bo@example.com,Bakery\nCy,cy@example.com,Cafe\n",
    )
    .await;
    assert!(page.contains("is never closed"), "{page}");
    assert!(!page.contains("name=\"import\""), "{page}");
    // One that is closed may hold line breaks, on the last line too.
    let page = previewed(&t, "Name,Company\nAda,\"Lane\nand Sons\"").await;
    assert!(page.contains("name=\"import\""), "{page}");
}

/// A long import outlasts the page that asked for it: the page says so, and the next one says
/// what it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_import_says_it_is_still_going_and_then_what_it_did() {
    let t = std::sync::Arc::new(setup().await);
    let csv: String = std::iter::once("Name,Email\n".to_owned())
        .chain((0..3_000).map(|n| format!("P{n},p{n}@example.com\n")))
        .collect();
    let id = hidden_import(&previewed(&t, &csv).await);
    let asker = t.clone();
    let asked = tokio::spawn(async move {
        asker
            .sends(
                "/settings/import-export/import",
                "admin",
                &[("import", id.as_str()), ("matches", "skip")],
            )
            .await
    });
    while t.sql_i64("SELECT count(*) FROM contacts").await == 0 {
        assert!(!asked.is_finished());
    }
    let (let_go, job) = t.held().await;
    let (status, page) = asked.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Still importing"), "{page}");
    let_go.send(()).unwrap();
    job.await.unwrap();
    let last = async {
        loop {
            let (_, _, page) = t
                .get("/settings/import-export", Some(&t.person("admin")))
                .await;
            if page.contains("Last import, ") {
                return page;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let page = tokio::time::timeout(Duration::from_secs(180), last)
        .await
        .expect("the import stopped when its page did");
    assert!(page.contains("3000 added"), "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 3_000);
}

// ---- Tags --------------------------------------------------------------------------------------

const TAGGED: &str = "SELECT count(*) FROM events WHERE type = 'tag_added'";
const ALL_TAGS: &str = "SELECT coalesce(group_concat(tag, '; '), '') FROM (SELECT DISTINCT tag FROM contact_tags ORDER BY tag)";

/// However it is typed and whoever adds it, it is one tag and starts its workflows once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_is_one_tag_however_it_is_typed_and_is_added_once() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    let tag = |typed: &'static str| {
        t.v1(
            &key,
            "tag_contact",
            json!({ "contactId": ada, "add": [typed] }),
        )
    };
    let path = format!("/contacts/{ada}/tags");
    let form = [("tag", "HOT   lead"), ("action", "add")];
    let (a, b, c, d) = tokio::join!(
        tag("Hot Lead"),
        tag(" hot  lead "),
        tag("HOT LEAD"),
        t.sends(&path, "member", &form)
    );
    for (status, out) in [a, b, c] {
        assert_eq!(status, StatusCode::OK, "{out}");
    }
    // The last of them is told the contact has it already.
    let said = [StatusCode::SEE_OTHER, StatusCode::CONFLICT];
    assert!(said.contains(&d.0), "{} {}", d.0, d.1);
    assert_eq!(t.sql_text(ALL_TAGS).await, "hot lead");
    assert_eq!(t.sql_i64(TAGGED).await, 1);
    import_csv(&t, "Name,Email,Tags\nAda,ada@example.com,Hot  Lead\n").await;
    assert_eq!(t.sql_text(ALL_TAGS).await, "hot lead");
    assert_eq!(t.sql_i64(TAGGED).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_cannot_add_a_tag_that_would_come_apart_and_can_take_an_old_one_off() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    for tag in ["website, spring", "website;spring"] {
        for (tool, input) in [
            ("tag_contact", json!({ "contactId": ada, "add": [tag] })),
            ("add_contact", json!({ "firstName": "Bo", "tags": [tag] })),
        ] {
            let (status, out) = t.v1(&key, tool, input).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{tool} {out}");
            assert_eq!(
                out["message"],
                "Tags can't have commas or semicolons. Add each tag on its own."
            );
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    t.sql(&format!(
        "INSERT INTO contact_tags (contact_id, tag) VALUES ({ada}, 'a, b')"
    ))
    .await;
    let (status, out) = t
        .v1(
            &key,
            "tag_contact",
            json!({ "contactId": ada, "remove": ["a, b"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(t.sql_text(ALL_TAGS).await, "");
    // A workflow's step is held to the same.
    let step = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "a, b", "next": null } } });
    let (_, out) = t
        .v1(
            &key,
            "save_workflow_draft",
            json!({ "name": "Tags", "definition": step }),
        )
        .await;
    assert!(out.to_string().contains("commas or semicolons"), "{out}");
}

// ---- What an agent sends -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_sent_as_null_is_one_left_out() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    for (tool, input) in [
        (
            "list_contacts",
            json!({ "query": null, "limit": null, "cursor": null }),
        ),
        (
            "tag_contact",
            json!({ "contactId": ada, "add": ["vip"], "remove": null }),
        ),
        (
            "add_contact",
            json!({ "firstName": "Bo", "email": null, "tags": null }),
        ),
    ] {
        let (status, out) = t.v1(&key, tool, input).await;
        assert!(status.is_success(), "{tool}: {out}");
    }
    let (status, _) = t
        .v1(&key, "list_contacts", json!({ "consent": null }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_says_what_to_send_instead() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    for (tool, input, sentence) in [
        (
            "tag_contact",
            json!({ "contactId": ada, "tags": ["vip"] }),
            format!("{NOT_TAKEN} It takes contactId, add, remove."),
        ),
        ("view_connections", json!({ "limit": 5 }), format!("{NOT_TAKEN} It takes none.")),
        (
            "update_contact",
            json!({ "contactId": ada, "patch": { "tags": ["vip"] } }),
            "That field can't change. These can: firstName, lastName, email, phone, company, owner, fields.".into(),
        ),
        (
            "add_task",
            json!({ "contactId": ada, "title": "Call", "owner": "nobody@example.com" }),
            "Nobody on the team has that email. Ask list_staff for the owner's email.".into(),
        ),
    ] {
        let (status, out) = t.v1(&key, tool, input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{tool}: {out}");
        assert_eq!(out["message"], sentence, "{tool}");
    }
}

/// `updatedSince` finds what changed, so a save that changes nothing must not be found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_save_that_changes_nothing_leaves_a_contacts_time_alone() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    let at = format!("SELECT updated_at FROM contacts WHERE id = {ada}");
    let before = t.sql_i64(&at).await;
    let same = json!({ "contactId": ada, "patch": { "firstName": "Ada" } });
    let (status, out) = t.v1(&key, "update_contact", same).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(t.sql_i64(&at).await, before);
    let new = json!({ "contactId": ada, "patch": { "company": "Lane Bakery" } });
    t.v1(&key, "update_contact", new).await;
    assert!(t.sql_i64(&at).await > before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_workflow_is_refused_and_leaves_none_behind() {
    let t = setup().await;
    let (key, _) = t.key("Writer", true, false).await;
    let count = "SELECT count(*) FROM workflows";
    let before = t.sql_i64(count).await;
    for definition in [
        json!({}),
        json!({ "v": 1 }),
        json!({ "v": 3, "triggers": [], "nodes": {} }),
        json!({ "v": 1, "triggers": {}, "nodes": {} }),
        json!({ "v": 1, "triggers": [], "nodes": [] }),
    ] {
        let input = json!({ "name": "Guess", "definition": definition });
        let (status, out) = t.v1(&key, "save_workflow_draft", input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
        assert!(
            out["message"]
                .as_str()
                .unwrap()
                .contains("triggers, start and nodes")
        );
    }
    assert_eq!(t.sql_i64(count).await, before);
}

/// "Try again later" must hold for the same call under the same Idempotency-Key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_refused_for_now_can_be_sent_again_under_its_idempotency_key() {
    let t = setup().await;
    let w = world(&t).await;
    let (key, _) = t.key("Starter", true, true).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
           INSERT INTO events (type, contact_id, data, cause, actor, created_at) SELECT 'started_by_hand', {ada}, '{{}}', 'person', 'x', 1 FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at)
           SELECT {hand}, (SELECT live_version_id FROM workflows WHERE id = {hand}), {ada}, id, 'person', 'done', 'a', {now}, {now}
           FROM events WHERE created_at = 1",
        ada = w.ada,
        hand = w.hand,
        now = highwest::now_ms(),
    ))
    .await;
    let start = json!({ "workflowId": w.hand, "contactId": w.ada }).to_string();
    let (status, out) = t.repeatable(&key, "a", "start_workflow", &start).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{out}");
    assert_eq!(out["error"], "not_started");
    t.sql("DELETE FROM runs").await;
    let (status, out) = t.repeatable(&key, "a", "start_workflow", &start).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
}
