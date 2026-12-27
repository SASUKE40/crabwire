//! Channel modes: off, watch, assist, triage, work; digests; `space_mode` and main targets.
//!
//! A mode is resolved from the most specific place that sets it. `actions`, `project` and `target` go through the same
//! chain, each on its own, so an override of the mode alone keeps a configured target.

use super::{access, agents, audit, chat, messaging, projects, wakes};
use crate::{Error, Result, app::SharedApp, bus::Event, types::*, util};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

mod digest;
mod status;

pub use digest::{Pending, digest, pending};
pub use status::{Place, Places, block_status, register_places, status};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS mode_overrides (
    block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, mode TEXT NOT NULL, actions TEXT, project TEXT,
    target TEXT, updated_at REAL NOT NULL, updated_by TEXT NOT NULL, PRIMARY KEY (block, space, channel)
);
CREATE TABLE IF NOT EXISTS mode_restrictions (
    handle TEXT PRIMARY KEY, agent TEXT NOT NULL, mode TEXT NOT NULL, actions TEXT NOT NULL, project TEXT,
    until REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS mode_restrictions_by_agent ON mode_restrictions(agent, until);
CREATE TABLE IF NOT EXISTS mode_events (
    id INTEGER PRIMARY KEY, block TEXT NOT NULL, space TEXT NOT NULL, channel TEXT NOT NULL, dm INTEGER NOT NULL,
    agent TEXT NOT NULL, project TEXT NOT NULL, entry TEXT NOT NULL, created_at REAL NOT NULL, delivered_at REAL
);
CREATE INDEX IF NOT EXISTS mode_events_pending ON mode_events(delivered_at, block, space, dm, agent, project);
CREATE TABLE IF NOT EXISTS mode_digests (
    block TEXT NOT NULL, space TEXT NOT NULL, dm INTEGER NOT NULL, agent TEXT NOT NULL, project TEXT NOT NULL,
    handle TEXT NOT NULL, count INTEGER NOT NULL, channel TEXT NOT NULL, items TEXT NOT NULL,
    PRIMARY KEY (block, space, dm, agent, project)
);
CREATE TABLE IF NOT EXISTS chat_mains (
    block TEXT NOT NULL, space TEXT NOT NULL, chat TEXT NOT NULL, target TEXT NOT NULL, updated_at REAL NOT NULL,
    PRIMARY KEY (block, space, chat)
);
";

pub const TOOLS: &[&str] = &["modes_status", "space_mode", "chat_main", "chat_main_set"];
pub const MODES: &[&str] = &["off", "watch", "assist", "triage", "work"];
pub const DM_MODES: &[&str] = &["off", "watch"];
pub const ACTIONS: &[&str] = &["reply", "label", "comment", "open_issue", "link_duplicate", "notify_owner"];

/// How long an agent woken by assist or triage must name the conversation when it acts in public.
const RESTRICTED_S: f64 = 3600.0;

#[derive(Default)]
pub struct State {
    places: RwLock<BTreeMap<String, Arc<dyn Places>>>,
    digests: digest::Backoff,
}

/// Starts the digest loop and the retry loop of the chat layer.
pub fn start(app: &SharedApp) {
    digest::start(app);
    chat::start(app);
}

/// Effective mode of a channel or repository.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mode {
    pub mode: String,
    /// `override`, `channel`, `space`, `legacy`, `project`, `default`
    pub source: String,
    pub project: Option<String>,
    /// Address or slug: the bound target, else the default one for this place.
    pub target: Option<String>,
    /// What an agent woken from here may do: `reply` for assist, the configured list for triage, empty otherwise.
    pub actions: Vec<String>,
}

impl Mode {
    /// Assist and triage wake with limits.
    pub fn is_restricted(&self) -> bool {
        matches!(self.mode.as_str(), "assist" | "triage")
    }
    pub fn allows(&self, action: &str) -> bool {
        !self.is_restricted() || self.actions.iter().any(|a| a == action)
    }
}

/// One step of the chain.
#[derive(Debug, Clone, Default, PartialEq)]
struct Rule {
    mode: Option<String>,
    actions: Option<Vec<String>>,
    project: Option<String>,
    target: Option<String>,
}

