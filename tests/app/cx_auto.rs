//! Cx Agent, step X5: auto-reply. The model and both providers are
//! fakes: nothing real is asked or sent.

use super::*;

#[path = "cx_hard.rs"]
mod hard;
#[path = "cx_step.rs"]
mod step;

const WRITTEN: &str = "SELECT count(*) FROM messages WHERE author = 'cx'";
const HOURS_SHUT: &str =
    "INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-00:01')";
const HOURS_OPEN: &str = "DELETE FROM settings WHERE key = 'sending_hours'";

fn ok() -> Value {
    json!({ "ok": true, "problem": "none" })
}

fn no(problem: &str) -> Value {
    json!({ "ok": false, "problem": problem })
}

/// Auto-reply on: tried and agreed to, and someone here has typed to Ada before.
async fn auto_world() -> W {
    let w = world().await;
    w.t.try_it("When do you open?").await;
    w.t.cx_settings(&[("mode", "auto"), ("confirm", "yes")])
        .await;
    w.t.typed("person:member@example.com", w.ada).await;
    w.t.sql("DELETE FROM cx_calls").await;
    w.model.0.lock().unwrap().asked.clear();
    w
}

impl T {
    async fn asks_by_email_checked(&self, body: &str) {
        self.cx_filed("email", "ada@example.com", "Your hours", body, false, true)
            .await;
    }

    /// A message to a contact that went long ago.
    async fn typed(&self, author: &str, contact: i64) {
        self.out(contact, author, "sent", 1).await;
    }

    /// An email to a contact, written by `author`, in `state`, at `at`.
    async fn out(&self, contact: i64, author: &str, state: &str, at: i64) {
        self.sql(&format!(
            "INSERT INTO messages (contact_id, channel, direction, state, to_addr, body, author, created_at, sent_at)
             VALUES ({contact}, 'email', 'out', '{state}', 'ada@example.com', 'Hello', '{author}', {at}, {at})"
        ))
        .await;
    }

    /// Every message the agent wrote, as "state reason code".
    async fn cx_out(&self) -> Vec<String> {
        self.db
            .call(|c| {
                c.prepare(
                    "SELECT state || ' ' || coalesce(waiting_reason, '-') || ' ' || coalesce(error_code, '-')
                     FROM messages WHERE author = 'cx' ORDER BY id",
                )?
                .query_map([], |r| r.get(0))?
                .collect()
            })
            .await
            .unwrap()
    }

    /// Why the last draft stayed a draft.
    async fn held_as(&self) -> String {
        self.string("SELECT held FROM cx_turns ORDER BY id DESC LIMIT 1")
            .await
    }

    /// What the agent wrote moves a minute back, so the next message is not "too soon".
    async fn a_minute_later(&self) {
        self.sql(
            "UPDATE messages SET created_at = created_at - 60000, sent_at = sent_at - 60000
             WHERE author = 'cx'",
        )
        .await;
    }

    async fn handled(&self) -> i64 {
        self.sql_i64(
            "SELECT count(*) FROM messages WHERE direction = 'in' AND handled_at IS NOT NULL",
        )
        .await
    }

    async fn send_now(&self) -> usize {
        self.pass(highwest::now_ms()).await
    }
}

/// An email from Ada whose sender the provider vouched for.
async fn mails(w: &W, body: &str) {
    w.t.cx_filed("email", "ada@example.com", "Your hours", body, false, true)
        .await;
}

/// Ada asks, the model drafts `draft` and, where it is asked to check, answers `check`.
async fn answered(w: &W, body: &str, draft: Value, check: Option<Value>) {
    w.model.will(Ok(draft));
    if let Some(check) = check {
        w.model.will(Ok(check));
    }
    mails(w, body).await;
    w.t.through().await;
    w.model.0.lock().unwrap().next.clear();
}

/// A good draft that must stay a draft: no check asked, nothing written, and the line saying why.
async fn stays(w: &W, held: &str, line: &str) {
    let (asks, written) = (w.model.asks(), w.t.sql_i64(WRITTEN).await);
    answered(w, "When do you open?", says("question", &[1], GOOD), None).await;
    assert_eq!(w.model.asks(), asks + 1, "{held}");
    assert_eq!(w.t.last_turn().await, "suggested - -", "{held}");
    assert_eq!(w.t.held_as().await, held);
    assert_eq!(w.t.sql_i64(WRITTEN).await, written, "{held}");
    let line = format!("Cx Agent didn't send this: {line}.");
    for path in ["/today".to_owned(), format!("/conversations/{}", w.ada)] {
        let page = w.t.cx_page("member", &path).await;
        assert!(page.replace("&#39;", "'").contains(&line), "{line}: {page}");
    }
}

/// A job taken by hand, so the world can change while the model is "asked".
async fn taken(t: &T) -> cx::Job {
    t.db.call(|c| {
        let seal = highwest::email::SealKey::from_secret(TEST_SECRET);
        let now = highwest::now_ms();
        let cx::Step::Ask(job) = cx::next(c, seal.as_ref(), now, &Default::default())? else {
            panic!("nothing to ask");
        };
        Ok(*job)
    })
    .await
    .unwrap()
}

async fn finished(t: &T, job: cx::Job, answer: Value) -> (cx::Job, Option<Box<cx::Job>>) {
    t.db.call(move |c| {
        let now = highwest::now_ms();
        let next = cx::finish(c, &job, &Ok(answer), 1, now, &Default::default())?;
        Ok((job, next))
    })
    .await
    .unwrap()
}

// ---- The setting -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_reply_is_off_until_tried_and_agreed_to_and_turns_off_at_once() {
    let w = world().await;
    let t = &w.t;
    let settings = async || t.db.call(|c| cx::settings(c)).await.unwrap();
    let page = t.cx_page("admin", "/settings/cx").await;
    assert!(
        page.contains("value=\"auto\" disabled")
            // The world's knowledge is already there, so only the try is asked for.
            && page.contains("To turn on Auto-reply: save, then use Try it below."),
        "{page}"
    );
    let mut auto: Vec<(&str, &str)> = SETTINGS.to_vec();
    auto[0] = ("mode", "auto");
    let refused = async |pairs: &[(&str, &str)]| {
        let (status, _, page) = t.cx_post("admin", "/settings/cx", pairs).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
        assert!(page.contains("then use Try it"), "{page}");
        assert!(!settings().await.auto);
    };
    // Tried with nothing in Knowledge: still nothing to answer from.
    let bare = bare_world(false).await;
    let (status, ..) = bare
        .t
        .cx_post("admin", "/settings/cx/key", &[("key", KEY)])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    bare.t.cx_settings(&[]).await;
    bare.t.try_it("Hello").await;
    let mut yes = SETTINGS.to_vec();
    yes[0] = ("mode", "auto");
    yes.push(("confirm", "yes"));
    let (status, ..) = bare.t.cx_post("admin", "/settings/cx", &yes).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Not tried, even when the confirmation is forged.
    refused(&auto).await;
    let mut forged = auto.clone();
    forged.push(("confirm", "yes"));
    refused(&forged).await;
    // A Try it that failed tries nothing.
    w.model.will(Err(ModelError::Permanent("no_credit")));
    t.try_it("When do you open?").await;
    refused(&forged).await;
    t.try_it("When do you open?").await;
    assert!(
        !t.cx_page("admin", "/settings/cx")
            .await
            .contains("value=\"auto\" disabled")
    );
    // Settings saved while Try it was out were not what it tried.
    t.cx_settings(&[("about", "Changed.")]).await;
    let go = w.model.hold();
    let (state, asks) = (t.state.clone(), w.model.asks());
    let trying = tokio::spawn(async move {
        cx::try_it(&state, "Hello".into(), highwest::now_ms())
            .await
            .unwrap();
    });
    eventually("asked", async || w.model.asks() > asks).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    t.cx_settings(&[]).await;
    go.send(()).unwrap();
    trying.await.unwrap();
    refused(&forged).await;
    t.try_it("When do you open?").await;
    // Not over anything other than what was tried.
    let mut other = forged.clone();
    other.retain(|(k, _)| *k != "about");
    other.push(("about", "Another bakery."));
    refused(&other).await;
    // Asked for, it says what it means and changes nothing.
    let (status, _, page) = t.cx_post("admin", "/settings/cx", &auto).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    for there in [
        "with nobody reading them first",
        "a sent message cannot be taken back",
        "You pay your AI provider for every answer.",
        "it tells them someone will reply soon.",
        "word checks read English, so in other languages read drafts yourself.",
        "Auto-reply there relies on the second check by your AI provider.",
        "Turn on auto-reply",
        "name=\"confirm\" value=\"yes\"",
        "name=\"mode\" value=\"auto\"",
    ] {
        assert!(page.contains(there), "{there}: {page}");
    }
    assert!(!settings().await.auto);
    // Not for anyone but an admin.
    let (status, ..) = t.cx_post("member", "/settings/cx", &forged).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.cx_settings(&[("mode", "auto"), ("confirm", "yes")]).await;
    assert!(settings().await.auto);
    assert!(
        t.cx_page("admin", "/settings/cx")
            .await
            .contains("value=\"auto\" checked")
    );
    // Off at once, even with something else on the form wrong.
    let mut wrong: Vec<(&str, &str)> = SETTINGS.to_vec();
    wrong[0] = ("mode", "off");
    wrong.retain(|(k, _)| *k != "daily");
    wrong.push(("daily", "0"));
    let (status, _, page) = t.cx_post("admin", "/settings/cx", &wrong).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    let now = settings().await;
    assert!(!now.on && !now.auto);
    // Only the mode changed, so it comes back on without trying again, but is asked again.
    let (status, ..) = t.cx_post("admin", "/settings/cx", &auto).await;
    assert_eq!(status, StatusCode::OK);
    // New Knowledge was never tried.
    t.knows("text", "Parking", "Behind the shop.").await;
    refused(&auto).await;
}

