//! Moves an old account in: contacts, notes, tasks, opt-outs, deals, messages and
//! coming appointments. One round at a time, in the background, a page of the old account a step.
//! Each step's writes and how far it got are one transaction, so a stop at any point goes on
//! where it was. Nothing here sends, starts a workflow, tells a webhook or asks for anyone.

use crate::db::{self, DbError, NewContact, NewTask, Origin};
use crate::email::Secret;
use crate::fields::{self, Field};
use crate::import_export::{self as ie, Brought, Channels, OldContact};
use crate::move_client::{Answer, BASE, Client, Pace, Search, Trouble, plain_id};
use crate::web::{self, ContactForm, clean, clean_note};
use crate::{AppState, calendar, engine, inbox, move_workflows_ui, now_ms, stages, time, webhooks};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

const DAY_MS: i64 = 86_400_000;
/// How far back messages come, and how many of the newest.
const HISTORY_DAYS: i64 = 365;
pub const MOST_TEXTS: i64 = 10_000;
pub const MOST_EMAILS: i64 = 2_000;
/// How far ahead appointments come.
const AHEAD_DAYS: i64 = 365;
const CONTACTS_PAGE: i64 = 100;
const STUCK_MS: i64 = 25 * 3_600_000;
const DEALS_PAGE: i64 = 100;
const TEXTS_PAGE: i64 = 200;
const EMAILS_PAGE: i64 = 20;
const BODY_MAX: usize = 20_000;
const NOTE_MAX: usize = 10_000;
/// Failures in a row before it stops and waits for a person: over an hour of trying.
const TRIES: u32 = 12;
/// Failures in a row on one workflow before it is left on the list and the next one is read.
const WORKFLOW_TRIES: u32 = 3;
const MOST_WORKFLOWS: usize = 500;
const CONSENTS_PAGE: i64 = 500;
/// Names kept for each reason something didn't come.
const NAMES: usize = 20;

/// Where the old account is and what wakes the move.
pub struct Moving {
    base: String,
    pub wake: tokio::sync::Notify,
    pace: Pace,
}

impl Default for Moving {
    fn default() -> Moving {
        Moving::at(BASE)
    }
}

impl Moving {
    /// Only tests point this anywhere else.
    pub fn at(base: &str) -> Moving {
        Moving {
            base: base.to_owned(),
            wake: Default::default(),
            pace: Default::default(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pipeline {
    pub id: String,
    pub name: String,
    pub deals: i64,
    /// Each stage's id and name, in order.
    pub stages: Vec<(String, String)>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Calendar {
    pub id: String,
    pub name: String,
    pub minutes: i64,
    pub coming: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OldField {
    pub id: String,
    /// Its name inside braces there, such as `contact.job_type`.
    pub key: String,
    pub name: String,
    /// What it is here, or none for one that doesn't come.
    pub kind: Option<String>,
    pub options: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    pub email: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Missed {
    pub count: i64,
    pub names: Vec<String>,
}

/// What the admin says records in the old account who agreed to texts: a tag, or the value of a
/// custom field that means yes.
#[derive(Clone, Serialize, Deserialize)]
pub struct Consent {
    /// The custom field's id there. None for a tag.
    pub field: Option<String>,
    pub yes: String,
    /// How far the count is.
    pub after: Paging,
    /// The old account's list of contacts didn't come to an end.
    pub cut: bool,
    /// How many can be recorded, once every contact is read.
    pub found: Option<i64>,
}

impl Consent {
    /// What a contact there says: nothing when it hasn't the tag, or the field is empty.
    fn agreed(&self, k: &Value, tags: &[String]) -> Option<bool> {
        let yes = |v: &String| clean(v).to_lowercase() == self.yes.to_lowercase();
        let Some(field) = &self.field else {
            return tags.iter().any(yes).then_some(true);
        };
        let held = list(k, "customFields")
            .iter()
            .find(|v| v["id"] == field.as_str())?;
        let mut said: Vec<String> = match &held["value"] {
            Value::Array(all) => all.iter().map(|v| field_words(v, "text")).collect(),
            one => vec![field_words(one, "text")],
        };
        said.retain(|v| !clean(v).is_empty());
        (!said.is_empty()).then(|| said.iter().any(yes))
    }

    pub fn source(&self, data: &Data) -> String {
        match &self.field {
            None => format!("the tag \u{201c}{}\u{201d}", self.yes),
            Some(id) => {
                let name = data.fields.iter().find(|f| f.id == *id);
                format!(
                    "\u{201c}{}\u{201d} in the custom field \u{201c}{}\u{201d}",
                    self.yes,
                    name.map_or("", |f| &f.name)
                )
            }
        }
    }
}

/// How far a list of the old account is read, which gives each record the mark to go on from.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Paging {
    /// The mark of the last record read.
    after: Option<Value>,
    pages: i64,
    /// An earlier mark, kept anew at pages 1, 2, 4, 8 and so on: one that comes back is a list
    /// going round, however long the round is.
    kept: Option<Value>,
}

/// What comes after a page.
enum Next {
    Page(Paging),
    End,
    /// It goes round, or on far past what the old account said it holds.
    Cut,
}

impl Paging {
    fn next(mut self, page: &[Value], mark: &str, said: i64) -> Next {
        let Some(next) = page.last().map(|v| &v[mark]).filter(|n| !n.is_null()) else {
            return Next::End;
        };
        self.pages += 1;
        // Room for pages a tenth of the size asked for, and for a list that grows meanwhile.
        let most = said.max(0) / 10 + 100;
        if self.after.as_ref() == Some(next)
            || self.kept.as_ref() == Some(next)
            || self.pages >= most
        {
            return Next::Cut;
        }
        if self.pages.count_ones() == 1 {
            self.kept = Some(next.clone());
        }
        self.after = Some(next.clone());
        Next::Page(self)
    }
}

/// How far a move is.
#[derive(Clone, Serialize, Deserialize)]
pub enum At {
    Fields,
    Contacts(Paging),
    /// Who agreed to texts, after this number.
    Consents(String),
    /// Notes and tasks, after this row of `moved`.
    Notes(i64),
    Stages,
    Deals(Paging),
    Messages {
        email: bool,
        /// Read back to this moment.
        before: Option<i64>,
        read: i64,
    },
    Appointments(usize),
    Workflows(usize),
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Data {
    pub name: String,
    pub people: BTreeMap<String, Person>,
    pub fields: Vec<OldField>,
    pub pipelines: Vec<Pipeline>,
    pub calendars: Vec<Calendar>,
    /// Each form's and each workflow's id and name.
    pub forms: Vec<(String, String)>,
    pub workflows: Vec<(String, String)>,
    /// The old account doesn't let its workflows be read.
    pub workflows_off: bool,
    pub consent: Option<Consent>,
    pub contacts: i64,
    pub do_not_contact: i64,
    pub texts: i64,
    pub emails: i64,
    /// The one pipeline a move begun before several could come was for.
    pub pipeline: Option<String>,
    /// The pipelines the person ticked.
    #[serde(default)]
    pub chosen: Vec<String>,
    /// The pipeline here that each of those became, by its old id.
    #[serde(default)]
    pub landed: BTreeMap<String, i64>,
    /// Which of `chosen` has its deals read now, and the deals read before it.
    #[serde(default)]
    deals_of: usize,
    #[serde(default)]
    read_before: i64,
    /// None until the person says to start.
    pub at: Option<At>,
    pub began: i64,
    /// When the last whole move began: contacts not changed there since only bring opt-outs.
    pub last: Option<i64>,
    pub counts: BTreeMap<String, i64>,
    /// The contact's own details that couldn't get a custom field here.
    pub unmade: Vec<String>,
    /// By reason.
    pub missed: BTreeMap<String, Missed>,
    /// Failures in a row.
    pub tries: u32,
    pub resume_at: Option<i64>,
}

impl Data {
    fn chosen(&self) -> Vec<String> {
        match &self.pipeline {
            Some(only) if self.chosen.is_empty() => vec![only.clone()],
            _ => self.chosen.clone(),
        }
    }

    fn add(&mut self, what: &str, n: i64) {
        *self.counts.entry(what.to_owned()).or_default() += n;
    }

    fn miss(&mut self, why: &str, who: &str) {
        let m = self.missed.entry(why.to_owned()).or_default();
        m.count += 1;
        let who = short(who, 80);
        if m.names.len() < NAMES && !who.is_empty() && !m.names.contains(&who) {
            m.names.push(who);
        }
    }

    /// A list that gave less than the old account says it holds, or never came to an end.
    fn miss_rest(&mut self, what: &str, said: i64, read: i64, cut: bool) {
        if cut {
            self.miss(&format!("The old account's list of {what} didn't come to an end, so reading it stopped. Run it again to look for the rest"), "");
        } else if read < said {
            self.miss(&format!("The old account counts {said} {what} and gave {read}. Run it again to look for the rest"), "");
        }
    }

    pub fn count(&self, what: &str) -> i64 {
        self.counts.get(what).copied().unwrap_or(0)
    }

    /// Who did something there, as text: never a name the app reads as one of its own actors.
    fn author(&self, user: &Value) -> String {
        let name = user
            .as_str()
            .and_then(|id| self.people.get(id))
            .map(|p| short(&p.name.replace(':', " "), 80))
            .unwrap_or_default();
        if name.is_empty() {
            "Old account".into()
        } else {
            format!("{name} (old account)")
        }
    }

    fn person(&self, user: &Value) -> Option<&Person> {
        self.people.get(user.as_str()?)
    }
}

pub struct Move {
    pub location: String,
    sealed: Option<Vec<u8>>,
    pub state: String,
    pub problem: Option<String>,
    pub data: Data,
    pub started_by: String,
    round: i64,
}

pub fn load(c: &Connection) -> rusqlite::Result<Option<Move>> {
    c.query_row(
        "SELECT location, secret_sealed, state, problem, data, started_by, round FROM moves",
        [],
        |r| {
            let data: String = r.get(4)?;
            Ok(Move {
                location: r.get(0)?,
                sealed: r.get(1)?,
                state: r.get(2)?,
                problem: r.get(3)?,
                data: serde_json::from_str(&data).unwrap_or_default(),
                started_by: r.get(5)?,
                round: r.get(6)?,
            })
        },
    )
    .optional()
}

fn label(location: &str) -> String {
    format!("move:{location}")
}

/// A client for the old account while its key is held: from the check until the move is finished
/// or cancelled. For whatever else reads that account, such as its workflows. Its calls block, so
/// they belong in `spawn_blocking`.
pub async fn client(s: &AppState) -> Result<Option<Client>, DbError> {
    let held = s.db.call(|c| load(c)).await?;
    Ok(held.and_then(|m| open(s, &m)))
}

fn open(s: &AppState, m: &Move) -> Option<Client> {
    let key = s
        .seal
        .as_ref()?
        .unseal_as(&label(&m.location), m.sealed.as_ref()?)?;
    Some(Client::new(
        s.moving.base.clone(),
        Secret(String::from_utf8(key).ok()?),
        m.location.clone(),
        s.moving.pace.clone(),
    ))
}

// ---- What a person presses ------------------------------------------------------------------

/// Holds the key and begins to look. False: a move is under way, and stays as it is.
pub fn begin(
    c: &Connection,
    seal: &crate::email::SealKey,
    location: &str,
    token: &Secret,
    by: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let sealed = seal.seal_as(&label(location), token.0.as_bytes());
    let last = load(c)?
        .filter(|m| m.location == location)
        .and_then(|m| m.data.last);
    let data = Data {
        last,
        ..Default::default()
    };
    let n = c.execute(
        "INSERT INTO moves (id, location, secret_sealed, state, data, started_by, updated_at)
         VALUES (1, ?1, ?2, 'checking', ?3, ?4, ?5)
         ON CONFLICT (id) DO UPDATE SET location = excluded.location,
           secret_sealed = excluded.secret_sealed, state = 'checking', problem = NULL,
           data = excluded.data, started_by = excluded.started_by, round = round + 1,
           updated_at = excluded.updated_at
         WHERE moves.state = 'finished'",
        params![location, sealed, text(&data), by, now],
    )?;
    Ok(n > 0)
}

fn text(data: &Data) -> String {
    serde_json::to_string(data).unwrap_or_default()
}

/// The move goes from one of `from` to `state`, with `data`. False when it was in none of them.
fn turn(c: &Connection, m: &Move, from: &[&str], state: &str, now: i64) -> rusqlite::Result<bool> {
    if !from.contains(&m.state.as_str()) {
        return Ok(false);
    }
    c.execute(
        "UPDATE moves SET state = ?1, data = ?2, problem = NULL, round = round + 1, updated_at = ?3,
           started_by = ?4",
        params![state, text(&m.data), now, m.started_by],
    )?;
    Ok(true)
}

/// Reads every contact there for who agreed to texts, to say how many before anything is written.
pub fn count_consent(
    c: &Connection,
    field: Option<String>,
    yes: String,
    now: i64,
) -> rusqlite::Result<bool> {
    let Some(mut m) = load(c)? else {
        return Ok(false);
    };
    m.data.consent = Some(Consent {
        field,
        yes,
        after: Paging::default(),
        cut: false,
        found: None,
    });
    if !turn(c, &m, &["ready"], "checking", now)? {
        return Ok(false);
    }
    forget_consents(c)?;
    Ok(true)
}

fn forget_consents(c: &Connection) -> rusqlite::Result<()> {
    c.execute("DELETE FROM move_consents", [])?;
    Ok(())
}

/// Starts writing what the preview showed. `Err` when a pipeline has to be ticked first. Consent
/// to texts is recorded only when `vouched`: the field, if any, and the value or tag the person was
/// shown and said is the business's record of it.
pub fn start(
    c: &Connection,
    picked: &[String],
    vouched: Option<(Option<String>, String)>,
    by: &str,
    now: i64,
) -> rusqlite::Result<Result<(), &'static str>> {
    let Some(mut m) = load(c)? else {
        return Ok(Ok(()));
    };
    if m.state != "ready" {
        return Ok(Ok(()));
    }
    let all = &m.data.pipelines;
    // The only one there is comes without being asked about.
    m.data.chosen = all
        .iter()
        .filter(|p| all.len() == 1 || picked.contains(&p.id))
        .map(|p| p.id.clone())
        .collect();
    if !all.is_empty() && m.data.chosen.is_empty() {
        return Ok(Err("Tick at least one pipeline to bring."));
    }
    match vouched {
        None => {
            m.data.consent = None;
            forget_consents(c)?;
        }
        Some(seen) => {
            let held = m.data.consent.as_ref().map(|w| (&w.field, &w.yes));
            if held != Some((&seen.0, &seen.1)) {
                return Ok(Err(
                    "The record of who agreed to texts was changed since you opened this page. Look at it again, then tick the box if it is right.",
                ));
            }
        }
    }
    m.data.at = Some(At::Fields);
    m.data.began = now;
    m.started_by = by.to_owned();
    turn(c, &m, &["ready"], "moving", now)?;
    Ok(Ok(()))
}

/// Looks again, to bring in what is new since.
pub fn again(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    let Some(mut m) = load(c)? else {
        return Ok(false);
    };
    m.data = Data {
        last: m.data.last,
        ..Default::default()
    };
    let turned = turn(c, &m, &["done", "ready"], "checking", now)?;
    if turned {
        forget_consents(c)?;
    }
    Ok(turned)
}

/// Goes on with a stopped move, with another key if one is given.
pub fn carry_on(c: &Connection, sealed: Option<Vec<u8>>, now: i64) -> rusqlite::Result<bool> {
    let Some(mut m) = load(c)? else {
        return Ok(false);
    };
    m.data.tries = 0;
    m.data.resume_at = None;
    let state = if m.data.at.is_some() {
        "moving"
    } else {
        "checking"
    };
    if !turn(c, &m, &["stopped"], state, now)? {
        return Ok(false);
    }
    if let Some(sealed) = sealed {
        c.execute("UPDATE moves SET secret_sealed = ?1", [sealed])?;
    }
    Ok(true)
}

pub fn seal_for(s: &AppState, location: &str, token: &Secret) -> Option<Vec<u8>> {
    let seal = s.seal.as_ref()?;
    Some(seal.seal_as(&label(location), token.0.as_bytes()))
}

/// Finished or cancelled: the key goes. What came in stays, and so does the record of it.
pub fn finish(c: &Connection, now: i64) -> rusqlite::Result<()> {
    forget_consents(c)?;
    c.execute(
        "UPDATE moves SET state = 'finished', secret_sealed = NULL, problem = NULL, round = round + 1,
           updated_at = ?1",
        [now],
    )?;
    Ok(())
}

/// Whether an appointment that came is still to end, and wasn't rescheduled here.
pub fn appointments_left(c: &Connection, now: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM moved m JOIN bookings b ON b.id = m.new_id
         WHERE m.kind = 'booking' AND m.made = 1 AND b.cancelled_at IS NULL AND b.end_at > ?1)",
        [now],
        |r| r.get(0),
    )
}

/// The names of the live workflows that look at every contact each day.
pub fn dailies(c: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut ids: Vec<i64> = engine::live_dailies(c)?.into_iter().map(|d| d.0).collect();
    ids.dedup();
    ids.into_iter()
        .map(|id| {
            c.query_row("SELECT name FROM workflows WHERE id = ?1", [id], |r| {
                r.get(0)
            })
        })
        .collect()
}

/// Until when daily workflows start nobody, if a move is running. One that has brought nothing for
/// this long is stuck and holds them no more: the old account's longest wait is a day.
pub fn holds_dailies(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT updated_at + ?1 FROM moves WHERE state = 'moving' AND updated_at + ?1 > ?2",
        params![STUCK_MS, now],
        |r| r.get(0),
    )
    .optional()
}

/// When the move next has something to do.
pub fn next_wake(c: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    let under_way = load(c)?.filter(|m| matches!(m.state.as_str(), "checking" | "moving"));
    Ok(under_way.map(|m| m.data.resume_at.unwrap_or(now).max(now)))
}

// ---- The work -------------------------------------------------------------------------------

pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let wait = match step(&s, now_ms()).await {
                Ok(Some(ms)) => ms.clamp(0, DAY_MS),
                Ok(None) => {
                    // The daily starts that waited for the move go now.
                    s.wake.notify_one();
                    DAY_MS
                }
                Err(DbError::Gone) => return,
                Err(DbError::Sql(e)) => {
                    // The message names tables, never what a contact holds.
                    eprintln!("moving in: {:?}", e.sqlite_error_code());
                    5_000
                }
            };
            if wait > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                    _ = s.moving.wake.notified() => {}
                }
            }
        }
    });
}

