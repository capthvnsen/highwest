//! Moving an old account in, from a local stand-in that knows only what the move may ask.

use super::*;
use highwest::move_client::Trouble;
use highwest::move_data::{self, Moving};

const KEY: &str = "pit-a-made-up-key-0001";
const DAY: i64 = 86_400_000;

type Headers = Vec<(&'static str, String)>;

#[derive(Default)]
struct Old {
    calls: Vec<String>,
    contacts: Vec<Value>,
    notes: Vec<Value>,
    texts: Vec<Value>,
    emails: Vec<Value>,
    pipelines: Vec<Value>,
    deals: Vec<Value>,
    events: Vec<Value>,
    /// Answers given instead of the next ones asked for whose path holds the word.
    instead: Vec<(&'static str, u16, Headers, Value)>,
}

#[derive(Clone)]
struct Fake {
    old: Arc<Mutex<Old>>,
    url: String,
}

/// One moment for every stand-in, so two moves of the same account can be compared.
fn start() -> i64 {
    static AT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *AT.get_or_init(highwest::now_ms)
}

fn iso(at: i64) -> String {
    jiff::Timestamp::from_millisecond(at).unwrap().to_string()
}

impl Fake {
    async fn start(old: Old) -> Fake {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Fake {
            old: Arc::new(Mutex::new(old)),
            url: format!("http://{}", l.local_addr().unwrap()),
        };
        let f = fake.clone();
        let router = Router::new().fallback(move |req: Request<Body>| {
            let f = f.clone();
            async move { f.answer(req).await }
        });
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        fake
    }

    async fn answer(&self, req: Request<Body>) -> axum::response::Response {
        use axum::response::IntoResponse;
        let method = req.method().to_string();
        let path = req.uri().path().to_owned();
        let query: std::collections::HashMap<String, String> =
            form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
                .into_owned()
                .collect();
        let key = req.headers().get(header::AUTHORIZATION).cloned();
        let version = req.headers().get("version").cloned();
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let mut old = self.old.lock().unwrap();
        old.calls.push(format!("{method} {path}"));
        assert_eq!(key.unwrap(), format!("Bearer {KEY}"));
        assert_eq!(version.unwrap(), "v3");
        if let Some(at) = old.instead.iter().position(|i| path.contains(i.0)) {
            let (_, status, headers, body) = old.instead.remove(at);
            let mut res = (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
            for (name, value) in headers {
                res.headers_mut().insert(name, value.parse().unwrap());
            }
            return res;
        }
        let after = body["searchAfter"][0].as_u64().unwrap_or(0) as usize;
        // Two a page, so every list is read in pages.
        let page = |all: &[Value], mark: &str| -> Vec<Value> {
            let part = all.iter().enumerate().skip(after).take(2);
            part.map(|(i, v)| {
                let mut v = v.clone();
                v[mark] = json!([i + 1]);
                v
            })
            .collect()
        };
        let export = |all: &[Value]| {
            let at = |v: &Value| {
                v["dateAdded"]
                    .as_str()
                    .unwrap()
                    .parse::<jiff::Timestamp>()
                    .unwrap()
            };
            let within = |v: &&Value| {
                let bound = |name: &str| {
                    query
                        .get(name)
                        .map(|d| d.parse::<jiff::Timestamp>().unwrap())
                };
                bound("startDate").is_none_or(|d| at(v) >= d)
                    && bound("endDate").is_none_or(|d| at(v) <= d)
            };
            let mut found: Vec<Value> = all.iter().filter(within).cloned().collect();
            found.sort_by_key(|v| std::cmp::Reverse(at(v)));
            let from: usize = query.get("cursor").map_or(0, |c| c.parse().unwrap());
            let more = found.len() > from + 2;
            json!({ "total": found.len(),
                "messages": found.iter().skip(from).take(2).collect::<Vec<_>>(),
                "nextCursor": more.then(|| (from + 2).to_string()) })
        };
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let found = match (method.as_str(), parts.as_slice()) {
            ("GET", ["locations", "loc1"]) => {
                json!({ "location": { "id": "loc1", "companyId": "co1", "name": "Lane & Sons" } })
            }
            ("GET", ["users", "search"]) => json!({ "users": [
                { "id": "u1", "name": "Ada Lane", "email": "Member@example.com" },
                { "id": "u2", "name": "Gone: Bob", "email": "bob@example.com" } ] }),
            ("GET", ["locations", "loc1", "customFields"]) => json!({ "customFields": [
                { "id": "f1", "name": "Roof", "dataType": "SINGLE_OPTIONS", "picklistOptions": ["Tile", "Slate"] },
                { "id": "f2", "name": "Contract", "dataType": "FILE_UPLOAD" },
                { "id": "f3", "name": "SMS opt out", "dataType": "TEXT" } ] }),
            ("POST", ["contacts", "search"]) => {
                let marked = |v: &&Value| v["dnd"] == true;
                let total = if body["filters"][0].is_null() {
                    old.contacts.len()
                } else {
                    old.contacts.iter().filter(marked).count()
                };
                json!({ "contacts": page(&old.contacts, "searchAfter"), "total": total })
            }
            ("GET", ["contacts", "c1", "notes"]) => json!({ "notes": old.notes }),
            ("GET", ["contacts", _, "notes"]) => json!({ "notes": [] }),
            ("GET", ["contacts", "c1", "tasks"]) => json!({ "tasks": [
                { "id": "t1", "title": "Call back", "body": "<p>About the <b>roof</b></p>", "assignedTo": "u1",
                  "dueDate": "2031-03-01T18:00:00.000Z", "completed": false },
                { "id": "t2", "title": "Old one", "completed": true } ] }),
            ("GET", ["contacts", _, "tasks"]) => json!({ "tasks": [] }),
            ("GET", ["opportunities", "pipelines"]) => json!({ "pipelines": old.pipelines }),
            ("POST", ["opportunities", "search"]) => {
                let here: Vec<Value> = (old.deals.iter())
                    .filter(|d| d["pipelineId"] == body["filters"][0]["value"])
                    .cloned()
                    .collect();
                json!({ "opportunities": page(&here, "sort"), "total": here.len() })
            }
            ("GET", ["conversations", "messages", "export"]) => match query["channel"].as_str() {
                "SMS" => export(&old.texts),
                "Email" => export(&old.emails),
                other => panic!("{other}"),
            },
            ("GET", ["conversations", "messages", "email", id]) => json!({ "emailMessage": {
                "id": id, "contactId": "c1", "dateAdded": iso(start() - 3 * DAY), "subject": "Your quote",
                "body": "<style>p{}</style><p>Hello &amp; welcome</p><script>alert(1)</script>",
                "direction": "outbound", "status": "delivered", "userId": "u2",
                "from": "sam@example.com", "to": ["ada@example.com"] } }),
            ("GET", ["calendars"]) => json!({ "calendars": [
                { "id": "k1", "name": "Site visit", "slotDuration": 1, "slotDurationUnit": "hours" } ] }),
            ("GET", ["calendars", "events"]) => json!({ "events": old.events }),
            ("GET", ["workflows"]) => {
                json!({ "workflows": [{ "id": "w1", "name": "Hello", "status": "published" }] })
            }
            ("GET", ["workflows", "w1", "definition"]) => {
                json!({ "workflowId": "w1", "status": "published", "definition": { "a": 1 }, "warnings": [] })
            }
            other => panic!("not a call the move may make: {other:?}"),
        };
        let status = if path == "/opportunities/search" {
            201
        } else {
            200
        };
        (StatusCode::from_u16(status).unwrap(), Json(found)).into_response()
    }

    fn set(&self, f: impl FnOnce(&mut Old)) {
        f(&mut self.old.lock().unwrap());
    }
}

fn contact(id: &str, first: &str, email: &str, more: Value) -> Value {
    let mut v = json!({ "id": id, "firstName": first, "email": email, "dnd": false, "tags": [], "customFields": [],
        "dateAdded": "2024-05-01T10:00:00.000Z", "dateUpdated": "2024-06-01T10:00:00.000Z" });
    for (k, more) in more.as_object().unwrap() {
        v[k] = more.clone();
    }
    v
}

fn text(id: &str, contact: &str, at: i64, direction: &str, body: &str) -> Value {
    json!({ "id": id, "contactId": contact, "dateAdded": iso(at), "direction": direction, "status": "delivered",
        "body": body, "userId": "u1", "from": "+13035550101", "to": "+13035550102" })
}

fn an_account() -> Old {
    let now = start();
    // Three texts share one moment, more than a page of the stand-in.
    let same = now - 40 * DAY;
    let pipeline = |id: &str, name: &str| {
        json!({ "id": id, "name": name, "stages": [
            { "id": format!("{id}-b"), "name": "Quoted", "position": 1 },
            { "id": format!("{id}-a"), "name": "new", "position": 0 } ] })
    };
    let deal = |id: &str, stage: &str, status: &str, contact: Value| {
        json!({ "id": id, "name": format!("Deal {id}"), "monetaryValue": 1200.5, "pipelineId": "p1",
            "pipelineStageId": stage, "status": status, "contactId": contact, "assignedTo": "u1",
            "createdAt": "2024-05-02T10:00:00.000Z", "updatedAt": "2024-05-03T10:00:00.000Z",
            "lastStatusChangeAt": "2024-05-04T10:00:00.000Z" })
    };
    let event = |id: &str, contact: &str, at: i64, status: &str| {
        json!({ "id": id, "title": "Visit", "calendarId": "k1", "contactId": contact, "appointmentStatus": status,
            "assignedUserId": "u2", "startTime": iso(at), "endTime": iso(at + 3_600_000), "notes": "Ring twice" })
    };
    let hour = (now / 3_600_000 + 48) * 3_600_000;
    Old {
        contacts: vec![
            contact(
                "c1",
                "Ada",
                "Ada@example.com",
                json!({ "phone": "+13035550101", "assignedTo": "u1",
                "tags": ["vip"], "customFields": [{ "id": "f1", "value": "slate" }] }),
            ),
            contact(
                "c2",
                "Off",
                "off@example.com",
                json!({ "phone": "+13035550102", "dnd": true, "assignedTo": "u2" }),
            ),
            contact(
                "c3",
                "Mail",
                "mail@example.com",
                json!({ "phone": "+13035550103",
                "dndSettings": { "Email": { "status": "active" }, "SMS": { "status": "inactive" } } }),
            ),
            contact(
                "c4",
                "Odd",
                "odd@example.com",
                json!({ "phone": "+13035550104",
                "dndSettings": { "FB": { "status": "hmm" } } }),
            ),
            // Each address is another person's here, so the contact is skipped, and still said stop.
            contact(
                "c5",
                "Both",
                "first@example.com",
                json!({ "phone": "+13035550199",
                "dndSettings": { "SMS": { "status": "permanent" } } }),
            ),
            contact(
                "c6",
                "Field",
                "field@example.com",
                json!({ "phone": "+13035550106",
                "customFields": [{ "id": "f3", "value": "yes" }] }),
            ),
            contact(
                "c7",
                "Tag",
                "tag@example.com",
                json!({ "tags": ["Unsubscribed"] }),
            ),
        ],
        notes: vec![
            json!({ "id": "n1", "body": "<p>Likes <b>slate</b></p><p>Two dogs</p>", "userId": "u2",
            "dateAdded": "2024-05-05T10:00:00.000Z" }),
        ],
        texts: vec![
            text("m1", "c1", same, "inbound", "Is it <b>today</b>?"),
            text("m2", "c1", same, "outbound", "Yes"),
            text("m3", "c1", same, "inbound", "Great <i x=1"),
            text("m4", "c1", now - 50 * DAY, "inbound", "First"),
            text("m5", "c1", now - 400 * DAY, "inbound", "Too old"),
            text("m6", "nobody", now - 5 * DAY, "inbound", "Who?"),
        ],
        emails: vec![
            json!({ "id": "e0", "contactId": "c1", "dateAdded": iso(now - 3 * DAY), "direction": "outbound",
            "meta": { "email": { "messageIds": ["e1", "e2"] } } }),
        ],
        pipelines: vec![pipeline("p1", "Sales"), pipeline("p2", "Repairs")],
        deals: vec![
            deal("d1", "p1-b", "open", "c1".into()),
            deal("d2", "p1-a", "won", "c1".into()),
            deal("d3", "p1-a", "abandoned", "c1".into()),
            deal("d4", "p1-a", "open", Value::Null),
        ],
        events: vec![
            event("a1", "c1", hour, "confirmed"),
            event("a2", "c1", hour + 600_000, "confirmed"),
            event("a3", "c1", hour + DAY, "cancelled"),
        ],
        ..Default::default()
    }
}

async fn setup_move(old: Old) -> (T, Fake) {
    let fake = Fake::start(old).await;
    let mut t = setup().await;
    let keys = t.keys.url.clone();
    let s = Arc::new(AppState {
        db: t.db.clone(),
        statements: Statements::with_timing(ISS.into(), AUD.into(), keys, KeyTiming::default()),
        origin: ISS.into(),
        log: false,
        restore_marker: t.path.with_file_name(".restored-at"),
        wake: Arc::default(),
        seal: highwest::email::SealKey::from_secret(TEST_SECRET),
        endpoints: closed_endpoints(),
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: Moving::at(&fake.url),
        pending_texts: Default::default(),
        hooks: offline_hooks(),
        cx: offline_cx(),
        tests: Default::default(),
        stopped_at: Default::default(),
        home_url: None,
        public_api: true,
        key_hashes: t.db.call(|c| highwest::api::Hashes::read(c)).await.unwrap(),
        proxies: Default::default(),
        known: Default::default(),
        google: Default::default(),
    });
    t.app = app(s.clone());
    t.state = s;
    // Both are on the team, as signing in makes them.
    for role in ["admin", "member"] {
        t.get("/contacts", Some(&t.person(role))).await;
    }
    (t, fake)
}

async fn state(t: &T) -> String {
    t.sql_text("SELECT state || coalesce(': ' || problem, '') FROM moves")
        .await
}

/// Steps until there is nothing to do, or `most` of them, as if every wait had passed.
async fn run(t: &T, most: usize) {
    let mut now = highwest::now_ms();
    for _ in 0..most {
        match move_data::step(&t.state, now).await {
            Ok(Some(ms)) => now += ms,
            Ok(None) => return,
            Err(_) => panic!("a step failed"),
        }
    }
}

async fn connect(t: &T) {
    let (status, to) = t
        .sends(
            "/settings/move/check",
            "admin",
            &[("location", " loc1 "), ("token", KEY)],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    run(t, 1000).await;
    assert_eq!(state(t).await, "ready");
}

async fn go(t: &T) {
    let (status, to) = t
        .sends("/settings/move/start", "admin", &[("pipeline", "p1")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
}

async fn page(t: &T) -> String {
    let (status, _, page) = t.get("/settings/move", Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK);
    page
}

/// Everything a move writes, as one line a table, to compare before and after.
async fn everything(t: &T) -> String {
    let mut all = String::new();
    for (table, what) in [
        (
            "contacts",
            "id || first_name || coalesce(email, '') || coalesce(phone, '') || coalesce(owner_email, '') || created_at",
        ),
        ("contact_tags", "contact_id || tag"),
        ("contact_fields", "contact_id || value"),
        ("custom_fields", "name || kind"),
        ("notes", "contact_id || body || author || created_at"),
        ("tasks", "title || due_date || body || owner_email"),
        ("stages", "name || kind"),
        (
            "deals",
            "title || value_cents || stage_id || created_at || coalesce(closed_at, 0)",
        ),
        (
            "messages",
            "contact_id || channel || direction || body || created_at",
        ),
        ("bookings", "person_email || start_at || end_at || note"),
        ("booking_types", "name || minutes || enabled"),
        ("opt_outs", "channel || address || state"),
        ("events", "id || type"),
    ] {
        let rows = t
            .sql_text(&format!(
                "SELECT coalesce(group_concat(v, '; '), '') FROM (SELECT {what} AS v FROM {table} ORDER BY v)"
            ))
            .await;
        all.push_str(&format!("{table}: {rows}\n"));
    }
    all
}

const HERE_ALREADY: &str = "INSERT INTO contacts (first_name, email, phone, source, created_at, updated_at) VALUES
    ('First', 'first@example.com', NULL, 'manual', 1, 1), ('Second', NULL, '+13035550199', 'manual', 1, 1)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_account_moves_in_whole_and_twice_adds_nothing() {
    let (t, fake) = setup_move(an_account()).await;
    t.sql(HERE_ALREADY).await;
    let before = everything(&t).await;
    connect(&t).await;
    let seen = page(&t).await;
    assert!(seen.contains("7 contacts, with their notes"), "{seen}");
    assert!(
        seen.contains("1 of them is marked do not contact"),
        "{seen}"
    );
    assert!(
        seen.contains("Lane &amp; Sons") && seen.contains("Repairs, 0 deals"),
        "{seen}"
    );
    assert!(
        seen.contains("bob@example.com") && !seen.contains(KEY),
        "{seen}"
    );
    assert_eq!(
        everything(&t).await,
        before,
        "nothing is written before the button"
    );
    let (status, _) = t.sends("/settings/move/start", "admin", &[]).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a pipeline has to be picked"
    );
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    let after = everything(&t).await;

    let ada = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'ada@example.com'")
        .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT owner_email || ' ' || created_at || ' ' || text_consent || ' ' || source FROM contacts WHERE id = {ada}"
        ))
        .await,
        "member@example.com 1714557600000 none import"
    );
    assert_eq!(t.tags(ada).await, ["vip"]);
    assert_eq!(
        t.sql_text(&format!(
            "SELECT value FROM contact_fields WHERE contact_id = {ada}"
        ))
        .await,
        "Slate"
    );
    assert_eq!(
        t.sql_text("SELECT body || '|' || author || '|' || created_at FROM notes")
            .await,
        "Likes slate\nTwo dogs|Gone  Bob (old account)|1714903200000"
    );
    assert_eq!(
        t.sql_text(
            "SELECT title || '|' || body || '|' || due_date || '|' || owner_email FROM tasks"
        )
        .await,
        "Call back|About the roof|2031-03-01|member@example.com"
    );
    // Opt-outs, the unclear and the skipped among them, and nobody else's.
    assert_eq!(
        t.sql_text("SELECT group_concat(channel || ' ' || address, ', ') FROM (SELECT * FROM opt_outs WHERE state = 'out' ORDER BY channel, address)").await,
        "email mail@example.com, email odd@example.com, email off@example.com, email tag@example.com, \
         text +13035550102, text +13035550104, text +13035550106, text +13035550199"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE first_name = 'Both'")
            .await,
        0
    );
    // Deals: the stage of the same name is used, the other added, and closed ones closed then.
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(name, ',') FROM (SELECT name FROM stages ORDER BY position)"
        )
        .await,
        "New,Talking,Quoted,Won,Lost"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(d.title || ' ' || s.name || ' ' || d.value_cents || ' ' || coalesce(d.closed_at, '-'), ', ') FROM (SELECT * FROM deals ORDER BY title) d JOIN stages s ON s.id = d.stage_id").await,
        "Deal d1 Quoted 120050 -, Deal d2 Won 120050 1714816800000, Deal d3 Lost 120050 1714816800000"
    );
    // The conversation, in order, as history.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE channel = 'text'")
            .await,
        4
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE channel = 'email'")
            .await,
        2
    );
    let (_, _, talk) = t
        .get(&format!("/conversations/{ada}"), Some(&t.person("admin")))
        .await;
    for said in [
        "First",
        "Is it today?",
        "Great &lt;i x=1",
        "Ada Lane (old account) texted",
        "Hello &amp; welcome",
        "Your quote",
    ] {
        assert!(talk.contains(said), "{said}: {talk}");
    }
    for never in ["alert(1)", "Too old", "Sender not confirmed", "<i x=1"] {
        assert!(!talk.contains(never), "{never}");
    }
    // One appointment, in the calendar of whoever moved it in, on a booking type that is off.
    assert_eq!(
        t.sql_text("SELECT b.person_email || ' ' || b.note || ' ' || y.name || ' ' || y.minutes || ' ' || y.enabled FROM bookings b JOIN booking_types y ON y.id = b.type_id").await,
        "admin@example.com Ring twice Site visit 60 0"
    );
    let report = page(&t).await;
    for said in [
        "Deals whose contact isn't here",
        "Deal d4",
        "Messages whose contact isn't here",
        "already have something",
        "the phone another",
        "Contract",
        "Bring in changes",
    ] {
        assert!(
            report.contains(said)
                || report.contains(&said.replace('\'', "&#39;"))
                || said == "already have something",
            "{said}: {report}"
        );
    }
    assert!(
        report.contains("already has something in the calendar here"),
        "{report}"
    );

    // Again: the same account adds nothing, and what is new comes.
    let again = || async {
        t.sends("/settings/move/again", "admin", &[]).await;
        run(&t, 1000).await;
        go(&t).await;
        run(&t, 1000).await;
        assert_eq!(state(&t).await, "done");
    };
    again().await;
    assert_eq!(everything(&t).await, after);
    t.sql(&format!(
        "UPDATE contacts SET first_name = 'Mine', email = 'new@example.com' WHERE id = {ada}"
    ))
    .await;
    t.sql("DELETE FROM contacts WHERE email = 'tag@example.com'")
        .await;
    fake.set(|o| {
        o.contacts[0]["dndSettings"] = json!({ "Email": { "status": "active" } });
        o.contacts[0]["dateUpdated"] = iso(highwest::now_ms()).into();
        o.contacts
            .push(contact("c8", "Late", "late@example.com", json!({})));
        o.events[0]["appointmentStatus"] = "cancelled".into();
    });
    again().await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'late@example.com'")
            .await,
        1
    );
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM contacts WHERE email IN ('ada@example.com', 'tag@example.com')"
        )
        .await,
        0
    );
    assert_eq!(
        t.sql_text(&format!("SELECT first_name FROM contacts WHERE id = {ada}"))
            .await,
        "Mine"
    );
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM opt_outs WHERE address IN ('ada@example.com', 'new@example.com')"
        )
        .await,
        2,
        "both the address there and the one here"
    );
    assert!(page(&t).await.contains("changed in the old account since"));

    // Every call was a read. The stand-in answers no other, and these are all it was asked.
    for call in &fake.old.lock().unwrap().calls {
        assert!(
            call.starts_with("GET ")
                || call == "POST /contacts/search"
                || call == "POST /opportunities/search",
            "{call}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_in_tells_nobody_and_counts_as_nothing_new() {
    let mut old = an_account();
    let now = highwest::now_ms();
    // As if everything had happened this week.
    for c in &mut old.contacts {
        c["dateAdded"] = iso(now - 1000).into();
    }
    let (t, _fake) = setup_move(old).await;
    let added = t
        .live_workflow(json!({ "v": 2, "triggers": [{ "type": "contact_added" }, { "type": "tag_added", "tag": "vip" }],
            "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "ran", "next": null } } }))
        .await;
    t.sql(
        "INSERT INTO webhooks (url, events, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('https://example.com/hook', '[\"*\"]', x'00', 'on', 'x', 1, 1)",
    )
    .await;
    let numbers = |t: &T| {
        let db = t.db.clone();
        async move {
            let r = db
                .call(move |c| highwest::report::numbers(c, highwest::now_ms()))
                .await
                .unwrap();
            format!("{:?}", r.this)
        }
    };
    let quiet = numbers(&t).await;
    connect(&t).await;
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    t.drain(now + 60_000).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts").await,
        7,
        "it did move in"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {added}"
        ))
        .await,
        0
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM webhook_deliveries").await,
        0
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM team_alerts").await, 0);
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM messages WHERE state != 'discarded' OR sent_at IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM conversation_activity WHERE inbound_id > 0 OR reply_id > 0"
        )
        .await,
        0
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM conversation_activity")
            .await,
        1,
        "and yet it is listed"
    );
    assert_eq!(numbers(&t).await, quiet);
    let needs =
        t.db.call(move |c| highwest::calendar::needs_person(c, now))
            .await
            .unwrap();
    assert_eq!(needs.1, 0, "a moved appointment asks for nobody");
    assert_eq!(t.sql_i64("SELECT count(*) FROM bookings").await, 1);
    let (_, _, list) = t
        .get("/conversations?filter=unread", Some(&t.person("member")))
        .await;
    assert!(!list.contains("/conversations/1#latest\""), "{list}");
    let (_, _, list) = t.get("/conversations", Some(&t.person("member"))).await;
    assert!(list.contains("/conversations/1#latest\""), "{list}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_waits_when_told_to_goes_on_after_a_stop_and_ends_the_same() {
    let (whole, _f) = setup_move(an_account()).await;
    connect(&whole).await;
    go(&whole).await;
    run(&whole, 1000).await;

    let (t, fake) = setup_move(an_account()).await;
    connect(&t).await;
    go(&t).await;
    run(&t, 2).await;
    // A burst limit is waited out inside the step; a long one is kept, and the page says so.
    fake.set(|o| {
        o.instead.push((
            "contacts/search",
            429,
            vec![
                ("x-ratelimit-remaining", "0".into()),
                ("x-ratelimit-interval-milliseconds", "20".into()),
            ],
            Value::Null,
        ));
    });
    run(&t, 1).await;
    assert_eq!(
        t.sql_i64("SELECT data ->> '$.resume_at' IS NULL FROM moves")
            .await,
        1
    );
    fake.set(|o| {
        o.instead
            .push(("contacts/search", 503, vec![], Value::Null));
    });
    let now = highwest::now_ms();
    let wait = move_data::step(&t.state, now).await.ok().unwrap().unwrap();
    assert!(wait >= 5_000);
    let calls = fake.old.lock().unwrap().calls.len();
    let left = move_data::step(&t.state, now + 1)
        .await
        .ok()
        .unwrap()
        .unwrap();
    assert_eq!(left, wait - 1, "still waiting");
    assert_eq!(
        fake.old.lock().unwrap().calls.len(),
        calls,
        "and asking nothing"
    );
    assert!(page(&t).await.contains("goes on by itself"));
    let wake =
        t.db.call(move |c| move_data::next_wake(c, now))
            .await
            .unwrap();
    assert_eq!(wake, Some(now + wait), "the platform knows when to wake it");

    // Every step after that is one more start of the program: nothing is kept but the database.
    for n in 0..1000 {
        if state(&t).await == "done" {
            break;
        }
        assert!(n < 999);
        run(&t, 2).await;
    }
    // A cut-off connection to a database loses nothing either way: the two are the same.
    assert_eq!(everything(&t).await, everything(&whole).await);

    // A key that stops working stops it, says which permission, and Carry on goes on.
    t.sends("/settings/move/again", "admin", &[]).await;
    fake.set(|o| {
        o.instead.push((
            "calendars/events",
            401,
            vec![],
            json!({ "message": "not authorized for this scope" }),
        ));
    });
    run(&t, 1000).await;
    assert!(state(&t).await.contains("calendars/events.readonly"));
    let (status, _) = t
        .sends("/settings/move/carry-on", "admin", &[("token", "")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_day_long_limit_is_handed_back_not_slept_through() {
    let (t, fake) = setup_move(an_account()).await;
    fake.set(|o| {
        o.instead.push((
            "locations/loc1",
            429,
            vec![
                ("x-ratelimit-daily-remaining", "0".into()),
                ("x-ratelimit-daily-reset", "7200000".into()),
            ],
            Value::Null,
        ));
    });
    t.sends(
        "/settings/move/check",
        "admin",
        &[("location", "loc1"), ("token", KEY)],
    )
    .await;
    let wait = move_data::step(&t.state, highwest::now_ms())
        .await
        .ok()
        .unwrap()
        .unwrap();
    assert_eq!(wait, 7_200_000);
    assert_eq!(state(&t).await, "checking");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_is_sealed_admins_only_and_gone_at_the_end() {
    let (t, _fake) = setup_move(an_account()).await;
    for (path, form) in [
        ("check", vec![("location", "loc1"), ("token", KEY)]),
        ("start", vec![]),
        ("again", vec![]),
        ("carry-on", vec![]),
        ("finish", vec![]),
    ] {
        for role in ["member", "viewer"] {
            let (status, _) = t
                .sends(&format!("/settings/move/{path}"), role, &form)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    assert_eq!(
        t.get("/settings/move", Some(&t.person("member"))).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM moves").await, 0);
    for (location, token) in [
        ("loc1/../x", KEY),
        ("", KEY),
        ("loc1", "a b\r\nX: y zzz"),
        ("loc1", ""),
    ] {
        let (status, _) = t
            .sends(
                "/settings/move/check",
                "admin",
                &[("location", location), ("token", token)],
            )
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{location} {token}"
        );
    }

    connect(&t).await;
    let held = "SELECT coalesce(sum(instr(secret_sealed, CAST('pit-a-made' AS BLOB)) + instr(data, 'pit-a-made')), 0) FROM moves";
    assert_eq!(t.sql_i64(held).await, 0);
    assert_eq!(
        t.sql_i64("SELECT secret_sealed IS NOT NULL FROM moves")
            .await,
        1
    );
    // Cancelled halfway: the key goes, and a step already under way writes nothing.
    go(&t).await;
    run(&t, 2).await;
    t.sends("/settings/move/finish", "admin", &[]).await;
    assert_eq!(
        t.sql_i64("SELECT secret_sealed IS NULL FROM moves").await,
        1
    );
    let kept = everything(&t).await;
    run(&t, 1000).await;
    assert_eq!(everything(&t).await, kept);
    assert!(move_data::client(&t.state).await.ok().unwrap().is_none());
    assert!(page(&t).await.contains("Connect your GoHighLevel account"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflows_are_read_and_not_allowed_is_told_from_a_bad_key() {
    let (t, fake) = setup_move(an_account()).await;
    connect(&t).await;
    fake.set(|o| {
        let code = json!({ "statusCode": 403, "code": "WORKFLOW_API_NOT_ENABLED_FOR_LOCATION" });
        o.instead.push(("workflows/w2", 403, vec![], code));
        o.instead.push((
            "workflows/w3",
            403,
            vec![],
            json!({ "message": "no access" }),
        ));
        o.instead.push((
            "workflows/w4",
            302,
            vec![("location", "/contacts/c1/notes".into())],
            Value::Null,
        ));
    });
    let client = move_data::client(&t.state).await.ok().unwrap().unwrap();
    let found = tokio::task::spawn_blocking(move || {
        assert_eq!(client.workflows().unwrap()[0]["name"], "Hello");
        assert_eq!(client.workflow("w1").unwrap()["definition"]["a"], 1);
        assert_eq!(client.workflow("../users"), Err(Trouble::NotFound));
        // A redirect is never followed.
        assert_eq!(client.workflow("w4"), Err(Trouble::Temporary));
        (client.workflow("w2"), client.workflow("w3"))
    })
    .await
    .unwrap();
    assert_eq!(
        found,
        (Err(Trouble::WorkflowsNotEnabled), Err(Trouble::NoAccess))
    );
}
