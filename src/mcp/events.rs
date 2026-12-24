//! MCP events extension (docs/spec/11-mcp.md).

use crate::{Error, Result, app::SharedApp, types::Caller};
use serde_json::Value;

pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

/// Handles a JSON-RPC method of this extension, or returns `None` when the method is not one of its own.
pub async fn method(
    _app: &SharedApp,
    _who: &Caller,
    _session: Option<&str>,
    _method: &str,
    _params: &Value,
) -> Option<Result<Value>> {
    None
}
/// Capability members for the `initialize` result.
pub fn capabilities(_app: &SharedApp) -> Value {
    Value::Null
}

#[allow(dead_code)]
fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
