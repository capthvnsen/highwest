//! The public booking pages and manage links. `public.rs` takes
//! the requests, with their limits; every rule about time lives in `calendar`. A page here is
//! read by a stranger: it holds no one's name, email or phone but what that visitor just typed,
//! and works without its one script, which only switches the times to the visitor's zone.

use crate::calendar::{self, Booked, BookingType, Customer, Entry};
use crate::google::{self, Seen};
use crate::inbox::{self, Class};
use crate::public::{document, policy, said};
use crate::web::{CHECK_PHONE, clean, typed_phone, url_encode, valid_email};
use crate::{booking_mail, db, engine, time};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use maud::{Markup, html};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::LazyLock;

pub(crate) const STYLE: &str = ":root{--bg:#fff;--fg:#111;--mut:#5c5c5c;--line:#8f8f8f;--blue:#e39b2d;--edge:#8a4e00;--link:#8a4e00;--red:#b42318}@media (prefers-color-scheme:dark){:root{--bg:#0b0b0b;--fg:#f2f2f2;--mut:#a6a6a6;--line:#6b6b6b;--link:#f5be63;--blue:#f2b048;--edge:#f5be63;color-scheme:dark}}body{margin:0;font:16px/1.5 system-ui,sans-serif;background:var(--bg);color:var(--fg)}main{max-width:520px;margin:0 auto;padding:32px 16px 48px;overflow-wrap:anywhere}h1{font-size:24px;line-height:1.25;font-weight:600;letter-spacing:-.02em;margin:0 0 4px}h2{font-size:17px;font-weight:600;margin:32px 0 12px}h3{font-size:14px;font-weight:600;margin:20px 0 8px}p{margin:0 0 8px}.mut{color:var(--mut)}.pre{white-space:pre-line}a{color:var(--link)}[hidden]{display:none!important}label{display:block;font-size:14px;margin:0 0 4px}input,select,textarea{box-sizing:border-box;width:100%;min-height:44px;font:inherit;color:inherit;background:var(--bg);border:1px solid var(--line);border-radius:6px;padding:8px 12px}[type=checkbox]{width:auto;min-height:0}.field{margin:0 0 16px}.check{display:flex;gap:12px;align-items:center;min-height:44px;margin:0 0 16px}.check input{width:20px;min-height:20px;height:20px;margin:0;accent-color:var(--blue)}.zone{display:flex;gap:8px;align-items:flex-end}.zone>div{flex:1;min-width:0}.row{display:flex;flex-wrap:wrap;gap:8px;align-items:center;margin:16px 0 0}.week{justify-content:space-between;font-variant-numeric:tabular-nums}.times{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:8px;font-variant-numeric:tabular-nums}.times .btn{padding:8px 2px;border-color:color-mix(in srgb,var(--line) 50%,transparent)}@media (min-width:480px){.times{grid-template-columns:repeat(4,minmax(0,1fr))}}.btn,button{box-sizing:border-box;display:inline-flex;align-items:center;justify-content:center;min-height:44px;padding:8px 16px;font:500 16px/1.25 system-ui,sans-serif;color:var(--fg);background:var(--bg);border:1px solid var(--line);border-radius:6px;text-decoration:none;cursor:pointer;transition:background-color .12s,border-color .12s}.btn:hover,button:hover{background:color-mix(in srgb,var(--fg) 5%,var(--bg))}.btn:active,button:active{background:color-mix(in srgb,var(--fg) 9%,var(--bg))}.time{color:var(--link)}.primary{color:#1c1100;background:var(--blue);border-color:var(--edge)}.danger{color:#fff;background:var(--red);border-color:var(--red)}.primary:hover,.primary:active{background:var(--blue);filter:brightness(.9)}.danger:hover,.danger:active{background:var(--red);filter:brightness(.92)}:focus-visible{outline:2px solid var(--link);outline-offset:2px}@media (prefers-reduced-motion:reduce){*{transition:none!important}}.notice{border-left:3px solid var(--blue);padding:4px 0 4px 12px;margin:0 0 16px}.notice[role]{border-color:var(--red);color:var(--red)}input[aria-invalid],select[aria-invalid],textarea[aria-invalid]{border:2px solid var(--red)}";

/// Switches the times to the visitor's zone, once: the address then says which.
const SCRIPT: &str = "(()=>{const s=document.getElementById(\"tz\"),u=new URL(location.href);if(!s||u.searchParams.has(\"tz\"))return;const z=Intl.DateTimeFormat().resolvedOptions().timeZone;if(z&&z!==s.value){u.searchParams.set(\"tz\",z);location.replace(u)}})();";

