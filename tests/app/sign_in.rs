// Built-in sign-in (HW_SIGN_IN=built-in): people, emailed links, the first admin's setup link
// and sessions.

use super::*;
use highwest::sign_in::{self, Start};

const HTTPS: &str = "https://crm.example.com";

/// The app on `t`'s database with built-in sign-in, served at `origin`.
pub(super) fn built_in(t: &mut T, origin: &str) {
    let s = &t.state;
    t.state = Arc::new(AppState {
        db: t.db.clone(),
        statements: Statements::without_signer(),
        origin: origin.into(),
        log: false,
        restore_marker: s.restore_marker.clone(),
        wake: Arc::default(),
        seal: s.seal.clone(),
        endpoints: s.endpoints.clone(),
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
        key_hashes: s.key_hashes.clone(),
        proxies: Default::default(),
        known: Default::default(),
        google: s.google.clone(),
    });
    t.app = app(t.state.clone());
}

const UNMAILED: &str = "nobody can be sent a sign-in link yet";

/// A built-in install, with Postmark connected first when `email` is set.
async fn setup_built_in(email: bool) -> (T, Fake) {
    let (mut t, fake) = setup_email().await;
    if email {
        let (status, h, _) = t
            .email_post("/settings/email", "admin", POSTMARK_FORM)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{h:?}");
    }
    built_in(&mut t, ISS);
    (t, fake)
}

async fn start(t: &T, admin: &str) -> Start {
    let admin = admin.to_owned();
    t.db.call(move |c| sign_in::first_admin(c, &admin, ISS, highwest::now_ms()))
        .await
        .unwrap()
}

async fn setup_link(t: &T, admin: &str) -> String {
    match start(t, admin).await {
        Start::Link(link) => link,
        _ => panic!("no setup link"),
    }
}

fn path_of(link: &str) -> &str {
    link.strip_prefix(ISS)
        .or_else(|| link.strip_prefix(HTTPS))
        .unwrap()
}

fn request(method: &str, path: &str, cookie: Option<&str>, form: Option<&str>) -> Request<Body> {
    let mut r = Request::builder().method(method).uri(path);
    if let Some(c) = cookie {
        r = r.header(header::COOKIE, c);
    }
    if let Some(f) = form {
        r = r
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ORIGIN, ISS)
            .header("sec-fetch-site", "same-origin");
        return r.body(Body::from(f.to_owned())).unwrap();
    }
    r.body(Body::empty()).unwrap()
}

impl T {
    async fn open(&self, path: &str, cookie: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        self.send(request("GET", path, Some(cookie), None)).await
    }

    async fn post_as(
        &self,
        path: &str,
        cookie: &str,
        form: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        self.send(request("POST", path, Some(cookie), Some(form)))
            .await
    }

    async fn ask(&self, email: &str) -> (StatusCode, String) {
        let form = form_body(&[("email", email)]);
        let (status, _, body) = self
            .send(request("POST", "/sign-in", None, Some(&form)))
            .await;
        (status, body)
    }

    /// Follows a link with its button, and answers the session cookie it set.
    async fn follow(&self, link: &str) -> String {
        let (status, h, body) = self
            .send(request("POST", path_of(link), None, Some("")))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        assert_eq!(h[header::LOCATION], "/today");
        set_cookie(&h)
    }

    async fn person_id(&self, email: &'static str) -> i64 {
        self.db
            .call(move |c| {
                c.query_row(
                    "SELECT id FROM people WHERE email = ?1 AND removed_at IS NULL",
                    [email],
                    |r| r.get(0),
                )
            })
            .await
            .unwrap()
    }

    async fn tally(&self, sql: &'static str) -> i64 {
        self.db
            .call(move |c| c.query_row(sql, [], |r| r.get(0)))
            .await
            .unwrap()
    }
}

