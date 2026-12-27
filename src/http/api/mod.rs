//! JSON API of the owner console, all under `/api`.
//!
//! `routes` puts one door in front of every endpoint: it lets only the signed-in owner through, before it looks at the
//! path, and gives every error the console's shape. Endpoints still take [`Owner`] when they need to know who acts.

use super::{
    guard::{self, ClientIp, Form, Origin},
    login::Owner,
};
use crate::{Error, app::SharedApp};
use axum::{
    Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, FromRequestParts, Request, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::any,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{convert::Infallible, net::SocketAddr, ops::RangeInclusive, sync::OnceLock};
use tower::ServiceExt;

pub mod access;
pub mod agents;
pub mod board;
pub mod connections;
pub mod memory;
pub mod messages;
pub mod routing;
pub mod system;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/api", any(door)).route("/api/", any(door)).route("/api/{*path}", any(door))
}

fn endpoints() -> Router<SharedApp> {
    static ENDPOINTS: OnceLock<Router<SharedApp>> = OnceLock::new();
    let build = || {
        Router::new()
            .merge(access::routes())
            .merge(agents::routes())
            .merge(board::routes())
            .merge(connections::routes())
            .merge(memory::routes())
            .merge(messages::routes())
            .merge(routing::routes())
            .merge(system::routes())
            // The guard caps every body, with a limit per path.
            .layer(DefaultBodyLimit::disable())
    };
    ENDPOINTS.get_or_init(build).clone()
}

/// Checks the owner, then serves the request with the router of the endpoints.
async fn door(State(app): State<SharedApp>, owner: Result<Owner, Response>, req: Request) -> Response {
    let mut res = match owner {
        Ok(_) => serve(app, req).await,
        Err(refusal) => refusal,
    };
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res.headers_mut().insert("x-crabwire-pages", super::console::version());
    res
}

async fn serve(app: SharedApp, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = parts.uri;
    *inner.version_mut() = parts.version;
    *inner.headers_mut() = parts.headers;
    // Only these: the path parameters of the outer route must not reach the endpoints.
    let (from, to) = (&parts.extensions, inner.extensions_mut());
    from.get::<ClientIp>().cloned().map(|v| to.insert(v));
    from.get::<Origin>().cloned().map(|v| to.insert(v));
    from.get::<guard::Locale>().cloned().map(|v| to.insert(v));
    from.get::<ConnectInfo<SocketAddr>>().cloned().map(|v| to.insert(v));
    let mut res = endpoints().with_state(app).oneshot(inner).await.unwrap_or_else(|e: Infallible| match e {});
    let json = res.headers().get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    let status = res.status();
    if json || !(status.is_client_error() || status.is_server_error()) {
        return res;
    }
    let code = match status {
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::PAYLOAD_TOO_LARGE => "request_too_large",
        StatusCode::INTERNAL_SERVER_ERROR => "internal_server_error",
        _ => "request_failed",
    };
    let allow = res.headers_mut().remove(header::ALLOW);
    let mut res = Failure::new(status.as_u16(), code).into_response();
    res.headers_mut().extend(allow.map(|v| (header::ALLOW, v)));
    res
}

// ---- Answers ----

/// What an endpoint of the console returns.
pub type Answer<T = Value> = Result<axum::Json<T>, Failure>;

/// An error in the shape of the console API: `{"error": code, "detail"?: sentence}`.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub status: u16,
    pub code: String,
    pub detail: Option<String>,
}

impl Failure {
    pub fn new(status: u16, code: impl Into<String>) -> Self {
        Self { status, code: code.into(), detail: None }
    }
    pub fn detail(self, detail: impl Into<String>) -> Self {
        Self { detail: Some(detail.into()), ..self }
    }
    /// Body or parameters that do not fit the endpoint.
    pub fn invalid() -> Self {
        Self::new(400, "invalid_request")
    }
    /// A read parameter that cannot be used.
    pub fn param(name: &str) -> Self {
        Self::new(400, format!("invalid {name}"))
    }

    /// 400 `code` with the reason, for a change the core refused. A named captain that is ambiguous or missing keeps
    /// its own code. What a provider said stays out of it: it may hold addresses or tokens.
    pub fn refused(code: &str) -> impl Fn(Error) -> Self {
        move |e| match e.status {
            500 => e.into(),
            _ if e.code == "captain_target" => Self::new(400, e.code).detail(e.message),
            501.. => {
                tracing::warn!(code = e.code, "console request refused by a remote service");
                Self::new(400, code).detail("A connected service refused this or did not answer. Check its connection.")
            }
            _ => Self::new(400, code).detail(e.message),
        }
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        if e.status == 500 {
            tracing::error!(code = e.code, "{}", e.message);
            return Self::new(500, "internal_server_error");
        }
        Self::new(e.status, e.code)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.code});
        if let Some(detail) = self.detail {
            body["detail"] = detail.into();
        }
        guard::reply(self.status, body)
    }
}

