//! Texts through the customer's own provider account: Twilio and Telnyx behind one
//! small interface, the stop and start words, which numbers may get a text, and how many texts
//! a message takes. Calls block (ureq), so callers run them off the async threads. Errors carry
//! fixed codes only, never provider text, which could echo a key.

use crate::email::{
    Found, HeldRequest, Hook, Incoming, Page, ProviderError, Secret, agent, answer, header,
    json_of, json_send, same,
};
use crate::photos;
use crate::webhooks::Net;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

/// Keys sealed in memory only while an admin picks one of the numbers the provider returned.
pub struct PendingTextConnection {
    pub provider: String,
    pub settings: Value,
    pub secret_sealed: Vec<u8>,
    /// What the picker offered, to show it again after a missed pick.
    pub numbers: Vec<String>,
    pub actor: String,
    pub at: i64,
}

pub type PendingTextConnections = Mutex<HashMap<String, PendingTextConnection>>;

pub struct OutText<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub body: &'a str,
    /// Where the provider fetches the photo that goes with it.
    pub media_url: Option<&'a str>,
    /// Where the provider reports what became of this text: HighWest's hook address.
    pub status_url: &'a str,
}

impl OutText<'_> {
    /// The words to send: none for a photo alone, whatever the conversation calls it.
    fn words(&self) -> &str {
        match self.media_url {
            Some(_) if self.body == WORDLESS[0] => "",
            _ => self.body,
        }
    }
}

pub struct TextSetUp {
    pub texts_automatic: bool,
    pub calls_automatic: bool,
    /// The number already reports call status somewhere else, which HighWest must not overwrite.
    pub call_status_elsewhere: bool,
}

/// How a checked call post is answered. Twilio takes its instruction in the response;
/// Telnyx takes a command after its 200.
pub enum CallAnswer {
    Empty,
    EmptyTwiml,
    RejectBusy,
    /// A complete TwiML document, already escaped.
    Twiml(String),
    /// Twilio's post back after a forwarded dial; the inbox answers it once it knows
    /// whether the caller can be told that a text is coming.
    DialResult,
}

/// Twilio's own no-answer rejection: as the first verb it never picks the call up, and `busy`
/// asks for a busy signal rather than the not-in-service one.
pub const REJECT_BUSY_TWIML: &str =
    r#"<?xml version="1.0" encoding="UTF-8"?><Response><Reject reason="busy"/></Response>"#;

/// The command that rejects one Telnyx call. `command_id` makes a webhook retry's repeated
/// command one command at the provider.
pub struct CallReject {
    pub call_control_id: String,
    pub command_id: String,
}

/// A call post read and checked. Recording is deduplicated by `once`; the answer or rejection
/// is not, because the call is still ringing while a retry arrives.
pub struct CallHook {
    pub once: Option<String>,
    pub items: Vec<Incoming>,
    pub answer: CallAnswer,
    pub reject: Option<CallReject>,
    /// A checked Twilio voice or speech post for the receptionist. Telnyx never has one.
    pub voice: Option<VoicePost>,
    /// A post about one of HighWest's own calls to a person, and nothing else then.
    pub leg: Option<LegPost>,
}

/// A checked post about a call HighWest made to a person: `calls` answers it.
pub struct LegPost {
    pub token: String,
    /// What it reports or asks: `at` in the address HighWest gave for it.
    pub step: String,
    pub sid: String,
    /// The call's own status, and how the customer's line that it dialled ended.
    pub status: String,
    pub dialled: String,
    pub seconds: Option<i64>,
    pub digits: String,
}

/// Whom HighWest calls for a person.
pub enum Ring<'a> {
    /// Their browser, as `login` signed it in.
    Browser(&'a Value),
    Cell(&'a str),
}

/// One call HighWest starts. The provider asks `url` what to do once it is answered.
pub struct OutCall<'a> {
    pub to: Ring<'a>,
    pub url: &'a str,
    pub status_url: &'a str,
    pub ring_seconds: i64,
}

/// The longest any call lasts, in seconds.
pub const CALL_SECONDS: u32 = 2 * 3600;
/// How long a browser's login lasts. An hour is enough to start; the page asks again in a long call.
const LOGIN_SECONDS: i64 = 3600;
/// The most the calls HighWest starts may cost in one day, in US dollars, where the provider can
/// hold it to that.
pub const DAY_DOLLARS: &str = "25.00";

/// The parts of one signed Twilio call post the receptionist needs. `connection_id` and `key`
/// are filled in by the inbox, which knows which connection the secret address belongs to.
#[derive(Clone)]
pub struct VoicePost {
    pub connection_id: i64,
    pub key: String,
    pub sid: String,
    pub from: String,
    pub to: String,
    /// None is the first voice answer; a number is the speech turn in the action address.
    pub turn: Option<u32>,
    pub speech: Option<String>,
    /// Twilio's final call-status callback, which never carries speech.
    pub status_callback: bool,
    /// Whether the `voice` program can hold this call, filled in by the gate.
    pub live: bool,
    /// Set when Twilio reports the end of what the call was last handed to.
    pub session: Option<Session>,
    pub at: i64,
}

/// What a call Twilio hands back was doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Session {
    /// The live conversation, with the reason the `voice` program gave, empty when it broke.
    Relay(String),
    /// Ringing a person, and whether they picked up.
    Through(bool),
}

/// The voice routing a Twilio number had before HighWest took it over. `None` is what
/// Twilio returned as null; restoring writes the empty value Twilio's form API uses for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceRouting {
    pub voice_url: Option<String>,
    pub voice_method: Option<String>,
    pub voice_fallback_url: Option<String>,
    pub voice_fallback_method: Option<String>,
    pub voice_application_sid: Option<String>,
}

impl VoiceRouting {
    fn text(row: &Value, key: &str) -> Result<Option<String>, ProviderError> {
        match row.get(key) {
            Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            _ => Err(ProviderError::Temporary("unreadable")),
        }
    }

    fn from_twilio(row: &Value) -> Result<VoiceRouting, ProviderError> {
        Ok(VoiceRouting {
            voice_url: Self::text(row, "voice_url")?,
            voice_method: Self::text(row, "voice_method")?,
            voice_fallback_url: Self::text(row, "voice_fallback_url")?,
            voice_fallback_method: Self::text(row, "voice_fallback_method")?,
            voice_application_sid: Self::text(row, "voice_application_sid")?,
        })
    }

    pub(crate) fn to_settings(&self) -> Value {
        json!({
            "voiceUrl": self.voice_url,
            "voiceMethod": self.voice_method,
            "voiceFallbackUrl": self.voice_fallback_url,
            "voiceFallbackMethod": self.voice_fallback_method,
            "voiceApplicationSid": self.voice_application_sid,
        })
    }

    /// The saved form of a routing. Anything but strings and nulls is no routing at all:
    /// it is never guessed at, because restoring wrong would take the number somewhere new.
    pub fn from_settings(v: &Value) -> Option<VoiceRouting> {
        if !v.is_object() {
            return None;
        }
        let text = |key: &str| match v.get(key) {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            _ => None,
        };
        Some(VoiceRouting {
            voice_url: text("voiceUrl")?,
            voice_method: text("voiceMethod")?,
            voice_fallback_url: text("voiceFallbackUrl")?,
            voice_fallback_method: text("voiceFallbackMethod")?,
            voice_application_sid: text("voiceApplicationSid")?,
        })
    }

    fn value(v: &Option<String>) -> &str {
        v.as_deref().unwrap_or("")
    }

    /// An empty method is left out: Twilio takes only GET or POST there, and a method means
    /// nothing without its address.
    fn form(&self) -> Vec<(&'static str, &str)> {
        [
            ("VoiceUrl", Self::value(&self.voice_url)),
            ("VoiceMethod", Self::value(&self.voice_method)),
            ("VoiceFallbackUrl", Self::value(&self.voice_fallback_url)),
            (
                "VoiceFallbackMethod",
                Self::value(&self.voice_fallback_method),
            ),
            (
                "VoiceApplicationSid",
                Self::value(&self.voice_application_sid),
            ),
        ]
        .into_iter()
        .filter(|(k, v)| !(k.ends_with("Method") && v.is_empty()))
        .collect()
    }
}

/// How a Twilio number's calls are forwarded while its Calls setting is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forwarding {
    pub to: String,
    pub ring_seconds: u32,
}

/// The forwarding mode in a connection's settings, or None while Calls is off.
/// Unknown or incomplete settings are off rather than a voice answer invented from them.
pub fn forwarding(settings: &Value) -> Option<Forwarding> {
    let calls = &settings["calls"];
    if calls["mode"] != "forward" {
        return None;
    }
    let to = calls["forwardTo"].as_str()?.to_owned();
    let ring_seconds = u32::try_from(calls["ringSeconds"].as_u64()?).ok()?;
    saved_voice(settings)?;
    (textable(&to) && (10..=40).contains(&ring_seconds)).then_some(Forwarding { to, ring_seconds })
}

/// The AI receptionist mode in a connection's settings, or None while Calls is off.
/// Unknown or incomplete settings are off rather than a voice answer invented from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receptionist {
    /// None answers messages only; a booking type the admin picked may offer times.
    pub booking_type: Option<i64>,
    /// The words a call opens with, empty for HighWest's own.
    pub greeting: String,
    /// How the business wants its calls handled, in its own words.
    pub instructions: String,
    /// None is Twilio's own choice.
    pub voice: Option<&'static CallVoice>,
    /// The person a caller may be passed to. None takes a message instead.
    pub transfer: Option<Forwarding>,
}

/// A voice Twilio can speak a live call in.
#[derive(Debug, PartialEq, Eq)]
pub struct CallVoice {
    pub id: &'static str,
    pub provider: &'static str,
    pub name: &'static str,
}

const fn call_voice(id: &'static str, provider: &'static str, name: &'static str) -> CallVoice {
    CallVoice { id, provider, name }
}

impl CallVoice {
    /// Its name in a `<Say>`, where Twilio wants the maker's name in front.
    pub fn in_say(&self) -> String {
        match self.provider {
            "Google" => format!("Google.{}", self.id),
            "Amazon" => format!("Polly.{}", self.id),
            _ => self.id.to_owned(),
        }
    }
}

/// The most characters of a greeting and of the instructions.
pub const GREETING_MAX: usize = 300;
pub const INSTRUCTIONS_MAX: usize = 2_000;

pub const CALL_VOICES: [CallVoice; 8] = [
    call_voice("en-US-Chirp3-HD-Aoede", "Google", "Aoede, a woman's voice"),
    call_voice("en-US-Chirp3-HD-Kore", "Google", "Kore, a woman's voice"),
    call_voice("en-US-Chirp3-HD-Charon", "Google", "Charon, a man's voice"),
    call_voice("en-US-Chirp3-HD-Puck", "Google", "Puck, a man's voice"),
    call_voice("Joanna-Neural", "Amazon", "Joanna, a woman's voice"),
    call_voice("Matthew-Neural", "Amazon", "Matthew, a man's voice"),
    call_voice("Telnyx.NaturalHD.astra", "Telnyx", "Astra"),
    call_voice("Telnyx.Natural.abbie", "Telnyx", "Abbie"),
];

