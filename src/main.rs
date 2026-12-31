use highwest::{AppState, HEADERS_WITHIN, auth, db, engine, origin_of, serve};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn need(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        eprintln!("{name} is not set");
        std::process::exit(2);
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let started = Instant::now();
    let origin = origin_of(&need("HW_PUBLIC_URL")).unwrap_or_else(|| {
        eprintln!("HW_PUBLIC_URL must be exactly scheme://host[:port]");
        std::process::exit(2);
    });
    let built_in = highwest::sign_in::mode(&std::env::var("HW_SIGN_IN").unwrap_or_default())
        .unwrap_or_else(|| {
            eprintln!("HW_SIGN_IN must be built-in, or unset to use a sign-in service");
            std::process::exit(2);
        });
    let statements = if built_in {
        auth::Statements::without_signer()
    } else {
        auth::Statements::new(
            need("HW_ISSUER"),
            need("HW_INSTALL_ID"),
            need("HW_IDENTITY_URL"),
        )
    };
    // The platform's per-app secret. Without it HighWest runs, and email stays off.
    let seal = std::env::var("HW_SECRET")
        .ok()
        .and_then(|s| highwest::email::SealKey::from_secret(&s));
    if seal.is_none() {
        eprintln!("HW_SECRET is not set; email cannot be connected");
    }
    let google = highwest::google::Google::from_env(
        |name| std::env::var(name).unwrap_or_default(),
        seal.is_some(),
    );
    let proxies =
        highwest::public::Proxies::parse(&std::env::var("HW_TRUSTED_PROXY").unwrap_or_default())
            .unwrap_or_else(|| {
                eprintln!(
                    "HW_TRUSTED_PROXY must be addresses or address/length ranges, comma separated"
                );
                std::process::exit(2);
            });
    let home_url = highwest::home_url(&std::env::var("HW_HOME_URL").unwrap_or_default())
        .unwrap_or_else(|| {
            eprintln!("HW_HOME_URL must be a whole web address, like https://example.com/apps");
            std::process::exit(2);
        });
    let data = PathBuf::from(std::env::var("HW_DATA_DIR").unwrap_or_else(|_| "/data".into()));
    let listen = std::env::var("HW_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());

    let path = data.join("highwest.db");
    let mut conn = db::open(&path).unwrap_or_else(|e| {
        eprintln!("cannot open the database: {e}");
        std::process::exit(1);
    });
    if let Err(e) = db::migrate(&mut conn, &path, db::MIGRATIONS) {
        eprintln!("migration failed: {e}");
        std::process::exit(1);
    }
    let restore_marker = data.join(".restored-at");
    if let Err(e) = engine::pause_if_restored(&conn, &restore_marker, highwest::now_ms()) {
        eprintln!("cannot read the restore marker: {e}");
        std::process::exit(1);
    }
    if let Err(e) = highwest::inbox::mark_start(&conn, highwest::now_ms()) {
        eprintln!("cannot mark the start: {e}");
        std::process::exit(1);
    }
    if let Err(e) = db::set_setting(&conn, highwest::booking_mail::ORIGIN, &origin) {
        eprintln!("cannot keep the address: {e}");
        std::process::exit(1);
    }
    if built_in {
        let admin = std::env::var("HW_ADMIN_EMAIL").unwrap_or_default();
        match highwest::sign_in::first_admin(&conn, &admin, &origin, highwest::now_ms()) {
            // The one secret ever written to the log: there is no other way in yet.
            Ok(highwest::sign_in::Start::Link(link)) => eprintln!(
                "SETUP LINK for the first admin (works once, for 24 hours; a restart replaces it): {link}"
            ),
            Ok(highwest::sign_in::Start::Nothing) => {}
            Ok(highwest::sign_in::Start::NeedAdmin) => {
                eprintln!("HW_ADMIN_EMAIL must be the first admin's email address");
                std::process::exit(2);
            }
            Err(e) => {
                eprintln!("cannot set up sign-in: {e}");
                std::process::exit(1);
            }
        }
    }
    let key_hashes = highwest::api::Hashes::read(&conn).unwrap_or_else(|e| {
        eprintln!("cannot read the keys: {e}");
        std::process::exit(1);
    });
    let db = db::Db::start(conn);
    let wake = Arc::new(tokio::sync::Notify::new());
    let state = Arc::new(AppState {
        db: db.clone(),
        statements,
        origin,
        log: true,
        restore_marker,
        wake: wake.clone(),
        seal,
        endpoints: highwest::email::Endpoints::default(),
        outbox: Arc::default(),
        pending_imports: Default::default(),
        moving: Default::default(),
        pending_texts: Default::default(),
        hooks: Default::default(),
        cx: Default::default(),
        tests: Default::default(),
        stopped_at: Default::default(),
        home_url,
        public_api: std::env::var("HW_PUBLIC_API").is_ok_and(|v| v == "1"),
        key_hashes,
        proxies,
        known: Default::default(),
        google,
        voice: Default::default(),
    });
    engine::spawn(db.clone(), wake, state.after_tick(), state.outbox.clone());
    highwest::send::spawn(state.clone());
    highwest::spawn_reply_checks(state.clone());
    highwest::webhooks::spawn(state.clone());
    highwest::cx::spawn(state.clone());
    highwest::webstep::spawn(state.clone());
    highwest::move_data::spawn(state.clone());
    highwest::photos::spawn(state.clone());
    highwest::push::spawn(state.clone());
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| {
            eprintln!("cannot listen on {listen}: {e}");
            std::process::exit(1);
        });
    if let Ok(here) = listener.local_addr() {
        highwest::voice::spawn(state.clone(), here.port());
    }
    eprintln!("ready in {} ms", started.elapsed().as_millis());

    let stop = Arc::new(tokio::sync::Notify::new());
    let serving = tokio::spawn(serve(listener, state.clone(), HEADERS_WITHIN, {
        let stop = stop.clone();
        async move { stop.notified().await }
    }));
    shutdown_signal().await;
    // Stop taking requests, give running ones 5 s, then checkpoint and close.
    stop.notify_one();
    let most = Duration::from_secs(5);
    let _ = tokio::join!(tokio::time::timeout(most, serving), state.hooks.drain(most));
    db.close().await;
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
