//! The calendar screens. Roles are checked here; every rule about
//! time lives in `calendar`.

use crate::auth::{Person, Role};
use crate::calendar::{self, Entry, Refusal};
use crate::google::{self, Seen};
use crate::web::{
    DOTS, actor_of, bare, clean, icon, oops, shell, shown_phone, theme_of, typed_phone, valid_email,
};
use crate::{AppState, db, google_ui, now_ms, time};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{ToSpan, ZonedDateTime};
use maud::{Markup, html};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";
const PLUS: &str = "M12 5v14M5 12h14";
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
const CLOCKS_CHANGE: &str = "That time doesn't exist on that day because the clocks change.";

pub(crate) fn viewer_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "You can see the calendar but not change it.",
    )
}

fn types_refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "Only an admin can manage booking types.",
    )
}

fn own_only() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "Only an admin can change someone else's calendar.",
    )
}

fn gone() -> Response {
    bare(StatusCode::NOT_FOUND, "This page doesn't exist.")
}

fn may_change(me: &Person, person: &str) -> bool {
    me.role == Role::Admin || me.email == person
}

fn status_of(r: &Refusal) -> StatusCode {
    match r.field {
        "time" | "from" | "form" => StatusCode::CONFLICT,
        "google" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

fn notice(problem: Option<&Refusal>) -> Markup {
    html! {
        @if let Some(p) = problem {
            div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (p.message) } } }
        }
    }
}

/// Nobody listed takes bookings: what to do about it, and the way there. `listed` is who is on
/// the booking type; an admin can change any of them, anyone else only themselves.
fn nobody_takes(me: &Person, type_id: i64, listed: &[String], refused: bool) -> Markup {
    let admin = me.role == Role::Admin;
    let who = listed
        .iter()
        .find(|p| **p == me.email)
        .or_else(|| listed.first().filter(|_| admin));
    let (title, todo, link) = if listed.is_empty() {
        (
            "Nobody is on this booking type.",
            if admin {
                "Add someone to it."
            } else {
                "Ask an admin to add someone to it."
            },
            admin.then(|| (format!("/calendar/types/{type_id}"), "Open booking type")),
        )
    } else {
        (
            calendar::NOBODY_TAKES,
            if who.is_some() {
                "Turn on Takes bookings in Hours."
            } else {
                "Ask an admin to turn on Takes bookings in Hours."
            },
            who.map(|who| {
                let who = crate::web::url_encode(who);
                (format!("/calendar/hours?who={who}"), "Open Hours")
            }),
        )
    };
    html! {
        div.notice.notice-danger[refused].notice-accent[!refused] role=(if refused { "alert" } else { "status" }) {
            (icon(ALERT))
            div.notice-body {
                span.notice-title { (title) }
                span { (todo) }
            }
            @if let Some((href, label)) = link {
                a.btn.btn-sm href=(href) { (label) }
            }
        }
    }
}

fn bad(problem: Option<&Refusal>, field: &str) -> Option<&'static str> {
    problem.is_some_and(|p| p.field == field).then_some("true")
}

// ---- Clock words --------------------------------------------------------------------------

fn hm(z: &ZonedDateTime) -> String {
    format!("{:02}:{:02}", z.hour(), z.minute())
}

/// A time as it is read; `hm` is what a time box takes.
fn clock(z: &ZonedDateTime) -> String {
    z.strftime(time::CLOCK).to_string()
}

/// "Mon 8 Mar 2027, 9:00 AM to 9:30 AM EST", or both ends in full over more than one day.
fn when_words(start: i64, end: i64, tz: &TimeZone) -> String {
    let (a, b) = (calendar::zoned(start, tz), calendar::zoned(end, tz));
    if a.date() == b.date() && a.offset() == b.offset() {
        format!(
            "{}, {} {}",
            a.strftime("%a %-d %b %Y"),
            span_words(start, end, tz),
            calendar::zone_after(&a)
        )
    } else {
        format!(
            "{} to {}",
            calendar::moment(start, tz),
            calendar::moment(end, tz)
        )
    }
}

/// "9:00 AM to 9:30 AM", naming the zone on both when the clocks change between them.
fn span_words(start: i64, end: i64, tz: &TimeZone) -> String {
    let (a, b) = (calendar::zoned(start, tz), calendar::zoned(end, tz));
    if a.offset() == b.offset() {
        format!("{} to {}", clock(&a), clock(&b))
    } else {
        format!(
            "{} {} to {} {}",
            clock(&a),
            a.strftime("%Z"),
            clock(&b),
            b.strftime("%Z")
        )
    }
}

/// Which zone the times are in, or where to choose one.
pub(crate) fn zone_line(me: &Person, zone: &str) -> Markup {
    html! {
        @if zone != time::UNCHOSEN_ZONE {
            @if me.role == Role::Admin { a.link href="/settings" { (time::zone_words(zone)) } }
            @else { (time::zone_words(zone)) }
        }
        @else if me.role == Role::Admin { a href="/settings" { "Choose your time zone" } }
        @else { "Times are in universal time until an admin chooses the time zone." }
    }
}

fn parse_clock(raw: &str) -> Option<(i8, i8)> {
    let mut parts = raw.split(':');
    let two = |p: Option<&str>| {
        p.filter(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|p| p.parse::<i8>().ok())
    };
    let (h, m) = (two(parts.next())?, two(parts.next())?);
    ((0..24).contains(&h) && (0..60).contains(&m)).then_some((h, m))
}

fn parse_date(raw: &str) -> Option<Date> {
    time::date_from_input(raw)
        .ok()
        .filter(|d| calendar::monday(*d).is_some())
}

/// The date and time boxes of a booking as an instant.
fn parse_start(date: &str, clock: &str, tz: &TimeZone) -> Result<i64, Refusal> {
    let refusal = |field, message: &str| Refusal {
        field,
        message: message.to_owned(),
        customer_limit: false,
    };
    let date = parse_date(date).ok_or_else(|| refusal("date", "Pick a date."))?;
    let (h, m) = parse_clock(clock).ok_or_else(|| refusal("time", "Pick a time."))?;
    calendar::clock(date, h as u16 * 60 + m as u16, tz)
        .ok_or_else(|| refusal("time", CLOCKS_CHANGE))
}

fn parse_local(raw: &str) -> Option<DateTime> {
    let (date, clock) = raw.split_once('T')?;
    let (h, m) = parse_clock(clock)?;
    Some(parse_date(date)?.at(h, m, 0, 0))
}

// ---- The week -----------------------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct WeekQuery {
    week: Option<String>,
    #[serde(default)]
    who: String,
    saved: Option<String>,
    /// The booking just changed, to say which of its emails will not go.
    mail: Option<i64>,
    /// Its customer was meant to hear.
    #[serde(default)]
    told: bool,
}

struct Week {
    me: Person,
    monday: Date,
    this: bool,
    /// "", "me" or an email, as picked.
    who: String,
    tz: TimeZone,
    entries: Vec<Entry>,
    staff: Vec<db::StaffRow>,
    /// No booking type exists yet.
    no_types: bool,
    /// At least one booking type is on.
    any_on: bool,
    /// The reader has a Google connection, which a viewer reaches through Hours to remove.
    connected: bool,
    /// A change to the calendar was just saved.
    saved: bool,
    /// And it left a booking outside its person's working hours.
    outside: bool,
    /// What became of the booking just changed, as a sentence.
    what: String,
    /// And these of its emails will not go, and why.
    unsent: Vec<String>,
    /// As `Today::google`; read for the week itself, not behind a panel.
    broken: Vec<(String, String, bool)>,
}

fn load_week(
    c: &Connection,
    me: Person,
    day: Option<Date>,
    who: String,
    now: i64,
) -> rusqlite::Result<Week> {
    let tz = calendar::zone(c)?;
    let today = calendar::zoned(now, &tz).date();
    let monday = day
        .and_then(calendar::monday)
        .or_else(|| calendar::monday(today))
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let from = midnight(monday, &tz)?;
    let to = midnight(monday.saturating_add(7.days()), &tz)?;
    let only = match who.as_str() {
        "" | "everyone" => None,
        "me" => Some(me.email.as_str()),
        email => Some(email),
    };
    let entries = calendar::between(c, from, to, only)?;
    let types = calendar::booking_types(c)?;
    Ok(Week {
        no_types: types.is_empty(),
        any_on: types.iter().any(|t| t.fields.enabled),
        connected: google::linked(c, &me.email)?.is_some(),
        saved: false,
        outside: false,
        what: String::new(),
        unsent: Vec::new(),
        broken: Vec::new(),
        this: calendar::monday(today) == Some(monday),
        monday,
        who,
        tz,
        entries,
        staff: db::staff_list(c)?,
        me,
    })
}

