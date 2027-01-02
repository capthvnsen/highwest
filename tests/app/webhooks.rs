//! W1: outgoing webhooks. Every receiver is inside this process and every name is answered by
//! the fake resolver below; no test looks up a real name or sends anything off this machine.

use super::*;
use highwest::import_export;
use highwest::webhooks::{self, Hooks, Net, StandIn};
use hmac::Mac as _;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};

pub(super) const GOOD: &str = "93.184.215.14";
pub(super) const SLOW: &str = "93.184.215.15";
const HOOK: &str = "https://good.example/hook";
const B64_STD: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

#[derive(Default)]
struct Names {
    /// Each name's answers in turn; the last one repeats.
    answers: HashMap<String, VecDeque<Vec<IpAddr>>>,
    lookups: usize,
    /// Every address HighWest connected to.
    dialled: Vec<SocketAddr>,
    receivers: HashMap<IpAddr, SocketAddr>,
}

#[derive(Clone, Default)]
pub(super) struct Dns(Arc<Mutex<Names>>);

fn ips(list: &[&str]) -> Vec<IpAddr> {
    list.iter().map(|ip| ip.parse().unwrap()).collect()
}

impl Dns {
    pub(super) fn name(&self, name: &str, answers: &[&[&str]]) {
        let answers = answers.iter().map(|a| ips(a)).collect();
        self.0.lock().unwrap().answers.insert(name.into(), answers);
    }

    pub(super) fn at(&self, ip: &str, receiver: SocketAddr) {
        let ip = ip.parse().unwrap();
        self.0.lock().unwrap().receivers.insert(ip, receiver);
    }

    pub(super) fn lookups(&self) -> usize {
        self.0.lock().unwrap().lookups
    }

    pub(super) fn dialled(&self) -> Vec<SocketAddr> {
        self.0.lock().unwrap().dialled.clone()
    }

    pub(super) fn net(&self, total: Duration, tls: bool) -> Net {
        let (names, dial) = (self.clone(), self.clone());
        Net {
            resolve: Arc::new(move |host| {
                let mut s = names.0.lock().unwrap();
                s.lookups += 1;
                let Some(queue) = s.answers.get_mut(host) else {
                    return Err(std::io::ErrorKind::NotFound.into());
                };
                Ok(if queue.len() > 1 {
                    queue.pop_front().unwrap()
                } else {
                    queue[0].clone()
                })
            }),
            connect: Duration::from_secs(1),
            total,
            stand_in: Some(StandIn {
                dial: Arc::new(move |checked| {
                    let mut s = dial.0.lock().unwrap();
                    s.dialled.push(checked);
                    // Nothing listens on port 9, so an unplanned address goes nowhere.
                    s.receivers
                        .get(&checked.ip())
                        .copied()
                        .unwrap_or_else(|| "127.0.0.1:9".parse().unwrap())
                }),
                tls,
            }),
        }
    }
}

struct Got {
    headers: axum::http::HeaderMap,
    path: String,
    /// The path with its query.
    target: String,
    body: String,
}

pub(super) struct Answers {
    got: Vec<Got>,
    pub(super) status: u16,
    pub(super) headers: Vec<(&'static str, String)>,
    pub(super) body: String,
    pub(super) delay: Duration,
    /// The next request is not answered until this is told to go.
    hold: Option<Arc<tokio::sync::Notify>>,
}

#[derive(Clone)]
pub(super) struct Receiver {
    state: Arc<Mutex<Answers>>,
    pub(super) addr: SocketAddr,
}

impl Receiver {
    pub(super) async fn start() -> Receiver {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rx = Receiver {
            state: Arc::new(Mutex::new(Answers {
                got: Vec::new(),
                status: 200,
                headers: Vec::new(),
                body: "<b>RECEIVER-SAID-THIS</b>".into(),
                delay: Duration::ZERO,
                hold: None,
            })),
            addr: l.local_addr().unwrap(),
        };
        let seen = rx.clone();
        let router = Router::new().fallback(move |req: Request<Body>| {
            let rx = seen.clone();
            async move {
                let (parts, body) = req.into_parts();
                let body = to_bytes(body, 1 << 20).await.unwrap();
                let (status, headers, reply, delay, hold) = {
                    let mut s = rx.state.lock().unwrap();
                    s.got.push(Got {
                        headers: parts.headers,
                        path: parts.uri.path().to_owned(),
                        target: parts.uri.path_and_query().unwrap().to_string(),
                        body: String::from_utf8_lossy(&body).into_owned(),
                    });
                    (
                        s.status,
                        s.headers.clone(),
                        s.body.clone(),
                        s.delay,
                        s.hold.take(),
                    )
                };
                if let Some(go) = hold {
                    go.notified().await;
                }
                tokio::time::sleep(delay).await;
                let mut res = axum::response::Response::builder().status(status);
                for (name, value) in headers {
                    res = res.header(name, value);
                }
                res.body(Body::from(reply)).unwrap()
            }
        });
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        rx
    }

    pub(super) fn set(&self, f: impl FnOnce(&mut Answers)) {
        f(&mut self.state.lock().unwrap());
    }

    /// Holds the next request open; `notify_one` on the answer lets it go.
    pub(super) fn hold(&self) -> Arc<tokio::sync::Notify> {
        let go = Arc::new(tokio::sync::Notify::new());
        self.set(|s| s.hold = Some(go.clone()));
        go
    }

    pub(super) fn count(&self) -> usize {
        self.state.lock().unwrap().got.len()
    }

    pub(super) fn body(&self, i: usize) -> Value {
        serde_json::from_str(&self.state.lock().unwrap().got[i].body).unwrap()
    }

    pub(super) fn header(&self, i: usize, name: &str) -> String {
        self.state.lock().unwrap().got[i].headers[name]
            .to_str()
            .unwrap()
            .to_owned()
    }

    pub(super) fn target(&self, i: usize) -> String {
        self.state.lock().unwrap().got[i].target.clone()
    }

    pub(super) fn all_text(&self) -> String {
        let s = self.state.lock().unwrap();
        s.got
            .iter()
            .map(|g| format!("{:?} {} {}\n", g.headers, g.path, g.body))
            .collect()
    }

    pub(super) async fn wait_for(&self, n: usize) {
        for _ in 0..3000 {
            if self.count() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the receiver got {} of {n}", self.count());
    }
}

pub(super) async fn boot(path: PathBuf, key: SigningKey, net: Net, log: bool) -> T {
    boot_with(path, key, net, log, closed_endpoints()).await
}

pub(super) async fn boot_with(
    path: PathBuf,
    key: SigningKey,
    net: Net,
    log: bool,
    endpoints: highwest::email::Endpoints,
) -> T {
    boot_at(ISS, path, key, net, log, endpoints).await
}

/// The same, reached at `origin`.
pub(super) async fn boot_at(
    origin: &str,
    path: PathBuf,
    key: SigningKey,
    net: Net,
    log: bool,
    endpoints: highwest::email::Endpoints,
) -> T {
    let keys = KeyServer::start(vec![("k1".into(), key.clone())]).await;
    let db = open_db(&path);
    let state = Arc::new(AppState {
        db: db.clone(),
        statements: Statements::new(ISS.into(), AUD.into(), keys.url.clone()),
        origin: origin.into(),
        log,
        restore_marker: path.with_file_name(".restored-at"),
        wake: Arc::default(),
        seal: highwest::email::SealKey::from_secret(TEST_SECRET),
        endpoints,
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
        pending_texts: Default::default(),
        hooks: Hooks::new(net),
        cx: super::offline_cx(),
        tests: Default::default(),
        stopped_at: Default::default(),
        voice: Default::default(),
        home_url: None,
        public_api: true,
        key_hashes: db.call(|c| highwest::api::Hashes::read(c)).await.unwrap(),
        proxies: Default::default(),
        known: Default::default(),
        google: Default::default(),
    });
    T {
        state: state.clone(),
        app: app(state),
        key,
        db,
        path,
        keys,
    }
}

pub(super) async fn world() -> (T, Dns, Receiver) {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    // Long, so a busy machine never times out a receiver that answers.
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    (t, dns, rx)
}

/// An app whose resolver knows `good.example`, for tests outside this file.
pub(super) async fn resolving() -> T {
    world().await.0
}

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn later() -> i64 {
    highwest::now_ms() + 1_000
}

impl T {
    async fn admin_hook_post(&self, path: &str, form: &str) -> (StatusCode, String) {
        self.page_post(path, "admin", form).await
    }

    /// Adds a webhook as the admin does; returns its id and the secret the page showed.
    async fn hook(&self, url: &str, ticks: &str) -> (i64, String) {
        let (status, page) = self
            .admin_hook_post("/settings/apps", &format!("url={}&{ticks}", enc(url)))
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let secret = page.split("value=\"whsec_").nth(1).expect("a secret");
        let secret = format!("whsec_{}", secret.split('"').next().unwrap());
        let id = self.sql_i64("SELECT max(id) FROM webhooks").await;
        (id, secret)
    }

