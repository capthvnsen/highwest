pub mod alerts;
mod alerts_ui;
pub mod api;
pub mod assets;
pub mod auth;
mod board_ui;
pub mod booking_mail;
mod booking_ui;
pub mod calendar;
mod calendar_ui;
mod canvas;
mod clients;
mod contacts_ui;
mod conversations;
pub mod cx;
mod cx_ui;
pub mod db;
pub mod design;
pub mod email;
mod email_ui;
pub use email_ui::{recheck_replies, spawn_reply_checks};
mod agents_ui;
pub mod engine;
pub mod fields;
mod fields_ui;
pub mod flowhook;
mod forms_ui;
pub mod google;
mod google_ui;
pub mod groups;
mod groups_ui;
pub mod import_export;
mod import_ui;
pub mod inbox;
mod keys_ui;
mod mcp;
pub mod move_client;
pub mod move_data;
mod move_number;
mod move_ui;
pub mod move_workflows;
mod move_workflows_ui;
mod oauth;
mod once;
pub mod openrouter;
mod outbox_ui;
pub mod photos;
pub mod public;
pub mod push;
pub mod receptionist;
pub mod report;
pub mod ringtest;
pub mod send;
pub mod setup;
mod setup_copy;
pub mod sign_in;
mod stages;
pub mod texts;
mod texts_ui;
pub mod time;
pub mod tools;
mod trial;
pub mod visits;
pub mod voice;
mod web;
pub mod webhooks;
mod webhooks_ui;
pub mod webstep;
mod workflow_edit;
mod workflow_ui;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit};
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::response::Redirect;
use axum::routing::{any, get, post};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{NotForContentType, Predicate, SizeAbove};
use tower_http::timeout::TimeoutLayer;

pub struct AppState {
    pub db: db::Db,
    pub statements: auth::Statements,
    /// HighWest's own origin (scheme, host, port), the only one a page POST may come from.
    pub origin: String,
    pub log: bool,
    /// `/data/.restored-at`, left by the platform after a restore.
    pub restore_marker: std::path::PathBuf,
    /// Tells the scheduler a write may have started a run.
    pub wake: Arc<tokio::sync::Notify>,
    /// Seals provider keys; derived from `HW_SECRET`. Without it email cannot be connected.
    pub seal: Option<email::SealKey>,
    /// Where provider APIs live: the real ones, except in tests.
    pub endpoints: email::Endpoints,
    /// Tells the sender a message may be ready to go.
    pub outbox: Arc<tokio::sync::Notify>,
    /// Uploads staged between their preview and the second click; never written to the database.
    pub pending_imports: import_export::PendingImports,
    /// The move from an old account: where that account is, and what wakes the move.
    pub moving: move_data::Moving,
    /// Provider keys sealed between listing a text account's numbers and the pick; memory only.
    pub pending_texts: texts::PendingTextConnections,
    /// Outgoing webhooks: how they reach the network and what is in flight.
    pub hooks: webhooks::Hooks,
    /// Cx Agent: the model it asks and what is in flight.
    pub cx: cx::Agent,
    /// How many workflow tests each caller has asked for in the last minute.
    pub tests: tools::Tests,
    /// `HW_HOME_URL`: where "Back to" goes, instead of the page that signs people in.
    pub home_url: Option<String>,
    /// `HW_PUBLIC_API=1`: keys can be made and `/api/v1` answers.
    pub public_api: bool,
    pub key_hashes: api::Hashes,
    /// The proxies in front of HighWest, from `HW_TRUSTED_PROXY`.
    pub proxies: public::Proxies,
    /// The unsubscribe tokens and webhook keys HighWest issued.
    pub known: public::Known,
    /// Google Calendar free and busy times, when this server is set up for them.
    pub google: google::Google,
    /// The program that holds live calls.
    pub voice: voice::Voice,
    /// The time a key's or an agent's call is made at: 0, as the program leaves it, is the
    /// machine's clock. A test stops it, so the times it books mean the same on any day.
    pub stopped_at: AtomicI64,
}

impl AppState {
    /// Now, for a key's or an agent's call.
    pub(crate) fn call_time(&self) -> i64 {
        match self.stopped_at.load(Ordering::Relaxed) {
            0 => now_ms(),
            at => at,
        }
    }

