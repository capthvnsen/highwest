//! What an import keeps of a person beside their details: who owns them and that they are
//! archived. And the headers other spreadsheets use, and the one limit on a tag's length.

use super::import_export::{export_as_admin, import_csv, import_csv_choice, previewed};
use super::*;

const PEOPLE: &str = "SELECT coalesce(group_concat(first_name || '|' || coalesce(owner_email, '-') || '|' || (archived_at IS NOT NULL), ' '), '')
     FROM (SELECT * FROM contacts ORDER BY first_name)";
const PHONES: &str =
    "SELECT coalesce(group_concat(coalesce(email, '-') || '|' || coalesce(phone, '-'), ' '), '')
     FROM (SELECT * FROM contacts ORDER BY id)";

fn has(page: &str, words: &[&str]) {
    for w in words {
        assert!(page.contains(w), "{w}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_brings_back_who_is_archived_and_who_owns_them() {
    let from = setup().await;
    from.sql(
        "INSERT INTO contacts (first_name, email, phone, owner_email, source, archived_at, text_consent, text_consent_note, text_consent_phone, text_consent_at, created_at, updated_at) VALUES
           ('Arch', 'arch@example.com', '+13035550101', 'sam@example.com', 'manual', 5, 'yes', 'Form', '+13035550101', 1, 1, 1),
           ('Left', 'left@example.com', NULL, 'gone@example.com', 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1),
           ('Nobody', 'nobody@example.com', NULL, NULL, 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1),
           ('Sams', 'sams@example.com', NULL, 'sam@example.com', 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1);
         INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'vip')",
    )
    .await;
    let csv = export_as_admin(&from).await;
    let to = setup().await;
    to.sql("INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1)")
        .await;
    for trigger in [
        json!({ "type": "contact_added" }),
        json!({ "type": "tag_added", "tag": "vip" }),
    ] {
        to.live_workflow(
            json!({ "v": 1, "triggers": [trigger], "start": "a", "nodes": {
            "a": { "type": "add_note", "body": "Hello", "next": null } } }),
        )
        .await;
    }
    let no_owner =
        "1 contact gets no owner, because nobody on the team has this email: gone@example.com.";
    let page = previewed(&to, &csv).await;
    has(
        &page,
        &["4 new contacts", "1 of them stays archived", no_owner],
    );
    assert!(!page.contains("owner_email"), "{page}");
    let (_, result) = import_csv(&to, &csv).await;
    has(
        &result,
        &["4 contacts added", "1 of them is archived", no_owner],
    );
    assert_eq!(
        to.sql_text(PEOPLE).await,
        "Arch|sam@example.com|1 Left|-|0 Nobody|-|0 Sams|sam@example.com|0"
    );
    // Again, over people already there: nobody comes back, and nobody is added.
    import_csv(&to, &csv).await;
    // Nor does a file that says they are active, or says nothing.
    import_csv(
        &to,
        "First name,Email,Archived at\nArch,arch@example.com,\n",
    )
    .await;
    import_csv(&to, "First name,Phone\nArch,303-555-0101\n").await;
    assert_eq!(
        to.sql_text(PEOPLE).await,
        "Arch|sam@example.com|1 Left|-|0 Nobody|-|0 Sams|sam@example.com|0"
    );
    to.drain(highwest::now_ms()).await;
    for table in ["runs", "messages", "notes"] {
        assert_eq!(
            to.sql_i64(&format!("SELECT count(*) FROM {table}")).await,
            0,
            "{table}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_consent_is_kept_for_an_archived_contact() {
    let t = setup().await;
    let csv = "Name,Phone,Archived at,Text consent\nArch,303-555-0101,2026-01-02T03:04:05Z,yes\n";
    let page = previewed(&t, csv).await;
    has(&page, &["1 text consent to record"]);
    let id = super::import_export::hidden_import(&page);
    let (_, result) = t
        .sends(
            "/settings/import-export/import",
            "admin",
            &[("import", &id), ("consent", "yes")],
        )
        .await;
    has(&result, &["1 text consent recorded"]);
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM contacts WHERE archived_at IS NOT NULL AND text_consent = 'yes'"
        )
        .await,
        1
    );
}

/// Anything but an empty cell or a no keeps a person archived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclear_archived_value_keeps_the_person_archived() {
    let t = setup().await;
    import_csv(
        &t,
        "Name,Archived at\nA,1/2/2026 3:04\nB,yes\nC,no\nD,\nE,long ago\n",
    )
    .await;
    let me = "admin@example.com";
    assert_eq!(
        t.sql_text(PEOPLE).await,
        format!("A|{me}|1 B|{me}|1 C|{me}|0 D|{me}|0 E|{me}|1")
    );
}