enum Halt {
    Db(DbError),
    Old(Trouble),
}

impl From<DbError> for Halt {
    fn from(e: DbError) -> Halt {
        Halt::Db(e)
    }
}

impl From<Trouble> for Halt {
    fn from(t: Trouble) -> Halt {
        Halt::Old(t)
    }
}

/// Does one step, if there is one: how long until the next, or none when there is none.
pub async fn step(s: &Arc<AppState>, now: i64) -> Result<Option<i64>, DbError> {
    let Some(m) = s.db.call(|c| load(c)).await? else {
        return Ok(None);
    };
    if !matches!(m.state.as_str(), "checking" | "moving") {
        return Ok(None);
    }
    if let Some(at) = m.data.resume_at.filter(|at| *at > now) {
        return Ok(Some(at - now));
    }
    let m = Arc::new(m);
    let Some(client) = open(s, &m) else {
        stop(
            s,
            &m,
            "HighWest can't read the key it kept. Paste the key again.",
        )
        .await?;
        return Ok(Some(0));
    };
    match work(s, &m, Arc::new(client), now).await {
        Ok(()) => Ok(Some(0)),
        Err(Halt::Db(e)) => Err(e),
        Err(Halt::Old(trouble)) => {
            let tries = m.data.tries + 1;
            let wait = match trouble {
                Trouble::Wait(ms) => Some((ms, 0)),
                Trouble::Temporary if tries < TRIES => {
                    Some(((5_000i64 << tries.min(7)).min(600_000), tries))
                }
                _ => None,
            };
            if let Some((ms, tries)) = wait {
                let mut data = m.data.clone();
                data.resume_at = Some(now + ms);
                data.tries = tries;
                keep(s, &m, data).await?;
                return Ok(Some(ms));
            }
            stop(s, &m, &said(&trouble)).await?;
            Ok(Some(0))
        }
    }
}

/// What a person can do about it.
fn said(t: &Trouble) -> String {
    match t {
        Trouble::BadKey(needs) => format!(
            "The old account refused the key. Check that it is copied whole, and that the permission {needs} is ticked for it."
        ),
        Trouble::NoAccess => {
            "The old account says this key isn't for this Location ID. Check that both come from the same account.".into()
        }
        Trouble::NotFound => "The old account doesn't know this Location ID. Check it.".into(),
        Trouble::Refused(status) => {
            format!("The old account refused a request (error {status}).")
        }
        _ => "The old account isn't answering.".into(),
    }
}