    /// Who the scheduler wakes after each pass: a step may have left them work.
    pub fn after_tick(&self) -> Vec<Arc<tokio::sync::Notify>> {
        vec![
            self.hooks.wake.clone(),
            self.hooks.web.wake.clone(),
            self.hooks.photos.clone(),
            self.hooks.phones.clone(),
            self.cx.wake.clone(),
        ]
    }
}

/// HighWest's own origin from `HW_PUBLIC_URL`, written the way browsers send it: exactly
/// `scheme://host[:port]` with an optional `/`, the default port dropped. Anything else is `None`.
pub fn origin_of(url: &str) -> Option<String> {
    let url = url.trim().to_ascii_lowercase();
    let url = url.strip_suffix('/').unwrap_or(&url);
    let (scheme, rest) = url.split_once("://")?;
    let default = match scheme {
        "https" => "443",
        "http" => "80",
        _ => return None,
    };
    let (host, port) = rest.split_once(':').unwrap_or((rest, default));
    let host_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok =
        port.parse::<u16>().is_ok_and(|p| p > 0) && port.bytes().all(|b| b.is_ascii_digit());
    if !host_ok || !port_ok {
        return None;
    }
    Some(if port == default {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    })
}

/// `HW_HOME_URL` as given: unset or empty is none, anything but a plain web address is refused.
pub fn home_url(raw: &str) -> Option<Option<String>> {
    if raw.is_empty() {
        return Some(None);
    }
    let web = (raw.starts_with("https://") || raw.starts_with("http://"))
        && raw.bytes().all(|b| (b'!'..=b'~').contains(&b));
    web.then(|| Some(raw.to_owned()))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// How long a caller may take to send a request's headers, or leave a connection idle.
pub const HEADERS_WITHIN: Duration = Duration::from_secs(30);

/// Serves the app on `listener` until `stop`, then lets running requests finish. Each request
/// carries the address that opened its connection, which is how a signed-out visitor is counted.
/// Open connections are capped, per address and in all, and one past a cap is closed at once.
/// Not `axum::serve`, which waits forever for a caller who never finishes the headers.
pub async fn serve(
    listener: TcpListener,
    state: Arc<AppState>,
    headers_within: Duration,
    stop: impl Future<Output = ()>,
) {
    let mut stop = std::pin::pin!(stop);
    // No request before this is read, so no link or key HighWest issued is taken for a guess.
    loop {
        let loading = state.clone();
        if state.db.call(move |c| loading.known.load(c)).await.is_ok() {
            break;
        }
        eprintln!("cannot read the links and keys; trying again before taking requests");
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
            () = &mut stop => return,
        }
    }
    let caps = public::Open::within_this_process();
    let router = TowerToHyperService::new(app(state.clone()));
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(headers_within);
    let (ending, ended) = tokio::sync::watch::channel(());
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        let Ok((stream, peer)) = accepted else {
            // Out of file handles and the like: wait rather than spin.
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let from = (!state.proxies.trusts(peer.ip())).then_some(peer.ip());
        let Some(place) = caps.take(from) else {
            continue; // dropping the stream closes it
        };
        let router = router.clone();
        let service = service_fn(move |mut req: Request<Incoming>| {
            req.extensions_mut().insert(ConnectInfo(peer));
            router.call(req)
        });
        let conn = http
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        let mut ended = ended.clone();
        tokio::spawn(async move {
            let _place = place;
            let mut conn = std::pin::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => return,
                _ = ended.changed() => conn.as_mut().graceful_shutdown(),
            }
            let _ = conn.await;
        });
    }
    drop(listener);
    drop(ended);
    let _ = ending.send(());
    // Every connection holds a receiver until it is done.
    ending.closed().await;
}

