//! Webhook sinks: a durable queue of events for each sink, batches, signatures, retries and their notices.

use super::{
    Slack,
    config::{Sink, SinkSignature},
    events::payload,
    lock,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        access, audit, chat, claims,
        delivery::{self, Signing},
        notices,
    },
    net,
    types::*,
    util,
};
use regex::Regex;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::sync::Notify;
use url::{Host, Url};

const MAX_PENDING: u64 = 10_000;
const ATTEMPTS: u32 = 4;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PAUSE_S: f64 = 60.0;
/// A worker looks again after this long without being woken.
const IDLE_S: f64 = 60.0;

const BAD_URL: &str = "missing-or-invalid-destination-URL";
const BAD_SECRET: &str = "missing-or-invalid-signing-secret";
const BAD_HEADER: &str = "missing-or-invalid-header-value";
const MOVED: &str = "destination-changed";

/// One configured sink with its place in the queue.
pub struct Outlet {
    pub sink: Sink,
    /// `<block>/<workspace>/<name>/<ordinal>`.
    pub key: String,
    wake: Notify,
    /// Cause of the current problem.
    error: Mutex<Option<String>>,
}

impl Outlet {
    pub fn new(block: &str, sink: Sink) -> Arc<Self> {
        let key = format!("{block}/{}/{}/{}", sink.workspace, sink.name, sink.ordinal);
        Arc::new(Self { sink, key, wake: Notify::new(), error: Mutex::default() })
    }
}

type Headers = Vec<(String, String)>;

/// How the requests of a sink are signed.
enum Signer {
    /// Instance key, and shared secrets next to it if there are any.
    Standard(Vec<String>),
    Legacy(String),
    Stripe(String),
}

/// Everything that is needed to call a sink.
struct Ready {
    url: Url,
    headers: Headers,
    signer: Signer,
}

/// A signing secret that crabwire made.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Managed {
    secret: String,
    created_at: f64,
    previous: Option<String>,
    previous_until: Option<f64>,
}

impl Managed {
    fn previous(&self) -> Option<(&String, f64)> {
        self.previous.as_ref().zip(self.previous_until).filter(|(_, until)| util::now() < *until)
    }
}

fn managed_name(outlet: &Outlet) -> String {
    format!("CRABWIRE_INTERNAL_SLACK_SINK_{}", &util::sha256_hex(&outlet.key)[..24])
}

fn managed(app: &SharedApp, outlet: &Outlet) -> Option<Managed> {
    serde_json::from_str(&claims::internal_secret(app, &managed_name(outlet))?).ok()
}

fn is_standard_secret(secret: &str) -> bool {
    let key = secret.strip_prefix("whsec_").and_then(util::b64_decode);
    key.is_some_and(|key| (24..=64).contains(&key.len()))
}

/// Plain HTTP is for receivers on the same machine or network only.
fn destination(text: &str) -> Option<Url> {
    let url = Url::parse(text.trim()).ok().filter(|u| u.username().is_empty() && u.password().is_none())?;
    let near = match url.host()? {
        Host::Ipv4(ip) => !net::is_public(ip.into()),
        Host::Ipv6(ip) => !net::is_public(ip.into()),
        Host::Domain(name) => name == "localhost" || !name.contains('.'),
    };
    (url.scheme() == "https" || (url.scheme() == "http" && near)).then_some(url)
}

