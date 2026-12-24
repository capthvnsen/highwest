//! What a person's data must live through: an upgrade that is cut short, a spreadsheet as it
//! really comes, and an agent that sends a thing twice or slightly wrong.

use super::api::NOT_TAKEN;
use super::import_export::{every_table_dump, hidden_import, import_csv, previewed};
use super::tools::world;
use super::*;

// ---- Upgrading ---------------------------------------------------------------------------------

/// How many migrations a database from before 0056 had run, and each published version. Published
/// ones never change place.
const BEFORE_0056: usize = 40;
const V0_1_0: usize = 49;
const V0_2_1: usize = 55;

/// A database from before 0056: its newest contact deleted, their history kept.
fn before_0056() -> (PathBuf, rusqlite::Connection) {
    let path = tmpdir().join("highwest.db");
    std::fs::write(&path, include_bytes!("../fixtures/h10-highwest.db")).unwrap();
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..BEFORE_0056]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (id, first_name, source, created_at, updated_at) VALUES (900, 'Gone', 'manual', 1, 1);
         INSERT INTO activity (actor, action, object, detail, at)
           VALUES ('person:a@example.com', 'deleted contact', 'contact:900', NULL, 1);
         DELETE FROM contacts WHERE id = 900;",
    )
    .unwrap();
    (path, c)
}

#[test]
fn an_upgrade_never_gives_a_new_contact_a_deleted_ones_number() {
    let (path, mut c) = before_0056();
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
    c.execute(NEW, []).unwrap();
    assert_eq!(c.last_insert_rowid(), 901);
}

const NEW: &str = "INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('New', 'manual', 2, 2)";

/// 0056 as published set the counter back, so v0.2.1 can have given a number out twice.
#[test]
fn an_upgrade_from_v0_2_1_puts_numbers_given_out_twice_right() {
    let (path, mut c) = before_0056();
    c.execute_batch(
        "INSERT INTO activity (at, actor, action, object) VALUES
           (2, 'person:a@example.com', 'added tag', 'contact:901'),
           (3, 'person:a@example.com', 'deleted contact', 'contact:901')",
    )
    .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..V0_2_1]).unwrap();
    c.execute(NEW, []).unwrap();
    let new = c.last_insert_rowid();
    assert!(new < 900, "v0.2.1 had the fault");
    // As if one more were added: the number the last deleted contact had.
    c.execute(
        "UPDATE sqlite_sequence SET seq = 899 WHERE name = 'contacts'",
        [],
    )
    .unwrap();
    c.execute(NEW, []).unwrap();
    assert_eq!(c.last_insert_rowid(), 900);
    c.execute(
        "INSERT INTO activity (at, actor, action, object, detail) VALUES (2, 'person:a@example.com', 'added tag', 'contact:900', 'vip')",
        [],
    )
    .unwrap();
    // Read as v0.2.1 kept it: today's page needs today's columns.
    let before: String = c
        .query_row(
            "SELECT group_concat(action, ', ' ORDER BY at DESC) FROM activity WHERE object = 'contact:900'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(before, "added tag, deleted contact");
    let kept = every_table_dump(&c)["activity"].len();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let view = db::contact_view(&c, 900, None, None).unwrap().unwrap();
    let lines: Vec<String> = view.timeline.into_iter().filter_map(|t| t.action).collect();
    assert_eq!(lines, ["added tag"]);
    assert_eq!(every_table_dump(&c)["activity"].len(), kept);
    c.execute(NEW, []).unwrap();
    assert_eq!(c.last_insert_rowid(), 902);
}

