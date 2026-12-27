//! Board and projects (section 3).

use super::{Answer, Body, Failure, agents as rows, local_url, messages::Names, registrant, routing};
use crate::{
    Result,
    app::SharedApp,
    blocks::{claude_routine, grok_routine},
    core::{agents, audit, chat, conversations, memory, messaging, modes, pairing, projects, routes as table, status},
    http::login::Owner,
    text,
    types::{Caller, Target},
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};

type App = State<SharedApp>;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/board", get(board))
        .route("/api/projects", get(all_projects).post(add_project))
        .route("/api/projects/{slug}", get(project).delete(delete_project))
        .route("/api/board/projects/{slug}", get(project))
}

// ---- What the board is drawn from ----

struct Snapshot<'a> {
    app: &'a SharedApp,
    names: Names,
    targets: Vec<Target>,
    routes: Vec<Value>,
    routines: Vec<Value>,
    keys: Vec<pairing::KeyRecord>,
    /// Rows of `modes_status`: channels and repositories.
    places: Vec<Value>,
    open: Vec<conversations::Conversation>,
    /// Names of all agents.
    known: BTreeSet<String>,
}

impl<'a> Snapshot<'a> {
    async fn load(app: &'a SharedApp, who: &Caller) -> Result<Self> {
        let mut routines = claude_routine::console_rows(app)?;
        routines.extend(grok_routine::console_rows(app)?);
        let mut open = conversations::roots(app)?;
        open.retain(|c| c.open);
        Ok(Self {
            app,
            names: Names::load(app).await?,
            targets: routing::listed(app).await?.0,
            routes: table::list(app)?,
            routines,
            keys: pairing::keys(app, false)?,
            places: modes::status(app, who)?["spaces"].as_array().cloned().unwrap_or_default(),
            open,
            known: agents::known(app)?.into_iter().collect(),
        })
    }

    fn block_kind(&self, block: &str) -> String {
        self.app.block(block).map_or(block.to_string(), |b| b.cfg().kind.clone())
    }

    // ---- Items ----

    fn agent(&self, name: &str) -> Value {
        let mut out = item(&format!("agent:{name}"), &agents::label(self.app, name), name);
        let known = self.names.get(&format!("agent:{name}"));
        if let Some(url) = known.and_then(|t| local_url(self.app, t.avatar_url.as_deref())) {
            out["avatar_url"] = url.into();
        }
        out
    }

    /// The item for an address, whether or not the target exists now.
    fn target(&self, address: &str) -> Value {
        if let Some(agent) = address.strip_prefix("agent:") {
            return self.agent(agent);
        }
        let Some(t) = self.names.get(address) else {
            let mut parts = address.splitn(3, ':');
            let block = parts.next().unwrap_or_default();
            return item(address, parts.last().unwrap_or(address), &self.block_kind(block));
        };
        let mut out = item(&t.address, text::unframe(&t.name), &self.block_kind(&t.block));
        let extra = |key: &str| t.extra.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        if let Some(url) = local_url(self.app, t.avatar_url.as_deref()) {
            out["avatar_url"] = url.into();
        }
        if t.kind == "session" {
            let harness = extra("harness").unwrap_or(&t.kind);
            out["kind"] = harness.into();
            out["session"] = json!({"harness": harness, "detail": extra("detail").map(text::unframe)});
        }
        out
    }

    /// Who placed something, from the stored name.
    fn by(&self, name: Option<&str>) -> Result<Value> {
        let Some(name) = name.filter(|n| !n.is_empty()) else { return Ok(Value::Null) };
        let identity = registrant(self.app, name)?;
        let mut out = match (name, identity["kind"].as_str()) {
            ("config", _) => item("config", "Configuration file", "config"),
            (_, Some("owner")) => item("owner", "Owner", "owner"),
            (_, Some("agent" | "delegate")) => self.agent(name.rsplit(':').next().unwrap_or(name)),
            _ => item(name, identity["name"].as_str().unwrap_or(name), "service"),
        };
        out["identity"] = identity;
        Ok(out)
    }

