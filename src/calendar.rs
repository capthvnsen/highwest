//! The calendar's rules. Every write that takes a person's time goes
//! through here, takes an actor, and checks everything inside one transaction. Anyone but a
//! signed-in person (a form, an agent) also keeps to working hours, notice and the offered times.

use crate::booking_mail::{self, Change};
use crate::db::{self, NewContact, Origin};
use crate::google::{self, Seen};
use jiff::civil::{Date, DateTime};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ToSpan, ZonedDateTime};
use rusqlite::{Connection, OptionalExtension, params};

const MINUTE: i64 = 60_000;
const BLOCK_MAX: i64 = 366 * 86_400_000;
/// The most characters of a booking's or a block's note, as the column holds.
pub const NOTE_MAX: usize = 200;

/// Why something was not done: the field to mark and the sentence a person reads.
#[derive(Debug)]
pub struct Refusal {
    pub field: &'static str,
    pub message: String,
    /// True when the visitor's own email or phone is at its public booking limit.
    pub customer_limit: bool,
}

pub type Checked<T> = rusqlite::Result<Result<T, Refusal>>;

fn refuse<T>(field: &'static str, message: impl Into<String>) -> Checked<T> {
    Ok(Err(Refusal {
        field,
        message: message.into(),
        customer_limit: false,
    }))
}

// ---- Clock times --------------------------------------------------------------------------

pub fn zone(c: &Connection) -> rusqlite::Result<TimeZone> {
    let name = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    TimeZone::get(&name).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub fn zoned(at: i64, tz: &TimeZone) -> ZonedDateTime {
    Timestamp::from_millisecond(at)
        .unwrap_or_default()
        .to_zoned_datetime(tz.clone())
}

fn at_minute(date: Date, minute: u16) -> Option<DateTime> {
    date.at(0, 0, 0, 0)
        .checked_add(i64::from(minute).minutes())
        .ok()
}

/// The instant the business clock shows `minute` of `date`. A time the clock skips is `None`;
/// a time it shows twice is the first one.
pub fn clock(date: Date, minute: u16, tz: &TimeZone) -> Option<i64> {
    let amb = tz.to_ambiguous_timestamp(at_minute(date, minute)?);
    if matches!(amb.offset(), AmbiguousOffset::Gap { .. }) {
        return None;
    }
    amb.earlier().ok().map(|t| t.as_millisecond())
}

/// One end of blocked time. Around a clock change it covers more, never less.
pub fn block_edge(at: DateTime, tz: &TimeZone, end: bool) -> Option<i64> {
    let amb = tz.to_ambiguous_timestamp(at);
    let t = if end { amb.later() } else { amb.earlier() };
    t.ok().map(|t| t.as_millisecond())
}

fn range_end(date: Date, to: u16, tz: &TimeZone) -> Option<i64> {
    let amb = tz.to_ambiguous_timestamp(at_minute(date, to)?);
    amb.compatible().ok().map(|t| t.as_millisecond())
}

/// The start times offered on one date: from the start of each working range, every 30 minutes
/// (or every length, if shorter), ending within the range.
pub fn starts(date: Date, ranges: &[(u16, u16)], minutes: u16, tz: &TimeZone) -> Vec<i64> {
    let mut out = Vec::new();
    for &(from, to) in ranges {
        let Some(end) = range_end(date, to, tz) else {
            continue;
        };
        for minute in (from..to).step_by(usize::from(minutes.clamp(1, 30))) {
            if let Some(at) = clock(date, minute, tz)
                && at + i64::from(minutes) * MINUTE <= end
            {
                out.push(at);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The zone written after a time: its short name, in words where that would read "UTC".
pub fn zone_after(at: &ZonedDateTime) -> String {
    match at.strftime("%Z").to_string() {
        short if short == "UTC" => "universal time".into(),
        short => short,
    }
}

/// "Mon 8 Mar 2027 at 9:00 AM EST".
pub fn moment(at: i64, tz: &TimeZone) -> String {
    let at = zoned(at, tz);
    format!(
        "{} at {} {}",
        at.strftime("%a %-d %b %Y"),
        at.strftime(crate::time::CLOCK),
        zone_after(&at)
    )
}

// ---- People and hours ---------------------------------------------------------------------

pub fn person_name(c: &Connection, email: &str) -> rusqlite::Result<String> {
    Ok(
        c.query_row("SELECT name FROM staff WHERE email = ?1", [email], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| email.to_owned()),
    )
}

fn known_person(c: &Connection, email: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM staff WHERE email = ?1)",
        [email],
        |r| r.get(0),
    )
}

/// Removed in Settings, People, and not seen since, as someone is who came back through another
/// way to sign in.
fn removed_person(c: &Connection, email: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM people WHERE email = ?1 AND removed_at IS NULL)
           AND EXISTS (SELECT 1 FROM people p JOIN staff s ON s.email = p.email
                       WHERE p.email = ?1 AND p.removed_at >= s.last_seen_at)",
        [email],
        |r| r.get(0),
    )
}

pub fn takes_bookings(c: &Connection, email: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM calendar_people WHERE email = ?1 AND takes_bookings = 1)",
        [email],
        |r| r.get(0),
    )
}

/// Weekday (0 is Monday), from, to.
pub type Hours = Vec<(u8, u16, u16)>;

