//! Copies of watched events for the owner's own receivers: a durable queue per sink, signing, and managed keys.

use super::{
    Hub,
    config::{Signature, Sink},
    event::Event,
    message::Message,
    seconds,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        access, audit, claims,
        delivery::{self, Signing},
        notices,
    },
    types::*,
    util,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use url::Url;

const QUEUE: i64 = 1000;
const KEEP_S: f64 = 2.0 * 86_400.0;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_WAIT: f64 = 60.0;
const MAX_OVERLAP: i64 = 2_592_000;

const RECEIVER_MISSING: &str = "receiver_missing";
const SECRET_MISSING: &str = "signing_secret_missing";
const DESTINATION_CHANGED: &str = "destination_changed";
const OVERFLOW: &str = "overflow";
const REJECTED: &str = "rejected";
const EXHAUSTED: &str = "exhausted";

fn advice(problem: &str) -> &'static str {
    match problem {
        RECEIVER_MISSING => "has no usable address. Set its url or the variable named in url_env.",
        SECRET_MISSING => "has no usable signing secret. Save it, or make one with github_sink_secret.",
        DESTINATION_CHANGED => "has a new address. Events queued for the old one were not sent.",
        OVERFLOW => "is too far behind, so events were left out. Check its receiver.",
        REJECTED => "refused an event. Check its address and signature settings.",
        _ => "did not take an event after several attempts. Check its receiver.",
    }
}

/// A key this server made. It replaces `secret_env`.
#[derive(Clone, Serialize, Deserialize)]
struct ManagedKey {
    secret: String,
    created_at: f64,
    previous: Option<String>,
    previous_until: f64,
}

impl ManagedKey {
    /// Reserved credential name, so nobody can read it by name.
    fn name(sink: &str) -> String {
        format!("CRABWIRE_INTERNAL_GITHUB_SINK_{}", &util::sha256_hex(sink)[..32])
    }
    fn load(app: &SharedApp, sink: &str) -> Option<Self> {
        serde_json::from_str(&claims::internal_secret(app, &Self::name(sink))?).ok()
    }
    fn save(&self, app: &SharedApp, sink: &str) -> Result<()> {
        claims::store_secret(app, &Self::name(sink), &serde_json::to_string(self)?)
    }
    /// The previous secret while both are used.
    fn overlap(&self) -> Option<&String> {
        self.previous.as_ref().filter(|_| self.previous_until > util::now())
    }
    fn secrets(&self) -> Vec<String> {
        std::iter::once(&self.secret).chain(self.overlap()).cloned().collect()
    }
}

/// `whsec_` and base64 of 24 to 64 bytes.
fn is_standard_key(secret: &str) -> bool {
    let key = secret.strip_prefix("whsec_").and_then(util::b64_decode);
    secret.len() <= 94 && key.is_some_and(|k| (24..=64).contains(&k.len()))
}

/// How one sink's bodies are signed now.
enum Signer {
    Instance(Signing),
    Stripe(String),
}

/// `None` when a secret that the settings ask for is missing or malformed.
fn signer(app: &SharedApp, sink: &Sink) -> Option<Signer> {
    let shared = || claims::secret(app, sink.secret_env.as_deref()?).map(|s| s.trim().to_string());
    match sink.signature {
        None => Some(Signer::Instance(Signing::V1a)),
        Some(Signature::Stripe) => shared().filter(|s| !s.is_empty()).map(Signer::Stripe),
        Some(Signature::Standard) => {
            if let Some(key) = ManagedKey::load(app, &sink.name) {
                return Some(Signer::Instance(Signing::Dual(key.secrets())));
            }
            if sink.secret_env.is_none() {
                return Some(Signer::Instance(Signing::V1a));
            }
            shared().filter(|s| is_standard_key(s)).map(|s| Signer::Instance(Signing::Dual(vec![s])))
        }
    }
}

struct Queued {
    seq: i64,
    delivery: String,
    destination: String,
    trust: Trust,
    body: String,
}

