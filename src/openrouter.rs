//! The chat model Cx Agent asks: OpenRouter's chat completions API, behind a trait
//! the tests put a fake behind. Calls block, so callers run them off the async threads. Errors
//! carry fixed codes only, never the provider's words, which could echo a key or a message.

use crate::email::Secret;
use crate::webhooks::{Net, Outcome, failure, pinned};
use serde_json::{Value, json};
use std::io::{self, Read};
use std::time::{Duration, Instant};

const HOST: &str = "openrouter.ai";
const BASE: &str = "https://openrouter.ai/api/v1";
/// The largest answer read. A reply is a few hundred words.
const MAX_ANSWER: usize = 64 * 1024;
pub const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelError {
    /// Worth one more try.
    Temporary(&'static str),
    Permanent(&'static str),
    BadKey,
    Refused,
    /// An answer that is not the one asked for. Nothing of it is used.
    BadOutput(&'static str),
}

impl ModelError {
    pub fn code(self) -> &'static str {
        match self {
            ModelError::Temporary(c) | ModelError::Permanent(c) | ModelError::BadOutput(c) => c,
            ModelError::BadKey => "bad_key",
            ModelError::Refused => "refused",
        }
    }
}

pub struct Prompt {
    /// Compiled into HighWest. Nothing anybody typed is ever part of it.
    pub system: &'static str,
    /// Everything anybody typed, as data in labelled blocks.
    pub user: String,
}

pub trait ChatModel: Send + Sync {
    /// The key works. Asks for no completion, so it costs nothing.
    fn check(&self, key: &Secret) -> Result<(), ModelError>;
    /// One answer, as the JSON object `schema` describes.
    fn answer(
        &self,
        key: &Secret,
        model: &str,
        prompt: &Prompt,
        schema: &Value,
        max_tokens: u32,
    ) -> Result<Value, ModelError>;
}

pub struct OpenRouter {
    pub net: Net,
}

impl Default for OpenRouter {
    fn default() -> Self {
        OpenRouter {
            net: Net {
                total: TIMEOUT,
                ..Net::default()
            },
        }
    }
}

/// The error an answer other than 200 stands for.
fn refused(response: ureq::Response) -> ModelError {
    let status = i64::from(response.status());
    let mut text = Vec::new();
    // One that can't be read leaves the status to speak for itself.
    let _ = response
        .into_reader()
        .take(MAX_ANSWER as u64)
        .read_to_end(&mut text);
    let body: Value = serde_json::from_slice(&text).unwrap_or_default();
    refusal(status, &body["error"])
}

fn unanswered(why: Outcome) -> ModelError {
    match why {
        Outcome::TooSlow => ModelError::Temporary("timeout"),
        Outcome::NotPublic => ModelError::Permanent("not_public"),
        Outcome::Certificate => ModelError::Permanent("certificate"),
        _ => ModelError::Temporary("unreachable"),
    }
}

/// OpenRouter's error codes (its "Errors and Debugging" page), as a status or inside a 200.
/// `error` is its error object, looked at to tell causes apart and never kept.
fn refusal(status: i64, error: &Value) -> ModelError {
    // A name with no model behind it: documented as the type `not_found`, and answered as a 400
    // whose message says so.
    let unknown = error["metadata"]["error_type"] == "not_found"
        || error["message"]
            .as_str()
            .is_some_and(|m| m.contains("not a valid model"));
    if unknown && matches!(status, 400 | 404 | 503) {
        return ModelError::Permanent("no_model");
    }
    match status {
        401 => ModelError::BadKey,
        402 => ModelError::Permanent("no_credit"),
        403 => ModelError::Permanent("blocked"),
        408 => ModelError::Temporary("timeout"),
        429 => ModelError::Temporary("rate_limited"),
        // No provider of the model meets the request's rules: documented as 503, and as 404 where
        // a filter leaves none. A 503 typed `provider_overloaded` is a passing one. No other 503
        // says which it is, so none is retried and the words shown claim neither.
        404 => ModelError::Permanent("no_provider"),
        503 if error["metadata"]["error_type"] != "provider_overloaded" => {
            ModelError::Permanent("no_provider")
        }
        500..=599 => ModelError::Temporary("provider_error"),
        _ => ModelError::Permanent("not_accepted"),
    }
}

impl OpenRouter {
    /// One request to `openrouter.ai` and nowhere else: no redirect, no proxy, public addresses
    /// only. The only headers of ours are the key and the content type.
    fn ask(&self, key: &Secret, path: &str, body: Option<&Value>) -> Result<Value, ModelError> {
        let started = Instant::now();
        let url = format!("{BASE}{path}");
        // Room over the answer for the encrypted handshake.
        let (agent, url) =
            pinned(&self.net, HOST, &url, started, 2 * MAX_ANSWER).map_err(unanswered)?;
        let method = if body.is_some() { "POST" } else { "GET" };
        let request = agent
            .request(method, &url)
            .set("Authorization", &format!("Bearer {}", key.0));
        let answered = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        let response = match answered {
            Ok(r) if r.status() == 200 => r,
            Ok(r) | Err(ureq::Error::Status(_, r)) => return Err(refused(r)),
            Err(ureq::Error::Transport(t)) => return Err(unanswered(failure(&t))),
        };
        let mut text = Vec::new();
        response
            .into_reader()
            .take(MAX_ANSWER as u64 + 1)
            .read_to_end(&mut text)
            .map_err(|e| match e.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    ModelError::Temporary("timeout")
                }
                _ => ModelError::BadOutput("cut_off"),
            })?;
        if text.len() > MAX_ANSWER {
            return Err(ModelError::BadOutput("oversized"));
        }
        serde_json::from_slice(&text).map_err(|_| ModelError::BadOutput("unreadable"))
    }
}

