//! Settings → Import and export.

use crate::auth::{Person, Role};
use crate::fields::{self, Field};
use crate::import_export::{self as ie, ImportSummary, LastImport, PendingImport};
use crate::web::{bare, icon, oops, shell, theme_of};
use crate::{AppState, db, now_ms};
use axum::body::Bytes;
use axum::extract::multipart::MultipartError;
use axum::extract::{Extension, Form, Multipart, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<AppState>>;

const ALERT: &str = "M12 4 3 20h18L12 4ZM12 10v4M12 17h.01";
const UPLOAD: &str = "M12 16V4m0 0 4 4m-4-4-4 4M4 16v3a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-3";
const DOWNLOAD: &str = "M12 4v12m0 0 4-4m-4 4-4-4M4 16v3a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-3";

fn refused() -> Response {
    bare(
        StatusCode::FORBIDDEN,
        "Only an admin can import or export contacts.",
    )
}

pub(crate) fn page(me: &Person, h: &HeaderMap, title: &str, body: Markup) -> Response {
    shell(
        me,
        theme_of(h),
        "/settings/import-export",
        title,
        &[
            ("Settings", "/settings"),
            ("Import", "/settings/import-export"),
        ],
        body,
    )
    .into_response()
}

pub(crate) fn notice(problem: Option<&str>) -> Markup {
    html! {
        @if let Some(problem) = problem {
            div.notice.notice-danger role="alert" {
                (icon(ALERT))
                div.notice-body { span.notice-title { (problem) } }
            }
        }
    }
}

fn main_markup(problem: Option<&str>) -> Markup {
    import_markup(problem, None)
}

/// `last` is what the last import did or is doing, for one whose own page was left or gave up
/// waiting.
fn import_markup(problem: Option<&str>, last: Option<&str>) -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            (notice(problem))
            section.card.section {
                div.section-head { h2.t-section { "Import contacts" } }
                @if let Some(last) = last { p.t-meta { (last) } }
                form.stack method="post" action="/settings/import-export/preview" enctype="multipart/form-data" {
                    div.field {
                        label for="file" { "CSV file" }
                        input.input id="file" name="file" type="file" accept=".csv,text/csv" required aria-describedby="columns";
                        p.t-meta id="columns" { "Columns read: Name (or First name and Last name), Email, Phone, Company, Tags, Owner email, Archived at (or Archived), Email opt out, Text opt out, Do not contact, Text consent and any custom field by its name. Up to 5 MB and 50,000 rows." }
                    }
                    div.form-actions { button.btn.btn-primary type="submit" { (icon(UPLOAD)) "Preview import" } }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Move from another account" } }
                p.t-meta { "Bring contacts, notes, tasks, opportunities, messages, appointments and workflows over from your " (crate::move_client::OLD_NAME) " account." }
                div.form-actions { a.btn href="/settings/move" { "Move to HighWest" } }
            }
            section.card.section {
                div.section-head { h2.t-section { "Export contacts" } }
                p.t-meta { "Opt-outs of people no longer in Contacts are in the file too, marked opt-out only, so they stay opted out where you import it." }
                form method="post" action="/settings/import-export/export" data-native {
                    button.btn type="submit" { (icon(DOWNLOAD)) "Export contacts" }
                }
            }
            (crate::setup_copy::section())
        }
    }
}

pub async fn import_export_page(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let state = s.clone();
    let last =
        s.db.call(move |c| ie::last_import(c, &state.pending_imports, now_ms()))
            .await;
    let body = match &last {
        Ok(LastImport::Never) => main_markup(None),
        Ok(LastImport::Fine(last)) => import_markup(None, Some(last)),
        Ok(LastImport::Stopped(why)) => main_markup(Some(why)),
        Err(_) => return oops(),
    };
    page(&me, &h, "Import", body)
}

pub(crate) fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

fn rows_table(rows: &[ie::SkippedRow], what: &str, why: &str) -> Markup {
    html! {
        @if !rows.is_empty() {
            table.table {
                thead { tr { th { "Row" } th { (what) } th { (why) } } }
                tbody {
                    @for row in rows.iter().take(50) {
                        tr { td.num { (row.row) } td.diff-text { (row.who) } td { (row.reason) } }
                    }
                }
            }
            @if rows.len() > 50 { p.t-meta { "+" (rows.len() - 50) " more" } }
        }
    }
}

fn skipped_table(skipped: &[ie::SkippedRow]) -> Markup {
    rows_table(skipped, "Name, email or phone", "Why it was skipped")
}

