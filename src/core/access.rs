//! Who a credential belongs to and what it may do: key lookup, owner access, third-party window, approval links, tool policy.

use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    companion_server,
    core::{agents, audit, conversations, pairing, projects},
    http, mcp,
    types::*,
    util,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, sync::LazyLock};

mod grants;
mod policy;

pub use grants::routes;
pub use policy::Role;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_access (
    agent TEXT PRIMARY KEY, scopes TEXT, tools TEXT, targets TEXT, owner_access INTEGER,
    updated_at REAL NOT NULL, updated_by TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS third_party_seen (agent TEXT PRIMARY KEY, at REAL NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_activity (
    agent TEXT PRIMARY KEY, auth TEXT NOT NULL, client_id TEXT NOT NULL, at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS owner_grants (
    hash TEXT PRIMARY KEY, agent TEXT NOT NULL, client_id TEXT NOT NULL, tool TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open', created_at REAL NOT NULL, expires_at REAL NOT NULL, decided_by TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS owner_grants_agent ON owner_grants (agent, status);
";

pub const TOOLS: &[&str] = &["login_link"];

#[derive(Default)]
pub struct State {}

// ---- Who is calling ----

/// Resolves a bearer token of any kind (static, inbox-only, paired, OAuth, companion). `None` when unknown.
pub fn authenticate(app: &SharedApp, token: &str) -> Result<Option<Caller>> {
    if token.starts_with("cwd_") {
        return companion_server::authenticate(app, token);
    }
    if let Some(name) = static_key(app, token) {
        return static_caller(app, &name).map(Some);
    }
    if token.starts_with("crabwire_") {
        return pairing::lookup(app, token)?.map(|key| paired_caller(app, key)).transpose();
    }
    http::oauth::lookup(app, token)
}

/// Name of the static key with this value. Compares every key, so the time tells nothing about which one is close.
fn static_key(app: &SharedApp, token: &str) -> Option<String> {
    let given = util::sha256_hex(token);
    app.cfg.static_keys().into_iter().fold(None, |found, (name, key)| {
        let same = util::ct_eq(util::sha256_hex(key), &given);
        if same { Some(name) } else { found }
    })
}

fn static_caller(app: &SharedApp, name: &str) -> Result<Caller> {
    let client_id = format!("key:{name}");
    match inbox_agent(app, name) {
        // Reads the whole mailbox of its agent and nothing else, so the agent's limits do not apply.
        Some(agent) => {
            let caller = agent_caller(app, &agent, AuthKind::InboxKey, &client_id)?;
            Ok(Caller { limits: Limits::default(), ..caller })
        }
        None => agent_caller(app, name, AuthKind::Key, &client_id),
    }
}

fn paired_caller(app: &SharedApp, key: pairing::PairedKey) -> Result<Caller> {
    let caller = agent_caller(app, &key.agent, AuthKind::Connect, &format!("connect:{}", key.id))?;
    Ok(Caller { grants: Some(key.grants), project: key.project, ..caller })
}

/// The agent whose inbox a static key is confined to (`auth.inbox_keys`).
pub fn inbox_agent(app: &SharedApp, key: &str) -> Option<String> {
    let configured = app.cfg.get("auth.inbox_keys").and_then(Value::as_object);
    let entry = configured.and_then(|m| m.iter().find(|(name, _)| agent_name(name) == key));
    match entry {
        Some((_, agent)) => agent.as_str().map(agent_name),
        None => (key == "channel").then(|| "claude-code".into()),
    }
}

/// Caller for an agent's credential with limits, owner access and the third-party window applied.
pub fn agent_caller(app: &SharedApp, agent: &str, auth: AuthKind, client_id: &str) -> Result<Caller> {
    let stored = stored(app, agent)?;
    let limits = limits(app, agent, &stored).0;
    let window = in_third_party_window(app, agent);
    // The owner's own key is the owner, whatever it has read.
    let owner_key = auth == AuthKind::Key && agent == "owner";
    let owner = !limits.any()
        && match auth {
            AuthKind::Key | AuthKind::Oauth => owner_key || (!window && owner_access(app, agent, &stored).0),
            _ => false,
        };
    Ok(Caller {
        agent: agent.into(),
        label: if owner_key { "Owner".into() } else { agents::label(app, agent) },
        auth,
        client_id: client_id.into(),
        origin: "mcp".into(),
        limits,
        grants: None,
        project: None,
        owner,
        trust: match (owner_key && owner, window) {
            (true, _) => Trust::Owner,
            (_, true) => Trust::Agent,
            _ => Trust::OwnerAgent,
        },
    })
}

/// The same principal with the rights it has now, or `None` once its credential no longer works. For work done later
/// on behalf of a caller: signed links and event subscriptions.
pub fn current(app: &SharedApp, saved: &Caller) -> Result<Option<Caller>> {
    Ok(match saved.auth {
        AuthKind::Key | AuthKind::InboxKey => {
            let name = saved.client_id.strip_prefix("key:").filter(|name| app.cfg.static_keys().contains_key(*name));
            name.map(|name| static_caller(app, name)).transpose()?
        }
        AuthKind::Connect => {
            let id = saved.client_id.strip_prefix("connect:").unwrap_or_default();
            pairing::by_id(app, id)?.map(|key| paired_caller(app, key)).transpose()?
        }
        AuthKind::Oauth if http::oauth::is_live(app, &saved.client_id, &saved.agent)? => {
            Some(agent_caller(app, &saved.agent, AuthKind::Oauth, &saved.client_id)?)
        }
        AuthKind::OwnerSession | AuthKind::Internal => Some(saved.clone()),
        _ => None,
    })
}

/// The signed-in owner in the console.
pub fn owner_session(label: &str) -> Caller {
    Caller {
        auth: AuthKind::OwnerSession,
        client_id: format!("admin:{label}"),
        origin: "console".into(),
        ..Caller::system("console")
    }
}

// ---- Limits and owner access ----

/// Rights the owner stored for an agent. The config file wins over them.
#[derive(Debug, Clone, Default)]
struct Stored {
    limits: Limits,
    owner_access: Option<bool>,
}

/// `(member of Limits, config key)`.
const LIMITS: [(&str, &str); 3] = [("scopes", "key_scopes"), ("tools", "key_tools"), ("targets", "key_targets")];

fn field<'a>(limits: &'a mut Limits, name: &str) -> &'a mut Option<Vec<String>> {
    match name {
        "scopes" => &mut limits.scopes,
        "tools" => &mut limits.tools,
        _ => &mut limits.targets,
    }
}

fn stored(app: &SharedApp, agent: &str) -> Result<Stored> {
    let list = |text: Option<String>| text.and_then(|t| serde_json::from_str(&t).ok());
    let row = app.store.with(|c| {
        Ok(c.query_row("SELECT scopes, tools, targets, owner_access FROM agent_access WHERE agent=?1", [agent], |r| {
            Ok(Stored {
                limits: Limits { scopes: list(r.get(0)?), tools: list(r.get(1)?), targets: list(r.get(2)?) },
                owner_access: r.get(3)?,
            })
        })
        .optional()?)
    })?;
    Ok(row.unwrap_or_default())
}

/// Limits in force and, per limit, where each comes from (`config` or `stored`).
fn limits(app: &SharedApp, agent: &str, stored: &Stored) -> (Limits, BTreeMap<&'static str, &'static str>) {
    let (mut out, mut source) = (stored.limits.clone(), BTreeMap::new());
    for (name, key) in LIMITS {
        let slot = field(&mut out, name);
        if let Some(fixed) = config_limit(app, key, agent) {
            *slot = Some(fixed);
            source.insert(name, "config");
        } else if slot.is_some() {
            source.insert(name, "stored");
        }
    }
    (out, source)
}

/// True when the agent's limits leave it this tool.
pub fn may_use(app: &SharedApp, agent: &str, tool: &str) -> Result<bool> {
    let tools = limits(app, agent, &stored(app, agent)?).0.tools;
    Ok(tools.is_none_or(|allowed| allowed.iter().any(|t| t == tool)))
}

fn config_limit(app: &SharedApp, key: &str, agent: &str) -> Option<Vec<String>> {
    let map = app.cfg.get(&format!("auth.{key}"))?.as_object()?;
    map.iter().find(|(name, _)| agent_name(name) == agent).and_then(|(_, list)| strings(list))
}

/// Whether an agent without limits holds owner access, and who decided: `config`, `stored` or `default`.
fn owner_access(app: &SharedApp, agent: &str, stored: &Stored) -> (bool, &'static str) {
    if listed(app, "auth.owner_agents", agent) {
        (true, "config")
    } else if listed(app, "auth.scoped_agents", agent) {
        (false, "config")
    } else if let Some(on) = stored.owner_access {
        (on, "stored")
    } else {
        (app.cfg.bool("auth.agent_owner_access", true), "default")
    }
}

/// Agents that hold owner access by name, from the config or a choice of the owner.
pub fn owner_agents(app: &SharedApp) -> Result<Vec<String>> {
    let mut out: Vec<String> = app.store.with(|c| {
        let mut q = c.prepare("SELECT agent FROM agent_access WHERE owner_access=1")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })?;
    let configured = app.cfg.get("auth.owner_agents").and_then(strings).unwrap_or_default();
    out.extend(configured.iter().map(|name| agent_name(name)));
    Ok(out)
}

fn always_offered(app: &SharedApp, agent: &str) -> bool {
    !listed(app, "auth.scoped_agents", agent)
}

fn listed(app: &SharedApp, path: &str, agent: &str) -> bool {
    app.cfg.get(path).and_then(strings).is_some_and(|list| list.iter().any(|name| agent_name(name) == agent))
}

/// A list setting, which may be written as a single string.
fn strings(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(a) => Some(a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()),
        _ => None,
    }
}

fn agent_name(text: &str) -> String {
    text.trim().to_lowercase().replace('_', "-")
}

/// Audits the owner access a newly connected OAuth agent starts with.
pub fn note_new_agent(app: &SharedApp, who: &Caller, agent: &str) -> Result<()> {
    let (on, source) = owner_access(app, agent, &stored(app, agent)?);
    let detail = format!("owner access {} ({source})", if on { "on" } else { "off" });
    audit::record(app, audit::Entry::by(who, "crabwire", "agent_scope_default").target(agent).outcome("ok", detail));
    Ok(())
}

/// `GET /api/agents/{agent}/access` (docs/spec/21-console-api.md).
pub fn describe(app: &SharedApp, agent: &str) -> Result<Value> {
    if !agents::valid_name(agent) || agent == "owner" {
        return Err(Error::new(400, "invalid_agent", "Not the name of an agent."));
    }
    let stored = stored(app, agent)?;
    let (limits, source) = limits(app, agent, &stored);
    let (on, decided) = owner_access(app, agent, &stored);
    let signs_in = app.cfg.static_keys().contains_key(agent) && inbox_agent(app, agent).is_none()
        || http::oauth::has_agent(app, agent)?;
    let all = mcp::registry::list(app, &Caller::system("console"));
    let mut tools: Vec<&str> = all.iter().filter_map(|t| t["name"].as_str()).collect();
    tools.sort_unstable();
    Ok(json!({
        "agent": agent, "scopes": limits.scopes, "tools": limits.tools, "targets": limits.targets,
        "source": {"scopes": source.get("scopes"), "tools": source.get("tools"), "targets": source.get("targets")},
        "tool_choices": tools,
        "owner_access": on, "owner_access_source": decided, "owner_access_applies": signs_in && !limits.any(),
    }))
}

/// `PUT /api/agents/{agent}/access`: changes stored limits and owner access. The error's message is the `detail`
/// of the answer: the field for `invalid_access` and `access_from_config`.
pub fn change(app: &SharedApp, by: &Caller, agent: &str, patch: &Map<String, Value>) -> Result<Value> {
    let current = describe(app, agent)?;
    let known = |k: &String| k == "owner_access" || LIMITS.iter().any(|(name, _)| name == k);
    if patch.is_empty() || !patch.keys().all(known) {
        return Err(Error::invalid("Send scopes, tools, targets or owner_access."));
    }
    let mut next = stored(app, agent)?;
    for (name, _) in LIMITS {
        let Some(value) = patch.get(name) else { continue };
        if current["source"][name] == "config" {
            return Err(Error::new(400, "access_from_config", name));
        }
        *field(&mut next.limits, name) = checked_limit(app, name, value)?;
    }
    if let Some(value) = patch.get("owner_access") {
        let on = value.as_bool().ok_or_else(|| Error::invalid("owner_access must be true or false."))?;
        if current["owner_access_source"] == "config" {
            return Err(Error::new(400, "access_from_config", "owner_access"));
        }
        next.owner_access = Some(on);
    }
    store(app, agent, &next, &by.client_id)?;
    let fields: Vec<&str> = patch.keys().map(String::as_str).collect();
    let audit_as = |action: &str| audit::Entry::by(by, "crabwire", action).target(agent);
    audit::record(app, audit_as("agent_access_set").outcome("ok", fields.join(", ")));
    if current["owner_access"] == true && patch.get("owner_access") == Some(&Value::Bool(false)) {
        audit::record(app, audit_as("owner_grant_revoked"));
    }
    describe(app, agent)
}

fn checked_limit(app: &SharedApp, name: &'static str, value: &Value) -> Result<Option<Vec<String>>> {
    static TOOL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("^[a-z0-9_]+$").unwrap());
    static TARGET: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("^[A-Za-z0-9][A-Za-z0-9:_./@#+-]{0,199}$").unwrap());
    if value.is_null() {
        return Ok(None);
    }
    let bad = || Error::new(400, "invalid_access", name);
    let items = value.as_array().ok_or_else(|| Error::invalid(format!("{name} must be a list or null.")))?;
    let max = if name == "tools" { 256 } else { 64 };
    if items.is_empty() || items.len() > max {
        return Err(Error::invalid(format!("{name} takes 1 to {max} entries.")));
    }
    let mut out: Vec<String> = vec![];
    for item in items {
        let text = item.as_str().ok_or_else(|| Error::invalid(format!("{name} takes strings.")))?;
        let ok = match name {
            "scopes" => valid_scope(app, text)?,
            "tools" => TOOL.is_match(text),
            _ => TARGET.is_match(text),
        };
        if !ok {
            return Err(bad());
        }
        if !out.iter().any(|x| x == text) {
            out.push(text.into());
        }
    }
    Ok(Some(out))
}

