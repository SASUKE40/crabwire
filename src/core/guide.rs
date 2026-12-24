//! The instructions agents read: MCP server instructions, `swb_guide`, setup prompts and resources.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["swb_guide"];

/// `instructions` of the MCP `initialize` result.
pub fn instructions(_app: &SharedApp, _who: &Caller) -> String {
    String::new()
}
/// MCP prompts and resources (`setup-<what>`, `swb://setup/<what>`): `(name, title, markdown)`.
pub fn setup_guides(_app: &SharedApp) -> Vec<(String, String, String)> {
    vec![]
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