/// Reads a mode setting: a name, `false` for `off`, or `{mode, actions, project, target}`. `path` names it in errors.
fn rule(value: &Value, path: &str) -> Result<Rule> {
    let bad = |what: &str| Error::invalid(format!("{path}: {what}"));
    let text = |key: &str, v: &Value| match v {
        Value::Null => Ok(None),
        Value::String(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        _ => Err(Error::invalid(format!("{path}.{key}: use a name"))),
    };
    match value {
        Value::Null => Ok(Rule::default()),
        Value::Bool(false) => Ok(Rule { mode: Some("off".into()), ..Rule::default() }),
        Value::String(s) if MODES.contains(&s.as_str()) => Ok(Rule { mode: Some(s.clone()), ..Rule::default() }),
        Value::Object(map) => {
            let mut out = Rule::default();
            for (key, v) in map {
                match key.as_str() {
                    "mode" if v.is_object() => return Err(bad("mode: use a mode name")),
                    "mode" => out.mode = rule(v, path)?.mode,
                    "actions" => out.actions = actions(v, path)?,
                    "project" => out.project = text(key, v)?,
                    "target" => out.target = text(key, v)?,
                    _ => return Err(bad(&format!("unknown key '{key}'"))),
                }
            }
            Ok(out)
        }
        _ => Err(bad(&format!("use one of {}", MODES.join(", ")))),
    }
}

fn actions(value: &Value, path: &str) -> Result<Option<Vec<String>>> {
    if value.is_null() {
        return Ok(None);
    }
    let known = |v: &Value| v.as_str().filter(|a| ACTIONS.contains(a)).map(str::to_string);
    let list: Option<Vec<String>> = value.as_array().and_then(|l| l.iter().map(known).collect());
    let list = list.ok_or_else(|| Error::invalid(format!("{path}.actions: use a list of {}", ACTIONS.join(", "))))?;
    Ok(Some(list))
}

/// Checks the `mode`, `actions` and `channels` members of a space's settings at startup.
pub fn check_config(space: &Value, path: &str) -> Result<()> {
    rule(&space["mode"], &format!("{path}.mode"))?;
    actions(&space["actions"], path)?;
    match &space["channels"] {
        Value::Null => Ok(()),
        Value::Object(channels) => {
            channels.iter().try_for_each(|(id, v)| rule(v, &format!("{path}.channels.{id}")).map(drop))
        }
        _ => Err(Error::invalid(format!("{path}.channels: use a map of channel to mode"))),
    }
}

/// Settings of one space, whichever key the block keeps them under.
fn space_config<'a>(app: &'a SharedApp, block: &str, space: &str) -> &'a Value {
    let block = &app.cfg.root["blocks"][block];
    match &block["spaces"][space] {
        Value::Null => &block["workspaces"][space],
        found => found,
    }
}

struct Override {
    channel: String,
    rule: Rule,
}

fn load_override(c: &Connection, block: &str, space: &str, channel: &str) -> Result<Option<Override>> {
    let sql = "SELECT mode, actions, project, target FROM mode_overrides WHERE block=?1 AND space=?2 AND channel=?3";
    let row = c
        .query_row(sql, [block, space, channel], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    row.map(|(mode, actions, project, target)| {
        let actions = actions.as_deref().map(serde_json::from_str).transpose()?;
        Ok(Override { channel: channel.into(), rule: Rule { mode: Some(mode), actions, project, target } })
    })
    .transpose()
}

/// `#general` can also be stored as `general`.
fn lookup_names(names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for name in names.iter().filter(|n| !n.is_empty()) {
        for form in [name.strip_prefix('#').unwrap_or(name), name] {
            if !form.is_empty() && !out.iter().any(|n| n == form) {
                out.push(form.to_string());
            }
        }
    }
    out
}

/// Settings older than channel modes that imply one.
fn legacy(app: &SharedApp, block: &str, space: &str, names: &[String], project: Option<&str>) -> Option<&'static str> {
    let root = &app.cfg.root["blocks"][block];
    let own = space_config(app, block, space);
    let lists = |list: &Value, any: &str| {
        let hit = |v: &Value| match v {
            Value::String(s) => s == any || names.iter().any(|n| n.eq_ignore_ascii_case(s)),
            v => names.contains(&v.to_string()),
        };
        list.as_array().is_some_and(|l| l.iter().any(hit))
    };
    if lists(&own["listen"], "") || (project.is_some() && lists(&root["listen_channels"][space], "")) {
        return Some("assist");
    }
    let routed = root["routes"].as_object().is_some_and(|routes| {
        let covers = |route: &str, name: &str| match route.strip_suffix("/*") {
            Some(owner) => name.split_once('/').is_some_and(|(o, _)| o.eq_ignore_ascii_case(owner)),
            None => route.eq_ignore_ascii_case(name),
        };
        routes.keys().any(|r| names.iter().any(|n| covers(r, n)))
    });
    (routed || lists(&own["watched"], "*")).then_some("watch")
}

