//! Civil task dates in the business time zone. `jiff` resolves gaps and folds instead of
//! pretending every day is 24 hours.

use jiff::Timestamp;
use jiff::civil::Date;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeError;

/// The primary IANA name for an exactly written database entry. jiff's lookup is
/// ASCII-case-insensitive, so the input must already match the entry's canonical case;
/// aliases such as US/Eastern are accepted only in their own exact case and canonicalized.
pub fn canonical_time_zone(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > 100
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
    {
        return None;
    }
    let zone = jiff::tz::TimeZone::get(name).ok()?;
    if zone.iana_name() != Some(name) {
        return None;
    }
    zone.primary_iana_name().map(str::to_owned)
}

pub fn date_from_input(raw: &str) -> Result<Date, TimeError> {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 3
        || parts[0].len() != 4
        || parts[1].len() != 2
        || parts[2].len() != 2
        || !parts
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(TimeError);
    }
    let year = parts[0].parse::<i16>().map_err(|_| TimeError)?;
    let month = parts[1].parse::<i8>().map_err(|_| TimeError)?;
    let day = parts[2].parse::<i8>().map_err(|_| TimeError)?;
    Date::new(year, month, day).map_err(|_| TimeError)
}

/// The zones a person picks from: one primary name per place, and UTC.
pub fn zone_names() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .filter(|n| n.contains('/') && !n.starts_with("Etc/"))
        .filter(|n| canonical_time_zone(n).as_deref() == Some(n))
        .collect();
    names.push("UTC".into());
    names.sort();
    names.dedup();
    names
}

/// What a new workspace stores until someone chooses a time zone.
pub const UNCHOSEN_ZONE: &str = "Etc/UTC";

/// The line under times, in words a person reads.
pub fn zone_words(name: &str) -> String {
    match name {
        UNCHOSEN_ZONE => "No time zone chosen, so times are in universal time".into(),
        "UTC" => "Times in universal time".into(),
        _ => format!("Times in {name}"),
    }
}

/// The first instant of a civil date in the named zone. Midnight is unambiguous on every
/// current transition date; jiff's compatible resolution is the safe answer if that changes.
pub fn day_start_ms(date: Date, zone: &str) -> Result<i64, TimeError> {
    let zoned = date.at(0, 0, 0, 0).in_tz(zone).map_err(|_| TimeError)?;
    Ok(zoned.timestamp().as_millisecond())
}

/// Start and end of the day containing `now` in the zone, end exclusive. Across midnight
/// this follows the person's civil date, not the UTC date; across DST it is 23 or 25 hours.
pub fn today_bounds_ms(now: i64, zone: &str) -> Result<(i64, i64), TimeError> {
    let stamp = Timestamp::from_millisecond(now).map_err(|_| TimeError)?;
    let today = stamp.in_tz(zone).map_err(|_| TimeError)?.date();
    let tomorrow = today.tomorrow().map_err(|_| TimeError)?;
    Ok((day_start_ms(today, zone)?, day_start_ms(tomorrow, zone)?))
}

/// The first instant after `now` showing `h:m` on the business clock. A time skipped by a
/// spring-forward resolves to the instant just after the gap.
pub fn next_time_of_day_ms(now: i64, zone: &str, h: i8, m: i8) -> Option<i64> {
    let mut date = date_at_ms(now, zone).ok()?;
    for _ in 0..3 {
        let at = time_on_ms(date, zone, h, m)?;
        if at > now {
            return Some(at);
        }
        date = date.tomorrow().ok()?;
    }
    None
}

/// `h:m` on a civil date of the business clock. A time skipped by a spring-forward resolves to
/// the instant just after the gap; one that happens twice in a fall-back, to its first.
pub fn time_on_ms(date: Date, zone: &str, h: i8, m: i8) -> Option<i64> {
    Some(
        date.at(h, m, 0, 0)
            .in_tz(zone)
            .ok()?
            .timestamp()
            .as_millisecond(),
    )
}

/// `h:m` on today's date of the business clock: the second one where a fall-back repeats it.
pub fn last_time_today_ms(now: i64, zone: &str, h: i8, m: i8) -> Option<i64> {
    let tz = jiff::tz::TimeZone::get(zone).ok()?;
    let at = date_at_ms(now, zone).ok()?.at(h, m, 0, 0);
    Some(tz.to_ambiguous_timestamp(at).later().ok()?.as_millisecond())
}

