//! Static files built into the binary, served under one content hash so they cache for a year.

use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

const FILES: &[(&str, &str, &[u8])] = &[
    (
        "bw.css",
        "text/css; charset=utf-8",
        include_bytes!("../assets/bw.css"),
    ),
    (
        "hw.css",
        "text/css; charset=utf-8",
        include_bytes!("../assets/hw.css"),
    ),
    (
        "hw.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/hw.js"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/app.js"),
    ),
    (
        "phone.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/phone.js"),
    ),
    (
        "telnyx.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/telnyx.js"),
    ),
    (
        "ringtest.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/ringtest.js"),
    ),
    (
        "canvas.css",
        "text/css; charset=utf-8",
        include_bytes!("../assets/canvas.css"),
    ),
    (
        "canvas.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/canvas.js"),
    ),
    (
        "logo-tile.svg",
        "image/svg+xml",
        include_bytes!("../assets/logo-tile.svg"),
    ),
    (
        "fonts/funnel-display.woff2",
        "font/woff2",
        include_bytes!("../assets/fonts/funnel-display.woff2"),
    ),
    (
        "fonts/funnel-sans.woff2",
        "font/woff2",
        include_bytes!("../assets/fonts/funnel-sans.woff2"),
    ),
    (
        "fonts/plex-mono-400.woff2",
        "font/woff2",
        include_bytes!("../assets/fonts/plex-mono-400.woff2"),
    ),
];

// bw.css names its fonts relatively, so one hash in the folder covers every file.
static HASH: LazyLock<String> = LazyLock::new(|| {
    let mut h = Sha256::new();
    for (name, _, body) in FILES {
        h.update(name.as_bytes());
        h.update(body);
    }
    h.finalize()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
});

pub fn url(name: &str) -> String {
    format!("/a/{}/{name}", *HASH)
}

pub async fn serve(Path((hash, name)): Path<(String, String)>) -> Response {
    match FILES.iter().find(|(n, _, _)| *n == name) {
        Some((_, ctype, body)) if hash == *HASH => (
            [
                (header::CONTENT_TYPE, *ctype),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            *body,
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
