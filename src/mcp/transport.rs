//! JSON-RPC over Streamable HTTP (docs/spec/11-mcp.md sections 1 to 4 and 7.1).
//!
//! Two protocol eras share `/mcp`. The `MCP-Protocol-Version` header picks one: absent or one of the four versions with
//! an `initialize` handshake, or anything else for the version that carries its metadata in every request.
//! No session is kept in either.

use crate::{
    app::SharedApp,
    core::access,
    http::guard::{Bearer, Origin},
    types::{AuthKind, Caller},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Request, State as Extract},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;

mod listen;
mod methods;

const LEGACY: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST_LEGACY: &str = LEGACY[3];
const MODERN: &str = "2026-07-28";
const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_STREAMS: usize = 1024;

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";
const TASKS: &str = "io.modelcontextprotocol/tasks";
const EVENTS: &str = "io.modelcontextprotocol/events";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;
const CALLBACK: i64 = -32015;
const UNKNOWN_EVENT: i64 = -32023;
const FORBIDDEN: i64 = -32024;
const UNSUPPORTED: i64 = -32026;

pub struct State {
    /// Keys the private part of inbox URIs, so they change with every start.
    salt: [u8; 32],
    streams: Arc<Semaphore>,
}

impl Default for State {
    fn default() -> Self {
        Self { salt: crate::util::random_bytes(), streams: Arc::new(Semaphore::new(MAX_STREAMS)) }
    }
}

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/mcp", any(endpoint))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Era {
    Handshake,
    Modern,
}

/// One authenticated HTTP request.
struct Call {
    app: SharedApp,
    who: Caller,
    /// The credential itself, to notice its revocation during long calls. Never logged.
    token: Option<String>,
    /// Public address this request used, for the sign-in challenge.
    base: Option<String>,
    era: Era,
}

#[derive(Debug, Clone, PartialEq)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }
    fn data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    fn params() -> Self {
        Self::new(INVALID_PARAMS, "Invalid request parameters")
    }
    fn unknown_method(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, "Method not found").data(json!(method))
    }

    fn to_json(&self, id: &Value) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        json!({"jsonrpc": "2.0", "id": id, "error": error})
    }
    fn response(&self, status: StatusCode, id: &Value) -> Response {
        (status, Json(self.to_json(id))).into_response()
    }
}

/// Errors of the extensions. `event_*` and `callback:<reason>` codes have JSON-RPC codes of their own; for
/// `callback:http_error` the status is the one the callback answered with.
impl From<crate::Error> for RpcError {
    fn from(e: crate::Error) -> Self {
        if let Some(reason) = e.code.strip_prefix("callback:") {
            let mut data = json!({"reason": reason});
            if reason == "http_error" {
                data["status"] = json!(e.status);
            }
            return Self::new(CALLBACK, e.message).data(data);
        }
        match (e.code, e.status) {
            ("event_unknown", _) => Self::new(UNKNOWN_EVENT, e.message).data(json!({"kind": "event"})),
            ("event_unsupported", _) => Self::new(UNSUPPORTED, e.message).data(json!({"feature": "deliveryMode"})),
            (_, 403) => Self::new(FORBIDDEN, e.message),
            (_, 400..=499) => Self::new(INVALID_PARAMS, e.message),
            _ => {
                tracing::error!(code = e.code, "mcp method failed: {}", e.message);
                Self::new(INTERNAL, "Internal error")
            }
        }
    }
}

async fn endpoint(Extract(app): Extract<SharedApp>, Bearer(who): Bearer, request: Request) -> Response {
    let base = request.extensions().get::<Origin>().map(|o| o.0.clone()).or_else(|| app.cfg.public_url());
    let (parts, body) = request.into_parts();
    let era = era_of(&parts.headers);
    let call = Call { app, who, token: bearer_token(&parts.headers), base, era };
    call.serve(&parts.method, &parts.headers, body).await
}

fn era_of(headers: &HeaderMap) -> Era {
    let legacy = |v: &HeaderValue| v.to_str().is_ok_and(|v| LEGACY.contains(&v.trim()));
    if headers.get_all("mcp-protocol-version").iter().all(legacy) { Era::Handshake } else { Era::Modern }
}

