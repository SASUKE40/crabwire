//! Routing shared by every chat platform (docs/spec/31-chat.md part A): commands, target choice, thread stickiness,
//! trust, visibility, modes gate, context items, rate limits, loop guard and relaying answers back.
//!
//! A platform block parses its config with [`parse_spaces`], registers a [`Transport`] in `build` or `start`, passes
//! each incoming message to [`handle`] and implements `Block::relay` with [`relay`]. [`post`], [`reply_ref`],
//! [`status`] and [`provision`] are the bodies of its tools; [`Health`] and [`bot_token`] cover its connection.

use crate::{Result, app::SharedApp, config::BlockCfg, types::*};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

mod commands;
mod compose;
mod config;
mod directory;
mod ledger;
mod listing;
mod outbox;
pub mod ports;
mod relay;
mod route;
mod status;
mod token;

pub use compose::{join, plain, split, subject, title};
pub use config::{
    NUMERIC_ID, block_cfg, channel_project, granted_agents, granted_spaces, mapped_project, parse_spaces, space_list,
    space_settings,
};
pub use directory::{Directory, Match, display, slug_of};
pub use ledger::{
    Post, active_chats, allow_post, count_drop, count_turn, drops, find_post, last_post, paused, record_post,
    rename_target, resume, speaker, thread_key, thread_target, within_rate,
};
pub use listing::{MainFilter, has_direct_messages, mains, places};
pub use relay::{post, relay, reply_ref};
pub use status::{Health, provision, status};
pub use token::{BotToken, bot_token, reject_token, token_accepted, token_env, token_is_rejected};

use super::notices;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = ledger::SCHEMA;

/// Drop reasons, as they appear in status and in the audit log.
pub mod reason {
    pub const OFF: &str = "channel mode off";
    pub const BOT: &str = "external bot message";
    pub const OWNER_ONLY: &str = "work mode requires an owner event";
    pub const ASSIST_TARGET: &str = "assist needs a target";
    pub const TRIAGE_AGENT: &str = "triage needs an agent";
    pub const WORK_TARGET: &str = "work needs a target";
    pub const TARGET_UNAVAILABLE: &str = "mode target unavailable";
    pub const CAPTAIN: &str = "choose a Captain by alias or full address";
    pub const PROJECT_UNAVAILABLE: &str = "mode project unavailable";
    pub const OTHER_PROJECT: &str = "mode target belongs to another project";
    pub const CHANNEL: &str = "channel access restricted";
    pub const TARGET: &str = "target access restricted";
    pub const RATE: &str = "sender rate limit";
    pub const PAUSED: &str = "conversation paused";
    pub const ROUTE_CHANGED: &str = "project route changed";
    pub const FAILED: &str = "route delivery failed";

    /// Reason for a mode that has nobody to wake.
    pub fn needs_target(mode: &str) -> &'static str {
        match mode {
            "assist" => ASSIST_TARGET,
            "triage" => TRIAGE_AGENT,
            _ => WORK_TARGET,
        }
    }
}

#[derive(Default)]
pub struct State {
    transports: RwLock<BTreeMap<String, Arc<dyn Transport>>>,
    /// Blocks that take answers out of the messages of a chat platform, by name.
    consumers: RwLock<BTreeMap<String, Arc<dyn Consumer>>>,
    /// Drops audited lately.
    audited: Mutex<HashMap<String, f64>>,
    /// Messages per (block, sender).
    rates: Mutex<HashMap<(String, String), VecDeque<f64>>>,
    #[cfg(test)]
    pub fake: Mutex<Option<ports::fake::Fake>>,
}

/// What a platform can do.
#[derive(Debug, Clone)]
pub struct Platform {
    /// Display name, e.g. `Telegram`.
    pub title: &'static str,
    pub dm: bool,
    pub groups: bool,
    pub threads: bool,
    pub mentions: bool,
    /// Command dialect: `telegram`, `discord`, `slack` or none.
    pub native_commands: Option<&'static str>,
    pub owner_only: bool,
    pub persona: bool,
    pub max_text: usize,
}

