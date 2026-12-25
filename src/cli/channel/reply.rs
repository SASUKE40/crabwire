//! The `reply` tool of a paired channel (section B8).

use crate::{companion::client::api::is_event_stream, companion::client::sse::Parser, util};
use reqwest::{Client, RequestBuilder, Response, header};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

const REMEMBERED: usize = 1024;
const MAX_TEXT: usize = 20_000;
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const PROTOCOL: &str = "2025-06-18";
const QUICK: Duration = Duration::from_secs(15);
/// A reply may be passed on to a chat service before the server answers.
const PATIENT: Duration = Duration::from_secs(60);

pub fn tool() -> Value {
    json!({
        "name": "reply",
        "description": "Answer a crabwire message that arrived on this channel. Send one final answer per handle.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "handle": {"type": "string", "description": "The handle of the message you answer"},
                "text": {"type": "string", "description": "Your answer", "minLength": 1, "maxLength": MAX_TEXT},
            },
            "required": ["handle", "text"],
            "additionalProperties": false,
        },
    })
}

/// Whether the sender waits for an answer from this agent.
pub fn replyable(item: &Value) -> bool {
    let kind = item["kind"].as_str().unwrap_or_default();
    let set = |name: &str| !matches!(&item[name], Value::Null | Value::Bool(false)) && item[name] != "";
    set("handle")
        && item["handle"].is_string()
        && !set("in_reply_to")
        && !set("targeted_elsewhere")
        && (kind == "message" || (kind.ends_with("_event") && item["addressed_to_us"] == true))
}

/// Handles this process may answer.
#[derive(Default)]
pub struct Handles(Mutex<Known>);

#[derive(Default)]
struct Known {
    order: VecDeque<String>,
    busy: HashSet<String>,
}

/// Marks a handle as being answered until dropped.
struct Busy<'a>(&'a Handles, &'a str);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.lock().busy.remove(self.1);
    }
}

pub struct Server<'a> {
    pub http: &'a Client,
    pub url: &'a str,
    pub key: &'a str,
}

enum Failure {
    NotSent,
    Refused(String),
    Unconfirmed,
}

impl Handles {
    fn lock(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn remember(&self, handle: &str) {
        let mut known = self.lock();
        known.order.retain(|h| h != handle);
        known.order.push_back(handle.into());
        if known.order.len() > REMEMBERED {
            known.order.pop_front();
        }
    }

    pub async fn call(&self, server: &Server<'_>, arguments: &Value) -> Value {
        let (handle, text) = match self.check(arguments) {
            Ok(valid) => valid,
            Err(message) => return result(message, true),
        };
        let _busy = Busy(self, handle);
        match server.reply(handle, text).await {
            Ok(()) => {
                self.lock().order.retain(|h| h != handle);
                result("Reply sent to crabwire.", false)
            }
            Err(Failure::NotSent) => result("crabwire cannot be reached. The reply was not sent; try again.", true),
            Err(Failure::Refused(reason)) => result(&format!("crabwire refused the reply. {reason}"), true),
            Err(Failure::Unconfirmed) => result(
                "crabwire did not confirm the reply, so it may have arrived. Check the conversation before you send it again.",
                true,
            ),
        }
    }

    /// Validates the arguments and marks the handle as busy.
    fn check<'a>(&self, arguments: &'a Value) -> Result<(&'a str, &'a str), &'static str> {
        const INVALID: &str = "Invalid arguments: pass `handle` and `text`, both as text, and nothing else.";
        let map = arguments.as_object().filter(|m| m.len() == 2).ok_or(INVALID)?;
        let field = |name: &str| map.get(name).and_then(Value::as_str).ok_or(INVALID);
        let (handle, text) = (field("handle")?, field("text")?);
        if text.trim().is_empty() || text.chars().count() > MAX_TEXT {
            return Err("Invalid arguments: `text` must have 1 to 20,000 characters and must not be blank.");
        }
        let mut known = self.lock();
        if !known.order.iter().any(|h| h == handle) {
            return Err("Invalid arguments: use the handle of a message from this channel that has no answer yet.");
        }
        if !known.busy.insert(handle.into()) {
            return Err("Another reply to this handle is still being sent.");
        }
        Ok((handle, text))
    }
}

