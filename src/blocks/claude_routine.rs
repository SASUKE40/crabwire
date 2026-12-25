//! Claude routines: scheduled tasks with an API trigger that crabwire starts for messages to `claude`
//! (docs/spec/30-webhooks-github-routines.md part E).

mod fire;
mod pages;
mod register;
mod store;
#[cfg(test)]
mod tests;

use super::{Block, Level, Manifest, Outgoing, routines};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        access, agents, audit, projects,
        wakes::{self, Fired, Routine, Wake, Waker},
    },
    types::*,
    util,
};
use axum::Router;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock};
use store::{Entry, Secret};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = store::TABLES;

const KIND_NAME: &str = "claude-routine";
const AGENT: &str = "claude";
const LEVEL: &str = "L1";
const TOOLS: [&str; 5] = ["routine_add", "routine_list", "routine_pickup", "routine_register", "routine_remove"];
const TOKEN_HINT: &str = "Paste the token of the routine's API trigger. It starts with sk-ant- and has no spaces.";

pub struct ClaudeRoutine {
    cfg: BlockCfg,
    serves_pages: bool,
}

pub fn build(app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    store::configured(&cfg)?;
    let first = app.cfg.blocks().into_iter().find(|b| b.kind == KIND_NAME);
    let serves_pages = first.is_none_or(|b| b.name == cfg.name);
    let block = Arc::new(ClaudeRoutine { cfg, serves_pages });
    wakes::register(app, &block.cfg.name, block.clone());
    Ok(block)
}

/// The trigger id anywhere in a pasted address or command.
fn trigger_id(text: &str) -> Option<String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new("trig_[A-Za-z0-9]+").unwrap());
    ID.find(text).map(|m| m.as_str().to_string())
}

fn valid_token(token: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    token.len() <= 4096 && token.strip_prefix("sk-ant-").is_some_and(|t| t.len() >= 10 && t.bytes().all(word))
}

#[async_trait::async_trait]
impl Waker for ClaudeRoutine {
    fn routines(&self, app: &SharedApp) -> Result<Vec<Routine>> {
        Ok(store::entries(app, &self.cfg)?.iter().map(|e| e.routine(&self.cfg.name)).collect())
    }
    async fn fire(&self, app: &SharedApp, wake: &Wake) -> Fired {
        fire::fire(app, &self.cfg, wake).await
    }
}

#[async_trait::async_trait]
impl Block for ClaudeRoutine {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        let configured = store::configured(&self.cfg).unwrap_or_default();
        let mut others: Vec<&str> = configured.iter().map(|e| e.agent.as_str()).collect();
        others.retain(|a| !agents::is_preset(a));
        others.sort_unstable();
        others.dedup();
        let mut provides = json!({"link_keys": ["claude_project"]});
        if !others.is_empty() {
            provides["agents"] = others.iter().map(|a| json!({"id": a, "label": a})).collect();
        }
        let mut secrets: Vec<Value> = vec!["<routines.*.token_env>".into()];
        secrets.extend(configured.into_iter().filter_map(|e| match e.secret {
            Secret::Named(name) => Some(name.into()),
            Secret::Sealed(_) => None,
        }));
        Manifest {
            id: self.cfg.kind.clone(),
            title: "Claude routines".into(),
            kind: "sink",
            level: Level { out: Some(LEVEL), in_: None },
            speaks: vec!["message", "status", "question", "result", "error"],
            verbs: vec!["send"],
            tools: TOOLS.map(String::from).to_vec(),
            targets: vec![json!({"kind": routines::KIND, "slug_from": "name"})],
            provides,
            needs: json!({"secrets": secrets, "network": ["api.anthropic.com"]}),
            config_schema: json!({"routines": {"<name>": {
                "routine_id": "trig_ id of the API trigger", "token_env": "variable with its token", "agent": AGENT,
                "project": "project slug", "name": "title of the Claude Project", "slugs": ["name"], "primary": false,
            }}}),
            routable: true,
            ..Default::default()
        }
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let mut out = json!({"online": true, "configured": true, "next_step": null, "problems": []});
        let entries = match store::entries(app, &self.cfg) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(block = self.cfg.name, "routines not read: {e}");
                out["problems"] = json!(["the routines cannot be read"]);
                return out;
            }
        };
        if entries.is_empty() {
            out["next_step"] = "Add a routine: a Claude session calls connect(what=\"claude-project\"), and you enter \
                                its token on the page it gives you."
                .into();
            return out;
        }
        out["problems"] = entries.iter().filter_map(|e| missing(app, &self.cfg, e)).collect();
        let shown = entries.iter().filter(|e| owner || !routines::is_private(app, e.project.as_deref()));
        out["routines"] = shown
            .map(|e| match owner {
                true => json!({"name": e.name, "project": e.project, "primary": e.primary,
                               "status": status(app, &self.cfg, e).0}),
                false => json!({"name": e.name, "status": status(app, &self.cfg, e).0}),
            })
            .collect();
        out
    }

    /// The first block of this type serves the pages for all of them.
    fn routes(&self) -> Option<Router<SharedApp>> {
        self.serves_pages.then(pages::routes)
    }

    async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        targets(app, &self.cfg)
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        let entries = store::entries(app, &self.cfg)?;
        let listed: Vec<_> = entries.iter().map(|e| (e.routine(&self.cfg.name), e.primary)).collect();
        let routine = routines::choose(&listed, AGENT, &out)?
            .ok_or_else(|| Error::invalid("There is no Claude routine for this project and mailbox."))?;
        routines::send(app, who, routine, out).await
    }

    async fn call_tool(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
        let cfg = &self.cfg;
        Ok(match tool {
            "routine_list" => list(app, cfg, who)?,
            "routine_add" => register::add(app, cfg, who, crate::types::args(args)?)?,
            "routine_register" => register::register(app, cfg, who, crate::types::args(args)?)?,
            "routine_remove" => {
                #[derive(serde::Deserialize)]
                struct Args {
                    name: String,
                }
                let a: Args = crate::types::args(args)?;
                json!({"removed": remove_one(app, cfg, who, a.name.trim())?})
            }
            "routine_pickup" => fire::pickup(app, cfg, who, crate::types::args(args)?)?,
            "__check_claim" | "__claimed" => fire::claimed(app, cfg, tool, &args)?,
            _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
        .into())
    }
}