/// When a wait for a time on some weekdays ends. `days` starts on Monday. With `to` it is a window:
/// `now` when that is inside one, else the next one's start. Without, the next such moment after `now`.
pub fn next_window_ms(
    now: i64,
    zone: &str,
    days: [bool; 7],
    from: (i8, i8),
    to: Option<(i8, i8)>,
) -> Option<i64> {
    let mut date = date_at_ms(now, zone).ok()?;
    // A week on, today's own weekday comes round again.
    for _ in 0..=7 {
        if days[date.weekday().to_monday_zero_offset() as usize] {
            let start = time_on_ms(date, zone, from.0, from.1)?;
            // A window that begins in a spring-forward's missing hour still lasts a minute.
            let end = match to {
                Some((h, m)) => time_on_ms(date, zone, h, m)?.max(start + 60_000),
                None => start,
            };
            if now < end {
                return Some(now.max(start));
            }
        }
        date = date.tomorrow().ok()?;
    }
    None
}

pub fn date_at_ms(at: i64, zone: &str) -> Result<Date, TimeError> {
    let stamp = Timestamp::from_millisecond(at).map_err(|_| TimeError)?;
    Ok(stamp.in_tz(zone).map_err(|_| TimeError)?.date())
}

/// How a time of day is read, matching the boxes a US business types it in: "2:05 PM". Boxes
/// themselves still take "14:05".
pub const CLOCK: &str = "%-I:%M %p";

/// A moment on the business clock in words, for notes a person reads: "Tue 1 Dec 2026 at 2:05 PM".
pub fn moment_label(at: i64, zone: &str) -> String {
    Timestamp::from_millisecond(at)
        .ok()
        .and_then(|t| t.in_tz(zone).ok())
        .map(|z| format!("{} at {}", z.strftime("%a %-d %b %Y"), z.strftime(CLOCK)))
        .unwrap_or_default()
}

/// The same moment without its year, short enough for a box on the workflow canvas.
pub fn short_moment_label(at: i64, zone: &str) -> String {
    Timestamp::from_millisecond(at)
        .ok()
        .and_then(|t| t.in_tz(zone).ok())
        .map(|z| format!("{} at {}", z.strftime("%-d %b"), z.strftime(CLOCK)))
        .unwrap_or_default()
}

