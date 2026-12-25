//! Live state: open streams, running jobs, result receipts. Nothing here survives a restart.

use super::{devices, frame};
use crate::{Error, Result, app::SharedApp, util};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const MAX_QUEUED: usize = 32;
const MAX_WAKES: usize = 32;
const MAX_TIMEOUT_S: f64 = 900.0;
const MAX_RECEIPTS: usize = 1024;
const RECEIPT_TTL: Duration = Duration::from_secs(900);

#[derive(Default)]
pub struct Hub {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    live: HashMap<String, Live>,
    jobs: HashMap<String, Job>,
    receipts: HashMap<String, Receipt>,
    receipt_order: VecDeque<String>,
    /// Webhook routes registered on the current stream: agent to `(device, connection)`.
    routes: HashMap<String, (String, String)>,
}

struct Live {
    conn: String,
    tx: mpsc::UnboundedSender<Signal>,
}

/// What an open stream is told. A dropped sender means another stream took over.
pub enum Signal {
    Job(String),
    Revoked,
}

struct Job {
    device: String,
    conn: String,
    capability: String,
    action: String,
    /// The SSE frame; taken when it is sent.
    frame: Option<Bytes>,
    /// Agent of a `webhook.wake`; the route is checked again before sending.
    route: Option<String>,
    done: oneshot::Sender<Result<Value, Failure>>,
}

struct Receipt {
    device: String,
    hash: String,
    at: Instant,
}

/// Why a job ended without a result.
#[derive(Debug, Clone)]
pub enum Failure {
    Offline,
    Revoked,
    RouteMoved,
    TooLarge,
    /// Whatever the device sent as its error.
    Device(String),
}

impl Failure {
    fn into_error(self, device: &str) -> Error {
        match self {
            Self::Offline => offline(),
            Self::Revoked => Error::new(409, "companion_disconnected", "Companion disconnected."),
            Self::RouteMoved => Error::new(409, "route_moved", "The webhook route moved to another companion."),
            Self::TooLarge => too_large(),
            Self::Device(text) => {
                let fine = !text.is_empty() && text.chars().count() <= 200 && super::manifest::printable(&text);
                let text = if fine { frame::string(device, &text) } else { "Companion action failed.".into() };
                Error::new(502, "companion_error", text)
            }
        }
    }
}

pub fn offline() -> Error {
    Error::new(409, "companion_offline", "Companion offline.")
}
pub fn too_large() -> Error {
    Error::new(413, "result_too_large", "Companion output exceeds 1 MiB. Request less data.")
}
fn busy() -> Error {
    Error::new(429, "companion_busy", "Companion busy.")
}

/// One action to run on a device.
pub struct Call<'a> {
    pub device: &'a str,
    pub capability: &'a str,
    pub action: &'a str,
    pub args: Value,
    pub timeout_s: f64,
    pub route: Option<&'a str>,
}

/// Outcome of a posted final result.
#[derive(Debug, PartialEq)]
pub enum Finish {
    Recorded,
    Conflict,
    Unknown,
}