// ---- Status and lists ----

/// Status text and time of the last success.
fn status(app: &SharedApp, cfg: &BlockCfg, entry: &Entry) -> (String, Option<f64>) {
    let Some(id) = &entry.routine_id else { return ("no routine id".into(), None) };
    let Some(token) = entry.token(app, &cfg.name) else { return ("no token".into(), None) };
    let address = routines::address(&cfg.name, &entry.name);
    match routines::tested(app, &address, &routines::version(&[id, &token])) {
        Ok(t) => (t.status, t.last_success),
        Err(e) => {
            tracing::warn!(address, "routine status not read: {e}");
            ("untested".into(), None)
        }
    }
}

fn missing(app: &SharedApp, cfg: &BlockCfg, entry: &Entry) -> Option<String> {
    let name = &entry.name;
    if entry.routine_id.is_none() {
        return Some(format!("routine {name} has no trig_ id"));
    }
    match (entry.token(app, &cfg.name), &entry.secret) {
        (Some(_), _) => None,
        (None, Secret::Named(env)) => Some(format!("routine {name} has no token; set {env}")),
        (None, Secret::Sealed(_)) => Some(format!("the stored token of routine {name} cannot be read; add it again")),
    }
}

fn targets(app: &SharedApp, cfg: &BlockCfg) -> Result<Vec<Target>> {
    Ok(target_rows(cfg, &store::entries(app, cfg)?))
}

fn target_rows(cfg: &BlockCfg, entries: &[Entry]) -> Vec<Target> {
    let listed: Vec<_> = entries.iter().map(|e| e.listed(&cfg.name)).collect();
    let primary: Vec<_> = entries.iter().map(|e| e.primary).collect();
    routines::target_rows(&cfg.name, &listed, &primary, false)
}

fn row(app: &SharedApp, cfg: &BlockCfg, entry: &Entry, target: &Target) -> Result<Value> {
    let visibility = routines::reach(app, target)?.shift_remove("visibility");
    Ok(json!({
        "name": entry.name, "routine_id": entry.routine_id, "agent": entry.agent, "project": entry.project,
        "kind": if entry.project.is_some() { "project" } else { "general" },
        "source": if entry.is_stored() { "stored" } else { "config" },
        "claude_project": entry.title, "primary": entry.primary, "slugs": target.slugs,
        "status": status(app, cfg, entry).0, "visibility": visibility,
    }))
}

fn row_of(app: &SharedApp, cfg: &BlockCfg, name: &str) -> Result<Value> {
    let entries = store::entries(app, cfg)?;
    let rows = target_rows(cfg, &entries);
    let found = entries.iter().zip(&rows).find(|(e, _)| e.name == name);
    let (entry, target) = found.ok_or_else(|| Error::not_found("There is no such routine."))?;
    row(app, cfg, entry, target)
}

