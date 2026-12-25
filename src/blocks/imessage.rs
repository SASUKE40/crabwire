//! iMessage through a paired Mac companion (docs/spec/33-chat-others.md section 9). The configured handles are the
//! owner; nobody else is read or written to.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    companion_server::{self, Device},
    config::{self, BlockCfg},
    core::{
        audit,
        chat::{self, Outbound, Platform, Space, Transport},
        conversations,
    },
    http::{guard, login::Owner},
    types::*,
    util,
};
use axum::{
    Extension, Json, Router,
    extract::{State, rejection::JsonRejection},
    response::Response,
    routing::patch,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{
    Arc, RwLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, watch as signal};

mod store;
#[cfg(test)]
mod tests;
mod watch;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = store::SCHEMA;

const TITLE: &str = "iMessage";
const CAPABILITY: &str = "imessage";
/// Its only space.
const SPACE: &str = "owner";
const SEND_TIMEOUT_S: f64 = 35.0;
/// Error code of a companion that does not know an action.
const ACTION_GONE: &str = "action_unavailable";
const START_COMPANION: &str = "Start crabwire Companion with the iMessage capability on your Mac.";
const SET_HANDLES: &str = "Set the phone number or email address that you write from.";
const PLATFORM: Platform = Platform {
    title: TITLE,
    dm: true,
    groups: false,
    threads: false,
    mentions: false,
    native_commands: None,
    owner_only: true,
    persona: false,
    max_text: 8000,
};

pub struct Imessage {
    cfg: BlockCfg,
    me: Weak<Self>,
    connect: bool,
    /// Id or name of the companion to use; any suitable one when not set.
    companion: Option<String>,
    project: Option<String>,
    default_target: Option<String>,
    handles: RwLock<Vec<String>>,
    /// Told when `handles` changes.
    changed: signal::Sender<()>,
    /// What the companion's owner has to fix.
    problem: RwLock<Option<String>>,
    health: chat::Health,
    /// A watch is running.
    online: AtomicBool,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let block = create(app, cfg)?;
    chat::register(app, block.clone());
    Ok(block)
}

fn create(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<Imessage>> {
    let path = format!("blocks.{}", cfg.name);
    if app.cfg.blocks().iter().filter(|b| b.kind == cfg.kind).count() > 1 {
        return Err(config::error(format!("{path}: only one iMessage block can be configured.")));
    }
    if cfg.get("spaces").is_some() {
        return Err(config::error(format!("{path}.spaces is not an iMessage setting. Use {path}.handles.")));
    }
    // Checks the settings that all chat blocks share.
    chat::parse_spaces(&cfg, chat::NUMERIC_ID, &[])?;
    let text = |key: &str| match cfg.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        Some(_) => Err(config::error(format!("{path}.{key} must be text."))),
    };
    let configured = configured_handles(&cfg)?;
    let block = Imessage {
        me: Weak::new(),
        connect: cfg.get("connect") != Some(&Value::Bool(false)),
        companion: text("companion")?,
        project: text("project")?,
        default_target: text("default_target")?.map(|t| t.to_lowercase()),
        handles: RwLock::new(store::saved_handles(app, &cfg.name)?.unwrap_or(configured)),
        changed: signal::Sender::new(()),
        problem: RwLock::default(),
        health: chat::Health::default(),
        online: AtomicBool::new(false),
        cfg,
    };
    Ok(Arc::new_cyclic(|me| Imessage { me: me.clone(), ..block }))
}

fn configured_handles(cfg: &BlockCfg) -> Result<Vec<String>> {
    let wrong = |why: &str| config::error(format!("blocks.{}.handles: {why}", cfg.name));
    let Some(value) = cfg.get("handles") else { return Ok(vec![]) };
    let list: Option<Vec<&str>> = value.as_array().and_then(|all| all.iter().map(Value::as_str).collect());
    store::normalise_all(list.ok_or_else(|| wrong("must be a list of text."))?).map_err(|e| wrong(&e.message))
}

/// Own words for a permission that the Mac's owner has to give, or `None` for any other text of a companion.
fn permission(text: &str) -> Option<String> {
    let has = |word: &str| text.to_lowercase().contains(word);
    let (what, why) = if has("full disk access") {
        ("Full Disk Access", "read messages")
    } else if has("automation") {
        ("Automation", "send with Messages")
    } else {
        return None;
    };
    Some(format!(
        "Give crabwire Companion the {what} permission in System Settings, Privacy & Security, so that it can {why}."
    ))
}

#[derive(Deserialize)]
struct ReplyArgs {
    #[serde(rename = "ref")]
    reference: String,
    text: String,
}

impl Imessage {
    fn handles(&self) -> Vec<String> {
        self.handles.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_handles(&self, app: &SharedApp, handles: Vec<String>) -> Result<()> {
        if handles == self.handles() {
            return Ok(());
        }
        store::save_handles(app, &self.cfg.name, &handles)?;
        *self.handles.write().unwrap_or_else(|e| e.into_inner()) = handles;
        self.changed.send_replace(());
        app.bus.emit(Event::Changed { topic: "connections" });
        Ok(())
    }

    fn problem(&self) -> Option<String> {
        self.problem.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_problem(&self, app: &SharedApp, problem: Option<String>) {
        if problem != self.problem() {
            *self.problem.write().unwrap_or_else(|e| e.into_inner()) = problem;
            app.bus.emit(Event::Changed { topic: "connections" });
        }
    }

    /// The companion to use, while it is online and has the grant.
    fn companion(&self, app: &SharedApp) -> Result<Option<Device>> {
        companion_server::find(app, CAPABILITY, self.companion.as_deref())
    }

    fn connected(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    fn set_online(&self, app: &SharedApp, online: bool) {
        if self.online.swap(online, Ordering::Relaxed) != online {
            app.bus.emit(Event::Changed { topic: "connections" });
        }
    }

    fn explain(&self, e: &Error) -> Option<String> {
        tracing::warn!("iMessage companion: {}", e.code);
        permission(&e.message)
    }

    fn space(&self) -> Space {
        Space {
            label: SPACE.into(),
            owner_ids: self.handles(),
            default_target: self.default_target.clone(),
            project: self.project.clone(),
            bot_posts_per_hour: 20,
            raw: json!({}),
            ..Space::default()
        }
    }

    /// Checks that an answer to `handle` can go out now.
    fn route_to(&self, app: &SharedApp, handle: &str) -> Result<Device> {
        if !self.handles().iter().any(|h| h == handle) {
            return Err(Error::forbidden("iMessage answers go only to the configured owner handles."));
        }
        self.companion(app)?.ok_or_else(|| Error::conflict(START_COMPANION))
    }

    /// Sends one message and returns an id for it, since Messages gives none.
    async fn send_text(&self, app: &SharedApp, handle: &str, text: &str) -> Result<String> {
        let device = self.route_to(app, handle)?;
        let args = json!({"handle": handle, "text": text});
        match companion_server::invoke(app, &device.id, CAPABILITY, "send", args, SEND_TIMEOUT_S).await {
            Ok(_) => {
                if self.problem().is_some_and(|p| p.contains("Automation")) {
                    self.set_problem(app, None);
                }
                Ok(format!("crabwire-{}", hex::encode(util::random_bytes::<16>())))
            }
            Err(e) => match self.explain(&e) {
                None => Err(e),
                Some(problem) => {
                    self.set_problem(app, Some(problem.clone()));
                    Err(Error::upstream(problem))
                }
            },
        }
    }

    fn missing(&self, app: &SharedApp) -> Vec<String> {
        let mut missing = vec![];
        if !matches!(self.companion(app), Ok(Some(_))) {
            missing.push(START_COMPANION.to_string());
        }
        missing.extend(self.problem());
        missing
    }

    fn setup(&self, app: &SharedApp) -> Value {
        let companion = self.companion(app).ok().flatten().map(|d| d.name);
        json!({"companion_name": companion, "handles": self.handles(),
               "last_message_at": store::last_message_at(app, &self.cfg.name)})
    }

    async fn reply_tool(&self, app: &SharedApp, who: &Caller, a: ReplyArgs) -> Result<Value> {
        let (name, reference) = (&self.cfg.name, a.reference.trim());
        // Answers are posted in the background, so what cannot work is refused here.
        if let Some(c) = conversations::get(app, reference)?
            && c.owner == who.agent
            && c.origin_block() == Some(name)
        {
            self.route_to(app, c.origin["channel"].as_str().unwrap_or_default())?;
        }
        if let Some(cap) = self.cfg.raw["daily_cap"].as_u64()
            && audit::count_today(app, name, &["reply"])? >= cap
        {
            return Err(Error::rate_limited(format!("{name} reached its daily_cap of {cap} answers.")));
        }
        let sent = chat::reply_ref(app, name, who, reference, &a.text, true).await?;
        audit::record(app, audit::Entry::by(who, name, "reply").target(SPACE).conversation(reference));
        Ok(sent)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handles {
    handles: Vec<String>,
}

async fn save_handles(
    owner: Owner,
    State(app): State<SharedApp>,
    Extension(block): Extension<Arc<Imessage>>,
    body: Result<Json<Handles>, JsonRejection>,
) -> Response {
    let refuse = |status, code: &str, why: &str| guard::reply(status, json!({"error": code, "detail": why}));
    let Ok(Json(body)) = body else {
        return refuse(400, "invalid_request", "Send {\"handles\": [...]} with a list of text.");
    };
    let handles = match store::normalise_all(body.handles.iter().map(String::as_str)) {
        Ok(handles) => handles,
        Err(e) => return refuse(400, "invalid_handles", &e.message),
    };
    if let Err(e) = block.set_handles(&app, handles.clone()) {
        return refuse(e.status, e.code, &e.message);
    }
    audit::record(&app, audit::Entry::by(&owner.caller(), &block.cfg.name, "imessage_handles"));
    guard::reply(200, json!({"handles": handles}))
}

#[async_trait::async_trait]
impl Transport for Imessage {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }
    fn platform(&self) -> Platform {
        PLATFORM
    }
    fn spaces(&self) -> Vec<Space> {
        vec![self.space()]
    }
    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        self.send_text(app, &out.channel, &out.text).await
    }
}

#[async_trait::async_trait]
impl Block for Imessage {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: TITLE.into(),
            kind: "both",
            level: Level { out: Some("L1"), in_: Some("poll") },
            speaks: vec!["message", "status", "question", "result", "error"],
            tools: ["reply", "status"].map(|t| format!("{}_{t}", self.cfg.name)).into(),
            needs: json!({"companion": [CAPABILITY]}),
            config_schema: json!({"type": "object", "properties": {
                "connect": {"type": "boolean", "default": true},
                "handles": {"type": "array", "maxItems": store::MAX_HANDLES, "items": {"type": "string"}},
                "companion": {"type": "string"},
                "project": {"type": "string"},
                "default_target": {"type": "string"},
                "target_aliases": {"type": "object", "additionalProperties": {"type": "string"}},
                "daily_cap": {"type": "integer", "minimum": 1},
            }}),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if self.connect {
            let (sender, frames) = mpsc::unbounded_channel();
            companion_server::listen(&app, CAPABILITY, Arc::new(watch::Queue(sender)));
            tokio::spawn(self.receive(app, frames));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let configured = !self.handles().is_empty();
        let missing = self.missing(app);
        let state = match (configured, self.connected()) {
            (false, _) => "not_configured",
            (true, true) => "connected",
            (true, false) => "disconnected",
        };
        let next_step = if configured { missing.first().map(String::as_str) } else { Some(SET_HANDLES) };
        let mut out = json!({
            "online": self.connected(), "configured": configured, "state": state, "next_step": next_step,
            "problems": if configured { missing } else { vec![] },
        });
        if owner {
            out["setup"] = self.setup(app);
        }
        out
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        let block = self.me.upgrade()?;
        let routes = Router::new().route("/api/connections/imessage/handles", patch(save_handles));
        Some(routes.layer(Extension(block)))
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let name = &self.cfg.name;
        match tool.strip_prefix(name.as_str()).and_then(|t| t.strip_prefix('_')) {
            Some("reply") => self.reply_tool(app, who, crate::types::args(args)?).await.map(Into::into),
            Some("status") => {
                let own = json!({"connected": self.connected(), "missing": self.missing(app), "setup": self.setup(app),
                                 "avatar": null, "transport_health": self.health.json()});
                chat::status(app, name, who, own).await.map(Into::into)
            }
            _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        chat::relay(app, &self.cfg.name, origin, reply, from).await
    }
}
