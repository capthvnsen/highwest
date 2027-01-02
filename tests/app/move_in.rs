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
    /// More custom fields than the ones every account has.
    fields: Vec<Value>,
    forms: Vec<Value>,
    /// Each with its `definition`, which `export_off` keeps back as the real one does.
    workflows: Vec<Value>,
    export_off: bool,
    /// Contacts and deals start over after this many, and the marks with them.
    goes_round: Option<usize>,
    /// The marks go on all the same, so no two are alike.
    new_marks: bool,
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
        let asked = body["searchAfter"][0].as_u64().unwrap_or(0) as usize;
        let after = old.goes_round.map_or(asked, |n| asked % n);
        let marked = if old.new_marks { asked } else { after };
        // Two a page, so every list is read in pages.
        let page = |all: &[Value], mark: &str| -> Vec<Value> {
            let part = all.iter().enumerate().skip(after).take(2);
            part.map(|(i, v)| {
                let mut v = v.clone();
                v[mark] = json!([marked + i - after + 1]);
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
            ("GET", ["locations", "loc1", "customFields"]) => {
                let mut found = json!({ "customFields": [
                { "id": "f1", "fieldKey": "contact.roof", "name": "Roof", "dataType": "SINGLE_OPTIONS", "picklistOptions": ["Tile", "Slate"] },
                { "id": "f2", "name": "Contract", "dataType": "FILE_UPLOAD" },
                { "id": "f3", "name": "SMS opt out", "dataType": "TEXT" } ] });
                let all = found["customFields"].as_array_mut().unwrap();
                all.extend(old.fields.iter().cloned());
                found
            }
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
            ("GET", ["forms"]) => json!({ "forms": old.forms, "total": old.forms.len() }),
            ("GET", ["workflows"]) => {
                let each = old.workflows.iter();
                let each = each
                    .map(|w| json!({ "id": w["id"], "name": w["name"], "status": "published" }));
                json!({ "workflows": each.collect::<Vec<_>>() })
            }
            ("GET", ["workflows", id, "definition"]) => {
                if old.export_off {
                    let code = json!({ "statusCode": 403, "code": "WORKFLOW_API_NOT_ENABLED_FOR_LOCATION" });
                    return (StatusCode::FORBIDDEN, Json(code)).into_response();
                }
                let w = old.workflows.iter().find(|w| w["id"] == *id).unwrap();
                json!({ "workflowId": id, "status": "published", "definition": w["definition"], "warnings": [] })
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

/// A workflow of the old account that tags whoever is added.
fn workflow(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name, "definition": {
        "name": name, "settings": {}, "edges": [],
        "triggers": [{ "type": "contact_created", "name": "Contact created" }],
        "actions": [{ "id": "t", "type": "add_contact_tag", "name": "Tag it", "attributes": { "tags": ["seen"] } }] } })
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
        workflows: vec![workflow("w1", "Hello")],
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
        voice: Default::default(),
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
        .sends("/settings/move/start", "admin", &[("pipeline_p1", "yes")])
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_ticked_pipeline_comes_and_twice_adds_nothing() {
    let mut old = an_account();
    let mut won = old.deals[1].clone();
    won["id"] = "d9".into();
    won["name"] = "Repair won".into();
    won["pipelineId"] = "p2".into();
    won["pipelineStageId"] = "p2-a".into();
    let mut open = won.clone();
    open["id"] = "d10".into();
    open["name"] = "Repair open".into();
    open["pipelineStageId"] = "p2-b".into();
    open["status"] = "open".into();
    old.deals.extend([won, open]);
    let (t, _fake) = setup_move(old).await;
    let on_new = t
        .live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "deal_created" }], "start": "a",
            "nodes": { "a": { "type": "add_tag", "tag": "ran", "next": null } } }),
        )
        .await;
    t.sql(&format!(
        "UPDATE workflows SET settings = '{{\"reentry\":true}}' WHERE id = {on_new}"
    ))
    .await;
    connect(&t).await;
    let both = [("pipeline_p1", "yes"), ("pipeline_p2", "yes")];
    let go = async || {
        let (status, to) = t.sends("/settings/move/start", "admin", &both).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        run(&t, 1000).await;
        assert_eq!(state(&t).await, "done");
    };
    go().await;
    let placed =
        "SELECT group_concat(d.title || ' in ' || p.name || ' ' || s.name, ', ' ORDER BY d.title)
        FROM deals d JOIN stages s ON s.id = d.stage_id JOIN pipelines p ON p.id = s.pipeline_id
        WHERE d.title LIKE 'Repair%'";
    assert_eq!(
        t.sql_text(placed).await,
        "Repair open in Repairs Quoted, Repair won in Repairs Won"
    );
    let stages =
        "SELECT group_concat(p.name || ' ' || s.name, ', ' ORDER BY p.position, s.position)
        FROM stages s JOIN pipelines p ON p.id = s.pipeline_id WHERE p.name = 'Repairs'";
    let (placed_then, stages_then) = (t.sql_text(placed).await, t.sql_text(stages).await);
    t.drain(highwest::now_ms() + 60_000).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    let after = everything(&t).await;
    t.sends("/settings/move/again", "admin", &[]).await;
    run(&t, 1000).await;
    go().await;
    assert_eq!(everything(&t).await, after);
    assert_eq!(t.sql_text(placed).await, placed_then);
    assert_eq!(t.sql_text(stages).await, stages_then);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM pipelines").await, 2);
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
        seen.contains("Lane &amp; Sons") && seen.contains("Repairs, 0 opportunities"),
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
        "Opportunities whose contact isn't here",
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
async fn moved_history_rings_no_phone_and_brings_no_photos() {
    let mut old = an_account();
    old.texts[0]["attachments"] = json!(["https://files.example.com/roof.jpg"]);
    let (t, _fake) = setup_move(old).await;
    t.sql(
        "INSERT INTO phones (email, name, endpoint, p256dh, auth, created_at)
         VALUES ('admin@example.com', 'Phone', 'https://push.example.com/1', x'00', x'00', 1)",
    )
    .await;
    moved_in(&t).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE direction = 'in' AND moved = 1")
            .await,
        3
    );
    for none in ["phone_news", "phone_notices", "photos"] {
        let rows = t.sql_i64(&format!("SELECT count(*) FROM {none}")).await;
        assert_eq!(rows, 0, "{none}");
    }
    // One that arrives here is news to the same phone.
    t.sql(
        "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, body, state, created_at)
         VALUES (1, 'text', 'in', '+13035550101', '+14155550100', 'Hello', 'received', 1)",
    )
    .await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM phone_news").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_appointment_starts_nothing_when_it_ends() {
    let (t, _fake) = setup_move(an_account()).await;
    let def = json!({ "v": 2, "triggers": [{ "type": "booking_ended" }],
        "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "review", "next": null } } });
    // Live since before the move, not since the helper's moment, which is years ahead.
    let ended =
        t.db.call(move |c| {
            let (id, _) = highwest::engine::create(c, "Review", &def, ADMIN, 1)?;
            highwest::engine::publish(c, id, ADMIN, 1)?;
            highwest::engine::switch(c, id, true, ADMIN, 1)?;
            Ok(id)
        })
        .await
        .unwrap();
    assert_eq!(
        t.sql_text(&format!("SELECT state FROM workflows WHERE id = {ended}"))
            .await,
        "on"
    );
    connect(&t).await;
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    let end = t.sql_i64("SELECT end_at FROM bookings").await;
    t.drain(end + 60_000).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {ended}"
        ))
        .await,
        0
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'booking_ended'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_appointment_rescheduled_here_is_an_ordinary_booking() {
    let mut old = an_account();
    old.events.truncate(1);
    let (t, _fake) = setup_move(old).await;
    let def = json!({ "v": 2, "triggers": [{ "type": "booking_ended" }],
        "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "review", "next": null } } });
    t.db.call(move |c| {
        let (id, _) = highwest::engine::create(c, "Review", &def, ADMIN, 1)?;
        highwest::engine::publish(c, id, ADMIN, 1)?;
        highwest::engine::switch(c, id, true, ADMIN, 1)
    })
    .await
    .unwrap();
    moved_in(&t).await;
    let told =
        "Leave reminders and follow-ups for the appointments that moved in on in the old account";
    assert!(page(&t).await.contains(told));
    // Its booking type needs someone who takes bookings first, as any does.
    t.sql(
        "INSERT OR REPLACE INTO calendar_people (email, takes_bookings) VALUES ('admin@example.com', 1);
         INSERT OR IGNORE INTO booking_type_people (type_id, email) SELECT id, 'admin@example.com' FROM booking_types",
    )
    .await;
    t.db.call(|c| {
        let (id, revision, start) =
            c.query_row("SELECT id, revision, start_at FROM bookings", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?))
            })?;
        let now = highwest::now_ms();
        let done = highwest::calendar::reschedule(
            c,
            id,
            revision,
            None,
            start + DAY,
            ADMIN,
            now,
            &Default::default(),
        )?;
        assert!(done.is_ok(), "{:?}", done.err().map(|e| e.message));
        Ok(())
    })
    .await
    .unwrap();
    assert!(!page(&t).await.contains(told), "none is left to look after");
    let end = t.sql_i64("SELECT end_at FROM bookings").await;
    t.drain(end + 60_000).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 1);
    // And looking again brings no second one.
    once_more(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM bookings").await, 1);
}

