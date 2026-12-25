//! The `cloud-session` block: which agents have a cloud session, and the wakes that reach it. Every message is in the
//! agent's mailbox before anything here runs.

use super::{
    cursor,
    http::{self, valid_id},
    keys,
    register::{self, Registration, SERVICES},
    routines, wake,
};
use crate::{
    Error, Result,
    app::{App, SharedApp},
    blocks::{Block, Level, Manifest, Outgoing},
    config::BlockCfg,
    core::{
        agents,
        wakes::{self, CANCELLED, Fired, Routine, Wake, Waker},
    },
    types::*,
    util,
};
use axum::Router;
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

const LEVEL: &str = "L1";
/// Longer than the slowest provider takes, shorter than the lease of the wake.
const TURN_WAIT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 150 });

pub struct Cloud {
    pub(super) cfg: BlockCfg,
    app: Weak<App>,
    /// One wake at a time for each agent.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) cursor: cursor::State,
}

pub(super) fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<Cloud>> {
    cursor::agents(&cfg)?;
    let app_ref = Arc::downgrade(app);
    let block = Arc::new(Cloud { cfg, app: app_ref, turns: Mutex::default(), cursor: cursor::State::default() });
    wakes::register(app, &block.cfg.name, block.clone());
    Ok(block)
}

// ---- Rows ----

const COLUMNS: &str = "agent, service, session, account, url, project, mention, workspace, provider";

/// `None` for a service that this version does not know.
fn read(r: &Row) -> rusqlite::Result<Option<Registration>> {
    let service: String = r.get(1)?;
    let Some(service) = SERVICES.into_iter().find(|s| s.id() == service) else { return Ok(None) };
    Ok(Some(Registration {
        agent: r.get(0)?,
        service,
        session: r.get(2)?,
        account: r.get(3)?,
        url: r.get(4)?,
        project: r.get(5)?,
        mention: r.get(6)?,
        workspace: r.get(7)?,
        provider: r.get(8)?,
    }))
}

pub(super) fn all(app: &SharedApp, cfg: &BlockCfg) -> Result<Vec<Registration>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!("SELECT {COLUMNS} FROM cloud_sessions WHERE block=?1 ORDER BY agent"))?;
        let rows = q.query_map([&cfg.name], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().flatten().collect())
    })
}

pub(super) fn find(app: &SharedApp, cfg: &BlockCfg, agent: &str) -> Result<Option<Registration>> {
    let sql = format!("SELECT {COLUMNS} FROM cloud_sessions WHERE block=?1 AND agent=?2");
    app.store.with(|c| Ok(c.query_row(&sql, [&cfg.name, agent], read).optional()?.flatten()))
}

pub(super) fn saved_at(app: &SharedApp, cfg: &BlockCfg, agent: &str) -> Result<Option<f64>> {
    let sql = "SELECT saved_at FROM cloud_sessions WHERE block=?1 AND agent=?2";
    app.store.with(|c| Ok(c.query_row(sql, [&cfg.name, agent], |r| r.get(0)).optional()?))
}

/// Replaces the agent's registration.
pub(super) fn save(app: &SharedApp, cfg: &BlockCfg, r: &Registration) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO cloud_sessions (block, agent, service, session, account, url, project, mention,
                 workspace, provider, saved_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                cfg.name,
                r.agent,
                r.service.id(),
                r.session,
                r.account,
                r.url,
                r.project,
                r.mention,
                r.workspace,
                r.provider,
                util::now()
            ],
        )?;
        Ok(())
    })?;
    routines::changed(app);
    Ok(())
}

/// Keeps the session a wake started for the next one, unless the agent registered another in the meantime.
pub(super) fn started(app: &SharedApp, cfg: &BlockCfg, r: &Registration, session: &str) -> Result<()> {
    app.store.tx(|tx| {
        let sql = format!("SELECT {COLUMNS} FROM cloud_sessions WHERE block=?1 AND agent=?2");
        if tx.query_row(&sql, [&cfg.name, &r.agent], read).optional()?.flatten().as_ref() == Some(r) {
            let sql = "UPDATE cloud_sessions SET session=?3 WHERE block=?1 AND agent=?2";
            tx.execute(sql, [&cfg.name, &r.agent, session])?;
        }
        Ok(())
    })
}

// ---- Wakes ----

impl Cloud {
    fn listed(&self, app: &SharedApp) -> Result<Vec<Routine>> {
        let routine = |agent: String, project: Option<String>| Routine {
            block: self.cfg.name.clone(),
            name: agent.clone(),
            agent,
            project,
            primary: false,
        };
        let mut out: Vec<Routine> = all(app, &self.cfg)?.into_iter().map(|r| routine(r.agent, r.project)).collect();
        for (agent, _) in cursor::agents(&self.cfg)? {
            if !out.iter().any(|r| r.agent == agent) {
                out.push(routine(agent, None));
            }
        }
        Ok(out)
    }

