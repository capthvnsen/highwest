//! Email through the customer's own provider account. One small interface, with
//! Mailgun and Postmark behind it. Calls block (ureq), so callers run them off the async
//! threads. Errors carry fixed codes only, never provider text, which could echo a key.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::time::Duration;

/// How long a call may take, name lookup and connection included.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How far a signed webhook's own time may be from when it arrived.
pub(crate) const HOOK_WINDOW_MS: i64 = 15 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderError {
    /// Nothing was accepted; trying again later is safe.
    Temporary(&'static str),
    /// Trying again will not help.
    Permanent(&'static str),
    /// The key does not work.
    BadKey,
    /// A send whose request may have reached the provider: never retried blind.
    Unknown(&'static str),
}

impl ProviderError {
    pub fn code(self) -> &'static str {
        match self {
            ProviderError::Temporary(c)
            | ProviderError::Permanent(c)
            | ProviderError::Unknown(c) => c,
            ProviderError::BadKey => "bad_key",
        }
    }
}

/// What a working key told us.
pub struct Account {
    /// Postmark's inbound address for this server: replies sent there come back to HighWest.
    pub inbound_address: Option<String>,
}

/// Whether HighWest registered its hook address itself, or the admin must paste it.
pub struct SetUp {
    pub automatic: bool,
}

/// What a provider that must be told about replies says is in place; None where it couldn't
/// be asked.
pub struct Replies {
    /// The domain's records bring its mail to the provider.
    pub dns: Option<bool>,
    /// A route takes the reply address on to HighWest.
    pub route: Option<bool>,
}

/// What a provider says of the sending domain's own records; None where it couldn't be asked
/// or has no such record to tell.
pub struct Sending {
    pub spf: Option<bool>,
    pub dkim: Option<bool>,
    /// Every record it asks for, as `{type, name, value, seen}`.
    pub records: Vec<Value>,
}

pub struct OutEmail<'a> {
    pub our_id: &'a str,
    pub from_name: &'a str,
    pub from_address: &'a str,
    pub reply_to: Option<&'a str>,
    pub to: &'a str,
    pub subject: &'a str,
    pub text: &'a str,
    /// A designed email's HTML, sent beside the text.
    pub html: Option<&'a str>,
    pub unsubscribe_url: &'a str,
    pub thread: Option<&'a Thread>,
}

/// A reply's `In-Reply-To` and `References`.
#[derive(Debug, PartialEq, Eq)]
pub struct Thread {
    pub in_reply_to: String,
    pub references: String,
}

impl Thread {
    pub fn answering(id: &str, references: &str) -> Option<Thread> {
        let id = mail_id(id)?;
        let mut ids = mail_ids(references);
        ids.retain(|r| *r != id);
        ids.push(id);
        Some(Thread {
            in_reply_to: id.to_owned(),
            references: reference_line(ids),
        })
    }
}

/// `<left@right>`, plain printable ASCII and nothing that could end or start a header.
fn is_mail_id(t: &str) -> bool {
    let Some((left, right)) = t
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .and_then(|t| t.split_once('@'))
    else {
        return false;
    };
    let atext = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~.".contains(&b);
    t.len() <= 250
        && !left.is_empty()
        && !right.is_empty()
        && left.bytes().all(atext)
        && right.bytes().all(|b| atext(b) || b"[]:".contains(&b))
}

/// A `Message-ID` header a stranger wrote, when it is exactly one well-shaped id.
pub fn mail_id(header: &str) -> Option<&str> {
    let id = header.trim_matches([' ', '\t']);
    is_mail_id(id).then_some(id)
}

/// The well-shaped ids in a `References` header a stranger wrote; anything else is dropped.
pub fn mail_ids(header: &str) -> Vec<&str> {
    header
        .split_ascii_whitespace()
        .filter(|t| is_mail_id(t))
        .collect()
}

/// Ids joined for a header, short enough for one mail line: the first and the newest are kept.
pub fn reference_line(mut ids: Vec<&str>) -> String {
    while ids.len() > 2 && ids.iter().map(|i| i.len() + 1).sum::<usize>() > 900 {
        ids.remove(1);
    }
    ids.join(" ")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    Found(String),
    NotSent,
    CannotTell,
}

/// A webhook as it arrived (contract/platform-calls.md).
pub struct HeldRequest<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a BTreeMap<String, String>,
    pub body: &'a [u8],
    pub received_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Incoming {
    Status {
        provider_id: Option<String>,
        our_id: Option<String>,
        delivered: bool,
        error_code: Option<&'static str>,
        at: i64,
    },
    Reply {
        from: String,
        /// The name beside the address in the From line, as the stranger wrote it.
        name: String,
        to: String,
        subject: String,
        body: String,
        in_reply_to: Option<String>,
        /// An email's own `Message-ID` and `References` headers, as the stranger wrote them.
        mail_id: Option<String>,
        mail_refs: Option<String>,
        /// Its headers say a machine sent it.
        automated: bool,
        /// Its headers say it is a machine's answer: an out-of-office or an auto-responder.
        auto_reply: bool,
        /// It asks for no automatic answer: a person still gets a draft.
        no_auto: bool,
        provider_id: Option<String>,
        at: i64,
        /// The files with a text: the provider's address and the kind it names, empty when unknown.
        media: Vec<(String, String)>,
        /// The names of the files with an email, "" where it has none. They are not kept.
        files: Vec<String>,
        /// The sender was confirmed: an email whose sender checks passed for its From domain,
        /// or a signed text. Only a confirmed reply acts on workflows.
        checked: bool,
    },
    OptOut {
        address: String,
        at: i64,
    },
    /// This email was reported as spam. It comes with an `OptOut`.
    Complained {
        provider_id: Option<String>,
        our_id: Option<String>,
        at: i64,
    },
    MissedCall {
        from: String,
        to: String,
        provider_id: Option<String>,
        at: i64,
    },
    /// An incoming call that was answered, or given up on, and is over.
    CallEnded {
        from: String,
        to: String,
        provider_id: String,
    },
}

/// One page of a provider's list for the start-up backstop, and where the next one is.
/// No next page ends the list.
pub type Page = (Vec<Incoming>, Option<String>);

/// A webhook read and checked. `once` is a value the provider promises never to sign twice;
/// the caller records it in the same transaction and drops a repeat.
pub struct Hook {
    pub once: Option<String>,
    pub items: Vec<Incoming>,
}

pub trait EmailProvider: Send + Sync {
    /// The key works.
    fn check(&self) -> Result<Account, ProviderError>;
    /// Registers HighWest's hook address where the key allows it.
    fn set_up(&self, hook_url: &str) -> Result<SetUp, ProviderError>;
    /// Sends one message; `our_id` travels as metadata and in the Message-ID.
    fn send(&self, m: &OutEmail) -> Result<String, ProviderError>;
    /// Looks for a send by `our_id`. Only `Found` is ever acted on.
    fn find(&self, our_id: &str) -> Found;
    /// One page of events since `since`, oldest first, from the provider's own list, for the
    /// start-up backstop; `page` is what an earlier call gave as the next one.
    /// None when the provider keeps no such list HighWest needs.
    fn since(&self, _since: i64, _page: Option<&str>) -> Option<Result<Page, ProviderError>> {
        None
    }
    /// Brings mail for `address` on to `hook_url`, and says what is still missing.
    /// None when the provider needs no telling.
    fn replies(&self, _address: &str, _hook_url: &str) -> Option<Replies> {
        None
    }
    /// What `replies` would say, changing nothing at the provider.
    fn standing(&self, _address: &str, _hook_url: &str) -> Option<Replies> {
        None
    }
    /// Whether the provider sees the domain's SPF and DKIM records. None when it can't say.
    fn sending(&self) -> Option<Sending> {
        None
    }
    /// Undoes what `replies` made.
    fn forget_replies(&self, _hook_url: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    /// Checks the signature against the original URL, raw body and receipt time, then parses.
    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError>;
}

/// A value that never prints.
#[derive(Clone)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[hidden]")
    }
}

/// Where each provider's API lives. Only tests point these anywhere else.
#[derive(Clone)]
pub struct Endpoints {
    pub mailgun_us: String,
    pub mailgun_eu: String,
    pub postmark: String,
    pub twilio: String,
    pub telnyx: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            mailgun_us: "https://api.mailgun.net".into(),
            mailgun_eu: "https://api.eu.mailgun.net".into(),
            postmark: "https://api.postmarkapp.com".into(),
            twilio: "https://api.twilio.com".into(),
            telnyx: "https://api.telnyx.com".into(),
        }
    }
}

// ---- Sealing -------------------------------------------------------------------

/// The key that seals provider keys, derived from `HW_SECRET`. It never prints.
#[derive(Clone)]
pub struct SealKey([u8; 32]);

