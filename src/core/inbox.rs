//! Inbox items, reading positions and long polling (docs/spec/10-core.md section 6).

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["inbox", "wait", "inbox_ack", "get_message"];

#[derive(Debug, Clone, Default)]
pub struct NewItem {
    /// Mailbox that receives it.
    pub owner: String,
    pub handle: String,
    /// `mailbox` or block name.
    pub destination: String,
    /// `message`, `final`, `context`, `triage_note`, `watch_digest`, `<platform>_event`
    pub kind: String,
    pub project: Option<String>,
    /// Members of the item besides the fixed ones: `subject`, `text`, `from`, `trust`, `requester`, `chain`,
    /// `in_reply_to`, `final`, `files`, ... Text is stored raw; framing happens on read.
    pub body: serde_json::Map<String, Value>,
}

/// Stores the item, wakes waiters and emits `Event::Item`. Returns its cursor.
pub fn push(_app: &SharedApp, _item: NewItem) -> Result<i64> {
    Err(todo("inbox::push"))
}
/// Items of one mailbox after a cursor, in order, without touching positions. Poll, SSE and events use it.
pub fn after(_app: &SharedApp, _who: &Caller, _after: i64, _limit: u32) -> Result<Vec<Value>> {
    Ok(vec![])
}
/// Newest cursor in a mailbox, 0 when empty.
pub fn latest(_app: &SharedApp, _agent: &str) -> Result<i64> {
    Ok(0)
}
/// One item as its mailbox sees it (text framed), without access checks.
pub fn item(_app: &SharedApp, _cursor: i64) -> Result<Option<Value>> {
    Ok(None)
}
/// Unread items for an agent by its global and item positions.
pub fn unread(_app: &SharedApp, _agent: &str) -> Result<u64> {
    Ok(0)
}
/// Notes that a transport (`sse`, `poll`, `mcp_events`, `capy`, ...) handed the item to its reader.
pub fn receipt(_app: &SharedApp, _cursor: i64, _transport: &str) {}
/// Long poll shared by `wait` and `send(wait_s)`.
pub async fn wait_for(_app: &SharedApp, _who: &Caller, _conversation: Option<&str>, _timeout_s: f64) -> Result<Value> {
    Err(todo("inbox::wait_for"))
}
/// `(default_s, max_s)` for an agent.
pub fn wait_limits(app: &SharedApp, agent: &str) -> (f64, f64) {
    let _ = agent;
    (app.cfg.f64("blocks.mcp.wait.default_s", 60.0), app.cfg.f64("blocks.mcp.wait.max_s", 200.0))
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