pub(crate) static PLAIN: LazyLock<HeaderValue> = LazyLock::new(|| policy(STYLE, None));
static SCRIPTED: LazyLock<HeaderValue> = LazyLock::new(|| policy(STYLE, Some(SCRIPT)));
static ZONES: LazyLock<Vec<String>> = LazyLock::new(time::zone_names);

const KEEP_LINK: &str = "Keep this page's link to change or cancel your booking.";
const TAKEN: &str = "That time was just taken. Please pick another.";
const AGAIN: &str = "Please pick your time again.";
/// The most weeks one "Next available" reads, as it holds the database. The page offers more.
const NEXT_WEEKS: i32 = 8;
/// What a visitor reads when their page is older than the booking, which they may have changed.
const MOVED_ON: &str =
    "This booking has changed since you opened that page. Check it and try again.";

fn gone() -> Response {
    said(StatusCode::NOT_FOUND, "This page doesn't exist.")
}

fn off() -> Response {
    said(
        StatusCode::OK,
        "This booking page isn't taking bookings right now.",
    )
}

fn closed() -> Response {
    said(StatusCode::SERVICE_UNAVAILABLE, google::UNAVAILABLE)
}

fn busy() -> Response {
    said(StatusCode::TOO_MANY_REQUESTS, calendar::BUSY)
}

fn customer_busy(c: &Connection, kind: &BookingType) -> rusqlite::Result<Response> {
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    let business = if business.is_empty() {
        "This business".into()
    } else {
        business
    };
    let body = html! {
        h1 { "You already have bookings coming up" }
        p { (business) " takes at most three bookings at a time online." }
        p { "To change one, use the link in your booking email or the page you saved." }
        p { a href=(format!("/b/{}", kind.key)) { "Back to booking" } }
    };
    screen(c, StatusCode::TOO_MANY_REQUESTS, kind, false, body)
}

/// The first value of each field, from a query or a posted form.
type Fields = HashMap<String, String>;

fn fields(raw: &[u8]) -> Fields {
    let mut out = Fields::new();
    for (k, v) in form_urlencoded::parse(raw) {
        out.entry(k.into_owned()).or_insert_with(|| v.into_owned());
    }
    out
}

fn get<'a>(f: &'a Fields, name: &str) -> &'a str {
    f.get(name).map_or("", String::as_str)
}

/// A posted instant, if it is one a calendar could offer.
fn instant(f: &Fields) -> Option<i64> {
    get(f, "at")
        .parse()
        .ok()
        .filter(|at| (0..100_000_000_000_000).contains(at))
}

/// The zone a visitor sees times in: the one they name if it is real, else the business's.
struct Zone {
    tz: TimeZone,
    name: String,
}

fn zone_of(c: &Connection, named: &str) -> rusqlite::Result<Zone> {
    let business = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let found = time::canonical_time_zone(named)
        .or_else(|| time::canonical_time_zone(&business))
        .and_then(|name| Some((TimeZone::get(&name).ok()?, name)));
    Ok(match found {
        Some((tz, name)) => Zone { tz, name },
        None => Zone {
            tz: calendar::zone(c)?,
            name: business,
        },
    })
}

fn zone_words(name: &str) -> String {
    match name {
        "UTC" | time::UNCHOSEN_ZONE => "Universal time".into(),
        _ => name.replace('_', " "),
    }
}

impl Zone {
    fn query(&self) -> String {
        format!("tz={}", url_encode(&self.name))
    }

    fn date(&self, at: i64) -> Date {
        calendar::zoned(at, &self.tz).date()
    }

    fn when(&self, at: i64) -> Markup {
        html! {
            p { strong { (calendar::moment(at, &self.tz)) } }
            p.mut { (zone_words(&self.name)) }
        }
    }
}

/// The page every booking screen sits in.
fn screen(
    c: &Connection,
    status: StatusCode,
    kind: &BookingType,
    picking: bool,
    body: Markup,
) -> rusqlite::Result<Response> {
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    let title = if business.is_empty() {
        kind.fields.name.clone()
    } else {
        format!("{} · {business}", kind.fields.name)
    };
    let body = html! {
        @if !business.is_empty() { p.mut { (business) } }
        (body)
    };
    let (script, csp) = if picking {
        (Some(SCRIPT), SCRIPTED.clone())
    } else {
        (None, PLAIN.clone())
    };
    Ok(document(status, &title, STYLE, script, csp, body))
}

fn about(kind: &BookingType, minutes: i64) -> Markup {
    let f = &kind.fields;
    html! {
        h1 { (f.name) }
        p.mut { (minutes) " minutes" }
        @if !f.details.is_empty() { p.pre { (f.details) } }
        @if !f.place.is_empty() { p { "Where: " (f.place) } }
    }
}