/// True when the only reason this channel has a mode is a `listen_channels` entry, which answers through the
/// project's own routine or not at all.
pub fn is_listen_channel(app: &SharedApp, block: &str, space: &str, names: &[&str], mode: &Mode) -> bool {
    let list = &app.cfg.root["blocks"][block]["listen_channels"][space];
    let names = lookup_names(names);
    mode.source == "legacy"
        && mode.mode == "assist"
        && list.as_array().is_some_and(|l| {
            l.iter().filter_map(Value::as_str).any(|s| names.iter().any(|n| n.eq_ignore_ascii_case(s)))
        })
}

struct Resolved {
    mode: Mode,
    triage_actions: Vec<String>,
    /// Channel that holds the override, empty for the whole space.
    override_channel: Option<String>,
}

fn resolve(app: &SharedApp, block: &str, space: &str, names: &[&str], project: Option<&str>) -> Result<Resolved> {
    let names = lookup_names(names);
    let stored = app.store.with(|c| {
        // Overrides by name are kept in lower case.
        let lower = |n: &String| Some(n.to_lowercase()).filter(|l| n.starts_with('#') && l != n);
        let places = names.iter().flat_map(|n| [Some(n.clone()), lower(n)]).flatten().chain([String::new()]);
        places.filter_map(|n| load_override(c, block, space, &n).transpose()).collect::<Result<Vec<_>>>()
    })?;
    let own = space_config(app, block, space);
    let path = format!("blocks.{block}.spaces.{space}");
    let mut chain: Vec<(&'static str, Rule)> = stored.iter().map(|o| ("override", o.rule.clone())).collect();
    for name in &names {
        chain.push(("channel", rule(&own["channels"][name.as_str()], &format!("{path}.channels.{name}"))?));
    }
    let mut whole = rule(&own["mode"], &format!("{path}.mode"))?;
    whole.actions = whole.actions.or(actions(&own["actions"], &path)?);
    whole.target = whole.target.or(own["target"].as_str().map(str::to_string));
    chain.push(("space", whole));

    let project = chain.iter().find_map(|(_, r)| r.project.clone()).or(project.map(str::to_string));
    let old = legacy(app, block, space, &names, project.as_deref());
    chain.push(("legacy", Rule { mode: old.map(str::to_string), ..Rule::default() }));
    if let Some(p) = &project {
        chain.push(("project", rule(&app.cfg.root["modes"]["projects"][p], &format!("modes.projects.{p}"))?));
    }
    chain.push(("default", rule(&app.cfg.root["modes"]["default"], "modes.default")?));

    let (source, mode) = chain
        .iter()
        .find_map(|(source, r)| Some((*source, r.mode.clone()?)))
        .unwrap_or_else(|| ("default", "off".into()));
    let triage_actions = chain.iter().find_map(|(_, r)| r.actions.clone()).unwrap_or_else(|| vec!["reply".into()]);
    let target = chain.iter().find_map(|(_, r)| r.target.clone().filter(|t| !t.is_empty()));
    let answers = Mode { mode: mode.clone(), source: source.into(), ..Mode::default() };
    let borrowed: Vec<&str> = names.iter().map(String::as_str).collect();
    let target = match target {
        Some(target) => Some(target),
        None if is_listen_channel(app, block, space, &borrowed, &answers) => {
            project.as_deref().and_then(|p| wakes::project_primary(app, p)).map(|r| r.address())
        }
        None => default_target(app, &mode, own, project.as_deref())?,
    };
    let actions = match mode.as_str() {
        "assist" => vec!["reply".to_string()],
        "triage" => triage_actions.clone(),
        _ => vec![],
    };
    Ok(Resolved {
        mode: Mode { mode, source: source.into(), project, target, actions },
        triage_actions,
        override_channel: stored.into_iter().next().map(|o| o.channel),
    })
}

/// A project's triage agent, the space's default target, then the project's route.
fn default_target(app: &SharedApp, mode: &str, space: &Value, project: Option<&str>) -> Result<Option<String>> {
    if let (true, Some(p)) = (mode == "triage", project) {
        let name = format!("claude-{p}-triage");
        if let Some(routine) = wakes::routine_named(app, &name)? {
            return Ok(Some(routine.address()));
        }
        if agents::is_known(app, &name)? {
            return Ok(Some(format!("agent:{name}")));
        }
    }
    if let Some(target) = space["default_target"].as_str() {
        return Ok(Some(target.to_lowercase()));
    }
    let Some(p) = project else { return Ok(None) };
    Ok(chat::ports::route(app, Some(p))?.filter(|r| r.of_project).map(|r| r.to))
}

/// Names a channel can be configured under, most specific first: id, parent id, `#name`.
pub fn effective(app: &SharedApp, block: &str, space: &str, names: &[&str], project: Option<&str>) -> Result<Mode> {
    Ok(resolve(app, block, space, names, project)?.mode)
}

/// False when nobody ever chose a mode for this place, not even `modes.default`. Chat messages there follow
/// visibility rules instead.
pub fn is_set(app: &SharedApp, mode: &Mode) -> bool {
    mode.source != "default" || !app.cfg.root["modes"]["default"].is_null()
}

/// Mode for direct messages from people other than the owner: `off` or `watch`.
pub fn dm_mode(app: &SharedApp, block: &str) -> String {
    let off = match &app.cfg.root["blocks"][block]["dm_mode"] {
        Value::Bool(on) => !on,
        v => v == "off",
    };
    if off { "off" } else { "watch" }.to_string()
}

/// Longest answer an agent may post in assist mode.
pub fn assist_limit(app: &SharedApp) -> usize {
    app.cfg.u64("modes.assist_max_chars", 1500).max(1) as usize
}

// ---- Restricted wakes ----

/// Marks `agent` as restricted to `handle` with these actions (assist or triage wake), for 3600 s.
pub fn restrict(app: &SharedApp, agent: &str, handle: &str, mode: &Mode) -> Result<()> {
    let actions = serde_json::to_string(&mode.actions)?;
    app.store.with(|c| {
        c.execute("DELETE FROM mode_restrictions WHERE until<?1", [util::now() - 30.0 * 86_400.0])?;
        c.execute(
            "INSERT INTO mode_restrictions VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(handle) DO UPDATE SET agent=excluded.agent, mode=excluded.mode, actions=excluded.actions,
                 project=excluded.project, until=excluded.until",
            params![handle, agent, mode.mode, actions, mode.project, util::now() + RESTRICTED_S],
        )?;
        Ok(())
    })
}

/// The agent and mode a conversation was limited to when it woke somebody.
pub fn restriction(app: &SharedApp, handle: &str) -> Result<Option<(String, Mode)>> {
    let row = app.store.with(|c| {
        let sql = "SELECT agent, mode, actions, project FROM mode_restrictions WHERE handle=?1";
        let read = |r: &rusqlite::Row| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?));
        Ok(c.query_row(sql, [handle], read).optional()?)
    })?;
    row.map(|(agent, mode, actions, project)| {
        let actions = serde_json::from_str(&actions)?;
        Ok((agent, Mode { mode, source: String::new(), project, target: None, actions }))
    })
    .transpose()
}

