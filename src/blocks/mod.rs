//! The integration contract. A block speaks to one outside system; the core never knows which.
//! Blocks reach the core only through `core::*` functions and never call each other.

use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    types::{Caller, Target, ToolOutput},
};
use async_trait::async_trait;
use axum::Router;
use rusqlite::Transaction;
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub mod capy;
pub mod claude_routine;
pub mod cloud;
pub mod discord;
pub mod dots;
pub mod github;
pub mod grok_routine;
pub mod imessage;
pub mod lark;
pub mod local;
pub mod matrix;
pub mod mcp_block;
pub mod routines;
pub mod slack;
pub mod telegram;
pub mod webhook;
pub mod wechat;

/// Static description, printed by `crabwire blocks show`. Empty members are left out.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Manifest {
    pub id: String,
    pub title: String,
    /// `source`, `sink` or `both`.
    pub kind: &'static str,
    pub level: Level,
    pub speaks: Vec<&'static str>,
    pub verbs: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// `{kind, slug_from?, persona?, ref_prefix?}`
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<Value>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub provides: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub needs: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub identities: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub config_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Takes routes (`routes_set` accepts its targets).
    #[serde(skip)]
    pub routable: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Level {
    pub out: Option<&'static str>,
    #[serde(rename = "in")]
    pub in_: Option<&'static str>,
}

/// Work handed to a block by the core. Text is already framed and carries the file note.
#[derive(Debug, Clone, Default)]
pub struct Outgoing {
    /// Existing conversation handle. The core creates it before calling the block.
    pub handle: String,
    /// Target kind and id from the address, e.g. `captain`, `cap_12`.
    pub kind: String,
    pub id: String,
    pub text: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub repos: Vec<String>,
    pub files: Vec<crate::core::files::FileRef>,
    pub new_conversation: Option<bool>,
    /// Defaults of the route that chose this target.
    pub route_defaults: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    /// For [`Block::reply`]: framed, with the file note, as in [`Outgoing`]. For [`Block::relay`]: what the agent wrote.
    pub text: String,
    pub final_: bool,
    /// `steer`, `queue` or `interrupt`.
    pub delivery: Option<String>,
    pub files: Vec<crate::core::files::FileRef>,
}

/// Every method has a default that refuses, so a block implements only the verbs its manifest lists.
#[async_trait]
#[allow(unused_variables)]
pub trait Block: Send + Sync + 'static {
    fn cfg(&self) -> &BlockCfg;
    fn manifest(&self) -> Manifest;

    /// Starts loops with `tokio::spawn`. Must return promptly.
    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        Ok(())
    }

    /// Public status members plus `online: bool`, `configured: bool`, `next_step: string|null` and
    /// `problems: [string]`. `owner` selects the full view.
    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        json!({"online": true, "configured": true, "next_step": null, "problems": []})
    }

    /// HTTP routes this block serves, absolute paths.
    fn routes(&self) -> Option<Router<SharedApp>> {
        None
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        Ok(vec![])
    }
    /// Target used when `to` is just the block's name.
    fn default_target(&self) -> Option<String> {
        None
    }
    /// Turns a raw provider id (`jam_...`) or legacy form into `(kind, id)`.
    fn recognise(&self, text: &str) -> Option<(String, String)> {
        None
    }

    /// Starts work. The result's members are merged into the send result. The block stores its own external
    /// id with `core::conversations::update`.
    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        Err(self.unsupported("send"))
    }
    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        Err(self.unsupported("reply"))
    }
    async fn status(
        &self,
        app: &SharedApp,
        who: &Caller,
        conversation: &str,
        messages: u32,
        include_tools: bool,
    ) -> Result<Value> {
        Err(self.unsupported("status"))
    }
    async fn result(&self, app: &SharedApp, who: &Caller, conversation: &str, tail: u32) -> Result<Value> {
        Err(self.unsupported("result"))
    }
    async fn cancel(&self, app: &SharedApp, who: &Caller, conversation: &str) -> Result<Value> {
        Err(self.unsupported("cancel"))
    }

    /// Runs one of `manifest().tools`. Arguments are already validated against the tool's schema and the
    /// caller has passed the tool policy.
    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        Err(Error::not_found(format!("Unknown tool: {tool}")))
    }

    /// Posts the final (or interim) answer of a conversation back to where it started. Called for
    /// conversations whose `origin.block` is this block.
    async fn relay(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        Err(self.unsupported("relay"))
    }

    /// Finds this project's counterpart: `{link?: {key: value}, route?: address, candidates?: [...]}`.
    async fn match_project(&self, app: &SharedApp, project: &Value) -> Result<Option<Value>> {
        Ok(None)
    }
    /// Markdown section for `context_pack`.
    async fn context(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Option<String>> {
        Ok(None)
    }

    fn unsupported(&self, verb: &str) -> Error {
        Error::invalid(format!("{} does not support {verb}", self.cfg().name))
    }
}

