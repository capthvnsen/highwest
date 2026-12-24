//! Conversations: one contact's email and text thread, with personal read state and the
//! team's shared needs-reply state. Opening a thread marks what it shows as read, for that
//! person alone; reading writes nothing else, and the other writes are small POSTs.

use crate::auth::Person;
use crate::db::{self, ConversationMode, ConversationSettle};
use crate::email_ui::ALERT;
use crate::google::{self, Seen};
use crate::photos::{self, Photo};
use crate::send::{self, Reach};
use crate::texts::WORDLESS;
use crate::web::{
    TextConfirm, actor_label, actor_of, ago, bare, clean, clean_note, email_problem, icon,
    initials, message_flag, not_found, oops, shell, shown_fields, shown_phone, text_confirm,
    text_problem, theme_of, title_of, url_encode,
};
use crate::{AppState, cx, cx_ui, db::PAGE, now_ms, time};
use axum::extract::multipart::{Field, Multipart, MultipartError, MultipartRejection};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

type S = State<Arc<AppState>>;

const BACK: &str = "m15 6-6 6 6 6";
const SEARCH: &str = "m21 21-4.3-4.3M17 10.5a6.5 6.5 0 1 1-13 0 6.5 6.5 0 0 1 13 0Z";

#[derive(Deserialize, Default, Clone)]
pub struct ConversationQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    filter: String,
    from: Option<String>,
    before: Option<String>,
    /// A failed message whose words go back into the reply box.
    retry: Option<i64>,
}

fn mode_of(raw: &str, viewer: bool) -> ConversationMode {
    match (raw, viewer) {
        ("unread", false) => ConversationMode::Unread,
        ("needs", _) => ConversationMode::NeedsReply,
        _ => ConversationMode::All,
    }
}

fn mode_word(mode: ConversationMode) -> &'static str {
    match mode {
        ConversationMode::All => "",
        ConversationMode::Unread => "unread",
        ConversationMode::NeedsReply => "needs",
    }
}

pub(crate) fn list_cursor(raw: &str) -> Option<(i64, i64, i64)> {
    let mut parts = raw.split('.');
    let at = parts.next()?.parse().ok()?;
    let message = parts.next()?.parse().ok()?;
    let contact = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((at, message, contact))
}

fn thread_cursor(raw: &str) -> Option<(i64, i64)> {
    let mut parts = raw.split('.');
    let at = parts.next()?.parse().ok()?;
    let message = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((at, message))
}

fn query_parts(q: &str, mode: ConversationMode, from: Option<&str>) -> String {
    let mut parts = Vec::new();
    if !q.is_empty() {
        parts.push(format!("q={}", url_encode(q)));
    }
    let filter = mode_word(mode);
    if !filter.is_empty() {
        parts.push(format!("filter={filter}"));
    }
    // Only a cursor that parses is carried: the raw text could hold extra fields or a line break.
    if let Some(from) = from.filter(|f| list_cursor(f).is_some()) {
        parts.push(format!("from={from}"));
    }
    parts.join("&")
}

fn list_href(q: &str, mode: ConversationMode, from: Option<&str>) -> String {
    let parts = query_parts(q, mode, from);
    if parts.is_empty() {
        "/conversations".into()
    } else {
        format!("/conversations?{parts}")
    }
}

fn thread_href(
    id: i64,
    q: &str,
    mode: ConversationMode,
    from: Option<&str>,
    before: Option<&str>,
) -> String {
    let mut parts = query_parts(q, mode, from);
    if let Some(before) = before.filter(|b| thread_cursor(b).is_some()) {
        if !parts.is_empty() {
            parts.push('&');
        }
        parts.push_str(&format!("before={before}"));
    }
    if parts.is_empty() {
        format!("/conversations/{id}")
    } else {
        format!("/conversations/{id}?{parts}")
    }
}

fn normalized_query(q: &ConversationQuery, viewer: bool) -> (String, ConversationMode) {
    let search: String = q.q.trim().chars().take(100).collect();
    (search, mode_of(&q.filter, viewer))
}

struct ListData {
    rows: Vec<db::ConversationRow>,
    names: Vec<db::StaffRow>,
    next_from: Option<String>,
}

async fn load_list(
    s: &AppState,
    me: &Person,
    q: &ConversationQuery,
) -> Result<ListData, db::DbError> {
    let (search, mode) = normalized_query(q, me.role == crate::auth::Role::Viewer);
    let filter = db::ConversationFilter {
        from: q.from.as_deref().and_then(list_cursor),
        q: search,
        mode,
        user_email: if me.role == crate::auth::Role::Viewer {
            String::new()
        } else {
            me.email.clone()
        },
    };
    s.db.call(move |c| {
        let mut rows = db::conversations_page(c, &filter)?;
        let names = db::names_list(c)?;
        let next_from = (rows.len() > PAGE).then(|| {
            rows.truncate(PAGE);
            let last = &rows[PAGE - 1];
            format!(
                "{}.{}.{}",
                last.activity_at, last.message_id, last.contact_id
            )
        });
        Ok((rows, names, next_from))
    })
    .await
    .map(|(rows, names, next_from)| ListData {
        rows,
        names,
        next_from,
    })
}

