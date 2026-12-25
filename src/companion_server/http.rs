//! `/companion/*`, `/pairing/companion` and the Muse hook route.

use super::{apps, device_caller, devices, devices::Row, events, frame, hub, hub::Failure, muse, pairing};
use crate::{
    Error, Result,
    app::SharedApp,
    core::audit,
    http::{guard, login::Owner},
    types::Caller,
    util,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::{Value, json};
use std::{convert::Infallible, net::SocketAddr, time::Duration};
use tokio::sync::mpsc;

const PROTOCOL: u64 = 1;
const MIN_PROTOCOL: u64 = 1;
const HEARTBEAT: Duration = Duration::from_secs(15);
const MIB: usize = 1 << 20;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/pairing/companion", post(mint))
        .route("/companion/pair", post(pair))
        .route("/companion/hello", get(check_key).post(hello))
        .route("/companion/events", get(events_stream))
        .route("/companion/results", post(results))
        .route("/companion/claims", post(claims))
        .route("/companion/emit", post(emit))
        .route("/companion/health", post(health))
        .route("/companion/update-status", post(update_status))
        .route("/companion/revoke", post(revoke))
        .route("/companion/{*rest}", any(unknown))
        .route("/hooks/muse/{token}/state", get(muse::poll))
}

pub fn json(status: u16, body: &Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = [(header::CACHE_CONTROL, "no-store"), (header::CONTENT_TYPE, "application/json")];
    (status, headers, body.to_string()).into_response()
}

pub fn retry_after(mut r: Response, seconds: u64) -> Response {
    r.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    r
}

/// Companion errors carry a sentence in `error`. Internal detail goes to the log only.
fn sentence(e: Error) -> Response {
    if e.status == 500 {
        tracing::error!(code = e.code, "{}", e.message);
        return json(500, &json!({"error": "Internal error."}));
    }
    json(e.status, &json!({"error": e.message}))
}

fn answer(done: Result<Value>) -> Response {
    done.map_or_else(sentence, |body| json(200, &body))
}
fn done(done: Result<()>) -> Response {
    answer(done.map(|()| json!({"ok": true})))
}

/// The address the guard resolved, else the socket peer.
pub fn client_ip(req: &Request) -> String {
    let guarded = req.extensions().get::<guard::ClientIp>().map(|ip| ip.0);
    let ip = guarded.or_else(|| req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()));
    ip.map_or_else(|| "-".into(), |ip| ip.to_string())
}

fn public_address(app: &SharedApp, req: &Request) -> Option<String> {
    req.extensions().get::<guard::Origin>().map(|o| o.0.clone()).or_else(|| app.cfg.public_url())
}

fn refusal(app: &SharedApp, ip: &str, detail: &str) {
    let who = Caller {
        agent: String::new(),
        client_id: ip.into(),
        origin: "companion".into(),
        ..Caller::system("companion")
    };
    let entry = audit::Entry::by(&who, "companion", "companion_refused");
    audit::record(app, entry.target("/companion").outcome("refused", detail));
}

async fn body(app: &SharedApp, req: Request, limit: usize) -> Result<Bytes, Response> {
    let ip = client_ip(&req);
    let declared = req.headers().get(header::CONTENT_LENGTH).map(|v| v.to_str().ok().and_then(|v| v.parse().ok()));
    let fits = declared.is_none_or(|size| size.is_some_and(|size: usize| size <= limit));
    let read = if fits { axum::body::to_bytes(req.into_body(), limit).await.ok() } else { None };
    read.ok_or_else(|| {
        refusal(app, &ip, "request_too_large");
        let text = format!("request bodies are limited to {limit} bytes");
        json(413, &json!({"error": "request_too_large", "error_description": text}))
    })
}

fn object(bytes: &[u8]) -> Result<Value> {
    let parsed = serde_json::from_slice(bytes).ok().filter(Value::is_object);
    parsed.ok_or_else(|| Error::invalid("Send a JSON object."))
}

/// Device authentication. A valid key works even from an address with too many wrong ones, because devices can share it.
fn authenticate(app: &SharedApp, ip: &str, headers: &HeaderMap) -> Result<Row, Response> {
    let value = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let key = value.split_once(' ').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")).map(|(_, k)| k.trim());
    let found = key.map_or(Ok(None), |key| devices::by_key(app, key)).map_err(sentence)?;
    found.ok_or_else(|| {
        let failures = &app.companion.key_failures;
        if let Some(wait) = failures.blocked(ip) {
            refusal(app, ip, "rate_limited");
            let text = "Too many requests with an invalid companion key. Try again later.";
            return retry_after(json(429, &json!({"error": "slow_down", "error_description": text})), wait);
        }
        failures.hit(ip);
        refusal(app, ip, "auth_failure");
        json(401, &json!({"error": "invalid_token", "error_description": "Use a valid companion key."}))
    })
}

/// Authenticates, then reads the body.
async fn admit(app: &SharedApp, req: Request, limit: usize) -> Result<(Row, Bytes), Response> {
    let device = authenticate(app, &client_ip(&req), req.headers())?;
    Ok((device, body(app, req, limit).await?))
}
async fn admit_object(app: &SharedApp, req: Request, limit: usize) -> Result<(Row, Value), Response> {
    let (device, bytes) = admit(app, req, limit).await?;
    Ok((device, object(&bytes).map_err(sentence)?))
}