/// Tags that aren't added, each once with its rows: one on many rows must not hide the others.
fn bad_tags_table(tags: &[ie::SkippedRow]) -> Markup {
    let mut each: Vec<(&ie::SkippedRow, usize)> = Vec::new();
    let mut place: HashMap<&str, usize> = HashMap::new();
    for tag in tags {
        let at = *place.entry(&tag.who).or_insert(each.len());
        match each.get_mut(at) {
            Some((_, rows)) => *rows += 1,
            None => each.push((tag, 1)),
        }
    }
    html! {
        @if !each.is_empty() {
            table.table {
                thead { tr { th { "Rows" } th { "Tag" } th { "Why it isn't added" } } }
                tbody {
                    @for (tag, rows) in each.iter().take(50) {
                        tr {
                            td { "Row " (tag.row) @if *rows > 1 { " and " (rows - 1) " more" } }
                            td.diff-text { (tag.who) }
                            td { (tag.reason) }
                        }
                    }
                }
            }
            @if each.len() > 50 { p.t-meta { "+" (each.len() - 50) " more" } }
        }
    }
}

/// A long list in the preview starts closed, so Import stays in reach on a phone.
fn folded(count: usize, what: &str, table: Markup) -> Markup {
    html! {
        @if count > 5 {
            details.reveal {
                summary.btn.btn-sm { "Show " (count) " " (what) }
                (table)
            }
        } @else { (table) }
    }
}

/// Says whose contacts go without an owner.
fn unowned(emails: &ie::Unowned) -> Markup {
    let named: Vec<&str> = emails.keys().take(10).map(String::as_str).collect();
    html! {
        @if !emails.is_empty() {
            p {
                (plural(emails.values().sum(), "contact gets", "contacts get"))
                " no owner, because nobody on the team has "
                @if emails.len() == 1 { "this email: " } @else { "these emails: " }
                (named.join(", "))
                @if emails.len() > 10 { " and " (emails.len() - 10) " more" }
                "."
            }
        }
    }
}

fn count_row(words: &str) -> Markup {
    html! { div.row { div.row-main { span.row-title { (words) } } } }
}

/// Opt-out values nobody should guess at, and what is done with them.
fn unclear_table(parsed: &ie::ParsedImport) -> Markup {
    html! {
        @if !parsed.unclear.is_empty() {
            div.notice.notice-danger {
                (icon(ALERT))
                div.notice-body {
                    span.notice-title { "Some opt-out values are unclear. Everyone with one is treated as opted out." }
                }
            }
            table.table {
                thead { tr { th { "Column" } th { "Value" } th { "Rows" } th { "Opted out of" } } }
                tbody {
                    @for ((column, value), u) in parsed.unclear.iter().take(50) {
                        tr {
                            td { (column) }
                            td { (value) }
                            td {
                                "Row " (u.first_row)
                                @if u.rows > 1 { " and " (u.rows - 1) " more" }
                            }
                            td {
                                @if u.out.email && u.out.text { "Email and texts" } @else if u.out.email { "Email" } @else { "Texts" }
                            }
                        }
                    }
                }
            }
            @if parsed.unclear.len() > 50 { p.t-meta { "+" (parsed.unclear.len() - 50) " more" } }
        }
    }
}

fn not_imported(columns: &[String]) -> Markup {
    let outs: Vec<&str> = columns
        .iter()
        .map(String::as_str)
        .filter(|h| ie::sounds_like_out(h))
        .collect();
    html! {
        @if !outs.is_empty() {
            div.notice.notice-danger {
                (icon(ALERT))
                div.notice-body {
                    span.notice-title { "Not read, but may be opt-outs: " (outs.join(", ")) }
                    span { "To record one, name it Email opt out, Text opt out or Do not contact, then choose the file again." }
                }
            }
        }
        @if columns.len() > 10 {
            details.reveal {
                summary.btn.btn-sm { "Show " (columns.len()) " columns not imported" }
                p.t-meta { (columns.join(", ")) }
            }
        } @else if !columns.is_empty() {
            p { "Not imported: " (columns.join(", ")) }
        }
    }
}