// ---- Picking a time -----------------------------------------------------------------------

/// What a time is being picked for: a new booking, or a new time for one.
struct Picking<'a> {
    kind: &'a BookingType,
    minutes: i64,
    gap: i64,
    /// The booking being moved, with its present start; none for a new booking.
    moving: Option<(i64, i64)>,
    google: &'a Seen,
}

impl Picking<'_> {
    fn link(&self, zone: &Zone, rest: &str) -> String {
        let moving = if self.moving.is_some() {
            "do=move&"
        } else {
            ""
        };
        format!("?{moving}{}{rest}", zone.query())
    }

    fn open(&self, c: &Connection, from: i64, to: i64, now: i64) -> rusqlite::Result<Vec<i64>> {
        let (ignore, present) = self.moving.unwrap_or((0, i64::MIN));
        let mut times = calendar::open_times(
            c,
            self.kind,
            self.minutes,
            self.gap,
            ignore,
            from,
            to,
            now,
            self.google,
        )?;
        times.retain(|at| *at != present);
        Ok(times)
    }

    fn offers(&self, c: &Connection, at: i64, now: i64) -> rusqlite::Result<bool> {
        Ok(self.open(c, at, at + 1, now)?.contains(&at))
    }
}

pub(crate) fn midnight(date: Date, tz: &TimeZone) -> rusqlite::Result<i64> {
    date.at(0, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .map(|z| z.timestamp().as_millisecond())
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn later(date: Date, days: i64) -> rusqlite::Result<Date> {
    date.checked_add(days.days())
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

/// A week of times a visitor can pick, and the first and last days that can be asked for.
struct Open {
    from: Date,
    today: Date,
    last: Date,
    times: Vec<i64>,
}

/// The open times of the week from `from`; with `next`, of the first week that has any.
fn open_week(
    c: &Connection,
    p: &Picking,
    zone: &Zone,
    from: Option<Date>,
    next: bool,
    now: i64,
) -> rusqlite::Result<Open> {
    let business = calendar::zone(c)?;
    let end = later(
        calendar::zoned(now, &business).date(),
        p.kind.fields.days_ahead + 1,
    )?;
    let today = zone.date(now);
    let last = zone.date(midnight(end, &business)? - 1);
    let mut from = from.map_or(today, |d| d.clamp(today, last));
    let mut weeks = 1;
    let times = loop {
        let times = p.open(
            c,
            midnight(from, &zone.tz)?,
            midnight(later(from, 7)?, &zone.tz)?,
            now,
        )?;
        if !times.is_empty()
            || !next
            || weeks == NEXT_WEEKS
            || later(from, 7)? > last
            || p.google.waiting()
        {
            break times;
        }
        from = later(from, 7)?;
        weeks += 1;
    };
    Ok(Open {
        from,
        today,
        last,
        times,
    })
}

type Days = Vec<(Date, Vec<(i64, String)>)>;

/// Times under the day they fall on in the visitor's zone, each as the clock reads.
fn by_day(times: Vec<i64>, zone: &Zone) -> Days {
    let mut days: Days = Vec::new();
    for at in times {
        let z = calendar::zoned(at, &zone.tz);
        let label = z.strftime(time::CLOCK).to_string();
        match days.last_mut() {
            Some((d, list)) if *d == z.date() => list.push((at, label)),
            _ => days.push((z.date(), vec![(at, label)])),
        }
    }
    // The hour a clock repeats shows the same time twice: say which is which.
    for (_, list) in &mut days {
        let plain: Vec<String> = list.iter().map(|(_, l)| l.clone()).collect();
        for (at, label) in list {
            if plain.iter().filter(|l| *l == label).count() > 1 {
                let z = calendar::zoned(*at, &zone.tz);
                *label = format!("{label} {}", z.strftime("%Z"));
            }
        }
    }
    days
}

fn day_words(date: Date) -> String {
    date.strftime("%A %-d %B").to_string()
}

/// One week of open times, in the visitor's zone, from the day asked for.
#[allow(clippy::too_many_arguments)]
fn week(
    c: &Connection,
    status: StatusCode,
    p: &Picking,
    zone: &Zone,
    from: Option<Date>,
    next: bool,
    problem: Option<&str>,
    now: i64,
) -> rusqlite::Result<Response> {
    if (p.moving.is_none() && !p.kind.fields.enabled) || !p.kind.staffed {
        return Ok(off());
    }
    let Open {
        from,
        today,
        last,
        times,
    } = open_week(c, p, zone, from, next, now)?;
    if times.is_empty() && p.google.nobody() {
        return Ok(closed());
    }
    let more = later(from, 7)? <= last;
    let days = by_day(times, zone);
    let back = later(from, -7)?.max(today);
    let body = html! {
        (about(p.kind, p.minutes))
        h2 { "Pick a time" }
        // The time being moved from, with the way out beside it, before a long list.
        @if let Some((_, present)) = p.moving {
            p { "Booked now: " strong { (calendar::moment(present, &zone.tz)) } ". " a href=(format!("?{}", zone.query())) { "Keep it" } }
        }
        @if let Some(problem) = problem { p.notice role="alert" { (problem) } }
        form.zone method="get" {
            @if p.moving.is_some() { input type="hidden" name="do" value="move"; }
            input type="hidden" name="from" value=(from);
            div {
                label for="tz" { "Time zone" }
                select id="tz" name="tz" autocomplete="off" {
                    @if !ZONES.contains(&zone.name) { option value=(zone.name) selected { (zone_words(&zone.name)) } }
                    @for name in ZONES.iter() {
                        option value=(name) selected[*name == zone.name] { (zone_words(name)) }
                    }
                }
            }
            button type="submit" { "Change" }
        }
        nav.row.week aria-label="Weeks" {
            span { @if from > today { a.btn href=(p.link(zone, &format!("&from={back}"))) { "Earlier" } } }
            span.mut { (from.strftime("%-d %b").to_string()) " to " (later(from, 6)?.strftime("%-d %b").to_string()) }
            span { @if more { a.btn href=(p.link(zone, &format!("&from={}", later(from, 7)?))) { "Later" } } }
        }
        p.mut { "Times in " (zone_words(&zone.name)) }
        @if days.is_empty() {
            h3 { "No times this week" }
            @if more { a.btn href=(p.link(zone, &format!("&from={}&next=1", later(from, 7)?))) { "Next available" } }
        }
        @for (date, list) in &days {
            @let day = day_words(*date);
            h3 { (day) }
            div.times {
                @for (at, label) in list {
                    a.btn.time href=(p.link(zone, &format!("&at={at}"))) aria-label=(format!("{label}, {day}")) { (label) }
                }
            }
        }
        @if p.moving.is_some() { div.row { a.btn href=(format!("?{}", zone.query())) { "Back" } } }
    };
    screen(c, status, p.kind, true, body)
}

// ---- A new booking ------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn details(
    c: &Connection,
    status: StatusCode,
    kind: &BookingType,
    zone: &Zone,
    at: i64,
    typed: &Fields,
    problem: Option<(&str, &str)>,
    // Where the time asked for has gone: the ones to pick from instead, beside what was typed.
    others: Option<&Days>,
) -> rusqlite::Result<Response> {
    let key = match get(typed, "key") {
        "" => inbox::random_key(),
        key => key.to_owned(),
    };
    let bad = |name: &str| problem.is_some_and(|(p, _)| p == name).then_some("true");
    let input = |name: &str, label: &str, kind: &str, auto: &str, max: usize, why: Option<&str>| {
        let hint = format!("{name}-why");
        html! {
            div.field {
                label for=(name) { (label) }
                input id=(name) name=(name) type=(kind) autocomplete=(auto) maxlength=(max) required
                    value=(get(typed, name)) aria-invalid=[bad(name)] aria-describedby=[why.map(|_| &hint)];
                @if let Some(why) = why { p.mut id=(hint) { (why) } }
            }
        }
    };
    let body = html! {
        (about(kind, kind.fields.minutes))
        h2 { "Your details" }
        @if others.is_none() { (zone.when(at)) }
        @if let Some((_, message)) = problem { p.notice role="alert" { (message) } }
        // No action: it posts back to this address.
        form method="post" {
            input type="hidden" name="key" value=(key);
            @if let Some(days) = others {
                div.field {
                    label for="at" { "Pick a time" }
                    // None chosen for them: "Book" takes only a time they picked.
                    select id="at" name="at" required {
                        option value="" selected disabled { "Choose a time" }
                        @for (date, list) in days {
                            @for (t, label) in list {
                                option value=(t) { (day_words(*date)) ", " (label) }
                            }
                        }
                    }
                    p.mut { (zone_words(&zone.name)) }
                }
            } @else {
                input type="hidden" name="at" value=(at);
            }
            input type="hidden" name="tz" value=(zone.name);
            (input("name", "Name", "text", "name", 100, None))
            (input("email", "Email", "email", "email", 254, None))
            (input("phone", "Phone", "tel", "tel", 40, Some("So you can be reached about this booking.")))
            div.field {
                label for="notes" { "Notes (optional)" }
                textarea id="notes" name="notes" rows="3" maxlength=(calendar::NOTE_MAX) aria-invalid=[bad("notes")] { "\n" (get(typed, "notes")) }
            }
            label.check {
                input type="checkbox" name="consent" value="yes" checked[!get(typed, "consent").is_empty()];
                span { (inbox::CONSENT) }
            }
            p hidden { label { "Leave this empty " input name=(inbox::HONEYPOT) tabindex="-1" autocomplete="off"; } }
            div.row {
                button.primary type="submit" { "Book" }
                a.btn href=(format!("?{}&from={}", zone.query(), zone.date(at))) { "Back" }
            }
        }
    };
    screen(c, status, kind, false, body)
}

fn new_booking<'a>(kind: &'a BookingType, google: &'a Seen) -> Picking<'a> {
    Picking {
        kind,
        minutes: kind.fields.minutes,
        gap: kind.fields.gap_minutes,
        moving: None,
        google,
    }
}

fn look_booking(
    c: &Connection,
    key: &str,
    q: &Fields,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<Response> {
    let Some(kind) = calendar::type_by_key(c, key)? else {
        return Ok(gone());
    };
    let zone = zone_of(c, get(q, "tz"))?;
    let p = new_booking(&kind, google);
    let from = time::date_from_input(get(q, "from")).ok();
    let Some(at) = instant(q) else {
        let next = !get(q, "next").is_empty();
        return week(c, StatusCode::OK, &p, &zone, from, next, None, now);
    };
    if kind.fields.enabled && p.offers(c, at, now)? {
        let typed = Fields::new();
        details(c, StatusCode::OK, &kind, &zone, at, &typed, None, None)
    } else {
        let from = Some(zone.date(at));
        week(c, StatusCode::OK, &p, &zone, from, false, Some(TAKEN), now)
    }
}

fn token_of(c: &Connection, id: i64) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT token FROM bookings WHERE id = ?1", [id], |r| {
        r.get(0)
    })
}

