//! Contact import and export (H11). Import is staged in memory after a full
//! parse, then applied 500 rows at a time, each in its own turn on the database thread; export
//! is written with the csv crate and every formula-like cell is made inert.

use crate::db::{self, NewContact};
use crate::fields::{self, Field};
use crate::inbox;
use crate::web::{self, ContactForm};
use crate::webhooks;
use axum::body::Bytes;
use rusqlite::{Connection, OptionalExtension, params};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex};

pub const MAX_FILE: usize = 5_000_000;
pub const MAX_COLUMNS: usize = 200;
/// Every row is held in memory between the full parse and the last write, inside a 64 MB limit.
pub const MAX_ROWS: usize = 50_000;
pub const MAX_LINE: usize = 64 * 1024;
pub const CHUNK: usize = 500;
pub const PENDING_KEEP_MS: i64 = 60 * 60_000;
/// Uploads held at once, over everyone; the oldest makes room.
pub const PENDING_MOST: usize = 2;

/// An upload held only in this process between the preview and the second click.
pub struct PendingImport {
    pub filename: String,
    pub content: Bytes,
    /// The custom field each column goes to, as the preview showed.
    pub custom: HashMap<usize, i64>,
    pub actor: String,
    pub at: i64,
}

/// The uploads waiting for the second click, and the one import that may be running.
#[derive(Default)]
pub struct PendingImports {
    pub held: Mutex<HashMap<String, PendingImport>>,
    /// Locked while an import runs: each keeps its whole file in memory, however long it takes.
    pub running: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    WrongType,
    TooLarge,
    Rows,
    Encoding,
    Columns,
    LongLine,
    MissingHeader,
    Unreadable,
    OpenQuote,
    Empty,
}

impl Refusal {
    pub fn sentence(self) -> &'static str {
        match self {
            Refusal::WrongType => "Choose a CSV file.",
            Refusal::TooLarge => "This file is over 5 MB. Split it into smaller CSV files.",
            Refusal::Rows => "This file has over 50,000 rows. Split it into smaller CSV files.",
            Refusal::Encoding => {
                "Use a UTF-8 CSV file. In your spreadsheet app, save it again as CSV UTF-8."
            }
            Refusal::Columns => "This CSV file has too many columns.",
            Refusal::LongLine => "This CSV file has a line that's too long.",
            Refusal::MissingHeader => {
                "Name the columns in the first row of your CSV: Name (or First name and Last name), Email, Phone, Company (or Business)."
            }
            Refusal::Unreadable => "This CSV file can't be read.",
            Refusal::OpenQuote => {
                "A quote mark in this CSV file is never closed, so rows after it would be lost. Save it again from your spreadsheet app."
            }
            Refusal::Empty => "This CSV file has no contacts.",
        }
    }
}

/// The ways of writing a person said stop to, or that a column speaks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Channels {
    pub email: bool,
    pub text: bool,
}

impl Channels {
    pub(crate) fn add(&mut self, other: Channels) {
        self.email |= other.email;
        self.text |= other.text;
    }

    pub fn any(self) -> bool {
        self.email || self.text
    }
}

