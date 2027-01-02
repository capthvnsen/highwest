//! Live calls. The `voice` program (written in Blood, in `voice/`) holds each call's connection:
//! it listens, times the turns and stops talking when the caller cuts in. HighWest starts it,
//! passes Twilio's checked connections through to it, and answers each turn it asks about at
//! `/voice/turn`. While it is not running, calls go the plain `<Gather>` way.

use crate::openrouter::ModelError;
use crate::{AppState, email, inbox};
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

/// Where `voice` asks for each turn.
pub const TURN: &str = "/voice/turn";
const TOKEN: &str = "x-voice-token";
/// The longest one connection is carried. HighWest ends the call itself well before.
const MOST: Duration = Duration::from_secs(30 * 60);
const ANSWER_WITHIN: Duration = Duration::from_secs(3);
const HEAD_MOST: usize = 4096;

pub struct Voice {
    /// Proves HighWest to the program and the program to HighWest. New on every start.
    token: String,
    /// Where the program listens on this machine, 0 while it does not run.
    port: AtomicU16,
    /// Answers being thought about before the caller has certainly finished, by call, with the
    /// question each was for.
    guesses: Mutex<HashMap<i64, (String, Thinking)>>,
}

/// What a model has written so far, and how it ended.
pub type Thinking = watch::Receiver<(String, Option<Result<Value, ModelError>>)>;

/// More calls than this at once leave no guesses worth keeping.
const MOST_GUESSES: usize = 256;

impl Default for Voice {
    fn default() -> Self {
        Voice {
            token: inbox::random_key() + &inbox::random_key(),
            port: AtomicU16::new(0),
            guesses: Mutex::default(),
        }
    }
}

impl Voice {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The port the program listens on, 0 when it stops.
    pub fn listens_at(&self, port: u16) {
        self.port.store(port, Ordering::Relaxed);
    }

    pub fn running(&self) -> bool {
        self.port.load(Ordering::Relaxed) != 0
    }

    /// Keeps the answer to `question` for the turn that may soon ask it. A newer one replaces it.
    pub(crate) fn guessed(&self, call: i64, question: String, answer: Thinking) {
        let mut guesses = self.guesses.lock().unwrap_or_else(PoisonError::into_inner);
        if guesses.len() >= MOST_GUESSES {
            guesses.clear();
        }
        guesses.insert(call, (question, answer));
    }

    /// The answer already under way, when it was asked exactly `question` and has not failed.
    pub(crate) fn guess(&self, call: i64, question: &str) -> Option<Thinking> {
        let mut guesses = self.guesses.lock().unwrap_or_else(PoisonError::into_inner);
        let (asked, answer) = guesses.remove(&call)?;
        let failed = matches!(answer.borrow().1, Some(Err(_)));
        (asked == question && !failed).then_some(answer)
    }

    pub(crate) fn asks(&self, headers: &HeaderMap) -> bool {
        headers
            .get(TOKEN)
            .is_some_and(|t| email::same(t.as_bytes(), self.token.as_bytes()))
    }

    /// Passes a call's connection on to the program, whose own words complete the handshake.
    /// None when this is no such request or the program will not take it.
    pub(crate) async fn connect(&self, line: &str, req: &mut Parts) -> Option<Response> {
        let port = self.port.load(Ordering::Relaxed);
        let upgrade = req.extensions.remove::<OnUpgrade>()?;
        let wanted = |name: header::HeaderName| req.headers.get(name)?.to_str().ok();
        if port == 0 || !wanted(header::UPGRADE)?.eq_ignore_ascii_case("websocket") {
            return None;
        }
        let nonce = wanted(header::SEC_WEBSOCKET_KEY)?;
        let hello = format!(
            "GET /call/{line} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {nonce}\r\nX-Voice-Token: {}\r\n\r\n",
            self.token
        );
        let opened = tokio::time::timeout(ANSWER_WITHIN, open(port, &hello)).await;
        let (mut inside, accept, early) = opened.ok()?.ok()??;
        tokio::spawn(async move {
            let Ok(outside) = upgrade.await else { return };
            let mut outside = TokioIo::new(outside);
            let carry = async {
                outside.write_all(&early).await?;
                tokio::io::copy_bidirectional(&mut outside, &mut inside).await
            };
            let _ = tokio::time::timeout(MOST, carry).await;
        });
        Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header(header::SEC_WEBSOCKET_ACCEPT, accept)
            .body(Body::empty())
            .ok()
    }
}

/// The program's connection, its half of the handshake, and anything it sent right behind it.
async fn open(port: u16, hello: &str) -> std::io::Result<Option<(TcpStream, String, Vec<u8>)>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.set_nodelay(true)?;
    stream.write_all(hello.as_bytes()).await?;
    let mut got = Vec::new();
    let end = loop {
        if let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if got.len() > HEAD_MOST || stream.read_buf(&mut got).await? == 0 {
            return Ok(None);
        }
    };
    let early = got.split_off(end + 4);
    let head = String::from_utf8_lossy(&got);
    let accept = head
        .lines()
        .filter_map(|l| l.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-accept"))
        .map(|(_, value)| value.to_owned());
    Ok(accept
        .filter(|_| head.starts_with("HTTP/1.1 101 "))
        .map(|accept| (stream, accept, early)))
}

/// Keeps the program running beside HighWest, which listens on `here`. Without the program, or
/// without the public https address Twilio needs for a live call, there is nothing to keep.
pub fn spawn(app: Arc<AppState>, here: SocketAddr) {
    let program = std::env::var("HW_VOICE").unwrap_or_else(|_| "/voice".to_owned());
    if !app.origin.starts_with("https://") || !std::path::Path::new(&program).is_file() {
        return;
    }
    // The program asks on 127.0.0.1.
    if !here.ip().is_unspecified() && here.ip() != Ipv4Addr::LOCALHOST {
        eprintln!("live calls are off: HighWest does not listen on 127.0.0.1");
        return;
    }
    tokio::spawn(async move {
        let mut wait = 1;
        loop {
            let began = Instant::now();
            let ended = run(&app.voice, &program, here.port()).await;
            app.voice.listens_at(0);
            match ended {
                Ok(status) => eprintln!("live calls stopped: {status}"),
                Err(e) => eprintln!("live calls stopped: {e}"),
            }
            if began.elapsed() > Duration::from_secs(60) {
                wait = 1;
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
            wait = (wait * 2).min(60);
        }
    });
}

/// Runs the program once, until it ends.
pub async fn run(
    voice: &Voice,
    program: &str,
    here: u16,
) -> std::io::Result<std::process::ExitStatus> {
    let mut child = tokio::process::Command::new(program)
        .env_clear()
        .env("VOICE_TOKEN", &voice.token)
        .env("HIGHWEST_PORT", here.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut said = String::new();
    // Held until the end, so the program never writes to a closed pipe.
    let mut out = child.stdout.take().map(BufReader::new);
    if let Some(out) = &mut out {
        let first = out.read_line(&mut said);
        let _ = tokio::time::timeout(Duration::from_secs(10), first).await;
    }
    match said.trim().parse::<u16>() {
        Ok(port) if port != 0 => voice.listens_at(port),
        _ => {
            child.kill().await?;
            return Err(std::io::Error::other("it never said where it listens"));
        }
    }
    child.wait().await
}