/// Where each column nothing is read from could go, by hand.
fn column_fields(id: &str, parsed: &ie::ParsedImport, all: &[Field]) -> Markup {
    let free: Vec<&Field> = all
        .iter()
        .filter(|f| parsed.custom.iter().all(|(_, had)| had.id != f.id))
        .collect();
    html! {
        @if !parsed.not_imported.is_empty() {
            details.reveal {
                summary.btn.btn-sm { "Import into custom fields" }
                form.stack method="post" action="/settings/import-export/fields" {
                    input type="hidden" name="import" value=(id);
                    @for (i, header) in &parsed.not_imported {
                        div.field {
                            label for=(format!("c{i}")) { (header) }
                            select.select id=(format!("c{i}")) name=(format!("c{i}")) {
                                option value="" { "Don't import" }
                                @for f in &free { option value=(format!("f{}", f.id)) { (f.name) } }
                                // A choice needs its list first, in Settings.
                                @for (kind, label) in fields::KINDS.iter().filter(|(k, _)| *k != "choice") {
                                    option value=(format!("new-{kind}")) { "New field: " (label) }
                                }
                            }
                        }
                    }
                    div.form-actions { button.btn type="submit" { "Update preview" } }
                }
            }
        }
    }
}

fn preview_markup(
    id: &str,
    filename: &str,
    planning: &ie::Planning,
    all: &[Field],
    problem: Option<&str>,
) -> Markup {
    let not_read: Vec<String> = (planning.parsed.not_imported.iter())
        .map(|(_, h)| h.chars().take(40).collect())
        .collect();
    let custom: Vec<&str> = (planning.parsed.custom.iter())
        .map(|(_, f)| f.name.as_str())
        .collect();
    let (parsed, plan) = (&planning.parsed, &planning.plan);
    let consents = plan.consents_new + plan.consents_matched;
    let tags = (parsed.bad_tags.iter().map(|t| &t.who))
        .collect::<HashSet<_>>()
        .len();
    let usable = plan.added + plan.matched + plan.email_outs + plan.text_outs > 0;
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { "Import contacts" } }
                (notice(problem))
                div.t-meta { (filename) }
                p { "Importing starts no workflows and sends nothing." }
                div.rows {
                    (count_row(&plural(plan.added, "new contact", "new contacts")))
                    @if plan.archived > 0 {
                        (count_row(&plural(plan.archived, "of them stays archived", "of them stay archived")))
                    }
                    @if plan.matched > 0 {
                        (count_row(&plural(plan.matched, "row matches a contact already in Contacts", "rows match contacts already in Contacts")))
                    }
                    @if parsed.only_outs > 0 {
                        (count_row(&plural(parsed.only_outs, "row is only an opt-out and adds no contact", "rows are only opt-outs and add no contacts")))
                    }
                    (count_row(&plural(plan.skipped.len(), "row skipped", "rows skipped")))
                    @if plan.tags_new > 0 {
                        (count_row(&plural(plan.tags_new, "tag to add to new contacts", "tags to add to new contacts")))
                    }
                    @if parsed.outs.email {
                        (count_row(&plural(plan.email_outs, "email opt-out to record", "email opt-outs to record")))
                    }
                    @if parsed.outs.text {
                        (count_row(&plural(plan.text_outs, "text opt-out to record", "text opt-outs to record")))
                    }
                    @if parsed.consent {
                        (count_row(&plural(consents, "text consent to record, if you tick the box", "text consents to record, if you tick the box")))
                    }
                }
                @if parsed.outs.any() {
                    p.t-meta { "Opt-outs are recorded for every row with a valid address, skipped rows too. An import never removes one." }
                }
                (unclear_table(parsed))
                @if parsed.unclear_consent > 0 {
                    p { (plural(parsed.unclear_consent, "unclear value in the consent column counts as no consent.", "unclear values in the consent column count as no consent.")) }
                }
                (unowned(&plan.unowned))
                @if !custom.is_empty() { p { "Custom fields: " (custom.join(", ")) } }
                (not_imported(&not_read))
                (column_fields(id, parsed, all))
                (folded(parsed.bad_values.len(), "values that won't be added", rows_table(&parsed.bad_values, "Value", "Why it won't be added")))
                (folded(tags, "tags that won't be added", bad_tags_table(&parsed.bad_tags)))
                (folded(plan.skipped.len(), "skipped rows", skipped_table(&plan.skipped)))
                @if plan.matched > 0 {
                    // Outside the button row, joined to the import form by its id.
                    fieldset.field {
                        legend.field-label { "Rows that match a contact" }
                        label.choice { input.radio type="radio" form="import-go" name="matches" value="skip" required; span { "Skip them" } }
                        label.choice { input.radio type="radio" form="import-go" name="matches" value="update-empty" required; span { "Fill empty fields on those contacts" } }
                        p.t-meta {
                            "Filling updates " (plural(plan.updates, "contact", "contacts"))
                            " and adds " (plural(plan.tags_matched, "tag", "tags")) ". "
                            @if plan.consents_matched > 0 {
                                (plural(plan.consents_matched, "of the text consents is", "of the text consents are")) " recorded only if you fill. "
                            }
                            @if parsed.outs.any() { "Opt-outs are recorded either way." }
                        }
                    }
                }
                @if consents > 0 {
                    label.choice {
                        input.check type="checkbox" form="import-go" name="consent" value="yes";
                        span { "These people agreed to get texts from this business. The consent column in this file is our record of it." }
                    }
                    p.t-meta { "If you leave this empty, consent isn't imported." }
                }
                @if !usable {
                    p { "Nothing in this file can be imported. Fix the rows above, then choose the file again." }
                }
                div.form-actions {
                    // The browser's own send: reloading after a lost answer repeats it exactly,
                    // where reloading this preview would send the file again as a new import.
                    @if usable {
                        form #import-go method="post" action="/settings/import-export/import" data-native {
                            input type="hidden" name="import" value=(id);
                            button.btn.btn-primary type="submit" { "Import contacts" }
                        }
                    }
                    form method="post" action="/settings/import-export/cancel" {
                        input type="hidden" name="import" value=(id);
                        button.btn type="submit" { "Cancel" }
                    }
                }
            }
        }
    }
}

