//! Contact import and export (H11). Import is staged in memory after a full
//! parse, then applied in chunks of 500 rows; export is written with the csv crate and every
//! formula-like cell is made inert.

use crate::db::{self, NewContact};
use crate::web::{self, ContactForm};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

pub const MAX_FILE: usize = 1_000_000;
pub const MAX_COLUMNS: usize = 20;
pub const MAX_LINE: usize = 64 * 1024;
pub const CHUNK: usize = 500;
pub const PENDING_KEEP_MS: i64 = 60 * 60_000;

/// A parsed upload held only in this process between the preview and the second click.
pub struct PendingImport {
    pub content: String,
    pub actor: String,
    pub at: i64,
}

pub type PendingImports = Mutex<HashMap<String, PendingImport>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    WrongType,
    TooLarge,
    Encoding,
    Columns,
    LongLine,
    MissingHeader,
    Unreadable,
    Empty,
}

impl Refusal {
    pub fn sentence(self) -> &'static str {
        match self {
            Refusal::WrongType => "Choose a CSV file.",
            Refusal::TooLarge => "This file is over 1 MB. Split it into smaller CSV files.",
            Refusal::Encoding => "Use a UTF-8 CSV file.",
            Refusal::Columns => "This CSV file has too many columns.",
            Refusal::LongLine => "This CSV file has a line that's too long.",
            Refusal::MissingHeader => {
                "Name the columns in the first row of your CSV: Name (or First name and Last name), Email, Phone, Company (or Business)."
            }
            Refusal::Unreadable => "This CSV file can't be read.",
            Refusal::Empty => "This CSV file has no contacts.",
        }
    }
}

#[derive(Clone)]
pub struct ValidRow {
    pub row: usize,
    pub contact: NewContact,
}

#[derive(Clone)]
pub struct SkippedRow {
    pub row: usize,
    /// The row's name, or else its email or phone, so it can be found in the file.
    pub who: String,
    pub reason: &'static str,
}

fn who(first: &str, last: &str, email: &str, phone: &str) -> String {
    let name = format!("{first} {last}");
    [name.trim(), email.trim(), phone.trim()]
        .into_iter()
        .find(|v| !v.is_empty())
        .unwrap_or("")
        .to_owned()
}

impl SkippedRow {
    fn of(r: &ValidRow, reason: &'static str) -> SkippedRow {
        let c = &r.contact;
        let who = who(
            &c.first_name,
            &c.last_name,
            c.email.as_deref().unwrap_or(""),
            c.phone.as_deref().unwrap_or(""),
        );
        SkippedRow {
            row: r.row,
            who,
            reason,
        }
    }
}

pub struct ParsedImport {
    pub rows: Vec<ValidRow>,
    pub skipped: Vec<SkippedRow>,
    /// Headers of columns nothing is read from, as written.
    pub not_imported: Vec<String>,
}

