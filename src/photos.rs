//! Photos in texts. One that comes in is fetched from the text provider and kept in the
//! database; one that goes out is kept there too, and the provider fetches it by a link that
//! works for an hour. What a photo is, is read from its bytes and never from what anyone says.

use crate::email::{self, ProviderError};
use crate::send::{self, Prov};
use crate::webhooks::{self, Net};
use crate::{AppState, db, now_ms};
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::body::{Frame, SizeHint};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const MINUTE: i64 = 60_000;
/// The largest photo taken in, and the largest a text goes out with: US carriers refuse more.
pub const MAX_IN: usize = 5 * 1024 * 1024;
pub const MAX_OUT: usize = 1024 * 1024;
/// Photos taken from one text, and from one contact in a day.
const EACH_TEXT: usize = 10;
const CONTACT_DAY: i64 = 50;
/// What all photos may take together.
// shortcut: one fixed limit and no way to clear old photos but deleting their contacts; a
// setting when a business gets near it.
const MAX_ALL: i64 = 500 * 1024 * 1024;
const LINK_LIFE: i64 = 60 * MINUTE;
/// Minutes until each next try.
const RETRIES: [i64; 6] = [1, 5, 30, 120, 1_440, 4_320];
const CHUNK: usize = 64 * 1024;
/// An address that is not one the provider keeps photos at: asking again changes nothing.
pub(crate) const NOT_THEIRS: ProviderError = ProviderError::Permanent("not_theirs");

/// A photo's type, from its first bytes. Anything else, SVG and HTML above all, is no photo.
pub fn kind_of(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// Why a photo isn't in the conversation.
pub fn why(error: &str) -> &'static str {
    match error {
        "not_photo" => "They sent a file HighWest can't show, so it wasn't kept.",
        "too_big" => "They sent a photo over 5 MB, so it wasn't kept.",
        "too_many" => "They sent more than 50 photos in a day, so this one wasn't kept.",
        "full" => "Photo storage is full, so this photo wasn't kept.",
        _ => "HighWest couldn't get this photo from your text provider.",
    }
}

pub fn full(c: &Connection) -> rusqlite::Result<bool> {
    let used: i64 = c.query_row("SELECT coalesce(sum(size), 0) FROM photos", [], |r| {
        r.get(0)
    })?;
    Ok(used >= MAX_ALL)
}

// ---- Coming in ------------------------------------------------------------------------------

/// What came with a text in, to be fetched: the provider's address and the kind it names, empty
/// when unknown.
pub fn arrived(
    c: &Connection,
    connection: i64,
    provider_id: Option<&str>,
    media: &[(String, String)],
    now: i64,
) -> rusqlite::Result<()> {
    if media.is_empty() {
        return Ok(());
    }
    let message: Option<i64> = c
        .query_row(
            "SELECT id FROM messages WHERE connection_id = ?1 AND direction = 'in' AND provider_id = ?2
               AND state = 'received'",
            params![connection, provider_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(message) = message else {
        return Ok(());
    };
    for (url, kind) in media.iter().take(EACH_TEXT) {
        let error = if !kind.is_empty() && !kind.starts_with("image/") {
            Some("not_photo")
        } else if url.len() > 2_000 {
            Some("unavailable")
        } else {
            None
        };
        c.execute(
            "INSERT INTO photos (message_id, state, url, error, due_at, created_at)
             VALUES (?1, iif(?3 IS NULL, 'waiting', 'failed'), iif(?3 IS NULL, ?2, NULL), ?3, ?4, ?4)",
            params![message, url, error, now],
        )?;
    }
    Ok(())
}

/// When the next photo is to be fetched. One from an unknown sender waits until a person adds them.
pub fn next_due(c: &Connection) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT min(p.due_at) FROM photos p JOIN messages m ON m.id = p.message_id
         WHERE p.state = 'waiting' AND m.contact_id IS NOT NULL",
        [],
        |r| r.get(0),
    )
}

