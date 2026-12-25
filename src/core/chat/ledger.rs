//! What the chat layer remembers: handled messages, our own posts, threads, turns, drops and quotas.

use super::{Message, notices};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, conversations},
    types::Caller,
    util,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS chat_seen (
    block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, message TEXT NOT NULL, at REAL NOT NULL,
    PRIMARY KEY (block, space, channel, message)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS chat_active (
    block TEXT NOT NULL, space TEXT NOT NULL, chat TEXT NOT NULL, name TEXT, parent TEXT, dm INTEGER NOT NULL,
    at REAL NOT NULL, PRIMARY KEY (block, space, chat)
);
CREATE TABLE IF NOT EXISTS chat_posts (
    block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, message TEXT NOT NULL, root TEXT NOT NULL,
    target TEXT, conversation TEXT, at REAL NOT NULL, PRIMARY KEY (block, space, channel, message)
);
CREATE INDEX IF NOT EXISTS chat_posts_by_root ON chat_posts(block, space, channel, root, at);
CREATE TABLE IF NOT EXISTS chat_threads (
    block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, root TEXT NOT NULL, target TEXT, speaker TEXT,
    at REAL NOT NULL, PRIMARY KEY (block, space, channel, root)
);
CREATE TABLE IF NOT EXISTS chat_guard (
    block TEXT NOT NULL, space TEXT NOT NULL, thread TEXT NOT NULL, at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_guard_by_thread ON chat_guard(block, space, thread, at);
CREATE TABLE IF NOT EXISTS chat_turns (key TEXT PRIMARY KEY, turns INTEGER NOT NULL, paused_at REAL, at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS chat_drops (
    block TEXT NOT NULL, reason TEXT NOT NULL, count INTEGER NOT NULL, PRIMARY KEY (block, reason)
);
CREATE TABLE IF NOT EXISTS chat_rolling (key TEXT PRIMARY KEY, handle TEXT NOT NULL, at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS chat_handles (
    handle TEXT PRIMARY KEY, block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, root TEXT NOT NULL,
    at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_handles_by_place ON chat_handles(block, space, channel, at);
CREATE TABLE IF NOT EXISTS chat_retries (
    id INTEGER PRIMARY KEY, handle TEXT NOT NULL, kind TEXT NOT NULL, payload TEXT NOT NULL, first_at REAL NOT NULL,
    next_at REAL NOT NULL
);
";

const KEEP_S: f64 = 14.0 * 86_400.0;
const HOUR_S: f64 = 3600.0;
const AUDIT_EVERY_S: f64 = 600.0;
const AUDIT_KEYS: usize = 4096;

/// A claim on one message. Dropped without [`Claim::keep`] - on an error, a panic or a cancelled task - it is
/// released, so that a redelivery is handled.
pub struct Claim<'a> {
    app: &'a SharedApp,
    key: [String; 4],
    kept: bool,
}

impl<'a> Claim<'a> {
    /// `None` when the message was claimed before.
    pub fn take(app: &'a SharedApp, m: &Message) -> Result<Option<Self>> {
        let key = [&m.block, &m.space, &m.channel, &m.message_id].map(String::clone);
        let sql = "INSERT OR IGNORE INTO chat_seen VALUES (?1,?2,?3,?4,?5)";
        let new = app.store.with(|c| Ok(c.execute(sql, params![key[0], key[1], key[2], key[3], util::now()])?))?;
        Ok((new > 0).then_some(Self { app, key, kept: false }))
    }

    pub fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let sql = "DELETE FROM chat_seen WHERE block=?1 AND space=?2 AND channel=?3 AND message=?4";
        if let Err(e) = self.app.store.with(|c| Ok(c.execute(sql, self.key.each_ref())?)) {
            tracing::error!("releasing a chat message: {e}");
        }
    }
}

/// Deletes what is older than 14 days.
pub fn prune(app: &SharedApp) -> Result<()> {
    app.store.with(|c| {
        for table in ["chat_seen", "chat_active", "chat_posts", "chat_threads", "chat_guard", "chat_rolling"] {
            c.execute(&format!("DELETE FROM {table} WHERE at<?1"), [util::now() - KEEP_S])?;
        }
        c.execute("DELETE FROM chat_turns WHERE at<?1 AND paused_at IS NULL", [util::now() - KEEP_S])?;
        c.execute("DELETE FROM chat_handles WHERE at<?1", [util::now() - 6.0 * KEEP_S])?;
        Ok(())
    })
}

/// Follows a target that got another address. Runs inside the caller's transaction.
pub fn rename_target(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    for table in ["chat_posts", "chat_threads"] {
        tx.execute(&format!("UPDATE {table} SET target=?2 WHERE target=?1"), [from, to])?;
    }
    // Keys end with the target's address, or with the agent's name for the copies of events.
    let ends =
        |text: &str| [format!("|{text}"), text.strip_prefix("agent:").map_or(String::new(), |a| format!("|{a}"))];
    for (from, to) in ends(from).iter().zip(ends(to)).filter(|(from, _)| !from.is_empty()) {
        tx.execute(
            "UPDATE OR REPLACE chat_rolling SET key=substr(key, 1, length(key)-length(?1))||?2
             WHERE substr(key, -length(?1))=?1",
            [from, &to],
        )?;
    }
    let mut members = vec![("to", from, to), ("recheck.routed", from, to), ("origin.target_address", from, to)];
    if let (Some(from), Some(to)) = (from.strip_prefix("project:"), to.strip_prefix("project:")) {
        members.extend(["project", "recheck.project", "origin.project"].map(|name| (name, from, to)));
    }
    for (name, from, to) in members {
        let sql = "UPDATE chat_retries SET payload=json_set(payload, ?1, ?3) WHERE json_extract(payload, ?1)=?2";
        tx.execute(sql, [&format!("$.{name}"), from, to])?;
    }
    conversations::rename_target(tx, from, to)
}

// ---- Chats seen lately ----

#[derive(Debug, Clone)]
pub struct ActiveChat {
    pub chat: String,
    pub name: Option<String>,
    pub parent: Option<String>,
    pub dm: bool,
}

pub fn note_active(app: &SharedApp, m: &Message, chat: &str, name: Option<&str>, dm: bool) -> Result<()> {
    let name = name.filter(|n| !n.is_empty());
    let parent = m.parent_channel.as_ref().filter(|p| *p != chat).or((m.channel != chat).then_some(&m.channel));
    app.store.with(|c| {
        c.execute(
            "INSERT INTO chat_active VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(block, space, chat) DO UPDATE SET
             name=COALESCE(excluded.name, name), parent=excluded.parent, dm=excluded.dm, at=excluded.at",
            params![m.block, m.space, chat, name, parent, dm, util::now()],
        )?;
        Ok(())
    })
}

/// Chats with a message in the last 14 days, by name.
pub fn active_chats(app: &SharedApp, block: &str, space: &str) -> Result<Vec<ActiveChat>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT chat, name, parent, dm FROM chat_active WHERE block=?1 AND space=?2 AND at>?3
             ORDER BY dm DESC, COALESCE(name, chat), chat",
        )?;
        let read =
            |r: &rusqlite::Row| Ok(ActiveChat { chat: r.get(0)?, name: r.get(1)?, parent: r.get(2)?, dm: r.get(3)? });
        Ok(q.query_map(params![block, space, util::now() - KEEP_S], read)?.collect::<rusqlite::Result<_>>()?)
    })
}

