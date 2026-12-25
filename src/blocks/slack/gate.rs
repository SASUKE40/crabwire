//! The write gate: every post and reaction passes here, and what needs the owner's word waits here.

use super::{
    Slack,
    config::{Identity, Policy, is_reaction, is_ts},
    persona::PersonaDef,
    workspace::{Channel, Live},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, chat},
    types::*,
    util,
};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const STATUSES: &[&str] = &["pending", "approved", "rejected", "expired", "sent", "failed"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum Action {
    Post { text: String, thread_ts: Option<String>, reply_broadcast: bool },
    React { ts: String, name: String },
}

/// Everything needed to write to Slack, also later and after a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Write {
    pub workspace: String,
    pub identity: Identity,
    pub channel: String,
    pub channel_name: String,
    #[serde(flatten)]
    pub action: Action,
    pub persona: Option<PersonaDef>,
    /// Agent that writes, and the credential it used.
    pub agent: String,
    pub label: String,
    pub client_id: String,
    /// Target that gets the answers in the thread.
    pub target: Option<String>,
    pub conversation: Option<String>,
}

impl Write {
    pub fn by(who: &Caller, workspace: &str, identity: Identity, channel: &Channel, action: Action) -> Self {
        Self {
            workspace: workspace.into(),
            identity,
            channel: channel.id.clone(),
            channel_name: channel.name.clone(),
            action,
            persona: None,
            agent: who.agent.clone(),
            label: who.label.clone(),
            client_id: who.client_id.clone(),
            target: Some(format!("agent:{}", who.agent)),
            conversation: None,
        }
    }

    pub fn action_name(&self) -> &'static str {
        match self.action {
            Action::Post { .. } => "post",
            Action::React { .. } => "react",
        }
    }

    /// The parameters as a caller gave them.
    fn params(&self) -> Map<String, Value> {
        let own = match &self.action {
            Action::Post { text, thread_ts, reply_broadcast } => {
                json!({"channel": self.channel, "text": text, "thread_ts": thread_ts,
                       "reply_broadcast": reply_broadcast})
            }
            Action::React { ts, name } => json!({"channel": self.channel, "ts": ts, "name": name}),
        };
        if let Value::Object(own) = own { own } else { Map::new() }
    }

    fn entry(&self, block: &str, action: &str, actor: &str) -> audit::Entry {
        let excerpt = match &self.action {
            Action::Post { text, .. } => text.clone(),
            Action::React { name, .. } => format!(":{name}:"),
        };
        audit::Entry {
            origin: block.into(),
            source: actor.into(),
            client: self.client_id.clone(),
            destination: block.into(),
            action: action.into(),
            target: format!("{}/{}", self.workspace, self.channel),
            title: self.persona.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
            excerpt,
            conversation: self.conversation.clone(),
            ..Default::default()
        }
    }

    fn agent_actor(&self) -> String {
        format!("agent:{}", self.agent)
    }
}

/// How a write ended for now.
#[derive(Debug, Clone)]
pub enum Outcome {
    Sent(Value),
    /// Waits for the owner.
    Pending {
        id: String,
        expires_at: f64,
        reason: Option<String>,
    },
}

impl Outcome {
    pub fn json(&self) -> Value {
        match self {
            Self::Sent(sent) => sent.clone(),
            Self::Pending { id, expires_at, reason } => {
                let mut out = json!({
                    "status": "pending_approval", "request_id": id, "expires_at": util::iso(*expires_at),
                    "note": "The owner decides about this. Look it up with slack_write_requests; do not send it again.",
                });
                if let Some(reason) = reason {
                    out["reason"] = reason.as_str().into();
                }
                out
            }
        }
    }
}

/// What may happen to a write that cannot go out at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queue {
    /// Always ask the owner, whatever the policy.
    Always,
    Allowed,
    /// Refuse it as `withheld`.
    Never,
}

/// A stored request.
#[derive(Debug, Clone)]
pub struct Request {
    pub id: String,
    pub block: String,
    pub write: Write,
    pub reason: Option<String>,
    pub status: String,
    pub created_at: f64,
    pub expires_at: f64,
    pub decided_at: Option<f64>,
    pub result: Value,
}

