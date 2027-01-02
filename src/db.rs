use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, copy};
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use tokio::sync::oneshot;

pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_contacts.sql"),
    include_str!("../migrations/0002_contacts_complete.sql"),
    include_str!("../migrations/0003_pipeline.sql"),
    include_str!("../migrations/0004_tasks.sql"),
    include_str!("../migrations/0005_task_due_dates.sql"),
    include_str!("../migrations/0006_workflows.sql"),
    include_str!("../migrations/0007_run_metrics.sql"),
    include_str!("../migrations/0008_forms_inbox.sql"),
    include_str!("../migrations/0009_email.sql"),
    include_str!("../migrations/0010_sending.sql"),
    include_str!("../migrations/0011_texts.sql"),
    include_str!("../migrations/0012_agents.sql"),
    include_str!("../migrations/0013_calendar.sql"),
    include_str!("../migrations/0014_conversations.sql"),
    include_str!("../migrations/0015_webhooks.sql"),
    include_str!("../migrations/0016_review_carryovers.sql"),
    include_str!("../migrations/0017_conversation_filters.sql"),
    include_str!("../migrations/0018_conversation_reply.sql"),
    include_str!("../migrations/0019_webhook_events.sql"),
    include_str!("../migrations/0020_owner_decisions.sql"),
    include_str!("../migrations/0022_api_keys.sql"),
    include_str!("../migrations/0023_cx.sql"),
    include_str!("../migrations/0025_api_idempotency.sql"),
    include_str!("../migrations/0026_run_took.sql"),
    include_str!("../migrations/0028_public_booking.sql"),
    include_str!("../migrations/0031_cx_threads.sql"),
    include_str!("../migrations/0034_event_waits.sql"),
    include_str!("../migrations/0035_cx_booking.sql"),
    include_str!("../migrations/0036_web_requests.sql"),
    include_str!("../migrations/0037_booking_emails.sql"),
    include_str!("../migrations/0038_cx_auto.sql"),
    include_str!("../migrations/0041_cx_no_auto.sql"),
    include_str!("../migrations/0042_webhook_trigger.sql"),
    include_str!("../migrations/0043_google.sql"),
    include_str!("../migrations/0044_ai_reply.sql"),
    include_str!("../migrations/0045_leftovers.sql"),
    include_str!("../migrations/0046_webhook_unsigned.sql"),
    include_str!("../migrations/0047_auto_reply.sql"),
    include_str!("../migrations/0048_sender_name.sql"),
    include_str!("../migrations/0049_failed_runs.sql"),
    include_str!("../migrations/0050_key_agent.sql"),
    include_str!("../migrations/0051_daily_fires.sql"),
    include_str!("../migrations/0052_review_requests.sql"),
    include_str!("../migrations/0053_agent_activity.sql"),
    include_str!("../migrations/0054_take_turns.sql"),
    include_str!("../migrations/0055_oauth.sql"),
    include_str!("../migrations/0056_missed_calls.sql"),
    include_str!("../migrations/0057_built_in_sign_in.sql"),
    include_str!("../migrations/0058_ai_receptionist.sql"),
    include_str!("../migrations/0059_workflows_send.sql"),
    include_str!("../migrations/0060_custom_fields.sql"),
    include_str!("../migrations/0061_team_alerts.sql"),
    include_str!("../migrations/0062_task_description.sql"),
    include_str!("../migrations/0063_visit_tokens.sql"),
    include_str!("../migrations/0064_designed_emails.sql"),
    include_str!("../migrations/0065_contact_numbers.sql"),
    include_str!("../migrations/0066_workflow_controls.sql"),
    include_str!("../migrations/0067_daily_batches.sql"),
    include_str!("../migrations/0068_unread_posts.sql"),
    include_str!("../migrations/0069_group_messages.sql"),
    include_str!("../migrations/0070_photos.sql"),
    include_str!("../migrations/0071_phone_notifications.sql"),
    include_str!("../migrations/0074_clients.sql"),
    include_str!("../migrations/0075_move_in.sql"),
    include_str!("../migrations/0076_workflow_moves.sql"),
    include_str!("../migrations/0077_more_notifications.sql"),
    include_str!("../migrations/0079_pipelines.sql"),
    include_str!("../migrations/0080_contact_lists.sql"),
];

type MigrationHook = fn(&Connection) -> rusqlite::Result<()>;

/// Data changes that SQL alone cannot express, keyed by the exact migration text.
const MIGRATION_HOOKS: &[(&str, MigrationHook)] = &[
    (
        include_str!("../migrations/0005_task_due_dates.sql"),
        migrate_task_due_dates,
    ),
    (
        include_str!("../migrations/0065_contact_numbers.sql"),
        migrate_tags,
    ),
];

#[derive(Debug)]
pub enum DbError {
    Sql(rusqlite::Error),
    Gone,
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError::Sql(e)
    }
}

type Work = Box<dyn FnOnce(&mut Connection) + Send>;

enum Job {
    Run(Work),
    Close(oneshot::Sender<()>),
}

/// The only connection, owned by one thread; handlers send it work and wait.
#[derive(Clone)]
pub struct Db(mpsc::Sender<Job>);

impl Db {
    pub fn start(conn: Connection) -> Db {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("db".into())
            .spawn(move || {
                let mut conn = conn;
                while let Ok(job) = rx.recv() {
                    match job {
                        // A panic drops the answer channel, so the caller sees Gone; the thread lives on.
                        Job::Run(f) => {
                            drop(catch_unwind(AssertUnwindSafe(|| f(&mut conn))));
                            // A workflow test makes the connection read-only while it reads; if lifting
                            // that ever failed, every later save and send would fail with it.
                            let _ = conn.pragma_update(None, "query_only", false);
                        }
                        Job::Close(done) => {
                            let _ =
                                conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                            let _ = conn.close();
                            let _ = done.send(());
                            return;
                        }
                    }
                }
            })
            .expect("start db thread");
        Db(tx)
    }

    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, DbError> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(Job::Run(Box::new(move |c| {
                let _ = tx.send(f(c));
            })))
            .map_err(|_| DbError::Gone)?;
        Ok(rx.await.map_err(|_| DbError::Gone)??)
    }

    /// Checkpoint and close; later calls answer Gone.
    pub async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self.0.send(Job::Close(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

fn open_inner(path: &Path, try_wal: bool) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    // EXCLUSIVE before WAL: SQLite then keeps the WAL index in its own memory and never
    // creates the -shm file, which the encrypted FUSE mount cannot share between processes.
    c.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |_| Ok(()))?;
    let mode: String = if try_wal {
        c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?
    } else {
        // Test hook: put the file in a non-WAL mode as a stand-in for a VFS where WAL fails.
        c.query_row("PRAGMA journal_mode=PERSIST", [], |r| r.get(0))?
    };
    if !mode.eq_ignore_ascii_case("wal") {
        c.query_row("PRAGMA journal_mode=DELETE", [], |_| Ok(()))?;
    }
    c.execute_batch("PRAGMA foreign_keys=ON;")?;
    // SQLite's sort files and undo journals grow with the data, and in the image /tmp is memory.
    // Where the folder cannot be used, SQLite looks for another one itself.
    if let Some(dir) = path.parent() {
        let _ = c.pragma_update(None, "temp_store_directory", dir.to_string_lossy());
    }
    Ok(c)
}

/// Opens the database with the pragma order the encrypted-mount test checks.
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    open_inner(path, true)
}

/// Reads each old instant in the business zone in force when H4 wrote it. That recovers
/// the exact calendar date the person typed; changing the zone later cannot move it.
fn migrate_task_due_dates(c: &Connection) -> rusqlite::Result<()> {
    let zone = setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into());
    let mut st = c.prepare("SELECT id, due_at FROM tasks WHERE due_at IS NOT NULL")?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, due_at) in rows {
        let date =
            crate::time::date_at_ms(due_at, &zone).map_err(|_| rusqlite::Error::InvalidQuery)?;
        c.execute(
            "UPDATE tasks SET due_date = ?1 WHERE id = ?2",
            params![crate::time::date_string(date), id],
        )?;
    }
    c.execute_batch(
        "DROP INDEX tasks_open_due;
         DROP INDEX tasks_contact;
         DROP INDEX tasks_deal;
         ALTER TABLE tasks DROP COLUMN due_at;
         CREATE INDEX tasks_open_due ON tasks (due_date, id) WHERE done_at IS NULL AND due_date IS NOT NULL;
         CREATE INDEX tasks_contact ON tasks (contact_id, done_at, due_date, id);
         CREATE INDEX tasks_deal ON tasks (deal_id, done_at, due_date, id);",
    )
}

/// Workflows look tags up by `web::tag_name`, so a tag kept in an older spelling would no longer
/// be found: "does not have" would hold for someone who has it. Starts nothing.
fn migrate_tags(c: &Connection) -> rusqlite::Result<()> {
    for old in tags_in_use(c)? {
        let new = crate::web::tag_name(&old);
        if new != old && !new.is_empty() {
            // Replaced, not refused: the contact may have both spellings.
            c.execute(
                "UPDATE OR REPLACE contact_tags SET tag = ?1 WHERE tag = ?2",
                [new, old],
            )?;
        }
    }
    Ok(())
}

fn copy_path(db: &Path, version: usize) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(format!(".pre-{version}"));
    p.into()
}

/// The version a copy was made at: bytes 60 to 63 of its header. None when there is no copy.
fn copy_version(copy: &Path) -> Option<usize> {
    let mut head = [0; 64];
    File::open(copy).ok()?.read_exact(&mut head).ok()?;
    Some(u32::from_be_bytes([head[60], head[61], head[62], head[63]]) as usize)
}

/// Copies the database beside itself, a piece at a time and each on the disk before the next, so
/// that a slow disk never leaves the whole of it waiting in memory (`VACUUM INTO` syncs once, at
/// the end). It gets its name only when whole.
fn keep_copy(c: &Connection, db: &Path, to: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let busy: i64 = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err("the database is in use".into());
    }
    let part = to.with_extension("part");
    let _ = std::fs::remove_file(&part);
    // Never closed: closing any handle on the file drops this process's locks on it, SQLite's too.
    let from = ManuallyDrop::new(File::open(db)?);
    let whole = (|| {
        let mut out = File::create(&part)?;
        while copy(&mut (&*from).take(4 << 20), &mut out)? > 0 {
            out.sync_data()?;
        }
        out.sync_all()?;
        std::fs::rename(&part, to)
    })();
    if whole.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    if let Some(dir) = to.parent().and_then(|d| File::open(d).ok()) {
        let _ = dir.sync_all();
    }
    Ok(whole?)
}

fn migration_one(c: &mut Connection, sql: &str, version: i64) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    tx.execute_batch(sql)?;
    // A rebuild done with foreign keys off must leave every reference whole, or nothing changes.
    let broken: i64 = tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
        r.get(0)
    })?;
    if broken > 0 {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY),
            Some(format!(
                "migration {version} left {broken} broken references"
            )),
        ));
    }
    if let Some((_, hook)) = MIGRATION_HOOKS
        .iter()
        .find(|(migration, _)| migration == &sql)
    {
        hook(&tx)?;
    }
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()
}

/// Runs pending migrations in order, one transaction each, version in `user_version`.
/// A database newer than this binary is left alone: migrations stay additive for one version.
pub fn migrate(c: &mut Connection, db: &Path, migrations: &[&str]) -> rusqlite::Result<()> {
    let have = c
        .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?
        .max(0) as usize;
    if have >= migrations.len() {
        // A good start with nothing to do: copies from earlier upgrades are no longer needed.
        for v in 1..=migrations.len() {
            let _ = std::fs::remove_file(copy_path(db, v));
        }
        let _ = std::fs::remove_file(copy_path(db, 0).with_extension("part"));
        return Ok(());
    }
    if have > 0 {
        let copy = copy_path(db, migrations.len());
        // An upgrade that was cut short goes on from where it was, and its copy, from before its
        // first step, is the one that can undo it. Version 0 is half a copy from an older release.
        // shortcut: one left by an upgrade to this same version, cut short and then given up, is
        // taken for it too; name copies by both versions if that ever happens.
        if !copy_version(&copy).is_some_and(|v| (1..have).contains(&v)) {
            eprintln!("upgrade: copying the database");
            let _ = std::fs::remove_file(&copy);
            // shortcut: no free-space check against the plan's disk limit; a failed copy (disk full) is removed and the upgrade goes on.
            if let Err(e) = keep_copy(c, db, &copy) {
                eprintln!("upgrade: going on without a copy: {e}");
            }
        }
    }
    for (i, sql) in migrations.iter().enumerate().skip(have) {
        if have > 0 {
            eprintln!("upgrade: step {} of {}", i + 1, migrations.len());
        }
        // A table rebuild cannot toggle foreign keys inside its own transaction. The pragma in
        // its text is the marker; it is applied outside, and always put back before the result.
        let keys_off = sql.contains("PRAGMA foreign_keys=OFF");
        if keys_off {
            c.pragma_update(None, "foreign_keys", false)?;
        }
        let result = migration_one(c, sql, i as i64 + 1);
        if keys_off {
            c.pragma_update(None, "foreign_keys", true)?;
        }
        result?;
    }
    Ok(())
}

/// A unit of work that holds together alone or inside a larger one: a savepoint, rolled back
/// unless committed.
pub(crate) struct Unit<'a> {
    c: &'a Connection,
    done: bool,
}

pub(crate) fn unit(c: &Connection) -> rusqlite::Result<Unit<'_>> {
    c.execute_batch("SAVEPOINT unit")?;
    Ok(Unit { c, done: false })
}

impl Unit<'_> {
    pub(crate) fn commit(mut self) -> rusqlite::Result<()> {
        self.c.execute_batch("RELEASE unit")?;
        self.done = true;
        Ok(())
    }
}

impl std::ops::Deref for Unit<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.c
    }
}

impl Drop for Unit<'_> {
    fn drop(&mut self) {
        if !self.done {
            // Nothing to do if this fails: SQLite has then already rolled the work back.
            let _ = self.c.execute_batch("ROLLBACK TO unit; RELEASE unit");
        }
    }
}