/// More people in one workflow than its share now allows, and a daily start already made today:
/// everyone in it goes on, and nobody is started again.
#[test]
fn an_upgrade_from_v0_2_1_keeps_every_run_under_way() {
    let (path, mut c) = before_0056();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..V0_2_1]).unwrap();
    c.execute_batch(
        r#"UPDATE workflows SET state = 'off';
           INSERT INTO settings (key, value) VALUES ('time_zone', 'Etc/UTC') ON CONFLICT (key) DO UPDATE SET value = 'Etc/UTC';
           INSERT INTO workflows (id, name, draft, created_at, updated_at) VALUES (500, 'Chase', '{}', 1, 1);
           INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at)
             VALUES (500, 500, 1, '{"v":1,"start":"a","triggers":[{"type":"daily","at":"00:00","when":{"all":[{"field":"email","op":"set"}]}}],
               "nodes":{"a":{"type":"wait","for":{"days":1},"next":"b"},"b":{"type":"add_tag","tag":"done","next":null}}}', 'x', 1);
           UPDATE workflows SET live_version_id = 500, state = 'on' WHERE id = 500;
           INSERT INTO contacts (first_name, email, source, created_at, updated_at)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             SELECT 'U', 'u' || i || '@example.com', 'manual', 1, 1 FROM n;
           INSERT INTO events (type, contact_id, data, actor, cause, created_at)
             SELECT 'daily', id, '{"workflowId":500,"day":"2030-03-08"}', 'schedule', 'system', 1 FROM contacts WHERE first_name = 'U';
           INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, waiting_for, started_at)
             SELECT 500, 500, contact_id, id, 'system', 'waiting', 'a', 1899244800000, 'time', 1899158400000 FROM events WHERE type = 'daily';
           INSERT INTO run_steps (run_id, node_id, state, started_at) SELECT id, 'a', 'waiting', 1899158400000 FROM runs WHERE workflow_id = 500;
           INSERT INTO daily_fires (workflow_id, trigger, day, fired_at) VALUES (500, 0, '2030-03-08', 1899158400000);"#,
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let count = |c: &rusqlite::Connection, of: &str| -> i64 {
        c.query_row(&format!("SELECT count(*) FROM {of}"), [], |r| r.get(0))
            .unwrap()
    };
    // Later that day: nothing is due, and today's start was made.
    while engine::tick(&mut c, 1_899_208_800_000).unwrap() > 0 {}
    assert_eq!(count(&c, "runs WHERE workflow_id = 500"), 3_000);
    assert_eq!(
        count(&c, "runs WHERE state = 'waiting' AND workflow_id = 500"),
        3_000
    );
    // The next day the waits are over: all go on, and no start is refused.
    while engine::tick(&mut c, 1_899_244_800_000).unwrap() > 0 {}
    assert_eq!(count(&c, "contact_tags WHERE tag = 'done'"), 3_000);
    assert_eq!(count(&c, "runs WHERE state = 'refused'"), 0);
}

/// With every contact deleted, 0056 forgot the counter altogether.
#[test]
fn an_upgrade_from_v0_2_1_with_no_contacts_left_goes_on_from_the_last_number() {
    let (path, mut c) = before_0056();
    c.execute_batch("PRAGMA foreign_keys = ON; DELETE FROM contacts;")
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..V0_2_1]).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    c.execute(NEW, []).unwrap();
    assert_eq!(c.last_insert_rowid(), 901);
}

/// Workflows look for a tag in its one spelling, so one kept in another would not be found, and
/// "does not have do not text" would let a message go.
#[test]
fn an_upgrade_gives_old_tags_the_spelling_workflows_look_for() {
    for published in [V0_1_0, V0_2_1] {
        let (path, mut c) = before_0056();
        db::migrate(&mut c, &path, &db::MIGRATIONS[..published]).unwrap();
        c.execute_batch("DELETE FROM contact_tags").unwrap();
        c.execute(NEW, []).unwrap();
        let id = c.last_insert_rowid();
        for tag in [
            "do  not text",
            "do not text",
            "hot\u{a0}lead",
            "a, b",
            "a \u{200b} c",
            "\u{200b}",
        ] {
            c.execute(
                "INSERT INTO contact_tags (contact_id, tag) VALUES (?1, ?2)",
                rusqlite::params![id, tag],
            )
            .unwrap();
        }
        let events = every_table_dump(&c)["events"].clone();
        db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
        assert_eq!(
            db::tags_in_use(&c).unwrap(),
            ["a c", "a, b", "do not text", "hot lead", "\u{200b}"]
        );
        assert_eq!(every_table_dump(&c)["events"], events, "it starts nothing");
    }
}

// ---- Deleting a contact ------------------------------------------------------------------------

