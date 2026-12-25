//! Settings, then Email: connect a provider, replace its key, remove
//! it. Admins only. The key is pasted and sealed; no page ever shows it again.

use crate::auth::{Person, Role};
use crate::email::{self, Conn, PROVIDERS, SealKey};
use crate::setup::{Asked, Mark, Row, TESTS_AN_HOUR, ask_records, not_sent, queue_test};
use crate::web::{ago, bare, clean, icon, oops, shell, theme_of, valid_email};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<AppState>>;

pub(crate) const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";

/// Why a connection can't be made: the server was started without `HW_SECRET`. Only an admin
/// is told about the setting.
pub(crate) fn needs_secret(what: &str, admin: bool) -> Markup {
    html! {
        div.state {
            h2.t-section { (what) }
            @if admin { p.t-meta { (NEEDS_SECRET) } }
        }
    }
}

pub(crate) const NEEDS_SECRET: &str = "HighWest needs the HW_SECRET setting to keep keys safe, and this server was started without it. Whoever runs HighWest sets it, then restarts it.";

pub(crate) fn admin_only() -> Response {
    bare(StatusCode::FORBIDDEN, "Only an admin can open Settings.")
}

fn provider_name(kind: &str) -> &'static str {
    PROVIDERS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("Email", |(_, n)| n)
}

/// The secret fields each provider takes, with their labels.
fn key_fields(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "mailgun" => &[("api_key", "API key"), ("signing_key", "Signing key")],
        _ => &[("server_token", "Server key")],
    }
}

pub(crate) fn hook_url(origin: &str, key: &str) -> String {
    format!("{origin}/h/{key}")
}

/// A value to copy somewhere else, with its button (shown once the script is there).
pub(crate) fn copied(id: &str, label: &str, value: &str) -> Markup {
    html! {
        div.field {
            div.section-head {
                label for=(id) { (label) }
                button.btn.btn-sm type="button" data-copy=(id) hidden { "Copy" }
            }
            input.input.mono id=(id) type="text" readonly value=(value);
        }
    }
}

/// A numbered list of things to do, in order.
pub(crate) fn steps(all: &[Markup]) -> Markup {
    html! {
        ol.stack-sm {
            @for (n, step) in all.iter().enumerate() { li { strong { (n + 1) ". " } (step) } }
        }
    }
}

/// How to bring a sending address over with nothing lost. Open until a test email has gone.
fn moving_card(kind: &str, open: bool) -> Markup {
    let name = provider_name(kind);
    let records = if kind == "postmark" {
        html! { "In Postmark, open Sender Signatures, then DNS Settings for the domain. Add what it lists where you manage the domain's DNS." }
    } else {
        html! { "Under DNS records on this page, get the records and add each one where you manage the domain's DNS." }
    };
    html! {
        details.card.note-box id="moving" open[open] {
            summary { "Moving your sending address here" }
            p { "Your old system keeps sending and receiving until you switch it off yourself. Do these in order." }
            (steps(&[
                html! { "In your own " (name) " account, add the sending domain your old system uses. If " (name) " won't take it because another account holds it, add a new one such as mg.yourbusiness.com." },
                html! { "Connect that account on this page. Keep the same From address, so customers see no change." },
                records,
                html! { "Leave your old system's records where they are. Never remove the MX records of your ordinary mailbox: they bring in your email." },
                html! { "Choose where replies go: into Conversations, or to a mailbox you give as the Reply-to address. Replies on this page says what is in place. If your old system takes replies on the same domain, its MX records and new ones can't both stay: change them when you switch, not before." },
                html! { "Send a test email from this page, and reply to it." },
                html! { "Switch: stop sending from the old system, then turn on your workflows here. A new setup has no history with Gmail and the others, so start small, with people who heard from you lately, and send a little more each day. Postmark says it usually takes 3 to 6 weeks to reach full volume: "
                    a href="https://postmarkapp.com/guides/how-to-warm-up-a-domain" target="_blank" rel="noopener noreferrer" { "warm-up guide" } "." },
                html! { "Keep looking in the old system for late replies to emails it sent. Remove its records only when they have stopped." },
            ]))
        }
    }
}