fn midnight(date: Date, tz: &TimeZone) -> rusqlite::Result<i64> {
    date.at(0, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .map(|z| z.timestamp().as_millisecond())
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

impl Week {
    fn zone_name(&self) -> &str {
        self.tz.iana_name().unwrap_or("Etc/UTC")
    }

    fn who_query(&self) -> String {
        match self.who.as_str() {
            "" | "everyone" => String::new(),
            who => format!("&who={}", crate::web::url_encode(who)),
        }
    }

    fn href(&self, monday: Date) -> String {
        format!(
            "/calendar?week={}{}",
            time::date_string(monday),
            self.who_query()
        )
    }

    fn here(&self) -> String {
        self.href(self.monday)
    }

    fn entry_href(&self, id: i64) -> String {
        format!(
            "/calendar/bookings/{id}?week={}{}",
            time::date_string(self.monday),
            self.who_query()
        )
    }
}

/// What one card says about the time on `[day, next)`.
fn card_time(e: &Entry, day: i64, next: i64, tz: &TimeZone) -> String {
    match (e.start <= day, e.end >= next) {
        (true, true) => "All day".to_owned(),
        _ if e.start < day => format!("Until {}", clock(&calendar::zoned(e.end, tz))),
        _ if e.end > next => format!("From {}", clock(&calendar::zoned(e.start, tz))),
        _ => {
            // A week's narrow column: "9:00–9:30 AM".
            let (a, b) = (calendar::zoned(e.start, tz), calendar::zoned(e.end, tz));
            if a.offset() != b.offset() {
                span_words(e.start, e.end, tz)
            } else if a.strftime("%p").to_string() == b.strftime("%p").to_string() {
                format!("{}\u{2013}{}", a.strftime("%-I:%M"), clock(&b))
            } else {
                format!("{}\u{2013}{}", clock(&a), clock(&b))
            }
        }
    }
}

/// Whose calendar the week shows.
fn whose(w: &Week, week: &str) -> Markup {
    let at = |who: &str| format!("/calendar?week={week}&who={}", crate::web::url_encode(who));
    let mut options = vec![
        (
            format!("/calendar?week={week}"),
            "Everyone",
            matches!(w.who.as_str(), "" | "everyone"),
        ),
        (at("me"), "Me", w.who == "me"),
    ];
    options.extend(
        w.staff
            .iter()
            .map(|p| (at(&p.email), p.name.as_str(), w.who == p.email)),
    );
    crate::web::pick("Whose calendar", &options)
}

fn card(w: &Week, e: &Entry, day: i64, next: i64) -> Markup {
    let when = card_time(e, day, next, &w.tz);
    html! {
        @if e.contact_id.is_some() {
            a.event href=(w.entry_href(e.id)) {
                span.event-time { (when) }
                span.event-who { (shown_phone(&e.contact)) }
                span.t-meta { @if e.no_show { "No-show · " } (e.type_name) " · " (e.person_name) }
            }
        } @else {
            a.event.event-block href=(w.entry_href(e.id)) {
                span.event-time { (when) }
                span { "Blocked" }
                span.t-meta { @if !e.note.is_empty() { (e.note) " · " } (e.person_name) }
            }
        }
    }
}

fn days(w: &Week) -> Markup {
    let bounds: Vec<i64> = (0..8i64)
        .map(|i| midnight(w.monday.saturating_add(i.days()), &w.tz).unwrap_or_default())
        .collect();
    html! {
        div.week {
            @for i in 0..7usize {
                @let (day, next) = (bounds[i], bounds[i + 1]);
                @let on: Vec<&Entry> = w.entries.iter().filter(|e| e.start < next && e.end > day).collect();
                @let today = (day..next).contains(&now_ms());
                section.day.day-empty[on.is_empty()] aria-current=[today.then_some("date")] {
                    h2.t-label {
                        (calendar::zoned(day, &w.tz).strftime("%a %-d %b").to_string())
                        @if today { " " span.badge.badge-accent { "Today" } }
                    }
                    @for e in on { (card(w, e, day, next)) }
                }
            }
        }
    }
}

fn week_page(w: &Week, h: &HeaderMap, sheet: Option<Markup>) -> Markup {
    let write = w.me.role.can_write();
    let earlier = w.monday.saturating_sub(7.days());
    let later = w.monday.saturating_add(7.days());
    let this = format!("/calendar{}", w.who_query().replacen('&', "?", 1));
    let week = time::date_string(w.monday);
    let body = html! {
        main.page.page-wide {
            div.page-head.cal-head {
                h1.t-page { "Calendars" }
                @if !write && w.connected {
                    div.cal-actions { a.btn href="/calendar/hours" { "Hours" } }
                }
                @if write {
                    @let block = format!("/calendar/block?week={week}");
                    @let types = w.me.role == Role::Admin && !w.no_types;
                    div.cal-actions {
                        a.btn.cal-aside href=(block) { "Block time" }
                        @if types { a.btn.cal-aside href="/calendar/types" { "Booking types" } }
                        a.btn.cal-aside href="/calendar/hours" { "Hours" }
                        details.actions-menu.cal-more {
                            summary.btn.btn-icon aria-label="More actions" { (icon(DOTS)) }
                            div.menu {
                                a.menu-item href=(block) { "Block time" }
                                @if types { a.menu-item href="/calendar/types" { "Booking types" } }
                                a.menu-item href="/calendar/hours" { "Hours" }
                            }
                        }
                        // Until a type exists, adding one is the only next step.
                        @if w.me.role == Role::Admin && w.no_types {
                            a.btn.btn-primary[sheet.is_none()] href="/calendar/types/new" { (icon(PLUS)) "Add booking type" }
                        } @else {
                            a.btn.btn-primary[sheet.is_none() && w.any_on] href=(format!("/calendar/new?week={week}")) { (icon(PLUS)) "New booking" }
                        }
                    }
                }
            }
            @let what = if w.what.is_empty() { "Saved." } else { &w.what };
            @if w.saved && w.unsent.is_empty() {
                p.notice role="status" {
                    (what)
                    @if w.outside { " This booking is outside working hours." }
                }
            } @else if w.saved {
                div.notice.notice-danger role="alert" {
                    (icon(ALERT))
                    div.notice-body {
                        span.notice-title {
                            (what)
                            @if w.outside { " This booking is outside working hours." }
                        }
                        @for line in &w.unsent { span { (line) } }
                    }
                }
            }
            (google_notices(&w.broken, &w.me.email, w.me.role.can_write()))
            div.toolbar {
                div.cal-actions {
                    a.btn href=(w.href(earlier)) aria-label="Previous week" { "‹" }
                    a.btn href=(this) aria-current=[w.this.then_some("page")] { "This week" }
                    a.btn href=(w.href(later)) aria-label="Next week" { "›" }
                    span.t-section { "Week of " (w.monday.strftime("%a %-d %b %Y").to_string()) }
                }
                div.cal-who { (whose(w, &week)) }
            }
            @if w.entries.is_empty() {
                div.state {
                    h2.t-section { "Nothing booked this week" }
                    p.t-meta { "Bookings and blocked time show here." }
                }
            } @else {
                (days(w))
            }
            div.t-meta { (zone_line(&w.me, w.zone_name())) }
            @if sheet.is_none() { (crate::web::first_zone(&w.me, w.zone_name())) }
        }
        @if let Some(sheet) = sheet { (sheet) }
    };
    shell(
        &w.me,
        theme_of(h),
        &w.here(),
        "Calendars",
        &[("Calendars", "/calendar")],
        body,
    )
}

/// `held`: the panel is a refused save drawn again, so Escape must not close over what was typed
/// (hw.js presses a `held` close only once no typed words are left).
fn sheet(label: &str, title: &str, close: &str, held: bool, body: Markup) -> Markup {
    html! {
        aside.deal-sheet.cal-sheet aria-label=(label) tabindex="-1" autofocus {
            div.sheet-head {
                h2.t-object { (title) }
                a.btn.btn-icon href=(close) aria-label="Close" data-close=(if held { "held" } else { "" }) { "×" }
            }
            (body)
        }
    }
}

pub async fn week(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<WeekQuery>,
) -> Response {
    let now = now_ms();
    let day = q.week.as_deref().and_then(parse_date);
    let saved = q.saved.is_some();
    let outside = q.saved.as_deref() == Some("outside");
    let google = s.google.is_set();
    let loaded =
        s.db.call(move |c| {
            let mut w = load_week(c, me, day, q.who, now)?;
            let admin = w.me.role == Role::Admin;
            w.broken = broken_google(c, &w.me.email, admin, google)?;
            if let Some(id) = q.mail.filter(|_| saved) {
                w.unsent = crate::booking_mail::unsent(c, id, q.told, now)?;
                if let Some(e) = calendar::entry(c, id)? {
                    let when = when_words(e.start, e.end, &w.tz);
                    w.what = if e.cancelled {
                        format!("Cancelled {}'s booking, {when}.", e.contact)
                    } else if e.revision == 1 {
                        format!("Booked {}, {when}, with {}.", e.contact, e.person_name)
                    } else {
                        format!(
                            "Saved {}'s booking: {when}, with {}.",
                            e.contact, e.person_name
                        )
                    };
                }
            }
            Ok(w)
        })
        .await;
    match loaded {
        Ok(w) => week_page(
            &Week {
                saved,
                outside,
                ..w
            },
            &h,
            None,
        )
        .into_response(),
        Err(_) => oops(),
    }
}

// ---- New booking --------------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct NewBooking {
    week: String,
    contact_q: String,
    request_key: String,
    type_id: String,
    contact_id: String,
    name: String,
    email: String,
    phone: String,
    person: String,
    date: String,
    time: String,
    email_customer: String,
}

/// The "Email the customer" box, on until a person clears it. Absent while email isn't
/// connected, when there is nothing to send with.
fn email_box(c: &Connection, on: bool) -> rusqlite::Result<Markup> {
    Ok(html! {
        @if crate::engine::connected(c, "email")? {
            label.choice { input.check type="checkbox" name="email_customer" checked[on]; span { "Email the customer" } }
        }
    })
}

/// People who take bookings, for a person picker.
fn takers(c: &Connection, staff: &[db::StaffRow]) -> rusqlite::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for p in staff {
        if calendar::takes_bookings(c, &p.email)? {
            out.push((p.email.clone(), p.name.clone()));
        }
    }
    Ok(out)
}

