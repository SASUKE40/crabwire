//! Lark and Feishu as a chat platform (docs/spec/33-chat-others.md section 7). Messages arrive as encrypted events on
//! a webhook; answers and posts go out through the open platform API.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        audit,
        chat::{self, Health, Outbound, Platform, Space, Transport},
        claims,
        modes::Place,
        projects,
    },
    types::*,
};
use axum::{Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
use messages::Seen;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak},
};
use tokio::sync::{Notify, mpsc, watch};
use url::Url;

mod api;
mod messages;
mod webhook;
mod worker;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = messages::SCHEMA;

const TITLE: &str = "Lark";
const ACTIONS: [&str; 3] = ["post", "status", "provision"];
/// Ids of people and chats, wherever the shared settings take an id.
const ID: &str = r"^(?:ou|oc)_[A-Za-z0-9]{1,128}$";
const KV: &str = "lark";
/// Events waiting to be handled.
const QUEUE: usize = 256;
const SEEN_CHATS: usize = 32;

static USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ou_[A-Za-z0-9]{1,128}$").unwrap());
static CHAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^oc_[A-Za-z0-9]{1,128}$").unwrap());
static MESSAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^om_[A-Za-z0-9]{1,128}$").unwrap());
static THREAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^omt_[A-Za-z0-9]{1,128}$").unwrap());
static APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^cli_[A-Za-z0-9]{1,120}$").unwrap());

pub struct Lark {
    cfg: BlockCfg,
    domain: &'static str,
    base: Url,
    spaces: Vec<Space>,
    /// Label of the space that takes direct chats.
    dm_space: String,
    health: Health,
    live: Mutex<Live>,
    memory: Mutex<Memory>,
    bot: watch::Sender<Option<Bot>>,
    queue: mpsc::Sender<Value>,
    waiting: Mutex<Option<mpsc::Receiver<Value>>>,
    /// The owner saved the same credentials again. Others are noticed by themselves.
    renewed: Notify,
    me: Weak<Lark>,
}

/// State of the connection.
#[derive(Default)]
struct Live {
    connected: bool,
    /// Lark did not take the application id and secret.
    refused: bool,
    /// Tenant access token and the time it is used until.
    access: Option<(String, f64)>,
    /// Ids of the latest events.
    events: VecDeque<String>,
}

/// What must survive a restart.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    /// Lark reached the request URL with the credentials in use.
    verified: bool,
    /// Newest first.
    seen_chats: VecDeque<SeenChat>,
    /// Direct chats of owners.
    dms: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SeenChat {
    id: String,
    /// `p2p` or `group`.
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Bot {
    open_id: String,
    name: String,
}

/// Saved as one sealed value, so there is never half a set.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Credentials {
    app_id: String,
    app_secret: String,
    verification_token: String,
    encrypt_key: String,
}

impl Credentials {
    fn parse(values: &Value) -> Result<Self> {
        let read = |key: &str| {
            let text = values[key].as_str().map(str::trim).unwrap_or_default();
            let ok = (1..=512).contains(&text.chars().count()) && !text.contains(char::is_control);
            ok.then(|| text.to_string())
                .ok_or_else(|| Error::invalid(format!("{key} must have 1 to 512 printable characters.")))
        };
        let out = Self {
            app_id: read("app_id")?,
            app_secret: read("app_secret")?,
            verification_token: read("verification_token")?,
            encrypt_key: read("encrypt_key")?,
        };
        if !APP.is_match(&out.app_id) {
            return Err(Error::invalid("app_id must be the id of an application; it begins with cli_."));
        }
        Ok(out)
    }
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let settings = Settings::read(cfg)?;
    let stored = app.store.kv_get(KV, &settings.cfg.name)?;
    let memory = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let block = Arc::new_cyclic(|me| Lark::new(settings, memory, me.clone()));
    chat::register(app, block.clone());
    Ok(block)
}

