//! Captains and projects of the workspace: listing, names, project matching and the section for `context_pack`.

use super::{
    Hub, LINK_KEY,
    api::{Failure, list},
    config::{self, Place},
    lock,
    read::{overview, question},
    store,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{conversations, projects},
    types::*,
    util,
};
use serde_json::{Map, Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const FRESH: Duration = Duration::from_secs(60);
const MAX_PAGES: usize = 20;
/// A context pack must not wait long for a digest.
const DIGEST_TIMEOUT: Duration = Duration::from_secs(8);
const DIGEST_CHARS: usize = 2500;

#[derive(Debug, Clone, Default)]
pub(super) struct Captain {
    /// Also the id of the Captain's own thread.
    pub id: String,
    pub name: String,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub code: Option<String>,
    pub description: Option<String>,
    pub project_id: Option<String>,
    pub status: Option<String>,
    pub crew: u64,
    pub needs_you: bool,
    pub avatar: Option<String>,
    /// Lowercased and sorted.
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Project {
    pub id: String,
    pub name: String,
    pub code: Option<String>,
    pub repos: Vec<String>,
}

pub(super) struct Listing {
    at: Instant,
    captains: Arc<Vec<Captain>>,
    projects: Arc<Vec<Project>>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn repos(v: &Value) -> Vec<String> {
    let name = |r: &Value| r["repoFullName"].as_str().or(r.as_str()).map(str::to_lowercase);
    let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(name).collect();
    out.sort_unstable();
    out.dedup();
    out
}

impl Project {
    fn parse(v: &Value) -> Option<Self> {
        let id = text(&v["id"])?;
        Some(Self {
            name: text(&v["name"]).unwrap_or_else(|| id.clone()),
            code: text(&v["code"]),
            repos: repos(&v["repos"]),
            id,
        })
    }
    fn slugs(&self) -> Vec<String> {
        slugs([Some(&self.name), self.code.as_ref()])
    }
}

impl Captain {
    fn parse(v: &Value, projects: &[Project]) -> Option<Self> {
        if v["archived"] == true || v["status"] == "archived" {
            return None;
        }
        let id = text(&v["id"])?;
        let project_id = text(&v["projectId"]);
        let title = text(&v["title"]);
        let mut own = repos(&v["repos"]);
        if own.is_empty() {
            own = projects
                .iter()
                .find(|p| Some(&p.id) == project_id.as_ref())
                .map(|p| p.repos.clone())
                .unwrap_or_default();
        }
        let image = ["image", "url"].iter().find_map(|k| text(&v["avatar"][*k])).or_else(|| text(&v["avatarUrl"]));
        Some(Self {
            name: text(&v["name"]).or_else(|| title.clone()).unwrap_or_else(|| id.clone()),
            title,
            slug: text(&v["slug"]).or_else(|| text(&v["alias"])),
            code: text(&v["code"]),
            description: text(&v["description"]),
            project_id,
            status: text(&v["status"]),
            crew: v["crewCount"].as_u64().unwrap_or(0),
            needs_you: v["needsYou"] == true || v["crewNeedsYou"].as_u64().unwrap_or(0) > 0,
            avatar: image.filter(|url| url.starts_with("https://")),
            repos: own,
            id,
        })
    }
    pub fn slugs(&self) -> Vec<String> {
        slugs([self.slug.as_ref(), Some(&self.name), self.code.as_ref()])
    }
    fn is_called(&self, name: &str) -> bool {
        let names = [self.slug.as_ref(), self.code.as_ref(), Some(&self.name), self.title.as_ref()];
        names.into_iter().flatten().any(|n| n.to_lowercase() == name.to_lowercase())
            || self.slugs().iter().any(|s| *s == name.to_lowercase())
    }
}

fn slugs<const N: usize>(names: [Option<&String>; N]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for slug in names.into_iter().flatten().map(|n| util::slugify(n)) {
        if !slug.is_empty() && !out.contains(&slug) {
            out.push(slug);
        }
    }
    out
}

impl Hub {
    /// Captains that are not archived, and projects; asked for again after a minute.
    async fn listing(&self, app: &SharedApp) -> Result<(Arc<Vec<Captain>>, Arc<Vec<Project>>), Failure> {
        if let Some(l) = lock(&self.listing).as_ref().filter(|l| l.at.elapsed() < FRESH) {
            return Ok((l.captains.clone(), l.projects.clone()));
        }
        let (captains, projects) =
            tokio::join!(self.captain_pages(app), self.get(app, "/projects", &[("limit", "100")]));
        let (captains, complete) = (captains?, projects.is_ok());
        // Captains are of use without the projects, but such a listing is not kept.
        let projects = projects.unwrap_or_else(|f| {
            tracing::warn!("Capy projects not listed: {}", f.text());
            Value::Null
        });
        let projects: Vec<Project> = list(&projects).iter().filter_map(Project::parse).collect();
        let captains: Vec<Captain> = captains.iter().filter_map(|c| Captain::parse(c, &projects)).collect();
        let (captains, projects) = (Arc::new(captains), Arc::new(projects));
        if complete {
            let fresh = Listing { at: Instant::now(), captains: captains.clone(), projects: projects.clone() };
            *lock(&self.listing) = Some(fresh);
        }
        Ok((captains, projects))
    }

    async fn captain_pages(&self, app: &SharedApp) -> Result<Vec<Value>, Failure> {
        let (mut items, mut cursor) = (vec![], None::<String>);
        for _ in 0..MAX_PAGES {
            let mut query = vec![("limit", "50")];
            query.extend(cursor.as_deref().map(|c| ("cursor", c)));
            let page = self.get(app, "/captains", &query).await?;
            items.extend(list(&page));
            let next = text(&page["cursor"]);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(items)
    }

    /// The Captain with this id, or the only one called so.
    pub async fn captain(&self, app: &SharedApp, name: &str) -> Result<Captain> {
        let (captains, _) = self.listing(app).await?;
        if let Some(found) = captains.iter().find(|c| c.id == name) {
            return Ok(found.clone());
        }
        let found: Vec<&Captain> = captains.iter().filter(|c| c.is_called(name)).collect();
        let shown = |l: &[&Captain]| l.iter().map(|c| format!("{} ({})", c.name, c.id)).collect::<Vec<_>>().join(", ");
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(Error::not_found("No Capy Captain has this name. Call targets or capy_captains to see them.")),
            many => Err(Error::invalid(format!("Several Captains have this name: {}. Use an id.", shown(many)))),
        }
    }

    /// The Captain a tool means: the named one, else the routed one, else the only one.
    pub async fn captain_or_routed(
        &self,
        app: &SharedApp,
        who: &Caller,
        name: Option<&str>,
        project: Option<&str>,
    ) -> Result<Captain> {
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            let id = Place::parse(self.name(), name).filter(|p| p.kind != "project").map(|p| p.id);
            return self.captain(app, id.as_deref().unwrap_or(name)).await;
        }
        if let Some(place) = self.routed(app, Some(&who.agent), project).filter(|p| p.kind == "captain") {
            return self.captain(app, &place.id).await;
        }
        match self.listing(app).await?.0.as_slice() {
            [only] => Ok(only.clone()),
            _ => Err(Error::invalid("No route names a Captain here. Pass captain.")),
        }
    }

    pub async fn captains(&self, app: &SharedApp) -> Result<Arc<Vec<Captain>>> {
        Ok(self.listing(app).await?.0)
    }

    pub async fn targets(&self, app: &SharedApp) -> Result<Vec<Target>> {
        if self.settings.read_key(app).is_none() {
            return Ok(vec![]);
        }
        let (captains, capy_projects) = self.listing(app).await?;
        let linked = projects::all(app, false)?;
        let own = |id: Option<&str>| {
            let mut same = linked.iter().filter(|p| id.is_some() && p["links"][LINK_KEY].as_str() == id);
            same.next().filter(|_| same.next().is_none()).and_then(|p| text(&p["slug"]))
        };
        // A name that several Captains share leads to none of them; sending to it lists them.
        let shared = |slug: &String| captains.iter().filter(|c| c.slugs().contains(slug)).count() > 1;
        let captain = |c: &Captain| {
            let mut slugs = c.slugs();
            slugs.retain(|s| !shared(s));
            if slugs.is_empty() {
                slugs.push(util::slugify(&c.id));
            }
            let extra = [("repos", json!(c.repos)), ("status", json!(c.status)), ("project_id", json!(c.project_id))];
            Target {
                kind: "captain".into(),
                id: c.id.clone(),
                name: c.name.clone(),
                slugs,
                project: own(c.project_id.as_deref()),
                avatar_url: c.avatar.clone().filter(|_| self.settings.avatars),
                extra: extra.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.to_string(), v)).collect(),
                ..Default::default()
            }
        };
        let project = |p: &Project| Target {
            kind: "project".into(),
            id: p.id.clone(),
            name: p.name.clone(),
            slugs: p.slugs(),
            project: own(Some(&p.id)),
            extra: Map::from_iter([("repos".to_string(), json!(p.repos))]),
            ..Default::default()
        };
        Ok(captains.iter().map(captain).chain(capy_projects.iter().map(project)).collect())
    }

    /// The id of a Capy project given by id, name or code.
    pub async fn project_id(&self, app: &SharedApp, name: &str) -> Result<String> {
        if let Some((kind, id)) = config::recognise(name)
            && kind == "project"
        {
            return Ok(id);
        }
        let (_, all) = self.listing(app).await?;
        let named = |p: &&Project| {
            p.id == name || p.name.eq_ignore_ascii_case(name) || p.slugs().contains(&name.to_lowercase())
        };
        let found: Vec<&Project> = all.iter().filter(named).collect();
        match found.as_slice() {
            [one] => Ok(one.id.clone()),
            [] => Err(Error::not_found("Capy has no project of this name.")),
            _ => Err(Error::invalid("Several Capy projects have this name. Use the project_... id.")),
        }
    }

    /// Finds the Capy project with the same repositories, else the same name, and the Captain that works on it.
    pub async fn match_project(&self, app: &SharedApp, project: &Value) -> Result<Option<Value>> {
        if self.settings.read_key(app).is_none() {
            return Ok(None);
        }
        let (captains, all) = self.listing(app).await?;
        let wanted = repos(&project["links"]["repos"]);
        let names: Vec<String> =
            ["slug", "name"].iter().filter_map(|k| project[*k].as_str()).map(util::slugify).collect();
        let called = |slugs: Vec<String>| slugs.iter().any(|s| names.contains(s));

        let exact: Vec<&Project> = all.iter().filter(|p| !wanted.is_empty() && p.repos == wanted).collect();
        let wider = || all.iter().filter(|p| !wanted.is_empty() && wanted.iter().all(|r| p.repos.contains(r)));
        let (mut found, mut by) = (if exact.is_empty() { wider().collect() } else { exact }, "repo");
        if found.is_empty() {
            (found, by) = (all.iter().filter(|p| called(p.slugs())).collect(), "name");
        }
        // The same repositories in several projects: the name decides, if it can.
        let same: Vec<&Project> = found.iter().copied().filter(|p| called(p.slugs())).collect();
        if let [one] = same.as_slice() {
            found = vec![*one];
        }

        let mut out = json!({});
        let choice = |id: &str, name: &str| json!({"id": id, "name": name});
        match found.as_slice() {
            [one] => {
                out["link"] = json!({LINK_KEY: {"value": one.id, "name": one.name, "matched_by": by}});
            }
            [] => {}
            many => {
                let rows: Value = many.iter().map(|p| choice(&p.id, &p.name)).collect();
                out["candidates"] = json!({LINK_KEY: rows});
            }
        }
        let linked = text(&project["links"][LINK_KEY]).or_else(|| match found.as_slice() {
            [one] => Some(one.id.clone()),
            _ => None,
        });
        let mut crew: Vec<&Captain> = captains.iter().filter(|c| linked.is_some() && c.project_id == linked).collect();
        if crew.len() != 1 {
            let pool: Vec<&Captain> = if crew.is_empty() { captains.iter().collect() } else { crew.clone() };
            let same: Vec<&Captain> = pool.into_iter().filter(|c| called(c.slugs())).collect();
            if !same.is_empty() {
                crew = same;
            }
        }
        match crew.as_slice() {
            [one] => out["route"] = Place::new("captain", &one.id).address(self.name()).into(),
            [] => {}
            many => out["candidates"]["captain"] = many.iter().map(|c| choice(&c.id, &c.name)).collect(),
        }
        Ok(out.as_object().is_some_and(|m| !m.is_empty()).then_some(out))
    }

    /// `{captain_id, file, updated_at, markdown, crew_needs_you, crew_working}`
    pub async fn digest(&self, app: &SharedApp, captain: &Captain, chars: usize, rows: usize) -> Result<Value> {
        let id = config::path_id(&captain.id)?;
        let (digest, crew) =
            futures::try_join!(async { self.get(app, &format!("/captains/{id}/digest"), &[]).await }, async {
                self.get(app, &format!("/captains/{id}/crew"), &[]).await
            },)?;
        let crew = list(&crew);
        let row = |t: &Value| {
            let mut out = Map::from_iter([("thread_id".to_string(), t["id"].clone())]);
            out.extend(overview(t).into_iter().filter(|(k, _)| matches!(k.as_str(), "title" | "status" | "ask")));
            out.retain(|_, v| !v.is_null());
            Value::from(out)
        };
        let asks: Vec<Value> = crew.iter().filter(|t| question(t).is_some()).map(row).collect();
        let working: Vec<Value> = crew.iter().filter(|t| t["status"] == "working").take(rows).map(row).collect();
        let markdown = digest["markdown"].as_str().map(|m| util::clip(m, chars));
        Ok(json!({
            "captain_id": captain.id, "file": digest["path"], "updated_at": digest["updatedAt"], "markdown": markdown,
            "crew_needs_you": asks, "crew_working": working,
        }))
    }

    pub async fn context(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Option<String>> {
        let place = self.routed(app, Some(&who.agent), project);
        let line = |s: &str| util::clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), 200);
        let mut parts = vec![];
        if let Some(place) = &place {
            parts.push(format!("Work for Capy goes to `{}`.", place.address(self.name())));
        }
        let mut open = vec![];
        for f in store::all_open(app, self.name())?.iter().rev() {
            let Ok(c) = conversations::readable(app, who, &f.handle) else { continue };
            if project.is_some() && c.project.as_deref() != project {
                continue;
            }
            let title = line(c.title.as_deref().unwrap_or("untitled"));
            let thread = f.thread.as_deref().unwrap_or("not confirmed");
            open.push(format!("- {}: {title} (thread {thread}, {})", f.handle, c.status));
            if open.len() == 10 {
                break;
            }
        }
        if !open.is_empty() {
            parts.push(format!("Open delegations:\n{}", open.join("\n")));
        }
        if who.owner
            && let Some(place) = place.filter(|p| p.kind == "captain")
            && self.settings.read_key(app).is_some()
        {
            let digest = async {
                let captain = self.captain(app, &place.id).await?;
                Ok::<_, Error>((self.digest(app, &captain, DIGEST_CHARS, 8).await?, captain))
            };
            match tokio::time::timeout(DIGEST_TIMEOUT, digest).await {
                Ok(Ok((digest, captain))) => parts.extend(captain_part(&captain, &digest)),
                Ok(Err(e)) => tracing::warn!("Captain digest not read: {e}"),
                Err(_) => tracing::warn!("Captain digest not read in time"),
            }
        }
        Ok((!parts.is_empty()).then(|| format!("## Capy\n\n{}", parts.join("\n\n"))))
    }
}

fn captain_part(captain: &Captain, digest: &Value) -> Vec<String> {
    let mut parts = vec![];
    if let Some(markdown) = text(&digest["markdown"]) {
        parts.push(format!("Captain {} reports:\n\n{markdown}", captain.name));
    }
    for (title, key) in [("Crew threads that need the owner", "crew_needs_you"), ("Crew at work", "crew_working")] {
        let row = |t: &Value| {
            let name = text(&t["title"]).or_else(|| text(&t["thread_id"])).unwrap_or_default();
            let ask = text(&t["ask"]).filter(|_| key == "crew_needs_you").map(|a| format!(": {}", util::clip(&a, 300)));
            format!("- {}{}", util::clip(&name, 200), ask.unwrap_or_default())
        };
        let rows: Vec<String> = digest[key].as_array().into_iter().flatten().take(8).map(row).collect();
        if !rows.is_empty() {
            parts.push(format!("{title}:\n{}", rows.join("\n")));
        }
    }
    parts
}
