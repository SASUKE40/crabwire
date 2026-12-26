//! Request guard: client address, public-origin check, CSRF, body limits, security headers, attempt limits, access log.

use crate::{Error, Result, app::SharedApp, core::audit, http::login::Owner, util};
use axum::{
    Extension, Json, Router,
    body::{Body, HttpBody},
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Request, State as AppState},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures::{FutureExt, StreamExt};
use ipnet::IpNet;
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    panic::AssertUnwindSafe,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

mod address;
mod bearer;
mod limits;
mod locale;
mod pages;

pub use address::{NO_PEER, base_urls, label};
pub use bearer::{Bearer, Credential, credential};
pub use locale::{LANGUAGES, Locale, supported as supported_locale};
pub use pages::{asset, escape, message, page, render};

pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {
    limiter: limits::Limiter,
    trusted: OnceLock<Vec<IpNet>>,
    updating: AtomicBool,
}

/// Client address after trusted proxies. Inserted into request extensions by the middleware. Requests without a
/// usable address carry a placeholder: use [`label`] to print it.
#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

/// The public base URL this request came in on (primary or alias). Inserted by the middleware; absent when the
/// instance has no public URL.
#[derive(Debug, Clone)]
pub struct Origin(pub String);

/// Extractor for [`Origin`] on endpoints that cannot work without a public URL.
pub struct PublicUrl(pub String);

/// Marks the answer of the router's fallback, which browsers get as a page.
#[derive(Clone)]
struct Unmatched;

/// Wraps the application in the guard's middleware.
pub fn layers(app: SharedApp, router: Router<SharedApp>) -> Router<SharedApp> {
    router.layer(DefaultBodyLimit::disable()).layer(middleware::from_fn_with_state(app, guard))
}

pub async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Extension(Unmatched), "Not Found").into_response()
}

/// Refuses all traffic but `/healthz` while an update waits for confirmation.
pub fn set_updating(app: &SharedApp, on: bool) {
    app.guard.updating.store(on, Ordering::Relaxed);
}
pub fn is_updating(app: &SharedApp) -> bool {
    app.guard.updating.load(Ordering::Relaxed)
}

/// `Err` is the 429 to send while the address is locked out. Buckets are named after the table in
/// docs/spec/20-http-auth.md section 4: `pairing`, `pairing request`, `login link`, `passkey`, `hook`, ...
pub fn attempt_allowed(app: &SharedApp, bucket: &str, ip: IpAddr) -> Result<()> {
    match retry_after(app, bucket, ip) {
        None => Ok(()),
        Some(wait) => {
            audit_limit(app, bucket, ip, "");
            Err(too_many(wait))
        }
    }
}
/// Counts one failed attempt from an address. For short codes, after [`attempt_allowed`].
pub fn attempt_failed(app: &SharedApp, bucket: &str, ip: IpAddr) {
    app.guard.limiter.add(bucket, &label(ip));
}
/// Counts a wrong key, token or link. `Err` is the 429 for an address that has used up its attempts. Call it only once
/// the credential proved wrong: many clients can share an address, and none may lock out the others.
pub fn wrong_credential(app: &SharedApp, bucket: &str, ip: IpAddr) -> Result<()> {
    hit(app, bucket, &label(ip)).map_err(|wait| {
        audit_limit(app, bucket, ip, "");
        too_many(wait)
    })
}
/// Seconds until a locked-out address may try again, for the `Retry-After` header.
pub fn retry_after(app: &SharedApp, bucket: &str, ip: IpAddr) -> Option<u64> {
    app.guard.limiter.full(bucket, &label(ip))
}
/// Counts a request under any key (an agent, a device). `Err` is the number of seconds to wait.
pub fn hit(app: &SharedApp, bucket: &str, key: &str) -> Result<(), u64> {
    app.guard.limiter.hit(bucket, key)
}

fn too_many(wait: u64) -> Error {
    Error::new(429, "slow_down", format!("Too many attempts. Try again in {wait} seconds."))
}

/// 429 with `Retry-After`, audited.
fn slow_down(app: &SharedApp, bucket: &str, ip: IpAddr, path: &str, wait: u64) -> Response {
    audit_limit(app, bucket, ip, path);
    let headers = [(header::RETRY_AFTER, wait.to_string()), (header::CACHE_CONTROL, "no-store".into())];
    (headers, too_many(wait)).into_response()
}

