//! Command line actions, HTTP client, connection loop and job execution (sections 2, 4 to 8).

use crate::{Error, Result, cli::CompanionArgs};

pub async fn run(_args: CompanionArgs) -> Result<i32> {
    Err(Error::new(501, "not_implemented", "companion is not implemented"))
}
