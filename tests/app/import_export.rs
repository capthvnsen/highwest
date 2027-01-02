//! H11: contact import and export. Uploads are only local byte strings; no file ever leaves the test process.

use super::*;

fn multipart_body(filename: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "highwest-test-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/csv\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary.to_owned(), body)
}

impl T {
    pub(super) async fn post_csv(
        &self,
        path: &str,
        token: &str,
        origin: Option<&str>,
        site: Option<&str>,
        filename: &str,
        bytes: &[u8],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let (boundary, body) = multipart_body(filename, bytes);
        let mut r = Request::post(path).header("x-tent-identity", token).header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(o) = origin {
            r = r.header(header::ORIGIN, o);
        }
        if let Some(s) = site {
            r = r.header("sec-fetch-site", s);
        }
        self.send(r.body(Body::from(body)).unwrap()).await
    }
}

pub(super) fn hidden_import(page: &str) -> String {
    let marker = "name=\"import\" value=\"";
    let start = page
        .find(marker)
        .unwrap_or_else(|| panic!("no import id in {page}"))
        + marker.len();
    let end = page[start..].find('"').unwrap() + start;
    page[start..end].to_owned()
}

async fn contact_row(t: &T, id: i64) -> (String, String, String, String, String, String) {
    t.db.call(move |c| {
        c.query_row(
            "SELECT first_name, last_name, coalesce(email, ''), coalesce(phone, ''), company, coalesce(owner_email, '') || ':' || source || ':' || text_consent FROM contacts WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
    })
    .await
    .unwrap()
}

pub(super) async fn import_csv_choice(t: &T, csv: &str, choice: &str) -> (StatusCode, String) {
    let admin = t.person("admin");
    let (status, _, preview) = t
        .post_csv(
            "/settings/import-export/preview",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let id = hidden_import(&preview);
    let (status, _, result) = t
        .post_form(
            "/settings/import-export/import",
            &admin,
            Some(ISS),
            Some("same-origin"),
            &form_body(&[("import", id.as_str()), ("matches", choice)]),
        )
        .await;
    (status, result)
}

pub(super) async fn import_csv(t: &T, csv: &str) -> (StatusCode, String) {
    import_csv_choice(t, csv, "update-empty").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_upload_form_posts_multipart_with_scripts_on() {
    let t = setup().await;
    let (_, _, page) = t
        .get("/settings/import-export", Some(&t.person("admin")))
        .await;
    assert!(page.contains("enctype=\"multipart/form-data\""), "{page}");
    let js = include_str!("../../assets/hw.js");
    assert!(
        js.contains("form.enctype === \"multipart/form-data\""),
        "the shared save enhancement would turn the file upload into a urlencoded post"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_previews_then_updates_only_safe_fields_and_never_consents_or_restores() {
    let t = setup().await;
    let now = highwest::now_ms();
    let existing = t
        .db
        .call(move |c| {
            let n = db::NewContact {
                first_name: "Old".into(),
                last_name: "".into(),
                email: Some("existing@example.com".into()),
                phone: Some("+14155550123".into()),
                company: "".into(),
            };
            let db::Added::Yes(id) = db::insert_contact(c, &n, Some("owner@example.com"), "manual", &db::Origin::of(ADMIN), now)? else {
                panic!("contact not inserted");
            };
            c.execute(
                "UPDATE contacts SET text_consent = 'yes', text_consent_phone = phone, text_consent_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            c.execute(
                "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'existing@example.com', 'out', 'staff', ?1, ?1)",
                [now],
            )?;
            let n = db::NewContact {
                first_name: "Archived".into(),
                last_name: "Person".into(),
                email: Some("arch@example.com".into()),
                phone: None,
                company: "Old".into(),
            };
            let db::Added::Yes(arch) = db::insert_contact(c, &n, Some("owner@example.com"), "manual", &db::Origin::of(ADMIN), now)? else {
                panic!("archived contact not inserted");
            };
            c.execute("UPDATE contacts SET archived_at = ?2 WHERE id = ?1", params![arch, now])?;
            let n = db::NewContact {
                first_name: "Phone".into(),
                last_name: "".into(),
                email: Some("phoneonly@example.com".into()),
                phone: Some("+14155550124".into()),
                company: "".into(),
            };
            let db::Added::Yes(phone_match) = db::insert_contact(c, &n, Some("owner@example.com"), "manual", &db::Origin::of(ADMIN), now)? else {
                panic!("phone-matched contact not inserted");
            };
            Ok((id, arch, phone_match))
        })
        .await
        .unwrap();
    let (existing, archived, phone_match) = existing;
    let csv = "first_name,last_name,email,phone,company\n\
               New,Name,existing@example.com,+14155550199,New Co\n\
               New,Person,new@example.com,+14155550198,New Co\n\
               Phone,Match,different@example.com,+14155550124,New Phone Co\n\
               Archived,Row,arch@example.com,,Changed Co\n\
               Bad,Row,not-an-email,,Bad Co\n";
    let admin = t.person("admin");
    let (status, _, preview) = t
        .post_csv(
            "/settings/import-export/preview",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(preview.contains("1 new contact"));
    assert!(preview.contains("2 rows match contacts already in Contacts"));
    assert!(preview.contains("Skip them"));
    assert!(preview.contains("Fill empty fields on those contacts"));
    assert!(preview.contains("2 rows skipped"));
    assert!(preview.contains("This contact is archived."));
    assert!(preview.contains("Check the email address."));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE source = 'import'")
            .await,
        0,
        "the preview wrote a contact"
    );

    let id = hidden_import(&preview);
    let (status, _, result) = t
        .post_form(
            "/settings/import-export/import",
            &admin,
            Some(ISS),
            Some("same-origin"),
            &form_body(&[("import", &id), ("matches", "update-empty")]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result.contains("1 contact added"));
    assert!(result.contains("2 contacts updated"));
    assert!(result.contains("2 rows skipped"));

    let row = contact_row(&t, existing).await;
    assert_eq!(row.0, "Old", "import overwrote a first name");
    assert_eq!(row.1, "Name");
    assert_eq!(row.2, "existing@example.com");
    assert_eq!(row.3, "+14155550123", "import overwrote a phone");
    assert_eq!(row.4, "New Co");
    assert_eq!(row.5, "owner@example.com:manual:yes");
    let row = contact_row(&t, phone_match).await;
    assert_eq!(row.0, "Phone");
    assert_eq!(row.1, "Match");
    assert_eq!(row.2, "phoneonly@example.com", "import overwrote an email");
    assert_eq!(row.3, "+14155550124");
    assert_eq!(row.4, "New Phone Co");
    assert_eq!(row.5, "owner@example.com:manual:none");
    let arch = contact_row(&t, archived).await;
    assert_eq!(arch.4, "Old", "an archived contact was changed");
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM contacts WHERE id = {archived} AND archived_at IS NOT NULL"
        ))
        .await,
        1,
        "import restored an archived contact"
    );
    assert_eq!(
        t.sql_text("SELECT state FROM opt_outs WHERE address = 'existing@example.com'")
            .await,
        "out",
        "import cleared an opt-out"
    );

    let new_id = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'new@example.com'")
        .await;
    let row = contact_row(&t, new_id).await;
    assert_eq!(row.5, "admin@example.com:import:none");
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM contacts WHERE email = 'not-an-email' OR company = 'Bad Co'"
        )
        .await,
        0,
        "a bad row was half-saved"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages").await,
        0,
        "the import itself sent a message"
    );
    let activity = t
        .sql_text("SELECT actor || ' ' || action || ' ' || detail FROM activity WHERE action = 'imported contacts'")
        .await;
    assert_eq!(
        activity,
        "import:admin@example.com imported contacts 1 added, 2 matched, 2 updated, 2 skipped"
    );
    // A staged file is one-click use only: a second commit does not repeat the write.
    let (status, _, again) = t
        .post_form(
            "/settings/import-export/import",
            &admin,
            Some(ISS),
            Some("same-origin"),
            &form_body(&[("import", &id), ("matches", "update-empty")]),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(again.contains("That import is no longer ready."));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE source = 'import'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_matching_import_row_can_be_skipped_without_touching_the_contact() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, last_name, email, phone, company, owner_email, source, created_at, updated_at)
         VALUES ('Old', 'Name', 'dup@example.com', '+14155550123', 'Old Co', 'owner@example.com', 'manual', 1, 1)",
    )
    .await;
    let csv = "first_name,last_name,email,phone,company\n\
               New,Changed, DUP@EXAMPLE.COM ,+1 415 555 0123,New Co\n";
    let (status, result) = import_csv_choice(&t, csv, "skip").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(
        result.contains("1 row matched a contact already in Contacts"),
        "{result}"
    );
    assert!(result.contains("0 contacts updated"), "{result}");
    assert!(result.contains("1 row skipped"), "{result}");
    assert!(
        result.contains("This row matches a contact already in Contacts."),
        "{result}"
    );
    assert_eq!(
        contact_row(&t, 1).await,
        (
            "Old".into(),
            "Name".into(),
            "dup@example.com".into(),
            "+14155550123".into(),
            "Old Co".into(),
            "owner@example.com:manual:none".into()
        )
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_cleans_and_validates_like_add_contact_and_skips_repeats_and_ambiguous_matches() {
    let t = setup().await;
    let now = highwest::now_ms();
    t.db.call(move |c| {
        for n in [
            db::NewContact {
                first_name: "Email".into(),
                last_name: "Only".into(),
                email: Some("shared@example.com".into()),
                phone: None,
                company: "Unchanged".into(),
            },
            db::NewContact {
                first_name: "Phone".into(),
                last_name: "Only".into(),
                email: None,
                phone: Some("+14155550125".into()),
                company: "Unchanged".into(),
            },
        ] {
            db::insert_contact(
                c,
                &n,
                Some("owner@example.com"),
                "manual",
                &db::Origin::of(ADMIN),
                now,
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let csv = "first_name,last_name,email,phone,company\n\
         A\u{200e}da,Person,clean@example.com,,Bakery \x01Co\n\
         Bad,Email,not-an-email,,Bad Co\n\
         Bad,Phone,badphone@example.com,15550100,Bad Phone Co\n\
         Again,Person,clean@example.com,,Again Co\n\
         Both,Match,shared@example.com,+14155550125,Ambiguous Co\n";
    let admin = t.person("admin");
    let (status, _, preview) = t
        .post_csv(
            "/settings/import-export/preview",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert!(preview.contains("1 new contact"), "{preview}");
    assert!(preview.contains("4 rows skipped"), "{preview}");
    for reason in [
        "Check the email address.",
        "Check the phone number. Outside the US and Canada, start with + and the country code.",
        "This row repeats an email address or phone number earlier in the file.",
        "This row matches more than one contact.",
    ] {
        assert!(preview.contains(reason), "{reason}: {preview}");
    }

    let id = hidden_import(&preview);
    let (status, _, _) = t
        .post_form(
            "/settings/import-export/import",
            &admin,
            Some(ISS),
            Some("same-origin"),
            &form_body(&[("import", &id), ("matches", "update-empty")]),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let id = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'clean@example.com'")
        .await;
    assert_eq!(
        contact_row(&t, id).await,
        (
            "Ada".into(),
            "Person".into(),
            "clean@example.com".into(),
            String::new(),
            "Bakery Co".into(),
            "admin@example.com:import:none".into()
        )
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email IN ('not-an-email', 'badphone@example.com') OR company IN ('Bad Co', 'Bad Phone Co', 'Again Co')")
            .await,
        0,
        "a bad or repeated row was half-saved"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE company = 'Ambiguous Co'")
            .await,
        0,
        "an ambiguous row overwrote one of its matches"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_refuses_bad_files_plainly_before_anything_is_written() {
    let t = setup().await;
    let admin = t.person("admin");
    let good = b"email\none@example.com\n";
    let many_columns = {
        let mut s = (0..10_001)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        s.push('\n');
        s
    };
    let long_line = vec![b'a'; 70_000];
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("contacts.txt", good.to_vec(), "Choose a CSV file."),
        (
            "contacts.csv",
            vec![b'a'; 5_000_001],
            "This file is over 5 MB. Split it into smaller CSV files.",
        ),
        // Past what the server reads at all: the same words, not "can't be read".
        (
            "contacts.csv",
            vec![b'a'; 7_000_000],
            "This file is over 5 MB. Split it into smaller CSV files.",
        ),
        (
            "contacts.csv",
            format!("email\n{}", "a\n".repeat(50_001)).into_bytes(),
            "This file has over 50,000 rows. Split it into smaller CSV files.",
        ),
        (
            "contacts.csv",
            b"email\n\xff\xfe\n".to_vec(),
            "Use a UTF-8 CSV file.",
        ),
        (
            "contacts.csv",
            many_columns.into_bytes(),
            "This CSV file has too many columns.",
        ),
        (
            "contacts.csv",
            long_line,
            "This CSV file has a line that's too long.",
        ),
        (
            "contacts.csv",
            b"not,the,expected,headers\n1,2,3,4\n".to_vec(),
            "Name the columns in the first row of your CSV: Name (or First name and Last name), Email, Phone, Company (or Business).",
        ),
        (
            "contacts.csv",
            b"email\n".to_vec(),
            "This CSV file has no contacts.",
        ),
    ];
    for (filename, bytes, sentence) in cases {
        let before = t.sql_i64("SELECT count(*) FROM contacts").await;
        let (status, _, page) = t
            .post_csv(
                "/settings/import-export/preview",
                &admin,
                Some(ISS),
                Some("same-origin"),
                filename,
                &bytes,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{filename}: {page}");
        assert!(page.contains(sentence), "{filename}: {page}");
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM contacts").await,
            before,
            "{filename} wrote rows"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_export_are_admin_only_posts_with_the_same_site_checks() {
    let t = setup().await;
    let csv = b"email\none@example.com\n";
    for role in ["viewer", "member"] {
        let token = t.person(role);
        let (status, _, page) = t.get("/settings/import-export", Some(&token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
        assert!(page.contains("Only an admin can import or export contacts."));
        for path in [
            "/settings/import-export/preview",
            "/settings/import-export/import",
            "/settings/import-export/cancel",
            "/settings/import-export/export",
        ] {
            let (status, _, _) = if path.ends_with("preview") {
                t.post_csv(
                    path,
                    &token,
                    Some(ISS),
                    Some("same-origin"),
                    "contacts.csv",
                    csv,
                )
                .await
            } else {
                let body = if path.ends_with("export") {
                    ""
                } else {
                    "import=x"
                };
                t.post_form(path, &token, Some(ISS), Some("same-origin"), body)
                    .await
            };
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    let admin = t.person("admin");
    for (origin, site) in [
        (None, None),
        (Some(ISS), Some("same-site")),
        (Some(ISS), Some("cross-site")),
        (Some("https://sibling.example"), None),
    ] {
        let (status, _, _) = t
            .post_csv(
                "/settings/import-export/preview",
                &admin,
                origin,
                site,
                "contacts.csv",
                csv,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "preview {origin:?} {site:?}");
        let (status, _, _) = t
            .post_form(
                "/settings/import-export/import",
                &admin,
                origin,
                site,
                "import=x",
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "import {origin:?} {site:?}");
        let (status, _, _) = t
            .post_form("/settings/import-export/export", &admin, origin, site, "")
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "export {origin:?} {site:?}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_is_inert_has_no_secret_and_is_recorded() {
    let t = setup().await;
    let now = highwest::now_ms();
    t.db.call(move |c| {
        let tx = c.transaction()?;
        let n = db::NewContact {
            first_name: "@At".into(),
            last_name: "+Plus".into(),
            email: Some("plus@example.com".into()),
            phone: None,
            company: "=cmd".into(),
        };
        db::insert_contact(&tx, &n, Some("owner@example.com"), "form", &db::Origin::of("form:1"), now)?;
        tx.execute(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
             VALUES ('email', 'mailgun', 'eeeeeeeeeeeeeeeeeeeeee', '{}', ?1, 'connected', 'person:admin@example.com', ?2, ?2)",
            params![b"mailgun-api-key-should-not-export".as_slice(), now],
        )?;
        tx.execute(
            "INSERT INTO unsubscribe_tokens (channel, address, token, created_at) VALUES ('email', 'formula@example.com', 'uuuuuuuuuuuuuuuuuuuuuu', ?1)",
            [now],
        )?;
        tx.execute(
            "INSERT INTO seen_statements (jti, exp) VALUES ('statement-secret-value', ?1)",
            [now + 60_000],
        )?;
        tx.commit()
    })
    .await
    .unwrap();

    // The H11 row's own case is not a hand-written contact field: a website form answer with
    // formula text becomes the contact, and that answer must still be inert in the export.
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(form, &[("company", "optional")], None, true)
        .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "=HYPERLINK(\"https://bad.example\",\"x\")"),
            ("email", "formula@example.com"),
            ("company", "-Minus"),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text(
            "SELECT first_name || '|' || company FROM contacts WHERE email = 'formula@example.com'"
        )
        .await,
        "=HYPERLINK(\"https://bad.example\",\"x\")|-Minus"
    );

    let admin = t.person("admin");
    let (status, headers, csv) = t
        .post_form(
            "/settings/import-export/export",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{csv}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/csv; charset=utf-8");
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("attachment")
    );
    assert!(csv.starts_with("id,first_name,last_name,email,phone,company"));
    assert!(csv.contains("'=HYPERLINK"), "{csv}");
    assert!(csv.contains("'+Plus"), "{csv}");
    assert!(csv.contains("'-Minus"), "{csv}");
    assert!(csv.contains("'@At"), "{csv}");
    assert!(csv.contains("'=cmd"), "{csv}");
    for secret in [
        "mailgun-api-key-should-not-export",
        "uuuuuuuuuuuuuuuuuuuuuu",
        "statement-secret-value",
        TEST_SECRET,
    ] {
        assert!(!csv.contains(secret), "export contained {secret}");
    }
    let activity = t
        .sql_text("SELECT actor || ' ' || action || ' ' || detail FROM activity WHERE action = 'exported contacts'")
        .await;
    assert_eq!(
        activity,
        "person:admin@example.com exported contacts 2 contacts"
    );
}

/// Previews as the admin, and answers with the page.
pub(super) async fn previewed(t: &T, csv: &str) -> String {
    let (status, _, page) = t
        .post_csv(
            "/settings/import-export/preview",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page
}

/// Previews and imports with the consent box ticked, and answers with both pages.
async fn import_vouched(t: &T, csv: &str, choice: &str) -> (String, String) {
    let preview = previewed(t, csv).await;
    let id = hidden_import(&preview);
    let (status, result) = t
        .sends(
            "/settings/import-export/import",
            "admin",
            &[
                ("import", id.as_str()),
                ("matches", choice),
                ("consent", "yes"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    (preview, result)
}

fn has(page: &str, words: &[&str]) {
    for w in words {
        assert!(page.contains(w), "{w}: {page}");
    }
}

const OUTS: &str = "SELECT coalesce(group_concat(channel || ' ' || address || ' ' || state || ' ' || source || ' ' || coalesce(note, '-'), '; '), '')
     FROM (SELECT * FROM opt_outs ORDER BY channel, address)";
const OUT_ADDRESSES: &str = "SELECT coalesce(group_concat(channel || ' ' || address, '; '), '')
     FROM (SELECT * FROM opt_outs WHERE state = 'out' ORDER BY channel, address)";
const TAGS: &str = "SELECT coalesce(group_concat(contact_id || ' ' || tag, '; '), '')
     FROM (SELECT * FROM contact_tags ORDER BY contact_id, tag)";
const CONSENTS: &str = "SELECT coalesce(group_concat(text_consent_phone, ' '), '')
     FROM (SELECT * FROM contacts WHERE text_consent = 'yes' ORDER BY id)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_starts_no_workflow_and_moves_no_waiting_one_on() {
    let t = setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "Hello", "next": null } } }),
    )
    .await;
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "vip" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "Hello", "next": null } } })).await;
    let waits = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "start" }], "start": "w", "nodes": {
        "w": { "type": "wait", "event": { "type": "tag_added", "tag": "vip" }, "limit": { "days": 2 }, "happened": "a", "next": null },
        "a": { "type": "add_note", "body": "Moved on", "next": null } } }))
        .await;
    let now = highwest::now_ms();
    t.sql(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Ada', 'ada@example.com', 'manual', 1, 1)",
    )
    .await;
    t.tag_at(1, "start", ADMIN, now).await;
    t.drain(now).await;
    let runs = "SELECT group_concat(workflow_id || ' ' || state || ' ' || node_id, '; ') FROM runs";
    let before = t.sql_text(runs).await;
    assert_eq!(before, format!("{waits} waiting w"));

    let mut csv = String::from("first_name,email,tags\nAda,ada@example.com,VIP\n");
    for i in 0..1000 {
        csv.push_str(&format!("P{i},p{i}@example.com,vip\n"));
    }
    let (status, result) = import_csv(&t, &csv).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    has(
        &result,
        &[
            "1000 contacts added",
            "1 contact updated",
            "1001 tags added",
        ],
    );
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.sql_text(runs).await, before);
    assert_eq!(t.sql_i64("SELECT count(*) FROM notes").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
    // The same change by a person still does both.
    t.db.call(move |c| db::tag_contact(c, 1, "vip", false, ADMIN, now))
        .await
        .unwrap();
    t.tag_at(1, "vip", ADMIN, now).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_are_read_like_typed_ones_and_only_ever_added() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Ada', 'ada@example.com', 'manual', 1, 1);
         INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'old'), (1, 'vip')",
    )
    .await;
    let long = "x".repeat(51);
    let csv = format!(
        "first_name,email,Labels\nAda,ada@example.com,\" VIP ; New\"\nBo,bo@example.com,\"One Two, one two;;{long}, \u{200e}B \"\n"
    );
    let page = previewed(&t, &csv).await;
    has(
        &page,
        &[
            "Importing starts no workflows and sends nothing.",
            "2 tags to add to new contacts",
            "Filling updates 1 contact and adds 1 tag.",
            &"x".repeat(40),
            "Keep tags to 50 characters.",
        ],
    );
    let (status, _) = import_csv_choice(&t, &csv, "skip").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t.sql_text(TAGS).await, "1 old; 1 vip; 2 b; 2 one two");
    let (_, result) = import_csv(&t, &csv).await;
    has(&result, &["1 tag added", "1 contact updated"]);
    assert_eq!(
        t.sql_text(TAGS).await,
        "1 new; 1 old; 1 vip; 2 b; 2 one two"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opt_out_columns_are_known_by_plain_names_and_all_count() {
    for (header, wanted) in [
        ("Email opt out", "email"),
        ("email_opt_out", "email"),
        ("Opted out of email", "email"),
        ("DND Email", "email"),
        ("Unsubscribed from emails", "email"),
        ("Text opt out", "text"),
        ("SMS Opt-Out", "text"),
        ("DND SMS", "text"),
        ("Do not text", "text"),
        ("DND", "both"),
        ("Do not contact", "both"),
        ("Unsubscribed", "both"),
        ("Opted out", "both"),
    ] {
        let t = setup().await;
        let csv = format!("email,phone,{header}\nada@example.com,3035550142,TRUE\n");
        let (status, result) = import_csv(&t, &csv).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let wanted = match wanted {
            "email" => "email ada@example.com",
            "text" => "text +13035550142",
            _ => "email ada@example.com; text +13035550142",
        };
        assert_eq!(t.sql_text(OUT_ADDRESSES).await, wanted, "{header}");
    }
    // Two columns for one channel: either saying stop is enough.
    let t = setup().await;
    import_csv(
        &t,
        "email,Email opt out,DND Email\nada@example.com,no,yes\n",
    )
    .await;
    assert_eq!(t.sql_text(OUT_ADDRESSES).await, "email ada@example.com");
    // One it can't read is never passed over quietly.
    let page = previewed(&t, "email,Email opt out date\nbo@example.com,2026-01-02\n").await;
    has(
        &page,
        &["Not read, but may be opt-outs: Email opt out date"],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclear_opt_out_value_is_named_and_taken_as_opted_out() {
    let t = setup().await;
    let mut csv = String::from("email,Email opt out\n");
    for (i, v) in [
        "true",
        "Yes",
        "1",
        "Y",
        "on",
        "X",
        "Opted Out",
        "unsubscribed",
        "STOP",
    ]
    .iter()
    .enumerate()
    {
        csv.push_str(&format!("yes{i}@example.com,{v}\n"));
    }
    for (i, v) in ["false", "No", "0", "OFF", "", "  "].iter().enumerate() {
        csv.push_str(&format!("no{i}@example.com,{v}\n"));
    }
    csv.push_str("odd1@example.com,<maybe>\nodd2@example.com,<maybe>\nodd3@example.com,n\n");
    let page = previewed(&t, &csv).await;
    has(
        &page,
        &[
            "18 new contacts",
            "12 email opt-outs to record",
            "Everyone with one is treated as opted out.",
            "<td>Email opt out</td><td>&lt;maybe&gt;</td><td>Row 17 and 1 more</td><td>Email</td>",
            "<td>n</td><td>Row 19</td>",
        ],
    );
    assert!(!page.contains("text opt-out"), "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM opt_outs").await, 0);
    let (_, result) = import_csv(&t, &csv).await;
    has(&result, &["12 email opt-outs recorded"]);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM opt_outs WHERE address LIKE 'no%'")
            .await,
        0
    );
}

/// Matched and skipped, archived, repeated, matching two and refused rows: each says stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opt_out_is_recorded_whatever_becomes_of_its_row() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, email, phone, source, archived_at, created_at, updated_at) VALUES
           ('Ada', 'ada@example.com', '+13035550101', 'manual', NULL, 1, 1),
           ('Arch', 'arch@example.com', NULL, 'manual', 5, 1, 1),
           ('One', 'one@example.com', NULL, 'manual', NULL, 1, 1),
           ('Two', NULL, '+13035550102', 'manual', NULL, 1, 1),
           ('Kept', 'kept@example.com', NULL, 'manual', NULL, 1, 1),
           ('Back', NULL, '+13035550109', 'manual', NULL, 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note) VALUES
           ('email', 'kept@example.com', 'out', 'keyword', 7, 8, NULL),
           ('text', '+13035550109', 'in', 'keyword', 7, 8, NULL)",
    )
    .await;
    let csv = "first_name,email,phone,DND\n\
        Ada,ada@example.com,,yes\n\
        Arch,arch@example.com,,yes\n\
        Both,one@example.com,3035550102,yes\n\
        Kept,kept@example.com,,no\n\
        Kept,kept@example.com,,yes\n\
        Back,,3035550109,yes\n\
        New,new@example.com,3035550103,no\n\
        New again,new@example.com,,yes\n\
        Bad,not-an-email,3035550104,yes\n\
        Bad,fine@example.com,123,yes\n\
        Bad,nor-this,456,yes\n";
    let page = previewed(&t, csv).await;
    has(
        &page,
        &["5 email opt-outs to record", "5 text opt-outs to record"],
    );
    let (_, result) = import_csv_choice(&t, csv, "skip").await;
    has(
        &result,
        &["5 email opt-outs recorded", "5 text opt-outs recorded"],
    );
    // Ada's row has no number, but she said stop: the one Contacts holds for her counts too, as
    // the new contact's does when a later row about them says stop.
    let by = "out staff import:admin@example.com";
    assert_eq!(
        t.sql_text(OUTS).await,
        [
            format!("email ada@example.com {by}"),
            format!("email arch@example.com {by}"),
            format!("email fine@example.com {by}"),
            "email kept@example.com out keyword -".into(),
            format!("email new@example.com {by}"),
            format!("email one@example.com {by}"),
            format!("text +13035550101 {by}"),
            format!("text +13035550102 {by}"),
            format!("text +13035550103 {by}"),
            format!("text +13035550104 {by}"),
            format!("text +13035550109 {by}"),
        ]
        .join("; ")
    );
    assert_eq!(
        t.sql_i64(
            "SELECT event_at * 100 + created_at FROM opt_outs WHERE address = 'kept@example.com'"
        )
        .await,
        708,
        "an opt-out already held was changed"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE archived_at = 5")
            .await,
        1
    );
    // A file that says no lifts nothing, and one with only opt-outs left to record can still go.
    import_csv(&t, "email,DND\nada@example.com,no\n").await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM opt_outs WHERE state = 'out'")
            .await,
        11
    );
    let page = previewed(&t, "email,phone,DND\nbad,3035550177,yes\n").await;
    has(
        &page,
        &["1 text opt-out to record", "Import contacts</button>"],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_is_recorded_only_when_the_box_is_ticked() {
    let t = setup().await;
    let csv = "first_name,phone,Text consent\nAda,3035550101,yes\nBo,3035550102,\n";
    let page = previewed(&t, csv).await;
    has(
        &page,
        &[
            "1 text consent to record, if you tick the box",
            "These people agreed to get texts from this business. The consent column in this file is our record of it.",
            "If you leave this empty, consent isn't imported.",
        ],
    );
    assert!(!page.contains("name=\"consent\" value=\"yes\" checked"));
    let (_, result) = import_csv(&t, csv).await;
    has(
        &result,
        &["0 text consents recorded", "the box wasn't ticked"],
    );
    assert_eq!(t.sql_text(CONSENTS).await, "");

    let t = setup().await;
    let id = hidden_import(&previewed(&t, csv).await);
    for role in ["viewer", "member"] {
        let (status, _) = t
            .sends(
                "/settings/import-export/import",
                role,
                &[("import", id.as_str()), ("consent", "yes")],
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    let (_, result) = import_vouched(&t, csv, "skip").await;
    has(&result, &["1 text consent recorded"]);
    assert_eq!(t.sql_text(CONSENTS).await, "+13035550101");
    let note = t
        .sql_text("SELECT text_consent_note FROM contacts WHERE text_consent = 'yes'")
        .await;
    assert!(note.starts_with("Import by admin@example.com, "), "{note}");
    assert!(note.contains(" 20"), "no date: {note}");
    assert_eq!(
        t.sql_i64("SELECT text_consent_at > 0 FROM contacts WHERE text_consent = 'yes'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_is_refused_for_every_number_it_is_not_clearly_for() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, email, phone, source, archived_at, text_consent, text_consent_note, text_consent_phone, text_consent_at, created_at, updated_at) VALUES
           ('Other', 'other@example.com', '+13035550111', 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1),
           ('Held', NULL, '+13035550112', 'manual', NULL, 'yes', 'At the counter', '+13035550112', 1000, 1, 1),
           ('Said no', NULL, '+13035550113', 'manual', NULL, 'none', 'Rang to say no', NULL, NULL, 1, 1),
           ('Arch', NULL, '+13035550114', 'manual', 5, 'none', NULL, NULL, NULL, 1, 1),
           ('Plain', NULL, '+13035550115', 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1),
           ('Fills', 'fills@example.com', NULL, 'manual', NULL, 'none', NULL, NULL, NULL, 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES
           ('text', '+13035550121', 'out', 'keyword', 1, 1)",
    )
    .await;
    let csv = "first_name,email,phone,SMS opt in,Text opt out\n\
        New,,3035550101,Yes,\n\
        Out here,,3035550102,yes,yes\n\
        Out unclear,,3035550103,yes,maybe\n\
        Out before,,3035550121,yes,\n\
        Out later,later@example.com,3035550104,yes,\n\
        Out later,later@example.com,,,yes\n\
        Unclear,,3035550105,perhaps,\n\
        Stop word,,3035550106,stop,\n\
        Disagrees,,3035550107,yes,\n\
        Disagrees,,3035550107,no,\n\
        Toll free,,8005550108,yes,\n\
        Abroad,,+442079460000,yes,\n\
        Other,other@example.com,3035550110,yes,\n\
        Held,,3035550112,yes,\n\
        Said no,,3035550113,yes,\n\
        Arch,,3035550114,yes,\n\
        Plain,,3035550115,yes,\n\
        Fills,fills@example.com,3035550116,yes,\n";
    let (page, result) = import_vouched(&t, csv, "update-empty").await;
    has(
        &page,
        &[
            "3 text consents to record, if you tick the box",
            "2 of the text consents are recorded only if you fill.",
            "2 unclear values in the consent column count as no consent.",
        ],
    );
    has(&result, &["3 text consents recorded"]);
    assert_eq!(
        t.sql_text(CONSENTS).await,
        "+13035550112 +13035550115 +13035550116 +13035550101"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(text_consent_note, '; ') FROM contacts WHERE id IN (2, 3)")
            .await,
        "At the counter; Rang to say no"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wide_file_is_read_and_its_other_columns_are_listed() {
    let t = setup().await;
    let more =
        |cell: &dyn Fn(usize) -> String, n: usize| (0..n).map(cell).collect::<Vec<_>>().join(",");
    let head = more(&|i| format!("Custom {i}"), 197);
    let row = more(&|i| format!("value {i}"), 197);
    let csv = format!("Email,{head},Tags,Do not contact\nada@example.com,{row},vip,x\n");
    let page = previewed(&t, &csv).await;
    has(
        &page,
        &[
            "1 new contact",
            "Show 197 columns not imported",
            "Custom 0, Custom 1,",
            "Custom 196",
        ],
    );
    import_csv(&t, &csv).await;
    assert_eq!(t.sql_text(TAGS).await, "1 vip");
    assert_eq!(t.sql_text(OUT_ADDRESSES).await, "email ada@example.com");
    let page = previewed(&t, &format!("Extra,{csv}")).await;
    has(&page, &["This CSV file has too many columns."]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_moves_tags_opt_outs_and_consent_to_another_highwest() {
    let from = setup().await;
    from.sql(
        "INSERT INTO contacts (first_name, email, phone, source, text_consent, text_consent_note, text_consent_phone, text_consent_at, created_at, updated_at) VALUES
           ('Yes', 'yes@example.com', '+13035550101', 'manual', 'yes', 'Form', '+13035550101', 1, 1, 1),
           ('Old number', 'old@example.com', '+13035550102', 'manual', 'yes', 'Form', '+13035550199', 1, 1, 1),
           ('Out', 'out@example.com', '+13035550103', 'manual', 'yes', 'Form', '+13035550103', 1, 1, 1),
           ('Email out', 'mail@example.com', NULL, 'manual', 'none', NULL, NULL, NULL, 1, 1),
           ('Back in', 'in@example.com', '+13035550104', 'manual', 'none', NULL, NULL, NULL, 1, 1);
         INSERT INTO contact_tags (contact_id, tag) VALUES (1, '=sum'), (1, 'vip'), (4, 'big spender');
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES
           ('text', '+13035550103', 'out', 'keyword', 1, 1), ('email', 'mail@example.com', 'out', 'unsubscribe', 1, 1),
           ('text', '+13035550104', 'in', 'keyword', 1, 1)",
    )
    .await;
    let csv = export_as_admin(&from).await;
    assert!(csv.contains(",\"'=sum, vip\","), "{csv}");
    let to = setup().await;
    let (page, result) = import_vouched(&to, &csv, "skip").await;
    assert!(!page.contains("unclear"), "{page}");
    has(
        &result,
        &[
            "5 contacts added",
            "0 rows skipped",
            "3 tags added",
            "1 email opt-out recorded",
            "1 text opt-out recorded",
            "1 text consent recorded",
        ],
    );
    assert_eq!(to.sql_text(TAGS).await, from.sql_text(TAGS).await);
    assert_eq!(
        to.sql_text(OUT_ADDRESSES).await,
        from.sql_text(OUT_ADDRESSES).await
    );
    assert_eq!(to.sql_text(CONSENTS).await, "+13035550101");
}

/// The largest file, in time, memory and how long anyone else waits for the database.
/// Release build only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_import_the_largest_file() {
    let t = setup().await;
    let mut csv =
        String::from("first_name,last_name,email,phone,tags,DND SMS,Text consent,Notes\n");
    for i in 0..50_000 {
        csv.push_str(&format!(
            "Bench{i},Person,bench{i}@example.com,303{:07},\"bench, t{}\",{},yes,padding for a wide file 123\n",
            2_000_000 + i,
            i % 9,
            if i % 7 == 0 { "yes" } else { "" }
        ));
    }
    assert!(csv.len() < 5_000_000, "{} bytes", csv.len());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe = tokio::spawn({
        let (db, stop) = (t.db.clone(), stop.clone());
        async move {
            let mut longest = std::time::Duration::ZERO;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let asked = std::time::Instant::now();
                db.call(|_| Ok(())).await.unwrap();
                longest = longest.max(asked.elapsed());
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            longest
        }
    });
    let start = std::time::Instant::now();
    let (_, result) = import_vouched(&t, &csv, "skip").await;
    // A slow machine is told "Still importing" after 20 seconds, and the import goes on.
    let slow = result.contains("Still importing");
    while slow
        && t.sql_i64("SELECT count(*) FROM activity WHERE action = 'imported contacts'")
            .await
            == 0
        && start.elapsed().as_secs() < 120
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let elapsed = start.elapsed();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let longest = probe.await.unwrap();
    if !slow {
        has(&result, &["50000 contacts added", "text opt-outs recorded"]);
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 50_000);
    println!(
        "BENCH import 50,000 rows, {} bytes: {} ms, longest database wait {} ms, peak RSS {} bytes",
        csv.len(),
        elapsed.as_millis(),
        longest.as_millis(),
        peak_rss_bytes()
    );
    assert!(longest.as_millis() < 500, "{longest:?}");
}

pub(super) fn every_table_dump(
    c: &rusqlite::Connection,
) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
    let tables: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut out = std::collections::BTreeMap::new();
    for table in tables {
        let quoted = table.replace('"', "\"\"");
        let mut st = c.prepare(&format!("SELECT * FROM \"{quoted}\"")).unwrap();
        let columns = st.column_count();
        let mut rows = Vec::new();
        let mut q = st.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let mut row = Vec::new();
            for i in 0..columns {
                row.push(format!(
                    "{:?}",
                    r.get::<_, rusqlite::types::Value>(i).unwrap()
                ));
            }
            rows.push(row);
        }
        rows.sort();
        out.insert(table, rows);
    }
    out
}

/// The previous-release database fixture H11 carries forward: schema and rows at `5ec4297`,
/// opened by this binary with every row of every table intact. `scripts/build-h10-fixture.sh`
/// rebuilds the fixture from that commit. Later migrations only add: every row of every old table
/// is kept exactly, and the tables they add start empty.
#[test]
fn the_h10_database_fixture_opens_with_every_table_intact() {
    let dir = tmpdir();
    let before_path = dir.join("before.db");
    let path = dir.join("highwest.db");
    let fixture = include_bytes!("../fixtures/h10-highwest.db");
    std::fs::write(&before_path, fixture).unwrap();
    std::fs::write(&path, fixture).unwrap();
    let before_c = rusqlite::Connection::open(&before_path).unwrap();
    let before = every_table_dump(&before_c);
    drop(before_c);
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let activity_mismatch: i64 = c
        .query_row(
            "WITH exact AS (
               SELECT contact_id, activity_at, message_id FROM (
                 SELECT contact_id, coalesce(sent_at, created_at) AS activity_at, id AS message_id,
                        row_number() OVER (
                          PARTITION BY contact_id
                          ORDER BY coalesce(sent_at, created_at) DESC, id DESC
                        ) AS row_no
                 FROM messages
                 WHERE contact_id IS NOT NULL AND state != 'discarded'
               ) WHERE row_no = 1
             )
             , filled AS (SELECT contact_id, activity_at, message_id, inbound_id, reply_id FROM conversation_activity),
             wanted AS (
               SELECT e.*,
                      coalesce((SELECT max(id) FROM messages m WHERE m.contact_id = e.contact_id AND direction = 'in'
                                AND state = 'received' AND coalesce(flag, '') != 'stop'), 0),
                      coalesce((SELECT max(id) FROM messages m WHERE m.contact_id = e.contact_id AND direction = 'in'
                                AND state = 'received' AND handled_at IS NULL
                                AND NOT (coalesce(flag, '') = 'asked_stop' AND flag_done_at IS NULL)), 0)
               FROM exact e
             )
             SELECT (SELECT count(*) FROM (SELECT * FROM wanted EXCEPT SELECT * FROM filled))
                  + (SELECT count(*) FROM (SELECT * FROM filled EXCEPT SELECT * FROM wanted))",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        activity_mismatch, 0,
        "conversation activity backfill differs"
    );
    let mut after = every_table_dump(&c);
    for table in [
        "photos",
        "photo_links",
        "phones",
        "phone_news",
        "phone_notices",
        "booking_notices",
        "booking_type_people",
        "booking_types",
        "bookings",
        "calendar_people",
        "hours",
        "conversation_reads",
        "webhook_deliveries",
        "webhooks",
        "conversation_readers",
        "conversation_unread",
        "api_keys",
        "cx_calls",
        "cx_knowledge",
        "cx_model",
        "cx_settings",
        "cx_threads",
        "cx_turns",
        "api_idempotency",
        "step_asks",
        "step_jobs",
        "step_secrets",
        "web_sends",
        "workflow_examples",
        "workflow_hooks",
        "workflow_moves",
        "hook_posts",
        "hook_reviews",
        "google_connections",
        "google_states",
        "oauth_clients",
        "oauth_codes",
        "people",
        "team_alerts",
        "sign_in_links",
        "sessions",
        "visit_tokens",
        "group_messages",
        "group_people",
        "clients",
        "moves",
        "moved",
        "move_consents",
    ] {
        assert_eq!(after.remove(table), Some(Vec::new()), "{table}");
    }
    after
        .remove("conversation_activity")
        .expect("migration creates conversation_activity");
    // 0060 adds two empty tables, and to each form the custom fields it shows: none on an old one.
    assert!(after.remove("custom_fields").unwrap().is_empty());
    assert!(after.remove("contact_fields").unwrap().is_empty());
    // 0020 appends one to forms.
    for row in after.get_mut("forms").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Text(\"{}\")"));
        assert_eq!(row.pop().as_deref(), Some("Null"));
    }
    // 0016 appends four columns to messages, 0018 three, 0023 one, 0037 four, 0041 one, 0047 one,
    // 0048 one, 0059 one, 0064 one, 0069 two and 0075 one, empty on every old row.
    for row in after.get_mut("messages").unwrap() {
        let added = row.split_off(row.len() - 20);
        assert!(added.iter().all(|v| v == "Null"), "{added:?}");
    }
    // 0061 numbers the staff and appends three columns for a mobile number nobody has saved.
    for (n, row) in after.get_mut("staff").unwrap().iter_mut().enumerate() {
        let added = row.split_off(row.len() - 4);
        assert_eq!(added[0], format!("Integer({})", n + 1));
        assert!(added[1..].iter().all(|v| v == "Null"), "{added:?}");
    }
    // 0062 appends a description to tasks, empty on an old one.
    for row in after.get_mut("tasks").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Text(\"\")"));
    }
    // 0045 appends a count of hard changes to agent calls, none on an old one.
    for row in after.get_mut("agent_calls").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Integer(0)"));
    }
    // 0037 appends two booking columns to runs, 0044 one and 0059 one.
    for row in after.get_mut("runs").unwrap() {
        let added = row.split_off(row.len() - 4);
        assert!(added.iter().all(|v| v == "Null"), "{added:?}");
    }
    // 0066 appends when a workflow was deleted, paused and resumed, empty on every old one.
    for row in after.get_mut("workflows").unwrap() {
        let added = row.split_off(row.len() - 3);
        assert!(added.iter().all(|v| v == "Null"), "{added:?}");
    }
    // 0054 adds the missed-call starter after the review request.
    let missed = after.get_mut("workflows").unwrap().pop().unwrap();
    assert_eq!(
        missed[1..3],
        ["Text(\"Text back missed calls\")", "Text(\"off\")"]
    );
    // 0052 adds the starter review request after the reminder.
    let review = after.get_mut("workflows").unwrap().pop().unwrap();
    assert_eq!(review[1..3], ["Text(\"Review request\")", "Text(\"off\")"]);
    // 0037 adds one workflow, the starter reminder, after the old ones.
    let reminder = after.get_mut("workflows").unwrap().pop().unwrap();
    assert_eq!(
        reminder[1..3],
        ["Text(\"Booking reminder\")", "Text(\"off\")"]
    );
    for row in after.get_mut("sqlite_sequence").unwrap() {
        if row[0] == "Text(\"workflows\")" {
            assert_eq!(
                std::mem::replace(&mut row[1], "Integer(3)".into()),
                "Integer(6)"
            );
        }
    }
    // 0026 appends the output followed and 0036 the saved values; no old step recorded either.
    for row in after.get_mut("run_steps").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Null"));
        assert_eq!(row.pop().as_deref(), Some("Null"));
    }
    // 0051 adds an empty table of daily starts.
    assert!(after.remove("daily_fires").unwrap().is_empty());
    // 0052 adds an empty table of booking ends.
    assert!(after.remove("booking_ends").unwrap().is_empty());
    // 0058 adds empty tables of voice calls and their turns.
    assert!(after.remove("voice_calls").unwrap().is_empty());
    assert!(after.remove("voice_turns").unwrap().is_empty());
    // 0080 adds an empty table of saved contact lists.
    assert!(after.remove("contact_lists").unwrap().is_empty());
    // 0079 adds the first pipeline and puts every stage in it.
    assert_eq!(after.remove("pipelines").unwrap().len(), 1);
    for row in after.get_mut("stages").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Integer(1)"));
    }
    after
        .get_mut("sqlite_sequence")
        .unwrap()
        .retain(|row| row[0] != "Text(\"pipelines\")");
    assert_eq!(before, after, "migration changed a row");
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version as usize, db::MIGRATIONS.len());
    assert_eq!(
        c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    for table in [
        "contacts",
        "seen_statements",
        "staff",
        "contact_tags",
        "notes",
        "opt_outs",
        "activity",
        "stages",
        "deals",
        "events",
        "settings",
        "tasks",
        "workflows",
        "workflow_versions",
        "runs",
        "run_steps",
        "forms",
        "form_consents",
        "inbox_items",
        "inbox_state",
        "submissions",
        "unsubscribe_tokens",
        "messages",
        "connections",
        "seen_hook_tokens",
        "agents",
        "agent_calls",
    ] {
        let n: i64 = c
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert!(n > 0, "{table} is empty");
    }
    let kept: String = c
        .query_row(
            "SELECT first_name || ' ' || company || ' ' || source FROM contacts WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, "Ada Lane Bakery manual");
    let search: i64 = c
        .query_row(
            "SELECT count(*) FROM contacts_fts WHERE contacts_fts MATCH 'lane'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(search, 1, "the FTS row did not survive");
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM tasks WHERE due_date = '2030-01-02'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1,
        "the migrated task date did not survive"
    );
}

fn peak_rss_bytes() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
        })
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0)
        * 1024
}

