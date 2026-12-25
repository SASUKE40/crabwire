//! Tokens and pairing (section 5). Nothing here reads the value of a credential.

use super::{Answer, Body, Failure, registrant};
use crate::{
    Result,
    app::SharedApp,
    blocks::claude_routine,
    companion_server::muse,
    config::BlockCfg,
    core::{
        agents,
        claims::{self, Kind, OpenLink},
        pairing, projects, status,
    },
    http::login::Owner,
    types::Caller,
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

type App = State<SharedApp>;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/tokens", get(tokens))
        .route("/api/pairing/codes", post(make_code))
        .route("/api/pairing/keys/{kid}/revoke", post(revoke))
        .route("/api/pairing/keys/{kid}/memory/remove", post(remove_scope))
}

// ---- Tokens ----

async fn tokens(State(app): App) -> Answer {
    Ok(Json(json!({"waiting": waiting(&app)?, "stored": stored(&app)?})))
}

/// The text when it is a plain label. Anything else could be a value someone pasted into the wrong field.
fn plain(text: &str) -> Option<&str> {
    let first = text.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric());
    let rest = text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    (first && rest && text.len() <= 64).then_some(text)
}

/// One row, without the times. `by` is the stored name of who asked for it or saved it.
fn row(
    app: &SharedApp,
    id: &str,
    [name, label, kind]: [&str; 3],
    used_by: &[&str],
    by: (&str, Option<&str>),
) -> Result<Value> {
    let (key, by) = by;
    let who = by.map(|b| if b == "owner" { "you" } else { b }).and_then(plain);
    let used_by: Vec<&str> = used_by.iter().filter_map(|u| plain(u)).collect();
    let mut row = json!({"id": id, "name": name, "label": plain(label), "kind": kind, "used_by": used_by});
    row[key] = json!(who);
    row["registrant"] = by.map(|b| registrant(app, b)).transpose()?.unwrap_or_default();
    Ok(row)
}

fn waiting(app: &SharedApp) -> Result<Vec<Value>> {
    let mut rows = vec![];
    for link in claims::open_links(app)? {
        rows.extend(asked(app, &link)?);
    }
    for r in claude_routine::console_pending(app)? {
        let text = |key: &str| r[key].as_str().unwrap_or_default();
        let (name, project) = (text("name"), r["project"].as_str());
        let used_by: Vec<&str> = project.into_iter().collect();
        let shown = ["Claude routine token", name, "claude-routine"];
        let mut row = row(app, &format!("routine:{name}"), shown, &used_by, ("asked_by", r["created_by"].as_str()))?;
        row["requested_at"] = r["created_at"].clone();
        row["expires_at"] = r["expires_at"].clone();
        rows.push(row);
    }
    rows.sort_by(|a, b| b["requested_at"].as_str().cmp(&a["requested_at"].as_str()));
    Ok(rows)
}

/// The row of a link that asks for a credential. Approvals and one-time reveals ask for none.
fn asked(app: &SharedApp, link: &OpenLink) -> Result<Option<Value>> {
    let Some(field) = link.fields.iter().find(|f| !matches!(f.kind, Kind::Approval | Kind::Reveal)) else {
        return Ok(None);
    };
    let data = |key: &str| link.then.data[key].as_str();
    let block = data("block").or(Some(link.then.owner.as_str())).filter(|b| !b.is_empty());
    let kind = block.map_or("generic", |b| kind_of(app, b));
    let used_by: Vec<&str> = block.into_iter().collect();
    let shown = [link.title.as_str(), data("routine").unwrap_or(&field.name), kind];
    let mut row = row(app, &format!("claim:{}", link.id), shown, &used_by, ("asked_by", None))?;
    row["requested_at"] = util::iso(link.created_at).into();
    row["expires_at"] = util::iso(link.expires_at).into();
    Ok(Some(row))
}

fn kind_of<'a>(app: &'a SharedApp, block: &str) -> &'a str {
    app.block(block).map_or("generic", |b| b.cfg().kind.as_str())
}

fn stored(app: &SharedApp) -> Result<Vec<Value>> {
    let mut rows = vec![];
    for k in pairing::keys(app, false)? {
        let kind = if agents::is_preset(&k.key.agent) { &k.key.agent } else { "generic" };
        let used_by: Vec<&str> = k.key.project.as_deref().into_iter().collect();
        let shown = ["Agent access key", &k.key.agent, kind];
        let mut row = row(app, &k.key.id, shown, &used_by, ("added_by", Some(&k.created_by)))?;
        row["added_at"] = util::iso(k.created_at).into();
        row["revoke_id"] = k.key.id.as_str().into();
        row["memory_scopes"] = json!(k.key.grants);
        rows.push(row);
    }
    for (agent, at) in muse::hooks(app)? {
        let id = format!("hook:{agent}");
        let mut row = row(app, &id, ["Inbox hook", &agent, "muse"], &[], ("added_by", Some(&agent)))?;
        row["added_at"] = util::iso(at).into();
        row["revoke_id"] = id.into();
        rows.push(row);
    }
    for r in claude_routine::console_rows(app)?.iter().filter(|r| r["source"] == "stored") {
        let text = |key: &str| r[key].as_str().unwrap_or_default();
        let shown = ["Claude routine token", text("name"), "claude-routine"];
        let used_by = [r["project"].as_str().unwrap_or(text("block"))];
        let id = format!("routine:{}", text("name"));
        let mut row = row(app, &id, shown, &used_by, ("added_by", r["created_by"].as_str()))?;
        row["added_at"] = r["created_at"].clone();
        row["revoke_id"] = Value::Null;
        row["routine_block"] = r["block"].clone();
        rows.push(row);
    }
    rows.extend(credentials(app)?);
    Ok(rows)
}