/// Body of `POST /api/connections/lark/credentials`: saves `{app_id, app_secret, verification_token, encrypt_key}` for
/// the named Lark block, or the first one. 404 without such a block, 400 for a bad value, 503 when nothing was saved.
pub async fn save_credentials(app: &SharedApp, block: Option<&str>, values: Value) -> Result<()> {
    let mut blocks = app.blocks().values().filter(|b| b.cfg().kind == "lark");
    let found = blocks.find(|b| block.is_none_or(|name| b.cfg().name == name));
    let found = found.ok_or_else(|| Error::not_found("There is no Lark connection with this name."))?;
    found.call_tool(app, &Caller::system("console"), SAVE, values).await.map(drop)
}

/// Hidden tool behind [`save_credentials`].
const SAVE: &str = "__save_credentials";

/// The checked configuration.
struct Settings {
    cfg: BlockCfg,
    domain: &'static str,
    base: Url,
    spaces: Vec<Space>,
    dm_space: String,
}

impl Settings {
    fn read(mut cfg: BlockCfg) -> Result<Self> {
        let bad = |cfg: &BlockCfg, key: &str, what: &str| Error::invalid(format!("blocks.{}.{key}: {what}", cfg.name));
        let (domain, host) = match cfg.get("domain").map(Value::as_str) {
            None | Some(Some("lark")) => ("lark", "https://open.larksuite.com"),
            Some(Some("feishu")) => ("feishu", "https://open.feishu.cn"),
            _ => return Err(bad(&cfg, "domain", "use lark or feishu")),
        };
        let base = Url::parse(cfg.str("api_url").unwrap_or(host));
        let base = base.map_err(|_| bad(&cfg, "api_url", "not a valid address"))?;

        if cfg.raw["spaces"].is_null() || cfg.raw["spaces"].as_object().is_some_and(|s| s.is_empty()) {
            cfg.raw["spaces"] = json!({"default": {}});
        }
        for key in ["project", "default_target"] {
            let Some(value) = cfg.get(key).cloned() else { continue };
            if value.as_str().is_none_or(|v| v.trim().is_empty() || (key == "project" && !projects::valid_slug(v))) {
                return Err(bad(&cfg, key, "use the slug of a project or target"));
            }
            for (_, space) in cfg.raw["spaces"].as_object_mut().into_iter().flatten() {
                if space.is_null() || (space.is_object() && space.get(key).is_none()) {
                    space[key] = value.clone();
                }
            }
        }
        let spaces = chat::parse_spaces(&cfg, ID, &["chats"])?;
        let mut listed: Vec<&str> = vec![];
        for space in &spaces {
            let at = |key: &str| format!("spaces.{}.{key}", space.label);
            for (key, ids) in [("owner_ids", &space.owner_ids), ("command_senders", &space.command_senders)] {
                if !ids.iter().all(|id| USER.is_match(id)) {
                    return Err(bad(&cfg, &at(key), "use the ids of people, which begin with ou_"));
                }
            }
            let chats = &space.raw["chats"];
            let is_list = chats.is_null() || chats.as_array().is_some_and(|c| c.len() == chats_of(space).count());
            if !is_list || !chats_of(space).all(|c| CHAT.is_match(c)) {
                return Err(bad(&cfg, &at("chats"), "use a list of chat ids, which begin with oc_"));
            }
            for chat in chats_of(space) {
                if listed.contains(&chat) {
                    return Err(bad(&cfg, &at("chats"), &format!("{chat} is listed twice")));
                }
                listed.push(chat);
            }
        }
        let first = spaces.first().map(|s| s.label.clone()).unwrap_or_default();
        let dm_space = match cfg.get("dm_space") {
            None => first,
            Some(label) => match spaces.iter().find(|s| *label == s.label.as_str()) {
                Some(space) => space.label.clone(),
                None => return Err(bad(&cfg, "dm_space", "use the label of a space")),
            },
        };
        Ok(Self { cfg, domain, base, spaces, dm_space })
    }
}

fn chats_of(space: &Space) -> impl Iterator<Item = &str> {
    space.raw["chats"].as_array().into_iter().flatten().filter_map(Value::as_str)
}

