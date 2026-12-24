//! Automatic start of an instance.

use super::ServiceCommand;
use crate::{Error, Result};

pub async fn run(_cmd: ServiceCommand) -> Result<i32> {
    Err(todo("service"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