// ---- Our own posts ----

/// Remembers that a platform message was posted by us for a target, so replies to it route back.
///
/// `thread` is the conversation's root; without one the message starts its own thread. Record every part of a split
/// post with the same root.
#[allow(clippy::too_many_arguments)]
pub fn record_post(
    app: &SharedApp,
    block: &str,
    space: &str,
    channel: &str,
    thread: Option<&str>,
    message_id: &str,
    target: Option<&str>,
    conversation: Option<&str>,
) -> Result<()> {
    let root = thread.filter(|t| !t.is_empty()).unwrap_or(message_id);
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO chat_posts VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![block, space, channel, message_id, root, target, conversation, util::now()],
        )?;
        Ok(())
    })
}

/// One of our posts.
#[derive(Debug, Clone, PartialEq)]
pub struct Post {
    pub message: String,
    pub root: String,
    pub target: Option<String>,
    pub conversation: Option<String>,
}

fn read_post(r: &rusqlite::Row) -> rusqlite::Result<Post> {
    Ok(Post { message: r.get(0)?, root: r.get(1)?, target: r.get(2)?, conversation: r.get(3)? })
}

/// Our post with this message id. Blocks also use it to recognise their own messages when they come back as events.
pub fn find_post(app: &SharedApp, block: &str, space: &str, channel: &str, message: &str) -> Result<Option<Post>> {
    app.store.with(|c| {
        let sql = "SELECT message, root, target, conversation FROM chat_posts
                   WHERE block=?1 AND space=?2 AND channel=?3 AND message=?4";
        Ok(c.query_row(sql, [block, space, channel, message], read_post).optional()?)
    })
}

