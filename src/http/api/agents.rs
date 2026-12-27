//! Agents, their settings and access policy (section 6).

use super::{Answer, Body, Failure, Params, local_url, present, registrant, routing};
use crate::{
    Result,
    app::SharedApp,
    blocks::{claude_routine, grok_routine, routines},
    core::{access, agents, audit, connect, guide, memory, pairing, routes as table, targets, visibility, wakes},
    http::{login::Owner, oauth},
    types::Target,
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, patch, post, put},
};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

type App = State<SharedApp>;

const PLUGINS_URL: &str = "https://chatgpt.com/plugins";

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/agents", get(list))
        .route("/api/agents/detail", get(detail))
        .route("/api/agents/setup", get(setup))
        .route("/api/agents/memory", patch(memory_level))
        .route("/api/agents/{agent}", get(by_name))
        .route("/api/agents/{agent}/rename", post(rename))
        .route("/api/agents/{agent}/remove", post(remove))
        .route("/api/agents/{agent}/fire-caps", put(fire_caps))
        .route("/api/agents/{agent}/access", get(policy).put(set_policy))
        .route("/api/routines/{name}/remove", post(remove_routine))
        .route("/api/routines/{name}/primary", post(make_primary))
        .route("/api/grok-routines/{name}/remove", post(remove_grok))
        .route("/api/grok-routines/{name}/webhook", post(grok_webhook))
}

// ---- Rows ----

/// Everything `GET /agents` lists except open registrations.
struct Rows {
    routines: Vec<Value>,
    keys: Vec<Value>,
    clients: Vec<Value>,
    captains: Vec<Value>,
    dots: Vec<Value>,
}

impl Rows {
    async fn load(app: &SharedApp) -> Result<Self> {
        let mut routines = claude_routine::console_rows(app)?;
        routines.extend(grok_routine::console_rows(app)?);
        for row in &mut routines {
            name_registrant(app, row)?;
        }
        let aliases = targets::aliases(app)?;
        let listed = routing::listed(app).await?.0;
        let routes = table::list(app)?;
        let of_kind = |kind: &str| -> Result<Vec<Value>> {
            listed.iter().filter(|t| t.kind == kind).map(|t| target_row(app, t, &aliases, &routes)).collect()
        };
        Ok(Self {
            captains: of_kind("captain")?,
            dots: of_kind("dot")?,
            keys: keys(app, &aliases)?,
            clients: clients(app)?,
            routines,
        })
    }
}

/// `registrant` of a row that has only the stored name.
fn name_registrant(app: &SharedApp, row: &mut Value) -> Result<()> {
    row["registrant"] = row["created_by"].as_str().map(|by| registrant(app, by)).transpose()?.unwrap_or_default();
    Ok(())
}

fn aliases_of(aliases: &[Value], address: &str) -> Vec<Value> {
    aliases.iter().filter(|a| a["target"] == address).map(|a| a["alias"].clone()).collect()
}

fn keys(app: &SharedApp, aliases: &[Value]) -> Result<Vec<Value>> {
    let row = |k: pairing::KeyRecord| {
        let agent = &k.key.agent;
        let limits = access::describe(app, agent).unwrap_or_default();
        Ok(json!({
            "id": k.key.id, "agent": agent, "project": k.key.project, "client": k.key.client,
            "created_by": k.created_by, "created_at": util::iso(k.created_at),
            "last_used_at": k.last_used_at.map(util::iso), "registrant": registrant(app, &k.created_by)?,
            "aliases": aliases_of(aliases, &format!("agent:{agent}")),
            "access": {"scopes": limits["scopes"], "tools": limits["tools"], "targets": limits["targets"]},
        }))
    };
    pairing::keys(app, false)?.into_iter().map(row).collect()
}

