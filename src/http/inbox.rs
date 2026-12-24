//! Inbox over plain HTTP: polling, server-sent stream, acknowledgement.

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