fn ready(app: &SharedApp, outlet: &Outlet) -> Result<Ready, &'static str> {
    let sink = &outlet.sink;
    let url = sink.url.clone().or_else(|| claims::secret(app, sink.url_env.as_deref()?));
    let url = url.as_deref().and_then(destination).ok_or(BAD_URL)?;
    let secret = || claims::secret(app, sink.secret_env.as_deref()?).filter(|s| !s.is_empty());
    let signer = match sink.signature {
        Some(SinkSignature::Stripe) => Signer::Stripe(secret().ok_or(BAD_SECRET)?),
        Some(SinkSignature::Standard) => {
            let secrets = match (managed(app, outlet), &sink.secret_env) {
                (Some(own), _) => {
                    let previous = own.previous().map(|(secret, _)| secret.clone());
                    std::iter::once(own.secret).chain(previous).collect()
                }
                (None, Some(_)) => vec![secret().filter(|s| is_standard_secret(s)).ok_or(BAD_SECRET)?],
                (None, None) => vec![],
            };
            Signer::Standard(secrets)
        }
        None if sink.secret_env.is_some() => Signer::Legacy(secret().ok_or(BAD_SECRET)?),
        None => Signer::Standard(vec![]),
    };
    let mut headers = vec![];
    for (name, env) in &sink.headers_env {
        let value = claims::secret(app, env).filter(|v| axum::http::HeaderValue::from_str(v).is_ok());
        headers.push((name.clone(), value.ok_or(BAD_HEADER)?));
    }
    Ok(Ready { url, headers, signer })
}

fn hmac_hex(secret: &str, at: i64, body: &[u8]) -> String {
    hex::encode(util::hmac_sha256(secret.as_bytes(), &[format!("{at}.").as_bytes(), body].concat()))
}

impl Ready {
    /// Signature headers for exactly these bytes.
    fn sign(&self, app: &SharedApp, sink: &Sink, id: &str, at: i64, body: &[u8]) -> Result<Headers> {
        let own = |(name, value): (&str, String)| (name.to_string(), value);
        Ok(match &self.signer {
            Signer::Standard(secrets) if secrets.is_empty() => delivery::sign(app, &Signing::V1a, id, at, body)?,
            Signer::Standard(secrets) => delivery::sign(app, &Signing::Dual(secrets.clone()), id, at, body)?,
            Signer::Legacy(secret) => {
                let signature = format!("v1={}", hmac_hex(secret, at, body));
                let headers = [
                    ("webhook-id", id.to_string()),
                    ("X-crabwire-Timestamp", at.to_string()),
                    ("X-crabwire-Signature", signature.clone()),
                    ("X-Switchboard-Timestamp", at.to_string()),
                    ("X-Switchboard-Signature", signature),
                ];
                headers.map(own).into()
            }
            Signer::Stripe(secret) => {
                let signature = format!("t={at},v1={}", hmac_hex(secret, at, body));
                [("webhook-id", id.to_string()), (sink.header.as_str(), signature)].map(own).into()
            }
        })
    }

    /// Body and headers of one attempt. The time in the signature is new each time; the payload never is.
    fn request(&self, app: &SharedApp, sink: &Sink, d: &Delivery) -> Result<(Headers, Vec<u8>)> {
        let (at, id) = (util::now() as i64, d.webhook_id());
        let mut body = d.body.clone().into_bytes();
        if sink.in_body {
            let inner = self.sign(app, sink, id, at, &body)?;
            let find = |name: &str| inner.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
            let signature = match &self.signer {
                Signer::Standard(_) => find("webhook-signature"),
                Signer::Legacy(_) => find("X-crabwire-Signature"),
                Signer::Stripe(_) => find(&sink.header),
            };
            let mut outer = json!({"webhook_id": id, "webhook_timestamp": at, "webhook_signature": signature});
            if let Some(key_id) = find("webhook-key-id") {
                outer["webhook_key_id"] = key_id.into();
            }
            outer["payload"] = d.body.as_str().into();
            body = outer.to_string().into_bytes();
        }
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Idempotency-Key".to_string(), d.key.clone()),
        ];
        headers.extend(self.sign(app, sink, id, at, &body)?);
        let taken: Vec<String> = headers.iter().map(|(name, _)| name.to_ascii_lowercase()).collect();
        headers.extend(self.headers.iter().filter(|(n, _)| !taken.contains(&n.to_ascii_lowercase())).cloned());
        Ok((headers, body))
    }
}

/// One request that is on its way, stored before the first attempt.
struct Delivery {
    id: i64,
    /// Idempotency key.
    key: String,
    body: String,
    /// Hash of the address it was made for.
    destination: String,
    attempts: u32,
    next_at: f64,
}

