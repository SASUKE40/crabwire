//! The `capy_*` tools: lists and digests, and the older names of the conversation tools.

use super::{
    Hub, LINK_KEY,
    api::list,
    config::{Place, recognise},
    read::overview,
    store,
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Reply,
    core::{audit, conversations, projects},
    types::*,
    util,
};
use futures::future::join_all;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;

const TOOLS: [&str; 6] = ["list", "captain_digest", "captains", "status", "reply", "result"];
const MAX_DIGEST: usize = 60_000;
const MAX_WORKING: usize = 15;

#[derive(Deserialize)]
struct ListArgs {
    scope: Option<String>,
    project: Option<String>,
    captain: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize)]
struct DigestArgs {
    captain: Option<String>,
    project: Option<String>,
}

#[derive(Deserialize)]
struct StatusArgs {
    thread_id: String,
    messages: Option<u32>,
    #[serde(default)]
    include_tools: bool,
}

#[derive(Deserialize)]
struct ReplyArgs {
    thread_id: String,
    text: String,
    delivery: Option<String>,
}

#[derive(Deserialize)]
struct ResultArgs {
    thread_id: String,
    #[serde(default)]
    tail: u32,
}

impl Hub {
    fn prefix(&self) -> String {
        self.name().replace('-', "_")
    }

    pub fn tools(&self) -> Vec<String> {
        let prefix = self.prefix();
        TOOLS.iter().map(|t| format!("{prefix}_{t}")).collect()
    }

    pub async fn call_tool(
        self: &Arc<Self>,
        app: &SharedApp,
        who: &Caller,
        tool: &str,
        input: Value,
    ) -> Result<ToolOutput> {
        let unknown = || Error::not_found(format!("Unknown tool: {tool}"));
        let short = tool.strip_prefix(&self.prefix()).and_then(|t| t.strip_prefix('_')).ok_or_else(unknown)?;
        let out = match short {
            "list" => self.list_threads(app, who, args(input)?).await?,
            "captain_digest" => {
                let a: DigestArgs = args(input)?;
                let project = self.project_arg(app, who, a.project)?;
                let captain = self.captain_or_routed(app, who, a.captain.as_deref(), project.as_deref()).await?;
                self.check_limit(app, who, &Place::new("captain", &captain.id)).await?;
                self.digest(app, &captain, MAX_DIGEST, MAX_WORKING).await?
            }
            "captains" => self.list_captains(app, who).await?,
            "status" => {
                let a: StatusArgs = args(input)?;
                let messages = a.messages.unwrap_or(5);
                if !(1..=20).contains(&messages) {
                    return Err(Error::invalid("Use messages from 1 to 20."));
                }
                self.status(app, who, &a.thread_id, messages, a.include_tools).await?
            }
            "result" => {
                let a: ResultArgs = args(input)?;
                if a.tail > 30 {
                    return Err(Error::invalid("Use a tail from 0 to 30."));
                }
                self.result(app, who, &a.thread_id, a.tail).await?
            }
            "reply" => {
                let a: ReplyArgs = args(input)?;
                let reply = Reply { text: a.text, final_: true, delivery: a.delivery, files: vec![] };
                let sent = self.reply(app, who, &a.thread_id, reply).await;
                let mut entry = audit::Entry::by(who, self.name(), "reply").target(a.thread_id.as_str());
                if a.thread_id.starts_with("h_") {
                    entry = entry.conversation(a.thread_id.trim());
                }
                audit::record(app, if let Err(e) = &sent { entry.outcome("error", e.code) } else { entry });
                sent?
            }
            _ => return Err(unknown()),
        };
        Ok(out.into())
    }

    /// A project the caller may see, by slug.
    fn project_arg(&self, app: &SharedApp, who: &Caller, project: Option<String>) -> Result<Option<String>> {
        let Some(project) = project.filter(|p| !p.trim().is_empty()) else { return Ok(None) };
        let slug = projects::require_visible(app, who, project.trim().trim_start_matches("project:"))?;
        if !who.in_scope(Some(&slug)) {
            return Err(Error::forbidden("This key has no access to that project."));
        }
        Ok(Some(slug))
    }

    async fn check_limit(&self, app: &SharedApp, who: &Caller, place: &Place) -> Result<()> {
        match self.is_in_limit(app, who, place).await {
            true => Ok(()),
            false => Err(Error::forbidden("This key has no access to that target.")),
        }
    }