/// Apps that signed in through the browser and can still call.
fn clients(app: &SharedApp) -> Result<Vec<Value>> {
    let mut rows = vec![];
    for client in oauth::clients(app)? {
        let Some(agent) = client["agent"].as_str() else { continue };
        // Both are times in the same format, so the later one is the greater text.
        let active = access::last_active(app, agent)?.map(util::iso);
        let seen = active.max(client["last_used_at"].as_str().map(str::to_string));
        rows.push(json!({
            "agent": agent, "client": client["client_name"], "created_at": client["created_at"], "last_used_at": seen,
        }));
    }
    Ok(rows)
}

/// Row of a Captain or Dot.
fn target_row(app: &SharedApp, t: &Target, aliases: &[Value], routes: &[Value]) -> Result<Value> {
    let extra = |key: &str| t.extra.get(key).cloned().unwrap_or_default();
    let mut projects: BTreeSet<&str> = t.project.as_deref().into_iter().collect();
    projects.extend(extra_list(t, "projects"));
    let to_it = routes.iter().filter(|r| routing::target_of(r).2 == t.address);
    projects.extend(to_it.filter_map(|r| r["project"].as_str()));
    let names = visibility::target_names(t, None);
    let mut row = json!({
        "id": t.id, "name": t.name, "kind": t.kind, "block": t.block, "address": t.address, "slugs": t.slugs,
        "level": t.level, "project": t.project, "created_at": extra("created_at"), "created_by": extra("created_by"),
        "projects": projects, "source": extra("source"), "last_seen_at": extra("last_seen_at"),
        "online": online(app, &t.block) && t.extra.get("online") != Some(&false.into()),
        "visibility": visibility::rule(app, &names)?, "aliases": aliases_of(aliases, &t.address),
    });
    if let Some(name) = names.first() {
        row["visibility_resource"] = name.as_str().into();
    }
    if let Some(url) = local_url(app, t.avatar_url.as_deref()).or(t.avatar_url.clone()) {
        row["avatar_url"] = url.into();
    }
    name_registrant(app, &mut row)?;
    Ok(row)
}

fn extra_list<'a>(t: &'a Target, key: &str) -> impl Iterator<Item = &'a str> {
    t.extra.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

/// False when the block is missing or reports that it has no connection.
pub(super) fn online(app: &SharedApp, block: &str) -> bool {
    app.block(block).is_ok_and(|b| {
        let health = b.health(app, true);
        health["online"] != false && health["configured"] != false
    })
}

async fn list(State(app): App) -> Answer {
    let rows = Rows::load(&app).await?;
    let mut pending = claude_routine::console_pending(&app)?;
    for row in &mut pending {
        name_registrant(&app, row)?;
    }
    let names: Vec<String> = app.cfg.static_keys().into_keys().collect();
    Ok(Json(json!({
        "routines": rows.routines, "keys": rows.keys, "clients": rows.clients, "pending_claims": pending, "captains": rows.captains,
        "dots": rows.dots, "static_keys": names,
    })))
}

// ---- One agent ----

const KINDS: [&str; 5] = ["routine", "captain", "dot", "key", "mailbox"];

fn invalid_agent() -> Failure {
    Failure::new(400, "invalid_agent")
}

/// `kind` when it was given; it must be a known one.
fn kind_of(params: &Params) -> Result<Option<&'static str>, Failure> {
    let given = params.text("kind");
    given.map(|k| KINDS.into_iter().find(|known| *known == k).ok_or_else(invalid_agent)).transpose()
}

fn checked_id(id: &str) -> Result<&str, Failure> {
    if id.trim().is_empty() || id.chars().count() > 200 { Err(invalid_agent()) } else { Ok(id) }
}

async fn detail(State(app): App, params: Params) -> Answer {
    let kind = kind_of(&params)?.ok_or_else(invalid_agent)?;
    let id = checked_id(params.text("id").unwrap_or_default())?;
    show(&app, id, Some(kind), params.text("block"), false).await
}

async fn by_name(State(app): App, Path(agent): Path<String>, params: Params) -> Answer {
    show(&app, checked_id(&agent)?, kind_of(&params)?, params.text("block"), true).await
}