struct Due {
    id: i64,
    url: String,
    /// None while the account's key is missing or not working.
    from: Option<send::Opened>,
}

fn due(
    c: &Connection,
    seal: Option<&email::SealKey>,
    endpoints: &email::Endpoints,
    now: i64,
) -> rusqlite::Result<Option<Due>> {
    // One added to a reply that never went.
    c.execute(
        "DELETE FROM photos WHERE message_id IS NULL AND created_at < ?1",
        [now - send::DAY],
    )?;
    loop {
        let row: Option<(i64, String, i64, Option<i64>)> = c
            .query_row(
                "SELECT p.id, p.url, m.contact_id, m.connection_id
                 FROM photos p JOIN messages m ON m.id = p.message_id
                 WHERE p.state = 'waiting' AND p.due_at <= ?1 AND m.contact_id IS NOT NULL
                 ORDER BY p.due_at, p.id LIMIT 1",
                [now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, url, contact, connection)) = row else {
            return Ok(None);
        };
        let kept: i64 = c.query_row(
            "SELECT count(*) FROM photos p JOIN messages m ON m.id = p.message_id
             WHERE m.contact_id = ?1 AND m.direction = 'in' AND p.state = 'kept' AND p.created_at > ?2",
            params![contact, now - send::DAY],
            |r| r.get(0),
        )?;
        let error = if kept >= CONTACT_DAY {
            "too_many"
        } else if full(c)? {
            "full"
        } else if connection != send::connection_id(c, "text")? {
            // The account it came to is gone from HighWest, and its key with it.
            "unavailable"
        } else {
            let from = send::open(c, "text", seal, endpoints, now)?;
            return Ok(Some(Due { id, url, from }));
        };
        give_up(c, id, error)?;
    }
}

fn give_up(c: &Connection, id: i64, error: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE photos SET state = 'failed', error = ?2, url = NULL WHERE id = ?1",
        params![id, error],
    )?;
    Ok(())
}

fn fetched(
    c: &Connection,
    id: i64,
    got: &Result<Vec<u8>, ProviderError>,
    now: i64,
) -> rusqlite::Result<()> {
    match got {
        Ok(bytes) if bytes.len() > MAX_IN => give_up(c, id, "too_big"),
        Ok(bytes) => match kind_of(bytes) {
            Some(kind) => {
                c.execute(
                    "UPDATE photos SET state = 'kept', url = NULL, kind = ?2, size = ?3, bytes = ?4 WHERE id = ?1",
                    params![id, kind, bytes.len() as i64, bytes],
                )?;
                Ok(())
            }
            None => give_up(c, id, "not_photo"),
        },
        // Gone (404), or not the provider's: asking again changes nothing.
        Err(ProviderError::Permanent(_)) => give_up(c, id, "unavailable"),
        Err(_) => {
            let attempt: u8 =
                c.query_row("SELECT attempt FROM photos WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
            let Some(wait) = RETRIES.get(usize::from(attempt)) else {
                return give_up(c, id, "unavailable");
            };
            c.execute(
                "UPDATE photos SET attempt = attempt + 1, due_at = ?2 WHERE id = ?1",
                params![id, now + wait * MINUTE],
            )?;
            Ok(())
        }
    }
}

/// Reads an answer up to one byte past `most`, so a photo too big is told from one that fits.
pub(crate) fn read_photo(res: ureq::Response) -> Result<Vec<u8>, ProviderError> {
    let mut bytes = Vec::new();
    res.into_reader()
        .take(MAX_IN as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProviderError::Temporary("no_answer"))?;
    Ok(bytes)
}

/// Gets a photo with no key from an address whose host `allowed` knows, at a public address only
/// and following nothing.
pub(crate) fn get_public(
    net: &Net,
    url: &str,
    allowed: impl Fn(&str, &str) -> bool,
) -> Result<Vec<u8>, ProviderError> {
    let host = webhooks::host_of(url, &[]).map_err(|_| NOT_THEIRS)?;
    let path = &url["https://".len() + host.len()..];
    if !allowed(&host, path) {
        return Err(NOT_THEIRS);
    }
    let (agent, url) = webhooks::pinned(net, &host, url, Instant::now(), MAX_IN + 256 * 1024)
        .map_err(|_| ProviderError::Temporary("unreachable"))?;
    read_photo(email::answer(agent.get(&url).call(), false).map_err(|(e, _)| e)?)
}

/// Fetches every photo that is due, one at a time. Returns how many it tried.
pub async fn pass(s: &AppState, now: i64) -> Result<usize, db::DbError> {
    let mut tried = 0;
    loop {
        let (seal, endpoints) = (s.seal.clone(), s.endpoints.clone());
        let Some(due) =
            s.db.call(move |c| due(c, seal.as_ref(), &endpoints, now))
                .await?
        else {
            return Ok(tried);
        };
        let net = s.hooks.net.clone();
        let got = tokio::task::spawn_blocking(move || match due.from.map(|o| o.provider) {
            Some(Prov::Text(p)) => p.photo(&net, &due.url),
            _ => Err(ProviderError::BadKey),
        })
        .await
        .unwrap_or(Err(ProviderError::Temporary("no_answer")));
        let id = due.id;
        s.db.call(move |c| fetched(c, id, &got, now)).await?;
        tried += 1;
    }
}

pub fn spawn(s: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            let next = match pass(&s, now_ms()).await {
                Ok(_) => s.db.call(|c| next_due(c)).await,
                Err(e) => Err(e),
            };
            let wait = match next {
                Ok(at) => at.map_or(5 * MINUTE, |at| (at - now_ms()).clamp(1_000, 5 * MINUTE)),
                Err(db::DbError::Gone) => return,
                Err(_) => MINUTE,
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = s.hooks.photos.notified() => {}
            }
        }
    });
}