pub(crate) fn first_line(s: &str) -> String {
    s.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

pub(crate) fn contact_name(row: &db::ConversationRow) -> String {
    title_of(
        &row.first_name,
        &row.last_name,
        row.email.as_deref(),
        row.phone.as_deref(),
    )
}

fn writer_prefix(row: &db::ConversationRow, me: &Person, names: &[db::StaffRow]) -> String {
    if row.direction != "out" || row.author.starts_with("calendar:") {
        return String::new();
    }
    if row.author == format!("person:{}", me.email) {
        return "You".into();
    }
    let label = actor_label(&row.author, names);
    if row.author.starts_with("person:") {
        label
            .split_whitespace()
            .next()
            .unwrap_or(label.as_str())
            .to_owned()
    } else {
        label
    }
}

fn outbound_state(row: &db::ConversationRow) -> Option<String> {
    if row.direction != "out" {
        return None;
    }
    match row.state.as_str() {
        "waiting" => Some("Waiting for you".into()),
        "queued" => Some("Waiting to send".into()),
        "unconfirmed" => Some("Not confirmed".into()),
        _ => None,
    }
}

/// A last message that failed, said apart from the rest so it looks failed.
fn failure(row: &db::ConversationRow) -> Option<String> {
    (row.direction == "out" && row.state == "failed").then(|| {
        format!(
            "Not sent: {}",
            crate::send::reason(&row.channel, &row.error_code).to_lowercase()
        )
    })
}

fn row_facts(row: &db::ConversationRow) -> Vec<String> {
    let mut facts = Vec::new();
    if row.needs_reply {
        facts.push("Needs reply".to_owned());
    }
    if let Some(state) = outbound_state(row) {
        facts.push(state);
    }
    if row.direction == "in"
        && let Some(flag) = message_flag(&row.flag, !row.sender_checked && row.channel == "email")
    {
        facts.push(flag.to_owned());
    }
    facts
}

fn conversation_list(
    me: &Person,
    q: &ConversationQuery,
    rows: &[db::ConversationRow],
    names: &[db::StaffRow],
    next_from: Option<&str>,
    selected: Option<i64>,
) -> Markup {
    let viewer = me.role == crate::auth::Role::Viewer;
    let (search, mode) = normalized_query(q, viewer);
    let now = now_ms();
    let filtering = !search.is_empty() || mode != ConversationMode::All;
    let empty_unfiltered = rows.is_empty() && q.from.is_none() && !filtering;
    let no_match = rows.is_empty() && filtering;
    html! {
        section.conv-listpane aria-label="Conversation list" {
            h1.t-page { "Conversations" }
            form.conv-search method="get" action="/conversations" {
                div.search {
                    (icon(SEARCH))
                    input.input type="search" name="q" value=(search) maxlength="100" autocomplete="off" aria-label="Search conversations" placeholder="Search conversations";
                    @if mode != ConversationMode::All { input type="hidden" name="filter" value=(mode_word(mode)); }
                }
                button.btn type="submit" { "Search" }
            }
            div.conv-tools {
                nav.seg.conv-filters aria-label="Filter conversations" {
                    a href=(list_href(&search, ConversationMode::All, None)) aria-current=[(mode == ConversationMode::All).then_some("page")] { "All" }
                    @if !viewer {
                        a href=(list_href(&search, ConversationMode::Unread, None)) aria-current=[(mode == ConversationMode::Unread).then_some("page")] { "Unread" }
                    }
                    a href=(list_href(&search, ConversationMode::NeedsReply, None)) aria-current=[(mode == ConversationMode::NeedsReply).then_some("page")] { "Needs reply" }
                }
                // With no match, the button under the words clears it.
                @if !search.is_empty() && !no_match {
                    a.link-quiet href=(list_href("", mode, None)) { "Clear search" }
                }
            }
            @if empty_unfiltered {
                div.state.conv-state {
                    h2.t-section {
                        "No conversations yet."
                        @if !viewer { " Open a contact to write." }
                    }
                }
            } @else if no_match {
                div.state.conv-state {
                    h2.t-section {
                        @if !search.is_empty() { "No conversations match" }
                        @else if mode == ConversationMode::Unread { "Nothing unread" }
                        @else { "Nothing needs a reply" }
                    }
                    @if !search.is_empty() {
                        div.state-actions { a.btn href=(list_href("", mode, None)) { "Clear search" } }
                    }
                }
            } @else {
                div.rows.conv-rows {
                    @for row in rows {
                        @let title = contact_name(row);
                        @let base = first_line(if row.body.trim().is_empty() { &row.subject } else { &row.body });
                        @let prefix = writer_prefix(row, me, names);
                        @let preview = if prefix.is_empty() { base.clone() } else if base.is_empty() { prefix.clone() } else { format!("{prefix}: {base}") };
                        @let href = format!("{}#latest", thread_href(row.contact_id, &search, mode, q.from.as_deref(), None));
                        a.row.conv-row href=(href) aria-current=[(selected == Some(row.contact_id)).then_some("page")] {
                            span.tile { (initials(&row.first_name, &row.last_name, &title)) }
                            div.row-main {
                                span.row-title.conv-title {
                                    span class=(if !viewer && row.unread > 0 { "conv-unread-name" } else { "" }) { (title) }
                                    @if row.channel == "text" { span.t-meta { "Text" } }
                                }
                                span.row-sub { (preview) }
                                @let facts = row_facts(row);
                                @if !facts.is_empty() { span.row-sub.conv-facts { (facts.join(" · ")) } }
                                @if let Some(why) = failure(row) { span.row-sub.conv-failure { (icon(ALERT)) (why) } }
                            }
                            span.row-end.conv-end {
                                @if !viewer && row.unread > 0 {
                                    span.badge.badge-accent { (if row.unread > 99 { "99+".into() } else { row.unread.to_string() }) }
                                }
                                span.t-meta { (ago(now, row.activity_at)) }
                            }
                        }
                    }
                }
                @if let Some(next) = next_from {
                    div.pager { a.btn href=(list_href(&search, mode, Some(next))) { "More conversations" } }
                }
            }
        }
    }
}

fn display_name(contact: &db::Contact) -> String {
    title_of(
        &contact.first_name,
        &contact.last_name,
        contact.email.as_deref(),
        contact.phone.as_deref(),
    )
}

fn clock(at: i64, zone: &str) -> String {
    time::moment_label(at, zone)
}

fn state_words(row: &db::ConversationMessage) -> String {
    match row.state.as_str() {
        "waiting" => "waiting for you".into(),
        "queued" => "waiting to send".into(),
        "sending" => "sending".into(),
        "sent" => "sent".into(),
        "delivered" => "delivered".into(),
        "unconfirmed" => "not confirmed".into(),
        "failed" | "resent" => format!(
            "not sent: {}",
            crate::send::reason(&row.channel, &row.error_code).to_lowercase()
        ),
        _ => String::new(),
    }
}

fn message_meta(
    row: &db::ConversationMessage,
    me: &Person,
    contact: &db::Contact,
    names: &[db::StaffRow],
    zone: &str,
) -> String {
    let when = clock(row.at, zone);
    if row.direction == "in" {
        let name = if contact.first_name.is_empty() {
            display_name(contact)
        } else {
            contact.first_name.clone()
        };
        let channel = if row.channel == "text" {
            "text"
        } else {
            "email"
        };
        return format!("{name} by {channel}, {when}");
    }
    let actor = if row.author == format!("person:{}", me.email) {
        "You".into()
    } else {
        actor_label(&row.author, names)
    };
    let verb = if row.channel == "text" {
        "texted"
    } else {
        "emailed"
    };
    let state = state_words(row);
    if state.is_empty() {
        format!("{actor} {verb}, {when}")
    } else if matches!(row.state.as_str(), "sent" | "delivered") {
        format!("{actor} {verb}, {state} {when}")
    } else {
        format!("{actor} {verb}, {state}")
    }
}

fn action_href(
    id: i64,
    action: &str,
    q: &ConversationQuery,
    search: &str,
    mode: ConversationMode,
) -> String {
    let mut href = thread_href(id, search, mode, q.from.as_deref(), q.before.as_deref());
    if let Some((base, query)) = href.split_once('?') {
        href = format!("{base}/{action}?{query}");
    } else {
        href = format!("{href}/{action}");
    }
    href
}

/// Whether the oldest unread message is on an earlier page than this one.
fn unread_off_page(thread: &db::ConversationThread) -> bool {
    thread
        .first_unread
        .is_some_and(|first| thread.messages.iter().all(|m| m.id != first))
}

fn thread_actions(
    id: i64,
    q: &ConversationQuery,
    search: &str,
    mode: ConversationMode,
    thread: &db::ConversationThread,
    can_write: bool,
) -> Markup {
    html! {
        // Opening has read what is on show, so "Mark read" is left only for what isn't.
        @if can_write && (unread_off_page(thread) || thread.needs_reply)
            && let Some(through) = thread.through {
            div.conv-actions {
                @if unread_off_page(thread) {
                    form method="post" action=(action_href(id, "read", q, search, mode)) {
                        input type="hidden" name="through" value=(through);
                        button.btn type="submit" { "Mark read" }
                    }
                }
                @if thread.needs_reply {
                    form method="post" action=(action_href(id, "done", q, search, mode)) {
                        input type="hidden" name="through" value=(through);
                        input type="hidden" name="failed" value=(thread.failed);
                        input type="hidden" name="open" value=(thread.open);
                        button.btn type="submit" { "Done" }
                    }
                }
            }
        }
    }
}

/// What the reply box needs besides the thread.
struct Composer {
    context: db::ReplyContext,
    text: Reach,
    email: Reach,
}

/// A reply that was not sent: why, and what was typed.
struct Draft<'a> {
    problem: String,
    channel: &'a str,
    subject: &'a str,
    body: &'a str,
    /// The box to also book was ticked.
    book: bool,
    /// The photo that goes with it.
    photo: Option<i64>,
}