/// The program is killed at one step after another of a deletion: what is on the disk then opens
/// with the whole contact there, and the deletion can be done again.
#[test]
fn a_crash_while_a_contact_is_deleted_leaves_all_of_them() {
    let path = tmpdir().join("highwest.db");
    std::fs::write(&path, include_bytes!("../fixtures/h10-highwest.db")).unwrap();
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let id: i64 = c
        .query_row(
            "SELECT contact_id FROM notes WHERE contact_id IN (SELECT contact_id FROM contact_tags) LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db::set_consent(&c, id, true, "Said so", "person:a@example.com", 1).unwrap();
    let before = every_table_dump(&c);
    let wal = |path: &std::path::Path| path.with_file_name("highwest.db-wal");
    for (step, after) in [
        ("consent", "UPDATE OF detail ON activity"),
        ("tags", "DELETE ON contact_tags"),
        ("notes", "DELETE ON notes"),
        ("contact", "DELETE ON contacts"),
        ("last line", "INSERT ON activity"),
    ] {
        // With almost no memory for pages, what is not yet committed is written out too. The step
        // then never ends, and writes until it is stopped.
        c.execute_batch(&format!(
            "PRAGMA cache_size = 1;
             CREATE TABLE junk (x);
             CREATE VIEW forever AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n;
             CREATE TRIGGER stuck AFTER {after} BEGIN INSERT INTO junk SELECT zeroblob(2000) FROM forever; END;"
        ))
        .unwrap();
        let stop = c.get_interrupt_handle();
        let start = std::fs::metadata(wal(&path)).unwrap().len();
        let deleting = std::thread::spawn(move || {
            let done = db::delete_contact(&c, id, "person:a@example.com", 2);
            (c, done.is_err())
        });
        while std::fs::metadata(wal(&path)).unwrap().len() < start + 1_000_000 {
            assert!(!deleting.is_finished(), "{step} is not a step");
            std::thread::sleep(Duration::from_millis(5));
        }
        let crashed = tmpdir().join("highwest.db");
        std::fs::copy(&path, &crashed).unwrap();
        std::fs::copy(wal(&path), wal(&crashed)).unwrap();
        stop.interrupt();
        let (back, failed) = deleting.join().unwrap();
        assert!(failed, "{step}");
        c = back;
        c.execute_batch("DROP TRIGGER stuck; DROP VIEW forever; DROP TABLE junk;")
            .unwrap();
        assert_eq!(every_table_dump(&c), before, "{step}: cut short");

        let after = db::open(&crashed).unwrap();
        after
            .execute_batch("DROP TRIGGER stuck; DROP VIEW forever; DROP TABLE junk;")
            .unwrap();
        assert_eq!(every_table_dump(&after), before, "{step}: killed");
        assert!(db::delete_contact(&after, id, "person:a@example.com", 3).unwrap());
        assert!(db::contact(&after, id).unwrap().is_none());
        let now = every_table_dump(&after);
        assert_eq!(now["opt_outs"], before["opt_outs"], "{step}");
        let broken: i64 = after
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(broken, 0, "{step}");
    }
}

#[test]
fn an_upgrade_that_runs_out_of_disk_loses_nothing_and_finishes_later() {
    let (path, mut c) = before_0056();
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

/// The page may be long gone when an import fails, so the Import page says so: after a failure,
/// after a restart, and until the same file is finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_that_stopped_says_how_far_it_got_until_it_is_finished() {
    let t = setup().await;
    let file: String = std::iter::once("Name,Email\n".to_owned())
        .chain((0..1_700).map(|n| format!("P{n},p{n}@example.com\n")))
        .collect();
    async fn shown(t: &T) -> String {
        let (_, _, page) = t
            .get("/settings/import-export", Some(&t.person("admin")))
            .await;
        page
    }
    assert!(!shown(&t).await.contains("ast import"));
    t.sql(
        "CREATE TRIGGER full BEFORE INSERT ON contacts WHEN new.email = 'p1200@example.com'
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    let (status, page) = import_csv(&t, &file).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1_000);
    const STOPPED: &str = "The last import stopped partway, after 1000 of 1700 rows.";
    let page = shown(&t).await;
    assert!(page.contains(STOPPED), "{page}");

    // While one runs it is not a failure, and no other starts.
    let turn = t
        .state
        .pending_imports
        .running
        .clone()
        .try_lock_owned()
        .expect("a failed import lets the next one start");
    let page = shown(&t).await;
    assert!(page.contains("Still importing: 1000 of 1700"), "{page}");
    assert!(!page.contains("stopped partway"), "{page}");
    let (_, page) = import_csv(&t, "Name,Email\nBo,bo@example.com\n").await;
    assert!(page.contains("Another import is still going"), "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1_000);
    drop(turn);

    t.sql("DROP TRIGGER full").await;
    let (path, key) = (t.path.clone(), t.key.clone());
    t.db.close().await;
    let t = setup_at(path, key).await;
    let page = shown(&t).await;
    assert!(page.contains(STOPPED), "{page}");
    let (status, page) = import_csv(&t, &file).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1_700);
    let page = shown(&t).await;
    assert!(page.contains("700 added, 1000 matched"), "{page}");
    assert!(!page.contains("stopped partway"), "{page}");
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
        tag("HOT \u{200b} LEAD"),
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
    // And it is found, and taken off, the same way.
    let (_, out) = t
        .v1(&key, "list_contacts", json!({ "tag": "Hot  Lead" }))
        .await;
    assert_eq!(out["contacts"][0]["id"], ada, "{out}");
    let (_, _, page) = t
        .get("/contacts?tag=Hot++Lead", Some(&t.person("member")))
        .await;
    assert!(page.contains(&format!("/contacts/{ada}")), "{page}");
    let off = json!({ "contactId": ada, "remove": ["Hot  Lead"] });
    t.v1(&key, "tag_contact", off).await;
    assert_eq!(t.sql_text(ALL_TAGS).await, "");
}

/// A comma or a semicolon parts two tags, whoever sends them and wherever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_comma_parts_two_tags_everywhere_and_an_old_one_kept_whole_still_works() {
    let t = setup().await;
    let ada = world(&t).await.ada;
    let (key, _) = t.key("Writer", true, false).await;
    let tags_of = async |id: i64| {
        t.sql_text(&format!(
            "SELECT coalesce(group_concat(tag, '|'), '') FROM (SELECT tag FROM contact_tags WHERE contact_id = {id} ORDER BY tag)"
        ))
        .await
    };
    // A new contact is never lost to its tags: a list, one text, or some that can't be added.
    let long = "x".repeat(51);
    for (tags, kept, left_off) in [
        (json!(["Website, spring"]), "spring|website", false),
        (json!("Website;spring , website"), "spring|website", false),
        (json!(["vip", "", long]), "vip", true),
        (
            json!(
                (0..25)
                    .map(|n| format!("t{n:02}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            "",
            true,
        ),
    ] {
        let (status, out) = t
            .v1(
                &key,
                "add_contact",
                json!({ "firstName": "Bo", "tags": tags }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{out}");
        assert_eq!(out["message"].is_string(), left_off, "{out}");
        let got = tags_of(out["contact"]["id"].as_i64().unwrap()).await;
        if kept.is_empty() {
            assert_eq!(got.split('|').count(), 20, "{got}");
        } else {
            assert_eq!(got, kept);
        }
    }
    let agent = async |input: Value| {
        let (status, out) = t.v1(&key, "tag_contact", input).await;
        assert_eq!(status, StatusCode::OK, "{out}");
    };
    agent(json!({ "contactId": ada, "add": ["Hot, new"] })).await;
    assert_eq!(tags_of(ada).await, "hot|new");
    agent(json!({ "contactId": ada, "remove": ["hot; new"] })).await;
    assert_eq!(tags_of(ada).await, "");
    // By hand, each once: one more is added, none again is said.
    let path = format!("/contacts/{ada}/tags");
    let typed = async |tag: &str| {
        t.sends(&path, "member", &[("tag", tag), ("action", "add")])
            .await
            .0
    };
    assert_eq!(typed("a").await, StatusCode::SEE_OTHER);
    assert_eq!(typed("a, B").await, StatusCode::SEE_OTHER);
    assert_eq!(typed("b;a").await, StatusCode::CONFLICT);
    assert_eq!(tags_of(ada).await, "a|b");
    // A workflow's steps.
    let steps = |kind: &str| {
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": kind, "tag": "One, two", "next": null } } })
    };
    let run = async |flow: i64| {
        let now = highwest::now_ms();
        t.db.call(move |c| engine::start_by_hand(c, flow, ada, ADMIN, now))
            .await
            .unwrap();
        t.drain(now).await;
    };
    let adds = t.live_workflow(steps("add_tag")).await;
    let removes = t.live_workflow(steps("remove_tag")).await;
    run(adds).await;
    assert_eq!(tags_of(ada).await, "a|b|one|two");
    run(removes).await;
    assert_eq!(tags_of(ada).await, "a|b");
    // One an older version kept whole goes by itself, and a workflow still adds it whole.
    for tag in ["one, two", "one", "a, b"] {
        t.sql(&format!(
            "INSERT INTO contact_tags (contact_id, tag) VALUES ({ada}, '{tag}')"
        ))
        .await;
    }
    agent(json!({ "contactId": ada, "remove": ["a, b"] })).await;
    assert_eq!(tags_of(ada).await, "a|b|one|one, two");
    run(removes).await;
    assert_eq!(tags_of(ada).await, "a|b|one");
    let bo = t.named("cy@example.com", "Cy", 1).await;
    t.sql(&format!(
        "INSERT INTO contact_tags (contact_id, tag) VALUES ({bo}, 'one, two')"
    ))
    .await;
    run(adds).await;
    assert_eq!(tags_of(ada).await, "a|b|one|one, two");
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
    let note = json!({ "contactId": ada, "body": "Called", "requestId": null });
    let (status, out) = t.tool("add_note", "member", note).await;
    assert!(status.is_success(), "{out}");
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