/// Gives a wake that really started its full time under the limits of its conversation, if there are any.
pub(super) fn renew(c: &Connection, handle: &str) -> Result<()> {
    c.execute("UPDATE mode_restrictions SET until=?2 WHERE handle=?1", params![handle, util::now() + RESTRICTED_S])?;
    Ok(())
}

/// Refuses a provider action (`reply`, `label`, ...) that the conversation's mode does not allow. An agent under a
/// restricted wake has to name the conversation of that wake; no other handle will do.
pub fn check_action(app: &SharedApp, who: &Caller, block: &str, action: &str, handle: Option<&str>) -> Result<()> {
    if is_unlimited(who) {
        return Ok(());
    }
    if let Some(handle) = handle.filter(|h| !h.is_empty())
        && let Some(limits) = restriction(app, handle)?
    {
        return allowed(who, action, &limits);
    }
    let sql = "SELECT 1 FROM mode_restrictions WHERE agent=?1 AND until>?2";
    let open =
        app.store.with(|c| Ok(c.query_row(sql, params![who.agent, util::now()], |_| Ok(())).optional()?.is_some()))?;
    if open {
        return Err(Error::forbidden(format!(
            "You were woken from a limited channel, so {block} requires its conversation handle. \
             Use reply with that conversation."
        )));
    }
    Ok(())
}