/// `POST /pairing/companion`: only for an owner who signed in with a passkey, from this server's own pages.
async fn mint(State(app): State<SharedApp>, owner: Owner, headers: HeaderMap) -> Response {
    let origins = app.cfg.public_urls().into_iter().filter_map(|u| url::Url::parse(&u).ok());
    let origins: Vec<String> = origins.map(|u| u.origin().ascii_serialization()).collect();
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if !origin.is_some_and(|o| origins.iter().any(|known| known == o)) {
        return json(403, &json!({"error": "csrf"}));
    }
    match owner.used_passkey(&app) {
        Ok(true) => {}
        Ok(false) => return json(403, &json!({"error": "Sign in with a passkey to pair a companion."})),
        Err(e) => return e.into_response(),
    }
    answer(pairing::mint(&app, &owner.caller()))
}

async fn pair(State(app): State<SharedApp>, req: Request) -> Response {
    let ip = client_ip(&req);
    let failures = &app.companion.pair_failures;
    if let Some(wait) = failures.blocked(&ip) {
        return retry_after(json(429, &json!({"error": "Too many failed pairing attempts."})), wait);
    }
    let address = public_address(&app, &req);
    let bytes = match body(&app, req, MIB).await {
        Ok(bytes) => bytes,
        Err(response) => {
            failures.hit(&ip);
            return response;
        }
    };
    let paired = object(&bytes).and_then(|body| pairing::redeem(&app, &body, address.as_deref()));
    let who = Caller { agent: String::new(), client_id: ip.clone(), ..Caller::system("companion") };
    let entry = audit::Entry::by(&who, "companion", "companion_pair");
    match &paired {
        Ok(body) => audit::record(&app, entry.target(body["companion_id"].as_str().unwrap_or_default())),
        Err(e) => {
            failures.hit(&ip);
            audit::record(&app, entry.outcome("refused", e.code));
        }
    }
    answer(paired)
}

/// `GET /companion/hello`: a computer that wants to pair again asks whether its old key is still valid.
async fn check_key(State(app): State<SharedApp>, req: Request) -> Response {
    authenticate(&app, &client_ip(&req), req.headers()).map_or_else(|refusal| refusal, |_| done(Ok(())))
}

async fn hello(State(app): State<SharedApp>, req: Request) -> Response {
    let address = public_address(&app, &req);
    let (device, body) = match admit_object(&app, req, MIB).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let protocol = match body.get("protocol") {
        None => PROTOCOL,
        Some(v) if v.as_i64().is_some_and(|n| n < 0) => 0,
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => return sentence(Error::invalid("The protocol must be an integer.")),
        },
    };
    if protocol < MIN_PROTOCOL {
        let error = "Update the crabwire companion and start it again.";
        return json(426, &json!({"error": error, "protocol": PROTOCOL, "min_protocol": MIN_PROTOCOL}));
    }
    answer((|| {
        let declared = super::manifest::parse(&body)?;
        if !devices::hello(&app, &device_caller(&device, &device.id), &declared, address.as_deref())? {
            return Err(Error::unauthorized("Companion disconnected."));
        }
        let mut out = json!({"ok": true, "protocol": PROTOCOL, "min_protocol": MIN_PROTOCOL});
        if body.get("health_reports") == Some(&Value::Bool(true)) {
            out["problems"] = devices::problems(&app, &device.id)?.into();
        }
        Ok(out)
    })())
}

async fn events_stream(State(app): State<SharedApp>, req: Request) -> Response {
    let device = match authenticate(&app, &client_ip(&req), req.headers()) {
        Ok(device) => device,
        Err(response) => return response,
    };
    let (conn, rx) = app.companion.hub.connect(&device.id);
    let mut ping = tokio::time::interval(HEARTBEAT);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stream = Stream { app, device: device.id, conn, rx, ping, ended: false };
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream")),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (header::HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no")),
    ];
    let frames =
        futures::stream::unfold(stream, |mut s| async move { Some((Ok::<_, Infallible>(s.next().await?), s)) });
    (headers, Body::from_stream(frames)).into_response()
}

struct Stream {
    app: SharedApp,
    device: String,
    conn: String,
    rx: mpsc::UnboundedReceiver<hub::Signal>,
    ping: tokio::time::Interval,
    ended: bool,
}

impl Stream {
    async fn next(&mut self) -> Option<Bytes> {
        while !self.ended {
            tokio::select! {
                biased;
                _ = self.ping.tick() => {
                    // A database hiccup must not cut every device off.
                    if devices::touch(&self.app, &self.device).unwrap_or(true) {
                        return Some(hub::sse("ping", &json!({})));
                    }
                    self.app.companion.hub.revoke(&self.device);
                    return Some(self.revoked());
                }
                signal = self.rx.recv() => match signal? {
                    hub::Signal::Revoked => return Some(self.revoked()),
                    hub::Signal::Job(id) => if let Some(frame) = self.app.companion.hub.take(&id) {
                        return Some(frame);
                    },
                }
            }
        }
        None
    }