async fn keep(s: &AppState, m: &Move, data: Data) -> Result<(), DbError> {
    let (round, data) = (m.round, text(&data));
    s.db.call(move |c| {
        c.execute(
            "UPDATE moves SET data = ?1 WHERE round = ?2",
            params![data, round],
        )
    })
    .await?;
    Ok(())
}

async fn stop(s: &AppState, m: &Move, why: &str) -> Result<(), DbError> {
    let (round, why, now) = (m.round, why.to_owned(), now_ms());
    s.db.call(move |c| {
        c.execute(
            "UPDATE moves SET state = 'stopped', problem = ?1, updated_at = ?2 WHERE round = ?3",
            params![why, now, round],
        )
    })
    .await?;
    Ok(())
}

/// Asks the old account off the async threads.
async fn ask<T: Send + 'static>(
    client: &Arc<Client>,
    f: impl FnOnce(&Client) -> Answer<T> + Send + 'static,
) -> Answer<T> {
    let client = client.clone();
    tokio::task::spawn_blocking(move || f(&client))
        .await
        .unwrap_or(Err(Trouble::Temporary))
}

/// One step's writes and how far it got, together or not at all. Nothing is written for a move
/// that was cancelled or begun again meanwhile, and no webhook hears of it.
async fn write(
    s: &AppState,
    m: &Move,
    f: impl FnOnce(&Connection, &mut Data) -> rusqlite::Result<()> + Send + 'static,
) -> Result<(), DbError> {
    let (round, mut data) = (m.round, m.data.clone());
    s.db.call(move |c| {
        let tx = c.transaction()?;
        let on: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM moves WHERE round = ?1 AND state IN ('checking', 'moving'))",
            [round],
            |r| r.get(0),
        )?;
        if !on {
            return Ok(());
        }
        let queued = webhooks::newest(&tx)?;
        data.tries = 0;
        data.resume_at = None;
        f(&tx, &mut data)?;
        webhooks::say_nothing(&tx, queued)?;
        tx.execute(
            "UPDATE moves SET data = ?1, updated_at = ?2",
            params![text(&data), now_ms()],
        )?;
        tx.commit()
    })
    .await
}

async fn work(s: &AppState, m: &Arc<Move>, client: Arc<Client>, now: i64) -> Result<(), Halt> {
    let by = m.started_by.clone();
    let counting = m.data.consent.clone().filter(|w| w.found.is_none());
    if let (None, Some(mut consent)) = (&m.data.at, counting) {
        let paging = consent.after.clone();
        let after = paging.after.clone();
        let page = ask(&client, move |c| contacts_page(c, after)).await?;
        write(s, m, move |c, data| {
            let page = list(&page, "contacts");
            for k in page {
                note_consent(c, data, &consent, k)?;
            }
            let next = paging.next(page, "searchAfter", data.contacts);
            consent.cut = matches!(next, Next::Cut);
            if let Next::Page(next) = next {
                consent.after = next;
            } else {
                consent.found = Some(c.query_row(
                    "SELECT count(*) FROM move_consents WHERE agreed = 1",
                    [],
                    |r| r.get(0),
                )?);
                c.execute("UPDATE moves SET state = 'ready'", [])?;
            }
            data.consent = Some(consent);
            Ok(())
        })
        .await?;
        return Ok(());
    }
    let Some(at) = m.data.at.clone() else {
        let found = ask(&client, move |c| look(c, now)).await?;
        write(s, m, move |c, data| {
            *data = Data {
                last: data.last,
                ..found
            };
            c.execute("UPDATE moves SET state = 'ready'", [])?;
            Ok(())
        })
        .await?;
        return Ok(());
    };
    match at {
        At::Fields => {
            write(s, m, move |c, data| {
                write_fields(c, data, &actor(&by), now)?;
                // On the list from the start, so what is left to do shows whatever happens.
                for (id, name) in &data.workflows {
                    move_workflows_ui::expect(c, id, name, now)?;
                }
                data.at = Some(At::Contacts(Paging::default()));
                Ok(())
            })
            .await?;
        }
        At::Contacts(paging) => {
            let after = paging.after.clone();
            let page = ask(&client, move |c| contacts_page(c, after)).await?;
            write(s, m, move |c, data| {
                let mut fields = brought_fields(c, data)?;
                let page = list(&page, "contacts");
                for k in page {
                    write_contact(c, data, &mut fields, k, &by, now)?;
                }
                data.at = Some(match paging.next(page, "searchAfter", data.contacts) {
                    Next::Page(next) => At::Contacts(next),
                    end => {
                        let (read, said) = (data.count("read"), data.contacts);
                        data.miss_rest("contacts", said, read, matches!(end, Next::Cut));
                        // Every opt-out is in before the first consent is.
                        match data.consent {
                            Some(_) => At::Consents(String::new()),
                            None => At::Notes(0),
                        }
                    }
                });
                Ok(())
            })
            .await?;
        }
        At::Consents(after) => {
            write(s, m, move |c, data| {
                data.at = Some(match write_consents(c, data, &after, &by, now)? {
                    Some(last) => At::Consents(last),
                    None => At::Notes(0),
                });
                Ok(())
            })
            .await?;
        }
        At::Notes(after) => {
            let next: Option<(i64, String, i64)> = s
                .db
                .call(move |c| {
                    c.query_row(
                        "SELECT m.id, m.old_id, m.new_id FROM moved m JOIN contacts k ON k.id = m.new_id
                         WHERE m.kind = 'contact' AND m.id > ?1 ORDER BY m.id LIMIT 1",
                        [after],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                })
                .await?;
            let Some((row, old, contact)) = next else {
                write(s, m, |_, data| {
                    data.at = Some(At::Stages);
                    Ok(())
                })
                .await?;
                return Ok(());
            };
            let (notes, tasks) = ask(&client, move |c| {
                // Deleted there meanwhile: it has none.
                let of = |what: &str| match c.get(
                    &format!("/contacts/{old}/{what}"),
                    &[],
                    "contacts.readonly",
                ) {
                    Err(Trouble::NotFound) => Ok(Value::Null),
                    other => other,
                };
                Ok((of("notes")?, of("tasks")?))
            })
            .await?;
            write(s, m, move |c, data| {
                write_notes(c, data, contact, list(&notes, "notes"), now)?;
                write_tasks(c, data, contact, list(&tasks, "tasks"), &by, now)?;
                data.at = Some(At::Notes(row));
                Ok(())
            })
            .await?;
        }
        At::Stages => {
            write(s, m, move |c, data| {
                write_stages(c, data, &actor(&by), now)?;
                data.deals_of = 0;
                data.read_before = data.count("deals read");
                data.at = Some(match data.chosen().first() {
                    Some(_) => At::Deals(Paging::default()),
                    None => messages(false),
                });
                Ok(())
            })
            .await?;
        }
        At::Deals(paging) => {
            let chosen = m.data.chosen();
            let pipeline = chosen.get(m.data.deals_of).cloned().unwrap_or_default();
            let after = paging.after.clone();
            let from = pipeline.clone();
            let page = ask(&client, move |c| {
                let mut body = deals_in(c, &pipeline, DEALS_PAGE);
                if let Some(after) = after {
                    body["searchAfter"] = after;
                }
                c.search(Search::Deals, &body)
            })
            .await?;
            write(s, m, move |c, data| {
                let page = list(&page, "opportunities");
                for d in page {
                    write_deal(c, data, &from, d, &by, now)?;
                }
                data.add("deals read", page.len() as i64);
                let this = data.pipelines.iter().find(|p| p.id == from);
                let said = this.map_or(0, |p| p.deals);
                data.at = Some(match paging.next(page, "sort", said) {
                    Next::Page(next) => At::Deals(next),
                    end => {
                        let read = data.count("deals read") - data.read_before;
                        data.miss_rest("opportunities", said, read, matches!(end, Next::Cut));
                        data.deals_of += 1;
                        data.read_before = data.count("deals read");
                        if data.deals_of < data.chosen().len() {
                            At::Deals(Paging::default())
                        } else {
                            messages(false)
                        }
                    }
                });
                Ok(())
            })
            .await?;
        }
        At::Messages {
            email,
            before,
            read,
        } => {
            let since = m.data.began - HISTORY_DAYS * DAY_MS;
            let (page, more) =
                ask(&client, move |c| read_messages(c, email, since, before)).await?;
            let oldest = page.iter().filter_map(|v| ms(&v["dateAdded"])).min();
            let scanned = page.len() as i64;
            let mut unread = 0;
            let found = if email {
                unread = page.iter().filter(|v| email_ids(v).is_empty()).count();
                let new =
                    s.db.call(move |c| {
                        let mut new = Vec::new();
                        for v in &page {
                            for id in email_ids(v) {
                                if !was_moved(c, "message", &id)? && !new.contains(&id) {
                                    new.push(id);
                                }
                            }
                        }
                        Ok(new)
                    })
                    .await?;
                let asked = new.len();
                let found = ask(&client, move |c| read_emails(c, &new)).await?;
                unread += asked - found.len();
                found
            } else {
                page
            };
            write(s, m, move |c, data| {
                for _ in 0..unread {
                    data.miss("Emails the old account wouldn't give", "");
                }
                for v in &found {
                    write_message(c, data, v, email, &by, now)?;
                }
                let read = read + scanned;
                let most = if email { MOST_EMAILS } else { MOST_TEXTS };
                data.at = Some(match oldest {
                    Some(oldest) if more && read < most => At::Messages {
                        email,
                        before: Some(oldest),
                        read,
                    },
                    _ if email => At::Appointments(0),
                    _ => messages(true),
                });
                Ok(())
            })
            .await?;
        }
        At::Appointments(n) => {
            let Some(cal) = m.data.calendars.get(n).cloned() else {
                write(s, m, |_, data| {
                    data.at = Some(At::Workflows(0));
                    Ok(())
                })
                .await?;
                return Ok(());
            };
            let id = cal.id.clone();
            let events = ask(&client, move |c| events_of(c, &id, now)).await?;
            write(s, m, move |c, data| {
                write_appointments(c, data, &cal, list(&events, "events"), &by, now)?;
                data.at = Some(At::Appointments(n + 1));
                Ok(())
            })
            .await?;
        }
        // Last, so that each finds its stages, fields and calendars here.
        At::Workflows(n) => {
            let next = m.data.workflows.get(n).cloned();
            let Some((id, name)) = next.filter(|_| !m.data.workflows_off) else {
                write(s, m, move |c, data| {
                    data.last = Some(data.began);
                    c.execute("UPDATE moves SET state = 'done'", [])?;
                    let detail = format!("{} contacts added", data.count("contacts"));
                    db::activity(
                        c,
                        &actor(&by),
                        "moved in an old account",
                        "settings",
                        &detail,
                        now,
                    )
                })
                .await?;
                return Ok(());
            };
            let old = id.clone();
            let here =
                s.db.call(move |c| move_workflows_ui::has_come(c, &old))
                    .await?;
            let old = id.clone();
            let found = if here {
                None
            } else {
                match ask(&client, move |c| c.workflow(&old)).await {
                    Ok(found) => Some(found),
                    Err(Trouble::WorkflowsNotEnabled) => {
                        write(s, m, |_, data| {
                            data.workflows_off = true;
                            Ok(())
                        })
                        .await?;
                        return Ok(());
                    }
                    Err(Trouble::NotFound | Trouble::NoAccess | Trouble::Refused(_)) => {
                        Some(Value::Null)
                    }
                    // One that keeps failing doesn't hold the others back.
                    Err(Trouble::Temporary) if m.data.tries >= WORKFLOW_TRIES => Some(Value::Null),
                    Err(e) => return Err(e.into()),
                }
            };
            write(s, m, move |c, data| {
                if let Some(found) = found {
                    write_workflow(c, data, found, &id, &name, &by, now)?;
                }
                data.at = Some(At::Workflows(n + 1));
                Ok(())
            })
            .await?;
        }
    }
    Ok(())
}

/// An import's actor: `db::event` starts no workflow for one, and the weekly numbers leave it out.
fn actor(by: &str) -> String {
    format!("import:{by}")
}

fn messages(email: bool) -> At {
    At::Messages {
        email,
        before: None,
        read: 0,
    }
}

// ---- Reading the old account ------------------------------------------------------------------

fn list<'a>(v: &'a Value, name: &str) -> &'a [Value] {
    v[name].as_array().map_or(&[], Vec::as_slice)
}