/// The voices a text provider's calls can be spoken in.
pub fn call_voices(kind: &str) -> impl Iterator<Item = &'static CallVoice> {
    let telnyx = kind == "telnyx";
    CALL_VOICES
        .iter()
        .filter(move |v| (v.provider == "Telnyx") == telnyx)
}

pub fn receptionist(settings: &Value) -> Option<Receptionist> {
    let calls = &settings["calls"];
    if calls["mode"] != "receptionist" {
        return None;
    }
    let booking_type = match calls.get("bookingType") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64()?),
    };
    saved_voice(settings)?;
    let text = |k: &str| calls[k].as_str().unwrap_or("").trim().to_owned();
    let transfer = calls["transferTo"]
        .as_str()
        .filter(|to| textable(to))
        .map(|to| Forwarding {
            to: to.to_owned(),
            ring_seconds: 20,
        });
    Some(Receptionist {
        booking_type,
        greeting: text("greeting"),
        instructions: text("instructions"),
        voice: CALL_VOICES.iter().find(|v| calls["voice"] == v.id),
        transfer,
    })
}

/// Whether the AI receptionist answers, which is the only voicemail HighWest hears of.
pub(crate) fn takes_messages(c: &rusqlite::Connection) -> rusqlite::Result<bool> {
    Ok(crate::email::active(c, "text")?.is_some_and(|x| receptionist(&x.settings).is_some()))
}

/// Whether HighWest answers the number, for switching between modes without reading the
/// number's routing again or overwriting the one saved copy. Mode `people` is off in all but
/// that: people ring first, and nothing answers after them.
pub fn calls_answered(settings: &Value) -> bool {
    forwarding(settings).is_some()
        || receptionist(settings).is_some()
        || (settings["calls"]["mode"] == "people" && saved_voice(settings).is_some())
}

/// The saved voice routing in a connection's settings, if a complete one is there.
pub fn saved_voice(settings: &Value) -> Option<VoiceRouting> {
    VoiceRouting::from_settings(&settings["calls"]["savedVoice"])
}

/// XML text or an attribute value. Every value Twilio did not itself invent is passed
/// through this before it goes into TwiML.
pub(crate) fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The voice answer while forwarding is on. Twilio's `<Dial>` documentation says the caller's
/// number may be passed through: the `From` number of its inbound request is an allowed caller id.
fn forward_twiml(held: &HeldRequest, forwarding: &Forwarding, caller: &str) -> String {
    let base = held.url.split_once('?').map_or(held.url, |(base, _)| base);
    let action = format!("{base}?dial=1");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response>{}</Response>"#,
        dial_verb(forwarding, &action, caller)
    )
}

/// `<Dial>` for the business's own phone, posting its result to `action`.
pub(crate) fn dial_verb(forwarding: &Forwarding, action: &str, caller: &str) -> String {
    // A withheld or odd caller id would make Twilio refuse the dial; its default is used instead.
    let caller_id = if phone_shaped(caller) {
        format!(r#" callerId="{}""#, xml(caller))
    } else {
        String::new()
    };
    format!(
        r#"<Dial timeout="{}" action="{}" method="POST"{caller_id}>{}</Dial>"#,
        forwarding.ring_seconds,
        xml(action),
        xml(&forwarding.to)
    )
}

/// E.164: a plus and 8 to 15 digits.
fn phone_shaped(s: &str) -> bool {
    s.strip_prefix('+')
        .is_some_and(|d| (8..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()))
}

/// The answer to Twilio's post back after `<Dial>` ends. No answer is recorded, and only a
/// missed call is told anything before the hangup.
pub fn dial_result_twiml(missed: bool, text_back: bool) -> String {
    let say = if !missed {
        ""
    } else if text_back {
        "<Say>Sorry, nobody could take your call. We&apos;ll text you shortly.</Say>"
    } else {
        "<Say>Sorry, nobody could take your call.</Say>"
    };
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><Response>{say}<Hangup/></Response>"#)
}

pub trait TextProvider: Send + Sync {
    /// The key works and the business's number is in this account.
    fn check(&self) -> Result<(), ProviderError>;
    /// The account's numbers HighWest may send texts from.
    fn numbers(&self) -> Result<Vec<String>, ProviderError>;
    /// Points the number's incoming texts at HighWest's hook address, and its call-status
    /// reports too where that changes no voice routing. It never writes the number's voice
    /// answering address or takes over a call-control application.
    fn set_up(&self, hook_url: &str, call_url: &str) -> Result<TextSetUp, ProviderError>;
    /// Sends one text; the provider's id for it.
    fn send(&self, m: &OutText) -> Result<String, ProviderError>;
    /// Looks for a text sent at or after `sent_at`. Only `Found` is ever acted on.
    fn find(&self, m: &OutText, sent_at: i64) -> Found;
    /// Gets one photo a text in came with, from the address `read_hook` or `since` gave.
    fn photo(&self, net: &Net, url: &str) -> Result<Vec<u8>, ProviderError>;
    /// Checks the signature against the original URL, raw body and receipt time, then parses.
    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError>;
    /// The same for a call-status report or incoming-call webhook.
    fn read_call(&self, held: &HeldRequest) -> Result<CallHook, ProviderError>;
    /// Whether Twilio signed this request to open a live call's connection.
    fn opens_live(&self, _held: &HeldRequest) -> bool {
        false
    }
    /// The provider's own word for where the number stands on a US texting campaign, "" when it
    /// is on none. None when one question can't tell: Twilio would have to be asked about every
    /// Messaging Service in the account.
    fn registration(&self) -> Option<Result<String, ProviderError>> {
        None
    }
    /// Rejects the call at the provider. Only Telnyx needs one; Twilio's answer carries it.
    fn reject_call(&self, _reject: &CallReject) -> Result<(), ProviderError> {
        Ok(())
    }

    /// Reads the number's voice routing.
    fn read_voice(&self) -> Result<VoiceRouting, ProviderError>;

    /// Points the number at HighWest again without reading its current routing into the saved one.
    fn point_voice(&self, voice_url: &str) -> Result<(), ProviderError>;

    /// Whether calls to the number now come to `voice_url`.
    fn voice_points_at(&self, voice_url: &str) -> Result<bool, ProviderError>;

    /// Writes back a routing `read_voice` returned, empty values included.
    fn restore_voice(&self, saved: &VoiceRouting) -> Result<(), ProviderError>;

    /// Makes what calls from and to a browser need in the account. `made` keeps each thing as it
    /// is made, so a try that broke off goes on from there and `unmake_calls` finds them all.
    fn make_calls(&self, voice_url: &str, made: &mut Value) -> Result<(), ProviderError>;
    /// Removes exactly what `made` names, and each thing from it once it is gone.
    fn unmake_calls(&self, voice_url: &str, made: &mut Value) -> Result<(), ProviderError>;
    /// What one person's browser signs in with.
    fn make_caller(&self, made: &Value) -> Result<Value, ProviderError>;
    /// A short-lived login for `make_caller`'s answer. It can be called and can call nobody.
    fn login(&self, made: &Value, caller: &Value, now: i64) -> Option<String>;
    /// Starts a call from the business's number; its id, when the provider's answer has one.
    fn start_call(&self, made: &Value, call: &OutCall) -> Result<Option<String>, ProviderError>;
    /// Sends a call on to the document at `url`, or ends it.
    fn change_call(&self, made: &Value, sid: &str, url: Option<&str>) -> Result<(), ProviderError>;

    /// One page of texts in (Twilio) or blocked numbers (Telnyx) since `since`, from the
    /// provider's own list, for the start-up backstop; `page` is what an earlier call gave as
    /// the next one.
    /// None when the provider keeps no such list.
    fn since(&self, since: i64, page: Option<&str>) -> Option<Result<Page, ProviderError>>;
}

// ---- Numbers, words and length ----------------------------------------------------------------

/// Area codes in +1 that belong to other countries (the Caribbean and Bermuda): texts there are
/// international, and they are the usual ground for premium and pumping fraud.
const NOT_US_OR_CANADA: [&str; 21] = [
    "242", "246", "264", "268", "284", "345", "441", "473", "649", "658", "664", "721", "758",
    "767", "784", "809", "829", "849", "868", "869", "876",
];

/// Area codes in +1 that are nobody's mobile: toll-free (8YY and the reserved 88x), personal
/// and service codes (5YY), and the non-geographic 456, 600, 622, 700 and 710.
fn not_a_mobile(area: &str) -> bool {
    let b = area.as_bytes();
    (b[0] == b'8' && (b[1] == b[2] || b[1] == b'8'))
        || (b[0] == b'5' && (b[1] == b[2] || ("521"..="533").contains(&area)))
        || matches!(area, "456" | "600" | "622" | "700" | "710")
}

/// A number HighWest may text: a ten-digit US or Canadian number, US territories included.
/// Short codes, premium (900, 976), service and emergency codes (N11), toll-free and other
/// non-geographic codes, other countries in +1 and anything outside +1 are refused.
pub fn textable(number: &str) -> bool {
    let Some(d) = number.strip_prefix("+1") else {
        return false;
    };
    let b = d.as_bytes();
    b.len() == 10
        && b.iter().all(u8::is_ascii_digit)
        && b[0] >= b'2'
        && b[3] >= b'2'
        && !(b[1] == b'1' && b[2] == b'1')
        && !(b[4] == b'1' && b[5] == b'1')
        && !matches!(&d[..3], "900" | "976")
        && !NOT_US_OR_CANADA.contains(&&d[..3])
        && !not_a_mobile(&d[..3])
        && &d[3..6] != "976"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    Stop,
    Start,
}

/// A stop or start word, alone, in any case, with any spaces or punctuation around it. "Opt out"
/// and "stop all" count in two words as in one, and "arrêt" is the stop word in French.
pub fn keyword(body: &str) -> Option<Keyword> {
    // Some phones send ê as an e and a separate accent.
    let body = body.replace('\u{302}', "");
    let words: Vec<&str> = body
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    match words.join(" ").to_uppercase().as_str() {
        "STOP" | "STOPALL" | "STOP ALL" | "UNSUBSCRIBE" | "END" | "QUIT" | "CANCEL" | "REVOKE"
        | "OPTOUT" | "OPT OUT" | "ARRET" | "ARRÊT" => Some(Keyword::Stop),
        "START" | "UNSTOP" | "YES" => Some(Keyword::Start),
        _ => None,
    }
}

/// Words that may mean "stop texting me" without being a stop word: a person decides.
pub fn asks_to_stop(body: &str) -> bool {
    let lower = body
        .to_lowercase()
        .replace(['\u{2019}', '\'', '\u{302}'], "");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |w: &str| words.contains(&w);
    let phrase = |p: &str| words.join(" ").contains(p);
    has("stop")
        || has("arret")
        || has("arrêt")
        || has("unsubscribe")
        || has("optout")
        || phrase("opt out")
        || phrase("remove me")
        || phrase("take me off")
        || phrase("dont text")
        || phrase("do not text")
        || phrase("no more texts")
        || phrase("leave me alone")
        || phrase("wrong number")
}

/// What a text in with a picture or another file and no words says instead of nothing. HighWest
/// wrote these, so they start no workflow by a word and are no question for Cx Agent.
pub const WORDLESS: [&str; 2] = ["Sent a picture", "Sent a file"];

/// The words of a text in; `media` is the kind of the first file with it, empty when unknown.
fn words_of(text: &str, media: Option<&str>) -> String {
    match media {
        Some(kind) if text.trim().is_empty() => {
            let file = !kind.is_empty() && !kind.starts_with("image/");
            WORDLESS[usize::from(file)].to_owned()
        }
        _ => text.to_owned(),
    }
}

const GSM: &str = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";
const GSM_EXT: &str = "^{}\\[~]|€\u{c}";
/// The most texts one message may take.
pub const MAX_SEGMENTS: usize = 10;

/// Characters and texts a message takes: 160 plain characters in one text, 153 each once it is
/// split; with any character outside the plain set, 70 and then 67.
pub fn segments(body: &str) -> (usize, usize) {
    let chars = body.chars().count();
    if chars == 0 {
        return (0, 0);
    }
    let plain = body.chars().all(|c| GSM.contains(c) || GSM_EXT.contains(c));
    let (units, one, each): (Vec<usize>, usize, usize) = if plain {
        (
            body.chars()
                .map(|c| 1 + usize::from(GSM_EXT.contains(c)))
                .collect(),
            160,
            153,
        )
    } else {
        (body.chars().map(|c| c.len_utf16()).collect(), 70, 67)
    };
    if units.iter().sum::<usize>() <= one {
        return (chars, 1);
    }
    // A concatenated text never splits an escaped plain character or a surrogate pair. The
    // space that leaves unused at a boundary still counts, so this is not simply units / 153.
    let mut texts = 1;
    let mut used = 0;
    for units in units {
        if used + units > each {
            texts += 1;
            used = 0;
        }
        used += units;
    }
    (chars, texts)
}

/// "48 characters, 1 text"; nothing while nothing is written.
pub fn length_words(body: &str) -> String {
    let (chars, texts) = segments(body);
    if chars == 0 {
        return String::new();
    }
    format!(
        "{chars} {}, {texts} {}",
        if chars == 1 {
            "character"
        } else {
            "characters"
        },
        if texts == 1 { "text" } else { "texts" }
    )
}

// ---- Twilio -----------------------------------------------------------------------------------

pub struct Twilio {
    pub base: String,
    pub account: String,
    pub token: Secret,
    pub number: String,
    pub forwarding: Option<Forwarding>,
    pub receptionist: bool,
}

impl Twilio {
    fn auth(&self) -> String {
        format!(
            "Basic {}",
            STANDARD.encode(format!("{}:{}", self.account, self.token.0))
        )
    }

    fn path(&self, rest: &str) -> String {
        format!(
            "{}/2010-04-01/Accounts/{}{rest}",
            self.base,
            crate::web::url_encode(&self.account)
        )
    }

    fn get(&self, rest: &str) -> ureq::Request {
        agent()
            .get(&self.path(rest))
            .set("Authorization", &self.auth())
    }

    fn post(&self, rest: &str) -> ureq::Request {
        agent()
            .post(&self.path(rest))
            .set("Authorization", &self.auth())
    }

    /// The update path of the business number's own row.
    fn number_path(&self) -> Result<String, ProviderError> {
        let row = self.number_row()?;
        let id = row["sid"].as_str().unwrap_or("");
        Ok(format!(
            "/IncomingPhoneNumbers/{}.json",
            crate::web::url_encode(id)
        ))
    }

    /// The number's voice routing before HighWest points it here. A SIP trunk answers first in
    /// Twilio, and this feature does not take a trunk over.
    fn voice_before(&self) -> Result<(String, VoiceRouting), ProviderError> {
        let row = self.number_row()?;
        if row["trunk_sid"].as_str().is_some_and(|sid| !sid.is_empty()) {
            return Err(ProviderError::Permanent("trunked"));
        }
        let id = row["sid"].as_str().unwrap_or("");
        let path = format!("/IncomingPhoneNumbers/{}.json", crate::web::url_encode(id));
        Ok((path, VoiceRouting::from_twilio(&row)?))
    }

    fn point_voice_at(&self, path: &str, voice_url: &str) -> Result<(), ProviderError> {
        answer(
            self.post(path).send_form(&[
                ("VoiceUrl", voice_url),
                ("VoiceMethod", "POST"),
                // A TwiML App answers before every voice URL, so it is cleared while HighWest
                // answers and written back by `restore_voice`.
                ("VoiceApplicationSid", ""),
            ]),
            false,
        )
        .map_err(|(e, _)| e)?;
        Ok(())
    }

    /// The business number's own row in this account.
    fn number_row(&self) -> Result<Value, ProviderError> {
        let q = format!(
            "/IncomingPhoneNumbers.json?PhoneNumber={}",
            crate::web::url_encode(&self.number)
        );
        let res = answer(self.get(&q).call(), false).map_err(|(e, _)| e)?;
        json_of(res)["incoming_phone_numbers"]
            .as_array()
            .and_then(|rows| rows.first())
            .cloned()
            .filter(|row| row["sid"].as_str().is_some_and(|sid| !sid.is_empty()))
            .ok_or(ProviderError::Permanent("unknown_number"))
    }

    /// Twilio's signature: HMAC-SHA1 with the auth token over the full URL it called, then every
    /// posted name and value in name order, base64.
    fn signed(&self, held: &HeldRequest) -> bool {
        let Ok(mut mac) = <Hmac<sha1::Sha1> as Mac>::new_from_slice(self.token.0.as_bytes()) else {
            return false;
        };
        let mut pairs: Vec<(String, String)> = form_urlencoded::parse(held.body)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.sort();
        mac.update(held.url.as_bytes());
        for (k, v) in &pairs {
            mac.update(k.as_bytes());
            mac.update(v.as_bytes());
        }
        let expected = STANDARD.encode(mac.finalize().into_bytes());
        same(
            header(held, "x-twilio-signature").as_bytes(),
            expected.as_bytes(),
        )
    }

    /// One page of a Twilio list, and the next page's address, which is only ever Twilio's own
    /// path for this account. A page or next address it cannot read is an error, never the end.
    fn paged(
        &self,
        rest: &str,
        list: &str,
        rows: &str,
    ) -> Result<(Vec<Value>, Option<String>), ProviderError> {
        let prefix = format!(
            "/2010-04-01/Accounts/{}/{}?",
            crate::web::url_encode(&self.account),
            list
        );
        let v = json_of(answer(self.get(rest).call(), false).map_err(|(e, _)| e)?);
        let Some(items) = v[rows].as_array() else {
            return Err(ProviderError::Temporary("unreadable"));
        };
        let next = match &v["next_page_uri"] {
            Value::Null => None,
            u => match u.as_str().and_then(|u| u.strip_prefix(&prefix)) {
                Some(q) => Some(format!("/{list}?{q}")),
                None => return Err(ProviderError::Temporary("bad_next_page")),
            },
        };
        Ok((items.clone(), next))
    }

    /// One page of the account's incoming phone numbers.
    fn numbers_page(&self, rest: &str) -> Result<(Vec<Value>, Option<String>), ProviderError> {
        self.paged(rest, "IncomingPhoneNumbers.json", "incoming_phone_numbers")
    }

    /// One page of messages.
    fn page(&self, rest: &str) -> Result<(Vec<Value>, Option<String>), ProviderError> {
        self.paged(rest, "Messages.json", "messages")
    }

    fn list(&self, q: &str) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        let mut rest = format!("/Messages.json?{q}");
        for _ in 0..10 {
            let (messages, next) = self.page(&rest)?;
            out.extend(messages);
            let Some(next) = next else { return Ok(out) };
            rest = next;
        }
        // A list cut short is not a complete one.
        Err(ProviderError::Temporary("too_many"))
    }
}

