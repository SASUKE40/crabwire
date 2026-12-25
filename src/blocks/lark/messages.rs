//! Reading messages, and remembering which chat and thread each belongs to.

use crate::{Result, app::SharedApp, util};
use rusqlite::{OptionalExtension, Row, params};
use serde_json::Value;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS lark_messages (
    block TEXT NOT NULL, message TEXT NOT NULL, chat TEXT NOT NULL, root TEXT NOT NULL, thread TEXT, at REAL NOT NULL,
    PRIMARY KEY (block, message)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS lark_messages_by_thread ON lark_messages(block, thread);
";

const KEEP_S: f64 = 14.0 * 86_400.0;

/// Where a message is.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Seen {
    pub id: String,
    pub chat: String,
    /// First message of its thread, else the message itself.
    pub root: String,
    /// `omt_...`; a quote outside a thread has none.
    pub thread: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

impl Seen {
    /// From a message as events and the API describe it.
    pub fn read(message: &Value) -> Option<Self> {
        let id = text(&message["message_id"])?;
        let thread = text(&message["thread_id"]);
        let root = thread.as_ref().and_then(|_| text(&message["root_id"])).unwrap_or_else(|| id.clone());
        Some(Self { chat: text(&message["chat_id"]).unwrap_or_default(), id, root, thread })
    }

    fn row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self { id: r.get(0)?, chat: r.get(1)?, root: r.get(2)?, thread: r.get(3)? })
    }
}

pub(super) fn note(app: &SharedApp, block: &str, m: &Seen) -> Result<()> {
    let sql = "INSERT INTO lark_messages VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(block, message) DO UPDATE SET
               root=CASE WHEN excluded.thread IS NULL THEN root ELSE excluded.root END,
               thread=COALESCE(excluded.thread, thread), at=excluded.at";
    app.store.tx(|tx| {
        tx.execute(sql, params![block, m.id, m.chat, m.root, m.thread, util::now()])?;
        // The first message of a thread was there before the thread.
        if m.root != m.id {
            tx.execute(sql, params![block, m.root, m.chat, m.root, m.thread, util::now()])?;
        }
        Ok(())
    })
}

pub(super) fn find(app: &SharedApp, block: &str, id: &str) -> Result<Option<Seen>> {
    let sql = "SELECT message, chat, root, thread FROM lark_messages WHERE block=?1 AND message=?2";
    app.store.with(|c| Ok(c.query_row(sql, [block, id], Seen::row).optional()?))
}

/// First message of a thread.
pub(super) fn by_thread(app: &SharedApp, block: &str, thread: &str) -> Result<Option<Seen>> {
    let sql = "SELECT message, chat, root, thread FROM lark_messages WHERE block=?1 AND thread=?2 AND message=root";
    app.store.with(|c| Ok(c.query_row(sql, [block, thread], Seen::row).optional()?))
}

pub(super) fn prune(app: &SharedApp) -> Result<()> {
    app.store.with(|c| Ok(c.execute("DELETE FROM lark_messages WHERE at<?1", [util::now() - KEEP_S])?)).map(drop)
}

/// A message somebody wrote.
#[derive(Debug, PartialEq)]
pub(super) struct Incoming {
    pub seen: Seen,
    /// Direct chat, as opposed to a group.
    pub direct: bool,
    pub user: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub mentioned: bool,
    pub at: f64,
}

/// `None` for bots, other kinds of chat and everything that is not text.
pub(super) fn read(event: &Value, bot: &str) -> Option<Incoming> {
    let (sender, message) = (&event["sender"], &event["message"]);
    let direct = match message["chat_type"].as_str()? {
        "p2p" => true,
        "group" => false,
        _ => return None,
    };
    if sender["sender_type"] != "user" {
        return None;
    }
    let content: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
    let mut body = match message["message_type"].as_str()? {
        "text" => content["text"].as_str()?.to_string(),
        "post" => rich_text(&content)?,
        _ => return None,
    };
    let mut mentioned = false;
    // Other placeholders stay: the names behind them are other people's text.
    for mention in message["mentions"].as_array().into_iter().flatten().filter(|m| m["id"]["open_id"] == bot) {
        mentioned = true;
        body = without(&body, mention["key"].as_str().unwrap_or_default());
    }
    Some(Incoming {
        seen: Seen::read(message).filter(|m| !m.chat.is_empty())?,
        direct,
        user: text(&sender["sender_id"]["open_id"])?,
        text: body,
        reply_to: text(&message["parent_id"]),
        mentioned,
        at: message["create_time"].as_str().and_then(|t| t.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0,
    })
}

/// Title and rows of a post. It comes bare or inside its language, e.g. `{"en_us": {...}}`.
fn rich_text(content: &Value) -> Option<String> {
    let post = if content["content"].is_array() {
        content
    } else {
        content.as_object()?.values().find(|v| v["content"].is_array())?
    };
    let part = |e: &Value| match e["tag"].as_str() {
        Some("text" | "a") => e["text"].as_str().unwrap_or_default().to_string(),
        // The placeholder of the bot is taken out later, like in plain text.
        Some("at") => e["user_id"].as_str().filter(|id| id.starts_with("@_")).unwrap_or_default().to_string(),
        _ => String::new(),
    };
    let rows = post["content"].as_array()?.iter();
    let rows = rows.map(|row| row.as_array().into_iter().flatten().map(part).collect::<String>());
    let lines: Vec<String> = text(&post["title"]).into_iter().chain(rows).collect();
    Some(lines.join("\n"))
}

/// Takes out every `@_user_1`, but not the beginning of `@_user_12`, with the space after it.
fn without(body: &str, key: &str) -> String {
    if key.is_empty() {
        return body.to_string();
    }
    let mut out = String::new();
    let mut rest = body;
    while let Some(at) = rest.find(key) {
        let after = &rest[at + key.len()..];
        if after.starts_with(|c: char| c.is_ascii_digit()) {
            out.push_str(&rest[..at + key.len()]);
            rest = after;
        } else {
            out.push_str(&rest[..at]);
            rest = after.strip_prefix(' ').unwrap_or(after);
        }
    }
    out + rest
}
