//! Setup check: one admin-only page that says whether a new business is ready to work. Email
//! records, a test text, contacts, a form, one booking page and one follow-up workflow, each done,
//! not done or failed, with a plain fix. Nothing here is automatic: every outside call and every new thing
//! is made by a click.

use crate::auth::{Person, Role};
use crate::email;
use crate::web::{
    actor_of, bare, clean, icon, oops, shell, shown_phone, theme_of, typed_phone, valid_email,
};
use crate::{AppState, calendar, db, engine, now_ms, send, texts};
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<AppState>>;

const HOUR: i64 = 3_600_000;
/// Test texts, and test emails, an admin may send in an hour, whoever they send to.
pub const TESTS_AN_HOUR: i64 = 3;
/// The longest the page waits for the email provider.
const ASK_MOST: Duration = Duration::from_secs(15);
const BOOKING_NAME: &str = "30-minute meeting";
const FOLLOW_UP_NAME: &str = "Follow up with new leads";
const TEST_TEXT: &str = "This is a test text from {business}. Texting works.";
const TEST_EMAIL: &str =
    "This is a test email from {business}. Reply to it to check where replies arrive.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Done,
    NotDone,
    Failed,
    /// Nothing here can look; the person checks it where the record lives.
    Yourself,
}

pub struct Row {
    pub state: Mark,
    /// One plain sentence: what is true, or what to fix.
    pub said: String,
    /// Where it is fixed.
    pub fix: Option<(&'static str, String)>,
}

fn row(state: Mark, said: impl Into<String>) -> Row {
    Row {
        state,
        said: said.into(),
        fix: None,
    }
}

impl Row {
    fn fix(mut self, label: &'static str, href: impl Into<String>) -> Row {
        self.fix = Some((label, href.into()));
        self
    }

    fn open(&self) -> bool {
        matches!(self.state, Mark::NotDone | Mark::Failed)
    }
}

pub struct Check {
    pub spf: Row,
    pub dkim: Row,
    pub dmarc: Row,
    /// The DMARC record to add: its name and its value.
    pub dmarc_record: Option<(String, String)>,
    /// Mailgun can be asked about the domain's records.
    pub can_check_records: bool,
    pub text: Row,
    pub can_send_text: bool,
    pub contacts: Row,
    pub form: Row,
    pub booking: Row,
    pub make_booking: bool,
    pub workflow: Row,
    pub make_workflow: bool,
}

impl Check {
    /// Something a person can still do. A record nothing can check never counts: it would keep
    /// the reminder on Today forever. Nor does the import: some businesses have nobody to import.
    pub fn undone(&self) -> bool {
        [
            &self.spf,
            &self.dkim,
            &self.text,
            &self.form,
            &self.booking,
            &self.workflow,
        ]
        .iter()
        .any(|r| r.open())
    }
}

fn yourself(provider: &str) -> String {
    let at = if provider == "postmark" {
        "under Sender Signatures in your Postmark account"
    } else {
        "where you manage this domain's DNS"
    };
    format!("HighWest can't see this one. Check it {at}.")
}

/// SPF, DKIM, DMARC, the DMARC record to add, and whether the provider can be asked.
type Mail = (Row, Row, Row, Option<(String, String)>, bool);

fn email_rows(c: &Connection) -> rusqlite::Result<Mail> {
    let Some(conn) = email::active(c, "email")? else {
        let none = || {
            row(Mark::NotDone, "Email isn't connected yet.").fix("Connect email", "/settings/email")
        };
        return Ok((none(), none(), none(), None, false));
    };
    if conn.state != "connected" {
        let broke = || {
            row(
                Mark::Failed,
                "The email key stopped working. Paste a new one.",
            )
            .fix("Open email settings", "/settings/email")
        };
        return Ok((broke(), broke(), broke(), None, false));
    }
    let s = &conn.settings;
    let text = |k: &str| s[k].as_str().unwrap_or("");
    let from = text("fromAddress");
    let dmarc = Some((
        format!("_dmarc.{}", email::domain_of(from)),
        format!("v=DMARC1; p=none; rua=mailto:{from}"),
    ));
    let dmarc_row = row(
        Mark::Yourself,
        "HighWest can't look up DNS records itself. Add this record where you manage the domain's DNS if it isn't there yet.",
    );
    if conn.provider != "mailgun" {
        let by_hand = || row(Mark::Yourself, yourself(&conn.provider));
        return Ok((by_hand(), by_hand(), dmarc_row, dmarc, false));
    }
    let domain = text("domain");
    let part = |name: &str, key: &str| {
        if s["sendCheckedAt"].is_null() {
            return row(Mark::NotDone, "Not checked yet. Press Check email records.");
        }
        match s[key].as_bool() {
            Some(true) => row(Mark::Done, format!("Mailgun sees the {name} record for {domain}.")),
            Some(false) => row(
                Mark::Failed,
                format!("Mailgun doesn't see the {name} record for {domain}. Add the one it lists for this domain where you manage its DNS, then check again."),
            )
            .fix("Open email settings", "/settings/email"),
            None => row(Mark::Yourself, yourself("mailgun")),
        }
    };
    Ok((
        part("SPF", "sendSpf"),
        part("DKIM", "sendDkim"),
        dmarc_row,
        dmarc,
        true,
    ))
}

fn sent_test(channel: &str) -> &'static str {
    if channel == "text" {
        "sent a test text"
    } else {
        "sent a test email"
    }
}

