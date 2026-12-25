//! Capy: work for Captains and threads of capy.ai, followed over their event streams
//! (docs/spec/32-agents-companion.md sections 19 and 20).
//!
//! A send opens a row in `capy_follows` next to the core's conversation. One task per thread reads the thread's stream
//! and files what belongs to each open row into the inbox. An item, the row and its cursor are written together, so a
//! frame that is read twice does no harm.

use super::{Block, Level, Manifest, Outgoing, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{conversations, notices, targets},
    types::*,
    util,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::Notify;

mod api;
mod config;
mod directory;
mod follow;
mod read;
mod send;
mod store;
mod tools;
mod wake;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = store::SCHEMA;

/// The Capy agent that signs in here, reads a mailbox and binds its own threads.
const AGENT: &str = "capy";
const LINK_KEY: &str = "capy_project";

pub struct Capy {
    hub: Arc<Hub>,
}

struct Hub {
    cfg: BlockCfg,
    settings: config::Settings,
    /// Whether the older tool names are offered.
    old_names: bool,
    /// For event streams: no limit on the whole request, only on silence.
    stream: reqwest::Client,
    /// Threads with a running reader.
    following: Mutex<HashMap<String, Arc<Notify>>>,
    listing: Mutex<Option<directory::Listing>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let settings = config::Settings::read(&cfg)?;
    let stream = reqwest::Client::builder()
        .user_agent(concat!("crabwire/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let old_names = app.cfg.bool("blocks.mcp.legacy_aliases", app.cfg.bool("mcp.legacy_aliases", true));
    let hub =
        Arc::new(Hub { cfg, settings, old_names, stream, following: Default::default(), listing: Default::default() });
    crate::core::wakes::register(app, hub.name(), Arc::new(wake::CapyWaker(hub.clone())));
    Ok(Arc::new(Capy { hub }))
}

impl Hub {
    fn name(&self) -> &str {
        &self.cfg.name
    }

    /// Picks up open handles and finishes those that are too old. Runs at start and after a key was entered.
    async fn resume(self: &Arc<Self>, app: &SharedApp) -> Result<()> {
        self.expire(app, None).await?;
        for follow in store::all_open(app, self.name())? {
            // A request that a restart cut off may have arrived.
            if follow.state.delivery == store::Delivery::Sending && !follow.is_sending(util::now()) {
                store::update(app, &follow.handle, |f| f.state.delivery = store::Delivery::Pending)?;
            }
            if let Some(thread) = &follow.thread {
                self.follow(app, thread);
            }
        }
        Ok(())
    }

    async fn keys_changed(self: &Arc<Self>, app: &SharedApp) -> Result<()> {
        *lock(&self.listing) = None;
        targets::invalidate(app);
        let (hub, checked) = (self.clone(), app.clone());
        tokio::spawn(async move { hub.check_keys(&checked).await });
        self.resume(app).await
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let read = self.settings.read_key(app);
        let state = read.as_ref().map(|k| self.key_state(app, k));
        let refused = state == Some(api::KeyState::Rejected);
        let sends = self.settings.personal || config::Key::find(app, &self.settings.send_key_env).is_some();
        let next = match () {
            _ if read.is_none() => Some("Enter a Capy API key: call connect with what=\"capy-captain\"."),
            _ if refused => Some("Capy does not accept the API key. Enter a new one."),
            _ if !sends => Some("Enter a Capy service key for sending: call connect with what=\"capy-captain\"."),
            _ => None,
        };
        let mut problems = vec![];
        for key in self.settings.all_keys(app) {
            let state = self.key_state(app, &key);
            if !matches!(state, api::KeyState::Ok | api::KeyState::Unchecked) {
                problems.push(format!("{}: {}", key.env, state.as_str()));
            }
            if !config::valid_key(&key.value) {
                problems.push(format!("{} does not look like a Capy key", key.env));
            }
        }
        let mut out = json!({
            "online": read.is_some() && !refused, "configured": read.is_some(), "next_step": next,
            "problems": if owner { problems } else { vec![] },
            "identity": if self.settings.personal { "personal" } else { "service" },
            "following": lock(&self.following).len(),
        });
        if owner {
            let keys = self.settings.all_keys(app).into_iter();
            out["keys"] = keys.map(|k| (k.env.clone(), json!(self.key_state(app, &k).as_str()))).collect();
            out["default_route"] = json!(self.settings.default_route.as_ref().map(|(p, _)| p.address(self.name())));
        }
        out
    }
}

#[async_trait::async_trait]
impl Block for Capy {
    fn cfg(&self) -> &BlockCfg {
        &self.hub.cfg
    }

    fn manifest(&self) -> Manifest {
        let host = url::Url::parse(&self.hub.settings.api_base).ok().and_then(|u| u.host_str().map(str::to_string));
        Manifest {
            id: self.hub.cfg.kind.clone(),
            title: "Capy".into(),
            kind: "sink",
            level: Level { out: Some("L4"), in_: None },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["cancel", "reply", "result", "send", "status", "targets"],
            tools: self.hub.tools(),
            targets: vec![
                json!({"kind": "captain", "slug_from": "name", "persona": true}),
                json!({"kind": "project", "slug_from": "name"}),
                json!({"kind": "thread", "ref_prefix": "jam_"}),
            ],
            provides: json!({
                "agents": [{
                    "id": AGENT, "label": "Capy", "redirect_uris": ["https://capy.ai/web/callbacks/mcp"],
                    "redirect_hosts": ["capy.ai"], "cimd_hosts": ["capy.ai"], "link_key": LINK_KEY,
                    "guide_role": "captain",
                }],
                "link_keys": [LINK_KEY],
            }),
            needs: json!({
                "secrets": [config::READ_KEY, self.hub.settings.send_key_env, format!("{}<AGENT>", config::AGENT_KEY)],
                "network": [host],
            }),
            identities: json!(["service", "personal"]),
            config_schema: config::schema(),
            routable: true,
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        let hub = self.hub.clone();
        hub.resume(&app).await?;
        tokio::spawn(async move {
            loop {
                hub.check_keys(&app).await;
                if let Err(e) = hub.expire(&app, None).await {
                    tracing::warn!("old Capy handles not closed: {e}");
                }
                tokio::time::sleep(hub.settings.key_check).await;
            }
        });
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        self.hub.health(app, owner)
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        self.hub.targets(app).await
    }

    fn default_target(&self) -> Option<String> {
        self.hub.settings.default_route.as_ref().map(|(place, _)| place.address(self.hub.name()))
    }

    fn recognise(&self, text: &str) -> Option<(String, String)> {
        config::recognise(text)
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        self.hub.send(app, who, out).await
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        self.hub.reply(app, who, conversation, reply).await
    }

    async fn status(
        &self,
        app: &SharedApp,
        who: &Caller,
        conversation: &str,
        messages: u32,
        include_tools: bool,
    ) -> Result<Value> {
        self.hub.status(app, who, conversation, messages, include_tools).await
    }

    async fn result(&self, app: &SharedApp, who: &Caller, conversation: &str, tail: u32) -> Result<Value> {
        self.hub.result(app, who, conversation, tail).await
    }

    /// Only stops following: Capy keeps working. The core marks the conversation.
    async fn cancel(&self, app: &SharedApp, who: &Caller, conversation: &str) -> Result<Value> {
        let c = conversations::readable(app, who, conversation)?;
        let row = store::update(app, &c.handle, |f| {
            f.open = false;
            f.state.delivery = store::Delivery::Cancelled;
        })?;
        notices::clear(app, &follow::notice_key(&c.handle));
        let thread = row.and_then(|f| f.thread);
        if let Some(waiting) = thread.as_ref().and_then(|t| lock(&self.hub.following).get(t).cloned()) {
            waiting.notify_one();
        }
        Ok(json!({
            "conversation": c.handle, "handle": c.handle, "thread_id": thread, "status": "cancelled",
            "note": "crabwire no longer follows this work. The Capy thread itself keeps running.",
        }))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        if who.auth == AuthKind::Internal {
            match tool {
                "__check_claim" => {
                    let values = args["values"].as_object().into_iter().flatten();
                    if !values.filter_map(|(_, v)| v.as_str()).all(config::valid_key) {
                        return Err(Error::invalid(
                            "This is not a Capy key. It starts with capy_ and has 43 characters after that.",
                        ));
                    }
                    return Ok(json!({"ok": true}).into());
                }
                "__claimed" => {
                    self.hub.keys_changed(app).await?;
                    return Ok(json!({"ok": true}).into());
                }
                _ => {}
            }
        }
        self.hub.call_tool(app, who, tool, args).await
    }

    async fn match_project(&self, app: &SharedApp, project: &Value) -> Result<Option<Value>> {
        self.hub.match_project(app, project).await
    }

    async fn context(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Option<String>> {
        self.hub.context(app, who, project).await
    }
}