fn person_select(people: &[(String, String)], chosen: &str, problem: Option<&Refusal>) -> Markup {
    html! {
        div.field {
            label for="person" { "Person" }
            select.select id="person" name="person" aria-invalid=[bad(problem, "person")] {
                option value="" { "Whoever is free" }
                @for (email, name) in people { option value=(email) selected[email == chosen] { (name) } }
            }
        }
    }
}

fn date_time(date: &str, clock: &str, problem: Option<&Refusal>) -> Markup {
    html! {
        div.field {
            label for="date" { "Date" }
            input.input id="date" name="date" type="date" required value=(date) aria-invalid=[bad(problem, "date")];
        }
        div.field {
            label for="time" { "Time" }
            input.input id="time" name="time" type="time" required value=(clock) aria-invalid=[bad(problem, "time")];
        }
    }
}

fn new_sheet(
    c: &Connection,
    w: &Week,
    f: &NewBooking,
    problem: Option<&Refusal>,
) -> rusqlite::Result<Markup> {
    let types: Vec<_> = calendar::booking_types(c)?
        .into_iter()
        .filter(|t| t.fields.enabled)
        .collect();
    let q = f.contact_q.trim().to_owned();
    let searching = !q.is_empty();
    let mut contacts = db::contacts_page(
        c,
        &db::ContactFilter {
            q,
            ..Default::default()
        },
    )?;
    // The list alone does while it can show everyone.
    let search = searching || contacts.len() > db::PAGE;
    contacts.truncate(db::PAGE);
    if let Ok(id) = f.contact_id.parse::<i64>()
        && !contacts.iter().any(|row| row.id == id)
        && let Some(k) = db::contact(c, id)?
    {
        contacts.insert(
            0,
            db::ContactRow {
                id: k.id,
                first_name: k.first_name,
                last_name: k.last_name,
                email: k.email,
                phone: k.phone,
                company: k.company,
                updated_at: k.updated_at,
            },
        );
    }
    let people = takers(c, &w.staff)?;
    let week = time::date_string(w.monday);
    let chosen = types.iter().find(|t| t.id.to_string() == f.type_id);
    let tell = email_box(c, !f.email_customer.is_empty())?;
    let body = html! {
        @match (problem, chosen) {
            (Some(p), Some(t)) if p.field == "takers" => {
                (nobody_takes(&w.me, t.id, &t.fields.people, true))
            }
            _ => { (notice(problem)) }
        }
        @if types.is_empty() {
            p { (if w.no_types { "No booking types yet." } else { "No booking types are on." }) }
            @if w.me.role != Role::Admin {
                p.tertiary { "Ask an admin to add one." }
            } @else if w.no_types {
                div.form-actions { a.btn.btn-primary href="/calendar/types/new" { (icon(PLUS)) "Add booking type" } }
            } @else {
                div.form-actions { a.btn.btn-primary href="/calendar/types" { "Booking types" } }
            }
        } @else {
            // Said before anything is typed, when no booking could be made at all.
            @if problem.is_none() && types.iter().all(|t| !t.staffed) {
                (nobody_takes(&w.me, types[0].id, &types[0].fields.people, false))
            }
            @if search {
                form.cal-actions method="get" action="/calendar/new" {
                    input type="hidden" name="week" value=(week);
                    input.input type="search" name="contact_q" value=(f.contact_q) autocomplete="off" aria-label="Search contacts" placeholder="Search contacts";
                    button.btn type="submit" { "Search" }
                }
            }
            form method="post" action="/calendar/new" {
                input type="hidden" name="request_key" value=(f.request_key);
                input type="hidden" name="week" value=(week);
                div.field {
                    label for="type_id" { "Booking type" }
                    select.select id="type_id" name="type_id" aria-invalid=[bad(problem, "type")] {
                        @for t in &types {
                            option value=(t.id) selected[t.id.to_string() == f.type_id] { (t.fields.name) " (" (t.fields.minutes) " minutes)" }
                        }
                    }
                }
                div.field {
                    label for="contact_id" { "Contact" }
                    select.select id="contact_id" name="contact_id" aria-invalid=[bad(problem, "contact")] {
                        option value="" { "A new contact" }
                        @for k in &contacts {
                            option value=(k.id) selected[k.id.to_string() == f.contact_id] { (crate::web::contact_choice_title(k)) }
                        }
                    }
                }
                // The blank placeholder lets the stylesheet tell an empty box from a typed one.
                div.new-contact {
                    div.field {
                        label for="name" { "Name" }
                        input.input id="name" name="name" maxlength="100" autocomplete="off" placeholder=" " value=(f.name);
                    }
                    div.field {
                        label for="email" { "Email" }
                        input.input id="email" name="email" type="email" maxlength="200" autocomplete="off" placeholder=" " value=(f.email) aria-invalid=[bad(problem, "email")];
                    }
                    div.field {
                        label for="phone" { "Phone" }
                        input.input id="phone" name="phone" type="tel" maxlength="40" autocomplete="off" placeholder=" " value=(f.phone) aria-invalid=[bad(problem, "phone")];
                    }
                }
                (person_select(&people, &f.person, problem))
                (date_time(&f.date, &f.time, problem))
                p.t-meta { "You can book outside working hours. The calendar says so once it's booked." }
                (tell)
                div.form-actions { button.btn.btn-primary type="submit" { "Book" } }
            }
        }
    };
    let held = problem.is_some();
    Ok(sheet("New booking", "New booking", &w.here(), held, body))
}

pub async fn new_booking(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(mut f): Query<NewBooking>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let now = now_ms();
    f.request_key = crate::inbox::random_key();
    f.email_customer = "on".into();
    let loaded =
        s.db.call(move |c| {
            let w = load_week(c, me, parse_date(&f.week), String::new(), now)?;
            if f.date.is_empty() {
                let day = if w.this {
                    calendar::zoned(now, &w.tz).date()
                } else {
                    w.monday
                };
                f.date = time::date_string(day);
            }
            let sheet = new_sheet(c, &w, &f, None)?;
            Ok((w, sheet))
        })
        .await;
    match loaded {
        Ok((w, sheet)) => week_page(&w, &h, Some(sheet)).into_response(),
        Err(_) => oops(),
    }
}

fn customer(f: &NewBooking) -> Result<calendar::Customer, Refusal> {
    let refusal = |field, message: &str| Refusal {
        field,
        message: message.to_owned(),
        customer_limit: false,
    };
    let name = clean(&f.name);
    let email = clean(&f.email).to_lowercase();
    let typed = !(name.is_empty() && email.is_empty() && f.phone.trim().is_empty());
    if !f.contact_id.is_empty() {
        if typed {
            return Err(refusal(
                "contact",
                "Pick a contact or add a new one, not both.",
            ));
        }
        return f
            .contact_id
            .parse()
            .map(calendar::Customer::Existing)
            .map_err(|_| refusal("contact", "Pick a contact."));
    }
    if !email.is_empty() && !valid_email(&email) {
        return Err(refusal("email", "Check the email address."));
    }
    let phone = typed_phone(&f.phone).map_err(|_| refusal("phone", crate::web::CHECK_PHONE))?;
    Ok(calendar::Customer::New {
        name,
        email: (!email.is_empty()).then_some(email),
        phone,
    })
}

