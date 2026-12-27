//! `send`, `reply` and the other conversation verbs, owner messages, forwards, turn cap, stuck messages, trace.

use super::{
    agents,
    conversations::{self, Conversation},
};
use crate::{Error, Result, app::SharedApp, bus::Event, types::*};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

mod answers;
mod mail;
mod presence;
mod relay;
mod sending;
mod stuck;
mod subject;
mod thread;
mod trace;
mod turns;

pub use mail::{MAX_TEXT, owner_pending};
pub use presence::State;
pub(crate) use presence::{Channel, Reading};
pub use sending::{block_for, target_allowed};
pub use stuck::stuck_handles;
pub use thread::{partners, write};
pub use turns::{count_turn, pauses, resume, turn_cap};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turn_counts (root TEXT PRIMARY KEY, turns INTEGER NOT NULL, paused_at REAL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS owner_queue (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, handle TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS relays (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, reply TEXT NOT NULL,
    claimed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS stuck_messages (
    cursor INTEGER PRIMARY KEY, handle TEXT NOT NULL, agent TEXT NOT NULL, project TEXT, since REAL NOT NULL,
    reason TEXT NOT NULL, agent_told_at REAL, owner_told_at REAL
);
";

pub const TOOLS: &[&str] = &["send", "reply", "status", "result", "cancel", "message_trace", "setup_test"];

const HOUSEKEEPING: Duration = Duration::from_secs(30);

/// Starts the relay of answers left over from the last run, and the loop for queued and stuck messages.
pub fn start(app: &SharedApp) {
    let app = app.clone();
    tokio::spawn(async move {
        relay::resume(&app);
        let mut events = app.bus.subscribe();
        let mut tick = tokio::time::interval(HOUSEKEEPING);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    flush_owner_queue(&app).await;
                    if let Err(e) = stuck::check(&app).await {
                        tracing::warn!("stuck message check failed: {e}");
                    }
                }
                event = events.recv() => match event {
                    Ok(Event::Changed { topic: "routes" | "modes" | "tokens" | "connections" })
                    | Ok(Event::Access { .. }) => flush_owner_queue(&app).await,
                    Err(RecvError::Closed) => return,
                    _ => {}
                },
            }
        }
    });
}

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
/// Does not fire routines. `to: "owner"` follows the owner rules and may queue the message.
pub fn deliver(app: &SharedApp, m: Mail) -> Result<Value> {
    let files = m.files.clone();
    let route = serde_json::json!({"block": "agent", "to": format!("agent:{}", m.to), "level": "explicit"});
    let placed = mail::place(app, m, mail::Links { route, ..Default::default() }, true);
    if placed.is_err() {
        super::files::release(app, &files);
    }
    Ok(placed?.result.into())
}

