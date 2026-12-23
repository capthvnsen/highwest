//! The "Webhook received" trigger: each workflow's secret address, what a post to it may hold,
//! its limits, and what a post does. The public path itself is `public`; the contact is found as
//! a form's sender is (`inbox`); a run starts from one `webhook` event (`engine`).
//!
//! The address is a password. It is kept apart from the definition, so nothing that reads a
//! definition sees it, and nothing here logs.

use crate::db::{self, Origin};
use crate::inbox::{self, Posted};
use crate::webstep;
use axum::http::StatusCode;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const BODY_CAP: usize = 16 * 1024;
/// Posts a minute one address takes, and all of them together. Counted before anything is read.
pub const PER_MINUTE: u32 = 120;
pub const APP_MINUTE: u32 = 240;
/// Posts being read or applied at once, apart from provider webhooks so none of them wait.
pub const IN_FLIGHT: usize = 8;

const FIELDS: usize = 100;
const DEPTH: usize = 5;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
pub const PER_HOUR: i64 = 1_000;
const APP_HOUR: i64 = 2_000;
const PER_DAY: i64 = 5_000;
const APP_DAY: i64 = 10_000;
/// The same bytes to the same address within this are one post.
const REPEAT: i64 = 10 * MINUTE;
const EXAMPLE_KEPT: i64 = 7 * DAY;
/// Posts of one workflow waiting for a person, and how long each waits.
const REVIEWS: i64 = 100;
const REVIEWS_KEPT: i64 = 30 * DAY;
/// Bytes of saved values one post keeps, inside its event's 4,096.
const MAX_VALUES: usize = 4_000;
pub const TODAY_REVIEWS: i64 = 25;

/// The webhook trigger of a definition.
pub fn trigger(def: &Value) -> Option<&Value> {
    def["triggers"]
        .as_array()?
        .iter()
        .find(|t| t["type"] == "webhook")
}

/// Gives a workflow its address the first time it needs one. It keeps it from then on.
pub fn ensure(c: &Connection, workflow: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO workflow_hooks (workflow_id, key) VALUES (?1, ?2)
         ON CONFLICT (workflow_id) DO NOTHING",
        params![workflow, inbox::random_key()],
    )?;
    Ok(())
}

/// What the trigger panel shows of a workflow's address. Never the address itself to anyone
/// but an admin: `key` is asked for apart.
#[derive(Default)]
pub struct Panel {
    /// Where each field of the last post or pasted example is, and what it held.
    pub rows: Vec<(String, String)>,
    pub unmatched: i64,
}

pub fn panel(c: &Connection, workflow: i64) -> rusqlite::Result<Panel> {
    let found: Option<(Option<String>, i64)> = c
        .query_row(
            "SELECT example, unmatched FROM workflow_hooks WHERE workflow_id = ?1",
            [workflow],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (example, unmatched) = found.unwrap_or_default();
    Ok(Panel {
        rows: example
            .and_then(|e| serde_json::from_str(&e).ok())
            .unwrap_or_default(),
        unmatched,
    })
}

pub fn key_of(c: &Connection, workflow: i64) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT key FROM workflow_hooks WHERE workflow_id = ?1",
        [workflow],
        |r| r.get(0),
    )
    .optional()
}

fn workflow_of(c: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT workflow_id FROM workflow_hooks WHERE key = ?1",
        [key],
        |r| r.get(0),
    )
    .optional()
}

pub fn exists(c: &Connection, key: &str) -> rusqlite::Result<bool> {
    Ok(workflow_of(c, key)?.is_some())
}

