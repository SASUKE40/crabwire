//! HTTP contract of the companion (section 4).

use crate::{Error, Result, companion::state};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, header, redirect::Policy};
use serde_json::{Value, json};
use std::time::Duration;
use url::{Host, Url};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_TIMEOUT: Duration = Duration::from_secs(75);
/// Bytes that get one more second each time, so that a large file can leave over a slow uplink.
const SLOW_UPLOAD: usize = 64 * 1024;
/// No tool waits longer for a job.
const LONGEST_REQUEST: Duration = Duration::from_secs(120);
const MAX_REPLY: usize = 1024 * 1024;

pub fn user_agent() -> &'static str {
    concat!("crabwire/", env!("CARGO_PKG_VERSION"))
}

/// Client for a paired server: no proxies, no redirects, so the key goes nowhere else.
pub fn http_client(agent: &str, idle: Duration) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(agent)
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .read_timeout(idle)
        .build()?)
}

/// Normalised server address without a trailing slash. The error never repeats the input.
pub fn base_url(raw: &str) -> Result<String> {
    let bad = || Error::new(422, "invalid_url", "use an https:// server URL without a path, or http:// for localhost");
    if raw.chars().any(|c| c.is_whitespace() || c.is_control() || "\\?#@".contains(c)) {
        return Err(bad());
    }
    let (scheme, rest) = raw.split_once("://").ok_or_else(bad)?;
    let (_, path) = rest.split_once('/').unwrap_or((rest, ""));
    let url = Url::parse(raw).map_err(|_| bad())?;
    let host = url.host_str().ok_or_else(bad)?;
    let secure = match url.scheme() {
        "https" => true,
        "http" => is_loopback_name(&rest[..rest.len() - path.len()], host),
        _ => false,
    };
    if !secure || !path.is_empty() || url.port() == Some(0) || rest.is_empty() || scheme.is_empty() {
        return Err(bad());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The host exactly as typed must be a loopback name, so `127.1` and similar spellings are refused.
fn is_loopback_name(authority: &str, host: &str) -> bool {
    let typed = authority.trim_end_matches('/');
    let typed = typed.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(typed, |(h, _)| h);
    ["localhost", "127.0.0.1", "[::1]"].contains(&host) && typed.eq_ignore_ascii_case(host)
}

/// Whether an address points at this computer; used for local MCP servers and hosts a key may reach over plain HTTP.
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d == "localhost",
        Some(Host::Ipv4(ip)) => ip.octets() == [127, 0, 0, 1],
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// How an authenticated call ended when it did not succeed.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// 401: the server no longer knows this device.
    Revoked,
    Status(u16),
    Transport,
}

impl Failure {
    /// Worth another attempt with the same body.
    pub fn retryable(&self) -> bool {
        match self {
            Self::Revoked => false,
            Self::Transport => true,
            Self::Status(s) => *s >= 500 || [408, 429].contains(s),
        }
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        match f {
            // The caller has to know that another attempt is pointless.
            Failure::Status(s @ 400..500) if !f.retryable() => {
                Error::new(s, "refused", format!("the server refused the request (HTTP {s})"))
            }
            Failure::Revoked => Error::unauthorized("the server disconnected this computer"),
            Failure::Status(s) => Error::upstream(format!("the server refused the request (HTTP {s})")),
            Failure::Transport => Error::upstream("the server cannot be reached"),
        }
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub body: Value,
}

#[derive(Clone)]
pub struct Api {
    http: Client,
    /// Gives up when the job stream is silent.
    stream: Client,
    base: String,
    key: Option<String>,
}

impl Api {
    /// `key` is absent only while pairing.
    pub fn new(base: &str, key: Option<&str>) -> Result<Self> {
        // The idle limit also covers sending a request, which has its own limit here.
        let http = http_client(user_agent(), LONGEST_REQUEST)?;
        let stream = http_client(user_agent(), STREAM_TIMEOUT)?;
        Ok(Self { http, stream, base: base.into(), key: key.map(str::to_string) })
    }

    fn request(&self, http: &Client, method: Method, path: &str) -> RequestBuilder {
        let request = http.request(method, format!("{}/companion/{path}", self.base));
        match &self.key {
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    /// Any answer, with its JSON body or null.
    pub async fn send(&self, method: Method, path: &str, body: Option<Vec<u8>>) -> Result<Reply, Failure> {
        let mut request = self.request(&self.http, method, path).timeout(REQUEST_TIMEOUT);
        if let Some(body) = body {
            let limit = REQUEST_TIMEOUT + Duration::from_secs((body.len() / SLOW_UPLOAD) as u64);
            request = request.timeout(limit.min(LONGEST_REQUEST));
            request = request.header(header::CONTENT_TYPE, "application/json").body(body);
        }
        let mut response = request.send().await.map_err(|_| Failure::Transport)?;
        let status = response.status();
        let mut bytes = vec![];
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transport)? {
            if bytes.len() + chunk.len() > MAX_REPLY {
                return Err(Failure::Transport);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply { status, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null) })
    }

    /// Posts JSON and returns the body of a 2xx answer.
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, Failure> {
        self.post_bytes(path, body.to_string().into_bytes()).await
    }

    pub async fn post_bytes(&self, path: &str, body: Vec<u8>) -> Result<Value, Failure> {
        let reply = self.send(Method::POST, path, Some(body)).await?;
        match reply.status {
            s if s.is_success() => Ok(reply.body),
            StatusCode::UNAUTHORIZED => Err(Failure::Revoked),
            s => Err(Failure::Status(s.as_u16())),
        }
    }

    pub async fn emit(&self, capability: &str, kind: &str, payload: &Value) -> Result<Value, Failure> {
        // The larger body limit for memory files applies only with this query.
        let path = if kind == "memory.sync" { "emit?kind=memory.sync" } else { "emit" };
        self.post(path, &json!({"capability": capability, "kind": kind, "payload": payload})).await
    }

    /// Opens the job stream.
    pub async fn events(&self) -> Result<Response, Failure> {
        let request =
            self.request(&self.stream, Method::GET, "events").header(header::ACCEPT, "text/event-stream").send();
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| Failure::Transport)?
            .map_err(|_| Failure::Transport)?;
        match response.status() {
            StatusCode::UNAUTHORIZED => Err(Failure::Revoked),
            s if s.is_success() && is_event_stream(&response) => Ok(response),
            s if s.is_success() => Err(Failure::Transport),
            s => Err(Failure::Status(s.as_u16())),
        }
    }
}

pub fn is_event_stream(response: &Response) -> bool {
    let kind = response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    kind.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("text/event-stream")
}

/// Exchanges a pairing code for `(companion id, device key)`.
pub async fn pair(base: &str, mut declaration: Value, code: &str) -> Result<(String, String)> {
    let retry = || Error::upstream("pairing failed; check the connection to the server and try again");
    declaration["code"] = json!(code);
    let body = declaration.to_string().into_bytes();
    let reply = Api::new(base, None)?.send(Method::POST, "pair", Some(body)).await.map_err(|_| retry())?;
    if [400, 401, 403, 404, 410].contains(&reply.status.as_u16()) {
        return Err(Error::forbidden("pairing was refused; check the server URL and the pairing code"));
    }
    let field = |name: &str| reply.body[name].as_str().unwrap_or_default().to_string();
    let (id, key) = (field("companion_id"), field("device_key"));
    if reply.status.is_success() && state::valid_id(&id) && state::valid_key(&key) {
        Ok((id, key))
    } else {
        Err(retry())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clock runs only while the server waits, so this takes no time.
    #[tokio::test(start_paused = true)]
    async fn a_large_result_may_take_longer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Api::new(&format!("http://{}", listener.local_addr().unwrap()), Some("key")).unwrap();
        let size: usize = 14 << 20;
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (mut buffer, mut left) = (vec![0; 1 << 20], size);
            while left > 0 {
                let read = socket.read(&mut buffer).await.unwrap();
                tokio::time::sleep(Duration::from_secs_f64(read as f64 / f64::from(160 << 10))).await;
                left = left.saturating_sub(read);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}").await.unwrap();
        });
        let started = tokio::time::Instant::now();
        assert_eq!(api.post_bytes("results", vec![b' '; size]).await, Ok(json!({})));
        assert!(started.elapsed() > STREAM_TIMEOUT);
    }

    #[test]
    fn server_urls() {
        for (raw, want) in [
            ("https://crabwire.example.com/", "https://crabwire.example.com"),
            ("https://crabwire.example.com:8443", "https://crabwire.example.com:8443"),
            ("http://localhost:8870/", "http://localhost:8870"),
            ("http://127.0.0.1", "http://127.0.0.1"),
            ("http://[::1]:9", "http://[::1]:9"),
        ] {
            assert_eq!(base_url(raw).unwrap(), want);
        }
        for bad in [
            "",
            "crabwire.example.com",
            "http://crabwire.example.com",
            "http://127.1",
            "http://127.0.0.2",
            "http://localhost.example",
            "https://user:pw@example.com",
            "https://example.com/crabwire",
            "https://example.com//",
            "https://example.com?x",
            "https://example.com/#",
            "https://example.com:0",
            "https://example.com\\x",
            " https://example.com",
            "https://exa\nmple.com",
            "ftp://localhost",
        ] {
            let error = base_url(bad).unwrap_err();
            assert!(bad.is_empty() || !error.message.contains(bad), "{bad}");
        }
    }
}