fn list(app: &SharedApp, cfg: &BlockCfg, who: &Caller) -> Result<Value> {
    let shown = |project: Option<&str>| -> Result<bool> {
        let Some(slug) = project else { return Ok(true) };
        // A project that does not exist yet has nothing to hide from the one who asked for it.
        Ok(who.owner || projects::get(app, slug)?.is_none() || projects::visible(app, who, slug)?)
    };
    let entries = store::entries(app, cfg)?;
    let mut rows = vec![];
    for (entry, target) in entries.iter().zip(target_rows(cfg, &entries)) {
        if shown(entry.project.as_deref())? {
            rows.push(row(app, cfg, entry, &target)?);
        }
    }
    let mut waiting = vec![];
    for r in app.store.with(|c| store::pending(c, Some(&cfg.name)))? {
        if shown(r.project.as_deref())? {
            waiting.push(json!({
                "name": r.name, "routine_id": r.routine_id, "project": r.project, "claude_project": r.title,
                "requested_by": r.requested_by, "expires_in_s": (r.expires_at - util::now()).max(0.0) as u64,
            }));
        }
    }
    Ok(json!({"routines": rows, "pending": waiting}))
}

fn remove_one(app: &SharedApp, cfg: &BlockCfg, who: &Caller, name: &str) -> Result<bool> {
    access::require_owner(who)?;
    if store::configured(cfg)?.iter().any(|e| e.name == name) {
        return Err(Error::invalid(format!("Routine {name} is set in the config file. Remove it there.")));
    }
    let removed = store::remove(app, &cfg.name, name)?;
    if removed {
        let address = routines::address(&cfg.name, name);
        routines::forget_status(app, &address)?;
        crate::core::notices::clear(app, &routines::rejected_key(&address));
        audit::record(app, audit::Entry::by(who, &cfg.name, "routine_remove").target(address));
        routines::changed(app);
    }
    Ok(removed)
}

// ---- Console ----

/// Rows of `GET /agents` for every Claude routine.
pub fn console_rows(app: &SharedApp) -> Result<Vec<Value>> {
    let mut out = vec![];
    for cfg in routines::of_kind(app, KIND_NAME) {
        let entries = store::entries(app, &cfg)?;
        for (entry, target) in entries.iter().zip(target_rows(&cfg, &entries)) {
            let mut row = row(app, &cfg, entry, &target)?;
            row["block"] = cfg.name.clone().into();
            row["created_by"] = json!(entry.created_by);
            row["registrant"] = json!(entry.created_by);
            row["created_at"] = json!(entry.created_at.map(util::iso));
            row["last_seen_at"] = json!(status(app, &cfg, entry).1.map(util::iso));
            for (key, value) in routines::reach(app, &target)? {
                row[key] = value;
            }
            out.push(row);
        }
    }
    Ok(out)
}

/// Rows of `pending_claims`: registrations whose token the owner still has to enter.
pub fn console_pending(app: &SharedApp) -> Result<Vec<Value>> {
    let waiting = app.store.with(|c| store::pending(c, None))?;
    let row = |r: store::Registration| {
        json!({
            "name": r.name, "routine_id": r.routine_id, "project": r.project, "claude_project": r.title,
            "primary": r.primary.unwrap_or(false), "created_by": r.requested_by,
            "claim_url": format!("/routines/claim/owner/{}", r.id), "created_at": util::iso(r.created_at),
            "expires_at": util::iso(r.expires_at), "new_project": r.new_project.is_some(), "registrant": r.requested_by,
        })
    };
    Ok(waiting.into_iter().map(row).collect())
}

/// Removes a stored routine: `{name, removed: true}`. Codes: `routine_not_found`, `routine_not_removed`,
/// `ambiguous_agent`.
pub fn console_remove(app: &SharedApp, who: &Caller, name: &str, block: Option<&str>) -> Result<Value> {
    let cfg = routines::owner_of(app, KIND_NAME, block, |cfg| Ok(store::find(app, cfg, name)?.is_some()))?;
    match remove_one(app, &cfg, who, name) {
        Ok(true) => Ok(json!({"name": name, "removed": true})),
        Ok(false) => Err(Error::new(404, "routine_not_found", "There is no such routine.")),
        Err(e) if e.status == 500 => Err(e),
        Err(e) => Err(Error::new(400, "routine_not_removed", e.message)),
    }
}

/// Makes a routine the primary one of its project: `{name, primary: true}`. Codes: `routine_not_found`,
/// `routine_not_saved`, `ambiguous_agent`.
pub fn console_primary(app: &SharedApp, who: &Caller, name: &str, block: Option<&str>) -> Result<Value> {
    access::require_owner(who)?;
    let cfg = routines::owner_of(app, KIND_NAME, block, |cfg| Ok(store::find(app, cfg, name)?.is_some()))?;
    let entry = store::find(app, &cfg, name)?;
    let entry = entry.ok_or_else(|| Error::new(404, "routine_not_found", "There is no such routine."))?;
    let project = entry.project.as_deref().unwrap_or_default();
    app.store
        .with(|c| store::mark(c, &cfg.name, &entry.agent, project, name))
        .map_err(|_| Error::new(400, "routine_not_saved", "The choice could not be saved."))?;
    audit::record(app, audit::Entry::by(who, &cfg.name, "routine_primary").target(routines::address(&cfg.name, name)));
    routines::changed(app);
    Ok(json!({"name": name, "primary": true}))
}
