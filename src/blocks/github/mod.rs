//! GitHub: repository events in, comments and labels out (docs/spec/30-webhooks-github-routines.md part D).
//!
//! `POST /github/webhook` checks and stores a delivery and answers at once. One worker per repository then takes the
//! stored events in order ([`dispatch`]); copies for the owner's receivers go through [`sinks`]. The tools write
//! through [`api`] and note each change in [`ledger`], so its webhook does not come back as news.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::{App, SharedApp},
    config::BlockCfg,
    core::{claims, modes, notices},
    http::guard,
    types::*,
    util,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State as Shared,
    http::{HeaderMap, header::CONTENT_LENGTH},
    response::Response,
    routing::post,
};
use event::Event;
use ledger::Accepted;
pub use ledger::rename_agent;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

mod api;
mod config;
mod dispatch;
mod event;
mod ledger;
mod message;
mod sinks;
mod status;
#[cfg(test)]
mod tests;
mod tools;

/// Larger deliveries are read a few at a time: the signature can be checked only once the whole body is in memory.
const LARGE: u64 = 1024 * 1024;
static LARGE_READS: Semaphore = Semaphore::const_new(4);
/// GitHub gives up on a delivery after this time as well.
const READ_TIME: Duration = Duration::from_secs(10);

/// The server stops a body at the limit of this path.
async fn read_delivery(headers: &HeaderMap, body: Body) -> std::result::Result<Bytes, (u16, &'static str)> {
    let size = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let read = async {
        let _permit = match size {
            Some(size) if size <= LARGE => None,
            _ => Some(LARGE_READS.try_acquire().map_err(|_| (503, "too many large deliveries at once"))?),
        };
        axum::body::to_bytes(body, usize::MAX).await.map_err(|_| (400, "incomplete body"))
    };
    tokio::time::timeout(READ_TIME, read).await.unwrap_or(Err((408, "the body took too long")))
}

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_deliveries (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, at REAL NOT NULL, repo TEXT NOT NULL,
    handle TEXT NOT NULL,           -- reserved for the conversation
    event TEXT,                     -- extracted fields; null once it is finished
    bound TEXT,                     -- target and project of the first attempt
    counted INTEGER NOT NULL DEFAULT 0, turned INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS github_deliveries_open ON github_deliveries(repo, seq) WHERE event IS NOT NULL;
CREATE INDEX IF NOT EXISTS github_deliveries_at ON github_deliveries(at);
CREATE TABLE IF NOT EXISTS github_repos (repo TEXT PRIMARY KEY, placed_at REAL, unrouted_at REAL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS github_counts (name TEXT PRIMARY KEY, n INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS github_echoes (
    id INTEGER PRIMARY KEY, repo TEXT NOT NULL, kind TEXT NOT NULL, number INTEGER, value TEXT NOT NULL,
    account INTEGER, until REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS github_echoes_by_repo ON github_echoes(repo, kind, value);
CREATE TABLE IF NOT EXISTS github_sink_queue (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, sink TEXT NOT NULL, delivery TEXT NOT NULL, at REAL NOT NULL,
    destination TEXT NOT NULL,      -- hash of the receiver's address when the event was queued
    trust TEXT NOT NULL, body TEXT, -- null once it is settled
    UNIQUE (sink, delivery)
);
CREATE INDEX IF NOT EXISTS github_sink_queue_open ON github_sink_queue(sink, seq) WHERE body IS NOT NULL;
CREATE TABLE IF NOT EXISTS github_sinks (
    sink TEXT PRIMARY KEY, delivered INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0, problem TEXT
) WITHOUT ROWID;
";

/// Waits are counted in these, so that tests do not take minutes.
fn seconds(n: f64) -> Duration {
    Duration::from_secs_f64(if cfg!(test) { n / 50.0 } else { n })
}

/// Queues that have a worker now.
#[derive(Default)]
struct Busy(Mutex<HashSet<String>>);

impl Busy {
    /// True when the caller has to start the worker.
    fn enter(&self, queue: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(queue.into())
    }
    /// The next entry for the worker of `queue`; `None` ends the worker. Looking and leaving happen under one lock, so
    /// an entry added meanwhile starts a new worker.
    fn next<T>(&self, queue: &str, find: impl FnOnce() -> Result<Option<T>>) -> Option<T> {
        let mut busy = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let found = find().unwrap_or_else(|e| {
            tracing::error!(queue, "GitHub queue not read: {e}");
            None
        });
        if found.is_none() {
            busy.remove(queue);
        }
        found
    }
}

/// The parts shared by the endpoint, the workers and the tools.
struct Hub {
    cfg: BlockCfg,
    settings: config::Settings,
    busy_repos: Busy,
    busy_sinks: Busy,
    /// Held per repository while a tool writes to it.
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    api: api::State,
}

impl Hub {
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn webhook_secret(&self, app: &SharedApp) -> Option<String> {
        claims::secret(app, &self.settings.secret_env).filter(|s| !s.is_empty())
    }
    fn gate(&self, repo: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gates.lock().unwrap_or_else(|e| e.into_inner()).entry(repo.into()).or_default().clone()
    }
    /// Waits until no tool is writing to the repository.
    async fn settled(&self, repo: &str) {
        drop(self.gate(repo).lock_owned().await);
    }

    fn overflow_key(&self) -> String {
        format!("github_queue:{}", self.name())
    }

    fn receive(self: &Arc<Self>, app: &SharedApp, headers: &HeaderMap, body: &[u8]) -> Response {
        let refuse = |status, why: &str| {
            ledger::count_refused(app);
            guard::reply(status, json!({"error": why}))
        };
        let ok = || guard::reply(200, json!({"ok": true}));
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();

        let Some(secret) = self.webhook_secret(app) else { return refuse(503, "webhook secret unavailable") };
        let expected = format!("sha256={}", hex::encode(util::hmac_sha256(secret.as_bytes(), body)));
        if !util::ct_eq(header("x-hub-signature-256"), expected) {
            return refuse(401, "invalid signature");
        }
        let name = header("x-github-event");
        let supported = event::SUPPORTED.contains(&name);
        if !supported && name != "ping" {
            self.drop_event(app, &util::clip(name, 100), "unsupported event");
            return ok();
        }
        let Ok(payload) = serde_json::from_slice::<Value>(body) else { return refuse(400, "invalid JSON") };
        if !payload.is_object() {
            return refuse(400, "expected a JSON object");
        }
        if !supported {
            let zen = payload["zen"].as_str().map(|z| z.chars().take(500).collect::<String>());
            return guard::reply(200, json!({"ok": true, "zen": zen}));
        }
        let delivery = header("x-github-delivery");
        if !(1..=128).contains(&delivery.len()) || !delivery.bytes().all(|b| b.is_ascii_graphic()) {
            return refuse(400, "invalid delivery id");
        }
        let event = Event::read(name, delivery, &payload);
        match ledger::accept(app, &event) {
            Ok(Accepted::New) => {
                notices::clear(app, &self.overflow_key());
                self.drain(app, event.repo.as_deref().unwrap_or_default());
                ok()
            }
            Ok(Accepted::Duplicate) => ok(),
            Ok(Accepted::Full) => {
                let text = "Too many GitHub events wait to be handled, so new ones are refused. Check the server log, \
                            then use Redeliver in the webhook settings on GitHub.";
                notices::raise(app, &self.overflow_key(), text, json!({"block": self.name()}));
                refuse(503, "delivery queue full")
            }
            Err(e) => {
                tracing::error!("GitHub delivery not stored: {e}");
                refuse(503, "delivery storage unavailable")
            }
        }
    }
}

pub struct Github {
    hub: Arc<Hub>,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    if let Some(other) = app.cfg.blocks().iter().find(|b| b.kind == cfg.kind && b.name != cfg.name) {
        return Err(Error::invalid(format!(
            "blocks.{}: only one github block can be used, and blocks.{} is one too",
            cfg.name, other.name
        )));
    }
    let hub = Arc::new(Hub {
        settings: config::Settings::read(&cfg)?,
        cfg,
        busy_repos: Busy::default(),
        busy_sinks: Busy::default(),
        gates: Mutex::default(),
        api: api::State::default(),
    });
    modes::register_places(app, hub.name(), Arc::new(status::Repositories(hub.clone())));
    Ok(Arc::new(Github { hub }))
}

#[async_trait::async_trait]
impl Block for Github {
    fn cfg(&self) -> &BlockCfg {
        &self.hub.cfg
    }

    fn manifest(&self) -> Manifest {
        let s = &self.hub.settings;
        let prefix = self.hub.name().replace('-', "_");
        Manifest {
            id: self.hub.cfg.kind.clone(),
            title: "GitHub".into(),
            kind: "source",
            level: Level { out: None, in_: Some("webhook") },
            speaks: vec!["event"],
            tools: tools::TOOLS.iter().map(|t| format!("{prefix}_{t}")).collect(),
            needs: json!({
                "secrets": [s.secret_env, s.app_id_env, s.key_env, s.token_env],
                "network": [url::Url::parse(&s.api_url).ok().and_then(|u| u.host_str().map(str::to_string))],
            }),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        let hub = self.hub.clone();
        for repo in ledger::open_repos(&app)? {
            hub.drain(&app, &repo);
        }
        hub.start_sinks(&app)?;
        refresh_later(hub, &app);
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        self.hub.health(app, owner).unwrap_or_else(|e| {
            tracing::error!("GitHub status: {e}");
            json!({
                "configured": self.hub.is_configured(app), "online": false, "next_step": "See the server log.",
                "problems": ["The status cannot be read."],
            })
        })
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        let hub = self.hub.clone();
        let handler = async move |Shared(app): Shared<SharedApp>, headers: HeaderMap, body: Body| match read_delivery(
            &headers, body,
        )
        .await
        {
            Ok(body) => hub.receive(&app, &headers, &body),
            Err((status, why)) => {
                ledger::count_refused(&app);
                guard::reply(status, json!({"error": why}))
            }
        };
        Some(Router::new().route("/github/webhook", post(handler)))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let inside = who.auth == AuthKind::Internal;
        match tool {
            "__check_claim" if inside => {
                if let Some(values) = args["values"].as_object() {
                    self.hub.check_new(app, values).await?;
                }
                return Ok(json!({"ok": true}).into());
            }
            "__claimed" if inside => {
                self.hub.credential_changed(app)?;
                refresh_later(self.hub.clone(), app);
                return Ok(json!({"ok": true}).into());
            }
            _ => {}
        }
        let prefix = self.hub.name().replace('-', "_");
        let short = tool.strip_prefix(&prefix).and_then(|t| t.strip_prefix('_')).unwrap_or(tool);
        self.hub.call(app, who, short, args).await.map(Into::into)
    }

    /// Answers stay inside: what an agent says to `reply` is not written for the public. `github_reply` posts.
    async fn relay(&self, _app: &SharedApp, _origin: &Value, _reply: Reply, _from: &Value) -> Result<Value> {
        Ok(json!({"skipped": "github_reply posts answers"}))
    }

    async fn match_project(&self, app: &SharedApp, project: &Value) -> Result<Option<Value>> {
        self.hub.match_project(app, project)
    }

    async fn context(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Option<String>> {
        self.hub.context(app, who, project)
    }
}

/// Checks credentials in the background. The task holds the application only weakly before it works.
fn refresh_later(hub: Arc<Hub>, app: &SharedApp) {
    let app: std::sync::Weak<App> = Arc::downgrade(app);
    tokio::spawn(async move {
        let Some(app) = app.upgrade() else { return };
        if let Err(e) = hub.refresh(&app).await {
            tracing::warn!("GitHub credentials not checked: {e}");
        }
    });
}