/// A person's switch and hours; `None` until they have saved once.
pub fn person_hours(c: &Connection, email: &str) -> rusqlite::Result<Option<(bool, Hours)>> {
    let Some(takes) = c
        .query_row(
            "SELECT takes_bookings FROM calendar_people WHERE email = ?1",
            [email],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut st = c.prepare_cached(
        "SELECT weekday, from_min, to_min FROM hours WHERE email = ?1 ORDER BY weekday, from_min",
    )?;
    let hours = st
        .query_map([email], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some((takes, hours)))
}

pub fn save_hours(
    c: &Connection,
    email: &str,
    takes: bool,
    hours: &Hours,
    actor: &str,
    now: i64,
) -> Checked<()> {
    let tx = c.unchecked_transaction()?;
    // Someone removed can still be switched off, never on: an old tab, or adding them to a
    // booking type, would have customers booked with them again.
    if !known_person(&tx, email)? || (takes && removed_person(&tx, email)?) {
        return refuse("who", "Pick someone on your team.");
    }
    for (i, &(day, from, to)) in hours.iter().enumerate() {
        if day > 6 || from >= to || to > 1440 {
            return refuse("hours", "Each From must be before its To.");
        }
        if hours[..i]
            .iter()
            .any(|&(d, f, t)| d == day && from < t && f < to)
        {
            return refuse("hours", "Two ranges on one day can't overlap.");
        }
        if hours[..i].iter().filter(|h| h.0 == day).count() >= 2 {
            return refuse("hours", "A day can have two ranges.");
        }
    }
    tx.execute(
        "INSERT INTO calendar_people (email, takes_bookings) VALUES (?1, ?2)
         ON CONFLICT (email) DO UPDATE SET takes_bookings = excluded.takes_bookings",
        params![email, takes],
    )?;
    tx.execute("DELETE FROM hours WHERE email = ?1", [email])?;
    for &(day, from, to) in hours {
        tx.execute(
            "INSERT INTO hours (email, weekday, from_min, to_min) VALUES (?1, ?2, ?3, ?4)",
            params![email, day, from, to],
        )?;
    }
    db::activity(
        &tx,
        actor,
        if takes {
            "saved hours, taking bookings"
        } else {
            "saved hours, not taking bookings"
        },
        "calendar",
        email,
        now,
    )?;
    tx.commit()?;
    Ok(Ok(()))
}

fn ranges_on(c: &Connection, email: &str, date: Date) -> rusqlite::Result<Vec<(u16, u16)>> {
    let mut st = c.prepare_cached(
        "SELECT from_min, to_min FROM hours WHERE email = ?1 AND weekday = ?2 ORDER BY from_min",
    )?;
    st.query_map(
        params![email, date.weekday().to_monday_zero_offset()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?
    .collect()
}

// ---- Booking types ------------------------------------------------------------------------

#[derive(Clone)]
pub struct TypeFields {
    pub name: String,
    pub minutes: i64,
    pub gap_minutes: i64,
    pub notice_minutes: i64,
    pub days_ahead: i64,
    pub details: String,
    pub place: String,
    pub enabled: bool,
    pub people: Vec<String>,
    /// Bookings go round the free people in turn, not to whoever has the fewest that day.
    pub take_turns: bool,
}

pub struct BookingType {
    pub id: i64,
    /// The secret part of its public address.
    pub key: String,
    pub fields: TypeFields,
    /// At least one listed person takes bookings.
    pub staffed: bool,
}

fn type_people(c: &Connection, id: i64) -> rusqlite::Result<Vec<String>> {
    let mut st = c.prepare_cached(
        "SELECT email FROM booking_type_people WHERE type_id = ?1 ORDER BY email",
    )?;
    st.query_map([id], |r| r.get(0))?.collect()
}

const TYPE_SELECT: &str =
    "SELECT id, name, minutes, gap_minutes, notice_minutes, days_ahead, details, place, enabled,
   EXISTS (SELECT 1 FROM booking_type_people p JOIN calendar_people k ON k.email = p.email
           WHERE p.type_id = t.id AND k.takes_bookings = 1),
   key, take_turns
 FROM booking_types t";

fn type_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BookingType> {
    Ok(BookingType {
        id: r.get(0)?,
        fields: TypeFields {
            name: r.get(1)?,
            minutes: r.get(2)?,
            gap_minutes: r.get(3)?,
            notice_minutes: r.get(4)?,
            days_ahead: r.get(5)?,
            details: r.get(6)?,
            place: r.get(7)?,
            enabled: r.get(8)?,
            people: Vec::new(),
            take_turns: r.get(11)?,
        },
        staffed: r.get(9)?,
        key: r.get(10)?,
    })
}

pub fn booking_types(c: &Connection) -> rusqlite::Result<Vec<BookingType>> {
    let mut st = c.prepare_cached(&format!("{TYPE_SELECT} ORDER BY name, id"))?;
    let mut types = st
        .query_map([], type_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for t in &mut types {
        t.fields.people = type_people(c, t.id)?;
    }
    Ok(types)
}

/// `limit` types and one more, if there is one, past the first `from`.
pub fn booking_types_page(
    c: &Connection,
    from: usize,
    limit: usize,
) -> rusqlite::Result<Vec<BookingType>> {
    let mut st = c.prepare_cached(&format!("{TYPE_SELECT} ORDER BY id LIMIT ?1 OFFSET ?2"))?;
    let mut types = st
        .query_map(params![limit as i64 + 1, from as i64], type_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for t in &mut types {
        t.fields.people = type_people(c, t.id)?;
    }
    Ok(types)
}

pub fn booking_type(c: &Connection, id: i64) -> rusqlite::Result<Option<BookingType>> {
    let found = c
        .query_row(&format!("{TYPE_SELECT} WHERE id = ?1"), [id], type_row)
        .optional()?;
    let Some(mut t) = found else {
        return Ok(None);
    };
    t.fields.people = type_people(c, id)?;
    Ok(Some(t))
}

pub fn type_by_key(c: &Connection, key: &str) -> rusqlite::Result<Option<BookingType>> {
    let id: Option<i64> = c
        .query_row("SELECT id FROM booking_types WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    id.map_or(Ok(None), |id| booking_type(c, id))
}

/// Adds (`id` is `None`) or saves a booking type. There is no delete: it is turned off.
pub fn save_type(
    c: &Connection,
    id: Option<i64>,
    f: &TypeFields,
    actor: &str,
    now: i64,
) -> Checked<i64> {
    let tx = db::unit(c)?;
    if f.name.is_empty() || f.name.chars().count() > 100 {
        return refuse("name", "Give it a name of up to 100 characters.");
    }
    if !(5..=480).contains(&f.minutes) {
        return refuse("minutes", "Use a length from 5 to 480 minutes.");
    }
    if !(0..=1440).contains(&f.gap_minutes) {
        return refuse("gap", "Use free time from 0 to 1,440 minutes.");
    }
    if !(0..=43_200).contains(&f.notice_minutes) {
        return refuse("notice", "Use a notice from 0 to 720 hours.");
    }
    if !(1..=365).contains(&f.days_ahead) {
        return refuse("ahead", "Use 1 to 365 days ahead.");
    }
    if f.details.chars().count() > 500 {
        return refuse("details", "Keep the details under 500 characters.");
    }
    if f.place.chars().count() > 200 {
        return refuse("place", "Keep Where under 200 characters.");
    }
    if f.people.is_empty() {
        return refuse("people", "Pick at least one person.");
    }
    let before = match id {
        Some(id) => type_people(&tx, id)?,
        None => Vec::new(),
    };
    for p in &f.people {
        if !before.contains(p) && (!known_person(&tx, p)? || removed_person(&tx, p)?) {
            return refuse("people", "Pick people on your team.");
        }
    }
    let values = params![
        f.name,
        f.minutes,
        f.gap_minutes,
        f.notice_minutes,
        f.days_ahead,
        f.details,
        f.place,
        f.enabled,
        now,
        match id {
            Some(id) => id.to_string(),
            None => crate::inbox::random_key(),
        },
        f.take_turns
    ];
    let id = match id {
        Some(id) => {
            let n = tx.execute(
                "UPDATE booking_types SET name = ?1, minutes = ?2, gap_minutes = ?3, notice_minutes = ?4,
                   days_ahead = ?5, details = ?6, place = ?7, enabled = ?8, updated_at = ?9, take_turns = ?11
                 WHERE id = CAST(?10 AS INTEGER)",
                values,
            )?;
            if n == 0 {
                return refuse("missing", "That booking type doesn't exist.");
            }
            id
        }
        None => {
            tx.execute(
                "INSERT INTO booking_types (name, minutes, gap_minutes, notice_minutes, days_ahead, details,
                   place, enabled, created_at, updated_at, key, take_turns)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11)",
                values,
            )?;
            tx.last_insert_rowid()
        }
    };
    tx.execute("DELETE FROM booking_type_people WHERE type_id = ?1", [id])?;
    for p in &f.people {
        tx.execute(
            "INSERT OR IGNORE INTO booking_type_people (type_id, email) VALUES (?1, ?2)",
            params![id, p],
        )?;
    }
    db::activity(
        &tx,
        actor,
        "saved a booking type",
        &format!("booking_type:{id}"),
        &f.name,
        now,
    )?;
    tx.commit()?;
    Ok(Ok(id))
}

// ---- Never double booked ------------------------------------------------------------------

/// The first live row of this person too close to `[start, end)`. The triggers in
/// migration 0013 hold the same rule for any code that skips this.
fn clash(
    c: &Connection,
    person: &str,
    start: i64,
    end: i64,
    gap: i64,
    ignore: i64,
) -> rusqlite::Result<Option<i64>> {
    c.prepare_cached(
        "SELECT id FROM bookings
         WHERE person_email = ?1 AND cancelled_at IS NULL AND id != ?5
           AND end_at > ?2 - 86400000
           AND start_at < ?3 + max(?4, gap_minutes) * 60000
           AND ?2 < end_at + max(?4, gap_minutes) * 60000
         ORDER BY start_at LIMIT 1",
    )?
    .query_row(params![person, start, end, gap, ignore], |r| r.get(0))
    .optional()
}

/// The time being asked for.
struct Want<'a> {
    kind: &'a BookingType,
    start: i64,
    end: i64,
    gap: i64,
    /// The row being moved, which cannot clash with itself; 0 for a new booking.
    ignore: i64,
    /// Not a signed-in person: only offered times.
    strict: bool,
    /// Someone on a public page, held to the public booking caps.
    visitor: bool,
    /// Who has the booking being moved, and keeps it if free.
    keep: Option<&'a str>,
    /// Who already holds exactly this time, so Google is not asked about them again.
    held: Option<&'a str>,
}

/// Whether a Google busy time is within `gap` of `[start, end)`.
fn taken(busy: &[(i64, i64)], start: i64, end: i64, gap: i64) -> bool {
    let apart = gap * MINUTE;
    busy.iter()
        .any(|&(from, to)| start < to + apart && from < end + apart)
}

/// A person's Google busy times around the time wanted; `None` is no readable answer.
fn google_around(
    c: &Connection,
    w: &Want,
    p: &str,
    google: &Seen,
) -> rusqlite::Result<Option<bool>> {
    if w.held == Some(p) {
        return Ok(Some(false));
    }
    let apart = w.gap * MINUTE;
    Ok(google
        .busy(c, p, w.start - apart, w.end + apart)?
        .map(|busy| taken(&busy, w.start, w.end, w.gap)))
}

fn offered(c: &Connection, w: &Want, person: &str, tz: &TimeZone) -> rusqlite::Result<bool> {
    let date = zoned(w.start, tz).date();
    let minutes = ((w.end - w.start) / MINUTE) as u16;
    Ok(starts(date, &ranges_on(c, person, date)?, minutes, tz).contains(&w.start))
}

fn within_hours(
    c: &Connection,
    (start, end): (i64, i64),
    person: &str,
    tz: &TimeZone,
) -> rusqlite::Result<bool> {
    let date = zoned(start, tz).date();
    Ok(ranges_on(c, person, date)?.iter().any(|&(from, to)| {
        range_end(date, from, tz).is_some_and(|f| f <= start)
            && range_end(date, to, tz).is_some_and(|t| end <= t)
    }))
}

/// Whether a booking falls outside its person's working hours: allowed from here, but worth
/// saying.
pub fn outside_hours(c: &Connection, id: i64) -> rusqlite::Result<bool> {
    let Some(e) = entry(c, id)? else {
        return Ok(false);
    };
    Ok(!within_hours(c, (e.start, e.end), &e.person, &zone(c)?)?)
}

/// Date limits, checked whenever the time itself is being chosen.
fn check_time(w: &Want, tz: &TimeZone, now: i64) -> Checked<()> {
    let date = zoned(w.start, tz).date();
    let today = zoned(now, tz).date();
    if date < today {
        return refuse("date", "Pick today or a later day.");
    }
    let days = w.kind.fields.days_ahead;
    if today.checked_add(days.days()).is_ok_and(|last| date > last) {
        return refuse(
            "date",
            format!("This booking type can be booked {days} days ahead at most."),
        );
    }
    if w.strict && w.start < now + w.kind.fields.notice_minutes * MINUTE {
        return refuse("time", "That's too soon to book.");
    }
    Ok(Ok(()))
}

pub const NOBODY_TAKES: &str = "Nobody on this booking type takes bookings yet.";

/// The person who gets this time: the one asked for, or whoever is free with the fewest bookings
/// starting that day, then the longest since their last one, then by email. A type that takes
/// turns skips the day's count and goes by the longest since their last booking of that type
/// (none yet comes first).
fn assign(
    c: &Connection,
    w: &Want,
    wanted: Option<&str>,
    tz: &TimeZone,
    google: &Seen,
) -> Checked<String> {
    let f = &w.kind.fields;
    if let Some(p) = wanted {
        let name = person_name(c, p)?;
        if !f.people.iter().any(|x| x == p) {
            return refuse("person", format!("{name} isn't on this booking type."));
        }
        if !takes_bookings(c, p)? {
            return refuse("person", format!("{name} doesn't take bookings."));
        }
        if w.strict && !offered(c, w, p, tz)? {
            return refuse("time", "That time isn't offered.");
        }
        if clash(c, p, w.start, w.end, w.gap, w.ignore)?.is_some() {
            return refuse("time", format!("{name} is busy then."));
        }
        return match google_around(c, w, p, google)? {
            Some(false) => Ok(Ok(p.to_owned())),
            Some(true) => refuse("time", format!("{name} is busy then.")),
            None => refuse("google", google::UNAVAILABLE),
        };
    }
    let mut anyone = false;
    for p in &f.people {
        anyone = anyone || takes_bookings(c, p)?;
    }
    if !anyone {
        return refuse("takers", NOBODY_TAKES);
    }
    let date = zoned(w.start, tz).date();
    let midnight = |d: Date| {
        d.at(0, 0, 0, 0)
            .to_zoned_datetime(tz.clone())
            .map(|z| z.timestamp().as_millisecond())
            .map_err(|_| rusqlite::Error::InvalidQuery)
    };
    let day = midnight(date)?;
    let next = midnight(date.tomorrow().map_err(|_| rusqlite::Error::InvalidQuery)?)?;
    let mut free = Vec::new();
    let mut full = false;
    let (mut checked, mut unchecked) = (false, false);
    for p in &f.people {
        if !takes_bookings(c, p)?
            || (w.strict && !offered(c, w, p, tz)?)
            || clash(c, p, w.start, w.end, w.gap, w.ignore)?.is_some()
        {
            continue;
        }
        match google_around(c, w, p, google)? {
            None => {
                unchecked = true;
                continue;
            }
            Some(true) => {
                checked = true;
                continue;
            }
            Some(false) => checked = true,
        }
        if w.visitor && public_that_day(c, p, day, next, w.ignore)? >= PUBLIC_PER_DAY {
            full = true;
            continue;
        }
        let (count, last): (i64, Option<i64>) = if f.take_turns {
            // Turns: only when this person last got one of this type counts.
            let last = c.query_row(
                "SELECT max(coalesce(assigned_at, created_at)) FROM bookings
                 WHERE type_id = ?1 AND person_email = ?2 AND kind = 'booking'
                   AND cancelled_at IS NULL AND id != ?3",
                params![w.kind.id, p, w.ignore],
                |r| r.get(0),
            )?;
            (0, last)
        } else {
            let count = c.query_row(
                "SELECT count(*) FROM bookings WHERE person_email = ?1 AND cancelled_at IS NULL
                   AND kind = 'booking' AND start_at >= ?2 AND start_at < ?3 AND id != ?4",
                params![p, day, next, w.ignore],
                |r| r.get(0),
            )?;
            let last = c.query_row(
                "SELECT last_assigned_at FROM calendar_people WHERE email = ?1",
                [p],
                |r| r.get(0),
            )?;
            (count, last)
        };
        // Staff may book outside hours, but someone working then goes first.
        let off = !within_hours(c, (w.start, w.end), p, tz)?;
        free.push((off, w.keep != Some(p.as_str()), count, last, p.clone()));
    }
    // Still asking: nobody is picked until every answer is in.
    if google.waiting() {
        return refuse("google", google::UNAVAILABLE);
    }
    match free.into_iter().min() {
        Some((.., p)) => Ok(Ok(p)),
        None if full => refuse("cap", BUSY),
        None if unchecked && !checked => refuse("google", google::UNAVAILABLE),
        None if w.strict => refuse("time", "Nobody on this booking type is free then."),
        // Staff may go outside hours, so only other bookings, blocks and Google stand in the way.
        None => refuse(
            "time",
            "Everyone on this booking type is already booked, blocked or busy then.",
        ),
    }
}

fn assigned(c: &Connection, person: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE calendar_people SET last_assigned_at = ?1 WHERE email = ?2",
        params![now, person],
    )?;
    Ok(())
}

// ---- Public booking -----------------------------------------------------------------------

/// Upcoming public bookings one email, and one phone number, may hold.
pub const PUBLIC_PER_ADDRESS: i64 = 3;
/// Public bookings an hour, for the whole app.
pub const PUBLIC_PER_HOUR: i64 = 30;
/// Public bookings one person takes on one day.
pub const PUBLIC_PER_DAY: i64 = 15;
/// What a visitor reads at any of these caps, whichever it is.
pub const BUSY: &str = "Online booking is busy right now.";
const LIMITED: &str = "booking_limited_at";

/// The actor of what a visitor does on a booking type's public pages.
pub fn visitor_actor(type_id: i64) -> String {
    format!("booking:{type_id}")
}

fn is_visitor(actor: &str) -> bool {
    actor.starts_with("booking:")
}

fn public_that_day(
    c: &Connection,
    person: &str,
    day: i64,
    next: i64,
    ignore: i64,
) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM bookings WHERE person_email = ?1 AND cancelled_at IS NULL
           AND source = 'public' AND start_at >= ?2 AND start_at < ?3 AND id != ?4",
        params![person, day, next, ignore],
        |r| r.get(0),
    )
}