pub struct ValidRow {
    pub row: usize,
    pub contact: NewContact,
    /// The tags cell as written; `web::split_tags` reads it.
    tags: String,
    /// Values for `ParsedImport::custom`, by its index.
    fields: Vec<(usize, String)>,
    /// The owner's email as written, or none when the file has no such column.
    owner: Option<String>,
    archived: bool,
    out: Channels,
    consent: bool,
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

/// An opt-out value that says neither yes nor no, taken as opted out.
pub struct Unclear {
    pub first_row: usize,
    pub rows: usize,
    pub out: Channels,
}

pub struct ParsedImport {
    pub rows: Vec<ValidRow>,
    pub skipped: Vec<SkippedRow>,
    /// Rows that add no contact but say stop and hold a valid address: only their opt-outs are
    /// recorded.
    pub stopped: Vec<ValidRow>,
    /// How many of `stopped` are an export's opt-outs with no contact, so not skipped.
    pub only_outs: usize,
    /// Tags that can't be added, each with its row.
    pub bad_tags: Vec<SkippedRow>,
    /// The custom field each such column goes to.
    pub custom: Vec<(usize, Field)>,
    /// Values their field can't hold, each with its row.
    pub bad_values: Vec<SkippedRow>,
    /// By column and value, as written.
    pub unclear: BTreeMap<(String, String), Unclear>,
    pub unclear_consent: usize,
    /// What the file's opt-out columns speak for, and whether it has a consent column.
    pub outs: Channels,
    pub consent: bool,
    /// The columns nothing is read from, with their headers.
    pub not_imported: Vec<(usize, String)>,
}

/// The headers import reads, as `normalized_header` leaves them: full name, first name, last name,
/// email, phone, company, tags, owner's email and when archived. Of two, the earlier name is read.
const COLUMNS: [&[&str]; 9] = [
    &["name", "fullname"],
    &["firstname", "first", "givenname"],
    &["lastname", "last", "familyname", "surname"],
    &["email", "emailaddress"],
    &["phone", "phonenumber", "mobile"],
    &[
        "company",
        "companyname",
        "business",
        "businessname",
        "organization",
        "organisation",
    ],
    &["tags", "tag", "labels", "label"],
    &["owneremail"],
    &["archivedat"],
];

/// Other spreadsheets' headers for email, phone and archived, read only when no column above is
/// there for it and no custom field has the name.
const ALSO_EMAIL: &[&str] = &[
    "primaryemail",
    "emailid",
    "email1",
    "email1value",
    "workemail",
];
const ALSO_PHONE: &[&str] = &[
    "mobilephone",
    "mobilenumber",
    "mobilephonenumber",
    "cell",
    "cellphone",
    "cellnumber",
    "cellphonenumber",
    "primaryphone",
    "telephone",
    "telephonenumber",
    "tel",
    "phone1",
    "phone1value",
    "workphone",
    "homephone",
];
const ALSO_ARCHIVED: &[&str] = &["archived"];

/// What an export writes and no import reads.
const EXPORT_ONLY: [&str; 4] = ["id", "source", "createdat", "updatedat"];

/// The source an export gives an opt-out no contact holds. No contact has it, so an import knows
/// the row from a person's, and to other programs it is one more opted out address.
const ONLY_OUT: &str = "opt-out only";

/// Whether a column with this header is never a custom field's.
pub fn own_column(header: &str) -> bool {
    let h = normalized_header(header);
    COLUMNS.concat().contains(&h.as_str())
        || EXPORT_ONLY.contains(&h.as_str())
        || out_column(header).is_some()
        || consent_column(header)
}

fn normalized_header(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

fn column(headers: &csv::StringRecord, names: &[&str]) -> Option<usize> {
    names
        .iter()
        .find_map(|n| headers.iter().position(|h| normalized_header(h) == *n))
}

/// What an opt-out column speaks for, by its name. One that names no channel covers both.
fn out_column(header: &str) -> Option<Channels> {
    const STOPS: &[&str] = &[
        "optout",
        "optedout",
        "optoutof",
        "optedoutof",
        "unsubscribe",
        "unsubscribed",
        "unsubscribedfrom",
        "dnd",
        "donot",
        "donotdisturb",
        "donotcontact",
        "donotcontactby",
    ];
    let h = normalized_header(header);
    [
        ("email", true, false),
        ("emails", true, false),
        ("sms", false, true),
        ("text", false, true),
        ("texts", false, true),
        ("textmessages", false, true),
        ("all", true, true),
        ("allchannels", true, true),
        ("", true, true),
    ]
    .into_iter()
    .find(|(word, ..)| {
        [h.strip_prefix(word), h.strip_suffix(word)]
            .into_iter()
            .flatten()
            .any(|rest| STOPS.contains(&rest))
    })
    .map(|(_, email, text)| Channels { email, text })
}

/// Whether a column nothing is read from still sounds like an opt-out.
pub fn sounds_like_out(header: &str) -> bool {
    let h = normalized_header(header);
    ["optout", "optedout", "unsub", "dnd", "donot"]
        .iter()
        .any(|w| h.contains(w))
}

fn consent_column(header: &str) -> bool {
    matches!(
        normalized_header(header).as_str(),
        "textconsent"
            | "smsconsent"
            | "consenttotexts"
            | "consenttosms"
            | "textoptin"
            | "smsoptin"
            | "textoptedin"
            | "smsoptedin"
    )
}

/// Yes, no (or empty), or neither: never a guess.
fn answer(value: &str) -> Option<bool> {
    match web::clean(value).to_lowercase().as_str() {
        "true" | "yes" | "1" | "y" | "on" | "x" => Some(true),
        "" | "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

fn out_answer(value: &str) -> Option<bool> {
    match web::clean(value).to_lowercase().as_str() {
        "opted out" | "unsubscribed" | "stop" => Some(true),
        _ => answer(value),
    }
}

fn good_tags(cell: &str) -> HashSet<String> {
    web::split_tags(cell).flatten().collect()
}

const TWO_WAYS: &str = "This number can be read two ways. Write it like 1200 or 1.2.";

/// Whether a number is a thousand or a fraction depending on who wrote it: 1.200 or 1,200.
fn two_ways(value: &str) -> bool {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let value = value.trim_start_matches('-');
    value.split_once(['.', ',']).is_some_and(|(whole, part)| {
        (1..=3).contains(&whole.len()) && part.len() == 3 && digits(whole) && digits(part)
        // Nobody writes a thousand as 0.200.
            && !value.starts_with("0.")
    })
}

fn shortened(s: &str) -> String {
    web::clean(s).chars().take(40).collect()
}

fn at(record: &csv::StringRecord, index: Option<usize>) -> String {
    written(index.and_then(|i| record.get(i)).unwrap_or(""))
}

/// Undoes export's inert prefix, so an exported file imports back unchanged.
fn written(cell: &str) -> String {
    let v = cell.trim();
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

/// The file's words: UTF-8, or the UTF-16 a spreadsheet saves as "Unicode text", which its first
/// two bytes name. Any other encoding is refused: a guess would spoil names unseen.
fn words_of(bytes: &[u8]) -> Result<Cow<'_, str>, Refusal> {
    let read: fn([u8; 2]) -> u16 = match bytes {
        [0xff, 0xfe, ..] => u16::from_le_bytes,
        [0xfe, 0xff, ..] => u16::from_be_bytes,
        _ => {
            let text = std::str::from_utf8(bytes).map_err(|_| Refusal::Encoding)?;
            return Ok(text.strip_prefix('\u{feff}').unwrap_or(text).into());
        }
    };
    let (pairs, []) = bytes[2..].as_chunks::<2>() else {
        return Err(Refusal::Encoding);
    };
    let units: Vec<u16> = pairs.iter().map(|pair| read(*pair)).collect();
    String::from_utf16(&units)
        .map(Cow::Owned)
        .map_err(|_| Refusal::Encoding)
}

/// What stands between the columns: a comma, or the semicolon or tab spreadsheets write where a
/// comma is the decimal mark, whichever parts the first row into the most columns.
fn delimiter_of(text: &str) -> u8 {
    let columns = |d: &u8| {
        csv::ReaderBuilder::new()
            .delimiter(*d)
            .from_reader(text.as_bytes())
            .headers()
            .map_or(0, csv::StringRecord::len)
    };
    // The last of equals wins, so a comma stands unless another finds more.
    [b'\t', b';', b',']
        .into_iter()
        .max_by_key(columns)
        .unwrap_or(b',')
}

/// The last record of every file whose quotes are closed.
const END: &str = "\u{1}end";

/// Reads and validates the whole upload before anything is staged or written. Row values use
/// exactly the Add contact form's validation; bad rows are only reported. A column goes to the
/// custom field `chosen` says, or without it to the one it is named after.
pub fn parse_file(
    filename: &str,
    bytes: &[u8],
    fields: &[Field],
    chosen: Option<&HashMap<usize, i64>>,
) -> Result<ParsedImport, Refusal> {
    if bytes.len() > MAX_FILE {
        return Err(Refusal::TooLarge);
    }
    if !filename.to_ascii_lowercase().ends_with(".csv") {
        return Err(Refusal::WrongType);
    }
    if !bytes.iter().any(|b| *b == b'\n' || *b == b'\r') && bytes.len() > MAX_LINE {
        return Err(Refusal::LongLine);
    }
    let text = words_of(bytes)?;
    // A first line of `sep=;` tells a spreadsheet app what the file is parted by.
    let (text, first_row) = match text.split_once('\n') {
        Some((line, rest))
            if line.trim_end_matches('\r').len() == 5 && line.starts_with("sep=") =>
        {
            (rest, 3)
        }
        _ => (&*text, 2),
    };
    let delimiter = delimiter_of(text);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes().chain(b"\n\x01end".as_slice()));
    let headers = reader.headers().map_err(csv_refusal)?.clone();
    if headers.len() > MAX_COLUMNS {
        return Err(Refusal::Columns);
    }
    let [
        full,
        first,
        last,
        email,
        phone,
        company,
        tags,
        owner,
        archived,
    ] = COLUMNS.map(|names| column(&headers, names));
    // With each custom field's own column left out, so none is taken from it. Once `chosen`, only
    // from the column that goes to it on: a field added since the preview takes no address.
    let others: csv::StringRecord = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let own = fields::named(fields, &written(h)).is_some_and(|f| {
                chosen.is_none_or(|c| c.iter().any(|(at, id)| *id == f.id && *at <= i))
            });
            if own { "" } else { h }
        })
        .collect();
    let email = email.or_else(|| column(&others, ALSO_EMAIL));
    let phone = phone.or_else(|| column(&others, ALSO_PHONE));
    let archived = archived.or_else(|| column(&others, ALSO_ARCHIVED));
    let source = column(&headers, &["source"]);
    // A full name is read only when the file has no first or last name column.
    let full = full.filter(|_| first.is_none() && last.is_none());
    if [full, first, last, email, phone, company]
        .iter()
        .all(Option::is_none)
    {
        return Err(Refusal::MissingHeader);
    }
    // Every opt-out and consent column counts, however many the file has.
    let outs: Vec<(usize, Channels, String)> = headers
        .iter()
        .enumerate()
        .filter_map(|(i, h)| Some((i, out_column(h)?, shortened(h))))
        .collect();
    let consents: Vec<usize> = (0..headers.len())
        .filter(|i| consent_column(&headers[*i]))
        .collect();
    let mut read: HashSet<usize> = [
        full, first, last, email, phone, company, tags, owner, archived,
    ]
    .into_iter()
    .flatten()
    .collect();
    read.extend(outs.iter().map(|o| o.0));
    read.extend(&consents);
    let mut custom: Vec<(usize, Field)> = Vec::new();
    for (i, header) in headers.iter().enumerate() {
        if read.contains(&i) {
            continue;
        }
        let field = match chosen {
            Some(chosen) => chosen
                .get(&i)
                .and_then(|id| fields.iter().find(|f| f.id == *id)),
            None => fields::named(fields, &written(header)),
        };
        if let Some(field) = field.filter(|f| custom.iter().all(|(_, had)| had.id != f.id)) {
            custom.push((i, field.clone()));
        }
    }
    read.extend(custom.iter().map(|(i, _)| *i));
    let mut parsed = ParsedImport {
        rows: Vec::new(),
        skipped: Vec::new(),
        stopped: Vec::new(),
        only_outs: 0,
        bad_tags: Vec::new(),
        unclear: BTreeMap::new(),
        unclear_consent: 0,
        outs: Channels::default(),
        consent: !consents.is_empty(),
        not_imported: headers
            .iter()
            .enumerate()
            .filter(|(i, _)| !read.contains(i))
            .map(|(i, h)| (i, web::clean(&written(h))))
            .filter(|(_, h)| !h.is_empty())
            .collect(),
        custom,
        bad_values: Vec::new(),
    };
    for (_, channels, _) in &outs {
        parsed.outs.add(*channels);
    }
    // Numbers any row gives an answer other than yes for: the file does not agree they consented.
    let mut unsure: HashSet<String> = HashSet::new();
    let mut closed = false;
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(csv_refusal)?;
        closed = record.len() == 1 && record.get(0) == Some(END);
        if closed {
            break;
        }
        if record.len() > MAX_COLUMNS {
            return Err(Refusal::Columns);
        }
        if record.iter().all(|v| v.trim().is_empty()) {
            continue;
        }
        if parsed.rows.len() + parsed.skipped.len() + parsed.only_outs >= MAX_ROWS {
            return Err(Refusal::Rows);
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
        let row = index + first_row;
        let mut out = Channels::default();
        for (i, channels, header) in &outs {
            let value = at(&record, Some(*i));
            let said = out_answer(&value);
            if said.is_none() {
                parsed
                    .unclear
                    .entry((header.clone(), shortened(&value)))
                    .or_insert(Unclear {
                        first_row: row,
                        rows: 0,
                        out: *channels,
                    })
                    .rows += 1;
            }
            if said != Some(false) {
                out.add(*channels);
            }
        }
        let (mut agreed, mut other) = (false, false);
        for i in &consents {
            let value = at(&record, Some(*i));
            match answer(&value) {
                Some(true) => agreed = true,
                Some(false) => other |= !value.is_empty(),
                None => {
                    other = true;
                    // What an older export wrote for no consent.
                    parsed.unclear_consent += usize::from(value != "none");
                }
            }
        }
        if other && let Ok(Some(phone)) = web::typed_phone(&form.phone) {
            unsure.insert(phone);
        }
        let only_out = at(&record, source).eq_ignore_ascii_case(ONLY_OUT);
        match web::validate(&form) {
            Ok((contact, _)) if !only_out => {
                let tags = at(&record, tags);
                parsed
                    .bad_tags
                    .extend(
                        web::split_tags(&tags)
                            .filter_map(Result::err)
                            .map(|(tag, reason)| SkippedRow {
                                row,
                                who: shortened(&tag),
                                reason,
                            }),
                    );
                let mut fields = Vec::new();
                for (n, (i, field)) in parsed.custom.iter().enumerate() {
                    let raw = at(&record, Some(*i));
                    // Where commas don't part the columns, one may be the decimal mark.
                    let read = if delimiter != b',' && field.kind == "number" && two_ways(&raw) {
                        Err(TWO_WAYS)
                    } else {
                        field.read(&raw)
                    };
                    match read {
                        Ok(value) if value.is_empty() => {}
                        Ok(value) => fields.push((n, value)),
                        Err(reason) => parsed.bad_values.push(SkippedRow {
                            row,
                            who: format!("{}: {}", field.name, shortened(&raw)),
                            reason,
                        }),
                    }
                }
                parsed.rows.push(ValidRow {
                    row,
                    contact,
                    tags,
                    fields,
                    owner: owner.map(|_| web::clean(&at(&record, owner)).to_lowercase()),
                    // A time, as an export writes it. Anything but a no keeps them archived.
                    archived: answer(&at(&record, archived)) != Some(false),
                    out,
                    consent: agreed && !other,
                });
            }
            refused => {
                // The row can't be a contact, but what it says stop for still counts.
                let address = |email: &str, phone: &str| {
                    let form = ContactForm {
                        first_name: String::new(),
                        last_name: String::new(),
                        email: email.to_owned(),
                        phone: phone.to_owned(),
                        company: String::new(),
                        owner_email: String::new(),
                    };
                    web::validate(&form).ok().map(|(n, _)| n)
                };
                let email = address(&form.email, "").and_then(|n| n.email);
                let phone = address("", &form.phone).and_then(|n| n.phone);
                let stops = out.any() && (email.is_some() || phone.is_some());
                let reason = match refused {
                    Err((_, reason, _)) => Some(reason),
                    Ok(_) if stops => None,
                    Ok(_) => Some(NO_OUT),
                };
                match reason {
                    Some(reason) => parsed.skipped.push(SkippedRow {
                        row,
                        who: who(&form.first_name, &form.last_name, &form.email, &form.phone),
                        reason,
                    }),
                    None => parsed.only_outs += 1,
                }
                if stops {
                    parsed.stopped.push(ValidRow {
                        row,
                        contact: NewContact {
                            first_name: String::new(),
                            last_name: String::new(),
                            email,
                            phone,
                            company: String::new(),
                        },
                        tags: String::new(),
                        fields: Vec::new(),
                        owner: None,
                        archived: false,
                        out,
                        consent: false,
                    });
                }
            }
        }
    }
    for row in &mut parsed.rows {
        row.consent &= row
            .contact
            .phone
            .as_ref()
            .is_some_and(|p| !unsure.contains(p));
    }
    if !closed {
        return Err(Refusal::OpenQuote);
    }
    if parsed.rows.is_empty() && parsed.skipped.is_empty() && parsed.only_outs == 0 {
        return Err(Refusal::Empty);
    }
    Ok(parsed)
}

const NO_OUT: &str = "This row is only for an opt-out, and has no opt-out with an email or phone.";
const REPEATS: &str = "This row repeats an email address or phone number earlier in the file.";
const AMBIGUOUS: &str = "This row matches more than one contact.";
const ARCHIVED: &str = "This contact is archived.";

/// The addresses of the rows so far. Each holds the row that would add it as a new contact, if one
/// would: the preview reads what the write would find in Contacts by then.
#[derive(Default)]
struct Seen {
    emails: HashMap<String, Option<usize>>,
    phones: HashMap<String, Option<usize>>,
}

impl Seen {
    fn met(&self, n: &NewContact) -> [Option<&Option<usize>>; 2] {
        [
            n.email.as_ref().and_then(|v| self.emails.get(v)),
            n.phone.as_ref().and_then(|v| self.phones.get(v)),
        ]
    }

