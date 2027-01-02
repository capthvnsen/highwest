//! Phone notifications. The phones and their push services are inside this process, and read
//! what they are sent with their own keys, as a browser does.

use super::calendar::{SAM, team_with};
use super::import_export::import_csv;
use super::texts::{ADA_PHONE, text_parts};
use super::*;
use aes_gcm::Aes128Gcm;
use aes_gcm::aead::{Aead, KeyInit};
use highwest::calendar::{self, Booked, Customer};
use highwest::{push, time};
use hkdf::Hkdf;
use p256::elliptic_curve::point::AffineCoordinates;
use p256::{PublicKey, SecretKey};
use sha2::Sha256;

type Posted = (axum::http::HeaderMap, Vec<u8>);

/// A phone and the service that reaches it.
#[derive(Clone)]
pub(super) struct Phone {
    host: &'static str,
    key: SecretKey,
    got: Arc<Mutex<Vec<Posted>>>,
    status: Arc<Mutex<u16>>,
}

impl Phone {
    pub(super) async fn start(host: &'static str, ip: &'static str) -> Phone {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        DNS.name(host, &[&[ip]]);
        DNS.at(ip, l.local_addr().unwrap());
        let phone = Phone {
            host,
            key: SecretKey::from_slice(&[7; 32]).unwrap(),
            got: Arc::default(),
            status: Arc::new(Mutex::new(201)),
        };
        let p = phone.clone();
        let router = Router::new().fallback(move |req: Request<Body>| {
            let p = p.clone();
            async move {
                let (parts, body) = req.into_parts();
                let body = to_bytes(body, 8192).await.unwrap().to_vec();
                p.got.lock().unwrap().push((parts.headers, body));
                StatusCode::from_u16(*p.status.lock().unwrap()).unwrap()
            }
        });
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        phone
    }

    fn answers(&self, status: u16) {
        *self.status.lock().unwrap() = status;
    }

    pub(super) fn form(&self, words: bool) -> String {
        let endpoint = format!("https://{}/send/1", self.host);
        let mut form = vec![
            ("endpoint", endpoint),
            ("p256dh", B64.encode(self.key.public_key().to_sec1_bytes())),
            ("auth", B64.encode([3u8; 16])),
        ];
        if words {
            form.push(("words", "yes".into()));
        }
        form_body(
            &form
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>(),
        )
    }

    /// What it was sent since the last look, opened with its key (RFC 8291).
    fn read(&self) -> Vec<Value> {
        let got = std::mem::take(&mut *self.got.lock().unwrap());
        got.iter()
            .map(|(h, body)| {
                assert_eq!(h["content-encoding"], "aes128gcm");
                assert!(h.contains_key("ttl"));
                let by = h[header::AUTHORIZATION].to_str().unwrap();
                assert!(by.starts_with("vapid t=") && by.contains(", k="), "{by}");
                let (salt, ours, sealed) = (&body[..16], &body[21..86], &body[86..]);
                let shared = (PublicKey::from_sec1_bytes(ours).unwrap().to_projective()
                    * *self.key.to_nonzero_scalar())
                .to_affine()
                .x();
                let mine = self.key.public_key().to_sec1_bytes();
                let info = [&b"WebPush: info\0"[..], &mine, ours].concat();
                let (mut ikm, mut key, mut nonce) = ([0; 32], [0; 16], [0; 12]);
                let open = Hkdf::<Sha256>::new(Some(&[3; 16]), &shared);
                open.expand(&info, &mut ikm).unwrap();
                let open = Hkdf::<Sha256>::new(Some(salt), &ikm);
                open.expand(b"Content-Encoding: aes128gcm\0", &mut key)
                    .unwrap();
                open.expand(b"Content-Encoding: nonce\0", &mut nonce)
                    .unwrap();
                let plain = Aes128Gcm::new(&key.into())
                    .decrypt(&nonce.into(), sealed)
                    .unwrap();
                assert_eq!(plain.last(), Some(&2));
                serde_json::from_slice(&plain[..plain.len() - 1]).unwrap()
            })
            .collect()
    }

    pub(super) fn titles(&self) -> Vec<String> {
        let read = self.read();
        read.iter()
            .map(|n| n["title"].as_str().unwrap().into())
            .collect()
    }
}

impl T {
    fn named_person(&self, email: &str) -> String {
        let mut claims = person_claims("member");
        claims["email"] = email.into();
        sign(&self.key, head("bw-person+jwt"), claims)
    }

    async fn phone_on(&self, email: &str, phone: &Phone, words: bool) -> (StatusCode, String) {
        let tok = self.named_person(email);
        let (status, _, page) = self
            .post_form("/phone", &tok, Some(ISS), None, &phone.form(words))
            .await;
        (status, page)
    }

