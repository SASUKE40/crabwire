//! Sealed credentials and the one-time links the owner enters them through (docs/spec/20-http-auth.md section 8).

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["secrets_get"];

/// Input rule for one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Token,
    Id,
    Url,
    PrivateUrl,
    Pem,
    Json,
    WebhookSecret,
    WebhookKey,
    Approval,
    Reveal,
}

#[derive(Debug, Clone)]
pub struct Field {
    /// Credential name, `[A-Za-z_][A-Za-z0-9_]{0,127}`.
    pub name: String,
    pub label: String,
    pub kind: Kind,
}

/// What happens after the owner saves: `then` names a handler in `completed`, `data` is passed to it.
#[derive(Debug, Clone, Default)]
pub struct Then {
    /// Block name or core module that finishes the claim; empty for none.
    pub owner: String,
    pub data: Value,
}

/// Creates a link. Returns `(url, expires_at)`. Older links for the same names are resolved when one is saved.
pub fn create_link(_app: &SharedApp, _title: &str, _fields: Vec<Field>, _then: Then) -> Result<(String, f64)> {
    Err(todo("claims::create_link"))
}
pub fn close_links(_app: &SharedApp, _name: &str) -> Result<()> {
    Ok(())
}
/// Stored value, else the environment variable of the same name. Reserved names never resolve here.
pub fn secret(app: &SharedApp, name: &str) -> Option<String> {
    app.cfg.env(name).map(str::to_string)
}
/// Internal lookup that also reads reserved names (`SWB_INTERNAL_...`).
pub fn internal_secret(app: &SharedApp, name: &str) -> Option<String> {
    secret(app, name)
}
pub fn store_secret(_app: &SharedApp, _name: &str, _value: &str) -> Result<()> {
    Err(todo("claims::store_secret"))
}
pub fn delete_secret(_app: &SharedApp, _name: &str) -> Result<bool> {
    Ok(false)
}
/// True when the value came from a claim rather than the environment.
pub fn is_stored(_app: &SharedApp, _name: &str) -> bool {
    false
}
/// Puts a named secret where only `agent` can read it, through `secrets_get`.
pub fn deliver_to_agent(_app: &SharedApp, _agent: &str, _name: &str, _value: &str) -> Result<()> {
    Err(todo("claims::deliver_to_agent"))
}
/// `/claim/{code}` pages and JSON.
pub fn routes() -> axum::Router<SharedApp> {
    axum::Router::new()
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
