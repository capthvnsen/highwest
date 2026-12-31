//! The three public paths as a stranger or a provider meets them: live, signed out, with
//! nothing in front.

use super::texts::{
    ADA_PHONE, hold_telnyx, hold_telnyx_call, hold_twilio, hold_twilio_call, hold_twilio_dial,
    sign_twilio, telnyx_call, telnyx_event, telnyx_in, text_setup, twilio_call, twilio_call_status,
    twilio_dial_result, twilio_in,
};
use super::*;
use axum::extract::ConnectInfo;
use axum::http::Method;
use highwest::inbox;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

const URLENCODED: &str = "application/x-www-form-urlencoded";
const TOKEN: &str = "tok_tok_tok_tok_tok_12";

/// A request as it reaches HighWest from `peer`, with no statement.
pub(super) fn from(
    peer: &str,
    method: Method,
    path: &str,
    kind: &str,
    body: &[u8],
) -> Request<Body> {
    let peer: SocketAddr = format!("{peer}:40000").parse().unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, kind)
        .body(Body::from(body.to_vec()))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

fn post(peer: &str, path: &str, body: &str) -> Request<Body> {
    from(peer, Method::POST, path, URLENCODED, body.as_bytes())
}

fn open(peer: &str, path: &str) -> Request<Body> {
    from(peer, Method::GET, path, "text/plain", b"")
}

/// A lined-up provider request, sent to the live path instead.
pub(super) fn live(v: &Value) -> Request<Body> {
    let class = if v["class"] == "call" { "c" } else { "h" };
    let mut path = format!("/{class}/{}", v["key"].as_str().unwrap());
    if let Some(query) = v["query"].as_str().filter(|q| !q.is_empty()) {
        path.push('?');
        path.push_str(query);
    }
    let body = base64::engine::general_purpose::STANDARD
        .decode(v["body"].as_str().unwrap())
        .unwrap();
    let mut req = Request::post(path).body(Body::from(body)).unwrap();
    for (name, value) in v["headers"].as_object().unwrap() {
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.as_str().unwrap().parse().unwrap(),
        );
    }
    req
}

fn visitor_claims(bucket: &str) -> Value {
    let n = now();
    json!({ "iss": ISS, "aud": AUD, "kind": "visitor", "bucket": bucket, "iat": n, "exp": n + 60 })
}

pub(super) fn visitor(t: &T, bucket: &str) -> String {
    sign(&t.key, head("bw-visitor+jwt"), visitor_claims(bucket))
}

pub(super) fn with(mut req: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    req.headers_mut().insert(name, value.parse().unwrap());
    req
}

async fn status(t: &T, req: Request<Body>) -> StatusCode {
    t.send(req).await.0
}

pub(super) async fn unsubscribe_token(t: &T) {
    t.sql(&format!(
        "INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES ('{TOKEN}', 'email', 'ada@example.com', 1)"
    ))
    .await;
}

const STOPS: &str =
    "SELECT count(*) FROM opt_outs WHERE address = 'ada@example.com' AND state = 'out'";
