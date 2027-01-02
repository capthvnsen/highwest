//! Opportunities: one pipeline as a board or a list, narrowed by plain GET parameters that
//! every link and form here carries along. No script is needed; hw.js adds dragging.

use crate::auth::{Person, Role};
use crate::db::{self, DealSort};
use crate::web::{
    PLUS, ago, deal_contact_title, format_money, format_totals, icon, initials, oops, owner_label,
    pick_as, shell_tabbed, theme_of,
};
use crate::{AppState, now_ms};
use axum::extract::{Extension, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use maud::{Markup, PreEscaped, html};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

type S = State<Arc<AppState>>;

pub(crate) const TITLE: &str = "Opportunities";

/// `contacts.source` and the words for it.
const SOURCES: [(&str, &str); 5] = [
    ("manual", "Added by hand"),
    ("form", "Website or form"),
    ("inbound", "Message or call"),
    ("import", "Import"),
    ("agent", "Assistant"),
];
const SORTS: [(&str, &str, DealSort); 5] = [
    ("", "Board order", DealSort::Board),
    ("newest", "Newest", DealSort::Newest),
    ("oldest", "Oldest", DealSort::Oldest),
    ("value", "Value, high to low", DealSort::Value),
    ("name", "Name", DealSort::Name),
];
const STATUSES: [(&str, &str); 4] = [
    ("", "Open"),
    ("won", "Won"),
    ("lost", "Lost"),
    ("all", "All"),
];

/// The icons on a card, drawn once and used by name, so a full board stays a small page.
const ICONS: [(&str, &str); 6] = [
    (
        "call",
        "M5 4h4l2 5-2.5 1.5a11 11 0 0 0 5 5L15 13l5 2v4a1 1 0 0 1-1 1A15 15 0 0 1 4 5a1 1 0 0 1 1-1z",
    ),
    ("talk", "M4 5h16v11H9l-5 4z"),
    ("tag", "M4 4h8l8 8-8 8-8-8zM8.5 8.5h.01"),
    ("note", "M6 3h8l4 4v14H6zM9 12h6M9 16h6"),
    ("task", "M5 12l5 5L20 7"),
    ("book", "M4 6h16v14H4zM4 10h16M8 3v4M16 3v4"),
];
pub(crate) const FILTER: &str = "M4 5h16l-6 8v6l-4-2v-4z";
const GRID: &str = "M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z";
const LINES: &str = "M8 6h12M8 12h12M8 18h12M4 6h.01M4 12h.01M4 18h.01";
pub(crate) const IMPORT: &str = "M12 4v11M7 11l5 5 5-5M5 20h14";

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct PipelineQuery {
    pub(crate) stage: Option<i64>,
    /// Which pipeline to show. A `stage` asked for shows its own.
    pub(crate) pipeline: Option<i64>,
    /// Per-stage cursors: "stage:deal,stage:deal".
    c: String,
    /// `list`, or the board.
    view: String,
    /// In the list, the opportunity the page starts after.
    after: Option<i64>,
    q: String,
    owner: String,
    source: String,
    sort: String,
    status: String,
}

impl PipelineQuery {
    fn filter(&self, me: &str) -> db::DealFilter {
        let known = |value: &str, all: &[&str]| {
            if all.contains(&value) {
                value.to_owned()
            } else {
                String::new()
            }
        };
        db::DealFilter {
            q: self.q.replace('\0', "").trim().to_owned(),
            owner: match self.owner.as_str() {
                "mine" => me.to_owned(),
                other => other.to_owned(),
            },
            source: known(&self.source, &SOURCES.map(|s| s.0)),
            status: known(&self.status, &STATUSES.map(|s| s.0)),
            sort: SORTS
                .iter()
                .find(|s| s.0 == self.sort)
                .map_or_else(DealSort::default, |s| s.2),
        }
    }

    /// What is carried from link to link: the pipeline, the view, the search and the filters.
    fn kept(&self) -> Vec<(&'static str, String)> {
        let pipeline = self.pipeline.map(|p| p.to_string()).unwrap_or_default();
        [
            ("pipeline", pipeline.as_str()),
            ("view", self.view.as_str()),
            ("q", self.q.as_str()),
            ("owner", self.owner.as_str()),
            ("source", self.source.as_str()),
            ("sort", self.sort.as_str()),
            ("status", self.status.as_str()),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name, value.to_owned()))
        .collect()
    }

    /// `path` with what is kept, changed as asked: an empty value drops that parameter.
    pub(crate) fn url(&self, path: &str, changes: &[(&str, &str)]) -> String {
        let mut q = form_urlencoded::Serializer::new(String::new());
        for (name, value) in changes.iter().filter(|(_, v)| !v.is_empty()) {
            q.append_pair(name, value);
        }
        for (name, value) in self.kept() {
            if !changes.iter().any(|c| c.0 == name) {
                q.append_pair(name, &value);
            }
        }
        match q.finish() {
            q if q.is_empty() => path.to_owned(),
            q => format!("{path}?{q}"),
        }
    }

    fn hidden(&self, but: &[&str]) -> Markup {
        html! {
            @for (name, value) in self.kept() {
                @if !but.contains(&name) { input type="hidden" name=(name) value=(value); }
            }
        }
    }
}

