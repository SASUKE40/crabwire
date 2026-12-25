//! Connection loop and job execution (sections 5 and 6).

use super::{
    api::{Api, Failure},
    probe::Enabled,
    problems::{Backoff, KNOWN, Pace, Problems},
    sse::Parser,
};
use crate::{
    Error, Result,
    companion::{
        caps::{self, Host},
        state::{Running, is_lower_hex},
    },
};
use futures::FutureExt;
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    panic::AssertUnwindSafe,
    pin::pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const PROTOCOL: i64 = 1;
const MAX_JOBS: usize = 4;
const REMEMBERED_JOBS: usize = 1024;
const RESULT_DELAYS: [f64; 5] = [0.0, 0.25, 1.0, 3.0, 10.0];
const STABLE_AFTER: f64 = 30.0;
const HEALTH_EVERY: f64 = 5.0;
const UNEXPECTED: &str = "The action failed on this computer.";
const UNAVAILABLE: &str = "This action is not available on this computer.";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Connection {
    Connecting,
    Connected,
    Reconnecting,
}

/// Why the companion stopped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum End {
    /// The server or the owner disconnected this device.
    Revoked,
    /// The server no longer accepts what this device declares.
    PairAgain,
    /// The server needs a newer companion.
    Outdated,
}

/// An event for the server: capability, kind, payload.
pub type Event = (String, String, Value);

/// State that outlives a connection.
struct Shared {
    api: Api,
    /// Given up at the end, because capabilities keep the [`Host`] for as long as the process lives.
    running: Mutex<Option<Running>>,
    pace: Pace,
    connection: Mutex<Connection>,
    problems: Problems,
    /// What capabilities said about themselves at the last look, by place in the list.
    unwell: Mutex<HashSet<(usize, &'static str)>>,
    revoked: CancellationToken,
    /// Cancelled when the companion ends for any reason.
    stop: CancellationToken,
}

impl Shared {
    fn connection(&self) -> Connection {
        *self.connection.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_connection(&self, connection: Connection) {
        *self.connection.lock().unwrap_or_else(PoisonError::into_inner) = connection;
        self.publish();
    }

    fn publish(&self) {
        if let Some(running) = &*self.running.lock().unwrap_or_else(PoisonError::into_inner) {
            running.publish(&format!("{:?}", self.connection()), &self.problems.current());
        }
    }

    fn problem(&self, key: &'static str, failed: bool) {
        if self.problems.set(key, failed) {
            self.publish();
        }
    }

    fn loop_problem(&self, name: &str, failed: bool) {
        if self.problems.set_loop(name, failed) {
            self.publish();
        }
    }

    /// Every authenticated call passes through here, so a 401 anywhere ends the program.
    fn check<T>(&self, result: Result<T, Failure>) -> Result<T, Failure> {
        if matches!(result, Err(Failure::Revoked)) {
            self.revoked.cancel();
        }
        result
    }

    /// Posts events nobody waits for, in order. One that fails is lost, as its sender accepted.
    async fn pump(&self, mut events: mpsc::Receiver<Event>) {
        while let Some((capability, kind, payload)) = events.recv().await {
            let _ = self.check(self.api.emit(&capability, &kind, &payload).await);
        }
    }

    /// Delivers a final result. The body is the same in every attempt because the server compares them.
    async fn deliver(&self, body: Vec<u8>) {
        for delay in RESULT_DELAYS {
            tokio::time::sleep(self.pace.secs(delay)).await;
            match self.check(self.api.post_bytes("results", body.clone()).await) {
                Ok(_) => return self.problem("result_post", false),
                Err(e) if !e.retryable() => return,
                Err(_) => {}
            }
        }
        self.problem("result_post", true);
    }
}

#[async_trait::async_trait]
impl Host for Shared {
    async fn emit(&self, capability: &str, kind: &str, payload: Value) -> Result<Value> {
        Ok(self.check(self.api.emit(capability, kind, &payload).await)?)
    }
}

/// The running job's line to the server.
struct JobLink {
    id: String,
    shared: Arc<Shared>,
}

#[async_trait::async_trait]
impl caps::Job for JobLink {
    async fn claim(&self, kind: &str) -> Result<Value> {
        let body = json!({"job_id": self.id, "kind": kind, "payload": {}});
        match self.shared.check(self.shared.api.post("claims", &body).await) {
            Ok(value) if value.is_object() => Ok(value),
            _ => Err(Error::upstream("The server did not grant what this action needs.")),
        }
    }