/// An owner is an empty field like another: filled when asked, never replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_fills_a_missing_owner_and_never_replaces_one() {
    let t = setup().await;
    t.sql(
        "INSERT INTO staff (email, name, last_seen_at) VALUES ('sam@example.com', 'Sam', 1), ('bo@example.com', 'Bo', 1);
         INSERT INTO contacts (first_name, email, owner_email, source, created_at, updated_at) VALUES
           ('Has', 'has@example.com', 'bo@example.com', 'manual', 1, 1),
           ('None', 'none@example.com', NULL, 'manual', 1, 1)",
    )
    .await;
    let csv =
        "Email,Owner email\nhas@example.com,sam@example.com\nnone@example.com, SAM@example.com\n";
    let page = previewed(&t, csv).await;
    has(&page, &["Filling updates 1 contact"]);
    import_csv_choice(&t, csv, "skip").await;
    assert_eq!(t.sql_text(PEOPLE).await, "Has|bo@example.com|0 None|-|0");
    let (_, result) = import_csv(&t, csv).await;
    has(&result, &["1 contact updated"]);
    assert_eq!(
        t.sql_text(PEOPLE).await,
        "Has|bo@example.com|0 None|sam@example.com|0"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn common_headers_for_email_and_phone_are_read() {
    for (headers, row, expected) in [
        (
            "Email address,Phone number",
            "a@example.com,303-555-0101",
            "a@example.com|+13035550101",
        ),
        (
            "Primary email,Mobile phone",
            "a@example.com,303-555-0101",
            "a@example.com|+13035550101",
        ),
        (
            "E-mail 1 - Value,Phone 1 - Value",
            "a@example.com,303-555-0101",
            "a@example.com|+13035550101",
        ),
        ("Name,Cell", "Ada,303-555-0101", "-|+13035550101"),
        ("Name,Telephone", "Ada,303-555-0101", "-|+13035550101"),
        // The more exact column is read, wherever it stands.
        ("Cell,Phone", "303-555-0199,303-555-0101", "-|+13035550101"),
        (
            "Mobile,Phone",
            "303-555-0199,303-555-0101",
            "-|+13035550101",
        ),
        (
            "Work email,Email",
            "b@example.com,a@example.com",
            "a@example.com|-",
        ),
    ] {
        let t = setup().await;
        import_csv(&t, &format!("{headers}\n{row}\n")).await;
        assert_eq!(t.sql_text(PHONES).await, expected, "{headers}");
    }
    let t = setup().await;
    let page = previewed(&t, "Cell,Phone\n303-555-0199,303-555-0101\n").await;
    has(&page, &["Not imported: Cell"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_field_keeps_the_column_named_after_it() {
    let t = setup().await;
    t.db.call(|c| highwest::fields::create(c, "Cell", "text", "", ADMIN, 1))
        .await
        .unwrap()
        .unwrap();
    let csv = "Name,Cell\nAda,303-555-0101\n";
    let page = previewed(&t, csv).await;
    has(&page, &["Custom fields: Cell"]);
    import_csv(&t, csv).await;
    assert_eq!(t.sql_text(PHONES).await, "-|-");
    assert_eq!(
        t.sql_text("SELECT value FROM contact_fields").await,
        "303-555-0101"
    );
    // Another such column is still read.
    import_csv(&t, "Name,Cell,Mobile phone\nBo,303-555-0102,303-555-0103\n").await;
    assert_eq!(t.sql_text(PHONES).await, "-|- -|+13035550103");
}

/// In a file parted by semicolons or tabs, 1.200 is a thousand to some and a fraction to others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_number_that_can_be_read_two_ways_is_listed_and_its_contact_kept() {
    let rows = [
        ("1.200", None),
        ("-12,500", None),
        ("1200", Some("1200")),
        ("1.5", Some("1.5")),
        ("0.125", Some("0.125")),
        ("1200.125", Some("1200.125")),
        ("1,200,300", Some("1200300")),
        ("12,5", None),
    ];
    for part in [';', '\t'] {
        let t = setup().await;
        t.db.call(|c| highwest::fields::create(c, "Budget", "number", "", ADMIN, 1))
            .await
            .unwrap()
            .unwrap();
        let mut csv = format!("Name{part}Budget\n");
        for (n, (typed, _)) in rows.iter().enumerate() {
            csv.push_str(&format!("P{n}{part}{typed}\n"));
        }
        let page = previewed(&t, &csv).await;
        has(
            &page,
            &[
                "8 new contacts",
                "Budget: 1.200",
                "Budget: -12,500",
                "This number can be read two ways. Write it like 1200 or 1.2.",
            ],
        );
        assert!(!page.contains("Budget: 0.125"), "{page}");
        import_csv(&t, &csv).await;
        assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 8);
        let kept: Vec<&str> = rows.iter().filter_map(|r| r.1).collect();
        assert_eq!(
            t.sql_text("SELECT group_concat(value, ' ') FROM (SELECT value FROM contact_fields ORDER BY contact_id)")
                .await,
            kept.join(" ")
        );
    }
    // Between commas a point can only be the decimal mark, as this app writes it.
    let t = setup().await;
    t.db.call(|c| highwest::fields::create(c, "Budget", "number", "", ADMIN, 1))
        .await
        .unwrap()
        .unwrap();
    import_csv(&t, "Name,Budget\nAda,1.200\n").await;
    assert_eq!(
        t.sql_text("SELECT value FROM contact_fields").await,
        "1.200"
    );
}

// ---- One limit on a tag ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tag_has_one_limit_and_a_longer_old_one_keeps_working() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", 1).await;
    let (key, _) = t.key("Writer", true, false).await;
    let (fits, long, old) = ("x".repeat(50), "y".repeat(51), "o".repeat(70));
    let add = |tag: &String| json!({ "contactId": ada, "add": [tag] });
    let (status, out) = t.v1(&key, "tag_contact", add(&fits)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (status, out) = t.v1(&key, "tag_contact", add(&long)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    assert_eq!(out["message"], "Keep tags to 50 characters.");
    let adds = |tag: &String| {
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": tag, "next": null } } })
    };
    let draft = json!({ "name": "Long", "definition": adds(&old) });
    let (_, out) = t.v1(&key, "save_workflow_draft", draft).await;
    assert!(out.to_string().contains("Keep tags to 50"), "{out}");

    t.sql(&format!(
        "INSERT INTO contact_tags (contact_id, tag) VALUES ({ada}, '{old}')"
    ))
    .await;
    // Published and run, it still adds the tag to someone else.
    let flow = t.live_workflow(adds(&old)).await;
    let bo = t.named("bo@example.com", "Bo", 1).await;
    let now = highwest::now_ms();
    t.db.call(move |c| engine::start_by_hand(c, flow, bo, ADMIN, now))
        .await
        .unwrap();
    t.drain(now).await;
    let with = format!("SELECT count(*) FROM contact_tags WHERE tag = '{old}'");
    assert_eq!(t.sql_i64(&with).await, 2);
    let (_, out) = t.v1(&key, "list_contacts", json!({ "tag": old })).await;
    assert_eq!(out["contacts"].as_array().unwrap().len(), 2, "{out}");
    let off = json!({ "contactId": ada, "remove": [old] });
    let (status, out) = t.v1(&key, "tag_contact", off).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(t.sql_i64(&with).await, 1);
}

// ---- Nobody becomes someone to write to by a tag or a column that went missing -----------------

/// A step from before commas parted tags now adds two, and one an older version kept whole counts
/// as the tags in it: an "If" about either still finds them, and so do a trigger and a wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_condition_and_a_trigger_find_an_old_tag_with_a_comma() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", 1).await;
    let bo = t.named("bo@example.com", "Bo", 1).await;
    let old = "vip, do not text";
    let note = |body: &str| json!({ "type": "add_note", "body": body, "next": null });
    let first = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
                "a": { "type": "add_tag", "tag": old, "next": null } } }),
        )
        .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": old }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": "lacks", "value": old }] }, "yes": "b", "no": "c" },
            "b": note("Texted"), "c": note("Left alone") } }),
    )
    .await;
    let waits = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
                "a": { "type": "wait", "event": { "type": "tag_added", "tag": old }, "limit": { "days": 1 }, "happened": "b", "next": null },
                "b": note("Waited") } }),
        )
        .await;
    let now = highwest::now_ms();
    for flow in [waits, first] {
        t.db.call(move |c| engine::start_by_hand(c, flow, ada, ADMIN, now))
            .await
            .unwrap();
        t.drain(now).await;
    }
    let notes =
        "SELECT coalesce(group_concat(body, '|'), '') FROM (SELECT body FROM notes ORDER BY body)";
    assert_eq!(t.sql_text(notes).await, "Left alone|Waited");

    // Half of it starts nothing, and is enough not to lack it.
    t.sql("DELETE FROM notes").await;
    t.tag_at(bo, "do not text", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.sql_text(notes).await, "");
    let checks = async |op: &str, value: &str, who: i64| {
        let flow = t
            .live_workflow(
                json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
                    "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": op, "value": value }] }, "yes": "b", "no": null },
                    "b": note("Yes") } }),
            )
            .await;
        t.sql("DELETE FROM notes").await;
        t.db.call(move |c| engine::start_by_hand(c, flow, who, ADMIN, now))
            .await
            .unwrap();
        t.drain(now).await;
        t.sql_text(notes).await == "Yes"
    };
    assert!(!checks("lacks", old, bo).await);
    assert!(!checks("has", old, bo).await);
    // The other way round: the contact's is the old one.
    let cy = t.named("cy@example.com", "Cy", 1).await;
    t.sql(&format!(
        "INSERT INTO contact_tags (contact_id, tag) VALUES ({cy}, '{old}')"
    ))
    .await;
    assert!(!checks("lacks", "do not text", cy).await);
    assert!(checks("has", "do not text", cy).await);
    assert!(checks("has", old, cy).await);
    assert!(checks("lacks", "text", cy).await);
}

