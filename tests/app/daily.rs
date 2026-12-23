//! A daily start on the business clock, and the "no reply" test it is for.

use super::*;

const NY: &str = "America/New_York";
// 2030: Fri 8 March 09:00 EST, then Sat, Sun (clocks go forward at 02:00), Mon 11th and Tue 12th, 09:00 local.
const FRI_9: i64 = 1_899_208_800_000;
const SAT_9: i64 = 1_899_295_200_000;
const SUN_GAP: i64 = 1_899_358_200_000;
const MON_9: i64 = 1_899_464_400_000;
const TUE_9: i64 = 1_899_550_800_000;

fn daily(at: &str, days: Option<Value>, who: Value) -> Value {
    let mut t = json!({ "type": "daily", "at": at, "when": { "all": [who] } });
    if let Some(days) = days {
        t["days"] = days;
    }
    json!({ "v": 1, "triggers": [t], "start": "a",
            "nodes": { "a": { "type": "add_tag", "tag": "chased", "next": null } } })
}

fn lead() -> Value {
    json!({ "field": "tag", "op": "has", "value": "lead" })
}

/// A workflow that went live at `live`, in New York.
async fn live_at(t: &T, def: Value, live: i64) -> i64 {
    t.sql(&format!(
        "INSERT INTO settings (key, value) VALUES ('time_zone', '{NY}') ON CONFLICT(key) DO UPDATE SET value = excluded.value"
    ))
    .await;
    t.db.call(move |c| {
        let (id, problems) = engine::create(c, "Daily", &def, ADMIN, live)?;
        assert!(problems.is_empty(), "{problems:?}");
        assert!(matches!(
            engine::publish(c, id, ADMIN, live)?,
            engine::Published::Yes(_)
        ));
        assert!(matches!(
            engine::switch(c, id, true, ADMIN, live)?,
            engine::Switched::Yes
        ));
        Ok(id)
    })
    .await
    .unwrap()
}

async fn lead_contact(t: &T, email: &str, at: i64) -> i64 {
    let id = t.contact_at(email, ADMIN, at).await;
    t.tag_at(id, "lead", ADMIN, at).await;
    id
}

async fn runs(t: &T, flow: i64) -> i64 {
    t.sql_i64(&format!(
        "SELECT count(*) FROM runs WHERE workflow_id = {flow}"
    ))
    .await
}