/// "Re: " and the subject of the email being answered, not doubled; none when it had none.
pub(crate) fn reply_subject(original: &str) -> Option<String> {
    let s = send::one_line(original, 200);
    if s.is_empty() {
        None
    } else if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("re:")) {
        Some(s)
    } else {
        Some(send::one_line(&format!("Re: {s}"), 200))
    }
}

/// A line under the reply box, and the page that puts it right where there is one.
type Why = (String, Option<(String, &'static str)>);

/// The contact's consent box, which saves back to this conversation.
fn consent_href(contact: i64) -> String {
    format!("{}&back=thread", crate::web::consent_href(contact))
}

/// Why a channel is missing from the box, in the send checks' own words. `texted`: they last
/// wrote by text, so a missing email address is beside the point; when they didn't and email
/// works, so is their consent to texts.
fn why_not(
    me: &Person,
    contact: &db::Contact,
    text: &Reach,
    email: &Reach,
    texted: bool,
) -> Vec<Why> {
    let said = |line: &str| (line.to_owned(), None);
    if matches!((text, email), (Reach::NotConnected, Reach::NotConnected)) {
        return vec![said("Connect email or texts in Settings to reply.")];
    }
    if contact.email.is_none() && contact.phone.is_none() {
        return vec![said("This contact has no email address or phone number.")];
    }
    let open = matches!(text, Reach::Ready(_)) || matches!(email, Reach::Ready(_));
    let admin = me.role == crate::auth::Role::Admin;
    let channels = [
        (
            "text",
            text,
            &contact.phone,
            "This contact has no phone number.",
        ),
        (
            "email",
            email,
            &contact.email,
            "This contact has no email address.",
        ),
    ];
    // A way that only waits to be connected: then the address this contact lacks is beside the point.
    let waiting = !open
        && channels
            .iter()
            .any(|(_, reach, to, _)| matches!(reach, Reach::NotConnected) && to.is_some());
    let both = match (text, email) {
        (Reach::Limited(text), Reach::Limited(email)) => send::said_once(email, text),
        _ => None,
    };
    let mut lines: Vec<Why> = channels
        .into_iter()
        .filter_map(|(channel, reach, to, missing)| match reach {
            Reach::Refused(r)
                if r.code() == "no_consent" && !texted && matches!(email, Reach::Ready(_)) =>
            {
                None
            }
            Reach::Refused(r) => Some((
                format!("{}.", send::reason(channel, r.code())),
                (r.code() == "no_consent").then(|| (consent_href(contact.id), "Change consent")),
            )),
            Reach::Limited(note) => Some(said(both.as_deref().unwrap_or(note))),
            Reach::NotConnected if !open && to.is_some() => {
                let (line, who, href, label) = if channel == "text" {
                    (
                        "Texts aren't connected.",
                        "An admin can connect them in Settings.",
                        "/settings/texts",
                        "Connect texts",
                    )
                } else {
                    (
                        "Email isn't connected.",
                        "An admin can connect it in Settings.",
                        "/settings/email",
                        "Connect email",
                    )
                };
                Some(if admin {
                    (line.to_owned(), Some((href.to_owned(), label)))
                } else {
                    said(&format!("{line} {who}"))
                })
            }
            Reach::NoAddress if !(open || waiting || texted && channel == "email") => {
                Some(said(missing))
            }
            _ => None,
        })
        .collect();
    // A limit on the contact stops both ways with the same words.
    lines.dedup();
    lines
}

/// The reply box: whether it goes as an email or a text, and to what, is always on show. A
/// refused reply keeps its words, even when nothing can be sent any more.
fn reply_box(
    me: &Person,
    contact: &db::Contact,
    composer: &Composer,
    (action, photo_action): (&str, &str),
    through: i64,
    draft: Option<&Draft>,
    note: Option<&cx::Note>,
) -> Markup {
    let archived = contact.archived_at.is_some();
    let ready = |reach: &Reach| match reach {
        Reach::Ready(to) if !archived => Some(to.clone()),
        _ => None,
    };
    let (text, email) = (ready(&composer.text), ready(&composer.email));
    let usable = |channel: &str| match channel {
        "text" => text.is_some(),
        "email" => email.is_some(),
        _ => false,
    };
    // A draft from Cx Agent, unless a refused reply's own words are showing.
    let suggested = match note {
        Some(cx::Note::Draft {
            channel,
            subject,
            body,
            ..
        }) if draft.is_none() && usable(channel) => Some((channel.as_str(), subject, body)),
        _ => None,
    };
    // Beside the agent's own words, and beside a refused reply's, ticked as it was sent.
    let booking = match note {
        Some(cx::Note::Draft {
            book: Some(book), ..
        }) if suggested.is_some() || draft.is_some() => Some(book),
        _ => None,
    };
    let texted = composer.context.last_in == "text";
    // Why they can't be texted back, said first: it is what stands in the way.
    let first = texted && text.is_none();
    let lines = if archived {
        Vec::new()
    } else {
        why_not(me, contact, &composer.text, &composer.email, texted)
    };
    let why = html! {
        @for (why, fix) in &lines {
            p.t-meta { (why) }
            @if let Some((href, label)) = fix { div { a.btn.btn-sm href=(href) { (label) } } }
        }
    };
    // What the person chose; on a fresh page, the draft's way, or the way they were last
    // written to, else email.
    let preferred = match draft {
        Some(d) => [d.channel, ""],
        None if let Some((channel, ..)) = suggested => [channel, ""],
        // A text is answered by text; email in its place is the person's pick.
        None if texted => ["text", ""],
        None => ["email", "text"],
    };
    let chosen = preferred.into_iter().find(|c| usable(c));
    // A refused channel never turns into the other one by itself: the person picks it.
    let choose = (text.is_some() && email.is_some()) || chosen.is_none();
    let answered = composer.context.email_in.as_ref();
    let fixed = answered.and_then(|(_, subject)| reply_subject(subject));
    let body = draft.map_or_else(|| suggested.map_or("", |(.., body)| body), |d| d.body);
    let typed_subject = draft.map_or_else(
        || {
            suggested
                .and_then(|(_, subject, _)| reply_subject(subject))
                .unwrap_or_default()
        },
        |d| d.subject.to_owned(),
    );
    html! {
        div.conv-reply {
            @if let Some(d) = draft.filter(|d| !d.problem.is_empty()) {
                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { (d.problem) } } }
            }
            @if first { (why) }
            @if text.is_some() || email.is_some() {
                form.card.stack-sm method="post" action=(action) data-land="#latest" {
                    (shown_fields(Some(composer.context.after), through))
                    @if let Some(to) = &text { input type="hidden" name="to_text" value=(to); }
                    @if let Some(to) = &email {
                        input type="hidden" name="to_email" value=(to);
                        @if let Some((id, _)) = answered { input type="hidden" name="answers" value=(id); }
                    }
                    // The script fills this in once it shows the live count; without it, Send shows the count first.
                    input type="hidden" name="seen" value="" data-text-seen="";
                    @if choose {
                        div.seg.conv-channel role="radiogroup" aria-label="Reply by" {
                            @for (value, label, to, other) in [("text", "Text", &text, &email), ("email", "Email", &email, &text)] {
                                @if to.is_some() {
                                    label {
                                        input type="radio" name="channel" value=(value) checked[chosen == Some(value)] required;
                                        // Alone and not picked, the bare word would look switched off.
                                        span { (label) @if chosen.is_none() && other.is_none() { " instead" } }
                                    }
                                }
                            }
                        }
                    } @else {
                        input type="hidden" name="channel" value=[chosen];
                    }
                    @if let Some(to) = &text { div.conv-for-text { "Text to " span.mono { (shown_phone(to)) } } }
                    @if let Some(to) = &email {
                        div.conv-for-email { "Email to " span.mono { (to) } }
                        @if let Some(subject) = &fixed {
                            div.conv-for-email.conv-body { "Subject: " (subject) }
                        } @else {
                            div.field.conv-for-email {
                                label for="reply-subject" { "Subject" }
                                input.input id="reply-subject" name="subject" value=(typed_subject) maxlength="200" autocomplete="off" aria-invalid=[draft.filter(|d| d.problem.starts_with("Add a subject")).map(|_| "true")];
                            }
                        }
                    }
                    @if suggested.is_some() { (cx_ui::suggested()) }
                    div.field {
                        label for="reply-body" { "Message" }
                        textarea.textarea id="reply-body" name="body" rows=(cx_ui::fit(body, 4)) data-fit="" maxlength=(if email.is_some() { "10000" } else { "1600" }) autocomplete="off" data-text-count=[text.as_ref().map(|_| "reply-count")] autofocus[draft.is_some()] { (body) }
                    }
                    @if let Some((turn, label)) = booking {
                        (cx_ui::booking_choice(*turn, label, draft.is_none_or(|d| d.book)))
                    }
                    @let photo = draft.and_then(|d| d.photo);
                    @if let Some(photo) = photo {
                        input type="hidden" name="photo" value=(photo);
                        img.photo src=(photo_href(contact.id, photo)) alt="The photo to send";
                    }
                    div.form-actions.conv-send {
                        @if text.is_some() { output.t-meta.conv-for-text id="reply-count" aria-live="polite" { (crate::texts::length_words(body)) } }
                        button.btn.btn-primary type="submit" { "Send reply" }
                        // After Send, so Enter in a box above presses that.
                        @if photo.is_some() {
                            button.btn type="submit" name="drop" value="1" formaction=(photo_action) formenctype="multipart/form-data" formnovalidate { "Remove photo" }
                        } @else if text.is_some() {
                            div.conv-for-text data-photo="" {
                                input type="file" name="file" accept="image/jpeg,image/png,image/gif,image/webp" aria-label="Photo";
                                button.btn type="submit" formaction=(photo_action) formenctype="multipart/form-data" formnovalidate { "Add photo" }
                            }
                        }
                    }
                }
            } @else if draft.is_some() {
                textarea.textarea rows="4" readonly aria-label="Message" { (body) }
            }
            @if !first { (why) }
            @if text.is_some() { script src=(crate::assets::url("phone.js")) defer {} }
        }
    }
}