fn result(text: &str, failed: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": failed})
}

impl Server<'_> {
    /// One short MCP session: initialize, call, close.
    async fn reply(&self, handle: &str, text: &str) -> Result<(), Failure> {
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "crabwire Claude Code channel", "version": env!("CARGO_PKG_VERSION")}}});
        let request = self.request(self.http.post(self.endpoint()), None, QUICK).body(hello.to_string());
        let response = request.send().await.map_err(|_| Failure::NotSent)?;
        let session = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
        let session = session.as_deref();
        self.outcome(response, 1).await.map_err(|failure| match failure {
            Failure::Unconfirmed => Failure::NotSent,
            other => other,
        })?;
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string();
        let ready = self.request(self.http.post(self.endpoint()), session, QUICK).body(ready);
        ready.send().await.map_err(|_| Failure::NotSent)?;

        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "reply", "arguments": {"conversation": handle, "text": text, "final": true}}});
        let sent = self.request(self.http.post(self.endpoint()), session, PATIENT).body(call.to_string()).send().await;
        let outcome = match sent {
            Ok(response) => self.outcome(response, 2).await,
            Err(e) if e.is_connect() => Err(Failure::NotSent),
            Err(_) => Err(Failure::Unconfirmed),
        };
        if session.is_some() {
            let _ = self.request(self.http.delete(self.endpoint()), session, QUICK).send().await;
        }
        let answer = outcome?;
        if answer["isError"] == true {
            return Err(self.refusal(answer["content"][0]["text"].as_str().unwrap_or_default()));
        }
        Ok(())
    }

    fn endpoint(&self) -> String {
        format!("{}/mcp", self.url)
    }

    fn request(&self, request: RequestBuilder, session: Option<&str>, limit: Duration) -> RequestBuilder {
        let request = request
            .bearer_auth(self.key)
            .timeout(limit)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL);
        match session {
            Some(session) => request.header("Mcp-Session-Id", session),
            None => request,
        }
    }

    /// The `result` of one JSON-RPC answer, sent as JSON or as an event stream.
    async fn outcome(&self, mut response: Response, id: i64) -> Result<Value, Failure> {
        let status = response.status();
        if status.is_client_error() || status.is_redirection() {
            return Err(Failure::Refused(format!("It answered with HTTP {}.", status.as_u16())));
        }
        if !status.is_success() {
            return Err(Failure::Unconfirmed);
        }
        let streamed = is_event_stream(&response);
        let (mut parser, mut body) = (Parser::default(), vec![]);
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unconfirmed)? {
            if streamed {
                let frames = parser.feed(&chunk).map_err(|_| Failure::Unconfirmed)?;
                let mut messages = frames.iter().filter_map(|f| serde_json::from_str(f.data.as_deref()?).ok());
                if let Some(message) = messages.find(|m: &Value| m["id"] == id) {
                    return self.unpack(message);
                }
                continue;
            }
            body.extend_from_slice(&chunk);
            if body.len() > MAX_ANSWER {
                return Err(Failure::Unconfirmed);
            }
        }
        let message: Value = serde_json::from_slice(&body).map_err(|_| Failure::Unconfirmed)?;
        self.unpack(message)
    }

    fn unpack(&self, mut message: Value) -> Result<Value, Failure> {
        match message.get("error") {
            Some(error) => Err(self.refusal(error["message"].as_str().unwrap_or_default())),
            None if message["result"].is_object() => Ok(message["result"].take()),
            None => Err(Failure::Unconfirmed),
        }
    }

    fn refusal(&self, reason: &str) -> Failure {
        Failure::Refused(util::clip(&reason.replace(self.key, "[redacted]"), 500))
    }
}