fn set_cookie(h: &axum::http::HeaderMap) -> String {
    h[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

/// The link in the `n`th email the fake was given, once it arrives.
async fn emailed_link(fake: &Fake, n: usize) -> String {
    eventually("the sign-in email was not sent", async || {
        fake.sends().len() > n
    })
    .await;
    let text = fake.sends()[n]["msg"]["TextBody"]
        .as_str()
        .unwrap()
        .to_owned();
    let at = text.find(&format!("{ISS}/sign-in/")).unwrap();
    text[at..].split_whitespace().next().unwrap().to_owned()
}

/// The first admin, signed in by the setup link.
async fn admin_session(t: &T) -> String {
    let link = setup_link(t, "Boss@Example.com").await;
    t.follow(&link).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_switch_nothing_changes() {
    let t = setup().await;
    let admin = t.person("admin");
    for path in ["/sign-in", "/sign-in/abc", "/settings/people"] {
        assert_eq!(
            t.get(path, None).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        let (status, _, body) = t.get(path, Some(&admin)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(
            body.contains("This page doesn&#39;t exist")
                || body.contains("This page doesn't exist")
        );
    }
    let (status, _, page) = t.get("/settings", Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("/_tent/signout") && page.contains("Back to BlueWest"));
    assert!(!page.contains("/sign-out") && !page.contains("/settings/people"));
    let (_, _, out) = t.get("/today", None).await;
    assert!(out.contains("href=\"/today\""), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn built_in_ignores_every_statement() {
    let (t, _) = setup_built_in(false).await;
    let admin = t.person("admin");
    let (status, _, body) = t.get("/today", Some(&admin)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("href=\"/sign-in\""), "{body}");
    let wake = t.platform("p1", "wake-at");
    assert_eq!(
        t.get("/_bw/wake-at", Some(&wake)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let agent = t.agent("a1", "member");
    let r = Request::post("/_bw/tools/list_contacts")
        .header("x-tent-identity", agent)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(t.send(r).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_admin_gets_one_setup_link_until_they_use_it() {
    let (t, _) = setup_built_in(false).await;
    assert!(matches!(start(&t, "").await, Start::NeedAdmin));
    assert_eq!(t.tally("SELECT count(*) FROM people").await, 0);

    let first = setup_link(&t, " Boss@Example.com ").await;
    assert!(first.starts_with(&format!("{ISS}/sign-in/")));
    // Kept only as a hash.
    let token = path_of(&first).rsplit('/').next().unwrap().to_owned();
    let raw =
        t.db.call(move |c| {
            c.query_row(
                "SELECT count(*) FROM sign_in_links WHERE hash = ?1",
                [token.as_bytes()],
                |r| r.get::<_, i64>(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(raw, 0);

    // A restart before it is used: a fresh one, the old one void, and still one admin.
    let second = setup_link(&t, "boss@example.com").await;
    assert_ne!(first, second);
    assert_eq!(t.get(path_of(&first), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        t.tally("SELECT count(*) FROM people WHERE role = 'admin'")
            .await,
        1
    );

    let session = t.follow(&second).await;
    let (status, _, page) = t.open("/settings/people", &session).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("boss@example.com"));
    // Used once only, and never again a link once someone is in.
    let again = t
        .send(request("POST", path_of(&second), None, Some("")))
        .await;
    assert_eq!(again.0, StatusCode::NOT_FOUND);
    assert!(matches!(
        start(&t, "boss@example.com").await,
        Start::Nothing
    ));
    assert!(matches!(start(&t, "").await, Start::Nothing));
    assert!(matches!(
        start(&t, "other@example.com").await,
        Start::Nothing
    ));
}

/// The browser drops the first answer and its cookie when the button is clicked twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_click_on_the_same_page_signs_in_too() {
    let (t, _) = setup_built_in(false).await;
    let link = setup_link(&t, "boss@example.com").await;
    let at = path_of(&link);
    let shown = async || {
        let (_, _, page) = t.get(at, None).await;
        let n = page.split("name=\"n\" value=\"").nth(1).unwrap();
        format!("n={}", n.split('"').next().unwrap())
    };
    let press = async |n: &str| {
        let (status, h, _) = t.send(request("POST", at, None, Some(n))).await;
        (status == StatusCode::SEE_OTHER).then(|| set_cookie(&h))
    };
    let (page, elsewhere) = (shown().await, shown().await);
    assert_ne!(page, elsewhere);

    let session = press(&page).await.unwrap();
    assert_eq!(press(&page).await.as_ref(), Some(&session));
    assert_eq!(t.tally("SELECT count(*) FROM sessions").await, 1);
    assert_eq!(t.open("/today", &session).await.0, StatusCode::OK);

    // The link stays spent for every other page, and what a log holds, the address, is no way in.
    assert_eq!(press(&elsewhere).await, None);
    assert_eq!(press("").await, None);
    let logged = format!("{at}?{page}");
    let replay = t.send(request("POST", &logged, None, Some(""))).await;
    assert_eq!(replay.0, StatusCode::NOT_FOUND);

    // Only a second click: not a minute later, though the session goes on.
    t.db.call(|c| c.execute("UPDATE sessions SET created_at = created_at - 61000", []))
        .await
        .unwrap();
    assert_eq!(press(&page).await, None);
    assert_eq!(t.open("/today", &session).await.0, StatusCode::OK);

    // Nor within the minute once the session is ended.
    t.db.call(|c| c.execute("UPDATE sessions SET created_at = created_at + 61000", []))
        .await
        .unwrap();
    t.post_as("/sign-out", &session, "").await;
    assert_eq!(press(&page).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_link_uses_nothing_and_its_button_uses_it() {
    let (t, _) = setup_built_in(false).await;
    let link = setup_link(&t, "boss@example.com").await;
    for _ in 0..3 {
        let (status, h, body) = t.get(path_of(&link), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<form method=\"post\"") && body.contains("Sign in"));
        assert!(
            !body.contains(path_of(&link)),
            "the link is never written out"
        );
        let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
    }
    // A post from elsewhere uses nothing either.
    let r = Request::post(path_of(&link))
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(r).await.0, StatusCode::FORBIDDEN);
    t.follow(&link).await;
    assert_eq!(t.get(path_of(&link), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_link_or_session_lets_nobody_in_and_is_pruned() {
    let (t, fake) = setup_built_in(true).await;
    let link = setup_link(&t, "boss@example.com").await;
    t.run(|c| {
        c.execute("UPDATE sign_in_links SET expires_at = 1", [])
            .unwrap()
    })
    .await;
    let r = t
        .send(request("POST", path_of(&link), None, Some("")))
        .await;
    assert_eq!(r.0, StatusCode::NOT_FOUND);

    let fresh = setup_link(&t, "boss@example.com").await;
    let session = t.follow(&fresh).await;
    assert_eq!(t.open("/today", &session).await.0, StatusCode::OK);
    t.run(|c| c.execute("UPDATE sessions SET expires_at = 1", []).unwrap())
        .await;
    assert_eq!(t.open("/today", &session).await.0, StatusCode::UNAUTHORIZED);

    // Gone with the next sign-in request, once the hour they count towards is over.
    t.run(|c| {
        c.execute(
            "UPDATE sign_in_links SET created_at = 1, expires_at = 1",
            [],
        )
        .unwrap()
    })
    .await;
    t.ask("boss@example.com").await;
    emailed_link(&fake, 0).await;
    assert_eq!(
        t.tally("SELECT count(*) FROM sign_in_links WHERE created_at = 1")
            .await,
        0
    );
    assert_eq!(t.tally("SELECT count(*) FROM sessions").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asking_for_a_link_never_says_who_can_sign_in() {
    let (t, fake) = setup_built_in(true).await;
    let admin = admin_session(&t).await;
    let people = t.open("/settings/people", &admin).await.2;
    assert!(!people.contains(UNMAILED), "{people}");
    let known = t.ask("BOSS@example.com").await;
    let unknown = t.ask("nobody@example.com").await;
    assert_eq!(known, unknown);
    assert_eq!(known.0, StatusCode::OK);
    assert!(known.1.contains(sign_in::SENT));
    // Pasted where it was asked for, the link opens its page there and is not used up.
    for (pasted, status, to) in [
        (
            " http://localhost:48480/sign-in/abc_-9 ",
            StatusCode::SEE_OTHER,
            "/sign-in/abc_-9",
        ),
        (
            "https://evil.example/sign-in/../x",
            StatusCode::NOT_FOUND,
            "",
        ),
        ("//evil.example", StatusCode::NOT_FOUND, ""),
    ] {
        let form = form_body(&[("link", pasted)]);
        let (got, h, _) = t.send(request("POST", "/sign-in", None, Some(&form))).await;
        assert_eq!(got, status, "{pasted}");
        assert_eq!(
            h.get(header::LOCATION).map_or("", |v| v.to_str().unwrap()),
            to
        );
    }

    let link = emailed_link(&fake, 0).await;
    let sent = &fake.sends()[0]["msg"];
    assert_eq!(sent["To"], "boss@example.com");
    let headers = sent["Headers"].to_string();
    assert!(!headers.contains("List-Unsubscribe"), "{headers}");
    // Only one email: nothing went to the stranger.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.sends().len(), 1);

    let second = t.follow(&link).await;
    assert_ne!(second, admin);
    assert_eq!(t.open("/today", &second).await.0, StatusCode::OK);

    // A removed person is told the same, and gets nothing.
    let (status, _, _) = t
        .post_as(
            "/settings/people",
            &admin,
            "email=gone%40example.com&role=member",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let id = t.person_id("gone@example.com").await;
    t.post_as(&format!("/settings/people/{id}/remove"), &admin, "")
        .await;
    assert_eq!(t.ask("gone@example.com").await, unknown);

    // From another site, nothing is asked.
    let r = Request::post("/sign-in")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::from("email=boss%40example.com"))
        .unwrap();
    assert_eq!(t.send(r).await.0, StatusCode::FORBIDDEN);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.sends().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_email_the_sign_in_page_points_to_the_admin_and_the_log() {
    let (t, _) = setup_built_in(false).await;
    let admin = admin_session(&t).await;
    let people = t.open("/settings/people", &admin).await.2;
    assert!(people.contains(UNMAILED), "{people}");
    let (status, h, page) = t.get("/sign-in", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Email me a link"));
    let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
    for who in ["boss@example.com", "nobody@example.com"] {
        let (status, body) = t.ask(who).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("Ask your admin, or use the setup link in the server log."),
            "{body}"
        );
    }
    assert_eq!(
        t.tally("SELECT count(*) FROM sign_in_links WHERE setup = 0")
            .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn links_are_limited_per_address_per_install_and_per_visitor() {
    let (t, fake) = setup_built_in(true).await;
    admin_session(&t).await;
    for _ in 0..7 {
        assert!(t.ask("boss@example.com").await.1.contains(sign_in::SENT));
    }
    let made = "SELECT count(*) FROM sign_in_links WHERE setup = 0";
    assert_eq!(t.tally(made).await, sign_in::PER_PERSON);
    emailed_link(&fake, sign_in::PER_PERSON as usize - 1).await;

    // The install's hour is full: someone else is told the same, and gets nothing.
    t.db.call(|c| {
        c.execute(
            "INSERT INTO people (email, role, added_by, added_at) VALUES ('ada@example.com', 'member', 'x', 1)",
            [],
        )?;
        for i in 0..(sign_in::PER_INSTALL - sign_in::PER_PERSON) {
            c.execute(
                "INSERT INTO sign_in_links (hash, person_id, setup, created_at, expires_at)
                 VALUES (randomblob(32), 1, 0, ?1, ?1)",
                [highwest::now_ms() + i],
            )?;
        }
        Ok(())
    })
    .await
    .unwrap();
    assert!(t.ask("ada@example.com").await.1.contains(sign_in::SENT));
    assert_eq!(t.tally(made).await, sign_in::PER_INSTALL);

    // One visitor's requests a minute, on every sign-in path.
    let mut busy = None;
    for _ in 0..sign_in::PER_VISITOR {
        let (status, _, _) = t.get("/sign-in", None).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            busy = Some(status);
            break;
        }
    }
    assert_eq!(busy, Some(StatusCode::TOO_MANY_REQUESTS));
    let (status, h, _) = t.get("/sign-in/abc", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(h[header::RETRY_AFTER], "60");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cookies_are_host_only_http_only_and_slide() {
    let (mut t, _) = setup_built_in(false).await;
    let link = setup_link(&t, "boss@example.com").await;
    let (_, h, _) = t
        .send(request("POST", path_of(&link), None, Some("")))
        .await;
    let plain = h[header::SET_COOKIE].to_str().unwrap().to_owned();
    assert!(plain.starts_with("hw_session="), "{plain}");
    assert!(plain.ends_with("; Path=/; Max-Age=2592000; HttpOnly; SameSite=Lax"));
    let value = plain.split(';').next().unwrap().split_once('=').unwrap().1;
    assert_eq!(value.len(), 43, "32 random bytes");

    built_in(&mut t, HTTPS);
    let id = t.person_id("boss@example.com").await;
    let link = path_of(&sign_in_link(&t, id).await).to_owned();
    let r = Request::post(link.as_str())
        .header(header::ORIGIN, HTTPS)
        .body(Body::empty())
        .unwrap();
    let (status, h, _) = t.send(r).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let secure = h[header::SET_COOKIE].to_str().unwrap().to_owned();
    assert!(secure.starts_with("__Host-hw_session="), "{secure}");
    assert!(secure.ends_with("; Path=/; Max-Age=2592000; HttpOnly; SameSite=Lax; Secure"));
    let session = secure.split(';').next().unwrap().to_owned();
    // The plain name is not read on https.
    let plain_pair = format!("hw_session={}", session.split_once('=').unwrap().1);
    assert_eq!(
        t.open("/today", &plain_pair).await.0,
        StatusCode::UNAUTHORIZED
    );

    // Used within its first day: nothing written. Later: moved on, and sent again.
    let (status, h, _) = t.open("/today", &session).await;
    assert_eq!(status, StatusCode::OK);
    assert!(h.get(header::SET_COOKIE).is_none());
    t.run(|c| {
        c.execute(
            "UPDATE sessions SET expires_at = expires_at - 2 * 86400000",
            [],
        )
        .unwrap()
    })
    .await;
    let (status, h, _) = t.open("/today", &session).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(set_cookie(&h), session);
    let left: i64 = t.tally("SELECT max(expires_at) FROM sessions").await;
    assert!(left > highwest::now_ms() + 29 * 86_400_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_out_ends_the_session_on_the_server() {
    let (t, _) = setup_built_in(false).await;
    let session = admin_session(&t).await;
    let (_, _, page) = t.open("/today", &session).await;
    assert!(page.contains("action=\"/sign-out\"") && !page.contains("/_tent/signout"));
    // The stand-in network a phone is told through exists only in debug builds.
    #[cfg(debug_assertions)]
    {
        let phone = push::Phone::start("push-s.example", "93.184.216.69").await;
        let (status, _, page) = t.post_as("/phone", &session, &phone.form(false)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(t.tally("SELECT count(*) FROM phones").await, 1);
        // The session says they are still here, however long ago they looked.
        t.sql("UPDATE staff SET last_seen_at = 1").await;
        t.message(None, "received", "hello").await;
        assert_eq!(t.tell(0).await, 1);
    }
    let (status, h, _) = t.post_as("/sign-out", &session, "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/sign-in");
    assert!(
        h[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .starts_with("hw_session=; Path=/; Max-Age=0")
    );
    assert_eq!(t.tally("SELECT count(*) FROM sessions").await, 0);
    assert_eq!(
        t.tally("SELECT count(*) FROM phones").await,
        0,
        "it would still ring"
    );
    assert_eq!(t.open("/today", &session).await.0, StatusCode::UNAUTHORIZED);
    // The style files need a session too, so the page a stranger meets asks for none of them.
    let (status, _, page) = t.get("/", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        page.contains("href=\"/sign-in\"") && page.contains("<style>") && !page.contains("/a/"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_person_or_signing_them_out_ends_their_sessions_at_once() {
    let (t, fake) = setup_built_in(true).await;
    let admin = admin_session(&t).await;
    let (status, h, _) = t
        .post_as(
            "/settings/people",
            &admin,
            "email=Ada%40Example.com&role=member",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/settings/people?done=added");
    let (status, _, page) = t
        .post_as(
            "/settings/people",
            &admin,
            "email=ada%40example.com&role=viewer",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("That person can already sign in."));

    t.ask("ada@example.com").await;
    let ada = t.follow(&emailed_link(&fake, 0).await).await;
    t.ask("ada@example.com").await;
    let ada_too = t.follow(&emailed_link(&fake, 1).await).await;
    assert_eq!(t.open("/contacts", &ada).await.0, StatusCode::OK);
    let id = t.person_id("ada@example.com").await;
    let (_, _, page) = t.open("/settings/people", &admin).await;
    assert!(page.contains("Sign out everywhere"));

    t.post_as(&format!("/settings/people/{id}/sign-out"), &admin, "")
        .await;
    for s in [&ada, &ada_too] {
        assert_eq!(t.open("/contacts", s).await.0, StatusCode::UNAUTHORIZED);
    }

    t.ask("ada@example.com").await;
    let ada = t.follow(&emailed_link(&fake, 2).await).await;
    let (status, h, _) = t
        .post_as(&format!("/settings/people/{id}/remove"), &admin, "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        h[header::LOCATION],
        format!("/settings/people?done=removed&id={id}")
    );
    assert_eq!(t.open("/contacts", &ada).await.0, StatusCode::UNAUTHORIZED);
    // Added again later, they start with no session.
    t.post_as(
        "/settings/people",
        &admin,
        "email=ada%40example.com&role=member",
    )
    .await;
    assert_eq!(t.open("/contacts", &ada).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_admin_stays() {
    let (t, _) = setup_built_in(false).await;
    let admin = admin_session(&t).await;
    let me = t.person_id("boss@example.com").await;
    for (path, form) in [
        (format!("/settings/people/{me}"), "role=member"),
        (format!("/settings/people/{me}/remove"), ""),
    ] {
        let (status, _, page) = t.post_as(&path, &admin, form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(page.contains("HighWest needs at least one admin."));
    }
    assert_eq!(
        t.tally("SELECT count(*) FROM people WHERE role = 'admin' AND removed_at IS NULL")
            .await,
        1
    );
    t.post_as(
        "/settings/people",
        &admin,
        "email=ada%40example.com&role=admin",
    )
    .await;
    let (status, _, _) = t
        .post_as(&format!("/settings/people/{me}"), &admin, "role=member")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // Now a member: People and Settings are closed to them on this very next request.
    assert_eq!(
        t.open("/settings/people", &admin).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_change_applies_on_the_next_request() {
    let (t, _) = setup_built_in(false).await;
    let admin = admin_session(&t).await;
    t.post_as(
        "/settings/people",
        &admin,
        "email=ada%40example.com&role=viewer",
    )
    .await;
    let id = t.person_id("ada@example.com").await;
    // Signed in the way the first admin was, by a link of its own.
    let link = sign_in_link(&t, id).await;
    let ada = t.follow(&link).await;
    let add = form_body(&[("first_name", "Bo"), ("email", "bo@example.com")]);
    assert_eq!(
        t.post_as("/contacts", &ada, &add).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.open("/settings", &ada).await.0, StatusCode::FORBIDDEN);
    t.post_as(&format!("/settings/people/{id}"), &admin, "role=member")
        .await;
    assert_eq!(
        t.post_as("/contacts", &ada, &add).await.0,
        StatusCode::SEE_OTHER
    );
    t.post_as(&format!("/settings/people/{id}"), &admin, "role=admin")
        .await;
    let (status, _, page) = t.open("/settings", &ada).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("href=\"/settings/people\""));
}

/// A link made the way an emailed one is, without email.
async fn sign_in_link(t: &T, person: i64) -> String {
    let token = "a-test-link-0123456789-abcdefghijklmnopqrstu";
    t.db.call(move |c| {
        use sha2::Digest;
        let hash: [u8; 32] = sha2::Sha256::digest(token.as_bytes()).into();
        c.execute(
            "INSERT INTO sign_in_links (hash, person_id, setup, created_at, expires_at) VALUES (?1, ?2, 0, ?3, ?3 + 900000)",
            params![hash.as_slice(), person, highwest::now_ms()],
        )
    })
    .await
    .unwrap();
    format!("{ISS}/sign-in/{token}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_ends_every_session_and_the_admin_gets_a_setup_link() {
    let (t, _) = setup_built_in(false).await;
    let link = setup_link(&t, "boss@example.com").await;
    let session = t.follow(&link).await;
    assert_eq!(t.open("/settings/people", &session).await.0, StatusCode::OK);
    assert!(matches!(
        start(&t, "boss@example.com").await,
        Start::Nothing
    ));

    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "2026-12-01T10:00:00Z").unwrap();
    t.db.call(move |c| highwest::engine::pause_if_restored(c, &marker, highwest::now_ms()))
        .await
        .unwrap();
    // The cookie from before the restore no longer signs anyone in.
    assert_ne!(t.open("/settings/people", &session).await.0, StatusCode::OK);
    assert_eq!(t.tally("SELECT count(*) FROM sessions").await, 0);
    // Without email, the next start's setup link is the way back in, once.
    let again = setup_link(&t, "boss@example.com").await;
    let session = t.follow(&again).await;
    assert_eq!(t.open("/settings/people", &session).await.0, StatusCode::OK);
    assert!(matches!(
        start(&t, "boss@example.com").await,
        Start::Nothing
    ));
}

impl T {
    /// Adds a person and signs them in: their id and session.
    async fn joins(&self, admin: &str, email: &'static str, role: &str) -> (i64, String) {
        let form = form_body(&[("email", email), ("role", role)]);
        self.post_as("/settings/people", admin, &form).await;
        let id = self.person_id(email).await;
        let session = self.follow(&sign_in_link(self, id).await).await;
        self.run(|c| c.execute("DELETE FROM sign_in_links", []).unwrap())
            .await;
        (id, session)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_person_takes_no_more_bookings_and_their_google_token_goes() {
    const SAM: &str = "sam@example.com";
    let (mut t, fake) = super::google::rig().await;
    t.run(|c| super::calendar::team(c, &[SAM])).await;
    super::google::connect(&t, SAM, "sam").await;
    built_in(&mut t, ISS);
    let admin = admin_session(&t).await;
    let (id, _) = t.joins(&admin, SAM, "member").await;
    let (status, _, _) = t
        .post_as(&format!("/settings/people/{id}/remove"), &admin, "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let takes = t
        .run(|c| highwest::calendar::takes_bookings(c, SAM).unwrap())
        .await;
    assert!(!takes, "customers are still booked with someone who left");
    assert_eq!(
        t.tally("SELECT count(*) FROM google_connections WHERE length(secret_sealed) > 0")
            .await,
        0
    );
    assert_eq!(fake.sent("/revoke"), ["token=refresh-secret-sam"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_person_takes_bookings_again_only_once_they_are_back() {
    const SAM: &str = "sam@example.com";
    const KIM: &str = "kim@example.com";
    let (mut t, fake) = super::google::rig().await;
    // Kim never saved hours, so a booking type would give them the usual ones.
    t.run(|c| super::calendar::team(c, &[SAM])).await;
    built_in(&mut t, ISS);
    let admin = admin_session(&t).await;
    let (sam, _) = t.joins(&admin, SAM, "member").await;
    let (kim, _) = t.joins(&admin, KIM, "member").await;
    for id in [sam, kim] {
        t.post_as(&format!("/settings/people/{id}/remove"), &admin, "")
            .await;
    }
    let takes = async |who: &'static str| {
        t.run(move |c| highwest::calendar::takes_bookings(c, who).unwrap())
            .await
    };
    let hours = |who: &str, takes: &str| {
        format!(
            "who={}&day0=on&a0from=09%3A00&a0to=17%3A00{takes}",
            who.replace('@', "%40")
        )
    };
    let on = "&takes=on";
    let kind = "name=Call&minutes=30&gap=0&notice=0&ahead=30&enabled=on&person=kim%40example.com";
    for (path, form) in [
        ("/calendar/types", kind.to_owned()),
        ("/calendar/hours", hours(SAM, on)),
        ("/calendar/hours", hours(KIM, on)),
    ] {
        let (status, _, page) = t.post_as(path, &admin, &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {page}");
    }
    assert!(!takes(SAM).await && !takes(KIM).await);
    // Someone removed by an older version may still be on: they can be switched off.
    let (status, _, _) = t.post_as("/calendar/hours", &admin, &hours(SAM, "")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // Sam is added again; Kim is back through a sign-in service that keeps no list here.
    let (back, session) = t.joins(&admin, SAM, "member").await;
    t.run(|c| {
        c.execute(
            "UPDATE staff SET last_seen_at = last_seen_at + 9000000000000 WHERE email = ?1",
            [KIM],
        )
        .unwrap()
    })
    .await;
    for (path, form) in [
        ("/calendar/hours", hours(SAM, on)),
        ("/calendar/types", kind.to_owned()),
    ] {
        let (status, _, page) = t.post_as(path, &admin, &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}: {page}");
    }
    assert!(takes(SAM).await && takes(KIM).await);
    super::google::connect(&t, SAM, "sam").await;

    // An old tab removes the row they had before, which is nobody now.
    assert_ne!(sam, back);
    t.post_as(&format!("/settings/people/{sam}/remove"), &admin, "")
        .await;
    assert!(takes(SAM).await);
    assert_eq!(t.open("/contacts", &session).await.0, StatusCode::OK);
    assert!(fake.sent("/revoke").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signing_out_everywhere_ends_links_not_used_yet() {
    let (t, _) = setup_built_in(false).await;
    let admin = admin_session(&t).await;
    let (id, ada) = t.joins(&admin, "ada@example.com", "member").await;
    let link = sign_in_link(&t, id).await;
    t.post_as(&format!("/settings/people/{id}/sign-out"), &admin, "")
        .await;
    assert_eq!(t.open("/contacts", &ada).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.get(path_of(&link), None).await.0, StatusCode::NOT_FOUND);
    // It still counts towards the hour's links.
    assert_eq!(
        t.tally("SELECT count(*) FROM sign_in_links WHERE setup = 0")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_back_in_by_email_ends_the_setup_link() {
    let (t, _) = setup_built_in(false).await;
    let setup = setup_link(&t, "boss@example.com").await;
    let id = t.person_id("boss@example.com").await;
    t.follow(&sign_in_link(&t, id).await).await;
    assert_eq!(t.get(path_of(&setup), None).await.0, StatusCode::NOT_FOUND);
    assert!(matches!(
        start(&t, "boss@example.com").await,
        Start::Nothing
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_ends_when_the_admin_who_gave_it_is_removed_or_demoted() {
    use super::oauth::{
        REDIRECT, VERIFIER, auth_fields, challenge, client, encode, location_fields, token_answer,
    };
    let (t, _) = setup_built_in(false).await;
    let boss = admin_session(&t).await;
    let (id, ada) = t.joins(&boss, "ada@example.com", "admin").await;
    let tool = client(&t).await;
    for (path, form) in [
        (format!("/settings/people/{id}"), "role=member"),
        (format!("/settings/people/{id}/remove"), ""),
    ] {
        t.post_as(&format!("/settings/people/{id}"), &boss, "role=admin")
            .await;
        let challenge = challenge();
        let mut fields = auth_fields(&tool, REDIRECT, &challenge);
        fields.extend([("access", "change"), ("decision", "approve")]);
        let (status, h, page) = t.post_as("/oauth/authorize", &ada, &encode(&fields)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let code = location_fields(&h)["code"].clone();
        t.post_as(&path, &boss, form).await;
        let (status, _, out) = token_answer(&t, &tool, &code, VERIFIER).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {out}");
        assert_eq!(out["error"], "invalid_grant");
    }
    assert_eq!(t.tally("SELECT count(*) FROM api_keys").await, 0);
}

impl T {
    /// Every table but the one that says when each person was last here.
    async fn unread(&self) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
        let mut all = self.everything().await;
        all.remove("staff");
        all
    }
}

/// Every route there is, asked as every kind of caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_asks_who_is_calling() {
    let (t, _) = setup_built_in(true).await;
    let admin = admin_session(&t).await;
    let (_, member) = t.joins(&admin, "ada@example.com", "member").await;
    let (_, viewer) = t.joins(&admin, "vic@example.com", "viewer").await;
    let (key, _) = t.key("Zed", true, true).await;
    let bearer = format!("Bearer {key}");
    // Something real behind the number 1 wherever that is quick to make.
    t.form_at("Contact us").await;
    for (path, form) in [
        ("/contacts", "first_name=Bo&email=bo%40example.com"),
        ("/contacts/1/tasks", "title=Call"),
        ("/contacts/1/notes", "body=Hello"),
        ("/workflows", ""),
        ("/pipeline/deals", "title=Roof&contact_id=1&stage_id=1"),
    ] {
        let (status, _, page) = t.post_as(path, &admin, form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}: {page}");
    }
    // Whatever the forms ask for, so that no answer below is only about a missing field.
    let form = "email=x%40example.com&role=admin&title=X&body=X&name=X&channel=email&tag=x\
        &first_name=X&theme=dark&back=%2Ftoday&phone=%2B12025550123&time_zone=Etc%2FUTC&person=1\
        &import=x&choice=x&contact=1&after=0&through=0&stage_id=1&action=add&consent=email&node=x\
        &names=X&note=0&done=true";
    let mut others: Vec<String> = Vec::new();
    for path in super::public::routes() {
        if highwest::auth::need_for(&path) == highwest::auth::Need::Nothing
            || sign_in::public(&path)
            || ["/_test/panic", "/sign-out"].contains(&path.as_str())
        {
            continue;
        }
        if highwest::auth::need_for(&path) == highwest::auth::Need::Key {
            let status = t.open(&path, &admin).await.0;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "a session: {path}");
            continue;
        }
        for method in ["GET", "POST"] {
            let kind = ("content-type", "application/x-www-form-urlencoded");
            let auth = [("authorization", bearer.as_str()), kind, ("origin", ISS)];
            let (status, _, _) = t.raw(method, &path, &auth, form).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "a key: {method} {path}");
        }
        let before = t.unread().await;
        for origin in ["https://evil.example", "null", ""] {
            let headers = [
                ("cookie", admin.as_str()),
                ("content-type", "application/x-www-form-urlencoded"),
                ("origin", origin),
            ];
            let (status, _, _) = t.raw("POST", &path, &headers, form).await;
            let want = if path.starts_with("/_bw/") {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(status, want, "from {origin:?}: {path}");
        }
        // A page of the admin's, and any change by a viewer, is refused before all else.
        let admins = path.starts_with("/settings") || path.starts_with("/setup");
        for (who, cookie, method, refused) in [
            ("viewer", &viewer, "GET", admins),
            ("member", &member, "GET", admins),
            ("viewer", &viewer, "POST", true),
            ("member", &member, "POST", admins),
        ] {
            if !refused {
                continue;
            }
            let form = (method == "POST").then_some(form);
            let (status, _, _) = t.send(request(method, &path, Some(cookie), form)).await;
            if ![StatusCode::FORBIDDEN, StatusCode::METHOD_NOT_ALLOWED].contains(&status) {
                let status = status.as_u16();
                let platform = path.starts_with("/_bw/") && status == 401;
                if !platform {
                    others.push(format!("{who} {method} {path} {status}"));
                }
            }
        }
        assert!(t.unread().await == before, "{path} changed something");
    }
    assert_eq!(
        others,
        [
            // Cx Agent's settings are there for anyone to read.
            "viewer GET /settings/cx 200",
            "member GET /settings/cx 200",
            // A file, which this isn't.
            "viewer POST /settings/move/workflows 400",
            "member POST /settings/move/workflows 400",
            "viewer POST /settings/import-export/preview 400",
            "member POST /settings/import-export/preview 400",
            "viewer POST /settings/import-export/setup/preview 400",
            "member POST /settings/import-export/setup/preview 400",
            // Their own calendar connection, and their own browser's colours.
            "viewer POST /calendar/google/disconnect 303",
            "viewer POST /theme 303",
            // Told to reload, whoever they are.
            "viewer POST /workflows/1/draft 409",
            "viewer POST /workflows/1/condition 409",
            "viewer POST /workflows/1/delete-step 409",
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_someone_says_how_many_keys_they_made_still_work() {
    let (t, _) = setup_built_in(false).await;
    let admin = admin_session(&t).await;
    for who in ["ada", "bo"] {
        t.post_as(
            "/settings/people",
            &admin,
            &format!("email={who}%40example.com&role=admin"),
        )
        .await;
    }
    let (_, first) = t.key_by("ada@example.com", "One", true, false).await;
    t.key_by("ada@example.com", "Two", true, false).await;
    let link = "<a href=\"/settings/apps#keys\">See keys</a>";
    let before = "2 API keys they made keep working after removal, until revoked. ";
    let page = t.open("/settings/people", &admin).await.2;
    // In Ada's row alone.
    assert_eq!(
        page.matches(&format!("{before}{link}")).count(),
        1,
        "{page}"
    );
    assert_eq!(page.matches(link).count(), 1, "{page}");
    assert!(
        t.open("/settings/apps", &admin)
            .await
            .2
            .contains("id=\"keys\"")
    );

    let id = t.person_id("ada@example.com").await;
    let bo = t.person_id("bo@example.com").await;
    let remove = async |id: i64| {
        let (_, h, _) = t
            .post_as(&format!("/settings/people/{id}/remove"), &admin, "")
            .await;
        let to = h[header::LOCATION].to_str().unwrap().to_owned();
        t.open(&to, &admin).await.2
    };
    let still = format!("2 API keys they made keep working until revoked. {link}");
    assert!(remove(id).await.contains(&still));
    // Pressed again from an older tab, it says the same.
    assert!(remove(id).await.contains(&still));
    let page = remove(bo).await;
    assert!(page.contains("Removed.") && !page.contains(link), "{page}");

    // Only working keys count.
    t.sql(&format!(
        "UPDATE api_keys SET revoked_at = 1, revoked_why = 'person' WHERE id = '{first}'"
    ))
    .await;
    let page = remove(id).await;
    assert!(
        page.contains("1 API key they made keeps working until revoked."),
        "{page}"
    );
}
