//! `memory_sync`: copies of what a client keeps in its own memory.

use super::{
    entry::{self, Entry, MAX_TITLE, Origin},
    files::title_of,
    grants::check_write,
    place::{Scope, check_key, check_namespace, stem},
    write::{done, target_scope},
};
use crate::{Error, Result, app::SharedApp, types::*, util};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const MAX_ITEMS: usize = 50;
const MAX_SOURCE_KEY: usize = 512;
const SOURCES: &[&str] = &[
    "claude-memory",
    "chatgpt-memory",
    "grok-memory",
    "gemini-memory",
    "muse-memory",
    "claude-code-auto-memory",
    "claude-md",
    "agents-md",
    "codex-memory",
    "capy-drive",
    "other",
];

#[derive(Debug, Deserialize)]
struct SyncArgs {
    source: String,
    items: Vec<Value>,
    project: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Item {
    source_key: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    scope: Option<String>,
    namespace: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(default)]
    deleted: bool,
}

/// One copied text, checked and ready to store.
struct Copy<'a> {
    source: &'a str,
    source_key: &'a str,
    scope: Scope,
    namespace: String,
    title: String,
    body: &'a str,
    tags: Vec<String>,
}

pub fn sync(app: &SharedApp, who: &Caller, a: Value) -> Result<Value> {
    if !super::sync_enabled(app)? {
        return Err(Error::forbidden(
            "Memory sync is off on this instance. The owner can turn it on with memory_settings(sync=true).",
        ));
    }
    let a: SyncArgs = args(a)?;
    if !SOURCES.contains(&a.source.as_str()) {
        return Err(Error::invalid(format!("unknown source '{}'; use one of {}", a.source, SOURCES.join(", "))));
    }
    if a.items.len() > MAX_ITEMS {
        return Err(Error::invalid(format!("at most {MAX_ITEMS} items per call; send the rest in further calls")));
    }
    let (mut out, mut counts) = (vec![], Map::new());
    for raw in &a.items {
        let row = match sync_item(app, who, &a, raw) {
            Ok(row) => row,
            Err(e) if e.status >= 500 => return Err(e),
            Err(e) => json!({"source_key": raw["source_key"], "action": "skipped", "reason": e.message}),
        };
        let action = row["action"].as_str().unwrap_or_default();
        let n = counts.get(action).and_then(Value::as_u64).unwrap_or(0);
        counts.insert(action.into(), (n + 1).into());
        out.push(row);
    }
    done(app, who, "memory_sync", a.source);
    Ok(json!({"items": out, "counts": counts}))
}

fn sync_item(app: &SharedApp, who: &Caller, a: &SyncArgs, raw: &Value) -> Result<Value> {
    let item: Item = args(raw.clone())?;
    if item.source_key.trim().is_empty() || item.source_key.chars().count() > MAX_SOURCE_KEY {
        return Err(Error::invalid(format!("source_key must have 1 to {MAX_SOURCE_KEY} characters")));
    }
    let scope = match (item.scope.as_ref().or(a.scope.as_ref()), &a.project) {
        (Some(scope), project) => {
            let project = if item.scope.is_some() { None } else { project.as_deref() };
            target_scope(scope, project)?
        }
        (None, Some(project)) => Scope::project(project)?,
        (None, None) => Scope::Agent(who.agent.clone()),
    };
    if scope == Scope::General {
        return Err(Error::invalid("general takes no synced entries; use memory_write with confirm_general=true"));
    }
    check_write(app, who, &scope)?;
    let namespace = item.namespace.unwrap_or_else(|| format!("synced/{}", a.source));
    check_namespace(&namespace)?;
    entry::check_body(&item.body)?;
    let title = Some(item.title.trim()).filter(|t| !t.is_empty()).map(|t| util::clip(t, MAX_TITLE));
    let copy = Copy {
        source: &a.source,
        source_key: &item.source_key,
        scope,
        namespace,
        title: title.or_else(|| title_of(&item.body)).unwrap_or_else(|| util::clip(&item.source_key, MAX_TITLE)),
        body: &item.body,
        tags: entry::clean_tags(&item.tags.unwrap_or_default()),
    };
    app.store.tx(|tx| match copy.earlier(tx, who)? {
        // Its new place may be closed to this caller, so nothing about it is told.
        Some(e) if e.scope != copy.scope.to_string() => Ok(json!({
            "source_key": item.source_key, "action": "conflict",
            "reason": "the entry was moved in crabwire since the last sync, so it was left as it is",
        })),
        Some(e) if item.deleted => copy.remove(tx, who, e),
        Some(e) => copy.update(tx, who, e),
        None if item.deleted => Err(Error::invalid("there is no saved copy to delete")),
        None => copy.create(tx, who),
    })
}

fn state_hash(title: &str, body: &str, tags: &[String]) -> String {
    util::sha256_hex(json!([title, body, tags]).to_string())
}

/// Hash of what the entry holds now, comparable with `Origin::hash`.
fn present(e: &Entry) -> String {
    state_hash(&e.title, &e.body, &e.tags)
}