fn words<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or("")
}

fn id_of(v: &Value) -> Option<&str> {
    v["id"].as_str().filter(|id| plain_id(id))
}

fn short(s: &str, most: usize) -> String {
    clean(&s.chars().take(most * 2).collect::<String>())
        .chars()
        .take(most)
        .collect()
}

/// A moment, written as the reference's ISO text or as milliseconds.
fn ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n).filter(|n| *n > 0);
    }
    let s = v.as_str()?;
    let at: jiff::Timestamp = s.parse().ok()?;
    Some(at.as_millisecond()).filter(|n| *n > 0)
}

fn iso(at: i64) -> String {
    jiff::Timestamp::from_millisecond(at)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

fn deals_in(c: &Client, pipeline: &str, limit: i64) -> Value {
    json!({
        "locationId": c.location, "limit": limit,
        "filters": [{ "field": "pipeline_id", "operator": "eq", "value": pipeline }],
        "sort": [{ "field": "date_added", "direction": "asc" }],
    })
}

fn events_of(c: &Client, calendar: &str, now: i64) -> Answer<Value> {
    let to = (now + AHEAD_DAYS * DAY_MS).to_string();
    c.get(
        "/calendars/events",
        &[
            ("locationId", &c.location),
            ("calendarId", calendar),
            ("startTime", &now.to_string()),
            ("endTime", &to),
        ],
        "calendars/events.readonly",
    )
}

fn contacts_page(c: &Client, after: Option<Value>) -> Answer<Value> {
    let mut body = json!({
        "locationId": c.location, "pageLimit": CONTACTS_PAGE,
        "sort": [{ "field": "dateAdded", "direction": "asc" }],
    });
    if let Some(after) = after {
        body["searchAfter"] = after;
    }
    c.search(Search::Contacts, &body)
}

/// Whether an appointment is still to come and still on.
fn coming(e: &Value, now: i64) -> bool {
    !matches!(
        words(e, "appointmentStatus").to_lowercase().as_str(),
        "cancelled" | "canceled" | "noshow" | "no_show" | "invalid" | "completed" | "showed"
    ) && e["deleted"] != true
        && ms(&e["startTime"]).is_some_and(|at| at > now)
}

fn export(c: &Client, email: bool, limit: i64, more: &[(&str, &str)]) -> Answer<Value> {
    let limit = limit.to_string();
    let mut query = vec![
        ("locationId", c.location.as_str()),
        ("channel", if email { "Email" } else { "SMS" }),
        ("limit", &limit),
        ("sortBy", "createdAt"),
        ("sortOrder", "desc"),
    ];
    query.extend_from_slice(more);
    c.get(
        "/conversations/messages/export",
        &query,
        "conversations/message.readonly",
    )
}

/// What the old account has, without writing anything. It asks for one of everything, so a missing
/// permission shows here and not halfway through.
fn look(c: &Client, now: i64) -> Answer<Data> {
    let here = [("locationId", c.location.as_str())];
    let place = c.get(
        &format!("/locations/{}", c.location),
        &[],
        "locations.readonly",
    )?;
    let place = &place["location"];
    let mut data = Data {
        name: short(words(place, "name"), 80),
        ..Default::default()
    };
    let company = words(place, "companyId");
    for page in 0..20 {
        let skip = (page * 100).to_string();
        let found = c.get(
            "/users/search",
            &[
                ("companyId", company),
                ("locationId", &c.location),
                ("skip", &skip),
                ("limit", "100"),
            ],
            "users.readonly",
        )?;
        let users = list(&found, "users");
        for u in users {
            let Some(id) = id_of(u) else { continue };
            let name = match words(u, "name") {
                "" => format!("{} {}", words(u, "firstName"), words(u, "lastName")),
                name => name.to_owned(),
            };
            data.people.insert(
                id.to_owned(),
                Person {
                    name: short(&name, 80),
                    email: short(words(u, "email"), 200).to_lowercase(),
                },
            );
        }
        if users.len() < 100 {
            break;
        }
    }
    let found = c.get(
        &format!("/locations/{}/customFields", c.location),
        &[("model", "contact")],
        "locations/customFields.readonly",
    )?;
    for f in list(&found, "customFields").iter().take(500) {
        let Some(id) = id_of(f) else { continue };
        let (kind, options) = kind_of(f);
        data.fields.push(OldField {
            id: id.to_owned(),
            key: short(words(f, "fieldKey"), 100),
            name: short(words(f, "name"), fields::NAME_MAX),
            kind: kind.map(str::to_owned),
            options,
        });
    }
    let total = |filters: Value| {
        c.search(
            Search::Contacts,
            &json!({ "locationId": c.location, "pageLimit": 1, "filters": filters }),
        )
        .map(|v| v["total"].as_i64().unwrap_or(0))
    };
    data.contacts = total(json!([]))?;
    data.do_not_contact = match total(json!([{ "field": "dnd", "operator": "eq", "value": true }]))
    {
        // Only a number for the preview: the marks themselves are read on every contact.
        Err(Trouble::Refused(_)) => 0,
        other => other?,
    };
    // Notes and tasks have the contacts' permission, so nothing more needs asking for.
    let found = c.get("/opportunities/pipelines", &here, "opportunities.readonly")?;
    for p in list(&found, "pipelines").iter().take(50) {
        let Some(id) = id_of(p) else { continue };
        let mut stages: Vec<&Value> = list(p, "stages").iter().collect();
        stages.sort_by_key(|s| s["position"].as_i64().unwrap_or(0));
        let deals = c.search(Search::Deals, &deals_in(c, id, 1))?;
        data.pipelines.push(Pipeline {
            id: id.to_owned(),
            name: short(words(p, "name"), 80),
            deals: deals["total"].as_i64().unwrap_or(0),
            stages: stages
                .into_iter()
                .filter_map(|s| Some((id_of(s)?.to_owned(), short(words(s, "name"), 60))))
                .collect(),
        });
    }
    let since = iso(now - HISTORY_DAYS * DAY_MS);
    for email in [false, true] {
        let found = export(c, email, 10, &[("startDate", &since)])?;
        let n = found["total"].as_i64().unwrap_or(0);
        if email {
            data.emails = n.min(MOST_EMAILS);
        } else {
            data.texts = n.min(MOST_TEXTS);
        }
    }
    let found = c.get("/calendars/", &here, "calendars.readonly")?;
    for k in list(&found, "calendars").iter().take(200) {
        let Some(id) = id_of(k) else { continue };
        let events = events_of(c, id, now)?;
        let length = k["slotDuration"].as_i64().unwrap_or(30);
        let hours = words(k, "slotDurationUnit") == "hours";
        data.calendars.push(Calendar {
            id: id.to_owned(),
            name: short(words(k, "name"), 100),
            minutes: length
                .saturating_mul(if hours { 60 } else { 1 })
                .clamp(5, 480),
            coming: list(&events, "events")
                .iter()
                .filter(|e| coming(e, now))
                .count() as i64,
        });
    }
    for page in 0..20 {
        let skip = (page * 50).to_string();
        let found = c.get(
            "/forms/",
            &[
                ("locationId", c.location.as_str()),
                ("skip", &skip),
                ("limit", "50"),
            ],
            "forms.readonly",
        )?;
        let forms = list(&found, "forms");
        let named = |f: &Value| Some((id_of(f)?.to_owned(), short(words(f, "name"), 100)));
        data.forms.extend(forms.iter().filter_map(named));
        if forms.len() < 50 {
            break;
        }
    }
    match c.workflows() {
        Ok(all) => {
            for w in all.iter().take(MOST_WORKFLOWS) {
                let Some(id) = id_of(w) else { continue };
                let name = match short(words(w, "name"), 100) {
                    name if name.is_empty() => "Workflow with no name".into(),
                    name => name,
                };
                data.workflows.push((id.to_owned(), name));
            }
            // The names may be read where the workflows themselves may not.
            if let Some((id, _)) = data.workflows.first() {
                data.workflows_off = c.workflow(id) == Err(Trouble::WorkflowsNotEnabled);
            }
        }
        // Its contacts can still come.
        Err(
            Trouble::WorkflowsNotEnabled
            | Trouble::NoAccess
            | Trouble::NotFound
            | Trouble::Refused(_),
        ) => data.workflows_off = true,
        Err(e) => return Err(e),
    }
    Ok(data)
}

/// What a custom field there is here, with a choice's options one a line.
fn kind_of(f: &Value) -> (Option<&'static str>, String) {
    let options: Vec<String> = list(f, "picklistOptions")
        .iter()
        .filter_map(|o| Some(short(o.as_str()?, fields::SHORT)))
        .filter(|o| !o.is_empty())
        .collect();
    let kind = match words(f, "dataType") {
        // One that takes any answer, or offers nothing readable, can't be a list here.
        "SINGLE_OPTIONS" | "RADIO"
            if f["isAllowedCustomOption"] != true
                && (1..=fields::OPTIONS_MAX).contains(&options.len()) =>
        {
            "choice"
        }
        "NUMERICAL" | "FLOAT" | "MONETORY" => "number",
        "DATE" => "date",
        "LARGE_TEXT" | "RICH_TEXT" | "TEXTBOX_LIST" | "CHECKBOX" | "MULTIPLE_OPTIONS" => "long",
        "FILE_UPLOAD" | "SIGNATURE" | "USER" => return (None, String::new()),
        _ => "text",
    };
    (Some(kind), options.join("\n"))
}

/// One page of messages back from `before`, and whether there may be more. The account's own
/// place in the list lasts two minutes, so the page after this one is asked for by its time.
fn read_messages(
    c: &Client,
    email: bool,
    since: i64,
    before: Option<i64>,
) -> Answer<(Vec<Value>, bool)> {
    let limit = if email { EMAILS_PAGE } else { TEXTS_PAGE };
    let since = iso(since);
    // Past the moment itself: others may share it, and one read twice is only kept once.
    let until = iso(before.unwrap_or(0) + 1);
    let mut all = Vec::new();
    let mut cursor = String::new();
    // More than a page may share one moment: go on by the account's own place until time moves.
    for _ in 0..100 {
        let mut more = vec![("startDate", since.as_str())];
        if before.is_some() {
            more.push(("endDate", &until));
        }
        if !cursor.is_empty() {
            more.push(("cursor", &cursor));
        }
        let mut page = export(c, email, limit, &more)?;
        let next = words(&page, "nextCursor").to_owned();
        if let Some(Value::Array(found)) = page.get_mut("messages").map(Value::take) {
            all.extend(found);
        }
        let oldest = all.iter().filter_map(|v| ms(&v["dateAdded"])).min();
        if next.is_empty() || all.is_empty() {
            return Ok((all, false));
        }
        if before.is_none() || oldest < before {
            return Ok((all, oldest.is_some()));
        }
        cursor = next;
    }
    Ok((all, false))
}

/// The emails in one line of the export: a thread has several.
fn email_ids(v: &Value) -> Vec<String> {
    list(&v["meta"]["email"], "messageIds")
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| plain_id(id))
        .map(str::to_owned)
        .collect()
}