/// The records the provider asks for, each with whether it sees it. Only Mailgun's key can say.
fn records_card(conn: &Conn) -> Markup {
    let s = &conn.settings;
    let checked = s["sendCheckedAt"].as_i64();
    let records = s["sendRecords"].as_array().filter(|_| checked.is_some());
    html! {
        section.card.section id="records" {
            div.section-head {
                h2.t-section { "DNS records" }
                @if let (Some(at), Some(_)) = (checked, records) { span.t-meta { "Checked " (ago(now_ms(), at)) } }
            }
            @if conn.provider != "mailgun" {
                p { "HighWest's Postmark key can't read DNS records, so check them in Postmark: open Sender Signatures, then DNS Settings for the domain. DKIM and Return-Path should both say Verified. If one doesn't, add the record shown there where you manage the domain's DNS." }
                p { "Add them next to the records you have. Don't remove your old system's records yet, and never the MX records of your ordinary mailbox." }
                div { a href="https://postmarkapp.com/support/article/1046-how-do-i-verify-a-domain" target="_blank" rel="noopener noreferrer" { "Postmark's guide" } }
            } @else {
                @match records {
                    None => p { "Mailgun lists the records this domain needs. Get them here, then add them where you manage the domain's DNS." },
                    Some(all) if all.is_empty() => p { "Mailgun listed no records for this domain. Look at the domain in Mailgun." },
                    Some(all) => {
                        p { "Add these next to the records you have. Don't remove your old system's records yet, and never the MX records of your ordinary mailbox. If your DNS page adds the domain to names by itself, leave it off the name." }
                        @for (n, r) in all.iter().enumerate() {
                            @let get = |k: &str| r[k].as_str().unwrap_or("");
                            @let spf = get("value").to_ascii_lowercase().starts_with("v=spf1");
                            @let dkim = get("name").contains("_domainkey");
                            @let tracking = get("type") == "CNAME" && !dkim;
                            div.section-head {
                                h3.t-section { @if spf { "SPF" } @else if dkim { "DKIM" } @else if tracking { "Tracking" } @else { "Record" } }
                                @if r["seen"] == true { span.state-chip.state-running { "Seen" } } @else { span.state-chip { "Not seen yet" } }
                            }
                            @if tracking { p.t-meta { "Only for tracking opens and clicks, which HighWest doesn't do. You can skip it." } }
                            p.t-meta { "Type " (get("type")) }
                            (copied(&format!("rec{n}-name"), "Name", get("name")))
                            (copied(&format!("rec{n}-value"), "Value", get("value")))
                            @if spf { p.t-meta { "Only one SPF record may stand on a name; a second one breaks both. If this name already has a TXT record that starts v=spf1, don't add this one: put its include: part into the one you have, before the ending." } }
                        }
                        p.t-meta { "New records can take a day or two to be seen. One more, DMARC, is on " a href="/setup" { "Setup check" } "." }
                    }
                }
                @if conn.state == "connected" {
                    form method="post" action="/settings/email/records" data-land="#records" {
                        button.btn type="submit" { @if records.is_some() { "Check the records again" } @else { "Get the records" } }
                    }
                }
            }
        }
    }
}

/// One test email, what became of it, and whether its reply came back.
fn test_card(conn: &Conn, test: &Row, typed: &Typed) -> Markup {
    let s = &conn.settings;
    let own = s["replyTo"].as_str().filter(|r| !r.is_empty());
    let here = if conn.provider == "mailgun" {
        own.is_none() && email::replies_ready(s)
    } else {
        own.is_some_and(|r| email::domain_of(r) == "inbound.postmarkapp.com")
            && s["hookManual"] != true
    };
    html! {
        section.card.section id="test" {
            (crate::setup::item("Test email", test, true))
            @if here {
                p { "Reply to it from that inbox. The reply should arrive in Conversations." }
            } @else {
                p { "Reply to it from that inbox. The reply goes to " span.mono { (own.or(s["fromAddress"].as_str()).unwrap_or("")) } ", so look for it there." }
            }
            @if conn.state == "connected" {
                form.stack-sm method="post" action="/settings/email/test" data-land="#test" {
                    div.field {
                        label for="to" { "Send it to this address" }
                        input.input.mono id="to" name="to" type="email" autocomplete="email" required maxlength="254" value=(typed.get("to")) aria-invalid=[typed.bad("to")] aria-describedby="to_help";
                        div.t-meta id="to_help" { "Your own address, at another email service if you have one. If it isn't in Contacts, it is added there as Setup test. Up to " (TESTS_AN_HOUR) " an hour." }
                    }
                    div.form-actions { button.btn type="submit" { "Send test email" } }
                }
            }
        }
    }
}