impl std::fmt::Debug for SealKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[hidden]")
    }
}

impl SealKey {
    /// None for a secret too short to be the platform's.
    pub fn from_secret(secret: &str) -> Option<SealKey> {
        if secret.len() < 16 {
            return None;
        }
        let mut key = [0u8; 32];
        hkdf::Hkdf::<Sha256>::new(None, secret.as_bytes())
            .expand(b"highwest provider keys v1", &mut key)
            .ok()?;
        Some(SealKey(key))
    }

    /// Another key, for a use of its own.
    pub(crate) fn derive(&self, use_: &str) -> [u8; 32] {
        let mut key = [0u8; 32];
        hkdf::Hkdf::<Sha256>::new(None, &self.0)
            .expand(use_.as_bytes(), &mut key)
            .expect("32 bytes are few enough");
        key
    }

    fn aad(row: i64) -> String {
        format!("connection:{row}")
    }

    /// AES-256-GCM with the connection's row id as associated data: nonce, then ciphertext.
    pub fn seal(&self, row: i64, plain: &[u8]) -> Vec<u8> {
        self.seal_as(&Self::aad(row), plain)
    }

    /// Sealed under a label of the caller's own, so it opens for nothing else.
    pub(crate) fn seal_as(&self, aad: &str, plain: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; 12];
        getrandom::getrandom(&mut nonce).expect("system randomness");
        let ct = Aes256Gcm::new(&self.0.into())
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plain,
                    aad: aad.as_bytes(),
                },
            )
            .expect("sealing cannot fail for short input");
        [nonce.as_slice(), &ct].concat()
    }

    /// None when the key, the row or the bytes differ from the seal: the connection needs attention.
    pub fn unseal(&self, row: i64, sealed: &[u8]) -> Option<Vec<u8>> {
        self.unseal_as(&Self::aad(row), sealed)
    }

    pub(crate) fn unseal_as(&self, aad: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 {
            return None;
        }
        let (nonce, ct) = sealed.split_at(12);
        Aes256Gcm::new(&self.0.into())
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ct,
                    aad: aad.as_bytes(),
                },
            )
            .ok()
    }
}

// ---- Shared helpers -------------------------------------------------------------------------

pub(crate) fn agent() -> ureq::Agent {
    // No redirects: a key in a header must never follow a redirect to another host.
    ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .redirects(0)
        .user_agent("HighWest")
        .build()
}

/// Maps an answer to the interface's errors. `sending` marks a send, where a transport
/// failure after connecting means the request may have arrived.
pub(crate) fn answer(
    r: Result<ureq::Response, ureq::Error>,
    sending: bool,
) -> Result<ureq::Response, (ProviderError, Value)> {
    match r {
        Ok(res) if (200..300).contains(&res.status()) => Ok(res),
        // A redirect is never followed and never success.
        Ok(_) => Err((ProviderError::Permanent("refused"), Value::Null)),
        Err(ureq::Error::Status(401 | 403, _)) => Err((ProviderError::BadKey, Value::Null)),
        Err(ureq::Error::Status(429, _)) => {
            Err((ProviderError::Temporary("rate_limited"), Value::Null))
        }
        // A gateway error can come after the provider took the message: only 503 on a send
        // says plainly that it did not.
        Err(ureq::Error::Status(s, _)) if s >= 500 && (s == 503 || !sending) => {
            Err((ProviderError::Temporary("provider_error"), Value::Null))
        }
        Err(ureq::Error::Status(s, _)) if s >= 500 => {
            Err((ProviderError::Unknown("provider_error"), Value::Null))
        }
        Err(ureq::Error::Status(_, res)) => {
            Err((ProviderError::Permanent("refused"), json_of(res)))
        }
        Err(ureq::Error::Transport(t)) => Err((
            match t.kind() {
                ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                    ProviderError::Temporary("unreachable")
                }
                _ if sending => ProviderError::Unknown("no_answer"),
                _ => ProviderError::Temporary("no_answer"),
            },
            Value::Null,
        )),
    }
}

#[allow(clippy::result_large_err)] // ureq's own error type, passed straight on
pub(crate) fn json_send(r: ureq::Request, v: Value) -> Result<ureq::Response, ureq::Error> {
    r.set("Content-Type", "application/json")
        .send_string(&v.to_string())
}

pub(crate) fn json_of(res: ureq::Response) -> Value {
    use std::io::Read;
    let mut body = String::new();
    // Answers are small; a large one is cut, never read whole.
    let _ = res.into_reader().take(256 * 1024).read_to_string(&mut body);
    serde_json::from_str(&body).unwrap_or(Value::Null)
}

/// `"Name" <address>`, with nothing in the name that could end the quote or the header.
fn mailbox(name: &str, address: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\\' | '<' | '>'))
        .collect();
    let name = name.trim();
    if name.is_empty() {
        address.to_owned()
    } else {
        format!("\"{name}\" <{address}>")
    }
}

pub(crate) fn domain_of(address: &str) -> &str {
    address.rsplit_once('@').map_or("", |(_, d)| d)
}

/// The Message-ID HighWest gives every message: a reply's In-Reply-To carries it back.
pub fn message_id(our_id: &str, from_address: &str) -> String {
    format!("<{our_id}@{}>", domain_of(from_address))
}

/// The `our_id` inside a Message-ID HighWest made, if this is one.
pub fn our_id_in(message_id: &str) -> Option<&str> {
    let id = message_id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>');
    let local = id.split_once('@').map_or(id, |(l, _)| l);
    (local.len() == 22
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(local)
}

pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn header<'a>(held: &'a HeldRequest, name: &str) -> &'a str {
    held.headers.get(name).map_or("", String::as_str)
}

/// The fields of a form post, urlencoded or multipart; file parts are skipped.
pub fn form_fields(content_type: &str, body: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let ct = content_type.to_ascii_lowercase();
    if ct.starts_with("application/x-www-form-urlencoded") {
        for (k, v) in form_urlencoded::parse(body) {
            out.entry(k.into_owned()).or_insert_with(|| v.into_owned());
        }
    } else {
        let text = String::from_utf8_lossy(body);
        for (head, value) in parts(content_type, &text) {
            let disposition = header_line(head, "content-disposition:");
            if disposition.contains("filename") {
                continue;
            }
            if let Some(name) = part_name(disposition) {
                out.entry(name.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
        }
    }
    out
}

/// What stands between the parts of a multipart form post.
fn boundary(content_type: &str) -> Option<String> {
    content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
        .then_some(content_type)?
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .map(|b| format!("--{}", b.trim_matches('"')))
}

/// The headers and the content of each part of a multipart form post; none of any other.
fn parts<'a>(content_type: &str, text: &'a str) -> Vec<(&'a str, &'a str)> {
    let Some(boundary) = boundary(content_type) else {
        return Vec::new();
    };
    text.split(boundary.as_str())
        .skip(1)
        .filter_map(|part| part.split_once("\r\n\r\n"))
        .map(|(head, value)| (head, value.strip_suffix("\r\n").unwrap_or(value)))
        .collect()
}

/// A part's header line that starts with `name`, which is in lower case; "" without one.
fn header_line<'a>(head: &'a str, name: &str) -> &'a str {
    head.lines()
        .find(|l| l.to_ascii_lowercase().starts_with(name))
        .unwrap_or("")
}

fn part_name(disposition: &str) -> Option<&str> {
    disposition
        .split(';')
        .find_map(|p| p.trim().strip_prefix("name="))
        .map(|n| n.trim_matches('"'))
}

/// What is left of each file or field of an email's post: more than is kept of its words, and
/// enough of a file to tell it from a small picture.
const PART_MOST: usize = 100 * 1024;
/// A picture shown inside an email is its signature's below this, and may be a photo above.
const SIGNATURE_MOST: usize = 64 * 1024;

/// An email provider's post as it arrives. Its files are let go on the way, so a large one is
/// never held whole: each string of a JSON body and each part of a form is cut at `PART_MOST`,
/// and what is left reads as before. No email provider signs the body itself.
pub(crate) struct Slim {
    shape: Shape,
    pub left: Vec<u8>,
    /// Where the string or part being read starts in `left`.
    from: usize,
}

enum Shape {
    Json {
        inside: bool,
        /// What is still to come of an escape: 5 right after the backslash.
        escape: u8,
        cut: bool,
    },
    Parts(Vec<u8>),
    Plain,
}

impl Slim {
    pub fn new(content_type: &str) -> Slim {
        let json = content_type
            .to_ascii_lowercase()
            .starts_with("application/json");
        Slim {
            shape: match boundary(content_type) {
                Some(boundary) => Shape::Parts(format!("\r\n{boundary}").into_bytes()),
                None if json => Shape::Json {
                    inside: false,
                    escape: 0,
                    cut: false,
                },
                None => Shape::Plain,
            },
            left: Vec::new(),
            from: 0,
        }
    }