const APPLIED: &str = "SELECT count(*) FROM activity WHERE action = 'applied an unsubscribe'";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_out_visitor_sends_a_form_and_brings_no_rights_with_them() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let path = format!("/f/{key}");
    // Everything a signed-in browser or a forger might send along is ignored.
    let req = post(
        "203.0.113.1",
        &path,
        "name=Ada+Lane&email=ada%40example.com&owner=me",
    );
    let req = with(req, "x-tent-identity", &t.person("admin"));
    let req = with(req, "x-tent-email", "admin@example.com");
    let req = with(req, "x-tent-role", "admin");
    let req = with(req, "cookie", "hw_theme=dark; session=1");
    let req = with(req, "origin", "https://a-customer.example");
    let (code, h, page) = t.send(req).await;
    assert_eq!(code, StatusCode::OK, "{page}");
    assert!(page.contains("Thanks. Your answer was sent."), "{page}");
    let policy = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.starts_with("default-src 'none'; style-src 'sha256-"));
    // Without an icon the policy allows, Firefox asks for one and logs the refusal.
    assert!(policy.contains("img-src data:;") && page.contains(r#"rel="icon" href="data:,""#));
    assert!(!h.contains_key(header::SET_COOKIE) && !page.contains(&key));
    assert_eq!(
        t.sql_text("SELECT actor || ' ' || cause FROM events WHERE type = 'form_submitted'")
            .await,
        "form:1 form"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM staff").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);

    // The hidden field is thanked and keeps nothing.
    let bot = post("203.0.113.1", &path, "email=bot%40example.com&website=x");
    assert_eq!(status(&t, bot).await, StatusCode::OK);
    let json = from(
        "203.0.113.1",
        Method::POST,
        &path,
        "application/json",
        b"{}",
    );
    assert_eq!(status(&t, json).await, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        status(&t, open("203.0.113.1", &path)).await,
        StatusCode::METHOD_NOT_ALLOWED
    );
    let (code, _, page) = t
        .send(post(
            "203.0.113.1",
            "/f/NoSuchFormKey000000000",
            "email=a%40b.co",
        ))
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert!(
        page.contains("This form isn") && !page.contains("NoSuchForm"),
        "{page}"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
}

/// An opt-out an app added can be removed by an admin; the person's own click on the link makes
/// it theirs, and a repeat click then writes nothing as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitor_is_told_what_to_fix_and_an_off_form_says_so() {
    let t = setup().await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('business_name', 'Lane & Co')")
        .await;
    let (_, key) = t.form_at("Contact us").await;
    let (off, off_key) = t.form_at("Old form").await;
    t.edit_form(off, &[], None, false).await;
    let path = format!("/f/{key}");
    let refused = [
        (
            "name=Ada+Lane&email=not-an-email&message=Call+%3Cme%3E",
            "Check your email address.",
        ),
        (
            "name=Ada+Lane&message=Call+%3Cme%3E",
            "Type your email or phone, so they can reply.",
        ),
    ];
    for (body, problem) in refused {
        let (code, h, page) = t.send(post("203.0.113.1", &path, body)).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
        assert!(
            page.contains(problem) && page.contains("Lane &amp; Co"),
            "{page}"
        );
        // What they typed is kept, as text, and the form posts back where it came from.
        assert!(
            page.contains("value=\"Ada Lane\"") && page.contains("Call &lt;me&gt;</textarea>"),
            "{page}"
        );
        assert!(
            page.contains("<form method=\"post\" accept-charset=\"utf-8\">"),
            "{page}"
        );
        assert!(!page.contains(&key) && !page.contains("<script"), "{page}");
        assert!(
            h[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("form-action 'self'")
        );
    }
    assert!(
        t.send(post("203.0.113.1", &path, refused[0].0))
            .await
            .2
            .contains("value=\"not-an-email\"")
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM submissions").await, 0);

    // An off form keeps nothing and says it is off, not thanks.
    let (code, _, page) = t
        .send(post(
            "203.0.113.1",
            &format!("/f/{off_key}"),
            "email=a%40example.com",
        ))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{page}");
    assert!(
        page.contains("This form isn") && page.contains("taking answers right now."),
        "{page}"
    );
    assert!(!page.contains("Thanks") && !page.contains(&off_key));
    assert_eq!(t.sql_i64("SELECT count(*) FROM submissions").await, 0);

    // A bot still learns nothing: the hidden field is thanked, like a real answer.
    for body in [
        "website=x",
        "website=x&email=not-an-email",
        "email=ada%40example.com",
    ] {
        let (code, _, page) = t.send(post("203.0.113.1", &path, body)).await;
        assert_eq!(code, StatusCode::OK, "{body}: {page}");
        assert!(
            page.contains("<p>Lane &amp; Co</p><h1>Thanks. Your answer was sent.</h1>"),
            "{page}"
        );
    }
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(outcome) FROM (SELECT outcome FROM submissions ORDER BY id)"
        )
        .await,
        "spam,spam,created"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_on_the_link_takes_over_an_opt_out_an_app_added() {
    let t = setup().await;
    unsubscribe_token(&t).await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    let (key, _) = t.key("Zapier", true, false).await;
    let added = t
        .v1(
            &key,
            "add_opt_out",
            json!({ "contactId": ada, "channel": "email" }),
        )
        .await;
    assert_eq!(added.0, StatusCode::CREATED, "{}", added.1);
    let row = "SELECT source || ' ' || coalesce(note LIKE 'agent:%', 0) FROM opt_outs";
    assert_eq!(t.sql_text(row).await, "staff 1");
    let click = || {
        post(
            "203.0.113.1",
            &format!("/u/{TOKEN}"),
            "List-Unsubscribe=One-Click",
        )
    };
    assert_eq!(status(&t, click()).await, StatusCode::OK);
    assert_eq!(t.sql_text(row).await, "unsubscribe 0");
    assert_eq!(status(&t, click()).await, StatusCode::OK);
    assert_eq!(t.sql_i64(APPLIED).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsubscribe_link_works_signed_out_and_a_repeat_writes_nothing() {
    let t = setup().await;
    unsubscribe_token(&t).await;
    let path = format!("/u/{TOKEN}");
    for method in [Method::GET, Method::HEAD] {
        let (code, _, page) = t
            .send(from("203.0.113.1", method, &path, "text/plain", b""))
            .await;
        assert_eq!(code, StatusCode::OK);
        assert!(!page.contains(TOKEN), "{page}");
    }
    let (_, _, page) = t.send(open("203.0.113.1", &path)).await;
    assert!(
        page.contains("<form method=\"post\"><button type=\"submit\">Unsubscribe</button></form>"),
        "{page}"
    );
    assert_eq!(
        t.sql_i64(STOPS).await,
        0,
        "a scanner opening the link changes nothing"
    );

    let sent = t.state.outbox.clone();
    let click = || post("203.0.113.1", &path, "List-Unsubscribe=One-Click");
    let (code, _, page) = t.send(click()).await;
    assert_eq!(code, StatusCode::OK);
    assert!(
        page.contains("unsubscribed") && !page.contains(TOKEN),
        "{page}"
    );
    assert_eq!(t.sql_i64(STOPS).await, 1);
    // The sender hears of it at once.
    tokio::time::timeout(Duration::from_secs(5), sent.notified())
        .await
        .expect("the sender was not told");
    for _ in 0..3 {
        assert_eq!(status(&t, click()).await, StatusCode::OK);
    }
    assert_eq!(t.sql_i64(APPLIED).await, 1);

    let (code, _, page) = t.send(post("203.0.113.1", "/u/NoSuchToken", "")).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert!(
        page.contains("This link doesn") && !page.contains("NoSuchToken"),
        "{page}"
    );
    let put = from("203.0.113.1", Method::PUT, &path, "text/plain", b"");
    assert_eq!(status(&t, put).await, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_webhook_is_applied_live_once_and_only_for_highwests_own_address() {
    let (t, _fake) = text_setup("twilio").await;
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let key = t.text_key().await;
    let at = highwest::now_ms();
    let mut w = Strangers::new();
    // Rightly signed, for another address.
    let stop = twilio_in(ADA_PHONE, "STOP", "SMlive");
    let pairs: Vec<(&str, &str)> = stop.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let elsewhere = sign_twilio(&format!("https://elsewhere.example/h/{key}"), &pairs);
    hold_twilio(&mut w, &key, at, &stop, Some(&elsewhere));
    assert_eq!(status(&t, live(&w.held[0])).await, StatusCode::FORBIDDEN);
    assert_eq!(t.opt_state(ADA_PHONE).await, "none");

    w.held.clear();
    hold_twilio(&mut w, &key, at, &stop, None);
    for _ in 0..2 {
        let (code, h, body) = t.send(live(&w.held[0])).await;
        assert_eq!((code, body.as_str()), (StatusCode::OK, "<Response/>"));
        assert_eq!(h[header::CONTENT_TYPE], "text/xml; charset=utf-8");
    }
    assert_eq!(t.opt_state(ADA_PHONE).await, "out");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE direction = 'in'")
            .await,
        1,
        "the replay was dropped"
    );

    let gone = post("203.0.113.1", "/h/NoSuchConnectionKey000", "a=b");
    assert_eq!(status(&t, gone).await, StatusCode::NOT_FOUND);
    let path = format!("/h/{key}");
    assert_eq!(
        status(&t, open("203.0.113.1", &path)).await,
        StatusCode::METHOD_NOT_ALLOWED
    );
    // A key that no longer opens: the provider is told to try again.
    t.sql("UPDATE connections SET secret_sealed = x'00' WHERE channel = 'text'")
        .await;
    let (code, h, _) = t.send(live(&w.held[0])).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert!(h.contains_key(header::RETRY_AFTER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarding_answers_with_escaped_dial_twiml_and_dial_results_count_once() {
    let (t, _fake) = text_setup("twilio").await;
    t.forward_calls("+14155550188", "17").await;
    let workflow = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "call_missed" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "missed-back", "next": null } } }),
        )
        .await;
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let key = t.text_key().await;
    let at = highwest::now_ms();
    let mut w = Strangers::new();
    let item = |w: &Strangers, id: &str| {
        live(
            w.held
                .iter()
                .find(|item| item["id"] == id)
                .expect("the held post"),
        )
    };
    let missed_count = "SELECT count(*) FROM events WHERE type = 'call_missed'";

    // The voice request itself is not a miss while forwarding is on. A caller id that is not
    // a phone number is left out rather than put in the Dial answer.
    let odd_caller = "+14155550155\"&<>";
    let voice = hold_twilio_call(&mut w, &key, at, &twilio_call(odd_caller, "CAvoice"), None);
    let (code, h, body) = t.send(item(&w, &voice)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(h[header::CONTENT_TYPE], "text/xml; charset=utf-8");
    assert_eq!(
        body,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><Response><Dial timeout="17" action="{ISS}/c/{key}?dial=1" method="POST">+14155550188</Dial></Response>"#
        )
    );
    assert!(!body.contains("record"));
    let plain = hold_twilio_call(&mut w, &key, at, &twilio_call(ADA_PHONE, "CAplain"), None);
    let (_, _, body) = t.send(item(&w, &plain)).await;
    assert!(
        body.contains(&format!(r#"callerId="{ADA_PHONE}""#)),
        "{body}"
    );
    assert_eq!(t.sql_i64(missed_count).await, 0);

    // A no-answer dial result is the one miss for the parent call. The caller is told a text
    // is coming only because this contact consented and a call_missed workflow is on.
    let dial = hold_twilio_dial(
        &mut w,
        &key,
        at,
        &twilio_dial_result(ADA_PHONE, "CAmiss", "no-answer"),
        None,
    );
    let (code, _, body) = t.send(item(&w, &dial)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><Say>Sorry, nobody could take your call. We&apos;ll text you shortly.</Say><Hangup/></Response>"#
    );
    assert_eq!(t.sql_i64(missed_count).await, 1);
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {workflow}"
        ))
        .await,
        1
    );

    // Twilio's retry is answered the same way but records nothing again, and the parent call's
    // status callback using the same CallSid cannot count it a second time either.
    let (code, _, retry) = t.send(item(&w, &dial)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(retry, body);
    let status_same = hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAmiss", "busy"),
        None,
    );
    let (code, _, status_body) = t.send(item(&w, &status_same)).await;
    assert_eq!(
        (code, status_body.as_str()),
        (StatusCode::OK, "<Response/>")
    );
    assert_eq!(t.sql_i64(missed_count).await, 1);

    // In the opposite order the same once-only key still leaves one miss.
    let reverse_status = hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAreverse", "no-answer"),
        None,
    );
    assert_eq!(t.send(item(&w, &reverse_status)).await.0, StatusCode::OK);
    assert_eq!(t.sql_i64(missed_count).await, 2);
    let reverse_dial = hold_twilio_dial(
        &mut w,
        &key,
        at,
        &twilio_dial_result(ADA_PHONE, "CAreverse", "busy"),
        None,
    );
    assert_eq!(t.send(item(&w, &reverse_dial)).await.0, StatusCode::OK);
    assert_eq!(t.sql_i64(missed_count).await, 2);

    // Completed is not a miss. A bad signature over the dial address is refused; the good one
    // above was signed over the full URL including ?dial=1.
    let completed = hold_twilio_dial(
        &mut w,
        &key,
        at,
        &twilio_dial_result(ADA_PHONE, "CAcompleted", "completed"),
        None,
    );
    let (code, _, completed_body) = t.send(item(&w, &completed)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        completed_body,
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><Hangup/></Response>"#
    );
    let bad = hold_twilio_dial(
        &mut w,
        &key,
        at,
        &twilio_dial_result(ADA_PHONE, "CAbad", "no-answer"),
        Some("bm90IHRoZSBzaWduYXR1cmU="),
    );
    assert_eq!(t.send(item(&w, &bad)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(t.sql_i64(missed_count).await, 2);

    // Without consent, even with the workflow on, the caller is not promised a text.
    let stranger = "+14155550166";
    let no_consent = hold_twilio_dial(
        &mut w,
        &key,
        at,
        &twilio_dial_result(stranger, "CAstranger", "failed"),
        None,
    );
    let (code, _, body) = t.send(item(&w, &no_consent)).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        body,
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><Say>Sorry, nobody could take your call.</Say><Hangup/></Response>"#
    );
    assert_eq!(t.sql_i64(missed_count).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_incoming_call_is_recorded_and_rejected_in_each_providers_way() {
    let (t, _fake) = text_setup("twilio").await;
    let key = t.text_key().await;
    let at = highwest::now_ms();
    let mut w = Strangers::new();
    hold_twilio_call(&mut w, &key, at, &twilio_call(ADA_PHONE, "CAlive"), None);
    let (code, h, body) = t.send(live(&w.held[0])).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(h[header::CONTENT_TYPE], "text/xml; charset=utf-8");
    assert_eq!(
        body,
        r#"<?xml version="1.0" encoding="UTF-8"?><Response><Reject reason="busy"/></Response>"#
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE action = 'called' AND detail = 'missed'")
            .await,
        1
    );
    assert_eq!(
        status(&t, open("203.0.113.1", &format!("/c/{key}"))).await,
        StatusCode::METHOD_NOT_ALLOWED
    );

    // A bad signature is refused, and a final status callback is only acknowledged. The busy
    // status records a second missed call; completed does not, even when it was voicemail.
    hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAbad", "busy"),
        Some("bm90IHRoZSBzaWduYXR1cmU="),
    );
    assert_eq!(status(&t, live(&w.held[1])).await, StatusCode::FORBIDDEN);
    hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAstatus", "no-answer"),
        None,
    );
    let (code, h, body) = t.send(live(&w.held[2])).await;
    assert_eq!((code, body.as_str()), (StatusCode::OK, "<Response/>"));
    assert_eq!(h[header::CONTENT_TYPE], "text/xml; charset=utf-8");
    hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAcompleted", "completed"),
        None,
    );
    let (code, _, body) = t.send(live(&w.held[3])).await;
    assert_eq!((code, body.as_str()), (StatusCode::OK, "<Response/>"));
    // The final report of the manually rejected call shares its CallSid and is only a retry of
    // the miss the voice request already recorded.
    hold_twilio_call(
        &mut w,
        &key,
        at,
        &twilio_call_status(ADA_PHONE, "CAlive", "no-answer"),
        None,
    );
    let (code, _, body) = t.send(live(&w.held[4])).await;
    assert_eq!((code, body.as_str()), (StatusCode::OK, "<Response/>"));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE action = 'called' AND detail = 'missed'")
            .await,
        2
    );

    let (t, fake) = text_setup("telnyx").await;
    let key = t.text_key().await;
    let mut w = Strangers::new();
    let body = telnyx_event(
        "call.initiated",
        at,
        telnyx_call(ADA_PHONE, "cc-live"),
        "ev-live",
    );
    hold_telnyx_call(&mut w, &key, at, &body, at / 1000, true);
    let (code, _, body) = t.send(live(&w.held[0])).await;
    assert_eq!((code, body.as_str()), (StatusCode::OK, ""));
    eventually("Telnyx was asked to reject the call", async || {
        !fake.rejections().is_empty()
    })
    .await;
    let rejection = &fake.rejections()[0];
    assert_eq!(rejection["path"], "/v2/calls/cc-live/actions/reject");
    assert_eq!(
        (
            rejection["msg"]["cause"].as_str(),
            rejection["msg"]["command_id"].as_str()
        ),
        (Some("USER_BUSY"), Some("cc-live"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_signature_headers_of_telnyx_and_postmark_reach_their_checks() {
    let (t, _fake) = text_setup("telnyx").await;
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let key = t.text_key().await;
    let at = highwest::now_ms();
    let mut w = Strangers::new();
    let stop = telnyx_event(
        "message.received",
        at,
        telnyx_in(ADA_PHONE, "STOP", "tx1"),
        "tx1",
    );
    hold_telnyx(&mut w, &key, at, &stop, at / 1000, true);
    assert_eq!(status(&t, live(&w.held[0])).await, StatusCode::OK);
    assert_eq!(t.opt_state(ADA_PHONE).await, "out");

    let (t, _fake) = setup_email().await;
    assert_eq!(
        t.email_post("/settings/email", "admin", POSTMARK_FORM)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let key = t.hook_key().await;
    // The password HighWest registered, read back the way Postmark sends it.
    let password =
        t.db.call(|c| {
            let seal = highwest::email::SealKey::from_secret(TEST_SECRET).unwrap();
            let mut conn = highwest::email::active(c, "email")?.unwrap();
            Ok(highwest::email::unsealed(c, &mut conn, Some(&seal), 1)?.unwrap())
        })
        .await
        .unwrap();
    let password = password["hookPassword"].as_str().unwrap().to_owned();
    let bounce = json!({ "RecordType": "Bounce", "Type": "HardBounce", "MessageID": "pm-x", "Email": "ada@example.com", "BouncedAt": "2026-12-01T10:00:00Z" }).to_string();
    let send = || post("203.0.113.1", &format!("/h/{key}"), &bounce);
    assert_eq!(status(&t, send()).await, StatusCode::FORBIDDEN);
    let basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("highwest:{password}"))
    );
    let signed = with(send(), "authorization", &basic);
    assert_eq!(status(&t, signed).await, StatusCode::OK);
    assert_eq!(t.sql_i64(STOPS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_while_applying_answers_try_again_and_leaves_nothing() {
    let (t, _fake) = mail_setup().await;
    let key = t.hook_key().await;
    // A permanent failure carries a one-time value and stops the address.
    let body = mailgun_event("failed", highwest::now_ms() / 1000, "tok-crash", MG_SIGNING);
    let send = || {
        from(
            "203.0.113.1",
            Method::POST,
            &format!("/h/{key}"),
            "application/json",
            &body,
        )
    };
    t.sql(
        "CREATE TRIGGER crash BEFORE INSERT ON opt_outs BEGIN SELECT RAISE(ABORT, 'crash'); END;",
    )
    .await;
    assert_eq!(status(&t, send()).await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(t.sql_i64("SELECT count(*) FROM seen_hook_tokens").await, 0);
    t.sql("DROP TRIGGER crash").await;
    // The provider's retry is not mistaken for a replay.
    assert_eq!(status(&t, send()).await, StatusCode::OK);
    assert_eq!(t.sql_i64(STOPS).await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM seen_hook_tokens").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bodies_over_their_cap_are_refused_before_anything_is_written() {
    let (t, _fake) = text_setup("twilio").await;
    let (_, form) = t.form_at("Contact us").await;
    unsubscribe_token(&t).await;
    let hook = t.text_key().await;
    for (path, cap) in [
        (format!("/f/{form}"), 16 * 1024),
        (format!("/u/{TOKEN}"), 1024),
        (format!("/h/{hook}"), 64 * 1024),
        (format!("/c/{hook}"), 64 * 1024),
    ] {
        let big = "a".repeat(cap + 1);
        let req = post("203.0.113.1", &path, &big);
        assert_eq!(
            status(&t, req).await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path}"
        );
        let req = post("203.0.113.1", &path, &big[1..]);
        assert_ne!(
            status(&t, req).await,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path}"
        );
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    // Only the unsubscribe within its cap did anything.
    assert_eq!(t.sql_i64(STOPS).await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_visitor_and_each_form_has_a_limit_a_minute() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let (_, other) = t.form_at("Other").await;
    // Spam: the cheapest post that still writes.
    let bot = |peer: &str, key: &str| post(peer, &format!("/f/{key}"), "website=x");
    for _ in 0..30 {
        assert_eq!(status(&t, bot("203.0.113.1", &key)).await, StatusCode::OK);
    }
    let (code, h, page) = t.send(bot("203.0.113.1", &other)).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert!(h.contains_key(header::RETRY_AFTER));
    assert!(page.contains("This form is busy."), "{page}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM submissions").await, 30);
    // One IPv6 /64 is one visitor.
    for n in 0..30 {
        let peer = format!("[2001:db8:1:2::{n:x}]");
        assert_eq!(status(&t, bot(&peer, &other)).await, StatusCode::OK);
    }
    assert_eq!(
        status(&t, bot("[2001:db8:1:2:ffff::1]", &other)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // The form's own limit, across many visitors.
    for n in 30..600 {
        let peer = format!("198.51.{}.{}", n / 250, n % 250);
        assert_eq!(status(&t, bot(&peer, &key)).await, StatusCode::OK, "{n}");
    }
    assert_eq!(
        status(&t, bot("192.0.2.1", &key)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(&t, bot("192.0.2.1", &other)).await, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsubscribe_is_never_refused_for_anybodys_limit() {
    let t = setup().await;
    unsubscribe_token(&t).await;
    let path = format!("/u/{TOKEN}");
    for _ in 0..300 {
        assert_eq!(status(&t, open("203.0.113.1", &path)).await, StatusCode::OK);
    }
    assert_eq!(
        status(&t, open("203.0.113.1", &path)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status(&t, post("203.0.113.1", "/u/NoSuchToken", "")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(&t, open("203.0.113.2", &path)).await, StatusCode::OK);
    // The same address, over its limit, still unsubscribes with a link HighWest issued.
    assert_eq!(
        status(&t, post("203.0.113.1", &path, "")).await,
        StatusCode::OK
    );
    assert_eq!(t.sql_i64(STOPS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_connection_has_a_limit_a_minute_that_other_keys_do_not_use_up() {
    let (t, _fake) = text_setup("twilio").await;
    let key = t.text_key().await;
    // Strangers guessing keys spend nobody's allowance.
    for n in 0..700 {
        let peer = format!("198.51.{}.{}", n / 250, n % 250);
        let guess = post(&peer, &format!("/h/guess{n}"), "a=b");
        assert_eq!(status(&t, guess).await, StatusCode::NOT_FOUND);
    }
    let unsigned = || post("203.0.113.1", &format!("/h/{key}"), "a=b");
    for n in 0..600 {
        assert_eq!(status(&t, unsigned()).await, StatusCode::FORBIDDEN, "{n}");
    }
    assert_eq!(status(&t, unsigned()).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_webhook_is_never_refused_for_its_connections_limit() {
    let (t, _fake) = text_setup("twilio").await;
    t.texter("ada@example.com", "Ada", ADA_PHONE, true).await;
    let key = t.text_key().await;
    let mut w = Strangers::new();
    let stop = twilio_in(ADA_PHONE, "STOP", "SMburst");
    // Wrongly signed posts use the limit up, and are then held to it.
    let pairs: Vec<(&str, &str)> = stop.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let elsewhere = sign_twilio(&format!("https://elsewhere.example/h/{key}"), &pairs);
    hold_twilio(&mut w, &key, highwest::now_ms(), &stop, Some(&elsewhere));
    for n in 0..600 {
        assert_eq!(
            status(&t, live(&w.held[0])).await,
            StatusCode::FORBIDDEN,
            "{n}"
        );
    }
    assert_eq!(
        status(&t, live(&w.held[0])).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Twilio sends a refused post once and no more: its own signature takes it in.
    w.held.clear();
    hold_twilio(&mut w, &key, highwest::now_ms(), &stop, None);
    assert_eq!(status(&t, live(&w.held[0])).await, StatusCode::OK);
    assert_eq!(t.opt_state(ADA_PHONE).await, "out");
}

/// Keeps the database thread busy until the sender is dropped or told.
async fn hold_database(t: &T) -> std::sync::mpsc::Sender<()> {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (held, holding) = tokio::sync::oneshot::channel::<()>();
    let db = t.db.clone();
    tokio::spawn(async move {
        db.call(move |_| {
            let _ = held.send(());
            let _ = wait.recv();
            Ok(())
        })
        .await
        .unwrap();
    });
    holding.await.unwrap();
    release
}

type Answers = tokio::sync::mpsc::UnboundedReceiver<StatusCode>;

/// Sends every request at once; the answers arrive as they are given.
fn at_once(t: &T, requests: impl IntoIterator<Item = Request<Body>>) -> Answers {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    for req in requests {
        let (app, tx) = (t.app.clone(), tx.clone());
        tokio::spawn(async move {
            let _ = tx.send(app.oneshot(req).await.unwrap().status());
        });
    }
    rx
}

/// Exactly `n` of them are answered while the database is held; all with `code`.
async fn answered(rx: &mut Answers, n: usize, code: StatusCode) {
    for i in 0..n {
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert_eq!(got.expect("waited for the database"), Some(code), "{i}");
    }
    let more = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(!matches!(more, Ok(Some(_))), "{more:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_address_has_twenty_guesses_a_minute_looked_up_and_no_more() {
    let t = setup().await;
    let release = hold_database(&t).await;
    // Fifty arriving together, keys and tokens alike: twenty are looked up.
    let guesses = (0..50).map(|n| {
        let class = if n % 2 == 0 { "h" } else { "u" };
        post("203.0.113.1", &format!("/{class}/guess{n}"), "a=b")
    });
    let mut rx = at_once(&t, guesses);
    answered(&mut rx, 30, StatusCode::TOO_MANY_REQUESTS).await;
    release.send(()).unwrap();
    for _ in 0..20 {
        assert_eq!(rx.recv().await, Some(StatusCode::NOT_FOUND));
    }
    // After that none is looked up: the answer comes while the database is busy.
    let release = hold_database(&t).await;
    let late = ["/h/another", "/u/another"].map(|p| post("203.0.113.1", p, "a=b"));
    answered(&mut at_once(&t, late), 2, StatusCode::TOO_MANY_REQUESTS).await;
    release.send(()).unwrap();
    // Another address has its own twenty.
    let other = post("203.0.113.2", "/h/another", "a=b");
    assert_eq!(status(&t, other).await, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_link_or_key_is_never_refused_for_guesses() {
    let (t, _fake) = text_setup("twilio").await;
    unsubscribe_token(&t).await;
    let key = t.text_key().await;
    let hook = format!("/h/{key}");
    let guess = |peer: &str, n: usize| post(peer, &format!("/u/guess{n}"), "");
    // A key not yet held in memory costs no guess once it is found.
    assert_eq!(
        status(&t, post("203.0.113.1", &hook, "a=b")).await,
        StatusCode::FORBIDDEN
    );
    for n in 0..20 {
        assert_eq!(
            status(&t, guess("203.0.113.1", n)).await,
            StatusCode::NOT_FOUND,
            "{n}"
        );
    }
    assert_eq!(
        status(&t, guess("203.0.113.1", 20)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // From that very address: the key, now known, and a link a start reads from the database.
    assert_eq!(
        status(&t, post("203.0.113.1", &hook, "a=b")).await,
        StatusCode::FORBIDDEN
    );
    let at = served(&t).await;
    for n in 0..21 {
        let _ = answer(raw(at, "127.0.0.9", &format!("/u/guess{n}"), "", 0, "").await).await;
    }
    let click = raw(at, "127.0.0.9", &format!("/u/{TOKEN}"), "", 0, "").await;
    assert_eq!(answer(click).await, "HTTP/1.1 200 OK");
    assert_eq!(t.sql_i64(STOPS).await, 1);
    // A key whose connection is gone is a guess again.
    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL")
        .await;
    let gone = || post("203.0.113.3", &hook, "a=b");
    for n in 0..21 {
        assert_eq!(status(&t, gone()).await, StatusCode::NOT_FOUND, "{n}");
    }
    assert_eq!(status(&t, gone()).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_in_a_sent_email_is_known_without_a_start() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", highwest::now_ms()).await;
    t.email_post(
        &format!("/contacts/{ada}/email"),
        "member",
        &[("subject", "Hi"), ("body", "Hello")],
    )
    .await;
    assert_eq!(t.pass(highwest::now_ms()).await, 1);
    let token = t.sql_text("SELECT token FROM unsubscribe_tokens").await;
    for n in 0..20 {
        let guess = post("203.0.113.1", &format!("/u/guess{n}"), "");
        assert_eq!(status(&t, guess).await, StatusCode::NOT_FOUND);
    }
    let click = post("203.0.113.1", &format!("/u/{token}"), "");
    assert_eq!(status(&t, click).await, StatusCode::OK);
    assert_eq!(t.sql_i64(STOPS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_most_256_public_jobs_wait_and_an_unsubscribe_is_still_taken() {
    let (t, _fake) = text_setup("twilio").await;
    let (_, form) = t.form_at("Contact us").await;
    unsubscribe_token(&t).await;
    t.db.call({
        let state = t.state.clone();
        move |c| state.known.load(c)
    })
    .await
    .unwrap();
    let hook = format!("/h/{}", t.text_key().await);
    let peer = |n: usize| format!("198.51.{}.{}", n / 250, n % 250);
    let release = hold_database(&t).await;
    let mut waiting = at_once(
        &t,
        (0..300).map(|n| post(&peer(n), &format!("/h/guess{n}"), "a=b")),
    );
    answered(&mut waiting, 44, StatusCode::SERVICE_UNAVAILABLE).await;
    // Full: a form post, a webhook and a stranger's guess at a link are told to come back.
    for path in [format!("/f/{form}"), hook, "/u/guess".into()] {
        let (code, h, _) = t.send(post("203.0.113.1", &path, "website=x")).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(h.contains_key(header::RETRY_AFTER), "{path}");
    }
    let click = post("203.0.113.1", &format!("/u/{TOKEN}"), "");
    let mut clicked = at_once(&t, [click]);
    answered(&mut clicked, 0, StatusCode::OK).await;
    release.send(()).unwrap();
    assert_eq!(clicked.recv().await, Some(StatusCode::OK));
    for _ in 0..256 {
        assert_eq!(waiting.recv().await, Some(StatusCode::NOT_FOUND));
    }
    // The places come back.
    let bot = post("203.0.113.1", &format!("/f/{form}"), "website=x");
    assert_eq!(status(&t, bot).await, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_who_hangs_up_leaves_their_job_counted() {
    let t = setup().await;
    let release = hold_database(&t).await;
    let gone = (0..256).map(|n| {
        let peer = format!("198.51.{}.{}", n / 250, n % 250);
        let app = t.app.clone();
        tokio::spawn(async move {
            let req = post(&peer, "/h/guess", "a=b");
            tokio::time::timeout(Duration::from_millis(500), app.oneshot(req))
                .await
                .is_err()
        })
    });
    for caller in gone.collect::<Vec<_>>() {
        assert!(
            caller.await.unwrap(),
            "answered while the database was held"
        );
    }
    let mut next = at_once(&t, [post("203.0.113.1", "/h/guess", "a=b")]);
    answered(&mut next, 1, StatusCode::SERVICE_UNAVAILABLE).await;
    release.send(()).unwrap();
}

/// The same app behind the proxies listed.
pub(super) fn behind(t: &mut T, proxies: &str) {
    let s = &t.state;
    t.state = Arc::new(highwest::AppState {
        db: t.db.clone(),
        statements: highwest::auth::Statements::new(ISS.into(), AUD.into(), t.keys.url.clone()),
        origin: s.origin.clone(),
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
        public_api: false,
        key_hashes: s.key_hashes.clone(),
        proxies: highwest::public::Proxies::parse(proxies).unwrap(),
        known: Default::default(),
        google: Default::default(),
    });
    t.app = highwest::app(t.state.clone());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_trusted_proxy_says_who_is_behind_it() {
    let mut t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    behind(&mut t, "10.0.0.1, 10.1.0.0/16");
    let bot = |peer: &str, forwarded: &[&str]| {
        let mut req = post(peer, &format!("/f/{key}"), "website=x");
        for value in forwarded {
            req.headers_mut()
                .append("x-forwarded-for", value.parse().unwrap());
        }
        req
    };
    for _ in 0..30 {
        let req = bot("10.0.0.1", &["198.51.100.1"]);
        assert_eq!(status(&t, req).await, StatusCode::OK);
    }
    // The same visitor however it is written: what they sent themselves sits to the left, other
    // trusted proxies to the right, and each header line counts in order.
    for forwarded in [
        &["198.51.100.1"][..],
        &["192.0.2.200, 198.51.100.1"],
        &["198.51.100.1, 10.1.2.3"],
        &["192.0.2.200", "198.51.100.1, 10.1.2.3"],
        &["192.0.2.200, 198.51.100.1", "10.1.2.3"],
    ] {
        let req = bot("10.0.0.1", forwarded);
        assert_eq!(
            status(&t, req).await,
            StatusCode::TOO_MANY_REQUESTS,
            "{forwarded:?}"
        );
    }
    // Another visitor behind the same proxy has limits of their own.
    let req = bot("10.0.0.1", &["198.51.100.2"]);
    assert_eq!(status(&t, req).await, StatusCode::OK);
    // A header the proxy can't have written well, or none, leaves the proxy's own address.
    for n in 0..30 {
        let unread = format!("198.51.100.{n}, unknown");
        let req = bot("10.0.0.1", &[&unread]);
        assert_eq!(status(&t, req).await, StatusCode::OK, "{n}");
    }
    let req = bot("10.0.0.1", &[]);
    assert_eq!(status(&t, req).await, StatusCode::TOO_MANY_REQUESTS);
    // A stranger who is no listed proxy never chooses their address.
    for n in 0..30 {
        let claimed = format!("203.0.113.{n}");
        let req = bot("192.0.2.7", &[&claimed]);
        assert_eq!(status(&t, req).await, StatusCode::OK, "{n}");
    }
    let req = bot("192.0.2.7", &["203.0.113.99"]);
    assert_eq!(status(&t, req).await, StatusCode::TOO_MANY_REQUESTS);
    // Guesses are counted for the visitor too.
    let guess = |from: &str| with(post("10.0.0.1", "/h/guess", ""), "x-forwarded-for", from);
    for _ in 0..20 {
        assert_eq!(
            status(&t, guess("198.51.100.3")).await,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        status(&t, guess("198.51.100.3")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        status(&t, guess("198.51.100.4")).await,
        StatusCode::NOT_FOUND
    );
}

/// A server that waits long for headers, so idle connections stay open.
async fn served_patiently(t: &T) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(highwest::serve(
        listener,
        t.state.clone(),
        highwest::HEADERS_WITHIN,
        std::future::pending(),
    ));
    at
}

async fn connect(at: SocketAddr, source: &str) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(format!("{source}:0").parse().unwrap()).unwrap();
    socket.connect(at).await.unwrap()
}

/// Whether HighWest has closed it, given `ms` to do so.
async fn closed(stream: &mut TcpStream, ms: u64) -> bool {
    let read = tokio::time::timeout(Duration::from_millis(ms), stream.read(&mut [0])).await;
    matches!(read, Ok(Ok(0) | Err(_)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_address_holds_64_connections_and_a_signed_in_person_still_gets_pages() {
    let t = setup().await;
    let at = served_patiently(&t).await;
    let mut held = Vec::new();
    for _ in 0..64 {
        held.push(connect(at, "127.0.0.2").await);
    }
    for _ in 0..3 {
        let mut over = connect(at, "127.0.0.2").await;
        assert!(closed(&mut over, 5_000).await, "a 65th was kept");
    }
    assert!(!closed(&mut held[0], 200).await && !closed(&mut held[63], 200).await);
    let mut person = connect(at, "127.0.0.3").await;
    let head = format!(
        "GET /contacts HTTP/1.1\r\nhost: x\r\nx-tent-identity: {}\r\nconnection: close\r\n\r\n",
        t.person("admin")
    );
    person.write_all(head.as_bytes()).await.unwrap();
    assert_eq!(answer(person).await, "HTTP/1.1 200 OK");
    // A place comes back when a connection ends.
    held.pop();
    eventually("the place never came back", async || {
        let mut next = connect(at, "127.0.0.2").await;
        !closed(&mut next, 300).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_proxy_is_not_held_to_one_addresss_connections() {
    let mut t = setup().await;
    behind(&mut t, "127.0.0.2");
    let at = served_patiently(&t).await;
    let mut held = Vec::new();
    for _ in 0..70 {
        held.push(connect(at, "127.0.0.2").await);
    }
    let mut last = held.pop().unwrap();
    assert!(!closed(&mut last, 500).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_hosts_signed_visitor_statement_says_who_a_visitor_is() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let bot = |peer: &str| post(peer, &format!("/f/{key}"), "website=x");
    let signed = |peer: &str, token: &str| with(bot(peer), "x-tent-identity", token);
    // A host forwards everyone from one address; each signed bucket is a visitor of its own.
    let ada = visitor(&t, "ada");
    for _ in 0..30 {
        assert_eq!(status(&t, signed("10.0.0.1", &ada)).await, StatusCode::OK);
    }
    assert_eq!(
        status(&t, signed("10.0.0.9", &ada)).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a bucket is one visitor from wherever it is forwarded"
    );
    assert_eq!(
        status(&t, signed("10.0.0.1", &visitor(&t, "bo"))).await,
        StatusCode::OK
    );
    // What a stranger can write is not believed: the address counts.
    let n = now();
    let forged = sign(&new_key(), head("bw-visitor+jwt"), visitor_claims("fresh"));
    let claims = |patch: Value| {
        let mut c = visitor_claims("fresh");
        for (k, v) in patch.as_object().unwrap() {
            c[k] = v.clone();
        }
        sign(&t.key, head("bw-visitor+jwt"), c)
    };
    let bad = [
        forged,
        t.person("admin"),
        claims(json!({ "aud": "install-2" })),
        claims(json!({ "iss": "https://elsewhere.example" })),
        claims(json!({ "iat": n - 120, "exp": n - 60 })),
        claims(json!({ "exp": n + 3_600 })),
        claims(json!({ "kind": "person" })),
        claims(json!({ "bucket": "" })),
        claims(json!({ "bucket": "b".repeat(129) })),
        "not.a.statement".into(),
    ];
    for _ in 0..30 {
        assert_eq!(status(&t, bot("192.0.2.7")).await, StatusCode::OK);
    }
    for (i, token) in bad.iter().enumerate() {
        assert_eq!(
            status(&t, signed("192.0.2.7", token)).await,
            StatusCode::TOO_MANY_REQUESTS,
            "{i}"
        );
    }
    for name in [
        "x-forwarded-for",
        "x-real-ip",
        "forwarded",
        "x-tent-visitor",
    ] {
        let req = with(bot("192.0.2.7"), name, "198.51.100.200");
        assert_eq!(
            status(&t, req).await,
            StatusCode::TOO_MANY_REQUESTS,
            "{name}"
        );
    }
}

/// Every route the app registers, read from where they are registered.
pub(super) fn routes() -> Vec<String> {
    let source = include_str!("../../src/lib.rs");
    source
        .split(".route(")
        .skip(1)
        .map(|after| {
            let path = after.split('"').nth(1).unwrap();
            path.split('/')
                .map(|part| match part {
                    "{state}" => "on",
                    p if p.starts_with('{') => "1",
                    p => p,
                })
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_other_route_gives_a_signed_out_caller_the_sign_in_answer() {
    let t = setup().await;
    let routes = routes();
    assert!(routes.len() > 100 && routes.contains(&"/contacts".to_owned()));
    for path in &routes {
        if highwest::auth::need_for(path) == highwest::auth::Need::Nothing {
            continue;
        }
        assert!(highwest::public::matched(path).is_none(), "{path}");
        for method in [Method::GET, Method::POST] {
            let bare = from("203.0.113.1", method.clone(), path, URLENCODED, b"");
            let dressed = from("203.0.113.1", method.clone(), path, URLENCODED, b"");
            let dressed = with(dressed, "cookie", "session=1; dev_person=admin");
            let dressed = with(dressed, "x-tent-email", "admin@example.com");
            let dressed = with(dressed, "x-tent-role", "admin");
            let dressed = with(dressed, "origin", ISS);
            let hosted = from("203.0.113.1", method.clone(), path, URLENCODED, b"");
            let hosted = with(hosted, "x-tent-identity", &visitor(&t, "v"));
            for req in [bare, dressed, hosted] {
                assert_eq!(
                    status(&t, req).await,
                    StatusCode::UNAUTHORIZED,
                    "{method} {path}"
                );
            }
        }
    }
    assert_eq!(t.sql_i64("SELECT count(*) FROM staff").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_other_spelling_of_a_public_path_reaches_it() {
    let (t, _fake) = text_setup("twilio").await;
    let (_, key) = t.form_at("Contact us").await;
    unsubscribe_token(&t).await;
    let hook = t.text_key().await;
    let manage = "m".repeat(22);
    let mut paths: Vec<String> = ["/f", "/f/", "/u/%2e%2e", "/u/..", "/h/."]
        .map(str::to_owned)
        .into();
    paths.push(format!("/f/{}", "k".repeat(65)));
    paths.extend(["/b", "/b/", "/b/m/", "/b/m//x", "/b/x/m"].map(str::to_owned));
    paths.extend([
        format!("/b/m/{manage}/"),
        format!("/b/M/{manage}"),
        format!("/b/m/{manage}.ics"),
    ]);
    for (class, key) in [
        ("f", key.as_str()),
        ("u", TOKEN),
        ("h", hook.as_str()),
        ("b", manage.as_str()),
    ] {
        let (first, rest) = key.split_at(1);
        let encoded = format!("%{:02X}{rest}", first.as_bytes()[0]);
        paths.extend([
            format!("//{class}/{key}"),
            format!("/{class}//{key}"),
            format!("/{class}/{key}/"),
            format!("/{class}/{key}/.."),
            format!("/{class}/./{key}"),
            format!("/{class}/../{class}/{key}"),
            format!("/contacts/../{class}/{key}"),
            format!("/{class}/{encoded}"),
            format!("/%{:02X}/{key}", class.as_bytes()[0]),
            format!("/{class}%2F{key}"),
            format!("/{class}/{key}%2F"),
            format!("/{class}/{key}%00"),
            format!("/{class}/{key};x"),
            format!("/{class};x/{key}"),
            format!("/{class}\\{key}"),
            format!("/{class}/{key}\\"),
            format!("/{}/{key}", class.to_uppercase()),
        ]);
    }
    let before = t.sql_i64("SELECT count(*) FROM activity").await;
    let mut asked = 0;
    for path in &paths {
        // Some spellings are not an address at all, and never get this far.
        if axum::http::Uri::try_from(path.as_str()).is_err() {
            continue;
        }
        asked += 1;
        let req = post("203.0.113.1", path, "email=a%40example.com");
        assert_eq!(status(&t, req).await, StatusCode::UNAUTHORIZED, "{path}");
    }
    assert!(asked > 40, "{asked}");
    assert_eq!(t.sql_i64("SELECT count(*) FROM activity").await, before);
    assert_eq!(t.sql_i64("SELECT count(*) FROM submissions").await, 0);
    assert_eq!(t.sql_i64(STOPS).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spam_and_dropped_posts_stop_adding_rows() {
    let t = setup().await;
    let (form, key) = t.form_at("Contact us").await;
    let at = highwest::now_ms() - 1_000;
    let most = inbox::MARKS_MAX;
    // One short of the ceiling of each kind, then two more of each.
    let seed = |outcome: &str, n: i64| {
        format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
             INSERT INTO submissions (form_id, inbox_id, answers, outcome, received_at)
             SELECT {form}, '{outcome}' || i, '{{}}', '{outcome}', {at} FROM n"
        )
    };
    t.sql(&seed("spam", most - 1)).await;
    t.sql(&seed("limited", most - 1)).await;
    t.sql(&seed("held", inbox::HELD_MAX)).await;
    t.sql(&seed("filled", inbox::FORM_PER_HOUR)).await;
    for _ in 0..2 {
        let bot = post("203.0.113.1", &format!("/f/{key}"), "website=x");
        assert_eq!(status(&t, bot).await, StatusCode::OK);
        let late = post("203.0.113.1", &format!("/f/{key}"), "email=a%40example.com");
        // Dropped, and said so.
        assert_eq!(status(&t, late).await, StatusCode::TOO_MANY_REQUESTS);
    }
    for outcome in ["spam", "limited"] {
        assert_eq!(
            t.sql_i64(&format!(
                "SELECT count(*) FROM submissions WHERE outcome = '{outcome}'"
            ))
            .await,
            most,
            "{outcome}"
        );
    }
}

/// HighWest served on a real socket, as `main` serves it.
pub(super) async fn served(t: &T) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(highwest::serve(
        listener,
        t.state.clone(),
        Duration::from_secs(2),
        std::future::pending(),
    ));
    at
}

/// Connects from `source` (any 127.0.0.0/8 address) and sends a post's headers, and then
/// `body`, which may be shorter than the `length` announced.
pub(super) async fn raw(
    at: SocketAddr,
    source: &str,
    path: &str,
    extra: &str,
    length: usize,
    body: &str,
) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(format!("{source}:0").parse().unwrap()).unwrap();
    let mut stream = socket.connect(at).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: {URLENCODED}\r\n{extra}content-length: {length}\r\nconnection: close\r\n\r\n{body}"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

pub(super) async fn answer(mut stream: TcpStream) -> String {
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut got))
        .await
        .expect("no answer")
        .unwrap();
    String::from_utf8_lossy(&got)
        .lines()
        .next()
        .unwrap_or("")
        .to_owned()
}

/// Fills the places with posts whose bodies never come: opens them until one is answered at
/// once. Returns them all.
async fn fill(open: impl AsyncFn(usize) -> TcpStream) -> Vec<TcpStream> {
    let mut sent = Vec::new();
    for n in 0..50 {
        sent.push(open(n).await);
    }
    for n in 50..70 {
        let stream = open(n).await;
        let answered = tokio::time::timeout(Duration::from_millis(500), stream.peek(&mut [0]))
            .await
            .is_ok();
        sent.push(stream);
        if answered {
            return sent;
        }
    }
    panic!("the places never filled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_real_socket_the_peer_is_the_visitor_and_slow_bodies_hold_nothing_up() {
    let (t, _fake) = text_setup("twilio").await;
    let (_, key) = t.form_at("Contact us").await;
    unsubscribe_token(&t).await;
    let hook = t.text_key().await;
    let at = served(&t).await;
    let form = format!("/f/{key}");
    let bot = |source: &'static str| {
        let form = form.clone();
        async move { answer(raw(at, source, &form, "", 9, "website=x").await).await }
    };
    for _ in 0..30 {
        assert_eq!(bot("127.0.0.2").await, "HTTP/1.1 200 OK");
    }
    assert_eq!(bot("127.0.0.2").await, "HTTP/1.1 429 Too Many Requests");
    assert_eq!(bot("127.0.0.3").await, "HTTP/1.1 200 OK");

    // Form posts whose bodies never come, each from its own visitor, hold nobody else's place.
    let mut slow = Vec::new();
    for n in 0..60 {
        let extra = format!("x-tent-identity: {}\r\n", visitor(&t, &format!("s{n}")));
        slow.push(raw(at, "127.0.0.4", &form, &extra, 100, "").await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bot("127.0.0.9").await, "HTTP/1.1 200 OK");
    // The database, unsubscribes and webhooks go on.
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
    let click = raw(at, "127.0.0.6", &format!("/u/{TOKEN}"), "", 0, "").await;
    assert_eq!(answer(click).await, "HTTP/1.1 200 OK");
    let unsigned = raw(at, "127.0.0.6", &format!("/h/{hook}"), "", 3, "a=b").await;
    assert_eq!(answer(unsigned).await, "HTTP/1.1 403 Forbidden");
    // A stranger without a key is answered before sending any body.
    for path in ["/f/guess", "/h/guess"] {
        let guess = raw(at, "127.0.0.6", path, "", 100, "").await;
        assert_eq!(answer(guess).await, "HTTP/1.1 404 Not Found", "{path}");
    }
    // Webhooks have places of their own, and filling them leaves unsubscribes alone.
    let hooked = format!("/h/{hook}");
    slow.extend(fill(async |_| raw(at, "127.0.0.8", &hooked, "", 100, "").await).await);
    let click = raw(at, "127.0.0.6", &format!("/u/{TOKEN}"), "", 0, "").await;
    assert_eq!(answer(click).await, "HTTP/1.1 200 OK");
    // A slow unsubscribe is cut off too.
    let stalled = raw(at, "127.0.0.7", &format!("/u/{TOKEN}"), "", 100, "").await;
    assert_eq!(answer(stalled).await, "HTTP/1.1 408 Request Timeout");
    // Every form post, and the fifty webhooks with a place, ran out of time.
    let mut timed_out = 0;
    for stream in slow {
        match answer(stream).await.as_str() {
            "HTTP/1.1 408 Request Timeout" => timed_out += 1,
            other => assert_eq!(other, "HTTP/1.1 503 Service Unavailable"),
        }
    }
    assert_eq!(timed_out, 110);
    assert_eq!(bot("127.0.0.5").await, "HTTP/1.1 200 OK");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_never_finishes_its_headers_is_closed() {
    let t = setup().await;
    let at = served(&t).await;
    let mut stream = TcpStream::connect(at).await.unwrap();
    stream
        .write_all(b"POST /f/k HTTP/1.1\r\nhost: x\r\n")
        .await
        .unwrap();
    // Reading ends only when HighWest closes the connection.
    assert!(!answer(stream).await.contains("200"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_lets_a_running_request_finish_and_takes_no_more() {
    let t = setup().await;
    let (_, key) = t.form_at("Contact us").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(highwest::serve(
        listener,
        t.state.clone(),
        highwest::HEADERS_WITHIN,
        async move {
            let _ = stopped.await;
        },
    ));
    let mut running = raw(at, "127.0.0.2", &format!("/f/{key}"), "", 9, "web").await;
    // Long enough for the headers to have been read.
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(TcpStream::connect(at).await.is_err());
    assert!(!serving.is_finished(), "it left a request behind");
    running.write_all(b"site=x").await.unwrap();
    assert_eq!(answer(running).await, "HTTP/1.1 200 OK");
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .expect("did not stop")
        .unwrap();
}

/// Only does anything when `secrets_in_public_paths_reach_no_log_or_page` starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn public_log_child() {
    let Ok(dir) = std::env::var("HW_PUBLIC_CHILD_DIR") else {
        return;
    };
    let t = setup_parts(
        PathBuf::from(dir).join("highwest.db"),
        new_key(),
        KeyTiming::default(),
        closed_endpoints(),
        Some(TEST_SECRET),
        true,
    )
    .await;
    unsubscribe_token(&t).await;
    t.sql(
        "INSERT INTO booking_types (key, name, minutes, created_at, updated_at) VALUES ('typekeySECRETtypekey00', 'Intro', 30, 1, 1);
         INSERT INTO contacts (first_name, last_name, company, source, created_at, updated_at) VALUES ('Bo', '', '', 'form', 1, 1);
         INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, token, created_at, updated_at)
           VALUES ('booking', 1, 'sam@example.com', 1, 1, 2, 'public', 'manageSECRETmanage0000', 1, 1);",
    )
    .await;
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'postmark', 'hookkey_SECRET_hookkey', '{}', x'00', 'connected', 'person:a@example.com', 1, 1)",
    )
    .await;
    t.db.call(|c| {
        let def = json!({ "v": 2, "triggers": [{ "type": "webhook", "email": "/email" }], "start": "a",
            "nodes": { "a": { "type": "add_note", "body": "Hi" } } });
        highwest::engine::create(c, "Hook", &def, ADMIN, T0)?;
        c.execute("UPDATE workflow_hooks SET key = 'flowkeySECRETflowkey00'", [])
    })
    .await
    .unwrap();
    let u = format!("/u/{TOKEN}");
    let h = "/h/hookkey_SECRET_hookkey";
    for req in [
        open("203.0.113.1", &u),
        post("203.0.113.1", &u, ""),
        post("203.0.113.1", &u, &"a".repeat(2_000)),
        open("203.0.113.1", &format!("{u}/")),
        post("203.0.113.1", &format!("{u};x"), ""),
        post("203.0.113.1", h, "{}"),
        open("203.0.113.1", h),
        post(
            "203.0.113.1",
            "/h/flowkeySECRETflowkey00",
            "email=a%40example.com",
        ),
        open("203.0.113.1", "/h/flowkeySECRETflowkey00"),
        post("203.0.113.1", &format!("{h}/x"), "{}"),
        open("203.0.113.1", "/b/typekeySECRETtypekey00"),
        open("203.0.113.1", "/b/m/manageSECRETmanage0000"),
        open("203.0.113.1", "/b/m/manageSECRETmanage0000?do=ics"),
        open("203.0.113.1", "/b/m/manageSECRETmanage0000/"),
        post("203.0.113.1", "/b/m/manageSECRETmanage0000", "do=cancel"),
        open("203.0.113.1", "/b/m/manageSECRETmanage0001"),
    ] {
        let (code, headers, body) = t.send(req).await;
        println!("== {code} {headers:?} {body}");
    }
    t.sql("DROP TABLE unsubscribe_tokens").await;
    let (code, headers, body) = t.send(post("203.0.113.1", &u, "")).await;
    println!("== {code} {headers:?} {body}");
    t.db.close().await;
    println!("== child done");
}

#[test]
fn secrets_in_public_paths_reach_no_log_or_page() {
    let dir = tmpdir();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "public::public_log_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("HW_PUBLIC_CHILD_DIR", &dir)
        .output()
        .unwrap();
    let all = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    let text = String::from_utf8_lossy(&all);
    assert!(
        out.status.success() && text.contains("== child done"),
        "{text}"
    );
    for secret in [
        TOKEN,
        "hookkey_SECRET_hookkey",
        "typekeySECRETtypekey00",
        "manageSECRETmanage000",
        "flowkeySECRETflowkey00",
    ] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    for line in [
        "POST /u/{token} 200",
        "POST /h/{key} 503",
        "POST /u/{token} 503",
        "POST /h/{key} 200",
        "GET /b/{key} 200",
        "GET /b/m/{token} 200",
        "GET /b/m/{token} 404",
        "POST /b/m/{token} 403",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_is_taken_until_the_issued_links_are_read() {
    let t = setup().await;
    unsubscribe_token(&t).await;
    t.sql("ALTER TABLE unsubscribe_tokens RENAME TO held").await;
    let at = served(&t).await;
    let click = raw(at, "127.0.0.9", &format!("/u/{TOKEN}"), "", 0, "").await;
    let mut waiting = tokio::spawn(answer(click));
    let early = tokio::time::timeout(Duration::from_millis(1500), &mut waiting).await;
    assert!(early.is_err(), "answered before the links were read");
    t.sql("ALTER TABLE held RENAME TO unsubscribe_tokens").await;
    assert_eq!(waiting.await.unwrap(), "HTTP/1.1 200 OK");
    assert_eq!(t.sql_i64(STOPS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_connections_key_is_known_before_its_first_post() {
    for (path, form) in [
        ("/settings/email", MAILGUN_FORM),
        ("/settings/texts", super::texts::TWILIO_FORM),
    ] {
        let t = if path == "/settings/email" {
            setup_email().await.0
        } else {
            super::texts::text_parts(Some(TEST_SECRET)).await.0
        };
        for n in 0..20 {
            let guess = post("203.0.113.1", &format!("/h/guess{n}"), "a=b");
            assert_eq!(status(&t, guess).await, StatusCode::NOT_FOUND);
        }
        assert_eq!(
            t.email_post(path, "admin", form).await.0,
            StatusCode::SEE_OTHER
        );
        let key = t.sql_text("SELECT key FROM connections").await;
        let first = post("203.0.113.1", &format!("/h/{key}"), "a=b");
        assert_eq!(status(&t, first).await, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_post_sent_again_counts_against_its_connections_limit() {
    let (t, _fake) = text_setup("twilio").await;
    let key = t.text_key().await;
    let mut w = Strangers::new();
    for (sid, words) in [("SMfirst", "Hello"), ("SMsecond", "Again")] {
        let text = twilio_in(ADA_PHONE, words, sid);
        hold_twilio(&mut w, &key, highwest::now_ms(), &text, None);
    }
    // The first time, and 600 replays of it.
    for n in 0..601 {
        assert_eq!(status(&t, live(&w.held[0])).await, StatusCode::OK, "{n}");
    }
    assert_eq!(
        status(&t, live(&w.held[0])).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another signed post is not held to anything.
    assert_eq!(status(&t, live(&w.held[1])).await, StatusCode::OK);
}

fn multipart(fields: &[(&str, &str)], files: &[(&str, &str, &str, usize)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        let part = "--XX\r\nContent-Disposition: form-data; name=";
        body.extend(format!("{part}\"{name}\"\r\n\r\n{value}\r\n").into_bytes());
    }
    for (field, name, kind, size) in files {
        let head = format!("form-data; name=\"{field}\"; filename=\"{name}\"");
        let head = format!("--XX\r\nContent-Disposition: {head}\r\nContent-Type: {kind}\r\n\r\n");
        body.extend(head.into_bytes());
        body.extend(vec![b'z'; *size]);
        body.extend(b"\r\n");
    }
    body.extend(b"--XX--\r\n");
    body
}

const LOGO_AND_PHOTO: &str = "<img src=\"cid:logo@x\"><img src=\"cid:roof@x\">";
const SAID: &str = "2 files came with this email and weren't kept: signed bquoteb.pdf, IMG_1.jpg. Ask them to text a photo or share a link.";

/// The message is there with the line above its words, on the page and, as a stranger's words,
/// for an agent.
async fn says_what_came(t: &T, ada: i64) {
    let body = t.sql_text("SELECT body FROM messages").await;
    assert_eq!(body, format!("{SAID}\n\nHere is the quote"));
    let page = t.thread("member", ada).await;
    assert!(
        page.contains("signed bquoteb.pdf, IMG_1.jpg. Ask them to text a photo"),
        "{page}"
    );
    let (key, _) = t.key("Reader", false, false).await;
    let (status, seen) = t
        .v1(&key, "view_contact", json!({ "contactId": ada }))
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    let told = |v: &Value| {
        let text = v["untrusted"]["text"].as_str();
        text.is_some_and(|text| text.starts_with(SAID))
    };
    assert!(any(&seen, &told), "{seen}");
}

fn any(v: &Value, is: &dyn Fn(&Value) -> bool) -> bool {
    is(v)
        || match v {
            Value::Array(all) => all.iter().any(|v| any(v, is)),
            Value::Object(all) => all.values().any(|v| any(v, is)),
            _ => false,
        }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_with_large_files_through_mailgun_arrives_and_names_them() {
    let (t, _fake) = mail_setup().await;
    let ada = t.named("ada@example.com", "Ada", 1).await;
    let (_, _, key, _) = t.connection().await.unwrap();
    let path = format!("/h/{key}");
    let ts = (highwest::now_ms() / 1000).to_string();
    let signature = mailgun_signature(MG_SIGNING, &ts, "tok-1");
    let fields = vec![
        ("timestamp", ts.as_str()),
        ("token", "tok-1"),
        ("signature", signature.as_str()),
        ("from", "Ada <ada@example.com>"),
        ("recipient", "hello@lanebakery.example"),
        ("subject", "Quote"),
        ("body-plain", "Here is the quote"),
        ("body-html", LOGO_AND_PHOTO),
        ("Message-Id", "<files-1@mail.example.com>"),
        (
            "content-id-map",
            r#"{"<logo@x>":"attachment-2","<roof@x>":"attachment-3"}"#,
        ),
    ];
    // The files come first, so what is read of the rest is after what was let go.
    let files = [
        (
            "attachment-1",
            "signed <b>quote</b>.pdf",
            "application/pdf",
            3 << 20,
        ),
        ("attachment-2", "logo.png", "image/png", 20_000),
        ("attachment-3", "IMG_1.jpg", "image/jpeg", 2 << 20),
    ];
    let kind = "multipart/form-data; boundary=XX";
    let mut body = multipart(&[], &files);
    body.truncate(body.len() - b"--XX--\r\n".len());
    body.extend(multipart(&fields, &[]));
    let req = from("203.0.113.1", Method::POST, &path, kind, &body);
    assert_eq!(status(&t, req).await, StatusCode::OK);
    says_what_came(&t, ada).await;

    // An email of nothing but its signature's logo has no files, and one of nothing but a file
    // with no name still says so.
    for (n, file, said) in [
        ("2", files[1], ""),
        (
            "3",
            ("attachment-2", "", "application/pdf", 9),
            "1 file came with this email and wasn't kept. Ask them to text a photo or share a link.",
        ),
    ] {
        let mut fields = fields.clone();
        let signature = mailgun_signature(MG_SIGNING, &ts, n);
        let id = format!("<files-{n}@mail.example.com>");
        fields[1].1 = n;
        fields[2].1 = &signature;
        fields[6].1 = "";
        fields[8].1 = &id;
        let body = multipart(&fields, &[file]);
        let req = from("203.0.113.1", Method::POST, &path, kind, &body);
        assert_eq!(status(&t, req).await, StatusCode::OK);
        assert_eq!(
            t.sql_text("SELECT body FROM messages ORDER BY id DESC LIMIT 1")
                .await,
            said
        );
    }
    // Words without end are still too much.
    let endless = format!("body-plain={}", "a".repeat(6 << 20));
    let req = post("203.0.113.1", &path, &endless);
    assert_eq!(status(&t, req).await, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_email_with_large_files_through_postmark_arrives_and_names_them() {
    let (t, _fake) = setup_email().await;
    let (code, _, _) = t
        .email_post("/settings/email", "admin", POSTMARK_FORM)
        .await;
    assert_eq!(code, StatusCode::SEE_OTHER);
    let ada = t.named("ada@example.com", "Ada", 1).await;
    let (_, _, key, sealed) = t.connection().await.unwrap();
    let id = t.sql_i64("SELECT id FROM connections").await;
    let secret = highwest::email::SealKey::from_secret(TEST_SECRET)
        .unwrap()
        .unseal(id, &sealed.unwrap())
        .unwrap();
    let secret: Value = serde_json::from_slice(&secret).unwrap();
    let password = secret["hookPassword"].as_str().unwrap();
    let file = |name: &str, kind: &str, id: &str, size: usize| {
        json!({ "Name": name, "Content": "eHh4".repeat(size / 3), "ContentType": kind,
                "ContentLength": size, "ContentID": id })
    };
    let body = json!({
        "Attachments": [
            file("signed <b>quote</b>.pdf", "application/pdf", "", 3 << 20),
            file("logo.png", "image/png", "logo@x", 20_000),
            file("IMG_1.jpg", "image/jpeg", "roof@x", 2 << 20),
        ],
        "FromFull": { "Email": "ada@example.com", "Name": "Ada" },
        "To": "f00d@inbound.postmarkapp.com", "Subject": "Quote", "MessageID": "in-files",
        "TextBody": "Here is the quote", "HtmlBody": LOGO_AND_PHOTO, "Headers": [],
    })
    .to_string();
    let mut req = from(
        "203.0.113.1",
        Method::POST,
        &format!("/h/{key}"),
        "application/json",
        body.as_bytes(),
    );
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("highwest:{password}"));
    req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Basic {auth}").parse().unwrap(),
    );
    assert_eq!(status(&t, req).await, StatusCode::OK);
    says_what_came(&t, ada).await;
}
