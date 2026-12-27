//! Shared memory: entries with provenance and history, search, sync, archives, copies elsewhere, mirror.

use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, agents, audit},
    types::*,
};
use serde::Deserialize;
use serde_json::{Value, json};

mod archive;
pub mod cloud;
mod entry;
mod files;
mod grants;
mod mirror;
mod pack;
mod place;
mod read;
mod sync;

mod write;

pub use archive::MAX_ARCHIVE;
pub use files::rename_id as rename;
pub use mirror::write as export_files;
pub use pack::{field, save_handoff};
pub use read::{ConsoleQuery, EntryRef, console_entry, console_list, count, recent, writers};
pub use sync::sync;
pub use write::{delete, edit, move_to, promote, restore};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = entry::SCHEMA;

pub const TOOLS: &[&str] = &[
    "memory_write",
    "memory_search",
    "memory_read",
    "memory_list",
    "memory_delete",
    "memory_move",
    "memory_history",
    "memory_restore",
    "memory_sync",
    "context_pack",
];

#[derive(Default)]
pub struct State {
    /// Held during a copy to each cloud service.
    cloud: [tokio::sync::Mutex<()>; 2],
    /// The sign-in at a cloud service that the owner has started.
    flow: std::sync::Mutex<Option<cloud::Flow>>,
    /// Address of the server that plays every cloud service in tests.
    #[cfg(test)]
    fake_cloud: std::sync::Mutex<Option<String>>,
    /// Project rows that tests put before the project store.
    #[cfg(test)]
    projects: std::sync::Mutex<Vec<Value>>,
}

pub fn start(app: &SharedApp) {
    mirror::spawn(app, mirror::Mirror);
    for service in cloud::Service::ALL {
        mirror::spawn(app, cloud::Cloud(service));
    }
}

/// Moves every entry when a project or agent is renamed, from one scope (`project:old`) to another. Runs inside the
/// caller's transaction. Grants of paired keys belong to `core::pairing`, which moves them itself.
pub fn rename_scope(tx: &rusqlite::Transaction, from: &str, to: &str) -> Result<()> {
    let (from, to) = (place::Scope::parse(from)?, place::Scope::parse(to)?);
    let (old, new) = (from.to_string(), to.to_string());
    let mut q = tx.prepare("SELECT * FROM memory_entries WHERE scope=?1")?;
    let entries: Vec<entry::Entry> = q.query_map([&old], entry::Entry::from_row)?.collect::<rusqlite::Result<_>>()?;
    tx.execute("UPDATE memory_history SET scope=?1 WHERE scope=?2", [&new, &old])?;
    tx.execute("UPDATE memory_entries SET sync_scope=?1 WHERE sync_scope=?2", [&new, &old])?;
    for mut e in entries {
        e.scope = new.clone();
        if let Some(origin) = e.origin.as_mut().filter(|o| o.scope == old) {
            origin.scope = new.clone();
        }
        e.save(tx, "rename", "owner")?;
    }
    if let (place::Scope::Agent(from), place::Scope::Agent(to)) = (&from, &to) {
        tx.execute("UPDATE memory_entries SET sync_agent=?1 WHERE sync_agent=?2", [to, from])?;
        tx.execute("UPDATE OR REPLACE memory_state SET name='level:'||?1 WHERE name='level:'||?2", [to, from])?;
    }
    Ok(())
}

/// Deletes the entries of a scope, which the history keeps like any others. Runs inside the caller's transaction.
pub fn delete_scope(tx: &rusqlite::Transaction, scope: &str, by: &str) -> Result<usize> {
    let mut q = tx.prepare("SELECT * FROM memory_entries WHERE scope=?1 AND deleted_at IS NULL")?;
    let entries: Vec<entry::Entry> = q.query_map([scope], entry::Entry::from_row)?.collect::<rusqlite::Result<_>>()?;
    let count = entries.len();
    for mut e in entries {
        e.deleted_at = Some(crate::util::now());
        e.deleted_by = Some(by.to_string());
        e.save(tx, "delete", by)?;
    }
    Ok(count)
}

/// How much an agent reads and saves without being asked.
struct Levels {
    recall: String,
    save: String,
}

const RECALL: [&str; 3] = ["always", "proactive", "lazy"];
const SAVE: [&str; 3] = ["proactive", "on-request", "off"];

fn levels(app: &SharedApp, agent: &str) -> Levels {
    let stored = app.store.with(|c| entry::get_state(c, &format!("level:{agent}"))).unwrap_or_default();
    let stored: Value = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let pick = |name: &str| stored[name].as_str().unwrap_or("proactive").to_string();
    Levels { recall: pick("recall"), save: pick("save") }
}