    // ---- Agents ----

    /// From the last test; a routine that lacks its id or token was not tested.
    fn routine_state(row: &Value) -> &'static str {
        match row["status"].as_str().unwrap_or_default() {
            s if s.starts_with("tested") => "on",
            s if s.starts_with("failed") => "fault",
            _ => "off",
        }
    }

    /// State and role of what a route leads to.
    fn reached(&self, address: &str) -> Result<(Value, &'static str)> {
        if let Some(agent) = address.strip_prefix("agent:") {
            return Ok((if agents::is_known(self.app, agent)? { "on" } else { "off" }.into(), "agent"));
        }
        if let Some(row) = self.routines.iter().find(|r| r["address"] == address) {
            return Ok((Self::routine_state(row).into(), "routine"));
        }
        let mut parts = address.split(':');
        let (block, kind) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let role = match kind {
            "routine" => "routine",
            "captain" => "captain",
            "dot" => "dot",
            "project" => "project",
            "thread" => "thread",
            "session" => "session",
            "channel" => "channel",
            "out" | "outbound" => "out",
            _ => "destination",
        };
        let state = match (rows::online(self.app, block), self.names.get(address)) {
            (false, _) => "off".into(),
            (true, Some(_)) => "on".into(),
            (true, None) => Value::Null,
        };
        Ok((state, role))
    }

    /// Agents that wrote a note of the project, or a message in it, or got one.
    fn active(&self, slug: &str) -> Result<Vec<String>> {
        let mut names = memory::writers(self.app, &format!("project:{slug}"))?;
        names.extend(conversations::correspondents(self.app, slug)?);
        names.retain(|name| name != "owner" && self.known.contains(name));
        Ok(names.into_iter().collect())
    }

    /// The agents of a project, or those without one. Routes win over keys.
    fn agents(&self, project: Option<&str>) -> Result<Vec<Value>> {
        let mine = |v: &Value| v.as_str() == project;
        // Addresses that have an item.
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out = vec![];
        let mut add = |mut item: Value, role: &str, state: Value, by: Value, at: Value| {
            item["role"] = role.into();
            item["state"] = state;
            item["by"] = by;
            item["at"] = at;
            out.push(item);
        };
        for r in self.routes.iter().filter(|r| mine(&r["project"])) {
            let address = routing::target_of(r).2;
            if !seen.insert(address.clone()) {
                continue;
            }
            let (state, role) = self.reached(&address)?;
            add(self.target(&address), role, state, self.by(r["updated_by"].as_str())?, r["updated_at"].clone());
        }
        for k in self.keys.iter().filter(|k| k.key.project.as_deref() == project) {
            if seen.insert(format!("agent:{}", k.key.agent)) {
                let (by, at) = (self.by(Some(&k.created_by))?, util::iso(k.created_at).into());
                add(self.agent(&k.key.agent), "MCP client", Value::Null, by, at);
            }
        }
        if project.is_none() {
            for r in &self.routines {
                let agent = r["agent"].as_str().unwrap_or_default();
                if !agent.is_empty() && seen.insert(format!("agent:{agent}")) {
                    let by = r["created_by"].as_str().or((r["source"] == "config").then_some("config"));
                    add(
                        self.agent(agent),
                        "agent",
                        Self::routine_state(r).into(),
                        self.by(by)?,
                        r["created_at"].clone(),
                    );
                }
            }
            let routed: BTreeSet<String> = self.routes.iter().map(|r| routing::target_of(r).2).collect();
            for t in &self.targets {
                let placed = t.project.is_some() || routed.contains(&t.address) || seen.contains(&t.address);
                if placed || !matches!(t.kind.as_str(), "captain" | "dot" | "session") {
                    continue;
                }
                let (state, role) = self.reached(&t.address)?;
                let extra = |key: &str| t.extra.get(key).cloned().unwrap_or_default();
                let by = self.by(extra("created_by").as_str())?;
                add(self.target(&t.address), role, state, by, extra("created_at"));
            }
        }
        // A target can also belong to a project by itself.
        for t in self.targets.iter().filter(|t| project.is_some() && t.project.as_deref() == project) {
            if matches!(t.kind.as_str(), "captain" | "dot" | "session") && !seen.contains(&t.address) {
                let (state, role) = self.reached(&t.address)?;
                add(self.target(&t.address), role, state, Value::Null, Value::Null);
            }
        }
        if let Some(slug) = project {
            for name in self.active(slug)? {
                if seen.insert(format!("agent:{name}")) {
                    add(self.agent(&name), "active", Value::Null, Value::Null, Value::Null);
                }
            }
        }
        Ok(out)
    }

    // ---- Sources ----

    /// Chats of a project, or of none. A row without a channel is the default of a whole space.
    fn channels(&self, project: Option<&str>) -> impl Iterator<Item = &Value> {
        let is_chat = |r: &Value| r["kind"] != "repo" && r["channel"].as_str().is_some_and(|c| !c.is_empty());
        self.places.iter().filter(move |r| is_chat(r) && r["project"].as_str() == project)
    }

    fn channel(&self, row: &Value) -> Value {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let (block, space, channel) = (text("block"), text("space"), text("channel"));
        let label = match (text("name"), row["kind"].as_str()) {
            ("", _) => channel.to_string(),
            (name, Some("channel")) => format!("#{}", name.trim_start_matches('#')),
            (name, _) => name.to_string(),
        };
        let mut out = item(&format!("{block}:{space}:{channel}"), &label, &self.block_kind(block));
        out["detail"] = space.into();
        out
    }

    fn direct(&self, block: &str, space: &str) -> Value {
        let mut out = item(&format!("{block}:{space}:dm"), "Direct messages", &self.block_kind(block));
        out["detail"] = space.into();
        out
    }

    fn repos(&self, project: Option<&str>) -> Vec<(String, String)> {
        let of_project = self.places.iter().filter(|r| r["kind"] == "repo" && r["project"].as_str() == project);
        let pair = |r: &Value| Some((r["block"].as_str()?.to_string(), r["name"].as_str()?.to_string()));
        of_project.filter_map(pair).collect()
    }

    fn sources(&self, project: &Value) -> Vec<Value> {
        let slug = project["slug"].as_str();
        let mut out: Vec<Value> = self.channels(slug).map(|r| self.channel(r)).collect();
        out.extend(self.direct_spaces(slug));
        let mut repos: Vec<(String, Vec<String>)> = vec![];
        let linked = project["links"]["repos"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let github = self.app.blocks().iter().find(|(_, b)| b.cfg().kind == "github").map(|(n, _)| n.clone());
        let linked = linked.filter_map(|repo| Some((github.clone()?, repo.to_string())));
        for (block, repo) in self.repos(slug).into_iter().chain(linked) {
            let list = match repos.iter_mut().position(|(b, _)| *b == block) {
                Some(i) => &mut repos[i].1,
                None => {
                    repos.push((block, vec![]));
                    let last = repos.len() - 1;
                    &mut repos[last].1
                }
            };
            if !list.iter().any(|r| r.eq_ignore_ascii_case(&repo)) {
                list.push(repo);
            }
        }
        for (block, list) in repos {
            let label = if list.len() == 1 { "1 repo".into() } else { format!("{} repos", list.len()) };
            let mut one = item(&block, &label, &self.block_kind(&block));
            one["detail"] = list.join(", ").into();
            out.push(one);
        }
        out
    }

    /// Direct messages of spaces that are mapped to this project, or to none.
    fn direct_spaces(&self, project: Option<&str>) -> Vec<Value> {
        let mut out: Vec<Value> = vec![];
        for cfg in self.app.cfg.blocks() {
            if !chat::has_direct_messages(self.app, &cfg.name) {
                continue;
            }
            let spaces = chat::space_list(self.app, &cfg.name).into_iter();
            let here = spaces.filter(|s| s.project.as_deref() == project);
            out.extend(here.map(|s| self.direct(&cfg.name, &s.label)));
        }
        out
    }

    fn unassigned(&self) -> Result<Vec<Value>> {
        let mut out: Vec<Value> = self.channels(None).map(|r| self.channel(r)).collect();
        out.extend(self.direct_spaces(None));
        for (block, repo) in self.repos(None) {
            let mut one = item(&format!("{block}:{repo}"), &repo, &self.block_kind(&block));
            one["short_label"] = repo.rsplit('/').next().into();
            out.push(one);
        }
        out.extend(self.agents(None)?);
        Ok(out)
    }

    // ---- Projects ----

    fn project(&self, p: &Value) -> Result<Value> {
        let scope = p["scope"].as_str().unwrap_or_default();
        let open = self.open.iter().filter(|c| p["slug"] == json!(c.project)).count();
        Ok(json!({
            "slug": p["slug"], "name": p["name"], "scope": scope, "archived": p["archived"],
            "created_at": p["created_at"], "turn_cap": messaging::turn_cap(self.app),
            "memory_count": memory::count(self.app, scope)?, "open_count": open,
        }))
    }

    /// The project's routes, then those that follow from its chat channels.
    fn project_routes(&self, slug: &str) -> Result<Vec<Value>> {
        let mut out = vec![];
        for r in self.routes.iter().filter(|r| r["project"] == slug) {
            let from = match r["agent"].as_str() {
                Some(agent) => self.agent(agent),
                None => item("any-agent", "Any agent", "any"),
            };
            let address = routing::target_of(r).2;
            out.push(json!({
                "id": r["id"], "from": from, "to": self.target(&address), "direction": "route",
                "by": self.by(r["updated_by"].as_str())?, "at": r["updated_at"], "state": self.reached(&address)?.0,
                "delivery": r["defaults"]["delivery"],
            }));
        }
        let own = table::resolve(self.app, None, Some(slug), None)?.to;
        for row in self.channels(Some(slug)).filter(|r| r["mode"] != "off") {
            let set = row["target"].as_str();
            let address = set.map(|t| self.names.find(t).map_or(t, |t| t.address.as_str())).or(own.as_deref());
            let Some(address) = address else { continue };
            let (source, target) = (self.channel(row), self.target(address));
            let (from, to) = (source["id"].as_str().unwrap_or_default(), target["id"].as_str().unwrap_or_default());
            let state = self.reached(address)?.0;
            let derived = |id: String, from: &Value, to: &Value, direction: &str| {
                json!({
                    "id": id, "from": from, "to": to, "direction": direction, "by": null, "at": null, "state": state,
                    "delivery": null,
                })
            };
            out.push(derived(format!("listen:{from}:{to}"), &source, &target, "route"));
            // Watched channels are only read.
            if row["mode"] != "watch" {
                out.push(derived(format!("reply:{to}:{from}"), &target, &source, "reply"));
            }
        }
        Ok(out)
    }

    fn open_conversations(&self, slug: &str) -> Vec<Value> {
        let mine = self.open.iter().filter(|c| c.project.as_deref() == Some(slug)).take(5);
        mine.map(|c| {
            let title = c.title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or("Conversation");
            json!({
                "handle": c.handle, "endpoint": self.target(c.target.as_deref().unwrap_or(&c.destination)),
                "title": title, "at": util::iso(c.updated_at),
            })
        })
        .collect()
    }
}