/// What was done. `outs` and `consent` say which columns the file had, `bad_values` and `bad_tags`
/// what of it could not be kept.
fn result_markup(
    summary: &ImportSummary,
    (bad_values, bad_tags): &(Vec<ie::SkippedRow>, Vec<ie::SkippedRow>),
    outs: ie::Channels,
    consent: bool,
    vouched: bool,
) -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { "Import finished" } }
                div.rows {
                    (count_row(&plural(summary.added, "contact added", "contacts added")))
                    @if summary.archived > 0 {
                        (count_row(&plural(summary.archived, "of them is archived", "of them are archived")))
                    }
                    @if summary.matched > 0 {
                        (count_row(&plural(summary.matched, "row matched a contact already in Contacts", "rows matched contacts already in Contacts")))
                    }
                    (count_row(&plural(summary.updated, "contact updated", "contacts updated")))
                    (count_row(&plural(summary.skipped.len(), "row skipped", "rows skipped")))
                    @if summary.tags > 0 {
                        (count_row(&plural(summary.tags, "tag added", "tags added")))
                    }
                    @if outs.email {
                        (count_row(&plural(summary.email_outs, "email opt-out recorded", "email opt-outs recorded")))
                    }
                    @if outs.text {
                        (count_row(&plural(summary.text_outs, "text opt-out recorded", "text opt-outs recorded")))
                    }
                    @if consent {
                        (count_row(&plural(summary.consents, "text consent recorded", "text consents recorded")))
                    }
                }
                @if consent && !vouched { p.t-meta { "Consent wasn't imported, because the box wasn't ticked." } }
                (unowned(&summary.unowned))
                (rows_table(bad_values, "Value", "Why it wasn't added"))
                (bad_tags_table(bad_tags))
                (skipped_table(&summary.skipped))
                div.form-actions {
                    a.btn.btn-primary href="/contacts" { "Contacts" }
                    a.btn href="/settings/import-export" { "Import another file" }
                }
            }
        }
    }
}

pub(crate) async fn upload(mut multipart: Multipart) -> Result<(String, Bytes), &'static str> {
    // Past the size the server reads, either step can be the one that stops.
    let unread = |e: MultipartError| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ie::Refusal::TooLarge.sentence()
        } else {
            "This CSV file can't be read."
        }
    };
    while let Some(field) = multipart.next_field().await.map_err(unread)? {
        if field.name() != Some("file") {
            continue;
        }
        let filename = field.file_name().unwrap_or("").to_owned();
        let bytes = field.bytes().await.map_err(unread)?;
        return Ok((filename, bytes));
    }
    Err("Choose a CSV file.")
}

pub(crate) fn prune_and_insert(s: &AppState, id: String, pending: PendingImport) -> bool {
    match s.pending_imports.held.lock() {
        Ok(mut map) => {
            let now = now_ms();
            map.retain(|_, p| now - p.at <= ie::PENDING_KEEP_MS);
            while map.len() >= ie::PENDING_MOST
                && let Some(oldest) = map.iter().min_by_key(|(_, p)| p.at).map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
            map.insert(id, pending);
            true
        }
        Err(_) => false,
    }
}

