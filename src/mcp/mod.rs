//! MCP server over Streamable HTTP: transport and sessions, tool registry, events and tasks extensions.

use crate::{
    Result,
    app::SharedApp,
    types::{Caller, ToolOutput},
};
use axum::Router;
use serde_json::Value;

pub mod events;
pub mod registry;
pub mod tasks;
pub mod transport;

#[derive(Default)]
pub struct State {
    pub transport: transport::State,
    pub events: events::State,
    pub tasks: tasks::State,
}

pub fn routes() -> Router<SharedApp> {
    transport::routes()
}

/// The single path by which any tool runs: schema validation, policy, dispatch to core or block, activity note.
/// The console and the CLI-facing server code use it too.
pub async fn call_tool(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    registry::validate(app, tool, &args)?;
    let who = &crate::core::access::admit(app, who, tool, &args)?;
    let out = if crate::core::has_tool(tool) {
        crate::core::call(app, who, tool, args).await?
    } else if let Some(block) = registry::block_for(app, tool) {
        block.call_tool(app, who, tool, args).await?
    } else {
        return Err(crate::Error::not_found(format!("Unknown tool: {tool}")));
    };
    crate::core::access::note_active(app, who);
    Ok(out)
}
