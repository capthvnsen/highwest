//! Reads an old account for a move to HighWest. It can only read: there is one way to
//! send a GET, and one to POST to the search addresses `Search` lists. Nothing else goes out.

use crate::email::Secret;
use serde_json::Value;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the pages call the old system: the only place that names it to a person.
pub(crate) const OLD_NAME: &str = "GoHighLevel";
pub const BASE: &str = "https://services.leadconnectorhq.com";
/// The most of one answer that is read.
const MAX_BODY: u64 = 16 << 20;
/// A wait up to this long is waited out here; a longer one is handed back.
const SHORT_WAIT: Duration = Duration::from_secs(12);
/// The account's burst window, for an answer that doesn't say.
const WINDOW_MS: i64 = 10_000;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, PartialEq)]
pub enum Trouble {
    /// The key is wrong, or lacks this permission.
    BadKey(&'static str),
    /// The key is not for this location.
    NoAccess,
    /// The old account doesn't let this location's workflows be read. Not the key's fault.
    WorkflowsNotEnabled,
    /// Asked too much: again after this many milliseconds.
    Wait(i64),
    /// No answer, or one that can't be read: worth trying again.
    Temporary,
    NotFound,
    /// Any other refusal, by its status.
    Refused(u16),
}

pub type Answer<T> = Result<T, Trouble>;

/// The only addresses that are ever posted to. Both read.
#[derive(Clone, Copy, Debug)]
pub enum Search {
    Contacts,
    Deals,
}

impl Search {
    fn path(self) -> &'static str {
        match self {
            Search::Contacts => "/contacts/search",
            Search::Deals => "/opportunities/search",
        }
    }

    fn needs(self) -> &'static str {
        match self {
            Search::Contacts => "contacts.readonly",
            Search::Deals => "opportunities.readonly",
        }
    }
}

/// When the account may be asked again, shared by everything that asks it.
pub type Pace = Arc<Mutex<Option<Instant>>>;

pub struct Client {
    base: String,
    token: Secret,
    pub location: String,
    pace: Pace,
    agent: ureq::Agent,
}

/// An id of the old account as it may stand in an address: anything else is not asked for.
pub fn plain_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn ahead(ms: i64) -> Duration {
    Duration::from_millis(ms.clamp(0, DAY_MS) as u64)
}

/// How long the headers say to wait before asking again, if they do.
fn told_to_wait(res: &ureq::Response) -> Option<i64> {
    let number = |name: &str| res.header(name)?.trim().parse::<i64>().ok();
    if number("X-RateLimit-Daily-Remaining").is_some_and(|n| n <= 0) {
        // The reference says 00:00 UTC, and that this header is in milliseconds.
        let now = crate::now_ms();
        let midnight = DAY_MS - now.rem_euclid(DAY_MS);
        let reset = number("X-RateLimit-Daily-Reset").filter(|ms| (1..=DAY_MS).contains(ms));
        return Some(reset.unwrap_or(midnight));
    }
    if number("X-RateLimit-Remaining").is_some_and(|n| n <= 0) {
        let window = number("X-RateLimit-Interval-Milliseconds").unwrap_or(WINDOW_MS);
        return Some(window.clamp(1, DAY_MS));
    }
    None
}

fn value(res: ureq::Response) -> Answer<Value> {
    let mut body = Vec::new();
    res.into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|_| Trouble::Temporary)?;
    if body.len() as u64 > MAX_BODY {
        return Err(Trouble::Refused(413));
    }
    serde_json::from_slice(&body).map_err(|_| Trouble::Temporary)
}

impl Client {
    pub fn new(base: String, token: Secret, location: String, pace: Pace) -> Client {
        Client {
            base,
            token,
            location,
            pace,
            // No redirects: the key must never follow one to another host.
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(30))
                .redirects(0)
                .user_agent("HighWest")
                .build(),
        }
    }

    fn pause(&self, ms: i64) {
        *self.pace.lock().unwrap() = Some(Instant::now() + ahead(ms));
    }

    /// Sends one request, waiting out the account's short limits.
    fn ask(
        &self,
        needs: &'static str,
        send: impl Fn() -> Result<ureq::Response, Box<ureq::Error>>,
    ) -> Answer<Value> {
        let mut tries = 0;
        loop {
            let free = *self.pace.lock().unwrap();
            if let Some(wait) = free.and_then(|at| at.checked_duration_since(Instant::now())) {
                if wait > SHORT_WAIT {
                    return Err(Trouble::Wait(wait.as_millis() as i64));
                }
                std::thread::sleep(wait);
            }
            let answer = send();
            let (status, res) = match answer {
                Ok(res) => (res.status(), res),
                Err(e) => match *e {
                    ureq::Error::Status(status, res) => (status, res),
                    ureq::Error::Transport(_) => return Err(Trouble::Temporary),
                },
            };
            let wait = told_to_wait(&res);
            if let Some(ms) = wait {
                self.pause(ms);
            }
            return match status {
                200..300 => value(res),
                401 => Err(Trouble::BadKey(needs)),
                403 => {
                    let said = value(res).unwrap_or_default();
                    Err(if said["code"] == "WORKFLOW_API_NOT_ENABLED_FOR_LOCATION" {
                        Trouble::WorkflowsNotEnabled
                    } else {
                        Trouble::NoAccess
                    })
                }
                404 => Err(Trouble::NotFound),
                429 => {
                    let after = res
                        .header("Retry-After")
                        .and_then(|v| v.trim().parse::<i64>().ok())
                        .map(|s| s.clamp(1, DAY_MS / 1000) * 1000);
                    let ms = wait.max(after).unwrap_or(WINDOW_MS);
                    self.pause(ms);
                    tries += 1;
                    if tries < 3 && ahead(ms) <= SHORT_WAIT {
                        continue;
                    }
                    Err(Trouble::Wait(ms))
                }
                // Redirects are never followed; timeouts and server errors pass.
                300..=399 | 408 | 500.. => Err(Trouble::Temporary),
                other => Err(Trouble::Refused(other)),
            };
        }
    }

    fn signed(&self, r: ureq::Request) -> ureq::Request {
        r.set("Authorization", &format!("Bearer {}", self.token.0))
            .set("Version", "v3")
            .set("Accept", "application/json")
    }

    pub fn get(&self, path: &str, query: &[(&str, &str)], needs: &'static str) -> Answer<Value> {
        self.ask(needs, || {
            let r = self.agent.get(&format!("{}{path}", self.base));
            let r = query.iter().fold(r, |r, (k, v)| r.query(k, v));
            self.signed(r).call().map_err(Box::new)
        })
    }

    pub fn search(&self, what: Search, body: &Value) -> Answer<Value> {
        self.ask(what.needs(), || {
            let r = self.agent.post(&format!("{}{}", self.base, what.path()));
            crate::email::json_send(self.signed(r), body.clone()).map_err(Box::new)
        })
    }

    /// The account's workflows, each with its id, name and status.
    pub fn workflows(&self) -> Answer<Vec<Value>> {
        let found = self.get(
            "/workflows/",
            &[("locationId", &self.location)],
            "workflows.readonly",
        )?;
        Ok(found["workflows"].as_array().cloned().unwrap_or_default())
    }

    /// One workflow whole: `workflowId`, `status`, `definition` and `warnings`.
    pub fn workflow(&self, id: &str) -> Answer<Value> {
        if !plain_id(id) {
            return Err(Trouble::NotFound);
        }
        self.get(
            &format!("/workflows/{id}/definition"),
            &[("locationId", &self.location)],
            "workflows.readonly",
        )
    }
}