pub fn app(state: Arc<AppState>) -> Router {
    let compress = SizeAbove::new(256)
        .and(NotForContentType::GRPC)
        .and(NotForContentType::IMAGES)
        .and(NotForContentType::const_new("font/"));
    let router = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/", get(|| async { Redirect::to("/today") }))
        .route("/today", get(web::today))
        .route("/report", get(report::page))
        .route("/setup", get(setup::page))
        .route("/setup/email", post(setup::check_records))
        .route("/setup/text", post(setup::send_text))
        .route("/setup/booking", post(setup::make_booking))
        .route("/setup/workflow", post(setup::make_workflow))
        .route("/settings", get(web::settings).post(web::update_settings))
        .route("/settings/time-zone", post(web::first_time_zone))
        .route(
            "/settings/forms",
            get(forms_ui::forms_page).post(forms_ui::add_form),
        )
        .route(
            "/settings/forms/{id}",
            get(forms_ui::form_page).post(forms_ui::save_form),
        )
        .route("/settings/forms/{id}/snippet", get(forms_ui::snippet_page))
        .route(
            "/settings/forms/{id}/delete",
            get(forms_ui::delete_page).post(forms_ui::delete_form),
        )
        .route(
            "/settings/email",
            get(email_ui::email_page).post(email_ui::connect),
        )
        .route("/settings/email/key", post(email_ui::replace_key))
        .route("/settings/email/replies", post(email_ui::check_replies))
        .route("/settings/email/records", post(email_ui::check_records))
        .route("/settings/email/test", post(email_ui::send_test))
        .route(
            "/settings/texts",
            get(texts_ui::texts_page).post(texts_ui::connect),
        )
        .route("/settings/texts/key", post(texts_ui::replace_key))
        .route("/settings/texts/calls", post(texts_ui::save_calls))
        .route("/settings/texts/numbers", post(texts_ui::numbers))
        .route(
            "/settings/texts/move",
            get(move_number::page).post(move_number::write_message),
        )
        .route(
            "/settings/texts/registration",
            post(move_number::check_registration),
        )
        .route(
            "/settings/texts/remove",
            get(texts_ui::remove_page).post(texts_ui::remove),
        )
        .route(
            "/settings/alerts",
            get(alerts_ui::page).post(alerts_ui::save),
        )
        .route(
            "/settings/email/remove",
            get(email_ui::remove_page).post(email_ui::remove),
        )
        .route("/settings/cx", get(cx_ui::page).post(cx_ui::save))
        .route("/settings/cx/key", post(cx_ui::connect))
        .route("/settings/cx/try", post(cx_ui::try_it))
        .route("/settings/cx/bench", get(cx_ui::bench))
        .route("/settings/cx/robot", post(cx_ui::robot))
        .route("/settings/cx/phone", get(ringtest::page))
        .route("/settings/cx/phone/token", post(ringtest::token))
        .route("/settings/cx/phone/ring", post(ringtest::ring))
        .route("/settings/cx/phone/push", post(ringtest::push))
        .route("/settings/cx/phone/log", post(ringtest::log))
        .route(
            "/settings/cx/key/remove",
            get(cx_ui::remove_key_page).post(cx_ui::remove_key),
        )
        .route("/settings/cx/knowledge/new", get(cx_ui::new_entry))
        .route("/settings/cx/knowledge", post(cx_ui::add_entry))
        .route(
            "/settings/cx/knowledge/{id}",
            get(cx_ui::edit_entry).post(cx_ui::save_entry),
        )
        .route(
            "/settings/cx/knowledge/{id}/remove",
            get(cx_ui::remove_entry_page).post(cx_ui::remove_entry),
        )
        .route(
            "/settings/apps",
            get(webhooks_ui::apps_page).post(webhooks_ui::add),
        )
        .route("/settings/apps/new", get(webhooks_ui::new_page))
        .route(
            "/settings/apps/{id}",
            get(webhooks_ui::webhook_page).post(webhooks_ui::save),
        )
        .route("/settings/apps/{id}/test", post(webhooks_ui::send_test))
        .route("/settings/apps/{id}/again", post(webhooks_ui::send_again))
        .route("/settings/apps/{id}/on", post(webhooks_ui::turn_on))
        .route("/settings/apps/{id}/off", post(webhooks_ui::turn_off))
        .route(
            "/settings/apps/{id}/delete",
            get(webhooks_ui::delete_page).post(webhooks_ui::delete),
        )
        .route(
            "/settings/clients",
            get(clients::clients_page).post(clients::add),
        )
        .route("/settings/clients/new", get(clients::new_page))
        .route(
            "/settings/clients/{id}/remove",
            get(clients::remove_page).post(clients::remove),
        )
        .route("/settings/agents", get(agents_ui::page))
        .route("/settings/agents/undo", post(agents_ui::undo))
        .route("/settings/keys", post(keys_ui::add))
        .route("/settings/keys/new", get(keys_ui::new_page))
        .route(
            "/settings/keys/{id}/revoke",
            get(keys_ui::revoke_page).post(keys_ui::revoke),
        )
        .route(
            "/settings/fields",
            get(fields_ui::fields_page).post(fields_ui::add),
        )
        .route(
            "/settings/fields/{id}",
            get(fields_ui::field_page).post(fields_ui::save),
        )
        .route("/settings/fields/{id}/archive", post(fields_ui::archive))
        .route("/settings/fields/{id}/restore", post(fields_ui::restore))
        .route(
            "/settings/stages",
            get(stages::stages_page).post(stages::add),
        )
        .route(
            "/settings/stages/{id}",
            get(stages::stage_page).post(stages::save),
        )
        .route("/settings/stages/{id}/move", post(stages::shift_page))
        .route("/settings/stages/{id}/remove", post(stages::remove_page))
        .route("/settings/pipelines", post(stages::new_pipeline))
        .route("/settings/pipelines/{id}", post(stages::save_pipeline))
        .route("/settings/pipelines/{id}/move", post(stages::move_pipeline))
        .route(
            "/settings/pipelines/{id}/remove",
            post(stages::drop_pipeline),
        )
        .route(
            "/settings/move/workflows",
            get(move_workflows_ui::list_page)
                .post(move_workflows_ui::bring_in)
                .route_layer(DefaultBodyLimit::max(move_workflows_ui::MAX_FILE + 100_000)),
        )
        .route(
            "/settings/move/workflows/names",
            post(move_workflows_ui::add_names),
        )
        .route(
            "/settings/move/workflows/{id}",
            get(move_workflows_ui::one_page),
        )
        .route(
            "/settings/move/workflows/{id}/note",
            post(move_workflows_ui::check_note),
        )
        .route(
            "/settings/move/workflows/{id}/remove",
            post(move_workflows_ui::remove),
        )
        .route(
            "/settings/import-export/fields",
            post(import_ui::map_columns),
        )
        .route(
            "/settings/import-export",
            get(import_ui::import_export_page),
        )
        .route(
            "/settings/import-export/preview",
            post(import_ui::preview_import)
                .route_layer(DefaultBodyLimit::max(import_export::MAX_FILE + 100_000)),
        )
        .route(
            "/settings/import-export/import",
            post(import_ui::commit_import),
        )
        .route(
            "/settings/import-export/cancel",
            post(import_ui::cancel_import),
        )
        .route(
            "/settings/import-export/export",
            post(import_ui::export_contacts),
        )
        .route("/settings/move", get(move_ui::page))
        .route("/settings/move/check", post(move_ui::check))
        .route("/settings/move/start", post(move_ui::start))
        .route("/settings/move/consent", post(move_ui::consent))
        .route("/settings/move/again", post(move_ui::again))
        .route("/settings/move/carry-on", post(move_ui::carry_on))
        .route("/settings/move/finish", post(move_ui::finish))
        .route("/settings/import-export/setup", post(setup_copy::download))
        .route(
            "/settings/import-export/setup/preview",
            post(setup_copy::preview)
                .route_layer(DefaultBodyLimit::max(setup_copy::MAX_FILE + 100_000)),
        )
        .route(
            "/settings/import-export/setup/bring",
            post(setup_copy::commit),
        )
        .route("/today/answers/{id}", post(forms_ui::settle_answer))
        .route("/today/hooks/{id}", post(forms_ui::settle_hook))
        .route("/today/senders/{id}", post(forms_ui::settle_sender))
        .route("/today/held/{form}", get(forms_ui::held_page))
        .route("/today/held/{form}/ignore", post(forms_ui::ignore_held))
        .route("/calendar", get(calendar_ui::week))
        .route(
            "/calendar/new",
            get(calendar_ui::new_booking).post(calendar_ui::add_booking),
        )
        .route(
            "/calendar/block",
            get(calendar_ui::new_block).post(calendar_ui::add_block),
        )
        .route("/calendar/bookings/{id}", get(calendar_ui::booking))
        .route(
            "/calendar/bookings/{id}/reschedule",
            post(calendar_ui::reschedule),
        )
        .route("/calendar/bookings/{id}/cancel", post(calendar_ui::cancel))
        .route(
            "/calendar/bookings/{id}/no-show",
            post(calendar_ui::no_show),
        )
        .route(
            "/calendar/bookings/{id}/remove",
            post(calendar_ui::remove_block),
        )
        .route(
            "/calendar/types",
            get(calendar_ui::types).post(calendar_ui::add_type),
        )
        .route(
            "/calendar/types/{id}",
            get(calendar_ui::type_page).post(calendar_ui::save_type),
        )
        .route(
            "/calendar/hours",
            get(calendar_ui::hours).post(calendar_ui::save_hours),
        )
        .route("/calendar/google/connect", post(google_ui::connect))
        .route(
            "/calendar/google/return",
            get(google_ui::returned).post(google_ui::finish),
        )
        .route("/calendar/google/disconnect", post(google_ui::disconnect))
        .route("/conversations", get(conversations::conversations))
        .route("/conversations/{id}", get(conversations::conversation_page))
        .route(
            "/conversations/{id}/messages/{message_id}",
            get(conversations::whole_message_page),
        )
        .route(
            "/conversations/{id}/photo",
            // A phone's photo as it was taken; what is over the limit is read and let go.
            post(conversations::add_photo).route_layer(DefaultBodyLimit::max(25_000_000)),
        )
        .route("/conversations/{id}/photos/{photo}", get(photos::serve))
        .route("/phone", get(push::page).post(push::turn_on))
        .route("/phone/test", post(push::test))
        .route("/phone/state", get(push::state))
        .route("/phone/renew", post(push::renew))
        .route("/phone/{id}/remove", post(push::turn_off))
        .route("/app.webmanifest", get(push::manifest))
        .route("/sw.js", get(push::worker))
        .route("/conversations/{id}/reply", post(conversations::reply))
        .route("/conversations/{id}/read", post(conversations::mark_read))
        .route("/conversations/{id}/done", post(conversations::finish))
        .route(
            "/conversations/{id}/pause",
            post(conversations::pause_agent),
        )
        .route(
            "/conversations/{id}/hand-back",
            post(conversations::hand_back),
        )
        .route("/groups", get(groups_ui::list).post(groups_ui::create))
        .route("/groups/new", get(groups_ui::new_page))
        .route("/groups/{id}", get(groups_ui::page).post(groups_ui::save))
        .route("/groups/{id}/frame", get(groups_ui::frame))
        .route("/groups/{id}/test", post(groups_ui::send_test))
        .route(
            "/groups/{id}/confirm",
            get(groups_ui::confirm_page).post(groups_ui::confirm),
        )
        .route("/groups/{id}/stop", post(groups_ui::stop))
        .route("/groups/{id}/resume", post(groups_ui::resume))
        .route("/groups/{id}/delete", post(groups_ui::delete))
        .route(
            "/contacts",
            get(contacts_ui::contacts).post(web::add_contact),
        )
        .route("/contacts/lists", post(contacts_ui::add_list))
        .route(
            "/contacts/lists/{id}/delete",
            post(contacts_ui::delete_list),
        )
        .route("/contacts/bulk", post(contacts_ui::bulk))
        .route("/pipeline", get(board_ui::pipeline))
        .route("/pipeline/deals", post(web::add_deal))
        .route("/pipeline/deals/new", get(web::new_deal))
        .route(
            "/pipeline/deals/{id}",
            get(web::deal_page).post(web::update_deal),
        )
        .route(
            "/pipeline/deals/{id}/move",
            get(web::move_deal_page).post(web::move_deal),
        )
        .route("/pipeline/deals/{id}/notes", post(web::add_deal_note))
        .route("/pipeline/deals/{id}/tasks", post(web::add_deal_task))
        .route("/tasks/{id}/done", post(web::finish_task))
        .route("/tasks/{id}/reopen", post(web::reopen_task))
        .route("/contacts/new", get(web::new_contact))
        .route("/contacts/{id}", get(web::contact_page))
        .route(
            "/contacts/{id}/edit",
            get(web::edit_contact).post(web::update_contact),
        )
        .route("/contacts/{id}/notes", post(web::add_note))
        .route("/contacts/{id}/email", post(web::send_email))
        .route("/contacts/{id}/text", post(web::send_text))
        .route("/messages/{id}/stop", post(outbox_ui::stop_texts))
        .route("/messages/{id}/keep", post(outbox_ui::keep_texting))
        .route("/messages/{id}", get(outbox_ui::message_page))
        .route("/messages/{id}/send", post(outbox_ui::approve_message))
        .route("/messages/{id}/discard", post(outbox_ui::discard_message))
        .route("/messages/{id}/done", post(outbox_ui::reply_done))
        .route("/contacts/{id}/tasks", post(web::add_contact_task))
        .route("/contacts/{id}/tags", post(web::tag_contact))
        .route(
            "/contacts/{id}/fields",
            // Every field's longest text, as a form writes it.
            post(web::save_fields).route_layer(DefaultBodyLimit::max(8_000_000)),
        )
        .route("/contacts/{id}/consent", post(web::set_consent))
        .route("/contacts/{id}/opt-out/remove", post(web::remove_opt_out))
        .route("/contacts/{id}/archive", post(web::archive_contact))
        .route("/contacts/{id}/restore", post(web::restore_contact))
        .route(
            "/contacts/{id}/delete",
            get(web::delete_contact_page).post(web::delete_contact),
        )
        .route("/theme", post(web::set_theme))
        .route("/back-to-bluewest", get(web::back_to_bluewest))
        .route(
            "/workflows",
            get(workflow_ui::workflows_page).post(workflow_ui::create_workflow_page),
        )
        .route("/workflows/{id}", get(workflow_ui::workflow_page))
        .route("/workflows/{id}/step", post(workflow_ui::save_step_page))
        .route(
            "/workflows/{id}/email/{node}",
            get(workflow_ui::email_preview_page),
        )
        .route(
            "/workflows/{id}/email/{node}/frame",
            get(workflow_ui::email_preview_frame),
        )
        .route(
            "/workflows/{id}/try-request",
            post(workflow_ui::try_request_page),
        )
        .route(
            "/workflows/{id}/trigger",
            post(workflow_ui::save_trigger_page),
        )
        .route("/workflows/{id}/name", post(workflow_ui::save_name_page))
        .route(
            "/workflows/{id}/settings",
            post(workflow_ui::save_settings_page),
        )
        .route(
            "/workflows/{id}/add",
            get(workflow_ui::old_add_link).post(workflow_ui::add_step),
        )
        .route("/workflows/{id}/join", post(workflow_ui::join_step))
        .route("/workflows/{id}/draft", post(workflow_ui::old_builder_page))
        .route(
            "/workflows/{id}/condition",
            post(workflow_ui::old_builder_page),
        )
        .route(
            "/workflows/{id}/delete-step",
            post(workflow_ui::old_builder_page),
        )
        .route("/workflows/{id}/remove", post(workflow_ui::remove_step))
        .route("/workflows/{id}/move", post(workflow_ui::move_step))
        .route(
            "/workflows/{id}/add-trigger",
            post(workflow_ui::add_trigger),
        )
        .route(
            "/workflows/{id}/new-address",
            post(workflow_ui::new_address),
        )
        .route("/workflows/{id}/example", post(workflow_ui::paste_example))
        .route(
            "/workflows/{id}/remove-trigger",
            post(workflow_ui::remove_trigger),
        )
        .route(
            "/workflows/{id}/discard",
            post(workflow_ui::discard_changes),
        )
        .route(
            "/workflows/{id}/publish",
            get(workflow_ui::publish_diff_page).post(workflow_ui::publish_page),
        )
        .route("/workflows/{id}/copy", post(workflow_ui::copy_page))
        .route("/workflows/{id}/delete", post(workflow_ui::delete_page))
        .route(
            "/workflows/{id}/{state}",
            post(workflow_ui::workflow_switch),
        )
        .route(
            "/workflows/{id}/start",
            get(workflow_ui::start_page).post(workflow_ui::start_for_contact),
        )
        .route("/workflows/{id}/runs", get(workflow_ui::run_history_page))
        .route("/runs/{id}", get(workflow_ui::run_page))
        .route("/runs/{id}/stop", post(workflow_ui::stop_run_page))
        .route("/runs/{id}/retry", post(workflow_ui::retry_run_page))
        .route("/runs/{id}/request/send", post(outbox_ui::send_request))
        .route(
            "/runs/{id}/request/discard",
            post(outbox_ui::discard_request),
        )
        .route("/workflows/resume", post(web::resume_workflows))
        .route(
            "/api/workflows",
            get(web::list_workflows).post(web::create_workflow),
        )
        .route("/api/workflows/{id}", get(web::view_workflow))
        .route("/api/workflows/{id}/draft", post(web::save_workflow_draft))
        .route(
            "/api/workflows/{id}/settings",
            post(web::save_workflow_settings),
        )
        .route(
            "/api/workflows/{id}/start",
            post(web::start_workflow_by_hand),
        )
        .route("/api/workflows/{id}/publish", post(web::publish_workflow))
        .route("/api/workflows/{id}/copy", post(web::copy_workflow))
        .route("/api/workflows/{id}/delete", post(web::delete_workflow))
        .route("/api/workflows/{id}/on", post(web::turn_on_workflow))
        .route("/api/workflows/{id}/off", post(web::turn_off_workflow))
        .route("/api/workflows/{id}/pause", post(web::pause_workflow))
        .route("/api/workflows/{id}/resume", post(web::resume_workflow))
        .route("/api/workflows/{id}/runs", get(web::workflow_runs))
        .route("/api/runs/{id}", get(web::workflow_run))
        .route("/api/runs/{id}/stop", post(web::stop_workflow_run))
        .route("/api/runs/{id}/retry", post(web::retry_workflow_run))
        .route("/a/{hash}/{*name}", get(assets::serve))
        .route("/_bw/wake-at", get(web::wake_at))
        .route("/_bw/keys", post(api::platform_make))
        .route("/_bw/keys/revoke", post(api::platform_revoke))
        .route("/_bw/tools/{name}", post(tools::call))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::authorization_server),
        )
        .route("/oauth/register", post(oauth::register))
        .route(
            "/oauth/authorize",
            get(oauth::authorize_page).post(oauth::authorize_answer),
        )
        .route("/oauth/token", post(oauth::token))
        // Every method and every path below, so each answer there is JSON and needs a key.
        .route("/api/v1", any(api::call))
        .route("/api/v1/", any(api::call))
        .route("/api/v1/{*rest}", any(api::call))
        .route("/mcp", any(mcp::call))
        .fallback(web::not_found);
    // Only with built-in sign-in: without it these paths stay unknown, as they always were.
    let router = if state.statements.built_in() {
        router
            .route("/sign-in", get(sign_in::sign_in_page).post(sign_in::ask))
            .route(
                "/sign-in/{token}",
                get(sign_in::link_page).post(sign_in::follow),
            )
            .route("/sign-out", post(sign_in::sign_out))
            .route(
                "/settings/people",
                get(sign_in::people_page).post(sign_in::add_person),
            )
            .route("/settings/people/{id}", post(sign_in::change_role))
            .route("/settings/people/{id}/remove", post(sign_in::remove_person))
            .route(
                "/settings/people/{id}/sign-out",
                post(sign_in::sign_out_everywhere),
            )
    } else {
        router
    };
    #[cfg(debug_assertions)]
    let router = router.route("/_test/panic", get(web::test_panic));
    router
        .layer(middleware::from_fn_with_state(
            once::Sent::default(),
            once::once,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), web::guard))
        // Outside the sign-in check: it answers the public paths and passes everything else on.
        .layer(middleware::from_fn_with_state(
            public::Gate::new(state.clone()),
            public::serve,
        ))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .layer(CompressionLayer::new().compress_when(compress))
        .layer(CatchPanicLayer::custom(web::panicked))
        .layer(middleware::from_fn_with_state(state.clone(), web::frame))
        .with_state(state)
}
