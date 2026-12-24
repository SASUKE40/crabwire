//! What `modes_status` lists: every known place with its effective mode.

use super::{ACTIONS, DM_MODES, MODES, digest, dm_mode, resolve};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{chat, projects},
    types::Caller,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// A channel, group, topic or repository that can have a mode. An empty `channel` stands for the whole space.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Place {
    pub block: String,
    pub space: String,
    pub channel: String,
    /// Parent channel of a thread or topic; its mode is the fallback.
    pub parent: Option<String>,
    pub name: String,
    /// `channel`, `thread`, `forum`, `group`, `topic`, `repo` or `dm`.
    pub kind: String,
    /// Project the place is mapped to.
    pub project: Option<String>,
    /// Reasons the block itself sees why a mode cannot work here.
    pub problems: Vec<String>,
}

impl Place {
    fn names(&self) -> Vec<String> {
        let mut names = vec![self.channel.clone()];
        names.extend(self.parent.clone());
        if !self.name.is_empty() && self.kind != "repo" && !self.channel.is_empty() {
            names.push(format!("#{}", self.name));
        }
        names
    }
}

/// Lets a block whose places are not in its `spaces` settings (a repository host) list them.
pub trait Places: Send + Sync {
    fn places(&self, app: &SharedApp) -> Result<Vec<Place>>;
    /// One extra member for `modes_status`, as key and value.
    fn extra(&self, _app: &SharedApp) -> Option<(&'static str, Value)> {
        None
    }
}

/// Registers the source of a block's places, replacing what the config alone would list.
pub fn register_places(app: &SharedApp, block: &str, places: Arc<dyn Places>) {
    app.modes.places.write().unwrap_or_else(|e| e.into_inner()).insert(block.into(), places);
}

fn registered(app: &SharedApp, block: &str) -> Option<Arc<dyn Places>> {
    app.modes.places.read().unwrap_or_else(|e| e.into_inner()).get(block).cloned()
}

fn places(app: &SharedApp, block: &str) -> Result<Vec<Place>> {
    match registered(app, block) {
        Some(source) => {
            let own = |p| Place { block: block.into(), ..p };
            Ok(source.places(app)?.into_iter().map(own).collect())
        }
        None => Ok(configured(app, block)?.into_iter().chain(chat::places(app, block)?).collect()),
    }
}

/// Repositories named in the config: spaces with a repository name and exact routes.
fn configured(app: &SharedApp, block: &str) -> Result<Vec<Place>> {
    let raw = &app.cfg.root["blocks"][block];
    let mut repos: Vec<(String, String, Option<String>)> = vec![];
    for (label, space) in raw["spaces"].as_object().into_iter().flatten() {
        let repo = space["repo"].as_str().unwrap_or(label);
        if repo.contains('/') {
            repos.push((label.clone(), repo.into(), space["project"].as_str().map(str::to_string)));
        }
    }
    for repo in raw["routes"].as_object().into_iter().flat_map(Map::keys) {
        let placed = repos.iter().any(|(_, r, _)| r.eq_ignore_ascii_case(repo));
        if repo.contains('/') && !repo.contains('*') && !placed {
            repos.push((repo.clone(), repo.clone(), None));
        }
    }
    let place = |(space, repo, project): (String, String, Option<String>)| {
        let linked = projects::by_repo(app, &repo)?;
        let project = project.or_else(|| if linked.len() == 1 { linked.first().cloned() } else { None });
        let (block, kind) = (block.to_string(), "repo".to_string());
        Ok(Place { block, space, channel: repo.clone(), name: repo, kind, project, ..Place::default() })
    };
    repos.into_iter().map(place).collect()
}

/// The place an override is set for. The whole space of a single repository is that repository.
pub(super) fn find(app: &SharedApp, block: &str, space: &str, channel: &str) -> Result<Place> {
    if !app.cfg.blocks().iter().any(|b| b.name == block) {
        return Err(Error::not_found(format!("no block '{block}'; see modes_status")));
    }
    let known: Vec<Place> = places(app, block)?.into_iter().filter(|p| p.space == space).collect();
    if known.is_empty() {
        return Err(Error::not_found(format!("no space '{space}' in {block}; see modes_status")));
    }
    let named = channel.trim_start_matches('#');
    let hit = known.iter().find(|p| p.channel == channel);
    let hit = hit.or_else(|| known.iter().find(|p| !channel.is_empty() && p.name.eq_ignore_ascii_case(named)));
    match (hit, known.as_slice()) {
        (Some(place), _) => Ok(place.clone()),
        (None, [only]) if channel.is_empty() => Ok(only.clone()),
        _ => {
            let project = chat::channel_project(app, block, space, &[channel]);
            let kind = "channel".to_string();
            let (block, space, channel, name) = (block.into(), space.into(), channel.into(), named.into());
            Ok(Place { block, space, channel, name, kind, project, ..Place::default() })
        }
    }
}