impl Delivery {
    fn webhook_id(&self) -> &str {
        self.key.splitn(3, ':').nth(2).unwrap_or(&self.key)
    }
}

/// What the worker has to do next.
enum Next {
    Send(Delivery),
    /// Seconds until something is due.
    Wait(f64),
}

fn hash(url: &Url) -> String {
    util::sha256_hex(url.as_str())
}

fn unsent(tx: &Transaction, key: &str) -> Result<Option<Delivery>> {
    let sql = "SELECT id, key, body, destination, attempts, next_at FROM slack_deliveries
               WHERE sink=?1 AND status='pending' ORDER BY id LIMIT 1";
    let read = |r: &rusqlite::Row| {
        Ok(Delivery {
            id: r.get(0)?,
            key: r.get(1)?,
            body: r.get(2)?,
            destination: r.get(3)?,
            attempts: r.get(4)?,
            next_at: r.get(5)?,
        })
    };
    Ok(tx.query_row(sql, [key], read).optional()?)
}

/// Takes the stored delivery that is not done yet, or makes one from waiting events.
fn next(app: &SharedApp, outlet: &Outlet, url: &Url) -> Result<Next> {
    let (sink, now) = (&outlet.sink, util::now());
    app.store.tx(|tx| {
        if let Some(d) = unsent(tx, &outlet.key)? {
            return Ok(if d.next_at > now { Next::Wait(d.next_at - now) } else { Next::Send(d) });
        }
        let rows: Vec<(i64, String, String, f64)> = {
            let mut q = tx.prepare(
                "SELECT seq, event_id, payload, at FROM slack_sink_events WHERE sink=?1 AND delivery IS NULL
                 ORDER BY seq LIMIT ?2",
            )?;
            let limit = if sink.coalesce_seconds > 0.0 { sink.max_batch } else { 1 };
            let read = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
            q.query_map(params![outlet.key, limit], read)?.collect::<rusqlite::Result<_>>()?
        };
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else { return Ok(Next::Wait(IDLE_S)) };
        let due = first.3 + sink.coalesce_seconds;
        if rows.len() < sink.max_batch && due > now {
            return Ok(Next::Wait(due - now));
        }
        let mut events: Vec<Value> = vec![];
        for (_, _, payload, _) in &rows {
            events.push(serde_json::from_str(payload)?);
        }
        let (id, body) = match events.as_mut_slice() {
            [one] => {
                let mut body = json!({"type": "slackgate.event"});
                if let (Some(body), Some(event)) = (body.as_object_mut(), one.as_object_mut()) {
                    body.append(event);
                }
                (first.1.clone(), body)
            }
            many => {
                let id = format!("batch:{}:{}:{}", first.1, last.1, many.len());
                let body = json!({"type": "slackgate.batch", "workspace": sink.workspace, "count": many.len(),
                                  "events": many});
                (id, body)
            }
        };
        let (key, body) = (format!("slackgate:{}:{id}", sink.workspace), body.to_string());
        tx.execute(
            "INSERT INTO slack_deliveries (sink, key, body, destination, status, attempts, next_at, event_id, updated_at)
             VALUES (?1,?2,?3,?4,'pending',0,?5,?6,?5)",
            params![outlet.key, key, body, hash(url), now, first.1],
        )?;
        let id = tx.last_insert_rowid();
        for (seq, ..) in &rows {
            tx.execute("UPDATE slack_sink_events SET delivery=?2 WHERE seq=?1", [*seq, id])?;
        }
        Ok(Next::Send(Delivery { id, key, body, destination: hash(url), attempts: 0, next_at: now }))
    })
}