/// The cap one more public booking would pass: `Some(true)` the one on the whole app,
/// `Some(false)` the one on this email or phone alone.
fn over_cap(c: &Connection, email: &str, phone: &str, now: i64) -> rusqlite::Result<Option<bool>> {
    let made: i64 = c.query_row(
        "SELECT count(*) FROM bookings WHERE token IS NOT NULL AND created_at > ?1",
        [now - 3_600_000],
        |r| r.get(0),
    )?;
    if made >= PUBLIC_PER_HOUR {
        return Ok(Some(true));
    }
    for (column, value) in [("email", email), ("phone", phone)] {
        let held: i64 = c.query_row(
            &format!(
                "SELECT count(*) FROM bookings WHERE token IS NOT NULL AND {column} = ?1
                   AND start_at > ?2 AND cancelled_at IS NULL"
            ),
            params![value, now],
            |r| r.get(0),
        )?;
        if held >= PUBLIC_PER_ADDRESS {
            return Ok(Some(false));
        }
    }
    Ok(None)
}

/// Keeps that a cap turned a visitor away, so Today can say so.
fn limited(tx: db::Unit<'_>, now: i64) -> rusqlite::Result<()> {
    db::set_setting(&tx, LIMITED, &now.to_string())?;
    tx.commit()
}

