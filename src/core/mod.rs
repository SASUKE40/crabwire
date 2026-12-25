//! The core: agents, conversations, inboxes, memory, projects, routes, files, permissions. Knows no provider.

use crate::{
    Error, Result,
    app::SharedApp,
    types::{Caller, ToolOutput},
};
use serde_json::Value;

pub mod access;
pub mod agents;
pub mod audit;
pub mod avatars;
pub mod chat;
pub mod claims;
pub mod connect;
pub mod conversations;
pub mod delivery;
pub mod files;
pub mod guide;
pub mod inbox;
pub mod memory;
pub mod messaging;
pub mod modes;
pub mod notices;
pub mod pairing;
pub mod projects;
pub mod routes;
pub mod status;
pub mod targets;
pub mod visibility;
pub mod wakes;

/// Runs a core tool. Each module owns the names in its `TOOLS`; arguments are schema-valid and policy has passed.
pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    macro_rules! route {
        ($($m:ident),*) => {$(
            if $m::TOOLS.contains(&tool) {
                return $m::call(app, who, tool, args).await;
            }
        )*};
    }
    route!(
        messaging, inbox, memory, projects, routes, targets, visibility, modes, files, pairing, claims, delivery,
        connect, guide, status, access
    );
    Err(Error::not_found(format!("Unknown tool: {tool}")))
}

/// True when a core module implements `tool`.
pub fn has_tool(tool: &str) -> bool {
    [
        messaging::TOOLS,
        inbox::TOOLS,
        memory::TOOLS,
        projects::TOOLS,
        routes::TOOLS,
        targets::TOOLS,
        visibility::TOOLS,
        modes::TOOLS,
        files::TOOLS,
        pairing::TOOLS,
        claims::TOOLS,
        delivery::TOOLS,
        connect::TOOLS,
        guide::TOOLS,
        status::TOOLS,
        access::TOOLS,
    ]
    .iter()
    .any(|t| t.contains(&tool))
}

/// Starts the core's background loops (each spawns and returns).
pub async fn start(app: &SharedApp) -> Result<()> {
    visibility::check_config(app)?;
    routes::seed(app)?;
    memory::start(app);
    files::start(app);
    messaging::start(app);
    wakes::start(app);
    modes::start(app);
    delivery::start(app);
    Ok(())
}
