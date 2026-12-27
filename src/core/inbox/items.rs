//! Stored items, reading positions and receipts: everything that touches the inbox tables.

use super::{super::conversations, NewItem};
use crate::{Result, app::SharedApp, text, types::*};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::{Map, Value, json};

pub(super) const DIGEST: &str = "watch_digest";
const DIGEST_ITEMS: usize = 200;

pub(in crate::core) struct Item {
    pub cursor: i64,
    pub owner: String,
    pub handle: String,
    pub destination: String,
    pub kind: String,
    pub project: Option<String>,
    pub body: Map<String, Value>,
    pub at: f64,
}

const COLUMNS: &str = "i.cursor, i.owner, i.handle, i.destination, i.kind, i.project, i.body, i.at";

fn row(r: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        cursor: r.get(0)?,
        owner: r.get(1)?,
        handle: r.get(2)?,
        destination: r.get(3)?,
        kind: r.get(4)?,
        project: r.get(5)?,
        body: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        at: r.get(7)?,
    })
}

impl Item {
    /// The public object: members the reader may see, text framed by its author's trust.
    pub fn view(&self) -> Value {
        let trust = self.trust();
        let mut out = json!({
            "cursor": self.cursor, "handle": self.handle, "owner": self.owner, "destination": self.destination,
            "kind": self.kind, "at": crate::util::iso(self.at),
        });
        if let Some(subject) = self.body.get("subject") {
            out["subject"] = match (subject.as_str(), trust) {
                (Some(s), t) if t != "owner" => text::neutralise(s).into(),
                _ => subject.clone(),
            };
        }
        if let Some(body) = self.body.get("text") {
            out["text"] = body.as_str().map_or_else(|| body.clone(), |t| self.framed(t).into());
        }
        out["project"] = json!(self.project);
        for (k, v) in &self.body {
            if matches!(k.as_str(), "subject" | "text" | "project") || k.starts_with('_') {
                continue;
            }
            out[k] = match v.as_str() {
                Some(raw) if k == "raw_text" && trust != "owner" => text::neutralise(raw).into(),
                _ => v.clone(),
            };
        }
        out["message_id"] = format!("msg_{}", self.cursor).into();
        out
    }

    fn trust(&self) -> &str {
        self.body.get("trust").and_then(Value::as_str).unwrap_or_default()
    }

    fn framed(&self, text: &str) -> String {
        let shown = if self.body.contains_key(super::FRAMED) {
            text.to_string()
        } else {
            super::frame_from(self.body.get("from").unwrap_or(&Value::Null), self.trust(), text)
        };
        match self.body.get(super::NOTE).and_then(Value::as_str) {
            Some(note) => format!("{shown}\n\n{note}"),
            None => shown,
        }
    }

    /// Text below owner level that someone other than `reader` wrote.
    pub fn is_third_party(&self, reader: &str) -> bool {
        let own = self.body.get("from").is_some_and(|f| f["agent"] == reader);
        !own && !matches!(self.trust(), "" | "owner" | "owner-agent" | "system")
    }
}

/// Which items one read selects and whose positions it uses.
#[derive(Clone, Default)]
pub(in crate::core) struct View {
    pub agent: String,
    /// The owner looking at a conversation of others: every mailbox, positions apart from the agents' own.
    pub oversight: bool,
    /// Also Watch digests in other mailboxes.
    pub digests: bool,
    pub conversation: Option<String>,
    /// Handles linked to `conversation`.
    pub handles: Option<Vec<String>>,
    pub project: Option<String>,
    pub block: Option<String>,
    /// Without context and Watch digests.
    pub news: bool,
    /// `None` when unlimited.
    pub scopes: Option<Vec<String>>,
    pub since: Option<i64>,
    pub limit: u32,
}