/// What the preview says is the phone stays the phone, whatever fields are added before the import.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_added_after_the_preview_takes_no_phone_and_no_opt_out() {
    let t = setup().await;
    let csv = "Name,Mobile phone,Mobile phone,Text opt out\nAda,303-555-0101,303-555-0102,yes\n";
    let id = super::import_export::hidden_import(&previewed(&t, csv).await);
    // The second column gets a field of its own name.
    let (_, page) = t
        .sends(
            "/settings/import-export/fields",
            "admin",
            &[("import", &id), ("c2", "new-text")],
        )
        .await;
    has(
        &page,
        &["Custom fields: Mobile phone", "1 text opt-out to record"],
    );
    let id = super::import_export::hidden_import(&page);
    let (_, result) = t
        .sends(
            "/settings/import-export/import",
            "admin",
            &[("import", &id)],
        )
        .await;
    has(&result, &["1 text opt-out recorded"]);
    assert_eq!(t.sql_text(PHONES).await, "-|+13035550101");
    assert_eq!(
        t.sql_text("SELECT value FROM contact_fields").await,
        "303-555-0102"
    );

    // Or someone adds one elsewhere in between.
    let t = setup().await;
    let csv = "Name,Cell,Text opt out\nAda,303-555-0101,yes\n";
    let id = super::import_export::hidden_import(&previewed(&t, csv).await);
    t.db.call(|c| highwest::fields::create(c, "Cell", "text", "", ADMIN, 1))
        .await
        .unwrap()
        .unwrap();
    let (_, result) = t
        .sends(
            "/settings/import-export/import",
            "admin",
            &[("import", &id)],
        )
        .await;
    has(&result, &["1 text opt-out recorded"]);
    assert_eq!(t.sql_text(PHONES).await, "-|+13035550101");
}