fn parse_cursors(param: &str) -> Vec<(i64, i64)> {
    param
        .split(',')
        .filter_map(|entry| {
            let (stage, id) = entry.split_once(':')?;
            Some((stage.parse().ok()?, id.parse().ok()?))
        })
        .collect()
}

/// The board URL with one stage paged on, every other stage's page kept, and the phone's
/// stage selection.
fn show_more_href(q: &PipelineQuery, stage: i64, last: i64, selected: i64) -> String {
    let mut cursors = parse_cursors(&q.c);
    cursors.retain(|c| c.0 != stage);
    cursors.push((stage, last));
    let c = cursors
        .iter()
        .map(|(stage, id)| format!("{stage}:{id}"))
        .collect::<Vec<_>>()
        .join(",");
    q.url("/pipeline", &[("stage", &selected.to_string()), ("c", &c)])
}

/// Everything one page of the board or the list shows.
pub(crate) struct View {
    pub(crate) board: db::Board,
    rows: Vec<db::Deal>,
    tasks: HashMap<i64, i64>,
    unread: HashMap<i64, i64>,
    staff: Vec<db::StaffRow>,
    q: PipelineQuery,
}

impl View {
    /// The stage a narrow screen shows behind an open sheet.
    pub(crate) fn show_stage(&mut self, stage: i64) {
        self.q.stage = Some(stage);
    }
}

pub(crate) async fn load(
    s: &AppState,
    me: &Person,
    mut q: PipelineQuery,
    pipeline: Option<i64>,
) -> Result<View, db::DbError> {
    let reader = me.email.clone();
    s.db.call(move |c| {
        let filter = q.filter(&reader);
        let asked = match q.stage {
            Some(id) => db::stage(c, id)?.map(|s| s.pipeline_id),
            None => None,
        };
        let mut cursors = parse_cursors(&q.c);
        let list = q.view == "list";
        // The list reads its own rows, so its columns need none.
        if list {
            cursors.clear();
        }
        let board = db::pipeline_board(c, pipeline.or(asked).or(q.pipeline), &cursors, &filter)?;
        q.pipeline = (board.pipelines.len() > 1).then_some(board.pipeline);
        let rows = if list {
            let shown: Vec<i64> = board
                .columns
                .iter()
                .filter(|col| filter.shows(&col.stage.kind))
                .map(|col| col.stage.id)
                .collect();
            if shown.is_empty() {
                Vec::new()
            } else {
                db::deals_in(c, &shown, &filter, q.after, db::PAGE + 1)?
            }
        } else {
            Vec::new()
        };
        let cards = || board.columns.iter().flat_map(|col| &col.deals);
        let ids: Vec<i64> = cards().map(|d| d.id).collect();
        let contacts: Vec<i64> = cards().map(|d| d.contact_id).collect();
        let (tasks, unread) = db::card_counts(c, &ids, &contacts, &reader)?;
        Ok(View {
            board,
            rows,
            tasks,
            unread,
            staff: db::staff_list(c)?,
            q,
        })
    })
    .await
}

fn counted(n: i64) -> String {
    match n {
        1 => "1 opportunity".into(),
        n => format!("{n} opportunities"),
    }
}

fn source_words(source: &str) -> &str {
    SOURCES
        .iter()
        .find(|s| s.0 == source)
        .map_or(source, |s| s.1)
}

fn owner_badge(email: Option<&str>, staff: &[db::StaffRow]) -> Markup {
    let Some(email) = email else {
        return html! {};
    };
    let name = owner_label(Some(email), staff);
    let mut words = name.split_whitespace();
    let first = words.next().unwrap_or("");
    let last = words.next_back().unwrap_or("");
    html! {
        span.owner title=(name) { (initials(first, last, &name)) span.sr { " " (name) } }
    }
}