/// The same, and wakes the reader the way `send` does. The wake's members join the result.
pub async fn deliver_and_wake(app: &SharedApp, who: &Caller, m: Mail) -> Result<Value> {
    let allowed = who.in_scope(m.project.as_deref());
    let files = m.files.clone();
    let route = serde_json::json!({"block": "agent", "to": format!("agent:{}", m.to), "level": "explicit"});
    let placed = mail::place(app, m, mail::Links { route, ..Default::default() }, true);
    let placed = placed.inspect_err(|_| super::files::release(app, &files))?;
    let woken = mail::wake(app, &placed, None, allowed).await;
    let mut result = placed.result;
    result.extend(woken.members);
    Ok(result.into())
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

/// Sends it and wakes the target. Result as for `send`, plus `woke: bool` and `reason`. A repeat with the same
/// `handle`, subject and text is not stored twice.
///
/// Members of `origin` the core reads: `block`, `space`, `mode` (`assist`, `triage`, `listen`, ...), `actions`,
/// `project` with `bounded: true`, `permalink`, `turn_key` (what `count_turn` counts instead of the root handle).
pub async fn inbound(app: &SharedApp, m: Inbound) -> Result<Value> {
    sending::inbound(app, m).await
}

/// Text and extra item members of a mailbox message for work that a block was given. The work carries its frame and its
/// file note in the text, and its files belong to the conversation already.
pub fn unpack(out: &crate::blocks::Outgoing) -> (String, serde_json::Map<String, Value>) {
    let mut extra = serde_json::Map::new();
    let mut text = out.text.as_str();
    if !out.files.is_empty()
        && let Some((message, note)) = text.rsplit_once("\n\n")
    {
        extra.insert("files".into(), super::files::summary(&out.files));
        extra.insert(super::inbox::NOTE.into(), note.into());
        text = message;
    }
    (crate::text::unframe(text).to_string(), extra)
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
/// Returns the item's cursor, or 0 when the conversation was cancelled and nothing is stored.
pub async fn block_reply(app: &SharedApp, r: BlockReply) -> Result<i64> {
    answers::from_block(app, r, |_| Ok(())).await
}
/// As [`block_reply`], with the block's own rows written in the transaction that stores the item. `also` does not run
/// for a cancelled conversation.
pub async fn block_reply_with(
    app: &SharedApp,
    r: BlockReply,
    also: impl FnOnce(&rusqlite::Transaction) -> Result<()>,
) -> Result<i64> {
    answers::from_block(app, r, also).await
}

/// `send` for callers inside the server; same rules as the tool.
pub async fn send(app: &SharedApp, who: &Caller, input: Value) -> Result<Value> {
    sending::send(app, who, args(input)?).await
}
/// Where `send` would put a message: `{to, block, project, route, mode}`. Checks as `send` does; writes nothing.
pub async fn preview(app: &SharedApp, who: &Caller, input: Value) -> Result<Value> {
    sending::preview(app, who, args(input)?).await
}
pub async fn reply(app: &SharedApp, who: &Caller, input: Value) -> Result<Value> {
    answers::reply(app, who, args(one_name(input)?)?).await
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
pub fn totals(app: &SharedApp) -> Result<Totals> {
    Ok(Totals {
        paused: turns::pauses(app)?.len() as u64,
        owner_pending: mail::owner_pending(app)?,
        stuck: stuck::stuck_handles(app)?.len() as u64,
    })
}

/// Retries queued owner messages; call after a route, mode or credential change.
pub async fn flush_owner_queue(app: &SharedApp) {
    match mail::flush(app) {
        Ok(placed) => mail::wake_all(app, placed).await,
        Err(e) => tracing::warn!("owner queue not delivered: {e}"),
    }
}

/// Adds what to tell a person. Agents would repeat the address and the handle otherwise.
fn in_words(app: &SharedApp, mut out: Value) -> Value {
    let agent = out["to"].as_str().and_then(|to| to.strip_prefix("agent:")).filter(|_| out["delivered"] == true);
    if let Some(name) = agent.map(|agent| agents::label(app, agent)) {
        out["say"] = format!("Sent to {name}.").into();
    }
    out
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, input: Value) -> Result<ToolOutput> {
    let out = match tool {
        "send" => in_words(app, send(app, who, input).await?),
        "reply" => in_words(app, reply(app, who, input).await?),
        "status" => answers::status(app, who, args(one_name(input)?)?).await?,
        "result" => answers::result(app, who, args(one_name(input)?)?).await?,
        "cancel" => answers::cancel(app, who, args(one_name(input)?)?).await?,
        "message_trace" => trace::trace(app, who, args(one_name(input)?)?)?,
        "setup_test" => sending::setup_test(app, who)?,
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    };
    Ok(out.into())
}

/// Folds the alias `handle` into `conversation`.
pub(super) fn one_name(mut input: Value) -> Result<Value> {
    let Some(map) = input.as_object_mut() else { return Ok(input) };
    let Some(handle) = map.shift_remove("handle").filter(|h| !h.is_null()) else { return Ok(input) };
    match map.get("conversation").filter(|c| !c.is_null()) {
        Some(c) if *c != handle => Err(Error::invalid("conversation and handle differ. Pass only conversation.")),
        _ => {
            map.insert("conversation".into(), handle);
            Ok(input)
        }
    }
}

/// What a `conversation` argument names.
enum Found {
    Mailbox(Conversation),
    Block(Conversation),
    /// A provider's own id that no stored conversation has. Only the owner gets this far.
    Raw {
        block: String,
        id: String,
    },
}

fn find(app: &SharedApp, who: &Caller, conversation: &str) -> Result<Found> {
    let id = conversation.trim();
    if id.starts_with("h_") {
        let c = conversations::readable(app, who, id)?;
        return Ok(if c.is_mailbox() { Found::Mailbox(c) } else { Found::Block(c) });
    }
    for (name, block) in app.blocks() {
        if let Some((_, raw)) = block.recognise(id) {
            return match conversations::by_ref(app, name, &raw)? {
                Some(c) => Ok(Found::Block(conversations::readable(app, who, &c.handle)?)),
                None if who.owner => Ok(Found::Raw { block: name.clone(), id: raw }),
                None => Err(Error::not_found("Conversation not found.")),
            };
        }
    }
    Err(Error::invalid("No block knows this conversation. Pass the h_ handle that send returned."))
}

#[cfg(test)]
mod tests;