fn send_booking(
    c: &Connection,
    key: &str,
    f: &Fields,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<(Response, bool)> {
    let Some(kind) = calendar::type_by_key(c, key)? else {
        return Ok((gone(), false));
    };
    // A person never sees this field. Nothing is booked, and nobody is told they are.
    if !get(f, inbox::HONEYPOT).trim().is_empty() {
        return Ok((
            said(StatusCode::OK, "That didn't go through. Please try again."),
            false,
        ));
    }
    let zone = zone_of(c, get(f, "tz"))?;
    let p = new_booking(&kind, google);
    let again = |c: &Connection, at: Option<i64>, why: &str| {
        let from = at.map(|at| zone.date(at));
        week(
            c,
            StatusCode::CONFLICT,
            &p,
            &zone,
            from,
            false,
            Some(why),
            now,
        )
    };
    let Some(at) = instant(f) else {
        return Ok((again(c, None, AGAIN)?, false));
    };
    let name = clean(get(f, "name"));
    let email = clean(get(f, "email")).to_lowercase();
    let phone = typed_phone(get(f, "phone"));
    let notes = crate::web::clean_note(get(f, "notes"));
    let problem = if name.is_empty() || name.chars().count() > 100 {
        Some(("name", "Enter your name, up to 100 characters."))
    } else if !valid_email(&email) || email.chars().count() > 254 {
        Some(("email", "Check the email address."))
    } else if phone == Ok(None) {
        Some(("phone", "Enter your phone number."))
    } else if phone.is_err() {
        Some(("phone", CHECK_PHONE))
    } else if notes.chars().count() > calendar::NOTE_MAX {
        Some(("notes", "Keep the notes to 200 characters."))
    } else {
        None
    };
    let (None, Ok(Some(phone))) = (problem, phone) else {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        return Ok((
            details(c, status, &kind, &zone, at, f, problem, None)?,
            false,
        ));
    };
    let request = calendar::Request {
        type_id: kind.id,
        person: None,
        start: at,
        customer: Customer::Visitor {
            name,
            email,
            phone,
            consent: !get(f, "consent").is_empty(),
            zone: zone.name.clone(),
            notes,
        },
        key: get(f, "key").to_owned(),
        email_customer: true,
    };
    let actor = calendar::visitor_actor(kind.id);
    Ok(match calendar::book(c, &request, &actor, now, google)? {
        Ok(done) => {
            let (id, wrote) = match done {
                Booked::New(id) => (id, true),
                Booked::Again(id) => (id, false),
            };
            match token_of(c, id)? {
                Some(token) => {
                    let to = format!("/b/m/{token}?booked=1&{}", zone.query());
                    (Redirect::to(&to).into_response(), wrote)
                }
                None => (again(c, Some(at), AGAIN)?, false),
            }
        }
        Err(why) => {
            let res = match why.field {
                "time" | "date" => retake(c, &p, &zone, at, f, now)?,
                "cap" if why.customer_limit => customer_busy(c, &kind)?,
                "cap" => busy(),
                "type" | "takers" => off(),
                "google" => closed(),
                _ => again(c, Some(at), AGAIN)?,
            };
            // A cap leaves a line on Today.
            (res, why.field == "cap")
        }
    })
}

/// Their time went while they typed: they keep what they typed and pick another beside it.
fn retake(
    c: &Connection,
    p: &Picking,
    zone: &Zone,
    at: i64,
    typed: &Fields,
    now: i64,
) -> rusqlite::Result<Response> {
    let from = Some(zone.date(at));
    let status = StatusCode::CONFLICT;
    if p.kind.fields.enabled && p.kind.staffed {
        let times = open_week(c, p, zone, from, true, now)?.times;
        if !times.is_empty() {
            let days = by_day(times, zone);
            let problem = Some(("at", TAKEN));
            return details(c, status, p.kind, zone, at, typed, problem, Some(&days));
        }
    }
    // Nothing near it to offer: the week view says so, or that booking is closed.
    week(c, status, p, zone, from, false, Some(TAKEN), now)
}

// ---- A manage link ------------------------------------------------------------------------

struct Managed {
    entry: Entry,
    kind: BookingType,
    zone: Zone,
}

fn managed(c: &Connection, token: &str, f: &Fields) -> rusqlite::Result<Option<Managed>> {
    let found: Option<(i64, Option<String>)> = c
        .query_row(
            "SELECT id, visitor_zone FROM bookings WHERE token = ?1",
            [token],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, theirs)) = found else {
        return Ok(None);
    };
    let Some(entry) = calendar::entry(c, id)? else {
        return Ok(None);
    };
    let Some(kind) = calendar::booking_type(c, entry.type_id.unwrap_or_default())? else {
        return Ok(None);
    };
    let named = f.get("tz").cloned().or(theirs).unwrap_or_default();
    let zone = zone_of(c, &named)?;
    Ok(Some(Managed { entry, kind, zone }))
}