/// Where a customer's reply goes, and what is left to do before it arrives in Conversations.
fn replies_card(conn: &Conn, origin: &str, checked: bool) -> Markup {
    let s = &conn.settings;
    let text = |k: &str| s[k].as_str().unwrap_or("");
    let (own, from, domain) = (text("replyTo"), text("fromAddress"), text("domain"));
    let mailgun = conn.provider == "mailgun";
    // Postmark's own inbound address, filled in when no reply-to was given.
    let theirs = !mailgun && email::domain_of(own) == "inbound.postmarkapp.com";
    let ours = email::mailgun_reply_address(s).filter(|_| mailgun);
    let elsewhere = html! {
        @if own.is_empty() {
            div { "Replies go to " span.mono { (from) } ", not to Conversations." }
        } @else {
            div { "Replies go to " span.mono { (own) } ", the reply-to address you gave." }
            div.t-meta { "To have them arrive in Conversations, remove email and connect it again with Reply-to address left empty." }
        }
    };
    // What the providers' own guides say of a post the host refuses, and where they show it.
    let too_large = html! {
        div.t-meta {
            "An email with more than about 7 MB of files may be turned away before it gets here. It then doesn't show in Conversations. "
            @if mailgun {
                "Mailgun keeps trying for 8 hours. To look for it, open Logs in Mailgun."
            } @else {
                "Postmark keeps trying for about 10 hours, then marks it Inbound Error. To see it, open your server's inbound stream in Postmark, then Activity."
            }
        }
    };
    html! {
        section.card.section id="replies" {
            div.section-head { h2.t-section { "Replies" } }
            @if let Some(address) = &ours {
                @if email::replies_ready(s) {
                    div { "Replies to " span.mono { (address) } " arrive in Conversations." }
                    (too_large)
                } @else {
                    div.notice.notice-danger role="status" {
                        (icon(ALERT))
                        div.notice-body { span.notice-title { "Replies don't arrive in Conversations yet." } }
                    }
                    @if own.is_empty() {
                        div { "Until this is done, replies go to " span.mono { (from) } "." }
                    }
                    @if s["repliesDns"] != true {
                        div { "Add these two MX records where you manage the DNS for " span.mono { (domain) } ". Add them only if no other email service receives mail for it: they send all of its incoming mail to Mailgun." }
                        div.t-meta { "Type MX, name " span.mono { (domain) } ", priority 10." }
                        @for (n, host) in email::mailgun_mx(s).iter().enumerate() {
                            (copied(&format!("mx{}", n + 1), &format!("Value {}", n + 1), host))
                        }
                    }
                    @if s["repliesRoute"] != true {
                        div { "The reply route isn't in place in Mailgun yet. Press Check again, or create it there with these, and priority 0." }
                        (copied("route-filter", "Filter expression", &email::route_expression(address)))
                        (copied("route-forward", "Forward to", &hook_url(origin, &conn.key)))
                    }
                }
                div.t-meta { "So HighWest can confirm who a reply is from, turn on spam filtering for " span.mono { (domain) } " in Mailgun and have it mark spam, not delete it." }
                @if checked {
                    div.t-meta role="status" {
                        "Checked just now."
                        @if !email::replies_ready(s) && s["repliesDns"] != true { " New DNS records can take a day or two." }
                    }
                }
                form method="post" action="/settings/email/replies" {
                    button.btn type="submit" { "Check again" }
                }
            } @else if theirs && s["hookManual"] == true {
                div { "HighWest couldn't set this up. Replies arrive in Conversations once the address below is your Postmark server's inbound webhook address." }
                (too_large)
            } @else if theirs {
                div { "Replies to " span.mono { (own) } " arrive in Conversations." }
                (too_large)
            } @else {
                (elsewhere)
            }
        }
    }
}

/// What the screen shows after a refused post: the message, and what was typed (never a key).
#[derive(Default)]
pub(crate) struct Typed<'a> {
    pub(crate) problem: Option<(&'static str, &'a str)>,
    pub(crate) fields: Option<&'a HashMap<String, String>>,
}

impl Typed<'_> {
    pub(crate) fn get(&self, name: &str) -> &str {
        self.fields
            .and_then(|f| f.get(name))
            .map_or("", String::as_str)
    }
    pub(crate) fn bad(&self, name: &str) -> Option<&'static str> {
        self.problem
            .is_some_and(|(field, _)| field == name)
            .then_some("true")
    }
}

pub(crate) fn problem_notice(typed: &Typed) -> Markup {
    html! {
        @if let Some((_, msg)) = typed.problem {
            div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (msg) } } }
        }
    }
}

/// The provider's own page where its keys are found.
fn key_help(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "mailgun" => (
            "https://app.mailgun.com/settings/api_security",
            "Find these in Mailgun",
        ),
        _ => (
            "https://account.postmarkapp.com/servers",
            "Find your server key in Postmark",
        ),
    }
}

fn key_inputs(kind: &str, typed: &Typed) -> Markup {
    let (help, help_text) = key_help(kind);
    html! {
        @for (name, label) in key_fields(kind) {
            div.field {
                label for=(name) { (label) }
                // Never filled in again: a key is pasted, sealed and not shown.
                input.input.mono id=(name) name=(name) type="password" required autocomplete="off" spellcheck="false" maxlength="200" aria-invalid=[typed.bad(name)];
            }
        }
        div { a href=(help) target="_blank" rel="noopener noreferrer" { (help_text) } }
    }
}

