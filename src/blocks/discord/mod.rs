//! Discord bot (docs/spec/33-chat-others.md sections 1 to 4): gateway connection, REST calls, slash commands, threads
//! and posts under the name of the agent that answers. Routing is `core::chat`; this block is its [`Transport`].

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        audit,
        chat::{self, Health, Outbound, Platform, Space, Transport},
        claims, messaging,
        modes::Place,
    },
    types::*,
};
use cache::{Bot, Cache, Channel, Guild, is_id};
use reqwest::Method;
use rest::{Refusal, Rest};
use serde_json::{Map, Value, json};
use settings::Settings;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    sync::watch,
    task::{AbortHandle, JoinSet},
};

mod cache;
mod gateway;
mod identity;
mod inbound;
mod interactions;
mod outbound;
mod rest;
mod settings;
mod status;
#[cfg(test)]
mod tests;

/// Tables of this module; idempotent. Its few records are in the key-value table.
pub const SCHEMA: &str = "";

const TITLE: &str = "Discord";
/// Discord user ids that wrote to the bot in private, by block.
const DM_USERS: &str = "discord_dm_users";
/// Seconds between repeated setup hints to the owner.
const HINT_EVERY_S: f64 = 3600.0;
const HINTS: &str = "discord_hints";
/// Tests do not wait as long between attempts.
const PACE: f64 = if cfg!(test) { 0.02 } else { 1.0 };

fn pause(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds * PACE)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Owner of the Discord application, for spaces that name no owner.
#[derive(Debug, Clone, Default)]
struct AppOwner {
    /// The first lookup of this token has ended, well or not.
    tried: bool,
    id: Option<String>,
}

/// What became of the configured avatar in this connection.
#[derive(Debug, Clone, Default)]
struct Avatar {
    applied: bool,
    error: Option<String>,
}

pub struct Discord {
    cfg: BlockCfg,
    set: Settings,
    rest: Rest,
    cache: Mutex<Cache>,
    ready: AtomicBool,
    /// Close code that stopped the gateway for good.
    fatal: Mutex<Option<u16>>,
    /// Posting as an agent was refused for want of Manage Webhooks.
    webhooks_refused: AtomicBool,
    /// The notice about a failed event is open.
    event_failed: AtomicBool,
    transport_health: Health,
    owner_health: Health,
    app_owner: watch::Sender<AppOwner>,
    avatar: Mutex<Avatar>,
    /// Changes when a new token was saved.
    token_saved: watch::Sender<u64>,
    /// Work that belongs to the current token.
    tasks: Mutex<JoinSet<()>>,
    /// Typing indicators by conversation.
    typing: Mutex<HashMap<String, AbortHandle>>,
    /// First steps of the current session.
    settling: Mutex<Option<AbortHandle>>,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    Ok(create(app, cfg)?)
}

fn create(app: &SharedApp, mut cfg: BlockCfg) -> Result<Arc<Discord>> {
    if cfg.raw.is_null() {
        cfg.raw = json!({});
    }
    if cfg.str("token_env").is_none() {
        cfg.raw["token_env"] = "DISCORD_BOT_TOKEN".into();
    }
    let set = Settings::read(&cfg)?;
    let block = Arc::new(Discord {
        rest: Rest::new(set.api.as_ref()),
        cfg,
        set,
        cache: Mutex::default(),
        ready: AtomicBool::new(false),
        fatal: Mutex::default(),
        webhooks_refused: AtomicBool::new(false),
        event_failed: AtomicBool::new(false),
        transport_health: Health::default(),
        owner_health: Health::default(),
        app_owner: watch::Sender::default(),
        avatar: Mutex::default(),
        token_saved: watch::Sender::default(),
        tasks: Mutex::default(),
        typing: Mutex::default(),
        settling: Mutex::default(),
    });
    chat::register(app, block.clone());
    Ok(block)
}

/// 50 to 100 characters in three parts.
fn valid_token(token: &str) -> bool {
    let word = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
    (50..=100).contains(&token.len()) && token.split('.').count() == 3 && token.split('.').all(word)
}