    pub fn take(&mut self, chunk: &[u8]) {
        let left = &mut self.left;
        match &mut self.shape {
            Shape::Plain => left.extend_from_slice(chunk),
            Shape::Parts(between) => {
                for b in chunk {
                    left.push(*b);
                    if left.ends_with(between) {
                        self.from = left.len();
                    } else if left.len() - self.from > PART_MOST + 16 * 1024 {
                        // The end stays: it may be the start of what stands between two parts.
                        left.drain(self.from + PART_MOST..left.len() - between.len());
                    }
                }
            }
            Shape::Json {
                inside,
                escape,
                cut,
            } => {
                for &b in chunk {
                    if !*inside || (*escape == 0 && b == b'"') {
                        *inside = !*inside && b == b'"';
                        *cut = false;
                        left.push(b);
                        self.from = left.len();
                        continue;
                    }
                    *escape = match (*escape, b) {
                        (0, b'\\') => 5,
                        (0, _) => {
                            // Never inside a character or an escape, nor between two that are one.
                            *cut |= b.is_ascii() && left.len() - self.from >= PART_MOST;
                            0
                        }
                        (5, b'u') => 4,
                        (5, _) => 0,
                        (n, _) => n - 1,
                    };
                    if !*cut {
                        left.push(b);
                    }
                }
            }
        }
    }
}

/// Whether a file is a small picture the email shows inside itself, as a signature's logo is. An
/// id alone does not say so: some mail apps give one to every file.
fn in_signature(kind: &str, id: &str, html: &str, size: usize) -> bool {
    let id = id.trim_matches(['<', '>']);
    size < SIGNATURE_MOST
        && kind.trim().to_ascii_lowercase().starts_with("image/")
        && !id.is_empty()
        && html.contains(&format!("cid:{id}"))
}

/// The names of the files in a reply Mailgun forwards.
fn mailgun_files(
    content_type: &str,
    body: &[u8],
    fields: &BTreeMap<String, String>,
) -> Vec<String> {
    let get = |k: &str| fields.get(k).map_or("", String::as_str);
    // Each Content-ID and the field its file is in.
    let ids: BTreeMap<String, String> =
        serde_json::from_str(get("content-id-map")).unwrap_or_default();
    let text = String::from_utf8_lossy(body);
    parts(content_type, &text)
        .into_iter()
        .filter_map(|(head, value)| {
            let disposition = header_line(head, "content-disposition:");
            let (_, name) = disposition.split_once("filename")?;
            let name = name.strip_prefix("=\"").and_then(|n| n.split('"').next());
            let field = part_name(disposition);
            let id = ids.iter().find(|(_, f)| Some(f.as_str()) == field);
            let kind = header_line(head, "content-type:");
            let kind = kind.split_once(':').map_or("", |k| k.1);
            let logo = in_signature(
                kind,
                id.map_or("", |i| i.0.as_str()),
                get("body-html"),
                value.chars().count(),
            );
            (!logo).then(|| name.unwrap_or("").to_owned())
        })
        .collect()
}

/// The address in a From line such as `Ada Lane <ada@example.com>`.
fn from_address(from: &str) -> Option<&str> {
    let a = match (from.rfind('<'), from.rfind('>')) {
        (Some(i), Some(j)) if i < j => &from[i + 1..j],
        _ => from,
    };
    let a = a.trim();
    (a.contains('@') && !a.contains(char::is_whitespace)).then_some(a)
}

/// The name in `Name <address>`, without the quotes a name with punctuation is written in; ""
/// where the line is a bare address, or the name is still in its wire encoding.
fn from_name(from: &str) -> &str {
    let name = from
        .rfind('<')
        .map_or("", |i| from[..i].trim().trim_matches('"').trim());
    if name.starts_with("=?") { "" } else { name }
}

pub(crate) fn rfc3339_ms(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t| t.as_millisecond())
}

/// A checked domain belongs to the From address's domain: the same, or a parent of it
/// (relaxed alignment, as DMARC has it).
fn aligned(checked: &str, from: &str) -> bool {
    let (checked, from) = (
        checked.trim().trim_end_matches('.').to_ascii_lowercase(),
        from.to_ascii_lowercase(),
    );
    !checked.is_empty()
        && checked.contains('.')
        && (from == checked || from.ends_with(&format!(".{checked}")))
}

/// The `d=` domain of a DKIM-Signature header.
fn dkim_domain(signature: &str) -> Option<&str> {
    signature
        .split(';')
        .find_map(|tag| tag.trim().strip_prefix("d="))
        .map(str::trim)
}

/// The `envelope-from` (or else `smtp.mailfrom`) address in a Received-SPF line.
fn spf_envelope(line: &str) -> Option<&str> {
    line.split([';', ' '])
        .find_map(|p| {
            p.trim()
                .strip_prefix("envelope-from=")
                .or_else(|| p.trim().strip_prefix("smtp.mailfrom="))
        })
        .map(|a| a.trim_matches(['"', '<', '>']))
}

// ---- Mailgun --------------------------------------------------------------------------------

/// The description HighWest gives its route. Only a route with it is ever deleted.
pub const ROUTE_NAME: &str = "HighWest replies";

/// The address whose mail HighWest brings in from Mailgun: `replies@` the sending domain.
/// None when the admin gave their own reply-to: a route on a mailbox they already use would
/// take its mail from wherever it goes now (a catch-all no longer matches it).
pub fn mailgun_reply_address(settings: &Value) -> Option<String> {
    let domain = settings["domain"].as_str().filter(|d| !d.is_empty())?;
    settings["replyTo"]
        .as_str()
        .unwrap_or("")
        .is_empty()
        .then(|| format!("replies@{domain}"))
}

/// Mail to the reply address is known to reach HighWest.
pub fn replies_ready(settings: &Value) -> bool {
    settings["repliesDns"] == true && settings["repliesRoute"] == true
}

/// The Reply-To an email goes out with: the admin's own, else the Mailgun reply address, but
/// only once mail to it comes back. Before that a customer's reply would bounce.
pub fn reply_to(settings: &Value) -> Option<String> {
    match settings["replyTo"].as_str().filter(|r| !r.is_empty()) {
        Some(own) => Some(own.to_owned()),
        None => mailgun_reply_address(settings).filter(|_| replies_ready(settings)),
    }
}

/// The records that bring a domain's mail to Mailgun, both at priority 10.
pub fn mailgun_mx(settings: &Value) -> [&'static str; 2] {
    if settings["region"] == "eu" {
        ["mxa.eu.mailgun.org", "mxb.eu.mailgun.org"]
    } else {
        ["mxa.mailgun.org", "mxb.mailgun.org"]
    }
}

/// A route filter for exactly this address (Mailgun reads it as a regular expression).
pub fn route_expression(address: &str) -> String {
    let mut exact = String::new();
    for c in address.chars() {
        if !(c.is_ascii_alphanumeric() || matches!(c, '@' | '-' | '_')) {
            exact.push('\\');
        }
        exact.push(c);
    }
    format!("match_recipient(\"^{exact}$\")")
}

/// Whether a route filter, HighWest's or one typed into Mailgun, takes mail for `address`.
fn takes(expression: &str, address: &str) -> bool {
    let plain = expression
        .replace(['\\', '^', '$', ' '], "")
        .replace('\'', "\"")
        .to_ascii_lowercase();
    plain.starts_with("catch_all(")
        || [address, &format!(".*@{}", domain_of(address))]
            .iter()
            .any(|a| plain.contains(&format!("match_recipient(\"{a}\")")))
}

pub struct Mailgun {
    pub base: String,
    pub domain: String,
    pub api_key: Secret,
    pub signing_key: Secret,
}

impl Mailgun {
    /// One page of events and the next page's path, which is only ever Mailgun's own, on this
    /// connection's fixed host. Mailgun always returns a next address; an empty page is what
    /// ends the list.
    fn page(&self, path: &str) -> Result<(Vec<Value>, Option<String>), ProviderError> {
        let v = json_of(answer(self.get(path).call(), false).map_err(|(e, _)| e)?);
        let Some(items) = v["items"].as_array() else {
            return Err(ProviderError::Temporary("unreadable"));
        };
        if items.is_empty() {
            return Ok((Vec::new(), None));
        }
        let Some(next_url) = v["paging"]["next"].as_str() else {
            return Err(ProviderError::Temporary("no_next_page"));
        };
        let Some(next) = next_url
            .strip_prefix(&self.base)
            .filter(|path| path.starts_with('/'))
        else {
            return Err(ProviderError::Temporary("bad_next_page"));
        };
        Ok((items.clone(), Some(next.to_owned())))
    }