const COLUMNS: &str = "id, block, write, reason, status, created_at, expires_at, decided_at, result";

fn parsed<T: serde::de::DeserializeOwned>(r: &Row, index: usize) -> rusqlite::Result<T> {
    let text: String = r.get(index)?;
    serde_json::from_str(&text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e)))
}

impl Request {
    pub fn read(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            block: r.get(1)?,
            write: parsed(r, 2)?,
            reason: r.get(3)?,
            status: r.get(4)?,
            created_at: r.get(5)?,
            expires_at: r.get(6)?,
            decided_at: r.get(7)?,
            result: parsed(r, 8)?,
        })
    }

    pub fn is_expired(&self) -> bool {
        self.status == "pending" && util::now() >= self.expires_at
    }

    fn row(&self, full: bool) -> Value {
        let w = &self.write;
        let status = if self.is_expired() { "expired" } else { &self.status };
        let mut out = json!({
            "id": self.id, "workspace": w.workspace, "identity": w.identity, "action": w.action_name(),
            "status": status, "created_at": util::iso(self.created_at), "expires_at": util::iso(self.expires_at),
        });
        if full && let Some(out) = out.as_object_mut() {
            out.extend(w.params());
            out.insert("persona".into(), w.persona.as_ref().map(|p| p.id.clone()).into());
            out.insert("reason".into(), self.reason.clone().into());
            out.insert("decided_at".into(), self.decided_at.map(util::iso).into());
            out.insert("result".into(), self.result.clone());
        }
        out
    }
}

pub fn get(app: &SharedApp, id: &str) -> Result<Option<Request>> {
    let sql = format!("SELECT {COLUMNS} FROM slack_requests WHERE id=?1");
    app.store.with(|c| Ok(c.query_row(&sql, [id], Request::read).optional()?))
}

fn select(app: &SharedApp, filter: &str, params: impl rusqlite::Params) -> Result<Vec<Request>> {
    let sql = format!("SELECT {COLUMNS} FROM slack_requests WHERE {filter}");
    app.store.with(|c| Ok(c.prepare(&sql)?.query_map(params, Request::read)?.collect::<rusqlite::Result<_>>()?))
}

/// Writes that wait for the owner, oldest first, as `GET /api/inbox` lists them under `pending_writes`.
pub fn pending(app: &SharedApp) -> Result<Vec<Value>> {
    let open = select(app, "status='pending' AND expires_at>?1 ORDER BY created_at", [util::now()])?;
    let row = |r: Request| {
        let w = &r.write;
        let mut out = w.params();
        out.retain(|key, v| !v.is_null() && key != "reply_broadcast");
        let sender = json!({"kind": "agent", "agent": w.agent, "name": w.label});
        for (key, value) in [
            ("platform", json!("slack")),
            ("id", json!(r.id)),
            ("workspace", json!(w.workspace)),
            ("identity", json!(w.identity)),
            ("action", json!(w.action_name())),
            ("key_id", json!(w.client_id)),
            ("persona", json!(w.persona.as_ref().map(|p| &p.name))),
            ("sender", sender),
            ("created_at", json!(util::iso(r.created_at))),
            ("expires_at", json!(util::iso(r.expires_at))),
        ] {
            out.insert(key.into(), value);
        }
        Value::Object(out)
    };
    Ok(open.into_iter().map(row).collect())
}

pub fn count_pending(app: &SharedApp, block: &str) -> Result<u64> {
    let sql = "SELECT COUNT(*) FROM slack_requests WHERE block=?1 AND status='pending' AND expires_at>?2";
    app.store.with(|c| Ok(c.query_row(sql, params![block, util::now()], |r| r.get(0))?))
}

