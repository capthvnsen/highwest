//! Getting data and bookings in: numbers as people write them, import columns, the time zone,
//! the first booking and Add deal. Made-up people; nothing is sent.

use super::*;

const ADMIN_EMAIL: &str = "admin@example.com";

impl T {
    pub(super) async fn shown(&self, path: &str, role: &str) -> String {
        let (status, _, page) = self.get(path, Some(&self.person(role))).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        page
    }

    pub(super) async fn sends(
        &self,
        path: &str,
        role: &str,
        pairs: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let body: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", fe(v)))
            .collect();
        self.page_post(path, role, &body.join("&")).await
    }
}

fn day_ahead() -> String {
    jiff::Timestamp::from_millisecond(highwest::now_ms() + 7 * 86_400_000)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_number_written_the_usual_way_is_saved_as_one_and_consent_follows_it() {
    let t = setup().await;
    let (status, to) = t
        .sends(
            "/contacts",
            "member",
            &[("first_name", "Ada"), ("phone", "(303) 555-0142")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let phone = "SELECT phone FROM contacts WHERE id = 1";
    assert_eq!(t.sql_text(phone).await, "+13035550142");
    // The same number spelled another way is the same contact.
    for again in ["303-555-0142", "+1 303 555 0142", "1.303.555.0142"] {
        let (status, page) = t
            .sends(
                "/contacts",
                "member",
                &[("first_name", "Bo"), ("phone", again)],
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{again}");
        assert!(
            page.contains("Another contact has this phone number."),
            "{page}"
        );
        assert!(page.contains("href=\"/contacts/1\""), "{page}");
        assert!(page.contains("Open contact"), "{page}");
    }
    let (status, _) = t
        .sends(
            "/contacts/1/consent",
            "member",
            &[("consent", "yes"), ("note", "Asked on the phone")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let consent = "SELECT text_consent || ' ' || coalesce(text_consent_phone, '-') FROM contacts WHERE id = 1";
    assert_eq!(t.sql_text(consent).await, "yes +13035550142");
    let (status, _) = t
        .sends(
            "/contacts/1/edit",
            "member",
            &[("first_name", "Ada"), ("phone", "303.555.0142")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_text(consent).await, "yes +13035550142", "retyped");
    t.sends(
        "/contacts/1/edit",
        "member",
        &[("first_name", "Ada"), ("phone", "(303) 555-0143")],
    )
    .await;
    assert_eq!(t.sql_text(consent).await, "none -", "a new number");
    // An opt-out already held for a number meets whoever is saved with it, however typed.
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('text', '+14155550123', 'out', 'keyword', 1000, 1000)").await;
    t.sends(
        "/contacts",
        "member",
        &[("first_name", "Cy"), ("phone", "(415) 555-0123")],
    )
    .await;
    assert!(
        t.shown("/contacts/2", "member")
            .await
            .contains("Opted out of texts")
    );
    // Saved, but a number HighWest cannot text stays one it cannot text.
    for (typed, stored) in [
        ("(800) 555-0142", "+18005550142"),
        ("+44 20 7946 0000", "+442079460000"),
    ] {
        let (status, to) = t
            .sends(
                "/contacts",
                "member",
                &[("first_name", "Di"), ("phone", typed)],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        let n = t
            .sql_text("SELECT phone FROM contacts ORDER BY id DESC LIMIT 1")
            .await;
        assert_eq!(n, stored);
        assert!(!highwest::texts::textable(&n), "{n}");
    }
    let before = t.sql_i64("SELECT count(*) FROM contacts").await;
    for garbage in ["555-0142", "020 7946 0000", "call me"] {
        let (status, page) = t
            .sends(
                "/contacts",
                "member",
                &[("first_name", "Ed"), ("phone", garbage)],
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{garbage}");
        assert!(page.contains("Check the phone number."), "{page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_takes_the_number_a_visitor_writes_and_a_ticked_box_is_consent() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(
        form,
        &[("phone", "optional"), ("company", "optional")],
        Some("Text me about my visit."),
        true,
    )
    .await;
    let consent = t.consent_id(form).await.to_string();
    let (_, _, snippet) = t
        .get(
            &format!("/settings/forms/{form}/snippet"),
            Some(&t.person("admin")),
        )
        .await;
    assert!(
        snippet.contains("Text me about my visit.") && !snippet.contains("+1"),
        "{snippet}"
    );
    t.start_now().await;
    let mut w = Strangers::new();
    for (typed, stored, said) in [
        ("9175012345", "+19175012345", "yes +19175012345"),
        ("19172345678", "+19172345678", "yes +19172345678"),
        ("(303) 555-0142", "+13035550142", "yes +13035550142"),
        ("+1 303 555 0143", "+13035550143", "yes +13035550143"),
        ("1-303-555-0144", "+13035550144", "yes +13035550144"),
        ("(+1) 303 555 0145", "+13035550145", "yes +13035550145"),
        // Written with its own country code, as before.
        ("+44 20 7946 0000", "+442079460000", "yes +442079460000"),
        // A toll-free number is saved with its consent, and still gets no text.
        ("800 555 0142", "+18005550142", "yes +18005550142"),
    ] {
        w.form(
            &key,
            ago_ms(60_000),
            &[("phone", typed), ("consent", &consent)],
        );
        w.arrive(&t).await;
        assert_eq!(
            t.sql_text("SELECT phone || '|' || text_consent || ' ' || coalesce(text_consent_phone, '-') FROM contacts ORDER BY id DESC LIMIT 1")
                .await,
            format!("{stored}|{said}"),
            "{typed}"
        );
    }
    // Written another way it still finds that contact.
    w.form(
        &key,
        ago_ms(30_000),
        &[("phone", "303 555 0143"), ("company", "Navy")],
    );
    w.arrive(&t).await;
    // 1 917 123 4567 is no US number (an exchange never starts with 1): it is not saved as
    // one, and with no email the answer waits for a person.
    w.form(
        &key,
        ago_ms(20_000),
        &[("phone", "19171234567"), ("consent", &consent)],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT outcome FROM submissions ORDER BY id DESC LIMIT 1")
            .await,
        "needs_review"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 8);
    assert_eq!(
        t.sql_text("SELECT company FROM contacts WHERE phone = '+13035550143'")
            .await,
        "Navy"
    );

    // Who can be texted is as it was.
    let refused = t.db.call(|c| {
        ["+18005550142", "+442079460000", "+13035550142"]
            .iter()
            .map(|n| {
                let id = c.query_row("SELECT id FROM contacts WHERE phone = ?1", [n], |r| {
                    r.get(0)
                })?;
                highwest::send::refusal(c, "text", Some(id), n, highwest::now_ms())
            })
            .collect::<rusqlite::Result<Vec<_>>>()
    });
    let no = Some(highwest::send::Refusal::NoAddress);
    assert_eq!(refused.await.unwrap(), [no, no, None]);

    // A box left unticked is no consent, and a form still never changes the consent of a
    // contact that was already there.
    let consent_of = "SELECT text_consent FROM contacts WHERE phone = '+13035550146'";
    w.form(&key, ago_ms(10_000), &[("phone", "303 555 0146")]);
    w.arrive(&t).await;
    assert_eq!(t.sql_text(consent_of).await, "none");
    w.form(
        &key,
        ago_ms(5_000),
        &[("phone", "303 555 0146"), ("consent", &consent)],
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_text(consent_of).await, "none");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_takes_the_number_as_written() {
    let t = setup().await;
    t.sql("INSERT INTO contacts (first_name, last_name, phone, company, source, created_at, updated_at) VALUES ('Ada', '', '+13035550142', '', 'manual', 1, 1)").await;
    t.shown("/today", "admin").await;
    t.sends(
        "/calendar/types",
        "admin",
        &[
            ("name", "Intro"),
            ("minutes", "30"),
            ("gap", "0"),
            ("notice", "0"),
            ("ahead", "30"),
            ("enabled", "on"),
            ("person", ADMIN_EMAIL),
        ],
    )
    .await;
    t.sends(
        "/calendar/hours",
        "admin",
        &[("who", ADMIN_EMAIL), ("takes", "on")],
    )
    .await;
    let day = day_ahead();
    let (status, to) = t
        .sends(
            "/calendar/new",
            "admin",
            &[
                ("request_key", "a-key-for-this-booking"),
                ("type_id", "1"),
                ("name", "Ada"),
                ("phone", "(303) 555-0142"),
                ("date", &day),
                ("time", "10:00"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts").await,
        1,
        "matched"
    );
    assert_eq!(t.sql_i64("SELECT contact_id FROM bookings").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_reads_a_full_name_and_a_business_and_names_what_it_leaves_out() {
    let t = setup().await;
    let admin = t.person("admin");
    let preview = |csv: &'static str| {
        let (t, admin) = (&t, admin.clone());
        async move {
            let (status, _, page) = t
                .post_csv(
                    "/settings/import-export/preview",
                    &admin,
                    Some(ISS),
                    Some("same-origin"),
                    "contacts.csv",
                    csv.as_bytes(),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            page
        }
    };
    let page = preview("Full Name,Business,Phone,Notes,<b>\nMary Jane Watson,Daily Bugle,303-555-0199,Met at the fair,x\nCher,Solo,,,\n").await;
    assert!(page.contains("2 new contacts"), "{page}");
    assert!(page.contains("Not imported: Notes, &lt;b&gt;"), "{page}");
    let id = page.split("name=\"import\" value=\"").nth(1).unwrap();
    let id = &id[..id.find('"').unwrap()];
    let (status, _) = t
        .sends("/settings/import-export/import", "admin", &[("import", id)])
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        t.sql_text("SELECT group_concat(first_name || '/' || last_name || '/' || company || '/' || coalesce(phone, ''), ';') FROM (SELECT * FROM contacts ORDER BY id)").await,
        "Mary Jane/Watson/Daily Bugle/+13035550199;Cher//Solo/"
    );
    // With first and last name columns, a name column is left alone, and said to be.
    let page =
        preview("First name,Name,Phone,Mobile\nAda,Someone Else,303-555-0101,303-555-0102\n").await;
    assert!(page.contains("Not imported: Name, Mobile"), "{page}");
    let page = preview("email\nonly@example.com\n").await;
    assert!(!page.contains("Not imported"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_admins_browser_chooses_the_time_zone_and_never_replaces_one() {
    let t = setup().await;
    let marker = "data-first-zone";
    let zone = "SELECT value FROM settings WHERE key = 'time_zone'";
    for path in ["/today", "/calendar"] {
        assert!(t.shown(path, "admin").await.contains(marker), "{path}");
        assert!(!t.shown(path, "member").await.contains(marker), "{path}");
    }
    // A form someone may be typing in is never reloaded.
    assert!(!t.shown("/calendar/new", "admin").await.contains(marker));
    let send = |role: &'static str, name: &'static str| {
        let t = &t;
        async move {
            t.sends("/settings/time-zone", role, &[("time_zone", name)])
                .await
                .0
        }
    };
    assert_eq!(
        send("member", "America/Denver").await,
        StatusCode::FORBIDDEN
    );
    let tok = t.person("admin");
    let (status, _, _) = t
        .post_form(
            "/settings/time-zone",
            &tok,
            Some("https://other.tents.dev"),
            None,
            "time_zone=America%2FDenver",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for hidden in ["UTC", "Etc/UTC", "Denver", ""] {
        assert_eq!(send("admin", hidden).await, StatusCode::OK, "{hidden}");
    }
    assert_eq!(t.sql_text(zone).await, "Etc/UTC");
    // With something already on the calendar, a person chooses: it would read at other times.
    t.shown("/today", "admin").await;
    t.sql("INSERT INTO bookings (kind, person_email, start_at, end_at, source, created_at, updated_at) VALUES ('block', 'admin@example.com', 3600000, 7200000, 'staff', 1, 1)").await;
    assert_eq!(send("admin", "America/Denver").await, StatusCode::OK);
    assert_eq!(t.sql_text(zone).await, "Etc/UTC");
    t.sql("UPDATE bookings SET cancelled_at = 2").await;
    // An older spelling a browser may use is saved under today's name.
    assert_eq!(send("admin", "Asia/Calcutta").await, StatusCode::NO_CONTENT);
    assert_eq!(t.sql_text(zone).await, "Asia/Kolkata");
    assert_eq!(send("admin", "America/Denver").await, StatusCode::OK);
    assert_eq!(t.sql_text(zone).await, "Asia/Kolkata");
    assert!(!t.shown("/today", "admin").await.contains(marker));
    let settings = t.shown("/settings", "admin").await;
    assert!(
        settings.contains("<option value=\"Asia/Kolkata\" selected>Asia/Kolkata</option>"),
        "{settings}"
    );
    assert!(
        settings.contains("<option value=\"America/New_York\">America/New York</option>"),
        "{settings}"
    );
    assert!(!settings.contains("data-zone-preset"), "{settings}");
    let (status, page) = t
        .sends("/settings", "admin", &[("time_zone", "Denver")])
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Choose a time zone from the list."), "{page}");
    // A saved zone the list leaves out stays chosen, so saving Settings never swaps it.
    t.sql("UPDATE settings SET value = 'EST5EDT' WHERE key = 'time_zone'")
        .await;
    let settings = t.shown("/settings", "admin").await;
    assert!(
        settings.contains("<option value=\"EST5EDT\" selected>EST5EDT</option>"),
        "{settings}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_workspace_takes_its_first_booking_and_each_refusal_says_where_to_go() {
    let t = setup().await;
    let calendar = t.shown("/calendar", "admin").await;
    assert!(
        calendar.contains("class=\"btn btn-primary\" href=\"/calendar/types/new\""),
        "{calendar}"
    );
    assert!(!calendar.contains("New booking"), "{calendar}");
    let panel = t.shown("/calendar/new", "admin").await;
    assert!(panel.contains("No booking types yet."), "{panel}");
    assert_eq!(panel.matches("btn-primary").count(), 1, "{panel}");
    // Whoever adds a type is on it.
    let form = t.shown("/calendar/types/new", "admin").await;
    assert!(
        form.contains("name=\"person\" value=\"admin@example.com\" checked"),
        "{form}"
    );
    // Hours open switched on, say nothing is saved, and store nothing until Save.
    let page = t.shown("/calendar/hours", "admin").await;
    assert!(page.contains("name=\"takes\" checked"), "{page}");
    assert!(
        page.contains("Not taking bookings yet. Press Save to start."),
        "{page}"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM calendar_people").await, 0);
    let (status, _) = t
        .sends(
            "/calendar/types",
            "admin",
            &[
                ("name", "Intro"),
                ("minutes", "30"),
                ("gap", "0"),
                ("notice", "0"),
                ("ahead", "30"),
                ("enabled", "on"),
                ("person", ADMIN_EMAIL),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // The first type saved those hours: nothing else to press.
    assert!(
        !t.shown("/calendar/hours", "admin")
            .await
            .contains("Press Save to start")
    );
    assert!(
        !t.shown("/calendar/types", "admin")
            .await
            .contains("takes bookings yet")
    );
    // Someone who then turns bookings off is led back to the switch.
    assert_eq!(
        t.sends("/calendar/hours", "admin", &[("who", ADMIN_EMAIL)])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let hours = "href=\"/calendar/hours?who=admin%40example.com\"";
    for path in ["/calendar/types", "/calendar/new"] {
        let page = t.shown(path, "admin").await;
        assert!(
            page.contains("Nobody on this booking type takes bookings yet."),
            "{path}: {page}"
        );
        assert!(page.contains(hours), "{path}: {page}");
    }
    let day = day_ahead();
    let book = [
        ("request_key", "a-key-for-this-booking"),
        ("type_id", "1"),
        ("name", "Grace"),
        ("date", day.as_str()),
        ("time", "10:00"),
    ];
    let (status, page) = t.sends("/calendar/new", "admin", &book).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Turn on Takes bookings in Hours.") && page.contains(hours),
        "{page}"
    );
    assert!(
        page.contains("value=\"Grace\""),
        "what was typed stays: {page}"
    );
    // Someone who cannot change that person's hours is told who can.
    let (_, page) = t.sends("/calendar/new", "member", &book).await;
    assert!(
        page.contains("Ask an admin to turn on Takes bookings in Hours."),
        "{page}"
    );
    assert!(!page.contains(hours), "{page}");
    let mut typed: Vec<(String, String)> = vec![
        ("who".into(), ADMIN_EMAIL.into()),
        ("takes".into(), "on".into()),
    ];
    for d in 0..5 {
        typed.push((format!("day{d}"), "on".into()));
        typed.push((format!("a{d}from"), "09:00".into()));
        typed.push((format!("a{d}to"), "17:00".into()));
    }
    let typed: Vec<(&str, &str)> = typed.iter().map(|(a, b)| (&**a, &**b)).collect();
    assert_eq!(
        t.sends("/calendar/hours", "admin", &typed).await.0,
        StatusCode::SEE_OTHER
    );
    assert!(
        !t.shown("/calendar/new", "admin")
            .await
            .contains("takes bookings yet")
    );
    let (status, to) = t.sends("/calendar/new", "admin", &book).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    // Never double booked: the same time again is refused as before.
    let mut again = book;
    again[0].1 = "another-key-for-a-booking";
    let (status, page) = t.sends("/calendar/new", "admin", &again).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        page.contains("Everyone on this booking type is already booked, blocked or busy then."),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_type_with_nobody_on_it_sends_an_admin_to_the_type() {
    let t = setup().await;
    t.shown("/today", "admin").await;
    // The type form refuses to save nobody, so only the database can hold such a type.
    t.sql("INSERT INTO booking_types (key, name, minutes, notice_minutes, created_at, updated_at) VALUES ('nobody0000000000000000', 'Empty', 30, 0, 1, 1)").await;
    let link = "href=\"/calendar/types/1\">Open booking type</a>";
    let day = day_ahead();
    let book = [
        ("request_key", "a-key-for-this-booking"),
        ("type_id", "1"),
        ("name", "Grace"),
        ("date", day.as_str()),
        ("time", "10:00"),
    ];
    let (status, refused) = t.sends("/calendar/new", "admin", &book).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for page in [
        t.shown("/calendar/types", "admin").await,
        t.shown("/calendar/new", "admin").await,
        refused,
    ] {
        assert!(
            page.contains("Nobody is on this booking type.")
                && page.contains("Add someone to it.")
                && page.contains(link),
            "{page}"
        );
        assert!(!page.contains("Ask an admin"), "{page}");
    }
    let (_, page) = t.sends("/calendar/new", "member", &book).await;
    assert!(
        page.contains("Ask an admin to add someone to it."),
        "{page}"
    );
    assert!(!page.contains(link), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_deal_keeps_what_was_typed_through_a_search_and_reads_money_as_written() {
    let t = setup().await;
    for name in ["Ada", "Grace"] {
        t.sends("/contacts", "member", &[("first_name", name)])
            .await;
    }
    // A list this short needs no search beside it.
    let page = t.shown("/pipeline/deals/new", "member").await;
    assert!(!page.contains("name=\"contact_q\""), "{page}");
    let page = t.shown("/pipeline/deals/new?contact_q=Ada", "member").await;
    assert!(
        page.contains("<label for=\"contact_q\">Find a contact</label>"),
        "{page}"
    );
    assert!(
        page.contains("formmethod=\"get\" formaction=\"/pipeline/deals/new\""),
        "{page}"
    );
    let found = t
        .shown("/pipeline/deals/new?once=x&contact_q=Grace&contact_id=&title=Kitchen+refit&value=%241%2C200&owner_email=&stage_id=2", "member")
        .await;
    for kept in [
        "value=\"Kitchen refit\"",
        "value=\"$1,200\"",
        "<option value=\"\" selected>Unassigned</option>",
        "<option value=\"2\" selected>",
        "<option value=\"2\" selected>Grace</option>",
    ] {
        assert!(found.contains(kept), "{kept}: {found}");
    }
    let add = |title: &'static str, value: &'static str, currency: &'static str| {
        let t = &t;
        async move {
            t.sends(
                "/pipeline/deals",
                "member",
                &[
                    ("contact_id", "1"),
                    ("stage_id", "1"),
                    ("title", title),
                    ("value", value),
                    ("currency", currency),
                ],
            )
            .await
        }
    };
    for (value, currency, cents) in [("$1,200", "USD", 120_000), ("$ 1,200.50", "", 120_050)] {
        let (status, to) = add("Deal", value, currency).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{value}: {to}");
        assert_eq!(
            t.sql_i64("SELECT value_cents FROM deals ORDER BY id DESC LIMIT 1")
                .await,
            cents,
            "{value}"
        );
    }
    // Another currency's sign is not quietly read as this one.
    for value in ["$", " $ ", "€5", "£", "£5", "$-5", "five"] {
        let currency = "USD";
        let (status, page) = add("Deal", value, currency).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert!(page.contains("Type a number, like 1200."), "{page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM deals").await, 2);
    // Without scripts, Enter in the search box sends the form: nothing is lost.
    let (status, page) = t
        .sends(
            "/pipeline/deals",
            "member",
            &[
                ("contact_q", "Grace"),
                ("contact_id", ""),
                ("stage_id", "1"),
                ("title", "Roof"),
                ("value", "10"),
                ("currency", "USD"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains(">Grace</option>") && !page.contains(">Ada</option>"),
        "{page}"
    );
    assert!(page.contains("value=\"Roof\""), "{page}");
}