#[async_trait::async_trait]
impl Block for Discord {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        let prefix = self.cfg.name.replace('-', "_");
        Manifest {
            id: self.cfg.kind.clone(),
            title: TITLE.into(),
            kind: "both",
            level: Level { out: Some("L3"), in_: Some("events") },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["reply"],
            tools: ["post", "status", "provision"].map(|t| format!("{prefix}_{t}")).into(),
            needs: json!({"secrets": [chat::token_env(&self.cfg)], "network": ["discord.com", "gateway.discord.gg"]}),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if self.cfg.raw["connect"] != false {
            tokio::spawn(self.supervise(app));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        self.block_health(app, owner)
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let name = &self.cfg.name;
        let unknown = || Error::not_found(format!("Unknown tool: {tool}"));
        if tool.starts_with("__") {
            if !matches!(who.auth, AuthKind::Internal | AuthKind::OwnerSession) {
                return Err(unknown());
            }
            return self.console(app, who, tool, args).await?.map(Into::into).ok_or_else(unknown);
        }
        let action = tool.strip_prefix(&name.replace('-', "_")).and_then(|t| t.strip_prefix('_'));
        let out = match action.ok_or_else(unknown)? {
            "post" => chat::post(app, name, who, args).await?,
            "status" => chat::status(app, name, who, self.own_status(app)?).await?,
            "provision" => chat::provision(app, name, who, self.missing(app)?, self.setup(app)?)?,
            _ => return Err(unknown()),
        };
        Ok(out.into())
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        chat::reply_ref(app, &self.cfg.name, who, conversation, &reply.text, reply.final_).await
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        if reply.final_
            && let Some(typing) = lock(&self.typing).remove(origin["handle"].as_str().unwrap_or_default())
        {
            typing.abort();
        }
        chat::relay(app, &self.cfg.name, origin, reply, from).await
    }
}

#[async_trait::async_trait]
impl Transport for Discord {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn platform(&self) -> Platform {
        Platform {
            title: TITLE,
            dm: true,
            groups: true,
            threads: true,
            mentions: true,
            native_commands: Some("discord"),
            owner_only: false,
            persona: self.set.personas,
            max_text: outbound::MAX_TEXT,
        }
    }

    /// Spaces that name no owner belong to the owner of the application.
    fn spaces(&self) -> Vec<Space> {
        let fallback = self.app_owner.borrow().id.clone();
        let mut spaces = self.set.spaces.clone();
        for space in spaces.iter_mut().filter(|s| s.owner_ids.is_empty()) {
            space.owner_ids.extend(fallback.clone());
        }
        spaces
    }

    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        self.post_part(app, out).await
    }

    async fn direct(&self, app: &SharedApp, _space: &str, user: &str) -> Result<Option<String>> {
        Ok(Some(self.open_dm(app, user).await?))
    }

    fn caps(&self) -> Value {
        json!({"edit": true, "reactions": true, "typing": true})
    }

    fn places(&self, _app: &SharedApp) -> Vec<Place> {
        let mut out = vec![];
        for space in &self.set.spaces {
            let Some(guild) = self.guild_of(&space.label) else { continue };
            let channels = lock(&self.cache).channels_of(&guild);
            out.extend(channels.into_iter().filter(Channel::takes_messages).map(|c| Place {
                space: space.label.clone(),
                kind: if c.is_forum() { "forum" } else { "channel" }.into(),
                channel: c.id,
                name: c.name,
                ..Place::default()
            }));
        }
        out
    }

    fn is_channel(&self, channel: &str) -> bool {
        is_id(channel)
    }

    fn split(&self, text: &str) -> Vec<String> {
        outbound::split(text)
    }
}

impl Discord {
    // ---- Calls with the bot token ----

