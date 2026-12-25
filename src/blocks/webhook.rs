//! Named webhooks of the owner (docs/spec/30-webhooks-github-routines.md section C): providers call incoming ones and
//! their events reach an agent; agents send signed messages through outgoing ones.

use super::{Block, Level, Manifest, Outgoing, Reply};
use crate::{Error, Result, app::SharedApp, config::BlockCfg, core::conversations, types::*};
use axum::{Extension, Router, routing::post};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

mod dispatch;
mod intake;
mod manage;
mod message;
mod outbound;
mod sample;
mod store;
mod verify;

use store::{Hook, Kind};
pub use store::{SCHEMA, rename_agent};

const ACTIONS: [&str; 5] = ["create", "list", "rotate", "revoke", "test"];
const DEFAULT_BODY_KB: u64 = 256;
const MAX_CONNECTIONS: usize = 100;

pub struct Webhook {
    cfg: BlockCfg,
    /// Two blocks cannot serve the same paths: only the first of this type works.
    active: bool,
    hub: Arc<Hub>,
}

/// What requests, dispatch and sending share.
struct Hub {
    /// Config name of the block.
    block: String,
    max_body: usize,
    /// One turn per hook, so its events are dispatched one after the other.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    connections: Semaphore,
}

impl Hub {
    fn turn(&self, hook: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).entry(hook.to_string()).or_default().clone()
    }
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let kb = match cfg.raw.get("max_body_kb") {
        None | Some(Value::Null) => DEFAULT_BODY_KB,
        Some(v) => v.as_u64().filter(|n| (1..=1024).contains(n)).ok_or_else(|| {
            Error::invalid(format!("blocks.{}.max_body_kb must be a whole number from 1 to 1024.", cfg.name))
        })?,
    };
    let first = app.cfg.blocks().into_iter().find(|b| b.kind == cfg.kind);
    let hub = Hub {
        block: cfg.name.clone(),
        max_body: kb as usize * 1024,
        turns: Mutex::default(),
        connections: Semaphore::new(MAX_CONNECTIONS),
    };
    Ok(Arc::new(Webhook { active: first.is_none_or(|b| b.name == cfg.name), hub: Arc::new(hub), cfg }))
}

impl Webhook {
    fn tool(&self, action: &str) -> String {
        format!("{}_{action}", self.cfg.name.replace('-', "_"))
    }

    fn counts(&self, app: &SharedApp) -> Result<Value> {
        let hooks = store::list(app, false)?;
        let inbound = hooks.iter().filter(|h| h.inbound().is_some()).count();
        let waiting: Vec<&str> = hooks.iter().filter(|h| !h.has_secret(app)).map(|h| h.name.as_str()).collect();
        let sum = |count: fn(&Hook) -> i64| hooks.iter().map(count).sum::<i64>();
        Ok(json!({
            "inbound": inbound, "outbound": hooks.len() - inbound, "waiting": waiting, "events": sum(|h| h.events),
            "refused": sum(|h| h.refused),
        }))
    }
}

#[async_trait::async_trait]
impl Block for Webhook {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Webhooks".into(),
            kind: "both",
            level: Level { out: Some("L1"), in_: Some("webhook") },
            speaks: vec!["event", "message"],
            verbs: vec!["send"],
            tools: if self.active { ACTIONS.iter().map(|a| self.tool(a)).collect() } else { vec![] },
            targets: vec![json!({"kind": "out"})],
            config_schema: json!({"type": "object", "properties": {
                "max_body_kb": {"type": "integer", "minimum": 1, "maximum": 1024, "default": DEFAULT_BODY_KB},
            }}),
            routable: true,
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if self.active {
            for hook in store::unfinished(&app)? {
                tokio::spawn(dispatch::drain(app.clone(), self.hub.clone(), hook));
            }
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        if !self.active {
            let next = format!("Remove blocks.{}: only the first block for webhooks works.", self.cfg.name);
            return json!({"online": false, "configured": false, "next_step": next, "problems": []});
        }
        let mut out = json!({
            "online": true, "configured": true, "state": "connected", "next_step": null, "problems": [],
        });
        if owner {
            match self.counts(app) {
                Ok(Value::Object(counts)) => counts.into_iter().for_each(|(k, v)| out[k] = v),
                Ok(_) => {}
                Err(e) => tracing::error!("webhook status: {e}"),
            }
        }
        out
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        self.active.then(|| {
            Router::new()
                .route("/hooks/{id}", post(intake::receive))
                .route("/hooks/{id}/{secret}", post(intake::receive))
                .layer(Extension(self.hub.clone()))
        })
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        if !self.active {
            return Ok(vec![]);
        }
        let rows = store::list(app, false)?.into_iter().filter_map(|h| match h.kind {
            Kind::In(_) => None,
            // The core shows a row with `senders` only to those agents, and never the list itself.
            Kind::Out(o) => Some(Target {
                kind: "out".into(),
                name: format!("Webhook {}", h.name),
                slugs: vec![format!("webhook-{}", h.name)],
                extra: serde_json::Map::from_iter([("senders".to_string(), json!(o.senders))]),
                id: h.name,
                ..Default::default()
            }),
        });
        Ok(rows.collect())
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        // One answer for hooks that do not exist and those the caller may not use, so names cannot be probed.
        let refused = || Error::forbidden("No such target.");
        let hook = store::active(app, &out.id)?.filter(|_| self.active && out.kind == "out").ok_or_else(refused)?;
        let allowed = hook.outbound().is_some_and(|o| who.owner || o.senders.contains(&format!("agent:{}", who.agent)));
        if !allowed {
            return Err(refused());
        }
        let handle = out.handle.clone();
        let result = outbound::message(app, &self.hub, hook, who, out).await?;
        conversations::update(app, &handle, |c| {
            c.open = false;
            c.status = if result["ok"] == true { "delivered" } else { "failed" }.into();
        })?;
        Ok(result)
    }

    async fn relay(&self, _app: &SharedApp, _origin: &Value, _reply: Reply, _from: &Value) -> Result<Value> {
        Ok(json!({"skipped": "a webhook takes no answers"}))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let action = ACTIONS.into_iter().find(|a| self.active && self.tool(a) == tool);
        match action {
            Some(action) => manage::call(app, &self.hub, who, action, args).await.map(Into::into),
            None if tool == "__check_claim" && who.auth == AuthKind::Internal => {
                manage::check_claim(app, &args).map(|()| json!({}).into())
            }
            None => Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
    }
}

#[cfg(test)]
mod tests;
