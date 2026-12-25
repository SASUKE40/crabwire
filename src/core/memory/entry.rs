//! The stored entry, its history and how both appear to readers.

use super::place::{Place, Scope};
use crate::{Error, Result, text, types::*, util};
use rusqlite::{Connection, OptionalExtension, Row, named_params, params};
use serde_json::{Value, json};

pub const MAX_BODY: usize = 20_000;
pub const MAX_TITLE: usize = 200;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_entries (
    pk INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, scope TEXT NOT NULL, namespace TEXT NOT NULL, key TEXT,
    title TEXT NOT NULL, body TEXT NOT NULL, tags TEXT NOT NULL, source TEXT NOT NULL, created_by TEXT NOT NULL,
    content_by TEXT NOT NULL, level TEXT NOT NULL, imported_by TEXT, writer TEXT NOT NULL, content_hash TEXT NOT NULL,
    sync_source TEXT, sync_key TEXT, sync_scope TEXT, sync_agent TEXT, sync_hash TEXT,
    deleted_by TEXT, deleted_at REAL, created_at REAL NOT NULL, updated_at REAL NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS memory_slot ON memory_entries (scope, namespace, key)
    WHERE key IS NOT NULL AND deleted_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS memory_synced ON memory_entries (sync_agent, sync_source, sync_key, sync_scope)
    WHERE sync_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS memory_recent ON memory_entries (scope, updated_at);
CREATE INDEX IF NOT EXISTS memory_content ON memory_entries (scope, content_hash);
CREATE TABLE IF NOT EXISTS memory_history (
    rev INTEGER PRIMARY KEY AUTOINCREMENT, entry TEXT NOT NULL, at REAL NOT NULL, source TEXT NOT NULL,
    action TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, scope TEXT NOT NULL, namespace TEXT NOT NULL,
    key TEXT, tags TEXT NOT NULL, content_by TEXT NOT NULL, level TEXT NOT NULL, imported_by TEXT
);
CREATE INDEX IF NOT EXISTS memory_revisions ON memory_history (entry, rev);
CREATE TABLE IF NOT EXISTS memory_state (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    title, body, tags, namespace, content='memory_entries', content_rowid='pk', tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS memory_fts_insert AFTER INSERT ON memory_entries BEGIN
    INSERT INTO memory_fts (rowid, title, body, tags, namespace)
        VALUES (new.pk, new.title, new.body, new.tags, new.namespace);
END;
CREATE TRIGGER IF NOT EXISTS memory_fts_update AFTER UPDATE OF title, body, tags, namespace ON memory_entries BEGIN
    INSERT INTO memory_fts (memory_fts, rowid, title, body, tags, namespace)
        VALUES ('delete', old.pk, old.title, old.body, old.tags, old.namespace);
    INSERT INTO memory_fts (rowid, title, body, tags, namespace)
        VALUES (new.pk, new.title, new.body, new.tags, new.namespace);
END;
";

/// Where a synced entry came from. `hash` is its content at the last sync; empty after a deletion by sync.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    pub agent: String,
    pub source: String,
    pub key: String,
    pub scope: String,
    pub hash: String,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub scope: String,
    pub namespace: String,
    pub key: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub source: String,
    pub created_by: String,
    pub content_by: String,
    /// Lowest trust among the writers of the present text.
    pub level: Trust,
    pub imported_by: Option<String>,
    /// Client id of the credential that wrote the present text.
    pub writer: String,
    pub origin: Option<Origin>,
    pub deleted_by: Option<String>,
    pub deleted_at: Option<f64>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// One row of the history: the entry as it was after `action`.
#[derive(Debug, Clone)]
pub struct Revision {
    pub rev: i64,
    pub at: f64,
    pub source: String,
    pub action: String,
    pub title: String,
    pub body: String,
    pub scope: String,
    pub namespace: String,
    pub key: Option<String>,
    pub tags: Vec<String>,
    pub content_by: String,
    pub level: Trust,
    pub imported_by: Option<String>,
}

/// How far the trust reaches down; used to combine several writers.
fn depth(trust: Trust) -> u8 {
    match trust {
        Trust::Owner => 0,
        Trust::OwnerAgent => 1,
        Trust::Known => 2,
        Trust::Agent => 3,
        Trust::External => 4,
    }
}

/// `content_trust`: what an agent wrote is agent text, whatever rights that agent has.
pub fn content_trust(level: Trust) -> &'static str {
    match level {
        Trust::OwnerAgent => Trust::Agent.as_str(),
        level => level.as_str(),
    }
}

/// Equal for texts that differ only in case and spacing.
pub fn content_hash(body: &str) -> String {
    util::sha256_hex(body.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
}

pub fn clean_tags(tags: &[String]) -> Vec<String> {
    let clean = |t: &String| t.to_lowercase().replace(',', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: Vec<String> = tags.iter().map(clean).filter(|t| !t.is_empty()).collect();
    out.sort();
    out.dedup();
    out
}

fn split_tags(text: String) -> Vec<String> {
    text.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()
}

pub fn check_body(body: &str) -> Result<()> {
    if body.chars().count() > MAX_BODY {
        return Err(Error::invalid(format!(
            "body is longer than {MAX_BODY} characters; split it into several entries"
        )));
    }
    Ok(())
}

pub fn new_id() -> String {
    let ms = (util::now() * 1000.0) as i64;
    format!("mem_{ms:013}{}", hex::encode(util::random_bytes::<4>()))
}

pub fn path_of(scope: &str, namespace: &str, name: &str) -> String {
    match Scope::parse(scope) {
        Ok(scope) => Place::File { scope, namespace: namespace.into(), name: name.into() }.to_string(),
        Err(_) => String::new(),
    }
}

/// Memory envelope. Owner text gets the header line only.
pub fn envelope(level: Trust, header: &str, body: &str) -> String {
    if level == Trust::Owner { format!("{header}\n{body}") } else { text::wrap(header, body) }
}

fn header(path: &str, content_by: &str, imported_by: Option<&str>, at: f64, level: Trust) -> String {
    let by = match imported_by {
        Some(who) => format!("imported by {}", text::field(who)),
        None => format!("written by {}", text::field(content_by)),
    };
    format!("[crabwire memory {path}, {by}, updated {}, trust {}]", util::iso(at), content_trust(level))
}

/// Removes our own envelope from text an agent pasted back.
pub fn strip_envelope(pasted: &str) -> &str {
    let trimmed = pasted.trim_start();
    match trimmed.split_once('\n') {
        Some((head, rest)) if head.starts_with("[crabwire memory ") && head.trim_end().ends_with(']') => {
            if rest.starts_with(text::OPEN) { text::unframe(trimmed) } else { rest }
        }
        _ => pasted,
    }
}

impl Entry {
    pub fn new(who: &Caller, scope: &Scope, namespace: &str, key: Option<&str>, title: &str, body: &str) -> Self {
        let now = util::now();
        Self {
            id: new_id(),
            scope: scope.to_string(),
            namespace: namespace.into(),
            key: key.map(str::to_string),
            title: title.into(),
            body: body.into(),
            tags: vec![],
            source: who.agent.clone(),
            created_by: who.agent.clone(),
            content_by: who.agent.clone(),
            level: who.trust,
            imported_by: None,
            writer: who.client_id.clone(),
            origin: None,
            deleted_by: None,
            deleted_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Replaces the text. What remains of the old text keeps its trust, so `keeps_old` can only lower it.
    pub fn set_body(&mut self, who: &Caller, body: String, keeps_old: bool) {
        if !keeps_old || depth(who.trust) > depth(self.level) {
            self.level = who.trust;
        }
        self.body = body;
        self.source = who.agent.clone();
        self.content_by = who.agent.clone();
        self.imported_by = None;
        self.writer = who.client_id.clone();
    }

    pub fn path(&self) -> String {
        path_of(&self.scope, &self.namespace, self.key.as_deref().unwrap_or(&self.id))
    }

    pub fn header(&self) -> String {
        header(&self.path(), &self.content_by, self.imported_by.as_deref(), self.updated_at, self.level)
    }

    pub fn framed(&self, text: &str) -> String {
        envelope(self.level, &self.header(), text)
    }

    /// Every public field; no body.
    pub fn json(&self) -> Value {
        json!({
            "id": self.id, "scope": self.scope, "namespace": self.namespace, "key": self.key, "title": self.title,
            "tags": self.tags, "source": self.source, "path": self.path(), "created_by": self.created_by,
            "content_by": self.content_by, "content_trust": content_trust(self.level),
            "sync_source": self.origin.as_ref().map(|o| &o.source),
            "deleted_by": self.deleted_by, "deleted_at": self.deleted_at.map(util::iso),
            "created_at": util::iso(self.created_at), "updated_at": util::iso(self.updated_at),
        })
    }

    pub fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let origin = match r.get::<_, Option<String>>("sync_key")? {
            Some(key) => Some(Origin {
                key,
                agent: r.get("sync_agent")?,
                source: r.get("sync_source")?,
                scope: r.get("sync_scope")?,
                hash: r.get("sync_hash")?,
            }),
            None => None,
        };
        Ok(Self {
            id: r.get("id")?,
            scope: r.get("scope")?,
            namespace: r.get("namespace")?,
            key: r.get("key")?,
            title: r.get("title")?,
            body: r.get("body")?,
            tags: split_tags(r.get("tags")?),
            source: r.get("source")?,
            created_by: r.get("created_by")?,
            content_by: r.get("content_by")?,
            level: Trust::parse(&r.get::<_, String>("level")?),
            imported_by: r.get("imported_by")?,
            writer: r.get("writer")?,
            origin,
            deleted_by: r.get("deleted_by")?,
            deleted_at: r.get("deleted_at")?,
            created_at: r.get("created_at")?,
            updated_at: r.get("updated_at")?,
        })
    }

    /// Inserts or updates the row and adds a revision. Fails with a conflict when the slot belongs to another entry.
    pub fn save(&self, c: &Connection, action: &str, source: &str) -> Result<i64> {
        if self.deleted_at.is_none()
            && let Some(key) = &self.key
            && by_slot(c, &self.scope, &self.namespace, key)?.is_some_and(|other| other.id != self.id)
        {
            return Err(Error::conflict(format!("{} is taken by another entry; use another key", self.path())));
        }
        let o = self.origin.as_ref();
        c.prepare_cached(
            "INSERT INTO memory_entries (id, scope, namespace, key, title, body, tags, source, created_by, content_by,
                level, imported_by, writer, content_hash, sync_source, sync_key, sync_scope, sync_agent, sync_hash,
                deleted_by, deleted_at, created_at, updated_at)
             VALUES (:id, :scope, :namespace, :key, :title, :body, :tags, :source, :created_by, :content_by,
                :level, :imported_by, :writer, :content_hash, :sync_source, :sync_key, :sync_scope, :sync_agent,
                :sync_hash, :deleted_by, :deleted_at, :created_at, :updated_at)
             ON CONFLICT (id) DO UPDATE SET scope=excluded.scope, namespace=excluded.namespace, key=excluded.key,
                title=excluded.title, body=excluded.body, tags=excluded.tags, source=excluded.source,
                content_by=excluded.content_by, level=excluded.level, imported_by=excluded.imported_by,
                writer=excluded.writer, content_hash=excluded.content_hash, sync_source=excluded.sync_source,
                sync_key=excluded.sync_key, sync_scope=excluded.sync_scope, sync_agent=excluded.sync_agent,
                sync_hash=excluded.sync_hash, deleted_by=excluded.deleted_by, deleted_at=excluded.deleted_at,
                updated_at=excluded.updated_at",
        )?
        .execute(named_params! {
            ":id": self.id, ":scope": self.scope, ":namespace": self.namespace, ":key": self.key,
            ":title": self.title, ":body": self.body, ":tags": self.tags.join(","), ":source": self.source,
            ":created_by": self.created_by, ":content_by": self.content_by, ":level": self.level.as_str(),
            ":imported_by": self.imported_by, ":writer": self.writer, ":content_hash": content_hash(&self.body),
            ":sync_source": o.map(|o| &o.source), ":sync_key": o.map(|o| &o.key), ":sync_scope": o.map(|o| &o.scope),
            ":sync_agent": o.map(|o| &o.agent), ":sync_hash": o.map(|o| &o.hash), ":deleted_by": self.deleted_by,
            ":deleted_at": self.deleted_at, ":created_at": self.created_at, ":updated_at": self.updated_at,
        })?;
        self.revision(action, source).insert(c, &self.id)
    }

    /// The present state as a history row, dated now.
    pub fn revision(&self, action: &str, source: &str) -> Revision {
        Revision {
            rev: 0,
            at: util::now(),
            source: source.into(),
            action: action.into(),
            title: self.title.clone(),
            body: self.body.clone(),
            scope: self.scope.clone(),
            namespace: self.namespace.clone(),
            key: self.key.clone(),
            tags: self.tags.clone(),
            content_by: self.content_by.clone(),
            level: self.level,
            imported_by: self.imported_by.clone(),
        }
    }
}

impl Revision {
    /// Text of this revision under the entry's present path.
    pub fn framed(&self, path: &str, text: &str) -> String {
        let header = header(path, &self.content_by, self.imported_by.as_deref(), self.at, self.level);
        envelope(self.level, &header, text)
    }

    pub fn brief(&self) -> Value {
        json!({"rev": self.rev, "at": util::iso(self.at), "source": self.source, "action": self.action})
    }

    pub fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            rev: r.get("rev")?,
            at: r.get("at")?,
            source: r.get("source")?,
            action: r.get("action")?,
            title: r.get("title")?,
            body: r.get("body")?,
            scope: r.get("scope")?,
            namespace: r.get("namespace")?,
            key: r.get("key")?,
            tags: split_tags(r.get("tags")?),
            content_by: r.get("content_by")?,
            level: Trust::parse(&r.get::<_, String>("level")?),
            imported_by: r.get("imported_by")?,
        })
    }

    pub fn insert(&self, c: &Connection, entry: &str) -> Result<i64> {
        c.prepare_cached(
            "INSERT INTO memory_history (entry, at, source, action, title, body, scope, namespace, key, tags,
                content_by, level, imported_by) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        )?
        .execute(params![
            entry,
            self.at,
            self.source,
            self.action,
            self.title,
            self.body,
            self.scope,
            self.namespace,
            self.key,
            self.tags.join(","),
            self.content_by,
            self.level.as_str(),
            self.imported_by
        ])?;
        Ok(c.last_insert_rowid())
    }
}

