//! Commands that work on the instance directory.

use super::Command;
use crate::{Error, Result};

pub async fn run(_cmd: Command) -> Result<i32> {
    Err(todo("command"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