/// Our newest post in a thread.
pub fn last_post(app: &SharedApp, block: &str, space: &str, channel: &str, root: &str) -> Result<Option<Post>> {
    app.store.with(|c| {
        let sql = "SELECT message, root, target, conversation FROM chat_posts
                   WHERE block=?1 AND space=?2 AND channel=?3 AND root=?4 ORDER BY at DESC, rowid DESC LIMIT 1";
        Ok(c.query_row(sql, [block, space, channel, root], read_post).optional()?)
    })
}

// ---- Threads ----

/// Target that answers in a thread, when one was chosen or pinned.
pub fn thread_target(app: &SharedApp, block: &str, space: &str, channel: &str, root: &str) -> Result<Option<String>> {
    thread_column(app, "target", [block, space, channel, root])
}

/// Who spoke last through us in a thread.
pub fn speaker(app: &SharedApp, block: &str, space: &str, channel: &str, root: &str) -> Result<Option<String>> {
    thread_column(app, "speaker", [block, space, channel, root])
}

fn thread_column(app: &SharedApp, column: &str, key: [&str; 4]) -> Result<Option<String>> {
    app.store.with(|c| {
        let sql = format!("SELECT {column} FROM chat_threads WHERE block=?1 AND space=?2 AND channel=?3 AND root=?4");
        Ok(c.query_row(&sql, key, |r| r.get(0)).optional()?.flatten())
    })
}

pub fn set_thread_target(app: &SharedApp, key: [&str; 4], target: Option<&str>) -> Result<()> {
    set_thread_column(app, "target", key, target)
}

pub fn set_speaker(app: &SharedApp, key: [&str; 4], speaker: &str) -> Result<()> {
    set_thread_column(app, "speaker", key, Some(speaker))
}

fn set_thread_column(app: &SharedApp, column: &str, key: [&str; 4], value: Option<&str>) -> Result<()> {
    app.store.with(|c| {
        let sql = format!(
            "INSERT INTO chat_threads (block, space, channel, root, {column}, at) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(block, space, channel, root) DO UPDATE SET {column}=excluded.{column}, at=excluded.at"
        );
        c.execute(&sql, params![key[0], key[1], key[2], key[3], value, util::now()])?;
        Ok(())
    })
}

/// The conversation that waits for the next message under this key, and the one it got.
pub fn rolling(app: &SharedApp, key: &str) -> Result<Option<String>> {
    let sql = "SELECT handle FROM chat_rolling WHERE key=?1";
    app.store.with(|c| Ok(c.query_row(sql, [key], |r| r.get(0)).optional()?))
}

pub fn set_rolling(app: &SharedApp, key: &str, handle: &str) -> Result<()> {
    let sql = "INSERT OR REPLACE INTO chat_rolling VALUES (?1,?2,?3)";
    app.store.with(|c| Ok(c.execute(sql, params![key, handle, util::now()])?)).map(drop)
}

/// Remembers where a conversation is answered, for replies by `<space>:<channel>[:<root>]`.
pub fn note_handle(app: &SharedApp, handle: &str, block: &str, space: &str, channel: &str, root: &str) -> Result<()> {
    let sql = "INSERT OR REPLACE INTO chat_handles VALUES (?1,?2,?3,?4,?5,?6)";
    app.store.with(|c| Ok(c.execute(sql, params![handle, block, space, channel, root, util::now()])?)).map(drop)
}

