//! MCP tasks extension (docs/spec/11-mcp.md section 6): work handed to Capy, followed as a task.
//!
//! A task is a view of the conversation the send opened; nothing is stored here. The extension exists in the modern
//! protocol era only, which the transport checks, and only while a Capy block is enabled.

use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Block,
    core::{
        conversations::{self, Conversation},
        routes,
        targets::{self, Address},
    },
    types::Caller,
    util,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub const SCHEMA: &str = "";

const EXTENSION: &str = "io.modelcontextprotocol/tasks";
const POLL_MS: u64 = 10_000;
const MESSAGE_CHARS: usize = 300;

#[derive(Default)]
pub struct State {}

fn is_capy(block: &Arc<dyn Block>) -> bool {
    block.cfg().kind == "capy"
}

fn enabled(app: &SharedApp) -> bool {
    app.blocks().values().any(is_capy)
}

/// Capability members for `server/discover`, `null` without a Capy block. `initialize` never advertises tasks.
pub fn capabilities(app: &SharedApp) -> Value {
    if enabled(app) { json!({"extensions": {EXTENSION: {}}}) } else { Value::Null }
}

/// Handles a JSON-RPC method of this extension, or returns `None` when the method is not one of its own or no Capy
/// block is enabled. Call it for modern requests only.
pub async fn method(
    app: &SharedApp,
    who: &Caller,
    _session: Option<&str>,
    method: &str,
    params: &Value,
) -> Option<Result<Value>> {
    if !enabled(app) {
        return None;
    }
    Some(match method {
        "tasks/get" => get(app, who, params).await,
        "tasks/update" => update(app, who, params),
        "tasks/cancel" => cancel(app, who, params).await,
        _ => return None,
    })
}

/// True when the client declared the extension in the request's `io.modelcontextprotocol/clientCapabilities`.
pub fn declared(client_capabilities: &Value) -> bool {
    client_capabilities["extensions"][EXTENSION].is_object()
}

/// Before a `send` from a client that declared tasks: drops `wait_s` when the message will go to Capy, because the
/// answer is a task and nobody waits for the reply.
pub async fn before_send(app: &SharedApp, who: &Caller, args: &mut Value) {
    if args["wait_s"].as_f64().is_some_and(|s| s > 0.0) && goes_to_capy(app, who, args).await {
        args["wait_s"] = 0.into();
    }
}

async fn goes_to_capy(app: &SharedApp, who: &Caller, args: &Value) -> bool {
    let named = args["project"].as_str().map(|p| p.trim_start_matches("project:").to_lowercase());
    let (to, project) = match args["to"].as_str() {
        Some(to) => match targets::resolve(app, who, to).await {
            Ok(Address::Project { slug }) => (None, Some(slug)),
            Ok(address) => (Some(address.text()), named),
            Err(_) => return false,
        },
        None => (None, named),
    };
    let to = to.or_else(|| routes::resolve(app, Some(&who.agent), project.as_deref(), None).ok()?.to);
    let block = to.as_deref().and_then(|a| a.split(':').next()).and_then(|name| app.blocks().get(name));
    block.is_some_and(is_capy)
}

/// The task for a successful `send` from a client that declared tasks, given the tool's structured result. `None`
/// when the message went anywhere but Capy: the ordinary result stands.
pub fn from_send(app: &SharedApp, sent: &Value) -> Option<Value> {
    let block = app.blocks().get(sent["block"].as_str()?).filter(|b| is_capy(b))?;
    let handle = sent["conversation"].as_str().or(sent["handle"].as_str())?;
    let times = conversations::get(app, handle).ok().flatten().map(|c| (c.created_at, c.updated_at));
    let (created, updated) = times.unwrap_or_else(|| (util::now(), util::now()));
    let message = match sent["thread_id"].as_str() {
        Some(thread) => format!("Capy works on this in thread {thread}."),
        None => "Capy has the work.".into(),
    };
    let mut task = task(block, handle, "working", &message, created, updated);
    task["resultType"] = "task".into();
    Some(task)
}

fn task(block: &Arc<dyn Block>, handle: &str, status: &str, message: &str, created: f64, updated: f64) -> Value {
    let days = block.cfg().get("handle_ttl_days").and_then(Value::as_f64).unwrap_or(7.0);
    json!({
        "resultType": "complete", "taskId": handle, "status": status, "statusMessage": message,
        "createdAt": util::iso(created), "lastUpdatedAt": util::iso(updated),
        "ttlMs": (days * 86_400_000.0) as u64, "pollIntervalMs": POLL_MS,
    })
}

fn not_found() -> Error {
    Error::invalid("Conversation not found.")
}