pub async fn add_booking(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<NewBooking>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done = google::with(&s, Seen::fresh(), move |c, google| {
        let tz = calendar::zone(c)?;
        let made = (|| {
            let type_id = f.type_id.parse().map_err(|_| Refusal {
                field: "type",
                message: "Pick a booking type.".to_owned(),
                customer_limit: false,
            })?;
            Ok(calendar::Request {
                type_id,
                person: (!f.person.is_empty()).then(|| f.person.clone()),
                start: parse_start(&f.date, &f.time, &tz)?,
                customer: customer(&f)?,
                key: f.request_key.clone(),
                email_customer: !f.email_customer.is_empty(),
            })
        })();
        let made = match made {
            Ok(r) => calendar::book(c, &r, &actor, now, google)?.map(|b| (b, r.start)),
            Err(why) => Err(why),
        };
        match made {
            Ok((booked, start)) => {
                let date = calendar::zoned(start, &tz).date();
                let week = time::date_string(calendar::monday(date).unwrap_or(date));
                Ok(Ok(match booked {
                    calendar::Booked::New(id) => {
                        let to = format!("/calendar?week={week}&saved=1");
                        saying_hours(c, id, saying_mail(to, id, !f.email_customer.is_empty()))?
                    }
                    // Show the booking the first send made.
                    calendar::Booked::Again(id) => {
                        format!("/calendar/bookings/{id}?week={week}")
                    }
                }))
            }
            Err(why) => {
                let mut again = f.clone();
                if why.field == "form" {
                    again.request_key = crate::inbox::random_key();
                }
                let w = load_week(c, me.clone(), parse_date(&f.week), String::new(), now)?;
                let sheet = new_sheet(c, &w, &again, Some(&why))?;
                Ok(Err((status_of(&why), w, sheet)))
            }
        }
    })
    .await;
    match done {
        Ok(Ok(to)) => Redirect::to(&to).into_response(),
        Ok(Err((status, w, sheet))) => (status, week_page(&w, &h, Some(sheet))).into_response(),
        Err(_) => oops(),
    }
}

// ---- One booking or block -----------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct SheetQuery {
    week: Option<String>,
    #[serde(default)]
    who: String,
    #[serde(default, rename = "do")]
    action: String,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Change {
    revision: i64,
    person: String,
    date: String,
    time: String,
    email_customer: String,
}

fn entry_sheet(
    c: &Connection,
    w: &Week,
    e: &Entry,
    action: &str,
    typed: Option<&Change>,
    problem: Option<&Refusal>,
) -> rusqlite::Result<Markup> {
    let write = w.me.role.can_write();
    let path = format!("/calendar/bookings/{}", e.id);
    let view = w.entry_href(e.id);
    if e.contact_id.is_none() {
        let body = html! {
            (notice(problem))
            @if e.cancelled { span.badge { "Removed" } }
            div { (when_words(e.start, e.end, &w.tz)) }
            dl.answers {
                dt { "Person" } dd { (e.person_name) }
                @if !e.note.is_empty() { dt { "Note" } dd { (e.note) } }
            }
            @if !e.cancelled && write && may_change(&w.me, &e.person) {
                form method="post" action=(format!("{path}/remove")) {
                    button.btn.btn-danger-solid type="submit" { "Remove" }
                }
            }
        };
        return Ok(sheet(
            "Blocked time",
            "Blocked",
            &w.here(),
            problem.is_some(),
            body,
        ));
    }
    let needs = !e.cancelled && e.end > now_ms() && !calendar::takes_bookings(c, &e.person)?;
    let listed = match calendar::booking_type(c, e.type_id.unwrap_or_default())? {
        Some(t) => t.fields.people,
        None => Vec::new(),
    };
    let mut people = takers(c, &w.staff)?;
    people.retain(|(email, _)| listed.contains(email));
    let start = calendar::zoned(e.start, &w.tz);
    let emails = crate::booking_mail::lines(c, e.id)?;
    let tell = email_box(c, typed.is_none_or(|t| !t.email_customer.is_empty()))?;
    let f = typed.cloned().unwrap_or_else(|| Change {
        revision: e.revision,
        person: e.person.clone(),
        date: time::date_string(start.date()),
        time: hm(&start),
        email_customer: String::new(),
    });
    let body = html! {
        @match problem {
            Some(p) if p.field == "takers" => {
                (nobody_takes(&w.me, e.type_id.unwrap_or_default(), &listed, true))
            }
            _ => { (notice(problem)) }
        }
        @if e.cancelled { span.badge { "Cancelled" } }
        @if e.no_show { span.badge { "No-show" } }
        @if needs {
            div.notice role="status" { (e.person_name) " doesn't take bookings. This booking needs a new person." }
        }
        div { (when_words(e.start, e.end, &w.tz)) }
        dl.answers {
            dt { "Person" } dd { (e.person_name) }
            dt { "Contact" } dd { a.link href=(format!("/contacts/{}", e.contact_id.unwrap_or_default())) { (shown_phone(&e.contact)) } }
            @if let Some(phone) = &e.phone { dt { "Phone" } dd.mono { (shown_phone(phone)) } }
            @if let Some(email) = &e.email { dt { "Email" } dd.mono { (email) } }
            @if !e.note.is_empty() { dt { "Notes" } dd { (e.note) } }
        }
        @if !emails.is_empty() {
            div.t-section { "Emails" }
            dl.answers {
                @for (what, happened) in &emails { dt { (what) } dd { (happened) } }
            }
        }
        @if write && !e.cancelled {
            @match action {
                "reschedule" => {
                    form method="post" action=(format!("{path}/reschedule")) {
                        input type="hidden" name="revision" value=(e.revision);
                        (person_select(&people, &f.person, problem))
                        (date_time(&f.date, &f.time, problem))
                        div.form-actions {
                            button.btn.btn-primary type="submit" { "Reschedule" }
                            a.btn href=(view) { "Back" }
                        }
                    }
                }
                "cancel" => {
                    div.t-section { "Cancel this booking?" }
                    form method="post" action=(format!("{path}/cancel")) {
                        input type="hidden" name="revision" value=(e.revision);
                        (tell)
                        div.form-actions {
                            button.btn.btn-danger-solid type="submit" { "Cancel booking" }
                            a.btn href=(view) { "Keep booking" }
                        }
                    }
                }
                _ => {
                    div.form-actions {
                        a.btn href=(format!("{view}&do=reschedule")) { "Reschedule" }
                        a.btn href=(format!("{view}&do=cancel")) { "Cancel booking" }
                    }
                    @if e.start <= now_ms() {
                        form.form-actions method="post" action=(format!("{path}/no-show")) {
                            input type="hidden" name="missed" value=(if e.no_show { "no" } else { "yes" });
                            button.btn type="submit" { @if e.no_show { "Undo no-show" } @else { "Mark as no-show" } }
                        }
                        @if e.no_show {
                            p.t-meta { "Undoing it stops any workflow it started." }
                        } @else if calendar::told_no_show(c, e)? {
                            p.t-meta { "Marked and undone before. Marking it again won't start a workflow a second time." }
                        }
                    }
                }
            }
        }
    };
    let held = problem.is_some();
    Ok(sheet("Booking", &e.type_name, &w.here(), held, body))
}

/// The week a booking is in, with its sheet open.
fn open_entry(
    c: &Connection,
    me: Person,
    id: i64,
    q: &SheetQuery,
    typed: Option<&Change>,
    problem: Option<&Refusal>,
    now: i64,
) -> rusqlite::Result<Option<(Week, Markup)>> {
    let Some(e) = calendar::entry(c, id)? else {
        return Ok(None);
    };
    let tz = calendar::zone(c)?;
    let day = q
        .week
        .as_deref()
        .and_then(parse_date)
        .unwrap_or_else(|| calendar::zoned(e.start, &tz).date());
    let w = load_week(c, me, Some(day), q.who.clone(), now)?;
    let sheet = entry_sheet(c, &w, &e, &q.action, typed, problem)?;
    Ok(Some((w, sheet)))
}

pub async fn booking(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<SheetQuery>,
) -> Response {
    let now = now_ms();
    match s
        .db
        .call(move |c| open_entry(c, me, id, &q, None, None, now))
        .await
    {
        Ok(Some((w, sheet))) => week_page(&w, &h, Some(sheet)).into_response(),
        Ok(None) => gone(),
        Err(_) => oops(),
    }
}

enum After {
    Go(String),
    Show(StatusCode, Box<(Week, Markup)>),
    Missing,
}

fn answer(done: Result<After, db::DbError>, h: &HeaderMap) -> Response {
    match done {
        Ok(After::Go(to)) => Redirect::to(&to).into_response(),
        Ok(After::Show(status, page)) => {
            (status, week_page(&page.0, h, Some(page.1.clone()))).into_response()
        }
        Ok(After::Missing) => gone(),
        Err(_) => oops(),
    }
}

/// `to`, saying so when booking `id` now sits outside its person's working hours.
fn saying_hours(c: &Connection, id: i64, to: String) -> rusqlite::Result<String> {
    Ok(if calendar::outside_hours(c, id)? {
        to.replace("saved=1", "saved=outside")
    } else {
        to
    })
}