fn import_bench_csv(count: usize) -> String {
    let mut csv = String::from("first_name,last_name,email,phone,company,tags\n");
    for i in 0..count {
        csv.push_str(&format!(
            "Bench{i},Person{i},bench{i}@example.com,+1415555{:04},Bench Co {i},bench\n",
            i % 10_000,
            i = i
        ));
    }
    csv
}

/// H11 2.1 import scale and memory, release build only:
/// `scripts/bench.sh` runs every ignored bench single-threaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_import_10000_rows() {
    let t = setup().await;
    let csv = import_bench_csv(10_000);
    assert!(csv.len() < 1_000_000, "bench csv is over the limit");
    let start = std::time::Instant::now();
    let (status, result) = import_csv(&t, &csv).await;
    let elapsed = start.elapsed();
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE source = 'import'")
            .await,
        10_000
    );
    println!(
        "BENCH import 10,000 contacts (preview plus commit): {} ms, peak RSS {} bytes",
        elapsed.as_millis(),
        peak_rss_bytes()
    );
    assert!(elapsed.as_secs() < 20, "10,000-row import took {elapsed:?}");
    assert!(
        peak_rss_bytes() < 40 * 1024 * 1024,
        "working memory {} bytes",
        peak_rss_bytes()
    );
}

/// H11 2.1 export scale and memory, release build only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_export_10000_contacts() {
    let t = setup().await;
    t.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
         INSERT INTO contacts (first_name, last_name, email, phone, company, source, created_at, updated_at)
         SELECT 'Export' || i, 'Person' || i, 'export' || i || '@example.com', '+1415555' || printf('%04d', i % 10000), 'Export Co ' || i, 'manual', 1, 1 FROM n;
         INSERT INTO contact_tags (contact_id, tag)
         SELECT id, 'bench' FROM contacts WHERE first_name LIKE 'Export%'",
    )
    .await;
    let admin = t.person("admin");
    let start = std::time::Instant::now();
    let (status, _, csv) = t
        .post_form(
            "/settings/import-export/export",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    let elapsed = start.elapsed();
    assert_eq!(status, StatusCode::OK);
    let bytes = csv.as_bytes();
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 10_000);
    assert!(bytes.len() > 100_000, "{} bytes", bytes.len());
    println!(
        "BENCH export 10,000 contacts: {} ms, {} CSV bytes, peak RSS {} bytes",
        elapsed.as_millis(),
        bytes.len(),
        peak_rss_bytes()
    );
    assert!(
        elapsed.as_secs() < 20,
        "10,000-contact export took {elapsed:?}"
    );
    assert!(
        peak_rss_bytes() < 40 * 1024 * 1024,
        "working memory {} bytes",
        peak_rss_bytes()
    );
}

