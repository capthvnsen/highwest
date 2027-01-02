//! Contacts, then Group messages: choosing who, writing, testing, the last page before it goes,
//! and how it went. Admins only, and never an agent acting for one.

use crate::auth::{Person, Role};
use crate::cx_ui::thousands;
use crate::groups::{self, Confirmed, Group, Who};
use crate::setup::{not_sent, queue_test};
use crate::web::{
    ALERT, actor_label, actor_of, bare, clean, clean_note, icon, oops, shell, shell_tabbed,
    tag_name, theme_of, title_of, url_encode,
};
use crate::workflow_ui::{EMAIL_CSP, design_words, fillable};
use crate::{AppState, db, design, fields, now_ms, send, texts, time};
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;
type Fields = HashMap<String, String>;

fn refused(me: &Person) -> Option<Response> {
    (me.role != Role::Admin || me.agent.is_some()).then(|| {
        bare(
            StatusCode::FORBIDDEN,
            "Only an admin can send group messages.",
        )
    })
}

fn gone() -> Response {
    bare(StatusCode::NOT_FOUND, "This group message doesn't exist.")
}

/// The page that starts one, for the people a contact list shows.
pub(crate) fn new_path(channel: &str, q: &str, tag: &str, owner: &str) -> String {
    let parts: Vec<String> = [
        ("channel", channel),
        ("q", q),
        ("tag", tag),
        ("owner", owner),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| format!("{k}={}", url_encode(v)))
    .collect();
    if parts.is_empty() {
        "/groups/new".into()
    } else {
        format!("/groups/new?{}", parts.join("&"))
    }
}

fn count(n: i64) -> String {
    thousands(n.max(0) as usize)
}

fn people(n: i64) -> String {
    format!("{} {}", count(n), if n == 1 { "person" } else { "people" })
}

fn noun(channel: &str) -> &'static str {
    if channel == "text" { "text" } else { "email" }
}

fn notice(words: &str, action: Option<(&str, &str)>) -> Markup {
    html! {
        div.notice.notice-danger role="alert" {
            (icon(ALERT))
            div.notice-body { span.notice-title { (words) } }
            @if let Some((href, label)) = action { a.btn href=(href) { (label) } }
        }
    }
}

fn blocked_notice(code: Option<&str>, channel: &str) -> Markup {
    let settings = match code {
        Some("address") => "/settings",
        _ if channel == "text" => "/settings/texts",
        _ => "/settings/email",
    };
    html! { @if let Some(code) = code { (notice(groups::why_words(code), Some((settings, "Open Settings")))) } }
}

/// The filters in words, as "Contacts tagged past customer".
fn filter_words(g: &Group, staff: &[db::StaffRow]) -> String {
    let mut out = match g.tag.as_str() {
        "" => "Contacts".to_owned(),
        tag => format!("Contacts tagged \u{201c}{tag}\u{201d}"),
    };
    if !g.q.is_empty() {
        out += &format!(" that match \u{201c}{}\u{201d}", g.q);
    }
    match g.owner.as_str() {
        "" => {}
        "__none" => out += ", with no owner",
        email => {
            let name = staff.iter().find(|p| p.email == email);
            out += &format!(", owned by {}", name.map_or(email, |p| p.name.as_str()));
        }
    }
    if out == "Contacts" {
        "Every contact".into()
    } else {
        out
    }
}

fn left_list(channel: &str, left: impl Iterator<Item = (String, i64)>) -> Markup {
    html! {
        ul.plain-list {
            @for (code, n) in left { li { (count(n)) " · " (groups::left_words(channel, &code)) } }
        }
    }
}

fn who_markup(g: &Group, who: &Who) -> Markup {
    let left: i64 = who.left_out.iter().map(|l| l.1).sum();
    html! {
        p { strong { (people(who.ids.len() as i64)) } " will get this " (noun(&g.channel)) "." }
        @if left > 0 {
            p { (count(left)) " left out:" }
            (left_list(&g.channel, who.left_out.iter().map(|(code, n)| ((*code).to_owned(), *n))))
        }
    }
}