    fn repeated(&self, n: &NewContact) -> bool {
        self.met(n).iter().any(Option::is_some)
    }

    fn add(&mut self, n: &NewContact, new: Option<usize>) {
        if let Some(v) = &n.email {
            self.emails.insert(v.clone(), new);
        }
        if let Some(v) = &n.phone {
            self.phones.insert(v.clone(), new);
        }
    }
}

struct Match {
    id: i64,
    archived: bool,
    email: Option<String>,
    phone: Option<String>,
}

fn matches(c: &Connection, n: &NewContact) -> rusqlite::Result<Vec<Match>> {
    let mut st = c.prepare_cached(
        "SELECT id, archived_at IS NOT NULL, email, phone FROM contacts
         WHERE (?1 IS NOT NULL AND email = ?1) OR (?2 IS NOT NULL AND phone = ?2)",
    )?;
    st.query_map(params![n.email.as_deref(), n.phone.as_deref()], |r| {
        Ok(Match {
            id: r.get(0)?,
            archived: r.get(1)?,
            email: r.get(2)?,
            phone: r.get(3)?,
        })
    })?
    .collect()
}

/// Why a row that isn't repeated is skipped all the same.
fn unusable(found: &[Match]) -> Option<&'static str> {
    if found.len() > 1 {
        Some(AMBIGUOUS)
    } else if found.first().is_some_and(|m| m.archived) {
        Some(ARCHIVED)
    } else {
        None
    }
}

