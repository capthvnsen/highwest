//! Weekly numbers: the five things an owner asks about, this week and last. Weeks start on
//! Monday in the business time zone. Every signed-in person may read it.

use crate::auth::Person;
use crate::calendar;
use crate::web::{oops, shell, theme_of};
use crate::{AppState, db, now_ms, time};
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use jiff::ToSpan;
use jiff::civil::Date;
use maud::{Markup, html};
use rusqlite::{Connection, params};
use std::sync::Arc;

/// What a person typed or approved: a workflow's or an agent's message nobody approved is automatic.
const BY_A_PERSON: &str = "(substr(m.approved_by, 1, 7) = 'person:'
    OR (m.approved_by IS NULL AND substr(m.author, 1, 7) = 'person:'))";

#[derive(Debug, PartialEq)]
pub struct Week {
    pub from: i64,
    pub to: i64,
    pub won: i64,
    pub lost: i64,
    pub median_reply_ms: Option<i64>,
    pub bookings: i64,
    pub leads: i64,
}

#[derive(Debug)]
pub struct Report {
    pub zone: String,
    pub this_monday: Date,
    pub this: Week,
    pub last: Week,
}

fn count(c: &Connection, sql: &str, from: i64, to: i64) -> rusqlite::Result<i64> {
    c.query_row(sql, params![from, to], |r| r.get(0))
}

/// Deals that entered a won or lost stage in the window, by a move or by being added there. A move
/// from one pipeline's Won to another's is not a second win. None that came with an old account:
/// those closed there.
fn closed(c: &Connection, kind: &str, from: i64, to: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM events e
         LEFT JOIN stages s ON s.id = CASE e.type WHEN 'deal_moved' THEN json_extract(e.data, '$.toStage')
                                                  ELSE json_extract(e.data, '$.stage') END
         LEFT JOIN stages f ON f.id = json_extract(e.data, '$.fromStage')
         WHERE e.type IN ('deal_moved', 'deal_created')
           AND coalesce(json_extract(e.data, '$.toKind'), s.kind) = ?3
           AND coalesce(json_extract(e.data, '$.fromKind'), f.kind, '') != ?3
           AND e.created_at >= ?1 AND e.created_at < ?2 AND substr(e.actor, 1, 7) != 'import:'",
        params![from, to, kind],
        |r| r.get(0),
    )
}

/// Contacts whose first email or text in arrived in the window, and how long a person took to
/// answer the first one. A contact nobody has answered yet has no time, so is left out. An
/// out-of-office from them is not them writing.
fn median_reply(c: &Connection, from: i64, to: i64) -> rusqlite::Result<Option<i64>> {
    let mut st = c.prepare(&format!(
        "SELECT (SELECT min(m.sent_at) FROM messages m
                 WHERE m.contact_id = f.contact_id AND m.direction = 'out'
                   AND m.state IN ('sent', 'delivered') AND m.sent_at > f.at AND {BY_A_PERSON}) - f.at
         FROM (SELECT contact_id, min(created_at) AS at FROM messages
               WHERE contact_id IS NOT NULL AND direction = 'in' AND state = 'received' AND auto_reply IS NULL
               GROUP BY contact_id HAVING at >= ?1 AND at < ?2) f"
    ))?;
    let mut waits = st
        .query_map(params![from, to], |r| r.get::<_, Option<i64>>(0))?
        .filter_map(Result::transpose)
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    waits.sort_unstable();
    let mid = waits.len() / 2;
    Ok(match waits.len() {
        0 => None,
        n if n % 2 == 1 => Some(waits[mid]),
        _ => Some((waits[mid - 1] + waits[mid]) / 2),
    })
}

fn week(c: &Connection, from: i64, to: i64) -> rusqlite::Result<Week> {
    Ok(Week {
        from,
        to,
        won: closed(c, "won", from, to)?,
        lost: closed(c, "lost", from, to)?,
        median_reply_ms: median_reply(c, from, to)?,
        bookings: count(
            c,
            "SELECT count(*) FROM bookings WHERE kind = 'booking' AND cancelled_at IS NULL
               AND created_at >= ?1 AND created_at < ?2
               AND NOT EXISTS (SELECT 1 FROM moved m WHERE m.kind = 'booking' AND m.new_id = bookings.id)",
            from,
            to,
        )?,
        leads: count(
            c,
            "SELECT count(*) FROM contacts WHERE created_at >= ?1 AND created_at < ?2
               AND NOT EXISTS (SELECT 1 FROM moved m WHERE m.kind = 'contact' AND m.new_id = contacts.id AND m.made = 1)",
            from,
            to,
        )?,
    })
}