/// The Capy conversation behind a task id, when `who` may read it.
fn find<'a>(app: &'a SharedApp, who: &Caller, params: &Value) -> Result<(Conversation, &'a Arc<dyn Block>)> {
    let id = params["taskId"].as_str().ok_or_else(|| Error::invalid("Give taskId as a string."))?;
    let conversation = conversations::readable(app, who, id).map_err(|_| not_found())?;
    let block = app.blocks().get(&conversation.destination).filter(|b| is_capy(b)).ok_or_else(not_found)?;
    Ok((conversation, block))
}

/// As [`find`], for the agent that sent the work.
fn find_own(app: &SharedApp, who: &Caller, params: &Value) -> Result<Conversation> {
    let (conversation, _) = find(app, who, params)?;
    if conversation.owner == who.agent { Ok(conversation) } else { Err(not_found()) }
}

fn update(app: &SharedApp, who: &Caller, params: &Value) -> Result<Value> {
    if !matches!(params["inputResponses"], Value::Null | Value::Object(_)) {
        return Err(Error::invalid("inputResponses must be an object."));
    }
    find_own(app, who, params)?;
    Ok(json!({"resultType": "complete"}))
}

async fn cancel(app: &SharedApp, who: &Caller, params: &Value) -> Result<Value> {
    let conversation = find_own(app, who, params)?;
    super::call_tool(app, who, "cancel", json!({"conversation": conversation.handle})).await?;
    Ok(json!({"resultType": "complete"}))
}

async fn get(app: &SharedApp, who: &Caller, params: &Value) -> Result<Value> {
    let (c, block) = find(app, who, params)?;
    let seen = match state(&c) {
        // A Capy that does not answer right now does not end the task.
        "working" => block.status(app, who, &c.handle, 1, false).await.unwrap_or_default(),
        "completed" => block.result(app, who, &c.handle, 0).await?,
        _ => Value::Null,
    };
    Ok(describe(block, &c, &seen))
}

/// Task status of a conversation. Capy closes it when the work ends, whatever the thread does afterwards.
fn state(c: &Conversation) -> &'static str {
    match c.status.as_str() {
        "cancelled" => "cancelled",
        "failed" | "expired" => "failed",
        _ if c.open => "working",
        _ => "completed",
    }
}

/// The task object. `seen` is the block's `status` answer for running work and its `result` answer for finished work.
fn describe(block: &Arc<dyn Block>, c: &Conversation, seen: &Value) -> Value {
    let status = state(c);
    let message = match status {
        "working" => progress(c, seen),
        "completed" => "Capy finished the work.".into(),
        "cancelled" => "The task was cancelled. Work that already started in Capy may go on.".into(),
        _ if c.status == "expired" => "The work took too long and is no longer followed.".into(),
        _ => "Capy could not finish the work.".to_string(),
    };
    let mut out = task(block, &c.handle, status, &message, c.created_at, c.updated_at);
    match status {
        "failed" => out["error"] = json!({"code": -32000, "message": message}),
        "completed" => out["result"] = outcome(c, seen),
        _ => {}
    }
    out
}

/// Names the thread and adds the open question for the owner, else the start of the latest reply.
fn progress(c: &Conversation, seen: &Value) -> String {
    let thread = text(&seen["title"]).or_else(|| c.ref_.clone()).unwrap_or_else(|| "a new thread".into());
    let latest = seen["latest"].as_array().and_then(|l| l.iter().rev().find_map(|m| text(&m["text"])));
    let short = |s: String| util::clip(&s, MESSAGE_CHARS);
    match (text(&seen["ask"]), latest) {
        (Some(ask), _) => format!("Capy thread {thread} asks the owner: {}", short(ask)),
        (None, Some(reply)) => format!("Capy thread {thread}: {}", short(reply)),
        (None, None) => format!("Capy works on this in thread {thread}."),
    }
}

