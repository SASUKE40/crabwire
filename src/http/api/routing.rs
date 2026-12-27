//! Aliases, targets, routes, visibility, channel modes, main agents (sections 6 and 7).

use super::{Answer, Body, Failure, digits, local_url, present};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{chat, modes, routes as table, targets, visibility},
    http::login::Owner,
    types::{Caller, Target},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

type App = State<SharedApp>;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/aliases", get(aliases).post(set_alias))
        .route("/api/aliases/{alias}", delete(remove_alias))
        .route("/api/targets", get(target_rows))
        .route("/api/routes", get(all_routes).post(set_route))
        .route("/api/routes/{id}", delete(remove_route))
        .route("/api/visibility", get(visibilities).post(set_visibility))
        .route("/api/modes", get(mode_rows).post(set_mode))
        .route("/api/chat-routing", get(mains).put(set_main))
}

// ---- Aliases and targets ----

async fn aliases(State(app): App) -> Answer {
    Ok(Json(json!({"aliases": targets::aliases(&app)?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Alias {
    alias: String,
    target: String,
}

async fn set_alias(State(app): App, owner: Owner, Body(a): Body<Alias>) -> Answer {
    Ok(Json(targets::set_alias(&app, &owner.caller(), &a.alias, &a.target).await?))
}

async fn remove_alias(State(app): App, owner: Owner, Path(alias): Path<String>) -> Answer {
    Ok(Json(targets::remove_alias(&app, &owner.caller(), &alias)?))
}

/// Targets of blocks that are set up, and the errors of blocks whose list is not complete.
pub(super) async fn listed(app: &SharedApp) -> Result<(Vec<Target>, BTreeMap<String, String>)> {
    let (mut rows, errors) = targets::all(app, false).await?;
    let blocks = app.blocks().iter();
    let off: BTreeSet<&str> =
        blocks.filter(|(_, b)| b.health(app, true)["configured"] == false).map(|(n, _)| n.as_str()).collect();
    rows.retain(|t| !off.contains(t.block.as_str()));
    Ok((rows, errors))
}

async fn target_rows(State(app): App) -> Answer {
    let row = |t: &Target| {
        let mut row = json!({
            "address": t.address, "block": t.block, "kind": t.kind, "id": t.id, "name": t.name, "slugs": t.slugs,
            "level": t.level, "console_avatar_url": local_url(&app, t.avatar_url.as_deref()),
        });
        let optional = [
            ("persona", t.persona.clone()),
            ("avatar_url", t.avatar_url.as_deref().map(Into::into)),
            ("routed_to", t.routed_to.as_deref().map(Into::into)),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                row[key] = value;
            }
        }
        row
    };
    let rows = listed(&app).await?.0;
    // A message to the agent wakes it, so what wakes it is no choice of its own.
    let rows = rows.iter().filter(|t| t.kind != "routine");
    Ok(Json(json!({"targets": rows.map(row).collect::<Vec<_>>()})))
}

/// `captain_target` when an address names a Captain that its block does not have. Passes when the block could not
/// list them.
pub(super) async fn check_captain(app: &SharedApp, address: &str) -> Result<()> {
    let mut parts = address.splitn(3, ':');
    let (Some(block), Some("captain"), Some(id)) = (parts.next(), parts.next(), parts.next()) else { return Ok(()) };
    let (rows, errors) = targets::all(app, false).await?;
    let known = |t: &Target| t.block == block && t.kind == "captain" && t.id == id;
    if errors.contains_key(block) || app.block(block).is_err() || rows.iter().any(known) {
        return Ok(());
    }
    Err(Error::new(400, "captain_target", "There is no such Captain. Choose one by its alias or address."))
}

// ---- Routes ----

async fn all_routes(State(app): App) -> Answer {
    Ok(Json(json!({"routes": route_rows(&app).await?})))
}

/// Every route as the API shows it.
pub(super) async fn route_rows(app: &SharedApp) -> Result<Vec<Value>> {
    let names: BTreeMap<String, String> =
        targets::all(app, false).await?.0.into_iter().map(|t| (t.address, t.name)).collect();
    let mut rows = table::list(app)?;
    for row in &mut rows {
        row["target"] = route_target(row, &names);
    }
    Ok(rows)
}

/// Address that a row of [`route_rows`] leads to.
pub(super) fn shown_address(route: &Value) -> String {
    let text = |key: &str| route["target"][key].as_str().unwrap_or_default();
    match text("destination") {
        "agent" => format!("agent:{}", text("id")),
        block => format!("{block}:{}:{}", text("kind"), text("id")),
    }
}

/// Kind, id and address of the target of a stored route.
pub(super) fn target_of(route: &Value) -> (&str, &str, String) {
    let kind = route["target"].as_object().and_then(|t| t.iter().next());
    let (kind, id) = kind.map_or(("", ""), |(k, id)| (k.as_str(), id.as_str().unwrap_or_default()));
    let address = match route["destination"].as_str().unwrap_or_default() {
        "agent" => format!("agent:{id}"),
        block => format!("{block}:{kind}:{id}"),
    };
    (kind, id, address)
}

fn route_target(route: &Value, names: &BTreeMap<String, String>) -> Value {
    let (kind, id, address) = target_of(route);
    let name = names.get(&address).map_or(id, String::as_str);
    json!({"destination": route["destination"], "kind": kind, "id": id, "name": name})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRoute {
    destination: String,
    target: BTreeMap<String, String>,
    agent: Option<String>,
    project: Option<String>,
    #[serde(default)]
    defaults: Defaults,
    #[serde(default)]
    allow_override: bool,
    #[serde(default)]
    note: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    model: Option<String>,
    mode: Option<String>,
    delivery: Option<String>,
    repos: Option<Vec<String>>,
}

async fn set_route(State(app): App, owner: Owner, Body(r): Body<SetRoute>) -> Answer {
    let who = owner.caller();
    let mut target = r.target;
    // What `GET /routes` and the stored form carry besides the kind.
    if target.len() == 2 {
        target.remove("name");
    }
    let (destination, one) = (r.destination.trim().to_lowercase(), target.len() == 1);
    let (kind, id) = target.pop_first().filter(|_| one).ok_or_else(Failure::invalid)?;
    let (kind, id) = (kind.trim(), id.trim());
    if destination.is_empty() || destination.contains(':') || kind.is_empty() || kind.contains(':') || id.is_empty() {
        return Err(Failure::invalid());
    }
    let refused = Failure::refused("route_not_saved");
    let address = match destination.as_str() {
        "agent" if kind != "agent" => return Err(Failure::invalid()),
        "agent" => format!("agent:{id}"),
        // The word alone stands for the only Captain.
        _ if kind == "captain" && id.eq_ignore_ascii_case("captain") => id.into(),
        block => format!("{block}:{kind}:{id}"),
    };
    let address = targets::resolve(&app, &who, &address).await.map_err(&refused)?.text();
    check_captain(&app, &address).await.map_err(&refused)?;
    let d = r.defaults;
    let args = json!({
        "target": address, "agent": r.agent, "project": r.project, "allow_override": r.allow_override, "note": r.note,
        "defaults": {"model": d.model, "mode": d.mode, "delivery": d.delivery, "repos": d.repos},
    });
    let row = table::set(&app, &who, args).map_err(&refused)?;
    Ok(Json(json!({"id": row["id"]})))
}

async fn remove_route(State(app): App, owner: Owner, Path(id): Path<String>) -> Answer {
    let missing = || Failure::new(404, "route_not_found");
    let id = digits(&id).ok_or_else(missing)?;
    let row = table::list(&app)?.into_iter().find(|r| r["id"] == id).ok_or_else(missing)?;
    let args = json!({"agent": row["agent"], "project": row["project"], "block": row["destination"]});
    table::call(&app, &owner.caller(), "routes_remove", args).await?;
    Ok(Json(json!({"id": id, "removed": true})))
}

// ---- Visibility ----

async fn visibilities(State(app): App, owner: Owner) -> Answer {
    Ok(Json(visibility::call(&app, &owner.caller(), "visibility_list", json!({})).await?.structured))
}

/// Config files may also use a boolean; the API takes only these.
#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    All(String),
    People(Vec<String>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetVisibility {
    resource: String,
    visibility: Audience,
}

async fn set_visibility(State(app): App, owner: Owner, Body(v): Body<SetVisibility>) -> Answer {
    let visibility: Value = match v.visibility {
        Audience::All(word) => word.into(),
        Audience::People(list) => list.into(),
    };
    let args = json!({"resource": v.resource, "visibility": visibility});
    let saved = visibility::call(&app, &owner.caller(), "visibility_set", args).await;
    Ok(Json(saved.map_err(Failure::refused("visibility_not_saved"))?.structured))
}

// ---- Modes ----

async fn mode_rows(State(app): App, owner: Owner) -> Answer {
    Ok(Json(modes::status(&app, &owner.caller())?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetMode {
    block: String,
    space: String,
    #[serde(default)]
    channel: String,
    mode: String,
    #[serde(default, deserialize_with = "present")]
    actions: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    project: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    target: Option<Option<String>>,
}

async fn set_mode(State(app): App, owner: Owner, Body(m): Body<SetMode>) -> Answer {
    let actions = m.actions.iter().flatten().flatten();
    if m.mode != "inherit" && !modes::MODES.contains(&m.mode.as_str())
        || actions.clone().any(|a| !modes::ACTIONS.contains(&a.as_str()))
    {
        return Err(Failure::invalid());
    }
    let mut args = Map::new();
    for (key, value) in [("block", m.block), ("space", m.space), ("channel", m.channel), ("mode", m.mode)] {
        args.insert(key.into(), value.into());
    }
    args.extend(m.actions.map(|v| ("actions".into(), json!(v))));
    args.extend(m.project.map(|v| ("project".into(), json!(v))));
    args.extend(m.target.map(|v| ("target".into(), json!(v))));
    let row = modes::save(&app, &owner.caller(), args.into()).await;
    Ok(Json(json!({"space": row.map_err(Failure::refused("mode_not_saved"))?})))
}

// ---- Main agents of chats ----

async fn mains(State(app): App, owner: Owner) -> Answer {
    Ok(Json(chat::mains(&app, &owner.caller(), &Default::default()).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetMain {
    block: String,
    space: String,
    chat: String,
    target: String,
}

async fn set_main(State(app): App, owner: Owner, Body(m): Body<SetMain>) -> Answer {
    let who: Caller = owner.caller();
    let saved = modes::save_main(&app, &who, m.block.trim(), m.space.trim(), m.chat.trim(), &m.target).await;
    Ok(Json(saved.map_err(Failure::refused("chat_main_not_saved"))?))
}
