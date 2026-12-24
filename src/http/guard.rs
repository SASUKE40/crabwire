//! Request guard: client address, public-origin check, CSRF, body limits, security headers, attempt limits, access log.

use crate::{Error, Result, app::SharedApp, types::Caller};
use axum::{
    Router,
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};

pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

/// Wraps the application in the guard's middleware.
pub fn layers(_app: SharedApp, router: Router<SharedApp>) -> Router<SharedApp> {
    router
}

pub async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

/// Client address after trusted proxies. Inserted into request extensions by the middleware.
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub std::net::IpAddr);

/// The public base URL this request came in on (primary or alias). Inserted by the middleware.
#[derive(Debug, Clone)]
pub struct Origin(pub String);

/// Counts one failed credential attempt from an address; `Err` is the 429 to send while locked out.
pub fn attempt_allowed(_app: &SharedApp, _bucket: &str, _ip: std::net::IpAddr) -> Result<()> {
    Ok(())
}
pub fn attempt_failed(_app: &SharedApp, _bucket: &str, _ip: std::net::IpAddr) {}

/// Extractor: a valid bearer credential of any kind. Rejects with 401 and the resource-metadata challenge.
pub struct Bearer(pub Caller);

impl FromRequestParts<SharedApp> for Bearer {
    type Rejection = Response;
    async fn from_request_parts(_parts: &mut Parts, _app: &SharedApp) -> std::result::Result<Self, Response> {
        Err(Error::unauthorized("Sign in or send a valid key.").into_response())
    }
}