/// A cap turned a visitor away in the last day.
pub fn was_limited(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    within_a_day(c, LIMITED, now)
}

const SHARED_LIMIT: &str = "booking_proxy_limited_at";

/// Keeps that the one limit behind an unlisted proxy turned a visitor away.
pub fn shared_limit_hit(c: &Connection, now: i64) -> rusqlite::Result<()> {
    db::set_setting(c, SHARED_LIMIT, &now.to_string())
}

pub fn shared_limit_was_hit(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    within_a_day(c, SHARED_LIMIT, now)
}

fn within_a_day(c: &Connection, key: &str, now: i64) -> rusqlite::Result<bool> {
    Ok(db::setting(c, key)?
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|at| at > now - 86_400_000))
}

/// The start times a visitor may pick in `[from, to)`: those at which someone on the type takes
/// bookings, works and is free for `minutes` with `gap` around them. `ignore` is the booking
/// being moved. Picking one is checked again by `book` and `reschedule`.
#[allow(clippy::too_many_arguments)]
pub fn open_times(
    c: &Connection,
    kind: &BookingType,
    minutes: i64,
    gap: i64,
    ignore: i64,
    from: i64,
    to: i64,
    now: i64,
    google: &Seen,
) -> rusqlite::Result<Vec<i64>> {
    let tz = zone(c)?;
    let today = zoned(now, &tz).date();
    let Ok(last) = today.checked_add(kind.fields.days_ahead.days()) else {
        return Ok(Vec::new());
    };
    let first = zoned(from, &tz).date().max(today);
    let last = zoned(to - 1, &tz).date().min(last);
    let soonest = from.max(now + kind.fields.notice_minutes * MINUTE);
    let length = minutes * MINUTE;
    let mut out = std::collections::BTreeSet::new();
    for person in &kind.fields.people {
        if !takes_bookings(c, person)? {
            continue;
        }
        // Read once for the whole span; the rule is `clash`'s.
        let busy = c
            .prepare_cached(
                "SELECT start_at, end_at, gap_minutes FROM bookings
                 WHERE person_email = ?1 AND cancelled_at IS NULL AND id != ?4
                   AND end_at > ?2 - 86400000 AND start_at < ?3 + 172800000",
            )?
            .query_map(params![person, from, to, ignore], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<(i64, i64, i64)>>>()?;
        let mut free = Vec::new();
        let mut date = first;
        while date <= last {
            for at in starts(date, &ranges_on(c, person, date)?, minutes as u16, &tz) {
                if at >= soonest
                    && at < to
                    && !busy.iter().any(|&(start, end, other)| {
                        let apart = gap.max(other) * MINUTE;
                        start < at + length + apart && at < end + apart
                    })
                {
                    free.push(at);
                }
            }
            let Ok(next) = date.tomorrow() else {
                break;
            };
            date = next;
        }
        // Google is asked only about someone HighWest itself finds a time for.
        if free.is_empty() {
            continue;
        }
        let apart = gap * MINUTE;
        let Some(theirs) = google.busy(c, person, from - apart, to + length + apart)? else {
            continue;
        };
        out.extend(
            free.into_iter()
                .filter(|&at| !taken(&theirs, at, at + length, gap)),
        );
    }
    Ok(out.into_iter().collect())
}

// ---- Bookings -----------------------------------------------------------------------------

pub enum Customer {
    Existing(i64),
    /// Already cleaned: the email lower case, the phone in E.164.
    New {
        name: String,
        email: Option<String>,
        phone: Option<String>,
    },
    /// Someone on a public booking page, matched and filled as a form's sender is. Already
    /// cleaned, as `New` is.
    Visitor {
        name: String,
        email: String,
        phone: String,
        /// The box agreeing to text messages was ticked.
        consent: bool,
        /// The time zone they picked their time in.
        zone: String,
        /// Anything they wrote, a stranger's words.
        notes: String,
    },
}

pub struct Request {
    pub type_id: i64,
    /// `None` is whoever is free.
    pub person: Option<String>,
    pub start: i64,
    pub customer: Customer,
    /// One per form shown.
    pub key: String,
    /// The "Email the customer" box.
    pub email_customer: bool,
}

#[derive(Debug)]
pub enum Booked {
    New(i64),
    /// This form was already sent: the booking it made.
    Again(i64),
}

fn note(c: &Connection, contact: i64, body: &str, actor: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![contact, body, actor, now],
    )?;
    Ok(())
}