    fn revoked(&mut self) -> Bytes {
        self.ended = true;
        hub::sse("revoked", &json!({}))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.app.companion.hub.disconnect(&self.device, &self.conn);
        crate::core::targets::invalidate(&self.app);
    }
}

async fn results(State(app): State<SharedApp>, req: Request) -> Response {
    let (device, body) = match admit_object(&app, req, 16 * MIB).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    done(record_result(&app, &device, body).await)
}

async fn record_result(app: &SharedApp, device: &Row, mut body: Value) -> Result<()> {
    let malformed = || Error::invalid("Send job_id with either progress, or ok with a result object or an error text.");
    let id = body["job_id"].as_str().ok_or_else(malformed)?.to_string();
    if let Some(progress) = body.get("progress") {
        if !progress.is_object() || body.get("ok").is_some() {
            return Err(malformed());
        }
        let (capability, action) = app.companion.hub.job(&device.id, &id).ok_or_else(super::expired_job)?;
        let progress = body["progress"].take();
        return events::progress(app, device, capability, &action, progress).await.map_err(|e| {
            tracing::warn!("companion progress: {}", e.code);
            Error::internal("progress consumer failed")
        });
    }
    let hash = util::sha256_hex(body.to_string());
    let outcome = match (body["ok"].as_bool(), &body["result"], &body["error"]) {
        (Some(true), Value::Object(_), _) => Ok(body["result"].take()),
        (Some(false), _, Value::String(error)) => Err(Failure::Device(error.clone())),
        _ => return Err(malformed()),
    };
    if let Ok(result) = &outcome
        && let Some((capability, action)) = app.companion.hub.job(&device.id, &id)
        && (capability.as_str(), action.as_str()) != ("drop", "get")
        && result.to_string().len() > frame::MAX_RESULT
    {
        app.companion.hub.abort(&device.id, &id, Failure::TooLarge);
        return Err(hub::too_large());
    }
    match app.companion.hub.finish(&device.id, &id, hash, outcome) {
        hub::Finish::Recorded => Ok(()),
        hub::Finish::Conflict => Err(Error::conflict("Companion result already recorded.")),
        hub::Finish::Unknown => Err(super::expired_job()),
    }
}

async fn claims(State(app): State<SharedApp>, req: Request) -> Response {
    let (device, body) = match admit_object(&app, req, MIB).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let kind = body["kind"].as_str().unwrap_or_default();
    let claimed = claim(&app, &device, kind, &body);
    let mut entry =
        audit::Entry::by(&device_caller(&device, &device.id), "companion", "companion_claim").target(&device.id);
    entry.ref_ = kind.chars().filter(char::is_ascii_graphic).take(64).collect();
    audit::record(
        &app,
        match &claimed {
            Ok(_) => entry,
            Err(e) => entry.outcome("refused", e.code),
        },
    );
    answer(claimed)
}

fn claim(app: &SharedApp, device: &Row, kind: &str, body: &Value) -> Result<Value> {
    let id = body["job_id"].as_str().unwrap_or_default();
    let (capability, action) = app.companion.hub.job(&device.id, id).ok_or_else(super::expired_job)?;
    if !body["payload"].is_object() {
        return Err(Error::invalid("The payload must be a JSON object."));
    }
    let out = apps::claim(app, &capability, &action, kind)?;
    // The job may have ended while the answer was put together; then nobody is entitled to it.
    app.companion.hub.job(&device.id, id).ok_or_else(super::expired_job)?;
    Ok(out)
}

async fn emit(State(app): State<SharedApp>, req: Request) -> Response {
    let limit = if req.uri().query() == Some("kind=memory.sync") { 128 << 10 } else { 16 << 10 };
    let (device, body) = match admit_object(&app, req, limit + 256).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    match events::emit(&app, &device, &body).await {
        Ok((status, body)) => json(status, &body),
        Err(e) => sentence(e),
    }
}

async fn health(State(app): State<SharedApp>, req: Request) -> Response {
    match admit_object(&app, req, MIB).await {
        Ok((device, body)) => done(events::health(&app, &device, &body)),
        Err(response) => response,
    }
}

async fn update_status(State(app): State<SharedApp>, req: Request) -> Response {
    let (device, body) = match admit_object(&app, req, 1024).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    match events::update_status(&app, &device, &body).await {
        Err(e) if e.status == 429 => retry_after(sentence(e), app.companion.updates.blocked(&device.id).unwrap_or(1)),
        outcome => done(outcome),
    }
}

async fn revoke(State(app): State<SharedApp>, req: Request) -> Response {
    match admit(&app, req, MIB).await {
        Ok((device, _)) => done(devices::revoke(&app, &device_caller(&device, &device.id), &device.id).map(|_| ())),
        Err(response) => response,
    }
}

async fn unknown(State(app): State<SharedApp>, req: Request) -> Response {
    match authenticate(&app, &client_ip(&req), req.headers()) {
        Ok(_) => json(404, &json!({"error": "Not found."})),
        Err(response) => response,
    }
}