fn item(id: &str, label: &str, kind: &str) -> Value {
    json!({"id": id, "label": label, "kind": kind, "short_label": null, "detail": null})
}

/// The last 5 audit rows about a project: changes of its routes, its conversations, and redeemed keys.
fn history(app: &SharedApp, slug: &str) -> Result<Vec<Value>> {
    const PAGE: u32 = 200;
    const PAGES: usize = 10;
    let all = pairing::keys(app, true)?;
    let keys: BTreeSet<&str> =
        all.iter().filter(|k| k.key.project.as_deref() == Some(slug)).map(|k| k.key.id.as_str()).collect();
    let about = format!(", project {slug}");
    let mut in_project: HashMap<String, bool> = HashMap::new();
    let (mut out, mut before) = (vec![], None);
    for _ in 0..PAGES {
        let rows = audit::list(app, &audit::Filter { before_id: before, limit: PAGE, ..Default::default() })?;
        for r in &rows {
            let detail = r["detail"].as_str().unwrap_or_default();
            let mut hit = match r["action"].as_str().unwrap_or_default() {
                "route_set" | "route_remove" | "auto_route" => detail.ends_with(&about),
                "connect_redeem" => keys.contains(detail),
                _ => false,
            };
            if let (false, Some(handle)) = (hit, r["conversation"].as_str()) {
                hit = match in_project.get(handle) {
                    Some(known) => *known,
                    None => {
                        let found = conversations::get(app, handle)?;
                        let mine = found.is_some_and(|c| c.project.as_deref() == Some(slug));
                        *in_project.entry(handle.into()).or_insert(mine)
                    }
                };
            }
            if hit {
                let by = r["source"].as_str().filter(|s| !s.is_empty());
                out.push(json!({
                    "id": r["id"], "at": r["at"], "action": r["action"], "by": by, "destination": r["destination"],
                    "outcome": r["outcome"],
                }));
            }
            if out.len() == 5 {
                return Ok(out);
            }
        }
        before = rows.last().and_then(|r| r["id"].as_i64());
        if rows.len() < PAGE as usize {
            break;
        }
    }
    Ok(out)
}

