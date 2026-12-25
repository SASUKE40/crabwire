//! The server a command talks to: where it is, the owner key, and MCP over Streamable HTTP.

use crate::{
    Error, Result,
    cli::Remote,
    companion::client::api::{http_client, user_agent},
    config::{Address, Config, Options, address},
};
use reqwest::{RequestBuilder, Response, StatusCode, header};
use serde_json::{Value, json};
use std::{io::ErrorKind, path::Path, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(120);
const PROTOCOL: &str = "2025-11-25";
/// Code of the error for a server without `/mcp`.
pub const NO_MCP: &str = "no_mcp";

pub struct Server {
    http: reqwest::Client,
    mcp: String,
    /// `mcp` without its last part.
    pub base: String,
    key: String,
}

impl Server {
    /// The server that `--url` names, else the one of the instance directory.
    pub fn find(remote: &Remote) -> Result<Self> {
        let options = Options { dir: remote.dir.dir.clone(), address: Address::Pending, ..Default::default() };
        // A broken configuration is a plain failure here, not a usage error.
        let failure = |e: Error| Error { status: 409, ..e };
        let cfg = Config::load_with(&options).map_err(failure)?;
        let mcp = match &remote.url {
            Some(url) => endpoint(url)?,
            None => format!("http://{}:{}/mcp", local_host(&cfg), cfg.port().map_err(failure)?),
        };
        let mut key = cfg.env("CRABWIRE_KEY_OWNER").map(|k| k.trim().to_string());
        if key.is_none() && address::host_of(&mcp).is_some_and(|h| address::is_loopback(&h)) {
            key = key_file(&cfg.data_dir().join("owner-key"))?;
        }
        let key = key.ok_or_else(|| {
            Error::unauthorized("No owner key found. Set CRABWIRE_KEY_OWNER, or name the instance with --dir.")
        })?;
        Self::new(mcp, key)
    }

    pub fn new(mcp: String, key: String) -> Result<Self> {
        let base = mcp.strip_suffix("/mcp").unwrap_or(&mcp).to_string();
        Ok(Self { http: http_client(user_agent(), TIMEOUT)?, mcp, base, key })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Runs a tool and returns its structured result.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        let hello = json!({
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "crabwire-cli", "version": env!("CARGO_PKG_VERSION")},
        });
        let mut link = Link { version: None, session: None };
        let (session, opened) = self.request(&link, "initialize", hello).await?;
        link.version = opened["protocolVersion"].as_str().map(str::to_string);
        link.session = session;
        self.post(&link, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;

        let (_, result) = self.request(&link, "tools/call", json!({"name": tool, "arguments": arguments})).await?;
        let text = result["content"].as_array().into_iter().flatten().find_map(|c| c["text"].as_str());
        if result["isError"] == true {
            let text = text.unwrap_or("The server refused without a reason.");
            let text = text.strip_prefix(&format!("Error executing tool {tool}: ")).unwrap_or(text);
            let text: String = text.chars().filter(|c| !c.is_control() || *c == '\n').collect();
            return Err(Error::conflict(text));
        }
        if result["structuredContent"].is_object() {
            return Ok(result["structuredContent"].clone());
        }
        text.and_then(|t| serde_json::from_str(t).ok()).ok_or_else(|| self.odd_answer())
    }

    /// The owner's view of `/healthz`.
    pub async fn health(&self) -> Result<Value> {
        let response = self.send(self.http.get(format!("{}/healthz", self.base))).await?;
        let text = self.read(response).await?;
        serde_json::from_str(&text).map_err(|_| self.odd_answer())
    }

    /// One JSON-RPC request. Returns the session id, if the server gave one, and the result.
    async fn request(&self, link: &Link, method: &str, params: Value) -> Result<(Option<String>, Value)> {
        let response = self.post(link, &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).await?;
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let session = header("mcp-session-id");
        let stream = header("content-type").is_some_and(|t| t.starts_with("text/event-stream"));
        let text = self.read(response).await?;
        let mut answer = if stream { from_events(&text) } else { serde_json::from_str(&text).ok() }
            .ok_or_else(|| self.odd_answer())?;
        if let Some(message) = answer["error"]["message"].as_str() {
            return Err(Error::upstream(message));
        }
        Ok((session, answer["result"].take()))
    }

    async fn post(&self, link: &Link, message: &Value) -> Result<Response> {
        let mut request =
            self.http.post(&self.mcp).header(header::ACCEPT, "application/json, text/event-stream").json(message);
        for (name, value) in [("mcp-protocol-version", &link.version), ("mcp-session-id", &link.session)] {
            if let Some(value) = value {
                request = request.header(name, value);
            }
        }
        let response = self.send(request).await?;
        match response.status() {
            s if s.is_success() => Ok(response),
            StatusCode::NOT_FOUND => {
                let text = format!("There is no MCP server at {}. Check --url, or turn the MCP block on.", self.mcp);
                Err(Error::new(404, NO_MCP, text))
            }
            s => Err(refused(s)),
        }
    }

    /// Sends with the owner key. Any answer but 429 is returned.
    pub async fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = request.bearer_auth(&self.key).send().await.map_err(|_| self.unreachable())?;
        if response.status() != StatusCode::TOO_MANY_REQUESTS {
            return Ok(response);
        }
        let wait = response.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse().ok());
        Err(Error::rate_limited(match wait {
            Some(1) => "Slow down. Try again in 1 second.".to_string(),
            Some(n @ 2u64..) => format!("Slow down. Try again in {n} seconds."),
            _ => "Slow down. Try again shortly.".to_string(),
        }))
    }

    /// The body as text without the key.
    pub async fn read(&self, response: Response) -> Result<String> {
        if !response.status().is_success() {
            return Err(refused(response.status()));
        }
        Ok(self.redact(&response.text().await.map_err(|_| self.unreachable())?))
    }

    /// Takes the key out of what the server says.
    pub fn redact(&self, text: &str) -> String {
        text.replace(&self.key, "[redacted]")
    }

    fn unreachable(&self) -> Error {
        let text = format!("Cannot reach crabwire at {}. Check that it runs, --url and the owner key.", self.mcp);
        Error::upstream(text)
    }

    fn odd_answer(&self) -> Error {
        Error::upstream(format!("{} does not answer like a crabwire server. Check --url.", self.mcp))
    }
}

