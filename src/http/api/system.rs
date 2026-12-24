//! Health, settings, about, updates, audit, files, issue report (sections 2, 9, 10, 12).

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