    async fn call(
        &self,
        app: &SharedApp,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<Value, Refusal> {
        let token = chat::bot_token(app, &self.cfg).ok_or(Refusal::NoToken)?;
        let answer = self.rest.call(&app.net.api, method, path, Some(&token.value), body).await;
        self.note_answer(app, &token.value, answer)
    }

    /// Like [`Self::call`], but a 429 is final.
    async fn call_once(
        &self,
        app: &SharedApp,
        method: Method,
        path: &str,
        body: &Value,
    ) -> std::result::Result<Value, Refusal> {
        let token = chat::bot_token(app, &self.cfg).ok_or(Refusal::NoToken)?;
        let answer = self.rest.once(&app.net.api, method, path, Some(&token.value), Some(body)).await;
        self.note_answer(app, &token.value, answer.map_err(|(refusal, _)| refusal))
    }

    fn note_answer(
        &self,
        app: &SharedApp,
        token: &str,
        answer: std::result::Result<Value, Refusal>,
    ) -> std::result::Result<Value, Refusal> {
        if answer.as_ref().is_err_and(|e| e.status() == Some(401)) {
            self.token_refused(app, token);
        }
        answer
    }

    /// Remembers a refusal and sends the owner a link for a new token. A refusal of an older token changes nothing.
    fn token_refused(&self, app: &SharedApp, token: &str) {
        let known = chat::token_is_rejected(app, &self.cfg).unwrap_or(false);
        match chat::reject_token(app, &self.cfg, token) {
            Ok(true) if !known => {
                let who = Caller::system(&self.cfg.name);
                let entry = audit::Entry::by(&who, &self.cfg.name, "credential_rejected");
                audit::record(app, entry.target(chat::token_env(&self.cfg)));
                if let Err(e) = self.ask_for_token(app) {
                    tracing::warn!(block = self.cfg.name, "no link for a new token: {e}");
                }
            }
            Ok(_) => {}
            Err(e) => tracing::error!(block = self.cfg.name, "refused token not recorded: {e}"),
        }
    }

    fn ask_for_token(&self, app: &SharedApp) -> Result<()> {
        let block = &self.cfg.name;
        let label = "Discord bot token".to_string();
        let field = claims::Field { name: chat::token_env(&self.cfg), label, kind: claims::Kind::Token };
        let then = claims::Then { owner: block.clone(), data: json!({}) };
        let (link, _) = claims::create_replacement_link(app, "Replace the Discord bot token", vec![field], then)?;
        let sender =
            Caller { agent: "crabwire".into(), label: "crabwire".into(), trust: Trust::Agent, ..Caller::system(block) };
        let text = format!(
            "Discord refused the bot token of {block}. Reset it in the developer portal and enter the new one on this \
             page within 30 minutes: {link}"
        );
        let mail = messaging::Mail {
            to: "owner".into(),
            subject: None,
            title: Some("Discord needs a new bot token".into()),
            text,
            project: None,
            kind: "message".into(),
            provenance: Provenance::of(&sender),
            sender: sender.agent.clone(),
            origin: Value::Null,
            handle: None,
            files: vec![],
            extra: Map::new(),
        };
        messaging::deliver(app, mail).map(drop)
    }

    // ---- Which space a guild belongs to ----

    /// Guilds the auto space could bind to: joined, not named by another space, and owned by one of its owners.
    /// `None` while Discord has not described every joined guild yet.
    fn auto_candidates(&self) -> Option<Vec<Guild>> {
        let auto = self.set.auto_space()?;
        let owners = self.spaces().into_iter().find(|s| s.label == auto)?.owner_ids;
        let cache = lock(&self.cache);
        let mut open = cache.guilds.values().filter(|g| !self.set.guilds.contains_key(&g.id)).peekable();
        if open.clone().any(|g| g.owner.is_none()) {
            return None;
        }
        open.peek()?;
        Some(open.filter(|g| g.owner.as_ref().is_some_and(|o| owners.contains(o))).cloned().collect())
    }

    fn auto_guild(&self) -> Option<String> {
        match self.auto_candidates()?.as_slice() {
            [one] => Some(one.id.clone()),
            _ => None,
        }
    }

    fn space_of(&self, guild: &str) -> Option<String> {
        if let Some(label) = self.set.guilds.get(guild) {
            return Some(label.clone());
        }
        let auto = self.set.auto_space()?;
        self.auto_guild().filter(|g| g == guild).map(|_| auto.to_string())
    }

    fn guild_of(&self, label: &str) -> Option<String> {
        let named = self.set.guilds.iter().find(|(_, l)| *l == label).map(|(g, _)| g.clone());
        named.or_else(|| if self.set.auto_space() == Some(label) { self.auto_guild() } else { None })
    }

    fn space(&self, label: &str) -> Option<Space> {
        self.spaces().into_iter().find(|s| s.label == label)
    }

    fn bot(&self) -> Option<Bot> {
        lock(&self.cache).bot.clone()
    }

    fn application_id(&self) -> Option<String> {
        self.set.application_id.clone().or_else(|| self.bot()?.application_id)
    }

    // ---- Channels ----

    /// A channel from the cache, else from Discord.
    async fn channel(&self, app: &SharedApp, id: &str) -> std::result::Result<Channel, Refusal> {
        if let Some(channel) = lock(&self.cache).channels.get(id) {
            return Ok(channel.clone());
        }
        let raw = self.call(app, Method::GET, &format!("/channels/{id}"), None).await?;
        let channel = Channel::read(&raw, None).ok_or(Refusal::Transport)?;
        lock(&self.cache).channels.insert(channel.id.clone(), channel.clone());
        Ok(channel)
    }

    async fn open_dm(&self, app: &SharedApp, user: &str) -> std::result::Result<String, Refusal> {
        let raw = self.call(app, Method::POST, "/users/@me/channels", Some(&json!({"recipient_id": user}))).await?;
        let channel = Channel::read(&raw, None).ok_or(Refusal::Transport)?;
        let id = channel.id.clone();
        lock(&self.cache).channels.insert(id.clone(), channel);
        Ok(id)
    }

    /// Tells the owner in private what to set up, at most once an hour for each problem.
    async fn hint(&self, app: &SharedApp, problem: &str, text: &str) -> Result<()> {
        let owner = self.app_owner.borrow().id.clone();
        let owner = owner.or_else(|| self.set.spaces.iter().find_map(|s| s.owner_ids.first().cloned()));
        let Some(owner) = owner else { return Ok(()) };
        let key = format!("{}:{problem}", self.cfg.name);
        let now = crate::util::now();
        let last = app.store.kv_get(HINTS, &key)?.and_then(|t| t.parse::<f64>().ok());
        if last.is_some_and(|t| now - t < HINT_EVERY_S) {
            return Ok(());
        }
        app.store.kv_set(HINTS, &key, &now.to_string())?;
        let sent = async {
            let channel = self.open_dm(app, &owner).await?;
            let body = json!({"content": text, "allowed_mentions": {"parse": []}});
            self.call(app, Method::POST, &format!("/channels/{channel}/messages"), Some(&body)).await
        };
        if let Err(e) = sent.await {
            tracing::warn!(block = self.cfg.name, "setup hint not sent: {}", Error::from(e));
        }
        Ok(())
    }

    // ---- Requests of the claim page and the console ----

    /// Hidden tools for the server itself. `None` for an unknown name.
    ///
    /// - `__check_claim`, `__claimed`: a new token, see [`claims::Then`]
    /// - `__connection`: `{state, details}` of `GET /api/connections/discord`
    /// - `__avatar`: the bot's picture as `{media_type, data}` (base64)
    /// - `__identity`: the answer of `GET /api/bot-identities/<block>`
    /// - `__identity_set`: a change to it, see [`identity`]
    async fn console(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<Option<Value>> {
        Ok(Some(match tool {
            "__check_claim" => {
                let env = chat::token_env(&self.cfg);
                self.check_token(app, args["values"][&env].as_str().unwrap_or_default()).await?;
                json!({})
            }
            "__claimed" => {
                self.token_saved.send_modify(|n| *n += 1);
                json!({})
            }
            "__connection" => self.connection(app)?,
            "__avatar" => self.bot_picture(app).await?,
            "__identity" => self.identities(app)?,
            "__identity_set" => self.set_identity(app, who, args).await?,
            _ => return Ok(None),
        }))
    }

    /// Refuses what is no bot token, and what Discord does not take. A token cannot be checked while Discord is away.
    async fn check_token(&self, app: &SharedApp, token: &str) -> Result<()> {
        if !valid_token(token) {
            return Err(Error::invalid("Use a bot token. It is under Bot in the Discord developer portal."));
        }
        match self.rest.call(&app.net.api, Method::GET, "/users/@me", Some(token), None).await {
            Err(e) if !e.may_pass() => {
                Err(Error::invalid("Discord does not accept this token. Reset it in the developer portal."))
            }
            _ => Ok(()),
        }
    }

    // ---- Life of a token ----

    /// Drops everything that belongs to the token used so far.
    fn forget(&self) {
        *lock(&self.tasks) = JoinSet::new();
        lock(&self.typing).clear();
        *lock(&self.cache) = Cache::default();
        *lock(&self.fatal) = None;
        *lock(&self.avatar) = Avatar::default();
        self.ready.store(false, Relaxed);
        self.webhooks_refused.store(false, Relaxed);
        self.app_owner.send_replace(AppOwner::default());
    }

    /// Runs in the background until the token changes. Finished work is cleared away.
    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
        let mut tasks = lock(&self.tasks);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(work)
    }

    /// Finds the application's owner, retrying while Discord may answer later.
    async fn find_app_owner(self: Arc<Self>, app: SharedApp) {
        let key = format!("{}:owner", self.cfg.name);
        let token = chat::bot_token(&app, &self.cfg);
        let mut wait = 1.0;
        loop {
            let answer = self.call(&app, Method::GET, "/oauth2/applications/@me", None).await;
            if chat::bot_token(&app, &self.cfg) != token {
                return;
            }
            match answer {
                Ok(found) => {
                    self.owner_health.ok(&app, &key);
                    let id =
                        if found["team"].is_object() { &found["team"]["owner_user_id"] } else { &found["owner"]["id"] };
                    let id = id.as_str().filter(|id| is_id(id)).map(str::to_string);
                    self.app_owner.send_replace(AppOwner { tried: true, id });
                    return;
                }
                Err(e) => {
                    self.owner_health.failed(&app, &key, TITLE);
                    self.app_owner.send_modify(|o| o.tried = true);
                    if e.status().is_some_and(|s| (400..500).contains(&s) && s != 429) {
                        return;
                    }
                }
            }
            tokio::time::sleep(pause(wait)).await;
            wait = f64::min(wait * 2.0, 60.0);
        }
    }

    /// Waits for the first answer about the application's owner where trust or a binding depends on it.
    async fn owners_known(&self) {
        if self.set.spaces.iter().any(|s| s.owner_ids.is_empty()) {
            let mut owner = self.app_owner.subscribe();
            let _ = tokio::time::timeout(Duration::from_secs(10), owner.wait_for(|o| o.tried)).await;
        }
    }
}
