//! Memory, archive and Git backup (section 8).

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
