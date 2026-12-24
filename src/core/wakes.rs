//! Wake routines: leases, fire caps, retries and coalescing shared by blocks that start a run elsewhere.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

/// A routine that wakes an agent or serves a project.
#[derive(Debug, Clone)]
pub struct Routine {
    pub block: String,
    pub name: String,
    pub agent: String,
    pub project: Option<String>,
    pub primary: bool,
}

/// One wake to perform. The message is already in the mailbox of `routine.agent`.
#[derive(Debug, Clone)]
pub struct Wake {
    pub routine: Routine,
    pub handle: String,
    pub cursor: i64,
    pub subject: String,
    pub text: String,
    pub project: Option<String>,
    pub from: Value,
    pub trust: Trust,
}

/// Outcome of the block's own attempt.
#[derive(Debug, Clone)]
pub enum Fired {
    /// Extra result members, e.g. `session_url`.
    Ok(Value),
    /// Certainly not started. `retry_after` seconds when the provider asked for it.
    Failed { reason: String, retry_after: Option<f64>, permanent: bool },
    /// The provider may have started it; never retried automatically.
    Ambiguous { reason: String },
}

/// Implemented by routine blocks and registered from `Block::start` or `build`.
#[async_trait::async_trait]
pub trait Waker: Send + Sync {
    fn routines(&self, app: &SharedApp) -> Result<Vec<Routine>>;
    async fn fire(&self, app: &SharedApp, wake: &Wake) -> Fired;
}

pub fn register(_app: &SharedApp, _block: &str, _waker: std::sync::Arc<dyn Waker>) {}
/// The routine that serves this agent and project: the project's primary, else the general one.
pub fn routine_for(_app: &SharedApp, _agent: &str, _project: Option<&str>) -> Result<Option<Routine>> {
    Ok(None)
}
pub fn routine_named(_app: &SharedApp, _name: &str) -> Result<Option<Routine>> {
    Ok(None)
}
/// Takes the lease, applies caps, fires and records. Returns members for the send result: `fired`, `routine`,
/// `outcome`, `reason`, `note`, ...
pub async fn wake(_app: &SharedApp, _wake: Wake) -> Result<Value> {
    Err(todo("wakes::wake"))
}
/// Use of the fire caps by routine: `{<address>: {burst, daily, burst_used, daily_used, pending}}`.
pub fn fire_caps(_app: &SharedApp) -> Result<Value> {
    Ok(serde_json::json!({}))
}
/// Wake record for `message_trace` and stuck detection.
pub fn record_for(_app: &SharedApp, _handle: &str) -> Result<Option<Value>> {
    Ok(None)
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}

/// Moves this module's rows when an agent is renamed. Runs inside the caller's transaction.
pub fn rename_agent(_tx: &rusqlite::Transaction, _from: &str, _to: &str) -> Result<()> {
    Ok(())
}