/// Matches by email, then phone; none creates a contact; a match only has its blanks filled.
/// Owner and consent never change.
fn contact_for(
    c: &Connection,
    customer: &Customer,
    kind: &str,
    by: &Origin,
    now: i64,
) -> Checked<i64> {
    let (name, email, phone) = match customer {
        Customer::Existing(id) => {
            return match db::contact(c, *id)? {
                Some(_) => Ok(Ok(*id)),
                None => refuse("contact", "That contact doesn't exist any more."),
            };
        }
        Customer::New { name, email, phone } => (name, email, phone),
        Customer::Visitor {
            name,
            email,
            phone,
            consent,
            ..
        } => {
            let page = format!("{kind} booking page");
            let consent = consent.then_some(page.as_str());
            return crate::inbox::visitor_contact(c, name, email, phone, consent, by, now).map(Ok);
        }
    };
    if name.is_empty() && email.is_none() && phone.is_none() {
        return refuse("contact", "Pick a contact, or add a name, email or phone.");
    }
    if name.chars().count() > 100 || email.as_ref().is_some_and(|e| e.chars().count() > 200) {
        return refuse("contact", "Keep the name and email shorter.");
    }
    let find = |column: &str, value: &Option<String>| -> rusqlite::Result<Option<i64>> {
        let Some(value) = value else {
            return Ok(None);
        };
        c.query_row(
            &format!("SELECT id FROM contacts WHERE {column} = ?1"),
            [value],
            |r| r.get(0),
        )
        .optional()
    };
    let by_email = find("email", email)?;
    let by_phone = find("phone", phone)?;
    let (first, last) = name
        .split_once(char::is_whitespace)
        .map_or((name.as_str(), ""), |(a, b)| (a, b.trim()));
    let Some(id) = by_email.or(by_phone) else {
        let n = NewContact {
            first_name: first.to_owned(),
            last_name: last.to_owned(),
            email: email.clone(),
            phone: phone.clone(),
            company: String::new(),
        };
        let owner = by.actor.strip_prefix("person:");
        let source = if by.cause == "person" {
            "manual"
        } else {
            "form"
        };
        return match db::insert_contact(c, &n, owner, source, by, now)? {
            db::Added::Yes(id) => Ok(Ok(id)),
            _ => Err(rusqlite::Error::InvalidQuery),
        };
    };
    let Some(old) = db::contact(c, id)? else {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    };
    let fill_name = old.first_name.is_empty() && old.last_name.is_empty() && !name.is_empty();
    let fill_email = old.email.is_none() && email.is_some() && by_email.is_none();
    let fill_phone = old.phone.is_none() && phone.is_some() && by_phone.is_none();
    if fill_name || fill_email || fill_phone {
        c.execute(
            "UPDATE contacts SET
               first_name = CASE WHEN ?1 THEN ?2 ELSE first_name END,
               last_name = CASE WHEN ?1 THEN ?3 ELSE last_name END,
               email = CASE WHEN ?4 THEN ?5 ELSE email END,
               phone = CASE WHEN ?6 THEN ?7 ELSE phone END
             WHERE id = ?8",
            params![
                fill_name, first, last, fill_email, email, fill_phone, phone, id
            ],
        )?;
        let what: Vec<&str> = [
            (fill_name, "name"),
            (fill_email, "email"),
            (fill_phone, "phone"),
        ]
        .iter()
        .filter_map(|(on, word)| on.then_some(*word))
        .collect();
        db::activity(
            c,
            by.actor,
            "filled in details",
            &format!("contact:{id}"),
            &what.join(", "),
            now,
        )?;
    }
    // What was typed and is not on the contact is kept in a note: nothing is lost or overwritten.
    let kept = db::contact(c, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    for (what, typed, has, other) in [
        ("email", email, &kept.email, by_email),
        ("phone number", phone, &kept.phone, by_phone),
    ] {
        if let Some(typed) = typed
            && has.as_ref() != Some(typed)
        {
            let why = if other.is_some() {
                "another contact has"
            } else {
                "isn't this contact's"
            };
            note(
                c,
                id,
                &format!("Booked with the {what} {typed}, which {why}."),
                by.actor,
                now,
            )?;
        }
    }
    Ok(Ok(id))
}

/// A line on the contact's timeline, and the contact moves to the top of the list.
fn history(
    c: &Connection,
    contact: i64,
    action: &str,
    detail: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, contact],
    )?;
    db::activity(c, actor, action, &format!("contact:{contact}"), detail, now)
}