    /// Every event for one query. More than ten non-empty pages is treated as unreadable
    /// rather than as complete.
    fn events(&self, first: &str) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        let mut path = first.to_owned();
        for _ in 0..10 {
            let (items, next) = self.page(&path)?;
            out.extend(items);
            let Some(next) = next else { return Ok(out) };
            path = next;
        }
        Err(ProviderError::Temporary("too_many"))
    }

    fn auth(&self) -> String {
        format!(
            "Basic {}",
            STANDARD.encode(format!("api:{}", self.api_key.0))
        )
    }

    fn get(&self, path: &str) -> ureq::Request {
        agent()
            .get(&format!("{}{path}", self.base))
            .set("Authorization", &self.auth())
    }

    fn post(&self, path: &str) -> ureq::Request {
        agent()
            .post(&format!("{}{path}", self.base))
            .set("Authorization", &self.auth())
    }

    /// What Mailgun says of the domain, asked to look again if the key may, else what it last
    /// saw.
    fn domain_view(&self) -> Option<Value> {
        let path = format!("/v4/domains/{}", self.domain);
        let fresh = agent()
            .put(&format!("{}{path}/verify", self.base))
            .set("Authorization", &self.auth())
            .call();
        Some(json_of(
            answer(fresh, false)
                .or_else(|_| answer(self.get(&path).call(), false))
                .ok()?,
        ))
    }

    /// Whether Mailgun sees the domain's incoming-mail records.
    fn receives(&self) -> Option<bool> {
        let v = self.domain_view()?;
        let mut mx = v["receiving_dns_records"]
            .as_array()?
            .iter()
            .filter(|r| r["record_type"] == "MX")
            .peekable();
        Some(mx.peek().is_some() && mx.all(|r| r["valid"] == "valid"))
    }

    /// The routes that forward to `hook_url`. Routes belong to the account, not a domain.
    fn routes_to(&self, hook_url: &str) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        for page in 0..10 {
            let path = format!("/v3/routes?limit=100&skip={}", page * 100);
            let v = json_of(answer(self.get(&path).call(), false).map_err(|(e, _)| e)?);
            let Some(items) = v["items"].as_array() else {
                return Err(ProviderError::Temporary("unreadable"));
            };
            out.extend(
                items
                    .iter()
                    .filter(|r| {
                        r["actions"].as_array().is_some_and(|actions| {
                            actions
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|a| a.starts_with("forward(") && a.contains(hook_url))
                        })
                    })
                    .cloned(),
            );
            if items.len() < 100 {
                return Ok(out);
            }
        }
        Err(ProviderError::Temporary("too_many"))
    }

    /// Finds a route that already brings `address` to HighWest, else makes one. It has no
    /// `stop()`, so the account's other routes go on working.
    fn route(&self, address: &str, hook_url: &str) -> Result<bool, ProviderError> {
        if self
            .routes_to(hook_url)?
            .iter()
            .any(|r| takes(r["expression"].as_str().unwrap_or(""), address))
        {
            return Ok(true);
        }
        let expression = route_expression(address);
        let forward = format!("forward(\"{hook_url}\")");
        let made = self.post("/v3/routes").send_form(&[
            ("priority", "0"),
            ("description", ROUTE_NAME),
            ("expression", &expression),
            ("action", &forward),
        ]);
        // A key that may not make routes: the admin is shown how to.
        Ok(answer(made, false).is_ok())
    }

    fn signed(&self, timestamp: &str, token: &str, signature: &str, received_at: i64) -> bool {
        let Ok(sig) = (0..signature.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(signature.get(i..i + 2).unwrap_or("zz"), 16))
            .collect::<Result<Vec<u8>, _>>()
        else {
            return false;
        };
        let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(self.signing_key.0.as_bytes())
        else {
            return false;
        };
        mac.update(timestamp.as_bytes());
        mac.update(token.as_bytes());
        let fresh = timestamp.parse::<i64>().is_ok_and(|t| {
            t.checked_mul(1000)
                .is_some_and(|ms| (ms - received_at).abs() <= HOOK_WINDOW_MS)
        });
        fresh && !token.is_empty() && mac.verify_slice(&sig).is_ok()
    }
}

/// Addresses Mailgun tells about one kind of event, at most.
const MAILGUN_HOOKS: usize = 3;

impl EmailProvider for Mailgun {
    fn check(&self) -> Result<Account, ProviderError> {
        match answer(
            self.get(&format!("/v3/domains/{}", self.domain)).call(),
            false,
        ) {
            Ok(_) => Ok(Account {
                inbound_address: None,
            }),
            Err((ProviderError::Permanent(_), _)) => {
                Err(ProviderError::Permanent("unknown_domain"))
            }
            Err((e, _)) => Err(e),
        }
    }

    fn set_up(&self, hook_url: &str) -> Result<SetUp, ProviderError> {
        let path = format!("/v3/domains/{}/webhooks", self.domain);
        let there = answer(self.get(&path).call(), false)
            .map(json_of)
            .unwrap_or(Value::Null);
        // HighWest's own addresses differ only in the key at the end: an earlier one goes.
        let own = hook_url.rsplit_once('/').map_or(hook_url, |(own, _)| own);
        let mut automatic = true;
        for id in ["delivered", "permanent_fail", "complained", "unsubscribed"] {
            let urls: Vec<&str> = there["webhooks"][id]["urls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if urls.contains(&hook_url) {
                continue;
            }
            // A change replaces the whole list, so another app's addresses are sent along.
            let form: Vec<(&str, &str)> = urls
                .iter()
                .filter(|u| u.rsplit_once('/').is_none_or(|(theirs, _)| theirs != own))
                .map(|u| ("url", *u))
                .chain([("url", hook_url)])
                .collect();
            let made = if urls.is_empty() {
                self.post(&path).send_form(&[("id", id), ("url", hook_url)])
            } else if form.len() > MAILGUN_HOOKS {
                automatic = false;
                continue;
            } else {
                agent()
                    .put(&format!("{}{path}/{id}", self.base))
                    .set("Authorization", &self.auth())
                    .send_form(&form)
            };
            automatic &= answer(made, false).is_ok();
        }
        Ok(SetUp { automatic })
    }

    fn replies(&self, address: &str, hook_url: &str) -> Option<Replies> {
        Some(Replies {
            route: self.route(address, hook_url).ok(),
            dns: self.receives(),
        })
    }

    fn sending(&self) -> Option<Sending> {
        let v = self.domain_view()?;
        let records = v["sending_dns_records"].as_array()?;
        // A record Mailgun doesn't list is not one it can say anything about.
        let seen = |is: fn(&str, &str) -> bool| {
            records
                .iter()
                .filter(|r| {
                    is(
                        r["name"].as_str().unwrap_or(""),
                        r["value"].as_str().unwrap_or(""),
                    )
                })
                .map(|r| r["valid"] == "valid")
                .reduce(|all, one| all && one)
        };
        Some(Sending {
            spf: seen(|_, value| value.to_ascii_lowercase().starts_with("v=spf1")),
            // A TXT record, or two CNAMEs when Mailgun looks after the keys itself.
            dkim: seen(|name, _| name.contains("_domainkey")),
            records: records
                .iter()
                .take(20)
                .map(|r| {
                    json!({
                        "type": r["record_type"],
                        "name": r["name"],
                        "value": r["value"],
                        "seen": r["valid"] == "valid",
                    })
                })
                .collect(),
        })
    }

    fn standing(&self, address: &str, hook_url: &str) -> Option<Replies> {
        let route = self.routes_to(hook_url).ok().map(|routes| {
            routes
                .iter()
                .any(|r| takes(r["expression"].as_str().unwrap_or(""), address))
        });
        Some(Replies {
            route,
            dns: self.receives(),
        })
    }

    fn forget_replies(&self, hook_url: &str) -> Result<(), ProviderError> {
        for r in self.routes_to(hook_url)? {
            if r["description"] != ROUTE_NAME {
                continue;
            }
            // The id goes into the address called, so it is nothing but an id.
            let id = r["id"]
                .as_str()
                .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
                .ok_or(ProviderError::Temporary("unreadable"))?;
            let gone = agent()
                .delete(&format!("{}/v3/routes/{id}", self.base))
                .set("Authorization", &self.auth())
                .call();
            answer(gone, false).map_err(|(e, _)| e)?;
        }
        Ok(())
    }