/// Scheme in any case, or a bare token without a space.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let token = match value.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token.trim(),
        Some(_) => return None,
        None => value,
    };
    (!token.is_empty()).then(|| token.to_string())
}

/// True when `Accept` admits `kind/sub`. No header admits everything.
fn accepts(headers: &HeaderMap, wanted: &str) -> bool {
    let mut values = headers.get_all(header::ACCEPT).iter().peekable();
    if values.peek().is_none() {
        return true;
    }
    let family = wanted.split('/').next().unwrap_or_default();
    values.filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|range| {
        let mut parts = range.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default().to_ascii_lowercase();
        let refused =
            parts.any(|p| p.strip_prefix("q=").and_then(|q| q.trim().parse::<f32>().ok()).is_some_and(|q| q <= 0.0));
        !refused && (name == wanted || name == "*/*" || name.strip_suffix("/*") == Some(family))
    })
}

fn empty(status: StatusCode) -> Response {
    status.into_response()
}

/// `None` when it is larger than allowed.
async fn read_body(body: Body) -> Option<Bytes> {
    axum::body::to_bytes(body, MAX_BODY).await.ok()
}

fn too_large() -> Response {
    crate::Error::new(413, "request_too_large", "The request body is larger than 16 MiB.").into_response()
}

/// String or integer; null, booleans and fractions are not request ids.
fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

impl Call {
    async fn serve(&self, method: &Method, headers: &HeaderMap, body: Body) -> Response {
        match self.who.auth {
            AuthKind::InboxKey => {
                return crate::Error::new(403, "insufficient_scope", "This key can only read its inbox over HTTP.")
                    .into_response();
            }
            AuthKind::Companion => return self.invalid_token("A device key cannot be used here."),
            _ => {}
        }
        match self.era {
            Era::Handshake => self.serve_handshake(method, headers, body).await,
            Era::Modern => self.serve_modern(method, headers, body).await,
        }
    }

    /// The 401 a revoked or unsuitable credential gets.
    fn invalid_token(&self, text: &str) -> Response {
        let challenge = match &self.base {
            Some(base) => format!(
                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\", scope=\"switchboard\", \
                 error=\"invalid_token\""
            ),
            None => "Bearer".into(),
        };
        let mut response = crate::Error::new(401, "invalid_token", text).into_response();
        if let Ok(value) = HeaderValue::from_str(&challenge) {
            response.headers_mut().insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }

    async fn serve_handshake(&self, method: &Method, headers: &HeaderMap, body: Body) -> Response {
        let refuse = |status, code, text: &str| RpcError::new(code, text).response(status, &Value::Null);
        if method != Method::POST {
            let mut r = refuse(StatusCode::METHOD_NOT_ALLOWED, INVALID_REQUEST, "Method not allowed: use POST");
            r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
            return r;
        }
        if !accepts(headers, "application/json") {
            return refuse(StatusCode::NOT_ACCEPTABLE, INVALID_REQUEST, "Not acceptable: accept application/json");
        }
        let json_body = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
        if !json_body {
            return (StatusCode::BAD_REQUEST, "Invalid Content-Type: send application/json").into_response();
        }
        let Some(bytes) = read_body(body).await else { return too_large() };
        let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
            return refuse(StatusCode::BAD_REQUEST, PARSE_ERROR, "Parse error");
        };
        let invalid = || refuse(StatusCode::BAD_REQUEST, INVALID_REQUEST, "Invalid request: send one JSON-RPC message");
        if message["jsonrpc"] != "2.0" || !(message["params"].is_null() || message["params"].is_object()) {
            return invalid();
        }
        let id = message.get("id");
        let Some(method) = message.get("method") else {
            let answer = message.get("result").is_some() != message.get("error").is_some();
            return if answer && id.is_some_and(valid_id) { empty(StatusCode::ACCEPTED) } else { invalid() };
        };
        match (method.as_str(), id) {
            (Some(_), None) => empty(StatusCode::ACCEPTED),
            (Some(method), Some(id)) if valid_id(id) => match self.dispatch(method, &message["params"]).await {
                Ok(Reply::Result(result)) => {
                    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
                }
                Ok(Reply::Http(response)) => response,
                Err(e) => e.response(StatusCode::OK, id),
            },
            _ => invalid(),
        }
    }

