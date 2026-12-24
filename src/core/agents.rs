//! Agent registry: presets, configured agents, agents that blocks bring, and agents known from credentials.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

#[derive(Debug, Clone, Default)]
pub struct AgentInfo {
    pub name: String,
    pub label: String,
    pub redirect_hosts: Vec<String>,
    pub cimd_hosts: Vec<String>,
    /// Exact URLs; `*` stands for one optional path segment.
    pub cimd_patterns: Vec<String>,
    /// Project link key, e.g. `claude_project`.
    pub link_key: Option<String>,
    /// `routine`, `coding-agent` or `captain`.
    pub guide_role: Option<String>,
}

/// `^[a-z0-9][a-z0-9-]{0,39}$` and not reserved.
pub fn valid_name(name: &str) -> bool {
    const RESERVED: &[&str] = &["slack", "local", "mailbox", "agent", "auto", "admin", "config", "core", "memory"];
    !name.is_empty()
        && name.len() <= 40
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !RESERVED.contains(&name)
}

pub fn registry(_app: &SharedApp) -> Vec<AgentInfo> {
    vec![]
}
/// Every agent that has a mailbox: registry, static keys, paired keys, OAuth clients. Sorted.
pub fn known(_app: &SharedApp) -> Result<Vec<String>> {
    Ok(vec![])
}
pub fn is_known(app: &SharedApp, name: &str) -> Result<bool> {
    Ok(known(app)?.iter().any(|n| n == name))
}
pub fn label(app: &SharedApp, name: &str) -> String {
    registry(app).into_iter().find(|a| a.name == name).map_or_else(|| name.to_string(), |a| a.label)
}
/// Stable agent name for an OAuth client (docs/spec/20-http-auth.md 5.9).
pub fn name_for_client(
    _app: &SharedApp,
    _client_id: &str,
    _client_name: Option<&str>,
    _redirect_uri: &str,
) -> Result<String> {
    Err(todo("name_for_client"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