impl Lark {
    fn new(settings: Settings, memory: Memory, me: Weak<Self>) -> Self {
        let Settings { cfg, domain, base, spaces, dm_space } = settings;
        let (queue, waiting) = mpsc::channel(QUEUE);
        Self {
            cfg,
            domain,
            base,
            spaces,
            dm_space,
            health: Health::default(),
            live: Mutex::default(),
            memory: Mutex::new(memory),
            bot: watch::Sender::new(None),
            queue,
            waiting: Mutex::new(Some(waiting)),
            renewed: Notify::new(),
            me,
        }
    }

    /// Do not hold it across an await.
    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the stored memory. It is written only when something is different.
    fn remember(&self, app: &SharedApp, change: impl FnOnce(&mut Memory)) -> Result<()> {
        let mut memory = self.memory();
        let before = memory.clone();
        change(&mut memory);
        if *memory != before {
            app.store.kv_set(KV, &self.cfg.name, &serde_json::to_string(&*memory)?)?;
        }
        Ok(())
    }

    fn connects(&self) -> bool {
        self.cfg.raw["connect"] != false
    }

    fn tool(&self, action: &str) -> String {
        format!("{}_{action}", self.cfg.name.replace('-', "_"))
    }

    fn secret_name(&self) -> String {
        format!("{}_CREDENTIALS", self.cfg.name.to_uppercase().replace('-', "_"))
    }

    fn credentials(&self, app: &SharedApp) -> Option<Credentials> {
        let text = claims::secret(app, &self.secret_name())?;
        Credentials::parse(&serde_json::from_str(&text).ok()?).ok()
    }

    fn save(&self, app: &SharedApp, who: &Caller, values: &Value) -> Result<()> {
        let credentials = Credentials::parse(values)?;
        let again = self.credentials(app).is_some_and(|c| c == credentials);
        let failed = |e: Error| {
            tracing::error!(block = self.cfg.name, "credentials not saved: {e}");
            Error::new(503, "unavailable", "The credentials could not be saved. Try again.")
        };
        claims::store_secret(app, &self.secret_name(), &serde_json::to_string(&credentials)?).map_err(failed)?;
        self.remember(app, |m| m.verified = false).map_err(failed)?;
        if again {
            self.renewed.notify_one();
        }
        audit::record(app, audit::Entry::by(who, &self.cfg.name, "secret_claim").target(self.secret_name()));
        Ok(())
    }

    /// The space of a group: the one that lists it, or the only one when that has no list.
    fn space_of(&self, chat: &str) -> Option<&Space> {
        if let [only] = self.spaces.as_slice()
            && chats_of(only).next().is_none()
        {
            return Some(only);
        }
        self.spaces.iter().find(|s| chats_of(s).any(|c| c == chat))
    }

    fn direct_space(&self) -> Option<&Space> {
        self.spaces.iter().find(|s| s.label == self.dm_space)
    }

    fn check_chat(&self, space: &str, chat: &str) -> Result<()> {
        let memory = self.memory();
        let direct =
            memory.dms.values().any(|c| c == chat) || memory.seen_chats.iter().any(|c| c.kind == "p2p" && c.id == chat);
        let of_space = (direct && self.dm_space == space) || self.space_of(chat).is_some_and(|s| s.label == space);
        if of_space { Ok(()) } else { Err(Error::invalid("Choose a Lark chat in this space.")) }
    }

    fn request_url(&self, app: &SharedApp) -> Option<String> {
        Some(format!("{}{}", app.cfg.public_url()?, self.path()))
    }

    fn path(&self) -> String {
        format!("/lark/{}/events", self.cfg.name)
    }

    /// Page where the owner enters the credentials.
    fn page(&self, app: &SharedApp) -> String {
        format!("{}/connections/lark", app.cfg.public_url().unwrap_or_default())
    }