fn photo_href(contact: i64, photo: i64) -> String {
    format!("/conversations/{contact}/photos/{photo}")
}

fn retry_href(
    id: i64,
    q: &str,
    mode: ConversationMode,
    from: Option<&str>,
    message: i64,
) -> String {
    let href = thread_href(id, q, mode, from, None);
    let join = if href.contains('?') { '&' } else { '?' };
    format!("{href}{join}retry={message}#latest")
}

fn whole_message_href(
    contact_id: i64,
    message_id: i64,
    q: &ConversationQuery,
    search: &str,
    mode: ConversationMode,
) -> String {
    let mut parts = query_parts(search, mode, q.from.as_deref());
    if let Some(before) = q.before.as_deref().filter(|b| thread_cursor(b).is_some()) {
        if !parts.is_empty() {
            parts.push('&');
        }
        parts.push_str(&format!("before={before}"));
    }
    if parts.is_empty() {
        format!("/conversations/{contact_id}/messages/{message_id}")
    } else {
        format!("/conversations/{contact_id}/messages/{message_id}?{parts}")
    }
}

/// The one obvious thing to do about a message that failed, if there is anything to do.
fn next_step(
    contact: i64,
    code: &str,
    booking: Option<i64>,
    retry: String,
) -> Option<(String, &'static str)> {
    if let Some(booking) = booking {
        return Some((format!("/calendar/bookings/{booking}"), "Open booking"));
    }
    match code {
        "no_consent" => Some((consent_href(contact), "Change consent")),
        "bad_address" | "bad_number" => Some((format!("/contacts/{contact}/edit"), "Edit contact")),
        // Nothing here sends to someone who said no.
        "opted_out" | "opted_out_at_provider" | "suppressed" => None,
        _ => Some((retry, "Try again")),
    }
}

/// `next_step` from a contact page, where "Try again" opens the conversation's reply box.
pub(crate) fn failed_step(
    contact: i64,
    message: i64,
    code: &str,
    booking: Option<i64>,
) -> Option<(String, &'static str)> {
    let retry = retry_href(contact, "", ConversationMode::All, None, message);
    next_step(contact, code, booking, retry)
}