    fn turn(&self, agent: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).entry(agent.into()).or_default().clone()
    }

    async fn wake(&self, app: &SharedApp, wake: &Wake) -> Fired {
        let agent = &wake.routine.agent;
        match find(app, &self.cfg, agent) {
            Ok(None) => return self.cursor_wake(app, wake).await,
            Ok(Some(_)) => {}
            Err(e) => return broken(e),
        }
        let turn = self.turn(agent);
        let Ok(_held) = tokio::time::timeout(TURN_WAIT, turn.lock()).await else { return http::failed(CANCELLED) };
        // The wake before this one may have started the session.
        match find(app, &self.cfg, agent) {
            Ok(Some(registration)) => wake::fire(app, &self.cfg, &registration, wake).await,
            Ok(None) => http::unavailable(),
            Err(e) => broken(e),
        }
    }
}

/// Nothing was sent yet.
pub(super) fn broken(e: Error) -> Fired {
    tracing::error!("cloud session: {e}");
    http::failed(CANCELLED)
}

#[async_trait::async_trait]
impl Waker for Cloud {
    fn routines(&self, app: &SharedApp) -> Result<Vec<Routine>> {
        self.listed(app)
    }
    async fn fire(&self, app: &SharedApp, wake: &Wake) -> Fired {
        self.wake(app, wake).await
    }
}

// ---- Block ----

/// Agents without a registration that belong to Cursor come with the credential they need.
fn problems(app: &SharedApp, cfg: &BlockCfg, sessions: &[Registration]) -> Result<Vec<String>> {
    let mut envs: Vec<(String, String)> = sessions.iter().map(|r| (r.agent.clone(), r.env())).collect();
    for (agent, account) in cursor::agents(cfg)? {
        if !sessions.iter().any(|r| r.agent == agent) {
            envs.push((agent, cursor::env(account.as_deref())));
        }
    }
    let line = |(agent, env): (String, String)| Some(format!("{agent}: {}", keys::problem(app, cfg, &env)?));
    Ok(envs.into_iter().filter_map(line).collect())
}

impl Cloud {
    fn view(&self, app: &SharedApp, owner: bool) -> Result<Value> {
        let mut sessions = all(app, &self.cfg)?;
        let cursor = cursor::agents(&self.cfg)?;
        let configured = !(sessions.is_empty() && cursor.is_empty());
        sessions.retain(|r| owner || !routines::is_private(app, r.project.as_deref()));
        let rows: Vec<Value> = sessions
            .iter()
            .map(|r| match owner {
                true => json!({"agent": r.agent, "app": r.service.id(), "session": r.session, "project": r.project}),
                false => json!({"agent": r.agent, "app": r.service.id()}),
            })
            .chain(cursor.keys().map(|agent| json!({"agent": agent, "app": "cursor"})))
            .collect();
        Ok(json!({
            "online": true, "configured": configured, "next_step": null,
            "problems": problems(app, &self.cfg, &sessions)?, "sessions": rows,
        }))
    }
}

#[async_trait::async_trait]
impl Block for Cloud {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        let routines = self.app.upgrade().and_then(|app| self.listed(&app).ok()).unwrap_or_default();
        let agents: Vec<Value> = routines.iter().map(|r| json!({"id": r.agent, "label": r.agent})).collect();
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Cloud sessions".into(),
            kind: "sink",
            level: Level { out: Some(LEVEL), in_: None },
            speaks: vec!["message"],
            tools: vec!["cloud_session_register".into()],
            targets: vec![json!({"kind": routines::KIND})],
            provides: if agents.is_empty() { Value::Null } else { json!({"agents": agents}) },
            config_schema: json!({"cursor": {"<agent>": {"account": "Cursor project id, bc-<uuid>, optional"}}}),
            routable: true,
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        cursor::start(self, app)
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        self.view(app, owner).unwrap_or_else(|e| {
            tracing::error!("cloud sessions: {e}");
            json!({"online": false, "configured": true, "next_step": null, "problems": ["the registrations are not readable"]})
        })
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        Some(cursor::routes(&self.cfg.name))
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        let row = |r: Routine| Target {
            address: r.address(),
            block: self.cfg.name.clone(),
            kind: routines::KIND.into(),
            name: format!("{} in the cloud", agents::label(app, &r.agent)),
            // Not the agent's own name: that means its mailbox.
            slugs: vec![format!("{}-cloud", r.agent.chars().take(34).collect::<String>())],
            level: Some(LEVEL.into()),
            project: r.project,
            persona: Some(json!({"id": r.agent})),
            id: r.name,
            ..Default::default()
        };
        Ok(self.listed(app)?.into_iter().map(row).collect())
    }

    /// The core puts messages for registered agents into their mailbox by itself, so only unknown names get here.
    async fn send(&self, _app: &SharedApp, _who: &Caller, out: Outgoing) -> Result<Value> {
        let name = if valid_id(&out.id) { out.id } else { "this agent".into() };
        Err(Error::not_found(format!(
            "No cloud session is registered for {name}. The agent registers it with cloud_session_register."
        )))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        Ok(match tool {
            "cloud_session_register" => register::register(app, &self.cfg, who, crate::types::args(args)?)?.into(),
            "__check_claim" | "__claimed" => register::claimed(app, &self.cfg, who, tool, &args).await?.into(),
            _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
        })
    }
}
