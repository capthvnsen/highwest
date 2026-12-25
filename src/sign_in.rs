//! Built-in sign-in (`HW_SIGN_IN=built-in`): HighWest keeps its own people and sessions and
//! signs people in with a link, emailed or, for the first admin, printed to the log. With it
//! on, person statements are never read (contract/statements.md). Links and session ids are
//! kept only as SHA-256 and looked up by it, so no secret is ever compared byte by byte.

use crate::auth::{Person, Role};
use crate::email_ui::admin_only;
use crate::public::{document, policy};
use crate::web::{actor_of, bare, icon, oops, same_origin, shell, theme_of};
use crate::{AppState, db, email, google, google_ui, now_ms, send, time};
use axum::extract::rejection::FormRejection;
use axum::extract::{Extension, Form, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock};

type S = State<Arc<AppState>>;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
pub const LINK_LIFE: i64 = 15 * MINUTE;
pub const SETUP_LIFE: i64 = DAY;
pub const SESSION_LIFE: i64 = 30 * DAY;
/// Emailed links an hour for one person, and for the whole install.
pub const PER_PERSON: i64 = 5;
pub const PER_INSTALL: i64 = 30;
/// Sign-in requests one visitor may make a minute.
pub const PER_VISITOR: u32 = 30;
/// The setting that holds `1` while the first admin's setup link has not been used.
const SETUP_PENDING: &str = "sign_in_setup";

pub const SENT: &str = "If that address can sign in, a link is on its way.";
pub const NO_EMAIL: &str =
    "Email isn't set up yet. Ask your admin, or use the setup link in the server log.";
const GONE: &str = "This link doesn't work any more. Ask for a new one.";
const ONE_ADMIN: &str = "HighWest needs at least one admin.";

/// `HW_SIGN_IN` as given: unset or empty is the signed statements, `built-in` is this.
pub fn mode(raw: &str) -> Option<bool> {
    match raw {
        "" => Some(false),
        "built-in" => Some(true),
        _ => None,
    }
}

/// `/sign-in` and `/sign-in/<token>`, which anyone may open in built-in mode.
pub fn public(path: &str) -> bool {
    path == "/sign-in"
        || path
            .strip_prefix("/sign-in/")
            .is_some_and(crate::inbox::token_ok)
}

fn token() -> String {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).expect("system randomness");
    B64.encode(b)
}

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// An email address as kept: trimmed, lowercased, one `@` with something either side.
pub fn email_ok(raw: &str) -> Option<String> {
    let e = raw.trim().to_lowercase();
    let (user, host) = e.split_once('@')?;
    let fine = !user.is_empty()
        && !host.is_empty()
        && !host.contains('@')
        && e.len() <= 320
        && e.bytes().all(|b| b.is_ascii_graphic() || b >= 0x80);
    fine.then_some(e)
}

fn role_of(word: &str) -> Option<Role> {
    match word {
        "viewer" => Some(Role::Viewer),
        "member" => Some(Role::Member),
        "admin" => Some(Role::Admin),
        _ => None,
    }
}

fn prune(c: &Connection, now: i64) -> rusqlite::Result<()> {
    // Links stay an hour past their making, so the hourly limits still count them.
    c.execute(
        "DELETE FROM sign_in_links WHERE expires_at <= ?1 AND created_at <= ?1 - ?2",
        params![now, HOUR],
    )?;
    c.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now])?;
    Ok(())
}

pub enum Start {
    /// Print this link: the first admin has not used one yet.
    Link(String),
    Nothing,
    /// There is nobody yet and `HW_ADMIN_EMAIL` names nobody.
    NeedAdmin,
}

/// A restored copy may bring back sessions and links ended since it was taken, so all of them
/// end. With people kept, the next start prints a setup link for the first admin, so a business
/// without email connected is not locked out.
pub fn forget_after_restore(c: &Connection) -> rusqlite::Result<()> {
    c.execute("DELETE FROM sessions", [])?;
    c.execute("DELETE FROM sign_in_links WHERE used_at IS NULL", [])?;
    let anyone: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM people WHERE role = 'admin' AND removed_at IS NULL)",
        [],
        |r| r.get(0),
    )?;
    if anyone {
        db::set_setting(c, SETUP_PENDING, "1")?;
    }
    Ok(())
}

