//! Tool definitions (`tools.json`): names, descriptions, annotations, input schemas; argument validation.

use crate::{Result, app::SharedApp, blocks::Block, types::Caller};
use serde_json::Value;
use std::sync::Arc;

/// `tools/list` entries for this caller, in a stable order.
pub fn list(_app: &SharedApp, _who: &Caller) -> Vec<Value> {
    vec![]
}
/// Checks arguments against the tool's input schema. Unknown extra members are ignored.
pub fn validate(_app: &SharedApp, _tool: &str, _args: &Value) -> Result<()> {
    Ok(())
}
/// The enabled block that lists `tool` in its manifest.
pub fn block_for<'a>(app: &'a SharedApp, tool: &str) -> Option<&'a Arc<dyn Block>> {
    app.blocks().values().find(|b| b.manifest().tools.iter().any(|t| t == tool))
}