fn read_emails(c: &Client, ids: &[String]) -> Answer<Vec<Value>> {
    let mut all = Vec::new();
    for id in ids {
        match c.get(
            &format!("/conversations/messages/email/{id}"),
            &[],
            "conversations/message.readonly",
        ) {
            Ok(mut v) => {
                let mut one = match v.get_mut("emailMessage") {
                    Some(one) => one.take(),
                    None => v,
                };
                one["id"] = id.as_str().into();
                all.push(one);
            }
            Err(Trouble::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(all)
}

/// HTML as plain words: tags dropped, what they part put on lines of its own.
fn plain(html: &str) -> String {
    let looks = html.contains("</") || html.contains("<br") || html.contains("/>");
    if !looks {
        return html.to_owned();
    }
    let mut out = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let tag = &rest[open..];
        let name: String = tag[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '!' | '-'))
            .take(12)
            .collect::<String>()
            .to_ascii_lowercase();
        if name.is_empty() {
            // Not a tag, as in "a < b".
            out.push('<');
            rest = &tag[1..];
            continue;
        }
        // What is inside these is not for reading.
        let past = match name.as_str() {
            "style" => after(tag, "</style"),
            "script" => after(tag, "</script"),
            "head" => after(tag, "</head"),
            "title" => after(tag, "</title"),
            n if n.starts_with("!--") => tag.find("-->").map(|i| &tag[i + 2..]),
            _ => Some(tag),
        };
        if matches!(
            name.as_str(),
            "br" | "br/" | "/p" | "/div" | "/tr" | "/li" | "/h1" | "/h2" | "/h3" | "/h4" | "/table"
        ) {
            out.push('\n');
        }
        rest = past
            .and_then(|t| t.find('>').map(|i| &t[i + 1..]))
            .unwrap_or("");
    }
    out.push_str(rest);
    let out = entities(&out);
    let mut lines: Vec<&str> = Vec::new();
    for line in out.lines().map(str::trim) {
        if !line.is_empty() || lines.last().is_some_and(|l| !l.is_empty()) {
            lines.push(line);
        }
    }
    lines.join("\n").trim().to_owned()
}

/// `tag` from the first `end`, whatever its case.
fn after<'a>(tag: &'a str, end: &str) -> Option<&'a str> {
    let at = tag
        .as_bytes()
        .windows(end.len())
        .position(|w| w.eq_ignore_ascii_case(end.as_bytes()))?;
    Some(&tag[at..])
}

fn entities(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(10).position(|b| b == b';');
        let found = end.and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "rsquo" => '’',
                "lsquo" => '‘',
                "ldquo" => '“',
                "rdquo" => '”',
                "ndash" => '–',
                "mdash" => '—',
                "hellip" => '…',
                n => {
                    let n = n.strip_prefix('#')?;
                    let code = match n.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end + 1))
        });
        match found {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Every do-not-contact mark on a contact there. A mark that can't be read counts as opted out, and
/// one for a way of writing HighWest hasn't got stops both it has.
fn stops(k: &Value) -> Channels {
    let both = Channels {
        email: true,
        text: true,
    };
    let mut out = Channels::default();
    let unset =
        |v: &Value| matches!(v, Value::Null | Value::Bool(false)) || v == "" || v == "false";
    if !unset(&k["dnd"]) {
        out.add(both);
    }
    for (name, all) in [("dndSettings", false), ("inboundDndSettings", true)] {
        match &k[name] {
            Value::Object(marks) => {
                for (channel, mark) in marks {
                    let status = mark.get("status").unwrap_or(mark);
                    let off = status
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("inactive"));
                    if off || unset(mark) {
                        continue;
                    }
                    out.add(match channel.to_ascii_lowercase().as_str() {
                        "email" if !all => Channels {
                            email: true,
                            text: false,
                        },
                        "sms" | "rcs" | "whatsapp" | "call" if !all => Channels {
                            email: false,
                            text: true,
                        },
                        _ => both,
                    });
                }
            }
            v if unset(v) => {}
            _ => out.add(both),
        }
    }
    out
}

/// A custom field's value as words `Field::read` can take.
fn field_words(v: &Value, kind: &str) -> String {
    match v {
        // The day of an ISO moment, however long ago.
        Value::String(s) if kind == "date" => match s.split_at_checked(10) {
            Some((day, rest)) if rest.starts_with('T') => day.to_owned(),
            _ => s.clone(),
        },
        Value::Number(_) if kind == "date" => ms(v)
            .map(|at| iso(at).chars().take(10).collect())
            .unwrap_or_default(),
        Value::String(s) => plain(s),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
        Value::Array(all) => {
            let each: Vec<String> = all.iter().map(|v| field_words(v, kind)).collect();
            each.join(", ")
        }
        Value::Object(all) => {
            let each: Vec<String> = all.values().map(|v| field_words(v, kind)).collect();
            each.join("\n")
        }
        Value::Null => String::new(),
    }
}

// ---- Writing here -----------------------------------------------------------------------------

fn was_moved(c: &Connection, kind: &str, old: &str) -> rusqlite::Result<bool> {
    c.prepare_cached("SELECT EXISTS (SELECT 1 FROM moved WHERE kind = ?1 AND old_id = ?2)")?
        .query_row([kind, old], |r| r.get(0))
}

/// What a record of the old account is here: none if it never came, `Some(None)` if it has gone.
fn new_id(c: &Connection, kind: &str, old: &str) -> rusqlite::Result<Option<Option<i64>>> {
    c.prepare_cached("SELECT new_id FROM moved WHERE kind = ?1 AND old_id = ?2")?
        .query_row([kind, old], |r| r.get(0))
        .optional()
}

fn mark(c: &Connection, kind: &str, old: &str, new: i64, made: bool) -> rusqlite::Result<()> {
    c.prepare_cached("INSERT INTO moved (kind, old_id, new_id, made) VALUES (?1, ?2, ?3, ?4)")?
        .execute(params![kind, old, new, made])?;
    Ok(())
}

/// The contact here an old contact's id stands for.
fn contact_here(c: &Connection, old: &Value) -> rusqlite::Result<Option<i64>> {
    Ok(match old.as_str() {
        Some(old) => new_id(c, "contact", old)?.flatten(),
        None => None,
    })
}

/// The team member here with the email of whoever had it there.
fn owner(c: &Connection, data: &mut Data, user: &Value) -> rusqlite::Result<Option<String>> {
    if user.as_str().unwrap_or("").is_empty() {
        return Ok(None);
    }
    let person = data.person(user).cloned();
    if let Some(p) = &person
        && db::is_staff(c, &p.email)?
    {
        return Ok(Some(p.email.clone()));
    }
    let who = person.map_or("Someone no longer there".into(), |p| {
        format!("{} {}", p.name, p.email)
    });
    data.miss(NO_OWNER, &who);
    Ok(None)
}

const NO_OWNER: &str = "Contacts, opportunities and tasks that came with no owner, because whoever had them isn't on the team here with the same email";

fn write_fields(c: &Connection, data: &mut Data, by: &str, now: i64) -> rusqlite::Result<()> {
    for f in std::mem::take(&mut data.fields) {
        data.fields.push(f.clone());
        // The field may have been archived here since: then its values stay behind with it.
        if f.name.is_empty() || was_moved(c, "field", &f.id)? {
            continue;
        }
        let Some(kind) = &f.kind else {
            data.miss(
                "Custom fields for files, signatures or users don't come",
                &f.name,
            );
            continue;
        };
        if ie::says_stop(&f.name, None).any() {
            data.miss(
                "Custom fields that say who opted out are recorded as opt-outs, not kept as fields",
                &f.name,
            );
            continue;
        }
        if let Some(held) = fields::named(&fields::active(c)?, &f.name) {
            mark(c, "field", &f.id, held.id, false)?;
            continue;
        }
        match fields::create(c, &f.name, kind, &f.options, by, now)? {
            Ok(new) => {
                mark(c, "field", &f.id, new.id, true)?;
                data.add("fields", 1);
            }
            Err(why) => data.miss(&format!("Custom fields not added: {why}"), &f.name),
        }
    }
    Ok(())
}

/// By their id there, the custom fields here.
fn brought_fields(c: &Connection, data: &Data) -> rusqlite::Result<HashMap<String, Field>> {
    let active = fields::active(c)?;
    let mut out = HashMap::new();
    for f in &data.fields {
        if let Some(Some(id)) = new_id(c, "field", &f.id)?
            && let Some(field) = active.iter().find(|a| a.id == id)
        {
            out.insert(f.id.clone(), field.clone());
        }
    }
    for (old, ..) in OWN {
        if let Some(Some(id)) = new_id(c, "field", old)?
            && let Some(field) = active.iter().find(|a| a.id == id)
        {
            out.insert(old.to_owned(), field.clone());
        }
    }
    Ok(out)
}