/// The newest test on a channel: its state, its error code, where it went, and whether its
/// contact has answered on that channel since.
#[allow(clippy::type_complexity)]
fn last_test(
    c: &Connection,
    channel: &str,
) -> rusqlite::Result<Option<(String, Option<String>, String, bool)>> {
    use rusqlite::OptionalExtension;
    c.query_row(
        "SELECT m.state, m.error_code, m.to_addr, EXISTS (SELECT 1 FROM messages i
           WHERE i.contact_id = m.contact_id AND i.direction = 'in' AND i.channel = m.channel AND i.id > m.id)
         FROM activity a JOIN messages m ON m.id = CAST(substr(a.object, 9) AS INTEGER)
         WHERE a.action = ?1 ORDER BY a.id DESC LIMIT 1",
        [sent_test(channel)],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
}

/// What became of the newest test on a channel, and of the reply to it.
pub(crate) fn test_row(c: &Connection, channel: &str) -> rusqlite::Result<Row> {
    let Some((state, code, to, replied)) = last_test(c, channel)? else {
        let what = if channel == "text" {
            "a number"
        } else {
            "an address"
        };
        return Ok(row(
            Mark::NotDone,
            format!(
                "No test {channel} sent yet. Type {what} you can read and press Send test {channel}."
            ),
        ));
    };
    let to = shown_phone(&to).into_owned();
    Ok(match state.as_str() {
        "sent" | "delivered" => row(
            Mark::Done,
            format!(
                "A test {channel} went to {to}. {}",
                if replied {
                    "A reply from there has arrived."
                } else {
                    "No reply from there has arrived yet."
                }
            ),
        ),
        "failed" => row(
            Mark::Failed,
            format!(
                "The test {channel} to {to} didn't go: {}.",
                send::reason(channel, code.as_deref().unwrap_or(""))
            ),
        ),
        "unconfirmed" => row(
            Mark::NotDone,
            format!(
                "The test {channel} to {to} may not have gone. Look for it there, then send another."
            ),
        ),
        "discarded" => row(
            Mark::NotDone,
            format!("The test {channel} to {to} was cancelled. Send another."),
        ),
        _ => row(
            Mark::NotDone,
            format!("The test {channel} to {to} is on its way. Reload in a moment."),
        ),
    })
}

fn text_row(c: &Connection) -> rusqlite::Result<(Row, bool)> {
    let Some(conn) = email::active(c, "text")? else {
        return Ok((
            row(Mark::NotDone, "Texts aren't connected yet.")
                .fix("Connect texts", "/settings/texts"),
            false,
        ));
    };
    if conn.state != "connected" {
        return Ok((
            row(
                Mark::Failed,
                "The texting key stopped working. Paste a new one.",
            )
            .fix("Open text settings", "/settings/texts"),
            false,
        ));
    }
    let mut r = test_row(c, "text")?;
    if r.state == Mark::Failed {
        r = r.fix("Open text settings", "/settings/texts");
    }
    Ok((r, true))
}

fn contacts_row(c: &Connection) -> rusqlite::Result<Row> {
    let imported: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM activity WHERE object = 'settings' AND action = ?1)",
        [crate::import_export::IMPORTED],
        |r| r.get(0),
    )?;
    Ok(if imported {
        row(Mark::Done, "Your contacts are imported.").fix("Open contacts", "/contacts")
    } else {
        row(
            Mark::NotDone,
            "Bring everyone in from a spreadsheet, or skip this if you have no list.",
        )
        .fix("Import contacts", "/settings/import-export")
    })
}

