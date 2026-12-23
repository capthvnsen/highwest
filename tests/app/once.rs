//! A form that creates something creates it once, however often it is sent. Every form is read
//! from the page as a browser gets it, then posted with its hidden fields.

use super::*;

/// The hidden fields of the page's first form posting to `action`, with what the person typed.
pub(super) fn filled(page: &str, action: &str, typed: &[(&str, &str)]) -> String {
    restored(page, action, typed, "")
}

/// `filled` as hw.js leaves the form after `lost`, a send that got no answer: the hidden fields
/// marked `data-keep` come back as they were sent.
fn restored(page: &str, action: &str, typed: &[(&str, &str)], lost: &str) -> String {
    let start = page
        .find(&format!("method=\"post\" action=\"{action}\""))
        .unwrap_or_else(|| panic!("no form posts to {action} in {page}"));
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    let attr = |tag: &str, name: &str| {
        let rest = tag.split(&format!("{name}=\"")).nth(1)?;
        Some(rest[..rest.find('"')?].to_owned())
    };
    let mut pairs: Vec<(String, String)> = form
        .split("<input")
        .skip(1)
        .map(|rest| &rest[..rest.find('>').unwrap()])
        .filter(|tag| tag.contains("type=\"hidden\""))
        .filter_map(|tag| {
            let name = attr(tag, "name")?;
            let kept = tag
                .contains(" data-keep")
                .then(|| form_urlencoded::parse(lost.as_bytes()).find(|(k, _)| *k == name))
                .flatten();
            let value = match kept {
                Some((_, value)) => value.into_owned(),
                None => attr(tag, "value").unwrap_or_default(),
            };
            Some((name, value))
        })
        .filter(|(name, _)| typed.iter().all(|(k, _)| k != name))
        .collect();
    pairs.extend(typed.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (&**k, &**v)).collect();
    form_body(&pairs)
}

