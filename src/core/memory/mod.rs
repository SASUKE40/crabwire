//! Shared memory: entries with provenance and history, file-style editing, search, sync, archives, Git backup, mirror.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &[
    "memory_write",
    "memory_search",
    "memory_read",
    "memory_list",
    "memory_delete",
    "memory_move",
    "memory_promote",
    "memory_view",
    "memory_create",
    "memory_str_replace",
    "memory_insert",
    "memory_rename",
    "memory_history",
    "memory_restore",
    "memory_summary",
    "memory_sync",
    "memory_settings",
    "memory_level",
    "memory_export",
    "memory_import",
    "memory_backup_status",
    "memory_backup_configure",
    "memory_backup_now",
    "memory_backup_restore",
    "context_pack",
];

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

/// The `memory` member of inbox, wait and message results. `new_items` lets proactive recall add a digest.
pub fn field(_app: &SharedApp, _who: &Caller, _project: Option<&str>, _new_items: bool) -> Value {
    serde_json::json!({"recall": "proactive", "save": "proactive"})
}
/// Saves a handoff per the agent's save level. Returns `memory_saved` when something was stored.
pub fn save_handoff(
    _app: &SharedApp,
    _who: &Caller,
    _handle: &str,
    _project: Option<&str>,
    _memory: Option<&str>,
    _fallback: &str,
) -> Result<Option<Value>> {
    Ok(None)
}
/// Moves every entry and grant when a project or agent is renamed. Runs inside the caller's transaction.
pub fn rename_scope(_tx: &rusqlite::Transaction, _from: &str, _to: &str) -> Result<()> {
    Ok(())
}
/// One entry as in `memory_sync`, for a companion device acting for `agent`.
pub fn sync(_app: &SharedApp, _who: &Caller, _args: Value) -> Result<Value> {
    Err(todo("memory::sync"))
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
