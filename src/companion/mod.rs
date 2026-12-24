//! Companion client: the program on the owner's computer (docs/spec/34-companion-client.md).

use crate::{Result, cli::CompanionArgs};

pub mod caps;
pub mod client;
pub mod hooks;
pub mod service;
pub mod state;

/// `crabwire companion ...`. Returns the exit code.
pub async fn run(args: CompanionArgs) -> Result<i32> {
    client::run(args).await
}
/// `crabwire hook NAME ...`: never fails the calling tool; reads the event on stdin.
pub async fn hook(args: Vec<String>) -> Result<i32> {
    hooks::run(args).await
}