impl Platform {
    /// Direct messages and nothing else: every message is addressed, and a space has one conversation.
    pub fn is_direct_only(&self) -> bool {
        self.dm && !self.groups
    }
    fn is_slack(&self) -> bool {
        self.native_commands == Some("slack")
    }
}

/// Settings of one space, from `blocks.<name>.spaces.<label>`.
#[derive(Debug, Clone, Default)]
pub struct Space {
    pub label: String,
    pub owner_ids: Vec<String>,
    /// id to display name
    pub known: BTreeMap<String, String>,
    pub listen: Vec<String>,
    pub default_target: Option<String>,
    pub project: Option<String>,
    /// Channel id or `#name` to project; `None` opts out.
    pub channel_projects: BTreeMap<String, Option<String>>,
    pub bot_posts_per_hour: u32,
    pub command_senders: Vec<String>,
    pub raw: Value,
}

/// One platform message, normalised by its block.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub block: String,
    pub space: String,
    pub channel: String,
    pub channel_name: Option<String>,
    /// Parent channel of a thread that is itself a channel (Discord).
    pub parent_channel: Option<String>,
    pub thread: Option<String>,
    pub message_id: String,
    pub user: String,
    pub user_name: String,
    pub is_bot: bool,
    /// Text with the bot mention already removed.
    pub text: String,
    /// `dm`, `mention`, `reply` or `listen`.
    pub chat_kind: String,
    pub addressed: bool,
    pub forwarded: bool,
    /// Platform message id this one replies to.
    pub reply_to: Option<String>,
    pub link: Option<String>,
    pub at: f64,
    /// Command came through a native command interaction.
    pub native_command: bool,
    pub files: Vec<super::files::FileRef>,
    /// Platform data the block needs again in `relay`; stored as the conversation's `origin.data`.
    ///
    /// Three members have a meaning here: `scope` names a sub-place such as a forum topic (its mode key is
    /// `<channel>:<scope>`), `scope_name` is its name, and the members of `event` are added to the inbox item in place
    /// of the standard ones and are not stored.
    pub data: Value,
}

/// What the block should do with a handled message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    /// `routed`, `context`, `digest`, `command`, `duplicate`, `dropped`, `consumed`
    pub result: String,
    /// Why it was dropped; none for chatter nobody asked crabwire about.
    pub reason: Option<String>,
    pub conversation: Option<String>,
    /// Address of the chosen target.
    pub target: Option<String>,
    /// Private answer for the sender (command output, hints).
    pub notice: Option<String>,
    /// Add the acknowledgement reaction.
    pub acknowledge: bool,
    /// The target reads later: no typing indicator.
    pub away: bool,
}

/// How a target signs its posts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Persona {
    pub address: String,
    pub slug: String,
    pub name: String,
    pub avatar_url: Option<String>,
    /// The target's `persona` member.
    pub persona: Value,
}

/// One platform message to send. A long text becomes several, sent in order.
#[derive(Debug, Clone, Default)]
pub struct Outbound {
    pub space: String,
    pub channel: String,
    /// Thread id as the platform gave it, or as a tool caller named it.
    pub thread: Option<String>,
    /// Message that starts the thread; none for a post that starts its own.
    pub root: Option<String>,
    /// Message this one answers.
    pub reply_to: Option<String>,
    pub text: String,
    /// Position of this part, from 0.
    pub part: usize,
    /// Id of the part before.
    pub previous: Option<String>,
    pub persona: Option<Persona>,
    pub conversation: Option<String>,
    /// `origin.data` of the message being answered.
    pub data: Value,
}

/// The platform side of a chat block.
#[async_trait]
pub trait Transport: Send + Sync {
    fn cfg(&self) -> &BlockCfg;
    fn platform(&self) -> Platform;
    fn spaces(&self) -> Vec<Space>;

    /// Sends one part and returns the platform's message id.
    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String>;

