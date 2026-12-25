//! Matrix rooms as a chat platform (docs/spec/33-chat-others.md section 6). A sync loop reads messages; answers and
//! posts go out as room events. Encrypted rooms are neither read nor written.

use super::{Block, Level, Manifest, Reply};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        chat::{self, Health, Outbound, Platform, Space, Transport},
        modes::Place,
        projects,
    },
    types::*,
    util,
};
use api::Api;
use regex::Regex;
use rooms::Live;
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Notify;
use url::Url;

mod api;
mod events;
mod rooms;
mod sync;

/// Tables of this module; idempotent. What a sync has to remember is one `kv` entry per account.
pub const SCHEMA: &str = "";

const TITLE: &str = "Matrix";
const ACTIONS: [&str; 3] = ["post", "status", "provision"];
/// Ids of people and rooms, wherever the shared settings take an id.
const ID: &str = r"^(?:@[^:\s]+:[^/\s]+|![^\s]+)$";
/// Above this an edit does not repeat its text in the fallback body.
const MAX_EDIT_BYTES: usize = 30_000;
/// Homeservers refuse events above 65536 bytes.
const MAX_PART_BYTES: usize = 60_000;

static USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@[^:\s]+:[^/\s]+$").unwrap());
static ROOM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^![^\s]+$").unwrap());
static EVENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$[^\s]+$").unwrap());

pub struct Matrix {
    cfg: BlockCfg,
    homeserver: Url,
    spaces: Vec<Space>,
    health: Health,
    live: Mutex<Live>,
    /// The owner entered the refused token again. Another one is noticed by itself.
    renewed: Notify,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let block = Arc::new(Matrix::new(cfg)?);
    chat::register(app, block.clone());
    Ok(block)
}

fn bad(cfg: &BlockCfg, key: &str, what: &str) -> Error {
    Error::invalid(format!("blocks.{}.{key}: {what}", cfg.name))
}

/// An https address, or http on this machine, without credentials, query or fragment.
fn homeserver(cfg: &BlockCfg) -> Result<Url> {
    let refuse = |what| Err(bad(cfg, "homeserver", what));
    let Some(text) = cfg.str("homeserver") else {
        return refuse("set the address of the homeserver, such as https://matrix.example.org");
    };
    let Ok(mut url) = Url::parse(text) else { return refuse("not a valid address") };
    if text.contains(['\\', '?', '#']) || text.contains(char::is_whitespace) {
        return refuse("remove spaces, backslashes, ? and #");
    }
    if !url.username().is_empty() || url.password().is_some() || url.as_str().contains('@') {
        return refuse("remove the user name and password");
    }
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.host_str().is_none() || !(url.scheme() == "https" || (url.scheme() == "http" && local)) {
        return refuse("use https; http works only for localhost");
    }
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url)
}

/// Adds the space `default` when none is configured, and gives the block's `project` and `default_target` to every
/// space without its own.
fn complete(cfg: &mut BlockCfg) -> Result<()> {
    if cfg.raw["spaces"].as_object().is_none_or(|s| s.is_empty()) && !cfg.raw["spaces"].is_array() {
        cfg.raw["spaces"] = json!({"default": {}});
    }
    for key in ["project", "default_target"] {
        let Some(value) = cfg.get(key).cloned() else { continue };
        if value.as_str().is_none_or(|v| v.trim().is_empty() || (key == "project" && !projects::valid_slug(v))) {
            return Err(bad(cfg, key, if key == "project" { "use a project slug" } else { "use a target name" }));
        }
        for (_, space) in cfg.raw["spaces"].as_object_mut().into_iter().flatten() {
            if space.is_null() || (space.is_object() && space.get(key).is_none()) {
                space[key] = value.clone();
            }
        }
    }
    Ok(())
}

/// Rooms a space lists; a space without any takes the rooms nobody lists.
fn rooms_of(space: &Space) -> impl Iterator<Item = &str> {
    space.raw["rooms"].as_array().into_iter().flatten().filter_map(Value::as_str)
}

fn check_space(cfg: &BlockCfg, space: &Space, seen: &mut Vec<String>) -> Result<()> {
    let at = |key: &str| format!("spaces.{}.{key}", space.label);
    for (key, ids) in [("owner_ids", &space.owner_ids), ("command_senders", &space.command_senders)] {
        if !ids.iter().all(|id| USER.is_match(id)) {
            return Err(bad(cfg, &at(key), "use Matrix user ids, such as @you:example.org"));
        }
    }
    let rooms = &space.raw["rooms"];
    if !rooms.is_null() && rooms.as_array().is_none_or(|r| r.len() != rooms_of(space).count()) {
        return Err(bad(cfg, &at("rooms"), "use a list of room ids"));
    }
    for room in rooms_of(space) {
        if !ROOM.is_match(room) {
            return Err(bad(cfg, &at("rooms"), "use room ids, such as !abc:example.org"));
        }
        if seen.iter().any(|r| r == room) {
            return Err(bad(cfg, &at("rooms"), &format!("{room} is listed twice")));
        }
        seen.push(room.to_string());
    }
    Ok(())
}