/// Everything a row's opt-outs are recorded for: its own addresses, and those of the one person
/// it matches, for they are who said stop.
fn stops(
    row: &ValidRow,
    person: Option<(&Option<String>, &Option<String>)>,
) -> HashSet<(&'static str, String)> {
    let n = &row.contact;
    let (email, phone) = person.unwrap_or((&None, &None));
    [
        ("email", row.out.email, &n.email),
        ("email", row.out.email, email),
        ("text", row.out.text, &n.phone),
        ("text", row.out.text, phone),
    ]
    .into_iter()
    .filter(|(_, out, _)| *out)
    .filter_map(|(channel, _, address)| Some((channel, address.clone()?)))
    .collect()
}

/// Whether consent for this number may be recorded: never over a decision already recorded, for
/// a number that said stop, or for one that can't get texts. `held` is the contact, if there is one.
pub(crate) fn may_consent(
    c: &Connection,
    held: Option<&db::Contact>,
    phone: &str,
) -> rusqlite::Result<bool> {
    Ok(crate::texts::textable(phone)
        && held.is_none_or(|k| k.text_consent != "yes" && k.text_consent_note.is_none())
        && !inbox::opted_out(c, "text", phone)?)
}

/// The owner a row gives a contact that has none: the one it names, who must be on the team, or
/// without such a column `importer`. Counts an email nobody on the team has in `unowned`.
fn owner_of(
    c: &Connection,
    row: &ValidRow,
    importer: Option<&str>,
    unowned: &mut Unowned,
) -> rusqlite::Result<Option<String>> {
    let Some(owner) = &row.owner else {
        return Ok(importer.map(str::to_owned));
    };
    if owner.is_empty() {
        return Ok(None);
    }
    if db::is_staff(c, owner)? {
        return Ok(Some(owner.clone()));
    }
    *unowned.entry(shortened(owner)).or_default() += 1;
    Ok(None)
}

