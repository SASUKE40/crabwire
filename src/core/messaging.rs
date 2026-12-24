//! `send`, `reply` and the other conversation verbs, owner messages, forwards, turn cap, stuck messages, trace.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] =
    &["send", "agent_send", "reply", "status", "result", "cancel", "message_trace", "setup_test"];

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

/// A message put straight into an agent's mailbox.
#[derive(Debug, Clone)]
pub struct Mail {
    pub to: String,
    pub subject: Option<String>,
    pub title: Option<String>,
    /// Raw text; framed when read, according to `provenance`.
    pub text: String,
    pub project: Option<String>,
    /// `message`, `context`, `triage_note`, ...
    pub kind: String,
    pub provenance: Provenance,
    /// Sending agent (`ref` of the conversation) or the block for outside senders.
    pub sender: String,
    /// Where answers must go besides the inbox; see `Conversation::origin`.
    pub origin: Value,
    /// Reuse this handle rather than making a new conversation.
    pub handle: Option<String>,
    pub files: Vec<super::files::FileRef>,
    /// Extra item members.
    pub extra: serde_json::Map<String, Value>,
}

/// Creates the conversation and item. Returns the mailbox result (`to`, `handle`, `conversation`, `delivered`, ...).
/// Does not fire routines.
pub fn deliver(_app: &SharedApp, _mail: Mail) -> Result<Value> {
    Err(todo("messaging::deliver"))
}

/// Work from an outside sender (chat user, webhook, repository event) for a target. Visibility has been checked.
#[derive(Debug, Clone)]
pub struct Inbound {
    pub sender: Sender,
    /// Any address `send` accepts.
    pub to: String,
    pub project: Option<String>,
    pub subject: String,
    /// Full wake text, already framed where needed.
    pub text: String,
    pub title: Option<String>,
    /// `{block, ...}`: passed to `Block::relay` with every answer.
    pub origin: Value,
    pub handle: Option<String>,
    pub files: Vec<super::files::FileRef>,
    pub extra: serde_json::Map<String, Value>,
}

/// Sends it and wakes the target. Result as for `send`, plus `woke: bool` and `reason`.
pub async fn inbound(_app: &SharedApp, _m: Inbound) -> Result<Value> {
    Err(todo("messaging::inbound"))
}

/// Files an answer that a block's outside party gave on a conversation: inbox item for its owner, status change,
/// forward chain, relay to the origin.
#[derive(Debug, Clone, Default)]
pub struct BlockReply {
    pub handle: String,
    pub text: String,
    pub final_: bool,
    /// `message`, `final`, `question`, `status`, `error`
    pub kind: String,
    /// Conversation status afterwards; empty leaves the default (`answered`/`working`).
    pub status: String,
    pub from: Value,
    pub trust: Option<Trust>,
    pub extra: serde_json::Map<String, Value>,
}
pub async fn block_reply(_app: &SharedApp, _r: BlockReply) -> Result<i64> {
    Err(todo("messaging::block_reply"))
}

/// `send` for callers inside the server; same rules as the tool.
pub async fn send(_app: &SharedApp, _who: &Caller, _args: Value) -> Result<Value> {
    Err(todo("messaging::send"))
}
pub async fn reply(_app: &SharedApp, _who: &Caller, _args: Value) -> Result<Value> {
    Err(todo("messaging::reply"))
}
/// Counts for the instance status.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    /// Conversations paused by the turn cap.
    pub paused: u64,
    /// Messages for the owner that no agent could take yet.
    pub owner_pending: u64,
    /// Messages nobody picked up in time.
    pub stuck: u64,
}
pub fn totals(_app: &SharedApp) -> Result<Totals> {
    Ok(Totals::default())
}
/// Retries queued owner messages; call after a route, mode or credential change.
pub async fn flush_owner_queue(_app: &SharedApp) {}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
