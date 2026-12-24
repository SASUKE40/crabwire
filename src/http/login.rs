//! Owner sign-in: sessions, one-time links, passkeys, OIDC, Cloudflare Access, first setup.

use crate::{Result, app::SharedApp};
use axum::{
    Json, Router,
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::json;

pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

pub fn routes() -> Router<SharedApp> {
    Router::new()
}

/// One-time sign-in link: `(url, expires_in_seconds)`.
pub fn create_link(_app: &SharedApp) -> Result<(String, u64)> {
    Err(crate::Error::new(501, "not_implemented", "login links are not implemented"))
}

/// Extractor: the signed-in owner. Rejects with `401 {"error":"signed_out"}`. Mutating console requests also pass
/// the CSRF check here.
#[derive(Debug, Clone)]
pub struct Owner {
    pub label: String,
}

impl Owner {
    pub fn caller(&self) -> crate::types::Caller {
        crate::core::access::owner_session(&self.label)
    }
}

impl FromRequestParts<SharedApp> for Owner {
    type Rejection = Response;
    async fn from_request_parts(_parts: &mut Parts, _app: &SharedApp) -> std::result::Result<Self, Response> {
        Err((StatusCode::UNAUTHORIZED, Json(json!({"error": "signed_out"}))).into_response())
    }
}
