//! `POST /hooks/{id}`: who may post, what is accepted, and what the sender learns (docs/spec/30 C.5, C.6).

use super::{
    Hub, dispatch, message,
    message::Payload,
    store::{self, Added, Hook, Kind, NewDelivery},
    verify::{self, Failure, Request},
};
use crate::{
    Result,
    app::SharedApp,
    core::{audit, claims, conversations},
    http::guard::{self, ClientIp, label, reply},
    util,
};
use axum::{
    Extension,
    body::{Body, Bytes, to_bytes},
    extract::{Path, State, rejection::PathRejection},
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// Why a request was not taken. The sender sees `error`, the owner `reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub error: &'static str,
    pub reason: &'static str,
    pub retry_after: Option<u64>,
}

const DUPLICATE: &str = "duplicate delivery";

impl Refusal {
    fn new(status: u16, error: &'static str) -> Self {
        Self { status, error, reason: error, retry_after: None }
    }
    fn rate_limit(wait: u64) -> Self {
        Self { retry_after: Some(wait.max(1)), ..Self::new(429, "rate limit") }
    }
    fn duplicate() -> Self {
        Self::new(200, DUPLICATE)
    }
    pub fn is_duplicate(&self) -> bool {
        self.error == DUPLICATE
    }
    fn failed(failure: Failure) -> Self {
        let (status, error) = match failure {
            Failure::Path => (404, "unknown webhook"),
            _ => (401, "invalid signature"),
        };
        Self { reason: failure.reason(), ..Self::new(status, error) }
    }

    fn response(&self) -> Response {
        let body = match self.is_duplicate() {
            true => json!({"ok": true, "duplicate": true}),
            false => json!({"error": self.error}),
        };
        let mut response = reply(self.status, body);
        if let Some(wait) = self.retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait));
        }
        response
    }
}

/// An event that is stored and waits for dispatch.
pub struct Accepted {
    pub seq: i64,
    /// Id shown to the reader.
    pub delivery: String,
    pub handle: String,
}

pub async fn receive(
    State(app): State<SharedApp>,
    Extension(hub): Extension<Arc<Hub>>,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    path: Result<Path<HashMap<String, String>>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let path = path.map(|p| p.0).unwrap_or_default();
    let client = label(ip);
    let id = path.get("id").map(String::as_str).unwrap_or_default();
    let hook = match find(&app, &hub, id, &client) {
        Ok(hook) => hook,
        Err(refusal) => return refusal.response(),
    };
    let segment = path.get("secret").map(String::as_str);
    let taken = match to_bytes(body, hub.max_body).await {
        Ok(body) => accept(&app, &hub, &hook, &headers, segment, &body, &client),
        Err(e) => Err(refuse(&app, &hub, &hook, &client, unreadable(&e))),
    };
    match taken {
        Ok(_) => {
            tokio::spawn(dispatch::drain(app, hub, hook.id));
            reply(200, json!({"ok": true}))
        }
        Err(refusal) => refusal.response(),
    }
}

fn unreadable(e: &axum::Error) -> Refusal {
    // The limit is told only by the text of the cause; anything else is a broken connection.
    let causes = std::iter::successors(std::error::Error::source(e), |e| e.source());
    match causes.into_iter().any(|c| c.to_string().contains("length limit")) {
        true => Refusal::new(413, "body too large"),
        false => Refusal::new(400, "invalid body"),
    }
}

fn storage(e: &crate::Error) -> Refusal {
    tracing::error!("webhook intake: {e}");
    Refusal::new(503, "delivery storage unavailable")
}