/// Named credentials: those that a block reads from the environment, and those that were entered on a claim page.
fn credentials(app: &SharedApp) -> Result<Vec<Value>> {
    let mut uses: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for block in app.cfg.blocks() {
        for name in status::needed_env(&block) {
            let users = users(&block, &name);
            uses.entry(name).or_insert_with(|| (block.kind.clone(), BTreeSet::new())).1.extend(users);
        }
    }
    let saved: BTreeMap<String, f64> = claims::stored_names(app)?.into_iter().collect();
    let names: BTreeSet<&String> = uses.keys().filter(|n| app.cfg.env(n).is_some()).chain(saved.keys()).collect();
    let mut rows = vec![];
    for name in names {
        // A value in the environment wins over a saved one.
        let at = saved.get(name).filter(|_| app.cfg.env(name).is_none());
        let (kind, users) = uses
            .get(name)
            .map_or(("generic", vec![]), |(kind, users)| (kind.as_str(), users.iter().map(String::as_str).collect()));
        let shown = [&*title(name), name, kind];
        let mut row = row(app, &format!("credential:{name}"), shown, &users, ("added_by", at.map(|_| "owner")))?;
        row["added_at"] = json!(at.map(|t| util::iso(*t)));
        row["revoke_id"] = Value::Null;
        rows.push(row);
    }
    Ok(rows)
}

/// `SLACK_BOT_TOKEN` as `Slack bot token`.
fn title(env: &str) -> String {
    let text = env.replace('_', " ").to_lowercase();
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// Workspaces or projects of a block whose settings name this credential, else the block.
fn users(block: &BlockCfg, env: &str) -> Vec<String> {
    fn names(value: &Value, env: &str) -> bool {
        match value {
            Value::Object(m) => {
                m.iter().any(|(k, v)| if v.is_string() { k.ends_with("_env") && v == env } else { names(v, env) })
            }
            Value::Array(list) => list.iter().any(|v| names(v, env)),
            _ => false,
        }
    }
    let section = |key: &str| block.raw.get(key).and_then(Value::as_object).into_iter().flat_map(Map::iter);
    let spaces = section("spaces").filter(|(_, v)| names(v, env)).map(|(label, _)| label.clone());
    let routines = section("routines").filter(|(_, v)| names(v, env));
    let projects = routines.filter_map(|(_, v)| v["project"].as_str().map(str::to_string));
    let found: Vec<String> = spaces.chain(projects).collect();
    if found.is_empty() { vec![block.name.clone()] } else { found }
}

// ---- Pairing ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Code {
    agent: String,
    project: Option<String>,
    client: Option<String>,
    #[serde(default)]
    deliver: bool,
}

async fn make_code(State(app): App, owner: Owner, body: Result<Body<Code>, Failure>) -> Answer {
    let Body(c) = body.map_err(|e| if e.status == 400 { Failure::new(400, "invalid_body") } else { e })?;
    let args = json!({"agent": c.agent, "project": c.project, "client": c.client, "deliver": c.deliver});
    let made = pairing::call(&app, &owner.caller(), "connect_code", args).await;
    let mut made = made.map_err(Failure::refused("code_not_created"))?.structured;
    if let Some(fields) = made.as_object_mut() {
        // The rest is advice for an agent.
        fields.retain(|k, _| {
            matches!(k.as_str(), "code" | "agent" | "project" | "client" | "expires_in_s" | "key_id" | "secret")
        });
    }
    Ok(Json(made))
}

fn no_key() -> Failure {
    Failure::new(404, "key_not_found")
}

async fn revoke(State(app): App, owner: Owner, Path(kid): Path<String>) -> Answer {
    if let Some(agent) = kid.strip_prefix("hook:") {
        if !muse::hooks(&app)?.iter().any(|(name, _)| name == agent) {
            return Err(no_key());
        }
        let who = Caller { agent: agent.into(), ..owner.caller() };
        muse::call(&app, &who, "muse_hook_revoke", json!({})).await?;
    } else {
        if !kid.starts_with("ak_") {
            return Err(no_key());
        }
        let done = pairing::call(&app, &owner.caller(), "connect_revoke", json!({"key_id": kid})).await;
        let done = done.map_err(|e| if e.status == 404 { no_key() } else { e.into() })?;
        if done.structured["revoked"] == 0 {
            return Err(no_key());
        }
    }
    Ok(Json(json!({"id": kid, "revoked": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    scope: String,
}

async fn remove_scope(State(app): App, owner: Owner, Path(kid): Path<String>, Body(s): Body<Scope>) -> Answer {
    let valid = match s.scope.split_once(':') {
        None => s.scope == "general",
        Some(("project", slug)) => projects::valid_slug(slug),
        Some(("agent", name)) => agents::valid_name(name),
        _ => false,
    };
    if !valid {
        return Err(Failure::invalid());
    }
    let (scopes, removed) = pairing::remove_grant(&app, &owner.caller(), &kid, &s.scope)?.ok_or_else(no_key)?;
    Ok(Json(json!({"id": kid, "scopes": scopes, "removed": removed})))
}
