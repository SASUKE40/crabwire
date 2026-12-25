//! Slack Web API client. Tokens, response addresses and what Slack writes in errors never leave this file.

use crate::{Error, app::SharedApp, core::delivery};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;
use url::Url;

pub const DEFAULT_URL: &str = "https://slack.com/api";
/// Apps are invited by people. crabwire never lets itself, or anybody else, into a channel.
const NEVER: &[&str] = &[
    "conversations.join",
    "conversations.invite",
    "conversations.inviteShared",
    "channels.join",
    "channels.invite",
    "groups.invite",
    "admin.conversations.invite",
];
const RATE_REPEATS: u32 = 3;
/// A caller does not wait longer than this for Slack to take calls again.
const MAX_PAUSE_S: f64 = 60.0;

/// Slack's error codes that say something useful to a caller. Others are reported as a plain refusal.
const KNOWN: &[&str] = &[
    "account_inactive",
    "already_reacted",
    "cant_post_message",
    "channel_not_found",
    "invalid_auth",
    "invalid_blocks",
    "invalid_cursor",
    "invalid_name",
    "invalid_thread_ts",
    "is_archived",
    "message_not_found",
    "missing_scope",
    "msg_too_long",
    "no_reaction",
    "not_allowed_token_type",
    "not_authed",
    "not_in_channel",
    "ratelimited",
    "restricted_action",
    "thread_not_found",
    "token_expired",
    "token_revoked",
    "too_many_reactions",
    "user_not_found",
];
/// The token itself is the problem, so trying again cannot help.
const TERMINAL: &[&str] = &[
    "invalid_auth",
    "token_revoked",
    "token_expired",
    "account_inactive",
    "not_authed",
    "not_allowed_token_type",
    "missing_scope",
    // Our own findings about a token that Slack accepts.
    "wrong_team",
];

#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// Slack understood the call and refused it.
    Refused(&'static str),
    Http(u16),
    /// Seconds until Slack takes calls again.
    RateLimited(f64),
    /// The connection could not be made, so nothing happened.
    Unreachable,
    /// The call was sent and its answer was lost.
    Unknown,
    /// One of the calls this client never makes.
    Forbidden,
}

impl Failure {
    /// True when only a new token or a restart can help.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Refused(code) => TERMINAL.contains(code),
            Self::Http(status) => (400..500).contains(status) && ![408, 425, 429].contains(status),
            Self::Forbidden => true,
            _ => false,
        }
    }
    /// True when Slack may have acted on the call.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown) || matches!(self, Self::Http(status) if *status >= 500)
    }
    /// True for trouble on the way or inside Slack, which says nothing about the token.
    pub fn is_service_trouble(&self) -> bool {
        !self.is_terminal() && !matches!(self, Self::Refused(_))
    }
    /// Short name for status and audit.
    pub fn code(&self) -> String {
        match self {
            Self::Refused(code) => (*code).into(),
            Self::Http(status) => format!("http_{status}"),
            Self::RateLimited(_) => "ratelimited".into(),
            Self::Unreachable => "unreachable".into(),
            Self::Unknown => "no_answer".into(),
            Self::Forbidden => "not_allowed".into(),
        }
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        match f {
            Failure::RateLimited(_) => {
                Self::rate_limited("Slack takes no more calls right now. Try again in a minute.")
            }
            Failure::Unknown => Self::new(502, "ambiguous", "Slack did not answer in time, so the result is unknown."),
            Failure::Unreachable => Self::upstream("Slack cannot be reached."),
            Failure::Forbidden => {
                Self::forbidden("crabwire never joins a channel or invites anyone. Ask a person to do it.")
            }
            other => Self::upstream(format!("Slack refused the call ({}).", other.code())),
        }
    }
}

/// A successful answer.
#[derive(Debug)]
pub struct Answer {
    pub body: Value,
    /// Scopes of the token, from the response header.
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Api {
    base: String,
}

/// Limits of one call.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout: Duration,
    /// How often a rate-limited call is repeated.
    pub repeats: u32,
    pub max_pause: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(30), repeats: RATE_REPEATS, max_pause: MAX_PAUSE_S }
    }
}

impl Api {
    pub fn new(base: &str) -> Self {
        Self { base: base.trim_end_matches('/').into() }
    }