/// A new address; the old one is gone with the same write. The old and the new.
pub fn rotate(
    c: &Connection,
    workflow: i64,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Option<(String, String)>> {
    let tx = c.unchecked_transaction()?;
    let Some(old) = key_of(&tx, workflow)? else {
        return Ok(None);
    };
    let new = inbox::random_key();
    tx.execute(
        "UPDATE workflow_hooks SET key = ?1 WHERE workflow_id = ?2",
        params![new, workflow],
    )?;
    db::activity(
        &tx,
        actor,
        "made a new webhook address",
        &format!("workflow:{workflow}"),
        "",
        now,
    )?;
    tx.commit()?;
    Ok(Some((old, new)))
}

/// Whether every value has room: at most `DEPTH` names deep and `FIELDS` values in all.
fn within(v: &Value, depth: usize, left: &mut usize) -> bool {
    let mut children: Box<dyn Iterator<Item = &Value>> = match v {
        Value::Object(o) => Box::new(o.values()),
        Value::Array(a) => Box::new(a.iter()),
        _ => return true,
    };
    children.all(|child| {
        let Some(rest) = left.checked_sub(1) else {
            return false;
        };
        *left = rest;
        depth < DEPTH && within(child, depth + 1, left)
    })
}

/// What a post said: a JSON object, or a form's fields with the first value of each.
pub fn parse(content_type: &str, body: &[u8]) -> Result<Value, StatusCode> {
    let kind = content_type.split(';').next().unwrap_or("").trim();
    let value = if kind.eq_ignore_ascii_case("application/json") {
        serde_json::from_slice::<Value>(body)
            .ok()
            .filter(Value::is_object)
            .ok_or(StatusCode::BAD_REQUEST)?
    } else if kind.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        let mut fields = Map::new();
        for (n, (k, v)) in form_urlencoded::parse(body).enumerate() {
            if n >= FIELDS {
                return Err(StatusCode::BAD_REQUEST);
            }
            fields
                .entry(k.into_owned())
                .or_insert_with(|| v.into_owned().into());
        }
        fields.into()
    } else {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    };
    let mut left = FIELDS;
    if within(&value, 0, &mut left) {
        Ok(value)
    } else {
        Err(StatusCode::BAD_REQUEST)
    }
}

/// What became of a post.
pub enum Got {
    /// No workflow has this address.
    Gone,
    /// Taken in, whatever it then did.
    Taken,
    /// Past a limit: dropped, and counted.
    Limited,
}

/// Posts turned away, for Today's line. The count starts again after a quiet day.
fn dropped(c: &Connection, workflow: i64, n: i64, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE workflow_hooks SET
           dropped = CASE WHEN dropped_at > ?1 THEN dropped ELSE 0 END + ?2, dropped_at = ?3
         WHERE workflow_id = ?4",
        params![now - DAY, n, now, workflow],
    )?;
    Ok(())
}

/// Counts a post that could not be read, and keeps nothing of it. The count starts again after a
/// quiet day.
pub fn unread(c: &Connection, key: &str, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE workflow_hooks SET
           unread = CASE WHEN unread_at > ?1 THEN unread ELSE 0 END + 1, unread_at = ?2
         WHERE key = ?3",
        params![now - DAY, now, key],
    )?;
    Ok(())
}

/// Counts posts the minute's limit turned away before they were read.
pub fn turned_away(c: &Connection, key: &str, n: i64, now: i64) -> rusqlite::Result<()> {
    match workflow_of(c, key)? {
        Some(workflow) => dropped(c, workflow, n, now),
        None => Ok(()),
    }
}

// shortcut: old rows go when the next post arrives, so a quiet workflow keeps its last example a
// little longer; sweep on a timer if that ever matters.
fn forget(c: &Connection, now: i64) -> rusqlite::Result<()> {
    c.execute("DELETE FROM hook_posts WHERE at <= ?1", [now - DAY])?;
    c.execute(
        "UPDATE workflow_hooks SET example = NULL, example_at = NULL WHERE example_at <= ?1",
        [now - EXAMPLE_KEPT],
    )?;
    c.execute(
        "DELETE FROM hook_reviews WHERE received_at <= ?1",
        [now - REVIEWS_KEPT],
    )?;
    Ok(())
}

/// Keeps the fields of a post, or of a pasted example, for choosing from. A field that repeats
/// the address is left out.
fn keep(c: &Connection, workflow: i64, key: &str, post: &Value, now: i64) -> rusqlite::Result<()> {
    let rows = webstep::example_rows(post, &[key.to_owned()]);
    c.execute(
        "UPDATE workflow_hooks SET example = ?1, example_at = ?2 WHERE workflow_id = ?3",
        params![json!(rows).to_string(), now, workflow],
    )?;
    Ok(())
}