// ---- H11 review (Opus) ------------------------------------------------------------------------

pub(super) async fn export_as_admin(t: &T) -> String {
    let (status, _, csv) = t
        .post_form(
            "/settings/import-export/export",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{csv}");
    csv
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_formula_after_leading_spaces_or_quotes_exports_inert() {
    let t = setup().await;
    let now = highwest::now_ms();
    t.db.call(move |c| {
        let n = db::NewContact {
            first_name: " =1+2".into(),
            last_name: "\"=1+2".into(),
            email: Some("spaces@example.com".into()),
            phone: None,
            company: "\u{a0}@SUM(A1)".into(),
        };
        db::insert_contact(c, &n, None, "manual", &db::Origin::of(ADMIN), now)?;
        Ok(())
    })
    .await
    .unwrap();
    let csv = export_as_admin(&t).await;
    let row = csv.lines().nth(1).unwrap();
    assert!(row.contains("' =1+2"), "{row}");
    assert!(row.contains("\"'\"\"=1+2\""), "{row}");
    assert!(row.contains("'\u{a0}@SUM(A1)"), "{row}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_an_export_imports_back_without_skipping_or_changing_rows() {
    let t = setup().await;
    let now = highwest::now_ms();
    let id =
        t.db.call(move |c| {
            let n = db::NewContact {
                first_name: "-Dash".into(),
                last_name: "Lane".into(),
                email: Some("dash@example.com".into()),
                phone: Some("+14155550123".into()),
                company: "=Co".into(),
            };
            let db::Added::Yes(id) =
                db::insert_contact(c, &n, None, "manual", &db::Origin::of(ADMIN), now)?
            else {
                panic!("contact not inserted");
            };
            Ok(id)
        })
        .await
        .unwrap();
    let csv = export_as_admin(&t).await;
    // As it reads, with no apostrophe, and it comes back as the same number below.
    assert!(csv.contains(",(415) 555-0123,"), "{csv}");
    let (status, result) = import_csv(&t, &csv).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result.contains("0 rows skipped"), "{result}");
    let row = contact_row(&t, id).await;
    assert_eq!(
        (
            row.0.as_str(),
            row.1.as_str(),
            row.3.as_str(),
            row.4.as_str()
        ),
        ("-Dash", "Lane", "+14155550123", "=Co"),
        "the export's inert prefix came back as part of the contact"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_wide_data_row_is_refused_whole() {
    let t = setup().await;
    let mut csv = String::from("email\nfirst@example.com\nsecond@example.com");
    csv.push_str(&",".repeat(10_000));
    csv.push('\n');
    let (status, _, page) = t
        .post_csv(
            "/settings/import-export/preview",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("This CSV file has too many columns."),
        "{page}"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

fn person_named(t: &T, role: &str, email: &str) -> String {
    let mut claims = person_claims(role);
    claims["sub"] = json!(email);
    claims["email"] = json!(email);
    claims["jti"] = json!(format!("person-{email}"));
    sign(&t.key, head("bw-person+jwt"), claims)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_only_the_admin_who_staged_an_import_can_commit_it() {
    let t = setup().await;
    let first = person_named(&t, "admin", "first-admin@example.com");
    let second = person_named(&t, "admin", "second-admin@example.com");
    let csv = b"email\none@example.com\n";
    let (status, _, preview) = t
        .post_csv(
            "/settings/import-export/preview",
            &first,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let id = hidden_import(&preview);
    let (status, _, page) = t
        .post_form(
            "/settings/import-export/import",
            &second,
            Some(ISS),
            Some("same-origin"),
            &form_body(&[("import", &id), ("matches", "update-empty")]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page.contains("That import is no longer ready. Choose the file again."),
        "{page}"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts").await,
        0,
        "a second admin committed the staged import"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_the_empty_contacts_import_link_shows_for_an_admin_only() {
    let t = setup().await;
    for role in ["viewer", "member"] {
        let (status, _, page) = t.get("/contacts", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("No contacts yet"), "{role}: {page}");
        assert!(
            !page.contains("href=\"/settings/import-export\""),
            "{role} sees the Import link: {page}"
        );
    }
    let (status, _, page) = t.get("/contacts", Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("href=\"/settings/import-export\""),
        "admin does not see the Import link: {page}"
    );
}

/// hw.js reads a posted form's answer as the next page, which showed the file as text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_is_left_to_the_browser_so_it_downloads() {
    let t = setup().await;
    let (_, _, page) = t
        .get("/settings/import-export", Some(&t.person("admin")))
        .await;
    assert!(page.contains("action=\"/settings/import-export/export\" data-native"));
    assert!(include_str!("../../assets/hw.js").contains("form.dataset.native !== undefined"));
}

/// Typed numbers are stored in one form, so a row can now meet a contact by phone however the file
/// writes the number. Meeting them changes nothing about that number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_matched_by_phone_never_changes_the_phone_consent_or_opt_out() {
    let t = setup().await;
    t.sql(
        "INSERT INTO contacts (first_name, phone, source, text_consent, text_consent_phone, text_consent_at, text_consent_note, created_at, updated_at)
           VALUES ('Ada', '+13035550142', 'manual', 'yes', '+13035550142', 1000, 'At the counter', 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
           VALUES ('text', '+13035550142', 'out', 'keyword', 2000, 2000)",
    )
    .await;
    let kept = "SELECT concat_ws('|', phone, text_consent, text_consent_phone, text_consent_at, text_consent_note,
            (SELECT group_concat(concat_ws(' ', channel, address, state, source, event_at, created_at)) FROM opt_outs))
         FROM contacts WHERE id = 1";
    let before = t.sql_text(kept).await;
    for (n, spelling) in [
        "(303) 555-0142",
        "303-555-0142",
        "303.555.0142",
        "303 555 0142",
        "3035550142",
        "1 (303) 555-0142",
        "1-303-555-0142",
        "+1 303 555 0142",
        "+13035550142",
        "'+13035550142",
        "\u{202a}(303)\u{a0}555-0142\u{202c}",
    ]
    .iter()
    .enumerate()
    {
        // A first name emptied each time shows the row did meet the contact, and only the empty
        // field is filled.
        t.sql("UPDATE contacts SET first_name = '' WHERE id = 1")
            .await;
        let (status, page) =
            import_csv(&t, &format!("first_name,phone\nAda{n},{spelling}\n")).await;
        assert_eq!(status, StatusCode::OK, "{spelling:?}: {page}");
        assert!(page.contains("1 contact updated"), "{spelling:?}: {page}");
        assert_eq!(
            t.sql_text("SELECT group_concat(first_name) FROM contacts")
                .await,
            format!("Ada{n}"),
            "{spelling:?}"
        );
        assert_eq!(t.sql_text(kept).await, before, "{spelling:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_list_in_the_preview_starts_closed_and_the_result_shows_it() {
    let t = setup().await;
    let admin = t.person("admin");
    for (bad, folded) in [(5, false), (6, true)] {
        let mut csv = "first_name,email\nNew,new@example.com\n".to_owned();
        for n in 0..bad {
            csv.push_str(&format!("Bad{n},broken-{n}\n"));
        }
        let (status, _, preview) = t
            .post_csv(
                "/settings/import-export/preview",
                &admin,
                Some(ISS),
                Some("same-origin"),
                "contacts.csv",
                csv.as_bytes(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview.contains("Show 6 skipped rows"), folded, "{preview}");
        assert_eq!(preview.contains("<details class=\"reveal\">"), folded);
        assert!(preview.contains("Bad0"), "{preview}");
        if folded {
            let id = hidden_import(&preview);
            let (status, _, result) = t
                .post_form(
                    "/settings/import-export/import",
                    &admin,
                    Some(ISS),
                    Some("same-origin"),
                    &form_body(&[("import", &id)]),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            assert!(result.contains("Bad0"), "{result}");
            assert!(!result.contains("Show 6 skipped rows"), "{result}");
        }
    }
}