fn connect_form(kind: &str, typed: &Typed) -> Markup {
    html! {
        div {
            form.seg method="get" action="/settings/email" aria-label="Provider" {
                @for (k, name) in PROVIDERS {
                    button type="submit" name="provider" value=(k) aria-pressed=(if k == kind { "true" } else { "false" }) { (name) }
                }
            }
        }
        (problem_notice(typed))
        form.stack-sm method="post" action="/settings/email" {
            input type="hidden" name="provider" value=(kind);
            @if kind == "mailgun" {
                div.field {
                    label for="domain" { "Sending domain" }
                    input.input.mono id="domain" name="domain" type="text" required autocomplete="off" maxlength="253" value=(typed.get("domain")) aria-invalid=[typed.bad("domain")];
                }
            }
            (key_inputs(kind, typed))
            div.field {
                label for="from_name" { "From name" }
                input.input id="from_name" name="from_name" type="text" autocomplete="off" maxlength="100" value=(typed.get("from_name")) aria-invalid=[typed.bad("from_name")];
            }
            div.field {
                label for="from_address" { "From address" }
                input.input.mono id="from_address" name="from_address" type="email" required autocomplete="off" maxlength="254" value=(typed.get("from_address")) aria-invalid=[typed.bad("from_address")];
            }
            div.field {
                label for="reply_to" { "Reply-to address" }
                input.input.mono id="reply_to" name="reply_to" type="email" autocomplete="off" maxlength="254" value=(typed.get("reply_to")) aria-invalid=[typed.bad("reply_to")] aria-describedby="reply_to_help";
                div.t-meta id="reply_to_help" { "Leave empty to have replies arrive in Conversations." }
            }
            div.form-actions { button.btn.btn-primary type="submit" { "Connect email" } }
        }
    }
}

fn connected_markup(
    conn: &Conn,
    password: Option<&str>,
    origin: &str,
    typed: &Typed,
    checked: bool,
    test: &Row,
) -> Markup {
    let s = &conn.settings;
    let text = |k: &str| s[k].as_str().unwrap_or("").to_owned();
    let attention = conn.state == "needs_attention";
    // Postmark has no signature, only the password in the address it posts to.
    let hook = match password {
        Some(pw) => email::with_password(&hook_url(origin, &conn.key), pw),
        None => hook_url(origin, &conn.key),
    };
    html! {
        @if attention {
            div.notice.notice-danger role="alert" {
                (icon(ALERT))
                div.notice-body { span.notice-title { "Email needs attention. Paste the key again to reconnect." } }
            }
        }
        (problem_notice(typed))
        section.card.section {
            div.section-head {
                h2.t-section { (provider_name(&conn.provider)) }
                span.t-meta { @if attention { "Needs attention" } @else { "Connected" } }
            }
            dl.answers {
                @if conn.provider == "mailgun" {
                    dt { "Sending domain" } dd.mono { (text("domain")) }
                }
                dt { "From" } dd { (text("fromName")) " " span.mono { (text("fromAddress")) } }
                @let reply = text("replyTo");
                @if !reply.is_empty() { dt { "Reply-to" } dd.mono { (reply) } }
            }
        }
        (moving_card(&conn.provider, test.state != Mark::Done))
        (records_card(conn))
        (replies_card(conn, origin, checked))
        // Closed once set up, never gone: a provider can accept it and still deliver elsewhere.
        @let manual = s["hookManual"] != false;
        details.card.note-box open[manual] {
            summary { "Address for your provider" }
            @if manual {
                div { "Paste this address into your provider's webhook settings." }
            } @else {
                div.t-meta { "HighWest gave your provider this address. If replies or delivery reports don't arrive, paste it there yourself." }
            }
            input.input.mono id="hook" type="text" readonly value=(hook) aria-label="Address for your provider";
            div { button.btn.btn-sm type="button" data-copy="hook" hidden { "Copy" } }
        }
        (test_card(conn, test, typed))
        section.card.section {
            div.section-head { h2.t-section { @if attention { "Reconnect" } @else { "Replace key" } } }
            form.stack-sm method="post" action="/settings/email/key" {
                (key_inputs(&conn.provider, typed))
                div.form-actions {
                    @if attention {
                        button.btn.btn-primary type="submit" { "Reconnect" }
                    } @else {
                        button.btn type="submit" { "Replace key" }
                    }
                }
            }
        }
        div { a.btn.btn-danger href="/settings/email/remove" { "Remove email" } }
    }
}

fn page(me: &Person, h: &HeaderMap, body: Markup) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("email"))
            (body)
        }
    };
    shell(
        me,
        theme_of(h),
        "/settings/email",
        "Email",
        &[("Settings", "/settings"), ("Email", "/settings/email")],
        body,
    )
}

/// Loads the email connection, marking it as needing attention when its key no longer opens,
/// with Postmark's hook password (HighWest's own value, never the provider's key).
async fn load(s: &Arc<AppState>) -> Result<Option<(Conn, Option<String>)>, crate::db::DbError> {
    let seal = s.seal.clone();
    s.db.call(move |c| {
        let Some(mut conn) = email::active(c, "email")? else {
            return Ok(None);
        };
        let secret = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
        let password = secret
            .and_then(|v| v["hookPassword"].as_str().map(str::to_owned))
            .filter(|_| conn.provider == "postmark");
        Ok(Some((conn, password)))
    })
    .await
}

#[derive(Deserialize, Default)]
pub struct PickQuery {
    provider: Option<String>,
    /// Replies were just checked.
    checked: Option<String>,
    /// Email was removed, but its Mailgun route may be left.
    route: Option<String>,
    /// What was just done: connected, records checked, or a test queued.
    saved: Option<String>,
}