/// A message that failed: red, with why, and its next step where there is one.
pub(crate) fn failed_notice(said: &str, step: Option<(String, &'static str)>) -> Markup {
    html! {
        div.notice.notice-danger.failed {
            (icon(ALERT))
            div.notice-body { span.notice-title { (said) } }
            @if let Some((href, label)) = step { a.btn.btn-sm href=(href) { (label) } }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn message_card(
    row: &db::ConversationMessage,
    me: &Person,
    contact: &db::Contact,
    open: &Open,
    viewer: bool,
    whole: &str,
    retry: String,
) -> Markup {
    let thread = &open.thread;
    let photos = open.photos.get(&row.id).map_or(&[][..], Vec::as_slice);
    // HighWest's own words for a text that came or went as a photo alone, once it shows one.
    let alone = row.body == WORDLESS[0] && photos.iter().any(|p| p.state == "kept");
    let failed = row.direction == "out" && row.state == "failed";
    let meta = message_meta(row, me, contact, &thread.names, &thread.time_zone);
    let writes = !viewer && me.agent.is_none() && contact.archived_at.is_none();
    html! {
        article class=(if row.direction == "in" { "card conv-message conv-in" } else { "card conv-message conv-out" }) {
            @if failed {
                (failed_notice(&meta, next_step(contact.id, &row.error_code, row.booking_id, retry).filter(|_| writes)))
            } @else {
                div.conv-meta {
                    span { (meta) }
                    @if !viewer && thread.first_unread == Some(row.id) { span.badge { "New" } }
                }
            }
            @if row.channel == "email" && !row.subject.is_empty() {
                h2.conv-subject {
                    (clean(&row.subject))
                    @if row.subject_len > 200 { "…" }
                }
            }
            @if !row.body.is_empty() && !alone {
                div.note-body.conv-body {
                    (clean_note(&row.body))
                    @if row.body_len > 500 { "…" }
                }
            }
            @if !photos.is_empty() {
                div.photos {
                    @for photo in photos {
                        @match photo.state.as_str() {
                            "kept" => a href=(photo_href(contact.id, photo.id)) { img.photo src=(photo_href(contact.id, photo.id)) alt="Photo" loading="lazy"; },
                            "waiting" => div.photo.t-meta { "Getting the photo. Open this page again in a minute." },
                            _ => div.t-meta { (photos::why(&photo.error)) },
                        }
                    }
                }
            }
            @if row.body_len > 500 {
                a.link-quiet href=(whole) { "Whole message" }
            }
            @if row.direction == "in"
                && let Some(flag) = message_flag(&row.flag, !row.sender_checked && row.channel == "email")
            {
                div.t-meta.flag { (flag) }
            }
            @if !viewer && row.state == "unconfirmed" {
                a.link-quiet href=(format!("/messages/{}", row.id)) { "Send again or skip" }
            }
        }
    }
}

struct Open {
    thread: db::ConversationThread,
    /// None for a viewer, who cannot write.
    composer: Option<Composer>,
    /// Cx Agent here, while it is on.
    cx: Option<cx::Thread>,
    /// Messages that carried a booking and didn't certainly go.
    booked: HashSet<i64>,
    /// The photos in the messages shown, by message.
    photos: HashMap<i64, Vec<Photo>>,
}

fn conversation_thread_markup(
    me: &Person,
    q: &ConversationQuery,
    id: i64,
    open: &Open,
    draft: Option<&Draft>,
) -> Markup {
    let thread = &open.thread;
    let viewer = me.role == crate::auth::Role::Viewer;
    let (search, mode) = normalized_query(q, viewer);
    let contact = &thread.contact;
    let title = display_name(contact);
    let list = list_href(&search, mode, q.from.as_deref());
    html! {
        section.conv-threadpane aria-label="Conversation" {
            a.btn.btn-sm.conv-back href=(list) { (icon(BACK)) "Conversations" }
            div.object-head.conv-head {
                span.tile.tile-40 { (initials(&contact.first_name, &contact.last_name, &title)) }
                div.object-id {
                    h2.t-page { (title) }
                    div.object-sub.t-meta {
                        @if let Some(email) = contact.email.as_ref().filter(|e| **e != title) { span.mono { (email) } }
                        @if let Some(phone) = contact.phone.as_deref().map(shown_phone).filter(|p| *p != title) { span.mono { (phone) } }
                    }
                }
                div.object-actions {
                    (thread_actions(id, q, &search, mode, thread, !viewer))
                    @if let Some(agent) = open.cx.as_ref().filter(|_| !viewer && contact.archived_at.is_none()) {
                        @let (action, label) = if agent.out { ("hand-back", "Hand back to agent") } else { ("pause", "Pause agent") };
                        form method="post" action=(action_href(id, action, q, &search, mode)) {
                            button.btn type="submit" { (label) }
                        }
                    }
                    a.btn href=(format!("/contacts/{id}")) { "Open contact" }
                }
            }
            @if let Some((at, message)) = thread.earlier {
                @let cursor = format!("{at}.{message}");
                div.pager.conv-earlier {
                    a.btn href=(thread_href(id, &search, mode, q.from.as_deref(), Some(&cursor))) { "Earlier" }
                }
            }
            div.conv-thread aria-label="Messages" {
                @for row in &thread.messages {
                    @let whole = whole_message_href(id, row.id, q, &search, mode);
                    @if row.direction == "in" {
                        div.conv-line {
                            span.tile.tile-32 { (initials(&contact.first_name, &contact.last_name, &title)) }
                            (message_card(row, me, contact, open, viewer, &whole, String::new()))
                        }
                    } @else {
                        (message_card(row, me, contact, open, viewer, &whole, retry_href(id, &search, mode, q.from.as_deref(), row.id)))
                        @if open.booked.contains(&row.id) { div.t-meta.flag { (cx::STANDS) } }
                    }
                }
            }
            @let note = open.cx.as_ref().and_then(|agent| agent.note.as_ref());
            @if let Some(line) = note.and_then(cx::Note::line) { (cx_ui::handed_off(line)) }
            @if viewer { p.t-meta { "You can read conversations but not reply." } }
            // No box for an agent: it would offer the answer past the limit that only a person gets.
            @if let Some(composer) = open.composer.as_ref().filter(|_| me.agent.is_none()) {
                // As Done: a reply from an older page settles nothing.
                (reply_box(me, contact, composer, (&action_href(id, "reply", q, &search, mode), &action_href(id, "photo", q, &search, mode)), thread.through.unwrap_or(0), draft, note))
            }
            span id="latest" {}
        }
    }
}

fn conversations_markup(
    me: &Person,
    h: &HeaderMap,
    q: &ConversationQuery,
    list: &ListData,
    selected: Option<(i64, &Open)>,
    draft: Option<&Draft>,
) -> Markup {
    let viewer = me.role == crate::auth::Role::Viewer;
    let (search, mode) = normalized_query(q, viewer);
    let body = html! {
        main class=(if selected.is_some() { "page page-wide conversations-page conv-has-thread" } else { "page page-wide conversations-page conv-no-thread" }) {
            div.conv-layout {
                (conversation_list(me, q, &list.rows, &list.names, list.next_from.as_deref(), selected.map(|(id, _)| id)))
                @if let Some((id, open)) = selected {
                    (conversation_thread_markup(me, q, id, open, draft))
                } @else {
                    section.conv-threadpane.conv-empty {}
                }
            }
        }
    };
    let back = if let Some((id, _)) = selected {
        thread_href(id, &search, mode, q.from.as_deref(), q.before.as_deref())
    } else {
        list_href(&search, mode, q.from.as_deref())
    };
    let selected_title = selected.map(|(_, open)| display_name(&open.thread.contact));
    let crumbs: Vec<(&str, &str)> = if let Some(title) = selected_title.as_deref() {
        vec![("Conversations", "/conversations"), (title, "")]
    } else {
        vec![("Conversations", "/conversations")]
    };
    shell(me, theme_of(h), &back, "Conversations", &crumbs, body)
}

async fn render_conversations(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    q: ConversationQuery,
) -> Response {
    if q.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    match load_list(s, me, &q).await {
        Ok(list) => conversations_markup(me, h, &q, &list, None, None).into_response(),
        Err(_) => oops(),
    }
}

pub async fn conversations(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<ConversationQuery>,
) -> Response {
    render_conversations(&s, &me, &h, q).await
}

async fn load_open(
    s: &AppState,
    me: &Person,
    id: i64,
    before: Option<(i64, i64)>,
) -> Result<Option<Open>, db::DbError> {
    let email = (me.role != crate::auth::Role::Viewer).then(|| me.email.clone());
    let now = now_ms();
    google::with(s, Seen::default(), move |c, google| {
        let Some(thread) = db::conversation_thread(c, id, before, email.as_deref())? else {
            return Ok(None);
        };
        let composer = match email {
            Some(_) => Some(Composer {
                context: db::reply_context(c, &thread.contact)?,
                text: send::reach(c, "text", &thread.contact, now)?,
                email: send::reach(c, "email", &thread.contact, now)?,
            }),
            None => None,
        };
        // An older page shows nothing about the newest message.
        let cx = match before {
            None => cx::thread(c, id, now, google)?,
            Some(_) => None,
        };
        let ids: Vec<i64> = thread.messages.iter().map(|m| m.id).collect();
        Ok(Some(Open {
            photos: photos::shown(c, &ids)?,
            thread,
            composer,
            cx,
            booked: cx::booked_unsent(c)?,
        }))
    })
    .await
}

async fn render_open(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    q: &ConversationQuery,
    id: i64,
    open: Open,
    draft: Option<&Draft<'_>>,
) -> Response {
    match load_list(s, me, q).await {
        Ok(list) => conversations_markup(me, h, q, &list, Some((id, &open)), draft).into_response(),
        Err(_) => oops(),
    }
}

/// A browser fetching a page before it is asked for, or drawing a preview: nobody has read it.
fn fetched_ahead(h: &HeaderMap) -> bool {
    ["sec-purpose", "purpose", "x-purpose", "x-moz"]
        .iter()
        .filter_map(|name| h.get(*name)?.to_str().ok())
        .any(|v| v.contains("prefetch") || v.contains("prerender") || v.contains("preview"))
}

pub async fn conversation_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
) -> Response {
    if q.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    let before = q.before.as_deref().and_then(thread_cursor);
    let open = match load_open(&s, &me, id, before).await {
        Ok(Some(open)) => open,
        Ok(None) => return not_found().await,
        Err(_) => return oops(),
    };
    if open.thread.contact.archived_at.is_some() {
        return Redirect::to(&format!("/contacts/{id}")).into_response();
    }
    // Opening the newest page reads it, for this person alone, once everything unread is on it.
    // The thread was loaded first, so what was new still says so; the list, loaded next, does not.
    if me.role != crate::auth::Role::Viewer
        && me.agent.is_none()
        && !fetched_ahead(&h)
        && open.thread.first_unread.is_some()
        && !unread_off_page(&open.thread)
        && let Some(through) = open.thread.through
    {
        let (email, now) = (me.email.clone(), now_ms());
        if s.db
            .call(move |c| db::mark_conversation_read(c, id, &email, through, now))
            .await
            .is_err()
        {
            return oops();
        }
    }
    let Some(message) = q.retry.filter(|_| open.composer.is_some()) else {
        return render_open(&s, &me, &h, &q, id, open, None).await;
    };
    let failed =
        s.db.call(move |c| Ok((db::failed_message(c, id, message)?, photos::of(c, message)?)));
    let (channel, subject, mut body, photo) = match failed.await {
        // A booking email's words hold a private link's place; the booking sends its own.
        Ok((Some((.., Some(booking))), _)) => {
            return Redirect::to(&format!("/calendar/bookings/{booking}")).into_response();
        }
        Ok((Some((channel, subject, body, None)), photo)) => (channel, subject, body, photo),
        Ok((None, _)) => return render_open(&s, &me, &h, &q, id, open, None).await,
        Err(_) => return oops(),
    };
    if photo.is_some() && body == WORDLESS[0] {
        body.clear();
    }
    let draft = Draft {
        problem: String::new(),
        channel: &channel,
        subject: &subject,
        body: &body,
        book: false,
        photo,
    };
    render_open(&s, &me, &h, &q, id, open, Some(&draft)).await
}

#[derive(Deserialize)]
pub struct ReplyForm {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    after: i64,
    through: i64,
    /// The email in that the box answers.
    answers: Option<i64>,
    /// The addresses the box named.
    #[serde(default)]
    to_text: String,
    #[serde(default)]
    to_email: String,
    #[serde(default)]
    seen: String,
    /// The Cx Agent turn whose booking goes with this reply, where its box was ticked.
    book: Option<i64>,
    /// The photo added to it.
    photo: Option<i64>,
}

/// The conversation again, with why the reply was not sent and everything typed.
async fn refused(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    q: ConversationQuery,
    id: i64,
    f: &ReplyForm,
    problem: String,
) -> Response {
    // The newest page: that is what the next try is written after.
    let q = ConversationQuery { before: None, ..q };
    let open = match load_open(s, me, id, None).await {
        Ok(Some(open)) => open,
        Ok(None) => return not_found().await,
        Err(_) => return oops(),
    };
    let photo = match f.photo {
        Some(photo) => {
            s.db.call(move |c| Ok(photos::usable(c, id, photo)?.then_some(photo)))
                .await
        }
        None => Ok(None),
    };
    let Ok(photo) = photo else {
        return oops();
    };
    let again = !problem.is_empty();
    let draft = Draft {
        photo,
        problem,
        channel: &f.channel,
        subject: &f.subject,
        body: &f.body,
        book: f.book.is_some(),
    };
    let mut res = render_open(s, me, h, &q, id, open, Some(&draft)).await;
    if again && res.status() == StatusCode::OK {
        *res.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    res
}

/// A person replies by email or text. It is the contact page's own send (the same checks, the
/// same outbox); nothing here calls a provider.
pub async fn reply(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
    Form(mut f): Form<ReplyForm>,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "You can see conversations but not change them.",
        );
    }
    if q.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    let (answers, book, now) = (f.answers, f.book, now_ms());
    let words = clean_note(&f.body);
    let found =
        s.db.call(move |c| {
            let Some(contact) = db::contact(c, id)? else {
                return Ok(None);
            };
            let answered = match answers {
                Some(m) => db::email_in_subject(c, id, m)?.map(|subject| (m, subject)),
                None => None,
            };
            let texts_out: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM opt_outs WHERE channel = 'text' AND address = ?1 AND state = 'out')",
                [&contact.phone],
                |r| r.get(0),
            )?;
            let books = match (book, cx::note(c, id, now)?) {
                (Some(turn), Some(cx::Note::Draft { book: Some((t, label)), .. })) if t == turn => {
                    Some((turn, label))
                }
                _ => None,
            };
            let gone = match (book, &books) {
                (Some(turn), None) => cx::drafted(c, id, turn)?,
                _ => None,
            };
            let claims = cx::claims_unmade(c, id, &words, book)?;
            let booked = match book {
                Some(turn) => cx::booked(c, id, turn)?,
                None => false,
            };
            Ok(Some((contact, answered, texts_out, books, gone, claims, booked)))
        })
        .await;
    let (contact, answered, texts_out, books, gone, claims, booked) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return not_found().await,
        Err(_) => return oops(),
    };
    // A customer is never told they are booked when nothing is.
    if claims {
        let why =
            "Not sent. The words say it is booked, so tick the box to book it or change them.";
        return refused(&s, &me, &h, q, id, &f, why.to_owned()).await;
    }
    let text = f.channel == "text";
    let photo = f.photo;
    let mut body = clean_note(&f.body);
    // Words of a suggestion that no longer stands may say "booked": left in the box as they
    // were, one more press would send them with nothing booked.
    let stale = gone.is_some_and(|words| clean_note(&words) == body);
    // A reply to an email takes that email's subject; otherwise it is the one typed.
    let (typed, subject) = match answered.as_ref().and_then(|(_, s)| reply_subject(s)) {
        Some(re) => (re.clone(), re),
        None => (f.subject.clone(), send::one_line(&f.subject, 200)),
    };
    let problem = if contact.archived_at.is_some() {
        Some("Not sent. This contact is archived.")
    } else if !send::CHANNELS.contains(&f.channel.as_str()) {
        Some("Choose Text or Email.")
    } else if !text && photo.is_some() {
        Some("A photo can only go by text. Choose Text, or remove the photo.")
    } else if text && photo.is_some() && body.is_empty() {
        None
    } else if text {
        text_problem(&f.body, &body)
    } else {
        email_problem(&typed, &subject, &body)
    };
    if let Some(problem) = problem {
        return refused(&s, &me, &h, q, id, &f, problem.to_owned()).await;
    }
    let (search, mode) = normalized_query(&q, false);
    let back = thread_href(id, &search, mode, q.from.as_deref(), q.before.as_deref());
    if text && f.seen != "1" {
        if book.is_some() && books.is_none() {
            if stale {
                f.body.clear();
            }
            let nothing = if booked {
                "Not sent. It was already booked."
            } else {
                "Not sent and nothing booked."
            };
            let why = format!("{nothing} {}", cx::NO_LONGER);
            return refused(&s, &me, &h, q, id, &f, why).await;
        }
        let ask = TextConfirm {
            contact: &contact,
            texts_out,
            body: &body,
            action: &action_href(id, "reply", &q, &search, mode),
            fields: html! {
                (shown_fields(Some(f.after), f.through))
                input type="hidden" name="channel" value="text";
                // The number the box named, so Send refuses if it has changed since.
                input type="hidden" name="to_text" value=(f.to_text);
                @if let Some(photo) = photo {
                    input type="hidden" name="photo" value=(photo);
                    img.photo src=(photo_href(id, photo)) alt="The photo to send";
                }
                @if let Some((turn, label)) = &books { (cx_ui::booking_choice(*turn, label, true)) }
            },
            back: &back,
            list: (
                "Conversations",
                &list_href(&search, mode, q.from.as_deref()),
            ),
        };
        return text_confirm(&me, &h, ask).into_response();
    }
    if photo.is_some() && body.is_empty() {
        body = WORDLESS[0].to_owned();
    }
    let mut shown = send::Shown {
        after: Some(f.after),
        through: f.through,
        to: Some(if text { &f.to_text } else { &f.to_email }.clone()),
        answers: answered.filter(|_| !text).map(|(m, _)| m),
    };
    let actor = actor_of(&me);
    let channel = if text { "text" } else { "email" };
    let queued = google::with(&s, Seen::fresh(), move |c, google| {
        let subject = (!text).then_some(subject.as_str());
        // Booked and queued together: where either is refused, neither happens.
        let both = db::unit(c)?;
        if let Some(turn) = book
            && let Err(why) = cx::take_booking(&both, id, turn, now, google)?
        {
            return Ok(Err(format!("Not sent and nothing booked. {why}")));
        }
        // A photo that has not gone yet makes this a new text, whatever its words.
        if let Some(photo) = photo
            && photos::unsent(&both, id, photo)?
        {
            shown.after = None;
        }
        let queued = send::queue_person(&both, channel, id, subject, &body, &actor, &shown, now)?;
        Ok(match queued {
            Ok(message) => {
                if let Some(photo) = photo
                    && !photos::attach(&both, id, photo, message)?
                {
                    return Ok(Err("Not sent. The photo is gone. Add it again.".to_owned()));
                }
                if let Some(turn) = book {
                    cx::booked_with(&both, turn, message)?;
                }
                both.commit()?;
                Ok(message)
            }
            Err(r) if book.is_some() => Err(format!(
                "{} {}.",
                if booked {
                    "Not sent. It was already booked."
                } else {
                    "Not sent and nothing booked."
                },
                send::reason(channel, r.code())
            )),
            Err(r) => Err(format!("Not sent. {}.", send::reason(channel, r.code()))),
        })
    })
    .await;
    match queued {
        Ok(Ok(message)) => {
            s.outbox.notify_one();
            let list = q.from.as_deref();
            let href = thread_href(id, &search, mode, list, None);
            let join = if href.contains('?') { '&' } else { '?' };
            // `sent` makes the address new, so the page loads again even from `#latest`.
            Redirect::to(&format!("{href}{join}sent={message}#latest")).into_response()
        }
        Ok(Err(why)) => {
            if stale {
                f.body.clear();
            }
            refused(&s, &me, &h, q, id, &f, why).await
        }
        Err(_) => oops(),
    }
}