/// A place in the group, the name of the contact there, and the message as they would get it.
type Shown = (usize, String, Result<send::Written, &'static str>);

// ---- Writing one ------------------------------------------------------------------------------

/// Everything a draft's page shows, read in one go.
struct Draft {
    who: Who,
    tags: Vec<String>,
    staff: Vec<db::StaffRow>,
    values: String,
    blocked: Option<&'static str>,
    shown: Option<Shown>,
    me: String,
}

/// The `n`th person of the group, and the message as they would get it.
fn shown(c: &Connection, g: &Group, who: &Who, n: usize) -> rusqlite::Result<Option<Shown>> {
    let n = n.checked_rem(who.ids.len()).unwrap_or(0);
    let Some(k) = who
        .ids
        .get(n)
        .map(|id| db::contact(c, *id))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    let name = title_of(
        &k.first_name,
        &k.last_name,
        k.email.as_deref(),
        k.phone.as_deref(),
    );
    Ok(Some((n, name, groups::written(c, g, &k)?)))
}

fn load_draft(c: &Connection, g: &Group, n: usize, me: &str) -> rusqlite::Result<Draft> {
    let who = groups::who(c, g)?;
    let mut named = vec!["{full_name}".to_owned(), "{phone}".into(), "{email}".into()];
    named.extend(
        fields::active(c)?
            .iter()
            .map(|f| format!("{{{}}}", f.input())),
    );
    named.extend(
        send::business_values(c)?
            .iter()
            .map(|(name, _)| format!("{{{}{name}}}", fields::BUSINESS)),
    );
    let me = if g.channel == "text" {
        c.query_row(
            "SELECT coalesce((SELECT mobile FROM staff WHERE email = ?1), '')",
            [me],
            |r| r.get(0),
        )?
    } else {
        me.to_owned()
    };
    Ok(Draft {
        tags: db::tags_in_use(c)?,
        staff: db::staff_list(c)?,
        values: fillable(&serde_json::Value::Null, &named),
        blocked: groups::blocked(c, &g.channel)?,
        shown: if g.id == 0 {
            None
        } else {
            shown(c, g, &who, n)?
        },
        who,
        me,
    })
}

fn who_fields(g: &Group, d: &Draft) -> Markup {
    html! {
        div.field {
            label for="tag" { "Tag" }
            select.select id="tag" name="tag" {
                option value="" selected[g.tag.is_empty()] { "Any tag or none" }
                @if !g.tag.is_empty() && !d.tags.contains(&g.tag) { option value=(g.tag) selected { (g.tag) } }
                @for tag in &d.tags { option value=(tag) selected[*tag == g.tag] { (tag) } }
            }
        }
        @if d.staff.len() > 1 || !g.owner.is_empty() {
            div.field {
                label for="owner" { "Owner" }
                select.select id="owner" name="owner" {
                    option value="" selected[g.owner.is_empty()] { "Everyone" }
                    option value="__none" selected[g.owner == "__none"] { "Unassigned" }
                    @for p in &d.staff { option value=(p.email) selected[p.email == g.owner] { (p.name) } }
                }
            }
        }
        div.field {
            label for="q" { "Search (optional)" }
            input.input id="q" name="q" type="search" autocomplete="off" maxlength="200" value=(g.q) aria-describedby="q_help";
            span.t-meta id="q_help" { "A name, company, email or number, as in Contacts." }
        }
    }
}

fn word_fields(g: &Group, d: &Draft) -> Markup {
    html! {
        @if g.channel == "email" {
            div.field {
                label for="subject" { "Subject" }
                input.input id="subject" name="subject" type="text" required autocomplete="off" maxlength="200" value=(g.subject);
            }
            div.field {
                label for="layout" { "Look" }
                select.select id="layout" name="layout" {
                    option value="plain" selected[!g.designed] { "Plain" }
                    option value="designed" selected[g.designed] { "Designed" }
                }
            }
        }
        div.field {
            label for="body" { "Message" }
            textarea.textarea id="body" name="body" required rows="8" maxlength=(if g.channel == "text" { 1600 } else { 10_000 }) aria-describedby="body_help" { "\n" (g.body) }
            span.t-meta id="body_help" { "Values you can use: " (d.values) }
        }
        @if g.channel == "email" {
            (design_words(""))
            details.original open[!g.preview.is_empty()] {
                summary { "Preview text for a designed email" }
                div.field {
                    label for="preview" { "Preview text (optional)" }
                    input.input id="preview" name="preview" type="text" autocomplete="off" maxlength=(design::PREVIEW_MAX) value=(g.preview);
                    span.t-meta { "Inboxes show it after the subject." }
                }
            }
        }
    }
}

/// The message as one person gets it. The unsubscribe link is theirs, so it is only named.
fn message_markup(g: &Group, n: usize, w: &send::Written) -> Markup {
    html! {
        @if g.channel == "text" {
            p.msg-body { (w.body) }
            p.t-meta { "Text, " (texts::length_words(&w.body)) }
        } @else {
            p { "Subject: " strong { (w.subject) } }
            @if w.design.is_some() {
                iframe src=(format!("/groups/{}/frame?n={n}", g.id)) title="The email" width="100%" height="600" frameborder="0" sandbox="" {}
            } @else {
                p.msg-body { (w.body) }
                p.t-meta { "An unsubscribe link follows." }
            }
        }
    }
}

/// What is wrong on the page: about the words, or about the test, with the address typed for it.
#[derive(Default)]
struct Wrong {
    words: Option<String>,
    test: Option<(String, String)>,
}

fn draft_markup(g: &Group, d: &Draft, wrong: &Wrong, tested: bool) -> Markup {
    let text = g.channel == "text";
    let action = if g.id == 0 {
        "/groups".to_owned()
    } else {
        format!("/groups/{}", g.id)
    };
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { (if text { "Group text" } else { "Group email" }) } }
            (blocked_notice(d.blocked, &g.channel))
            @if let Some(words) = &wrong.words { (notice(words, None)) }
            @if g.id == 0 {
                div {
                    nav.seg aria-label="Send as" {
                        a href=(new_path("", &g.q, &g.tag, &g.owner)) aria-current=[(!text).then_some("page")] { "Email" }
                        a href=(new_path("text", &g.q, &g.tag, &g.owner)) aria-current=[text.then_some("page")] { "Text" }
                    }
                }
            }
            form.stack method="post" action=(action) {
                @if g.id == 0 { input type="hidden" name="channel" value=(g.channel); }
                section.card.section {
                    div.section-head { h2.t-section { "Who gets it" } }
                    (who_fields(g, d))
                    (who_markup(g, &d.who))
                    p.t-meta { "Save to count again after a change." }
                }
                section.card.section {
                    div.section-head { h2.t-section { "What it says" } }
                    (word_fields(g, d))
                    p.t-meta {
                        @if text { "\u{201c}Reply STOP to opt out.\u{201d} is added unless you say it." }
                        @else { "Your postal address and an unsubscribe link are added." }
                    }
                }
                div.form-actions { button.btn.btn-primary type="submit" { "Save and preview" } }
            }
            @if g.id != 0 {
                section.card.section id="preview-card" {
                    div.section-head { h2.t-section { "Preview" } }
                    @match &d.shown {
                        None => p { "Nobody in this group can get it, so there is nobody to show it for." },
                        Some((n, name, written)) => {
                            p.t-meta { "As " (name) " gets it." }
                            @match written {
                                Ok(w) => (message_markup(g, *n, w)),
                                Err(why) => p.step-problem role="alert" { (why) },
                            }
                            @if d.who.ids.len() > 1 {
                                div { a.btn href=(format!("/groups/{}?n={}#preview-card", g.id, n + 1)) { "Show someone else" } }
                            }
                            form.stack-sm method="post" action=(format!("/groups/{}/test?n={n}", g.id)) {
                                div.field {
                                    label for="to" { "Send a test to yourself" }
                                    input.input id="to" name="to" type=(if text { "tel" } else { "email" }) required maxlength="254" value=(wrong.test.as_ref().map_or(&d.me, |t| &t.0)) aria-invalid=[wrong.test.is_some().then_some("true")] aria-describedby="to_help";
                                    span.t-meta id="to_help" { "It says what " (name) " would read. An address that isn't in Contacts is added there as Setup test." }
                                }
                                @if let Some((_, said)) = &wrong.test { p.step-problem role="alert" { (said) } }
                                @if tested { p role="status" { "Test on its way." } }
                                div.form-actions { button.btn type="submit" { "Send test" } }
                            }
                        }
                    }
                }
                div.form-actions {
                    a.btn.btn-primary href=(format!("/groups/{}/confirm", g.id)) { "Next: check and send" }
                }
                form method="post" action=(format!("/groups/{}/delete", g.id)) { button.btn type="submit" { "Delete draft" } }
            }
        }
    }
}