/// Moves a renamed agent in tables that name agents outside a column `agent`. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    claude_routine::rename_agent(tx, from, to)?;
    github::rename_agent(tx, from, to)?;
    webhook::rename_agent(tx, from, to)
}

/// An unknown type is a config error.
fn build_one(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    match cfg.kind.as_str() {
        "mcp" => mcp_block::build(app, cfg),
        "webhook" => webhook::build(app, cfg),
        "github" => github::build(app, cfg),
        "claude-routine" => claude_routine::build(app, cfg),
        "grok-routine" => grok_routine::build(app, cfg),
        "slack" => slack::build(app, cfg),
        "discord" => discord::build(app, cfg),
        "telegram" => telegram::build(app, cfg),
        "matrix" => matrix::build(app, cfg),
        "lark" => lark::build(app, cfg),
        "wechat" => wechat::build(app, cfg),
        "imessage" => imessage::build(app, cfg),
        "capy" => capy::build(app, cfg),
        "dots" => dots::build(app, cfg),
        "conductor" | "cloud-session" | "amp-cloud" | "antigravity-cloud" => cloud::build(app, cfg),
        "local" => local::build(app, cfg),
        other => Err(Error::invalid(format!("blocks.{}: unknown block type '{other}'", cfg.name))),
    }
}

/// Instantiates every enabled block. One that only settings saved at run time define is left out when it cannot be
/// built: they can only be changed while the server runs.
pub fn build(app: &SharedApp) -> Result<BTreeMap<String, Arc<dyn Block>>> {
    let mut out = BTreeMap::new();
    for cfg in app.cfg.blocks() {
        let name = cfg.name.clone();
        match build_one(app, cfg) {
            Ok(block) => {
                out.insert(name, block);
            }
            Err(e) if app.cfg.stored_only.contains(&name) => {
                app.add_problem(format!("The saved settings of {name} do not work, so it is off: {}", e.message));
            }
            Err(e) => return Err(e),
        }
    }
    for kind in ["local", "cloud-session"] {
        if !app.cfg.get("blocks").is_some_and(|b| b.get(kind).is_some()) {
            let cfg = BlockCfg { name: kind.into(), kind: kind.into(), raw: json!({"use": kind}) };
            out.insert(kind.into(), build_one(app, cfg)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[tokio::test]
    async fn saved_settings_that_do_not_work_turn_only_their_block_off() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = json!({"matrix": {"homeserver": "ftp://a.example"}, "webhook": {}});
        let mut cfg = test_config(json!({"data_dir": dir.path(), "blocks": blocks}));
        assert!(App::new(test_config(cfg.root.clone())).is_err(), "the file has to be right");
        cfg.stored_only.push("matrix".into());
        let app = App::new(cfg).unwrap();
        assert!(app.block("matrix").is_err() && app.block("webhook").is_ok());
        assert!(app.problems()[0].contains("matrix"), "{:?}", app.problems());
    }
}