// ---- Endpoints ----

async fn board(State(app): App, owner: Owner) -> Answer {
    let all = Snapshot::load(&app, &owner.caller()).await?;
    let mut rows = vec![];
    for p in projects::all(&app, false)? {
        let mut row = all.project(&p)?;
        row["sources"] = all.sources(&p).into();
        row["agents"] = all.agents(p["slug"].as_str())?.into();
        rows.push(row);
    }
    Ok(Json(json!({
        "runtime": {
            "mcp_url": app.cfg.public_url().map(|base| format!("{base}/mcp")), "online": true,
            "host": crate::companion::client::hostname(), "version": status::version(&app),
            "uptime_seconds": (util::now() - app.started_at).max(0.0) as u64,
        },
        "projects": rows, "unassigned": all.unassigned()?,
    })))
}

async fn project(State(app): App, owner: Owner, Path(slug): Path<String>) -> Answer {
    let missing = || Failure::new(404, "project not found");
    if !projects::valid_slug(&slug) {
        return Err(missing());
    }
    let p = projects::get(&app, &slug)?.ok_or_else(missing)?;
    let all = Snapshot::load(&app, &owner.caller()).await?;
    let linked = p["links"]["claude_project"].as_str();
    let linked = linked.filter(|n| n.chars().count() <= 120 && !n.contains(char::is_control));
    Ok(Json(json!({
        "project": all.project(&p)?, "agents": all.agents(Some(&slug))?, "claude_project": linked, "routes": all.project_routes(&slug)?,
        "conversations": all.open_conversations(&slug), "history": history(&app, &slug)?,
        "memory": memory::recent(&app, p["scope"].as_str().unwrap_or_default(), 4)?,
    })))
}

