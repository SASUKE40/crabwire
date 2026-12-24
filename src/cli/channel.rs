//! Claude Code channel: a stdio MCP server that forwards the inbox stream (docs/spec/23-web-channel.md part B).

use crate::{Error, Result};

pub async fn pair(_url: &str, _project: Option<String>) -> Result<i32> {
    Err(todo("channel-pair"))
}
pub async fn run() -> Result<i32> {
    Err(todo("channel"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
