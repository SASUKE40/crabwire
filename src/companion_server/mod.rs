//! Server side of the companion protocol (docs/spec/32-agents-companion.md part A): pairing, device link, jobs.

use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{access, audit, inbox},
    types::*,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, RwLock, Weak},
    time::Instant,
};
use tokio::sync::broadcast::error::RecvError;

pub mod apps;
mod devices;
mod events;
mod frame;
mod http;
mod hub;
mod limit;
mod manifest;
pub mod muse;
mod pairing;
pub mod prompts;
pub mod sessions;
mod webhook;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS companions (
    id TEXT PRIMARY KEY, key_hash TEXT NOT NULL UNIQUE, name TEXT NOT NULL, platform TEXT NOT NULL,
    version TEXT NOT NULL, active TEXT NOT NULL, pending TEXT NOT NULL, granted TEXT NOT NULL,
    changed INTEGER NOT NULL DEFAULT 0, created_at REAL NOT NULL, last_seen REAL, revoked_at REAL, address TEXT
);
CREATE TABLE IF NOT EXISTS companion_codes (hash TEXT PRIMARY KEY, expires_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS companion_problems (
    companion TEXT NOT NULL, problem TEXT NOT NULL, open INTEGER NOT NULL, notified_at REAL NOT NULL,
    PRIMARY KEY (companion, problem)
);
CREATE TABLE IF NOT EXISTS companion_webhook_routes (
    agent TEXT PRIMARY KEY, companion TEXT NOT NULL, key_id TEXT NOT NULL, created_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS local_sessions (
    companion TEXT NOT NULL, harness TEXT NOT NULL, session TEXT NOT NULL, capability TEXT NOT NULL,
    agent TEXT NOT NULL, name TEXT NOT NULL, dir TEXT NOT NULL, detail TEXT NOT NULL, state TEXT NOT NULL,
    reader INTEGER NOT NULL, conn TEXT NOT NULL, seen_at REAL NOT NULL, PRIMARY KEY (companion, harness, session)
);
CREATE INDEX IF NOT EXISTS local_sessions_name ON local_sessions (harness, session);
CREATE TABLE IF NOT EXISTS local_wakes (
    handle TEXT PRIMARY KEY, request TEXT NOT NULL, companion TEXT NOT NULL, capability TEXT NOT NULL,
    session TEXT NOT NULL, agent TEXT NOT NULL, state TEXT NOT NULL, note TEXT, created_at REAL NOT NULL, reply TEXT
);
CREATE TABLE IF NOT EXISTS muse_hooks (
    agent TEXT PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, interval INTEGER NOT NULL, created_at REAL NOT NULL,
    last_check REAL
);
";

/// Tools other modules must dispatch here. The `local` block lists them in its manifest, with [`muse::TOOLS`].
pub const TOOLS: &[&str] =
    &["companion_code", "companion_list", "companion_grant", "companion_invoke", "companion_revoke"];

pub struct State {
    hub: hub::Hub,
    listeners: RwLock<HashMap<String, Arc<dyn Listener>>>,
    pair_failures: limit::Window,
    key_failures: limit::Window,
    updates: limit::Window,
    hook_polls: limit::Window,
    hook_failures: limit::Window,
    /// See [`device_agents`].
    device_agents: RwLock<Vec<String>>,
    /// Newest companion release and when it was looked up.
    release: Mutex<Option<(Instant, String)>>,
    /// Last on-request session list by device.
    listed: Mutex<HashMap<String, Instant>>,
    /// Handles being sent to a local session.
    sending: Mutex<HashSet<String>>,
    /// Handles whose answer is being passed on.
    relaying: Mutex<HashSet<String>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hub: Default::default(),
            listeners: Default::default(),
            pair_failures: limit::Window::new(10, 600),
            key_failures: limit::Window::new(20, 600),
            updates: limit::Window::new(6, 1800),
            hook_polls: limit::Window::new(300, 600),
            hook_failures: limit::Window::new(10, 600),
            device_agents: Default::default(),
            release: Default::default(),
            listed: Default::default(),
            sending: Default::default(),
            relaying: Default::default(),
        }
    }
}

impl State {
    fn listener(&self, capability: &str) -> Option<Arc<dyn Listener>> {
        self.listeners.read().unwrap_or_else(|e| e.into_inner()).get(capability).cloned()
    }
}

pub fn routes() -> axum::Router<SharedApp> {
    http::routes()
}

/// Settles wakes that a restart interrupted and starts waking devices for new mail. The `local` block calls it once.
pub fn start(app: &SharedApp) -> Result<()> {
    prompts::recover(app)?;
    let events = app.bus.subscribe();
    tokio::spawn(follow_mail(Arc::downgrade(app), events, inbox::newest(app)?));
    Ok(())
}