impl View {
    /// The whole mailbox of a caller, within its scopes.
    pub fn mailbox(who: &Caller, limit: u32) -> Self {
        let scopes = who.limits.scopes.clone().filter(|s| !s.iter().any(|x| x == "*"));
        Self { agent: who.agent.clone(), digests: who.owner, scopes, limit, ..Default::default() }
    }
    fn reader(&self) -> String {
        if self.oversight { format!("{}#oversight", self.agent) } else { self.agent.clone() }
    }
    fn filtered(&self) -> bool {
        self.conversation.is_some() || self.project.is_some() || self.block.is_some()
    }
    /// Where this view stands when nothing is new.
    fn current(&self, c: &Connection) -> Result<i64> {
        let reader = self.reader();
        let idle = match &self.conversation {
            Some(h) => position(c, &reader, "idle", h)?,
            None => 0,
        };
        Ok(idle.max(position(c, &reader, "global", "")?))
    }
}

const NOT_ARCHIVED: &str = "NOT EXISTS (SELECT 1 FROM conversations a WHERE a.handle=i.handle AND a.archived=1)";

fn select(c: &Connection, v: &View) -> Result<Vec<Item>> {
    let base = match v.since {
        Some(since) => since,
        None => position(c, &v.reader(), "global", "")?,
    };
    let list = |l: &Option<Vec<String>>| l.as_ref().map(|l| json!(l).to_string());
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM inbox_items i WHERE i.cursor > ?1
             AND (?2 OR i.owner=?3 OR (?4 AND i.kind='{DIGEST}' AND json_extract(i.body, '$.for_owner') IS NULL))
             AND (?5 IS NULL OR i.handle IN (SELECT value FROM json_each(?5))
                  OR i.in_reply_to IN (SELECT value FROM json_each(?5)))
             AND (?6 IS NULL OR i.project=?6)
             AND (?7 IS NULL OR i.destination=?7 OR i.kind=?7||'_event' OR json_extract(i.body, '$.from.block')=?7)
             AND (?8 IS NULL OR coalesce('project:'||i.project, 'general') IN (SELECT value FROM json_each(?8)))
             AND (?9 OR i.cursor > coalesce((SELECT p.cursor FROM inbox_positions p
                  WHERE p.reader=?10 AND p.kind='item' AND p.handle=i.handle), 0))
             AND (NOT ?12 OR i.kind NOT IN ('context', '{DIGEST}'))
             AND {NOT_ARCHIVED}
         ORDER BY i.cursor LIMIT ?11"
    ))?;
    let rows = q.query_map(
        params![
            base,
            v.oversight,
            v.agent,
            v.digests,
            list(&v.handles),
            v.project,
            v.block,
            list(&v.scopes),
            v.since.is_some(),
            v.reader(),
            v.limit,
            v.news,
        ],
        row,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Selects items and, unless `peek`, moves the reader's positions with them. Returns the view's cursor.
pub(in crate::core) fn read(app: &SharedApp, v: &View, peek: bool) -> Result<(Vec<Item>, i64)> {
    app.store.tx(|tx| {
        let items = select(tx, v)?;
        let Some(last) = items.last().map(|i| i.cursor) else {
            // A cursor beyond the newest item would hide future items from a client that passes it back.
            let since = v.since.unwrap_or(0).min(newest(tx, None)?);
            return Ok((items, since.max(v.current(tx)?)));
        };
        if !peek {
            let reader = v.reader();
            if v.filtered() {
                for i in &items {
                    advance(tx, &reader, "item", &i.handle, i.cursor)?;
                }
            } else {
                advance(tx, &reader, "global", "", last)?;
            }
            if let Some(h) = &v.conversation {
                advance(tx, &reader, "idle", h, last)?;
            }
        }
        Ok((items, last))
    })
}

/// Items after `v.since` without touching positions.
pub(in crate::core) fn list(app: &SharedApp, v: &View) -> Result<Vec<Item>> {
    app.store.with(|c| select(c, v))
}

fn position(c: &Connection, reader: &str, kind: &str, handle: &str) -> Result<i64> {
    let mut q = c.prepare_cached("SELECT cursor FROM inbox_positions WHERE reader=?1 AND kind=?2 AND handle=?3")?;
    Ok(q.query_row([reader, kind, handle], |r| r.get(0)).optional()?.unwrap_or(0))
}

/// Moves a position forward, never back. Returns where it stands.
fn advance(c: &Connection, reader: &str, kind: &str, handle: &str, cursor: i64) -> Result<i64> {
    let mut q = c.prepare_cached(
        "INSERT INTO inbox_positions (reader, kind, handle, cursor) VALUES (?1,?2,?3,?4)
         ON CONFLICT(reader, kind, handle) DO UPDATE SET cursor=max(cursor, excluded.cursor) RETURNING cursor",
    )?;
    Ok(q.query_row(params![reader, kind, handle, cursor], |r| r.get(0))?)
}

/// Newest cursor of a mailbox, or of the instance.
pub(super) fn newest(c: &Connection, agent: Option<&str>) -> Result<i64> {
    let sql = "SELECT coalesce(max(cursor), 0) FROM inbox_items WHERE ?1 IS NULL OR owner=?1";
    Ok(c.prepare_cached(sql)?.query_row([agent], |r| r.get(0))?)
}

pub(super) fn acknowledge(app: &SharedApp, agent: &str, cursor: i64) -> Result<i64> {
    app.store.tx(|tx| {
        let cursor = cursor.min(newest(tx, Some(agent))?);
        advance(tx, agent, "global", "", cursor)
    })
}

/// Stores an item inside the caller's transaction and returns its handle and cursor. The caller emits
/// `Event::Item`. A Watch digest joins an unread one of the same channel instead.
pub(in crate::core) fn insert(tx: &Transaction, mut new: NewItem) -> Result<(String, i64)> {
    if new.kind == DIGEST
        && let Some(merged) = merge_digest(tx, &new)?
    {
        return Ok(merged);
    }
    if new.handle.is_empty() {
        new.handle = conversations::new_handle();
    }
    let now = crate::util::now();
    let known = conversations::find(tx, &new.handle)?;
    let project = new.project.or_else(|| known.as_ref().and_then(|c| c.project.clone()));
    let in_reply_to = new.body.get("in_reply_to").and_then(Value::as_str).map(str::to_string);
    tx.prepare_cached(
        "INSERT INTO inbox_items (owner, handle, destination, kind, project, in_reply_to, body, at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?
    .execute(params![
        new.owner,
        new.handle,
        new.destination,
        new.kind,
        project,
        in_reply_to,
        Value::Object(new.body).to_string(),
        now,
    ])?;
    let cursor = tx.last_insert_rowid();
    if let Some(c) = known {
        tx.prepare_cached("UPDATE conversations SET updated_at=?1 WHERE handle IN (?2, ?3)")?.execute(params![
            now,
            c.handle,
            c.root()
        ])?;
    }
    Ok((new.handle, cursor))
}

/// Adds events to the latest digest of the same channel that nobody has seen. `None` when there is none.
fn merge_digest(tx: &Transaction, new: &NewItem) -> Result<Option<(String, i64)>> {
    const KEY: [&str; 4] = ["block", "space", "channel", "dm"];
    let unread = tx
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM inbox_items i WHERE i.owner=?1 AND i.kind='{DIGEST}' AND i.project IS ?2
                 AND {UNSEEN} ORDER BY i.cursor DESC"
        ))?
        .query_map(params![new.owner, new.project], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let Some(mut old) = unread.into_iter().find(|i| KEY.iter().all(|k| i.body.get(*k) == new.body.get(*k))) else {
        return Ok(None);
    };
    let count = |b: &Map<String, Value>| b.get("count").and_then(Value::as_u64).unwrap_or(0);
    let entries = |b: &Map<String, Value>| b.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    let total = count(&old.body) + count(&new.body);
    let mut items = entries(&old.body);
    items.extend(entries(&new.body));
    items.drain(..items.len().saturating_sub(DIGEST_ITEMS));
    old.body.extend(new.body.clone());
    old.body.insert("count".into(), total.into());
    old.body.insert("items".into(), items.into());
    let body = Value::Object(old.body).to_string();
    tx.execute("UPDATE inbox_items SET body=?2 WHERE cursor=?1", params![old.cursor, body])?;
    Ok(Some((old.handle, old.cursor)))
}

/// The mailbox's own agent has not reached item `i` by its global or item position.
const UNREAD: &str = "NOT EXISTS (SELECT 1 FROM inbox_positions p WHERE p.reader=i.owner AND p.cursor>=i.cursor
    AND (p.kind='global' OR (p.kind='item' AND p.handle=i.handle)))";