fn frame_page(me: &Person, h: &HeaderMap, here: &str, title: &str, body: Markup) -> Markup {
    // The list is a tab of Contacts; one message's pages keep the way back.
    if here == "/groups" {
        let tabs = crate::contacts_ui::tabs(me, here);
        return shell_tabbed(me, theme_of(h), here, title, "Contacts", &tabs, body);
    }
    let mut crumbs = vec![("Contacts", "/contacts"), ("Group messages", "/groups")];
    crumbs.push((title, here));
    shell(me, theme_of(h), here, title, &crumbs, body)
}

async fn draft_page(
    s: &AppState,
    me: &Person,
    h: &HeaderMap,
    g: Group,
    n: usize,
    wrong: Wrong,
    tested: bool,
) -> Response {
    let (email, group) = (me.email.clone(), g.clone());
    let d = s.db.call(move |c| load_draft(c, &group, n, &email)).await;
    let Ok(d) = d else {
        return oops();
    };
    let status = if wrong.words.is_some() || wrong.test.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let here = match g.id {
        0 => new_path(&g.channel, &g.q, &g.tag, &g.owner),
        id => format!("/groups/{id}"),
    };
    let title = if g.id == 0 {
        "New group message"
    } else {
        "Draft"
    };
    (
        status,
        frame_page(me, h, &here, title, draft_markup(&g, &d, &wrong, tested)),
    )
        .into_response()
}