pub fn paste(c: &Connection, workflow: i64, post: &Value, now: i64) -> rusqlite::Result<()> {
    let tx = c.unchecked_transaction()?;
    ensure(&tx, workflow)?;
    if let Some(key) = key_of(&tx, workflow)? {
        keep(&tx, workflow, &key, post, now)?;
    }
    tx.commit()
}

/// Made-up values for what a definition's webhook would save from the example, for tests. The
/// example is the last real post, so only its field names are used: a test shows nobody's data.
pub fn example_values(
    c: &Connection,
    workflow: i64,
    def: &Value,
) -> rusqlite::Result<Map<String, Value>> {
    let Some(t) = trigger(def) else {
        return Ok(Map::new());
    };
    let rows = panel(c, workflow)?.rows;
    let links = webstep::team_links(def);
    Ok(webstep::saves(t)
        .filter_map(|(name, path)| {
            rows.iter().find(|(p, _)| p == path)?;
            let sample = if links.contains(&name) {
                "https://example.com/sample".to_owned()
            } else {
                format!("Sample {name}")
            };
            Some((name.to_owned(), sample.into()))
        })
        .collect())
}

/// The webhook trigger of the published version, while the workflow is on.
fn live(c: &Connection, workflow: i64) -> rusqlite::Result<Option<Value>> {
    let def: Option<String> = c
        .query_row(
            "SELECT v.definition FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id
             WHERE w.id = ?1 AND w.state = 'on'",
            [workflow],
            |r| r.get(0),
        )
        .optional()?;
    Ok(def
        .and_then(|d| serde_json::from_str::<Value>(&d).ok())
        .and_then(|d| trigger(&d).cloned()))
}

fn over(c: &Connection, workflow: i64, now: i64) -> rusqlite::Result<bool> {
    for (since, own, all) in [(HOUR, PER_HOUR, APP_HOUR), (DAY, PER_DAY, APP_DAY)] {
        let full: bool = c.query_row(
            "SELECT (SELECT count(*) FROM hook_posts WHERE workflow_id = ?1 AND at > ?2) >= ?3
                 OR (SELECT count(*) FROM hook_posts WHERE at > ?2) >= ?4",
            params![workflow, now - since, own, all],
            |r| r.get(0),
        )?;
        if full {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One post to an address, in one transaction. `lost` counts posts turned away since the last.
pub fn receive(
    c: &Connection,
    key: &str,
    body: &[u8],
    post: &Value,
    lost: i64,
    now: i64,
) -> rusqlite::Result<Got> {
    let tx = c.unchecked_transaction()?;
    let Some(workflow) = workflow_of(&tx, key)? else {
        return Ok(Got::Gone);
    };
    forget(&tx, now)?;
    if lost > 0 {
        dropped(&tx, workflow, lost, now)?;
    }
    // Off or unpublished: the post is only an example to build from.
    let Some(trigger) = live(&tx, workflow)? else {
        keep(&tx, workflow, key, post, now)?;
        tx.commit()?;
        return Ok(Got::Taken);
    };
    // Before the limits: a post nothing happens with uses none of them up.
    if !webstep::passes(&trigger, post) {
        keep(&tx, workflow, key, post, now)?;
        unmatched(&tx, workflow)?;
        tx.commit()?;
        return Ok(Got::Taken);
    }
    let digest = Sha256::digest(body);
    let repeat: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM hook_posts WHERE workflow_id = ?1 AND at > ?2 AND digest = ?3)",
        params![workflow, now - REPEAT, digest.as_slice()],
        |r| r.get(0),
    )?;
    if repeat {
        tx.commit()?;
        return Ok(Got::Taken);
    }
    if over(&tx, workflow, now)? {
        dropped(&tx, workflow, 1, now)?;
        tx.commit()?;
        return Ok(Got::Limited);
    }
    tx.execute(
        "INSERT INTO hook_posts (workflow_id, digest, at) VALUES (?1, ?2, ?3)",
        params![workflow, digest.as_slice(), now],
    )?;
    keep(&tx, workflow, key, post, now)?;
    apply(&tx, workflow, key, &trigger, post, now)?;
    tx.commit()?;
    Ok(Got::Taken)
}

/// A post that made no contact and no run.
fn unmatched(c: &Connection, workflow: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE workflow_hooks SET unmatched = unmatched + 1 WHERE workflow_id = ?1",
        [workflow],
    )?;
    Ok(())
}