/// `to`, asking the week it shows to say which of booking `id`'s emails will not go.
fn saying_mail(to: String, id: i64, told: bool) -> String {
    to.replace("&saved=", &format!("&mail={id}&told={told}&saved="))
}

/// The week to show once a change at `at` has been saved.
fn saved_week(at: i64, tz: &TimeZone) -> String {
    let date = calendar::zoned(at, tz).date();
    format!(
        "/calendar?week={}&saved=1",
        time::date_string(calendar::monday(date).unwrap_or(date))
    )
}

fn refused(
    c: &Connection,
    me: Person,
    id: i64,
    action: &str,
    typed: Option<&Change>,
    why: Refusal,
    now: i64,
) -> rusqlite::Result<After> {
    let q = SheetQuery {
        action: action.to_owned(),
        ..Default::default()
    };
    Ok(match open_entry(c, me, id, &q, typed, Some(&why), now)? {
        Some(page) => After::Show(status_of(&why), Box::new(page)),
        None => After::Missing,
    })
}

pub async fn reschedule(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Change>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done = google::with(&s, Seen::fresh(), move |c, google| {
        let Some(old) = calendar::entry(c, id)? else {
            return Ok(After::Missing);
        };
        let tz = calendar::zone(c)?;
        let shown = calendar::zoned(old.start, &tz);
        // Untouched date and time boxes keep the exact instant.
        let start = if f.date == time::date_string(shown.date()) && f.time == hm(&shown) {
            Ok(old.start)
        } else {
            parse_start(&f.date, &f.time, &tz)
        };
        let moved = match start {
            Ok(start) => {
                let wanted = (!f.person.is_empty()).then_some(f.person.as_str());
                calendar::reschedule(c, id, f.revision, wanted, start, &actor, now, google)?
                    .map(|()| start)
            }
            Err(why) => Err(why),
        };
        match moved {
            Ok(start) => {
                let to = saying_mail(saved_week(start, &tz), id, start != old.start);
                Ok(After::Go(saying_hours(c, id, to)?))
            }
            Err(why) => {
                // After someone else's change, show what the booking is now, not what was typed.
                let typed = (why.field != "form").then_some(&f);
                refused(c, me.clone(), id, "reschedule", typed, why, now)
            }
        }
    })
    .await;
    answer(done, &h)
}

pub async fn cancel(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Change>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(move |c| {
            let Some(old) = calendar::entry(c, id)? else {
                return Ok(After::Missing);
            };
            let tz = calendar::zone(c)?;
            let tell = !f.email_customer.is_empty();
            match calendar::cancel_telling(c, id, f.revision, tell, &actor, now)? {
                Ok(()) => Ok(After::Go(saying_mail(saved_week(old.start, &tz), id, tell))),
                Err(why) => refused(c, me, id, "cancel", Some(&f), why, now),
            }
        })
        .await;
    answer(done, &h)
}

#[derive(Deserialize)]
pub struct NoShow {
    #[serde(default)]
    missed: String,
}

pub async fn no_show(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<NoShow>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(
            move |c| match calendar::mark_no_show(c, id, f.missed == "yes", &actor, now)? {
                Ok(()) => Ok(After::Go(format!("/calendar/bookings/{id}"))),
                Err(why) => refused(c, me, id, "", None, why, now),
            },
        )
        .await;
    answer(done, &h)
}

pub async fn remove_block(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(move |c| {
            let Some(old) = calendar::entry(c, id)?.filter(|e| e.contact_id.is_none()) else {
                return Ok(None);
            };
            if !may_change(&me, &old.person) {
                return Ok(Some(None));
            }
            let tz = calendar::zone(c)?;
            calendar::unblock(c, id, &actor, now)?;
            Ok(Some(Some(saved_week(old.start, &tz))))
        })
        .await;
    match done {
        Ok(Some(Some(to))) => Redirect::to(&to).into_response(),
        Ok(Some(None)) => own_only(),
        Ok(None) => gone(),
        Err(_) => oops(),
    }
}

// ---- Block time ---------------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct NewBlock {
    week: String,
    person: String,
    from: String,
    until: String,
    note: String,
}

fn block_sheet(w: &Week, f: &NewBlock, problem: Option<&Refusal>) -> Markup {
    let body = html! {
        (notice(problem))
        form method="post" action="/calendar/block" {
            input type="hidden" name="week" value=(time::date_string(w.monday));
            div.field {
                label for="person" { "Person" }
                select.select id="person" name="person" aria-invalid=[bad(problem, "person")] {
                    @for p in w.staff.iter().filter(|p| may_change(&w.me, &p.email)) {
                        option value=(p.email) selected[p.email == f.person] { (p.name) }
                    }
                }
            }
            div.field {
                label for="from" { "From" }
                input.input id="from" name="from" type="datetime-local" required value=(f.from) aria-invalid=[bad(problem, "from")];
            }
            div.field {
                label for="until" { "To" }
                input.input id="until" name="until" type="datetime-local" required value=(f.until) aria-invalid=[bad(problem, "until")];
            }
            div.field {
                label for="note" { "Note (optional)" }
                input.input id="note" name="note" maxlength="200" autocomplete="off" value=(f.note) aria-invalid=[bad(problem, "note")];
            }
            div.form-actions { button.btn.btn-primary type="submit" { "Block" } }
        }
    };
    let held = problem.is_some();
    sheet("Block time", "Block time", &w.here(), held, body)
}

pub async fn new_block(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(mut f): Query<NewBlock>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let now = now_ms();
    f.person.clone_from(&me.email);
    match s
        .db
        .call(move |c| {
            let w = load_week(c, me, parse_date(&f.week), String::new(), now)?;
            let sheet = block_sheet(&w, &f, None);
            Ok((w, sheet))
        })
        .await
    {
        Ok((w, sheet)) => week_page(&w, &h, Some(sheet)).into_response(),
        Err(_) => oops(),
    }
}

pub async fn add_block(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<NewBlock>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    if !may_change(&me, &f.person) {
        return own_only();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(move |c| {
            let tz = calendar::zone(c)?;
            let edge = |raw: &str, field: &'static str, end: bool| {
                parse_local(raw)
                    .and_then(|at| calendar::block_edge(at, &tz, end))
                    .ok_or(Refusal {
                        field,
                        message: "Pick a date and time for From and To.".to_owned(),
                        customer_limit: false,
                    })
            };
            let made = match (edge(&f.from, "from", false), edge(&f.until, "until", true)) {
                (Ok(from), Ok(until)) => {
                    calendar::block(c, &f.person, from, until, &clean(&f.note), &actor, now)?
                        .map(|_| from)
                }
                (Err(why), _) | (_, Err(why)) => Err(why),
            };
            match made {
                Ok(from) => Ok(After::Go(saved_week(from, &tz))),
                Err(why) => {
                    let w = load_week(c, me, parse_date(&f.week), String::new(), now)?;
                    let sheet = block_sheet(&w, &f, Some(&why));
                    Ok(After::Show(status_of(&why), Box::new((w, sheet))))
                }
            }
        })
        .await;
    answer(done, &h)
}

// ---- Booking types ------------------------------------------------------------------------

pub(crate) fn plain_page(
    me: &Person,
    h: &HeaderMap,
    path: &str,
    crumbs: &[(&str, &str)],
    body: Markup,
) -> Markup {
    let title = crumbs.last().map_or("Calendars", |c| c.0);
    shell(me, theme_of(h), path, title, crumbs, body)
}

fn add_type_button() -> Markup {
    html! { a.btn.btn-primary href="/calendar/types/new" { (icon(PLUS)) "Add booking type" } }
}

pub async fn types(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return types_refused();
    }
    let Ok((types, staff)) =
        s.db.call(|c| Ok((calendar::booking_types(c)?, db::staff_list(c)?)))
            .await
    else {
        return oops();
    };
    let names: HashMap<&str, &str> = staff
        .iter()
        .map(|p| (p.email.as_str(), p.name.as_str()))
        .collect();
    let body = html! {
        main.page.page-form {
            div.page-head {
                h1.t-page { "Booking types" }
                @if !types.is_empty() { (add_type_button()) }
            }
            @if q.contains_key("saved") { p.notice role="status" { "Saved." } }
            @if let Some(t) = types.iter().find(|t| t.fields.enabled && !t.staffed) {
                (nobody_takes(&me, t.id, &t.fields.people, false))
            }
            @if types.is_empty() {
                div.state {
                    h2.t-section { "No booking types yet" }
                    p.t-meta { "A booking type is something people book, like a call or a visit." }
                    div.state-actions { (add_type_button()) }
                }
            } @else {
                div.card.rows {
                    @for t in &types {
                        div.row.workflow-row {
                            a.row-main.link-quiet href=(format!("/calendar/types/{}", t.id)) {
                                span.row-title { span { (t.fields.name) } }
                                span.row-sub { (t.fields.minutes) " minutes · " (t.fields.people.iter().map(|e| names.get(e.as_str()).copied().unwrap_or(e)).collect::<Vec<_>>().join(", ")) }
                                @if t.fields.enabled && !t.staffed { span.row-sub.row-to { "Isn't taking bookings: nobody on it takes bookings." } }
                            }
                            div.row-end {
                                span.badge { (if t.fields.enabled { "On" } else { "Off" }) }
                                @let link = link_of(&s.origin, &t.key);
                                input type="hidden" id=(format!("link{}", t.id)) value=(link);
                                button.btn.btn-sm type="button" data-copy=(format!("link{}", t.id)) hidden { "Copy link" }
                                a.btn.btn-sm href=(link) { "Open page" }
                            }
                        }
                    }
                }
            }
        }
    };
    plain_page(
        &me,
        &h,
        "/calendar/types",
        &[
            ("Calendars", "/calendar"),
            ("Booking types", "/calendar/types"),
        ],
        body,
    )
    .into_response()
}

