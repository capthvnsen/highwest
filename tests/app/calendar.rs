//! K1: the team calendar. Made-up people on a made-up team; nothing is sent.

use super::*;
use highwest::calendar::{self, Booked, Customer, Request as Ask, TypeFields};
use jiff::civil::{Date, date};
use jiff::tz::TimeZone;
use rusqlite::Connection;

pub(super) const SAM: &str = "sam@example.com";
const KIM: &str = "kim@example.com";
const LEE: &str = "lee@example.com";
const STAFF: &str = "person:admin@example.com";
const FORM: &str = "form:1";
const MIN: i64 = 60_000;

fn utc() -> TimeZone {
    TimeZone::get("Etc/UTC").unwrap()
}

/// A day this far from today, so page tests never fall into the past.
pub(super) fn day(ahead: i64) -> Date {
    jiff::Timestamp::from_millisecond(highwest::now_ms() + ahead * DAY_MS)
        .unwrap()
        .to_zoned_datetime(utc())
        .date()
}

fn at(date: Date, h: u16, m: u16, tz: &TimeZone) -> i64 {
    calendar::clock(date, h * 60 + m, tz).unwrap()
}

/// Sam, Kim and Lee on the team, taking bookings every day from 09:00 to 17:00.
pub(super) fn team(c: &Connection, takes: &[&str]) {
    for (email, name) in [(SAM, "Sam Poe"), (KIM, "Kim Roe"), (LEE, "Lee Moe")] {
        c.execute(
            "INSERT OR IGNORE INTO staff (email, name, last_seen_at) VALUES (?1, ?2, 1)",
            [email, name],
        )
        .unwrap();
    }
    for email in takes {
        let hours = (0..7).map(|d| (d, 540, 1020)).collect();
        calendar::save_hours(c, email, true, &hours, STAFF, 1)
            .unwrap()
            .unwrap();
    }
}

pub(super) fn kind(people: &[&str]) -> TypeFields {
    TypeFields {
        name: "Intro".into(),
        minutes: 30,
        gap_minutes: 0,
        notice_minutes: 240,
        days_ahead: 365,
        details: String::new(),
        place: String::new(),
        enabled: true,
        people: people.iter().map(|p| (*p).to_owned()).collect(),
        take_turns: false,
    }
}

fn add_kind(c: &Connection, f: &TypeFields) -> i64 {
    calendar::save_type(c, None, f, STAFF, 1).unwrap().unwrap()
}

fn key() -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    format!("test-request-{:08}", N.fetch_add(1, Ordering::SeqCst))
}

fn ask(type_id: i64, person: Option<&str>, start: i64) -> Ask {
    Ask {
        type_id,
        person: person.map(str::to_owned),
        start,
        customer: Customer::New {
            name: "Ada Lovelace".into(),
            email: None,
            phone: None,
        },
        key: key(),
        email_customer: true,
    }
}

fn booked(c: &Connection, r: &Ask, actor: &str, now: i64) -> Result<i64, String> {
    match calendar::book(c, r, actor, now, &Default::default()).unwrap() {
        Ok(Booked::New(id) | Booked::Again(id)) => Ok(id),
        Err(why) => Err(why.message),
    }
}

fn who(c: &Connection, id: i64) -> String {
    calendar::entry(c, id).unwrap().unwrap().person
}