// ---- Going out ------------------------------------------------------------------------------

/// Keeps a photo a person chose for a reply to this contact. Err is what to tell them.
pub fn add(
    c: &Connection,
    contact: i64,
    bytes: &[u8],
    now: i64,
) -> rusqlite::Result<Result<i64, &'static str>> {
    let Some(kind) = kind_of(bytes).filter(|k| *k != "image/webp") else {
        return Ok(Err("Choose a JPEG, PNG or GIF photo."));
    };
    if full(c)? {
        return Ok(Err("Photo storage is full, so no photo can be sent."));
    }
    c.execute(
        "INSERT INTO photos (contact_id, state, created_at, kind, size, bytes)
         VALUES (?1, 'kept', ?2, ?3, ?4, ?5)",
        params![contact, now, kind, bytes.len() as i64, bytes],
    )?;
    Ok(Ok(c.last_insert_rowid()))
}

/// Whether this photo waits in a reply to this contact that has not been sent.
pub fn unsent(c: &Connection, contact: i64, photo: i64) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM photos WHERE id = ?1 AND message_id IS NULL AND contact_id = ?2)",
        params![photo, contact],
        |r| r.get(0),
    )
}

/// Whether a reply to this contact can go with this photo: it waits for one, or its text failed.
pub fn usable(c: &Connection, contact: i64, photo: i64) -> rusqlite::Result<bool> {
    Ok(unsent(c, contact, photo)?
        || c.query_row(
            "SELECT EXISTS (SELECT 1 FROM photos p JOIN messages m ON m.id = p.message_id
             WHERE p.id = ?1 AND m.contact_id = ?2 AND m.direction = 'out' AND m.state = 'failed')",
            params![photo, contact],
            |r| r.get(0),
        )?)
}

