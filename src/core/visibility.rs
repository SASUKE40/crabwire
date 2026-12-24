//! Private or shared: what people other than the owner can reach.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["visibility_list", "visibility_set"];

/// `"private"`, `"shared"` or a list of sender entries, for the first name with an explicit rule, else the default.
pub fn rule(_app: &SharedApp, _names: &[String]) -> Result<Value> {
    Ok("private".into())
}
/// True when the sender may reach the resource known under these names (`target:<slug>`, `channel:<space>/<id>`...).
pub fn allows(_app: &SharedApp, _sender: &Sender, _names: &[String]) -> Result<bool> {
    Ok(false)
}
/// Sets or, with `None`, removes a stored rule without the tool's checks (blocks manage their own channels).
pub fn put(_app: &SharedApp, _resource: &str, _value: Option<Value>) -> Result<()> {
    Ok(())
}
/// Stored overrides as `(resource, value)`.
pub fn overrides(_app: &SharedApp) -> Result<Vec<(String, Value)>> {
    Ok(vec![])
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