fn audit_limit(app: &SharedApp, bucket: &str, ip: IpAddr, path: &str) {
    audit_refusal(app, ip, "rate_limited", path, &format!("{} rate limit", limits::canonical(bucket)));
}

/// Audit row for something refused before a caller was known. Secrets in a path are left out.
pub fn audit_refusal(app: &SharedApp, ip: IpAddr, action: &str, target: &str, detail: &str) {
    let entry = audit::Entry {
        origin: "http".into(),
        client: label(ip),
        destination: "crabwire".into(),
        action: action.into(),
        ..Default::default()
    };
    audit::record(app, entry.target(redact(target)).outcome("refused", detail));
}

/// JSON that must not be cached.
pub fn reply(status: u16, body: Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

// ---- Owner pages ----

/// Fields of a form-encoded body or query string.
#[derive(Debug, Default)]
pub struct Form(pub Vec<(String, String)>);

impl Form {
    pub fn parse(raw: &[u8]) -> Self {
        Self(url::form_urlencoded::parse(raw).into_owned().collect())
    }
    /// First value of a field, if it was sent.
    pub fn find(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    /// First value of a field, empty when absent.
    pub fn get(&self, name: &str) -> &str {
        self.find(name).unwrap_or_default()
    }
    pub fn repeats(&self, name: &str) -> bool {
        self.0.iter().filter(|(k, _)| k == name).count() > 1
    }
}

/// The signed-in owner looking at a page.
pub async fn page_owner(app: &SharedApp, parts: &Parts) -> Option<Owner> {
    let mut parts = parts.clone();
    parts.method = Method::GET;
    Owner::from_request_parts(&mut parts, app).await.ok()
}

/// Value of the `csrf` field in a form shown to this owner.
pub fn csrf_field(app: &SharedApp, owner: &Owner) -> String {
    util::b64url(app.sealer.seal(&csrf_context(owner), util::now().to_string().as_bytes()))
}

fn csrf_context(owner: &Owner) -> String {
    format!("form-csrf:{}", owner.label)
}

fn csrf_matches(app: &SharedApp, owner: &Owner, field: &str) -> bool {
    let made = util::b64url_decode(field).and_then(|raw| app.sealer.open(&csrf_context(owner), &raw).ok());
    let made = made.and_then(|raw| String::from_utf8(raw).ok()?.parse::<f64>().ok());
    made.is_some_and(|t| util::now() - t < 86_400.0)
}

/// The owner who submitted a form: checks the `Origin` header, the sign-in and the `csrf` field, in that order. The
/// field may hold a value from [`csrf_field`] or the session's own token from `/auth/session`.
pub async fn form_owner(app: &SharedApp, parts: &Parts, csrf: &str) -> Result<Owner, Response> {
    let ip = parts.extensions.get::<ClientIp>().map_or(NO_PEER, |c| c.0);
    let refuse = || {
        audit_refusal(app, ip, "auth_failure", parts.uri.path(), "csrf");
        reply(403, json!({"error": "csrf"}))
    };
    if !same_origin(&parts.headers, parts.extensions.get::<Origin>()) {
        return Err(refuse());
    }
    let Some(owner) = page_owner(app, parts).await else {
        return Err(reply(401, json!({"error": "signed_out"})));
    };
    if csrf_matches(app, &owner, csrf) {
        return Ok(owner);
    }
    let mut parts = parts.clone();
    if let Ok(value) = HeaderValue::from_str(csrf) {
        parts.headers.insert("x-csrf-token", value);
    }
    Owner::from_request_parts(&mut parts, app).await.map_err(|_| refuse())
}

/// True unless an `Origin` header names something else than the public URL this request came in on.
pub fn same_origin(headers: &HeaderMap, origin: Option<&Origin>) -> bool {
    let expected = origin.and_then(|o| url::Url::parse(&o.0).ok()).map(|u| u.origin().ascii_serialization());
    headers.get_all(header::ORIGIN).iter().all(|v| v.to_str().ok() == expected.as_deref())
}

/// 303 to the sign-in page, which returns to this request afterwards.
pub fn sign_in_first(uri: &Uri) -> Response {
    let next = uri.path_and_query().map_or("/", |p| p.as_str());
    let next: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    let headers = [
        (header::LOCATION, format!("/login?next={next}")),
        (header::CACHE_CONTROL, "no-store".into()),
        (header::REFERRER_POLICY, "no-referrer".into()),
    ];
    (StatusCode::SEE_OTHER, headers).into_response()
}

// ---- Middleware ----

async fn guard(AppState(app): AppState<SharedApp>, mut req: Request, next: Next) -> Response {
    let started = Instant::now();
    let (method, uri) = (req.method().clone(), req.uri().clone());
    let path = uri.path();
    let trusted = app.guard.trusted.get_or_init(|| address::trusted_networks(&app.cfg));
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let ip = address::client_ip(peer, req.headers(), trusted);
    let browser = accepts_html(req.headers());
    let locale = locale::negotiate(req.headers(), uri.query(), app.cfg.str("locale"));
    let origin = address::base_for(&app, req.headers(), &uri);
    let https = origin.as_ref().is_some_and(|o| o.starts_with("https:"));
    let oversized = Arc::new(AtomicBool::new(false));

    req.extensions_mut().insert(ClientIp(ip));
    req.extensions_mut().insert(locale);
    if let Some(base) = origin {
        req.extensions_mut().insert(Origin(base));
    }
    let mut res = match admit(&app, req, ip, &oversized) {
        // A panic in a handler must not cost the client its connection.
        Ok(req) => AssertUnwindSafe(next.run(req)).catch_unwind().await.unwrap_or_else(|_| {
            tracing::error!(%method, path = redact(path), "handler panicked");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }),
        Err(refusal) => *refusal,
    };
    if oversized.load(Ordering::Relaxed) {
        res = too_large(&app, ip, path, body_limit(&method, &uri));
    } else if res.status() == StatusCode::INTERNAL_SERVER_ERROR {
        res = failure(&app, path, browser);
    } else if browser && !is_machine(path) && res.extensions().get::<Unmatched>().is_some() {
        res = message(&app, StatusCode::NOT_FOUND, "Nothing here", "This address does not lead to a page.");
    }
    decorate(res.headers_mut(), path);
    if let Some(lang) = locale::requested(uri.query()) {
        let secure = if https { "; Secure" } else { "" };
        let cookie = format!("{}={lang}; Path=/; Max-Age=31536000; SameSite=Lax{secure}", locale::COOKIE);
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            res.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    let ms = started.elapsed().as_millis() as u64;
    tracing::info!(target: "access", ip = label(ip), %method, path = redact(path), status = res.status().as_u16(), ms);
    res
}

/// Everything that can refuse a request before it is routed.
fn admit(app: &SharedApp, req: Request, ip: IpAddr, oversized: &Arc<AtomicBool>) -> Result<Request, Box<Response>> {
    let (mut parts, mut body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let limit = body_limit(&parts.method, &parts.uri);
    let declared = parts.headers.get(header::CONTENT_LENGTH).map(|v| v.to_str().ok().and_then(|v| v.parse().ok()));
    let known = body.size_hint().exact();
    if declared.is_some_and(|n: Option<u64>| n.is_none_or(|n| n > limit)) || known.is_some_and(|n| n > limit) {
        return Err(Box::new(too_large(app, ip, &path, limit)));
    }
    if known.is_none() {
        body = capped(body, limit, oversized.clone());
    }
    let bucket = match (&parts.method, path.as_str()) {
        (&Method::POST, "/register") => Some("register"),
        (&Method::POST, "/token") => Some("token"),
        (&Method::GET | &Method::HEAD | &Method::POST, "/authorize") => Some("authorize"),
        _ => None,
    };
    if let Some(bucket) = bucket {
        app.guard.limiter.hit(bucket, &label(ip)).map_err(|wait| Box::new(slow_down(app, bucket, ip, &path, wait)))?;
    }
    if is_updating(app) && path != "/healthz" {
        let headers = [(header::RETRY_AFTER, "10")];
        return Err(Box::new((headers, reply(503, json!({"error": "update_in_progress"}))).into_response()));
    }
    let serves_mcp = || app.blocks().values().any(|b| b.cfg().kind == "mcp");
    if matches!(path.as_str(), "/inbox/poll" | "/inbox/events") || (bearer::is_mcp(&path) && serves_mcp()) {
        let caller = bearer::gate(app, &parts).map_err(Box::new)?;
        parts.extensions.insert(caller);
    } else if !path.starts_with("/companion/")
        && matches!(credential(&parts.headers), Credential::Token(t) if t.starts_with("cwd_"))
    {
        return Err(Box::new(bearer::refuse_device_key(app, ip, &path)));
    }
    Ok(Request::from_parts(parts, body))
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Largest request body in bytes.
fn body_limit(method: &Method, uri: &Uri) -> u64 {
    match uri.path() {
        "/companion/results" => 16 * MIB,
        // The largest payload that GitHub sends.
        "/github/webhook" if method == Method::POST => 25 * MIB,
        "/companion/update-status" | "/auth/setup" => KIB,
        "/companion/emit" if uri.query() == Some("kind=memory.sync") => 128 * KIB + 256,
        "/companion/emit" => 16 * KIB + 256,
        "/api/memory/import" if method == Method::POST => 50 * MIB + 64 * KIB,
        // A 2 MiB picture in base64 inside a JSON object.
        p if method == Method::POST && p.starts_with("/api/bot-identities/") => 3 * MIB,
        p if method == Method::PUT && p.starts_with("/files/put/") => 20_000 * MIB,
        p if bearer::is_mcp(p) => 16 * MIB,
        _ => MIB,
    }
}

/// Ends a body of unknown length with an error once it passes the limit, and notes that it did.
fn capped(body: Body, limit: u64, oversized: Arc<AtomicBool>) -> Body {
    let mut left = limit;
    Body::from_stream(body.into_data_stream().map(move |chunk| -> Result<Bytes, axum::BoxError> {
        let chunk = chunk?;
        left = left.checked_sub(chunk.len() as u64).ok_or_else(|| {
            oversized.store(true, Ordering::Relaxed);
            "request body too large"
        })?;
        Ok(chunk)
    }))
}

fn too_large(app: &SharedApp, ip: IpAddr, path: &str, limit: u64) -> Response {
    let text = format!("request bodies are limited to {limit} bytes");
    let action = match path {
        p if p.starts_with("/hooks/") || p == "/github/webhook" => Some("webhook"),
        p if p.starts_with("/companion/") => Some("companion_refused"),
        _ => None,
    };
    if let Some(action) = action.filter(|a| hit(app, "large body audit", &format!("{a} {}", label(ip))).is_ok()) {
        audit_refusal(app, ip, action, path, &text);
    }
    reply(413, json!({"error": "request_too_large", "error_description": text}))
}

/// The answer to an internal failure. Its cause is in the log only.
fn failure(app: &SharedApp, path: &str, browser: bool) -> Response {
    if is_machine(path) {
        reply(500, json!({"error": "internal_server_error"}))
    } else if browser {
        let text = "The request failed on the server. Try again; if it keeps failing, look at the server log.";
        message(app, StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong", text)
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
    }
}

fn is_machine(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || bearer::is_mcp(path)
}

fn accepts_html(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::ACCEPT).iter().filter_map(|v| v.to_str().ok());
    values.any(|v| v.to_ascii_lowercase().contains("text/html"))
}

/// Fills in security headers a handler did not set itself.
fn decorate(headers: &mut HeaderMap, path: &str) {
    fn fill(headers: &mut HeaderMap, defaults: &[(HeaderName, &'static str)]) {
        for (name, value) in defaults {
            headers.entry(name).or_insert(HeaderValue::from_static(value));
        }
    }
    const PRIVATE: &[&str] = &["/api/", "/auth/", "/login", "/authorize", "/token", "/register", "/revoke", "/healthz"];
    let html = headers.get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    fill(headers, &[(header::X_CONTENT_TYPE_OPTIONS, "nosniff"), (header::REFERRER_POLICY, "same-origin")]);
    if html || PRIVATE.iter().any(|p| path.starts_with(p)) {
        fill(headers, &[(header::CACHE_CONTROL, "no-store")]);
    }
    if html {
        const CSP: &str = "frame-ancestors 'none'; base-uri 'none'; object-src 'none'";
        let robots = HeaderName::from_static("x-robots-tag");
        fill(headers, &[(header::X_FRAME_OPTIONS, "DENY"), (header::CONTENT_SECURITY_POLICY, CSP)]);
        fill(headers, &[(robots, "noindex, nofollow")]);
        headers.append(header::VARY, HeaderValue::from_static("Accept-Language, Cookie"));
    }
}

/// The path as it may appear in a log: links and hook addresses that carry a secret are cut.
fn redact(path: &str) -> String {
    for prefix in ["/claim/", "/routines/claim/", "/claims/", "/hooks/muse/", "/grant/"] {
        if path.starts_with(prefix) {
            return format!("{prefix}[redacted]");
        }
    }
    // `/hooks/<id>/<secret>` of path-authenticated hooks.
    match path.strip_prefix("/hooks/").and_then(|rest| rest.split_once('/')) {
        Some((id, _)) => format!("/hooks/{id}/[redacted]"),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod tests;
