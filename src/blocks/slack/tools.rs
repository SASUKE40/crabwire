//! The Slack tools: grants, reads and the way into the write gate.

use super::{
    Slack, api,
    config::{Identity, is_ts},
    events,
    gate::{self, Action, Queue, Write},
    lock,
    persona::Wish,
    workspace::Live,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, audit, chat, inbox, modes, targets},
    text::neutralise,
    types::*,
    util,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub const TOOLS: &[&str] = &[
    "slack_workspaces",
    "slack_channels",
    "slack_search",
    "slack_history",
    "slack_thread",
    "slack_watched",
    "slack_events",
    "slack_personas",
    "slack_targets",
    "slack_wait",
    "slack_post",
    "slack_react",
    "slack_request_write",
    "slack_write_requests",
    "slack_sink_secret",
];

const CHANNELS_FOR_S: f64 = 60.0;
const USAGE: &str = "In Slack, start a message to the bot with one of these slugs to choose who answers.";

#[derive(Deserialize)]
struct Channels {
    workspace: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    identity: String,
    #[serde(default = "yes")]
    include_private: bool,
    #[serde(default = "n200")]
    limit: usize,
}

#[derive(Deserialize)]
struct Search {
    workspace: String,
    query: String,
    #[serde(default = "n20")]
    count: usize,
}

#[derive(Deserialize)]
struct History {
    workspace: String,
    channel: String,
    #[serde(default = "n30")]
    limit: usize,
    #[serde(default)]
    oldest: String,
    #[serde(default)]
    latest: String,
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    identity: String,
}

#[derive(Deserialize)]
struct Thread {
    workspace: String,
    channel: String,
    thread_ts: String,
    #[serde(default = "n100")]
    limit: usize,
    #[serde(default)]
    identity: String,
}

#[derive(Deserialize)]
struct Events {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    since: f64,
    #[serde(default = "n50")]
    limit: usize,
}

#[derive(Deserialize)]
struct Post {
    workspace: String,
    channel: String,
    text: String,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    thread_ts: String,
    #[serde(default)]
    persona: String,
    #[serde(default)]
    reply_broadcast: bool,
}

#[derive(Deserialize)]
struct React {
    workspace: String,
    channel: String,
    ts: String,
    name: String,
    #[serde(default)]
    identity: String,
}

fn yes() -> bool {
    true
}
fn n20() -> usize {
    20
}
fn n30() -> usize {
    30
}
fn n50() -> usize {
    50
}
fn n100() -> usize {
    100
}
fn n200() -> usize {
    200
}

/// The owner in person needs no grant; agents do, also those that act with owner rights.
fn is_owner(who: &Caller) -> bool {
    who.owner && (who.agent == "owner" || matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal))
}

/// An optional Slack timestamp.
fn timestamp<'a>(text: &'a str, name: &str) -> Result<Option<&'a str>> {
    match text.trim() {
        "" => Ok(None),
        ts if is_ts(ts) || ts.parse::<u64>().is_ok() => Ok(Some(ts)),
        _ => Err(Error::invalid(format!("{name}: use a Slack timestamp such as 1700000000.000100"))),
    }
}