/// Body of `slack_write_requests`. `agent` limits it to one agent's own requests.
pub fn requests(app: &SharedApp, block: &str, agent: Option<&str>, args: Value) -> Result<Value> {
    #[derive(Deserialize)]
    struct Args {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        status: String,
        #[serde(default = "twenty")]
        limit: u32,
    }
    fn twenty() -> u32 {
        20
    }
    let a: Args = crate::types::args(args)?;
    if !a.request_id.is_empty() {
        let found = get(app, a.request_id.trim())?.filter(|r| r.block == block);
        let found = found.filter(|r| agent.is_none_or(|agent| r.write.agent == agent));
        return found.map(|r| r.row(true)).ok_or_else(|| Error::not_found("There is no such request of yours."));
    }
    if !a.status.is_empty() && !STATUSES.contains(&a.status.as_str()) {
        return Err(Error::invalid(format!("status: use one of {}", STATUSES.join(", "))));
    }
    // A request past its time counts as expired before the sweep has noted it.
    let shown = "CASE WHEN status='pending' AND expires_at<=?4 THEN 'expired' ELSE status END";
    let filter = format!(
        "block=?1 AND (?2 IS NULL OR agent=?2) AND (?3='' OR {shown}=?3) ORDER BY created_at DESC, rowid DESC LIMIT ?5"
    );
    let rows = select(app, &filter, params![block, agent, a.status, util::now(), a.limit.clamp(1, 100)])?;
    Ok(rows.iter().map(|r| r.row(false)).collect())
}

impl Slack {
    /// Checks one write against policy, daily cap and loop guard, then sends or stores it.
    pub async fn submit(&self, app: &SharedApp, write: Write, queue: Queue) -> Result<Outcome> {
        let live = self.live(&write.workspace)?;
        check(&write.action)?;
        let policy = self.policy(app, &write)?;
        let mut reason = None;
        let mut ask = queue == Queue::Always || policy == Policy::Approval;
        if !ask && let Some(thread) = self.guarded_thread(&write) {
            let per_hour = live.ws.space.bot_posts_per_hour;
            if !chat::allow_post(app, &self.cfg.name, live.label(), &thread, per_hour)? {
                reason = Some(format!("loop guard: this thread already has {per_hour} bot posts in the last hour"));
                ask = true;
            }
        }
        if ask {
            if queue == Queue::Never {
                audit::record(
                    app,
                    write.entry(&self.cfg.name, "write_refused", &write.agent_actor()).outcome("refused", "withheld"),
                );
                return Err(Error::new(409, "withheld", "The bot may not post here without approval."));
            }
            return self.store_request(app, write, reason);
        }
        if let Some(cap) = self.cfg.raw["daily_cap"].as_u64()
            && audit::count_today(app, &self.cfg.name, &["write_sent"])? >= cap
        {
            return Err(Error::rate_limited(format!("{} reached its daily_cap of {cap} writes.", self.cfg.name)));
        }
        let actor = write.agent_actor();
        let sent = self.send_write(app, live, &write, &actor).await?;
        if write.identity == Identity::Bot
            && let Action::Post { thread_ts: None, .. } = &write.action
        {
            // A post without a thread starts one and is the first of its hourly number.
            let root = chat::thread_key(&write.channel, sent["ts"].as_str().unwrap_or_default());
            chat::allow_post(app, &self.cfg.name, live.label(), &root, live.ws.space.bot_posts_per_hour)?;
        }
        Ok(Outcome::Sent(sent))
    }

    /// The policy of the identity. `never` is refused and audited here.
    pub fn policy(&self, app: &SharedApp, write: &Write) -> Result<Policy> {
        let live = self.live(&write.workspace)?;
        let policy = live.ws.accounts.get(&write.identity).map_or(Policy::Never, |a| a.write);
        if policy == Policy::Never {
            let entry = write.entry(&self.cfg.name, "write_refused", &write.agent_actor());
            audit::record(app, entry.outcome("refused", "policy: never"));
            let identity = write.identity.as_str();
            return Err(Error::forbidden(format!(
                "policy: never. crabwire does not write as the {identity} account of '{}'.",
                write.workspace
            )));
        }
        Ok(policy)
    }

    /// Name of the thread for the loop guard, when it watches this write.
    fn guarded_thread(&self, write: &Write) -> Option<String> {
        match &write.action {
            Action::Post { thread_ts: Some(root), .. } if write.identity == Identity::Bot => {
                Some(chat::thread_key(&write.channel, root))
            }
            _ => None,
        }
    }