    fn send(&self, m: &OutEmail) -> Result<String, ProviderError> {
        let mid = message_id(m.our_id, m.from_address);
        let unsubscribe = format!("<{}>", m.unsubscribe_url);
        let from = mailbox(m.from_name, m.from_address);
        let mut form = vec![
            ("from", from.as_str()),
            ("to", m.to),
            ("subject", m.subject),
            ("text", m.text),
            ("h:Message-Id", mid.as_str()),
            ("h:List-Unsubscribe", unsubscribe.as_str()),
            ("h:List-Unsubscribe-Post", "List-Unsubscribe=One-Click"),
            ("v:our_id", m.our_id),
            ("o:tracking", "no"),
            ("o:tracking-clicks", "no"),
            ("o:tracking-opens", "no"),
        ];
        // A sign-in email has nothing to unsubscribe from.
        if m.unsubscribe_url.is_empty() {
            form.retain(|(k, _)| !k.starts_with("h:List-Unsubscribe"));
        }
        if let Some(html) = m.html {
            form.push(("html", html));
        }
        if let Some(r) = m.reply_to {
            form.push(("h:Reply-To", r));
        }
        if let Some(t) = m.thread {
            form.push(("h:In-Reply-To", &t.in_reply_to));
            form.push(("h:References", &t.references));
        }
        let res = answer(
            self.post(&format!("/v3/{}/messages", self.domain))
                .send_form(&form),
            true,
        )
        .map_err(|(e, _)| e)?;
        let v = json_of(res);
        match v["id"].as_str() {
            Some(id) if !id.is_empty() => Ok(id.trim_matches(['<', '>']).to_owned()),
            // Accepted, but we cannot tell under which id: the caller asks `find`.
            _ => Err(ProviderError::Unknown("no_id")),
        }
    }

    fn find(&self, our_id: &str) -> Found {
        // Our Message-ID is <our_id@sending domain>; Mailgun's events search takes it as is.
        let mid = format!("{our_id}@{}", self.domain);
        let q = format!(
            "/v3/{}/events?message-id={}&limit=300",
            self.domain,
            crate::web::url_encode(&mid)
        );
        match self.events(&q) {
            Ok(items) => {
                // A rejected message never left Mailgun; any later event means it did. An empty
                // list is not proof either way: events can still be on their way to the search.
                match items.iter().find(|e| e["event"] != "rejected") {
                    Some(e) => Found::Found(
                        e["message"]["headers"]["message-id"]
                            .as_str()
                            .unwrap_or(&mid)
                            .to_owned(),
                    ),
                    None if items.is_empty() => Found::CannotTell,
                    None => Found::NotSent,
                }
            }
            Err(_) => Found::CannotTell,
        }
    }

    fn since(&self, since: i64, page: Option<&str>) -> Option<Result<Page, ProviderError>> {
        // Only what can stop an email: every delivery would make the walk many times longer.
        let q = format!(
            "/v3/{}/events?begin={}&ascending=yes&limit=300&event={}",
            self.domain,
            since / 1000,
            crate::web::url_encode("failed OR complained OR unsubscribed")
        );
        Some(self.page(page.unwrap_or(&q)).map(|(events, next)| {
            let items = events
                .iter()
                .flat_map(|e| {
                    let at = e["timestamp"]
                        .as_f64()
                        .map_or(since, |t| (t * 1000.0) as i64);
                    let provider_id = e["message"]["headers"]["message-id"]
                        .as_str()
                        .map(|s| s.trim_matches(['<', '>']).to_owned());
                    let our_id = e["user-variables"]["our_id"].as_str().map(str::to_owned);
                    let bounced = || Incoming::Status {
                        provider_id: provider_id.clone(),
                        our_id: our_id.clone(),
                        delivered: false,
                        error_code: Some("bounced"),
                        at,
                    };
                    let opt_out = || {
                        Some(Incoming::OptOut {
                            address: e["recipient"].as_str()?.to_owned(),
                            at,
                        })
                    };
                    match e["event"].as_str().unwrap_or("") {
                        "failed" if e["severity"] == "permanent" => {
                            let mut items = vec![bounced()];
                            items.extend(opt_out());
                            items
                        }
                        "unsubscribed" => opt_out().into_iter().collect(),
                        "complained" => {
                            let mut items = vec![Incoming::Complained {
                                provider_id: provider_id.clone(),
                                our_id: our_id.clone(),
                                at,
                            }];
                            items.extend(opt_out());
                            items
                        }
                        _ => vec![],
                    }
                })
                .collect();
            (items, next)
        }))
    }

    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError> {
        if held.method != "POST" {
            return Err(ProviderError::Permanent("not_post"));
        }
        let ct = header(held, "content-type");
        if ct.to_ascii_lowercase().starts_with("application/json") {
            // Delivery, failure, complaint and unsubscribe webhooks.
            let v: Value = serde_json::from_slice(held.body)
                .map_err(|_| ProviderError::Permanent("unreadable"))?;
            let sig = &v["signature"];
            let (ts, token, signature) = (
                sig["timestamp"].as_str().unwrap_or(""),
                sig["token"].as_str().unwrap_or(""),
                sig["signature"].as_str().unwrap_or(""),
            );
            if !self.signed(ts, token, signature, held.received_at) {
                return Err(ProviderError::Permanent("bad_signature"));
            }
            let e = &v["event-data"];
            let at = e["timestamp"]
                .as_f64()
                .map_or(held.received_at, |t| (t * 1000.0) as i64);
            let provider_id = e["message"]["headers"]["message-id"]
                .as_str()
                .map(|s| s.trim_matches(['<', '>']).to_owned());
            let our_id = e["user-variables"]["our_id"].as_str().map(str::to_owned);
            let recipient = e["recipient"].as_str().unwrap_or("").to_owned();
            let status = |delivered: bool, code: Option<&'static str>| Incoming::Status {
                provider_id: provider_id.clone(),
                our_id: our_id.clone(),
                delivered,
                error_code: code,
                at,
            };
            let items = match e["event"].as_str().unwrap_or("") {
                "delivered" => vec![status(true, None)],
                "failed" if e["severity"] == "permanent" => vec![
                    status(false, Some("bounced")),
                    Incoming::OptOut {
                        address: recipient,
                        at,
                    },
                ],
                "unsubscribed" => vec![Incoming::OptOut {
                    address: recipient,
                    at,
                }],
                "complained" => vec![
                    Incoming::Complained {
                        provider_id,
                        our_id,
                        at,
                    },
                    Incoming::OptOut {
                        address: recipient,
                        at,
                    },
                ],
                _ => vec![],
            };
            return Ok(Hook {
                once: Some(token.to_owned()),
                items,
            });
        }
        // A reply, forwarded by a route as a form post.
        let f = form_fields(ct, held.body);
        let get = |k: &str| f.get(k).map_or("", String::as_str);
        if !self.signed(
            get("timestamp"),
            get("token"),
            get("signature"),
            held.received_at,
        ) {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let body = if get("stripped-text").is_empty() {
            get("body-plain")
        } else {
            get("stripped-text")
        };
        let in_reply_to = Some(get("In-Reply-To"))
            .filter(|s| !s.is_empty())
            .or_else(|| get("References").split_whitespace().last())
            .map(str::to_owned);
        // The From line's address; `sender` is often a bounce address.
        let from = from_address(get("from")).unwrap_or(get("sender"));
        let from_domain = domain_of(from);
        // Anyone can write any From line. It counts as the sender only when Mailgun's own checks
        // passed for that domain: SPF for an envelope sender in it, or a DKIM signature by it.
        let spf = get("X-Mailgun-Spf").eq_ignore_ascii_case("pass")
            && aligned(domain_of(get("sender")), from_domain);
        let headers: Vec<Value> = serde_json::from_str(get("message-headers")).unwrap_or_default();
        let named =
            |h: &Value, name: &str| h[0].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name));
        let dkim = get("X-Mailgun-Dkim-Check-Result").eq_ignore_ascii_case("pass")
            && headers.iter().any(|h| {
                named(h, "DKIM-Signature")
                    && h[1]
                        .as_str()
                        .and_then(dkim_domain)
                        .is_some_and(|d| aligned(d, from_domain))
            });
        let head = |name: &str| {
            headers
                .iter()
                .find(|h| named(h, name))
                .and_then(|h| h[1].as_str())
        };
        let (automated, no_auto) = (automated(head), no_auto(get("subject"), head));
        Ok(Hook {
            once: Some(get("token").to_owned()),
            items: vec![Incoming::Reply {
                from: from.to_owned(),
                name: from_name(get("from")).to_owned(),
                to: get("recipient").to_owned(),
                subject: get("subject").to_owned(),
                body: body.to_owned(),
                in_reply_to,
                mail_id: Some(get("Message-Id").to_owned()),
                mail_refs: Some(get("References").to_owned()),
                automated,
                auto_reply: auto_reply(head),
                no_auto,
                provider_id: Some(get("Message-Id").trim_matches(['<', '>']).to_owned())
                    .filter(|s| !s.is_empty()),
                at: held.received_at,
                media: Vec::new(),
                files: mailgun_files(ct, held.body, &f),
                checked: spf || dkim,
            }],
        })
    }
}