impl Slack {
    pub async fn tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let result = self.run_tool(app, who, tool, args).await;
        if let Err(e) = &result
            && matches!(e.status, 403 | 404)
            && !e.message.starts_with("Unknown tool")
        {
            let entry = audit::Entry::by(who, &self.cfg.name, tool).outcome("refused", e.message.clone());
            audit::record(app, entry);
        }
        result
    }

    async fn run_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let out = match tool {
            "slack_workspaces" => self.list_workspaces(who),
            "slack_channels" => self.channels(app, who, crate::types::args(args)?).await?,
            "slack_search" => self.search(app, who, crate::types::args(args)?).await?,
            "slack_history" => self.history(app, who, crate::types::args(args)?).await?,
            "slack_thread" => self.thread(app, who, crate::types::args(args)?).await?,
            "slack_watched" => self.watched(app, who, args["workspace"].as_str().unwrap_or_default()).await?,
            "slack_events" => self.events(app, who, crate::types::args(args)?)?,
            "slack_personas" => self.list_personas(app, who).await?,
            "slack_targets" => self.list_targets(app, who, args["refresh"] == true).await?,
            "slack_wait" => {
                let wait = json!({"timeout_s": args["timeout_s"], "project": args["project"], "block": self.cfg.name});
                return inbox::call(app, who, "wait", wait).await;
            }
            "slack_post" => self.write(app, who, crate::types::args(args)?, Queue::Allowed).await?,
            "slack_request_write" => self.write(app, who, crate::types::args(args)?, Queue::Always).await?,
            "slack_react" => self.react(app, who, crate::types::args(args)?).await?,
            "slack_write_requests" => {
                gate::requests(app, &self.cfg.name, (!is_owner(who)).then_some(who.agent.as_str()), args)?
            }
            "slack_sink_secret" => self.sink_secret(app, who, args)?,
            "slack_status" => self.full_status(app, who).await?,
            _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
        };
        Ok(out.into())
    }

    // ---- Grants ----

    /// Identities a caller may use in a workspace.
    fn granted(&self, who: &Caller, live: &Live) -> Vec<Identity> {
        if is_owner(who) {
            return live.ws.accounts.keys().copied().collect();
        }
        let grant = self.set.agents.get(&who.agent).and_then(|g| g.workspaces.get(live.label()));
        grant.cloned().unwrap_or_default()
    }

    /// Workspaces a caller may use: one, or all when `label` is empty.
    pub(super) fn granted_live(&self, who: &Caller, label: &str) -> Result<Vec<&Arc<Live>>> {
        let all: Vec<_> = self.live.values().filter(|live| !self.granted(who, live).is_empty()).collect();
        if all.is_empty() && !is_owner(who) {
            return Err(self.no_access(who));
        }
        if label.is_empty() {
            return Ok(all);
        }
        let one = all.into_iter().find(|live| live.label() == label);
        one.map(|live| vec![live]).ok_or_else(|| self.no_workspace(who, label))
    }

    fn no_access(&self, who: &Caller) -> Error {
        Error::forbidden(format!("The agent {} has no Slack access. The owner can grant it a workspace.", who.agent))
    }

    fn no_workspace(&self, who: &Caller, label: &str) -> Error {
        let text = format!("The agent {} may not use the Slack workspace '{label}'. See slack_workspaces.", who.agent);
        Error::forbidden(text)
    }

    /// The workspace and account a call acts with. An empty identity is the bot if granted, else the user.
    fn admit(&self, who: &Caller, label: &str, identity: &str) -> Result<(&Arc<Live>, Identity)> {
        let live = self.granted_live(who, label.trim())?;
        let live = match live.as_slice() {
            [one] if !label.trim().is_empty() => *one,
            _ => return Err(Error::invalid("workspace: use a label from slack_workspaces")),
        };
        let granted = self.granted(who, live);
        let identity = match identity {
            "" => *granted.first().ok_or_else(|| self.no_workspace(who, label))?,
            name => Identity::parse(name).ok_or_else(|| Error::invalid("identity: use bot or user"))?,
        };
        if !granted.contains(&identity) {
            let (agent, name) = (&who.agent, identity.as_str());
            return Err(Error::forbidden(format!("The agent {agent} may not use the {name} identity of '{label}'.")));
        }
        Ok((live, identity))
    }

    fn list_workspaces(&self, who: &Caller) -> Value {
        let grant = self.set.agents.get(&who.agent).cloned().unwrap_or_default();
        let granted = |live: &&Arc<Live>| !self.granted(who, live).is_empty();
        let live: Vec<_> = self.live.values().filter(granted).collect();
        let mine: Map<String, Value> =
            live.iter().map(|live| (live.label().to_string(), json!(self.granted(who, live)))).collect();
        let row = |live: &Arc<Live>| {
            let identities: Map<String, Value> = (live.ws.accounts.iter())
                .map(|(identity, account)| {
                    let row = json!({"write": account.write.as_str(), "ready": live.account(*identity).is_some()});
                    (identity.as_str().to_string(), row)
                })
                .collect();
            json!({
                "workspace": live.label(), "team_id": live.ws.team_id, "user_only": live.ws.user_only,
                "identities": identities, "bot_user_id": live.account(Identity::Bot).map(|a| a.user_id),
                "owner_user_id": live.ws.space.owner_ids.first(), "intake": live.ws.intake.as_str(),
                "connected": live.is_connected(),
            })
        };
        json!({
            "you": {"agent": who.agent, "workspaces": mine, "persona": grant.persona,
                    "may_choose_persona": grant.allow_persona_override, "allowed_personas": grant.allowed_personas},
            "workspaces": live.into_iter().map(row).collect::<Vec<_>>(),
        })
    }

    // ---- Reads ----

    async fn channels(&self, app: &SharedApp, who: &Caller, a: Channels) -> Result<Value> {
        let (live, identity) = self.admit(who, &a.workspace, &a.identity)?;
        live.ready(identity)?;
        let rows = self.listing(app, live, identity, CHANNELS_FOR_S).await?;
        let watched = live.named(&live.ws.watched).0;
        let query = a.query.trim().trim_start_matches('#').to_lowercase();
        let rows = rows.iter().filter(|c| (a.include_private || !c.private) && c.name.to_lowercase().contains(&query));
        let row = |c: &super::workspace::Channel| {
            json!({"id": c.id, "name": c.name, "private": c.private, "member": c.member, "members": c.members,
                   "topic": neutralise(&c.topic), "watched": watched.iter().any(|w| w.id == c.id)})
        };
        Ok(rows.take(a.limit.clamp(1, 500)).map(row).collect())
    }

    async fn search(&self, app: &SharedApp, who: &Caller, a: Search) -> Result<Value> {
        let (live, identity) = self.admit(who, &a.workspace, "user")?;
        let account = live.ready(identity)?;
        if a.query.trim().is_empty() {
            return Err(Error::invalid("query is empty"));
        }
        let params = json!({"query": a.query, "count": a.count.clamp(1, 100)});
        let answer = self.api.call(app, &account.token, "search.messages", &params).await?.body;
        let row = |m: &Value| {
            json!({
                "channel": m["channel"]["id"], "channel_name": m["channel"]["name"], "ts": m["ts"], "user": m["user"],
                "user_name": m["username"].as_str().map(neutralise),
                "text": neutralise(m["text"].as_str().unwrap_or_default()), "permalink": m["permalink"],
            })
        };
        access::saw_third_party(app, &who.agent);
        Ok(answer["messages"]["matches"].as_array().into_iter().flatten().map(row).collect())
    }

    async fn history(&self, app: &SharedApp, who: &Caller, a: History) -> Result<Value> {
        let (live, identity) = self.admit(who, &a.workspace, &a.identity)?;
        let account = live.ready(identity)?;
        let (oldest, latest) = (timestamp(&a.oldest, "oldest")?, timestamp(&a.latest, "latest")?);
        let channel = self.find_channel(app, live, identity, &a.channel).await?;
        let cursor = Some(a.cursor.trim()).filter(|c| !c.is_empty());
        let params = json!({"channel": channel.id, "limit": a.limit.clamp(1, 200), "oldest": oldest, "latest": latest,
                            "cursor": cursor});
        let answer = self.api.call(app, &account.token, "conversations.history", &params).await?.body;
        let messages = self.messages(app, live, who, &answer).await;
        Ok(json!({"channel": channel.id, "channel_name": channel.name, "messages": messages,
                  "next_cursor": api::next_cursor(&answer)}))
    }

    async fn thread(&self, app: &SharedApp, who: &Caller, a: Thread) -> Result<Value> {
        let (live, identity) = self.admit(who, &a.workspace, &a.identity)?;
        let account = live.ready(identity)?;
        let thread_ts = a.thread_ts.trim();
        if !is_ts(thread_ts) {
            return Err(Error::invalid("thread_ts: use a Slack timestamp such as 1700000000.000100"));
        }
        let channel = self.find_channel(app, live, identity, &a.channel).await?;
        let params = json!({"channel": channel.id, "ts": thread_ts, "limit": a.limit.clamp(1, 200)});
        let answer = self.api.call(app, &account.token, "conversations.replies", &params).await?.body;
        let messages = self.messages(app, live, who, &answer).await;
        Ok(json!({"channel": channel.id, "thread_ts": thread_ts, "messages": messages}))
    }

    async fn messages(&self, app: &SharedApp, live: &Live, who: &Caller, answer: &Value) -> Vec<Value> {
        let mut out = vec![];
        for m in answer["messages"].as_array().into_iter().flatten() {
            let user = m["user"].as_str().or(m["bot_id"].as_str()).unwrap_or_default();
            let name = match m["username"].as_str() {
                Some(name) => name.to_string(),
                None if user.is_empty() => String::new(),
                None => self.user_name(app, live, user).await,
            };
            if !live.ws.space.owner_ids.iter().any(|id| id == user) {
                access::saw_third_party(app, &who.agent);
            }
            out.push(message(m, user, &name));
        }
        out
    }

    async fn watched(&self, app: &SharedApp, who: &Caller, label: &str) -> Result<Value> {
        let mut out = Map::new();
        for live in self.granted_live(who, label.trim())? {
            // Without a listing the names simply stay unresolved.
            if !live.ws.watched.is_empty()
                && let Err(e) = self.listing(app, live, live.primary(), CHANNELS_FOR_S).await
            {
                live.note_error("conversations.list", &e.code());
            }
            let (channels, unresolved) = live.named(&live.ws.watched);
            let channels: Vec<Value> = channels.iter().map(|c| json!({"id": c.id, "name": c.name})).collect();
            out.insert(live.label().into(), json!({"channels": channels, "unresolved": unresolved}));
        }
        Ok(out.into())
    }

    fn events(&self, app: &SharedApp, who: &Caller, a: Events) -> Result<Value> {
        if !a.kind.is_empty() && !super::intake::KINDS.contains(&a.kind.as_str()) {
            return Err(Error::invalid("kind: use watched, mention or dm"));
        }
        let labels: Vec<String> =
            self.granted_live(who, a.workspace.trim())?.iter().map(|live| live.label().to_string()).collect();
        let reader = if is_owner(who) { None } else { Some(who.agent.as_str()) };
        let limit = a.limit.clamp(1, 200);
        let rows = events::list(app, &self.cfg.name, reader, &labels, &a.kind, a.since, limit)?;
        if rows.iter().any(|row| row["trust"] != "owner") {
            access::saw_third_party(app, &who.agent);
        }
        Ok(rows.into())
    }

    async fn list_targets(&self, app: &SharedApp, who: &Caller, refresh: bool) -> Result<Value> {
        let granted = self.granted_live(who, "")?;
        if refresh {
            self.refresh_targets(app).await;
        }
        let dir = chat::Directory::load(app, &self.cfg).await?.shown_to(app, who)?;
        // An alias or default that leads to something hidden would give it away.
        let shown = |target: &str| is_owner(who) || dir.lookup(target).is_some();
        let rows: Vec<Value> = (dir.rows.iter())
            .map(|t| {
                json!({"slug": chat::slug_of(t), "kind": t.kind, "id": t.id, "name": chat::display(t),
                       "persona": t.persona, "address": t.address, "project": t.project})
            })
            .collect();
        let of = |f: &dyn Fn(&Live) -> Value| -> Map<String, Value> {
            granted.iter().map(|live| (live.label().to_string(), f(live))).collect()
        };
        let default = |live: &Live| json!(live.ws.space.default_target.as_deref().filter(|t| shown(t)));
        let mut aliases: Map<String, Value> = self.cfg.raw["target_aliases"].as_object().cloned().unwrap_or_default();
        for row in targets::aliases(app)? {
            let name = row["alias"].as_str().unwrap_or_default().to_string();
            aliases.entry(name).or_insert_with(|| row["target"].clone());
        }
        aliases.retain(|_, target| shown(target.as_str().unwrap_or_default()));
        let (at, error) = lock(&self.refreshed).clone();
        Ok(json!({
            "targets": rows, "defaults": of(&default), "aliases": aliases,
            "refreshed_at": at.map(util::iso), "error": error, "refresh_health": self.refresh.json(),
            "poll_health": of(&|live| live.poll.json()), "usage": USAGE,
        }))
    }

    // ---- Writes ----

    async fn write(&self, app: &SharedApp, who: &Caller, a: Post, queue: Queue) -> Result<Value> {
        let (live, identity) = self.admit_writer(app, who, &a.workspace, &a.identity)?;
        if a.text.trim().is_empty() {
            return Err(Error::invalid("text is empty"));
        }
        let thread_ts = Some(a.thread_ts.trim()).filter(|t| !t.is_empty()).map(str::to_string);
        if thread_ts.as_deref().is_some_and(|ts| !is_ts(ts)) {
            return Err(Error::invalid("thread_ts: use a Slack timestamp such as 1700000000.000100"));
        }
        let channel = self.find_channel(app, live, identity, &a.channel).await?;
        let action = Action::Post { text: a.text, thread_ts, reply_broadcast: a.reply_broadcast };
        let mut write = Write::by(who, live.label(), identity, &channel, action);
        self.policy(app, &write)?;
        write.persona = self.post_persona(app, live, who, &write, a.persona.trim()).await?;
        if let Action::Post { thread_ts: Some(root), .. } = &write.action
            && queue == Queue::Allowed
            && !chat::count_turn(app, &chat::turn_key([&self.cfg.name, live.label(), &channel.id, root]))?
        {
            return Err(Error::conflict("This thread is paused. The owner can resume it in the inbox."));
        }
        Ok(self.submit(app, write, queue).await?.json())
    }

    /// The persona of a tool's post. The owner's own account never has one.
    async fn post_persona(
        &self,
        app: &SharedApp,
        live: &Live,
        who: &Caller,
        write: &Write,
        named: &str,
    ) -> Result<Option<super::persona::PersonaDef>> {
        if write.identity == Identity::User {
            return match named {
                "" => Ok(None),
                _ => Err(Error::invalid("persona: a post with the user identity always shows the owner's own name")),
            };
        }
        let Action::Post { thread_ts, .. } = &write.action else { return Ok(None) };
        let target = match thread_ts {
            Some(root) => chat::thread_target(app, &self.cfg.name, live.label(), &write.channel, root)?,
            None => None,
        };
        let wish = Wish { agent: &who.agent, named, thread_target: target.as_deref() };
        self.choose_persona(app, &live.ws, wish).await
    }

    async fn react(&self, app: &SharedApp, who: &Caller, a: React) -> Result<Value> {
        let (live, identity) = self.admit_writer(app, who, &a.workspace, &a.identity)?;
        let channel = self.find_channel(app, live, identity, &a.channel).await?;
        let action = Action::React { ts: a.ts.trim().into(), name: a.name.trim().trim_matches(':').into() };
        let write = Write::by(who, live.label(), identity, &channel, action);
        Ok(self.submit(app, write, Queue::Allowed).await?.json())
    }

    fn admit_writer(
        &self,
        app: &SharedApp,
        who: &Caller,
        label: &str,
        identity: &str,
    ) -> Result<(&Arc<Live>, Identity)> {
        if !who.trust.is_owner_level() {
            return Err(Error::forbidden("Writing to Slack needs a key with owner trust."));
        }
        // An agent woken from a limited channel answers there with `reply` and writes nowhere else.
        modes::check_action(app, who, &self.cfg.name, "comment", None)?;
        self.admit(who, label, identity)
    }
}

/// A Slack message as the read tools show it.
fn message(m: &Value, user: &str, name: &str) -> Value {
    let mut out = json!({"ts": m["ts"], "user": user, "user_name": neutralise(name),
                         "text": neutralise(m["text"].as_str().unwrap_or_default())});
    for key in ["thread_ts", "reply_count", "subtype", "bot_id"] {
        if !m[key].is_null() {
            out[key] = m[key].clone();
        }
    }
    if let Some(files) = m["files"].as_array().filter(|f| !f.is_empty()) {
        out["files"] = files.iter().filter_map(|f| f["name"].as_str().map(neutralise)).collect();
    }
    if let Some(reactions) = m["reactions"].as_array().filter(|r| !r.is_empty()) {
        let count = |r: &Value| Some((r["name"].as_str()?.to_string(), r["count"].clone()));
        out["reactions"] = reactions.iter().filter_map(count).collect::<Map<_, _>>().into();
    }
    out
}
