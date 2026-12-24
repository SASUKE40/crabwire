//! Outbound webhook signing keys (Ed25519 v1a), the delivery log behind `event_get`/`event_verify`, and signed POSTs.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["event_get", "event_verify", "webhook_keys"];

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

/// How a delivery is signed.
#[derive(Debug, Clone)]
pub enum Signing {
    /// Instance Ed25519 key.
    V1a,
    /// Shared `whsec_` secrets; more than one during rotation.
    V1(Vec<String>),
    Dual(Vec<String>),
}

/// Standard Webhooks headers for exactly these body bytes: `webhook-id`, `webhook-timestamp`, `webhook-signature`.
pub fn sign(
    _app: &SharedApp,
    _signing: &Signing,
    _id: &str,
    _timestamp: i64,
    _body: &[u8],
) -> Result<Vec<(String, String)>> {
    Err(todo("delivery::sign"))
}
/// Logs a body before it is sent, so its receiver can fetch it with `event_get`. `agent` may read it.
pub fn log(
    _app: &SharedApp,
    _webhook_id: &str,
    _kind: &str,
    _agent: Option<&str>,
    _trust: Trust,
    _body: &[u8],
) -> Result<()> {
    Ok(())
}
/// Whether an address passes the outbound URL rules of docs/spec/30 B.3.
pub fn check_url(url: &str, allow_private: bool) -> Result<url::Url> {
    if allow_private {
        url::Url::parse(url).map_err(|_| Error::invalid("not a valid URL"))
    } else {
        crate::net::check_public_url(url)
    }
}
/// `/.well-known/swb-webhook-keys`.
pub fn routes() -> axum::Router<SharedApp> {
    axum::Router::new()
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