    /// Whether `url` is on the server that stands in for Slack, which only the `api_url` setting can name.
    pub fn is_stand_in(&self, url: &Url) -> bool {
        self.base != DEFAULT_URL && Url::parse(&self.base).is_ok_and(|base| base.origin() == url.origin())
    }

    /// The same for a WebSocket address, whose origin differs in the scheme.
    pub fn is_stand_in_host(&self, url: &Url) -> bool {
        let same = |base: Url| base.host() == url.host() && base.port_or_known_default() == url.port_or_known_default();
        self.base != DEFAULT_URL && Url::parse(&self.base).is_ok_and(same)
    }

    pub async fn call(
        &self,
        app: &SharedApp,
        token: &str,
        method: &str,
        params: &impl Serialize,
    ) -> Result<Answer, Failure> {
        self.call_with(app, token, method, params, Limits::default()).await
    }

    pub async fn call_with(
        &self,
        app: &SharedApp,
        token: &str,
        method: &str,
        params: &impl Serialize,
        limits: Limits,
    ) -> Result<Answer, Failure> {
        if NEVER.contains(&method) {
            return Err(Failure::Forbidden);
        }
        let form = form(serde_json::to_value(params).unwrap_or_default());
        let mut repeats = 0;
        loop {
            match self.attempt(app, token, method, &form, limits.timeout).await {
                Err(Failure::RateLimited(pause)) if repeats < limits.repeats && pause <= limits.max_pause => {
                    repeats += 1;
                    tokio::time::sleep(Duration::from_secs_f64(pause)).await;
                }
                other => return other,
            }
        }
    }

    async fn attempt(
        &self,
        app: &SharedApp,
        token: &str,
        method: &str,
        form: &[(String, String)],
        timeout: Duration,
    ) -> Result<Answer, Failure> {
        let request =
            app.net.api.post(format!("{}/{method}", self.base)).timeout(timeout).bearer_auth(token).form(form);
        let response =
            request.send().await.map_err(|e| if e.is_connect() { Failure::Unreachable } else { Failure::Unknown })?;
        let (status, headers) = (response.status().as_u16(), response.headers().clone());
        let pause = || delivery::retry_after(&headers).unwrap_or(1.0);
        if status == 429 {
            return Err(Failure::RateLimited(pause()));
        }
        if !response.status().is_success() {
            return Err(Failure::Http(status));
        }
        let body: Value = response.json().await.map_err(|_| Failure::Unknown)?;
        if body["ok"] != true {
            let code = body["error"].as_str().unwrap_or_default();
            if matches!(code, "ratelimited" | "rate_limited") {
                return Err(Failure::RateLimited(pause()));
            }
            if matches!(code, "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout") {
                return Err(Failure::Http(500));
            }
            return Err(Failure::Refused(KNOWN.iter().find(|k| **k == code).copied().unwrap_or("refused")));
        }
        let scopes = headers.get("x-oauth-scopes").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let scopes = scopes.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        Ok(Answer { body, scopes })
    }

    /// All pages of a listing, up to `pages`. `key` names the member that holds the rows.
    pub async fn pages(
        &self,
        app: &SharedApp,
        token: &str,
        method: &str,
        mut params: Value,
        key: &str,
        pages: usize,
    ) -> Result<Vec<Value>, Failure> {
        let mut rows = vec![];
        for _ in 0..pages {
            let mut answer = self.call(app, token, method, &params).await?.body;
            if let Value::Array(page) = answer[key].take() {
                rows.extend(page);
            }
            match next_cursor(&answer) {
                Some(cursor) => params["cursor"] = cursor.into(),
                None => break,
            }
        }
        Ok(rows)
    }
}

pub fn next_cursor(body: &Value) -> Option<String> {
    body["response_metadata"]["next_cursor"].as_str().filter(|c| !c.is_empty()).map(str::to_string)
}

/// Slack takes form fields for every method; nested values travel as JSON. Absent values are left out.
fn form(params: Value) -> Vec<(String, String)> {
    let Value::Object(params) = params else { return vec![] };
    let text = |v: Value| match v {
        Value::Null => None,
        Value::String(s) => Some(s),
        other => Some(other.to_string()),
    };
    params.into_iter().filter_map(|(k, v)| Some((k, text(v)?))).collect()
}

/// Escapes text for places where Slack reads markup.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
