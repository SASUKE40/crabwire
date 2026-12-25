//! Agent sessions on the owner's computers as send targets (docs/spec/32-agents-companion.md part B). The device
//! link, reports, wakes and answers live in `companion_server`; this block connects them to the core.

use super::{Block, Level, Manifest, Outgoing};
use crate::{
    Error, Result,
    app::{App, SharedApp},
    companion_server::{self, muse, prompts, sessions, sessions::Session},
    config::BlockCfg,
    core::{agents, conversations, messaging, pairing, visibility},
    types::*,
};
use serde_json::{Value, json};
use std::sync::{Arc, Weak};

/// Tables of this module; idempotent. Sessions and wakes are stored by `companion_server`.
pub const SCHEMA: &str = "";

const LEVEL: &str = "L2";

pub struct Local {
    cfg: BlockCfg,
    app: Weak<App>,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    companion_server::apps::load(app)?;
    Ok(Arc::new(Local { cfg, app: Arc::downgrade(app) }))
}

#[async_trait::async_trait]
impl Block for Local {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        let agents = self.app.upgrade().map(|app| companion_server::device_agents(&app)).unwrap_or_default();
        let agents: Vec<Value> = agents.iter().map(|a| json!({"id": a, "label": label(a)})).collect();
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Local sessions".into(),
            kind: "both",
            level: Level { out: Some(LEVEL), in_: Some("companion") },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["send", "targets"],
            tools: companion_server::TOOLS.iter().chain(muse::TOOLS).map(|t| t.to_string()).collect(),
            targets: vec![json!({"kind": "session"})],
            provides: if agents.is_empty() { Value::Null } else { json!({"agents": agents}) },
            ..Default::default()
        }
    }

    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        companion_server::start(&app)
    }

    /// `configured` is false until a device is paired, so that an instance without devices shows nothing.
    fn health(&self, app: &SharedApp, _owner: bool) -> Value {
        let devices = companion_server::devices(app).unwrap_or_default();
        json!({
            "online": devices.iter().any(|d| d.online), "configured": !devices.is_empty(), "devices": devices.len(),
            "next_step": null, "problems": [],
        })
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        sessions::refresh(app).await?;
        Ok(sessions::all(app)?.iter().map(|s| self.row(app, s)).collect())
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        if out.kind != "session" {
            return Err(Error::not_found(format!("{} has only targets of kind session.", self.cfg.name)));
        }
        let session = sessions::find(app, &out.id)?
            .ok_or_else(|| Error::not_found("No such local session; call targets for the current ones."))?;
        let agent = match session.agent() {
            Some(a) if on_device(app, a) || agents::is_known(app, a)? => Some(a.to_string()),
            _ => None,
        };
        if !self.is_open_to(app, who, &out.handle, &session)? {
            return Err(Error::forbidden("This session is not shared with the sender."));
        }
        let wake = prompts::Wake {
            handle: out.handle.clone(),
            session: session.id(),
            agent: agent.clone(),
            text: out.text.clone(),
        };
        let mailbox = agent.as_deref().unwrap_or("owner");
        let to = format!("{}:session:{}", self.cfg.name, session.id());
        if let Some(earlier) = prompts::earlier(app, &wake)? {
            return Ok(answer(json!({"delivered": true}), &to, mailbox, &out.handle, &earlier));
        }
        // Storing the mail must not start a second, automatic wake of the same session.
        let _sending = prompts::sending(app, &out.handle)
            .ok_or_else(|| Error::conflict("This message is being sent to the session already."))?;
        let stored = store(app, who, &out, mailbox)?;
        let outcome = prompts::wake(app, &wake).await?;
        let readable = mailbox == "owner" || has_mailbox_access(app, mailbox)?;
        if !readable && !outcome.offline && outcome.status == "mailbox" {
            conversations::update(app, &out.handle, |c| c.status = "cancelled".into())?;
            let why = outcome.note.unwrap_or_default();
            return Err(Error::conflict(format!("Not delivered: {why} Nobody else reads the mail of '{mailbox}'.")));
        }
        let mut result = answer(stored, &to, mailbox, &out.handle, &outcome);
        if !readable && outcome.offline {
            result["mailbox_only"] = true.into();
        }
        Ok(result)
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        companion_server::call(app, who, tool, args).await
    }
}

impl Local {
    /// Visibility rules hold for a session itself, also when a project's route led an outside sender to it.
    fn is_open_to(&self, app: &SharedApp, who: &Caller, handle: &str, session: &Session) -> Result<bool> {
        let Some(block) = who.agent.strip_prefix("block:") else { return Ok(true) };
        let from = conversations::get(app, handle)?.map(|c| c.from).unwrap_or_default();
        let sender = Sender {
            id: who.client_id.clone(),
            name: who.label.clone(),
            block: block.into(),
            space: from["space"].as_str().unwrap_or_default().into(),
            place: String::new(),
            trust: who.trust,
            is_bot: from["is_bot"] == true,
        };
        visibility::allows(app, &sender, &visibility::target_names(&self.row(app, session), None))
    }