/// As [`check_action`], for an answer on a conversation already known to belong to the caller. One without limits can
/// be answered even while the agent is under a restricted wake from somewhere else.
pub fn check_answer(app: &SharedApp, who: &Caller, action: &str, handle: &str) -> Result<()> {
    if is_unlimited(who) {
        return Ok(());
    }
    restriction(app, handle)?.map_or(Ok(()), |limits| allowed(who, action, &limits))
}

fn is_unlimited(who: &Caller) -> bool {
    matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal)
}

fn allowed(who: &Caller, action: &str, (agent, mode): &(String, Mode)) -> Result<()> {
    if *agent != who.agent {
        return Err(Error::not_found("Conversation not found."));
    }
    if !mode.allows(action) {
        let allowed = if mode.actions.is_empty() { "nothing".into() } else { mode.actions.join(", ") };
        return Err(Error::forbidden(format!(
            "The {} mode of this channel allows {allowed}, not {action}.",
            mode.mode
        )));
    }
    Ok(())
}

// ---- Renames ----

/// Moves this module's rows, and those of the chat layer, when an agent is renamed. Runs inside the caller's
/// transaction, like the other two.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    for table in ["mode_restrictions", "mode_events", "mode_digests"] {
        tx.execute(&format!("UPDATE OR REPLACE {table} SET agent=?2 WHERE agent=?1"), [from, to])?;
    }
    rename_target(tx, &format!("agent:{from}"), &format!("agent:{to}"))
}

/// `project` columns are moved by [`projects`]; this is for places that a project answers.
pub fn rename_project(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename_target(tx, &format!("project:{from}"), &format!("project:{to}"))
}

/// Places that the project answered keep their mode.
pub fn remove_project(tx: &Transaction, slug: &str) -> Result<()> {
    let target = format!("project:{slug}");
    tx.execute("UPDATE mode_overrides SET target=NULL WHERE target=?1", [&target])?;
    tx.execute("DELETE FROM chat_mains WHERE target=?1", [&target])?;
    Ok(())
}

fn rename_target(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    for table in ["mode_overrides", "chat_mains"] {
        tx.execute(&format!("UPDATE {table} SET target=?2 WHERE target=?1"), [from, to])?;
    }
    chat::rename_target(tx, from, to)
}

// ---- Changing modes ----

#[derive(Deserialize)]
struct SpaceMode {
    block: String,
    space: String,
    mode: String,
    #[serde(default)]
    channel: String,
}