    async fn serve_modern(&self, method: &Method, headers: &HeaderMap, body: Body) -> Response {
        if method != Method::POST {
            return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
        }
        if !accepts(headers, "application/json") {
            return empty(StatusCode::NOT_ACCEPTABLE);
        }
        let Some(bytes) = read_body(body).await else { return too_large() };
        let bad = |e: RpcError, id: &Value| e.response(StatusCode::BAD_REQUEST, id);
        let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
            return bad(RpcError::new(PARSE_ERROR, "Parse error"), &Value::Null);
        };
        if message.is_object() && message.get("id").is_none() {
            let version = headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok()).unwrap_or_default().trim();
            return if version == MODERN {
                empty(StatusCode::ACCEPTED)
            } else {
                bad(unsupported_version(version), &Value::Null)
            };
        }
        let id = message.get("id").filter(|id| valid_id(id));
        let (Some(id), Some(method), "2.0", true) = (
            id,
            message["method"].as_str(),
            message["jsonrpc"].as_str().unwrap_or_default(),
            message["params"].is_null() || message["params"].is_object(),
        ) else {
            return bad(RpcError::new(INVALID_REQUEST, "Invalid request"), id.unwrap_or(&Value::Null));
        };
        let params = &message["params"];
        if method == "subscriptions/listen" && !accepts(headers, "text/event-stream") {
            return empty(StatusCode::NOT_ACCEPTABLE);
        }
        if let Err(e) = check_envelope(headers, method, params) {
            return bad(e, id);
        }
        if method == "subscriptions/listen" {
            return match self.listen(id, params) {
                Ok(response) => response,
                Err(e) => e.response(StatusCode::OK, id),
            };
        }
        match self.dispatch(method, params).await {
            Ok(Reply::Result(result)) => {
                let result = finish_modern(&self.app, method, result);
                Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
            }
            Ok(Reply::Http(response)) => response,
            Err(e) => {
                let status = match e.code {
                    METHOD_NOT_FOUND => StatusCode::NOT_FOUND,
                    MISSING_CAPABILITY => StatusCode::BAD_REQUEST,
                    _ => StatusCode::OK,
                };
                e.response(status, id)
            }
        }
    }
}

enum Reply {
    Result(Value),
    /// Something other than a JSON-RPC answer: the credential ended while the call ran.
    Http(Response),
}

fn unsupported_version(requested: &str) -> RpcError {
    RpcError::new(UNSUPPORTED_VERSION, "Unsupported protocol version")
        .data(json!({"supported": [MODERN], "requested": requested}))
}

/// Routing headers and `_meta` of a modern request, in the order clients can rely on.
fn check_envelope(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), RpcError> {
    for name in ["mcp-protocol-version", "mcp-method", "mcp-name"] {
        if headers.get_all(name).iter().count() > 1 {
            return Err(RpcError::new(HEADER_MISMATCH, format!("Header mismatch: {name} was sent more than once")));
        }
    }
    let meta = &params["_meta"];
    let mut missing = vec![];
    if !meta[META_VERSION].is_string() {
        missing.push(META_VERSION);
    }
    if !meta[META_CAPABILITIES].is_object() {
        missing.push(META_CAPABILITIES);
    }
    if !missing.is_empty() {
        return Err(RpcError::new(INVALID_PARAMS, format!("Missing _meta: {}", missing.join(", "))));
    }
    let version = meta[META_VERSION].as_str().unwrap_or_default();
    let named = match method {
        "tools/call" | "prompts/get" => Some(&params["name"]),
        "resources/read" => Some(&params["uri"]),
        _ => None,
    };
    let expected = [
        ("mcp-protocol-version", Some(version)),
        ("mcp-method", Some(method)),
        // A missing name is reported as bad parameters by the method itself.
        ("mcp-name", named.and_then(Value::as_str)),
    ];
    for (name, body) in expected {
        let Some(body) = body else { continue };
        let sent = headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
        let sent = if name == "mcp-name" { sent.and_then(decode_header) } else { sent.map(str::to_string) };
        if sent.as_deref() != Some(body) {
            let text = format!("Header mismatch: {name} must equal the value in the request body");
            return Err(RpcError::new(HEADER_MISMATCH, text));
        }
    }
    if version != MODERN {
        return Err(unsupported_version(version));
    }
    if method == "tools/call" { check_param_headers(headers, params) } else { Ok(()) }
}