    fn missing(&self, app: &SharedApp) -> Vec<String> {
        let mut out = vec![];
        if self.credentials(app).is_none() {
            out.push(format!("Save the four values of the Lark app at {}.", self.page(app)));
        } else if self.live().refused {
            out.push(format!("Lark refused the app id or secret. Save the right values at {}.", self.page(app)));
        }
        if !self.memory().verified {
            let url = self.request_url(app).unwrap_or_else(|| self.path());
            out.push(format!("Set {url} as the request URL under Events in the Lark developer console."));
        }
        for space in self.spaces.iter().filter(|s| s.owner_ids.is_empty()) {
            out.push(format!(
                "Set blocks.{}.spaces.{}.owner_ids. Write to the bot, then look up your id in {}.",
                self.cfg.name,
                space.label,
                self.tool("status")
            ));
        }
        out
    }

    fn setup(&self, app: &SharedApp) -> Value {
        let mut owners: Vec<&String> = self.spaces.iter().flat_map(|s| &s.owner_ids).collect();
        owners.sort();
        owners.dedup();
        let memory = self.memory().clone();
        json!({
            "domain": self.domain, "request_url": self.request_url(app),
            "credentials_saved": self.credentials(app).is_some(), "request_verified": memory.verified,
            "bot_name": self.bot.borrow().as_ref().map(|b| b.name.clone()), "seen_chats": memory.seen_chats,
            "owner_ids": owners,
        })
    }

    async fn status(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        let own = json!({
            "connected": self.live().connected, "missing": self.missing(app), "setup": self.setup(app),
            "transport_health": self.health.json(),
        });
        chat::status(app, &self.cfg.name, who, own).await
    }

    fn provision(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        if !who.owner {
            return Err(Error::forbidden("provisioning is the owner's"));
        }
        if app.cfg.public_url().is_none() {
            return Err(Error::invalid("Set public_url first: Lark sends its events to that address."));
        }
        Ok(json!({
            "missing": self.missing(app), "setup": self.setup(app), "link": self.page(app),
            "next": format!("Ask the owner to open the link and enter the four values from the Lark developer console \
                             there. Never ask for them in a message. Then check {}.", self.tool("status")),
        }))
    }

    /// Replaces the text of a message the bot sent.
    pub async fn edit(&self, app: &SharedApp, message: &str, text: &str) -> Result<()> {
        if !MESSAGE.is_match(message) {
            return Err(Error::invalid("The message id must begin with om_."));
        }
        let body = json!({"msg_type": "text", "content": json!({"text": text}).to_string()});
        self.call(app, reqwest::Method::PUT, &format!("im/v1/messages/{message}"), Some(&body)).await.map(drop)
    }

    /// The message to answer for an id that a person, an agent or the chat layer named. One that was not seen before is
    /// looked up, because it could be from another chat.
    async fn answerable(&self, app: &SharedApp, chat: &str, id: &str) -> Result<Seen> {
        let block = &self.cfg.name;
        let elsewhere = || Error::invalid("This message is not in the chat.");
        if THREAD.is_match(id) {
            let root = messages::by_thread(app, block, id)?.filter(|m| m.chat == chat);
            return root.ok_or_else(|| {
                Error::invalid("crabwire has not seen this thread. Use the id of one of its messages.")
            });
        }
        if !MESSAGE.is_match(id) {
            return Err(Error::invalid("thread must be the id of a message (om_...) or thread (omt_...)"));
        }
        if let Some(known) = messages::find(app, block, id)? {
            return if known.chat == chat { Ok(known) } else { Err(elsewhere()) };
        }
        let found = self.call(app, reqwest::Method::GET, &format!("im/v1/messages/{id}"), None).await?;
        let found = Seen::read(&found["data"]["items"][0]).filter(|m| m.id == id && m.chat == chat);
        let found = found.ok_or_else(elsewhere)?;
        messages::note(app, block, &found)?;
        Ok(found)
    }
}