/// `{agent, recall, save}` after an optional change. Only the owner may name another agent.
pub fn level(
    app: &SharedApp,
    who: &Caller,
    agent: Option<&str>,
    recall: Option<&str>,
    save: Option<&str>,
) -> Result<Value> {
    let agent = agent.map_or_else(|| who.agent.clone(), |a| a.trim().to_lowercase());
    if agent != who.agent && !who.owner {
        return Err(Error::forbidden("Only the owner can see or change the memory level of another agent."));
    }
    if agent != who.agent && !agents::valid_name(&agent) {
        return Err(Error::invalid("Check agent."));
    }
    let known = |value: Option<&str>, allowed: &[&str], name: &str| match value {
        Some(v) if !allowed.contains(&v) => Err(Error::invalid(format!("Check {name}."))),
        _ => Ok(()),
    };
    known(recall, &RECALL, "recall")?;
    known(save, &SAVE, "save")?;
    let mut now = levels(app, &agent);
    if recall.is_some() || save.is_some() {
        now.recall = recall.map_or(now.recall, str::to_string);
        now.save = save.map_or(now.save, str::to_string);
        let value = json!({"recall": now.recall, "save": now.save}).to_string();
        app.store.with(|c| entry::set_state(c, &format!("level:{agent}"), &value))?;
        write::done(app, who, "memory_level", agent.clone());
    }
    Ok(json!({"agent": agent, "recall": now.recall, "save": now.save}))
}

/// Whether agents may copy their own memory here: the stored choice, else config `memory.sync`.
pub fn sync_enabled(app: &SharedApp) -> Result<bool> {
    let stored = app.store.with(|c| entry::get_state(c, "sync"))?;
    Ok(stored.map_or_else(|| app.cfg.bool("memory.sync", true), |s| s == "true"))
}

pub fn settings(app: &SharedApp, who: &Caller, sync: Option<bool>) -> Result<Value> {
    access::require_owner(who)?;
    if let Some(sync) = sync {
        app.store.with(|c| entry::set_state(c, "sync", &sync.to_string()))?;
        write::done(app, who, "memory_settings", format!("sync={sync}"));
    }
    Ok(json!({"sync": sync_enabled(app)?}))
}

/// File name (`<YYYYMMDD>.zip`) and content of a complete archive.
pub async fn export(app: &SharedApp, who: &Caller) -> Result<(String, Vec<u8>)> {
    let (app, who) = (app.clone(), who.clone());
    let (name, bytes, _) = blocking(move || archive::export(&app, &who)).await?;
    Ok((name, bytes))
}

/// Imports the bytes of an archive and returns the counts.
pub async fn import(
    app: &SharedApp,
    who: &Caller,
    bytes: Vec<u8>,
    trust_owner: bool,
    overwrite: bool,
) -> Result<Value> {
    access::require_owner(who)?;
    let (app, who) = (app.clone(), who.clone());
    let options = archive::ImportOptions { trust_owner, overwrite };
    blocking(move || archive::import(&app, &who, &archive::read_zip(&bytes)?, &options, "memory_import")).await
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::internal(format!("memory task: {e}")))?
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    let out = dispatch(app, who, tool, args).await;
    if let Err(e) = &out
        && e.status == 403
    {
        let refusal = audit::Entry::by(who, "memory", "tool_refused").target(tool);
        audit::record(app, refusal.outcome("refused", e.message.clone()));
    }
    out
}

async fn dispatch(app: &SharedApp, who: &Caller, tool: &str, input: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct Move {
        id: String,
        to_scope: String,
    }
    #[derive(Deserialize)]
    struct History {
        limit: Option<i64>,
        #[serde(flatten)]
        target: EntryRef,
    }
    #[derive(Deserialize)]
    struct Restore {
        rev: i64,
        #[serde(flatten)]
        target: EntryRef,
    }

    Ok(match tool {
        "memory_write" => write::write(app, who, args(input)?)?.into(),
        "memory_search" => read::search(app, who, args(input)?)?.into(),
        "memory_read" => read::read(app, who, &args(input)?)?.into(),
        "memory_list" => read::list(app, who, args(input)?)?.into(),
        "memory_delete" => delete(app, who, &args(input)?)?.into(),
        "memory_move" => {
            let a: Move = args(input)?;
            move_to(app, who, &a.id, &a.to_scope)?.into()
        }
        "memory_history" => {
            let a: History = args(input)?;
            read::history(app, who, &a.target, a.limit.unwrap_or(20))?.into()
        }
        "memory_restore" => {
            let a: Restore = args(input)?;
            restore(app, who, &a.target, a.rev)?.into()
        }
        "memory_sync" => sync(app, who, input)?.into(),
        "context_pack" => pack::context_pack(app, who, args(input)?).await?.into(),
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    })
}

#[cfg(test)]
mod tests;