/// How long past its expiry (seconds) a statement's jti is still remembered, so a clock that
/// jumps ahead and then back cannot bring a used statement to life.
const JTI_KEPT: i64 = 24 * 3_600;

/// Records an agent or platform statement's jti; false when it was seen before.
pub fn remember_statement(c: &Connection, jti: &str, exp: i64, now: i64) -> rusqlite::Result<bool> {
    // shortcut: a jump of more than a day ahead and back again still forgets; a statement lives
    // two minutes at most, so the table holds about one day of calls.
    c.execute(
        "DELETE FROM seen_statements WHERE exp < ?1",
        [now - JTI_KEPT],
    )?;
    Ok(c.execute(
        "INSERT OR IGNORE INTO seen_statements (jti, exp) VALUES (?1, ?2)",
        params![jti, exp],
    )? == 1)
}

/// Remembers a person for owner pickers. Roles are never stored here.
/// Someone not seen for this long has most likely been removed: the app is never told.
const UNSEEN: i64 = 90 * 86_400_000;

pub fn touch_staff(c: &Connection, email: &str, name: &str, now: i64) -> rusqlite::Result<()> {
    let back: bool = c
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM staff WHERE email = ?1 AND last_seen_at < ?2)",
        )?
        .query_row(params![email, now - UNSEEN], |r| r.get(0))?;
    let seen = c.execute(
        "INSERT INTO staff (email, name, last_seen_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(email) DO UPDATE SET name = excluded.name, last_seen_at = excluded.last_seen_at
         WHERE staff.name != excluded.name OR staff.last_seen_at < excluded.last_seen_at - 60000",
        params![email, name, now],
    )?;
    if back {
        // Their read marks were kept, so their Unread list is worked out again.
        c.execute(
            "INSERT OR IGNORE INTO conversation_readers (user_email)
             SELECT ?1 WHERE EXISTS (SELECT 1 FROM conversation_reads WHERE user_email = ?1)",
            [email],
        )?;
    }
    if seen > 0 {
        // Nobody's Unread list is kept up to date for someone unseen: it cost every message in.
        const GONE: &str = "SELECT p.user_email FROM conversation_readers p
            JOIN staff s ON s.email = p.user_email WHERE s.last_seen_at < ?1";
        for table in ["conversation_unread", "conversation_readers"] {
            c.prepare_cached(&format!("DELETE FROM {table} WHERE user_email IN ({GONE})"))?
                .execute([now - UNSEEN])?;
        }
    }
    Ok(())
}

pub struct StaffRow {
    pub email: String,
    pub name: String,
}

/// The name an agent connection showed on its latest call, kept for "<agent> for <person>".
pub fn touch_agent(c: &Connection, id: &str, name: &str, now: i64) -> rusqlite::Result<()> {
    // The agent names itself (an OAuth client name): no direction marks or line breaks, bounded.
    let name: String = crate::web::clean(name).chars().take(60).collect();
    let name = if name.trim().is_empty() {
        "An agent".to_owned()
    } else {
        name.trim().to_owned()
    };
    c.execute(
        "INSERT INTO agents (id, name, seen_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, seen_at = excluded.seen_at
         WHERE agents.name != excluded.name OR agents.seen_at < excluded.seen_at - 60000",
        params![id, name, now],
    )?;
    Ok(())
}