fn picked(raw: Option<&str>) -> &'static str {
    match raw {
        Some("postmark") => "postmark",
        _ => "mailgun",
    }
}

async fn render(
    s: &Arc<AppState>,
    me: &Person,
    h: &HeaderMap,
    kind: &str,
    typed: Typed<'_>,
    status: StatusCode,
    after: &PickQuery,
) -> Response {
    let conn = match load(s).await {
        Ok(conn) => conn,
        Err(_) => return oops(),
    };
    let Ok(test) = s.db.call(|c| crate::setup::test_row(c, "email")).await else {
        return oops();
    };
    let body = match &conn {
        Some((conn, password)) => connected_markup(
            conn,
            password.as_deref(),
            &s.origin,
            &typed,
            after.checked.is_some(),
            &test,
        ),
        None if s.seal.is_none() => needs_secret("Email isn't available yet.", true),
        None => html! {
            @if after.route.is_some() {
                div.notice.notice-accent role="status" {
                    (icon(ALERT))
                    div.notice-body { span.notice-title { "Email is removed, but HighWest couldn't delete its reply route. If Mailgun still has a route named " (email::ROUTE_NAME) ", delete it there." } }
                }
            }
            (connect_form(kind, &typed))
            (moving_card(kind, true))
        },
    };
    let body = html! {
        @if let (Some(what), true) = (after.saved.as_deref(), conn.is_some()) {
            p.notice role="status" {
                @match what { "records" => "Checked just now.", "test" => "Test email queued. It goes out in a moment.", _ => "Saved." }
            }
        }
        @if after.saved.as_deref() == Some("removed") && conn.is_none() { p.notice role="status" { "Email removed." } }
        (body)
    };
    (status, page(me, h, body)).into_response()
}

pub async fn email_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<PickQuery>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let kind = picked(q.provider.as_deref());
    render(&s, &me, &h, kind, Typed::default(), StatusCode::OK, &q).await
}

pub(crate) fn key_ok(v: &str) -> bool {
    (1..=200).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic())
}