fn form_row(c: &Connection) -> rusqlite::Result<Row> {
    use rusqlite::OptionalExtension;
    let first: Option<String> = c
        .query_row("SELECT name FROM forms ORDER BY id LIMIT 1", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(match first {
        Some(name) => {
            row(Mark::Done, format!("{name} is ready.")).fix("Open forms", "/settings/forms")
        }
        None => row(
            Mark::NotDone,
            "No form yet. Put one on your website and its answers become contacts.",
        )
        .fix("Make a form", "/settings/forms"),
    })
}

fn booking_row(c: &Connection) -> rusqlite::Result<(Row, bool)> {
    let types = calendar::booking_types(c)?;
    Ok(match types.first() {
        Some(t) => (
            row(
                Mark::Done,
                format!("{} is ready for customers to book.", t.fields.name),
            )
            .fix("Open booking types", "/calendar/types"),
            false,
        ),
        None => (row(Mark::NotDone, "No booking page yet."), true),
    })
}

fn workflow_row(c: &Connection) -> rusqlite::Result<(Row, bool)> {
    use rusqlite::OptionalExtension;
    let on: Option<String> = c
        .query_row(
            "SELECT name FROM workflows WHERE state = 'on' ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(name) = on {
        return Ok((
            row(Mark::Done, format!("{name} is on.")).fix("Open workflows", "/workflows"),
            false,
        ));
    }
    let draft: Option<i64> = c
        .query_row(
            "SELECT id FROM workflows WHERE name = ?1 AND deleted_at IS NULL ORDER BY id LIMIT 1",
            [FOLLOW_UP_NAME],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match draft {
        Some(id) => (
            row(Mark::NotDone, "The follow-up draft is ready. Open it, check the words, then publish it and turn it on.")
                .fix("Open the draft", format!("/workflows/{id}")),
            false,
        ),
        None => (row(Mark::NotDone, "No workflow is on yet."), true),
    })
}

pub fn check(c: &Connection) -> rusqlite::Result<Check> {
    let (spf, dkim, dmarc, dmarc_record, can_check_records) = email_rows(c)?;
    let (text, can_send_text) = text_row(c)?;
    let (booking, make_booking) = booking_row(c)?;
    let (workflow, make_workflow) = workflow_row(c)?;
    Ok(Check {
        spf,
        dkim,
        dmarc,
        dmarc_record,
        can_check_records,
        text,
        can_send_text,
        contacts: contacts_row(c)?,
        form: form_row(c)?,
        booking,
        make_booking,
        workflow,
        make_workflow,
    })
}

fn chip(state: Mark) -> Markup {
    let (class, word) = match state {
        Mark::Done => ("state-chip state-running", "Done"),
        Mark::NotDone => ("state-chip", "Not done"),
        Mark::Failed => ("state-chip state-failed", "Failed"),
        Mark::Yourself => ("state-chip", "Check this yourself"),
    };
    html! { span class=(class) { (word) } }
}

pub(crate) fn item(title: &str, r: &Row, top: bool) -> Markup {
    html! {
        div.section-head {
            @if top { h2.t-section { (title) } } @else { h3.t-section { (title) } }
            (chip(r.state))
        }
        p { (r.said) }
        @if let Some((label, href)) = &r.fix { div { a.btn href=(href) { (label) } } }
    }
}

/// A message shown above the list: what happened, or why nothing did.
pub enum Said<'a> {
    Nothing,
    Good(&'a str),
    Bad(&'a str),
}

fn view(c: &Check, said: &Said, typed: &str) -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Setup check" } }
            @match said {
                Said::Good(m) => { p.notice role="status" { (m) } }
                Said::Bad(m) => { div.notice.notice-danger role="alert" { (icon(crate::web::ALERT)) div.notice-body { span.notice-title { (m) } } } }
                Said::Nothing => {}
            }
            p.t-meta { "Each step tells you what to fix. Nothing here changes by itself: every button below is one click." }
            section.card.section aria-label="Email records" {
                // Not connected or a broken key says the same of all three: say it once, in the
                // same shape as the other cards.
                @if c.spf.said == c.dmarc.said {
                    div.section-head { h2.t-section { "Email records" } (chip(c.spf.state)) }
                    p.t-meta { "SPF, DKIM and DMARC" }
                    p { (c.spf.said) }
                    @if let Some((label, href)) = &c.spf.fix { div { a.btn href=(href) { (label) } } }
                } @else {
                    h2.t-section { "Email records" }
                    (item("SPF", &c.spf, false))
                    (item("DKIM", &c.dkim, false))
                    (item("DMARC", &c.dmarc, false))
                }
                @if let Some((name, value)) = &c.dmarc_record {
                    div.t-meta { "Type TXT, name " span.mono { (name) } ", value:" }
                    (crate::email_ui::copied("dmarc-value", "DMARC record", value))
                }
                @if c.can_check_records {
                    form method="post" action="/setup/email" {
                        button.btn type="submit" { "Check email records" }
                    }
                }
            }
            section.card.section aria-label="Test text" {
                (item("Test text", &c.text, true))
                @if c.can_send_text {
                    form.stack method="post" action="/setup/text" {
                        div.field {
                            label for="phone" { "Send it to this number" }
                            input.input id="phone" name="phone" type="tel" autocomplete="tel" required maxlength="40" value=(typed);
                            span.t-meta { "Your own phone is best. A number that isn't in Contacts is added there as Setup test. Up to " (TESTS_AN_HOUR) " test texts an hour." }
                        }
                        div.form-actions { button.btn type="submit" { "Send test text" } }
                    }
                }
            }
            section.card.section aria-label="Import your contacts" {
                (item("Import your contacts", &c.contacts, true))
            }
            section.card.section aria-label="Make your first form" {
                (item("Make your first form", &c.form, true))
            }
            section.card.section aria-label="Booking page" {
                (item("Booking page", &c.booking, true))
                @if c.make_booking {
                    form method="post" action="/setup/booking" {
                        button.btn.btn-primary type="submit" { "Create a 30-minute booking page" }
                    }
                    p.t-meta { "Made with you as the person who takes the bookings, weekdays 9 to 5, 30 days ahead. Change any of it afterwards." }
                }
            }
            section.card.section aria-label="Follow-up workflow" {
                (item("Follow-up workflow", &c.workflow, true))
                @if c.make_workflow {
                    form method="post" action="/setup/workflow" {
                        button.btn.btn-primary type="submit" { "Create a follow-up draft" }
                    }
                    p.t-meta { "A draft only: it does nothing until you publish it and turn it on." }
                }
            }
        }
    }
}