/// The contact and its owner with what is empty filled, or none when that changes nothing.
fn filled(
    old: &db::Contact,
    n: &NewContact,
    owner: Option<String>,
) -> Option<(NewContact, Option<String>)> {
    let text = |old: &String, new: &String| if old.is_empty() { new } else { old }.clone();
    let merged = NewContact {
        first_name: text(&old.first_name, &n.first_name),
        last_name: text(&old.last_name, &n.last_name),
        email: old.email.clone().or_else(|| n.email.clone()),
        phone: old.phone.clone().or_else(|| n.phone.clone()),
        company: text(&old.company, &n.company),
    };
    let unchanged = merged.first_name == old.first_name
        && merged.last_name == old.last_name
        && merged.email == old.email
        && merged.phone == old.phone
        && merged.company == old.company
        && owner == old.owner_email;
    (!unchanged).then_some((merged, owner))
}

/// Owners' emails nobody on the team has, each with how many contacts go without an owner for it.
pub type Unowned = BTreeMap<String, usize>;

/// What the file would do. Tags and consents on matching contacts are apart: they happen only if
/// the person chooses to update those.
#[derive(Default)]
pub struct ImportPlan {
    pub added: usize,
    pub matched: usize,
    pub updates: usize,
    pub skipped: Vec<SkippedRow>,
    pub tags_new: usize,
    pub tags_matched: usize,
    pub email_outs: usize,
    pub text_outs: usize,
    pub consents_new: usize,
    pub consents_matched: usize,
    /// How many of `added` stay archived.
    pub archived: usize,
    pub unowned: Unowned,
}

/// Counts what the file would do, 500 rows a step, without writing anything.
pub struct Planning {
    pub parsed: ParsedImport,
    pub plan: ImportPlan,
    at: usize,
    seen: Seen,
    outs: HashSet<(&'static str, String)>,
    /// Numbers with consent to record, and whether each is a matching contact's.
    consents: Vec<(String, bool)>,
}

impl Planning {
    pub fn new(parsed: ParsedImport) -> Planning {
        let plan = ImportPlan {
            skipped: parsed.skipped.clone(),
            ..Default::default()
        };
        Planning {
            parsed,
            plan,
            at: 0,
            seen: Seen::default(),
            outs: HashSet::new(),
            consents: Vec::new(),
        }
    }

    /// False once every row is counted.
    pub fn step(&mut self, c: &Connection) -> rusqlite::Result<bool> {
        let rows = self.parsed.rows.len();
        let all = rows + self.parsed.stopped.len();
        let end = (self.at + CHUNK).min(all);
        for i in self.at..end {
            if i < rows {
                self.row(c, i)?;
            } else {
                let row = &self.parsed.stopped[i - rows];
                let found = matches(c, &row.contact)?;
                self.stop(c, i, &found)?;
            }
        }
        self.at = end;
        if end < all {
            return Ok(true);
        }
        let text_outs = self.outs.iter().filter(|(ch, _)| *ch == "text").count();
        self.plan.text_outs = text_outs;
        self.plan.email_outs = self.outs.len() - text_outs;
        for (phone, matched) in std::mem::take(&mut self.consents) {
            if !self.outs.contains(&("text", phone)) {
                if matched {
                    self.plan.consents_matched += 1;
                } else {
                    self.plan.consents_new += 1;
                }
            }
        }
        self.plan.skipped.sort_by_key(|s| s.row);
        Ok(false)
    }

    fn row(&mut self, c: &Connection, i: usize) -> rusqlite::Result<()> {
        let row = &self.parsed.rows[i];
        let n = &row.contact;
        let found = matches(c, n)?;
        let repeated = self.seen.repeated(n);
        let plan = &mut self.plan;
        if !repeated {
            self.seen.add(n, found.is_empty().then_some(i));
        }
        if let Some(why) = repeated.then_some(REPEATS).or_else(|| unusable(&found)) {
            plan.skipped.push(SkippedRow::of(row, why));
        } else if let Some(m) = found.first() {
            plan.matched += 1;
            if let Some(old) = db::contact(c, m.id)? {
                let mut tags = 0;
                for tag in good_tags(&row.tags) {
                    tags += usize::from(!db::has_tag(c, m.id, &tag)?);
                }
                plan.tags_matched += tags;
                let owner = match &old.owner_email {
                    Some(owner) => Some(owner.clone()),
                    None => owner_of(c, row, None, &mut plan.unowned)?,
                };
                let mut fills = filled(&old, n, owner).is_some();
                if !row.fields.is_empty() {
                    let held = fields::values(c, m.id)?;
                    let custom = &self.parsed.custom;
                    fills |= row
                        .fields
                        .iter()
                        .any(|(n, _)| !held.contains_key(&custom[*n].1.id));
                }
                plan.updates += usize::from(tags > 0 || fills);
                if let Some(phone) = n.phone.as_ref().filter(|_| row.consent)
                    && old.phone.as_ref().is_none_or(|p| p == phone)
                    && may_consent(c, Some(&old), phone)?
                {
                    self.consents.push((phone.clone(), true));
                }
            }
        } else {
            plan.added += 1;
            plan.archived += usize::from(row.archived);
            owner_of(c, row, None, &mut plan.unowned)?;
            plan.tags_new += good_tags(&row.tags).len();
            if let Some(phone) = n.phone.as_ref().filter(|_| row.consent)
                && may_consent(c, None, phone)?
            {
                self.consents.push((phone.clone(), false));
            }
        }
        self.stop(c, i, &found)
    }