    async fn progress(&self, frame: Value) -> Result<()> {
        let body = json!({"job_id": self.id, "progress": frame});
        let result = self.shared.check(self.shared.api.post("results", &body).await);
        self.shared.problem("progress_post", result.is_err());
        Ok(result.map(drop)?)
    }
}

struct Job {
    id: String,
    capability: String,
    action: String,
    args: Value,
}

impl Job {
    fn parse(data: &str) -> Option<Self> {
        let mut job: Value = serde_json::from_str(data).ok()?;
        let args = job.get_mut("args").filter(|a| a.is_object())?.take();
        let text = |name: &str| job[name].as_str().map(str::to_string);
        let id = text("job_id")?;
        let hex = id.strip_prefix("cj_")?;
        (hex.len() == 32 && is_lower_hex(hex)).then_some(())?;
        Some(Self { capability: text("capability")?, action: text("action")?, id, args })
    }
}

/// The latest job ids; a job runs at most once per process.
#[derive(Default)]
struct Recent {
    order: VecDeque<String>,
    ids: HashSet<String>,
}

impl Recent {
    fn insert(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.into()) {
            return false;
        }
        self.order.push_back(id.into());
        if self.order.len() > REMEMBERED_JOBS
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        true
    }
}

pub struct Runner {
    shared: Arc<Shared>,
    caps: Arc<Vec<Enabled>>,
    declaration: Value,
    recent: Recent,
    slots: Arc<Semaphore>,
    /// Capability loops and running jobs; they end with the connection.
    tasks: JoinSet<()>,
}

/// Why one connection ended.
enum Ended {
    End(End),
    Retry,
}

impl From<Failure> for Ended {
    fn from(f: Failure) -> Self {
        if f == Failure::Revoked { Self::End(End::Revoked) } else { Self::Retry }
    }
}

impl Runner {
    pub fn new(api: Api, running: Running, caps: Vec<Enabled>, declaration: Value, pace: Pace) -> Self {
        let shared = Arc::new(Shared {
            api,
            running: Mutex::new(Some(running)),
            pace,
            connection: Mutex::new(Connection::Connecting),
            problems: Problems::default(),
            unwell: Mutex::default(),
            revoked: CancellationToken::new(),
            stop: CancellationToken::new(),
        });
        let slots = Arc::new(Semaphore::new(MAX_JOBS));
        Self { shared, caps: Arc::new(caps), declaration, recent: Recent::default(), slots, tasks: JoinSet::new() }
    }

    /// The connection for events that need an answer.
    pub fn host(&self) -> Arc<dyn Host> {
        self.shared.clone()
    }

    /// Runs until the server ends it or `stop` completes (`None`).
    pub async fn run(mut self, events: mpsc::Receiver<Event>, stop: impl Future<Output = ()>) -> Option<End> {
        let shared = self.shared.clone();
        shared.publish();
        let pump = tokio::spawn({
            let shared = shared.clone();
            async move { shared.stop.run_until_cancelled(shared.pump(events)).await }
        });
        let hooks = tokio::spawn({
            let (shared, caps) = (shared.clone(), self.caps.clone());
            async move { shared.stop.run_until_cancelled(receive_hooks(&shared, &caps)).await }
        });
        let end = tokio::select! {
            end = self.connect_forever() => Some(end),
            () = shared.revoked.cancelled() => Some(End::Revoked),
            () = stop => None,
        };
        shared.stop.cancel();
        self.tasks.shutdown().await;
        let _ = tokio::join!(pump, hooks);
        shared.running.lock().unwrap_or_else(PoisonError::into_inner).take();
        end
    }