/// Reader of what the owner opens in the console. It has item positions only.
const CONSOLE: &str = "owner#console";
/// Neither the mailbox's own agent nor the owner in the console has read item `i`.
const UNSEEN: &str = "NOT EXISTS (SELECT 1 FROM inbox_positions p WHERE p.reader IN (i.owner, 'owner#console')
    AND p.cursor>=i.cursor AND (p.kind='global' OR (p.kind='item' AND p.handle=i.handle)))";

pub(super) fn count_unread(app: &SharedApp, agent: &str) -> Result<u64> {
    app.store.with(|c| {
        let sql = format!("SELECT count(*) FROM inbox_items i WHERE i.owner=?1 AND {UNREAD} AND {NOT_ARCHIVED}");
        Ok(c.prepare_cached(&sql)?.query_row([agent], |r| r.get(0))?)
    })
}

/// Mailbox messages their agent has neither read, been handed nor answered since `before`.
pub(in crate::core) fn not_picked_up(app: &SharedApp, before: f64) -> Result<Vec<Item>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM inbox_items i JOIN conversations v ON v.handle=i.handle
             WHERE i.kind='message' AND i.destination='mailbox' AND i.at<?1 AND i.owner<>'owner'
                 AND i.owner NOT LIKE 'block:%' AND v.status IN ('delivered', 'working') AND v.archived=0 AND {UNREAD}
                 AND NOT EXISTS (SELECT 1 FROM inbox_items a WHERE a.in_reply_to=i.handle AND a.cursor>i.cursor)
                 AND NOT EXISTS (SELECT 1 FROM inbox_receipts r WHERE r.cursor=i.cursor)
             ORDER BY i.cursor"
        ))?;
        Ok(q.query_map([before], row)?.collect::<rusqlite::Result<_>>()?)
    })
}