/// Conversations of a place, newest first; `root` narrows them to one thread.
pub fn handles_at(app: &SharedApp, block: &str, space: &str, channel: &str, root: Option<&str>) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT handle FROM chat_handles WHERE block=?1 AND space=?2 AND channel=?3 AND (?4 IS NULL OR root=?4)
             ORDER BY at DESC, rowid DESC LIMIT 100",
        )?;
        let rows = q.query_map(params![block, space, channel, root], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

// ---- Loop guard and turn cap ----

/// Loop guard: false when the thread already has its hourly number of bot posts. Counts the post when true.
///
/// `thread` must be unique in the space; [`thread_key`] makes one. Count a split post once.
pub fn allow_post(app: &SharedApp, block: &str, space: &str, thread: &str, per_hour: u32) -> Result<bool> {
    let now = util::now();
    let allowed = app.store.tx(|tx| {
        let key = params![block, space, thread, now - HOUR_S];
        tx.execute("DELETE FROM chat_guard WHERE block=?1 AND space=?2 AND thread=?3 AND at<=?4", key)?;
        let sql = "SELECT COUNT(*) FROM chat_guard WHERE block=?1 AND space=?2 AND thread=?3";
        let posts: u32 = tx.query_row(sql, [block, space, thread], |r| r.get(0))?;
        if posts < per_hour.max(1) {
            tx.execute("INSERT INTO chat_guard VALUES (?1,?2,?3,?4)", params![block, space, thread, now])?;
        }
        Ok(posts < per_hour.max(1))
    })?;
    if !allowed {
        audit::record(
            app,
            audit::Entry {
                origin: block.into(),
                destination: block.into(),
                action: "loop_guard".into(),
                target: format!("{space}/{thread}"),
                outcome: "refused".into(),
                detail: format!("more than {per_hour} posts in an hour"),
                ..Default::default()
            },
        );
    }
    Ok(allowed)
}

/// Thread name for the loop guard: ids repeat between channels.
pub fn thread_key(channel: &str, root: &str) -> String {
    format!("{channel}:{root}")
}

/// Turn cap of one thread, keyed `<block>:<space>:<channel>:<root>`: counts a message in either direction. False once
/// the cap is passed; the owner is told the first time.
pub fn count_turn(app: &SharedApp, key: &str) -> Result<bool> {
    let cap = match app.cfg.root.get("turn_cap") {
        None => 200,
        Some(v) => v.as_u64().unwrap_or(0),
    };
    if cap == 0 {
        return Ok(true);
    }
    let now = util::now();
    let (open, first) = app.store.tx(|tx| {
        let sql = "SELECT turns, paused_at IS NOT NULL FROM chat_turns WHERE key=?1";
        let (turns, paused) =
            tx.query_row(sql, [key], |r| Ok((r.get::<_, u64>(0)?, r.get(1)?))).optional()?.unwrap_or((0, false));
        let open = !paused && turns < cap;
        tx.execute(
            "INSERT INTO chat_turns VALUES (?1,?2,?3,?4)
             ON CONFLICT(key) DO UPDATE SET turns=excluded.turns, paused_at=COALESCE(paused_at, excluded.paused_at),
                 at=excluded.at",
            params![key, turns + u64::from(open), (!open).then_some(now), now],
        )?;
        Ok((open, !open && !paused))
    })?;
    if first {
        let text = format!("A chat thread reached {cap} automatic turns and is paused. Resume it in the inbox.");
        notices::raise(app, &pause_key(key), &text, json!({"root": key}));
        audit::record(
            app,
            audit::Entry {
                origin: key.split(':').next().unwrap_or_default().into(),
                action: "turn_cap".into(),
                target: key.into(),
                outcome: "refused".into(),
                ..Default::default()
            },
        );
    }
    Ok(open)
}

fn pause_key(key: &str) -> String {
    format!("turn_cap:{key}")
}

/// Threads paused by the turn cap, latest first: `{root, turns, paused_at}`.
pub fn paused(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let sql = "SELECT key, turns, paused_at FROM chat_turns WHERE paused_at IS NOT NULL ORDER BY paused_at DESC";
        let read = |r: &rusqlite::Row| {
            Ok(json!({"root": r.get::<_, String>(0)?, "turns": r.get::<_, u64>(1)?,
                      "paused_at": util::iso(r.get(2)?)}))
        };
        Ok(c.prepare(sql)?.query_map([], read)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Lets a paused thread continue with a fresh count. False when it was not paused.
pub fn resume(app: &SharedApp, who: &Caller, key: &str) -> Result<bool> {
    crate::core::access::require_owner(who)?;
    let sql = "DELETE FROM chat_turns WHERE key=?1 AND paused_at IS NOT NULL";
    let resumed = app.store.with(|c| Ok(c.execute(sql, [key])?))? > 0;
    if resumed {
        notices::clear(app, &pause_key(key));
        let block = key.split(':').next().unwrap_or_default();
        audit::record(app, audit::Entry::by(who, block, "conversation_resume").target(key));
    }
    Ok(resumed)
}

// ---- Drops ----

/// Counts a message that was not routed. The audit log gets one row per channel and reason in ten minutes.
pub fn count_drop(app: &SharedApp, block: &str, space: &str, channel: Option<&str>, reason: &str) -> Result<()> {
    app.store.with(|c| {
        let sql = "INSERT INTO chat_drops VALUES (?1,?2,1) ON CONFLICT(block, reason) DO UPDATE SET count=count+1";
        Ok(c.execute(sql, [block, reason])?)
    })?;
    let place = format!("{space}/{}", channel.unwrap_or("direct"));
    if !first_in(app, &format!("{block}|{place}|{reason}")) {
        return Ok(());
    }
    audit::record(
        app,
        audit::Entry {
            origin: block.into(),
            source: block.into(),
            destination: block.into(),
            action: "chat_event".into(),
            target: place,
            outcome: "dropped".into(),
            detail: reason.into(),
            ..Default::default()
        },
    );
    Ok(())
}

fn first_in(app: &SharedApp, key: &str) -> bool {
    let mut audited = app.chat.audited.lock().unwrap_or_else(|e| e.into_inner());
    let now = util::now();
    if audited.get(key).is_some_and(|at| now - at < AUDIT_EVERY_S) {
        return false;
    }
    if audited.len() >= AUDIT_KEYS {
        audited.retain(|_, at| now - *at < AUDIT_EVERY_S);
        if audited.len() >= AUDIT_KEYS
            && let Some(oldest) = audited.iter().min_by(|a, b| a.1.total_cmp(b.1)).map(|(k, _)| k.clone())
        {
            audited.remove(&oldest);
        }
    }
    audited.insert(key.into(), now);
    true
}

/// `(dropped, drop_reasons)` for a block's status.
pub fn drops(app: &SharedApp, block: &str) -> Result<(u64, Value)> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT reason, count FROM chat_drops WHERE block=?1 ORDER BY reason")?;
        let rows = q.query_map([block], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let rows: Vec<(String, u64)> = rows.collect::<rusqlite::Result<_>>()?;
        let total = rows.iter().map(|(_, n)| n).sum();
        Ok((total, rows.into_iter().map(|(reason, n)| (reason, n.into())).collect::<Map<_, _>>().into()))
    })
}

// ---- Rates and reminders ----

/// Counts one message of a sender against `count` per `window` seconds; false when it is over.
pub fn within_rate(app: &SharedApp, block: &str, sender: &str, count: usize, window: f64) -> bool {
    let mut rates = app.chat.rates.lock().unwrap_or_else(|e| e.into_inner());
    let now = util::now();
    if rates.len() >= AUDIT_KEYS {
        rates.retain(|_, times: &mut VecDeque<f64>| times.back().is_some_and(|t| now - t < window));
    }
    let times = rates.entry((block.into(), sender.into())).or_default();
    while times.front().is_some_and(|t| now - t >= window) {
        times.pop_front();
    }
    let ok = times.len() < count;
    if ok {
        times.push_back(now);
    }
    ok
}

/// True when this reminder was not given within `every` seconds; notes that it is given now.
pub fn remind(app: &SharedApp, ns: &str, key: &str, every: f64) -> Result<bool> {
    let last = app.store.kv_get(ns, key)?.and_then(|t| t.parse::<f64>().ok());
    if last.is_some_and(|t| util::now() - t < every) {
        return Ok(false);
    }
    app.store.kv_set(ns, key, &util::now().to_string())?;
    Ok(true)
}

/// Error for a reply in a paused thread.
pub fn paused_error(handle: &str) -> Error {
    Error::conflict(format!("{handle} is paused. The owner can resume it in the inbox."))
}