/// What the server chose when the session was opened.
struct Link {
    version: Option<String>,
    session: Option<String>,
}

/// The JSON-RPC answer in an event stream; notifications may come before it.
fn from_events(text: &str) -> Option<Value> {
    let text = text.replace("\r\n", "\n");
    let mut events = text.split("\n\n").map(|event| {
        let data = event.lines().filter_map(|l| l.strip_prefix("data:"));
        data.map(|d| d.strip_prefix(' ').unwrap_or(d)).collect::<Vec<_>>().join("\n")
    });
    events.find_map(|data| {
        let message: Value = serde_json::from_str(&data).ok()?;
        (message.get("result").is_some() || message.get("error").is_some()).then_some(message)
    })
}

fn refused(status: StatusCode) -> Error {
    match status.as_u16() {
        401 | 403 => {
            Error::forbidden("The server refused the owner key. Check CRABWIRE_KEY_OWNER, and --dir or --url.")
        }
        503 => Error::upstream("The server is starting or updating. Try again shortly."),
        code => Error::upstream(format!("The server answered with HTTP {code}. Check --url and the server log.")),
    }
}

/// `--url` with `/mcp` as its path when it has none.
fn endpoint(raw: &str) -> Result<String> {
    let url = address::normalise("--url", raw)?;
    let path = url::Url::parse(&url).map(|u| u.path().to_string()).unwrap_or_default();
    Ok(if matches!(path.as_str(), "" | "/") { format!("{url}/mcp") } else { url })
}

fn local_host(cfg: &Config) -> &'static str {
    match cfg.env("CRABWIRE_HOST").map(str::trim) {
        Some("127.0.0.1") => "127.0.0.1",
        Some("::1" | "[::1]") => "[::1]",
        _ => "localhost",
    }
}

/// The key a hosted deployment made for itself.
fn key_file(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_string()).filter(|k| !k.is_empty())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::forbidden(format!("Cannot read {}: {}.", path.display(), e.kind()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        for (raw, want) in [
            ("https://hub.example.com", "https://hub.example.com/mcp"),
            ("https://hub.example.com/", "https://hub.example.com/mcp"),
            ("https://hub.example.com/mcp", "https://hub.example.com/mcp"),
            ("http://localhost:9/", "http://localhost:9/mcp"),
            ("http://[::1]:9", "http://[::1]:9/mcp"),
            ("https://example.com/hub/mcp", "https://example.com/hub/mcp"),
        ] {
            assert_eq!(endpoint(raw).unwrap(), want);
        }
        for bad in ["http://example.com", "https://a:b@example.com", "https://example.com/?k=v", "example.com"] {
            assert_eq!(endpoint(bad).unwrap_err().status, 400, "{bad}");
        }
    }

    #[test]
    fn answers_in_event_streams() {
        let text = "event: message\r\ndata: {\"method\":\"notifications/progress\"}\r\n\r\nid: 1\r\ndata: {\"id\":1,\r\n\
                    data: \"result\":{\"a\":1}}\r\n\r\n";
        assert_eq!(from_events(text).unwrap()["result"], json!({"a": 1}));
        assert!(from_events("data: {}\n\n").is_none());
    }
}
