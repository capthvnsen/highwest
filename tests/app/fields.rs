//! Custom fields on contacts: defining them, who may fill and overwrite them, and what of a value
//! reaches a message. Made-up people; nothing leaves this machine.

use super::*;
use highwest::fields;

pub(super) const TEXT: &str = "Roof leak at 5 High St\n\nSee https://alerts.example/1 & call back";

pub(super) async fn field(t: &T, name: &str, kind: &str, options: &str) {
    let (status, to) = t
        .sends(
            "/settings/fields",
            "admin",
            &[("name", name), ("kind", kind), ("options", options)],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{name}: {to}");
}

/// Alert subject, Alert text, Budget and Size.
pub(super) async fn some_fields(t: &T) {
    field(t, "Alert subject", "text", "").await;
    field(t, "Alert text", "long", "").await;
    field(t, "Budget", "number", "").await;
    field(t, "Size", "choice", "Small\nLarge").await;
}

/// The contact's values as "key=value (trusted)", by key.
async fn held(t: &T, contact: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(key || '=' || value || iif(trusted, ' (trusted)', ''), '; ' ORDER BY key), '')
         FROM contact_fields JOIN custom_fields ON id = field_id WHERE contact_id = {contact}"
    ))
    .await
}

/// What the timeline says changed, oldest first.
async fn changes(t: &T, contact: i64) -> String {
    t.sql_text(&format!(
        "SELECT coalesce(group_concat(actor || ' ' || action || ' ' || detail, '; ' ORDER BY id), '') FROM activity
         WHERE object = 'contact:{contact}' AND action IN ('edited contact', 'filled in details')"
    ))
    .await
}