/// One field of a posted form, None once it is past `most`; the rest is read and let go, so the
/// browser hears why instead of a cut connection.
async fn field_of(mut field: Field<'_>, most: usize) -> Result<Option<Vec<u8>>, MultipartError> {
    let mut bytes = Vec::new();
    let mut over = false;
    while let Some(piece) = field.chunk().await? {
        over |= bytes.len() + piece.len() > most;
        if !over {
            bytes.extend_from_slice(&piece);
        }
    }
    Ok((!over).then_some(bytes))
}

/// A photo chosen for a reply, or taken out of it again. Nothing is sent: the conversation comes
/// back with what was typed and the photo beside it.
pub async fn add_photo(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
    form: Result<Multipart, MultipartRejection>,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "You can see conversations but not change them.",
        );
    }
    if q.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    let mut form = match form {
        Ok(form) => form,
        Err(e) => return bare(e.status(), "That couldn't be read. Try again."),
    };
    let mut typed: HashMap<String, String> = HashMap::new();
    let mut file = None;
    let unread = |e: MultipartError| bare(e.status(), "That couldn't be read. Try again.");
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => return unread(e),
        };
        let name = field.name().unwrap_or("").to_owned();
        let most = if name == "file" {
            photos::MAX_OUT
        } else {
            64 * 1024
        };
        let value = match field_of(field, most).await {
            Ok(value) => value,
            Err(e) => return unread(e),
        };
        if name == "file" {
            file = Some(value);
        } else if typed.len() < 20 {
            let value = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
            typed.insert(name, value);
        }
    }
    let mut take = |name: &str| typed.remove(name).unwrap_or_default();
    let mut f = ReplyForm {
        channel: take("channel"),
        subject: take("subject"),
        body: take("body"),
        after: 0,
        through: 0,
        answers: None,
        to_text: String::new(),
        to_email: String::new(),
        seen: String::new(),
        book: take("book").parse().ok(),
        photo: take("photo").parse().ok(),
    };
    if !take("drop").is_empty() {
        if let Some(photo) = f.photo.take()
            && s.db
                .call(move |c| photos::drop_unsent(c, id, photo))
                .await
                .is_err()
        {
            return oops();
        }
        return refused(&s, &me, &h, q, id, &f, String::new()).await;
    }
    let added = match file {
        None => Ok(Err("Choose a photo first.")),
        Some(None) => Ok(Err("That photo is over 1 MB. Choose a smaller one.")),
        Some(Some(bytes)) if bytes.is_empty() => Ok(Err("Choose a photo first.")),
        Some(Some(bytes)) => {
            s.db.call(move |c| {
                if db::contact(c, id)?.is_none_or(|k| k.archived_at.is_some()) {
                    return Ok(Err("Not added. This contact is archived."));
                }
                photos::add(c, id, &bytes, now_ms())
            })
            .await
        }
    };
    match added {
        Ok(Ok(photo)) => {
            f.photo = Some(photo);
            refused(&s, &me, &h, q, id, &f, String::new()).await
        }
        Ok(Err(why)) => refused(&s, &me, &h, q, id, &f, why.to_owned()).await,
        Err(_) => oops(),
    }
}