pub fn sse(event: &str, data: &Value) -> Bytes {
    format!("event: {event}\ndata: {data}\n\n").into()
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a stream. An older one of the same device ends and its jobs fail.
    pub fn connect(&self, device: &str) -> (String, mpsc::UnboundedReceiver<Signal>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let conn = util::token(12);
        let mut inner = self.lock();
        if let Some(old) = inner.live.insert(device.into(), Live { conn: conn.clone(), tx }) {
            inner.fail(&old.conn, Failure::Offline);
        }
        (conn, rx)
    }

    /// Ends a stream that closed by itself. Does nothing when another one replaced it already.
    pub fn disconnect(&self, device: &str, conn: &str) {
        let mut inner = self.lock();
        if inner.live.get(device).is_some_and(|l| l.conn == conn) {
            inner.live.remove(device);
        }
        inner.fail(conn, Failure::Offline);
    }

    pub fn revoke(&self, device: &str) {
        let mut inner = self.lock();
        if let Some(live) = inner.live.remove(device) {
            inner.fail(&live.conn, Failure::Revoked);
            let _ = live.tx.send(Signal::Revoked);
        }
    }

    /// Ends every stream so that devices reconnect, e.g. to a rebuilt application.
    pub fn close_all(&self) {
        let mut inner = self.lock();
        for live in std::mem::take(&mut inner.live).into_values() {
            inner.fail(&live.conn, Failure::Offline);
        }
    }

    /// Identifier of the device's open stream.
    pub fn conn(&self, device: &str) -> Option<String> {
        self.lock().live.get(device).map(|l| l.conn.clone())
    }

    /// Replaces the device's webhook routes for its current stream.
    pub fn set_routes(&self, device: &str, agents: &[String]) {
        let mut inner = self.lock();
        inner.routes.retain(|_, (d, _)| d != device);
        if let Some(conn) = inner.live.get(device).map(|l| l.conn.clone()) {
            for agent in agents {
                inner.routes.insert(agent.clone(), (device.into(), conn.clone()));
            }
        }
    }
    pub fn drop_route(&self, agent: &str) {
        self.lock().routes.remove(agent);
    }
    pub fn has_route(&self, device: &str, agent: &str) -> bool {
        self.lock().has_route(device, agent)
    }

    fn enqueue(&self, call: Call) -> Result<(String, oneshot::Receiver<Result<Value, Failure>>)> {
        let mut inner = self.lock();
        let live = inner.live.get(call.device).ok_or_else(offline)?;
        let (conn, tx) = (live.conn.clone(), live.tx.clone());
        let mine = || inner.jobs.values().filter(|j| j.device == call.device);
        if mine().filter(|j| j.frame.is_some()).count() >= MAX_QUEUED
            || call.route.is_some() && mine().filter(|j| j.route.is_some()).count() >= MAX_WAKES
        {
            return Err(busy());
        }
        let id = format!("cj_{}", hex::encode(util::random_bytes::<16>()));
        let data = json!({"job_id": id, "capability": call.capability, "action": call.action, "args": call.args});
        let (done, rx) = oneshot::channel();
        let job = Job {
            device: call.device.into(),
            conn,
            capability: call.capability.into(),
            action: call.action.into(),
            frame: Some(sse("job", &data)),
            route: call.route.map(str::to_string),
            done,
        };
        inner.jobs.insert(id.clone(), job);
        let _ = tx.send(Signal::Job(id.clone()));
        Ok((id, rx))
    }

    /// The frame of a queued job, or `None` when its caller gave up or its route moved.
    pub fn take(&self, id: &str) -> Option<Bytes> {
        let mut inner = self.lock();
        let job = inner.jobs.get(id)?;
        if job.route.as_deref().is_some_and(|agent| !inner.has_route(&job.device, agent)) {
            if let Some(job) = inner.jobs.remove(id) {
                let _ = job.done.send(Err(Failure::RouteMoved));
            }
            return None;
        }
        inner.jobs.get_mut(id)?.frame.take()
    }

    /// `(capability, action)` of a job this device is running.
    pub fn job(&self, device: &str, id: &str) -> Option<(String, String)> {
        let inner = self.lock();
        let job = inner.jobs.get(id).filter(|j| j.device == device)?;
        Some((job.capability.clone(), job.action.clone()))
    }

    /// Records a final result. `hash` identifies the whole request body, so a repeat can be told from a change.
    pub fn finish(&self, device: &str, id: &str, hash: String, outcome: Result<Value, Failure>) -> Finish {
        let mut inner = self.lock();
        if let Some(r) = inner.receipts.get(id).filter(|r| r.device == device && r.at.elapsed() < RECEIPT_TTL) {
            return if r.hash == hash { Finish::Recorded } else { Finish::Conflict };
        }
        if inner.jobs.get(id).is_none_or(|j| j.device != device) {
            return Finish::Unknown;
        }
        let Some(job) = inner.jobs.remove(id) else { return Finish::Unknown };
        if job.done.send(outcome).is_err() {
            return Finish::Unknown;
        }
        inner.receipts.insert(id.into(), Receipt { device: device.into(), hash, at: Instant::now() });
        inner.receipt_order.push_back(id.into());
        while inner.receipt_order.len() > MAX_RECEIPTS {
            if let Some(old) = inner.receipt_order.pop_front() {
                inner.receipts.remove(&old);
            }
        }
        Finish::Recorded
    }

    /// Fails a job without keeping a receipt.
    pub fn abort(&self, device: &str, id: &str, why: Failure) {
        let mut inner = self.lock();
        if inner.jobs.get(id).is_some_and(|j| j.device == device)
            && let Some(job) = inner.jobs.remove(id)
        {
            let _ = job.done.send(Err(why));
        }
    }
}

impl Inner {
    fn has_route(&self, device: &str, agent: &str) -> bool {
        match (self.routes.get(agent), self.live.get(device)) {
            (Some((d, conn)), Some(live)) => d == device && *conn == live.conn,
            _ => false,
        }
    }

    fn fail(&mut self, conn: &str, why: Failure) {
        let ids: HashSet<String> = self.jobs.iter().filter(|(_, j)| j.conn == conn).map(|(id, _)| id.clone()).collect();
        for job in ids.iter().filter_map(|id| self.jobs.remove(id)) {
            let _ = job.done.send(Err(why.clone()));
        }
    }
}

/// Removes the job when its caller stops waiting for any reason.
struct Waiting<'a> {
    hub: &'a Hub,
    id: String,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.hub.lock().jobs.remove(&self.id);
    }
}