    async fn list_captains(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        let routed = self.routed_places(app, who).await?;
        let captains = self.captains(app).await?;
        let mut shown = vec![];
        for c in captains.iter() {
            if !self.is_in_limit(app, who, &Place::new("captain", &c.id)).await {
                continue;
            }
            shown.push(json!({
                "id": c.id, "name": c.name, "title": c.title,
                "description": c.description.as_ref().map(|d| util::clip(d, 200)), "project_id": c.project_id,
                "status": c.status, "crew": c.crew, "needs_you": c.needs_you,
                "routed": routed.iter().any(|p| p.kind == "captain" && p.id == c.id),
            }));
        }
        Ok(json!({"captains": shown}))
    }

    async fn list_threads(&self, app: &SharedApp, who: &Caller, a: ListArgs) -> Result<Value> {
        let limit = a.limit.unwrap_or(10);
        if !(1..=30).contains(&limit) {
            return Err(Error::invalid("Use a limit from 1 to 30."));
        }
        let limit = limit as usize;
        let project = self.project_arg(app, who, a.project)?;
        let scope = a.scope.as_deref().unwrap_or("delegated");
        let threads = match scope {
            "delegated" => self.delegated(app, who, project.as_deref(), limit).await?,
            "captain" => {
                let captain = self.captain_or_routed(app, who, a.captain.as_deref(), project.as_deref()).await?;
                self.check_limit(app, who, &Place::new("captain", &captain.id)).await?;
                if !who.owner {
                    self.check_routed(app, who, &Place::new("captain", &captain.id)).await?;
                }
                rows(&self.get(app, &format!("/captains/{}/crew", captain.id), &[]).await?, limit)
            }
            "project" => {
                let id = self.capy_project(app, who, project.as_deref())?;
                self.check_limit(app, who, &Place::new("project", &id)).await?;
                if !who.owner && project.is_none() {
                    self.check_routed(app, who, &Place::new("project", &id)).await?;
                }
                let count = limit.to_string();
                rows(&self.get(app, "/threads", &[("projectId", &id), ("limit", &count)]).await?, limit)
            }
            _ => return Err(Error::invalid("Use one of these as scope: delegated, captain, project.")),
        };
        Ok(json!({"scope": scope, "threads": threads}))
    }

    async fn check_routed(&self, app: &SharedApp, who: &Caller, place: &Place) -> Result<()> {
        match self.routed_places(app, who).await?.contains(place) {
            true => Ok(()),
            false => Err(Error::forbidden("No route of yours leads there.")),
        }
    }

    /// The Capy project linked to a crabwire project, else the one a route names.
    fn capy_project(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<String> {
        let linked = match project {
            Some(slug) => projects::get(app, slug)?.and_then(|p| p["links"][LINK_KEY].as_str().map(str::to_string)),
            None => None,
        };
        let routed = || self.routed(app, Some(&who.agent), project).filter(|p| p.kind == "project").map(|p| p.id);
        let id = linked.or_else(routed).ok_or_else(|| {
            Error::invalid("No Capy project is linked here. Set links.capy_project of the project first.")
        })?;
        match recognise(&id) {
            Some((kind, id)) if kind == "project" => Ok(id),
            _ => Err(Error::invalid("The linked Capy project is not a project_... id.")),
        }
    }

    async fn delegated(
        &self,
        app: &SharedApp,
        who: &Caller,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let mut found = vec![];
        for f in store::newest(app, self.name(), 1000)? {
            let Ok(c) = conversations::readable(app, who, &f.handle) else { continue };
            if project.is_some() && c.project.as_deref() != project {
                continue;
            }
            found.push((f, c));
            if found.len() == limit {
                break;
            }
        }
        let row = async |(f, c): &(store::Follow, conversations::Conversation)| {
            let thread = f.thread.as_deref().unwrap_or_default();
            let mut out = Map::from_iter([
                ("handle".to_string(), json!(f.handle)),
                ("thread_id".into(), json!(thread)),
                ("by".into(), json!(c.owner)),
                ("project".into(), json!(c.project)),
                ("following".into(), json!(f.open)),
            ]);
            match self.thread(app, thread).await {
                Ok(t) => out.extend(overview(&t).into_iter().filter(|(k, _)| k != "id")),
                Err(e) => {
                    out.insert("title".into(), json!(c.title));
                    out.insert("status".into(), json!(f.state.status));
                    out.insert("error".into(), e.text().into());
                }
            }
            out.insert("pull_requests".into(), json!(f.state.pull_requests));
            Value::from(out)
        };
        Ok(join_all(found.iter().map(row)).await)
    }
}

fn rows(page: &Value, limit: usize) -> Vec<Value> {
    let row = |t: &Value| {
        let mut out = Map::from_iter([("thread_id".to_string(), t["id"].clone())]);
        out.extend(overview(t).into_iter().filter(|(k, _)| k != "id"));
        Value::from(out)
    };
    list(page).iter().take(limit).map(row).collect()
}
