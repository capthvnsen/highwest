//! Settings → Import and export.

use crate::auth::{Person, Role};
use crate::import_export::{self as ie, ImportPlan, ImportSummary, PendingImport};
use crate::web::{bare, icon, oops, shell, theme_of};
use crate::{AppState, db, now_ms};
use axum::body::Bytes;
use axum::extract::multipart::MultipartError;
use axum::extract::{Extension, Form, Multipart, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use std::sync::Arc;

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

fn page(me: &Person, h: &HeaderMap, title: &str, body: Markup) -> Response {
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

fn notice(problem: Option<&str>) -> Markup {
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
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            (notice(problem))
            section.card.section {
                div.section-head { h2.t-section { "Import contacts" } }
                form.stack method="post" action="/settings/import-export/preview" enctype="multipart/form-data" {
                    div.field {
                        label for="file" { "CSV file" }
                        input.input id="file" name="file" type="file" accept=".csv,text/csv" required aria-describedby="columns";
                        p.t-meta id="columns" { "Columns read: Name (or First name and Last name), Email, Phone and Company. Up to 1 MB." }
                    }
                    button.btn.btn-primary type="submit" { (icon(UPLOAD)) "Preview import" }
                }
            }
            section.card.section {
                div.section-head { h2.t-section { "Export contacts" } }
                form method="post" action="/settings/import-export/export" data-native {
                    button.btn type="submit" { (icon(DOWNLOAD)) "Export contacts" }
                }
            }
        }
    }
}

pub async fn import_export_page(
    State(_s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
) -> Response {
    if me.role != Role::Admin {
        return refused();
    }
    page(&me, &h, "Import", main_markup(None))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

fn skipped_table(skipped: &[ie::SkippedRow]) -> Markup {
    html! {
        @if !skipped.is_empty() {
            table.table {
                thead { tr { th { "Row" } th { "Name, email or phone" } th { "Why it was skipped" } } }
                tbody {
                    @for row in skipped.iter().take(50) {
                        tr { td.num { (row.row) } td { (row.who) } td { (row.reason) } }
                    }
                }
            }
            @if skipped.len() > 50 { p.t-meta { "+" (skipped.len() - 50) " more" } }
        }
    }
}

fn preview_markup(id: &str, filename: &str, not_imported: &[String], plan: &ImportPlan) -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { "Import contacts" } }
                div.t-meta { (filename) }
                div.rows {
                    div.row { div.row-main { span.row-title { (plural(plan.added, "new contact", "new contacts")) } } }
                    @if plan.matched > 0 {
                        div.row { div.row-main { span.row-title { (plural(plan.matched, "row matches a contact already in Contacts", "rows match contacts already in Contacts")) } } }
                    }
                    div.row { div.row-main { span.row-title { (plural(plan.skipped.len(), "row skipped", "rows skipped")) } } }
                }
                @if !not_imported.is_empty() {
                    p { "Not imported: " (not_imported.join(", ")) }
                }
                (skipped_table(&plan.skipped))
                @if plan.matched > 0 {
                    // Outside the button row, joined to the import form by its id.
                    fieldset.field {
                        legend.field-label { "Rows that match a contact" }
                        label.choice { input.radio type="radio" form="import-go" name="matches" value="skip" required; span { "Skip them" } }
                        label.choice { input.radio type="radio" form="import-go" name="matches" value="update-empty" required; span { "Fill empty fields on those contacts" } }
                    }
                }
                @if plan.added == 0 && plan.matched == 0 {
                    p { "Nothing in this file can be imported. Fix the rows above, then choose the file again." }
                }
                div.form-actions {
                    // The browser's own send: reloading after a lost answer repeats it exactly,
                    // where reloading this preview would send the file again as a new import.
                    @if plan.added > 0 || plan.matched > 0 {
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

fn result_markup(summary: &ImportSummary) -> Markup {
    html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Settings" } }
            (crate::forms_ui::settings_tabs("import-export"))
            section.card.section {
                div.section-head { h2.t-section { "Import finished" } }
                div.rows {
                    div.row { div.row-main { span.row-title { (plural(summary.added, "contact added", "contacts added")) } } }
                    @if summary.matched > 0 {
                        div.row { div.row-main { span.row-title { (plural(summary.matched, "row matched a contact already in Contacts", "rows matched contacts already in Contacts")) } } }
                    }
                    div.row { div.row-main { span.row-title { (plural(summary.updated, "contact updated", "contacts updated")) } } }
                    div.row { div.row-main { span.row-title { (plural(summary.skipped.len(), "row skipped", "rows skipped")) } } }
                }
                (skipped_table(&summary.skipped))
                div.form-actions {
                    a.btn.btn-primary href="/contacts" { "Contacts" }
                    a.btn href="/settings/import-export" { "Import another file" }
                }
            }
        }
    }
}

async fn upload(mut multipart: Multipart) -> Result<(String, Bytes), &'static str> {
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

fn prune_and_insert(s: &AppState, id: String, pending: PendingImport) -> bool {
    match s.pending_imports.lock() {
        Ok(mut map) => {
            let now = now_ms();
            map.retain(|_, p| now - p.at <= ie::PENDING_KEEP_MS);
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
    let parsed = match ie::parse_file(&filename, &bytes) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            return page(&me, &h, "Import", main_markup(Some(refusal.sentence())));
        }
    };
    let content = match String::from_utf8(bytes.to_vec()) {
        Ok(content) => content,
        Err(_) => {
            return page(
                &me,
                &h,
                "Import",
                main_markup(Some(ie::Refusal::Encoding.sentence())),
            );
        }
    };
    let not_imported = parsed.not_imported.clone();
    let plan = match s.db.call(move |c| ie::plan(c, &parsed)).await {
        Ok(plan) => plan,
        Err(_) => return oops(),
    };
    let id = crate::email::random_token();
    let pending = PendingImport {
        content,
        actor: format!("import:{}", me.email),
        at: now_ms(),
    };
    if !prune_and_insert(&s, id.clone(), pending) {
        return oops();
    }
    page(
        &me,
        &h,
        "Import contacts",
        preview_markup(&id, &filename, &not_imported, &plan),
    )
}

#[derive(Deserialize)]
pub struct ImportForm {
    import: String,
    matches: Option<String>,
}

fn take_pending(s: &AppState, id: &str) -> Option<PendingImport> {
    let mut map = s.pending_imports.lock().ok()?;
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
) -> Response {
    let actor = format!("import:{}", me.email);
    if pending.actor != actor {
        return page(
            &me,
            &h,
            "Import",
            main_markup(Some(
                "That import is no longer ready. Choose the file again.",
            )),
        );
    }
    let parsed = match ie::parse_file("contacts.csv", pending.content.as_bytes()) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            return page(&me, &h, "Import", main_markup(Some(refusal.sentence())));
        }
    };
    let owner = me.email.clone();
    let commit_actor = actor.clone();
    let summary = match s
        .db
        .call(move |c| ie::commit_rows(c, &parsed, choice, &commit_actor, &owner, now_ms()))
        .await
    {
        Ok(summary) => summary,
        Err(_) => return oops(),
    };
    page(&me, &h, "Import finished", result_markup(&summary))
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
    let Some(pending) = take_pending(&s, &f.import) else {
        return page(
            &me,
            &h,
            "Import",
            main_markup(Some(
                "That import is no longer ready. Choose the file again.",
            )),
        );
    };
    import_response(s, me, h, pending, choice).await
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
