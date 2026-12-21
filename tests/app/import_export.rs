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

fn hidden_import(page: &str) -> String {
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
            &form_body(&[("import", &id), ("matches", choice)]),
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
            vec![b'a'; 1_000_001],
            "This file is over 1 MB. Split it into smaller CSV files.",
        ),
        // Past what the server reads at all: the same words, not "can't be read".
        (
            "contacts.csv",
            vec![b'a'; 3_000_000],
            "This file is over 1 MB. Split it into smaller CSV files.",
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

fn contact_added_email_then_text() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": "b" },
        "b": { "type": "send_text", "body": "Hello", "next": null } } })
}

async fn connect_both_channels(t: &T, now: i64) {
    t.db.call(move |c| {
        c.execute(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
             VALUES ('email', 'mailgun', 'eeeeeeeeeeeeeeeeeeeeee', '{}', x'00', 'connected', 'person:admin@example.com', ?1, ?1)",
            [now],
        )?;
        c.execute(
            "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
             VALUES ('text', 'twilio', 'tttttttttttttttttttttt', '{}', x'00', 'connected', 'person:admin@example.com', ?1, ?1)",
            [now],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thousand_row_import_makes_workflow_sends_wait_for_a_person_inside_the_burst_bound() {
    let t = setup().await;
    let now = highwest::now_ms();
    connect_both_channels(&t, now).await;
    t.live_workflow(contact_added_email_then_text()).await;

    let mut csv = String::from("first_name,last_name,email,phone,company\n");
    for i in 0..1000 {
        csv.push_str(&format!(
            "Imported,Person{i},import{i}@example.com,+12025{i:06},A longer company name\n"
        ));
    }
    assert!(csv.len() < 1_000_000);
    let (status, result) = import_csv(&t, &csv).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result.contains("1000 contacts added"), "{result}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE source = 'import'")
            .await,
        1000
    );
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM contacts WHERE source = 'import' AND text_consent != 'none'"
        )
        .await,
        0,
        "the import itself granted text consent"
    );

    // Read after the import, so its runs are due however long it took.
    let now = highwest::now_ms();

    // A person, after the import, can consent. This is what lets a text step reach its waiting
    // decision at all; the import itself has already been proven not to write this consent.
    t.sql(&format!(
        "UPDATE contacts SET text_consent = 'yes', text_consent_phone = phone, text_consent_at = {now} WHERE source = 'import'"
    ))
    .await;
    t.drain(now).await;

    let waiting = t
        .sql_i64(
            "SELECT count(*) FROM messages m JOIN runs r ON r.id = m.run_id JOIN events e ON e.id = r.event_id
             WHERE m.state = 'waiting' AND e.actor LIKE 'import:%'",
        )
        .await;
    assert_eq!(
        waiting, 30,
        "import-caused sends did not count toward the hourly burst bound"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state IN ('queued', 'sending', 'sent')")
            .await,
        0,
        "an import caused a message to go out"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state = 'waiting' AND channel = 'email'")
            .await,
        30
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM run_steps WHERE result = '{}'",
            highwest::send::FLOOD_SKIP
        ))
        .await,
        940,
        "both the email and the text down each skipped chain did not count toward the burst bound"
    );
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(today.contains("Caused by an import"), "{today}");

    // Approve one email exactly as a person does. The next step in the same chain is a text;
    // because the chain began at the import, that text waits too rather than going out.
    let message = t
        .sql_i64("SELECT min(id) FROM messages WHERE state = 'waiting' AND channel = 'email'")
        .await;
    let seen = t.seen(message).await;
    t.db.call(move |c| {
        highwest::send::approve(c, message, &seen, None, ADMIN, now + 1).map(|_| ())
    })
    .await
    .unwrap();
    t.drain(now + 1).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state = 'waiting' AND channel = 'text'")
            .await,
        1
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE channel = 'text' AND state IN ('queued', 'sending', 'sent')").await,
        0,
        "an import-caused text went out"
    );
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
        "hook_posts",
        "hook_reviews",
        "google_connections",
        "google_states",
        "oauth_clients",
        "oauth_codes",
        "people",
        "sign_in_links",
        "sessions",
    ] {
        assert_eq!(after.remove(table), Some(Vec::new()), "{table}");
    }
    after
        .remove("conversation_activity")
        .expect("migration creates conversation_activity");
    // 0020 appends one to forms.
    for row in after.get_mut("forms").unwrap() {
        assert_eq!(row.pop().as_deref(), Some("Null"));
    }
    // 0016 appends four columns to messages, 0018 three, 0023 one, 0037 four, 0041 one, 0047 one,
    // 0048 one and 0059 one, empty on every old row.
    for row in after.get_mut("messages").unwrap() {
        let added = row.split_off(row.len() - 16);
        assert!(added.iter().all(|v| v == "Null"), "{added:?}");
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

async fn export_as_admin(t: &T) -> String {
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