fn host_ok(d: &str) -> bool {
    (4..=253).contains(&d.len())
        && d.contains('.')
        && !d.starts_with(['.', '-'])
        && !d.ends_with(['.', '-'])
        && d.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// An address a provider takes as exactly one recipient: plain ASCII, nothing that separates
/// or quotes addresses.
pub(crate) fn plain_address(a: &str) -> bool {
    let Some((local, domain)) = a.rsplit_once('@') else {
        return false;
    };
    !local.is_empty()
        && local.len() <= 64
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~.-".contains(&b))
        && host_ok(domain)
}

/// The secret fields for a provider from a post; refuses a missing or odd one.
fn secret_of(
    kind: &str,
    f: &HashMap<String, String>,
) -> Result<Value, (&'static str, &'static str)> {
    let mut secret = json!({});
    for (name, _) in key_fields(kind) {
        let v = f.get(*name).map_or("", |v| v.trim());
        if !key_ok(v) {
            return Err((name, "Paste the key."));
        }
        let field = match *name {
            "api_key" => "apiKey",
            "signing_key" => "signingKey",
            _ => "serverToken",
        };
        secret[field] = v.into();
    }
    if kind == "postmark" {
        // HighWest's own password for the hook address, made fresh on every key change.
        secret["hookPassword"] = email::random_token().into();
    }
    Ok(secret)
}

fn settings_of(
    kind: &str,
    f: &HashMap<String, String>,
) -> Result<Value, (&'static str, &'static str)> {
    let get = |k: &str| f.get(k).map_or(String::new(), |v| clean(v));
    let from_name = get("from_name");
    if from_name.chars().count() > 100 {
        return Err(("from_name", "Keep the from name under 100 characters."));
    }
    let from_address = get("from_address").to_lowercase();
    if !plain_address(&from_address) || !valid_email(&from_address) {
        return Err(("from_address", "Check the from address."));
    }
    let reply_to = get("reply_to").to_lowercase();
    if !reply_to.is_empty() && !plain_address(&reply_to) {
        return Err(("reply_to", "Check the reply-to address."));
    }
    let mut settings = json!({
        "fromName": from_name,
        "fromAddress": from_address,
        "replyTo": reply_to,
        "hookManual": true,
    });
    if kind == "mailgun" {
        let domain = get("domain").to_lowercase();
        if !host_ok(&domain) {
            return Err(("domain", "Check the sending domain."));
        }
        settings["domain"] = domain.into();
    }
    Ok(settings)
}

fn check_problem(e: email::ProviderError) -> (&'static str, &'static str) {
    match e {
        email::ProviderError::BadKey => ("key", "That key didn't work."),
        email::ProviderError::Permanent("unknown_domain") => {
            ("domain", "That sending domain isn't in this account.")
        }
        _ => ("", "Your provider couldn't be reached. Try again."),
    }
}

/// Checks the key, then registers the hook address; both off the async threads.
/// Checks the key off the async threads. Mailgun keeps US and EU accounts apart, so its key
/// is tried at the US address, then the EU one, and the one that answers is kept; no other
/// host is ever tried.
async fn check_and_set_up(
    s: &Arc<AppState>,
    kind: &str,
    settings: &mut Value,
    secret: &Value,
) -> Result<Option<String>, (&'static str, &'static str)> {
    let regions: &[&str] = if kind == "mailgun" {
        &["us", "eu"]
    } else {
        &[""]
    };
    let mut errors = Vec::new();
    for region in regions {
        if kind == "mailgun" {
            settings["region"] = (*region).into();
        }
        let Some(p) = email::provider(kind, settings, secret, &s.endpoints) else {
            return Err(("", "Pick a provider."));
        };
        match tokio::task::spawn_blocking(move || p.check()).await {
            Ok(Ok(account)) => return Ok(account.inbound_address),
            Ok(Err(e)) => errors.push(e),
            Err(_) => errors.push(email::ProviderError::Temporary("no_answer")),
        }
    }
    // A domain the key knows nothing about says more than a key the other address refused.
    let worst = errors
        .iter()
        .find(|e| matches!(e, email::ProviderError::Permanent("unknown_domain")))
        .or_else(|| errors.iter().find(|e| **e != email::ProviderError::BadKey))
        .copied()
        .unwrap_or(email::ProviderError::BadKey);
    Err(check_problem(worst))
}

async fn set_up(s: &Arc<AppState>, id: i64, kind: &str, settings: Value, secret: Value, key: &str) {
    let Some(p) = email::provider(kind, &settings, &secret, &s.endpoints) else {
        return;
    };
    let url = hook_url(&s.origin, key);
    let automatic = tokio::task::spawn_blocking(move || p.set_up(&url))
        .await
        .is_ok_and(|r| r.is_ok_and(|done| done.automatic));
    let _ =
        s.db.call(move |c| email::set_setting(c, id, "hookManual", (!automatic).into()))
            .await;
    set_up_replies(s, id, kind, &settings, &secret, key).await;
}

/// Sets up what the provider needs to bring replies back, and keeps what it says is in place.
/// False when something couldn't be asked; what was known before then stays.
async fn set_up_replies(
    s: &Arc<AppState>,
    id: i64,
    kind: &str,
    settings: &Value,
    secret: &Value,
    key: &str,
) -> bool {
    let (Some(address), Some(p)) = (
        email::mailgun_reply_address(settings).filter(|_| kind == "mailgun"),
        email::provider(kind, settings, secret, &s.endpoints),
    ) else {
        return true;
    };
    let url = hook_url(&s.origin, key);
    let moved = old_hook(settings, &url);
    let kept = url.clone();
    let asked = tokio::task::spawn_blocking(move || {
        let found = p.replies(&address, &url)?;
        // The app's address changed: the route to the old one would stay in the account.
        let cleared = moved.is_none_or(|old| p.forget_replies(&old).is_ok());
        Some((found, cleared))
    });
    let Ok(Ok(Some((found, cleared)))) = tokio::time::timeout(CHECK_MOST, asked).await else {
        return false;
    };
    keep_replies(s, id, found, cleared.then_some(kept), false).await
}

/// The longest a page, or the daily look, waits for Mailgun in all: its calls add up.
const CHECK_MOST: Duration = Duration::from_secs(15);

/// The address the reply route was last known to forward to, when it is no longer ours.
fn old_hook(settings: &Value, url: &str) -> Option<String> {
    settings["repliesHook"]
        .as_str()
        .filter(|old| *old != url)
        .map(str::to_owned)
}

/// Keeps what Mailgun said. True when it answered both questions. `watching` is the daily
/// look: replies that stopped arriving are then said on Today until they arrive again.
async fn keep_replies(
    s: &Arc<AppState>,
    id: i64,
    found: email::Replies,
    hook: Option<String>,
    watching: bool,
) -> bool {
    let kept =
        s.db.call(move |c| {
            for (name, value) in [("repliesDns", found.dns), ("repliesRoute", found.route)] {
                if let Some(value) = value {
                    email::set_setting(c, id, name, value.into())?;
                }
            }
            if found.route == Some(true)
                && let Some(hook) = hook
            {
                email::set_setting(c, id, "repliesHook", hook.into())?;
            }
            if found.dns == Some(true) && found.route == Some(true) {
                email::set_setting(c, id, "repliesLost", false.into())?;
            } else if watching && (found.dns == Some(false) || found.route == Some(false)) {
                email::set_setting(c, id, "repliesLost", true.into())?;
            }
            Ok(found.dns.is_some() && found.route.is_some())
        })
        .await;
    kept.unwrap_or(false)
}

/// Looks again at replies that were arriving, or had stopped: records can be moved away long
/// after setup, and customers' replies would then bounce without anyone knowing. Only asks.
pub async fn recheck_replies(s: &Arc<AppState>) {
    let seal = s.seal.clone();
    let loaded =
        s.db.call(move |c| {
            let Some(mut conn) = email::active(c, "email")? else {
                return Ok(None);
            };
            if !email::replies_ready(&conn.settings) && conn.settings["repliesLost"] != true {
                return Ok(None);
            }
            let secret = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
            Ok(secret.map(|secret| (conn, secret)))
        })
        .await;
    let Ok(Some((conn, secret))) = loaded else {
        return;
    };
    let (Some(address), Some(p)) = (
        email::mailgun_reply_address(&conn.settings).filter(|_| conn.provider == "mailgun"),
        email::provider(&conn.provider, &conn.settings, &secret, &s.endpoints),
    ) else {
        return;
    };
    let url = hook_url(&s.origin, &conn.key);
    let kept = url.clone();
    let asked = tokio::task::spawn_blocking(move || p.standing(&address, &url));
    if let Ok(Ok(Some(found))) = tokio::time::timeout(CHECK_MOST, asked).await {
        // An old address stays on record until Check again has deleted its route.
        let hook = old_hook(&conn.settings, &kept).is_none().then_some(kept);
        keep_replies(s, conn.id, found, hook, true).await;
    }
}

/// A minute after the start, then daily.
pub fn spawn_reply_checks(s: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            recheck_replies(&s).await;
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        }
    });
}