/// At start: the first admin, made from `HW_ADMIN_EMAIL` while there is nobody, and a fresh
/// setup link until they use one. Each start voids the link before.
pub fn first_admin(c: &Connection, admin: &str, origin: &str, now: i64) -> rusqlite::Result<Start> {
    let tx = c.unchecked_transaction()?;
    prune(&tx, now)?;
    let anyone: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM people)", [], |r| r.get(0))?;
    let person: i64 = if anyone {
        if db::setting(&tx, SETUP_PENDING)?.as_deref() != Some("1") {
            return Ok(Start::Nothing);
        }
        match tx
            .query_row(
                "SELECT id FROM people WHERE role = 'admin' AND removed_at IS NULL ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
        {
            Some(id) => id,
            None => return Ok(Start::Nothing),
        }
    } else {
        let Some(email) = email_ok(admin) else {
            return Ok(Start::NeedAdmin);
        };
        tx.execute(
            "INSERT INTO people (email, role, added_by, added_at) VALUES (?1, 'admin', 'HW_ADMIN_EMAIL', ?2)",
            params![email, now],
        )?;
        db::set_setting(&tx, SETUP_PENDING, "1")?;
        tx.last_insert_rowid()
    };
    tx.execute("DELETE FROM sign_in_links WHERE setup = 1", [])?;
    let link = token();
    tx.execute(
        "INSERT INTO sign_in_links (hash, person_id, setup, created_at, expires_at) VALUES (?1, ?2, 1, ?3, ?4)",
        params![hash(&link).as_slice(), person, now, now + SETUP_LIFE],
    )?;
    tx.commit()?;
    Ok(Start::Link(format!("{origin}/sign-in/{link}")))
}

// ---- Sessions --------------------------------------------------------------------------------

fn cookie_name(origin: &str) -> &'static str {
    if origin.starts_with("https://") {
        "__Host-hw_session"
    } else {
        "hw_session"
    }
}

fn cookie(origin: &str, value: &str, max_age: i64) -> HeaderValue {
    let secure = if origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::from_str(&format!(
        "{}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}",
        cookie_name(origin)
    ))
    .expect("a cookie is printable")
}

fn session_id(origin: &str, h: &HeaderMap) -> Option<String> {
    let name = cookie_name(origin);
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|c| c.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, v)| *k == name && crate::inbox::token_ok(v))
        .map(|(_, v)| v.to_owned())
}

/// What a request's session is kept as.
pub(crate) fn session_hash(origin: &str, h: &HeaderMap) -> Option<[u8; 32]> {
    session_id(origin, h).map(|id| hash(&id))
}

