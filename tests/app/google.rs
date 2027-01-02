//! K4: Google Calendar free and busy times, against a made-up Google
//! and a made-up platform relay on this machine. No real account and no real call.

use super::calendar::{booking_form, day, kind, team};
use super::public::{from, with};
use super::*;
use axum::http::{HeaderMap, Method};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use highwest::calendar::{self, TypeFields};
use highwest::email::{SealKey, Secret};
use highwest::google::{self, Endpoints, Google, Via};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use std::collections::HashMap;
use std::time::Instant;

const SAM: &str = "sam@example.com";
const KIM: &str = "kim@example.com";
const LEE: &str = "lee@example.com";
const MEMBER: &str = "member@example.com";
const URLENCODED: &str = "application/x-www-form-urlencoded";
const TAKEN: &str = "That time was just taken. Please pick another.";
const UNAVAILABLE: &str = "Please try again in a few minutes.";
const RECONNECT: &str = "Google Calendar needs reconnecting. New bookings aren";
const FINISH: &str = "/calendar/google/return";
const OLD_LINK: &str = "Start again from Hours.";
const HOURS: &str = "/calendar/hours";
const BOOKINGS: &str = "SELECT count(*) FROM bookings WHERE cancelled_at IS NULL";
const LINKS: &str = "SELECT count(*) FROM google_connections";
const MIN: i64 = 60_000;
const PLATFORM_KEY: [u8; 32] = [7; 32];

// ---- A made-up Google -------------------------------------------------------------------------

#[derive(Clone)]
enum FreeBusy {
    Answers,
    Says(u16, &'static str),
    /// Answers properly, after this long.
    After(u64),
}

struct Call {
    path: String,
    headers: HeaderMap,
    body: String,
}

struct State {
    calls: Vec<Call>,
    /// Busy times by whose refresh token the access token came from.
    busy: HashMap<String, Vec<(i64, i64)>>,
    free_busy: FreeBusy,
    refresh: Option<(u16, &'static str)>,
    refresh_wait: u64,
    exchange: (u16, Value),
    client: u16,
}

#[derive(Clone)]
pub(super) struct Fake {
    url: String,
    state: Arc<Mutex<State>>,
}

fn id_token(email: &str) -> String {
    let claims = URL_SAFE_NO_PAD.encode(json!({ "email": email }).to_string());
    format!("head.{claims}.signature")
}

/// What Google answers a finished connection with, granting `scope`.
fn grant(scope: &str) -> Value {
    json!({
        "access_token": "access-secret-member",
        "expires_in": 3600,
        "refresh_token": "refresh-secret-member",
        "scope": scope,
        "id_token": id_token("member@gmail.test"),
    })
}

const GRANTED: &str = "openid https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/calendar.freebusy";

impl Fake {
    pub(super) async fn start() -> Fake {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Fake {
            url: format!("http://{}", l.local_addr().unwrap()),
            state: Arc::new(Mutex::new(State {
                calls: Vec::new(),
                busy: HashMap::new(),
                free_busy: FreeBusy::Answers,
                refresh: None,
                refresh_wait: 0,
                exchange: (200, grant(GRANTED)),
                client: 200,
            })),
        };
        let f = fake.clone();
        let router = Router::new().fallback(move |req: Request<Body>| {
            let f = f.clone();
            async move { f.answer(req).await }
        });
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        fake
    }

    async fn answer(
        &self,
        req: Request<Body>,
    ) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
        let path = req.uri().path().to_owned();
        let headers = req.headers().clone();
        let body = to_bytes(req.into_body(), 1 << 20).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let form: HashMap<String, String> = form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let (status, said, wait) = {
            let mut s = self.state.lock().unwrap();
            s.calls.push(Call {
                path: path.clone(),
                headers: headers.clone(),
                body: body.clone(),
            });
            match path.as_str() {
                "/token" | "/_tent/platform/google/token" => {
                    if form["grant_type"] == "authorization_code" {
                        (s.exchange.0, s.exchange.1.to_string(), 0)
                    } else if let Some((status, said)) = s.refresh {
                        (status, said.to_owned(), 0)
                    } else {
                        let who = form["refresh_token"].replace("refresh-secret-", "");
                        let answer = json!({ "access_token": format!("access-secret-{who}"), "expires_in": 3600 });
                        (200, answer.to_string(), s.refresh_wait)
                    }
                }
                "/_tent/platform/google" => {
                    let answer = json!({ "clientId": "platform-client", "redirectUri": "https://platform.test/google/return" });
                    (s.client, answer.to_string(), 0)
                }
                "/revoke" => (200, "{}".into(), 0),
                "/freeBusy" => {
                    let who = headers["authorization"]
                        .to_str()
                        .unwrap()
                        .replace("Bearer access-secret-", "");
                    let asked: Value = serde_json::from_str(&body).unwrap();
                    let at = |v: &Value| ms(v.as_str().unwrap());
                    let (min, max) = (at(&asked["timeMin"]), at(&asked["timeMax"]));
                    let busy: Vec<Value> = s
                        .busy
                        .get(&who)
                        .into_iter()
                        .flatten()
                        .filter(|&&(from, to)| from < max && min < to)
                        .map(|&(from, to)| json!({ "start": utc_time(from.max(min)), "end": utc_time(to.min(max)) }))
                        .collect();
                    let answer =
                        json!({ "calendars": { "primary": { "busy": busy } } }).to_string();
                    match s.free_busy {
                        FreeBusy::Answers => (200, answer, 0),
                        FreeBusy::Says(status, said) => (status, said.to_owned(), 0),
                        FreeBusy::After(wait) => (200, answer, wait),
                    }
                }
                _ => (404, String::new(), 0),
            }
        };
        tokio::time::sleep(Duration::from_millis(wait)).await;
        // Only a redirect's status makes anything of the address.
        let to = [(header::LOCATION, "/followed")];
        (StatusCode::from_u16(status).unwrap(), to, said)
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    fn free_busy(&self, how: FreeBusy) {
        self.set(|s| s.free_busy = how);
    }

    pub(super) fn busy(&self, who: &str, from: i64, to: i64) {
        self.set(|s| s.busy.entry(who.to_owned()).or_default().push((from, to)));
    }

    pub(super) fn down(&self) {
        self.free_busy(FreeBusy::Says(500, ""));
    }

    /// The bodies of the calls to one path.
    pub(super) fn sent(&self, path: &str) -> Vec<String> {
        let s = self.state.lock().unwrap();
        let calls = s.calls.iter().filter(|c| c.path == path);
        calls.map(|c| c.body.clone()).collect()
    }

    fn asked(&self) -> usize {
        self.sent("/freeBusy").len()
    }

    fn ends(&self) -> Endpoints {
        Endpoints {
            auth: format!("{}/auth", self.url),
            token: format!("{}/token", self.url),
            revoke: format!("{}/revoke", self.url),
            free_busy: format!("{}/freeBusy", self.url),
        }
    }

    /// The operator's own client, at this made-up Google.
    pub(super) fn own(&self) -> Google {
        let via = Via::Own {
            id: "client-1".into(),
            secret: Secret("client-secret-1".into()),
        };
        Google::new(via, self.ends())
    }