fn valid_scope(app: &SharedApp, scope: &str) -> Result<bool> {
    Ok(match scope.split_once(':') {
        None => scope == "*" || scope == "general",
        Some(("agent", name)) => agents::valid_name(name),
        Some(("project", slug)) => projects::get(app, slug)?.is_some(),
        _ => false,
    })
}

fn store(app: &SharedApp, agent: &str, next: &Stored, by: &str) -> Result<()> {
    let text = |list: &Option<Vec<String>>| list.as_ref().map(|l| json!(l).to_string());
    let Limits { scopes, tools, targets } = &next.limits;
    app.store.with(|c| {
        Ok(c.execute(
            "INSERT INTO agent_access (agent, scopes, tools, targets, owner_access, updated_at, updated_by)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(agent) DO UPDATE SET scopes=excluded.scopes, tools=excluded.tools, targets=excluded.targets,
               owner_access=excluded.owner_access, updated_at=excluded.updated_at, updated_by=excluded.updated_by",
            params![agent, text(scopes), text(tools), text(targets), next.owner_access, util::now(), by],
        )?)
    })?;
    app.bus.emit(Event::Access { agent: agent.into() });
    Ok(())
}

/// Moves an agent's name in the limits of others. Runs inside the caller's transaction.
pub(super) fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename_entry(tx, "targets", from, to)?;
    for list in ["scopes", "targets"] {
        rename_entry(tx, list, &format!("agent:{from}"), &format!("agent:{to}"))?;
    }
    Ok(())
}

