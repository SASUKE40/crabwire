//! Connections, devices, bot identity (section 11).

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