/// Twilio's error codes, as HighWest's own.
fn twilio_code(code: i64) -> &'static str {
    match code {
        21610 => "opted_out_at_provider",
        21211 | 21614 | 21612 | 21408 | 30006 => "bad_number",
        // 30032 and 30034: a toll-free or ten-digit number not yet registered for texts.
        21606 | 21659 | 21660 | 30032 | 30034 => "sender_not_ready",
        // It could not fetch the photo, or would not take it.
        11200 | 12300 | 21620 | 30019 => "bad_photo",
        _ => "refused",
    }
}

fn twilio_time(s: &str) -> Option<i64> {
    jiff::fmt::rfc2822::parse(s)
        .ok()
        .map(|z| z.timestamp().as_millisecond())
}

fn date(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| t.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

impl TextProvider for Twilio {
    fn check(&self) -> Result<(), ProviderError> {
        self.number_row().map(|_| ())
    }

    fn numbers(&self) -> Result<Vec<String>, ProviderError> {
        let mut out = Vec::new();
        let mut rest = "/IncomingPhoneNumbers.json?PageSize=100".to_owned();
        for _ in 0..10 {
            let (page, next) = self.numbers_page(&rest)?;
            out.extend(
                page.iter()
                    .filter(|n| n["capabilities"]["sms"].as_bool() == Some(true))
                    .filter_map(|n| n["phone_number"].as_str())
                    .filter(|n| textable(n))
                    .map(str::to_owned),
            );
            let Some(next) = next else {
                out.sort();
                out.dedup();
                return Ok(out);
            };
            rest = next;
        }
        // A list cut short is not a complete one.
        Err(ProviderError::Temporary("too_many"))
    }

    fn set_up(&self, hook_url: &str, call_url: &str) -> Result<TextSetUp, ProviderError> {
        let Ok(row) = self.number_row() else {
            return Ok(TextSetUp {
                texts_automatic: false,
                calls_automatic: false,
                call_status_elsewhere: false,
            });
        };
        let id = row["sid"].as_str().unwrap_or("");
        let path = format!("/IncomingPhoneNumbers/{}.json", crate::web::url_encode(id));
        let texts_automatic = answer(
            self.post(&path)
                .send_form(&[("SmsUrl", hook_url), ("SmsMethod", "POST")]),
            false,
        )
        .is_ok();
        let status_callback = row["status_callback"].as_str().unwrap_or("");
        let status_method = row["status_callback_method"].as_str().unwrap_or("");
        let call_status_elsewhere = !status_callback.is_empty() && status_callback != call_url;
        // The status callback is a report after the call ends, not the number's voice answer.
        // Another application's report address is left exactly as it is.
        let calls_automatic = !call_status_elsewhere
            && if status_callback == call_url && status_method == "POST" {
                true
            } else {
                answer(
                    self.post(&path).send_form(&[
                        ("StatusCallback", call_url),
                        ("StatusCallbackMethod", "POST"),
                    ]),
                    false,
                )
                .is_ok()
            };
        Ok(TextSetUp {
            texts_automatic,
            calls_automatic,
            call_status_elsewhere,
        })
    }

    fn read_voice(&self) -> Result<VoiceRouting, ProviderError> {
        let (_, before) = self.voice_before()?;
        Ok(before)
    }

    fn point_voice(&self, voice_url: &str) -> Result<(), ProviderError> {
        let (path, _) = self.voice_before()?;
        self.point_voice_at(&path, voice_url)
    }

    fn voice_points_at(&self, voice_url: &str) -> Result<bool, ProviderError> {
        let now = self.read_voice()?;
        // A TwiML application supersedes the voice address, and Twilio's answer need not say
        // that clearing it failed.
        Ok(now.voice_url.as_deref() == Some(voice_url)
            && now
                .voice_method
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("POST"))
            && matches!(now.voice_application_sid.as_deref(), None | Some("")))
    }

    fn restore_voice(&self, saved: &VoiceRouting) -> Result<(), ProviderError> {
        let path = self.number_path()?;
        answer(self.post(&path).send_form(&saved.form()), false).map_err(|(e, _)| e)?;
        Ok(())
    }

    fn send(&self, m: &OutText) -> Result<String, ProviderError> {
        let res = answer(
            self.post("/Messages.json").send_form(
                &[
                    ("To", m.to),
                    ("From", m.from),
                    ("Body", m.words()),
                    ("StatusCallback", m.status_url),
                    ("MediaUrl", m.media_url.unwrap_or("")),
                ]
                .into_iter()
                .filter(|(name, value)| {
                    !value.is_empty() || (*name == "Body" && m.media_url.is_none())
                })
                .collect::<Vec<_>>(),
            ),
            true,
        );
        match res {
            Ok(res) => match json_of(res)["sid"].as_str() {
                Some(id) if !id.is_empty() => Ok(id.to_owned()),
                _ => Err(ProviderError::Unknown("no_id")),
            },
            Err((ProviderError::Permanent(_), body)) => Err(ProviderError::Permanent(twilio_code(
                body["code"].as_i64().unwrap_or(0),
            ))),
            Err((e, _)) => Err(e),
        }
    }

    fn find(&self, m: &OutText, sent_at: i64) -> Found {
        // Twilio keeps no metadata of ours: the same text, to the same number, from ours, made
        // after the call began.
        let q = format!(
            "To={}&From={}&DateSent%3E={}&PageSize=50",
            crate::web::url_encode(m.to),
            crate::web::url_encode(m.from),
            date(sent_at - 86_400_000)
        );
        match self.list(&q) {
            Ok(list) => list
                .iter()
                .find(|x| {
                    // A photo sent alone has no words there.
                    (x["body"] == m.body || (x["body"] == "" && m.body == WORDLESS[0]))
                        && x["date_created"]
                            .as_str()
                            .and_then(twilio_time)
                            .is_some_and(|t| t >= sent_at - 120_000)
                })
                .and_then(|x| x["sid"].as_str())
                .map_or(Found::NotSent, |id| Found::Found(id.to_owned())),
            Err(_) => Found::CannotTell,
        }
    }

    /// The key goes to Twilio's own address for this account and nowhere else: where Twilio
    /// sends HighWest on to is one of its file stores, asked without it.
    fn photo(&self, net: &Net, url: &str) -> Result<Vec<u8>, ProviderError> {
        let Some(rest) = url.strip_prefix(&self.path("/Messages/")) else {
            return Err(photos::NOT_THEIRS);
        };
        let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
        // Its list of texts says how many files each has; which ones, only the text's own list.
        let media = match rest.split_once("/Media.json#") {
            Some((sid, i)) if plain(sid) => {
                let list = self.get(&format!("/Messages/{sid}/Media.json")).call();
                let list = json_of(answer(list, false).map_err(|(e, _)| e)?);
                let i: usize = i.parse().map_err(|_| photos::NOT_THEIRS)?;
                let media = list["media_list"][i]["sid"].as_str();
                format!("{sid}/Media/{}", media.ok_or(photos::NOT_THEIRS)?)
            }
            _ => rest.to_owned(),
        };
        match media.split_once("/Media/") {
            Some((sid, file)) if plain(sid) && plain(file) => {}
            _ => return Err(photos::NOT_THEIRS),
        }
        let first = self.get(&format!("/Messages/{media}")).call();
        let on = match &first {
            Ok(res) if (300..400).contains(&res.status()) => res.header("location"),
            _ => None,
        };
        match on {
            // shortcut: Twilio doesn't document these hosts; add one here if it starts using it.
            Some(to) => photos::get_public(net, to, |host, path| {
                host.ends_with(".twiliocdn.com")
                    || (host == "s3-external-1.amazonaws.com"
                        && path.starts_with("/media.twiliocdn.com/"))
            }),
            None => photos::read_photo(answer(first, false).map_err(|(e, _)| e)?),
        }
    }

    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError> {
        if held.method != "POST" || !self.signed(held) {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let f = crate::email::form_fields(header(held, "content-type"), held.body);
        let get = |k: &str| f.get(k).map_or("", String::as_str);
        if get("AccountSid") != self.account {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let sid = get("MessageSid");
        let status = get("MessageStatus");
        if status.is_empty() || status == "received" {
            // A text in. Twilio's signature carries no time: our receipt time is when it
            // happened, and its id is never taken twice.
            return Ok(Hook {
                once: (!sid.is_empty()).then(|| sid.to_owned()),
                items: vec![Incoming::Reply {
                    from: get("From").to_owned(),
                    name: String::new(),
                    to: get("To").to_owned(),
                    subject: String::new(),
                    body: words_of(
                        get("Body"),
                        get("NumMedia")
                            .parse()
                            .is_ok_and(|n: u32| n > 0)
                            .then(|| get("MediaContentType0")),
                    ),
                    in_reply_to: None,
                    mail_id: None,
                    mail_refs: None,
                    automated: false,
                    auto_reply: false,
                    no_auto: false,
                    provider_id: (!sid.is_empty()).then(|| sid.to_owned()),
                    at: held.received_at,
                    media: (0..get("NumMedia").parse().unwrap_or(0).min(10))
                        .map(|i: u32| {
                            let url = get(&format!("MediaUrl{i}")).to_owned();
                            (url, get(&format!("MediaContentType{i}")).to_owned())
                        })
                        .collect(),
                    files: Vec::new(),
                    checked: true,
                }],
            });
        }
        let code = get("ErrorCode").parse::<i64>().unwrap_or(0);
        let mut items = Vec::new();
        let provider_id = (!sid.is_empty()).then(|| sid.to_owned());
        match status {
            "delivered" => items.push(Incoming::Status {
                provider_id,
                our_id: None,
                delivered: true,
                error_code: None,
                at: held.received_at,
            }),
            "undelivered" | "failed" => {
                items.push(Incoming::Status {
                    provider_id,
                    our_id: None,
                    delivered: false,
                    error_code: Some(twilio_code(code)),
                    at: held.received_at,
                });
                if code == 21610 {
                    items.push(Incoming::OptOut {
                        address: get("To").to_owned(),
                        at: held.received_at,
                    });
                }
            }
            _ => {}
        }
        // Each status is taken once: a replayed 21610 cannot re-apply an old opt-out.
        let once = (!sid.is_empty()).then(|| format!("{sid}:{status}"));
        Ok(Hook { once, items })
    }

    fn opens_live(&self, held: &HeldRequest) -> bool {
        held.method == "GET" && self.signed(held)
    }

    fn read_call(&self, held: &HeldRequest) -> Result<CallHook, ProviderError> {
        if held.method != "POST" || !self.signed(held) {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let f = crate::email::form_fields(header(held, "content-type"), held.body);
        let get = |k: &str| f.get(k).map_or("", String::as_str);
        if get("AccountSid") != self.account {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let inbound = get("Direction") == "inbound";
        let answers = Answers {
            forwarding: self.forwarding.as_ref(),
            receptionist: self.receptionist,
        };
        read_call_form(held, &f, inbound, &answers)
    }

    fn make_calls(&self, _voice_url: &str, made: &mut Value) -> Result<(), ProviderError> {
        if made["key"].is_string() {
            return Ok(());
        }
        let key = self
            .post("/Keys.json")
            .send_form(&[("FriendlyName", "HighWest calls")]);
        let key = json_of(answer(key, false).map_err(|(e, _)| e)?);
        let (Some(sid), Some(secret)) = (key["sid"].as_str(), key["secret"].as_str()) else {
            return Err(ProviderError::Temporary("unreadable"));
        };
        made["key"] = sid.into();
        made["secret"] = secret.into();
        Ok(())
    }

    fn unmake_calls(&self, _voice_url: &str, made: &mut Value) -> Result<(), ProviderError> {
        if let Some(sid) = made["key"].as_str() {
            let path = self.path(&format!("/Keys/{}.json", crate::web::url_encode(sid)));
            gone(
                agent()
                    .delete(&path)
                    .set("Authorization", &self.auth())
                    .call(),
            )?;
        }
        *made = json!({});
        Ok(())
    }

    fn make_caller(&self, _made: &Value) -> Result<Value, ProviderError> {
        // Twilio takes letters, digits and underscores in a name.
        let name = crate::email::random_token().replace('-', "_");
        Ok(json!({ "id": format!("highwest_{name}") }))
    }

    fn login(&self, made: &Value, caller: &Value, now: i64) -> Option<String> {
        let (key, at) = (made["key"].as_str()?, now / 1000);
        // No outgoing application: this login only ever takes calls.
        let claims = json!({
            "jti": format!("{key}-{}", crate::email::random_token()),
            "iss": key,
            "sub": self.account,
            "iat": at,
            "exp": at + LOGIN_SECONDS,
            "grants": { "identity": caller["id"].as_str()?, "voice": { "incoming": { "allow": true } } },
        });
        let head = json!({ "typ": "JWT", "alg": "HS256", "cty": "twilio-fpa;v=1" });
        hs256(&head, &claims, made["secret"].as_str()?.as_bytes())
    }

    fn start_call(&self, _made: &Value, call: &OutCall) -> Result<Option<String>, ProviderError> {
        let to = match call.to {
            Ring::Browser(who) => format!("client:{}", who["id"].as_str().unwrap_or("")),
            Ring::Cell(phone) => phone.to_owned(),
        };
        let started = answer(
            self.post("/Calls.json").send_form(&[
                ("To", to.as_str()),
                ("From", &self.number),
                ("Url", call.url),
                ("Method", "POST"),
                ("StatusCallback", call.status_url),
                ("StatusCallbackMethod", "POST"),
                ("Timeout", &call.ring_seconds.to_string()),
                ("TimeLimit", &CALL_SECONDS.to_string()),
            ]),
            true,
        );
        let started = json_of(started.map_err(|(e, _)| e)?);
        Ok(started["sid"].as_str().map(str::to_owned))
    }

    fn change_call(
        &self,
        _made: &Value,
        sid: &str,
        url: Option<&str>,
    ) -> Result<(), ProviderError> {
        let path = format!("/Calls/{}.json", crate::web::url_encode(sid));
        let form = match url {
            Some(url) => vec![("Url", url), ("Method", "POST")],
            None => vec![("Status", "completed")],
        };
        answer(self.post(&path).send_form(&form), false)
            .map(|_| ())
            .map_err(|(e, _)| e)
    }

    fn since(&self, since: i64, page: Option<&str>) -> Option<Result<Page, ProviderError>> {
        let q = format!(
            "/Messages.json?To={}&DateSent%3E={}&PageSize=100",
            crate::web::url_encode(&self.number),
            date(since)
        );
        Some(self.page(page.unwrap_or(&q)).map(|(list, next)| {
            let items = list
                .iter()
                .filter(|x| x["direction"] == "inbound")
                .filter_map(|x| {
                    let at = x["date_created"].as_str().and_then(twilio_time)?;
                    (at >= since).then(|| Incoming::Reply {
                        from: x["from"].as_str().unwrap_or("").to_owned(),
                        name: String::new(),
                        to: x["to"].as_str().unwrap_or("").to_owned(),
                        subject: String::new(),
                        body: words_of(
                            x["body"].as_str().unwrap_or(""),
                            // The list says how many, not what kind.
                            x["num_media"]
                                .as_str()
                                .and_then(|n| n.parse().ok())
                                .is_some_and(|n: u32| n > 0)
                                .then_some(""),
                        ),
                        in_reply_to: None,
                        mail_id: None,
                        mail_refs: None,
                        automated: false,
                        auto_reply: false,
                        no_auto: false,
                        provider_id: x["sid"].as_str().map(str::to_owned),
                        at,
                        media: x["sid"].as_str().map_or(Vec::new(), |sid| {
                            let files: u32 = x["num_media"]
                                .as_str()
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                            (0..files.min(10))
                                .map(|i| {
                                    let list = format!("/Messages/{sid}/Media.json#{i}");
                                    (self.path(&list), String::new())
                                })
                                .collect()
                        }),
                        files: Vec::new(),
                        checked: true,
                    })
                })
                .collect();
            (items, next)
        }))
    }
}

/// What HighWest does with a call to the number.
struct Answers<'a> {
    forwarding: Option<&'a Forwarding>,
    receptionist: bool,
}

/// A post about a call HighWest made to a person, which the address says.
fn leg_post(held: &HeldRequest, f: &std::collections::BTreeMap<String, String>) -> Option<LegPost> {
    let (_, q) = held.url.split_once('?')?;
    let asked = |name: &str| {
        form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    // Telnyx may give how a dialled line went as the call's own status.
    let dialled = match get("DialCallStatus") {
        s if s.is_empty() => get("CallStatus"),
        s => s,
    };
    Some(LegPost {
        token: asked("leg")?,
        step: asked("at").unwrap_or_default(),
        sid: get("CallSid"),
        status: get("CallStatus"),
        dialled,
        seconds: get("DialCallDuration").parse().ok(),
        digits: get("Digits"),
    })
}

/// A JSON Web Token signed with HMAC-SHA256.
fn hs256(head: &Value, claims: &Value, key: &[u8]) -> Option<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    let said = format!(
        "{}.{}",
        B64.encode(head.to_string()),
        B64.encode(claims.to_string())
    );
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).ok()?;
    mac.update(said.as_bytes());
    Some(format!(
        "{said}.{}",
        B64.encode(mac.finalize().into_bytes())
    ))
}

/// What is already gone is as good as removed.
fn gone(r: Result<ureq::Response, ureq::Error>) -> Result<(), ProviderError> {
    match r {
        Err(ureq::Error::Status(404, _)) => Ok(()),
        r => answer(r, false).map(|_| ()).map_err(|(e, _)| e),
    }
}

/// Reads a checked voice post in Twilio's form, which Telnyx's TeXML shares.
fn read_call_form(
    held: &HeldRequest,
    f: &std::collections::BTreeMap<String, String>,
    inbound: bool,
    answers: &Answers,
) -> Result<CallHook, ProviderError> {
    let get = |k: &str| f.get(k).map_or("", String::as_str);
    // Twilio signs the whole URL it called, query included. `dial=1` is the post back of
    // the `<Dial>` above, not the number's end-of-call status callback. `turn=N` is the
    // receptionist's `<Gather>` speech post.
    // `relay=1` ends the receptionist's live conversation, and `through=1` its call to a person.
    let mut dial_result = false;
    let mut session = None;
    let mut turn = None;
    if let Some(leg) = leg_post(held, f) {
        return Ok(CallHook {
            once: None,
            items: Vec::new(),
            answer: CallAnswer::EmptyTwiml,
            reject: None,
            voice: None,
            leg: Some(leg),
        });
    }
    if let Some((_, q)) = held.url.split_once('?') {
        for (k, v) in form_urlencoded::parse(q.as_bytes()) {
            if k.as_ref() == "dial" && v.as_ref() == "1" {
                dial_result = true;
            } else if k.as_ref() == "through" {
                let status = get("DialCallStatus");
                session = Some(Session::Through(matches!(status, "completed" | "answered")));
            } else if k.as_ref() == "relay" {
                let handed: Value = serde_json::from_str(get("HandoffData")).unwrap_or_default();
                let reason = handed["reason"].as_str().unwrap_or("");
                let ended = matches!(get("SessionStatus"), "ended" | "");
                session = Some(Session::Relay(if ended { reason } else { "" }.to_owned()));
            } else if k.as_ref() == "turn" {
                let read = v.parse::<u32>().ok().filter(|n| *n <= 100);
                if turn.is_some() || read.is_none() {
                    return Err(ProviderError::Permanent("bad_turn"));
                }
                turn = read;
            }
        }
    }
    let sid = get("CallSid");
    let at = held.received_at;
    let ended = || {
        vec![Incoming::CallEnded {
            from: get("From").to_owned(),
            to: get("To").to_owned(),
            provider_id: sid.to_owned(),
        }]
    };
    if dial_result {
        let missed =
            matches!(get("DialCallStatus"), "no-answer" | "busy" | "failed") && !sid.is_empty();
        return Ok(CallHook {
            once: missed.then(|| sid.to_owned()),
            items: if missed {
                vec![Incoming::MissedCall {
                    from: get("From").to_owned(),
                    to: get("To").to_owned(),
                    provider_id: Some(sid.to_owned()),
                    at,
                }]
            } else {
                ended()
            },
            answer: CallAnswer::DialResult,
            reject: None,
            voice: None,
            leg: None,
        });
    }
    // A final CallStatus is the number's status callback; anything else is a voice request
    // asking what to do with the call. Twilio's signature carries no time: receipt time is
    // when it happened.
    let status = get("CallStatus");
    let status_callback = matches!(
        status,
        "completed" | "busy" | "no-answer" | "failed" | "canceled"
    );
    let voice_request = inbound && !status_callback;
    // shortcut: `completed` is answered even when what answered was voicemail, so it is
    // never a miss; `failed` and `canceled` are only documented as a dial failure and a
    // REST cancellation, not as the caller hanging up while the business's phone rang.
    // A forwarded call is not a miss before its dial result says so.
    let missed = inbound
        && !sid.is_empty()
        && !answers.receptionist
        && ((voice_request && answers.forwarding.is_none())
            || matches!(status, "busy" | "no-answer"));
    let speech = turn.and_then(|_| {
        let said: String = get("SpeechResult").chars().take(1_000).collect();
        (!said.trim().is_empty()).then(|| said.trim().to_owned())
    });
    let voice = (inbound && !sid.is_empty()).then(|| VoicePost {
        connection_id: 0,
        key: String::new(),
        sid: sid.to_owned(),
        from: get("From").to_owned(),
        to: get("To").to_owned(),
        turn,
        speech,
        status_callback,
        live: false,
        session,
        at,
    });
    Ok(CallHook {
        once: missed.then(|| sid.to_owned()),
        items: if missed {
            vec![Incoming::MissedCall {
                from: get("From").to_owned(),
                to: get("To").to_owned(),
                provider_id: Some(sid.to_owned()),
                at,
            }]
        } else if inbound && status_callback {
            ended()
        } else {
            Vec::new()
        },
        answer: if status_callback {
            CallAnswer::EmptyTwiml
        } else if let Some(forwarding) = answers.forwarding {
            CallAnswer::Twiml(forward_twiml(held, forwarding, get("From")))
        } else {
            CallAnswer::RejectBusy
        },
        reject: None,
        voice,
        leg: None,
    })
}

// ---- Telnyx -----------------------------------------------------------------------------------

/// Telnyx says to refuse a post signed more than five minutes ago.
const TELNYX_WINDOW_MS: i64 = 5 * 60_000;

pub struct Telnyx {
    pub base: String,
    pub api_key: Secret,
    /// Telnyx's public key for webhook signatures, base64.
    pub public_key: String,
    pub number: String,
    pub forwarding: Option<Forwarding>,
    pub receptionist: bool,
}

impl Telnyx {
    fn req(&self, method: &str, path: &str) -> ureq::Request {
        agent()
            .request(method, &format!("{}{path}", self.base))
            .set("Accept", "application/json")
            .set("Authorization", &format!("Bearer {}", self.api_key.0))
    }

    fn number_row(&self) -> Result<Value, ProviderError> {
        // Telnyx's filter finds nothing for anything but digits, and may match part of a number.
        let q = format!(
            "/v2/phone_numbers?filter%5Bphone_number%5D={}",
            crate::web::url_encode(self.number.trim_start_matches('+'))
        );
        let v = json_of(answer(self.req("GET", &q).call(), false).map_err(|(e, _)| e)?);
        v["data"]
            .as_array()
            .and_then(|all| {
                all.iter()
                    .find(|n| n["phone_number"] == self.number.as_str())
            })
            .cloned()
            .ok_or(ProviderError::Permanent("unknown_number"))
    }

    /// Connects the number to one of the account's voice applications, or to none.
    fn connect_number(&self, application: Option<&str>) -> Result<(), ProviderError> {
        let row = self.number_row()?;
        let id = row["id"].as_str().unwrap_or("");
        let path = format!("/v2/phone_numbers/{}", crate::web::url_encode(id));
        let to = json!({ "connection_id": application.unwrap_or("") });
        answer(json_send(self.req("PATCH", &path), to), false).map_err(|(e, _)| e)?;
        Ok(())
    }

    /// The account's TeXML application that answers at `voice_url`.
    fn application(&self, voice_url: &str) -> Result<Option<Value>, ProviderError> {
        let path = "/v2/texml_applications?page%5Bsize%5D=250";
        let v = json_of(answer(self.req("GET", path).call(), false).map_err(|(e, _)| e)?);
        let all = v["data"]
            .as_array()
            .ok_or(ProviderError::Temporary("unreadable"))?;
        Ok(all.iter().find(|a| a["voice_url"] == voice_url).cloned())
    }

    /// The first of the account's outbound voice profiles that lets calls out, but not `except`.
    fn calls_out_by(&self, except: Option<&str>) -> Result<Option<String>, ProviderError> {
        let v = json_of(
            answer(self.req("GET", "/v2/outbound_voice_profiles").call(), false)
                .map_err(|(e, _)| e)?,
        );
        Ok(v["data"]
            .as_array()
            .and_then(|all| {
                all.iter()
                    .find(|p| p["enabled"] != false && p["id"].as_str() != except)
            })
            .and_then(|p| p["id"].as_str())
            .map(str::to_owned))
    }

    /// Makes one thing in the account; what Telnyx says of it, its id among that.
    fn make(&self, path: &str, wanted: Value) -> Result<Value, ProviderError> {
        let made = answer(json_send(self.req("POST", path), wanted), false);
        let made = json_of(made.map_err(|(e, _)| e)?)["data"].take();
        if made["id"].is_string() {
            Ok(made)
        } else {
            Err(ProviderError::Temporary("unreadable"))
        }
    }

    /// Where the account's calls are started and changed.
    fn texml(&self, made: &Value) -> String {
        let account = made["account"].as_str().unwrap_or("");
        format!("/v2/texml/Accounts/{}", crate::web::url_encode(account))
    }

    /// Makes the application, or brings the one with this id up to date. Calls go out by
    /// `profile`, or by the account's own.
    fn save_application(
        &self,
        voice_url: &str,
        id: Option<&str>,
        profile: Option<&str>,
    ) -> Result<String, ProviderError> {
        // Without an outbound voice profile Telnyx lets no call out, so nobody could be put
        // through to a person.
        let profile = match profile {
            Some(ours) => Some(ours.to_owned()),
            None => self.calls_out_by(None)?,
        };
        let mut wanted = json!({
            "friendly_name": "HighWest",
            "voice_url": voice_url,
            "voice_method": "post",
            "status_callback": voice_url,
            "status_callback_method": "post",
        });
        if let Some(profile) = profile {
            wanted["outbound"] = json!({ "outbound_voice_profile_id": profile });
        }
        let req = match id {
            Some(id) => {
                let id = crate::web::url_encode(id);
                self.req("PATCH", &format!("/v2/texml_applications/{id}"))
            }
            None => self.req("POST", "/v2/texml_applications"),
        };
        let saved = answer(json_send(req, wanted), false);
        json_of(saved.map_err(|(e, _)| e)?)["data"]["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or(ProviderError::Temporary("unreadable"))
    }

    /// One page of the numbers Telnyx has blocked after a stop, since `since`.
    fn opt_outs(&self, since: i64, page: u32) -> Result<Page, ProviderError> {
        let from = jiff::Timestamp::from_millisecond(since)
            .map(|t| t.to_string())
            .unwrap_or_default();
        let q = format!(
            "/v2/messaging_optouts?created_at%5Bgte%5D={}&redaction_enabled=false&page%5Bnumber%5D={page}&page%5Bsize%5D=250",
            crate::web::url_encode(&from)
        );
        let v = json_of(answer(self.req("GET", &q).call(), false).map_err(|(e, _)| e)?);
        // A page it cannot read is an error, never the end of the list.
        let unreadable = ProviderError::Temporary("unreadable");
        let (Some(list), Some(pages)) = (v["data"].as_array(), v["meta"]["total_pages"].as_u64())
        else {
            return Err(unreadable);
        };
        let now = crate::now_ms();
        let items = list
            .iter()
            .map(|x| {
                Some(Incoming::OptOut {
                    address: x["to"].as_str()?.to_owned(),
                    // Never in the future, where it would outrank a later start.
                    at: x["created_at"]
                        .as_str()
                        .and_then(crate::email::rfc3339_ms)
                        .unwrap_or(now)
                        .min(now),
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(unreadable)?;
        // shortcut: pages are by position, so a block lifted while a list of more than 250 is
        // being read can shift one past; Telnyx offers no cursor to page by.
        Ok((
            items,
            (u64::from(page) < pages).then(|| (page + 1).to_string()),
        ))
    }

    /// Ed25519 over `timestamp|body` with Telnyx's public key, within the window of our
    /// receipt time.
    fn signed(&self, held: &HeldRequest) -> bool {
        use ed25519_dalek::{Signature, VerifyingKey};
        let ts = header(held, "telnyx-timestamp");
        let fresh = ts.parse::<i64>().is_ok_and(|t| {
            t.checked_mul(1000)
                .and_then(|ms| held.received_at.checked_sub(ms))
                .is_some_and(|age| age.unsigned_abs() <= TELNYX_WINDOW_MS as u64)
        });
        let key = STANDARD
            .decode(self.public_key.trim())
            .ok()
            .and_then(|k| <[u8; 32]>::try_from(k).ok())
            .and_then(|k| VerifyingKey::from_bytes(&k).ok())
            .filter(|k| !k.is_weak());
        let sig = STANDARD
            .decode(header(held, "telnyx-signature-ed25519"))
            .ok()
            .and_then(|s| <[u8; 64]>::try_from(s).ok())
            .map(|s| Signature::from_bytes(&s));
        let (Some(key), Some(sig)) = (key, sig) else {
            return false;
        };
        let message = [ts.as_bytes(), b"|", held.body].concat();
        // Strict: a small-order key or R would let a made-up signature pass plain `verify`.
        fresh && key.verify_strict(&message, &sig).is_ok()
    }
}

/// Telnyx's error codes, as HighWest's own.
fn telnyx_code(code: &str) -> &'static str {
    match code {
        "40300" => "opted_out_at_provider",
        "40001" | "40012" | "40310" => "bad_number",
        "40010" | "40013" | "40100" | "40305" | "40320" => "sender_not_ready",
        "40302" => "too_long",
        "40316" | "40317" => "bad_photo",
        _ => "refused",
    }
}

impl TextProvider for Telnyx {
    fn check(&self) -> Result<(), ProviderError> {
        self.number_row().map(|_| ())
    }

    fn registration(&self) -> Option<Result<String, ProviderError>> {
        let path = format!(
            "/v2/10dlc/phone_number_campaigns/{}",
            crate::web::url_encode(&self.number)
        );
        Some(match self.req("GET", &path).call() {
            Err(ureq::Error::Status(404, _)) => Ok(String::new()),
            r => answer(r, false).map_err(|(e, _)| e).and_then(|res| {
                let v = json_of(res);
                // Telnyx's reference shows the bare record; its guides show it under `data`.
                v["assignmentStatus"]
                    .as_str()
                    .or(v["data"]["assignmentStatus"].as_str())
                    .map(str::to_owned)
                    .ok_or(ProviderError::Temporary("unreadable"))
            }),
        })
    }

    fn numbers(&self) -> Result<Vec<String>, ProviderError> {
        let mut out = Vec::new();
        for page in 1u32..=10 {
            let q = format!("/v2/phone_numbers?page%5Bsize%5D=250&page%5Bnumber%5D={page}");
            let v = json_of(answer(self.req("GET", &q).call(), false).map_err(|(e, _)| e)?);
            // A page it cannot read is an error, never the end of the list.
            let unreadable = ProviderError::Temporary("unreadable");
            let (Some(list), Some(pages)) =
                (v["data"].as_array(), v["meta"]["total_pages"].as_u64())
            else {
                return Err(unreadable);
            };
            out.extend(
                list.iter()
                    .filter(|n| {
                        n["status"].as_str().is_none_or(|s| s == "active")
                            && n["messaging_profile_id"]
                                .as_str()
                                .is_some_and(|p| !p.is_empty())
                    })
                    .filter_map(|n| n["phone_number"].as_str())
                    .filter(|n| textable(n))
                    .map(str::to_owned),
            );
            if u64::from(page) >= pages {
                out.sort();
                out.dedup();
                return Ok(out);
            }
        }
        // A list cut short is not a complete one.
        Err(ProviderError::Temporary("too_many"))
    }

    fn set_up(&self, hook_url: &str, _call_url: &str) -> Result<TextSetUp, ProviderError> {
        let row = self.number_row().ok();
        let profile = row
            .as_ref()
            .and_then(|n| n["messaging_profile_id"].as_str().map(str::to_owned));
        let texts_automatic = profile.is_some_and(|profile| {
            answer(
                json_send(
                    self.req(
                        "PATCH",
                        &format!(
                            "/v2/messaging_profiles/{}",
                            crate::web::url_encode(&profile)
                        ),
                    ),
                    json!({ "webhook_url": hook_url, "webhook_api_version": "2" }),
                ),
                false,
            )
            .is_ok()
        });
        // Telnyx documents no write that only reports a call here: repointing a Call Control
        // application takes over the call, a SIP connection webhook makes the call programmable
        // rather than ordinary trunking, and its TeXML update API requires the voice address.
        // HighWest writes none of them; the manual addresses below are for an admin to choose.
        Ok(TextSetUp {
            texts_automatic,
            calls_automatic: false,
            call_status_elsewhere: false,
        })
    }

    fn send(&self, m: &OutText) -> Result<String, ProviderError> {
        let res = answer(
            json_send(self.req("POST", "/v2/messages"), {
                let mut text = json!({
                    "from": m.from,
                    "to": m.to,
                    "text": m.words(),
                    "webhook_url": m.status_url,
                    "use_profile_webhooks": false,
                });
                if let Some(url) = m.media_url {
                    text["media_urls"] = json!([url]);
                }
                text
            }),
            true,
        );
        match res {
            Ok(res) => match json_of(res)["data"]["id"].as_str() {
                Some(id) if !id.is_empty() => Ok(id.to_owned()),
                _ => Err(ProviderError::Unknown("no_id")),
            },
            Err((ProviderError::Permanent(_), body)) => Err(ProviderError::Permanent(telnyx_code(
                body["errors"][0]["code"].as_str().unwrap_or(""),
            ))),
            Err((e, _)) => Err(e),
        }
    }

    /// Telnyx has no search HighWest can match a send by: an unknown outcome always waits for a
    /// person.
    fn find(&self, _m: &OutText, _sent_at: i64) -> Found {
        Found::CannotTell
    }

    /// Telnyx's file links need no key, so none is sent.
    fn photo(&self, net: &Net, url: &str) -> Result<Vec<u8>, ProviderError> {
        photos::get_public(net, url, |host, _| {
            host.ends_with(".telnyx.com") || host.ends_with(".telnyxcloudstorage.com")
        })
    }

    fn read_hook(&self, held: &HeldRequest) -> Result<Hook, ProviderError> {
        if held.method != "POST" || !self.signed(held) {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let v: Value = serde_json::from_slice(held.body)
            .map_err(|_| ProviderError::Permanent("unreadable"))?;
        let d = &v["data"];
        let p = &d["payload"];
        // Never later than it arrived: a provider clock running ahead cannot make an
        // event outrank later real ones.
        let at = d["occurred_at"]
            .as_str()
            .and_then(crate::email::rfc3339_ms)
            .unwrap_or(held.received_at)
            .min(held.received_at);
        let once = d["id"].as_str().map(str::to_owned);
        let provider_id = p["id"].as_str().map(str::to_owned);
        let to = p["to"][0]["phone_number"].as_str().unwrap_or("").to_owned();
        let items = match d["event_type"].as_str().unwrap_or("") {
            "message.received" => {
                let from = p["from"]["phone_number"].as_str().unwrap_or("").to_owned();
                let mut items = vec![Incoming::Reply {
                    from: from.clone(),
                    name: String::new(),
                    to,
                    subject: String::new(),
                    body: words_of(
                        p["text"].as_str().unwrap_or(""),
                        p["media"]
                            .get(0)
                            .map(|m| m["content_type"].as_str().unwrap_or("")),
                    ),
                    in_reply_to: None,
                    mail_id: None,
                    mail_refs: None,
                    automated: false,
                    auto_reply: false,
                    no_auto: false,
                    provider_id,
                    at,
                    media: p["media"].as_array().map_or(Vec::new(), |all| {
                        let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
                        all.iter()
                            .map(|m| (text(&m["url"]), text(&m["content_type"])))
                            .collect()
                    }),
                    files: Vec::new(),
                    checked: true,
                }];
                // Telnyx has blocked this number, for words of its own or the account's that
                // HighWest's stop words do not cover: the record here says the same.
                if p["autoresponse_type"] == "STOP" {
                    items.push(Incoming::OptOut { address: from, at });
                }
                items
            }
            "message.finalized" => {
                let status = p["to"][0]["status"].as_str().unwrap_or("");
                let code = p["errors"][0]["code"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| p["errors"][0]["code"].as_i64().map(|c| c.to_string()))
                    .unwrap_or_default();
                // Anything else, "sent" and "delivery_unconfirmed" among them, is no outcome:
                // the text stays as it is.
                let delivered = matches!(status, "delivered" | "read");
                let failed = matches!(status, "sending_failed" | "delivery_failed" | "expired");
                let mut items = Vec::new();
                if delivered || failed {
                    items.push(Incoming::Status {
                        provider_id,
                        our_id: None,
                        delivered,
                        error_code: failed.then(|| telnyx_code(&code)),
                        at,
                    });
                }
                if failed && code == "40300" {
                    items.push(Incoming::OptOut { address: to, at });
                }
                items
            }
            _ => vec![],
        };
        Ok(Hook { once, items })
    }

    // shortcut: only the application the number is connected to is saved, so one connected
    // straight to a phone system comes back the same way; its other call settings are not touched.
    fn read_voice(&self) -> Result<VoiceRouting, ProviderError> {
        let row = self.number_row()?;
        Ok(VoiceRouting {
            voice_url: None,
            voice_method: None,
            voice_fallback_url: None,
            voice_fallback_method: None,
            voice_application_sid: VoiceRouting::text(&row, "connection_id")?
                .filter(|id| !id.is_empty()),
        })
    }

    fn point_voice(&self, voice_url: &str) -> Result<(), ProviderError> {
        let old = self.application(voice_url)?;
        let id = old.as_ref().and_then(|a| a["id"].as_str());
        let calls_out = old
            .as_ref()
            .and_then(|a| a["outbound"]["outbound_voice_profile_id"].as_str())
            .is_some_and(|profile| !profile.is_empty());
        let application = match id {
            Some(id) if calls_out => id.to_owned(),
            _ => self.save_application(voice_url, id, None)?,
        };
        self.connect_number(Some(&application))
    }

    fn voice_points_at(&self, voice_url: &str) -> Result<bool, ProviderError> {
        let now = self.read_voice()?.voice_application_sid;
        let ours = self.application(voice_url)?;
        Ok(now.is_some() && now.as_deref() == ours.as_ref().and_then(|a| a["id"].as_str()))
    }

    fn restore_voice(&self, saved: &VoiceRouting) -> Result<(), ProviderError> {
        self.connect_number(saved.voice_application_sid.as_deref())
    }

    fn read_call(&self, held: &HeldRequest) -> Result<CallHook, ProviderError> {
        if held.method != "POST" || !self.signed(held) {
            return Err(ProviderError::Permanent("bad_signature"));
        }
        let kind = header(held, "content-type");
        if kind.starts_with("application/x-www-form-urlencoded") {
            let mut f = crate::email::form_fields(kind, held.body);
            // Telnyx may give how ringing a person went as the call's own status.
            if held.url.ends_with("?dial=1")
                && !f.contains_key("DialCallStatus")
                && let Some(rang) = f.get("CallStatus").cloned()
            {
                f.insert("DialCallStatus".into(), rang);
            }
            // On the post after ringing a person the status is that ringing's, not the
            // caller's, who is still there when nobody picked up.
            if held.url.ends_with("?through=1") {
                let rang = f.get("DialCallStatus").or(f.get("CallStatus"));
                if !rang.is_some_and(|s| matches!(s.as_str(), "completed" | "answered")) {
                    f.remove("CallStatus");
                }
            }
            let get = |k: &str| f.get(k).map_or("", String::as_str);
            let over = matches!(
                get("CallStatus"),
                "completed" | "busy" | "no-answer" | "failed" | "canceled"
            );
            // Telnyx also reports a call ringing and being answered, which asks for nothing. It
            // names no direction, but a call in is one to this number. A post with a query is
            // the next step of a call, whatever it says it is.
            let news =
                get("CallbackSource") == "call-progress-events" && !over && !held.url.contains('?');
            let answers = Answers {
                forwarding: self.forwarding.as_ref(),
                receptionist: self.receptionist,
            };
            let inbound = !news && get("To") == self.number;
            let mut read = read_call_form(held, &f, inbound, &answers)?;
            if news {
                read.answer = CallAnswer::EmptyTwiml;
            }
            return Ok(read);
        }
        let v: Value = serde_json::from_slice(held.body)
            .map_err(|_| ProviderError::Permanent("unreadable"))?;
        let d = &v["data"];
        let p = &d["payload"];
        let incoming =
            d["event_type"] == "call.initiated" && p["direction"].as_str() == Some("incoming");
        let at = d["occurred_at"]
            .as_str()
            .and_then(crate::email::rfc3339_ms)
            .unwrap_or(held.received_at)
            .min(held.received_at);
        let once = d["id"].as_str().map(str::to_owned);
        let control = p["call_control_id"].as_str().unwrap_or("");
        let record = incoming && once.as_deref().is_some_and(|id| !id.is_empty());
        Ok(CallHook {
            once,
            items: if record {
                vec![Incoming::MissedCall {
                    from: p["from"].as_str().unwrap_or("").to_owned(),
                    to: p["to"].as_str().unwrap_or("").to_owned(),
                    provider_id: (!control.is_empty()).then(|| control.to_owned()),
                    at,
                }]
            } else {
                Vec::new()
            },
            answer: CallAnswer::Empty,
            voice: None,
            leg: None,
            reject: (incoming && !control.is_empty()).then(|| CallReject {
                call_control_id: control.to_owned(),
                command_id: control.to_owned(),
            }),
        })
    }

    fn reject_call(&self, reject: &CallReject) -> Result<(), ProviderError> {
        answer(
            json_send(
                self.req(
                    "POST",
                    &format!(
                        "/v2/calls/{}/actions/reject",
                        crate::web::url_encode(&reject.call_control_id)
                    ),
                ),
                json!({ "cause": "USER_BUSY", "command_id": reject.command_id.as_str() }),
            ),
            false,
        )
        .map(|_| ())
        .map_err(|(e, _)| e)
    }

    fn make_calls(&self, voice_url: &str, made: &mut Value) -> Result<(), ProviderError> {
        if !made["profile"].is_string() {
            made["profile"] = self.make(
                "/v2/outbound_voice_profiles",
                json!({
                    "name": "HighWest calls",
                    "whitelisted_destinations": ["US", "CA"],
                    "daily_spend_limit": DAY_DOLLARS,
                    "daily_spend_limit_enabled": true,
                }),
            )?["id"]
                .take();
        }
        if !made["connection"].is_string() {
            // Nobody signs in with these: each person's browser gets a login of its own.
            let word = || {
                let plain = |b: &u8| b.is_ascii_alphanumeric();
                let token = [crate::email::random_token(), crate::email::random_token()].concat();
                String::from_utf8(token.bytes().filter(plain).take(30).collect())
                    .unwrap_or_default()
            };
            made["connection"] = self.make(
                "/v2/credential_connections",
                // With no outbound voice profile, what signs in here can call no phone. Calls from
                // HighWest's application only get through to it with `unrestricted`; the page takes
                // no call but the one its person asked for.
                json!({
                    "connection_name": "HighWest calls",
                    "user_name": format!("hw{}", word()),
                    "password": word(),
                    "sip_uri_calling_preference": "unrestricted",
                }),
            )?["id"]
                .take();
        }
        if !made["app"].is_string() {
            let old = self.application(voice_url)?;
            made["profile_before"] = old.as_ref().map_or(Value::Null, |a| {
                a["outbound"]["outbound_voice_profile_id"].clone()
            });
            let id = old.as_ref().and_then(|a| a["id"].as_str());
            let app = self.save_application(voice_url, id, made["profile"].as_str())?;
            made["app_made"] = old.is_none().into();
            made["app"] = app.into();
        }
        if !made["account"].is_string() {
            // The account's own id, which starting a call needs, comes with a credential.
            let first = self.make_caller(made)?;
            let account = first["user_id"].clone();
            made["people"][""] = first;
            if !account.is_string() {
                return Err(ProviderError::Temporary("unreadable"));
            }
            made["account"] = account;
        }
        Ok(())
    }

    fn unmake_calls(&self, voice_url: &str, made: &mut Value) -> Result<(), ProviderError> {
        let path = |what: &str, id: &str| format!("/v2/{what}/{}", crate::web::url_encode(id));
        if let Some(app) = made["app"].as_str() {
            let app = path("texml_applications", app);
            let answers = self.voice_points_at(voice_url)?;
            gone(if made["app_made"] == true && !answers {
                self.req("DELETE", &app).call()
            } else {
                let before = match made["profile_before"].as_str() {
                    Some(id) if !id.is_empty() => Some(id.to_owned()),
                    _ => self.calls_out_by(made["profile"].as_str())?,
                };
                let back = json!({
                    "friendly_name": "HighWest",
                    "voice_url": voice_url,
                    "voice_method": "post",
                    "status_callback": voice_url,
                    "status_callback_method": "post",
                    "outbound": { "outbound_voice_profile_id": before },
                });
                json_send(self.req("PATCH", &app), back)
            })?;
            made["app"] = Value::Null;
        }
        let people = made["people"].as_object().cloned().unwrap_or_default();
        for (who, person) in people {
            let id = person["id"].as_str().unwrap_or("");
            gone(
                self.req("DELETE", &path("telephony_credentials", id))
                    .call(),
            )?;
            if let Some(left) = made["people"].as_object_mut() {
                left.remove(&who);
            }
        }
        for (name, what) in [
            ("connection", "credential_connections"),
            ("profile", "outbound_voice_profiles"),
        ] {
            if let Some(id) = made[name].as_str() {
                gone(self.req("DELETE", &path(what, id)).call())?;
            }
            made[name] = Value::Null;
        }
        *made = json!({});
        Ok(())
    }

    fn make_caller(&self, made: &Value) -> Result<Value, ProviderError> {
        let mut who = self.make(
            "/v2/telephony_credentials",
            json!({ "connection_id": made["connection"], "name": "HighWest", "tag": "HighWest" }),
        )?;
        let id = who["id"].as_str().unwrap_or("");
        let path = format!(
            "/v2/telephony_credentials/{}/token_material",
            crate::web::url_encode(id)
        );
        let material = answer(self.req("GET", &path).call(), false).map_err(|(e, _)| e)?;
        let keep = |v: &mut Value| v.take();
        Ok(json!({
            "id": keep(&mut who["id"]),
            "user_id": keep(&mut who["user_id"]),
            "sip_username": keep(&mut who["sip_username"]),
            "expires_at": keep(&mut who["expires_at"]),
            "material": json_of(material)["data"],
        }))
    }

    /// Telnyx's way 1: signed here with the credential's own material, for an hour.
    fn login(&self, _made: &Value, caller: &Value, now: i64) -> Option<String> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
        let (material, at) = (&caller["material"], now / 1000);
        let secret = material["signing_secret"].as_str()?;
        let key = B64.decode(secret.trim_end_matches('=')).ok()?;
        let head = json!({
            "alg": "HS256", "typ": "JWT", "cty": "telnyx-webrtc;v=1", "kid": material["kid"],
        });
        let claims = json!({
            "sub": caller["id"],
            "user_id": caller["user_id"],
            "identity": caller["sip_username"],
            "cred_exp": caller["expires_at"],
            "tel_token": material["tel_token"],
            "iat": at,
            "nbf": at,
            "exp": at + LOGIN_SECONDS,
            "jti": crate::email::random_token(),
        });
        hs256(&head, &claims, &key)
    }

    fn start_call(&self, made: &Value, call: &OutCall) -> Result<Option<String>, ProviderError> {
        let to = match call.to {
            Ring::Browser(who) => {
                format!(
                    "sip:{}@sip.telnyx.com",
                    who["sip_username"].as_str().unwrap_or("")
                )
            }
            Ring::Cell(phone) => phone.to_owned(),
        };
        let wanted = json!({
            "ApplicationSid": made["app"],
            "To": to,
            "From": self.number,
            "Url": call.url,
            "UrlMethod": "POST",
            "StatusCallback": call.status_url,
            "StatusCallbackMethod": "POST",
            // Its answer names no id for the call, so the first report has to come at once.
            "StatusCallbackEvent": "initiated ringing answered completed",
            "Timeout": call.ring_seconds,
            "TimeLimit": CALL_SECONDS,
        });
        let path = format!("{}/Calls", self.texml(made));
        let started = answer(json_send(self.req("POST", &path), wanted), true);
        let started = json_of(started.map_err(|(e, _)| e)?);
        Ok(started["call_sid"].as_str().map(str::to_owned))
    }

    fn change_call(&self, made: &Value, sid: &str, url: Option<&str>) -> Result<(), ProviderError> {
        let path = format!("{}/Calls/{}", self.texml(made), crate::web::url_encode(sid));
        let form = match url {
            Some(url) => vec![("Url", url), ("Method", "POST")],
            None => vec![("Status", "completed")],
        };
        answer(self.req("POST", &path).send_form(&form), false)
            .map(|_| ())
            .map_err(|(e, _)| e)
    }

    /// Telnyx lists no texts in with their words, only the numbers it has blocked after a stop:
    /// those are read before anything goes. A reply or start word the inbox lost is not found.
    fn since(&self, since: i64, page: Option<&str>) -> Option<Result<Page, ProviderError>> {
        let page = page.and_then(|p| p.parse().ok()).unwrap_or(1);
        Some(self.opt_outs(since, page))
    }
}

// ---- Connections ------------------------------------------------------------------------------

pub const PROVIDERS: [(&str, &str); 2] = [("twilio", "Twilio"), ("telnyx", "Telnyx")];

/// The provider for a text connection, from its non-secret settings and its unsealed secret.
/// Hosts are fixed: nothing in the settings can name another.
pub fn provider(
    kind: &str,
    settings: &Value,
    secret: &Value,
    endpoints: &crate::email::Endpoints,
) -> Option<Box<dyn TextProvider>> {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_owned();
    match kind {
        "twilio" => Some(Box::new(Twilio {
            base: endpoints.twilio.clone(),
            account: s(settings, "account"),
            token: Secret(s(secret, "authToken")),
            number: s(settings, "number"),
            forwarding: forwarding(settings),
            receptionist: receptionist(settings).is_some(),
        })),
        "telnyx" => Some(Box::new(Telnyx {
            base: endpoints.telnyx.clone(),
            api_key: Secret(s(secret, "apiKey")),
            public_key: s(settings, "publicKey"),
            number: s(settings, "number"),
            forwarding: forwarding(settings),
            receptionist: receptionist(settings).is_some(),
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_and_start_words_in_any_case_and_punctuation() {
        for stop in [
            "STOP",
            "stop",
            "Stop",
            "sToP",
            "  stop  ",
            "STOP.",
            "stop!!",
            "\"Stop\"",
            "\nUnsubscribe\n",
            "end",
            "Quit",
            "cancel",
            "revoke",
            "optout",
            "STOPALL",
            "¡stop!",
            "Opt out",
            "OPT-OUT.",
            "stop all",
            "ARRET",
            "Arrêt.",
            "arre\u{302}t",
        ] {
            assert_eq!(keyword(stop), Some(Keyword::Stop), "{stop:?}");
        }
        for start in ["START", "start", " Unstop ", "yes!", "Yes."] {
            assert_eq!(keyword(start), Some(Keyword::Start), "{start:?}");
        }
        for neither in [
            "stop texting me",
            "please stop",
            "s t o p",
            "stopp",
            "",
            "STOP ME",
            "opt out of what?",
            "Stop all that",
            "I'd like to opt out",
            "Don't stop, all good",
            "l'arrêt de bus",
            "arrête",
        ] {
            assert_eq!(keyword(neither), None, "{neither:?}");
        }
        assert!(asks_to_stop("Please stop texting me"));
        assert!(asks_to_stop("Arrêt svp"));
        assert!(asks_to_stop("don’t text this number"));
        assert!(asks_to_stop("Remove me from your list"));
        assert!(!asks_to_stop("See you tomorrow at 9"));
        assert!(!asks_to_stop("I'll stopover on Friday"));
    }

    #[test]
    fn twilio_codes_say_what_to_put_right() {
        for (code, said) in [
            (30034, "sender_not_ready"),
            (30032, "sender_not_ready"),
            (30006, "bad_number"),
            (30003, "refused"),
        ] {
            assert_eq!(twilio_code(code), said, "{code}");
        }
    }

    #[test]
    fn only_real_us_and_canadian_numbers_get_texts() {
        // US territories stay textable: Puerto Rico, the US Virgin Islands, the Northern
        // Mariana Islands, Guam, American Samoa.
        for ok in [
            "+14155550123",
            "+12125550199",
            "+16045550100",
            "+17875550100",
            "+19395550100",
            "+13405550100",
            "+16705550100",
            "+16715550100",
            "+16845550100",
        ] {
            assert!(textable(ok), "{ok}");
        }
        for bad in [
            "+911",
            "+1911",
            "+19005550123",
            "+19765550123",
            "+14159765555",
            "+18005550100",
            "+18885550100",
            "+18335550100",
            "+18225550100",
            "+18805550100",
            "+15005550100",
            "+15215550100",
            "+15335550100",
            "+15885550100",
            "+14565550100",
            "+16005550100",
            "+16225550100",
            "+17005550100",
            "+17105550100",
            "+12115550123",
            "+14159115555",
            "+10155550123",
            "+14150555012",
            "+141555501234",
            "+1415555012",
            "+447700900123",
            "+33612345678",
            "4155550123",
            "+1415555012a",
            "+12345",
            "",
        ] {
            assert!(!textable(bad), "{bad}");
        }
    }

    #[test]
    fn forwarding_is_off_without_a_complete_saved_voice_setup() {
        let voice = json!({
            "voiceUrl": null,
            "voiceMethod": null,
            "voiceFallbackUrl": null,
            "voiceFallbackMethod": null,
            "voiceApplicationSid": null,
        });
        let mut calls = json!({
            "mode": "forward",
            "forwardTo": "+14155550123",
            "ringSeconds": 20,
            "savedVoice": voice,
        });
        assert!(forwarding(&json!({ "calls": calls.clone() })).is_some());
        calls["savedVoice"] = Value::Null;
        assert_eq!(forwarding(&json!({ "calls": calls.clone() })), None);
        calls["savedVoice"] = json!({ "voiceUrl": null });
        assert_eq!(forwarding(&json!({ "calls": calls.clone() })), None);
    }

    #[test]
    fn telnyx_error_codes_mean_what_its_error_reference_says() {
        for (codes, ours) in [
            (&["40300"][..], "opted_out_at_provider"),
            (&["40001", "40012", "40310"][..], "bad_number"),
            (
                &["40010", "40013", "40100", "40305", "40320"][..],
                "sender_not_ready",
            ),
            (&["40302"][..], "too_long"),
            // 40311 is a wrong profile secret, nothing to do with the number.
            (&["40311", "40008", ""][..], "refused"),
        ] {
            for code in codes {
                assert_eq!(telnyx_code(code), ours, "{code}");
            }
        }
    }

    #[test]
    fn length_counts_plain_and_other_characters() {
        assert_eq!(segments(""), (0, 0));
        assert_eq!(segments(&"a".repeat(160)), (160, 1));
        assert_eq!(segments(&"a".repeat(161)), (161, 2));
        assert_eq!(segments(&"a".repeat(306)), (306, 2));
        assert_eq!(segments(&"a".repeat(307)), (307, 3));
        // Each of these takes two places in a plain text.
        assert_eq!(segments(&"€".repeat(80)), (80, 1));
        assert_eq!(segments(&"€".repeat(81)), (81, 2));
        assert_eq!(segments(&"é".repeat(160)), (160, 1));
        // Outside the plain set: 70 a text, then 67.
        assert_eq!(segments(&"ç".repeat(70)), (70, 1));
        assert_eq!(segments(&"ç".repeat(71)), (71, 2));
        assert_eq!(segments("Hi 👋"), (4, 1));
        // 134 UTF-16 units can still take three texts when a surrogate pair may not be split:
        // the first text closes one unit early, and the last unit moves to a third.
        let boundary = format!("{}👋{}", "a".repeat(66), "b".repeat(66));
        assert_eq!(segments(&boundary), (133, 3));
        // The same is true of an escaped character in the plain set.
        let boundary = format!("{}€{}", "a".repeat(152), "b".repeat(152));
        assert_eq!(segments(&boundary), (305, 3));
        assert_eq!(length_words("Hi"), "2 characters, 1 text");
        assert_eq!(length_words(""), "");
    }
}