fn described(
    c: &Connection,
    kind: &str,
    start: i64,
    person: &str,
    tz: &TimeZone,
) -> rusqlite::Result<String> {
    Ok(format!(
        "{kind}, {} with {}",
        moment(start, tz),
        person_name(c, person)?
    ))
}

/// `google` is what Google said of the people: a caller whose `google` is still waiting after
/// this saves nothing and runs again.
pub fn book(c: &Connection, r: &Request, actor: &str, now: i64, google: &Seen) -> Checked<Booked> {
    let tx = db::unit(c)?;
    let used: Option<(i64, Option<i64>, i64)> = tx
        .query_row(
            "SELECT id, type_id, start_at FROM bookings WHERE request_key = ?1",
            [&r.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((id, type_id, start)) = used {
        return if type_id == Some(r.type_id) && start == r.start {
            Ok(Ok(Booked::Again(id)))
        } else {
            refuse("form", "This form was already used. Start a new booking.")
        };
    }
    if !(16..=64).contains(&r.key.len()) {
        return refuse("form", "Start a new booking.");
    }
    let Some(kind) = booking_type(&tx, r.type_id)? else {
        return refuse("type", "Pick a booking type.");
    };
    let by = Origin::of(actor);
    let tz = zone(&tx)?;
    let want = Want {
        start: r.start,
        end: r.start + kind.fields.minutes * MINUTE,
        gap: kind.fields.gap_minutes,
        ignore: 0,
        strict: by.cause != "person",
        visitor: is_visitor(actor),
        keep: None,
        held: None,
        kind: &kind,
    };
    if let Err(why) = check_time(&want, &tz, now)? {
        return Ok(Err(why));
    }
    // Only a new booking: one already made can still be moved after its type is turned off.
    if !kind.fields.enabled {
        return refuse("type", "This booking type is off.");
    }
    let public = match &r.customer {
        Customer::Visitor {
            email,
            phone,
            zone,
            notes,
            ..
        } => Some((email, phone, zone, notes)),
        _ => None,
    };
    if let Some((email, phone, ..)) = public
        && let Some(everyone) = over_cap(&tx, email, phone, now)?
    {
        // One customer holding their three is not a burst: Today hears only of the app's cap.
        if everyone {
            limited(tx, now)?;
        }
        return Ok(Err(Refusal {
            field: "cap",
            message: BUSY.into(),
            customer_limit: !everyone,
        }));
    }
    let person = match assign(&tx, &want, r.person.as_deref(), &tz, google)? {
        Ok(p) => p,
        Err(why) if why.field == "cap" => {
            limited(tx, now)?;
            return Ok(Err(why));
        }
        Err(why) => return Ok(Err(why)),
    };
    let contact = match contact_for(&tx, &r.customer, &kind.fields.name, &by, now)? {
        Ok(id) => id,
        Err(why) => return Ok(Err(why)),
    };
    tx.execute(
        "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, gap_minutes,
           source, request_key, created_at, updated_at, assigned_at, token, email, phone, visitor_zone, note)
         VALUES ('booking', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            kind.id,
            person,
            contact,
            want.start,
            want.end,
            want.gap,
            if want.visitor { "public" } else { "staff" },
            r.key,
            now,
            public.map(|_| crate::inbox::random_key()),
            public.map(|p| p.0),
            public.map(|p| p.1),
            public.map(|p| p.2),
            public.map_or("", |p| p.3),
        ],
    )?;
    let id = tx.last_insert_rowid();
    assigned(&tx, &person, now)?;
    let detail = described(&tx, &kind.fields.name, want.start, &person, &tz)?;
    history(&tx, contact, "booked", &detail, actor, now)?;
    let data = serde_json::json!({ "typeId": kind.id, "bookingId": id });
    crate::engine::booked(&tx, contact, &data, now)?;
    happened(&tx, "booking_made", contact, kind.id, id, &by, now)?;
    booking_mail::changed(&tx, id, Change::Made, r.email_customer, &by, now)?;
    tx.commit()?;
    Ok(Ok(Booked::New(id)))
}

pub(crate) const CHANGED: &str = "Someone changed this booking. Check it and try again.";
const STARTED: &str = "This booking has already started, so it can't be changed here.";

/// Moves a booking in one update, keeping its length and free time. `revision` is the one the
/// person was looking at. On any refusal the booking is untouched.
#[allow(clippy::too_many_arguments)]
pub fn reschedule(
    c: &Connection,
    id: i64,
    revision: i64,
    wanted: Option<&str>,
    start: i64,
    actor: &str,
    now: i64,
    google: &Seen,
) -> Checked<()> {
    let tx = db::unit(c)?;
    let Some(old) = entry(&tx, id)?.filter(|e| e.contact_id.is_some() && !e.cancelled) else {
        return refuse("form", "That booking is gone.");
    };
    let visitor = is_visitor(actor);
    let person_asks = Origin::of(actor).cause == "person";
    // What has started is history: only a signed-in person changes it.
    if !person_asks && old.start <= now {
        return refuse("started", STARTED);
    }
    if old.revision != revision {
        // A visitor's or an agent's move sent again after a slow answer has already happened.
        if !person_asks && old.start == start && wanted.is_none_or(|p| p == old.person) {
            return Ok(Ok(()));
        }
        return refuse("form", CHANGED);
    }
    let Some(kind) = booking_type(&tx, old.type_id.unwrap_or_default())? else {
        return refuse("type", "That booking type doesn't exist.");
    };
    let tz = zone(&tx)?;
    let want = Want {
        start,
        end: start + (old.end - old.start),
        gap: old.gap_minutes,
        ignore: id,
        strict: !person_asks,
        visitor,
        // Nobody picked a person, so it stays with theirs if free.
        keep: (!person_asks).then_some(old.person.as_str()),
        held: (start == old.start).then_some(old.person.as_str()),
        kind: &kind,
    };
    // Handing a booking to someone else at the same time chooses no new time.
    if start != old.start
        && let Err(why) = check_time(&want, &tz, now)?
    {
        return Ok(Err(why));
    }
    let person = match assign(&tx, &want, wanted, &tz, google)? {
        Ok(p) => p,
        Err(why) if why.field == "cap" => {
            limited(tx, now)?;
            return Ok(Err(why));
        }
        Err(why) => return Ok(Err(why)),
    };
    if person == old.person && start == old.start {
        return Ok(Ok(()));
    }
    tx.execute(
        "UPDATE bookings SET person_email = ?1, start_at = ?2, end_at = ?3, revision = revision + 1,
           updated_at = ?4, assigned_at = CASE WHEN person_email = ?1 THEN assigned_at ELSE ?4 END,
           no_show_at = CASE WHEN start_at = ?2 THEN no_show_at END
         WHERE id = ?5",
        params![person, want.start, want.end, now, id],
    )?;
    if person != old.person {
        assigned(&tx, &person, now)?;
    }
    let mut detail = described(&tx, &old.type_name, start, &person, &tz)?;
    // As for a contact or a deal: an agent's change keeps what it replaced.
    if Origin::of(actor).cause == "agent" {
        let was = person_name(&tx, &old.person)?;
        detail = format!("{detail}, was {} with {was}", moment(old.start, &tz));
    }
    history(
        &tx,
        old.contact_id.unwrap_or_default(),
        "rescheduled a booking",
        &detail,
        actor,
        now,
    )?;
    let by = Origin::of(actor);
    // A new person at the same time moves nothing the customer or a workflow waits for.
    if start != old.start {
        // One that came with an old account is an ordinary booking once it is moved here.
        tx.execute(
            "UPDATE moved SET made = 0 WHERE kind = 'booking' AND new_id = ?1",
            [id],
        )?;
        crate::engine::booking_changed(&tx, id, "booking moved", now)?;
        happened(
            &tx,
            "booking_moved",
            old.contact_id.unwrap_or_default(),
            kind.id,
            id,
            &by,
            now,
        )?;
    }
    booking_mail::changed(&tx, id, Change::Moved { from: &old }, true, &by, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

/// The event workflows start from and wait for.
fn happened(
    c: &Connection,
    event: &str,
    contact: i64,
    type_id: i64,
    booking: i64,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<()> {
    let data = serde_json::json!({ "typeId": type_id, "bookingId": booking }).to_string();
    db::event(c, event, contact, None, data, by, now)?;
    Ok(())
}

pub fn cancel(c: &Connection, id: i64, revision: i64, actor: &str, now: i64) -> Checked<()> {
    cancel_telling(c, id, revision, true, actor, now)
}

/// `cancel` with the "Email the customer" box.
pub fn cancel_telling(
    c: &Connection,
    id: i64,
    revision: i64,
    tell: bool,
    actor: &str,
    now: i64,
) -> Checked<()> {
    let tx = db::unit(c)?;
    let Some(old) = entry(&tx, id)?.filter(|e| e.contact_id.is_some()) else {
        return refuse("form", "That booking is gone.");
    };
    if old.cancelled {
        return Ok(Ok(()));
    }
    if Origin::of(actor).cause != "person" && old.start <= now {
        return refuse("started", STARTED);
    }
    if old.revision != revision {
        return refuse("form", CHANGED);
    }
    end_row(&tx, id, actor, now)?;
    let tz = zone(&tx)?;
    let detail = described(&tx, &old.type_name, old.start, &old.person, &tz)?;
    history(
        &tx,
        old.contact_id.unwrap_or_default(),
        "cancelled a booking",
        &detail,
        actor,
        now,
    )?;
    let by = Origin::of(actor);
    crate::engine::booking_changed(&tx, id, "booking cancelled", now)?;
    happened(
        &tx,
        "booking_cancelled",
        old.contact_id.unwrap_or_default(),
        old.type_id.unwrap_or_default(),
        id,
        &by,
        now,
    )?;
    booking_mail::changed(&tx, id, Change::Cancelled, tell, &by, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

const NO_SHOW: &str = "booking_no_show";

/// Marks a booking that has started as missed by the customer, or takes that back. Marking starts
/// workflows once for each time the booking is for, however often it is undone and marked again.
/// Undoing starts nothing, and ends what the mark started.
pub fn mark_no_show(c: &Connection, id: i64, missed: bool, actor: &str, now: i64) -> Checked<()> {
    let tx = db::unit(c)?;
    let Some(e) = entry(&tx, id)?.filter(|e| e.contact_id.is_some()) else {
        return refuse("form", "That booking is gone.");
    };
    if e.cancelled {
        return refuse("form", "This booking was cancelled, so nobody missed it.");
    }
    if e.start > now {
        return refuse("form", "This booking hasn't started yet.");
    }
    if e.no_show == missed {
        return Ok(Ok(()));
    }
    let (contact, by) = (e.contact_id.unwrap_or_default(), Origin::of(actor));
    tx.execute(
        "UPDATE bookings SET no_show_at = ?1, updated_at = ?2 WHERE id = ?3",
        params![missed.then_some(now), now, id],
    )?;
    let detail = described(&tx, &e.type_name, e.start, &e.person, &zone(&tx)?)?;
    let action = if missed {
        "marked a booking as a no-show"
    } else {
        "undid a no-show"
    };
    history(&tx, contact, action, &detail, actor, now)?;
    if !missed {
        let ended = crate::engine::no_show_undone(&tx, id, now)?;
        // As with stopping a run: only a person throws away what waits for one.
        if ended && by.cause == "agent" {
            return refuse(
                "undo",
                "Undoing this would stop a workflow it started. A person does that on the booking.",
            );
        }
    } else if !told_no_show(&tx, &e)? {
        let data = serde_json::json!({
            "typeId": e.type_id, "bookingId": id, "startAt": e.start
        });
        db::event(&tx, NO_SHOW, contact, None, data.to_string(), &by, now)?;
    }
    tx.commit()?;
    Ok(Ok(()))
}

/// Whether workflows have already heard that this booking, at this time, was missed.
pub fn told_no_show(c: &Connection, e: &Entry) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM events WHERE contact_id = ?1 AND type = ?2
           AND json_extract(data, '$.bookingId') = ?3 AND json_extract(data, '$.startAt') = ?4)",
        params![e.contact_id, NO_SHOW, e.id, e.start],
        |r| r.get(0),
    )
}

fn end_row(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE bookings SET cancelled_at = ?1, cancelled_by = ?2, revision = revision + 1,
           updated_at = ?1 WHERE id = ?3 AND cancelled_at IS NULL",
        params![now, actor, id],
    )?;
    Ok(())
}

// ---- Blocked time -------------------------------------------------------------------------

pub fn block(
    c: &Connection,
    person: &str,
    start: i64,
    end: i64,
    text: &str,
    actor: &str,
    now: i64,
) -> Checked<i64> {
    let tx = c.unchecked_transaction()?;
    if !known_person(&tx, person)? {
        return refuse("person", "Pick someone on your team.");
    }
    if end <= start {
        return refuse("until", "To must be after From.");
    }
    if end - start > BLOCK_MAX {
        return refuse("until", "Block up to a year at a time.");
    }
    if text.chars().count() > NOTE_MAX {
        return refuse("note", "Keep the note under 200 characters.");
    }
    if let Some(id) = clash(&tx, person, start, end, 0, 0)?
        && let Some(other) = entry(&tx, id)?
    {
        let name = person_name(&tx, person)?;
        let tz = zone(&tx)?;
        return refuse(
            "from",
            match other.contact_id {
                Some(_) => format!(
                    "{name} has a booking then: {}, {}.",
                    other.contact,
                    moment(other.start, &tz)
                ),
                None => format!("{name} is already blocked then."),
            },
        );
    }
    tx.execute(
        "INSERT INTO bookings (kind, person_email, start_at, end_at, note, source, created_at, updated_at)
         VALUES ('block', ?1, ?2, ?3, ?4, 'staff', ?5, ?5)",
        params![person, start, end, text, now],
    )?;
    let id = tx.last_insert_rowid();
    db::activity(&tx, actor, "blocked time", "calendar", person, now)?;
    tx.commit()?;
    Ok(Ok(id))
}

pub fn unblock(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    if let Some(e) = entry(&tx, id)?.filter(|e| e.contact_id.is_none() && !e.cancelled) {
        end_row(&tx, id, actor, now)?;
        db::activity(
            &tx,
            actor,
            "removed blocked time",
            "calendar",
            &e.person,
            now,
        )?;
    }
    tx.commit()
}

// ---- Reading ------------------------------------------------------------------------------

/// A booking or blocked time, with the names a screen shows. A block has no contact.
pub struct Entry {
    pub id: i64,
    pub type_id: Option<i64>,
    pub type_name: String,
    pub person: String,
    pub person_name: String,
    pub contact_id: Option<i64>,
    pub contact: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub start: i64,
    pub end: i64,
    pub gap_minutes: i64,
    pub revision: i64,
    pub note: String,
    pub cancelled: bool,
    pub no_show: bool,
}

const ENTRY_SELECT: &str = "SELECT b.id, b.type_id, coalesce(t.name, ''), b.person_email,
   coalesce(nullif(s.name, ''), b.person_email), b.contact_id,
   coalesce(nullif(trim(k.first_name || ' ' || k.last_name), ''), k.email, k.phone, ''),
   k.email, k.phone, b.start_at, b.end_at, b.gap_minutes, b.revision, b.note, b.cancelled_at IS NOT NULL,
   b.no_show_at IS NOT NULL
 FROM bookings b
 LEFT JOIN booking_types t ON t.id = b.type_id
 LEFT JOIN staff s ON s.email = b.person_email
 LEFT JOIN contacts k ON k.id = b.contact_id";

fn entry_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        type_id: r.get(1)?,
        type_name: r.get(2)?,
        person: r.get(3)?,
        person_name: r.get(4)?,
        contact_id: r.get(5)?,
        contact: r.get(6)?,
        email: r.get(7)?,
        phone: r.get(8)?,
        start: r.get(9)?,
        end: r.get(10)?,
        gap_minutes: r.get(11)?,
        revision: r.get(12)?,
        note: r.get(13)?,
        cancelled: r.get(14)?,
        no_show: r.get(15)?,
    })
}