/// Wakes devices for mail stored after the cursor `last`.
async fn follow_mail(app: Weak<crate::app::App>, mut rx: tokio::sync::broadcast::Receiver<Event>, mut last: i64) {
    // Events up to here may still arrive, but `catch_up` has seen their mail.
    let mut caught_up = last;
    loop {
        let event = rx.recv().await;
        let Some(app) = app.upgrade() else { return };
        match event {
            Ok(Event::Item { owner, cursor, kind, .. }) => {
                last = last.max(cursor);
                if kind == "message" && cursor > caught_up {
                    spawn_mail(&app, owner, cursor);
                }
            }
            Ok(Event::Access { agent }) => report(webhook::recheck(&app, &agent).await),
            // The application is being replaced: devices reconnect to the new one.
            Ok(Event::Reload) => app.companion.hub.close_all(),
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => match catch_up(&app, last) {
                Ok(newest) => (last, caught_up) = (newest, newest),
                Err(e) => report(Err(e)),
            },
            Err(RecvError::Closed) => return,
        }
    }
}

fn spawn_mail(app: &SharedApp, agent: String, cursor: i64) {
    let app = app.clone();
    tokio::spawn(async move { report(on_mail(&app, &agent, cursor).await) });
}

fn report(done: Result<()>) {
    if let Err(e) = done {
        tracing::warn!("companion wake: {e}");
    }
}

/// Wakes whoever takes this agent's mail on a device. The item is stored already and stays whatever happens.
async fn on_mail(app: &SharedApp, agent: &str, cursor: i64) -> Result<()> {
    if !mail_agents(app)?.iter().any(|a| a == agent) {
        return Ok(());
    }
    let Some(item) = inbox::item(app, cursor)? else { return Ok(()) };
    let handle = item["handle"].as_str().unwrap_or_default();
    if item["destination"].as_str().is_some_and(|d| d != "mailbox") || prompts::is_sending(app, handle) {
        return Ok(());
    }
    prompts::wake_for_mail(app, agent, &item).await?;
    webhook::wake(app, agent, &item).await
}

fn mail_agents(app: &SharedApp) -> Result<Vec<String>> {
    let mut agents = webhook::routed(app)?;
    agents.extend(device_agents(app));
    Ok(agents)
}

/// Re-reads mail after `last` when the event channel overflowed. Returns the newest cursor it has looked at.
fn catch_up(app: &SharedApp, last: i64) -> Result<i64> {
    let newest = inbox::newest(app)?;
    for agent in mail_agents(app)? {
        let reader = Caller { agent: agent.clone(), ..Caller::system("companion") };
        let mut from = last;
        while from < newest {
            let page = inbox::after(app, &reader, from, 100)?;
            for item in &page {
                let Some(cursor) = item["cursor"].as_i64() else { continue };
                from = from.max(cursor);
                if item["kind"] == "message" && cursor <= newest {
                    spawn_mail(app, agent.clone(), cursor);
                }
            }
            if page.is_empty() {
                break;
            }
        }
    }
    Ok(newest)
}

