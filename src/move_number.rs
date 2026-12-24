//! Settings, Texts, then Move a number: how a business brings the number it already uses into
//! its own Twilio or Telnyx account without losing a message. The old system is named here, as
//! its support team does the move. Nothing typed here is kept, and nothing is sent anywhere.

use crate::AppState;
use crate::auth::{Person, Role};
use crate::email::Conn;
use crate::email_ui::{Typed, admin_only, problem_notice, steps};
use crate::texts;
use crate::texts_ui::{account_ok, load_with_secret};
use crate::web::{clean, oops, shell, shown_phone, theme_of, typed_phone};
use axum::extract::{Extension, Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const TWILIO_REGISTER: &str =
    "https://www.twilio.com/docs/messaging/compliance/a2p-10dlc/quickstart";
const TELNYX_REGISTER: &str = "https://developers.telnyx.com/docs/messaging/10dlc/quickstart";

fn out(href: &str, label: &str) -> Markup {
    html! { a href=(href) target="_blank" rel="noopener noreferrer" { (label) } }
}

/// The message for the old system's support team.
struct Move {
    account: String,
    location: String,
    numbers: Vec<String>,
    when: String,
}

impl Move {
    fn message(&self) -> String {
        format!(
            "Hello,\n\nPlease move the phone numbers below from LC Phone to our own Twilio account.\n\n\
             Direction: LC Phone to Twilio\n\
             Gaining Twilio Account SID: {}\n\
             Location ID of the sub-account: {}\n\
             Numbers:\n{}\n\
             Preferred time: {}\n\n\
             Please keep the numbers working until the move. Tell us the date and time before it starts, and again when it is finished.\n\nThank you",
            self.account,
            self.location,
            self.numbers.join("\n"),
            self.when
        )
    }
}

/// Twilio's Auth Token is 32 hex characters; it must never end up in a message to anyone.
fn holds_token(v: &str) -> bool {
    v.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w.len() == 32 && w.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn read(f: &HashMap<String, String>) -> Result<Move, (&'static str, &'static str)> {
    let get = |k: &str| f.get(k).map_or(String::new(), |v| clean(v));
    for name in ["account", "location", "numbers", "when"] {
        if holds_token(&get(name)) {
            return Err((
                name,
                "That looks like a Twilio Auth Token. Never send it to anyone; the move doesn't need it.",
            ));
        }
    }
    let account = get("account");
    if !account_ok(&account) {
        return Err((
            "account",
            "Check the Account SID. It starts with AC and has 34 characters.",
        ));
    }
    let location = get("location");
    if !(1..=64).contains(&location.len())
        || !location
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err((
            "location",
            "Check the Location ID. It is letters and digits only.",
        ));
    }
    let mut numbers = Vec::new();
    for raw in f
        .get("numbers")
        .map_or("", String::as_str)
        .split(['\n', ',', ';'])
    {
        match typed_phone(&clean(raw)) {
            Ok(None) => {}
            Ok(Some(n)) if texts::textable(&n) => {
                if !numbers.contains(&n) {
                    numbers.push(n);
                }
            }
            _ => {
                return Err((
                    "numbers",
                    "Check the numbers, one on each line. HighWest texts from ordinary US and Canadian numbers, not toll-free ones.",
                ));
            }
        }
    }
    if numbers.is_empty() {
        return Err(("numbers", "Type the number to move."));
    }
    let when = get("when");
    if when.is_empty() || when.chars().count() > 200 {
        return Err((
            "when",
            "Say when the move suits you, in under 200 characters.",
        ));
    }
    Ok(Move {
        account,
        location,
        numbers,
        when,
    })
}

/// Telnyx's word for the number's place on a campaign, as a sentence. Being on a campaign is all
/// it says: carriers can still hold texts back, so none of these promise that texting works.
fn registration_words(number: &str, status: &str) -> String {
    let number = shown_phone(number);
    match status {
        "" => format!(
            "Telnyx doesn't have {number} on a texting campaign. Register there, then add the number to the campaign."
        ),
        "ASSIGNED" => format!(
            "Telnyx says {number} is on a texting campaign. A test text shows whether carriers let it through."
        ),
        "PENDING_ASSIGNMENT" => {
            format!("Telnyx is still adding {number} to a texting campaign. Check again later.")
        }
        "FAILED_ASSIGNMENT" => format!(
            "Telnyx couldn't add {number} to a texting campaign. Open the campaign in Telnyx to see why."
        ),
        _ => format!(
            "Telnyx is taking {number} off its texting campaign, or tried to. Open the campaign in Telnyx."
        ),
    }
}

fn registration_card(conn: Option<&Conn>, asked: Option<&str>) -> Markup {
    html! {
        section.card.section id="registration" {
            div.section-head { h2.t-section { "First: register for US texting" } }
            p { "US carriers block or filter texts from a business that isn't registered (they call it A2P 10DLC). Registration does not come along with a number, even if your old system had it. Register your business and what you text about in your own Twilio or Telnyx account. Reviews can take days or weeks, so start this before you ask for the move." }
            p { "Twilio wants at least one Twilio number on the campaign. If yours hasn't arrived, a new low-cost one will do; add yours to the same Messaging Service when it comes." }
            div { (out(TWILIO_REGISTER, "Register in Twilio")) " · " (out(TELNYX_REGISTER, "Register in Telnyx")) }
            @match conn {
                Some(conn) if conn.provider == "telnyx" => {
                    @if let Some(said) = asked { p role="status" { strong { (said) } } }
                    form method="post" action="/settings/texts/registration#registration" {
                        button.btn type="submit" { "Ask Telnyx about " (shown_phone(conn.settings["number"].as_str().unwrap_or(""))) }
                    }
                }
                Some(conn) => p { "HighWest can't see whether " (shown_phone(conn.settings["number"].as_str().unwrap_or(""))) " is registered. Check it in the Twilio Console, under A2P Messaging." },
                None => p { "HighWest can't see whether you are registered. Check it in your Twilio or Telnyx account." },
            }
        }
    }
}

fn move_form(conn: Option<&Conn>, typed: &Typed) -> Markup {
    let account = match typed.fields {
        Some(_) => typed.get("account"),
        None => conn
            .filter(|c| c.provider == "twilio")
            .and_then(|c| c.settings["account"].as_str())
            .unwrap_or(""),
    };
    html! {
        form.stack-sm method="post" action="/settings/texts/move#message" {
            div.field {
                label for="account" { "Your Twilio Account SID" }
                input.input.mono id="account" name="account" type="text" required autocomplete="off" spellcheck="false" maxlength="64" value=(account) aria-invalid=[typed.bad("account")] aria-describedby="account_help";
                div.t-meta id="account_help" { "On the front page of the " (out("https://console.twilio.com/", "Twilio Console")) ". It starts with AC. Not the Auth Token: never send that to anyone." }
            }
            div.field {
                label for="location" { "Location ID" }
                input.input.mono id="location" name="location" type="text" required autocomplete="off" spellcheck="false" maxlength="64" value=(typed.get("location")) aria-invalid=[typed.bad("location")] aria-describedby="location_help";
                div.t-meta id="location_help" { "In GoHighLevel, open the sub-account, then Settings, then Business Profile." }
            }
            div.field {
                label for="numbers" { "Numbers to move" }
                textarea.textarea.mono id="numbers" name="numbers" required maxlength="2000" aria-invalid=[typed.bad("numbers")] aria-describedby="numbers_help" { "\n" (typed.get("numbers")) }
                div.t-meta id="numbers_help" { "One on each line, like +1 415 555 0123." }
            }
            div.field {
                label for="when" { "Preferred time" }
                input.input id="when" name="when" type="text" required autocomplete="off" maxlength="200" value=(typed.get("when")) aria-invalid=[typed.bad("when")] aria-describedby="when_help";
                div.t-meta id="when_help" { "A quiet time for you, with your time zone, like Tuesday or Wednesday after 7 pm Eastern." }
            }
            div.form-actions { button.btn.btn-primary type="submit" { "Write the message" } }
        }
    }
}

fn view(conn: Option<&Conn>, typed: &Typed, message: Option<&str>, asked: Option<&str>) -> Markup {
    let now_on = conn.and_then(|c| c.settings["number"].as_str());
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Move a number" } }
            p { "Texts and calls stay with the old service until the number moves, so nothing is lost if you keep it running. If the number is already in your own Twilio or Telnyx account, no move is needed: " a href="/settings/texts" { "connect it" } "." }
            (problem_notice(typed))
            // First on the page: the script shows an answer from its top.
            @if let Some(message) = message {
                section.card.section id="message" {
                    div.section-head {
                        h2.t-section { "Message for GoHighLevel support" }
                        button.btn.btn-sm type="button" data-copy="message-text" hidden { "Copy" }
                    }
                    textarea.textarea id="message-text" aria-label="Message for GoHighLevel support" readonly rows="22" { "\n" (message) }
                    p { "Copy it and send it to them. HighWest doesn't keep it." }
                }
            }
            (registration_card(conn, asked))
            section.card.section id="lc-phone" {
                div.section-head { h2.t-section { "From GoHighLevel (LeadConnector Phone) to Twilio" } }
                p { "GoHighLevel's support team does this move from start to finish. You need no separate request at Twilio. Fill this in to get the message to send them. HighWest doesn't keep it or send it." }
                (move_form(conn, typed))
                (steps(&[
                    html! { "Send the message to GoHighLevel support, and agree a time." },
                    html! { "Until they say it is finished, don't delete, release or disconnect the number, and don't close the old account." },
                    html! { "When they say so, look for the number in the Twilio Console under your phone numbers, and add it to the Messaging Service your campaign uses." },
                    html! { "Go on with When the number has moved, below." },
                ]))
            }
            section.card.section id="carrier" {
                div.section-head { h2.t-section { "From a phone company, or to Telnyx" } }
                (steps(&[
                    html! { "Ask the current provider for the account number and any port-out PIN, the exact account name and service address, a recent bill or Customer Service Record, and its port-out instructions." },
                    html! { "Open a port request in your own Twilio or Telnyx account and sign its Letter of Authorization. The name and address must match the current provider's records exactly." },
                    html! { "In Telnyx, also turn on messaging for the request and choose a messaging profile. Texts can move a few days after calls." },
                    html! { "Don't cancel the old service: that can lose the number. Keep it until the new provider says the move is done." },
                ]))
                p { "Twilio says a move takes 5 to 15 days, and up to 4 weeks if the current provider turns the request down. Telnyx estimates 7 business days for a simple US number, and 15 or more for others." }
                div {
                    (out("https://www.twilio.com/docs/numbers-and-senders/port-host", "Twilio porting guide"))
                    " · "
                    (out("https://support.telnyx.com/en/articles/1130630-porting-policy-procedure", "Telnyx porting guide"))
                }
            }
            section.card.section id="moved" {
                div.section-head { h2.t-section { "When the number has moved" } }
                (steps(&[
                    html! {
                        @if let Some(n) = now_on {
                            "Texts here use " (shown_phone(n)) " now. If that isn't the number you moved, " a href="/settings/texts/remove" { "remove texts" } " and connect again with the moved number. Do it at a quiet time: workflow texts that come due in between are skipped. Texts already sent and opt-outs are kept."
                        } @else {
                            a href="/settings/texts" { "Connect the account" } ", press Find numbers and pick the number."
                        }
                    },
                    html! { "On " a href="/setup" { "Setup check" } ", send a test text to your own phone." },
                    html! { "Reply from that phone, and look for the reply in " a href="/conversations" { "Conversations" } "." },
                    html! { "Call the number and check that it rings where you want." },
                    html! { "Look in the old system for anything that arrived during the move. Only then close it." },
                ]))
            }
        }
    }
}

