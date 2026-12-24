//! STUB: owned by an implementation agent.

use super::{Block, Manifest};
use crate::{Result, app::SharedApp, config::BlockCfg};
use std::sync::Arc;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub struct Webhook {
    cfg: BlockCfg,
}

pub fn build(_app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    Ok(Arc::new(Webhook { cfg }))
}

#[async_trait::async_trait]
impl Block for Webhook {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }
    fn manifest(&self) -> Manifest {
        Manifest { id: self.cfg.kind.clone(), title: "Webhooks".into(), kind: "both", ..Default::default() }
    }
}