    /// Counts a row's opt-outs, reading a contact an earlier row would add as if it were there.
    fn stop(&mut self, c: &Connection, i: usize, found: &[Match]) -> rusqlite::Result<()> {
        let rows = &self.parsed.rows;
        let row = rows
            .get(i)
            .unwrap_or_else(|| &self.parsed.stopped[i - rows.len()]);
        if !row.out.any() {
            return Ok(());
        }
        let new: HashSet<usize> = self
            .seen
            .met(&row.contact)
            .into_iter()
            .flatten()
            .filter_map(|new| *new)
            .collect();
        let mut people = found
            .iter()
            .map(|m| (&m.email, &m.phone))
            .chain(new.iter().map(|i| {
                let n = &rows[*i].contact;
                (&n.email, &n.phone)
            }));
        let person = people.next().filter(|_| people.next().is_none());
        for (channel, address) in stops(row, person) {
            if !inbox::opted_out(c, channel, &address)? {
                self.outs.insert((channel, address));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct ImportSummary {
    pub added: usize,
    pub matched: usize,
    pub updated: usize,
    pub skipped: Vec<SkippedRow>,
    pub tags: usize,
    pub email_outs: usize,
    pub text_outs: usize,
    pub consents: usize,
    pub archived: usize,
    pub unowned: Unowned,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MatchChoice {
    Skip,
    UpdateEmpty,
}

/// Applies an already parsed file, at most 500 rows in one transaction and one step. Matching rows
/// are skipped or fill only empty fields and gain tags, as the person chose; no import overwrites a
/// value, owner, recorded consent or archived state, or lifts an opt-out. A new contact the file
/// has as archived is archived here too. Every opt-out in the file
/// is in before the first consent is. New contacts are source `import`, and `db::event` starts no
/// workflow for an import's actor.
pub struct Import {
    custom: Vec<(usize, Field)>,
    rows: std::vec::IntoIter<ValidRow>,
    stopped: std::vec::IntoIter<ValidRow>,
    /// Contacts whose row says they agreed to texts, and the row's number.
    consents: std::vec::IntoIter<(i64, String)>,
    agreed: Vec<(i64, String)>,
    choice: MatchChoice,
    /// Whether the person said the file's consent column is their record of it.
    vouched: bool,
    actor: String,
    owner: String,
    seen: Seen,
    /// Rows to go through, and how many are.
    all: usize,
    at: usize,
    /// When webhooks could last begin to be silent: its start, or when an admin pressed Resume.
    since: Option<i64>,
    pub done: ImportSummary,
}

impl Import {
    pub fn new(parsed: ParsedImport, choice: MatchChoice, vouched: bool, owner: &str) -> Import {
        Import {
            custom: parsed.custom,
            all: parsed.rows.len() + parsed.stopped.len(),
            at: 0,
            since: None,
            rows: parsed.rows.into_iter(),
            stopped: parsed.stopped.into_iter(),
            consents: Vec::new().into_iter(),
            agreed: Vec::new(),
            choice,
            vouched,
            actor: format!("import:{owner}"),
            owner: owner.to_owned(),
            seen: Seen::default(),
            done: ImportSummary {
                skipped: parsed.skipped,
                ..Default::default()
            },
        }
    }

    /// Keeps how far it got, before the first row and with every step's own writes. `finish`
    /// takes it away, so one that is there with no import running is of one that stopped.
    pub fn mark(&self, c: &Connection) -> rusqlite::Result<()> {
        db::set_setting(c, PROGRESS, &format!("{} of {}", self.at, self.all))
    }

    /// Whether the rows still to write must wait for the webhooks that hear of them.
    pub fn must_wait(&mut self, c: &Connection, now: i64) -> rusqlite::Result<bool> {
        // Nothing can get through until an admin resumes, so silence until then says nothing.
        if crate::engine::paused(c)? {
            self.since = Some(now);
        }
        let since = *self.since.get_or_insert(now);
        let rows = self.rows.len() + self.stopped.len() > 0;
        Ok(rows && !webhooks::has_room(c, since, now)?)
    }

    /// False once all of it is written.
    pub fn step(&mut self, c: &mut Connection, now: i64) -> rusqlite::Result<bool> {
        let tx = c.transaction()?;
        if self.rows.len() > 0 {
            for row in self.rows.by_ref().take(CHUNK).collect::<Vec<_>>() {
                let queued = webhooks::newest(&tx)?;
                self.row(&tx, &row, now)?;
                webhooks::one_each(&tx, queued)?;
                self.at += 1;
            }
        } else if self.stopped.len() > 0 {
            for row in self.stopped.by_ref().take(CHUNK).collect::<Vec<_>>() {
                let found = matches(&tx, &row.contact)?;
                let queued = webhooks::newest(&tx)?;
                self.stop(&tx, &row, &found, now)?;
                webhooks::one_each(&tx, queued)?;
                self.at += 1;
            }
        } else if self.consents.len() > 0 || !self.agreed.is_empty() {
            if self.consents.len() == 0 {
                self.consents = std::mem::take(&mut self.agreed).into_iter();
            }
            let zone = db::setting(&tx, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
            let note = format!(
                "Import by {}, {}",
                self.owner,
                crate::time::moment_label(now, &zone)
            );
            for (id, phone) in self.consents.by_ref().take(CHUNK) {
                let Some(k) = db::contact(&tx, id)? else {
                    continue;
                };
                if k.phone.as_ref() == Some(&phone) && may_consent(&tx, Some(&k), &phone)? {
                    db::set_consent(&tx, id, true, &note, &self.actor, now)?;
                    self.done.consents += 1;
                }
            }
        } else {
            self.finish(&tx, now)?;
            tx.commit()?;
            return Ok(false);
        }
        self.mark(&tx)?;
        tx.commit()?;
        Ok(true)
    }

    /// The contact the row is in now, or none for a skipped one.
    fn row(&mut self, c: &Connection, row: &ValidRow, now: i64) -> rusqlite::Result<Option<i64>> {
        let n = &row.contact;
        let found = matches(c, n)?;
        let repeated = self.seen.repeated(n);
        if !repeated {
            self.seen.add(n, None);
        }
        let mut skip = repeated.then_some(REPEATS).or_else(|| unusable(&found));
        let mut written = None;
        if skip.is_none() {
            if let Some(m) = found.first() {
                self.done.matched += 1;
                if self.choice == MatchChoice::UpdateEmpty {
                    written = Some(m.id);
                    let changed = self.fill(c, m.id, row, now)?;
                    let changed = self.fill_custom(c, m.id, row, now)? || changed;
                    let tagged = self.tag(c, m.id, row, now)?;
                    self.done.updated += usize::from(changed || tagged);
                } else {
                    skip = Some("This row matches a contact already in Contacts.");
                }
            } else {
                let by = db::Origin::of(&self.actor);
                let owner = owner_of(c, row, Some(&self.owner), &mut self.done.unowned)?;
                match db::insert_contact(c, n, owner.as_deref(), "import", &by, now)? {
                    db::Added::Yes(id) => {
                        self.done.added += 1;
                        written = Some(id);
                        fields::fill(c, id, &self.values(row))?;
                        self.tag(c, id, row, now)?;
                        if row.archived {
                            db::archive_contact(c, id, &self.actor, now)?;
                            self.done.archived += 1;
                        }
                    }
                    // The one writer makes this unreachable after the match check, but a duplicate
                    // can still never become a partial overwrite.
                    db::Added::EmailTaken | db::Added::PhoneTaken => skip = Some(AMBIGUOUS),
                }
            }
        }
        if let Some(why) = skip {
            self.done.skipped.push(SkippedRow::of(row, why));
        }
        if let (Some(id), Some(phone)) = (written, &n.phone)
            && self.vouched
            && row.consent
        {
            self.agreed.push((id, phone.clone()));
        }
        self.stop(c, row, &found, now)?;
        Ok(written)
    }

    fn fill(
        &mut self,
        c: &Connection,
        id: i64,
        row: &ValidRow,
        now: i64,
    ) -> rusqlite::Result<bool> {
        let Some(old) = db::contact(c, id)? else {
            return Ok(false);
        };
        let owner = match &old.owner_email {
            Some(owner) => Some(owner.clone()),
            None => owner_of(c, row, None, &mut self.done.unowned)?,
        };
        let Some((merged, owner)) = filled(&old, &row.contact, owner) else {
            return Ok(false);
        };
        // The match check makes another contact taking either address unreachable here; even so,
        // a conflict is never overwritten.
        Ok(matches!(
            db::update_contact(c, id, &merged, owner.as_deref(), &self.actor, now)?,
            db::UpdateResult::Yes
        ))
    }

    fn values(&self, row: &ValidRow) -> Vec<(Field, String)> {
        row.fields
            .iter()
            .map(|(n, value)| (self.custom[*n].1.clone(), value.clone()))
            .collect()
    }

    /// Sets the custom fields the contact has nothing in.
    fn fill_custom(
        &self,
        c: &Connection,
        id: i64,
        row: &ValidRow,
        now: i64,
    ) -> rusqlite::Result<bool> {
        let held = fields::values(c, id)?;
        let mut new = self.values(row);
        new.retain(|(field, _)| !held.contains_key(&field.id));
        // Never trusted: the file may hold what strangers wrote elsewhere.
        fields::set(c, id, &new, &self.actor, false, now)
    }

    fn tag(&mut self, c: &Connection, id: i64, row: &ValidRow, now: i64) -> rusqlite::Result<bool> {
        let by = db::Origin::of(&self.actor);
        let before = self.done.tags;
        for tag in good_tags(&row.tags) {
            if !db::has_tag(c, id, &tag)? && db::tag_contact_in(c, id, &tag, true, &by, now)? {
                self.done.tags += 1;
            }
        }
        Ok(self.done.tags > before)
    }

    /// Records what a row says stop for, whatever else became of the row.
    fn stop(
        &mut self,
        c: &Connection,
        row: &ValidRow,
        found: &[Match],
        now: i64,
    ) -> rusqlite::Result<()> {
        let person = match found {
            [m] => Some((&m.email, &m.phone)),
            _ => None,
        };
        for (channel, address) in stops(row, person) {
            if inbox::import_opt_out(c, channel, &address, &self.actor, now)? {
                if channel == "email" {
                    self.done.email_outs += 1;
                } else {
                    self.done.text_outs += 1;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, c: &Connection, now: i64) -> rusqlite::Result<()> {
        self.done.skipped.sort_by_key(|s| s.row);
        let d = &self.done;
        let mut detail = format!(
            "{} added, {} matched, {} updated, {} skipped",
            d.added,
            d.matched,
            d.updated,
            d.skipped.len()
        );
        for (count, what) in [
            (d.tags, "tags added"),
            (d.email_outs, "email opt-outs"),
            (d.text_outs, "text opt-outs"),
            (d.consents, "text consents"),
            (d.archived, "added as archived"),
            (d.unowned.values().sum(), "left with no owner"),
        ] {
            if count > 0 {
                detail.push_str(&format!(", {count} {what}"));
            }
        }
        c.execute("DELETE FROM settings WHERE key = ?1", [PROGRESS])?;
        db::activity(c, &self.actor, IMPORTED, "settings", &detail, now)
    }
}

/// One contact of an old account being moved in (`move_data`).
pub(crate) struct OldContact {
    pub contact: NewContact,
    pub tags: Vec<String>,
    /// Values `Field::read` has read.
    pub fields: Vec<(Field, String)>,
    /// Someone on the team, or nobody.
    pub owner: Option<String>,
    pub out: Channels,
}

pub(crate) enum Brought {
    Added(i64),
    /// It was here: what was empty is filled.
    Matched(i64),
    Skipped(&'static str),
}

/// Brings one contact in as a file's row would be with "fill empty fields": the same matching, and
/// nothing overwritten, no opt-out lifted, no consent recorded. `known` is the contact an earlier
/// move made of it, which is filled whatever its addresses are now. An opt-out is recorded even
/// when the contact is skipped. How many were new comes back too.
pub(crate) fn bring_in(
    c: &Connection,
    old: OldContact,
    known: Option<&db::Contact>,
    by: &str,
    now: i64,
) -> rusqlite::Result<(Brought, usize)> {
    let custom: Vec<_> = old.fields.iter().map(|(f, _)| (0, f.clone())).collect();
    let values = old.fields.into_iter().map(|(_, v)| v);
    let row = ValidRow {
        row: 0,
        contact: old.contact,
        tags: old.tags.join(","),
        fields: values.enumerate().collect(),
        owner: Some(old.owner.unwrap_or_default()),
        archived: false,
        out: old.out,
        consent: false,
    };
    let none = ParsedImport {
        rows: Vec::new(),
        skipped: Vec::new(),
        stopped: Vec::new(),
        only_outs: 0,
        bad_tags: Vec::new(),
        custom,
        bad_values: Vec::new(),
        unclear: BTreeMap::new(),
        unclear_consent: 0,
        outs: Channels::default(),
        consent: false,
        not_imported: Vec::new(),
    };
    let mut import = Import::new(none, MatchChoice::UpdateEmpty, false, by);
    let brought = if let Some(k) = known {
        if k.archived_at.is_none() {
            import.fill(c, k.id, &row, now)?;
            import.fill_custom(c, k.id, &row, now)?;
            import.tag(c, k.id, &row, now)?;
        }
        let held = Match {
            id: k.id,
            archived: k.archived_at.is_some(),
            email: k.email.clone(),
            phone: k.phone.clone(),
        };
        import.stop(c, &row, &[held], now)?;
        Brought::Matched(k.id)
    } else {
        match import.row(c, &row, now)? {
            Some(id) if import.done.added > 0 => Brought::Added(id),
            Some(id) => Brought::Matched(id),
            None if import
                .done
                .skipped
                .first()
                .is_some_and(|s| s.reason == ARCHIVED) =>
            {
                Brought::Skipped("The contact here with this email or phone is archived.")
            }
            None => Brought::Skipped("The email is one contact's here and the phone another's."),
        }
    };
    Ok((brought, import.done.email_outs + import.done.text_outs))
}

/// What a tag, or a custom field and its value, says stop to in an old account. One that only
/// sounds like it, or says neither yes nor no, counts.
pub(crate) fn says_stop(name: &str, value: Option<&str>) -> Channels {
    let both = Channels {
        email: true,
        text: true,
    };
    let said = out_column(name).or_else(|| sounds_like_out(name).then_some(both));
    match (said, value) {
        (Some(out), None) => out,
        (Some(out), Some(value)) if out_answer(value) != Some(false) => out,
        _ => Channels::default(),
    }
}

pub(crate) const IMPORTED: &str = "imported contacts";

/// The setting `Import::mark` keeps.
const PROGRESS: &str = "import_progress";

/// How the last import stands.
pub enum LastImport {
    Never,
    /// Still going, or finished: a sentence about it.
    Fine(String),
    /// A failure or a restart cut it short.
    Stopped(String),
}

pub fn last_import(
    c: &Connection,
    pending: &PendingImports,
    now: i64,
) -> rusqlite::Result<LastImport> {
    if let Some(rows) = db::setting(c, PROGRESS)? {
        // An import is locked from before its first mark until after its last.
        return Ok(if pending.running.try_lock().is_err() {
            let slow = if webhooks::has_room(c, now, now)? {
                ""
            } else if crate::engine::paused(c)? {
                " It goes on when an admin presses Resume on the Dashboard: your webhooks have too much waiting."
            } else {
                " It's waiting for your webhooks to catch up, and goes on by itself."
            };
            LastImport::Fine(format!(
                "Still importing: {rows} rows done.{slow} Reload this page to see how far it is."
            ))
        } else {
            LastImport::Stopped(format!(
                "The last import stopped partway, after {rows} rows. Choose the same file again and fill empty fields on contacts that match, to finish it."
            ))
        });
    }
    let last: Option<(i64, String)> = c
        .query_row(
            "SELECT at, coalesce(detail, '') FROM activity WHERE object = 'settings' AND action = ?1
             ORDER BY at DESC, id DESC LIMIT 1",
            [IMPORTED],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    Ok(last.map_or(LastImport::Never, |(at, did)| {
        LastImport::Fine(format!(
            "Last import, {}: {did}.",
            crate::time::moment_label(at, &zone)
        ))
    }))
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

/// Every contact, with the tags, text consent for the number they have now and opt-outs that import
/// reads back, then a row for each opt-out no contact holds, as ordinary contact data only: no
/// provider key, token, statement, session or secret-bearing table is read. Formula-like
/// cells are prefixed with `'`.
pub fn export_csv(c: &Connection) -> rusqlite::Result<(Vec<u8>, usize)> {
    let mut st = c.prepare(
        "SELECT c.id, c.first_name, c.last_name, coalesce(c.email, ''), coalesce(c.phone, ''),
                c.company, coalesce(c.owner_email, ''),
                coalesce((SELECT group_concat(t.tag, ', ') FROM contact_tags t WHERE t.contact_id = c.id), ''),
                c.source,
                iif(c.text_consent = 'yes' AND c.text_consent_phone = c.phone AND c.text_consent_at IS NOT NULL, 'yes', 'no'),
                iif(EXISTS (SELECT 1 FROM opt_outs o WHERE o.channel = 'email' AND o.address = c.email AND o.state = 'out'), 'yes', 'no'),
                iif(EXISTS (SELECT 1 FROM opt_outs o WHERE o.channel = 'text' AND o.address = c.phone AND o.state = 'out'), 'yes', 'no'),
                c.created_at, c.updated_at, c.archived_at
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
            r.get::<_, String>(10)?,
            r.get::<_, String>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, Option<i64>>(14)?,
        ))
    })?;
    let custom = fields::active(c)?;
    let mut out = csv::Writer::from_writer(Vec::new());
    let own = [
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
        "email_opt_out",
        "text_opt_out",
        "created_at",
        "updated_at",
        "archived_at",
    ];
    let headers = own.map(str::to_owned).into_iter();
    out.write_record(headers.chain(custom.iter().map(|f| inert(f.name.clone()))))
        .map_err(csv_sql)?;
    let mut count = 0;
    for row in rows {
        let r = row?;
        let mut held = fields::values(c, r.0)?;
        let cells = [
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
            inert(r.10),
            inert(r.11),
            inert(stamp(Some(r.12))),
            inert(stamp(Some(r.13))),
            inert(stamp(r.14)),
        ];
        let custom = custom
            .iter()
            .map(|f| inert(held.remove(&f.id).unwrap_or_default()));
        out.write_record(cells.into_iter().chain(custom))
            .map_err(csv_sql)?;
        count += 1;
    }
    let mut st = c.prepare(
        "SELECT channel, address FROM opt_outs o WHERE state = 'out' AND iif(channel = 'email',
           NOT EXISTS (SELECT 1 FROM contacts WHERE email = o.address),
           NOT EXISTS (SELECT 1 FROM contacts WHERE phone = o.address))
         ORDER BY channel, address",
    )?;
    let mut lone = st.query([])?;
    while let Some(r) = lone.next()? {
        let (email, address) = (r.get::<_, String>(0)? == "email", r.get::<_, String>(1)?);
        let row = own.map(|name| match name {
            "email" if email => inert(address.clone()),
            "phone" if !email => inert(sheet_phone(&address)),
            "source" => ONLY_OUT.to_owned(),
            "email_opt_out" if email => "yes".to_owned(),
            "text_opt_out" if !email => "yes".to_owned(),
            _ => String::new(),
        });
        let custom = custom.iter().map(|_| String::new());
        out.write_record(row.into_iter().chain(custom))
            .map_err(csv_sql)?;
    }
    let bytes = out.into_inner().expect("writing to memory cannot fail");
    Ok((bytes, count))
}
