//! K3: booking emails and booking workflows. A fake mail provider;
//! nothing real is sent.

use super::calendar::{booking_form, day, kind, team};
use super::canvas::{self, save_step, save_trigger};
use super::public::{behind, from, visitor, with};
use super::*;
use axum::http::Method;
use highwest::calendar::{self, Booked, Customer, Request as Ask, TypeFields};
use highwest::{booking_mail, inbox, send, webstep};
use jiff::tz::TimeZone;

const SAM: &str = "sam@example.com";
const KIM: &str = "kim@example.com";
const HOUR_MS: i64 = 3_600_000;
/// Noon on a Monday in 2030, for tests that pass their own clock.
const NOON: i64 = 1_900_065_600_000;
const NOTICES: &str = "SELECT coalesce(group_concat(x, '; '), '') FROM
    (SELECT mail || ' ' || substr(to_addr, 1, 3) || ' ' || state AS x FROM booking_notices ORDER BY id)";
const CUSTOMER: &str = "SELECT coalesce(group_concat(x, '; '), '') FROM
    (SELECT booking_mail || ' ' || state AS x FROM messages WHERE booking_id IS NOT NULL ORDER BY id)";
const SENT: &str = "Reminder";

/// Sam and Kim on one booking type, in a business on UTC that sends at any hour; the type's id.
async fn shop(t: &T) -> i64 {
    t.sql(
        "UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone';
         INSERT OR REPLACE INTO settings (key, value)
           VALUES ('sending_hours', '00:00-23:59'), ('business_name', 'Lane Bakery')",
    )
    .await;
    t.run(|c| {
        team(c, &[SAM, KIM]);
        let fields = TypeFields {
            notice_minutes: 0,
            place: "12 Main Street".into(),
            ..kind(&[SAM, KIM])
        };
        calendar::save_type(c, None, &fields, ADMIN, 1)
            .unwrap()
            .unwrap()
    })
    .await
}

async fn ready() -> (T, Fake, i64) {
    let (t, fake) = mail_setup().await;
    let id = shop(&t).await;
    (t, fake, id)
}

fn request_key() -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    format!("mail-request-{:08}", N.fetch_add(1, Ordering::SeqCst))
}

fn known(email: &str) -> Customer {
    Customer::New {
        name: "Ada Lane".into(),
        email: Some(email.into()),
        phone: None,
    }
}

/// A visitor who typed things no email may repeat.
fn hostile(email: &str) -> Customer {
    // A phone of its own: one phone holds only a few upcoming bookings.
    static N: AtomicUsize = AtomicUsize::new(1);
    Customer::Visitor {
        notes: String::new(),
        name: "Zedhostile <b>Win</b>".into(),
        email: email.into(),
        phone: format!("+4420000000{:02}", N.fetch_add(1, Ordering::SeqCst)),
        consent: false,
        zone: "UTC".into(),
    }
}

fn ask(type_id: i64, person: &str, start: i64, customer: Customer, tell: bool) -> Ask {
    Ask {
        type_id,
        person: Some(person.into()),
        start,
        customer,
        key: request_key(),
        email_customer: tell,
    }
}

impl T {
    async fn make(&self, request: Ask, actor: &str, now: i64) -> i64 {
        let actor = actor.to_owned();
        self.run(move |c| {
            match calendar::book(c, &request, &actor, now, &Default::default()).unwrap() {
                Ok(Booked::New(id)) => id,
                Ok(Booked::Again(_)) => panic!("booked before"),
                Err(why) => panic!("{}", why.message),
            }
        })
        .await
    }

    /// A booking staff make with Sam, the customer told.
    async fn staff_booking(&self, type_id: i64, email: &str, start: i64, now: i64) -> i64 {
        self.make(ask(type_id, SAM, start, known(email), true), ADMIN, now)
            .await
    }

    /// A booking a stranger makes with Sam.
    async fn public_booking(&self, type_id: i64, email: &str, start: i64, now: i64) -> i64 {
        let actor = calendar::visitor_actor(type_id);
        self.make(ask(type_id, SAM, start, hostile(email), true), &actor, now)
            .await
    }

    async fn move_to(
        &self,
        id: i64,
        person: Option<&'static str>,
        start: i64,
        who: &str,
        now: i64,
    ) {
        let who = who.to_owned();
        let revision = self.revision(id).await;
        self.run(move |c| {
            calendar::reschedule(
                c,
                id,
                revision,
                person,
                start,
                &who,
                now,
                &Default::default(),
            )
            .unwrap()
            .unwrap()
        })
        .await;
    }

    async fn call_off(&self, id: i64, tell: bool, who: &str, now: i64) {
        let who = who.to_owned();
        let revision = self.revision(id).await;
        self.run(move |c| {
            calendar::cancel_telling(c, id, revision, tell, &who, now)
                .unwrap()
                .unwrap()
        })
        .await;
    }

    async fn revision(&self, id: i64) -> i64 {
        self.sql_i64(&format!("SELECT revision FROM bookings WHERE id = {id}"))
            .await
    }

    /// One pass of the sender: customers' messages and staff notices.
    async fn deliver(&self, now: i64) {
        self.pass(now).await;
    }

    async fn booking_lines(&self, id: i64) -> Vec<String> {
        self.run(move |c| {
            booking_mail::lines(c, id)
                .unwrap()
                .into_iter()
                .map(|(what, happened)| format!("{what} | {happened}"))
                .collect()
        })
        .await
    }

    /// The starter reminder, published and switched on by a person.
    async fn reminder(&self) -> i64 {
        let id = self
            .sql_i64("SELECT id FROM workflows WHERE name = 'Booking reminder'")
            .await;
        self.run(move |c| {
            assert!(matches!(
                engine::publish(c, id, ADMIN, T0).unwrap(),
                engine::Published::Yes(_)
            ));
            assert!(matches!(
                engine::switch(c, id, true, ADMIN, T0).unwrap(),
                engine::Switched::Yes
            ));
        })
        .await;
        id
    }

    /// The newest run about a booking, as "state reason".
    async fn run_of(&self, booking: i64) -> String {
        self.sql_text(&format!(
            "SELECT state || ' ' || coalesce(end_reason, '-') FROM runs
             WHERE booking_id = {booking} ORDER BY id DESC LIMIT 1"
        ))
        .await
    }

    async fn reminders(&self) -> String {
        self.sql_text(
            "SELECT coalesce(group_concat(x, '; '), '') FROM (SELECT state || ' ' ||
               coalesce(waiting_reason, '-') AS x FROM messages WHERE run_id IS NOT NULL ORDER BY id)",
        )
        .await
    }
}

/// What went to the provider: to, subject and the words above the unsubscribe line.
fn mails(fake: &Fake) -> Vec<(String, String, String)> {
    fake.sends()
        .iter()
        .map(|s| {
            let part = |key: &str| s["msg"][key].as_str().unwrap().to_owned();
            let text = part("text");
            let (words, footer) = text.split_once("\n\n--\n").unwrap();
            assert!(footer.contains(&format!("Unsubscribe: {ISS}/u/")), "{text}");
            (part("to"), part("subject"), words.to_owned())
        })
        .collect()
}

fn reminded(fake: &Fake) -> usize {
    mails(fake).iter().filter(|m| m.1.starts_with(SENT)).count()
}

/// Every time the provider was asked to send, taken or not.
fn tries(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|c| c.starts_with("POST ") && c.ends_with("/messages"))
        .count()
}