/// "Check again" on the Replies card: asks the provider afresh, making the route if it is
/// still missing.
pub async fn check_replies(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let seal = s.seal.clone();
    let loaded =
        s.db.call(move |c| {
            let Some(mut conn) = email::active(c, "email")? else {
                return Ok(None);
            };
            let secret = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?;
            Ok(secret.map(|secret| (conn, secret)))
        })
        .await;
    let (conn, secret) = match loaded {
        Ok(Some(found)) => found,
        Ok(None) => return Redirect::to("/settings/email").into_response(),
        Err(_) => return oops(),
    };
    if set_up_replies(
        &s,
        conn.id,
        &conn.provider,
        &conn.settings,
        &secret,
        &conn.key,
    )
    .await
    {
        return Redirect::to("/settings/email?checked=1#replies").into_response();
    }
    let typed = Typed {
        problem: Some((
            "",
            "HighWest couldn't check with Mailgun. Try again, or paste a key with full access under Replace key.",
        )),
        fields: None,
    };
    let after = PickQuery::default();
    render(
        &s,
        &me,
        &h,
        &conn.provider,
        typed,
        StatusCode::UNPROCESSABLE_ENTITY,
        &after,
    )
    .await
}

/// "Get the records" and "Check the records again".
pub async fn check_records(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    match ask_records(&s).await {
        Asked::Kept => Redirect::to("/settings/email?saved=records#records").into_response(),
        Asked::NotConnected => Redirect::to("/settings/email").into_response(),
        Asked::NoAnswer => {
            let typed = Typed {
                problem: Some((
                    "",
                    "HighWest couldn't get the records from your provider. Try again in a minute.",
                )),
                fields: None,
            };
            let (status, after) = (StatusCode::BAD_GATEWAY, PickQuery::default());
            render(&s, &me, &h, "", typed, status, &after).await
        }
        Asked::Broke => oops(),
    }
}

pub async fn send_test(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin || me.agent.is_some() {
        return admin_only();
    }
    let (who, to) = (me.clone(), f.get("to").map_or(String::new(), |v| clean(v)));
    let tried =
        s.db.call(move |c| queue_test(c, &who, "email", &to, None, now_ms()))
            .await;
    let Ok(tried) = tried else {
        return oops();
    };
    let Some(said) = not_sent("email", &tried) else {
        s.outbox.notify_one();
        return Redirect::to("/settings/email?saved=test#test").into_response();
    };
    let typed = Typed {
        problem: Some(("to", &said)),
        fields: Some(&f),
    };
    let (status, after) = (StatusCode::UNPROCESSABLE_ENTITY, PickQuery::default());
    render(&s, &me, &h, "", typed, status, &after).await
}

pub async fn connect(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let kind = picked(f.get("provider").map(String::as_str));
    let refuse = |problem, status| {
        let s = s.clone();
        let (me, h, f) = (&me, &h, &f);
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            render(&s, me, h, kind, typed, status, &PickQuery::default()).await
        }
    };
    let Some(seal) = s.seal.clone() else {
        return refuse(("", "Email isn't available yet."), StatusCode::CONFLICT).await;
    };
    let mut settings = match settings_of(kind, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    let secret = match secret_of(kind, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    };
    match check_and_set_up(&s, kind, &mut settings, &secret).await {
        Ok(inbound) => {
            // Postmark's own inbound address brings replies back with no DNS work.
            if let Some(inbound) = inbound
                && settings["replyTo"] == ""
            {
                settings["replyTo"] = inbound.into();
            }
        }
        Err(p) => return refuse(p, StatusCode::UNPROCESSABLE_ENTITY).await,
    }
    let actor = format!("person:{}", me.email);
    let (st, se) = (settings.clone(), secret.clone());
    let saved =
        s.db.call(move |c| {
            let saved = email::save_new(c, "email", kind, &st, &se, &seal, &actor, now_ms())?;
            Ok(match saved {
                email::Saved::Yes(id) => Some((id, email::active(c, "email")?.map(|c| c.key))),
                email::Saved::Taken => None,
            })
        })
        .await;
    match saved {
        Ok(Some((id, Some(key)))) => {
            // Known from the start, so a stranger's guesses can't turn its first post away.
            s.known.set(crate::inbox::Class::Hook, &key, true);
            set_up(&s, id, kind, settings, secret, &key).await;
            Redirect::to("/settings/email?saved=1").into_response()
        }
        Ok(_) => refuse(("", "Email is already connected."), StatusCode::CONFLICT).await,
        Err(_) => oops(),
    }
}

