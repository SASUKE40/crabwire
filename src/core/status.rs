//! Instance status: `/healthz` and `switchboard_status`. Also what an instance remembers about its own last run.

use super::{
    agents,
    audit::{self, Entry},
    claims, messaging, notices, pairing, targets, wakes,
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Block,
    companion_server,
    config::{self, discover},
    http::oauth,
    seal::Sealer,
    store::Store,
    types::*,
    util,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["switchboard_status"];

/// `kv` namespace for facts about this instance.
const NS: &str = "instance";
const SEAL_CHECK: &str = "seal-check";
/// How long an earlier address stays valid beyond the life of a refresh token.
const ADDRESS_MARGIN_S: f64 = 7.0 * 86_400.0;

pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Release label (`SWB_RELEASE`), else the package version.
pub fn version(app: &SharedApp) -> String {
    app.cfg.env("SWB_RELEASE").unwrap_or(PACKAGE_VERSION).trim().to_string()
}

// --- start-up checks

/// The original program's database in a data directory. It is never opened, changed or imported.
pub fn original_database(dir: &Path) -> Option<PathBuf> {
    ["swb.db", "switchboard.db"].map(|n| dir.join(n)).into_iter().find(|p| p.exists())
}

/// Checks a database that was just opened: its version, and whether its secrets belong to this key file.
pub fn opened(store: &Store, sealer: &Sealer, dir: &Path) -> Result<()> {
    if let Some(path) = original_database(dir) {
        tracing::warn!("{} is from the original SwB. It stays as it is, and its data is not imported.", path.display());
    }
    let major = |v: &str| v.split('.').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    if let Some(last) = store.kv_get(NS, "version")?
        && major(&last) > major(PACKAGE_VERSION)
    {
        let message = format!("The database was written by version {last}. Install that version or a newer one.");
        return Err(Error::conflict(message));
    }
    store.kv_set(NS, "version", PACKAGE_VERSION)?;
    if store.kv_get(NS, SEAL_CHECK)?.is_none() {
        store.kv_set(NS, SEAL_CHECK, &util::b64(sealer.seal(SEAL_CHECK, b"ok")))?;
    }
    Ok(())
}

fn seal_matches(app: &SharedApp) -> Result<bool> {
    let Some(sealed) = app.store.kv_get(NS, SEAL_CHECK)? else { return Ok(true) };
    Ok(util::b64_decode(&sealed).is_some_and(|s| app.sealer.open(SEAL_CHECK, &s).is_ok()))
}

// --- public address history

/// An address this instance had, and when it stopped using it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Earlier {
    url: String,
    until: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AddressChange {
    previous_url: String,
    current_url: String,
    at: f64,
    oauth_clients: Vec<String>,
    webhooks: Vec<String>,
    routines: Vec<String>,
    companions: Vec<String>,
}

fn read<T: serde::de::DeserializeOwned>(app: &SharedApp, key: &str) -> Result<Option<T>> {
    Ok(app.store.kv_get(NS, key)?.and_then(|text| serde_json::from_str(&text).ok()))
}

fn write(app: &SharedApp, key: &str, value: &impl Serialize) -> Result<()> {
    app.store.kv_set(NS, key, &serde_json::to_string(value)?)
}

fn oldest_address(app: &SharedApp) -> f64 {
    util::now() - app.cfg.f64("auth.refresh_token_ttl", 2_592_000.0) - ADDRESS_MARGIN_S
}

/// Earlier primary public URLs that tokens may still be bound to, newest first.
pub fn earlier_addresses(app: &SharedApp) -> Result<Vec<String>> {
    let oldest = oldest_address(app);
    let list: Vec<Earlier> = read(app, "addresses")?.unwrap_or_default();
    Ok(list.into_iter().filter(|e| e.until > oldest).map(|e| e.url).collect())
}

/// Compares the public URL with the one of the last run. Returns true when it changed; call [`note_affected`] then.
pub fn record_address(app: &SharedApp) -> Result<bool> {
    let Some(current) = app.cfg.public_url() else { return Ok(false) };
    let last = app.store.kv_get(NS, "public_url")?;
    if last.as_ref() == Some(&current) {
        return Ok(false);
    }
    app.store.kv_set(NS, "public_url", &current)?;
    let Some(previous) = last else { return Ok(false) };
    let (now, oldest) = (util::now(), oldest_address(app));
    let mut history: Vec<Earlier> = read(app, "addresses")?.unwrap_or_default();
    history.retain(|e| e.until > oldest && e.url != previous && e.url != current);
    history.insert(0, Earlier { url: previous.clone(), until: now });
    write(app, "addresses", &history)?;
    let change = AddressChange { previous_url: previous.clone(), current_url: current, at: now, ..Default::default() };
    write(app, "address-change", &change)?;
    let entry = Entry::by(&Caller::system("server"), "instance", "public_url_changed").target(change.current_url);
    audit::record(app, entry.outcome("ok", format!("was {previous}")));
    Ok(true)
}

/// Lists whoever still uses the old address.
pub async fn note_affected(app: &SharedApp) -> Result<()> {
    let webhooks = inbound_webhooks(app).await;
    let routines = targets::all(app, false).await.map(|(rows, _)| rows).unwrap_or_default();
    let Some(mut change) = read::<AddressChange>(app, "address-change")? else { return Ok(()) };
    change.oauth_clients = client_agents(app)?.into_iter().collect();
    change.webhooks = webhooks;
    change.routines = routines.into_iter().filter(|t| t.kind == "routine").map(|t| t.name).collect();
    change.companions = companion_server::devices(app)?.into_iter().map(|d| d.name).collect();
    write(app, "address-change", &change)
}

/// Names of hooks whose senders were given a URL of this instance.
async fn inbound_webhooks(app: &SharedApp) -> Vec<String> {
    const LIST: &str = "webhook_list";
    let mut out = vec![];
    for block in app.blocks().values().filter(|b| b.manifest().tools.iter().any(|t| t == LIST)) {
        let Ok(found) = block.call_tool(app, &Caller::system("server"), LIST, json!({})).await else { continue };
        for hook in found.structured.get("webhooks").and_then(Value::as_array).into_iter().flatten() {
            let text = |key: &str| hook.get(key).and_then(Value::as_str);
            if text("direction") != Some("out") && text("revoked_at").is_none() {
                out.extend(text("name").map(str::to_string));
            }
        }
    }
    out
}

fn address_change(app: &SharedApp) -> Result<Option<Value>> {
    let current = app.cfg.public_url();
    let change = read::<AddressChange>(app, "address-change")?
        .filter(|c| c.at > oldest_address(app) && Some(&c.current_url) == current.as_ref());
    let Some(change) = change else { return Ok(None) };
    let live = client_agents(app)?;
    let clients: Vec<_> = change.oauth_clients.into_iter().filter(|c| live.contains(c)).collect();
    Ok(Some(json!({
        "previous_url": change.previous_url, "current_url": change.current_url, "oauth_clients": clients,
        "webhooks": change.webhooks, "routines": change.routines, "companions": change.companions,
    })))
}

fn client_agents(app: &SharedApp) -> Result<BTreeSet<String>> {
    Ok(oauth::clients(app)?.iter().filter_map(|c| c.get("agent")?.as_str().map(str::to_string)).collect())
}

// --- status

/// Full status; members for the owner only are left out unless `owner`.
pub fn full(app: &SharedApp, owner: bool) -> Result<Value> {
    let totals = messaging::totals(app)?;
    let blocks = Blocks::collect(app, owner);
    let mut problems = instance_problems(app, &totals)?;
    problems.extend(blocks.problems);
    let degraded = !problems.is_empty() || !notices::open(app)?.is_empty();
    if owner {
        problems.extend(notices::open(app)?.iter().filter_map(|n| n["text"].as_str().map(str::to_string)));
    }

    let mut out = Map::new();
    let mut put = |key: &str, value: Value| out.insert(key.into(), value);
    put("status", if degraded { "degraded" } else { "ok" }.into());
    put("problems", problems.into());
    if owner {
        put("owner_delivery", json!({"pending": totals.owner_pending}));
        put("stuck_handles", totals.stuck.into());
    }
    put("next_steps", blocks.next_steps.into());
    if let Some(change) = address_change(app)?.filter(|_| owner) {
        put("address_change", change);
    }
    put("mcp_enabled", mcp_enabled(app).into());
    put("oauth", app.cfg.public_url().is_some().into());
    put("blocks", blocks.rows.into());
    put("block_setup", block_setup(app));
    put("origins", json!(blocks.origins));
    put("destinations", blocks.destinations.into());
    let keys = if owner { app.cfg.static_keys().into_keys().collect() } else { vec![] };
    put("static_keys", keys.into());
    put("mirror", (app.cfg.bool("memory.mirror", true) && app.cfg.str("memory.mirror_dir").is_some()).into());
    put("turn_cap", json!({"per_conversation": app.cfg.u64("turn_cap", 200), "paused": totals.paused}));
    if owner {
        put("fire_caps", wakes::fire_caps(app)?);
    }
    put("version", version(app).into());
    Ok(out.into())
}

fn mcp_enabled(app: &SharedApp) -> bool {
    app.blocks().values().any(|b| b.cfg().kind == "mcp")
}

fn instance_problems(app: &SharedApp, totals: &messaging::Totals) -> Result<Vec<String>> {
    let mut out = app.cfg.problems.clone();
    let cfg = &app.cfg;
    if cfg.public_url().is_none() {
        out.push("No public address is set. Set public_url so that apps can sign in.".into());
    }
    let owner_limited = cfg.inbox_keys().contains_key("owner")
        || ["key_scopes", "key_tools", "key_targets"].iter().any(|k| cfg.get(&format!("auth.{k}.owner")).is_some());
    let owner_key = cfg.static_keys().contains_key("owner") && !owner_limited;
    let owner_page = ["auth.oidc", "auth.cloudflare_access"].iter().any(|k| cfg.get(k).is_some());
    if !owner_key && !owner_page && cfg.env("SWB_SETUP_CODE").is_none() {
        out.push("The owner has no way to sign in. Set SWB_KEY_OWNER to a long random key.".into());
    }
    if !mcp_enabled(app) {
        out.push("The MCP block is off, so agents cannot connect. Remove enabled: false from it to turn it on.".into());
    }
    if !seal_matches(app)? {
        out.push(
            "The claim-key file does not match the saved credentials. Restore the file or save them again.".into(),
        );
    }
    let counted = |n: u64, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    out.extend(counted(
        totals.owner_pending,
        "message for you waits for an agent that can take it. Set a route for the owner.",
        "messages for you wait for an agent that can take them. Set a route for the owner.",
    ));
    out.extend(counted(
        totals.stuck,
        "message was not picked up in time. See `crabwire routine stuck`.",
        "messages were not picked up in time. See `crabwire routine stuck`.",
    ));
    Ok(out)
}

/// What the enabled blocks report.
#[derive(Default)]
struct Blocks {
    rows: Map<String, Value>,
    destinations: Map<String, Value>,
    origins: BTreeSet<String>,
    problems: Vec<String>,
    next_steps: Vec<String>,
}

impl Blocks {
    fn collect(app: &SharedApp, owner: bool) -> Self {
        let mut out = Self::default();
        let configured: Vec<String> = app.cfg.blocks().into_iter().map(|b| b.name).collect();
        for name in &configured {
            if let Some(block) = app.blocks().get(name) {
                out.add(name, &**block, block.health(app, owner));
            }
        }
        // Blocks that exist without configuration show up once something uses them.
        for (name, block) in app.blocks().iter().filter(|(n, _)| !configured.contains(n)) {
            let health = block.health(app, owner);
            if ["configured", "online"].iter().all(|k| health[k] == true) {
                out.add(name, &**block, health);
            }
        }
        out
    }

    fn add(&mut self, name: &str, block: &dyn Block, health: Value) {
        let Value::Object(mut fields) = health else { return };
        let manifest = block.manifest();
        let online = fields.shift_remove("online").unwrap_or(true.into());
        let next_step = fields.shift_remove("next_step").unwrap_or_default();
        self.next_steps.extend(next_step.as_str().map(str::to_string));
        if let Some(Value::Array(problems)) = fields.shift_remove("problems") {
            self.problems.extend(problems.iter().filter_map(Value::as_str).map(|p| format!("{name}: {p}")));
        }
        // Blocks without a connection of their own have no `state`, and nothing to configure either.
        if fields.get("configured") == Some(&true.into()) && !fields.contains_key("state") {
            fields.shift_remove("configured");
        }
        if manifest.kind != "sink" {
            self.origins.insert(name.into());
        }
        let mut row = Map::new();
        if manifest.kind != "source" {
            let mut own = Map::from_iter([("online".to_string(), online.clone())]);
            own.extend(fields);
            self.destinations.insert(name.into(), own.into());
        } else {
            row = fields;
        }
        row.insert("use".into(), block.cfg().kind.clone().into());
        row.insert("kind".into(), manifest.kind.into());
        row.insert("level".into(), json!(manifest.level));
        row.insert("online".into(), online);
        row.insert("next_step".into(), next_step);
        self.rows.insert(name.into(), row.into());
    }
}

/// `{enabled, missing_env}` for the block types the environment can switch on, then for the other configured ones.
fn block_setup(app: &SharedApp) -> Value {
    let unset = |name: &str| claims::secret(app, name).is_none() && app.cfg.env(name).is_none();
    let missing_of = |kind: &str| app.cfg.missing_env.get(kind).cloned().unwrap_or_default();
    let mut out = Map::new();
    let configured = app.cfg.blocks();
    for (kind, names) in discover::SETUP {
        let mine: Vec<_> = configured.iter().filter(|b| b.kind == *kind).collect();
        let mut missing = missing_of(kind);
        if mine.is_empty() && missing.is_empty() {
            missing.extend(names.iter().map(|n| n.to_string()));
        }
        for block in &mine {
            missing.extend(needed_env(block));
        }
        missing.retain(|n| unset(n));
        missing.dedup();
        out.insert(kind.to_string(), json!({"enabled": !mine.is_empty(), "missing_env": missing}));
    }
    for block in configured.iter().filter(|b| !discover::SETUP.iter().any(|(kind, _)| b.kind == *kind)) {
        let mut missing = needed_env(block);
        missing.retain(|n| unset(n));
        out.insert(block.name.clone(), json!({"enabled": true, "missing_env": missing}));
    }
    out.into()
}

/// Variables an enabled block reads: those its settings name, and the default one of its type.
fn needed_env(block: &config::BlockCfg) -> Vec<String> {
    fn named(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(entries) => {
                for (key, child) in entries {
                    match child.as_str().filter(|_| key.ends_with("_env")) {
                        Some(name) => out.push(name.to_string()),
                        None => named(child, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| named(item, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    named(&block.raw, &mut out);
    let default = match block.kind.as_str() {
        "github" => ("secret_env", "GITHUB_WEBHOOK_SECRET"),
        "capy" => ("", "CAPY_API_KEY"),
        "conductor" => ("", "CONDUCTOR_API_KEY"),
        "discord" => ("token_env", "DISCORD_BOT_TOKEN"),
        "telegram" => ("token_env", "TELEGRAM_BOT_TOKEN"),
        _ => return out,
    };
    let (setting, name) = default;
    if block.get(setting).is_none() {
        out.push(name.into());
    }
    out
}

// --- tool

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    if tool != "switchboard_status" {
        return Err(Error::not_found(format!("Unknown tool: {tool}")));
    }
    let mut you = json!({"agent": who.agent, "auth": who.auth.as_str(), "origin": who.origin});
    if let Some(scopes) = who.limits.scopes.as_ref().or(who.grants.as_ref()) {
        you["scopes"] = json!(scopes);
    }
    let wait = json!({"default_s": 60.0, "max_s": 200.0});
    let mut out = Map::from_iter([("you".into(), you), ("wait".into(), wait.clone()), ("capy_wait".into(), wait)]);
    let Value::Object(mut status) = full(app, who.owner)? else {
        return Err(Error::internal("the status is not an object"));
    };
    status.shift_remove("version");
    if who.owner {
        let (rows, hint) = companions(app, who).await;
        if let (Some(hint), Some(Value::Array(steps))) = (hint, status.get_mut("next_steps")) {
            steps.push(hint);
        }
        let place = status.keys().position(|k| k == "mirror").unwrap_or(status.len());
        status.shift_insert(place, "companions".into(), rows);
    }
    out.extend(status);
    out.insert("agents".into(), json!(visible_agents(app, who)?));
    out.insert("connected".into(), json!(connected(app, who)?));
    Ok(Value::Object(out).into())
}

/// Device rows for the owner, and what to do about devices that ask for more rights.
async fn companions(app: &SharedApp, who: &Caller) -> (Value, Option<Value>) {
    let listed = companion_server::call(app, who, "companion_list", json!({})).await;
    let Ok(Value::Object(mut listed)) = listed.map(|o| o.structured) else { return (json!([]), None) };
    let ids = |v: &Value| -> Value {
        v.as_array().into_iter().flatten().filter_map(|c| c.get("id").or(Some(c))).cloned().collect()
    };
    let rows = listed.get("companions").and_then(Value::as_array).into_iter().flatten();
    let rows = rows.map(|device| {
        let mut row = Map::new();
        for key in ["id", "name", "platform", "online", "last_seen", "capabilities", "problems", "pending_capabilities"]
        {
            if let Some(value) = device.get(key) {
                row.insert(key.into(), if key.ends_with("capabilities") { ids(value) } else { value.clone() });
            }
        }
        Value::Object(row)
    });
    (rows.collect(), listed.remove("next_step").filter(Value::is_string))
}

fn visible_agents(app: &SharedApp, who: &Caller) -> Result<Vec<String>> {
    let mut all = agents::known(app)?;
    if let (false, Some(targets)) = (who.owner, &who.limits.targets) {
        let named: BTreeSet<&str> = targets.iter().map(|t| t.strip_prefix("agent:").unwrap_or(t)).collect();
        all.retain(|a| *a == who.agent || named.contains(a.as_str()));
    }
    Ok(all)
}

/// Agents with a credential of their own from pairing or sign-in. Others see only their own paired key.
fn connected(app: &SharedApp, who: &Caller) -> Result<BTreeSet<String>> {
    if !who.owner {
        return Ok((who.auth == AuthKind::Connect).then(|| who.agent.clone()).into_iter().collect());
    }
    let mut out = client_agents(app)?;
    out.extend(pairing::agents(app)?);
    Ok(out)
}

#[cfg(test)]
mod tests;
