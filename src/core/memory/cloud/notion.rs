//! Notion: pages, written through the tools of its public MCP server.

use super::{Fail, Made, Service, Step, address, send, signin::NOTION};
use crate::{app::SharedApp, util};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const PROTOCOL: &str = "2025-06-18";
const ANSWER_LIMIT: usize = 4 << 20;

static ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{32}").unwrap());
static GONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)not.?found|could not find|couldn't find|does not exist|doesn't exist|\btrash|archived").unwrap()
});

pub struct Link {
    app: SharedApp,
    session: Option<String>,
    next: u64,
}

fn odd() -> Fail {
    Fail::Broken("Notion sent an unexpected answer.".into())
}

/// The answer to request `id` in a JSON body or in the events that have arrived so far.
fn find(text: &str, id: u64) -> Option<Value> {
    let ours = |v: Value| (v["id"] == id && v.get("method").is_none()).then_some(v);
    if let Ok(v) = serde_json::from_str(text) {
        return ours(v);
    }
    text.replace("\r\n", "\n").split("\n\n").find_map(|event| {
        let data = event.lines().filter_map(|l| l.strip_prefix("data:")).map(|d| d.strip_prefix(' ').unwrap_or(d));
        ours(serde_json::from_str(&data.collect::<Vec<_>>().join("\n")).ok()?)
    })
}

/// The new page in the answer of the tool, which is JSON or text around it.
fn page(answer: &str) -> Option<Made> {
    let body: Value = serde_json::from_str(answer).unwrap_or_default();
    let page = &body["pages"][0];
    let url = page["url"].as_str().filter(|u| u.starts_with("https://")).map(str::to_string);
    let id = page["id"].as_str().or(url.as_deref()).unwrap_or(answer);
    // The id is the last such run in an address, after the title.
    Some(Made { id: ID.find_iter(id).last()?.as_str().into(), url })
}

impl Link {
    pub async fn open(app: &SharedApp) -> Step<Self> {
        let mut link = Self { app: app.clone(), session: None, next: 0 };
        let about = json!({
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "crabwire", "version": env!("CARGO_PKG_VERSION")},
        });
        link.request("initialize", about).await?;
        link.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(link)
    }

    async fn post(&self, message: &Value) -> Step<reqwest::Response> {
        let url = address(&self.app, NOTION, "/mcp");
        let response = send(&self.app, Service::Notion, |http| {
            let mut request = http.post(&url).header("accept", "application/json, text/event-stream").json(message);
            if message["method"] != "initialize" {
                request = request.header("mcp-protocol-version", PROTOCOL);
            }
            if let Some(session) = &self.session {
                request = request.header("mcp-session-id", session);
            }
            request
        })
        .await?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(Fail::Broken(format!("Notion answered with status {}.", response.status().as_u16())))
    }

    async fn request(&mut self, method: &str, params: Value) -> Step<Value> {
        self.next += 1;
        let id = self.next;
        let mut response = self.post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        if let Some(session) = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            self.session = Some(session.into());
        }
        let mut bytes = vec![];
        let answer = loop {
            let chunk = response.chunk().await.map_err(|_| Fail::Broken("Notion stopped answering.".into()))?;
            let ended = chunk.is_none();
            bytes.extend_from_slice(&chunk.unwrap_or_default());
            if bytes.len() > ANSWER_LIMIT {
                return Err(odd());
            }
            if (ended || bytes.ends_with(b"\n"))
                && let Some(answer) = find(&String::from_utf8_lossy(&bytes), id)
            {
                break answer;
            }
            if ended {
                return Err(odd());
            }
        };
        match answer["error"]["message"].as_str() {
            Some(text) => Err(refused(text)),
            None => Ok(answer["result"].clone()),
        }
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> Step<String> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments})).await?;
        let parts = result["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str());
        let text = parts.collect::<Vec<_>>().join("\n");
        if result["isError"] == true { Err(refused(&text)) } else { Ok(text) }
    }

    pub async fn create(&mut self, parent: Option<&str>, title: &str, body: &str) -> Step<Made> {
        let mut arguments = json!({"pages": [{"properties": {"title": title}, "content": body}]});
        if let Some(parent) = parent {
            arguments["parent"] = json!({"type": "page_id", "page_id": parent});
        }
        page(&self.call("notion-create-pages", arguments).await?).ok_or_else(odd)
    }

    pub async fn rename(&mut self, id: &str, title: &str) -> Step<()> {
        let arguments = json!({"page_id": id, "command": "update_properties", "properties": {"title": title}});
        self.call("notion-update-page", arguments).await.map(drop)
    }

    pub async fn replace(&mut self, id: &str, title: &str, body: &str) -> Step<()> {
        let arguments = json!({"page_id": id, "command": "replace_content", "new_str": body});
        self.call("notion-update-page", arguments).await?;
        self.rename(id, title).await
    }
}

fn refused(text: &str) -> Fail {
    if GONE.is_match(text) {
        return Fail::Gone;
    }
    Fail::Refused(util::clip(text.trim(), 200))
}