impl Managed {
    fn minutes(&self) -> i64 {
        (self.entry.end - self.entry.start) / 60_000
    }

    fn picking<'a>(&'a self, google: &'a Seen) -> Picking<'a> {
        Picking {
            kind: &self.kind,
            minutes: self.minutes(),
            gap: self.entry.gap_minutes,
            moving: Some((self.entry.id, self.entry.start)),
            google,
        }
    }

    fn changeable(&self, now: i64) -> bool {
        !self.entry.cancelled && self.entry.start > now
    }
}

/// The person's first name, never their address.
fn first_name(c: &Connection, email: &str) -> rusqlite::Result<Option<String>> {
    let name = calendar::person_name(c, email)?;
    Ok(name
        .split_whitespace()
        .next()
        .filter(|first| !first.contains('@'))
        .map(str::to_owned))
}

fn summary(c: &Connection, m: &Managed) -> rusqlite::Result<Markup> {
    let who = first_name(c, &m.entry.person)?;
    Ok(html! {
        p { (m.kind.fields.name) ", " (m.minutes()) " minutes" }
        (m.zone.when(m.entry.start))
        @if !m.kind.fields.place.is_empty() { p { "Where: " (m.kind.fields.place) } }
        @if let Some(who) = who { p { "With " (who) } }
    })
}