/// How a message is tied to the thread or message it belongs to.
fn relation(out: &Outbound) -> Result<Option<Value>> {
    let Some(thread) = &out.thread else {
        let reply = out.reply_to.as_ref().filter(|_| out.part == 0);
        return Ok(reply.map(|id| json!({"m.in_reply_to": {"event_id": id}})));
    };
    if !EVENT.is_match(thread) {
        return Err(Error::invalid("thread must be the event id of the thread's first message, such as $abc"));
    }
    let before = out.previous.as_ref().or(out.reply_to.as_ref()).unwrap_or(thread);
    Ok(Some(json!({
        "rel_type": "m.thread", "event_id": thread, "is_falling_back": true, "m.in_reply_to": {"event_id": before},
    })))
}

fn edited(event: &str, text: &str) -> Value {
    let content = |fallback: &str| {
        json!({
            "msgtype": "m.text", "body": fallback, "m.new_content": {"msgtype": "m.text", "body": text},
            "m.relates_to": {"rel_type": "m.replace", "event_id": event},
        })
    };
    let full = content(&format!("* {text}"));
    if full.to_string().len() > MAX_EDIT_BYTES { content("* Message edited.") } else { full }
}

impl Matrix {
    fn new(mut cfg: BlockCfg) -> Result<Self> {
        let homeserver = homeserver(&cfg)?;
        complete(&mut cfg)?;
        let spaces = chat::parse_spaces(&cfg, ID, &["rooms"])?;
        let mut seen = vec![];
        spaces.iter().try_for_each(|space| check_space(&cfg, space, &mut seen))?;
        Ok(Self { cfg, homeserver, spaces, health: Health::default(), live: Mutex::default(), renewed: Notify::new() })
    }

    fn connects(&self) -> bool {
        self.cfg.raw["connect"] != false
    }

    fn tool(&self, action: &str) -> String {
        format!("{}_{action}", self.cfg.name.replace('-', "_"))
    }

    /// Client for the token in use now.
    fn api(&self, app: &SharedApp) -> Result<Api> {
        let token = chat::bot_token(app, &self.cfg).filter(|_| self.connects());
        let token =
            token.ok_or_else(|| Error::conflict("Matrix is not connected. Save the bot access token first."))?;
        Ok(Api::new(app, &self.cfg, &self.homeserver, token.value))
    }

    /// The space of a room: the one that lists it, else the only one without a list.
    fn space_of(&self, room: &str) -> Option<&Space> {
        if let Some(space) = self.spaces.iter().find(|s| rooms_of(s).any(|r| r == room)) {
            return Some(space);
        }
        let mut open = self.spaces.iter().filter(|s| rooms_of(s).next().is_none());
        open.next().filter(|_| open.next().is_none())
    }

    fn missing(&self, app: &SharedApp) -> Result<Vec<String>> {
        let mut out = vec![];
        if chat::token_is_rejected(app, &self.cfg)? {
            out.push("Replace the Matrix bot access token.".to_string());
            out.push(format!("Replace the {} credential for {}.", chat::token_env(&self.cfg), self.cfg.name));
        } else if chat::bot_token(app, &self.cfg).is_none() {
            out.push("Save the Matrix bot access token.".into());
        }
        for space in self.spaces.iter().filter(|s| s.owner_ids.is_empty()) {
            out.push(format!(
                "Set blocks.{}.spaces.{}.owner_ids to your Matrix user id, such as @you:example.org.",
                self.cfg.name, space.label
            ));
        }
        Ok(out)
    }

    fn setup(&self) -> Value {
        let homeserver = self.homeserver.as_str().trim_end_matches('/');
        json!({"homeserver": homeserver, "bot_user_id": self.live().bot})
    }

    async fn status(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        let own = json!({
            "connected": self.live().connected, "missing": self.missing(app)?, "setup": self.setup(),
            "transport_health": self.health.json(),
        });
        chat::status(app, &self.cfg.name, who, own).await
    }

    /// Replaces the text of a message the bot sent.
    pub async fn edit(&self, app: &SharedApp, space: &str, room: &str, event: &str, text: &str) -> Result<()> {
        let api = self.api(app)?;
        self.check_room(app, &api, space, room).await?;
        api.send(room, "m.room.message", &util::new_id("crabwire", 24), &edited(event, text)).await?;
        Ok(())
    }