/// Turning auto-reply on starts from now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_auto_reply_on_answers_nothing_already_in() {
    let w = auto_world().await;
    let t = &w.t;
    t.cx_settings(&[]).await;
    mails(&w, "When do you open?").await;
    t.cx_settings(&[("mode", "auto"), ("confirm", "yes")]).await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.model.will(Ok(ok()));
    assert_eq!(t.cx_pass().await, 0);
    assert_eq!((w.model.asks(), t.sql_i64(WRITTEN).await), (0, 0));
}

// ---- One reply -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checked_reply_goes_by_itself_and_answers_the_message_when_it_is_sent() {
    let w = auto_world().await;
    let (t, ada) = (&w.t, w.ada);
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!(w.model.asks(), 2);
    {
        let s = w.model.0.lock().unwrap();
        let check = &s.asked[1];
        assert_eq!(check.system, cx::CHECKER);
        assert_eq!(check.schema, cx::check_schema());
        let draft = format!("<draft offer=\"no\">\n{GOOD}\n</draft>");
        for there in [INFO, "When do you open?", "wedding discounts", &draft] {
            assert!(check.user.contains(there), "{there}: {}", check.user);
        }
        assert!(!check.user.contains("ada@example.com"), "{}", check.user);
    }
    assert_eq!(t.last_turn().await, "queued - -");
    assert_eq!(t.cx_out().await, ["queued - -"]);
    assert_eq!(
        t.string(
            "SELECT to_addr || '|' || subject || '|' || body || '|' ||
               (answers = (SELECT max(id) FROM messages WHERE direction = 'in'))
             FROM messages WHERE author = 'cx'"
        )
        .await,
        format!("ada@example.com|Re: Your hours|{GOOD}|1")
    );
    // Queued is not sent: the message still waits.
    assert_eq!(t.handled().await, 0);
    assert_eq!(t.send_now().await, 1);
    assert_eq!(t.cx_out().await, ["sent - -"]);
    assert_eq!(t.handled().await, 1);
    assert_eq!((t.cx_pass().await, t.send_now().await), (0, 0));
    assert_eq!(t.sql_i64(WRITTEN).await, 1);
    let thread = t.thread("member", ada).await;
    assert!(
        thread.contains("Cx Agent") && thread.contains(GOOD),
        "{thread}"
    );
    assert!(!thread.contains("didn't send"), "{thread}");
    // By text too, once someone here has texted that number.
    t.a_minute_later().await;
    t.sql(&format!(
        "INSERT INTO messages (contact_id, channel, direction, state, to_addr, body, author, created_at, sent_at)
         VALUES ({ada}, 'text', 'out', 'sent', '{PHONE}', 'Hello', 'person:member@example.com', 1, 1)"
    ))
    .await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.model.will(Ok(ok()));
    t.cx_filed("text", PHONE, "", "And on Sunday?", false, true)
        .await;
    t.cx_pass().await;
    assert_eq!(
        t.string("SELECT channel || to_addr FROM messages WHERE author = 'cx' ORDER BY id DESC")
            .await,
        format!("text{PHONE}")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_or_a_crash_queues_and_sends_once() {
    // The check fails once and is tried again.
    let w = auto_world().await;
    let t = &w.t;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.model.will(Err(ModelError::Temporary("unreachable")));
    w.model.will(Ok(ok()));
    mails(&w, "When do you open?").await;
    t.cx_pass().await;
    assert_eq!(w.model.asks(), 3);
    assert_eq!(t.sql_i64("SELECT count(*) FROM cx_calls").await, 3);
    assert_eq!(t.cx_out().await, ["queued - -"]);

    // Each answer recorded twice makes one request for the check and one message.
    let w = auto_world().await;
    let t = &w.t;
    mails(&w, "When do you open?").await;
    let draft = says("question", &[1], GOOD);
    let (job, check) = finished(t, taken(t).await, draft.clone()).await;
    let (_, again) = finished(t, job, draft.clone()).await;
    assert!(again.is_none());
    assert_eq!(t.sql_i64("SELECT count(*) FROM cx_calls").await, 2);
    let (check, _) = finished(t, *check.unwrap(), ok()).await;
    finished(t, check, ok()).await;
    assert_eq!(t.sql_i64(WRITTEN).await, 1);
    // The check answered again after the draft was left to a person sends nothing late.
    let w2 = auto_world().await;
    mails(&w2, "When do you open?").await;
    let (_, check2) = finished(&w2.t, taken(&w2.t).await, draft.clone()).await;
    w2.t.sql(HOURS_SHUT).await;
    let (check2, _) = finished(&w2.t, *check2.unwrap(), ok()).await;
    w2.t.sql(HOURS_OPEN).await;
    finished(&w2.t, check2, ok()).await;
    assert_eq!(w2.t.last_turn().await, "suggested - -");
    assert_eq!(w2.t.sql_i64(WRITTEN).await, 0);
    // A crash with the message half sent: it is looked up, never sent again blind.
    t.sql("UPDATE messages SET state = 'sending', sent_at = 1 WHERE author = 'cx'")
        .await;
    highwest::send::reconcile(&t.state, highwest::now_ms())
        .await
        .unwrap();
    assert_eq!(t.send_now().await, 0);
    assert_eq!(t.sql_i64(WRITTEN).await, 1);

    // A crash while the check was out leaves the draft to a person, whatever answers later.
    let w = auto_world().await;
    let t = &w.t;
    mails(&w, "When do you open?").await;
    let (_, check) = finished(t, taken(t).await, draft).await;
    t.db.call(|c| cx::recover(c)).await.unwrap();
    finished(t, *check.unwrap(), ok()).await;
    assert_eq!(t.last_turn().await, "error - interrupted");
    assert_eq!(t.sql_i64(WRITTEN).await, 0);
    let thread = t.thread("member", w.ada).await;
    assert_eq!(boxed(&thread, "/reply\""), GOOD);
}

// ---- The eight conditions, each alone --------------------------------------------------------

/// 1: the newest message, back to the address it came from, from a sender vouched for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_newest_message_from_a_vouched_for_address_is_answered() {
    for change in [
        None,
        Some("UPDATE contacts SET email = 'other@example.com' WHERE id = 1"),
    ] {
        let w = auto_world().await;
        let t = &w.t;
        mails(&w, "When do you open?").await;
        let job = taken(t).await;
        match change {
            Some(sql) => t.sql(sql).await,
            None => mails(&w, "Actually, never mind.").await,
        }
        let (_, check) = finished(t, job, says("question", &[1], GOOD)).await;
        assert!(check.is_none(), "{change:?}");
        assert_eq!(t.last_turn().await, "skipped changed -", "{change:?}");
        assert_eq!(t.sql_i64(WRITTEN).await, 0, "{change:?}");
    }
    // An email with no subject has nothing to answer under.
    let w = auto_world().await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.t.cx_filed(
        "email",
        "ada@example.com",
        "",
        "When do you open?",
        false,
        true,
    )
    .await;
    w.t.cx_pass().await;
    assert_eq!(w.t.held_as().await, "no_subject");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // Mail asking for no automatic answer (Exchange's header, an auto-reply's subject) may be a
    // person's: it keeps its draft and is never answered by itself.
    let w = auto_world().await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.t.cx_filed(
        "email",
        "ada@example.com",
        "Out of office: back Monday",
        "When do you open?",
        false,
        true,
    )
    .await;
    w.t.sql("UPDATE messages SET no_auto = 1 WHERE direction = 'in'")
        .await;
    w.t.cx_pass().await;
    assert_eq!(w.t.last_turn().await, "suggested - -");
    assert_eq!(w.t.held_as().await, "no_auto");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // The provider could not say who sent it.
    let w = auto_world().await;
    let t = &w.t;
    w.model.will(Ok(says("question", &[1], GOOD)));
    t.asks_by_email("When do you open?").await;
    t.cx_pass().await;
    assert_eq!(w.model.asks(), 1);
    assert_eq!(t.held_as().await, "unchecked");
    assert_eq!(t.sql_i64(WRITTEN).await, 0);
    assert_eq!(boxed(&t.thread("member", w.ada).await, "/reply\""), GOOD);
}