fn admin_only() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "Only an admin can open Setup check. Ask an admin if email or texts need connecting.",
    )
}

async fn show(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    status: StatusCode,
    said: Said<'_>,
    typed: &str,
) -> Response {
    let Ok(mut c) = s.db.call(|c| check(c)).await else {
        return oops();
    };
    // Connecting can't work on this server: say what it needs, not a button back to that.
    if s.seal.is_none() {
        for r in [&mut c.spf, &mut c.dkim, &mut c.dmarc, &mut c.text] {
            if r.fix
                .as_ref()
                .is_some_and(|(label, _)| label.starts_with("Connect"))
            {
                r.fix = None;
                r.said = format!("{} {}", r.said, crate::email_ui::NEEDS_SECRET);
            }
        }
    }
    (
        status,
        shell(
            me,
            theme_of(h),
            "/setup",
            "Setup check",
            &[("Settings", "/settings"), ("Setup check", "/setup")],
            view(&c, &said, typed),
        ),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
pub struct Flash {
    /// `saved`, so the script takes it off the address and a reload doesn't say it again.
    saved: Option<String>,
}

pub async fn page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<Flash>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let said = match q.saved.as_deref() {
        Some("records") => Said::Good("Checked just now."),
        Some("text") => Said::Good("Test text queued. It goes out in a moment."),
        Some("booking") => Said::Good("Booking page created."),
        Some("workflow") => Said::Good("Draft created. It is not on."),
        _ => Said::Nothing,
    };
    show(&s, &me, &h, StatusCode::OK, said, "").await
}

pub(crate) enum Asked {
    Kept,
    NotConnected,
    NoAnswer,
    Broke,
}

/// Asks the provider about the sending domain's records, and keeps what it said.
pub(crate) async fn ask_records(s: &Arc<AppState>) -> Asked {
    let seal = s.seal.clone();
    let loaded =
        s.db.call(move |c| {
            let Some(mut conn) = email::active(c, "email")? else {
                return Ok(None);
            };
            let secret = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
            Ok(secret.map(|secret| (conn, secret)))
        })
        .await;
    let (conn, secret) = match loaded {
        Ok(Some(found)) => found,
        Ok(None) => return Asked::NotConnected,
        Err(_) => return Asked::Broke,
    };
    let Some(p) = email::provider(&conn.provider, &conn.settings, &secret, &s.endpoints) else {
        return Asked::NotConnected;
    };
    let asked =
        tokio::time::timeout(ASK_MOST, tokio::task::spawn_blocking(move || p.sending())).await;
    let Ok(Ok(Some(found))) = asked else {
        return Asked::NoAnswer;
    };
    let id = conn.id;
    let kept =
        s.db.call(move |c| {
            for (key, v) in [("sendSpf", found.spf), ("sendDkim", found.dkim)] {
                email::set_setting(c, id, key, v.map_or(Value::Null, Value::Bool))?;
            }
            email::set_setting(c, id, "sendRecords", found.records.into())?;
            email::set_setting(c, id, "sendCheckedAt", now_ms().into())
        })
        .await;
    match kept {
        Ok(()) => Asked::Kept,
        Err(_) => Asked::Broke,
    }
}

/// "Check email records".
pub async fn check_records(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match ask_records(&s).await {
        Asked::Kept => Redirect::to("/setup?saved=records").into_response(),
        Asked::NotConnected => Redirect::to("/setup").into_response(),
        Asked::NoAnswer => {
            let said =
                Said::Bad("HighWest couldn't ask the email provider. Try again in a minute.");
            show(&s, &me, &h, StatusCode::BAD_GATEWAY, said, "").await
        }
        Asked::Broke => oops(),
    }
}

#[derive(Deserialize)]
pub struct TextForm {
    phone: String,
}

pub(crate) enum Tried {
    Queued,
    TooMany,
    BadAddress,
    Refused(send::Refusal),
}

/// Queues one test through the same path a person's own message takes, so opt-outs, consent,
/// the day's limits, the outbox and the records all apply. `own` is a group message's words, to
/// go instead of the made-up ones.
pub(crate) fn queue_test(
    c: &Connection,
    who: &Person,
    channel: &str,
    typed: &str,
    own: Option<&send::Written>,
    now: i64,
) -> rusqlite::Result<Tried> {
    let text = channel == "text";
    let recent: i64 = c.query_row(
        "SELECT count(*) FROM activity WHERE action = ?1 AND at > ?2",
        rusqlite::params![sent_test(channel), now - HOUR],
        |r| r.get(0),
    )?;
    if recent >= TESTS_AN_HOUR {
        return Ok(Tried::TooMany);
    }
    let to = if text {
        typed_phone(typed)
            .ok()
            .flatten()
            .filter(|n| texts::textable(n))
    } else {
        Some(typed.to_lowercase()).filter(|a| crate::email_ui::plain_address(a) && valid_email(a))
    };
    let Some(to) = to else {
        return Ok(Tried::BadAddress);
    };
    if email::active(c, channel)?.is_none() {
        return Ok(Tried::Refused(send::Refusal::NoConnection));
    }
    let actor = actor_of(who);
    let (mail, phone) = ((!text).then(|| to.clone()), text.then(|| to.clone()));
    // A number already in Contacts keeps whatever consent it has: only a person's own test
    // number, which this makes, is consented here.
    let contact = match db::contact_with(c, mail.as_deref(), phone.as_deref(), 0)? {
        Some(known) => known.id,
        None => {
            let new = db::NewContact {
                first_name: "Setup".into(),
                last_name: "test".into(),
                email: mail,
                phone,
                company: String::new(),
            };
            let db::Added::Yes(id) = db::add_contact(c, &new, &who.email, &actor, now)? else {
                return Ok(Tried::BadAddress);
            };
            if text {
                db::set_consent(
                    c,
                    id,
                    true,
                    "The number an admin typed on Setup check to test texting",
                    &actor,
                    now,
                )?;
            }
            id
        }
    };
    let business = db::setting(c, "business_name")?
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| "HighWest".into());
    let body = if text { TEST_TEXT } else { TEST_EMAIL }.replace("{business}", &business);
    let subject = (!text).then(|| format!("Test email from {business}"));
    let (subject, body) = match own {
        Some(w) => ((!text).then(|| w.subject.clone()), w.body.clone()),
        None => (subject, body),
    };
    match send::queue_person(
        c,
        channel,
        contact,
        subject.as_deref(),
        &body,
        &actor,
        &send::Shown::default(),
        now,
    )? {
        Ok(id) => {
            if let Some(email) = own.and_then(|w| w.design.as_ref()) {
                send::keep_design(c, id, email)?;
            }
            let object = format!("message:{id}");
            db::activity(c, &actor, sent_test(channel), &object, &to, now)?;
            Ok(Tried::Queued)
        }
        Err(refusal) => Ok(Tried::Refused(refusal)),
    }
}