pub(in crate::core) fn get(app: &SharedApp, cursor: i64) -> Result<Option<Item>> {
    app.store.with(|c| {
        let sql = format!("SELECT {COLUMNS} FROM inbox_items i WHERE i.cursor=?1");
        Ok(c.prepare_cached(&sql)?.query_row([cursor], row).optional()?)
    })
}

/// Items of exactly these handles after a cursor, in order, in any mailbox.
pub(in crate::core) fn of(app: &SharedApp, handles: &[String], after: i64, limit: u32) -> Result<Vec<Item>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM inbox_items i WHERE i.handle IN (SELECT value FROM json_each(?1)) AND i.cursor>?2
             ORDER BY i.cursor LIMIT ?3"
        ))?;
        let rows = q.query_map(params![json!(handles).to_string(), after, limit], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Answers that name `handle`, oldest first.
pub(in crate::core) fn answers(app: &SharedApp, handle: &str) -> Result<Vec<Item>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM inbox_items i WHERE i.in_reply_to=?1 AND i.kind='message' ORDER BY i.cursor"
        ))?;
        Ok(q.query_map([handle], row)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Moves the item positions of a handle's items for the console up to `cursor`, or to its newest item. The agents' own
/// positions stay, except in the owner's mailbox. `count` must match a digest, which grows in place. True when a position
/// moved.
pub(super) fn mark_read(app: &SharedApp, handle: &str, cursor: Option<i64>, count: Option<u64>) -> Result<bool> {
    app.store.tx(|tx| {
        let mut q = tx.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM inbox_items i WHERE i.handle=?1 AND (?2 IS NULL OR i.cursor<=?2) AND {UNSEEN}
             ORDER BY i.cursor"
        ))?;
        let items = q.query_map(params![handle, cursor], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut moved = false;
        for i in items {
            let grown = i.kind == DIGEST && count.is_some_and(|n| i.body.get("count") != Some(&n.into()));
            if !grown {
                let reader = if i.owner == "owner" { "owner" } else { CONSOLE };
                advance(tx, reader, "item", handle, i.cursor)?;
                moved = true;
            }
        }
        Ok(moved)
    })
}