/// A long tag on many rows is listed once, so it can't push another out of sight, and the result
/// says it again: a workflow may go by a tag that isn't there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_tag_left_off_is_named_before_and_after() {
    let t = setup().await;
    let mut csv = "Name,Tags\n".to_owned();
    for n in 0..60 {
        csv.push_str(&format!("P{n},{}\n", "x".repeat(51)));
    }
    csv.push_str("Ada,do not text because they asked us not to on the phone\n");
    let said = [
        "Row 2 and 59 more",
        "Row 62",
        "do not text because they asked us not to",
    ];
    has(&previewed(&t, &csv).await, &said);
    has(&import_csv(&t, &csv).await.1, &said);
}

/// A deleted contact's opt-outs move too, in rows of their own that add nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_moves_opt_outs_no_contact_holds() {
    const OUTS: &str = "SELECT coalesce(group_concat(channel || ' ' || address, ' '), '')
         FROM (SELECT * FROM opt_outs WHERE state = 'out' ORDER BY channel, address)";
    let from = setup().await;
    from.db
        .call(|c| highwest::fields::create(c, "Pet", "text", "", ADMIN, 1))
        .await
        .unwrap()
        .unwrap();
    from.sql(
        "INSERT INTO contacts (first_name, last_name, email, phone, source, created_at, updated_at) VALUES
           ('Gone', 'Person', 'gone@example.com', '+13035550101', 'manual', 1, 1),
           ('Kept', '', 'kept@example.com', '+13035550102', 'manual', 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES
           ('email', 'gone@example.com', 'out', 'unsubscribe', 1, 1),
           ('text', '+13035550101', 'out', 'keyword', 1, 1),
           ('email', 'kept@example.com', 'out', 'unsubscribe', 1, 1),
           ('email', '=sum@example.com', 'out', 'provider', 1, 1),
           ('text', '+442079460000', 'out', 'keyword', 1, 1),
           ('text', '+13035550103', 'in', 'keyword', 1, 1)",
    )
    .await;
    from.page_post("/contacts/1/delete", "admin", "name=Gone+Person")
        .await;
    assert_eq!(from.sql_i64("SELECT count(*) FROM contacts").await, 1);
    let csv = export_as_admin(&from).await;
    let lone: Vec<&str> = csv.lines().skip(2).collect();
    assert_eq!(
        lone,
        [
            ",,,'=sum@example.com,,,,,opt-out only,,yes,,,,,",
            ",,,gone@example.com,,,,,opt-out only,,yes,,,,,",
            ",,,,(303) 555-0101,,,,opt-out only,,,yes,,,,",
            ",,,,(+44) 2079460000,,,,opt-out only,,,yes,,,,",
        ],
        "{csv}"
    );
    assert_eq!(
        from.sql_text("SELECT detail FROM activity WHERE action = 'exported contacts'")
            .await,
        "1 contacts"
    );

    // One of them is a contact there already, who is opted out now.
    let to = setup().await;
    to.sql(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Here', 'gone@example.com', 'manual', 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'own@example.com', 'out', 'unsubscribe', 1, 1)",
    )
    .await;
    let page = previewed(&to, &csv).await;
    has(
        &page,
        &[
            "1 new contact",
            "4 rows are only opt-outs and add no contacts",
            "0 rows skipped",
            "3 email opt-outs to record",
            "2 text opt-outs to record",
        ],
    );
    let (_, result) = import_csv(&to, &csv).await;
    has(
        &result,
        &[
            "1 contact added",
            "0 contacts updated",
            "0 rows skipped",
            "3 email opt-outs recorded",
            "2 text opt-outs recorded",
        ],
    );
    let held = "email =sum@example.com email gone@example.com email kept@example.com email own@example.com text +13035550101 text +442079460000";
    assert_eq!(to.sql_text(OUTS).await, held);
    // Again, and with an answer changed by hand: nothing is added, and nobody opted back in.
    import_csv(&to, &csv).await;
    import_csv(&to, &csv.replace("yes", "no")).await;
    assert_eq!(to.sql_text(OUTS).await, held);
    assert_eq!(
        to.sql_text(PHONES).await,
        "gone@example.com|- kept@example.com|+13035550102"
    );
}

