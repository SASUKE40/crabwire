//! Slack (docs/spec/31-chat.md part B): messages come in through Socket Mode or polling, are routed by the shared chat
//! layer, and everything crabwire writes passes a gate that can ask the owner first.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::{BlockCfg, Config},
    core::{
        chat::{self, Health},
        targets, wakes,
    },
    http::login::Owner,
    types::*,
    util,
};
use axum::{
    Extension, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

mod api;
mod approvals;
mod claim;
mod config;
mod events;
mod gate;
mod identity;
mod intake;
mod persona;
mod pictures;
mod poll;
mod sinks;
mod socket;
#[cfg(test)]
mod tests;
mod tools;
mod transport;
mod workspace;

use config::Settings;
use pictures::Pictures;
use sinks::Outlet;
use workspace::Live;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS slack_cursors (
    block TEXT NOT NULL, workspace TEXT NOT NULL, channel TEXT NOT NULL, ts TEXT NOT NULL,
    PRIMARY KEY (block, workspace, channel)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS slack_events (
    seq INTEGER PRIMARY KEY, block TEXT NOT NULL, workspace TEXT NOT NULL, id TEXT NOT NULL, kind TEXT NOT NULL,
    agent TEXT,                     -- null: every agent with a grant; empty: only the owner
    payload TEXT NOT NULL, at REAL NOT NULL, UNIQUE (block, workspace, id)
);
CREATE INDEX IF NOT EXISTS slack_events_at ON slack_events(at);
CREATE TABLE IF NOT EXISTS slack_requests (
    id TEXT PRIMARY KEY, block TEXT NOT NULL, agent TEXT NOT NULL, write TEXT NOT NULL, reason TEXT,
    status TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL NOT NULL, decided_at REAL, decided_by TEXT,
    result TEXT NOT NULL DEFAULT 'null',
    card_state TEXT NOT NULL DEFAULT 'new',     -- new, sending, sent, failed, closed
    card_workspace TEXT, card_channel TEXT, card_ts TEXT, card_due REAL
);
CREATE INDEX IF NOT EXISTS slack_requests_status ON slack_requests(status, expires_at);
CREATE TABLE IF NOT EXISTS slack_sink_events (
    seq INTEGER PRIMARY KEY, sink TEXT NOT NULL, event_id TEXT NOT NULL, payload TEXT NOT NULL, at REAL NOT NULL,
    delivery INTEGER, UNIQUE (sink, event_id)
);
CREATE INDEX IF NOT EXISTS slack_sink_events_waiting ON slack_sink_events(sink, delivery);
CREATE TABLE IF NOT EXISTS slack_deliveries (
    id INTEGER PRIMARY KEY, sink TEXT NOT NULL, key TEXT NOT NULL, body TEXT NOT NULL, destination TEXT NOT NULL,
    status TEXT NOT NULL, attempts INTEGER NOT NULL, next_at REAL NOT NULL, event_id TEXT NOT NULL, reason TEXT,
    reported INTEGER NOT NULL DEFAULT 0, updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS slack_deliveries_status ON slack_deliveries(sink, status);
";

const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// When the targets were last read, and the blocks that could not be.
type Refreshed = (Option<f64>, Option<String>);

pub struct Slack {
    cfg: BlockCfg,
    set: Settings,
    api: api::Api,
    live: BTreeMap<String, Arc<Live>>,
    pictures: Arc<Pictures>,
    outlets: Vec<Arc<Outlet>>,
    refresh: Health,
    refreshed: Mutex<Refreshed>,
    /// Trigger ids of recent commands.
    triggers: Mutex<VecDeque<String>>,
    /// Serves the paths that do not name a block; only the first Slack block does.
    first: bool,
    me: Weak<Slack>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let slack = Slack::new(&app.cfg, cfg)?;
    chat::register(app, slack.clone());
    Ok(slack)
}

/// Slack writes that wait for the owner, as `GET /api/inbox` lists them under `pending_writes`.
pub fn pending_writes(app: &SharedApp) -> Result<Vec<Value>> {
    gate::pending(app)
}

/// The owner's decision about a pending write, for `POST /api/slack/requests/{id}/{approve|reject}`: `{id, status}`,
/// 409 `decision_refused` when it was settled before, 404 when there is no such request.
pub async fn decide(app: &SharedApp, who: &Caller, id: &str, approve: bool) -> Result<Value> {
    let request = gate::get(app, id)?.ok_or_else(|| Error::not_found("There is no such request."))?;
    let block = app.block(&request.block)?;
    let out = block.call_tool(app, who, "__decide", json!({"id": id, "approve": approve})).await?;
    Ok(out.structured)
}

impl Slack {
    fn new(root: &Config, cfg: BlockCfg) -> Result<Arc<Self>> {
        let set = Settings::parse(&cfg)?;
        let first = root.blocks().iter().find(|b| b.kind == cfg.kind).is_none_or(|b| b.name == cfg.name);
        let live = set.workspaces.values().map(|w| (w.label().to_string(), Arc::new(Live::new(w.clone())))).collect();
        let sinks = set.workspaces.values().flat_map(|w| w.sinks.clone());
        let outlets = sinks.map(|sink| Outlet::new(&cfg.name, sink)).collect();
        Ok(Arc::new_cyclic(|me| Self {
            api: api::Api::new(&set.api_url),
            live,
            pictures: Arc::new(Pictures::new(set.avatar_dirs.clone())),
            outlets,
            refresh: Health::default(),
            refreshed: Mutex::default(),
            triggers: Mutex::default(),
            first,
            me: me.clone(),
            set,
            cfg,
        }))
    }

    fn live(&self, label: &str) -> Result<&Arc<Live>> {
        self.live.get(label).ok_or_else(|| Error::not_found(format!("There is no Slack workspace '{label}'.")))
    }

    /// Agent that does the work of a target: the mailbox itself, a routine's agent, or the one agent of its block.
    fn agent_behind(&self, app: &SharedApp, address: &str) -> Option<String> {
        if let Some(name) = address.strip_prefix("agent:") {
            return Some(name.into());
        }
        if let Ok(Some(routine)) = wakes::routine_named(app, address) {
            return Some(routine.agent);
        }
        let provides = app.block(address.split(':').next()?).ok()?.manifest().provides;
        match provides["agents"].as_array()?.as_slice() {
            [one] => one["id"].as_str().map(str::to_string),
            _ => None,
        }
    }

    async fn refresh_targets(&self, app: &SharedApp) {
        let key = format!("{}:targets", self.cfg.name);
        let error = match targets::all(app, true).await {
            Ok((_, errors)) if errors.is_empty() => None,
            Ok((_, errors)) => Some(format!("not read: {}", errors.into_keys().collect::<Vec<_>>().join(", "))),
            Err(e) => {
                tracing::warn!("Slack targets: {e}");
                Some("not read".into())
            }
        };
        if error.is_none() {
            self.refresh.ok(app, &key);
        } else {
            self.refresh.failed(app, &key, "The target list for Slack");
        }
        // Monograms are drawn from the personas, so they exist once the targets are known.
        if let Ok(dir) = chat::Directory::load(app, &self.cfg).await {
            self.personas(&dir);
        }
        *lock(&self.refreshed) = (Some(util::now()), error);
    }

    async fn keep_refreshing(self: Arc<Self>, app: SharedApp) {
        loop {
            self.refresh_targets(&app).await;
            tokio::time::sleep(Duration::from_secs_f64(self.set.refresh_s)).await;
        }
    }

    async fn keep_pruning(self: Arc<Self>, app: SharedApp) {
        loop {
            let keep = self.set.retention_s;
            let pruned =
                events::prune(&app, &self.cfg.name, keep).and_then(|()| sinks::prune(&app, &self.cfg.name, keep));
            if let Err(e) = pruned {
                tracing::warn!("cleaning up Slack records: {e}");
            }
            tokio::time::sleep(PRUNE_EVERY).await;
        }
    }

    fn next_step(&self, app: &SharedApp) -> Option<String> {
        if self.live.is_empty() {
            return Some("Connect a Slack workspace: call connect with what=\"slack\".".into());
        }
        let missing: Vec<String> = self.live.values().flat_map(|live| live.missing_env(app)).collect();
        (!missing.is_empty()).then(|| format!("Set {}.", missing.join(", ")))
    }

    /// Status members that only this block has.
    fn own_status(&self, app: &SharedApp) -> Result<Map<String, Value>> {
        let of = |f: &dyn Fn(&Live) -> Value| -> Map<String, Value> {
            self.live.values().map(|live| (live.label().to_string(), f(live))).collect()
        };
        let agents: Map<String, Value> =
            self.set.agents.iter().map(|(name, grant)| (name.clone(), json!(grant.workspaces))).collect();
        let (refreshed_at, error) = lock(&self.refreshed).clone();
        let sinks = self.sink_status(app)?;
        let own = json!({
            "connected": self.is_online(),
            "missing": self.live.values().flat_map(|live| live.missing_env(app)).collect::<Vec<_>>(),
            "refreshed_at": refreshed_at.map(util::iso), "refresh_error": error,
            "poll_health": of(&|live| live.poll.json()), "refresh_health": self.refresh.json(), "agents": agents,
            "pending_approvals": gate::count_pending(app, &self.cfg.name)?, "sinks": sinks.len(),
            "sink_status": sinks, "workspaces": of(&|live| live.status(app)),
        });
        Ok(if let Value::Object(own) = own { own } else { Map::new() })
    }

    /// True when every workspace that takes messages is connected.
    fn is_online(&self) -> bool {
        let mut taking = self.live.values().filter(|live| live.ws.intake != config::Intake::None).peekable();
        !self.live.is_empty() && (taking.peek().is_none() || taking.all(|live| live.is_connected()))
    }

    async fn full_status(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        chat::status(app, &self.cfg.name, who, self.own_status(app)?.into()).await
    }
}

#[async_trait::async_trait]
impl Block for Slack {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Slack".into(),
            kind: "both",
            level: Level { out: Some("L3"), in_: Some("events") },
            speaks: vec!["message", "event"],
            verbs: vec![],
            tools: tools::TOOLS.iter().map(|t| t.to_string()).collect(),
            targets: vec![json!({"kind": "channel"})],
            needs: json!({
                "secrets": ["<workspaces.*.identities.*.token_env>", "<workspaces.*.app_token_env>"],
                "network": ["slack.com", "*.slack.com"],
            }),
            identities: json!({"bot": "The app's own account.", "user": "The owner's account, for approved writes."}),
            config_schema: config::schema(),
            ..Manifest::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        self.fail_interrupted(&app)?;
        self.recover_cards(&app)?;
        for live in self.live.values() {
            tokio::spawn(self.clone().run(app.clone(), live.clone()));
        }
        for outlet in &self.outlets {
            tokio::spawn(self.clone().keep_delivering(app.clone(), outlet.clone()));
        }
        if !self.live.is_empty() {
            tokio::spawn(self.clone().keep_refreshing(app.clone()));
            tokio::spawn(self.clone().keep_sweeping(app.clone()));
            tokio::spawn(self.keep_pruning(app));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let problems: Vec<String> = (self.live.values())
            .filter(|live| live.is_refused())
            .map(|live| format!("Slack refused a token of workspace {}.", live.label()))
            .collect();
        let mut out = json!({
            "online": self.is_online(), "configured": !self.live.is_empty(), "next_step": self.next_step(app),
            "problems": problems,
        });
        if owner && let Some(out) = out.as_object_mut() {
            match self.own_status(app).and_then(|own| Ok((own, chat::drops(app, &self.cfg.name)?))) {
                Ok((own, (dropped, reasons))) => {
                    out.extend(own);
                    out.insert("dropped".into(), dropped.into());
                    out.insert("drop_reasons".into(), reasons);
                }
                Err(e) => tracing::warn!("Slack status: {e}"),
            }
        }
        out
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        let mut routes = Router::new()
            .route(&format!("/api/bot-identities/{}", self.cfg.name), get(identity::show).post(identity::change));
        if self.first {
            let pictures = self.pictures.clone();
            let picture = move |app: State<SharedApp>, name: Path<String>, headers: HeaderMap| async move {
                let owner: Option<Owner> = pictures::owner_of(&app, &headers).await;
                pictures::serve(&pictures, &app, &name, owner.is_some()).await
            };
            routes = routes
                .route("/avatars/{file}", get(picture))
                .route("/slack/requests/{id}/{verb}", post(approvals::form));
        }
        Some(routes.layer(Extension(self.me.upgrade()?)))
    }

    async fn send(&self, _app: &SharedApp, _who: &Caller, _out: super::Outgoing) -> Result<Value> {
        Err(Error::invalid(
            "send does not write to Slack. Use slack_post to write now, slack_request_write to ask the owner first, and \
             slack_write_requests to see how that went.",
        ))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        match tool {
            "__check_claim" if who.auth == AuthKind::Internal => self.check_claim(app, &args).await.map(Into::into),
            "__claimed" if who.auth == AuthKind::Internal => self.claimed(app, &args).await.map(Into::into),
            "__decide" => {
                let id = args["id"].as_str().unwrap_or_default();
                approvals::decide(self, app, who, id, args["approve"] == true).await.map(Into::into)
            }
            _ => self.tool(app, who, tool, args).await,
        }
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        self.relay_reply(app, origin, reply, from).await
    }
}