// ---- Requests ----

/// Strict JSON body: the right content type, an object, no unknown fields (`T` must deny them), no coercion.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned> FromRequest<SharedApp> for Body<T> {
    type Rejection = Failure;

    async fn from_request(req: Request, app: &SharedApp) -> Result<Self, Failure> {
        let kind = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let essence = kind.split(';').next().unwrap_or_default().trim();
        if !essence.eq_ignore_ascii_case("application/json") {
            return Err(Failure::invalid());
        }
        let bytes = Bytes::from_request(req, app).await.map_err(|e| match e.into_response().status() {
            StatusCode::PAYLOAD_TOO_LARGE => Failure::new(413, "request_too_large"),
            _ => Failure::invalid(),
        })?;
        // A struct would also accept its fields as an array.
        if bytes.trim_ascii_start().first() != Some(&b'{') {
            return Err(Failure::invalid());
        }
        serde_json::from_slice(&bytes).map(Self).map_err(|_| Failure::invalid())
    }
}

/// Deserialises a field that is present, null included, to `Some`. Use with `#[serde(default)]`.
pub fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Query string of a read.
pub struct Params(pub Form);

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self(Form::parse(parts.uri.query().unwrap_or_default().as_bytes())))
    }
}

impl Params {
    /// A parameter that has a value. An empty one counts as not given.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.find(name).filter(|v| !v.is_empty())
    }

    /// As `text`, for values of at most `max` characters without NUL.
    pub fn short(&self, name: &str, max: usize) -> Result<Option<&str>, Failure> {
        match self.text(name) {
            Some(v) if v.chars().count() > max || v.contains('\0') => Err(Failure::param(name)),
            v => Ok(v),
        }
    }

    /// Plain decimal digits inside `range`.
    pub fn int(&self, name: &str, default: i64, range: RangeInclusive<i64>) -> Result<i64, Failure> {
        let Some(text) = self.0.find(name) else { return Ok(default) };
        digits(text).filter(|n| range.contains(n)).ok_or_else(|| Failure::param(name))
    }

    /// `0` or `1`.
    pub fn flag(&self, name: &str) -> Result<bool, Failure> {
        match self.0.find(name) {
            None | Some("0") => Ok(false),
            Some("1") => Ok(true),
            Some(_) => Err(Failure::param(name)),
        }
    }
}

/// 1 to 19 decimal digits, nothing else.
pub fn digits(text: &str) -> Option<i64> {
    let plain = (1..=19).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    plain.then(|| text.parse().ok()).flatten()
}

// ---- Shared values ----

/// The path of a picture this server has; the console may load no others. For apps without a picture of the owner it has
/// logos of its own, so drawings are left out.
pub fn local_url(app: &SharedApp, url: Option<&str>) -> Option<String> {
    let url = url?;
    let bases = app.cfg.public_urls();
    let path = bases.iter().find_map(|base| url.strip_prefix(base.as_str())).unwrap_or(url);
    (path.starts_with('/') && !path.starts_with("//") && !crate::core::avatars::is_stand_in(path))
        .then(|| path.to_string())
}

/// Who created something, `{kind, name, mark?}`, from the name that was stored: `owner`, an agent, `<sign-in>:<agent>`
/// or the id of a person. Null for what the config file set.
pub fn registrant(app: &SharedApp, by: &str) -> crate::Result<Value> {
    use crate::{
        core::{access, agents},
        types::AuthKind,
    };
    const SIGN_INS: [AuthKind; 7] = [
        AuthKind::Key,
        AuthKind::Oauth,
        AuthKind::Connect,
        AuthKind::OwnerSession,
        AuthKind::InboxKey,
        AuthKind::Companion,
        AuthKind::Internal,
    ];
    let name = match by.split_once(':') {
        Some((how, name)) if SIGN_INS.iter().any(|k| k.as_str() == how) => name,
        _ => by,
    };
    Ok(match name {
        "" | "config" => Value::Null,
        "owner" => json!({"kind": "owner", "name": "Owner"}),
        _ if name.starts_with("admin:") => json!({"kind": "owner", "name": "Owner"}),
        "crabwire" | "core" | "connect" | "console" => json!({"kind": "service", "name": "crabwire"}),
        _ if agents::is_known(app, name)? => {
            // An agent with owner access acts for the owner.
            let on = |a: Value| a["owner_access"] == true && a["owner_access_applies"] == true;
            let delegate = access::describe(app, name).is_ok_and(on);
            json!({
                "kind": if delegate { "delegate" } else { "agent" }, "name": agents::label(app, name), "mark": name,
            })
        }
        _ if app.block(name).is_ok() => json!({"kind": "service", "name": name, "mark": app.block(name)?.cfg().kind}),
        _ if agents::valid_name(name) => json!({"kind": "agent", "name": name}),
        _ => json!({"kind": "person", "name": name}),
    })
}

#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod tests;