/// With every contact deleted, the file still moves. A row that says less than an opt-out is
/// listed, and only this exact source keeps a row from adding a contact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_only_for_an_opt_out_adds_nobody_or_says_why() {
    let t = setup().await;
    let (_, result) = import_csv(
        &t,
        "Name,Email,Source,Email opt out\n,gone@example.com,Opt-Out Only,yes\n",
    )
    .await;
    has(&result, &["0 contacts added", "1 email opt-out recorded"]);
    let (_, result) = import_csv(
        &t,
        "Name,Email,Phone,Source,Do not contact\nNo,no@example.com,,opt-out only,no\nBad,bad@example.com,12,opt-out only,yes\nAda,ada@example.com,,Newsletter opt-out,yes\n",
    )
    .await;
    has(
        &result,
        &[
            "1 contact added",
            "2 rows skipped",
            "This row is only for an opt-out, and has no opt-out with an email or phone.",
            "Check the phone number.",
            "2 email opt-outs recorded",
        ],
    );
    assert_eq!(t.sql_text(PHONES).await, "ada@example.com|-");
}

/// Rows only for opt-outs count toward the most a file may have.
#[test]
fn rows_only_for_opt_outs_count_toward_the_limit() {
    let row = "a@example.com,opt-out only,yes\n";
    let parsed = |rows: usize| {
        let csv = format!("Email,Source,Email opt out\n{}", row.repeat(rows));
        highwest::import_export::parse_file("a.csv", csv.as_bytes(), &[], None)
            .map(|p| p.stopped.len())
            .map_err(|r| r.sentence())
    };
    assert_eq!(parsed(50_000), Ok(50_000));
    assert!(parsed(50_001).unwrap_err().contains("50,000 rows"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_archived_column_is_read_like_archived_at() {
    let me = "admin@example.com";
    let t = setup().await;
    let csv = "Name,Archived\nA,yes\nB,TRUE\nC,1\nD,2026-01-02\nE,no\nF,\nG,0\n";
    let page = previewed(&t, csv).await;
    has(&page, &["4 of them stay archived"]);
    assert!(!page.contains("Not imported"), "{page}");
    import_csv(&t, csv).await;
    // Of the two, the more exact one is read.
    import_csv(&t, "Name,Archived,Archived at\nH,yes,\n").await;
    assert_eq!(
        t.sql_text(PEOPLE).await,
        format!("A|{me}|1 B|{me}|1 C|{me}|1 D|{me}|1 E|{me}|0 F|{me}|0 G|{me}|0 H|{me}|0")
    );

    // A custom field of that name keeps its column.
    let t = setup().await;
    t.db.call(|c| highwest::fields::create(c, "Archived", "text", "", ADMIN, 1))
        .await
        .unwrap()
        .unwrap();
    let csv = "Name,Archived\nA,yes\n";
    has(&previewed(&t, csv).await, &["Custom fields: Archived"]);
    import_csv(&t, csv).await;
    assert_eq!(t.sql_text(PEOPLE).await, format!("A|{me}|0"));
}