/// Saves or removes an override and returns the resulting row. In `args`, an absent `actions`, `project` or `target`
/// keeps the stored value and null clears it; `target: ""` clears it too.
pub async fn save(app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
    access::require_owner(who)?;
    let given: SpaceMode = crate::types::args(args.clone())?;
    let (block, space, channel) = (given.block.trim(), given.space.trim(), given.channel.trim());
    let mut place = status::find(app, block, space, channel)?;
    if channel.chars().count() > 256 || channel.chars().any(char::is_control) {
        return Err(Error::invalid("channel: use a channel id or #name"));
    }
    // Kept under the channel's id; under its name only while no listed channel has it.
    if channel.starts_with('#') && place.channel == channel {
        place.channel = channel.to_lowercase();
    }
    let key = if channel.is_empty() { "" } else { place.channel.as_str() };
    let mut old = if key.is_empty() { vec![String::new()] } else { stored_names(app, &place)? };
    if given.mode != "inherit" {
        if !MODES.contains(&given.mode.as_str()) {
            return Err(Error::invalid(format!("mode: use one of {}, or inherit", MODES.join(", "))));
        }
        status::require_connected(app, block, space)?;
        let last = old.iter().find(|c| *c == key).or(old.first());
        let kept = app.store.with(|c| last.map_or(Ok(None), |name| load_override(c, block, space, name)))?;
        let kept = kept.map(|o| o.rule).unwrap_or_default();
        let new = Rule { mode: Some(given.mode.clone()), ..change(app, who, &args, kept).await? };
        store_override(app, who, block, space, key, &new)?;
        old.retain(|name| name != key);
    }
    app.store.with(|c| {
        let sql = "DELETE FROM mode_overrides WHERE block=?1 AND space=?2 AND channel=?3";
        old.iter().try_for_each(|name| Ok(c.execute(sql, [block, space, name]).map(drop)?))
    })?;
    audit::record(
        app,
        audit::Entry::by(who, block, "modes.set").target(join_place(space, channel)).outcome("ok", &given.mode),
    );
    app.bus.emit(Event::Changed { topic: "modes" });
    messaging::flush_owner_queue(app).await;
    status::row(app, &place)
}

/// Channel keys under which this place has an override: its id, and its name in any case.
fn stored_names(app: &SharedApp, place: &Place) -> Result<Vec<String>> {
    let name = Some(place.name.to_lowercase()).filter(|n| !n.is_empty() && place.name != place.channel);
    let mut keys = overridden(app, &place.block, &place.space)?;
    keys.retain(|k| *k == place.channel || name.as_deref() == Some(k.trim_start_matches('#').to_lowercase().as_str()));
    Ok(keys)
}

/// Address of a target that exists now. The resolver alone takes any address as it is given.
async fn known_target(app: &SharedApp, who: &Caller, name: &str) -> Result<String> {
    let address = chat::ports::resolve(app, who, name).await?;
    let known = chat::ports::targets(app).await?.into_iter().find(|t| t.address.eq_ignore_ascii_case(&address));
    known.map(|t| t.address).ok_or_else(|| Error::not_found(format!("There is no target '{name}'. See targets.")))
}

async fn change(app: &SharedApp, who: &Caller, args: &Value, kept: Rule) -> Result<Rule> {
    let mut new = kept;
    if let Some(v) = args.get("actions") {
        new.actions = actions(v, "space_mode")?;
    }
    if let Some(v) = args.get("project") {
        new.project = match v.as_str().map(str::trim) {
            Some("") | None => None,
            Some(slug) => Some(projects::require(app, slug)?),
        };
    }
    if let Some(v) = args.get("target") {
        new.target = match v.as_str().map(str::trim) {
            Some("") | None => None,
            Some(to) => Some(known_target(app, who, to).await?),
        };
    }
    Ok(new)
}

fn store_override(app: &SharedApp, who: &Caller, block: &str, space: &str, channel: &str, rule: &Rule) -> Result<()> {
    let actions = rule.actions.as_ref().map(serde_json::to_string).transpose()?;
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO mode_overrides VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![block, space, channel, rule.mode, actions, rule.project, rule.target, util::now(), who.client_id],
        )?;
        Ok(())
    })
}

