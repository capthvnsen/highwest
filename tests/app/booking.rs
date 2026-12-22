//! K2: public booking pages and manage links, as a stranger
//! meets them: signed out, with nothing in front. Made-up people; nothing is sent.

use super::calendar::{booking_form, day, kind, team};
use super::public::{answer, from, raw, served, visitor, with};
use super::*;
use axum::http::{HeaderMap, Method};
use highwest::calendar::{self, Booked, Customer, Request as Ask, TypeFields};
use highwest::engine;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use rusqlite::Connection;

const SAM: &str = "sam@example.com";
const KIM: &str = "kim@example.com";
const LEE: &str = "lee@example.com";
const URLENCODED: &str = "application/x-www-form-urlencoded";
const TAKEN: &str = "That time was just taken. Please pick another.";
const BUSY: &str = "Online booking is busy right now.";
const CLOSED: &str = "isn't available right now";
const BOOKINGS: &str = "SELECT count(*) FROM bookings WHERE cancelled_at IS NULL";

type Answer = (StatusCode, HeaderMap, String);

fn utc() -> TimeZone {
    TimeZone::get("Etc/UTC").unwrap()
}

fn at(date: Date, h: u16, m: u16) -> i64 {
    calendar::clock(date, h * 60 + m, &utc()).unwrap()
}

fn next() -> usize {
    static N: AtomicUsize = AtomicUsize::new(1);
    N.fetch_add(1, Ordering::SeqCst)
}

/// A new visitor's address, so one test's posts never use up another's allowance.
fn stranger() -> String {
    let n = next();
    format!("10.{}.{}.{}", n / 62_500, n / 250 % 250, n % 250 + 1)
}