fn normalized_header(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

fn column(headers: &csv::StringRecord, names: &[&str]) -> Option<usize> {
    headers.iter().position(|h| {
        let h = normalized_header(h);
        names.iter().any(|n| *n == h)
    })
}

fn at(record: &csv::StringRecord, index: Option<usize>) -> String {
    let v = index.and_then(|i| record.get(i)).unwrap_or("").trim();
    // Undo export's inert prefix, so an exported file imports back unchanged.
    match v.strip_prefix('\'') {
        Some(rest) if formula_like(rest) => rest.to_owned(),
        _ => v.to_owned(),
    }
}

fn csv_refusal(err: csv::Error) -> Refusal {
    match err.kind() {
        csv::ErrorKind::Utf8 { .. } => Refusal::Encoding,
        _ => Refusal::Unreadable,
    }
}

/// Reads and validates the whole upload before anything is staged or written. Row values use
/// exactly the Add contact form's validation; bad rows are only reported.
pub fn parse_file(filename: &str, bytes: &[u8]) -> Result<ParsedImport, Refusal> {
    if bytes.len() > MAX_FILE {
        return Err(Refusal::TooLarge);
    }
    if !filename.to_ascii_lowercase().ends_with(".csv") {
        return Err(Refusal::WrongType);
    }
    if !bytes.iter().any(|b| *b == b'\n' || *b == b'\r') && bytes.len() > MAX_LINE {
        return Err(Refusal::LongLine);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Refusal::Encoding)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let headers = reader.headers().map_err(csv_refusal)?.clone();
    if headers.len() > MAX_COLUMNS {
        return Err(Refusal::Columns);
    }
    let full = column(&headers, &["name", "fullname"]);
    let first = column(&headers, &["firstname", "first", "givenname"]);
    let last = column(&headers, &["lastname", "last", "familyname", "surname"]);
    let email = column(&headers, &["email", "emailaddress"]);
    let phone = column(&headers, &["phone", "phonenumber", "mobile"]);
    let company = column(
        &headers,
        &[
            "company",
            "companyname",
            "business",
            "businessname",
            "organization",
            "organisation",
        ],
    );
    // A full name is read only when the file has no first or last name column.
    let full = full.filter(|_| first.is_none() && last.is_none());
    if [full, first, last, email, phone, company]
        .iter()
        .all(Option::is_none)
    {
        return Err(Refusal::MissingHeader);
    }
    let read = [full, first, last, email, phone, company];
    let mut parsed = ParsedImport {
        rows: Vec::new(),
        skipped: Vec::new(),
        not_imported: headers
            .iter()
            .enumerate()
            .filter(|(i, _)| !read.contains(&Some(*i)))
            .map(|(_, h)| web::clean(h).chars().take(40).collect::<String>())
            .filter(|h| !h.is_empty())
            .collect(),
    };
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(csv_refusal)?;
        if record.len() > MAX_COLUMNS {
            return Err(Refusal::Columns);
        }
        if record.iter().all(|v| v.trim().is_empty()) {
            continue;
        }
        let name = at(&record, full);
        let (given, family) = match name.rsplit_once(char::is_whitespace) {
            Some((given, family)) => (given.trim_end().to_owned(), family.to_owned()),
            None => (name.clone(), String::new()),
        };
        let form = ContactForm {
            first_name: if full.is_some() {
                given
            } else {
                at(&record, first)
            },
            last_name: if full.is_some() {
                family
            } else {
                at(&record, last)
            },
            email: at(&record, email),
            phone: at(&record, phone),
            company: at(&record, company),
            owner_email: String::new(),
        };
        let row = index + 2;
        match web::validate(&form) {
            Ok((contact, _)) => parsed.rows.push(ValidRow { row, contact }),
            Err((_, reason, _)) => parsed.skipped.push(SkippedRow {
                row,
                who: who(&form.first_name, &form.last_name, &form.email, &form.phone),
                reason,
            }),
        }
    }
    if parsed.rows.is_empty() && parsed.skipped.is_empty() {
        return Err(Refusal::Empty);
    }
    Ok(parsed)
}

pub struct ImportPlan {
    pub added: usize,
    pub matched: usize,
    pub skipped: Vec<SkippedRow>,
}

struct Seen {
    emails: HashSet<String>,
    phones: HashSet<String>,
}

impl Seen {
    fn repeated(&self, n: &NewContact) -> bool {
        n.email.as_ref().is_some_and(|v| self.emails.contains(v))
            || n.phone.as_ref().is_some_and(|v| self.phones.contains(v))
    }

    fn add(&mut self, n: &NewContact) {
        if let Some(v) = &n.email {
            self.emails.insert(v.clone());
        }
        if let Some(v) = &n.phone {
            self.phones.insert(v.clone());
        }
    }
}

type ContactMatch = (i64, bool);