async fn wrote(t: &T, contact: i64, at: i64, checked: i64, auto: &str) {
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, from_addr, body, state, sender_checked, auto_reply, created_at)
         VALUES ({contact}, 'email', 'in', 'a@example.com', 'hi', 'received', {checked}, {auto}, {at})"
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_starts_once_a_day_at_the_local_time_for_the_contacts_it_picks() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    let yes = lead_contact(&t, "yes@example.com", FRI_9 - DAY_MS).await;
    let no = t.contact_at("no@example.com", ADMIN, FRI_9 - DAY_MS).await;
    t.drain(FRI_9 - MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 0, "one minute early");
    t.drain(FRI_9).await;
    assert_eq!(runs(&t, flow).await, 1);
    assert_eq!(t.tags(yes).await, ["chased", "lead"]);
    assert_eq!(t.tags(no).await, Vec::<String>::new());
    // Later passes and a restart (only the database remembers) start nothing more that day.
    t.drain(FRI_9 + 5 * MIN_MS).await;
    t.drain(FRI_9 + 10 * 60 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 1);
    // The next local day starts it again.
    t.drain(SAT_9 + MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 2);
    assert_eq!(t.sql_i64("SELECT count(*) FROM daily_fires").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_missed_while_off_is_made_up_the_same_day_and_a_late_publish_waits_a_day() {
    let t = setup().await;
    let early = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    lead_contact(&t, "a@example.com", FRI_9 - DAY_MS).await;
    t.drain(FRI_9 + 6 * 60 * MIN_MS).await;
    assert_eq!(runs(&t, early).await, 1);
    // Live at 10:00, after today's 09:00: nothing until tomorrow.
    let late = live_at(&t, daily("09:00", None, lead()), SAT_9 + 60 * MIN_MS).await;
    t.drain(SAT_9 + 120 * MIN_MS).await;
    assert_eq!(runs(&t, late).await, 0);
    t.drain(SAT_9 + DAY_MS + MIN_MS).await;
    assert_eq!(runs(&t, late).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_chosen_weekdays_start_it() {
    let t = setup().await;
    let flow = live_at(
        &t,
        daily("09:00", Some(json!(["mon"])), lead()),
        FRI_9 - DAY_MS,
    )
    .await;
    lead_contact(&t, "a@example.com", FRI_9 - DAY_MS).await;
    for at in [FRI_9, SAT_9, SUN_GAP + 6 * 60 * MIN_MS] {
        t.drain(at + MIN_MS).await;
    }
    assert_eq!(runs(&t, flow).await, 0);
    t.drain(MON_9).await;
    assert_eq!(runs(&t, flow).await, 1);
    t.drain(TUE_9).await;
    assert_eq!(runs(&t, flow).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clock_changing_neither_skips_nor_doubles_a_day() {
    let t = setup().await;
    // 09:00 stays 09:00 on the wall: 14:00 universal before the change, 13:00 after.
    let nine = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    // 02:30 does not exist on the 10th: it starts at 03:30, once.
    let gap = live_at(&t, daily("02:30", None, lead()), FRI_9 - DAY_MS).await;
    lead_contact(&t, "a@example.com", FRI_9 - DAY_MS).await;
    t.drain(SUN_GAP - MIN_MS).await;
    assert_eq!(runs(&t, gap).await, 0);
    t.drain(SUN_GAP).await;
    t.drain(SUN_GAP + 30 * MIN_MS).await;
    assert_eq!(runs(&t, gap).await, 1);
    // Sunday's 09:00 is at 13:00 universal; Monday's is at 13:00 too.
    let sun_9 = SUN_GAP + 330 * MIN_MS;
    t.drain(sun_9 - MIN_MS).await;
    let before = runs(&t, nine).await;
    t.drain(sun_9).await;
    assert_eq!(runs(&t, nine).await, before + 1);
    t.drain(MON_9 - MIN_MS).await;
    assert_eq!(runs(&t, nine).await, before + 1);
    t.drain(MON_9).await;
    assert_eq!(runs(&t, nine).await, before + 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_trigger_without_a_time_or_contacts_cannot_go_live() {
    let t = setup().await;
    let bad = |at: &str, when: Value| {
        json!({ "v": 1, "triggers": [{ "type": "daily", "at": at, "when": when }], "start": "a",
                "nodes": { "a": { "type": "stop" } } })
    };
    let mut got = Vec::new();
    for def in [
        bad("9am", json!({ "all": [lead()] })),
        bad("09:00", json!({ "all": [] })),
        bad(
            "09:00",
            json!({ "all": [{ "field": "deal_stage", "op": "is", "value": 1 }] }),
        ),
        bad(
            "09:00",
            json!({ "all": [{ "field": "reply", "op": "none", "value": 0 }] }),
        ),
        bad(
            "09:00",
            json!({ "all": [{ "field": "reply", "op": "none", "value": 3 }] }),
        ),
    ] {
        got.push(t.db.call(move |c| engine::validate(c, &def)).await.unwrap());
    }
    let words: Vec<_> = got.iter().map(|p| p.first().map(|p| p.1)).collect();
    assert_eq!(
        words,
        [
            Some("Use a time like 09:00."),
            Some("Say who it starts for."),
            Some("Say who it starts for."),
            Some("Say who it starts for."),
            None
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_reply_in_n_days_holds_for_a_silent_contact_not_for_one_who_wrote_back() {
    let t = setup().await;
    let silent = json!({ "field": "reply", "op": "none", "value": 3 });
    let flow = live_at(&t, daily("09:00", None, silent), FRI_9 - 10 * DAY_MS).await;
    let quiet = t
        .contact_at("quiet@example.com", ADMIN, FRI_9 - 9 * DAY_MS)
        .await;
    let old = t
        .contact_at("old@example.com", ADMIN, FRI_9 - 9 * DAY_MS)
        .await;
    let wrote_back = t
        .contact_at("wrote@example.com", ADMIN, FRI_9 - 9 * DAY_MS)
        .await;
    let auto = t
        .contact_at("auto@example.com", ADMIN, FRI_9 - 9 * DAY_MS)
        .await;
    let unchecked = t
        .contact_at("unchecked@example.com", ADMIN, FRI_9 - 9 * DAY_MS)
        .await;
    wrote(&t, old, FRI_9 - 5 * DAY_MS, 1, "NULL").await;
    wrote(&t, wrote_back, FRI_9 - DAY_MS, 1, "NULL").await;
    // An automatic reply is not a reply, and neither is mail not from the contact's own address.
    wrote(&t, auto, FRI_9 - DAY_MS, 1, "1").await;
    wrote(&t, unchecked, FRI_9 - DAY_MS, 0, "NULL").await;
    t.drain(FRI_9).await;
    let started: Vec<i64> =
        t.db.call(move |c| {
            let mut st = c.prepare(
                "SELECT contact_id FROM runs WHERE workflow_id = ?1 ORDER BY contact_id",
            )?;
            st.query_map([flow], |r| r.get(0))?.collect()
        })
        .await
        .unwrap();
    assert_eq!(started, [quiet, old, auto, unchecked]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_for_a_reply_goes_on_when_silent_and_takes_its_other_line_when_they_write() {
    let t = setup().await;
    t.sql("INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at) VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)").await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "w", "nodes": {
        "w": { "type": "wait", "reply": { "days": 2 }, "replied": "yes", "next": "no" },
        "no": { "type": "add_tag", "tag": "silent", "next": null },
        "yes": { "type": "add_tag", "tag": "answered", "next": null } } });
    let flow = t.live_workflow(def).await;
    let quiet = t.contact_at("q@example.com", ADMIN, T0).await;
    let chatty = t.contact_at("c@example.com", ADMIN, T0).await;
    for contact in [quiet, chatty] {
        t.db.call(move |c| engine::start_by_hand(c, flow, contact, ADMIN, T0))
            .await
            .unwrap();
    }
    t.drain(T0).await;
    t.db.call(move |c| engine::replied(c, chatty, T0 + DAY_MS, T0 + DAY_MS))
        .await
        .unwrap();
    t.drain(T0 + DAY_MS).await;
    t.drain(T0 + 2 * DAY_MS + MIN_MS).await;
    assert_eq!(t.tags(quiet).await, ["silent"]);
    assert_eq!(t.tags(chatty).await, ["answered"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_starts_message_sends_by_itself() {
    let t = setup().await;
    t.sql(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES ('email', 'mailgun', 'AAAAAAAAAAAAAAAAAAAAAA', '{}', x'00', 'connected', 'x', 1, 1)",
    )
    .await;
    let mut def = daily("09:00", None, lead());
    def["nodes"]["a"] =
        json!({ "type": "send_email", "subject": "Hi", "body": "Hello", "next": null });
    live_at(&t, def, FRI_9 - DAY_MS).await;
    lead_contact(&t, "yes@example.com", FRI_9 - DAY_MS).await;
    t.drain(FRI_9).await;
    assert_eq!(t.outbox().await, ["queued - -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turned_on_after_todays_time_it_waits_for_tomorrow() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - 5 * DAY_MS).await;
    lead_contact(&t, "a@example.com", FRI_9 - DAY_MS).await;
    let switch = |on: bool, at: i64| {
        t.db.call(move |c| engine::switch(c, flow, on, ADMIN, at).map(drop))
    };
    switch(false, FRI_9 - DAY_MS).await.unwrap();
    // On again an hour after today's 09:00: like a late publish, nothing until tomorrow.
    switch(true, FRI_9 + 60 * MIN_MS).await.unwrap();
    t.drain(FRI_9 + 61 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 0);
    // Turning on what is on already changes nothing: a start HighWest slept through is made up.
    switch(true, SAT_9 + 60 * MIN_MS).await.unwrap();
    t.drain(SAT_9 + 61 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 1);
    // Off and on again before the day's time still starts it that day.
    switch(false, SAT_9 + 120 * MIN_MS).await.unwrap();
    switch(true, MON_9 - MIN_MS).await.unwrap();
    t.drain(MON_9).await;
    assert_eq!(runs(&t, flow).await, 2);
}

/// `n` leads, there since the day before `at`.
async fn leads(t: &T, n: i64, at: i64) {
    let before = at - DAY_MS;
    t.sql(&format!(
        "INSERT INTO contacts (first_name, email, source, created_at, updated_at)
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
         SELECT 'P' || i, 'p' || i || '@example.com', 'manual', {before}, {before} FROM n;
         INSERT INTO contact_tags (contact_id, tag) SELECT id, 'lead' FROM contacts"
    ))
    .await;
}

/// How many contacts a workflow started, how many runs that took, and how many it refused.
async fn reached(t: &T, flow: i64) -> (i64, i64, i64) {
    let n = |what: &'static str, when: &'static str| async move {
        t.sql_i64(&format!(
            "SELECT count({what}) FROM runs WHERE workflow_id = {flow} AND state {when} 'refused'"
        ))
        .await
    };
    (
        n("DISTINCT contact_id", "!=").await,
        n("*", "!=").await,
        n("*", "=").await,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_of_more_people_than_an_hour_takes_reaches_each_once_over_the_day() {
    let t = setup().await;
    let mut def = daily("09:00", None, lead());
    def["triggers"] = json!([def["triggers"][0], { "type": "started_by_hand" }]);
    let flow = live_at(&t, def, FRI_9 - DAY_MS).await;
    // A second start for anyone would show.
    t.db.call(move |c| engine::set_switch(c, flow, "reentry", true, ADMIN, T0).map(drop))
        .await
        .unwrap();
    leads(&t, 1_200, FRI_9).await;
    t.drain(FRI_9).await;
    let (first, ..) = reached(&t, flow).await;
    assert!((400..500).contains(&first), "{first}");
    // The hour keeps places for whoever else starts it, and the rest are due when it is over.
    let late = lead_contact(&t, "late@example.com", FRI_9 + MIN_MS).await;
    let hand =
        t.db.call(move |c| engine::start_by_hand(c, flow, late, ADMIN, FRI_9 + MIN_MS))
            .await
            .unwrap();
    assert!(matches!(hand, engine::HandStart::Started { .. }));
    t.drain(FRI_9 + MIN_MS).await;
    let wake = t.db.call(|c| engine::next_wake(c, FRI_9 + MIN_MS)).await;
    assert_eq!(wake.unwrap(), Some(FRI_9 + 60 * MIN_MS));
    // HighWest stops and starts again: only the database remembers.
    let (path, key) = (t.path.clone(), t.key.clone());
    t.db.close().await;
    let t = setup_at(path, key).await;
    for pass in 1..=20 {
        t.drain(FRI_9 + pass * 10 * MIN_MS).await;
    }
    // Everyone there at 09:00 once; who came later only by hand.
    assert_eq!(reached(&t, flow).await, (1_201, 1_201, 0));
    assert_eq!(t.sql_i64("SELECT count(*) FROM daily_fires").await, 1);
    // The next day everyone again.
    for pass in 0..=20 {
        t.drain(SAT_9 + pass * 10 * MIN_MS).await;
    }
    assert_eq!(reached(&t, flow).await, (1_201, 2_402, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_goes_on_past_midnight_and_ends_when_the_workflow_is_turned_off() {
    let t = setup().await;
    let flow = live_at(&t, daily("23:30", None, lead()), FRI_9 - DAY_MS).await;
    leads(&t, 1_000, FRI_9).await;
    let start = FRI_9 + 14 * 60 * MIN_MS + 30 * MIN_MS;
    for pass in 0..=15 {
        t.drain(start + pass * 10 * MIN_MS).await;
    }
    assert_eq!(reached(&t, flow).await, (1_000, 1_000, 0));
    // Turned off with people still to reach, it does not go on once it is on again.
    t.drain(start + DAY_MS).await;
    let (_, half, _) = reached(&t, flow).await;
    assert!(half < 2_000);
    for on in [false, true] {
        t.db.call(move |c| {
            engine::switch(c, flow, on, ADMIN, start + DAY_MS + 5 * MIN_MS).map(drop)
        })
        .await
        .unwrap();
    }
    t.drain(start + DAY_MS + 2 * 60 * MIN_MS).await;
    assert_eq!(reached(&t, flow).await, (1_000, half, 0));
}

/// Someone turns it on, sees it start tomorrow, and picks a time still to come instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_time_picked_after_a_late_turn_on_starts_it_the_same_day() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - 5 * DAY_MS).await;
    lead_contact(&t, "a@example.com", FRI_9 - DAY_MS).await;
    let retimed = |at: &'static str, now: i64| {
        t.db.call(move |c| {
            engine::save_draft(c, flow, None, &daily(at, None, lead()), ADMIN, now)?;
            engine::publish(c, flow, ADMIN, now).map(drop)
        })
    };
    t.db.call(move |c| {
        engine::switch(c, flow, false, ADMIN, FRI_9 - DAY_MS)?;
        engine::switch(c, flow, true, ADMIN, FRI_9 + 60 * MIN_MS).map(drop)
    })
    .await
    .unwrap();
    t.drain(FRI_9 + 61 * MIN_MS).await;
    retimed("11:00", FRI_9 + 62 * MIN_MS).await.unwrap();
    t.drain(FRI_9 + 63 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 0, "not before its new time");
    t.drain(FRI_9 + 120 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 1);
    // It has started people today: another change of time never starts them again.
    retimed("12:00", FRI_9 + 121 * MIN_MS).await.unwrap();
    t.drain(FRI_9 + 180 * MIN_MS).await;
    assert_eq!(runs(&t, flow).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hour_that_comes_twice_starts_it_once_and_turning_on_inside_it_waits() {
    let t = setup().await;
    // 2030-11-03, New York: 01:30 is at 05:30 and again at 06:30 universal.
    let first: i64 = 1_919_914_200_000;
    let flow = live_at(&t, daily("01:30", None, lead()), first - 3 * DAY_MS).await;
    let late = live_at(&t, daily("01:30", None, lead()), first - 3 * DAY_MS).await;
    lead_contact(&t, "a@example.com", first - 12 * 60 * MIN_MS).await;
    let switch = |on: bool, at: i64| {
        t.db.call(move |c| engine::switch(c, late, on, ADMIN, at).map(drop))
    };
    // Its time on the two days before went by with nobody to start.
    t.drain(first - MIN_MS).await;
    switch(false, first - MIN_MS).await.unwrap();
    assert_eq!(runs(&t, flow).await, 0);
    t.drain(first).await;
    assert_eq!(runs(&t, flow).await, 1);
    switch(true, first + 30 * MIN_MS).await.unwrap();
    for later in [31, 60, 61, 600] {
        t.drain(first + later * MIN_MS).await;
    }
    assert_eq!((runs(&t, flow).await, runs(&t, late).await), (1, 0));
    // The next 01:30 is 25 hours after the first.
    t.drain(first + 25 * 60 * MIN_MS - 1).await;
    assert_eq!((runs(&t, flow).await, runs(&t, late).await), (1, 0));
    t.drain(first + 25 * 60 * MIN_MS).await;
    assert_eq!((runs(&t, flow).await, runs(&t, late).await), (2, 1));
}

/// The copy is from before 09:00 and came back at 10:00: the undone hour may have sent today's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_day_already_begun_before_a_restore_sends_nothing_again_by_itself() {
    let t = setup().await;
    t.mail_on().await;
    let mut def = daily("09:00", None, lead());
    def["nodes"] = json!({
        "a": { "type": "add_tag", "tag": "chased", "next": "b" },
        "b": { "type": "wait", "for": { "minutes": 90 }, "next": "c" },
        "c": { "type": "send_email", "subject": "Daily", "body": "Hello", "next": null } });
    live_at(&t, def, FRI_9 - DAY_MS).await;
    let mut later = daily("10:15", None, lead());
    later["nodes"]["a"] =
        json!({ "type": "send_email", "subject": "Later", "body": "Hello", "next": null });
    live_at(&t, later, FRI_9 - DAY_MS).await;
    t.live_workflow(
        json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "chased" }], "start": "a",
        "nodes": { "a": { "type": "send_email", "subject": "Tagged", "body": "Hello", "next": null } } }),
    )
    .await;
    let ada = lead_contact(&t, "a@example.com", FRI_9 - 60 * MIN_MS).await;
    t.come_back(FRI_9 + 60 * MIN_MS, FRI_9 + 80 * MIN_MS).await;
    t.drain(FRI_9 + 80 * MIN_MS).await;
    t.drain(FRI_9 + 8 * 60 * MIN_MS).await;
    // 10:15 came after the restore, so it was never sent before.
    let sent =
        "SELECT group_concat(subject || ' ' || state, ', ' ORDER BY subject, id) FROM messages";
    assert_eq!(
        t.sql_text(sent).await,
        "Daily waiting, Later queued, Tagged waiting"
    );
    // The next day is a day like any other.
    t.sql("DELETE FROM messages; UPDATE runs SET state = 'done', waiting_for = NULL, due_at = NULL, ended_at = 1").await;
    t.db.call(move |c| {
        db::tag_contact(c, ada, "chased", false, ADMIN, FRI_9 + 9 * 60 * MIN_MS).map(drop)
    })
    .await
    .unwrap();
    t.drain(SAT_9).await;
    t.drain(SAT_9 + 90 * MIN_MS).await;
    assert_eq!(
        t.sql_text(sent).await,
        "Daily queued, Later queued, Tagged queued"
    );
}

/// A list half worked through keeps its place in a pause, and nobody is started twice or missed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_under_way_stops_in_a_pause_and_goes_on_at_resume() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    let copies = "SELECT max(id) FROM workflows";
    leads(&t, 1_000, FRI_9).await;
    t.drain(FRI_9).await;
    let (first, ..) = reached(&t, flow).await;
    assert!((400..500).contains(&first), "{first}");
    t.hold(flow, true, FRI_9 + MIN_MS).await;
    let notice = "The daily start already under way goes on to the rest of its people.";
    let page = format!("/workflows/{flow}");
    assert!(t.page_of_admin(&page).await.contains(notice));
    let later = FRI_9 + 3 * 60 * MIN_MS;
    t.drain(later).await;
    assert_eq!(reached(&t, flow).await, (first, first, 0));
    // Paused, it doesn't ask to be woken for the rest.
    let wake = t.db.call(move |c| engine::next_wake(c, later)).await;
    assert_eq!(wake.unwrap(), None);
    // Someone archived meanwhile is passed over.
    t.sql("UPDATE contacts SET archived_at = 1 WHERE id = (SELECT max(id) FROM contacts)")
        .await;
    // A copy takes neither the list nor its place in it, today or once it is on.
    let copy = {
        t.db.call(move |c| engine::copy(c, flow, true, ADMIN, later).map(drop))
            .await
            .unwrap();
        t.sql_i64(copies).await
    };
    t.db.call(move |c| {
        engine::publish(c, copy, ADMIN, later)?;
        engine::switch(c, copy, true, ADMIN, later).map(drop)
    })
    .await
    .unwrap();
    // Publishing in the pause keeps its place too.
    t.db.call(move |c| {
        let mut def = daily("09:00", None, lead());
        def["nodes"]["z"] = json!({ "type": "add_note", "body": "New", "next": def["start"] });
        def["start"] = json!("z");
        engine::save_draft(c, flow, None, &def, ADMIN, later)?;
        let done = engine::publish(c, flow, ADMIN, later)?;
        assert!(matches!(done, engine::Published::Yes(2)));
        Ok(())
    })
    .await
    .unwrap();
    t.hold(flow, false, later).await;
    for pass in 0..=12 {
        t.drain(later + pass * 10 * MIN_MS).await;
    }
    assert_eq!(reached(&t, flow).await, (999, 999, 0));
    assert_eq!(reached(&t, copy).await, (0, 0, 0));
    assert!(!t.page_of_admin(&page).await.contains(notice));
}

/// Turned off in a pause, the list is over: turning the workflow on again starts nobody of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daily_start_under_way_ends_when_a_paused_workflow_is_turned_off() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    leads(&t, 1_000, FRI_9).await;
    t.drain(FRI_9).await;
    let (first, ..) = reached(&t, flow).await;
    t.hold(flow, true, FRI_9 + MIN_MS).await;
    for (on, minute) in [(false, 2), (true, 3)] {
        t.db.call(move |c| engine::switch(c, flow, on, ADMIN, FRI_9 + minute * MIN_MS).map(drop))
            .await
            .unwrap();
    }
    t.drain(FRI_9 + 5 * 60 * MIN_MS).await;
    assert_eq!(reached(&t, flow).await, (first, first, 0));
    t.drain(SAT_9).await;
    assert!(reached(&t, flow).await.1 > first, "the next day as usual");
}

/// The copy was made half way through the list: the rest may have had theirs in the undone time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rest_of_a_daily_start_begun_before_a_restore_is_held() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    leads(&t, 600, FRI_9).await;
    t.drain(FRI_9).await;
    let (first, ..) = reached(&t, flow).await;
    t.come_back(FRI_9 + 30 * MIN_MS, FRI_9 + 90 * MIN_MS).await;
    t.drain(FRI_9 + 90 * MIN_MS).await;
    assert_eq!(reached(&t, flow).await, (600, 600, 0));
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM runs WHERE held = 1").await,
        600 - first
    );
}

/// How many of a day's list started, and how many of those are contacts numbered over `after`.
async fn of_day(t: &T, flow: i64, day: &str, after: i64) -> (i64, i64) {
    let from = format!(
        "FROM runs r JOIN events e ON e.id = r.event_id
         WHERE r.workflow_id = {flow} AND json_extract(e.data, '$.day') = '{day}'"
    );
    (
        t.sql_i64(&format!("SELECT count(*) {from}")).await,
        t.sql_i64(&format!(
            "SELECT count(*) {from} AND r.contact_id > {after}"
        ))
        .await,
    )
}

/// The next day's start takes the place of a list still going. It picks everyone again, and begins
/// with who the old one had not reached, or a list too long for a day would never reach them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_daily_start_replaces_a_list_still_going_and_begins_with_who_it_had_left() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    // A second start for anyone would show.
    t.db.call(move |c| engine::set_switch(c, flow, "reentry", true, ADMIN, T0).map(drop))
        .await
        .unwrap();
    leads(&t, 1_000, FRI_9).await;
    t.drain(FRI_9).await;
    // Paused over the rest of the day, it is still going when Saturday's comes due.
    t.hold(flow, true, FRI_9 + MIN_MS).await;
    t.hold(flow, false, SAT_9 - 90 * MIN_MS).await;
    t.drain(SAT_9 - 90 * MIN_MS).await;
    let (friday, ..) = of_day(&t, flow, "2030-03-08", 0).await;
    assert_eq!(friday, 900);
    t.drain(SAT_9).await;
    assert_eq!(of_day(&t, flow, "2030-03-09", 900).await, (450, 100));
    for pass in 1..=20 {
        t.drain(SAT_9 + pass * 10 * MIN_MS).await;
    }
    assert_eq!(of_day(&t, flow, "2030-03-08", 0).await, (900, 900));
    assert_eq!(of_day(&t, flow, "2030-03-09", 900).await, (1_000, 100));
    assert_eq!(
        t.sql_i64(
            "SELECT max(n) FROM (SELECT count(*) AS n FROM runs r JOIN events e ON e.id = r.event_id
               GROUP BY r.contact_id, e.data)"
        )
        .await,
        1,
        "nobody twice in a day"
    );
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM daily_fires WHERE up_to IS NOT NULL")
            .await,
        0
    );
}

/// Resumed days later, after that day's time, a list goes on once; the next day is as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_paused_for_days_goes_on_once_and_the_next_day_starts_everyone() {
    let t = setup().await;
    let flow = live_at(&t, daily("09:00", None, lead()), FRI_9 - DAY_MS).await;
    leads(&t, 600, FRI_9).await;
    t.drain(FRI_9).await;
    t.hold(flow, true, FRI_9 + MIN_MS).await;
    t.drain(SAT_9).await;
    // Over the change to summer time too.
    t.hold(flow, false, MON_9 + 60 * MIN_MS).await;
    for pass in 0..=12 {
        t.drain(MON_9 + (60 + pass * 10) * MIN_MS).await;
    }
    assert_eq!(reached(&t, flow).await, (600, 600, 0));
    for pass in 0..=12 {
        t.drain(TUE_9 + pass * 10 * MIN_MS).await;
    }
    assert_eq!(of_day(&t, flow, "2030-03-12", 0).await.0, 600);
    assert_eq!(reached(&t, flow).await, (600, 1_200, 0));
}

/// Taking a trigger away moves the later ones up: the evening's must not start in the morning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_under_way_ends_when_another_trigger_takes_its_place() {
    let t = setup().await;
    let evening = json!({ "type": "daily", "at": "17:00", "when": { "all": [lead()] } });
    let mut def = daily("09:00", None, lead());
    def["triggers"] = json!([def["triggers"][0], evening]);
    let flow = live_at(&t, def.clone(), FRI_9 - DAY_MS).await;
    leads(&t, 1_000, FRI_9).await;
    t.drain(FRI_9).await;
    let publish = |def: Value, at: i64| {
        t.db.call(move |c| {
            engine::save_draft(c, flow, None, &def, ADMIN, at)?;
            engine::publish(c, flow, ADMIN, at).map(drop)
        })
    };
    // Another change leaves the list going.
    def["nodes"]["a"]["tag"] = json!("rung");
    publish(def.clone(), FRI_9 + MIN_MS).await.unwrap();
    t.drain(FRI_9 + 61 * MIN_MS).await;
    assert_eq!(reached(&t, flow).await.0, 900);
    def["triggers"] = json!([def["triggers"][1]]);
    publish(def, FRI_9 + 62 * MIN_MS).await.unwrap();
    t.drain(FRI_9 + 3 * 60 * MIN_MS).await;
    assert_eq!(reached(&t, flow).await.0, 900);
}
