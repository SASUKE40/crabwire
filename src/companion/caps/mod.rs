//! Local capabilities: what the server may ask this computer to do.

use crate::Result;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};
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

/// The connection as capabilities see it when an event needs an answer. Installed once with [`attach`].
#[async_trait::async_trait]
pub trait Host: Send + Sync {
    /// Posts an event and returns the server's answer; any refusal or transport failure is an error.
    async fn emit(&self, capability: &str, kind: &str, payload: Value) -> Result<Value>;
}

/// The job behind one [`Capability::invoke_job`] call.
#[async_trait::async_trait]
pub trait Job: Send + Sync {
    /// Asks the server for a secret or an approval this job needs.
    async fn claim(&self, kind: &str) -> Result<Value>;
    async fn progress(&self, frame: Value) -> Result<()>;
}

/// Installs the connection used for acknowledged events.
pub fn attach(host: Arc<dyn Host>) {
    static HOST: OnceLock<Arc<dyn Host>> = OnceLock::new();
    let _ = HOST.set(host);
}

/// One event line of the hook socket (section 10.3).
#[derive(Debug, Clone, Default)]
pub struct HookEvent {
    pub harness: String,
    pub session_id: String,
    pub hook_event_name: String,
    pub dir: String,
    pub name: String,
    pub notification_type: String,
    pub ade: String,
    pub pane_id: String,
    pub rex_block: String,
    pub text: Option<String>,
    pub conversation: Option<String>,
}

/// A line for a subscriber. Call [`WakeLine::written`] once it is on the socket; dropping it means it failed.
pub struct WakeLine {
    pub line: String,
}

impl WakeLine {
    pub fn written(self) {}
}

/// An open `wakes` connection. Its `lines` end when the companion closes it; dropping it ends the subscription.
pub struct Subscription {
    pub lines: mpsc::Receiver<WakeLine>,
}

/// Wakes, session reports and hook events of this process.
#[derive(Default)]
pub struct Shared;

impl Shared {
    /// Queues a hook event. An error means that the queue is full.
    pub fn hook_event(&self, _event: HookEvent) -> Result<()> {
        Ok(())
    }
    /// Queues a `memory.sync` payload.
    pub fn hook_memory(&self, _payload: Value) -> Result<()> {
        Ok(())
    }
    /// Raises or clears `hook_queue`; also for the connection limit of the socket.
    pub fn hook_overflow(&self, _failed: bool) {}
    /// Opens the only subscription of a session.
    pub fn hook_subscribe(self: &Arc<Self>, _harness: &str, _session: &str) -> Result<Subscription> {
        Ok(Subscription { lines: mpsc::channel(1).1 })
    }
}

pub fn shared() -> &'static Arc<Shared> {
    static SHARED: std::sync::LazyLock<Arc<Shared>> = std::sync::LazyLock::new(Default::default);
    &SHARED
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
    /// Like `invoke`, for a job that may claim or report progress. The client always calls this one.
    async fn invoke_job(&self, ctx: &Ctx, _job: &dyn Job, action: &str, args: Value) -> Result<Value> {
        self.invoke(ctx, action, args).await
    }
    /// One sentence saying what is missing. A capability can have both a manifest and a reason: it is then
    /// declared although it does not work yet.
    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        None
    }
}

pub fn all() -> Vec<Arc<dyn Capability>> {
    [basic::all(), sessions::all(), agents::all(), ade::all(), imessage::all()].concat()
}