/// A booking type these people are on, `takes` of them taking bookings; its id and public key.
async fn shop(t: &T, takes: &[&'static str], fields: TypeFields) -> (i64, String) {
    let takes = takes.to_vec();
    t.run(move |c| {
        team(c, &takes);
        db::set_setting(c, "business_name", "Lane & Co").unwrap();
        let id = calendar::save_type(c, None, &fields, ADMIN_ACTOR, 1)
            .unwrap()
            .unwrap();
        (id, calendar::booking_type(c, id).unwrap().unwrap().key)
    })
    .await
}

const ADMIN_ACTOR: &str = "person:admin@example.com";

fn open_kind(people: &[&str]) -> TypeFields {
    TypeFields {
        notice_minutes: 0,
        days_ahead: 60,
        ..kind(people)
    }
}

async fn visit(t: &T, path: &str) -> Answer {
    t.send(from(&stranger(), Method::GET, path, "text/plain", b""))
        .await
}

/// A post as the page's own form sends it.
fn own(peer: &str, path: &str, body: &str) -> Request<Body> {
    let req = from(peer, Method::POST, path, URLENCODED, body.as_bytes());
    with(with(req, "origin", ISS), "sec-fetch-site", "same-origin")
}

async fn send(t: &T, path: &str, body: &str) -> Answer {
    t.send(own(&stranger(), path, body)).await
}

fn location(a: &Answer) -> String {
    assert_eq!(a.0, StatusCode::SEE_OTHER, "{}", a.2);
    a.1[header::LOCATION].to_str().unwrap().to_owned()
}

/// The booking form's body, for a visitor of its own unless an email or phone is given.
fn form(start: i64, email: &str, phone: &str) -> String {
    let n = next();
    let email = match email {
        "" => format!("v{n}@example.com"),
        e => e.to_owned(),
    };
    let phone = match phone {
        "" => format!("+4420{n:08}"),
        p => p.to_owned(),
    };
    format!(
        "key=visitor-request-{n:08}&at={start}&tz=UTC&name=Ada+Lane&email={}&phone={}",
        fe(&email),
        fe(&phone)
    )
}

async fn book(t: &T, key: &str, start: i64) -> String {
    location(&send(t, &format!("/b/{key}"), &form(start, "", "")).await)
}

/// The manage link's path, without what the address says just happened.
fn link(to: &str) -> String {
    to.split('?').next().unwrap().to_owned()
}

/// The addresses of a page's links, as a browser reads them.
fn links(page: &str) -> Vec<String> {
    page.split("href=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().replace("&amp;", "&"))
        .collect()
}

/// The times a page offers, as instants.
fn offered(page: &str) -> Vec<i64> {
    links(page)
        .iter()
        .filter_map(|l| l.split("&at=").nth(1)?.parse().ok())
        .collect()
}

/// What a browser without script sends for the page's posting form: its named inputs.
fn filled(page: &str, typed: &[(&str, &str)]) -> String {
    let form = &page[page.find("method=\"post\"").expect("a form")..];
    let form = &form[..form.find("</form>").unwrap()];
    let attr = |tag: &str, name: &str| {
        tag.split_once(&format!(" {name}=\""))
            .map(|(_, rest)| rest.split('"').next().unwrap().to_owned())
    };
    let mut fields: Vec<(String, String)> = form
        .split('<')
        .filter(|tag| tag.starts_with("input") && !tag.contains("type=\"checkbox\""))
        .filter_map(|tag| Some((attr(tag, "name")?, attr(tag, "value").unwrap_or_default())))
        .collect();
    for (name, value) in typed {
        fields.retain(|(n, _)| n != name);
        fields.push(((*name).to_owned(), (*value).to_owned()));
    }
    fields
        .iter()
        .map(|(n, v)| format!("{}={}", fe(n), fe(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn visitor_booking(type_id: i64, start: i64, email: &str, phone: &str) -> Ask {
    Ask {
        type_id,
        person: None,
        start,
        customer: Customer::Visitor {
            notes: String::new(),
            name: "Ada Lane".into(),
            email: email.into(),
            phone: phone.into(),
            consent: false,
            zone: "UTC".into(),
        },
        key: format!("visitor-request-{:08}", next()),
        email_customer: true,
    }
}

/// Books as a visitor straight through the rules, past the limits on one address.
fn straight(c: &Connection, type_id: i64, start: i64, now: i64) -> Result<i64, &'static str> {
    let n = next();
    let r = visitor_booking(
        type_id,
        start,
        &format!("s{n}@example.com"),
        &format!("+4430{n:08}"),
    );
    match calendar::book(
        c,
        &r,
        &calendar::visitor_actor(type_id),
        now,
        &Default::default(),
    )
    .unwrap()
    {
        Ok(Booked::New(id) | Booked::Again(id)) => Ok(id),
        Err(why) => Err(why.field),
    }
}

// ---- Booking ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_picks_a_time_and_books_with_the_pages_alone() {
    let t = setup().await;
    let (_, key) = shop(
        &t,
        &[SAM],
        TypeFields {
            details: "A short talk.".into(),
            place: "12 Main Street".into(),
            ..open_kind(&[SAM])
        },
    )
    .await;
    let path = format!("/b/{key}");
    let (status, h, week) = visit(&t, &path).await;
    assert_eq!(status, StatusCode::OK, "{week}");
    for said in [
        "Lane &amp; Co",
        "Intro",
        "30 minutes",
        "A short talk.",
        "Where: 12 Main Street",
        "Pick a time",
        "Time zone",
        "Later",
        // Beside the times, not only in the box above them.
        "Times in ",
    ] {
        assert!(week.contains(said), "{said}: {week}");
    }
    assert_eq!(h[header::REFERRER_POLICY], "strict-origin");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let policy = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(
        policy.starts_with("default-src 'none'; style-src 'sha256-")
            && policy.contains("script-src 'sha256-"),
        "{policy}"
    );
    let tomorrow = at(day(1), 10, 0);
    assert!(offered(&week).contains(&tomorrow), "{week}");

    let (_, _, details) = visit(&t, &format!("{path}?tz=UTC&at={tomorrow}")).await;
    assert!(
        details.contains("Your details") && details.contains("at 10:00 AM"),
        "{details}"
    );
    assert!(
        details.contains("aria-describedby=\"phone-why\"")
            && details.contains("So you can be reached about this booking."),
        "{details}"
    );
    let body = filled(
        &details,
        &[
            ("name", "Ada Lane"),
            ("email", "Ada@Example.com"),
            ("phone", "(415) 555-0134"),
        ],
    );
    let to = location(&send(&t, &path, &body).await);
    assert!(to.starts_with("/b/m/") && to.contains("?booked=1&"), "{to}");
    let (status, _, page) = visit(&t, &to).await;
    assert_eq!(status, StatusCode::OK);
    for said in [
        "You're booked",
        "at 10:00 AM",
        "Intro",
        "Where: 12 Main Street",
        "With Sam",
        "Add to calendar",
        "Reschedule",
        "Cancel booking",
        "Keep this page's link to change or cancel your booking.",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }
    assert!(!page.contains("emailed") && !page.contains("<script"));
    // The business's email setup is for its staff, not the visitor.
    assert!(
        !page.contains("available") && !page.contains("role=\"alert\""),
        "{page}"
    );
    let row = t
        .sql_text("SELECT source || ' ' || length(token) || ' ' || email || ' ' || phone || ' ' || visitor_zone FROM bookings")
        .await;
    assert_eq!(row, "public 22 ada@example.com +14155550134 UTC");
    assert_eq!(
        t.sql_text("SELECT source || ' ' || first_name || ' ' || last_name FROM contacts")
            .await,
        "form Ada Lane"
    );
    // A stranger's doing, so whatever follows from it waits for a person; K3 sends, not this.
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM events WHERE type = 'contact_added' AND cause = 'form'")
            .await,
        1
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM messages").await, 0);
    let (_, timeline) = t.page_of("/contacts/1", "admin").await;
    assert!(timeline.contains("A visitor"), "{timeline}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_tap_a_refresh_and_a_retry_book_once() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM, KIM], open_kind(&[SAM, KIM])).await;
    let path = format!("/b/{key}");
    let body = form(at(day(3), 10, 0), "", "");
    let peer = stranger();
    let (a, b) = tokio::join!(
        t.send(own(&peer, &path, &body)),
        t.send(own(&peer, &path, &body))
    );
    let later = t.send(own(&peer, &path, &body)).await;
    assert_eq!(location(&a), location(&b));
    assert_eq!(location(&a), location(&later));
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
}

async fn rush(people: &[&'static str], take_turns: bool) -> (T, Vec<Answer>) {
    let t = Arc::new(setup().await);
    let fields = TypeFields {
        take_turns,
        ..open_kind(people)
    };
    let (_, key) = shop(&t, people, fields).await;
    let start = at(day(3), 10, 0);
    let tasks: Vec<_> = (0..50)
        .map(|_| {
            let (t, path) = (t.clone(), format!("/b/{key}"));
            tokio::spawn(async move { send(&t, &path, &form(start, "", "")).await })
        })
        .collect();
    let mut answers = Vec::new();
    for task in tasks {
        answers.push(task.await.unwrap());
    }
    (Arc::into_inner(t).unwrap(), answers)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_visitors_tapping_one_time_at_once_book_it_once_for_each_free_person() {
    for (people, take_turns) in [
        (&[SAM][..], false),
        (&[SAM, KIM, LEE][..], false),
        (&[SAM, KIM, LEE][..], true),
    ] {
        let (t, answers) = rush(people, take_turns).await;
        let booked = answers
            .iter()
            .filter(|a| a.0 == StatusCode::SEE_OTHER)
            .count();
        let taken = answers
            .iter()
            .filter(|a| a.0 == StatusCode::CONFLICT && a.2.contains(TAKEN))
            .count();
        assert_eq!((booked, taken), (people.len(), 50 - people.len()));
        assert_eq!(t.sql_i64(BOOKINGS).await, people.len() as i64);
        assert_eq!(
            t.sql_i64("SELECT count(DISTINCT person_email) FROM bookings")
                .await,
            people.len() as i64
        );
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM contacts").await,
            people.len() as i64,
            "a refused visitor leaves nothing"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_time_the_server_offers_itself_can_be_booked() {
    let t = setup().await;
    let (_, key) = shop(
        &t,
        &[SAM],
        TypeFields {
            notice_minutes: 240,
            days_ahead: 10,
            ..kind(&[SAM])
        },
    )
    .await;
    // Kim is on the type too and keeps the same hours, but takes no bookings.
    t.run(|c| {
        let hours = (0..7).map(|d| (d, 540, 1020)).collect();
        calendar::save_hours(c, KIM, false, &hours, ADMIN_ACTOR, 1)
            .unwrap()
            .unwrap();
        let id = 1;
        let mut f = calendar::booking_type(c, id).unwrap().unwrap().fields;
        f.people.push(KIM.into());
        calendar::save_type(c, Some(id), &f, ADMIN_ACTOR, 1)
            .unwrap()
            .unwrap();
    })
    .await;
    let path = format!("/b/{key}");
    // Neither a time inside the notice nor one past the days ahead is offered.
    let soonest = highwest::now_ms() + 240 * 60_000;
    let (_, _, first) = visit(&t, &format!("{path}?tz=UTC")).await;
    assert!(offered(&first).iter().all(|at| *at >= soonest), "{first}");
    let (_, _, end) = visit(&t, &format!("{path}?tz=UTC&from={}", day(9))).await;
    assert!(offered(&end).contains(&at(day(10), 9, 0)), "{end}");
    assert!(
        offered(&end).iter().all(|a| *a < at(day(11), 0, 0)),
        "{end}"
    );
    let d = day(3);
    t.page_post(
        "/calendar/block",
        "admin",
        &format!("person={}&from={d}T11%3A00&until={d}T12%3A00", fe(SAM)),
    )
    .await;
    let (_, _, week) = visit(&t, &format!("{path}?tz=UTC&from={d}")).await;
    let times = offered(&week);
    assert!(times.contains(&at(d, 10, 30)) && times.contains(&at(d, 12, 0)));
    assert!(!times.contains(&at(d, 11, 0)) && !times.contains(&at(d, 11, 30)));
    for start in [
        at(d, 10, 7),
        at(d, 11, 0),
        at(d, 8, 0),
        at(day(-1), 10, 0),
        at(day(11), 10, 0),
        highwest::now_ms() + 60_000,
        i64::MAX,
        -1,
    ] {
        let a = send(&t, &path, &form(start, "", "")).await;
        assert_eq!(a.0, StatusCode::CONFLICT, "{start}: {}", a.2);
        assert!(a.2.contains("Pick a time"), "{start}: {}", a.2);
    }
    let (_, _, page) = visit(&t, &format!("{path}?tz=UTC&at={}", at(d, 11, 0))).await;
    assert!(page.contains(TAKEN), "{page}");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM bookings WHERE kind = 'booking'")
            .await,
        0
    );
    // What was typed comes back with the field that is wrong, and the same form key.
    let good = form(at(d, 10, 0), "", "");
    for (wrong, said) in [
        ("&name=%20%0D%0A", "Enter your name"),
        ("&email=nope", "Check the email address."),
        ("&phone=", "Enter your phone number."),
        ("&phone=12", "Check the phone number."),
    ] {
        let name = wrong.split('=').next().unwrap();
        let body: Vec<&str> = good
            .split('&')
            .filter(|p| !p.starts_with(&name[1..]))
            .collect();
        let a = send(&t, &path, &format!("{}{wrong}", body.join("&"))).await;
        assert_eq!(a.0, StatusCode::UNPROCESSABLE_ENTITY, "{wrong}: {}", a.2);
        assert!(a.2.contains(said), "{wrong}: {}", a.2);
        assert!(a.2.contains("name=\"key\" value=\"visitor-request-"));
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM bookings WHERE kind = 'booking'")
            .await,
        0
    );
}

// ---- The public booking caps -----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitor_has_sixty_views_a_minute_and_ten_posts_an_hour() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let view = |peer: &str| from(peer, Method::GET, &path, "text/plain", b"");
    for _ in 0..60 {
        assert_eq!(t.send(view("192.0.2.1")).await.0, StatusCode::OK);
    }
    let over = t.send(view("192.0.2.1")).await;
    assert_eq!(over.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(over.1[header::RETRY_AFTER], "60");
    assert_eq!(t.send(view("192.0.2.2")).await.0, StatusCode::OK);
    // Posts are counted apart from views, and an IPv6 /64 is one visitor.
    let post = |peer: &str| own(peer, &path, "at=1");
    for n in 0..10 {
        let peer = format!("[2001:db8:1:2::{n}]");
        assert_eq!(
            t.send(post(&peer)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{n}"
        );
    }
    assert_eq!(
        t.send(post("[2001:db8:1:2::99]")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        t.send(post("[2001:db8:1:3::1]")).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosts_visitor_statement_counts_on_booking_pages_and_opens_nothing() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let signed = |bucket: &str, path: &str| {
        let req = from("192.0.2.9", Method::GET, path, "text/plain", b"");
        with(req, "x-tent-identity", &visitor(&t, bucket))
    };
    for _ in 0..60 {
        assert_eq!(t.send(signed("one", &path)).await.0, StatusCode::OK);
    }
    assert_eq!(
        t.send(signed("one", &path)).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(t.send(signed("two", &path)).await.0, StatusCode::OK);
    for other in [
        "/calendar",
        "/calendar/types",
        "/contacts",
        "/b",
        "/_bw/wake-at",
    ] {
        assert_eq!(
            t.send(signed("two", other)).await.0,
            StatusCode::UNAUTHORIZED,
            "{other}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_email_or_phone_holds_three_upcoming_bookings_and_hears_only_busy() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let d = day(4);
    let mut links = Vec::new();
    for (i, h) in [9u16, 10, 11].into_iter().enumerate() {
        let a = send(&t, &path, &form(at(d, h, 0), "one@example.com", "")).await;
        links.push(location(&a));
        let a = send(&t, &path, &form(at(d, h, 30), "", "(415) 555-0100")).await;
        assert_eq!(a.0, StatusCode::SEE_OTHER, "{i}");
    }
    let (_, today) = t.page_of("/today", "member").await;
    assert!(!today.contains("Online booking was limited"));
    let by_email = send(&t, &path, &form(at(d, 13, 0), "ONE@example.com", "")).await;
    let by_phone = send(&t, &path, &form(at(d, 14, 0), "", "+1 415 555 0100")).await;
    for a in [&by_email, &by_phone] {
        assert_eq!(a.0, StatusCode::TOO_MANY_REQUESTS);
        for said in [
            "You already have bookings coming up",
            "Lane &amp; Co takes at most three bookings at a time online.",
            "use the link in your booking email or the page you saved.",
            "Back to booking",
        ] {
            assert!(a.2.contains(said), "{said}: {}", a.2);
        }
        assert!(!a.2.contains(BUSY), "{}", a.2);
    }
    // The same page whether the email or the phone matched, so it says which neither was.
    assert_eq!(by_email.2, by_phone.2);
    assert_eq!(t.sql_i64(BOOKINGS).await, 6);
    // One address reaching its own limit is nothing for staff to act on.
    let (_, today) = t.page_of("/today", "member").await;
    assert!(!today.contains("Online booking was limited"), "{today}");
    // One cancelled makes room.
    let manage = link(&links[0]);
    let (_, _, confirm) = visit(&t, &format!("{manage}?do=cancel")).await;
    location(&send(&t, &manage, &filled(&confirm, &[])).await);
    location(&send(&t, &path, &form(at(d, 13, 0), "one@example.com", "")).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bookings_coming_up_page_reads_plainly_without_a_business_name() {
    let t = setup().await;
    let (id, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let now = highwest::now_ms();
    t.run(move |c| {
        db::set_setting(c, "business_name", "").unwrap();
        for h in [9, 10, 11] {
            let r = visitor_booking(id, at(day(4), h, 0), "one@example.com", "+14155550100");
            assert!(matches!(
                calendar::book(
                    c,
                    &r,
                    &calendar::visitor_actor(id),
                    now,
                    &Default::default()
                ),
                Ok(Ok(_))
            ));
        }
    })
    .await;
    let a = send(
        &t,
        &format!("/b/{key}"),
        &form(at(day(4), 13, 0), "one@example.com", ""),
    )
    .await;
    assert_eq!(a.0, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        a.2.contains("This business takes at most three bookings at a time online."),
        "{}",
        a.2
    );
    assert!(!a.2.contains("Lane &amp; Co"), "{}", a.2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_whole_app_takes_thirty_public_bookings_an_hour() {
    let t = setup().await;
    let (id, key) = shop(&t, &[SAM, KIM, LEE], open_kind(&[SAM, KIM, LEE])).await;
    let now = highwest::now_ms();
    t.run(move |c| {
        for n in 0..30u16 {
            straight(
                c,
                id,
                at(day(2 + i64::from(n / 10)), 9 + n % 8, 30 * (n / 8 % 2)),
                now,
            )
            .unwrap();
        }
        assert_eq!(straight(c, id, at(day(9), 9, 0), now), Err("cap"));
        // Staff are not limited.
        let staff = Ask {
            customer: Customer::New {
                name: "Bo".into(),
                email: None,
                phone: None,
            },
            ..visitor_booking(id, at(day(9), 9, 0), "", "")
        };
        calendar::book(c, &staff, ADMIN_ACTOR, now, &Default::default())
            .unwrap()
            .unwrap();
    })
    .await;
    let a = send(&t, &format!("/b/{key}"), &form(at(day(9), 10, 0), "", "")).await;
    assert!(
        a.0 == StatusCode::TOO_MANY_REQUESTS && a.2.contains(BUSY),
        "{}",
        a.2
    );
    assert!(
        t.page_of("/today", "admin")
            .await
            .1
            .contains("Online booking was limited")
    );
    // The line on Today goes after a day.
    t.sql("UPDATE settings SET value = '1' WHERE key = 'booking_limited_at'")
        .await;
    assert!(
        !t.page_of("/today", "admin")
            .await
            .1
            .contains("Online booking was limited")
    );
    // An hour on, there is room again.
    t.sql("UPDATE bookings SET created_at = created_at - 3600001")
        .await;
    location(&send(&t, &format!("/b/{key}"), &form(at(day(9), 10, 0), "", "")).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_person_takes_fifteen_public_bookings_a_day_and_staff_are_not_held_to_it() {
    let t = setup().await;
    let (id, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let d = day(5);
    let now = highwest::now_ms();
    let other = t
        .run(move |c| {
            for n in 0..15u16 {
                straight(
                    c,
                    id,
                    at(d, 9 + n / 2, 30 * (n % 2)),
                    now - 7_200_000 * i64::from(n % 2),
                )
                .unwrap();
            }
            straight(c, id, at(day(6), 9, 0), now).unwrap()
        })
        .await;
    let last = at(d, 16, 30);
    let a = send(&t, &format!("/b/{key}"), &form(last, "", "")).await;
    assert!(
        a.0 == StatusCode::TOO_MANY_REQUESTS && a.2.contains(BUSY),
        "{}",
        a.2
    );
    // Nor can a booking be moved onto that day.
    let token = t
        .sql_text(&format!("SELECT token FROM bookings WHERE id = {other}"))
        .await;
    let a = send(
        &t,
        &format!("/b/m/{token}"),
        &format!("do=move&revision=1&at={last}&tz=UTC"),
    )
    .await;
    assert!(
        a.0 == StatusCode::TOO_MANY_REQUESTS && a.2.contains(BUSY),
        "{}",
        a.2
    );
    // Someone else on the type takes what is left, and staff book the first person past it.
    t.run(move |c| {
        team(c, &[KIM]);
        let mut f = calendar::booking_type(c, id).unwrap().unwrap().fields;
        f.people.push(KIM.into());
        calendar::save_type(c, Some(id), &f, ADMIN_ACTOR, 1)
            .unwrap()
            .unwrap();
    })
    .await;
    location(&send(&t, &format!("/b/{key}"), &form(last, "", "")).await);
    assert_eq!(
        t.sql_text(&format!(
            "SELECT person_email FROM bookings WHERE start_at = {last}"
        ))
        .await,
        KIM
    );
    let (status, to) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, d, "16:30", "Bo"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_filled_hidden_field_books_nothing_and_four_kilobytes_is_the_most_read() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let start = at(day(3), 10, 0);
    let a = send(&t, &path, &format!("{}&website=x", form(start, "", ""))).await;
    assert_eq!(a.0, StatusCode::OK);
    assert!(a.2.contains("That didn't go through"), "{}", a.2);
    assert!(!a.2.contains("booked"));
    let big = format!("{}&pad={}", form(start, "", ""), "a".repeat(4 * 1024));
    assert_eq!(send(&t, &path, &big).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(t.sql_i64("SELECT count(*) FROM bookings").await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_from_another_site_is_refused_and_writes_nothing() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let manage = link(&book(&t, &key, at(day(3), 10, 0)).await);
    let posts = [
        (format!("/b/{key}"), form(at(day(3), 11, 0), "", "")),
        (manage, "do=cancel&revision=1".to_owned()),
    ];
    for (path, body) in &posts {
        for (origin, site) in [
            (None, None),
            (None, Some("same-origin")),
            (Some("https://elsewhere.example"), None),
            (Some("null"), None),
            (Some(ISS), Some("cross-site")),
            (Some(ISS), Some("same-site")),
        ] {
            let mut req = from(&stranger(), Method::POST, path, URLENCODED, body.as_bytes());
            if let Some(o) = origin {
                req = with(req, "origin", o);
            }
            if let Some(s) = site {
                req = with(req, "sec-fetch-site", s);
            }
            let a = t.send(req).await;
            assert_eq!(a.0, StatusCode::FORBIDDEN, "{origin:?} {site:?}");
        }
    }
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
    // Refused ones use up nothing of the visitor's own allowance.
    let from_elsewhere = || {
        let req = from("192.0.2.50", Method::POST, &posts[0].0, URLENCODED, b"at=1");
        with(req, "origin", "https://elsewhere.example")
    };
    for _ in 0..12 {
        t.send(from_elsewhere()).await;
    }
    let a = t.send(own("192.0.2.50", &posts[0].0, &posts[0].1)).await;
    assert_eq!(a.0, StatusCode::SEE_OTHER, "{}", a.2);
}

// ---- Links, pages and what they hold ------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_any_booking_page_changes_nothing() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let manage = link(&book(&t, &key, at(day(3), 10, 0)).await);
    let free = at(day(3), 14, 0);
    let before = t.sql_i64("SELECT total_changes()").await;
    for path in [
        format!("/b/{key}"),
        format!("/b/{key}?tz=UTC&from={}&next=1", day(20)),
        format!("/b/{key}?tz=UTC&at={free}"),
        format!("/b/{key}?at={free}&name=x&email=a%40example.com&phone=4155550100"),
        manage.clone(),
        format!("{manage}?booked=1"),
        format!("{manage}?do=cancel&revision=1"),
        format!("{manage}?do=move"),
        format!("{manage}?do=move&at={free}&revision=1"),
        format!("{manage}?do=ics"),
    ] {
        for method in [Method::GET, Method::HEAD] {
            let a = t
                .send(from(&stranger(), method.clone(), &path, "text/plain", b""))
                .await;
            assert_eq!(a.0, StatusCode::OK, "{method} {path}: {}", a.2);
            assert_eq!(a.1[header::REFERRER_POLICY], "strict-origin", "{path}");
        }
    }
    assert_eq!(t.sql_i64("SELECT total_changes()").await, before);
    let put = from(&stranger(), Method::PUT, &manage, URLENCODED, b"do=cancel");
    assert_eq!(t.send(put).await.0, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(t.sql_i64("SELECT total_changes()").await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_manage_link_gets_one_identical_page_whatever_it_is() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let deleted = link(&book(&t, &key, at(day(3), 10, 0)).await);
    let (status, _) = t
        .page_post("/contacts/1/delete", "admin", "name=Ada+Lane")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let mut answers = Vec::new();
    let paths = [
        deleted,
        format!("/b/m/{}", "A".repeat(22)),
        "/b/m/x".into(),
        format!("/b/m/{key}"),
        format!("/b/m/{}", "z".repeat(64)),
    ];
    for path in &paths {
        for query in ["", "?do=cancel", "?do=move&tz=UTC", "?do=ics", "?booked=1"] {
            answers.push(visit(&t, &format!("{path}{query}")).await);
        }
        for body in ["do=cancel&revision=1", "do=move&revision=1&at=1", ""] {
            answers.push(send(&t, path, body).await);
        }
    }
    answers.push(visit(&t, &format!("/b/{}", "A".repeat(22))).await);
    for a in &answers {
        assert_eq!(a.0, StatusCode::NOT_FOUND);
        assert_eq!(a.2, answers[0].2);
        assert_eq!(a.1, answers[0].1);
    }
    assert!(answers[0].2.contains("This page doesn't exist."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_page_behind_a_manage_link_holds_a_name_email_or_phone() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let start = at(day(3), 10, 0);
    let body = format!(
        "key=visitor-request-private&at={start}&tz=UTC&name=Zelda+Quimby&email=zq%40example.org&phone=%2B442079460321"
    );
    let manage = link(&location(&send(&t, &format!("/b/{key}"), &body).await));
    for query in [
        "",
        "?booked=1",
        "?do=cancel",
        "?do=move",
        &format!("?do=move&at={}", at(day(3), 14, 0)),
        "?do=ics",
    ] {
        let (status, _, page) = visit(&t, &format!("{manage}{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}");
        for secret in ["Zelda", "Quimby", "zq@", "79460321", "Poe", "sam@"] {
            assert!(!page.contains(secret), "{query} {secret}: {page}");
        }
    }
    // A person with no name of their own is not shown by their address.
    t.sql("UPDATE staff SET name = '' WHERE email = 'sam@example.com'")
        .await;
    let (_, _, page) = visit(&t, &manage).await;
    assert!(!page.contains("sam@") && !page.contains("With "), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hostile_name_stays_text_and_reaches_no_public_page_or_calendar_file() {
    let t = setup().await;
    let (_, key) = shop(
        &t,
        &[SAM],
        TypeFields {
            name: "Intro, first; <b>one</b>".into(),
            place: "12 Main Street, Room 2; back\\door".into(),
            ..open_kind(&[SAM])
        },
    )
    .await;
    let start = at(day(3), 10, 0);
    let hostile = "<script>alert(1)</script>\r\nBEGIN:VEVENT\u{202e}\u{0}";
    let body = format!(
        "key=visitor-request-hostile&at={start}&tz=UTC&name={}&email=h%40example.com&phone=4155550177",
        fe(hostile)
    );
    // A refused form shows what was typed, inert.
    let refused = send(
        &t,
        &format!("/b/{key}"),
        &body.replace("h%40example.com", "x"),
    )
    .await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.2.contains("&lt;script&gt;") && !refused.2.contains("<script>alert"));
    let manage = link(&location(&send(&t, &format!("/b/{key}"), &body).await));
    let (_, _, page) = visit(&t, &manage).await;
    let (_, h, file) = visit(&t, &format!("{manage}?do=ics")).await;
    assert!(
        !page.contains("alert") && !page.contains("<b>one"),
        "{page}"
    );
    assert!(!file.contains("alert"), "{file}");
    let stored = t
        .sql_text("SELECT first_name || ' ' || last_name FROM contacts")
        .await;
    assert!(
        !stored.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{stored:?}"
    );
    for path in ["/contacts/1", "/calendar/bookings/1", "/today"] {
        let (_, body) = t.page_of(path, "admin").await;
        assert!(!body.contains("<script>alert"), "{path}");
    }
    assert_eq!(h[header::CONTENT_TYPE], "text/calendar; charset=utf-8");
    assert_eq!(
        h[header::CONTENT_DISPOSITION],
        "attachment; filename=\"booking.ics\""
    );
    let unfolded = file.replace("\r\n ", "");
    let stamp = |ms: i64| {
        jiff::Timestamp::from_millisecond(ms)
            .unwrap()
            .strftime("%Y%m%dT%H%M%SZ")
            .to_string()
    };
    for line in [
        "BEGIN:VCALENDAR".to_owned(),
        format!("DTSTART:{}", stamp(start)),
        format!("DTEND:{}", stamp(start + 1_800_000)),
        // The type's name is the admin's own: kept as typed in the file, escaped on a page.
        "SUMMARY:Intro\\, first\\; <b>one</b>\\, Lane & Co".to_owned(),
        "LOCATION:12 Main Street\\, Room 2\\; back\\\\door".to_owned(),
        "END:VCALENDAR".to_owned(),
    ] {
        assert!(unfolded.contains(&format!("{line}\r\n")), "{line}: {file}");
    }
    assert_eq!(unfolded.matches("BEGIN:VEVENT").count(), 1);
    assert!(!file.contains(manage.rsplit('/').next().unwrap()));
}

// ---- Contacts -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitor_never_overwrites_a_contact_and_consents_only_for_a_new_one() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    t.sql(
        "INSERT INTO contacts (first_name, last_name, email, phone, company, source, created_at, updated_at) VALUES
           ('Ada', 'Lane', 'ada@example.com', NULL, '', 'manual', 1, 1),
           ('Bo', 'Reed', NULL, '+14155550111', '', 'manual', 1, 1),
           ('', '', 'blank@example.com', NULL, '', 'manual', 1, 1)",
    )
    .await;
    let d = day(3);
    let post = async |h: u16, name: &str, email: &str, phone: &str, extra: &str| {
        let body = format!(
            "key=visitor-request-contact{h:02}&at={}&tz=UTC&name={}&email={}&phone={}{extra}",
            at(d, h, 0),
            fe(name),
            fe(email),
            fe(phone)
        );
        location(&send(&t, &path, &body).await);
    };
    // The email's contact, though the phone is another's: nothing on either changes.
    post(
        9,
        "Mallory Eve",
        "ada@example.com",
        "415 555 0111",
        "&consent=yes",
    )
    .await;
    assert_eq!(
        t.sql_text("SELECT first_name || ' ' || last_name || ' ' || coalesce(phone, '-') || ' ' || coalesce(text_consent, '-') FROM contacts WHERE id = 1")
            .await,
        "Ada Lane - none"
    );
    assert_eq!(
        t.sql_i64("SELECT contact_id FROM bookings ORDER BY id DESC")
            .await,
        1
    );
    let note = t
        .sql_text("SELECT body FROM notes WHERE contact_id = 1")
        .await;
    assert_eq!(
        note,
        "Booked online with the name Mallory Eve, the phone +14155550111."
    );
    // By phone alone: no email is attached to it.
    post(
        10,
        "Cy Poe",
        "new@example.com",
        "415 555 0111",
        "&consent=yes",
    )
    .await;
    assert_eq!(
        t.sql_text("SELECT first_name || ' ' || coalesce(email, '-') || ' ' || text_consent FROM contacts WHERE id = 2")
            .await,
        "Bo - none",
        "a contact that was there takes no consent from a stranger"
    );
    // A blank name is filled, as a form fills it.
    post(11, "Dee Fox", "blank@example.com", "415 555 0122", "").await;
    assert_eq!(
        t.sql_text("SELECT first_name || ' ' || last_name || ' ' || coalesce(phone, '-') FROM contacts WHERE id = 3")
            .await,
        "Dee Fox -"
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 3);
    // A look-alike address neither matches nor lands on a contact.
    post(12, "Eve Lane", "\u{430}da@example.com", "415 555 0133", "").await;
    assert_eq!(
        t.sql_text("SELECT coalesce(email, '-') || ' ' || phone || ' ' || coalesce(text_consent, '-') FROM contacts WHERE id = 4")
            .await,
        "- +14155550133 none",
        "unticked gives no consent"
    );
    post(
        13,
        "Fay Orr",
        "fay@example.com",
        "(415) 555-0144",
        "&consent=yes",
    )
    .await;
    assert_eq!(
        t.sql_text("SELECT text_consent || ' ' || text_consent_phone FROM contacts WHERE id = 5")
            .await,
        "yes +14155550144"
    );
    // Eleven digits led by 1 with no "+" are read as +1 and the ticked box is consent, as ten are.
    post(
        14,
        "Gil Ray",
        "gil@example.com",
        "1 (415) 555-0155",
        "&consent=yes",
    )
    .await;
    assert_eq!(
        t.sql_text("SELECT phone || ' ' || text_consent FROM contacts WHERE id = 6")
            .await,
        "+14155550155 yes"
    );
    let why = t
        .sql_text("SELECT text_consent_note FROM contacts WHERE id = 5")
        .await;
    assert!(
        why.starts_with("Intro booking page, ")
            && why.ends_with("\u{201c}I agree to receive text messages.\u{201d}"),
        "{why}"
    );
}

// ---- Managing a booking -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitor_moves_and_cancels_with_the_link_alone() {
    let t = setup().await;
    let (id, key) = shop(&t, &[SAM, KIM], open_kind(&[SAM, KIM])).await;
    let d = day(3);
    let (ten, two) = (at(d, 10, 0), at(d, 14, 0));
    let manage = link(&book(&t, &key, ten).await);
    let person = t.sql_text("SELECT person_email FROM bookings").await;
    let (_, _, week) = visit(&t, &format!("{manage}?do=move&tz=UTC&from={d}")).await;
    assert!(offered(&week).contains(&two) && !offered(&week).contains(&ten));
    let (_, _, confirm) = visit(&t, &format!("{manage}?do=move&tz=UTC&at={two}")).await;
    assert!(confirm.contains("Confirm new time") && confirm.contains("at 2:00 PM"));
    let body = filled(&confirm, &[]);
    let to = location(&send(&t, &manage, &body).await);
    assert!(to.contains("done=moved"), "{to}");
    let moved = visit(&t, &to).await.2;
    assert!(
        moved.contains("Your new time is booked")
            && moved.contains("Keep this page's link")
            && !moved.contains("available")
            && !moved.contains("role=\"alert\""),
        "{moved}"
    );
    // Whoever had it keeps it, and sending the same answer again says the same.
    location(&send(&t, &manage, &body).await);
    assert_eq!(
        t.sql_text("SELECT person_email || ' ' || revision || ' ' || start_at FROM bookings")
            .await,
        format!("{person} 2 {two}")
    );
    // Onto a taken time: the booking stays as it was.
    t.run(move |c| {
        for _ in 0..2 {
            straight(c, id, at(d, 16, 0), highwest::now_ms()).unwrap();
        }
    })
    .await;
    let a = send(
        &t,
        &manage,
        &format!("do=move&revision=2&tz=UTC&at={}", at(d, 16, 0)),
    )
    .await;
    assert!(
        a.0 == StatusCode::CONFLICT && a.2.contains(TAKEN),
        "{}",
        a.2
    );
    // A page from before a change cannot cancel over it.
    let a = send(&t, &manage, "do=cancel&revision=1").await;
    assert!(
        a.0 == StatusCode::CONFLICT
            && a.2
                .contains("This booking has changed since you opened that page."),
        "{}",
        a.2
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM bookings WHERE start_at = {two} AND cancelled_at IS NULL"
        ))
        .await,
        1
    );
    let (_, _, confirm) = visit(&t, &format!("{manage}?do=cancel")).await;
    assert!(confirm.contains(">Cancel booking</button>") && confirm.contains("Keep booking"));
    let body = filled(&confirm, &[]);
    location(&send(&t, &manage, &body).await);
    let to = location(&send(&t, &manage, &body).await);
    // A calm page: nothing red that reads as if the cancel failed.
    let done = visit(&t, &to).await.2;
    assert!(
        done.contains("Cancelled") && !done.contains("role=\"alert\"") && !done.contains("email"),
        "{done}"
    );
    let (_, _, page) = visit(&t, &manage).await;
    assert!(
        page.contains("Cancelled") && page.contains("Book again"),
        "{page}"
    );
    assert!(links(&page).contains(&format!("/b/{key}")));
    assert!(!page.contains("Reschedule") && !page.contains("Add to calendar"));
    assert!(
        !visit(&t, &format!("{manage}?do=ics"))
            .await
            .2
            .contains("VCALENDAR")
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE actor LIKE 'booking:%' AND action IN ('rescheduled a booking', 'cancelled a booking')")
            .await,
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_the_start_a_booking_is_read_only() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let manage = link(&book(&t, &key, at(day(3), 10, 0)).await);
    t.sql("UPDATE bookings SET start_at = 1000, end_at = 1801000")
        .await;
    for query in ["", "?do=cancel", "?do=move", "?booked=1"] {
        let (status, _, page) = visit(&t, &format!("{manage}{query}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !page.contains("Reschedule") && !page.contains("Cancel booking"),
            "{page}"
        );
        assert!(!page.contains("method=\"post\""), "{page}");
    }
    for body in [
        "do=cancel&revision=1".to_owned(),
        format!("do=move&revision=1&at={}", at(day(3), 11, 0)),
    ] {
        let a = send(&t, &manage, &body).await;
        assert!(
            a.0 == StatusCode::CONFLICT && a.2.contains("already started"),
            "{}",
            a.2
        );
    }
    assert_eq!(t.sql_i64("SELECT revision FROM bookings").await, 1);
}

// ---- When the pages are shut --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_copy_closes_every_booking_page_until_a_person_resumes() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let manage = link(&book(&t, &key, at(day(3), 10, 0)).await);
    let marker = t.state.restore_marker.clone();
    std::fs::write(&marker, "x").unwrap();
    t.run(move |c| engine::pause_if_restored(c, &marker, highwest::now_ms()).unwrap())
        .await;
    let path = format!("/b/{key}");
    for a in [
        visit(&t, &path).await,
        visit(&t, &manage).await,
        visit(&t, &format!("{manage}?do=ics")).await,
        visit(&t, "/b/m/nothing").await,
        send(&t, &path, &form(at(day(3), 11, 0), "", "")).await,
        send(&t, &manage, "do=cancel&revision=1").await,
    ] {
        assert_eq!(a.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(a.2.contains(CLOSED), "{}", a.2);
    }
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
    let (_, today) = t.page_of("/today", "admin").await;
    assert!(
        today.contains(
            "Online booking is closed until then. Check recent bookings before resuming."
        ),
        "{today}"
    );
    let (status, _) = t.page_post("/workflows/resume", "admin", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(visit(&t, &manage).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_type_that_is_off_or_that_nobody_takes_says_so() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let manage = link(&book(&t, &key, at(day(3), 10, 0)).await);
    let off = "This booking page isn't taking bookings right now.";
    for shut in [
        "UPDATE booking_types SET enabled = 0",
        "UPDATE booking_types SET enabled = 1; UPDATE calendar_people SET takes_bookings = 0",
    ] {
        t.sql(shut).await;
        for a in [
            visit(&t, &path).await,
            visit(&t, &format!("{path}?tz=UTC&at={}", at(day(3), 11, 0))).await,
            send(&t, &path, &form(at(day(3), 11, 0), "", "")).await,
        ] {
            assert!(a.2.contains(off), "{shut}: {}", a.2);
        }
        assert_eq!(t.sql_i64(BOOKINGS).await, 1);
        // The booking already made can still be seen and cancelled.
        assert!(visit(&t, &manage).await.2.contains("Cancel booking"));
    }
    // Turned off between the view and the tap: not assigned.
    t.sql("UPDATE calendar_people SET takes_bookings = 1").await;
    let seen = visit(&t, &format!("{path}?tz=UTC&at={}", at(day(3), 11, 0))).await;
    t.sql("UPDATE calendar_people SET takes_bookings = 0").await;
    let a = send(
        &t,
        &path,
        &filled(
            &seen.2,
            &[
                ("name", "Al"),
                ("email", "al@example.com"),
                ("phone", "4155550155"),
            ],
        ),
    )
    .await;
    assert!(a.2.contains(off), "{}", a.2);
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitors_time_zone_changes_only_how_times_are_shown() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    t.sql("UPDATE hours SET from_min = 0, to_min = 1440").await;
    let path = format!("/b/{key}");
    let d = day(4);
    // 20:00 here is 01:30 the next day in Kolkata, and sits under that day.
    let start = at(d, 20, 0);
    let next_day = d.tomorrow().unwrap();
    let (_, _, week) = visit(&t, &format!("{path}?tz=Asia%2FKolkata&from={next_day}")).await;
    let heading = format!("<h3>{}</h3>", next_day.strftime("%A %-d %B"));
    let under = week.split(&heading).nth(1).expect("the day is shown");
    let under = under.split("<h3>").next().unwrap();
    assert!(offered(under).contains(&start), "{week}");
    assert!(under.contains(">1:30 AM</a>"), "{under}");
    assert!(week.contains("value=\"Asia/Kolkata\" selected"), "{week}");
    // A zone that is none falls back to the business's.
    let (_, _, bad) = visit(&t, &format!("{path}?tz=Mars%2FBase&at={start}")).await;
    assert!(bad.contains("at 8:00 PM") && !bad.contains("Mars"), "{bad}");
    let body = form(start, "", "").replace("&tz=UTC", "&tz=Asia%2FKolkata");
    let manage = link(&location(&send(&t, &path, &body).await));
    let (_, _, page) = visit(&t, &manage).await;
    assert!(
        page.contains("at 1:30 AM IST") && page.contains("Asia/Kolkata"),
        "{page}"
    );
    assert_eq!(t.sql_i64("SELECT start_at FROM bookings").await, start);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_week_with_no_times_leads_to_the_next_open_one() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    t.run(|c| {
        calendar::block(
            c,
            SAM,
            highwest::now_ms() - 86_400_000,
            at(day(20), 0, 0),
            "",
            ADMIN_ACTOR,
            1,
        )
        .unwrap()
        .unwrap();
    })
    .await;
    let path = format!("/b/{key}");
    let (_, _, empty) = visit(&t, &format!("{path}?tz=UTC")).await;
    assert!(empty.contains("No times this week") && offered(&empty).is_empty());
    let next = links(&empty)
        .into_iter()
        .find(|l| l.contains("next=1"))
        .expect("next available");
    let (_, _, found) = visit(&t, &format!("{path}{next}")).await;
    assert_eq!(offered(&found).first(), Some(&at(day(20), 9, 0)), "{found}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_type_gives_its_link() {
    let t = setup().await;
    let (id, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let address = format!("{ISS}/b/{key}");
    let (_, list) = t.page_of("/calendar/types", "admin").await;
    assert!(list.contains(&format!("value=\"{address}\"")) && list.contains("Copy link"));
    let (_, page) = t.page_of(&format!("/calendar/types/{id}"), "admin").await;
    for said in ["Booking link", "Copy link", "Open page", &address] {
        assert!(page.contains(said), "{said}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clock_time_that_comes_twice_names_its_zone_each_time() {
    let t = setup().await;
    let (_, key) = shop(
        &t,
        &[SAM],
        TypeFields {
            days_ahead: 365,
            ..open_kind(&[SAM])
        },
    )
    .await;
    t.sql("UPDATE hours SET from_min = 0, to_min = 1440").await;
    // The next day New York's clocks go back: 25 hours long.
    let york = TimeZone::get("America/New_York").unwrap();
    let long = (1..365)
        .map(day)
        .find(|d| {
            let from = calendar::clock(*d, 0, &york).unwrap();
            calendar::clock(d.tomorrow().unwrap(), 0, &york).unwrap() - from == 25 * 3_600_000
        })
        .unwrap();
    let path = format!("/b/{key}?tz=America%2FNew_York&from={long}");
    let (_, _, week) = visit(&t, &path).await;
    assert!(week.contains(">1:00 AM EDT</a>"), "{week}");
    assert!(week.contains(">1:00 AM EST</a>"), "{week}");
    assert!(week.contains(">3:00 AM</a>"), "{week}");
}

// ---- Review leftovers ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_available_reads_eight_weeks_at_a_time() {
    let t = setup().await;
    let fields = TypeFields {
        days_ahead: 365,
        ..open_kind(&[SAM])
    };
    let (_, key) = shop(&t, &[SAM], fields).await;
    t.sql("DELETE FROM hours").await;
    let (status, _, page) = visit(&t, &format!("/b/{key}?tz=UTC&from={}&next=1", day(0))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains(&format!("name=\"from\" value=\"{}\"", day(49))),
        "{page}"
    );
    assert!(
        links(&page)
            .iter()
            .any(|l| l.ends_with(&format!("from={}&next=1", day(56)))),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guessed_booking_links_are_held_to_twenty_and_real_ones_never_are() {
    let t = setup().await;
    let (id, loaded) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let (_, used) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    t.run(move |c| straight(c, id, at(day(3), 12, 0), highwest::now_ms()).unwrap())
        .await;
    let older = t.sql_text("SELECT '/b/m/' || token FROM bookings").await;
    // What was there at start is read then; neither of these is visited before the guessing.
    let known = t.state.clone();
    t.run(move |c| known.known.load(c).unwrap()).await;
    let booked = link(&book(&t, &used, at(day(3), 10, 0)).await);
    let (status, to) = t
        .page_post(
            "/calendar/types",
            "admin",
            "name=Intro&minutes=30&gap=0&notice=0&ahead=30&details=&place=&enabled=on&person=sam%40example.com",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let made = t
        .sql_text("SELECT key FROM booking_types ORDER BY id DESC LIMIT 1")
        .await;
    // Made behind HighWest's back: learned from the first visit that finds it.
    let (_, learned) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    assert_eq!(visit(&t, &format!("/b/{learned}")).await.0, StatusCode::OK);

    let guesser = "198.51.100.77";
    let get = |path: String| from(guesser, Method::GET, &path, "text/plain", b"");
    for n in 0..20 {
        let path = if n % 2 == 0 {
            format!("/b/{n:022}")
        } else {
            format!("/b/m/{n:022}")
        };
        assert_eq!(t.send(get(path)).await.0, StatusCode::NOT_FOUND, "{n}");
    }
    for path in [format!("/b/{:022}", 99), format!("/b/m/{:022}", 99)] {
        assert_eq!(
            t.send(get(path.clone())).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            t.send(own(guesser, &path, "at=1")).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    for path in [loaded.clone(), made, learned] {
        assert_eq!(t.send(get(format!("/b/{path}"))).await.0, StatusCode::OK);
    }
    for path in [older, booked] {
        assert_eq!(t.send(get(path)).await.0, StatusCode::OK);
    }
    let body = form(at(day(3), 14, 0), "", "");
    location(&t.send(own(guesser, &format!("/b/{loaded}"), &body)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn booking_posts_that_arrive_slowly_hold_nobody_elses_place() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let known = t.state.clone();
    t.run(move |c| known.known.load(c).unwrap()).await;
    let at_ = served(&t).await;
    let path = format!("/b/{key}");
    let origin = format!("origin: {ISS}\r\n");
    let mut slow = Vec::new();
    for n in 0..60 {
        let source = format!("127.0.1.{}", n / 10 + 1);
        slow.push(raw(at_, &source, &path, &origin, 100, "").await);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let body = form(at(day(3), 10, 0), "", "");
    let full = raw(at_, "127.0.2.1", &path, &origin, body.len(), &body).await;
    let got = answer(full).await;
    assert!(got.contains(" 303 "), "{got}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_taken_time_keeps_what_the_stranger_typed_beside_the_next_ones() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let ten = at(day(3), 10, 0);
    book(&t, &key, ten).await;
    let typed = |start: i64| {
        form(start, "bea@example.com", "+442000000042").replace("name=Ada+Lane", "name=Bea+Moss")
    };
    let (status, _, page) = send(&t, &path, &typed(ten)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{page}");
    assert!(page.contains(TAKEN), "{page}");
    for kept in [
        "value=\"Bea Moss\"",
        "value=\"bea@example.com\"",
        "value=\"+442000000042\"",
    ] {
        assert!(page.contains(kept), "{kept}: {page}");
    }
    // No time is chosen for them, and the form needs one.
    let ask = "<select id=\"at\" name=\"at\" required><option value=\"\" selected disabled>";
    assert!(page.contains(ask), "{page}");
    assert_eq!(page.matches(" selected").count(), 1, "{page}");
    let near = page
        .split("<option value=\"")
        .filter_map(|o| o.split('"').next()?.parse::<i64>().ok())
        .find(|t| *t > ten)
        .expect("a later time");
    assert!(near > ten && near <= at(day(3), 11, 0), "{near}");
    location(&send(&t, &path, &typed(near)).await);
    assert_eq!(t.sql_i64(BOOKINGS).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_strangers_pages_mark_what_is_wrong_and_a_move_shows_the_time_being_moved() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let start = at(day(3), 10, 0);
    let body = format!(
        "key=wrong-phone-request&at={start}&tz=UTC&name=Greta&email=g%40example.com&phone=12"
    );
    let (status, _, page) = send(&t, &format!("/b/{key}"), &body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    assert!(
        page.contains("name=\"phone\" type=\"tel\"")
            && page.contains("value=\"12\" aria-invalid=\"true\""),
        "{page}"
    );
    for rule in [
        ".notice[role]{border-color:var(--red)",
        "input[aria-invalid],select[aria-invalid],textarea[aria-invalid]{border:2px solid var(--red)}",
    ] {
        assert!(page.contains(rule), "{rule}");
    }
    let manage = link(&location(
        &send(
            &t,
            &format!("/b/{key}"),
            &body.replace("phone=12", "phone=4155550177"),
        )
        .await,
    ));
    let (_, _, week) = visit(&t, &format!("{manage}?do=move&tz=UTC")).await;
    let times = week.find("class=\"times\"").unwrap();
    let now = week.find("Booked now: ").expect("the time being moved");
    assert!(
        now < times && week[now..times].contains(">Keep it</a>"),
        "{week}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitors_notes_are_kept_as_a_strangers_plain_words() {
    let t = setup().await;
    let (_, key) = shop(&t, &[SAM], open_kind(&[SAM])).await;
    let path = format!("/b/{key}");
    let start = at(day(3), 10, 0);
    let note = "SELECT note FROM bookings ORDER BY id DESC LIMIT 1";
    let page = visit(&t, &format!("{path}?tz=UTC&at={start}")).await.2;
    assert!(page.contains("Notes (optional)"), "{page}");
    // Left out, as an older page would send it, a booking is made as before.
    location(&send(&t, &path, &form(start, "", "")).await);
    assert_eq!(t.sql_text(note).await, "");
    // Too long is refused and kept to be cut down. Characters count, not bytes.
    let long = "\u{e9}".repeat(calendar::NOTE_MAX + 1);
    let later = at(day(3), 14, 0);
    let ask = |words: &str| format!("{}&notes={}", form(later, "", ""), fe(words));
    let (status, _, page) = send(&t, &path, &ask(&long)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    assert!(
        page.contains("Keep the notes to 200 characters.") && page.contains(&long),
        "{page}"
    );
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
    // What goes in is text: it is never markup where staff read it.
    let words = "<b>Left knee</b> {email}";
    location(&send(&t, &path, &ask(words)).await);
    assert_eq!(t.sql_text(note).await, words);
    let id = t.sql_i64("SELECT max(id) FROM bookings").await;
    let sheet = t.page_of_admin(&format!("/calendar/bookings/{id}")).await;
    assert!(
        sheet.contains("&lt;b&gt;Left knee&lt;/b&gt;") && !sheet.contains("<b>Left knee"),
        "{sheet}"
    );
}
