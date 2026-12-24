//! Routes, visibility, channel modes, main targets (section 7).

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