/// Gives the photo to the text it goes with; false when it can't go with one any more. A text
/// that failed keeps its own, so trying again goes with a copy.
pub fn attach(c: &Connection, contact: i64, photo: i64, message: i64) -> rusqlite::Result<bool> {
    if of(c, message)?.is_some() {
        return Ok(true);
    }
    if !usable(c, contact, photo)? {
        return Ok(false);
    }
    let moved = c.execute(
        "UPDATE photos SET message_id = ?2, contact_id = NULL WHERE id = ?1 AND message_id IS NULL",
        params![photo, message],
    )?;
    if moved == 0 {
        c.execute(
            "INSERT INTO photos (message_id, state, created_at, kind, size, bytes)
             SELECT ?2, state, created_at, kind, size, bytes FROM photos WHERE id = ?1",
            params![photo, message],
        )?;
    }
    Ok(true)
}

/// Takes a photo out of a reply that was not sent.
pub fn drop_unsent(c: &Connection, contact: i64, photo: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM photos WHERE id = ?1 AND message_id IS NULL AND contact_id = ?2",
        params![photo, contact],
    )?;
    Ok(())
}

/// The kept photo of a text.
pub fn of(c: &Connection, message: i64) -> rusqlite::Result<Option<i64>> {
    c.query_row(
        "SELECT id FROM photos WHERE message_id = ?1 AND state = 'kept' LIMIT 1",
        [message],
        |r| r.get(0),
    )
    .optional()
}

/// The address the provider may fetch this text's photo from for the next hour, if it has one.
/// Twice an unsubscribe token's length, which is how `/u/` tells them apart.
pub fn link(
    c: &Connection,
    message: i64,
    origin: &str,
    now: i64,
) -> rusqlite::Result<Option<String>> {
    let Some(photo) = of(c, message)? else {
        return Ok(None);
    };
    let token = format!("{}{}", email::random_token(), email::random_token());
    c.execute("DELETE FROM photo_links WHERE until <= ?1", [now])?;
    c.execute(
        "INSERT INTO photo_links (hash, photo_id, until) VALUES (?1, ?2, ?3)",
        params![&Sha256::digest(&token)[..], photo, now + LINK_LIFE],
    )?;
    Ok(Some(format!("{origin}/u/{token}")))
}

pub(crate) fn is_link(token: &str) -> bool {
    token.len() == 44
}

pub(crate) fn linked(c: &Connection, token: &str, now: i64) -> rusqlite::Result<Option<Kept>> {
    c.query_row(
        "SELECT p.id, p.kind, p.size FROM photo_links l JOIN photos p ON p.id = l.photo_id
         WHERE l.hash = ?1 AND l.until > ?2 AND p.state = 'kept'",
        params![&Sha256::digest(token)[..], now],
        kept,
    )
    .optional()
}

// ---- Showing --------------------------------------------------------------------------------

pub struct Photo {
    pub id: i64,
    pub state: String,
    pub error: String,
}

/// The photos of these messages, by message.
pub fn shown(c: &Connection, messages: &[i64]) -> rusqlite::Result<HashMap<i64, Vec<Photo>>> {
    let mut by: HashMap<i64, Vec<Photo>> = HashMap::new();
    let mut st = c.prepare_cached(
        "SELECT message_id, id, state, coalesce(error, '') FROM photos
         WHERE message_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
    )?;
    let ids = serde_json::to_string(messages).expect("numbers are JSON");
    let rows = st.query_map([ids], |r| {
        Ok((
            r.get(0)?,
            Photo {
                id: r.get(1)?,
                state: r.get(2)?,
                error: r.get(3)?,
            },
        ))
    })?;
    for row in rows {
        let (message, photo) = row?;
        by.entry(message).or_default().push(photo);
    }
    Ok(by)
}

/// A photo that is kept, without its bytes.
pub(crate) struct Kept {
    id: i64,
    kind: String,
    size: i64,
}

fn kept(r: &rusqlite::Row) -> rusqlite::Result<Kept> {
    Ok(Kept {
        id: r.get(0)?,
        kind: r.get(1)?,
        size: r.get(2)?,
    })
}

