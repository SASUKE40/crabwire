//! `/healthz`: a minimal answer for everyone, the full status for the owner.

use crate::{
    app::SharedApp,
    core::{access, status},
    http::guard::{self, ClientIp, Credential, reply},
};
use axum::{
    Extension, Router,
    extract::State,
    http::request::Parts,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::net::IpAddr;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/healthz", get(healthz))
}

/// Release label for people and clients.
pub fn version(app: &SharedApp) -> &str {
    app.cfg.env("CRABWIRE_RELEASE").unwrap_or(env!("CARGO_PKG_VERSION"))
}

async fn healthz(State(app): State<SharedApp>, Extension(ClientIp(ip)): Extension<ClientIp>, parts: Parts) -> Response {
    let owner = !guard::is_updating(&app)
        && (key_is_owner(&app, ip, &parts) || guard::page_owner(&app, &parts).await.is_some());
    answer(&app, owner).unwrap_or_else(IntoResponse::into_response)
}

fn answer(app: &SharedApp, owner: bool) -> crate::Result<Response> {
    let mut full = status::full(app, owner)?;
    let version = version(app);
    if owner && let Value::Object(body) = &mut full {
        body.remove("companions");
        body.insert("version".into(), version.into());
        return Ok(reply(200, full));
    }
    Ok(reply(200, json!({"status": full["status"].as_str().unwrap_or("ok"), "version": version})))
}

/// Wrong keys count as failed sign-ins, so this path is no way around the lockout.
fn key_is_owner(app: &SharedApp, ip: IpAddr, parts: &Parts) -> bool {
    let Credential::Token(token) = guard::credential(&parts.headers) else { return false };
    if guard::attempt_allowed(app, "bearer", ip).is_err() {
        return false;
    }
    match access::authenticate(app, &token) {
        Ok(Some(who)) => who.owner,
        Ok(None) => {
            guard::attempt_failed(app, "bearer", ip);
            false
        }
        Err(e) => {
            tracing::error!("healthz: {e}");
            false
        }
    }
}
