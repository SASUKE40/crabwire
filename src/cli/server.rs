//! `init`, `up`, `serve`, tunnels and logging.

use super::Dir;
use crate::{Error, Result};

pub async fn init(_dir: Dir, _public_url: Option<String>, _force: bool) -> Result<i32> {
    Err(todo("init"))
}
pub async fn up(_dir: Dir, _host: Option<String>, _public_url: Option<String>, _tunnel: Option<String>) -> Result<i32> {
    Err(todo("up"))
}
pub async fn serve(_dir: Dir, _host: Option<String>) -> Result<i32> {
    Err(todo("serve"))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