/// Finds the row for an id, or `loose`ly also by name, routine id or slug.
async fn show(app: &SharedApp, id: &str, kind: Option<&str>, block: Option<&str>, loose: bool) -> Answer {
    let rows = Rows::load(app).await?;
    let wanted = |k: &str| kind.is_none_or(|w| w == k);
    let placed = [("routine", "name", &rows.routines), ("captain", "id", &rows.captains), ("dot", "id", &rows.dots)];
    let find = |fits: &dyn Fn(&Value, &str) -> bool| -> Vec<(&'static str, Value)> {
        let lists = placed.iter().filter(|(k, ..)| wanted(k));
        let hits = lists.flat_map(|(k, key, rows)| rows.iter().filter(|r| fits(r, key)).map(|r| (*k, r.clone())));
        hits.filter(|(_, r)| block.is_none_or(|b| r["block"] == b)).collect()
    };
    let mut found = find(&|r, key| r[key] == id);
    if found.is_empty() && loose {
        let slug = json!(id.to_lowercase());
        found = find(&|r, _| {
            r["name"] == id || r["routine_id"] == id || r["slugs"].as_array().is_some_and(|s| s.contains(&slug))
        });
    }
    if found.len() > 1 {
        return Err(Failure::new(409, "ambiguous_agent"));
    }
    let mut found = found.pop();
    if found.is_none() && wanted("key") && block.is_none() {
        // Newest first; by agent name only when a key was asked for.
        let fits = |k: &&Value| k["id"] == id || kind == Some("key") && k["agent"] == id;
        found = rows.keys.iter().find(fits).map(|k| ("key", k.clone()));
    }
    if found.is_none() && wanted("mailbox") && block.is_none() && agents::is_known(app, id)? {
        let limits = access::describe(app, id).unwrap_or_default();
        let aliases = aliases_of(&targets::aliases(app)?, &format!("agent:{id}"));
        let mut row = json!({
            "agent": id, "name": agents::label(app, id), "address": format!("agent:{id}"), "aliases": aliases,
            "access": {"scopes": limits["scopes"], "tools": limits["tools"], "targets": limits["targets"]},
        });
        let own = rows.clients.iter().filter(|c| c["agent"] == id);
        if let Some(client) = own.max_by_key(|c| c["last_used_at"].as_str().map(str::to_string)) {
            for key in ["client", "created_at", "last_used_at"] {
                row[key] = client[key].clone();
            }
        }
        found = Some(("mailbox", row));
    }
    let (kind, row) = found.ok_or_else(|| Failure::new(404, "agent_not_found"))?;
    Ok(Json(related(app, rows, kind, row).await?))
}

async fn related(app: &SharedApp, rows: Rows, kind: &str, row: Value) -> Result<Value> {
    // Captains and Dots have no mailbox of their own.
    let agent = row["agent"].as_str().map(str::to_string);
    let address = row["address"].as_str().unwrap_or_default().to_string();
    let same = |r: &Value| agent.is_some() && r["agent"].as_str() == agent.as_deref();
    let mut routes = routing::route_rows(app).await?;
    routes.retain(|r| {
        let to = r["target"]["id"].as_str().unwrap_or_default();
        let to_mailbox = r["destination"] == "agent" && Some(to) == agent.as_deref();
        same(r) || to_mailbox || (!address.is_empty() && routing::shown_address(r) == address)
    });
    let level = match &agent {
        Some(agent) => memory::level(app, &access::owner_session("console"), Some(agent), None, None)?,
        None => json!({"recall": "proactive", "save": "proactive"}),
    };
    let mut own: Vec<Value> = rows.routines.into_iter().filter(|r| same(r)).collect();
    for row in &mut own {
        let found = routines::find(app, row["name"].as_str().unwrap_or_default(), row["block"].as_str());
        if let Ok(routine) = found {
            row["fire_caps"] = wakes::caps_status(app, &routine)?;
        }
    }
    let mut out = json!({
        "kind": kind, "agent": row, "routines": own,
        "keys": rows.keys.into_iter().filter(|r| same(r)).collect::<Vec<_>>(),
        "memory": {"recall": level["recall"], "save": level["save"]},
        "routes": routes, "audit": history(app, agent.as_deref(), &address)?,
    });
    if kind == "routine" {
        let row = &out["agent"];
        let routine = routines::find(app, row["name"].as_str().unwrap_or_default(), row["block"].as_str());
        if let Ok(routine) = routine {
            out["fire_caps"] = wakes::caps_status(app, &routine)?;
        }
    }
    Ok(out)
}

