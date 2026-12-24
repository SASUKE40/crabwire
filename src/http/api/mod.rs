//! Owner console JSON API under `/api` (docs/spec/21-console-api.md). Each submodule owns the paths of its sections.

use crate::app::SharedApp;
use axum::Router;

pub mod access;
pub mod agents;
pub mod board;
pub mod connections;
pub mod memory;
pub mod messages;
pub mod routing;
pub mod system;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .merge(access::routes())
        .merge(agents::routes())
        .merge(board::routes())
        .merge(connections::routes())
        .merge(memory::routes())
        .merge(messages::routes())
        .merge(routing::routes())
        .merge(system::routes())
}
