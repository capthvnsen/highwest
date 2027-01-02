//! C4: a past run on the canvas of the version it ran on.

use super::*;

const HOUR_MS: i64 = 3_600_000;

/// One workflow's steps from `a`, started by hand.
fn by_hand(nodes: Value) -> Value {
    json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": nodes })
}

/// Starts a run by hand for a new contact at `at`; nothing has run yet.
async fn start(t: &T, workflow: i64, at: i64) -> (i64, i64) {
    let n = t.sql_i64("SELECT count(*) FROM contacts").await;
    let contact = t.contact_at(&format!("c{n}@example.com"), ADMIN, at).await;
    let run =
        t.db.call(
            move |c| match engine::start_by_hand(c, workflow, contact, ADMIN, at)? {
                engine::HandStart::Started { run, .. } => Ok(run),
                _ => panic!("did not start"),
            },
        )
        .await
        .unwrap();
    (run, contact)
}

async fn replied(t: &T, contact: i64, at: i64) {
    t.db.call(move |c| engine::replied(c, contact, at, at))
        .await
        .unwrap();
}

async fn see(t: &T, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person("member"))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

pub async fn run_page(t: &T, run: i64) -> String {
    see(t, &format!("/runs/{run}")).await
}

/// One box of the canvas: `s0` is step 1, `t0` the first trigger.
fn node<'a>(page: &'a str, key: &str) -> &'a str {
    let at = page
        .find(&format!("data-k=\"{key}\""))
        .unwrap_or_else(|| panic!("no box {key}: {page}"));
    let start = page[..at].rfind("<a ").unwrap();
    &page[start..at + page[at..].find("</a>").unwrap()]
}

/// A box has this colour class, this badge and says each of `words`.
fn boxed(page: &str, key: &str, mark: &str, words: &[&str]) {
    let found = node(page, key);
    assert!(
        found.starts_with(&format!("<a class=\"node {mark}\""))
            || found.starts_with(&format!("<a class=\"node sel {mark}\"")),
        "{key} is not {mark}: {found}"
    );
    let badge = matches!(mark, "would" | "waits");
    assert_eq!(found.contains("class=\"state\""), badge, "{found}");
    for word in words {
        assert!(found.contains(word), "{key} lacks {word}: {found}");
    }
}

/// The lines drawn blue, by where they start.
fn taken(page: &str) -> Vec<&str> {
    page.split("<path class=\"wire taken\" d=\"M")
        .skip(1)
        .map(|rest| &rest[..rest.find(['L', 'Q', 'l']).unwrap()])
        .collect()
}

fn panel(page: &str) -> &str {
    let at = page
        .find("id=\"panel\"")
        .unwrap_or_else(|| panic!("no panel: {page}"));
    &page[at..at + page[at..].find("</aside>").unwrap()]
}

/// The plain list under the canvas.
fn list(page: &str) -> &str {
    let at = page
        .find("flow-list step-flow run-steps")
        .unwrap_or_else(|| panic!("no list: {page}"));
    &page[at..at + page[at..].find("class=\"pager\"").unwrap()]
}

/// Takes the page of every run, forgets `took` as if it ran before it was kept, and sees the same.
async fn same_without_took(t: &T, runs: &[i64]) {
    let mut before = Vec::new();
    for run in runs {
        before.push(run_page(t, *run).await);
    }
    t.sql("UPDATE run_steps SET took = NULL").await;
    for (run, was) in runs.iter().zip(before) {
        let now = run_page(t, *run).await;
        assert_eq!(drawn(&now), drawn(&was), "run {run}");
    }
}

fn drawn(page: &str) -> &str {
    let at = page.find("<svg class=\"flow-svg").unwrap();
    &page[at..page.find("class=\"pager\"").unwrap()]
}