/// A draft from a form or a link. Its channel is set once, when it is made.
fn read(f: &Fields, me: &Person) -> Group {
    let get = |k: &str| f.get(k).map_or("", String::as_str);
    let line = |k: &str| clean(get(k)).chars().take(200).collect::<String>();
    Group {
        channel: if get("channel") == "text" {
            "text"
        } else {
            "email"
        }
        .into(),
        q: line("q"),
        tag: tag_name(get("tag")),
        owner: match get("owner") {
            "mine" => me.email.clone(),
            _ => line("owner"),
        },
        subject: clean(get("subject")),
        preview: clean(get("preview")),
        body: clean_note(get("body")),
        designed: get("layout") == "designed",
        ..Default::default()
    }
}

pub async fn new_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(f): Query<Fields>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    draft_page(&s, &me, &h, read(&f, &me), 0, Wrong::default(), false).await
}

enum Saved {
    Yes(i64),
    Wrong(Box<Group>, &'static str),
    Gone,
}

async fn save_draft(s: &AppState, me: &Person, h: &HeaderMap, id: i64, f: Fields) -> Response {
    if let Some(no) = refused(me) {
        return no;
    }
    let (mut g, actor) = (read(&f, me), actor_of(me));
    let saved =
        s.db.call(move |c| {
            if id != 0 {
                let Some(old) = groups::get(c, id)? else {
                    return Ok(Saved::Gone);
                };
                (g.id, g.channel) = (id, old.channel);
            }
            // Not connected yet is said on the page, and stops it at the end.
            if groups::blocked(c, &g.channel)? != Some("no_connection")
                && let Some(p) = groups::problem(c, &g)?
            {
                return Ok(Saved::Wrong(Box::new(g), p));
            }
            // One that went meanwhile shows as it is.
            Ok(Saved::Yes(
                groups::save(c, &g, &actor, now_ms())?.unwrap_or(id),
            ))
        })
        .await;
    match saved {
        Ok(Saved::Yes(id)) => Redirect::to(&format!("/groups/{id}#preview-card")).into_response(),
        Ok(Saved::Wrong(g, p)) => {
            let wrong = Wrong {
                words: Some(p.to_owned()),
                test: None,
            };
            draft_page(s, me, h, *g, 0, wrong, false).await
        }
        Ok(Saved::Gone) => gone(),
        Err(_) => oops(),
    }
}

pub async fn create(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<Fields>,
) -> Response {
    save_draft(&s, &me, &h, 0, f).await
}

pub async fn save(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Fields>,
) -> Response {
    save_draft(&s, &me, &h, id, f).await
}

#[derive(Default, Deserialize)]
pub struct PageQuery {
    /// Which person of the group the preview is for.
    #[serde(default)]
    n: usize,
    saved: Option<String>,
}

/// The designed email itself, shut in as a workflow's is.
pub async fn frame(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let found =
        s.db.call(move |c| {
            let Some(g) = groups::get(c, id)? else {
                return Ok(None);
            };
            shown(c, &g, &groups::who(c, &g)?, q.n)
        })
        .await;
    match found {
        Ok(Some((
            _,
            _,
            Ok(send::Written {
                design: Some(email),
                ..
            }),
        ))) => (
            [(header::CONTENT_SECURITY_POLICY, EMAIL_CSP)],
            Html(email.html(None, &format!("{}/u/sample", s.origin))),
        )
            .into_response(),
        Ok(_) => gone(),
        Err(_) => oops(),
    }
}

pub async fn send_test(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
    Form(f): Form<Fields>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let to = f.get("to").map_or(String::new(), |v| clean(v));
    let (who, typed, n) = (me.clone(), to.clone(), q.n);
    let tried =
        s.db.call(move |c| {
            let Some(g) = groups::get(c, id)?.filter(|g| g.state == "draft") else {
                return Ok(None);
            };
            let said = if let Some(code) = groups::blocked(c, &g.channel)? {
                Some(groups::why_words(code).to_owned())
            } else {
                match shown(c, &g, &groups::who(c, &g)?, n)? {
                    Some((_, _, Ok(w))) => {
                        let tried = queue_test(c, &who, &g.channel, &typed, Some(&w), now_ms())?;
                        not_sent(&g.channel, &tried)
                    }
                    Some((_, _, Err(why))) => Some(why.to_owned()),
                    None => Some("Nobody in this group can get it.".to_owned()),
                }
            };
            Ok(Some((g, said)))
        })
        .await;
    match tried {
        Ok(Some((_, None))) => {
            s.outbox.notify_one();
            Redirect::to(&format!("/groups/{id}?n={n}&saved=test#preview-card")).into_response()
        }
        Ok(Some((g, Some(said)))) => {
            let wrong = Wrong {
                words: None,
                test: Some((to, said)),
            };
            draft_page(&s, &me, &h, g, n, wrong, false).await
        }
        Ok(None) => gone(),
        Err(_) => oops(),
    }
}

pub async fn delete(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    match s.db.call(move |c| groups::delete(c, id)).await {
        Ok(_) => Redirect::to("/groups").into_response(),
        Err(_) => oops(),
    }
}

// ---- The last page ----------------------------------------------------------------------------

struct Last {
    g: Group,
    who: Who,
    staff: Vec<db::StaffRow>,
    from: String,
    takes: String,
    blocked: Option<&'static str>,
    problem: Option<&'static str>,
    seen: String,
    shown: Option<Shown>,
}

fn load_last(c: &Connection, id: i64) -> rusqlite::Result<Option<Last>> {
    let Some(g) = groups::get(c, id)?.filter(|g| g.state == "draft") else {
        return Ok(None);
    };
    let who = groups::who(c, &g)?;
    let blocked = groups::blocked(c, &g.channel)?;
    Ok(Some(Last {
        staff: db::staff_list(c)?,
        from: groups::sender(c, &g.channel)?.map_or(String::new(), |s| s.1),
        takes: groups::takes(c, &g.channel, who.ids.len() as i64, now_ms())?,
        problem: match blocked {
            None => groups::problem(c, &g)?,
            Some(_) => None,
        },
        blocked,
        seen: groups::seen(c, &g, &who)?,
        shown: shown(c, &g, &who, 0)?,
        who,
        g,
    }))
}

fn last_markup(l: &Last, changed: bool) -> Markup {
    let (g, n) = (&l.g, l.who.ids.len() as i64);
    let ready = n > 0 && l.blocked.is_none() && l.problem.is_none();
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Send this " (noun(&g.channel)) " to " (people(n)) "?" } }
            @if changed { (notice("Something changed since you saw this page. Check it again.", None)) }
            (blocked_notice(l.blocked, &g.channel))
            @if let Some(p) = l.problem { (notice(p, None)) }
            section.card.section {
                dl.answers {
                    dt { "To" } dd { (filter_words(g, &l.staff)) }
                    dt { "From" } dd { (l.from) }
                    @if n > 0 { dt { "Takes" } dd { (l.takes) } }
                }
                (who_markup(g, &l.who))
                p.t-meta { "Who gets it is fixed when you press Send. Opt-outs and consent are checked again as each one goes. You can stop it at any time." }
            }
            @if let Some((n, name, written)) = &l.shown {
                section.card.section {
                    p.t-meta { "As " (name) " gets it." }
                    @match written {
                        Ok(w) => (message_markup(g, *n, w)),
                        Err(why) => p.step-problem role="alert" { (why) },
                    }
                }
            }
            div.form-actions {
                @if ready {
                    form method="post" action=(format!("/groups/{}/confirm", g.id)) {
                        input type="hidden" name="seen" value=(l.seen);
                        button.btn.btn-primary type="submit" { "Send to " (people(n)) }
                    }
                }
                a.btn href=(format!("/groups/{}", g.id)) { "Back to the draft" }
            }
        }
    }
}