/// Runs an action and waits for its final result.
pub async fn run(app: &SharedApp, call: Call<'_>) -> Result<Value> {
    if !(call.timeout_s > 0.0 && call.timeout_s <= MAX_TIMEOUT_S) {
        return Err(Error::invalid("Use a timeout above 0 and up to 900 seconds."));
    }
    let hub = &app.companion.hub;
    hub.conn(call.device).ok_or_else(offline)?;
    if !devices::has_action(app, call.device, call.capability, call.action)? {
        return Err(Error::new(404, "action_unavailable", "Companion action unavailable."));
    }
    let (device, timeout) = (call.device.to_string(), Duration::from_secs_f64(call.timeout_s));
    let (id, rx) = hub.enqueue(call)?;
    let _waiting = Waiting { hub, id };
    match tokio::time::timeout(timeout, rx).await {
        Err(_) => Err(Error::new(504, "companion_timeout", "Companion action timed out.")),
        Ok(Err(_)) => Err(offline()),
        Ok(Ok(Err(failure))) => Err(failure.into_error(&device)),
        Ok(Ok(Ok(value))) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call<'a>(device: &'a str, route: Option<&'a str>) -> Call<'a> {
        Call { device, capability: "notify", action: "show", args: json!({}), timeout_s: 1.0, route }
    }

    #[tokio::test]
    async fn queue_is_bounded_and_abandoned_jobs_leave_it() {
        let hub = Hub::default();
        assert_eq!(hub.enqueue(call("d", None)).unwrap_err().message, "Companion offline.");
        let (_conn, mut rx) = hub.connect("d");
        let mut jobs: Vec<_> = (0..MAX_QUEUED).map(|_| hub.enqueue(call("d", None)).unwrap()).collect();
        assert_eq!(hub.enqueue(call("d", None)).unwrap_err().message, "Companion busy.");
        let (gone, _) = jobs.remove(0);
        drop(Waiting { hub: &hub, id: gone.clone() });
        assert!(hub.enqueue(call("d", None)).is_ok());
        let Some(Signal::Job(first)) = rx.recv().await else { panic!() };
        assert_eq!(first, gone);
        assert!(hub.take(&first).is_none());
        let frame = hub.take(&jobs[0].0).unwrap();
        assert!(frame.starts_with(b"event: job\ndata: {\"job_id\":\"cj_") && frame.ends_with(b"}\n\n"));
    }

    #[tokio::test]
    async fn receipts_tell_repeats_from_changes() {
        let hub = Hub::default();
        let _rx = hub.connect("d");
        let finish = |id: &str, hash: &str, device: &str| hub.finish(device, id, hash.into(), Ok(json!({})));
        let (id, rx) = hub.enqueue(call("d", None)).unwrap();
        assert_eq!(finish(&id, "a", "other"), Finish::Unknown);
        assert_eq!(finish(&id, "a", "d"), Finish::Recorded);
        assert!(rx.await.unwrap().is_ok());
        assert_eq!(finish(&id, "a", "d"), Finish::Recorded);
        assert_eq!(finish(&id, "b", "d"), Finish::Conflict);
        for _ in 0..MAX_RECEIPTS {
            let (id, _rx) = hub.enqueue(call("d", None)).unwrap();
            assert_eq!(finish(&id, "a", "d"), Finish::Recorded);
        }
        assert_eq!(finish(&id, "a", "d"), Finish::Unknown);
    }

    #[tokio::test]
    async fn a_new_stream_replaces_the_old_one() {
        let hub = Hub::default();
        let (old, mut old_rx) = hub.connect("d");
        let (_, job) = hub.enqueue(call("d", None)).unwrap();
        let (new, mut new_rx) = hub.connect("d");
        assert!(matches!(job.await.unwrap(), Err(Failure::Offline)));
        assert!(matches!(old_rx.recv().await, Some(Signal::Job(_))));
        assert!(old_rx.recv().await.is_none());
        hub.disconnect("d", &old);
        assert_eq!(hub.conn("d"), Some(new));
        hub.revoke("d");
        assert!(matches!(new_rx.recv().await, Some(Signal::Revoked)));
        assert!(hub.conn("d").is_none());
    }

    #[test]
    fn a_wake_is_dropped_when_its_route_moved() {
        let hub = Hub::default();
        let _a = hub.connect("a");
        let _b = hub.connect("b");
        hub.set_routes("a", &["bot".into()]);
        let (id, _rx) = hub.enqueue(call("a", Some("bot"))).unwrap();
        hub.set_routes("b", &["bot".into()]);
        assert!(hub.take(&id).is_none());
        assert!(hub.has_route("b", "bot") && !hub.has_route("a", "bot"));
        let _b2 = hub.connect("b");
        assert!(!hub.has_route("b", "bot"));
    }

    #[test]
    fn device_errors_are_checked_and_framed() {
        let text = |s: &str| Failure::Device(s.into()).into_error("cmp_1").message;
        assert!(text(&"x".repeat(200)).contains("<<<crabwire-untrusted"));
        for bad in ["x".repeat(201), "a\nb".into(), String::new()] {
            assert_eq!(text(&bad), "Companion action failed.");
        }
    }
}
