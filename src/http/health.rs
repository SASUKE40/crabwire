//! `/healthz`, `/readyz` and version endpoints.

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
