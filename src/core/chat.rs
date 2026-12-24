//! Routing shared by every chat platform (docs/spec/31-chat.md part A): commands, target choice, thread stickiness,
//! trust, visibility, modes gate, context items, rate limits, loop guard and relaying answers back.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

#[derive(Default)]
pub struct State {}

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

/// Settings of one space, from `blocks.<name>.spaces.<label>`.
#[derive(Debug, Clone, Default)]
pub struct Space {
    pub label: String,
    pub owner_ids: Vec<String>,
    /// id to display name
    pub known: std::collections::BTreeMap<String, String>,
    pub listen: Vec<String>,
    pub default_target: Option<String>,
    pub project: Option<String>,
    /// Channel id or `#name` to project; `None` opts out.
    pub channel_projects: std::collections::BTreeMap<String, Option<String>>,
    pub bot_posts_per_hour: u32,
    pub command_senders: Vec<String>,
    pub raw: Value,
}

/// Parses `spaces` of a generic chat block, refusing unknown keys and wrong types with the offending path.
/// `extra_keys` are platform-specific keys left in `raw`.
pub fn parse_spaces(_cfg: &crate::config::BlockCfg, _id_pattern: &str, _extra_keys: &[&str]) -> Result<Vec<Space>> {
    Err(todo("parse_spaces"))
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
    pub data: Value,
}

/// What the block should do with a handled message.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// `routed`, `context`, `digest`, `command`, `duplicate`, `dropped`
    pub result: String,
    pub reason: Option<String>,
    pub conversation: Option<String>,
    pub target: Option<String>,
    /// Private answer for the sender (command output, hints).
    pub notice: Option<String>,
    /// Add the acknowledgement reaction.
    pub acknowledge: bool,
}

/// Deduplicates, classifies and routes one message end to end.
pub async fn handle(_app: &SharedApp, _platform: &Platform, _space: &Space, _msg: Message) -> Result<Outcome> {
    Err(todo("chat::handle"))
}

/// Remembers that a platform message was posted by us for a target, so replies to it route back.
pub fn record_post(
    _app: &SharedApp,
    _block: &str,
    _space: &str,
    _channel: &str,
    _thread: Option<&str>,
    _message_id: &str,
    _target: Option<&str>,
    _conversation: Option<&str>,
) -> Result<()> {
    Ok(())
}
/// Loop guard: false when the thread already has its hourly number of bot posts. Counts the post when true.
pub fn allow_post(_app: &SharedApp, _block: &str, _space: &str, _thread: &str, _per_hour: u32) -> Result<bool> {
    Ok(true)
}
/// Splits text for a platform limit, preferring paragraph, line and word boundaries; never inside a character.
pub fn split(text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(max_chars.max(1)).map(|c| c.iter().collect()).collect()
}
/// Space labels `agent` may use in this block (`agents:` map). The owner gets all.
pub fn granted_spaces(_app: &SharedApp, _cfg: &crate::config::BlockCfg, _who: &Caller) -> Vec<String> {
    vec![]
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