async fn show_on_form(t: &T, form: i64, custom: Value) {
    t.sql(&format!(
        "UPDATE forms SET custom = '{custom}' WHERE id = {form}"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_adds_renames_archives_and_restores_a_field_and_its_key_and_values_stay() {
    let t = setup().await;
    some_fields(&t).await;
    let ada = t.named("ada@example.com", "Ada", T0).await;
    t.sends(
        &format!("/contacts/{ada}/fields"),
        "member",
        &[("field.size", "Large")],
    )
    .await;
    let page = t
        .page_post(
            "/settings/fields/4",
            "admin",
            "name=Roof+size&options=Small%0AMedium",
        )
        .await;
    assert_eq!(page.0, StatusCode::SEE_OTHER, "{}", page.1);
    let list = t.shown("/settings/fields", "admin").await;
    assert!(
        list.contains("Roof size") && list.contains("{field.size}"),
        "{list}"
    );
    // The choice taken off the list is still what the contact has, and saving keeps it.
    let contact = t.shown(&format!("/contacts/{ada}"), "member").await;
    assert!(contact.contains("value=\"Large\" selected"), "{contact}");
    let (status, _) = t
        .sends(
            &format!("/contacts/{ada}/fields"),
            "member",
            &[("field.size", "Large"), ("field.budget", "1,200")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        held(&t, ada).await,
        "budget=1200 (trusted); size=Large (trusted)"
    );

    t.page_post("/settings/fields/4/archive", "admin", "").await;
    let contact = t.shown(&format!("/contacts/{ada}"), "member").await;
    assert!(!contact.contains("Roof size"), "{contact}");
    assert!(held(&t, ada).await.contains("size=Large"));
    // An archived field's name isn't given to a second one.
    let (status, page) = t
        .sends(
            "/settings/fields",
            "admin",
            &[("name", "roof SIZE"), ("kind", "text")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("An archived field has that name."), "{page}");
    t.page_post("/settings/fields/4/restore", "admin", "").await;
    let contact = t.shown(&format!("/contacts/{ada}"), "member").await;
    assert!(contact.contains("Roof size"), "{contact}");

    for (name, kind, why) in [
        ("", "text", "Give the field a name."),
        ("budget", "text", "Another field has that name."),
        ("E-mail", "text", "Contacts already have a field like that."),
        (
            "Do not contact",
            "yesno",
            "Contacts already have a field like that.",
        ),
        ("Colour", "choice", "Write the choices"),
        ("Colour", "secret", "Pick what the field holds."),
    ] {
        let (status, page) = t
            .sends(
                "/settings/fields",
                "admin",
                &[("name", name), ("kind", kind)],
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(page.contains(why), "{name}: {page}");
    }
    for role in ["member", "viewer"] {
        for path in [
            "/settings/fields",
            "/settings/fields/1",
            "/settings/fields/1/archive",
        ] {
            assert_eq!(
                t.page_post(path, role, "name=X&kind=text").await.0,
                StatusCode::FORBIDDEN
            );
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM custom_fields").await, 4);
    // A second name that makes the same key gets a key of its own, and there is room for 100.
    field(&t, "Alert-subject", "text", "").await;
    assert_eq!(
        t.sql_text("SELECT key FROM custom_fields WHERE id = 5")
            .await,
        "alert_subject_2"
    );
    for n in 6..=fields::MAX {
        field(&t, &format!("Extra {n}"), "text", "").await;
    }
    let (status, page) = t
        .sends(
            "/settings/fields",
            "admin",
            &[("name", "One more"), ("kind", "text")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("room for 100 fields"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_edits_values_on_the_contact_and_a_wrong_one_saves_nothing() {
    let t = setup().await;
    let ada = t.named("ada@example.com", "Ada", T0).await;
    let contact = t.shown(&format!("/contacts/{ada}"), "member").await;
    assert!(!contact.contains("Custom fields"), "{contact}");
    some_fields(&t).await;
    let path = format!("/contacts/{ada}/fields");
    let (status, page) = t
        .sends(
            &path,
            "member",
            &[("field.alert_text", TEXT), ("field.budget", "lots")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Budget: Use a number"), "{page}");
    assert!(
        page.contains("value=\"lots\"") && page.contains("Roof leak at 5"),
        "{page}"
    );
    assert_eq!(held(&t, ada).await, "");

    let longest = "é".repeat(fields::LONG);
    for text in [longest.as_str(), TEXT] {
        let (status, page) = t
            .sends(&path, "member", &[("field.alert_text", text)])
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    assert_eq!(held(&t, ada).await, format!("alert_text={TEXT} (trusted)"));
    assert_eq!(
        changes(&t, ada).await,
        "person:member@example.com edited contact Alert text; person:member@example.com edited contact Alert text"
    );
    // A person may empty one; a viewer may not touch any.
    assert_eq!(
        t.sends(&path, "viewer", &[("field.alert_text", "")])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    t.sends(&path, "member", &[("field.alert_text", "")]).await;
    assert_eq!(held(&t, ada).await, "");
    assert_eq!(
        t.sends("/contacts/999/fields", "member", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_fills_a_new_contact_and_only_blanks_on_one_already_there() {
    let t = setup().await;
    some_fields(&t).await;
    let (form, key) = t.form_at("Quote").await;
    let (status, page) = t
        .sends(
            &format!("/settings/forms/{form}"),
            "admin",
            &[
                ("name", "Quote"),
                ("field_email", "required"),
                ("field_field.alert_text", "optional"),
                ("field_field.budget", "required"),
                ("field_field.size", "optional"),
                ("enabled", "yes"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let snippet = t
        .shown(&format!("/settings/forms/{form}/snippet"), "admin")
        .await;
    assert!(
        snippet.contains(
            "name=&quot;field.budget&quot; type=&quot;number&quot; step=&quot;any&quot; required"
        ),
        "{snippet}"
    );
    assert!(
        snippet.contains("&lt;option value=&quot;Large&quot;&gt;"),
        "{snippet}"
    );

    let mut s = Strangers::new();
    let new = s.form(
        &key,
        highwest::now_ms(),
        &[
            ("email", "bo@example.com"),
            ("field.budget", "about 500"),
            ("field.size", "large"),
            ("field.alert_text", "One\nTwo"),
            // Not on this form, so not read.
            ("field.alert_subject", "Sneaky"),
        ],
    );
    s.arrive(&t).await;
    assert_eq!(s.outcome(&new), "created");
    let bo = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'bo@example.com'")
        .await;
    assert_eq!(held(&t, bo).await, "alert_text=One\nTwo; size=Large");
    assert_eq!(
        t.sql_text("SELECT body FROM notes").await,
        "Budget as typed, not saved: about 500"
    );
    let page = t.shown(&format!("/contacts/{bo}"), "member").await;
    assert!(page.contains("<dt>Budget</dt><dd>about 500</dd>"), "{page}");

    // Anyone can type a customer's email.
    let ada = t.named("ada@example.com", "Ada", T0).await;
    t.sends(
        &format!("/contacts/{ada}/fields"),
        "member",
        &[("field.size", "Small")],
    )
    .await;
    let again = s.form(
        &key,
        highwest::now_ms(),
        &[
            ("email", "ada@example.com"),
            ("field.budget", "900"),
            ("field.size", "Large"),
        ],
    );
    s.arrive(&t).await;
    assert_eq!(s.outcome(&again), "filled");
    assert_eq!(held(&t, ada).await, "budget=900; size=Small (trusted)");
    assert!(
        changes(&t, ada)
            .await
            .ends_with(&format!("form:{form} filled in details Budget")),
        "{}",
        changes(&t, ada).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_a_person_settles_later_keep_their_custom_fields() {
    let t = setup().await;
    some_fields(&t).await;
    let (form, key) = t.form_at("Quote").await;
    show_on_form(&t, form, json!({ "budget": "optional" })).await;
    let mut s = Strangers::new();
    // An address with a letter from another alphabet waits for a person.
    let odd = s.form(
        &key,
        highwest::now_ms(),
        &[
            ("email", "ad\u{0430}@example.com"),
            ("phone", "303 555 0142"),
            ("field.budget", "75"),
        ],
    );
    s.arrive(&t).await;
    assert_eq!(s.outcome(&odd), "needs_review");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contact_fields").await, 0);
    let id = t.sql_i64("SELECT max(id) FROM submissions").await;
    let (status, page) = t
        .sends(
            &format!("/today/answers/{id}"),
            "member",
            &[("choice", "new")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let made = t.sql_i64("SELECT max(id) FROM contacts").await;
    assert_eq!(
        held(&t, made).await,
        "budget=75",
        "still a stranger's words"
    );
}

/// Sends the alert workflow's email for a contact tagged by `actor` and gives its subject and text.
async fn alerted(t: &T, contact: i64) -> (String, String) {
    let now = highwest::now_ms() + 1_000;
    t.sql(&format!(
        "DELETE FROM contact_tags WHERE contact_id = {contact}"
    ))
    .await;
    t.tag_at(contact, "alert", ADMIN, now).await;
    t.drain(now).await;
    let newest = "FROM messages WHERE direction = 'out' ORDER BY id DESC LIMIT 1";
    (
        t.sql_text(&format!("SELECT subject {newest}")).await,
        t.sql_text(&format!("SELECT body {newest}")).await,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_and_line_breaks_reach_a_message_only_from_a_person_or_a_hand_made_key() {
    let (t, _fake) = mail_setup().await;
    some_fields(&t).await;
    t.live_workflow(mailer(
        "alert",
        "{field.alert_subject}",
        "Hi {first_name}. {field.alert_text}",
    ))
    .await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let (key, id) = t.key("Alerts", true, false).await;
    let patch = |text: &str| {
        json!({ "contactId": ada, "patch": { "fields": {
            "alert_subject": "Leak\r\nBcc: x@example.com", "alert_text": text } } })
    };

    let (status, out) = t.v1(&key, "update_contact", patch(TEXT)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        out["contact"]["untrusted"]["fields"]["alert_text"], TEXT,
        "{out}"
    );
    let (subject, body) = alerted(&t, ada).await;
    assert!(
        !subject.contains(['\r', '\n']) && subject.starts_with("Leak"),
        "{subject}"
    );
    assert_eq!(body, format!("Hi Ada. {TEXT}"));

    // One pass: a value that spells a merge field stays as it was written.
    t.v1(
        &key,
        "update_contact",
        patch("{first_name} {field.alert_subject}"),
    )
    .await;
    assert_eq!(
        alerted(&t, ada).await.1,
        "Hi Ada. {first_name} {field.alert_subject}"
    );

    // The same key, were it made for an agent or an app, may pass on a stranger's words.
    for column in ["for_agent = 'a1'", "oauth_client = 'c1'"] {
        t.sql(&format!(
            "PRAGMA foreign_keys = OFF; PRAGMA ignore_check_constraints = ON;
             UPDATE api_keys SET for_agent = NULL, oauth_client = NULL WHERE id = '{id}';
             UPDATE api_keys SET {column} WHERE id = '{id}';"
        ))
        .await;
        let actor = format!("agent:{id}:");
        let trusted =
            t.db.call(move |c| fields::trusted(c, &actor))
                .await
                .unwrap();
        assert!(!trusted, "{column}");
    }

    // From a form, a link takes the value with it and line breaks go.
    let (form, form_key) = t.form_at("Quote").await;
    show_on_form(&t, form, json!({ "alert_text": "optional" })).await;
    let mut s = Strangers::new();
    for (email, text) in [("bo@example.com", TEXT), ("cy@example.com", "One\nTwo")] {
        s.form(
            &form_key,
            highwest::now_ms(),
            &[("email", email), ("field.alert_text", text)],
        );
    }
    s.arrive(&t).await;
    let who = |email: &str| format!("SELECT id FROM contacts WHERE email = '{email}'");
    let bo = t.sql_i64(&who("bo@example.com")).await;
    let cy = t.sql_i64(&who("cy@example.com")).await;
    let body = alerted(&t, bo).await.1;
    assert!(!body.contains("alerts.example"), "{body}");
    let body = alerted(&t, cy).await.1;
    assert!(body.contains("One") && !body.contains('\n'), "{body}");
    // Once a person has read it and saved it changed, it is theirs.
    t.sends(
        &format!("/contacts/{bo}/fields"),
        "member",
        &[("field.alert_text", "Go to\nalerts.example")],
    )
    .await;
    assert!(alerted(&t, bo).await.1.contains("Go to\nalerts.example"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_reads_sets_and_lists_fields_but_never_empties_one() {
    let t = setup().await;
    some_fields(&t).await;
    field(&t, "Repeat customer", "yesno", "").await;
    let (key, id) = t.key("Alerts", true, false).await;
    let (_, out) = t
        .v1(&key, "list_fields", json!({ "limit": 2, "cursor": 2 }))
        .await;
    assert_eq!(
        out["fields"],
        json!([
            { "key": "budget", "type": "number", "untrusted": { "name": "Budget", "options": [] } },
            { "key": "size", "type": "choice", "untrusted": { "name": "Size", "options": ["Small", "Large"] } },
        ]),
        "{out}"
    );
    assert_eq!(out["next"], 4);
    let (status, out) = t
        .v1(
            &key,
            "add_contact",
            json!({ "email": "bo@example.com", "fields": { "budget": 12.5, "repeat_customer": true } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let bo = out["contact"]["id"].as_i64().unwrap();
    let view = json!({ "contactId": bo });
    let (_, out) = t.v1(&key, "view_contact", view).await;
    assert_eq!(
        out["contact"]["untrusted"]["fields"],
        json!({ "budget": "12.5", "repeat_customer": "yes" })
    );

    let before = t.records().await;
    for (fields, status, error) in [
        (json!({ "budget": "" }), 403, "not_allowed"),
        (json!({ "colour": "red" }), 422, "bad_input"),
        (json!({ "size": "Huge" }), 422, "bad_input"),
        (json!({ "size": ["Small"] }), 422, "bad_input"),
        (json!("budget"), 422, "bad_input"),
    ] {
        let patch = json!({ "contactId": bo, "patch": { "company": "Lane", "fields": fields } });
        let (got, out) = t.v1(&key, "update_contact", patch).await;
        assert_eq!(
            (got.as_u16(), out["error"].as_str()),
            (status, Some(error)),
            "{out}"
        );
    }
    assert_eq!(
        t.records().await,
        before,
        "a refused change changed something"
    );
    let patch = json!({ "contactId": bo, "patch": { "fields": { "budget": 20 } } });
    assert_eq!(t.v1(&key, "update_contact", patch).await.0, StatusCode::OK);
    assert!(
        changes(&t, bo)
            .await
            .ends_with(&format!("agent:{id}: edited contact Budget: 12.5 → 20")),
        "{}",
        changes(&t, bo).await
    );
    // A long value written over is kept whole, for a person to put back.
    let long = "word ".repeat(400);
    for text in [long.as_str(), "short"] {
        let patch = json!({ "contactId": bo, "patch": { "fields": { "alert_text": text } } });
        assert_eq!(t.v1(&key, "update_contact", patch).await.0, StatusCode::OK);
    }
    assert!(
        t.sql_text("SELECT body FROM notes")
            .await
            .contains(long.trim())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_imports_back_the_same_and_an_import_fills_only_blanks() {
    let t = setup().await;
    some_fields(&t).await;
    let ada = t.named("ada@example.com", "Ada", T0).await;
    t.sends(
        &format!("/contacts/{ada}/fields"),
        "member",
        &[
            ("field.alert_subject", "=Leak, \"urgent\""),
            ("field.alert_text", TEXT),
            ("field.budget", "-3"),
            ("field.size", "Small"),
        ],
    )
    .await;
    let (status, csv) = t
        .page_post("/settings/import-export/export", "admin", "")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        csv.contains("archived_at,Alert subject,Alert text,Budget,Size\n"),
        "{csv}"
    );
    assert!(csv.contains("'=Leak") && csv.contains(",'-3,"), "{csv}");
    let had = held(&t, ada).await;
    t.sql("DELETE FROM contact_fields").await;
    let (status, page) = super::import_export::import_csv(&t, &csv).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("1 contact updated"), "{page}");
    // The same values, though a file is never taken for a person's own words.
    assert_eq!(held(&t, ada).await, had.replace(" (trusted)", ""));

    let csv = "Email,budget,SIZE\nada@example.com,99,Large\nbo@example.com,7,Huge\n";
    let (_, page) = super::import_export::import_csv(&t, csv).await;
    assert!(page.contains("1 contact added"), "{page}");
    assert!(held(&t, ada).await.contains("budget=-3; size=Small"));
    let bo = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'bo@example.com'")
        .await;
    assert_eq!(held(&t, bo).await, "budget=7");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_column_can_go_to_a_field_made_from_the_import_page() {
    let t = setup().await;
    field(&t, "Budget", "number", "").await;
    let csv =
        "Email,Spend,Roof age,Colour\nada@example.com,1200,12,Red\nbo@example.com,lots,,Blue\n";
    let admin = t.person("admin");
    let (_, _, page) = t
        .post_csv(
            "/settings/import-export/preview",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv.as_bytes(),
        )
        .await;
    assert!(
        page.contains("Not imported: Spend, Roof age, Colour"),
        "{page}"
    );
    let id = page.split("name=\"import\" value=\"").nth(1).unwrap();
    let id = &id[..id.find('"').unwrap()];
    let map = "/settings/import-export/fields";
    // Two columns for one field: nothing is made.
    let picks = [
        ("import", id),
        ("c1", "f1"),
        ("c2", "new-number"),
        ("c3", "f1"),
    ];
    let (status, page) = t.sends(map, "admin", &picks).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("Colour: Another column goes to that field."),
        "{page}"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM custom_fields").await, 1);
    let picks = [
        ("import", id),
        ("c1", "f1"),
        ("c2", "new-number"),
        ("c3", ""),
    ];
    assert_eq!(
        t.sends(map, "member", &picks).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, page) = t.sends(map, "admin", &picks).await;
    assert!(page.contains("Custom fields: Budget, Roof age"), "{page}");
    assert!(page.contains("Not imported: Colour"), "{page}");
    assert!(
        page.contains("Budget: lots") && page.contains("Use a number"),
        "{page}"
    );
    let (status, page) = t
        .sends("/settings/import-export/import", "admin", &[("import", id)])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("2 contacts added"), "{page}");
    let ada = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'ada@example.com'")
        .await;
    assert_eq!(held(&t, ada).await, "budget=1200; roof_age=12");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contact_fields").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_branches_on_a_field_and_sets_one_from_a_posts_saved_value() {
    let t = setup().await;
    some_fields(&t).await;
    let now = highwest::now_ms() + 1_000;
    let id = t
        .live_workflow(json!({ "v": 2, "start": "a",
            "triggers": [{ "type": "webhook", "email": "/email", "save": [{ "name": "what", "path": "/what" }] }],
            "nodes": {
                "a": { "type": "update_field", "field": "alert_text", "value": "From the post: {what}", "next": "b" },
                "b": { "type": "update_field", "field": "size", "value": "{what}", "next": "c" },
                "c": { "type": "if", "when": { "all": [
                    { "field": "custom", "name": "budget", "op": "is", "value": "1,200.0" },
                    { "field": "custom", "name": "alert_text", "op": "contains", "value": "FROM THE" },
                    { "field": "custom", "name": "size", "op": "unset" } ] }, "yes": "d", "no": null },
                "d": { "type": "add_note", "body": "Budget {field.budget}. {field.alert_text}" } } }))
        .await;
    let key = t
        .sql_text(&format!(
            "SELECT key FROM workflow_hooks WHERE workflow_id = {id}"
        ))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sends(
        &format!("/contacts/{ada}/fields"),
        "member",
        &[("field.budget", "1200")],
    )
    .await;
    let body = json!({ "email": "ada@example.com", "what": "Leak at www.roof.example" });
    t.db.call(move |c| {
        let raw = body.to_string().into_bytes();
        highwest::flowhook::receive(c, &key, &raw, &body, 0, now)
    })
    .await
    .unwrap();
    t.drain(now).await;
    // The post's own words are in the value, so it is a stranger's: its link stays out of notes.
    let had = held(&t, ada).await;
    assert!(had.starts_with("alert_text=From the post: "), "{had}");
    assert!(
        !had.contains("alert_text") || !had.split("; ").next().unwrap().contains("(trusted)"),
        "{had}"
    );
    let note = t.sql_text("SELECT body FROM notes").await;
    assert!(note.starts_with("Budget 1200."), "{note}");
    assert!(!note.contains("www.roof.example"), "{note}");
    let steps = t
        .sql_text("SELECT group_concat(coalesce(result, ''), '|') FROM run_steps")
        .await;
    assert!(steps.contains("can't hold this value"), "{steps}");

    // Trying it out changes nothing.
    let (key, _) = t.key("Changer", true, false).await;
    let before = t.records().await;
    let (status, out) = t
        .v1(
            &key,
            "test_workflow",
            json!({ "workflowId": id, "contactId": ada }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(t.records().await, before);

    // Once a field is archived a live step says so, and a draft naming one can't be published.
    t.page_post("/settings/fields/2/archive", "admin", "").await;
    let problems =
        t.db.call(|c| {
            engine::validate(
                c,
                &json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a",
                "nodes": { "a": { "type": "add_note", "body": "{field.alert_text}" } } }),
            )
        })
        .await
        .unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_date_reads_as_a_date_and_only_in_a_date_field() {
    let t = setup().await;
    field(&t, "Fitting day", "date", "").await;
    field(&t, "Code", "text", "").await;
    let ada = t.named("ada@example.com", "Ada", T0).await;
    let (status, to) = t
        .sends(
            &format!("/contacts/{ada}/fields"),
            "member",
            &[
                ("field.fitting_day", "2026-12-01"),
                ("field.code", "2026-11-05"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    // A viewer has no boxes, only the words.
    let page = t.shown(&format!("/contacts/{ada}"), "viewer").await;
    assert!(page.contains("1 Dec 2026"), "{page}");
    assert!(!page.contains("2026-12-01"), "{page}");
    assert!(page.contains("2026-11-05"), "{page}");
}
