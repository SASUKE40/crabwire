//! Inbox items, reading positions and long polling (docs/spec/10-core.md section 6).

use super::{
    access,
    conversations::{self, Conversation},
    memory,
};
use crate::{Error, Result, app::SharedApp, bus::Event, text, types::*};
use rusqlite::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{sync::broadcast::error::RecvError, time::Instant};

pub(in crate::core) mod items;
use items::{Item, View};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS inbox_items (
    cursor INTEGER PRIMARY KEY AUTOINCREMENT, owner TEXT NOT NULL, handle TEXT NOT NULL, destination TEXT NOT NULL,
    kind TEXT NOT NULL, project TEXT, in_reply_to TEXT, body TEXT NOT NULL, at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS inbox_items_owner ON inbox_items (owner, cursor);
CREATE INDEX IF NOT EXISTS inbox_items_handle ON inbox_items (handle, cursor);
CREATE INDEX IF NOT EXISTS inbox_items_reply ON inbox_items (in_reply_to) WHERE in_reply_to IS NOT NULL;
CREATE TABLE IF NOT EXISTS inbox_positions (
    reader TEXT NOT NULL, kind TEXT NOT NULL, handle TEXT NOT NULL, cursor INTEGER NOT NULL,
    PRIMARY KEY (reader, kind, handle)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS inbox_receipts (
    cursor INTEGER NOT NULL, transport TEXT NOT NULL, at REAL NOT NULL, PRIMARY KEY (cursor, transport)
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["inbox", "wait", "inbox_ack", "get_message"];

/// Body member (value `true`) that says `text` already carries its trust frames. Members that start with `_` are
/// never shown.
pub const FRAMED: &str = "_framed";
/// Member of an item body with a line of our own, such as the one about attached files. It goes below the text, outside
/// any frame.
pub const NOTE: &str = "_note";

const WAIT_ITEMS: u32 = 100;
const CANCELLED: &str = "cancelled";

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
pub fn push(app: &SharedApp, item: NewItem) -> Result<i64> {
    let (owner, kind) = (item.owner.clone(), item.kind.clone());
    let (handle, cursor) = app.store.tx(|tx| items::insert(tx, item))?;
    announce(app, &owner, &kind, &handle, cursor);
    Ok(cursor)
}

pub(super) fn announce(app: &SharedApp, owner: &str, kind: &str, handle: &str, cursor: i64) {
    let handle = handle.to_string();
    app.bus.emit(Event::Item { owner: owner.into(), cursor, handle, kind: kind.into() });
}

/// Replaces members of the newest item on `handle` while neither its mailbox nor the owner in the console has read it.
/// False when it was read or is gone. Watch digests use it to merge later events.
pub fn amend_unread(app: &SharedApp, handle: &str, members: serde_json::Map<String, Value>) -> Result<bool> {
    app.store.tx(|tx| items::amend_unread(tx, handle, members))
}
/// Items of one mailbox after a cursor, in order, without touching positions. Poll, SSE and events use it.
pub fn after(app: &SharedApp, who: &Caller, after: i64, limit: u32) -> Result<Vec<Value>> {
    let view = View { since: Some(after), digests: false, ..View::mailbox(who, limit) };
    Ok(items::list(app, &view)?.iter().map(Item::view).collect())
}
/// As `after`, for one conversation and everything linked to it, or for the whole mailbox. `news` leaves out context
/// and Watch digests; it is what a stream sends.
pub(crate) fn push_view(
    app: &SharedApp,
    who: &Caller,
    after: i64,
    limit: u32,
    conversation: Option<&str>,
    news: bool,
) -> Result<Vec<Value>> {
    let handles = conversation.map(|h| conversations::linked(app, h)).transpose()?;
    let view = View { since: Some(after), digests: false, handles, news, ..View::mailbox(who, limit) };
    Ok(hand_over(app, who, &items::list(app, &view)?))
}
/// Newest cursor in a mailbox, 0 when empty.
pub fn latest(app: &SharedApp, agent: &str) -> Result<i64> {
    app.store.with(|c| items::newest(c, Some(agent)))
}
/// Newest cursor of all mailboxes, 0 when there is no item.
pub fn newest(app: &SharedApp) -> Result<i64> {
    app.store.with(|c| items::newest(c, None))
}
/// One item as its mailbox sees it (text framed), without access checks.
pub fn item(app: &SharedApp, cursor: i64) -> Result<Option<Value>> {
    Ok(items::get(app, cursor)?.map(|i| i.view()))
}
/// Items of exactly these handles after a cursor, in any mailbox, without access checks.
pub fn items_of(app: &SharedApp, handles: &[String], after: i64, limit: u32) -> Result<Vec<Value>> {
    Ok(items::of(app, handles, after, limit)?.iter().map(Item::view).collect())
}
/// Unread items for an agent by its global and item positions.
pub fn unread(app: &SharedApp, agent: &str) -> Result<u64> {
    items::count_unread(app, agent)
}
/// Whether the console shows a handle as unread: neither its mailbox nor the owner has read all of it.
pub fn is_unread(app: &SharedApp, handle: &str) -> Result<bool> {
    items::is_unread(app, handle)
}
/// Conversations with something unread in them, answers included.
pub fn unread_threads(app: &SharedApp) -> Result<u64> {
    items::unread_threads(app)
}
/// Marks a handle's items read in the console, up to `cursor` or all of them. Their agents still get them. A digest is
/// marked only while it still has `count` events. True when something changed.
pub fn mark_read(app: &SharedApp, handle: &str, cursor: Option<i64>, count: Option<u64>) -> Result<bool> {
    items::mark_read(app, handle, cursor, count)
}
/// Notes that a transport (`sse`, `poll`, `mcp_events`, `capy`, ...) handed the item to its reader.
pub fn receipt(app: &SharedApp, cursor: i64, transport: &str) {
    if let Err(e) = items::add_receipt(app, cursor, transport) {
        tracing::warn!(cursor, transport, "receipt not stored: {e}");
    }
}
/// Moves a mailbox and its positions to a new name. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, old: &str, new: &str) -> Result<()> {
    tx.execute("UPDATE inbox_items SET owner=?2 WHERE owner=?1", [old, new])?;
    for suffix in ["", "#oversight"] {
        let (old, new) = (format!("{old}{suffix}"), format!("{new}{suffix}"));
        tx.execute("UPDATE OR REPLACE inbox_positions SET reader=?2 WHERE reader=?1", [old, new])?;
    }
    Ok(())
}
/// Frames text by a stored `from` object: name, id and place, and who triggered the work when that was someone else.
/// Text without a trust, or of crabwire's own notices, is only neutralised.
pub fn frame_from(from: &Value, trust: &str, text: &str) -> String {
    if matches!(trust, "" | "system") {
        return text::neutralise(text);
    }
    let pick = |v: &Value, keys: &[&str]| -> String {
        keys.iter().find_map(|k| v[*k].as_str().filter(|s| !s.is_empty())).unwrap_or_default().to_string()
    };
    let relayed = from["chain"].as_array().is_some_and(|c| c.len() > 1);
    let first = &from["requester"];
    let suffix = match (relayed, first["trust"].as_str()) {
        (true, Some("owner")) => ", requested by the owner".to_string(),
        (true, Some(t)) => {
            let [label, id, origin] = ["label", "id", "origin"].map(|k| text::field(&pick(first, &[k])));
            format!(", triggered by {label} ({id}) in {origin}, trust {}", Trust::parse(t))
        }
        _ => String::new(),
    };
    text::frame(
        Trust::parse(trust),
        &pick(from, &["label", "name", "user_name", "author", "title"]),
        &pick(from, &["agent", "id", "user", "thread_id"]),
        &pick(from, &["place", "origin", "block", "space"]),
        &suffix,
        text,
    )
}

/// Opens the third-party window when a caller is handed text below owner level that it did not write.
pub(crate) fn handed_over(app: &SharedApp, who: &Caller, trust: &str, from: &Value) {
    let agent = !matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal);
    if agent && from["agent"] != who.agent.as_str() && !matches!(trust, "" | "owner" | "owner-agent" | "system") {
        access::saw_third_party(app, &who.agent);
    }
}

/// Shows items to a caller.
pub(super) fn hand_over(app: &SharedApp, who: &Caller, items: &[Item]) -> Vec<Value> {
    if let Some(i) = items.iter().find(|i| i.is_third_party(&who.agent)) {
        let trust = i.body.get("trust").and_then(Value::as_str).unwrap_or_default();
        handed_over(app, who, trust, i.body.get("from").unwrap_or(&Value::Null));
    }
    items.iter().map(Item::view).collect()
}

#[derive(Default)]
struct Filter {
    /// Already checked with `conversations::readable`.
    conversation: Option<Conversation>,
    project: Option<String>,
    block: Option<String>,
    /// Only the conversation itself and its answers, not what is linked to it.
    alone: bool,
}

impl Filter {
    fn new(
        app: &SharedApp,
        who: &Caller,
        conversation: Option<&str>,
        project: Option<&str>,
        block: Option<String>,
    ) -> Result<Self> {
        let conversation = conversation.map(|h| conversations::readable(app, who, h)).transpose()?;
        let project = project.map(|p| p.trim().trim_start_matches("project:").to_lowercase());
        if let Some(p) = &project
            && !who.in_scope(Some(p))
        {
            return Err(Error::forbidden("This key has no access to that project."));
        }
        let block = block.map(|b| if b == "agent" { conversations::MAILBOX.to_string() } else { b });
        Ok(Self { conversation, project, block, alone: false })
    }

    fn view(&self, app: &SharedApp, who: &Caller, limit: u32) -> Result<View> {
        let mut view = View::mailbox(who, limit);
        view.project = self.project.clone();
        view.block = self.block.clone();
        if let Some(c) = &self.conversation {
            view.oversight = !c.is_participant(&who.agent);
            view.digests = false;
            view.handles = Some(match self.alone {
                true => vec![c.handle.clone()],
                false => conversations::linked(app, &c.handle)?,
            });
            view.conversation = Some(c.handle.clone());
        }
        Ok(view)
    }
}

struct Polled {
    items: Vec<Item>,
    cursor: i64,
    timed_out: bool,
    handle_status: Option<String>,
}

impl Polled {
    fn json(&self, app: &SharedApp, who: &Caller) -> Value {
        let items = hand_over(app, who, &self.items);
        let mut out = json!({"items": items, "cursor": self.cursor, "timed_out": self.timed_out});
        if let Some(status) = &self.handle_status {
            out["handle_status"] = json!(status);
        }
        out
    }
}

/// Status of the filtered conversation as `wait` reports it.
fn handle_status(app: &SharedApp, who: &Caller, handle: &str) -> (String, bool) {
    match conversations::readable(app, who, handle) {
        Ok(c) if c.open => ("following".into(), false),
        Ok(c) => {
            let cancelled = c.status == CANCELLED;
            (c.status, cancelled)
        }
        Err(_) => ("unknown".into(), false),
    }
}

async fn long_poll(app: &SharedApp, who: &Caller, filter: &Filter, timeout_s: f64) -> Result<Polled> {
    let deadline = Instant::now() + Duration::try_from_secs_f64(timeout_s.clamp(0.0, 86_400.0)).unwrap_or_default();
    // Subscribed before the first look, so nothing stored in between is missed.
    let mut events = app.bus.subscribe();
    let _reading = super::messaging::State::reading(app, &who.agent);
    loop {
        let handle = filter.conversation.as_ref().map(|c| c.handle.as_str());
        let (status, cancelled) = handle.map(|h| handle_status(app, who, h)).unzip();
        let cancelled = cancelled.unwrap_or(false);
        let mut view = filter.view(app, who, WAIT_ITEMS)?;
        if cancelled && filter.conversation.as_ref().is_some_and(Conversation::is_mailbox) {
            view.limit = 0;
        }
        let (items, cursor) = items::read(app, &view, false)?;
        if !items.is_empty() || cancelled {
            return Ok(Polled { items, cursor, timed_out: false, handle_status: status });
        }
        loop {
            let relevant = match tokio::time::timeout_at(deadline, events.recv()).await {
                Ok(Ok(Event::Item { owner, .. })) => owner == who.agent || who.owner,
                Ok(Ok(Event::Conversation { handle: h })) => Some(h.as_str()) == handle,
                Ok(Err(RecvError::Lagged(_))) => true,
                // The credential may be gone: end here, the next call checks it.
                Ok(Ok(Event::Access { agent })) if agent == who.agent => {
                    return Ok(Polled { items, cursor, timed_out: true, handle_status: status });
                }
                Ok(Ok(_)) => false,
                Ok(Err(RecvError::Closed)) | Err(_) => {
                    return Ok(Polled { items, cursor, timed_out: true, handle_status: status });
                }
            };
            if relevant {
                break;
            }
        }
    }
}

/// Waits for the first answer in a conversation, for `send(wait_s)`. A forwarded original is linked to it but no answer.
pub async fn wait_for(app: &SharedApp, who: &Caller, conversation: &str, timeout_s: f64) -> Result<Value> {
    let filter = Filter { alone: true, ..Filter::new(app, who, Some(conversation), None, None)? };
    Ok(long_poll(app, who, &filter, timeout_s).await?.json(app, who))
}

/// `(default_s, max_s)` for an agent. Proxies such as Cloudflare end a request without an answer after about 100 seconds.
pub fn wait_limits(app: &SharedApp, agent: &str) -> (f64, f64) {
    let block = app.cfg.blocks().into_iter().find(|b| b.kind == "mcp");
    let wait = block.as_ref().and_then(|b| b.get("wait")).or_else(|| app.cfg.get("wait")).unwrap_or(&Value::Null);
    let number = |v: &Value, key: &str| v[key].as_f64().filter(|n| *n >= 0.0);
    let own = match wait.get("agents") {
        Some(agents) => agents[agent].clone(),
        None if agent == "claude-code" => json!({"default_s": 45, "max_s": 55}),
        None => Value::Null,
    };
    let max = number(&own, "max_s").or_else(|| number(wait, "max_s")).unwrap_or(90.0);
    let default = number(&own, "default_s").or_else(|| number(wait, "default_s")).unwrap_or(60.0);
    (default.min(max), max)
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, input: Value) -> Result<ToolOutput> {
    let input = super::messaging::one_name(input)?;
    let out = match tool {
        "inbox" => inbox(app, who, args(input)?)?,
        "wait" => wait(app, who, args(input)?).await?,
        "inbox_ack" => {
            #[derive(Deserialize)]
            struct Ack {
                cursor: i64,
            }
            let Ack { cursor } = args(input)?;
            if cursor < 1 {
                return Err(Error::invalid("Check cursor."));
            }
            json!({"cursor": items::acknowledge(app, &who.agent, cursor)?})
        }
        "get_message" => {
            #[derive(Deserialize)]
            struct Get {
                message_id: String,
            }
            get_message(app, who, &args::<Get>(input)?.message_id)?
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    };
    Ok(out.into())
}

#[derive(Deserialize)]
struct InboxArgs {
    since_cursor: Option<i64>,
    conversation: Option<String>,
    limit: Option<u32>,
    project: Option<String>,
    block: Option<String>,
    #[serde(default)]
    peek: bool,
}

fn inbox(app: &SharedApp, who: &Caller, a: InboxArgs) -> Result<Value> {
    let limit = a.limit.unwrap_or(50);
    if !(1..=50).contains(&limit) {
        return Err(Error::invalid("Use a limit from 1 to 50."));
    }
    super::messaging::State::touch(app, &who.agent);
    let filter = Filter::new(app, who, a.conversation.as_deref(), a.project.as_deref(), a.block)?;
    let cancelled = filter.conversation.as_ref().is_some_and(|c| c.is_mailbox() && c.status == CANCELLED);
    let mut view = filter.view(app, who, if cancelled { 0 } else { limit })?;
    view.since = a.since_cursor.map(|c| c.max(0));
    let (found, cursor) = items::read(app, &view, a.peek)?;
    let mut out = json!({"items": hand_over(app, who, &found), "cursor": cursor});
    if cancelled {
        out["handle_status"] = CANCELLED.into();
    }
    out["open"] = conversations::open_of(app, &who.agent)?
        .into_iter()
        .filter(|c| who.in_scope(c.project.as_deref()))
        .map(|c| {
            json!({
                "handle": c.handle, "conversation": c.handle, "block": c.destination,
                "target": c.target.map(|t| json!({"name": t})), "thread_id": c.ref_, "status": c.status,
                "title": c.title,
            })
        })
        .collect();
    out["memory"] = memory_field(app, who, &filter, &found);
    Ok(out)
}

fn memory_field(app: &SharedApp, who: &Caller, filter: &Filter, items: &[Item]) -> Value {
    let project = filter.project.as_deref().or_else(|| items.iter().find_map(|i| i.project.as_deref()));
    memory::field(app, who, project, !items.is_empty())
}

#[derive(Deserialize)]
struct WaitArgs {
    conversation: Option<String>,
    timeout_s: Option<f64>,
    project: Option<String>,
    block: Option<String>,
    #[serde(default)]
    owner_facing: bool,
}

async fn wait(app: &SharedApp, who: &Caller, a: WaitArgs) -> Result<Value> {
    let filter = Filter::new(app, who, a.conversation.as_deref(), a.project.as_deref(), a.block)?;
    let (default, max) = wait_limits(app, &who.agent);
    let polled = long_poll(app, who, &filter, a.timeout_s.unwrap_or(default).clamp(0.0, max)).await?;
    let mut out = polled.json(app, who);
    if polled.timed_out {
        let mut next = "Nothing new yet. Call wait again, or read inbox later.".to_string();
        if a.owner_facing {
            next.push_str(" Tell the owner that the work is still in progress.");
        }
        out["next"] = next.into();
    }
    out["memory"] = memory_field(app, who, &filter, &polled.items);
    Ok(out)
}

/// `msg_[1-9][0-9]{0,18}` as a cursor.
fn parse_message_id(id: &str) -> Option<i64> {
    let digits = id.strip_prefix("msg_")?;
    let plain = digits.bytes().all(|b| b.is_ascii_digit()) && !digits.starts_with('0');
    digits.parse().ok().filter(|_| plain)
}

fn get_message(app: &SharedApp, who: &Caller, id: &str) -> Result<Value> {
    let missing = || Error::not_found("message not found");
    let found = parse_message_id(id).map(|c| items::get(app, c)).transpose()?.flatten().ok_or_else(missing)?;
    let own = who.owner || (found.owner == who.agent && who.in_scope(found.project.as_deref()));
    let shown = if own {
        !conversations::is_archived(app, &found.handle)?
    } else {
        conversations::readable(app, who, &found.handle).is_ok()
    };
    if !shown {
        return Err(missing());
    }
    let next = memory::field(app, who, found.project.as_deref(), false)["next"].take();
    let mut out = hand_over(app, who, &[found]).swap_remove(0);
    out["memory"] = json!({"next": next});
    Ok(out)
}

#[cfg(test)]
mod tests;
