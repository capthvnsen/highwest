//! Contacts: the table, its saved lists, and what can be done to several ticked contacts at
//! once. The search, filters and sort are plain GET parameters, and every action is a form, so
//! none of it needs a script.

use crate::auth::{Person, Role};
use crate::board_ui::{FILTER, IMPORT};
use crate::db::{self, ContactFilter, ContactSort};
use crate::web::{
    PLUS, SEARCH, actor_of, ago, bare, clean, first_contact_actions, icon, initials, new_tags,
    oops, pick_as, shell, shell_tabbed, shown_phone, tag_name, theme_of, viewer_refused,
};
use crate::{AppState, calendar, engine, now_ms, time};
use axum::body::Bytes;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{Connection, params};
use serde::Deserialize;
use std::sync::Arc;

type S = State<Arc<AppState>>;

const TITLE: &str = "Contacts";
const LISTS_MAX: i64 = 20;
const LIST_NAME_MAX: usize = 40;
const SEARCH_MAX: usize = 200;

const SORTS: [(&str, &str, ContactSort); 3] = [
    ("", "Last activity", ContactSort::Activity),
    ("newest", "Newest", ContactSort::Newest),
    ("name", "Name", ContactSort::Name),
];

/// What the table is narrowed to and ordered by: what a saved list keeps.
#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Look {
    q: String,
    tag: String,
    owner: String,
    state: String,
    sort: String,
}

impl Look {
    /// Each part in its one spelling; anything unknown is dropped.
    fn tidy(mut self) -> Look {
        self.q = self.q.replace('\0', "").trim().to_owned();
        self.tag = tag_name(&self.tag);
        if !matches!(self.state.as_str(), "archived" | "all") {
            self.state = String::new();
        }
        if !SORTS.iter().any(|s| s.0 == self.sort) {
            self.sort = String::new();
        }
        self
    }