pub async fn whole_message_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path((contact_id, message_id)): Path<(i64, i64)>,
    Query(q): Query<ConversationQuery>,
) -> Response {
    let found = match s
        .db
        .call(move |c| db::conversation_whole_message(c, contact_id, message_id))
        .await
    {
        Ok(found) => found,
        Err(_) => return oops(),
    };
    let Some(db::WholeConversation {
        contact,
        message: row,
        names,
        time_zone: zone,
    }) = found
    else {
        return not_found().await;
    };
    if contact.archived_at.is_some() {
        return Redirect::to(&format!("/contacts/{contact_id}")).into_response();
    }
    let title = display_name(&contact);
    let viewer = me.role == crate::auth::Role::Viewer;
    let (search, mode) = normalized_query(&q, viewer);
    let back = thread_href(
        contact_id,
        &search,
        mode,
        q.from.as_deref(),
        q.before.as_deref(),
    );
    let meta = message_meta(&row, &me, &contact, &names, &zone);
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Whole message" } }
            article.card.conv-message.conv-whole {
                div.conv-meta { span { (meta) } }
                @if row.channel == "email" && !row.subject.is_empty() { h2.conv-subject { (row.subject) } }
                div.note-body.conv-body { (clean_note(&row.body)) }
            }
        }
    };
    shell(
        &me,
        theme_of(&h),
        &back,
        "Whole message",
        &[
            ("Conversations", "/conversations"),
            (&title, &back),
            ("Whole message", ""),
        ],
        body,
    )
    .into_response()
}