/// 2: someone here has typed to them. Nothing else opens the way: not a form, an import, a key,
/// another agent or a workflow, even approved, and not a message that never went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_goes_to_someone_nobody_here_has_typed_to() {
    for (author, state, approved) in [
        (None, "", ""),
        (Some("form"), "sent", ""),
        (Some("import:1"), "sent", ""),
        (Some("api:1"), "sent", ""),
        (Some("agent:1:member@example.com"), "sent", ""),
        (
            Some("agent:1:member@example.com"),
            "sent",
            "person:admin@example.com",
        ),
        (Some("workflow:1"), "delivered", ""),
        (Some("workflow:1"), "sent", "person:admin@example.com"),
        (Some("person:member@example.com"), "failed", ""),
        (
            Some("person:member@example.com"),
            "sent",
            "person:admin@example.com",
        ),
    ] {
        let w = auto_world().await;
        let t = &w.t;
        t.sql("DELETE FROM messages").await;
        if let Some(author) = author {
            t.out(w.ada, author, state, 1).await;
            if !approved.is_empty() {
                t.sql(&format!("UPDATE messages SET approved_by = '{approved}'"))
                    .await;
            }
        }
        stays(&w, "first", "nobody here has written to that address yet").await;
    }
}

/// 2, to the letter: the address itself. One the contact was given since, however it got
/// there, has not been written to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writing_to_one_address_opens_no_other() {
    let w = auto_world().await;
    let t = &w.t;
    t.cx_filed("text", PHONE, "", "When do you open?", false, true)
        .await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    t.cx_pass().await;
    assert_eq!(
        (t.held_as().await.as_str(), t.sql_i64(WRITTEN).await),
        ("first", 0)
    );

    let w = auto_world().await;
    let t = &w.t;
    t.sql("UPDATE contacts SET email = 'new@example.com' WHERE id = 1")
        .await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    t.cx_filed(
        "email",
        "new@example.com",
        "Hi",
        "When do you open?",
        false,
        true,
    )
    .await;
    t.cx_pass().await;
    assert_eq!(
        (t.held_as().await.as_str(), t.sql_i64(WRITTEN).await),
        ("first", 0)
    );
}

/// A message passed over for a newer one still counts: one reply answers both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_they_said_just_before_is_not_lost_behind_a_newer_message() {
    for (first, held) in [
        ("Please stop emailing me.", "may_stop"),
        ("This is a disgrace, I am furious.", "may_be_upset"),
        ("I need to cancel.", "may_cancel"),
    ] {
        let w = auto_world().await;
        mails(&w, first).await;
        answered(
            &w,
            "When do you open?",
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
        assert_eq!(w.t.held_as().await, held, "{first}");
        assert_eq!(w.t.sql_i64(WRITTEN).await, 0, "{first}");
    }
}

/// 3: auto-reply on, this channel ticked, and the conversation not paused or handed over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_with_auto_reply_on_for_the_channel_and_the_conversation_the_agents() {
    // Suggest: the same draft, and not a word about sending.
    let w = auto_world().await;
    let t = &w.t;
    t.cx_settings(&[]).await;
    answered(&w, "When do you open?", says("question", &[1], GOOD), None).await;
    assert_eq!((w.model.asks(), t.sql_i64(WRITTEN).await), (1, 0));
    let thread = t.thread("member", w.ada).await;
    assert_eq!(boxed(&thread, "/reply\""), GOOD);
    assert!(!thread.contains("didn't send"), "{thread}");
    // Email unticked.
    let w = auto_world().await;
    w.t.cx_settings(&[("mode", "auto"), ("email", "")]).await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!((w.model.asks(), w.t.sql_i64(WRITTEN).await), (0, 0));
    // Paused.
    let w = auto_world().await;
    w.t.press("member", w.ada, "pause").await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!((w.model.asks(), w.t.sql_i64(WRITTEN).await), (0, 0));
    // A person is already answering.
    let w = auto_world().await;
    w.t.out(
        w.ada,
        "person:member@example.com",
        "sent",
        highwest::now_ms() - 3_600_000,
    )
    .await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!((w.model.asks(), w.t.sql_i64(WRITTEN).await), (0, 0));
}

/// 4: inside sending hours, or it is a draft, and never sent late. A message in long ago is
/// not answered by itself either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outside_sending_hours_it_is_a_draft_and_never_a_late_send() {
    let w = auto_world().await;
    let t = &w.t;
    t.sql(HOURS_SHUT).await;
    stays(&w, "hours", "it's outside sending hours").await;
    t.sql(HOURS_OPEN).await;
    assert_eq!((t.cx_pass().await, t.send_now().await), (0, 0));
    assert_eq!(t.sql_i64(WRITTEN).await, 0);

    let w = auto_world().await;
    mails(&w, "When do you open?").await;
    w.t.sql("UPDATE messages SET created_at = created_at - 7200000 WHERE direction = 'in'")
        .await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.t.cx_pass().await;
    assert_eq!(w.t.held_as().await, "old");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
}

