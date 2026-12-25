//! Photos in texts, in and out. The providers are the local fakes; their file hosts are names
//! only these tests' resolver knows.

use super::public::from;
use super::reply::filled;
use super::texts::{
    ADA_PHONE, TextFake, hold_telnyx, hold_twilio, telnyx_event, telnyx_in, text_setup, twilio_in,
};
use super::*;
use axum::http::Method;
use axum::response::IntoResponse;

const JPEG: &[u8] = b"\xff\xd8\xff\xe0 a made up picture";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n a made up picture";

type Asked = Arc<Mutex<Vec<(String, bool)>>>;

/// A file host at `name` that answers every path with these bytes. Returns what it was asked,
/// and whether with a key.
async fn host(name: &str, ip: &'static str, bytes: Vec<u8>) -> Asked {
    let asked = Asked::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    DNS.name(name, &[&[ip]]);
    DNS.at(ip, l.local_addr().unwrap());
    let seen = asked.clone();
    let router = Router::new().fallback(move |req: Request<Body>| {
        let keyed = req.headers().contains_key(header::AUTHORIZATION);
        seen.lock().unwrap().push((req.uri().to_string(), keyed));
        let bytes = bytes.clone();
        async move { ([(header::CONTENT_TYPE, "image/svg+xml")], bytes).into_response() }
    });
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    asked
}

/// A text in through Twilio with these files, as its webhook names them.
async fn twilio_text(t: &T, sid: &str, words: &str, files: &[(String, &str)]) {
    let key = t.text_key().await;
    let mut params = twilio_in(ADA_PHONE, words, sid);
    params.push(("NumMedia", files.len().to_string()));
    for (i, (url, kind)) in files.iter().enumerate() {
        params.push((["MediaUrl0", "MediaUrl1"][i], url.clone()));
        params.push((
            ["MediaContentType0", "MediaContentType1"][i],
            (*kind).into(),
        ));
    }
    let mut w = Strangers::new();
    hold_twilio(&mut w, &key, highwest::now_ms(), &params, None);
    w.arrive(t).await;
}

async fn telnyx_text(t: &T, id: &str, media: Value) {
    let key = t.text_key().await;
    let at = highwest::now_ms();
    let mut payload = telnyx_in(ADA_PHONE, "", id);
    payload["media"] = media;
    let body = telnyx_event("message.received", at, payload, &format!("e-{id}"));
    let mut w = Strangers::new();
    hold_telnyx(&mut w, &key, at, &body, at / 1000, true);
    w.arrive(t).await;
}

impl T {
    async fn fetch_photos(&self, after: i64) -> usize {
        highwest::photos::pass(&self.state, highwest::now_ms() + after)
            .await
            .unwrap()
    }

