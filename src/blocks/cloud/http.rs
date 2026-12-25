//! One JSON request to a provider: bounded, never redirected, and with the credential taken out of whatever comes back.

use crate::core::{delivery, wakes::Fired};
use reqwest::{RequestBuilder, Response};
use serde_json::Value;

pub(in crate::blocks) const SMALL: usize = 1024 * 1024;
const HIDDEN: &str = "[credential]";

/// Why a request brought no usable answer.
#[derive(Debug)]
pub(in crate::blocks) enum Fail {
    /// The request never left.
    Connect,
    /// It was sent, but the answer was lost.
    Unconfirmed,
    Status {
        status: u16,
        retry_after: Option<f64>,
        body: Value,
    },
    /// The provider accepted the request with an answer that cannot be used.
    Unreadable,
}

/// Sends the request and reads the JSON answer. An empty or non-JSON answer to an accepted request is `null`.
pub(in crate::blocks) async fn call(request: RequestBuilder, secret: &str, limit: usize) -> Result<Value, Fail> {
    let response = request.send().await.map_err(|e| match e.is_connect() || e.is_builder() {
        true => Fail::Connect,
        false => Fail::Unconfirmed,
    })?;
    let (status, retry_after) = (response.status(), delivery::retry_after(response.headers()));
    let body = read(response, limit).await;
    let parse = |raw: &[u8]| scrubbed(serde_json::from_slice(raw).unwrap_or_default(), secret);
    if status.is_success() {
        return body.map(|raw| parse(&raw));
    }
    let body = body.map(|raw| parse(&raw)).unwrap_or_default();
    Err(Fail::Status { status: status.as_u16(), retry_after, body })
}

