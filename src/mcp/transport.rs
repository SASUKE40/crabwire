//! JSON-RPC over Streamable HTTP: sessions, initialize, list and call methods, server-sent streams.

use crate::app::SharedApp;
use axum::Router;

#[derive(Default)]
pub struct State {}

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