    fn pairs(&self) -> [(&'static str, &str); 5] {
        [
            ("q", &self.q),
            ("tag", &self.tag),
            ("owner", &self.owner),
            ("state", &self.state),
            ("sort", &self.sort),
        ]
    }

    fn query(&self) -> String {
        let mut q = form_urlencoded::Serializer::new(String::new());
        for (name, value) in self.pairs().into_iter().filter(|p| !p.1.is_empty()) {
            q.append_pair(name, value);
        }
        q.finish()
    }

    /// The Contacts page showing this, `from` a page's start when not the first.
    fn path(&self, from: Option<&str>) -> String {
        let mut q = self.query();
        if let Some(from) = from {
            if !q.is_empty() {
                q.push('&');
            }
            q.push_str("from=");
            q.push_str(from);
        }
        at_contacts(&q)
    }

    fn with_sort(&self, sort: &str) -> String {
        Look {
            sort: sort.to_owned(),
            ..self.clone()
        }
        .path(None)
    }

    fn hidden(&self, but: &[&str]) -> Markup {
        html! {
            @for (name, value) in self.pairs() {
                @if !value.is_empty() && !but.contains(&name) {
                    input type="hidden" name=(name) value=(value);
                }
            }
        }
    }

    fn filter(&self, me: &str) -> ContactFilter {
        ContactFilter {
            q: self.q.clone(),
            tag: self.tag.clone(),
            owner: match self.owner.as_str() {
                "mine" => me.to_owned(),
                other => other.to_owned(),
            },
            state: self.state.clone(),
            sort: SORTS
                .iter()
                .find(|s| s.0 == self.sort)
                .map_or_else(ContactSort::default, |s| s.2),
            ..Default::default()
        }
    }

    /// Whether anything is left out of the list, whatever its order.
    fn narrows(&self) -> bool {
        !(self.q.is_empty()
            && self.tag.is_empty()
            && self.owner.is_empty()
            && self.state.is_empty())
    }
}

fn at_contacts(query: &str) -> String {
    if query.is_empty() {
        "/contacts".into()
    } else {
        format!("/contacts?{query}")
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    from: Option<String>,
    before: Option<String>,
    saved: Option<String>,
    #[serde(flatten)]
    look: Look,
}

/// The tabs across the top of Contacts and the pages beside it, by permission. `current` is
/// the address of the one shown.
pub(crate) fn tabs(me: &Person, current: &str) -> Vec<(&'static str, &'static str, bool)> {
    let admin = me.role == Role::Admin;
    let mut tabs = vec![("Contacts", "/contacts")];
    if admin && me.agent.is_none() {
        tabs.push(("Group messages", "/groups"));
    }
    if admin {
        tabs.push(("Custom fields", "/settings/fields"));
    }
    tabs.into_iter()
        .map(|(words, href)| (words, href, href == current))
        .collect()
}

struct Saved {
    id: i64,
    name: String,
    query: String,
}

fn saved_lists(c: &Connection) -> rusqlite::Result<Vec<Saved>> {
    c.prepare_cached("SELECT id, name, query FROM contact_lists ORDER BY id")?
        .query_map([], |r| {
            Ok(Saved {
                id: r.get(0)?,
                name: r.get(1)?,
                query: r.get(2)?,
            })
        })?
        .collect()
}

/// "Today, 9:12 AM", "Jan 1, 4:05 PM", and the year once it is not this one.
fn added_words(at: i64, now: i64, tz: &jiff::tz::TimeZone) -> String {
    let (then, today) = (calendar::zoned(at, tz), calendar::zoned(now, tz));
    if then.date() == today.date() {
        format!("Today, {}", then.strftime(time::CLOCK))
    } else if then.year() == today.year() {
        format!(
            "{}, {}",
            then.strftime("%b %-d"),
            then.strftime(time::CLOCK)
        )
    } else {
        then.strftime("%b %-d, %Y").to_string()
    }
}

pub async fn contacts(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if q.look.q.contains('\0') {
        return bare(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Search text is not valid.",
        );
    }
    let look = q.look.tidy();
    let cursor = |f: &str| {
        let (at, id) = f.split_once('.')?;
        Some((at.parse().ok()?, id.parse().ok()?))
    };
    let before = q.before.as_deref().and_then(cursor);
    let from = before.or_else(|| q.from.as_deref().and_then(cursor));
    let mut filter = look.filter(&me.email);
    filter.from = from;
    filter.before = before.is_some();
    let result =
        s.db.call(move |c| {
            let rows = db::contacts_page(c, &filter)?;
            let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
            Ok((
                db::contact_extras(c, &ids)?,
                rows,
                db::count_contacts(c, &filter)?,
                db::tags_in_use(c)?,
                db::staff_list(c)?,
                db::any_contact(c)?,
                db::contact_spread(c)?,
                saved_lists(c)?,
                calendar::zone(c)?,
            ))
        })
        .await;
    let Ok((extras, mut rows, total, tags, staff, any, spread, lists, tz)) = result else {
        return oops();
    };
    let (owners_differ, archived) = spread;
    if before.is_some() {
        // Nothing before these: they are the first page.
        if rows.len() <= db::PAGE {
            return Redirect::to(&look.path(None)).into_response();
        }
        rows.truncate(db::PAGE);
        rows.reverse();
    }
    let more = before.is_some() || rows.len() > db::PAGE;
    rows.truncate(db::PAGE);
    // Where a page starts or ends: the sorted-by moment, where there is one, and the contact.
    let mark = |r: &db::ContactRow| {
        let at = match look.sort.as_str() {
            "" => r.updated_at,
            "newest" => extras.get(&r.id).map_or(0, |e| e.0),
            _ => 0,
        };
        format!("{at}.{}", r.id)
    };
    let next = rows
        .last()
        .filter(|_| more)
        .map(|last| look.path(Some(&mark(last))));
    let previous = from.map(|_| {
        let first = look.path(None);
        match rows.first() {
            Some(r) => {
                let and = if first.contains('?') { '&' } else { '?' };
                format!("{first}{and}before={}", mark(r))
            }
            None => first,
        }
    });
    let now = now_ms();
    let can_write = me.role.can_write();
    let admin = me.role == Role::Admin;
    let filtering = look.narrows();
    let empty = rows.is_empty() && from.is_none() && !filtering;
    let no_match = rows.is_empty() && filtering;
    let back = look.path(q.from.as_deref());
    let query = look.query();
    let current = lists.iter().find(|l| l.query == query);
    let filters = [&look.tag, &look.owner, &look.state]
        .iter()
        .filter(|v| !v.is_empty())
        .count();
    let has_tags = !tags.is_empty() || !look.tag.is_empty();
    let has_owners = owners_differ || !look.owner.is_empty();
    let has_states = archived || !look.state.is_empty();
    let sorts: Vec<(String, &str, bool)> = SORTS
        .iter()
        .map(|s| (look.with_sort(s.0), s.1, s.0 == look.sort))
        .collect();
    let sorted = sorts
        .iter()
        .skip(1)
        .find(|s| s.2)
        .map_or_else(|| "Sort".to_owned(), |s| format!("Sort: {}", s.1));
    let body = html! {
        main.page.page-full {
            @if q.saved.as_deref() == Some("deleted") { p.notice role="status" { "Contact deleted." } }
            div.bar-row {
                @if !empty || !lists.is_empty() {
                    nav.lists aria-label="Lists" {
                        a href="/contacts" aria-current=[query.is_empty().then_some("page")] { "All" }
                        @for list in &lists {
                            a href=(at_contacts(&list.query)) aria-current=[(list.query == query).then_some("page")] { (list.name) }
                        }
                    }
                }
                @if can_write && !empty {
                    details.actions-menu.pick {
                        summary.btn.btn-ghost { (icon(PLUS)) "Add list" }
                        div.menu.filter-menu {
                            @if query.is_empty() {
                                p.t-meta { "Search, filter or sort the contacts first, then save what you see as a list." }
                            } @else {
                                form.stack-sm method="post" action="/contacts/lists" {
                                    (look.hidden(&[]))
                                    label.field { span.label { "List name" }
                                        input.input name="name" type="text" maxlength=(LIST_NAME_MAX) required autocomplete="off";
                                    }
                                    button.btn.btn-primary type="submit" { "Save list" }
                                }
                            }
                        }
                    }
                }
                @if let Some(list) = current.filter(|_| can_write) {
                    form method="post" action=(format!("/contacts/lists/{}/delete", list.id)) {
                        button.btn.btn-ghost type="submit" { "Delete list" }
                    }
                }
                span.bar-space {}
                @if admin && !empty { a.btn.bar-import href="/settings/import-export" { (icon(IMPORT)) "Import" } }
                @if can_write && !empty { a.btn.btn-primary href="/contacts/new" { (icon(PLUS)) "Add contact" } }
            }
            // Nothing to search until there is someone, archived or not.
            @if any || filtering {
                div.bar-row {
                    @if has_tags || has_owners || has_states {
                        details.actions-menu.pick {
                            summary.btn { (icon(FILTER)) "Filters" @if filters > 0 { " (" (filters) ")" } }
                            form.menu.filter-menu method="get" action="/contacts" {
                                (look.hidden(&["tag", "owner", "state"]))
                                // A filter shows once it can narrow the list, and stays while it is narrowing it.
                                @if has_tags {
                                    label.field { span.label { "Tag" }
                                        select.select name="tag" {
                                            option value="" selected[look.tag.is_empty()] { "All tags" }
                                            @for tag in &tags { option value=(tag) selected[*tag == look.tag] { (tag) } }
                                        }
                                    }
                                }
                                @if has_owners {
                                    label.field { span.label { "Owner" }
                                        select.select name="owner" {
                                            option value="" selected[look.owner.is_empty()] { "Everyone" }
                                            option value="mine" selected[look.owner == "mine"] { "Mine" }
                                            option value="__none" selected[look.owner == "__none"] { "Unassigned" }
                                            @for person in &staff {
                                                @if person.email != me.email {
                                                    option value=(person.email) selected[person.email == look.owner] { (person.name) }
                                                }
                                            }
                                        }
                                    }
                                }
                                @if has_states {
                                    label.field { span.label { "State" }
                                        select.select name="state" {
                                            option value="" selected[look.state.is_empty()] { "Active" }
                                            option value="archived" selected[look.state == "archived"] { "Archived" }
                                            option value="all" selected[look.state == "all"] { "All" }
                                        }
                                    }
                                }
                                button.btn.btn-primary type="submit" { "Apply" }
                                @if filters > 0 {
                                    a.btn href=(Look { q: look.q.clone(), sort: look.sort.clone(), ..Look::default() }.path(None)) { "Clear" }
                                }
                            }
                        }
                    }
                    (pick_as("Sort", &sorted, &sorts))
                    span.secondary.num { @if total == 1 { "1 contact" } @else { (total) " contacts" } }
                    @if filtering && !no_match && look.state != "archived" && admin && me.agent.is_none() {
                        a.link-quiet href=(crate::groups_ui::new_path("", &look.q, &look.tag, &look.owner)) { "Message this group" }
                    }
                    span.bar-space {}
                    form.search role="search" method="get" action="/contacts" {
                        (look.hidden(&["q"]))
                        (icon(SEARCH))
                        input.input type="search" name="q" value=(look.q) autocomplete="off" aria-label="Search" placeholder="Search contacts";
                    }
                }
            }
            @if empty {
                div.state {
                    h2.t-section { "No contacts yet" }
                    p.t-meta { "People you add or import, and form answers, show here." }
                    (first_contact_actions(&me))
                }
            } @else if no_match {
                div.state {
                    h2.t-section { "No contacts match" }
                    div.state-actions { a.btn href="/contacts" { "Clear search" } }
                }
            } @else {
                form.bulk method="post" action="/contacts/bulk" {
                    input type="hidden" name="back" value=(back);
                    @if can_write {
                        div.bar-row.bulk-bar role="group" aria-label="Ticked contacts" {
                            input.input name="bulk_tag" type="text" autocomplete="off" aria-label="Tag" placeholder="Tag";
                            button.btn type="submit" name="action" value="tag" { "Add tag" }
                            button.btn type="submit" name="action" value="untag" { "Remove tag" }
                            select.select name="bulk_owner" aria-label="New owner" {
                                option value="" { "Choose an owner" }
                                option value="__none" { "Unassigned" }
                                @for person in &staff { option value=(person.email) { (person.name) } }
                            }
                            button.btn type="submit" name="action" value="owner" { "Set owner" }
                            button.btn type="submit" name="action" value="archive" { "Archive" }
                        }
                    }
                    div.table-wrap {
                        table.table.grid-table.people {
                            thead { tr {
                                @if can_write { th.tick { input type="checkbox" data-tick-all hidden aria-label="Tick all on this page"; } }
                                th { "Contact name" } th { "Phone" } th { "Email" } th { "Business name" }
                                th { "Created" } th { "Last activity" } th { "Tags" }
                            } }
                            tbody {
                                @for r in &rows {
                                    @let name = format!("{} {}", r.first_name, r.last_name).trim().to_owned();
                                    @let title = [Some(name.as_str()), r.email.as_deref(), r.phone.as_deref()].into_iter().flatten().find(|t| !t.is_empty()).unwrap_or("");
                                    @let sub = [Some(r.company.as_str()), r.email.as_deref(), r.phone.as_deref()].into_iter().flatten().find(|t| !t.is_empty() && *t != title);
                                    @let (title, sub) = (shown_phone(title), sub.map(shown_phone));
                                    tr {
                                        @if can_write { td.tick { input type="checkbox" name="id" value=(r.id) aria-label=(format!("Tick {title}")); } }
                                        td.cell-name {
                                            a.who href=(format!("/contacts/{}", r.id)) {
                                                span.tile { (initials(&r.first_name, &r.last_name, &title)) }
                                                span {
                                                    span.who-name { (title) }
                                                    @if let Some(sub) = sub { span.row-sub.narrow { (sub) } }
                                                }
                                            }
                                        }
                                        td.fold { (shown_phone(r.phone.as_deref().unwrap_or(""))) }
                                        td.fold { (r.email.as_deref().unwrap_or("")) }
                                        td.fold { (r.company) }
                                        td.fold { (extras.get(&r.id).map_or_else(String::new, |e| added_words(e.0, now, &tz))) }
                                        td.cell-end { (ago(now, r.updated_at)) }
                                        td.fold { @for tag in extras.get(&r.id).map_or(&[][..], |e| e.1.as_slice()) { span.badge { (tag) } " " } }
                                    }
                                }
                            }
                        }
                    }
                }
                @if previous.is_some() || next.is_some() {
                    div.pager {
                        @if let Some(previous) = previous { a.btn href=(previous) { "Previous page" } }
                        @if let Some(next) = next { a.btn href=(next) { "Next page" } }
                    }
                }
            }
        }
    };
    shell_tabbed(
        &me,
        theme_of(&h),
        &back,
        TITLE,
        TITLE,
        &tabs(&me, "/contacts"),
        body,
    )
    .into_response()
}

#[derive(Deserialize)]
pub struct ListForm {
    #[serde(default)]
    name: String,
    #[serde(flatten)]
    look: Look,
}

pub async fn add_list(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<ListForm>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let name = clean(&f.name);
    if name.is_empty() || name.chars().count() > LIST_NAME_MAX {
        return refused("Give the list a name of up to 40 characters.");
    }
    let look = f.look.tidy();
    if look.q.chars().count() > SEARCH_MAX || look.tag.chars().count() > 50 {
        return refused("That search is too long to save.");
    }
    let query = look.query();
    if query.is_empty() {
        return refused("Search, filter or sort the contacts first.");
    }
    let now = now_ms();
    let added =
        s.db.call(move |c| {
            let owner = look.owner.as_str();
            if !matches!(owner, "" | "mine" | "__none") && !db::is_staff(c, owner)? {
                return Ok(Err("Pick someone in Owner."));
            }
            let lists = saved_lists(c)?;
            if lists.len() as i64 >= LISTS_MAX {
                return Ok(Err("There are 20 lists already. Delete one first."));
            }
            if lists.iter().any(|l| l.name.eq_ignore_ascii_case(&name)) {
                return Ok(Err("There is already a list with that name."));
            }
            c.execute(
                "INSERT INTO contact_lists (name, query, created_at) VALUES (?1, ?2, ?3)",
                params![name, query, now],
            )?;
            Ok(Ok(query))
        })
        .await;
    match added {
        Ok(Ok(query)) => Redirect::to(&at_contacts(&query)).into_response(),
        Ok(Err(why)) => refused(why),
        Err(_) => oops(),
    }
}

pub async fn delete_list(
    State(s): S,
    Extension(me): Extension<Person>,
    Path(id): Path<i64>,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    match s
        .db
        .call(move |c| c.execute("DELETE FROM contact_lists WHERE id = ?1", [id]))
        .await
    {
        Ok(_) => Redirect::to("/contacts").into_response(),
        Err(_) => oops(),
    }
}

fn refused(why: &str) -> Response {
    bare(StatusCode::UNPROCESSABLE_ENTITY, why)
}

enum Act {
    Tag(Vec<String>),
    Untag(String),
    Owner(Option<String>),
    Archive,
}

/// The names of the switched-on workflows that adding any of these tags starts.
fn started_by_tags(c: &Connection, tags: &[String]) -> rusqlite::Result<Vec<String>> {
    let mut st = c.prepare(
        "SELECT w.id, w.name, v.definition FROM workflows w
         JOIN workflow_versions v ON v.id = w.live_version_id
         WHERE w.state = 'on' ORDER BY w.name",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut names = Vec::new();
    for row in rows {
        let (id, name, definition) = row?;
        let definition: serde_json::Value = serde_json::from_str(&definition).unwrap_or_default();
        let starts = tags.iter().any(|tag| {
            let data = serde_json::json!({ "tag": tag });
            engine::started_by(&definition, id, "tag_added", &data).is_some()
        });
        if starts {
            names.push(name);
        }
    }
    Ok(names)
}

fn people_words(n: usize) -> String {
    match n {
        1 => "1 contact".into(),
        n => format!("{n} contacts"),
    }
}

/// Asked before adding a tag, which can start workflows that write to people, and before
/// archiving, which drops their queued messages.
fn confirm_page(
    me: &Person,
    h: &HeaderMap,
    act: &Act,
    ids: &[i64],
    starts: &[String],
    back: &str,
) -> Markup {
    let who = people_words(ids.len());
    let (title, button, action, tag) = match act {
        Act::Tag(tags) => (
            format!("Add the tag {} to {who}?", tags.join(", ")),
            "Add tag",
            "tag",
            tags.join(", "),
        ),
        _ => (
            format!("Archive {who}?"),
            "Archive",
            "archive",
            String::new(),
        ),
    };
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { (title) } }
            @if !starts.is_empty() {
                p { "This starts these workflows, which may text or email the people ticked:" }
                ul { @for name in starts { li { (name) } } }
            }
            @if action == "archive" {
                p { "Messages their workflows have queued are dropped. An archived contact can be restored." }
            }
            form.form-actions method="post" action="/contacts/bulk" {
                @for id in ids { input type="hidden" name="id" value=(id); }
                input type="hidden" name="bulk_tag" value=(tag);
                input type="hidden" name="back" value=(back);
                input type="hidden" name="sure" value="1";
                button.btn.btn-primary type="submit" name="action" value=(action) { (button) }
                a.btn href=(back) { "Cancel" }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        back,
        button,
        &[("Contacts", "/contacts"), (button, back)],
        body,
    )
}

/// One action on the contacts ticked on a page, all of it or none.
pub async fn bulk(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    if !me.role.can_write() {
        return viewer_refused();
    }
    let mut ids: Vec<i64> = Vec::new();
    let (mut action, mut tag, mut owner, mut sure) =
        (String::new(), String::new(), String::new(), false);
    let mut back = String::new();
    for (name, value) in form_urlencoded::parse(&body) {
        match &*name {
            "id" => ids.extend(value.parse::<i64>().ok()),
            "action" => action = value.into_owned(),
            "bulk_tag" => tag = value.into_owned(),
            "bulk_owner" => owner = value.into_owned(),
            "sure" => sure = value == "1",
            "back" => back = value.into_owned(),
            _ => {}
        }
    }
    // Only ever back to Contacts itself.
    let ours = back == "/contacts" || back.starts_with("/contacts?");
    if !ours || !back.bytes().all(|b| b.is_ascii_graphic()) {
        back = "/contacts".into();
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return refused("Tick at least one contact.");
    }
    if ids.len() > db::PAGE {
        return refused("Tick contacts on one page at a time.");
    }
    let act = match action.as_str() {
        "tag" => match new_tags(&tag) {
            Ok(tags) => Act::Tag(tags),
            Err(why) => return refused(why),
        },
        "untag" => match tag_name(&tag) {
            t if t.is_empty() => return refused("Type the tag to remove."),
            t => Act::Untag(t),
        },
        "owner" => match owner.as_str() {
            "" => return refused("Choose an owner."),
            "__none" => Act::Owner(None),
            email => Act::Owner(Some(email.to_owned())),
        },
        "archive" => Act::Archive,
        _ => return refused("Choose what to do with them."),
    };
    if !sure && matches!(act, Act::Tag(_) | Act::Archive) {
        let tags = match &act {
            Act::Tag(tags) => tags.clone(),
            _ => Vec::new(),
        };
        return match s.db.call(move |c| started_by_tags(c, &tags)).await {
            Ok(starts) => confirm_page(&me, &h, &act, &ids, &starts, &back).into_response(),
            Err(_) => oops(),
        };
    }
    let actor = actor_of(&me);
    let now = now_ms();
    let done =
        s.db.call(move |c| {
            let tx = db::unit(c)?;
            if let Act::Owner(Some(email)) = &act
                && !db::is_staff(&tx, email)?
            {
                return Ok(false);
            }
            for id in ids {
                match &act {
                    Act::Tag(tags) => {
                        for tag in tags {
                            db::tag_contact(&tx, id, tag, true, &actor, now)?;
                        }
                    }
                    Act::Untag(tag) => {
                        db::tag_contact(&tx, id, tag, false, &actor, now)?;
                    }
                    Act::Owner(owner) => db::set_owner(&tx, id, owner.as_deref(), &actor, now)?,
                    Act::Archive => {
                        db::archive_contact(&tx, id, &actor, now)?;
                    }
                }
            }
            tx.commit()?;
            Ok(true)
        })
        .await;
    match done {
        Ok(true) => Redirect::to(&back).into_response(),
        Ok(false) => refused("Pick someone in Owner."),
        Err(_) => oops(),
    }
}