async fn last_page(s: &AppState, me: &Person, h: &HeaderMap, id: i64, changed: bool) -> Response {
    match s.db.call(move |c| load_last(c, id)).await {
        Ok(Some(l)) => {
            let status = if changed {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            };
            let here = format!("/groups/{id}/confirm");
            let page = frame_page(me, h, &here, "Check and send", last_markup(&l, changed));
            (status, page).into_response()
        }
        // It went already, or was never there: its own page says which.
        Ok(None) => Redirect::to(&format!("/groups/{id}")).into_response(),
        Err(_) => oops(),
    }
}

pub async fn confirm_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    last_page(&s, &me, &h, id, false).await
}

pub async fn confirm(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<Fields>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let (saw, actor) = (f.get("seen").cloned().unwrap_or_default(), actor_of(&me));
    match s
        .db
        .call(move |c| groups::confirm(c, id, &saw, &actor, now_ms()))
        .await
    {
        Ok(Confirmed::Yes) => {
            s.outbox.notify_one();
            Redirect::to(&format!("/groups/{id}")).into_response()
        }
        Ok(Confirmed::Already) => Redirect::to(&format!("/groups/{id}")).into_response(),
        Ok(Confirmed::Changed) => last_page(&s, &me, &h, id, true).await,
        Err(_) => oops(),
    }
}