/// What a contact there has a place of its own for, and here a custom field, made when the first
/// contact needs it. No id of the old account has a colon.
const OWN: [(&str, &str, &str); 4] = [
    ("own:address", "Address", "text"),
    ("own:website", "Website", "text"),
    ("own:birthday", "Birthday", "date"),
    ("own:other", "Other contact details", "long"),
];

/// A contact's own details there, in the order of `OWN`.
fn own_details(k: &Value) -> [String; 4] {
    let join = |all: &[&str], by: &str| {
        let all = all.iter().map(|v| clean(v)).filter(|v| !v.is_empty());
        all.collect::<Vec<_>>().join(by)
    };
    let region = join(&[words(k, "state"), words(k, "postalCode")], " ");
    let place = [
        words(k, "address"),
        words(k, "city"),
        &region,
        words(k, "country"),
    ];
    let mut other: Vec<String> = Vec::new();
    for (all, one, label) in [
        ("additionalEmails", "email", "Email"),
        ("additionalPhones", "phone", "Phone"),
    ] {
        for v in list(k, all) {
            let v = clean(v.as_str().unwrap_or(words(v, one)));
            let line = format!("{label}: {v}");
            if !v.is_empty() && !v.eq_ignore_ascii_case(words(k, one)) && !other.contains(&line) {
                other.push(line);
            }
        }
    }
    [
        // A country alone, which the old account fills in by itself, is no address.
        if place[..3].iter().all(|v| clean(v).is_empty()) {
            String::new()
        } else {
            join(&place, ", ")
        },
        clean(words(k, "website")),
        field_words(&k["dateOfBirth"], "date"),
        other.join("\n"),
    ]
}

/// The custom field here for one of `OWN`, made if there is none.
fn own_field(
    c: &Connection,
    data: &mut Data,
    fields: &mut HashMap<String, Field>,
    (old, name, kind): (&str, &str, &str),
    by: &str,
    now: i64,
) -> rusqlite::Result<Option<Field>> {
    if let Some(field) = fields.get(old) {
        return Ok(Some(field.clone()));
    }
    // Archived here since, or refused already.
    if was_moved(c, "field", old)? || data.unmade.iter().any(|o| o == old) {
        return Ok(None);
    }
    let held = fields::named(&fields::active(c)?, name).cloned();
    let made = held.is_none();
    let field = match held {
        Some(field) => field,
        None => match fields::create(c, name, kind, "", &actor(by), now)? {
            Ok(field) => field,
            Err(why) => {
                data.miss(&format!("Custom fields not added: {why}"), name);
                data.unmade.push(old.to_owned());
                return Ok(None);
            }
        },
    };
    mark(c, "field", old, field.id, made)?;
    data.add("fields", made.into());
    fields.insert(old.to_owned(), field.clone());
    Ok(Some(field))
}

/// Every opt-out a contact there has: its marks, its tags and its custom fields.
fn all_stops(data: &Data, k: &Value, tags: &[String]) -> Channels {
    let mut out = stops(k);
    for tag in tags {
        out.add(ie::says_stop(tag, None));
    }
    for v in list(k, "customFields") {
        let old = data.fields.iter().find(|f| v["id"] == f.id.as_str());
        if let Some(f) = old {
            out.add(ie::says_stop(
                &f.name,
                Some(&field_words(&v["value"], "text")),
            ));
        }
    }
    out
}

fn tags_of(k: &Value) -> Vec<String> {
    list(k, "tags")
        .iter()
        .filter_map(|t| Some(clean(t.as_str()?)))
        .collect()
}

/// Keeps what one contact there says about texts, for its number. As in a file, one other answer
/// for the same number means nobody agreed.
fn note_consent(c: &Connection, data: &Data, consent: &Consent, k: &Value) -> rusqlite::Result<()> {
    let (Some(old), Some(phone)) = (id_of(k), read_phone(words(k, "phone"))) else {
        return Ok(());
    };
    let tags = tags_of(k);
    let out = all_stops(data, k, &tags).text;
    let said = consent.agreed(k, &tags);
    if said.is_none() && !out {
        return Ok(());
    }
    let agreed = said == Some(true) && !out && can_agree(c, k, old, &phone)?;
    c.prepare_cached(
        "INSERT INTO move_consents (phone, old_contact, agreed) VALUES (?1, ?2, ?3)
         ON CONFLICT (phone) DO UPDATE SET agreed = min(agreed, excluded.agreed)",
    )?
    .execute(params![phone, old, agreed])?;
    Ok(())
}