    /// Channel of the direct conversation with a user, when there can be one.
    async fn direct(&self, _app: &SharedApp, _space: &str, _user: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Capabilities besides those of [`Platform`]: `edit`, `reactions`, `attachments_in`, `attachments_out`, `typing`.
    fn caps(&self) -> Value {
        Value::Null
    }
    /// Channels the block knows of, for `modes_status`.
    fn places(&self, _app: &SharedApp) -> Vec<super::modes::Place> {
        vec![]
    }
    fn is_channel(&self, channel: &str) -> bool {
        !channel.is_empty()
    }
    /// Splits the part of a reply reference after `<space>:` into channel and root.
    fn split_ref(&self, text: &str) -> (String, Option<String>) {
        match text.rsplit_once(':') {
            Some((channel, root)) if !root.is_empty() => (channel.into(), Some(root.into())),
            _ => (text.trim_end_matches(':').into(), None),
        }
    }
    /// Puts the speaker's name above a text, on platforms without personas.
    fn sign(&self, name: &str, text: &str) -> String {
        format!("{name}\n{text}")
    }
    /// Cuts a text to what the platform takes in one message.
    fn split(&self, text: &str) -> Vec<String> {
        split(text, self.platform().max_text)
    }
    /// True when `post` has its own write gate; the shared loop guard is then left out.
    fn has_write_gate(&self) -> bool {
        false
    }
    /// Lets a webhook sink take an event. True means it did, so the target is not woken here.
    async fn offer(&self, _app: &SharedApp, _event: &Value, _target: Option<&Target>) -> Result<bool> {
        Ok(false)
    }
}

/// Registers a block's transport; call it from `build` or `start`.
pub fn register(app: &SharedApp, transport: Arc<dyn Transport>) {
    let name = transport.cfg().name.clone();
    app.chat.transports.write().unwrap_or_else(|e| e.into_inner()).insert(name, transport);
}

pub fn transport(app: &SharedApp, block: &str) -> Option<Arc<dyn Transport>> {
    app.chat.transports.read().unwrap_or_else(|e| e.into_inner()).get(block).cloned()
}

/// A block whose outside party answers on a chat platform.
#[async_trait]
pub trait Consumer: Send + Sync {
    /// True when `take` wants what this user or bot writes in a channel, even one that crabwire otherwise ignores.
    fn awaits(&self, app: &SharedApp, block: &str, space: &str, channel: &str, user: &str) -> Result<bool>;
    /// True when the message was for this block, which then has dealt with it: it is not routed. An error releases the
    /// message for a redelivery.
    async fn take(&self, app: &SharedApp, msg: &Message) -> Result<bool>;
}

/// Lets a block see each message before it is routed; call it from `build`.
pub fn register_consumer(app: &SharedApp, block: &str, consumer: Arc<dyn Consumer>) {
    app.chat.consumers.write().unwrap_or_else(|e| e.into_inner()).insert(block.into(), consumer);
}

fn consumers(app: &SharedApp) -> Vec<Arc<dyn Consumer>> {
    app.chat.consumers.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
}

/// For blocks that pass on only some messages: whether another block waits for what this user or bot writes there.
pub fn is_awaited(app: &SharedApp, block: &str, space: &str, channel: &str, user: &str) -> Result<bool> {
    for consumer in consumers(app) {
        if consumer.awaits(app, block, space, channel, user)? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn is_consumed(app: &SharedApp, msg: &Message) -> Result<bool> {
    for consumer in consumers(app) {
        if consumer.take(app, msg).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Capabilities of a registered block.
pub fn platform(app: &SharedApp, block: &str) -> Option<Platform> {
    transport(app, block).map(|t| t.platform())
}

/// Starts retries and clean-up. Called by [`super::modes::start`].
pub fn start(app: &SharedApp) {
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Err(e) = outbox::retry(&app).await {
                tracing::warn!("retrying chat messages: {e}");
            }
            if let Err(e) = ledger::prune(&app) {
                tracing::warn!("cleaning up chat records: {e}");
            }
        }
    });
}

/// Deduplicates, classifies and routes one message end to end.
///
/// An error releases the message, so the platform's redelivery is handled.
pub async fn handle(app: &SharedApp, platform: &Platform, space: &Space, msg: Message) -> Result<Outcome> {
    let Some(claim) = ledger::Claim::take(app, &msg)? else {
        return Ok(Outcome { result: "duplicate".into(), ..Outcome::default() });
    };
    let outcome = match is_consumed(app, &msg).await? {
        true => Outcome { result: "consumed".into(), ..Outcome::default() },
        false => route::run(app, platform, space, msg).await?,
    };
    claim.keep();
    Ok(outcome)
}

/// Lets the "choose a target" hint be given again after a choice was made.
pub fn forget_hints(app: &SharedApp, block: &str, space: &str, chat: &str) -> Result<()> {
    if !chat.is_empty() {
        return app.store.kv_delete(HINTS, &format!("{block}:{space}:{chat}")).map(drop);
    }
    let prefix = format!("{block}:{space}:");
    for (key, _) in app.store.kv_list(HINTS)? {
        if key.starts_with(&prefix) {
            app.store.kv_delete(HINTS, &key)?;
        }
    }
    Ok(())
}

const HINTS: &str = "chat_hints";
const AWAY: &str = "chat_away";

/// Names a channel's mode and project can be configured under, most specific first.
fn place_names(channel: &str, scope: &str, parent: Option<&str>, name: Option<&str>) -> Vec<String> {
    let mut names = vec![];
    if !scope.is_empty() {
        names.push(format!("{channel}:{scope}"));
    }
    names.push(channel.to_string());
    names.extend(parent.map(str::to_string));
    names.extend(name.filter(|n| !n.is_empty()).map(|n| format!("#{}", n.trim_start_matches('#'))));
    names
}

/// Visibility names of a channel. A display name with spaces or the like never becomes one.
fn channel_resources(space: &str, channel: &str, parent: Option<&str>, name: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = [Some(channel), parent].into_iter().flatten().map(|c| c.to_string()).collect();
    if let Some(name) = name.map(|n| n.trim_start_matches('#').to_lowercase()) {
        let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c);
        let starts = name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit());
        if starts && name.len() <= 80 && name.chars().all(ok) {
            out.push(format!("#{name}"));
        }
    }
    out.into_iter().map(|c| format!("channel:{space}/{c}").to_lowercase()).collect()
}