#[async_trait::async_trait]
impl Block for Lark {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: TITLE.into(),
            kind: "both",
            level: Level { out: Some("L1"), in_: Some("webhook") },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["reply"],
            tools: ACTIONS.iter().map(|a| self.tool(a)).collect(),
            needs: json!({"network": [self.base.host_str().unwrap_or_default()]}),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        let events = self.waiting.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let (true, Some(events)) = (self.connects(), events) {
            tokio::spawn(worker::connect(self.clone(), app.clone()));
            tokio::spawn(worker::handle(self, app, events));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let mut out = json!({
            "online": self.live().connected, "configured": self.credentials(app).is_some(),
            "next_step": self.missing(app).first(), "problems": [],
        });
        if owner {
            out["setup"] = self.setup(app);
            out["transport_health"] = self.health.json();
        }
        out
    }

    fn routes(&self) -> Option<Router<SharedApp>> {
        let block = self.me.upgrade()?;
        let receive = move |State(app): State<SharedApp>, headers: HeaderMap, body: Bytes| async move {
            block.receive(&app, &headers, &body)
        };
        Some(Router::new().route(&self.path(), post(receive)))
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        chat::reply_ref(app, &self.cfg.name, who, conversation, &reply.text, reply.final_).await
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        chat::relay(app, &self.cfg.name, origin, reply, from).await
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        if tool == SAVE && who.auth == AuthKind::Internal {
            return self.save(app, who, &args).map(|()| json!({"ok": true}).into());
        }
        match ACTIONS.into_iter().find(|a| self.tool(a) == tool) {
            Some("post") => chat::post(app, &self.cfg.name, who, args).await.map(Into::into),
            Some("status") => self.status(app, who).await.map(Into::into),
            Some(_) => self.provision(app, who).map(Into::into),
            None => Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
    }
}

#[async_trait::async_trait]
impl Transport for Lark {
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
            native_commands: None,
            owner_only: false,
            persona: false,
            max_text: 4000,
        }
    }

    fn spaces(&self) -> Vec<Space> {
        self.spaces.clone()
    }

    fn caps(&self) -> Value {
        json!({"edit": true, "reactions": true})
    }

    fn places(&self, _app: &SharedApp) -> Vec<Place> {
        let place = |space: &Space, chat: &str| Place {
            block: self.cfg.name.clone(),
            space: space.label.clone(),
            channel: chat.into(),
            name: chat.into(),
            kind: "group".into(),
            project: chat::mapped_project(space, &[chat]),
            ..Place::default()
        };
        self.spaces.iter().flat_map(|s| chats_of(s).map(move |chat| place(s, chat))).collect()
    }

    fn is_channel(&self, channel: &str) -> bool {
        CHAT.is_match(channel)
    }

    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        self.check_chat(&out.space, &out.channel)?;
        let mut body = json!({"msg_type": "text", "content": json!({"text": out.text}).to_string()});
        let path = match out.reply_to.as_ref().or(out.root.as_ref()) {
            Some(id) => {
                let message = self.answerable(app, &out.channel, id).await?;
                body["reply_in_thread"] = message.thread.is_some().into();
                format!("im/v1/messages/{}/reply", message.id)
            }
            None => {
                body["receive_id"] = out.channel.as_str().into();
                "im/v1/messages?receive_id_type=chat_id".into()
            }
        };
        let sent = self.call(app, reqwest::Method::POST, &path, Some(&body)).await?;
        let id = sent["data"]["message_id"].as_str();
        let id = id.ok_or_else(|| Error::upstream("Lark did not say which message was sent."))?;
        if let Some(seen) = Seen::read(&sent["data"]) {
            messages::note(app, &self.cfg.name, &Seen { chat: out.channel.clone(), ..seen })?;
        }
        Ok(id.to_string())
    }

    /// Known once the person wrote to the bot.
    async fn direct(&self, _app: &SharedApp, _space: &str, user: &str) -> Result<Option<String>> {
        let memory = self.memory();
        let seen = || memory.seen_chats.iter().find(|c| c.kind == "p2p" && c.user_id.as_deref() == Some(user));
        Ok(memory.dms.get(user).cloned().or_else(|| seen().map(|c| c.id.clone())))
    }
}

#[cfg(test)]
mod tests;