/// References only: an address could carry a credential.
fn is_safe(value: &str) -> bool {
    !value.is_empty() && !value.contains("://") && !value.contains(char::is_control)
}

fn safe_links(links: &Value) -> Map<String, Value> {
    let keep = |(key, value): (&String, &Value)| {
        let value = match value {
            Value::String(s) if is_safe(s) => value.clone(),
            Value::Array(list) => list.iter().filter(|v| v.as_str().is_some_and(is_safe)).cloned().collect(),
            _ => return None,
        };
        Some((key.clone(), value))
    };
    links.as_object().into_iter().flatten().filter_map(keep).collect()
}

async fn all_projects(State(app): App, owner: Owner) -> Answer {
    let places = modes::status(&app, &owner.caller())?;
    let (mut rows, mut systems) = (vec![], vec![]);
    for p in projects::all(&app, true)? {
        let links = safe_links(&p["links"]);
        let mut names = Map::new();
        for (key, value) in &links {
            let system = key.strip_suffix("_project").unwrap_or(key).replace('_', " ");
            let list = value.as_array().map(|l| l.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "));
            names.insert(system, list.or(value.as_str().map(str::to_string)).into());
        }
        let is_slack = |r: &&Value| {
            let block = r["block"].as_str().unwrap_or_default();
            r["project"] == p["slug"] && r["channel"] != "" && app.block(block).is_ok_and(|b| b.cfg().kind == "slack")
        };
        let channels = places["spaces"].as_array().into_iter().flatten().filter(is_slack);
        let channels: Vec<&str> = channels
            .filter_map(|r| [&r["name"], &r["channel"]].into_iter().find_map(|v| v.as_str().filter(|s| is_safe(s))))
            .collect();
        if !channels.is_empty() {
            names.insert("slack channels".into(), channels.join(", ").into());
        }
        systems.push(json!({"slug": p["slug"], "systems": names}));
        let mut row = Map::new();
        for key in ["slug", "scope", "name", "description", "archived", "private", "created_at", "updated_at"] {
            row.insert(key.into(), p[key].clone());
        }
        row.insert("links".into(), links.into());
        rows.push(Value::Object(row));
    }
    Ok(Json(json!({"projects": rows, "systems": systems})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
    name: String,
}

/// The slug a name gives: `Trip to Porto!` is `trip-to-porto`. None when nothing usable is left.
fn slug_of(name: &str) -> Option<String> {
    let words: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut slug = words.join("-");
    slug.truncate(48);
    let slug = slug.trim_end_matches('-');
    projects::valid_slug(slug).then(|| slug.to_string())
}

/// A name without a usable slug, such as one in another script, gets a numbered one.
async fn delete_project(State(app): App, owner: Owner, Path(slug): Path<String>) -> Answer {
    projects::delete(&app, &owner.caller(), &slug).map_err(|e| match e.status {
        404 => Failure::new(404, "project not found"),
        _ => e.into(),
    })?;
    Ok(Json(json!({"deleted": slug})))
}

async fn add_project(State(app): App, owner: Owner, Body(new): Body<New>) -> Answer {
    let slug = match slug_of(&new.name) {
        Some(slug) => slug,
        None => {
            let taken: BTreeSet<String> =
                projects::all(&app, true)?.iter().filter_map(|p| p["slug"].as_str().map(str::to_string)).collect();
            (1..).map(|n| format!("project-{n}")).find(|slug| !taken.contains(slug)).unwrap_or_default()
        }
    };
    let made = projects::create(&app, &owner.caller(), &slug, &new.name, "", Value::Null, false);
    Ok(Json(json!({"slug": made.map_err(Failure::refused("project_not_created"))?["slug"]})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_states_follow_the_last_test() {
        for (status, want) in [
            ("tested", "on"),
            ("tested (last success: 2030-01-01T00:00:00Z)", "on"),
            ("failed: HTTP 503 (last success: 2030-01-01T00:00:00Z)", "fault"),
            ("untested", "off"),
            ("no token", "off"),
        ] {
            assert_eq!(Snapshot::routine_state(&json!({"status": status})), want, "{status}");
        }
    }
}