/// Agents that exist only on a device: bound session apps, and `happy` once a session was chosen.
pub fn device_agents(app: &SharedApp) -> Vec<String> {
    app.companion.device_agents.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether the device that takes this agent's mail is connected; `None` when no device does.
pub fn agent_online(app: &SharedApp, agent: &str) -> Result<Option<bool>> {
    let device = match agent {
        "happy" => apps::happy_session(app)?.and_then(|id| id.split(':').next().map(str::to_string)),
        _ => apps::bound(app, agent)?,
    };
    if let Some(device) = device {
        return Ok(Some(app.companion.hub.conn(&device).is_some()));
    }
    Ok(webhook::holder(app, agent)?.map(|device| app.companion.hub.has_route(&device, agent)))
}

#[derive(Deserialize)]
struct Grant {
    companion: String,
    capabilities: Vec<String>,
}
#[derive(Deserialize)]
struct Invoke {
    companion: String,
    capability: String,
    action: String,
    #[serde(default)]
    args: Option<Value>,
    #[serde(default = "invoke_timeout")]
    timeout_s: f64,
}
fn invoke_timeout() -> f64 {
    30.0
}
#[derive(Deserialize)]
struct Which {
    companion: String,
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    if muse::TOOLS.contains(&tool) {
        return muse::call(app, who, tool, args).await;
    }
    access::require_owner(who)?;
    Ok(match tool {
        "companion_code" => pairing::mint(app, who)?,
        "companion_list" => devices::list(app)?,
        "companion_grant" => {
            let a: Grant = crate::types::args(args)?;
            json!({"granted": devices::grant(app, who, &a.companion, &a.capabilities)?})
        }
        "companion_invoke" => return invoke_tool(app, who, crate::types::args(args)?).await,
        "companion_revoke" => {
            let a: Which = crate::types::args(args)?;
            json!({"ok": devices::revoke(app, who, &a.companion)?})
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

async fn invoke_tool(app: &SharedApp, who: &Caller, a: Invoke) -> Result<ToolOutput> {
    if !(a.timeout_s > 0.0 && a.timeout_s <= 120.0) {
        return Err(Error::invalid("Use a timeout_s above 0 and up to 120."));
    }
    let call = hub::Call {
        device: &a.companion,
        capability: &a.capability,
        action: &a.action,
        args: a.args.unwrap_or_else(|| json!({})),
        timeout_s: a.timeout_s,
        route: None,
    };
    let result = run(app, who, call).await?;
    let result = frame::result(&a.companion, &a.capability, &a.action, &result)?;
    let from = format!("companion {} {}.{}", a.companion, a.capability, a.action);
    Ok(json!({"trust": "external", "from": from, "result": result}).into())
}

/// Runs an action and audits it. Arguments and results never reach the log.
async fn run(app: &SharedApp, who: &Caller, call: hub::Call<'_>) -> Result<Value> {
    let named = manifest::slug(call.capability) && manifest::slug(call.action);
    let mut entry = audit::Entry::by(who, "companion", "companion_invoke").target(devices::audit_id(call.device));
    entry.ref_ = if named { format!("{}.{}", call.capability, call.action) } else { String::new() };
    let done = hub::run(app, call).await;
    audit::record(
        app,
        match &done {
            Ok(_) => entry,
            Err(e)
                if matches!(
                    e.code,
                    "invalid_request" | "companion_offline" | "action_unavailable" | "companion_busy"
                ) =>
            {
                entry.outcome("refused", e.code)
            }
            Err(e) => entry.outcome("failed", e.code),
        },
    );
    done
}

fn expired_job() -> Error {
    Error::not_found("Companion job expired or unavailable.")
}

/// The device acting for `agent`. What it says is external text.
fn device_caller(device: &devices::Row, agent: &str) -> Caller {
    Caller {
        agent: agent.into(),
        label: agent.into(),
        client_id: format!("companion:{}", device.id),
        owner: false,
        trust: Trust::External,
        ..Caller::system("companion")
    }
}

/// A paired device.
#[derive(Debug, Clone, Default)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub agent: String,
    pub online: bool,
    pub grants: Vec<String>,
    /// `{name, platform, version, capabilities}` as sent by the device; pending capabilities are left out.
    pub manifest: Value,
}

/// Caller for a device key (`cwd_...`).
pub fn authenticate(app: &SharedApp, token: &str) -> Result<Option<Caller>> {
    let Some(device) = devices::by_key(app, token)? else { return Ok(None) };
    let who = device_caller(&device, &device.id);
    Ok(Some(Caller { label: device.name, auth: AuthKind::Companion, ..who }))
}
pub fn devices(app: &SharedApp) -> Result<Vec<Device>> {
    Ok(devices::all(app)?.iter().map(|d| d.view(app)).collect())
}
/// Device with an open stream that has `capability` granted. `device` (id or name) restricts the choice to that one.
pub fn find(app: &SharedApp, capability: &str, device: Option<&str>) -> Result<Option<Device>> {
    let mut rows = devices::all(app)?.into_iter();
    let found = rows.find(|d| {
        device.is_none_or(|want| d.id == want || d.name.eq_ignore_ascii_case(want))
            && d.has(capability)
            && app.companion.hub.conn(&d.id).is_some()
    });
    Ok(found.map(|d| d.view(app)))
}
/// Rows of `GET /api/companions`: `{id, name, platform, online, last_seen, capabilities, problems?, pending_capabilities?}`.
pub fn overview(app: &SharedApp) -> Result<Vec<Value>> {
    devices::overview(app, false)
}
/// The `companions` member of `switchboard_status` for the owner (device text framed) and the hint for `next_steps`.
pub fn status(app: &SharedApp) -> Result<(Vec<Value>, Option<&'static str>)> {
    let rows = devices::overview(app, true)?;
    let waiting = rows.iter().any(|r| r.get("pending_capabilities").is_some());
    Ok((rows, waiting.then_some(devices::NEXT_STEP)))
}
/// Disconnects a device. False when it was gone already.
pub fn revoke(app: &SharedApp, who: &Caller, device: &str) -> Result<bool> {
    devices::revoke(app, who, device)
}

/// Runs an action on a device and waits for its result. No offline queue: a disconnected device fails at once.
/// The result is raw device data; text from it must be framed before an agent sees it. Error text is framed.
pub async fn invoke(
    app: &SharedApp,
    device: &str,
    capability: &str,
    action: &str,
    args: Value,
    timeout_s: f64,
) -> Result<Value> {
    let call = hub::Call { device, capability, action, args, timeout_s, route: None };
    run(app, &Caller::system("companion"), call).await
}
/// An event a device emitted with `POST /companion/emit`, or progress of a running job.
#[derive(Debug, Clone)]
pub struct Emitted {
    pub device: Device,
    pub capability: String,
    /// Event kind without the `<capability>.` prefix. Progress of a job arrives as `<action>.progress`.
    pub event: String,
    pub data: Value,
}
/// Receives events of one capability; blocks register from `Block::start`. The value goes back to the device.
#[async_trait::async_trait]
pub trait Listener: Send + Sync {
    async fn event(&self, app: &SharedApp, event: Emitted) -> Result<Value>;
}
pub fn listen(app: &SharedApp, capability: &str, listener: Arc<dyn Listener>) {
    app.companion.listeners.write().unwrap_or_else(|e| e.into_inner()).insert(capability.into(), listener);
}

#[cfg(test)]
mod tests;
