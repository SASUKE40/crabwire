//! Pairing codes, paired keys, agent-initiated pairing and renames.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["connect_code", "connect_list", "connect_revoke", "agent_rename"];

#[derive(Debug, Clone, Default)]
pub struct PairedKey {
    pub id: String,
    pub agent: String,
    pub project: Option<String>,
    pub client: Option<String>,
    /// Memory scopes.
    pub grants: Vec<String>,
}

/// Active key for a `swb_...` token; updates its last-used time at most once a minute.
pub fn lookup(_app: &SharedApp, _token: &str) -> Result<Option<PairedKey>> {
    Ok(None)
}
/// Agents with at least one active key.
pub fn agents(_app: &SharedApp) -> Result<Vec<String>> {
    Ok(vec![])
}
/// Creates a key directly (`deliver=true`, channel pairing). Returns the key id and the token.
pub fn issue(
    _app: &SharedApp,
    _agent: &str,
    _project: Option<&str>,
    _client: Option<&str>,
    _by: &str,
) -> Result<(String, String)> {
    Err(todo("pairing::issue"))
}
/// `POST /connect`, `/connect/register`, `/pairing/code`.
pub fn routes() -> axum::Router<SharedApp> {
    axum::Router::new()
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