/// A booking type's public address.
fn link_of(origin: &str, key: &str) -> String {
    format!("{origin}/b/{key}")
}

#[allow(clippy::too_many_arguments)]
fn type_form(
    me: &Person,
    h: &HeaderMap,
    id: Option<i64>,
    link: Option<&str>,
    f: &calendar::TypeFields,
    staff: &[db::StaffRow],
    email: bool,
    problem: Option<&Refusal>,
) -> Markup {
    let path = id.map_or_else(
        || "/calendar/types/new".to_owned(),
        |id| format!("/calendar/types/{id}"),
    );
    let action = id.map_or_else(
        || "/calendar/types".to_owned(),
        |id| format!("/calendar/types/{id}"),
    );
    let title = if id.is_some() {
        "Booking type"
    } else {
        "Add booking type"
    };
    let number = |field: &str, label: &str, value: i64, min: i64, max: i64| {
        html! {
            div.field {
                label for=(field) { (label) }
                input.input id=(field) name=(field) type="number" min=(min) max=(max) required
                    value=[(value >= 0).then_some(value)] aria-invalid=[bad(problem, field)];
            }
        }
    };
    // People listed earlier stay listed even if the team list no longer has them.
    let unknown: Vec<&String> = f
        .people
        .iter()
        .filter(|e| !staff.iter().any(|p| &p.email == *e))
        .collect();
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            (notice(problem))
            @if !email { div.notice role="status" { "Connect email in " a href="/settings/email" { "Settings" } " so customers get confirmations." } }
            @if let Some(link) = link {
                div.field {
                    label for="link" { "Booking link" }
                    input.input id="link" type="text" readonly value=(link);
                    div.form-actions {
                        button.btn.btn-sm type="button" data-copy="link" hidden { "Copy link" }
                        a.btn.btn-sm href=(link) { "Open page" }
                    }
                }
            }
            form.stack-sm method="post" action=(action) {
                div.field {
                    label for="name" { "Name" }
                    input.input id="name" name="name" maxlength="100" required autocomplete="off" value=(f.name) aria-invalid=[bad(problem, "name")];
                }
                (number("minutes", "Length (minutes)", f.minutes, 5, 480))
                fieldset.field {
                    legend.field-label { "People" }
                    @for p in staff {
                        label.choice { input.check type="checkbox" name="person" value=(p.email) checked[f.people.contains(&p.email)]; span { (p.name) } }
                    }
                    @for e in unknown {
                        label.choice { input.check type="checkbox" name="person" value=(e) checked; span { (e) } }
                    }
                    p.t-meta { "People on a booking type take bookings Monday to Friday, 9 to 5, unless they saved their own hours." }
                }
                fieldset.field {
                    legend.field-label { "Who gets a booking" }
                    label.choice { input.radio type="radio" name="assign" value="free" checked[!f.take_turns]; span { "Whoever is free, with the fewest bookings that day" } }
                    label.choice { input.radio type="radio" name="assign" value="turns" checked[f.take_turns]; span { "Take turns: the next free person" } }
                    p.t-meta { "A time is offered when someone is free then: inside their hours and not busy on a connected calendar. Taking turns gives each booking to the free person whose last booking of this type is oldest. Only matters with more than one person." }
                }
                (number("gap", "Free time between bookings (minutes)", f.gap_minutes, 0, 1440))
                (number("notice", "Earliest notice (hours)", f.notice_minutes / 60, 0, 720))
                (number("ahead", "How far ahead (days)", f.days_ahead, 1, 365))
                div.field {
                    label for="details" { "Details (optional)" }
                    textarea.textarea id="details" name="details" maxlength="500" aria-invalid=[bad(problem, "details")] { (f.details) }
                }
                div.field {
                    label for="place" { "Where (optional)" }
                    input.input id="place" name="place" maxlength="200" autocomplete="off" value=(f.place) aria-invalid=[bad(problem, "place")];
                }
                label.switch-row { span { "On" } input.switch type="checkbox" name="enabled" checked[f.enabled]; }
                div.form-actions {
                    button.btn.btn-primary type="submit" { (if id.is_some() { "Save" } else { "Add" }) }
                    a.btn href="/calendar/types" { "Cancel" }
                }
            }
        }
    };
    plain_page(
        me,
        h,
        &path,
        &[
            ("Calendars", "/calendar"),
            ("Booking types", "/calendar/types"),
            (title, &path),
        ],
        body,
    )
}

pub async fn type_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(which): Path<String>,
) -> Response {
    if me.role != Role::Admin {
        return types_refused();
    }
    let id = match which.as_str() {
        "new" => None,
        other => match other.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => return gone(),
        },
    };
    let creator = me.email.clone();
    let loaded =
        s.db.call(move |c| {
            let (key, fields) = match id {
                Some(id) => calendar::booking_type(c, id)?
                    .map_or((None, None), |t| (Some(t.key), Some(t.fields))),
                None => (
                    None,
                    Some(calendar::TypeFields {
                        name: String::new(),
                        minutes: 30,
                        gap_minutes: 0,
                        notice_minutes: 240,
                        days_ahead: 60,
                        details: String::new(),
                        place: String::new(),
                        enabled: true,
                        // Whoever adds it is most likely to take it.
                        people: vec![creator],
                        take_turns: false,
                    }),
                ),
            };
            let email = crate::engine::connected(c, "email")?;
            Ok((key, fields, db::staff_list(c)?, email))
        })
        .await;
    match loaded {
        Ok((key, Some(f), staff, email)) => {
            let link = key.map(|k| link_of(&s.origin, &k));
            type_form(&me, &h, id, link.as_deref(), &f, &staff, email, None).into_response()
        }
        Ok((_, None, ..)) => gone(),
        Err(_) => oops(),
    }
}

fn type_fields(posted: &[(String, String)]) -> calendar::TypeFields {
    let get = |k: &str| {
        posted
            .iter()
            .find(|(key, _)| key == k)
            .map_or("", |(_, v)| v.as_str())
    };
    // Anything that is not a whole number is out of every range.
    let number = |k: &str| get(k).trim().parse::<u32>().map_or(-1, i64::from);
    let hours = number("notice");
    let mut people: Vec<String> = posted
        .iter()
        .filter(|(k, _)| k == "person")
        .map(|(_, v)| v.clone())
        .collect();
    people.sort();
    people.dedup();
    calendar::TypeFields {
        name: clean(get("name")),
        minutes: number("minutes"),
        gap_minutes: number("gap"),
        notice_minutes: if hours < 0 { -1 } else { hours * 60 },
        days_ahead: number("ahead"),
        details: crate::web::clean_note(get("details")),
        place: clean(get("place")),
        enabled: !get("enabled").is_empty(),
        people,
        take_turns: get("assign") == "turns",
    }
}

async fn store_type(
    s: &AppState,
    me: Person,
    h: HeaderMap,
    id: Option<i64>,
    posted: Vec<(String, String)>,
) -> Response {
    if me.role != Role::Admin {
        return types_refused();
    }
    let f = type_fields(&posted);
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(move |c| {
            Ok(match calendar::save_type(c, id, &f, &actor, now)? {
                Ok(saved) => {
                    // A booking type works as soon as it is saved: whoever is on it and has
                    // never saved hours gets the usual ones. A saved choice is left alone.
                    for who in &f.people {
                        if calendar::person_hours(c, who)?.is_none() {
                            calendar::save_hours(c, who, true, &usual_hours(), &actor, now)?.ok();
                        }
                    }
                    Ok(calendar::booking_type(c, saved)?.map(|t| t.key))
                }
                Err(why) => {
                    let key = match id {
                        Some(id) => calendar::booking_type(c, id)?.map(|t| t.key),
                        None => None,
                    };
                    let email = crate::engine::connected(c, "email")?;
                    Err((why, key, f, db::staff_list(c)?, email))
                }
            })
        })
        .await;
    match done {
        Ok(Ok(key)) => {
            if let Some(key) = key {
                s.known.set(crate::inbox::Class::Booking, &key, true);
            }
            Redirect::to("/calendar/types?saved=1").into_response()
        }
        Ok(Err((why, ..))) if why.field == "missing" => gone(),
        Ok(Err((why, key, f, staff, email))) => {
            let link = key.map(|k| link_of(&s.origin, &k));
            let page = type_form(&me, &h, id, link.as_deref(), &f, &staff, email, Some(&why));
            (status_of(&why), page).into_response()
        }
        Err(_) => oops(),
    }
}