/// The last 200 audit rows by the agent or about it.
fn history(app: &SharedApp, agent: Option<&str>, address: &str) -> Result<Vec<Value>> {
    let list = |f: audit::Filter| audit::list(app, &audit::Filter { limit: 200, ..f });
    let mut rows = vec![];
    if let Some(agent) = agent {
        rows.extend(list(audit::Filter { source: Some(agent.into()), ..Default::default() })?);
    }
    let own = agent.map(|a| format!("agent:{a}"));
    for name in agent.into_iter().chain(own.as_deref()).chain([address]).filter(|n| !n.is_empty()) {
        let about = list(audit::Filter { text: Some(name.into()), ..Default::default() })?;
        rows.extend(about.into_iter().filter(|r| r["target"] == name));
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r["id"].as_i64()));
    rows.dedup_by_key(|r| r["id"].as_i64());
    rows.truncate(200);
    Ok(rows)
}

// ---- Set-up texts ----

async fn setup(State(app): App) -> Answer {
    let base = app.cfg.public_url();
    let host = |url: &str| url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string));
    let local = |url: &String| matches!(host(url).as_deref(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let public = base.clone().filter(|b| !local(b));
    let mcp_url = format!("{}/mcp", base.as_deref().unwrap_or("<public_url>"));
    let guides = guide::setup_guides(&app).into_iter();
    let prompts: Map<String, Value> =
        guides.map(|(name, _, text)| (name.trim_start_matches("setup-").to_string(), text.into())).collect();
    let any = format!(
        "Connect yourself to crabwire, the relay between my agents. Add {mcp_url} to your MCP servers (streamable \
         HTTP) and sign in with OAuth. If you cannot sign in, ask me for a pairing code and exchange it with \
         POST {}/connect. Then call connect with what=\"mcp-client\", do the steps it returns, and finish with \
         setup_test. Then listen to crabwire and answer what arrives: through its MCP events, else through a webhook that \
         starts you (connect with what=\"wake\"), else by calling wait.",
        mcp_url.trim_end_matches("/mcp"),
    );
    Ok(Json(json!({
        "public_origin": public, "docs_version": guide::docs_version(), "prompts": prompts,
        "local_drivers": connect::local_drivers(),
        "chatgpt": {
            "connector_url": public.as_ref().map(|_| &mcp_url), "plugins_url": PLUGINS_URL,
            "instruction": "Turn on developer mode in the settings of ChatGPT, create a connector with this address \
                            and OAuth, then sign in as the owner.",
        },
        "any": {"prompt": any},
        "coding_agents": connect::coding_agents(&mcp_url),
    })))
}

// ---- Settings ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
}

async fn rename(State(app): App, owner: Owner, Path(agent): Path<String>, Body(r): Body<Rename>) -> Answer {
    if r.name.chars().count() > 100 {
        return Err(Failure::invalid());
    }
    let done = pairing::call(&app, &owner.caller(), "agent_rename", json!({"old": agent, "new": r.name})).await;
    Ok(Json(done.map_err(Failure::refused("agent_not_renamed"))?.structured))
}

