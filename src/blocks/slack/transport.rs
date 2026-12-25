//! The platform side of the shared chat layer: posting answers through the write gate, private messages, sinks.

use super::{
    Slack,
    api::Limits,
    config::{Identity, is_channel_id, is_ts},
    gate::{Action, Outcome, Queue, Write},
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Reply,
    config::BlockCfg,
    core::{
        chat::{self, Outbound, Platform, Space, Transport},
        modes::Place,
    },
    types::{Caller, Target},
};
use async_trait::async_trait;
use serde_json::{Value, json};

/// Member of `origin.data` that marks an answer which must go out at once or not at all.
const RESTRICTED: &str = "restricted";

#[async_trait]
impl Transport for Slack {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn platform(&self) -> Platform {
        Platform {
            title: "Slack",
            dm: true,
            groups: true,
            threads: true,
            mentions: true,
            native_commands: Some("slack"),
            owner_only: false,
            persona: true,
            max_text: 4000,
        }
    }

    fn spaces(&self) -> Vec<Space> {
        self.live.values().map(|live| live.ws.space.clone()).collect()
    }

    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        let live = self.live(&out.space)?;
        let identity = live.primary();
        let speaker = out.persona.clone().unwrap_or_default();
        let agent = speaker.address.strip_prefix("agent:").map(str::to_string);
        let agent = agent.or_else(|| self.agent_behind(app, &speaker.address)).unwrap_or_else(|| speaker.slug.clone());
        let who = Caller { agent, label: speaker.name.clone(), ..Caller::system(&self.cfg.name) };
        // A command has no message, so its answer cannot be in a thread.
        let thread_ts = out.root.clone().filter(|root| is_ts(root));
        let action = Action::Post { text: out.text.clone(), thread_ts, reply_broadcast: false };
        let channel = self.channel(app, live, &out.channel).await;
        let mut write = Write::by(&who, &out.space, identity, &channel, action);
        write.target = Some(speaker.address.clone()).filter(|a| !a.is_empty());
        write.conversation = out.conversation.clone();
        self.policy(app, &write)?;
        if identity == Identity::Bot {
            write.persona = self.speaker_persona(app, &live.ws, &speaker).await?;
        }
        let queue = if out.data[RESTRICTED] == true { Queue::Never } else { Queue::Allowed };
        match self.submit(app, write, queue).await? {
            Outcome::Sent(sent) => Ok(sent["ts"].as_str().unwrap_or_default().into()),
            Outcome::Pending { id, .. } => Err(Error::new(409, "pending_approval", id)),
        }
    }

    async fn direct(&self, app: &SharedApp, space: &str, user: &str) -> Result<Option<String>> {
        let Some(bot) = self.live(space)?.account(Identity::Bot) else { return Ok(None) };
        Ok(self.open_dm(app, &bot.token, user, Limits::default()).await.ok())
    }

    fn caps(&self) -> Value {
        json!({"edit": true, "reactions": true, "attachments_in": false, "attachments_out": false, "typing": false})
    }

    fn places(&self, _app: &SharedApp) -> Vec<Place> {
        self.live.values().flat_map(|live| live.places(&self.cfg.name)).collect()
    }

    fn is_channel(&self, channel: &str) -> bool {
        is_channel_id(channel)
    }

    fn split(&self, text: &str) -> Vec<String> {
        vec![text.chars().take(self.set.max_text).collect()]
    }

    fn has_write_gate(&self) -> bool {
        true
    }

    async fn offer(&self, app: &SharedApp, event: &Value, target: Option<&Target>) -> Result<bool> {
        self.offer_to_sinks(app, event, target)
    }
}

impl Slack {
    /// Body of `Block::relay`: an answer that waits for the owner, or may not be posted, is settled all the same.
    pub async fn relay_reply(&self, app: &SharedApp, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
        let mut origin = origin.clone();
        if origin["mode"].is_string() {
            if !origin["data"].is_object() {
                origin["data"] = json!({});
            }
            origin["data"][RESTRICTED] = true.into();
        }
        let sent = match chat::relay(app, &self.cfg.name, &origin, reply, from).await {
            Err(e) if e.code == "pending_approval" => {
                return Ok(json!({"status": "pending_approval", "request_id": e.message}));
            }
            Err(e) if e.code == "withheld" => return Ok(json!({"withheld": e.message})),
            other => other?,
        };
        self.start_thread(app, &origin, &sent)?;
        Ok(sent)
    }

    /// The answer to a command starts its own thread: its record names the command, which nobody can answer.
    fn start_thread(&self, app: &SharedApp, origin: &Value, sent: &Value) -> Result<()> {
        let text = |v: &Value| v.as_str().map(str::to_string);
        let (Some(channel), Some(message)) = (text(&sent["channel"]), text(&sent["message"])) else { return Ok(()) };
        if origin["root"].as_str().is_none_or(is_ts) {
            return Ok(());
        }
        let space = origin["space"].as_str().unwrap_or_default();
        let (target, handle) = (origin["target_address"].as_str(), origin["handle"].as_str());
        chat::record_post(app, &self.cfg.name, space, &channel, None, &message, target, handle)
    }
}