pub fn entry(c: &Connection, id: i64) -> rusqlite::Result<Option<Entry>> {
    c.query_row(&format!("{ENTRY_SELECT} WHERE b.id = ?1"), [id], entry_row)
        .optional()
}

/// Live bookings and blocks touching `[from, to)`, in time order; everyone's unless `who`.
pub fn between(
    c: &Connection,
    from: i64,
    to: i64,
    who: Option<&str>,
) -> rusqlite::Result<Vec<Entry>> {
    let mut st = c.prepare_cached(&format!(
        "{ENTRY_SELECT} WHERE b.cancelled_at IS NULL AND b.end_at > ?1 AND b.start_at < ?2
           AND (?3 IS NULL OR b.person_email = ?3)
         ORDER BY b.start_at, b.person_email, b.id"
    ))?;
    st.query_map(params![from, to, who], entry_row)?.collect()
}

/// Live bookings, not blocks, in the order they end: those after `after` (end, id), `limit` and
/// one more if there is one. Only the filters asked for are written, so each can use its index.
pub fn bookings_page(
    c: &Connection,
    after: (i64, i64),
    person: Option<&str>,
    contact: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Entry>> {
    let mut filters = String::new();
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&after.0, &after.1];
    if let Some(person) = &person {
        values.push(person);
        filters = format!(" AND b.person_email = ?{}", values.len());
    }
    if let Some(contact) = &contact {
        values.push(contact);
        filters = format!("{filters} AND b.contact_id = ?{}", values.len());
    }
    let mut st = c.prepare_cached(&format!(
        "{ENTRY_SELECT} WHERE b.cancelled_at IS NULL AND b.kind = 'booking'
           AND (b.end_at, b.id) > (?1, ?2){filters}
         ORDER BY b.end_at, b.id LIMIT {}",
        limit + 1
    ))?;
    st.query_map(values.as_slice(), entry_row)?.collect()
}