/// The person a session cookie belongs to, read fresh from `people` on every request, and the
/// cookie to send again when the session's 30 days were moved on.
pub async fn person(
    s: &AppState,
    h: &HeaderMap,
) -> Result<Option<(Person, Option<HeaderValue>)>, db::DbError> {
    let Some(id) = session_id(&s.origin, h) else {
        return Ok(None);
    };
    let now = now_ms();
    let key = hash(&id);
    let found =
        s.db.call(move |c| {
            let row: Option<(String, String, String, i64)> = c
                .query_row(
                    "SELECT p.email, p.role, coalesce(nullif(st.name, ''), p.email), s.expires_at
                     FROM sessions s JOIN people p ON p.id = s.person_id AND p.removed_at IS NULL
                     LEFT JOIN staff st ON st.email = p.email
                     WHERE s.hash = ?1 AND s.expires_at > ?2",
                    params![key.as_slice(), now],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            // Moved on at most once a day, so a page view is not a write.
            let slide = row.as_ref().is_some_and(|r| r.3 < now + SESSION_LIFE - DAY);
            if slide {
                c.execute(
                    "UPDATE sessions SET expires_at = ?1 WHERE hash = ?2",
                    params![now + SESSION_LIFE, key.as_slice()],
                )?;
            }
            Ok(row.map(|r| (r, slide)))
        })
        .await?;
    Ok(found.and_then(|((email, role, name, _), slide)| {
        let person = Person {
            email,
            name,
            role: role_of(&role)?,
            agent: None,
            own_session: true,
        };
        let again = slide.then(|| cookie(&s.origin, &id, SESSION_LIFE / 1000));
        Some((person, again))
    }))
}

// ---- The sign-in pages -----------------------------------------------------------------------

static STYLE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}form{{display:grid;gap:12px;text-align:left}}label{{font-weight:500}}input{{font:inherit;padding:10px 12px;min-height:44px;border:1px solid #8c8c8c;border-radius:6px;background:inherit;color:inherit}}input:focus-visible{{outline:2px solid #8a4e00;outline-offset:1px}}p{{margin:16px 0 0}}a{{color:inherit;display:inline-block;padding:10px}}",
        crate::public::STYLE
    )
});
static CSP: LazyLock<HeaderValue> = LazyLock::new(|| policy(&STYLE, None));

fn page(status: StatusCode, body: Markup) -> Response {
    document(
        status,
        "Sign in · HighWest",
        STYLE.as_str(),
        None,
        CSP.clone(),
        body,
    )
}

fn ask_markup(note: Option<&str>) -> Markup {
    html! {
        h1 { "Sign in to HighWest" }
        @if let Some(note) = note { p role="status" { (note) } }
        form method="post" action="/sign-in" {
            label for="email" { "Email" }
            input id="email" name="email" type="email" autocomplete="email" required maxlength="320";
            button type="submit" { "Email me a link" }
        }
    }
}

pub async fn sign_in_page() -> Response {
    page(StatusCode::OK, ask_markup(None))
}

#[derive(Deserialize)]
pub struct AskForm {
    #[serde(default)]
    email: String,
    /// The whole emailed link, pasted.
    #[serde(default)]
    link: String,
}

enum Asked {
    NoEmail,
    /// The answer is the same whether or not a link is made.
    Done(Option<(send::Opened, String, String)>),
}