/// Why a test was not queued; None when it was.
pub(crate) fn not_sent(channel: &str, tried: &Tried) -> Option<String> {
    Some(match tried {
        Tried::Queued => return None,
        Tried::TooMany => {
            format!("That's {TESTS_AN_HOUR} test {channel}s in the last hour. Try again later.")
        }
        Tried::BadAddress if channel == "text" => {
            "Check the number. It must be a US or Canadian number.".to_owned()
        }
        Tried::BadAddress => "Check the email address.".to_owned(),
        Tried::Refused(r) => {
            let hint = if *r == send::Refusal::NoConsent {
                " Record consent on its contact, or test with your own number."
            } else {
                ""
            };
            format!("Not sent. {}.{hint}", send::reason(channel, r.code()))
        }
    })
}

pub async fn send_text(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<TextForm>,
) -> Response {
    if me.role != Role::Admin || me.agent.is_some() {
        return admin_only();
    }
    let phone = clean(&f.phone);
    let (who, typed) = (me.clone(), phone.clone());
    let tried =
        s.db.call(move |c| queue_test(c, &who, "text", &typed, None, now_ms()))
            .await;
    let Ok(tried) = tried else {
        return oops();
    };
    let Some(said) = not_sent("text", &tried) else {
        s.outbox.notify_one();
        return Redirect::to("/setup?saved=text").into_response();
    };
    show(
        &s,
        &me,
        &h,
        StatusCode::UNPROCESSABLE_ENTITY,
        Said::Bad(&said),
        &phone,
    )
    .await
}

