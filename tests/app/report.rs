//! The weekly numbers page: Monday weeks on the business clock, and the five counts.

use super::*;

fn at(utc: &str) -> i64 {
    utc.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn gap(minutes: i64) -> i64 {
    minutes * MIN_MS
}

impl T {
    async fn zone_is(&self, zone: &str) {
        self.sql(&format!(
            "INSERT INTO settings (key, value) VALUES ('time_zone', '{zone}')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value"
        ))
        .await;
    }

    async fn contact_made(&self, n: i64, when: i64) {
        self.sql(&format!(
            "INSERT INTO contacts (id, first_name, source, created_at, updated_at) VALUES ({n}, 'C{n}', 'manual', {when}, {when})"
        ))
        .await;
    }

    async fn numbers_at(&self, now: i64) -> highwest::report::Report {
        self.db
            .call(move |c| highwest::report::numbers(c, now))
            .await
            .unwrap()
    }

    /// An email in from `contact` at `when`, and a message out sent `later` after it.
    async fn asked_and_answered(&self, contact: i64, when: i64, answer: (&str, &str, i64)) {
        let (author, approved, later) = answer;
        let approved = if approved.is_empty() {
            "NULL".to_owned()
        } else {
            format!("'{approved}'")
        };
        self.sql(&format!(
            "INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, created_at)
               VALUES ({contact}, 'email', 'in', 'c{contact}@example.com', 'Hi', 'received', {when});
             INSERT INTO messages (contact_id, channel, direction, to_addr, body, state, author, approved_by, created_at, sent_at)
               VALUES ({contact}, 'email', 'out', 'c{contact}@example.com', 'Hello', 'sent', '{author}', {approved}, {when}, {when} + {later})"
        ))
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn weeks_start_on_monday_in_the_business_time_zone() {
    let t = setup().await;
    t.zone_is("America/New_York").await;
    // Mon 14 Dec 2026 00:00 in New York is 05:00 in universal time.
    let monday = at("2026-12-14T05:00:00Z");
    t.contact_made(1, monday - 1000).await; // Sunday 23:59:59 in New York, already Monday in UTC
    t.contact_made(2, monday).await;
    t.contact_made(3, monday + 7 * DAY_MS - 1000).await; // Sunday 23:59:59 in New York
    t.contact_made(4, monday + 7 * DAY_MS).await; // next Monday
    t.contact_made(5, monday - 7 * DAY_MS).await; // first instant of last week
    let r = t.numbers_at(at("2026-12-16T17:00:00Z")).await;
    assert_eq!((r.this.leads, r.last.leads), (2, 2));
    assert_eq!(r.this.from, monday);
    // The same moments on a universal clock fall into different weeks.
    t.zone_is("UTC").await;
    let r = t.numbers_at(at("2026-12-16T17:00:00Z")).await;
    assert_eq!((r.this.leads, r.last.leads), (2, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_five_numbers_count_what_the_owner_means() {
    let t = setup().await;
    t.zone_is("UTC").await;
    // This real week's Monday, for the page below reads the clock. Day 4 of 1970 was a Monday.
    let monday = ((highwest::now_ms() / DAY_MS - 4) / 7 * 7 + 4) * DAY_MS;
    let now = monday + 2 * DAY_MS;
    let last = monday - 3 * DAY_MS;
    for n in 1..=4 {
        t.contact_made(n, if n == 4 { last } else { monday + n * 1000 })
            .await;
    }
    // Deals: two moved to Won and one to Lost this week, one added straight into Won, one moved
    // on to a stage still open; one Won last week.
    let won = "(SELECT id FROM stages WHERE kind = 'won')";
    let lost = "(SELECT id FROM stages WHERE kind = 'lost')";
    let open = "(SELECT id FROM stages WHERE kind = 'open' LIMIT 1)";
    let moves = [
        ("deal_moved", "toStage", won, monday + 1000),
        ("deal_moved", "toStage", won, monday + 2000),
        ("deal_moved", "toStage", lost, monday + 3000),
        ("deal_created", "stage", won, monday + 4000),
        ("deal_moved", "toStage", open, monday + 5000),
        ("deal_moved", "toStage", won, last),
    ];
    for (kind, key, stage, when) in moves {
        t.sql(&format!(
            "INSERT INTO events (type, contact_id, data, actor, cause, created_at)
             VALUES ('{kind}', 1, json_object('{key}', {stage}), '{ADMIN}', 'person', {when})"
        ))
        .await;
    }
    // Bookings: one kept and one cancelled this week, one kept last week, and blocked time.
    t.sql(&format!(
        "INSERT INTO booking_types (id, key, name, minutes, created_at, updated_at) VALUES (1, 'abcdefghijklmnopqrstuv', 'Visit', 30, 1, 1);
         INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, source, created_at, updated_at, cancelled_at)
           VALUES ('booking', 1, 'sam@example.com', 1, {s1}, {s1} + 1800000, 'staff', {m}, {m}, NULL),
                  ('booking', 1, 'sam@example.com', 2, {s2}, {s2} + 1800000, 'staff', {m}, {m}, {m}),
                  ('booking', 1, 'sam@example.com', 3, {s3}, {s3} + 1800000, 'staff', {l}, {l}, NULL);
         INSERT INTO bookings (kind, person_email, start_at, end_at, source, created_at, updated_at)
           VALUES ('block', 'sam@example.com', {s4}, {s4} + 3600000, 'staff', {m}, {m})",
        m = monday + 1000,
        l = last,
        s1 = now + DAY_MS,
        s2 = now + 2 * DAY_MS,
        s3 = now + 3 * DAY_MS,
        s4 = now + 4 * DAY_MS
    ))
    .await;
    // First replies. Contacts 11 and 12 get a person's answer after 10 and 80 minutes (the 80 a
    // workflow's message a person approved), 13 after 120. A workflow's own message that came
    // first, and a message nobody approved, are not answers; 14 only ever got those, and 15
    // wrote an out-of-office rather than writing.
    for n in 11..=15 {
        t.contact_made(n, 1).await;
    }
    let w = monday + 1000;
    t.asked_and_answered(11, w, ("workflow:1", "", gap(1)))
        .await;
    t.asked_and_answered(11, w, ("person:sam@example.com", "", gap(10)))
        .await;
    t.asked_and_answered(12, w, ("workflow:1", ADMIN, gap(80)))
        .await;
    t.asked_and_answered(13, w, ("person:sam@example.com", "", gap(120)))
        .await;
    t.asked_and_answered(14, w, ("cx", "", gap(2))).await;
    t.asked_and_answered(14, w, ("agent:k:", "", gap(3))).await;
    t.asked_and_answered(15, w, ("person:sam@example.com", "", gap(5)))
        .await;
    t.sql("UPDATE messages SET auto_reply = 1 WHERE contact_id = 15 AND direction = 'in'")
        .await;
    // A person answered one that came in last week after five minutes.
    t.contact_made(16, 1).await;
    t.asked_and_answered(16, last, ("person:sam@example.com", "", gap(5)))
        .await;

    let r = t.numbers_at(now).await;
    assert_eq!((r.this.won, r.last.won), (3, 1));
    assert_eq!((r.this.lost, r.last.lost), (1, 0));
    assert_eq!((r.this.bookings, r.last.bookings), (1, 1));
    // Contacts 1 to 3, plus the ones made for replies at the start of time, are not this week's.
    assert_eq!((r.this.leads, r.last.leads), (3, 1));
    assert_eq!(r.this.median_reply_ms, Some(gap(80)));
    assert_eq!(r.last.median_reply_ms, Some(gap(5)));

    let page = t.page_of_admin("/report").await;
    for words in [
        "Weekly numbers",
        "Opportunities won",
        "Opportunities lost",
        "Median first reply time",
        "Bookings",
        "New contacts",
        "everyone added that week",
        "to today",
        "1 h 20 min",
        "5 min",
    ] {
        assert!(page.contains(words), "{words}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_week_shows_zero_and_a_dash_and_anyone_signed_in_can_look() {
    let t = setup().await;
    let r = t.numbers_at(at("2026-12-16T17:00:00Z")).await;
    assert_eq!(
        (r.this.won, r.this.lost, r.this.bookings, r.this.leads),
        (0, 0, 0, 0)
    );
    assert_eq!(
        (r.this.median_reply_ms, r.last.median_reply_ms),
        (None, None)
    );
    for role in ["admin", "member", "viewer"] {
        let (status, _, page) = t.get("/report", Some(&t.person(role))).await;
        assert_eq!(status, StatusCode::OK, "{role}: {page}");
        assert_eq!(
            page.matches("<td class=\"num\">0</td>").count(),
            8,
            "{page}"
        );
        assert_eq!(
            page.matches("<td class=\"num\">\u{2014}</td>").count(),
            2,
            "{page}"
        );
    }
    let (status, _, today) = t.get("/today", Some(&t.person("viewer"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(today.contains("href=\"/report\""), "{today}");
}