// ---- How it went ------------------------------------------------------------------------------

fn state_words(g: &Group) -> &'static str {
    match g.state.as_str() {
        "draft" => "Draft",
        "sending" => "Sending",
        "paused" => "Paused",
        "stopped" => "Stopped",
        _ => "Finished",
    }
}

fn name_of(g: &Group) -> String {
    let words = if g.subject.is_empty() {
        &g.body
    } else {
        &g.subject
    };
    let mut chars = words.lines().next().unwrap_or("").chars();
    let short: String = chars.by_ref().take(80).collect();
    if chars.next().is_some() {
        short + "\u{2026}"
    } else {
        short
    }
}

struct Went {
    r: groups::Results,
    staff: Vec<db::StaffRow>,
    takes: String,
    zone: String,
}

fn went_markup(g: &Group, w: &Went, blocked: Option<&str>) -> Markup {
    let r = &w.r;
    let going = g.state == "sending";
    let rows = [
        ("Sent", r.sent),
        ("Delivered", r.delivered),
        ("Failed or bounced", r.failed),
        ("Replied", r.replied),
        ("Opted out", r.opted_out),
        (
            if matches!(g.state.as_str(), "stopped" | "done") {
                "Not sent"
            } else {
                "Still to go"
            },
            r.to_go,
        ),
    ];
    let left: i64 = r.left_out.iter().map(|l| l.1).sum();
    html! {
        main.page.page-form {
            div.page-head {
                h1.t-page { (name_of(g)) }
                span.state-chip.state-running[going] { (state_words(g)) }
            }
            @if let (Some(why), "paused" | "stopped") = (&g.why, g.state.as_str()) { (notice(groups::why_words(why), None)) }
            @if g.state == "paused" {
                (blocked_notice(blocked, &g.channel))
                @if g.why.as_deref() == Some("restore") {
                    p { "Anyone it reached after that backup was made is still to go here, so they would get it again. Stop it if that matters more than reaching the rest." }
                }
            }
            section.card.section {
                p {
                    strong { (count(r.sent)) " of " (count(g.people)) } " sent"
                    @if going && r.to_go > 0 { ". The rest: " (w.takes) } @else { "." }
                }
                table.table { tbody {
                    @for (label, n) in rows { tr { th scope="row" { (label) } td.num { (count(n)) } } }
                    @if r.unconfirmed > 0 { tr { th scope="row" { "Not confirmed: " a href="/today" { "decide on the Dashboard" } } td.num { (count(r.unconfirmed)) } } }
                } }
                @if left > 0 {
                    p { (count(left)) " left out since it started:" }
                    (left_list(&g.channel, r.left_out.iter().cloned()))
                }
                p.t-meta { "Replies are in Conversations." }
                @if going || g.state == "paused" {
                    div.form-actions {
                        @if going { a.btn href=(format!("/groups/{}", g.id)) { "Refresh" } }
                        @if g.state == "paused" {
                            form method="post" action=(format!("/groups/{}/resume", g.id)) { button.btn.btn-primary type="submit" { "Resume" } }
                        }
                        form method="post" action=(format!("/groups/{}/stop", g.id)) { button.btn type="submit" { "Stop" } }
                    }
                    p.t-meta { "Stop is for good: whoever it hasn't reached won't get it." }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "The message" } }
                dl.answers {
                    dt { "To" } dd { (filter_words(g, &w.staff)) }
                    dt { "From" } dd { (g.from_addr.as_deref().unwrap_or("")) }
                    dt { "Sent by" } dd {
                        (actor_label(g.confirmed_by.as_deref().unwrap_or(""), &w.staff))
                        @if let Some(at) = g.confirmed_at { ", " (time::moment_label(at, &w.zone)) }
                    }
                }
                p.msg-body { (g.body) }
            }
        }
    }
}