/// The canonical ISO form SQLite stores and compares. Years stay four digits in the
/// range HTML date inputs and jiff's civil dates share here.
pub fn date_string(date: Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_york_task_date_survives_spring_and_autumn_transitions() {
        let spring = date_from_input("2026-03-08").unwrap();
        assert_eq!(
            day_start_ms(spring, "America/New_York").unwrap(),
            1_772_946_000_000
        );
        let autumn = date_from_input("2026-11-01").unwrap();
        assert_eq!(
            day_start_ms(autumn, "America/New_York").unwrap(),
            1_793_505_600_000
        );
    }

    #[test]
    fn zone_names_are_exact_and_saved_in_primary_form() {
        assert_eq!(
            canonical_time_zone("America/New_York").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            canonical_time_zone("US/Eastern").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(canonical_time_zone("Etc/UTC").as_deref(), Some("UTC"));
        for bad in [
            "america/new_york",
            " America/New_York",
            "America/New_York ",
            "America/New_York\0",
            "America/New_York\u{200b}",
        ] {
            assert_eq!(canonical_time_zone(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_unchosen_zone_is_never_shown_by_its_stored_name() {
        assert!(!zone_words(UNCHOSEN_ZONE).contains("Etc"));
    }

    #[test]
    fn the_picker_lists_each_place_once_under_its_primary_name() {
        let names = zone_names();
        for wanted in [
            "America/Denver",
            "America/New_York",
            "Asia/Kolkata",
            "Europe/London",
            "Europe/Amsterdam",
            "UTC",
        ] {
            assert!(names.iter().any(|n| n == wanted), "{wanted}");
        }
        for gone in [
            "US/Eastern",
            "Etc/UTC",
            "Etc/GMT+5",
            "EST5EDT",
            "Asia/Calcutta",
        ] {
            assert!(!names.iter().any(|n| n == gone), "{gone}");
        }
        assert!((300..500).contains(&names.len()), "{}", names.len());
    }

    #[test]
    fn canonical_database_zone_names_pass_exact_validation() {
        let mut checked = 0;
        for name in jiff::tz::db().available() {
            let name = name.as_str();
            if name.bytes().next().is_some_and(|b| b.is_ascii_uppercase()) {
                assert!(canonical_time_zone(name).is_some(), "{name}");
                checked += 1;
            }
        }
        assert!(checked > 500, "only {checked} canonical-looking zone names");
    }

    #[test]
    fn the_next_nine_oclock_is_on_the_business_clock() {
        // 2026-03-07 14:00 UTC is 09:00 in New York; a moment later the next one is tomorrow.
        let nine = 1_772_892_000_000;
        assert_eq!(
            next_time_of_day_ms(nine - 1, "America/New_York", 9, 0),
            Some(nine)
        );
        // The spring-forward day has 23 hours, so the next 09:00 is 23 hours later.
        assert_eq!(
            next_time_of_day_ms(nine, "America/New_York", 9, 0),
            Some(nine + 23 * 3_600_000)
        );
    }

    #[test]
    fn a_weekday_window_is_kept_on_the_business_clock_through_both_clock_changes() {
        const NY: &str = "America/New_York";
        let at = |s: &str| s.parse::<Timestamp>().unwrap().as_millisecond();
        let only = |day: usize| std::array::from_fn(|i| i == day);
        let next = |now: &str, day, from, to| next_window_ms(at(now), NY, only(day), from, to);
        let (eight, nine) = ((8, 0), (9, 0));
        // 2030-03-05 is a Tuesday. A bare time is always the next one, so two in a row are a week apart.
        assert_eq!(
            next("2030-03-05T13:59:00Z", 1, nine, None),
            Some(at("2030-03-05T14:00:00Z"))
        );
        // The next Tuesday is after the clocks went forward: 9:00 is an hour earlier in universal time.
        assert_eq!(
            next("2030-03-05T14:00:00Z", 1, nine, None),
            Some(at("2030-03-12T13:00:00Z"))
        );
        // Thursday 8 to 9: before, at the start, inside, at the last instant, and at the end.
        for (now, then) in [
            ("2030-03-06T20:00:00Z", "2030-03-07T13:00:00Z"),
            ("2030-03-07T13:00:00Z", "2030-03-07T13:00:00Z"),
            ("2030-03-07T13:30:00Z", "2030-03-07T13:30:00Z"),
            ("2030-03-07T13:59:59.999Z", "2030-03-07T13:59:59.999Z"),
            ("2030-03-07T14:00:00Z", "2030-03-14T12:00:00Z"),
        ] {
            assert_eq!(next(now, 3, eight, Some(nine)), Some(at(then)), "{now}");
        }
        // Sunday 10 March has no 2:30: the window opens at 3:30 and closes a minute later.
        let gap = |now| next(now, 6, (2, 30), Some((3, 0)));
        assert_eq!(
            gap("2030-03-10T06:59:00Z"),
            Some(at("2030-03-10T07:30:00Z"))
        );
        assert_eq!(
            gap("2030-03-10T07:31:00Z"),
            Some(at("2030-03-17T06:30:00Z"))
        );
        // Sunday 3 November has 1:00 twice: the window opens at the first and closes at 2:00.
        let fold = |now| next(now, 6, (1, 0), Some((2, 0)));
        assert_eq!(
            fold("2030-11-03T04:00:00Z"),
            Some(at("2030-11-03T05:00:00Z"))
        );
        assert_eq!(
            fold("2030-11-03T06:59:00Z"),
            Some(at("2030-11-03T06:59:00Z"))
        );
        assert_eq!(
            fold("2030-11-03T07:00:00Z"),
            Some(at("2030-11-10T06:00:00Z"))
        );
        assert_eq!(next_window_ms(0, NY, [false; 7], nine, None), None);
    }

    #[test]
    fn today_is_the_persons_civil_day_across_midnight_and_dst() {
        // 2026-03-08 04:30 UTC is still 2026-03-07 in New York.
        let (start, end) = today_bounds_ms(1_772_944_200_000, "America/New_York").unwrap();
        assert_eq!((start, end), (1_772_859_600_000, 1_772_946_000_000));
        // Spring forward makes the civil day 23 hours; the autumn one is 25.
        let (start, end) = today_bounds_ms(1_772_946_000_000, "America/New_York").unwrap();
        assert_eq!(end - start, 23 * 3_600_000);
        let (start, end) = today_bounds_ms(1_793_505_600_000, "America/New_York").unwrap();
        assert_eq!(end - start, 25 * 3_600_000);
    }
}