pub async fn replace_key(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let Some(seal): Option<SealKey> = s.seal.clone() else {
        return bare(StatusCode::CONFLICT, "Email isn't available yet.");
    };
    let conn = match load(&s).await {
        Ok(Some((conn, _))) => conn,
        Ok(None) => return Redirect::to("/settings/email").into_response(),
        Err(_) => return oops(),
    };
    let refuse = |problem| {
        let s = s.clone();
        let (me, h, f, kind) = (&me, &h, &f, conn.provider.clone());
        async move {
            let typed = Typed {
                problem: Some(problem),
                fields: Some(f),
            };
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            render(&s, me, h, &kind, typed, status, &PickQuery::default()).await
        }
    };
    let secret = match secret_of(&conn.provider, &f) {
        Ok(v) => v,
        Err(p) => return refuse(p).await,
    };
    let mut settings = conn.settings.clone();
    settings["hookManual"] = true.into();
    if let Err(p) = check_and_set_up(&s, &conn.provider, &mut settings, &secret).await {
        return refuse(p).await;
    }
    let actor = format!("person:{}", me.email);
    let (id, st, se) = (conn.id, settings.clone(), secret.clone());
    match s
        .db
        .call(move |c| email::save_key(c, id, &st, &se, &seal, &actor, now_ms()))
        .await
    {
        Ok(true) => {
            set_up(&s, id, &conn.provider, settings, secret, &conn.key).await;
            Redirect::to("/settings/email").into_response()
        }
        Ok(false) => Redirect::to("/settings/email").into_response(),
        Err(_) => oops(),
    }
}

pub async fn remove_page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let conn = match load(&s).await {
        Ok(Some((conn, _))) => conn,
        Ok(None) => return Redirect::to("/settings/email").into_response(),
        Err(_) => return oops(),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Remove email" } }
            form.stack method="post" action="/settings/email/remove" {
                p { "HighWest forgets the " (provider_name(&conn.provider)) " key and stops sending email. Messages already sent and opt-outs are kept." }
                @if conn.provider == "mailgun" {
                    p { "It also deletes the reply route it made in Mailgun. DNS records you added for replies stay until you remove them." }
                }
                div.form-actions {
                    button.btn.btn-danger-solid type="submit" { "Remove email" }
                    a.btn href="/settings/email" { "Cancel" }
                }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        "/settings/email",
        "Remove email",
        &[
            ("Settings", "/settings"),
            ("Email", "/settings/email"),
            ("Remove", ""),
        ],
        body,
    )
    .into_response()
}

pub async fn remove(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let actor = format!("person:{}", me.email);
    let (seal, endpoints) = (s.seal.clone(), s.endpoints.clone());
    let removed =
        s.db.call(move |c| {
            // What the route is deleted with goes with the key, so it is taken first.
            let mut route = None;
            if let Some(mut conn) = email::active(c, "email")?
                && conn.provider == "mailgun"
                && email::mailgun_reply_address(&conn.settings).is_some()
            {
                let provider = email::unsealed(c, &mut conn, seal.as_ref(), now_ms())?
                    .and_then(|v| email::provider(&conn.provider, &conn.settings, &v, &endpoints));
                let old = conn.settings["repliesHook"].as_str().map(str::to_owned);
                route = Some((provider, conn.key, old));
            }
            email::remove(c, "email", &actor, now_ms())?;
            Ok(route)
        })
        .await;
    let Ok(route) = removed else {
        return oops();
    };
    // Removing never waits on Mailgun: the connection is already gone.
    let deleted = match route {
        None => true,
        Some((None, ..)) => false,
        Some((Some(p), key, old)) => {
            let url = hook_url(&s.origin, &key);
            let old = old.filter(|old| *old != url);
            tokio::task::spawn_blocking(move || {
                old.map_or(Ok(()), |old| p.forget_replies(&old))
                    .and(p.forget_replies(&url))
            })
            .await
            .is_ok_and(|r| r.is_ok())
        }
    };
    Redirect::to(if deleted {
        "/settings/email?saved=removed"
    } else {
        "/settings/email?route=left"
    })
    .into_response()
}
