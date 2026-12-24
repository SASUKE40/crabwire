//! File handoff: encrypted storage, limits, paths, bundles, signed links (docs/spec/10-core.md section 10).

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &[
    "file_upload",
    "file_upload_url",
    "files_list",
    "file_read",
    "files_bundle",
    "file_url",
    "file_delete",
    "files_settings",
];

#[derive(Default)]
pub struct State {}

pub fn start(_app: &SharedApp) {}

#[derive(Debug, Clone, Default)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub media_type: Option<String>,
}

/// Resolves the `files` argument of `send`/`reply`: stored ids are checked, inline ones stored. Not attached yet.
pub fn prepare(_app: &SharedApp, _who: &Caller, _files: &[Value]) -> Result<Vec<FileRef>> {
    Ok(vec![])
}
/// Attaches prepared files to a conversation and returns the one-line note to append to the message.
pub fn attach(_app: &SharedApp, _handle: &str, _files: &[FileRef], _from: &Provenance) -> Result<Option<String>> {
    Ok(None)
}
/// Undoes `prepare` after a failed send: uploaded files become usable again, inline ones are deleted.
pub fn release(_app: &SharedApp, _files: &[FileRef]) {}
/// Public members of attached files, as they appear in results: `{id,name,path,size,sha256,media_type}`.
pub fn summary(files: &[FileRef]) -> Value {
    files.iter().map(|f| serde_json::json!({"id": f.id, "name": f.name, "path": f.path, "size": f.size, "sha256": f.sha256, "media_type": f.media_type})).collect()
}
/// Decrypts and verifies the whole file.
pub fn read_all(_app: &SharedApp, _id: &str) -> Result<Vec<u8>> {
    Err(todo("files::read_all"))
}
/// Stores bytes a block fetched from a provider. Not attached yet.
pub fn store(
    _app: &SharedApp,
    _uploader: &str,
    _name: &str,
    _media_type: Option<&str>,
    _bytes: &[u8],
) -> Result<FileRef> {
    Err(todo("files::store"))
}
/// `/files/get`, `/files/put`.
pub fn routes() -> axum::Router<SharedApp> {
    axum::Router::new()
}
/// Owner console: records, settings and deletion behind `/api/files` and `/api/settings/files`.
pub fn list_all(_app: &SharedApp, _conversation: Option<&str>) -> Result<Vec<Value>> {
    Ok(vec![])
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
