//! Local capabilities: what the server may ask this computer to do.

use crate::Result;
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

pub mod ade;
pub mod agents;
pub mod basic;
pub mod imessage;
pub mod sessions;

/// What a capability gets from the client.
#[derive(Clone)]
pub struct Ctx {
    /// Companion state directory.
    pub dir: PathBuf,
    /// This capability's saved settings.
    pub settings: Value,
    /// Events for the server: `(capability, event, data)`.
    pub emit: mpsc::Sender<(String, String, Value)>,
}

#[async_trait::async_trait]
pub trait Capability: Send + Sync {
    fn name(&self) -> &'static str;
    /// Manifest entry: `{title, description, actions: {...}, events: [...]}`; `None` when not usable here.
    async fn manifest(&self, ctx: &Ctx) -> Option<Value>;
    /// Background work while connected and granted.
    async fn run(&self, _ctx: Ctx) -> Result<()> {
        std::future::pending().await
    }
    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value>;
    /// `null` when healthy, else `{code, message}`.
    async fn health(&self, _ctx: &Ctx) -> Value {
        Value::Null
    }
}

pub fn all() -> Vec<Arc<dyn Capability>> {
    [basic::all(), sessions::all(), agents::all(), ade::all(), imessage::all()].concat()
}