async fn took(t: &T, run: i64) -> String {
    t.sql_text(&format!(
        "SELECT group_concat(node_id || ':' || coalesce(took, '-'), ' ')
         FROM (SELECT * FROM run_steps WHERE run_id = {run} ORDER BY node_id)"
    ))
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_run_is_drawn_on_the_version_it_ran_on() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(
            json!({ "a": { "type": "add_tag", "tag": "first", "next": null } }),
        ))
        .await;
    let (old, _) = start(&t, id, T0).await;
    t.drain(T0).await;
    // Version 2 swaps the step for two others, and the draft moves on again.
    t.db.call(move |c| {
        let two = by_hand(json!({
            "a": { "type": "add_note", "body": "Second", "next": "b" },
            "b": { "type": "add_tag", "tag": "later", "next": null } }));
        engine::save_draft(c, id, None, &two, ADMIN, T0)?;
        assert!(matches!(
            engine::publish(c, id, ADMIN, T0)?,
            engine::Published::Yes(_)
        ));
        let draft = by_hand(json!({ "a": { "type": "stop" } }));
        engine::save_draft(c, id, None, &draft, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    let (new, _) = start(&t, id, T0).await;
    t.drain(T0).await;

    let page = run_page(&t, old).await;
    boxed(
        &page,
        "s0",
        "would",
        &["Add a tag: first", ">Added the tag<"],
    );
    assert!(!page.contains("data-k=\"s1\""), "{page}");
    assert!(!page.contains("later") && !page.contains("Add a note"));
    assert!(
        page.contains("Version 1<") || page.contains("Version 1</span>"),
        "{page}"
    );

    let page = run_page(&t, new).await;
    boxed(&page, "s0", "would", &["Add a note", ">Added a note<"]);
    boxed(&page, "s1", "would", &["Add a tag: later"]);
    assert!(!page.contains("first") && !page.contains("Stop here"));
    assert!(page.contains("Version 2</span>"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_step_says_what_happened_and_how_long_it_took() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_tag", "tag": "in", "next": "b" },
            "b": { "type": "if", "when": { "all": [{ "field": "phone", "op": "set" }] }, "yes": "d", "no": "c" },
            "c": { "type": "wait", "for": { "days": 2 }, "next": "e" },
            "d": { "type": "add_note", "body": "Has a phone", "next": null },
            "e": { "type": "move_deal", "stageId": 1, "next": null } })))
        .await;
    let at = highwest::now_ms() - 10 * DAY_MS;
    let (run, _) = start(&t, id, at).await;
    t.drain(at).await;
    // The scheduler gets to the end of the wait three hours late.
    t.drain(at + 2 * DAY_MS + 3 * HOUR_MS).await;
    assert_eq!(took(&t, run).await, "a:next b:no c:next e:next");

    let page = run_page(&t, run).await;
    // Boxes are numbered in flow order: tag, if, note (yes), wait (no), move.
    boxed(
        &page,
        "s0",
        "would",
        &[">Added the tag<", ">Took under a second<"],
    );
    boxed(&page, "s1", "would", &[">Took No<", "Took the No path."]);
    boxed(&page, "s2", "unreached", &["Add a note", "Not reached."]);
    assert!(!node(&page, "s2").contains("Took"), "{page}");
    boxed(&page, "s3", "would", &[">Waited<", ">Took 2 days 3 hours<"]);
    boxed(
        &page,
        "s4",
        "skipped",
        &[">Skipped: No open opportunity<", ">Took under a second<"],
    );
    let rows = list(&page);
    for needle in [
        "Added the tag.",
        "Took the No path.",
        "Took 2 days 3 hours",
        "Ran 3 hours late",
        "Skipped: No open opportunity.",
    ] {
        assert!(rows.contains(needle), "missing {needle}: {rows}");
    }
    assert!(
        !rows.contains("Has a phone") && !rows.contains("Add a note"),
        "{rows}"
    );
    // Blue: trigger to 1, 1 to 2, the No line, the wait on, and the open end after the move.
    // A line into a box is drawn with its arrowhead.
    assert_eq!(taken(&page).len(), 9, "{:?}", taken(&page));
    same_without_took(&t, &[run]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_opens_what_happened_there() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 1 }, "next": "b" },
            "b": { "type": "add_tag", "tag": "after", "next": null } })))
        .await;
    let at = highwest::now_ms() - 5 * DAY_MS;
    let (run, _) = start(&t, id, at).await;
    t.drain(at + 5 * 60_000).await;
    let page = run_page(&t, run).await;
    let href = link_of(node(&page, "s0"));
    assert_eq!(href, format!("/runs/{run}?step=a"));
    let page = see(&t, &href).await;
    let open = panel(&page);
    for needle in [
        ">1  Wait<",
        "Wait 1 day",
        "Waiting until ",
        "Started ",
        "Waiting 4 days 23 hours",
        "Ran 5 minutes late",
        "aria-label=\"Close\"",
    ] {
        assert!(open.contains(needle), "missing {needle}: {open}");
    }
    assert!(page.contains("flow-body has-panel"), "{page}");
    let open = see(&t, &format!("/runs/{run}?step=b")).await;
    assert!(panel(&open).contains("Not reached."), "{open}");
    assert!(!panel(&open).contains("Started "), "{open}");

    let open = see(&t, &link_of(node(&page, "t0"))).await;
    let open = panel(&open);
    assert!(
        open.contains("Started by hand") && open.contains("Started "),
        "{open}"
    );
    assert_eq!(open.matches("Started by hand").count(), 1, "{open}");
    for gone in ["step=zz", "trigger=7", "panel=settings", "key=start"] {
        let page = see(&t, &format!("/runs/{run}?{gone}")).await;
        assert!(!page.contains("id=\"panel\""), "{gone}: {page}");
    }
    // Zoom and the view stay with the box.
    let page = see(&t, &format!("/runs/{run}?step=a&zoom=50&view=canvas")).await;
    assert!(
        page.contains(&format!("href=\"/runs/{run}?zoom=50&amp;view=canvas\"")),
        "{page}"
    );
    assert!(
        page.contains(&format!(
            "href=\"/runs/{run}?step=b&amp;zoom=50&amp;view=canvas\""
        )),
        "{page}"
    );
    assert!(page.contains("view-canvas"), "{page}");
}

