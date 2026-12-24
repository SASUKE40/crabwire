//! Backup archives, restore and automatic copies.

use super::Dir;
use crate::{Error, Result};
use std::path::PathBuf;

pub async fn backup(_dir: Dir, _out: Option<PathBuf>, _include_env: bool) -> Result<i32> {
    Err(todo("backup"))
}
pub async fn restore(_dir: Dir, _file: PathBuf, _force: bool) -> Result<i32> {
    Err(todo("restore"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