    fn row(&self, app: &SharedApp, s: &Session) -> Target {
        let id = s.id();
        let shown = if s.name.is_empty() { format!("{} session", s.harness) } else { s.framed_name() };
        Target {
            address: format!("{}:session:{id}", self.cfg.name),
            block: self.cfg.name.clone(),
            kind: "session".into(),
            name: shown,
            slugs: vec![s.slug()],
            level: Some(LEVEL.into()),
            persona: Some(json!({"id": s.agent().unwrap_or(&s.harness)})),
            extra: sessions::members(app, s),
            id,
            ..Default::default()
        }
    }
}

fn label(agent: &str) -> &str {
    match agent {
        "antigravity-cli" => "Antigravity CLI",
        "kiro" => "Kiro",
        "cline" => "Cline",
        "copilot" => "GitHub Copilot CLI",
        "fx" => "fx",
        "pi" => "Pi",
        "omp" => "omp",
        "happy" => "Happy",
        other => other,
    }
}

/// Puts the message into the mailbox of the agent behind the session. The conversation becomes an ordinary mailbox
/// one, so that `reply`, `status` and `cancel` work on it as usual.
fn store(app: &SharedApp, who: &Caller, out: &Outgoing, mailbox: &str) -> Result<Value> {
    let sender = who.agent.clone();
    conversations::update(app, &out.handle, |c| {
        c.owner = mailbox.into();
        c.destination = "mailbox".into();
        c.ref_ = Some(sender);
        c.open = false;
        c.status = "delivered".into();
    })?;
    let (text, extra) = messaging::unpack(out);
    messaging::deliver(
        app,
        messaging::Mail {
            to: mailbox.into(),
            subject: None,
            title: out.title.clone(),
            text,
            project: out.project.clone(),
            kind: "message".into(),
            provenance: Provenance::of(who),
            sender: who.agent.clone(),
            origin: Value::Null,
            handle: Some(out.handle.clone()),
            files: vec![],
            extra,
        },
    )
}

/// True for an agent whose mail only a companion device takes.
fn on_device(app: &SharedApp, agent: &str) -> bool {
    companion_server::device_agents(app).iter().any(|a| a == agent)
}

/// Whether the agent can read its mail by itself, not only through a device.
fn has_mailbox_access(app: &SharedApp, agent: &str) -> Result<bool> {
    Ok(app.cfg.static_keys().contains_key(agent)
        || pairing::agents(app)?.iter().any(|a| a == agent)
        || !on_device(app, agent) && agents::is_known(app, agent)?)
}

fn answer(mut stored: Value, to: &str, agent: &str, handle: &str, outcome: &prompts::Outcome) -> Value {
    if !stored.is_object() {
        stored = json!({});
    }
    for (key, value) in [
        ("to", json!(to)),
        ("agent", json!(agent)),
        ("handle", json!(handle)),
        ("conversation", json!(handle)),
        ("mailbox", json!(true)),
        ("woke", json!(outcome.woke)),
        ("wake_status", json!(outcome.status)),
    ] {
        stored[key] = value;
    }
    if stored.get("delivered").is_none() {
        stored["delivered"] = true.into();
    }
    if let Some(note) = &outcome.note {
        stored["note"] = note.as_str().into();
    } else if outcome.woke
        && let Some(m) = stored.as_object_mut()
    {
        // The recipient was reached, whatever the mailbox thought about its readers.
        m.shift_remove("note");
        m.shift_remove("waiting_for_connection");
    }
    stored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_tells_what_happened() {
        let note = Some("asleep".to_string());
        let asleep = prompts::Outcome { woke: false, status: "mailbox".into(), note, offline: false };
        let out = answer(json!({"delivered": true, "project": "x"}), "local:session:a", "codex", "h_1", &asleep);
        assert_eq!((&out["woke"], &out["note"], &out["project"]), (&json!(false), &json!("asleep"), &json!("x")));
        let woken = prompts::Outcome { woke: true, status: "confirmed".into(), note: None, offline: false };
        let out = answer(json!({"waiting_for_connection": true, "note": "n"}), "t", "codex", "h_1", &woken);
        assert!(out.get("note").is_none() && out.get("waiting_for_connection").is_none());
        assert_eq!((&out["woke"], &out["mailbox"]), (&json!(true), &json!(true)));
    }
}
