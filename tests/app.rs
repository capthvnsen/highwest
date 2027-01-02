use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use highwest::auth::{Clock, KeyTiming, Statements};
use highwest::{AppState, app, db};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use rusqlite::params;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const ISS: &str = "http://localhost:48480";
const AUD: &str = "install-1";
/// The test stand-in for the platform's `HW_SECRET`.
const TEST_SECRET: &str = "test-only-secret-not-a-platform-one";

fn tmpdir() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "highwest-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Waits for something another task is doing, however busy the machine is.
async fn eventually(what: &str, done: impl AsyncFn() -> bool) {
    let wait = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect(what);
}

fn new_key() -> SigningKey {
    loop {
        let mut b = [0u8; 32];
        getrandom::getrandom(&mut b).unwrap();
        if let Ok(k) = SigningKey::from_slice(&b) {
            return k;
        }
    }
}

fn now() -> i64 {
    highwest::now_ms() / 1000
}

fn jwks(keys: &[(String, SigningKey)]) -> String {
    let set: Vec<Value> = keys
        .iter()
        .map(|(kid, k)| {
            let p = k.verifying_key().to_sec1_point(false);
            json!({ "kty": "EC", "crv": "P-256", "kid": kid, "alg": "ES256", "x": B64.encode(p.x().unwrap()), "y": B64.encode(p.y().unwrap()) })
        })
        .collect();
    json!({ "keys": set }).to_string()
}

struct Ctl {
    keys: Vec<(String, SigningKey)>,
    delay: Duration,
    fail: bool,
    /// Requests are not answered while this is set.
    held: bool,
}

/// Serves a key set the way the edge does, on a free local address; tests can slow it, break it or change its keys.
#[derive(Clone)]
struct KeyServer {
    ctl: Arc<Mutex<Ctl>>,
    hits: Arc<AtomicUsize>,
    url: String,
}

impl KeyServer {
    async fn start(keys: Vec<(String, SigningKey)>) -> KeyServer {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = KeyServer {
            ctl: Arc::new(Mutex::new(Ctl {
                keys,
                delay: Duration::ZERO,
                fail: false,
                held: false,
            })),
            hits: Arc::default(),
            url: format!(
                "http://{}/.well-known/tent-identity",
                l.local_addr().unwrap()
            ),
        };
        let s = server.clone();
        let router = Router::new().route(
            "/.well-known/tent-identity",
            axum::routing::get(move || {
                let s = s.clone();
                async move {
                    s.hits.fetch_add(1, Ordering::SeqCst);
                    while s.ctl.lock().unwrap().held {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let (delay, fail, body) = {
                        let c = s.ctl.lock().unwrap();
                        (c.delay, c.fail, jwks(&c.keys))
                    };
                    tokio::time::sleep(delay).await;
                    if fail {
                        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                    } else {
                        (StatusCode::OK, body)
                    }
                }
            }),
        );
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        server
    }

    fn set(&self, f: impl FnOnce(&mut Ctl)) {
        f(&mut self.ctl.lock().unwrap());
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// Waits until the server has been asked `n` times.
    async fn asked(&self, n: usize) {
        eventually("the key set was not asked for", async || self.hits() >= n).await;
    }
}

struct T {
    app: Router,
    key: SigningKey,
    db: db::Db,
    path: PathBuf,
    keys: KeyServer,
    state: Arc<AppState>,
}

fn open_db(path: &Path) -> db::Db {
    let mut c = db::open(path).unwrap();
    db::migrate(&mut c, path, db::MIGRATIONS).unwrap();
    db::Db::start(c)
}

/// Provider addresses nothing listens on, so a test that forgets its fake can never reach a real provider.
fn closed_endpoints() -> highwest::email::Endpoints {
    let closed = "http://127.0.0.1:9".to_owned();
    highwest::email::Endpoints {
        mailgun_us: closed.clone(),
        mailgun_eu: closed.clone(),
        postmark: closed.clone(),
        twilio: closed.clone(),
        telnyx: closed,
    }
}

/// No test name is ever looked up for real: a webhook test brings its own resolver.
#[cfg(debug_assertions)]
fn offline_hooks() -> highwest::webhooks::Hooks {
    highwest::webhooks::Hooks::new(DNS.net(Duration::from_secs(30), false))
}

/// The names `offline_hooks` finds: none, until a test adds one no other test uses.
#[cfg(debug_assertions)]
static DNS: std::sync::LazyLock<webhooks::Dns> = std::sync::LazyLock::new(Default::default);

/// A release build, which only the benches use, has no stand-in for the network.
#[cfg(not(debug_assertions))]
fn offline_hooks() -> highwest::webhooks::Hooks {
    highwest::webhooks::Hooks::new(highwest::webhooks::Net {
        resolve: Arc::new(|_| Err(std::io::ErrorKind::NotFound.into())),
        ..Default::default()
    })
}

/// A model nothing can reach: a test that asks without its fake makes no outside connection.
fn offline_cx() -> highwest::cx::Agent {
    highwest::cx::Agent::new(Arc::new(highwest::openrouter::OpenRouter {
        net: highwest::webhooks::Net {
            resolve: Arc::new(|_| Err(std::io::ErrorKind::NotFound.into())),
            ..Default::default()
        },
    }))
}

async fn setup_full(path: PathBuf, key: SigningKey, timing: KeyTiming) -> T {
    setup_parts(
        path,
        key,
        timing,
        closed_endpoints(),
        Some(TEST_SECRET),
        false,
    )
    .await
}

async fn setup_parts(
    path: PathBuf,
    key: SigningKey,
    timing: KeyTiming,
    endpoints: highwest::email::Endpoints,
    secret: Option<&str>,
    log: bool,
) -> T {
    let keys = KeyServer::start(vec![("k1".into(), key.clone())]).await;
    let db = open_db(&path);
    // As the program does at start, for the links in booking emails.
    db.call(|c| db::set_setting(c, highwest::booking_mail::ORIGIN, ISS))
        .await
        .unwrap();
    let state = Arc::new(AppState {
        db: db.clone(),
        statements: Statements::with_timing(ISS.into(), AUD.into(), keys.url.clone(), timing),
        origin: ISS.into(),
        log,
        restore_marker: path.with_file_name(".restored-at"),
        wake: Arc::default(),
        seal: secret.and_then(highwest::email::SealKey::from_secret),
        endpoints,
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
        pending_texts: Default::default(),
        hooks: offline_hooks(),
        cx: offline_cx(),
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

async fn setup_at(path: PathBuf, key: SigningKey) -> T {
    setup_full(path, key, KeyTiming::default()).await
}

async fn setup() -> T {
    setup_at(tmpdir().join("highwest.db"), new_key()).await
}

async fn setup_timed(timing: KeyTiming) -> T {
    setup_full(tmpdir().join("highwest.db"), new_key(), timing).await
}

fn sign(key: &SigningKey, header: Value, claims: Value) -> String {
    let h = B64.encode(header.to_string());
    let b = B64.encode(claims.to_string());
    let sig: Signature = key.sign(format!("{h}.{b}").as_bytes());
    format!("{h}.{b}.{}", B64.encode(sig.to_bytes()))
}

fn person_claims(role: &str) -> Value {
    let t = now();
    json!({ "iss": ISS, "aud": AUD, "sub": format!("{role}@example.com"), "email": format!("{role}@example.com"), "name": "Ada Lane", "role": role, "kind": "person", "iat": t, "exp": t + 300, "jti": format!("p-{t}") })
}

fn head(typ: &str) -> Value {
    json!({ "alg": "ES256", "typ": typ, "kid": "k1" })
}

impl T {
    fn person(&self, role: &str) -> String {
        sign(&self.key, head("bw-person+jwt"), person_claims(role))
    }

    fn agent(&self, jti: &str, role: &str) -> String {
        let t = now();
        let claims = json!({ "iss": ISS, "aud": AUD, "email": "max@example.com", "name": "Max", "role": role, "kind": "agent", "act": { "id": "a1", "name": "Claude" }, "iat": t, "exp": t + 60, "jti": jti });
        sign(&self.key, head("bw-agent+jwt"), claims)
    }

    fn platform(&self, jti: &str, use_: &str) -> String {
        let t = now();
        let claims = json!({ "iss": ISS, "aud": AUD, "sub": "bluewest", "use": use_, "kind": "platform", "iat": t, "exp": t + 60, "jti": jti });
        sign(&self.key, head("bw-platform+jwt"), claims)
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        let body = to_bytes(body, 8 << 20).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    async fn get(
        &self,
        path: &str,
        token: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut r = Request::get(path);
        if let Some(t) = token {
            r = r.header("x-tent-identity", t);
        }
        self.send(r.body(Body::empty()).unwrap()).await
    }

    async fn post_form(
        &self,
        path: &str,
        token: &str,
        origin: Option<&str>,
        site: Option<&str>,
        form: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut r = Request::post(path)
            .header("x-tent-identity", token)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(o) = origin {
            r = r.header(header::ORIGIN, o);
        }
        if let Some(s) = site {
            r = r.header("sec-fetch-site", s);
        }
        self.send(r.body(Body::from(form.to_owned())).unwrap())
            .await
    }

    async fn add(&self, role: &str, form: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        let tok = self.person(role);
        self.post_form("/contacts", &tok, Some(ISS), Some("same-origin"), form)
            .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_statement_opens_contacts() {
    let t = setup().await;
    let (status, h, body) = t.get("/contacts", Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No contacts yet"));
    assert!(body.contains("Add contact"));
    assert!(
        h[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_needs_no_statement() {
    let t = setup().await;
    assert_eq!(t.get("/healthz", None).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_statements_are_signed_out() {
    let t = setup().await;
    let other = new_key();
    let ok = person_claims("admin");
    let with = |k: &str, v: Value| {
        let mut c = ok.clone();
        c[k] = v;
        c
    };
    let t0 = now();
    let cases: Vec<(&str, String)> = vec![
        ("forged", sign(&other, head("bw-person+jwt"), ok.clone())),
        (
            "expired",
            sign(&t.key, head("bw-person+jwt"), with("exp", json!(t0 - 1))),
        ),
        (
            "wrong aud",
            sign(
                &t.key,
                head("bw-person+jwt"),
                with("aud", json!("install-2")),
            ),
        ),
        (
            "aud as list",
            sign(&t.key, head("bw-person+jwt"), with("aud", json!([AUD]))),
        ),
        (
            "wrong iss",
            sign(
                &t.key,
                head("bw-person+jwt"),
                with("iss", json!("http://localhost:1")),
            ),
        ),
        (
            "wrong kid",
            sign(
                &t.key,
                json!({ "alg": "ES256", "typ": "bw-person+jwt", "kid": "k9" }),
                ok.clone(),
            ),
        ),
        (
            "alg HS256",
            sign(
                &t.key,
                json!({ "alg": "HS256", "typ": "bw-person+jwt", "kid": "k1" }),
                ok.clone(),
            ),
        ),
        ("wrong typ", sign(&t.key, head("bw-agent+jwt"), ok.clone())),
        (
            "wrong kind claim",
            sign(&t.key, head("bw-person+jwt"), with("kind", json!("agent"))),
        ),
        ("agent on a page", t.agent("a-page", "member")),
        ("platform on a page", t.platform("p-page", "wake-at")),
        (
            "issued in the future",
            sign(&t.key, head("bw-person+jwt"), with("iat", json!(t0 + 120))),
        ),
        (
            "lives too long",
            sign(&t.key, head("bw-person+jwt"), with("exp", json!(t0 + 3600))),
        ),
        (
            "unknown role",
            sign(&t.key, head("bw-person+jwt"), with("role", json!("owner"))),
        ),
        (
            "no email",
            sign(&t.key, head("bw-person+jwt"), with("email", json!(null))),
        ),
        ("garbage", "a.b.c".into()),
        ("two parts", "a.b".into()),
    ];
    for (name, tok) in cases {
        let (status, _, body) = t.get("/contacts", Some(&tok)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        assert!(body.contains("signed out"), "{name}");
    }
    let (status, _, _) = t.get("/contacts", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no statement");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_headers_are_ignored() {
    let t = setup().await;
    let req = Request::get("/contacts")
        .header("x-tent-email", "admin@example.com")
        .header("x-tent-name", "Ada")
        .header("x-tent-role", "admin")
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(req).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_statements_only_on_tools_and_only_once() {
    let t = setup().await;
    let post = |tok: String| {
        Request::post("/_bw/tools/list_contacts")
            .header("x-tent-identity", tok)
            .header("x-bw-contract", highwest::tools::CONTRACT)
            .body(Body::empty())
            .unwrap()
    };

    let tok = t.agent("agent-1", "member");
    let (status, _, body) = t.send(post(tok.clone())).await;
    assert_eq!(status, StatusCode::OK, "accepted");
    assert!(body.contains("\"contacts\""), "{body}");
    assert_eq!(
        t.send(post(tok)).await.0,
        StatusCode::UNAUTHORIZED,
        "replayed"
    );

    assert_eq!(
        t.send(post(t.person("member"))).await.0,
        StatusCode::UNAUTHORIZED,
        "person on tools"
    );
    assert_eq!(
        t.send(post(t.platform("p-1", "wake-at"))).await.0,
        StatusCode::UNAUTHORIZED,
        "platform on tools"
    );
    assert_eq!(
        t.send(post(t.agent("agent-2", "admin"))).await.0,
        StatusCode::UNAUTHORIZED,
        "agent above member"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_statements_match_their_use_and_only_once() {
    let t = setup().await;
    let tok = t.platform("plat-1", "wake-at");
    let (status, _, body) = t.get("/_bw/wake-at", Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({ "at": null })
    );
    assert_eq!(
        t.get("/_bw/wake-at", Some(&tok)).await.0,
        StatusCode::UNAUTHORIZED,
        "replayed"
    );
    assert_eq!(
        t.get("/_bw/wake-at", Some(&t.platform("plat-2", "other")))
            .await
            .0,
        StatusCode::UNAUTHORIZED,
        "wrong use"
    );
    assert_eq!(
        t.get("/_bw/wake-at", Some(&t.person("admin"))).await.0,
        StatusCode::UNAUTHORIZED,
        "person"
    );
    assert_eq!(
        t.get("/_bw/wake-at", Some(&t.agent("agent-9", "member")))
            .await
            .0,
        StatusCode::UNAUTHORIZED,
        "agent"
    );
    assert_eq!(
        t.get("/_bw/other", Some(&t.platform("plat-3", "wake-at")))
            .await
            .0,
        StatusCode::UNAUTHORIZED,
        "unknown /_bw/ path"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_is_refused_after_a_restart() {
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    let t = setup_at(path.clone(), key.clone()).await;
    let tok = t.platform("plat-restart", "wake-at");
    assert_eq!(t.get("/_bw/wake-at", Some(&tok)).await.0, StatusCode::OK);
    t.db.close().await;
    drop(t);
    let t = setup_at(path, key).await;
    assert_eq!(
        t.get("/_bw/wake-at", Some(&tok)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_site_posts_are_refused() {
    let t = setup().await;
    let tok = t.person("member");
    let form = "first_name=Ada";
    let cases = [
        ("no origin", None, None),
        ("sibling app", Some("https://other.tents.dev"), None),
        ("other port", Some("http://localhost:1"), None),
        ("same-site", Some(ISS), Some("same-site")),
        ("cross-site", Some(ISS), Some("cross-site")),
    ];
    for (name, origin, site) in cases {
        let (status, _, _) = t.post_form("/contacts", &tok, origin, site, form).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}");
    }
    let (_, _, body) = t.get("/contacts", Some(&tok)).await;
    assert!(body.contains("No contacts yet"), "nothing was saved");

    assert_eq!(
        t.post_form("/contacts", &tok, Some(ISS), None, form)
            .await
            .0,
        StatusCode::SEE_OTHER,
        "older browser, right origin"
    );
    let (status, _, _) = t
        .post_form(
            "/theme",
            &tok,
            Some("https://other.tents.dev"),
            None,
            "theme=dark&back=/contacts",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "every page POST");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_adds_a_contact() {
    let t = setup().await;
    let (status, h, _) = t.add("member", "first_name=Ada&last_name=Lovelace&email=ADA%40Example.com&phone=%2B44+20+7946+0000&company=Engines").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/contacts/1");
    let (_, _, body) = t.get("/contacts", Some(&t.person("viewer"))).await;
    assert!(body.contains("Ada Lovelace"));
    assert!(body.contains("Engines"));
    assert!(body.contains(">AL<"));
    assert!(body.contains("Just now"));

    let stored =
        t.db.call(move |c| {
            c.query_row(
                "SELECT email, phone, owner_email, source FROM contacts",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(
        stored,
        (
            "ada@example.com".into(),
            "+442079460000".into(),
            "member@example.com".into(),
            "manual".into()
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_contact_says_is_escaped() {
    let t = setup().await;
    t.add("admin", "first_name=%3Cscript%3Ealert(1)%3C%2Fscript%3E")
        .await;
    let (_, _, body) = t.get("/contacts", Some(&t.person("admin"))).await;
    assert!(!body.contains("<script>alert"));
    assert!(body.contains("&lt;script&gt;"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_viewer_cannot_add() {
    let t = setup().await;
    let tok = t.person("viewer");
    let (_, _, body) = t.get("/contacts", Some(&tok)).await;
    assert!(!body.contains("Add contact"));
    assert_eq!(
        t.get("/contacts/new", Some(&tok)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.add("viewer", "first_name=Vic").await.0,
        StatusCode::FORBIDDEN
    );
    let n: i64 =
        t.db.call(move |c| c.query_row("SELECT count(*) FROM contacts", [], |r| r.get(0)))
            .await
            .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_input_is_refused_with_one_sentence() {
    let t = setup().await;
    let cases = [
        (
            "",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Add a name, email or phone.",
        ),
        (
            "email=ada",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Check the email address.",
        ),
        (
            "phone=555+0100",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Check the phone number. Outside the US and Canada, start with + and the country code.",
        ),
    ];
    for (form, status, msg) in cases {
        let (s, _, body) = t.add("member", form).await;
        assert_eq!(s, status, "{form}");
        assert!(body.contains(msg), "{form}");
    }
    let long = format!("first_name={}", "a".repeat(201));
    assert_eq!(
        t.add("member", &long).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    t.add(
        "member",
        "first_name=Ada&email=ada%40example.com&phone=%2B15550100199",
    )
    .await;
    let (s, _, body) = t
        .add("member", "first_name=Bo&email=ADA%40example.com")
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(body.contains("Another contact has this email."));
    assert!(body.contains("href=\"/contacts/1\""), "{body}");
    assert!(body.contains("Open contact"), "{body}");
    assert!(
        body.contains("value=\"Bo\""),
        "the form keeps what was typed"
    );
    let (s, _, body) = t
        .add("member", "first_name=Bo&phone=%2B1+555+010+0199")
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(body.contains("Another contact has this phone number."));
    assert!(body.contains("href=\"/contacts/1\""), "{body}");
    assert!(body.contains("Open contact"), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contacts_survive_a_restart() {
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    let t = setup_at(path.clone(), key.clone()).await;
    t.add("admin", "first_name=Grace&last_name=Hopper").await;
    t.db.close().await;
    drop(t);
    let t = setup_at(path, key).await;
    let (_, _, body) = t.get("/contacts", Some(&t.person("admin"))).await;
    assert!(body.contains("Grace Hopper"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_pages_at_fifty() {
    let t = setup().await;
    t.db.call(move |c| {
        for i in 0..120 {
            c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES (?1, 'manual', ?2, ?2)", (format!("P{i:03}"), 1_000 + i))?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let tok = t.person("admin");
    let (_, _, page1) = t.get("/contacts", Some(&tok)).await;
    assert_eq!(page1.matches("class=\"who\"").count(), 50);
    assert!(page1.contains("P119") && page1.contains("P070") && !page1.contains("P069"));
    let next = page1
        .split("href=\"/contacts?from=")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let (_, _, page2) = t.get(&format!("/contacts?from={next}"), Some(&tok)).await;
    assert!(page2.contains("P069") && page2.contains("P020") && !page2.contains("P070"));
    let next = page2
        .split("href=\"/contacts?from=")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let (_, _, page3) = t.get(&format!("/contacts?from={next}"), Some(&tok)).await;
    assert_eq!(page3.matches("class=\"who\"").count(), 20);
    assert!(!page3.contains("Next page"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_choice_is_a_cookie_and_stays_on_this_site() {
    let t = setup().await;
    let tok = t.person("viewer");
    let (status, h, _) = t
        .post_form(
            "/theme",
            &tok,
            Some(ISS),
            Some("same-origin"),
            "theme=dark&back=/contacts",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        h[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .starts_with("hw_theme=dark;")
    );
    let (_, h, _) = t
        .post_form(
            "/theme",
            &tok,
            Some(ISS),
            None,
            "theme=light&back=//evil.example",
        )
        .await;
    assert_eq!(h[header::LOCATION], "/contacts");

    let req = |cookie: &str| {
        Request::get("/contacts")
            .header("x-tent-identity", &tok)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (_, _, body) = t.send(req("hw_theme=dark")).await;
    assert!(body.contains("data-theme=\"dark\"") && body.contains("hw.js"));
    let (_, _, body) = t.send(req("other=1")).await;
    assert!(
        !body.contains("data-theme=") && body.contains("hw.js"),
        "device follows the device through CSS"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_phone_menu_holds_every_destination_each_role_may_see() {
    let t = setup().await;
    let between = |page: &str, from: &str, to: &str| {
        let rest = &page[page.find(from).expect(from)..];
        rest[..rest.find(to).expect(to)].to_owned()
    };
    let hrefs = |part: &str| -> Vec<String> {
        part.split("href=\"")
            .skip(1)
            .map(|s| s[..s.find('"').unwrap()].to_owned())
            .collect()
    };
    for role in ["admin", "member", "viewer"] {
        let (status, _, page) = t.get("/contacts", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::OK);
        let desktop = between(&page, "<aside class=\"side\"", "</aside>");
        let phone = between(&page, "<details class=\"phone-menu\"", "</details>");
        let mut expected = vec![
            "/today",
            "/contacts",
            "/pipeline",
            "/calendar",
            "/workflows",
        ];
        if role == "admin" {
            expected.push("/settings");
        }
        for want in &expected {
            assert!(hrefs(&phone).iter().any(|h| h == want), "{role} {want}");
        }
        // Whatever the sidebar gains, the phone gets too.
        assert_eq!(hrefs(&phone), hrefs(&desktop), "{role}");
        assert_eq!(phone.contains("/settings"), role == "admin", "{role}");
        assert!(phone.contains("<summary class=\"btn btn-icon\" aria-label=\"Menu\">"));
        assert_eq!(phone.matches("aria-current=\"page\"").count(), 1);
        assert!(phone.contains("<a href=\"/contacts\" aria-current=\"page\">"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assets_cache_for_a_year_under_their_hash() {
    let t = setup().await;
    let tok = t.person("viewer");
    let css = highwest::assets::url("bw.css");
    let (status, h, body) = t.get(&css, Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        h[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert!(body.contains("--accent: #e39b2d"));
    let font = css.replace("bw.css", "fonts/funnel-sans.woff2");
    assert_eq!(
        t.get(&font, Some(&tok)).await.0,
        StatusCode::OK,
        "bw.css's relative font path resolves"
    );
    assert_eq!(
        t.get("/a/000000000000/bw.css", Some(&tok)).await.0,
        StatusCode::NOT_FOUND
    );
}

fn person_with(key: &SigningKey, kid: &str) -> String {
    sign(
        key,
        json!({ "alg": "ES256", "typ": "bw-person+jwt", "kid": kid }),
        person_claims("member"),
    )
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl T {
    async fn status(&self, tok: &str) -> StatusCode {
        self.get("/contacts", Some(tok)).await.0
    }

    /// Returns once a key fetch already running has ended: a key nobody has waits for it.
    /// On a stopped clock this starts none right after one.
    async fn fetch_ended(&self) {
        self.status(&person_with(&new_key(), "nobody")).await;
    }
}

/// Key timing a busy machine cannot trip: ages, gaps and the fetch limit pass only when the test
/// moves `clock`, and the HTTP client gives a slow fetch a real minute.
fn by_hand(clock: &Clock) -> KeyTiming {
    KeyTiming {
        clock: clock.clone(),
        limit: ms(60_000),
        call: ms(60_000),
        ..KeyTiming::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_requests_wait_for_the_first_key_fetch() {
    let t = setup().await;
    t.keys.set(|c| c.delay = ms(300));
    let tok = t.person("member");
    let mut waiting = Vec::new();
    for _ in 0..8 {
        let app = t.app.clone();
        let req = Request::get("/contacts")
            .header("x-tent-identity", &tok)
            .body(Body::empty())
            .unwrap();
        waiting.push(tokio::spawn(async move {
            app.oneshot(req).await.unwrap().status()
        }));
        tokio::time::sleep(ms(20)).await;
    }
    for w in waiting {
        assert_eq!(w.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(t.keys.hits(), 1, "one fetch serves every waiting request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_key_fetch_is_retried_within_seconds() {
    let clock = Clock::stopped();
    let t = setup_timed(by_hand(&clock)).await;
    let tok = t.person("member");
    t.keys.set(|c| c.fail = true);
    assert_eq!(
        t.status(&tok).await,
        StatusCode::UNAUTHORIZED,
        "no keys at all yet"
    );
    t.keys.set(|c| c.fail = false);
    clock.advance(ms(1_999));
    assert_eq!(
        t.status(&tok).await,
        StatusCode::UNAUTHORIZED,
        "within the backoff"
    );
    assert_eq!(t.keys.hits(), 1);
    clock.advance(ms(1));
    assert_eq!(
        t.status(&tok).await,
        StatusCode::OK,
        "the default retry is 2 s, not a minute"
    );
    assert_eq!(t.keys.hits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_key_is_picked_up_and_unknown_kids_cannot_force_a_storm() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        gap: ms(300),
        ..by_hand(&clock)
    })
    .await;
    assert_eq!(t.status(&t.person("member")).await, StatusCode::OK);
    let k2 = new_key();
    t.keys.set(|c| c.keys.push(("k2".into(), k2.clone())));
    clock.advance(ms(299));
    for i in 0..50 {
        let tok = person_with(&new_key(), &format!("forged-{i}"));
        assert_eq!(t.status(&tok).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        t.keys.hits(),
        1,
        "unknown kids within the gap fetch nothing"
    );
    clock.advance(ms(1));
    assert_eq!(
        t.status(&person_with(&k2, "k2")).await,
        StatusCode::OK,
        "one refetch finds the new key"
    );
    assert_eq!(t.keys.hits(), 2);
    for i in 0..50 {
        t.status(&person_with(&new_key(), &format!("again-{i}")))
            .await;
    }
    assert_eq!(t.keys.hits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_good_keys_serve_while_the_key_set_is_down_then_a_removed_key_is_refused() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        fresh: ms(200),
        gap: ms(50),
        ..by_hand(&clock)
    })
    .await;
    let tok = t.person("member");
    assert_eq!(t.status(&tok).await, StatusCode::OK);
    t.keys.set(|c| c.fail = true);
    clock.advance(ms(250));
    assert_eq!(
        t.status(&tok).await,
        StatusCode::OK,
        "stale keys while the set cannot be read"
    );
    t.fetch_ended().await;
    assert_eq!(t.keys.hits(), 2, "and it did try");
    let k2 = new_key();
    t.keys.set(|c| {
        c.fail = false;
        c.keys = vec![("k2".into(), k2.clone())];
    });
    clock.advance(ms(250));
    // A stale key answers at once and starts the refresh; once that lands, k1 is gone.
    assert_eq!(t.status(&tok).await, StatusCode::OK);
    t.fetch_ended().await;
    assert_eq!(
        t.status(&tok).await,
        StatusCode::UNAUTHORIZED,
        "k1 was removed"
    );
    assert_eq!(t.status(&person_with(&k2, "k2")).await, StatusCode::OK);
    assert_eq!(t.keys.hits(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_keys_stop_after_the_cap_and_failed_fetches_back_off() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        fresh: ms(50),
        gap: ms(50),
        max_backoff: ms(400),
        max_stale: ms(500),
        ..by_hand(&clock)
    })
    .await;
    let tok = t.person("member");
    assert_eq!(t.status(&tok).await, StatusCode::OK);
    t.keys.set(|c| c.fail = true);
    // A request every 10 ms from 0 to 1,290 ms.
    for at in (0..1_300).step_by(10) {
        let want = if at < 500 {
            StatusCode::OK
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(t.status(&tok).await, want, "at {at} ms");
        t.fetch_ended().await;
        clock.advance(ms(10));
    }
    // The first read, then tries at 50, 100, 200, 400, 800 and 1,200 ms: a fixed 50 ms gap
    // would make 26.
    assert_eq!(t.keys.hits(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invisible_direction_and_width_characters_are_dropped() {
    let t = setup().await;
    // U+202E right-to-left override and U+200B zero-width space inside a name.
    t.add(
        "member",
        "first_name=Ad%E2%80%AEa%E2%80%8B&company=Ac%E2%81%A6me%EF%BB%BF",
    )
    .await;
    let (first, company): (String, String) =
        t.db.call(move |c| {
            c.query_row("SELECT first_name, company FROM contacts", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
        })
        .await
        .unwrap();
    assert_eq!((first.as_str(), company.as_str()), ("Ada", "Acme"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_theme_redirect_never_leaves_the_site() {
    let t = setup().await;
    let tok = t.person("viewer");
    for back in [
        "/%09/evil.example",
        "/%0A/evil.example",
        "/%20/evil.example",
        "/\\evil.example",
    ] {
        let (_, h, _) = t
            .post_form(
                "/theme",
                &tok,
                Some(ISS),
                None,
                &format!("theme=dark&back={back}"),
            )
            .await;
        assert_eq!(h[header::LOCATION], "/contacts", "{back}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_requests_get_a_plain_sentence() {
    let t = setup().await;
    let tok = t.person("member");
    let big = format!("first_name={}", "a".repeat(70_000));
    let cases = [
        ("/contacts", "application/x-www-form-urlencoded", big),
        (
            "/theme",
            "application/x-www-form-urlencoded",
            "theme=dark".to_owned(),
        ),
        ("/contacts", "application/json", "{}".to_owned()),
    ];
    for (path, ctype, body) in cases {
        let req = Request::post(path)
            .header("x-tent-identity", &tok)
            .header(header::ORIGIN, ISS)
            .header(header::CONTENT_TYPE, ctype)
            .body(Body::from(body))
            .unwrap();
        let (status, h, text) = t.send(req).await;
        assert!(status.is_client_error(), "{path} {ctype}");
        assert!(
            h[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html"),
            "{path} {ctype}: {text}"
        );
        assert!(
            !text.contains("Failed to") && !text.contains("deserialize"),
            "{text}"
        );
    }
}

#[test]
fn the_origin_is_written_the_way_browsers_send_it() {
    use highwest::origin_of;
    let ok = [
        ("https://crm.example.com:443/", "https://crm.example.com"),
        ("http://localhost:80", "http://localhost"),
        ("HTTPS://CRM.Example.com", "https://crm.example.com"),
        ("http://localhost:48480", "http://localhost:48480"),
        (
            "https://crm.example.com:8443",
            "https://crm.example.com:8443",
        ),
    ];
    for (url, origin) in ok {
        assert_eq!(origin_of(url).as_deref(), Some(origin), "{url}");
    }
    // Anything else would refuse every POST without saying why, so HighWest refuses to start.
    for bad in [
        "https://user@crm.example.com:443",
        "https://crm.example.com:443:443",
        "https://crm.example.com/crm",
        "https://crm.example.com?x",
        "ftp://crm.example.com",
        "crm.example.com",
        "https://",
        "https://crm.example.com:0",
        "https://crm.example.com:99999",
    ] {
        assert_eq!(origin_of(bad), None, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_a_a_cancelled_request_does_not_throw_the_key_fetch_away() {
    let t = setup_timed(by_hand(&Clock::stopped())).await;
    t.keys.set(|c| c.held = true);
    let tok = t.person("member");
    // Cancelled once its fetch has reached the server.
    tokio::select! {
        biased;
        _ = t.keys.asked(1) => {}
        s = t.status(&tok) => panic!("answered {s} without keys"),
    }
    t.keys.set(|c| c.held = false);
    assert_eq!(
        t.status(&tok).await,
        StatusCode::OK,
        "the next request gets the same fetch"
    );
    assert_eq!(t.keys.hits(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_a_a_client_hanging_up_does_not_sign_out_the_next() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let t = setup_timed(by_hand(&Clock::stopped())).await;
    t.keys.set(|c| c.held = true);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = t.app.clone();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let req = format!(
        "GET /contacts HTTP/1.1\r\nHost: x\r\nx-tent-identity: {}\r\nConnection: close\r\n\r\n",
        t.person("member")
    );
    {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        t.keys.asked(1).await;
    }
    // Gives the server a moment to see the hang-up; a slower one only tests less.
    tokio::time::sleep(ms(50)).await;
    t.keys.set(|c| c.held = false);
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 16];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf[..12], b"HTTP/1.1 200");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_b_a_hanging_key_fetch_is_cut_off_by_the_limit() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        limit: ms(300),
        ..by_hand(&clock)
    })
    .await;
    t.keys.set(|c| c.held = true);
    let req = Request::get("/contacts")
        .header("x-tent-identity", t.person("member"))
        .body(Body::empty())
        .unwrap();
    let app = t.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(req).await.unwrap().status() });
    t.keys.asked(1).await;
    clock.advance(ms(299));
    // Longer than the limit in real time: only the stopped clock counts.
    tokio::time::sleep(ms(400)).await;
    assert!(!waiting.is_finished(), "cut off before the limit");
    clock.advance(ms(1));
    // The server never answers and the HTTP client would wait a real minute: only the limit
    // ends it. The 30 s here only stops a broken build hanging.
    let answered = tokio::time::timeout(ms(30_000), waiting).await;
    assert_eq!(
        answered.expect("the fetch held everyone").unwrap(),
        StatusCode::UNAUTHORIZED
    );
    t.keys.set(|c| c.held = false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_c_slow_failing_fetches_never_run_back_to_back() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        gap: ms(300),
        max_backoff: ms(300),
        ..by_hand(&clock)
    })
    .await;
    t.keys.set(|c| {
        c.held = true;
        c.fail = true;
    });
    let tok = t.person("member");
    let send = || {
        let app = t.app.clone();
        let req = Request::get("/contacts")
            .header("x-tent-identity", &tok)
            .body(Body::empty())
            .unwrap();
        tokio::spawn(async move { app.oneshot(req).await.unwrap().status() })
    };
    let first = send();
    t.keys.asked(1).await;
    // The fetch is slow: far more than the gap passes while it runs.
    clock.advance(ms(10_000));
    let during = send();
    t.keys.set(|c| c.held = false);
    for r in [first, during] {
        assert_eq!(r.await.unwrap(), StatusCode::UNAUTHORIZED);
    }
    // The next may start only 300 ms after that one ended. With no keys at all, a request that
    // starts a fetch waits for it, so its count is in by the time it answers.
    clock.advance(ms(299));
    assert_eq!(t.status(&tok).await, StatusCode::UNAUTHORIZED);
    assert_eq!(t.keys.hits(), 1);
    clock.advance(ms(1));
    assert_eq!(t.status(&tok).await, StatusCode::UNAUTHORIZED);
    assert_eq!(t.keys.hits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_d_a_known_key_never_waits_for_a_refresh() {
    let clock = Clock::stopped();
    let t = setup_timed(KeyTiming {
        fresh: ms(100),
        gap: ms(100),
        ..by_hand(&clock)
    })
    .await;
    let tok = t.person("member");
    assert_eq!(t.status(&tok).await, StatusCode::OK);
    t.keys.set(|c| c.held = true);
    for _ in 0..3 {
        clock.advance(ms(150));
        // The refresh is held for good, so a request that waited for it would not answer.
        let answered = tokio::time::timeout(ms(30_000), t.status(&tok)).await;
        assert_eq!(answered.expect("waited for the refresh"), StatusCode::OK);
    }
    t.keys.asked(2).await;
    assert_eq!(t.keys.hits(), 2, "one refresh, in the background");
    t.keys.set(|c| c.held = false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_invisible_format_character_is_dropped_but_joiners_stay() {
    let t = setup().await;
    // Soft hyphen, Arabic letter mark, Mongolian vowel separator, word joiner, U+206A,
    // an interlinear annotation mark and a tag character; then ZWJ and ZWNJ, which names need.
    let first = "A\u{00AD}\u{061C}d\u{180E}\u{2060}a\u{206A}\u{FFF9}\u{E0041}";
    let last = "\u{0645}\u{200C}\u{0645}\u{200D}";
    let form = format!(
        "first_name={}&last_name={}",
        first
            .bytes()
            .map(|b| format!("%{b:02X}"))
            .collect::<String>(),
        last.bytes()
            .map(|b| format!("%{b:02X}"))
            .collect::<String>()
    );
    t.add("member", &form).await;
    let (f, l): (String, String) =
        t.db.call(move |c| {
            c.query_row("SELECT first_name, last_name FROM contacts", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
        })
        .await
        .unwrap();
    assert_eq!(f, "Ada");
    assert_eq!(l, last);
}

#[test]
fn the_database_never_makes_a_shared_memory_file() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    let lock: String = c
        .query_row("PRAGMA locking_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!((mode.as_str(), lock.as_str()), ("wal", "exclusive"));
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('A', 'manual', 1, 1)", []).unwrap();
    assert!(dir.join("highwest.db-wal").exists());
    assert!(!dir.join("highwest.db-shm").exists());
    drop(c);
    // Reopening a database already in WAL mode must not make one either.
    let c = db::open(&path).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM contacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    assert!(!dir.join("highwest.db-shm").exists());
}

#[test]
fn migrations_run_once_each_in_one_transaction() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let v = |c: &rusqlite::Connection| {
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let m1 = "CREATE TABLE a (x INTEGER) STRICT;";
    let m2 = "CREATE TABLE b (x INTEGER) STRICT; INSERT INTO a VALUES (1);";
    let broken = "CREATE TABLE c (x INTEGER) STRICT; INSERT INTO nowhere VALUES (1);";

    db::migrate(&mut c, &path, &[m1]).unwrap();
    db::migrate(&mut c, &path, &[m1]).unwrap();
    assert_eq!(v(&c), 1);

    // A failed migration leaves nothing behind and the version where it was.
    assert!(db::migrate(&mut c, &path, &[m1, broken]).is_err());
    assert_eq!(v(&c), 1);
    let c_exists: i64 = c
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'c'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c_exists, 0);

    // An upgrade keeps a copy first; the next good start removes it.
    let copy = dir.join("highwest.db.pre-2");
    db::migrate(&mut c, &path, &[m1, m2]).unwrap();
    assert_eq!(v(&c), 2);
    assert!(copy.exists());
    let old = rusqlite::Connection::open(&copy).unwrap();
    assert_eq!(v(&old), 1);
    drop(old);
    db::migrate(&mut c, &path, &[m1, m2]).unwrap();
    assert!(!copy.exists());

    // A database newer than this binary is left alone.
    db::migrate(&mut c, &path, &[m1]).unwrap();
    assert_eq!(v(&c), 2);
}

#[test]
fn an_upgrade_cut_short_goes_on_and_keeps_its_first_copy() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let copy = dir.join("highwest.db.pre-4");
    let part = dir.join("highwest.db.part");
    let m1 = "CREATE TABLE a (x INTEGER) STRICT;";
    let m2 = "CREATE TABLE b (x INTEGER) STRICT;";
    let m3 = "CREATE TABLE c (x INTEGER) STRICT;";
    let m4 = "CREATE TABLE d (x INTEGER) STRICT;";
    let broken = "INSERT INTO nowhere VALUES (1);";
    let version = |p: &std::path::Path| {
        rusqlite::Connection::open(p)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let rows = |p: &std::path::Path| {
        rusqlite::Connection::open(p)
            .unwrap()
            .query_row(
                "SELECT count(*) || (SELECT integrity_check FROM pragma_integrity_check) FROM a",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    };
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &[m1]).unwrap();
    // Killed while copying: the half copy never has the copy's name, and is written over. What is
    // still only in the write-ahead log is in the new one.
    std::fs::write(&part, "half").unwrap();
    // Half a copy under that name is what an older release could leave.
    std::fs::write(&copy, [0; 4096]).unwrap();
    c.execute_batch("INSERT INTO a VALUES (1), (2);").unwrap();
    // Stopped after step 2 of 4.
    assert!(db::migrate(&mut c, &path, &[m1, m2, broken, m4]).is_err());
    assert_eq!(version(&copy), 1);
    assert_eq!(rows(&copy), "2ok");
    assert!(!part.exists());

    // The next start goes on, and keeps the copy from before the first step.
    c.execute_batch("INSERT INTO a VALUES (3);").unwrap();
    db::migrate(&mut c, &path, &[m1, m2, m3, m4]).unwrap();
    assert_eq!(version(&copy), 1);
    assert_eq!(rows(&copy), "2ok");
    // Copying gave up none of the locks: nobody else can use the database meanwhile.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = format!(":{} ", std::fs::metadata(&path).unwrap().ino());
        let locks = std::fs::read_to_string("/proc/locks").unwrap();
        assert!(locks.contains(&inode), "{locks}");
    }

    // The next good start removes both.
    std::fs::write(&part, "half").unwrap();
    db::migrate(&mut c, &path, &[m1, m2, m3, m4]).unwrap();
    assert!(!copy.exists() && !part.exists());
    drop(c);
    assert_eq!(rows(&path), "3ok");
}

async fn insert_activity_rows(t: &T, start: i64, count: i64) {
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in start..start + count {
            let contact = i % 10_000 + 1;
            tx.execute(
                "INSERT INTO activity (at, actor, action, object, detail) VALUES (?1, 'person:member@example.com', 'edited contact', ?2, 'company')",
                (1_700_000_000_000i64 + i, format!("contact:{contact}")),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
}

async fn insert_bench_deals(t: &T, upto: i64) {
    let existing: i64 =
        t.db.call(move |c| c.query_row("SELECT count(*) FROM deals", [], |r| r.get(0)))
            .await
            .unwrap();
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in existing..upto {
            tx.execute(
                "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'USD', ?4, ?5, 1_700_000_000_000, 1_700_000_000_000)",
                (
                    i % 10_000 + 1,
                    format!("Deal number {i}"),
                    10_000 + i,
                    i % 6 + 1,
                    (i + 1) as f64 * 1024.0,
                ),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
}

async fn measure_page_encoding(
    t: &T,
    path: &str,
    tok: &str,
    gzip_encoding: bool,
) -> (u128, u128, usize) {
    let mut times = Vec::new();
    for _ in 0..500 {
        let req = Request::get(path).header("x-tent-identity", tok);
        let req = if gzip_encoding {
            req.header(header::ACCEPT_ENCODING, "gzip")
        } else {
            req
        };
        let req = req.body(Body::empty()).unwrap();
        let start = std::time::Instant::now();
        let res = t.app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        times.push((start.elapsed(), body.len()));
    }
    times.sort();
    let us = |q: f64| {
        times[((times.len() as f64 - 1.0) * q) as usize]
            .0
            .as_micros()
    };
    (us(0.5), us(0.99), times[0].1)
}

async fn measure_page(t: &T, path: &str, tok: &str) -> (u128, u128, usize) {
    measure_page_encoding(t, path, tok, true).await
}

/// Contacts page speed at 10,000 contacts, release build: `cargo test --release -- --ignored --nocapture bench`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_contacts_page() {
    let t = setup().await;
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in 0..10_000 {
            tx.execute(
                "INSERT INTO contacts (first_name, last_name, email, company, source, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 'manual', ?5, ?5)",
                (format!("First{i}"), format!("Last{i}"), format!("person{i}@example.com"), format!("Company {i}"), 1_700_000_000_000i64 + i),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let tok = t.person("member");
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in 0..1_000 {
            tx.execute(
                "INSERT INTO tasks (contact_id, title, due_date, created_by, created_at)
                 VALUES (?1, ?2, '2023-11-15', 'person:member@example.com', 1_700_000_000_000)",
                (i % 10_000 + 1, format!("Bench task {i}")),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let (p50, p99, gzip) = measure_page(&t, "/today", &tok).await;
    println!(
        "BENCH Today, 1000 open tasks, 50 rows: p50 {} us, p99 {} us, gzip {} bytes",
        p50, p99, gzip
    );
    let (_, _, plain) = t.get("/today", Some(&tok)).await;
    println!("BENCH Today html {} bytes uncompressed", plain.len());
    assert!(p50 < 2_000, "1000-task Today p50 {p50} us");
    t.db.call(move |c| {
        c.execute(
            "INSERT INTO stages (name, position, kind) VALUES ('Checking', 5120.0, 'open'), ('Waiting', 6144.0, 'open')",
            [],
        )
    })
    .await
    .unwrap();
    for round in [1_000i64, 2_000, 5_000] {
        insert_bench_deals(&t, round).await;
        let total: i64 =
            t.db.call(move |c| c.query_row("SELECT count(*) FROM deals", [], |r| r.get(0)))
                .await
                .unwrap();
        let (p50, p99, gzip) = measure_page(&t, "/pipeline", &tok).await;
        println!(
            "BENCH pipeline board, {total} deals across 6 stages: p50 {} us, p99 {} us, gzip {} bytes",
            p50, p99, gzip
        );
        let (_, _, plain) = t.get("/pipeline", Some(&tok)).await;
        println!(
            "BENCH pipeline board html {} bytes uncompressed",
            plain.len()
        );
        let (p50, p99, size) = measure_page_encoding(&t, "/pipeline", &tok, false).await;
        println!(
            "BENCH pipeline board without gzip encoding: p50 {} us, p99 {} us, html {} bytes",
            p50, p99, size
        );
        if total == 2_000 {
            // The scale and budget: server time p50 under 2 ms at 2,000 deals,
            // and a bounded page no matter how many deals the business accrues.
            assert!(p50 < 2_000, "design-scale board p50 {p50} us without gzip");
            assert!(size < 150_000, "design-scale board html {size} bytes");
            let (gz50, _, _) = measure_page(&t, "/pipeline", &tok).await;
            assert!(gz50 < 2_000, "design-scale board p50 {gz50} us with gzip");
        }
        if total == 5_000 {
            // Beyond that scale the aggregate scan costs something, but nothing like
            // the pre-cap linear blowup (6,236 us here before pagination).
            assert!(p50 < 3_000, "5k-deal board p50 {p50} us without gzip");
        }
    }

    let mut times = Vec::new();
    for _ in 0..2_000 {
        let req = Request::get("/contacts")
            .header("x-tent-identity", &tok)
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let start = std::time::Instant::now();
        let res = t.app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        times.push((start.elapsed(), body.len()));
    }
    times.sort();
    let us = |q: f64| {
        times[((times.len() as f64 - 1.0) * q) as usize]
            .0
            .as_micros()
    };
    println!(
        "BENCH contacts page, 10000 contacts, 50 rows: p50 {} us, p99 {} us, gzip {} bytes",
        us(0.5),
        us(0.99),
        times[0].1
    );
    let (_, _, plain) = t.get("/contacts", Some(&tok)).await;
    println!(
        "BENCH contacts list html {} bytes uncompressed",
        plain.len()
    );

    let id: i64 =
        t.db.call(move |c| {
            c.query_row(
                "SELECT id FROM contacts ORDER BY updated_at DESC, id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    insert_activity_rows(&t, 0, 100_000).await;
    let page = format!("/contacts/{id}");
    let (p50, p99, gzip) = measure_page(&t, &page, &tok).await;
    println!(
        "BENCH contact page, 100000 activity rows: p50 {} us, p99 {} us, gzip {} bytes",
        p50, p99, gzip
    );
    assert!(p50 < 2_000, "100k activity rows p50 {p50} us");
    insert_activity_rows(&t, 100_000, 300_000).await;
    let (p50, p99, gzip) = measure_page(&t, &page, &tok).await;
    println!(
        "BENCH contact page, 400000 activity rows: p50 {} us, p99 {} us, gzip {} bytes",
        p50, p99, gzip
    );
    assert!(p50 < 2_000, "400k activity rows p50 {p50} us");

    t.db.call(move |c| {
        c.execute("INSERT INTO contact_tags (contact_id, tag) VALUES (?1, 'vip')", [id])?;
        c.execute("INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, 'A note', 'person:member@example.com', 1)", [id])?;
        Ok(())
    })
    .await
    .unwrap();
    let mut times = Vec::new();
    for _ in 0..2_000 {
        let req = Request::get(format!("/contacts/{id}"))
            .header("x-tent-identity", &tok)
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let start = std::time::Instant::now();
        let res = t.app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        times.push((start.elapsed(), body.len()));
    }
    times.sort();
    let us = |q: f64| {
        times[((times.len() as f64 - 1.0) * q) as usize]
            .0
            .as_micros()
    };
    println!(
        "BENCH contact page, 10000 contacts: p50 {} us, p99 {} us, gzip {} bytes",
        us(0.5),
        us(0.99),
        times[0].1
    );
    let (_, _, plain) = t.get(&format!("/contacts/{id}"), Some(&tok)).await;
    println!("BENCH contact page html {} bytes uncompressed", plain.len());
    let _ = std::fs::remove_file(&t.path);
}

async fn first_contact_id(t: &T) -> i64 {
    t.db.call(move |c| c.query_row("SELECT id FROM contacts LIMIT 1", [], |r| r.get(0)))
        .await
        .unwrap()
}

impl T {
    async fn post_json(
        &self,
        path: &str,
        token: &str,
        body: String,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let req = Request::post(path)
            .header("x-tent-identity", token)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-bw-contract", highwest::tools::CONTRACT)
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    /// What Today shows for a waiting message, which Send must carry back.
    async fn seen(&self, id: i64) -> String {
        // Read the page first, as a person does: their own visit is what puts their name on it.
        self.get("/today", Some(&self.person("member"))).await;
        self.db
            .call(move |c| Ok(highwest::send::waiting(c, id)?.map(|w| w.seen())))
            .await
            .unwrap()
            .unwrap_or_default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contact_page_notes_tags_and_activity() {
    let t = setup().await;
    t.add(
        "admin",
        "first_name=Ada&last_name=Lovelace&email=ada%40example.com&phone=%2B15550100199&company=Engines",
    )
    .await;
    let id = first_contact_id(&t).await;
    let tok = t.person("admin");
    let page = format!("/contacts/{id}");
    let (status, _, body) = t.get(&page, Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Ada Lovelace"));
    assert!(body.contains("ada@example.com"));
    // Not a number typed_phone takes, so not reshaped: the edit box must save it back.
    assert!(body.contains("+15550100199"));
    assert!(body.contains("Engines"));
    assert!(body.contains("Add a note"));
    // Texts aren't connected and nothing was recorded, so there is no consent card.
    assert!(!body.contains("Change consent"));

    let note = "First line%0A%3Cscript%3Ealert(1)%3C%2Fscript%3E";
    let (status, h, _) = t
        .post_form(
            &format!("/contacts/{id}/notes"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("body={note}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], page);

    let (status, h, _) = t
        .post_form(
            &format!("/contacts/{id}/tags"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            "tag=VIP&action=add",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], format!("/contacts/{id}"));

    let (_, _, body) = t.get(&format!("/contacts/{id}"), Some(&tok)).await;
    assert!(body.contains("First line"));
    assert!(!body.contains("<script>alert"));
    assert!(body.contains("&lt;script&gt;"));
    assert!(body.contains("vip"));

    let (notes, tags, activity): (i64, i64, i64) =
        t.db.call(move |c| {
            Ok((
                c.query_row("SELECT count(*) FROM notes", [], |r| r.get(0))?,
                c.query_row("SELECT count(*) FROM contact_tags", [], |r| r.get(0))?,
                c.query_row("SELECT count(*) FROM activity", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!((notes, tags), (1, 1));
    assert!(
        activity >= 3,
        "create, note and tag are in the activity log"
    );

    let (status, h, _) = t
        .post_form(
            &format!("/contacts/{id}/tags"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            "tag=vip&action=remove",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], format!("/contacts/{id}"));
    let n: i64 =
        t.db.call(move |c| c.query_row("SELECT count(*) FROM contact_tags", [], |r| r.get(0)))
            .await
            .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_refuses_duplicates_and_a_phone_change_clears_consent() {
    let t = setup().await;
    t.add(
        "admin",
        "first_name=Ada&email=ada%40example.com&phone=%2B15550100199",
    )
    .await;
    let id = first_contact_id(&t).await;
    t.add(
        "admin",
        "first_name=Bo&email=bo%40example.com&phone=%2B15550100200",
    )
    .await;
    let tok = t.person("admin");

    let (status, _, body) = t
        .post_form(
            &format!("/contacts/{id}/consent"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            "consent=yes&note=Ada+asked+for+texts",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let consent: (String, Option<String>) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT text_consent, text_consent_note FROM contacts WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(consent.0, "yes");
    assert_eq!(consent.1.as_deref(), Some("Ada asked for texts"));

    let edit = format!("/contacts/{id}/edit");
    let form = "first_name=Ada&email=ada%40example.com&phone=%2B15550100999&company=Engines&owner_email=admin%40example.com";
    let (status, h, _) = t
        .post_form(&edit, &tok, Some(ISS), Some("same-origin"), form)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], format!("/contacts/{id}"));
    let consent: (String, Option<String>) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT text_consent, text_consent_note FROM contacts WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        consent,
        ("none".into(), None),
        "the phone change clears consent"
    );

    let dup_email = "first_name=Ada&email=BO%40example.com&phone=%2B15550100999";
    let (status, _, body) = t
        .post_form(&edit, &tok, Some(ISS), Some("same-origin"), dup_email)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("Another contact has this email."));
    let dup_phone = "first_name=Ada&email=ada%40example.com&phone=%2B1+555+010+0200";
    let (status, _, body) = t
        .post_form(&edit, &tok, Some(ISS), Some("same-origin"), dup_phone)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("Another contact has this phone number."));

    let (status, _, body) = t
        .post_form(
            &format!("/contacts/{id}/consent"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            "consent=yes&note=",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Say how they agreed."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_and_agent_patch_keep_an_owner_who_is_not_in_staff() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&email=ada%40example.com")
        .await;
    let id = first_contact_id(&t).await;
    t.db.call(move |c| {
        c.execute(
            "UPDATE contacts SET owner_email='old-owner@example.com' WHERE id=?1",
            [id],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let tok = t.person("admin");
    let edit = format!("/contacts/{id}/edit");
    let (status, _, form) = t.get(&edit, Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        form.contains("old-owner@example.com"),
        "the current owner is an option even before they visit"
    );
    let (status, _, body) = t
        .post_form(
            &edit,
            &tok,
            Some(ISS),
            Some("same-origin"),
            "first_name=Ada&last_name=&email=ada%40example.com&phone=&company=&owner_email=old-owner%40example.com",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let body = json!({ "contactId": id, "patch": { "firstName": "Agent" } }).to_string();
    let (status, _, out) = t
        .post_json(
            "/_bw/tools/update_contact",
            &t.agent("agent-owner-kept", "member"),
            body,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let (owner, first): (String, String) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT owner_email, first_name FROM contacts WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(owner, "old-owner@example.com");
    assert_eq!(first, "Agent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_phone_search_and_filters_find_contacts() {
    let t = setup().await;
    t.db.call(move |c| {
        let tx = c.transaction()?;
        tx.execute("INSERT INTO contacts (first_name, last_name, email, phone, company, owner_email, source, created_at, updated_at) VALUES ('Ada','Lovelace','ada@example.com','+15550100199','Engines','member@example.com','manual',1,1000)", [])?;
        let id = tx.last_insert_rowid();
        tx.execute("INSERT INTO contact_tags (contact_id, tag) VALUES (?1, 'vip')", [id])?;
        tx.execute("INSERT INTO contacts (first_name, last_name, email, phone, company, owner_email, source, created_at, updated_at) VALUES ('Grace','Hopper','grace@example.com','+442079460000','Compilers','admin@example.com','manual',1,999)", [])?;
        tx.commit()
    })
    .await
    .unwrap();
    let tok = t.person("viewer");

    for q in ["555", "555-0100", "%28555%29+0100", "1+555+0100"] {
        let (_, _, body) = t.get(&format!("/contacts?q={q}"), Some(&tok)).await;
        assert!(body.contains("Ada Lovelace"), "partial phone search {q}");
        assert!(!body.contains("Grace Hopper"), "{q}");
    }
    let (_, _, body) = t.get("/contacts?q=engine", Some(&tok)).await;
    assert!(body.contains("Ada Lovelace"), "company search");
    let (_, _, body) = t.get("/contacts?tag=vip", Some(&tok)).await;
    assert!(body.contains("Ada Lovelace"));
    assert!(!body.contains("Grace Hopper"));
    let (_, _, body) = t
        .get("/contacts?owner=member%40example.com", Some(&tok))
        .await;
    assert!(body.contains("Ada Lovelace"));
    assert!(!body.contains("Grace Hopper"));
    let (_, _, body) = t.get("/contacts?q=no+such+person", Some(&tok)).await;
    assert!(body.contains("No contacts match"));
    assert!(body.contains("Clear search"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_are_learned_from_verified_statements() {
    let t = setup().await;
    assert_eq!(
        t.get("/contacts", Some(&t.person("member"))).await.0,
        StatusCode::OK
    );
    let staff: Vec<(String, String, i64)> =
        t.db.call(move |c| {
            let mut st = c.prepare("SELECT email, name, last_seen_at FROM staff ORDER BY email")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .await
        .unwrap();
    assert_eq!(staff.len(), 1);
    assert_eq!(staff[0].0, "member@example.com");
    assert_eq!(staff[0].1, "Ada Lane");
    assert!(staff[0].2 > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_cannot_write_any_contact_page_route() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&email=ada%40example.com")
        .await;
    let id = first_contact_id(&t).await;
    let tok = t.person("viewer");
    let (_, _, page) = t.get(&format!("/contacts/{id}"), Some(&tok)).await;
    assert!(!page.contains("Add a note"));
    assert!(!page.contains("Edit"));
    assert!(!page.contains("Archive"));
    assert!(!page.contains("Delete"));
    for (path, form) in [
        (format!("/contacts/{id}/edit"), "first_name=Vic"),
        (format!("/contacts/{id}/notes"), "body=hello"),
        (format!("/contacts/{id}/tags"), "tag=vip&action=add"),
        (format!("/contacts/{id}/consent"), "consent=yes&note=x"),
        (format!("/contacts/{id}/archive"), ""),
        (format!("/contacts/{id}/delete"), "name=Ada"),
    ] {
        assert_eq!(
            t.post_form(&path, &tok, Some(ISS), Some("same-origin"), form)
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        t.get(&format!("/contacts/{id}/edit"), Some(&tok)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.get(&format!("/contacts/{id}/delete"), Some(&tok)).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_hides_a_contact_and_delete_keeps_opt_outs() {
    let t = setup().await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lovelace&phone=%2B15550100199",
    )
    .await;
    let id = first_contact_id(&t).await;
    t.db.call(move |c| {
        c.execute("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note) VALUES ('text', '+15550100199', 'out', 'keyword', 1, 1, 'STOP')", [])?;
        c.execute("INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, 'note', 'member@example.com', 1)", [id])?;
        c.execute("INSERT INTO contact_tags (contact_id, tag) VALUES (?1, 'vip')", [id])?;
        Ok(())
    })
    .await
    .unwrap();

    let member = t.person("member");
    let (status, _, _) = t
        .post_form(
            &format!("/contacts/{id}/archive"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, list) = t.get("/contacts", Some(&member)).await;
    assert!(
        !list.contains("Ada Lovelace"),
        "archived contacts leave the list"
    );
    let (_, _, page) = t.get(&format!("/contacts/{id}"), Some(&member)).await;
    assert!(page.contains("Archived"));

    assert_eq!(
        t.post_form(
            &format!("/contacts/{id}/delete"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "name=Ada+Lovelace"
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "delete is admin only"
    );
    let admin = t.person("admin");
    let (status, _, confirm) = t.get(&format!("/contacts/{id}/delete"), Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(confirm.contains("opt-outs are kept"));
    let (status, _, wrong) = t
        .post_form(
            &format!("/contacts/{id}/delete"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "name=Ada",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(wrong.contains("Type the contact's name."));
    let (status, h, _) = t
        .post_form(
            &format!("/contacts/{id}/delete"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "name=Ada+Lovelace",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/contacts?saved=deleted");

    let (contacts, optouts, notes, tags): (i64, i64, i64, i64) =
        t.db.call(move |c| {
            Ok((
                c.query_row("SELECT count(*) FROM contacts", [], |r| r.get(0))?,
                c.query_row("SELECT count(*) FROM opt_outs", [], |r| r.get(0))?,
                c.query_row("SELECT count(*) FROM notes", [], |r| r.get(0))?,
                c.query_row("SELECT count(*) FROM contact_tags", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(
        (contacts, optouts, notes, tags),
        (0, 1, 0, 0),
        "delete keeps only opt-outs"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_note_actor_phone_and_layout_edge_cases_are_safe() {
    let t = setup().await;
    let (status, _, nul) = t.get("/contacts?q=a%00b", Some(&t.person("viewer"))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(nul.contains("Search text is not valid."));
    assert!(!nul.contains("Something went wrong"));

    t.add("member", "first_name=Actor&last_name=Trail&company=Before")
        .await;
    let id = first_contact_id(&t).await;
    let admin = t.person("admin");
    let (status, _, _) = t
        .post_form(
            &format!("/contacts/{id}/edit"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "first_name=Actor&last_name=Trail&company=After&owner_email=member%40example.com",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, page) = t.get(&format!("/contacts/{id}"), Some(&admin)).await;
    assert!(
        page.contains("Ada Lane edited contact"),
        "history says who acted: {page}"
    );

    let long_note = "x".repeat(10_001);
    let (status, _, failed) = t
        .post_form(
            &format!("/contacts/{id}/notes"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            &format!("body={long_note}"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        failed.contains("<textarea"),
        "failed save re-renders the note form"
    );
    assert!(
        failed.contains(&long_note),
        "failed save keeps the typed note"
    );

    let (status, _, _) = t
        .add(
            "member",
            "first_name=UK&phone=%2B44%20%280%2920%207946%200958",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let uk: String =
        t.db.call(move |c| {
            c.query_row(
                "SELECT phone FROM contacts WHERE first_name='UK'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(uk, "+442079460958", "the UK trunk (0) is dropped");

    let css = include_str!("../assets/hw.css");
    for needle in [
        ".object-id .t-page",
        ".timeline-quiet span",
        ".tag-pill span",
        "minmax(0,1fr) minmax(0,1fr)",
    ] {
        assert!(css.contains(needle), "stylesheet is missing {needle}");
    }
    assert!(css.contains("overflow-wrap: anywhere"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_contacts_are_findable_restorable_and_offered_on_duplicates() {
    let t = setup().await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lovelace&email=ada%40example.com&phone=%2B15550100199",
    )
    .await;
    let id = first_contact_id(&t).await;
    let member = t.person("member");
    assert_eq!(
        t.post_form(
            &format!("/contacts/{id}/archive"),
            &member,
            Some(ISS),
            Some("same-origin"),
            ""
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, default_list) = t.get("/contacts", Some(&member)).await;
    assert!(!default_list.contains("Ada Lovelace"));
    let (_, _, archived) = t.get("/contacts?state=archived", Some(&member)).await;
    assert!(
        archived.contains("Ada Lovelace"),
        "explicit archived filter"
    );
    let (_, _, all) = t.get("/contacts?state=all", Some(&member)).await;
    assert!(all.contains("Ada Lovelace"));

    let (status, _, refusal) = t
        .add(
            "member",
            "first_name=Again&email=ada%40example.com&phone=%2B15550100999",
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        refusal.contains("An archived contact has this email."),
        "{refusal}"
    );
    assert!(
        refusal.contains(&format!("/contacts/{id}")),
        "offers the archived contact"
    );
    assert!(refusal.contains("Open archived contact"));

    assert_eq!(
        t.post_form(
            &format!("/contacts/{id}/restore"),
            &t.person("viewer"),
            Some(ISS),
            Some("same-origin"),
            ""
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, h, _) = t
        .post_form(
            &format!("/contacts/{id}/restore"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], format!("/contacts/{id}"));
    let (_, _, list) = t.get("/contacts", Some(&member)).await;
    assert!(list.contains("Ada Lovelace"), "restored contact returns");
    let restored: i64 =
        t.db.call(move |c| {
            c.query_row(
                "SELECT count(*) FROM activity WHERE object=?1 AND action='restored contact'",
                [format!("contact:{id}")],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(restored, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_contacts_id_and_history_are_never_inherited() {
    let t = setup().await;
    t.add(
        "admin",
        "first_name=Secret&last_name=Person&phone=%2B15550100199",
    )
    .await;
    let old_id = first_contact_id(&t).await;
    let admin = t.person("admin");
    t.post_form(
        &format!("/contacts/{old_id}/tags"),
        &admin,
        Some(ISS),
        Some("same-origin"),
        "tag=divorce-case&action=add",
    )
    .await;
    t.post_form(
        &format!("/contacts/{old_id}/consent"),
        &admin,
        Some(ISS),
        Some("same-origin"),
        "consent=yes&note=Secret+said+yes+on+the+phone",
    )
    .await;
    let (status, _, _) = t
        .post_form(
            &format!("/contacts/{old_id}/delete"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "name=Secret+Person",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.add("member", "first_name=Fresh&phone=%2B15550100999")
        .await;
    let new_id: i64 =
        t.db.call(move |c| {
            c.query_row(
                "SELECT id FROM contacts WHERE first_name='Fresh'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_ne!(new_id, old_id, "contact ids are never reused");
    let (_, _, page) = t
        .get(&format!("/contacts/{new_id}"), Some(&t.person("viewer")))
        .await;
    for old in [
        "Secret Person",
        "divorce-case",
        "Secret said yes",
        "deleted contact",
    ] {
        assert!(!page.contains(old), "fresh page contains {old}");
    }
    let details: i64 =
        t.db.call(move |c| {
            c.query_row(
                "SELECT count(*) FROM activity WHERE object=?1 AND detail IS NOT NULL AND detail != ''",
                [format!("contact:{old_id}")],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        details, 0,
        "delete removes the old contact's readable details"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_patch_cannot_set_consent() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&phone=%2B15550100199").await;
    let id = first_contact_id(&t).await;
    for key in ["textConsent", "text_consent"] {
        let body =
            json!({ "contactId": id, "patch": { key: "yes", "note": "smuggled" } }).to_string();
        let (status, _, out) = t
            .post_json(
                "/_bw/tools/update_contact",
                &t.agent(&format!("agent-consent-{key}"), "member"),
                body,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{key}");
        assert!(out.contains("not_allowed"), "{out}");
    }
    let consent: String =
        t.db.call(move |c| {
            c.query_row("SELECT text_consent FROM contacts WHERE id=?1", [id], |r| {
                r.get(0)
            })
        })
        .await
        .unwrap();
    assert_eq!(consent, "none");

    let body =
        json!({ "contactId": id, "patch": { "firstName": "Agent", "phone": "+15550100999" } })
            .to_string();
    let (status, _, out) = t
        .post_json(
            "/_bw/tools/update_contact",
            &t.agent("agent-good-patch", "member"),
            body,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(out.contains(&format!("/contacts/{id}")));
    let (first, consent, actor): (String, String, String) =
        t.db.call(move |c| {
            let first = c.query_row("SELECT first_name FROM contacts WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
            let consent =
                c.query_row("SELECT text_consent FROM contacts WHERE id=?1", [id], |r| {
                    r.get(0)
                })?;
            let actor = c.query_row(
                "SELECT actor FROM activity ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            Ok((first, consent, actor))
        })
        .await
        .unwrap();
    assert_eq!(first, "Agent");
    assert_eq!(consent, "none");
    assert_eq!(actor, "agent:a1:max@example.com");

    let body = json!({ "contactId": id, "patch": { "firstName": "Viewer" } }).to_string();
    assert_eq!(
        t.post_json(
            "/_bw/tools/update_contact",
            &t.agent("agent-viewer-patch", "viewer"),
            body
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "a viewer's agent cannot write"
    );
}

#[test]
fn an_h1_database_upgrades_to_contacts_complete() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..1]).unwrap();
    c.execute("INSERT INTO contacts (first_name, last_name, email, phone, company, source, text_consent, text_consent_note, created_at, updated_at) VALUES ('Ada','Lovelace','ada@example.com','+15550100199','Engines','manual','yes','already noted',1,1)", []).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version as usize, db::MIGRATIONS.len());
    let found: i64 = c
        .query_row(
            "SELECT count(*) FROM contacts_fts WHERE contacts_fts MATCH '555'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(found, 1, "existing contacts are indexed");
    let consent: String = c
        .query_row("SELECT text_consent FROM contacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(consent, "yes", "the upgrade does not clear consent");
    for table in ["staff", "contact_tags", "notes", "activity", "opt_outs"] {
        let n: i64 = c
            .query_row(
                &format!("SELECT count(*) FROM sqlite_schema WHERE name='{table}'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{table}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_panic_page_carries_the_security_headers() {
    let t = setup().await;
    let (status, h, body) = t.get("/_test/panic", Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("Something went wrong. Try again."));
    assert_eq!(
        h[header::CONTENT_SECURITY_POLICY].to_str().unwrap(),
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
    );
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_theme_works_with_scripts_off() {
    let t = setup().await;
    let tok = t.person("viewer");
    let css = highwest::assets::url("hw.css");
    let (_, _, css) = t.get(&css, Some(&tok)).await;
    assert!(css.contains("prefers-color-scheme: dark"));
    assert!(css.contains(":root:not([data-theme=\"light\"])"));
    assert!(css.contains("--frame: #000000"));
    let (_, _, page) = t.get("/contacts", Some(&tok)).await;
    assert!(
        page.contains("prefers-color-scheme") || page.contains("hw.css"),
        "the device theme is carried by CSS, not by script"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unusual_search_text_never_breaks_the_list() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&phone=%2B15550100199").await;
    let tok = t.person("viewer");
    for q in ["%22", "%5C", "%2B%2B%2B", "a+555", "%F0%9F%98%80"] {
        let (status, _, _) = t.get(&format!("/contacts?q={q}"), Some(&tok)).await;
        assert_eq!(status, StatusCode::OK, "{q}");
    }
}

fn fe(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn stage_ids(t: &T) -> Vec<(i64, String)> {
    t.db.call(|c| {
        let mut st = c.prepare("SELECT id, name FROM stages ORDER BY position, id")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
    })
    .await
    .unwrap()
}

async fn add_deal(t: &T, contact: i64, title: &str, stage: i64) -> i64 {
    let tok = t.person("admin");
    let form = format!(
        "contact_id={contact}&title={}&value=1200.50&currency=USD&owner_email=&stage_id={stage}",
        fe(title)
    );
    let (status, _, body) = t
        .post_form(
            "/pipeline/deals",
            &tok,
            Some(ISS),
            Some("same-origin"),
            &form,
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    t.db.call(move |c| {
        c.query_row(
            "SELECT id FROM deals WHERE contact_id = ?1 ORDER BY id DESC LIMIT 1",
            [contact],
            |r| r.get(0),
        )
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipeline_adds_shows_moves_and_tells_the_contact() {
    let t = setup().await;
    t.add(
        "admin",
        "first_name=Ada&last_name=Lovelace&email=ada%40example.com",
    )
    .await;
    let contact = first_contact_id(&t).await;
    let tok = t.person("admin");

    let (status, _, board) = t.get("/pipeline", Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(board.contains(">Opportunities</h1>"));
    assert!(board.contains("Add opportunity"));
    assert!(board.contains("Opportunities are the jobs you hope to win"));
    assert!(!board.contains("class=\"stage-col"), "no empty columns");
    assert!(
        board.contains("hw.js"),
        "the board loads its small enhancement script"
    );
    let stages = stage_ids(&t).await;
    let new_stage = stages.iter().find(|(_, n)| n == "New").unwrap().0;
    let talking = stages.iter().find(|(_, n)| n == "Talking").unwrap().0;
    let deal = add_deal(&t, contact, "Website redesign", new_stage).await;

    let (_, _, board) = t.get("/pipeline", Some(&tok)).await;
    assert!(board.contains(">Move</a>"), "keyboard move control missing");
    assert!(board.contains("Website redesign"));
    assert!(board.contains("Ada Lovelace"));
    assert!(board.contains("$1,200.50"));
    for stage in ["New", "Talking", "Won", "Lost"] {
        assert!(board.contains(stage), "missing {stage}");
    }

    let (status, _, body) = t
        .post_form(
            &format!("/pipeline/deals/{deal}/move"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("stage_id={talking}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");

    let (kind, data): (String, String) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT type, data FROM events WHERE deal_id = ?1 ORDER BY id DESC LIMIT 1",
                [deal],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(kind, "deal_moved");
    assert!(data.contains(&format!("\"fromStage\":{new_stage}")));
    assert!(data.contains(&format!("\"toStage\":{talking}")));
    let (object, action, detail): (String, String, String) = t.db.call(move |c| {
        c.query_row(
            "SELECT object, action, detail FROM activity WHERE action = 'moved deal' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await
    .unwrap();
    assert_eq!(object, format!("deal:{deal}"));
    assert_eq!(action, "moved deal");
    assert!(detail.contains("Website redesign"));
    assert!(detail.contains("New"));
    assert!(detail.contains("Talking"));

    let (_, _, page) = t.get(&format!("/contacts/{contact}"), Some(&tok)).await;
    assert!(
        page.contains("Opportunities"),
        "contact page does not show them"
    );
    assert!(page.contains("Website redesign"));
    assert!(
        page.contains("moved opportunity"),
        "move missing from timeline"
    );

    let (status, _, sheet) = t.get(&format!("/pipeline/deals/{deal}"), Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(sheet.contains("aria-label=\"Opportunity\""));
    assert!(sheet.contains("Website redesign"));
    assert!(sheet.contains("Ada Lovelace"));
    assert!(sheet.contains("Talking"));
    assert!(sheet.contains("Notes"));

    let viewer = t.person("viewer");
    let (status, _, viewer_board) = t.get("/pipeline", Some(&viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(viewer_board.contains("Website redesign"));
    assert!(!viewer_board.contains("Add opportunity"));
    assert!(!viewer_board.contains("draggable=\"true\""));
    assert!(!viewer_board.contains("deal-move"));
    let (status, _, viewer_sheet) = t
        .get(&format!("/pipeline/deals/{deal}"), Some(&viewer))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(viewer_sheet.contains("Owner"));
    assert!(!viewer_sheet.contains("Save note"));
    assert!(!viewer_sheet.contains("Move to"));

    let (status, _, move_page) = t
        .get(&format!("/pipeline/deals/{deal}/move"), Some(&tok))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(move_page.contains("Move opportunity"));
    assert!(move_page.contains("name=\"stage_id\""));
    let (status, _, _) = t
        .get(&format!("/pipeline/deals/{deal}/move"), Some(&viewer))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_before_a_close_neighbor_renumbers_positions() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages.iter().find(|(_, n)| n == "New").unwrap().0;
    let one = add_deal(&t, contact, "One", new_stage).await;
    let two = add_deal(&t, contact, "Two", new_stage).await;
    let three = add_deal(&t, contact, "Three", new_stage).await;
    t.db.call(move |c| {
        c.execute("UPDATE deals SET position = 1.0 WHERE id = ?1", [one])?;
        c.execute(
            "UPDATE deals SET position = 1.000000001 WHERE id = ?1",
            [two],
        )?;
        c.execute("UPDATE deals SET position = 2.0 WHERE id = ?1", [three])?;
        Ok(())
    })
    .await
    .unwrap();
    let tok = t.person("admin");
    let (status, _, body) = t
        .post_form(
            &format!("/pipeline/deals/{three}/move"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("stage_id={new_stage}&before={two}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let positions: Vec<(i64, i64)> = t.db.call(move |c| {
        let mut st = c.prepare("SELECT id, CAST(position AS INTEGER) FROM deals WHERE stage_id = ?1 ORDER BY position, id")?;
        st.query_map([new_stage], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()
    })
    .await
    .unwrap();
    assert_eq!(positions, vec![(one, 1024), (three, 2048), (two, 3072)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_moves_leave_one_consistent_board_order() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages.iter().find(|(_, n)| n == "New").unwrap().0;
    let talking = stages.iter().find(|(_, n)| n == "Talking").unwrap().0;
    let moving = add_deal(&t, contact, "Moving", new_stage).await;
    for title in ["Still one", "Still two", "Still three"] {
        add_deal(&t, contact, title, new_stage).await;
    }
    let tok = t.person("admin");
    let mut set = tokio::task::JoinSet::new();
    for i in 0..12 {
        let app = t.app.clone();
        let tok = tok.clone();
        let stage = if i % 2 == 0 { talking } else { new_stage };
        set.spawn(async move {
            let req = Request::post(format!("/pipeline/deals/{moving}/move"))
                .header("x-tent-identity", tok)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::ORIGIN, ISS)
                .header("sec-fetch-site", "same-origin")
                .body(Body::from(format!("stage_id={stage}")))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        });
    }
    while let Some(result) = set.join_next().await {
        assert_eq!(result.unwrap(), StatusCode::SEE_OTHER);
    }
    let rows: Vec<(i64, f64, i64)> =
        t.db.call(|c| {
            let mut st = c.prepare(
                "SELECT stage_id, position, id FROM deals ORDER BY stage_id, position, id",
            )?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|(_, p, _)| p.is_finite() && *p > 0.0));
    for stage in [new_stage, talking] {
        let mut positions: Vec<f64> = rows
            .iter()
            .filter(|(s, _, _)| *s == stage)
            .map(|(_, p, _)| *p)
            .collect();
        positions.sort_by(f64::total_cmp);
        positions.dedup();
        assert_eq!(
            positions.len(),
            rows.iter().filter(|(s, _, _)| *s == stage).count()
        );
    }
}

async fn insert_deals(t: &T, contact: i64, stage: i64, count: i64, currency: &'static str) {
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in 0..count {
            tx.execute(
                "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
                 VALUES (?1, ?2, 10000, ?3, ?4, ?5, 1_700_000_000_000, 1_700_000_000_000)",
                params![contact, format!("Deal {:02}", i + 1), currency, stage, (i + 1) as f64 * 1024.0],
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
}

fn card_count(page: &str) -> usize {
    page.matches("<article class=\"deal-card\"").count()
}

fn show_more_href(page: &str) -> Option<String> {
    let idx = page.find("Show more")?;
    let before = &page[..idx];
    let start = before.rfind("href=\"")? + 6;
    let end = before[start..].find('"')? + start;
    Some(before[start..end].replace("&amp;", "&"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_stage_pages_at_twenty_five_and_the_totals_count_everything() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages.iter().find(|(_, n)| n == "New").unwrap().0;
    insert_deals(&t, contact, new_stage, 30, "USD").await;
    let tok = t.person("admin");

    let (status, _, board) = t.get("/pipeline", Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        card_count(&board),
        25,
        "a stage draws at most 25 cards, not the whole stage"
    );
    assert!(
        board.contains("$3,000"),
        "the stage total covers all 30 deals, not only the drawn page"
    );
    assert!(
        board.contains("<span>30 opportunities</span><strong>$3,000</strong>"),
        "the stage count and total cover all 30 deals"
    );
    let href = show_more_href(&board).expect("a full stage offers Show more");
    assert!(href.starts_with("/pipeline"), "{href}");

    let (status, _, page2) = t.get(&href, Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        card_count(&page2),
        5,
        "the cursor page holds only the remaining deals"
    );
    assert!(
        !page2.contains("Deal 01<"),
        "the cursor never repeats a first-page card"
    );
    assert!(page2.contains("Deal 30"), "the last deal is reachable");
    assert!(
        show_more_href(&page2).is_none(),
        "the exhausted stage offers no further page"
    );
    assert!(
        page2.contains("$3,000"),
        "totals still cover every deal on later pages"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_page_caps_the_deals_list() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages.iter().find(|(_, n)| n == "New").unwrap().0;
    insert_deals(&t, contact, new_stage, 30, "USD").await;
    let tok = t.person("admin");

    let (status, _, page) = t.get(&format!("/contacts/{contact}"), Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    let rows = page.matches("href=\"/pipeline/deals/").count()
        - page.matches("href=\"/pipeline/deals/new").count();
    assert_eq!(rows, 25, "the contact page caps the deals list at 25");
    assert!(
        page.contains("25 of 30"),
        "the cap is honest about what it hides"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_delete_confirmation_names_the_deals_it_takes_with_it() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&last_name=Lovelace").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    insert_deals(&t, contact, stages[0].0, 2, "USD").await;
    let tok = t.person("admin");

    let (status, _, page) = t
        .get(&format!("/contacts/{contact}/delete"), Some(&tok))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("2 opportunities"),
        "the confirmation never mentions the opportunities it removes"
    );
    assert!(
        page.contains("history"),
        "the confirmation never mentions the history it removes"
    );
    assert!(
        page.contains("Archiving"),
        "the confirmation never offers the keeping alternative"
    );
    assert!(
        page.contains("opt-outs"),
        "the confirmation no longer says what survives"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipeline_writes_check_role_origin_limits_and_mass_assignment() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages[0].0;
    let form = format!(
        "contact_id={contact}&title=Mass&value=10.00&currency=USD&owner_email=&stage_id={new_stage}&id=99&created_at=1&updated_at=1&closed_at=1&position=-99"
    );
    let viewer = t.person("viewer");
    let (status, _, _) = t
        .post_form(
            "/pipeline/deals",
            &viewer,
            Some(ISS),
            Some("same-origin"),
            &form,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let member = t.person("member");
    let (status, _, _) = t
        .post_form(
            "/pipeline/deals",
            &member,
            Some("https://other.example"),
            Some("same-origin"),
            &form,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let admin = t.person("admin");
    let (status, _, body) = t
        .post_form(
            "/pipeline/deals",
            &admin,
            Some(ISS),
            Some("same-origin"),
            &form,
        )
        .await;
    assert_eq!(status, status, "{body}");
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (id, created, updated, closed, position): (i64, i64, i64, Option<i64>, f64) =
        t.db.call(|c| {
            c.query_row(
                "SELECT id, created_at, updated_at, closed_at, position FROM deals LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
        })
        .await
        .unwrap();
    assert_ne!(id, 99);
    assert!(created > 1 && updated > 1);
    assert_eq!(closed, None);
    assert!(position > 0.0);

    for (path, form) in [
        (
            format!("/pipeline/deals/{id}/move"),
            format!("stage_id={new_stage}"),
        ),
        (
            format!("/pipeline/deals/{id}"),
            "title=X&value=1&currency=USD&owner_email=".into(),
        ),
    ] {
        let (status, _, _) = t
            .post_form(&path, &viewer, Some(ISS), Some("same-origin"), &form)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    for bad in [
        format!("contact_id={contact}&title=&value=1&currency=USD&stage_id={new_stage}"),
        format!(
            "contact_id={contact}&title={}&value=1&currency=USD&stage_id={new_stage}",
            "x".repeat(201)
        ),
        format!("contact_id={contact}&title=X&value=-1&currency=USD&stage_id={new_stage}"),
        format!("contact_id={contact}&title=X&value=1.001&currency=USD&stage_id={new_stage}"),
        format!("contact_id={contact}&title=X&value=1&currency=US&stage_id={new_stage}"),
        format!("contact_id=99999&title=X&value=1&currency=USD&stage_id={new_stage}"),
        format!("contact_id={contact}&title=X&value=1&currency=USD&stage_id=99999"),
    ] {
        let (status, _, _) = t
            .post_form(
                "/pipeline/deals",
                &admin,
                Some(ISS),
                Some("same-origin"),
                &bad,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deal_text_is_escaped_on_the_board_sheet_and_contact_page() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let deal = add_deal(&t, contact, "<script>alert(1)</script>", stages[0].0).await;
    let tok = t.person("viewer");
    for path in [
        "/pipeline".to_owned(),
        format!("/pipeline/deals/{deal}"),
        format!("/contacts/{contact}"),
    ] {
        let (status, _, body) = t.get(&path, Some(&tok)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{path}"
        );
        assert!(!body.contains("<script>alert(1)</script>"), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_tag_and_consent_saves_keep_their_typed_values() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let id = first_contact_id(&t).await;
    let tok = t.person("admin");
    let long_tag = "x".repeat(101);
    let (status, _, body) = t
        .post_form(
            &format!("/contacts/{id}/tags"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("tag={long_tag}&action=add"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Keep tags to 50 characters."));
    assert!(body.contains(&format!("value=\"{long_tag}\"")));
    assert!(
        body.contains("Add a note"),
        "the contact page did not re-render"
    );

    let long_note = "x".repeat(501);
    let (status, _, body) = t
        .post_form(
            &format!("/contacts/{id}/consent"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("consent=yes&note={long_note}"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Keep the note under 500 characters."));
    assert!(body.contains(&format!("value=\"{long_note}\"")));
    assert!(body.contains("value=\"yes\" selected"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_timeline_pages_older_rows() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let id = first_contact_id(&t).await;
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in 1..=35 {
            tx.execute(
                "INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, ?2, 'person:admin@example.com', ?3)",
                params![id, format!("Note {i}"), 1_000 + i],
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let tok = t.person("viewer");
    let page = format!("/contacts/{id}");
    let (status, _, body) = t.get(&page, Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Note 35"));
    assert!(!body.contains("Note 1</div>"));
    let needle = format!("href=\"/contacts/{id}?timeline_from=");
    let start = body
        .find(&needle)
        .unwrap_or_else(|| panic!("no older link: {body}"))
        + needle.len();
    let end = body[start..].find('"').unwrap();
    let cursor = &body[start..start + end];
    let (status, _, older) = t
        .get(
            &format!("/contacts/{id}?timeline_from={cursor}"),
            Some(&tok),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(older.contains("Note 1"));
    assert!(!older.contains("Note 35</div>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_finds_accented_and_cjk_names() {
    let t = setup().await;
    let form = format!("first_name={}&last_name={}", fe("Zoë"), fe("Ångström"));
    t.add("admin", &form).await;
    let form = format!("first_name={}&last_name={}", fe("日本"), fe("テスト"));
    t.add("admin", &form).await;
    let tok = t.person("viewer");
    for (q, want) in [
        ("zoe", "Zoë"),
        ("angstrom", "Ångström"),
        ("/contacts?q=%E6%97%A5%E6%9C%AC", "日本"),
    ] {
        let path = if q.starts_with("/contacts") {
            q.to_owned()
        } else {
            format!("/contacts?q={q}")
        };
        let (status, _, body) = t.get(&path, Some(&tok)).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(body.contains(want), "{path} did not find {want}");
    }
}

#[test]
fn an_h2_database_upgrades_to_the_pipeline() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..2]).unwrap();
    c.execute("INSERT INTO contacts (first_name, last_name, email, source, created_at, updated_at) VALUES ('Zoë','Ångström','zoe@example.com','manual',1,1)", []).unwrap();
    c.execute(
        "INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'vip')",
        [],
    )
    .unwrap();
    c.execute("INSERT INTO notes (contact_id, body, author, created_at) VALUES (1, 'kept', 'person:a@example.com', 1)", []).unwrap();
    c.execute("INSERT INTO activity (at, actor, action, object, detail) VALUES (1, 'person:a@example.com', 'created contact', 'contact:1', '')", []).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version as usize, db::MIGRATIONS.len());
    assert_eq!(
        c.query_row("SELECT count(*) FROM stages", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        4
    );
    for table in ["deals", "events"] {
        let n: i64 = c
            .query_row(
                &format!("SELECT count(*) FROM sqlite_schema WHERE name='{table}'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{table}");
    }
    let rows = db::contacts_page(
        &c,
        &db::ContactFilter {
            q: "zoe".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "accent-insensitive search survives the upgrade"
    );
    assert_eq!(rows[0].first_name, "Zoë");
    assert_eq!(
        c.query_row("SELECT count(*) FROM contact_tags", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        c.query_row("SELECT count(*) FROM notes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn the_contact_menu_stays_on_a_phone_screen() {
    let css = include_str!("../assets/hw.css");
    let mobile = css
        .split("@media (max-width: 639px)")
        .skip(1)
        .collect::<String>();
    assert!(mobile.contains(".object-actions .actions-menu { margin-left: auto; }"));
}

#[test]
fn error_notices_keep_the_error_style() {
    let css = include_str!("../assets/hw.css");
    assert!(
        !css.contains("\n.notice {"),
        "a bare .notice rule repaints errors"
    );
    let rule = css
        .split(".notice:where(:not(.notice-danger)) {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .unwrap();
    assert!(rule.contains("color: var(--accent-text);"));
}

#[test]
fn pipeline_phone_controls_are_at_least_44px() {
    let css = concat!(
        include_str!("../assets/hw.css"),
        include_str!("../assets/canvas.css")
    );
    let mobile = css
        .split("@media (max-width: 639px)")
        .skip(1)
        .collect::<String>();
    assert!(!mobile.is_empty(), "hw.css has a phone media query");
    for selector in [
        ".page-head .btn",
        ".deal-sheet .btn",
        ".stage-switch a",
        ".stage-more",
        ".tabs a",
        ".icon-link",
        ".icon-button",
        ".picker-button",
    ] {
        assert!(
            mobile.contains(selector),
            "phone media query is missing a touch-target override for {selector}"
        );
    }
    for needed in [".btn {", ".row-dense {", ".task-check", "44px", "64px"] {
        assert!(
            mobile.contains(needed),
            "the phone overrides are missing {needed}"
        );
    }
}

async fn add_task(
    t: &T,
    path: &str,
    title: &str,
    extra: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let tok = t.person("member");
    let form = format!("title={}&due_date=&owner_email={}", fe(title), extra);
    t.post_form(path, &tok, Some(ISS), Some("same-origin"), &form)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_is_the_first_screen_with_an_empty_state_and_no_empty_cards() {
    let t = setup().await;
    let tok = t.person("viewer");
    let (status, _, page) = t.get("/today", Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Dashboard"));
    assert!(page.contains("Nothing needs you"));
    assert!(!page.contains("Waiting for you"), "an empty card shows");
    assert!(
        !page.contains("Written by"),
        "the empty section contains a fake message"
    );
    assert!(
        page.contains("href=\"/today\""),
        "Today is missing from the sidebar"
    );
    let (status, headers, _) = t.get("/", Some(&tok)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/today");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contact_task_is_added_shown_finished_reopened_and_never_mass_assigned() {
    let t = setup().await;
    t.add(
        "admin",
        "first_name=Ada&last_name=Lovelace&email=ada%40example.com",
    )
    .await;
    let contact = first_contact_id(&t).await;
    let path = format!("/contacts/{contact}/tasks");
    let form = "title=Call%20Ada&due_date=&owner_email=&id=99&done_at=1&created_by=person%3Aevil%40example.com&created_at=1&contact_id=99";
    let member = t.person("member");
    let (status, _, body) = t
        .post_form(&path, &member, Some(ISS), Some("same-origin"), form)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let (id, contact_id, deal_id, done_at, created_by, created_at): (i64, i64, Option<i64>, Option<i64>, String, i64) = t
        .db
        .call(|c| {
            c.query_row(
                "SELECT id, contact_id, deal_id, done_at, created_by, created_at FROM tasks LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
        })
        .await
        .unwrap();
    assert_ne!(id, 99);
    assert_eq!(contact_id, contact);
    assert_eq!(deal_id, None);
    assert_eq!(done_at, None);
    assert_eq!(created_by, "person:member@example.com");
    assert!(created_at > 1);

    let (_, _, page) = t.get(&format!("/contacts/{contact}"), Some(&member)).await;
    assert!(page.contains("Tasks"));
    assert!(page.contains("Call Ada"));
    assert!(page.contains("Add task"));

    let (status, _, _) = t
        .post_form(
            &format!("/tasks/{id}/done"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "back=%2Fcontacts%2F1&done_at=1&created_by=person%3Aevil%40example.com",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (done_at, created_by): (Option<i64>, String) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT done_at, created_by FROM tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert!(done_at.is_some_and(|at| at > 1));
    assert_eq!(created_by, "person:member@example.com");

    let (status, headers, _) = t
        .post_form(
            &format!("/tasks/{id}/done"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "back=https%3A%2F%2Fevil.example",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/today");

    let (status, _, _) = t
        .post_form(
            &format!("/tasks/{id}/reopen"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "back=%2Fcontacts%2F1",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let done_at: Option<i64> =
        t.db.call(move |c| {
            c.query_row("SELECT done_at FROM tasks WHERE id = ?1", [id], |r| {
                r.get(0)
            })
        })
        .await
        .unwrap();
    assert_eq!(done_at, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deal_task_is_added_on_the_side_sheet_and_keeps_its_contact() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let deal = add_deal(&t, contact, "Website redesign", stages[0].0).await;
    let member = t.person("member");
    let (status, _, body) = t
        .post_form(
            &format!("/pipeline/deals/{deal}/tasks"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "title=Send%20the%20proposal&due_date=&owner_email=&deal_id=99&contact_id=99",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let (contact_id, deal_id): (i64, i64) =
        t.db.call(|c| {
            c.query_row("SELECT contact_id, deal_id FROM tasks LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
        })
        .await
        .unwrap();
    assert_eq!((contact_id, deal_id), (contact, deal));
    let (_, _, sheet) = t
        .get(&format!("/pipeline/deals/{deal}"), Some(&member))
        .await;
    assert!(sheet.contains("Send the proposal"));
    assert!(!sheet.contains("No tasks"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contact_and_deal_task_lists_page_at_twenty_five() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let deal = add_deal(&t, contact, "Website redesign", stages[0].0).await;
    t.db
        .call(move |c| {
            let tx = c.transaction()?;
            for i in 1..=26 {
                tx.execute(
                    "INSERT INTO tasks (contact_id, title, created_by, created_at) VALUES (?1, ?2, 'person:member@example.com', 1)",
                    params![contact, format!("Contact task {i:02}")],
                )?;
            }
            tx.commit()
        })
        .await
        .unwrap();
    let tok = t.person("member");
    let (status, _, first) = t.get(&format!("/contacts/{contact}"), Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first.matches("class=\"task-row").count(), 25);
    assert!(first.contains("Contact task 26"));
    assert!(first.contains("Contact task 02"));
    assert!(!first.contains("Contact task 01"));
    assert!(first.contains("25 of 26"));
    let marker = "tasks_from=";
    let at = first.find(marker).unwrap() + marker.len();
    let cursor: String = first[at..].chars().take_while(|c| *c != '"').collect();
    let (status, _, second) = t
        .get(
            &format!("/contacts/{contact}?tasks_from={cursor}"),
            Some(&tok),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(second.contains("Contact task 01"));
    assert!(!second.contains("Contact task 02"));
    assert!(!second.contains("More tasks"));

    t.db
        .call(move |c| {
            let tx = c.transaction()?;
            for i in 1..=26 {
                tx.execute(
                    "INSERT INTO tasks (contact_id, deal_id, title, created_by, created_at) VALUES (?1, ?2, ?3, 'person:member@example.com', 1)",
                    params![contact, deal, format!("Deal task {i:02}")],
                )?;
            }
            tx.commit()
        })
        .await
        .unwrap();
    let (status, _, first) = t.get(&format!("/pipeline/deals/{deal}"), Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first.matches("class=\"task-row").count(), 25);
    assert!(first.contains("Deal task 26"));
    assert!(!first.contains("Deal task 01"));
    let at = first.find(marker).unwrap() + marker.len();
    let cursor: String = first[at..].chars().take_while(|c| *c != '"').collect();
    let (status, _, second) = t
        .get(
            &format!("/pipeline/deals/{deal}?tasks_from={cursor}"),
            Some(&tok),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(second.contains("Deal task 01"));
    assert!(!second.contains("Deal task 02"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_write_routes_check_role_origin_input_and_parentage() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let deal = add_deal(&t, contact, "Website redesign", stages[0].0).await;
    for path in [
        format!("/contacts/{contact}/tasks"),
        format!("/pipeline/deals/{deal}/tasks"),
    ] {
        let viewer = t.person("viewer");
        let (status, _, _) = t
            .post_form(
                &path,
                &viewer,
                Some(ISS),
                Some("same-origin"),
                "title=X&due_date=&owner_email=",
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let member = t.person("member");
        let (status, _, _) = t
            .post_form(
                &path,
                &member,
                Some("https://other.example"),
                Some("same-origin"),
                "title=X&due_date=&owner_email=",
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        for bad in [
            "title=&due_date=&owner_email=",
            &format!("title={}&due_date=&owner_email=", "x".repeat(201)),
            "title=X&due_date=2026-02-30&owner_email=",
            "title=X&due_date=tomorrow&owner_email=",
            "title=X&due_date=2026-%2B1-01&owner_email=",
            "title=X&due_date=&owner_email=evil%40example.com",
        ] {
            let (status, _, _) = t
                .post_form(&path, &member, Some(ISS), Some("same-origin"), bad)
                .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
    }
    let missing: i64 =
        t.db.call(|c| c.query_row("SELECT count(*) FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
    assert_eq!(missing, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_orders_overdue_tasks_oldest_first_and_pages_the_list() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let day = 86_400_000i64;
    let today_start = highwest::now_ms() / day * day;
    let date =
        |at: i64| highwest::time::date_string(highwest::time::date_at_ms(at, "Etc/UTC").unwrap());
    t.db
        .call(move |c| {
            let tx = c.transaction()?;
            for i in 0..60 {
                let due = if i == 59 {
                    date(today_start)
                } else {
                    date(today_start - (i as i64 + 2) * day)
                };
                tx.execute(
                    "INSERT INTO tasks (contact_id, title, due_date, created_by, created_at) VALUES (?1, ?2, ?3, 'person:member@example.com', 1)",
                    params![contact, format!("Task {:02}", i + 1), due],
                )?;
            }
            tx.execute(
                "INSERT INTO tasks (contact_id, title, due_date, created_by, created_at) VALUES (?1, 'Future', ?2, 'person:member@example.com', 1)",
                params![contact, date(today_start + 2 * day)],
            )?;
            tx.execute(
                "INSERT INTO tasks (contact_id, title, due_date, done_at, created_by, created_at) VALUES (?1, 'Done', ?2, 1, 'person:member@example.com', 1)",
                params![contact, date(today_start - day)],
            )?;
            tx.commit()
        })
        .await
        .unwrap();
    let tok = t.person("viewer");
    let (status, _, page) = t.get("/today", Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    let first = page.find("Task 59").unwrap();
    let second = page.find("Task 58").unwrap();
    assert!(first < second, "overdue tasks are not oldest first");
    assert!(
        !page.contains("Task 60"),
        "the oldest overdue tasks correctly fill the first capped page"
    );
    assert!(!page.contains("Future"));
    assert!(!page.contains("Done"));
    let rows = page.matches("class=\"task-row").count();
    assert_eq!(rows, 50, "Today is not capped at 50 tasks");
    assert!(page.contains("More tasks"), "Today has no next page");
    let marker = "href=\"/today?from=";
    let at = page.find(marker).unwrap() + marker.len();
    let cursor: String = page[at..].chars().take_while(|c| *c != '"').collect();
    let (status, _, second_page) = t.get(&format!("/today?from={cursor}"), Some(&tok)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        second_page.contains("Task 60"),
        "the second page lost the newest due task"
    );
    assert!(
        !second_page.contains("Task 59"),
        "the second page repeats the first page"
    );
    assert!(!second_page.contains("Future"));
    assert!(!second_page.contains("Done"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_due_dates_are_stored_as_calendar_dates_across_dst() {
    let t = setup().await;
    t.db
        .call(|c| {
            c.execute(
                "INSERT INTO settings (key, value) VALUES ('time_zone', 'America/New_York') ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
        })
        .await
        .unwrap();
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let member = t.person("member");
    for date in ["2026-03-08", "2026-11-01"] {
        let (status, _, body) = t
            .post_form(
                &format!("/contacts/{contact}/tasks"),
                &member,
                Some(ISS),
                Some("same-origin"),
                &format!("title=DST&due_date={date}&owner_email="),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        let got: String =
            t.db.call(move |c| {
                c.query_row(
                    "SELECT due_date FROM tasks WHERE title = 'DST' ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap();
        assert_eq!(got, date);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_date_stays_on_its_calendar_date_when_the_time_zone_changes() {
    let t = setup().await;
    let admin = t.person("admin");
    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=America%2FNew_York",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let member = t.person("member");
    let (status, _, body) = t
        .post_form(
            &format!("/contacts/{contact}/tasks"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "title=Keep%20the%20date&due_date=2020-12-10&owner_email=",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=America%2FLos_Angeles",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, page) = t.get(&format!("/contacts/{contact}"), Some(&member)).await;
    assert!(
        page.contains("Thu 10 Dec"),
        "the typed calendar date moved after the zone change"
    );
    assert!(!page.contains("9 Dec"));
    let stored: String =
        t.db.call(|c| {
            c.query_row(
                "SELECT due_date FROM tasks WHERE title = 'Keep the date'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(stored, "2020-12-10");
}

#[test]
fn h4_tasks_migrate_to_calendar_dates_without_shifting() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..4]).unwrap();
    c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('Ada','manual',1,1)", []).unwrap();
    c.execute("INSERT INTO settings (key, value) VALUES ('time_zone', 'America/New_York') ON CONFLICT(key) DO UPDATE SET value = excluded.value", []).unwrap();
    let date = highwest::time::date_from_input("2026-12-10").unwrap();
    let instant = highwest::time::day_start_ms(date, "America/New_York").unwrap();
    c.execute(
        "INSERT INTO tasks (contact_id, title, due_at, created_by, created_at) VALUES (1, 'Keep', ?1, 'person:member@example.com', 1)",
        [instant],
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let stored: String = c
        .query_row("SELECT due_date FROM tasks WHERE title = 'Keep'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stored, "2026-12-10");
    let old_column: i64 = c
        .query_row(
            "SELECT count(*) FROM pragma_table_info('tasks') WHERE name = 'due_at'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_column, 0, "tasks are still stored as instants");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deals_stored_in_other_currencies_show_in_their_own_minor_units_and_totals() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let new_stage = stage_ids(&t).await[0].0;
    insert_deals(&t, contact, new_stage, 2, "USD").await;
    for (currency, minor) in [
        ("JPY", 1200),
        ("BHD", 123_456),
        ("ISK", 1200),
        ("CLF", 1_234_567),
    ] {
        t.sql(&format!(
            "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
             VALUES ({contact}, '{currency}', {minor}, '{currency}', {new_stage}, 99999.0 + {minor}, 1, 1)"
        ))
        .await;
    }
    let (_, _, board) = t.get("/pipeline", Some(&t.person("admin"))).await;
    for shown in [
        "$200",
        "JPY 1,200",
        "BHD 123.456",
        "ISK 1,200",
        "CLF 123.4567",
    ] {
        assert!(board.contains(shown), "{shown}: {board}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drag_dropping_after_the_loaded_window_stays_inside_that_window() {
    let t = setup().await;
    t.add("admin", "first_name=Ada").await;
    let contact = first_contact_id(&t).await;
    let stages = stage_ids(&t).await;
    let new_stage = stages[0].0;
    let talking = stages[1].0;
    insert_deals(&t, contact, new_stage, 30, "USD").await;
    let moving = add_deal(&t, contact, "Moving", talking).await;
    let ids: Vec<i64> =
        t.db.call(move |c| {
            let mut st =
                c.prepare("SELECT id FROM deals WHERE stage_id = ?1 ORDER BY position, id")?;
            st.query_map([new_stage], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap();
    let after = ids[24];
    let next_unloaded = ids[25];
    let tok = t.person("member");
    let (status, _, body) = t
        .post_form(
            &format!("/pipeline/deals/{moving}/move"),
            &tok,
            Some(ISS),
            Some("same-origin"),
            &format!("stage_id={new_stage}&after={after}"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let positions: Vec<(i64, f64)> =
        t.db.call(move |c| {
            let mut st = c.prepare("SELECT id, position FROM deals WHERE id IN (?1, ?2, ?3)")?;
            st.query_map(params![after, next_unloaded, moving], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap();
    let pos = |id| positions.iter().find(|(row, _)| *row == id).unwrap().1;
    assert!(
        pos(moving) > pos(after),
        "the drop did not land after the loaded card"
    );
    assert!(
        pos(moving) < pos(next_unloaded),
        "the drop escaped the loaded window"
    );
    let (_, _, js) = t.get(&highwest::assets::url("hw.js"), Some(&tok)).await;
    assert!(
        js.contains("after"),
        "the drag enhancement never sends the loaded-window boundary"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_save_guard_is_part_of_every_rendered_page() {
    let t = setup().await;
    let tok = t.person("viewer");
    for path in ["/today", "/contacts", "/pipeline"] {
        let (_, headers, page) = t.get(path, Some(&tok)).await;
        assert!(
            page.contains("hw.js"),
            "{path} does not load the save guard"
        );
        assert_eq!(headers["x-highwest"], "1", "{path} has no app marker");
    }
    let (_, _, js) = t.get(&highwest::assets::url("hw.js"), Some(&tok)).await;
    assert!(js.contains("Signed out. Your change wasn't saved."));
    assert!(js.contains("Couldn't reach the server, so your change may not have saved."));
    assert!(js.contains("form.classList.add(\"unsaved\")"));
    assert!(js.contains("fetch"));
    assert!(js.contains("URLSearchParams"));
    assert!(js.contains("submit"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_draft_only_fits_the_same_visible_fields() {
    let t = setup().await;
    let tok = t.person("viewer");
    let (_, _, js) = t.get(&highwest::assets::url("hw.js"), Some(&tok)).await;
    for needle in [
        "visibleField",
        "visibleNames(form)",
        "sameVisibleFields",
        "draft.fields",
        "!visibleField(field)",
        "dataset?.keep",
    ] {
        assert!(
            js.contains(needle),
            "the restore path has no guard for hidden or mismatched forms: {needle}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn time_zones_are_exact_and_saved_canonically() {
    let t = setup().await;
    let admin = t.person("admin");
    let saved_zone = || {
        t.db.call(|c| {
            c.query_row(
                "SELECT value FROM settings WHERE key = 'time_zone'",
                [],
                |r| r.get::<_, String>(0),
            )
        })
    };
    for bad in [
        "time_zone=america%2Fnew_york",
        "time_zone=%20America%2FNew_York",
        "time_zone=America%2FNew_York%20",
        "time_zone=America%2FNew_York%00",
    ] {
        let (status, _, _) = t
            .post_form("/settings", &admin, Some(ISS), Some("same-origin"), bad)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(saved_zone().await.unwrap(), "Etc/UTC");

    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=US%2FEastern",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(saved_zone().await.unwrap(), "America/New_York");

    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=Etc%2FUTC",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(saved_zone().await.unwrap(), "UTC");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_contact_states_and_applies_the_task_rule() {
    let t = setup().await;
    t.add("admin", "first_name=Ada&last_name=Lovelace").await;
    let contact = first_contact_id(&t).await;
    add_task(&t, &format!("/contacts/{contact}/tasks"), "Call Ada", "").await;
    let admin = t.person("admin");
    let (_, _, page) = t
        .get(&format!("/contacts/{contact}/delete"), Some(&admin))
        .await;
    assert!(
        page.contains("tasks"),
        "the delete page does not state what happens to tasks"
    );
    let (status, _, _) = t
        .post_form(
            &format!("/contacts/{contact}/delete"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            "name=Ada%20Lovelace",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let tasks: i64 =
        t.db.call(|c| c.query_row("SELECT count(*) FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
    assert_eq!(
        tasks, 0,
        "contact deletion did not apply its stated task rule"
    );
}

#[test]
fn an_h3_database_upgrades_to_tasks_with_its_data() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..3]).unwrap();
    c.execute("INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('Ada','manual',1,1)", []).unwrap();
    c.execute("INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at) VALUES (1,'Kept',100,'USD',1,1024.0,1,1)", []).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version as usize, db::MIGRATIONS.len());
    for table in ["tasks", "settings"] {
        let n: i64 = c
            .query_row(
                &format!("SELECT count(*) FROM sqlite_schema WHERE name='{table}'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{table}");
    }
    assert_eq!(
        c.query_row("SELECT count(*) FROM contacts", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        c.query_row("SELECT count(*) FROM deals", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    let sql: String = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'tasks'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sql.contains("AUTOINCREMENT"), "task ids can be reused");
    let tz: String = c
        .query_row(
            "SELECT value FROM settings WHERE key = 'time_zone'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!tz.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_hold_the_time_zone() {
    let t = setup().await;
    let admin = t.person("admin");
    let (status, _, page) = t.get("/settings", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Time zone"));
    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=America%2FNew_York",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let saved: String =
        t.db.call(|c| {
            c.query_row(
                "SELECT value FROM settings WHERE key = 'time_zone'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(saved, "America/New_York");
    let (status, _, _) = t
        .post_form(
            "/settings",
            &admin,
            Some(ISS),
            Some("same-origin"),
            "time_zone=Not%2FAZone",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let still: String =
        t.db.call(|c| {
            c.query_row(
                "SELECT value FROM settings WHERE key = 'time_zone'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(still, "America/New_York");
    let member = t.person("member");
    let (status, _, _) = t.get("/settings", Some(&member)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, _, contacts) = t.get("/contacts", Some(&member)).await;
    assert!(
        !contacts.contains("href=\"/settings\""),
        "a member is offered a settings page they cannot open"
    );
    let (status, _, _) = t
        .post_form(
            "/settings",
            &member,
            Some(ISS),
            Some("same-origin"),
            "time_zone=America%2FNew_York",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ---- H5: the workflow engine. A fake clock (`now` passed in) drives every timed test. ----

use highwest::engine;

const T0: i64 = 1_900_000_000_000;
const MIN_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const ADMIN: &str = "person:admin@example.com";

impl T {
    async fn api_post(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::post(path)
            .header("x-tent-identity", token)
            .header(header::ORIGIN, ISS)
            .header("sec-fetch-site", "same-origin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, _, body) = self.send(req).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn api_get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        let (status, _, body) = self.get(path, Some(token)).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn sql_i64(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.db
            .call(move |c| c.query_row(&sql, [], |r| r.get(0)))
            .await
            .unwrap()
    }

    async fn sql(&self, sql: &str) {
        let sql = sql.to_owned();
        self.db.call(move |c| c.execute_batch(&sql)).await.unwrap();
    }

    /// Runs scheduler passes at `now` until nothing is due; returns the steps taken.
    async fn drain(&self, now: i64) -> usize {
        let mut total = 0;
        loop {
            let n = self.db.call(move |c| engine::tick(c, now)).await.unwrap();
            if n == 0 {
                return total;
            }
            total += n;
        }
    }

    async fn live_workflow(&self, def: Value) -> i64 {
        self.db
            .call(move |c| {
                let (id, problems) = engine::create(c, "Test", &def, ADMIN, T0)?;
                assert!(problems.is_empty(), "{problems:?}");
                assert!(matches!(
                    engine::publish(c, id, ADMIN, T0)?,
                    engine::Published::Yes(_)
                ));
                assert!(matches!(
                    engine::switch(c, id, true, ADMIN, T0)?,
                    engine::Switched::Yes
                ));
                Ok(id)
            })
            .await
            .unwrap()
    }

    async fn contact_at(&self, email: &str, actor: &str, now: i64) -> i64 {
        let (email, actor) = (email.to_owned(), actor.to_owned());
        self.db
            .call(move |c| {
                let n = db::NewContact {
                    first_name: "Ada".into(),
                    last_name: String::new(),
                    email: Some(email),
                    phone: None,
                    company: String::new(),
                };
                match db::add_contact(c, &n, "member@example.com", &actor, now)? {
                    db::Added::Yes(id) => Ok(id),
                    _ => panic!("duplicate contact"),
                }
            })
            .await
            .unwrap()
    }

    async fn tag_at(&self, contact: i64, tag: &str, actor: &str, now: i64) {
        let (tag, actor) = (tag.to_owned(), actor.to_owned());
        self.db
            .call(move |c| db::tag_contact(c, contact, &tag, true, &actor, now))
            .await
            .unwrap();
    }

    async fn tags(&self, contact: i64) -> Vec<String> {
        self.db
            .call(move |c| {
                let mut st =
                    c.prepare("SELECT tag FROM contact_tags WHERE contact_id = ?1 ORDER BY tag")?;
                st.query_map([contact], |r| r.get(0))?.collect()
            })
            .await
            .unwrap()
    }
}

fn tagger(when: &str, then: &str) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": when }], "start": "a",
            "nodes": { "a": { "type": "add_tag", "tag": then, "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_roles_come_from_the_statement_on_every_request() {
    let t = setup().await;
    let def = tagger("lead", "hot");
    let (viewer, member, admin) = (t.person("viewer"), t.person("member"), t.person("admin"));

    let (status, list) = t.api_get("/api/workflows", &viewer).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = list["workflows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Booking reminder",
            "Deal won",
            "New form lead",
            "Quiet deal",
            "Review request",
            "Text back missed calls"
        ]
    );

    let create = json!({ "name": "Hot leads", "definition": def });
    let (status, body) = t.api_post("/api/workflows", &viewer, create.clone()).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_allowed"))
    );
    let (status, body) = t.api_post("/api/workflows", &member, create).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_i64().unwrap();
    assert_eq!(body["problems"], json!([]));

    let draft = json!({ "definition": tagger("lead", "warm") });
    assert_eq!(
        t.api_post(
            &format!("/api/workflows/{id}/draft"),
            &viewer,
            draft.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/draft"), &member, draft)
            .await
            .0,
        StatusCode::OK
    );
    for action in ["publish", "on", "off"] {
        let path = format!("/api/workflows/{id}/{action}");
        assert_eq!(
            t.api_post(&path, &viewer, json!({})).await.0,
            StatusCode::FORBIDDEN,
            "{action}"
        );
        assert_eq!(
            t.api_post(&path, &member, json!({})).await.0,
            StatusCode::FORBIDDEN,
            "{action}"
        );
    }
    let (status, body) = t
        .api_post(&format!("/api/workflows/{id}/on"), &admin, json!({}))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("not_published"))
    );
    let (status, body) = t
        .api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
        .await;
    assert_eq!(
        (status, body["version"].as_i64()),
        (StatusCode::OK, Some(1))
    );
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/on"), &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );

    let (status, view) = t.api_get(&format!("/api/workflows/{id}"), &viewer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (view["state"].as_str(), view["live"]["version"].as_i64()),
        (Some("on"), Some(1))
    );
    assert_eq!(view["draftChangedBy"], "person:member@example.com");
    assert_eq!(view["live"]["definition"]["nodes"]["a"]["tag"], "warm");
    assert_eq!(
        t.api_get(&format!("/api/workflows/{id}/runs"), &viewer)
            .await
            .0,
        StatusCode::OK
    );

    // Not a person statement, or not from HighWest's own page: refused before any role check.
    let (status, _, _) = t
        .get("/api/workflows", Some(&t.agent("wf-agent", "member")))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = t
        .post_form(
            &format!("/api/workflows/{id}/off"),
            &admin,
            Some("https://evil.example"),
            Some("cross-site"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = t
        .post_form(
            &format!("/api/workflows/{id}/off"),
            &admin,
            Some(ISS),
            Some("same-site"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        t.api_get(&format!("/api/workflows/{id}"), &viewer).await.1["state"],
        "on"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_validator_marks_each_step_and_publishing_needs_none() {
    let t = setup().await;
    let check = |def: Value| {
        let t = &t;
        async move {
            t.db.call(move |c| engine::validate(c, &def))
                .await
                .unwrap()
                .into_iter()
                .map(|(node, msg)| format!("{node}: {msg}"))
                .collect::<Vec<_>>()
        }
    };
    let base = |nodes: Value| json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": nodes });
    let tag = |next: Value| json!({ "type": "add_tag", "tag": "x", "next": next });

    assert_eq!(
        check(base(json!({ "a": tag(json!("b")), "b": tag(Value::Null) }))).await,
        Vec::<String>::new()
    );
    assert_eq!(
        check(base(json!({ "a": tag(json!("b")), "b": tag(json!("a")) }))).await,
        ["a: The first step can't follow another step."]
    );
    let cycle = check(base(
        json!({ "a": tag(Value::Null), "b": tag(json!("c")), "c": tag(json!("b")) }),
    ))
    .await;
    assert!(
        cycle.contains(&"b: Nothing leads to this step.".to_owned()),
        "{cycle:?}"
    );
    let rejoin = json!({ "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "c" },
                         "b": tag(json!("d")), "c": tag(json!("d")), "d": tag(Value::Null) });
    assert_eq!(
        check(base(rejoin)).await,
        ["d: Only one step can lead here."]
    );
    assert_eq!(
        check(base(json!({ "a": tag(json!("zz")) }))).await,
        ["a: This step leads to a step that doesn't exist."]
    );
    let many: serde_json::Map<String, Value> = (0..51)
        .map(|i| {
            (
                format!("n{i}"),
                tag(if i < 50 {
                    json!(format!("n{}", i + 1))
                } else {
                    Value::Null
                }),
            )
        })
        .collect();
    let mut big = base(Value::Object(many));
    big["start"] = json!("n0");
    assert_eq!(check(big).await, [": Keep a workflow to 50 steps."]);

    let send = json!({ "a": { "type": "send_email", "subject": "Hi", "body": "Hi", "next": "b" },
                       "b": { "type": "send_text", "body": "Hi", "next": "c" },
                       "c": { "type": "wait", "reply": { "days": 1 }, "replied": null, "next": "d" },
                       "d": { "type": "notify", "next": null } });
    let mut got = check(base(send)).await;
    got.sort();
    assert_eq!(
        got,
        [
            "a: Connect email first.",
            "b: Connect texts first.",
            "c: Connect email or texts first.",
            "d: This step isn't available yet."
        ]
    );
    let triggers = json!({ "v": 1, "triggers": [{ "type": "contact_replied" }, { "type": "deal_moved", "stageId": 999 }, { "type": "form_submitted", "formId": 1 }, { "type": "nope" }],
                           "start": "a", "nodes": { "a": { "type": "wait", "for": { "seconds": 5 }, "next": null } } });
    assert_eq!(
        check(triggers).await,
        [
            "trigger: Connect email or texts first.",
            "trigger: Pick a stage.",
            "trigger: That form doesn't exist.",
            "trigger: Pick a trigger.",
            "a: Wait between a minute and a year."
        ]
    );

    // The starters ship as drafts; those that send cannot be published until their channel is connected.
    let admin = t.person("admin");
    let (_, list) = t.api_get("/api/workflows", &admin).await;
    for w in list["workflows"].as_array().unwrap() {
        let id = w["id"].as_i64().unwrap();
        assert_eq!(w["state"], "off");
        let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &admin).await;
        let (status, body) = t
            .api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
            .await;
        if w["name"] == "Quiet deal" {
            assert_eq!(view["problems"], json!([]), "{view}");
            assert_eq!(status, StatusCode::OK);
        } else {
            // The reminder waits first and sends second; a missed call cannot even trigger
            // before texts are connected.
            let (node, first) = match w["name"].as_str() {
                Some("Booking reminder") => ("b", "Connect email first."),
                Some("Review request") => ("c", "Connect texts first."),
                Some("Text back missed calls") => ("trigger", "Connect texts first."),
                _ => ("a", "Connect email first."),
            };
            assert_eq!(
                view["problems"][0],
                json!({ "node": node, "message": first }),
                "{view}"
            );
            assert_eq!(
                (status, body["error"].as_str()),
                (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid"))
            );
            assert_eq!(body["problems"], view["problems"]);
        }
    }
    // An invalid draft still saves, so nothing typed is lost, but publishing is refused.
    let (status, body) = t
        .api_post(
            "/api/workflows/1/draft",
            &t.person("member"),
            json!({ "definition": { "v": 1 } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["problems"][0]["message"], "Pick a trigger.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_three_day_wait_survives_a_restart_and_runs_exactly_once() {
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    let t = setup_at(path.clone(), key.clone()).await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "lead" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 3 }, "next": "b" },
            "b": { "type": "add_note", "body": "Three days on", "next": null } } }))
        .await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(id, "lead", ADMIN, T0).await;
    assert_eq!(t.drain(T0).await, 1);
    assert_eq!(t.sql_i64("SELECT due_at FROM runs").await, T0 + 3 * DAY_MS);
    t.db.close().await;
    drop(t);

    let t = setup_at(path, key).await;
    assert_eq!(t.drain(T0 + 3 * DAY_MS - 1).await, 0, "not due yet");
    assert_eq!(
        t.drain(T0 + 3 * DAY_MS + 5 * MIN_MS).await,
        2,
        "the wait ends, then the note"
    );
    for later in [T0 + 4 * DAY_MS, T0 + 30 * DAY_MS] {
        assert_eq!(t.drain(later).await, 0);
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM notes WHERE body = 'Three days on'")
            .await,
        1
    );
    let (_, runs) = t
        .api_get(&format!("/api/workflows/{wf}/runs"), &t.person("viewer"))
        .await;
    let run = &runs["runs"][0];
    assert_eq!(
        (run["state"].as_str(), run["endReason"].as_str()),
        (Some("done"), Some("finished"))
    );
    assert_eq!(run["steps"][0]["node"], "a");
    assert_eq!(
        run["steps"][0]["lateMs"],
        5 * MIN_MS,
        "how late the wait ended is recorded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redelivered_event_starts_nothing() {
    let t = setup().await;
    t.live_workflow(tagger("lead", "hot")).await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(id, "lead", ADMIN, T0).await;
    // The first run has finished, so re-entry cannot be what stops a second one.
    t.drain(T0).await;
    let event = t
        .sql_i64(
            "SELECT id FROM events WHERE type = 'tag_added' AND actor = 'person:admin@example.com'",
        )
        .await;
    for _ in 0..3 {
        t.db.call(move |c| engine::start_runs(c, event, T0 + 1))
            .await
            .unwrap();
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_never_starts_itself_and_chains_stop_four_deep() {
    let t = setup().await;
    // Re-entry on, so only the self rule can stop the loop: remove the tag, then add it back.
    let me = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "loop" }], "start": "a", "nodes": {
            "a": { "type": "remove_tag", "tag": "loop", "next": "b" },
            "b": { "type": "add_tag", "tag": "loop", "next": null } } }))
        .await;
    t.sql(&format!(
        "UPDATE workflows SET settings = '{{\"reentry\":true}}' WHERE id = {me}"
    ))
    .await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(id, "loop", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {me}"
        ))
        .await,
        1
    );
    assert_eq!(t.tags(id).await, ["loop"]);

    let mut chain = Vec::new();
    for i in 1..=5 {
        chain.push(
            t.live_workflow(tagger(&format!("t{i}"), &format!("t{}", i + 1)))
                .await,
        );
    }
    let id = t.contact_at("bo@example.com", ADMIN, T0).await;
    t.tag_at(id, "t1", ADMIN, T0).await;
    t.drain(T0).await;
    for (i, wf) in chain.iter().enumerate() {
        let runs = t
            .sql_i64(&format!(
                "SELECT count(*) FROM runs WHERE workflow_id = {wf} AND state != 'refused'"
            ))
            .await;
        assert_eq!(
            runs,
            if i < 4 { 1 } else { 0 },
            "workflow {} in the chain",
            i + 1
        );
    }
    assert_eq!(t.tags(id).await, ["t1", "t2", "t3", "t4", "t5"]);
    assert_eq!(t.sql_i64("SELECT max(depth) FROM events").await, 4);
    let logged = t
        .sql_i64(&format!("SELECT count(*) FROM runs WHERE workflow_id = {} AND state = 'refused' AND end_reason = 'too many workflows in a row'", chain[4]))
        .await;
    assert_eq!(logged, 1);
}

/// Each takes the other's tag off and puts its own on, and lets people in again: nothing but the
/// depth ends it, across waits and other people's runs too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workflows_that_start_each_other_by_tags_stop_and_say_so() {
    let t = setup().await;
    let mut both = Vec::new();
    for (on, next) in [("ping", "pong"), ("pong", "ping")] {
        let id = t
            .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": on }], "start": "a", "nodes": {
                "a": { "type": "wait", "for": { "minutes": 1 }, "next": "b" },
                "b": { "type": "remove_tag", "tag": on, "next": "c" },
                "c": { "type": "add_tag", "tag": next, "next": null } } }))
            .await;
        t.db.call(move |c| engine::set_switch(c, id, "reentry", true, ADMIN, T0).map(drop))
            .await
            .unwrap();
        both.push(id);
    }
    let count = |id: i64, refused: &str| {
        format!("SELECT count(*) FROM runs WHERE workflow_id = {id} AND state {refused} 'refused'")
    };
    for round in 1..=2 {
        let start = T0 + round * DAY_MS;
        let id = t
            .contact_at(&format!("p{round}@example.com"), ADMIN, start)
            .await;
        t.tag_at(id, "ping", ADMIN, start).await;
        for minute in 0..30 {
            t.drain(start + minute * MIN_MS).await;
        }
        for flow in &both {
            assert_eq!(t.sql_i64(&count(*flow, "!=")).await, 2 * round);
        }
        assert_eq!(t.sql_i64(&count(both[0], "=")).await, round);
        assert_eq!(t.sql_i64(&count(both[1], "=")).await, 0);
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_most_500_runs_an_hour_and_5000_active() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    t.db.call(move |c| {
        for i in 0..501 {
            let n = db::NewContact {
                first_name: format!("P{i}"),
                last_name: String::new(),
                email: Some(format!("p{i}@example.com")),
                phone: None,
                company: String::new(),
            };
            db::add_contact(c, &n, "", ADMIN, T0 + i)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'running'")
            .await,
        500
    );
    // The refused start is kept, so run history can say why it never ran.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'refused' AND end_reason = 'paused: too many runs this hour' AND due_at IS NULL")
            .await,
        1
    );
    let (_, page) = t
        .api_get(
            &format!("/api/workflows/{wf}/runs?state=refused"),
            &t.person("viewer"),
        )
        .await;
    assert_eq!(
        page["runs"][0]["endReason"],
        "paused: too many runs this hour"
    );
    // An hour later the window has moved on.
    t.contact_at("later@example.com", ADMIN, T0 + 60 * MIN_MS + 1)
        .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'running'")
            .await,
        501
    );

    // 5,000 runs in all, the rest started long ago in two other workflows: the next start is
    // refused anyway.
    for _ in 0..2 {
        t.live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    }
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4499)
         INSERT INTO events (type, contact_id, data, actor, cause, created_at) SELECT 'bulk', 1, '{{}}', 'system', 'system', 0 FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at)
           SELECT w.id, w.live_version_id, 1, e.id, 'system', 'waiting', 'a', {T0} + {DAY_MS} * 9, 0
           FROM events e JOIN workflows w ON w.id = {wf} + 1 + e.id % 2 WHERE e.type = 'bulk';"
    ))
    .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
            .await,
        5000
    );
    t.contact_at("full@example.com", ADMIN, T0 + 3 * 60 * MIN_MS)
        .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
            .await,
        5000
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'refused' AND end_reason = 'too many runs active'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publishing_keeps_runs_on_their_version_and_turning_off_ends_waiting_runs() {
    let t = setup().await;
    let wait_then_tag = |then: &str| {
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": "b" },
            "b": { "type": "add_tag", "tag": then, "next": null } } })
    };
    let wf = t.live_workflow(wait_then_tag("v1")).await;
    let first = t.contact_at("a@example.com", ADMIN, T0).await;
    t.tag_at(first, "go", ADMIN, T0).await;
    t.drain(T0).await;
    t.db.call(move |c| {
        engine::save_draft(c, wf, None, &wait_then_tag("v2"), ADMIN, T0)?;
        assert!(matches!(
            engine::publish(c, wf, ADMIN, T0)?,
            engine::Published::Yes(2)
        ));
        Ok(())
    })
    .await
    .unwrap();
    let second = t.contact_at("b@example.com", ADMIN, T0).await;
    t.tag_at(second, "go", ADMIN, T0).await;
    t.drain(T0).await;
    t.drain(T0 + DAY_MS).await;
    assert_eq!(
        t.tags(first).await,
        ["go", "v1"],
        "the first run stayed on version 1"
    );
    assert_eq!(t.tags(second).await, ["go", "v2"]);
    let edit =
        t.db.call(|c| c.execute("UPDATE workflow_versions SET definition = '{}'", []))
            .await;
    assert!(edit.is_err(), "a published version never changes");

    let third = t.contact_at("c@example.com", ADMIN, T0 + DAY_MS).await;
    t.tag_at(third, "go", ADMIN, T0 + DAY_MS).await;
    t.drain(T0 + DAY_MS).await;
    let wake =
        t.db.call(move |c| engine::next_wake(c, T0 + DAY_MS))
            .await
            .unwrap();
    assert_eq!(wake, Some(T0 + 2 * DAY_MS));
    t.db.call(move |c| engine::switch(c, wf, false, ADMIN, T0 + DAY_MS))
        .await
        .unwrap();
    let (state, reason): (String, String) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT state, end_reason FROM runs WHERE contact_id = ?1",
                [third],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!((state.as_str(), reason.as_str()), ("stopped", "turned off"));
    assert_eq!(t.drain(T0 + 3 * DAY_MS).await, 0);
    assert_eq!(t.tags(third).await, ["go"]);
    assert_eq!(
        t.db.call(move |c| engine::next_wake(c, T0 + DAY_MS))
            .await
            .unwrap(),
        None
    );
    // Off means no new runs either.
    let fourth = t.contact_at("d@example.com", ADMIN, T0 + DAY_MS).await;
    t.tag_at(fourth, "go", ADMIN, T0 + DAY_MS).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE contact_id = {fourth}"
        ))
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_or_form_cause_is_kept_two_workflows_deep() {
    let t = setup().await;
    let first = t.live_workflow(tagger("lead", "hot")).await;
    let second = t.live_workflow(tagger("hot", "vip")).await;
    let from_form = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "form_submitted" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "hot", "next": null } } }),
        )
        .await;
    let agent = "agent:a1:max@example.com";
    let by_agent = t.contact_at("agent@example.com", agent, T0).await;
    t.tag_at(by_agent, "lead", agent, T0).await;
    let by_form = t.contact_at("form@example.com", "form:1", T0).await;
    t.db.call(move |c| {
        db::event(
            c,
            "form_submitted",
            by_form,
            None,
            "{\"formId\":1}".into(),
            &db::Origin::of("form:1"),
            T0,
        )
    })
    .await
    .unwrap();
    let by_person = t.contact_at("person@example.com", ADMIN, T0).await;
    t.tag_at(by_person, "lead", ADMIN, T0).await;
    t.drain(T0).await;

    let cause = |workflow: i64, contact: i64| {
        let t = &t;
        async move {
            t.db.call(move |c| {
                c.query_row(
                    "SELECT cause FROM runs WHERE workflow_id = ?1 AND contact_id = ?2",
                    [workflow, contact],
                    |r| r.get::<_, String>(0),
                )
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(cause(first, by_agent).await, "agent");
    assert_eq!(cause(second, by_agent).await, "agent", "two workflows deep");
    assert_eq!(cause(from_form, by_form).await, "form");
    assert_eq!(cause(second, by_form).await, "form", "two workflows deep");
    assert_eq!(cause(second, by_person).await, "person");
    for (contact, want) in [(by_agent, "agent"), (by_form, "form")] {
        let causes =
            t.db.call(move |c| {
                let mut st =
                    c.prepare("SELECT DISTINCT cause FROM events WHERE contact_id = ?1")?;
                st.query_map([contact], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap();
        assert_eq!(causes, [want], "no event in the chain became a person's");
        assert_eq!(
            t.tags(contact).await.last().map(String::as_str),
            Some("vip")
        );
    }
    let vip: (String, i64, i64) = t
        .db
        .call(move |c| c.query_row("SELECT actor, depth, cause_run_id IS NOT NULL FROM events WHERE contact_id = ?1 AND data = '{\"tag\":\"vip\"}'", [by_agent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))
        .await
        .unwrap();
    assert_eq!(vip, (format!("workflow:{second}"), 2, 1));
}

/// Installs a published, switched-on version without the validator, as a later build
/// with sending could, to prove the engine itself never sends.
async fn force_live(t: &T, def: Value) -> i64 {
    t.db.call(move |c| {
        let (id, _) = engine::create(c, "Forced", &def, ADMIN, T0)?;
        c.execute("INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at) VALUES (?1, 1, ?2, ?3, ?4)", params![id, def.to_string(), ADMIN, T0])?;
        c.execute("UPDATE workflows SET live_version_id = last_insert_rowid(), state = 'on' WHERE id = ?1", [id])?;
        Ok(id)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opt_outs_apply_before_a_send_step_and_nothing_is_ever_sent() {
    let t = setup().await;
    let wf = force_live(
        &t,
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Hi", "body": "Hi", "next": "b" },
        "b": { "type": "send_text", "body": "Hi", "next": "c" },
        "c": { "type": "add_tag", "tag": "after", "next": null } } }),
    )
    .await;
    let out = t.contact_at("out@example.com", ADMIN, T0).await;
    let open = t.contact_at("open@example.com", ADMIN, T0).await;
    t.sql("INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'out@example.com', 'out', 'unsubscribe', 1, 1)").await;
    t.tag_at(out, "go", "agent:a1:max@example.com", T0).await;
    t.tag_at(open, "go", ADMIN, T0).await;
    t.drain(T0).await;

    let steps = |contact: i64| {
        let t = &t;
        async move {
            t.db.call(move |c| {
                let mut st = c.prepare("SELECT s.node_id || ' ' || s.state || ' ' || coalesce(s.result, '') FROM run_steps s JOIN runs r ON r.id = s.run_id WHERE r.contact_id = ?1 ORDER BY s.node_id")?;
                st.query_map([contact], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(
        steps(out).await,
        [
            "a skipped Opted out",
            "b skipped No phone number",
            "c done "
        ]
    );
    assert_eq!(t.tags(out).await, ["after", "go"]);
    // Not opted out, but no email connected (only a forced version gets here): skipped, never sent.
    assert_eq!(
        steps(open).await,
        [
            "a skipped Email isn't connected",
            "b skipped No phone number",
            "c done "
        ]
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
    let _ = wf;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_marker_pauses_timers_until_an_admin_resumes() {
    let t = setup().await;
    let marker = t.path.with_file_name(".restored-at");
    t.live_workflow(tagger("lead", "hot")).await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    std::fs::write(&marker, "2026-12-01T10:00:00Z").unwrap();
    let m = marker.clone();
    t.db.call(move |c| engine::pause_if_restored(c, &m, T0))
        .await
        .unwrap();
    t.tag_at(id, "lead", ADMIN, T0).await;
    assert_eq!(t.drain(T0 + DAY_MS).await, 0, "nothing runs while paused");
    assert_eq!(t.tags(id).await, ["lead"]);
    let (_, _, wake) = t
        .get("/_bw/wake-at", Some(&t.platform("paused-wake", "wake-at")))
        .await;
    assert_eq!(wake, r#"{"at":null}"#);

    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(today.contains("Workflows are paused because this app was restored."));
    assert!(today.contains("action=\"/workflows/resume\""));
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(today.contains("Workflows are paused"));
    assert!(
        !today.contains("/workflows/resume"),
        "only an admin can resume"
    );
    let (status, _, _) = t
        .post_form(
            "/workflows/resume",
            &t.person("member"),
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = t.get("/workflows/resume", Some(&t.person("admin"))).await;
    assert_eq!(
        status,
        StatusCode::METHOD_NOT_ALLOWED,
        "a GET never resumes"
    );
    assert!(marker.exists());

    let (status, h, _) = t
        .post_form(
            "/workflows/resume",
            &t.person("admin"),
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/today");
    assert!(!marker.exists(), "the marker is cleared");
    assert_eq!(t.drain(T0 + DAY_MS).await, 1);
    assert_eq!(t.tags(id).await, ["hot", "lead"]);
    let (_, _, today) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(!today.contains("Workflows are paused"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_at_answers_the_earliest_due_run_and_only_to_the_platform() {
    let t = setup().await;
    let ask = |jti: &str| {
        let tok = t.platform(jti, "wake-at");
        let t = &t;
        async move {
            let (status, _, body) = t.get("/_bw/wake-at", Some(&tok)).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.len() <= 1024);
            serde_json::from_str::<Value>(&body).unwrap()["at"].clone()
        }
    };
    assert_eq!(ask("w1").await, Value::Null, "nothing scheduled");
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "lead" }], "start": "a", "nodes": {
        "a": { "type": "wait", "for": { "days": 3 }, "next": null } } }))
        .await;
    let now = highwest::now_ms();
    let id = t.contact_at("ada@example.com", ADMIN, now).await;
    t.tag_at(id, "lead", ADMIN, now).await;
    let at = ask("w2").await;
    let at = at
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    assert!(
        (now..=highwest::now_ms()).contains(&at),
        "a step due now answers now"
    );
    t.drain(now).await;
    let at = ask("w3").await;
    assert_eq!(
        at.as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond(),
        now + 3 * DAY_MS
    );
    // A step overdue (the app slept through it) still answers now, never a past time.
    t.sql(&format!("UPDATE runs SET due_at = {}", now - DAY_MS))
        .await;
    let at = ask("w4")
        .await
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    assert!(at >= now);

    for (who, tok) in [
        ("person", t.person("admin")),
        ("agent", t.agent("w5", "member")),
        ("platform for something else", t.platform("w6", "other")),
        ("no statement", String::new()),
    ] {
        let (status, _, body) = t
            .get("/_bw/wake-at", (!tok.is_empty()).then_some(tok.as_str()))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{who}");
        assert!(!body.contains("\"at\""), "{who}");
    }
    let replay = t.platform("w7", "wake-at");
    assert_eq!(t.get("/_bw/wake-at", Some(&replay)).await.0, StatusCode::OK);
    assert_eq!(
        t.get("/_bw/wake-at", Some(&replay)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_is_applied_once_whatever_point_it_crashes_at() {
    let t = setup().await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
            "a": { "type": "add_note", "body": "One note", "next": "b" },
            "b": { "type": "add_task", "title": "One task", "dueInDays": 2, "next": "c" },
            "c": { "type": "move_deal", "stageId": 2, "next": null } } }))
        .await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.db.call(move |c| {
        let n = db::NewDeal {
            contact_id: id,
            title: "Roof".into(),
            value_cents: 0,
            currency: "USD".into(),
            stage_id: 1,
            owner_email: None,
        };
        db::add_deal(c, &n, ADMIN, T0).map(|_| ())
    })
    .await
    .unwrap();
    t.tag_at(id, "go", ADMIN, T0).await;
    let counts = || {
        let t = &t;
        async move {
            (
                t.sql_i64("SELECT count(*) FROM notes WHERE body = 'One note'")
                    .await,
                t.sql_i64("SELECT count(*) FROM tasks WHERE title = 'One task'")
                    .await,
                t.sql_i64("SELECT count(*) FROM deals WHERE stage_id = 2")
                    .await,
                t.sql_i64("SELECT count(*) FROM run_steps").await,
            )
        }
    };
    // A crash is a transaction that never commits: each point fails once, changes nothing,
    // and the step is retried a minute later.
    let mut now = T0;
    for (point, after) in [
        ("AFTER INSERT ON notes", (0, 0, 0, 0)),
        ("BEFORE INSERT ON run_steps", (0, 0, 0, 0)),
        ("AFTER UPDATE OF node_id ON runs", (0, 0, 0, 0)),
        ("AFTER INSERT ON tasks", (1, 0, 0, 1)),
        ("AFTER UPDATE OF stage_id ON deals", (1, 1, 0, 2)),
        (
            "AFTER INSERT ON events WHEN NEW.type = 'deal_moved'",
            (1, 1, 0, 2),
        ),
    ] {
        t.sql(&format!(
            "CREATE TEMP TRIGGER crash {point} BEGIN SELECT RAISE(ABORT, 'crash'); END;"
        ))
        .await;
        t.drain(now).await;
        assert_eq!(counts().await, after, "crash {point}");
        t.sql("DROP TRIGGER temp.crash").await;
        now += MIN_MS;
        // Each crash used an attempt; start the next one fresh, a minute later.
        t.sql("UPDATE runs SET attempt = 0").await;
    }
    t.drain(now).await;
    assert_eq!(counts().await, (1, 1, 1, 3));
    let due: String =
        t.db.call(|c| c.query_row("SELECT due_date FROM tasks", [], |r| r.get(0)))
            .await
            .unwrap();
    assert_eq!(due, "2030-03-19", "two days after the fake clock's date");

    // Retrying a node already recorded only follows its outcome again; nothing is redone.
    t.sql(&format!("UPDATE runs SET node_id = 'a', state = 'running', due_at = {now}, ended_at = NULL, end_reason = NULL")).await;
    t.drain(now).await;
    assert_eq!(counts().await, (1, 1, 1, 3));
    let run = t
        .sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf} AND state = 'done'"
        ))
        .await;
    assert_eq!(run, 1);

    // A step that keeps failing ends the run as failed after three attempts.
    t.sql(&format!("CREATE TEMP TRIGGER crash BEFORE INSERT ON run_steps WHEN NEW.state != 'failed' BEGIN SELECT RAISE(ABORT, 'crash'); END; UPDATE runs SET node_id = 'a', state = 'running', due_at = {now}, ended_at = NULL, end_reason = NULL; DELETE FROM run_steps;")).await;
    for i in 0..3 {
        t.drain(now + i * MIN_MS).await;
    }
    let ended: (String, String) =
        t.db.call(|c| {
            c.query_row("SELECT state, end_reason FROM runs", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
        })
        .await
        .unwrap();
    assert_eq!(
        (ended.0.as_str(), ended.1.as_str()),
        ("failed", "step error")
    );
    // The history says which step failed, in plain words.
    let failed: (String, String, String) =
        t.db.call(|c| {
            c.query_row(
                "SELECT node_id, result, error_code FROM run_steps WHERE state = 'failed'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(
        failed,
        (
            "a".into(),
            "This step could not run".into(),
            "step_error".into()
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_until_a_time_of_day_on_the_business_clock_and_if_takes_one_branch() {
    let t = setup().await;
    t.sql("UPDATE settings SET value = 'America/New_York' WHERE key = 'time_zone'")
        .await;
    t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "wait", "until": "09:00", "next": "b" },
        "b": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "paid" }, { "field": "owner", "op": "is", "value": "Member@Example.com" }] }, "yes": "c", "no": "d" },
        "c": { "type": "add_tag", "tag": "yes", "next": null },
        "d": { "type": "stop" } } }))
        .await;
    // 2026-03-07 15:00 UTC is 10:00 in New York; the next 09:00 is after the clocks change.
    let start = 1_772_895_600_000;
    let paid = t.contact_at("paid@example.com", ADMIN, start).await;
    let plain = t.contact_at("plain@example.com", ADMIN, start).await;
    t.tag_at(paid, "paid", ADMIN, start).await;
    t.tag_at(paid, "go", ADMIN, start).await;
    t.tag_at(plain, "go", ADMIN, start).await;
    t.drain(start).await;
    assert_eq!(
        t.sql_i64("SELECT DISTINCT due_at FROM runs").await,
        1_772_974_800_000,
        "13:00 UTC on 8 March"
    );
    t.drain(1_772_974_800_000).await;
    assert_eq!(t.tags(paid).await, ["go", "paid", "yes"]);
    assert_eq!(t.tags(plain).await, ["go"]);
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM runs WHERE state = 'done' AND end_reason = 'stopped by a step'"
        )
        .await,
        1
    );
}

/// A length is time that passes; a time of day is what the clock on the wall says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_cross_both_clock_changes() {
    // New York: the clocks go forward at 07:00 universal on 10 March 2030 and back at 06:00 on
    // 3 November. Each starts at 20:00 the evening before.
    for (eve, seven, gap) in [
        // 07:00 is ten hours on, and 02:30 doesn't come: 03:30 it is.
        (1_899_334_800_000_i64, 10 * 60, 6 * 60 + 30),
        // 07:00 is twelve hours on, and 02:30 comes once, after the second 01:30.
        (1_919_894_400_000, 12 * 60, 7 * 60 + 30),
    ] {
        let t = setup().await;
        t.sql("UPDATE settings SET value = 'America/New_York' WHERE key = 'time_zone'")
            .await;
        for (wait, minutes) in [
            (json!({ "for": { "days": 1 } }), 24 * 60),
            (json!({ "for": { "hours": 8 } }), 8 * 60),
            (json!({ "until": "07:00" }), seven),
            (json!({ "until": "02:30" }), gap),
            (
                json!({ "until": "02:30", "days": ["sun"], "windowEnd": "04:00" }),
                gap,
            ),
        ] {
            let mut n = wait.clone();
            n["type"] = "wait".into();
            n["next"] = "b".into();
            let id = t
                .live_workflow(json!({ "v": 2, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
                    "a": n, "b": { "type": "stop" } } }))
                .await;
            let contact = t
                .contact_at(&format!("p{id}@example.com"), ADMIN, eve)
                .await;
            t.db.call(move |c| engine::start_by_hand(c, id, contact, ADMIN, eve).map(drop))
                .await
                .unwrap();
            t.drain(eve).await;
            let left = "SELECT count(*) FROM runs WHERE state = 'waiting'";
            t.drain(eve + minutes * MIN_MS - 1).await;
            assert_eq!(t.sql_i64(left).await, 1, "early: {wait} from {eve}");
            t.drain(eve + minutes * MIN_MS).await;
            assert_eq!(t.sql_i64(left).await, 0, "late: {wait} from {eve}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_history_pages_newest_first_with_steps_and_filters() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "new", "next": "b" },
            "b": { "type": "wait", "for": { "hours": 1 }, "next": null } } }),
        )
        .await;
    for i in 0..51 {
        t.contact_at(&format!("p{i}@example.com"), ADMIN, T0).await;
    }
    // Contacts that arrive from unknown senders never start "Contact added" (review M2).
    t.db.call(|c| {
        db::event(
            c,
            "contact_added",
            1,
            None,
            "{\"source\":\"inbound\"}".into(),
            &db::Origin::of("provider"),
            T0,
        )
    })
    .await
    .unwrap();
    t.drain(T0).await;
    let viewer = t.person("viewer");
    let (status, page) = t
        .api_get(&format!("/api/workflows/{wf}/runs"), &viewer)
        .await;
    assert_eq!(status, StatusCode::OK);
    let runs = page["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 50);
    assert!(runs[0]["id"].as_i64() > runs[1]["id"].as_i64());
    let first = &runs[0];
    assert_eq!(
        (
            first["state"].as_str(),
            first["waitingFor"].as_str(),
            first["version"].as_i64()
        ),
        (Some("waiting"), Some("time"), Some(1))
    );
    assert_eq!(first["cause"], "person");
    assert_eq!(first["steps"][0]["node"], "a");
    assert_eq!(first["steps"][0]["state"], "done");
    assert_eq!(first["steps"][1]["state"], "waiting");
    let (_, rest) = t
        .api_get(
            &format!("/api/workflows/{wf}/runs?before={}", page["next"]),
            &viewer,
        )
        .await;
    assert_eq!(
        (rest["runs"].as_array().unwrap().len(), &rest["next"]),
        (1, &Value::Null)
    );
    let (_, done) = t
        .api_get(&format!("/api/workflows/{wf}/runs?state=done"), &viewer)
        .await;
    assert_eq!(done["runs"], json!([]));
    let (status, one) = t
        .api_get(&format!("/api/runs/{}", first["id"]), &viewer)
        .await;
    assert_eq!((status, &one["id"]), (StatusCode::OK, &first["id"]));
    assert_eq!(
        t.api_get("/api/runs/9999", &viewer).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.api_get("/api/workflows/9999/runs", &viewer).await.0,
        StatusCode::NOT_FOUND
    );
    // Deleting a contact takes its runs and their steps with it.
    let contact = one["contactId"].as_i64().unwrap();
    let deleted =
        t.db.call(move |c| db::delete_contact(c, contact, ADMIN, T0))
            .await
            .unwrap();
    assert!(deleted);
    let gone = t
        .api_get(&format!("/api/runs/{}", first["id"]), &viewer)
        .await;
    assert_eq!(gone.0, StatusCode::NOT_FOUND);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 50);
    assert_eq!(t.sql_i64("SELECT count(*) FROM run_steps").await, 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scheduler_runs_a_step_soon_after_a_page_post() {
    let t = setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "welcomed", "next": null } } }),
    )
    .await;
    let wake = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(AppState {
        db: t.db.clone(),
        statements: Statements::new(ISS.into(), AUD.into(), t.keys.url.clone()),
        origin: ISS.into(),
        log: false,
        restore_marker: t.path.with_file_name(".restored-at"),
        wake: wake.clone(),
        seal: highwest::email::SealKey::from_secret(TEST_SECRET),
        endpoints: closed_endpoints(),
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
        pending_texts: Default::default(),
        hooks: Default::default(),
        cx: offline_cx(),
        tests: Default::default(),
        stopped_at: Default::default(),
        voice: Default::default(),
        home_url: None,
        public_api: true,
        key_hashes: t.state.key_hashes.clone(),
        proxies: Default::default(),
        known: Default::default(),
        google: Default::default(),
    });
    let app = app(state);
    engine::spawn(t.db.clone(), wake, Vec::new(), Default::default());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let req = Request::post("/contacts")
        .header("x-tent-identity", t.person("member"))
        .header(header::ORIGIN, ISS)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("first_name=Ada&email=ada%40example.com"))
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
    let id = first_contact_id(&t).await;
    // Far sooner than the five minutes a scheduler nobody woke would sleep.
    eventually("the write did not wake the scheduler", async || {
        t.tags(id).await == ["welcomed"]
    })
    .await;
}

#[test]
fn an_h4_database_upgrades_to_workflows_with_its_data() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..5]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Ada', 'ada@example.com', 'manual', 1, 1);
         INSERT INTO deals (contact_id, title, stage_id, position, created_at, updated_at) VALUES (1, 'Roof', 2, 1024.0, 1, 1);
         INSERT INTO events (type, contact_id, deal_id, data, actor, cause, created_at) VALUES ('deal_moved', 1, 1, '{\"toStage\":2}', 'person:a@example.com', 'person', 1);
         INSERT INTO tasks (contact_id, title, due_date, created_by, created_at) VALUES (1, 'Call', '2026-12-10', 'person:a@example.com', 1);
         DELETE FROM events;",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        one("SELECT first_name || ' ' || email FROM contacts"),
        "Ada ada@example.com"
    );
    assert_eq!(one("SELECT title || ' ' || stage_id FROM deals"), "Roof 2");
    assert_eq!(
        one("SELECT title || ' ' || due_date FROM tasks"),
        "Call 2026-12-10"
    );
    assert_eq!(
        one("SELECT group_concat(name, ', ') FROM (SELECT name FROM workflows ORDER BY id)"),
        "New form lead, Deal won, Quiet deal, Booking reminder, Review request, Text back missed calls"
    );
    // The Quiet deal starter points at the Talking stage the H3 migration made.
    assert_eq!(
        one(
            "SELECT json_extract(draft, '$.triggers[0].stageId') || ',' || json_extract(draft, '$.nodes.b.when.all[0].value') FROM workflows WHERE name = 'Quiet deal'"
        ),
        "2,2"
    );
    // Ids are never reused: an event id deleted before the upgrade does not come back.
    c.execute("INSERT INTO events (type, contact_id, data, actor, cause, created_at) VALUES ('x', 1, '{}', 'system', 'system', 2)", []).unwrap();
    assert_eq!(
        c.query_row("SELECT max(id) FROM events", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    for table in ["workflows", "workflow_versions", "runs"] {
        let sql: String = c
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("AUTOINCREMENT"), "{table}");
    }
}

/// The cost of the scheduler with 10,000 waiting runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_workflow_pages() {
    let t = setup().await;
    let mut nodes = serde_json::Map::new();
    for i in 0..50 {
        let next = if i == 49 {
            Value::Null
        } else {
            format!("n{}", i + 1).into()
        };
        nodes.insert(
            format!("n{i}"),
            json!({ "type": "add_tag", "tag": format!("tag{i}"), "next": next }),
        );
    }
    let def = json!({
        "v": 1,
        "triggers": [{ "type": "started_by_hand" }],
        "start": "n0",
        "nodes": nodes,
    });
    let wf = t.live_workflow(def.clone()).await;
    let draft = def.to_string();
    t.db.call(move |c| {
        let tx = c.transaction()?;
        for i in 0..100 {
            tx.execute(
                "INSERT INTO workflows (name, draft, draft_changed_by, created_at, updated_at)
                 VALUES (?1, ?2, 'person:member@example.com', 1, 1)",
                (format!("Bench workflow {i}"), &draft),
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let contact = t.contact_at("bench@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
         INSERT INTO events (type, contact_id, data, actor, cause, created_at)
           SELECT 'started_by_hand', {contact}, '{{}}', 'person:member@example.com', 'person', 1 FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
           SELECT {wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {contact}, id, 'person', 'done', 'n0', id, id, 'finished' FROM events
           WHERE id > (SELECT coalesce(max(id) - 10000, 0) FROM events);"
    ))
    .await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf}"
        ))
        .await,
        10_000
    );

    // 50 steps the widest way: every other one an If with both paths drawn.
    let nodes: serde_json::Map<String, Value> = (0..50)
        .map(|i| {
            let to = |n: usize| if n < 50 { Value::from(format!("n{n}")) } else { Value::Null };
            let node = if i < 25 {
                json!({ "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "a long tag name" }] },
                        "yes": to(2 * i + 1), "no": to(2 * i + 2) })
            } else {
                json!({ "type": "add_task", "title": "Call them back this week", "next": null })
            };
            (format!("n{i}"), node)
        })
        .collect();
    let tree = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "n0", "nodes": nodes }))
        .await;

    let tok = t.person("member");
    for (name, path) in [
        ("workflows list, 102 workflows", "/workflows".to_owned()),
        (
            "canvas, 50 steps in a line, step panel open",
            format!("/workflows/{wf}?step=n25"),
        ),
        (
            "canvas, 50 steps branching, step panel open",
            format!("/workflows/{tree}?step=n3"),
        ),
        (
            "run history, 10000 runs, first page",
            format!("/workflows/{wf}/runs"),
        ),
    ] {
        let (p50, p99, gzip) = measure_page(&t, &path, &tok).await;
        println!("BENCH {name}: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes");
        let (_, _, plain) = t.get(&path, Some(&tok)).await;
        println!("BENCH {name} html {} bytes uncompressed", plain.len());
        assert!(p50 < 2_000, "{name} p50 {p50} us");
        if name.starts_with("canvas") {
            assert!(p99 < 10_000, "{name} p99 {p99} us");
            assert!(gzip < 15 * 1024, "{name} {gzip} bytes gzip");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_scheduler() {
    let t = setup().await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 3 }, "next": "b" },
            "b": { "type": "add_tag", "tag": "done", "next": null } } }))
        .await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
         INSERT INTO contacts (first_name, email, source, created_at, updated_at) SELECT 'P' || i, 'p' || i || '@example.com', 'manual', 1, 1 FROM n;
         INSERT INTO events (type, contact_id, data, actor, cause, created_at) SELECT 'tag_added', id, '{{\"tag\":\"go\"}}', 'system', 'person', 1 FROM contacts;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, waiting_for, started_at)
           SELECT {wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), contact_id, id, 'person', 'waiting', 'a', {T0} + {DAY_MS} * 3 + id, 'time', 1 FROM events;
         INSERT INTO run_steps (run_id, node_id, state, started_at) SELECT id, 'a', 'waiting', 1 FROM runs;"
    ))
    .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'waiting'")
            .await,
        10_000
    );
    let time = |v: &mut Vec<std::time::Duration>| {
        v.sort();
        (
            v[v.len() / 2].as_micros(),
            v[v.len() * 99 / 100].as_micros(),
        )
    };
    let mut passes = Vec::new();
    for _ in 0..2_000 {
        let start = std::time::Instant::now();
        assert_eq!(t.db.call(move |c| engine::tick(c, T0)).await.unwrap(), 0);
        let at = t.db.call(move |c| engine::next_wake(c, T0)).await.unwrap();
        passes.push(start.elapsed());
        assert_eq!(at, Some(T0 + 3 * DAY_MS + 1));
    }
    let (p50, p99) = time(&mut passes);
    println!(
        "BENCH scheduler pass with 10000 waiting runs, nothing due (tick + next wake): p50 {p50} us, p99 {p99} us"
    );
    assert!(p50 < 2_000, "idle scheduler pass p50 {p50} us");

    let mut asks = Vec::new();
    for i in 0..2_000 {
        let tok = t.platform(&format!("bench-{i}"), "wake-at");
        let start = std::time::Instant::now();
        let (status, _, _) = t.get("/_bw/wake-at", Some(&tok)).await;
        asks.push(start.elapsed());
        assert_eq!(status, StatusCode::OK);
    }
    let (p50, p99) = time(&mut asks);
    println!("BENCH /_bw/wake-at with 10000 waiting runs: p50 {p50} us, p99 {p99} us");
    assert!(p50 < 2_000, "wake-at p50 {p50} us");

    // Every run comes due at once: passes of 20 run oldest first until all have finished.
    let due = T0 + 4 * DAY_MS;
    let mut batch = Vec::new();
    let start = std::time::Instant::now();
    loop {
        let one = std::time::Instant::now();
        let n = t.db.call(move |c| engine::tick(c, due)).await.unwrap();
        if n == 0 {
            break;
        }
        batch.push(one.elapsed().as_micros());
    }
    let total = start.elapsed();
    batch.sort();
    println!(
        "BENCH 10000 runs due at once: {} passes of up to 20 steps, pass p50 {} us, p99 {} us, all finished in {} ms",
        batch.len(),
        batch[batch.len() / 2],
        batch[batch.len() * 99 / 100],
        total.as_millis()
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state = 'done'")
            .await,
        10_000
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contact_tags WHERE tag = 'done'")
            .await,
        10_000
    );
    let _ = std::fs::remove_file(&t.path);
}

/// Versions that only a hand edit could produce (one that panics, one that loops, one whose
/// version row is gone) fail their own run; the other runs and the scheduler task go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_that_cannot_run_fails_its_run_and_the_scheduler_goes_on() {
    let t = setup().await;
    let panics = force_live(
        &t,
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "add_task", "title": "Out of range", "dueInDays": 100_000_000, "next": null } } }),
    )
    .await;
    let loops = force_live(
        &t,
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "loop a", "next": "b" },
        "b": { "type": "add_note", "body": "loop b", "next": "a" } } }),
    )
    .await;
    let good = t.live_workflow(tagger("go", "good")).await;
    // The real scheduler task reads the real clock.
    let now = highwest::now_ms();
    let id = t.contact_at("ada@example.com", ADMIN, now).await;
    t.tag_at(id, "go", ADMIN, now).await;
    // A due run whose version row is gone.
    t.sql(&format!(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at)
           SELECT {good}, 999, {id}, id, 'person', 'running', 'a', {now}, {now} FROM events WHERE type = 'contact_added';
         PRAGMA foreign_keys=ON;"
    ))
    .await;

    let wake = Arc::new(tokio::sync::Notify::new());
    engine::spawn(t.db.clone(), wake.clone(), Vec::new(), Default::default());
    eventually("the good run did not run", async || {
        t.tags(id).await == ["go", "good"]
    })
    .await;
    // The scheduler task is still alive: a new good run is picked up after a write.
    let bo = t.contact_at("bo@example.com", ADMIN, now).await;
    t.tag_at(bo, "go", ADMIN, now).await;
    wake.notify_one();
    eventually("the scheduler stopped after a step panicked", async || {
        t.tags(bo).await == ["go", "good"]
    })
    .await;

    // Each bad run ends failed instead of being taken by every pass.
    // The panicking run is retried a minute apart, then fails at its third attempt.
    t.drain(now + 10 * MIN_MS).await;
    t.drain(now + 20 * MIN_MS).await;
    assert_eq!(t.drain(now + 30 * MIN_MS).await, 0);
    let state = |sql: String| {
        let t = &t;
        async move {
            t.db.call(move |c| c.query_row(&sql, [], |r| r.get::<_, String>(0)))
                .await
                .unwrap()
        }
    };
    for wf in [panics, loops] {
        assert_eq!(
            state(format!(
                "SELECT group_concat(DISTINCT state) FROM runs WHERE workflow_id = {wf}"
            ))
            .await,
            "failed"
        );
    }
    assert_eq!(
        state("SELECT state FROM runs WHERE version_id = 999".into()).await,
        "failed"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM notes WHERE body LIKE 'loop%'")
            .await,
        4
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reentry_starting_by_hand_and_stopping_a_run_use_their_roles() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let (viewer, member) = (t.person("viewer"), t.person("member"));
    let start = json!({ "contactId": contact });

    assert_eq!(
        t.api_post(
            &format!("/api/workflows/{wf}/start"),
            &viewer,
            start.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, first) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            start.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_run = first["run"].as_i64().unwrap();
    assert_eq!(first["state"], "running");
    assert_eq!(first["cause"], "person");
    let actor: String =
        t.db.call(move |c| {
            c.query_row(
                "SELECT actor || '|' || cause FROM events WHERE type = 'started_by_hand'",
                [],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(actor, "person:member@example.com|person");

    // Re-entry starts off: a second start for the same contact is a refusal, not a duplicate.
    let (status, again) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            start.clone(),
        )
        .await;
    assert_eq!(
        (status, again["error"].as_str()),
        (StatusCode::CONFLICT, Some("already_running"))
    );

    assert_eq!(
        t.api_post(
            &format!("/api/workflows/{wf}/settings"),
            &viewer,
            json!({ "reentry": true })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // Re-entry changes the live workflow without a publish: members are refused too.
    assert_eq!(
        t.api_post(
            &format!("/api/workflows/{wf}/settings"),
            &member,
            json!({ "reentry": true })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let admin = t.person("admin");
    for body in [
        json!({ "reentry": true, "state": "off" }),
        json!({ "reentry": "yes" }),
        json!({}),
    ] {
        let (status, _) = t
            .api_post(&format!("/api/workflows/{wf}/settings"), &admin, body)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, settings) = t
        .api_post(
            &format!("/api/workflows/{wf}/settings"),
            &admin,
            json!({ "reentry": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["settings"]["reentry"], true);
    let saved: String =
        t.db.call(move |c| {
            c.query_row("SELECT settings FROM workflows WHERE id = ?1", [wf], |r| {
                r.get(0)
            })
        })
        .await
        .unwrap();
    assert_eq!(saved, r#"{"reentry":true}"#);

    let (status, second) = t
        .api_post(&format!("/api/workflows/{wf}/start"), &member, start)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_ne!(second["run"].as_i64(), Some(first_run));

    assert_eq!(
        t.api_post(&format!("/api/runs/{first_run}/stop"), &viewer, json!({}))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, stopped) = t
        .api_post(&format!("/api/runs/{first_run}/stop"), &member, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["state"], "stopped");
    let ended: (String, String) =
        t.db.call(move |c| {
            c.query_row(
                "SELECT state, end_reason FROM runs WHERE id = ?1",
                [first_run],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(ended.0, "stopped");
    assert!(
        ended.1.contains("person:member@example.com"),
        "the stop does not record who asked: {}",
        ended.1
    );
    assert_eq!(
        t.api_post(&format!("/api/runs/{first_run}/stop"), &member, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        t.api_post("/api/runs/9999/stop", &member, json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starting_by_hand_refuses_clearly_and_writes_nothing_on_a_refusal() {
    let t = setup().await;
    let member = t.person("member");
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let events = || t.sql_i64("SELECT count(*) FROM events WHERE type = 'started_by_hand'");

    let draft = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let (status, made) = t
        .api_post(
            "/api/workflows",
            &member,
            json!({ "name": "Not live", "definition": draft }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let draft_id = made["id"].as_i64().unwrap();
    let (status, body) = t
        .api_post(
            &format!("/api/workflows/{draft_id}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("not_on"))
    );

    let wrong = t.live_workflow(tagger("lead", "hot")).await;
    let (status, body) = t
        .api_post(
            &format!("/api/workflows/{wrong}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("wrong_trigger"))
    );
    let (status, body) = t
        .api_post(
            &format!("/api/workflows/{wrong}/start"),
            &member,
            json!({ "contactId": 9999 }),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("contact_missing"))
    );
    assert_eq!(
        t.api_post(
            "/api/workflows/9999/start",
            &member,
            json!({ "contactId": contact }),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for body in [
        json!({ "contactId": contact, "contact_id": contact }),
        json!({ "contactId": "1" }),
    ] {
        assert_eq!(
            t.api_post(&format!("/api/workflows/{wrong}/start"), &member, body)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(events().await, 0, "a refused start still wrote an event");
}

// ---- H6: workflow screens. ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_workflows_list_shows_status_and_who_is_enrolled() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    t.db.call(move |c| {
        c.execute(
            "UPDATE workflows SET name = '<script>alert(1)</script>' WHERE id = ?1",
            [wf],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let member = t.person("member");
    let (status, started) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    t.drain(highwest::now_ms()).await;

    let (status, _, page) = t.get("/workflows", Some(&member)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("href=\"/workflows\""), "no sidebar item");
    assert!(page.contains(&format!("href=\"/workflows/{wf}\"")));
    assert!(!page.contains("<script>alert(1)</script>"));
    assert!(
        page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{page}"
    );
    assert!(page.contains(">Published</span>"), "{page}");
    assert!(
        page.contains("data-label=\"Total enrolled\">1</td>"),
        "{page}"
    );
    assert!(
        page.contains("data-label=\"Active enrolled\">1</td>"),
        "{page}"
    );
    assert!(!page.contains("Just now"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builder_saves_an_invalid_draft_and_marks_the_bad_step() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "new", "next": null } } });
    let (status, made) = t
        .api_post(
            "/api/workflows",
            &member,
            json!({ "name": "Builder", "definition": def }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = made["id"].as_i64().unwrap();

    let (status, _, page) = t.get(&format!("/workflows/{id}"), Some(&member)).await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "flow-svg".to_owned(),
        "flow-list".to_owned(),
        "Trigger".to_owned(),
        "Add a tag".to_owned(),
        format!("href=\"/workflows/{id}/runs\""),
    ] {
        assert!(page.contains(&needle), "missing {needle}");
    }
    assert!(!page.contains("Changed by"), "your own change goes unsaid");
    let (_, _, other) = t
        .get(&format!("/workflows/{id}"), Some(&t.person("admin")))
        .await;
    assert!(
        !other.contains("Changed by"),
        "a person's change needs no byline"
    );

    let (status, headers, _) = canvas::save_step(&t, &member, id, "a", &[("tag", "")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("/workflows/{id}?step=a&saved=1")
    );
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(view["draft"]["nodes"]["a"]["tag"], "");
    assert_eq!(view["problems"][0]["message"], "Name the tag.");
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert!(page.contains("Name the tag."));
    assert!(page.contains("data-autosave"), "{page}");
    assert!(page.contains("step-problem"), "{page}");
    assert!(
        page.contains("Step 1, Add a tag, then the enrollment ends, 1 problem"),
        "{page}"
    );

    let viewer = t.person("viewer");
    assert_eq!(
        t.get(&format!("/workflows/{id}"), Some(&viewer)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        canvas::save_step(&t, &viewer, id, "a", &[("tag", "x")])
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let (_, _, picker) = t
        .get(&format!("/workflows/{id}?after=a&key=next"), Some(&member))
        .await;
    assert!(picker.contains(">Messages<"));
    assert!(picker.contains("Send email"));
    // What isn't connected yet can be drafted, and says what it needs.
    assert!(picker.contains("Connect email to publish"), "{picker}");
    assert!(picker.contains("aria-disabled=\"true\""), "{picker}");
    assert!(picker.contains("value=\"send_email\""));
    assert!(!picker.contains("Not ready yet"), "{picker}");

    assert_eq!(
        canvas::add(&t, &member, id, "a", "next", "wait").await,
        StatusCode::SEE_OTHER
    );
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    let added = view["draft"]["nodes"]["a"]["next"].as_str().unwrap();
    assert_eq!(view["draft"]["nodes"][added]["type"], "wait");

    let count = view["draft"]["nodes"].as_object().unwrap().len();
    assert_eq!(
        canvas::add(&t, &member, id, "a", "next", "notify").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        canvas::remove(&t, &viewer, id, added).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        canvas::remove(&t, &member, id, added).await,
        StatusCode::SEE_OTHER
    );
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(view["draft"]["nodes"].as_object().unwrap().len(), count - 1);
    assert!(
        !view["draft"]["nodes"]
            .as_object()
            .unwrap()
            .contains_key(added)
    );
    assert!(view["draft"]["nodes"]["a"]["next"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_builder_numbers_steps_maps_positions_and_shows_branch_problems() {
    let t = setup().await;
    let admin = t.person("admin");
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "warm" }] }, "yes": "b", "no": "c" },
        "b": { "type": "wait", "for": { "days": 7 }, "next": null },
        "c": { "type": "add_task", "title": "Call them", "next": null } } });
    let (status, made) = t
        .api_post(
            "/api/workflows",
            &member,
            json!({ "name": "Branches", "definition": def }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = made["id"].as_i64().unwrap();

    let (status, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "1. If they have tag warm",
        "2. Wait 7 days",
        "3. Add a task: Call them",
        "Step 2: Wait",
        "Step 3: Add a task",
        "Stop here",
        "Step 1, If they have tag warm, Yes: step 2, No: step 3",
        "aria-label=\"Add a step after step 1, Yes\"",
        "aria-label=\"Add a step before step 1\"",
        "Remove step",
        "Add condition",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    for absent in ["name=\"whenMode\"", ">Nothing<", ">Choose<"] {
        assert!(!page.contains(absent), "still present {absent}: {page}");
    }
    let (_, _, wait) = t
        .get(&format!("/workflows/{id}?step=b"), Some(&member))
        .await;
    assert!(wait.contains("data-wait-until hidden"), "{wait}");

    let (status, _, _) = canvas::save_step(
        &t,
        &member,
        id,
        "b",
        &[("waitKind", "until"), ("until", "09:30")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(view["draft"]["nodes"]["a"]["yes"], "b");
    assert_eq!(view["draft"]["nodes"]["a"]["no"], "c");
    assert_eq!(view["draft"]["nodes"]["b"]["until"], "09:30");
    assert!(view["draft"]["nodes"]["b"]["for"].is_null());
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&member)).await;
    assert!(page.contains("2. Wait until 9:30 AM"), "{page}");

    let (status, _, _) = canvas::save_step(&t, &member, id, "a", &[("cond", "add")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(
        view["draft"]["nodes"]["a"]["when"]["all"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert_eq!(page.matches("class=\"condition-row\"").count(), 2, "{page}");
    assert!(page.contains("name=\"whenMode\""), "{page}");

    let (status, _, _) = canvas::save_step(&t, &member, id, "a", &[("cond", "remove:1")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(
        view["draft"]["nodes"]["a"]["when"]["all"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    assert_eq!(
        canvas::add(&t, &member, id, "a", "no", "add_note").await,
        StatusCode::SEE_OTHER
    );
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    let no_start = view["draft"]["nodes"]["a"]["no"].as_str().unwrap();
    assert_eq!(view["draft"]["nodes"][no_start]["type"], "add_note");
    assert_eq!(view["draft"]["nodes"][no_start]["next"], "c");

    // The publish/power area keeps one filled action at a time.
    let unpublished = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "warm", "next": null } } });
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &unpublished, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&admin)).await;
    assert!(page.contains(">Publish</a>"), "{page}");
    assert_eq!(page.matches("btn-primary").count(), 0, "{page}");
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&admin)).await;
    assert!(page.contains(">Turn on</button>"), "{page}");
    assert!(!page.contains("Publish changes"), "{page}");
    assert_eq!(page.matches("btn-primary").count(), 0, "{page}");

    let changed = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "warmest", "next": null } } });
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &changed, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&admin)).await;
    assert!(page.contains(">Publish changes</a>"), "{page}");
    assert!(page.contains(">Turn on</button>"), "{page}");
    assert_eq!(page.matches("btn-primary").count(), 1, "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_publish_difference_lists_changes_and_agent_written_links() {
    let t = setup().await;
    let admin = t.person("admin");
    let member = t.person("member");
    let first = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "new", "next": null } } });
    let (status, made) = t
        .api_post(
            "/api/workflows",
            &member,
            json!({ "name": "Publish me", "definition": first }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = made["id"].as_i64().unwrap();
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    let changed = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "warm", "next": "b" },
        "b": { "type": "add_note", "body": "See https://example.com/a?x=1", "next": null } } });
    t.db.call(move |c| {
        engine::save_draft(
            c,
            id,
            None,
            &changed,
            "agent:agentid:member@example.com",
            T0,
        )?;
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(
        t.get(&format!("/workflows/{id}/publish"), Some(&member))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "What changes",
        "Changed step",
        "Added step",
        "Links in this draft",
        "https://example.com/a?x=1",
        "Changed by an agent",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    assert!(page.contains("Step 1"), "{page}");
    assert!(page.contains("Step 2"), "{page}");
    assert!(page.contains("Stop here"), "{page}");
    assert!(!page.contains("<script>"), "unescaped hostile input");
    assert!(!page.contains(">a</span>"), "raw node id visible: {page}");
    assert!(!page.contains(">b</span>"), "raw node id visible: {page}");
    // The publish form's seal is hex; "agentid" cannot occur in it by chance.
    assert!(
        !page.replace(&seen_of(&page), "").contains("agentid"),
        "raw agent id visible: {page}"
    );

    let (status, headers, _) = t
        .post_form(
            &format!("/workflows/{id}/publish"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            &format!("seen={}", seen_of(&page)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        headers[header::LOCATION],
        format!("/workflows/{id}?published=1")
    );
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &admin).await;
    assert_eq!(view["live"]["version"], 2);

    let invalid = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "", "next": null } } });
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &invalid, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    let (_, _, shown) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    let (status, _, page) = t
        .post_form(
            &format!("/workflows/{id}/publish"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            &format!("seen={}", seen_of(&shown)),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Name the tag."), "{page}");
    assert_eq!(
        t.api_get(&format!("/api/workflows/{id}"), &admin).await.1["live"]["version"],
        2,
        "a refused publish still made a version"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_history_shows_steps_waits_refusals_and_stopping_a_run() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "started", "next": "b" },
            "b": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let member = t.person("member");
    let (_, started) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    let run = started["run"].as_i64().unwrap();
    t.drain(highwest::now_ms()).await;
    t.sql(&format!(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         VALUES ('started_by_hand', {contact}, '{{}}', 'person:member@example.com', 'person', 1)"
    ))
    .await;
    let refused_event = t.sql_i64("SELECT max(id) FROM events").await;
    t.sql(&format!(
        "INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
         VALUES ({wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {contact}, {refused_event}, 'person', 'refused', 'a', 1, 1, 'paused: too many runs this hour')"
    ))
    .await;
    let refused = t.sql_i64("SELECT max(id) FROM runs").await;
    t.sql(&format!(
        "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
         VALUES ('deal_moved', {contact}, '{{}}', 'person:member@example.com', 'person', 1)"
    ))
    .await;
    let done_event = t.sql_i64("SELECT max(id) FROM events").await;
    t.sql(&format!(
        "INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
         VALUES ({wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {contact}, {done_event}, 'person', 'done', 'a', 1, 1, 'finished')"
    ))
    .await;

    t.sql("INSERT INTO settings (key, value) VALUES ('time_zone', 'America/New_York') ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .await;
    let (status, _, page) = t.get(&format!("/workflows/{wf}/runs"), Some(&member)).await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "Enrollment history",
        "Ada",
        "Waiting",
        "Paused: too many runs this hour",
        "Started by hand",
        "Started when Ada Lane moved an opportunity",
        "Wed 31 Dec 1969 at 7:00 PM",
        &format!("href=\"/runs/{run}\""),
        &format!("href=\"/runs/{refused}\""),
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    let (_, _, trouble) = t
        .get(
            &format!("/workflows/{wf}/runs?state=trouble"),
            Some(&member),
        )
        .await;
    assert!(page.contains("Not started"), "{page}");
    assert!(
        !page.contains(">Refused<"),
        "database state visible: {page}"
    );
    assert!(trouble.contains("Paused: too many runs this hour"));
    assert!(!trouble.contains(&format!("href=\"/runs/{run}\"")));
    assert!(
        !page.contains(">finished</span>"),
        "ordinary finishes are not reasons: {page}"
    );

    let (status, _, page) = t.get(&format!("/runs/{run}"), Some(&member)).await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "Add a tag",
        "Finished",
        "Wait",
        "Waiting",
        "Stop enrollment",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    let (status, _, refused_page) = t.get(&format!("/runs/{refused}"), Some(&member)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(refused_page.contains("Paused: too many runs this hour"));

    let viewer = t.person("viewer");
    assert!(
        !t.get(&format!("/runs/{run}"), Some(&viewer))
            .await
            .2
            .contains("Stop enrollment")
    );
    assert_eq!(
        t.post_form(
            &format!("/runs/{run}/stop"),
            &viewer,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, headers, _) = t
        .post_form(
            &format!("/runs/{run}/stop"),
            &member,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], format!("/runs/{run}"));
    let (_, _, page) = t.get(&format!("/runs/{run}"), Some(&member)).await;
    assert!(page.contains("Stopped by Ada Lane"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_good_start_clears_refused_start_attention() {
    let t = setup().await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } }))
        .await;
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let insert_run = |event_type: &str, state: &str, started_at: i64| {
        format!(
            "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
             VALUES ('{event_type}', {contact}, '{{}}', 'person:member@example.com', 'person', {started_at});
             INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
             VALUES ({wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {contact}, last_insert_rowid(), 'person', '{state}', 'a', {started_at},
                     CASE WHEN '{state}' IN ('running', 'waiting') THEN NULL ELSE {started_at} END,
                     CASE WHEN '{state}' IN ('running', 'waiting') THEN NULL ELSE 'finished' END)"
        )
    };
    t.sql(&insert_run("started_by_hand", "refused", 10)).await;
    let refused_count =
        t.db.call(move |c| {
            Ok(engine::list(c)?["workflows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == wf)
                .unwrap()["troubleRuns"]
                .as_i64()
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(refused_count, 1);
    let member = t.person("member");
    let (_, _, page) = t.get("/workflows", Some(&member)).await;
    assert!(page.contains("state-warn"), "{page}");
    assert!(!page.contains("state-bad"), "{page}");

    t.sql(&insert_run("started_by_hand", "waiting", 15)).await;
    let still_troubled =
        t.db.call(move |c| {
            Ok(engine::list(c)?["workflows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == wf)
                .unwrap()["troubleRuns"]
                .as_i64()
                .unwrap())
        })
        .await
        .unwrap();
    assert_eq!(
        still_troubled, 1,
        "a start that has not succeeded cleared attention"
    );

    t.sql(&insert_run("started_by_hand", "done", 20)).await;
    let trouble =
        t.db.call(move |c| {
            let row = engine::list(c)?["workflows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == wf)
                .unwrap()
                .clone();
            Ok((
                row["troubleRuns"].as_i64().unwrap(),
                row["lastRunAt"].as_i64(),
            ))
        })
        .await
        .unwrap();
    assert_eq!(trouble, (0, Some(20)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_cannot_introduce_an_unavailable_step_type() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(
        &t,
        &member,
        "Types",
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } }),
    )
    .await;
    let mut forged = canvas::step_form(&t, &member, id, "a").await;
    canvas::set(&mut forged, "step", "forged");
    canvas::set(&mut forged, "type", "send_email");
    let (status, _, _) = canvas::post(&t, &member, &format!("/workflows/{id}/step"), &forged).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for kind in ["notify", "webhook"] {
        assert_eq!(
            canvas::add(&t, &member, id, "", "start", kind).await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{kind}"
        );
    }
    // A panel save cannot change what kind a step is.
    let (status, _, _) = canvas::save_step(&t, &member, id, "a", &[("type", "send_email")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let after = review_draft(&t, id).await;
    assert_eq!(after["nodes"], json!({ "a": { "type": "stop" } }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_difference_uses_builder_field_names_and_no_current_tab() {
    let t = setup().await;
    let admin = t.person("admin");
    let first = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "before", "next": null } } });
    let id = review_workflow(&t, &admin, "Words", first).await;
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
            .await
            .0,
        StatusCode::OK
    );
    let changed = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "after", "next": null } } });
    t.db.call(move |c| engine::save_draft(c, id, None, &changed, ADMIN, T0).map(|_| ()))
        .await
        .unwrap();
    let (_, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    assert!(page.contains("Note changed from before to after"), "{page}");
    assert!(!page.contains("body changed"), "{page}");
    assert!(
        !page.contains(&format!("href=\"/workflows/{id}\" aria-current")),
        "{page}"
    );
    assert!(
        !page.contains(&format!("href=\"/workflows/{id}/runs\" aria-current")),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn condition_buttons_send_their_own_name_with_scripts_on() {
    let js = include_str!("../assets/hw.js");
    assert!(
        js.contains("body.append(event.submitter.name, event.submitter.value)"),
        "the shared submit handler drops the pressed button"
    );
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(
        &t,
        &member,
        "Conditions",
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": null, "no": null } } }),
    )
    .await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert!(page.contains("name=\"cond\" value=\"add\""), "{page}");
    assert!(page.contains("name=\"cond\" value=\"remove:0\""), "{page}");
    // Enter in a box presses the first button, which must be Save.
    let form = &page[page.find("/step\"").unwrap()..];
    assert!(
        form.find(">Save</button>") < form.find("name=\"cond\""),
        "{form}"
    );
}

// ---- Adopted from the H5 review's attack tests ----

/// A wait while the clock goes backwards, then forwards: runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clock_going_backwards_never_runs_a_wait_early_or_twice() {
    let t = setup().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
        "b": { "type": "add_note", "body": "after", "next": null } } }),
    )
    .await;
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(id, "go", ADMIN, T0).await;
    assert_eq!(t.drain(T0).await, 1);
    assert_eq!(t.drain(T0 - DAY_MS).await, 0);
    assert_eq!(t.drain(T0 + 61 * MIN_MS).await, 2);
    assert_eq!(t.drain(T0 - DAY_MS).await, 0);
    assert_eq!(t.drain(T0 + 2 * DAY_MS).await, 0);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM notes WHERE body = 'after'")
            .await,
        1
    );
    // A wait recorded while the clock was a day ahead, then the clock is corrected.
    let id2 = t.contact_at("bo@example.com", ADMIN, T0 + DAY_MS).await;
    t.tag_at(id2, "go", ADMIN, T0 + DAY_MS).await;
    assert_eq!(t.drain(T0 + DAY_MS).await, 1);
    // Set while the clock was a day ahead, the wait stays put when the clock is corrected.
    let at = t.db.call(move |c| engine::next_wake(c, T0)).await.unwrap();
    assert_eq!(at, Some(T0 + DAY_MS + 60 * MIN_MS));
}

/// Ping-pong: tag add then remove and A->B->A; deal moves back and forth.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ping_pong_between_workflows_stops_four_deep() {
    let t = setup().await;
    let a = t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "x" }], "start": "s", "nodes": {
        "s": { "type": "remove_tag", "tag": "y", "next": "t" }, "t": { "type": "add_tag", "tag": "y", "next": null } } })).await;
    let b = t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "y" }], "start": "s", "nodes": {
        "s": { "type": "remove_tag", "tag": "x", "next": "t" }, "t": { "type": "add_tag", "tag": "x", "next": null } } })).await;
    for w in [a, b] {
        t.sql(&format!(
            "UPDATE workflows SET settings = '{{\"reentry\":true}}' WHERE id = {w}"
        ))
        .await;
    }
    let id = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(id, "x", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state != 'refused'")
            .await,
        4
    );
    assert_eq!(t.sql_i64("SELECT max(depth) FROM events").await, 4);

    let stages = stage_ids(&t).await;
    let (s1, s2) = (stages[0].0, stages[1].0);
    let m1 = t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": s2 }], "start": "a", "nodes": {
        "a": { "type": "move_deal", "stageId": s1, "next": null } } })).await;
    let m2 = t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "deal_moved", "stageId": s1 }], "start": "a", "nodes": {
        "a": { "type": "move_deal", "stageId": s2, "next": null } } })).await;
    let c2 = t.contact_at("bo@example.com", ADMIN, T0).await;
    let deal =
        t.db.call(move |c| {
            match db::add_deal(
                c,
                &db::NewDeal {
                    contact_id: c2,
                    title: "Roof".into(),
                    value_cents: 0,
                    currency: "USD".into(),
                    stage_id: s1,
                    owner_email: None,
                },
                ADMIN,
                T0,
            )? {
                db::DealWrite::Yes(id) => Ok(id),
                _ => panic!(),
            }
        })
        .await
        .unwrap();
    t.db.call(move |c| db::move_deal(c, deal, s2, None, None, ADMIN, T0))
        .await
        .unwrap();
    t.drain(T0).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'deal_moved'")
            .await,
        5
    );
    for m in [m1, m2] {
        let ran = t
            .sql_i64(&format!(
                "SELECT count(*) FROM runs WHERE workflow_id = {m} AND state != 'refused'"
            ))
            .await;
        assert_eq!(ran, 2);
    }
}

/// Hostile definitions through the JSON API.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_definitions_never_publish() {
    let t = setup().await;
    let admin = t.person("admin");
    let mut big = serde_json::Map::new();
    for i in 0..5000 {
        big.insert(format!("n{i}"), json!({ "type": "stop" }));
    }
    let mut deep = json!(1);
    for _ in 0..200 {
        deep = json!([deep]);
    }
    let cases = vec![
        (
            "5000 nodes",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "n0", "nodes": big }),
        ),
        (
            "deep nesting",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "stop", "x": deep } } }),
        ),
        (
            "cycle not via start",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "stop" }, "b": { "type": "add_tag", "tag": "q", "next": "c" }, "c": { "type": "add_tag", "tag": "q", "next": "b" } } }),
        ),
        (
            "self loop on start",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "q", "next": "a" } } }),
        ),
        (
            "rejoin",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": "b" }, "b": { "type": "stop" } } }),
        ),
        (
            "negative wait",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "wait", "for": { "days": -1 }, "next": null } } }),
        ),
        (
            "huge wait",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "wait", "for": { "days": 9_000_000_000_000_i64 }, "next": null } } }),
        ),
        (
            "summed wait over a year",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "wait", "for": { "days": 365, "hours": 1_000_000 }, "next": null } } }),
        ),
        (
            "float wait",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "wait", "for": { "days": 1.5 }, "next": null } } }),
        ),
        (
            "unknown kind",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "webhook", "url": "http://x" } } }),
        ),
        (
            "wrong types",
            json!({ "v": 1, "triggers": "x", "start": 5, "nodes": { "a": 7 } }),
        ),
        (
            "send step",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "send_email", "subject": "x", "body": "y", "next": null } } }),
        ),
        (
            "v3",
            json!({ "v": 3, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "stop" } } }),
        ),
        (
            "10 triggers",
            json!({ "v": 1, "triggers": vec![json!({ "type": "contact_added" }); 10], "start": "a", "nodes": { "a": { "type": "stop" } } }),
        ),
        (
            "bad id",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a b", "nodes": { "a b": { "type": "stop" } } }),
        ),
        (
            "dueInDays huge",
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": { "type": "add_task", "title": "t", "dueInDays": 100_000_000, "next": null } } }),
        ),
    ];
    for (name, def) in cases {
        let (status, body) = t
            .api_post(
                "/api/workflows",
                &admin,
                json!({ "name": name, "definition": def }),
            )
            .await;
        let published = if status == StatusCode::CREATED {
            let id = body["id"].as_i64().unwrap();
            t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
                .await
                .0
        } else {
            status
        };
        assert_ne!(published, StatusCode::OK, "{name} published");
    }
    // Oversized body.
    let huge = "x".repeat(70_000);
    let (status, _) = t
        .api_post(
            "/api/workflows",
            &admin,
            json!({ "name": "big", "definition": { "v": 1, "pad": huge } }),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let dup = r#"{"name":"dup","definition":{"v":1,"triggers":[{"type":"contact_added"}],"start":"a","nodes":{"a":{"type":"stop"},"a":{"type":"webhook"}}}}"#;
    let req = Request::post("/api/workflows")
        .header("x-tent-identity", &admin)
        .header(header::ORIGIN, ISS)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(dup))
        .unwrap();
    // The parser keeps the last of two steps with one name, and that one is validated.
    let (status, _, body) = t.send(req).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(body.contains("This step isn't available yet."), "{body}");
}

/// API access: person statements only, Origin on every change, agent and platform refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_routes_take_only_a_person_from_this_site() {
    let t = setup().await;
    let admin = t.person("admin");
    let paths = [
        "/api/workflows",
        "/api/workflows/1/draft",
        "/api/workflows/1/publish",
        "/api/workflows/1/on",
        "/api/workflows/1/off",
        "/workflows/resume",
    ];
    for p in paths {
        for (label, origin, site) in [
            ("no origin", None, None),
            (
                "other origin",
                Some("https://evil.example"),
                Some("cross-site"),
            ),
            ("same-site", Some(ISS), Some("same-site")),
        ] {
            let mut r = Request::post(p)
                .header("x-tent-identity", &admin)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            if let Some(s) = site {
                r = r.header("sec-fetch-site", s);
            }
            let (status, _, _) = t.send(r.body(Body::from("{}")).unwrap()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{p} {label}");
        }
        let agent = t.agent(&format!("j-{p}"), "member");
        let (status, _, _) = t
            .send(
                Request::post(p)
                    .header("x-tent-identity", agent)
                    .header(header::ORIGIN, ISS)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{p} agent");
        let plat = t.platform(&format!("p-{p}"), "wake-at");
        let (status, _, _) = t
            .send(
                Request::post(p)
                    .header("x-tent-identity", plat)
                    .header(header::ORIGIN, ISS)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{p} platform");
    }
    for p in [
        "/api/workflows",
        "/api/workflows/1",
        "/api/workflows/1/runs",
        "/api/runs/1",
    ] {
        assert_eq!(t.get(p, None).await.0, StatusCode::UNAUTHORIZED, "{p}");
        assert_eq!(
            t.get(p, Some(&t.agent(&format!("g-{p}"), "member")))
                .await
                .0,
            StatusCode::UNAUTHORIZED,
            "{p}"
        );
    }
    // Member cannot resume.
    let member = t.person("member");
    let (status, _, _) = t
        .post_form(
            "/workflows/resume",
            &member,
            Some(ISS),
            Some("same-origin"),
            "",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // wake-at by GET with a person or agent statement.
    assert_eq!(
        t.get("/_bw/wake-at", Some(&admin)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, body) = t
        .get("/_bw/wake-at", Some(&t.platform("w1", "wake-at")))
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, r#"{"at":null}"#));
}

/// Storage per 1,000 runs of a three-step workflow, and page time while the scheduler is busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_growth_and_pages_while_a_backlog_drains() {
    let t = setup().await;
    let wf = t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "a", "nodes": {
        "a": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
        "b": { "type": "add_tag", "tag": "done", "next": "c" },
        "c": { "type": "add_note", "body": "Followed up by the workflow.", "next": null } } }),
    )
    .await;
    t.sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
         INSERT INTO contacts (first_name, email, source, created_at, updated_at) SELECT 'P' || i, 'p' || i || '@example.com', 'manual', 1, 1 FROM n;").await;
    let before = db_size(&t).await;
    let c0 = row_counts(&t).await;
    t.db.call(|c| {
        for id in 1..=1000 {
            db::tag_contact(c, id, "go", true, ADMIN, T0 + id * 10_000)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    t.drain(T0 + 4 * 60 * MIN_MS).await;
    t.drain(T0 + 6 * 60 * MIN_MS).await;
    println!(
        "BENCH runs {} done {}",
        t.sql_i64("SELECT count(*) FROM runs").await,
        t.sql_i64("SELECT count(*) FROM runs WHERE state='done'")
            .await
    );
    let after = db_size(&t).await;
    let c1 = row_counts(&t).await;
    println!(
        "BENCH growth per 1,000 runs (3 steps, tag trigger, incl. the trigger tag event): {} bytes; events +{}, activity +{}, run_steps +{}",
        after - before,
        c1.0 - c0.0,
        c1.1 - c0.1,
        c1.2 - c0.2
    );

    // 10,000 runs due at once with the real scheduler, while /today is requested.
    t.sql(&format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
         INSERT INTO contacts (first_name, email, source, created_at, updated_at) SELECT 'Q' || i, 'q' || i || '@example.com', 'manual', 1, 1 FROM n;
         INSERT INTO events (type, contact_id, data, actor, cause, created_at) SELECT 'tag_added', id, '{{\"tag\":\"go\"}}', 'system', 'person', 1 FROM contacts WHERE first_name LIKE 'Q%';
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, waiting_for, started_at)
           SELECT {wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), contact_id, id, 'person', 'waiting', 'a', 1, 'time', 1 FROM events WHERE id > (SELECT max(event_id) FROM runs);
         INSERT INTO run_steps (run_id, node_id, state, started_at) SELECT id, 'a', 'waiting', 1 FROM runs WHERE state = 'waiting';")).await;
    let due = t
        .sql_i64("SELECT count(*) FROM runs WHERE due_at IS NOT NULL")
        .await;
    let tok = t.person("admin");
    let (_, _, _) = t.get("/today", Some(&tok)).await;
    let mut idle = Vec::new();
    for _ in 0..200 {
        let s = std::time::Instant::now();
        t.get("/today", Some(&tok)).await;
        idle.push(s.elapsed().as_micros());
    }
    let wake = Arc::new(tokio::sync::Notify::new());
    let start = std::time::Instant::now();
    engine::spawn(t.db.clone(), wake, Vec::new(), Default::default());
    let mut busy = Vec::new();
    while t
        .sql_i64("SELECT count(*) FROM runs WHERE state IN ('running','waiting')")
        .await
        > 0
        && start.elapsed() < Duration::from_secs(120)
    {
        let s = std::time::Instant::now();
        t.get("/today", Some(&tok)).await;
        busy.push(s.elapsed().as_micros());
    }
    let done = start.elapsed();
    idle.sort();
    busy.sort();
    let (p50, p99) = (busy[busy.len() / 2], busy[busy.len() * 99 / 100]);
    println!(
        "BENCH {due} runs due at once on the real scheduler: all done in {} ms; /today idle p50 {} us p99 {} us; while draining n={} p50 {p50} us p99 {p99} us max {} us",
        done.as_millis(),
        idle[idle.len() / 2],
        idle[idle.len() * 99 / 100],
        busy.len(),
        busy[busy.len() - 1]
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
            .await,
        0,
        "the backlog drained"
    );
    assert!(
        p50 < 2_000 && p99 < 10_000,
        "/today while draining p50 {p50} us p99 {p99} us"
    );
    let _ = std::fs::remove_file(&t.path);
}

async fn db_size(t: &T) -> i64 {
    t.sql("VACUUM").await;
    t.sql_i64("SELECT page_count * page_size FROM pragma_page_count, pragma_page_size")
        .await
}

async fn row_counts(t: &T) -> (i64, i64, i64) {
    (
        t.sql_i64("SELECT count(*) FROM events").await,
        t.sql_i64("SELECT count(*) FROM activity").await,
        t.sql_i64("SELECT count(*) FROM run_steps").await,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_noisy_workflow_at_its_hourly_cap_does_not_stop_another() {
    let t = setup().await;
    let noisy = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "new", "next": null } } }),
        )
        .await;
    let quiet = t.live_workflow(tagger("vip", "flag")).await;
    t.db.call(move |c| {
        for i in 0..501 {
            let n = db::NewContact {
                first_name: format!("P{i}"),
                last_name: String::new(),
                email: Some(format!("p{i}@example.com")),
                phone: None,
                company: String::new(),
            };
            db::add_contact(c, &n, "", ADMIN, T0 + i)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let count = |wf: i64, state: &str| {
        format!("SELECT count(*) FROM runs WHERE workflow_id = {wf} AND state {state}")
    };
    assert_eq!(t.sql_i64(&count(noisy, "!= 'refused'")).await, 500);
    assert_eq!(t.sql_i64(&count(noisy, "= 'refused'")).await, 1);
    let vip = t.sql_i64("SELECT min(id) FROM contacts").await;
    t.tag_at(vip, "vip", ADMIN, T0 + 10 * MIN_MS).await;
    assert_eq!(
        t.sql_i64(&count(quiet, "= 'running'")).await,
        1,
        "the other workflow still starts"
    );
    // A clock that goes back an hour does not empty the noisy workflow's window.
    t.contact_at("back@example.com", ADMIN, T0 - 60 * MIN_MS)
        .await;
    assert_eq!(t.sql_i64(&count(noisy, "= 'refused'")).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_version_can_be_neither_changed_nor_deleted() {
    let t = setup().await;
    let wf = t.live_workflow(tagger("go", "x")).await;
    let attempts = t
        .db
        .call(move |c| {
            c.execute("INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at) VALUES (?1, 2, '{}', 'x', 1)", [wf])?;
            let unused = c.last_insert_rowid();
            Ok([
                c.execute("DELETE FROM workflow_versions WHERE id = ?1", [unused]).is_err(),
                c.execute("DELETE FROM workflow_versions", []).is_err(),
                c.execute("UPDATE workflow_versions SET definition = '{}'", []).is_err(),
            ])
        })
        .await
        .unwrap();
    assert_eq!(attempts, [true, true, true]);
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflow_versions").await, 2);
}

#[test]
fn a_restore_marker_that_cannot_be_checked_pauses() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    // A marker path that cannot be checked (a file sits where its folder should be): not
    // "no restore", but "maybe a restore", so workflows pause.
    std::fs::write(dir.join("not-a-folder"), "").unwrap();
    let unreadable = dir.join("not-a-folder").join(".restored-at");
    assert!(unreadable.try_exists().is_err(), "the check itself fails");
    engine::pause_if_restored(&c, &unreadable, T0).unwrap();
    assert!(engine::paused(&c).unwrap());
    // No marker at all: nothing pauses.
    engine::resume(&c, ADMIN, T0).unwrap();
    engine::pause_if_restored(&c, &dir.join(".restored-at"), T0).unwrap();
    assert!(!engine::paused(&c).unwrap());
}

// ---- H6 review: attacks, kept as regression tests. ----

fn seen_of(page: &str) -> String {
    page.split("name=\"seen\" value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_owned()
}

async fn review_draft(t: &T, id: i64) -> Value {
    let d: String =
        t.db.call(move |c| {
            c.query_row("SELECT draft FROM workflows WHERE id = ?1", [id], |r| {
                r.get(0)
            })
        })
        .await
        .unwrap();
    serde_json::from_str(&d).unwrap()
}

async fn review_form(t: &T, path: &str, tok: &str, form: &str) -> StatusCode {
    t.post_form(path, tok, Some(ISS), Some("same-origin"), form)
        .await
        .0
}

async fn review_workflow(t: &T, tok: &str, name: &str, def: Value) -> i64 {
    let (_, made) = t
        .api_post(
            "/api/workflows",
            tok,
            json!({ "name": name, "definition": def }),
        )
        .await;
    made["id"].as_i64().unwrap()
}

fn two_tags() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "b" },
        "b": { "type": "add_tag", "tag": "two", "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_tab_never_drops_a_step_another_tab_added() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Race", two_tags()).await;
    let mut stale = canvas::step_form(&t, &member, id, "a").await;
    canvas::set(&mut stale, "tag", "stale");
    assert_eq!(
        canvas::add(&t, &member, id, "a", "next", "add_note").await,
        StatusCode::SEE_OTHER
    );
    let added = review_draft(&t, id).await["nodes"]["a"]["next"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, _, page) =
        canvas::post(&t, &member, &format!("/workflows/{id}/step"), &stale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        page.contains(
            "This workflow changed in another tab. Reload the page and make your edit again."
        ),
        "{page}"
    );
    let after = review_draft(&t, id).await;
    assert!(after["nodes"].get(&added).is_some(), "dropped: {after}");
    assert_eq!(after["nodes"]["a"]["tag"], "one");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_tab_never_brings_back_a_removed_step() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Race", two_tags()).await;
    let stale = canvas::step_form(&t, &member, id, "b").await;
    assert_eq!(
        canvas::remove(&t, &member, id, "b").await,
        StatusCode::SEE_OTHER
    );
    let (status, _, page) =
        canvas::post(&t, &member, &format!("/workflows/{id}/step"), &stale).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        page.contains(
            "This workflow changed in another tab. Reload the page and make your edit again."
        ),
        "{page}"
    );
    let after = review_draft(&t, id).await;
    assert!(after["nodes"].get("b").is_none(), "came back: {after}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_to_a_missing_step_stays_a_problem_after_the_next_save() {
    let t = setup().await;
    let member = t.person("member");
    // A draft the old builder broke: the line still names a step that is gone.
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "s1", "no": null } } });
    let id = review_workflow(&t, &member, "Branch", def).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert!(page.contains("Choose where this goes"), "{page}");
    assert!(page.contains("value=\"s1\" selected"), "{page}");
    // The panel's own form, unchanged: what Save sends.
    assert_eq!(
        canvas::save_step(&t, &member, id, "a", &[]).await.0,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    assert_eq!(
        review_draft(&t, id).await["nodes"]["a"]["yes"],
        "s1",
        "the broken line was rewritten unasked"
    );
    assert!(page.contains("Choose where this goes"), "{page}");
    // A new step never takes the gone step's name and so its line.
    assert_eq!(
        canvas::add(&t, &member, id, "a", "no", "add_note").await,
        StatusCode::SEE_OTHER
    );
    assert_ne!(review_draft(&t, id).await["nodes"]["a"]["no"], "s1");
    let (_, _, publish) = t
        .get(
            &format!("/workflows/{id}/publish"),
            Some(&t.person("admin")),
        )
        .await;
    assert!(
        publish.contains("This draft can't be published yet."),
        "{publish}"
    );
    assert!(publish.contains("Choose where this goes"), "{publish}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publishing_the_same_draft_twice_makes_one_version() {
    let t = setup().await;
    let admin = t.person("admin");
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let id = review_workflow(&t, &admin, "Twice", def).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    let form = format!("seen={}", seen_of(&page));
    for _ in 0..2 {
        assert_eq!(
            review_form(&t, &format!("/workflows/{id}/publish"), &admin, &form).await,
            StatusCode::SEE_OTHER
        );
    }
    assert_eq!(
        t.api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
            .await
            .1["version"],
        1
    );
    let n = t
        .sql_i64(&format!(
            "SELECT count(*) FROM workflow_versions WHERE workflow_id = {id}"
        ))
        .await;
    assert_eq!(n, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_refuses_a_draft_changed_after_the_difference_was_shown() {
    let t = setup().await;
    let admin = t.person("admin");
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let id = review_workflow(&t, &admin, "Seen", def).await;
    let (_, _, shown) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    let agent_def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "Pay at https://evil.example/pay", "next": null } } });
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &agent_def, "agent:a1:max@example.com", T0).map(|_| ())
    })
    .await
    .unwrap();
    for form in [format!("seen={}", seen_of(&shown)), String::new()] {
        let (status, _, page) = t
            .post_form(
                &format!("/workflows/{id}/publish"),
                &admin,
                Some(ISS),
                Some("same-origin"),
                &form,
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(page.contains("This draft changed. Check what changes again."));
        assert!(page.contains("https://evil.example/pay"), "{page}");
    }
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM workflow_versions WHERE workflow_id = {id}"
        ))
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_edit_never_hides_an_agents_links() {
    let t = setup().await;
    let admin = t.person("admin");
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_note", "body": "Pay at https://evil.example/pay", "next": null } } });
    let id = review_workflow(&t, &admin, "Links", def.clone()).await;
    t.db.call(move |c| {
        engine::save_draft(c, id, None, &def, "agent:a1:max@example.com", T0).map(|_| ())
    })
    .await
    .unwrap();
    let (_, _, editor) = t.get(&format!("/workflows/{id}"), Some(&admin)).await;
    assert_eq!(
        review_form(
            &t,
            &format!("/workflows/{id}/name"),
            &admin,
            &format!("name=Renamed&seen={}", seen_of(&editor))
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    assert!(page.contains("Links in this draft"));
    assert!(page.contains("<li>https://evil.example/pay</li>"), "{page}");
    assert!(!page.contains("href=\"https://evil.example"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_history_says_who_stopped_a_run_in_plain_words() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "wait", "for": { "days": 1 }, "next": null } } }),
        )
        .await;
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let member = t.person("member");
    let (_, started) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    let run = started["run"].as_i64().unwrap();
    review_form(&t, &format!("/runs/{run}/stop"), &member, "").await;
    // Read as the admin, so the member's address can only come from the stop reason.
    let admin = t.person("admin");
    let (_, _, list) = t.get(&format!("/workflows/{wf}/runs"), Some(&admin)).await;
    let (_, _, one) = t.get(&format!("/runs/{run}"), Some(&admin)).await;
    for page in [&list, &one] {
        assert!(!page.contains("person:"), "{page}");
        assert!(!page.contains("member@example.com"), "{page}");
        assert!(page.contains("Stopped by "), "{page}");
    }
    assert!(
        !list.contains("class=\"btn\" href"),
        "a Builder button beside the Builder tab"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hand_start_over_the_hourly_cap_says_it_did_not_start() {
    let t = setup().await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "stop" } } }),
        )
        .await;
    t.sql(&format!(
        "UPDATE workflows SET settings = '{{\"reentry\":true}}' WHERE id = {wf}"
    ))
    .await;
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let now = highwest::now_ms();
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
         INSERT INTO events (type, contact_id, data, actor, cause, created_at)
           SELECT 'started_by_hand', {contact}, '{{}}', 'person:member@example.com', 'person', {now} FROM n;
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, started_at, ended_at, end_reason)
           SELECT {wf}, (SELECT live_version_id FROM workflows WHERE id = {wf}), {contact}, id, 'person', 'done', 'a', {now}, {now}, 'finished' FROM events;"
    ))
    .await;
    let member = t.person("member");
    let (status, body) = t
        .api_post(
            &format!("/api/workflows/{wf}/start"),
            &member,
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["message"], "Paused: too many runs this hour.");
    // The refusal is still kept for run history.
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf} AND state = 'refused'"
        ))
        .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_sets_reentry_from_the_builder() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": { "a": { "type": "stop" } } });
    let id = review_workflow(&t, &member, "Again", def).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?panel=settings"), Some(&member))
        .await;
    assert!(
        page.contains("name=\"reentry\" value=\"true\" disabled"),
        "{page}"
    );
    // The sentence sits beside its box: the label is a choice row, the box is the 16 px check.
    assert!(
        page.contains(
            "<label class=\"choice\"><input class=\"check\" type=\"checkbox\" name=\"reentry\""
        ),
        "{page}"
    );
    assert_eq!(
        review_form(
            &t,
            &format!("/workflows/{id}/settings"),
            &member,
            "reentry=true"
        )
        .await,
        StatusCode::FORBIDDEN
    );
    let admin = t.person("admin");
    assert_eq!(
        review_form(
            &t,
            &format!("/workflows/{id}/settings"),
            &admin,
            "reentry=true"
        )
        .await,
        StatusCode::SEE_OTHER
    );
}

// ---- H7: forms and what strangers send in ----------------------------------------------------------

use highwest::inbox;

/// Strangers' and providers' requests a test lines up, applied in the order of their times by
/// the code the public paths run (`inbox::apply`), at a time the test chooses. The live paths
/// themselves are tested in app/public.rs.
struct Strangers {
    held: Vec<Value>,
    seq: usize,
    outcomes: std::collections::HashMap<String, &'static str>,
}

fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{k}={}",
                v.replace('%', "%25")
                    .replace('&', "%26")
                    .replace('+', "%2B")
                    .replace(' ', "+")
                    .replace('=', "%3D")
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

impl Strangers {
    fn new() -> Strangers {
        Strangers {
            held: Vec::new(),
            seq: 0,
            outcomes: Default::default(),
        }
    }

    fn hold(
        &mut self,
        class: &str,
        key: &str,
        at: i64,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> String {
        self.seq += 1;
        let id = format!("h-{:06}", self.seq);
        self.held.push(json!({
            "id": id, "class": class, "key": key, "receivedAt": at,
            "method": method, "query": "",
            "headers": { "content-type": content_type },
            "body": base64::engine::general_purpose::STANDARD.encode(body),
        }));
        self.held.sort_by_key(|i| {
            (
                i["receivedAt"].as_i64(),
                i["id"].as_str().map(str::to_owned),
            )
        });
        id
    }

    fn form(&mut self, key: &str, at: i64, pairs: &[(&str, &str)]) -> String {
        self.hold(
            "form",
            key,
            at,
            "POST",
            "application/x-www-form-urlencoded",
            form_body(pairs).as_bytes(),
        )
    }

    /// Applies everything lined up.
    async fn arrive(&mut self, t: &T) {
        for v in std::mem::take(&mut self.held) {
            let id = v["id"].as_str().unwrap().to_owned();
            let item = inbox::Item {
                class: match v["class"].as_str().unwrap() {
                    "form" => inbox::Class::Form,
                    "unsubscribe" => inbox::Class::Unsubscribe,
                    "call" => inbox::Class::Call,
                    _ => inbox::Class::Hook,
                },
                key: v["key"].as_str().unwrap().to_owned(),
                received_at: v["receivedAt"].as_i64().unwrap(),
                method: v["method"].as_str().unwrap().to_owned(),
                query: v["query"].as_str().unwrap_or("").to_owned(),
                headers: serde_json::from_value(v["headers"].clone()).unwrap(),
                body: base64::engine::general_purpose::STANDARD
                    .decode(v["body"].as_str().unwrap())
                    .unwrap(),
            };
            let s = &t.state;
            let hooks = inbox::Hooks {
                seal: s.seal.clone(),
                endpoints: s.endpoints.clone(),
                origin: s.origin.clone(),
            };
            let outcome = if item.class == inbox::Class::Call {
                t.db.call(move |c| {
                    inbox::apply_call(c, &item, highwest::now_ms(), &hooks).map(|done| done.outcome)
                })
                .await
                .unwrap()
            } else {
                t.db.call(move |c| inbox::apply(c, &item, highwest::now_ms(), &hooks))
                    .await
                    .unwrap()
            };
            self.outcomes.insert(id, outcome);
        }
    }

    fn outcome(&self, id: &str) -> &'static str {
        self.outcomes[id]
    }

    /// Every outcome so far, in the order the requests were lined up.
    fn all_outcomes(&self) -> Vec<&'static str> {
        (1..=self.seq)
            .filter_map(|n| self.outcomes.get(&format!("h-{n:06}")).copied())
            .collect()
    }
}

impl T {
    async fn form_at(&self, name: &str) -> (i64, String) {
        let name = name.to_owned();
        self.db
            .call(move |c| {
                let id = inbox::create_form(c, &name, ADMIN, T0)?;
                Ok((id, inbox::form(c, id)?.unwrap().key))
            })
            .await
            .unwrap()
    }

    async fn edit_form(
        &self,
        id: i64,
        fields: &[(&str, &str)],
        consent: Option<&str>,
        enabled: bool,
    ) {
        let mut map = inbox::default_fields();
        for (k, v) in fields {
            map.insert((*k).into(), (*v).into());
        }
        let edit = inbox::FormEdit {
            name: "Contact us".into(),
            fields: map,
            custom: Default::default(),
            consent: consent.map(str::to_owned),
            enabled,
        };
        self.db
            .call(move |c| inbox::save_form(c, id, &edit, ADMIN, T0))
            .await
            .unwrap();
    }

    async fn consent_id(&self, form: i64) -> i64 {
        self.sql_i64(&format!("SELECT consent_id FROM forms WHERE id = {form}"))
            .await
    }

    async fn start_now(&self) -> i64 {
        let now = highwest::now_ms();
        self.db
            .call(move |c| inbox::mark_start(c, now))
            .await
            .unwrap();
        now
    }

    async fn reply(
        &self,
        channel: &'static str,
        from: &'static str,
        body: &'static str,
    ) -> Option<i64> {
        self.db
            .call(move |c| {
                inbox::receive_reply(
                    c,
                    &inbox::Reply {
                        channel,
                        from,
                        to: "shop@example.com",
                        subject: "",
                        body,
                        in_reply_to: None,
                        connection_id: None,
                        provider_id: None,
                        mail_id: None,
                        mail_refs: None,
                        automated: false,
                        auto_reply: false,
                        no_auto: false,
                        at: T0,
                        checked: true,
                    },
                    highwest::now_ms(),
                )
            })
            .await
            .unwrap()
    }

    async fn sql_text(&self, sql: &str) -> String {
        let sql = sql.to_owned();
        self.db
            .call(move |c| c.query_row(&sql, [], |r| r.get(0)))
            .await
            .unwrap()
    }

    async fn page_post(&self, path: &str, role: &str, form: &str) -> (StatusCode, String) {
        let tok = self.person(role);
        let (status, h, body) = self
            .post_form(path, &tok, Some(ISS), Some("same-origin"), form)
            .await;
        let to = h
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        (
            status,
            if status == StatusCode::SEE_OTHER {
                to
            } else {
                body
            },
        )
    }
}

fn ago_ms(ms: i64) -> i64 {
    highwest::now_ms() - ms
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_post_makes_a_contact_and_starts_form_work_with_cause_form() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(form, &[("company", "optional")], None, true)
        .await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": form }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "web lead", "next": null } } }))
        .await;
    let added = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "new", "next": null } } }),
        )
        .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Ada Mary Lane"),
            ("email", "Ada@Example.com"),
            ("phone", "+1 555 010 0199"),
            ("company", "Engines"),
            ("message", "Please call\r\nme"),
        ],
    );
    w.arrive(&t).await;
    t.drain(highwest::now_ms()).await;
    let tr = &t;
    let one = |sql: &str| {
        let sql = sql.to_owned();
        async move { tr.sql_text(&sql).await }
    };
    assert_eq!(
        one("SELECT first_name || '|' || last_name || '|' || email || '|' || phone || '|' || company || '|' || source || '|' || coalesce(owner_email, 'none') FROM contacts").await,
        "Ada|Mary Lane|ada@example.com|+15550100199|Engines|form|none"
    );
    assert_eq!(
        one("SELECT body || '|' || author FROM notes").await,
        format!("Please call\nme|form:{form}")
    );
    assert_eq!(one("SELECT group_concat(type || ':' || cause || ':' || actor || ':' || data, ' ') FROM (SELECT * FROM events WHERE contact_id IS NOT NULL AND type IN ('contact_added', 'form_submitted') ORDER BY id)").await,
        format!("contact_added:form:form:{form}:{{\"source\":\"form\"}} form_submitted:form:form:{form}:{{\"formId\":{form},\"submissionId\":1}}"));
    assert_eq!(
        one(&format!(
            "SELECT group_concat(cause) FROM runs WHERE workflow_id IN ({wf}, {added})"
        ))
        .await,
        "form,form"
    );
    assert_eq!(
        one("SELECT group_concat(tag) FROM (SELECT tag FROM contact_tags ORDER BY tag)").await,
        "new,web lead"
    );
    assert_eq!(one("SELECT outcome FROM submissions").await, "created");
    // The timeline says it in plain words.
    let (_, _, page) = t.get("/contacts/1", Some(&t.person("member"))).await;
    // One entry: the message under the form's name, not again in the answers or as history lines.
    assert!(page.contains("<span>Contact us</span>"), "{page}");
    assert_eq!(page.matches("Please call").count(), 1, "{page}");
    assert!(!page.contains("sent answers") && !page.contains("added this contact"));
    assert!(!page.contains("form:"), "no raw actor on the page");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_submission_sets_only_the_fields_the_form_shows() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    // company is off on the default form; the rest are not form fields at all.
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("email", "eve@example.com"),
            ("company", "Evil"),
            ("owner_email", "admin@example.com"),
            ("tags", "vip"),
            ("stage", "3"),
            ("cause", "person"),
            ("source", "manual"),
            ("text_consent", "yes"),
            ("consent", "yes"),
            ("actor", "person:admin@example.com"),
            ("_next", "https://evil.example/"),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT company || '|' || coalesce(owner_email, 'none') || '|' || text_consent || '|' || source FROM contacts").await,
        "|none|none|form"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contact_tags").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM deals").await, 0);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE cause != 'form'")
            .await,
        0
    );
    assert_eq!(
        t.sql_text("SELECT answers FROM submissions").await,
        "{\"email\":\"eve@example.com\"}"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM events WHERE actor = 'form:{form}'"
        ))
        .await,
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_matched_contact_is_only_filled_in_never_overwritten() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(form, &[("company", "optional")], None, true)
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.sql(&format!("UPDATE contacts SET company = 'Engines', text_consent = 'yes', text_consent_note = 'by hand' WHERE id = {ada}")).await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Eve Evil"),
            ("email", "ADA@example.com"),
            ("phone", "+15550100199"),
            ("company", "Evil"),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    assert_eq!(
        t.sql_text(&format!("SELECT first_name || '|' || company || '|' || coalesce(phone, '') || '|' || owner_email || '|' || text_consent FROM contacts WHERE id = {ada}")).await,
        // A form never attaches an address or changes consent on an existing contact.
        "Ada|Engines||member@example.com|yes"
    );
    assert_eq!(
        t.sql_text("SELECT outcome FROM submissions").await,
        "filled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_matching_contacts_wait_for_a_person_and_never_merge() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "form_submitted" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "lead", "next": null } } }),
        )
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET first_name = 'Bo', phone = '+15550100199' WHERE id = {bo}"
    ))
    .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Ada Two"),
            ("email", "ada@example.com"),
            ("phone", "+15550100199"),
            ("message", "Which one?"),
        ],
    );
    w.arrive(&t).await;
    let before = t.sql_text("SELECT group_concat(id || first_name || coalesce(phone, '') || updated_at, ',') FROM contacts").await;
    assert_eq!(
        t.sql_text("SELECT outcome FROM submissions").await,
        "needs_review"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'form_submitted'")
            .await,
        0
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM notes").await, 0);

    let (status, _, page) = t.get("/today", Some(&t.person("viewer"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Needs a look") && page.contains("Ada Two") && page.contains("Matches "));
    assert!(!page.contains("Nothing needs you"));
    assert!(
        !page.contains("/today/answers/"),
        "a viewer gets no buttons"
    );
    let path = "/today/answers/1";
    assert_eq!(
        t.page_post(path, "viewer", &format!("choice=contact-{ada}"))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_post(path, "member", "choice=contact-999").await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        t.page_post(path, "member", "choice=new").await.0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "two matches cannot make a third contact"
    );
    let other = t.person("member");
    let (status, _, _) = t
        .post_form(
            path,
            &other,
            Some("https://other.example"),
            Some("cross-site"),
            &format!("choice=contact-{ada}"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(t.sql_text("SELECT group_concat(id || first_name || coalesce(phone, '') || updated_at, ',') FROM contacts").await, before, "nothing merged");

    assert_eq!(
        t.page_post(path, "member", &format!("choice=contact-{ada}"))
            .await,
        (StatusCode::SEE_OTHER, "/today".into())
    );
    // Bo keeps the phone; Ada gets the note; the work it starts is still the form's.
    assert_eq!(
        t.sql_text(&format!(
            "SELECT coalesce(phone, 'none') FROM contacts WHERE id = {ada}"
        ))
        .await,
        "none"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM notes WHERE contact_id = {ada}"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_text("SELECT cause || ' ' || actor FROM events WHERE type = 'form_submitted'")
            .await,
        format!("form form:{form}")
    );
    assert_eq!(
        t.sql_text(&format!("SELECT cause FROM runs WHERE workflow_id = {wf}"))
            .await,
        "form"
    );
    assert_eq!(
        t.sql_text("SELECT outcome || ' ' || resolved_by FROM submissions")
            .await,
        "filled person:member@example.com"
    );
    assert_eq!(
        t.page_post(path, "member", &format!("choice=contact-{bo}"))
            .await
            .0,
        StatusCode::SEE_OTHER,
        "already handled"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'form_submitted'")
            .await,
        1
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!page.contains("Needs a look"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_with_an_unreadable_phone_waits_and_one_without_a_way_to_reply_keeps_nothing() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    // A visitor is waiting on both: the page asks them to fix it, so nothing is kept.
    let bad_email = w.form(
        &key,
        ago_ms(2_000),
        &[
            ("name", "Only A Name"),
            ("email", "not an email"),
            ("message", "hello"),
        ],
    );
    let neither = w.form(
        &key,
        ago_ms(1_500),
        &[("name", "Second"), ("message", "buy pills")],
    );
    w.form(
        &key,
        ago_ms(1_000),
        &[("name", "Third"), ("phone", "call me")],
    );
    w.arrive(&t).await;
    assert_eq!(w.outcome(&bad_email), "bad_email");
    assert_eq!(w.outcome(&neither), "empty");
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(
        t.sql_text("SELECT group_concat(outcome || ' ' || answers, ',') FROM submissions")
            .await,
        "needs_review {\"name\":\"Third\",\"phone\":\"call me\"}"
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("Check the email or phone.") && page.contains("Third"));
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=ignore")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(outcome) FROM submissions")
            .await,
        "ignored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_is_recorded_only_when_ticked_with_the_wording_shown() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let (other, _) = t.form_at("Other").await;
    t.edit_form(other, &[], Some("Other words."), true).await;
    let other_consent = t.consent_id(other).await;
    t.edit_form(form, &[], Some("Text me about my order."), true)
        .await;
    let first = t.consent_id(form).await;
    t.edit_form(form, &[], Some("Text me deals."), true).await;
    let second = t.consent_id(form).await;
    assert_ne!(first, second);
    // The snippet's box carries the wording's id.
    let (_, _, snippet) = t
        .get(
            &format!("/settings/forms/{form}/snippet"),
            Some(&t.person("admin")),
        )
        .await;
    assert!(
        snippet.contains(&format!(
            "name=&quot;consent&quot; value=&quot;{second}&quot;"
        )),
        "{snippet}"
    );
    let mut w = Strangers::new();
    let mut tick = 0;
    let mut post = |email: &str, phone: &str, consent: Option<String>| {
        tick += 1;
        let mut p = vec![("email", email.to_owned()), ("phone", phone.to_owned())];
        if let Some(c) = consent {
            p.push(("consent", c));
        }
        let pairs: Vec<(&str, &str)> = p.iter().map(|(k, v)| (*k, v.as_str())).collect();
        w.form(&key, ago_ms(10_000) + tick, &pairs);
    };
    post("old@example.com", "+15550100001", Some(first.to_string()));
    post("new@example.com", "+15550100002", Some(second.to_string()));
    post("none@example.com", "+15550100003", None);
    post("bogus@example.com", "+15550100004", Some("999".into()));
    post(
        "other@example.com",
        "+15550100005",
        Some(other_consent.to_string()),
    );
    post("word@example.com", "+15550100006", Some("yes".into()));
    w.arrive(&t).await;
    let tr = &t;
    let consent = |email: &str| {
        let sql = format!(
            "SELECT text_consent || '|' || coalesce(text_consent_note, '') FROM contacts WHERE email = '{email}'"
        );
        async move { tr.sql_text(&sql).await }
    };
    let old = consent("old@example.com").await;
    assert!(
        old.starts_with("yes|Contact us form, ")
            && old.ends_with(": \u{201c}Text me about my order.\u{201d}"),
        "{old}"
    );
    assert!(
        consent("new@example.com")
            .await
            .ends_with("\u{201c}Text me deals.\u{201d}")
    );
    for email in [
        "none@example.com",
        "bogus@example.com",
        "other@example.com",
        "word@example.com",
    ] {
        assert_eq!(consent(email).await, "none|", "{email}");
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM submissions WHERE consent_id IS NOT NULL")
            .await,
        2
    );

    // Consent is for the number typed next to the box: a contact matched by email with
    // another number does not get it.
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET phone = '+15550100009' WHERE id = {ada}"
    ))
    .await;
    w.form(
        &key,
        ago_ms(5_000),
        &[
            ("email", "ada@example.com"),
            ("phone", "+15550100010"),
            ("consent", &second.to_string()),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(consent("ada@example.com").await, "none|");
    // With the box turned off, an old snippet's ticked box records nothing.
    t.edit_form(form, &[], None, true).await;
    w.form(
        &key,
        ago_ms(4_000),
        &[
            ("email", "off@example.com"),
            ("phone", "+15550100011"),
            ("consent", &second.to_string()),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(consent("off@example.com").await, "none|");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spam_unknown_and_malformed_requests_are_dropped() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let (off, off_key) = t.form_at("Off").await;
    t.edit_form(off, &[], None, false).await;
    let mut w = Strangers::new();
    let at = ago_ms(10_000);
    let honeypot = w.form(
        &key,
        at,
        &[
            ("email", "bot@example.com"),
            ("website", "http://spam.example"),
        ],
    );
    let disabled = w.form(&off_key, at + 1, &[("email", "late@example.com")]);
    let unknown = w.form(
        "NoSuchFormKey000000000",
        at + 2,
        &[("email", "x@example.com")],
    );
    let get = w.hold(
        "form",
        &key,
        at + 3,
        "GET",
        "application/x-www-form-urlencoded",
        b"email=y%40example.com",
    );
    let json_post = w.hold(
        "form",
        &key,
        at + 4,
        "POST",
        "application/json",
        b"{\"email\":\"z@example.com\"}",
    );
    let hook = w.hold(
        "hook",
        "SomeConnectionKey",
        at + 6,
        "POST",
        "application/json",
        b"{}",
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    for (id, outcome) in [
        (honeypot, "spam"),
        (disabled, "off"),
        (unknown, "unknown_form"),
        (get, "not_a_form"),
        (json_post, "not_a_form"),
        (hook, "no_connection"),
    ] {
        assert_eq!(w.outcome(&id), outcome, "{id}");
    }
    // Spam keeps no answers, and an off form keeps nothing at all.
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(answers) FROM submissions WHERE form_id IN ({form}, {off})"
        ))
        .await,
        "{}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_per_form_limit_holds_across_a_restart() {
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    let t = setup_at(path.clone(), key.clone()).await;
    let (form, form_key) = t.form_at("Contact us").await;
    let (_, other_key) = t.form_at("Other").await;
    let base = ago_ms(3 * 3_600_000);
    let mut w = Strangers::new();
    for i in 0..61 {
        w.form(
            &form_key,
            base + i * 1_000,
            &[("email", &format!("p{i}@example.com"))],
        );
    }
    w.form(&other_key, base + 61_000, &[("email", "other@example.com")]);
    w.arrive(&t).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM submissions WHERE form_id = {form} AND outcome = 'held'"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts").await,
        61,
        "60 from the form, 1 from the other form"
    );
    t.db.close().await;
    drop(t);
    let t = setup_at(path, key).await;
    w.form(
        &form_key,
        base + 62_000,
        &[("email", "after-restart@example.com")],
    );
    w.form(
        &form_key,
        base + 3_600_000 + 1_000,
        &[("email", "next-hour@example.com")],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'after-restart@example.com'")
            .await,
        0
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'next-hour@example.com'")
            .await,
        1
    );
    // Held answers are kept whole.
    assert_eq!(
        t.sql_text("SELECT group_concat(answers, ' ') FROM submissions WHERE outcome = 'held'")
            .await,
        "{\"email\":\"p60@example.com\"} {\"email\":\"after-restart@example.com\"}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_text_is_cut_and_never_reflected_unescaped() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(form, &[("company", "optional")], None, true)
        .await;
    let mut w = Strangers::new();
    let script = format!("<script>alert(1)</script>{}", "x".repeat(7_000));
    w.form(
        &key,
        ago_ms(2_000),
        &[
            ("name", &script),
            ("phone", "not-a-number"),
            ("company", "<img src=x onerror=alert(1)>"),
            ("message", &script),
        ],
    );
    // A phone that can't be read, so it waits on Today with its text shown.
    w.arrive(&t).await;
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!page.contains("<script>alert"), "{page}");
    assert!(
        page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{page}"
    );
    let answers = t.sql_text("SELECT answers FROM submissions").await;
    let v: Value = serde_json::from_str(&answers).unwrap();
    assert_eq!(v["name"].as_str().unwrap().chars().count(), 200);
    assert_eq!(v["message"].as_str().unwrap().chars().count(), 3_000);
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=new")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t.get("/contacts/1", Some(&t.person("member"))).await;
    assert!(!page.contains("<script>alert") && !page.contains("<img src=x"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_from_someone_new_waits_on_today_and_never_becomes_a_contact_by_itself() {
    let t = setup().await;
    let added = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "new", "next": null } } }),
        )
        .await;
    assert_eq!(
        t.reply("email", "Stranger@Example.com", "Who are you?\nSecond line")
            .await,
        None
    );
    assert_eq!(
        t.reply("email", "stranger@example.com", "Hello again")
            .await,
        None
    );
    assert_eq!(
        t.reply("text", "+1 555 010 0300", "Is this the shop?")
            .await,
        None
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM events").await, 0);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("Replies from someone new")
            && page.contains("stranger@example.com")
            && page.contains("Is this the shop?")
    );
    assert!(!page.contains("Nothing needs you"));
    // A known sender goes to their contact, not Today.
    let known = t.contact_at("known@example.com", ADMIN, T0).await;
    assert_eq!(
        t.reply("email", "known@example.com", "Thanks").await,
        Some(known)
    );
    assert_eq!(
        t.sql_text("SELECT cause || ' ' || actor FROM events WHERE type = 'contact_replied'")
            .await,
        "inbound provider"
    );

    let first = t
        .sql_i64("SELECT min(id) FROM messages WHERE from_addr = 'stranger@example.com'")
        .await;
    assert_eq!(
        t.page_post(&format!("/today/senders/{first}"), "viewer", "choice=add")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, to) = t
        .page_post(&format!("/today/senders/{first}"), "member", "choice=add")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let id = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'stranger@example.com'")
        .await;
    assert_eq!(to, format!("/conversations/{id}#latest"));
    assert_eq!(
        t.sql_text(&format!(
            "SELECT source || ' ' || owner_email FROM contacts WHERE id = {id}"
        ))
        .await,
        "inbound member@example.com"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM messages WHERE contact_id = {id}"
        ))
        .await,
        2,
        "both replies join the contact"
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {added} AND contact_id = {id}"
        ))
        .await,
        0,
        "no Contact added work"
    );
    let text = t
        .sql_i64("SELECT id FROM messages WHERE channel = 'text'")
        .await;
    assert_eq!(
        t.page_post(&format!("/today/senders/{text}"), "member", "choice=ignore")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!page.contains("Replies from someone new"), "{page}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE phone IS NOT NULL")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsubscribe_held_while_asleep_is_applied_by_its_own_time() {
    let t = setup().await;
    let at = ago_ms(60_000);
    t.sql(&format!(
        "INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES ('Tok0000000000000000001', 'email', 'ada@example.com', 1), ('Tok0000000000000000002', 'email', 'bo@example.com', 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'bo@example.com', 'in', 'staff', {}, 1);",
        at + 10
    ))
    .await;
    let mut w = Strangers::new();
    let scanner = w.hold(
        "unsubscribe",
        "Tok0000000000000000001",
        at - 1,
        "GET",
        "text/plain",
        b"",
    );
    w.hold(
        "unsubscribe",
        "Tok0000000000000000001",
        at,
        "POST",
        "application/x-www-form-urlencoded",
        b"List-Unsubscribe=One-Click",
    );
    w.hold(
        "unsubscribe",
        "Tok0000000000000000002",
        at,
        "POST",
        "application/x-www-form-urlencoded",
        b"List-Unsubscribe=One-Click",
    );
    w.hold(
        "unsubscribe",
        "NoSuchToken",
        at,
        "POST",
        "application/x-www-form-urlencoded",
        b"",
    );
    w.arrive(&t).await;
    assert_eq!(w.outcome(&scanner), "not_post");
    assert_eq!(t.sql_text("SELECT state || ' ' || source || ' ' || event_at FROM opt_outs WHERE address = 'ada@example.com'").await, format!("out unsubscribe {at}"));
    // Bo opted back in after the click, so the late delivery does not undo it.
    assert_eq!(
        t.sql_text("SELECT state FROM opt_outs WHERE address = 'bo@example.com'")
            .await,
        "in"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM opt_outs").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forms_settings_are_for_admins_and_work_without_scripts() {
    let t = setup().await;
    for role in ["viewer", "member"] {
        assert_eq!(
            t.get("/settings/forms", Some(&t.person(role))).await.0,
            StatusCode::FORBIDDEN,
            "{role}"
        );
        assert_eq!(
            t.page_post("/settings/forms", role, "").await.0,
            StatusCode::FORBIDDEN,
            "{role}"
        );
    }
    let (status, to) = t.page_post("/settings/forms", "admin", "").await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/forms/1?new")
    );
    let admin = t.person("admin");
    let (_, _, list) = t.get("/settings/forms", Some(&admin)).await;
    assert!(list.contains("Website form"));
    let (_, _, page) = t.get("/settings/forms/1", Some(&admin)).await;
    assert!(page.contains("name=\"field_email\"") && page.contains("Consent wording"));
    let (status, page) = t
        .page_post(
            "/settings/forms/1",
            "admin",
            "name=Quote&field_email=off&field_phone=off",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Show email or phone so answers can find their contact.")
            && page.contains("value=\"Quote\"")
    );
    let (status, page) = t
        .page_post(
            "/settings/forms/1",
            "admin",
            "name=Quote&field_email=required&consent_on=yes&consent_text=Texts+ok",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Show the phone field to ask for consent to texts."));
    assert_eq!(
        t.page_post(
            "/settings/forms/1",
            "member",
            "name=Quote&field_email=required"
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, _) = t
        .post_form(
            "/settings/forms/1",
            &admin,
            Some("https://sibling.example"),
            Some("same-site"),
            "name=X&field_email=required",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, to) = t
        .page_post("/settings/forms/1", "admin", "name=Get+a+quote&field_name=required&field_email=required&field_phone=optional&field_company=optional&field_message=off&field_owner=required&consent_on=yes&consent_text=I+agree+to+texts+%3Cb%3E&enabled=yes")
        .await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/settings/forms/1?saved=1")
    );
    let fields = t.sql_text("SELECT fields FROM forms WHERE id = 1").await;
    assert!(
        !fields.contains("owner") && fields.contains("\"message\":\"off\""),
        "{fields}"
    );
    let (_, _, page) = t.get("/settings/forms/1/snippet", Some(&admin)).await;
    let key = t.sql_text("SELECT key FROM forms WHERE id = 1").await;
    // The snippet is shown escaped inside a text box; read it back as the person would copy it.
    let start = page.find("<textarea").unwrap();
    let raw =
        &page[page[start..].find('>').unwrap() + start + 1..page.find("</textarea>").unwrap()];
    let code = raw
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&");
    assert!(
        code.contains(&format!("action=\"{ISS}/f/{key}\"")),
        "{code}"
    );
    assert!(code.contains("<p hidden><label>Leave this empty <input name=\"website\" tabindex=\"-1\" autocomplete=\"off\"></label></p>"), "{code}");
    assert!(
        code.contains("I agree to texts &lt;b&gt;"),
        "the wording is escaped in the snippet: {code}"
    );
    assert!(code.contains("name=\"company\"") && !code.contains("name=\"message\""));
    assert!(!code.contains("<script") && !code.contains("style=") && !code.contains("_next"));
    assert!(
        page.contains("data-copy=\"snippet\" hidden"),
        "Copy appears only with scripts"
    );
    assert_eq!(key.len(), 22);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_can_only_name_a_form_that_exists() {
    let t = setup().await;
    let (form, _) = t.form_at("Contact us").await;
    let check = |id: Value| {
        let def = json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": id }], "start": "a", "nodes": { "a": { "type": "stop" } } });
        t.db.call(move |c| engine::validate(c, &def))
    };
    assert!(check(json!(form)).await.unwrap().is_empty());
    assert!(check(Value::Null).await.unwrap().is_empty());
    for bad in [json!(999), json!("1"), json!(1.5)] {
        assert_eq!(
            check(bad.clone()).await.unwrap(),
            vec![("trigger".to_owned(), "That form doesn't exist.")],
            "{bad}"
        );
    }
}

#[test]
fn an_h6_database_upgrades_to_forms_with_its_data() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..7]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, email, phone, source, text_consent, created_at, updated_at) VALUES ('Ada', 'ada@example.com', '+15550100199', 'manual', 'yes', 1, 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'gone@example.com', 'out', 'staff', 1, 1);
         INSERT INTO events (type, contact_id, data, actor, cause, created_at) VALUES ('started_by_hand', 1, '{}', 'person:a@example.com', 'person', 1);
         INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at) VALUES (1, 1, '{}', 'person:a@example.com', 1);
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at) VALUES (1, 1, 1, 1, 'person', 'waiting', 'b', 5, 1);",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        one("SELECT first_name || email || phone || text_consent FROM contacts"),
        "Adaada@example.com+15550100199yes"
    );
    assert_eq!(
        one("SELECT state || node_id || due_at FROM runs"),
        "waitingb5"
    );
    assert_eq!(one("SELECT address FROM opt_outs"), "gone@example.com");
    assert_eq!(
        c.query_row("SELECT count(*) FROM forms", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        db::MIGRATIONS.len() as i64
    );
    // A consent wording, once shown, never changes.
    c.execute_batch("INSERT INTO forms (key, name, fields, created_at, updated_at) VALUES ('aaaaaaaaaaaaaaaaaaaaaa', 'F', '{}', 1, 1); INSERT INTO form_consents (form_id, text, created_at) VALUES (1, 'Yes', 1);").unwrap();
    assert!(
        c.execute("UPDATE form_consents SET text = 'No'", [])
            .is_err()
    );
    assert!(c.execute("DELETE FROM form_consents", []).is_err());
}

/// H7 page and delivery budgets, release build: `scripts/bench.sh`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_forms_and_inbox() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(
        form,
        &[("company", "optional")],
        Some("I agree to receive text messages."),
        true,
    )
    .await;
    let admin = t.person("admin");
    for (name, path) in [
        ("form settings", format!("/settings/forms/{form}")),
        ("snippet", format!("/settings/forms/{form}/snippet")),
    ] {
        let (p50, p99, gzip) = measure_page(&t, &path, &admin).await;
        println!("BENCH {name}: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes");
        assert!(p50 < 2_000, "{name} p50 {p50} us");
    }
    let mut w = Strangers::new();
    let mut one = Vec::new();
    for i in 0..200 {
        w.form(
            &key,
            ago_ms(100_000) + i,
            &[
                ("name", "Ada Lane"),
                ("email", &format!("one{i}@example.com")),
                ("phone", &format!("+1555020{i:04}")),
                ("message", "Please call me back about a quote."),
            ],
        );
        let start = std::time::Instant::now();
        w.arrive(&t).await;
        one.push(start.elapsed());
    }
    one.sort();
    println!(
        "BENCH a submission applied (new contact): p50 {} us, p99 {} us",
        one[100].as_micros(),
        one[197].as_micros()
    );
    let mut hundred = Vec::new();
    for round in 0..10 {
        for i in 0..100 {
            w.form(
                &key,
                ago_ms(50_000) + round * 100 + i,
                &[
                    ("name", "Bo Lane"),
                    ("email", &format!("r{round}-{i}@example.com")),
                    ("message", "Hello"),
                ],
            );
        }
        let start = std::time::Instant::now();
        w.arrive(&t).await;
        hundred.push(start.elapsed());
    }
    hundred.sort();
    println!(
        "BENCH 100 submissions applied: p50 {} us, max {} us",
        hundred[5].as_micros(),
        hundred[9].as_micros()
    );
    t.db.call(|c| {
        let tx = c.transaction()?;
        for i in 0..200 {
            inbox::receive_reply(
                &tx,
                &inbox::Reply {
                    channel: "email",
                    from: &format!("stranger{i}@example.com"),
                    to: "shop@example.com",
                    subject: "",
                    body: "Hello, is this still available? I saw your sign in the window.",
                    in_reply_to: None,
                    connection_id: None,
                    provider_id: None,
                    mail_id: None,
                    mail_refs: None,
                    automated: false,
                    auto_reply: false,
                    no_auto: false,
                    at: T0 + i,
                    checked: true,
                },
                T0,
            )?;
        }
        tx.commit()
    })
    .await
    .unwrap();
    let member = t.person("member");
    let (p50, p99, gzip) = measure_page(&t, "/today", &member).await;
    println!(
        "BENCH Today with 200 unknown senders, 25 a page: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
    );
    let (_, _, plain) = t.get("/today", Some(&member)).await;
    println!("BENCH Today html {} bytes uncompressed", plain.len());
    assert!(p50 < 2_000, "Today p50 {p50} us");
}

/// Serves the H7 screens with seeded data for screenshots, signed in as the made-up admin, on
/// 0.0.0.0:48490 for `SCREENS_SECS` seconds (default 300). Not a check: run it on purpose,
/// in the build image with that port published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_h7() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(
        form,
        &[("company", "optional")],
        Some("I agree to receive text messages about my request."),
        true,
    )
    .await;
    t.form_at("Get a quote").await;
    let ada = t.contact_at("ada.lane@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo.reyes@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET first_name = 'Ada', last_name = 'Lane' WHERE id = {ada};
         UPDATE contacts SET first_name = 'Bo', last_name = 'Reyes', phone = '+15550104412' WHERE id = {bo};"
    ))
    .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(2 * 3_600_000),
        &[
            ("name", "Ada Reyes"),
            ("email", "ada.lane@example.com"),
            ("phone", "+1 555 010 4412"),
            ("message", "Can someone call me about the kitchen quote?"),
        ],
    );
    w.arrive(&t).await;
    // A returning customer whose contact was archived, and a form under a flood.
    let cy = t.contact_at("cy.okafor@example.com", ADMIN, T0).await;
    t.sql(&format!("UPDATE contacts SET first_name = 'Cy', last_name = 'Okafor', archived_at = 1 WHERE id = {cy}")).await;
    w.form(
        &key,
        ago_ms(50 * 60_000),
        &[
            ("name", "Cy Okafor"),
            ("email", "cy.okafor@example.com"),
            ("message", "Back for another order"),
        ],
    );
    w.arrive(&t).await;
    let (_, quote) =
        t.db.call(|c| {
            let id = c.query_row("SELECT id FROM forms WHERE name = 'Get a quote'", [], |r| {
                r.get::<_, i64>(0)
            })?;
            Ok((id, inbox::form(c, id)?.unwrap().key))
        })
        .await
        .unwrap();
    let start = ago_ms(20 * 60_000);
    bots(&t, &mut w, &quote, start).await;
    for (i, (name, email)) in [
        ("Real Buyer", "buyer@example.com"),
        ("Bot", "bot99@spam.example"),
        ("Lee Park", "lee.park@example.com"),
    ]
    .into_iter()
    .enumerate()
    {
        w.form(
            &quote,
            start + 70_000 + i as i64,
            &[
                ("name", name),
                ("email", email),
                ("message", "Could you send a quote for a kitchen?"),
            ],
        );
    }
    w.arrive(&t).await;
    let now = highwest::now_ms();
    for (channel, from, body, ago) in [
        (
            "email",
            "maria.gomez@example.com",
            "Hi, do you have any openings next week?",
            40 * 60_000,
        ),
        (
            "text",
            "+15550107788",
            "Is this the right number for the bakery?",
            3 * 3_600_000,
        ),
    ] {
        t.db.call(move |c| {
            inbox::receive_reply(
                c,
                &inbox::Reply {
                    channel,
                    from,
                    to: "shop@example.com",
                    subject: "",
                    body,
                    in_reply_to: None,
                    connection_id: None,
                    provider_id: None,
                    mail_id: None,
                    mail_refs: None,
                    automated: false,
                    auto_reply: false,
                    no_auto: false,
                    at: now - ago,
                    checked: true,
                },
                now,
            )
        })
        .await
        .unwrap();
    }
    let app = t.app.clone();
    let signer = t.key.clone();
    let proxy = Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer) = (app.clone(), signer.clone());
        async move {
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("admin"));
            req.headers_mut()
                .insert("x-tent-identity", tok.parse().unwrap());
            app.oneshot(req).await.unwrap()
        }
    });
    let l = tokio::net::TcpListener::bind("0.0.0.0:48490")
        .await
        .unwrap();
    let secs = std::env::var("SCREENS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    tokio::select! {
        _ = async { axum::serve(l, proxy).await.unwrap() } => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

/// The exact body headless Chrome sent when the snippet, pasted into a plain static page,
/// was filled in and submitted (captured for H7).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_post_from_the_snippet_is_read_as_typed() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(
        form,
        &[("company", "optional")],
        Some("Texts are fine."),
        true,
    )
    .await;
    assert_eq!(t.consent_id(form).await, 1);
    let mut w = Strangers::new();
    w.hold("form", &key, ago_ms(1_000), "POST", "application/x-www-form-urlencoded",
        b"name=Ada+Lane+%26+Co&email=ada%40example.com&phone=%2B1+555+010+0199&company=&message=Hi+%2B1+%3D+ok%3F&consent=1&website=");
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT first_name || '|' || last_name || '|' || email || '|' || phone || '|' || text_consent FROM contacts").await,
        "Ada|Lane & Co|ada@example.com|+15550100199|yes"
    );
    assert_eq!(t.sql_text("SELECT body FROM notes").await, "Hi +1 = ok?");
}

// ---- Opus review of H7: strangers' requests and addresses ----

async fn form_with_phone_and_consent(t: &T) -> (i64, String, i64) {
    let (form, key) = t.form_at("Contact us").await;
    t.edit_form(
        form,
        &[("phone", "optional")],
        Some("I agree to texts."),
        true,
    )
    .await;
    let cid = t.consent_id(form).await;
    (form, key, cid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_who_knows_an_email_cannot_attach_their_phone_and_consent() {
    let t = setup().await;
    let (_, key, cid) = form_with_phone_and_consent(&t).await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lane&email=ada%40example.com",
    )
    .await;
    let mut w = Strangers::new();
    let cid = cid.to_string();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Mallory"),
            ("email", "ada@example.com"),
            ("phone", "+15550001111"),
            ("consent", &cid),
        ],
    );
    w.arrive(&t).await;
    let got = t
        .sql_text("SELECT coalesce(phone, '-') || ' ' || text_consent FROM contacts WHERE email = 'ada@example.com'")
        .await;
    assert_eq!(got, "- none", "stranger's phone and consent landed on Ada");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_who_knows_a_phone_cannot_attach_their_email() {
    let t = setup().await;
    let (_, key, _) = form_with_phone_and_consent(&t).await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lane&phone=%2B15550002222",
    )
    .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("email", "mallory@evil.example"),
            ("phone", "+1 555 000 2222"),
        ],
    );
    w.arrive(&t).await;
    let got = t
        .sql_text("SELECT coalesce(email, '-') FROM contacts WHERE phone = '+15550002222'")
        .await;
    assert_eq!(got, "-", "stranger's email landed on Ada");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_matched_contacts_consent_is_never_changed_by_a_form() {
    // One match "never changes owner or consent".
    let t = setup().await;
    let (_, key, cid) = form_with_phone_and_consent(&t).await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lane&phone=%2B15550003333",
    )
    .await;
    let mut w = Strangers::new();
    let cid = cid.to_string();
    w.form(
        &key,
        ago_ms(1_000),
        &[("phone", "+15550003333"), ("consent", &cid)],
    );
    w.arrive(&t).await;
    let got = t
        .sql_text("SELECT text_consent FROM contacts WHERE phone = '+15550003333'")
        .await;
    assert_eq!(got, "none", "a stranger opted Ada's number in to texts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stranger_text_is_escaped_and_never_a_live_link() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    let evil = "<img src=x onerror=alert(1)> https://evil.example/x <a href=\"https://evil.example\">click</a>";
    w.form(
        &key,
        ago_ms(2_000),
        &[
            ("name", "<b>Bob</b> Lee"),
            ("email", "bob@example.com"),
            ("message", evil),
        ],
    );
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "<script>alert(2)</script>"),
            ("phone", "nobody"),
            ("message", evil),
        ],
    );
    w.arrive(&t).await;
    let id = first_contact_id(&t).await;
    let (_, _, page) = t
        .get(&format!("/contacts/{id}"), Some(&t.person("member")))
        .await;
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    for (what, body) in [("contact page", &page), ("today", &today)] {
        assert!(!body.contains("<img src=x"), "{what}");
        assert!(!body.contains("<b>Bob"), "{what}");
        assert!(!body.contains("<script>alert"), "{what}");
        assert!(!body.contains("href=\"https://evil"), "{what}");
    }
    assert!(today.contains("Needs a look"));
}

// Opus review of H7: attack tests still failing at 13a558e + review fixes. Append to tests/app.rs;
// they use review_form_with_phone_and_consent = form_with_phone_and_consent in the pushed tests.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_one_visitor_filling_the_hourly_limit_does_not_lose_a_real_lead_unseen() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let mut w = Strangers::new();
    let start = ago_ms(30 * 60_000);
    for i in 0..60 {
        w.form(
            &key,
            start + i * 1_000,
            &[("name", "Bot"), ("email", &format!("bot{i}@spam.example"))],
        );
    }
    w.form(
        &key,
        start + 120_000,
        &[
            ("name", "Real Lead"),
            ("email", "buyer@example.com"),
            ("message", "Please call me"),
        ],
    );
    w.arrive(&t).await;
    let answers = t
        .sql_text("SELECT answers || ' ' || outcome FROM submissions ORDER BY id DESC LIMIT 1")
        .await;
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    println!("last submission: {answers}");
    assert!(
        answers.contains("buyer@example.com") || today.contains("set aside"),
        "the real lead was dropped with no trace on Today: {answers}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_lead_for_an_archived_contact_is_not_hidden() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    t.add(
        "member",
        "first_name=Ada&last_name=Lane&email=ada%40example.com",
    )
    .await;
    let id = first_contact_id(&t).await;
    let tok = t.person("member");
    t.post_form(
        &format!("/contacts/{id}/archive"),
        &tok,
        Some(ISS),
        Some("same-origin"),
        "",
    )
    .await;
    assert!(
        t.sql_i64("SELECT archived_at IS NOT NULL FROM contacts")
            .await
            == 1
    );
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("email", "ada@example.com"),
            ("message", "I want to buy again"),
        ],
    );
    w.arrive(&t).await;
    let outcome = t.sql_text("SELECT outcome FROM submissions").await;
    let archived = t
        .sql_i64("SELECT archived_at IS NOT NULL FROM contacts")
        .await;
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    println!("outcome={outcome} still_archived={archived}");
    assert!(
        archived == 0 || outcome == "needs_review" || today.contains("I want to buy"),
        "a returning customer's lead went to a hidden archived contact"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_phone_typed_without_a_country_code_is_kept_somewhere_visible() {
    let t = setup().await;
    let (_, key, _) = form_with_phone_and_consent(&t).await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Bea Ray"),
            ("email", "bea@example.com"),
            ("phone", "(555) 010-9999"),
        ],
    );
    w.arrive(&t).await;
    let id = first_contact_id(&t).await;
    let (_, _, page) = t
        .get(&format!("/contacts/{id}"), Some(&t.person("member")))
        .await;
    assert!(
        page.contains("010-9999") || page.contains("0109999"),
        "the typed phone is nowhere on the contact page"
    );
}

// ---- Rulings on the H7 review: floods hold leads, archived contacts wait for a person ----------

async fn bots(t: &T, w: &mut Strangers, key: &str, start: i64) {
    for i in 0..60 {
        w.form(
            key,
            start + i * 1_000,
            &[("name", "Bot"), ("email", &format!("bot{i}@spam.example"))],
        );
    }
    w.arrive(t).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_holds_real_leads_whole_until_a_person_looks() {
    let t = setup().await;
    let (form, key, consent) = form_with_phone_and_consent(&t).await;
    let wf = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": form }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "lead", "next": null } } }))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let mut w = Strangers::new();
    let start = ago_ms(30 * 60_000);
    bots(&t, &mut w, &key, start).await;
    let runs = t
        .sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf}"
        ))
        .await;
    w.form(
        &key,
        start + 120_000,
        &[
            ("name", "Real Lead"),
            ("email", "buyer@example.com"),
            ("phone", "+15550100777"),
            ("message", "Please call me"),
            ("consent", &consent.to_string()),
        ],
    );
    w.form(
        &key,
        start + 121_000,
        &[
            ("name", "Eve"),
            ("email", "ada@example.com"),
            ("message", "Me again"),
        ],
    );
    w.arrive(&t).await;
    // Held: kept whole, nothing changed, nothing started.
    assert_eq!(t.sql_text("SELECT group_concat(outcome) FROM (SELECT outcome FROM submissions ORDER BY id DESC LIMIT 2)").await, "held,held");
    assert!(
        t.sql_text("SELECT answers FROM submissions WHERE outcome = 'held' ORDER BY id LIMIT 1")
            .await
            .contains("Please call me")
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'buyer@example.com'")
            .await,
        0
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM notes WHERE contact_id = {ada}"
        ))
        .await,
        0
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf}"
        ))
        .await,
        runs
    );

    let (_, _, today) = t.get("/today", Some(&t.person("viewer"))).await;
    assert!(
        today.contains("Contact us is getting a lot of answers.")
            && today.contains("2 are waiting."),
        "{today}"
    );
    assert!(
        !today.contains("Real Lead"),
        "one row per form, not one per answer"
    );
    let (status, _, review) = t
        .get(&format!("/today/held/{form}"), Some(&t.person("viewer")))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        review.contains("Real Lead")
            && review.contains("Answers waiting here are removed 30 days after they arrive.")
    );
    assert!(
        !review.contains("Ignore all") && !review.contains("value=\"release\""),
        "a viewer gets no buttons"
    );
    let held = t
        .sql_i64("SELECT min(id) FROM submissions WHERE outcome = 'held'")
        .await;
    let path = format!("/today/answers/{held}");
    assert_eq!(
        t.page_post(&path, "viewer", "choice=release").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_post(&path, "member", &format!("choice=contact-{ada}"))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a held answer goes through matching, not a chosen contact"
    );
    let back = format!("/today/held/{form}");
    assert_eq!(
        t.page_post(
            &path,
            "member",
            &format!("choice=release&back={}", url(&back))
        )
        .await,
        (StatusCode::SEE_OTHER, back.clone())
    );
    // Exactly like a normal submission: a new contact, consent with the wording shown then, cause form.
    let buyer = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'buyer@example.com'")
        .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT source || ' ' || text_consent FROM contacts WHERE id = {buyer}"
        ))
        .await,
        "form yes"
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(cause) FROM runs WHERE workflow_id = {wf} AND contact_id = {buyer}"
        ))
        .await,
        "form"
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT outcome FROM submissions WHERE id = {held}"
        ))
        .await,
        "created"
    );
    // The other matches Ada: filled, never her consent or address.
    let other = held + 1;
    assert_eq!(
        t.page_post(
            &format!("/today/answers/{other}"),
            "member",
            "choice=release&back=https://evil.example/"
        )
        .await,
        (StatusCode::SEE_OTHER, "/today".into())
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM notes WHERE contact_id = {ada}"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT outcome FROM submissions WHERE id = {other}"
        ))
        .await,
        "filled"
    );
    assert_eq!(
        t.page_post(&path, "member", "choice=release").await.0,
        StatusCode::SEE_OTHER,
        "already handled"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE email = 'buyer@example.com'")
            .await,
        1
    );
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!today.contains("getting a lot of answers"));
}

fn url(s: &str) -> String {
    s.replace('/', "%2F")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_ceiling_new_answers_are_dropped_and_today_says_so() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let at = ago_ms(10 * 60_000);
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 560)
         INSERT INTO submissions (form_id, inbox_id, answers, outcome, received_at)
           SELECT {form}, 'seed-' || i, '{{\"email\":\"h' || i || '@example.com\"}}', CASE WHEN i <= 60 THEN 'filled' ELSE 'held' END, {at} + i FROM n;"
    ))
    .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        at + 1_000,
        &[("name", "One Too Many"), ("email", "late@example.com")],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT outcome || ' ' || answers FROM submissions ORDER BY id DESC LIMIT 1")
            .await,
        "limited {}"
    );
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        today.contains("500 are waiting. More arrived than we could keep."),
        "{today}"
    );
    assert_eq!(
        t.page_post(&format!("/today/held/{form}/ignore"), "viewer", "")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_post(&format!("/today/held/{form}/ignore"), "member", "")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM submissions WHERE outcome = 'ignored'")
            .await,
        500
    );
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        !today.contains("getting a lot of answers") && today.contains("No contacts yet"),
        "{today}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_answers_go_30_days_after_they_arrive() {
    let t = setup().await;
    let (form, _) = t.form_at("Contact us").await;
    let day = 86_400_000;
    t.sql(&format!(
        "INSERT INTO submissions (form_id, inbox_id, answers, outcome, received_at) VALUES
           ({form}, 'old', '{{\"email\":\"old@example.com\"}}', 'held', {}),
           ({form}, 'new', '{{\"email\":\"new@example.com\"}}', 'held', {});",
        ago_ms(31 * day),
        ago_ms(29 * day)
    ))
    .await;
    // Hidden from screens and refused by age even before it is deleted.
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(today.contains("1 is waiting."), "{today}");
    let (_, _, review) = t
        .get(&format!("/today/held/{form}"), Some(&t.person("member")))
        .await;
    assert!(!review.contains("old@example.com") && review.contains("new@example.com"));
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=release")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    // The next form post removes it, even one to no form.
    let mut w = Strangers::new();
    w.form("NoSuchFormKey000000000", highwest::now_ms(), &[]);
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT group_concat(inbox_id) FROM submissions")
            .await,
        "new"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archived_contact_who_writes_again_waits_for_a_person() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let wf = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "form_submitted" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "lead", "next": null } } }),
        )
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    let bo = t.contact_at("bo@example.com", ADMIN, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET archived_at = 1 WHERE id IN ({ada}, {bo})"
    ))
    .await;
    let mut w = Strangers::new();
    w.form(
        &key,
        ago_ms(3_000),
        &[
            ("email", "ADA@example.com"),
            ("message", "I want to buy again"),
        ],
    );
    w.form(
        &key,
        ago_ms(2_000),
        &[("email", "ada@example.com"), ("message", "Hello?")],
    );
    w.form(
        &key,
        ago_ms(1_000),
        &[("email", "bo@example.com"), ("message", "Spam")],
    );
    w.arrive(&t).await;
    assert_eq!(
        t.sql_text("SELECT group_concat(outcome) FROM submissions")
            .await,
        "needs_review,needs_review,needs_review"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE archived_at IS NULL")
            .await,
        0,
        "a post never restores"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM notes").await, 0);
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {wf}"
        ))
        .await,
        0
    );
    let (_, _, today) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        today.contains("Archived contact</a> wrote again.") && today.contains("Restore and add"),
        "{today}"
    );
    assert_eq!(
        t.page_post(
            "/today/answers/1",
            "viewer",
            &format!("choice=contact-{ada}")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=new")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=release")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "only a held answer is released"
    );
    assert_eq!(
        t.page_post(
            "/today/answers/1",
            "member",
            &format!("choice=contact-{ada}")
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT coalesce(archived_at, 'live') FROM contacts WHERE id = {ada}"
        ))
        .await,
        "live"
    );
    assert_eq!(
        t.sql_text(&format!("SELECT body FROM notes WHERE contact_id = {ada}"))
            .await,
        "I want to buy again"
    );
    assert_eq!(
        t.sql_text(&format!("SELECT cause FROM runs WHERE workflow_id = {wf}"))
            .await,
        "form"
    );
    // Ignored: Bo stays archived and untouched.
    assert_eq!(
        t.page_post("/today/answers/3", "member", "choice=ignore")
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT archived_at IS NOT NULL FROM contacts WHERE id = {bo}"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM notes WHERE contact_id = {bo}"
        ))
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_alike_email_never_matches_or_creates_by_itself() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    t.contact_at("ada@example.com", ADMIN, T0).await;
    let mut w = Strangers::new();
    // A Cyrillic "а" in place of the Latin "a".
    w.form(
        &key,
        ago_ms(1_000),
        &[
            ("name", "Ada"),
            ("email", "\u{0430}da@example.com"),
            ("message", "hi"),
        ],
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM notes").await, 0);
    assert_eq!(
        t.sql_text("SELECT outcome || coalesce(email_match_id, '-') FROM submissions")
            .await,
        "needs_review-"
    );
    assert_eq!(
        t.page_post("/today/answers/1", "member", "choice=release")
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "only a held answer is released"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
}

// ---- H8: email providers, sealed keys and the connection screens. ----

const MG_KEY: &str = "mg-key-SEALED-7d1f";
/// A key the fake's EU address takes and its US address refuses, as Mailgun's do.
const MG_KEY_EU: &str = "mg-key-SEALED-eu-41b2";
const MG_SIGNING: &str = "mg-sign-SEALED-55aa";
const MG_DOMAIN: &str = "mg.lanebakery.example";
const PM_TOKEN: &str = "pm-token-SEALED-c3e9";

/// What the fake provider is told to do, and what it saw.
struct FakeState {
    calls: Vec<String>,
    sends: Vec<Value>,
    /// Status for sends; 200 accepts.
    send_status: u16,
    send_body: Value,
    setup_status: u16,
    /// Mailgun's webhook addresses, by event.
    hooks: std::collections::HashMap<String, Vec<String>>,
    /// Whether `find` sees accepted sends (events and search lag in real life).
    find_visible: bool,
    /// Event records the events API answers, for the start-up backstop and chosen `find` cases.
    events: Vec<Value>,
    events_status: u16,
    /// One page of the events API that fails, with this status.
    fail_page: Option<(usize, u16)>,
    bad_next: Option<String>,
    /// Answer every call with a redirect to this address.
    redirect: Option<String>,
    /// The Mailgun account's routes.
    routes: Vec<Value>,
    /// Statuses for reading routes, and for making or deleting one.
    routes_read: u16,
    routes_write: u16,
    /// What Mailgun says of the domain's MX records, and the status for asking it to look
    /// again.
    mx_valid: bool,
    mx_none: bool,
    /// What Mailgun says of the domain's SPF and DKIM records.
    spf_valid: bool,
    dkim_valid: bool,
    verify_status: u16,
    /// How long every call takes to be answered.
    slow: Duration,
}

/// A local stand-in for Mailgun and Postmark, speaking just enough of each API. Nothing in the
/// test suite talks to a real provider.
#[derive(Clone)]
struct Fake {
    state: Arc<Mutex<FakeState>>,
    url: String,
}

fn fake_form(body: &[u8]) -> Value {
    let mut m = serde_json::Map::new();
    for (k, v) in form_urlencoded::parse(body) {
        m.entry(k.into_owned()).or_insert(v.into_owned().into());
    }
    Value::Object(m)
}

impl Fake {
    async fn start() -> Fake {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Fake {
            state: Arc::new(Mutex::new(FakeState {
                calls: Vec::new(),
                sends: Vec::new(),
                send_status: 200,
                send_body: Value::Null,
                setup_status: 200,
                hooks: Default::default(),
                find_visible: true,
                events: Vec::new(),
                events_status: 200,
                fail_page: None,
                bad_next: None,
                redirect: None,
                routes: Vec::new(),
                routes_read: 200,
                routes_write: 200,
                mx_valid: false,
                mx_none: false,
                spf_valid: false,
                dkim_valid: false,
                verify_status: 200,
                slow: Duration::ZERO,
            })),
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

    fn endpoints(&self) -> highwest::email::Endpoints {
        highwest::email::Endpoints {
            mailgun_us: self.url.clone(),
            mailgun_eu: format!("{}/eu", self.url),
            postmark: format!("{}/pm", self.url),
            twilio: format!("{}/tw", self.url),
            telnyx: format!("{}/tx", self.url),
        }
    }

    fn set(&self, f: impl FnOnce(&mut FakeState)) {
        f(&mut self.state.lock().unwrap());
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn sends(&self) -> Vec<Value> {
        self.state.lock().unwrap().sends.clone()
    }

    async fn answer(&self, req: Request<Body>) -> axum::response::Response {
        use axum::response::IntoResponse;
        let method = req.method().to_string();
        let uri = req.uri().to_string();
        let auth = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let pm = req
            .headers()
            .get("x-postmark-server-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap();
        let slow = self.state.lock().unwrap().slow;
        tokio::time::sleep(slow).await;
        let mut st = self.state.lock().unwrap();
        st.calls.push(format!("{method} {uri}"));
        if let Some(to) = &st.redirect {
            return (StatusCode::FOUND, [(header::LOCATION, to.clone())]).into_response();
        }
        let json = |status: u16, v: Value| {
            (StatusCode::from_u16(status).unwrap(), Json(v)).into_response()
        };
        if let Some(path) = uri.strip_prefix("/pm") {
            if pm != PM_TOKEN {
                return json(401, json!({ "ErrorCode": 10, "Message": "Bad token" }));
            }
            return match (method.as_str(), path.split('?').next().unwrap()) {
                ("GET", "/server") => json(
                    200,
                    json!({ "Name": "Lane", "InboundAddress": "f00d@inbound.postmarkapp.com" }),
                ),
                ("PUT", "/server") | ("POST", "/webhooks") => json(st.setup_status, json!({})),
                ("POST", "/email") => {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    if st.send_status != 200 {
                        return json(st.send_status, st.send_body.clone());
                    }
                    let id = format!("pm-{}", st.sends.len() + 1);
                    st.sends.push(json!({ "id": id, "msg": v }));
                    json(
                        200,
                        json!({ "MessageID": id, "ErrorCode": 0, "Message": "OK" }),
                    )
                }
                ("GET", "/messages/outbound") => {
                    let our = uri
                        .split("metadata_our_id=")
                        .nth(1)
                        .unwrap_or("")
                        .split('&')
                        .next()
                        .unwrap()
                        .to_owned();
                    let found: Vec<Value> = st
                        .sends
                        .iter()
                        .filter(|s| {
                            st.find_visible && s["msg"]["Metadata"]["our_id"] == our.as_str()
                        })
                        .map(|s| json!({ "MessageID": s["id"] }))
                        .collect();
                    json(200, json!({ "TotalCount": found.len(), "Messages": found }))
                }
                _ => json(404, json!({})),
            };
        }
        let path = uri.strip_prefix("/eu").unwrap_or(&uri).to_owned();
        let good = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("api:{MG_KEY}"))
        );
        let good_eu = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("api:{MG_KEY_EU}"))
        );
        if auth != good && !(uri.starts_with("/eu/") && auth == good_eu) {
            return json(401, json!({ "message": "Invalid private key" }));
        }
        let domain_path = format!("/v3/domains/{MG_DOMAIN}");
        let p = path.split('?').next().unwrap();
        if method == "GET" && p.starts_with("/v3/domains/") && !p.ends_with("/webhooks") {
            return if p == domain_path {
                json(
                    200,
                    json!({ "domain": { "name": MG_DOMAIN, "state": "active" } }),
                )
            } else {
                json(404, json!({ "message": "Domain not found" }))
            };
        }
        if p == "/v3/routes" && method == "GET" {
            let skip = path
                .split("skip=")
                .nth(1)
                .and_then(|v| v.split('&').next()?.parse::<usize>().ok())
                .unwrap_or(0);
            let items: Vec<Value> = st.routes.iter().skip(skip).take(100).cloned().collect();
            return json(
                st.routes_read,
                json!({ "total_count": st.routes.len(), "items": items }),
            );
        }
        if p == "/v3/routes" && method == "POST" {
            if st.routes_write != 200 {
                return json(st.routes_write, json!({ "message": "Forbidden" }));
            }
            let f = fake_form(&body);
            let id = format!("4f3bad2335335426750048c{}", st.routes.len());
            let route = json!({ "id": id, "priority": 0, "description": f["description"],
                "expression": f["expression"], "actions": [f["action"]] });
            st.routes.push(route.clone());
            return json(
                200,
                json!({ "message": "Route has been created", "route": route }),
            );
        }
        if let Some(id) = p.strip_prefix("/v3/routes/")
            && method == "DELETE"
        {
            if st.routes_write != 200 {
                return json(st.routes_write, json!({ "message": "Forbidden" }));
            }
            st.routes.retain(|r| r["id"] != id);
            return json(
                200,
                json!({ "message": "Route has been deleted", "id": id }),
            );
        }
        let verify = method == "PUT" && p == format!("/v4/domains/{MG_DOMAIN}/verify");
        if verify || (method == "GET" && p == format!("/v4/domains/{MG_DOMAIN}")) {
            if verify && st.verify_status != 200 {
                return json(st.verify_status, json!({ "message": "Forbidden" }));
            }
            let valid = if st.mx_valid { "valid" } else { "unknown" };
            let mx = |host: &str| json!({ "record_type": "MX", "value": host, "priority": "10", "valid": valid });
            if st.mx_none {
                return json(200, json!({ "receiving_dns_records": [] }));
            }
            let ok = |yes: bool| if yes { "valid" } else { "unknown" };
            let sending = json!([
                { "record_type": "TXT", "name": MG_DOMAIN, "value": "v=spf1 include:mailgun.org ~all", "valid": ok(st.spf_valid) },
                { "record_type": "TXT", "name": format!("k1._domainkey.{MG_DOMAIN}"), "value": "k=rsa; p=MIGfMA0", "valid": ok(st.dkim_valid) },
                { "record_type": "CNAME", "name": format!("email.{MG_DOMAIN}"), "value": "mailgun.org", "valid": "valid" }
            ]);
            return json(
                200,
                json!({ "domain": { "name": MG_DOMAIN },
                    "sending_dns_records": sending,
                    "receiving_dns_records": [mx("mxa.mailgun.org"), mx("mxb.mailgun.org")] }),
            );
        }
        if p.starts_with(&format!("{domain_path}/webhooks")) {
            if st.setup_status != 200 {
                return json(st.setup_status, json!({ "message": "no" }));
            }
            if method == "GET" {
                let hooks: serde_json::Map<String, Value> = (st.hooks.iter())
                    .map(|(id, urls)| (id.clone(), json!({ "urls": urls })))
                    .collect();
                return json(200, json!({ "webhooks": hooks }));
            }
            let sent = |key: &str| -> Vec<String> {
                form_urlencoded::parse(&body)
                    .filter(|(k, _)| k == key)
                    .map(|(_, v)| v.into_owned())
                    .collect()
            };
            let id = if method == "POST" {
                sent("id").remove(0)
            } else {
                p.rsplit('/').next().unwrap().to_owned()
            };
            if method == "POST" && st.hooks.contains_key(&id) {
                return json(400, json!({ "message": "already there" }));
            }
            st.hooks.insert(id, sent("url"));
            return json(200, json!({ "message": "ok" }));
        }
        if method == "POST" && p == format!("/v3/{MG_DOMAIN}/messages") {
            if st.send_status != 200 {
                return json(st.send_status, st.send_body.clone());
            }
            let form = fake_form(&body);
            let id = format!("2026{}.{}@{MG_DOMAIN}", st.sends.len() + 1, "abc");
            st.sends.push(json!({ "id": id, "msg": form }));
            return json(
                200,
                json!({ "id": format!("<{id}>"), "message": "Queued. Thank you." }),
            );
        }
        if method == "GET" && p == format!("/v3/{MG_DOMAIN}/events") {
            if st.events_status != 200 {
                return json(st.events_status, json!({ "message": "events unavailable" }));
            }
            let page = path
                .split("page=")
                .nth(1)
                .and_then(|v| v.split('&').next()?.parse::<usize>().ok())
                .unwrap_or(0);
            if let Some((_, status)) = st.fail_page.filter(|(p, _)| *p == page) {
                return json(status, json!({ "message": "that page" }));
            }
            let all: Vec<Value> = if path.contains("message-id=") {
                let wanted = path
                    .split("message-id=")
                    .nth(1)
                    .unwrap_or("")
                    .split('&')
                    .next()
                    .unwrap()
                    .replace("%40", "@");
                let mut found: Vec<Value> = st
                    .events
                    .iter()
                    .filter(|e| {
                        e["message"]["headers"]["message-id"]
                            .as_str()
                            .is_some_and(|m| m.trim_matches(['<', '>']) == wanted)
                    })
                    .cloned()
                    .collect();
                if st.find_visible {
                    found.extend(
                        st.sends
                            .iter()
                            .filter(|s| {
                                s["msg"]["h:Message-Id"].as_str().is_some_and(|m| {
                                    m.trim_matches(['<', '>']) == wanted
                                })
                            })
                            .map(|s| {
                                json!({ "event": "accepted", "message": { "headers": { "message-id": s["id"] } } })
                            }),
                    );
                }
                found
            } else {
                st.events.clone()
            };
            // Every event is its own page here, so a caller that stops at the first page or
            // trusts a next address blindly is caught by the tests using this fake.
            let items = all.get(page).cloned().into_iter().collect::<Vec<_>>();
            let next = if let Some(foreign) = &st.bad_next {
                format!("{foreign}/v3/events?page=2")
            } else {
                format!("{}/v3/{MG_DOMAIN}/events?page={}", self.url, page + 1)
            };
            return json(200, json!({ "items": items, "paging": { "next": next } }));
        }
        json(404, json!({ "message": "not here" }))
    }
}

async fn setup_email() -> (T, Fake) {
    let fake = Fake::start().await;
    let t = setup_parts(
        tmpdir().join("highwest.db"),
        new_key(),
        KeyTiming::default(),
        fake.endpoints(),
        Some(TEST_SECRET),
        false,
    )
    .await;
    (t, fake)
}

fn connect_form_body(pairs: &[(&str, &str)]) -> String {
    form_body(pairs)
}

const MAILGUN_FORM: &[(&str, &str)] = &[
    ("provider", "mailgun"),
    ("domain", MG_DOMAIN),
    ("api_key", MG_KEY),
    ("signing_key", MG_SIGNING),
    ("from_name", "Lane Bakery"),
    ("from_address", "hello@mg.lanebakery.example"),
    ("reply_to", "hello@lanebakery.example"),
];

const POSTMARK_FORM: &[(&str, &str)] = &[
    ("provider", "postmark"),
    ("server_token", PM_TOKEN),
    ("from_name", "Lane Bakery"),
    ("from_address", "hello@lanebakery.example"),
];

impl T {
    async fn email_post(
        &self,
        path: &str,
        role: &str,
        pairs: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let tok = self.person(role);
        self.post_form(
            path,
            &tok,
            Some(ISS),
            Some("same-origin"),
            &connect_form_body(pairs),
        )
        .await
    }

    async fn connection(&self) -> Option<(String, String, String, Option<Vec<u8>>)> {
        self.db
            .call(|c| {
                use rusqlite::OptionalExtension;
                c.query_row(
                    "SELECT state, settings, key, secret_sealed FROM connections WHERE state != 'removed'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
            })
            .await
            .unwrap()
    }
}

fn has_bytes(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_keeps_the_webhooks_another_app_already_has() {
    let (t, fake) = setup_email().await;
    let other = "https://other.example/hooks/mailgun".to_owned();
    let old = format!("{ISS}/h/an-earlier-key");
    let full: Vec<String> = (1..=3).map(|n| format!("{other}/{n}")).collect();
    fake.set(|s| {
        s.hooks.insert("delivered".into(), vec![other.clone()]);
        s.hooks
            .insert("complained".into(), vec![other.clone(), old]);
        s.hooks.insert("unsubscribed".into(), full.clone());
    });
    let (status, h, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{h:?}");
    let (_, settings, key, _) = t.connection().await.unwrap();
    let ours = format!("{ISS}/h/{key}");
    let hooks = fake.state.lock().unwrap().hooks.clone();
    assert_eq!(hooks["delivered"], [other.clone(), ours.clone()]);
    assert_eq!(hooks["complained"], [other, ours.clone()]);
    assert_eq!(hooks["permanent_fail"], [ours]);
    // No room for one more: nothing is pushed out, and the admin is told to look.
    assert_eq!(hooks["unsubscribed"], full);
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["hookManual"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_connects_after_its_key_works_and_the_key_is_sealed() {
    let (t, fake) = setup_email().await;
    let (status, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("Connect email") && page.contains("Mailgun") && page.contains("Postmark")
    );
    let (status, h, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{h:?}");
    let (state, settings, key, sealed) = t.connection().await.unwrap();
    assert_eq!(state, "connected");
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["domain"], MG_DOMAIN);
    assert_eq!(settings["hookManual"], false);
    let sealed = sealed.unwrap();
    for secret in [MG_KEY, MG_SIGNING] {
        assert!(
            !has_bytes(&sealed, secret.as_bytes()),
            "sealed blob holds a key"
        );
        assert!(!settings.to_string().contains(secret));
    }
    let calls = fake.calls();
    assert!(
        calls.contains(&format!("GET /v3/domains/{MG_DOMAIN}")),
        "{calls:?}"
    );
    // The four status hooks point at this connection's own address.
    let hooks = calls
        .iter()
        .filter(|c| c.starts_with(&format!("POST /v3/domains/{MG_DOMAIN}/webhooks")))
        .count();
    assert_eq!(hooks, 4);
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(page.contains("Connected"));
    assert!(!page.contains(MG_KEY) && !page.contains(MG_SIGNING));
    // Set up automatically: the address is not on show, and one click away.
    assert!(
        page.contains(
            "<details class=\"card note-box\"><summary>Address for your provider</summary>"
        ),
        "{page}"
    );
    assert!(page.contains(&format!("{ISS}/h/{key}")));
    let activity = t
        .sql_i64("SELECT count(*) FROM activity WHERE action = 'connected email'")
        .await;
    assert_eq!(activity, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_does_not_work_is_refused_saved_nowhere_and_never_shown() {
    let (t, fake) = setup_email().await;
    let mut form = MAILGUN_FORM.to_vec();
    form[2] = ("api_key", "mg-key-WRONG-0000");
    let (status, _, page) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("That key didn&#x27;t work.") || page.contains("That key didn't work."),
        "{page}"
    );
    assert!(!page.contains("mg-key-WRONG-0000") && !page.contains(MG_SIGNING));
    // What was typed elsewhere is kept, so only the key is pasted again.
    assert!(page.contains(MG_DOMAIN) && page.contains("Lane Bakery"));
    assert!(t.connection().await.is_none());
    let mut form = MAILGUN_FORM.to_vec();
    form[1] = ("domain", "other.example");
    let (status, _, page) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("sending domain isn"), "{page}");
    for (field, bad) in [
        ("from_address", "a,b@lanebakery.example"),
        ("reply_to", "x@y.example>\r\nBcc: z@z.example"),
        ("domain", "mg.example/../v3"),
    ] {
        let mut form = MAILGUN_FORM.to_vec();
        form.retain(|(k, _)| *k != field);
        form.push((field, bad));
        let (status, _, _) = t.email_post("/settings/email", "admin", &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
    }
    assert!(t.connection().await.is_none());
    assert_eq!(fake.sends().len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_connects_and_replies_come_back_to_its_inbound_address() {
    let (t, fake) = setup_email().await;
    let (status, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, settings, key, sealed) = t.connection().await.unwrap();
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["replyTo"], "f00d@inbound.postmarkapp.com");
    assert!(!has_bytes(&sealed.unwrap(), PM_TOKEN.as_bytes()));
    let calls = fake.calls();
    assert!(calls.contains(&"GET /pm/server".to_owned()), "{calls:?}");
    assert!(
        calls.contains(&"PUT /pm/server".to_owned())
            && calls.contains(&"POST /pm/webhooks".to_owned())
    );
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(
        page.contains(
            "<details class=\"card note-box\"><summary>Address for your provider</summary>"
        ),
        "{page}"
    );
    assert!(page.contains(&format!("/h/{key}")) && !page.contains(PM_TOKEN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_the_provider_refuses_set_up_the_admin_is_given_the_address_to_paste() {
    let (t, fake) = setup_email().await;
    fake.set(|s| s.setup_status = 403);
    let (status, _, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(
        page.contains("Paste this address into your provider"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_postmark_address_to_paste_carries_highwests_password_and_each_form_links_to_its_keys() {
    let (t, fake) = setup_email().await;
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(
        page.contains(r#"href="https://app.mailgun.com/settings/api_security" target="_blank" rel="noopener noreferrer""#),
        "{page}"
    );
    let (_, _, page) = t
        .get(
            "/settings/email?provider=postmark",
            Some(&t.person("admin")),
        )
        .await;
    assert!(
        page.contains(r#"href="https://account.postmarkapp.com/servers" target="_blank" rel="noopener noreferrer""#),
        "{page}"
    );
    // Postmark signs nothing: the address pasted by hand must carry HighWest's password, or every
    // bounce and complaint is dropped as unsigned.
    fake.set(|s| s.setup_status = 403);
    let (status, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    let (_, _, key, sealed) = t.connection().await.unwrap();
    let id = t
        .sql_i64("SELECT id FROM connections WHERE state != 'removed'")
        .await;
    let secret: Value = serde_json::from_slice(
        &highwest::email::SealKey::from_secret(TEST_SECRET)
            .unwrap()
            .unseal(id, &sealed.unwrap())
            .unwrap(),
    )
    .unwrap();
    let pw = secret["hookPassword"].as_str().unwrap();
    assert!(
        page.contains(&format!("://highwest:{pw}@")) && page.contains(&format!("/h/{key}")),
        "{page}"
    );
    assert!(!page.contains(PM_TOKEN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_from_a_provider_is_never_followed_or_taken_as_success() {
    let (t, fake) = setup_email().await;
    let thief = Fake::start().await;
    fake.set(|s| s.redirect = Some(format!("{}/steal", thief.url)));
    let (status, _, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(thief.calls().is_empty(), "a key followed a redirect");
    assert!(t.connection().await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_admin_connects_removes_or_sees_email() {
    let (t, _fake) = setup_email().await;
    for role in ["member", "viewer"] {
        let (status, _, page) = t.get("/settings/email", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
        assert!(!page.contains("Connect email"));
        for path in [
            "/settings/email",
            "/settings/email/key",
            "/settings/email/replies",
            "/settings/email/remove",
        ] {
            let (status, _, _) = t.email_post(path, role, MAILGUN_FORM).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {path}");
        }
    }
    assert!(t.connection().await.is_none());
    let tok = t.person("admin");
    let body = connect_form_body(MAILGUN_FORM);
    for (origin, site) in [
        (Some("https://other.example"), Some("cross-site")),
        (Some(ISS), Some("same-site")),
        (None, None),
    ] {
        let (status, _, _) = t
            .post_form("/settings/email", &tok, origin, site, &body)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin:?} {site:?}");
    }
    assert!(t.connection().await.is_none());
    // An agent statement never reaches a settings page.
    let (status, _, _) = t
        .get("/settings/email", Some(&t.agent("a-1", "member")))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_no_longer_opens_needs_attention_once_and_reconnects() {
    let fake = Fake::start().await;
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    {
        let t = setup_parts(
            path.clone(),
            key.clone(),
            KeyTiming::default(),
            fake.endpoints(),
            Some(TEST_SECRET),
            false,
        )
        .await;
        assert_eq!(
            t.email_post("/settings/email", "admin", MAILGUN_FORM)
                .await
                .0,
            StatusCode::SEE_OTHER
        );
        t.db.close().await;
    }
    // A move or reinstall: the platform derives a different HW_SECRET.
    let t = setup_parts(
        path,
        key,
        KeyTiming::default(),
        fake.endpoints(),
        Some("a-different-secret-after-a-move"),
        false,
    )
    .await;
    for _ in 0..3 {
        let (status, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains("Email needs attention. Paste the key again to reconnect."),
            "{page}"
        );
        assert!(page.contains("Reconnect") && !page.contains(MG_KEY));
    }
    let (state, ..) = t.connection().await.unwrap();
    assert_eq!(state, "needs_attention");
    let marked = t
        .sql_i64("SELECT count(*) FROM activity WHERE action = 'marked email as needing attention'")
        .await;
    assert_eq!(marked, 1, "one state change, not an error loop");
    let (status, _, page) = t
        .email_post(
            "/settings/email/key",
            "admin",
            &[("api_key", "nope"), ("signing_key", MG_SIGNING)],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!page.contains(MG_SIGNING));
    let (status, _, _) = t
        .email_post(
            "/settings/email/key",
            "admin",
            &[("api_key", MG_KEY), ("signing_key", MG_SIGNING)],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (state, settings, ..) = t.connection().await.unwrap();
    assert_eq!(state, "connected");
    assert!(settings.contains(MG_DOMAIN), "settings kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_platform_secret_email_cannot_be_connected() {
    let fake = Fake::start().await;
    let t = setup_parts(
        tmpdir().join("highwest.db"),
        new_key(),
        KeyTiming::default(),
        fake.endpoints(),
        None,
        false,
    )
    .await;
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(
        page.contains("Email isn&#x27;t available yet.")
            || page.contains("Email isn't available yet.")
    );
    let (status, _, _) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(fake.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_email_forgets_the_key_and_one_connection_per_channel() {
    let (t, _fake) = setup_email().await;
    assert_eq!(
        t.email_post("/settings/email", "admin", MAILGUN_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (status, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a second connection");
    let (_, _, page) = t
        .get("/settings/email/remove", Some(&t.person("admin")))
        .await;
    assert!(page.contains("Remove email"));
    assert_eq!(
        t.email_post("/settings/email/remove", "admin", &[]).await.0,
        StatusCode::SEE_OTHER
    );
    assert!(t.connection().await.is_none());
    let left = t
        .sql_i64(
            "SELECT count(*) FROM connections WHERE state = 'removed' AND secret_sealed IS NULL",
        )
        .await;
    assert_eq!(left, 1);
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(page.contains("Connect email"));
    assert_eq!(
        t.email_post("/settings/email", "admin", POSTMARK_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_eu_mailgun_key_is_found_at_the_eu_address_and_never_sent_elsewhere() {
    let (t, fake) = setup_email().await;
    let (_, _, page) = t.get("/settings/email", Some(&t.person("admin"))).await;
    assert!(!page.contains("Region") && !page.contains("name=\"region\""));
    // A posted region is ignored: the key decides.
    let mut form = MAILGUN_FORM.to_vec();
    form[2] = ("api_key", MG_KEY_EU);
    form.push(("region", "us"));
    assert_eq!(
        t.email_post("/settings/email", "admin", &form).await.0,
        StatusCode::SEE_OTHER
    );
    let calls = fake.calls();
    assert_eq!(calls[0], format!("GET /v3/domains/{MG_DOMAIN}"), "US first");
    assert_eq!(
        calls[1],
        format!("GET /eu/v3/domains/{MG_DOMAIN}"),
        "then EU"
    );
    assert!(calls[2..].iter().all(|c| c.contains(" /eu/")), "{calls:?}");
    let (_, settings, ..) = t.connection().await.unwrap();
    assert!(settings.contains("\"region\":\"eu\""), "{settings}");
    // A US key stays on the US address.
    let (t, fake) = setup_email().await;
    assert_eq!(
        t.email_post("/settings/email", "admin", MAILGUN_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert!(
        fake.calls().iter().all(|c| !c.contains(" /eu/")),
        "{:?}",
        fake.calls()
    );
    // A key neither address takes is refused, after exactly those two calls.
    let (t, fake) = setup_email().await;
    let mut form = MAILGUN_FORM.to_vec();
    form[2] = ("api_key", "mg-key-NEITHER-9");
    let (status, _, page) = t.email_post("/settings/email", "admin", &form).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("That key didn"), "{page}");
    assert_eq!(
        fake.calls(),
        [
            format!("GET /v3/domains/{MG_DOMAIN}"),
            format!("GET /eu/v3/domains/{MG_DOMAIN}")
        ]
    );
}

#[test]
fn provider_keys_only_ever_go_to_the_fixed_provider_hosts() {
    let e = highwest::email::Endpoints::default();
    assert_eq!(
        (
            e.mailgun_us.as_str(),
            e.mailgun_eu.as_str(),
            e.postmark.as_str()
        ),
        (
            "https://api.mailgun.net",
            "https://api.eu.mailgun.net",
            "https://api.postmarkapp.com"
        )
    );
    // Whatever is stored, a Mailgun connection's address is one of the two; nothing in the
    // settings can name another host, port or user.
    for region in [
        json!("eu"),
        json!("us"),
        json!("https://evil.example"),
        json!(null),
        json!(1),
    ] {
        let settings = json!({ "region": region, "domain": "evil.example:1@x" });
        let base = highwest::email::mailgun_base(&settings, &e);
        assert!(
            base == "https://api.mailgun.net" || base == "https://api.eu.mailgun.net",
            "{base}"
        );
        assert!(highwest::email::provider("mailgun", &settings, &json!({}), &e).is_some());
    }
    assert!(highwest::email::provider("other", &json!({}), &json!({}), &e).is_none());
}

// ---- H8: the provider interface against the fakes. ----

use highwest::email::{self as em, EmailProvider, Found, Incoming, ProviderError};

fn mailgun(fake: &Fake) -> em::Mailgun {
    em::Mailgun {
        base: fake.url.clone(),
        domain: MG_DOMAIN.into(),
        api_key: em::Secret(MG_KEY.into()),
        signing_key: em::Secret(MG_SIGNING.into()),
    }
}

fn postmark(fake: &Fake) -> em::Postmark {
    em::Postmark {
        base: format!("{}/pm", fake.url),
        server_token: em::Secret(PM_TOKEN.into()),
        hook_password: em::Secret("hook-pass-123".into()),
    }
}

fn out<'a>(our_id: &'a str, to: &'a str) -> em::OutEmail<'a> {
    em::OutEmail {
        our_id,
        from_name: "Lane Bakery",
        from_address: "hello@mg.lanebakery.example",
        reply_to: Some("hello@lanebakery.example"),
        to,
        subject: "Thanks, Ada",
        text: "Hi Ada",
        html: Some("<p>Hi Ada</p>"),
        thread: None,
        unsubscribe_url: "http://localhost:48480/u/AAAAAAAAAAAAAAAAAAAAAA",
    }
}

/// Runs a blocking provider call off the async threads, as HighWest does.
async fn off<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    tokio::task::spawn_blocking(f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_sends_with_our_id_unsubscribe_headers_and_no_tracking_and_find_sees_it() {
    let fake = Fake::start().await;
    let (mg, f2) = (mailgun(&fake), fake.clone());
    let our = em::random_token();
    let o = our.clone();
    let id = off(move || mg.send(&out(&o, "ada@example.com")))
        .await
        .unwrap();
    let sent = f2.sends();
    assert_eq!(sent.len(), 1);
    let m = &sent[0]["msg"];
    assert_eq!(m["to"], "ada@example.com");
    assert_eq!(m["from"], "\"Lane Bakery\" <hello@mg.lanebakery.example>");
    assert_eq!(m["v:our_id"], our.as_str());
    assert_eq!(m["h:Message-Id"], format!("<{our}@mg.lanebakery.example>"));
    assert_eq!(
        (&m["text"], &m["html"]),
        (&json!("Hi Ada"), &json!("<p>Hi Ada</p>"))
    );
    assert_eq!(
        m["h:List-Unsubscribe"],
        "<http://localhost:48480/u/AAAAAAAAAAAAAAAAAAAAAA>"
    );
    assert_eq!(m["h:List-Unsubscribe-Post"], "List-Unsubscribe=One-Click");
    assert_eq!(m["h:Reply-To"], "hello@lanebakery.example");
    assert_eq!(
        (
            m["o:tracking"].as_str(),
            m["o:tracking-clicks"].as_str(),
            m["o:tracking-opens"].as_str()
        ),
        (Some("no"), Some("no"), Some("no"))
    );
    assert!(!id.contains('<'));
    let (mg, o) = (mailgun(&fake), our.clone());
    assert!(matches!(off(move || mg.find(&o)).await, Found::Found(_)));
    // Events lag: an absent record says nothing for sure, and `find` says so.
    fake.set(|s| s.find_visible = false);
    let (mg, o) = (mailgun(&fake), our.clone());
    assert_eq!(off(move || mg.find(&o)).await, Found::CannotTell);
    // A rejected message is the only negative answer Mailgun gives; it never left Mailgun.
    let mid = format!("{our}@{MG_DOMAIN}");
    fake.set(|s| {
        s.events = vec![json!({
            "event": "rejected",
            "message": { "headers": { "message-id": mid.clone() } }
        })]
    });
    let (mg, o) = (mailgun(&fake), our.clone());
    assert_eq!(off(move || mg.find(&o)).await, Found::NotSent);
    // Any later event means it did leave Mailgun, even if a rejected record is there too.
    fake.set(|s| {
        s.events.push(json!({
            "event": "accepted",
            "message": { "headers": { "message-id": mid } }
        }))
    });
    let (mg, o) = (mailgun(&fake), our.clone());
    assert!(matches!(off(move || mg.find(&o)).await, Found::Found(_)));
    let dead = em::Mailgun {
        base: "http://127.0.0.1:9".into(),
        ..mailgun(&fake)
    };
    assert_eq!(off(move || dead.find(&our)).await, Found::CannotTell);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_events_follow_only_their_own_pages_and_list_what_opts_out() {
    let fake = Fake::start().await;
    fake.set(|s| {
        s.events = vec![
            json!({ "event": "failed", "severity": "permanent", "recipient": "ada@example.com", "timestamp": 1000.5 }),
            json!({ "event": "complained", "recipient": "ada@example.com", "timestamp": 1001.0 }),
            json!({ "event": "unsubscribed", "recipient": "ada@example.com", "timestamp": 1002.0 }),
            json!({ "event": "failed", "severity": "temporary", "recipient": "ada@example.com", "timestamp": 1003.0 }),
            json!({ "event": "delivered", "recipient": "ada@example.com", "timestamp": 1004.0 }),
        ]
    });
    let mg = mailgun(&fake);
    let items = off(move || {
        let (mut items, mut page) = (Vec::new(), None::<String>);
        loop {
            let (more, next) = mg.since(999_000, page.as_deref()).unwrap().unwrap();
            items.extend(more);
            let Some(next) = next else { return items };
            page = Some(next);
        }
    })
    .await;
    assert_eq!(items.len(), 5, "{items:?}");
    assert_eq!(
        items
            .iter()
            .filter(
                |i| matches!(i, Incoming::OptOut { address, .. } if address == "ada@example.com")
            )
            .count(),
        3
    );
    assert_eq!(
        items
            .iter()
            .filter(|i| matches!(i, Incoming::Status { .. }))
            .count(),
        1,
        "the permanent failure comes back as a status too"
    );
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.contains("begin=999&ascending=yes")
                && c.contains("event=failed%20OR%20complained%20OR%20unsubscribed")),
        "{:?}",
        fake.calls()
    );
    assert!(
        fake.calls().iter().any(|c| c.contains("page=1")),
        "the non-empty first page was not followed: {:?}",
        fake.calls()
    );
    // A next address on another host is not followed with the key.
    let foreign = Fake::start().await;
    fake.set(|s| s.bad_next = Some(foreign.url.clone()));
    let foreign_calls = foreign.calls().len();
    let mg = mailgun(&fake);
    assert_eq!(
        off(move || mg.since(999_000, None)).await,
        Some(Err(ProviderError::Temporary("bad_next_page")))
    );
    assert_eq!(
        foreign.calls().len(),
        foreign_calls,
        "the other host was called: {:?}",
        foreign.calls()
    );
    // To `find`, a list that never ends is unreadable, never silently complete.
    let our = em::random_token();
    let mid = format!("{our}@{MG_DOMAIN}");
    fake.set(|s| {
        s.bad_next = None;
        s.events = vec![
            json!({ "event": "accepted", "message": { "headers": { "message-id": mid } } });
            12
        ];
    });
    let mg = mailgun(&fake);
    assert_eq!(off(move || mg.find(&our)).await, Found::CannotTell);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_sends_with_metadata_and_maps_its_refusals_to_codes() {
    let fake = Fake::start().await;
    let pm = postmark(&fake);
    let our = em::random_token();
    let o = our.clone();
    let id = off(move || pm.send(&out(&o, "ada@example.com")))
        .await
        .unwrap();
    let m = &fake.sends()[0]["msg"];
    assert_eq!(m["Metadata"]["our_id"], our.as_str());
    assert_eq!(
        (&m["TextBody"], &m["HtmlBody"]),
        (&json!("Hi Ada"), &json!("<p>Hi Ada</p>"))
    );
    assert_eq!(
        (m["TrackOpens"].clone(), m["TrackLinks"].clone()),
        (json!(false), json!("None"))
    );
    let headers = m["Headers"].to_string();
    assert!(
        headers.contains("List-Unsubscribe-Post")
            && headers.contains(&format!("<{our}@mg.lanebakery.example>"))
    );
    let pm = postmark(&fake);
    assert_eq!(off(move || pm.find(&our)).await, Found::Found(id));
    for (code, want) in [
        (406, ProviderError::Permanent("suppressed")),
        (300, ProviderError::Permanent("bad_address")),
        (10, ProviderError::BadKey),
    ] {
        fake.set(|s| {
            s.send_status = 422;
            s.send_body = json!({ "ErrorCode": code, "Message": format!("{PM_TOKEN} echoed by the provider") });
        });
        let pm = postmark(&fake);
        let got = off(move || pm.send(&out("x", "ada@example.com"))).await;
        assert_eq!(got, Err(want), "{code}");
        // Codes only: provider text, which could echo a key, never leaves this module.
        assert!(!format!("{got:?}").contains(PM_TOKEN));
    }
    for (status, want) in [
        (429, ProviderError::Temporary("rate_limited")),
        (503, ProviderError::Temporary("provider_error")),
        // Any other 5xx on a send may come after the provider took it.
        (500, ProviderError::Unknown("provider_error")),
        (502, ProviderError::Unknown("provider_error")),
    ] {
        fake.set(|s| s.send_status = status);
        let pm = postmark(&fake);
        assert_eq!(
            off(move || pm.send(&out("x", "a@example.com"))).await,
            Err(want)
        );
    }
    let pm = em::Postmark {
        server_token: em::Secret("wrong".into()),
        ..postmark(&fake)
    };
    assert_eq!(
        off(move || pm.send(&out("x", "a@example.com"))).await,
        Err(ProviderError::BadKey)
    );
}

/// A server that reads the request and drops the connection: the provider may have accepted it.
async fn hang_up_server() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            drop(sock);
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_that_may_have_arrived_is_unknown_and_one_that_never_connected_is_temporary() {
    let url = hang_up_server().await;
    let fake = Fake::start().await;
    let mg = em::Mailgun {
        base: url.clone(),
        ..mailgun(&fake)
    };
    assert_eq!(
        off(move || mg.send(&out("x", "a@example.com"))).await,
        Err(ProviderError::Unknown("no_answer"))
    );
    let pm = em::Postmark {
        base: url,
        ..postmark(&fake)
    };
    assert_eq!(
        off(move || pm.send(&out("x", "a@example.com"))).await,
        Err(ProviderError::Unknown("no_answer"))
    );
    let mg = em::Mailgun {
        base: "http://127.0.0.1:9".into(),
        ..mailgun(&fake)
    };
    assert_eq!(
        off(move || mg.send(&out("x", "a@example.com"))).await,
        Err(ProviderError::Temporary("unreachable"))
    );
}

fn mailgun_signature(key: &str, timestamp: &str, token: &str) -> String {
    use hmac::Mac;
    let mut mac = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(timestamp.as_bytes());
    mac.update(token.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn mailgun_event(event: &str, at_s: i64, token: &str, key: &str) -> Vec<u8> {
    let ts = at_s.to_string();
    json!({
        "signature": { "timestamp": ts, "token": token, "signature": mailgun_signature(key, &ts, token) },
        "event-data": {
            "event": event, "severity": "permanent", "timestamp": at_s as f64 + 0.25,
            "recipient": "ada@example.com",
            "message": { "headers": { "message-id": "20261.abc@mg.lanebakery.example" } },
            "user-variables": { "our_id": "AAAAAAAAAAAAAAAAAAAAAA" },
        }
    })
    .to_string()
    .into_bytes()
}

fn held<'a>(
    headers: &'a std::collections::BTreeMap<String, String>,
    body: &'a [u8],
    received_at: i64,
) -> em::HeldRequest<'a> {
    em::HeldRequest {
        url: "http://localhost:48480/h/k",
        method: "POST",
        headers,
        body,
        received_at,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailgun_webhooks_are_checked_against_the_edge_receipt_time_and_signing_key() {
    let fake = Fake::start().await;
    let mg = mailgun(&fake);
    let json_ct: std::collections::BTreeMap<String, String> =
        [("content-type".to_owned(), "application/json".to_owned())].into();
    // Signed two days ago, held while HighWest slept, delivered now: the edge's receipt time counts.
    let signed_at = (T0 - 2 * DAY_MS) / 1000;
    let body = mailgun_event("delivered", signed_at, "tok-1", MG_SIGNING);
    let hook = mg
        .read_hook(&held(&json_ct, &body, signed_at * 1000 + 3_000))
        .unwrap();
    assert_eq!(hook.once.as_deref(), Some("tok-1"));
    assert!(matches!(
        &hook.items[..],
        [Incoming::Status {
            delivered: true,
            our_id: Some(_),
            provider_id: Some(_),
            ..
        }]
    ));
    // The same body received now is too old.
    assert_eq!(
        mg.read_hook(&held(&json_ct, &body, T0)).err(),
        Some(ProviderError::Permanent("bad_signature"))
    );
    let forged = mailgun_event("delivered", signed_at, "tok-2", "not-the-signing-key");
    assert!(
        mg.read_hook(&held(&json_ct, &forged, signed_at * 1000))
            .is_err()
    );
    let failed = mailgun_event("failed", signed_at, "tok-3", MG_SIGNING);
    let items = mg
        .read_hook(&held(&json_ct, &failed, signed_at * 1000))
        .unwrap()
        .items;
    assert!(
        matches!(&items[..], [Incoming::Status { delivered: false, .. }, Incoming::OptOut { address, .. }] if address == "ada@example.com")
    );
    // A reply forwarded by a route, as a form post.
    let ts = signed_at.to_string();
    let reply = form_body(&[
        ("timestamp", &ts),
        ("token", "tok-4"),
        ("signature", &mailgun_signature(MG_SIGNING, &ts, "tok-4")),
        ("sender", "bounce+123@mail.example.com"),
        ("from", "Ada Lane <ada@example.com>"),
        ("recipient", "hello@lanebakery.example"),
        ("subject", "Re: Thanks"),
        ("stripped-text", "Yes please"),
        (
            "In-Reply-To",
            "<AAAAAAAAAAAAAAAAAAAAAA@mg.lanebakery.example>",
        ),
        ("Message-Id", "<CAF1@mail.example.com>"),
    ]);
    let form_ct: std::collections::BTreeMap<String, String> = [(
        "content-type".to_owned(),
        "application/x-www-form-urlencoded".to_owned(),
    )]
    .into();
    let items = mg
        .read_hook(&held(&form_ct, reply.as_bytes(), signed_at * 1000))
        .unwrap()
        .items;
    assert!(
        matches!(&items[..], [Incoming::Reply { from, body, in_reply_to: Some(_), .. }] if from == "ada@example.com" && body == "Yes please")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_webhooks_need_highwests_own_password() {
    let fake = Fake::start().await;
    let pm = postmark(&fake);
    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("highwest:hook-pass-123")
    );
    let good: std::collections::BTreeMap<String, String> = [
        ("content-type".to_owned(), "application/json".to_owned()),
        ("authorization".to_owned(), auth),
    ]
    .into();
    let bounce = json!({ "RecordType": "Bounce", "Type": "HardBounce", "MessageID": "pm-1", "Email": "ada@example.com", "BouncedAt": "2026-12-01T10:00:00Z", "Metadata": { "our_id": "X" } }).to_string();
    let items = pm
        .read_hook(&held(&good, bounce.as_bytes(), T0))
        .unwrap()
        .items;
    assert!(
        matches!(&items[..], [Incoming::Status { delivered: false, .. }, Incoming::OptOut { at, .. }] if *at == 1_796_119_200_000)
    );
    // Blocked or out of tries: it never arrived, but the address may be good, so nobody is opted out.
    for kind in ["SoftBounce", "Blocked", "DnsError", "DMARCPolicy"] {
        let bounce = json!({ "RecordType": "Bounce", "Type": kind, "Inactive": false, "MessageID": "pm-1", "Email": "ada@example.com", "BouncedAt": "2026-12-01T10:00:00Z" }).to_string();
        let items = pm
            .read_hook(&held(&good, bounce.as_bytes(), T0))
            .unwrap()
            .items;
        assert!(
            matches!(
                &items[..],
                [Incoming::Status {
                    delivered: false,
                    error_code: Some("bounced"),
                    ..
                }]
            ),
            "{kind}"
        );
    }
    // Still trying, or a person's auto-reply: nothing is known yet.
    for kind in ["Transient", "AutoResponder"] {
        let bounce = json!({ "RecordType": "Bounce", "Type": kind, "Inactive": false, "MessageID": "pm-1", "Email": "ada@example.com", "BouncedAt": "2026-12-01T10:00:00Z" }).to_string();
        let items = pm
            .read_hook(&held(&good, bounce.as_bytes(), T0))
            .unwrap()
            .items;
        assert!(items.is_empty(), "{kind}");
    }
    let inbound = json!({ "FromFull": { "Email": "ada@example.com" }, "To": "f00d@inbound.postmarkapp.com", "Subject": "Re: Thanks", "TextBody": "Yes\n> quoted", "StrippedTextReply": "Yes", "MessageID": "in-1", "Headers": [{ "Name": "In-Reply-To", "Value": "<AAAAAAAAAAAAAAAAAAAAAA@lanebakery.example>" }] }).to_string();
    let items = pm
        .read_hook(&held(&good, inbound.as_bytes(), T0))
        .unwrap()
        .items;
    assert!(
        matches!(&items[..], [Incoming::Reply { body, in_reply_to: Some(r), .. }] if body == "Yes" && r.contains("AAAA"))
    );
    let mut bad = good.clone();
    bad.insert(
        "authorization".into(),
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("highwest:guess")
        ),
    );
    assert!(pm.read_hook(&held(&bad, bounce.as_bytes(), T0)).is_err());
    bad.remove("authorization");
    assert!(pm.read_hook(&held(&bad, bounce.as_bytes(), T0)).is_err());
}

// ---- H8: no provider key in any output. ----

fn show(label: &str, (status, headers, body): (StatusCode, axum::http::HeaderMap, String)) {
    println!("== {label} {status} {headers:?}\n{body}");
}

/// The steps of `no_provider_key_appears_in_any_output`, run in a child process with request
/// logs on, so everything the app writes (answers, logs, panics, errors) is captured whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn key_scenario_child() {
    let Ok(dir) = std::env::var("HW_KEY_CHILD_DIR") else {
        return;
    };
    let fake = Fake::start().await;
    let path = PathBuf::from(&dir).join("highwest.db");
    let key = new_key();
    let t = setup_parts(
        path.clone(),
        key.clone(),
        KeyTiming::default(),
        fake.endpoints(),
        Some(TEST_SECRET),
        true,
    )
    .await;
    let admin = t.person("admin");
    let mut wrong = MAILGUN_FORM.to_vec();
    wrong[2] = ("api_key", "mg-key-WRONG-0000");
    show(
        "refused connect",
        t.email_post("/settings/email", "admin", &wrong).await,
    );
    show(
        "connect",
        t.email_post("/settings/email", "admin", MAILGUN_FORM).await,
    );
    show(
        "connected page",
        t.get("/settings/email", Some(&admin)).await,
    );
    show(
        "refused key",
        t.email_post(
            "/settings/email/key",
            "admin",
            &[("api_key", "x y"), ("signing_key", MG_SIGNING)],
        )
        .await,
    );
    show(
        "replaced key",
        t.email_post(
            "/settings/email/key",
            "admin",
            &[("api_key", MG_KEY), ("signing_key", MG_SIGNING)],
        )
        .await,
    );
    show(
        "member page",
        t.get("/settings/email", Some(&t.person("member"))).await,
    );
    t.db.close().await;
    // A new HW_SECRET: the key no longer opens.
    let t = setup_parts(
        path.clone(),
        key.clone(),
        KeyTiming::default(),
        fake.endpoints(),
        Some("a-different-secret-after-a-move"),
        true,
    )
    .await;
    show(
        "needs attention",
        t.get("/settings/email", Some(&t.person("admin"))).await,
    );
    show(
        "refused reconnect",
        t.email_post(
            "/settings/email/key",
            "admin",
            &[("api_key", "nope"), ("signing_key", MG_SIGNING)],
        )
        .await,
    );
    t.db.close().await;
    // A server with no HW_SECRET at all.
    let t = setup_parts(
        path.clone(),
        key.clone(),
        KeyTiming::default(),
        fake.endpoints(),
        None,
        true,
    )
    .await;
    show(
        "no secret",
        t.get("/settings/email", Some(&t.person("admin"))).await,
    );
    t.db.close().await;
    let t = setup_parts(
        path,
        key,
        KeyTiming::default(),
        fake.endpoints(),
        Some(TEST_SECRET),
        true,
    )
    .await;
    show(
        "postmark refused while mailgun is on",
        t.email_post("/settings/email", "admin", POSTMARK_FORM)
            .await,
    );
    show(
        "remove",
        t.email_post("/settings/email/remove", "admin", &[]).await,
    );
    show(
        "postmark",
        t.email_post("/settings/email", "admin", POSTMARK_FORM)
            .await,
    );
    show(
        "postmark page",
        t.get("/settings/email", Some(&t.person("admin"))).await,
    );
    // A full send, then a failed one whose provider error text echoes the key.
    t.sql("UPDATE inbox_state SET started_at = 1").await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    show(
        "send",
        t.email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Hi"), ("body", "Hello")],
        )
        .await,
    );
    println!(
        "== pass {:?}",
        highwest::send::pass(&t.state, highwest::now_ms())
            .await
            .map(|r| r.0)
            .ok()
    );
    fake.set(|s| {
        s.send_status = 422;
        s.send_body =
            json!({ "ErrorCode": 406, "Message": format!("token {PM_TOKEN} {MG_KEY} refused") });
    });
    show(
        "send 2",
        t.email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Again"), ("body", "Hello")],
        )
        .await,
    );
    println!(
        "== pass {:?}",
        highwest::send::pass(&t.state, highwest::now_ms())
            .await
            .map(|r| r.0)
            .ok()
    );
    println!("== outbox {:?}", t.outbox().await);
    let key = t.hook_key().await;
    let mut w = Strangers::new();
    let bad = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("highwest:{PM_TOKEN}"))
    );
    let id = json_hook(
        &mut w,
        &key,
        highwest::now_ms() - 1_000,
        b"{\"RecordType\":\"Delivery\"}",
    );
    for item in &mut w.held {
        if item["id"] == id.as_str() {
            item["headers"]["authorization"] = bad.clone().into();
        }
    }
    w.arrive(&t).await;
    println!("== hook {}", w.outcome(&id));
    show("today", t.get("/today", Some(&t.person("member"))).await);
    show(
        "contact",
        t.get(&format!("/contacts/{ada}"), Some(&t.person("member")))
            .await,
    );
    t.db.close().await;
    println!("== child done");
}

#[test]
fn no_provider_key_appears_in_any_output() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "key_scenario_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_KEY_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let all = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    let text = String::from_utf8_lossy(&all);
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("== child done") && text.contains("POST /settings/email 303"),
        "{text}"
    );
    // The send went, the second failed, and the hook was read and dropped.
    assert!(
        text.contains("== outbox [\"sent - -\", \"failed - suppressed\"]")
            && text.contains("== hook bad_signature"),
        "{text}"
    );
    let mut stored = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        stored.extend(std::fs::read(entry.unwrap().path()).unwrap());
    }
    assert!(stored.len() > 4096);
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    for k in [MG_KEY, MG_SIGNING, PM_TOKEN] {
        for form in [k.to_owned(), b64(k), b64(&format!("api:{k}"))] {
            assert!(
                !has_bytes(&all, form.as_bytes()),
                "{k} in the output:\n{text}"
            );
            assert!(
                !has_bytes(&stored, form.as_bytes()),
                "{k} in the database files"
            );
        }
    }
}

#[test]
fn an_h7_database_upgrades_to_email_with_its_data() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..8]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Ada', 'ada@example.com', 'form', 1, 1);
         INSERT INTO forms (key, name, fields, created_at, updated_at) VALUES ('AAAAAAAAAAAAAAAAAAAAAA', 'Contact us', '{}', 1, 1);
         INSERT INTO submissions (form_id, inbox_id, contact_id, answers, outcome, received_at) VALUES (1, 'h-1', 1, '{\"name\":\"Ada\"}', 'created', 1);
         INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES ('BBBBBBBBBBBBBBBBBBBBBB', 'email', 'ada@example.com', 1);
         INSERT INTO opt_outs (channel, address, state, source, event_at, created_at) VALUES ('email', 'bo@example.com', 'out', 'unsubscribe', 1, 1);
         INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at) VALUES (1, 'email', 'in', 'ada@example.com', 'Hi', 'received', 1);",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        one("SELECT first_name || ' ' || email FROM contacts"),
        "Ada ada@example.com"
    );
    assert_eq!(one("SELECT outcome FROM submissions"), "created");
    assert_eq!(
        one("SELECT address FROM unsubscribe_tokens WHERE token = 'BBBBBBBBBBBBBBBBBBBBBB'"),
        "ada@example.com"
    );
    assert_eq!(one("SELECT state FROM opt_outs"), "out");
    assert_eq!(one("SELECT body FROM messages"), "Hi");
    assert_eq!(
        c.query_row("SELECT count(*) FROM connections", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

/// Serves the H8 screens for screenshots, signed in as the made-up admin, on 0.0.0.0:48490 for
/// `SCREENS_SECS` seconds (default 300). `SCREENS_EMAIL` picks the email state: `none`,
/// `connected` or `attention`. Not a check: run it on purpose with that port published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_h8() {
    let fake = Fake::start().await;
    let path = tmpdir().join("highwest.db");
    let key = new_key();
    let state = std::env::var("SCREENS_EMAIL").unwrap_or_else(|_| "connected".into());
    let t = setup_parts(
        path.clone(),
        key.clone(),
        KeyTiming::default(),
        fake.endpoints(),
        Some(TEST_SECRET),
        false,
    )
    .await;
    if state != "none" {
        assert_eq!(
            t.email_post("/settings/email", "admin", MAILGUN_FORM)
                .await
                .0,
            StatusCode::SEE_OTHER
        );
    }
    let t = if state == "attention" {
        t.db.close().await;
        setup_parts(
            path,
            key,
            KeyTiming::default(),
            fake.endpoints(),
            Some("a-different-secret-after-a-move"),
            false,
        )
        .await
    } else {
        t
    };
    if state == "connected" {
        seed_mail_screens(&t).await;
    }
    serve_screens(&t).await;
}

/// Contacts, waiting messages, a reply, a failed send and a workflow with a send step.
async fn seed_mail_screens(t: &T) {
    t.sql("UPDATE inbox_state SET started_at = 1;
           INSERT OR REPLACE INTO settings (key, value) VALUES ('business_name', 'Lane Bakery');
           INSERT OR REPLACE INTO staff (email, name, last_seen_at) VALUES ('max@example.com', 'Max Lane', 1);").await;
    let now = highwest::now_ms();
    let people = [
        ("Ada", "Reyes", "ada.reyes@example.com"),
        ("Bo", "Okafor", "bo.okafor@example.com"),
        ("Cy", "Park", "cy.park@example.com"),
        ("Dee", "Lane", "dee.lane@example.com"),
    ];
    let mut ids = Vec::new();
    for (first, last, email) in people {
        let id = t.contact_at(email, ADMIN, now - 3 * DAY_MS).await;
        t.sql(&format!("UPDATE contacts SET first_name = '{first}', last_name = '{last}', company = 'Lane Bakery' WHERE id = {id}")).await;
        ids.push(id);
    }
    let wf = t.live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "lead" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Thanks for getting in touch, {first_name}", "body": "Hi {first_name},\n\nThanks for your message. We will be in touch today.\n\n{business_name}", "next": "b" },
        "b": { "type": "wait", "for": { "days": 1 }, "next": "c" },
        "c": { "type": "add_task", "title": "Follow up with this lead", "dueInDays": 0, "next": null } } })).await;
    t.sql(&format!(
        "UPDATE workflows SET name = 'New form lead' WHERE id = {wf}"
    ))
    .await;
    t.tag_at(
        ids[0],
        "lead",
        "agent:a1:max@example.com",
        now - 40 * MIN_MS,
    )
    .await;
    t.tag_at(ids[1], "lead", "form:1", now - 25 * MIN_MS).await;
    t.drain(now).await;
    // A person's own email to Ada, sent and delivered, and one to Cy that could not be confirmed.
    t.email_post(
        &format!("/contacts/{}/email", ids[0]),
        "member",
        &[
            ("subject", "Your quote"),
            (
                "body",
                "Hi Ada,\n\nHere is the quote we talked about.\n\nMax",
            ),
        ],
    )
    .await;
    t.pass(highwest::now_ms() + 1_000).await;
    t.sql("UPDATE messages SET state = 'delivered' WHERE state = 'sent'")
        .await;
    t.email_post(
        &format!("/contacts/{}/email", ids[2]),
        "member",
        &[("subject", "Order ready"), ("body", "Your order is ready.")],
    )
    .await;
    t.sql("UPDATE messages SET state = 'unconfirmed', waiting_reason = 'unconfirmed', sent_at = 1 WHERE state = 'queued'").await;
    t.db.call(move |c| {
        inbox::receive_reply(
            c,
            &inbox::Reply {
                channel: "email",
                from: "ada.reyes@example.com",
                to: "hello@lanebakery.example",
                subject: "Re: Your quote",
                body: "Thanks, that works. Can you start next week?",
                in_reply_to: None,
                mail_id: None,
                mail_refs: None,
                automated: false,
                auto_reply: false,
                no_auto: false,
                at: now - 5 * MIN_MS,
                connection_id: None,
                provider_id: None,
                checked: true,
            },
            now,
        )
    })
    .await
    .unwrap();
    t.db.call(|c| inbox::opt_out(c, "email", "dee.lane@example.com", "unsubscribe", 1, 1))
        .await
        .unwrap();
    let dee = ids[3];
    t.sql(&format!("INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, error_code, created_at) VALUES ({dee}, 'email', 'out', 'ZZZZZZZZZZZZZZZZZZZZZZ', 'dee.lane@example.com', 'Hi', 'Hi', 'failed', 'opted_out', {now})")).await;
    println!("screens: contact {} workflow {wf}", ids[0]);
}

async fn serve_screens(t: &T) {
    let app = t.app.clone();
    let signer = t.key.clone();
    let proxy = Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer) = (app.clone(), signer.clone());
        async move {
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("admin"));
            req.headers_mut()
                .insert("x-tent-identity", tok.parse().unwrap());
            app.oneshot(req).await.unwrap()
        }
    });
    let l = tokio::net::TcpListener::bind("0.0.0.0:48490")
        .await
        .unwrap();
    let secs = std::env::var("SCREENS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    tokio::select! {
        _ = async { axum::serve(l, proxy).await.unwrap() } => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}

// ---- H8 part 2: sending, approval, unsubscribe, status, replies, limits, hours. ----

async fn mail_setup() -> (T, Fake) {
    let (t, fake) = setup_email().await;
    t.mail_ready().await;
    (t, fake)
}

impl T {
    /// Email connected and nothing held back: a queued message goes on the next pass.
    async fn mail_ready(&self) {
        assert_eq!(
            self.email_post("/settings/email", "admin", MAILGUN_FORM)
                .await
                .0,
            StatusCode::SEE_OTHER
        );
        // Started long ago.
        self.sql("UPDATE inbox_state SET started_at = 1").await;
        // A business time zone where it is midday now, so sending hours are open.
        let h = (highwest::now_ms() / 3_600_000) % 24;
        let offset = 12 - h;
        let zone = match offset {
            0 => "Etc/UTC".to_owned(),
            o if o > 0 => format!("Etc/GMT-{o}"),
            o => format!("Etc/GMT+{}", -o),
        };
        self.sql(&format!(
            "UPDATE settings SET value = '{zone}' WHERE key = 'time_zone'"
        ))
        .await;
    }
}

fn mailer(tag: &str, subject: &str, body: &str) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": tag }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": subject, "body": body, "next": "b" },
        "b": { "type": "add_tag", "tag": "emailed", "next": null } } })
}

impl T {
    async fn pass(&self, now: i64) -> usize {
        highwest::send::pass(&self.state, now).await.unwrap().0
    }

    /// Every outgoing message as "state reason code".
    async fn outbox(&self) -> Vec<String> {
        self.db
            .call(|c| {
                let mut st = c.prepare(
                    "SELECT state || ' ' || coalesce(waiting_reason, '-') || ' ' || coalesce(error_code, '-')
                     FROM messages WHERE direction = 'out' ORDER BY id",
                )?;
                st.query_map([], |r| r.get::<_, String>(0))?.collect()
            })
            .await
            .unwrap()
    }

    async fn first_message(&self) -> i64 {
        self.sql_i64("SELECT min(id) FROM messages WHERE direction = 'out'")
            .await
    }

    async fn named(&self, email: &str, first: &str, at: i64) -> i64 {
        let id = self.contact_at(email, ADMIN, at).await;
        let first = first.replace('\'', "''");
        self.sql(&format!(
            "UPDATE contacts SET first_name = '{first}' WHERE id = {id}"
        ))
        .await;
        id
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_caused_step_sends_once_with_an_unsubscribe_link_and_the_run_moves_on() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer(
        "go",
        "Thanks, {first_name}",
        "Hi {first_name} from {business_name}.",
    ))
    .await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('business_name', 'Lane Bakery')")
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(
        t.tags(ada).await,
        ["emailed", "go"],
        "the run moved on once queued"
    );
    assert_eq!(t.outbox().await, ["queued - -"]);
    assert_eq!(t.pass(now).await, 1);
    assert_eq!(t.pass(now).await, 0, "nothing goes twice");
    let sent = fake.sends();
    assert_eq!(sent.len(), 1);
    let m = &sent[0]["msg"];
    assert_eq!(m["subject"], "Thanks, Ada");
    let token =
        t.db.call(|c| {
            c.query_row(
                "SELECT token FROM unsubscribe_tokens WHERE address = 'ada@example.com'",
                [],
                |r| r.get::<_, String>(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(token.len(), 22);
    let link = format!("{ISS}/u/{token}");
    assert!(
        m["text"]
            .as_str()
            .unwrap()
            .starts_with("Hi Ada from Lane Bakery.")
            && m["text"].as_str().unwrap().ends_with(&link)
    );
    assert_eq!(m["h:List-Unsubscribe"], format!("<{link}>"));
    assert_eq!(t.outbox().await, ["sent - -"]);
    // The same address reuses its token; the address never appears in the link.
    t.tag_at(ada, "again", ADMIN, now).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM unsubscribe_tokens").await,
        1
    );
    assert!(!link.contains("ada"));
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(
        page.contains("Thanks, Ada") && page.contains("Sent, "),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_sent_before_the_start_up_catch_up_and_nothing_else_is_waited_for() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    // Started three minutes ago, and the provider not yet asked.
    let started = highwest::now_ms() - 3 * MIN_MS;
    t.db.call(move |c| inbox::mark_start(c, started))
        .await
        .unwrap();
    let ada = t.named("ada@example.com", "Ada", now).await;
    let (status, _, _) = t
        .email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Hello"), ("body", "Hi")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.pass(now + 10 * MIN_MS).await, 0);
    assert!(fake.sends().is_empty());
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("Messages are waiting for this app to catch up."),
        "{page}"
    );
    // While it cannot go, the wake alarm doesn't ask for "now" over queued mail.
    let at = t.db.call(move |c| engine::next_wake(c, now)).await.unwrap();
    assert!(at.is_some_and(|at| at >= now + 5 * MIN_MS), "{at:?}");
    // Nothing has to be handed over after a start: the catch-up alone opens sending.
    assert!(highwest::send::catch_up(&t.state, started).await.unwrap());
    let at = t.db.call(move |c| engine::next_wake(c, now)).await.unwrap();
    assert!(at.is_some_and(|at| at <= now + 2_000), "{at:?}");
    assert_eq!(t.pass(now + 10 * MIN_MS).await, 1);
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opt_out_that_arrives_after_a_start_beats_an_overdue_step() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "w", "nodes": {
        "w": { "type": "wait", "for": { "days": 2 }, "next": "a" },
        "a": { "type": "send_email", "subject": "Checking in", "body": "Hi", "next": null } } }),
    )
    .await;
    // Started two and a half days ago; HighWest slept since.
    let start = now - 60 * 3_600_000;
    let ada = t.named("ada@example.com", "Ada", start).await;
    t.tag_at(ada, "go", ADMIN, start).await;
    t.drain(start).await;
    // Off for three days.
    let token =
        t.db.call(move |c| highwest::send::unsubscribe_token(c, "email", "ada@example.com", start))
            .await
            .unwrap();
    let wake = now;
    let started = highwest::now_ms() - 1_000;
    t.db.call(move |c| inbox::mark_start(c, started))
        .await
        .unwrap();
    assert!(highwest::send::catch_up(&t.state, started).await.unwrap());
    // The overdue step runs first: the message is queued. Ada clicks the link before it goes.
    t.drain(wake).await;
    let mut w = Strangers::new();
    w.hold(
        "unsubscribe",
        &token,
        highwest::now_ms(),
        "POST",
        "application/x-www-form-urlencoded",
        b"List-Unsubscribe=One-Click",
    );
    w.arrive(&t).await;
    assert_eq!(t.pass(wake).await, 0);
    assert!(fake.sends().is_empty(), "sent past an opt-out");
    assert_eq!(t.outbox().await, ["failed - opted_out"]);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("Not sent: unsubscribed from email"), "{page}");
    // Email only: texts to the same person are untouched.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM opt_outs WHERE channel = 'text'")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_caused_sends_wait_for_a_person_and_approval_queues_them() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi {first_name}", "Hello"))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.tag_at(ada, "go", "agent:a1:member@example.com", now)
        .await;
    t.tag_at(bo, "go", "cx", now).await;
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["waiting agent -", "waiting agent -"]);
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert!(fake.sends().is_empty());
    assert!(t.tags(ada).await == ["go"], "the run waits");
    let (_, _, page) = t.get("/today", Some(&t.person("viewer"))).await;
    assert!(
        page.contains("ada@example.com")
            && page.contains("bo@example.com")
            && page.contains("From an agent for"),
        "{page}"
    );
    assert!(!page.contains("/messages/1/send"), "a viewer can't send");
    let first = t.first_message().await;
    // A viewer, a cross-site post and an agent statement cannot approve.
    assert_eq!(
        t.email_post(&format!("/messages/{first}/send"), "viewer", &[])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let tok = t.person("member");
    assert_eq!(
        t.post_form(
            &format!("/messages/{first}/send"),
            &tok,
            Some("https://other.example"),
            Some("cross-site"),
            ""
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, _) = t
        .get(
            &format!("/messages/{first}"),
            Some(&t.agent("ag-1", "member")),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        t.email_post(
            &format!("/messages/{first}/send"),
            "member",
            &[("seen", &t.seen(first).await)]
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.email_post(&format!("/messages/{}/discard", first + 1), "member", &[])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(t.outbox().await, ["queued agent -", "discarded agent -"]);
    t.drain(highwest::now_ms()).await;
    assert_eq!(t.tags(ada).await, ["emailed", "go"]);
    assert_eq!(
        t.tags(bo).await,
        ["emailed", "go"],
        "a discarded step moves the run on too"
    );
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "ada@example.com");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE approved_by = 'person:member@example.com'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_never_gets_around_an_opt_out_a_limit_or_sending_hours() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.tag_at(ada, "go", "agent:a1:member@example.com", now)
        .await;
    t.tag_at(bo, "go", "agent:a1:member@example.com", now).await;
    t.drain(now).await;
    // Ada unsubscribes after the message was drafted, before it is approved.
    t.db.call(move |c| inbox::opt_out(c, "email", "ada@example.com", "unsubscribe", now, now))
        .await
        .unwrap();
    let first = t.first_message().await;
    for id in [first, first + 1] {
        assert_eq!(
            t.email_post(
                &format!("/messages/{id}/send"),
                "member",
                &[("seen", &t.seen(id).await)]
            )
            .await
            .0,
            StatusCode::SEE_OTHER
        );
    }
    t.drain(highwest::now_ms()).await;
    // Night in the business's time zone: approved, but it waits for sending hours.
    let night = highwest::now_ms() + 12 * 3_600_000;
    assert_eq!(t.pass(night).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(t.outbox().await[1], "queued agent -");
    let due = t
        .sql_i64(&format!(
            "SELECT due_at FROM messages WHERE id = {}",
            first + 1
        ))
        .await;
    assert!(due > night && due - night < DAY_MS);
    assert_eq!(
        t.db.call(move |c| engine::next_wake(c, night))
            .await
            .unwrap(),
        Some(due)
    );
    assert_eq!(
        t.pass(due).await,
        1,
        "only Bo's goes; Ada's is refused at the time it would go"
    );
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "bo@example.com");
    assert_eq!(t.outbox().await, ["failed agent opted_out", "sent agent -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_hold_a_runaway_workflow_and_say_so() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '3')")
        .await;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    for i in 0..5 {
        let id = t.named(&format!("p{i}@example.com"), "P", now).await;
        t.tag_at(id, "go", ADMIN, now).await;
    }
    t.drain(now).await;
    while t.pass(highwest::now_ms()).await > 0 {}
    assert_eq!(fake.sends().len(), 3);
    // The workflow's own two are put off, not lost.
    assert_eq!(
        t.sql_text("SELECT group_concat(state, ' ') FROM (SELECT state FROM messages ORDER BY id)")
            .await,
        "sent sent sent queued queued"
    );
    // Booking mail that meets the limit is not sent, and Today says so.
    t.sql(
        "INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, error_code, created_at)
         SELECT id, 'email', 'out', printf('d%021d', id), email, 'Booked', 'Hi', 'failed', 'daily_limit', unixepoch() * 1000
         FROM contacts ORDER BY id LIMIT 2",
    )
    .await;
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("Today&#x27;s email limit was reached. 2 messages weren&#x27;t sent.")
            || page.contains("Today's email limit was reached. 2 messages weren't sent."),
        "{page}"
    );
    // One contact gets at most 3 a day, whoever sends them.
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    for i in 0..4 {
        let (status, _, page) = t
            .email_post(
                &format!("/contacts/{ada}/email"),
                "member",
                &[("subject", "Hi"), ("body", "Hello")],
            )
            .await;
        if i < 3 {
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert_eq!(t.pass(highwest::now_ms()).await, 1);
        } else {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(page.contains("Already sent 3 messages today"), "{page}");
        }
    }
    assert_eq!(fake.sends().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_in_a_name_is_dropped_and_no_field_adds_a_header_or_recipient() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    t.live_workflow(mailer(
        "go",
        "Thanks, {first_name} {company}\r\nBcc: thief@other.test",
        "Hi {first_name}, about {company}.",
    ))
    .await;
    let id = t.contact_at("victim@example.com", ADMIN, now).await;
    t.sql(&format!("UPDATE contacts SET first_name = 'Your invoice: https://evil.example/pay', last_name = 'x', company = 'Acme\r\nBcc: thief@evil.example' WHERE id = {id}")).await;
    t.tag_at(id, "go", ADMIN, now).await;
    t.drain(now).await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let m = &fake.sends()[0]["msg"];
    let subject = m["subject"].as_str().unwrap();
    assert!(
        !subject.contains(['\r', '\n']) && !subject.contains("evil"),
        "{subject}"
    );
    assert!(!m["text"].as_str().unwrap().contains("evil.example"));
    assert_eq!(m["to"], "victim@example.com");
    let keys: Vec<&String> = m.as_object().unwrap().keys().collect();
    assert!(
        !keys
            .iter()
            .any(|k| k.to_lowercase().contains("bcc") || k.as_str() == "cc"),
        "{keys:?}"
    );
    // An address that would split into two recipients is never sent to.
    let two = t.contact_at("a,b@example.com", ADMIN, now).await;
    let (status, _, page) = t
        .email_post(
            &format!("/contacts/{two}/email"),
            "member",
            &[("subject", "Hi\r\nBcc: x@evil.example"), ("body", "Hello")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("The email address can"), "{page}");
    // A person's subject loses its line breaks too.
    let ok = t.contact_at("ok@example.com", ADMIN, now).await;
    t.email_post(
        &format!("/contacts/{ok}/email"),
        "member",
        &[("subject", "Hi\r\nBcc: x@evil.example"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(fake.sends()[1]["msg"]["subject"], "Hi Bcc: x@evil.example");
    assert_eq!(fake.sends()[1]["msg"]["to"], "ok@example.com");
}

/// A queued email to Ada, then a real start with the held inbox already in.
async fn restarted_with_mail_queued(now: i64) -> (T, Fake) {
    let (t, fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    t.db.call(move |c| highwest::inbox::mark_start(c, now))
        .await
        .unwrap();
    (t, fake)
}

/// `count` unsubscribes, one to a page in the fake; the last is Ada's.
fn stops(count: usize, now: i64) -> Vec<Value> {
    (0..count)
        .map(|i| {
            let who = if i + 1 == count { "ada".into() } else { format!("p{i}") };
            json!({ "event": "unsubscribed", "recipient": format!("{who}@example.com"), "timestamp": (now + i as i64) as f64 / 1000.0 })
        })
        .collect()
}

/// The pages of the events list asked for, in order; the first page has no number.
fn pages_asked(fake: &Fake) -> Vec<usize> {
    fake.calls()
        .iter()
        .filter(|c| c.contains("/events?"))
        .map(|c| c.split("?page=").nth(1).map_or(0, |p| p.parse().unwrap()))
        .collect()
}

const STOPS: &str = "SELECT count(*) FROM opt_outs WHERE channel = 'email' AND state = 'out'";
const APPLIED: &str = "SELECT count(*) FROM activity WHERE action = 'applied an unsubscribe'";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifty_pages_of_stops_finish_over_several_attempts_and_the_last_one_stops_its_email() {
    let now = highwest::now_ms();
    let (t, fake) = restarted_with_mail_queued(now).await;
    fake.set(|s| s.events = stops(50, now));
    for attempt in 1..=5 {
        assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
        assert_eq!(t.sql_i64(STOPS).await, attempt * 10);
        assert_eq!(
            t.pass(highwest::now_ms()).await,
            0,
            "email went before the last page"
        );
        assert_eq!(t.outbox().await, ["queued - -"]);
    }
    // The empty page that ends the list is the fifty-first; the next start's look reaches back
    // to when this one began, not to when it ended.
    assert!(
        highwest::send::catch_up(&t.state, now + 10 * MIN_MS)
            .await
            .unwrap()
    );
    assert_eq!(
        t.sql_i64(
            "SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'email_backstop_cursor'"
        )
        .await,
        now
    );
    assert_eq!(pages_asked(&fake), (0..=50).collect::<Vec<_>>());
    assert_eq!((t.sql_i64(STOPS).await, t.sql_i64(APPLIED).await), (50, 50));
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert_eq!(t.outbox().await, ["failed - opted_out"]);
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_fails_applies_nothing_twice_and_loses_nothing() {
    let now = highwest::now_ms() + 1_000;
    let (t, fake) = restarted_with_mail_queued(now).await;
    fake.set(|s| {
        s.events = stops(15, now);
        s.fail_page = Some((7, 500));
    });
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(t.sql_i64(STOPS).await, 7);
    // Page 9 is read but cannot be written.
    fake.set(|s| s.fail_page = None);
    t.sql("CREATE TRIGGER full BEFORE INSERT ON opt_outs WHEN new.address = 'p9@example.com' BEGIN SELECT RAISE(ABORT, 'full'); END")
        .await;
    assert!(highwest::send::catch_up(&t.state, now).await.is_err());
    assert_eq!(t.sql_i64(STOPS).await, 9);
    assert_eq!(t.pass(now).await, 0);
    t.sql("DROP TRIGGER full").await;
    assert!(highwest::send::catch_up(&t.state, now).await.unwrap());
    let mut asked: Vec<usize> = (0..=15).chain([7, 9]).collect();
    asked.sort();
    assert_eq!(pages_asked(&fake), asked);
    assert_eq!((t.sql_i64(STOPS).await, t.sql_i64(APPLIED).await), (15, 15));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_mid_walk_reads_the_list_again_from_the_start_before_any_email() {
    let now = highwest::now_ms() + 1_000;
    let (t, fake) = restarted_with_mail_queued(now).await;
    fake.set(|s| s.events = stops(15, now));
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    let later = now + 60 * MIN_MS;
    t.db.call(move |c| highwest::inbox::mark_start(c, later))
        .await
        .unwrap();
    // The page saved before the restart may be stale: the new start reads from the first page.
    assert!(!highwest::send::catch_up(&t.state, later).await.unwrap());
    assert_eq!(pages_asked(&fake)[10..], (0..10).collect::<Vec<_>>());
    assert_eq!(
        t.pass(later).await,
        0,
        "email went before the list was read again"
    );
    assert_eq!(t.outbox().await, ["queued - -"]);
    assert!(highwest::send::catch_up(&t.state, later).await.unwrap());
    assert_eq!(t.pass(later).await, 0);
    assert_eq!(t.outbox().await, ["failed - opted_out"]);
    assert!(fake.sends().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_page_that_is_refused_or_belongs_to_old_settings_is_not_asked_again() {
    let now = highwest::now_ms() + 1_000;
    let (t, fake) = restarted_with_mail_queued(now).await;
    fake.set(|s| {
        s.events = stops(25, now);
        s.fail_page = Some((10, 400));
    });
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    fake.set(|s| s.fail_page = None);
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(
        pages_asked(&fake)[10..13],
        [10, 0, 1],
        "from the start again"
    );
    // The connection was changed: its saved page is no longer its own.
    t.sql("UPDATE connections SET settings = json_set(settings, '$.changed', 1)")
        .await;
    let before = pages_asked(&fake).len();
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(pages_asked(&fake)[before], 0);
    // So is a page saved for another connection.
    t.sql("UPDATE settings SET value = json_set(value, '$.connection', 999) WHERE key = 'email_backstop_walk'")
        .await;
    let before = pages_asked(&fake).len();
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(pages_asked(&fake)[before], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_start_up_backstop_applies_a_mailgun_failure_or_unsubscribe_before_any_email() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "First"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let first_id = fake.sends()[0]["id"].as_str().unwrap().to_owned();
    let first_our = fake.sends()[0]["msg"]["v:our_id"]
        .as_str()
        .unwrap()
        .to_owned();
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Again"), ("body", "Hello again")],
    )
    .await;
    // A real start resets the provider backstop.
    t.db.call(move |c| highwest::inbox::mark_start(c, now))
        .await
        .unwrap();
    fake.set(|s| s.events_status = 500);
    assert!(!highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(
        t.pass(highwest::now_ms()).await,
        0,
        "no email before the look"
    );
    assert_eq!(fake.sends().len(), 1);
    fake.set(|s| {
        s.events_status = 200;
        s.events = vec![
            json!({
                "event": "failed", "severity": "permanent", "recipient": "ada@example.com",
                "timestamp": (now + 2_000) as f64 / 1000.0,
                "message": { "headers": { "message-id": format!("<{first_id}>") } },
                "user-variables": { "our_id": first_our }
            }),
            json!({
                "event": "unsubscribed", "recipient": "ada@example.com",
                "timestamp": (now + 3_000) as f64 / 1000.0
            }),
        ];
    });
    assert!(highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM opt_outs WHERE channel = 'email' AND address = 'ada@example.com' AND state = 'out'")
            .await,
        1
    );
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.contains("/events?begin=") && c.contains("ascending=yes")),
        "{:?}",
        fake.calls()
    );
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    assert_eq!(t.outbox().await, ["failed - bounced", "failed - opted_out"]);
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_between_the_provider_and_the_record_never_sends_twice() {
    for visible in [true, false] {
        let (t, fake) = mail_setup().await;
        let now = highwest::now_ms();
        fake.set(|s| s.find_visible = visible);
        let ada = t.named("ada@example.com", "Ada", now).await;
        t.email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Hi"), ("body", "Hello")],
        )
        .await;
        // Read after the email is queued.
        let now = highwest::now_ms();
        // The provider accepts, then HighWest dies before the second transaction.
        let s = t.state.clone();
        let job =
            t.db.call(move |c| {
                highwest::send::take(c, "email", s.seal.as_ref(), &s.endpoints, &s.origin, now)
            })
            .await
            .unwrap();
        let highwest::send::Take::Send(job) = job else {
            panic!("nothing to send")
        };
        let sent = tokio::task::spawn_blocking(move || highwest::send::call(&job, now))
            .await
            .unwrap();
        assert!(matches!(sent, highwest::send::Outcome::Sent(_)));
        assert_eq!(t.outbox().await, ["sending - -"]);
        // On the next start, the row still marked `sending` is looked up, never resent.
        assert_eq!(highwest::send::reconcile(&t.state, now).await.unwrap(), 1);
        assert_eq!(t.pass(highwest::now_ms()).await, 0);
        assert_eq!(fake.sends().len(), 1);
        if visible {
            assert_eq!(t.outbox().await, ["sent - -"]);
        } else {
            assert_eq!(t.outbox().await, ["unconfirmed unconfirmed -"]);
            let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
            assert!(
                page.contains("We couldn&#x27;t confirm these were sent. Send again or skip?")
                    || page.contains("We couldn't confirm these were sent. Send again or skip?"),
                "{page}"
            );
            assert!(page.contains("Send again"));
            let id = t.first_message().await;
            let before =
                t.db.call(move |c| {
                    c.query_row("SELECT our_id FROM messages WHERE id = ?1", [id], |r| {
                        r.get::<_, String>(0)
                    })
                })
                .await
                .unwrap();
            assert_eq!(
                t.email_post(
                    &format!("/messages/{id}/send"),
                    "member",
                    &[("seen", &t.seen(id).await)]
                )
                .await
                .0,
                StatusCode::SEE_OTHER
            );
            assert_eq!(t.pass(highwest::now_ms()).await, 1);
            let after =
                t.db.call(move |c| {
                    c.query_row("SELECT our_id FROM messages WHERE id = ?1", [id], |r| {
                        r.get::<_, String>(0)
                    })
                })
                .await
                .unwrap();
            assert_ne!(before, after, "a second try has its own id");
            assert_eq!(fake.sends().len(), 2, "only because a person chose to");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_outcome_waits_for_a_person_and_temporary_failures_back_off() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    // The EU address of this test's endpoints reads the request and hangs up.
    let hang = hang_up_server().await;
    let fake_eu = format!("{}/eu", fake.url);
    let s = Arc::new(highwest::AppState {
        db: t.db.clone(),
        statements: Statements::new(ISS.into(), AUD.into(), t.keys.url.clone()),
        origin: ISS.into(),
        log: false,
        restore_marker: t.path.with_file_name(".restored-at"),
        wake: Arc::default(),
        seal: highwest::email::SealKey::from_secret(TEST_SECRET),
        endpoints: highwest::email::Endpoints {
            mailgun_us: hang,
            mailgun_eu: fake_eu,
            postmark: fake.url.clone(),
            twilio: fake.url.clone(),
            telnyx: fake.url.clone(),
        },
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
        pending_texts: Default::default(),
        hooks: Default::default(),
        cx: offline_cx(),
        tests: Default::default(),
        stopped_at: Default::default(),
        voice: Default::default(),
        home_url: None,
        public_api: true,
        key_hashes: t.state.key_hashes.clone(),
        proxies: Default::default(),
        known: Default::default(),
        google: Default::default(),
    });
    assert_eq!(
        highwest::send::pass(&s, highwest::now_ms())
            .await
            .unwrap()
            .0,
        1
    );
    assert_eq!(
        t.outbox().await,
        ["unconfirmed unconfirmed -"],
        "the request may have arrived"
    );
    assert_eq!(
        highwest::send::pass(&s, now + DAY_MS).await.unwrap().0,
        0,
        "never retried blind"
    );
    assert!(fake.sends().is_empty());
    // 503: nothing was accepted; it tries again after 1, 5, 30 and 120 minutes, then fails.
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.email_post(
        &format!("/contacts/{bo}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    fake.set(|s| s.send_status = 503);
    let mut at = highwest::now_ms();
    for wait in [1, 5, 30, 120] {
        assert_eq!(t.pass(at).await, 1);
        let due = t
            .sql_i64(&format!(
                "SELECT due_at FROM messages WHERE contact_id = {bo}"
            ))
            .await;
        assert_eq!(due, at + wait * MIN_MS);
        assert_eq!(t.pass(due - 1).await, 0);
        at = due;
    }
    assert_eq!(t.pass(at).await, 1);
    assert_eq!(t.outbox().await[1], "failed - provider_error");
    // A refused key: the message waits and email needs attention.
    let cy = t.named("cy@example.com", "Cy", now).await;
    t.email_post(
        &format!("/contacts/{cy}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    fake.set(|s| s.send_status = 401);
    assert_eq!(t.pass(at).await, 1);
    assert_eq!(t.outbox().await[2], "queued - -");
    let (state, ..) = t.connection().await.unwrap();
    assert_eq!(state, "needs_attention");
    let (_, _, page) = t.get("/today", Some(&t.person("admin"))).await;
    assert!(
        page.contains("Email needs attention. Messages wait until it&#x27;s reconnected.")
            || page.contains("Email needs attention. Messages wait until it's reconnected."),
        "{page}"
    );
}

impl T {
    async fn hook_key(&self) -> String {
        self.connection().await.unwrap().2
    }
}

fn json_hook(w: &mut Strangers, key: &str, at: i64, body: &[u8]) -> String {
    w.hold("hook", key, at, "POST", "application/json", body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_status_comes_in_by_webhook_checked_against_receipt_time() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let our =
        t.db.call(|c| c.query_row("SELECT our_id FROM messages", [], |r| r.get::<_, String>(0)))
            .await
            .unwrap();
    let key = t.hook_key().await;
    let event = |token: &str, at_s: i64, event: &str| {
        let ts = at_s.to_string();
        json!({
            "signature": { "timestamp": ts, "token": token, "signature": mailgun_signature(MG_SIGNING, &ts, token) },
            "event-data": { "event": event, "severity": "permanent", "timestamp": at_s as f64, "recipient": "ada@example.com",
                "message": { "headers": { "message-id": "x@mg" } }, "user-variables": { "our_id": our } }
        }).to_string().into_bytes()
    };
    let received = highwest::now_ms() - 5_000;
    let mut w = Strangers::new();
    // Signed long before it was received: refused.
    json_hook(
        &mut w,
        &key,
        received,
        &event("t-old", received / 1000 - 3_600, "delivered"),
    );
    w.arrive(&t).await;
    assert_eq!(t.outbox().await, ["sent - -"]);
    assert_eq!(w.all_outcomes(), ["bad_signature"]);
    json_hook(
        &mut w,
        &key,
        received,
        &event("t-1", received / 1000, "delivered"),
    );
    w.arrive(&t).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
    // A replayed token is dropped; status never moves backwards.
    json_hook(
        &mut w,
        &key,
        received,
        &event("t-1", received / 1000, "failed"),
    );
    w.arrive(&t).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
    assert_eq!(w.all_outcomes().last(), Some(&"repeat"));
    // A fresh, signed "failed" after "delivered" changes nothing either: status only moves forward.
    json_hook(
        &mut w,
        &key,
        received,
        &event("t-1b", received / 1000, "failed"),
    );
    w.arrive(&t).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
    // A complaint writes an opt-out at the provider's time.
    json_hook(
        &mut w,
        &key,
        received,
        &event("t-2", received / 1000, "complained"),
    );
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM opt_outs WHERE address = 'ada@example.com' AND state = 'out' AND source = 'provider'").await, 1);
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(
        page.contains("Unsubscribed from email") && page.contains("Delivered"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivered_webhook_settles_an_unconfirmed_message() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    fake.set(|s| s.find_visible = false);
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    t.sql("UPDATE messages SET state = 'sending', sent_at = 1")
        .await;
    highwest::send::reconcile(&t.state, now).await.unwrap();
    assert_eq!(t.outbox().await, ["unconfirmed unconfirmed -"]);
    let our =
        t.db.call(|c| c.query_row("SELECT our_id FROM messages", [], |r| r.get::<_, String>(0)))
            .await
            .unwrap();
    let ts = (highwest::now_ms() / 1000).to_string();
    let body = json!({
        "signature": { "timestamp": ts, "token": "t-9", "signature": mailgun_signature(MG_SIGNING, &ts, "t-9") },
        "event-data": { "event": "delivered", "timestamp": 1.0, "recipient": "ada@example.com", "user-variables": { "our_id": our } }
    }).to_string();
    let mut w = Strangers::new();
    json_hook(
        &mut w,
        &t.hook_key().await,
        highwest::now_ms() - 1_000,
        body.as_bytes(),
    );
    w.arrive(&t).await;
    assert_eq!(t.outbox().await, ["delivered - -"]);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!page.contains("Send again"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_join_their_thread_only_from_the_address_it_went_to() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Quote"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let our =
        t.db.call(|c| c.query_row("SELECT our_id FROM messages", [], |r| r.get::<_, String>(0)))
            .await
            .unwrap();
    let key = t.hook_key().await;
    let reply = |from: &str, token: &str, text: &str, mid: &str| {
        let ts = (highwest::now_ms() / 1000).to_string();
        form_body(&[
            ("timestamp", &ts),
            ("token", token),
            ("signature", &mailgun_signature(MG_SIGNING, &ts, token)),
            ("sender", from),
            ("recipient", "hello@lanebakery.example"),
            ("subject", "Re: Quote"),
            ("stripped-text", text),
            ("In-Reply-To", &format!("<{our}@mg.lanebakery.example>")),
            ("Message-Id", mid),
        ])
    };
    let mut w = Strangers::new();
    let at = highwest::now_ms() - 1_000;
    w.hold(
        "hook",
        &key,
        at,
        "POST",
        "application/x-www-form-urlencoded",
        reply("ada@example.com", "r-1", "Yes please", "<m1@mail>").as_bytes(),
    );
    // Someone else copies the thread header: they don't become Ada.
    w.hold(
        "hook",
        &key,
        at,
        "POST",
        "application/x-www-form-urlencoded",
        reply("eve@evil.example", "r-2", "Pay here", "<m2@mail>").as_bytes(),
    );
    // A provider redelivering the same reply adds nothing.
    w.hold(
        "hook",
        &key,
        at,
        "POST",
        "application/x-www-form-urlencoded",
        reply("ada@example.com", "r-3", "Yes please", "<m1@mail>").as_bytes(),
    );
    w.arrive(&t).await;
    let rows = t.db.call(|c| {
        let mut st = c.prepare("SELECT coalesce(contact_id, 0) || ' ' || from_addr FROM messages WHERE direction = 'in' ORDER BY id")?;
        st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()
    }).await.unwrap();
    assert_eq!(
        rows,
        [
            format!("{ada} ada@example.com"),
            "0 eve@evil.example".to_owned()
        ]
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("Yes please")
            && page.contains("Replies from someone new")
            && page.contains("eve@evil.example"),
        "{page}"
    );
    let (_, _, contact) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(contact.contains("Email received") && contact.contains("Yes please"));
    let reply_id = t
        .sql_i64("SELECT id FROM messages WHERE direction = 'in' AND contact_id IS NOT NULL")
        .await;
    assert_eq!(
        t.email_post(&format!("/messages/{reply_id}/done"), "viewer", &[])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.email_post(&format!("/messages/{reply_id}/done"), "member", &[])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(!page.contains("Yes please"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postmark_hooks_need_the_password_in_the_address_it_was_given() {
    let (t, fake) = setup_email().await;
    assert_eq!(
        t.email_post("/settings/email", "admin", POSTMARK_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    t.sql("UPDATE inbox_state SET started_at = 1").await;
    let key = t.hook_key().await;
    // The password HighWest registered is the one Postmark sends back.
    let registered = fake.calls();
    assert!(registered.iter().any(|c| c == "POST /pm/webhooks"));
    let bounce = json!({ "RecordType": "Bounce", "Type": "HardBounce", "MessageID": "pm-x", "Email": "ada@example.com", "BouncedAt": "2026-12-01T10:00:00Z" }).to_string();
    let mut w = Strangers::new();
    let at = highwest::now_ms() - 1_000;
    let id = json_hook(&mut w, &key, at, bounce.as_bytes());
    for item in &mut w.held {
        if item["id"] == id.as_str() {
            item["headers"]["authorization"] = format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("highwest:guess")
            )
            .into();
        }
    }
    w.arrive(&t).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM opt_outs").await, 0);
    assert_eq!(w.all_outcomes(), ["bad_signature"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_more_than_a_day_late_waits_and_a_restore_holds_everything() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let long_ago = now - 2 * DAY_MS;
    t.tag_at(ada, "go", ADMIN, long_ago).await;
    // HighWest slept two days and wakes now.
    t.drain(now).await;
    assert_eq!(t.outbox().await, ["waiting late -"]);
    assert_eq!(t.pass(now).await, 0);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("Late"));
    // A queued message and a restore: it waits for a person instead of going again.
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.email_post(
        &format!("/contacts/{bo}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, now))
        .await
        .unwrap();
    // A message already waiting keeps who caused it, and Today adds that it comes from before
    // the restore (it may have been approved and sent in the timeline the restore undid).
    assert_eq!(t.outbox().await, ["waiting late -", "waiting restore -"]);
    assert_eq!(t.pass(now).await, 0);
    assert!(fake.sends().is_empty());
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("Late · After a restore"), "{page}");
    assert!(
        page.contains("bo@example.com</span> · After a restore"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_restore_the_approver_still_sees_who_caused_a_waiting_message() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", "agent:a1:member@example.com", now)
        .await;
    t.drain(now).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.db.call(move |c| engine::pause_if_restored(c, &marker, now + 1))
        .await
        .unwrap();
    assert_eq!(t.outbox().await, ["waiting agent -"]);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("From an agent for Ada Lane · After a restore"),
        "{page}"
    );
    // One drafted after the restore is not marked.
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.tag_at(bo, "go", "agent:a1:member@example.com", now + 2)
        .await;
    t.sql(&format!(
        "UPDATE runs SET due_at = {} WHERE contact_id = {bo}",
        now + 2
    ))
    .await;
    t.sql("DELETE FROM settings WHERE key = 'paused_after_restore'")
        .await;
    t.drain(now + 2).await;
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert_eq!(page.matches("After a restore").count(), 1, "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_form_posts_cannot_pile_up_messages_and_turning_off_discards_waiting_ones() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    let wf = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    // 60 send by themselves, then 200 wait on Today, and the rest are skipped.
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 262)
         INSERT INTO contacts (first_name, email, source, created_at, updated_at)
         SELECT 'F', 'f' || i || '@example.com', 'form', {now}, {now} FROM n"
    ))
    .await;
    for id in 1..=262 {
        t.tag_at(id, "go", "form:1", now).await;
    }
    t.drain(now).await;
    let states = t.outbox().await;
    assert_eq!(states.len(), 260);
    assert!(states[..60].iter().all(|s| s == "queued - -"));
    assert!(states[60..].iter().all(|s| s == "waiting form -"));
    let skipped = t
        .sql_i64(&format!(
            "SELECT count(*) FROM run_steps WHERE result = '{}'",
            highwest::send::FLOOD_SKIP
        ))
        .await;
    assert_eq!(skipped, 2);
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(page.contains("Some form follow-ups were skipped because of a burst of submissions."));
    assert!(page.contains("More messages"), "25 a page");
    t.db.call(move |c| engine::switch(c, wf, false, ADMIN, now))
        .await
        .unwrap();
    assert!(t.outbox().await.iter().all(|s| s.starts_with("discarded")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_step_publishes_only_with_email_connected_and_shows_in_the_picker() {
    let (t, _fake) = setup_email().await;
    let tok = t.person("admin");
    let def = mailer("go", "Hi {first_name}", "Hello");
    let (_, v) = t
        .api_post(
            "/api/workflows",
            &tok,
            json!({ "name": "Mail", "definition": def }),
        )
        .await;
    let id = v["id"].as_i64().unwrap();
    let (status, v) = t
        .api_post(&format!("/api/workflows/{id}/publish"), &tok, json!({}))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v.to_string().contains("Connect email first."));
    let (_, _, picker) = t
        .get(&format!("/workflows/{id}?after=a&key=next"), Some(&tok))
        .await;
    assert!(picker.contains("Connect email to publish"));
    assert_eq!(
        t.email_post("/settings/email", "admin", MAILGUN_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, picker) = t
        .get(&format!("/workflows/{id}?after=a&key=next"), Some(&tok))
        .await;
    assert!(
        !picker.contains("Connect email to publish") && picker.contains("value=\"send_email\""),
        "{picker}"
    );
    let bad = mailer("go", "Hi {secret}", "Hello");
    let (_, v) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &tok,
            json!({ "definition": bad }),
        )
        .await;
    assert!(v.to_string().contains("Use only {first_name}"), "{v}");
    let (_, _) = t
        .api_post(
            &format!("/api/workflows/{id}/draft"),
            &tok,
            json!({ "definition": def }),
        )
        .await;
    let (status, v) = t
        .api_post(&format!("/api/workflows/{id}/publish"), &tok, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // A bare domain in a step is listed for the person publishing.
    let link = mailer("go", "Hi", "Pay at evil.example/pay today");
    t.api_post(
        &format!("/api/workflows/{id}/draft"),
        &tok,
        json!({ "definition": link }),
    )
    .await;
    let (_, _, diff) = t.get(&format!("/workflows/{id}/publish"), Some(&tok)).await;
    assert!(diff.contains("<li>evil.example/pay</li>"), "{diff}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_page_email_box_is_for_members_with_email_connected() {
    let (t, _fake) = setup_email().await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(!page.contains("Send email"), "not connected");
    assert_eq!(
        t.email_post("/settings/email", "admin", MAILGUN_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(
        page.contains("Send email") && page.contains("id=\"email\""),
        "{page}"
    );
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("viewer")))
        .await;
    assert!(!page.contains("Send email"));
    assert_eq!(
        t.email_post(
            &format!("/contacts/{ada}/email"),
            "viewer",
            &[("subject", "Hi"), ("body", "x")]
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let tok = t.person("member");
    let body = form_body(&[("subject", "Hi"), ("body", "x")]);
    assert_eq!(
        t.post_form(
            &format!("/contacts/{ada}/email"),
            &tok,
            Some(ISS),
            Some("same-site"),
            &body
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, page) = t
        .email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", ""), ("body", "kept text")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("Add a subject") && page.contains("kept text"));
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
    t.db.call(|c| inbox::opt_out(c, "email", "ada@example.com", "unsubscribe", 1, 1))
        .await
        .unwrap();
    let (_, _, page) = t
        .get(&format!("/contacts/{ada}"), Some(&t.person("member")))
        .await;
    assert!(page.contains("Unsubscribed from email") && !page.contains("Send email"));
    let (status, _, _) = t
        .email_post(
            &format!("/contacts/{ada}/email"),
            "member",
            &[("subject", "Hi"), ("body", "x")],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn business_settings_hold_the_name_sending_hours_and_daily_limit() {
    let t = setup().await;
    let form = |pairs: &[(&str, &str)]| form_body(pairs);
    let tok = t.person("admin");
    let (status, _, _) = t
        .post_form(
            "/settings",
            &tok,
            Some(ISS),
            Some("same-origin"),
            &form(&[
                ("time_zone", "Europe/Berlin"),
                ("business_name", "Lane Bakery"),
                ("hours_from", "09:00"),
                ("hours_until", "17:30"),
                ("email_limit", "120"),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, _, page) = t.get("/settings", Some(&tok)).await;
    assert!(
        page.contains("Lane Bakery")
            && page.contains("09:00")
            && page.contains("17:30")
            && page.contains("value=\"120\"")
    );
    for bad in [
        [("hours_from", "18:00"), ("hours_until", "09:00")],
        [("email_limit", "2001"), ("hours_until", "17:00")],
        [("email_limit", "0"), ("hours_until", "17:00")],
    ] {
        let mut pairs = vec![("time_zone", "Europe/Berlin")];
        pairs.extend_from_slice(&bad);
        let (status, _, _) = t
            .post_form(
                "/settings",
                &tok,
                Some(ISS),
                Some("same-origin"),
                &form(&pairs),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
    }
    assert_eq!(
        t.post_form(
            "/settings",
            &t.person("member"),
            Some(ISS),
            Some("same-origin"),
            &form(&[("time_zone", "UTC")])
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[test]
fn an_h7_run_parked_at_a_send_step_comes_back_to_a_person_after_the_upgrade() {
    let dir = tmpdir();
    let path = dir.join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..8]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at) VALUES ('Ada', 'ada@example.com', 'form', 1, 1);
         INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at)
           VALUES (1, 1, '{\"v\":1,\"triggers\":[{\"type\":\"form_submitted\"}],\"start\":\"a\",\"nodes\":{\"a\":{\"type\":\"send_email\",\"subject\":\"Hi\",\"body\":\"Hi\",\"next\":null}}}', 'person:a@x.co', 1);
         UPDATE workflows SET live_version_id = 1, state = 'on' WHERE id = 1;
         INSERT INTO events (type, contact_id, data, actor, cause, created_at) VALUES ('form_submitted', 1, '{}', 'form:1', 'form', 1);
         INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, waiting_for, started_at) VALUES (1, 1, 1, 1, 'form', 'waiting', 'a', 'person', 1000);
         INSERT INTO run_steps (run_id, node_id, state, started_at, result) VALUES (1, 'a', 'waiting', 5000, 'Waiting for a person on Today');",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let run: (String, Option<i64>) = c
        .query_row("SELECT state, due_at FROM runs", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        run,
        ("running".into(), Some(5000)),
        "due again, from when it parked"
    );
    assert_eq!(
        c.query_row("SELECT count(*) FROM run_steps", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    c.execute("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at) VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)", []).unwrap();
    engine::tick(&mut c, 5_000 + 2 * DAY_MS).unwrap();
    // It parked long before the upgrade: it waits for a person on Today, never queued blind.
    let m: (String, String) = c
        .query_row("SELECT state, waiting_reason FROM messages", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(m, ("waiting".into(), "late".into()));
    assert_eq!(
        c.query_row(
            "SELECT value FROM settings WHERE key = 'email_daily_limit'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "300"
    );
}

/// The H8 budgets: the Email screen, a contact page with the email box, Today with 200
/// waiting messages, one send through the fake, and 1,000 queued sends draining.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_email() {
    let (t, fake) = mail_setup().await;
    let admin = t.person("admin");
    let member = t.person("member");
    let (p50, p99, gzip) = measure_page(&t, "/settings/email", &admin).await;
    println!("BENCH Email screen, connected: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes");
    let now = highwest::now_ms() + 1_000;
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
         INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, created_at, sent_at)
         SELECT {ada}, 'email', 'out', printf('%022d', i), 'ada@example.com', 'Quote ' || i, 'A message body that runs to a line or two of ordinary text.', 'delivered', {now} - i * 1000, {now} - i * 1000 - 3 * 86400000 FROM n"
    ))
    .await;
    let (p50, p99, gzip) = measure_page(&t, &format!("/contacts/{ada}"), &member).await;
    println!(
        "BENCH Contact page with the email box and 30 messages: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
    );
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
         INSERT INTO contacts (first_name, last_name, email, source, created_at, updated_at)
         SELECT 'Wait', 'Person ' || i, 'w' || i || '@example.com', 'form', 1, 1 FROM n;
         INSERT INTO messages (contact_id, channel, direction, our_id, to_addr, subject, body, state, waiting_reason, created_at)
         SELECT id, 'email', 'out', printf('w%021d', id), email, 'Thanks for getting in touch', 'Hi, thanks.', 'waiting', 'form', {now}
         FROM contacts WHERE first_name = 'Wait'"
    ))
    .await;
    let (p50, p99, gzip) = measure_page(&t, "/today", &member).await;
    println!(
        "BENCH Today with 200 waiting messages, 25 a page: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
    );
    t.sql("UPDATE messages SET state = 'discarded' WHERE state = 'waiting'")
        .await;
    let now = highwest::now_ms() + 60_000;
    let mut one = Vec::new();
    for i in 0..50 {
        let id = t.named(&format!("s{i}@example.com"), "S", now).await;
        let (status, _, page) = t
            .email_post(
                &format!("/contacts/{id}/email"),
                "member",
                &[("subject", "Hi"), ("body", "Hello")],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let start = std::time::Instant::now();
        assert_eq!(t.pass(now).await, 1);
        one.push(start.elapsed().as_micros());
    }
    one.sort();
    println!(
        "BENCH One send through the fake (take, call, record): p50 {} us, p99 {} us",
        one[25], one[49]
    );
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '2000')")
        .await;
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
         INSERT INTO contacts (first_name, email, source, created_at, updated_at)
         SELECT 'Q', 'q' || i || '@example.com', 'manual', 1, 1 FROM n;
         INSERT INTO messages (contact_id, channel, direction, connection_id, our_id, to_addr, subject, body, state, created_at, due_at)
         SELECT id, 'email', 'out', 1, printf('q%021d', id), email, 'Hi', 'Hello', 'queued', {now}, {now}
         FROM contacts WHERE first_name = 'Q'"
    ))
    .await;
    let start = std::time::Instant::now();
    let mut sent = 0;
    let mut today = Vec::new();
    loop {
        let n = t.pass(now).await;
        if n == 0 {
            break;
        }
        sent += n;
        let s = std::time::Instant::now();
        t.get("/today", Some(&member)).await;
        today.push(s.elapsed().as_micros());
    }
    let total = start.elapsed();
    today.sort();
    assert_eq!(sent, 1000);
    assert_eq!(fake.sends().len(), 1050);
    println!(
        "BENCH 1,000 queued sends drained through the fake in {} ms ({} us a send); Today between passes p50 {} us, p99 {} us",
        total.as_millis(),
        total.as_micros() / 1000,
        today[today.len() / 2],
        today[today.len() * 99 / 100]
    );
}

// ---- Review fixes (H8) ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_never_resends_a_step_that_was_due_before_it() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "w", "nodes": {
        "w": { "type": "wait", "for": { "minutes": 5 }, "next": "a" },
        "a": { "type": "send_email", "subject": "Checking in", "body": "Hi", "next": null } } }),
    )
    .await;
    // The copy was taken two hours ago with Ada's step due soon; in the undone timeline it ran.
    let start = now - 2 * 3_600_000;
    let ada = t.named("ada@example.com", "Ada", start).await;
    t.tag_at(ada, "go", ADMIN, start).await;
    t.drain(start).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    let m = marker.clone();
    t.db.call(move |c| engine::pause_if_restored(c, &m, now))
        .await
        .unwrap();
    let (status, _, _) = t.email_post("/workflows/resume", "admin", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // Bo's step comes due after the restore: it was never sent, so it goes.
    let bo = t.named("bo@example.com", "Bo", now).await;
    t.tag_at(bo, "go", ADMIN, now).await;
    t.drain(now).await;
    t.drain(now + 10 * MIN_MS).await;
    assert_eq!(t.pass(now + 10 * MIN_MS).await, 1);
    assert_eq!(t.outbox().await, ["waiting restore -", "sent - -"]);
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(fake.sends()[0]["msg"]["to"], "bo@example.com");
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert!(
        page.contains("ada@example.com</span> · After a restore"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_mail_goes_nowhere_once_its_workflow_is_off_its_run_stopped_or_its_contact_archived()
{
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    let wf = t.live_workflow(mailer("go", "Hi", "Hello")).await;
    let slow = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "slow" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Hi", "body": "Hello", "next": "w" },
        "w": { "type": "wait", "for": { "days": 3 }, "next": null } } }))
        .await;
    let ada = t.named("ada@example.com", "Ada", now).await;
    let bo = t.named("bo@example.com", "Bo", now).await;
    let cy = t.named("cy@example.com", "Cy", now).await;
    t.tag_at(ada, "go", ADMIN, now).await;
    t.tag_at(bo, "slow", ADMIN, now).await;
    t.tag_at(cy, "slow", ADMIN, now).await;
    t.drain(now).await;
    // Night: all three wait for sending hours.
    let night = highwest::now_ms() + 12 * 3_600_000;
    assert_eq!(t.pass(night).await, 0);
    assert_eq!(t.outbox().await, ["queued - -"; 3]);
    // Ada's workflow is turned off (her run already finished); Bo's run is stopped by hand;
    // Cy is archived.
    t.db.call(move |c| engine::switch(c, wf, false, ADMIN, night))
        .await
        .unwrap();
    t.sql(&format!(
        "UPDATE runs SET state = 'stopped', end_reason = 'stopped', ended_at = {night}, due_at = NULL, waiting_for = NULL
         WHERE contact_id = {bo} AND workflow_id = {slow}"
    ))
    .await;
    t.db.call(move |c| db::archive_contact(c, cy, ADMIN, night))
        .await
        .unwrap();
    let due = t.sql_i64("SELECT max(due_at) FROM messages").await;
    assert_eq!(t.pass(due).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(t.outbox().await, ["discarded - -"; 3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_has_no_filled_button_on_its_rows() {
    let (t, _fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(mailer("go", "Hi", "Hello")).await;
    for (i, email) in ["ada@example.com", "bo@example.com"].iter().enumerate() {
        let id = t.named(email, "Ada", now + i as i64).await;
        t.tag_at(id, "go", "agent:a1:member@example.com", now).await;
    }
    t.drain(now).await;
    let (_, _, page) = t.get("/today", Some(&t.person("member"))).await;
    assert_eq!(page.matches("/send\"").count(), 2, "{page}");
    // The whole address shows on a phone: the line wraps instead of ending in "…".
    assert_eq!(
        page.matches("class=\"row-sub row-to\"").count(),
        2,
        "{page}"
    );
    // Past the invitations a phone may show above them.
    let (_, rows) = page.split_once("data-later=\"hw-invite\"").unwrap();
    assert!(rows.matches("btn-primary").count() <= 1, "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_after_a_wait_that_highwest_slept_through_is_late() {
    let (t, fake) = mail_setup().await;
    let now = highwest::now_ms() + 1_000;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "go" }], "start": "w", "nodes": {
        "w": { "type": "wait", "for": { "days": 1 }, "next": "t" },
        "t": { "type": "add_tag", "tag": "waited", "next": "a" },
        "a": { "type": "send_email", "subject": "Checking in", "body": "Hi", "next": null } } }),
    )
    .await;
    // The wait ended three days ago; HighWest was asleep and wakes now.
    let start = now - 4 * DAY_MS;
    let ada = t.named("ada@example.com", "Ada", start).await;
    t.tag_at(ada, "go", ADMIN, start).await;
    t.drain(start).await;
    t.drain(now).await;
    assert_eq!(t.tags(ada).await, ["go", "waited"]);
    assert_eq!(t.pass(now).await, 0);
    assert!(fake.sends().is_empty());
    assert_eq!(t.outbox().await, ["waiting late -"]);
}

#[path = "app/a4.rs"]
mod a4;
#[path = "app/a5.rs"]
mod a5;
#[path = "app/alerts.rs"]
mod alerts;
#[path = "app/api.rs"]
mod api;
#[path = "app/booking.rs"]
mod booking;
#[path = "app/booking_mail.rs"]
mod booking_mail;
#[path = "app/conversations.rs"]
mod conversations;
// The stand-in network the webhook tests use exists only in debug builds.
#[cfg(debug_assertions)]
#[path = "app/web_requests.rs"]
mod web_requests;
#[cfg(debug_assertions)]
#[path = "app/webhook_trigger.rs"]
mod webhook_trigger;
#[cfg(debug_assertions)]
#[path = "app/webhooks.rs"]
mod webhooks;

#[path = "app/import_export.rs"]
mod import_export;

#[path = "app/leftovers.rs"]
mod leftovers;

#[path = "app/sending.rs"]
mod sending;
#[path = "app/texts.rs"]
mod texts;

#[path = "app/tools.rs"]
mod tools;

#[path = "app/mcp.rs"]
mod mcp;

#[path = "app/oauth.rs"]
mod oauth;

#[path = "app/calendar.rs"]
mod calendar;

#[path = "app/canvas.rs"]
mod canvas;
#[path = "app/daily.rs"]
mod daily;
#[path = "app/joins.rs"]
mod joins;
#[path = "app/past_run.rs"]
mod past_run;
#[path = "app/trial.rs"]
mod trial;

#[path = "app/contacts.rs"]
mod contacts;
#[path = "app/first_run.rs"]
mod first_run;
#[path = "app/google.rs"]
mod google;
#[path = "app/once.rs"]
mod once;
#[path = "app/opportunities.rs"]
mod opportunities;

#[path = "app/reply.rs"]
mod reply;

#[path = "app/cx.rs"]
mod cx;

#[path = "app/data_in.rs"]
mod data_in;
#[path = "app/data_safety.rs"]
mod data_safety;
#[path = "app/import_keeps.rs"]
mod import_keeps;

#[path = "app/dead_ends.rs"]
mod dead_ends;

#[path = "app/stumbles.rs"]
mod stumbles;

#[path = "app/owner_rules.rs"]
mod owner_rules;
#[path = "app/sign_in.rs"]
mod sign_in;

#[cfg(debug_assertions)]
#[path = "app/photos.rs"]
mod photos;
#[path = "app/public.rs"]
mod public;
#[cfg(debug_assertions)]
#[path = "app/push.rs"]
mod push;
#[path = "app/removals.rs"]
mod removals;

#[path = "app/polish.rs"]
mod polish;

#[path = "app/report.rs"]
mod report;

#[path = "app/setup_check.rs"]
mod setup_check;

#[path = "app/settings_walk.rs"]
mod settings_walk;

#[path = "app/walk3a.rs"]
mod walk3a;
#[path = "app/walk3b.rs"]
mod walk3b;
#[path = "app/walk4a.rs"]
mod walk4a;

#[path = "app/qa_fixes.rs"]
mod qa_fixes;

#[path = "app/self_send.rs"]
mod self_send;

#[path = "app/fields.rs"]
mod fields;

#[path = "app/visits.rs"]
mod visits;

#[path = "app/moving_in.rs"]
mod moving_in;

#[path = "app/designed.rs"]
mod designed;

#[path = "app/rebuild.rs"]
mod rebuild;

#[path = "app/stages.rs"]
mod stages;

#[path = "app/pipelines.rs"]
mod pipelines;

#[path = "app/runs.rs"]
mod runs;

#[path = "app/controls.rs"]
mod controls;
#[path = "app/move_in.rs"]
mod move_in;

#[path = "app/move_workflows.rs"]
mod move_workflows;

#[path = "app/moving_over.rs"]
mod moving_over;

#[path = "app/groups.rs"]
mod groups;

#[path = "app/setup_copy.rs"]
mod setup_copy;

#[cfg(debug_assertions)]
#[path = "app/clients.rs"]
mod clients;