fn card_link(href: &str, name: &str, sign: &str, count: Option<&i64>) -> Markup {
    let words = match count {
        Some(n) => format!("{name}, {n} waiting"),
        None => name.to_owned(),
    };
    html! {
        a href=(href) aria-label=(words) title=(words) {
            (PreEscaped(format!("<svg class=\"i\" aria-hidden=\"true\"><use href=\"#i-{sign}\"/></svg>")))
            @if let Some(n) = count { i { (n) } }
        }
    }
}

fn card(v: &View, deal: &db::Deal, can_write: bool) -> Markup {
    let sheet = v.q.url(&format!("/pipeline/deals/{}", deal.id), &[]);
    let contact = format!("/contacts/{}", deal.contact_id);
    html! {
        article.deal-card draggable=[can_write.then_some("true")] data-deal-id=(deal.id) {
            div.card-head {
                a.deal-title href=(sheet) { (deal.title) }
                (owner_badge(deal.owner_email.as_deref(), &v.staff))
            }
            dl.card-facts {
                dt { "Contact" } dd { a.deal-contact href=(contact) { (deal_contact_title(deal)) } }
                dt { "Value" } dd.num { (format_money(deal.value_cents, &deal.currency)) }
                dt { "Source" } dd { (source_words(&deal.contact_source)) }
            }
            div.card-links {
                @if let Some(phone) = &deal.contact_phone { (card_link(&format!("tel:{phone}"), "Call", "call", None)) }
                (card_link(&format!("/conversations/{}", deal.contact_id), "Messages", "talk", v.unread.get(&deal.contact_id)))
                (card_link(&format!("{contact}#tags"), "Tags", "tag", None))
                (card_link(&format!("{sheet}#notes"), "Notes", "note", None))
                (card_link(&format!("{sheet}#tasks"), "Tasks", "task", v.tasks.get(&deal.id)))
                @if can_write {
                    (card_link(&format!("/calendar/new?contact_id={}", deal.contact_id), "Book a time", "book", None))
                    a.btn.btn-sm.deal-move href=(v.q.url(&format!("/pipeline/deals/{}/move", deal.id), &[])) { "Move" }
                }
            }
        }
    }
}

/// The stage a narrow screen shows: the one asked for, else the first with something in it.
fn selected_stage(columns: &[&db::BoardColumn], requested: Option<i64>) -> i64 {
    requested
        .filter(|id| columns.iter().any(|column| column.stage.id == *id))
        .or_else(|| columns.iter().find(|c| c.count > 0).map(|c| c.stage.id))
        .unwrap_or_else(|| columns.first().map(|column| column.stage.id).unwrap_or(0))
}

fn board_columns(v: &View, can_write: bool, selected: i64) -> Markup {
    let filter = v.q.filter("");
    let (open, slim): (Vec<_>, Vec<_>) = v
        .board
        .columns
        .iter()
        .partition(|col| filter.shows(&col.stage.kind));
    // What dragging writes: hw.js keeps the query, and with a sort leaves the order alone.
    let query = v.q.url("", &[]);
    html! {
        nav.stage-switch aria-label="Stage" {
            @for column in &open {
                a href=(v.q.url("/pipeline", &[("stage", &column.stage.id.to_string())])) aria-current=[(column.stage.id == selected).then_some("page")] { (column.stage.name) " " span.t-meta.num { (column.count) } }
            }
        }
        div.board data-board=(query) data-sorted=[(filter.sort != DealSort::Board).then_some("")] {
            @for column in &open {
                section.stage-col data-stage=(column.stage.id) data-selected=[(column.stage.id == selected).then_some("true")] {
                    header.stage-head {
                        h2 { (column.stage.name) }
                        div.stage-sum.num {
                            span { (counted(column.count)) }
                            strong { (format_totals(&column.totals)) }
                        }
                    }
                    div.stage-cards {
                        @for deal in &column.deals { (card(v, deal, can_write)) }
                        @if let Some(last) = column.next {
                            a.btn.stage-more href=(show_more_href(&v.q, column.stage.id, last, selected)) { "Show more" }
                        }
                    }
                }
            }
            @for column in &slim {
                section.stage-col.stage-closed data-stage=(column.stage.id) {
                    header.stage-head {
                        h2 { a href=(v.q.url("/pipeline", &[("status", &column.stage.kind)])) { (column.stage.name) } }
                        div.stage-sum.num {
                            span { (column.count) }
                            strong { (format_totals(&column.totals)) }
                        }
                    }
                    div.stage-cards {}
                }
            }
        }
    }
}

