//! Settings, then Team alerts: the mobile number a workflow texts each of the business's own
//! people at. Admins only; an email alert goes to the address they sign in with.

use crate::alerts::{self, Person as Staff};
use crate::auth::{Person, Role};
use crate::email_ui::admin_only;
use crate::web::{ALERT, clean, icon, oops, shell, shown_phone, theme_of, typed_phone};
use crate::{AppState, db, inbox, now_ms, texts};
use axum::extract::{Extension, Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, html};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::sync::Arc;

type S = State<Arc<AppState>>;

#[derive(Deserialize)]
pub struct Mobile {
    person: i64,
    #[serde(default)]
    mobile: String,
}

fn markup(me: &Person, h: &HeaderMap, rows: &[(Staff, bool)], typed: Option<&Mobile>) -> Markup {
    let body = html! {
        main.page.page-form {
            div.page-head { h1.t-page { "Team alerts" } }
            p { "A workflow's \u{201c}Alert the team\u{201d} step tells your own people by email, at the address they sign in with, or by text at the mobile number here. People show here once they have opened HighWest." }
            p { "Save a number only if that person has agreed to get work alerts by text at it. They can reply STOP at any time, and START to get them again." }
            div.rows {
                @for (p, stopped) in rows {
                    @let bad = typed.filter(|t| t.person == p.id);
                    @let shown = match bad {
                        Some(t) => t.mobile.clone(),
                        None => p.mobile.as_deref().map(shown_phone).unwrap_or_default().into_owned(),
                    };
                    div.row.inbox-row id=(format!("person-{}", p.id)) {
                        div.row-main {
                            span.row-title { span { (p.shown()) } }
                            @if !p.name.is_empty() { span.row-sub.row-to { (p.email) } }
                            @if *stopped { span.row-sub.row-to { "This number replied STOP, so it gets no texts." } }
                            form.inline-form method="post" action="/settings/alerts" {
                                input type="hidden" name="person" value=(p.id);
                                input.input type="tel" name="mobile" value=(shown) maxlength="40" autocomplete="off" placeholder="Mobile number" aria-label=(format!("Mobile number of {}", p.shown())) aria-invalid=[bad.map(|_| "true")];
                                button.btn.btn-sm type="submit" { "Save" }
                            }
                            @if bad.is_some() {
                                div.notice.notice-danger role="alert" { (icon(ALERT)) div.notice-body { span.notice-title { "Use a US or Canadian mobile number, like +1 415 555 0123, or leave it empty." } } }
                            }
                        }
                    }
                }
            }
        }
    };
    shell(
        me,
        theme_of(h),
        "/settings/alerts",
        "Team alerts",
        &[
            ("Settings", "/settings"),
            ("Team alerts", "/settings/alerts"),
        ],
        body,
    )
}

async fn render(s: &AppState, me: &Person, h: &HeaderMap, typed: Option<&Mobile>) -> Response {
    let rows =
        s.db.call(|c| {
            alerts::staff(c)?
                .into_iter()
                .filter(|p| !p.gone)
                .map(|p| {
                    let stopped = match &p.mobile {
                        Some(n) => inbox::opted_out(c, "text", n)?,
                        None => false,
                    };
                    Ok((p, stopped))
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await;
    let status = if typed.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    match rows {
        Ok(rows) => (status, markup(me, h, &rows, typed)).into_response(),
        Err(_) => oops(),
    }
}

pub async fn page(State(s): S, Extension(me): Extension<Person>, h: HeaderMap) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    render(&s, &me, &h, None).await
}

pub async fn save(
    State(s): S,
    Extension(me): Extension<Person>,
    h: HeaderMap,
    Form(f): Form<Mobile>,
) -> Response {
    if me.role != Role::Admin {
        return admin_only();
    }
    let number = match typed_phone(&clean(&f.mobile)) {
        Ok(None) => None,
        Ok(Some(n)) if texts::textable(&n) => Some(n),
        _ => return render(&s, &me, &h, Some(&f)).await,
    };
    let (id, actor) = (f.person, format!("person:{}", me.email));
    let saved = s.db.call(move |c| {
        let tx = c.unchecked_transaction()?;
        let now = now_ms();
        let email: Option<String> = tx
            .query_row(
                "UPDATE staff SET mobile = ?1, mobile_by = ?2, mobile_at = ?3
                 WHERE id = ?4 AND mobile IS NOT ?1 RETURNING email",
                params![number, actor, now, id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(email) = email {
            let did = match number {
                Some(_) => "saved an alert number, agreed to by its owner",
                None => "removed an alert number",
            };
            db::activity(&tx, &actor, did, "staff", &email, now)?;
        }
        tx.commit()
    });
    match saved.await {
        Ok(()) => Redirect::to(&format!("/settings/alerts#person-{id}")).into_response(),
        Err(_) => oops(),
    }
}