/// Refuses a change for a space whose block reports it as not connected.
pub(super) fn require_connected(app: &SharedApp, block: &str, space: &str) -> Result<()> {
    let Ok(b) = app.block(block) else { return Ok(()) };
    if b.health(app, true)["workspaces"][space]["connected"] == false {
        return Err(Error::conflict(format!("Connect {space} first; {block} has no connection to it now.")));
    }
    Ok(())
}

pub(super) fn row(app: &SharedApp, place: &Place) -> Result<Value> {
    let names = place.names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let r = resolve(app, &place.block, &place.space, &names, place.project.as_deref())?;
    let digest = if r.mode.mode == "watch" {
        let p = digest::pending(app, &place.block, &place.space, &place.channel)?;
        json!({"pending": p.count, "next_at": p.next_at})
    } else {
        Value::Null
    };
    let mut problems = place.problems.clone();
    if r.mode.is_restricted() {
        if let Some(p) = &r.mode.project
            && !chat::ports::project_exists(app, p)?
        {
            problems.push(chat::reason::PROJECT_UNAVAILABLE.into());
        }
        if r.mode.target.is_none() && place.kind != "repo" {
            problems.push(chat::reason::needs_target(&r.mode.mode).into());
        }
    }
    Ok(json!({
        "block": place.block, "space": place.space, "channel": place.channel, "name": place.name, "kind": place.kind,
        "mode": r.mode.mode, "source": r.mode.source, "project": r.mode.project, "target": r.mode.target,
        "actions": if r.mode.mode == "triage" { r.mode.actions } else { vec![] },
        "triage_actions": r.triage_actions, "digest": digest, "problems": problems,
        "override_channel": r.override_channel,
    }))
}

/// The answer of `modes_status`. Callers other than the owner see rows of their own scopes, projects and spaces.
pub fn status(app: &SharedApp, who: &Caller) -> Result<Value> {
    let blocks: Vec<String> = app.cfg.blocks().into_iter().map(|b| b.name).collect();
    build(app, who, &blocks)
}

/// The same limited to one block, for its status tool.
pub fn block_status(app: &SharedApp, who: &Caller, block: &str) -> Result<Value> {
    build(app, who, &[block.to_string()])
}

fn build(app: &SharedApp, who: &Caller, blocks: &[String]) -> Result<Value> {
    let (mut spaces, mut dm, mut extra) = (vec![], vec![], Map::from_iter([("github".to_string(), Value::Null)]));
    for block in blocks {
        for place in places(app, block)? {
            let row = row(app, &place)?;
            if who.owner || visible(app, who, &place, row["project"].as_str())? {
                spaces.push(row);
            }
        }
        if chat::has_direct_messages(app, block) {
            let source = if app.cfg.root["blocks"][block]["dm_mode"].is_null() { "default" } else { "space" };
            dm.push(json!({"block": block, "mode": dm_mode(app, block), "source": source}));
        }
        if let Some((key, value)) = registered(app, block).filter(|_| who.owner).and_then(|p| p.extra(app)) {
            extra.insert(key.into(), value);
        }
    }
    let default = match &app.cfg.root["modes"]["default"] {
        Value::Object(m) => m.get("mode").and_then(Value::as_str).unwrap_or("off"),
        v => v.as_str().unwrap_or("off"),
    };
    let mut out = json!({
        "schema": {"modes": MODES, "dm_modes": DM_MODES, "actions": ACTIONS, "default": default},
        "spaces": spaces, "dm": dm,
    });
    if let Value::Object(out) = &mut out {
        out.extend(extra);
    }
    Ok(out)
}

fn visible(app: &SharedApp, who: &Caller, place: &Place, project: Option<&str>) -> Result<bool> {
    if !who.in_scope(project) {
        return Ok(false);
    }
    if let Some(p) = project
        && !projects::visible(app, who, p)?
    {
        return Ok(false);
    }
    let block = app.cfg.blocks().into_iter().find(|b| b.name == place.block);
    Ok(place.kind == "repo" || block.is_some_and(|b| chat::granted_spaces(app, &b, who).contains(&place.space)))
}