    fn store_request(&self, app: &SharedApp, write: Write, reason: Option<String>) -> Result<Outcome> {
        let id = format!("wr_{}", util::token(9));
        let (now, block) = (util::now(), &self.cfg.name);
        let expires_at = now + f64::from(self.set.approvals.ttl_minutes) * 60.0;
        app.store.with(|c| {
            c.execute(
                "INSERT INTO slack_requests (id, block, agent, write, reason, status, created_at, expires_at)
                 VALUES (?1,?2,?3,?4,?5,'pending',?6,?7)",
                params![id, block, write.agent, serde_json::to_string(&write)?, reason, now, expires_at],
            )?;
            Ok(())
        })?;
        let entry = write.entry(block, "write_requested", &write.agent_actor());
        audit::record(
            app,
            audit::Entry { ref_: id.clone(), ..entry }.outcome("ok", reason.clone().unwrap_or_default()),
        );
        changed(app);
        self.announce(app, &id);
        Ok(Outcome::Pending { id, expires_at, reason })
    }

    /// Calls Slack and audits the result.
    async fn send_write(&self, app: &SharedApp, live: &Live, write: &Write, actor: &str) -> Result<Value> {
        let result = self.call_slack(app, live, write).await;
        let entry = match &result {
            Ok(sent) => {
                let ts = sent["ts"].as_str().unwrap_or_default();
                audit::Entry { ref_: ts.into(), ..write.entry(&self.cfg.name, "write_sent", actor) }
            }
            Err(e) => write.entry(&self.cfg.name, "write_failed", actor).outcome("failed", e.message.clone()),
        };
        audit::record(app, entry);
        result
    }