/// Whether the contact this one is or becomes here may have consent recorded for the number, by
/// the rules a file's rows go by.
fn can_agree(c: &Connection, k: &Value, old: &str, phone: &str) -> rusqlite::Result<bool> {
    let held: Vec<i64> = match new_id(c, "contact", old)? {
        Some(Some(id)) => vec![id],
        Some(None) => return Ok(false),
        None => c
            .prepare_cached("SELECT id FROM contacts WHERE phone = ?1 OR email = ?2")?
            .query_map(params![phone, read_email(words(k, "email"))], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?,
    };
    match held[..] {
        [] => ie::may_consent(c, None, phone),
        [id] => match db::contact(c, id)? {
            Some(k) if k.archived_at.is_none() && k.phone.as_deref().is_none_or(|p| p == phone) => {
                ie::may_consent(c, Some(&k), phone)
            }
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

/// Records some of the consents after this number, and the last of them, or none at the end.
fn write_consents(
    c: &Connection,
    data: &mut Data,
    after: &str,
    by: &str,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    let some: Vec<(String, String)> = c
        .prepare_cached(
            "SELECT phone, old_contact FROM move_consents WHERE agreed = 1 AND phone > ?1
             ORDER BY phone LIMIT ?2",
        )?
        .query_map(params![after, CONSENTS_PAGE], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some(consent) = data.consent.clone().filter(|_| !some.is_empty()) else {
        forget_consents(c)?;
        return Ok(None);
    };
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    let note = format!(
        "Moved in by {by}, {}: {} in the old account",
        time::moment_label(now, &zone),
        consent.source(data)
    );
    for (phone, old) in &some {
        let Some(id) = new_id(c, "contact", old)?.flatten() else {
            continue;
        };
        let Some(k) = db::contact(c, id)?.filter(|k| k.archived_at.is_none()) else {
            continue;
        };
        if k.phone.as_ref() == Some(phone) && ie::may_consent(c, Some(&k), phone)? {
            db::set_consent(c, id, true, &note, &actor(by), now)?;
            data.add("consents", 1);
        }
    }
    Ok(some.into_iter().next_back().map(|s| s.0))
}

/// The old account's names by its ids, for what a workflow's definition points at. What came here
/// goes by the name it has here now.
fn old_names(c: &Connection, data: &Data) -> rusqlite::Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    let pairs = data.forms.iter().chain(&data.workflows);
    out.extend(pairs.cloned());
    for (id, p) in &data.people {
        let who = if p.email.is_empty() {
            &p.name
        } else {
            &p.email
        };
        out.insert(id.clone(), who.clone());
    }
    let brought = brought_fields(c, data)?;
    for f in &data.fields {
        let name = brought.get(&f.id).map_or(&f.name, |b| &b.name);
        // In a message it goes by its key, with or without what comes before the dot.
        let short = f.key.strip_prefix("contact.").unwrap_or(&f.key);
        for old in [f.id.as_str(), &f.key, short] {
            if !old.is_empty() {
                out.insert(old.to_owned(), name.clone());
            }
        }
    }
    for cal in &data.calendars {
        let here = match new_id(c, "calendar", &cal.id)?.flatten() {
            Some(id) => calendar::booking_types(c)?.into_iter().find(|t| t.id == id),
            None => None,
        };
        out.insert(
            cal.id.clone(),
            here.map_or(cal.name.clone(), |t| t.fields.name),
        );
    }
    let pipelines = db::pipelines(c)?;
    for p in &data.pipelines {
        let landed = data.landed.get(&p.id);
        let now = landed.and_then(|id| pipelines.iter().find(|had| had.0 == *id));
        out.insert(p.id.clone(), now.map_or(&p.name, |had| &had.1).clone());
        let chosen = data.chosen().contains(&p.id);
        for (id, name) in &p.stages {
            let here = match new_id(c, "stage", id)?.flatten() {
                Some(id) => db::stage(c, id)?,
                None => None,
            };
            // Another pipeline's stage is never the one of the same name here.
            let name = match here {
                Some(s) => s.label,
                None if chosen && pipelines.len() == 1 => name.clone(),
                _ => format!("{}: {name}", p.name),
            };
            out.insert(id.clone(), name);
        }
    }
    Ok(out)
}

/// One workflow as a draft that is off. One that can't be read stays on the list as not moved.
fn write_workflow(
    c: &Connection,
    data: &mut Data,
    mut found: Value,
    id: &str,
    name: &str,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    if !found["definition"].is_object() {
        data.miss(
            "Workflows the old account wouldn't give. They are on the list as not moved",
            name,
        );
        return Ok(());
    }
    found["workflowId"] = id.into();
    if words(&found["definition"], "name").trim().is_empty() {
        found["definition"]["name"] = name.into();
    }
    let names = old_names(c, data)?;
    match move_workflows_ui::bring(c, &found, names, &format!("person:{by}"), now)? {
        move_workflows_ui::Brought::Yes { again, .. } => data.add("workflows", (!again).into()),
        move_workflows_ui::Brought::No(why) => {
            data.miss(&format!("Workflows not moved: {why}"), name);
        }
    }
    Ok(())
}

fn write_contact(
    c: &Connection,
    data: &mut Data,
    fields: &mut HashMap<String, Field>,
    k: &Value,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    data.add("read", 1);
    let form = ContactForm {
        first_name: short(words(k, "firstName"), 200),
        last_name: short(words(k, "lastName"), 200),
        email: words(k, "email").chars().take(400).collect(),
        phone: words(k, "phone").chars().take(400).collect(),
        company: short(
            [words(k, "companyName"), words(k, "businessName")]
                .into_iter()
                .find(|v| !v.is_empty())
                .unwrap_or(""),
            200,
        ),
        owner_email: String::new(),
    };
    let who = [
        format!("{} {}", form.first_name, form.last_name).trim(),
        &form.email,
        &form.phone,
    ]
    .into_iter()
    .find(|v| !v.is_empty())
    .unwrap_or("A contact with no name")
    .to_owned();

    let tags = tags_of(k);
    let out = all_stops(data, k, &tags);
    // Counted before the button was pressed, but no longer said there.
    if let Some(consent) = &data.consent
        && let Some(old) = id_of(k)
        && consent.agreed(k, &tags) != Some(true)
    {
        c.prepare_cached("UPDATE move_consents SET agreed = 0 WHERE old_contact = ?1")?
            .execute([old])?;
    }
    // Recorded last, so each is on its contact's timeline, and whatever becomes of the rest.
    let mut addresses: Vec<(&str, String)> = Vec::new();
    let more = |all: &str, one: &str| -> Vec<String> {
        let each = list(k, all).iter();
        each.map(|v| v.as_str().unwrap_or(words(v, one)).to_owned())
            .chain([words(k, one).to_owned()])
            .collect()
    };
    if out.email {
        let all = more("additionalEmails", "email");
        addresses.extend(all.iter().filter_map(|v| Some(("email", read_email(v)?))));
    }
    if out.text {
        let all = more("additionalPhones", "phone");
        addresses.extend(all.iter().filter_map(|v| Some(("text", read_phone(v)?))));
    }
    bring_contact(c, data, fields, k, (form, tags, out), &who, by, now)?;
    for (channel, address) in addresses {
        let new = inbox::import_opt_out(c, channel, &address, &actor(by), now)?;
        data.add("opt-outs", new.into());
    }
    Ok(())
}

fn read_email(v: &str) -> Option<String> {
    let v = clean(v).to_lowercase();
    (web::valid_email(&v) && v.chars().count() <= 200).then_some(v)
}

fn read_phone(v: &str) -> Option<String> {
    web::typed_phone(v).ok().flatten()
}

#[allow(clippy::too_many_arguments)]
fn bring_contact(
    c: &Connection,
    data: &mut Data,
    fields: &mut HashMap<String, Field>,
    k: &Value,
    (mut form, tags, out): (ContactForm, Vec<String>, Channels),
    who: &str,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(old) = id_of(k) else {
        data.miss("Contacts whose record can't be read", who);
        return Ok(());
    };
    let known = new_id(c, "contact", old)?;
    let held = match known {
        Some(Some(id)) => db::contact(c, id)?,
        _ => None,
    };
    if known.is_some() && held.is_none() {
        data.miss("Contacts you deleted here stay deleted", who);
        return Ok(());
    }
    let unchanged = held.is_some()
        && data
            .last
            .is_some_and(|last| ms(&k["dateUpdated"]).is_some_and(|at| at < last));
    if unchanged {
        // Only the opt-outs, for the addresses the contact has here now.
        let nothing = OldContact {
            contact: NewContact {
                first_name: String::new(),
                last_name: String::new(),
                email: None,
                phone: None,
                company: String::new(),
            },
            tags: Vec::new(),
            fields: Vec::new(),
            owner: None,
            out,
        };
        let (_, outs) = ie::bring_in(c, nothing, held.as_ref(), by, now)?;
        data.add("opt-outs", outs as i64);
        return Ok(());
    }

    if !form.email.trim().is_empty() && read_email(&form.email).is_none() {
        data.miss(
            "Contacts that came without their email, which isn't a whole address",
            who,
        );
        form.email.clear();
    }
    if !form.phone.trim().is_empty() && read_phone(&form.phone).is_none() {
        data.miss(
            "Contacts that came without their phone, which isn't a whole number",
            who,
        );
        form.phone.clear();
    }
    let contact = match web::validate(&form) {
        Ok((contact, _)) => contact,
        Err(_) => {
            data.miss("Contacts with no name, email or phone", who);
            return Ok(());
        }
    };
    let mut kept = Vec::new();
    for v in list(k, "customFields") {
        let Some(field) = v["id"].as_str().and_then(|id| fields.get(id)) else {
            continue;
        };
        // Two fields there may be one here: the first with something in it stands.
        if kept.iter().any(|(f, _): &(Field, String)| f.id == field.id) {
            continue;
        }
        match field.read(&field_words(&v["value"], &field.kind)) {
            Ok(v) if v.is_empty() => {}
            Ok(v) => kept.push((field.clone(), v)),
            Err(_) => data.miss(
                "Values that don't fit their custom field here",
                &format!("{who}: {}", field.name),
            ),
        }
    }
    for (own, value) in OWN.into_iter().zip(own_details(k)) {
        if value.is_empty() {
            continue;
        }
        let Some(field) = own_field(c, data, fields, own, by, now)? else {
            continue;
        };
        let taken = kept.iter().any(|(f, _): &(Field, String)| f.id == field.id);
        match field.read(&value) {
            Ok(v) if !taken => kept.push((field, v)),
            _ => data.miss(
                "Values that don't fit their custom field here",
                &format!("{who}: {}", field.name),
            ),
        }
    }
    for tag in &tags {
        if web::split_tags(tag).any(|t| t.is_err()) {
            data.miss("Tags over 50 characters", tag);
        }
    }
    let added_at = ms(&k["dateAdded"]).filter(|at| *at <= now);
    let owner = owner(c, data, &k["assignedTo"])?;
    let row = OldContact {
        contact,
        tags,
        fields: kept,
        owner,
        out,
    };
    let (brought, outs) = ie::bring_in(c, row, held.as_ref(), by, now)?;
    data.add("opt-outs", outs as i64);
    match brought {
        Brought::Added(id) => {
            mark(c, "contact", old, id, true)?;
            data.add("contacts", 1);
            if let Some(at) = added_at {
                c.execute(
                    "UPDATE contacts SET created_at = ?1 WHERE id = ?2",
                    [at, id],
                )?;
            }
        }
        Brought::Matched(id) => {
            if known.is_none() {
                mark(c, "contact", old, id, false)?;
                data.add("matched", 1);
            }
        }
        Brought::Skipped(why) => data.miss(&format!("Contacts skipped: {why}"), who),
    }
    Ok(())
}

fn write_notes(
    c: &Connection,
    data: &mut Data,
    contact: i64,
    notes: &[Value],
    now: i64,
) -> rusqlite::Result<()> {
    for n in notes {
        let Some(old) = id_of(n) else { continue };
        if was_moved(c, "note", old)? {
            continue;
        }
        let body = match words(n, "bodyText") {
            "" => plain(words(n, "body")),
            text => text.to_owned(),
        };
        let title = clean(words(n, "title"));
        let whole = clean_note(&format!("{title}\n{body}"));
        if whole.is_empty() {
            continue;
        }
        let kept: String = whole.chars().take(NOTE_MAX).collect();
        if kept.len() < whole.len() {
            data.miss("Notes cut at 10,000 characters", "");
        }
        let at = ms(&n["dateAdded"]).filter(|at| *at <= now).unwrap_or(now);
        c.prepare_cached(
            "INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![contact, kept, data.author(&n["userId"]), at])?;
        mark(c, "note", old, c.last_insert_rowid(), true)?;
        data.add("notes", 1);
    }
    Ok(())
}

fn write_tasks(
    c: &Connection,
    data: &mut Data,
    contact: i64,
    tasks: &[Value],
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    for t in tasks {
        let Some(old) = id_of(t) else { continue };
        if t["completed"] == true || was_moved(c, "task", old)? {
            continue;
        }
        let title = match short(words(t, "title"), 200) {
            title if title.is_empty() => "Task".into(),
            title => title,
        };
        let body = clean_note(&plain(words(t, "body")));
        let task = NewTask {
            title,
            due_date: ms(&t["dueDate"])
                .and_then(|at| time::date_at_ms(at, &zone).ok())
                .map(time::date_string),
            owner_email: owner(c, data, &t["assignedTo"])?,
            body: body.chars().take(db::TASK_BODY).collect(),
        };
        if let db::TaskWrite::Yes(id) = db::add_contact_task(c, contact, &task, &actor(by), now)? {
            mark(c, "task", old, id, true)?;
            data.add("tasks", 1);
        }
    }
    Ok(())
}

/// Where an old pipeline goes: where its stages went before, else the pipeline of its name, else
/// a new one. Two old pipelines of one name don't share.
fn pipeline_for(
    c: &Connection,
    data: &mut Data,
    p: &Pipeline,
    by: &str,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    for (old, _) in &p.stages {
        if let Some(Some(id)) = new_id(c, "stage", old)?
            && let Some(stage) = db::stage(c, id)?
        {
            return Ok(Some(stage.pipeline_id));
        }
    }
    // Room for a number after it.
    let base: String = match p.name.trim() {
        "" => "Pipeline".into(),
        name => name.chars().take(56).collect::<String>().trim().to_owned(),
    };
    let here = db::pipelines(c)?;
    let mut name = base.clone();
    for n in 2.. {
        match here
            .iter()
            .find(|had| had.1.to_lowercase() == name.to_lowercase())
        {
            None => break,
            Some(had) if !data.landed.values().any(|id| *id == had.0) => return Ok(Some(had.0)),
            Some(_) => name = format!("{base} {n}"),
        }
    }
    Ok(match stages::add_pipeline(c, &name, by, now)? {
        Ok(id) => {
            data.add("pipelines", 1);
            Some(id)
        }
        Err(why) => {
            data.miss(&format!("Pipelines not added: {why}"), &name);
            None
        }
    })
}

/// Each ticked pipeline's stages, after the ones its pipeline here has, each once by its name.
fn write_stages(c: &Connection, data: &mut Data, by: &str, now: i64) -> rusqlite::Result<()> {
    let chosen = data.chosen();
    let mut all = data.pipelines.clone();
    all.retain(|p| chosen.contains(&p.id));
    data.landed.clear();
    for p in all {
        let Some(pipeline) = pipeline_for(c, data, &p, by, now)? else {
            continue;
        };
        data.landed.insert(p.id, pipeline);
        for (old, name) in p.stages {
            let here = |c: &Connection| -> rusqlite::Result<Option<i64>> {
                let name = name.to_lowercase();
                let all = db::stage_list(c)?;
                Ok(all
                    .iter()
                    .find(|s| s.pipeline_id == pipeline && s.name.to_lowercase() == name)
                    .map(|s| s.id))
            };
            if let Some(Some(id)) = new_id(c, "stage", &old)? {
                if db::stage(c, id)?.is_some() {
                    continue;
                }
                // Removed here since.
                c.execute(
                    "DELETE FROM moved WHERE kind = 'stage' AND old_id = ?1",
                    [&old],
                )?;
            }
            let mut id = here(c)?;
            let made = id.is_none();
            if made {
                if let Err(why) = stages::create(c, pipeline, &name, by, now)? {
                    data.miss(&format!("Stages not added: {why}"), &name);
                    continue;
                }
                data.add("stages", 1);
                id = here(c)?;
            }
            if let Some(id) = id {
                mark(c, "stage", &old, id, made)?;
            }
        }
        if !db::stage_list(c)?
            .iter()
            .any(|s| s.pipeline_id == pipeline && s.kind == "open")
            && let Err(why) = stages::create(c, pipeline, "New", by, now)?
        {
            data.miss(&format!("Stages not added: {why}"), "New");
        }
    }
    Ok(())
}

fn write_deal(
    c: &Connection,
    data: &mut Data,
    from: &str,
    d: &Value,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(old) = id_of(d) else { return Ok(()) };
    if was_moved(c, "deal", old)? {
        return Ok(());
    }
    let title = match short(words(d, "name"), 200) {
        title if title.is_empty() => "Opportunity".into(),
        title => title,
    };
    let Some(contact) = contact_here(c, &d["contactId"])? else {
        data.miss("Opportunities whose contact isn't here", &title);
        return Ok(());
    };
    let status = words(d, "status").to_lowercase();
    let kind = match status.as_str() {
        "won" => Some("won"),
        "lost" | "abandoned" => Some("lost"),
        _ => None,
    };
    let stage = match kind {
        Some(kind) => {
            // A move begun before several pipelines could come used the first one.
            let pipeline = match data.landed.get(from) {
                Some(id) => Some(*id),
                None if data.chosen.is_empty() => db::pipelines(c)?.first().map(|p| p.0),
                None => None,
            };
            db::stage_list(c)?
                .into_iter()
                .find(|s| Some(s.pipeline_id) == pipeline && s.kind == kind)
        }
        None => match new_id(c, "stage", words(d, "pipelineStageId"))?.flatten() {
            Some(id) => db::stage(c, id)?,
            None => None,
        },
    };
    let Some(stage) = stage else {
        data.miss("Opportunities whose stage couldn't be added", &title);
        return Ok(());
    };
    let value = d["monetaryValue"].as_f64().unwrap_or(0.0);
    if !(0.0..1e12).contains(&value) {
        data.miss(
            "Opportunities that came with no value, because it is below zero or too large",
            &title,
        );
    }
    let new = db::NewDeal {
        contact_id: contact,
        title: title.clone(),
        value_cents: if (0.0..1e12).contains(&value) {
            (value * 100.0).round() as i64
        } else {
            0
        },
        // The old account doesn't say which currency an amount is in; this is a new deal's here.
        currency: "USD".into(),
        stage_id: stage.id,
        owner_email: owner(c, data, &d["assignedTo"])?,
    };
    let actor = actor(by);
    let db::DealWrite::Yes(id) = db::add_deal_in(c, &new, &Origin::of(&actor), now)? else {
        return Ok(());
    };
    let past = |v: &Value| ms(v).filter(|at| *at <= now);
    let created = past(&d["createdAt"]).unwrap_or(now);
    let updated = past(&d["updatedAt"]).unwrap_or(created);
    let closed = past(&d["lastStatusChangeAt"]).unwrap_or(updated);
    c.execute(
        "UPDATE deals SET created_at = ?1, updated_at = ?2,
           closed_at = CASE WHEN closed_at IS NOT NULL THEN ?3 END WHERE id = ?4",
        params![created, updated, closed, id],
    )?;
    mark(c, "deal", old, id, true)?;
    data.add("deals", 1);
    Ok(())
}

fn write_message(
    c: &Connection,
    data: &mut Data,
    v: &Value,
    email: bool,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(old) = id_of(v) else { return Ok(()) };
    if was_moved(c, "message", old)? {
        return Ok(());
    }
    let Some(contact) = contact_here(c, &v["contactId"])? else {
        data.miss("Messages whose contact isn't here", "");
        return Ok(());
    };
    let Some(at) = ms(&v["dateAdded"]).filter(|at| *at <= now) else {
        data.miss("Messages with no time", "");
        return Ok(());
    };
    let Some(k) = db::contact(c, contact)? else {
        return Ok(());
    };
    let inbound = words(v, "direction") == "inbound";
    let channel = if email { "email" } else { "text" };
    let status = words(v, "status").to_lowercase();
    let theirs = if email { &k.email } else { &k.phone };
    if status == "opt_out"
        && let Some(address) = theirs
    {
        let new = inbox::import_opt_out(c, channel, address, &actor(by), now)?;
        data.add("opt-outs", new.into());
    }
    if !inbound
        && matches!(
            status.as_str(),
            "failed"
                | "undelivered"
                | "pending"
                | "scheduled"
                | "queued"
                | "submitted"
                | "ai-review-pending"
                | "opt_out"
        )
    {
        data.miss("Messages the old account never got through", "");
        return Ok(());
    }
    let mut body = clean_note(&plain(words(v, "body")));
    if body.chars().count() > BODY_MAX {
        body = body.chars().take(BODY_MAX).collect();
        data.miss("Messages cut at 20,000 characters", "");
    }
    if !list(v, "attachments").is_empty() {
        data.miss("Files sent with messages stay in the old account", "");
        body = format!("{body}\n\n(Came with a file, still in the old account.)");
    }
    let body = body.trim();
    let first = |v: &Value| -> String {
        let one = v.as_str().or_else(|| v[0].as_str()).unwrap_or("");
        short(one, 320)
    };
    let mut from = first(&v["from"]);
    if inbound && from.is_empty() {
        from = theirs.clone().unwrap_or_default();
    }
    // Discarded with the mark `moved` is history: shown in the conversation, and nothing more
    // (migration 0075). Checked, because "Sender not confirmed" is about mail that reached here.
    c.prepare_cached(
        "INSERT INTO messages (contact_id, channel, direction, from_addr, to_addr, subject, body, state,
           author, created_at, handled_at, sender_checked, moved)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'discarded', ?8, ?9, ?9, 1, 1)",
    )?
    .execute(params![
        contact,
        channel,
        if inbound { "in" } else { "out" },
        from,
        first(&v["to"]),
        short(words(v, "subject"), 500),
        body,
        (!inbound).then(|| data.author(&v["userId"])),
        at,
    ])?;
    mark(c, "message", old, c.last_insert_rowid(), true)?;
    data.add(if email { "emails" } else { "texts" }, 1);
    Ok(())
}

fn write_appointments(
    c: &Connection,
    data: &mut Data,
    cal: &Calendar,
    events: &[Value],
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let zone = db::setting(c, "time_zone")?.unwrap_or_else(|| time::UNCHOSEN_ZONE.into());
    for e in events {
        let Some(old) = id_of(e) else { continue };
        let Some(start) = ms(&e["startTime"]) else {
            data.miss(
                "Appointments whose time can't be read",
                &short(words(e, "title"), 60),
            );
            continue;
        };
        let when = time::moment_label(start, &zone);
        let on = coming(e, now);
        if let Some(Some(id)) = new_id(c, "booking", old)? {
            let here = calendar::entry(c, id)?.filter(|b| !b.cancelled && b.start > now);
            if here.is_some_and(|b| !on || b.start != start) {
                data.miss(
                    "Appointments changed in the old account since they came. Change these in the calendar here",
                    &format!("{}, {when}", cal.name),
                );
            }
            continue;
        }
        if !on || was_moved(c, "booking", old)? {
            continue;
        }
        let Some(contact) = contact_here(c, &e["contactId"])? else {
            let who = short(words(e, "title"), 60);
            data.miss(
                "Appointments whose contact isn't here",
                &format!("{who}, {when}"),
            );
            continue;
        };
        let k = db::contact(c, contact)?;
        let who = k.map_or(String::new(), |k| {
            [format!("{} {}", k.first_name, k.last_name)
                .trim()
                .to_owned()]
            .into_iter()
            .chain(k.email)
            .chain(k.phone)
            .find(|v| !v.is_empty())
            .unwrap_or_default()
        });
        let end = ms(&e["endTime"])
            .filter(|end| *end > start && end - start <= DAY_MS)
            .unwrap_or(start + cal.minutes * 60_000);
        let person = match data.person(&e["assignedUserId"]) {
            Some(p) if db::is_staff(c, &p.email)? => p.email.clone(),
            _ => {
                data.miss(
                    "Appointments put in your calendar, because whoever had them isn't on the team here",
                    &format!("{who}, {when}"),
                );
                by.to_owned()
            }
        };
        let Some(type_id) = booking_type(c, data, cal, &person, by, now)? else {
            data.miss(
                "Appointments whose calendar couldn't be added",
                &format!("{who}, {when}"),
            );
            continue;
        };
        let note = clean_note(&plain(words(e, "notes")));
        let made = c.execute(
            "INSERT INTO bookings (kind, type_id, person_email, contact_id, start_at, end_at, gap_minutes,
               source, created_at, updated_at, assigned_at, note)
             VALUES ('booking', ?1, ?2, ?3, ?4, ?5, 0, 'staff', ?6, ?6, ?6, ?7)",
            params![type_id, person, contact, start, end, now, short(&note, 200)],
        );
        match made {
            Ok(_) => {
                mark(c, "booking", old, c.last_insert_rowid(), true)?;
                data.add("appointments", 1);
            }
            Err(e) if e.to_string().contains("booking overlaps") => data.miss(
                "Appointments at a time their person already has something in the calendar here",
                &format!("{who}, {when}"),
            ),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The booking type an old calendar is here: the one it became, one of its name, or a new one that
/// is off, so nobody can book on it until the owner has looked at it.
fn booking_type(
    c: &Connection,
    data: &mut Data,
    cal: &Calendar,
    person: &str,
    by: &str,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    if let Some(id) = new_id(c, "calendar", &cal.id)? {
        return Ok(id);
    }
    let name = match cal.name.as_str() {
        "" => "Appointment",
        name => name,
    };
    let lower = name.to_lowercase();
    let held = calendar::booking_types(c)?
        .into_iter()
        .find(|t| t.fields.name.to_lowercase() == lower);
    if let Some(t) = held {
        mark(c, "calendar", &cal.id, t.id, false)?;
        return Ok(Some(t.id));
    }
    let new = calendar::TypeFields {
        name: name.to_owned(),
        minutes: cal.minutes,
        gap_minutes: 0,
        notice_minutes: 0,
        days_ahead: 60,
        details: String::new(),
        place: String::new(),
        enabled: false,
        people: vec![person.to_owned()],
        take_turns: false,
    };
    let Ok(id) = calendar::save_type(c, None, &new, &actor(by), now)? else {
        return Ok(None);
    };
    mark(c, "calendar", &cal.id, id, true)?;
    data.add("booking types", 1);
    Ok(Some(id))
}