/// This contact's live booking of this type at this start, with `person` if one is named.
pub fn booked_at(
    c: &Connection,
    type_id: i64,
    contact: i64,
    start: i64,
    person: Option<&str>,
) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT id FROM bookings WHERE contact_id = ?1 AND start_at = ?2 AND type_id = ?3
           AND cancelled_at IS NULL AND (?4 IS NULL OR person_email = ?4)",
        params![contact, start, type_id, person],
        |r| r.get(0),
    )
    .optional()
}

/// Live bookings, not blocks, that start in `[from, to)`, earliest first.
pub fn starting(c: &Connection, from: i64, to: i64) -> rusqlite::Result<Vec<Entry>> {
    // The bound on the end keeps this to the one day's stretch of the index.
    let mut st = c.prepare_cached(&format!(
        "{ENTRY_SELECT} WHERE b.cancelled_at IS NULL AND b.kind = 'booking'
           AND b.end_at > ?1 AND b.end_at < ?2 + 86400000 AND b.start_at >= ?1 AND b.start_at < ?2
         ORDER BY b.start_at, b.person_email, b.id"
    ))?;
    st.query_map([from, to], entry_row)?.collect()
}

pub const NEEDS_PAGE: i64 = 25;

/// Bookings still to come whose person no longer takes bookings: the first few and how many. One
/// that came with an old account is with whoever had it there, so it asks for nobody.
pub fn needs_person(c: &Connection, now: i64) -> rusqlite::Result<(Vec<Entry>, i64)> {
    const WHERE: &str = "b.cancelled_at IS NULL AND b.end_at > ?1 AND b.kind = 'booking'
       AND NOT EXISTS (SELECT 1 FROM calendar_people p WHERE p.email = b.person_email AND p.takes_bookings = 1)
       AND NOT EXISTS (SELECT 1 FROM moved m WHERE m.kind = 'booking' AND m.new_id = b.id AND m.made = 1)";
    let count = c.query_row(
        &format!("SELECT count(*) FROM bookings b WHERE {WHERE}"),
        [now],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached(&format!(
        "{ENTRY_SELECT} WHERE {WHERE} ORDER BY b.start_at, b.id LIMIT {NEEDS_PAGE}"
    ))?;
    let rows = st
        .query_map([now], entry_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok((rows, count))
}

pub fn upcoming_for(c: &Connection, contact: i64, now: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM bookings WHERE contact_id = ?1 AND cancelled_at IS NULL AND start_at > ?2",
        params![contact, now],
        |r| r.get(0),
    )
}

/// The Monday of the week holding `date`, if the whole week is a date this calendar can show.
pub fn monday(date: Date) -> Option<Date> {
    let m = date
        .checked_sub(i64::from(date.weekday().to_monday_zero_offset()).days())
        .ok()?;
    (1971..=9000).contains(&m.year()).then_some(m)
}