/// Live or deleted.
pub fn by_id(c: &Connection, id: &str) -> Result<Option<Entry>> {
    Ok(c.query_row("SELECT * FROM memory_entries WHERE id=?1", [id], Entry::from_row).optional()?)
}

/// The live entry with this key.
pub fn by_slot(c: &Connection, scope: &str, namespace: &str, key: &str) -> Result<Option<Entry>> {
    Ok(c.query_row(
        "SELECT * FROM memory_entries WHERE scope=?1 AND namespace=?2 AND key=?3 AND deleted_at IS NULL",
        [scope, namespace, key],
        Entry::from_row,
    )
    .optional()?)
}

/// The entry a path names. With `deleted`, the one deleted last when no live entry is there.
pub fn by_name(c: &Connection, scope: &str, namespace: &str, name: &str, deleted: bool) -> Result<Option<Entry>> {
    Ok(c.query_row(
        "SELECT * FROM memory_entries WHERE scope=?1 AND namespace=?2 AND (key=?3 OR (key IS NULL AND id=?3))
             AND (deleted_at IS NULL OR ?4) ORDER BY deleted_at IS NOT NULL, deleted_at DESC LIMIT 1",
        params![scope, namespace, name, deleted],
        Entry::from_row,
    )
    .optional()?)
}

pub fn by_content(c: &Connection, scope: &str, body: &str) -> Result<Option<Entry>> {
    Ok(c.query_row(
        "SELECT * FROM memory_entries WHERE scope=?1 AND content_hash=?2 AND deleted_at IS NULL ORDER BY pk LIMIT 1",
        params![scope, content_hash(body)],
        Entry::from_row,
    )
    .optional()?)
}

/// Newest first.
pub fn revisions(c: &Connection, entry: &str, limit: i64) -> Result<Vec<Revision>> {
    let mut q = c.prepare_cached("SELECT * FROM memory_history WHERE entry=?1 ORDER BY rev DESC LIMIT ?2")?;
    let rows = q.query_map(params![entry, limit], Revision::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get_state(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM memory_state WHERE name=?1", [name], |r| r.get(0)).optional()?)
}

pub fn set_state(c: &Connection, name: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO memory_state VALUES (?1,?2) ON CONFLICT (name) DO UPDATE SET value=excluded.value",
        [name, value],
    )?;
    Ok(())
}