/// Staff, then agents as `agent:<id>`: what `actor_label` needs to name who did something.
/// Never an owner picker's list.
pub fn names_list(c: &Connection) -> rusqlite::Result<Vec<StaffRow>> {
    let mut names = staff_list(c)?;
    let mut st = c.prepare_cached("SELECT 'agent:' || id, name FROM agents ORDER BY id")?;
    names.extend(
        st.query_map([], |r| {
            Ok(StaffRow {
                email: r.get(0)?,
                name: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(names)
}

pub fn staff_list(c: &Connection) -> rusqlite::Result<Vec<StaffRow>> {
    let mut st = c.prepare_cached("SELECT email, name FROM staff ORDER BY name, email")?;
    st.query_map([], |r| {
        Ok(StaffRow {
            email: r.get(0)?,
            name: r.get(1)?,
        })
    })?
    .collect()
}

pub fn tags_in_use(c: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut st = c.prepare_cached("SELECT DISTINCT tag FROM contact_tags ORDER BY tag")?;
    st.query_map([], |r| r.get::<_, String>(0))?.collect()
}

pub fn tag_in_use(c: &Connection, tag: &str) -> rusqlite::Result<bool> {
    c.prepare_cached("SELECT EXISTS (SELECT 1 FROM contact_tags WHERE tag = ?1)")?
        .query_row([tag], |r| r.get(0))
}

pub fn has_tag(c: &Connection, id: i64, tag: &str) -> rusqlite::Result<bool> {
    c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM contact_tags WHERE contact_id = ?1 AND tag = ?2)",
    )?
    .query_row(params![id, tag], |r| r.get(0))
}

/// Whether a contact has all of what `tag` names, and any of it. An old tag kept whole with its
/// comma and the tags it parts into count as the same, on the contact and in `tag`.
pub fn tags_held(c: &Connection, id: i64, tag: &str) -> rusqlite::Result<(bool, bool)> {
    let held: HashSet<String> = c
        .prepare_cached("SELECT tag FROM contact_tags WHERE contact_id = ?1")?
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .flat_map(|t| crate::web::tag_parts(t))
        .collect();
    let named: Vec<bool> = crate::web::tag_parts(tag)
        .map(|t| held.contains(&t))
        .collect();
    let any = named.contains(&true);
    Ok((any && !named.contains(&false), any))
}

/// What `tag` names on a contact: an old one kept whole with its comma, or each tag it parts into.
pub fn tags_to_remove(c: &Connection, id: i64, tag: &str) -> rusqlite::Result<Vec<String>> {
    Ok(if has_tag(c, id, tag)? {
        vec![tag.to_owned()]
    } else {
        crate::web::tag_parts(tag).collect()
    })
}

pub fn is_staff(c: &Connection, email: &str) -> rusqlite::Result<bool> {
    c.prepare_cached("SELECT EXISTS (SELECT 1 FROM staff WHERE email = ?1)")?
        .query_row([email], |r| r.get(0))
}

/// One page of `staff_list`, each with the number a workflow names them by, and a row more when
/// there is another page.
pub fn staff_page(
    c: &Connection,
    from: usize,
    limit: usize,
) -> rusqlite::Result<Vec<(i64, StaffRow)>> {
    let mut st = c.prepare_cached(
        "SELECT id, email, name FROM staff ORDER BY name, email LIMIT ?1 OFFSET ?2",
    )?;
    st.query_map(params![limit as i64 + 1, from as i64], |r| {
        Ok((
            r.get(0)?,
            StaffRow {
                email: r.get(1)?,
                name: r.get(2)?,
            },
        ))
    })?
    .collect()
}

/// One page of `tags_in_use`, with a tag more when there is another page.
pub fn tags_page(c: &Connection, from: usize, limit: usize) -> rusqlite::Result<Vec<String>> {
    let mut st =
        c.prepare_cached("SELECT DISTINCT tag FROM contact_tags ORDER BY tag LIMIT ?1 OFFSET ?2")?;
    st.query_map(params![limit as i64 + 1, from as i64], |r| r.get(0))?
        .collect()
}

pub struct ContactRow {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub updated_at: i64,
}

fn contact_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContactRow> {
    Ok(ContactRow {
        id: r.get(0)?,
        first_name: r.get(1)?,
        last_name: r.get(2)?,
        email: r.get(3)?,
        phone: r.get(4)?,
        company: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

pub const PAGE: usize = 50;

#[derive(Default)]
pub struct ContactFilter {
    pub from: Option<(i64, i64)>,
    pub q: String,
    pub tag: String,
    /// Empty means everyone; `__none` means unassigned; otherwise an exact staff email.
    pub owner: String,
    /// Empty means active; `archived` means only archived; `all` means both.
    pub state: String,
    /// Rows a page; 0 means PAGE.
    pub limit: usize,
    /// Only contacts changed at or after this time.
    pub since: Option<i64>,
    /// The rows just before `from` instead, nearest first: the page before it.
    pub before: bool,
    pub sort: ContactSort,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum ContactSort {
    /// Most recently changed first.
    #[default]
    Activity,
    Newest,
    Name,
}

/// The words a contact is known by, as `ContactSort::Name` orders them.
const CONTACT_NAME: &str =
    "lower(coalesce(nullif(trim(c.first_name || ' ' || c.last_name), ''), c.email, c.phone, ''))";

fn fts_query(q: &str) -> String {
    q.split_whitespace()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn phone_search_query(q: &str) -> Option<String> {
    let mut out = String::new();
    let mut digits = 0;
    for c in q.chars() {
        if c.is_ascii_digit() {
            out.push(c);
            digits += 1;
        } else if !matches!(c, '+' | ' ' | '-' | '.' | '(' | ')') {
            return None;
        }
    }
    (digits > 0).then_some(out)
}

fn like_query(q: &str) -> String {
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// One page of contacts in the filter's order; `from` is the sorted-by moment and id of the
/// previous page's last row. A name is not carried: that page starts after the contact itself.
pub fn contacts_page(c: &Connection, f: &ContactFilter) -> rusqlite::Result<Vec<ContactRow>> {
    let (at, id) = f.from.unwrap_or((i64::MAX, i64::MAX));
    let (key, largest_first) = match f.sort {
        ContactSort::Activity => ("c.updated_at", true),
        ContactSort::Newest => ("c.created_at", true),
        ContactSort::Name => (CONTACT_NAME, false),
    };
    let (after, order) = if largest_first == f.before {
        (">", "ASC")
    } else {
        ("<", "DESC")
    };
    let mut sql = String::from(
        "SELECT c.id, c.first_name, c.last_name, c.email, c.phone, c.company, c.updated_at
         FROM contacts c
         WHERE ",
    );
    let mut args = Vec::new();
    if f.sort != ContactSort::Name {
        sql.push_str(&format!("({key}, c.id) {after} (?1, ?2)"));
        args.extend([Value::Integer(at), Value::Integer(id)]);
    } else if f.from.is_some() {
        sql.push_str(&format!(
            "(NOT EXISTS (SELECT 1 FROM contacts WHERE id = ?1)
              OR ({key}, c.id) {after} (SELECT {key}, c.id FROM contacts c WHERE c.id = ?1))"
        ));
        args.push(Value::Integer(id));
    } else {
        sql.push('1');
    }
    contact_where(f, &mut sql, &mut args);
    sql.push_str(&format!(" ORDER BY {key} {order}, c.id {order} LIMIT ?"));
    let limit = if f.limit == 0 { PAGE } else { f.limit };
    args.push(Value::Integer(limit as i64 + 1));
    let mut st = c.prepare(&sql)?;
    st.query_map(params_from_iter(args), contact_row)?.collect()
}

/// Every contact the search and filters match.
pub fn count_contacts(c: &Connection, f: &ContactFilter) -> rusqlite::Result<i64> {
    let mut sql = String::from("SELECT count(*) FROM contacts c WHERE 1");
    let mut args = Vec::new();
    contact_where(f, &mut sql, &mut args);
    c.query_row(&sql, params_from_iter(args), |r| r.get(0))
}

/// When each of these contacts was added, and its tags: one query for a page of rows.
pub fn contact_extras(
    c: &Connection,
    ids: &[i64],
) -> rusqlite::Result<HashMap<i64, (i64, Vec<String>)>> {
    let mut st = c.prepare(
        "SELECT c.id, c.created_at, t.tag FROM contacts c
         LEFT JOIN contact_tags t ON t.contact_id = c.id
         WHERE c.id IN (SELECT value FROM json_each(?1))
         ORDER BY t.tag",
    )?;
    let mut rows = st.query([serde_json::json!(ids).to_string()])?;
    let mut out = HashMap::<i64, (i64, Vec<String>)>::new();
    while let Some(r) = rows.next()? {
        let entry = out.entry(r.get(0)?).or_insert((r.get(1)?, Vec::new()));
        entry.1.extend(r.get::<_, Option<String>>(2)?);
    }
    Ok(out)
}

/// Adds the list's search and filters to a query over `contacts c` that has a WHERE already.
pub(crate) fn contact_where(f: &ContactFilter, sql: &mut String, args: &mut Vec<Value>) {
    match f.state.as_str() {
        "archived" => sql.push_str(" AND c.archived_at IS NOT NULL"),
        "all" => {}
        _ => sql.push_str(" AND c.archived_at IS NULL"),
    }
    let raw_q = f.q.trim();
    let phone = phone_search_query(raw_q);
    let q = phone.as_deref().unwrap_or(raw_q);
    if !q.is_empty() {
        if q.split_whitespace().all(|term| term.chars().count() >= 3) {
            sql.push_str(" AND c.id IN (SELECT rowid FROM contacts_fts WHERE contacts_fts MATCH ?");
            sql.push(')');
            args.push(Value::Text(fts_query(q)));
        } else {
            sql.push_str(
                " AND (lower(c.first_name || ' ' || c.last_name || ' ' || coalesce(c.email, '') || ' ' || coalesce(c.phone, '') || ' ' || c.company) LIKE lower(?) ESCAPE '\\')",
            );
            args.push(Value::Text(like_query(q)));
        }
    }
    if let Some(since) = f.since {
        sql.push_str(" AND c.updated_at >= ?");
        args.push(Value::Integer(since));
    }
    if !f.tag.is_empty() {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM contact_tags ct WHERE ct.contact_id = c.id AND ct.tag = ?",
        );
        sql.push(')');
        args.push(Value::Text(f.tag.clone()));
    }
    if !f.owner.is_empty() {
        if f.owner == "__none" {
            sql.push_str(" AND c.owner_email IS NULL");
        } else {
            sql.push_str(" AND c.owner_email = ?");
            args.push(Value::Text(f.owner.clone()));
        }
    }
}

pub struct Contact {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub owner_email: Option<String>,
    pub source: String,
    pub text_consent: String,
    pub text_consent_note: Option<String>,
    /// When consent to texts was given, and the number it was given for.
    pub text_consent_at: Option<i64>,
    pub text_consent_phone: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived_at: Option<i64>,
}

pub fn contact(c: &Connection, id: i64) -> rusqlite::Result<Option<Contact>> {
    c.query_row(
        "SELECT id, first_name, last_name, email, phone, company, owner_email, source,
                text_consent, text_consent_note, created_at, updated_at, archived_at,
                text_consent_at, text_consent_phone
         FROM contacts WHERE id = ?1",
        [id],
        |r| {
            Ok(Contact {
                id: r.get(0)?,
                first_name: r.get(1)?,
                last_name: r.get(2)?,
                email: r.get(3)?,
                phone: r.get(4)?,
                company: r.get(5)?,
                owner_email: r.get(6)?,
                source: r.get(7)?,
                text_consent: r.get(8)?,
                text_consent_note: r.get(9)?,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
                archived_at: r.get(12)?,
                text_consent_at: r.get(13)?,
                text_consent_phone: r.get(14)?,
            })
        },
    )
    .optional()
}

pub struct TimelineRow {
    pub kind: String,
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub text: String,
    pub action: Option<String>,
    pub sort: i64,
}

/// What a message said before a person changed it, and who did.
pub struct Edit {
    pub by: String,
    pub subject: Option<String>,
    pub body: String,
}

pub struct ContactView {
    /// The shown messages a person changed before sending, by message id.
    pub edits: std::collections::HashMap<i64, Edit>,
    /// Staff and agents, to name who wrote each timeline row.
    pub names: Vec<StaffRow>,
    pub contact: Contact,
    /// The business's own fields and what the contact has in each.
    pub fields: Vec<(crate::fields::Field, String)>,
    pub tags: Vec<String>,
    pub deals: Vec<Deal>,
    /// Every deal the contact has, including the ones not drawn.
    pub deal_count: i64,
    /// Bookings still to come, which deleting the contact deletes too.
    pub upcoming_bookings: i64,
    pub tasks: Vec<Task>,
    /// Every task on the contact, including the ones not drawn.
    pub task_count: i64,
    /// The key after the last shown task, when more exist.
    pub task_next: Option<TaskCursor>,
    pub time_zone: String,
    pub timeline: Vec<TimelineRow>,
    /// The key after the last shown row: time, note/activity order, id.
    pub timeline_next: Option<(i64, i64, i64)>,
    pub staff: Vec<StaffRow>,
    /// Form answers as typed, newest first: form name, receipt time, answers.
    pub answers: Vec<crate::inbox::Answered>,
    /// Email can be sent: a connection exists.
    pub email_on: bool,
    /// The contact's email address is opted out.
    pub unsubscribed: bool,
    /// Texts can be sent: a connection exists.
    pub text_on: bool,
    /// A daily limit stops this way of writing, said with when it lifts.
    pub email_limit: Option<String>,
    pub text_limit: Option<String>,
    /// The contact's number is opted out of texts, and when.
    pub texts_out: Option<i64>,
    /// The opt-outs on their addresses now that an agent added, which an admin may remove:
    /// the channel and who added it.
    pub agent_opt_outs: Vec<(String, String)>,
    /// Texts from them that may mean stop, waiting for a person.
    pub asked_stop: i64,
    /// The newest message of any kind, and the newest one in that this page shows (0 on an
    /// older page): what a message written here was written after, and what it answers.
    pub last_message: i64,
    pub last_inbound: i64,
    /// What Cx Agent has to say about the newest message in, on the newest page only.
    pub cx: Option<crate::cx::Note>,
}

pub const TIMELINE_PAGE: usize = 30;

/// A contact with its inspector data and one page of timeline rows.
pub fn contact_view(
    c: &Connection,
    id: i64,
    from: Option<(i64, i64, i64)>,
    task_from: Option<TaskCursor>,
) -> rusqlite::Result<Option<ContactView>> {
    let Some(contact) = contact(c, id)? else {
        return Ok(None);
    };
    let tags = {
        let mut st =
            c.prepare_cached("SELECT tag FROM contact_tags WHERE contact_id = ?1 ORDER BY tag")?;
        st.query_map([id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let deals = contact_deals(c, id)?;
    let (tasks, task_count, task_next) = contact_tasks(c, id, task_from)?;
    let deal_count: i64 = c.query_row(
        "SELECT count(*) FROM deals WHERE contact_id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let object = format!("contact:{id}");
    let mut sql = format!(
        "SELECT kind, id, at, actor, text, action, sort FROM (
           SELECT 'note' AS kind, n.id, n.created_at AS at, n.author AS actor, n.body AS text, NULL AS action, 2 AS sort
           FROM notes n WHERE n.contact_id = ?1
           UNION ALL
           SELECT 'activity', a.id, a.at, a.actor, coalesce(a.detail, ''), a.action, 1
           FROM activity a
           WHERE (a.object = ?2 OR a.object IN (SELECT 'deal:' || d.id FROM deals d WHERE d.contact_id = ?1))
             AND a.action NOT IN ('added note', 'replied by email', 'replied by text')
           UNION ALL
           SELECT 'message', m.id, coalesce(m.sent_at, m.created_at),
                  m.direction || ':' || CASE WHEN m.state = 'failed' AND {RESENT} THEN 'resent' ELSE m.state END || ':' || coalesce(m.error_code, '') || ':' || m.channel || ':' || coalesce(m.flag, '')
                    || ':' || CASE WHEN m.direction = 'in' AND m.sender_checked = 0 THEN 'unchecked' ELSE '' END
                    || ':' || coalesce(m.booking_id, ''),
                  substr(m.body, 1, 2000), coalesce(m.subject, ''), 3
           FROM messages m WHERE m.contact_id = ?1 AND (m.state != 'discarded' OR m.moved IS NOT NULL)
         )",
    );
    if from.is_some() {
        sql.push_str(" WHERE (at, sort, id) < (?3, ?4, ?5)");
    }
    sql.push_str(" ORDER BY at DESC, sort DESC, id DESC LIMIT ?");
    let mut args = vec![Value::Integer(id), Value::Text(object)];
    if let Some((at, sort, rowid)) = from {
        args.push(Value::Integer(at));
        args.push(Value::Integer(sort));
        args.push(Value::Integer(rowid));
    }
    args.push(Value::Integer(TIMELINE_PAGE as i64 + 1));
    let mut st = c.prepare(&sql)?;
    let mut timeline = st
        .query_map(params_from_iter(args), |r| {
            Ok(TimelineRow {
                kind: r.get(0)?,
                id: r.get(1)?,
                at: r.get(2)?,
                actor: r.get(3)?,
                text: r.get(4)?,
                action: r.get(5)?,
                sort: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let timeline_next = if timeline.len() > TIMELINE_PAGE {
        timeline.truncate(TIMELINE_PAGE);
        timeline.last().map(|row| (row.at, row.sort, row.id))
    } else {
        None
    };
    let mut edits = std::collections::HashMap::new();
    let mut st = c.prepare_cached(
        "SELECT edited_by, original_subject, original_body FROM messages
         WHERE id = ?1 AND edited_by IS NOT NULL",
    )?;
    for row in timeline.iter().filter(|row| row.kind == "message") {
        let edit = st
            .query_row([row.id], |r| {
                Ok(Edit {
                    by: r.get(0)?,
                    subject: r.get(1)?,
                    body: r.get(2)?,
                })
            })
            .optional()?;
        edits.extend(edit.map(|e| (row.id, e)));
    }
    let (last_message, last_inbound): (i64, i64) = c.query_row(
        "SELECT coalesce(max(id), 0),
                coalesce(max(id) FILTER (WHERE direction = 'in' AND state = 'received'), 0)
         FROM messages WHERE contact_id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let limit = |channel| -> rusqlite::Result<Option<String>> {
        Ok(
            match crate::send::reach(c, channel, &contact, crate::now_ms())? {
                crate::send::Reach::Limited(note) => Some(note),
                _ => None,
            },
        )
    };
    let (email_limit, text_limit) = (limit("email")?, limit("text")?);
    let cx = match from {
        None => crate::cx::note(c, id, crate::now_ms())?,
        Some(_) => None,
    };
    Ok(Some(ContactView {
        cx,
        email_limit,
        text_limit,
        last_message,
        last_inbound: if from.is_none() { last_inbound } else { 0 },
        edits,
        names: names_list(c)?,
        contact,
        fields: crate::fields::on_contact(c, id)?,
        tags,
        deals,
        deal_count,
        upcoming_bookings: crate::calendar::upcoming_for(c, id, crate::now_ms())?,
        tasks,
        task_count,
        task_next,
        time_zone: setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
        timeline,
        timeline_next,
        staff: staff_list(c)?,
        answers: crate::inbox::contact_answers(c, id)?,
        email_on: c.query_row(
            "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = 'email' AND state != 'removed')",
            [],
            |r| r.get(0),
        )?,
        unsubscribed: c.query_row(
            "SELECT EXISTS (SELECT 1 FROM opt_outs o JOIN contacts k ON k.email = o.address
             WHERE k.id = ?1 AND o.channel = 'email' AND o.state = 'out')",
            [id],
            |r| r.get(0),
        )?,
        text_on: c.query_row(
            "SELECT EXISTS (SELECT 1 FROM connections WHERE channel = 'text' AND state != 'removed')",
            [],
            |r| r.get(0),
        )?,
        texts_out: c
            .query_row(
                "SELECT o.event_at FROM opt_outs o JOIN contacts k ON k.phone = o.address
                 WHERE k.id = ?1 AND o.channel = 'text' AND o.state = 'out'",
                [id],
                |r| r.get(0),
            )
            .optional()?,
        agent_opt_outs: crate::inbox::agent_opt_outs(c, id)?,
        asked_stop: c.query_row(
            "SELECT count(*) FROM messages WHERE contact_id = ?1 AND flag = 'asked_stop' AND flag_done_at IS NULL",
            [id],
            |r| r.get(0),
        )?,
    }))
}

// ---- Conversations ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConversationMode {
    All,
    Unread,
    NeedsReply,
}

pub struct ConversationFilter {
    /// The previous page's last row: activity time, latest message id, contact id.
    pub from: Option<(i64, i64, i64)>,
    pub q: String,
    pub mode: ConversationMode,
    /// The signed-in person's lower-cased email; empty for a viewer, who has no personal unread.
    pub user_email: String,
}

pub struct ConversationRow {
    pub contact_id: i64,
    pub first_name: String,
    pub last_name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
    pub message_id: i64,
    pub activity_at: i64,
    pub channel: String,
    pub direction: String,
    pub state: String,
    pub error_code: String,
    pub author: String,
    pub subject: String,
    pub body: String,
    pub flag: String,
    pub sender_checked: bool,
    pub unread: i64,
    pub needs_reply: bool,
}

fn has_marked(c: &Connection, user_email: &str) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM conversation_readers WHERE user_email = ?1)",
        [user_email],
        |r| r.get(0),
    )
}

/// One page of conversations. Triggers keep what each filter needs in an index already in
/// display order; unread counts are computed only for the 51-row lookahead page.
pub fn conversations_page(
    c: &Connection,
    f: &ConversationFilter,
) -> rusqlite::Result<Vec<ConversationRow>> {
    conversations_upto(c, f, PAGE)
}

/// `conversations_page` of at most `limit` rows, with a row more when there is another page.
pub fn conversations_upto(
    c: &Connection,
    f: &ConversationFilter,
    limit: usize,
) -> rusqlite::Result<Vec<ConversationRow>> {
    let (source, filter) = match f.mode {
        ConversationMode::All => (
            "conversation_activity a INDEXED BY conversation_activity_order",
            "",
        ),
        ConversationMode::Unread if has_marked(c, &f.user_email)? => {
            ("conversation_unread a", " AND a.user_email = ?1")
        }
        // Nothing marked yet: every inbound conversation is unread.
        ConversationMode::Unread => (
            "conversation_activity a INDEXED BY conversation_activity_inbound",
            " AND a.inbound_id > 0",
        ),
        ConversationMode::NeedsReply => (
            "conversation_activity a INDEXED BY conversation_activity_reply",
            " AND a.reply_id > 0",
        ),
    };
    let mut args = vec![Value::Text(f.user_email.clone())];
    // CROSS JOIN keeps the filter's own table the outer loop, so paging stops at the page.
    let mut sql = format!(
        "WITH page AS (
           SELECT a.contact_id, a.activity_at, a.message_id, cr.last_read_message_id AS last_read
           FROM {source}
           CROSS JOIN contacts c ON c.id = a.contact_id
           LEFT JOIN conversation_reads cr ON cr.contact_id = a.contact_id AND cr.user_email = ?1
           WHERE c.archived_at IS NULL{filter}",
    );
    if let Some((activity, message, contact)) = f.from {
        sql.push_str(" AND (a.activity_at, a.message_id, a.contact_id) < (?, ?, ?)");
        args.extend([activity, message, contact].map(Value::Integer));
    }
    let raw_q = f.q.trim();
    let phone = phone_search_query(raw_q);
    let q = phone.as_deref().unwrap_or(raw_q);
    if !q.is_empty() {
        if q.split_whitespace().all(|term| term.chars().count() >= 3) {
            sql.push_str(
                " AND c.id IN (SELECT rowid FROM contacts_fts WHERE contacts_fts MATCH ?)",
            );
            args.push(Value::Text(fts_query(q)));
        } else {
            sql.push_str(
                " AND (lower(c.first_name || ' ' || c.last_name || ' ' || coalesce(c.email, '') || ' ' || coalesce(c.phone, '') || ' ' || c.company) LIKE lower(?) ESCAPE '\\')",
            );
            args.push(Value::Text(like_query(q)));
        }
    }
    sql.push_str(
        " ORDER BY a.activity_at DESC, a.message_id DESC, a.contact_id DESC LIMIT ?
         )
         SELECT c.id, c.first_name, c.last_name, c.email, c.phone, c.company,
                m.id, page.activity_at, m.channel, m.direction, m.state,
                coalesce(m.error_code, ''), coalesce(m.author, 'provider'),
                substr(coalesce(m.subject, ''), 1, 121), substr(m.body, 1, 121),
                coalesce(m.flag, ''), m.sender_checked,
                (SELECT count(*) FROM messages u WHERE u.contact_id = page.contact_id AND u.direction = 'in' AND u.state = 'received'
                   AND u.id > coalesce(page.last_read, 0) AND coalesce(u.flag, '') != 'stop') AS unread,
                (SELECT reply_id > 0 FROM conversation_activity WHERE contact_id = page.contact_id) AS needs_reply
         FROM page
         JOIN contacts c ON c.id = page.contact_id
         JOIN messages m ON m.id = page.message_id
         ORDER BY page.activity_at DESC, m.id DESC, c.id DESC",
    );
    args.push(Value::Integer(limit as i64 + 1));
    let mut st = c.prepare_cached(&sql)?;
    st.query_map(params_from_iter(args), |r| {
        Ok(ConversationRow {
            contact_id: r.get(0)?,
            first_name: r.get(1)?,
            last_name: r.get(2)?,
            email: r.get(3)?,
            phone: r.get(4)?,
            company: r.get(5)?,
            message_id: r.get(6)?,
            activity_at: r.get(7)?,
            channel: r.get(8)?,
            direction: r.get(9)?,
            state: r.get(10)?,
            error_code: r.get(11)?,
            author: r.get(12)?,
            subject: r.get(13)?,
            body: r.get(14)?,
            flag: r.get(15)?,
            sender_checked: r.get::<_, i64>(16)? != 0,
            unread: r.get(17)?,
            needs_reply: r.get::<_, i64>(18)? != 0,
        })
    })?
    .collect()
}

pub struct ConversationMessage {
    pub id: i64,
    pub channel: String,
    pub direction: String,
    pub state: String,
    pub error_code: String,
    pub author: String,
    pub subject: String,
    pub subject_len: i64,
    pub body: String,
    pub body_len: i64,
    pub at: i64,
    pub created_at: i64,
    pub sent_at: Option<i64>,
    pub flag: String,
    pub sender_checked: bool,
    /// The booking a booking email is about.
    pub booking_id: Option<i64>,
}

pub struct ConversationThread {
    pub contact: Contact,
    pub names: Vec<StaffRow>,
    pub time_zone: String,
    pub messages: Vec<ConversationMessage>,
    /// Key of the oldest shown message when still older messages exist.
    pub earlier: Option<(i64, i64)>,
    pub first_unread: Option<i64>,
    pub needs_reply: bool,
    /// The newest inbound message opening and Done settle through. Only the newest page has it:
    /// from an older page they would settle messages that are not on screen.
    pub through: Option<i64>,
    /// How many messages in no one has settled. Done refuses a page that showed fewer: one moved
    /// onto this contact since is older than `through`.
    pub open: i64,
    /// The newest reply that didn't go and nobody has settled, 0 for none. Done settles those
    /// through it, so one that fails after the page was shown stays.
    pub failed: i64,
}

fn conversation_message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMessage> {
    Ok(ConversationMessage {
        id: r.get(0)?,
        channel: r.get(1)?,
        direction: r.get(2)?,
        state: r.get(3)?,
        error_code: r.get(4)?,
        author: r.get(5)?,
        subject: r.get(6)?,
        subject_len: r.get(7)?,
        body: r.get(8)?,
        body_len: r.get(9)?,
        at: r.get(10)?,
        created_at: r.get(11)?,
        sent_at: r.get(12)?,
        flag: r.get(13)?,
        sender_checked: r.get::<_, i64>(14)? != 0,
        booking_id: r.get(15)?,
    })
}

/// Whether the same words have since gone to the contact of the failed message `m`: its failure
/// then asks nothing of anyone.
const RESENT: &str =
    "EXISTS (SELECT 1 FROM messages l WHERE l.contact_id = m.contact_id AND l.id > m.id
    AND l.direction = 'out' AND l.channel = m.channel AND l.state IN ('sent', 'delivered')
    AND l.body = m.body AND coalesce(l.subject, '') = coalesce(m.subject, ''))";

/// A failed message's channel, subject, words and, for a booking email, its booking.
pub type FailedMessage = (String, String, String, Option<i64>);

/// A message to this contact that failed, for "Try again".
pub fn failed_message(
    c: &Connection,
    contact_id: i64,
    message_id: i64,
) -> rusqlite::Result<Option<FailedMessage>> {
    c.query_row(
        &format!(
            // One that holds a private link's place is answered from its booking.
            "SELECT channel, coalesce(subject, ''), body, coalesce(booking_id, CASE WHEN instr(body, ?3)
               THEN (SELECT r.booking_id FROM runs r WHERE r.id = m.run_id) END) FROM messages m
             WHERE id = ?1 AND contact_id = ?2 AND direction = 'out' AND state = 'failed' AND NOT {RESENT}"
        ),
        params![message_id, contact_id, crate::booking_mail::MANAGE],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
}

pub fn open_replies(c: &Connection, id: i64, through: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT count(*) FROM messages WHERE contact_id = ?1 AND direction = 'in' AND state = 'received'
           AND handled_at IS NULL AND id <= ?2",
        params![id, through],
        |r| r.get(0),
    )
}

/// One backward page of a contact's messages, moved ones among them, rendered oldest to newest.
/// Only clipped previews leave the database thread; a whole body is read by its own route.
pub fn conversation_thread(
    c: &Connection,
    id: i64,
    before: Option<(i64, i64)>,
    user_email: Option<&str>,
) -> rusqlite::Result<Option<ConversationThread>> {
    let Some(contact) = contact(c, id)? else {
        return Ok(None);
    };
    let mut sql = format!(
        "SELECT id, channel, direction,
                CASE WHEN state = 'failed' AND {RESENT} THEN 'resent' ELSE state END,
                coalesce(error_code, ''), coalesce(author, 'provider'),
                substr(coalesce(subject, ''), 1, 200), length(coalesce(subject, '')),
                substr(body, 1, 500), length(body), coalesce(sent_at, created_at), created_at, sent_at,
                coalesce(flag, ''), sender_checked, booking_id
         FROM messages m
         WHERE contact_id = ?1 AND (state != 'discarded' OR moved IS NOT NULL)",
    );
    let mut args = vec![Value::Integer(id)];
    if let Some((at, message)) = before {
        sql.push_str(" AND (coalesce(sent_at, created_at), id) < (?2, ?3)");
        args.push(Value::Integer(at));
        args.push(Value::Integer(message));
    }
    sql.push_str(" ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT ?");
    args.push(Value::Integer(PAGE as i64 + 1));
    let mut st = c.prepare_cached(&sql)?;
    let mut messages = st
        .query_map(params_from_iter(args), conversation_message_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let earlier = if messages.len() > PAGE {
        messages.truncate(PAGE);
        messages.last().map(|m| (m.at, m.id))
    } else {
        None
    };
    messages.reverse();
    let marker = match user_email {
        Some(email) => c
            .query_row(
                "SELECT last_read_message_id FROM conversation_reads WHERE contact_id = ?1 AND user_email = ?2",
                params![id, email],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0),
        None => 0,
    };
    let first_unread = if user_email.is_some() {
        c.query_row(
            "SELECT min(id) FROM messages WHERE contact_id = ?1 AND direction = 'in' AND state = 'received'
               AND id > ?2 AND coalesce(flag, '') != 'stop'",
            params![id, marker],
            |r| r.get(0),
        )
        .optional()?
        .flatten()
    } else {
        None
    };
    let (needs_reply, newest_inbound) = c
        .query_row(
            "SELECT reply_id > 0, max(inbound_id, reply_id) FROM conversation_activity WHERE contact_id = ?1",
            [id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    let failed = c.query_row(
        "SELECT coalesce(max(id), 0) FROM messages WHERE contact_id = ?1 AND direction = 'out'
           AND state = 'failed' AND handled_at IS NULL AND substr(author, 1, 7) = 'person:'",
        [id],
        |r| r.get(0),
    )?;
    Ok(Some(ConversationThread {
        open: open_replies(c, id, i64::MAX)?,
        failed,
        contact,
        names: names_list(c)?,
        time_zone: setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
        messages,
        earlier,
        first_unread,
        needs_reply,
        through: before.is_none().then_some(newest_inbound),
    }))
}

pub struct WholeConversation {
    pub contact: Contact,
    pub message: ConversationMessage,
    pub names: Vec<StaffRow>,
    pub time_zone: String,
}

/// A complete stored message, bounded by the messages table's own 60,000-character rule.
pub fn conversation_whole_message(
    c: &Connection,
    contact_id: i64,
    message_id: i64,
) -> rusqlite::Result<Option<WholeConversation>> {
    let Some(contact) = contact(c, contact_id)? else {
        return Ok(None);
    };
    let Some(message) = c
        .query_row(
            "SELECT id, channel, direction, state, coalesce(error_code, ''), coalesce(author, 'provider'),
                    coalesce(subject, ''), length(coalesce(subject, '')), body, length(body),
                    coalesce(sent_at, created_at), created_at, sent_at, coalesce(flag, ''), sender_checked, booking_id
             FROM messages
             WHERE id = ?1 AND contact_id = ?2 AND (state != 'discarded' OR moved IS NOT NULL)",
            params![message_id, contact_id],
            conversation_message_row,
        )
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(WholeConversation {
        contact,
        message,
        names: names_list(c)?,
        time_zone: setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationSettle {
    Yes,
    Missing,
    BadThrough,
}

fn active_conversation_contact(c: &Connection, contact_id: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM contacts WHERE id = ?1 AND archived_at IS NULL)",
        [contact_id],
        |r| r.get(0),
    )
}

fn through_is_inbound(c: &Connection, contact_id: i64, through: i64) -> rusqlite::Result<bool> {
    if through == 0 {
        return Ok(true);
    }
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1 AND contact_id = ?2
           AND direction = 'in' AND state = 'received')",
        params![through, contact_id],
        |r| r.get(0),
    )
}

fn upsert_read(
    c: &Connection,
    contact_id: i64,
    user_email: &str,
    through: i64,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO conversation_reads (contact_id, user_email, last_read_message_id, read_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(contact_id, user_email) DO UPDATE SET
           last_read_message_id = max(conversation_reads.last_read_message_id, excluded.last_read_message_id),
           read_at = CASE WHEN excluded.last_read_message_id > conversation_reads.last_read_message_id
                          THEN excluded.read_at ELSE conversation_reads.read_at END",
        params![contact_id, user_email, through, now],
    )?;
    Ok(())
}

/// Mark one conversation read for exactly the signed-in person, never backward.
pub fn mark_conversation_read(
    c: &Connection,
    contact_id: i64,
    user_email: &str,
    through: i64,
    now: i64,
) -> rusqlite::Result<ConversationSettle> {
    let tx = c.unchecked_transaction()?;
    if !active_conversation_contact(&tx, contact_id)? {
        return Ok(ConversationSettle::Missing);
    }
    if through < 0 || !through_is_inbound(&tx, contact_id, through)? {
        return Ok(ConversationSettle::BadThrough);
    }
    upsert_read(&tx, contact_id, user_email, through, now)?;
    tx.commit()?;
    Ok(ConversationSettle::Yes)
}

/// Settle the team's unhandled inbound rows through the rendered marker, the replies that didn't
/// go through `failed`, and the caller's own read marker in the same transaction. A reply that
/// arrived or failed after the render is outside them.
pub fn finish_conversation(
    c: &Connection,
    contact_id: i64,
    user_email: &str,
    through: i64,
    failed: i64,
    now: i64,
) -> rusqlite::Result<ConversationSettle> {
    let tx = c.unchecked_transaction()?;
    if !active_conversation_contact(&tx, contact_id)? {
        return Ok(ConversationSettle::Missing);
    }
    if !settle_through(&tx, contact_id, user_email, through, now)? {
        return Ok(ConversationSettle::BadThrough);
    }
    tx.execute(
        "UPDATE messages SET handled_at = ?1 WHERE contact_id = ?2 AND direction = 'out'
           AND state = 'failed' AND handled_at IS NULL AND substr(author, 1, 7) = 'person:' AND id <= ?3",
        params![now, contact_id, failed],
    )?;
    crate::cx::done(&tx, contact_id, &format!("person:{user_email}"), now)?;
    tx.commit()?;
    Ok(ConversationSettle::Yes)
}

/// Marks the messages in up to `through` handled for the team and read for this person, inside
/// the caller's transaction. False, and nothing done, when `through` names no message in.
pub(crate) fn settle_through(
    c: &Connection,
    contact_id: i64,
    user_email: &str,
    through: i64,
    now: i64,
) -> rusqlite::Result<bool> {
    if through < 0 || !through_is_inbound(c, contact_id, through)? {
        return Ok(false);
    }
    c.execute(
        "UPDATE messages SET handled_at = ?1
         WHERE contact_id = ?2 AND direction = 'in' AND state = 'received' AND handled_at IS NULL AND id <= ?3",
        params![now, contact_id, through],
    )?;
    upsert_read(c, contact_id, user_email, through, now)?;
    Ok(true)
}

/// What the reply box takes from the thread besides its messages.
pub struct ReplyContext {
    /// The newest message of any kind.
    pub after: i64,
    /// The channel of the newest message in, empty when none came in.
    pub last_in: String,
    /// The newest email in from the contact's own address, and its subject.
    pub email_in: Option<(i64, String)>,
}

pub fn reply_context(c: &Connection, contact: &Contact) -> rusqlite::Result<ReplyContext> {
    Ok(ReplyContext {
        after: c.query_row(
            "SELECT coalesce(max(id), 0) FROM messages WHERE contact_id = ?1",
            [contact.id],
            |r| r.get(0),
        )?,
        last_in: c
            .query_row(
                "SELECT channel FROM messages WHERE contact_id = ?1 AND direction = 'in' AND state = 'received'
                 ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1",
                [contact.id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default(),
        email_in: c
            .query_row(
                "SELECT id, coalesce(subject, '') FROM messages WHERE contact_id = ?1 AND direction = 'in'
                   AND state = 'received' AND channel = 'email' AND from_addr = lower(?2)
                 ORDER BY id DESC LIMIT 1",
                params![contact.id, contact.email],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
    })
}

/// The subject of an email this contact sent in.
pub fn email_in_subject(
    c: &Connection,
    contact_id: i64,
    message_id: i64,
) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT coalesce(subject, '') FROM messages WHERE id = ?1 AND contact_id = ?2
           AND direction = 'in' AND state = 'received' AND channel = 'email'",
        params![message_id, contact_id],
        |r| r.get(0),
    )
    .optional()
}

#[derive(Clone)]
pub struct NewContact {
    pub first_name: String,
    pub last_name: String,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub company: String,
}

pub enum Added {
    Yes(i64),
    EmailTaken,
    PhoneTaken,
}

fn short_detail(s: &str) -> String {
    s.chars().take(1024).collect()
}

pub(crate) fn activity(
    c: &Connection,
    actor: &str,
    action: &str,
    object: &str,
    detail: &str,
    now: i64,
) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO activity (at, actor, action, object, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now, actor, action, object, short_detail(detail)],
    )?;
    Ok(())
}

fn duplicate(err: &rusqlite::Error, column: &str) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, Some(msg))
            if e.code == rusqlite::ErrorCode::ConstraintViolation
                && msg.contains(&format!("contacts.{column}"))
    )
}

pub fn add_contact(
    c: &Connection,
    n: &NewContact,
    owner: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Added> {
    let tx = unit(c)?;
    let by = Origin::of(actor);
    let source = match by.cause {
        "agent" => "agent",
        "form" => "form",
        _ => "manual",
    };
    // A key adds for nobody, so its contact has no owner.
    let owner = (!owner.is_empty()).then_some(owner);
    let added = insert_contact(&tx, n, owner, source, &by, now)?;
    if matches!(added, Added::Yes(_)) {
        tx.commit()?;
    }
    Ok(added)
}

/// Whether anyone is in Contacts at all, archived or not.
pub fn any_contact(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS (SELECT 1 FROM contacts)", [], |r| r.get(0))
}

/// Whether contacts have different owners, and whether any is archived.
pub fn contact_spread(c: &Connection) -> rusqlite::Result<(bool, bool)> {
    c.query_row(
        "SELECT coalesce(min(coalesce(owner_email, '')) <> max(coalesce(owner_email, '')), 0),
                count(archived_at) > 0
         FROM contacts",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// `add_contact` inside a transaction the caller already holds. The event carries the real
/// source, so the "Contact added" trigger can tell a form's or an unknown sender's apart.
pub fn insert_contact(
    c: &Connection,
    n: &NewContact,
    owner: Option<&str>,
    source: &str,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<Added> {
    let r = c.execute(
        "INSERT INTO contacts (first_name, last_name, email, phone, company, owner_email, source, created_at, updated_at,
           email_from_agent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
        params![n.first_name, n.last_name, n.email, n.phone, n.company, owner, source, now,
            by.cause == "agent" && n.email.is_some()],
    );
    match r {
        Ok(_) => {
            let id = c.last_insert_rowid();
            activity(
                c,
                by.actor,
                "created contact",
                &format!("contact:{id}"),
                "",
                now,
            )?;
            let data = serde_json::json!({ "source": source }).to_string();
            event(c, "contact_added", id, None, data, by, now)?;
            Ok(Added::Yes(id))
        }
        Err(e) if duplicate(&e, "email") => Ok(Added::EmailTaken),
        Err(e) if duplicate(&e, "phone") => Ok(Added::PhoneTaken),
        Err(e) => Err(e),
    }
}

pub enum UpdateResult {
    Yes,
    Missing,
    EmailTaken,
    PhoneTaken,
    OwnerUnknown,
}

/// Replaces a contact's editable fields. Consent is deliberately not an input here;
/// a phone change clears it in the same transaction.
pub fn update_contact(
    c: &Connection,
    id: i64,
    n: &NewContact,
    owner: Option<&str>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<UpdateResult> {
    let tx = unit(c)?;
    let Some(old) = contact(&tx, id)? else {
        return Ok(UpdateResult::Missing);
    };
    if let Some(owner) = owner {
        let unchanged = old.owner_email.as_deref() == Some(owner);
        if !unchanged && !is_staff(&tx, owner)? {
            return Ok(UpdateResult::OwnerUnknown);
        }
    }
    let phone_changed = old.phone != n.phone;
    let email_changed = old.email != n.email;
    let consent = if phone_changed {
        "none"
    } else {
        &old.text_consent
    };
    let note = if phone_changed {
        None
    } else {
        old.text_consent_note.as_deref()
    };
    // An address an agent wrote waits for a person's look; a person saving the contact gives it.
    let from_agent: Option<bool> = match cause_of(actor) {
        "agent" if email_changed => Some(n.email.is_some()),
        "person" => Some(false),
        _ => None,
    };
    // Saved as it was, a contact keeps its place in the list, and `updatedSince` doesn't find it.
    let same = !phone_changed
        && !email_changed
        && (&old.first_name, &old.last_name, &old.company)
            == (&n.first_name, &n.last_name, &n.company)
        && old.owner_email.as_deref() == owner;
    let updated_at = if same { old.updated_at } else { now };
    // Consent is for one number: a new number starts with none.
    let r = tx.execute(
        "UPDATE contacts SET first_name = ?1, last_name = ?2, email = ?3, phone = ?4, company = ?5,
           owner_email = ?6, text_consent = ?7, text_consent_note = ?8, updated_at = ?9,
           text_consent_phone = CASE WHEN ?7 = 'yes' THEN text_consent_phone END,
           text_consent_at = CASE WHEN ?7 = 'yes' THEN text_consent_at END,
           email_from_agent = coalesce(?11, email_from_agent)
         WHERE id = ?10",
        params![
            n.first_name,
            n.last_name,
            n.email,
            n.phone,
            n.company,
            owner,
            consent,
            note,
            updated_at,
            id,
            from_agent
        ],
    );
    match r {
        Ok(_) => {
            let object = format!("contact:{id}");
            let was = |v: &Option<String>| v.clone().unwrap_or_default();
            let changed: Vec<(&str, String, String)> = [
                ("first name", old.first_name.clone(), n.first_name.clone()),
                ("last name", old.last_name.clone(), n.last_name.clone()),
                ("email", was(&old.email), was(&n.email)),
                ("phone", was(&old.phone), was(&n.phone)),
                ("company", old.company.clone(), n.company.clone()),
                (
                    "owner",
                    was(&old.owner_email),
                    owner.unwrap_or("").to_owned(),
                ),
            ]
            .into_iter()
            .filter(|(_, from, to)| from != to)
            .collect();
            // An agent's change keeps what it replaced, one line a field so none is cut short,
            // for a person to read on the contact's timeline and put back.
            let keyed = cause_of(actor) == "agent";
            if keyed {
                for (field, from, to) in &changed {
                    let from = if from.is_empty() { "(empty)" } else { from };
                    let detail = format!("{field}: {from} → {to}");
                    activity(&tx, actor, "edited contact", &object, &detail, now)?;
                }
            } else {
                // The new owner is said by name, on a line of its own.
                let fields: Vec<&str> = changed
                    .iter()
                    .map(|c| c.0)
                    .filter(|f| *f != "owner")
                    .collect();
                if !fields.is_empty() {
                    activity(
                        &tx,
                        actor,
                        "edited contact",
                        &object,
                        &fields.join(", "),
                        now,
                    )?;
                }
                if let Some((_, _, to)) = changed.iter().find(|c| c.0 == "owner") {
                    activity(&tx, actor, "changed owner", &object, to, now)?;
                }
            }
            // An agent's edit already has the line, with the old and new address.
            if email_changed && !keyed {
                activity(&tx, actor, "changed email", &object, "", now)?;
            }
            if phone_changed {
                let mut why = "phone changed".to_owned();
                if keyed && old.text_consent == "yes" {
                    let note = old.text_consent_note.as_deref().unwrap_or("");
                    why = format!("{why}; they had consented: {note}");
                }
                activity(&tx, actor, "cleared text consent", &object, &why, now)?;
            }
            tx.commit()?;
            Ok(UpdateResult::Yes)
        }
        Err(e) if duplicate(&e, "email") => Ok(UpdateResult::EmailTaken),
        Err(e) if duplicate(&e, "phone") => Ok(UpdateResult::PhoneTaken),
        Err(e) => Err(e),
    }
}

/// Gives a contact to someone, or to nobody, saying so as an edit of the contact does. Unlike
/// an edit it touches nothing else: nobody has looked at their email.
pub fn set_owner(
    c: &Connection,
    id: i64,
    owner: Option<&str>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let Some(old) = contact(c, id)? else {
        return Ok(());
    };
    if old.owner_email.as_deref() == owner {
        return Ok(());
    }
    c.execute(
        "UPDATE contacts SET owner_email = ?1, updated_at = ?2 WHERE id = ?3",
        params![owner, now, id],
    )?;
    let to = owner.unwrap_or("");
    let object = format!("contact:{id}");
    if cause_of(actor) == "agent" {
        let from = old.owner_email.as_deref().unwrap_or("(empty)");
        let to = if to.is_empty() { "(empty)" } else { to };
        let detail = format!("owner: {from} → {to}");
        activity(c, actor, "edited contact", &object, &detail, now)
    } else {
        activity(c, actor, "changed owner", &object, to, now)
    }
}

pub fn add_note(
    c: &Connection,
    id: i64,
    body: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = unit(c)?;
    let added = add_note_in(&tx, id, body, actor, now)?;
    tx.commit()?;
    Ok(added)
}

/// `add_note` inside a transaction the caller already holds.
pub fn add_note_in(
    c: &Connection,
    id: i64,
    body: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    if contact(c, id)?.is_none() {
        return Ok(false);
    }
    c.execute(
        "INSERT INTO notes (contact_id, body, author, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![id, body, actor, now],
    )?;
    c.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, id],
    )?;
    activity(c, actor, "added note", &format!("contact:{id}"), "", now)?;
    Ok(true)
}

pub fn tag_contact(
    c: &Connection,
    id: i64,
    tag: &str,
    add: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = unit(c)?;
    let found = tag_contact_in(&tx, id, tag, add, &Origin::of(actor), now)?;
    tx.commit()?;
    Ok(found)
}

/// `tag_contact` inside a transaction the caller already holds; an added tag is a
/// `tag_added` event, which may start workflows in the same transaction.
pub fn tag_contact_in(
    c: &Connection,
    id: i64,
    tag: &str,
    add: bool,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<bool> {
    if contact(c, id)?.is_none() {
        return Ok(false);
    }
    let changed = if add {
        c.execute(
            "INSERT OR IGNORE INTO contact_tags (contact_id, tag) VALUES (?1, ?2)",
            params![id, tag],
        )? == 1
    } else {
        c.execute(
            "DELETE FROM contact_tags WHERE contact_id = ?1 AND tag = ?2",
            params![id, tag],
        )? == 1
    };
    if changed {
        c.execute(
            "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        activity(
            c,
            by.actor,
            if add { "added tag" } else { "removed tag" },
            &format!("contact:{id}"),
            tag,
            now,
        )?;
        if add {
            let data = serde_json::json!({ "tag": tag }).to_string();
            event(c, "tag_added", id, None, data, by, now)?;
        }
    }
    Ok(true)
}

pub enum ConsentSet {
    Yes,
    Missing,
    /// Consent is for a number, and the contact has none.
    NoPhone,
}

/// A person records or clears consent to texts, with a note of how it was given. Consent is
/// for the number the contact has now, and kept with the note and the time.
pub fn set_consent(
    c: &Connection,
    id: i64,
    yes: bool,
    note: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<ConsentSet> {
    let tx = unit(c)?;
    let Some(k) = contact(&tx, id)? else {
        return Ok(ConsentSet::Missing);
    };
    if yes && k.phone.is_none() {
        return Ok(ConsentSet::NoPhone);
    }
    tx.execute(
        "UPDATE contacts SET text_consent = ?1, text_consent_note = ?2, updated_at = ?3,
           text_consent_phone = CASE WHEN ?1 = 'yes' THEN phone END,
           text_consent_at = CASE WHEN ?1 = 'yes' THEN ?3 END
         WHERE id = ?4",
        params![if yes { "yes" } else { "none" }, note, now, id],
    )?;
    activity(
        &tx,
        actor,
        if yes {
            "set text consent"
        } else {
            "cleared text consent"
        },
        &format!("contact:{id}"),
        note,
        now,
    )?;
    tx.commit()?;
    Ok(ConsentSet::Yes)
}

pub struct ContactDuplicate {
    pub id: i64,
    pub archived: bool,
    pub field: &'static str,
}

/// The first contact, archived or not, with this email or phone. Email wins when the two meet
/// different contacts; the values are already in the form contacts are stored in.
pub fn contact_with(
    c: &Connection,
    email: Option<&str>,
    phone: Option<&str>,
    except: i64,
) -> rusqlite::Result<Option<ContactDuplicate>> {
    let found = c
        .query_row(
            "SELECT id, archived_at IS NOT NULL, email, phone FROM contacts
             WHERE id != ?3
               AND ((?1 IS NOT NULL AND email = ?1) OR (?2 IS NOT NULL AND phone = ?2))
             ORDER BY CASE WHEN ?1 IS NOT NULL AND email = ?1 THEN 0 ELSE 1 END, id
             LIMIT 1",
            params![email, phone, except],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(
        found.map(|(id, archived, found_email, _)| ContactDuplicate {
            id,
            archived,
            field: if found_email.as_deref() == email && email.is_some() {
                "email"
            } else {
                "phone"
            },
        }),
    )
}

pub type ArchivedDuplicate = (i64, Option<String>, Option<String>);

pub fn archived_contact_with(
    c: &Connection,
    email: Option<&str>,
    phone: Option<&str>,
    except: i64,
) -> rusqlite::Result<Option<ArchivedDuplicate>> {
    c.query_row(
        "SELECT id, email, phone FROM contacts
         WHERE archived_at IS NOT NULL AND id != ?3
           AND ((?1 IS NOT NULL AND email = ?1) OR (?2 IS NOT NULL AND phone = ?2))
         LIMIT 1",
        params![email, phone, except],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

pub fn archive_contact(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<bool> {
    let tx = unit(c)?;
    let Some(old) = contact(&tx, id)? else {
        return Ok(false);
    };
    if old.archived_at.is_none() {
        tx.execute(
            "UPDATE contacts SET archived_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        crate::engine::archived(&tx, id, now)?;
        // Restored before it was due, the contact must not get it after all.
        tx.execute(
            "UPDATE messages SET state = 'discarded'
             WHERE contact_id = ?1 AND state = 'queued' AND run_id IS NOT NULL",
            [id],
        )?;
        // For good: a restored contact is known on the website again when they next send a form.
        tx.execute("DELETE FROM visit_tokens WHERE contact_id = ?1", [id])?;
        activity(
            &tx,
            actor,
            "archived contact",
            &format!("contact:{id}"),
            "",
            now,
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn restore_contact(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let Some(old) = contact(&tx, id)? else {
        return Ok(false);
    };
    if old.archived_at.is_some() {
        tx.execute(
            "UPDATE contacts SET archived_at = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        activity(
            &tx,
            actor,
            "restored contact",
            &format!("contact:{id}"),
            "",
            now,
        )?;
    }
    tx.commit()?;
    Ok(true)
}

pub fn delete_contact(c: &Connection, id: i64, actor: &str, now: i64) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    if contact(&tx, id)?.is_none() {
        return Ok(false);
    }
    // Notes, tags, deals and tasks cascade. Opt-outs belong to an address, not the contact, so they stay.
    // Personal details in the old activity rows do not outlive the deletion.
    let object = format!("contact:{id}");
    tx.execute(
        "UPDATE activity SET detail = NULL
         WHERE object = ?1 OR object IN (SELECT 'deal:' || id FROM deals WHERE contact_id = ?2)",
        params![&object, id],
    )?;
    // A webhook post waiting on Today carries the email and phone it matched them by.
    tx.execute(
        "DELETE FROM hook_reviews WHERE email_match_id = ?1 OR phone_match_id = ?1",
        [id],
    )?;
    tx.execute("DELETE FROM contacts WHERE id = ?1", [id])?;
    // After the delete: this line also says who, for the webhook the delete queued.
    activity(&tx, actor, "deleted contact", &object, "", now)?;
    tx.commit()?;
    Ok(true)
}

pub struct Stage {
    pub id: i64,
    pub name: String,
    pub position: f64,
    pub kind: String,
    pub pipeline_id: i64,
    /// The name, after the pipeline's when there is more than one: what a person picks by.
    pub label: String,
}

fn stage_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Stage> {
    Ok(Stage {
        id: r.get(0)?,
        name: r.get(1)?,
        position: r.get(2)?,
        kind: r.get(3)?,
        pipeline_id: r.get(4)?,
        label: r.get(5)?,
    })
}

const STAGE_SELECT: &str = "SELECT s.id, s.name, s.position, s.kind, s.pipeline_id,
       iif((SELECT count(*) FROM pipelines) > 1, p.name || ': ' || s.name, s.name)
       FROM stages s JOIN pipelines p ON p.id = s.pipeline_id";

/// Every pipeline's id and name, in order.
pub fn pipelines(c: &Connection) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut st = c.prepare_cached("SELECT id, name FROM pipelines ORDER BY position, id")?;
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

/// Every stage, pipeline by pipeline.
pub fn stage_list(c: &Connection) -> rusqlite::Result<Vec<Stage>> {
    let mut st = c.prepare_cached(&format!(
        "{STAGE_SELECT} ORDER BY p.position, p.id, s.position, s.id"
    ))?;
    st.query_map([], stage_row)?.collect()
}

pub fn stage(c: &Connection, id: i64) -> rusqlite::Result<Option<Stage>> {
    c.query_row(&format!("{STAGE_SELECT} WHERE s.id = ?1"), [id], stage_row)
        .optional()
}

pub struct Deal {
    pub id: i64,
    pub contact_id: i64,
    pub title: String,
    pub value_cents: i64,
    pub currency: String,
    pub stage_id: i64,
    pub owner_email: Option<String>,
    pub position: f64,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
    pub contact_first_name: String,
    pub contact_last_name: String,
    pub contact_email: Option<String>,
    pub contact_phone: Option<String>,
    pub stage_name: String,
    pub stage_kind: String,
    /// `Stage::label` of its stage.
    pub stage_label: String,
    pub pipeline_id: i64,
    /// How the contact first came: `contacts.source`.
    pub contact_source: String,
}

fn deal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Deal> {
    Ok(Deal {
        id: r.get(0)?,
        contact_id: r.get(1)?,
        title: r.get(2)?,
        value_cents: r.get(3)?,
        currency: r.get(4)?,
        stage_id: r.get(5)?,
        owner_email: r.get(6)?,
        position: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
        closed_at: r.get(10)?,
        contact_first_name: r.get(11)?,
        contact_last_name: r.get(12)?,
        contact_email: r.get(13)?,
        contact_phone: r.get(14)?,
        stage_name: r.get(15)?,
        stage_kind: r.get(16)?,
        stage_label: r.get(17)?,
        pipeline_id: r.get(18)?,
        contact_source: r.get(19)?,
    })
}

const DEAL_SELECT: &str =
    "SELECT d.id, d.contact_id, d.title, d.value_cents, d.currency, d.stage_id,
       d.owner_email, d.position, d.created_at, d.updated_at, d.closed_at,
       c.first_name, c.last_name, c.email, c.phone, s.name, s.kind,
       iif((SELECT count(*) FROM pipelines) > 1, p.name || ': ' || s.name, s.name), s.pipeline_id,
       c.source
       FROM deals d
       JOIN contacts c ON c.id = d.contact_id
       JOIN stages s ON s.id = d.stage_id
       JOIN pipelines p ON p.id = s.pipeline_id";

pub fn deal(c: &Connection, id: i64) -> rusqlite::Result<Option<Deal>> {
    c.query_row(&format!("{DEAL_SELECT} WHERE d.id = ?1"), [id], deal_row)
        .optional()
}

/// Deals drawn per stage on the board, and on the contact page's deal list. Counts
/// and totals always come from SQL aggregates over every deal; only the cards are capped.
pub const STAGE_PAGE: usize = 25;

/// At most STAGE_PAGE rows, newest first; callers that need the real total use a count query.
pub fn contact_deals(c: &Connection, contact_id: i64) -> rusqlite::Result<Vec<Deal>> {
    let mut st = c.prepare(&format!(
        "{DEAL_SELECT} WHERE d.contact_id = ?1 ORDER BY d.updated_at DESC, d.id DESC LIMIT {}",
        STAGE_PAGE + 1
    ))?;
    let mut deals = st
        .query_map([contact_id], deal_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    deals.truncate(STAGE_PAGE);
    Ok(deals)
}

/// Deals newest first, for the agent tools: one stage or all, one owner or all; `before` is the
/// last id of the previous page. At most `limit` + 1 rows, so the caller can tell more exist.
pub fn deals_page(
    c: &Connection,
    stage: Option<i64>,
    owner: Option<&str>,
    before: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Deal>> {
    let mut st = c.prepare_cached(&format!(
        "{DEAL_SELECT} WHERE d.id < ?1 AND (?2 IS NULL OR d.stage_id = ?2) AND (?3 IS NULL OR d.owner_email = ?3)
         ORDER BY d.id DESC LIMIT ?4"
    ))?;
    st.query_map(
        params![before.unwrap_or(i64::MAX), stage, owner, limit as i64 + 1],
        deal_row,
    )?
    .collect()
}

pub struct BoardColumn {
    pub stage: Stage,
    pub deals: Vec<Deal>,
    /// One row per currency, aggregated in SQL over every deal in the stage.
    pub totals: Vec<(String, i64)>,
    /// Every deal in the stage, including the ones not drawn.
    pub count: i64,
    /// The last drawn card, which the next page starts after. Set only when more exist.
    pub next: Option<i64>,
}

/// One pipeline's columns, with every pipeline's id and name for the switcher.
pub struct Board {
    pub pipelines: Vec<(i64, String)>,
    pub pipeline: i64,
    /// Whether the pipeline holds anything at all, whatever the filter says.
    pub any: bool,
    pub columns: Vec<BoardColumn>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum DealSort {
    /// The order the cards were put in.
    #[default]
    Board,
    Newest,
    Oldest,
    Value,
    Name,
}

impl DealSort {
    /// The columns ordered by, and whether the largest comes first. The id is always last, so
    /// no two rows tie and a page can start after any one of them.
    fn keys(self) -> (&'static str, bool) {
        match self {
            DealSort::Board => ("s.position, d.position, d.id", false),
            DealSort::Newest => ("d.created_at, d.id", true),
            DealSort::Oldest => ("d.created_at, d.id", false),
            DealSort::Value => ("d.value_cents, d.id", true),
            DealSort::Name => ("lower(d.title), d.id", false),
        }
    }
}

/// What the board and the list are narrowed to.
#[derive(Default)]
pub struct DealFilter {
    /// Part of a title, or of the contact's name, email, phone or company.
    pub q: String,
    /// Empty means everyone; `__none` means unassigned; otherwise an exact staff email.
    pub owner: String,
    /// The contact's source; empty means any.
    pub source: String,
    /// A stage kind, `all`, or empty for the open ones.
    pub status: String,
    pub sort: DealSort,
}

impl DealFilter {
    pub fn shows(&self, kind: &str) -> bool {
        match self.status.as_str() {
            "all" => true,
            "" => kind == "open",
            status => kind == status,
        }
    }

    fn narrows(&self) -> bool {
        !self.q.is_empty() || !self.owner.is_empty() || !self.source.is_empty()
    }
}

/// Adds the search and filters to a query over `deals d` joined to `contacts c`.
fn deal_where(f: &DealFilter, sql: &mut String, args: &mut Vec<Value>) {
    if f.owner == "__none" {
        sql.push_str(" AND d.owner_email IS NULL");
    } else if !f.owner.is_empty() {
        sql.push_str(" AND d.owner_email = ?");
        args.push(Value::Text(f.owner.clone()));
    }
    if !f.source.is_empty() {
        sql.push_str(" AND c.source = ?");
        args.push(Value::Text(f.source.clone()));
    }
    if !f.q.is_empty() {
        sql.push_str(
            " AND (lower(d.title) LIKE lower(?) ESCAPE '\\' OR d.contact_id IN (SELECT c.id FROM contacts c WHERE 1",
        );
        args.push(Value::Text(like_query(&f.q)));
        let contacts = ContactFilter {
            q: f.q.clone(),
            state: "all".into(),
            ..Default::default()
        };
        contact_where(&contacts, sql, args);
        sql.push_str("))");
    }
}

/// At most `limit` opportunities of these stages in the filter's order, after the one `after`
/// names. One that is gone starts from the top.
pub fn deals_in(
    c: &Connection,
    stages: &[i64],
    f: &DealFilter,
    after: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<Deal>> {
    let (keys, desc) = f.sort.keys();
    // One stage needs no stage order, and leaving it out lets the index give the board order.
    let keys = match stages {
        [_] => keys.trim_start_matches("s.position, "),
        _ => keys,
    };
    let marks = vec!["?"; stages.len()].join(",");
    let mut sql = match stages {
        [_] => format!("{DEAL_SELECT} WHERE d.stage_id = ?"),
        _ => format!("{DEAL_SELECT} WHERE d.stage_id IN ({marks})"),
    };
    let mut args: Vec<Value> = stages.iter().map(|id| Value::Integer(*id)).collect();
    deal_where(f, &mut sql, &mut args);
    if let Some(after) = after {
        let than = if desc { "<" } else { ">" };
        sql.push_str(&format!(
            " AND (NOT EXISTS (SELECT 1 FROM deals WHERE id = ?) OR ({keys}) {than}
               (SELECT {keys} FROM deals d JOIN stages s ON s.id = d.stage_id WHERE d.id = ?))"
        ));
        args.extend([Value::Integer(after), Value::Integer(after)]);
    }
    let way = if desc { " DESC" } else { "" };
    let order = keys
        .split(", ")
        .map(|key| format!("{key}{way}"))
        .collect::<Vec<_>>()
        .join(", ");
    sql.push_str(&format!(" ORDER BY {order} LIMIT ?"));
    args.push(Value::Integer(limit as i64));
    let mut st = c.prepare(&sql)?;
    st.query_map(params_from_iter(args), deal_row)?.collect()
}

/// One pipeline's stages that the filter shows, with a page of cards each, and every
/// pipeline's id and name for the switcher. A pipeline that isn't there shows the first.
/// `cursors` holds (stage, last card) for stages being paged beyond their first page. Counts
/// and totals are SQL aggregates over everything the filter matches, so they stay honest no
/// matter which page is drawn. A closed stage in the open view has its count and no cards.
pub fn pipeline_board(
    c: &Connection,
    pipeline: Option<i64>,
    cursors: &[(i64, i64)],
    f: &DealFilter,
) -> rusqlite::Result<Board> {
    let pipelines = pipelines(c)?;
    let pipeline = pipeline
        .filter(|id| pipelines.iter().any(|p| p.0 == *id))
        .or_else(|| pipelines.first().map(|p| p.0))
        .unwrap_or(0);
    let mut stages = stage_list(c)?;
    stages.retain(|s| s.pipeline_id == pipeline);
    let mut aggregates =
        std::collections::BTreeMap::<i64, std::collections::BTreeMap<String, (i64, i64)>>::new();
    {
        let mut sql = String::from(
            "SELECT d.stage_id, d.currency, count(*), coalesce(sum(d.value_cents), 0) FROM deals d",
        );
        let mut args = Vec::new();
        if f.narrows() {
            sql.push_str(" JOIN contacts c ON c.id = d.contact_id WHERE 1");
            deal_where(f, &mut sql, &mut args);
        }
        sql.push_str(" GROUP BY d.stage_id, d.currency");
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(args), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (stage_id, currency, count, sum) = row?;
            aggregates
                .entry(stage_id)
                .or_default()
                .insert(currency, (count, sum));
        }
    }
    let any = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM deals d JOIN stages s ON s.id = d.stage_id
         WHERE s.pipeline_id = ?1)",
        [pipeline],
        |r| r.get(0),
    )?;
    let mut out = Vec::with_capacity(stages.len());
    for stage in stages {
        let slim = !f.shows(&stage.kind);
        if slim && !f.status.is_empty() {
            continue;
        }
        let mut deals = Vec::new();
        if !slim {
            let after = cursors.iter().find(|c| c.0 == stage.id).map(|c| c.1);
            deals = deals_in(c, &[stage.id], f, after, STAGE_PAGE + 1)?;
        }
        let next = if deals.len() > STAGE_PAGE {
            deals.truncate(STAGE_PAGE);
            deals.last().map(|last| last.id)
        } else {
            None
        };
        let by_currency = aggregates.remove(&stage.id).unwrap_or_default();
        let count = by_currency.values().map(|(n, _)| n).sum();
        let totals = by_currency
            .into_iter()
            .map(|(currency, (_, sum))| (currency, sum))
            .collect();
        out.push(BoardColumn {
            stage,
            deals,
            totals,
            count,
            next,
        });
    }
    Ok(Board {
        pipelines,
        pipeline,
        any,
        columns: out,
    })
}

/// Open tasks per opportunity, and unread messages per contact for one reader: one query each
/// for a whole page of cards.
pub fn card_counts(
    c: &Connection,
    deals: &[i64],
    contacts: &[i64],
    reader: &str,
) -> rusqlite::Result<(HashMap<i64, i64>, HashMap<i64, i64>)> {
    let tasks = c
        .prepare(
            "SELECT deal_id, count(*) FROM tasks
             WHERE deal_id IN (SELECT value FROM json_each(?1)) AND done_at IS NULL
             GROUP BY deal_id",
        )?
        .query_map([serde_json::json!(deals).to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let unread = c
        .prepare(
            "SELECT m.contact_id, count(*) FROM messages m
             LEFT JOIN conversation_reads r ON r.contact_id = m.contact_id AND r.user_email = ?2
             WHERE m.contact_id IN (SELECT value FROM json_each(?1)) AND m.direction = 'in'
               AND m.state = 'received' AND coalesce(m.flag, '') != 'stop'
               AND m.id > coalesce(r.last_read_message_id, 0)
             GROUP BY m.contact_id",
        )?
        .query_map(
            params![serde_json::json!(contacts).to_string(), reader],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok((tasks, unread))
}

#[derive(Clone)]
pub struct NewDeal {
    pub contact_id: i64,
    pub title: String,
    pub value_cents: i64,
    pub currency: String,
    pub stage_id: i64,
    pub owner_email: Option<String>,
}

#[derive(Clone)]
pub struct DealEdit {
    pub title: String,
    pub value_cents: i64,
    pub currency: String,
    pub owner_email: Option<String>,
}

pub enum DealWrite {
    Yes(i64),
    Missing,
    ContactMissing,
    StageMissing,
    OwnerUnknown,
}

pub(crate) fn owner_known(c: &Connection, owner: Option<&str>) -> rusqlite::Result<bool> {
    match owner {
        None => Ok(true),
        Some(email) => Ok(c
            .query_row("SELECT 1 FROM staff WHERE email = ?1", [email], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .is_some()),
    }
}

fn cause_of(actor: &str) -> &'static str {
    if actor.starts_with("agent:") || actor == "cx" || actor == "voice" {
        "agent"
    } else if ["form:", "booking:", "hook:"]
        .iter()
        .any(|p| actor.starts_with(p))
        || actor == "visit"
    {
        // A stranger on a form, a booking page, a webhook or the business's website.
        "form"
    } else if actor == "provider" {
        "inbound"
    } else if actor.starts_with("person:") {
        "person"
    } else {
        // The schedule, a workflow, an import, or an actor this build doesn't know: never a
        // person. An import starts no runs (`event`), and `engine::start_runs` holds the messages of
        // the last two for a person.
        "system"
    }
}

/// Who or what caused a write. A workflow step carries its run's cause and the chain's
/// depth, so a chain an agent or a form began never becomes a person's.
pub struct Origin<'a> {
    pub actor: &'a str,
    pub cause: &'a str,
    pub run_id: Option<i64>,
    pub depth: i64,
}

impl<'a> Origin<'a> {
    /// The start of a chain: a person, an agent, a form or the system acting directly.
    pub fn of(actor: &'a str) -> Origin<'a> {
        Origin {
            actor,
            cause: cause_of(actor),
            run_id: None,
            depth: 0,
        }
    }
}

/// Writes an event and, in the same transaction, starts the runs it triggers. An import's starts none.
pub fn event(
    c: &Connection,
    kind: &str,
    contact_id: i64,
    deal_id: Option<i64>,
    data: String,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO events (type, contact_id, deal_id, data, actor, cause, cause_run_id, depth, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            kind,
            contact_id,
            deal_id,
            data,
            by.actor,
            by.cause,
            by.run_id,
            by.depth,
            now
        ],
    )?;
    let id = c.last_insert_rowid();
    // Moving a list in starts no workflow and moves no waiting one on.
    if !by.actor.starts_with("import:") {
        crate::engine::start_runs(c, id, now)?;
    }
    Ok(id)
}

pub fn add_deal(c: &Connection, n: &NewDeal, actor: &str, now: i64) -> rusqlite::Result<DealWrite> {
    let tx = unit(c)?;
    let write = add_deal_in(&tx, n, &Origin::of(actor), now)?;
    tx.commit()?;
    Ok(write)
}

/// `add_deal` inside a transaction the caller already holds. A refusal writes nothing.
pub fn add_deal_in(
    tx: &Connection,
    n: &NewDeal,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<DealWrite> {
    if contact(tx, n.contact_id)?.is_none() {
        return Ok(DealWrite::ContactMissing);
    }
    let Some(stage) = stage(tx, n.stage_id)? else {
        return Ok(DealWrite::StageMissing);
    };
    if !owner_known(tx, n.owner_email.as_deref())? {
        return Ok(DealWrite::OwnerUnknown);
    }
    let position: f64 = tx.query_row(
        "SELECT coalesce(max(position), 0.0) + 1024.0 FROM deals WHERE stage_id = ?1",
        [n.stage_id],
        |r| r.get(0),
    )?;
    let closed = (stage.kind != "open").then_some(now);
    tx.execute(
        "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, owner_email, position, created_at, updated_at, closed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
        params![
            n.contact_id,
            n.title,
            n.value_cents,
            n.currency,
            n.stage_id,
            n.owner_email,
            position,
            now,
            closed
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, n.contact_id],
    )?;
    event(
        tx,
        "deal_created",
        n.contact_id,
        Some(id),
        format!(
            "{{\"stage\":{},\"pipeline\":{},\"toKind\":\"{}\"}}",
            n.stage_id, stage.pipeline_id, stage.kind
        ),
        by,
        now,
    )?;
    activity(
        tx,
        by.actor,
        "created deal",
        &format!("deal:{id}"),
        &n.title,
        now,
    )?;
    Ok(DealWrite::Yes(id))
}

pub enum DealUpdate {
    Yes,
    Missing,
    OwnerUnknown,
}

pub fn update_deal(
    c: &Connection,
    id: i64,
    n: &DealEdit,
    actor: &str,
    now: i64,
) -> rusqlite::Result<DealUpdate> {
    let tx = unit(c)?;
    let Some(old) = deal(&tx, id)? else {
        return Ok(DealUpdate::Missing);
    };
    let unchanged = old.owner_email.as_deref() == n.owner_email.as_deref();
    if !unchanged && !owner_known(&tx, n.owner_email.as_deref())? {
        return Ok(DealUpdate::OwnerUnknown);
    }
    tx.execute(
        "UPDATE deals SET title = ?1, value_cents = ?2, currency = ?3, owner_email = ?4, updated_at = ?5
         WHERE id = ?6",
        params![n.title, n.value_cents, n.currency, n.owner_email, now, id],
    )?;
    tx.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, old.contact_id],
    )?;
    let owner = |o: &Option<String>| o.clone().unwrap_or_else(|| "(empty)".into());
    let changed: Vec<(&str, String, String)> = [
        ("title", old.title.clone(), n.title.clone()),
        (
            "value",
            crate::web::money_record(old.value_cents, &old.currency),
            crate::web::money_record(n.value_cents, &n.currency),
        ),
        ("owner", owner(&old.owner_email), owner(&n.owner_email)),
    ]
    .into_iter()
    .filter(|(_, from, to)| from != to)
    .collect();
    let object = format!("deal:{id}");
    // As for a contact: an agent's change keeps what it replaced, one line a field.
    if cause_of(actor) == "agent" {
        for (field, from, to) in &changed {
            let detail = format!("{field}: {from} → {to}");
            activity(&tx, actor, "edited deal", &object, &detail, now)?;
        }
    } else if !changed.is_empty() {
        let fields: Vec<&str> = changed.iter().map(|c| c.0).collect();
        activity(&tx, actor, "edited deal", &object, &fields.join(", "), now)?;
    }
    tx.commit()?;
    Ok(DealUpdate::Yes)
}

pub enum MoveResult {
    Yes,
    Missing,
    StageMissing,
    BeforeMissing,
}

fn renumber_stage_order(tx: &Connection, order: &[i64]) -> rusqlite::Result<()> {
    for (i, id) in order.iter().enumerate() {
        tx.execute(
            "UPDATE deals SET position = ?1 WHERE id = ?2",
            params![((i + 1) * 1024) as f64, id],
        )?;
    }
    Ok(())
}

/// Moves a deal inside one serialized database transaction. Requests may race outside, but the
/// single connection orders them; each transaction leaves positions strictly ordered.
pub fn move_deal(
    c: &Connection,
    id: i64,
    stage_id: i64,
    before: Option<i64>,
    after: Option<i64>,
    actor: &str,
    now: i64,
) -> rusqlite::Result<MoveResult> {
    let tx = unit(c)?;
    let moved = move_deal_in(&tx, id, stage_id, before, after, &Origin::of(actor), now)?;
    tx.commit()?;
    Ok(moved)
}

/// `move_deal` inside a transaction the caller already holds. Every refusal comes before
/// any write.
pub fn move_deal_in(
    tx: &Connection,
    id: i64,
    stage_id: i64,
    before: Option<i64>,
    after: Option<i64>,
    by: &Origin,
    now: i64,
) -> rusqlite::Result<MoveResult> {
    const CLOSE_GAP: f64 = 0.000001;
    let Some(moving) = deal(tx, id)? else {
        return Ok(MoveResult::Missing);
    };
    let Some(target) = stage(tx, stage_id)? else {
        return Ok(MoveResult::StageMissing);
    };
    let mut rows: Vec<(i64, f64)> = {
        let mut st = tx.prepare(
            "SELECT id, position FROM deals WHERE stage_id = ?1 AND id != ?2 ORDER BY position, id",
        )?;
        st.query_map(params![stage_id, id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let before_index = if let Some(before_id) = before {
        if before_id == id {
            return Ok(MoveResult::BeforeMissing);
        }
        let Some(index) = rows.iter().position(|(row_id, _)| *row_id == before_id) else {
            return Ok(MoveResult::BeforeMissing);
        };
        Some(index)
    } else {
        None
    };
    let after_index = if before_index.is_none() {
        if let Some(after_id) = after {
            if after_id == id {
                return Ok(MoveResult::BeforeMissing);
            }
            let Some(index) = rows.iter().position(|(row_id, _)| *row_id == after_id) else {
                return Ok(MoveResult::BeforeMissing);
            };
            Some(index + 1)
        } else {
            None
        }
    } else {
        None
    };
    let insert_index = before_index.or(after_index).unwrap_or(rows.len());
    let next = rows.get(insert_index).map(|(_, p)| *p);
    let prev = insert_index
        .checked_sub(1)
        .and_then(|i| rows.get(i))
        .map(|(_, p)| *p);
    let mut position = match (prev, next) {
        (Some(prev), Some(next)) => prev + (next - prev) / 2.0,
        (None, Some(next)) => next / 2.0,
        (Some(prev), None) => prev + 1024.0,
        (None, None) => 1024.0,
    };
    let close_gap = next.is_some_and(|next| next - prev.unwrap_or(0.0) < CLOSE_GAP);
    if close_gap {
        rows.insert(insert_index, (id, 0.0));
    }
    let closed = if target.kind == "open" {
        None
    } else {
        Some(moving.closed_at.unwrap_or(now))
    };
    tx.execute(
        "UPDATE deals SET stage_id = ?1, position = ?2, closed_at = ?3, updated_at = ?4 WHERE id = ?5",
        params![stage_id, position, closed, now, id],
    )?;
    if close_gap {
        let order: Vec<i64> = rows.drain(..).map(|(row_id, _)| row_id).collect();
        renumber_stage_order(tx, &order)?;
        position = ((insert_index + 1) * 1024) as f64;
    }
    // A new place in the same stage is not a move: workflows and webhooks hear nothing.
    if moving.stage_id == stage_id {
        return Ok(MoveResult::Yes);
    }
    tx.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, moving.contact_id],
    )?;
    // The kinds are kept so that reports still count it when the stages are gone.
    let from_kind = stage(tx, moving.stage_id)?.map_or_else(String::new, |s| s.kind);
    event(
        tx,
        "deal_moved",
        moving.contact_id,
        Some(id),
        format!(
            "{{\"fromStage\":{},\"toStage\":{},\"position\":{position},\"fromKind\":\"{from_kind}\",\"toKind\":\"{}\"}}",
            moving.stage_id, stage_id, target.kind
        ),
        by,
        now,
    )?;
    activity(
        tx,
        by.actor,
        "moved deal",
        &format!("deal:{id}"),
        &format!(
            "{} from {} to {}",
            moving.title, moving.stage_label, target.label
        ),
        now,
    )?;
    Ok(MoveResult::Yes)
}

pub struct DealView {
    pub deal: Deal,
    pub notes: Vec<TimelineRow>,
    pub tasks: Vec<Task>,
    pub task_count: i64,
    /// The key after the last shown task, when more exist.
    pub task_next: Option<TaskCursor>,
    pub time_zone: String,
    pub staff: Vec<StaffRow>,
    /// Staff and agents, to name who wrote each note.
    pub names: Vec<StaffRow>,
}

pub fn deal_view(
    c: &Connection,
    id: i64,
    task_from: Option<TaskCursor>,
) -> rusqlite::Result<Option<DealView>> {
    let Some(deal) = deal(c, id)? else {
        return Ok(None);
    };
    let notes = {
        let mut st = c.prepare_cached(
            "SELECT 'note', id, created_at, author, body, NULL, 2 FROM notes
             WHERE deal_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 30",
        )?;
        st.query_map([id], |r| {
            Ok(TimelineRow {
                kind: r.get(0)?,
                id: r.get(1)?,
                at: r.get(2)?,
                actor: r.get(3)?,
                text: r.get(4)?,
                action: r.get(5)?,
                sort: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let (tasks, task_count, task_next) = deal_tasks(c, id, task_from)?;
    Ok(Some(DealView {
        deal,
        notes,
        tasks,
        task_count,
        task_next,
        time_zone: setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
        staff: staff_list(c)?,
        names: names_list(c)?,
    }))
}

pub fn add_deal_note(
    c: &Connection,
    deal_id: i64,
    body: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = unit(c)?;
    let Some(deal) = deal(&tx, deal_id)? else {
        return Ok(false);
    };
    tx.execute(
        "INSERT INTO notes (contact_id, deal_id, body, author, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![deal.contact_id, deal_id, body, actor, now],
    )?;
    tx.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, deal.contact_id],
    )?;
    activity(
        &tx,
        actor,
        "added note",
        &format!("deal:{deal_id}"),
        "",
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

pub struct Task {
    pub id: i64,
    pub contact_id: Option<i64>,
    pub deal_id: Option<i64>,
    pub title: String,
    pub due_date: Option<String>,
    pub owner_email: Option<String>,
    pub done_at: Option<i64>,
    pub created_by: String,
    pub created_at: i64,
    pub contact_first_name: String,
    pub contact_last_name: String,
    pub contact_email: Option<String>,
    pub contact_phone: Option<String>,
    pub deal_title: Option<String>,
    pub body: String,
}

fn task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        contact_id: r.get(1)?,
        deal_id: r.get(2)?,
        title: r.get(3)?,
        due_date: r.get(4)?,
        owner_email: r.get(5)?,
        done_at: r.get(6)?,
        created_by: r.get(7)?,
        created_at: r.get(8)?,
        contact_first_name: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        contact_last_name: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        contact_email: r.get(11)?,
        contact_phone: r.get(12)?,
        deal_title: r.get(13)?,
        body: r.get(14)?,
    })
}

const TASK_SELECT: &str =
    "SELECT t.id, t.contact_id, t.deal_id, t.title, t.due_date, t.owner_email,
       t.done_at, t.created_by, t.created_at,
       c.first_name, c.last_name, c.email, c.phone, d.title, t.body
       FROM tasks t
       LEFT JOIN contacts c ON c.id = t.contact_id
       LEFT JOIN deals d ON d.id = t.deal_id";

/// Today's drawn page. Count covers every open task due today or earlier, not only the page.
pub const TASK_PAGE: usize = 50;
/// Task lists in inspectors are capped the way the board's cards are.
pub const SIDE_TASK_PAGE: usize = 25;

pub struct TodayTasks {
    pub tasks: Vec<Task>,
    pub count: i64,
    pub next: Option<(String, i64)>,
}

/// Open tasks due on or before `today`, oldest first, then those with no date: nothing else would
/// ever bring those back. ISO calendar dates order lexically, and "no date" sorts as `UNDATED`.
/// `from` is the (due_date, id) keyset cursor after the previous page.
// shortcut: reads every task to find the undated ones; give them an index if Today gets slow.
pub fn today_tasks(
    c: &Connection,
    today: &str,
    from: Option<(String, i64)>,
) -> rusqlite::Result<TodayTasks> {
    // An archived contact's tasks wait for it to come back.
    const OPEN: &str = "t.done_at IS NULL AND (t.due_date IS NULL OR t.due_date <= ?1)
         AND NOT EXISTS (SELECT 1 FROM contacts a WHERE a.id = t.contact_id AND a.archived_at IS NOT NULL)";
    let count: i64 = c.query_row(
        &format!("SELECT count(*) FROM tasks t WHERE {OPEN}"),
        [today],
        |r| r.get(0),
    )?;
    let due = format!("coalesce(t.due_date, '{UNDATED}')");
    let mut sql = format!("{TASK_SELECT} WHERE {OPEN}");
    let mut args = vec![Value::Text(today.to_owned())];
    if let Some((due_from, id)) = from {
        sql.push_str(&format!(" AND ({due}, t.id) > (?2, ?3)"));
        args.push(Value::Text(due_from));
        args.push(Value::Integer(id));
    }
    sql.push_str(&format!(" ORDER BY {due}, t.id LIMIT ?"));
    args.push(Value::Integer(TASK_PAGE as i64 + 1));
    let mut st = c.prepare(&sql)?;
    let mut tasks = st
        .query_map(params_from_iter(args), task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if tasks.len() > TASK_PAGE {
        tasks.truncate(TASK_PAGE);
        tasks.last().map(|task| {
            let due = task.due_date.clone().unwrap_or_else(|| UNDATED.into());
            (due, task.id)
        })
    } else {
        None
    };
    Ok(TodayTasks { tasks, count, next })
}

/// A date after every real one.
const UNDATED: &str = "9999-12-31";

pub struct TaskFilter<'a> {
    pub contact: Option<i64>,
    pub deal: Option<i64>,
    pub owner: Option<&'a str>,
    pub done: bool,
    /// The last id of the page before.
    pub before: Option<i64>,
}

/// The question `tasks_page` asks. It names only the filters sent, so an index answers each:
/// "?3 IS NULL OR" would read the whole table.
pub fn tasks_sql(f: &TaskFilter) -> String {
    let mut only = String::new();
    for (sent, term) in [
        (f.contact.is_some(), " AND t.contact_id = ?3"),
        (f.deal.is_some(), " AND t.deal_id = ?4"),
        (f.owner.is_some(), " AND t.owner_email = ?5"),
    ] {
        if sent {
            only += term;
        }
    }
    format!(
        "{TASK_SELECT} WHERE t.id < ?1 AND (t.done_at IS NOT NULL) = ?2{only}
         ORDER BY t.id DESC LIMIT ?6"
    )
}

/// Tasks newest first, with a row more when there is another page.
pub fn tasks_page(c: &Connection, f: &TaskFilter, limit: usize) -> rusqlite::Result<Vec<Task>> {
    let mut st = c.prepare_cached(&tasks_sql(f))?;
    st.query_map(
        params![
            f.before.unwrap_or(i64::MAX),
            f.done,
            f.contact,
            f.deal,
            f.owner,
            limit as i64 + 1
        ],
        task_row,
    )?
    .collect()
}

pub fn task(c: &Connection, id: i64) -> rusqlite::Result<Option<Task>> {
    c.query_row(&format!("{TASK_SELECT} WHERE t.id = ?1"), [id], task_row)
        .optional()
}

/// The sort key of a task in a contact or deal list: open before done, dated
/// before undated, earliest due first, newest first inside the same date.
/// Undated rows use a date after every real one so the keyset tuple never carries NULL.
pub type TaskCursor = (i64, i64, String, i64);

const TASK_ORDER: &str =
    "t.done_at IS NOT NULL, t.due_date IS NULL, coalesce(t.due_date, '9999-12-31'), -t.id";

fn keyset_task_page(
    c: &Connection,
    parent_column: &str,
    parent_id: i64,
    from: Option<TaskCursor>,
) -> rusqlite::Result<(Vec<Task>, i64, Option<TaskCursor>)> {
    let count: i64 = c.query_row(
        &format!("SELECT count(*) FROM tasks WHERE {parent_column} = ?1"),
        [parent_id],
        |r| r.get(0),
    )?;
    let mut sql = format!("{TASK_SELECT} WHERE t.{parent_column} = ?1");
    let mut args = vec![Value::Integer(parent_id)];
    if let Some((done, undated, due, negative_id)) = from {
        sql.push_str(&format!(" AND ({TASK_ORDER}) > (?2, ?3, ?4, ?5)"));
        args.push(Value::Integer(done));
        args.push(Value::Integer(undated));
        args.push(Value::Text(due));
        args.push(Value::Integer(negative_id));
    }
    sql.push_str(&format!(
        " ORDER BY {TASK_ORDER} LIMIT {}",
        SIDE_TASK_PAGE + 1
    ));
    let mut st = c.prepare(&sql)?;
    let mut tasks = st
        .query_map(params_from_iter(args), task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if tasks.len() > SIDE_TASK_PAGE {
        tasks.truncate(SIDE_TASK_PAGE);
        tasks.last().map(|task| {
            (
                i64::from(task.done_at.is_some()),
                i64::from(task.due_date.is_none()),
                task.due_date.clone().unwrap_or_else(|| "9999-12-31".into()),
                -task.id,
            )
        })
    } else {
        None
    };
    Ok((tasks, count, next))
}

/// Open tasks first, undated after dated ones, then finished tasks. The vector is one page;
/// the count is the real total.
pub fn contact_tasks(
    c: &Connection,
    contact_id: i64,
    from: Option<TaskCursor>,
) -> rusqlite::Result<(Vec<Task>, i64, Option<TaskCursor>)> {
    keyset_task_page(c, "contact_id", contact_id, from)
}

pub fn deal_tasks(
    c: &Connection,
    deal_id: i64,
    from: Option<TaskCursor>,
) -> rusqlite::Result<(Vec<Task>, i64, Option<TaskCursor>)> {
    keyset_task_page(c, "deal_id", deal_id, from)
}

#[derive(Clone)]
pub struct NewTask {
    pub title: String,
    pub due_date: Option<String>,
    pub owner_email: Option<String>,
    /// More about it, from a workflow; empty for one a person or an agent adds.
    pub body: String,
}

/// The longest task description, in characters.
pub const TASK_BODY: usize = 2_000;

pub enum TaskWrite {
    Yes(i64),
    ParentMissing,
    OwnerUnknown,
}

pub(crate) fn add_task_inner(
    c: &Connection,
    contact_id: i64,
    deal_id: Option<i64>,
    n: &NewTask,
    actor: &str,
    now: i64,
) -> rusqlite::Result<i64> {
    c.execute(
        "INSERT INTO tasks (contact_id, deal_id, title, due_date, owner_email, created_by, created_at, body)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![contact_id, deal_id, n.title, n.due_date, n.owner_email, actor, now, n.body],
    )?;
    let id = c.last_insert_rowid();
    c.execute(
        "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
        params![now, contact_id],
    )?;
    let object = match deal_id {
        Some(deal) => format!("deal:{deal}"),
        None => format!("contact:{contact_id}"),
    };
    activity(c, actor, "created task", &object, &n.title, now)?;
    Ok(id)
}

pub fn add_contact_task(
    c: &Connection,
    contact_id: i64,
    n: &NewTask,
    actor: &str,
    now: i64,
) -> rusqlite::Result<TaskWrite> {
    let tx = unit(c)?;
    if contact(&tx, contact_id)?.is_none() {
        return Ok(TaskWrite::ParentMissing);
    }
    if !owner_known(&tx, n.owner_email.as_deref())? {
        return Ok(TaskWrite::OwnerUnknown);
    }
    let id = add_task_inner(&tx, contact_id, None, n, actor, now)?;
    tx.commit()?;
    Ok(TaskWrite::Yes(id))
}

pub fn add_deal_task(
    c: &Connection,
    deal_id: i64,
    n: &NewTask,
    actor: &str,
    now: i64,
) -> rusqlite::Result<TaskWrite> {
    let tx = unit(c)?;
    let Some(deal) = deal(&tx, deal_id)? else {
        return Ok(TaskWrite::ParentMissing);
    };
    if !owner_known(&tx, n.owner_email.as_deref())? {
        return Ok(TaskWrite::OwnerUnknown);
    }
    let id = add_task_inner(&tx, deal.contact_id, Some(deal_id), n, actor, now)?;
    tx.commit()?;
    Ok(TaskWrite::Yes(id))
}

pub fn set_task_done(
    c: &Connection,
    id: i64,
    done: bool,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = unit(c)?;
    let Some(task) = task(&tx, id)? else {
        return Ok(false);
    };
    let already = task.done_at.is_some();
    if already == done {
        return Ok(true);
    }
    tx.execute(
        "UPDATE tasks SET done_at = ?1 WHERE id = ?2",
        params![done.then_some(now), id],
    )?;
    if let Some(contact_id) = task.contact_id {
        tx.execute(
            "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
            params![now, contact_id],
        )?;
    }
    let object = match task.deal_id {
        Some(deal) => format!("deal:{deal}"),
        None => task
            .contact_id
            .map(|contact| format!("contact:{contact}"))
            .unwrap_or_else(|| format!("task:{id}")),
    };
    activity(
        &tx,
        actor,
        if done {
            "finished task"
        } else {
            "reopened task"
        },
        &object,
        &task.title,
        now,
    )?;
    tx.commit()?;
    Ok(true)
}

pub fn setting(c: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
}

pub fn set_setting(c: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_job_left_read_only_does_not_stop_the_next_from_writing() {
        let db = Db::start(Connection::open_in_memory().unwrap());
        db.call(|c| c.execute_batch("CREATE TABLE t (x); PRAGMA query_only = ON;"))
            .await
            .unwrap();
        db.call(|c| c.execute("INSERT INTO t VALUES (1)", []))
            .await
            .unwrap();
    }

    #[test]
    fn delete_journal_fallback_is_used_when_wal_is_unavailable() {
        let unique = format!(
            "highwest-journal-test-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        let mode: String = {
            let c = open_inner(&path, false).unwrap();
            c.query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap()
        };
        let _ = std::fs::remove_file(path);
        assert_eq!(mode, "delete");
    }
}
