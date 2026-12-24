//! Server side of the companion protocol (docs/spec/32-agents-companion.md part A): pairing, device link, jobs.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

pub const SCHEMA: &str = "";
/// Tools other modules must dispatch here. The `local` block lists them in its manifest.
pub const TOOLS: &[&str] =
    &["companion_code", "companion_list", "companion_grant", "companion_invoke", "companion_revoke"];

#[derive(Default)]
pub struct State {}

pub fn routes() -> axum::Router<SharedApp> {
    axum::Router::new()
}
pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

/// A paired device.
#[derive(Debug, Clone, Default)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub agent: String,
    pub online: bool,
    pub grants: Vec<String>,
    /// As sent by the device.
    pub manifest: Value,
}

/// Caller for a device key (`swbd_...`).
pub fn authenticate(_app: &SharedApp, _token: &str) -> Result<Option<Caller>> {
    Ok(None)
}
pub fn devices(_app: &SharedApp) -> Result<Vec<Device>> {
    Ok(vec![])
}
/// Online device that has `capability` granted, preferring `device` when given.
pub fn find(_app: &SharedApp, _capability: &str, _device: Option<&str>) -> Result<Option<Device>> {
    Ok(None)
}
/// Runs an action on a device and waits for its result. No offline queue: a disconnected device fails at once.
pub async fn invoke(
    _app: &SharedApp,
    _device: &str,
    _capability: &str,
    _action: &str,
    _args: Value,
    _timeout_s: f64,
) -> Result<Value> {
    Err(todo("companion_server::invoke"))
}
/// An event a device emitted with `POST /companion/emit`.
#[derive(Debug, Clone)]
pub struct Emitted {
    pub device: Device,
    pub capability: String,
    pub event: String,
    pub data: Value,
}
/// Receives events of one capability; blocks register from `Block::start`. The value goes back to the device.
#[async_trait::async_trait]
pub trait Listener: Send + Sync {
    async fn event(&self, app: &SharedApp, event: Emitted) -> Result<Value>;
}
pub fn listen(_app: &SharedApp, _capability: &str, _listener: std::sync::Arc<dyn Listener>) {}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