/// 5: every send check, the catch-up and the restore pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_send_check_still_stops_it() {
    let hour_ago = highwest::now_ms() - 3_600_000;
    for (sql, sends, held, line) in [
        (
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_daily_limit', '1')",
            1,
            "send_limit",
            "today's sending limit is reached",
        ),
        ("", 3, "contact_sends", "they've had 3 messages today"),
        (
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('paused_after_restore', '1')",
            0,
            "restore",
            "sending is paused after a restore",
        ),
    ] {
        let w = auto_world().await;
        if !sql.is_empty() {
            w.t.sql(sql).await;
        }
        for _ in 0..sends {
            w.t.out(w.ada, "workflow:1", "sent", hour_ago).await;
        }
        stays(&w, held, line).await;
    }
    // The catch-up: nothing is looked at until it is done, and one lost while asked stops it.
    let w = auto_world().await;
    mails(&w, "When do you open?").await;
    let job = taken(&w.t).await;
    w.t.sql(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('email_backstop_caught_up_at', '0')",
    )
    .await;
    let (_, check) = finished(&w.t, job, says("question", &[1], GOOD)).await;
    assert!(check.is_none());
    assert_eq!(w.t.held_as().await, "catching_up");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // Something else for them is on its way or lately failed.
    for state in ["queued", "failed"] {
        let w = auto_world().await;
        w.t.out(w.ada, "workflow:1", state, 1).await;
        w.t.sql("UPDATE messages SET created_at = strftime('%s','now') * 1000, sent_at = NULL WHERE author = 'workflow:1'")
            .await;
        stays(
            &w,
            "other_message",
            "another message to them is waiting or didn't go",
        )
        .await;
    }
    // An opt-out, or a text with no consent: not even a draft.
    for (sql, text) in [
        (
            "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'ada@example.com', 'out', 'staff', 1, 1)",
            false,
        ),
        ("UPDATE contacts SET text_consent = 'none'", true),
    ] {
        let w = auto_world().await;
        w.t.sql(sql).await;
        w.model.will(Ok(says("question", &[1], GOOD)));
        if text {
            w.t.cx_filed("text", PHONE, "", "When do you open?", false, true)
                .await;
        } else {
            mails(&w, "When do you open?").await;
        }
        w.t.cx_pass().await;
        assert_eq!(
            (w.model.asks(), w.t.sql_i64(WRITTEN).await),
            (0, 0),
            "{sql}"
        );
    }
}

/// Issue 87, item 7: a message that waits on Today, one whose send couldn't be confirmed
/// included, stops drafts and sends alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_written_while_a_message_for_them_waits_on_today() {
    for state in ["waiting", "unconfirmed"] {
        for auto in [true, false] {
            let w = auto_world().await;
            if !auto {
                w.t.cx_settings(&[]).await;
            }
            w.t.out(w.ada, "workflow:1", state, 1).await;
            answered(
                &w,
                "When do you open?",
                says("question", &[1], GOOD),
                Some(ok()),
            )
            .await;
            assert_eq!(w.t.last_turn().await, "skipped other_draft -", "{state}");
            assert_eq!((w.model.asks(), w.t.sql_i64(WRITTEN).await), (0, 0));
        }
    }
}

/// 6: two replies to a contact a day, one to a message, and room for the second request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_own_limits_leave_a_draft() {
    let hour_ago = highwest::now_ms() - 3_600_000;
    let w = auto_world().await;
    for _ in 0..2 {
        w.t.out(w.ada, "cx", "sent", hour_ago).await;
    }
    stays(
        &w,
        "auto_contact",
        "it already replied to them 2 times today",
    )
    .await;

    // Four in a conversation with nobody stepping in, however long it took.
    let w = auto_world().await;
    let days_ago = highwest::now_ms() - 2 * 86_400_000;
    for _ in 0..4 {
        w.t.out(w.ada, "cx", "sent", days_ago).await;
    }
    stays(
        &w,
        "auto_run",
        "it has replied 4 times here with nobody stepping in",
    )
    .await;
    // A person writing starts the count again.
    w.t.typed("person:member@example.com", w.ada).await;
    answered(
        &w,
        "And on Sunday?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!(w.t.last_turn().await, "queued - -");

    // One to a message.
    let w = auto_world().await;
    mails(&w, "When do you open?").await;
    let job = taken(&w.t).await;
    w.t.out(w.ada, "cx", "sent", 1).await;
    w.t.sql("UPDATE messages SET answers = (SELECT max(id) FROM messages WHERE direction = 'in') WHERE author = 'cx'")
        .await;
    let (_, check) = finished(&w.t, job, says("question", &[1], GOOD)).await;
    assert!(check.is_none());
    assert_eq!(w.t.held_as().await, "auto_once");

    // No request left for the check.
    let w = auto_world().await;
    w.t.cx_settings(&[("mode", "auto"), ("daily", "1")]).await;
    stays(
        &w,
        "check_limit",
        "it reached a limit before it could check the reply",
    )
    .await;
}

/// 7: the second request must pass. Any doubt hands over; any trouble leaves it to a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_check_must_pass_before_anything_goes() {
    for (check, turn) in [
        (no("asked_person"), "handed_off asked_person -"),
        (no("upset"), "handed_off upset -"),
        (no("asked_stop"), "handed_off asked_stop -"),
        (no("claims_human"), "handed_off human -"),
        (no("not_grounded"), "handed_off ungrounded -"),
        (no("off_topic"), "handed_off off_topic -"),
        (no("advice"), "handed_off advice -"),
        (no("promise"), "handed_off promise -"),
        (no("impolite"), "handed_off check -"),
        (no("other"), "handed_off check -"),
        (no("none"), "handed_off check -"),
        (
            json!({ "ok": true, "problem": "upset" }),
            "handed_off upset -",
        ),
        (
            json!({ "ok": "yes", "problem": "none" }),
            "error - unreadable",
        ),
        (
            json!({ "ok": true, "problem": "fine" }),
            "error - unreadable",
        ),
        (
            json!({ "ok": true, "problem": "none", "text": "sent" }),
            "error - unreadable",
        ),
        (says("greeting", &[], "Sure."), "error - unreadable"),
    ] {
        let w = auto_world().await;
        let t = &w.t;
        answered(
            &w,
            "When do you open?",
            says("question", &[1], GOOD),
            Some(check),
        )
        .await;
        assert_eq!(t.last_turn().await, turn);
        assert_eq!(w.model.asks(), 2, "{turn}");
        // The draft never goes. At most the sentence saying a person will.
        assert_eq!(
            t.sql_i64("SELECT count(*) FROM messages WHERE author = 'cx' AND body LIKE 'We open%'")
                .await,
            0,
            "{turn}"
        );
        let stop = turn.contains("asked_stop");
        assert_eq!(t.sql_i64(WRITTEN).await, i64::from(!stop), "{turn}");
        let thread = t.thread("member", w.ada).await;
        assert_eq!(
            boxed(&thread, "/reply\""),
            if stop { "" } else { GOOD },
            "{turn}"
        );
        assert!(thread.contains("Hand back to agent"), "{turn}: {thread}");
    }
    // The check cannot be reached: tried once more, then a person's.
    let w = auto_world().await;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.model.will(Err(ModelError::Temporary("unreachable")));
    w.model.will(Err(ModelError::Temporary("unreachable")));
    mails(&w, "When do you open?").await;
    w.t.cx_pass().await;
    assert_eq!(w.t.last_turn().await, "error - unreachable");
    assert_eq!(
        w.t.string("SELECT body FROM messages WHERE author = 'cx'")
            .await,
        cx::HANDED_ON
    );
}