pub async fn preview_import(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    multipart: Multipart,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let (filename, bytes) = match upload(multipart).await {
        Ok(file) => file,
        Err(sentence) => return page(&me, &h, "Import", main_markup(Some(sentence))),
    };
    let id = crate::email::random_token();
    show_preview(s, me, h, id, filename, bytes, None, None).await
}

/// Reads the file, keeps it for the second click and shows what it would do. `custom` is the
/// custom field each column goes to, or none to go by the columns' names.
#[allow(clippy::too_many_arguments)]
async fn show_preview(
    s: Arc<AppState>,
    me: Person,
    h: HeaderMap,
    id: String,
    filename: String,
    content: Bytes,
    custom: Option<HashMap<usize, i64>>,
    problem: Option<String>,
) -> Response {
    let Ok(all) = s.db.call(|c| fields::active(c)).await else {
        return oops();
    };
    let parsed = match ie::parse_file(&filename, &content, &all, custom.as_ref()) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            return page(&me, &h, "Import", main_markup(Some(refusal.sentence())));
        }
    };
    let mut planning = ie::Planning::new(parsed);
    // Each step is its own turn on the database thread, so a long file holds up nobody.
    let planning = loop {
        let step =
            s.db.call(move |c| planning.step(c).map(|more| (planning, more)))
                .await;
        match step {
            Ok((done, false)) => break done,
            Ok((next, true)) => planning = next,
            Err(_) => return oops(),
        }
    };
    let markup = preview_markup(&id, &filename, &planning, &all, problem.as_deref());
    let pending = PendingImport {
        filename,
        content,
        custom: (planning.parsed.custom.iter())
            .map(|(i, f)| (*i, f.id))
            .collect(),
        actor: format!("import:{}", me.email),
        at: now_ms(),
    };
    if !prune_and_insert(&s, id, pending) {
        return oops();
    }
    page(&me, &h, "Import contacts", markup)
}

const NOT_READY: &str = "That import is no longer ready. Choose the file again.";
const ONE_AT_A_TIME: &str =
    "Another import is still going. When it's done, choose your file again.";

/// Sends columns to custom fields, adding the ones asked for, and shows the preview again.
/// Each column answers as `c<index>`: `f<field id>`, or `new-<kind>` for a field named after it.
pub async fn map_columns(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let id = f.get("import").cloned().unwrap_or_default();
    let mine = format!("import:{}", me.email);
    let Some(pending) = take_pending(&s, &id).filter(|p| p.actor == mine) else {
        return page(&me, &h, "Import", main_markup(Some(NOT_READY)));
    };
    let (content, had) = (pending.content.clone(), pending.custom.clone());
    let actor = format!("person:{}", me.email);
    let mapped = s.db.call(move |c| {
        let tx = c.transaction()?;
        let all = fields::active(&tx)?;
        let mut custom = had.clone();
        let Ok(parsed) = ie::parse_file("contacts.csv", &content, &all, Some(&had)) else {
            return Ok((had, None));
        };
        for (i, header) in &parsed.not_imported {
            let pick = f.get(&format!("c{i}")).map_or("", String::as_str);
            let field = if let Some(kind) = pick.strip_prefix("new-") {
                match fields::create(&tx, header, kind, "", &actor, now_ms())? {
                    Ok(field) => Some(field.id),
                    Err(problem) => return Ok((had, Some(format!("{header}: {problem}")))),
                }
            } else {
                let id = pick.strip_prefix('f').and_then(|id| id.parse().ok());
                id.filter(|id| all.iter().any(|f| f.id == *id))
            };
            let Some(field) = field else { continue };
            if custom.values().any(|had| *had == field) {
                let problem = format!("{header}: Another column goes to that field.");
                return Ok((had, Some(problem)));
            }
            custom.insert(*i, field);
        }
        tx.commit()?;
        Ok((custom, None))
    });
    let Ok((custom, problem)) = mapped.await else {
        return oops();
    };
    let (filename, content) = (pending.filename, pending.content);
    show_preview(s, me, h, id, filename, content, Some(custom), problem).await
}

#[derive(Deserialize)]
pub struct ImportForm {
    import: String,
    matches: Option<String>,
    consent: Option<String>,
}

pub(crate) fn take_pending(s: &AppState, id: &str) -> Option<PendingImport> {
    let mut map = s.pending_imports.held.lock().ok()?;
    let now = now_ms();
    map.retain(|_, p| now - p.at <= ie::PENDING_KEEP_MS);
    map.remove(id)
}