pub async fn add_type(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(posted): Form<Vec<(String, String)>>,
) -> Response {
    store_type(&s, me, h, None, posted).await
}

pub async fn save_type(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(posted): Form<Vec<(String, String)>>,
) -> Response {
    store_type(&s, me, h, Some(id), posted).await
}

// ---- Hours --------------------------------------------------------------------------------

/// The hours the Hours page offers someone who has none yet: Monday to Friday, 9 to 5.
pub(crate) fn usual_hours() -> calendar::Hours {
    (0..5).map(|d| (d, 540, 1020)).collect()
}

/// The boxes of the Hours page, by input name.
type Boxes = HashMap<String, String>;

fn clock_words(minute: u16) -> String {
    format!("{:02}:{:02}", (minute / 60) % 24, minute % 60)
}

fn boxes_of(saved: Option<(bool, calendar::Hours)>) -> Boxes {
    let mut b = Boxes::new();
    // Someone who never saved starts with the switch on, so one Save is all it takes. Nothing
    // is stored until then, and the page says so.
    let (takes, hours) = saved.unwrap_or_else(|| (true, usual_hours()));
    if takes {
        b.insert("takes".into(), "on".into());
    }
    for (day, from, to) in hours {
        let slot = if b.contains_key(&format!("day{day}")) {
            "b"
        } else {
            "a"
        };
        b.insert(format!("day{day}"), "on".into());
        b.insert(format!("{slot}{day}from"), clock_words(from));
        b.insert(format!("{slot}{day}to"), clock_words(to));
    }
    b
}

/// The ranges typed for the ticked days; midnight as a To is the end of the day.
fn typed_hours(b: &Boxes) -> Result<calendar::Hours, Refusal> {
    let get = |k: String| b.get(&k).map_or("", |v| v.trim());
    let mut out = Vec::new();
    for (day, word) in DAYS.iter().enumerate() {
        if get(format!("day{day}")).is_empty() {
            continue;
        }
        for slot in ["a", "b"] {
            let (from, to) = (
                get(format!("{slot}{day}from")),
                get(format!("{slot}{day}to")),
            );
            if slot == "b" && from.is_empty() && to.is_empty() {
                continue;
            }
            let (Some(from), Some(to)) = (parse_clock(from), parse_clock(to)) else {
                return Err(Refusal {
                    field: "hours",
                    message: format!("Add a From and a To for {word}."),
                    customer_limit: false,
                });
            };
            let minute = |(h, m): (i8, i8)| h as u16 * 60 + m as u16;
            let end = match minute(to) {
                0 => 1440,
                m => m,
            };
            if minute(from) >= end {
                return Err(Refusal {
                    field: "hours",
                    message: format!("On {word}, From must be before To."),
                    customer_limit: false,
                });
            }
            out.push((day as u8, minute(from), end));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn hours_page(
    me: &Person,
    h: &HeaderMap,
    who: &str,
    staff: &[db::StaffRow],
    zone: &str,
    b: &Boxes,
    unsaved: bool,
    saved: bool,
    problem: Option<&Refusal>,
    google: &google_ui::Section,
) -> Markup {
    let name = staff
        .iter()
        .find(|p| p.email == who)
        .map_or(who, |p| &p.name);
    let value = |k: String| b.get(&k).cloned().unwrap_or_default();
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Hours" } }
            @if me.role == Role::Admin && (staff.len() > 1 || who != me.email) {
                @let people: Vec<_> = staff.iter().map(|p| {
                    (format!("/calendar/hours?who={}", crate::web::url_encode(&p.email)), p.name.as_str(), p.email == who)
                }).collect();
                div { (crate::web::pick("Person", &people)) }
            }
            (notice(problem))
            @let no_days = b.contains_key("takes") && (0..DAYS.len()).all(|d| !b.contains_key(&format!("day{d}")));
            @if saved && no_days {
                div.notice.notice-accent role="status" { div.notice-body { span.notice-title { "Saved. No days are ticked, so " (name) " won't get any bookings." } } }
            } @else if saved { p.notice role="status" { "Saved." } }
            @if unsaved {
                div.notice.notice-accent role="status" { div.notice-body { span.notice-title { "Not taking bookings yet. Press Save to start." } } }
            }
            form.stack-sm method="post" action="/calendar/hours" {
                input type="hidden" name="who" value=(who);
                label.switch-row { span { "Takes bookings" } input.switch type="checkbox" name="takes" checked[b.contains_key("takes")]; }
                // With a sign-in service in front, nothing tells HighWest when a person leaves.
                @if me.role == Role::Admin && who != me.email {
                    p.t-meta {
                        "Turn this off when they leave."
                        @if google.linked.as_ref().is_some_and(|l| !l.sealed.is_empty()) {
                            " Saving it off also removes their Google Calendar access."
                        }
                    }
                }
                @for (day, word) in DAYS.iter().enumerate() {
                    div.hours-row {
                        label.choice { input.check type="checkbox" name=(format!("day{day}")) checked[b.contains_key(&format!("day{day}"))]; span { (word) } }
                        // A second range only where one is saved, or came back with a refused save.
                        @let second = ["from", "to"].iter().any(|end| !value(format!("b{day}{end}")).is_empty());
                        @for (slot, which) in [("a", ""), ("b", " second")].into_iter().take(if second { 2 } else { 1 }) {
                            div.hours-range {
                                input.input type="time" name=(format!("{slot}{day}from")) value=(value(format!("{slot}{day}from"))) aria-label=(format!("{word}{which} from"));
                                span.tertiary { "to" }
                                input.input type="time" name=(format!("{slot}{day}to")) value=(value(format!("{slot}{day}to"))) aria-label=(format!("{word}{which} to"));
                            }
                        }
                    }
                }
                div.t-meta { (zone_line(me, zone)) }
                div.form-actions { button.btn.btn-primary type="submit" { "Save" } }
            }
            (google_ui::section(google, name))
        }
    };
    plain_page(
        me,
        h,
        "/calendar/hours",
        &[("Calendars", "/calendar"), ("Hours", "/calendar/hours")],
        body,
    )
}

#[derive(Deserialize, Default)]
pub struct HoursQuery {
    who: Option<String>,
    saved: Option<String>,
}

/// What the hours page needs to know of `who`'s Google Calendar.
async fn google_of(
    s: &AppState,
    me: &Person,
    who: &str,
) -> Result<google_ui::Section, db::DbError> {
    let email = who.to_owned();
    let mut linked = s.db.call(move |c| google::linked(c, &email)).await?;
    let mut unread = false;
    // Asked here too (an answer a minute old will do), so Hours never says "Connected" of a
    // calendar that can't be read.
    if s.google.is_set() && linked.as_ref().is_some_and(|l| l.state == "connected") {
        let (email, now) = (who.to_owned(), now_ms());
        unread = google::with(s, Seen::default(), move |c, google| {
            google.busy(c, &email, now, now + 86_400_000)
        })
        .await?
        .is_none();
        let email = who.to_owned();
        linked = s.db.call(move |c| google::linked(c, &email)).await?;
    }
    let own = who == me.email;
    Ok(google_ui::Section {
        linked,
        unread,
        own,
        set: s.google.is_set(),
        // A viewer may only disconnect.
        connectable: own && me.role.can_write() && s.google.client(&s.origin).await.is_some(),
    })
}

/// The hours page as an answer, free to send its connect form to Google when it has one.
fn hours_answer(
    s: &AppState,
    status: StatusCode,
    google: &google_ui::Section,
    page: Markup,
) -> Response {
    let mut res = (status, page).into_response();
    if google.connectable
        && let Some(auth) = s.google.auth()
    {
        google_ui::allow_google(&mut res, auth);
    }
    res
}

/// A viewer changes nothing but may take their own Google connection away: all Hours shows them.
async fn own_connection(s: &AppState, me: &Person, h: &HeaderMap, who: Option<String>) -> Response {
    if who.is_some_and(|who| who != me.email) {
        return viewer_refused();
    }
    let Ok(google) = google_of(s, me, &me.email).await else {
        return oops();
    };
    if google.linked.is_none() {
        return viewer_refused();
    }
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Hours" } }
            (google_ui::section(&google, &me.name))
        }
    };
    let crumbs = [("Calendars", "/calendar"), ("Hours", "/calendar/hours")];
    plain_page(me, h, "/calendar/hours", &crumbs, body).into_response()
}