fn list_rows(v: &View, can_write: bool) -> Markup {
    let mut rows: Vec<&db::Deal> = v.rows.iter().collect();
    let more = rows.len() > db::PAGE;
    rows.truncate(db::PAGE);
    let now = now_ms();
    html! {
        div.table-wrap {
            table.table.grid-table {
                thead { tr {
                    th { "Opportunity" } th { "Contact" } th { "Stage" } th { "Value" }
                    th { "Owner" } th { "Source" } th { "Created" }
                    @if can_write { th { span.sr { "Move" } } }
                } }
                tbody {
                    @for deal in &rows {
                        tr {
                            td.cell-name { a.deal-title href=(v.q.url(&format!("/pipeline/deals/{}", deal.id), &[])) { (deal.title) } }
                            td { a.link-quiet href=(format!("/contacts/{}", deal.contact_id)) { (deal_contact_title(deal)) } }
                            td { (deal.stage_name) }
                            td.num { (format_money(deal.value_cents, &deal.currency)) }
                            td.fold { (owner_label(deal.owner_email.as_deref(), &v.staff)) }
                            td.fold { (source_words(&deal.contact_source)) }
                            td.fold { (ago(now, deal.created_at)) }
                            @if can_write { td.cell-end { a.btn.btn-sm.deal-move href=(v.q.url(&format!("/pipeline/deals/{}/move", deal.id), &[])) { "Move" } } }
                        }
                    }
                }
            }
        }
        @if v.q.after.is_some() || more {
            div.pager {
                @if v.q.after.is_some() { a.btn href=(v.q.url("/pipeline", &[])) { "First page" } }
                @if let Some(last) = rows.last().filter(|_| more) {
                    a.btn href=(v.q.url("/pipeline", &[("after", &last.id.to_string())])) { "Next page" }
                }
            }
        }
    }
}

fn toolbar(v: &View, me: &Person, add: &Markup) -> Markup {
    let q = &v.q;
    let many = v.board.pipelines.len() > 1;
    let name = v
        .board
        .pipelines
        .iter()
        .find(|p| p.0 == v.board.pipeline)
        .map_or("", |p| p.1.as_str());
    let pipelines: Vec<(String, &str, bool)> = v
        .board
        .pipelines
        .iter()
        .map(|(id, name)| {
            let id_words = if many { id.to_string() } else { String::new() };
            (
                q.url("/pipeline", &[("pipeline", &id_words)]),
                name.as_str(),
                *id == v.board.pipeline,
            )
        })
        .collect();
    let filter = q.filter("");
    let total: i64 = v
        .board
        .columns
        .iter()
        .filter(|col| filter.shows(&col.stage.kind))
        .map(|col| col.count)
        .sum();
    let list = q.view == "list";
    let sorts: Vec<(String, &str, bool)> = SORTS
        .iter()
        .map(|s| {
            (
                q.url("/pipeline", &[("sort", s.0)]),
                s.1,
                s.2 == filter.sort,
            )
        })
        .collect();
    let statuses: Vec<(String, &str, bool)> = STATUSES
        .iter()
        .map(|s| {
            (
                q.url("/pipeline", &[("status", s.0)]),
                s.1,
                s.0 == filter.status,
            )
        })
        .collect();
    let sorted = sorts
        .iter()
        .skip(1)
        .find(|s| s.2)
        .map_or_else(|| "Sort".to_owned(), |s| format!("Sort: {}", s.1));
    let filters = usize::from(!q.owner.is_empty()) + usize::from(!filter.source.is_empty());
    html! {
        div.bar-row {
            div.bar-pipeline { (pick_as("Pipeline", name, &pipelines)) }
            span.secondary.num { (counted(total)) }
            span.bar-space {}
            nav.seg aria-label="View" {
                a href=(q.url("/pipeline", &[("view", "")])) aria-label="Board" title="Board" aria-current=[(!list).then_some("page")] { (icon(GRID)) }
                a href=(q.url("/pipeline", &[("view", "list")])) aria-label="List" title="List" aria-current=[list.then_some("page")] { (icon(LINES)) }
            }
            @if me.role == Role::Admin { a.btn.bar-import href="/settings/import-export" { (icon(IMPORT)) "Import" } }
            (add)
        }
        @if v.board.any {
            div.bar-row {
                details.actions-menu.pick {
                    summary.btn { (icon(FILTER)) "Filters" @if filters > 0 { " (" (filters) ")" } }
                    form.menu.filter-menu method="get" action="/pipeline" {
                        (q.hidden(&["owner", "source"]))
                        label.field { span.label { "Owner" }
                            select.select name="owner" {
                                option value="" selected[q.owner.is_empty()] { "Everyone" }
                                option value="mine" selected[q.owner == "mine"] { "Mine" }
                                option value="__none" selected[q.owner == "__none"] { "Unassigned" }
                                @for person in &v.staff {
                                    @if person.email != me.email { option value=(person.email) selected[person.email == q.owner] { (person.name) } }
                                }
                            }
                        }
                        label.field { span.label { "Source" }
                            select.select name="source" {
                                option value="" selected[filter.source.is_empty()] { "Any source" }
                                @for (value, words) in SOURCES { option value=(value) selected[value == filter.source] { (words) } }
                            }
                        }
                        button.btn.btn-primary type="submit" { "Apply" }
                        @if filters > 0 { a.btn href=(q.url("/pipeline", &[("owner", ""), ("source", "")])) { "Clear" } }
                    }
                }
                (pick_as("Sort", &sorted, &sorts))
                (pick_as("Status", statuses.iter().find(|s| s.2).map_or("Open", |s| s.1), &statuses))
                span.bar-space {}
                form.search role="search" method="get" action="/pipeline" {
                    (q.hidden(&["q"]))
                    (icon(crate::web::SEARCH))
                    input.input type="search" name="q" value=(q.q) autocomplete="off" aria-label="Search opportunities" placeholder="Search opportunities";
                }
            }
        }
    }
}