/// A string, or the `text` of an object.
fn text(v: &Value) -> Option<String> {
    v.as_str().or(v["text"].as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The tool result a client would have got from waiting for the reply.
fn outcome(c: &Conversation, seen: &Value) -> Value {
    let reply = text(&seen["final_reply"]).unwrap_or_default();
    let links: Vec<&str> =
        seen["pull_requests"].as_array().map(|l| l.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut shown = reply.clone();
    if !links.is_empty() {
        shown.push_str("\n\nPull requests:");
        links.iter().for_each(|link| shown.push_str(&format!("\n- {link}")));
    }
    json!({
        "resultType": "complete", "isError": false, "content": [{"type": "text", "text": shown.trim()}],
        "structuredContent": {
            "handle": c.handle, "thread_id": c.ref_, "status": seen["status"].as_str().unwrap_or(&c.status),
            "reply": reply, "pull_requests": links,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    fn app(blocks: Value) -> SharedApp {
        App::for_tests(test_config(json!({"blocks": blocks})))
    }

    fn conversation(status: &str, open: bool) -> Conversation {
        Conversation {
            handle: "h_1".into(),
            owner: "claude".into(),
            destination: "capy".into(),
            ref_: Some("jam_123".into()),
            status: status.into(),
            open,
            created_at: 1_767_607_200.0,
            updated_at: 1_767_607_260.0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn exists_only_with_a_capy_block() {
        let who = Caller::system("mcp");
        let without = app(json!({}));
        assert!(method(&without, &who, None, "tasks/get", &json!({})).await.is_none());
        assert_eq!(capabilities(&without), Value::Null);

        let with = app(json!({"capy": {}}));
        assert_eq!(capabilities(&with), json!({"extensions": {"io.modelcontextprotocol/tasks": {}}}));
        assert!(method(&with, &who, None, "tasks/list", &json!({})).await.is_none());
        for name in ["tasks/get", "tasks/update", "tasks/cancel"] {
            let e = method(&with, &who, None, name, &json!({"taskId": "h_none"})).await.unwrap().unwrap_err();
            assert_eq!((e.code, e.message.as_str()), ("invalid_request", "Conversation not found."), "{name}");
            assert!(method(&with, &who, None, name, &json!({"taskId": 5})).await.unwrap().is_err());
        }
    }

    #[test]
    fn only_capy_sends_become_tasks() {
        assert!(declared(&json!({"extensions": {"io.modelcontextprotocol/tasks": {}}})));
        assert!(!declared(&json!({"extensions": {"io.modelcontextprotocol/events": {}}})));
        assert!(!declared(&Value::Null));

        let app = app(json!({"capy": {"handle_ttl_days": 2}}));
        assert!(from_send(&app, &json!({"mailbox": true, "handle": "h_1", "conversation": "h_1"})).is_none());
        assert!(from_send(&app, &json!({"block": "local", "handle": "h_1"})).is_none());
        let task = from_send(&app, &json!({"block": "capy", "handle": "h_1", "thread_id": "jam_123"})).unwrap();
        assert_eq!(
            (&task["resultType"], &task["taskId"], &task["status"]),
            (&json!("task"), &json!("h_1"), &json!("working"))
        );
        assert_eq!((&task["ttlMs"], &task["pollIntervalMs"]), (&json!(172_800_000), &json!(10_000)));
        assert!(task["statusMessage"].as_str().unwrap().contains("jam_123"));
    }

    #[test]
    fn describes_every_state() {
        let app = app(json!({"capy": {}}));
        let block = app.block("capy").unwrap();
        let seen = json!({"title": "Fix it", "ask": null, "latest": [{"text": "x".repeat(400)}]});
        let working = describe(block, &conversation("working", true), &seen);
        assert_eq!((&working["status"], &working["resultType"]), (&json!("working"), &json!("complete")));
        assert_eq!(working["createdAt"], "2026-01-05T10:00:00+00:00");
        assert_eq!(working["ttlMs"], 604_800_000);
        assert!(working["statusMessage"].as_str().unwrap().chars().count() < 330);
        let asks = describe(block, &conversation("waiting", true), &json!({"ask": {"text": "Merge?"}}));
        assert!(asks["statusMessage"].as_str().unwrap().ends_with("Merge?"));

        assert_eq!(describe(block, &conversation("cancelled", false), &Value::Null)["status"], "cancelled");
        for status in ["failed", "expired"] {
            let failed = describe(block, &conversation(status, false), &Value::Null);
            assert_eq!((&failed["status"], &failed["error"]["code"]), (&json!("failed"), &json!(-32000)));
        }
        let seen =
            json!({"status": "idle", "final_reply": "Merged.", "pull_requests": ["https://github.com/a/b/pull/1"]});
        let done = describe(block, &conversation("completed", false), &seen);
        assert_eq!(done["result"]["content"][0]["text"], "Merged.\n\nPull requests:\n- https://github.com/a/b/pull/1");
        assert_eq!(
            done["result"]["structuredContent"],
            json!({"handle": "h_1", "thread_id": "jam_123", "status": "idle", "reply": "Merged.",
                   "pull_requests": ["https://github.com/a/b/pull/1"]})
        );
    }

    #[tokio::test]
    async fn a_wait_outside_capy_is_kept() {
        let app = app(json!({"capy": {}}));
        let mut args = json!({"task": "x", "wait_s": 30});
        before_send(&app, &Caller::system("mcp"), &mut args).await;
        assert_eq!(args["wait_s"], 30);
    }
}