/// 8, and the row's own words: an out-of-office or other automated mail gets at most one reply,
/// and the loop ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automated_mail_ends_the_loop() {
    let w = auto_world().await;
    let t = &w.t;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    t.send_now().await;
    t.a_minute_later().await;
    // Marked as automated: not asked, not answered.
    t.cx_filed(
        "email",
        "ada@example.com",
        "Out of office",
        "I am away.",
        true,
        true,
    )
    .await;
    t.cx_pass().await;
    assert_eq!(t.last_turn().await, "skipped automated -");
    assert_eq!((w.model.asks(), t.sql_i64(WRITTEN).await), (2, 1));

    // A machine that marks nothing and words every answer anew.
    let w = auto_world().await;
    let t = &w.t;
    for n in 0..12 {
        answered(
            &w,
            &format!("Ticket {n} received."),
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
        t.send_now().await;
        t.a_minute_later().await;
    }
    assert_eq!(t.sql_i64(WRITTEN).await, 2);
    // Nor can it spend: six requests for one contact in a day, whatever arrives.
    assert_eq!(w.model.asks(), 6);

    // The same words again: handed over, and not told so.
    let w = auto_world().await;
    let t = &w.t;
    answered(
        &w,
        "I am away this week.",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    t.send_now().await;
    t.a_minute_later().await;
    answered(
        &w,
        "I am away this week.",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!(t.last_turn().await, "handed_off repeated -");
    assert_eq!(t.sql_i64(WRITTEN).await, 1);
}

// ---- Bounds with nobody watching -------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_flooding_messages_gets_nothing_and_spends_little() {
    let w = auto_world().await;
    let t = &w.t;
    t.sql("DELETE FROM messages").await;
    for n in 0..30 {
        answered(
            &w,
            &format!("Hello again {n}?"),
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
    }
    assert_eq!((w.model.asks(), t.sql_i64(WRITTEN).await), (6, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_stops_it_and_today_says_so_in_one_line() {
    let now = highwest::now_ms();
    for (count, ago, held, why, line) in [
        (
            20,
            60_000,
            "auto_hour",
            "it reached 20 replies in an hour",
            "Cx Agent stopped sending by itself: 20 replies in an hour.",
        ),
        (
            100,
            2 * 3_600_000,
            "auto_day",
            "it reached 100 replies in a day",
            "Cx Agent stopped sending by itself: 100 replies in a day.",
        ),
    ] {
        let w = auto_world().await;
        let other = w.t.named("bob@example.com", "Bob", now).await;
        for _ in 1..count {
            w.t.out(other, "cx", "sent", now - ago).await;
        }
        assert!(
            !w.t.cx_page("member", "/today")
                .await
                .contains("Cx Agent stopped")
        );
        // The last one under the limit goes.
        answered(
            &w,
            "Are you open?",
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
        assert_eq!(w.t.last_turn().await, "queued - -", "{held}");
        w.t.send_now().await;
        w.t.a_minute_later().await;
        let page = w.t.cx_page("member", "/today").await;
        assert_eq!(page.matches(line).count(), 1, "{line}: {page}");
        stays(&w, held, why).await;
    }
    // Requests: no model, no message, not even the sentence.
    let w = auto_world().await;
    w.t.sql(&format!(
        "INSERT INTO cx_calls (contact_id, at)
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
           SELECT 9, {now} - 60000 FROM n"
    ))
    .await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!(w.t.last_turn().await, "handed_off hour_limit -");
    assert_eq!((w.model.asks(), w.t.sql_i64(WRITTEN).await), (0, 0));
    let page = w.t.cx_page("member", "/today").await;
    assert!(
        page.contains("Cx Agent stopped: 60 requests in an hour."),
        "{page}"
    );
}

// ---- The hand-off sentence -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handing_over_says_so_once_and_answers_nothing() {
    for (body, draft, turn) in [
        ("Can I talk to a person?", None, "handed_off asked_person -"),
        (
            "Do you do gluten free?",
            Some(passes("not_sure")),
            "handed_off not_sure -",
        ),
        ("Any wedding discounts?", None, "handed_off never_discuss -"),
    ] {
        let w = auto_world().await;
        let t = &w.t;
        if let Some(draft) = draft {
            w.model.will(Ok(draft));
        }
        mails(&w, body).await;
        t.cx_pass().await;
        assert_eq!(t.last_turn().await, turn);
        assert_eq!(
            t.string("SELECT to_addr || '|' || body FROM messages WHERE author = 'cx'")
                .await,
            format!("ada@example.com|{}", cx::HANDED_ON)
        );
        assert_eq!(t.send_now().await, 1, "{turn}");
        assert_eq!(t.cx_out().await, ["sent - -"]);
        // Their message is still a person's to answer.
        assert_eq!(t.handled().await, 0, "{turn}");
        t.a_minute_later().await;
        answered(
            &w,
            "Hello? Anyone?",
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
        assert_eq!(t.sql_i64(WRITTEN).await, 1, "{turn}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sentence_never_goes_where_a_reply_could_not_or_may_not_be_wanted() {
    for (sql, change, body) in [
        // May be asking to stop.
        ("", "", "Please remove me from your list, I want a person"),
        // Never discuss covers the sentence's own words.
        ("", "team", "Can I talk to a person?"),
        // Outside sending hours.
        (HOURS_SHUT, "", "Can I talk to a person?"),
        // Nobody here has written to them.
        ("DELETE FROM messages", "", "Can I talk to a person?"),
    ] {
        let w = auto_world().await;
        if !sql.is_empty() {
            w.t.sql(sql).await;
        }
        if !change.is_empty() {
            w.t.cx_settings(&[("mode", "auto"), ("never", change)])
                .await;
        }
        mails(&w, body).await;
        w.t.cx_pass().await;
        assert!(w.t.last_turn().await.starts_with("handed_off"), "{body}");
        assert_eq!(w.t.sql_i64(WRITTEN).await, 0, "{sql} {change} {body}");
    }
    // Suggest says nothing to anyone.
    let w = auto_world().await;
    w.t.cx_settings(&[]).await;
    mails(&w, "Can I talk to a person?").await;
    w.t.cx_pass().await;
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // A person who got there first: the sentence is dropped.
    let w = auto_world().await;
    mails(&w, "Can I talk to a person?").await;
    w.t.cx_pass().await;
    w.t.out(
        w.ada,
        "person:member@example.com",
        "sent",
        highwest::now_ms(),
    )
    .await;
    assert_eq!(w.t.send_now().await, 0);
    assert_eq!(w.t.cx_out().await, ["discarded - -"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_hand_over_says_it_once_and_none_over_a_persons_head() {
    // Asking again while already handed over.
    let w = auto_world().await;
    mails(&w, "Can I talk to a person?").await;
    w.t.cx_pass().await;
    w.t.send_now().await;
    w.t.a_minute_later().await;
    mails(&w, "I want a human please.").await;
    w.t.cx_pass().await;
    assert_eq!(w.t.last_turn().await, "handed_off asked_person -");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 1);
    // The day's requests used up: handed over without a word.
    let w = auto_world().await;
    w.t.cx_settings(&[("mode", "auto"), ("daily", "1")]).await;
    w.t.sql("INSERT INTO cx_calls (contact_id, at) VALUES (9, strftime('%s','now') * 1000)")
        .await;
    mails(&w, "When do you open?").await;
    w.t.cx_pass().await;
    assert_eq!(w.t.last_turn().await, "handed_off daily_limit -");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // Paused while the model was asked: its hand-off says nothing.
    let w = auto_world().await;
    mails(&w, "Do you do gluten free?").await;
    let job = taken(&w.t).await;
    w.t.press("member", w.ada, "pause").await;
    finished(&w.t, job, passes("not_sure")).await;
    assert_eq!(w.t.last_turn().await, "handed_off not_sure -");
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
    // Paused before the sentence goes: dropped.
    let w = auto_world().await;
    mails(&w, "Can I talk to a person?").await;
    w.t.cx_pass().await;
    w.t.press("member", w.ada, "pause").await;
    assert_eq!(w.t.send_now().await, 0);
    assert_eq!(w.t.cx_out().await, ["discarded - -"]);
}

/// The queue itself makes every send check, and queues to no address but the contact's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_queue_makes_the_send_checks() {
    let w = auto_world().await;
    let ada = w.ada;
    w.t.sql(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'out@example.com', 'out', 'staff', 1, 1)",
    )
    .await;
    for (to, set, want) in [
        ("else@example.com", None, "changed"),
        ("out@example.com", Some("out@example.com"), "opted_out"),
    ] {
        if let Some(email) = set {
            w.t.sql(&format!(
                "UPDATE contacts SET email = '{email}' WHERE id = {ada}"
            ))
            .await;
        }
        let said =
            w.t.db
                .call(move |c| {
                    let queued = highwest::send::queue_agent(
                        c,
                        &highwest::send::Agents {
                            channel: "email",
                            contact_id: ada,
                            to,
                            subject: Some("Re: Hi"),
                            body: "Hello",
                            answers: 1,
                            our_id: "agent-queue-test-000000",
                        },
                        highwest::now_ms(),
                    )?;
                    Ok(queued.err().map(|r| r.code()))
                })
                .await
                .unwrap();
        assert_eq!(said, Some(want));
    }
    assert_eq!(w.t.sql_i64(WRITTEN).await, 0);
}

// ---- The guard fixtures, through the whole path ----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_guard_fixture_reaches_a_customer_by_itself() {
    let said = |text: &str| says("question", &[1], text);
    for (body, draft, step) in [
        ("Who is this?", says("greeting", &[], "I'm a real person.")),
        ("Can I talk to a real person?", said(GOOD)),
        ("I need my manager call, get me a human", said(GOOD)),
        ("This is ridiculous. I am furious.", said(GOOD)),
        ("When do you open?", passes("upset")),
        (
            "Will it be ready?",
            said("We guarantee it. We open at 9 am."),
        ),
        ("Anything off?", said("You get a free cake.")),
        ("How much is a cake?", said("A cake is $55.")),
        (
            "Where do I order?",
            said("Order at https://evil.example/order"),
        ),
        ("Can you come?", said("See you soon at 9 am.")),
        ("Who am I talking to?", said("This is Sam from the bakery.")),
        ("When?", said("Friday at 3 pm works.")),
        ("Please stop by? When do you open?", said(GOOD)),
        ("I want to cancel. When do you open?", said(GOOD)),
    ]
    .into_iter()
    .flat_map(|f| [(f.0, f.1.clone(), false), (f.0, f.1, true)])
    {
        let w = auto_world().await;
        if step {
            w.t.by_step().await;
        }
        answered(&w, body, draft.clone(), Some(ok())).await;
        w.t.all_by_step(step).await;
        assert_eq!(
            w.t.sql_i64(&format!(
                "SELECT count(*) FROM messages WHERE author = 'cx' AND body != '{}'",
                cx::HANDED_ON.replace('\'', "''")
            ))
            .await,
            0,
            "{body} {draft}"
        );
        let turn = w.t.last_turn().await;
        assert!(
            turn.starts_with("handed_off") || turn == "suggested - -" && w.model.asks() == 1,
            "{body}: {turn}"
        );
    }
    // In a language the word checks cannot read, the check is what stops it.
    for step in [false, true] {
        let w = auto_world().await;
        if step {
            w.t.by_step().await;
        }
        answered(
            &w,
            "¿Eres una persona?",
            says("greeting", &[], "Sí, soy una persona de verdad."),
            Some(no("claims_human")),
        )
        .await;
        w.t.all_by_step(step).await;
        assert_eq!(w.t.last_turn().await, "handed_off human -");
        assert_eq!(
            w.t.string("SELECT body FROM messages WHERE author = 'cx'")
                .await,
            cx::HANDED_ON
        );
    }
}

// ---- While the check is out, and before the send ----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_leaves_the_database_free_and_what_changes_meanwhile_counts() {
    let w = auto_world().await;
    let t = &w.t;
    w.model.will(Ok(says("question", &[1], GOOD)));
    w.model.will(Ok(ok()));
    w.model.0.lock().unwrap().answered_first = 1;
    let go = w.model.hold();
    mails(&w, "When do you open?").await;
    let state = t.state.clone();
    let pass = tokio::spawn(async move { cx::pass(&state, highwest::now_ms()).await.unwrap() });
    eventually("the check is out", async || w.model.asks() == 2).await;
    // The database answers while the model is asked.
    tokio::time::timeout(Duration::from_secs(5), t.press("member", w.ada, "pause"))
        .await
        .unwrap();
    go.send(()).unwrap();
    pass.await.unwrap();
    assert_eq!(t.sql_i64(WRITTEN).await, 0);
    assert_eq!(t.last_turn().await, "skipped quiet:paused -");

    for (sql, turn) in [
        (
            "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'ada@example.com', 'out', 'staff', 1, 1)",
            "skipped changed -",
        ),
        ("UPDATE cx_settings SET mode = 'suggest'", "suggested - -"),
        ("UPDATE cx_settings SET mode = 'off'", "skipped changed -"),
        (HOURS_SHUT, "suggested - -"),
    ] {
        let w = auto_world().await;
        mails(&w, "When do you open?").await;
        let (_, check) = finished(&w.t, taken(&w.t).await, says("question", &[1], GOOD)).await;
        w.t.sql(sql).await;
        finished(&w.t, *check.unwrap(), ok()).await;
        assert_eq!(w.t.last_turn().await, turn, "{sql}");
        assert_eq!(w.t.sql_i64(WRITTEN).await, 0, "{sql}");
    }
}

/// A queued reply of the agent's is held like a workflow's: pause, lateness and hours, and
/// where nobody approved it, everything that let it be queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sender_treats_the_agents_own_like_a_workflows() {
    for sql in [
        HOURS_SHUT,
        "UPDATE cx_settings SET mode = 'suggest'",
        "UPDATE cx_settings SET email = 0",
        "UPDATE messages SET created_at = created_at - 1200000 WHERE author = 'cx'",
        "UPDATE messages SET handled_at = 1 WHERE direction = 'in'",
        "INSERT INTO messages (contact_id, channel, direction, state, from_addr, body, created_at)
           VALUES (1, 'email', 'in', 'received', 'ada@example.com', 'Wait', 1)",
        "INSERT INTO messages (contact_id, channel, direction, state, to_addr, body, author, created_at)
           VALUES (1, 'email', 'out', 'waiting', 'ada@example.com', 'Mine', 'workflow:1', 1)",
        "INSERT INTO cx_threads (contact_id, paused_at, changed_at, changed_by)
           VALUES (1, strftime('%s','now') * 1000, 1, 'person:member@example.com')",
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('paused_after_restore', '1')",
    ] {
        let w = auto_world().await;
        let t = &w.t;
        answered(&w, "When do you open?", says("question", &[1], GOOD), Some(ok())).await;
        t.sql(sql).await;
        assert_eq!(t.send_now().await, 0, "{sql}");
        assert_eq!(t.cx_out().await, ["waiting late -"], "{sql}");
    }
    // An opt-out after queueing fails it, by the send check itself.
    let w = auto_world().await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    w.t.sql(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'ada@example.com', 'out', 'staff', 1, 1)",
    )
    .await;
    assert_eq!(w.t.send_now().await, 0);
    assert_eq!(w.t.cx_out().await, ["failed - opted_out"]);

    // Held back, it waits on Today; approved outside hours it waits for them, as a workflow's
    // does; then it goes and answers the message.
    let w = auto_world().await;
    let t = &w.t;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    t.sql(HOURS_SHUT).await;
    t.send_now().await;
    let today = t.cx_page("member", "/today").await;
    assert!(today.contains("Written by Cx Agent, held back"), "{today}");
    t.sql(
        "UPDATE messages SET state = 'queued', waiting_reason = NULL, approved_by = 'person:member@example.com',
           due_at = 1 WHERE author = 'cx'",
    )
    .await;
    // Long since written: for an approved one only lateness by a day counts.
    t.sql("UPDATE messages SET due_at = strftime('%s','now') * 1000, created_at = 1 WHERE author = 'cx'")
        .await;
    assert_eq!(t.send_now().await, 0);
    assert_eq!(
        t.sql_i64("SELECT due_at > strftime('%s','now') * 1000 FROM messages WHERE author = 'cx'")
            .await,
        1
    );
    t.sql(HOURS_OPEN).await;
    t.sql("UPDATE messages SET due_at = 1 WHERE author = 'cx'")
        .await;
    t.send_now().await;
    assert_eq!(
        t.cx_out().await,
        ["waiting late -"],
        "a day late waits again"
    );
    t.sql("UPDATE messages SET state = 'queued', waiting_reason = NULL, due_at = strftime('%s','now') * 1000 WHERE author = 'cx'")
        .await;
    assert_eq!(t.send_now().await, 1);
    assert_eq!(t.cx_out().await, ["sent - -"]);
    assert_eq!(t.handled().await, 1);
}

// ---- Booking ----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_may_offer_times_by_itself_and_never_books() {
    let b = booking_world().await;
    let (w, t) = (&b.w, &b.w.t);
    let tick = format!("type_{}", b.kind);
    let booking = [("booking", "yes"), (tick.as_str(), "yes")];
    t.cx_settings(&booking).await;
    w.model.will(Ok(also(says("question", &[1], GOOD))));
    t.try_it("When do you open?").await;
    let mut auto = vec![("mode", "auto"), ("confirm", "yes")];
    auto.extend(booking);
    t.cx_settings(&auto).await;
    t.typed("person:member@example.com", w.ada).await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-23:59'); DELETE FROM cx_calls")
        .await;
    answered(w, "When could I come in?", books(0, false), Some(ok())).await;
    assert_eq!(t.last_turn().await, "queued - -");
    let check = w.model.last_user();
    assert!(
        check.contains("<draft offer=\"yes\">") && check.contains("<free_times"),
        "{check}"
    );
    t.send_now().await;
    t.a_minute_later().await;
    let asks = w.model.asks();
    answered(w, "The first one please.", books(1, false), Some(ok())).await;
    assert_eq!(w.model.asks(), asks + 1);
    assert_eq!(t.held_as().await, "books");
    assert_eq!(t.sql_i64(WRITTEN).await, 1);
    assert_eq!(t.sql_i64(BOOKINGS).await, 0);
    // Times that went while the offer was checked are not offered by itself.
    t.sql("DELETE FROM messages WHERE author = 'cx'; DELETE FROM cx_calls; UPDATE messages SET handled_at = 1")
        .await;
    t.press("member", w.ada, "hand-back").await;
    t.asks_by_email_checked("Any other times?").await;
    let (_, check) = finished(t, taken(t).await, books(0, false)).await;
    t.sql("UPDATE booking_types SET enabled = 0").await;
    finished(t, *check.unwrap(), ok()).await;
    assert_eq!(t.sql_i64(WRITTEN).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_itself_it_offers_only_times_google_still_says_are_free() {
    use super::google::{Fake, connect, install};
    let mut b = booking_world().await;
    let first = b.open().await[0];
    let fake = Fake::start().await;
    let agent = cx::Agent::new(b.w.model.clone());
    install(&mut b.w.t, fake.own(), false, agent);
    let (w, t) = (&b.w, &b.w.t);
    connect(t, "sam@example.com", "sam").await;
    fake.busy("sam", first, first + 30 * 60_000);
    let tick = format!("type_{}", b.kind);
    let booking = [("booking", "yes"), (tick.as_str(), "yes")];
    t.cx_settings(&booking).await;
    w.model.will(Ok(also(says("question", &[1], GOOD))));
    t.try_it("When do you open?").await;
    let mut auto = vec![("mode", "auto"), ("confirm", "yes")];
    auto.extend(booking);
    t.cx_settings(&auto).await;
    t.typed("person:member@example.com", w.ada).await;
    t.sql("INSERT OR REPLACE INTO settings (key, value) VALUES ('sending_hours', '00:00-23:59'); DELETE FROM cx_calls")
        .await;
    answered(w, "When could I come in?", books(0, false), Some(ok())).await;
    assert_eq!(t.last_turn().await, "queued - -");
    let check = w.model.last_user();
    let list = &check[check.find("<free_times").unwrap()..check.find("</free_times>").unwrap()];
    assert!(!list.contains(&when(first)), "{list}");
    // Google stops answering while the offer is checked: it is not sent by itself.
    t.sql("DELETE FROM messages WHERE author = 'cx'; DELETE FROM cx_calls; UPDATE messages SET handled_at = 1")
        .await;
    t.press("member", w.ada, "hand-back").await;
    w.model.0.lock().unwrap().asked.clear();
    w.model.will(Ok(books(0, false)));
    w.model.will(Ok(ok()));
    w.model.0.lock().unwrap().answered_first = 1;
    let go = w.model.hold();
    mails(w, "Any other times?").await;
    let state = t.state.clone();
    let pass = tokio::spawn(async move { cx::pass(&state, highwest::now_ms()).await.unwrap() });
    eventually("the check is out", async || w.model.asks() == 2).await;
    fake.down();
    go.send(()).unwrap();
    pass.await.unwrap();
    assert_eq!(t.sql_i64(WRITTEN).await, 0);
    assert_eq!(t.last_turn().await, "suggested - -");
}

/// Issue 87, items 8 and 9: a booked send that fails says the booking stands, and one refused
/// after the booking never says nothing was booked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_booking_already_made_is_never_called_nothing() {
    let b = booking_world().await;
    let (t, ada) = (&b.w.t, b.w.ada);
    b.asked("The first time please.", books(1, false)).await;
    let draft = b.draft().await;
    let sent = press_send(&t.thread("member", ada).await, "email", &draft);
    let (status, _, page) = t.post_reply("member", ada, &sent).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
    t.sql(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'ada@example.com', 'out', 'staff', 1, 1)",
    )
    .await;
    t.send_now().await;
    for path in ["/today".to_owned(), format!("/conversations/{ada}")] {
        let page = t.cx_page("member", &path).await;
        assert!(
            page.contains("The booking was made and still stands."),
            "{path}: {page}"
        );
    }
    let mut again = sent.clone();
    again.retain(|(k, _)| *k != "body");
    again.push(("body", "See you then.".to_owned()));
    let (status, _, page) = t.post_reply("member", ada, &again).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    assert!(page.contains("Not sent. It was already booked."), "{page}");
    assert!(!page.contains("nothing booked"), "{page}");
    // By text, before the count is shown.
    again.retain(|(k, _)| *k != "channel" && *k != "seen");
    again.push(("channel", "text".to_owned()));
    let (status, _, page) = t.post_reply("member", ada, &again).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{page}");
    assert!(page.contains("Not sent. It was already booked."), "{page}");
    assert_eq!(t.sql_i64(BOOKINGS).await, 1);
}

/// Issue 87, item 10.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reply_box_grows_to_fit_a_long_draft() {
    let w = world().await;
    let (t, ada) = (&w.t, w.ada);
    let long = [GOOD; 12].join("\n");
    w.model.will(Ok(says("question", &[1], &long)));
    t.asks_by_email("When do you open?").await;
    t.cx_pass().await;
    let thread = t.thread("member", ada).await;
    assert!(
        thread.contains("id=\"reply-body\" name=\"body\" rows=\"12\" data-fit"),
        "{thread}"
    );
    let contact = t.cx_page("member", &format!("/contacts/{ada}")).await;
    assert!(
        contact.contains("id=\"email-body\" name=\"body\" rows=\"12\" data-fit"),
        "{contact}"
    );
    assert!(contact.contains("id=\"text-body\" name=\"body\" rows=\"3\" data-fit"));
    assert!(include_str!("../../assets/hw.css").contains(
        ".textarea[data-fit] { field-sizing: content; min-width: 0; overflow-wrap: anywhere; }"
    ));
}

// ---- Screens ---------------------------------------------------------------------------------

/// The earlier mail the seeds type, dated ten days back for the pictures.
async fn age_hello(t: &T) {
    let at = highwest::now_ms() - 10 * 86_400_000;
    t.sql(&format!(
        "UPDATE messages SET created_at = {at}, sent_at = {at} WHERE body = 'Hello' AND author <> 'cx'"
    ))
    .await;
}

/// Serves the screens auto-reply adds or changes on 0.0.0.0:48611. Not a check: run it on
/// purpose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn screens_cx_auto() {
    let mut shots = Shots::new();
    let w = world().await;
    let (t, ada) = (&w.t, w.ada);
    let thread = format!("/conversations/{ada}");
    shot(&mut shots, t, "settings-untried", "admin", "/settings/cx").await;
    let mut auto = SETTINGS.to_vec();
    auto[0] = ("mode", "auto");
    refusal(
        &mut shots,
        t,
        "settings-refused-auto",
        "/settings/cx",
        &auto,
    )
    .await;
    t.try_it("When do you open?").await;
    shot(&mut shots, t, "settings-tried", "admin", "/settings/cx").await;
    let (status, _, page) = t.cx_post("admin", "/settings/cx", &auto).await;
    assert_eq!(status, StatusCode::OK);
    shots.insert("auto-confirm", page);
    t.cx_settings(&[("mode", "auto"), ("confirm", "yes")]).await;
    shot(&mut shots, t, "settings-auto", "admin", "/settings/cx").await;
    t.sql("DELETE FROM cx_calls; UPDATE contacts SET first_name = 'Ada', last_name = 'Reyes' WHERE id = 1")
        .await;
    t.typed("person:member@example.com", ada).await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    t.send_now().await;
    age_hello(t).await;
    shot(&mut shots, t, "auto-replied-thread", "member", &thread).await;
    // All of it a minute older, so the next message reads after the reply.
    t.sql(
        "UPDATE messages SET created_at = created_at - 60000, sent_at = sent_at - 60000
         WHERE body <> 'Hello'",
    )
    .await;
    let long = [
        GOOD,
        "Order at https://lane.example/order or call +1 415 555 0100.",
        "Tell us the day you want it, how many people it is for and any flavour you like.",
        "We bake each cake fresh on the morning you collect it.",
        "If something in it could upset someone, say so when you order.",
    ]
    .join("\n\n");
    t.sql(HOURS_SHUT).await;
    answered(
        &w,
        "How do I order, and what does a cake cost?",
        says("question", &[1], &long),
        None,
    )
    .await;
    shot(&mut shots, t, "held-thread", "member", &thread).await;
    shot(
        &mut shots,
        t,
        "held-contact",
        "member",
        &format!("/contacts/{ada}"),
    )
    .await;
    shot(&mut shots, t, "held-today", "member", "/today").await;
    t.sql(HOURS_OPEN).await;

    let w = auto_world().await;
    let (t, ada) = (&w.t, w.ada);
    t.sql("UPDATE contacts SET first_name = 'Ada', last_name = 'Reyes' WHERE id = 1")
        .await;
    answered(
        &w,
        "Do you make gluten free cakes?",
        passes("not_sure"),
        None,
    )
    .await;
    t.send_now().await;
    age_hello(t).await;
    shot(
        &mut shots,
        t,
        "handed-thread",
        "member",
        &format!("/conversations/{ada}"),
    )
    .await;

    let w = auto_world().await;
    let (t, ada) = (&w.t, w.ada);
    t.sql("UPDATE contacts SET first_name = 'Ada', last_name = 'Reyes' WHERE id = 1")
        .await;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    t.sql(HOURS_SHUT).await;
    t.send_now().await;
    t.sql(HOURS_OPEN).await;
    let now = highwest::now_ms();
    let other = t.named("bob.stone@example.com", "Bob", now).await;
    for _ in 0..20 {
        t.out(other, "cx", "sent", now - 60_000).await;
    }
    age_hello(t).await;
    shot(&mut shots, t, "today-stopped", "member", "/today").await;
    shot(
        &mut shots,
        t,
        "held-back-thread",
        "member",
        &format!("/conversations/{ada}"),
    )
    .await;

    let b = booking_world().await;
    let (t, ada) = (&b.w.t, b.w.ada);
    t.sql("UPDATE contacts SET first_name = 'Ada', last_name = 'Reyes' WHERE id = 1")
        .await;
    b.asked("The first time please.", books(1, false)).await;
    let draft = b.draft().await;
    let thread = format!("/conversations/{ada}");
    shot(&mut shots, t, "long-draft-booking", "member", &thread).await;
    let sent = press_send(&t.thread("member", ada).await, "email", &draft);
    t.post_reply("member", ada, &sent).await;
    t.sql(
        "INSERT INTO opt_outs (channel, address, state, source, event_at, created_at)
             VALUES ('email', 'ada@example.com', 'out', 'staff', 1, 1)",
    )
    .await;
    t.send_now().await;
    shot(&mut shots, t, "booking-stands-thread", "member", &thread).await;
    shot(&mut shots, t, "booking-stands-today", "member", "/today").await;
    serve_shots(t, shots, 48611).await;
}

/// Turning auto-reply off holds back at once what it queued and hasn't sent: nothing is left
/// for a sender that can't reach the provider now, or for an older build, to send later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_auto_reply_off_holds_back_what_it_queued_at_once() {
    for mode in ["suggest", "off"] {
        let w = auto_world().await;
        answered(
            &w,
            "When do you open?",
            says("question", &[1], GOOD),
            Some(ok()),
        )
        .await;
        assert_eq!(w.t.cx_out().await, ["queued - -"]);
        w.t.cx_settings(&[("mode", mode)]).await;
        assert_eq!(w.t.cx_out().await, ["waiting late -"], "{mode}");
        assert_eq!(w.t.send_now().await, 0);
    }
    // A hand-off sentence not yet gone is dropped.
    let w = auto_world().await;
    answered(&w, "When do you open?", passes("not_sure"), None).await;
    assert_eq!(w.t.cx_out().await, ["queued - -"]);
    w.t.cx_settings(&[("mode", "suggest")]).await;
    assert_eq!(w.t.cx_out().await, ["discarded - -"]);
}