fn next(app: &SharedApp, sink: &str) -> Result<Option<Queued>> {
    app.store.with(|c| {
        let sql = "SELECT seq, delivery, destination, trust, body FROM github_sink_queue
                   WHERE sink=?1 AND body IS NOT NULL ORDER BY seq LIMIT 1";
        let read = |r: &rusqlite::Row| {
            let trust = Trust::parse(&r.get::<_, String>(3)?);
            Ok(Queued { seq: r.get(0)?, delivery: r.get(1)?, destination: r.get(2)?, trust, body: r.get(4)? })
        };
        Ok(c.query_row(sql, [sink], read).optional()?)
    })
}

/// Counts a delivery or a failure and keeps the last problem.
fn count(c: &rusqlite::Connection, sink: &str, problem: Option<&str>) -> Result<()> {
    let (delivered, failed) = (problem.is_none() as i64, problem.is_some() as i64);
    c.execute(
        "INSERT INTO github_sinks VALUES (?1,?2,?3,?4) ON CONFLICT(sink) DO UPDATE SET
             delivered=delivered+excluded.delivered, failed=failed+excluded.failed, problem=excluded.problem",
        params![sink, delivered, failed, problem],
    )?;
    Ok(())
}

fn stripe_signature(secret: &str, at: i64, body: &str) -> String {
    let mac = util::hmac_sha256(secret.as_bytes(), format!("{at}.{body}").as_bytes());
    format!("t={at},v1={}", hex::encode(mac))
}

/// Headers and body of one attempt.
fn signed(app: &SharedApp, sink: &Sink, signer: &Signer, item: &Queued) -> Result<(Vec<(String, String)>, String)> {
    let at = util::now() as i64;
    let mut body = item.body.clone();
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), "crabwire-GitHub".into()),
        ("idempotency-key".into(), item.delivery.clone()),
    ];
    match signer {
        Signer::Stripe(secret) => {
            headers.push(("webhook-id".into(), item.delivery.clone()));
            headers.push((sink.header().into(), stripe_signature(secret, at, &body)));
        }
        Signer::Instance(signing) => {
            if sink.in_body() {
                let inner = delivery::sign(app, signing, &item.delivery, at, body.as_bytes())?;
                let of = |name: &str| inner.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
                body = json!({
                    "webhook_id": item.delivery, "webhook_timestamp": at, "webhook_signature": of("webhook-signature"),
                    "webhook_key_id": of("webhook-key-id"), "payload": item.body,
                })
                .to_string();
            }
            headers.extend(delivery::sign(app, signing, &item.delivery, at, body.as_bytes())?);
        }
    }
    Ok((headers, body))
}

fn destination(url: &Url) -> String {
    util::sha256_hex(url.as_str())
}

impl Hub {
    fn sink_notice(&self, sink: &str) -> String {
        format!("github_sink:{}:{sink}", self.name())
    }

    fn sink_failed(&self, app: &SharedApp, sink: &str, problem: &'static str) {
        let data = json!({"block": self.name(), "sink": sink, "problem": problem});
        notices::raise(app, &self.sink_notice(sink), &format!("GitHub sink {sink} {}", advice(problem)), data);
    }

