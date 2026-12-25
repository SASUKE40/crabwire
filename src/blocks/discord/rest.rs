//! Discord's REST interface.

use crate::Error;
use reqwest::{Client, Method, StatusCode, header};
use serde_json::Value;
use std::time::Duration;
use url::Url;

const BASE: &str = "https://discord.com/api/v10";
const USER_AGENT: &str = concat!("DiscordBot (", env!("CARGO_PKG_REPOSITORY"), ", ", env!("CARGO_PKG_VERSION"), ")");
const TIMEOUT: Duration = Duration::from_secs(20);
const ATTEMPTS: u32 = 4;
/// A longer wait is an error at once.
const MAX_WAIT_S: f64 = 30.0;

/// Why a call gave no answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    NoToken,
    /// No usable answer arrived.
    Transport,
    Status(u16, Value),
}

impl Refusal {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status(status, _) => Some(*status),
            _ => None,
        }
    }
    /// Discord's own error code, 0 when there is none.
    pub fn code(&self) -> i64 {
        match self {
            Self::Status(_, body) => body["code"].as_i64().unwrap_or_default(),
            _ => 0,
        }
    }
    /// The same call may work later.
    pub fn may_pass(&self) -> bool {
        match self {
            Self::NoToken => false,
            Self::Transport => true,
            Self::Status(status, _) => matches!(status, 408 | 429 | 500..),
        }
    }
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NoToken => Self::conflict("Discord has no bot token yet."),
            Refusal::Transport => Self::upstream("Discord REST request failed"),
            Refusal::Status(429, _) => Self::rate_limited("Discord REST returned HTTP 429"),
            Refusal::Status(status, _) => Self::upstream(format!("Discord REST returned HTTP {status}")),
        }
    }
}

pub struct Rest {
    base: String,
}

impl Rest {
    pub fn new(base: Option<&Url>) -> Self {
        Self { base: base.map_or(BASE, Url::as_str).trim_end_matches('/').to_string() }
    }

    /// Calls a path below the base. Without `token` the path carries its own. Waits and repeats on 429.
    pub async fn call(
        &self,
        http: &Client,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, Refusal> {
        let mut attempt = 1;
        loop {
            match self.once(http, method.clone(), path, token, body).await {
                Err((refusal @ Refusal::Status(429, _), wait)) => {
                    let wait = wait.filter(|_| attempt < ATTEMPTS).ok_or(refusal)?;
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                other => return other.map_err(|(refusal, _)| refusal),
            }
        }
    }

    /// One attempt. A 429 comes with the time to wait, unless that is out of bounds.
    pub async fn once(
        &self,
        http: &Client,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, (Refusal, Option<Duration>)> {
        let mut request = http
            .request(method, format!("{}{path}", self.base))
            .header(header::USER_AGENT, USER_AGENT)
            .timeout(TIMEOUT);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bot {token}"));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let failed = |_| (Refusal::Transport, None);
        let answer = request.send().await.map_err(failed)?;
        let status = answer.status();
        let header = answer.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse().ok());
        let bytes = answer.bytes().await.map_err(failed)?;
        let body = serde_json::from_slice::<Value>(&bytes);
        if status.is_success() {
            return if bytes.is_empty() { Ok(Value::Null) } else { body.map_err(|_| (Refusal::Transport, None)) };
        }
        let body = body.unwrap_or_default();
        let wait = (status == StatusCode::TOO_MANY_REQUESTS)
            .then(|| wait_for(body["retry_after"].as_f64().or(header).unwrap_or(1.0)))
            .flatten();
        Err((Refusal::Status(status.as_u16(), body), wait))
    }
}

fn wait_for(seconds: f64) -> Option<Duration> {
    (0.0..=MAX_WAIT_S).contains(&seconds).then(|| Duration::from_secs_f64(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::get};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    #[test]
    fn waits_have_bounds() {
        assert_eq!(wait_for(0.0), Some(Duration::ZERO));
        assert_eq!(wait_for(30.0), Some(Duration::from_secs(30)));
        for bad in [-0.1, 30.1, f64::NAN, f64::INFINITY] {
            assert_eq!(wait_for(bad), None);
        }
    }

    #[test]
    fn errors_name_only_the_status() {
        let e = Error::from(Refusal::Status(403, json!({"message": "secret", "code": 50013})));
        assert_eq!(e.message, "Discord REST returned HTTP 403");
        assert_eq!(Error::from(Refusal::Transport).message, "Discord REST request failed");
    }

    #[tokio::test]
    async fn only_429_is_repeated() {
        let hits = Arc::new(AtomicU32::new(0));
        let count = |hits: &Arc<AtomicU32>, answer: (u16, Value)| {
            let hits = hits.clone();
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bot t");
                assert!(headers["user-agent"].to_str().unwrap().starts_with("DiscordBot (https://"));
                hits.fetch_add(1, Ordering::SeqCst);
                (StatusCode::from_u16(answer.0).unwrap(), Json(answer.1))
            })
        };
        let router = Router::new()
            .route("/soon", count(&hits, (429, json!({"retry_after": 0}))))
            .route("/late", count(&hits, (429, json!({"retry_after": 31}))))
            .route("/down", count(&hits, (500, json!({}))));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        let (rest, http) = (Rest::new(Some(&base)), Client::new());
        for (path, status, tries) in [("/soon", 429, 4), ("/late", 429, 1), ("/down", 500, 1)] {
            let e = rest.call(&http, Method::GET, path, Some("t"), None).await.unwrap_err();
            assert_eq!((e.status(), hits.swap(0, Ordering::SeqCst)), (Some(status), tries), "{path}");
        }
    }
}
