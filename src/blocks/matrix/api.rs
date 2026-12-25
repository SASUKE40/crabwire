//! The Matrix client-server API: requests, limits and errors.

use super::TITLE;
use crate::{
    Error,
    app::SharedApp,
    config::BlockCfg,
    core::{audit, chat, notices},
    types::Caller,
    util,
};
use reqwest::{Method, Response, StatusCode, header};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

const WAIT: Duration = Duration::from_secs(10);
/// A sync is held open for 30 s.
const SYNC_WAIT: Duration = Duration::from_secs(40);
/// Longest time for a whole answer, however steadily it arrives.
const TOTAL: Duration = Duration::from_secs(600);
const MAX_BODY: usize = 64 << 20;
/// Longest time a rate limit is waited for.
const MAX_LIMIT_S: f64 = 600.0;

pub(super) fn is_token(token: &str) -> bool {
    (1..=4096).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic())
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Failure {
    Status {
        status: u16,
        code: String,
        /// Pause the server asked for.
        wait: Duration,
    },
    Unreachable,
}

impl Failure {
    pub fn is(&self, statuses: &[u16]) -> bool {
        matches!(self, Self::Status { status, .. } if statuses.contains(status))
    }
    /// The request may work when it is sent again.
    fn is_transient(&self) -> bool {
        matches!(self, Self::Unreachable) || matches!(self, Self::Status { status: 500.., .. })
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Status { status, .. } => Error::upstream(format!("Matrix API error {status}")),
            Failure::Unreachable => Error::upstream("The Matrix homeserver did not answer."),
        }
    }
}

type Answer = Result<Value, Failure>;

/// One account on one homeserver.
#[derive(Clone)]
pub(super) struct Api {
    app: SharedApp,
    cfg: BlockCfg,
    base: Url,
    token: String,
}

impl Api {
    pub fn new(app: &SharedApp, cfg: &BlockCfg, homeserver: &Url, token: String) -> Self {
        Self { app: app.clone(), cfg: cfg.clone(), base: homeserver.clone(), token }
    }

    fn url(&self, path: &[&str], query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(["_matrix", "client", "v3"]).extend(path);
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    async fn once(&self, method: Method, url: Url, body: Option<&Value>, wait: Duration) -> Answer {
        let mut request = self.app.net.api.request(method, url).bearer_auth(&self.token).timeout(TOTAL);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = tokio::time::timeout(wait, request.send()).await;
        let Ok(Ok(response)) = response else { return Err(Failure::Unreachable) };
        let (status, after) = (response.status(), retry_after(&response));
        let body = read(response, wait).await;
        if status.is_success() {
            return body.ok_or(Failure::Unreachable);
        }
        let body = body.unwrap_or_default();
        if status == StatusCode::UNAUTHORIZED {
            self.refused();
        }
        let asked = body["retry_after_ms"].as_f64().map(|ms| ms / 1000.0);
        let wait = asked.into_iter().chain(after).reduce(f64::max).unwrap_or(1.0).clamp(0.0, MAX_LIMIT_S);
        let code = body["errcode"].as_str().unwrap_or_default().to_string();
        Err(Failure::Status { status: status.as_u16(), code, wait: Duration::from_secs_f64(wait) })
    }

    async fn call(&self, method: Method, url: Url, body: Option<&Value>, wait: Duration) -> Answer {
        let first = self.once(method.clone(), url.clone(), body, wait).await;
        let Err(Failure::Status { status: 429, wait: pause, .. }) = first else { return first };
        tokio::time::sleep(pause).await;
        self.once(method, url, body, wait).await
    }

    pub async fn get(&self, path: &[&str]) -> Answer {
        self.call(Method::GET, self.url(path, &[]), None, WAIT).await
    }

    pub async fn create(&self, path: &[&str], body: &Value) -> Answer {
        self.call(Method::POST, self.url(path, &[]), Some(body), WAIT).await
    }

    pub async fn put(&self, path: &[&str], body: &Value) -> Answer {
        self.call(Method::PUT, self.url(path, &[]), Some(body), WAIT).await
    }

    /// The next batch. Without `since` it holds the state of every room and no messages.
    pub async fn sync(&self, since: Option<&str>) -> Answer {
        let nothing = json!({"types": []});
        let state = ["m.room.member", "m.room.encryption"];
        let filter = json!({
            "presence": nothing, "account_data": {"types": ["m.direct"]},
            "room": {
                "ephemeral": nothing, "account_data": nothing, "state": {"types": state},
                "timeline": {
                    "types": ["m.room.message", "m.room.encrypted", state[0], state[1]],
                    "limit": if since.is_some() { 50 } else { 0 },
                },
            },
        });
        let mut query = vec![("filter", filter.to_string())];
        query.push(("timeout", if since.is_some() { "30000" } else { "0" }.into()));
        query.extend(since.map(|s| ("since", s.to_string())));
        self.call(Method::GET, self.url(&["sync"], &query), None, SYNC_WAIT).await
    }

    /// Sends an event and returns its id. The transaction id makes a second attempt harmless.
    pub async fn send(&self, room: &str, kind: &str, transaction: &str, content: &Value) -> crate::Result<String> {
        let path = ["rooms", room, "send", kind, transaction];
        let mut sent = self.put(&path, content).await;
        if sent.as_ref().is_err_and(Failure::is_transient) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            sent = self.put(&path, content).await;
        }
        let id = sent?["event_id"].as_str().map(str::to_string);
        id.ok_or_else(|| Error::upstream("Matrix did not say which event was sent."))
    }

    /// Notes that the homeserver does not take the token, unless another one is in use by now.
    fn refused(&self) {
        let (app, cfg) = (&self.app, &self.cfg);
        let known = chat::token_is_rejected(app, cfg).unwrap_or(false);
        match chat::reject_token(app, cfg, &self.token) {
            Ok(true) if !known => {
                let entry = audit::Entry::by(&Caller::system(&cfg.name), &cfg.name, "credential_rejected");
                audit::record(app, entry.target(chat::token_env(cfg)).outcome("refused", "401"));
                let text =
                    format!("{TITLE} does not accept the bot access token of {} any more. Replace it.", cfg.name);
                notices::raise(app, &refusal_key(cfg), &text, json!({"block": cfg.name}));
            }
            Ok(_) => {}
            Err(e) => tracing::error!(block = cfg.name, "refused token not noted: {e}"),
        }
    }

    pub fn accepted(&self) -> crate::Result<()> {
        notices::clear(&self.app, &refusal_key(&self.cfg));
        chat::token_accepted(&self.app, &self.cfg)
    }
}

fn refusal_key(cfg: &BlockCfg) -> String {
    format!("chat_token:{}", cfg.name)
}

/// `Retry-After` in seconds, from a number or a date.
fn retry_after(response: &Response) -> Option<f64> {
    let text = response.headers().get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    let date = || chrono::DateTime::parse_from_rfc2822(text).ok().map(|t| t.timestamp() as f64 - util::now());
    text.parse::<f64>().ok().filter(|s| s.is_finite()).or_else(date)
}

async fn read(mut response: Response, wait: Duration) -> Option<Value> {
    let mut body = vec![];
    while let Some(chunk) = tokio::time::timeout(wait, response.chunk()).await.ok()?.ok()? {
        if body.len() + chunk.len() > MAX_BODY {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}