    /// Queues a copy of an event and starts the sink's worker.
    pub fn enqueue(self: &Arc<Self>, app: &SharedApp, sink: &Sink, ev: &Event, msg: &Message) -> Result<()> {
        let url = sink.url(app);
        let body = msg.sink_body(ev).to_string();
        let problem = app.store.tx(|tx| {
            tx.execute("DELETE FROM github_sink_queue WHERE body IS NULL AND at<?1", [util::now() - KEEP_S])?;
            let sql = "SELECT COUNT(*) FROM github_sink_queue WHERE sink=?1 AND body IS NOT NULL";
            let waiting: i64 = tx.query_row(sql, [&sink.name], |r| r.get(0))?;
            let problem = match &url {
                None => Some(RECEIVER_MISSING),
                Some(_) if waiting >= QUEUE => Some(OVERFLOW),
                Some(_) => None,
            };
            let new = tx.execute(
                "INSERT OR IGNORE INTO github_sink_queue (sink, delivery, at, destination, trust, body)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    sink.name,
                    ev.delivery,
                    util::now(),
                    url.as_ref().map(destination).unwrap_or_default(),
                    msg.sender.trust.as_str(),
                    problem.is_none().then_some(&body),
                ],
            )?;
            if new > 0 && problem.is_some() {
                count(tx, &sink.name, problem)?;
            }
            Ok(problem.filter(|_| new > 0))
        })?;
        if let Some(problem) = problem {
            self.sink_failed(app, &sink.name, problem);
        }
        self.pump(app, &sink.name);
        Ok(())
    }

    /// Starts the worker of a sink unless it runs.
    fn pump(self: &Arc<Self>, app: &SharedApp, sink: &str) {
        let Some(sink) = self.settings.sinks.get(sink).cloned().filter(|s| self.busy_sinks.enter(&s.name)) else {
            return;
        };
        let (hub, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            let name = &sink.name;
            while let Some(item) = hub.busy_sinks.next(name, || next(&app, name)) {
                let problem = hub.deliver(&app, &sink, &item).await.unwrap_or_else(|e| {
                    tracing::error!(sink = name, "GitHub sink: {e}");
                    Some(EXHAUSTED)
                });
                while let Err(e) = hub.settle(&app, name, item.seq, problem) {
                    tracing::error!(sink = name, "GitHub sink queue not written: {e}");
                    tokio::time::sleep(seconds(2.0)).await;
                }
            }
        });
    }

    fn settle(&self, app: &SharedApp, sink: &str, seq: i64, problem: Option<&'static str>) -> Result<()> {
        app.store.tx(|tx| {
            tx.execute("UPDATE github_sink_queue SET body=NULL WHERE seq=?1", [seq])?;
            count(tx, sink, problem)
        })?;
        match problem {
            Some(problem) => self.sink_failed(app, sink, problem),
            None => notices::clear(app, &self.sink_notice(sink)),
        }
        Ok(())
    }

    /// Resumes what was queued before the start. The queue of a sink that is gone is closed without sending.
    pub fn start_sinks(self: &Arc<Self>, app: &SharedApp) -> Result<()> {
        let waiting: Vec<String> = app.store.with(|c| {
            let mut q = c.prepare("SELECT DISTINCT sink FROM github_sink_queue WHERE body IS NOT NULL")?;
            Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
        })?;
        for sink in waiting {
            if self.settings.sinks.contains_key(&sink) {
                self.pump(app, &sink);
            } else {
                app.store.with(|c| {
                    Ok(c.execute("UPDATE github_sink_queue SET body=NULL WHERE sink=?1", [&sink]).map(drop)?)
                })?;
                notices::clear(app, &self.sink_notice(&sink));
            }
        }
        Ok(())
    }

    /// Sends one event, up to four times. Returns the problem that ended it.
    async fn deliver(&self, app: &SharedApp, sink: &Sink, item: &Queued) -> Result<Option<&'static str>> {
        let mut wait = 0.0;
        for step in [0.5, 1.0, 2.0, 0.0] {
            tokio::time::sleep(seconds(wait)).await;
            let Some(url) = sink.url(app) else { return Ok(Some(RECEIVER_MISSING)) };
            if destination(&url) != item.destination {
                return Ok(Some(DESTINATION_CHANGED));
            }
            let Some(signer) = signer(app, sink) else { return Ok(Some(SECRET_MISSING)) };
            if matches!(signer, Signer::Instance(_)) {
                delivery::log(app, &item.delivery, "sink", None, item.trust, item.body.as_bytes())?;
            }
            let (headers, body) = signed(app, sink, &signer, item)?;
            wait = step;
            match delivery::post(&app.net.api, url, headers, body.into_bytes(), TIMEOUT).await {
                Ok(res) if res.status().is_success() => return Ok(None),
                Ok(res) if res.status() == 429 || res.status().is_server_error() => {
                    wait = delivery::retry_after(res.headers()).unwrap_or(0.0).min(MAX_WAIT).max(step);
                }
                Ok(_) => return Ok(Some(REJECTED)),
                Err(e) => tracing::info!(sink = sink.name, "GitHub sink unreachable: {e:?}"),
            }
        }
        Ok(Some(EXHAUSTED))
    }

    pub fn sink_status(&self, app: &SharedApp, sink: &Sink) -> Result<Value> {
        let (delivered, failed, problem, pending) = app.store.with(|c| {
            let row: Option<(u64, u64, Option<String>)> = c
                .query_row("SELECT delivered, failed, problem FROM github_sinks WHERE sink=?1", [&sink.name], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let sql = "SELECT COUNT(*) FROM github_sink_queue WHERE sink=?1 AND body IS NOT NULL";
            let pending: u64 = c.query_row(sql, [&sink.name], |r| r.get(0))?;
            let (delivered, failed, problem) = row.unwrap_or_default();
            Ok((delivered, failed, problem, pending))
        })?;
        let signer = signer(app, sink);
        let missing = || signer.is_none().then(|| SECRET_MISSING.to_string());
        let problem =
            problem.or_else(|| sink.url(app).is_none().then(|| RECEIVER_MISSING.to_string())).or_else(missing);
        let signature = signer.as_ref().map(|_| match sink.signature {
            None => "v1a",
            Some(Signature::Standard) => "standard",
            Some(Signature::Stripe) => "stripe",
        });
        let mut out = json!({
            "delivered": delivered, "failed": failed, "problem": problem, "pending": pending,
            "signed": signer.is_some(), "signature": signature,
        });
        if let Some(Signer::Instance(_)) = signer {
            let headers = delivery::sign(app, &Signing::V1a, "", 0, b"")?;
            out["key_id"] = json!(headers.into_iter().find(|(n, _)| n == "webhook-key-id").map(|(_, v)| v));
        }
        let managed = ManagedKey::load(app, &sink.name).filter(|_| sink.signature == Some(Signature::Standard));
        let overlap = managed.as_ref().filter(|k| k.overlap().is_some());
        out["key_age_seconds"] = json!(managed.as_ref().map(|k| (util::now() - k.created_at).max(0.0) as u64));
        out["rotation_state"] = json!(match (&managed, overlap) {
            (None, _) => "unmanaged",
            (Some(_), None) => "stable",
            (Some(_), Some(_)) => "overlap",
        });
        out["previous_valid_until"] = json!(overlap.map(|k| k.previous_until));
        Ok(out)
    }

    /// `github_sink_secret`: shows the key state of a sink, or makes its first or next shared secret.
    pub fn sink_secret(&self, app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
        access::require_owner(who)?;
        let SecretArgs { name, action, overlap_s } = crate::types::args(args)?;
        let sink = self.settings.sinks.get(&name);
        let sink = sink.ok_or_else(|| Error::not_found(format!("There is no GitHub sink '{name}'.")))?;
        if !(0..=MAX_OVERLAP).contains(&overlap_s) {
            return Err(Error::invalid(format!("Use an overlap_s from 0 to {MAX_OVERLAP}.")));
        }
        if action == Action::Status {
            return self.sink_status(app, sink);
        }
        if sink.signature != Some(Signature::Standard) {
            return Err(Error::invalid(format!("Set signature: standard for sink '{name}' first.")));
        }
        let managed = ManagedKey::load(app, &name);
        let previous = match action {
            Action::Mint if managed.is_some() => {
                return Err(Error::conflict(format!("Sink '{name}' has a secret already. Use rotate to change it.")));
            }
            Action::Rotate => {
                let shared = || claims::secret(app, sink.secret_env.as_deref()?).filter(|s| is_standard_key(s.trim()));
                let old = managed.map(|k| k.secret).or_else(shared).map(|s| s.trim().to_string());
                let missing = || Error::conflict(format!("Sink '{name}' has no secret yet. Use mint to make one."));
                Some(old.ok_or_else(missing)?)
            }
            _ => None,
        };
        let secret = format!("whsec_{}", util::b64(util::random_bytes::<32>()));
        let now = util::now();
        let previous = previous.filter(|_| overlap_s > 0);
        let previous_until = if previous.is_some() { now + overlap_s as f64 } else { 0.0 };
        ManagedKey { secret: secret.clone(), created_at: now, previous, previous_until }.save(app, &name)?;
        audit::record(
            app,
            audit::Entry::by(who, self.name(), "sink_secret").target(&name).outcome("ok", action.name()),
        );
        let mut out = self.sink_status(app, sink)?;
        out["secret"] = secret.into();
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    #[default]
    Status,
    Mint,
    Rotate,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Mint => "mint",
            Self::Rotate => "rotate",
        }
    }
}

fn day() -> i64 {
    86_400
}

#[derive(Deserialize)]
struct SecretArgs {
    name: String,
    #[serde(default)]
    action: Action,
    #[serde(default = "day")]
    overlap_s: i64,
}