    async fn hook_contact(&self, first: &str) {
        let email = format!("{}@example.com", first.to_lowercase());
        let (status, _, _) = self
            .add(
                "admin",
                &format!("first_name={first}&email={}", enc(&email)),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }

    async fn hook_pass(&self, now: i64) -> usize {
        webhooks::pass(&self.state, now).await.unwrap()
    }

    /// Passes until nothing is due, as the sender task would.
    async fn hook_send_all(&self) {
        while self.hook_pass(later()).await > 0 {}
    }

    /// `state attempts result` of every delivery, oldest first.
    async fn hook_log(&self) -> Vec<String> {
        self.db
            .call(|c| {
                c.prepare("SELECT state || ' ' || attempts || ' ' || coalesce(result, '-') FROM webhook_deliveries ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .await
            .unwrap()
    }

    async fn hook_state(&self, id: i64) -> String {
        self.sql_text(&format!(
            "SELECT state || ' ' || coalesce(off_reason, '-') FROM webhooks WHERE id = {id}"
        ))
        .await
    }

    async fn hook_due(&self) -> i64 {
        self.sql_i64("SELECT min(due_at) FROM webhook_deliveries WHERE state = 'waiting'")
            .await
    }

    async fn hook_sql(&self, sql: &str) {
        let sql = sql.to_owned();
        self.db.call(move |c| c.execute_batch(&sql)).await.unwrap();
    }

    async fn hook_wake(&self) -> Value {
        let n = highwest::now_ms();
        let req = Request::get("/_bw/wake-at")
            .header(
                "x-tent-identity",
                self.platform(&format!("w-{n}"), "wake-at"),
            )
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = self.send(req).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_str::<Value>(&text).unwrap()["at"].clone()
    }
}

/// The Standard Webhooks way to check a message, written from the specification.
fn verifies(secret: &str, rx: &Receiver, i: usize) -> bool {
    let key = B64_STD
        .decode(secret.strip_prefix("whsec_").unwrap())
        .unwrap();
    let body = rx.state.lock().unwrap().got[i].body.clone();
    let signed = format!(
        "{}.{}.{body}",
        rx.header(i, "webhook-id"),
        rx.header(i, "webhook-timestamp")
    );
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
    mac.update(signed.as_bytes());
    rx.header(i, "webhook-signature")
        .split(' ')
        .filter_map(|s| s.strip_prefix("v1,"))
        .any(|s| {
            mac.clone()
                .verify_slice(&B64_STD.decode(s).unwrap())
                .is_ok()
        })
}

// ---- What is sent -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_contact_arrives_once_signed_the_standard_webhooks_way() {
    let (t, _, rx) = world().await;
    let (_, secret) = t.hook(HOOK, "contact.created=on").await;
    assert_eq!(B64_STD.decode(&secret[6..]).unwrap().len(), 32);
    t.hook_contact("Ada").await;
    let now = later();
    assert_eq!(t.hook_pass(now).await, 1);
    assert_eq!(rx.count(), 1);
    assert!(verifies(&secret, &rx, 0), "the signature verifies");
    assert!(!verifies(&webhooks::new_secret(), &rx, 0));
    assert_eq!(rx.header(0, "webhook-timestamp"), (now / 1000).to_string());
    assert_eq!(rx.header(0, "content-type"), "application/json");
    let body = rx.body(0);
    let id = rx.header(0, "webhook-id");
    assert!(id.starts_with("msg_") && id.len() == 36, "{id}");
    assert_eq!(body["id"], id.as_str());
    assert_eq!(body["type"], "contact.created");
    assert_eq!(body["by"], "person:admin@example.com");
    assert_eq!(body["url"], format!("{ISS}/contacts/1"));
    assert_eq!(
        body["data"],
        json!({ "contact": { "id": 1, "untrusted": { "firstName": "Ada", "lastName": "",
            "email": "ada@example.com", "phone": null, "company": "", "tags": [] } } })
    );
    assert!(body["createdAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(t.hook_log().await, ["delivered 1 200"]);
    // Delivered is delivered: not even a month later is it sent again.
    assert_eq!(t.hook_pass(now + 3_600_000).await, 0);
    assert_eq!(rx.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_event_is_queued_by_its_own_change_with_no_free_text() {
    let (t, dns, rx) = world().await;
    let other = Receiver::start().await;
    dns.name("other.example", &[&[SLOW]]);
    dns.at(SLOW, other.addr);
    t.hook(HOOK, "everything=on").await;
    t.hook("https://other.example/x", "deal.moved=on").await;

    t.hook_contact("Ada").await;
    let (status, _) = t
        .admin_hook_post("/contacts/1/tags", "tag=vip&action=add")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _) = t
        .admin_hook_post("/contacts/1/notes", "body=SECRET-NOTE-TEXT")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let stage = t.sql_i64("SELECT id FROM stages WHERE name = 'New'").await;
    let (status, page) = t
        .admin_hook_post(
            "/pipeline/deals",
            &format!("contact_id=1&title=Roof&value=10&currency=USD&owner_email=&stage_id={stage}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let won = t.sql_i64("SELECT id FROM stages WHERE kind = 'won'").await;
    let (status, page) = t
        .admin_hook_post("/pipeline/deals/1/move", &format!("stage_id={won}"))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let (_, key) = t.form_at("Contact us").await;
    t.start_now().await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Bo"),
            ("email", "bo@example.com"),
            ("message", "SECRET-FORM-TEXT"),
        ],
    );
    w.arrive(&t).await;
    assert!(
        t.reply("email", "ada@example.com", "SECRET-REPLY-TEXT")
            .await
            .is_some()
    );
    t.hook_send_all().await;

    let mut kinds: Vec<String> = (0..rx.count())
        .map(|i| rx.body(i)["type"].as_str().unwrap().to_owned())
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "contact.created",
            "contact.created",
            "contact.tagged",
            "deal.created",
            "deal.moved",
            "form.submitted",
            "message.received",
            "note.added",
            "note.added",
        ]
    );
    let of = |kind: &str| {
        (0..rx.count())
            .map(|i| rx.body(i))
            .find(|b| b["type"] == kind)
            .unwrap()
    };
    assert_eq!(
        of("deal.moved")["data"]["deal"],
        json!({ "id": 1, "stageId": won, "stageKind": "won", "untrusted": { "title": "Roof" } })
    );
    assert_eq!(
        of("contact.tagged")["data"]["contact"]["untrusted"]["tags"],
        json!(["vip"])
    );
    assert_eq!(of("form.submitted")["data"]["form"]["id"], 1);
    assert_eq!(
        of("message.received")["data"]["message"],
        json!({ "channel": "email", "senderChecked": true })
    );
    let text = rx.all_text();
    assert!(!text.contains("SECRET-"), "no message, note or form text");
    assert!(!text.contains(&key), "no form key");
    assert!(!text.contains(TEST_SECRET));
    // The other address asked for moves only.
    assert_eq!(other.count(), 1);
    assert_eq!(other.body(0)["type"], "deal.moved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gone_record_sends_only_its_id_and_so_does_a_huge_one() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    t.hook_contact("Ada").await;
    t.hook_contact("Bo").await;
    t.hook_sql(&format!(
        "DELETE FROM contacts WHERE id = 1; UPDATE contacts SET company = '{}' WHERE id = 2;",
        "x".repeat(30_000)
    ))
    .await;
    t.hook_send_all().await;
    assert_eq!(rx.body(0)["data"], json!({ "contact": { "id": 1 } }));
    assert_eq!(rx.body(1)["data"], json!({ "contact": { "id": 2 } }));
    let page = t.get("/settings/apps/1", Some(&t.person("admin"))).await.2;
    assert!(page.contains("Deleted contact"));
}

// ---- Addresses --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_kind_of_private_address_is_refused_when_saved() {
    let (t, dns, _) = world().await;
    let names: &[(&str, &[&str])] = &[
        ("loopback", &["127.0.0.1"]),
        ("private", &["10.1.2.3"]),
        ("linklocal", &["169.254.7.7"]),
        ("metadata", &["169.254.169.254"]),
        ("carrier", &["100.64.0.9"]),
        ("multicast", &["224.0.0.5"]),
        ("unspecified", &["0.0.0.0"]),
        ("v6loop", &["::1"]),
        ("uniquelocal", &["fd00:ec2::254"]),
        ("v6link", &["fe80::1"]),
        ("mapped", &["::ffff:10.0.0.1"]),
        ("nat64", &["64:ff9b::7f00:1"]),
        ("sixtofour", &["2002:a00:1::1"]),
        // One private answer among public ones is enough.
        ("mixed", &[GOOD, "192.168.0.1"]),
    ];
    for (name, answer) in names {
        dns.name(&format!("{name}.example"), &[answer]);
        let url = enc(&format!("https://{name}.example/h"));
        let (status, page) = t
            .admin_hook_post("/settings/apps", &format!("url={url}&everything=on"))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(
            page.contains("isn&#39;t a public one") || page.contains("isn't a public one"),
            "{name}"
        );
    }
    let looked = dns.lookups();
    for url in [
        "http://good.example/h",
        "https://127.0.0.1/h",
        "https://[::1]/h",
        "https://2130706433/h",
        "https://0x7f000001/h",
        "https://user@good.example/h",
        "https://good.example:8080/h",
        // HighWest's own name and the sign-in's.
        "https://localhost/h",
    ] {
        let (status, _) = t
            .admin_hook_post("/settings/apps", &format!("url={}&everything=on", enc(url)))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
    }
    assert_eq!(dns.lookups(), looked, "refused before any lookup");
    let (status, page) = t
        .admin_hook_post(
            "/settings/apps",
            "url=https%3A%2F%2Fnowhere.example&everything=on",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("find that address"));
    assert_eq!(t.sql_i64("SELECT count(*) FROM webhooks").await, 0);

    // A saved webhook can't be edited to a private address either.
    let (id, _) = t.hook(HOOK, "everything=on").await;
    let (status, _) = t
        .admin_hook_post(
            &format!("/settings/apps/{id}"),
            "url=https%3A%2F%2Fprivate.example&everything=on",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(t.sql_text("SELECT url FROM webhooks").await, HOOK);
    assert!(dns.dialled().is_empty());
}

#[test]
fn own_and_sign_in_hosts_are_both_refused() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (t, _, _) = world().await;
        let own = webhooks::own_hosts(&t.state);
        assert_eq!(own, ["localhost", "127.0.0.1"]);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_that_turns_private_after_saving_gets_nothing() {
    let (t, dns, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    dns.name("good.example", &[&["10.0.0.7"]]);
    t.hook_contact("Ada").await;
    assert_eq!(t.hook_pass(later()).await, 1);
    assert_eq!(t.hook_log().await, ["waiting 1 private"]);
    assert!(dns.dialled().is_empty());
    assert_eq!(rx.count(), 0);
    let page = t.get("/settings/apps/1", Some(&t.person("admin"))).await.2;
    assert!(page.contains("Not a public address"));
    assert!(
        !page.contains("10.0.0.7"),
        "the resolved address is never shown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_lookup_cannot_swap_the_address_that_was_checked() {
    let (t, dns, rx) = world().await;
    // Public when saved and when checked for the first attempt; loopback ever after.
    dns.name("good.example", &[&[GOOD], &[GOOD], &["127.0.0.1"]]);
    t.hook(HOOK, "contact.created=on").await;
    let looked = dns.lookups();
    t.hook_contact("Ada").await;
    assert_eq!(t.hook_pass(later()).await, 1);
    assert_eq!(dns.lookups(), looked + 1, "one lookup an attempt");
    assert_eq!(dns.dialled(), [format!("{GOOD}:443").parse().unwrap()]);
    assert_eq!(rx.count(), 1);
    t.hook_contact("Bo").await;
    assert_eq!(t.hook_pass(later()).await, 1);
    assert_eq!(dns.dialled().len(), 1, "nothing connected the second time");
    assert_eq!(rx.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_is_not_followed() {
    for status in [301, 302, 303, 307, 308] {
        let (t, dns, rx) = world().await;
        let inside = Receiver::start().await;
        t.hook(HOOK, "contact.created=on").await;
        let to = format!("http://{}/private", inside.addr);
        rx.set(|s| {
            s.status = status;
            s.headers = vec![("location", to)];
        });
        t.hook_contact("Ada").await;
        assert_eq!(t.hook_pass(later()).await, 1);
        assert_eq!((rx.count(), inside.count()), (1, 0), "{status}");
        assert_eq!(dns.dialled().len(), 1, "{status}");
        assert_eq!(t.hook_log().await, [format!("waiting 1 {status}")]);
    }
}

/// Over HTTPS the request still goes only where the check said (the name here resolves nowhere
/// else), and a receiver that drips its answer to the handshake is cut off at the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_goes_to_the_checked_address_and_a_dripping_handshake_is_cut_off() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hello = Arc::new(Mutex::new(Vec::new()));
    let heard = hello.clone();
    tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = s.read(&mut buf).await.unwrap();
        heard.lock().unwrap().extend_from_slice(&buf[..n]);
        // The head of one long handshake record, then a byte at a time for ever.
        if s.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]).await.is_err() {
            return;
        }
        while s.write_all(&[0]).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let dns = Dns::default();
    dns.name("drip.example", &[&[GOOD]]);
    dns.at(GOOD, addr);
    // Long enough that a busy machine still gets the greeting out first.
    let net = dns.net(Duration::from_secs(5), true);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    t.hook("https://drip.example/h", "contact.created=on").await;
    t.hook_contact("Ada").await;
    let done = tokio::time::timeout(Duration::from_secs(30), t.hook_pass(later())).await;
    assert_eq!(done.expect("the request's thread ended too"), 1);
    assert_eq!(t.hook_log().await, ["waiting 1 timeout"]);
    let hello = hello.lock().unwrap();
    assert_eq!(hello[0], 0x16, "a TLS handshake");
    assert!(
        hello.windows(12).any(|w| w == b"drip.example"),
        "asking for the name"
    );
}

// ---- Retries, giving up, turning off ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_follow_the_schedule_then_give_up_and_turn_the_webhook_off() {
    let (t, _, rx) = world().await;
    let (id, secret) = t.hook(HOOK, "contact.created=on").await;
    rx.set(|s| s.status = 500);
    t.hook_contact("Ada").await;
    let waits: [i64; 8] = [
        60_000, 300_000, 1_800_000, 7_200_000, 21_600_000, 43_200_000, 86_400_000, 86_400_000,
    ];
    let mut now = later();
    for (i, wait) in waits.iter().enumerate() {
        assert_eq!(t.hook_pass(now).await, 1, "attempt {}", i + 1);
        let due = t.hook_due().await;
        assert!(
            due >= now + wait && due <= now + wait + wait / 10 + 30_000,
            "wait {} was {}",
            i + 1,
            due - now
        );
        assert_eq!(t.hook_pass(due - 1).await, 0, "not before it is due");
        now = due;
    }
    assert_eq!(t.hook_state(id).await, "on -");
    assert_eq!(t.hook_pass(now).await, 1);
    assert_eq!(t.hook_log().await, ["gave_up 9 500"]);
    assert_eq!(t.hook_state(id).await, "off failing");
    let today = t.get("/today", Some(&t.person("admin"))).await.2;
    assert!(today.contains(STOPPED));
    assert_eq!(rx.count(), 9);
    let first = rx.header(0, "webhook-id");
    for i in 0..9 {
        assert_eq!(rx.header(i, "webhook-id"), first);
        assert!(verifies(&secret, &rx, i));
    }
    assert_ne!(
        rx.header(0, "webhook-timestamp"),
        rx.header(8, "webhook-timestamp")
    );
    assert_eq!(t.hook_pass(now + 999_999_999).await, 0);
    let page = t.get("/settings/apps/1", Some(&t.person("admin"))).await.2;
    assert!(page.contains("Off: messages kept failing"));
    assert!(page.contains("Gave up · Answered 500 · 9 tries"));
    assert!(
        !page.contains("RECEIVER-SAID-THIS"),
        "nothing the answer said"
    );
    // An event while it is off is never queued.
    t.hook_contact("Bo").await;
    assert_eq!(t.hook_log().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn giving_up_leaves_on_a_webhook_that_something_got_through() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    rx.set(|s| s.status = 500);
    t.hook_contact("Ada").await;
    let now = later();
    t.hook_pass(now).await;
    rx.set(|s| s.status = 204);
    t.hook_contact("Bo").await;
    t.hook_pass(now + 1_000).await;
    rx.set(|s| s.status = 500);
    t.hook_sql("UPDATE webhook_deliveries SET attempts = 8, due_at = 1 WHERE id = 1")
        .await;
    t.hook_pass(now + 2_000).await;
    assert_eq!(t.hook_log().await, ["gave_up 9 500", "delivered 1 204"]);
    assert_eq!(t.hook_state(id).await, "on -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gone_address_is_turned_off_at_once_and_turning_on_starts_fresh() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    rx.set(|s| s.status = 410);
    t.hook_contact("Ada").await;
    t.hook_contact("Bo").await;
    assert_eq!(t.hook_pass(later()).await, 1);
    assert_eq!(t.hook_log().await, ["gave_up 1 410", "not_sent 0 -"]);
    assert_eq!(t.hook_state(id).await, "off gone");
    rx.set(|s| s.status = 200);
    let (status, _) = t.admin_hook_post("/settings/apps/1/on", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.hook_state(id).await, "on -");
    assert_eq!(t.hook_pass(later()).await, 0, "what waited stays unsent");
    t.hook_contact("Cy").await;
    t.hook_send_all().await;
    assert_eq!(rx.count(), 2);
    assert_eq!(rx.body(1)["data"]["contact"]["id"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_the_receiver_asks_for_is_kept_up_to_a_day() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    for (status, asked, wait) in [
        (429, "7200", 7_200_000),
        (503, "9999999", 86_400_000),
        (503, "1", 1_800_000),
    ] {
        rx.set(|s| {
            s.status = status;
            s.headers = vec![("retry-after", asked.into())];
        });
        if t.hook_log().await.is_empty() {
            t.hook_contact("Ada").await;
        }
        let now =
            later() + 100_000_000 * t.sql_i64("SELECT attempts FROM webhook_deliveries").await;
        assert_eq!(t.hook_pass(now).await, 1);
        let due = t.hook_due().await;
        assert!(
            due >= now + wait && due <= now + wait + wait / 10 + 30_000,
            "asked {asked}, waited {}",
            due - now
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_can_test_turn_off_change_and_delete() {
    let (t, dns, rx) = world().await;
    let (id, _) = t.hook(HOOK, "deal.moved=on").await;
    let at = format!("/settings/apps/{id}");
    let (status, _) = t.admin_hook_post(&format!("{at}/test"), "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.hook_send_all().await;
    assert_eq!(rx.body(0)["type"], "test.ping");
    assert_eq!(rx.body(0)["data"], json!({}));
    let page = t.get(&at, Some(&t.person("admin"))).await.2;
    assert!(page.contains("Delivered · Answered 200 · 1 try"));

    t.admin_hook_post(&format!("{at}/test"), "").await;
    t.admin_hook_post(&format!("{at}/off"), "").await;
    assert_eq!(t.hook_state(id).await, "off person");
    assert_eq!(t.hook_log().await[1], "not_sent 0 -");
    t.admin_hook_post(&format!("{at}/test"), "").await;
    assert_eq!(t.hook_log().await.len(), 2, "no test while off");
    t.admin_hook_post(&format!("{at}/on"), "").await;

    dns.name("next.example", &[&[GOOD]]);
    let (status, to) = t
        .admin_hook_post(
            &at,
            "url=https%3A%2F%2Fnext.example%2Fin&contact.created=on",
        )
        .await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, at.as_str()));
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    assert_eq!(rx.state.lock().unwrap().got[1].path, "/in");
    let (status, page) = t
        .admin_hook_post(&at, "url=https%3A%2F%2Fnext.example%2Fin")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Pick at least one event."));

    let confirm = t
        .get(&format!("{at}/delete"), Some(&t.person("admin")))
        .await
        .2;
    assert!(confirm.contains(">Delete webhook</button>") && confirm.contains(">Cancel</a>"));
    assert_eq!(t.sql_i64("SELECT count(*) FROM webhooks").await, 1);
    let (status, to) = t.admin_hook_post(&format!("{at}/delete"), "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/apps?deleted")
    );
    assert!(
        t.get("/settings/apps?deleted", Some(&t.person("admin")))
            .await
            .2
            .contains("Webhook deleted.")
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM webhook_deliveries").await,
        0
    );
    let list = t.get("/settings/apps", Some(&t.person("admin"))).await.2;
    assert!(list.contains("No webhooks yet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_is_added_once_and_ten_at_most() {
    let (t, _, _) = world().await;
    t.hook(HOOK, "everything=on").await;
    let again = format!("url={}&everything=on", enc(HOOK));
    let (status, page) = t.admin_hook_post("/settings/apps", &again).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("already added"));
    for i in 1..10 {
        t.hook(&format!("{HOOK}{i}"), "everything=on").await;
    }
    let (status, page) = t
        .admin_hook_post(
            "/settings/apps",
            "url=https%3A%2F%2Fgood.example%2Fmore&everything=on",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("10 webhooks"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_pages_at_fifty_and_forgets_after_thirty_days() {
    let (t, _, _) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    for _ in 0..51 {
        t.db.call(move |c| webhooks::queue_test(c, id, ADMIN, highwest::now_ms()))
            .await
            .unwrap();
    }
    t.hook_sql("UPDATE webhook_deliveries SET state = 'delivered', due_at = NULL")
        .await;
    let page = t.get("/settings/apps/1", Some(&t.person("admin"))).await.2;
    assert_eq!(page.matches("Delivered").count(), 50);
    assert!(page.contains("?before=2\""));
    let older = t
        .get("/settings/apps/1?before=2", Some(&t.person("admin")))
        .await
        .2;
    assert_eq!(older.matches("Delivered").count(), 1);
    t.hook_pass(highwest::now_ms() + 29 * 86_400_000).await;
    assert_eq!(t.hook_log().await.len(), 51);
    t.hook_pass(highwest::now_ms() + 31 * 86_400_000).await;
    assert!(t.hook_log().await.is_empty());
}

// ---- A queue that only grows, and telling a person ---------------------------------------------

/// Deliveries written straight into the queue, as a huge import would leave them.
async fn pile_up(t: &T, webhook: i64, n: i64) {
    t.hook_sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
         INSERT INTO webhook_deliveries (webhook_id, msg_id, type, actor, created_at, due_at)
         SELECT {webhook}, 'msg_' || i, 'contact.created', 'system', {at}, {at} FROM n",
        at = highwest::now_ms()
    ))
    .await;
}

const STOPPED: &str = "A webhook stopped working and was turned off.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_turns_a_hanging_webhook_off_and_everything_else_goes_on() {
    let (mail, texts) = (Fake::start().await, texts::TextFake::start().await);
    let mut endpoints = mail.endpoints();
    endpoints.twilio = texts.endpoints().twilio;
    let dns = Dns::default();
    let (slow, rx) = (Receiver::start().await, Receiver::start().await);
    dns.name("slow.example", &[&[SLOW]]);
    dns.at(SLOW, slow.addr);
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let net = dns.net(Duration::from_secs(60), false);
    let t = boot_with(
        tmpdir().join("highwest.db"),
        new_key(),
        net,
        false,
        endpoints,
    )
    .await;
    for (path, form) in [
        ("/settings/email", MAILGUN_FORM),
        ("/settings/texts", texts::TWILIO_FORM),
    ] {
        assert_eq!(
            t.email_post(path, "admin", form).await.0,
            StatusCode::SEE_OTHER
        );
    }
    texts::ready(&t).await;
    let (id, _) = t.hook("https://slow.example/h", "contact.created=on").await;
    t.hook(HOOK, "contact.tagged=on").await;

    let go = slow.hold();
    t.hook_contact("Hang").await;
    let hung = tokio::spawn({
        let s = t.state.clone();
        async move { webhooks::pass(&s, later()).await.unwrap() }
    });
    slow.wait_for(1).await;
    // One short of the cap, counting the one in flight: still on.
    pile_up(&t, id, webhooks::MAX_WAITING - 2).await;
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(t.hook_state(id).await, "on -");
    // The one that reaches it, queued by an ordinary change.
    t.hook_contact("Full").await;
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(t.hook_state(id).await, "off full");
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM webhook_deliveries WHERE webhook_id = {id} AND state = 'not_sent'"
        ))
        .await,
        webhooks::MAX_WAITING
    );
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM activity WHERE action = 'turned off a webhook with too many messages waiting'"
        )
        .await,
        1
    );
    let admin = t.person("admin");
    let page = t.get("/settings/apps", Some(&admin)).await.2;
    assert!(page.contains("Off: too many messages were waiting"));
    let today = t.get("/today", Some(&admin)).await.2;
    assert!(today.contains(STOPPED) && today.contains(&format!("href=\"/settings/apps/{id}\"")));

    // With that request still unanswered: email, texts, a workflow and the other webhook.
    assert!(t.state.hooks.sending());
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t
        .texter("ada@example.com", "Ada", texts::ADA_PHONE, true)
        .await;
    assert_eq!(
        t.email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Hi"), ("body", "By hand")],
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.text_from_page(ada, "By text").await.0,
        StatusCode::SEE_OTHER
    );
    let (status, _) = t
        .admin_hook_post(&format!("/contacts/{ada}/tags"), "tag=go&action=add")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.drain(highwest::now_ms()).await;
    while t.pass(highwest::now_ms()).await > 0 {}
    assert_eq!(mail.sends().len(), 2, "by hand and by the workflow");
    assert_eq!(texts.sends().len(), 1);
    t.drain(highwest::now_ms()).await;
    assert!(t.tags(ada).await.contains(&"emailed".to_owned()));
    t.hook_send_all().await;
    assert!(rx.count() >= 1);
    assert_eq!(rx.body(0)["type"], "contact.tagged");
    assert_eq!(slow.count(), 1);

    // The answer, when it comes, is recorded, and the webhook stays off.
    go.notify_one();
    assert_eq!(hung.await.unwrap(), 1);
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state FROM webhook_deliveries WHERE webhook_id = {id} ORDER BY id LIMIT 1"
        ))
        .await,
        "delivered"
    );
    assert_eq!(t.hook_state(id).await, "off full");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_held_after_a_restore_is_capped_too() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "").unwrap();
    t.db.call(move |c| highwest::engine::pause_if_restored(c, &marker, highwest::now_ms()))
        .await
        .unwrap();
    pile_up(&t, id, webhooks::MAX_WAITING).await;
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(t.hook_state(id).await, "off full");
    assert_eq!(rx.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_tells_admins_alone_until_the_webhook_is_on_again_or_gone() {
    let (t, _, rx) = world().await;
    let (id, secret) = t
        .hook(
            "https://good.example/h?token=SECRET-QUERY&x=<b>",
            "contact.created=on",
        )
        .await;
    let today = async |role: &str| t.get("/today", Some(&t.person(role))).await.2;
    let at = format!("/settings/apps/{id}");
    let link = format!("href=\"{at}\"");
    // Turned off by a person is nothing to be told about.
    t.admin_hook_post(&format!("{at}/off"), "").await;
    assert!(!today("admin").await.contains(STOPPED));
    t.admin_hook_post(&format!("{at}/on"), "").await;

    rx.set(|s| s.status = 410);
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    let page = today("admin").await;
    assert!(page.contains(STOPPED) && page.contains(&link), "{page}");
    assert!(!page.contains("Nothing needs you"));
    assert!(!page.contains("SECRET-QUERY") && !page.contains(&secret) && !page.contains("<b>"));
    for role in ["member", "viewer"] {
        let page = today(role).await;
        assert!(!page.contains(STOPPED) && !page.contains(&link), "{role}");
    }
    t.admin_hook_post(&format!("{at}/on"), "").await;
    let page = today("admin").await;
    assert!(!page.contains(STOPPED) && page.contains("Nothing needs you"));

    t.hook_contact("Bo").await;
    t.hook_send_all().await;
    assert!(today("admin").await.contains(STOPPED));
    let (status, _) = t.admin_hook_post(&format!("{at}/delete"), "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(!today("admin").await.contains(STOPPED));
}

// ---- Restore, restart, sleep --------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_holds_deliveries_until_resume_and_wake_at_follows() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    assert_eq!(t.hook_wake().await, Value::Null);
    t.hook_contact("Ada").await;
    assert!(t.hook_wake().await.is_string(), "a delivery is due");
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "").unwrap();
    let m = marker.clone();
    t.db.call(move |c| highwest::engine::pause_if_restored(c, &m, highwest::now_ms()))
        .await
        .unwrap();
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(rx.count(), 0);
    assert_eq!(t.hook_wake().await, Value::Null);
    let page = t.get("/settings/apps", Some(&t.person("admin"))).await.2;
    assert!(page.contains("Webhooks are paused because this app was restored."));
    let (status, _) = t.admin_hook_post("/workflows/resume", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    rx.set(|s| s.status = 500);
    let now = later();
    assert_eq!(t.hook_pass(now).await, 1);
    let at: jiff::Timestamp = t.hook_wake().await.as_str().unwrap().parse().unwrap();
    assert_eq!(
        at.as_millisecond(),
        t.hook_due().await,
        "the earliest retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_survive_a_restart_and_nothing_delivered_goes_again() {
    let (t, dns, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    rx.set(|s| s.status = 500);
    t.hook_contact("Ada").await;
    t.hook_pass(later()).await;
    let (path, key, due) = (t.path.clone(), t.key.clone(), t.hook_due().await);
    t.db.close().await;
    let net = || dns.net(Duration::from_secs(30), false);
    let t = boot(path.clone(), key.clone(), net(), false).await;
    assert_eq!(t.hook_pass(due - 1).await, 0);
    rx.set(|s| s.status = 200);
    assert_eq!(t.hook_pass(due).await, 1);
    assert_eq!(rx.header(0, "webhook-id"), rx.header(1, "webhook-id"));
    t.db.close().await;
    let t = boot(path, key, net(), false).await;
    assert_eq!(t.hook_pass(due + 999_999).await, 0);
    assert_eq!(rx.count(), 2);

    // Cut off during the last attempt: it is not tried a tenth time.
    t.hook_sql("UPDATE webhook_deliveries SET state = 'waiting', attempts = 9, due_at = 1")
        .await;
    assert_eq!(t.hook_pass(due + 999_999).await, 0);
    assert_eq!(t.hook_log().await, ["gave_up 9 200"]);
    assert_eq!(rx.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutting_down_records_what_is_in_flight() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    let go = rx.hold();
    webhooks::spawn(t.state.clone());
    t.hook_contact("Ada").await;
    rx.wait_for(1).await;
    assert!(t.hook_wake().await.is_string(), "sending is executing now");
    // `join!` starts the shutdown first, so the answer arrives while it is waiting.
    tokio::join!(t.state.hooks.drain(Duration::from_secs(30)), async {
        go.notify_one()
    });
    assert_eq!(t.hook_log().await, ["delivered 1 200"]);
    t.hook_contact("Bo").await;
    assert_eq!(t.hook_pass(later()).await, 0, "nothing new starts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_receiver_holds_up_nothing_else() {
    let (t, dns, rx) = world().await;
    let slow = Receiver::start().await;
    let go = slow.hold();
    dns.name("slow.example", &[&[SLOW]]);
    dns.at(SLOW, slow.addr);
    // The slow one first, so a sender that took them in turn would reach it first.
    t.hook("https://slow.example/h", "contact.created=on").await;
    t.hook(HOOK, "contact.created=on").await;
    webhooks::spawn(t.state.clone());
    t.hook_contact("Ada").await;
    slow.wait_for(1).await;
    rx.wait_for(1).await;
    t.hook_contact("Bo").await;
    rx.wait_for(2).await;
    let (status, _, _) = t.get("/contacts", Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK);
    // All of that happened with the slow one's first request still unanswered.
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM webhook_deliveries WHERE webhook_id = 1 AND result IS NULL"
        )
        .await,
        2
    );
    assert_eq!(slow.count(), 1, "one request in flight to each webhook");
    // When it does answer, its next delivery follows.
    go.notify_one();
    slow.wait_for(2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receiver_that_never_answers_has_its_request_ended_at_the_limit() {
    let dns = Dns::default();
    let rx = Receiver::start().await;
    rx.set(|s| s.delay = Duration::from_secs(60));
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let net = dns.net(Duration::from_millis(500), false);
    let t = boot(tmpdir().join("highwest.db"), new_key(), net, false).await;
    t.hook(HOOK, "contact.created=on").await;
    t.hook_contact("Ada").await;
    // The pass waits for the request's own thread, so this is the request ending.
    let done = tokio::time::timeout(Duration::from_secs(30), t.hook_pass(later())).await;
    assert_eq!(done.expect("the request ended"), 1);
    assert_eq!(t.hook_log().await, ["waiting 1 timeout"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_address_gets_at_most_five_a_second() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.created=on").await;
    for name in ["Ada", "Bo", "Cy"] {
        t.hook_contact(name).await;
    }
    let started = std::time::Instant::now();
    webhooks::spawn(t.state.clone());
    rx.wait_for(3).await;
    assert!(started.elapsed() >= Duration::from_millis(400));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_a_workflow_makes_wakes_the_sender() {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "contact.tagged=on").await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "welcomed", "next": null } } }),
    )
    .await;
    webhooks::spawn(t.state.clone());
    highwest::engine::spawn(
        t.db.clone(),
        t.state.wake.clone(),
        vec![t.state.hooks.wake.clone()],
        Default::default(),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Added with no web request, so only the workflow scheduler can tell the sender.
    t.contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.state.wake.notify_one();
    rx.wait_for(1).await;
    assert_eq!(rx.body(0)["type"], "contact.tagged");
}

// ---- Who may, and the secret ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_on_screen_can_see_or_change_webhooks() {
    let (t, _, _) = world().await;
    let (id, _) = t.hook(HOOK, "everything=on").await;
    let add = "url=https%3A%2F%2Fgood.example%2Ftwo&everything=on";
    let posts = [
        "/settings/apps".to_owned(),
        format!("/settings/apps/{id}"),
        format!("/settings/apps/{id}/test"),
        format!("/settings/apps/{id}/off"),
        format!("/settings/apps/{id}/on"),
        format!("/settings/apps/{id}/delete"),
    ];
    let gets = [
        "/settings/apps".to_owned(),
        "/settings/apps/new".to_owned(),
        format!("/settings/apps/{id}"),
        format!("/settings/apps/{id}/delete"),
    ];
    for role in ["viewer", "member"] {
        for path in &gets {
            let (status, _, page) = t.get(path, Some(&t.person(role))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
            assert!(!page.contains("good.example"));
        }
        for path in &posts {
            let (status, _) = t.page_post(path, role, add).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    for (i, path) in gets.iter().enumerate() {
        let agent = t.agent(&format!("hooks-{i}"), "admin");
        let (status, _, _) = t.get(path, Some(&agent)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "agent {path}");
    }
    let admin = t.person("admin");
    for path in &posts {
        for (origin, site) in [
            (Some("https://other.example"), None),
            (Some(ISS), Some("same-site")),
            (None, None),
        ] {
            let (status, _, _) = t.post_form(path, &admin, origin, site, add).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} {origin:?}");
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM webhooks").await, 1);
    assert_eq!(t.hook_state(id).await, "on -");
    assert!(t.hook_log().await.is_empty());
    assert!(
        !include_str!("../../contract/tools.v1.json").contains("webhook"),
        "agents have no tool for it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run by the_signing_secret_is_shown_once_and_never_again, to capture its output"]
async fn hook_secret_scenario_child() {
    let dir = PathBuf::from(std::env::var("HW_HOOK_CHILD_DIR").unwrap());
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(dir.join("highwest.db"), new_key(), net, true).await;
    let (id, secret) = t.hook(HOOK, "everything=on").await;
    // Handed to the parent in a file beside the database it must not be in.
    std::fs::write(dir.join("shown.txt"), &secret).unwrap();
    t.hook_contact("Ada").await;
    rx.set(|s| s.status = 500);
    t.hook_pass(later()).await;
    rx.set(|s| s.status = 410);
    t.hook_pass(later() + 200_000).await;
    let at = format!("/settings/apps/{id}");
    t.admin_hook_post(&format!("{at}/on"), "").await;
    t.admin_hook_post(&at, "url=http%3A%2F%2Fnope&everything=on")
        .await;
    let mut pages = String::new();
    for path in [
        "/today".to_owned(),
        "/settings".to_owned(),
        "/settings/apps".to_owned(),
        "/settings/apps/new".to_owned(),
        at.clone(),
        format!("{at}/delete"),
        "/contacts/1".to_owned(),
        "/settings/import-export".to_owned(),
    ] {
        let (status, h, page) = t.get(&path, Some(&t.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        pages.push_str(&format!("{h:?}{page}"));
    }
    let (_, export) = t
        .admin_hook_post("/settings/import-export/export", "")
        .await;
    assert!(export.contains("ada@example.com"), "{export}");
    pages.push_str(&export);
    pages.push_str(
        &t.sql_text("SELECT group_concat(action || ' ' || object || ' ' || coalesce(detail, ''), ';') FROM activity")
            .await,
    );
    pages.push_str(&rx.all_text());
    std::fs::write(dir.join("pages.txt"), pages).unwrap();
    t.db.close().await;
    println!("== child done");
}

#[test]
fn the_signing_secret_is_shown_once_and_never_again() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "webhooks::hook_secret_scenario_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_HOOK_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let output = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    let output = String::from_utf8_lossy(&output).into_owned();
    assert!(out.status.success(), "{output}");
    assert!(
        output.contains("== child done") && output.contains("POST /settings/apps 200"),
        "{output}"
    );
    let secret = std::fs::read_to_string(dir.join("shown.txt")).unwrap();
    let raw = B64_STD.decode(&secret[6..]).unwrap();
    let pages = std::fs::read_to_string(dir.join("pages.txt")).unwrap();
    assert!(pages.contains("good.example"));
    let mut stored = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("highwest.db")
        {
            stored.extend(std::fs::read(path).unwrap());
        }
    }
    assert!(stored.len() > 4096);
    let has = |all: &[u8], find: &[u8]| all.windows(find.len()).any(|w| w == find);
    // Neither the secret as shown, nor its text without the prefix.
    for find in [secret.as_bytes(), &secret.as_bytes()[6..]] {
        assert!(!has(pages.as_bytes(), find), "in a page, export or request");
        assert!(!has(output.as_bytes(), find), "in the log");
        assert!(!has(&stored, find), "in the database");
    }
    assert!(!has(&stored, &raw), "the key itself in the database");
    // The address is never in the log either.
    assert!(!output.contains("good.example"), "{output}");
}

// ---- Step A1: a key and everything it touches --------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run by a_key_is_in_no_page_log_error_export_webhook_or_database, to capture its output"]
async fn api_key_scenario_child() {
    let dir = PathBuf::from(std::env::var("HW_KEY_CHILD_DIR").unwrap());
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let net = dns.net(Duration::from_secs(30), false);
    let t = boot(dir.join("highwest.db"), new_key(), net, true).await;
    t.hook(HOOK, "everything=on").await;
    let (status, page) = t
        .admin_hook_post("/settings/keys", "name=Zapier&access=change")
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let key = page.split("value=\"hw_").nth(1).expect("a key");
    let key = format!("hw_{}", key.split('"').next().unwrap());
    // Handed to the parent in a file beside the database it must not be in.
    std::fs::write(dir.join("shown.txt"), &key).unwrap();
    // A platform-made key is answered the same way once, and is just as absent afterwards.
    let n = now();
    let statement = sign(
        &t.key,
        head("bw-platform+jwt"),
        json!({ "iss": ISS, "aud": AUD, "sub": "bluewest", "use": "make-key", "kind": "platform",
                "iat": n, "exp": n + 60, "jti": "platform-key-log", "email": "admin@example.com",
                "name": "Ada Lane", "role": "admin", "act": { "id": "agent-1", "name": "Hermes" },
                "access": "change" }),
    );
    let req = Request::post("/_bw/keys")
        .header("x-tent-identity", statement)
        .body(Body::empty())
        .unwrap();
    let (status, _, answer) = t.send(req).await;
    assert_eq!(status, StatusCode::OK);
    let answer: Value = serde_json::from_str(&answer).unwrap();
    std::fs::write(
        dir.join("platform-shown.txt"),
        answer["key"].as_str().unwrap(),
    )
    .unwrap();
    let mut pages = String::new();
    // Calls that work, fail, and put the key where it does not belong.
    let calls: [(&str, String, &str, &str); 7] = [
        (
            "POST",
            "/api/v1/add_contact".into(),
            "application/json",
            r#"{"firstName":"Ada","email":"ada@example.com"}"#,
        ),
        (
            "POST",
            "/api/v1/view_contact".into(),
            "application/json",
            r#"{"contactId":999}"#,
        ),
        (
            "POST",
            "/api/v1/add_contact".into(),
            "application/json",
            "{",
        ),
        ("GET", "/api/v1/add_contact".into(), "application/json", ""),
        ("POST", "/api/v1/add_contact".into(), "text/plain", "x"),
        ("POST", format!("/api/v1/{key}"), "application/json", "{}"),
        (
            "POST",
            format!("/api/v1/list_contacts?key={key}"),
            "application/json",
            "{}",
        ),
    ];
    for (method, path, content_type, body) in calls {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        let (_, h, answer) = t.send(req).await;
        pages.push_str(&format!("{h:?}{answer}"));
    }
    t.hook_send_all().await;
    assert!(rx.count() > 0, "the key's write told the webhook");
    let id = t.sql_text("SELECT id FROM api_keys").await;
    let contact = t.sql_i64("SELECT max(id) FROM contacts").await;
    for path in [
        "/today".to_owned(),
        "/settings".to_owned(),
        "/settings/apps".to_owned(),
        "/settings/apps/new".to_owned(),
        "/settings/keys/new".to_owned(),
        format!("/settings/keys/{id}/revoke"),
        "/contacts".to_owned(),
        format!("/contacts/{contact}"),
        "/settings/import-export".to_owned(),
    ] {
        let (status, h, page) = t.get(&path, Some(&t.person("admin"))).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        pages.push_str(&format!("{h:?}{page}"));
    }
    let (_, export) = t
        .admin_hook_post("/settings/import-export/export", "")
        .await;
    assert!(export.contains("ada@example.com"), "{export}");
    pages.push_str(&export);
    t.admin_hook_post(&format!("/settings/keys/{id}/revoke"), "")
        .await;
    pages.push_str(&rx.all_text());
    std::fs::write(dir.join("pages.txt"), pages).unwrap();
    t.db.close().await;
    println!("== child done");
}

#[test]
fn a_key_is_in_no_page_log_error_export_webhook_or_database() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "webhooks::api_key_scenario_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_KEY_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let output = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    let output = String::from_utf8_lossy(&output).into_owned();
    assert!(out.status.success(), "{output}");
    assert!(
        output.contains("== child done") && output.contains("POST /api/v1/{*rest} 201"),
        "{output}"
    );
    let keys = [
        std::fs::read_to_string(dir.join("shown.txt")).unwrap(),
        std::fs::read_to_string(dir.join("platform-shown.txt")).unwrap(),
    ];
    let pages = std::fs::read_to_string(dir.join("pages.txt")).unwrap();
    assert!(pages.contains("Zapier"));
    assert!(
        output.contains("POST /_bw/keys 200"),
        "the platform call was not exercised:\n{output}"
    );
    let mut stored = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("highwest.db")
        {
            stored.extend(std::fs::read(path).unwrap());
        }
    }
    assert!(stored.len() > 4096);
    let has = |all: &[u8], find: &[u8]| all.windows(find.len()).any(|w| w == find);
    for key in keys {
        let raw = B64.decode(&key[3..]).unwrap();
        // Neither the key as shown, nor its text without the prefix.
        for find in [key.as_bytes(), &key.as_bytes()[3..]] {
            assert!(
                !has(pages.as_bytes(), find),
                "in a page, answer, export or webhook"
            );
            assert!(!has(output.as_bytes(), find), "in the log");
            assert!(!has(&stored, find), "in the database");
        }
        assert!(!has(&stored, &raw), "the key's bytes in the database");
    }
}

// ---- Step W2: the other events ----------------------------------------------------------------

const ADA: &str = "person:admin@example.com";

impl T {
    /// `type by` of every delivery queued since the last look, sorted; the queue is emptied.
    async fn queued(&self) -> Vec<String> {
        self.db
            .call(|c| {
                let rows = c
                    .prepare("SELECT type || ' ' || coalesce(nullif(actor, ''), 'UNSIGNED') FROM webhook_deliveries ORDER BY 1")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                c.execute("DELETE FROM webhook_deliveries", [])?;
                Ok(rows)
            })
            .await
            .unwrap()
    }

    /// A screen's post that saves, and what it queued.
    async fn did(&self, role: &str, path: &str, form: &str) -> Vec<String> {
        let (status, page) = self.page_post(path, role, form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}: {page}");
        self.queued().await
    }

    /// A tool call by an agent acting for a member, and what it queued, without the actor.
    async fn tooled(&self, name: &str, input: Value) -> Vec<String> {
        self.tool_ok(name, input).await;
        let queued = self.queued().await;
        queued
            .iter()
            .map(|q| {
                let (kind, by) = q.split_once(' ').unwrap();
                assert!(by.starts_with("agent:a1:"), "{q}");
                kind.to_owned()
            })
            .collect()
    }
}

/// An app with one webhook ticked for everything.
async fn all_told() -> (T, Receiver) {
    let (t, _, rx) = world().await;
    t.hook(HOOK, "everything=on").await;
    (t, rx)
}

/// The same with email connected and a fake provider, and a time of day workflows may send.
async fn all_told_with_mail() -> (T, Fake, Receiver) {
    let mail = Fake::start().await;
    let dns = Dns::default();
    let rx = Receiver::start().await;
    dns.name("good.example", &[&[GOOD]]);
    dns.at(GOOD, rx.addr);
    let t = boot_with(
        tmpdir().join("highwest.db"),
        new_key(),
        dns.net(Duration::from_secs(30), false),
        false,
        mail.endpoints(),
    )
    .await;
    t.mail_ready().await;
    t.hook(HOOK, "everything=on").await;
    (t, mail, rx)
}

fn by(kinds: &[&str], who: &str) -> Vec<String> {
    kinds.iter().map(|k| format!("{k} {who}")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screen_tells_each_change_once_and_a_save_that_changes_nothing_says_nothing() {
    let (t, _) = all_told().await;
    let none: [&str; 0] = [];
    let edit = |company: &str| {
        format!(
            "first_name=Ada&last_name=&email={}&phone=&company={company}&owner_email={}",
            enc("ada@example.com"),
            enc("admin@example.com")
        )
    };
    t.hook_contact("Ada").await;
    assert_eq!(t.queued().await, by(&["contact.created"], ADA));
    let at = "/contacts/1";
    assert_eq!(
        t.did("admin", &format!("{at}/edit"), &edit("Bakery")).await,
        by(&["contact.updated"], ADA)
    );
    assert_eq!(
        t.did("admin", &format!("{at}/edit"), &edit("Bakery")).await,
        none
    );
    let tags = format!("{at}/tags");
    assert_eq!(
        t.did("admin", &tags, "tag=vip&action=add").await,
        by(&["contact.tagged"], ADA)
    );
    // A tag it has already is said on the page, and sent nowhere.
    let (status, page) = t.page_post(&tags, "admin", "tag=vip&action=add").await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert_eq!(t.queued().await, none);
    assert_eq!(
        t.did("admin", &tags, "tag=vip&action=remove").await,
        by(&["contact.updated"], ADA)
    );
    assert_eq!(t.did("admin", &tags, "tag=vip&action=remove").await, none);
    t.did("admin", &tags, "tag=kept&action=add").await;

    assert_eq!(
        t.did("admin", &format!("{at}/notes"), "body=Called").await,
        by(&["note.added"], ADA)
    );
    let stage = t.sql_i64("SELECT min(id) FROM stages").await;
    t.did(
        "admin",
        "/pipeline/deals",
        &format!("contact_id=1&title=Roof&value=10&currency=USD&owner_email=&stage_id={stage}"),
    )
    .await;
    assert_eq!(
        t.did("admin", "/pipeline/deals/1/notes", "body=Quoted")
            .await,
        by(&["note.added"], ADA)
    );
    assert_eq!(
        t.did("admin", "/pipeline/deals/1/tasks", "title=Measure")
            .await,
        by(&["task.created"], ADA)
    );
    assert_eq!(
        t.did("admin", &format!("{at}/tasks"), "title=Ring").await,
        by(&["task.created"], ADA)
    );
    assert_eq!(
        t.did("member", "/tasks/1/done", "").await,
        by(&["task.completed"], "person:member@example.com")
    );
    assert_eq!(t.did("member", "/tasks/1/done", "").await, none);
    assert_eq!(t.did("member", "/tasks/1/reopen", "").await, none);

    assert_eq!(
        t.did("admin", &format!("{at}/archive"), "").await,
        by(&["contact.updated"], ADA)
    );
    assert_eq!(t.did("admin", &format!("{at}/archive"), "").await, none);
    assert_eq!(
        t.did("admin", &format!("{at}/restore"), "").await,
        by(&["contact.updated"], ADA)
    );
    assert_eq!(t.did("admin", &format!("{at}/restore"), "").await, none);
    // Consent to texts is a person's record, not a detail an app is told changed.
    t.hook_sql(
        "UPDATE contacts SET phone = '+13125550100' WHERE id = 1; DELETE FROM webhook_deliveries",
    )
    .await;
    assert_eq!(
        t.did("admin", &format!("{at}/consent"), "consent=yes&note=Asked")
            .await,
        none
    );
    // Its tags, notes, deals and tasks go with it and say nothing of their own.
    assert_eq!(
        t.did("admin", &format!("{at}/delete"), "name=Ada").await,
        by(&["contact.deleted"], ADA)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_tells_each_change_once() {
    let (t, _) = all_told().await;
    t.hook_sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'mailgun', 'EMkeyEMkeyEMkeyEMkey00', '{}', x'00', 'connected', 'person:admin@example.com', 1, 1)",
    )
    .await;
    let none: [&str; 0] = [];
    assert_eq!(
        t.tooled(
            "add_contact",
            json!({ "firstName": "Ada", "email": "ada@example.com", "tags": ["vip"] })
        )
        .await,
        ["contact.created", "contact.tagged"]
    );
    let company = json!({ "contactId": 1, "patch": { "company": "Bakery" } });
    assert_eq!(
        t.tooled("update_contact", company.clone()).await,
        ["contact.updated"]
    );
    assert_eq!(t.tooled("update_contact", company).await, none);
    assert_eq!(
        t.tooled("tag_contact", json!({ "contactId": 1, "remove": ["vip"] }))
            .await,
        ["contact.updated"]
    );
    assert_eq!(
        t.tooled("add_note", json!({ "contactId": 1, "body": "Called" }))
            .await,
        ["note.added"]
    );
    assert_eq!(
        t.tooled("add_task", json!({ "contactId": 1, "title": "Ring" }))
            .await,
        ["task.created"]
    );
    assert_eq!(
        t.tooled("complete_task", json!({ "taskId": 1 })).await,
        ["task.completed"]
    );
    assert_eq!(
        t.tooled("complete_task", json!({ "taskId": 1 })).await,
        none
    );
    assert_eq!(
        t.tooled(
            "draft_message",
            json!({ "contactId": 1, "channel": "email", "subject": "Hi", "body": "Hello" })
        )
        .await,
        ["message.waiting"]
    );
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 7 }, "next": null } } }),
    )
    .await;
    t.tag_at(1, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    t.queued().await;
    assert_eq!(
        t.tooled("add_opt_out", json!({ "contactId": 1, "channel": "email" }))
            .await,
        ["contact.opted_out"]
    );
    assert_eq!(
        t.tooled("add_opt_out", json!({ "contactId": 1, "channel": "email" }))
            .await,
        none
    );
    // No agent stops a run, so there is nothing to tell.
    let (status, _) = t
        .tool("stop_workflow_run", "member", json!({ "runId": 1 }))
        .await;
    assert!(!status.is_success());
    assert_eq!(t.queued().await, none);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_tells_each_row_once_and_an_unchanged_file_says_nothing() {
    let (t, _) = all_told().await;
    let csv = |company: &str| format!("first_name,email,company\nAda,ada@example.com,{company}\n");
    let told = async |csv: String| {
        let (status, page) = super::import_export::import_csv(&t, &csv).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let queued = t.queued().await;
        queued
            .iter()
            .map(|q| {
                let (kind, who) = q.split_once(' ').unwrap();
                assert!(who.starts_with("import:"), "{q}");
                kind.to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(told(csv("")).await, ["contact.created"]);
    assert_eq!(told(csv("")).await, [""; 0]);
    assert_eq!(told(csv("Bakery")).await, ["contact.updated"]);
    let mut both = told("email,tags,DND\nada@example.com,vip,yes\n".into()).await;
    both.sort();
    assert_eq!(both, ["contact.opted_out", "contact.tagged"]);
}

/// However much a row does, each webhook hears of it once, with every tag in the one post.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_imported_row_is_one_post_with_its_tags_in_it() {
    let (t, rx) = all_told().await;
    t.hook("https://good.example/tags", "contact.tagged=on")
        .await;
    let told = async |csv: &str| {
        let (status, page) = super::import_export::import_csv(&t, csv).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        t.db.call(|c| {
            c.prepare(
                "SELECT w.url || ' ' || d.type FROM webhook_deliveries d JOIN webhooks w ON w.id = d.webhook_id
                 WHERE d.state = 'waiting' ORDER BY d.id",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()
        })
        .await
        .unwrap()
    };
    const TAGS: &str = "https://good.example/tags contact.tagged";
    let to = |kind: &str| format!("{HOOK} {kind}");
    assert_eq!(
        told("first_name,email,tags\nAda,ada@example.com,\"vip, warm, west\"\nBo,bo@example.com,vip\n").await,
        [
            to("contact.created"),
            TAGS.into(),
            to("contact.created"),
            TAGS.into()
        ]
    );
    t.hook_send_all().await;
    assert_eq!(rx.count(), 4);
    for i in 0..4 {
        let body = rx.body(i);
        if body["data"]["contact"]["untrusted"]["first_name"] == "Ada" {
            assert_eq!(
                body["data"]["contact"]["untrusted"]["tags"],
                json!(["vip", "warm", "west"])
            );
        }
    }
    // A contact already here who gains a company and two tags, and opts out of both channels.
    assert_eq!(
        told(
            "email,phone,company,tags,DND\nada@example.com,+14155550123,Bakery,\"new, hot\",yes\n"
        )
        .await,
        [to("contact.updated"), TAGS.into(), to("contact.opted_out")]
    );
}

/// Whatever else happens to a row, a webhook that ticked tags alone hears once of its tags. One
/// that also ticked what else happened hears only that, with the tags in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tagged_row_reaches_a_webhook_that_listens_only_for_tags() {
    let (t, _, rx) = world().await;
    for (path, ticks) in [
        ("tags", "contact.tagged=on"),
        ("new", "contact.tagged=on&contact.created=on"),
        ("changed", "contact.tagged=on&contact.updated=on"),
    ] {
        t.hook(&format!("https://good.example/{path}"), ticks).await;
    }
    let told = async |csv: &str| {
        let (status, page) = super::import_export::import_csv(&t, csv).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let told = t
            .sql_text(
                "SELECT group_concat(replace(w.url, 'https://good.example/', '') || ' ' || d.type, ', ' ORDER BY w.id, d.id)
                 FROM webhook_deliveries d JOIN webhooks w ON w.id = d.webhook_id WHERE d.state = 'waiting'",
            )
            .await;
        let from = rx.count();
        t.hook_send_all().await;
        for i in from..rx.count() {
            let tags = rx.body(i)["data"]["contact"]["untrusted"]["tags"].clone();
            assert!(tags.as_array().unwrap().len() >= 2, "{tags}");
        }
        told
    };
    assert_eq!(
        told("first_name,email,tags\nAda,ada@example.com,\"vip, warm\"\n").await,
        "tags contact.tagged, new contact.created, changed contact.tagged"
    );
    // Already here, and gains a company with two tags.
    assert_eq!(
        told("email,company,tags\nada@example.com,Bakery,\"new, hot\"\n").await,
        "tags contact.tagged, new contact.tagged, changed contact.updated"
    );
    // Already here, and gains only a tag.
    assert_eq!(
        told("email,tags\nada@example.com,last\n").await,
        "tags contact.tagged, new contact.tagged, changed contact.tagged"
    );
}

/// An import never fills a queue: it waits for a webhook that keeps up, and one that does not
/// holds it an hour at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_waits_for_a_long_queue_and_turns_no_webhook_off() {
    let (t, _, _) = world().await;
    let t = Arc::new(t);
    let (id, _) = t.hook(HOOK, "everything=on").await;
    pile_up(&t, id, webhooks::MAX_WAITING - 10).await;
    let file: String = std::iter::once("first_name,email,tags\n".to_owned())
        .chain((0..20).map(|n| format!("P{n},p{n}@example.com,vip\n")))
        .collect();
    let importer = t.clone();
    let import =
        tokio::spawn(async move { super::import_export::import_csv(&importer, &file).await });
    let admin = t.person("admin");
    let waits = async {
        loop {
            let page = t.get("/settings/import-export", Some(&admin)).await.2;
            if page.contains("waiting for your webhooks to catch up") {
                assert!(
                    page.contains("Still importing: 0 of 20 rows done."),
                    "{page}"
                );
                return;
            }
            assert!(!import.is_finished(), "the import did not wait");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), waits)
        .await
        .expect("the page never said it waits");
    t.hook_pass(later()).await;
    assert_eq!(t.hook_state(id).await, "on -");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);

    // It got enough of them through.
    t.sql("DELETE FROM webhook_deliveries WHERE id % 5 = 0")
        .await;
    let (status, page) = import.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 20);
    t.hook_pass(later()).await;
    assert_eq!(t.hook_state(id).await, "on -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_webhook_holds_an_import_an_hour_at_most() {
    const HOUR: i64 = 3_600_000;
    let (t, _, _) = world().await;
    let (id, _) = t.hook(HOOK, "everything=on").await;
    let room = async |since: i64, now: i64| {
        t.db.call(move |c| webhooks::has_room(c, since, now))
            .await
            .unwrap()
    };
    pile_up(&t, id, webhooks::NEARLY_FULL - 1).await;
    assert!(room(HOUR, HOUR).await);
    pile_up(&t, id, 1).await;
    // Nothing got through since the import began at one hour.
    assert!(!room(HOUR, HOUR).await);
    assert!(!room(HOUR, 2 * HOUR - 1).await);
    assert!(room(HOUR, 2 * HOUR).await);
    // Something did, half an hour in.
    t.sql(&format!(
        "UPDATE webhooks SET succeeded_at = {}",
        HOUR * 3 / 2
    ))
    .await;
    assert!(!room(HOUR, 2 * HOUR).await);
    assert!(room(HOUR, HOUR * 5 / 2).await);
    // After a restore nothing can get through until Resume, so the hour begins only then.
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    let waits =
        t.db.call(move |c| {
            let file = b"first_name,email\nAda,ada@example.com\n";
            let Ok(parsed) = import_export::parse_file("contacts.csv", file, &[], None) else {
                panic!("the file was refused");
            };
            let skip = import_export::MatchChoice::Skip;
            let mut import = import_export::Import::new(parsed, skip, false, "owner@example.com");
            engine::pause_if_restored(c, &marker, 3 * HOUR)?;
            let mut waits = vec![
                import.must_wait(c, 3 * HOUR)?,
                import.must_wait(c, 9 * HOUR)?,
            ];
            engine::resume(c, ADMIN, 9 * HOUR)?;
            for at in [9 * HOUR + 1, 10 * HOUR - 1, 10 * HOUR] {
                waits.push(import.must_wait(c, at)?);
            }
            Ok(waits)
        })
        .await
        .unwrap();
    assert_eq!(waits, [true, true, true, true, false]);
    t.sql("UPDATE webhooks SET state = 'off', off_reason = 'person'")
        .await;
    assert!(room(HOUR, HOUR).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_tells_each_step_once_and_each_way_a_run_ends() {
    let (t, _) = all_told().await;
    let steps = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "new", "next": "b" },
            "b": { "type": "add_note", "body": "Welcome", "next": "c" },
            "c": { "type": "add_task", "title": "Ring", "dueInDays": 0, "next": "d" },
            "d": { "type": "remove_tag", "tag": "new", "next": null } } }),
        )
        .await;
    t.hook_contact("Ada").await;
    assert_eq!(t.queued().await, by(&["contact.created"], ADA));
    t.drain(highwest::now_ms()).await;
    let workflow = format!("workflow:{steps}");
    let mut expected = by(
        &[
            "contact.tagged",
            "contact.updated",
            "note.added",
            "task.created",
        ],
        &workflow,
    );
    expected.push("workflow.run_ended system".into());
    assert_eq!(t.queued().await, expected);
    t.drain(highwest::now_ms() + 100 * 86_400_000).await;
    assert!(t.queued().await.is_empty(), "an ended run ends once");

    let waits = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "days": 7 }, "next": null } } }),
        )
        .await;
    for contact in ["Bo", "Cy", "Di"] {
        t.hook_contact(contact).await;
    }
    t.drain(highwest::now_ms()).await;
    for id in 2..=4 {
        t.tag_at(id, "go", ADMIN, highwest::now_ms()).await;
    }
    t.drain(highwest::now_ms()).await;
    t.queued().await;
    let run = t
        .sql_i64(&format!(
            "SELECT min(id) FROM runs WHERE workflow_id = {waits}"
        ))
        .await;
    assert_eq!(
        t.did("admin", &format!("/runs/{run}/stop"), "").await,
        by(&["workflow.run_ended"], ADA)
    );
    // A run that can't go on fails.
    t.hook_sql(&format!(
        "UPDATE runs SET node_id = 'gone', due_at = 1 WHERE id = {}",
        run + 1
    ))
    .await;
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.queued().await, by(&["workflow.run_ended"], "system"));
    t.db.call(move |c| {
        highwest::engine::switch(c, waits, false, ADMIN, highwest::now_ms()).map(|_| ())
    })
    .await
    .unwrap();
    assert_eq!(t.queued().await, by(&["workflow.run_ended"], "system"));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_tells_once_that_it_waits_went_or_failed() {
    let (t, mail, _) = all_told_with_mail().await;
    let none: [&str; 0] = [];
    let now = highwest::now_ms();
    let ada = t.contact_at("ada@example.com", ADMIN, now).await;
    t.queued().await;
    let send = async |body: &str| {
        let (status, _, page) = t
            .email_post(
                &format!("/contacts/{ada}/email"),
                "member",
                &[("subject", "Hi"), ("body", body)],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    };
    const MEMBER: &str = "person:member@example.com";
    send("One").await;
    assert_eq!(t.queued().await, none, "queued to go is not news");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(t.queued().await, by(&["message.sent"], MEMBER));
    t.hook_sql("UPDATE messages SET state = 'delivered'").await;
    assert_eq!(t.queued().await, none, "delivered was already sent");
    t.hook_sql("UPDATE messages SET state = 'failed'").await;
    assert_eq!(t.queued().await, by(&["message.failed"], MEMBER));

    mail.set(|s| s.send_status = 400);
    send("Two").await;
    t.pass(highwest::now_ms()).await;
    assert_eq!(t.queued().await, by(&["message.failed"], MEMBER));
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert_eq!(t.queued().await, none);
    mail.set(|s| s.send_status = 200);

    // An agent's tag starts a workflow whose email waits for a person, who sends it.
    let flow = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    t.tag_at(ada, "go", "agent:a1:max@example.com", now).await;
    t.drain(highwest::now_ms()).await;
    let waiting: Vec<String> = t.queued().await;
    assert_eq!(
        waiting,
        [
            "contact.tagged agent:a1:max@example.com".to_owned(),
            format!("message.waiting workflow:{flow}"),
        ]
    );
    let message = t
        .sql_i64("SELECT id FROM messages WHERE state = 'waiting'")
        .await;
    let seen = t.seen(message).await;
    assert_eq!(
        t.did(
            "member",
            &format!("/messages/{message}/send"),
            &format!("seen={seen}")
        )
        .await,
        none
    );
    t.drain(highwest::now_ms()).await;
    t.queued().await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(t.queued().await, by(&["message.sent"], MEMBER));

    // The provider may have it: it waits for a person. Then a restore holds a queued one.
    send("Three").await;
    t.hook_sql("UPDATE messages SET state = 'sending', attempt = 1 WHERE body = 'Three'")
        .await;
    let three = t
        .sql_i64("SELECT id FROM messages WHERE body = 'Three'")
        .await;
    t.db.call(move |c| {
        highwest::send::record(c, three, &highwest::send::Outcome::Unconfirmed, now)
    })
    .await
    .unwrap();
    assert_eq!(t.queued().await, by(&["message.waiting"], MEMBER));
    send("Four").await;
    t.hook_sql("UPDATE messages SET state = 'sending', attempt = 1 WHERE body = 'Four'")
        .await;
    send("Five").await;
    assert!(t.queued().await.is_empty());
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "").unwrap();
    let told = "SELECT count(*) FROM webhook_deliveries";
    let before = t.sql_i64(told).await;
    // Parked by the restore, queued or mid-send: nothing is told, now or when an admin resumes.
    for _ in 0..2 {
        let m = marker.clone();
        t.db.call(move |c| highwest::engine::pause_if_restored(c, &m, highwest::now_ms()))
            .await
            .unwrap();
    }
    let parked =
        "SELECT count(*) FROM messages WHERE state = 'waiting' AND waiting_reason = 'restore'";
    assert_eq!(t.sql_i64(parked).await, 2);
    let (status, _) = t.admin_hook_post("/workflows/resume", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(t.queued().await.is_empty());
    assert_eq!(t.sql_i64(told).await, before);
    // What happens after Resume is told as before.
    t.hook_sql("UPDATE messages SET state = 'failed' WHERE body = 'Five'")
        .await;
    assert_eq!(t.queued().await, by(&["message.failed"], MEMBER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opt_out_is_told_once_for_the_contact_who_has_the_address() {
    let (t, _) = all_told().await;
    let none: [&str; 0] = [];
    t.hook_contact("Ada").await;
    t.hook_sql("UPDATE contacts SET phone = '+13125550100' WHERE id = 1")
        .await;
    t.queued().await;
    let out = async |channel: &'static str, address: &'static str, at: i64| {
        t.db.call(move |c| highwest::inbox::opt_out(c, channel, address, "unsubscribe", at, at))
            .await
            .unwrap();
        t.queued().await
    };
    let told = by(&["contact.opted_out"], "system");
    assert_eq!(out("email", "ada@example.com", 100).await, told);
    assert_eq!(
        out("email", "ada@example.com", 200).await,
        none,
        "already out"
    );
    assert_eq!(out("email", "nobody@example.com", 100).await, none);
    assert_eq!(out("text", "+13125550100", 100).await, told);
    t.hook_sql("UPDATE opt_outs SET state = 'in' WHERE channel = 'email'")
        .await;
    assert_eq!(t.queued().await, none);
    assert_eq!(out("email", "ada@example.com", 300).await, told);

    // A person decides a reply meant stop.
    t.hook_sql(
        "DELETE FROM opt_outs;
         INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, flag, created_at)
         VALUES (1, 'text', 'in', '+13125550100', 'please stop', 'received', 'asked_stop', 5);",
    )
    .await;
    assert_eq!(
        t.did("member", "/messages/1/stop", "").await,
        by(&["contact.opted_out"], "person:member@example.com")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_is_told_once_when_made_moved_and_cancelled_and_blocked_time_never() {
    use super::calendar::{booking_form, day, team_with};
    let (t, _) = all_told().await;
    let none: [&str; 0] = [];
    const SAM: &str = "sam@example.com";
    const MEMBER: &str = "person:member@example.com";
    let kind = team_with(&t, SAM).await;
    let d = day(7);
    assert_eq!(
        t.did(
            "member",
            "/calendar/new",
            &booking_form(kind, SAM, d, "10:00", "Ada")
        )
        .await,
        by(&["booking.created", "contact.created"], MEMBER)
    );
    assert_eq!(
        t.did(
            "admin",
            "/calendar/block",
            &format!("person={}&from={d}T14%3A00&until={d}T15%3A00", enc(SAM))
        )
        .await,
        none
    );
    let into = |rev: i64, time: &str| {
        format!(
            "revision={rev}&person={}&date={d}&time={}",
            enc(SAM),
            enc(time)
        )
    };
    let at = "/calendar/bookings/1";
    assert_eq!(
        t.did("member", &format!("{at}/reschedule"), &into(1, "10:00"))
            .await,
        none
    );
    assert_eq!(
        t.did("member", &format!("{at}/reschedule"), &into(1, "11:00"))
            .await,
        by(&["booking.rescheduled"], MEMBER)
    );
    assert_eq!(
        t.did("member", &format!("{at}/cancel"), "revision=2").await,
        by(&["booking.cancelled"], MEMBER)
    );
    assert_eq!(
        t.did("member", &format!("{at}/cancel"), "revision=2").await,
        none
    );
    // A booking that fills in a blank on a contact changes the contact once.
    t.hook_sql(
        "UPDATE contacts SET email = NULL, phone = '+13125550100'; DELETE FROM webhook_deliveries",
    )
    .await;
    let filled = format!(
        "{}&email={}&phone=%2B13125550100",
        booking_form(kind, SAM, day(8), "10:00", "Ada"),
        enc("ada@example.com")
    );
    assert_eq!(
        t.did("member", "/calendar/new", &filled).await,
        by(&["booking.created", "contact.updated"], MEMBER)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_tells_each_change_once() {
    let (t, _) = all_told().await;
    let (_, key) = t.form_at("Contact us").await;
    t.start_now().await;
    let mut w = Strangers::new();
    let mut send = async |pairs: &[(&str, &str)]| {
        w.form(&key, ago_ms(1_000), pairs);
        w.arrive(&t).await;
        t.queued().await
    };
    let first = [
        ("name", "Bo"),
        ("email", "bo@example.com"),
        ("message", "Hello"),
    ];
    assert_eq!(
        send(&first).await,
        by(
            &["contact.created", "form.submitted", "note.added"],
            "form:1"
        )
    );
    assert_eq!(
        send(&first).await,
        by(&["form.submitted", "note.added"], "form:1")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_is_no_change_says_nothing_whoever_makes_it() {
    let (t, _) = all_told().await;
    t.hook_contact("Ada").await;
    t.hook_sql("UPDATE contacts SET phone = '+13125550100'")
        .await;
    t.hook_sql(
        "INSERT INTO tasks (contact_id, title, created_by, created_at, done_at) VALUES (1, 'x', 'system', 1, 2),
           (1, 'open', 'system', 1, NULL);
         INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at)
         VALUES (1, 'email', 'out', 'ada@example.com', 'x', 'failed', 1),
                (1, 'email', 'out', 'ada@example.com', 'x', 'waiting', 1);
         INSERT INTO booking_types (key, name, minutes, created_at, updated_at)
         VALUES ('AAAAAAAAAAAAAAAAAAAAAA', 'x', 30, 1, 1);
         INSERT INTO bookings (kind, person_email, start_at, end_at, source, created_at, updated_at)
         VALUES ('block', 'a@example.com', 10, 20, 'staff', 1, 1);
         INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, gap_minutes, source, created_at, updated_at)
         VALUES ('booking', 1, 'a@example.com', 1, 100, 200, 0, 'staff', 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         VALUES ('email', 'ada@example.com', 'out', 'unsubscribe', 1, 1);",
    )
    .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "x", "next": null } } }),
    )
    .await;
    t.tag_at(1, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    t.queued().await;
    for same in [
        "UPDATE contacts SET first_name = first_name, email = email, archived_at = archived_at",
        "UPDATE tasks SET done_at = 3 WHERE title = 'x'",
        "UPDATE tasks SET done_at = NULL WHERE title = 'open'",
        "UPDATE bookings SET cancelled_at = NULL",
        "UPDATE messages SET state = state",
        "UPDATE messages SET state = 'unconfirmed' WHERE state = 'waiting'",
        "UPDATE bookings SET start_at = start_at, person_email = person_email",
        "UPDATE bookings SET start_at = 11 WHERE kind = 'block'",
        "UPDATE bookings SET cancelled_at = 5, cancelled_by = 'system' WHERE kind = 'block'",
        "UPDATE runs SET state = 'stopped', end_reason = 'x' WHERE state = 'done'",
        "UPDATE opt_outs SET state = 'out'",
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
         VALUES ('text', '+13125550100', 'in', 'keyword', 1, 1)",
    ] {
        t.hook_sql(same).await;
        assert!(t.queued().await.is_empty(), "{same}");
    }
    t.hook_sql(
        "UPDATE bookings SET cancelled_at = 5, cancelled_by = 'system' WHERE kind = 'booking'",
    )
    .await;
    t.queued().await;
    for same in [
        "UPDATE bookings SET cancelled_at = 6 WHERE kind = 'booking'",
        "UPDATE bookings SET start_at = 101 WHERE kind = 'booking'",
    ] {
        t.hook_sql(same).await;
        assert!(t.queued().await.is_empty(), "{same}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_and_when_are_filled_in_once_and_never_changed_by_a_later_line() {
    let (t, rx) = all_told().await;
    // One that is off, and one ticked for something else: none of what follows is for them.
    let (off, _) = t
        .hook("https://good.example/off", "contact.updated=on")
        .await;
    t.admin_hook_post(&format!("/settings/apps/{off}/off"), "")
        .await;
    t.hook("https://good.example/other", "deal.moved=on").await;
    t.hook_contact("Ada").await;
    t.queued().await;
    let (status, _) = t.page_post("/contacts/1/archive", "admin", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _) = t.page_post("/contacts/1/restore", "member", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.queued().await,
        [
            "contact.updated person:admin@example.com",
            "contact.updated person:member@example.com"
        ]
    );
    // A change nothing signs for is HighWest's own.
    t.hook_sql("UPDATE contacts SET company = 'Bakery'").await;
    t.hook_send_all().await;
    assert_eq!(rx.body(rx.count() - 1)["by"], "system");
    // Once it has gone, a later line leaves it alone, and the save that writes it still saves.
    let (status, page) = t.page_post("/contacts/1/archive", "admin", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
}

// ---- What the new events carry -----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_new_events_carry_ids_and_no_title_note_or_message() {
    let (t, mail, rx) = all_told_with_mail().await;
    let now = highwest::now_ms();
    let kind = super::calendar::team_with(&t, "sam@example.com").await;
    let flow = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_note", "body": "SECRET-STEP-NOTE", "next": "b" },
            "b": { "type": "add_task", "title": "SECRET-STEP-TASK", "dueInDays": 0, "next": null } } }))
        .await;
    t.hook_contact("Ada").await;
    t.drain(highwest::now_ms()).await;
    t.did("admin", "/contacts/1/notes", "body=SECRET-NOTE")
        .await;
    t.hook_sql("DELETE FROM webhook_deliveries").await;
    let queue = async |path: &str, form: &str| {
        let (status, page) = t.page_post(path, "admin", form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}: {page}");
    };
    queue("/contacts/1/notes", "body=SECRET-NOTE").await;
    queue("/contacts/1/tasks", "title=SECRET-TASK").await;
    let task = t.sql_i64("SELECT max(id) FROM tasks").await;
    queue(&format!("/tasks/{task}/done"), "").await;
    queue(
        "/contacts/1/edit",
        &format!(
            "first_name=Ada&last_name=Lane&email={}&phone=&company=&owner_email=",
            enc("ada@example.com")
        ),
    )
    .await;
    let d = super::calendar::day(7);
    queue(
        "/calendar/new",
        &format!(
            "{}&contact_id=1",
            super::calendar::booking_form(kind, "sam@example.com", d, "10:00", "")
        ),
    )
    .await;
    queue(
        "/calendar/bookings/1/reschedule",
        &format!("revision=1&person=sam%40example.com&date={d}&time=11%3A00"),
    )
    .await;
    queue("/calendar/bookings/1/cancel", "revision=2").await;
    t.email_post(
        "/contacts/1/email",
        "admin",
        &[("subject", "SECRET-SUBJECT"), ("body", "SECRET-BODY")],
    )
    .await;
    // The email, and Sam's notice of the booking staff made.
    assert_eq!(t.pass(highwest::now_ms()).await, 2);
    mail.set(|s| s.send_status = 400);
    t.email_post(
        "/contacts/1/email",
        "admin",
        &[("subject", "SECRET-SUBJECT"), ("body", "SECRET-FAILED")],
    )
    .await;
    t.pass(highwest::now_ms()).await;
    t.live_workflow(mailer("go", "SECRET-FLOW-SUBJECT", "SECRET-FLOW-BODY"))
        .await;
    t.tag_at(1, "go", "agent:a1:max@example.com", now).await;
    t.drain(highwest::now_ms()).await;
    t.db.call(|c| {
        highwest::inbox::opt_out(
            c,
            "email",
            "ada@example.com",
            "unsubscribe",
            1,
            highwest::now_ms(),
        )
    })
    .await
    .unwrap();
    // A second contact, so a run is on record for the one the log keeps.
    t.hook_contact("Bo").await;
    t.drain(highwest::now_ms()).await;
    t.hook_send_all().await;

    let bodies: Vec<Value> = (0..rx.count()).map(|i| rx.body(i)).collect();
    let of = |kind: &str| {
        bodies
            .iter()
            .find(|b| b["type"] == kind && b["data"]["contact"]["id"] == 1)
            .unwrap_or_else(|| panic!("no {kind}"))["data"]
            .clone()
    };
    let contact = json!({ "id": 1, "untrusted": { "firstName": "Ada", "lastName": "Lane",
        "email": "ada@example.com", "phone": null, "company": "", "tags": ["go"] } });
    for kind in ["contact.updated", "contact.opted_out"] {
        assert_eq!(of(kind), json!({ "contact": contact }), "{kind}");
    }
    for (kind, key, record) in [
        ("note.added", "note", json!({ "id": 3 })),
        ("task.created", "task", json!({ "id": task })),
        ("task.completed", "task", json!({ "id": task })),
        ("booking.created", "booking", json!({ "id": 1 })),
        ("booking.rescheduled", "booking", json!({ "id": 1 })),
        ("booking.cancelled", "booking", json!({ "id": 1 })),
        (
            // Message 1 is the booking's "new time" email, discarded unsent by the cancel.
            "message.sent",
            "message",
            json!({ "id": 2, "channel": "email" }),
        ),
        (
            // 3 is the row that counts Sam's sent notice toward the day's limit.
            "message.failed",
            "message",
            json!({ "id": 4, "channel": "email" }),
        ),
        (
            "message.waiting",
            "message",
            json!({ "id": 5, "channel": "email" }),
        ),
    ] {
        let mut data = json!({ "contact": contact });
        data[key] = record;
        assert_eq!(of(kind), data, "{kind}");
    }
    let ended = bodies
        .iter()
        .find(|b| b["type"] == "workflow.run_ended" && b["data"]["run"]["workflowId"] == flow)
        .unwrap();
    let run = t
        .sql_i64(&format!(
            "SELECT max(id) FROM runs WHERE workflow_id = {flow}"
        ))
        .await;
    assert_eq!(
        ended["data"]["run"],
        json!({ "id": run, "workflowId": flow, "state": "done" })
    );
    assert_eq!(
        ended["data"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["contact", "run"]
    );
    for b in &bodies {
        assert_eq!(
            b.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["by", "createdAt", "data", "id", "type", "url"]
        );
    }
    let text = rx.all_text();
    assert!(!text.contains("SECRET-"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_record_sends_only_its_id() {
    let (t, rx) = all_told().await;
    t.hook_contact("Ada").await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a",
        "nodes": { "a": { "type": "add_note", "body": "x", "next": null } } }),
    )
    .await;
    t.queued().await;
    t.did("admin", "/contacts/1/tasks", "title=Ring").await;
    t.hook_sql(
        "INSERT INTO notes (contact_id, body, author, created_at) VALUES (1, 'x', 'system', 1);
         INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at)
         VALUES (1, 'email', 'out', 'ada@example.com', 'x', 'waiting', 1);",
    )
    .await;
    t.tag_at(1, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    t.did("admin", "/contacts/1/delete", "name=Ada").await;
    // `did` emptied the queue: make the events again for a contact, then delete before sending.
    t.hook_contact("Bo").await;
    t.did("admin", "/contacts/2/tags", "tag=x&action=add").await;
    t.hook_sql(
        "INSERT INTO tasks (contact_id, title, created_by, created_at) VALUES (2, 'x', 'system', 1);
         INSERT INTO notes (contact_id, body, author, created_at) VALUES (2, 'x', 'system', 1);
         INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, created_at)
         VALUES (2, 'email', 'out', 'bo@example.com', 'x', 'waiting', 1);",
    )
    .await;
    t.tag_at(2, "go", ADMIN, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    let (status, _) = t.admin_hook_post("/contacts/2/delete", "name=Bo").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.hook_send_all().await;
    let bodies: Vec<Value> = (0..rx.count()).map(|i| rx.body(i)).collect();
    let mut seen: Vec<&str> = bodies.iter().map(|b| b["type"].as_str().unwrap()).collect();
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen,
        [
            "contact.deleted",
            "contact.tagged",
            "message.waiting",
            "note.added",
            "task.created",
            "workflow.run_ended",
        ]
    );
    for b in &bodies {
        for (key, value) in b["data"].as_object().unwrap() {
            let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["id"], "{key} of {}", b["type"]);
        }
    }
}

// ---- Send again --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_again_sends_the_same_message_once_to_where_the_webhook_points_now() {
    let (t, dns, rx) = world().await;
    let (id, secret) = t.hook(HOOK, "contact.created=on").await;
    let at = format!("/settings/apps/{id}");
    let again = format!("{at}/again");
    rx.set(|s| s.status = 410);
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    assert_eq!(t.hook_log().await, ["gave_up 1 410"]);
    // Off: no button, and asking anyway says what to do and queues nothing.
    let admin = t.person("admin");
    assert!(!t.get(&at, Some(&admin)).await.2.contains("Send again"));
    let (status, page) = t.admin_hook_post(&again, "delivery=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Turn the webhook on, then send it again."));
    assert_eq!(t.hook_log().await, ["gave_up 1 410"]);
    t.admin_hook_post(&format!("{at}/on"), "").await;
    assert!(t.get(&at, Some(&admin)).await.2.contains("Send again"));
    // Admins only, from HighWest's own pages.
    for role in ["member", "viewer"] {
        let (status, _) = t.page_post(&again, role, "delivery=1").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    }
    let (status, _, _) = t
        .post_form(
            &again,
            &admin,
            Some("https://other.example"),
            Some("cross-site"),
            "delivery=1",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Another webhook cannot send it.
    let (other, _) = t.hook("https://good.example/other", "deal.moved=on").await;
    t.admin_hook_post(&format!("/settings/apps/{other}/again"), "delivery=1")
        .await;
    assert_eq!(t.hook_log().await, ["gave_up 1 410"]);

    dns.name("next.example", &[&[GOOD]]);
    t.admin_hook_post(
        &at,
        "url=https%3A%2F%2Fnext.example%2Fin&contact.created=on",
    )
    .await;
    rx.set(|s| s.status = 200);
    for _ in 0..2 {
        let (status, to) = t.admin_hook_post(&again, "delivery=1").await;
        assert_eq!((status, &to), (StatusCode::SEE_OTHER, &at));
    }
    assert_eq!(t.hook_log().await, ["waiting 0 -"]);
    t.hook_send_all().await;
    assert_eq!(rx.count(), 2, "asked twice, sent once");
    assert_eq!(rx.state.lock().unwrap().got[1].path, "/in");
    assert_eq!(rx.header(1, "webhook-id"), rx.header(0, "webhook-id"));
    assert_eq!(rx.body(1), rx.body(0), "the same type, time, who and ids");
    assert!(verifies(&secret, &rx, 1));
    assert_eq!(t.hook_log().await, ["delivered 1 200"]);
    // Made is made.
    t.admin_hook_post(&again, "delivery=1").await;
    assert_eq!(t.hook_log().await, ["delivered 1 200"]);
    assert!(!t.get(&at, Some(&admin)).await.2.contains("Send again"));

    t.admin_hook_post(&format!("{at}/delete"), "").await;
    let (status, _) = t.admin_hook_post(&again, "delivery=1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_again_keeps_every_rule_a_first_send_does() {
    let (t, dns, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    let again = format!("/settings/apps/{id}/again");
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    t.hook_sql("UPDATE webhook_deliveries SET state = 'not_sent'")
        .await;
    // Held after a restore until an admin resumes.
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "").unwrap();
    t.db.call(move |c| highwest::engine::pause_if_restored(c, &marker, highwest::now_ms()))
        .await
        .unwrap();
    t.admin_hook_post(&again, "delivery=1").await;
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(rx.count(), 1);
    t.admin_hook_post("/workflows/resume", "").await;
    // A name that has turned private gets nothing.
    dns.name("good.example", &[&["10.0.0.1"]]);
    assert_eq!(t.hook_pass(later()).await, 1);
    assert_eq!(rx.count(), 1);
    assert_eq!(t.hook_log().await, ["waiting 1 private"]);
    // Its last try fails: that it got through once before it was queued again does not count.
    t.hook_sql("UPDATE webhook_deliveries SET attempts = 8, due_at = 1, created_at = 1")
        .await;
    t.hook_sql("UPDATE webhooks SET succeeded_at = 2").await;
    t.hook_pass(later()).await;
    assert_eq!(t.hook_log().await, ["gave_up 9 private"]);
    assert_eq!(t.hook_state(id).await, "off failing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_to_an_earlier_try_leaves_what_was_sent_again_waiting() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    let at = format!("/settings/apps/{id}");
    rx.set(|s| s.status = 500);
    let go = rx.hold();
    t.hook_contact("Ada").await;
    let hung = tokio::spawn({
        let s = t.state.clone();
        async move { webhooks::pass(&s, later()).await.unwrap() }
    });
    rx.wait_for(1).await;
    t.admin_hook_post(&format!("{at}/off"), "").await;
    t.admin_hook_post(&format!("{at}/on"), "").await;
    t.admin_hook_post(&format!("{at}/again"), "delivery=1")
        .await;
    let due = t.hook_due().await;
    go.notify_one();
    hung.await.unwrap();
    assert_eq!(t.hook_log().await, ["waiting 0 -"]);
    assert_eq!(
        t.hook_due().await,
        due,
        "due now, not after the old try's wait"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_past_the_cap_is_not_sent_and_later_changes_queue_nothing_for_it() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    pile_up(&t, id, webhooks::MAX_WAITING + 1).await;
    assert_eq!(t.hook_pass(later()).await, 0);
    assert_eq!(t.hook_state(id).await, "off full");
    let count = "SELECT count(*) FROM webhook_deliveries WHERE state = 'not_sent'";
    assert_eq!(t.sql_i64(count).await, webhooks::MAX_WAITING + 1);
    t.hook_contact("Ada").await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM webhook_deliveries").await,
        webhooks::MAX_WAITING + 1
    );
    assert_eq!(rx.count(), 0);
    assert!(
        t.get("/today", Some(&t.person("admin")))
            .await
            .2
            .contains(STOPPED)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_again_clicked_twice_or_sent_again_later_sends_once() {
    let (t, _, rx) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    let at = format!("/settings/apps/{id}");
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    t.hook_sql("UPDATE webhook_deliveries SET state = 'gave_up'")
        .await;
    let again = format!("{at}/again");
    let form = super::once::filled(&t.page_of_admin(&at).await, &again, &[]);
    let (a, b) = tokio::join!(
        t.submit("admin", &again, &form),
        t.submit("admin", &again, &form)
    );
    assert_eq!((a.0, &a.1), (StatusCode::SEE_OTHER, &at), "{}", a.2);
    assert_eq!((b.0, &b.1), (StatusCode::SEE_OTHER, &at), "{}", b.2);
    t.hook_send_all().await;
    assert_eq!(rx.count(), 2);
    // The same form posted once more, after that try gave up too, is still the one asking.
    t.hook_sql("UPDATE webhook_deliveries SET state = 'gave_up'")
        .await;
    t.submit("admin", &again, &form).await;
    t.hook_send_all().await;
    assert_eq!(rx.count(), 2);
    // From a new page it is meant.
    let form = super::once::filled(&t.page_of_admin(&at).await, &again, &[]);
    t.submit("admin", &again, &form).await;
    t.hook_send_all().await;
    assert_eq!(rx.count(), 3);
}

// ---- Upgrading ---------------------------------------------------------------------------------

#[test]
fn upgrading_a_database_with_a_webhook_changes_no_row_and_queues_nothing() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    std::fs::write(&path, include_bytes!("../fixtures/h10-highwest.db")).unwrap();
    let mut c = db::open(&path).unwrap();
    let upgrade = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("webhook_changes"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..upgrade]).unwrap();
    c.execute_batch(
        "INSERT INTO webhooks (url, events, secret_sealed, created_by, created_at, updated_at)
         VALUES ('https://good.example/hook', '[\"*\"]', x'00', 'person:admin@example.com', 1, 1)",
    )
    .unwrap();
    let before = super::import_export::every_table_dump(&c);
    for table in ["contacts", "tasks", "notes", "opt_outs", "messages", "runs"] {
        assert!(!before[table].is_empty(), "{table}");
    }
    db::migrate(&mut c, &path, &db::MIGRATIONS[..=upgrade]).unwrap();
    assert_eq!(super::import_export::every_table_dump(&c), before);
    assert!(before["webhook_deliveries"].is_empty());
}

#[test]
fn filling_in_who_never_reads_the_whole_queue() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    // The statement the trigger runs, as the last migration to make it has it.
    let sql: &str = db::MIGRATIONS
        .iter()
        .rev()
        .find_map(|m| m.split_once("CREATE TRIGGER webhook_changed_by"))
        .unwrap()
        .1;
    let update = sql
        .split_once("BEGIN")
        .unwrap()
        .1
        .split_once(';')
        .unwrap()
        .0;
    let update = update.replace("new.actor", "'a'").replace("new.at", "1");
    let plan: Vec<String> = c
        .prepare(&format!("EXPLAIN QUERY PLAN {update}"))
        .unwrap()
        .query_map([], |r| r.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.concat().contains("webhook_deliveries_unsigned"),
        "{plan:?}"
    );
    // Of two unsigned rows, a save signs only the one nobody has tried to send.
    c.execute_batch(
        "INSERT INTO webhooks (url, events, secret_sealed, created_by, created_at, updated_at)
         VALUES ('https://good.example/hook', '[\"*\"]', x'00', 'x', 1, 1);
         INSERT INTO webhook_deliveries (webhook_id, msg_id, type, actor, attempts, created_at, due_at)
         VALUES (1, 'msg_old', 'contact.updated', '', 1, 1, 1), (1, 'msg_new', 'contact.updated', '', 0, 2, 2);
         INSERT INTO activity (actor, action, object, detail, at)
         VALUES ('person:a@example.com', 'edited contact', 'contact:1', '', 9);",
    )
    .unwrap();
    let signed: String = c
        .query_row(
            "SELECT group_concat(msg_id || ' ' || actor || ' ' || created_at, ', ') FROM webhook_deliveries",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(signed, "msg_old  1, msg_new person:a@example.com 9");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_offers_the_time_zone_while_none_is_chosen() {
    let (t, _, _) = world().await;
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    t.hook_contact("Ada").await;
    t.hook_send_all().await;
    let (_, _, page) = t
        .get(&format!("/settings/apps/{id}"), Some(&t.person("admin")))
        .await;
    assert!(
        page.contains("<a href=\"/settings\">Choose your time zone</a>"),
        "{page}"
    );
}

// ---- The third walk, half B -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_test_says_what_happened_and_a_failing_webhook_does_not_read_on() {
    let (t, _, rx) = world().await;
    let admin = t.person("admin");
    let page = async |path: &str| t.get(path, Some(&admin)).await.2;
    // With none yet, adding one is an ordinary button.
    let plain = "<a class=\"btn\" href=\"/settings/apps/new\">";
    assert!(page("/settings/apps").await.contains(plain));
    let (id, _) = t.hook(HOOK, "contact.created=on").await;
    let at = format!("/settings/apps/{id}");
    let list = page("/settings/apps").await;
    // And with one it stays beside the heading it belongs to.
    let section = &list[list.find(">Webhooks</h2>").unwrap()..];
    assert!(
        section[..section.find("</div>").unwrap()].contains(plain),
        "{list}"
    );
    assert!(!list.contains("last delivery failed"), "{list}");
    let one = page(&at).await;
    assert!(
        one.contains(">Webhook to good.example</h1>") && one.contains("Status: On"),
        "{one}"
    );
    webhooks::spawn(t.state.clone());
    let (status, to) = t.admin_hook_post(&format!("{at}/test"), "").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert!(to.starts_with(&format!("{at}?tested=")), "{to}");
    let said = page(&to).await;
    assert!(said.contains("Test sent. Answered 200."), "{said}");
    rx.set(|s| s.status = 500);
    let (_, to) = t.admin_hook_post(&format!("{at}/test"), "").await;
    assert!(page(&to).await.contains("Test sent. Answered 500."));
    for path in ["/settings/apps", at.as_str()] {
        let shown = page(path).await;
        assert!(
            shown.contains("On, last delivery failed"),
            "{path}: {shown}"
        );
    }
    // Turned off, a page left open sends nothing and does not show the last test as this one.
    t.admin_hook_post(&format!("{at}/off"), "").await;
    let (status, to) = t.admin_hook_post(&format!("{at}/test"), "").await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, at.as_str()));
}