/// One simple booking type, unless any exists. A second click finds the first and makes nothing.
pub async fn make_booking(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let (actor, email) = (actor_of(&me), me.email.clone());
    let made =
        s.db.call(move |c| {
            let now = now_ms();
            if !calendar::booking_types(c)?.is_empty() {
                return Ok(None);
            }
            let fields = calendar::TypeFields {
                name: BOOKING_NAME.into(),
                minutes: 30,
                gap_minutes: 0,
                notice_minutes: 60,
                days_ahead: 30,
                details: String::new(),
                place: String::new(),
                enabled: true,
                people: vec![email.clone()],
                take_turns: false,
            };
            let Ok(id) = calendar::save_type(c, None, &fields, &actor, now)? else {
                return Ok(None);
            };
            if calendar::person_hours(c, &email)?.is_none() {
                calendar::save_hours(
                    c,
                    &email,
                    true,
                    &crate::calendar_ui::usual_hours(),
                    &actor,
                    now,
                )?
                .ok();
            }
            Ok(calendar::booking_type(c, id)?.map(|t| t.key))
        })
        .await;
    match made {
        Ok(key) => {
            if let Some(key) = key {
                s.known.set(crate::inbox::Class::Booking, &key, true);
            }
            Redirect::to("/setup?saved=booking").into_response()
        }
        Err(_) => oops(),
    }
}

/// The draft a new business starts from: a short wait, one friendly email, then a task to
/// follow up in person.
fn follow_up() -> Value {
    serde_json::json!({
        "v": 1,
        "triggers": [{ "type": "contact_added" }],
        "start": "a",
        "nodes": {
            "a": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
            "b": { "type": "send_email", "subject": "Thanks for getting in touch", "body": "Hi {first_name},\n\nThanks for getting in touch with {business_name}. Reply to this email with any question.\n\n{business_name}", "next": "c" },
            "c": { "type": "add_task", "title": "Follow up with this new lead", "dueInDays": 3, "next": null }
        }
    })
}

/// One draft, never published or turned on from here. A workflow already on, or this draft
/// already made, means there is nothing to make.
pub async fn make_workflow(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = actor_of(&me);
    let made =
        s.db.call(move |c| {
            if !workflow_row(c)?.1 {
                return Ok(());
            }
            engine::create(c, FOLLOW_UP_NAME, &follow_up(), &actor, now_ms())?;
            Ok(())
        })
        .await;
    match made {
        Ok(()) => Redirect::to("/setup?saved=workflow").into_response(),
        Err(_) => oops(),
    }
}