/// The booking as it stands. `booked` and `done` in the address say what just happened to it.
fn standing(
    c: &Connection,
    status: StatusCode,
    m: &Managed,
    q: &Fields,
    problem: Option<&str>,
    now: i64,
) -> rusqlite::Result<Response> {
    let live = m.changeable(now);
    let booked = live && !get(q, "booked").is_empty();
    let title = if m.entry.cancelled {
        "Cancelled"
    } else if booked {
        "You're booked"
    } else if live && get(q, "done") == "moved" {
        "Your new time is booked"
    } else {
        "Your booking"
    };
    let link = |what: &str| format!("?do={what}&{}", m.zone.query());
    // What just happened is emailed, or the page says it isn't.
    let moved = live && get(q, "done") == "moved";
    let cancelled = m.entry.cancelled && get(q, "done") == "cancelled";
    let told = booked || moved || cancelled;
    let held = told && booking_mail::held(c, m.entry.id, now)?;
    let emailed = told && !held && booking_mail::emailing(c, m.entry.id, now)?;
    let body = html! {
        h1 { (title) }
        // Never the business's own setup: email it hasn't connected is for its staff to see.
        @if (moved || cancelled) && held {
            p.mut { "We didn't email you about this change: we send one address at most three booking emails a day." }
        } @else if moved && !emailed {
            p.mut { (KEEP_LINK) }
        }
        @if let Some(problem) = problem { p.notice role="alert" { (problem) } }
        (summary(c, m)?)
        @if m.entry.cancelled {
            div.row { a.btn.primary href=(format!("/b/{}", m.kind.key)) { "Book again" } }
        } @else {
            div.row {
                a.btn href="?do=ics" { "Add to calendar" }
                @if live {
                    a.btn href=(link("move")) { "Reschedule" }
                    a.btn href=(link("cancel")) { "Cancel booking" }
                }
            }
            @if booked {
                p.mut.row {
                    @if emailed {
                        "We're emailing you these links."
                    } @else if held {
                        "We didn't email you: we send one address at most three booking emails a day. " (KEEP_LINK)
                    } @else {
                        (KEEP_LINK)
                    }
                }
            }
        }
    };
    screen(c, status, &m.kind, false, body)
}

