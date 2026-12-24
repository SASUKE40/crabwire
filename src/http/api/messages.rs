//! Inbox, conversations, sending and inbox actions (section 4).

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