fn outcome(source_key: &str, e: &Entry, action: &str) -> Value {
    json!({"source_key": source_key, "id": e.id, "path": e.path(), "action": action})
}

fn conflict(source_key: &str, e: &Entry) -> Value {
    let mut row = outcome(source_key, e, "conflict");
    row["reason"] = "the entry was changed in crabwire since the last sync, so it was left as it is".into();
    row
}

impl Copy<'_> {
    fn hash(&self) -> String {
        state_hash(&self.title, self.body, &self.tags)
    }

    fn earlier(&self, c: &Connection, who: &Caller) -> Result<Option<Entry>> {
        Ok(c.query_row(
            "SELECT * FROM memory_entries WHERE sync_agent=?1 AND sync_source=?2 AND sync_key=?3 AND sync_scope=?4",
            [&who.agent, self.source, self.source_key, &self.scope.to_string()],
            Entry::from_row,
        )
        .optional()?)
    }

    /// Puts this copy into the entry and saves it.
    fn save(&self, tx: &Connection, who: &Caller, e: &mut Entry, action: &str) -> Result<()> {
        e.set_body(who, self.body.into(), false);
        e.content_by = format!("{}/{}", who.agent, self.source);
        e.title = self.title.clone();
        e.tags = self.tags.clone();
        e.updated_at = util::now();
        e.origin = Some(Origin {
            agent: who.agent.clone(),
            source: self.source.into(),
            key: self.source_key.into(),
            scope: self.scope.to_string(),
            hash: self.hash(),
        });
        e.save(tx, action, &who.agent)?;
        Ok(())
    }

    fn create(&self, tx: &Connection, who: &Caller) -> Result<Value> {
        if self.body.trim().is_empty() {
            return Err(Error::invalid("body is empty"));
        }
        let row = |action: &str, e: &Entry| json!({"source_key": self.source_key, "action": action, "id": e.id, "path": e.path()});
        if let Some(found) = entry::by_content(tx, &self.scope.to_string(), self.body)? {
            return Ok(row("duplicate", &found));
        }
        let key = self.free_key(tx)?;
        let mut e = Entry::new(who, &self.scope, &self.namespace, Some(&key), &self.title, self.body);
        self.save(tx, who, &mut e, "create")?;
        Ok(row("created", &e))
    }

    /// A readable key made from the source key; a hash is added when that is not usable or taken.
    fn free_key(&self, c: &Connection) -> Result<String> {
        let lower = self.source_key.to_lowercase();
        let name = stem(&lower).unwrap_or(&lower);
        let mapped: String =
            name.chars().map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '-' }).collect();
        let mut key: String = mapped.trim_start_matches(['-', '_', '.']).chars().take(70).collect();
        let hash = &util::sha256_hex(self.source_key)[..8];
        if key.is_empty() {
            return Ok(hash.into());
        }
        let taken = entry::by_slot(c, &self.scope.to_string(), &self.namespace, &key)?.is_some();
        if taken || check_key(&key).is_err() {
            key = format!("{key}-{hash}");
        }
        Ok(key)
    }

    fn update(&self, tx: &Connection, who: &Caller, mut e: Entry) -> Result<Value> {
        if self.body.trim().is_empty() {
            return Err(Error::invalid("body is empty; pass deleted=true to remove the copy"));
        }
        let synced = e.origin.as_ref().map(|o| o.hash.clone()).unwrap_or_default();
        if e.deleted_at.is_some() {
            if !synced.is_empty() {
                return Err(Error::invalid("the entry was deleted in crabwire; restore it there first"));
            }
            e.deleted_at = None;
            e.deleted_by = None;
            self.save(tx, who, &mut e, "create")?;
            return Ok(outcome(self.source_key, &e, "created"));
        }
        let (new, now) = (self.hash(), present(&e));
        if new == synced {
            return Ok(outcome(self.source_key, &e, "unchanged"));
        }
        if new == now {
            tx.execute("UPDATE memory_entries SET sync_hash=?1 WHERE id=?2", [&new, &e.id])?;
            return Ok(outcome(self.source_key, &e, "unchanged"));
        }
        if now != synced {
            return Ok(conflict(self.source_key, &e));
        }
        self.save(tx, who, &mut e, "replace")?;
        Ok(outcome(self.source_key, &e, "updated"))
    }

    fn remove(&self, tx: &Connection, who: &Caller, mut e: Entry) -> Result<Value> {
        if e.deleted_at.is_some() {
            return Err(Error::invalid("the entry is already deleted"));
        }
        let edited = e.origin.as_ref().is_none_or(|o| o.hash != present(&e));
        if edited {
            return Ok(conflict(self.source_key, &e));
        }
        if let Some(origin) = &mut e.origin {
            origin.hash.clear();
        }
        e.deleted_at = Some(util::now());
        e.deleted_by = Some(who.agent.clone());
        e.save(tx, "delete", &who.agent)?;
        Ok(outcome(self.source_key, &e, "deleted"))
    }
}