/// Whether an email's headers say a machine sent it: an auto-reply, a list or bulk mail.
fn automated<'a>(head: impl Fn(&str) -> Option<&'a str>) -> bool {
    head("Auto-Submitted").is_some_and(|v| !v.trim().eq_ignore_ascii_case("no"))
        || head("Precedence").is_some_and(|v| {
            ["bulk", "auto_reply", "list", "junk"]
                .iter()
                .any(|w| v.trim().eq_ignore_ascii_case(w))
        })
        || head("X-Autoreply").is_some()
        || head("X-Autorespond").is_some()
        || head("List-Id").is_some()
}

/// Whether an email's headers say it is a machine's answer to mail it got. List, bulk and
/// generated mail is not: a person's reply can come through a list or a shared address.
fn auto_reply<'a>(head: impl Fn(&str) -> Option<&'a str>) -> bool {
    let submitted = head("Auto-Submitted").and_then(|v| v.split(';').next());
    submitted.is_some_and(|v| v.trim().eq_ignore_ascii_case("auto-replied"))
        || head("Precedence").is_some_and(|v| v.trim().eq_ignore_ascii_case("auto_reply"))
        || head("X-Autoreply").is_some()
        || head("X-Autorespond").is_some()
}

/// Whether an email asks for no automatic answer: Exchange's header, which a person's mail can
/// carry too, or a subject an auto-reply opens with. Not proof a machine sent it, so a person
/// still gets a draft; auto-reply never answers it.
fn no_auto<'a>(subject: &str, head: impl Fn(&str) -> Option<&'a str>) -> bool {
    head("X-Auto-Response-Suppress").is_some_and(|v| {
        v.split(',').any(|asks| {
            ["all", "oof", "autoreply"]
                .iter()
                .any(|w| asks.trim().eq_ignore_ascii_case(w))
        })
    }) || automatic_subject(subject)
}

/// A subject only an auto-reply opens with. "Re: Out of office hours" is a person's.
fn automatic_subject(subject: &str) -> bool {
    let s = subject.trim().to_lowercase();
    [
        "automatic reply",
        "auto reply",
        "auto-reply",
        "autoreply",
        "out of office",
        "out of the office",
    ]
    .iter()
    .filter_map(|opens| s.strip_prefix(opens))
    .any(|rest| {
        let rest = rest.trim_start();
        // Alone, or set off: "Out of office cleaning" asks about cleaning.
        rest.is_empty()
            || rest.starts_with([':', '-', '\u{2013}', '\u{2014}'])
            || rest.starts_with("re:")
            || rest.starts_with("autoreply")
    })
}

// ---- Postmark -------------------------------------------------------------------------------

pub struct Postmark {
    pub base: String,
    pub server_token: Secret,
    /// HighWest's own password in the hook address; Postmark sends it back as Basic auth.
    pub hook_password: Secret,
}

impl Postmark {
    fn req(&self, method: &str, path: &str) -> ureq::Request {
        agent()
            .request(method, &format!("{}{path}", self.base))
            .set("Accept", "application/json")
            .set("X-Postmark-Server-Token", &self.server_token.0)
    }

    /// The hook address with HighWest's password in it, which Postmark turns into Basic auth.
    pub fn hook_with_password(&self, hook_url: &str) -> String {
        with_password(hook_url, &self.hook_password.0)
    }
}

pub fn with_password(hook_url: &str, password: &str) -> String {
    match hook_url.split_once("://") {
        Some((scheme, rest)) => format!("{scheme}://highwest:{password}@{rest}"),
        None => hook_url.to_owned(),
    }
}