/// The JSON object a chat completion answered with, or why there is none.
fn content(answer: &Value) -> Result<Value, ModelError> {
    // A 200 can still carry an error, on its own or beside half an answer.
    for error in [&answer["error"], &answer["choices"][0]["error"]] {
        if !error.is_null() {
            return Err(refusal(error["code"].as_i64().unwrap_or(502), error));
        }
    }
    let choice = &answer["choices"][0];
    match choice["finish_reason"].as_str() {
        Some("stop") => {}
        Some("length") => return Err(ModelError::BadOutput("cut_off")),
        Some("content_filter") => return Err(ModelError::Refused),
        Some("error") => return Err(ModelError::Temporary("provider_error")),
        _ => return Err(ModelError::BadOutput("unreadable")),
    }
    let message = &choice["message"];
    if message["refusal"].as_str().is_some_and(|r| !r.is_empty()) {
        return Err(ModelError::Refused);
    }
    message["content"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(Value::is_object)
        .ok_or(ModelError::BadOutput("unreadable"))
}

impl ChatModel for OpenRouter {
    fn check(&self, key: &Secret) -> Result<(), ModelError> {
        let about = self.ask(key, "/key", None)?;
        // A management key reads accounts but cannot ask for a reply.
        if !about["data"].is_object() || about["data"]["is_management_key"] == true {
            return Err(ModelError::BadKey);
        }
        Ok(())
    }

    fn answer(
        &self,
        key: &Secret,
        model: &str,
        prompt: &Prompt,
        schema: &Value,
        max_tokens: u32,
    ) -> Result<Value, ModelError> {
        // The model id goes in the body only, never in the address or a header.
        let body = json!({
            "model": model,
            "messages": [
                { "role": "system", "content": prompt.system },
                { "role": "user", "content": prompt.user },
            ],
            "max_tokens": max_tokens,
            "stream": false,
            "response_format": {
                "type": "json_schema",
                "json_schema": { "name": "reply", "strict": true, "schema": schema },
            },
            // Only providers that honour the schema, don't collect what is sent and are zero data
            // retention. The owner's own OpenRouter settings decide whether `zdr` also admits
            // ones that keep it to check for abuse.
            "provider": { "require_parameters": true, "data_collection": "deny", "zdr": true },
        });
        content(&self.ask(key, "/chat/completions", Some(&body))?)
    }
}
