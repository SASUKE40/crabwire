//! Local capabilities: what the server may ask this computer to do.

use crate::{Error, Result};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::mpsc;

pub mod ade;
pub mod agents;
pub mod basic;
mod data;
pub mod imessage;
mod proc;
mod rpc;
pub mod sessions;
mod shared;

use sessions::hooks::HookBus;
pub use sessions::hooks::{HookEvent, Subscription, WakeLine};
pub use shared::Shared;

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

/// The connection as capabilities see it when an event needs an answer. Installed once with [`attach`];
/// without it events go to [`Ctx::emit`] and count as accepted.
#[async_trait::async_trait]
pub trait Host: Send + Sync {
    /// Posts an event and returns the server's answer. A refusal for good is an error with the server's own 4xx
    /// status; everything worth another attempt has another status.
    async fn emit(&self, capability: &str, kind: &str, payload: Value) -> Result<Value>;
}

/// The job behind one [`Capability::invoke_job`] call.
#[async_trait::async_trait]
pub trait Job: Send + Sync {
    /// Asks the server for a secret or an approval this job needs.
    async fn claim(&self, kind: &str) -> Result<Value>;
    async fn progress(&self, frame: Value) -> Result<()>;
}

/// For callers without a server behind them.
pub struct NoJob;

#[async_trait::async_trait]
impl Job for NoJob {
    async fn claim(&self, _kind: &str) -> Result<Value> {
        Err(fail("The companion could not ask the server for approval."))
    }
    async fn progress(&self, _frame: Value) -> Result<()> {
        Err(fail("The companion could not report progress."))
    }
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
    /// Like `invoke`, for a job that may claim or report progress. The client should always call this one.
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

/// Wakes, session reports and hook events of this process.
pub fn shared() -> &'static Arc<Shared> {
    static SHARED: std::sync::LazyLock<Arc<Shared>> = std::sync::LazyLock::new(Default::default);
    &SHARED
}

/// Installs the connection used for acknowledged events.
pub fn attach(host: Arc<dyn Host>) {
    shared().attach(host);
}

/// The wire form of a manifest: `{id, version, title, actions: [{name, description, schema}]}`.
pub fn declaration(id: &str, manifest: &Value) -> Value {
    let actions = manifest["actions"].as_object();
    let actions: Vec<Value> = actions
        .into_iter()
        .flatten()
        .map(|(name, a)| json!({"name": name, "description": a["description"], "schema": a["schema"]}))
        .collect();
    json!({"id": id, "version": manifest["version"], "title": manifest["title"], "actions": actions})
}

/// An expected failure: the sentence is safe to show to the server. Only status 500 needs hiding.
fn fail(message: impl Into<String>) -> Error {
    Error::new(422, "action_failed", message)
}

fn unknown_action() -> Error {
    fail("This companion action is unavailable.")
}

fn manifest(version: &str, title: &str, description: &str, actions: Value, events: &[String]) -> Value {
    json!({"version": version, "title": title, "description": description, "actions": actions, "events": events})
}

/// `{description, schema}` with a closed object schema; every listed property is required.
fn action(description: &str, properties: Value) -> Value {
    let required: Vec<&String> = properties.as_object().into_iter().flatten().map(|(k, _)| k).collect();
    json!({
        "description": description,
        "schema": {"type": "object", "required": required, "properties": properties, "additionalProperties": false},
    })
}

/// The argument object, holding exactly `keys`.
fn exact_args<'a>(args: &'a Value, keys: &[&str]) -> Result<&'a serde_json::Map<String, Value>> {
    let bad = || match keys {
        [] => fail("This action takes no arguments."),
        _ => fail(format!("This action takes exactly these arguments: {}.", keys.join(", "))),
    };
    let map = args.as_object().ok_or_else(bad)?;
    if map.len() == keys.len() && keys.iter().all(|k| map.contains_key(*k)) { Ok(map) } else { Err(bad()) }
}

#[cfg(test)]
mod testing;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ids_are_the_documented_ones() {
        let names: Vec<_> = all().iter().map(|c| c.name()).collect();
        assert_eq!(
            names,
            [
                "notify", "drop", "mcp", "webhook", "hooks", "herdr", "rex", "codex", "opencode", "dsh", "happy",
                "muse", "acp", "pi", "ade", "imessage"
            ]
        );
    }

    #[test]
    fn declarations_list_actions() {
        let m = manifest("1", "T", "D", json!({"go": action("Go.", json!({"x": {"type": "string"}}))}), &[]);
        assert_eq!(
            declaration("cap", &m),
            json!({"id": "cap", "version": "1", "title": "T", "actions": [{"name": "go", "description": "Go.",
                "schema": {"type": "object", "required": ["x"], "properties": {"x": {"type": "string"}},
                    "additionalProperties": false}}]})
        );
    }

    #[test]
    fn arguments_are_exact() {
        assert!(exact_args(&json!({"a": 1}), &["a"]).is_ok());
        assert!(exact_args(&json!({"a": 1, "b": 1}), &["a"]).is_err());
        assert!(exact_args(&json!(null), &[]).is_err());
    }
}
