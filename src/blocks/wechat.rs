//! WeChat through Tencent's iLink bot API (docs/spec/33-chat-others.md section 8). The owner signs a bot in with a QR
//! code and talks to it in one direct chat. The bot can only answer: every answer needs the context token of a
//! message from the last day.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::{self, BlockCfg},
    core::{
        audit,
        chat::{self, Outbound, Platform, Space, Transport},
        conversations, notices,
    },
    types::*,
    util,
};
use api::{Client, Fault, Hosts, NORMAL};
use binding::{Account, Binding};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;

mod api;
mod binding;
mod console;
mod login;
mod receive;
#[cfg(test)]
mod tests;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = binding::SCHEMA;

const TITLE: &str = "WeChat";
/// Its only space.
const SPACE: &str = "owner";
const PLATFORM: Platform = Platform {
    title: TITLE,
    dm: true,
    groups: false,
    threads: false,
    mentions: false,
    native_commands: None,
    owner_only: true,
    persona: false,
    max_text: 4096,
};
/// Keys of other chat blocks that have no meaning with one owner and one chat.
const REFUSED: [&str; 6] = ["spaces", "owner_ids", "token_env", "channel", "channels", "chats"];
const UNREADABLE: &str = "The saved WeChat sign-in cannot be read with this instance's key. Restore the claim-key file in the data directory.";
const NO_CONTEXT: &str = "Reply to a recent message from the WeChat owner. WeChat takes answers for 24 hours only.";

pub struct Wechat {
    cfg: BlockCfg,
    me: Weak<Self>,
    hosts: Hosts,
    /// False keeps the block without a connection.
    connect: bool,
    project: Option<String>,
    default_target: Option<String>,
    account: RwLock<Account>,
    /// Told when `account` changes.
    changed: watch::Sender<()>,
    login: login::Login,
    health: chat::Health,
    /// The last poll worked.
    online: AtomicBool,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let block = create(app, cfg)?;
    chat::register(app, block.clone());
    Ok(block)
}

fn create(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<Wechat>> {
    let path = format!("blocks.{}", cfg.name);
    if app.cfg.blocks().iter().filter(|b| b.kind == cfg.kind).count() > 1 {
        return Err(config::error(format!("{path}: only one WeChat block can be configured.")));
    }
    if let Some(key) = REFUSED.iter().find(|k| cfg.get(k).is_some()) {
        return Err(config::error(format!(
            "{path}.{key} is not a WeChat setting. The QR code decides who the owner is."
        )));
    }
    // Checks the settings that all chat blocks share.
    chat::parse_spaces(&cfg, chat::NUMERIC_ID, &[])?;
    let text = |key: &str| match cfg.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        Some(_) => Err(config::error(format!("{path}.{key} must be text."))),
    };
    let account = binding::load(app, &cfg.name)?;
    let state = match &account {
        Account::None => login::State::Idle,
        Account::Unreadable => login::State::Error,
        Account::Bound { ended: false, .. } => login::State::Confirmed,
        Account::Bound { ended: true, .. } => login::State::Reconnect,
    };
    let block = Wechat {
        me: Weak::new(),
        hosts: Hosts::new(&cfg)?,
        connect: cfg.get("connect") != Some(&Value::Bool(false)),
        project: text("project")?,
        default_target: text("default_target")?.map(|t| t.to_lowercase()),
        account: RwLock::new(account),
        changed: watch::Sender::new(()),
        login: login::Login::new(state),
        health: chat::Health::default(),
        online: AtomicBool::new(false),
        cfg,
    };
    Ok(Arc::new_cyclic(|me| Wechat { me: me.clone(), ..block }))
}

/// Doubling waits up to 30 s.
struct Backoff {
    first: Duration,
    now: Duration,
}

impl Backoff {
    fn new(first_s: u64) -> Self {
        let first = Duration::from_secs(first_s);
        Self { first, now: first }
    }
    fn next(&mut self) -> Duration {
        let wait = self.now;
        self.now = (wait * 2).min(Duration::from_secs(30));
        wait
    }
    fn reset(&mut self) {
        self.now = self.first;
    }
}

#[derive(Deserialize)]
struct ReplyArgs {
    #[serde(rename = "ref")]
    reference: String,
    text: String,
}