fn link_of(found: &str) -> String {
    let rest = &found[found.find("href=\"").unwrap() + 6..];
    rest[..rest.find('"').unwrap()].replace("&amp;", "&")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_a_wait_can_stand_or_end_is_drawn() {
    // A wait for a reply publishes only with something that can be replied to.
    let (t, _fake) = mail_setup().await;
    let zone = t
        .sql_text("SELECT value FROM settings WHERE key = 'time_zone'")
        .await;
    let timed = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 2 }, "next": "b" },
            "b": { "type": "add_tag", "tag": "after", "next": null } })))
        .await;
    let reply = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "reply": { "days": 1 }, "replied": "b", "next": "c" },
            "b": { "type": "add_tag", "tag": "answered", "next": null },
            "c": { "type": "add_note", "body": "Silence", "next": null } })))
        .await;
    let short = t
        .live_workflow(by_hand(
            json!({ "a": { "type": "wait", "reply": { "days": 1 }, "replied": null, "next": null } }),
        ))
        .await;
    let at = highwest::now_ms() - DAY_MS / 2;

    // Asked three days ago: its time is up by the next pass.
    let (silent, _) = start(&t, reply, at - 3 * DAY_MS).await;
    t.drain(at - 3 * DAY_MS).await;

    // Not yet run.
    let (due, _) = start(&t, timed, at).await;
    let page = run_page(&t, due).await;
    assert!(page.contains(">Running<"), "{page}");
    boxed(&page, "s0", "waits", &[">Up next<", "This step runs next."]);
    boxed(&page, "s1", "unreached", &["Not reached."]);
    assert_eq!(taken(&page).len(), 2, "the line from the trigger alone");

    // Waiting for a time, and for a reply.
    let (waiting, _) = start(&t, timed, at).await;
    let (asking, _) = start(&t, reply, at).await;
    let (answered, ada) = start(&t, reply, at).await;
    let (ended, bo) = start(&t, short, at).await;
    let (interrupted, cy) = start(&t, timed, at).await;
    let (stopped, _) = start(&t, timed, at).await;
    t.drain(at).await;
    let until = highwest::time::short_moment_label(at + 2 * DAY_MS, &zone);
    let page = run_page(&t, waiting).await;
    boxed(
        &page,
        "s0",
        "waits",
        &[
            &format!(">Until {until}<"),
            ">Waiting 12 hours<",
            "Waiting until ",
        ],
    );
    boxed(&page, "s1", "unreached", &["Not reached."]);
    let page = run_page(&t, asking).await;
    boxed(&page, "s0", "waits", &["Waiting for a reply until "]);

    // Answered an hour on; the others run out of time, are stopped, or stop on a reply.
    replied(&t, ada, at + HOUR_MS).await;
    replied(&t, bo, at + HOUR_MS).await;
    replied(&t, cy, at + 2 * HOUR_MS).await;
    t.db.call(move |c| engine::stop_run(c, stopped, ADMIN, at + 3 * HOUR_MS).map(|_| ()))
        .await
        .unwrap();
    t.drain(at + HOUR_MS).await;

    let page = run_page(&t, answered).await;
    boxed(&page, "s0", "would", &[">They replied<", ">Took 1 hour<"]);
    boxed(&page, "s1", "would", &[">Added the tag<"]);
    boxed(&page, "s2", "unreached", &[]);
    assert_eq!(took(&t, answered).await, "a:replied b:next");

    let page = run_page(&t, silent).await;
    boxed(&page, "s0", "would", &[">Time ran out<", ">Took 3 days"]);
    boxed(&page, "s1", "unreached", &[]);
    boxed(&page, "s2", "would", &[">Added a note<"]);
    assert_eq!(took(&t, silent).await, "a:next c:next");

    let page = run_page(&t, ended).await;
    assert!(
        page.contains("They replied") && page.contains(">Finished<"),
        "{page}"
    );
    boxed(&page, "s0", "would", &[">They replied<"]);

    let page = run_page(&t, interrupted).await;
    assert!(
        page.contains(">Stopped<") && page.contains("They replied"),
        "{page}"
    );
    boxed(
        &page,
        "s0",
        "skipped",
        &[">Stopped while waiting<", ">Waited 2 hours<"],
    );
    assert!(list(&page).contains("state-stopped"), "{page}");
    assert!(!list(&page).contains("state-waiting"), "{page}");

    let page = run_page(&t, stopped).await;
    assert!(page.contains("Stopped by Ada Lane"), "{page}");
    assert!(!page.contains("Stop enrollment"), "{page}");
    boxed(
        &page,
        "s0",
        "skipped",
        &[">Stopped while waiting<", ">Waited 3 hours<"],
    );
    assert_eq!(took(&t, stopped).await, "a:-");

    same_without_took(
        &t,
        &[
            due,
            waiting,
            asking,
            answered,
            silent,
            ended,
            interrupted,
            stopped,
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_stopped_failed_and_refused_runs_are_drawn() {
    let t = setup().await;
    let stops = t
        .live_workflow(by_hand(json!({ "a": { "type": "stop" } })))
        .await;
    let tags = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_tag", "tag": "x", "next": "b" },
            "b": { "type": "add_task", "title": "Call", "next": "c" },
            "c": { "type": "remove_tag", "tag": "x", "next": null } })))
        .await;
    let now = highwest::now_ms();

    let (by_step, _) = start(&t, stops, now).await;
    t.drain(now).await;
    let page = run_page(&t, by_step).await;
    assert!(page.contains(">Finished<"), "{page}");
    boxed(&page, "s0", "would", &[">Stopped the enrollment<"]);
    assert_eq!(taken(&page).len(), 2, "nothing leaves a Stop");
    assert_eq!(took(&t, by_step).await, "a:-");

    let (done, _) = start(&t, tags, now).await;
    t.drain(now).await;
    let page = run_page(&t, done).await;
    boxed(&page, "s1", "would", &[">Added the task<"]);
    boxed(&page, "s2", "would", &[">Removed the tag<"]);

    // A step that cannot run is tried again, then fails.
    t.sql(
        "CREATE TEMP TRIGGER crash BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'crash'); END",
    )
    .await;
    let (failed, _) = start(&t, tags, now).await;
    for minute in 0..12 {
        t.drain(now + minute * 120_000).await;
    }
    t.sql("DROP TRIGGER crash").await;
    let page = run_page(&t, failed).await;
    assert!(page.contains(">Needs attention<"), "{page}");
    boxed(&page, "s0", "would", &[">Added the tag<"]);
    boxed(&page, "s1", "fails", &[">Failed: This step could no"]);
    boxed(&page, "s2", "unreached", &[]);
    assert!(
        list(&page).contains("class=\"run-reason\">Failed: This step could not run."),
        "{page}"
    );
    let open = see(&t, &format!("/runs/{failed}?step=b")).await;
    assert!(
        panel(&open).contains("Failed: This step could not run.")
            && !panel(&open).contains("Took "),
        "{open}"
    );
    assert_eq!(took(&t, failed).await, "a:next b:-");

    // A step already on record that then fails is overwritten, the output it followed with it.
    let (stuck, _) = start(&t, tags, now).await;
    t.sql(&format!(
        "INSERT INTO run_steps (run_id, node_id, state, started_at, took) VALUES ({stuck}, 'a', 'done', {now}, 'next')"
    ))
    .await;
    t.sql(
        "CREATE TEMP TRIGGER held BEFORE UPDATE OF node_id ON runs BEGIN SELECT RAISE(ABORT, 'held'); END",
    )
    .await;
    for minute in 0..12 {
        t.drain(now + minute * 120_000).await;
    }
    t.sql("DROP TRIGGER held").await;
    assert_eq!(took(&t, stuck).await, "a:-");

    // Ended without a record of the step it stood on.
    let (bad, _) = start(&t, tags, now).await;
    t.sql(&format!(
        "UPDATE runs SET state = 'failed', due_at = NULL, ended_at = {now}, end_reason = 'bad step' WHERE id = {bad}"
    ))
    .await;
    let page = run_page(&t, bad).await;
    boxed(&page, "s0", "fails", &[">Needs attention<"]);

    // Turned off before its first step.
    let (off, _) = start(&t, tags, now).await;
    t.db.call(move |c| engine::switch(c, tags, false, ADMIN, now).map(|_| ()))
        .await
        .unwrap();
    let page = run_page(&t, off).await;
    assert!(page.contains("Turned off"), "{page}");
    for key in ["s0", "s1", "s2"] {
        boxed(&page, key, "unreached", &["Not reached."]);
    }
    assert!(
        list(&page).contains("This enrollment didn't reach a step."),
        "{page}"
    );

    // A refused start never ran: nothing is blue.
    t.sql(&format!(
        "UPDATE runs SET state = 'refused', end_reason = 'paused: too many runs this hour' WHERE id = {off}"
    ))
    .await;
    let page = run_page(&t, off).await;
    assert!(page.contains(">Not started<") && page.contains("Paused: too many runs this hour"));
    boxed(&page, "s0", "unreached", &[]);
    assert!(taken(&page).is_empty(), "{page}");

    same_without_took(&t, &[by_step, done, failed, bad, off]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_step_says_what_became_of_its_message() {
    let (t, _fake) = mail_setup().await;
    let id = t
        .live_workflow(mailer("go", "Hi {first_name}", "Hello"))
        .await;
    let now = highwest::now_ms();
    let ada = t.named("ada@example.com", "Ada", now).await;
    t.tag_at(ada, "go", "agent:a1:member@example.com", now)
        .await;
    t.drain(now).await;
    let run = t
        .sql_i64("SELECT max(id) FROM runs WHERE workflow_id = (SELECT max(workflow_id) FROM runs)")
        .await;
    assert_eq!(
        id,
        t.sql_i64(&format!("SELECT workflow_id FROM runs WHERE id = {run}"))
            .await
    );
    let page = run_page(&t, run).await;
    assert!(page.contains(">Waiting<"), "{page}");
    boxed(&page, "s0", "waits", &[">Waits on the Dashboard<"]);

    let first = t.first_message().await;
    let seen = t.seen(first).await;
    assert_eq!(
        t.email_post(
            &format!("/messages/{first}/send"),
            "member",
            &[("seen", &seen)]
        )
        .await
        .0,
        StatusCode::SEE_OTHER
    );
    t.drain(highwest::now_ms()).await;
    assert_eq!(took(&t, run).await, "a:next b:next");
    // `mail_setup` picks the zone by the real hour, and the day below must not move with it.
    t.sql("UPDATE settings SET value = 'Etc/UTC' WHERE key = 'time_zone'")
        .await;
    // The run only wrote that it was approved; the message says the rest.
    for (set, mark, words) in [
        ("state = 'queued'", "waits", ">Not sent yet<"),
        (
            "state = 'sent', sent_at = 1900000000000",
            "would",
            "Sent Sun 17 Mar 2030",
        ),
        (
            "state = 'failed', error_code = 'bounced'",
            "fails",
            ">Not sent: It bounced<",
        ),
        ("state = 'unconfirmed'", "waits", ">Waits on the Dashboard<"),
        ("state = 'discarded'", "skipped", "It was not sent."),
    ] {
        t.sql(&format!("UPDATE messages SET {set} WHERE id = {first}"))
            .await;
        boxed(&run_page(&t, run).await, "s0", mark, &[words]);
    }
    // The message belongs to the step that made it, not to the next one.
    boxed(
        &run_page(&t, run).await,
        "s1",
        "would",
        &[">Added the tag<"],
    );
    same_without_took(&t, &[run]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trigger_the_run_started_by_is_the_one_marked() {
    let t = setup().await;
    t.live_workflow(json!({ "v": 1, "triggers": [
            { "type": "tag_added", "tag": "one" }, { "type": "tag_added", "tag": "two" } ],
        "start": "a", "nodes": { "a": { "type": "add_note", "body": "Hi", "next": null } } }))
        .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.tag_at(ada, "two", ADMIN, T0).await;
    t.drain(T0).await;
    let run = t.sql_i64("SELECT max(id) FROM runs").await;
    let page = run_page(&t, run).await;
    assert!(
        !node(&page, "t0").contains("The enrollment started here"),
        "{page}"
    );
    assert!(
        node(&page, "t1").contains("The enrollment started here"),
        "{page}"
    );
    assert!(
        node(&page, "t1").starts_with("<a class=\"node would\""),
        "{page}"
    );
    assert!(
        !node(&page, "t0").starts_with("<a class=\"node would\""),
        "{page}"
    );
    let other = see(&t, &format!("/runs/{run}?trigger=0")).await;
    assert!(
        panel(&other).contains("The enrollment did not start here."),
        "{other}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_run_offers_nothing_that_edits_and_keeps_its_plain_list() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({
            "a": { "type": "wait", "for": { "days": 1 }, "next": "b" },
            "b": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": null, "no": null } })))
        .await;
    let (run, _) = start(&t, id, highwest::now_ms()).await;
    t.drain(highwest::now_ms()).await;
    let admin = t.person("admin");
    for query in [
        "",
        "?step=a",
        "?trigger=0",
        "?step=a&remove=1",
        "?step=a&move=1",
    ] {
        let (status, _, page) = t.get(&format!("/runs/{run}{query}"), Some(&admin)).await;
        assert_eq!(status, StatusCode::OK);
        let main = &page[page.find("<main").unwrap()..page.find("</main>").unwrap()];
        assert_eq!(main.matches("<form").count(), 1, "{main}");
        assert!(
            main.contains(&format!("action=\"/runs/{run}/stop\"")),
            "{main}"
        );
        for control in [
            "class=\"plus",
            "data-autosave",
            "<input",
            "<select",
            "<textarea",
            "Remove",
            "Add a step",
            "Put it here",
            "href=\"/workflows/1?",
        ] {
            assert!(!main.contains(control), "{query} offers {control}: {main}");
        }
        // Without script: the list is on the page, and one link shows it.
        assert!(main.contains("flow-list step-flow run-steps"), "{main}");
        assert!(list(&page).contains("Waiting until "), "{page}");
        assert!(main.contains("view=list"), "{main}");
        assert!(
            main.contains(&format!("href=\"/workflows/{id}/runs\">All enrollments<")),
            "{main}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_is_seen_by_exactly_those_who_see_its_workflow() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({ "a": { "type": "stop" } })))
        .await;
    let (run, _) = start(&t, id, T0).await;
    let paths = [
        format!("/workflows/{id}"),
        format!("/runs/{run}"),
        format!("/runs/{run}?step=a"),
    ];
    for role in ["viewer", "member", "admin"] {
        for path in &paths {
            let (status, _, page) = t.get(path, Some(&t.person(role))).await;
            assert_eq!(status, StatusCode::OK, "{role} {path}");
            assert_eq!(
                page.contains("Stop enrollment"),
                path != &paths[0] && role != "viewer",
                "{role} {path}"
            );
        }
    }
    for path in &paths {
        for token in [None, Some(t.agent("ag-c4", "admin"))] {
            let (status, _, page) = t.get(path, token.as_deref()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(!page.contains("flow-svg"), "{page}");
        }
    }
    let (status, _, _) = t.get("/runs/999", Some(&t.person("viewer"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_stranger_wrote_stays_text_on_a_past_run() {
    let t = setup().await;
    let nasty = "<script>x()</script>\"'&";
    let id = t
        .live_workflow(by_hand(json!({
            "a": { "type": "add_task", "title": nasty, "next": null } })))
        .await;
    let (run, contact) = start(&t, id, T0).await;
    t.sql(&format!(
        "UPDATE contacts SET first_name = '<img src=x onerror=y()>' WHERE id = {contact}"
    ))
    .await;
    t.drain(T0).await;
    t.sql("UPDATE run_steps SET state = 'skipped', result = '<b>bold</b>'")
        .await;
    for path in [format!("/runs/{run}"), format!("/runs/{run}?step=a")] {
        let page = see(&t, &path).await;
        for raw in ["<script>x", "<img src=x", "<b>bold"] {
            assert!(!page.contains(raw), "{raw} in {page}");
        }
        assert!(
            page.contains("&lt;img src=x") && page.contains("&lt;b&gt;bold"),
            "{page}"
        );
        assert!(page.contains("&lt;script&gt;"), "{page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_run_reads_no_more_than_a_run_can_hold_and_writes_nothing() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(json!({ "a": { "type": "stop" } })))
        .await;
    let (run, _) = start(&t, id, T0).await;
    t.drain(T0).await;
    // Far more rows than any version has steps: the page stops at 50.
    t.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
         INSERT INTO run_steps (run_id, node_id, state, started_at) SELECT {run}, 'x' || i, 'done', {T0} + i FROM n"
    ))
    .await;
    let rows =
        t.db.call(move |c| {
            Ok(engine::run_screen(c, run)?.unwrap()["steps"]
                .as_array()
                .unwrap()
                .len())
        })
        .await
        .unwrap();
    assert_eq!(rows, engine::MAX_NODES);
    see(&t, &format!("/runs/{run}")).await;
    let before = t.db.call(|c| Ok(c.total_changes())).await.unwrap();
    see(&t, &format!("/runs/{run}?step=a")).await;
    assert_eq!(t.db.call(|c| Ok(c.total_changes())).await.unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_names_the_step_a_run_stands_on_without_a_record_of_it() {
    let t = setup().await;
    let id = t
        .live_workflow(by_hand(
            json!({ "a": { "type": "add_tag", "tag": "x", "next": null } }),
        ))
        .await;
    let (run, _) = start(&t, id, T0).await;
    let page = run_page(&t, run).await;
    assert!(list(&page).contains("This step runs next."), "{page}");
    assert!(list(&page).contains("state-running"), "{page}");
    t.sql(&format!(
        "UPDATE runs SET state = 'failed', due_at = NULL, ended_at = {T0}, end_reason = 'bad step' WHERE id = {run}"
    ))
    .await;
    let page = run_page(&t, run).await;
    assert!(
        list(&page).contains("The enrollment needs attention at this step."),
        "{page}"
    );
    assert!(list(&page).contains("state-failed"), "{page}");
    // A run that ended before its step lists nothing as run.
    t.sql(&format!(
        "UPDATE runs SET state = 'stopped' WHERE id = {run}"
    ))
    .await;
    assert!(!list(&run_page(&t, run).await).contains("run-step-detail"));
}

/// A run that was partway through when `took` arrived: its old rows are read from their
/// results, and what it does next is recorded.
#[test]
fn runs_recorded_before_took_upgrade_and_finish() {
    let path = tmpdir().join("highwest.db");
    let mut c = db::open(&path).unwrap();
    let added = db::MIGRATIONS
        .iter()
        .position(|m| m.contains("ADD COLUMN took"))
        .unwrap();
    db::migrate(&mut c, &path, &db::MIGRATIONS[..added]).unwrap();
    c.execute_batch(
        "INSERT INTO contacts (id, first_name, source, created_at, updated_at) VALUES (1, 'Ada', 'manual', 1, 1);
         INSERT INTO workflows (id, name, draft, created_at, updated_at) VALUES (99, 'Old', '{}', 1, 1);
         INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at)
           VALUES (99, 99, 1, '{\"v\":1,\"triggers\":[{\"type\":\"started_by_hand\"}],\"start\":\"a\",\"nodes\":{\"a\":{\"type\":\"wait\",\"for\":{\"days\":1},\"next\":null}}}', 'x', 1);
         UPDATE workflows SET state = 'on', live_version_id = 99 WHERE id = 99;
         INSERT INTO events (id, type, contact_id, data, actor, cause, created_at)
           VALUES (99, 'started_by_hand', 1, '{\"workflowId\":99}', 'x', 'person', 1);
         INSERT INTO runs (id, workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, waiting_for, started_at)
           VALUES (99, 99, 99, 1, 99, 'person', 'waiting', 'a', 2, 'time', 1);
         INSERT INTO run_steps (run_id, node_id, state, started_at, result) VALUES (99, 'a', 'waiting', 1, '');",
    )
    .unwrap();
    db::migrate(&mut c, &path, db::MIGRATIONS).unwrap();
    let step = &engine::run_screen(&c, 99).unwrap().unwrap()["steps"][0];
    assert_eq!(step["took"], Value::Null);
    engine::tick(&mut c, 3).unwrap();
    let step = &engine::run_screen(&c, 99).unwrap().unwrap()["steps"][0];
    assert_eq!(
        (&step["state"], &step["took"]),
        (&json!("done"), &json!("next"))
    );
}