    fn platform(&self) -> Google {
        let via = Via::Platform {
            url: self.url.clone(),
            key: PLATFORM_KEY,
        };
        Google::new(via, self.ends())
    }
}

fn ms(time: &str) -> i64 {
    time.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn utc_time(at: i64) -> String {
    jiff::Timestamp::from_millisecond(at).unwrap().to_string()
}

/// The app on `t`'s database, with Google set up as given.
pub(super) fn install(t: &mut T, google: Google, log: bool, agent: highwest::cx::Agent) {
    let s = &t.state;
    t.state = Arc::new(AppState {
        db: t.db.clone(),
        statements: Statements::new(ISS.into(), AUD.into(), t.keys.url.clone()),
        origin: ISS.into(),
        log,
        restore_marker: s.restore_marker.clone(),
        wake: Arc::default(),
        seal: SealKey::from_secret(TEST_SECRET),
        endpoints: s.endpoints.clone(),
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: highwest::move_data::Moving::at("http://127.0.0.1:9"),
        pending_texts: Default::default(),
        hooks: offline_hooks(),
        cx: agent,
        tests: Default::default(),
        stopped_at: Default::default(),
        voice: Default::default(),
        home_url: None,
        public_api: true,
        key_hashes: s.key_hashes.clone(),
        proxies: Default::default(),
        known: Default::default(),
        google,
    });
    t.app = app(t.state.clone());
}

/// `who` (the name before `-secret`) connected, without the trip to Google.
pub(super) async fn connect(t: &T, email: &'static str, who: &str) {
    let key = SealKey::from_secret(TEST_SECRET).unwrap();
    let sealed = google::seal(&key, email, &format!("refresh-secret-{who}"));
    let account = format!("{who}@gmail.test");
    t.run(move |c| google::connect(c, email, &account, &sealed, "person:test", 1).unwrap())
        .await;
}

pub(super) async fn rig() -> (T, Fake) {
    let mut t = setup().await;
    let fake = Fake::start().await;
    install(&mut t, fake.own(), false, offline_cx());
    (t, fake)
}

fn at(date: Date, h: u16, m: u16) -> i64 {
    calendar::clock(date, h * 60 + m, &TimeZone::get("Etc/UTC").unwrap()).unwrap()
}

fn next() -> usize {
    static N: AtomicUsize = AtomicUsize::new(1);
    N.fetch_add(1, Ordering::SeqCst)
}

struct Shop {
    kind: i64,
    key: String,
}

/// A booking type these people are on and take.
async fn shop(t: &T, people: &'static [&'static str], gap: i64) -> Shop {
    t.run(move |c| {
        // The signed-in member, who may take bookings too.
        c.execute(
            "INSERT OR IGNORE INTO staff (email, name, last_seen_at) VALUES (?1, 'Mem', 1)",
            [MEMBER],
        )
        .unwrap();
        team(c, people);
        let fields = TypeFields {
            notice_minutes: 0,
            days_ahead: 60,
            gap_minutes: gap,
            ..kind(people)
        };
        let id = calendar::save_type(c, None, &fields, "person:admin@example.com", 1)
            .unwrap()
            .unwrap();
        Shop {
            kind: id,
            key: calendar::booking_type(c, id).unwrap().unwrap().key,
        }
    })
    .await
}

/// A visitor of their own each time.
async fn visitor(t: &T, method: Method, path: &str, body: &str) -> (StatusCode, String) {
    let n = next();
    let peer = format!("10.9.{}.{}", n / 250, n % 250 + 1);
    let mut req = from(&peer, method.clone(), path, URLENCODED, body.as_bytes());
    if method == Method::POST {
        req = with(with(req, "origin", ISS), "sec-fetch-site", "same-origin");
    }
    let (status, _, body) = t.send(req).await;
    (status, body)
}

/// The week of public times from `date`.
async fn week(t: &T, s: &Shop, date: Date) -> (StatusCode, String) {
    let path = format!("/b/{}?tz=UTC&from={date}", s.key);
    visitor(t, Method::GET, &path, "").await
}

fn offers(page: &str, start: i64) -> bool {
    page.contains(&format!("at={start}\""))
}

/// The public form, sent.
async fn book(t: &T, s: &Shop, start: i64) -> (StatusCode, String) {
    let n = next();
    let form = format!(
        "key=visitor-google-{n:08}&at={start}&tz=UTC&name=Ada+Lane&email=v{n}%40example.com&phone=%2B4421{n:08}"
    );
    visitor(t, Method::POST, &format!("/b/{}", s.key), &form).await
}

async fn staff_books(
    t: &T,
    s: &Shop,
    person: &str,
    date: Date,
    time: &str,
) -> (StatusCode, String) {
    let form = booking_form(s.kind, person, date, time, "Ada Lane");
    t.page_post("/calendar/new", "member", &form).await
}

/// A page request as a signed-in person's browser makes it, with its cookie.
async fn browser(
    t: &T,
    role: &str,
    method: Method,
    path: &str,
    cookie: &str,
    form: &str,
) -> (StatusCode, HeaderMap, String) {
    let mut r = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("x-tent-identity", t.person(role))
        .header(header::CONTENT_TYPE, URLENCODED);
    if method == Method::POST {
        r = r
            .header(header::ORIGIN, ISS)
            .header("sec-fetch-site", "same-origin");
    }
    if !cookie.is_empty() {
        r = r.header(header::COOKIE, cookie);
    }
    t.send(r.body(Body::from(form.to_owned())).unwrap()).await
}

/// A connection someone started: where they were sent, and what their browser holds.
struct Started {
    query: HashMap<String, String>,
    to: String,
    cookie: String,
    set_cookie: String,
}

async fn start(t: &T, role: &str) -> Started {
    let (status, h, body) =
        browser(t, role, Method::POST, "/calendar/google/connect", "", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let to = h[header::LOCATION].to_str().unwrap().to_owned();
    let set_cookie = h[header::SET_COOKIE].to_str().unwrap().to_owned();
    let query = form_urlencoded::parse(to.split_once('?').unwrap().1.as_bytes())
        .into_owned()
        .collect();
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    Started {
        query,
        to,
        cookie,
        set_cookie,
    }
}

impl Started {
    fn state(&self) -> &str {
        &self.query["state"]
    }

    fn back(&self) -> String {
        format!(
            "{FINISH}?state={}&code=code-secret-1&scope=x",
            fe(self.state())
        )
    }

    fn form(&self) -> String {
        format!("state={}&code=code-secret-1", fe(self.state()))
    }

    async fn finish(&self, t: &T, role: &str) -> (StatusCode, HeaderMap, String) {
        browser(t, role, Method::POST, FINISH, &self.cookie, &self.form()).await
    }
}

async fn state_of(t: &T, email: &str) -> String {
    t.sql_text(&format!(
        "SELECT coalesce((SELECT state FROM google_connections WHERE person_email = '{email}'), '')"
    ))
    .await
}

// ---- Connecting -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_connects_their_own_calendar_asking_only_when_it_is_busy() {
    let (t, fake) = rig().await;
    let (status, h, page) = t.get(HOURS, Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Connect Google Calendar"), "{page}");
    // The form goes on to Google, and the page's policy lets it go nowhere else.
    let policy = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(
        policy.contains(&format!("form-action 'self' {};", fake.url)),
        "{policy}"
    );

    let s = start(&t, "member").await;
    assert!(s.to.starts_with(&format!("{}/auth?", fake.url)), "{}", s.to);
    let q = &s.query;
    assert_eq!(
        q["scope"],
        "openid email https://www.googleapis.com/auth/calendar.freebusy"
    );
    assert_eq!(q["client_id"], "client-1");
    assert_eq!(q["redirect_uri"], format!("{ISS}{FINISH}"));
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["access_type"], "offline");
    assert_eq!(q["prompt"], "consent");
    assert_eq!(q["code_challenge_method"], "S256");
    let random = s.state().strip_prefix(&format!("{AUD}.")).unwrap();
    assert!((22..=128).contains(&random.len()), "{random}");
    assert!(
        s.set_cookie.contains("HttpOnly") && s.set_cookie.contains("SameSite=Lax"),
        "{}",
        s.set_cookie
    );

    // Coming back changes nothing: it shows the button that does.
    let (status, h, page) = browser(&t, "member", Method::GET, &s.back(), &s.cookie, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Finish connecting"), "{page}");
    assert_eq!(h[header::REFERRER_POLICY], "strict-origin");
    assert_eq!(t.sql_i64(LINKS).await, 0);
    assert_eq!(fake.sent("/token").len(), 0);

    let (status, h, page) = s.finish(&t, "member").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(h[header::LOCATION], HOURS);
    assert_eq!(state_of(&t, MEMBER).await, "connected");
    assert_eq!(t.sql_i64(LINKS).await, 1);
    let sent: HashMap<String, String> = form_urlencoded::parse(fake.sent("/token")[0].as_bytes())
        .into_owned()
        .collect();
    assert_eq!(sent["grant_type"], "authorization_code");
    assert_eq!(sent["code"], "code-secret-1");
    assert_eq!(
        google::challenge(&sent["code_verifier"]),
        q["code_challenge"]
    );
    assert_eq!(sent["redirect_uri"], format!("{ISS}{FINISH}"));
    assert_eq!(sent["client_secret"], "client-secret-1");

    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(page.contains("Connected as member@gmail.test"), "{page}");
    assert!(page.contains("Disconnect"), "{page}");
    assert!(!page.contains("Connect Google Calendar"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_connects_or_disconnects_someone_elses_calendar() {
    let (t, fake) = rig().await;
    t.run(|c| team(c, &[SAM])).await;
    connect(&t, SAM, "sam").await;
    // An admin sees how it stands, with nothing to press.
    let theirs = format!("{HOURS}?who={}", fe(SAM));
    let (_, page) = t.page_of(&theirs, "admin").await;
    assert!(page.contains("Connected as sam@gmail.test"), "{page}");
    assert!(
        !page.contains("/calendar/google/"),
        "a button for someone else: {page}"
    );
    // Naming someone in the post changes nothing: both are always the person asking.
    let form = format!("who={}", fe(SAM));
    let (status, _) = t
        .page_post("/calendar/google/disconnect", "admin", &form)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(state_of(&t, SAM).await, "connected");
    assert!(fake.sent("/revoke").is_empty());
    let (status, _, _) = browser(
        &t,
        "admin",
        Method::POST,
        "/calendar/google/connect",
        "",
        &form,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_text("SELECT group_concat(person_email) FROM google_states")
            .await,
        "admin@example.com"
    );
    // A viewer connects nothing, signed out is signed out, and another site is refused.
    assert_eq!(
        t.page_post("/calendar/google/connect", "viewer", "")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for path in ["/calendar/google/connect", "/calendar/google/disconnect"] {
        let signed_out = Request::post(path)
            .header(header::ORIGIN, ISS)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            t.send(signed_out).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        let tok = t.person("member");
        let (status, _, _) = t
            .post_form(
                path,
                &tok,
                Some("https://evil.example"),
                Some("cross-site"),
                "",
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_state_works_once_for_its_person_and_browser_within_ten_minutes() {
    let (t, fake) = rig().await;
    let s = start(&t, "member").await;
    let admins = start(&t, "admin").await;
    let refused = |what: &'static str, answer: (StatusCode, HeaderMap, String)| {
        assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{what}: {}", answer.2);
        assert!(answer.2.contains(OLD_LINK), "{what}: {}", answer.2);
        assert!(!answer.2.contains("Finish connecting"), "{what}");
    };
    let unknown = format!(
        "state={}&code=x",
        fe(&format!("{AUD}.never-started-here-00000"))
    );
    for (what, role, cookie, form) in [
        ("no state", "member", s.cookie.as_str(), "code=x".to_owned()),
        ("unknown", "member", &s.cookie, unknown),
        ("another person", "admin", &s.cookie, s.form()),
        (
            "another person's own browser",
            "admin",
            &admins.cookie,
            s.form(),
        ),
        ("no cookie", "member", "", s.form()),
        ("another browser", "member", &admins.cookie, s.form()),
    ] {
        refused(
            what,
            browser(&t, role, Method::POST, FINISH, cookie, &form).await,
        );
        let query = format!("{FINISH}?{form}");
        refused(
            what,
            browser(&t, role, Method::GET, &query, cookie, "").await,
        );
    }
    // Signed out, or posted from another site, it goes nowhere.
    let signed_out = Request::post(FINISH)
        .header(header::ORIGIN, ISS)
        .header(header::COOKIE, &s.cookie)
        .header(header::CONTENT_TYPE, URLENCODED)
        .body(Body::from(s.form()))
        .unwrap();
    assert_eq!(t.send(signed_out).await.0, StatusCode::UNAUTHORIZED);
    let tok = t.person("member");
    let (status, _, _) = t
        .post_form(
            FINISH,
            &tok,
            Some("https://evil.example"),
            Some("cross-site"),
            &s.form(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(t.sql_i64(LINKS).await, 0);
    assert!(fake.sent("/token").is_empty(), "Google was asked");
    // None of that used it up. Past ten minutes it is gone.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM google_states WHERE expires_at > unixepoch() * 1000 + 590000 AND expires_at < unixepoch() * 1000 + 601000").await,
        2
    );
    t.sql("UPDATE google_states SET expires_at = unixepoch() * 1000 - 1 WHERE person_email = 'admin@example.com'")
        .await;
    refused("expired", admins.finish(&t, "admin").await);
    assert_eq!(t.sql_i64(LINKS).await, 0);
    // A good one works once.
    assert_eq!(s.finish(&t, "member").await.0, StatusCode::SEE_OTHER);
    refused("used again", s.finish(&t, "member").await);
    assert_eq!(fake.sent("/token").len(), 1);
    // Wherever the address claims to lead, finishing goes to the hours page.
    let again = start(&t, "member").await;
    let form = format!(
        "{}&next=https%3A%2F%2Fevil.example&redirect_uri=https%3A%2F%2Fevil.example",
        again.form()
    );
    let (status, h, _) = browser(&t, "member", Method::POST, FINISH, &again.cookie, &form).await;
    assert_eq!(
        (status, h[header::LOCATION].to_str().unwrap()),
        (StatusCode::SEE_OTHER, HOURS)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anything_but_exactly_the_free_busy_grant_is_refused_and_nothing_is_kept() {
    let (t, fake) = rig().await;
    let all = |change: &dyn Fn(&mut Value)| {
        let mut v = grant(GRANTED);
        change(&mut v);
        v
    };
    let cases: [((u16, Value), &str); 6] = [
        (
            (
                200,
                grant("openid https://www.googleapis.com/auth/userinfo.email"),
            ),
            "Tick the box",
        ),
        (
            (
                200,
                grant(&format!(
                    "{GRANTED} https://www.googleapis.com/auth/calendar"
                )),
            ),
            "more access",
        ),
        (
            (
                200,
                grant(&format!(
                    "{GRANTED} https://www.googleapis.com/auth/calendar.events.readonly"
                )),
            ),
            "more access",
        ),
        (
            (200, all(&|v| v["refresh_token"] = Value::Null)),
            "didn&#39;t finish",
        ),
        (
            (200, all(&|v| v["id_token"] = "nonsense".into())),
            "didn&#39;t finish",
        ),
        ((500, json!({})), "didn&#39;t finish"),
    ];
    for (answer, words) in cases {
        fake.set(|s| s.exchange = answer.clone());
        let s = start(&t, "member").await;
        let (status, _, page) = s.finish(&t, "member").await;
        let page = page.replace("didn't", "didn&#39;t");
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{page}"
        );
        assert!(page.contains(words), "{words}: {page}");
        assert_eq!(t.sql_i64(LINKS).await, 0, "{words}");
        // A grant that isn't kept is let go at Google too.
        if words != "didn&#39;t finish" {
            assert_eq!(
                fake.sent("/revoke").last().map(String::as_str),
                Some("token=refresh-secret-member"),
                "{words}"
            );
        }
    }
    // Saying no at Google.
    let s = start(&t, "member").await;
    let back = format!("{FINISH}?state={}&error=access_denied", fe(s.state()));
    let (_, _, page) = browser(&t, "member", Method::GET, &back, &s.cookie, "").await;
    assert!(page.contains("wasn"), "{page}");
    assert!(!page.contains("Finish connecting"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnecting_removes_the_token_revokes_it_and_stops_asking() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[MEMBER], 0).await;
    connect(&t, MEMBER, "member").await;
    let date = day(3);
    let ten = at(date, 10, 0);
    fake.busy("member", ten, ten + 60 * MIN);
    assert!(!offers(&week(&t, &shop, date).await.1, ten));
    let (status, to) = t
        .page_post("/calendar/google/disconnect", "member", "")
        .await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, HOURS));
    assert_eq!(t.sql_i64(LINKS).await, 0);
    assert_eq!(fake.sent("/revoke"), ["token=refresh-secret-member"]);
    let before = fake.asked();
    assert!(offers(&week(&t, &shop, date).await.1, ten));
    assert_eq!(book(&t, &shop, ten).await.0, StatusCode::SEE_OTHER);
    assert_eq!(fake.asked(), before);
}

// ---- Free times -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_google_busy_time_is_offered_and_booked_nowhere() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    let date = day(3);
    let ten = at(date, 10, 0);
    fake.busy("sam", ten, ten + 60 * MIN);
    let (status, page) = week(&t, &shop, date).await;
    assert_eq!(status, StatusCode::OK);
    for (start, free) in [
        (at(date, 9, 30), true),
        (ten, false),
        (at(date, 10, 30), false),
        (at(date, 11, 0), true),
    ] {
        assert_eq!(offers(&page, start), free, "{start}");
    }
    let (_, picked) = visitor(
        &t,
        Method::GET,
        &format!("/b/{}?tz=UTC&at={ten}", shop.key),
        "",
    )
    .await;
    assert!(picked.contains(TAKEN), "{picked}");
    let (status, page) = book(&t, &shop, ten).await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert!(page.contains(TAKEN), "{page}");
    // Staff never book over it either, by name or as whoever is free.
    let (status, page) = staff_books(&t, &shop, SAM, date, "10:00").await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert!(page.contains("Sam Poe is busy then."), "{page}");
    let (_, page) = staff_books(&t, &shop, "", date, "10:30").await;
    assert!(
        page.contains("Everyone on this booking type is already booked, blocked or busy then."),
        "{page}"
    );
    // The key API and an agent's tools.
    let (key, _) = t.key("Changer", true, false).await;
    let ask = json!({ "typeId": shop.kind, "from": date.to_string() });
    let (status, out) = t.v1(&key, "list_free_times", ask).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let times = out["times"].to_string();
    assert!(times.contains(&format!("{date}T09:30")), "{times}");
    assert!(!times.contains(&format!("{date}T10:00")), "{times}");
    t.sql("INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at) VALUES ('Bo', '', '', 'manual', 1, 1)")
        .await;
    let add = |start: String| json!({ "typeId": shop.kind, "contactId": 1, "start": start });
    let (status, out) = t.v1(&key, "add_booking", add(utc_time(ten))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    assert!(
        out["message"].as_str().unwrap().contains("isn't free"),
        "{out}"
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    let (status, out) = t
        .v1(&key, "add_booking", add(utc_time(at(date, 14, 0))))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let id = out["booking"]["id"].as_i64().unwrap();
    // Moving into it is refused everywhere too.
    let moved = json!({ "bookingId": id, "revision": 1, "start": utc_time(ten) });
    assert_eq!(
        t.v1(&key, "move_booking", moved).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let form = format!("revision=1&person=&date={date}&time=10%3A00");
    let (status, page) = t
        .page_post(
            &format!("/calendar/bookings/{id}/reschedule"),
            "member",
            &form,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert_eq!(
        t.sql_i64("SELECT start_at FROM bookings").await,
        at(date, 14, 0)
    );
    // Google is asked about busy times and nothing else.
    for body in fake.sent("/freeBusy") {
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["items"], json!([{ "id": "primary" }]), "{body}");
        assert_eq!(v.as_object().unwrap().len(), 3, "{body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_only_inside_the_gap_blocks_too() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 30).await;
    connect(&t, SAM, "sam").await;
    let date = day(3);
    // 10:35 to 10:45: after a 10:00 booking ends, within its 30 free minutes.
    fake.busy("sam", at(date, 10, 35), at(date, 10, 45));
    let page = week(&t, &shop, date).await.1;
    assert!(offers(&page, at(date, 9, 30)), "{page}");
    assert!(!offers(&page, at(date, 10, 0)));
    assert!(!offers(&page, at(date, 11, 0)));
    assert!(offers(&page, at(date, 11, 30)));
    assert_eq!(
        book(&t, &shop, at(date, 10, 0)).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_that_appears_between_looking_and_confirming_is_seen() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    let date = day(3);
    let ten = at(date, 10, 0);
    let path = format!("/b/{}?tz=UTC&at={ten}", shop.key);
    let (_, page) = visitor(&t, Method::GET, &path, "").await;
    assert!(page.contains("Your details"), "{page}");
    fake.busy("sam", ten, ten + 30 * MIN);
    // The page may use what it heard a moment ago; confirming never does.
    let heard = fake.asked();
    assert!(offers(&week(&t, &shop, date).await.1, ten));
    assert_eq!(fake.asked(), heard, "a view asked again within a minute");
    let (status, page) = book(&t, &shop, ten).await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert!(page.contains(TAKEN), "{page}");
    assert!(fake.asked() > heard);
    // Nor do staff or a key, whose own look a moment ago saw it free.
    t.sql("INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at) VALUES ('Bo', '', '', 'manual', 1, 1)")
        .await;
    let (key, _) = t.key("Changer", true, false).await;
    let later = at(date, 14, 0);
    let ask = json!({ "typeId": shop.kind, "from": date.to_string() });
    assert_eq!(t.v1(&key, "list_free_times", ask).await.0, StatusCode::OK);
    assert!(offers(&week(&t, &shop, date).await.1, later));
    fake.busy("sam", later, later + 30 * MIN);
    let (status, page) = staff_books(&t, &shop, SAM, date, "14:00").await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    // A time the staff's own question did not cover, so only a new one can tell the key.
    let last = at(date, 16, 0);
    fake.busy("sam", last, last + 30 * MIN);
    let add = json!({ "typeId": shop.kind, "contactId": 1, "start": utc_time(last) });
    assert_eq!(
        t.v1(&key, "add_booking", add).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn views_at_once_share_one_call_to_google() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    fake.free_busy(FreeBusy::After(300));
    let date = day(3);
    let (a, b, c, d) = tokio::join!(
        week(&t, &shop, date),
        week(&t, &shop, date),
        week(&t, &shop, date),
        week(&t, &shop, day(10)),
    );
    for (status, page) in [a, b, c, d] {
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("at="), "{page}");
    }
    assert_eq!(fake.asked(), 1);
    assert_eq!(fake.sent("/token").len(), 1);
}

/// Every way that Google gives no readable answer.
const UNREADABLE: &[(&str, u16, &str)] = &[
    ("500", 500, "{}"),
    ("429", 429, "{}"),
    (
        "403 rate limit",
        403,
        r#"{"error":{"errors":[{"reason":"rateLimitExceeded"}]}}"#,
    ),
    (
        "per-calendar errors",
        200,
        r#"{"calendars":{"primary":{"errors":[{"reason":"notFound"}],"busy":[]}}}"#,
    ),
    ("no calendar", 200, r#"{"calendars":{}}"#),
    ("empty body", 200, ""),
    (
        "garbled body",
        200,
        "{\"calendars\":{\"primary\":{\"busy\":[{\"start\":",
    ),
    (
        "busy is not a list",
        200,
        r#"{"calendars":{"primary":{"busy":null}}}"#,
    ),
    (
        "a time that is not one",
        200,
        r#"{"calendars":{"primary":{"busy":[{"start":"soon","end":"later"}]}}}"#,
    ),
    ("401 even with a new token", 401, "{}"),
];

/// Nobody is booked: not by a visitor, staff, or a key.
async fn nobody_is_booked(t: &T, shop: &Shop, key: &str, what: &str) {
    let date = day(3);
    let ten = at(date, 10, 0);
    let (status, page) = week(t, shop, date).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {page}");
    assert!(page.contains(UNAVAILABLE), "{what}: {page}");
    let (status, page) = book(t, shop, ten).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {page}");
    assert!(page.contains(UNAVAILABLE), "{what}: {page}");
    for person in ["", SAM] {
        let (status, page) = staff_books(t, shop, person, date, "10:00").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {page}");
        assert!(page.contains(UNAVAILABLE), "{what}: {page}");
    }
    let ask = json!({ "typeId": shop.kind, "from": date.to_string() });
    let (status, out) = t.v1(key, "list_free_times", ask).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("try_again")),
        "{what}: {out}"
    );
    let add = json!({ "typeId": shop.kind, "contactId": 1, "start": utc_time(ten) });
    let (status, out) = t.v1(key, "add_booking", add).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("try_again")),
        "{what}: {out}"
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0, "{what}");
}

async fn unreadable_world() -> (T, Fake, Shop, String) {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    t.sql("INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at) VALUES ('Bo', '', '', 'manual', 1, 1)")
        .await;
    let (key, _) = t.key("Changer", true, false).await;
    (t, fake, shop, key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_answer_google_can_give_that_is_unreadable_books_anyone() {
    for &(what, status, body) in UNREADABLE {
        let (t, fake, shop, key) = unreadable_world().await;
        fake.free_busy(FreeBusy::Says(status, body));
        nobody_is_booked(&t, &shop, &key, what).await;
        // Not a broken connection: it works again as soon as Google does.
        assert_eq!(state_of(&t, SAM).await, "connected", "{what}");
        fake.free_busy(FreeBusy::Answers);
        t.state.google.forget(SAM); // the refusal just heard is otherwise good for 15 s
        let (status, page) = book(&t, &shop, at(day(3), 10, 0)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{what}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_google_that_takes_six_seconds_books_nobody_and_holds_nothing_up() {
    let (t, fake, shop, _) = unreadable_world().await;
    fake.free_busy(FreeBusy::After(6_000));
    let began = Instant::now();
    let slow = book(&t, &shop, at(day(3), 10, 0));
    let meanwhile = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(fake.asked(), 1, "Google is being waited for");
        let began = Instant::now();
        assert_eq!(t.sql_i64(BOOKINGS).await, 0);
        let (status, _) = t.page_of("/today", "admin").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "the database was held"
        );
    };
    let ((status, page), ()) = tokio::join!(slow, meanwhile);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert!(page.contains(UNAVAILABLE), "{page}");
    assert!(
        began.elapsed() < Duration::from_millis(5_900),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    // A view answers within its time too, however many weeks it would look through.
    let began = Instant::now();
    let path = format!("/b/{}?tz=UTC&from={}&next=1", shop.key, day(3));
    let (status, _) = visitor(&t, Method::GET, &path, "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        began.elapsed() < Duration::from_millis(5_900),
        "{:?}",
        began.elapsed()
    );
    // Two calls that are each in time still don't make anyone wait past it.
    fake.set(|s| s.refresh_wait = 3_000);
    fake.free_busy(FreeBusy::After(3_000));
    t.state.google.forget(SAM);
    let began = Instant::now();
    let (status, _) = book(&t, &shop, at(day(3), 10, 0)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        began.elapsed() < Duration::from_millis(5_900),
        "{:?}",
        began.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_marks_the_connection_and_tells_its_person_and_the_admins() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    connect(&t, MEMBER, "member").await;
    fake.set(|s| s.refresh = Some((400, r#"{"error":"invalid_grant"}"#)));
    let (status, page) = book(&t, &shop, at(day(3), 10, 0)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert_eq!(state_of(&t, SAM).await, "needs_attention");
    assert_eq!(
        t.sql_text("SELECT detail FROM activity WHERE action = 'marked Google Calendar as needing reconnecting'")
            .await,
        SAM
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    // Nothing more is asked of a connection that needs reconnecting.
    let calls = fake.sent("/token").len();
    assert_eq!(
        week(&t, &shop, day(3)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fake.sent("/token").len(), calls);
    let (_, today) = t.page_of("/today", "admin").await;
    assert!(
        today.contains("Google Calendar needs reconnecting for Sam Poe"),
        "{today}"
    );
    let (_, today) = t.page_of("/today", "member").await;
    assert!(!today.contains("needs reconnecting"), "{today}");
    // The person themselves, who reconnects from their hours.
    t.sql("UPDATE google_connections SET state = 'needs_attention' WHERE person_email = 'member@example.com'")
        .await;
    let (_, today) = t.page_of("/today", "member").await;
    assert!(
        today.contains("Google Calendar needs reconnecting"),
        "{today}"
    );
    assert!(!today.contains("reconnecting for"), "{today}");
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(
        page.contains(RECONNECT) && page.contains("Reconnect") && page.contains("Disconnect"),
        "{page}"
    );
    fake.set(|s| s.refresh = None);
    let s = start(&t, "member").await;
    assert_eq!(s.finish(&t, "member").await.0, StatusCode::SEE_OTHER);
    assert_eq!(state_of(&t, MEMBER).await, "connected");
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(page.contains("Connected as member@gmail.test"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn someone_else_who_is_free_still_takes_the_booking() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM, KIM], 0).await;
    connect(&t, SAM, "sam").await;
    fake.down();
    let date = day(3);
    let ten = at(date, 10, 0);
    let (status, page) = week(&t, &shop, date).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(offers(&page, ten));
    let (status, page) = book(&t, &shop, ten).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.sql_text("SELECT person_email FROM bookings").await, KIM);
    // Kim now has that time, and Sam cannot be checked: nobody who can be is free.
    let (status, page) = book(&t, &shop, ten).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert!(page.contains(UNAVAILABLE), "{page}");
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_type_taking_turns_skips_whoever_google_says_is_busy() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM, KIM, LEE], 0).await;
    t.run(|c| {
        let mut f = calendar::booking_type(c, 1).unwrap().unwrap().fields;
        f.take_turns = true;
        calendar::save_type(c, Some(1), &f, "person:admin@example.com", 1)
            .unwrap()
            .unwrap();
    })
    .await;
    connect(&t, KIM, "kim").await;
    let date = day(3);
    for time in [(9, 0), (9, 30), (10, 0)] {
        let (status, page) = book(&t, &shop, at(date, time.0, time.1)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(person_email) FROM (SELECT person_email FROM bookings ORDER BY id)"
        )
        .await,
        format!("{KIM},{LEE},{SAM}")
    );
    // Kim is next in turn, and busy at 11:00 on her own calendar.
    let eleven = at(date, 11, 0);
    fake.busy("kim", eleven, eleven + 30 * MIN);
    let (_, page) = week(&t, &shop, date).await;
    assert!(offers(&page, eleven), "{page}");
    for _ in 0..2 {
        let (status, page) = book(&t, &shop, eleven).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(person_email) FROM (SELECT person_email FROM bookings WHERE start_at = {eleven} ORDER BY id)"
        ))
        .await,
        format!("{LEE},{SAM}")
    );
    // Lee and Sam have it; Kim is busy: nobody is free, and nothing is doubled.
    let (status, page) = book(&t, &shop, eleven).await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert!(page.contains(TAKEN), "{page}");
    assert_eq!(t.sql_i64(BOOKINGS).await, 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_changes_while_google_is_asked_is_not_trusted() {
    for change in [
        "DELETE FROM google_connections",
        "UPDATE google_connections SET id = id + 100",
        "UPDATE google_connections SET state = 'needs_attention'",
    ] {
        let (t, fake, shop, _) = unreadable_world().await;
        fake.free_busy(FreeBusy::After(800));
        let booking = book(&t, &shop, at(day(3), 10, 0));
        let meanwhile = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            t.sql(change).await;
        };
        let ((status, page), ()) = tokio::join!(booking, meanwhile);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{change}: {page}");
        assert_eq!(t.sql_i64(BOOKINGS).await, 0, "{change}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_could_not_check_google_may_be_sent_again_under_the_same_key() {
    let (t, fake, shop, key) = unreadable_world().await;
    let bearer = format!("Bearer {key}");
    let body = json!({ "typeId": shop.kind, "contactId": 1, "start": utc_time(at(day(3), 10, 0)) })
        .to_string();
    let headers = [
        ("authorization", bearer.as_str()),
        ("content-type", "application/json"),
        ("idempotency-key", "again-and-again"),
    ];
    let send = || t.raw("POST", "/api/v1/add_booking", &headers, body.clone());
    fake.down();
    assert_eq!(send().await.0, StatusCode::SERVICE_UNAVAILABLE);
    fake.free_busy(FreeBusy::Answers);
    t.state.google.forget(SAM); // the refusal just heard is otherwise good for 15 s
    let (status, _, out) = send().await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    // Each is on the record once, however often it ran while Google was asked.
    assert_eq!(t.sql_i64("SELECT count(*) FROM agent_calls").await, 2);
    // Once made, asking Google is no part of hearing it again.
    fake.down();
    assert_eq!(send().await.0, StatusCode::CREATED);
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_is_picked_before_every_answer_is_in() {
    let (t, _fake) = rig().await;
    let shop = shop(&t, &[KIM, SAM], 0).await;
    // Kim's turn comes first, and only Kim has a calendar to wait for.
    connect(&t, KIM, "kim").await;
    let (status, page) = book(&t, &shop, at(day(3), 10, 0)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.sql_text("SELECT person_email FROM bookings").await, KIM);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_moves_only_into_time_google_says_is_free() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    let date = day(3);
    let (ten, eleven) = (at(date, 10, 0), at(date, 11, 0));
    let form = format!(
        "key=visitor-google-move0001&at={ten}&tz=UTC&name=Ada+Lane&email=ada%40example.com&phone=%2B442100000001"
    );
    let path = format!("/b/{}", shop.key);
    let req = from("10.8.0.1", Method::POST, &path, URLENCODED, form.as_bytes());
    let req = with(with(req, "origin", ISS), "sec-fetch-site", "same-origin");
    let (status, h, page) = t.send(req).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let manage = h[header::LOCATION].to_str().unwrap();
    let manage = manage.split('?').next().unwrap().to_owned();
    fake.busy("sam", eleven, eleven + 30 * MIN);
    // The visitor, into a time Google has them busy, and with no answer from Google.
    let to_eleven = format!("do=move&revision=1&at={eleven}&tz=UTC");
    let (status, page) = visitor(&t, Method::POST, &manage, &to_eleven).await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    fake.down();
    let to_noon = format!("do=move&revision=1&at={}&tz=UTC", at(date, 12, 0));
    let (status, page) = visitor(&t, Method::POST, &manage, &to_noon).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert!(page.contains(UNAVAILABLE), "{page}");
    assert_eq!(t.sql_i64("SELECT start_at FROM bookings").await, ten);
    // Staff saving it where it already is ask Google nothing: that time is theirs.
    let asked = fake.asked();
    let id = t.sql_i64("SELECT id FROM bookings").await;
    let same = format!("revision=1&person={}&date={date}&time=10%3A00", fe(SAM));
    let (status, page) = t
        .page_post(
            &format!("/calendar/bookings/{id}/reschedule"),
            "member",
            &same,
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(fake.asked(), asked);
}

// ---- Secrets ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_token_is_on_a_page_in_an_answer_or_stored_in_clear() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[MEMBER], 0).await;
    let s = start(&t, "member").await;
    let mut seen = vec![
        browser(&t, "member", Method::GET, &s.back(), &s.cookie, "")
            .await
            .2,
    ];
    seen.push(s.finish(&t, "member").await.2);
    let date = day(3);
    let ten = at(date, 10, 0);
    fake.busy("member", ten, ten + 30 * MIN);
    seen.push(week(&t, &shop, date).await.1);
    assert_eq!(
        book(&t, &shop, at(date, 11, 0)).await.0,
        StatusCode::SEE_OTHER
    );
    assert!(fake.asked() > 0);
    for page in [HOURS, "/today", "/calendar", "/contacts/1", "/settings"] {
        seen.push(t.page_of(page, "admin").await.1);
        seen.push(t.page_of(page, "member").await.1);
    }
    let (key, _) = t.key("Changer", true, false).await;
    for (tool, input) in [
        (
            "list_free_times",
            json!({ "typeId": shop.kind, "from": date.to_string() }),
        ),
        ("view_contact", json!({ "contactId": 1 })),
        ("list_bookings", json!({})),
    ] {
        let (status, out) = t.v1(&key, tool, input).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        seen.push(out.to_string());
    }
    // Every row of every table, which is all that exports and webhooks are made from.
    let rows = format!("{:?}", t.everything().await);
    assert!(
        rows.contains("member@gmail.test"),
        "the dump misses the connection"
    );
    seen.push(rows);
    let file = [t.path.clone(), t.path.with_extension("db-wal")]
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect::<String>();
    seen.push(file);
    let state = s.state().to_owned();
    let secrets = [
        "refresh-secret",
        "access-secret",
        "client-secret",
        &s.cookie["hw_google=".len()..],
    ];
    for text in &seen {
        for secret in secrets {
            assert!(!text.contains(secret), "{secret}");
        }
    }
    // The state is kept only as its hash.
    assert!(!seen.last().unwrap().contains(&state));
}

/// Only does anything when `nothing_secret_reaches_the_log` starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn google_log_child() {
    let Ok(dir) = std::env::var("HW_GOOGLE_CHILD_DIR") else {
        return;
    };
    let mut t = setup_at(PathBuf::from(dir).join("highwest.db"), new_key()).await;
    let fake = Fake::start().await;
    install(&mut t, fake.own(), true, offline_cx());
    let shop = shop(&t, &[MEMBER], 0).await;
    let s = start(&t, "member").await;
    println!("== secret {}", s.state());
    println!("== secret {}", &s.cookie["hw_google=".len()..]);
    for back in [
        s.back(),
        format!("{FINISH}/{}", s.back()),
        format!("{}x", s.back()),
    ] {
        browser(&t, "member", Method::GET, &back, &s.cookie, "").await;
    }
    browser(&t, "admin", Method::GET, &s.back(), "", "").await;
    assert_eq!(s.finish(&t, "member").await.0, StatusCode::SEE_OTHER);
    s.finish(&t, "member").await;
    week(&t, &shop, day(3)).await;
    fake.down();
    book(&t, &shop, at(day(3), 10, 0)).await;
    fake.set(|s| s.refresh = Some((400, r#"{"error":"invalid_grant"}"#)));
    t.state.google.forget(MEMBER);
    book(&t, &shop, at(day(3), 10, 0)).await;
    t.page_post("/calendar/google/disconnect", "member", "")
        .await;
    t.db.close().await;
    println!("== child done");
}

#[test]
fn nothing_secret_reaches_the_log() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "google::google_log_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_GOOGLE_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && said.contains("== child done"),
        "{said}{log}"
    );
    assert!(log.contains("GET /calendar/google/return 200"), "{log}");
    assert!(log.contains("POST /calendar/google/return 303"), "{log}");
    let secrets: Vec<&str> = said
        .split("== secret ")
        .skip(1)
        .filter_map(|rest| rest.lines().next())
        .collect();
    assert_eq!(secrets.len(), 2, "{said}");
    for secret in secrets.into_iter().chain([
        "code-secret",
        "refresh-secret",
        "access-secret",
        "client-secret",
        "state=",
    ]) {
        assert!(!log.contains(secret), "{secret}: {log}");
    }
}

// ---- Setting it up ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_neither_setting_google_is_nowhere() {
    let t = setup().await;
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(!page.contains("Google"), "{page}");
    let (status, h, _) = t.get(HOURS, Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !h[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("google")
    );
    for (method, path) in [
        (Method::POST, "/calendar/google/connect"),
        (Method::GET, "/calendar/google/return?state=x&code=y"),
        (Method::POST, FINISH),
    ] {
        let (status, _, _) = browser(&t, "member", method, path, "", "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (_, today) = t.page_of("/today", "admin").await;
    assert!(!today.contains("Google"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_this_server_can_no_longer_use_still_blocks_booking() {
    let (mut t, fake, shop, _) = unreadable_world().await;
    install(&mut t, Google::default(), false, offline_cx());
    let (status, page) = book(&t, &shop, at(day(3), 10, 0)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    assert_eq!(fake.asked(), 0);
    let theirs = format!("{HOURS}?who={}", fe(SAM));
    let (_, page) = t.page_of(&theirs, "admin").await;
    assert!(page.contains("needs reconnecting"), "{page}");
    let (_, today) = t.page_of("/today", "admin").await;
    assert!(
        today.contains("Google Calendar needs reconnecting for Sam Poe"),
        "{today}"
    );
    connect(&t, MEMBER, "member").await;
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(
        page.contains(RECONNECT) && page.contains("Disconnect"),
        "{page}"
    );
    // Only what is on the page is offered.
    assert!(
        page.contains("until you disconnect or Google is set up here again.")
            && !page.contains("reconnect or disconnect"),
        "{page}"
    );
    assert!(!page.contains("/calendar/google/connect"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_secret_asks_for_connecting_again() {
    let (t, fake, shop, _) = unreadable_world().await;
    let other = SealKey::from_secret("another-secret-after-a-move").unwrap();
    let sealed = google::seal(&other, SAM, "refresh-secret-sam");
    t.run(move |c| google::connect(c, SAM, "sam@gmail.test", &sealed, "person:test", 1).unwrap())
        .await;
    assert_eq!(
        book(&t, &shop, at(day(3), 10, 0)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(state_of(&t, SAM).await, "needs_attention");
    assert!(fake.sent("/token").is_empty());
}

#[test]
fn settings_that_are_half_there_or_unreadable_leave_google_off() {
    let key = "07".repeat(32);
    let set = |pairs: &[(&str, &str)], sealed: bool| {
        let pairs: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Google::from_env(|name| pairs.get(name).cloned().unwrap_or_default(), sealed)
    };
    let own = [
        ("HW_GOOGLE_CLIENT_ID", "id"),
        ("HW_GOOGLE_CLIENT_SECRET", "s"),
    ];
    let platform = [
        ("HW_PLATFORM_URL", "https://platform.test"),
        ("HW_PLATFORM_KEY", key.as_str()),
    ];
    assert!(set(&own, true).is_set());
    assert!(set(&platform, true).is_set());
    assert!(
        set(&own, true)
            .auth()
            .unwrap()
            .starts_with("https://accounts.google.com/")
    );
    assert!(!set(&[], true).is_set());
    assert!(!set(&own, false).is_set());
    assert!(!set(&own[..1], true).is_set());
    assert!(!set(&own[1..], true).is_set());
    assert!(!set(&platform[..1], true).is_set());
    assert!(!set(&platform[1..], true).is_set());
    for (url, key) in [
        ("https://platform.test/path", key.as_str()),
        ("platform.test", key.as_str()),
        ("https://platform.test", "abc"),
        ("https://platform.test", &"zz".repeat(32)),
        ("https://platform.test", &"07".repeat(33)),
    ] {
        let pairs = [("HW_PLATFORM_URL", url), ("HW_PLATFORM_KEY", key)];
        assert!(!set(&pairs, true).is_set(), "{url} {key}");
    }
}

// ---- Through a platform ---------------------------------------------------------------------

/// The platform's published check values.
#[test]
fn calls_to_the_platform_are_signed_as_the_contract_says() {
    let key: [u8; 32] = std::array::from_fn(|i| i as u8);
    let nonce = "A".repeat(22);
    assert_eq!(
        google::sign(
            &key,
            "GET",
            "/_tent/platform/members",
            1_796_457_600,
            &nonce,
            b""
        ),
        "da19ad4301855f33fa2c9e90f6d52552372233d2c0b3bf9488448372d590e10c"
    );
    // The value contract/platform-calls.md gives.
    assert_eq!(
        google::sign(
            &key,
            "GET",
            "/_tent/platform/google",
            1_796_457_600,
            &nonce,
            b""
        ),
        "b0c39844360b9ddbf8a83e46229529355d6855e48fa0735ea5267185a3e3c032"
    );
    assert_eq!(
        google::sign(
            &key,
            "POST",
            "/_tent/platform/google/token",
            1_796_457_600,
            &nonce,
            b"grant_type=refresh_token&refresh_token=abc"
        ),
        "d6d609e23110c782523f8a8906b7f4d2686ae87e5c2d8802898a8aa0e1d25e7c"
    );
}

/// The calls the platform got, each with a good signature; their bodies.
fn signed_calls(fake: &Fake) -> Vec<(String, String)> {
    let s = fake.state.lock().unwrap();
    let mut nonces = std::collections::HashSet::new();
    s.calls
        .iter()
        .filter(|c| c.path.starts_with("/_tent/"))
        .map(|c| {
            let word = |name: &str| c.headers[name].to_str().unwrap().to_owned();
            let time: i64 = word("x-tent-platform-time").parse().unwrap();
            assert!((time - highwest::now_ms() / 1000).abs() < 30);
            let nonce = word("x-tent-platform-nonce");
            assert!((16..=64).contains(&nonce.len()));
            assert!(nonces.insert(nonce.clone()), "a nonce used twice");
            let method = if c.body.is_empty() { "GET" } else { "POST" };
            assert_eq!(
                word("x-tent-platform-signature"),
                google::sign(
                    &PLATFORM_KEY,
                    method,
                    &c.path,
                    time,
                    &nonce,
                    c.body.as_bytes()
                )
            );
            assert!(!c.headers.contains_key("authorization"));
            (c.path.clone(), c.body.clone())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_signs_people_in_through_its_relay_without_any_secret_here() {
    let mut t = setup().await;
    let fake = Fake::start().await;
    install(&mut t, fake.platform(), false, offline_cx());
    let shop = shop(&t, &[MEMBER], 0).await;
    let s = start(&t, "member").await;
    assert_eq!(s.query["client_id"], "platform-client");
    assert_eq!(
        s.query["redirect_uri"],
        "https://platform.test/google/return"
    );
    assert!(s.state().starts_with(&format!("{AUD}.")));
    assert_eq!(s.finish(&t, "member").await.0, StatusCode::SEE_OTHER);
    let date = day(3);
    fake.busy("member", at(date, 10, 0), at(date, 10, 30));
    assert!(!offers(&week(&t, &shop, date).await.1, at(date, 10, 0)));
    let calls = signed_calls(&fake);
    let forms: Vec<Vec<String>> = calls
        .iter()
        .filter(|(path, _)| path.ends_with("/token"))
        .map(|(_, body)| {
            form_urlencoded::parse(body.as_bytes())
                .map(|(k, _)| k.into_owned())
                .collect()
        })
        .collect();
    assert_eq!(
        forms,
        [
            vec!["grant_type", "code", "code_verifier"],
            vec!["grant_type", "refresh_token"],
        ]
    );
    // The client is asked once, then remembered.
    assert_eq!(
        calls
            .iter()
            .filter(|(path, _)| path == "/_tent/platform/google")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_that_will_not_answer_is_never_read_as_free_or_as_a_broken_connection() {
    for status in [401, 429, 502, 503] {
        let mut t = setup().await;
        let fake = Fake::start().await;
        install(&mut t, fake.platform(), false, offline_cx());
        let shop = shop(&t, &[SAM], 0).await;
        connect(&t, SAM, "sam").await;
        fake.set(|s| s.refresh = Some((status, r#"{"error":"invalid_grant"}"#)));
        let (said, page) = book(&t, &shop, at(day(3), 10, 0)).await;
        assert_eq!(said, StatusCode::SERVICE_UNAVAILABLE, "{status}: {page}");
        assert_eq!(state_of(&t, SAM).await, "connected", "{status}");
        assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    }
    // A signed call is never sent on to wherever an answer points.
    let mut t = setup().await;
    let fake = Fake::start().await;
    fake.set(|s| s.client = 302);
    install(&mut t, fake.platform(), false, offline_cx());
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(!page.contains("Google"), "{page}");
    assert!(fake.sent("/followed").is_empty());
    // A platform with no Google to offer hides it.
    let mut t = setup().await;
    let fake = Fake::start().await;
    fake.set(|s| s.client = 404);
    install(&mut t, fake.platform(), false, offline_cx());
    let (_, page) = t.page_of(HOURS, "member").await;
    assert!(!page.contains("Google"), "{page}");
    let (status, _, _) = browser(
        &t,
        "member",
        Method::POST,
        "/calendar/google/connect",
        "",
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- Review leftovers -------------------------------------------------------------------------

const REMOVES: &str = "Saving it off also removes their Google Calendar access.";
const SAM_OFF: &str = "who=sam%40example.com";
const SAM_ON: &str = "who=sam%40example.com&takes=on&day0=on&a0from=00%3A00&a0to=00%3A00&day1=on&a1from=00%3A00&a1to=00%3A00&day2=on&a2from=00%3A00&a2to=00%3A00&day3=on&a3from=00%3A00&a3to=00%3A00&day4=on&a4from=00%3A00&a4to=00%3A00&day5=on&a5from=00%3A00&a5to=00%3A00&day6=on&a6from=00%3A00&a6to=00%3A00";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_switching_someone_off_takes_their_google_connection_away() {
    let (t, fake) = rig().await;
    let shop = shop(&t, &[SAM], 0).await;
    connect(&t, SAM, "sam").await;
    connect(&t, MEMBER, "member").await;
    let theirs = format!("{HOURS}?who={}", fe(SAM));
    assert!(t.page_of(&theirs, "admin").await.1.contains(REMOVES));
    // Switching yourself off keeps your own.
    let own = format!("who={}", fe(MEMBER));
    assert_eq!(
        t.page_post(HOURS, "member", &own).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(state_of(&t, MEMBER).await, "connected");
    assert!(fake.sent("/revoke").is_empty());

    assert_eq!(
        t.page_post(HOURS, "admin", SAM_OFF).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state || ' ' || length(secret_sealed) || ' ' || last_error_code
             FROM google_connections WHERE person_email = '{SAM}'"
        ))
        .await,
        "needs_attention 0 removed"
    );
    assert_eq!(fake.sent("/revoke"), ["token=refresh-secret-sam"]);
    assert_eq!(
        t.sql_text("SELECT detail FROM activity WHERE action = 'removed Google Calendar access'")
            .await,
        SAM
    );
    assert!(
        !t.page_of("/today", "admin")
            .await
            .1
            .contains("Google Calendar")
    );
    assert!(!t.page_of(&theirs, "admin").await.1.contains(REMOVES));

    // Switched on again, nobody is offered a time that can't be checked.
    assert_eq!(
        t.page_post(HOURS, "admin", SAM_ON).await.0,
        StatusCode::SEE_OTHER
    );
    let before = fake.asked();
    assert_eq!(
        book(&t, &shop, at(day(3), 10, 0)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fake.asked(), before);
    assert!(
        t.page_of("/today", "admin")
            .await
            .1
            .contains("Google Calendar needs reconnecting for Sam Poe")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_may_take_their_own_google_connection_away() {
    const VIEWER: &str = "viewer@example.com";
    let (t, fake) = rig().await;
    t.run(|c| team(c, &[SAM])).await;
    connect(&t, SAM, "sam").await;
    assert_eq!(t.page_of(HOURS, "viewer").await.0, StatusCode::FORBIDDEN);
    assert!(!t.page_of("/calendar", "viewer").await.1.contains(HOURS));
    connect(&t, VIEWER, "viewer").await;
    assert!(
        t.page_of("/calendar", "viewer")
            .await
            .1
            .contains("href=\"/calendar/hours\"")
    );
    let (status, page) = t.page_of(HOURS, "viewer").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Disconnect"), "{page}");
    assert!(!page.contains("Takes bookings"), "{page}");
    let theirs = format!("{HOURS}?who={}", fe(SAM));
    assert_eq!(t.page_of(&theirs, "viewer").await.0, StatusCode::FORBIDDEN);
    // Broken, a viewer is offered only what they may do: no Reconnect that would be refused.
    t.sql(&format!(
        "UPDATE google_connections SET state = 'needs_attention' WHERE person_email = '{VIEWER}'"
    ))
    .await;
    let (_, page) = t.page_of(HOURS, "viewer").await;
    assert!(page.contains("Disconnect"), "{page}");
    assert!(!page.contains("/calendar/google/connect"), "{page}");
    let (_, today) = t.page_of("/today", "viewer").await;
    assert!(today.contains("see your Google Calendar"), "{today}");
    let (_, calendar) = t.page_of("/calendar", "viewer").await;
    for page in [&page, &today, &calendar] {
        assert!(
            !page.contains("needs reconnecting") && !page.contains("you reconnect"),
            "{page}"
        );
    }
    let (status, to) = t
        .page_post("/calendar/google/disconnect", "viewer", "")
        .await;
    assert_eq!((status, to.as_str()), (StatusCode::SEE_OTHER, "/calendar"));
    assert_eq!(t.sql_i64(LINKS).await, 1, "Sam's stays");
    assert_eq!(fake.sent("/revoke"), ["token=refresh-secret-viewer"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_calendar_that_cannot_be_read_says_what_to_do_on_hours_and_today() {
    let (t, fake) = rig().await;
    shop(&t, &[MEMBER], 0).await;
    connect(&t, MEMBER, "member").await;
    let check = "ask whoever set up HighWest to check its Google settings.";
    let theirs = format!("{HOURS}?who={}", fe(MEMBER));
    let off = r#"{"error":{"errors":[{"reason":"accessNotConfigured"}]}}"#;
    for wrong_client in [false, true] {
        if wrong_client {
            fake.set(|s| s.refresh = Some((401, r#"{"error":"invalid_client"}"#)));
        } else {
            fake.free_busy(FreeBusy::Says(403, off));
        }
        t.state.google.forget(MEMBER);
        let (_, page) = t.page_of(HOURS, "member").await;
        assert!(
            page.contains("see your Google Calendar, so new bookings"),
            "{page}"
        );
        assert!(
            page.contains("Reconnect. ") && page.contains(check),
            "{page}"
        );
        assert!(page.contains("Disconnect"), "{page}");
        assert!(!page.contains("Connected as"), "{page}");
        let (_, page) = t.page_of(&theirs, "admin").await;
        assert!(page.contains("Ask them to reconnect. "), "{page}");
        let (_, today) = t.page_of("/today", "admin").await;
        assert!(
            today.contains("HighWest can\u{2019}t see ") && today.contains("s Google Calendar"),
            "{today}"
        );
        // In red, before anything else asks for attention, on both pages.
        let (_, calendar) = t.page_of("/calendar", "admin").await;
        for page in [&today, &calendar] {
            let at = page
                .find("HighWest can\u{2019}t see ")
                .expect("said on both");
            let before = &page[..at];
            assert!(
                before[before.rfind("class=\"notice ").unwrap()..]
                    .starts_with("class=\"notice notice-danger"),
                "{page}"
            );
        }
        let (_, today) = t.page_of("/today", "member").await;
        assert!(
            today.contains("New bookings aren") && today.contains("Open hours"),
            "{today}"
        );
        // It clears the next time Google answers.
        fake.set(|s| s.refresh = None);
        fake.free_busy(FreeBusy::Answers);
        t.state.google.forget(MEMBER);
        let (_, page) = t.page_of(HOURS, "member").await;
        assert!(page.contains("Connected as member@gmail.test"), "{page}");
        assert!(
            !t.page_of("/today", "admin")
                .await
                .1
                .contains("HighWest can\u{2019}t see")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirms_sent_again_and_again_do_not_each_call_google() {
    for failing in [false, true] {
        let (t, fake, shop, _) = unreadable_world().await;
        let ten = at(day(3), 10, 0);
        let refused = if failing {
            fake.free_busy(FreeBusy::Says(500, "{}"));
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            fake.busy("sam", ten, ten + 60 * MIN);
            StatusCode::CONFLICT
        };
        assert_eq!(book(&t, &shop, ten).await.0, refused);
        let asked = fake.asked();
        for _ in 0..5 {
            assert_eq!(book(&t, &shop, ten).await.0, refused);
        }
        assert_eq!(fake.asked(), asked, "failing: {failing}");
    }
}