/// Visibility names of a target, the slug that was typed first.
fn target_resources(target: &Target, typed: Option<&str>) -> Vec<String> {
    let slugs = typed.into_iter().map(str::to_lowercase).chain(target.slugs.iter().cloned());
    // Where the address is one of the names the owner sees, a rule may be stored under it.
    let address = (target.slugs.is_empty() || target.block == "project").then(|| target.address.to_lowercase());
    let mut out: Vec<String> = vec![];
    for name in slugs.chain(address).map(|s| format!("target:{s}")) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Where work for a target goes now: a project's route, or the target itself.
fn destination(target: &Target) -> &str {
    target.routed_to.as_deref().unwrap_or(&target.address)
}

/// Mailbox agent behind a target; none for targets that work elsewhere.
fn agent_of(app: &SharedApp, target: &Target) -> Result<Option<String>> {
    let address = destination(target);
    if let Some(name) = address.strip_prefix("agent:") {
        return Ok(Some(name.split(':').next().unwrap_or(name).to_string()));
    }
    Ok(super::wakes::routine_named(app, address)?.map(|r| r.agent))
}

/// Name and picture a target posts under. A project speaks as whatever its route points to.
fn persona_of(dir: &Directory, target: &Target) -> Persona {
    let speaker = target.routed_to.as_deref().and_then(|to| dir.lookup(to)).unwrap_or(target);
    Persona {
        address: target.address.clone(),
        slug: slug_of(speaker),
        name: display(speaker),
        avatar_url: speaker.avatar_url.clone(),
        persona: speaker.persona.clone().unwrap_or_else(|| json!(null)),
    }
}

#[cfg(test)]
pub(crate) mod tests;