/// Channels of a space that have a saved override.
pub fn overridden(app: &SharedApp, block: &str, space: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let sql = "SELECT channel FROM mode_overrides WHERE block=?1 AND space=?2 AND channel<>'' ORDER BY channel";
        Ok(c.prepare(sql)?.query_map([block, space], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

fn join_place(space: &str, channel: &str) -> String {
    if channel.is_empty() { space.to_string() } else { format!("{space}/{channel}") }
}

// ---- Main targets ----

/// Saved main target for a chat, then for its space.
pub fn main_target(app: &SharedApp, block: &str, space: &str, chat: &str) -> Result<Option<(String, &'static str)>> {
    let read = |chat: &str| {
        app.store.with(|c| {
            let sql = "SELECT target FROM chat_mains WHERE block=?1 AND space=?2 AND chat=?3";
            Ok(c.query_row(sql, [block, space, chat], |r| r.get::<_, String>(0)).optional()?)
        })
    };
    if !chat.is_empty()
        && let Some(target) = read(chat)?
    {
        return Ok(Some((target, "chat")));
    }
    Ok(read("")?.map(|t| (t, "space")))
}

/// Chats of a space with a saved main target.
pub fn chats_with_main(app: &SharedApp, block: &str, space: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT chat FROM chat_mains WHERE block=?1 AND space=?2 AND chat<>'' ORDER BY chat")?;
        Ok(q.query_map([block, space], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Stores who answers in a chat (`chat` empty: in the whole space). `target` must already be a resolved address;
/// empty restores the default. Prefer [`save_main`], which resolves names.
pub fn set_main_target(
    app: &SharedApp,
    who: &Caller,
    block: &str,
    space: &str,
    chat: &str,
    target: &str,
) -> Result<Value> {
    if chat.chars().count() > 256 || chat.chars().any(char::is_whitespace) {
        return Err(Error::invalid("chat: use a chat id of at most 256 characters without spaces"));
    }
    let settings = chat::space_settings(app, block, space)
        .ok_or_else(|| Error::not_found(format!("no space '{space}' in {block}; see chat_main")))?;
    // One conversation per space: the chat id of a direct-only platform says nothing.
    let chat = if chat::platform(app, block).is_some_and(|p| p.is_direct_only()) { "" } else { chat };
    app.store.with(|c| {
        if target.is_empty() {
            c.execute("DELETE FROM chat_mains WHERE block=?1 AND space=?2 AND chat=?3", [block, space, chat])?;
        } else {
            let sql = "INSERT OR REPLACE INTO chat_mains VALUES (?1,?2,?3,?4,?5)";
            c.execute(sql, params![block, space, chat, target, util::now()])?;
        }
        Ok(())
    })?;
    chat::forget_hints(app, block, space, chat)?;
    let entry = audit::Entry { ref_: target.into(), ..audit::Entry::by(who, block, "chat_main_set") };
    audit::record(app, entry.target(join_place(space, chat)));
    app.bus.emit(Event::Changed { topic: "chat_main" });
    let main = main_target(app, block, space, chat)?;
    let main = main.or_else(|| settings.default_target.map(|t| (t, "space")));
    Ok(json!({"block": block, "space": space, "chat": chat,
              "main": main.map(|(target, level)| json!({"target": target, "name": target, "level": level}))}))
}

/// `chat_main_set`: resolves the target, stores it and returns the updated block entry of `chat_main`.
pub async fn save_main(
    app: &SharedApp,
    who: &Caller,
    block: &str,
    space: &str,
    chat: &str,
    target: &str,
) -> Result<Value> {
    access::require_owner(who)?;
    let address = match target.trim() {
        "" => String::new(),
        to => known_target(app, who, to).await?,
    };
    set_main_target(app, who, block, space, chat, &address)?;
    let listing = chat::mains(app, who, &chat::MainFilter { block: Some(block.into()), ..Default::default() }).await?;
    Ok(listing["blocks"][0].clone())
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct Main {
        block: String,
        space: String,
        #[serde(default)]
        chat: String,
        target: String,
    }
    let args = without_nulls(args);
    Ok(match tool {
        "modes_status" => status(app, who)?,
        "space_mode" => save(app, who, args).await?,
        "chat_main" => chat::mains(app, who, &crate::types::args(args)?).await?,
        "chat_main_set" => {
            let m: Main = crate::types::args(args)?;
            save_main(app, who, m.block.trim(), m.space.trim(), m.chat.trim(), &m.target).await?
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

/// In tool arguments null means "not given".
fn without_nulls(args: Value) -> Value {
    match args {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).collect::<Map<_, _>>()),
        _ => json!({}),
    }
}

#[cfg(test)]
mod tests;