fn matches(c: &Connection, n: &NewContact) -> rusqlite::Result<Vec<ContactMatch>> {
    let mut st = c.prepare_cached(
        "SELECT id, archived_at IS NOT NULL FROM contacts
         WHERE (?1 IS NOT NULL AND email = ?1) OR (?2 IS NOT NULL AND phone = ?2)",
    )?;
    let rows = st.query_map(params![n.email.as_deref(), n.phone.as_deref()], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    let mut out: Vec<ContactMatch> = Vec::new();
    for row in rows {
        let row = row?;
        if !out.iter().any(|(id, ..)| *id == row.0) {
            out.push(row);
        }
    }
    Ok(out)
}

fn classify(
    c: &Connection,
    rows: &[ValidRow],
    skipped: &[SkippedRow],
) -> rusqlite::Result<(ImportPlan, Seen)> {
    let mut seen = Seen {
        emails: HashSet::new(),
        phones: HashSet::new(),
    };
    let mut plan = ImportPlan {
        added: 0,
        matched: 0,
        skipped: skipped.to_vec(),
    };
    for row in rows {
        if seen.repeated(&row.contact) {
            plan.skipped.push(SkippedRow::of(
                row,
                "This row repeats an email address or phone number earlier in the file.",
            ));
            continue;
        }
        let found = matches(c, &row.contact)?;
        seen.add(&row.contact);
        if found.len() > 1 {
            plan.skipped.push(SkippedRow::of(
                row,
                "This row matches more than one contact.",
            ));
        } else if found.first().is_some_and(|(_, archived, ..)| *archived) {
            plan.skipped
                .push(SkippedRow::of(row, "This contact is archived."));
        } else if found.is_empty() {
            plan.added += 1;
        } else {
            plan.matched += 1;
        }
    }
    plan.skipped.sort_by_key(|s| s.row);
    Ok((plan, seen))
}

/// Counts what the file would do without writing anything.
pub fn plan(c: &Connection, parsed: &ParsedImport) -> rusqlite::Result<ImportPlan> {
    classify(c, &parsed.rows, &parsed.skipped).map(|(plan, _)| plan)
}

pub struct ImportSummary {
    pub added: usize,
    pub matched: usize,
    pub updated: usize,
    pub skipped: Vec<SkippedRow>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MatchChoice {
    Skip,
    UpdateEmpty,
}

fn update_match(
    c: &Connection,
    found: &(i64, bool),
    n: &NewContact,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let (id, _) = found;
    let Some(old) = db::contact(c, *id)? else {
        return Ok(false);
    };
    let merged = db::NewContact {
        first_name: if old.first_name.is_empty() {
            n.first_name.clone()
        } else {
            old.first_name.clone()
        },
        last_name: if old.last_name.is_empty() {
            n.last_name.clone()
        } else {
            old.last_name.clone()
        },
        email: old.email.clone().or_else(|| n.email.clone()),
        phone: old.phone.clone().or_else(|| n.phone.clone()),
        company: if old.company.is_empty() {
            n.company.clone()
        } else {
            old.company.clone()
        },
    };
    let unchanged = merged.first_name == old.first_name
        && merged.last_name == old.last_name
        && merged.email == old.email
        && merged.phone == old.phone
        && merged.company == old.company;
    if unchanged {
        return Ok(false);
    }
    match db::update_contact(c, *id, &merged, old.owner_email.as_deref(), actor, now)? {
        db::UpdateResult::Yes => Ok(true),
        // The match check makes another contact taking either address unreachable here; even so,
        // a conflict is never overwritten.
        db::UpdateResult::Missing
        | db::UpdateResult::EmailTaken
        | db::UpdateResult::PhoneTaken
        | db::UpdateResult::OwnerUnknown => Ok(false),
    }
}

/// Applies an already parsed file, at most 500 rows in one transaction. Matching rows are skipped
/// or fill only empty fields, as the person chose; no import overwrites a value, owner, consent or
/// archived state. New contacts are source `import` and their events carry an import actor, so
/// any message they cause, however many workflows later, waits for a person.
pub fn commit_rows(
    c: &mut Connection,
    parsed: &ParsedImport,
    choice: MatchChoice,
    actor: &str,
    owner: &str,
    now: i64,
) -> rusqlite::Result<ImportSummary> {
    let mut seen = Seen {
        emails: HashSet::new(),
        phones: HashSet::new(),
    };
    let mut summary = ImportSummary {
        added: 0,
        matched: 0,
        updated: 0,
        skipped: parsed.skipped.clone(),
    };
    for chunk in parsed.rows.chunks(CHUNK) {
        let tx = c.transaction()?;
        for row in chunk {
            if seen.repeated(&row.contact) {
                summary.skipped.push(SkippedRow::of(
                    row,
                    "This row repeats an email address or phone number earlier in the file.",
                ));
                continue;
            }
            let found = matches(&tx, &row.contact)?;
            seen.add(&row.contact);
            if found.len() > 1 {
                summary.skipped.push(SkippedRow::of(
                    row,
                    "This row matches more than one contact.",
                ));
            } else if found.first().is_some_and(|(_, archived, ..)| *archived) {
                summary
                    .skipped
                    .push(SkippedRow::of(row, "This contact is archived."));
            } else if let Some(found) = found.first() {
                summary.matched += 1;
                match choice {
                    MatchChoice::Skip => summary.skipped.push(SkippedRow::of(
                        row,
                        "This row matches a contact already in Contacts.",
                    )),
                    MatchChoice::UpdateEmpty => {
                        if update_match(&tx, found, &row.contact, actor, now)? {
                            summary.updated += 1;
                        }
                    }
                }
            } else {
                let by = db::Origin::of(actor);
                match db::insert_contact(&tx, &row.contact, Some(owner), "import", &by, now)? {
                    db::Added::Yes(_) => summary.added += 1,
                    // The one writer makes this unreachable after the match check, but a duplicate
                    // can still never become a partial overwrite.
                    db::Added::EmailTaken | db::Added::PhoneTaken => summary.skipped.push(
                        SkippedRow::of(row, "This row matches more than one contact."),
                    ),
                }
            }
        }
        tx.commit()?;
    }
    summary.skipped.sort_by_key(|s| s.row);
    let tx = c.transaction()?;
    db::activity(
        &tx,
        actor,
        "imported contacts",
        "settings",
        &format!(
            "{} added, {} matched, {} updated, {} skipped",
            summary.added,
            summary.matched,
            summary.updated,
            summary.skipped.len()
        ),
        now,
    )?;
    tx.commit()?;
    Ok(summary)
}

/// Spreadsheets may skip leading spaces and quotes before reading a formula.
fn formula_like(cell: &str) -> bool {
    cell.trim_start_matches(|c: char| {
        (c.is_whitespace() && c != '\t' && c != '\r') || c == '"' || c == '\''
    })
    .starts_with(['=', '+', '-', '@', '\t', '\r'])
}

fn inert(cell: String) -> String {
    if formula_like(&cell) {
        format!("'{cell}")
    } else {
        cell
    }
}

/// A number a spreadsheet takes as text, and import reads back: "(303) 555-0142" or
/// "(+44) 2079460000". Bare "+442079460000" would be read as a sum and lose its plus.
fn sheet_phone(p: &str) -> String {
    let shown = web::shown_phone(p);
    let Ok(Some(number)) = web::e164(&shown) else {
        return shown.into_owned();
    };
    let digits = &number[1..];
    // ITU country codes: 1 and 7 are one digit, these are two, every other is three.
    let code = match &digits[..2] {
        d if d.starts_with(['1', '7']) => 1,
        "20" | "27" | "30" | "31" | "32" | "33" | "34" | "36" | "39" | "40" | "41" | "43"
        | "44" | "45" | "46" | "47" | "48" | "49" | "51" | "52" | "53" | "54" | "55" | "56"
        | "57" | "58" | "60" | "61" | "62" | "63" | "64" | "65" | "66" | "81" | "82" | "84"
        | "86" | "90" | "91" | "92" | "93" | "94" | "95" | "98" => 2,
        _ => 3,
    };
    format!("(+{}) {}", &digits[..code], &digits[code..])
}

fn stamp(at: Option<i64>) -> String {
    at.and_then(|at| jiff::Timestamp::from_millisecond(at).ok())
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn csv_sql(_: csv::Error) -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

/// Every contact as ordinary contact data only: no provider key, token, statement, session or
/// secret-bearing table is read. Formula-like cells are prefixed with `'`.
pub fn export_csv(c: &Connection) -> rusqlite::Result<(Vec<u8>, usize)> {
    let mut st = c.prepare(
        "SELECT c.id, c.first_name, c.last_name, coalesce(c.email, ''), coalesce(c.phone, ''),
                c.company, coalesce(c.owner_email, ''),
                coalesce((SELECT group_concat(t.tag, ', ') FROM contact_tags t WHERE t.contact_id = c.id), ''),
                c.source, c.text_consent, c.created_at, c.updated_at, c.archived_at
         FROM contacts c ORDER BY c.id",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, Option<i64>>(12)?,
        ))
    })?;
    let mut out = csv::Writer::from_writer(Vec::new());
    out.write_record([
        "id",
        "first_name",
        "last_name",
        "email",
        "phone",
        "company",
        "owner_email",
        "tags",
        "source",
        "text_consent",
        "created_at",
        "updated_at",
        "archived_at",
    ])
    .map_err(csv_sql)?;
    let mut count = 0;
    for row in rows {
        let r = row?;
        out.write_record([
            inert(r.0.to_string()),
            inert(r.1),
            inert(r.2),
            inert(r.3),
            inert(sheet_phone(&r.4)),
            inert(r.5),
            inert(r.6),
            inert(r.7),
            inert(r.8),
            inert(r.9),
            inert(stamp(Some(r.10))),
            inert(stamp(Some(r.11))),
            inert(stamp(r.12)),
        ])
        .map_err(csv_sql)?;
        count += 1;
    }
    let bytes = out.into_inner().expect("writing to memory cannot fail");
    Ok((bytes, count))
}
