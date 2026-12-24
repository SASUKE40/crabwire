//! Owner console shell and static assets, embedded from `web/`.

use crate::app::SharedApp;
use axum::Router;

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