impl EmailProvider for Postmark {
    fn check(&self) -> Result<Account, ProviderError> {
        let res = answer(self.req("GET", "/server").call(), false).map_err(|(e, _)| e)?;
        let v = json_of(res);
        Ok(Account {
            inbound_address: v["InboundAddress"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        })
    }

    fn set_up(&self, hook_url: &str) -> Result<SetUp, ProviderError> {
        let url = self.hook_with_password(hook_url);
        let inbound = answer(
            json_send(self.req("PUT", "/server"), json!({ "InboundHookUrl": url })),
            false,
        );
        let hooks = answer(
            json_send(
                self.req("POST", "/webhooks"),
                json!({
                    "Url": url,
                    "MessageStream": "outbound",
                    "Triggers": {
                        "Delivery": { "Enabled": true },
                        "Bounce": { "Enabled": true, "IncludeContent": false },
                        "SpamComplaint": { "Enabled": true, "IncludeContent": false },
                    },
                }),
            ),
            false,
        );
        Ok(SetUp {
            automatic: inbound.is_ok() && hooks.is_ok(),
        })
    }

    fn send(&self, m: &OutEmail) -> Result<String, ProviderError> {
        let mut msg = json!({
            "From": mailbox(m.from_name, m.from_address),
            "To": m.to,
            "Subject": m.subject,
            "TextBody": m.text,
            "Headers": [
                { "Name": "Message-ID", "Value": message_id(m.our_id, m.from_address) },
                { "Name": "List-Unsubscribe", "Value": format!("<{}>", m.unsubscribe_url) },
                { "Name": "List-Unsubscribe-Post", "Value": "List-Unsubscribe=One-Click" },
            ],
            "Metadata": { "our_id": m.our_id },
            "TrackOpens": false,
            "TrackLinks": "None",
            "MessageStream": "outbound",
        });
        if m.unsubscribe_url.is_empty()
            && let Some(headers) = msg["Headers"].as_array_mut()
        {
            headers.retain(|h| {
                !h["Name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("List-Unsubscribe"))
            });
        }
        if let Some(html) = m.html {
            msg["HtmlBody"] = html.into();
        }
        if let Some(r) = m.reply_to {
            msg["ReplyTo"] = r.into();
        }
        if let Some(t) = m.thread
            && let Some(headers) = msg["Headers"].as_array_mut()
        {
            headers.push(json!({ "Name": "In-Reply-To", "Value": t.in_reply_to }));
            headers.push(json!({ "Name": "References", "Value": t.references }));
        }
        match answer(json_send(self.req("POST", "/email"), msg), true) {
            Ok(res) => match json_of(res)["MessageID"].as_str() {
                Some(id) if !id.is_empty() => Ok(id.to_owned()),
                _ => Err(ProviderError::Unknown("no_id")),
            },
            Err((ProviderError::Permanent(_), body)) => Err(match body["ErrorCode"].as_i64() {
                Some(10) => ProviderError::BadKey,
                Some(300) => ProviderError::Permanent("bad_address"),
                Some(406) => ProviderError::Permanent("suppressed"),
                Some(400 | 401) => ProviderError::Permanent("sender_not_ready"),
                _ => ProviderError::Permanent("refused"),
            }),
            Err((e, _)) => Err(e),
        }
    }

    fn find(&self, our_id: &str) -> Found {
        let q = format!(
            "/messages/outbound?count=1&offset=0&metadata_our_id={}",
            crate::web::url_encode(our_id)
        );
        match answer(self.req("GET", &q).call(), false) {
            Ok(res) => {
                let v = json_of(res);
                match v["Messages"].as_array() {
                    Some(list) => match list.first().and_then(|m| m["MessageID"].as_str()) {
                        Some(id) => Found::Found(id.to_owned()),
                        None => Found::NotSent,
                    },
                    None => Found::CannotTell,
                }
            }
            Err(_) => Found::CannotTell,
        }
    }

    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError> {
        let expected = format!(
            "Basic {}",
            STANDARD.encode(format!("highwest:{}", self.hook_password.0))
        );
        if held.method != "POST"
            || !same(
                header(held, "authorization").as_bytes(),
                expected.as_bytes(),
            )
        {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let v: Value = serde_json::from_slice(held.body)
            .map_err(|_| ProviderError::Permanent("unreadable"))?;
        let provider_id = v["MessageID"].as_str().map(str::to_owned);
        let our_id = v["Metadata"]["our_id"].as_str().map(str::to_owned);
        let email = v["Email"]
            .as_str()
            .or(v["Recipient"].as_str())
            .unwrap_or("")
            .to_owned();
        let time = |k: &str| {
            v[k].as_str()
                .and_then(rfc3339_ms)
                .unwrap_or(held.received_at)
        };
        let items = match v["RecordType"].as_str() {
            Some("Delivery") => vec![Incoming::Status {
                provider_id,
                our_id,
                delivered: true,
                error_code: None,
                at: time("DeliveredAt"),
            }],
            Some("Bounce") if v["Type"] == "HardBounce" || v["Inactive"] == true => vec![
                Incoming::Status {
                    provider_id,
                    our_id,
                    delivered: false,
                    error_code: Some("bounced"),
                    at: time("BouncedAt"),
                },
                Incoming::OptOut {
                    address: email,
                    at: time("BouncedAt"),
                },
            ],
            // It never arrived, but the address may be good: nobody is opted out.
            Some("Bounce")
                if matches!(
                    v["Type"].as_str(),
                    Some("SoftBounce" | "Blocked" | "DnsError" | "DMARCPolicy")
                ) =>
            {
                vec![Incoming::Status {
                    provider_id,
                    our_id,
                    delivered: false,
                    error_code: Some("bounced"),
                    at: time("BouncedAt"),
                }]
            }
            Some("SpamComplaint") => vec![
                Incoming::Complained {
                    provider_id,
                    our_id,
                    at: time("BouncedAt"),
                },
                Incoming::OptOut {
                    address: email,
                    at: time("BouncedAt"),
                },
            ],
            Some(_) => vec![],
            // Inbound mail has no RecordType.
            None if v["FromFull"].is_object() => {
                let head = |name: &str| {
                    v["Headers"].as_array().and_then(|hs| {
                        hs.iter()
                            .find(|h| {
                                h["Name"]
                                    .as_str()
                                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                            })
                            .and_then(|h| h["Value"].as_str())
                    })
                };
                let in_reply_to = head("In-Reply-To").map(str::to_owned);
                let from = v["FromFull"]["Email"].as_str().unwrap_or("");
                // Postmark's spam checks say whether the author's own domain signed it
                // (DKIM_VALID_AU), and its SPF line names the envelope sender it checked.
                let dkim = head("X-Spam-Tests").is_some_and(|t| {
                    t.split([',', ' '])
                        .any(|x| x.trim().eq_ignore_ascii_case("DKIM_VALID_AU"))
                });
                let spf = head("Received-SPF").is_some_and(|l| {
                    l.trim_start().to_ascii_lowercase().starts_with("pass")
                        && spf_envelope(l).is_some_and(|e| aligned(domain_of(e), domain_of(from)))
                });
                let body = v["StrippedTextReply"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or(v["TextBody"].as_str())
                    .unwrap_or("");
                let html = v["HtmlBody"].as_str().unwrap_or("");
                let files = v["Attachments"].as_array().into_iter().flatten();
                let files = files
                    .filter(|a| {
                        let of = |k: &str| a[k].as_str().unwrap_or("");
                        let size = a["ContentLength"].as_u64().unwrap_or(0) as usize;
                        !in_signature(of("ContentType"), of("ContentID"), html, size)
                    })
                    .map(|a| a["Name"].as_str().unwrap_or("").to_owned())
                    .collect();
                vec![Incoming::Reply {
                    from: from.to_owned(),
                    name: v["FromFull"]["Name"].as_str().unwrap_or("").to_owned(),
                    to: v["OriginalRecipient"]
                        .as_str()
                        .or(v["To"].as_str())
                        .unwrap_or("")
                        .to_owned(),
                    subject: v["Subject"].as_str().unwrap_or("").to_owned(),
                    body: body.to_owned(),
                    in_reply_to,
                    mail_id: head("Message-ID").map(str::to_owned),
                    mail_refs: head("References").map(str::to_owned),
                    automated: automated(head),
                    auto_reply: auto_reply(head),
                    no_auto: no_auto(v["Subject"].as_str().unwrap_or(""), head),
                    provider_id,
                    at: held.received_at,
                    media: Vec::new(),
                    files,
                    checked: dkim || spf,
                }]
            }
            None => vec![],
        };
        // Postmark signs nothing; a replayed body is harmless because every item is idempotent.
        Ok(Hook { once: None, items })
    }
}

// ---- Connections ----------------------------------------------------------------------------

pub const PROVIDERS: [(&str, &str); 2] = [("mailgun", "Mailgun"), ("postmark", "Postmark")];

/// Mailgun's address for a connection: the EU one only when the key answered there.
pub fn mailgun_base<'a>(settings: &Value, endpoints: &'a Endpoints) -> &'a str {
    if settings["region"] == "eu" {
        &endpoints.mailgun_eu
    } else {
        &endpoints.mailgun_us
    }
}

/// The provider for a connection, from its non-secret settings and its unsealed secret.
pub fn provider(
    kind: &str,
    settings: &Value,
    secret: &Value,
    endpoints: &Endpoints,
) -> Option<Box<dyn EmailProvider>> {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_owned();
    match kind {
        "mailgun" => Some(Box::new(Mailgun {
            base: mailgun_base(settings, endpoints).to_owned(),
            domain: s(settings, "domain"),
            api_key: Secret(s(secret, "apiKey")),
            signing_key: Secret(s(secret, "signingKey")),
        })),
        "postmark" => Some(Box::new(Postmark {
            base: endpoints.postmark.clone(),
            server_token: Secret(s(secret, "serverToken")),
            hook_password: Secret(s(secret, "hookPassword")),
        })),
        _ => None,
    }
}

/// The connection for a channel that is not removed.
pub struct Conn {
    pub id: i64,
    pub channel: String,
    pub provider: String,
    pub key: String,
    pub settings: Value,
    pub state: String,
    pub last_error_code: Option<String>,
    sealed: Vec<u8>,
}

fn conn_where(c: &rusqlite::Connection, clause: &str, arg: &str) -> rusqlite::Result<Option<Conn>> {
    use rusqlite::OptionalExtension;
    c.query_row(
        &format!(
            "SELECT id, channel, provider, key, settings, state, last_error_code, secret_sealed FROM connections
             WHERE {clause} AND state != 'removed'"
        ),
        [arg],
        |r| {
            Ok(Conn {
                id: r.get(0)?,
                channel: r.get(1)?,
                provider: r.get(2)?,
                key: r.get(3)?,
                settings: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
                state: r.get(5)?,
                last_error_code: r.get(6)?,
                sealed: r.get(7)?,
            })
        },
    )
    .optional()
}

pub fn active(c: &rusqlite::Connection, channel: &str) -> rusqlite::Result<Option<Conn>> {
    conn_where(c, "channel = ?1", channel)
}

/// The connection a webhook's `/h/<key>` names, whichever channel it is for.
pub fn by_key(c: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<Conn>> {
    conn_where(c, "key = ?1", key)
}

/// The connection's secret, if its seal opens.
pub(crate) fn opened(conn: &Conn, key: Option<&SealKey>) -> Option<Value> {
    key.and_then(|k| k.unseal(conn.id, &conn.sealed))
        .and_then(|plain| serde_json::from_slice::<Value>(&plain).ok())
}

/// The connection's secret, unsealed. A seal that no longer opens (a new `HW_SECRET` after a
/// move or reinstall, or none at all) marks the connection as needing attention: one state
/// change, never an error loop.
pub fn unsealed(
    c: &rusqlite::Connection,
    conn: &mut Conn,
    key: Option<&SealKey>,
    now: i64,
) -> rusqlite::Result<Option<Value>> {
    let opened = opened(conn, key);
    if opened.is_none() && conn.state == "connected" {
        c.execute(
            "UPDATE connections SET state = 'needs_attention', last_error_code = 'cannot_open_key', updated_at = ?1
             WHERE id = ?2",
            rusqlite::params![now, conn.id],
        )?;
        crate::db::activity(
            c,
            "system",
            if conn.channel == "text" {
                "marked texts as needing attention"
            } else {
                "marked email as needing attention"
            },
            &format!("connection:{}", conn.id),
            "",
            now,
        )?;
        conn.state = "needs_attention".into();
    }
    Ok(opened)
}

pub enum Saved {
    Yes(i64),
    /// Another connection for this channel exists.
    Taken,
}

/// Saves a new connection with its secret sealed under its own row id, in one transaction.
#[allow(clippy::too_many_arguments)]
pub fn save_new(
    c: &rusqlite::Connection,
    channel: &str,
    provider: &str,
    settings: &Value,
    secret: &Value,
    seal: &SealKey,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Saved> {
    let tx = c.unchecked_transaction()?;
    let made = tx.execute(
        "INSERT INTO connections (channel, provider, key, settings, secret_sealed, state, created_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, x'00', 'connected', ?5, ?6, ?6)",
        rusqlite::params![channel, provider, hook_key(random_token), settings.to_string(), actor, now],
    );
    match made {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            return Ok(Saved::Taken);
        }
        r => r?,
    };
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE connections SET secret_sealed = ?1 WHERE id = ?2",
        rusqlite::params![seal.seal(id, secret.to_string().as_bytes()), id],
    )?;
    crate::db::activity(
        &tx,
        actor,
        &format!("connected {channel}"),
        &format!("connection:{id}"),
        provider,
        now,
    )?;
    tx.commit()?;
    Ok(Saved::Yes(id))
}

/// A new key for an existing connection (replace, or reconnect after it needed attention).
pub fn save_key(
    c: &rusqlite::Connection,
    id: i64,
    settings: &Value,
    secret: &Value,
    seal: &SealKey,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE connections SET secret_sealed = ?1, settings = ?2, state = 'connected', last_error_code = NULL, updated_at = ?3
         WHERE id = ?4 AND state != 'removed'",
        rusqlite::params![seal.seal(id, secret.to_string().as_bytes()), settings.to_string(), now, id],
    )?;
    if n == 1 {
        crate::db::activity(
            &tx,
            actor,
            "replaced a provider key",
            &format!("connection:{id}"),
            "",
            now,
        )?;
    }
    tx.commit()?;
    Ok(n == 1)
}

/// Merges non-secret settings (the hook set-up result) into a connection.
pub fn set_setting(
    c: &rusqlite::Connection,
    id: i64,
    key: &str,
    value: Value,
) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE connections SET settings = json_set(settings, '$.' || ?1, json(?2)) WHERE id = ?3",
        rusqlite::params![key, value.to_string(), id],
    )?;
    Ok(())
}