/// Finds the contact the post names and starts from it, or leaves it for a person.
fn apply(
    c: &Connection,
    workflow: i64,
    key: &str,
    trigger: &Value,
    post: &Value,
    now: i64,
) -> rusqlite::Result<()> {
    let secrets = [key.to_owned()];
    let said: Map<String, Value> = ["name", "email", "phone", "lastName", "company"]
        .into_iter()
        .filter_map(|field| {
            let v = post.pointer(trigger[field].as_str()?)?;
            if !(v.is_string() || v.is_number()) {
                return None;
            }
            Some((
                field.to_owned(),
                webstep::plain(v, usize::MAX, &secrets)?.into(),
            ))
        })
        .collect();
    let saves: Vec<(String, String)> = webstep::saves(trigger)
        .map(|(name, path)| (name.to_owned(), path.to_owned()))
        .collect();
    let def = json!({ "triggers": [trigger] });
    let links = webstep::team_links(&def);
    let saved = webstep::picked(&saves, &links, post, &secrets, MAX_VALUES).unwrap_or_default();
    let actor = format!("hook:{workflow}");
    let said = inbox::posted_fields(said);
    let existing_only = trigger["existingOnly"] == true;
    match inbox::posted_contact(c, said.clone(), &Origin::of(&actor), existing_only, now)? {
        Posted::Nothing => unmatched(c, workflow)?,
        Posted::Contact(contact) => start(c, workflow, contact, saved, now)?,
        Posted::Review(by_email, by_phone) => {
            let waiting: i64 = c.query_row(
                "SELECT count(*) FROM hook_reviews WHERE workflow_id = ?1",
                [workflow],
                |r| r.get(0),
            )?;
            if waiting >= REVIEWS {
                return dropped(c, workflow, 1, now);
            }
            c.execute(
                "INSERT INTO hook_reviews (workflow_id, email_match_id, phone_match_id, answers, saved, received_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    workflow,
                    by_email,
                    by_phone,
                    Value::Object(said).to_string(),
                    Value::Object(saved).to_string(),
                    now
                ],
            )?;
        }
    }
    Ok(())
}

/// The one event a post makes. Its actor is a stranger's, so its cause is `form`: the messages
/// that follow count toward what strangers may set off.
fn start(
    c: &Connection,
    workflow: i64,
    contact: i64,
    saved: Map<String, Value>,
    now: i64,
) -> rusqlite::Result<()> {
    let actor = format!("hook:{workflow}");
    let mut data = json!({ "workflowId": workflow });
    if !saved.is_empty() {
        data["values"] = saved.into();
    }
    db::event(
        c,
        "webhook",
        contact,
        None,
        data.to_string(),
        &Origin::of(&actor),
        now,
    )?;
    Ok(())
}

/// A post waiting for a person to say whose it is.
pub struct Review {
    pub id: i64,
    pub workflow_name: String,
    pub answers: Map<String, Value>,
    /// The contacts it matched: id, display name, archived.
    pub matches: Vec<(i64, String, bool)>,
    pub received_at: i64,
}

#[derive(Default)]
pub struct Today {
    // shortcut: the newest 25 are listed and the rest follow as those are answered.
    pub reviews: Vec<Review>,
    pub review_count: i64,
    /// Workflows that turned posts away in the last day: id, name, how many.
    pub dropped: Vec<(i64, String, i64)>,
    /// The same of posts that could not be read.
    pub unread: Vec<(i64, String, i64)>,
    /// Some workflow has a webhook address.
    pub addresses: bool,
}