async fn show(
    s: &Arc<AppState>,
    me: &Person,
    h: &HeaderMap,
    status: StatusCode,
    typed: Typed<'_>,
    message: Option<&str>,
    asked: Option<&str>,
) -> Response {
    let conn = match load_with_secret(s).await {
        Ok(found) => found.map(|(conn, _)| conn),
        Err(_) => return oops(),
    };
    (
        status,
        shell(
            me,
            theme_of(h),
            "/settings/texts",
            "Move a number",
            &[
                ("Settings", "/settings"),
                ("Texts", "/settings/texts"),
                ("Move a number", ""),
            ],
            view(conn.as_ref(), &typed, message, asked),
        ),
    )
        .into_response()
}

pub async fn page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    show(&s, &me, &h, StatusCode::OK, Typed::default(), None, None).await
}

pub async fn write_message(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(mut f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let read = read(&f);
    // A token pasted by mistake is not shown again.
    f.retain(|_, v| !holds_token(v));
    let (status, problem, message) = match &read {
        Ok(m) => (StatusCode::OK, None, Some(m.message())),
        Err(p) => (StatusCode::UNPROCESSABLE_ENTITY, Some(*p), None),
    };
    let typed = Typed {
        problem,
        fields: Some(&f),
    };
    show(&s, &me, &h, status, typed, message.as_deref(), None).await
}

/// Asks the provider where the connected number stands. The answer is shown once and not kept:
/// it would be out of date.
pub async fn check_registration(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let (conn, secret) = match load_with_secret(&s).await {
        Ok(Some((conn, Some(secret)))) => (conn, secret),
        Ok(_) => return Redirect::to("/settings/texts").into_response(),
        Err(_) => return oops(),
    };
    let Some(p) = texts::provider(&conn.provider, &conn.settings, &secret, &s.endpoints) else {
        return Redirect::to("/settings/texts/move").into_response();
    };
    let (status, said) = match tokio::task::spawn_blocking(move || p.registration()).await {
        Ok(None) => return Redirect::to("/settings/texts/move").into_response(),
        Ok(Some(Ok(word))) => (
            StatusCode::OK,
            registration_words(conn.settings["number"].as_str().unwrap_or(""), &word),
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "HighWest couldn't ask Telnyx. Try again in a minute, or check the number there."
                .to_owned(),
        ),
    };
    show(&s, &me, &h, status, Typed::default(), None, Some(&said)).await
}