/// The active incoming hook with this id. Guesses are counted by client.
fn find(app: &SharedApp, hub: &Hub, id: &str, client: &str) -> Result<Hook, Refusal> {
    let hex = id.strip_prefix("wh_").filter(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    let found = hex.map(|_| store::get(app, id)).transpose().map_err(|e| storage(&e))?.flatten();
    let refusal = match found {
        Some(hook) if hook.revoked_at.is_some() => {
            audit(app, hub, &hook.name, client, "refused", "revoked webhook");
            Refusal::new(410, "revoked webhook")
        }
        Some(hook @ Hook { kind: Kind::In(_), .. }) => return Ok(hook),
        _ => Refusal::new(404, "unknown webhook"),
    };
    Err(guard::hit(app, "webhook unknown", client).map_or_else(Refusal::rate_limit, |()| refusal))
}

fn audit(app: &SharedApp, hub: &Hub, hook: &str, client: &str, outcome: &str, detail: &str) {
    let entry = audit::Entry {
        origin: hub.block.clone(),
        source: message::sender_id(hook),
        client: client.into(),
        destination: hub.block.clone(),
        action: "webhook".into(),
        ..Default::default()
    };
    audit::record(app, entry.target(hook).outcome(outcome, detail));
}

/// Counts a refusal of a known hook and writes it down, without anything the request said.
fn refuse(app: &SharedApp, hub: &Hub, hook: &Hook, client: &str, refusal: Refusal) -> Refusal {
    if let Err(e) = store::count_refusal(app, &hook.id, refusal.reason) {
        tracing::error!("webhook refusal not counted: {e}");
    }
    if !refusal.is_duplicate() {
        audit(app, hub, &hook.name, client, "refused", refusal.reason);
    } else if guard::hit(app, "webhook duplicate audit", &format!("{}|{client}", hook.id)).is_ok() {
        audit(app, hub, &hook.name, client, "duplicate", refusal.reason);
    }
    refusal
}

/// Checks one request and stores its event. The caller starts dispatch.
pub fn accept(
    app: &SharedApp,
    hub: &Hub,
    hook: &Hook,
    headers: &HeaderMap,
    segment: Option<&str>,
    body: &Bytes,
    client: &str,
) -> Result<Accepted, Refusal> {
    take(app, hook, &Request { headers, segment, body }, client).map_err(|r| refuse(app, hub, hook, client, r))
}

fn take(app: &SharedApp, hook: &Hook, request: &Request, client: &str) -> Result<Accepted, Refusal> {
    let Kind::In(settings) = &hook.kind else { return Err(Refusal::new(404, "unknown webhook")) };
    let secrets = hook.secrets(app);
    match secrets.first() {
        Some(current) if verify::is_usable(settings.verify, current) => {}
        None if !claims::is_stored(app, &hook.secret_name()) => return Err(Refusal::new(503, "secret not set")),
        _ => return Err(Refusal::new(503, "secret unusable")),
    }
    let now_ms = (util::now() * 1000.0) as i64;
    let proof = verify::verify(settings, &secrets, request, now_ms).map_err(|failure| {
        let counted = guard::hit(app, "webhook", &format!("{}|{client}", hook.id));
        counted.map_or_else(Refusal::rate_limit, |()| Refusal::failed(failure))
    })?;
    let content_type = request.header(header::CONTENT_TYPE).unwrap_or_default();
    let payload = Payload::parse(content_type, request.body).ok_or(Refusal::new(400, "invalid body"))?;
    let request_id = if settings.verify.is_token() { request_id(request)? } else { None };

    let handle = conversations::new_handle();
    let sum = util::sha256_hex(request.body);
    let key = proof.key.or_else(|| request_id.as_ref().map(|id| format!("request:{id}")));
    let made_up = || format!("d_{}", if key.is_some() { &sum[..16] } else { handle.trim_start_matches("h_") });
    let delivery = proof.delivery.or_else(|| request_id.clone()).unwrap_or_else(made_up);
    let event = message::event_type(settings, &payload, request.header("sentry-hook-resource"));
    let added = store::add(
        app,
        NewDelivery {
            hook: &hook.id,
            key: key.as_deref(),
            strict: request_id.is_some(),
            body_sha256: &sum,
            handle: &handle,
            message: &message::render(&hook.name, settings, &payload, event, &delivery),
        },
    );
    match added.map_err(|e| storage(&e))? {
        Added::New(seq) => Ok(Accepted { seq, delivery, handle }),
        Added::Duplicate => Err(Refusal::duplicate()),
        Added::Conflict => Err(Refusal::new(409, "request id already used")),
        Added::Full => Err(Refusal { retry_after: Some(5), ..Refusal::new(503, "delivery queue full") }),
    }
}

/// `Idempotency-Key`, for schemes whose requests carry no identity of their own.
fn request_id(request: &Request) -> Result<Option<String>, Refusal> {
    let Some(value) = request.headers.get("idempotency-key") else { return Ok(None) };
    let id = value.to_str().map(str::trim).ok().filter(|id| verify::valid_delivery_id(id));
    id.map(|id| Some(id.to_string())).ok_or(Refusal::new(400, "invalid request id"))
}