    /// Refuses rooms of other spaces and encrypted ones.
    async fn check_room(&self, app: &SharedApp, api: &Api, space: &str, room: &str) -> Result<()> {
        let of_space = self.space_of(room).is_some_and(|s| s.label == space) || {
            let owners = self.spaces.iter().find(|s| s.label == space).map(|s| s.owner_ids.as_slice());
            self.live().memory.is_direct_with(room, owners.unwrap_or_default())
        };
        if !of_space {
            return Err(Error::invalid("Choose a Matrix room in this space."));
        }
        if self.is_encrypted(app, api, room).await? {
            return Err(Error::conflict(sync::ENCRYPTED));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Block for Matrix {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: TITLE.into(),
            kind: "both",
            level: Level { out: Some("L1"), in_: Some("sync") },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["reply"],
            tools: ACTIONS.iter().map(|a| self.tool(a)).collect(),
            needs: json!({
                "secrets": [chat::token_env(&self.cfg)], "network": [self.homeserver.host_str().unwrap_or_default()],
            }),
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        if self.connects() {
            tokio::spawn(sync::run(self, app));
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let missing = self.missing(app).unwrap_or_default();
        let mut out = json!({
            "online": self.live().connected, "configured": chat::bot_token(app, &self.cfg).is_some(),
            "next_step": missing.first(), "problems": [],
        });
        if owner {
            out["setup"] = self.setup();
            out["transport_health"] = self.health.json();
        }
        out
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        chat::reply_ref(app, &self.cfg.name, who, conversation, &reply.text, reply.final_).await
    }

    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        if reply.final_ {
            self.stop_typing(origin["channel"].as_str().unwrap_or_default());
        }
        chat::relay(app, &self.cfg.name, origin, reply, from).await
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let name = &self.cfg.name;
        match tool.strip_prefix("__").filter(|_| who.auth == AuthKind::Internal) {
            Some("check_claim") => {
                let token = args["values"][chat::token_env(&self.cfg)].as_str().unwrap_or_default();
                let ok = api::is_token(token);
                return if ok { Ok(json!({}).into()) } else { Err(Error::invalid("Use a bot token.")) };
            }
            Some("claimed") => {
                if chat::token_is_rejected(app, &self.cfg)? {
                    chat::token_accepted(app, &self.cfg)?;
                    self.renewed.notify_one();
                }
                return Ok(json!({}).into());
            }
            _ => {}
        }
        match ACTIONS.into_iter().find(|a| self.tool(a) == tool) {
            Some("post") => chat::post(app, name, who, args).await.map(Into::into),
            Some("status") => self.status(app, who).await.map(Into::into),
            Some(_) => chat::provision(app, name, who, self.missing(app)?, self.setup()).map(Into::into),
            None => Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
    }
}

#[async_trait::async_trait]
impl Transport for Matrix {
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
            max_text: 16_000,
        }
    }

    fn spaces(&self) -> Vec<Space> {
        self.spaces.clone()
    }

    fn caps(&self) -> Value {
        json!({"edit": true, "reactions": true, "typing": true})
    }

    fn places(&self, _app: &SharedApp) -> Vec<Place> {
        let place = |space: &Space, room: &str| Place {
            block: self.cfg.name.clone(),
            space: space.label.clone(),
            channel: room.into(),
            name: room.into(),
            kind: "channel".into(),
            project: chat::mapped_project(space, &[room]),
            ..Place::default()
        };
        self.spaces.iter().flat_map(|s| rooms_of(s).map(move |room| place(s, room))).collect()
    }

    fn is_channel(&self, channel: &str) -> bool {
        ROOM.is_match(channel)
    }

    /// Room ids contain colons; event ids begin with `$`.
    fn split_ref(&self, text: &str) -> (String, Option<String>) {
        match text.split_once(":$") {
            Some((room, event)) => (room.into(), Some(format!("${event}"))),
            None => (text.trim_end_matches(':').into(), None),
        }
    }

    fn split(&self, text: &str) -> Vec<String> {
        let fits = |part: &String| json!(part).to_string().len() <= MAX_PART_BYTES;
        let parts = chat::split(text, self.platform().max_text).into_iter();
        parts.flat_map(|p| if fits(&p) { vec![p] } else { chat::split(&p, self.platform().max_text / 2) }).collect()
    }

    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        let api = self.api(app)?;
        let mut content = json!({"msgtype": "m.text", "body": out.text});
        if let Some(relation) = relation(out)? {
            content["m.relates_to"] = relation;
        }
        if out.part == 0 {
            self.check_room(app, &api, &out.space, &out.channel).await?;
        }
        api.send(&out.channel, "m.room.message", &util::new_id("crabwire", 24), &content).await
    }

    async fn direct(&self, app: &SharedApp, _space: &str, user: &str) -> Result<Option<String>> {
        self.direct_room(app, &self.api(app)?, user).await
    }
}

#[cfg(test)]
mod tests;