/// A daily workflow, on and due since midnight, for whoever hasn't written in five days.
async fn chase(t: &T) {
    let def = json!({ "v": 2, "triggers": [{ "type": "daily", "at": "00:00",
            "when": { "all": [{ "field": "reply", "op": "none", "value": 5 }] } }],
        "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "quiet", "next": null } } });
    t.db.call(move |c| {
        let (id, problems) = highwest::engine::create(c, "Chase <them>", &def, ADMIN, 1)?;
        assert!(problems.is_empty(), "{problems:?}");
        highwest::engine::publish(c, id, ADMIN, 1)?;
        highwest::engine::switch(c, id, true, ADMIN, 1)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_waits_until_the_move_has_ended_or_is_stuck() {
    let runs = "SELECT count(*) FROM runs";
    for ends in ["done", "stopped", "cancelled", "stuck"] {
        let (t, fake) = setup_move(an_account()).await;
        t.contact_at("here@example.com", ADMIN, 1).await;
        connect(&t).await;
        chase(&t).await;
        go(&t).await;
        // Every contact is here, and no message yet.
        run(&t, 6).await;
        assert_eq!(state(&t).await, "moving");
        assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 8);
        assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
        let now = highwest::now_ms() + 1000;
        t.drain(now).await;
        assert_eq!(t.sql_i64(runs).await, 0, "{ends}: nobody, moved in or not");
        let wake =
            t.db.call(move |c| highwest::engine::next_wake(c, now))
                .await
                .unwrap();
        assert!(wake.is_some_and(|at| at > now), "and it doesn't spin");
        match ends {
            "stopped" => fake.set(|o| {
                let refused = json!({ "message": "not authorized for this scope" });
                o.instead.push(("/notes", 401, vec![], refused));
            }),
            "cancelled" => {
                t.sends("/settings/move/finish", "admin", &[]).await;
            }
            "stuck" => {
                t.sql("UPDATE moves SET updated_at = updated_at - 26 * 3600000")
                    .await;
            }
            _ => {}
        }
        if ends != "stuck" {
            run(&t, 1000).await;
            assert_ne!(state(&t).await, "moving");
        }
        t.drain(now).await;
        assert_eq!(t.sql_i64(runs).await, 8, "{ends}: late, the same day");
        t.drain(now + 60_000).await;
        assert_eq!(t.sql_i64(runs).await, 8, "{ends}: and once");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_workflow_already_on_counts_replies_sent_to_the_old_account() {
    let mut old = an_account();
    let now = highwest::now_ms();
    old.texts = vec![
        text("m1", "c1", now - DAY, "inbound", "Yes please"),
        text("m2", "c3", now - 10 * DAY, "inbound", "Long ago"),
        text("m3", "c4", now - DAY, "outbound", "Are you there?"),
    ];
    let (t, _fake) = setup_move(old).await;
    connect(&t).await;
    let warns = "On and running every day";
    assert!(!page(&t).await.contains(warns));
    chase(&t).await;
    let seen = page(&t).await;
    assert!(
        seen.contains(&format!("{warns}: Chase &lt;them&gt;")),
        "{seen}"
    );
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    t.drain(highwest::now_ms() + 60_000).await;
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(first_name, ' ') FROM (SELECT first_name FROM contacts k
             JOIN contact_tags g ON g.contact_id = k.id AND g.tag = 'quiet' ORDER BY first_name)"
        )
        .await,
        "Both Field Mail Odd Off Tag",
        "everyone but Ada, who wrote yesterday"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_never_comes_to_an_end_is_left_and_said() {
    // The same page again, two pages in turn, and page after page with a new mark.
    for (round, new_marks) in [(2, false), (4, false), (4, true)] {
        let (t, fake) = setup_move(an_account()).await;
        connect(&t).await;
        fake.set(|o| {
            o.goes_round = Some(round);
            o.new_marks = new_marks;
        });
        t.sends("/settings/move/consent", "admin", &[("tag", "vip")])
            .await;
        run(&t, 1000).await;
        assert_eq!(state(&t).await, "ready", "{round} {new_marks}");
        assert!(page(&t).await.contains("there may be more"));
        go(&t).await;
        run(&t, 1000).await;
        assert_eq!(state(&t).await, "done", "{round} {new_marks}");
        let report = page(&t).await;
        for what in ["contacts", "opportunities"] {
            let said = format!("list of {what} didn't come to an end");
            assert!(report.contains(&said), "{round} {new_marks}: {report}");
        }
        let calls = fake.old.lock().unwrap().calls.clone();
        let read = calls.iter().filter(|c| c.ends_with("/search")).count();
        // Marks that come back are seen long before the most pages there can be.
        assert_eq!(read < 40, !new_marks, "{round} {new_marks}: {read}");
    }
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
    assert!(page(&t).await.contains("Connect your "));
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
        assert_eq!(
            client.workflow("w1").unwrap()["definition"]["name"],
            "Hello"
        );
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

// ---- Workflows, in the same move ----------------------------------------------------------------

const LIST: &str = "/settings/move/workflows";
/// How many workflows a new HighWest starts with.
const STARTERS: i64 = 6;

async fn admin_page(t: &T, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    page
}

async fn moved_in(t: &T) {
    connect(t).await;
    go(t).await;
    run(t, 1000).await;
    assert_eq!(state(t).await, "done");
}

async fn once_more(t: &T) {
    t.sends("/settings/move/again", "admin", &[]).await;
    run(t, 1000).await;
    go(t).await;
    run(t, 1000).await;
    assert_eq!(state(t).await, "done");
}

/// Nothing a move brings is on, has run, or has sent.
async fn nothing_began(t: &T) {
    t.drain(highwest::now_ms() + 60_000).await;
    for none in [
        "SELECT count(*) FROM workflows WHERE state = 'on' OR live_version_id IS NOT NULL",
        "SELECT count(*) FROM runs",
        "SELECT count(*) FROM messages WHERE state != 'discarded' OR sent_at IS NOT NULL",
        "SELECT count(*) FROM webhook_deliveries",
        "SELECT count(*) FROM team_alerts",
    ] {
        assert_eq!(t.sql_i64(none).await, 0, "{none}");
    }
}

async fn draft(t: &T, name: &str) -> Value {
    let draft = t
        .sql_text(&format!(
            "SELECT draft FROM workflows WHERE name = '{name}' AND deleted_at IS NULL"
        ))
        .await;
    serde_json::from_str(&draft).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflows_come_last_as_drafts_that_name_what_came_before_them() {
    let mut old = an_account();
    let from = |id: &str, file: &str| {
        let v = super::move_workflows::fixture(file)["definition"].clone();
        json!({ "id": id, "name": v["name"], "definition": v })
    };
    // The file's own pipeline, as the account lists it.
    let mut first = from("w2", "cold_email");
    for a in first["definition"]["actions"].as_array_mut().unwrap() {
        if a["type"] == "update_opportunity" {
            a["attributes"]["pipelineId"] = "p1".into();
        }
    }
    old.workflows = vec![from("w1", "new_lead"), first];
    old.forms = vec![json!({ "id": "form-quote", "name": "Quote form" })];
    old.fields = vec![
        json!({ "id": "f8", "name": "Where from", "fieldKey": "contact.campaign", "dataType": "TEXT" }),
        json!({ "id": "f9", "name": "Last reply", "fieldKey": "contact.last_reply", "dataType": "TEXT" }),
    ];
    // Its stage is in the pipeline that comes; one of the same name in the other never counts.
    let stage = |id: &str| json!({ "id": id, "name": "Site survey", "position": 7 });
    for (n, id) in ["stage-talking", "stage-other"].into_iter().enumerate() {
        old.pipelines[n]["stages"]
            .as_array_mut()
            .unwrap()
            .push(stage(id));
    }
    let mut other = from("w3", "cold_email");
    other["name"] = "Other pipeline".into();
    other["definition"]["name"] = "Other pipeline".into();
    for a in other["definition"]["actions"].as_array_mut().unwrap() {
        if a["type"] == "update_opportunity" {
            a["attributes"]["pipelineId"] = "p2".into();
            a["attributes"]["pipelineStageId"] = "stage-other".into();
        }
    }
    old.workflows.push(other);
    let (t, _fake) = setup_move(old).await;
    t.sql("INSERT INTO forms (id, key, name, fields, created_at, updated_at) VALUES (7, 'AAAAAAAAAAAAAAAAAAAAAA', 'Quote form', '{}', 1, 1)").await;
    connect(&t).await;
    let seen = page(&t).await;
    assert!(
        seen.contains("3 workflows, as drafts that are off"),
        "{seen}"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflow_moves").await,
        0,
        "nothing is written before the button"
    );
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    nothing_began(&t).await;

    let lead = draft(&t, "New website lead").await;
    assert_eq!(lead["triggers"][0]["formId"], 7, "{lead}");
    let cold = draft(&t, "Cold email reply").await.to_string();
    let survey = t
        .sql_i64("SELECT id FROM stages WHERE name = 'Site survey'")
        .await;
    assert!(cold.contains(&format!("\"stageId\":{survey}")), "{cold}");
    assert!(
        cold.contains("where_from") && cold.contains("last_reply"),
        "{cold}"
    );
    let other = draft(&t, "Other pipeline").await.to_string();
    assert!(!other.contains(&format!("\"stageId\":{survey}")), "{other}");
    let row = t
        .sql_i64("SELECT id FROM workflow_moves WHERE old_id = 'w3'")
        .await;
    let one = admin_page(&t, &format!("{LIST}/{row}")).await;
    assert!(one.contains("Repairs: Site survey"), "{one}");

    let hub = page(&t).await;
    assert!(hub.contains("3 drafts to check and publish"), "{hub}");
    assert!(!hub.contains("Before you finish"), "{hub}");
    for link in [LIST, "/settings/texts/move", "/settings/email#moving"] {
        assert!(hub.contains(&format!("href=\"{link}\"")), "{link}: {hub}");
    }
    let list = admin_page(&t, LIST).await;
    assert!(
        list.contains("href=\"/settings/move\"") && !list.contains("Not moved"),
        "{list}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflows_the_old_account_keeps_back_are_listed_for_an_agent_and_it_says_why() {
    let mut old = an_account();
    old.export_off = true;
    old.workflows.push(workflow("w2", "Quote chaser"));
    let (t, fake) = setup_move(old).await;
    connect(&t).await;
    let why = "The old system doesn't let HighWest read this account's workflows";
    let says = |page: &str| page.replace("&#39;", "'").contains(why);
    let seen = page(&t).await;
    assert!(
        says(&seen) && !seen.contains("as drafts that are off"),
        "{seen}"
    );
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done", "everything else came");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 7);
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflows").await, STARTERS);
    let hub = page(&t).await;
    assert!(says(&hub) && hub.contains("Before you finish"), "{hub}");
    assert!(hub.contains("2 of 2 not moved"), "{hub}");
    let list = admin_page(&t, LIST).await;
    assert!(
        says(&list) && list.contains("- Hello\n- Quote chaser"),
        "{list}"
    );
    assert_eq!(list.matches("Not moved").count(), 2, "{list}");
    let asked = |fake: &Fake| {
        let calls = &fake.old.lock().unwrap().calls;
        calls.iter().filter(|c| c.ends_with("/definition")).count()
    };
    assert_eq!(asked(&fake), 1, "once is enough to know");
    // Switched on later, they come.
    fake.set(|o| o.export_off = false);
    once_more(&t).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows").await,
        STARTERS + 2
    );
    assert!(!page(&t).await.contains("Before you finish"));
    nothing_began(&t).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_workflow_that_fails_holds_back_no_other_and_twice_adds_nothing() {
    let mut old = an_account();
    old.workflows = [
        ("w1", "One"),
        ("w2", "Two"),
        ("w3", "Three"),
        ("w4", "Four"),
        ("w5", "Five"),
    ]
    .map(|(id, name)| workflow(id, name))
    .into();
    old.workflows[4]["definition"] = json!({ "name": "Five" });
    let (t, fake) = setup_move(old).await;
    // One typed by hand before is the same one, not another.
    t.sends(&format!("{LIST}/names"), "admin", &[("names", "four")])
        .await;
    connect(&t).await;
    fake.set(|o| {
        o.instead.push(("workflows/w2", 404, vec![], Value::Null));
        for _ in 0..4 {
            o.instead.push(("workflows/w3", 500, vec![], Value::Null));
        }
    });
    go(&t).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    assert!(fake.old.lock().unwrap().instead.is_empty());
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows").await,
        STARTERS + 2
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflow_moves").await, 5);
    let hub = page(&t).await;
    for said in ["3 of 5 not moved", "Three", "Before you finish"] {
        assert!(hub.contains(said), "{said}: {hub}");
    }

    // Again: what failed comes, and what a person did to the first is kept.
    t.sql("UPDATE workflows SET name = 'Mine' WHERE name = 'One'")
        .await;
    once_more(&t).await;
    let all = "SELECT group_concat(id || name, ', ') FROM (SELECT * FROM workflows ORDER BY id)";
    let whole = t.sql_text(all).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM workflows").await,
        STARTERS + 4
    );
    assert!(whole.contains("Mine") && !whole.contains("One"), "{whole}");
    once_more(&t).await;
    assert_eq!(t.sql_text(all).await, whole);
    assert!(page(&t).await.contains("1 of 5 not moved"));

    // One deleted here stays deleted, until it is taken off the list.
    t.db.call(|c| {
        let id = c.query_row("SELECT id FROM workflows WHERE name = 'Two'", [], |r| {
            r.get(0)
        })?;
        highwest::engine::delete(c, id, "person:admin@example.com", 5).map(|_| ())
    })
    .await
    .unwrap();
    let live = "SELECT count(*) FROM workflows WHERE deleted_at IS NULL";
    once_more(&t).await;
    assert_eq!(t.sql_i64(live).await, STARTERS + 3);
    let list = admin_page(&t, LIST).await;
    assert!(
        list.contains("Deleted here") && !list.contains("- Two"),
        "{list}"
    );
    assert!(page(&t).await.contains("1 of 5 not moved"));
    let row = t
        .sql_i64("SELECT id FROM workflow_moves WHERE old_id = 'w2'")
        .await;
    t.sends(&format!("{LIST}/{row}/remove"), "admin", &[]).await;
    once_more(&t).await;
    assert_eq!(t.sql_i64(live).await, STARTERS + 4);
    nothing_began(&t).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_key_what_is_left_still_shows_and_nothing_more_comes() {
    let (t, fake) = setup_move(an_account()).await;
    assert!(page(&t).await.contains("None on the list yet"));
    connect(&t).await;
    go(&t).await;
    run(&t, 2).await;
    let hub = page(&t).await;
    assert!(
        hub.contains("Workflows come last: 1 workflow hasn&#39;t moved")
            || hub.contains("Workflows come last: 1 workflow hasn't moved"),
        "{hub}"
    );
    t.sends("/settings/move/finish", "admin", &[]).await;
    let calls = fake.old.lock().unwrap().calls.len();
    run(&t, 1000).await;
    assert_eq!(fake.old.lock().unwrap().calls.len(), calls);
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflows").await, STARTERS);
    let hub = page(&t).await;
    assert!(
        hub.contains("1 of 1 not moved") && hub.contains("Cancelled partway"),
        "{hub}"
    );
    let list = admin_page(&t, LIST).await;
    assert!(
        list.contains("- Hello") && list.contains("with a key to the old account"),
        "{list}"
    );
    // The same key again picks it up, and finishing after that leaves the draft.
    moved_in(&t).await;
    t.sends("/settings/move/finish", "admin", &[]).await;
    assert_eq!(
        t.sql_i64("SELECT secret_sealed IS NULL FROM moves").await,
        1
    );
    let hub = page(&t).await;
    assert!(
        hub.contains("Moved in") && hub.contains("1 draft to check and publish"),
        "{hub}"
    );
    nothing_began(&t).await;
}

// ---- Who agreed to texts --------------------------------------------------------------------

/// People whose tag says yes, and why it can't count for most of them.
fn who_agreed() -> Old {
    let yes = |id: &str, phone: &str, more: Value| {
        let mut v = contact(id, id, &format!("{id}@example.com"), more);
        v["phone"] = phone.into();
        v["tags"] = json!(["Texts OK"]);
        v
    };
    let mut plain = yes("quiet", "+13035550117", json!({}));
    plain["tags"] = json!([]);
    Old {
        contacts: vec![
            yes("fine", "+13035550111", json!({})),
            yes("stopped", "+13035550112", json!({ "dnd": true })),
            yes("decided", "+13035550113", json!({})),
            yes("abroad", "+442079460000", json!({})),
            yes("out", "+13035550115", json!({})),
            yes(
                "field",
                "+13035550116",
                json!({ "customFields": [{ "id": "f1", "value": "Slate" }] }),
            ),
            plain,
        ],
        ..Default::default()
    }
}

const DECISIONS: &str =
    "INSERT INTO contacts (first_name, phone, source, text_consent_note, created_at, updated_at)
      VALUES ('Decided', '+13035550113', 'manual', 'Said no at the counter', 1, 1);
    INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
      VALUES ('text', '+13035550115', 'out', 'keyword', 1, 1)";

const AGREED: &str = "SELECT coalesce(group_concat(phone, ' '), '') FROM (SELECT phone FROM contacts WHERE text_consent = 'yes' ORDER BY phone)";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_to_texts_comes_only_when_picked_and_vouched_for() {
    // Nothing picked, picked and not ticked, and ticked.
    for (picked, ticked, want) in [
        (false, true, ""),
        (true, false, ""),
        (true, true, "+13035550111 +13035550116"),
    ] {
        let (t, _fake) = setup_move(who_agreed()).await;
        t.sql(DECISIONS).await;
        let before = everything(&t).await;
        connect(&t).await;
        let seen = page(&t).await;
        assert!(
            seen.contains("No consent to texts comes over") && !seen.contains("name=\"consent\""),
            "{seen}"
        );
        if picked {
            let (status, _) = t
                .sends("/settings/move/consent", "admin", &[("tag", " texts ok ")])
                .await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            run(&t, 1000).await;
            assert_eq!(state(&t).await, "ready");
            let seen = page(&t).await;
            assert!(
                seen.contains("2 text consents to record") && seen.contains("name=\"consent\""),
                "{seen}"
            );
            assert_eq!(everything(&t).await, before, "counting records nothing");
            assert_eq!(t.sql_text(AGREED).await, "");
        }
        let tick: &[(&str, &str)] = match (picked, ticked) {
            (true, true) => &[("consent", "yes"), ("consent_yes", "texts ok")],
            _ => &[],
        };
        t.sends("/settings/move/start", "admin", tick).await;
        run(&t, 1000).await;
        assert_eq!(state(&t).await, "done");
        assert_eq!(t.sql_text(AGREED).await, want, "{picked} {ticked}");
        assert_eq!(t.sql_i64("SELECT count(*) FROM move_consents").await, 0);
        assert_eq!(
            t.sql_text("SELECT text_consent_note FROM contacts WHERE phone = '+13035550113'")
                .await,
            "Said no at the counter"
        );
        if !want.is_empty() {
            let note = t
                .sql_text("SELECT text_consent_note FROM contacts WHERE phone = '+13035550111'")
                .await;
            assert!(
                note.starts_with("Moved in by admin@example.com, ")
                    && note.ends_with(": the tag \u{201c}texts ok\u{201d} in the old account"),
                "{note}"
            );
        }
        nothing_began(&t).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_can_be_a_custom_fields_value_and_is_never_guessed() {
    let mut old = who_agreed();
    old.contacts[0]["customFields"] = json!([{ "id": "f1", "value": ["Tile", "slate"] }]);
    old.contacts[6]["customFields"] = json!([{ "id": "f1", "value": "Tile" }]);
    let (t, fake) = setup_move(old).await;
    connect(&t).await;
    for wrong in [
        &[][..],
        &[("tag", "x"), ("field", "f1"), ("yes", "y")],
        &[("field", "f1")],
    ] {
        let (status, _) = t.sends("/settings/move/consent", "admin", wrong).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{wrong:?}");
    }
    for role in ["member", "viewer"] {
        let (status, _) = t
            .sends("/settings/move/consent", role, &[("tag", "x")])
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let form = [("field", "f1"), ("yes", "Slate")];
    t.sends("/settings/move/consent", "admin", &form).await;
    run(&t, 1000).await;
    assert!(page(&t).await.contains("2 text consents to record"));
    // One of them says otherwise there before the button is pressed.
    fake.set(|o| o.contacts[0]["customFields"] = json!([]));
    let tick = [
        ("consent", "yes"),
        ("consent_field", "f1"),
        ("consent_yes", "Slate"),
    ];
    t.sends("/settings/move/start", "admin", &tick).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    assert_eq!(t.sql_text(AGREED).await, "+13035550116");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tick_counts_only_for_the_record_it_was_shown_with() {
    let (t, _fake) = setup_move(who_agreed()).await;
    connect(&t).await;
    let pick = |form: &'static [(&str, &str)]| {
        let t = &t;
        async move {
            t.sends("/settings/move/consent", "admin", form).await;
            run(t, 1000).await;
            page(t).await
        }
    };
    let seen = pick(&[("tag", "texts ok")]).await;
    assert!(
        seen.contains("name=\"consent_field\" value=\"\"")
            && seen.contains("name=\"consent_yes\" value=\"texts ok\""),
        "{seen}"
    );
    // Someone else picks another record while that page is open.
    let seen = pick(&[("field", "f1"), ("yes", "Slate")]).await;
    assert!(
        seen.contains("name=\"consent_field\" value=\"f1\""),
        "{seen}"
    );
    for old in [
        &[("consent", "yes"), ("consent_yes", "texts ok")][..],
        &[("consent", "yes"), ("consent_yes", "Slate")],
        &[("consent", "yes")],
    ] {
        let (status, _) = t.sends("/settings/move/start", "admin", old).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{old:?}");
        assert_eq!(state(&t).await, "ready", "and nothing started");
    }
    let shown = [
        ("consent", "yes"),
        ("consent_field", "f1"),
        ("consent_yes", "Slate"),
    ];
    let (status, _) = t.sends("/settings/move/start", "admin", &shown).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    run(&t, 1000).await;
    assert_eq!(t.sql_text(AGREED).await, "+13035550116");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_message_leaves_out_who_opted_out_there_and_texts_only_who_agreed() {
    let (t, _fake) = setup_move(who_agreed()).await;
    t.sql(DECISIONS).await;
    connect(&t).await;
    t.sends("/settings/move/consent", "admin", &[("tag", "texts ok")])
        .await;
    run(&t, 1000).await;
    let tick = [("consent", "yes"), ("consent_yes", "texts ok")];
    t.sends("/settings/move/start", "admin", &tick).await;
    run(&t, 1000).await;
    assert_eq!(state(&t).await, "done");
    for (channel, address, want) in [
        ("text", "phone", "+13035550111 +13035550116"),
        (
            "email",
            "email",
            "abroad@example.com decided@example.com field@example.com fine@example.com out@example.com quiet@example.com",
        ),
    ] {
        t.sql(&format!(
            "INSERT INTO group_messages (channel, q, tag, owner, subject, preview, body, designed, created_by, created_at)
             VALUES ('{channel}', '', '', '', 'Hello', '', 'Hello', 0, 'x', 1)"
        ))
        .await;
        let ids =
            t.db.call(|c| {
                let id = c.query_row("SELECT max(id) FROM group_messages", [], |r| r.get(0))?;
                let g = highwest::groups::get(c, id)?.unwrap();
                Ok(highwest::groups::who(c, &g)?.ids)
            })
            .await
            .unwrap();
        let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
        assert_eq!(
            t.sql_text(&format!(
                "SELECT coalesce(group_concat(a, ' '), '') FROM (SELECT {address} AS a FROM contacts WHERE id IN ({}) ORDER BY a)",
                ids.join(",")
            ))
            .await,
            want,
            "{channel}"
        );
    }
}

// ---- A contact's own details ----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addresses_birthdays_and_second_numbers_come_as_custom_fields_when_in_use() {
    let account = || Old {
        contacts: vec![
            contact(
                "c1",
                "Ada",
                "ada@example.com",
                json!({ "address": "1 Mill Lane", "city": "Denver", "state": "CO", "postalCode": "80014",
                    "country": "US", "dateOfBirth": "1965-09-25T00:00:00.000Z", "phone": "+13035550101",
                    "additionalEmails": [{ "email": "ada@example.com" }, { "email": "ada@work.example" }],
                    "additionalPhones": [{ "phone": "+13035550102", "phoneLabel": "Home" }] }),
            ),
            contact("c2", "Bo", "bo@example.com", json!({ "country": "US" })),
        ],
        ..Default::default()
    };
    let (t, _fake) = setup_move(account()).await;
    moved_in(&t).await;
    let values = "SELECT group_concat(v, '|') FROM (SELECT k.first_name || ' ' || f.name || ' ' || f.kind || ': ' || v.value AS v
        FROM contact_fields v JOIN custom_fields f ON f.id = v.field_id JOIN contacts k ON k.id = v.contact_id ORDER BY f.name)";
    assert_eq!(
        t.sql_text(values).await,
        "Ada Address text: 1 Mill Lane, Denver, CO 80014, US|Ada Birthday date: 1965-09-25|\
         Ada Other contact details long: Email: ada@work.example\nPhone: +13035550102"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM custom_fields WHERE name = 'Website'")
            .await,
        0,
        "nobody has one"
    );
    let after = everything(&t).await;
    once_more(&t).await;
    assert_eq!(everything(&t).await, after);

    // No room for another field: the contact comes, and the report says what stayed.
    let (t, _fake) = setup_move(account()).await;
    t.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 99)
         INSERT INTO custom_fields (key, name, kind, created_at) SELECT 'k' || i, 'K' || i, 'text', 1 FROM n",
    )
    .await;
    moved_in(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 2);
    assert_eq!(t.sql_i64("SELECT count(*) FROM custom_fields").await, 100);
    let hub = page(&t).await;
    assert!(
        hub.contains("There is room for 100 fields") && hub.contains("Address; Birthday"),
        "{hub}"
    );
}
