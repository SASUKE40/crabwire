//! Projects and their links to counterparts in other systems.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["project_list", "project_create", "project_update", "project_sync"];

/// The project row as JSON (docs/spec/10-core.md 9.1).
pub fn get(_app: &SharedApp, _slug: &str) -> Result<Option<Value>> {
    Ok(None)
}
/// Normalises `project:<slug>` or `<slug>`, any case, and fails when it does not exist.
pub fn require(_app: &SharedApp, slug: &str) -> Result<String> {
    Err(Error::not_found(format!("no project '{slug}'; see project_list, or create it with project_create")))
}
pub fn all(_app: &SharedApp, _include_archived: bool) -> Result<Vec<Value>> {
    Ok(vec![])
}
/// True when `who` may see the project (private ones need a named grant).
pub fn visible(_app: &SharedApp, _who: &Caller, _slug: &str) -> Result<bool> {
    Ok(false)
}
pub fn create(
    _app: &SharedApp,
    _who: &Caller,
    _slug: &str,
    _name: &str,
    _description: &str,
    _links: Value,
    _private: bool,
) -> Result<Value> {
    Err(todo("projects::create"))
}
/// Merges links; used by routine registration.
pub fn set_link(_app: &SharedApp, _who: &Caller, _slug: &str, _key: &str, _value: Value) -> Result<()> {
    Err(todo("projects::set_link"))
}
/// Projects whose `links.repos` has this repository.
pub fn by_repo(_app: &SharedApp, _repo: &str) -> Result<Vec<String>> {
    Ok(vec![])
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