fn confirm_cancel(c: &Connection, m: &Managed) -> rusqlite::Result<Response> {
    let body = html! {
        h1 { "Cancel this booking?" }
        (summary(c, m)?)
        form.row method="post" {
            input type="hidden" name="do" value="cancel";
            input type="hidden" name="revision" value=(m.entry.revision);
            input type="hidden" name="tz" value=(m.zone.name);
            button.danger type="submit" { "Cancel booking" }
            a.btn href=(format!("?{}", m.zone.query())) { "Keep booking" }
        }
    };
    screen(c, StatusCode::OK, &m.kind, false, body)
}

fn confirm_move(c: &Connection, p: &Picking, m: &Managed, at: i64) -> rusqlite::Result<Response> {
    let body = html! {
        h1 { "Your new time" }
        p { (m.kind.fields.name) ", " (m.minutes()) " minutes" }
        (m.zone.when(at))
        form.row method="post" {
            input type="hidden" name="do" value="move";
            input type="hidden" name="at" value=(at);
            input type="hidden" name="revision" value=(m.entry.revision);
            input type="hidden" name="tz" value=(m.zone.name);
            button.primary type="submit" { "Confirm new time" }
            a.btn href=(p.link(&m.zone, &format!("&from={}", m.zone.date(at)))) { "Back" }
        }
    };
    screen(c, StatusCode::OK, &m.kind, false, body)
}

/// Calendar file text: RFC 5545 escapes.
fn ics_text(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\r', "")
        .replace('\n', "\\n")
}

/// A calendar file line, folded at 75 bytes without splitting a character.
fn ics_line(out: &mut String, line: &str) {
    let mut width = 0;
    for ch in line.chars() {
        if width + ch.len_utf8() > 75 {
            out.push_str("\r\n ");
            width = 1;
        }
        out.push(ch);
        width += ch.len_utf8();
    }
    out.push_str("\r\n");
}