pub fn today(c: &Connection, now: i64) -> rusqlite::Result<Today> {
    let counted = |what: &str| {
        c.prepare_cached(&format!(
            "SELECT w.id, w.name, h.{what} FROM workflow_hooks h JOIN workflows w ON w.id = h.workflow_id
             WHERE h.{what}_at > ?1 ORDER BY w.name, w.id"
        ))?
        .query_map([now - DAY], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()
    };
    let (dropped, unread) = (counted("dropped")?, counted("unread")?);
    let since = now - REVIEWS_KEPT;
    let review_count = c.query_row(
        "SELECT count(*) FROM hook_reviews WHERE received_at > ?1",
        [since],
        |r| r.get(0),
    )?;
    let mut reviews = Vec::new();
    let mut st = c.prepare_cached(
        "SELECT r.id, w.name, r.answers, r.email_match_id, r.phone_match_id, r.received_at
         FROM hook_reviews r JOIN workflows w ON w.id = r.workflow_id
         WHERE r.received_at > ?1 ORDER BY r.id DESC LIMIT ?2",
    )?;
    let mut rows = st.query(params![since, TODAY_REVIEWS])?;
    while let Some(r) = rows.next()? {
        let answers: String = r.get(2)?;
        let mut matches: Vec<(i64, String, bool)> = Vec::new();
        for column in [3, 4] {
            if let Some(id) = r.get::<_, Option<i64>>(column)?
                && !matches.iter().any(|m| m.0 == id)
                && let Some(k) = db::contact(c, id)?
            {
                let full = format!("{} {}", k.first_name, k.last_name);
                let name = [Some(full.trim().to_owned()), k.email, k.phone]
                    .into_iter()
                    .flatten()
                    .find(|n| !n.is_empty())
                    .unwrap_or_default();
                matches.push((id, name, k.archived_at.is_some()));
            }
        }
        reviews.push(Review {
            id: r.get(0)?,
            workflow_name: r.get(1)?,
            answers: serde_json::from_str(&answers).unwrap_or_default(),
            matches,
            received_at: r.get(5)?,
        });
    }
    let addresses = c.query_row("SELECT EXISTS (SELECT 1 FROM workflow_hooks)", [], |r| {
        r.get(0)
    })?;
    Ok(Today {
        reviews,
        review_count,
        dropped,
        unread,
        addresses,
    })
}

pub enum Choice {
    Contact(i64),
    New,
    Ignore,
}

/// A waiting post as stored: workflow, email match, phone match, what it said, what it saved.
type Waiting = (i64, Option<i64>, Option<i64>, String, String);

pub enum Resolved {
    Yes,
    /// Already answered, or gone.
    Gone,
    /// Not one of the choices this post offers.
    Refused,
    /// The workflow couldn't start from it now, so it is kept.
    Off,
}

/// A person says whose a post is. Only the contacts it matched can receive it.
pub fn resolve(
    c: &Connection,
    id: i64,
    choice: Choice,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Resolved> {
    let tx = c.unchecked_transaction()?;
    let row: Option<Waiting> = tx
        .query_row(
            "SELECT workflow_id, email_match_id, phone_match_id, answers, saved FROM hook_reviews
             WHERE id = ?1 AND received_at > ?2",
            params![id, now - REVIEWS_KEPT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((workflow, by_email, by_phone, answers, saved)) = row else {
        return Ok(Resolved::Gone);
    };
    let target = match choice {
        Choice::Ignore => None,
        Choice::Contact(k) if Some(k) == by_email || Some(k) == by_phone => Some(Some(k)),
        Choice::New if by_email.is_none() && by_phone.is_none() => Some(None),
        _ => return Ok(Resolved::Refused),
    };
    let object = match target {
        None => format!("workflow:{workflow}"),
        Some(target) => {
            let Some(live) = live(&tx, workflow)? else {
                return Ok(Resolved::Off);
            };
            if target.is_none() && live["existingOnly"] == true {
                return Ok(Resolved::Refused);
            }
            let said = serde_json::from_str(&answers).unwrap_or_default();
            let by = format!("hook:{workflow}");
            let Some(contact) = inbox::chosen_contact(&tx, said, target, actor, &by, now)? else {
                return Ok(Resolved::Refused);
            };
            let saved = serde_json::from_str(&saved).unwrap_or_default();
            start(&tx, workflow, contact, saved, now)?;
            format!("contact:{contact}")
        }
    };
    let did = match target {
        None => "ignored a webhook post",
        Some(_) => "chose the contact for a webhook post",
    };
    db::activity(&tx, actor, did, &object, "", now)?;
    tx.execute("DELETE FROM hook_reviews WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(Resolved::Yes)
}