/// The board page, with the opportunity's side sheet when one is open.
pub(crate) fn render(me: &Person, h: &HeaderMap, v: &View, sheet: Option<Markup>) -> Markup {
    let can_write = me.role.can_write();
    let filter = v.q.filter("");
    let shown: Vec<&db::BoardColumn> = v
        .board
        .columns
        .iter()
        .filter(|col| filter.shows(&col.stage.kind))
        .collect();
    let selected = selected_stage(&shown, v.q.stage);
    let many = v.board.pipelines.len() > 1;
    let new_deal = if many {
        format!("/pipeline/deals/new?pipeline={}", v.board.pipeline)
    } else {
        "/pipeline/deals/new".to_owned()
    };
    let class = if sheet.is_some() {
        "btn"
    } else {
        "btn btn-primary"
    };
    let add = html! {
        @if can_write { a class=(class) href=(new_deal) { (icon(PLUS)) "Add opportunity" } }
    };
    let none = html! {};
    let body = html! {
        main.page.page-full.page-pipeline {
            (toolbar(v, me, if v.board.any { &add } else { &none }))
            @if !v.board.any {
                div.state {
                    p { "Opportunities are the jobs you hope to win: each one moves along your stages until it is won or lost." }
                    (add)
                }
            } @else if v.q.view == "list" {
                (list_rows(v, can_write))
            } @else {
                svg hidden {
                    @for (name, path) in ICONS {
                        (PreEscaped(format!("<symbol id=\"i-{name}\" viewBox=\"0 0 24 24\"><path d=\"{path}\"/></symbol>")))
                    }
                }
                (board_columns(v, can_write, selected))
            }
            @if let Some(sheet) = sheet { (sheet) }
        }
    };
    let stages = if many {
        format!("{}?pipeline={}", crate::stages::HOME, v.board.pipeline)
    } else {
        crate::stages::HOME.to_owned()
    };
    let title = if filter.q.is_empty() {
        TITLE
    } else {
        "Search opportunities"
    };
    let mut tabs = vec![("Opportunities", "/pipeline", true)];
    if me.role == Role::Admin {
        tabs.push(("Pipelines", stages.as_str(), false));
    }
    shell_tabbed(
        me,
        theme_of(h),
        &v.q.url("/pipeline", &[]),
        title,
        TITLE,
        &tabs,
        body,
    )
}

pub async fn pipeline(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Query(q): Query<PipelineQuery>,
) -> Response {
    match load(&s, &me, q, None).await {
        Ok(view) => render(&me, &h, &view, None).into_response(),
        Err(_) => oops(),
    }
}