impl T {
    pub(super) async fn page_of_admin(&self, path: &str) -> String {
        let (status, _, page) = self.get(path, Some(&self.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        page
    }

    pub(super) async fn submit(
        &self,
        role: &str,
        path: &str,
        body: &str,
    ) -> (StatusCode, String, String) {
        let tok = self.person(role);
        let (status, h, page) = self
            .post_form(path, &tok, Some(ISS), Some("same-origin"), body)
            .await;
        let to = h
            .get(header::LOCATION)
            .map_or("", |v| v.to_str().unwrap())
            .to_owned();
        (status, to, page)
    }

    /// Sends one filled form twice at once and once more later: one row, and the same answer
    /// each time.
    pub(super) async fn once(&self, path: &str, body: &str, count: &str) {
        let before = self.sql_i64(count).await;
        let (a, b) = tokio::join!(
            self.submit("admin", path, body),
            self.submit("admin", path, body)
        );
        let later = self.submit("admin", path, body).await;
        assert_eq!(self.sql_i64(count).await, before + 1, "{path}");
        assert!(a.0.is_success() || a.0.is_redirection(), "{path}: {}", a.2);
        assert_eq!((a.0, &a.1), (b.0, &b.1), "{path}: {}", b.2);
        assert_eq!((a.0, &a.1), (later.0, &later.1), "{path}: {}", later.2);
    }

    /// The first answer to `body` was lost and the page reloaded: sending again from there is
    /// the same send, so nothing new is made.
    async fn resent_after_reload(
        &self,
        page: &str,
        path: &str,
        typed: &[(&str, &str)],
        body: &str,
        count: &str,
    ) {
        let before = self.sql_i64(count).await;
        let again = restored(&self.page_of_admin(page).await, path, typed, body);
        assert_eq!(
            again, body,
            "{path}: the reloaded form sends something else"
        );
        self.submit("admin", path, &again).await;
        assert_eq!(self.sql_i64(count).await, before, "{path} after a reload");
    }

    /// `once` for the form on `page`, then the same words on a freshly opened page, which is
    /// meant, and makes a second.
    pub(super) async fn creates_once(
        &self,
        page: &str,
        path: &str,
        typed: &[(&str, &str)],
        count: &str,
    ) {
        let body = filled(&self.page_of_admin(page).await, path, typed);
        self.once(path, &body, count).await;
        self.resent_after_reload(page, path, typed, &body, count)
            .await;
        let before = self.sql_i64(count).await;
        let again = filled(&self.page_of_admin(page).await, path, typed);
        let (status, _, answer) = self.submit("admin", path, &again).await;
        assert!(status.is_redirection(), "{path}: {answer}");
        assert_eq!(
            self.sql_i64(count).await,
            before + 1,
            "{path} from a new page"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_creating_form_sent_twice_creates_once() {
    let t = setup().await;
    t.creates_once(
        "/contacts/new",
        "/contacts",
        &[("first_name", "Mary")],
        "SELECT count(*) FROM contacts",
    )
    .await;
    let id = first_contact_id(&t).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '+13035550142', text_consent = 'yes' WHERE id = {id}"
    ))
    .await;
    let contact = format!("/contacts/{id}");
    t.creates_once(
        &contact,
        &format!("{contact}/notes"),
        &[("body", "Called")],
        "SELECT count(*) FROM notes",
    )
    .await;
    t.creates_once(
        &contact,
        &format!("{contact}/tasks"),
        &[("title", "Send quote")],
        "SELECT count(*) FROM tasks",
    )
    .await;
    t.creates_once(
        &contact,
        &format!("{contact}/consent"),
        &[("consent", "yes"), ("note", "At the counter")],
        "SELECT count(*) FROM activity WHERE action LIKE '%consent%'",
    )
    .await;
    // A tag is already held once; what must not double is its line in the history.
    let body = filled(
        &t.page_of_admin(&contact).await,
        &format!("{contact}/tags"),
        &[("tag", "wedding"), ("action", "add")],
    );
    t.once(
        &format!("{contact}/tags"),
        &body,
        "SELECT count(*) FROM activity WHERE action LIKE '%tag%'",
    )
    .await;

    let stage = t.sql_i64("SELECT min(id) FROM stages").await.to_string();
    let contact_id = id.to_string();
    t.creates_once(
        "/pipeline/deals/new",
        "/pipeline/deals",
        &[
            ("contact_id", &contact_id),
            ("title", "Cake"),
            ("value", "100"),
            ("currency", "USD"),
            ("stage_id", &stage),
        ],
        "SELECT count(*) FROM deals",
    )
    .await;
    let deal = format!(
        "/pipeline/deals/{}",
        t.sql_i64("SELECT min(id) FROM deals").await
    );
    t.creates_once(
        &deal,
        &format!("{deal}/notes"),
        &[("body", "Quoted")],
        "SELECT count(*) FROM notes",
    )
    .await;
    t.creates_once(
        &deal,
        &format!("{deal}/tasks"),
        &[("title", "Follow up")],
        "SELECT count(*) FROM tasks",
    )
    .await;

    // A second block over the first is refused anyway; sent twice it must not answer that.
    let body = filled(
        &t.page_of_admin("/calendar/block").await,
        "/calendar/block",
        &[
            ("person", "admin@example.com"),
            ("from", "2099-03-02T09:00"),
            ("until", "2099-03-02T10:00"),
        ],
    );
    let count = "SELECT count(*) FROM bookings WHERE kind = 'block'";
    t.once("/calendar/block", &body, count).await;
    t.resent_after_reload(
        "/calendar/block",
        "/calendar/block",
        &[
            ("person", "admin@example.com"),
            ("from", "2099-03-02T09:00"),
            ("until", "2099-03-02T10:00"),
        ],
        &body,
        count,
    )
    .await;
    t.creates_once(
        "/calendar/types/new",
        "/calendar/types",
        &[
            ("name", "Intro"),
            ("minutes", "30"),
            ("person", "admin@example.com"),
            ("gap", "0"),
            ("notice", "0"),
            ("ahead", "60"),
            ("enabled", "on"),
        ],
        "SELECT count(*) FROM booking_types",
    )
    .await;
    // A booking carries its own key already (K1).
    t.db.call(|c| {
        let hours = (0..7).map(|d| (d, 540, 1020)).collect();
        let saved = highwest::calendar::save_hours(
            c,
            "admin@example.com",
            true,
            &hours,
            "person:admin@example.com",
            1,
        )?;
        assert!(saved.is_ok());
        Ok(())
    })
    .await
    .unwrap();
    let kind = t
        .sql_i64("SELECT min(id) FROM booking_types")
        .await
        .to_string();
    let day = jiff::Timestamp::from_millisecond(highwest::now_ms() + 7 * 86_400_000)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::get("Etc/UTC").unwrap())
        .date()
        .to_string();
    let body = filled(
        &t.page_of_admin("/calendar/new").await,
        "/calendar/new",
        &[
            ("type_id", &kind),
            ("name", "Ada Lovelace"),
            ("date", &day),
            ("time", "10:00"),
        ],
    );
    let count = "SELECT count(*) FROM bookings WHERE kind = 'booking'";
    t.submit("admin", "/calendar/new", &body).await;
    t.submit("admin", "/calendar/new", &body).await;
    assert_eq!(t.sql_i64(count).await, 1);

    t.creates_once(
        "/settings/forms",
        "/settings/forms",
        &[],
        "SELECT count(*) FROM forms",
    )
    .await;
    t.creates_once(
        "/workflows",
        "/workflows",
        &[],
        "SELECT count(*) FROM workflows",
    )
    .await;
    // A second add is refused as stale anyway; sent twice it must not answer that. The list
    // view puts a query on the form's address.
    let flow = t.sql_i64("SELECT min(id) FROM workflows").await;
    for (action, panel, part) in [
        ("add", "after=&key=start", "nodes"),
        ("add-trigger", "panel=trigger", "triggers"),
    ] {
        let path = format!("/workflows/{flow}/{action}?view=list");
        let page = format!("/workflows/{flow}?{panel}&view=list");
        let count = format!(
            "SELECT count(*) FROM workflows, json_each(workflows.draft, '$.{part}') WHERE workflows.id = {flow}"
        );
        let body = filled(&t.page_of_admin(&page).await, &path, &[]);
        t.once(&path, &body, &count).await;
        t.resent_after_reload(&page, &path, &[], &body, &count)
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_click_on_connect_or_import_answers_the_same_both_times() {
    for (path, form) in [
        ("/settings/email", MAILGUN_FORM),
        ("/settings/texts", texts::TWILIO_FORM),
    ] {
        let t = if path == "/settings/email" {
            setup_email().await.0
        } else {
            texts::text_parts(Some(TEST_SECRET)).await.0
        };
        let body = filled(&t.page_of_admin(path).await, path, form);
        t.once(path, &body, "SELECT count(*) FROM connections")
            .await;
    }

    let t = setup().await;
    let csv = b"first_name,email\nNew,new@example.com\n";
    let (status, _, preview) = t
        .post_csv(
            "/settings/import-export/preview",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "contacts.csv",
            csv,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let path = "/settings/import-export/import";
    // A reload of the preview sends the file again and gets a new import, so this form goes as
    // the browser's own: reloading after a lost answer sends exactly the same again.
    assert!(
        preview.contains(&format!("method=\"post\" action=\"{path}\" data-native")),
        "{preview}"
    );
    let body = filled(&preview, path, &[]);
    let (a, b) = tokio::join!(
        t.submit("admin", path, &body),
        t.submit("admin", path, &body)
    );
    for (status, _, page) in [a, b] {
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("1 contact added"), "{page}");
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_click_on_send_sends_one_message() {
    let (t, _fake) = mail_setup().await;
    let id = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let contact = format!("/contacts/{id}");
    t.creates_once(
        &contact,
        &format!("{contact}/email"),
        &[("subject", "Hello"), ("body", "Your cake is ready")],
        "SELECT count(*) FROM messages",
    )
    .await;
    // Someone new who wrote in: both clicks land on the contact the first one made.
    t.reply("email", "stranger@example.com", "Hello").await;
    let message = t.sql_i64("SELECT max(id) FROM messages").await;
    let path = format!("/today/senders/{message}");
    let body = filled(
        &t.page_of_admin("/today").await,
        &path,
        &[("choice", "add")],
    );
    t.once(
        &path,
        &body,
        "SELECT count(*) FROM contacts WHERE email = 'stranger@example.com'",
    )
    .await;

    let (t, _fake) = texts::text_setup("twilio").await;
    let id = t
        .texter("ada@example.com", "Ada", "+14155550123", true)
        .await;
    let contact = format!("/contacts/{id}");
    t.creates_once(
        &contact,
        &format!("{contact}/text"),
        &[("body", "Your cake is ready"), ("seen", "1")],
        "SELECT count(*) FROM messages",
    )
    .await;
}

// The stand-in network the webhook tests use exists only in debug builds.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_click_adds_one_webhook_and_queues_one_test() {
    let t = super::webhooks::resolving().await;
    // With scripts on, the second click is not sent at all while the first is out, so the page
    // with the secret is not replaced.
    assert!(include_str!("../../assets/hw.js").contains("if (flight?.out) return;"));
    let path = "/settings/apps";
    let body = filled(
        &t.page_of_admin("/settings/apps/new").await,
        path,
        &[("url", "https://good.example/hook"), ("everything", "on")],
    );
    // The page with the signing secret is answered once: the second click, and sending the form
    // again later, are only told it was done.
    let (a, b) = tokio::join!(
        t.submit("admin", path, &body),
        t.submit("admin", path, &body)
    );
    let later = t.submit("admin", path, &body).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM webhooks").await, 1);
    let (shown, told): (Vec<_>, Vec<_>) = [a, b, later]
        .into_iter()
        .partition(|(_, _, page)| page.contains("whsec_"));
    assert_eq!((shown.len(), told.len()), (1, 2), "{shown:?} {told:?}");
    assert_eq!(shown[0].0, StatusCode::OK);
    for (status, _, page) in told {
        assert_eq!(status, StatusCode::CONFLICT, "{page}");
        assert!(page.contains("That webhook is already added."), "{page}");
    }
    let again = restored(
        &t.page_of_admin("/settings/apps/new").await,
        path,
        &[("url", "https://good.example/hook"), ("everything", "on")],
        &body,
    );
    assert_eq!(again, body, "the reloaded form sends something else");
    t.creates_once(
        "/settings/apps/1",
        "/settings/apps/1/test",
        &[],
        "SELECT count(*) FROM webhook_deliveries",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_accepted_form_is_remembered_and_only_for_its_sender() {
    let t = setup().await;
    t.add("admin", "first_name=Ann&email=taken%40example.com")
        .await;
    let page = t.page_of_admin("/contacts/new").await;
    let body = filled(
        &page,
        "/contacts",
        &[("first_name", "Bo"), ("email", "taken@example.com")],
    );
    assert_eq!(
        t.submit("admin", "/contacts", &body).await.0,
        StatusCode::CONFLICT
    );
    // Once the reason is gone, the same form goes through.
    t.sql("UPDATE contacts SET email = NULL").await;
    assert_eq!(
        t.submit("admin", "/contacts", &body).await.0,
        StatusCode::SEE_OTHER
    );
    // Someone else sending it gets their own answer, not a replay.
    assert_eq!(
        t.submit("viewer", "/contacts", &body).await.0,
        StatusCode::FORBIDDEN
    );
    // A post without a key is taken as it comes.
    for _ in 0..2 {
        t.submit("admin", "/contacts", "first_name=Cy").await;
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE first_name = 'Cy'")
            .await,
        2
    );
    // A kept key with the words changed after a reload is a new send, never the first answer.
    let first = filled(&page, "/contacts", &[("first_name", "Di")]);
    let edited = first.replace("first_name=Di", "first_name=Dee");
    assert_ne!(first, edited);
    for body in [&first, &edited] {
        assert_eq!(
            t.submit("admin", "/contacts", body).await.0,
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE first_name IN ('Di', 'Dee')")
            .await,
        2
    );
}