/// A photo in a conversation, for whoever is signed in.
pub async fn serve(
    State(s): State<Arc<AppState>>,
    h: HeaderMap,
    Path((contact, photo)): Path<(i64, i64)>,
) -> Response {
    let found =
        s.db.call(move |c| {
            c.query_row(
                "SELECT p.id, p.kind, p.size FROM photos p LEFT JOIN messages m ON m.id = p.message_id
                 WHERE p.id = ?1 AND p.state = 'kept' AND coalesce(m.contact_id, p.contact_id) = ?2",
                params![photo, contact],
                kept,
            )
            .optional()
        })
        .await;
    match found {
        Ok(Some(photo)) => {
            // Asked for each time, so it goes when the sign-in does; a photo never changes.
            let tag = format!("\"photo-{}\"", photo.id);
            let head = [
                (header::CACHE_CONTROL, "private, no-cache".to_owned()),
                (header::ETAG, tag.clone()),
            ];
            if h.get(header::IF_NONE_MATCH)
                .is_some_and(|v| v.as_bytes() == tag.as_bytes())
            {
                return (StatusCode::NOT_MODIFIED, head).into_response();
            }
            (head, answer(&s, photo)).into_response()
        }
        Ok(None) => crate::web::not_found().await,
        Err(_) => crate::web::oops(),
    }
}

pub(crate) fn answer(s: &AppState, photo: Kept) -> Response {
    let ending = photo
        .kind
        .trim_start_matches("image/")
        .replace("jpeg", "jpg");
    (
        [
            (header::CONTENT_TYPE, photo.kind.clone()),
            (header::CONTENT_LENGTH, photo.size.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"photo.{ending}\""),
            ),
            // Even opened by itself it is a picture and nothing else.
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_owned(),
            ),
        ],
        Body::new(Reading {
            db: s.db.clone(),
            photo: photo.id,
            at: 0,
            size: photo.size as usize,
            next: None,
        }),
    )
        .into_response()
}

type Piece = Pin<Box<dyn Future<Output = Result<Vec<u8>, db::DbError>> + Send>>;

/// A photo read from the database a piece at a time, as fast as the phone takes it: a page of
/// large photos held whole would not fit the memory HighWest runs in.
struct Reading {
    db: db::Db,
    photo: i64,
    at: usize,
    size: usize,
    next: Option<Piece>,
}

impl HttpBody for Reading {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.at >= self.size {
            return Poll::Ready(None);
        }
        let (db, photo, at, size) = (self.db.clone(), self.photo, self.at, self.size);
        let next = self.next.get_or_insert_with(|| {
            Box::pin(async move {
                db.call(move |c| {
                    let blob = c.blob_open("main", "photos", "bytes", photo, true)?;
                    let mut piece = vec![0; CHUNK.min(size - at)];
                    blob.read_at_exact(&mut piece, at)?;
                    Ok(piece)
                })
                .await
            })
        });
        let read = std::task::ready!(next.as_mut().poll(cx));
        self.next = None;
        Poll::Ready(Some(match read {
            Ok(piece) => {
                self.at += piece.len();
                Ok(Frame::data(piece.into()))
            }
            Err(_) => {
                self.at = self.size;
                Err(std::io::Error::other("the photo is gone"))
            }
        }))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact((self.size - self.at) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_is_known_by_its_bytes_and_nothing_else_is_one() {
        assert_eq!(kind_of(b"\xff\xd8\xff\xe0rest"), Some("image/jpeg"));
        assert_eq!(kind_of(b"\x89PNG\r\n\x1a\nrest"), Some("image/png"));
        assert_eq!(kind_of(b"GIF89arest"), Some("image/gif"));
        assert_eq!(kind_of(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        for not in [
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            b"<!doctype html><script>",
            b"RIFF\0\0\0\0WAVEfmt ",
            b"\0\0\0\x18ftypheic",
            b"%PDF-1.7",
            b"\xff\xd8",
            b"",
        ] {
            assert_eq!(kind_of(not), None, "{not:?}");
        }
    }
}
