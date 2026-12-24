//! OAuth 2.1 authorization server: metadata, dynamic registration, CIMD, authorize, token, revoke, consent.

use crate::{Result, app::SharedApp, types::Caller};
use axum::Router;

pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

pub fn routes() -> Router<SharedApp> {
    Router::new()
}
/// The caller behind an access token issued here, with stored limits applied. `None` when unknown or expired.
pub fn lookup(_app: &SharedApp, _token: &str) -> Result<Option<Caller>> {
    Ok(None)
}
/// Clients with at least one live grant: `{client_id, agent, client_name, ...}` for `/api/tokens` and agent lists.
pub fn clients(_app: &SharedApp) -> Result<Vec<serde_json::Value>> {
    Ok(vec![])
}
pub fn revoke_client(_app: &SharedApp, _client_id: &str) -> Result<bool> {
    Ok(false)
}