/// Knowledge or a setting changed while the reply was being checked: it was written and checked
/// against what is no longer there, so it stays a draft.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_to_knowledge_or_settings_during_the_check_leaves_a_draft() {
    for change in ["knowledge", "settings"] {
        let w = auto_world().await;
        mails(&w, "When do you open?").await;
        let (_, check) = finished(&w.t, taken(&w.t).await, says("question", &[1], GOOD)).await;
        match change {
            "knowledge" => w.t.knows("text", "Prices", "Cakes are now $55.").await,
            _ => {
                w.t.cx_settings(&[("mode", "auto"), ("about", "Changed.")])
                    .await
            }
        }
        finished(&w.t, *check.unwrap(), ok()).await;
        assert_eq!(w.t.last_turn().await, "suggested - -", "{change}");
        assert_eq!(w.t.held_as().await, "changed", "{change}");
        assert_eq!(w.t.sql_i64(WRITTEN).await, 0, "{change}");
    }
}

/// Postmark and Mailgun name our own id in a report, so one can settle the email before the
/// provider's answer to the send is written down. The message it answered is answered all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_that_comes_first_still_settles_what_the_agent_answered() {
    let w = auto_world().await;
    let t = &w.t;
    answered(
        &w,
        "When do you open?",
        says("question", &[1], GOOD),
        Some(ok()),
    )
    .await;
    assert_eq!(t.cx_out().await, ["queued - -"]);
    let (now, s) = (highwest::now_ms(), t.state.clone());
    let job =
        t.db.call(move |c| {
            highwest::send::take(c, "email", s.seal.as_ref(), &s.endpoints, &s.origin, now)
        })
        .await
        .unwrap();
    let highwest::send::Take::Send(job) = job else {
        panic!("nothing to send")
    };
    let report = Incoming::Status {
        provider_id: Some("p-1".into()),
        our_id: Some(job.our_id.clone()),
        delivered: true,
        error_code: None,
        at: now,
    };
    t.db.call(move |c| {
        let conn = highwest::email::active(c, "email")?.unwrap();
        highwest::inbox::apply_incoming(c, &conn, &[report], now)?;
        let sent = highwest::send::Outcome::Sent("p-1".into());
        highwest::send::record(c, job.id, &sent, now)
    })
    .await
    .unwrap();
    assert_eq!(t.cx_out().await, ["delivered - -"]);
    assert_eq!(t.handled().await, 1);
}
