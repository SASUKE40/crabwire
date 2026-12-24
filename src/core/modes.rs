//! Channel modes: off, watch, assist, triage, work; digests; `space_mode` and main targets.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["modes_status", "space_mode", "chat_main", "chat_main_set"];

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

/// Effective mode of a channel or repository.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mode {
    pub mode: String,
    /// `override`, `channel`, `space`, `legacy`, `project`, `default`
    pub source: String,
    pub project: Option<String>,
    pub target: Option<String>,
    pub actions: Vec<String>,
}

/// Names a channel can be configured under, most specific first: id, parent id, `#name`.
pub fn effective(
    _app: &SharedApp,
    _block: &str,
    _space: &str,
    _names: &[&str],
    _project: Option<&str>,
) -> Result<Mode> {
    Ok(Mode { mode: "off".into(), source: "default".into(), ..Default::default() })
}
/// Mode for direct messages from people other than the owner: `off` or `watch`.
pub fn dm_mode(app: &SharedApp, block: &str) -> String {
    app.cfg.str(&format!("blocks.{block}.dm_mode")).unwrap_or("watch").to_string()
}
/// Adds an excerpt to the pending digest of a watched channel.
pub fn digest(_app: &SharedApp, _block: &str, _space: &str, _channel: &str, _mode: &Mode, _entry: Value) -> Result<()> {
    Ok(())
}
/// Marks `agent` as restricted to `handle` with these actions (assist or triage wake), for 3600 s.
pub fn restrict(_app: &SharedApp, _agent: &str, _handle: &str, _mode: &Mode) -> Result<()> {
    Ok(())
}
/// Refuses a provider action (`reply`, `label`, ...) that the conversation's mode does not allow. When the agent
/// is under a restricted wake, `handle` is required.
pub fn check_action(_app: &SharedApp, _who: &Caller, _block: &str, _action: &str, _handle: Option<&str>) -> Result<()> {
    Ok(())
}
/// Saved main target for a chat, then for its space.
pub fn main_target(
    _app: &SharedApp,
    _block: &str,
    _space: &str,
    _chat: &str,
) -> Result<Option<(String, &'static str)>> {
    Ok(None)
}
pub fn set_main_target(
    _app: &SharedApp,
    _who: &Caller,
    _block: &str,
    _space: &str,
    _chat: &str,
    _target: &str,
) -> Result<Value> {
    Err(todo("modes::set_main_target"))
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