/// Removing forgets the key at once; the row stays so history keeps its name.
pub fn remove(
    c: &rusqlite::Connection,
    channel: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = c.unchecked_transaction()?;
    let id: Option<i64> = {
        use rusqlite::OptionalExtension;
        tx.query_row(
            "UPDATE connections SET state = 'removed', secret_sealed = NULL, updated_at = ?1
             WHERE channel = ?2 AND state != 'removed' RETURNING id",
            rusqlite::params![now, channel],
            |r| r.get(0),
        )
        .optional()?
    };
    if let Some(id) = id {
        crate::db::activity(
            &tx,
            actor,
            &format!("removed {channel}"),
            &format!("connection:{id}"),
            "",
            now,
        )?;
    }
    tx.commit()?;
    Ok(id.is_some())
}

/// A key for a provider's address. Mailgun reads a forward address ending `json` or `mime` as
/// a request for another format, which HighWest refuses.
fn hook_key(mut next: impl FnMut() -> String) -> String {
    loop {
        let key = next();
        let end = key.to_ascii_lowercase();
        if !end.ends_with("json") && !end.ends_with("mime") {
            return key;
        }
    }
}

/// 22 characters from 128 random bits.
pub fn random_token() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("system randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receive_address_never_ends_in_a_format_name() {
        let mut made = ["aaajson", "bbbMIME", "cccJson", "ddd"].into_iter();
        assert_eq!(hook_key(|| made.next().unwrap().into()), "ddd");
    }

    #[test]
    fn a_route_takes_exactly_its_address_and_a_reply_address_needs_both_halves() {
        let mine = "replies@mg.x.example";
        assert_eq!(
            route_expression("a.b+c@mg.x.example"),
            r#"match_recipient("^a\.b\+c@mg\.x\.example$")"#
        );
        for yes in [
            route_expression(mine).as_str(),
            "match_recipient('replies@mg.x.example')",
            r#"match_recipient(".*@mg.x.example")"#,
            "catch_all()",
        ] {
            assert!(takes(yes, mine), "{yes}");
        }
        for no in [
            r#"match_recipient("otherreplies@mg.x.example")"#,
            r#"match_recipient("replies@mg.x.example.evil")"#,
            r#"match_recipient(".*@x.example")"#,
            r#"match_header("subject", "replies@mg.x.example")"#,
            "",
        ] {
            assert!(!takes(no, mine), "{no}");
        }
        let mut s = serde_json::json!({ "domain": "mg.x.example", "replyTo": "" });
        assert_eq!(mailgun_reply_address(&s).as_deref(), Some(mine));
        for (dns, route, to) in [
            (false, false, None),
            (true, false, None),
            (false, true, None),
            (true, true, Some(mine)),
        ] {
            s["repliesDns"] = dns.into();
            s["repliesRoute"] = route.into();
            assert_eq!(reply_to(&s).as_deref(), to, "{dns} {route}");
        }
        s["replyTo"] = "sales@mg.x.example".into();
        assert_eq!(mailgun_reply_address(&s), None);
        assert_eq!(reply_to(&s).as_deref(), Some("sales@mg.x.example"));
        s["replyTo"] = "sales@x.example".into();
        assert_eq!(mailgun_reply_address(&s), None);
        assert_eq!(reply_to(&s).as_deref(), Some("sales@x.example"));
    }

    #[test]
    fn a_seal_opens_only_with_its_key_and_row() {
        let k = SealKey::from_secret("a-secret-of-thirty-two-characters").unwrap();
        let sealed = k.seal(7, b"key-123");
        assert_eq!(k.unseal(7, &sealed).unwrap(), b"key-123");
        assert!(k.unseal(8, &sealed).is_none(), "another row");
        let other = SealKey::from_secret("another-secret-of-32-characters!").unwrap();
        assert!(other.unseal(7, &sealed).is_none(), "another key");
        assert!(!sealed.windows(7).any(|w| w == b"key-123"));
        assert!(SealKey::from_secret("short").is_none());
        assert_eq!(
            format!("{k:?} {:?}", Secret("key-123".into())),
            "[hidden] [hidden]"
        );
    }

    #[test]
    fn a_name_cannot_end_the_mailbox() {
        assert_eq!(
            mailbox("Ada \"x\" <a@b.c>\r\nBcc: z@z.z", "shop@example.com"),
            "\"Ada x a@b.cBcc: z@z.z\" <shop@example.com>"
        );
        assert_eq!(mailbox("", "shop@example.com"), "shop@example.com");
    }

    #[test]
    fn a_reply_is_from_the_address_in_its_from_line() {
        assert_eq!(
            from_address("Ada Lane <ada@example.com>"),
            Some("ada@example.com")
        );
        assert_eq!(from_address("ada@example.com"), Some("ada@example.com"));
        assert_eq!(from_address("Ada Lane"), None);
    }

    #[test]
    fn our_ids_come_back_from_message_ids() {
        let id = random_token();
        assert_eq!(
            our_id_in(&message_id(&id, "a@shop.example")),
            Some(id.as_str())
        );
        assert_eq!(our_id_in("<CAF=abc@mail.gmail.com>"), None);
    }

    #[test]
    fn multipart_fields_are_read_and_files_skipped() {
        let body = "--XX\r\nContent-Disposition: form-data; name=\"sender\"\r\n\r\nada@example.com\r\n--XX\r\nContent-Disposition: form-data; name=\"attachment-1\"; filename=\"a.txt\"\r\n\r\nfile\r\n--XX\r\nContent-Disposition: form-data; name=\"body-plain\"\r\n\r\nHi\r\nthere\r\n--XX--\r\n";
        let f = form_fields("multipart/form-data; boundary=XX", body.as_bytes());
        assert_eq!(f["sender"], "ada@example.com");
        assert_eq!(f["body-plain"], "Hi\r\nthere");
        assert!(!f.contains_key("attachment-1"));
    }

    #[test]
    fn a_large_post_is_cut_as_it_arrives_and_still_reads() {
        let most = PART_MOST + 17 * 1024;
        for step in [1, 7, 70_000] {
            // Quotes, backslashes and characters written in two halves, at every place of the cut.
            for shift in 0..6 {
                let words = format!("{}{}", "x".repeat(shift), "\\\"\u{e9}a".repeat(60_000));
                let halves = r"\ud83d\ude00z".repeat(20_000);
                let body = format!(
                    r#"{{"A":{},"B":"{}{halves}","C":[1,"end\""]}}"#,
                    json!(words),
                    "x".repeat(shift)
                );
                let mut slim = Slim::new("application/json; charset=utf-8");
                body.as_bytes().chunks(step).for_each(|c| slim.take(c));
                let v: Value = serde_json::from_slice(&slim.left).unwrap();
                assert!(words.starts_with(v["A"].as_str().unwrap()));
                assert_eq!(v["C"], json!([1, "end\""]));
                assert!(slim.left.len() < 2 * most, "{}", slim.left.len());
            }
            let file = [0xffu8, b'\r', b'\n', b'-'].repeat(200_000);
            let head = b"--XX\r\nContent-Disposition: form-data; name=\"attachment-1\"; filename=\"a.pdf\"\r\n\r\n";
            let tail = b"\r\n--XX\r\nContent-Disposition: form-data; name=\"token\"\r\n\r\nT\r\n--XX--\r\n";
            let body = [&head[..], &file, tail].concat();
            let mut slim = Slim::new("multipart/form-data; boundary=XX");
            body.chunks(step).for_each(|c| slim.take(c));
            assert!(slim.left.len() < most + 1024, "{}", slim.left.len());
            let f = form_fields("multipart/form-data; boundary=XX", &slim.left);
            assert_eq!(f["token"], "T");
            assert_eq!(
                mailgun_files("multipart/form-data; boundary=XX", &slim.left, &f),
                ["a.pdf"]
            );
        }
    }
}