impl Wechat {
    fn account(&self) -> Account {
        self.account.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_account(&self, app: &SharedApp, account: Account) {
        *self.account.write().unwrap_or_else(|e| e.into_inner()) = account;
        self.changed.send_replace(());
        app.bus.emit(crate::bus::Event::Changed { topic: "connections" });
    }

    fn owner_id(&self) -> Option<String> {
        match self.account() {
            Account::Bound { binding, .. } => Some(binding.owner_id),
            _ => None,
        }
    }

    fn notice_key(&self) -> String {
        format!("wechat_session:{}", self.cfg.name)
    }

    fn page(&self, app: &SharedApp) -> String {
        format!("{}/connections/wechat", app.cfg.public_url().unwrap_or_default())
    }

    /// WeChat refused `binding` for good. Does nothing when a newer sign-in replaced it meanwhile.
    fn end_session(&self, app: &SharedApp, binding: &Binding) {
        match self.account() {
            Account::Bound { binding: current, ended: false } if current == *binding => {}
            _ => return,
        }
        if let Err(e) = binding::set_ended(app, &self.cfg.name) {
            tracing::error!("end of the WeChat session not stored: {}", e.message);
        }
        self.online.store(false, Ordering::Relaxed);
        self.login.session_ended();
        self.set_account(app, Account::Bound { binding: binding.clone(), ended: true });
        let text = format!("WeChat signed crabwire out. Scan a new QR code on {}.", self.page(app));
        notices::raise(app, &self.notice_key(), &text, json!({"block": self.cfg.name}));
    }

    fn space(&self) -> Space {
        Space {
            label: SPACE.into(),
            owner_ids: self.owner_id().into_iter().collect(),
            default_target: self.default_target.clone(),
            project: self.project.clone(),
            bot_posts_per_hour: 20,
            raw: json!({}),
            ..Space::default()
        }
    }

    /// The working session and the token for an answer to `message` in the chat with `user`.
    fn route_to(&self, app: &SharedApp, user: &str, message: &str) -> Result<(Binding, String)> {
        let binding = match self.account() {
            Account::Bound { binding, ended: false } => binding,
            Account::Bound { .. } => return Err(Fault::Ended.into()),
            _ => return Err(Error::conflict("WeChat is not connected. The owner has to scan the QR code first.")),
        };
        if user != binding.owner_id {
            return Err(Error::forbidden("WeChat answers go only to the connected owner."));
        }
        let context = binding::context(app, &self.cfg.name, message)?.ok_or_else(|| Error::conflict(NO_CONTEXT))?;
        Ok((binding, context))
    }

    /// Sends one message and returns its id.
    async fn send_text(&self, app: &SharedApp, binding: &Binding, context: &str, text: &str) -> Result<String> {
        let id = format!("crabwire-{}", hex::encode(util::random_bytes::<16>()));
        let body = json!({"msg": {
            "from_user_id": "", "to_user_id": binding.owner_id, "client_id": id, "message_type": 2, "message_state": 2,
            "context_token": context, "item_list": [{"type": 1, "text_item": {"text": text}}],
        }});
        let client = Client { http: &app.net.api, base: &binding.base_url, token: Some(&binding.token) };
        let mut sent = client.post("sendmessage", body.clone(), NORMAL).await;
        if sent == Err(Fault::Busy) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            sent = client.post("sendmessage", body, NORMAL).await;
        }
        if sent == Err(Fault::Ended) {
            self.end_session(app, binding);
        }
        sent?;
        Ok(id)
    }

    fn connected(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    fn missing(&self, app: &SharedApp) -> Vec<String> {
        if !self.connect {
            return vec![];
        }
        match self.account() {
            Account::None => vec![format!("Scan the QR code with WeChat on {}.", self.page(app))],
            Account::Unreadable => vec![UNREADABLE.into()],
            Account::Bound { ended: true, .. } => {
                vec![format!("WeChat ended the session. Scan a new QR code on {}.", self.page(app))]
            }
            Account::Bound { .. } => vec![],
        }
    }

    fn setup(&self) -> Value {
        let possible = self.connect && !matches!(self.account(), Account::Unreadable);
        json!({"owner_id": self.owner_id(), "transport_health": self.health.json(), "login": self.login.json(possible)})
    }

    async fn reply_tool(&self, app: &SharedApp, who: &Caller, a: ReplyArgs) -> Result<Value> {
        let (name, reference) = (&self.cfg.name, a.reference.trim());
        // Answers are posted in the background, so what cannot work is refused here.
        if let Some(c) = conversations::get(app, reference)?
            && c.owner == who.agent
            && c.origin_block() == Some(name)
        {
            let at = |key: &str| c.origin[key].as_str().unwrap_or_default();
            self.route_to(app, at("channel"), at("message"))?;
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

#[async_trait::async_trait]
impl Transport for Wechat {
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
        let (binding, context) = self.route_to(app, &out.channel, out.reply_to.as_deref().unwrap_or_default())?;
        self.send_text(app, &binding, &context, &out.text).await
    }
}

#[async_trait::async_trait]
impl Block for Wechat {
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
            needs: json!({"network": ["*.weixin.qq.com"]}),
            config_schema: json!({"type": "object", "properties": {
                "connect": {"type": "boolean", "default": true},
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
            tokio::spawn(self.receive(app));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let bound = matches!(self.account(), Account::Bound { .. });
        let missing = self.missing(app);
        let state = match (bound, self.connected()) {
            (false, _) => "not_configured",
            (true, true) => "connected",
            (true, false) => "disconnected",
        };
        let mut out = json!({
            "online": self.connected(), "configured": bound, "state": state, "next_step": missing.first(),
            "problems": if bound { missing } else { vec![] },
        });
        if owner {
            out["setup"] = self.setup();
        }
        out
    }

    fn routes(&self) -> Option<axum::Router<SharedApp>> {
        self.me.upgrade().map(console::routes)
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let name = &self.cfg.name;
        match tool.strip_prefix(name.as_str()).and_then(|t| t.strip_prefix('_')) {
            Some("reply") => self.reply_tool(app, who, crate::types::args(args)?).await.map(Into::into),
            Some("status") => {
                let own = json!({"connected": self.connected(), "missing": self.missing(app), "setup": self.setup(),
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