    async fn connect_forever(&mut self) -> End {
        let mut backoff = Backoff::new(60.0);
        loop {
            let ended = self.connection(&mut backoff).await;
            self.tasks.shutdown().await;
            if let Ended::End(end) = ended {
                return end;
            }
            self.shared.set_connection(Connection::Reconnecting);
            tokio::time::sleep(self.shared.pace.secs(backoff.jittered())).await;
        }
    }

    /// One connection: hello, stream, jobs.
    async fn connection(&mut self, backoff: &mut Backoff) -> Ended {
        let reported = match self.hello().await {
            Ok(reported) => reported,
            Err(ended) => return ended,
        };
        let shared = self.shared.clone();
        let mut stream = match shared.api.events().await {
            Ok(stream) => stream,
            Err(e) => return e.into(),
        };
        shared.set_connection(Connection::Connected);
        self.start_loops(reported);
        let (mut parser, mut pings) = (Parser::default(), 0);
        loop {
            let Ok(Some(chunk)) = stream.chunk().await else { return Ended::Retry };
            let Ok(frames) = parser.feed(&chunk) else { return Ended::Retry };
            for frame in frames {
                match frame.event.as_deref() {
                    Some("ping") => {
                        pings += 1;
                        if pings > 1 {
                            backoff.reset();
                        }
                    }
                    Some("job") => {
                        let Some(job) = Job::parse(frame.data.as_deref().unwrap_or_default()) else { continue };
                        backoff.reset();
                        self.start_job(job);
                    }
                    Some("revoked") => return Ended::End(End::Revoked),
                    _ => {}
                }
            }
            while self.tasks.try_join_next().is_some() {}
        }
    }

    /// Returns the problems the server knows of, when it can take health reports.
    async fn hello(&self) -> Result<Option<Vec<String>>, Ended> {
        let mut body = self.declaration.clone();
        body["version"] = json!(env!("CARGO_PKG_VERSION"));
        body["protocol"] = json!(PROTOCOL);
        body["health_reports"] = json!(true);
        let reply = self.shared.api.send(Method::POST, "hello", Some(body.to_string().into_bytes())).await?;
        let status = reply.status.as_u16();
        if status == 401 {
            return Err(Ended::End(End::Revoked));
        }
        if status == 403 {
            return Err(Ended::End(End::PairAgain));
        }
        let ok = reply.status.is_success();
        if (ok || status == 426) && reply.body["min_protocol"].as_i64().is_some_and(|min| min > PROTOCOL) {
            return Err(Ended::End(End::Outdated));
        }
        if !ok {
            return Err(Ended::Retry);
        }
        let problems = reply.body["problems"].as_array();
        Ok(problems.map(|list| list.iter().filter_map(|p| p.as_str().map(str::to_string)).collect()))
    }

    fn start_loops(&mut self, reported: Option<Vec<String>>) {
        for index in 0..self.caps.len() {
            self.tasks.spawn(keep_running(self.shared.clone(), self.caps.clone(), index));
        }
        self.tasks.spawn(watch_health(self.shared.clone(), self.caps.clone()));
        if let Some(reported) = reported {
            let shared = self.shared.clone();
            self.tasks.spawn(async move {
                let ended = shared.problems.sync(&shared.api, shared.pace, reported).await;
                let _ = shared.check(Err::<(), _>(ended));
            });
        }
    }