async fn read(mut response: Response, limit: usize) -> Result<Vec<u8>, Fail> {
    let mut body = vec![];
    while let Some(chunk) = response.chunk().await.map_err(|_| Fail::Unconfirmed)? {
        if body.len() + chunk.len() > limit {
            return Err(Fail::Unreadable);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn scrubbed(value: Value, secret: &str) -> Value {
    if secret.is_empty() {
        return value;
    }
    match value {
        Value::String(s) if s.contains(secret) => s.replace(secret, HIDDEN).into(),
        Value::Array(list) => list.into_iter().map(|v| scrubbed(v, secret)).collect(),
        Value::Object(map) => {
            map.into_iter().map(|(k, v)| (k.replace(secret, HIDDEN), scrubbed(v, secret))).collect::<Value>()
        }
        other => other,
    }
}

pub(super) fn failed(reason: &str) -> Fired {
    Fired::Failed { reason: reason.into(), retry_after: None, permanent: true }
}
pub(super) fn unclear(reason: &str) -> Fired {
    Fired::Ambiguous { reason: reason.into() }
}
/// No request was possible.
pub(super) fn unavailable() -> Fired {
    failed("credentials_unavailable")
}

impl Fail {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn is_rejection(&self) -> bool {
        matches!(self.status(), Some(401 | 403))
    }

    /// Meaning for a wake. `repeatable` is false where the provider would take a second request as new work.
    pub fn fired(&self, repeatable: bool) -> Fired {
        let later =
            |reason: &str, retry_after| Fired::Failed { reason: reason.into(), retry_after, permanent: !repeatable };
        match *self {
            Self::Connect => failed("connect_failed"),
            Self::Unconfirmed => unclear("request_unconfirmed"),
            Self::Unreadable => unclear("provider_error"),
            Self::Status { status, retry_after, .. } => match status {
                401 | 403 => failed("credentials_rejected"),
                429 => later("rate_limited", retry_after),
                503 => later("provider_error", retry_after),
                408 | 500.. => unclear("provider_error"),
                _ => failed("http_refused"),
            },
        }
    }

    /// The same for a request that starts nothing by itself: whatever happened, no work began.
    pub fn before_work(&self) -> Fired {
        match self.fired(false) {
            Fired::Ambiguous { reason } if reason == "request_unconfirmed" => failed("connect_failed"),
            Fired::Ambiguous { reason } => failed(&reason),
            other => other,
        }
    }

    /// For people. Never repeats what the provider wrote.
    pub fn message(&self, provider: &str) -> String {
        match self {
            Self::Connect => format!("{provider} could not be reached."),
            Self::Unconfirmed => format!("{provider} did not answer in time."),
            Self::Unreadable => format!("{provider} sent an answer that crabwire cannot use."),
            Self::Status { status: 401 | 403, .. } => format!("{provider} refused the credential."),
            Self::Status { status: 429, .. } => format!("{provider} limits requests at the moment. Try again later."),
            Self::Status { status, .. } => format!("{provider} answered with HTTP status {status}."),
        }
    }
}

/// An id that is safe in a path and in a table.
pub(super) fn id_of(value: &Value) -> Option<String> {
    let id = value.as_str().filter(|s| valid_id(s))?;
    Some(id.to_string())
}

/// `[A-Za-z0-9][A-Za-z0-9_.:-]{0,199}`
pub(super) fn valid_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// A provider on this machine that answers with a function, for the tests of these blocks.
#[cfg(test)]
pub(in crate::blocks) mod fake {
    use super::*;
    use axum::{
        body::{Body, Bytes},
        http::{HeaderMap, Method, Uri},
        response::Response,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone)]
    pub struct Seen {
        pub method: Method,
        /// Path with its query.
        pub path: String,
        pub headers: HeaderMap,
        pub body: String,
    }

    impl Seen {
        pub fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or_default()
        }
        pub fn header(&self, name: &str) -> &str {
            self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
        }
    }

    pub struct Server {
        pub url: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    /// As a status: the connection ends in the middle of the answer.
    pub const CUT: u16 = 0;

    impl Server {
        pub async fn start(answer: impl Fn(&Seen) -> (u16, Value) + Send + Sync + 'static) -> Self {
            let (seen, answer) = (Arc::new(Mutex::new(vec![])), Arc::new(answer));
            let log = seen.clone();
            let handle = move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let body = String::from_utf8_lossy(&body).into_owned();
                let one = Seen { method, path: uri.to_string(), headers, body };
                log.lock().unwrap().push(one.clone());
                let (status, body) = answer(&one);
                async move {
                    let broken = futures::stream::iter([Err::<Bytes, _>(std::io::Error::other("cut"))]);
                    let reply = Response::builder().status(if status == CUT { 200 } else { status });
                    match status {
                        CUT => reply.body(Body::from_stream(broken)),
                        429 | 503 => reply.header("retry-after", "40").body(Body::from(body.to_string())),
                        302 => reply.header("location", "/elsewhere").body(Body::empty()),
                        _ => reply.body(Body::from(body.to_string())),
                    }
                    .unwrap()
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, axum::Router::new().fallback(handle)).await });
            Self { url, seen }
        }
        pub fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
        /// Requests whose method and path start like this, e.g. `POST /threads`.
        pub fn to(&self, start: &str) -> Vec<Seen> {
            let mut all = self.seen();
            all.retain(|s| format!("{} {}", s.method, s.path).starts_with(start));
            all
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_credential_is_removed_everywhere() {
        let echoed = json!({"a": ["x s3cret y"], "s3cret": {"b": "s3cret"}, "n": 1});
        let clean = json!({"a": ["x [credential] y"], "[credential]": {"b": "[credential]"}, "n": 1});
        assert_eq!(scrubbed(echoed, "s3cret"), clean);
    }

    #[test]
    fn ids() {
        assert!(valid_id("T-1_a.b:c") && valid_id(&"a".repeat(200)));
        for bad in ["", "-a", "a/b", "a b", "a?b", "..", &"a".repeat(201)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn outcomes() {
        let status = |status| Fail::Status { status, retry_after: Some(2.0), body: Value::Null };
        let show = |f: Fired| match f {
            Fired::Failed { reason, permanent, .. } => (reason, Some(permanent)),
            Fired::Ambiguous { reason } => (reason, None),
            Fired::Ok(_) => ("ok".into(), None),
        };
        for (fail, reason, permanent) in [
            (Fail::Connect, "connect_failed", Some(true)),
            (Fail::Unconfirmed, "request_unconfirmed", None),
            (Fail::Unreadable, "provider_error", None),
            (status(302), "http_refused", Some(true)),
            (status(401), "credentials_rejected", Some(true)),
            (status(403), "credentials_rejected", Some(true)),
            (status(408), "provider_error", None),
            (status(429), "rate_limited", Some(false)),
            (status(500), "provider_error", None),
            (status(503), "provider_error", Some(false)),
        ] {
            assert_eq!(show(fail.fired(true)), (reason.to_string(), permanent));
            assert!(matches!(fail.before_work(), Fired::Failed { permanent: true, .. }));
        }
        assert_eq!(show(status(429).fired(false)), ("rate_limited".into(), Some(true)));
    }
}