#[derive(Deserialize)]
pub struct ReadForm {
    through: i64,
    /// Done only: the newest reply that didn't go, as the page showed it.
    #[serde(default)]
    failed: i64,
    /// Done only: how many messages were waiting to be settled.
    open: Option<i64>,
}

async fn settle(
    s: &AppState,
    me: &Person,
    id: i64,
    q: ConversationQuery,
    form: ReadForm,
    done: bool,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "You can see conversations but not change them.",
        );
    }
    let email = me.email.clone();
    let now = now_ms();
    let result = if done {
        s.db.call(move |c| match form.open {
            Some(shown) if db::open_replies(c, id, form.through)? > shown => {
                Ok(ConversationSettle::BadThrough)
            }
            _ => db::finish_conversation(c, id, &email, form.through, form.failed, now),
        })
        .await
    } else {
        s.db.call(move |c| db::mark_conversation_read(c, id, &email, form.through, now))
            .await
    };
    match result {
        Ok(ConversationSettle::Yes) => {
            let (_, mode) = normalized_query(&q, false);
            Redirect::to(&thread_href(
                id,
                &q.q.trim().chars().take(100).collect::<String>(),
                mode,
                q.from.as_deref(),
                q.before.as_deref(),
            ))
            .into_response()
        }
        Ok(ConversationSettle::Missing) => not_found().await,
        Ok(ConversationSettle::BadThrough) => bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "This page is out of date. Go back and reload it.",
        ),
        Err(_) => oops(),
    }
}

pub async fn mark_read(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
    Form(form): Form<ReadForm>,
) -> Response {
    settle(&s, &me, id, q, form, false).await
}

pub async fn finish(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
    Form(form): Form<ReadForm>,
) -> Response {
    settle(&s, &me, id, q, form, true).await
}

/// Pause agent, or Hand back to agent.
async fn set_agent(
    s: &AppState,
    me: &Person,
    id: i64,
    q: ConversationQuery,
    pause: bool,
) -> Response {
    if !me.role.can_write() {
        return bare(
            StatusCode::FORBIDDEN,
            "You can see conversations but not change them.",
        );
    }
    let actor = format!("person:{}", me.email);
    let now = now_ms();
    match s
        .db
        .call(move |c| cx::set_paused(c, id, pause, &actor, now))
        .await
    {
        Ok(true) => {
            let (search, mode) = normalized_query(&q, false);
            // The newest page: that is where the agent's state shows.
            Redirect::to(&thread_href(id, &search, mode, q.from.as_deref(), None)).into_response()
        }
        Ok(false) => not_found().await,
        Err(_) => oops(),
    }
}

pub async fn pause_agent(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
) -> Response {
    set_agent(&s, &me, id, q, true).await
}

pub async fn hand_back(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<ConversationQuery>,
) -> Response {
    set_agent(&s, &me, id, q, false).await
}

/// The open conversation as `me` is shown it, for the test in `web`.
#[cfg(test)]
pub(crate) fn thread_html(c: &rusqlite::Connection, me: &Person, id: i64) -> String {
    let thread = db::conversation_thread(c, id, None, None).unwrap().unwrap();
    let composer = Composer {
        context: db::reply_context(c, &thread.contact).unwrap(),
        text: send::reach(c, "text", &thread.contact, now_ms()).unwrap(),
        email: send::reach(c, "email", &thread.contact, now_ms()).unwrap(),
    };
    let open = Open {
        thread,
        composer: Some(composer),
        cx: None,
        booked: HashSet::new(),
        photos: HashMap::new(),
    };
    conversation_thread_markup(me, &ConversationQuery::default(), id, &open, None).into_string()
}