async fn remove(State(app): App, owner: Owner, Path(agent): Path<String>) -> Answer {
    pairing::remove(&app, &owner.caller(), &agent)?;
    Ok(Json(json!({"agent": agent, "removed": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Level {
    agent: String,
    #[serde(default, deserialize_with = "present")]
    recall: Option<String>,
    #[serde(default, deserialize_with = "present")]
    save: Option<String>,
}

async fn memory_level(State(app): App, owner: Owner, Body(l): Body<Level>) -> Answer {
    if !agents::valid_name(&l.agent) {
        return Err(Failure::invalid());
    }
    Ok(Json(memory::level(&app, &owner.caller(), Some(&l.agent), l.recall.as_deref(), l.save.as_deref())?))
}

/// A field that must be there but can be null.
fn nullable<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Option::deserialize(d)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FireCaps {
    #[serde(deserialize_with = "nullable")]
    burst_count: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    daily: Option<u64>,
}

async fn fire_caps(
    State(app): App,
    owner: Owner,
    Path(name): Path<String>,
    params: Params,
    Body(caps): Body<FireCaps>,
) -> Answer {
    let routine = routines::find(&app, &name, params.text("block"))?;
    let status = wakes::set_caps(&app, &routine, caps.burst_count, caps.daily)?;
    let show = |n: Option<u64>| n.map_or("none".into(), |n| n.to_string());
    let entry = audit::Entry::by(&owner.caller(), &routine.block, "fire_caps_set").target(routine.address());
    let detail = format!("burst {}, daily {}", show(caps.burst_count), show(caps.daily));
    audit::record(&app, entry.outcome("ok", detail));
    Ok(Json(status))
}

async fn remove_routine(State(app): App, owner: Owner, Path(name): Path<String>, params: Params) -> Answer {
    let done = claude_routine::console_remove(&app, &owner.caller(), &name, params.text("block"));
    routine_done(done)
}

async fn make_primary(State(app): App, owner: Owner, Path(name): Path<String>, params: Params) -> Answer {
    let done = claude_routine::console_primary(&app, &owner.caller(), &name, params.text("block"));
    routine_done(done)
}

async fn remove_grok(State(app): App, owner: Owner, Path(name): Path<String>, params: Params) -> Answer {
    routine_done(grok_routine::console_remove(&app, &owner.caller(), &name, params.text("block")))
}

async fn grok_webhook(State(app): App, owner: Owner, Path(name): Path<String>, params: Params) -> Answer {
    let mut made = grok_routine::console_webhook(&app, &owner.caller(), &name, params.text("block"))?;
    made["link"] = json!(local_url(&app, made["link"].as_str()));
    Ok(Json(made))
}

fn routine_done(done: Result<Value>) -> Answer {
    done.map(Json).map_err(|e| {
        let why = (e.status == 400).then(|| e.message.clone());
        Failure { detail: why, ..e.into() }
    })
}

// ---- Access policy ----

fn access_failure(e: crate::Error) -> Failure {
    let field = matches!(e.code, "invalid_access" | "access_from_config").then(|| e.message.clone());
    Failure { detail: field, ..e.into() }
}

async fn policy(State(app): App, Path(agent): Path<String>) -> Answer {
    Ok(Json(access::describe(&app, &agent).map_err(access_failure)?))
}

type List = Option<Vec<String>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default, deserialize_with = "present")]
    scopes: Option<List>,
    #[serde(default, deserialize_with = "present")]
    tools: Option<List>,
    #[serde(default, deserialize_with = "present")]
    targets: Option<List>,
    #[serde(default, deserialize_with = "present")]
    owner_access: Option<bool>,
}

async fn set_policy(State(app): App, owner: Owner, Path(agent): Path<String>, Body(p): Body<Policy>) -> Answer {
    let mut patch = Map::new();
    for (name, list) in [("scopes", p.scopes), ("tools", p.tools), ("targets", p.targets)] {
        patch.extend(list.map(|l| (name.to_string(), json!(l))));
    }
    patch.extend(p.owner_access.map(|on| ("owner_access".to_string(), on.into())));
    Ok(Json(access::change(&app, &owner.caller(), &agent, &patch).map_err(access_failure)?))
}