/// What the owner wrote is no news to them, nor is what already went out to a chat.
const FOR_THE_CONSOLE: &str =
    "COALESCE(json_extract(i.body, '$.from.agent'), '')<>'owner' AND i.owner NOT LIKE 'block:%'";

pub(super) fn is_unread(app: &SharedApp, handle: &str) -> Result<bool> {
    app.store.with(|c| {
        let sql =
            format!("SELECT EXISTS (SELECT 1 FROM inbox_items i WHERE i.handle=?1 AND {UNSEEN} AND {FOR_THE_CONSOLE})");
        Ok(c.prepare_cached(&sql)?.query_row([handle], |r| r.get(0))?)
    })
}

/// Conversations the console lists as unread.
pub(super) fn unread_threads(app: &SharedApp) -> Result<u64> {
    app.store.with(|c| {
        let sql = format!(
            "SELECT count(DISTINCT c.root) FROM inbox_items i JOIN conversations c ON c.handle=i.handle
             JOIN conversations r ON r.handle=c.root
             WHERE c.archived=0 AND r.archived=0 AND NOT (r.destination='mailbox' AND r.owner='owner')
             AND {UNSEEN} AND {FOR_THE_CONSOLE}"
        );
        Ok(c.prepare_cached(&sql)?.query_row([], |r| r.get(0))?)
    })
}

/// Replaces members of the newest item of a handle while nobody has seen it.
pub(super) fn amend_unread(tx: &Transaction, handle: &str, members: Map<String, Value>) -> Result<bool> {
    let sql = format!(
        "SELECT i.cursor, i.body FROM inbox_items i
         WHERE i.cursor=(SELECT MAX(cursor) FROM inbox_items WHERE handle=?1) AND {UNSEEN}"
    );
    let found: Option<(i64, String)> =
        tx.prepare_cached(&sql)?.query_row([handle], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((cursor, body)) = found else { return Ok(false) };
    let mut body: Map<String, Value> = serde_json::from_str(&body)?;
    body.extend(members);
    tx.execute("UPDATE inbox_items SET body=?2 WHERE cursor=?1", params![cursor, Value::Object(body).to_string()])?;
    Ok(true)
}

pub(super) fn add_receipt(app: &SharedApp, cursor: i64, transport: &str) -> Result<()> {
    app.store.with(|c| {
        c.prepare_cached("INSERT OR IGNORE INTO inbox_receipts (cursor, transport, at) VALUES (?1,?2,?3)")?
            .execute(params![cursor, transport, crate::util::now()])?;
        Ok(())
    })
}

/// `{transport, at}` for every hand-over of a handle's items.
pub(in crate::core) fn receipts(app: &SharedApp, handle: &str) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(
            "SELECT r.transport, r.at FROM inbox_receipts r JOIN inbox_items i USING (cursor) WHERE i.handle=?1
             ORDER BY r.at",
        )?;
        let rows = q.query_map([handle], |r| {
            Ok(json!({"transport": r.get::<_, String>(0)?, "at": crate::util::iso(r.get(1)?)}))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}