    fn start_job(&mut self, job: Job) {
        if !self.recent.insert(&job.id) {
            return;
        }
        let (shared, caps, slots) = (self.shared.clone(), self.caps.clone(), self.slots.clone());
        self.tasks.spawn(async move {
            let link = JobLink { id: job.id.clone(), shared: shared.clone() };
            let outcome = {
                let Ok(_slot) = slots.acquire().await else { return };
                perform(&caps, &link, job).await
            };
            let id = link.id;
            let body = match outcome {
                Ok(result) => json!({"job_id": id, "ok": true, "result": result}),
                Err(error) => json!({"job_id": id, "ok": false, "error": error}),
            };
            // Detached: a dropped stream must not lose a finished result.
            tokio::spawn(async move {
                shared.stop.run_until_cancelled(shared.deliver(body.to_string().into_bytes())).await;
            });
        });
    }
}

/// Runs one action. Only a sentence written for people leaves the device.
async fn perform(caps: &[Enabled], link: &JobLink, job: Job) -> Result<Value, String> {
    let found = caps.iter().find(|c| c.id() == job.capability && c.has_action(&job.action));
    let Some(enabled) = found else { return Err(UNAVAILABLE.into()) };
    let call = AssertUnwindSafe(enabled.cap.invoke_job(&enabled.ctx, link, &job.action, job.args));
    match call.catch_unwind().await {
        Ok(Ok(result)) if result.is_object() => Ok(result),
        Ok(Err(e))
            if e.status != 500 && super::printable(&e.message) && (1..=200).contains(&e.message.chars().count()) =>
        {
            Err(e.message)
        }
        _ => Err(UNEXPECTED.into()),
    }
}

/// Keeps a capability's background loop alive for the length of a connection.
async fn keep_running(shared: Arc<Shared>, caps: Arc<Vec<Enabled>>, index: usize) {
    let enabled = &caps[index];
    let mut backoff = Backoff::new(60.0);
    loop {
        let mut run = pin!(AssertUnwindSafe(enabled.cap.run(enabled.ctx.clone())).catch_unwind());
        let result = tokio::select! {
            result = &mut run => result,
            () = tokio::time::sleep(shared.pace.secs(STABLE_AFTER)) => {
                shared.loop_problem(enabled.id(), false);
                backoff.reset();
                run.await
            }
        };
        if matches!(result, Ok(Ok(()))) {
            return shared.loop_problem(enabled.id(), false);
        }
        shared.loop_problem(enabled.id(), true);
        tokio::time::sleep(shared.pace.secs(backoff.wait())).await;
    }
}

/// Listens for local agent hooks for as long as the companion runs, so that subscriptions survive a reconnect.
#[cfg(unix)]
async fn receive_hooks(shared: &Shared, caps: &[Enabled]) {
    use crate::companion::hooks::socket::{Queue, Receiver};
    let Some(hooks) = caps.iter().find(|c| c.id() == "hooks") else { return };
    let memory_sync = hooks.ctx.settings["memory_sync"] != false;
    let mut backoff = Backoff::new(60.0);
    loop {
        if let Ok(receiver) = Receiver::bind(&hooks.ctx.dir, memory_sync) {
            shared.loop_problem("hook socket", false);
            let _ = receiver.run(Arc::new(Queue(caps::shared().clone()))).await;
        }
        shared.loop_problem("hook socket", true);
        tokio::time::sleep(shared.pace.secs(backoff.wait())).await;
    }
}

#[cfg(not(unix))]
async fn receive_hooks(_: &Shared, _: &[Enabled]) {}

/// Collects the problems capabilities find themselves: `code`, or all of `codes`. Keys the server does not take
/// stay on this device.
async fn watch_health(shared: Arc<Shared>, caps: Arc<Vec<Enabled>>) {
    loop {
        for (index, enabled) in caps.iter().enumerate() {
            let health = tokio::time::timeout(Duration::from_secs(10), enabled.cap.health(&enabled.ctx)).await;
            let health = health.unwrap_or(Value::Null);
            for (key, _) in KNOWN {
                let listed = health["codes"].as_array().is_some_and(|codes| codes.iter().any(|c| c == key));
                let failed = listed || health["code"] == key;
                let (changed, any) = {
                    let mut unwell = shared.unwell.lock().unwrap_or_else(PoisonError::into_inner);
                    let changed = if failed { unwell.insert((index, key)) } else { unwell.remove(&(index, key)) };
                    (changed, unwell.iter().any(|(_, k)| *k == key))
                };
                match key {
                    _ if !changed => {}
                    "capability_loop" => shared.loop_problem(&format!("{} watcher", enabled.id()), failed),
                    _ => shared.problem(key, any),
                }
            }
        }
        tokio::time::sleep(shared.pace.secs(HEALTH_EVERY)).await;
    }
}