pub async fn page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let found =
        s.db.call(move |c| {
            let Some(g) = groups::get(c, id)? else {
                return Ok(None);
            };
            if g.state == "draft" {
                return Ok(Some((g, None)));
            }
            let went = Went {
                r: groups::results(c, &g)?,
                staff: db::names_list(c)?,
                // Its own people are counted among those on their way.
                takes: groups::takes(c, &g.channel, 0, now_ms())?,
                zone: db::setting(c, "time_zone")?.unwrap_or_else(|| "Etc/UTC".into()),
            };
            let blocked = groups::blocked(c, &g.channel)?;
            Ok(Some((g, Some((went, blocked)))))
        })
        .await;
    match found {
        Ok(Some((g, None))) => {
            let tested = q.saved.as_deref() == Some("test");
            draft_page(&s, &me, &h, g, q.n, Wrong::default(), tested).await
        }
        Ok(Some((g, Some((went, blocked))))) => {
            let (here, title) = (format!("/groups/{id}"), name_of(&g));
            frame_page(&me, &h, &here, &title, went_markup(&g, &went, blocked)).into_response()
        }
        Ok(None) => gone(),
        Err(_) => oops(),
    }
}

pub async fn stop(State(s): S, Extension(me): Extension<Person>, Path(id): Path<i64>) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let actor = actor_of(&me);
    match s
        .db
        .call(move |c| groups::stop(c, id, &actor, now_ms()))
        .await
    {
        Ok(()) => Redirect::to(&format!("/groups/{id}")).into_response(),
        Err(_) => oops(),
    }
}

/// Goes on where it can; where it still can't, its page says why.
pub async fn resume(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let actor = actor_of(&me);
    match s
        .db
        .call(move |c| groups::resume(c, id, &actor, now_ms()))
        .await
    {
        Ok(_) => {
            s.outbox.notify_one();
            Redirect::to(&format!("/groups/{id}")).into_response()
        }
        Err(_) => oops(),
    }
}

pub async fn list(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if let Some(no) = refused(&me) {
        return no;
    }
    let Ok(all) = s.db.call(|c| groups::list(c)).await else {
        return oops();
    };
    let body = html! {
        main.page {
            div.page-head {
                h2.t-page { "Group messages" }
                a.btn.btn-primary href="/groups/new" { "New group message" }
            }
            @if all.is_empty() {
                div.state {
                    h2.t-section { "No group messages yet" }
                    p.t-meta { "Send one email or text to everyone with a tag, such as past customers." }
                }
            } @else {
                div.rows {
                    @for g in &all {
                        a.row href=(format!("/groups/{}", g.id)) {
                            div.row-main {
                                span.row-title { span { (name_of(g)) } }
                                span.row-sub {
                                    (if g.channel == "text" { "Text" } else { "Email" })
                                    @if g.state != "draft" { " to " (people(g.people)) }
                                }
                            }
                            span.row-end { span.state-chip.state-running[g.state == "sending"] { (state_words(g)) } }
                        }
                    }
                }
            }
        }
    };
    frame_page(&me, &h, "/groups", "Group messages", body).into_response()
}