async fn import_response(
    s: Arc<AppState>,
    me: Person,
    h: HeaderMap,
    pending: PendingImport,
    choice: ie::MatchChoice,
    vouched: bool,
    turn: tokio::sync::OwnedMutexGuard<()>,
) -> Response {
    let actor = format!("import:{}", me.email);
    if pending.actor != actor {
        return page(&me, &h, "Import", main_markup(Some(NOT_READY)));
    }
    let Ok(all) = s.db.call(|c| fields::active(c)).await else {
        return oops();
    };
    let chosen = Some(&pending.custom);
    let mut parsed = match ie::parse_file("contacts.csv", &pending.content, &all, chosen) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            return page(&me, &h, "Import", main_markup(Some(refusal.sentence())));
        }
    };
    drop(pending);
    let (outs, consent) = (parsed.outs, parsed.consent);
    let left_off = (
        std::mem::take(&mut parsed.bad_values),
        std::mem::take(&mut parsed.bad_tags),
    );
    let import = ie::Import::new(parsed, choice, vouched, &me.email);
    // Before the page may answer for it: from here on, whatever stops the import is told.
    let marked = s.db.call(move |c| import.mark(c).map(|()| import)).await;
    let Ok(mut import) = marked else {
        return oops();
    };
    // On its own task, so it is finished however long it takes: a request is cut off at 30 seconds.
    let work = tokio::spawn(async move {
        let _turn = turn;
        // As the preview: what each step writes is whole, and the next waits its turn.
        loop {
            let step = s.db.call(move |c| {
                let now = now_ms();
                if import.must_wait(c, now)? {
                    return Ok((import, None));
                }
                let more = import.step(c, now)?;
                Ok((import, Some(more)))
            });
            import = match step.await {
                Ok((done, Some(false))) => return Some(done.done),
                Ok((next, Some(true))) => next,
                Ok((next, None)) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    next
                }
                Err(_) => return None,
            };
        }
    });
    match tokio::time::timeout(WAIT, work).await {
        Ok(Ok(Some(summary))) => page(
            &me,
            &h,
            "Import finished",
            result_markup(&summary, &left_off, outs, consent, vouched),
        ),
        Ok(_) => bare(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The import stopped partway. Choose the same file again and fill empty fields on contacts that match, to finish it.",
        ),
        Err(_) => page(&me, &h, "Still importing", still_markup()),
    }
}

pub async fn commit_import(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<ImportForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let choice = if f.matches.as_deref() == Some("update-empty") {
        ie::MatchChoice::UpdateEmpty
    } else {
        ie::MatchChoice::Skip
    };
    let Ok(turn) = s.pending_imports.running.clone().try_lock_owned() else {
        return page(&me, &h, "Import", main_markup(Some(ONE_AT_A_TIME)));
    };
    let Some(pending) = take_pending(&s, &f.import) else {
        return page(&me, &h, "Import", main_markup(Some(NOT_READY)));
    };
    let vouched = f.consent.as_deref() == Some("yes");
    import_response(s, me, h, pending, choice, vouched, turn).await
}

/// How long the page waits for an import before it says it is still going.
const WAIT: Duration = Duration::from_secs(20);

fn still_markup() -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { "Still importing" } }
                p { "This is a long file. It carries on by itself, so you can leave this page. Import contacts shows how far it is, and what it did when it's done." }
                div.form-actions {
                    a.btn.btn-primary href="/settings/import-export" { "Import contacts" }
                    a.btn href="/contacts" { "Contacts" }
                }
            }
        }
    }
}

pub async fn cancel_import(
    State(s): S,
    Extension(me): Extension<Person>,
    Form(f): Form<ImportForm>,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    take_pending(&s, &f.import);
    Redirect::to("/settings/import-export").into_response()
}

pub async fn export_contacts(State(s): S, Extension(me): Extension<Person>) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    let actor = format!("person:{}", me.email);
    let now = now_ms();
    let exported =
        s.db.call(move |c| {
            let tx = c.transaction()?;
            let (bytes, count) = ie::export_csv(&tx)?;
            db::activity(
                &tx,
                &actor,
                "exported contacts",
                "settings",
                &format!("{count} contacts"),
                now,
            )?;
            tx.commit()?;
            Ok((bytes, count))
        })
        .await;
    let Ok((bytes, _)) = exported else {
        return oops();
    };
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"highwest-contacts.csv\"",
            ),
        ],
        bytes,
    )
        .into_response()
}
