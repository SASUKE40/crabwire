//! Routes: which target `send` uses for an agent and project.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["routes_list", "routes_set", "routes_remove", "routes_resolve"];

#[derive(Debug, Clone, Default)]
pub struct Resolved {
    /// Route row as JSON, when one matched.
    pub route: Option<Value>,
    /// Address, e.g. `agent:codex` or `capy:captain:cap_12`.
    pub to: Option<String>,
    pub checked: Vec<String>,
}

/// Writes routes from config into empty slots, once.
pub fn seed(_app: &SharedApp) -> Result<()> {
    Ok(())
}
pub fn resolve(
    _app: &SharedApp,
    _agent: Option<&str>,
    _project: Option<&str>,
    _block: Option<&str>,
) -> Result<Resolved> {
    Ok(Resolved::default())
}
pub fn set(_app: &SharedApp, _who: &Caller, _args: Value) -> Result<Value> {
    Err(todo("routes::set"))
}
pub fn list(_app: &SharedApp) -> Result<Vec<Value>> {
    Ok(vec![])
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