pub async fn hours(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<HoursQuery>,
) -> Response {
    if !me.role.can_write() {
        return own_connection(&s, &me, &h, q.who).await;
    }
    let who = q.who.unwrap_or_else(|| me.email.clone());
    if !may_change(&me, &who) {
        return own_only();
    }
    let email = who.clone();
    let loaded =
        s.db.call(move |c| {
            let staff = db::staff_list(c)?;
            let zone = calendar::zone(c)?
                .iana_name()
                .unwrap_or("Etc/UTC")
                .to_owned();
            Ok((calendar::person_hours(c, &email)?, staff, zone))
        })
        .await;
    match loaded {
        Ok((saved, staff, zone)) if staff.iter().any(|p| p.email == who) => {
            let Ok(google) = google_of(&s, &me, &who).await else {
                return oops();
            };
            let unsaved = saved.is_none();
            let page = hours_page(
                &me,
                &h,
                &who,
                &staff,
                &zone,
                &boxes_of(saved),
                unsaved,
                q.saved.is_some() && !unsaved,
                None,
                &google,
            );
            hours_answer(&s, StatusCode::OK, &google, page)
        }
        Ok(_) => gone(),
        Err(_) => oops(),
    }
}

pub async fn save_hours(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(b): Form<Boxes>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let who = b.get("who").cloned().unwrap_or_default();
    if !may_change(&me, &who) {
        return own_only();
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let email = who.clone();
    let someone_else = who != me.email;
    let done =
        s.db.call(move |c| {
            let takes = b.contains_key("takes");
            let saved = match typed_hours(&b) {
                Ok(hours) => calendar::save_hours(c, &email, takes, &hours, &actor, now)?,
                Err(why) => Err(why),
            };
            Ok(match saved {
                Ok(()) if someone_else && !takes => Ok(google::let_go(c, &email, &actor, now)?),
                Ok(()) => Ok(None),
                Err(why) => {
                    let zone = calendar::zone(c)?
                        .iana_name()
                        .unwrap_or("Etc/UTC")
                        .to_owned();
                    let unsaved = calendar::person_hours(c, &email)?.is_none();
                    Err((why, b, db::staff_list(c)?, zone, unsaved))
                }
            })
        })
        .await;
    match done {
        Ok(Ok(gone)) => {
            if gone.is_some() {
                google_ui::drop_token(&s, &who, gone).await;
            }
            Redirect::to(&format!(
                "/calendar/hours?who={}&saved=1",
                crate::web::url_encode(&who)
            ))
            .into_response()
        }
        Ok(Err((why, b, staff, zone, unsaved))) => {
            let Ok(google) = google_of(&s, &me, &who).await else {
                return oops();
            };
            let page = hours_page(
                &me,
                &h,
                &who,
                &staff,
                &zone,
                &b,
                unsaved,
                false,
                Some(&why),
                &google,
            );
            hours_answer(&s, status_of(&why), &google, page)
        }
        Err(_) => oops(),
    }
}

// ---- Today --------------------------------------------------------------------------------

/// What Today shows about the calendar.
pub(crate) struct Today {
    /// The business's today, earliest first.
    bookings: Vec<Entry>,
    rows: Vec<Entry>,
    count: i64,
    tz: TimeZone,
    /// A cap turned an online booking away in the last day.
    limited: bool,
    /// The same for the one limit everyone behind an unlisted proxy shares; admins only.
    shared: bool,
    types: bool,
    /// Whose Google Calendar isn't working, as address, name and whether only connecting again
    /// helps: everyone's for an admin, else the reader's own.
    google: Vec<(String, String, bool)>,
    me: String,
}

impl Today {
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
            && self.bookings.is_empty()
            && !self.limited
            && !self.shared
            && self.google.is_empty()
    }

    pub(crate) fn has_types(&self) -> bool {
        self.types
    }
}

/// Whose Google Calendar isn't working, as `Today::google` holds it.
fn broken_google(
    c: &Connection,
    me: &str,
    admin: bool,
    google_set: bool,
) -> rusqlite::Result<Vec<(String, String, bool)>> {
    let mut google = Vec::new();
    for (email, reconnect) in google::needing(c, google_set)? {
        if admin || email == me {
            let name = calendar::person_name(c, &email)?;
            google.push((email, name, reconnect));
        }
    }
    Ok(google)
}

/// A broken Google connection closes online booking, so Today and Calendar say it first, in red.
pub(crate) fn google_notices(
    google: &[(String, String, bool)],
    me: &str,
    can_write: bool,
) -> Markup {
    html! {
        @for (email, name, reconnect) in google {
            @let whose = if email == me { "your".to_owned() } else { format!("{name}\u{2019}s") };
            div.notice.notice-danger role="status" {
                (icon(ALERT))
                div.notice-body {
                    span.notice-title {
                        // Nobody is told to reconnect their own calendar if they can't.
                        @if *reconnect && (email != me || can_write) {
                            "Google Calendar needs reconnecting"
                            @if email != me { " for " (name) }
                        } @else {
                            "HighWest can\u{2019}t see " (whose) " Google Calendar"
                        }
                    }
                    span { "New bookings aren\u{2019}t offered until this is fixed." }
                }
                // A viewer's hours page is only their own connection.
                @if can_write || email == me {
                    a.btn href=(format!("/calendar/hours?who={}", crate::web::url_encode(email))) { "Open hours" }
                }
            }
        }
    }
}

impl Today {
    pub(crate) fn google_notices(&self, can_write: bool) -> Markup {
        google_notices(&self.google, &self.me, can_write)
    }
}

pub(crate) fn today(
    c: &Connection,
    me: &str,
    admin: bool,
    google_set: bool,
    now: i64,
) -> rusqlite::Result<Today> {
    let (rows, count) = calendar::needs_person(c, now)?;
    let tz = calendar::zone(c)?;
    let day = calendar::zoned(now, &tz).date();
    let bookings = calendar::starting(
        c,
        midnight(day, &tz)?,
        midnight(day.saturating_add(1.day()), &tz)?,
    )?;
    Ok(Today {
        bookings,
        google: broken_google(c, me, admin, google_set)?,
        me: me.to_owned(),
        rows,
        count,
        tz,
        limited: calendar::was_limited(c, now)?,
        shared: admin && calendar::shared_limit_was_hit(c, now)?,
        types: c.query_row("SELECT EXISTS (SELECT 1 FROM booking_types)", [], |r| {
            r.get(0)
        })?,
    })
}

// shortcut: Today lists the first 25; the rest appear as these are settled. Page it if teams hit it.
pub(crate) fn today_section(v: &Today, can_write: bool) -> Markup {
    html! {
        @if v.shared {
            div.notice.notice-accent role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Online booking is turning people away because HighWest sees every visitor as one. Add your proxy\u{2019}s address to HW_TRUSTED_PROXY." } }
            }
        }
        @if v.limited {
            div.notice.notice-accent role="status" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Online booking was limited because of a burst of requests." } }
            }
        }
        @if !v.rows.is_empty() {
            section.card.section aria-label="A booking needs a new person" {
                div.section-head { h2.t-section { "A booking needs a new person" } span.t-meta { (v.count) } }
                div.rows.rows-compact {
                    @for e in &v.rows {
                        div.row.row-dense.inbox-row {
                            div.row-main {
                                span.row-title { a href=(format!("/calendar/bookings/{}", e.id)) { (shown_phone(&e.contact)) } }
                                span.row-sub.row-to { (e.type_name) " · " (calendar::moment(e.start, &v.tz)) " · was with " (e.person_name) }
                            }
                            @if can_write {
                                div.row-end.inbox-actions {
                                    a.btn.btn-sm href=(format!("/calendar/bookings/{}?do=reschedule", e.id)) { "Move to…" }
                                    a.btn.btn-sm.btn-ghost href=(format!("/calendar/bookings/{}?do=cancel", e.id)) { "Cancel booking" }
                                }
                            }
                        }
                    }
                }
            }
        }
        @if !v.bookings.is_empty() {
            section.card.section aria-label="Bookings today" {
                div.section-head { h2.t-section { "Bookings today" } span.t-meta { (v.bookings.len()) } }
                div.rows.rows-compact {
                    @for e in &v.bookings {
                        div.row.row-dense.inbox-row {
                            div.row-main {
                                span.row-title { a href=(format!("/calendar/bookings/{}", e.id)) {
                                    (calendar::zoned(e.start, &v.tz).strftime(time::CLOCK).to_string()) " \u{b7} " (shown_phone(&e.contact))
                                } }
                                span.row-sub.row-to { (e.type_name) " \u{b7} with " (e.person_name) }
                            }
                        }
                    }
                }
            }
        }
    }
}
