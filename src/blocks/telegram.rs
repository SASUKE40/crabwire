//! Telegram through the Bot API (docs/spec/33-chat-others.md sections 1 to 3, 5 and 10).
//!
//! [`poll`] keeps the connection and fetches messages, [`inbound`] turns them into `core::chat` messages, [`send`] posts
//! answers, [`identity`] and [`picture`] change the bot's name and picture, [`console`] serves the owner's pages.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{audit, chat, claims, notices},
    types::*,
    util,
};
use api::Failure;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tokio::task::AbortHandle;

mod api;
mod console;
mod identity;
mod inbound;
mod picture;
mod poll;
mod send;
mod status;
#[cfg(test)]
mod tests;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS telegram_offsets (
    block TEXT NOT NULL, bot INTEGER NOT NULL, next INTEGER NOT NULL, at REAL NOT NULL, PRIMARY KEY (block, bot)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS telegram_seen (
    block TEXT NOT NULL, chat INTEGER NOT NULL, title TEXT NOT NULL, type TEXT NOT NULL, at REAL NOT NULL,
    PRIMARY KEY (block, chat)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS telegram_topics (
    block TEXT NOT NULL, chat INTEGER NOT NULL, topic INTEGER NOT NULL, name TEXT NOT NULL, at REAL NOT NULL,
    PRIMARY KEY (block, chat, topic)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS telegram_topic_messages (
    block TEXT NOT NULL, chat INTEGER NOT NULL, message INTEGER NOT NULL, topic INTEGER NOT NULL, at REAL NOT NULL,
    PRIMARY KEY (block, chat, message)
) WITHOUT ROWID;
";

const API: &str = "https://api.telegram.org";
const TOKEN_ENV: &str = "TELEGRAM_BOT_TOKEN";
/// The space that takes direct messages while none is configured.
const DEFAULT_SPACE: &str = "default";
const ACK: &str = "\u{1F440}";
/// Chat ids, also as `<chat>:<topic>` where a setting can name a topic.
const PLACE_ID: &str = r"^-?[0-9]{1,24}(:[0-9]{1,24})?$";

static CHAT_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(chat::NUMERIC_ID).unwrap());
static USER_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[1-9][0-9]{0,23}$").unwrap());
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{5,16}:[A-Za-z0-9_-]{30,64}$").unwrap());

pub struct Telegram {
    me: Weak<Telegram>,
    cfg: BlockCfg,
    spaces: Vec<chat::Space>,
    /// Configured group to space label.
    groups: BTreeMap<i64, String>,
    dm_space: String,
    ack: Option<String>,
    persona_prefix: bool,
    connect: bool,
    /// The first Telegram block answers for the platform in the console.
    first: bool,
    api_url: String,
    /// Marks text that [`send`] signed and split as HTML. Random, so that no message can contain it.
    mark: String,
    link: Mutex<Link>,
    health: chat::Health,
    typing: Mutex<HashMap<String, AbortHandle>>,
}

/// What is known about the current connection.
#[derive(Default)]
struct Link {
    connected: bool,
    /// Another program receives this bot's messages.
    in_use: bool,
    bot: Option<Bot>,
    groups: BTreeMap<i64, Group>,
    avatar_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Bot {
    id: i64,
    username: String,
    name: String,
    /// Sees only commands, mentions and replies in groups.
    privacy_mode: bool,
}

/// Answer of the last look at a configured group.
#[derive(Debug, Clone, Default)]
struct Group {
    title: String,
    kind: String,
    reachable: bool,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let block = Telegram::new(app, cfg)?;
    chat::register(app, block.clone());
    Ok(block)
}

/// The configured spaces, else an implied one, so that the owner can write to the bot before anything is set up.
fn spaces(cfg: &BlockCfg) -> Result<Vec<chat::Space>> {
    let mut spaces = chat::parse_spaces(cfg, PLACE_ID, &["chats"])?;
    for space in &spaces {
        let users = |key: &str, ids: Vec<&String>| match ids.iter().find(|id| !USER_ID.is_match(id)) {
            Some(id) => Err(Error::invalid(format!(
                "blocks.{}.spaces.{}.{key}: '{id}' is not a Telegram user id",
                cfg.name, space.label
            ))),
            None => Ok(()),
        };
        users("owner_ids", space.owner_ids.iter().collect())?;
        users("known", space.known.keys().collect())?;
        users("command_senders", space.command_senders.iter().collect())?;
    }
    if spaces.is_empty() {
        spaces.push(chat::Space {
            label: DEFAULT_SPACE.into(),
            bot_posts_per_hour: 20,
            raw: json!({}),
            ..Default::default()
        });
    }
    Ok(spaces)
}

fn groups(cfg: &BlockCfg, spaces: &[chat::Space]) -> Result<BTreeMap<i64, String>> {
    let mut groups = BTreeMap::new();
    for space in spaces {
        let bad = |what: &str| Error::invalid(format!("blocks.{}.spaces.{}.chats: {what}", cfg.name, space.label));
        let chats = match &space.raw["chats"] {
            Value::Null => continue,
            Value::Array(chats) => chats,
            _ => return Err(bad("use a list of group ids")),
        };
        for chat in chats {
            let id = chat.as_i64().or_else(|| chat.as_str()?.trim().parse().ok()).filter(|id| *id < 0);
            let id = id.ok_or_else(|| bad("group ids are negative whole numbers"))?;
            if groups.insert(id, space.label.clone()).is_some() {
                return Err(bad(&format!("{id} is listed twice; a group belongs to one space")));
            }
        }
    }
    Ok(groups)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits between calls; tests run at a hundredth of the time.
fn pause(seconds: f64) -> tokio::time::Sleep {
    tokio::time::sleep(Duration::from_secs_f64(if cfg!(test) { seconds / 100.0 } else { seconds }))
}

impl Telegram {
    fn new(app: &SharedApp, mut cfg: BlockCfg) -> Result<Arc<Self>> {
        if cfg.str("token_env").is_none() && cfg.raw.is_object() {
            cfg.raw["token_env"] = TOKEN_ENV.into();
        }
        let spaces = spaces(&cfg)?;
        let groups = groups(&cfg, &spaces)?;
        let at = |key: &str, what: &str| Error::invalid(format!("blocks.{}.{key}: {what}", cfg.name));
        let dm_space = match &cfg.raw["dm_space"] {
            Value::Null => spaces[0].label.clone(),
            Value::String(label) if spaces.iter().any(|s| s.label == *label) => label.clone(),
            _ => return Err(at("dm_space", "use the label of one of the spaces")),
        };
        let ack = match cfg.raw.get("ack_reaction") {
            None => Some(ACK.to_string()),
            Some(Value::Null) => None,
            Some(Value::String(emoji)) if !emoji.trim().is_empty() => Some(emoji.trim().to_string()),
            Some(_) => return Err(at("ack_reaction", "use an emoji, or null for none")),
        };
        let flag = |key: &str| match &cfg.raw[key] {
            Value::Null => Ok(true),
            Value::Bool(on) => Ok(*on),
            _ => Err(at(key, "use true or false")),
        };
        let (persona_prefix, connect) = (flag("persona_prefix")?, flag("connect")?);
        let first = app.cfg.blocks().iter().find(|b| b.kind == cfg.kind).is_none_or(|b| b.name == cfg.name);
        let api_url = cfg.str("api_url").unwrap_or(API).trim_end_matches('/').to_string();
        Ok(Arc::new_cyclic(|me| Self {
            me: me.clone(),
            spaces,
            groups,
            dm_space,
            ack,
            persona_prefix,
            connect,
            first,
            api_url,
            mark: format!("\u{2}{}\u{2}", util::token(12)),
            link: Mutex::default(),
            health: chat::Health::default(),
            typing: Mutex::default(),
            cfg,
        }))
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn bot(&self) -> Option<Bot> {
        lock(&self.link).bot.clone()
    }

    fn space(&self, label: &str) -> Option<&chat::Space> {
        self.spaces.iter().find(|s| s.label == label)
    }

    fn tool(&self, action: &str) -> String {
        format!("{}_{action}", self.name().replace('-', "_"))
    }

    fn token(&self, app: &SharedApp) -> Option<String> {
        chat::bot_token(app, &self.cfg).map(|t| t.value)
    }

    fn token_env(&self) -> String {
        chat::token_env(&self.cfg)
    }

    // ---- Calls ----

    fn api<'a>(&'a self, app: &'a SharedApp, token: &'a str) -> api::Api<'a> {
        api::Api { http: &app.net.api, base: &self.api_url, token }
    }

    /// The token for calls outside the polling loop.
    fn usable_token(&self, app: &SharedApp) -> Result<String> {
        if !self.connect {
            return Err(Error::conflict(format!("{} has connect: false in its settings.", self.name())));
        }
        let token = self.token(app).ok_or_else(|| {
            Error::conflict(format!("Telegram has no bot token. {} makes a link for it.", self.tool("provision")))
        })?;
        if chat::token_is_rejected(app, &self.cfg)? {
            return Err(Error::conflict(format!(
                "Telegram refused the bot token. {} makes a link for a new one.",
                self.tool("provision")
            )));
        }
        Ok(token)
    }

    /// Calls a method with the current token; a rate limit is waited for once.
    async fn call(&self, app: &SharedApp, method: &str, body: Value) -> Result<Value> {
        let token = self.usable_token(app)?;
        let result = self.api(app, &token).call_patiently(method, &body).await;
        self.watched(app, &token, method, result).map_err(Error::from)
    }

    /// Calls a method once, for reactions and the like.
    async fn call_once(&self, app: &SharedApp, method: &str, body: Value) -> Result<Value> {
        let token = self.usable_token(app)?;
        let result = self.api(app, &token).call(method, &body).await;
        self.watched(app, &token, method, result).map_err(Error::from)
    }

    /// Notices a refused token in the answer of any call.
    fn watched<T>(
        &self,
        app: &SharedApp,
        token: &str,
        method: &str,
        result: std::result::Result<T, Failure>,
    ) -> std::result::Result<T, Failure> {
        if result.as_ref().is_err_and(|f| f.refuses_token(method)) {
            self.token_refused(app, token);
        }
        result
    }

    // ---- Refused tokens ----

    fn token_notice(&self) -> String {
        format!("telegram_token:{}", self.name())
    }

    fn token_refused(&self, app: &SharedApp, token: &str) {
        let known = chat::token_is_rejected(app, &self.cfg).unwrap_or(false);
        match chat::reject_token(app, &self.cfg, token) {
            Ok(true) => {}
            // A newer token is in use; this answer is about the old one.
            Ok(false) => return,
            Err(e) => return tracing::error!(block = self.name(), "refused token not recorded: {e}"),
        }
        *lock(&self.link) = Link::default();
        if known {
            return;
        }
        let env = self.token_env();
        let entry = audit::Entry::by(&Caller::system(self.name()), self.name(), "credential_rejected");
        audit::record(app, entry.target(&env).outcome("refused", ""));
        let field = claims::Field { name: env, label: "Telegram bot token".into(), kind: claims::Kind::Token };
        let title = format!("Replace the Telegram token of {}", self.name());
        let then =
            claims::Then { owner: self.name().into(), data: json!({"block": self.name(), "secret": "bot_token"}) };
        let how = match claims::create_replacement_link(app, &title, vec![field], then) {
            Ok((link, _)) => format!("Get a new one from @BotFather and save it here within 30 minutes: {link}"),
            Err(_) => format!("Get a new one from @BotFather and save it with a link from {}.", self.tool("provision")),
        };
        let text = format!("Telegram refused the bot token of {}. {how}", self.name());
        notices::raise(app, &self.token_notice(), &text, json!({"block": self.name()}));
    }

    // ---- Claims ----

    /// Tests a token the owner entered, before it is saved.
    async fn check_token(&self, app: &SharedApp, values: &Value) -> Result<()> {
        let Some(token) = values[self.token_env()].as_str().map(str::trim) else { return Ok(()) };
        if !TOKEN.is_match(token) {
            return Err(Error::invalid("Use a bot token. @BotFather shows it as numbers, a colon and letters."));
        }
        match self.api(app, token).call("getWebhookInfo", &json!({})).await {
            Ok(info) if poll::has_webhook(&info) => Err(Error::invalid(status::IN_USE)),
            Ok(_) => Ok(()),
            // The connection reports a refused token, with the steps to replace it.
            Err(Failure { code: Some(401 | 404), .. }) => Ok(()),
            Err(_) => Err(Error::invalid("Try the token link again when Telegram is available.")),
        }
    }
}

#[async_trait::async_trait]
impl Block for Telegram {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Telegram".into(),
            kind: "both",
            level: Level { out: Some("L1"), in_: Some("poll") },
            speaks: vec!["message", "status", "question", "result", "error"],
            tools: ["post", "status", "provision"].map(|t| self.tool(t)).into(),
            needs: json!({"secrets": [self.token_env()], "network": ["api.telegram.org"]}),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if self.connect {
            tokio::spawn(poll::run(self, app));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        status::health(self, app, owner)
    }

    fn routes(&self) -> Option<axum::Router<SharedApp>> {
        self.me.upgrade().map(console::routes)
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        #[derive(Deserialize)]
        struct ReplyArgs {
            #[serde(rename = "ref")]
            reference: String,
            text: String,
            #[serde(default = "yes")]
            r#final: bool,
        }
        fn yes() -> bool {
            true
        }
        let unknown = || Error::not_found(format!("Unknown tool: {tool}"));
        if who.auth == AuthKind::Internal && tool.starts_with("__") {
            return match tool {
                "__check_claim" => self.check_token(app, &args["values"]).await.map(|()| Value::Null.into()),
                // The polling loop notices the new token by itself.
                "__claimed" => Ok(Value::Null.into()),
                _ => Err(unknown()),
            };
        }
        let prefix = self.tool("");
        let tool_name = tool.replace('-', "_");
        let out = match tool_name.strip_prefix(&prefix).ok_or_else(unknown)? {
            "post" => {
                self.check_group(&args)?;
                chat::post(app, self.name(), who, args).await?
            }
            "status" => chat::status(app, self.name(), who, status::own(self, app)?).await?,
            "provision" => {
                chat::provision(app, self.name(), who, status::missing(self, app)?, status::setup(self, app)?)?
            }
            "reply" => {
                let a: ReplyArgs = crate::types::args(args)?;
                chat::reply_ref(app, self.name(), who, &a.reference, &a.text, a.r#final).await?
            }
            _ => return Err(unknown()),
        };
        Ok(out.into())
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        if reply.final_ {
            self.stop_typing(origin["handle"].as_str().unwrap_or_default());
        }
        chat::relay(app, self.name(), origin, reply, from).await
    }
}
