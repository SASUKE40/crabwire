//! The bearer gate: reads `Authorization`, resolves the caller, counts and audits failures.

use super::{ClientIp, Origin, PublicUrl, audit_refusal, label, reply, slow_down};
use crate::{
    Error,
    app::SharedApp,
    types::{AuthKind, Caller},
    util,
};
use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, header, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::net::IpAddr;

const BUCKET: &str = "bearer";

/// Extractor: a valid bearer credential of any kind. Rejects with 401 and the resource-metadata challenge.
pub struct Bearer(pub Caller);

impl FromRequestParts<SharedApp> for Bearer {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &SharedApp) -> Result<Self, Response> {
        if let Some(caller) = parts.extensions.get::<Caller>() {
            return Ok(Self(caller.clone()));
        }
        gate(app, parts).map(Self)
    }
}

/// What the `Authorization` header holds.
#[derive(Debug, PartialEq)]
pub enum Credential {
    Missing,
    /// `Bearer <token>`, or a bare value without spaces.
    Token(String),
    /// Something that cannot be a token; kept only to describe its shape.
    Malformed(String),
}

pub fn credential(headers: &HeaderMap) -> Credential {
    let Some(value) = headers.get(header::AUTHORIZATION) else { return Credential::Missing };
    let raw = String::from_utf8_lossy(value.as_bytes());
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
    let token = if scheme.eq_ignore_ascii_case("bearer") { rest.trim() } else { raw };
    if token.is_empty() {
        Credential::Missing
    } else if token.contains(char::is_whitespace) {
        Credential::Malformed(token.into())
    } else {
        Credential::Token(token.into())
    }
}

/// Resolves the caller of a machine path, or gives the refusal to send.
pub fn gate(app: &SharedApp, parts: &Parts) -> Result<Caller, Response> {
    // Anything below /mcp is one place, so that made-up paths do not fill the audit log.
    let path = if is_mcp(parts.uri.path()) { "/mcp" } else { parts.uri.path() };
    let ip = parts.extensions.get::<ClientIp>().map_or(super::NO_PEER, |c| c.0);
    let origin = parts.extensions.get::<Origin>();
    if let Some(wait) = app.guard.limiter.full(BUCKET, &label(ip)) {
        return Err(slow_down(app, BUCKET, ip, path, wait));
    }
    let text = match credential(&parts.headers) {
        Credential::Missing => {
            if app.guard.limiter.hit("missing bearer audit", &label(ip)).is_ok() {
                audit_refusal(app, ip, "auth_missing", path, "no credential");
            }
            return Err(refuse(origin, "unauthorized", "Sign in with OAuth, or send a key as a bearer token."));
        }
        Credential::Malformed(text) => text,
        Credential::Token(token) => {
            match crate::core::access::authenticate(app, &token).map_err(IntoResponse::into_response)? {
                Some(who) if who.auth == AuthKind::InboxKey && is_mcp(path) => {
                    audit_refusal(app, ip, "auth_failure", path, "inbox-only key");
                    let text = "This key can only read an inbox over /inbox/poll and /inbox/events.";
                    return Err(Error::new(403, "insufficient_scope", text).into_response());
                }
                Some(who) if who.auth != AuthKind::Companion => return Ok(who),
                _ => token,
            }
        }
    };
    app.guard.limiter.add(BUCKET, &label(ip));
    let action = if text.starts_with("cwd_") { "companion_refused" } else { "auth_failure" };
    audit_refusal(app, ip, action, path, &shape(&text, &parts.headers));
    Err(refuse(
        origin,
        "invalid_token",
        "This credential is unknown, expired or revoked. Sign in again or check the key.",
    ))
}

pub fn is_mcp(path: &str) -> bool {
    path == "/mcp" || path.starts_with("/mcp/")
}

/// 401 with the challenge that lets an MCP client discover the authorization server.
fn refuse(origin: Option<&Origin>, code: &'static str, text: &str) -> Response {
    let challenge = match origin {
        Some(Origin(base)) => {
            let error = if code == "invalid_token" { ", error=\"invalid_token\"" } else { "" };
            format!(
                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\", scope=\"switchboard\"{error}"
            )
        }
        None => "Bearer".into(),
    };
    challenged(code, text, challenge)
}

fn challenged(code: &'static str, text: &str, challenge: String) -> Response {
    ([(header::WWW_AUTHENTICATE, challenge)], reply(401, json!({"error": code, "error_description": text})))
        .into_response()
}

/// The answer to a device key on a path that is neither the companion's nor a machine path.
pub fn refuse_device_key(app: &SharedApp, ip: IpAddr, path: &str) -> Response {
    if app.guard.limiter.hit("device key audit", &label(ip)).is_ok() {
        audit_refusal(app, ip, "companion_refused", path, "device key outside /companion");
    }
    challenged(
        "invalid_token",
        "A companion key works only for the companion's own endpoints.",
        "Bearer error=\"invalid_token\"".into(),
    )
}

/// Describes a refused credential without revealing any part of it.
fn shape(token: &str, headers: &HeaderMap) -> String {
    let mut notes = vec![format!("token of {} characters", token.chars().count())];
    if token.contains(char::is_whitespace) {
        notes.push("contains whitespace".into());
    }
    if token.starts_with(['"', '\'']) || token.ends_with(['"', '\'']) {
        notes.push("has quotes".into());
    }
    if token.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("bearer")) {
        notes.push("doubled \"Bearer\"".into());
    }
    let name = token.split_once('=').filter(|(_, value)| !value.trim_matches('=').is_empty()).map(|(name, _)| name);
    if name.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
        notes.push("NAME=value form".into());
    }
    let agent = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("none");
    format!("{}; user agent {}", notes.join(", "), util::clip(agent, 80))
}

/// Extractor for endpoints that need a public URL. Rejects with the 404 of a server without OAuth.
impl FromRequestParts<SharedApp> for PublicUrl {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, _: &SharedApp) -> Result<Self, Response> {
        parts
            .extensions
            .get::<Origin>()
            .map(|o| Self(o.0.clone()))
            .ok_or_else(|| reply(404, json!({"error": "oauth disabled: public_url is not configured"})).into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: &str) -> Credential {
        credential(&HeaderMap::from_iter([(header::AUTHORIZATION, value.parse().unwrap())]))
    }

    #[test]
    fn header_forms() {
        assert_eq!(credential(&HeaderMap::new()), Credential::Missing);
        assert_eq!(read("Bearer "), Credential::Missing);
        assert_eq!(read("bEaReR abc"), Credential::Token("abc".into()));
        assert_eq!(read("abc"), Credential::Token("abc".into()));
        assert_eq!(read("Basic abc"), Credential::Malformed("Basic abc".into()));
        assert_eq!(read("Bearer Bearer abc"), Credential::Malformed("Bearer abc".into()));
    }

    #[test]
    fn shape_never_holds_the_token() {
        let h = HeaderMap::from_iter([(header::USER_AGENT, "x".repeat(200).parse().unwrap())]);
        let text = shape("Bearer s3cret-value", &h);
        assert!(text.contains("doubled") && text.contains("whitespace") && !text.contains("s3cret"));
        assert!(text.len() < 200);
        assert!(shape("CRABWIRE_KEY_CLAUDE=s3cret", &h).contains("NAME=value"));
        assert!(!shape("c2VjcmV0cw==", &h).contains("NAME=value"));
        assert!(shape("\"s3cret\"", &h).contains("quotes"));
    }
}