    /// Every photo as "state why size".
    async fn photos(&self) -> Vec<String> {
        self.db
            .call(|c| {
                c.prepare("SELECT state || ' ' || coalesce(error, '-') || ' ' || size FROM photos ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .await
            .unwrap()
    }

    async fn bytes_of(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        let body = to_bytes(body, 8 << 20).await.unwrap();
        (parts.status, parts.headers, body.to_vec())
    }

    async fn photo(
        &self,
        contact: i64,
        photo: i64,
        role: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::get(format!("/conversations/{contact}/photos/{photo}"));
        if let Some(role) = role {
            req = req.header("x-tent-identity", self.person(role));
        }
        self.bytes_of(req.body(Body::empty()).unwrap()).await
    }

    /// Posts the reply box's "Add photo" with these fields and, last, the file.
    async fn choose(
        &self,
        role: &str,
        contact: i64,
        fields: &[(&str, &str)],
        file: Option<&[u8]>,
    ) -> (StatusCode, String) {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!(
                    "--XX\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        if let Some(file) = file {
            body.extend_from_slice(b"--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"<b>.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n");
            body.extend_from_slice(file);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--XX--\r\n");
        let req = Request::post(format!("/conversations/{contact}/photo"))
            .header("x-tent-identity", self.person(role))
            .header(header::ORIGIN, ISS)
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=XX")
            .body(Body::from(body))
            .unwrap();
        let (status, _, page) = self.send(req).await;
        (status, page)
    }
}

/// The photo the reply box on a page holds.
fn held(page: &str) -> String {
    let rest = page.split("name=\"photo\" value=\"").nth(1);
    let rest = rest.unwrap_or_else(|| panic!("no photo in the box: {page}"));
    rest[..rest.find('"').unwrap()].to_owned()
}

/// The address the provider was given for the photo of the `i`th text sent.
fn media_url(fake: &TextFake, i: usize) -> String {
    let m = fake.sends()[i]["msg"].clone();
    let url = m["MediaUrl"].as_str().or(m["media_urls"][0].as_str());
    url.unwrap_or_else(|| panic!("no photo went: {m}"))
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_in_a_text_shows_in_the_conversation() {
    let (t, fake) = text_setup("twilio").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    // Larger than one piece of it is read at a time.
    let big = [JPEG, &vec![7; 200_000]].concat();
    let on = host("mms-a.twiliocdn.com", "93.184.216.41", big.clone()).await;
    let file = "/Messages/MM1/Media/ME1";
    fake.file(file, 307, "https://mms-a.twiliocdn.com/x/y?sig=1", b"");
    fake.file("/Messages/MM1/Media/ME2", 200, "", PNG);
    let files = [
        (fake.file_url(file), "image/jpeg"),
        (fake.file_url("/Messages/MM1/Media/ME2"), "image/png"),
    ];
    twilio_text(&t, "MM1", "", &files).await;
    let page = t.thread("member", ada).await;
    assert!(page.contains("Getting the photo") && page.contains("Sent a picture"));
    // The scheduler takes the text in, so it is the one to say a photo waits.
    let told = t.state.after_tick();
    assert!(told.iter().any(|n| Arc::ptr_eq(n, &t.state.hooks.photos)));
    let wake =
        t.db.call(|c| engine::next_wake(c, highwest::now_ms()))
            .await
            .unwrap();
    assert!(
        wake.is_some_and(|at| at <= highwest::now_ms()),
        "a photo waiting keeps HighWest up"
    );

    assert_eq!(t.fetch_photos(0).await, 2);
    assert_eq!(
        t.photos().await,
        [
            format!("kept - {}", big.len()),
            format!("kept - {}", PNG.len())
        ]
    );
    // The account's key went to Twilio and not to where Twilio sent HighWest on to.
    assert_eq!(*on.lock().unwrap(), [("/x/y?sig=1".to_owned(), false)]);
    let page = t.thread("viewer", ada).await;
    assert!(
        page.contains(&format!("src=\"/conversations/{ada}/photos/1\"")),
        "{page}"
    );
    // The photo says it better than HighWest's own words.
    assert!(
        !page.contains("<div class=\"note-body conv-body\">Sent a picture"),
        "{page}"
    );

    let (status, h, bytes) = t.photo(ada, 1, Some("viewer")).await;
    assert_eq!((status, bytes), (StatusCode::OK, big));
    assert_eq!(
        h[header::CONTENT_TYPE],
        "image/jpeg",
        "what the bytes say, not the host"
    );
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert!(
        h[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("sandbox")
    );
    assert!(
        h[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .starts_with("private")
    );
    // Signed out, and on another contact's address, there is no photo.
    assert_eq!(t.photo(ada, 1, None).await.0, StatusCode::UNAUTHORIZED);
    let bo = t.texter("bo@example.com", "Bo", "+14155550124", true).await;
    assert_eq!(t.photo(bo, 1, Some("admin")).await.0, StatusCode::NOT_FOUND);

    // They go with the contact.
    let (status, _) = t
        .page_post(&format!("/contacts/{ada}/delete"), "admin", "name=Ada")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.photos().await, Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telnyx_photos_are_fetched_from_telnyx_and_nowhere_else() {
    let (t, _) = text_setup("telnyx").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let good = host("media-b.telnyx.com", "93.184.216.42", PNG.to_vec()).await;
    let evil = host("telnyx.com.evil.example", "93.184.216.43", PNG.to_vec()).await;
    let inside = host("inside.telnyx.com", "10.0.0.7", PNG.to_vec()).await;
    let one = |url: &str| json!({ "url": url, "content_type": "image/png" });
    let media = json!([
        one("https://media-b.telnyx.com/1"),
        one("https://telnyx.com.evil.example/1"),
        one("http://media-b.telnyx.com/1"),
        one("https://127.0.0.1/1"),
        one("https://inside.telnyx.com/1"),
        { "url": "https://media-b.telnyx.com/v", "content_type": "video/mp4" },
    ]);
    telnyx_text(&t, "tx1", media).await;
    t.fetch_photos(0).await;
    let kept = format!("kept - {}", PNG.len());
    // A private address behind Telnyx's own name is asked again later, never connected to.
    let lost = "failed unavailable 0";
    assert_eq!(
        t.photos().await,
        [&kept, lost, lost, lost, "waiting - 0", "failed not_photo 0"]
    );
    assert_eq!(
        *good.lock().unwrap(),
        [("/1".to_owned(), false)],
        "no key goes with it"
    );
    assert!(evil.lock().unwrap().is_empty() && inside.lock().unwrap().is_empty());
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("couldn&#39;t get this photo") || page.contains("couldn't get this photo"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_no_photo_or_too_much_is_not_kept_and_says_why() {
    let (t, fake) = text_setup("twilio").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let send = async |n: usize, url: String| {
        twilio_text(&t, &format!("MM{n}"), "", &[(url, "image/png")]).await;
        t.fetch_photos(0).await;
        t.photos().await.pop().unwrap()
    };
    let path = |n: usize| format!("/Messages/MM{n}/Media/ME1");
    fake.file(
        &path(1),
        200,
        "",
        b"<svg xmlns='http://www.w3.org/2000/svg' onload='x()'/>",
    );
    assert_eq!(send(1, fake.file_url(&path(1))).await, "failed not_photo 0");
    fake.file(&path(2), 200, "", &[JPEG, &vec![0; 5 << 20]].concat());
    assert_eq!(send(2, fake.file_url(&path(2))).await, "failed too_big 0");
    // The key never goes to another account's address, or past the file it is for.
    let calls = fake.calls().len();
    for (n, url) in [
        (3, fake.file_url("/IncomingPhoneNumbers.json")),
        (
            4,
            fake.file_url("/Messages/../IncomingPhoneNumbers/Media/PN1"),
        ),
        (5, "https://evil.example/Media/ME1".to_owned()),
    ] {
        assert_eq!(send(n, url).await, "failed unavailable 0", "{n}");
    }
    assert_eq!(fake.calls().len(), calls);
    // Sent on to somewhere that is not Twilio's.
    fake.file(&path(6), 307, "https://evil.example/x", b"");
    assert_eq!(
        send(6, fake.file_url(&path(6))).await,
        "failed unavailable 0"
    );
    // One that is gone is not asked for again.
    fake.file(&path(9), 404, "", b"");
    assert_eq!(
        send(9, fake.file_url(&path(9))).await,
        "failed unavailable 0"
    );
    // An error is tried again, for days, and then given up.
    fake.file(&path(7), 500, "", b"");
    assert_eq!(send(7, fake.file_url(&path(7))).await, "waiting - 0");
    let mut tries = 0;
    while t.photos().await.last().unwrap() == "waiting - 0" {
        tries += 1;
        assert_eq!(t.fetch_photos(tries * 5 * 86_400_000).await, 1);
    }
    assert_eq!(tries, 6);
    assert_eq!(t.photos().await.last().unwrap(), "failed unavailable 0");
    // Full: nothing more is taken in or sent, and what is there stays.
    t.sql("INSERT INTO photos (contact_id, state, created_at, size) VALUES (1, 'kept', 9e15, 500 << 20)")
        .await;
    fake.file(&path(8), 200, "", PNG);
    twilio_text(&t, "MM8", "", &[(fake.file_url(&path(8)), "image/png")]).await;
    t.fetch_photos(0).await;
    assert_eq!(t.photos().await.last().unwrap(), "failed full 0");
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("Photo storage is full, so this photo wasn"),
        "{page}"
    );
    let (status, page) = t
        .choose("member", ada, &[("channel", "text")], Some(PNG))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Photo storage is full, so no photo can be sent."),
        "{page}"
    );
}

/// Someone unknown can send photos too: nothing of theirs is fetched until a person adds them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_strangers_photo_waits_until_they_are_added_and_a_days_worth_has_an_end() {
    let (t, fake) = text_setup("twilio").await;
    let path = "/Messages/MM1/Media/ME1";
    fake.file(path, 200, "", PNG);
    twilio_text(&t, "MM1", "", &[(fake.file_url(path), "image/png")]).await;
    assert_eq!(t.fetch_photos(0).await, 0);
    assert_eq!(t.photos().await, ["waiting - 0"]);
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    t.sql(&format!("UPDATE messages SET contact_id = {ada}"))
        .await;
    assert_eq!(t.fetch_photos(0).await, 1);
    assert_eq!(t.photos().await, [format!("kept - {}", PNG.len())]);
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 49)
         INSERT INTO photos (message_id, state, created_at) SELECT 1, 'kept', {} FROM n",
        highwest::now_ms()
    ))
    .await;
    twilio_text(&t, "MM2", "", &[(fake.file_url(path), "image/png")]).await;
    assert_eq!(t.fetch_photos(0).await, 0);
    assert_eq!(t.photos().await.last().unwrap(), "failed too_many 0");
}

/// Twilio's own list of texts only counts their files: which they are is asked per text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_only_twilios_list_knows_of_is_fetched_too() {
    let (t, fake) = text_setup("twilio").await;
    let now = highwest::now_ms();
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    fake.list_photo(ADA_PHONE, now + 1_000);
    let list = json!({ "media_list": [{ "sid": "ME9", "content_type": "image/png" }] });
    fake.file(
        "/Messages/SMlisted/Media.json",
        200,
        "",
        list.to_string().as_bytes(),
    );
    fake.file("/Messages/SMlisted/Media/ME9", 200, "", PNG);
    t.sql("UPDATE inbox_state SET texts_caught_up_at = NULL")
        .await;
    assert!(highwest::send::catch_up(&t.state, now).await.unwrap());
    assert_eq!(t.fetch_photos(0).await, 1);
    assert_eq!(t.photos().await, [format!("kept - {}", PNG.len())]);
}

async fn a_person_sends_a_photo(provider: &str) {
    let (t, fake) = text_setup(provider).await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    // Adding it sends nothing and keeps what was typed.
    let typed = [("channel", "text"), ("body", "Here is the <roof>")];
    let (status, page) = t.choose("member", ada, &typed, Some(JPEG)).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page.contains("Here is the &lt;roof&gt;</textarea>"),
        "{page}"
    );
    assert!(page.contains("Remove photo"));
    let photo = held(&page);
    assert_eq!(
        t.photo(ada, photo.parse().unwrap(), Some("member")).await.2,
        JPEG
    );
    assert_eq!(t.pass(highwest::now_ms()).await, 0);
    let pairs = filled(
        &page,
        &[
            ("body", "Here is the <roof>"),
            ("seen", "1"),
            ("photo", &photo),
        ],
    );
    let (status, to, page) = t.post_reply("member", ada, &pairs).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    // The same page sent again is the same text.
    let (_, again, _) = t.post_reply("member", ada, &pairs).await;
    assert_eq!(again, to);
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let m = fake.sends()[0]["msg"].clone();
    assert_eq!(
        m["Body"].as_str().or(m["text"].as_str()),
        Some("Here is the <roof>")
    );

    // The provider fetches it with no sign-in, for an hour.
    let url = media_url(&fake, 0);
    let path = url
        .strip_prefix(ISS)
        .expect("HighWest's own address")
        .to_owned();
    assert!(path.starts_with("/u/") && path.len() == 47, "{path}");
    let ask = |method: Method, path: &str| from("203.0.113.9", method, path, "text/plain", b"");
    let (status, h, bytes) = t.bytes_of(ask(Method::GET, &path)).await;
    assert_eq!((status, bytes.as_slice()), (StatusCode::OK, JPEG));
    assert_eq!(h[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(h[header::CONTENT_LENGTH], JPEG.len().to_string().as_str());
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let (status, _, _) = t.bytes_of(ask(Method::HEAD, &path)).await;
    assert_eq!(status, StatusCode::OK);
    // A guess finds nothing, and neither the link nor its photo is kept in a form that leads back.
    let mut guess = path.clone();
    guess.replace_range(3..5, "zz");
    assert_eq!(
        t.bytes_of(ask(Method::GET, &guess)).await.0,
        StatusCode::NOT_FOUND
    );
    let token = path[3..].to_owned();
    let plain: i64 =
        t.db.call(move |c| {
            c.query_row(
                "SELECT count(*) FROM photo_links WHERE CAST(hash AS TEXT) = ?1",
                [token],
                |r| r.get(0),
            )
        })
        .await
        .unwrap();
    assert_eq!(plain, 0, "only its hash is kept");
    t.sql("UPDATE photo_links SET until = until - 3600000")
        .await;
    assert_eq!(
        t.bytes_of(ask(Method::GET, &path)).await.0,
        StatusCode::NOT_FOUND,
        "an hour later"
    );

    // A photo alone goes with no words, and is called what it is in the lists.
    let (_, page) = t
        .choose("member", ada, &[("channel", "text")], Some(PNG))
        .await;
    let photo = held(&page);
    let pairs = filled(&page, &[("body", ""), ("seen", "1"), ("photo", &photo)]);
    let (status, _, page) = t.post_reply("member", ada, &pairs).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let m = fake.sends()[1]["msg"].clone();
    assert_eq!(m["Body"].as_str().or(m["text"].as_str()).unwrap_or(""), "");
    media_url(&fake, 1);
    let (_, _, list) = t.get("/conversations", Some(&t.person("member"))).await;
    assert!(list.contains("Sent a picture"), "{list}");
}

/// A photo taken out of the reply box and another chosen: the browser that kept the first is
/// never told it already has the second, so it never shows one photo while another goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_chosen_again_is_never_the_one_taken_out() {
    let (t, _) = text_setup("twilio").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let (_, page) = t
        .choose("member", ada, &[("channel", "text")], Some(JPEG))
        .await;
    let first = held(&page);
    let (_, h, _) = t.photo(ada, first.parse().unwrap(), Some("member")).await;
    let tag = h[header::ETAG].clone();
    let out = [
        ("channel", "text"),
        ("photo", first.as_str()),
        ("drop", "1"),
    ];
    t.choose("member", ada, &out, None).await;
    let (_, page) = t
        .choose("member", ada, &[("channel", "text")], Some(PNG))
        .await;
    let second = held(&page);
    let req = Request::get(format!("/conversations/{ada}/photos/{second}"))
        .header("x-tent-identity", t.person("member"))
        .header(header::IF_NONE_MATCH, tag)
        .body(Body::empty())
        .unwrap();
    let (status, _, bytes) = t.bytes_of(req).await;
    assert_eq!((status, bytes.as_slice()), (StatusCode::OK, PNG));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_sends_a_photo_through_twilio() {
    a_person_sends_a_photo("twilio").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_sends_a_photo_through_telnyx() {
    a_person_sends_a_photo("telnyx").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_that_cant_go_says_why_and_the_words_stay() {
    let (t, _) = text_setup("twilio").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let bo = t.texter("bo@example.com", "Bo", "+14155550124", true).await;
    let typed = [("channel", "text"), ("body", "My words")];
    let webp = b"RIFF\0\0\0\0WEBPVP8 ";
    for (file, why) in [
        (None, "Choose a photo first."),
        (Some(&b""[..]), "Choose a photo first."),
        (Some(b"<svg/>"), "Choose a JPEG, PNG or GIF photo."),
        (Some(webp), "Choose a JPEG, PNG or GIF photo."),
        (
            Some(&[JPEG, &vec![0; 2 << 20]].concat()),
            "That photo is over 1 MB.",
        ),
    ] {
        let (status, page) = t.choose("member", ada, &typed, file).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
        assert!(
            page.contains(why) && page.contains("My words</textarea>"),
            "{why}: {page}"
        );
    }
    assert_eq!(
        t.choose("viewer", ada, &typed, Some(PNG)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.photos().await, Vec::<String>::new());

    let (_, page) = t.choose("member", ada, &typed, Some(PNG)).await;
    let photo = held(&page);
    // It belongs to this conversation only.
    let other = t.thread("member", bo).await;
    let pairs = filled(&other, &[("body", "Hi"), ("seen", "1"), ("photo", &photo)]);
    let (status, _, page) = t.post_reply("member", bo, &pairs).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("The photo is gone. Add it again."), "{page}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE direction = 'out'")
            .await,
        0
    );
    // Taken out again, it is gone.
    let drop = [
        ("channel", "text"),
        ("body", "My words"),
        ("photo", &photo),
        ("drop", "1"),
    ];
    let (status, page) = t.choose("member", ada, &drop, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("My words</textarea>") && !page.contains("Remove photo"),
        "{page}"
    );
    assert_eq!(t.photos().await, Vec::<String>::new());
    // One in a reply that never went is not kept for ever.
    t.choose("member", ada, &typed, Some(PNG)).await;
    t.fetch_photos(23 * 3_600_000).await;
    assert_eq!(t.photos().await.len(), 1);
    t.fetch_photos(25 * 3_600_000).await;
    assert_eq!(t.photos().await.len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_photo_the_provider_refused_goes_again_with_try_again() {
    let (t, fake) = text_setup("twilio").await;
    let ada = t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    fake.refuse_sends(json!({ "code": 11200 }));
    let (_, page) = t
        .choose("member", ada, &[("channel", "text")], Some(PNG))
        .await;
    let photo = held(&page);
    // Without the script the length is shown first, and the photo comes along.
    let (status, _, page) = t
        .post_reply(
            "member",
            ada,
            &filled(&page, &[("body", ""), ("seen", ""), ("photo", &photo)]),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("Send this text?") && held(&page) == photo,
        "{page}"
    );
    let pairs = filled(&page, &[("body", ""), ("photo", &photo)]);
    let (status, _, page) = t.post_reply("member", ada, &pairs).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    assert_eq!(t.outbox().await, ["failed - bad_photo"]);
    let page = t.thread("member", ada).await;
    assert!(page.contains("use the photo"), "{page}");

    fake.take_sends();
    let id = t.first_message().await;
    let (_, _, page) = t
        .get(
            &format!("/conversations/{ada}?retry={id}"),
            Some(&t.person("member")),
        )
        .await;
    assert!(!page.contains("Sent a picture</textarea>"), "{page}");
    let photo = held(&page);
    let pairs = filled(&page, &[("body", ""), ("seen", "1"), ("photo", &photo)]);
    let (status, _, page) = t.post_reply("member", ada, &pairs).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    media_url(&fake, 0);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE state = 'sent'")
            .await,
        1
    );
}