fn utc(zone: &str) -> TimeZone {
    TimeZone::get(zone).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn booking_emails_say_only_fixed_words_to_the_customer_and_the_person() {
    let (t, fake, kind) = ready().await;
    let (start, later) = (NOON + 3 * DAY_MS, NOON + 4 * DAY_MS);
    let visitor = calendar::visitor_actor(kind);
    let id = t.public_booking(kind, "zed@example.com", start, NOON).await;
    t.deliver(NOON).await;
    t.move_to(id, None, later, &visitor, NOON + 1).await;
    t.deliver(NOON + 1).await;
    t.call_off(id, true, &visitor, NOON + 2).await;
    t.deliver(NOON + 2).await;
    let token = t
        .sql_text(&format!("SELECT token FROM bookings WHERE id = {id}"))
        .await;
    let theirs = |at| calendar::moment(at, &utc("UTC"));
    let ours = |at| calendar::moment(at, &utc("Etc/UTC"));
    let customer = |subject: &str, said: &str, at, link: &str| {
        (
            "zed@example.com".to_owned(),
            subject.to_owned(),
            format!(
                "{said}\n\nIntro\n{}\nWhere: 12 Main Street\n\nLane Bakery\n\n{link}: {ISS}/b/m/{token}",
                theirs(at)
            ),
        )
    };
    let staff = |subject: &str, said: &str, at| {
        (
            SAM.to_owned(),
            subject.to_owned(),
            format!(
                "{said}\n\nIntro\n{}\n\nSee it: {ISS}/calendar/bookings/{id}",
                ours(at)
            ),
        )
    };
    assert_eq!(
        mails(&fake),
        [
            customer(
                "Booked: Intro",
                "Your booking is confirmed.",
                start,
                "Change or cancel"
            ),
            staff("New booking: Intro", "You have a new booking.", start),
            customer(
                "Rescheduled: Intro",
                "Your booking has a new time.",
                later,
                "Change or cancel"
            ),
            staff(
                "Booking moved: Intro",
                "A booking of yours has a new time.",
                later
            ),
            customer(
                "Cancelled: Intro",
                "Your booking is cancelled.",
                later,
                "Book again"
            ),
            staff(
                "Booking cancelled: Intro",
                "A booking of yours was cancelled.",
                later
            ),
        ]
    );
    let all = Value::from(fake.sends()).to_string();
    assert!(
        !all.contains("Zedhostile") && !all.contains("+4420000"),
        "{all}"
    );
    // The private link reaches only the customer: no kept copy, which keys, agents and the
    // outbox screens read, holds it.
    let kept = format!("SELECT count(*) FROM messages WHERE instr(body, '{token}') > 0");
    assert_eq!(t.sql_i64(&kept).await, 0);
    let held = "SELECT count(*) FROM messages WHERE booking_id IS NOT NULL AND instr(body, '[private link]') > 0";
    assert_eq!(t.sql_i64(held).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_choose_whether_the_customer_hears_and_a_new_person_tells_only_staff() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let quiet = t
        .make(
            ask(kind, SAM, start, known("bo@example.com"), false),
            ADMIN,
            NOON,
        )
        .await;
    t.call_off(quiet, false, ADMIN, NOON).await;
    assert_eq!(t.sql_text(CUSTOMER).await, "");
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam queued; cancelled sam queued"
    );
    // Only the latest word about a booking goes.
    t.deliver(NOON).await;
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam discarded; cancelled sam sent"
    );

    t.sql("DELETE FROM booking_notices").await;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.move_to(id, Some(KIM), start, ADMIN, NOON).await;
    assert_eq!(
        t.sql_text(CUSTOMER).await,
        "booked queued",
        "the time stands"
    );
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam queued; moved sam queued; new kim queued"
    );
    t.move_to(id, None, start + HOUR_MS, ADMIN, NOON).await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked discarded; moved queued");
    t.deliver(NOON).await;
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam discarded; moved sam discarded; new kim discarded; moved kim sent"
    );
    let customer = mails(&fake)
        .into_iter()
        .find(|m| m.0 == "ada@example.com")
        .unwrap();
    assert!(
        customer
            .2
            .ends_with("Lane Bakery\n\nTo change or cancel, reply to this email."),
        "{}",
        customer.2
    );
    let lines = t.booking_lines(id).await;
    assert!(
        lines.len() == 2
            && lines[0].starts_with("To the customer: new time | Sent ")
            && lines[1].starts_with("To Kim Roe: moved | Sent "),
        "{lines:?}"
    );
    // A booking already over says nothing, and nothing is made without a mail connection.
    t.sql("DELETE FROM booking_notices").await;
    t.staff_booking(kind, "eve@example.com", NOON - 2 * HOUR_MS, NOON)
        .await;
    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL")
        .await;
    t.staff_booking(kind, "fay@example.com", start + DAY_MS, NOON)
        .await;
    assert_eq!(t.sql_text(NOTICES).await, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opt_outs_the_daily_limit_and_the_start_up_look_hold_booking_mail() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    t.sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_backstop_caught_up_at', '0')",
    )
    .await;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.deliver(NOON).await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked queued");
    assert_eq!(t.sql_text(NOTICES).await, "new sam queued");
    assert!(fake.sends().is_empty(), "nothing before the start-up look");

    t.run(|c| {
        for address in ["ada@example.com", SAM] {
            inbox::opt_out(c, "email", address, "provider", NOON, NOON).unwrap();
        }
    })
    .await;
    t.sql("UPDATE settings SET value = '1' WHERE key = 'email_backstop_caught_up_at'")
        .await;
    t.deliver(NOON).await;
    assert!(fake.sends().is_empty(), "{:?}", fake.sends());
    assert_eq!(t.sql_text(NOTICES).await, "new sam failed");
    assert_eq!(
        t.booking_lines(id).await,
        [
            "To the customer: booked | Not sent: Unsubscribed from email",
            "To Sam Poe: new booking | Not sent: Unsubscribed from email"
        ]
    );

    // A notice counts toward the day's limit as any email does.
    t.sql("DELETE FROM opt_outs; INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')")
        .await;
    t.make(
        ask(kind, SAM, start + HOUR_MS, known("bo@example.com"), false),
        ADMIN,
        NOON,
    )
    .await;
    t.deliver(NOON).await;
    assert_eq!(fake.sends().len(), 1);
    t.staff_booking(kind, "cy@example.com", start + 2 * HOUR_MS, NOON)
        .await;
    t.deliver(NOON).await;
    assert_eq!(fake.sends().len(), 1);
    assert_eq!(
        t.sql_text(
            "SELECT state || ' ' || error_code FROM messages WHERE to_addr = 'cy@example.com'"
        )
        .await,
        "failed daily_limit"
    );
    assert_eq!(
        t.sql_text(
            "SELECT state || ' ' || error_code FROM booking_notices ORDER BY id DESC LIMIT 1"
        )
        .await,
        "failed daily_limit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_double_submit_a_retry_or_a_crash_never_sends_a_booking_email_twice() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    assert_eq!(
        t.run(|c| engine::next_wake(c, NOON).unwrap()).await,
        None,
        "nothing to wake for yet"
    );
    t.make(
        ask(kind, SAM, start - DAY_MS, known("zo@example.com"), false),
        ADMIN,
        NOON,
    )
    .await;
    assert_eq!(
        t.run(|c| engine::next_wake(c, NOON).unwrap()).await,
        Some(NOON),
        "a waiting notice wakes HighWest"
    );
    t.deliver(NOON).await;

    // The same form sent twice books once and queues once.
    let twice = || Ask {
        key: "the-very-same-request".into(),
        ..ask(kind, SAM, start, known("ada@example.com"), true)
    };
    let id = t.make(twice(), ADMIN, NOON).await;
    let again = twice();
    t.run(move |c| {
        assert!(matches!(
            calendar::book(c, &again, ADMIN, NOON, &Default::default()).unwrap(),
            Ok(Booked::Again(_))
        ));
    })
    .await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked queued");
    assert_eq!(t.sql_text(NOTICES).await, "new sam sent; new sam queued");

    // A temporary refusal is tried again a minute later, once.
    let before = (tries(&fake), fake.sends().len());
    fake.set(|s| s.send_status = 429);
    t.deliver(NOON).await;
    assert_eq!(tries(&fake), before.0 + 2);
    fake.set(|s| s.send_status = 200);
    t.deliver(NOON + MIN_MS - 1).await;
    assert_eq!(tries(&fake), before.0 + 2, "not before its minute");
    t.deliver(NOON + MIN_MS).await;
    t.deliver(NOON + DAY_MS / 2).await;
    assert_eq!(tries(&fake), before.0 + 4);
    assert_eq!(fake.sends().len(), before.1 + 2);
    assert_eq!(t.sql_text(CUSTOMER).await, "booked sent");

    // An answer that may have been a send is never retried.
    t.sql("DELETE FROM booking_notices").await;
    fake.set(|s| s.send_status = 500);
    t.make(
        ask(kind, SAM, start + HOUR_MS, known("bo@example.com"), false),
        ADMIN,
        NOON,
    )
    .await;
    t.deliver(NOON).await;
    fake.set(|s| s.send_status = 200);
    let tried = tries(&fake);
    t.deliver(NOON + DAY_MS / 2).await;
    assert_eq!(tries(&fake), tried);
    assert_eq!(t.sql_text(NOTICES).await, "new sam unconfirmed");

    // A crash between marking and the answer.
    t.sql("DELETE FROM booking_notices; DELETE FROM messages")
        .await;
    t.staff_booking(kind, "cy@example.com", start + 2 * HOUR_MS, NOON)
        .await;
    t.sql(&format!(
        "UPDATE messages SET state = 'sending', sent_at = {NOON}, attempt = 1;
         UPDATE booking_notices SET state = 'sending', sent_at = {NOON}, attempt = 1"
    ))
    .await;
    send::reconcile(&t.state, NOON + MIN_MS).await.unwrap();
    t.deliver(NOON + DAY_MS / 2).await;
    assert_eq!(tries(&fake), tried);
    assert_eq!(t.sql_text(CUSTOMER).await, "booked unconfirmed");
    assert_eq!(t.sql_text(NOTICES).await, "new sam unconfirmed");
    assert_eq!(
        t.booking_lines(id + 2).await,
        [
            "To the customer: booked | May not have sent",
            "To Sam Poe: new booking | May not have sent"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_booking_mail_waits_and_a_stale_one_is_never_approved_out() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let id = t
        .make(
            ask(kind, SAM, start, known("ada@example.com"), true),
            "agent:a1",
            NOON,
        )
        .await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked waiting");
    assert_eq!(
        t.sql_text(NOTICES).await,
        "",
        "a notice has nowhere to wait"
    );
    // Approved after its booking moved on: dropped, whatever the page still showed.
    t.sql("UPDATE messages SET state = 'unconfirmed'").await;
    t.move_to(id, None, start + HOUR_MS, ADMIN, NOON).await;
    let message = t.sql_i64("SELECT min(id) FROM messages").await;
    let today = t.get("/today", Some(&t.person("admin"))).await.2;
    let seen = canvas::browser_fields(&today, "name=\"seen\"")
        .into_iter()
        .find(|f| f.0 == "seen")
        .unwrap()
        .1;
    t.run(move |c| send::approve(c, message, &seen, None, ADMIN, NOON).unwrap())
        .await;
    t.deliver(NOON).await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked discarded; moved sent");
    assert_eq!(
        mails(&fake)
            .iter()
            .filter(|m| m.1.starts_with("Booked: "))
            .count(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_staff_notice_gives_up_after_its_tries_and_stops_at_a_bad_or_missing_connection() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let quiet = |n: i64| {
        ask(
            kind,
            SAM,
            start + n * HOUR_MS,
            known("bo@example.com"),
            false,
        )
    };
    let last = "SELECT state || ' ' || coalesce(error_code, '-') FROM booking_notices ORDER BY id DESC LIMIT 1";
    fake.set(|s| s.send_status = 429);
    t.make(quiet(0), ADMIN, NOON).await;
    for day in 0..8 {
        t.deliver(NOON + day * DAY_MS / 8).await;
    }
    assert_eq!(tries(&fake), 5);
    assert_eq!(t.sql_text(last).await, "failed rate_limited");
    fake.set(|s| s.send_status = 401);
    t.make(quiet(1), ADMIN, NOON).await;
    t.deliver(NOON).await;
    t.deliver(NOON + HOUR_MS).await;
    assert_eq!(tries(&fake), 6);
    assert_eq!(t.sql_text(last).await, "queued -");
    assert_eq!(
        t.sql_text("SELECT state FROM connections").await,
        "needs_attention"
    );
    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL")
        .await;
    t.deliver(NOON + 2 * HOUR_MS).await;
    assert_eq!(t.sql_text(last).await, "failed no_connection");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strangers_cause_thirty_booking_emails_an_hour_and_a_hundred_a_day() {
    let (t, _, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let earlier = |n: i64, at: i64| {
        format!(
            "DELETE FROM messages; DELETE FROM booking_notices;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
             INSERT INTO messages (channel, direction, to_addr, body, state, author, created_at)
             SELECT 'email', 'out', 'x@example.com', '', 'discarded', 'calendar:visitor', {at} FROM n"
        )
    };
    let made = "SELECT (SELECT count(*) FROM messages WHERE booking_id IS NOT NULL)
                     + (SELECT count(*) FROM booking_notices)";
    let cases = [
        (29, NOON - MIN_MS, 1),
        (30, NOON - MIN_MS, 0),
        (30, NOON - HOUR_MS - 1, 2),
        (99, NOON - 2 * HOUR_MS, 1),
        (100, NOON - 2 * HOUR_MS, 0),
        (100, NOON - DAY_MS - 1, 2),
    ];
    for (i, (n, at, expected)) in cases.into_iter().enumerate() {
        t.sql(&earlier(n, at)).await;
        let when = start + i as i64 * HOUR_MS / 2;
        t.public_booking(kind, &format!("v{i}@example.com"), when, NOON)
            .await;
        assert_eq!(t.sql_i64(made).await, expected, "{n} at {}", NOON - at);
    }
    // Staff are not held to it.
    t.sql(&earlier(100, NOON - MIN_MS)).await;
    t.staff_booking(kind, "bo@example.com", start + DAY_MS, NOON)
        .await;
    assert_eq!(t.sql_i64(made).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_holds_booking_mail_until_a_person_resumes() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.run(move |c| engine::pause_if_restored(c, &marker, NOON).unwrap())
        .await;
    // Made while paused: one for later, one that will have begun by the resume.
    t.staff_booking(kind, "bo@example.com", start + HOUR_MS, NOON)
        .await;
    t.staff_booking(kind, "cy@example.com", NOON + HOUR_MS, NOON)
        .await;
    t.deliver(NOON + MIN_MS).await;
    assert!(fake.sends().is_empty(), "{:?}", fake.sends());
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam unconfirmed; new sam queued; new sam queued",
        "a notice from before the copy is never sent from it"
    );
    t.run(|c| engine::resume(c, ADMIN, NOON + 2 * HOUR_MS).unwrap())
        .await;
    t.deliver(NOON + 2 * HOUR_MS).await;
    assert_eq!(
        t.sql_text(CUSTOMER).await,
        "booked waiting; booked sent; booked discarded"
    );
    assert_eq!(
        t.sql_text(NOTICES).await,
        "new sam unconfirmed; new sam sent; new sam discarded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_starter_reminder_is_a_draft_made_once_that_sends_nothing_until_published() {
    let (t, fake, kind) = ready().await;
    let starter = "SELECT count(*) FROM workflows WHERE name = 'Booking reminder' AND state = 'off'
                     AND live_version_id IS NULL";
    assert_eq!(t.sql_i64(starter).await, 1);
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(start - HOUR_MS).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 0);
    t.deliver(start - HOUR_MS).await;
    assert_eq!(reminded(&fake), 0);
    t.sql("DELETE FROM workflows WHERE name = 'Booking reminder'")
        .await;
    let path = t.path.clone();
    t.db.call(move |c| {
        db::migrate(c, &path, db::MIGRATIONS).unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(t.sql_i64(starter).await, 0, "not made again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_goes_a_day_before_and_ends_when_its_booking_moves_or_is_cancelled() {
    let (t, fake, kind) = ready().await;
    t.reminder().await;
    let start = NOON + 3 * DAY_MS;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    assert_eq!(t.run_of(id).await, "waiting -");
    t.drain(start - DAY_MS - 1).await;
    assert_eq!(t.reminders().await, "");
    t.drain(start - DAY_MS).await;
    assert_eq!(t.reminders().await, "queued -", "staff caused it");
    t.deliver(start - DAY_MS).await;
    assert_eq!(reminded(&fake), 1);

    // Cancelled: no reminder, and its runs are over.
    let start = NOON + 5 * DAY_MS;
    let gone = t.staff_booking(kind, "bo@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.call_off(gone, true, ADMIN, NOON).await;
    assert_eq!(t.run_of(gone).await, "stopped booking cancelled");
    t.drain(start).await;
    t.deliver(start - HOUR_MS).await;
    assert_eq!(reminded(&fake), 1);

    // Moved: the old run ends and a new one counts from the new time. A new person alone
    // changes neither.
    let (start, new) = (NOON + 7 * DAY_MS, NOON + 9 * DAY_MS);
    let moved = t.staff_booking(kind, "cy@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.move_to(moved, Some(KIM), start, ADMIN, NOON).await;
    let runs = format!("SELECT count(*) FROM runs WHERE booking_id = {moved}");
    assert_eq!(t.sql_i64(&runs).await, 1);
    assert_eq!(t.run_of(moved).await, "waiting -");
    t.move_to(moved, None, new, ADMIN, NOON).await;
    t.drain(NOON).await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT group_concat(state || ' ' || coalesce(end_reason, due_at), '; ') FROM
               (SELECT * FROM runs WHERE booking_id = {moved} ORDER BY id)"
        ))
        .await,
        format!("stopped booking moved; waiting {}", new - DAY_MS)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_a_stranger_caused_sends_and_one_held_never_goes_after_the_start() {
    let (t, fake, kind) = ready().await;
    t.reminder().await;
    let start = NOON + 2 * DAY_MS;
    t.public_booking(kind, "cy@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.drain(start - DAY_MS).await;
    t.deliver(start - DAY_MS).await;
    assert_eq!(t.reminders().await, "sent -");
    assert_eq!(reminded(&fake), 1);
    // The hour's own sends are used up from here on, so the rest wait for a person.
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
         INSERT INTO messages (channel, direction, our_id, to_addr, subject, body, state, created_at, sent_at, by_stranger)
         SELECT 'email', 'out', printf('s%021d', i), 'x@example.net', 'x', 'x', 'sent', {}, 1, 1 FROM n",
        NOON + 30 * DAY_MS
    ))
    .await;
    let start = NOON + 3 * DAY_MS;
    let id = t.public_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    t.drain(start - DAY_MS).await;
    assert_eq!(t.reminders().await, "sent -; waiting form");
    t.deliver(start - DAY_MS).await;
    assert_eq!(reminded(&fake), 1);
    let admin = t.person("admin");
    let today = t.get("/today", Some(&admin)).await.2;
    assert!(today.contains("From an online booking"), "{today}");
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let page = t
        .get(&format!("/runs/{run}?trigger=0"), Some(&admin))
        .await
        .2;
    assert!(page.contains("Started by an online booking"), "{page}");
    // Nobody answered before the booking began.
    t.drain(start).await;
    assert_eq!(t.reminders().await, "sent -; discarded form");
    let step = "SELECT state || ' ' || result FROM run_steps WHERE node_id = 'b' ORDER BY run_id DESC LIMIT 1";
    assert_eq!(t.sql_text(step).await, "skipped The booking had started");
    assert_eq!(t.run_of(id).await, "done finished");

    // Approved too late, before any pass noticed: nothing goes.
    let start = NOON + 5 * DAY_MS;
    t.public_booking(kind, "bo@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.drain(start - DAY_MS).await;
    let today = t.get("/today", Some(&admin)).await.2;
    let seen = canvas::browser_fields(&today, "name=\"seen\"")
        .into_iter()
        .find(|f| f.0 == "seen")
        .unwrap()
        .1;
    let message = t
        .sql_i64("SELECT id FROM messages WHERE state = 'waiting'")
        .await;
    t.run(move |c| send::approve(c, message, &seen, None, ADMIN, start + 1).unwrap())
        .await;
    assert_eq!(
        t.reminders().await,
        "sent -; discarded form; discarded form"
    );
    assert_eq!(t.sql_text(step).await, "skipped The booking had started");
    t.deliver(start + 2).await;
    assert_eq!(reminded(&fake), 1);
}

/// The run is over once the reminder is queued, so ending runs alone would let it go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_already_queued_or_unconfirmed_never_goes_once_its_booking_changes() {
    let (t, fake, kind) = ready().await;
    t.reminder().await;
    let start = NOON + 3 * DAY_MS;
    let gone = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let moved = t
        .staff_booking(kind, "bo@example.com", start + HOUR_MS, NOON)
        .await;
    let unsure = t
        .staff_booking(kind, "cy@example.com", start + 2 * HOUR_MS, NOON)
        .await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    t.drain(start - DAY_MS + 2 * HOUR_MS).await;
    assert_eq!(t.reminders().await, "queued -; queued -; queued -");
    assert_eq!(t.run_of(gone).await, "done finished");
    t.sql("UPDATE messages SET state = 'unconfirmed', waiting_reason = 'unconfirmed' WHERE id = (SELECT max(id) FROM messages WHERE run_id IS NOT NULL)")
        .await;
    let now = start - DAY_MS + 3 * HOUR_MS;
    t.call_off(gone, true, ADMIN, now).await;
    t.move_to(moved, None, start + DAY_MS, ADMIN, now).await;
    assert_eq!(
        t.reminders().await,
        "discarded -; discarded -; unconfirmed unconfirmed"
    );
    // Sending the doubtful one again after the booking is cancelled drops it too.
    t.call_off(unsure, true, ADMIN, now).await;
    let message = t
        .sql_i64("SELECT max(id) FROM messages WHERE run_id IS NOT NULL")
        .await;
    let today = t.get("/today", Some(&t.person("admin"))).await.2;
    let seen = canvas::browser_fields(&today, "name=\"seen\"")
        .into_iter()
        .find(|f| f.0 == "seen")
        .unwrap()
        .1;
    t.run(move |c| send::approve(c, message, &seen, None, ADMIN, now).unwrap())
        .await;
    assert_eq!(
        t.reminders().await,
        "discarded -; discarded -; discarded unconfirmed"
    );
    t.deliver(now).await;
    assert_eq!(reminded(&fake), 0);
}

fn before(length: Value) -> Value {
    json!({ "v": 2, "triggers": [{ "type": "booking_made" }], "start": "a", "nodes": {
        "a": { "type": "wait", "before": length, "next": "b" },
        "b": { "type": "send_email", "subject": SENT, "body": "See you.", "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_wake_sends_only_while_the_booking_is_still_ahead() {
    // Woken late with the booking ahead: it goes, or past a day late it waits for a person.
    for (length, days, expected) in [(1, 3, "queued -"), (3, 5, "waiting late")] {
        let (t, _, kind) = ready().await;
        t.live_workflow(before(json!({ "days": length }))).await;
        let start = NOON + days * DAY_MS;
        t.staff_booking(kind, "ada@example.com", start, NOON).await;
        t.drain(NOON).await;
        t.drain(start - HOUR_MS).await;
        assert_eq!(t.reminders().await, expected);
    }
    // Woken after the start: dropped, and the run says why.
    let (t, _, kind) = ready().await;
    t.live_workflow(before(json!({ "days": 1 }))).await;
    let start = NOON + 3 * DAY_MS;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.drain(start).await;
    assert_eq!(t.reminders().await, "");
    assert_eq!(t.run_of(id).await, "stopped booking started");
    // Booked inside the wait: the run ends at once.
    let id = t
        .staff_booking(kind, "bo@example.com", NOON + 2 * HOUR_MS, NOON)
        .await;
    t.drain(NOON).await;
    assert_eq!(t.run_of(id).await, "stopped booked too close to the start");
    assert_eq!(t.reminders().await, "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sending_hours_and_retries_never_carry_a_reminder_past_the_start() {
    // Sending hours open only after the booking begins.
    let (t, fake, kind) = ready().await;
    t.live_workflow(before(json!({ "hours": 1 }))).await;
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    t.drain(start - HOUR_MS).await;
    assert_eq!(t.reminders().await, "queued -");
    t.sql("UPDATE settings SET value = '13:00-14:00' WHERE key = 'sending_hours'")
        .await;
    t.deliver(start - HOUR_MS).await;
    assert_eq!(t.reminders().await, "discarded -");
    t.deliver(start + HOUR_MS).await;
    assert_eq!(reminded(&fake), 0);

    // The next try would fall after the start.
    let (t, fake, kind) = ready().await;
    t.live_workflow(before(json!({ "minutes": 1 }))).await;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    t.drain(start - MIN_MS / 2).await;
    fake.set(|s| s.send_status = 429);
    let before = tries(&fake);
    t.deliver(start - MIN_MS / 2).await;
    assert_eq!(tries(&fake), before + 1);
    assert_eq!(t.reminders().await, "discarded -");
    fake.set(|s| s.send_status = 200);
    t.deliver(start + MIN_MS).await;
    assert_eq!(tries(&fake), before + 1);
}

/// HighWest was stopped from before a reminder went until after its booking began: the sender,
/// which may run before the engine looks, never sends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_queued_before_a_stop_never_goes_after_the_start() {
    let (t, fake, kind) = ready().await;
    t.live_workflow(before(json!({ "hours": 1 }))).await;
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    t.deliver(NOON).await;
    t.drain(start - HOUR_MS).await;
    assert_eq!(t.reminders().await, "queued -");
    t.deliver(start + MIN_MS).await;
    assert_eq!(reminded(&fake), 0);
    assert_eq!(t.reminders().await, "discarded -");
}

async fn problems(t: &T, def: Value) -> Vec<String> {
    t.run(move |c| {
        let found = engine::validate(c, &def).unwrap();
        found.into_iter().map(|p| p.1.to_string()).collect()
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn booking_triggers_start_for_their_event_and_type_and_publishing_checks_them() {
    let (t, _, kind) = ready().await;
    for (event, type_id, tag) in [
        ("booking_made", Value::Null, "made"),
        ("booking_made", json!(kind), "made-intro"),
        ("booking_made", json!(90), "made-other"),
        ("booking_moved", json!(kind), "moved"),
        ("booking_cancelled", Value::Null, "cancelled"),
    ] {
        if type_id == json!(90) {
            t.sql(&format!(
                "CREATE TEMP TABLE other AS SELECT * FROM booking_types WHERE id = {kind};
                 UPDATE other SET id = 90, name = 'Other', key = 'BBBBBBBBBBBBBBBBBBBBBB';
                 INSERT INTO booking_types SELECT * FROM other; DROP TABLE other"
            ))
            .await;
        }
        t.live_workflow(
            json!({ "v": 1, "triggers": [{ "type": event, "typeId": type_id }],
            "start": "a", "nodes": { "a": { "type": "add_tag", "tag": tag, "next": null } } }),
        )
        .await;
    }
    let start = NOON + 3 * DAY_MS;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let ada = t.sql_i64("SELECT max(id) FROM contacts").await;
    t.drain(NOON).await;
    assert_eq!(t.tags(ada).await, ["made", "made-intro"]);
    t.move_to(id, None, start + HOUR_MS, ADMIN, NOON).await;
    t.drain(NOON).await;
    assert_eq!(t.tags(ada).await, ["made", "made-intro", "moved"]);
    t.call_off(id, true, ADMIN, NOON).await;
    t.drain(NOON).await;
    assert_eq!(
        t.tags(ada).await,
        ["cancelled", "made", "made-intro", "moved"]
    );

    let unknown = json!({ "v": 1, "triggers": [{ "type": "booking_cancelled", "typeId": 777 }],
        "start": "a", "nodes": { "a": { "type": "stop" } } });
    assert_eq!(
        problems(&t, unknown).await,
        ["That booking type doesn't exist."]
    );
    for triggers in [
        json!([{ "type": "contact_added" }]),
        json!([{ "type": "booking_made" }, { "type": "booking_cancelled" }]),
    ] {
        let mut def = before(json!({ "days": 1 }));
        def["triggers"] = triggers;
        assert_eq!(
            problems(&t, def).await,
            ["This wait needs a booking trigger."]
        );
    }
    let mut def = before(json!({ "days": 1 }));
    def["nodes"]["a"]["for"] = json!({ "days": 1 });
    assert_eq!(problems(&t, def).await, ["Pick one kind of wait."]);
    let mut def = before(json!({ "days": 1 }));
    def["nodes"]["a"]["event"] = json!({ "type": "booking_made" });
    def["nodes"]["a"]["limit"] = json!({ "days": 1 });
    def["nodes"]["a"]["happened"] = Value::Null;
    assert_eq!(problems(&t, def).await, ["Pick one kind of wait."]);
    assert_eq!(
        problems(&t, before(json!({ "days": 400 }))).await,
        ["Wait between a minute and a year."]
    );
    // The API takes the same draft.
    let body = json!({ "name": "By API", "definition": before(json!({ "days": 2 })) });
    let (status, made) = t.api_post("/api/workflows", &t.person("admin"), body).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["problems"], json!([]), "{made}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editor_sets_a_booking_trigger_and_the_wait_before_it_without_script() {
    let (t, _, kind) = ready().await;
    let plain = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 1 }, "next": null } } });
    let id = t
        .run(move |c| engine::create(c, "Mine", &plain, ADMIN, T0).unwrap().0)
        .await;
    let admin = t.person("admin");
    let step = format!("/workflows/{id}?step=a");
    let page = t.get(&step, Some(&admin)).await.2;
    assert!(
        !page.contains("Wait until this long before the booking"),
        "{page}"
    );
    for (changes, panel) in [
        (("type", "booking_made".to_owned()), "Any booking type"),
        (("typeId", kind.to_string()), "Booking type"),
    ] {
        let saved = save_trigger(&t, &admin, id, 0, &[(changes.0, &changes.1)]).await;
        assert_eq!(saved.0, StatusCode::SEE_OTHER, "{}", saved.2);
        let page = t
            .get(&format!("/workflows/{id}?trigger=0"), Some(&admin))
            .await
            .2;
        assert!(page.contains(panel), "{panel} {page}");
    }
    let changes = [
        ("waitKind", "before"),
        ("waitValue", "2"),
        ("waitUnit", "days"),
    ];
    let saved = save_step(&t, &admin, id, "a", &changes).await;
    assert_eq!(saved.0, StatusCode::SEE_OTHER, "{}", saved.2);
    let draft: Value = serde_json::from_str(
        &t.sql_text(&format!("SELECT draft FROM workflows WHERE id = {id}"))
            .await,
    )
    .unwrap();
    assert_eq!(draft["v"], 2, "{draft}");
    assert_eq!(
        draft["triggers"],
        json!([{ "type": "booking_made", "typeId": kind }])
    );
    assert_eq!(draft["nodes"]["a"]["before"], json!({ "days": 2 }));
    assert!(draft["nodes"]["a"]["for"].is_null(), "{draft}");
    let page = t.get(&step, Some(&admin)).await.2;
    assert!(
        page.contains("Wait until 2 days before the booking") && page.contains("Intro"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_starter_reminder_can_be_tested_on_a_sample_and_read_on_a_past_run() {
    let (t, fake, kind) = ready().await;
    let id = t
        .sql_i64("SELECT id FROM workflows WHERE name = 'Booking reminder'")
        .await;
    let admin = t.person("admin");
    for starts in ["", "&starts=1"] {
        let path = format!("/workflows/{id}?panel=test&contact=sample{starts}");
        let page = super::trial::untouched(&t, &fake, &admin, &path).await;
        assert!(
            page.contains("Would wait until ") && page.contains("Would email "),
            "{page}"
        );
        assert!(!page.contains("wait on the Dashboard"), "{page}");
    }
    t.reminder().await;
    t.staff_booking(kind, "ada@example.com", NOON + 3 * DAY_MS, NOON)
        .await;
    t.drain(NOON).await;
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let trigger = t
        .get(&format!("/runs/{run}?trigger=0"), Some(&admin))
        .await
        .2;
    assert!(
        trigger.contains("Booking made")
            && trigger.contains("Any booking type")
            && trigger.contains("made a booking"),
        "{trigger}"
    );
    let step = t.get(&format!("/runs/{run}?step=a"), Some(&admin)).await.2;
    assert!(
        step.contains("Wait until 1 day before the booking"),
        "{step}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pages_offer_email_only_once_it_is_connected() {
    for connected in [false, true] {
        let (t, _) = setup_email().await;
        if connected {
            t.mail_ready().await;
        }
        let kind = shop(&t).await;
        let public = t
            .sql_text(&format!("SELECT key FROM booking_types WHERE id = {kind}"))
            .await;
        let admin = t.person("admin");
        let page = t.get("/calendar/types/new", Some(&admin)).await.2;
        assert_eq!(
            page.contains(
                "Connect email in <a href=\"/settings/email\">Settings</a> so customers get confirmations."
            ),
            !connected,
            "{page}"
        );
        let page = t.get("/calendar/new", Some(&admin)).await.2;
        assert_eq!(page.contains("Email the customer"), connected, "{page}");
        if connected {
            let fields = canvas::browser_fields(&page, "name=\"request_key\"");
            assert!(fields.iter().any(|f| f.0 == "email_customer"), "{fields:?}");
        }

        // The public page.
        let at = day(3)
            .at(10, 0, 0, 0)
            .to_zoned_datetime(utc("Etc/UTC"))
            .unwrap()
            .timestamp()
            .as_millisecond();
        let body = format!(
            "key=visitor-request-page&at={at}&tz=UTC&name=Ada&email=v%40example.com&phone=%2B442000000009"
        );
        let post = from(
            "203.0.113.7",
            Method::POST,
            &format!("/b/{public}"),
            "application/x-www-form-urlencoded",
            body.as_bytes(),
        );
        let (status, headers, page) = t
            .send(with(
                with(post, "origin", ISS),
                "sec-fetch-site",
                "same-origin",
            ))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let to = headers[header::LOCATION].to_str().unwrap().to_owned();
        let get = from("203.0.113.7", Method::GET, &to, "text/plain", b"");
        let page = t.send(get).await.2;
        assert_eq!(
            page.contains("We're emailing you these links."),
            connected,
            "{page}"
        );
        assert_eq!(
            page.contains("Keep this page's link to change or cancel your booking."),
            !connected,
            "{page}"
        );

        // A staff booking, with the box ticked, then cancelled with it cleared.
        let tick = if connected { "&email_customer=on" } else { "" };
        let form =
            booking_form(kind, KIM, day(4), "11:00", "Bo") + "&email=bo%40example.com" + tick;
        let (status, to) = t.page_post("/calendar/new", "admin", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        let id = t.sql_i64("SELECT max(id) FROM bookings").await;
        let sheet = t
            .get(&format!("/calendar/bookings/{id}"), Some(&admin))
            .await
            .2;
        assert_eq!(
            sheet.contains("To the customer: booked") && sheet.contains("Waiting to send"),
            connected,
            "{sheet}"
        );
        let confirm = t
            .get(&format!("/calendar/bookings/{id}?do=cancel"), Some(&admin))
            .await
            .2;
        assert_eq!(
            confirm.contains("Email the customer"),
            connected,
            "{confirm}"
        );
        let (status, to) = t
            .page_post(
                &format!("/calendar/bookings/{id}/cancel"),
                "admin",
                "revision=1",
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM messages WHERE booking_mail = 'cancelled'")
                .await,
            0
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn today_tells_an_admin_when_an_unlisted_proxy_shares_the_booking_limit() {
    let mut t = setup().await;
    let kind = shop(&t).await;
    let public = t
        .sql_text(&format!("SELECT key FROM booking_types WHERE id = {kind}"))
        .await;
    let line = "Online booking is turning people away because HighWest sees every visitor as one. Add your proxy\u{2019}s address to HW_TRUSTED_PROXY.";
    // Eleven posts in an hour from one address: the last is turned away.
    async fn flood(t: &T, public: &str, peer: &str, forwarded: bool) {
        let mut last = StatusCode::OK;
        for _ in 0..11 {
            let mut post = from(
                peer,
                Method::POST,
                &format!("/b/{public}"),
                "application/x-www-form-urlencoded",
                b"website=x",
            );
            if forwarded {
                post = with(post, "x-forwarded-for", "198.51.100.4");
            }
            last = t.send(with(post, "origin", ISS)).await.0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS, "{peer}");
    }
    async fn shown(t: &T, role: &str, line: &str) -> bool {
        t.get("/today", Some(&t.person(role)))
            .await
            .2
            .contains(line)
    }
    // A stranger sending the header themselves, and a private peer that forwards nothing.
    flood(&t, &public, "203.0.113.9", true).await;
    flood(&t, &public, "10.9.9.8", false).await;
    assert!(!shown(&t, "admin", line).await);
    // A signed visitor statement gives each visitor a limit of their own.
    let signed = visitor(&t, "ada");
    let mut last = StatusCode::OK;
    for _ in 0..11 {
        let post = from(
            "10.9.9.7",
            Method::POST,
            &format!("/b/{public}"),
            "application/x-www-form-urlencoded",
            b"website=x",
        );
        let post = with(
            with(post, "x-forwarded-for", "198.51.100.4"),
            "x-tent-identity",
            &signed,
        );
        last = t.send(with(post, "origin", ISS)).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    assert!(!shown(&t, "admin", line).await);
    flood(&t, &public, "10.9.9.9", true).await;
    assert!(shown(&t, "admin", line).await);
    assert!(!shown(&t, "member", line).await, "only an admin can fix it");
    t.sql("UPDATE settings SET value = '1' WHERE key = 'booking_proxy_limited_at'")
        .await;
    assert!(!shown(&t, "admin", line).await, "gone after a day");
    // Listed, each visitor has a limit of their own and there is nothing to say.
    behind(&mut t, "10.9.9.9");
    flood(&t, &public, "10.9.9.9", true).await;
    assert!(!shown(&t, "admin", line).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_starter_reminder_says_when_and_goes_to_the_address_typed_on_the_booking() {
    let (t, fake, kind) = ready().await;
    t.reminder().await;
    // The phone names a contact we already know under another address.
    t.sql(
        "INSERT INTO contacts (first_name, email, phone, source, created_at, updated_at)
         VALUES ('Ada', 'old@example.com', '+442000000999', 'manual', 1, 1)",
    )
    .await;
    let start = NOON + 3 * DAY_MS + 3 * HOUR_MS;
    let customer = Customer::Visitor {
        notes: String::new(),
        name: "Ada Lane".into(),
        email: "typed@example.com".into(),
        phone: "+442000000999".into(),
        consent: false,
        zone: "America/New_York".into(),
    };
    let id = t
        .make(
            ask(kind, SAM, start, customer, false),
            &calendar::visitor_actor(kind),
            NOON,
        )
        .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT k.email FROM bookings b JOIN contacts k ON k.id = b.contact_id WHERE b.id = {id}"
        ))
        .await,
        "old@example.com"
    );
    t.drain(NOON).await;
    t.drain(start - DAY_MS).await;
    let message = t
        .sql_i64("SELECT id FROM messages WHERE state = 'waiting'")
        .await;
    let shown = t
        .run(move |c| send::waiting(c, message).unwrap().unwrap())
        .await;
    assert_eq!(shown.to, "typed@example.com");
    assert!(
        shown
            .body
            .contains("your booking on Thu 21 Mar 2030 at 11:00 AM EDT."),
        "{}",
        shown.body
    );
    let seen = shown.seen();
    t.run(move |c| send::approve(c, message, &seen, None, ADMIN, start - DAY_MS).unwrap())
        .await;
    t.deliver(start - DAY_MS).await;
    let sent: Vec<_> = mails(&fake)
        .into_iter()
        .filter(|m| m.1.starts_with(SENT))
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "typed@example.com");
    assert!(sent[0].2.contains("11:00 AM EDT"), "{}", sent[0].2);

    // Moved by staff, the next reminder still waits: the contact never gave that address.
    let new = start + 5 * DAY_MS;
    t.move_to(id, None, new, ADMIN, start - DAY_MS).await;
    t.drain(start - DAY_MS).await;
    t.drain(new - DAY_MS).await;
    t.deliver(new - DAY_MS).await;
    let sent: Vec<_> = mails(&fake)
        .into_iter()
        .filter(|m| m.1.starts_with(SENT))
        .collect();
    assert_eq!(sent.len(), 1);
    let message = t
        .sql_i64("SELECT id FROM messages WHERE state = 'waiting'")
        .await;
    let shown = t
        .run(move |c| send::waiting(c, message).unwrap().unwrap())
        .await;
    assert_eq!(shown.to, "typed@example.com");
    let seen = shown.seen();
    t.run(move |c| send::approve(c, message, &seen, None, ADMIN, new - DAY_MS).unwrap())
        .await;
    t.deliver(new - DAY_MS).await;
    let sent: Vec<_> = mails(&fake)
        .into_iter()
        .filter(|m| m.1.starts_with(SENT))
        .collect();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].0, "typed@example.com");
}

#[test]
fn upgrading_gives_an_untouched_starter_reminder_the_booking_time_and_leaves_an_edited_one() {
    let body = "SELECT json_extract(draft, '$.nodes.b.body') FROM workflows WHERE name = 'Booking reminder'";
    let at = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("{booking_time}"))
        .unwrap();
    for (change, says) in [
        ("", true),
        ("draft_changed_by = 'sam@example.com'", false),
        ("live_version_id = 1", false),
    ] {
        let path = tmpdir().join("highwest.db");
        let mut c = db::open(&path).unwrap();
        db::migrate(&mut c, &path, &db::MIGRATIONS[..at]).unwrap();
        if !change.is_empty() {
            let sql = format!("UPDATE workflows SET {change} WHERE name = 'Booking reminder'");
            c.execute_batch(&sql).unwrap();
        }
        db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
        let now: String = c.query_row(body, [], |r| r.get(0)).unwrap();
        assert_eq!(now.contains("{booking_time}"), says, "{change}: {now}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contacts_three_a_day_never_stops_a_booking_email() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.deliver(NOON).await;
    for (i, hours) in [1, 2].into_iter().enumerate() {
        let at = NOON + 1 + i as i64;
        t.move_to(id, None, start + hours * HOUR_MS, ADMIN, at)
            .await;
        t.deliver(at).await;
    }
    t.call_off(id, true, ADMIN, NOON + 9).await;
    t.deliver(NOON + 9).await;
    assert_eq!(
        t.sql_text(CUSTOMER).await,
        "booked sent; moved sent; moved sent; cancelled sent"
    );
    assert_eq!(
        mails(&fake)
            .iter()
            .filter(|m| m.0 == "ada@example.com")
            .count(),
        4
    );
    // They still count: anything else to this contact waits for tomorrow.
    let contact = t
        .sql_i64(&format!("SELECT contact_id FROM bookings WHERE id = {id}"))
        .await;
    let stops = t
        .run(move |c| {
            send::refusal(c, "email", Some(contact), "ada@example.com", NOON + 10).unwrap()
        })
        .await;
    assert_eq!(stops, Some(send::Refusal::ContactLimit));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitor_is_emailed_though_the_contact_had_three_emails_today() {
    let (t, fake, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let first = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.deliver(NOON).await;
    for (i, hours) in [1, 2].into_iter().enumerate() {
        let at = NOON + 1 + i as i64;
        t.move_to(first, None, start + hours * HOUR_MS, ADMIN, at)
            .await;
        t.deliver(at).await;
    }
    let id = t
        .public_booking(kind, "ada@example.com", start + DAY_MS, NOON + 9)
        .await;
    t.deliver(NOON + 9).await;
    assert_eq!(
        t.sql_i64("SELECT count(DISTINCT contact_id) FROM bookings")
            .await,
        1
    );
    let state = t
        .sql_text(&format!(
            "SELECT state FROM messages WHERE booking_id = {id}"
        ))
        .await;
    assert_eq!(state, "sent");
    let theirs = mails(&fake)
        .iter()
        .filter(|m| m.0 == "ada@example.com")
        .count();
    assert_eq!(theirs, 4, "{:?}", mails(&fake));
    let token = t
        .sql_text(&format!("SELECT token FROM bookings WHERE id = {id}"))
        .await;
    let get = from(
        "203.0.113.9",
        Method::GET,
        &format!("/b/m/{token}?booked=1&tz=UTC"),
        "text/plain",
        b"",
    );
    let page = t.send(get).await.2;
    assert!(page.contains("emailing you these links."), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_are_told_on_the_spot_which_booking_email_will_not_go() {
    let (t, _, kind) = ready().await;
    let admin = t.person("admin");
    let told = async |path: &str, form: &str| {
        let (status, to) = t.page_post(path, "admin", form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
        t.get(&to, Some(&admin)).await.2
    };
    let book = |at: &str, email: &str| {
        booking_form(kind, KIM, day(4), at, "Bo") + &format!("&email={email}&email_customer=on")
    };
    let last = async || t.sql_i64("SELECT max(id) FROM bookings").await;

    let page = told("/calendar/new", &book("09:00", "fine%40example.com")).await;
    assert!(
        page.contains("Booked Bo, ") && !page.contains("not sent") && !page.contains("wasn't"),
        "{page}"
    );

    t.run(|c| {
        inbox::opt_out(c, "email", "bo@example.com", "provider", T0, T0).unwrap();
    })
    .await;
    let page = told("/calendar/new", &book("10:00", "bo%40example.com")).await;
    assert!(
        page.contains("The confirmation to the customer was not sent: unsubscribed from email."),
        "{page}"
    );
    let id = last().await;
    let page = told(
        &format!("/calendar/bookings/{id}/cancel"),
        "revision=1&email_customer=on",
    )
    .await;
    assert!(
        page.contains(
            "The cancellation email to the customer was not sent: unsubscribed from email."
        ),
        "{page}"
    );

    // A contact with no address, and the box ticked.
    let form = booking_form(kind, KIM, day(4), "11:00", "No Mail") + "&email_customer=on";
    let page = told("/calendar/new", &form).await;
    assert!(
        page.contains("The customer wasn&#39;t emailed: this contact has no email address.")
            || page.contains("The customer wasn't emailed: this contact has no email address."),
        "{page}"
    );

    // The day's limit, which the sender has not met yet.
    t.sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1');
         INSERT INTO messages (channel, direction, to_addr, body, state, created_at, sent_at)
           VALUES ('email', 'out', 'x@example.com', '', 'discarded', 1, 9999999999999)",
    )
    .await;
    let page = told("/calendar/new", &book("12:00", "cy%40example.com")).await;
    assert!(
        page.contains("The confirmation to the customer was not sent: today"),
        "{page}"
    );
    assert!(
        page.contains("The email to Kim Roe was not sent: today"),
        "{page}"
    );

    t.sql("UPDATE connections SET state = 'removed', secret_sealed = NULL")
        .await;
    let form = booking_form(kind, KIM, day(4), "13:00", "Di") + "&email=di%40example.com";
    let page = told("/calendar/new", &(form + "&email_customer=on")).await;
    assert!(
        page.contains("No email was sent: email isn") && page.contains("connected."),
        "{page}"
    );
    // Unticked, nothing was expected to go.
    let form = booking_form(kind, KIM, day(4), "14:00", "Ed") + "&email=ed%40example.com";
    let page = told("/calendar/new", &form).await;
    assert!(!page.contains("No email was sent"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_never_learns_why_no_email_went_nor_who_opted_out() {
    let (t, _, kind) = ready().await;
    let start = NOON + 3 * DAY_MS;
    let id = t.public_booking(kind, "zed@example.com", start, NOON).await;
    t.run(|c| {
        inbox::opt_out(c, "email", "zed@example.com", "provider", NOON, NOON).unwrap();
    })
    .await;
    let emailing = async |at: i64| {
        t.run(move |c| booking_mail::emailing(c, id, at).unwrap())
            .await
    };
    assert!(emailing(NOON).await);
    t.deliver(NOON).await;
    assert_eq!(t.sql_text(CUSTOMER).await, "booked failed");
    assert!(emailing(NOON).await, "an opt-out is nobody else's to learn");

    t.sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1');
           INSERT INTO messages (channel, direction, to_addr, body, state, created_at, sent_at)
             VALUES ('email', 'out', 'x@example.com', '', 'discarded', 1, 9999999999999)",
    )
    .await;
    assert!(!emailing(NOON).await);
    let token = t
        .sql_text(&format!("SELECT token FROM bookings WHERE id = {id}"))
        .await;
    t.call_off(id, true, &calendar::visitor_actor(kind), NOON + 1)
        .await;
    let get = from(
        "203.0.113.9",
        Method::GET,
        &format!("/b/m/{token}?done=cancelled&tz=UTC"),
        "text/plain",
        b"",
    );
    // Why no email went is the business's to see, on Today, not the visitor's.
    let page = t.send(get).await.2;
    assert!(
        page.contains("Cancelled") && !page.contains("email") && !page.contains("role=\"alert\""),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_visitors_booking_emails_stop_at_three_a_day_to_one_address_and_the_page_says_so() {
    let (t, fake, kind) = ready().await;
    let visitor = calendar::visitor_actor(kind);
    // The same steps for an address that takes email and one that opted out: the page reads the
    // same for both.
    for (n, address, out) in [(0, "una@example.com", false), (1, "vic@example.com", true)] {
        let base = NOON + n * HOUR_MS;
        let start = NOON + (3 + n) * DAY_MS;
        if out {
            t.run(move |c| {
                inbox::opt_out(c, "email", address, "provider", base, base).unwrap();
            })
            .await;
        }
        let id = t.public_booking(kind, address, start, base).await;
        t.deliver(base).await;
        for i in 1..=2 {
            t.move_to(id, None, start + i * HOUR_MS, &visitor, base + i)
                .await;
            t.deliver(base + i).await;
        }
        let token = t
            .sql_text(&format!("SELECT token FROM bookings WHERE id = {id}"))
            .await;
        let page = async |done: &str| {
            let get = from(
                "203.0.113.9",
                Method::GET,
                &format!("/b/m/{token}?done={done}&tz=UTC"),
                "text/plain",
                b"",
            );
            t.send(get).await.2
        };
        let third = page("moved").await;
        assert!(!third.contains("three booking emails"), "{third}");
        t.call_off(id, true, &visitor, base + 9).await;
        let fourth = page("cancelled").await;
        assert!(
            fourth.contains(
                "We didn't email you about this change: we send one address at most three booking emails a day."
            ),
            "{fourth}"
        );
        t.deliver(base + 9).await;
        let codes = t
            .sql_text(&format!(
                "SELECT group_concat(booking_mail || ' ' || coalesce(error_code, state), '; ')
                 FROM (SELECT * FROM messages WHERE booking_id = {id} ORDER BY id)"
            ))
            .await;
        let expected = if out {
            "booked opted_out; moved opted_out; moved opted_out; cancelled opted_out"
        } else {
            "booked sent; moved sent; moved sent; cancelled contact_limit"
        };
        assert_eq!(codes, expected);
        let after = page("cancelled").await;
        assert!(
            after.contains("at most three booking emails a day.")
                && !after.contains("nsubscribed")
                && !after.contains("available right now"),
            "an opt-out is nobody else's to learn: {after}"
        );
    }
    assert_eq!(
        mails(&fake)
            .iter()
            .filter(|m| m.0 == "una@example.com")
            .count(),
        3
    );
}

const REVIEW: &str = "https://g.page/r/lane-bakery";

/// The starter review request, published and on, with a review link set.
async fn review_ready(link: Option<&str>) -> (T, Fake, i64) {
    let (t, fake, kind) = ready().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
           VALUES ('text', 'twilio', 'TTTTTTTTTTTTTTTTTTTTTT', '{}', x'00', 'connected', 'x', 1, 1)")
        .await;
    if let Some(link) = link {
        t.sql(&format!(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('review_link', '{link}')"
        ))
        .await;
    }
    let id = t
        .sql_i64("SELECT id FROM workflows WHERE name = 'Review request'")
        .await;
    t.run(move |c| {
        assert!(matches!(
            engine::publish(c, id, ADMIN, T0).unwrap(),
            engine::Published::Yes(_)
        ));
        assert!(matches!(
            engine::switch(c, id, true, ADMIN, T0).unwrap(),
            engine::Switched::Yes
        ));
    })
    .await;
    (t, fake, kind)
}

async fn ended(t: &T) -> i64 {
    t.sql_i64("SELECT count(*) FROM events WHERE type = 'booking_ended'")
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_starter_review_request_is_a_draft_made_once_and_the_link_is_checked() {
    let (t, _fake, _kind) = ready().await;
    let starter = "SELECT count(*) FROM workflows WHERE name = 'Review request' AND state = 'off'
                     AND live_version_id IS NULL
                     AND json_extract(draft, '$.triggers[0].type') = 'booking_ended'";
    assert_eq!(t.sql_i64(starter).await, 1);
    for ok in [REVIEW, "https://example.com", "https://a.co/x?y=1"] {
        assert!(send::review_link_ok(ok), "{ok}");
    }
    for bad in [
        "http://example.com",
        "example.com",
        "https://",
        "https://nodot",
        "https://a b.com",
        "https://u@evil.com",
        "https://x.com/{first_name}",
        "javascript:alert(1)",
    ] {
        assert!(!send::review_link_ok(bad), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_ending_asks_once_two_hours_later_and_a_restart_changes_nothing() {
    let (t, fake, kind) = review_ready(Some(REVIEW)).await;
    let start = NOON + 3 * DAY_MS;
    let end = start + 30 * MIN_MS;
    let id = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(end - MIN_MS).await;
    assert_eq!(ended(&t).await, 0);
    t.drain(end).await;
    assert_eq!(ended(&t).await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE run_id IS NOT NULL")
            .await,
        0
    );
    // Later passes, and the same database opened again, start nothing more.
    t.drain(end + MIN_MS).await;
    t.drain(end + 3 * HOUR_MS).await;
    assert_eq!(ended(&t).await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM booking_ends").await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM runs").await, 1);
    let body = t
        .sql_text("SELECT body FROM messages WHERE run_id IS NOT NULL")
        .await;
    assert!(
        body.contains(REVIEW) && body.contains("Lane Bakery"),
        "{body}"
    );
    let _ = (id, fake);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_booking_is_not_asked_and_a_moved_one_is_asked_at_its_new_end_only() {
    let (t, _fake, kind) = review_ready(Some(REVIEW)).await;
    let start = NOON + 3 * DAY_MS;
    let gone = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let moved = t
        .staff_booking(kind, "kim@example.org", start + HOUR_MS, NOON)
        .await;
    t.call_off(gone, false, ADMIN, NOON + HOUR_MS).await;
    let later = start + 5 * HOUR_MS;
    t.move_to(moved, Some(SAM), later, ADMIN, NOON + HOUR_MS)
        .await;
    t.drain(start + 3 * HOUR_MS).await;
    assert_eq!(ended(&t).await, 0, "neither ended yet");
    t.drain(later + 30 * MIN_MS).await;
    assert_eq!(ended(&t).await, 1);
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE booking_id = {moved}"
        ))
        .await,
        1
    );
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE booking_id = {gone}"
        ))
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_booking_type_filter_picks_which_endings_start_a_workflow() {
    let (t, _fake, own) = ready().await;
    let second = t
        .run(|c| {
            let fields = TypeFields {
                name: "Other".into(),
                ..kind(&[SAM])
            };
            calendar::save_type(c, None, &fields, ADMIN, 1)
                .unwrap()
                .unwrap()
        })
        .await;
    let tag = |type_id: i64| {
        json!({ "v": 1, "triggers": [{ "type": "booking_ended", "typeId": type_id }],
                "start": "a", "nodes": { "a": { "type": "add_tag", "tag": "done", "next": null } } })
    };
    let other_flow = t.live_workflow(tag(second)).await;
    let own_flow = t.live_workflow(tag(own)).await;
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(own, "ada@example.com", start, NOON).await;
    t.drain(start + 30 * MIN_MS).await;
    let runs = |w: i64| format!("SELECT count(*) FROM runs WHERE workflow_id = {w}");
    assert_eq!(t.sql_i64(&runs(other_flow)).await, 0);
    assert_eq!(t.sql_i64(&runs(own_flow)).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_review_link_the_message_is_not_made_and_the_scheduler_wakes_for_an_end() {
    let (t, _fake, kind) = review_ready(None).await;
    let start = NOON + 3 * DAY_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let end = start + 30 * MIN_MS;
    // With the booking's own emails gone, the end of the booking is the next thing due.
    t.deliver(NOON).await;
    let wake = t
        .run(move |c| engine::next_wake(c, end - HOUR_MS).unwrap())
        .await;
    assert_eq!(wake, Some(end));
    t.drain(end).await;
    t.drain(end + 3 * HOUR_MS).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM messages WHERE run_id IS NOT NULL")
            .await,
        0
    );
    let why = t
        .sql_text("SELECT group_concat(result) FROM run_steps WHERE node_id = 'd'")
        .await;
    assert!(why.contains("No review link"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_booking_event_sends_by_itself_unless_an_agent_made_or_moved_the_booking() {
    let (t, _fake, kind) = ready().await;
    for event in ["booking_made", "booking_moved", "booking_ended"] {
        t.live_workflow(
            json!({ "v": 2, "triggers": [{ "type": event }], "start": "a", "nodes": {
            "a": { "type": "send_email", "subject": event, "body": "Hi", "next": null } } }),
        )
        .await;
    }
    // The first message is about the old time, so moving the booking takes it back.
    let visitor = calendar::visitor_actor(kind);
    for (n, (made, moved, wanted)) in [
        (
            visitor.as_str(),
            visitor.as_str(),
            "discarded -, queued -, queued -",
        ),
        (ADMIN, ADMIN, "discarded -, queued -, queued -"),
        (
            ADMIN,
            "agent:a1:max@example.com",
            "discarded -, waiting agent, waiting agent",
        ),
        ("voice", ADMIN, "discarded agent, queued -, waiting agent"),
    ]
    .into_iter()
    .enumerate()
    {
        let start = NOON + (2 + n as i64) * DAY_MS;
        let email = format!("b{n}@example.com");
        // The address was on file already, so nobody has to check it.
        t.contact_at(&email, ADMIN, NOON).await;
        let id = t
            .make(ask(kind, SAM, start, known(&email), true), made, NOON)
            .await;
        t.drain(NOON).await;
        let first = if made == "voice" {
            "waiting agent"
        } else {
            "queued -"
        };
        assert_eq!(
            t.reminders().await.split("; ").last(),
            Some(first),
            "{made}"
        );
        t.move_to(id, None, start + HOUR_MS, moved, NOON).await;
        t.drain(NOON).await;
        let end = t
            .sql_i64(&format!("SELECT end_at FROM bookings WHERE id = {id}"))
            .await;
        t.drain(end).await;
        assert_eq!(
            t.sql_text(&format!(
                "SELECT group_concat(m.state || ' ' || coalesce(m.waiting_reason, '-'), ', ' ORDER BY m.id)
                 FROM messages m JOIN runs r ON r.id = m.run_id WHERE r.booking_id = {id}"
            ))
            .await,
            wanted,
            "{made} {moved}"
        );
    }
}

/// Case D: a follow-up that waits for a weekday and a window, and stops once they book.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_ups_wait_for_their_day_and_stop_once_the_contact_books() {
    let (t, fake, kind) = ready().await;
    // Monday noon: Tuesday 09:00, then Thursday 08:00.
    let (tuesday, thursday) = (NOON + 21 * HOUR_MS, NOON + 68 * HOUR_MS);
    let def = json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "lead" }], "start": "a", "nodes": {
        "a": { "type": "wait", "until": "09:00", "days": ["tue"], "next": "b" },
        "b": { "type": "send_email", "subject": "One", "body": "Hi {first_name}", "next": "c" },
        "c": { "type": "wait", "until": "08:00", "days": ["thu"], "windowEnd": "09:00", "next": "d" },
        "d": { "type": "send_email", "subject": "Two", "body": "Still there?", "next": null } } });
    let flow = t.live_workflow(def.clone()).await;
    let steady = t.live_workflow(def).await;
    // Off until someone turns it on, and only with the switch itself.
    t.run(move |c| {
        let s: String = c
            .query_row(
                "SELECT settings FROM workflows WHERE id = ?1",
                [flow],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!engine::stops_on_booking(&s));
        engine::set_switch(c, flow, "stopOnBooking", true, ADMIN, NOON).unwrap();
    })
    .await;
    let ada = t.named("ada@example.com", "Ada", NOON).await;
    let bea = t.named("bea@example.com", "Bea", NOON).await;
    for id in [ada, bea] {
        t.tag_at(id, "lead", ADMIN, NOON).await;
    }
    t.drain(NOON).await;
    t.drain(tuesday - MIN_MS).await;
    assert!(t.outbox().await.is_empty());
    t.drain(tuesday).await;
    while t.pass(tuesday).await > 0 {}
    assert_eq!(fake.sends().len(), 4, "each contact from each workflow");
    let ended = "SELECT group_concat(contact_id || ' ' || state || ' ' || coalesce(end_reason, '-'), '; ' ORDER BY workflow_id, contact_id) FROM runs";
    let visit = ask(
        kind,
        SAM,
        thursday + 48 * HOUR_MS,
        Customer::Existing(ada),
        true,
    );
    t.make(visit, ADMIN, tuesday + HOUR_MS).await;
    assert_eq!(
        t.sql_text(ended).await,
        format!("{ada} stopped they booked; {bea} waiting -; {ada} waiting -; {bea} waiting -")
    );
    t.drain(thursday).await;
    while t.pass(thursday).await > 0 {}
    let two = |s: &[Value]| {
        s.iter()
            .filter(|m| m["msg"]["subject"] == "Two")
            .map(|m| m["msg"]["to"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let mut to = two(&fake.sends());
    to.sort();
    assert_eq!(
        to,
        ["ada@example.com", "bea@example.com", "bea@example.com"]
    );
    let _ = steady;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_email_step_carries_its_own_contacts_link_and_keeps_it_nowhere() {
    let (t, fake, kind) = ready().await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "booking_made" }], "start": "a", "nodes": {
        "a": { "type": "send_email", "subject": "Booked for {booking_date}",
               "body": "At {booking_place}. Change it: {booking_link}", "next": "b" },
        "b": { "type": "send_email", "layout": "designed", "subject": "Laid out",
               "body": "**See you.**\n[Button: Change it]({booking_link})", "next": null } } }),
    )
    .await;
    let start = NOON + 48 * HOUR_MS;
    let mut made = Vec::new();
    for (n, email) in ["ada@example.com", "bea@example.com"]
        .into_iter()
        .enumerate()
    {
        let id = t
            .public_booking(kind, email, start + n as i64 * HOUR_MS, NOON)
            .await;
        let token = t
            .sql_text(&format!("SELECT token FROM bookings WHERE id = {id}"))
            .await;
        made.push((email, format!("{ISS}/b/m/{token}"), token));
    }
    assert_ne!(made[0].2, made[1].2);
    // One staff made has no page of its own.
    t.staff_booking(kind, "cy@example.com", start + 2 * HOUR_MS, NOON)
        .await;
    made.push(("cy@example.com", "reply to this message".into(), "-".into()));
    t.drain(NOON).await;
    while t.pass(NOON).await > 0 {}
    let sends = fake.sends();
    for (email, way, token) in &made {
        let m = sends
            .iter()
            .map(|s| &s["msg"])
            .find(|m| m["to"] == *email && m["subject"].as_str().unwrap().starts_with("Booked for"))
            .unwrap();
        assert_eq!(m["subject"], "Booked for Wed 20 Mar 2030");
        let text = m["text"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("At 12 Main Street. Change it: {way}")),
            "{text}"
        );
        let laid_out = sends
            .iter()
            .map(|s| &s["msg"])
            .find(|m| m["to"] == *email && m["subject"] == "Laid out")
            .unwrap();
        let (text, html) = (
            laid_out["text"].as_str().unwrap(),
            laid_out["html"].as_str().unwrap(),
        );
        assert!(
            text.starts_with(&format!("See you.\n\nChange it: {way}\n\n--")),
            "{text}"
        );
        assert_eq!(
            html.contains(&format!("href=\"{way}\"")),
            token != "-",
            "{html}"
        );
        if token != "-" {
            assert_eq!(
                t.sql_i64(&format!(
                    "SELECT count(*) FROM messages WHERE body || coalesce(design, '') LIKE '%{token}%'"
                ))
                .await,
                0
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_a_booking_ended_workflow_on_asks_nobody_whose_booking_was_already_over() {
    let (t, _fake, kind) = review_ready(Some(REVIEW)).await;
    let asks = t
        .sql_i64("SELECT id FROM workflows WHERE name = 'Review request'")
        .await;
    let switch = |on: bool, at: i64| {
        t.run(move |c| {
            engine::switch(c, asks, on, ADMIN, at).unwrap();
        })
    };
    switch(false, NOON).await;
    let start = NOON + 3 * DAY_MS;
    let end = start + 30 * MIN_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.staff_booking(kind, "bo@example.com", start + 4 * HOUR_MS, NOON)
        .await;
    t.drain(end).await;
    switch(true, end + HOUR_MS).await;
    t.drain(end + HOUR_MS + MIN_MS).await;
    assert_eq!(ended(&t).await, 0, "it was off when Ada's booking ended");
    // Turned on while on, and a booking that ends later, both still count.
    switch(true, end + 4 * HOUR_MS).await;
    t.drain(end + 4 * HOUR_MS).await;
    assert_eq!(ended(&t).await, 1);
}

/// The copy is from before the booking ended: they may have been asked in the time it undid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_that_ended_before_a_restore_is_not_asked_about_again_by_itself() {
    let (t, _fake, kind) = review_ready(Some(REVIEW)).await;
    let start = NOON + 3 * DAY_MS;
    let end = start + 30 * MIN_MS;
    for (email, start) in [
        ("ada@example.com", start),
        ("bo@example.com", start + 6 * HOUR_MS),
    ] {
        t.contact_at(email, ADMIN, NOON).await;
        t.staff_booking(kind, email, start, NOON).await;
    }
    t.come_back(end + HOUR_MS, end + 2 * HOUR_MS).await;
    for hours in [2, 4, 5, 6, 8, 9] {
        t.drain(end + hours * HOUR_MS).await;
    }
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(to_addr || ' ' || state, ', ' ORDER BY id) FROM messages WHERE run_id IS NOT NULL"
        )
        .await,
        "ada@example.com waiting, bo@example.com queued"
    );
}

/// The private link is never kept, so the stored words are not the words that went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_after_a_text_with_a_booking_link_is_still_found_at_the_provider() {
    let (t, fake) = super::texts::text_setup("twilio").await;
    let kind = shop(&t).await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "booking_made" }], "start": "a", "nodes": {
        "a": { "type": "send_text", "body": "Change it: {booking_link}", "next": null } } }),
    )
    .await;
    let ada = t
        .texter("ada@example.com", "Ada", super::texts::ADA_PHONE, true)
        .await;
    let booking = t
        .make(
            ask(
                kind,
                SAM,
                NOON + 48 * HOUR_MS,
                Customer::Existing(ada),
                false,
            ),
            ADMIN,
            NOON,
        )
        .await;
    t.sql(&format!(
        "UPDATE bookings SET token = 'AAAAAAAAAAAAAAAAAAAAAA' WHERE id = {booking}"
    ))
    .await;
    t.drain(NOON).await;
    assert_eq!(t.pass(NOON).await, 1);
    let sent = fake.sends();
    assert_eq!(
        sent[0]["msg"]["Body"],
        format!("Change it: {ISS}/b/m/AAAAAAAAAAAAAAAAAAAAAA")
    );
    fake.list_sends();
    let now = highwest::now_ms();
    t.sql(&format!(
        "UPDATE messages SET state = 'sending', provider_id = NULL, sent_at = {now} WHERE channel = 'text'"
    ))
    .await;
    send::reconcile(&t.state, now).await.unwrap();
    assert_eq!(
        t.sql_text("SELECT state FROM messages WHERE channel = 'text'")
            .await,
        "sent"
    );
}

/// A reminder a day before and one an hour before, each an email.
async fn two_reminders(t: &T) -> i64 {
    let before = |hours: i64, next: &str| json!({ "type": "wait", "before": { "hours": hours }, "next": next });
    let mail = |subject: &str, next: Value| json!({ "type": "send_email", "subject": subject, "body": "See you soon", "next": next });
    t.live_workflow(
        json!({ "v": 2, "triggers": [{ "type": "booking_made" }], "start": "a", "nodes": {
            "a": before(24, "b"), "b": mail("Reminder: tomorrow", json!("c")),
            "c": before(1, "d"), "d": mail("Reminder: in an hour", Value::Null) } }),
    )
    .await
}

fn reminders_sent(fake: &Fake) -> Vec<String> {
    mails(fake)
        .into_iter()
        .map(|m| m.1)
        .filter(|s| s.starts_with(SENT))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reminder_missed_in_a_pause_is_skipped_and_the_next_still_goes() {
    let start = NOON + 3 * DAY_MS;
    // Paused while it waits for the day before, and before it has even begun to wait.
    for waiting in [true, false] {
        let (t, fake, kind) = ready().await;
        let id = two_reminders(&t).await;
        if !waiting {
            t.staff_booking(kind, "ada@example.com", start, NOON).await;
            t.hold(id, true, NOON).await;
        } else {
            t.staff_booking(kind, "ada@example.com", start, NOON).await;
            t.drain(NOON).await;
            t.hold(id, true, NOON).await;
        }
        t.drain(start - 5 * HOUR_MS).await;
        t.deliver(start - 5 * HOUR_MS).await;
        t.hold(id, false, start - 5 * HOUR_MS).await;
        for at in [start - 5 * HOUR_MS, start - HOUR_MS] {
            t.drain(at).await;
            t.deliver(at).await;
        }
        assert_eq!(
            t.sql_text("SELECT group_concat(node_id || ' ' || state || ' ' || coalesce(result, ''), '; ' ORDER BY node_id) FROM run_steps")
                .await,
            "a skipped Its time passed while the workflow was paused; \
             b skipped Its time passed while the workflow was paused; c done ; d done Queued",
            "{waiting}"
        );
        assert_eq!(t.reminders().await, "sent -", "{waiting}");
        assert_eq!(reminders_sent(&fake), ["Reminder: in an hour"], "{waiting}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_meant_for_before_a_booking_goes_once_it_began_in_a_pause() {
    let (t, fake, kind) = ready().await;
    let id = two_reminders(&t).await;
    let start = NOON + 3 * DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    // The first is queued, not sent, when the pause comes.
    t.drain(NOON).await;
    t.drain(start - DAY_MS).await;
    t.hold(id, true, start - DAY_MS).await;
    t.deliver(start - DAY_MS).await;
    t.hold(id, false, start + HOUR_MS).await;
    t.drain(start + HOUR_MS).await;
    t.deliver(start + HOUR_MS).await;
    assert_eq!(reminders_sent(&fake), Vec::<String>::new());
    assert_eq!(t.reminders().await, "discarded -");
    assert_eq!(t.run_of(booking).await, "stopped booking started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_booking_ends_a_paused_run_and_one_that_ended_meanwhile_starts_nobody() {
    let (t, _fake, kind) = ready().await;
    let reminds = two_reminders(&t).await;
    let asks = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "booking_ended" }], "start": "a",
                "nodes": { "a": { "type": "add_tag", "tag": "done", "next": null } } }),
        )
        .await;
    let start = NOON + 3 * DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    for id in [reminds, asks] {
        t.hold(id, true, NOON).await;
    }
    t.move_to(booking, Some(SAM), start + HOUR_MS, ADMIN, NOON)
        .await;
    assert_eq!(
        t.sql_text(&format!(
            "SELECT state FROM runs WHERE workflow_id = {reminds} ORDER BY id LIMIT 1"
        ))
        .await,
        "stopped"
    );
    // It ended an hour before Resume, and no pass came in between.
    let end = start + HOUR_MS + 30 * MIN_MS;
    t.hold(asks, false, end + HOUR_MS).await;
    t.drain(end + HOUR_MS).await;
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE workflow_id = {asks}"
        ))
        .await,
        0
    );
}

// ---- A booking nobody came to --------------------------------------------------------------------

/// Starts from a no-show: a tag, a wait, then an email.
async fn chases_no_shows(t: &T) -> i64 {
    t.live_workflow(
        json!({ "v": 2, "triggers": [{ "type": "booking_no_show" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "missed", "next": "w" },
            "w": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
            "b": { "type": "send_email", "subject": "We missed you", "body": "Book again?", "next": null } } }),
    )
    .await
}

impl T {
    /// Marks a booking missed, or takes it back; what it said if refused.
    async fn missed(&self, id: i64, missed: bool, who: &str, now: i64) -> Option<String> {
        let who = who.to_owned();
        self.run(move |c| {
            calendar::mark_no_show(c, id, missed, &who, now)
                .unwrap()
                .err()
                .map(|why| why.message)
        })
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_no_show_starts_a_workflow_once_and_undoing_it_ends_the_run() {
    let (t, fake, kind) = ready().await;
    chases_no_shows(&t).await;
    let start = NOON + DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let runs = "SELECT count(*) FROM runs";
    assert_eq!(
        t.missed(booking, true, ADMIN, start - 1).await.as_deref(),
        Some("This booking hasn't started yet.")
    );
    let after = start + HOUR_MS;
    for _ in 0..2 {
        assert_eq!(t.missed(booking, true, ADMIN, after).await, None);
    }
    t.drain(after).await;
    assert_eq!(t.sql_i64(runs).await, 1);
    assert_eq!(t.run_of(booking).await, "waiting -");

    assert_eq!(t.missed(booking, false, ADMIN, after).await, None);
    assert_eq!(t.run_of(booking).await, "stopped no-show undone");
    // Marked again, it is a no-show, and nobody is chased a second time.
    assert_eq!(t.missed(booking, true, ADMIN, after).await, None);
    t.drain(after + DAY_MS).await;
    t.deliver(after + DAY_MS).await;
    assert_eq!(t.sql_i64(runs).await, 1);
    assert!(!mails(&fake).iter().any(|m| m.1 == "We missed you"));
    assert_eq!(
        t.sql_text(
            "SELECT group_concat(action, ', ' ORDER BY id) FROM activity WHERE action LIKE '%no-show%'"
        )
        .await,
        "marked a booking as a no-show, undid a no-show, marked a booking as a no-show"
    );

    let gone = t
        .staff_booking(kind, "bo@example.com", start + 5 * HOUR_MS, NOON)
        .await;
    t.call_off(gone, false, ADMIN, NOON).await;
    assert_eq!(
        t.missed(gone, true, ADMIN, start + DAY_MS).await.as_deref(),
        Some("This booking was cancelled, so nobody missed it.")
    );
}

/// A run that failed is not among those the undoing ends, so trying it again is refused instead,
/// whether the no-show started it or something that did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_an_undone_no_show_is_not_tried_again() {
    let (t, _fake, kind) = ready().await;
    let task = json!({ "type": "add_task", "title": "Call them", "next": null });
    t.live_workflow(
        json!({ "v": 2, "triggers": [{ "type": "booking_no_show" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "tag": "missed", "next": "b" }, "b": task } }),
    )
    .await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "missed" }], "start": "b",
            "nodes": { "b": task } }),
    )
    .await;
    let start = NOON + DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let after = start + HOUR_MS;
    t.sql(
        "CREATE TEMP TRIGGER crash BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'crash'); END",
    )
    .await;
    t.missed(booking, true, ADMIN, after).await;
    for minute in 0..4 {
        t.drain(after + minute * MIN_MS).await;
    }
    t.sql("DROP TRIGGER temp.crash").await;
    let states = "SELECT group_concat(state, ', ' ORDER BY id) FROM runs";
    assert_eq!(t.sql_text(states).await, "failed, failed");
    let again = async |run: i64| {
        t.run(
            move |c| match engine::retry_run(c, run, ADMIN, after).unwrap() {
                engine::Retried::Yes => "yes",
                engine::Retried::Missing => "missing",
                engine::Retried::No(why) => why,
            },
        )
        .await
    };
    t.missed(booking, false, ADMIN, after).await;
    for run in [1, 2] {
        assert_eq!(again(run).await, "The no-show was undone since.");
    }
    // Missed after all, one is; undone once more, that ends it.
    t.missed(booking, true, ADMIN, after).await;
    assert_eq!(again(2).await, "yes");
    t.missed(booking, false, ADMIN, after).await;
    assert_eq!(t.sql_text(states).await, "failed, stopped");
    assert_eq!(again(2).await, "That run hasn't failed.");
    t.drain(after + DAY_MS).await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM tasks").await, 0);
}

/// A web request the mark led to, held since a restore, goes with it, two workflows on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_no_show_drops_the_held_web_request_it_led_to() {
    let (t, _fake, kind) = ready().await;
    chases_no_shows(&t).await;
    t.live_workflow(
        json!({ "v": 2, "triggers": [{ "type": "tag_added", "tag": "missed" }], "start": "a", "nodes": {
            "a": { "type": "web_request", "method": "POST", "url": "https://good.example/orders" } } }),
    )
    .await;
    let start = NOON + DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let after = start + HOUR_MS;
    t.missed(booking, true, ADMIN, after).await;
    t.drain(after).await;
    let marker = t.path.with_file_name(".restored-at");
    std::fs::write(&marker, "x").unwrap();
    t.run(move |c| {
        engine::pause_if_restored(c, &marker, after + 1).unwrap();
        engine::resume(c, ADMIN, after + 2).unwrap();
    })
    .await;
    webstep::pass(&t.state, after + 3).await.unwrap();
    let held =
        "SELECT count(*) FROM runs JOIN step_jobs ON run_id = id WHERE waiting_for = 'person'";
    assert_eq!(t.sql_i64(held).await, 1);
    assert_eq!(t.missed(booking, false, ADMIN, after + 4).await, None);
    assert_eq!(t.sql_i64("SELECT count(*) FROM step_jobs").await, 0);
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    t.page_post(&format!("/runs/{run}/request/send"), "member", "node=a")
        .await;
    assert_eq!(
        webstep::pass(&t.state, after + DAY_MS).await.unwrap(),
        0,
        "nothing is left to send"
    );
    assert_eq!(
        t.sql_text("SELECT group_concat(end_reason, ', ') FROM runs")
            .await,
        "no-show undone, no-show undone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_no_show_drops_its_queued_message_and_leaves_other_runs() {
    let (t, fake, kind) = ready().await;
    chases_no_shows(&t).await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "booking_made" }], "start": "w", "nodes": {
            "w": { "type": "wait", "for": { "days": 30 }, "next": "a" },
            "a": { "type": "add_tag", "tag": "month", "next": null } } }),
    )
    .await;
    let start = NOON + DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.drain(NOON).await;
    let after = start + HOUR_MS;
    t.missed(booking, true, ADMIN, after).await;
    t.drain(after).await;
    t.drain(after + HOUR_MS).await;
    assert_eq!(t.reminders().await, "queued -");
    assert_eq!(t.missed(booking, false, ADMIN, after + HOUR_MS).await, None);
    t.deliver(after + HOUR_MS).await;
    assert_eq!(t.reminders().await, "discarded -");
    assert!(!mails(&fake).iter().any(|m| m.1 == "We missed you"));
    assert_eq!(
        t.sql_text("SELECT group_concat(state, ', ' ORDER BY id) FROM runs")
            .await,
        "waiting, done",
        "the booking's own run goes on"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_no_show_leaves_the_message_for_a_person_and_it_cannot_stop_a_persons() {
    let (t, fake, kind) = ready().await;
    chases_no_shows(&t).await;
    let now = highwest::now_ms();
    let start = now - HOUR_MS;
    let first = t
        .staff_booking(kind, "ada@example.com", now + DAY_MS, now)
        .await;
    let second = t
        .staff_booking(kind, "bo@example.com", now + 2 * DAY_MS, now)
        .await;
    t.deliver(now).await;
    let mark = |id: i64, on: bool| json!({ "bookingId": id, "noShow": on });
    let (status, out) = t.tool("mark_no_show", "member", mark(first, true)).await;
    assert_eq!(
        (status, &out["message"]),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            &json!("This booking hasn't started yet.")
        )
    );
    t.sql(&format!(
        "UPDATE bookings SET start_at = {start} - id * {HOUR_MS}, end_at = {start} - id * {HOUR_MS} + 1800000"
    ))
    .await;
    let out = t.tool_ok("mark_no_show", mark(first, true)).await;
    assert_eq!(out["booking"]["noShow"], true);
    t.missed(second, true, ADMIN, now).await;
    t.drain(now + MIN_MS).await;
    let later = now + 2 * HOUR_MS;
    // The person's no-show has a run still going: only a person undoes that.
    let (status, out) = t.tool("mark_no_show", "member", mark(second, false)).await;
    assert_eq!(
        (status, &out["error"]),
        (StatusCode::FORBIDDEN, &json!("not_allowed")),
        "{out}"
    );
    assert_eq!(t.run_of(second).await, "waiting -");
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM bookings WHERE no_show_at IS NOT NULL")
            .await,
        2
    );
    t.drain(later).await;
    t.deliver(later).await;
    assert_eq!(t.reminders().await, "waiting agent; sent -");
    assert_eq!(
        mails(&fake)
            .iter()
            .filter(|m| m.1 == "We missed you")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_asks_whether_the_booking_was_missed() {
    let (t, _fake, kind) = ready().await;
    let asks = |trigger: &str| {
        json!({ "v": 1, "triggers": [{ "type": trigger }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [{ "field": "no_show", "op": "yes" }] }, "yes": "y", "no": "n" },
            "y": { "type": "add_note", "body": "missed", "next": null },
            "n": { "type": "add_note", "body": "came", "next": null } } })
    };
    t.live_workflow(asks("booking_ended")).await;
    let by_hand = t.live_workflow(asks("started_by_hand")).await;
    let start = NOON + DAY_MS;
    let ada = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.staff_booking(kind, "bo@example.com", start + HOUR_MS, NOON)
        .await;
    t.missed(ada, true, ADMIN, start + MIN_MS).await;
    let after = start + 3 * HOUR_MS;
    t.drain(after).await;
    let notes = |email: &str| {
        format!(
            "SELECT coalesce(group_concat(n.body, ', ' ORDER BY n.id), '') FROM notes n
             JOIN contacts k ON k.id = n.contact_id WHERE k.email = '{email}'"
        )
    };
    assert_eq!(t.sql_text(&notes("ada@example.com")).await, "missed");
    assert_eq!(t.sql_text(&notes("bo@example.com")).await, "came");
    // Started by hand, it is about their latest booking that has begun.
    t.staff_booking(kind, "ada@example.com", after + DAY_MS, after)
        .await;
    let who = t
        .sql_i64("SELECT id FROM contacts WHERE email = 'ada@example.com'")
        .await;
    t.run(move |c| {
        engine::start_by_hand(c, by_hand, who, ADMIN, after).unwrap();
    })
    .await;
    t.drain(after).await;
    assert_eq!(
        t.sql_text(&notes("ada@example.com")).await,
        "missed, missed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staff_mark_a_no_show_on_the_booking() {
    let (t, _fake, kind) = ready().await;
    chases_no_shows(&t).await;
    let now = highwest::now_ms();
    let id = t
        .staff_booking(kind, "ada@example.com", now + DAY_MS, now)
        .await;
    let sheet = format!("/calendar/bookings/{id}");
    let act = format!("{sheet}/no-show");
    let read = |role: &'static str| {
        let (t, sheet) = (&t, &sheet);
        async move { t.get(sheet, Some(&t.person(role))).await.2 }
    };
    assert!(!read("member").await.contains("no-show"));
    let (status, _, page) = t.submit("member", &act, "missed=yes").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(page.contains("This booking hasn't started yet."), "{page}");
    t.sql("UPDATE bookings SET start_at = start_at - 90000000, end_at = end_at - 90000000")
        .await;
    assert!(read("member").await.contains("Mark as no-show"));
    assert!(!read("viewer").await.contains("Mark as no-show"));
    let (status, _, _) = t.submit("viewer", &act, "missed=yes").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, to, _) = t.submit("member", &act, "missed=yes").await;
    assert_eq!((status, &to), (StatusCode::SEE_OTHER, &sheet));
    let marked = read("member").await;
    assert!(
        marked.contains("badge\">No-show<") && marked.contains("Undo no-show"),
        "{marked}"
    );
    t.submit("member", &act, "missed=no").await;
    let undone = read("member").await;
    assert!(
        undone.contains("Mark as no-show") && undone.contains("Marked and undone before."),
        "{undone}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_no_show_leaves_nothing_that_still_goes() {
    // `out`: the email was with the provider when it was undone, and came back to be tried again.
    for out in [false, true] {
        let (t, fake, kind) = ready().await;
        let sam = t
            .sql_i64(&format!("SELECT id FROM staff WHERE email = '{SAM}'"))
            .await;
        t.live_workflow(
            json!({ "v": 2, "triggers": [{ "type": "booking_no_show" }], "start": "a", "nodes": {
                "a": { "type": "send_email", "subject": "We missed you", "body": "Book again?", "next": "b" },
                "b": { "type": "alert_team", "channel": "email", "people": [sam], "toOwner": false,
                       "subject": "Missed", "body": "They missed it", "next": "c" },
                "c": { "type": "add_tag", "tag": "missed", "next": null } } }),
        )
        .await;
        // What the no-show leads to by way of another workflow is its doing too.
        t.live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "missed" }], "start": "w", "nodes": {
                "w": { "type": "wait", "for": { "hours": 1 }, "next": "a" },
                "a": { "type": "send_email", "subject": "Still there?", "body": "Hi", "next": null } } }),
        )
        .await;
        let start = NOON + DAY_MS;
        let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
        t.deliver(NOON).await;
        let after = start + HOUR_MS;
        t.missed(booking, true, ADMIN, after).await;
        t.drain(after).await;
        let now_is = async |state: &str| {
            t.sql(&format!(
                "UPDATE messages SET state = '{state}' WHERE run_id IS NOT NULL"
            ))
            .await;
        };
        if out {
            now_is("sending").await;
        }
        t.missed(booking, false, ADMIN, after).await;
        if out {
            now_is("queued").await;
        }
        for at in [after, after + 2 * HOUR_MS] {
            t.drain(at).await;
            while t.pass(at).await > 0 {}
        }
        for sent in fake.sends() {
            let subject = sent["msg"]["subject"].as_str().unwrap();
            assert!(
                !["We missed you", "Missed", "Still there?"].contains(&subject),
                "{out} {subject}"
            );
        }
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM runs WHERE state IN ('running', 'waiting')")
                .await,
            0
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_no_show_is_no_longer_one_and_can_be_missed_again() {
    let (t, _fake, kind) = ready().await;
    chases_no_shows(&t).await;
    let start = NOON + DAY_MS;
    let booking = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    let after = start + HOUR_MS;
    t.missed(booking, true, ADMIN, after).await;
    t.drain(after).await;
    let marked = "SELECT count(*) FROM bookings WHERE no_show_at IS NOT NULL";
    // Someone else at the same time: they still missed it.
    t.move_to(booking, Some(KIM), start, ADMIN, after).await;
    assert_eq!(t.sql_i64(marked).await, 1);
    let again = start + 2 * DAY_MS;
    t.move_to(booking, Some(KIM), again, ADMIN, after).await;
    assert_eq!(t.sql_i64(marked).await, 0);
    assert_eq!(t.run_of(booking).await, "stopped booking moved");
    assert!(t.missed(booking, true, ADMIN, after).await.is_some());
    assert_eq!(t.missed(booking, true, ADMIN, again + HOUR_MS).await, None);
    assert_eq!(t.run_of(booking).await, "running -");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_that_ended_in_a_pause_starts_nobody_once_a_restore_is_resumed_too() {
    let (t, _fake, kind) = ready().await;
    let tags = |tag: &str| {
        json!({ "v": 1, "triggers": [{ "type": "booking_ended" }], "start": "a",
            "nodes": { "a": { "type": "add_tag", "tag": tag, "next": null } } })
    };
    let asks = t.live_workflow(tags("asked")).await;
    let other = t.live_workflow(tags("other")).await;
    let start = NOON + 3 * DAY_MS;
    let end = start + 30 * MIN_MS;
    t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.hold(asks, true, NOON).await;
    // Everything waits after a restore: the ends since are only looked at once that is resumed.
    t.sql(&format!(
        "INSERT INTO settings (key, value) VALUES ('paused_after_restore', '{NOON}'), ('restored_at', '{NOON}')"
    ))
    .await;
    t.hold(asks, false, end + HOUR_MS).await;
    t.run(move |c| engine::resume(c, ADMIN, end + 2 * HOUR_MS).unwrap())
        .await;
    t.drain(end + 2 * HOUR_MS).await;
    assert_eq!(
        t.sql_text("SELECT group_concat(workflow_id) FROM runs")
            .await,
        other.to_string()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_starter_review_request_skips_a_no_show() {
    let (t, _fake, kind) = review_ready(Some(REVIEW)).await;
    let start = NOON + 3 * DAY_MS;
    let ada = t.staff_booking(kind, "ada@example.com", start, NOON).await;
    t.staff_booking(kind, "bo@example.com", start + HOUR_MS, NOON)
        .await;
    t.missed(ada, true, ADMIN, start + HOUR_MS).await;
    for hours in [2, 5] {
        t.drain(start + hours * HOUR_MS).await;
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(to_addr) FROM messages WHERE run_id IS NOT NULL")
            .await,
        "bo@example.com"
    );
    assert_eq!(t.run_of(ada).await, "done finished");
}