    async fn call_slack(&self, app: &SharedApp, live: &Live, write: &Write) -> Result<Value> {
        let account = live.ready(write.identity)?;
        let channel = write.channel.as_str();
        match &write.action {
            Action::React { ts, name } => {
                let params = json!({"channel": channel, "timestamp": ts, "name": name});
                match self.api.call(app, &account.token, "reactions.add", &params).await {
                    Ok(_) | Err(super::api::Failure::Refused("already_reacted")) => {
                        Ok(json!({"status": "sent", "channel": channel, "ts": ts, "reaction": name}))
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Action::Post { text, thread_ts, reply_broadcast } => {
                let mut params = json!({"channel": channel, "text": text, "thread_ts": thread_ts});
                if *reply_broadcast && thread_ts.is_some() {
                    params["reply_broadcast"] = true.into();
                }
                if write.identity == Identity::Bot
                    && let Some(params) = params.as_object_mut()
                {
                    params.extend(self.dress(app, &live.ws, write.persona.as_ref())?);
                }
                let _sending = (write.identity == Identity::User).then(|| live.sending());
                let answer = self.api.call(app, &account.token, "chat.postMessage", &params).await?.body;
                let ts = answer["ts"].as_str().unwrap_or_default();
                let channel = answer["channel"].as_str().unwrap_or(channel);
                let (block, root) = (&self.cfg.name, thread_ts.as_deref());
                let (target, conversation) = (write.target.as_deref(), write.conversation.as_deref());
                chat::record_post(app, block, live.label(), channel, root, ts, target, conversation)?;
                Ok(json!({"status": "sent", "channel": channel, "ts": ts,
                          "permalink": live.permalink(channel, ts, root)}))
            }
        }
    }

    /// Settles a request. `actor` is audited; the caller has checked that it may decide.
    pub async fn settle(&self, app: &SharedApp, id: &str, approve: bool, actor: &str) -> Result<Value> {
        let missing = || Error::not_found("There is no such request.");
        let request = get(app, id)?.filter(|r| r.block == self.cfg.name).ok_or_else(missing)?;
        let status = if approve { "approved" } else { "rejected" };
        let now = util::now();
        let decided = app.store.with(|c| {
            let sql = "UPDATE slack_requests SET status=?2, decided_at=?3, decided_by=?4
                       WHERE id=?1 AND status='pending' AND expires_at>?3";
            Ok(c.execute(sql, params![id, status, now, actor])? > 0)
        })?;
        if !decided {
            self.expire(app)?;
            let status = get(app, id)?.map_or_else(|| request.status.clone(), |r| r.status);
            let why = format!("already {status}");
            self.refuse_decision(app, &request, actor, &why);
            return Err(refusal(&why));
        }
        let write = &request.write;
        let action = if approve { "write_approved" } else { "write_rejected" };
        audit::record(app, audit::Entry { ref_: id.into(), ..write.entry(&self.cfg.name, action, actor) });
        changed(app);
        if !approve {
            self.close_card(app, id);
            return Ok(json!({"id": id, "status": status}));
        }
        let sent = match self.policy(app, write) {
            Ok(_) => self.send_write(app, self.live(&write.workspace)?, write, actor).await,
            Err(e) => Err(e),
        };
        let (status, result) = match &sent {
            Ok(sent) => ("sent", sent.clone()),
            Err(e) => ("failed", json!({"error": e.message})),
        };
        self.finish(app, id, status, &result)?;
        self.close_card(app, id);
        Ok(json!({"id": id, "status": status}))
    }

    fn finish(&self, app: &SharedApp, id: &str, status: &str, result: &Value) -> Result<()> {
        let sql = "UPDATE slack_requests SET status=?2, result=?3 WHERE id=?1";
        app.store.with(|c| Ok(c.execute(sql, params![id, status, result.to_string()])?))?;
        changed(app);
        Ok(())
    }

    pub fn refuse_decision(&self, app: &SharedApp, request: &Request, actor: &str, why: &str) {
        let entry = request.write.entry(&self.cfg.name, "decision_refused", actor).outcome("refused", why);
        audit::record(app, audit::Entry { ref_: request.id.clone(), excerpt: String::new(), ..entry });
    }

    /// Notes requests whose time is over.
    pub fn expire(&self, app: &SharedApp) -> Result<()> {
        let due = select(app, "block=?1 AND status='pending' AND expires_at<=?2", params![self.cfg.name, util::now()])?;
        for request in due {
            let sql = "UPDATE slack_requests SET status='expired' WHERE id=?1 AND status='pending'";
            if app.store.with(|c| Ok(c.execute(sql, [&request.id])?))? == 0 {
                continue;
            }
            let entry = request.write.entry(&self.cfg.name, "write_expired", &request.write.agent_actor());
            audit::record(app, audit::Entry { ref_: request.id.clone(), ..entry });
            changed(app);
            self.close_card(app, &request.id);
        }
        Ok(())
    }

    /// Approved requests that a restart interrupted. Slack may have the post, so it is not sent again.
    pub fn fail_interrupted(&self, app: &SharedApp) -> Result<()> {
        for request in select(app, "block=?1 AND status='approved'", [&self.cfg.name])? {
            let error = "crabwire stopped while this was being sent, so the result is unknown.";
            let entry = request.write.entry(&self.cfg.name, "write_failed", &request.write.agent_actor());
            audit::record(app, audit::Entry { ref_: request.id.clone(), ..entry }.outcome("failed", error));
            self.finish(app, &request.id, "failed", &json!({"error": error}))?;
        }
        Ok(())
    }
}

pub fn refusal(why: &str) -> Error {
    Error::new(409, "decision_refused", format!("This request cannot be decided: {why}."))
}

fn changed(app: &SharedApp) {
    app.bus.emit(crate::bus::Event::Changed { topic: "inbox" });
}

fn check(action: &Action) -> Result<()> {
    let wrong = match action {
        Action::Post { text, .. } if text.trim().is_empty() => Some("text is empty"),
        Action::Post { thread_ts: Some(ts), .. } if !is_ts(ts) => Some("thread_ts: use a Slack timestamp"),
        Action::React { ts, .. } if !is_ts(ts) => Some("ts: use a Slack timestamp"),
        Action::React { name, .. } if !is_reaction(name) => Some("name: use an emoji name such as eyes"),
        _ => None,
    };
    wrong.map_or(Ok(()), |what| Err(Error::invalid(what)))
}