    /// A turned on phone, past its first "Notifications are on".
    pub(super) async fn has_on(&self, email: &str, phone: &Phone, words: bool) {
        let (status, page) = self.phone_on(email, phone, words).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(phone.titles(), ["Notifications are on"]);
    }

    /// A message in or, when `state` is waiting, one to approve. Returns its id.
    pub(super) async fn message(
        &self,
        contact: Option<i64>,
        state: &'static str,
        body: &'static str,
    ) -> i64 {
        let way = if state == "waiting" { "out" } else { "in" };
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, body, state, author, created_at)
                     VALUES (?1, 'text', ?2, ?3, '+14155550100', ?4, ?5, 'provider', ?6)",
                    rusqlite::params![contact, way, ADA_PHONE, body, state, highwest::now_ms()],
                )?;
                Ok(c.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    pub(super) async fn tell(&self, after: i64) -> usize {
        push::pass(&self.state, highwest::now_ms() + after)
            .await
            .unwrap()
    }

    async fn phones(&self) -> i64 {
        self.db
            .call(|c| c.query_row("SELECT count(*) FROM phones", [], |r| r.get(0)))
            .await
            .unwrap()
    }
}

async fn setup_phones() -> (T, i64) {
    let (t, _) = text_parts(Some(TEST_SECRET)).await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, false).await;
    (t, ada)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_rings_with_the_name_and_with_the_words_only_when_chosen() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-a.example", "93.184.216.61").await;
    t.has_on("max@example.com", &max, false).await;
    t.message(Some(ada), "received", "my gate code is 4411")
        .await;
    let wake =
        t.db.call(|c| engine::next_wake(c, highwest::now_ms()))
            .await;
    assert!(wake.unwrap().is_some(), "HighWest would sleep on it");
    assert_eq!(t.tell(0).await, 1);
    let url = format!("/conversations/{ada}#latest");
    assert_eq!(
        max.read(),
        [json!({ "title": "Ada", "body": "New text", "tag": url, "url": url, "waiting": 1 })]
    );
    assert_eq!(t.tell(0).await, 0, "once is enough");

    // Saving the choice again sends no second hello.
    assert_eq!(
        t.phone_on("max@example.com", &max, true).await.0,
        StatusCode::SEE_OTHER
    );
    t.message(Some(ada), "received", "are you\nopen?").await;
    t.tell(0).await;
    let read = max.read();
    assert_eq!((read.len(), &read[0]["body"]), (1, &json!("are you open?")));

    // A number nobody knows yet is on Today.
    t.message(None, "received", "hello").await;
    t.tell(0).await;
    let read = max.read();
    assert_eq!(
        (&read[0]["title"], &read[0]["url"]),
        (&json!("(415) 555-0123"), &json!("/today"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_hears_else_the_people_team_alerts_go_to_else_everyone() {
    let (t, ada) = setup_phones().await;
    let (max, bo) = (
        Phone::start("push-b.example", "93.184.216.62").await,
        Phone::start("push-c.example", "93.184.216.63").await,
    );
    t.has_on("max@example.com", &max, false).await;
    t.has_on("bo@example.com", &bo, false).await;
    let hear = async || {
        t.message(Some(ada), "received", "hello").await;
        t.tell(0).await;
        (max.titles().len(), bo.titles().len())
    };
    assert_eq!(hear().await, (1, 1));
    let bo_id =
        t.db.call(|c| {
            c.query_row(
                "SELECT id FROM staff WHERE email = 'bo@example.com'",
                [],
                |r| r.get::<_, i64>(0),
            )
        })
        .await
        .unwrap();
    let def = json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "alert_team", "channel": "email", "people": [bo_id], "toOwner": false,
               "subject": "Lead", "body": "New lead", "next": null } } });
    t.sql(&format!(
        "INSERT INTO workflows (id, name, draft, created_at, updated_at) VALUES (900, 'Alert', '{{}}', 1, 1);
         INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at)
           VALUES (900, 900, 1, '{def}', 'person:max@example.com', 1);
         UPDATE workflows SET state = 'on', live_version_id = 900 WHERE id = 900"
    ))
    .await;
    assert_eq!(hear().await, (0, 1));
    t.sql("UPDATE contacts SET owner_email = 'max@example.com'")
        .await;
    assert_eq!(hear().await, (1, 0));
    // An owner away for weeks may be off the team where HighWest can't see it.
    t.sql("UPDATE staff SET last_seen_at = 1 WHERE email = 'max@example.com'")
        .await;
    assert_eq!(hear().await, (0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_to_approve_ring_once_and_then_together() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-d.example", "93.184.216.64").await;
    t.has_on("max@example.com", &max, false).await;
    let first = t.message(Some(ada), "waiting", "one").await;
    t.tell(0).await;
    let read = max.read();
    assert_eq!(read[0]["title"], "Ada");
    assert_eq!(read[0]["body"], "Waiting for your approval");
    assert_eq!(read[0]["url"], format!("/messages/{first}"));
    let sent = t.message(Some(ada), "waiting", "two").await;
    for body in ["three", "four"] {
        t.message(Some(ada), "waiting", body).await;
    }
    assert_eq!(t.tell(0).await, 0);
    t.sql(&format!(
        "UPDATE messages SET state = 'discarded' WHERE id = {sent}"
    ))
    .await;
    assert_eq!(t.tell(16 * 60_000).await, 1);
    let read = max.read();
    assert_eq!(read[0]["title"], "2 messages wait for your approval");
    assert_eq!(read[0]["url"], "/today");
    assert_eq!(t.tell(40 * 60_000).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_rings_for_what_is_seen_old_or_asks_to_stop() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-e.example", "93.184.216.65").await;
    t.has_on("max@example.com", &max, false).await;
    for done in [
        "UPDATE messages SET handled_at = 1",
        "UPDATE messages SET flag = 'stop'",
        "UPDATE messages SET auto_reply = 1",
        "UPDATE messages SET created_at = created_at - 3700000",
    ] {
        t.message(Some(ada), "received", "hello").await;
        t.sql(done).await;
        assert_eq!(t.tell(0).await, 0, "{done}");
        t.sql("DELETE FROM messages").await;
    }
    // A workflow's message from before a restore comes in parked, and a restore parks the queued.
    let old = "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, waiting_reason, created_at)
               VALUES (1, 'text', 'out', '+14155550123', 'hello'";
    let now = highwest::now_ms();
    t.sql(&format!("{old}, 'waiting', 'restore', {now})")).await;
    t.sql(&format!("{old}, 'queued', NULL, {now})")).await;
    t.sql("UPDATE messages SET state = 'waiting', waiting_reason = 'restore'")
        .await;
    assert_eq!(t.tell(0).await, 0, "parked by a restore");
    let id = t.message(Some(ada), "received", "hello").await;
    t.sql(&format!(
        "INSERT INTO conversation_reads (contact_id, user_email, last_read_message_id, read_at) VALUES ({ada}, 'max@example.com', {id}, 1)"
    ))
    .await;
    assert_eq!(t.tell(0).await, 0, "read already");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_phone_is_left_alone_and_a_silent_service_is_tried_again() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-f.example", "93.184.216.66").await;
    t.has_on("max@example.com", &max, false).await;
    max.answers(503);
    t.message(Some(ada), "received", "hello").await;
    let mut tries = 0;
    for minutes in [0, 2, 8, 25, 50] {
        tries += t.tell(minutes * 60_000).await;
    }
    assert_eq!((tries, t.phones().await), (4, 1));
    max.answers(410);
    t.message(Some(ada), "received", "hello again").await;
    let bo = Phone::start("push-k.example", "93.184.216.71").await;
    t.has_on("bo@example.com", &bo, false).await;
    t.sql("UPDATE contacts SET owner_email = 'max@example.com'")
        .await;
    bo.read();
    // What the dead one never showed goes to whoever is next.
    assert_eq!(t.tell(0).await, 2);
    assert_eq!(bo.titles(), ["Ada"]);
    assert_eq!(t.sql_i64("SELECT sum(gone) FROM phones").await, 1);
    let own = t.named_person("max@example.com");
    let (_, _, page) = t.get("/phone", Some(&own)).await;
    assert!(page.contains("Stopped working.") && page.contains("data-on=\"{}\""));
    max.read();
    t.message(Some(ada), "received", "and again").await;
    assert_eq!(t.tell(0).await, 1);
    assert!(max.read().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_address_is_held_to_a_webhooks_rules_when_kept_and_each_time() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-g.example", "93.184.216.67").await;
    for ip in ["10.0.0.5", "127.0.0.1", "169.254.169.254"] {
        DNS.name("push-g.example", &[&[ip]]);
        let (status, page) = t.phone_on("max@example.com", &max, false).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{ip}");
        assert!(
            page.contains("notification service didn't answer"),
            "{page}"
        );
    }
    assert!(
        !DNS.dialled()
            .iter()
            .any(|a| a.ip().to_string() == "10.0.0.5")
    );
    let tok = t.named_person("max@example.com");
    for (what, form) in [
        ("plain", max.form(false).replace("https", "http")),
        ("no key", max.form(false).replace("p256dh=B", "p256dh=C")),
        ("nothing", String::new()),
    ] {
        let (status, _, _) = t.post_form("/phone", &tok, Some(ISS), None, &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{what}");
    }
    // One whose service says no is not kept.
    DNS.name("push-g.example", &[&["93.184.216.67"]]);
    max.answers(400);
    assert_eq!(
        t.phone_on("max@example.com", &max, false).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(t.phones().await, 0);
    max.answers(201);
    max.read();
    t.has_on("max@example.com", &max, false).await;
    DNS.name("push-g.example", &[&["10.0.0.5"]]);
    t.message(Some(ada), "received", "hello").await;
    t.tell(0).await;
    assert!(
        max.read().is_empty()
            && !DNS
                .dialled()
                .iter()
                .any(|a| a.ip().to_string() == "10.0.0.5")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_person_turns_on_and_off_only_their_own_phone() {
    let (t, _) = setup_phones().await;
    let max = Phone::start("push-h.example", "93.184.216.68").await;
    let viewer = t.person("viewer");
    assert_eq!(
        t.get("/phone", Some(&viewer)).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, _, _) = t
        .post_form("/phone", &viewer, Some(ISS), None, &max.form(false))
        .await;
    assert_eq!((status, t.phones().await), (StatusCode::FORBIDDEN, 0));
    t.has_on("max@example.com", &max, false).await;
    let id = t.sql_i64("SELECT id FROM phones").await;
    let off = format!("/phone/{id}/remove");
    let (bo, own) = (
        t.named_person("bo@example.com"),
        t.named_person("max@example.com"),
    );
    let (_, _, page) = t.get("/phone", Some(&bo)).await;
    assert!(page.contains("Turn on notifications") && !page.contains("push-h.example"));
    t.post_form(&off, &bo, Some(ISS), None, "").await;
    assert_eq!(t.phones().await, 1);
    assert!(
        t.get("/phone", Some(&own))
            .await
            .2
            .contains("push-h.example")
    );
    t.post_form(&off, &own, Some(ISS), None, "").await;
    assert_eq!(t.phones().await, 0);
    // Whoever turns it on in the same browser next is the only one who hears there.
    t.has_on("max@example.com", &max, false).await;
    t.has_on("bo@example.com", &max, false).await;
    assert_eq!(
        t.string("SELECT group_concat(email) FROM phones").await,
        "bo@example.com"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_home_screen_files_need_a_sign_in_and_hold_nothing_private() {
    let (t, _) = setup_phones().await;
    let tok = t.person("member");
    for path in ["/app.webmanifest", "/sw.js", "/phone"] {
        assert_eq!(
            t.get(path, None).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    let (_, h, said) = t.get("/app.webmanifest", Some(&tok)).await;
    assert_eq!(h[header::CONTENT_TYPE], "application/manifest+json");
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["display"], "standalone");
    assert_eq!(said["start_url"], "/today");
    for icon in said["icons"].as_array().unwrap() {
        let src = icon["src"].as_str().unwrap();
        let png = src.strip_prefix("data:image/png;base64,").unwrap();
        let png = base64::engine::general_purpose::STANDARD
            .decode(png)
            .unwrap();
        assert!(png.starts_with(b"\x89PNG"));
    }
    let (_, h, js) = t.get("/sw.js", Some(&tok)).await;
    assert_eq!(h[header::CACHE_CONTROL], "no-cache");
    assert!(
        !js.contains("caches") && !js.contains("indexedDB"),
        "it keeps no page"
    );
    let (_, _, page) = t.get("/today", Some(&tok)).await;
    assert!(page.contains("rel=\"manifest\"") && page.contains("crossorigin=\"use-credentials\""));
    assert!(page.contains("href=\"/phone\""));
}

// ---- What else rings ----------------------------------------------------------------------------

impl T {
    /// A contact added by `actor`, with a missed call in the same save when `missed`.
    async fn lead(
        &self,
        first: &'static str,
        source: &'static str,
        actor: &'static str,
        missed: bool,
    ) -> i64 {
        self.db
            .call(move |c| {
                let tx = c.unchecked_transaction()?;
                let (by, now) = (db::Origin::of(actor), highwest::now_ms());
                let new = db::NewContact {
                    first_name: first.into(),
                    last_name: String::new(),
                    email: None,
                    phone: None,
                    company: String::new(),
                };
                let db::Added::Yes(id) = db::insert_contact(&tx, &new, None, source, &by, now)?
                else {
                    panic!("not added");
                };
                if missed {
                    db::event(&tx, "call_missed", id, None, "{}".into(), &by, now)?;
                }
                tx.commit()?;
                Ok(id)
            })
            .await
            .unwrap()
    }

    async fn quiet(&self, kinds: &str) {
        self.sql(&format!("UPDATE phones SET quiet = '{kinds}'"))
            .await;
    }
}

/// The title and the words of each.
fn said(phone: &Phone) -> Vec<(String, String)> {
    let text = |v: &Value| v.as_str().unwrap().to_owned();
    phone
        .read()
        .iter()
        .map(|n| (text(&n["title"]), text(&n["body"])))
        .collect()
}

fn one(title: &str, body: &str) -> Vec<(String, String)> {
    vec![(title.into(), body.into())]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_lead_rings_and_one_a_person_an_agent_or_a_file_adds_never_does() {
    let (t, _) = setup_phones().await;
    let max = Phone::start("push-l.example", "93.184.216.72").await;
    t.has_on("max@example.com", &max, true).await;
    for actor in ["form:1", "hook:1"] {
        let id = t.lead("Lea", "form", actor, false).await;
        assert_eq!(t.tell(0).await, 1, "{actor}");
        let read = max.read();
        assert_eq!(read[0]["title"], "Lea");
        assert_eq!(read[0]["body"], "New lead");
        assert_eq!(read[0]["url"], format!("/contacts/{id}"));
    }
    t.lead("Cal", "call", "voice", false).await;
    t.tell(0).await;
    assert_eq!(said(&max), one("Cal", "New lead"));

    t.lead("Ann", "agent", "agent:a1", false).await;
    t.lead("Ida", "inbound", "person:max@example.com", false)
        .await;
    let (status, _, page) = t.add("admin", "first_name=Hand&last_name=Made").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let before = t.sql_i64("SELECT count(*) FROM contacts").await;
    import_csv(&t, "First name,Email\nZed,zed@example.com\n").await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, before + 1);
    assert_eq!(t.tell(0).await, 0);

    t.quiet(r#"["leads"]"#).await;
    t.lead("Off", "form", "form:1", false).await;
    assert_eq!(t.tell(0).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missed_call_rings_and_a_new_lead_behind_it_does_not_ring_again() {
    let (t, _) = setup_phones().await;
    let max = Phone::start("push-m.example", "93.184.216.73").await;
    t.has_on("max@example.com", &max, false).await;
    t.lead("Cal", "call", "provider", true).await;
    assert_eq!(t.tell(0).await, 1);
    assert_eq!(said(&max), one("Cal", "Missed call"));
    // With calls off on this phone the same caller is still a new lead.
    t.quiet(r#"["calls"]"#).await;
    t.lead("Cam", "call", "provider", true).await;
    assert_eq!(t.tell(0).await, 1);
    assert_eq!(said(&max), one("Cam", "New lead"));
    t.quiet(r#"["calls", "leads"]"#).await;
    t.lead("Cas", "call", "provider", true).await;
    assert_eq!(t.tell(0).await, 0);
    // A text from a number nobody knows is a message and a lead: one ring while either is on.
    for (quiet, rings) in [
        ("[]", 1),
        (r#"["messages"]"#, 1),
        (r#"["messages", "leads"]"#, 0),
    ] {
        t.quiet(quiet).await;
        t.message(None, "received", "hello").await;
        assert_eq!(t.tell(0).await, rings, "{quiet}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_rings_when_a_customer_makes_moves_or_cancels_it() {
    let (t, _) = setup_phones().await;
    let max = Phone::start("push-n.example", "93.184.216.74").await;
    t.has_on("max@example.com", &max, false).await;
    let kind = team_with(&t, SAM).await;
    let visitor = calendar::visitor_actor(kind);
    let now = highwest::now_ms();
    let start = (now / 86_400_000 + 3) * 86_400_000 + 10 * 3_600_000;
    let book = async |actor: String, start: i64, n: i64| {
        t.run(move |c| {
            let ask = calendar::Request {
                type_id: kind,
                person: None,
                start,
                customer: Customer::Visitor {
                    notes: String::new(),
                    name: "Bea Lane".into(),
                    email: format!("bea{n}@example.com"),
                    phone: format!("+4420700000{n:02}"),
                    consent: false,
                    zone: "UTC".into(),
                },
                key: format!("visitor-request-{n:08}"),
                email_customer: false,
            };
            let made = calendar::book(c, &ask, &actor, now, &Default::default()).unwrap();
            let Ok(Booked::New(id)) = made else {
                panic!("not booked");
            };
            id
        })
        .await
    };
    let id = book(visitor.clone(), start, 1).await;
    assert_eq!(t.tell(0).await, 1, "a new customer who books rings once");
    let read = max.read();
    assert_eq!(read[0]["title"], "Bea Lane");
    assert_eq!(read[0]["body"], "New booking");
    assert_eq!(read[0]["url"], format!("/calendar/bookings/{id}"));

    t.sql("UPDATE phones SET words = 1").await;
    let who = visitor.clone();
    t.run(move |c| {
        let later = start + 3_600_000;
        calendar::reschedule(c, id, 1, None, later, &who, now, &Default::default())
            .unwrap()
            .unwrap()
    })
    .await;
    t.tell(0).await;
    let (_, body) = said(&max).remove(0);
    assert!(
        body.starts_with("Moved their booking: Intro, ") && body.contains("11:00 AM"),
        "{body}"
    );
    let who = visitor.clone();
    t.run(move |c| calendar::cancel(c, id, 2, &who, now).unwrap().unwrap())
        .await;
    t.tell(0).await;
    assert!(said(&max)[0].1.starts_with("Cancelled their booking"));

    // What the team does to a booking is no news to it, nor is one gone before it rang.
    let id = book(visitor, start, 2).await;
    t.run(move |c| calendar::cancel(c, id, 1, ADMIN, now).unwrap().unwrap())
        .await;
    assert_eq!(t.tell(0).await, 0);
    t.quiet(r#"["bookings", "leads"]"#).await;
    book(calendar::visitor_actor(kind), start, 3).await;
    assert_eq!(t.tell(0).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_fails_rings_once_and_the_next_ones_together() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-o.example", "93.184.216.75").await;
    t.has_on("max@example.com", &max, false).await;
    let fail = async |more: &str| {
        t.sql(&format!(
            "INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, author, created_at)
               VALUES ({ada}, 'text', 'out', '{ADA_PHONE}', 'See you', 'queued', 'person:max@example.com', 1);
             UPDATE messages SET state = 'failed', error_code = 'bad_address', status_at = {} WHERE id = last_insert_rowid(); {more}",
            highwest::now_ms()
        ))
        .await;
    };
    fail("").await;
    assert_eq!(t.tell(0).await, 1);
    let id = t.sql_i64("SELECT max(id) FROM messages").await;
    let read = max.read();
    assert_eq!(read[0]["body"], "Message not sent");
    assert_eq!(read[0]["url"], format!("/messages/{id}"));
    assert_eq!(read[0]["waiting"], 1);
    fail("").await;
    fail("").await;
    assert_eq!(t.tell(0).await, 0);
    assert_eq!(t.tell(16 * 60_000).await, 1);
    assert_eq!(max.titles(), ["2 messages weren't sent"]);
    // Looked at, or one after it got through.
    fail("UPDATE messages SET handled_at = 1").await;
    assert_eq!(t.tell(40 * 60_000).await, 0);
    t.quiet(r#"["failures"]"#).await;
    fail("").await;
    assert_eq!(t.tell(40 * 60_000).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_rings_for_its_owner_on_the_morning_it_is_due() {
    let (t, ada) = setup_phones().await;
    let (max, bo) = (
        Phone::start("push-p.example", "93.184.216.76").await,
        Phone::start("push-q.example", "93.184.216.77").await,
    );
    t.has_on("max@example.com", &max, false).await;
    t.has_on("bo@example.com", &bo, false).await;
    const ZONE: &str = "America/New_York";
    t.sql(&format!(
        "UPDATE settings SET value = '{ZONE}' WHERE key = 'time_zone'"
    ))
    .await;
    let now = highwest::now_ms();
    let date = time::date_at_ms(now + 86_400_000, ZONE).unwrap();
    let eight = time::time_on_ms(date, ZONE, 8, 0).unwrap();
    let task = async |title: &str, owner: &str, by: &str, at: i64| {
        t.sql(&format!(
            "INSERT INTO tasks (contact_id, title, due_date, owner_email, created_by, created_at)
             VALUES ({ada}, '{title}', '{}', {owner}, '{by}', {at})",
            time::date_string(date)
        ))
        .await;
    };
    let (owner, own) = ("'max@example.com'", "person:max@example.com");
    task("Call back", owner, own, 1).await;
    task("Nobody", "NULL", own, 1).await;
    let wake = t.db.call(move |c| push::next_due(c, now)).await.unwrap();
    assert_eq!(wake, Some(eight));
    // `tell` reads the clock again, so these stay well clear of the hour.
    assert_eq!(t.tell(eight - now - 60_000).await, 0);
    assert_eq!(t.tell(eight - now + 1_000).await, 1);
    let read = max.read();
    assert_eq!(read[0]["title"], "Ada");
    assert_eq!(read[0]["body"], "Task due today");
    assert!(bo.read().is_empty());
    assert_eq!(t.tell(eight - now + 20_000).await, 0, "once is enough");
    // The server was down at eight.
    task("Late", owner, own, 1).await;
    assert_eq!(t.tell(eight - now + 3 * 3_600_000).await, 1);
    assert_eq!(max.read().len(), 1);

    // Later that day: one somebody gave them rings, one they wrote down themselves doesn't.
    let noon = eight + 4 * 3_600_000;
    task("Mine", owner, own, noon).await;
    assert_eq!(t.tell(noon - now + 1_000).await, 0);
    task("Send offer", owner, "person:bo@example.com", noon).await;
    task("Send bill", owner, "workflow:1", noon).await;
    assert_eq!(t.tell(noon - now + 1_000).await, 1);
    assert_eq!(max.titles(), ["2 tasks are due today"]);
    task("Done", owner, "workflow:1", noon).await;
    t.sql("UPDATE tasks SET done_at = 1").await;
    assert_eq!(t.tell(noon - now + 20 * 60_000).await, 0);
}

// ---- The phone itself ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_rings_the_phone_it_is_pressed_on_and_says_whether_it_was_taken() {
    let (t, _) = setup_phones().await;
    let max = Phone::start("push-t.example", "93.184.216.78").await;
    t.has_on("max@example.com", &max, false).await;
    let press = async |email: &str| {
        let form = form_body(&[("endpoint", "https://push-t.example/send/1")]);
        let tok = t.named_person(email);
        let (status, h, _) = t
            .post_form("/phone/test", &tok, Some(ISS), None, &form)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let to = h[header::LOCATION].to_str().unwrap().to_owned();
        t.get(&to, Some(&tok)).await.2
    };
    let page = press("max@example.com").await;
    assert!(page.contains("notification service took it") && page.contains("Last reached "));
    assert_eq!(max.titles(), ["This is a test"]);
    let page = press("bo@example.com").await;
    assert!(page.contains("take it. Try again"), "{page}");
    assert!(max.read().is_empty(), "somebody else's phone");
    max.answers(503);
    let page = press("max@example.com").await;
    assert!(page.contains("take it. Try again") && page.contains("The last one didn"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_ring_for_a_person_goes_now_and_is_kept_only_as_long_as_asked() {
    let (t, _) = setup_phones().await;
    let (max, bo) = (
        Phone::start("push-u.example", "93.184.216.79").await,
        Phone::start("push-v.example", "93.184.216.80").await,
    );
    t.has_on("max@example.com", &max, false).await;
    t.has_on("bo@example.com", &bo, false).await;
    let ring = push::ring(
        &t.state,
        "max@example.com",
        "Ada",
        "Calling",
        "/today",
        "call",
        Duration::from_secs(30),
    );
    assert_eq!(ring.await.unwrap(), 1);
    assert_eq!(max.got.lock().unwrap()[0].0["ttl"], "30");
    assert_eq!(said(&max), one("Ada", "Calling"));
    assert!(bo.read().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_kind_has_its_own_switch_on_each_phone() {
    let (t, ada) = setup_phones().await;
    let max = Phone::start("push-w.example", "93.184.216.81").await;
    t.has_on("max@example.com", &max, false).await;
    assert_eq!(t.string("SELECT quiet FROM phones").await, "[]");
    let tok = t.named_person("max@example.com");
    let form = format!("{}&kinds=yes&messages=yes&calls=yes", max.form(false));
    let (status, _, page) = t.post_form("/phone", &tok, Some(ISS), None, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        t.string("SELECT quiet FROM phones").await,
        r#"["leads","bookings","approvals","failures","tasks"]"#
    );
    t.message(Some(ada), "waiting", "one").await;
    assert_eq!(t.tell(0).await, 0);
    t.message(Some(ada), "received", "two").await;
    assert_eq!(t.tell(0).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_address_keeps_its_place_and_a_phone_turned_off_stays_off() {
    let (t, ada) = setup_phones().await;
    let (max, new) = (
        Phone::start("push-x.example", "93.184.216.82").await,
        Phone::start("push-y.example", "93.184.216.83").await,
    );
    t.has_on("max@example.com", &max, true).await;
    t.quiet(r#"["tasks"]"#).await;
    max.answers(410);
    t.message(Some(ada), "received", "hello").await;
    t.tell(0).await;
    let form = format!(
        "{}&old=https%3A%2F%2Fpush-x.example%2Fsend%2F1",
        new.form(false)
    );
    let renew = async |email: &str| {
        let tok = t.named_person(email);
        t.post_form("/phone/renew", &tok, Some(ISS), None, &form)
            .await
            .0
    };
    assert_eq!(renew("bo@example.com").await, StatusCode::NOT_FOUND);
    DNS.name("push-y.example", &[&["10.0.0.5"]]);
    assert_eq!(renew("max@example.com").await, StatusCode::BAD_REQUEST);
    DNS.name("push-y.example", &[&["93.184.216.83"]]);
    assert_eq!(renew("max@example.com").await, StatusCode::NO_CONTENT);
    assert_eq!(
        t.string("SELECT endpoint || words || quiet || gone FROM phones")
            .await,
        r#"https://push-y.example/send/11["tasks"]0"#
    );
    t.message(Some(ada), "received", "again").await;
    assert_eq!(t.tell(0).await, 1);
    assert_eq!(said(&new), one("Ada", "again"));
    t.sql("DELETE FROM phones").await;
    assert_eq!(renew("max@example.com").await, StatusCode::NOT_FOUND);
    assert_eq!(t.phones().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_number_is_what_waits_for_this_person_and_asking_for_it_counts_as_a_visit() {
    let (t, ada) = setup_phones().await;
    let (max, bo) = (
        Phone::start("push-z.example", "93.184.216.84").await,
        Phone::start("push-0.example", "93.184.216.85").await,
    );
    t.has_on("max@example.com", &max, false).await;
    t.has_on("bo@example.com", &bo, false).await;
    let number = async |email: &str| {
        let (status, h, said) = t.get("/phone/state", Some(&t.named_person(email))).await;
        assert_eq!(
            (status, &h[header::CACHE_CONTROL]),
            (StatusCode::OK, &"no-store".parse().unwrap())
        );
        let said: Value = serde_json::from_str(&said).unwrap();
        said["waiting"].as_i64().unwrap()
    };
    assert_eq!(number("max@example.com").await, 0);
    t.sql("UPDATE contacts SET owner_email = 'max@example.com'")
        .await;
    t.message(Some(ada), "received", "one").await;
    t.message(Some(ada), "received", "two").await;
    t.message(Some(ada), "waiting", "three").await;
    t.sql(&format!(
        "INSERT INTO tasks (contact_id, title, due_date, owner_email, created_by, created_at) VALUES
           ({ada}, 'Late', '2020-01-01', 'max@example.com', 'x', 1), ({ada}, 'Far', '2999-01-01', 'max@example.com', 'x', 1)"
    ))
    .await;
    assert_eq!(number("max@example.com").await, 3);
    assert_eq!(number("bo@example.com").await, 0);
    t.sql("UPDATE messages SET handled_at = 1, state = iif(state = 'waiting', 'discarded', state); UPDATE tasks SET done_at = 1")
        .await;
    assert_eq!(number("max@example.com").await, 0);
    let viewer = t.person("viewer");
    let (status, _, _) = t.get("/phone/state", Some(&viewer)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Somebody who only reads notifications: the worker asks after each, so they keep them.
    t.tell(0).await;
    max.read();
    t.sql("UPDATE staff SET last_seen_at = 1").await;
    t.message(Some(ada), "received", "four").await;
    assert_eq!(t.tell(0).await, 0);
    number("max@example.com").await;
    t.message(Some(ada), "received", "five").await;
    assert_eq!(t.tell(0).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_carries_the_invitations_hidden_and_a_viewer_gets_no_bell() {
    let (t, _) = setup_phones().await;
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    for part in [
        "data-install hidden",
        "data-invite hidden",
        "rel=\"apple-touch-icon\" href=\"data:image/png",
        "viewport-fit=cover",
        "name=\"theme-color\" content=\"#0a0a0a\" media=\"(prefers-color-scheme: dark)\"",
        "name=\"apple-mobile-web-app-title\" content=\"HighWest\"",
    ] {
        assert!(page.contains(part), "{part}: {page}");
    }
    let (_, _, page) = t.get("/today", Some(&t.person("viewer"))).await;
    assert!(page.contains("data-install hidden") && !page.contains("data-invite"));
}

#[test]
fn an_upgrade_keeps_every_phone_its_choice_and_what_it_was_about_to_hear() {
    let path = tmpdir().join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ADD COLUMN quiet"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..before]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (id, first_name, source, created_at, updated_at) VALUES (1, 'Ada', 'manual', 1, 1);
         INSERT INTO phones (id, email, name, endpoint, p256dh, auth, words, created_at)
           VALUES (3, 'max@example.com', 'iPhone', 'https://push.example/1', x'01', x'02', 1, 9);
         INSERT INTO messages (id, contact_id, channel, direction, from_addr, body, state, created_at) VALUES
           (1, 1, 'text', 'in', '+1', 'a', 'received', 1), (2, 1, 'text', 'out', NULL, 'b', 'waiting', 1);
         DELETE FROM phone_news WHERE message_id = 2;
         INSERT INTO phone_notices (phone_id, message_id, approval, due_at, created_at) VALUES (3, 1, 0, 5, 1), (3, 2, 1, 6, 1);",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let text = |sql: &str| -> String { c.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        text("SELECT id || email || words || quiet || gone || created_at FROM phones"),
        "3max@example.com1[]09"
    );
    assert_eq!(
        text(
            "SELECT group_concat(kind || message_id || ':' || due_at, ' ' ORDER BY id) FROM phone_notices"
        ),
        "messages1:5 approvals2:6"
    );
    assert_eq!(text("SELECT group_concat(message_id) FROM phone_news"), "1");
}