/// The booking as a calendar file. It holds nothing the visitor typed, and not the manage link:
/// calendars get shared.
fn ics(c: &Connection, m: &Managed, token: &str, now: i64) -> rusqlite::Result<Response> {
    let stamp = |at: i64| {
        Timestamp::from_millisecond(at)
            .unwrap_or_default()
            .strftime("%Y%m%dT%H%M%SZ")
            .to_string()
    };
    let business = db::setting(c, "business_name")?.unwrap_or_default();
    let mut title = m.kind.fields.name.clone();
    if !business.is_empty() {
        title = format!("{title}, {business}");
    }
    // One id for one booking, which does not give its link away.
    let id: String = Sha256::digest(token.as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".into(),
        "PRODID:-//HighWest//Booking//EN".into(),
        "BEGIN:VEVENT".into(),
        format!("UID:{id}@highwest"),
        format!("DTSTAMP:{}", stamp(now)),
        format!("SEQUENCE:{}", m.entry.revision - 1),
        format!("DTSTART:{}", stamp(m.entry.start)),
        format!("DTEND:{}", stamp(m.entry.end)),
        format!("SUMMARY:{}", ics_text(&title)),
    ];
    if !m.kind.fields.place.is_empty() {
        lines.push(format!("LOCATION:{}", ics_text(&m.kind.fields.place)));
    }
    lines.extend(["END:VEVENT".into(), "END:VCALENDAR".into()]);
    let mut file = String::new();
    for line in &lines {
        ics_line(&mut file, line);
    }
    Ok((
        [
            (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"booking.ics\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        file,
    )
        .into_response())
}

fn look_manage(
    c: &Connection,
    token: &str,
    q: &Fields,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<Response> {
    let Some(m) = managed(c, token, q)? else {
        return Ok(gone());
    };
    match get(q, "do") {
        "ics" if !m.entry.cancelled => ics(c, &m, token, now),
        "cancel" if m.changeable(now) => confirm_cancel(c, &m),
        "move" if m.changeable(now) => {
            let p = m.picking(google);
            let from = time::date_from_input(get(q, "from")).ok();
            match instant(q) {
                Some(at) if p.offers(c, at, now)? => confirm_move(c, &p, &m, at),
                Some(at) => {
                    let from = Some(m.zone.date(at));
                    week(
                        c,
                        StatusCode::OK,
                        &p,
                        &m.zone,
                        from,
                        false,
                        Some(TAKEN),
                        now,
                    )
                }
                None => {
                    let next = !get(q, "next").is_empty();
                    week(c, StatusCode::OK, &p, &m.zone, from, next, None, now)
                }
            }
        }
        _ => standing(c, StatusCode::OK, &m, q, None, now),
    }
}

fn send_manage(
    c: &Connection,
    token: &str,
    f: &Fields,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<(Response, bool)> {
    let Some(m) = managed(c, token, f)? else {
        return Ok((gone(), false));
    };
    let revision = get(f, "revision").parse().unwrap_or(0);
    let actor = calendar::visitor_actor(m.kind.id);
    let at = instant(f);
    let (done, after) = match (get(f, "do"), at) {
        ("cancel", _) => (
            calendar::cancel(c, m.entry.id, revision, &actor, now)?,
            String::from("done=cancelled&"),
        ),
        ("move", Some(at)) => (
            calendar::reschedule(c, m.entry.id, revision, None, at, &actor, now, google)?,
            String::from("done=moved&"),
        ),
        _ => return Ok((standing(c, StatusCode::CONFLICT, &m, f, None, now)?, false)),
    };
    Ok(match done {
        Ok(()) => {
            let to = format!("/b/m/{token}?{after}{}", m.zone.query());
            (Redirect::to(&to).into_response(), true)
        }
        Err(why) => {
            let res = match why.field {
                "time" | "date" => week(
                    c,
                    StatusCode::CONFLICT,
                    &m.picking(google),
                    &m.zone,
                    at.map(|at| m.zone.date(at)),
                    false,
                    Some(TAKEN),
                    now,
                )?,
                "cap" => busy(),
                "takers" => off(),
                "google" => closed(),
                _ => {
                    // Read again: what refused it may be that it changed.
                    let m = managed(c, token, f)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                    let status = StatusCode::CONFLICT;
                    let said = if why.message == calendar::CHANGED {
                        MOVED_ON
                    } else {
                        &why.message
                    };
                    standing(c, status, &m, &Fields::new(), Some(said), now)?
                }
            };
            (res, why.field == "cap")
        }
    })
}

// ---- The two ways in ----------------------------------------------------------------------

/// What a link HighWest never made is answered with, None if it made this one. A restored copy
/// may be missing bookings, so until a person resumes it only says closed.
pub(crate) fn unmade(
    c: &Connection,
    class: Class,
    key: &str,
) -> rusqlite::Result<Option<Response>> {
    let sql = match class {
        Class::Manage => "SELECT EXISTS (SELECT 1 FROM bookings WHERE token = ?1)",
        _ => "SELECT EXISTS (SELECT 1 FROM booking_types WHERE key = ?1)",
    };
    Ok(match c.query_row(sql, [key], |r| r.get(0))? {
        true => None,
        false if engine::paused(c)? => Some(closed()),
        false => Some(gone()),
    })
}

/// A page opened. It changes nothing.
pub(crate) fn look(
    c: &Connection,
    class: Class,
    key: &str,
    query: &str,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<Response> {
    // A restored copy may be missing bookings, so it offers nothing until a person resumes.
    if engine::paused(c)? {
        return Ok(closed());
    }
    let q = fields(query.as_bytes());
    match class {
        Class::Manage => look_manage(c, key, &q, now, google),
        _ => look_booking(c, key, &q, now, google),
    }
}

/// A form posted. The flag says something was written.
pub(crate) fn send(
    c: &Connection,
    class: Class,
    key: &str,
    body: &[u8],
    now: i64,
    google: &Seen,
) -> rusqlite::Result<(Response, bool)> {
    if engine::paused(c)? {
        return Ok((closed(), false));
    }
    let f = fields(body);
    match class {
        Class::Manage => send_manage(c, key, &f, now, google),
        _ => send_booking(c, key, &f, now, google),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_file_text_is_escaped_and_folded_between_characters() {
        assert_eq!(ics_text("a, b; c\\d\r\ne"), "a\\, b\\; c\\\\d\\ne");
        let long = format!("SUMMARY:{}", "é".repeat(80));
        let mut out = String::new();
        ics_line(&mut out, &long);
        assert!(out.lines().all(|l| l.len() <= 75), "{out}");
        assert_eq!(out.replace("\r\n ", "").trim_end(), long);
    }
}