/// The five numbers for the week holding `now` and the one before it.
pub fn numbers(c: &Connection, now: i64) -> rusqlite::Result<Report> {
    let invalid = || rusqlite::Error::InvalidQuery;
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let today = time::date_at_ms(now, &zone).map_err(|_| invalid())?;
    let monday = calendar::monday(today).ok_or_else(invalid)?;
    let start = |d: Date| time::day_start_ms(d, &zone).map_err(|_| invalid());
    let previous = monday.checked_sub(7.days()).map_err(|_| invalid())?;
    let next = monday.checked_add(7.days()).map_err(|_| invalid())?;
    let (last_from, this_from, this_to) = (start(previous)?, start(monday)?, start(next)?);
    Ok(Report {
        zone,
        this_monday: monday,
        this: week(c, this_from, this_to)?,
        last: week(c, last_from, this_from)?,
    })
}

/// "1 h 20 min", rounded to the minute.
fn duration_words(ms: i64) -> String {
    let minutes = (ms + 30_000) / 60_000;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        _ if minutes < 1 => "Under 1 min".into(),
        (0, 0, m) => format!("{m} min"),
        (0, h, 0) => format!("{h} h"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, 0, _) => format!("{d} d"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

fn reply(ms: Option<i64>) -> String {
    ms.map_or_else(|| "\u{2014}".into(), duration_words)
}

fn view(r: &Report, me: &Person) -> Markup {
    let rows: [(&str, String, String); 5] = [
        (
            "Opportunities won",
            r.this.won.to_string(),
            r.last.won.to_string(),
        ),
        (
            "Opportunities lost",
            r.this.lost.to_string(),
            r.last.lost.to_string(),
        ),
        (
            "Median first reply time",
            reply(r.this.median_reply_ms),
            reply(r.last.median_reply_ms),
        ),
        (
            "Bookings",
            r.this.bookings.to_string(),
            r.last.bookings.to_string(),
        ),
        (
            "New contacts",
            r.this.leads.to_string(),
            r.last.leads.to_string(),
        ),
    ];
    let last_monday = r.this_monday.checked_sub(7.days()).unwrap_or(r.this_monday);
    let last_sunday = r.this_monday.checked_sub(1.day()).unwrap_or(r.this_monday);
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Weekly numbers" } }
            p.t-meta { "Weeks start on Monday." }
            section.card aria-label="Weekly numbers" {
                table.table {
                    thead { tr {
                        th scope="col" { span.sr { "Number" } }
                        th.num scope="col" { "This week" br; span.t-meta { (r.this_monday.strftime("%-d %b")) " to today" } }
                        th.num scope="col" { "Last week" br; span.t-meta { (last_monday.strftime("%-d %b")) " to " (last_sunday.strftime("%-d %b")) } }
                    } }
                    tbody {
                        @for (name, this, last) in &rows {
                            tr { th scope="row" { (name) } td.num { (this) } td.num { (last) } }
                        }
                    }
                }
            }
            p.t-meta { "New contacts: everyone added that week, by hand, import, form or booking, archived since or not." }
            p.t-meta { "Median first reply time: for people who first wrote that week, how long until a person answered. Automatic replies and people not yet answered are left out." }
            p.t-meta { (crate::calendar_ui::zone_line(me, &r.zone)) }
        }
    }
}

pub async fn page(
    State(s): State<Arc<AppState>>,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    let now = now_ms();
    let Ok(report) = s.db.call(move |c| numbers(c, now)).await else {
        return oops();
    };
    shell(
        &me,
        theme_of(&h),
        "/report",
        "Weekly numbers",
        &[("Dashboard", "/today"), ("Weekly numbers", "/report")],
        view(&report, &me),
    )
    .into_response()
}