/// How an attempt ended.
enum Attempt {
    Delivered,
    /// No use in trying again.
    Final(&'static str),
    Again(&'static str, Option<f64>),
}

async fn attempt(app: &SharedApp, outlet: &Outlet, ready: &Ready, d: &Delivery) -> Result<Attempt> {
    if d.destination != hash(&ready.url) {
        return Ok(Attempt::Final(MOVED));
    }
    let (headers, body) = ready.request(app, &outlet.sink, d)?;
    Ok(match delivery::post(&app.net.api, ready.url.clone(), headers, body, TIMEOUT).await {
        Ok(answer) => match answer.status().as_u16() {
            200..=299 => Attempt::Delivered,
            429 => Attempt::Again("rate-limited", delivery::retry_after(answer.headers())),
            500.. => Attempt::Again("unavailable", None),
            _ => Attempt::Final("rejected"),
        },
        Err(_) => Attempt::Again("unreachable", None),
    })
}

impl Slack {
    fn outlet_for<'a>(&'a self, workspace: &'a str) -> impl Iterator<Item = &'a Arc<Outlet>> {
        self.outlets.iter().filter(move |o| o.sink.workspace == workspace)
    }

    /// Queues an event for every sink that wants it. False when none took it.
    pub fn offer_to_sinks(&self, app: &SharedApp, event: &Value, target: Option<&Target>) -> Result<bool> {
        let payload = payload(event);
        let workspace = payload["workspace"].as_str().unwrap_or_default();
        if payload["kind"] == "dm" || payload["channel"].as_str().is_none_or(|c| c.starts_with('D')) {
            return Ok(false);
        }
        let mut taken = false;
        for outlet in self.outlet_for(workspace).filter(|o| wants(&o.sink, &payload, target)) {
            if let Err(cause) = ready(app, outlet) {
                self.problem(app, outlet, "setup", cause);
                continue;
            }
            self.solved(app, outlet, "setup");
            taken |= enqueue(app, &self.cfg.name, outlet, &payload)?;
            outlet.wake.notify_one();
        }
        Ok(taken)
    }

    /// Delivers one sink's queue until the process ends.
    pub async fn keep_delivering(self: Arc<Self>, app: SharedApp, outlet: Arc<Outlet>) {
        loop {
            let pause = match self.deliver_next(&app, &outlet).await {
                Ok(None) => continue,
                Ok(Some(pause)) => pause,
                Err(e) => {
                    tracing::warn!(sink = outlet.key, "sink queue: {e}");
                    IDLE_S
                }
            };
            let pause = Duration::from_secs_f64(pause.clamp(0.01, IDLE_S));
            let _ = tokio::time::timeout(pause, outlet.wake.notified()).await;
        }
    }

    /// Makes one attempt if something is due. Returns the pause until the next one, `None` when there is more to do.
    pub async fn deliver_next(&self, app: &SharedApp, outlet: &Outlet) -> Result<Option<f64>> {
        let ready = match ready(app, outlet) {
            Ok(ready) => ready,
            Err(cause) => {
                if queued(app, outlet)? > 0 {
                    self.problem(app, outlet, "setup", cause);
                }
                return Ok(Some(IDLE_S));
            }
        };
        let mut d = match next(app, outlet, &ready.url)? {
            Next::Wait(pause) => return Ok(Some(pause)),
            Next::Send(d) => d,
        };
        d.attempts += 1;
        match attempt(app, outlet, &ready, &d).await? {
            Attempt::Delivered => {
                finish(app, &d, "delivered", None)?;
                self.solved(app, outlet, "delivery");
            }
            Attempt::Again(cause, wait) if d.attempts < ATTEMPTS => {
                let pause = wait.unwrap_or_else(|| f64::from(1 << (d.attempts - 1))).min(MAX_PAUSE_S);
                let sql = "UPDATE slack_deliveries SET attempts=?2, next_at=?3, reason=?4, updated_at=?5 WHERE id=?1";
                let now = util::now();
                app.store.with(|c| Ok(c.execute(sql, params![d.id, d.attempts, now + pause, cause, now])?))?;
                return Ok(Some(pause));
            }
            Attempt::Again(cause, _) | Attempt::Final(cause) => {
                finish(app, &d, "failed", Some(cause))?;
                if self.problem(app, outlet, "delivery", cause) {
                    let sql = "UPDATE slack_deliveries SET reported=1 WHERE sink=?1 AND status='failed'";
                    app.store.with(|c| Ok(c.execute(sql, [&outlet.key])?))?;
                }
            }
        }
        Ok(None)
    }

    // ---- Notices ----

    fn notice_prefix(&self, outlet: &Outlet, what: &str) -> String {
        let sink = &outlet.sink;
        let ordinal = if sink.ambiguous { format!(":{}", sink.ordinal) } else { String::new() };
        format!("slack:sink:{}:{}{ordinal}:{what}:", sink.workspace, shown_name(&sink.name))
    }

    /// Tells the owner once about a cause. True when the notice is open.
    fn problem(&self, app: &SharedApp, outlet: &Outlet, what: &str, cause: &str) -> bool {
        *lock(&outlet.error) = Some(format!("{what}: {cause}"));
        let key = format!("{}{cause}", self.notice_prefix(outlet, what));
        let is_open = || open_keys(app).contains(&key);
        if !is_open() {
            let (workspace, name) = (&outlet.sink.workspace, shown_name(&outlet.sink.name));
            let why = cause.replace('-', " ");
            let text = match what {
                "setup" => format!("The Slack webhook sink {name} ({workspace}) cannot be used: {why}."),
                _ => format!("The Slack webhook sink {name} ({workspace}) did not take an event: {why}."),
            };
            notices::raise(app, &key, &text, json!({"workspace": workspace, "sink": name, "cause": cause}));
        }
        is_open()
    }

    fn solved(&self, app: &SharedApp, outlet: &Outlet, what: &str) {
        let mut error = lock(&outlet.error);
        if error.as_ref().is_some_and(|e| e.starts_with(what)) {
            *error = None;
        }
        drop(error);
        let prefix = self.notice_prefix(outlet, what);
        for key in open_keys(app).iter().filter(|key| key.starts_with(&prefix)) {
            notices::clear(app, key);
        }
    }

    // ---- Status and secrets ----

    /// Rows of `sink_status`.
    pub fn sink_status(&self, app: &SharedApp) -> Result<Vec<Value>> {
        self.outlets.iter().map(|outlet| self.one_status(app, outlet)).collect()
    }

    fn one_status(&self, app: &SharedApp, outlet: &Outlet) -> Result<Value> {
        let count = |status: &str| -> Result<u64> {
            let sql = "SELECT COUNT(*) FROM slack_sink_events e JOIN slack_deliveries d ON e.delivery=d.id
                       WHERE e.sink=?1 AND d.status=?2";
            app.store.with(|c| Ok(c.query_row(sql, [&outlet.key, status], |r| r.get(0))?))
        };
        let last = app.store.with(|c| {
            let sql = "SELECT event_id, reason, updated_at FROM slack_deliveries WHERE sink=?1 AND status='failed'
                       ORDER BY updated_at DESC, id DESC LIMIT 1";
            let read = |r: &rusqlite::Row| {
                Ok(json!({"event_id": r.get::<_, String>(0)?, "reason": r.get::<_, Option<String>>(1)?,
                          "updated_at": util::iso(r.get(2)?)}))
            };
            Ok(c.query_row(sql, [&outlet.key], read).optional()?)
        })?;
        let state = ready(app, outlet);
        let error = lock(&outlet.error).clone().or_else(|| state.as_ref().err().map(|cause| format!("setup: {cause}")));
        let mut out = json!({
            "workspace": outlet.sink.workspace, "name": outlet.sink.name, "configured": state.is_ok(),
            "queued": queued(app, outlet)?, "delivered": count("delivered")?, "failed": count("failed")?,
            "error": error, "last_failure": last, "coalesce_seconds": outlet.sink.coalesce_seconds,
            "ordinal": outlet.sink.ordinal,
        });
        if let (Some(out), Value::Object(signing)) = (out.as_object_mut(), signing_status(app, outlet)?) {
            out.extend(signing);
        }
        Ok(out)
    }

    /// Body of `slack_sink_secret`.
    pub fn sink_secret(&self, app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Args {
            workspace: String,
            name: String,
            #[serde(default)]
            action: String,
            #[serde(default = "day")]
            overlap_s: u32,
            #[serde(default)]
            ordinal: usize,
        }
        fn day() -> u32 {
            86_400
        }
        access::require_owner(who)?;
        let a: Args = crate::types::args(args)?;
        let wanted = |o: &&Arc<Outlet>| o.sink.name == a.name && o.sink.ordinal == a.ordinal;
        let outlet = self.outlet_for(&a.workspace).find(wanted);
        let outlet = outlet.ok_or_else(|| Error::not_found(format!("There is no sink '{}' there.", a.name)))?;
        if a.action.is_empty() || a.action == "status" {
            return signing_status(app, outlet);
        }
        if outlet.sink.signature != Some(SinkSignature::Standard) {
            return Err(Error::invalid("Set signature: standard for this sink first."));
        }
        if a.overlap_s > 2_592_000 {
            return Err(Error::invalid("overlap_s: use at most 2592000"));
        }
        let current = managed(app, outlet);
        let now = util::now();
        let (previous, previous_until) = match (a.action.as_str(), current) {
            ("mint", None) => (None, None),
            ("mint", Some(_)) => return Err(Error::conflict("This sink has a managed secret already. Use rotate.")),
            ("rotate", None) => return Err(Error::conflict("This sink has no managed secret yet. Use mint.")),
            ("rotate", Some(old)) => (Some(old.secret), Some(now + f64::from(a.overlap_s))),
            _ => return Err(Error::invalid("action: use status, mint or rotate")),
        };
        let secret = format!("whsec_{}", util::b64(util::random_bytes::<32>()));
        let made = Managed { secret: secret.clone(), created_at: now, previous, previous_until };
        claims::store_secret(app, &managed_name(outlet), &serde_json::to_string(&made)?)?;
        let action = format!("sink_secret.{}", a.action);
        let target = format!("{}/{}", a.workspace, a.name);
        audit::record(app, audit::Entry::by(who, &self.cfg.name, &action).target(target));
        let mut out = signing_status(app, outlet)?;
        out["secret"] = secret.into();
        Ok(out)
    }
}

/// `signed`, `signature`, `key_id`, `key_age_seconds`, `rotation_state` and `previous_valid_until`.
fn signing_status(app: &SharedApp, outlet: &Outlet) -> Result<Value> {
    let own = managed(app, outlet).filter(|_| outlet.sink.signature == Some(SinkSignature::Standard));
    let signature = match outlet.sink.signature {
        Some(SinkSignature::Standard) => "standard",
        Some(SinkSignature::Stripe) => "stripe",
        None if outlet.sink.secret_env.is_some() => "legacy",
        None => "v1a",
    };
    // The key id of the instance key is what a signature made with it says.
    let instance = if matches!(signature, "v1a" | "standard") {
        let headers = delivery::sign(app, &Signing::V1a, "status", 0, b"")?;
        headers.into_iter().find(|(name, _)| name == "webhook-key-id").map(|(_, id)| id)
    } else {
        None
    };
    let previous = own.as_ref().and_then(Managed::previous).map(|(_, until)| util::iso(until));
    let state = match (&own, &previous) {
        (None, _) => "unmanaged",
        (Some(_), None) => "stable",
        (Some(_), Some(_)) => "overlap",
    };
    Ok(json!({
        "signed": !matches!(ready(app, outlet), Err(BAD_SECRET)), "signature": signature, "key_id": instance,
        "key_age_seconds": own.as_ref().map(|m| (util::now() - m.created_at) as u64), "rotation_state": state,
        "previous_valid_until": previous,
    }))
}

fn open_keys(app: &SharedApp) -> Vec<String> {
    let open = notices::open(app).unwrap_or_default();
    open.iter().filter_map(|n| n["key"].as_str().map(str::to_string)).collect()
}

/// Names with unusual characters could imitate other notices, so they appear as a hash.
fn shown_name(name: &str) -> String {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]{1,64}$").unwrap());
    if PLAIN.is_match(name) { name.into() } else { util::sha256_hex(name)[..12].into() }
}

fn wants(sink: &Sink, payload: &Value, target: Option<&Target>) -> bool {
    let text = |key: &str| payload[key].as_str().unwrap_or_default();
    let kind = sink.kinds.as_ref().is_none_or(|kinds| kinds.iter().any(|k| k == text("kind")));
    let channel = sink.channels.as_ref().is_none_or(|channels| {
        let name = |c: &String| c.trim_start_matches('#').eq_ignore_ascii_case(text("channel_name"));
        channels.iter().any(|c| c == text("channel") || name(c))
    });
    let target = sink.targets.as_ref().is_none_or(|targets| {
        let is = |t: &Target, wanted: &String| {
            t.address.eq_ignore_ascii_case(wanted)
                || t.slugs.iter().any(|s| s.eq_ignore_ascii_case(wanted))
                || chat::slug_of(t).eq_ignore_ascii_case(wanted)
        };
        target.is_some_and(|t| targets.iter().any(|wanted| is(t, wanted)))
    });
    kind && channel && target
}

fn queued(app: &SharedApp, outlet: &Outlet) -> Result<u64> {
    let sql = "SELECT COUNT(*) FROM slack_sink_events e LEFT JOIN slack_deliveries d ON e.delivery=d.id
               WHERE e.sink=?1 AND (d.id IS NULL OR d.status='pending')";
    app.store.with(|c| Ok(c.query_row(sql, [&outlet.key], |r| r.get(0))?))
}

/// Stores an event for a sink. An event it has already counts as taken; a full queue takes nothing.
fn enqueue(app: &SharedApp, block: &str, outlet: &Outlet, payload: &Value) -> Result<bool> {
    let id = payload["id"].as_str().unwrap_or_default();
    app.store.tx(|tx| {
        let known = "SELECT 1 FROM slack_sink_events WHERE sink=?1 AND event_id=?2";
        if tx.query_row(known, [&outlet.key, id], |_| Ok(())).optional()?.is_some() {
            return Ok(true);
        }
        let waiting = "SELECT COUNT(*) FROM slack_sink_events e LEFT JOIN slack_deliveries d ON e.delivery=d.id
                       WHERE substr(e.sink, 1, length(?1)+1)=?1||'/' AND (d.id IS NULL OR d.status='pending')";
        if tx.query_row(waiting, [block], |r| r.get::<_, u64>(0))? >= MAX_PENDING {
            return Ok(false);
        }
        let sql = "INSERT INTO slack_sink_events (sink, event_id, payload, at) VALUES (?1,?2,?3,?4)";
        tx.execute(sql, params![outlet.key, id, payload.to_string(), util::now()])?;
        Ok(true)
    })
}

fn finish(app: &SharedApp, d: &Delivery, status: &str, reason: Option<&str>) -> Result<()> {
    let sql = "UPDATE slack_deliveries SET status=?2, reason=?3, attempts=?4, updated_at=?5 WHERE id=?1";
    app.store.with(|c| Ok(c.execute(sql, params![d.id, status, reason, d.attempts, util::now()])?)).map(drop)
}

/// Deletes settled deliveries after the retention time, except failures the owner was not told about.
pub fn prune(app: &SharedApp, block: &str, keep_s: f64) -> Result<()> {
    app.store.tx(|tx| {
        let own = "substr(sink, 1, length(?1)+1)=?1||'/'";
        tx.execute(
            &format!(
                "DELETE FROM slack_deliveries WHERE {own} AND updated_at<?2
                 AND (status='delivered' OR (status='failed' AND reported=1))"
            ),
            params![block, util::now() - keep_s],
        )?;
        let gone = "delivery IS NOT NULL AND delivery NOT IN (SELECT id FROM slack_deliveries)";
        tx.execute(&format!("DELETE FROM slack_sink_events WHERE {own} AND {gone}"), [block])?;
        Ok(())
    })
}
