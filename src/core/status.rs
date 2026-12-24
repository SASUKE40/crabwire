//! Instance status: `/healthz` and `switchboard_status`.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["switchboard_status"];

/// Full status; members for the owner only are left out unless `owner`.
pub fn full(_app: &SharedApp, _owner: bool) -> Result<Value> {
    Ok(serde_json::json!({"status": "ok"}))
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
