//! The MCP server as a block. The transport itself is in `crate::mcp`.

use super::{Block, Level, Manifest};
use crate::{Result, app::SharedApp, config::BlockCfg};
use serde_json::{Value, json};
use std::sync::Arc;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub struct McpBlock {
    cfg: BlockCfg,
}

pub fn build(_app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    Ok(Arc::new(McpBlock { cfg }))
}

#[async_trait::async_trait]
impl Block for McpBlock {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }
    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "MCP".into(),
            kind: "source",
            level: Level { out: None, in_: Some("mcp") },
            ..Default::default()
        }
    }
    fn health(&self, _app: &SharedApp, _owner: bool) -> Value {
        json!({
            "online": true, "configured": true, "next_step": null, "problems": [],
            "manual_steps": ["Hosted agents are added by hand: enter the MCP address in the settings of the app."],
        })
    }
}
