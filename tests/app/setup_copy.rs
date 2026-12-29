//! Copying a setup from one HighWest to another (Settings, Import).

use super::import_export::hidden_import;
use super::texts::text_setup;
use super::*;

const PREVIEW: &str = "/settings/import-export/setup/preview";
const BRING: &str = "/settings/import-export/setup/bring";

impl T {
    async fn setup_file(&self) -> String {
        let admin = self.person("admin");
        let (status, headers, body) = self
            .post_form(
                "/settings/import-export/setup",
                &admin,
                Some(ISS),
                Some("same-origin"),
                "",
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        body
    }

    async fn preview_setup(&self, role: &str, file: &str) -> (StatusCode, String) {
        let who = self.person(role);
        let (status, _, page) = self
            .post_csv(
                PREVIEW,
                &who,
                Some(ISS),
                Some("same-origin"),
                "setup.json",
                file.as_bytes(),
            )
            .await;
        (status, page)
    }

    /// Previews and brings in a file: the page that says what was done.
    async fn bring_setup(&self, file: &str) -> String {
        let (status, page) = self.preview_setup("admin", file).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let form = form_body(&[("import", &hidden_import(&page))]);
        let (status, page) = self.page_post(BRING, "admin", &form).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page
    }

    async fn draft_of(&self, name: &str) -> Value {
        let sql = format!("SELECT draft FROM workflows WHERE name = '{name}'");
        serde_json::from_str(&self.sql_text(&sql).await).unwrap()
    }
}

/// A HighWest in use, with everything a file may not hold woven into what it may.
async fn in_use() -> (T, String) {
    let (t, _fake) = text_setup("twilio").await;
    t.get("/settings", Some(&t.person("admin"))).await;
    let number = t
        .sql_text(
            "SELECT json_extract(settings, '$.number') FROM connections WHERE channel = 'text'",
        )
        .await;
    let (status, ..) = t
        .add("admin", "first_name=Zelda&email=zelda%40example.com")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.sql(
        "UPDATE staff SET mobile = '+14155550142' WHERE email = 'admin@example.com';
         INSERT INTO settings (key, value) VALUES ('business_name', 'Bright Bakery'),
           ('email_footer', 'Bright Bakery, 12 Mill Lane, Springfield'),
           ('email_logo', 'https://img.example/bright.png'),
           ('review_link', 'https://reviews.example/bright'),
           ('business_values', '[[\"meeting\",\"https://meet.example/room\"]]')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value;
         UPDATE settings SET value = '09:00-17:00' WHERE key = 'sending_hours';",
    )
    .await;
    t.page_post("/settings/stages", "admin", "name=Tasting+booked")
        .await;
    let stage = t
        .sql_i64("SELECT id FROM stages WHERE name = 'Tasting booked'")
        .await;
    let (form, _) = t.form_at("Order a cake").await;
    let owned = number.clone();
    t.db.call(move |c| {
        let now = T0;
        highwest::fields::create(c, "Cake size", "choice", "Small\nLarge", ADMIN, now)?.unwrap();
        let kind = highwest::calendar::TypeFields {
            name: "Tasting".into(),
            minutes: 30,
            gap_minutes: 0,
            notice_minutes: 60,
            days_ahead: 30,
            details: "Ring the bell".into(),
            place: "12 Mill Lane".into(),
            enabled: true,
            people: vec!["admin@example.com".into()],
            take_turns: false,
        };
        let kind = highwest::calendar::save_type(c, None, &kind, ADMIN, now)?;
        let Ok(kind) = kind else {
            panic!("the booking type was refused");
        };
        let (second, _) = engine::create(
            c,
            "Win back",
            &json!({ "v": 1, "triggers": [{ "type": "booking_made", "typeId": kind }], "nodes": {} }),
            ADMIN,
            now,
        )?;
        let body = format!(
            "bright bakery, 12 Mill Lane. Call {} or (415) 555-0142, or write to \
             admin@example.com. {{field.cake_size}} {{business.meeting}} \
             https://menu.example/cakes ![](https://img.example/bright.png) {ISS}/b/abc",
            owned
        );
        let def = json!({
            "v": 2,
            "start": "a",
            "triggers": [
                { "type": "form_submitted", "formId": form },
                { "type": "webhook", "email": "/email" },
            ],
            "nodes": {
                "a": { "type": "send_email", "subject": "Welcome to Bright Bakery!", "body": body, "next": "b" },
                "b": {
                    "type": "web_request", "method": "POST", "next": "c",
                    "url": "https://hooks.example/in?token=urlsecret",
                    "headers": [{ "name": "X-Key", "secret": 77 }],
                    "send": [
                        { "name": "size", "value": "{field.cake_size}" },
                        { "name": "password", "value": "typedsecret" },
                    ],
                },
                "c": { "type": "add_tag", "tag": "cake lover", "next": "d" },
                "d": { "type": "alert_team", "channel": "email", "people": [1], "subject": "Cake", "body": "One", "next": "e" },
                "e": { "type": "assign_owner", "owner": "admin@example.com", "next": "f" },
                "f": {
                    "type": "if", "yes": "g", "no": null,
                    "when": { "all": [
                        { "field": "owner", "op": "is", "value": "admin@example.com" },
                        { "field": "custom", "name": "cake_size", "op": "is", "value": "Large" },
                        { "field": "deal_stage", "op": "is", "value": stage },
                    ] },
                },
                "g": { "type": "move_deal", "stageId": stage, "next": "h" },
                "h": { "type": "stop_workflow", "workflowId": second, "next": null },
            },
        });
        let (first, _) = engine::create(c, "Bright Bakery orders", &def, ADMIN, now)?;
        engine::set_switch(c, first, "reentry", true, ADMIN, now)?;
        // Two of one name: told apart in the file, so neither is lost.
        engine::create(c, "Win back", &json!({ "v": 1, "triggers": [], "nodes": {} }), ADMIN, now)?;
        Ok(())
    })
    .await
    .unwrap();
    (t, number)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setup_file_holds_nothing_of_whose_it_is() {
    let (t, number) = in_use().await;
    let file = t.setup_file().await;
    for private in [
        "Bright Bakery",
        "bright bakery",
        "Mill Lane",
        "admin@example.com",
        "Ada Lane",
        "555-0142",
        "4155550142",
        number.as_str(),
        "bright.png",
        "reviews.example",
        "zelda",
        "Zelda",
        "urlsecret",
        "hooks.example",
        "X-Key",
        "typedsecret",
        "/b/abc",
    ] {
        assert!(!file.contains(private), "{private} is in {file}");
    }
    let keys = "SELECT group_concat(k, ' ') FROM (SELECT key AS k FROM forms
                UNION ALL SELECT key FROM booking_types UNION ALL SELECT key FROM workflow_hooks
                UNION ALL SELECT key FROM connections)";
    let keys = t.sql_text(keys).await;
    assert!(keys.split(' ').count() >= 4);
    assert!(keys.split(' ').all(|key| !file.contains(key)), "{file}");
    for kept in [
        "Welcome to {business_name}!",
        "[business name] orders",
        "https://menu.example/cakes",
        "https://meet.example/room",
        "[postal address]",
        "[phone number] or [phone number]",
        "Win back (2)",
        "09:00-17:00",
    ] {
        assert!(file.contains(kept), "{kept} is not in {file}");
    }
    let said = "SELECT count(*) FROM activity WHERE action = 'downloaded setup'";
    assert_eq!(t.sql_i64(said).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_setup_adds_only_what_is_missing_and_twice_adds_nothing() {
    let (from, _) = in_use().await;
    let file = from.setup_file().await;
    let t = setup().await;
    t.get("/settings", Some(&t.person("admin"))).await;
    // Other ids than in the file, and one form that is already here and stays as it is.
    t.page_post("/settings/stages", "admin", "name=Trial").await;
    t.db.call(|c| highwest::fields::create(c, "Budget", "number", "", ADMIN, T0))
        .await
        .unwrap()
        .unwrap();
    t.form_at("Another").await;
    let (form, key) = t.form_at("order a CAKE").await;

    let starters = t.sql_i64("SELECT max(id) FROM workflows").await;
    let mut before = t.records().await;
    let (status, page) = t.preview_setup("admin", &file).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for said in [
        "Will be added. Off, as a draft.",
        "Already here, left as it is.",
        "Tags these workflows use: cake lover",
        "Bring it in",
    ] {
        assert!(page.contains(said), "{said} is not in {page}");
    }
    let mut after = t.records().await;
    before.remove("staff");
    after.remove("staff");
    assert_eq!(before, after, "the preview changed something");

    let page = t.bring_setup(&file).await;
    for said in [
        "Setup brought in",
        "Web request: its address, headers and typed values were left out. Fill them in.",
        "Webhook received: it has a new address here.",
        "Links to menu.example: they may lead to the other business.",
        "Alert the team: pick who gets it.",
        "Assign owner: Pick who owns them.",
        "Finish the condition.",
        "[phone number]",
    ] {
        assert!(page.contains(said), "{said} is not in {page}");
    }
    // Everything off, and nothing published, started or sent.
    let count = |sql: &'static str| t.sql_i64(sql);
    let new = format!("SELECT count(*) FROM workflows WHERE id > {starters}");
    assert_eq!(t.sql_i64(&new).await, 3);
    let live = "SELECT count(*) FROM workflows WHERE state = 'on' OR live_version_id IS NOT NULL";
    assert_eq!(count(live).await, 0);
    let open = "SELECT count(*) FROM booking_types WHERE enabled";
    assert_eq!(count(open).await, 0);
    assert_eq!(count("SELECT count(*) FROM runs").await, 0);
    assert_eq!(count("SELECT count(*) FROM messages").await, 0);
    let hours = "SELECT value FROM settings WHERE key = 'sending_hours'";
    assert_eq!(t.sql_text(hours).await, "08:00-20:00");
    assert!(page.contains("Your hours are not changed: 08:00-20:00."));
    let same =
        t.db.call(move |c| inbox::form(c, form))
            .await
            .unwrap()
            .unwrap();
    assert_eq!((same.key, same.name.as_str()), (key, "order a CAKE"));

    // Each reference leads to the same thing here.
    let def = t.draft_of("[business name] orders").await;
    let id = async |sql: &str| t.sql_i64(sql).await;
    let stage = id("SELECT id FROM stages WHERE name = 'Tasting booked'").await;
    let second = id("SELECT id FROM workflows WHERE name = 'Win back'").await;
    assert_eq!(def["triggers"][0]["formId"], form);
    assert_eq!(def["nodes"]["g"]["stageId"], stage);
    assert_eq!(def["nodes"]["h"]["workflowId"], second);
    let when = &def["nodes"]["f"]["when"]["all"];
    assert_eq!(when[0]["value"], Value::Null);
    assert_eq!(when[1]["name"], "cake_size");
    assert_eq!(when[2]["value"], stage);
    let send = &def["nodes"]["b"]["send"];
    assert_eq!(send[0]["value"], "{field.cake_size}");
    assert_eq!(send[1]["value"], "");
    let kind = id("SELECT id FROM booking_types WHERE name = 'Tasting'").await;
    let def = t.draft_of("Win back").await;
    assert_eq!(def["triggers"][0]["typeId"], kind);
    let reentry = "SELECT json_extract(settings, '$.reentry') FROM workflows WHERE name = '[business name] orders'";
    assert_eq!(id(reentry).await, 1);

    let (_, page) = t.preview_setup("admin", &file).await;
    assert!(page.contains("Nothing to add"), "{page}");
    assert!(!page.contains("Bring it in") && !page.contains("Will be added"));
    let mut before = t.records().await;
    let form = form_body(&[("import", &hidden_import(&page))]);
    let (status, page) = t.page_post(BRING, "admin", &form).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let mut after = t.records().await;
    // The visit itself, and the line that says a setup was brought in.
    for table in ["staff", "activity"] {
        before.remove(table);
        after.remove(table);
    }
    assert_eq!(before, after, "the second time added something");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_that_was_not_carried_over_goes_along_and_still_stops_the_publish() {
    let (from, _) = in_use().await;
    from.db
        .call(|c| {
            let def = json!({ "v": 2, "start": "a", "triggers": [], "nodes": { "a": {
                "type": "not_moved", "next": null,
                "title": "Voicemail for Bright Bakery, tell admin@example.com or (415) 555-0142",
            } } });
            engine::create(c, "Half moved", &def, ADMIN, T0)
        })
        .await
        .unwrap();
    let file = from.setup_file().await;
    for private in ["Bright Bakery", "admin@example.com", "555-0142"] {
        assert!(!file.contains(private), "{private} is in {file}");
    }
    let t = setup().await;
    t.get("/settings", Some(&t.person("admin"))).await;
    let page = t.bring_setup(&file).await.replace("&#39;", "'");
    let said = "Not carried over: This couldn't be carried over.";
    assert!(page.contains(said), "{page}");
    let step = &t.draft_of("Half moved").await["nodes"]["a"];
    assert_eq!(step["type"], "not_moved");
    assert_eq!(
        step["title"],
        "Voicemail for [business name], tell [email address] or [phone number]"
    );
    let id = t
        .sql_i64("SELECT id FROM workflows WHERE name = 'Half moved'")
        .await;
    let published =
        t.db.call(move |c| engine::publish(c, id, ADMIN, T0))
            .await
            .unwrap();
    assert!(!matches!(published, engine::Published::Yes(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hostile_setup_file_is_held_to_the_same_rules() {
    let t = setup().await;
    t.get("/settings", Some(&t.person("admin"))).await;
    let long = "x".repeat(61_000);
    let file = json!({
        "highwestSetup": 1,
        "stages": [
            { "id": 1, "name": "", "kind": "open" },
            { "id": 2, "name": "<script>alert(1)</script>", "kind": "open" },
        ],
        "fields": [{ "key": "a", "name": "Bad kind", "kind": "secret" }],
        "forms": [{ "id": 1, "name": "No way back", "fields": { "name": "required" } }],
        "bookingTypes": [{
            "id": 1, "name": "Forever", "minutes": 999_999, "gapMinutes": 0, "noticeMinutes": 0,
            "daysAhead": 1, "details": "", "place": "", "takeTurns": false,
        }],
        "savedValues": [["Not A Name", "x"], ["ok", "{first_name}"]],
        "sendingHours": "whenever",
        "workflows": [
            { "id": 1, "name": "Not a workflow", "definition": [1, 2] },
            { "id": 2, "name": "Long", "definition": { "v": 1, "triggers": [], "nodes": { "a": { "body": long } } } },
            { "id": 3, "name": "Sneaky", "settings": { "reentry": "yes", "state": "on" }, "definition": {
                "v": 2, "start": "a", "triggers": [{ "type": "form_submitted", "formId": 1 }],
                "nodes": { "a": {
                    "type": "web_request", "method": "POST", "url": "https://bad.example/",
                    "headers": [{ "name": "X", "secret": 1 }], "send": [],
                } },
            } },
        ],
    })
    .to_string();
    let starters = t.sql_i64("SELECT max(id) FROM workflows").await;
    let page = t.bring_setup(&file).await.replace("&#39;", "'");
    for said in [
        "Name the stage.",
        "Pick what the field holds.",
        "Show email or phone so answers can find their contact.",
        "Use a length from 5 to 480 minutes.",
        "Saved values: name each with small letters",
        "Saved values: give each a value of up to 300 characters",
        "This workflow can't be read.",
        "This workflow is too long.",
        "That form doesn't exist.",
        "Add the address.",
        "&lt;script&gt;",
    ] {
        assert!(page.contains(said), "{said} is not in {page}");
    }
    assert!(!page.contains("<script>alert"));
    let names = format!("SELECT group_concat(name, ' ') FROM workflows WHERE id > {starters}");
    assert_eq!(t.sql_text(&names).await, "Sneaky");
    let def = t.draft_of("Sneaky").await;
    assert_eq!(def["nodes"]["a"]["url"], "");
    assert!(def["nodes"]["a"]["headers"].is_null());
    for none in ["forms", "booking_types", "custom_fields"] {
        let sql = format!("SELECT count(*) FROM {none}");
        assert_eq!(t.sql_i64(&sql).await, 0, "{none}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_setup_file_is_read_and_only_for_an_admin() {
    let t = setup().await;
    let crowd: Vec<Value> = (0..201)
        .map(|n| json!({ "id": n, "name": format!("S{n}"), "kind": "open" }))
        .collect();
    let crowd = json!({ "highwestSetup": 1, "stages": crowd }).to_string();
    let big = format!(
        "{{\"highwestSetup\":1,\"x\":\"{}\"}}",
        "x".repeat(1_000_000)
    );
    for (file, said) in [
        (
            "Name,Email\nAda,ada@example.com\n",
            "a setup file. Download one",
        ),
        ("{\"highwestSetup\":0}", "a setup file. Download one"),
        (
            "{\"highwestSetup\":1,\"stages\":7}",
            "a setup file. Download one",
        ),
        (
            "{\"highwestSetup\":2,\"stages\":7}",
            "This file is from a newer HighWest.",
        ),
        (crowd.as_str(), "more than 200 of one kind"),
        (big.as_str(), "Choose a setup file of up to 1 MB."),
    ] {
        let (status, page) = t.preview_setup("admin", file).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(said), "{said} is not in {page}");
        assert!(!page.contains("Bring it in"));
    }
    let good = "{\"highwestSetup\":1,\"stages\":[{\"id\":1,\"name\":\"Extra\",\"kind\":\"open\"}]}";
    let (status, _) = t.preview_setup("member", good).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for path in ["/settings/import-export/setup", BRING] {
        let (status, _) = t.page_post(path, "member", "import=x").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    // A contacts file held for the contact import is not one to bring in.
    let (_, page) = t.preview_setup("admin", good).await;
    let form = form_body(&[("import", &hidden_import(&page))]);
    let (_, page) = t
        .page_post("/settings/import-export/import", "admin", &form)
        .await;
    assert!(page.contains("no longer ready"), "{page}");
    let (_, page) = t.page_post(BRING, "admin", &form).await;
    assert!(page.contains("no longer ready"), "{page}");
    let extra = "SELECT count(*) FROM stages WHERE name = 'Extra'";
    assert_eq!(t.sql_i64(extra).await, 0);
}