/// Every pair of live rows of one person that breaks the rule that keeps a person's rows apart.
fn broken(c: &Connection) -> i64 {
    c.query_row(
        "SELECT count(*) FROM bookings a JOIN bookings b ON a.id < b.id AND a.person_email = b.person_email
         WHERE a.cancelled_at IS NULL AND b.cancelled_at IS NULL
           AND NOT (a.start_at >= b.end_at + max(a.gap_minutes, b.gap_minutes) * 60000
                 OR b.start_at >= a.end_at + max(a.gap_minutes, b.gap_minutes) * 60000)",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// A database of its own for the rules, without the pages.
fn rules() -> Connection {
    let path = tmpdir().join("highwest.db");
    let mut c = db::open(&path).unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    c
}

impl T {
    pub(super) async fn run<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> R + Send + 'static,
    ) -> R {
        self.db.call(move |c| Ok(f(c))).await.unwrap()
    }

    /// The team, and one booking type with these people.
    pub(super) async fn calendar(&self, takes: &[&'static str], people: &[&'static str]) -> i64 {
        let (takes, people) = (takes.to_vec(), people.to_vec());
        self.run(move |c| {
            team(c, &takes);
            add_kind(c, &kind(&people))
        })
        .await
    }

    pub(super) async fn page_of(&self, path: &str, role: &str) -> (StatusCode, String) {
        let (status, _, body) = self.get(path, Some(&self.person(role))).await;
        (status, body)
    }

    async fn rows(&self) -> i64 {
        self.sql_i64("SELECT count(*) FROM bookings WHERE cancelled_at IS NULL")
            .await
    }
}

/// The team with one person taking one kind of booking; that kind's id.
pub(super) async fn team_with(t: &T, person: &'static str) -> i64 {
    t.calendar(&[person], &[person]).await
}

/// The New booking form's fields; a name only when one is typed.
pub(super) fn booking_form(
    type_id: i64,
    person: &str,
    date: Date,
    time: &str,
    name: &str,
) -> String {
    let name = match name {
        "" => String::new(),
        name => format!("&name={}", fe(name)),
    };
    format!(
        "type_id={type_id}&person={}&date={date}&time={}&request_key={}{name}",
        fe(person),
        fe(time),
        key()
    )
}

/// The open sheet alone: the week behind it has its own person list.
fn sheet_of(page: &str) -> &str {
    &page[page
        .find("<aside class=\"deal-sheet")
        .expect("a sheet is open")..]
}

/// A new booking type for these people, as an admin makes it on the page.
async fn make_type(t: &T, people: &[&str]) {
    let people: String = people
        .iter()
        .map(|p| format!("&person={}", fe(p)))
        .collect();
    let form =
        format!("name=Intro&minutes=30&gap=0&notice=0&ahead=30&details=&place=&enabled=on{people}");
    let (status, to) = t.page_post("/calendar/types", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_booking_type_works_without_a_second_save() {
    let t = setup().await;
    t.run(|c| {
        team(c, &[]);
        // Kim has already said no.
        calendar::save_hours(c, KIM, false, &Vec::new(), STAFF, 1)
            .unwrap()
            .unwrap();
    })
    .await;
    make_type(&t, &[SAM, KIM]).await;
    let (sam, kim, lee) = t
        .run(|c| {
            let of = |who| calendar::person_hours(c, who).unwrap();
            (of(SAM), of(KIM), of(LEE))
        })
        .await;
    assert_eq!(sam, Some((true, (0..5).map(|d| (d, 540, 1020)).collect())));
    assert_eq!(
        kim,
        Some((false, Vec::new())),
        "a saved choice is left alone"
    );
    assert_eq!(lee, None, "not on the type");
    let (_, types) = t.page_of("/calendar/types", "admin").await;
    assert!(!types.contains("nobody on it takes bookings"), "{types}");

    // A later type does the same for whoever has still never saved, as its page says.
    let (_, page) = t.page_of("/calendar/types/new", "admin").await;
    assert!(page.contains(
        "People on a booking type take bookings Monday to Friday, 9 to 5, unless they saved their own hours."
    ));
    make_type(&t, &[LEE, KIM]).await;
    let (kim, lee) = t
        .run(|c| {
            let of = |who| calendar::person_hours(c, who).unwrap();
            (of(KIM), of(LEE))
        })
        .await;
    assert_eq!(kim, Some((false, Vec::new())));
    assert_eq!(lee, Some((true, (0..5).map(|d| (d, 540, 1020)).collect())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_calendar_save_says_saved() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    // `said` starts the notice: a booking's names what became of it.
    let check = async |path: &str, form: String, said: &str| {
        let (status, to) = t.page_post(path, "admin", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{path}: {to}");
        assert!(to.ends_with("&saved=1"), "{path}: {to}");
        let (_, page) = t.page_of(&to, "admin").await;
        let plain = format!("<p class=\"notice\" role=\"status\">{said}");
        // With no email connected, a change the customer was to hear about says that too.
        let unsent = format!("<span class=\"notice-title\">{said}");
        assert!(
            page.contains(&plain) || page.contains(&unsent),
            "{path}: {page}"
        );
        let again = t.page_of(&to.replace("&saved=1", ""), "admin").await.1;
        assert!(!again.contains(&plain) && !again.contains(&unsent));
    };
    check(
        "/calendar/hours",
        format!("who={}&takes=on&day0=on&a0from=09%3A00&a0to=17%3A00&day1=on&a1from=09%3A00&a1to=17%3A00&day2=on&a2from=09%3A00&a2to=17%3A00&day3=on&a3from=09%3A00&a3to=17%3A00&day4=on&a4from=09%3A00&a4to=17%3A00&day5=on&a5from=09%3A00&a5to=17%3A00&day6=on&a6from=09%3A00&a6to=17%3A00", fe(SAM)),
        "Saved.</p>",
    )
    .await;
    let when = d.strftime("%a %-d %b %Y").to_string();
    check(
        "/calendar/new",
        booking_form(id, SAM, d, "10:00", "Bo"),
        &format!("Booked Bo, {when}, 10:00 AM to 10:30 AM"),
    )
    .await;
    check(
        "/calendar/bookings/1/reschedule",
        format!("revision=1&person={}&date={d}&time=11%3A00", fe(SAM)),
        &format!("Saved Bo's booking: {when}, 11:00 AM to 11:30 AM"),
    )
    .await;
    check(
        "/calendar/bookings/1/cancel",
        "revision=2".into(),
        "Cancelled Bo's booking, ",
    )
    .await;
    check(
        "/calendar/block",
        format!("person={}&from={d}T13%3A00&until={d}T14%3A00", fe(SAM)),
        "Saved.</p>",
    )
    .await;
    let block = t
        .sql_i64("SELECT id FROM bookings WHERE contact_id IS NULL")
        .await;
    check(
        &format!("/calendar/bookings/{block}/remove"),
        String::new(),
        "Saved.</p>",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hours_with_no_day_ticked_warn_and_booking_types_lead_to_their_page() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let warned = "No days are ticked, so ";
    let (status, to) = t
        .page_post(
            "/calendar/hours",
            "admin",
            &format!("who={}&takes=on", fe(SAM)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let page = t.page_of(&to, "admin").await.1;
    assert!(
        page.contains(warned) && page.contains(" won't get any bookings."),
        "{page}"
    );
    // Not taking bookings at all is what they asked for: plain "Saved."
    let (_, to) = t
        .page_post("/calendar/hours", "admin", &format!("who={}", fe(SAM)))
        .await;
    assert!(!t.page_of(&to, "admin").await.1.contains(warned));

    let key = t
        .sql_text(&format!("SELECT key FROM booking_types WHERE id = {id}"))
        .await;
    let list = t.page_of("/calendar/types", "admin").await.1;
    assert!(
        list.contains(&format!("/b/{key}\">Open page</a>")),
        "{list}"
    );
    let form = t.page_of("/calendar/types/new", "admin").await.1;
    assert!(
        form.contains("<a href=\"/settings/email\">Settings</a>")
            && form.contains("<a class=\"btn\" href=\"/calendar/types\">Cancel</a>"),
        "{form}"
    );
    let sheet = t.page_of("/calendar/new", "admin").await.1;
    assert!(
        sheet.contains("You can book outside working hours."),
        "{sheet}"
    );
}

// ---- Never double booked ------------------------------------------------------------------

async fn rush(people: &[&'static str]) -> (T, Vec<(StatusCode, String)>) {
    let t = Arc::new(setup().await);
    let id = t.calendar(people, people).await;
    let chosen = if people.len() == 1 { people[0] } else { "" };
    let date = day(7);
    let tok = t.person("member");
    let gate = Arc::new(tokio::sync::Barrier::new(50));
    let sends: Vec<_> = (0..50)
        .map(|i| {
            let (t, tok, gate) = (t.clone(), tok.clone(), gate.clone());
            let form = booking_form(id, chosen, date, "10:00", &format!("Person {i}"));
            tokio::spawn(async move {
                gate.wait().await;
                let (status, _, body) = t
                    .post_form("/calendar/new", &tok, Some(ISS), Some("same-origin"), &form)
                    .await;
                (status, body)
            })
        })
        .collect();
    let mut out = Vec::new();
    for s in sends {
        out.push(s.await.unwrap());
    }
    (Arc::into_inner(t).unwrap(), out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_bookings_at_once_for_one_person_and_time_book_exactly_once() {
    let (t, out) = rush(&[SAM]).await;
    let won = out
        .iter()
        .filter(|(s, _)| *s == StatusCode::SEE_OTHER)
        .count();
    let lost = out
        .iter()
        .filter(|(s, body)| *s == StatusCode::CONFLICT && body.contains("Sam Poe is busy then."))
        .count();
    assert_eq!((won, lost), (1, 49));
    assert_eq!(t.rows().await, 1);
    // The refused ones left nothing behind: no contact, no timeline line.
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE action = 'booked'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_bookings_at_once_with_three_people_book_one_each() {
    let (t, out) = rush(&[SAM, KIM, LEE]).await;
    let won = out
        .iter()
        .filter(|(s, _)| *s == StatusCode::SEE_OTHER)
        .count();
    let lost = out
        .iter()
        .filter(|(s, body)| {
            *s == StatusCode::CONFLICT
                && body.contains(
                    "Everyone on this booking type is already booked, blocked or busy then.",
                )
        })
        .count();
    assert_eq!((won, lost), (3, 47));
    assert_eq!(
        t.sql_i64("SELECT count(DISTINCT person_email) FROM bookings")
            .await,
        3
    );
    assert_eq!(t.run(broken).await, 0);
}

/// A small repeatable random source: no new crate for one test.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[test]
fn random_bookings_moves_blocks_cancels_and_hours_never_double_book() {
    let tz = utc();
    let first = date(2027, 5, 3);
    let now = at(first, 0, 0, &tz);
    let (mut books, mut moves, mut blocks, mut cancels, mut refusals) = (0, 0, 0, 0, 0);
    for seed in 1..=12u64 {
        let c = rules();
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let people = [SAM, KIM, LEE];
        team(&c, &people);
        let kinds: Vec<i64> = [(30, 0), (45, 10), (90, 30), (15, 60)]
            .iter()
            .map(|&(minutes, gap_minutes)| {
                add_kind(
                    &c,
                    &TypeFields {
                        minutes,
                        gap_minutes,
                        notice_minutes: 0,
                        ..kind(&people)
                    },
                )
            })
            .collect();
        for step in 0..300 {
            let person = people[r.below(3) as usize];
            let wanted = (r.below(2) == 0).then_some(person);
            let actor = if r.below(4) == 0 { FORM } else { STAFF };
            let start =
                at(first, 8, 0, &tz) + r.below(3) as i64 * DAY_MS + r.below(40) as i64 * 15 * MIN;
            let some: Option<(i64, i64, bool)> = c
                .query_row(
                    "SELECT id, revision, kind = 'block' FROM bookings WHERE cancelled_at IS NULL ORDER BY (id * ?1) % 101, id LIMIT 1",
                    [r.below(100) as i64 + 1],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .ok();
            // Any database error here (the trigger firing) means the rules let something through.
            match (r.below(10), some) {
                (0..=3, _) => {
                    let id = kinds[r.below(4) as usize];
                    match calendar::book(
                        &c,
                        &ask(id, wanted, start),
                        actor,
                        now,
                        &Default::default(),
                    )
                    .unwrap()
                    {
                        Ok(_) => books += 1,
                        Err(_) => refusals += 1,
                    }
                }
                (4 | 5, Some((id, revision, false))) => {
                    match calendar::reschedule(
                        &c,
                        id,
                        revision,
                        wanted,
                        start,
                        actor,
                        now,
                        &Default::default(),
                    )
                    .unwrap()
                    {
                        Ok(()) => moves += 1,
                        Err(_) => refusals += 1,
                    }
                }
                (6, _) => {
                    let end = start + (r.below(20) as i64 + 1) * 15 * MIN;
                    match calendar::block(&c, person, start, end, "", STAFF, now).unwrap() {
                        Ok(_) => blocks += 1,
                        Err(_) => refusals += 1,
                    }
                }
                (7, Some((id, revision, false))) => {
                    calendar::cancel(&c, id, revision, STAFF, now)
                        .unwrap()
                        .unwrap();
                    cancels += 1;
                }
                (7, Some((id, _, true))) => calendar::unblock(&c, id, STAFF, now).unwrap(),
                (8, _) => {
                    let from = 480 + r.below(5) as u16 * 60;
                    let hours = (0..7).map(|d| (d, from, from + 480)).collect();
                    calendar::save_hours(&c, person, r.below(4) != 0, &hours, STAFF, now)
                        .unwrap()
                        .unwrap();
                }
                _ => {}
            }
            assert_eq!(broken(&c), 0, "seed {seed} step {step}");
        }
    }
    assert!(
        books > 300 && moves > 50 && blocks > 50 && cancels > 50 && refusals > 300,
        "books {books} moves {moves} blocks {blocks} cancels {cancels} refusals {refusals}"
    );
}

#[test]
fn the_database_itself_refuses_an_overlapping_row() {
    let c = rules();
    team(&c, &[SAM, KIM]);
    let id = add_kind(&c, &kind(&[SAM]));
    c.execute_batch(
        "INSERT INTO contacts (first_name, source, created_at, updated_at) VALUES ('Ada', 'manual', 1, 1)",
    )
    .unwrap();
    let raw = |person: &str, from: i64, to: i64, gap: i64| {
        c.execute(
            "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, gap_minutes, source, created_at, updated_at)
             VALUES ('booking', ?1, ?2, 1, ?3, ?4, ?5, 'staff', 1, 1)",
            params![id, person, from * MIN, to * MIN, gap],
        )
    };
    raw(SAM, 600, 630, 0).unwrap();
    for (from, to, gap) in [
        (600, 630, 0),
        (629, 700, 0),
        (570, 601, 0),
        (590, 700, 0),
        (610, 620, 0),
        (635, 660, 10),
        (560, 595, 10),
    ] {
        let refused = raw(SAM, from, to, gap).unwrap_err().to_string();
        assert!(
            refused.contains("booking overlaps"),
            "{from} {to} {gap}: {refused}"
        );
    }
    // Ends are exclusive, a gap exactly kept is enough, and another person is another calendar.
    raw(SAM, 630, 660, 0).unwrap();
    raw(SAM, 670, 700, 10).unwrap();
    raw(KIM, 600, 630, 0).unwrap();
    // The earlier row's gap binds a later one that asks for none.
    assert!(raw(SAM, 705, 730, 0).is_err());
    let moved = c.execute(
        "UPDATE bookings SET start_at = ?1, end_at = ?2 WHERE id = 2",
        [610 * MIN, 640 * MIN],
    );
    assert!(moved.unwrap_err().to_string().contains("booking overlaps"));
    assert!(
        c.execute("UPDATE bookings SET person_email = ?1 WHERE id = 4", [SAM])
            .is_err()
    );
    // A cancelled row takes no time, and cannot come back over what replaced it.
    c.execute("UPDATE bookings SET cancelled_at = 5 WHERE id = 1", [])
        .unwrap();
    raw(SAM, 600, 630, 0).unwrap();
    assert!(
        c.execute("UPDATE bookings SET cancelled_at = NULL WHERE id = 1", [])
            .is_err()
    );
    assert_eq!(broken(&c), 0);
}

#[test]
fn free_time_is_kept_on_both_sides_by_the_larger_of_the_two() {
    let c = rules();
    team(&c, &[SAM]);
    let plain = add_kind(&c, &kind(&[SAM]));
    let roomy = add_kind(
        &c,
        &TypeFields {
            gap_minutes: 15,
            ..kind(&[SAM])
        },
    );
    let tz = utc();
    let d = date(2027, 5, 3);
    let now = at(d, 0, 0, &tz);
    let try_at =
        |id, h, m| booked(&c, &ask(id, Some(SAM), at(d, h, m, &tz)), STAFF, now).map(|_| ());
    try_at(roomy, 10, 0).unwrap();
    let busy = Err("Sam Poe is busy then.".to_owned());
    assert_eq!(
        try_at(plain, 10, 40),
        busy,
        "10 minutes after a roomy booking"
    );
    assert_eq!(try_at(plain, 9, 20), busy, "10 minutes before it");
    assert_eq!(try_at(plain, 10, 45), Ok(()));
    assert_eq!(
        try_at(plain, 11, 15),
        Ok(()),
        "back to back with no free time asked"
    );
    assert_eq!(try_at(roomy, 11, 50), busy);
    assert_eq!(try_at(roomy, 12, 0), Ok(()));
}

// ---- Time zones and daylight saving -------------------------------------------------------

#[test]
fn on_both_clock_change_days_skipped_times_are_not_offered_and_repeated_ones_once() {
    let tz = TimeZone::get("America/New_York").unwrap();
    let words = |d: Date, ranges: &[(u16, u16)]| -> Vec<String> {
        calendar::starts(d, ranges, 30, &tz)
            .into_iter()
            .map(|s| calendar::zoned(s, &tz).strftime("%H:%M %Z").to_string())
            .collect()
    };
    let spring = words(date(2027, 3, 14), &[(60, 240)]);
    assert_eq!(spring, ["01:00 EST", "01:30 EST", "03:00 EDT", "03:30 EDT"]);
    let autumn = words(date(2027, 11, 7), &[(60, 180)]);
    assert_eq!(autumn, ["01:00 EDT", "01:30 EDT", "02:00 EST", "02:30 EST"]);
    for (d, nine) in [
        (date(2027, 3, 14), "09:00 EDT"),
        (date(2027, 11, 7), "09:00 EST"),
    ] {
        assert_eq!(words(d, &[(540, 600)]), [nine, &nine.replace(":00", ":30")]);
    }
    // Length is elapsed time: 01:00 to 03:00 holds one hour in spring, so only 01:00 fits an hour.
    assert_eq!(
        calendar::starts(date(2027, 3, 14), &[(60, 180)], 60, &tz).len(),
        1
    );
    // Starts step by 30 minutes, or by the length if shorter.
    assert_eq!(
        calendar::starts(date(2027, 5, 3), &[(540, 600)], 15, &tz).len(),
        4
    );
    assert_eq!(
        calendar::starts(date(2027, 5, 3), &[(540, 720)], 90, &tz).len(),
        4
    );
    assert_eq!(
        calendar::starts(date(2027, 5, 3), &[(1380, 1440)], 60, &tz).len(),
        1,
        "to midnight"
    );
}

#[test]
fn bookings_and_blocks_around_a_clock_change_land_where_the_clock_says() {
    let c = rules();
    team(&c, &[SAM]);
    c.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('time_zone', 'America/New_York')",
        [],
    )
    .unwrap();
    let tz = TimeZone::get("America/New_York").unwrap();
    let id = add_kind(&c, &kind(&[SAM]));
    let now = at(date(2027, 3, 1), 12, 0, &tz);
    assert_eq!(
        calendar::clock(date(2027, 3, 14), 150, &tz),
        None,
        "02:30 is skipped"
    );
    for d in [date(2027, 3, 14), date(2027, 11, 7)] {
        // A visitor may book 09:00 on both days: it is offered.
        booked(&c, &ask(id, Some(SAM), at(d, 9, 0, &tz)), FORM, now).unwrap();
    }
    // Blocking 01:00 to 02:00 on the autumn day covers the hour that happens twice.
    let d = date(2027, 11, 7);
    let from = calendar::block_edge(d.at(1, 0, 0, 0), &tz, false).unwrap();
    let to = calendar::block_edge(d.at(2, 0, 0, 0), &tz, true).unwrap();
    assert_eq!(to - from, 120 * MIN);
    let gap = d.at(1, 30, 0, 0);
    assert_eq!(
        calendar::block_edge(gap, &tz, true).unwrap()
            - calendar::block_edge(gap, &tz, false).unwrap(),
        60 * MIN
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skipped_clock_time_is_refused_on_the_page() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('time_zone', 'America/New_York')")
        .await;
    let (status, body) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, date(2027, 3, 14), "02:30", "Ada"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("because the clocks change."), "{body}");
    assert_eq!(t.rows().await, 0);
}

// ---- Who, when and what is allowed --------------------------------------------------------

#[test]
fn anyone_but_a_signed_in_person_keeps_to_hours_notice_and_offered_times() {
    let c = rules();
    team(&c, &[SAM]);
    let id = add_kind(&c, &kind(&[SAM]));
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 8, 0, &tz);
    let visitor = |h, m| booked(&c, &ask(id, Some(SAM), at(d, h, m, &tz)), FORM, now);
    assert_eq!(
        visitor(18, 0),
        Err("That time isn't offered.".into()),
        "outside hours"
    );
    assert_eq!(
        visitor(13, 10),
        Err("That time isn't offered.".into()),
        "between starts"
    );
    assert_eq!(
        visitor(11, 30),
        Err("That's too soon to book.".into()),
        "inside notice"
    );
    visitor(12, 0).unwrap();
    // Whoever is free is bound the same way.
    assert!(booked(&c, &ask(id, None, at(d, 18, 0, &tz)), FORM, now).is_err());
    // Staff may go outside working hours and notice.
    for (h, m) in [(18, 0), (13, 10), (8, 30)] {
        booked(&c, &ask(id, Some(SAM), at(d, h, m, &tz)), STAFF, now).unwrap();
    }
    // A moved booking is bound the same way.
    let moved = calendar::reschedule(
        &c,
        1,
        1,
        Some(SAM),
        at(d, 20, 0, &tz),
        FORM,
        now,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(moved.unwrap_err().message, "That time isn't offered.");
}

#[test]
fn nobody_books_the_past_or_further_ahead_than_the_type_allows() {
    let c = rules();
    team(&c, &[SAM]);
    let id = add_kind(
        &c,
        &TypeFields {
            days_ahead: 10,
            ..kind(&[SAM])
        },
    );
    let tz = utc();
    let today = date(2027, 5, 10);
    let now = at(today, 12, 0, &tz);
    let on = |d: Date| booked(&c, &ask(id, Some(SAM), at(d, 10, 0, &tz)), STAFF, now).map(|_| ());
    assert_eq!(
        on(date(2027, 5, 9)),
        Err("Pick today or a later day.".into())
    );
    assert_eq!(on(today), Ok(()), "earlier today is allowed for staff");
    assert_eq!(on(date(2027, 5, 20)), Ok(()));
    assert_eq!(
        on(date(2027, 5, 21)),
        Err("This booking type can be booked 10 days ahead at most.".into())
    );
}

#[test]
fn a_type_that_is_off_a_person_not_listed_and_a_person_turned_off_are_refused() {
    let c = rules();
    team(&c, &[SAM, KIM]);
    let id = add_kind(&c, &kind(&[SAM, LEE]));
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 0, 0, &tz);
    let with = |p: Option<&str>, h| booked(&c, &ask(id, p, at(d, h, 0, &tz)), STAFF, now);
    assert_eq!(
        with(Some(KIM), 9),
        Err("Kim Roe isn't on this booking type.".into())
    );
    assert_eq!(
        with(Some(LEE), 9),
        Err("Lee Moe doesn't take bookings.".into())
    );
    assert_eq!(who(&c, with(None, 9).unwrap()), SAM);
    let short = Ask {
        key: "short".into(),
        ..ask(id, Some(SAM), at(d, 10, 0, &tz))
    };
    assert_eq!(
        booked(&c, &short, STAFF, now),
        Err("Start a new booking.".into())
    );
    // Turned off between the page being shown and the booking being sent.
    calendar::save_hours(&c, SAM, false, &Vec::new(), STAFF, now)
        .unwrap()
        .unwrap();
    assert_eq!(
        with(None, 11),
        Err("Nobody on this booking type takes bookings yet.".into())
    );
    assert_eq!(
        with(Some(SAM), 11),
        Err("Sam Poe doesn't take bookings.".into())
    );
    calendar::save_hours(&c, SAM, true, &Vec::new(), STAFF, now)
        .unwrap()
        .unwrap();
    calendar::save_type(
        &c,
        Some(id),
        &TypeFields {
            enabled: false,
            ..kind(&[SAM])
        },
        STAFF,
        now,
    )
    .unwrap()
    .unwrap();
    assert_eq!(with(Some(SAM), 11), Err("This booking type is off.".into()));
    assert_eq!(with(None, 11), Err("This booking type is off.".into()));
}

#[test]
fn whoever_is_free_goes_to_the_least_busy_then_the_longest_waiting_then_by_email() {
    let c = rules();
    team(&c, &[SAM, KIM, LEE]);
    let id = add_kind(&c, &kind(&[SAM, KIM, LEE]));
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 0, 0, &tz);
    let take = |h, m, now| {
        who(
            &c,
            booked(&c, &ask(id, None, at(d, h, m, &tz)), STAFF, now).unwrap(),
        )
    };
    // Nobody has had one: by email.
    assert_eq!(take(9, 0, now + 1), KIM);
    assert_eq!(take(10, 0, now + 2), LEE);
    assert_eq!(take(11, 0, now + 3), SAM);
    // One each today: the longest since their last.
    assert_eq!(take(12, 0, now + 4), KIM);
    // Lee and Sam have fewer than Kim today.
    assert_eq!(take(13, 0, now + 5), LEE);
    assert_eq!(take(14, 0, now + 6), SAM);
    // Fewest that day beats a longer wait: Kim has now waited longest, and has one more today.
    booked(&c, &ask(id, Some(KIM), at(d, 15, 0, &tz)), STAFF, now).unwrap();
    assert_eq!(take(16, 0, now + 8), LEE);
    // On a day nobody has one, the longest wait wins over the first email.
    let next = d.tomorrow().unwrap();
    booked(
        &c,
        &ask(
            id,
            Some(KIM),
            at(d.tomorrow().unwrap().tomorrow().unwrap(), 9, 0, &tz),
        ),
        STAFF,
        now + 20,
    )
    .unwrap();
    let first = booked(&c, &ask(id, None, at(next, 9, 0, &tz)), STAFF, now + 21).unwrap();
    assert_eq!(who(&c, first), SAM);
    // Outside everyone's hours staff still book; someone working then goes first.
    let hours = (0..7).map(|d| (d, 1080, 1200)).collect();
    calendar::save_hours(&c, KIM, true, &hours, STAFF, now)
        .unwrap()
        .unwrap();
    assert_eq!(take(18, 0, now + 9), KIM);
}

fn turns(people: &[&str]) -> TypeFields {
    TypeFields {
        take_turns: true,
        ..kind(people)
    }
}

#[test]
fn a_type_taking_turns_goes_by_the_oldest_booking_of_the_type_not_the_busiest_day() {
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 0, 0, &tz);
    // Sam holds two that day, taken first; Kim and Lee one each, taken later.
    let who_next = |take_turns: bool| {
        let c = rules();
        team(&c, &[SAM, KIM, LEE]);
        let fields = TypeFields {
            take_turns,
            ..kind(&[SAM, KIM, LEE])
        };
        let id = add_kind(&c, &fields);
        for (who, h, m, n) in [
            (SAM, 9, 0, 1),
            (SAM, 9, 30, 2),
            (KIM, 10, 0, 3),
            (LEE, 10, 30, 4),
        ] {
            booked(&c, &ask(id, Some(who), at(d, h, m, &tz)), STAFF, now + n).unwrap();
        }
        let next = booked(&c, &ask(id, None, at(d, 14, 0, &tz)), STAFF, now + 5).unwrap();
        who(&c, next)
    };
    assert_eq!(who_next(false), KIM, "the usual way: the fewest that day");
    assert_eq!(who_next(true), SAM, "turns: the oldest booking of the type");
}

#[test]
fn taking_turns_goes_round_three_people_and_skips_whoever_is_not_free() {
    let c = rules();
    team(&c, &[SAM, KIM, LEE]);
    let id = add_kind(&c, &turns(&[SAM, KIM, LEE]));
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 0, 0, &tz);
    let take = |actor, h, m, n| {
        booked(&c, &ask(id, None, at(d, h, m, &tz)), actor, now + n).map(|b| who(&c, b))
    };
    // Nobody has had one: by email. Then round again, in the same order.
    for (n, (h, expect)) in [
        (9, KIM),
        (10, LEE),
        (11, SAM),
        (12, KIM),
        (13, LEE),
        (14, SAM),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(take(STAFF, h, 0, n as i64 + 1), Ok(expect.into()));
    }
    // Kim is next, and busy then: Lee, the next oldest, takes it.
    calendar::block(
        &c,
        KIM,
        at(d, 15, 0, &tz),
        at(d, 15, 30, &tz),
        "",
        STAFF,
        now,
    )
    .unwrap()
    .unwrap();
    assert_eq!(take(STAFF, 15, 0, 7), Ok(LEE.into()));
    // Kim works mornings only now. For a form or a page nobody is booked outside their hours,
    // so Kim, the oldest, is skipped and Sam has it.
    let mornings = (0..7).map(|d| (d, 540, 720)).collect();
    calendar::save_hours(&c, KIM, true, &mornings, STAFF, now)
        .unwrap()
        .unwrap();
    assert_eq!(take(FORM, 16, 0, 8), Ok(SAM.into()));
    assert_eq!(broken(&c), 0);
}

#[test]
fn a_move_keeps_the_person_where_they_are_free_and_picks_again_where_they_are_not() {
    let c = rules();
    team(&c, &[SAM, KIM, LEE]);
    let id = add_kind(&c, &turns(&[SAM, KIM, LEE]));
    let tz = utc();
    let d = date(2027, 5, 4);
    let now = at(d, 0, 0, &tz);
    let made: Vec<i64> = [(9, 1), (10, 2), (11, 3)]
        .into_iter()
        .map(|(h, n)| booked(&c, &ask(id, None, at(d, h, 0, &tz)), STAFF, now + n).unwrap())
        .collect();
    let (kims, lees) = (made[0], made[1]);
    assert_eq!((who(&c, kims), who(&c, lees)), (KIM.into(), LEE.into()));
    let assigned = |b: i64| -> i64 {
        c.query_row("SELECT assigned_at FROM bookings WHERE id = ?1", [b], |r| {
            r.get(0)
        })
        .unwrap()
    };
    let go = |b: i64, h: u16, n: i64| {
        let revision = calendar::entry(&c, b).unwrap().unwrap().revision;
        calendar::reschedule(
            &c,
            b,
            revision,
            None,
            at(d, h, 0, &tz),
            FORM,
            now + n,
            &Default::default(),
        )
        .unwrap()
        .map(|()| who(&c, b))
        .map_err(|why| why.message)
    };
    // Lee is the oldest of the others, yet Kim is free at 12:00 and keeps it.
    assert_eq!(go(kims, 12, 4), Ok(KIM.into()));
    assert_eq!(
        assigned(kims),
        now + 1,
        "not handed over, so not a new turn"
    );
    // Kim is not free at 13:00: the oldest of those who are, Lee, is picked again.
    calendar::block(
        &c,
        KIM,
        at(d, 13, 0, &tz),
        at(d, 13, 30, &tz),
        "",
        STAFF,
        now,
    )
    .unwrap()
    .unwrap();
    assert_eq!(go(kims, 13, 5), Ok(LEE.into()));
    assert_eq!(assigned(kims), now + 5);
    // Lee is free at 14:00 and keeps their own.
    assert_eq!(go(lees, 14, 6), Ok(LEE.into()));
    assert_eq!(broken(&c), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_type_saves_how_it_hands_out_bookings_and_older_forms_keep_the_usual_way() {
    let t = setup().await;
    t.calendar(&[SAM, KIM], &[SAM]).await;
    let form = format!(
        "name=Intro&minutes=30&gap=0&notice=0&ahead=30&details=&place=&enabled=on&person={}&person={}",
        fe(SAM),
        fe(KIM)
    );
    let turns = || t.sql_i64("SELECT take_turns FROM booking_types WHERE id = 2");
    let (status, _) = t.page_post("/calendar/types", "admin", &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(turns().await, 0, "a form without the choice");
    let (_, page) = t.page_of("/calendar/types/2", "admin").await;
    assert!(page.contains("Take turns: the next free person"), "{page}");
    assert!(
        page.contains(r#"value="free" checked"#) && !page.contains(r#"value="turns" checked"#),
        "{page}"
    );
    let (status, _) = t
        .page_post(
            "/calendar/types/2",
            "admin",
            &format!("{form}&assign=turns"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(turns().await, 1);
    let (_, page) = t.page_of("/calendar/types/2", "admin").await;
    assert!(page.contains(r#"value="turns" checked"#), "{page}");
    let (status, _) = t
        .page_post("/calendar/types/2", "admin", &format!("{form}&assign=free"))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(turns().await, 0);
    assert_eq!(
        t.sql_i64("SELECT take_turns FROM booking_types WHERE id = 1")
            .await,
        0,
        "the other type is untouched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_form_sent_twice_books_once() {
    let t = setup().await;
    let id = t.calendar(&[SAM, KIM], &[SAM, KIM]).await;
    // Whoever is free: without the form's key a double tap would book a second person.
    let form = booking_form(id, "", day(7), "10:00", "Ada Lovelace");
    let first = t.page_post("/calendar/new", "member", &form).await;
    let second = t.page_post("/calendar/new", "member", &form).await;
    assert_eq!(
        (first.0, second.0),
        (StatusCode::SEE_OTHER, StatusCode::SEE_OTHER)
    );
    assert!(
        second.1.starts_with("/calendar/bookings/1?week="),
        "{}",
        second.1
    );
    assert_eq!(t.rows().await, 1);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 1);
    // The same key for another time is not silently swallowed.
    let (status, body) = t
        .page_post(
            "/calendar/new",
            "member",
            &form.replace("10%3A00", "11%3A00"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("This form was already used."));
    assert_eq!(t.rows().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_reschedule_leaves_the_booking_as_it_was_and_a_stale_page_changes_nothing() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    for (time, name) in [("10:00", "Ada"), ("11:00", "Bo")] {
        let (status, _) = t
            .page_post(
                "/calendar/new",
                "member",
                &booking_form(id, SAM, d, time, name),
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    const ROW: &str = "SELECT person_email || ' ' || start_at || ' ' || end_at || ' ' || revision || ' ' || coalesce(cancelled_at, '') FROM bookings WHERE id = 1";
    let before = t.sql_text(ROW).await;
    let into = |rev: i64, time: &str| {
        format!(
            "revision={rev}&person={}&date={d}&time={}",
            fe(SAM),
            fe(time)
        )
    };
    let (status, body) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &into(1, "11:15"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.contains("Sam Poe is busy then.") && body.contains("value=\"11:15\""),
        "{body}"
    );
    assert_eq!(t.sql_text(ROW).await, before);
    // Moving it a little, over its own old time, is fine.
    let (status, to) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &into(1, "10:15"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let moved = t.sql_text(ROW).await;
    assert_ne!(moved, before);
    // A page from before that change moves and cancels nothing.
    for (path, form) in [
        ("reschedule", into(1, "14:00")),
        ("cancel", "revision=1".to_owned()),
    ] {
        let (status, body) = t
            .page_post(&format!("/calendar/bookings/1/{path}"), "member", &form)
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert!(body.contains("Someone changed this booking."));
    }
    assert_eq!(t.sql_text(ROW).await, moved);
    // Cancelling frees the time, twice is once, and a cancelled booking cannot be moved.
    for _ in 0..2 {
        let (status, _) = t
            .page_post("/calendar/bookings/1/cancel", "member", "revision=2")
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM activity WHERE action = 'cancelled a booking'")
            .await,
        1
    );
    let (status, _) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &into(3, "15:00"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, d, "10:00", "Cy"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_time_keeps_bookings_out_and_is_refused_over_one_naming_it() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    let next = day(9);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada Lovelace"),
    )
    .await;
    let block = |from: Date, a: &str, to: Date, b: &str| {
        format!(
            "person={}&from={}&until={}&note=Away",
            fe(SAM),
            fe(&format!("{from}T{a}")),
            fe(&format!("{to}T{b}"))
        )
    };
    let (status, body) = t
        .page_post("/calendar/block", "admin", &block(d, "09:00", d, "10:15"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.contains("Sam Poe has a booking then: Ada Lovelace, "),
        "{body}"
    );
    let (status, _) = t
        .page_post(
            "/calendar/block",
            "admin",
            &block(d, "10:30", next, "12:00"),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "back to back with the booking, over days"
    );
    let (status, body) = t
        .page_post(
            "/calendar/block",
            "admin",
            &block(next, "11:00", next, "13:00"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("Sam Poe is already blocked then."));
    let (status, body) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, day(8), "15:00", "Bo"),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("Sam Poe is busy then."));
    for (from, to) in [("11:00", "11:00"), ("12:00", "11:00")] {
        let (status, body) = t
            .page_post(
                "/calendar/block",
                "admin",
                &block(day(20), from, day(20), to),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("To must be after From."));
    }
    let (status, body) = t
        .page_post(
            "/calendar/block",
            "admin",
            &block(day(20), "09:00", day(420), "09:00"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Block up to a year at a time."));
    let stranger =
        block(day(20), "09:00", day(20), "10:00").replace(&fe(SAM), &fe("stranger@example.com"));
    for (form, message) in [
        (stranger, "Pick someone on your team."),
        (
            block(day(20), "09:00", day(20), "10:00") + &"x".repeat(200),
            "Keep the note under 200 characters.",
        ),
    ] {
        let (status, body) = t.page_post("/calendar/block", "admin", &form).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{message}");
        assert!(body.contains(message), "{message}: {body}");
    }
    assert_eq!(t.rows().await, 2);
    // The middle day of a long block reads as a whole day.
    let (_, week) = t
        .page_of(&format!("/calendar?week={}", day(8)), "member")
        .await;
    assert!(week.contains("Blocked") && week.contains("Away"), "{week}");
    let (status, _) = t
        .page_post("/calendar/bookings/2/remove", "admin", "")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, day(8), "15:00", "Bo"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

// ---- Roles and the same-site rule ---------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_sees_the_calendar_and_changes_nothing() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada"),
    )
    .await;
    let (status, week) = t.page_of(&format!("/calendar?week={d}"), "viewer").await;
    assert_eq!(status, StatusCode::OK);
    assert!(week.contains("Ada") && week.contains("href=\"/calendar\""));
    for hidden in [
        "New booking",
        "Block time",
        "Booking types",
        "/calendar/hours",
    ] {
        assert!(!week.contains(hidden), "{hidden}");
    }
    let (status, sheet) = t.page_of("/calendar/bookings/1?do=cancel", "viewer").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!sheet.contains(">Cancel booking<") && !sheet.contains("Reschedule"));
    for path in [
        "/calendar/new",
        "/calendar/block",
        "/calendar/hours",
        "/calendar/types",
        "/calendar/types/new",
        "/calendar/types/1",
    ] {
        assert_eq!(
            t.page_of(path, "viewer").await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let member = fe("viewer@example.com");
    for (path, form) in [
        ("/calendar/new", booking_form(id, SAM, d, "13:00", "Bo")),
        (
            "/calendar/block",
            format!("person={member}&from={d}T13%3A00&until={d}T14%3A00"),
        ),
        (
            "/calendar/bookings/1/reschedule",
            format!("revision=1&date={d}&time=13%3A00"),
        ),
        ("/calendar/bookings/1/cancel", "revision=1".into()),
        ("/calendar/bookings/1/remove", String::new()),
        ("/calendar/hours", format!("who={member}&takes=on")),
        (
            "/calendar/types",
            format!(
                "name=X&minutes=30&gap=0&notice=0&ahead=5&person={}",
                fe(SAM)
            ),
        ),
        (
            "/calendar/types/1",
            format!(
                "name=X&minutes=30&gap=0&notice=0&ahead=5&person={}",
                fe(SAM)
            ),
        ),
    ] {
        assert_eq!(
            t.page_post(path, "viewer", &form).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM bookings WHERE revision = 1 AND cancelled_at IS NULL")
            .await,
        1
    );
    assert_eq!(t.rows().await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM booking_types WHERE name = 'Intro'")
            .await,
        1
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM calendar_people").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_books_for_anyone_but_blocks_and_sets_hours_only_for_themselves() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    let (me, sam) = (fe("member@example.com"), fe(SAM));
    let post = |path: &'static str, form: String| {
        let t = &t;
        async move { t.page_post(path, "member", &form).await.0 }
    };
    assert_eq!(
        post("/calendar/new", booking_form(id, SAM, d, "10:00", "Ada")).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            "/calendar/bookings/1/reschedule",
            format!("revision=1&person={sam}&date={d}&time=11%3A00")
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post("/calendar/bookings/1/cancel", "revision=2".into()).await,
        StatusCode::SEE_OTHER
    );
    let block = |p: &str, h: u8| format!("person={p}&from={d}T{h}%3A00&until={d}T{h}%3A30");
    assert_eq!(
        post("/calendar/block", block(&me, 12)).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post("/calendar/block", block(&sam, 13)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/calendar/bookings/2/remove", String::new()).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        t.page_post("/calendar/block", "admin", &block(&sam, 14))
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post("/calendar/bookings/3/remove", String::new()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            "/calendar/hours",
            format!("who={me}&takes=on&day0=on&a0from=09%3A00&a0to=12%3A00")
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post("/calendar/hours", format!("who={sam}")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_of("/calendar/hours", "member").await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.page_of(&format!("/calendar/hours?who={sam}"), "member")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_of("/calendar/types", "member").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.page_of("/calendar/types/1", "member").await.0,
        StatusCode::FORBIDDEN
    );
    let types = format!("name=X&minutes=30&gap=0&notice=0&ahead=5&person={sam}");
    assert_eq!(
        post("/calendar/types", types.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/calendar/types/1", types).await,
        StatusCode::FORBIDDEN
    );
    // A member's Block time offers only themselves; the page has no admin button.
    let (_, page) = t.page_of("/calendar/block", "member").await;
    let sheet = sheet_of(&page);
    assert!(
        !sheet.contains("<option value=\"sam@example.com\">"),
        "{sheet}"
    );
    assert!(!sheet.contains("href=\"/calendar/types\""));
    assert_eq!(
        t.rows().await,
        1,
        "Sam's block, which the member could not remove"
    );
    assert_eq!(
        t.sql_i64("SELECT takes_bookings FROM calendar_people WHERE email = 'sam@example.com'")
            .await,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_manages_booking_types_and_anyones_hours_and_blocks() {
    let t = setup().await;
    t.calendar(&[], &[SAM]).await;
    let sam = fe(SAM);
    let types = format!(
        "name=Check+in&minutes=45&gap=5&notice=2&ahead=30&details=&place=&enabled=on&person={sam}&person={}",
        fe(KIM)
    );
    let (status, to) = t.page_post("/calendar/types", "admin", &types).await;
    assert_eq!(
        (status, to.as_str()),
        (StatusCode::SEE_OTHER, "/calendar/types?saved=1")
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM booking_type_people WHERE type_id = 2")
            .await,
        2
    );
    assert_eq!(
        t.sql_i64("SELECT notice_minutes FROM booking_types WHERE id = 2")
            .await,
        120
    );
    let (status, _) = t
        .page_post(
            "/calendar/types/2",
            "admin",
            &types.replace("&enabled=on", ""),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT enabled FROM booking_types WHERE id = 2")
            .await,
        0
    );
    let (_, list) = t.page_of("/calendar/types", "admin").await;
    assert!(
        list.contains("Check in")
            && list.contains(">Off<")
            && !list.contains("Isn't taking bookings"),
        "{list}"
    );
    assert!(
        t.page_of("/calendar/types/2", "admin")
            .await
            .1
            .contains("value=\"45\"")
    );
    assert_eq!(
        t.page_of("/calendar/types/99", "admin").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.page_post("/calendar/types/99", "admin", &types).await.0,
        StatusCode::NOT_FOUND
    );
    // Whoever was put on a type got the usual hours. Anyone else is shown the usual week, and
    // nothing of theirs is saved until the admin saves.
    let (_, hours) = t
        .page_of(&format!("/calendar/hours?who={}", fe(LEE)), "admin")
        .await;
    assert_eq!(hours.matches("value=\"09:00\"").count(), 5, "{hours}");
    assert_eq!(
        t.sql_text("SELECT group_concat(email, ' ' ORDER BY email) FROM calendar_people")
            .await,
        format!("{KIM} {SAM}")
    );
    let (status, _) = t
        .page_post(
            "/calendar/hours",
            "admin",
            &format!(
                "who={sam}&takes=on&day0=on&a0from=09%3A00&a0to=12%3A00&b0from=13%3A00&b0to=00%3A00"
            ),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT sum(to_min - from_min) FROM hours WHERE email = 'sam@example.com'")
            .await,
        180 + 660
    );
    for (form, message) in [
        ("day0=on&a0from=09%3A00", "Add a From and a To for Monday."),
        (
            "day1=on&a1from=12%3A00&a1to=09%3A00",
            "On Tuesday, From must be before To.",
        ),
        (
            "day0=on&a0from=09%3A00&a0to=12%3A00&b0from=11%3A00&b0to=13%3A00",
            "Two ranges on one day can&#39;t overlap.",
        ),
    ] {
        let (status, body) = t
            .page_post(
                "/calendar/hours",
                "admin",
                &format!("who={sam}&takes=on&{form}"),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{form}");
        assert!(
            body.contains(message) || body.contains(&message.replace("&#39;", "'")),
            "{message}: {body}"
        );
    }
    assert_eq!(
        t.sql_i64("SELECT sum(to_min - from_min) FROM hours WHERE email = 'sam@example.com'")
            .await,
        840,
        "a refused save keeps the old hours"
    );
    let (status, _) = t
        .page_post(
            "/calendar/hours",
            "admin",
            "who=nobody%40example.com&takes=on",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let three = vec![(0, 60, 120), (0, 180, 240), (0, 300, 360)];
    let refused = t
        .run(move |c| calendar::save_hours(c, SAM, true, &three, STAFF, 1).unwrap())
        .await;
    assert_eq!(refused.unwrap_err().message, "A day can have two ranges.");
    let (details, place) = ("d".repeat(501), "p".repeat(201));
    let good = [
        ("details", ""),
        ("place", ""),
        ("name", "A"),
        ("minutes", "30"),
        ("gap", "0"),
        ("notice", "0"),
        ("ahead", "5"),
        ("person", SAM),
    ];
    for (field, value) in [
        ("name", ""),
        ("minutes", "4"),
        ("minutes", "481"),
        ("minutes", "x"),
        ("gap", "1441"),
        ("gap", "-1"),
        ("notice", "721"),
        ("ahead", "0"),
        ("ahead", "366"),
        ("details", details.as_str()),
        ("place", place.as_str()),
        ("person", "stranger@example.com"),
    ] {
        let form: Vec<String> = good
            .iter()
            .map(|(k, v)| format!("{k}={}", fe(if *k == field { value } else { v })))
            .collect();
        let (status, _) = t
            .page_post("/calendar/types", "admin", &form.join("&"))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}={value}");
    }
    let (status, _) = t
        .page_post(
            "/calendar/types",
            "admin",
            "name=A&minutes=30&gap=0&notice=0&ahead=5",
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "nobody picked");
    assert_eq!(t.sql_i64("SELECT count(*) FROM booking_types").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_calendar_post_needs_this_site_and_no_page_view_changes_anything() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada"),
    )
    .await;
    t.page_post(
        "/calendar/block",
        "admin",
        &format!("person={}&from={d}T12%3A00&until={d}T13%3A00", fe(SAM)),
    )
    .await;
    const ALL: &str = "SELECT (SELECT coalesce(sum(revision), 0) * 1000 + count(*) FROM bookings) * 1000000
        + (SELECT count(*) FROM activity) * 1000 + (SELECT sum(updated_at % 997) FROM booking_types) + (SELECT count(*) FROM contacts)";
    let before = t.sql_i64(ALL).await;
    let tok = t.person("admin");
    let sam = fe(SAM);
    let type_form = format!("name=X&minutes=30&gap=0&notice=0&ahead=5&person={sam}");
    for (path, form) in [
        ("/calendar/new", booking_form(id, SAM, d, "14:00", "Bo")),
        (
            "/calendar/block",
            format!("person={sam}&from={d}T15%3A00&until={d}T16%3A00"),
        ),
        (
            "/calendar/bookings/1/reschedule",
            format!("revision=1&date={d}&time=17%3A00"),
        ),
        ("/calendar/bookings/1/cancel", "revision=1".into()),
        ("/calendar/bookings/2/remove", String::new()),
        ("/calendar/types", type_form.clone()),
        ("/calendar/types/1", type_form),
        ("/calendar/hours", format!("who={sam}")),
    ] {
        for (origin, site) in [
            (None, None),
            (Some("https://other.example"), Some("cross-site")),
            (Some(ISS), Some("same-site")),
        ] {
            let (status, _, _) = t.post_form(path, &tok, origin, site, &form).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path} {origin:?}");
        }
    }
    for path in [
        "/calendar",
        "/calendar/new",
        "/calendar/block",
        "/calendar/bookings/1",
        "/calendar/bookings/1?do=cancel",
        "/calendar/bookings/1?do=reschedule",
        "/calendar/bookings/2",
        "/calendar/types",
        "/calendar/types/1",
        "/calendar/hours",
        "/today",
    ] {
        assert_eq!(t.get(path, Some(&tok)).await.0, StatusCode::OK, "{path}");
    }
    for path in [
        "/calendar/bookings/1/cancel",
        "/calendar/bookings/2/remove",
        "/calendar/bookings/1/reschedule",
    ] {
        assert_eq!(
            t.get(path, Some(&tok)).await.0,
            StatusCode::METHOD_NOT_ALLOWED,
            "{path}"
        );
    }
    assert_eq!(t.get("/calendar", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        t.get("/calendar", Some(&t.agent("cal-1", "member")))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(t.sql_i64(ALL).await, before);
}

// ---- Contacts, Today, escaping ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_fills_blanks_only_and_two_matching_contacts_get_a_note() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    t.sql(
        "INSERT INTO contacts (id, first_name, email, owner_email, source, created_at, updated_at) VALUES
           (1, 'Ada', 'ada@example.com', 'kim@example.com', 'manual', 1, 1);
         INSERT INTO contacts (id, first_name, phone, source, text_consent, text_consent_phone, created_at, updated_at) VALUES
           (2, 'Bo', '+14155550101', 'manual', 'yes', '+14155550101', 1, 1);",
    )
    .await;
    let d = day(7);
    let book = |time: &str, rest: &str| format!("{}&{rest}", booking_form(id, SAM, d, time, ""));
    // The email is Ada's, the phone Bo's: it goes on Ada with a note, and neither number moves.
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &book("09:00", "email=ADA%40example.com&phone=%2B1+415+555+0101"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT contact_id FROM bookings WHERE id = 1")
            .await,
        1
    );
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts WHERE id = 1 AND phone IS NULL AND first_name = 'Ada' AND owner_email = 'kim@example.com'").await, 1);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM notes WHERE contact_id = 1 AND body = 'Booked with the phone number +14155550101, which another contact has.'")
            .await,
        1
    );
    // A phone match with a new email fills the blank email; name and consent stay.
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &book(
                "10:00",
                "name=Other+Name&email=bo%40example.com&phone=%2B14155550101",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts WHERE id = 2 AND email = 'bo@example.com' AND first_name = 'Bo' AND last_name = '' AND text_consent = 'yes' AND owner_email IS NULL").await, 1);
    // An address the contact doesn't take is kept in a note.
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &book("10:30", "email=new%40example.com&phone=%2B14155550101"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_i64("SELECT count(*) FROM notes WHERE contact_id = 2 AND body = 'Booked with the email new@example.com, which isn''t this contact''s.'").await, 1);
    // Nor does a new number replace the one a contact has.
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "member",
            &book("13:00", "email=bo%40example.com&phone=%2B14155550199"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM contacts WHERE id = 2 AND phone = '+14155550101'")
            .await,
        1
    );
    // No match makes a contact owned by whoever booked.
    t.page_post(
        "/calendar/new",
        "member",
        &book("11:00", "name=Cy+Young&email=cy%40example.com"),
    )
    .await;
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts WHERE first_name = 'Cy' AND last_name = 'Young' AND source = 'manual' AND owner_email = 'member@example.com'").await, 1);
    // An existing contact is picked by id.
    let (status, _) = t
        .page_post("/calendar/new", "member", &book("12:00", "contact_id=2"))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    for (rest, message) in [
        (
            "contact_id=2&email=x%40example.com",
            "Pick a contact or add a new one, not both.",
        ),
        ("contact_id=999", "That contact doesn&#39;t exist any more."),
        ("", "Pick a contact, or add a name, email or phone."),
        ("email=nope", "Check the email address."),
        ("phone=12345", "Check the phone number."),
    ] {
        let (status, body) = t
            .page_post("/calendar/new", "member", &book("15:00", rest))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rest}");
        assert!(
            body.contains(message) || body.contains(&message.replace("&#39;", "'")),
            "{message}: {body}"
        );
    }
    assert_eq!(t.rows().await, 6);
    assert_eq!(t.sql_i64("SELECT count(*) FROM contacts").await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contact_timeline_tells_the_booking_and_deleting_says_what_goes() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    let d = day(7);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada Lovelace"),
    )
    .await;
    t.page_post(
        "/calendar/bookings/1/reschedule",
        "member",
        &format!("revision=1&date={d}&time=14%3A00&person={}", fe(SAM)),
    )
    .await;
    t.page_post("/calendar/bookings/1/cancel", "member", "revision=2")
        .await;
    t.page_post(
        "/calendar/new",
        "member",
        &format!("{}&contact_id=1", booking_form(id, SAM, d, "16:00", "")),
    )
    .await;
    let (_, page) = t.page_of("/contacts/1", "member").await;
    for line in [
        "booked: Intro, ",
        "rescheduled a booking: Intro, ",
        "cancelled a booking: Intro, ",
        "at 2:00 PM universal time with Sam Poe",
    ] {
        assert!(page.contains(line), "{line}: {page}");
    }
    let (_, delete) = t.page_of("/contacts/1/delete", "admin").await;
    assert!(
        delete.contains("It also deletes 1 upcoming booking."),
        "{delete}"
    );
    let (status, _) = t
        .page_post("/contacts/1/delete", "admin", "name=Ada+Lovelace")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_i64("SELECT count(*) FROM bookings").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_turned_off_leaves_their_bookings_on_today_to_move_or_cancel() {
    let t = setup().await;
    let id = t.calendar(&[SAM, KIM], &[SAM, KIM]).await;
    let d = day(7);
    for time in ["10:00", "11:00"] {
        t.page_post(
            "/calendar/new",
            "member",
            &booking_form(id, SAM, d, time, "Ada"),
        )
        .await;
    }
    assert!(
        t.page_of("/today", "member")
            .await
            .1
            .contains("Nothing needs you")
    );
    let (status, _) = t
        .page_post("/calendar/hours", "admin", &format!("who={}", fe(SAM)))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // Nothing moved or cancelled by itself, and nothing new goes to Sam.
    assert_eq!(t.rows().await, 2);
    let (_, today) = t.page_of("/today", "member").await;
    assert!(
        today.contains("A booking needs a new person")
            && today.contains("Move to…")
            && today.contains("was with Sam Poe"),
        "{today}"
    );
    assert!(!today.contains("Nothing needs you"));
    assert!(!t.page_of("/today", "viewer").await.1.contains("Move to…"));
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, "", d, "12:00", "Bo"),
    )
    .await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM bookings WHERE person_email = 'kim@example.com'")
            .await,
        1
    );
    let (_, page) = t
        .page_of("/calendar/bookings/1?do=reschedule", "member")
        .await;
    let sheet = sheet_of(&page);
    assert!(
        sheet.contains("This booking needs a new person")
            && !sheet.contains("<option value=\"sam@example.com\""),
        "{sheet}"
    );
    // Move to: same time, whoever is free. Then cancel the other.
    let (status, to) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &format!("revision=1&person=&date={d}&time=10%3A00"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM bookings WHERE id = 1 AND person_email = 'kim@example.com'"
        )
        .await,
        1
    );
    t.page_post("/calendar/bookings/2/cancel", "member", "revision=1")
        .await;
    assert!(
        t.page_of("/today", "member")
            .await
            .1
            .contains("Nothing needs you")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_whose_type_is_off_can_still_be_moved_and_reassigned() {
    let t = setup().await;
    let id = t.calendar(&[SAM, KIM], &[SAM, KIM]).await;
    let d = day(7);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada"),
    )
    .await;
    t.sql("UPDATE booking_types SET enabled = 0").await;
    // Today's "Move to…": Sam stops taking bookings, and the same time goes to whoever is free.
    t.page_post("/calendar/hours", "admin", &format!("who={}", fe(SAM)))
        .await;
    let (status, to) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &format!("revision=1&person=&date={d}&time=10%3A00"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    // And a new time with a named person.
    let (status, to) = t
        .page_post(
            "/calendar/bookings/1/reschedule",
            "member",
            &format!("revision=2&person={}&date={d}&time=14%3A00", fe(KIM)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(
        t.sql_i64(
            "SELECT count(*) FROM bookings WHERE id = 1 AND revision = 3 AND person_email = 'kim@example.com'"
        )
        .await,
        1
    );
    // A new one is still refused.
    let (status, page) = t
        .page_post(
            "/calendar/new",
            "member",
            &booking_form(id, KIM, d, "16:00", "Bo"),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains("This booking type is off."), "{page}");
    assert_eq!(t.rows().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_zone_nobody_chose_is_said_in_words_and_stays_as_stored() {
    let t = setup().await;
    let id = t.calendar(&[SAM], &[SAM]).await;
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, day(7), "10:00", "Ada"),
    )
    .await;
    // Sam stops taking bookings, so Today shows the time too.
    t.page_post("/calendar/hours", "admin", &format!("who={}", fe(SAM)))
        .await;
    for (path, words) in [
        ("/today", "universal time"),
        (
            "/calendar",
            "<a href=\"/settings\">Choose your time zone</a>",
        ),
        ("/calendar/bookings/1", "universal time"),
        (
            "/calendar/hours",
            "<a href=\"/settings\">Choose your time zone</a>",
        ),
        ("/contacts/1", "universal time"),
        ("/settings", ">Choose your time zone</option>"),
    ] {
        let (status, page) = t.page_of(path, "admin").await;
        assert_eq!(status, StatusCode::OK, "{path}");
        // The picker's stored value for universal time is not words anyone reads.
        let page = page.replace("value=\"UTC\"", "");
        assert!(!page.contains("UTC"), "{path}: {page}");
        assert!(page.contains(words), "{path}: {page}");
    }
    // Saving Settings with the box left empty keeps what is stored.
    let (status, _) = t
        .page_post("/settings", "admin", "business_name=Lane&time_zone=")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM settings WHERE key = 'time_zone' AND value = 'Etc/UTC'")
            .await,
        1
    );
    // A chosen zone is shown by name, and its box can't be emptied.
    t.page_post("/settings", "admin", "time_zone=America%2FNew_York")
        .await;
    assert!(
        t.page_of("/calendar", "admin")
            .await
            .1
            .contains("Times in America/New_York")
    );
    let (status, _) = t.page_post("/settings", "admin", "time_zone=").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everything_a_person_typed_is_shown_as_text() {
    let t = setup().await;
    t.calendar(&[SAM], &[SAM]).await;
    let bad = "<script>alert(1)</script>\"'";
    t.sql("UPDATE staff SET name = '<img src=x onerror=1>' WHERE email = 'sam@example.com'")
        .await;
    let sam = fe(SAM);
    let (status, _) = t.page_post("/calendar/types", "admin", &format!("name={0}&minutes=30&gap=0&notice=0&ahead=60&details={0}&place={0}&enabled=on&person={sam}", fe(bad))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let d = day(7);
    let (status, _) = t
        .page_post(
            "/calendar/new",
            "admin",
            &booking_form(2, SAM, d, "10:00", bad),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    t.page_post(
        "/calendar/block",
        "admin",
        &format!(
            "person={sam}&from={d}T12%3A00&until={d}T13%3A00&note={}",
            fe(bad)
        ),
    )
    .await;
    // A refused form shows what was typed, inert.
    let (_, refused) = t
        .page_post(
            "/calendar/new",
            "admin",
            &booking_form(2, SAM, d, "10:00", bad),
        )
        .await;
    let week = format!("/calendar?week={d}");
    let mut pages = vec![refused];
    for path in [
        week.as_str(),
        "/calendar/bookings/1",
        "/calendar/bookings/2",
        "/calendar/bookings/1?do=reschedule",
        "/calendar/types",
        "/calendar/types/2",
        "/calendar/new",
        "/calendar/block",
        "/calendar/hours",
        "/contacts/1",
        "/contacts/1/delete",
    ] {
        let (status, body) = t.page_of(path, "admin").await;
        assert_eq!(status, StatusCode::OK, "{path}");
        pages.push(body);
    }
    t.sql("UPDATE calendar_people SET takes_bookings = 0").await;
    pages.push(t.page_of("/today", "admin").await.1);
    for body in &pages {
        assert!(
            !body.contains("<script>alert") && !body.contains("<img src=x"),
            "{body}"
        );
    }
    assert!(pages[1].contains("&lt;script&gt;alert"));
}

// ---- Screens ------------------------------------------------------------------------------

/// The fields a browser without script would send for the first POST form with this action.
fn form_fields(page: &str, action: &str) -> Vec<(String, String)> {
    let open = format!("method=\"post\" action=\"{action}\"");
    let start = page
        .find(&open)
        .unwrap_or_else(|| panic!("no form {action}: {page}"));
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    let attr = |tag: &str, name: &str| {
        tag.split_once(&format!(" {name}=\""))
            .map(|(_, rest)| rest.split('"').next().unwrap().to_owned())
    };
    let mut out = Vec::new();
    for tag in form.split('<') {
        let tag = tag.split('>').next().unwrap();
        if tag.starts_with("input") {
            let unticked = tag.contains("type=\"checkbox\"") && !tag.contains(" checked");
            if let Some(name) = attr(tag, "name").filter(|_| !unticked) {
                out.push((name, attr(tag, "value").unwrap_or_else(|| "on".into())));
            }
        }
    }
    for select in form.split("<select").skip(1) {
        let select = select.split("</select>").next().unwrap();
        let name = attr(select.split('>').next().unwrap(), "name").unwrap();
        let options: Vec<&str> = select.split("<option").skip(1).collect();
        let chosen = options
            .iter()
            .find(|o| o.split('>').next().unwrap().contains(" selected"));
        let value = attr(
            chosen.unwrap_or(&options[0]).split('>').next().unwrap(),
            "value",
        )
        .unwrap();
        out.push((name, value));
    }
    out
}

fn filled(mut fields: Vec<(String, String)>, typed: &[(&str, &str)]) -> String {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_whole_calendar_works_with_the_forms_alone_and_no_script() {
    let t = setup().await;
    t.run(|c| team(c, &[])).await;
    let d = day(7).to_string();
    let send = |from: &'static str, action: &'static str, typed: Vec<(&'static str, String)>| {
        let t = &t;
        async move {
            let (status, page) = t.page_of(from, "admin").await;
            assert_eq!(status, StatusCode::OK, "{from}");
            assert!(
                !page.contains(" onclick=") && !page.contains("<script>"),
                "{from}"
            );
            let typed: Vec<(&str, &str)> = typed.iter().map(|(a, b)| (*a, b.as_str())).collect();
            let (status, to) = t
                .page_post(action, "admin", &filled(form_fields(&page, action), &typed))
                .await;
            assert_eq!(status, StatusCode::SEE_OTHER, "{action}: {to}");
        }
    };
    send(
        "/calendar/hours?who=sam%40example.com",
        "/calendar/hours",
        vec![("takes", "on".into())],
    )
    .await;
    send(
        "/calendar/types/new",
        "/calendar/types",
        vec![("name", "Intro".into()), ("person", SAM.into())],
    )
    .await;
    send(
        "/calendar/new",
        "/calendar/new",
        vec![
            ("name", "Ada".into()),
            ("date", d.clone()),
            ("time", "10:00".into()),
        ],
    )
    .await;
    send(
        "/calendar/bookings/1?do=reschedule",
        "/calendar/bookings/1/reschedule",
        vec![("time", "11:00".into())],
    )
    .await;
    send(
        "/calendar/block",
        "/calendar/block",
        vec![
            ("person", SAM.into()),
            ("from", format!("{d}T13:00")),
            ("until", format!("{d}T14:00")),
        ],
    )
    .await;
    send(
        "/calendar/bookings/2",
        "/calendar/bookings/2/remove",
        vec![],
    )
    .await;
    send(
        "/calendar/bookings/1?do=cancel",
        "/calendar/bookings/1/cancel",
        vec![],
    )
    .await;
    assert_eq!(t.rows().await, 0);
    assert_eq!(t.sql_i64("SELECT count(*) FROM bookings").await, 2);
    let (_, week) = t.page_of(&format!("/calendar?week={d}"), "admin").await;
    assert!(week.contains("Nothing booked this week"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_week_shows_seven_days_filtered_by_person_and_stacks_on_a_phone() {
    let t = setup().await;
    let id = t.calendar(&[SAM, KIM], &[SAM, KIM]).await;
    let d = day(7);
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, SAM, d, "10:00", "Ada"),
    )
    .await;
    t.page_post(
        "/calendar/new",
        "member",
        &booking_form(id, KIM, d, "10:00", "Bo"),
    )
    .await;
    let (_, week) = t.page_of(&format!("/calendar?week={d}"), "member").await;
    assert_eq!(week.matches("<section class=\"day").count(), 7);
    assert_eq!(week.matches("class=\"day day-empty\"").count(), 6);
    assert!(
        week.contains("10:00\u{2013}10:30 AM")
            && week.contains("Times are in universal time until an admin chooses the time zone.")
    );
    let (_, kim) = t
        .page_of(
            &format!("/calendar?week={d}&who=kim%40example.com"),
            "member",
        )
        .await;
    assert!(kim.contains("Bo") && !kim.contains(">Ada<"), "{kim}");
    let (_, mine) = t
        .page_of(&format!("/calendar?week={d}&who=me"), "member")
        .await;
    assert!(mine.contains("Nothing booked this week"));
    for odd in [
        "week=nonsense",
        "week=9999-12-31",
        "week=0000-01-01",
        "who=%3Cb%3E",
    ] {
        assert_eq!(
            t.page_of(&format!("/calendar?{odd}"), "member").await.0,
            StatusCode::OK,
            "{odd}"
        );
    }
    let css = include_str!("../../assets/hw.css");
    let calendar = css.split("/* Calendar */").nth(1).unwrap();
    let stacked = calendar.split("@media (max-width: 1099px)").nth(1).unwrap();
    assert!(
        stacked.contains(".week { grid-template-columns: minmax(0, 1fr)")
            && stacked.contains(".day-empty { display: none; }")
    );
    let phone = calendar.split("@media (max-width: 639px)").nth(1).unwrap();
    for needed in [
        ".cal-actions .btn, .deal-sheet .btn { min-height: 44px",
        ".event { min-height: 44px",
        ".hours-row { grid-template-columns: minmax(0, 1fr)",
    ] {
        assert!(phone.contains(needed), "{needed}");
    }
}

// ---- Speed and pictures -------------------------------------------------------------------

/// `n` bookings among ten people, spread evenly over `weeks` weeks from `first`'s Monday.
async fn crowd(t: &T, n: i64, weeks: i64) -> Date {
    let monday = calendar::monday(day(7)).unwrap();
    let from = at(monday, 0, 0, &utc());
    t.run(move |c| {
        let tx = c.unchecked_transaction().unwrap();
        let people: Vec<String> = (0..10).map(|i| format!("person{i}@example.com")).collect();
        for (i, p) in people.iter().enumerate() {
            tx.execute("INSERT INTO staff (email, name, last_seen_at) VALUES (?1, ?2, 1)", params![p, format!("Person {i}")]).unwrap();
            tx.execute("INSERT INTO calendar_people (email, takes_bookings) VALUES (?1, 1)", [p]).unwrap();
        }
        tx.execute_batch(
            "INSERT INTO booking_types (key, name, minutes, created_at, updated_at) VALUES ('bench00000000000000000', 'Intro', 15, 1, 1)",
        )
        .unwrap();
        let per_person_day = (n / 10) / (weeks * 7) + 1;
        for i in 0..n {
            tx.execute(
                "INSERT INTO contacts (id, first_name, last_name, source, created_at, updated_at) VALUES (?1, 'First', ?2, 'manual', 1, 1)",
                params![i + 1, format!("Last{i}")],
            )
            .unwrap();
            let slot = i / 10;
            let start = from + (slot / per_person_day) * DAY_MS + (slot % per_person_day) * 20 * MIN;
            tx.execute(
                "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, created_at, updated_at)
                 VALUES ('booking', 1, ?1, ?2, ?3, ?4, 'staff', 1, 1)",
                params![people[(i % 10) as usize], i + 1, start, start + 15 * MIN],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    })
    .await;
    monday
}

/// The week view with 2,000 bookings and 10 people: over eight weeks, and all in one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn bench_calendar_week() {
    for weeks in [8, 1] {
        let t = setup().await;
        let monday = crowd(&t, 2_000, weeks).await;
        let tok = t.person("admin");
        let path = format!("/calendar?week={monday}");
        let (_, _, plain) = t.get(&path, Some(&tok)).await;
        let (p50, p99, gzip) = measure_page(&t, &path, &tok).await;
        println!(
            "BENCH week view, 2000 bookings, 10 people, over {weeks} weeks ({} cards): p50 {p50} us, p99 {p99} us, gzip {gzip} bytes, html {} bytes",
            plain.matches("class=\"event\"").count(),
            plain.len()
        );
        let (p50, p99, gzip) =
            measure_page(&t, &format!("{path}&who=person3%40example.com"), &tok).await;
        println!(
            "BENCH week view, one person of them: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes"
        );
        let (p50, p99, gzip) = measure_page(&t, "/today", &tok).await;
        println!("BENCH Today beside them: p50 {p50} us, p99 {p99} us, gzip {gzip} bytes");
        let free = day(30);
        let started = std::time::Instant::now();
        for i in 0..200 {
            t.run(move |c| {
                booked(
                    c,
                    &ask(1, None, at(free, 0, 0, &utc()) + i * 30 * MIN),
                    STAFF,
                    highwest::now_ms(),
                )
            })
            .await
            .ok();
        }
        println!(
            "BENCH one booking beside them: mean {} us",
            started.elapsed().as_micros() / 200
        );
    }
}

/// Serves the calendar screens for screenshots on 0.0.0.0:48491.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_k1() {
    let t = setup().await;
    let monday = calendar::monday(day(7)).unwrap();
    t.run(move |c| {
        let now = highwest::now_ms();
        for (email, name) in [
            ("admin@example.com", "Ada Lane"),
            (SAM, "Sam Poe"),
            (KIM, "Kim Roe"),
        ] {
            c.execute(
                "INSERT OR REPLACE INTO staff (email, name, last_seen_at) VALUES (?1, ?2, 1)",
                [email, name],
            )
            .unwrap();
        }
        let hours = (0..5)
            .flat_map(|d| [(d, 540, 720), (d, 780, 1020)])
            .collect();
        for p in [SAM, KIM] {
            calendar::save_hours(c, p, true, &hours, STAFF, now)
                .unwrap()
                .unwrap();
        }
        c.execute_batch(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('time_zone', 'America/New_York')",
        )
        .unwrap();
        let tz = TimeZone::get("America/New_York").unwrap();
        let first = add_kind(
            c,
            &TypeFields {
                name: "First conversation".into(),
                details: "A short talk about what you need.".into(),
                place: "12 Main Street".into(),
                ..kind(&[SAM, KIM])
            },
        );
        let long = add_kind(
            c,
            &TypeFields {
                name: "Full session".into(),
                minutes: 90,
                gap_minutes: 15,
                ..kind(&[KIM])
            },
        );
        let off = TypeFields {
            name: "Follow up call".into(),
            minutes: 15,
            enabled: false,
            ..kind(&[SAM])
        };
        add_kind(c, &off);
        let people = [
            ("Priya Raman", "priya@example.com"),
            ("Jonas Berg", "jonas@example.com"),
            ("Mei Tanaka", "mei@example.com"),
            ("Omar Haddad", "omar@example.com"),
            (
                "Lucia Moretti-Fernandez",
                "lucia.moretti.fernandez@example.com",
            ),
        ];
        for (i, (d, h, m, id)) in [
            (0, 9, 0, first),
            (0, 11, 0, long),
            (1, 10, 30, first),
            (1, 14, 0, long),
            (2, 9, 30, first),
            (3, 13, 0, first),
            (3, 15, 30, long),
            (4, 16, 0, first),
            (0, 9, 0, first),
        ]
        .into_iter()
        .enumerate()
        {
            let date = monday.saturating_add(jiff::ToSpan::days(d));
            let (name, email) = people[i % people.len()];
            let r = Ask {
                customer: Customer::New {
                    name: name.into(),
                    email: Some(email.into()),
                    phone: None,
                },
                ..ask(id, None, at(date, h, m, &tz))
            };
            booked(c, &r, STAFF, now).unwrap();
        }
        let d = |n: i64| monday.saturating_add(jiff::ToSpan::days(n));
        calendar::block(
            c,
            SAM,
            at(d(2), 12, 0, &tz),
            at(d(2), 17, 0, &tz),
            "Away for the afternoon",
            STAFF,
            now,
        )
        .unwrap()
        .unwrap();
        calendar::block(
            c,
            KIM,
            at(d(5), 0, 0, &tz),
            at(d(7), 0, 0, &tz),
            "",
            STAFF,
            now,
        )
        .unwrap()
        .unwrap();
    })
    .await;
    // One booking whose person doesn't take bookings, for Today.
    t.sql("INSERT INTO staff (email, name, last_seen_at) VALUES ('lee@example.com', 'Lee Moe', 1);
           INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, created_at, updated_at)
           SELECT 'booking', 1, 'lee@example.com', 2, max(end_at) + 86400000, max(end_at) + 88200000, 'staff', 1, 1 FROM bookings WHERE kind = 'booking'").await;
    println!("screens: week {monday}");
    let app = t.app.clone();
    let signer = t.key.clone();
    let proxy = Router::new().fallback(move |mut req: Request<Body>| {
        let (app, signer) = (app.clone(), signer.clone());
        async move {
            let tok = sign(&signer, head("bw-person+jwt"), person_claims("admin"));
            req.headers_mut()
                .insert("x-tent-identity", tok.parse().unwrap());
            let uri = req.uri().to_string();
            for theme in ["light", "dark"] {
                let q = format!("hw_theme={theme}");
                if uri.contains(&q) {
                    let clean = uri
                        .replace(&format!("?{q}"), "")
                        .replace(&format!("&{q}"), "");
                    *req.uri_mut() = clean.parse().unwrap();
                    req.headers_mut()
                        .insert(header::COOKIE, format!("hw_theme={theme}").parse().unwrap());
                }
            }
            app.oneshot(req).await.unwrap()
        }
    });
    let l = tokio::net::TcpListener::bind("0.0.0.0:48491")
        .await
        .unwrap();
    let secs = std::env::var("SCREENS_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    tokio::select! {
        _ = async { axum::serve(l, proxy).await.unwrap() } => {}
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
    }
}