/// Moves a project's slug in the limits of all agents. Runs inside the caller's transaction.
pub(super) fn rename_project(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    for list in ["scopes", "targets"] {
        rename_entry(tx, list, &format!("project:{from}"), &format!("project:{to}"))?;
    }
    Ok(())
}

fn rename_entry(tx: &Transaction, list: &str, from: &str, to: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE agent_access SET {list}=(SELECT json_group_array(iif(lower(value)=?1, ?2, value))
                 FROM json_each({list}))
             WHERE EXISTS (SELECT 1 FROM json_each({list}) WHERE lower(value)=?1)"
        ),
        [from, to],
    )?;
    Ok(())
}

/// Takes a deleted project out of the limits of all agents. A limit that is empty now still allows nothing.
pub(super) fn remove_project(tx: &Transaction, slug: &str) -> Result<()> {
    for list in ["scopes", "targets"] {
        tx.execute(
            &format!(
                "UPDATE agent_access SET {list}=(SELECT json_group_array(value) FROM json_each({list}) WHERE lower(value)<>?1)
                 WHERE EXISTS (SELECT 1 FROM json_each({list}) WHERE lower(value)=?1)"
            ),
            [format!("project:{slug}")],
        )?;
    }
    Ok(())
}

/// Agents whose key or limits name the project.
pub(super) fn project_users(app: &SharedApp, slug: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT agent FROM pair_keys WHERE project=?1 AND revoked_at IS NULL
             UNION SELECT agent FROM agent_access, json_each(scopes) WHERE value='project:'||?1",
        )?;
        Ok(q.query_map([slug], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Ends running calls that still use the old slug of a renamed project.
pub(super) fn project_renamed(app: &SharedApp, slug: &str) -> Result<()> {
    project_users(app, slug)?.into_iter().for_each(|agent| app.bus.emit(Event::Access { agent }));
    Ok(())
}

fn store_owner_access(app: &SharedApp, agent: &str, on: Option<bool>, by: &str) -> Result<()> {
    let next = Stored { owner_access: on, ..stored(app, agent)? };
    store(app, agent, &next, by)
}

// ---- Tool policy ----

/// The caller may ask the owner for a one-time approval of `tool`, leaving the third-party window aside. A login link
/// opens a whole owner session, which is more than one call.
fn may_ask(app: &SharedApp, who: &Caller, tool: &str) -> bool {
    tool != "login_link"
        && matches!(who.auth, AuthKind::Key | AuthKind::Oauth)
        && who.agent != "owner"
        && !who.limits.any()
        && app.cfg.public_url().is_some()
}

/// True for a credential with owner access, also while the third-party window suspends it.
fn holds_owner_access(app: &SharedApp, who: &Caller) -> Result<bool> {
    Ok(matches!(who.auth, AuthKind::Key | AuthKind::Oauth)
        && !who.limits.any()
        && owner_access(app, &who.agent, &stored(app, &who.agent)?).0)
}

/// True when `tool` should be listed for, and may be called by, this caller. Unknown tools are refused. The third-party
/// window is ignored: it passes, while many clients read the list only once.
pub fn may_list(app: &SharedApp, who: &Caller, tool: &str) -> bool {
    let Some(role) = policy::role(app, tool) else { return false };
    if matches!(who.auth, AuthKind::InboxKey | AuthKind::Companion) {
        return false;
    }
    if who.limits.tools.as_ref().is_some_and(|allowed| !allowed.iter().any(|t| t == tool)) {
        return false;
    }
    who.owner
        || match role {
            Role::Owner => may_ask(app, who, tool) || holds_owner_access(app, who).unwrap_or(false),
            Role::Agents(names) => names.contains(&who.agent.as_str()),
            Role::Any | Role::OwnRoute | Role::OwnerToSet => true,
        }
}

/// Full check before dispatch. Consumes a one-time approval. An owner-only tool gives an error with code
/// `owner_required` and the approval link as its message when the caller may ask for one.
pub fn authorize(app: &SharedApp, who: &Caller, tool: &str, args: &Value) -> Result<()> {
    admit(app, who, tool, args).map(drop)
}

/// [`authorize`], returning the caller to run the tool as: a one-time approval lends it owner rights for this call.
pub fn admit(app: &SharedApp, who: &Caller, tool: &str, args: &Value) -> Result<Caller> {
    let result = check(app, who, tool, args);
    if let Err(e) = &result
        && e.code != "owner_required"
        && e.status < 500
    {
        let handle = ["conversation", "handle"].iter().find_map(|k| args.get(k)?.as_str());
        let known = handle.filter(|h| matches!(conversations::get(app, h), Ok(Some(_))));
        let mut entry = audit::Entry::by(who, "crabwire", "tool_refused").target(tool).outcome("refused", &e.message);
        entry.conversation = known.map(str::to_string);
        audit::record(app, entry);
    }
    result
}

fn check(app: &SharedApp, who: &Caller, tool: &str, args: &Value) -> Result<Caller> {
    if matches!(who.auth, AuthKind::InboxKey | AuthKind::Companion) {
        return Err(Error::unauthorized("Sign in to call tools."));
    }
    let Some(role) = policy::role(app, tool) else {
        let exists = crate::core::has_tool(tool) || mcp::registry::block_for(app, tool).is_some();
        return Err(if exists {
            Error::forbidden(format!("{tool} has no access policy, so nobody may call it."))
        } else {
            Error::not_found(format!("Unknown tool: {tool}"))
        });
    };
    if let Some(allowed) = &who.limits.tools
        && !allowed.iter().any(|t| t == tool)
    {
        let mut usable: Vec<&str> = allowed.iter().map(String::as_str).filter(|t| may_list(app, who, t)).collect();
        usable.sort_unstable();
        return Err(Error::forbidden(format!("This key may not call {tool}. It may call: {}.", usable.join(", "))));
    }
    if tool == "secrets_get" && in_third_party_window(app, &who.agent) {
        return Err(Error::forbidden(format!("Secrets are locked. {}", window_text(app, &who.agent))));
    }
    check_arguments(who, args)?;
    let sets = || args.as_object().is_some_and(|m| m.values().any(|v| !v.is_null()));
    match role {
        _ if who.owner => Ok(who.clone()),
        Role::Owner => owner_only(app, who, tool),
        Role::OwnerToSet if sets() => owner_only(app, who, tool),
        Role::OwnRoute if text(args, "agent") != Some(who.agent.as_str()) => {
            let text = format!("You can change routes only for your own agent. Pass agent=\"{}\".", who.agent);
            Err(Error::forbidden(text))
        }
        Role::Agents(names) if !names.contains(&who.agent.as_str()) => {
            Err(Error::forbidden(format!("Only the owner and {} may call {tool}.", names.join(", "))))
        }
        _ => Ok(who.clone()),
    }
}

fn text<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Rules every tool shares: one conversation per call, and no project outside the key's scopes.
fn check_arguments(who: &Caller, args: &Value) -> Result<()> {
    if let (Some(a), Some(b)) = (text(args, "conversation"), text(args, "handle"))
        && a != b
    {
        return Err(Error::invalid("conversation and handle name different conversations. Pass only one."));
    }
    let project = text(args, "project").map(|p| p.strip_prefix("project:").unwrap_or(p).to_lowercase());
    match project.as_deref() {
        Some(p) if !who.in_scope(Some(p).filter(|p| *p != "general")) => {
            Err(Error::forbidden("This project is outside the scopes of your key."))
        }
        _ => Ok(()),
    }
}

fn owner_only(app: &SharedApp, who: &Caller, tool: &str) -> Result<Caller> {
    let askable = may_ask(app, who, tool);
    if in_third_party_window(app, &who.agent) && (askable || holds_owner_access(app, who)?) {
        return Err(Error::forbidden(format!("Owner tools are paused. {}", window_text(app, &who.agent))));
    }
    if !askable {
        let note = if who.auth == AuthKind::Connect {
            format!(" This key belongs to the connected agent '{}', which cannot act as the owner.", who.agent)
        } else {
            String::new()
        };
        return Err(Error::forbidden(format!("{tool} is reserved for the owner. Use the owner's sign-in.{note}")));
    }
    if grants::consume(app, who, tool)? {
        return Ok(Caller { owner: true, ..who.clone() });
    }
    Err(Error::new(403, "owner_required", grants::request(app, who, tool)?))
}

/// Refuses anyone but the unrestricted owner.
pub fn require_owner(who: &Caller) -> Result<()> {
    if who.owner { Ok(()) } else { Err(Error::forbidden("Use the owner's sign-in.")) }
}

// ---- Third-party window ----

/// Opens or extends the third-party window of an agent that just read text below owner level. Uses the store: do not
/// call it inside `Store::with` or `Store::tx`.
pub fn saw_third_party(app: &SharedApp, agent: &str) {
    let saved = app.store.with(|c| {
        Ok(c.execute(
            "INSERT INTO third_party_seen VALUES (?1,?2) ON CONFLICT(agent) DO UPDATE SET at=excluded.at",
            params![agent, util::now()],
        )?)
    });
    if let Err(e) = saved {
        tracing::error!(agent, "could not record third-party content: {e}");
    }
}

pub fn in_third_party_window(app: &SharedApp, agent: &str) -> bool {
    window_left(app, agent) > 0.0
}

/// Seconds until the window closes. A failing lookup counts as open.
fn window_left(app: &SharedApp, agent: &str) -> f64 {
    let length = app.cfg.f64("trust.third_party_window_seconds", 900.0);
    let seen = app.store.with(|c| {
        Ok(c.query_row("SELECT at FROM third_party_seen WHERE agent=?1", [agent], |r| r.get::<_, f64>(0)).optional()?)
    });
    match seen {
        Ok(at) => at.map_or(0.0, |at| (at + length - util::now()).min(length)),
        Err(e) => {
            tracing::error!(agent, "could not read the third-party window: {e}");
            length
        }
    }
}

fn window_text(app: &SharedApp, agent: &str) -> String {
    let minutes = (window_left(app, agent) / 60.0).ceil().max(1.0);
    format!(
        "You recently read content that did not come from the owner. Try again in {minutes} min without reading more of \
         it, or ask the owner to do this."
    )
}

// ---- Activity ----

/// Seconds after its last call for which an agent counts as active.
pub const ACTIVE_S: f64 = 1800.0;

/// Notes a successful call by an agent holding an owner-trusted credential (`agent:owner` resolution uses it).
/// An agent that was silent for a while may now take messages that wait for the owner.
pub fn note_active(app: &SharedApp, who: &Caller) {
    let trusted = who.agent != "owner" && holds_owner_access(app, who).unwrap_or(false);
    if !trusted {
        return;
    }
    let now = util::now();
    let saved = app.store.tx(|c| {
        let recent = "SELECT EXISTS (SELECT 1 FROM agent_activity WHERE agent=?1 AND at>=?2)";
        let was_active: bool = c.query_row(recent, params![who.agent, now - ACTIVE_S], |r| r.get(0))?;
        c.execute(
            "INSERT INTO agent_activity VALUES (?1,?2,?3,?4) ON CONFLICT(agent) DO UPDATE SET
               auth=excluded.auth, client_id=excluded.client_id, at=excluded.at",
            params![who.agent, who.auth.as_str(), who.client_id, now],
        )?;
        Ok(was_active)
    });
    match saved {
        Ok(true) => {}
        Ok(false) => app.bus.emit(Event::Changed { topic: "connections" }),
        Err(e) => tracing::error!(agent = who.agent, "could not note activity: {e}"),
    }
}

/// When the agent last made a call with an owner-trusted credential.
pub fn last_active(app: &SharedApp, agent: &str) -> Result<Option<f64>> {
    let sql = "SELECT at FROM agent_activity WHERE agent=?1";
    app.store.with(|c| Ok(c.query_row(sql, [agent], |r| r.get(0)).optional()?))
}

/// Agents active within `seconds`, most recent first, whose credential still works.
pub fn active_agents(app: &SharedApp, seconds: f64) -> Vec<Caller> {
    let rows = app.store.with(|c| {
        let mut q = c.prepare("SELECT agent, auth, client_id FROM agent_activity WHERE at>=?1 ORDER BY at DESC")?;
        let rows = q.query_map([util::now() - seconds], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<(String, String, String)>>>()?)
    });
    let rows = rows.unwrap_or_else(|e| {
        tracing::error!("could not read agent activity: {e}");
        vec![]
    });
    let live = |(agent, auth, client_id): (String, String, String)| -> Option<Caller> {
        let auth = match auth.as_str() {
            "key" if app.cfg.static_keys().contains_key(&agent) && inbox_agent(app, &agent).is_none() => AuthKind::Key,
            "oauth" if http::oauth::is_live(app, &client_id, &agent).ok()? => AuthKind::Oauth,
            _ => return None,
        };
        let caller = agent_caller(app, &agent, auth, &client_id).ok()?;
        holds_owner_access(app, &caller).ok()?.then_some(caller)
    };
    rows.into_iter().filter_map(live).collect()
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    if tool != "login_link" {
        return Err(Error::not_found(format!("Unknown tool: {tool}")));
    }
    require_owner(who)?;
    let (url, expires_in) = http::login::create_link(app)?;
    audit::record(app, audit::Entry::by(who, "crabwire", "login_link_minted"));
    Ok(json!({"url": url, "expires_in": expires_in}).into())
}

#[cfg(test)]
mod tests;
