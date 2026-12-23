//! "Visits the website": a browser that sent a HighWest form is known by a random token that
//! `assets/visit.js` keeps on the business's own site. Anyone can send a form with somebody
//! else's email, so a token can start this trigger and nothing else.

use crate::db::{self, Origin};
use crate::{engine, inbox};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

/// The form field and the post body that carry the token (`assets/visit.js`).
pub const FIELD: &str = "hw_visit";
pub const TRIGGER: &str = "website_visited";
const DAY: i64 = 24 * 3_600_000;
/// A visit counts only this long after the form was sent.
const AWAY: i64 = 30 * 60_000;
/// A token ends this long after its last visit.
const KEPT: i64 = 365 * DAY;

/// The digest a token is stored as, when it has the shape `visit.js` gives one.
fn digest(token: &str) -> Option<Vec<u8>> {
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Sha256::digest(token).to_vec())
}

/// Ties the browser's token to the contact a submission was applied to, if it was. The same
/// browser sending a form again belongs to whoever it named last.
pub(crate) fn join(c: &Connection, token: &str, submission: i64, now: i64) -> rusqlite::Result<()> {
    let Some(hash) = digest(token) else {
        return Ok(());
    };
    c.execute(
        "DELETE FROM visit_tokens WHERE coalesce(seen_at, made_at) <= ?1",
        [now - KEPT],
    )?;
    c.execute(
        "INSERT INTO visit_tokens (token_hash, contact_id, made_at)
         SELECT ?1, contact_id, ?2 FROM submissions WHERE id = ?3 AND contact_id IS NOT NULL
         ON CONFLICT (token_hash) DO UPDATE
           SET contact_id = excluded.contact_id, made_at = excluded.made_at, seen_at = NULL",
        params![hash, now, submission],
    )?;
    Ok(())
}

/// A visit by the browser holding `token`: starts the trigger's runs, at most once in 24 hours
/// for a contact. True when something started; the caller never says so to the visitor.
pub fn visited(c: &mut Connection, token: &str, now: i64) -> rusqlite::Result<bool> {
    let Some(hash) = digest(token) else {
        return Ok(false);
    };
    if !inbox::workflow_on(c, TRIGGER, true, true)? {
        return Ok(false);
    }
    let tx = c.transaction()?;
    // For a day after a restore nothing counts: the undone time may already have had a start.
    let contact: Option<i64> = tx
        .query_row(
            "UPDATE visit_tokens SET seen_at = ?2
             WHERE token_hash = ?1 AND made_at <= ?3 AND coalesce(seen_at, made_at) > ?4
               AND coalesce(seen_at, 0) <= ?5
               AND NOT EXISTS (SELECT 1 FROM events e WHERE e.contact_id = visit_tokens.contact_id
                 AND e.type = ?6 AND e.created_at > ?5)
               AND NOT EXISTS (SELECT 1 FROM settings WHERE key = ?7 AND CAST(value AS INTEGER) > ?5)
             RETURNING contact_id",
            params![hash, now, now - AWAY, now - KEPT, now - DAY, TRIGGER, engine::RESTORED_AT],
            |r| r.get(0),
        )
        .optional()?;
    let Some(contact) = contact else {
        return Ok(false);
    };
    let by = Origin::of("visit");
    let event = db::event(&tx, TRIGGER, contact, None, "{}".into(), &by, now)?;
    // A visit that started nothing leaves no record of itself.
    let nothing = tx.execute(
        "DELETE FROM events WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM runs WHERE event_id = ?1)",
        [event],
    )? == 1;
    tx.commit()?;
    Ok(!nothing)
}