/// `=?base64?...?=` carries values that are not header-safe.
fn decode_header(value: &str) -> Option<String> {
    match value.strip_prefix("=?base64?").and_then(|v| v.strip_suffix("?=")) {
        Some(encoded) => String::from_utf8(crate::util::b64_decode(encoded)?).ok(),
        None => Some(value.to_string()),
    }
}

/// `Mcp-Param-*` headers mirror arguments whose schema has `x-mcp-header`.
fn check_param_headers(headers: &HeaderMap, params: &Value) -> Result<(), RpcError> {
    let schema = super::registry::input_schema(params["name"].as_str().unwrap_or_default());
    check_annotated(headers, schema.unwrap_or(&Value::Null), &params["arguments"])
}

fn check_annotated(headers: &HeaderMap, schema: &Value, args: &Value) -> Result<(), RpcError> {
    for (arg, schema) in schema["properties"].as_object().into_iter().flatten() {
        let value = &args[arg.as_str()];
        if let Some(name) = schema["x-mcp-header"].as_str() {
            let name = format!("mcp-param-{}", name.to_ascii_lowercase());
            let sent = headers.get(&name).map(|v| v.to_str().ok().and_then(|v| decode_header(v.trim())));
            let agrees = match (value, sent) {
                (Value::Null, sent) => sent.is_none(),
                (_, None | Some(None)) => false,
                (Value::String(s), Some(Some(sent))) => *s == sent,
                (Value::Number(n), Some(Some(sent))) => sent.parse::<f64>().ok() == n.as_f64(),
                (Value::Bool(b), Some(Some(sent))) => sent == if *b { "true" } else { "false" },
                _ => false,
            };
            if !agrees {
                let text = format!("Header mismatch: {name} must equal the argument {arg}");
                return Err(RpcError::new(HEADER_MISMATCH, text));
            }
        }
        check_annotated(headers, schema, value)?;
    }
    Ok(())
}

fn finish_modern(app: &SharedApp, method: &str, mut result: Value) -> Value {
    if !result.is_object() {
        result = json!({});
    }
    if result.get("resultType").is_none() {
        result["resultType"] = json!("complete");
    }
    if method == "server/discover" || method.ends_with("/list") {
        result["ttlMs"] = json!(0);
        result["cacheScope"] = json!("private");
    }
    if !result["_meta"].is_object() {
        result["_meta"] = json!({});
    }
    result["_meta"][META_SERVER] = server_info(app);
    result
}

fn server_info(app: &SharedApp) -> Value {
    let title = app.cfg.str("branding.display_name").unwrap_or("crabwire");
    json!({"name": "crabwire", "title": title, "version": env!("CARGO_PKG_VERSION")})
}

/// Resolves when the credential of a running call stops working.
async fn revoked(app: &SharedApp, agent: &str, token: Option<&str>) {
    let Some(token) = token else { return std::future::pending().await };
    let mut events = app.bus.subscribe();
    loop {
        use crate::bus::Event;
        use tokio::sync::broadcast::error::RecvError;
        match events.recv().await {
            Ok(Event::Access { agent: a }) if a == agent => {}
            Err(RecvError::Lagged(_)) => {}
            Ok(_) => continue,
            Err(RecvError::Closed) => return std::future::pending().await,
        }
        if matches!(access::authenticate(app, token), Ok(None)) {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