pub async fn ask(State(s): S, h: HeaderMap, Form(f): Form<AskForm>) -> Response {
    if !same_origin(&h, &s.origin) {
        return bare(
            StatusCode::FORBIDDEN,
            "This came from another site, so nothing was saved.",
        );
    }
    if !f.link.is_empty() {
        return match f.link.trim().rsplit_once("/sign-in/") {
            Some((_, link)) if crate::inbox::token_ok(link) => {
                Redirect::to(&format!("/sign-in/{link}")).into_response()
            }
            _ => gone(),
        };
    }
    let Some(email) = email_ok(&f.email) else {
        return page(
            StatusCode::BAD_REQUEST,
            ask_markup(Some("Enter your email address.")),
        );
    };
    let now = now_ms();
    let (seal, endpoints) = (s.seal.clone(), s.endpoints.clone());
    let asked = s
        .db
        .call(move |c| {
            let Some(opened) = send::open(c, "email", seal.as_ref(), &endpoints, now)? else {
                return Ok(Asked::NoEmail);
            };
            let tx = c.unchecked_transaction()?;
            prune(&tx, now)?;
            let person: Option<i64> = tx
                .query_row(
                    "SELECT id FROM people WHERE email = ?1 AND removed_at IS NULL",
                    [&email],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(person) = person else {
                return Ok(Asked::Done(None));
            };
            let (mine, all): (i64, i64) = tx.query_row(
                "SELECT count(*) FILTER (WHERE person_id = ?1), count(*) FROM sign_in_links
                 WHERE setup = 0 AND created_at > ?2",
                params![person, now - HOUR],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if mine >= PER_PERSON || all >= PER_INSTALL {
                return Ok(Asked::Done(None));
            }
            let link = token();
            tx.execute(
                "INSERT INTO sign_in_links (hash, person_id, setup, created_at, expires_at) VALUES (?1, ?2, 0, ?3, ?4)",
                params![hash(&link).as_slice(), person, now, now + LINK_LIFE],
            )?;
            tx.commit()?;
            Ok(Asked::Done(Some((opened, email, link))))
        })
        .await;
    match asked {
        Ok(Asked::NoEmail) => page(StatusCode::OK, html! { h1 { (NO_EMAIL) } }),
        Ok(Asked::Done(made)) => {
            if let Some((opened, to, link)) = made {
                // Sent after answering, so how long a provider takes tells nobody who is here.
                let url = format!("{}/sign-in/{link}", s.origin);
                tokio::spawn(mail(opened, to, url, now));
            }
            page(
                StatusCode::OK,
                html! {
                    h1 { (SENT) }
                    p { a href="/sign-in" { "Use another address" } }
                    // A link opened on an iPhone opens Safari, which signs in Safari alone.
                    p { "Opened HighWest from your Home Screen? Copy the link in the email and paste it here." }
                    form method="post" action="/sign-in" {
                        label for="link" { "Link from the email" }
                        input id="link" name="link" type="url" autocomplete="off" required maxlength="500";
                        button type="submit" { "Continue" }
                    }
                },
            )
        }
        Err(_) => oops(),
    }
}

/// The sign-in email, through the one provider call every email uses. The person asked for it
/// and it holds nothing anyone typed, so nothing waits for approval, and it never enters the
/// outbox: the link would be kept there in the clear.
async fn mail(opened: send::Opened, to: String, url: String, now: i64) {
    let job = send::Job {
        id: 0,
        queue: send::Queue::Notices,
        our_id: crate::email::random_token(),
        media_url: None,
        to,
        subject: "Your HighWest sign-in link".into(),
        text: format!(
            "Use this link to sign in to HighWest. It works once, within 15 minutes:\n\n{url}\n\nIf you didn't ask for it, you can ignore this email."
        ),
        html: None,
        unsubscribe_url: String::new(),
        hook_url: String::new(),
        thread: None,
        provider: opened.provider,
        settings: opened.settings,
    };
    let sent = tokio::task::spawn_blocking(move || send::call(&job, now)).await;
    if !matches!(sent, Ok(send::Outcome::Sent(_))) {
        eprintln!("a sign-in email may not have been sent");
    }
}

fn link_row(c: &Connection, link: &str, now: i64) -> rusqlite::Result<Option<(i64, bool)>> {
    c.query_row(
        "SELECT l.person_id, l.setup FROM sign_in_links l
         JOIN people p ON p.id = l.person_id AND p.removed_at IS NULL
         WHERE l.hash = ?1 AND l.used_at IS NULL AND l.expires_at > ?2",
        params![hash(link).as_slice(), now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// The app's own style files need a session, so this page carries its style with it.
pub fn signed_out() -> Response {
    page(
        StatusCode::UNAUTHORIZED,
        html! { h1 { "You're signed out." } p { a href="/sign-in" { "Sign in" } } },
    )
}

fn gone() -> Response {
    page(
        StatusCode::NOT_FOUND,
        html! { h1 { (GONE) } p { a href="/sign-in" { "Sign in" } } },
    )
}

/// A mail scanner may open the link: only the button below uses it.
pub async fn link_page(State(s): S, Path(link): Path<String>) -> Response {
    let now = now_ms();
    match s.db.call(move |c| link_row(c, &link, now)).await {
        Ok(Some(_)) => page(
            StatusCode::OK,
            html! {
                h1 { "Sign in to HighWest" }
                // It posts back to this address, so the link is never written out.
                form method="post" {
                    input type="hidden" name="n" value=(token());
                    button type="submit" { "Sign in" }
                }
            },
        ),
        Ok(None) => gone(),
        Err(_) => oops(),
    }
}

/// How long a second click on the same button still signs in.
const SECOND_CLICK: i64 = 60_000;

#[derive(Deserialize)]
pub struct Showing {
    /// Random, new each time the page with the button is shown. Posted, never in the address: with
    /// the link it makes the session, and addresses are kept in logs and browser histories.
    #[serde(default)]
    n: String,
}

pub async fn follow(
    State(s): S,
    h: HeaderMap,
    Path(link): Path<String>,
    page: Result<Form<Showing>, FormRejection>,
) -> Response {
    if !same_origin(&h, &s.origin) {
        return bare(
            StatusCode::FORBIDDEN,
            "This came from another site, so nothing was saved.",
        );
    }
    let now = now_ms();
    // A second click drops the first answer and its cookie, and the link is spent by then. One
    // showing of the page always makes the same session, so that click, within a minute, gets the cookie again.
    let id = match page {
        Ok(Form(page)) if crate::inbox::token_ok(&page.n) => {
            B64.encode(hash(&format!("{link}.{}", page.n)))
        }
        _ => token(),
    };
    let key = hash(&id);
    let made = s
        .db
        .call(move |c| {
            let tx = c.unchecked_transaction()?;
            let Some((person, setup)) = link_row(&tx, &link, now)? else {
                return tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM sessions WHERE hash = ?1 AND created_at > ?2)",
                    params![key.as_slice(), now - SECOND_CLICK],
                    |r| r.get(0),
                );
            };
            tx.execute(
                "UPDATE sign_in_links SET used_at = ?1 WHERE hash = ?2",
                params![now, hash(&link).as_slice()],
            )?;
            tx.execute(
                "INSERT INTO sessions (hash, person_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
                params![key.as_slice(), person, now, now + SESSION_LIFE],
            )?;
            let admin: bool = tx.query_row(
                "SELECT role = 'admin' FROM people WHERE id = ?1",
                [person],
                |r| r.get(0),
            )?;
            // An admin is in, by either kind of link: the log needs to hold a way in no longer.
            if setup || admin {
                db::set_setting(&tx, SETUP_PENDING, "")?;
                tx.execute(
                    "DELETE FROM sign_in_links WHERE setup = 1 AND used_at IS NULL",
                    [],
                )?;
            }
            tx.commit()?;
            Ok(true)
        })
        .await;
    match made {
        Ok(true) => (
            [(
                header::SET_COOKIE,
                cookie(&s.origin, &id, SESSION_LIFE / 1000),
            )],
            Redirect::to("/today"),
        )
            .into_response(),
        Ok(false) => gone(),
        Err(_) => oops(),
    }
}

pub async fn sign_out(State(s): S, h: HeaderMap) -> Response {
    if let Some(id) = session_id(&s.origin, &h) {
        let key = hash(&id);
        let gone =
            s.db.call(move |c| c.execute("DELETE FROM sessions WHERE hash = ?1", [key.as_slice()]))
                .await;
        if gone.is_err() {
            return oops();
        }
    }
    (
        [(header::SET_COOKIE, cookie(&s.origin, "", 0))],
        Redirect::to("/sign-in"),
    )
        .into_response()
}

// ---- Settings, People ------------------------------------------------------------------------

struct Row {
    id: i64,
    email: String,
    role: String,
    added_by: String,
    added_at: i64,
    sessions: Vec<i64>,
    /// Working API keys they made.
    keys: i64,
}

/// Working keys made by someone. Removing them leaves these working.
fn keys_of(c: &Connection, email: &str) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM api_keys WHERE created_by = ?1 AND revoked_at IS NULL",
        [email],
        |r| r.get(0),
    )
}

fn keys_line(n: i64, when: &str) -> Markup {
    let (keys, keep) = if n == 1 {
        ("key", "keeps")
    } else {
        ("keys", "keep")
    };
    html! {
        (n) " API " (keys) " they made " (keep) " working" (when) " until revoked. "
        a href="/settings/apps#keys" { "See keys" }
    }
}

/// Everyone, the time zone, and whether sign-in links can be emailed. `api`: keys work here.
fn people(c: &Connection, api: bool) -> rusqlite::Result<(Vec<Row>, String, bool)> {
    let mut rows: Vec<Row> = c
        .prepare(
            "SELECT id, email, role, added_by, added_at FROM people WHERE removed_at IS NULL ORDER BY email",
        )?
        .query_map([], |r| {
            Ok(Row {
                id: r.get(0)?,
                email: r.get(1)?,
                role: r.get(2)?,
                added_by: r.get(3)?,
                added_at: r.get(4)?,
                sessions: Vec::new(),
                keys: 0,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut st = c.prepare(
        "SELECT created_at FROM sessions WHERE person_id = ?1 AND expires_at > ?2 ORDER BY created_at DESC",
    )?;
    for row in &mut rows {
        row.sessions = st
            .query_map(params![row.id, now_ms()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if api {
            row.keys = keys_of(c, &row.email)?;
        }
    }
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let mail = email::active(c, "email")?.is_some_and(|conn| conn.state == "connected");
    Ok((rows, zone, mail))
}

const ROLES: [(&str, &str); 3] = [
    ("viewer", "Viewer"),
    ("member", "Member"),
    ("admin", "Admin"),
];

fn role_select(id: &str, chosen: &str) -> Markup {
    html! {
        select.select id=(id) name="role" {
            @for (value, label) in ROLES {
                option value=(value) selected[value == chosen] { (label) }
            }
        }
    }
}

fn people_markup(
    me: &Person,
    h: &HeaderMap,
    rows: &[Row],
    zone: &str,
    mail: bool,
    note: Option<Markup>,
    problem: Option<&str>,
) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "People" } }
            @if let Some(note) = note { p.notice role="status" { (note) } }
            @if let Some(msg) = problem {
                div.notice.notice-danger role="alert" { (icon(crate::web::ALERT)) div.notice-body { span.notice-title { (msg) } } }
            }
            @if !mail {
                div.notice.notice-accent role="status" {
                    (icon(crate::web::ALERT))
                    div.notice-body { span.notice-title { "Email isn't connected, so nobody can be sent a sign-in link yet." } }
                    a.btn href="/settings/email" { "Connect email" }
                }
            }
            section.section {
                h2.t-section { "Add a person" }
                p.t-meta { "They sign in at " span.mono { "/sign-in" } " with a link emailed to them." }
                form.stack method="post" action="/settings/people" {
                    div.field {
                        label for="email" { "Email" }
                        input.input id="email" name="email" type="email" autocomplete="off" maxlength="320" required;
                    }
                    div.field {
                        label for="role" { "Role" }
                        (role_select("role", "member"))
                    }
                    div.form-actions { button.btn.btn-primary type="submit" { "Add" } }
                }
            }
            section.section {
                h2.t-section { "Everyone who can sign in" }
                div.rows {
                    @for p in rows {
                        div.row.inbox-row {
                            div.row-main {
                                span.row-title { span { (p.email) } }
                                span.row-sub.row-to {
                                    @if p.added_by == "HW_ADMIN_EMAIL" { "First admin, added at setup on " } @else { "Added by " (p.added_by) " on " }
                                    (time::moment_label(p.added_at, zone))
                                }
                                @if p.sessions.is_empty() {
                                    span.row-sub.row-to { "Not signed in" }
                                }
                                @for at in &p.sessions {
                                    span.row-sub.row-to { "Signed in since " (time::moment_label(*at, zone)) }
                                }
                                @if p.keys > 0 { span.row-sub.row-to { (keys_line(p.keys, " after removal,")) } }
                                form.inline-form method="post" action=(format!("/settings/people/{}", p.id)) {
                                    label.sr for=(format!("role-{}", p.id)) { "Role of " (p.email) }
                                    (role_select(&format!("role-{}", p.id), &p.role))
                                    button.btn.btn-sm type="submit" { "Change role" }
                                }
                            }
                            div.row-end {
                                @if !p.sessions.is_empty() {
                                    form method="post" action=(format!("/settings/people/{}/sign-out", p.id)) {
                                        button.btn.btn-sm type="submit" aria-label=(format!("Sign {} out everywhere", p.email)) { "Sign out everywhere" }
                                    }
                                }
                                form method="post" action=(format!("/settings/people/{}/remove", p.id)) {
                                    button.btn.btn-sm.btn-danger type="submit" aria-label=(format!("Remove {}", p.email)) { "Remove" }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/settings/people",
        "People",
        &[("Settings", "/settings"), ("People", "/settings/people")],
        body,
    )
}

async fn people_page_with(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    status: StatusCode,
    note: Option<&str>,
    removed: Option<i64>,
    problem: Option<&str>,
) -> Response {
    let api = s.public_api;
    let loaded = s.db.call(move |c| {
        let left = match removed.filter(|_| api) {
            Some(id) => c
                .query_row(
                    "SELECT email FROM people WHERE id = ?1 AND removed_at IS NOT NULL",
                    [id],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .map_or(Ok(0), |email| keys_of(c, &email))?,
            None => 0,
        };
        Ok((people(c, api)?, left))
    });
    match loaded.await {
        Ok(((rows, zone, mail), left)) => (
            status,
            people_markup(
                me,
                h,
                &rows,
                &zone,
                mail,
                note.map(|n| html! { span { (n) @if left > 0 { " " (keys_line(left, "")) } } }),
                problem,
            ),
        )
            .into_response(),
        Err(_) => oops(),
    }
}

#[derive(Deserialize)]
pub struct PeopleQuery {
    done: Option<String>,
    /// Who was removed.
    id: Option<i64>,
}

pub async fn people_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<PeopleQuery>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let note = match q.done.as_deref() {
        Some("added") => Some("Added."),
        Some("role") => Some("Role changed."),
        Some("removed") => Some("Removed. They were signed out."),
        Some("signed-out") => Some("Signed out everywhere."),
        _ => None,
    };
    people_page_with(&s, &me, &h, StatusCode::OK, note, q.id, None).await
}

#[derive(Deserialize)]
pub struct PersonForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    role: String,
}

enum Changed {
    Done(&'static str),
    /// Who, and unless they were removed already, their email and the Google token kept for them.
    Removed(i64, Option<(String, Option<Vec<u8>>)>),
    Refused(&'static str),
}

async fn settle(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    work: impl FnOnce(&Connection) -> rusqlite::Result<Changed> + Send + 'static,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match s.db.call(move |c| work(c)).await {
        Ok(Changed::Done(what)) => {
            Redirect::to(&format!("/settings/people?done={what}")).into_response()
        }
        Ok(Changed::Removed(id, kept)) => {
            if let Some((email, sealed)) = kept {
                google_ui::drop_token(s, &email, sealed).await;
            }
            Redirect::to(&format!("/settings/people?done=removed&id={id}")).into_response()
        }
        Ok(Changed::Refused(why)) => {
            people_page_with(
                s,
                me,
                h,
                StatusCode::UNPROCESSABLE_ENTITY,
                None,
                None,
                Some(why),
            )
            .await
        }
        Err(_) => oops(),
    }
}

pub async fn add_person(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<PersonForm>,
) -> Response {
    let by = me.email.clone();
    settle(&s, &me, &h, move |c| {
        let Some(email) = email_ok(&f.email) else {
            return Ok(Changed::Refused("Enter an email address."));
        };
        if role_of(&f.role).is_none() {
            return Ok(Changed::Refused("Pick a role."));
        }
        let added = c.execute(
            "INSERT INTO people (email, role, added_by, added_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO NOTHING",
            params![email, f.role, by, now_ms()],
        )?;
        Ok(if added == 1 {
            Changed::Done("added")
        } else {
            Changed::Refused("That person can already sign in.")
        })
    })
    .await
}

/// Whether taking admin away from `id` would leave nobody who is one.
fn last_admin(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM people WHERE id = ?1 AND role = 'admin' AND removed_at IS NULL)
            AND (SELECT count(*) FROM people WHERE role = 'admin' AND removed_at IS NULL) <= 1",
        [id],
        |r| r.get(0),
    )
}

/// A tool they approved that has not collected its key yet doesn't get one.
fn end_approvals(c: &Connection, id: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM oauth_codes WHERE used_at IS NULL
           AND person = (SELECT email FROM people WHERE id = ?1)",
        [id],
    )?;
    Ok(())
}

pub async fn change_role(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<PersonForm>,
) -> Response {
    settle(&s, &me, &h, move |c| {
        if role_of(&f.role).is_none() {
            return Ok(Changed::Refused("Pick a role."));
        }
        let tx = c.unchecked_transaction()?;
        if f.role != "admin" && last_admin(&tx, id)? {
            return Ok(Changed::Refused(ONE_ADMIN));
        }
        tx.execute(
            "UPDATE people SET role = ?1 WHERE id = ?2 AND removed_at IS NULL",
            params![f.role, id],
        )?;
        if f.role != "admin" {
            end_approvals(&tx, id)?;
        }
        tx.commit()?;
        Ok(Changed::Done("role"))
    })
    .await
}

pub async fn remove_person(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let actor = actor_of(&me);
    settle(&s, &me, &h, move |c| {
        let now = now_ms();
        let tx = c.unchecked_transaction()?;
        if last_admin(&tx, id)? {
            return Ok(Changed::Refused(ONE_ADMIN));
        }
        let email: Option<String> = tx
            .query_row(
                "UPDATE people SET removed_at = ?1 WHERE id = ?2 AND removed_at IS NULL RETURNING email",
                params![now, id],
                |r| r.get(0),
            )
            .optional()?;
        // Removed already, perhaps from an older tab: they may be back under a new row.
        let Some(email) = email else {
            return Ok(Changed::Removed(id, None));
        };
        tx.execute("DELETE FROM sessions WHERE person_id = ?1", [id])?;
        tx.execute("DELETE FROM sign_in_links WHERE person_id = ?1", [id])?;
        end_approvals(&tx, id)?;
        // Nobody new is booked with them; bookings they hold wait on Today for someone else.
        tx.execute(
            "UPDATE calendar_people SET takes_bookings = 0 WHERE email = ?1",
            [&email],
        )?;
        let sealed = google::let_go(&tx, &email, &actor, now)?;
        tx.commit()?;
        Ok(Changed::Removed(id, Some((email, sealed))))
    })
    .await
}

pub async fn sign_out_everywhere(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    settle(&s, &me, &h, move |c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM sessions WHERE person_id = ?1", [id])?;
        // Used, not deleted, so the hourly limits still count them.
        tx.execute(
            "UPDATE sign_in_links SET used_at = ?1 WHERE person_id = ?2 AND used_at IS NULL",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(Changed::Done("signed-out"))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_kept_lowercased_and_whole() {
        assert_eq!(
            email_ok("  Ada@Example.COM ").as_deref(),
            Some("ada@example.com")
        );
        for bad in [
            "",
            "ada",
            "@example.com",
            "ada@",
            "a b@example.com",
            "a@b@c",
        ] {
            assert_eq!(email_ok(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_two_sign_in_paths_are_open() {
        assert!(public("/sign-in"));
        assert!(public("/sign-in/abc_DEF-123"));
        for closed in [
            "/sign-in/",
            "/sign-in/a/b",
            "/sign-in/a%2F",
            "/sign-inx",
            "/sign-out",
        ] {
            assert!(!public(closed), "{closed}");
        }
    }

    #[test]
    fn the_mode_is_off_unless_named() {
        assert_eq!(mode(""), Some(false));
        assert_eq!(mode("built-in"), Some(true));
        assert_eq!(mode("builtin"), None);
    }
}
