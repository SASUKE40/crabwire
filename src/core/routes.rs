//! Routes: which target `send` uses for an agent and project.

use super::{agents, audit, projects, targets};
use crate::{Error, Result, app::SharedApp, bus::Event, types::*, util};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Tables of this module; idempotent. An empty agent or project stands for "any".
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS routes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    destination TEXT NOT NULL, agent TEXT NOT NULL, project TEXT NOT NULL,
    target TEXT NOT NULL, defaults TEXT NOT NULL, allow_override INTEGER NOT NULL, note TEXT NOT NULL,
    updated_at REAL NOT NULL, updated_by TEXT NOT NULL,
    UNIQUE (destination, agent, project)
);
CREATE TABLE IF NOT EXISTS route_seeds (
    destination TEXT NOT NULL, agent TEXT NOT NULL, project TEXT NOT NULL,
    PRIMARY KEY (destination, agent, project)
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["routes_list", "routes_set", "routes_remove", "routes_resolve"];

/// Destination name of mailbox routes.
const MAILBOX: &str = "agent";

#[derive(Debug, Clone, Default)]
pub struct Resolved {
    /// Route row as JSON, when one matched.
    pub route: Option<Value>,
    /// Address, e.g. `agent:codex` or `capy:captain:cap_12`.
    pub to: Option<String>,
    pub checked: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Route {
    pub id: i64,
    pub destination: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    /// `{"<kind>": "<id>"}`, or `{"agent", "name"}` for a mailbox.
    pub target: Value,
    pub defaults: Value,
    pub allow_override: bool,
    pub note: String,
    pub updated_at: f64,
    pub updated_by: String,
}

impl Route {
    fn from_row(r: &Row) -> rusqlite::Result<Self> {
        let json = |i| r.get::<_, String>(i).map(|s| serde_json::from_str(&s).unwrap_or_default());
        let some = |i| r.get::<_, String>(i).map(|s| Some(s).filter(|s| !s.is_empty()));
        Ok(Self {
            id: r.get(0)?,
            destination: r.get(1)?,
            agent: some(2)?,
            project: some(3)?,
            target: json(4)?,
            defaults: json(5)?,
            allow_override: r.get(6)?,
            note: r.get(7)?,
            updated_at: r.get(8)?,
            updated_by: r.get(9)?,
        })
    }

    fn level(&self) -> &'static str {
        level(self.agent.is_some(), self.project.is_some())
    }

    pub fn address(&self) -> Option<String> {
        let (kind, id) = self.target.as_object()?.iter().next()?;
        let id = id.as_str()?;
        Some(if self.destination == MAILBOX {
            format!("agent:{id}")
        } else {
            format!("{}:{kind}:{id}", self.destination)
        })
    }

    pub fn json(&self) -> Value {
        json!({
            "id": self.id, "destination": self.destination, "agent": self.agent, "project": self.project,
            "level": self.level(), "target": self.target, "defaults": self.defaults,
            "allow_override": self.allow_override, "note": self.note,
            "updated_at": util::iso(self.updated_at), "updated_by": self.updated_by,
        })
    }

    fn slot(&self) -> [&str; 3] {
        [&self.destination, self.agent.as_deref().unwrap_or(""), self.project.as_deref().unwrap_or("")]
    }
}

fn level(agent: bool, project: bool) -> &'static str {
    match (agent, project) {
        (true, true) => "agent+project",
        (false, true) => "project",
        (true, false) => "agent",
        (false, false) => "global",
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ThreadMode {
    CaptainThread,
    NewThread,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    Queue,
    Steer,
    Interrupt,
}

#[derive(Deserialize, Serialize)]
struct Defaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repos: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<ThreadMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery: Option<Delivery>,
}

/// Validated `defaults`: known keys only, without nulls.
fn defaults(value: Option<Value>) -> Result<Value> {
    let Some(value) = value else { return Ok(json!({})) };
    let mut parsed: Defaults =
        serde_json::from_value(value).map_err(|e| Error::invalid(format!("Check defaults: {e}")))?;
    if let Some(repos) = parsed.repos.take() {
        parsed.repos = Some(projects::clean_repos(repos)?);
    }
    Ok(serde_json::to_value(parsed)?)
}

/// Splits a full address into `(destination, stored target)`.
fn split_address(app: &SharedApp, address: &str) -> Result<(String, Value)> {
    let shape =
        || Error::invalid(format!("'{address}' is not a route target: use agent:<name> or <block>:<kind>:<id>"));
    let (head, rest) = address.trim().split_once(':').ok_or_else(shape)?;
    let (head, rest) = (head.to_lowercase(), rest.trim());
    if head == MAILBOX {
        let name = agents_name(rest);
        if name == "owner" || !agents::valid_name(&name) || targets::is_plumbing(&name) {
            return Err(Error::invalid(format!("'{rest}' has no mailbox that a route could use")));
        }
        return Ok((head, json!({"agent": name, "name": format!("agent:{name}")})));
    }
    let (kind, id) = rest.split_once(':').ok_or_else(shape)?;
    let (kind, id) = (kind.trim().to_lowercase(), id.trim());
    if head == "project" || kind.is_empty() || id.is_empty() {
        return Err(shape());
    }
    let manifest = app.block(&head)?.manifest();
    let mut kinds = manifest.targets.iter().filter_map(|t| t["kind"].as_str()).peekable();
    if !manifest.routable || (kinds.peek().is_some() && !kinds.any(|k| k == kind)) {
        return Err(Error::invalid(format!("Routes cannot lead to a {kind} of {head}")));
    }
    Ok((head, json!({kind: id})))
}

fn agents_name(text: &str) -> String {
    let text = text.trim().to_lowercase().replace('_', "-");
    text.strip_prefix("agent:").map(str::to_string).unwrap_or(text)
}

fn agent_arg(agent: Option<String>) -> Result<Option<String>> {
    let Some(name) = agent.map(|a| agents_name(&a)).filter(|a| !a.is_empty()) else { return Ok(None) };
    if agents::valid_name(&name) {
        Ok(Some(name))
    } else {
        Err(Error::invalid(format!("'{name}' is not an agent name")))
    }
}

/// Name stored as the author of a change: `owner`, or `<sign-in>:<agent>`.
pub(super) fn actor(who: &Caller) -> String {
    if who.agent == "owner" { who.agent.clone() } else { format!("{}:{}", who.auth.as_str(), who.agent) }
}

const COLUMNS: &str = "id, destination, agent, project, target, defaults, allow_override, note, updated_at, updated_by";

fn select(c: &Connection, tail: &str, args: impl rusqlite::Params) -> Result<Vec<Route>> {
    let mut q = c.prepare_cached(&format!("SELECT {COLUMNS} FROM routes {tail}"))?;
    Ok(q.query_map(args, Route::from_row)?.collect::<rusqlite::Result<_>>()?)
}

/// Routes stored for exactly this agent and project, one per destination.
pub(super) fn slot(app: &SharedApp, agent: Option<&str>, project: Option<&str>) -> Result<Vec<Route>> {
    let slot = [agent.unwrap_or(""), project.unwrap_or("")];
    app.store.with(|c| select(c, "WHERE agent=?1 AND project=?2 ORDER BY id", slot))
}

fn write(tx: &Connection, route: &mut Route) -> Result<()> {
    route.updated_at = util::now();
    let [destination, agent, project] = route.slot();
    let id = tx.query_row(
        "INSERT INTO routes (destination, agent, project, target, defaults, allow_override, note, updated_at, updated_by)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT (destination, agent, project) DO UPDATE SET target=excluded.target, defaults=excluded.defaults,
             allow_override=excluded.allow_override, note=excluded.note, updated_at=excluded.updated_at,
             updated_by=excluded.updated_by
         RETURNING id",
        params![
            destination,
            agent,
            project,
            route.target.to_string(),
            route.defaults.to_string(),
            route.allow_override,
            route.note,
            route.updated_at,
            route.updated_by
        ],
        |r| r.get(0),
    )?;
    route.id = id;
    Ok(())
}

fn announce(app: &SharedApp, who: &Caller, action: &str, route: &Route) {
    let mut entry = audit::Entry::by(who, &route.destination, action).target(route.address().unwrap_or_default());
    let any = |v: &Option<String>| v.clone().unwrap_or_else(|| "any".into());
    entry.detail = format!("agent {}, project {}", any(&route.agent), any(&route.project));
    audit::record(app, entry);
    app.bus.emit(Event::Changed { topic: "routes" });
}

/// Points a project at the target a block found for it. Options of a route it replaces are kept.
pub(super) fn set_auto(app: &SharedApp, who: &Caller, project: &str, address: &str) -> Result<Option<Value>> {
    let (destination, target) = split_address(app, address)?;
    let old = slot(app, None, Some(project))?.into_iter().find(|r| r.destination == destination);
    if old.as_ref().is_some_and(|r| r.target == target) {
        return Ok(None);
    }
    let base = old.unwrap_or_else(|| Route { defaults: json!({}), ..Default::default() });
    let mut route = Route { destination, project: Some(project.into()), target, updated_by: actor(who), ..base };
    app.store.with(|c| write(c, &mut route))?;
    announce(app, who, "auto_route", &route);
    Ok(Some(route.json()))
}

/// Renames an agent in every route, as the one it applies to and as its target. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE routes SET agent=?2 WHERE agent=?1", [from, to])?;
    let sql = "UPDATE routes SET target=?2 WHERE destination='agent' AND target=?1";
    tx.execute(sql, [mailbox(from), mailbox(to)])?;
    Ok(())
}

/// Drops the routes of an agent and those that lead to it. Runs inside the caller's transaction.
pub(super) fn remove_agent(tx: &Transaction, agent: &str) -> Result<()> {
    let sql = "DELETE FROM routes WHERE agent=?1 OR (destination='agent' AND target=?2)";
    tx.execute(sql, [agent, &mailbox(agent)])?;
    Ok(())
}

/// The stored target of a route to an agent.
fn mailbox(agent: &str) -> String {
    json!({"agent": agent, "name": format!("agent:{agent}")}).to_string()
}

#[derive(Deserialize)]
struct Seed {
    #[serde(default, rename = "match")]
    slot: SeedSlot,
    to: String,
    defaults: Option<Value>,
    #[serde(default)]
    allow_override: bool,
    #[serde(default)]
    note: String,
}

#[derive(Default, Deserialize)]
struct SeedSlot {
    agent: Option<String>,
    project: Option<String>,
}

/// Writes routes from config into empty slots, once. Whether a route works depends on blocks that come and go at run
/// time, so one that does not is noted and left out.
pub fn seed(app: &SharedApp) {
    for (i, item) in app.cfg.get("routes").and_then(Value::as_array).into_iter().flatten().enumerate() {
        if let Err(e) = seed_one(app, item) {
            app.add_problem(format!("routes[{i}] of the configuration is not used: {}", e.message));
        }
    }
}

fn seed_one(app: &SharedApp, item: &Value) -> Result<()> {
    let seed: Seed = args(item.clone())?;
    let head = seed.to.split(':').next().unwrap_or_default().trim().to_lowercase();
    if head != MAILBOX && seed.to.contains(':') && app.block(&head).is_err() {
        tracing::warn!(route = seed.to, "route from config skipped: its block is not enabled");
        return Ok(());
    }
    let (destination, target) = split_address(app, &seed.to)?;
    let project = seed.slot.project.map(|p| projects::normalise(&p)).filter(|p| !p.is_empty());
    if let Some(p) = project.as_deref().filter(|p| !projects::valid_slug(p)) {
        return Err(Error::invalid(format!("'{p}' is not a project slug")));
    }
    let mut route = Route {
        defaults: if destination == MAILBOX { json!({}) } else { defaults(seed.defaults)? },
        destination,
        agent: agent_arg(seed.slot.agent)?,
        project,
        target,
        allow_override: seed.allow_override,
        note: seed.note,
        updated_by: "config".into(),
        ..Default::default()
    };
    app.store.tx(|tx| {
        let new = tx.execute("INSERT OR IGNORE INTO route_seeds VALUES (?1,?2,?3)", route.slot())? > 0;
        let taken: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM routes WHERE destination=?1 AND agent=?2 AND project=?3)",
            route.slot(),
            |r| r.get(0),
        )?;
        if new && !taken { write(tx, &mut route) } else { Ok(()) }
    })
}

/// Names that can hold routes, in the order they are tried.
fn destinations(app: &SharedApp) -> Vec<String> {
    let mut names: Vec<String> = app.cfg.blocks().into_iter().map(|b| b.name).collect();
    names.extend(app.blocks().keys().filter(|n| !names.contains(n)).cloned().collect::<Vec<_>>());
    names.retain(|n| app.block(n).is_ok_and(|b| b.manifest().routable));
    names.push(MAILBOX.into());
    names
}

pub fn resolve(app: &SharedApp, agent: Option<&str>, project: Option<&str>, block: Option<&str>) -> Result<Resolved> {
    let mut order = destinations(app);
    order.retain(|d| block.is_none_or(|b| b == d));
    let mut out = Resolved::default();
    for (a, p) in [(agent, project), (None, project), (agent, None), (None, None)] {
        let name = level(a.is_some(), p.is_some());
        if out.checked.iter().any(|c| c == name) {
            continue;
        }
        out.checked.push(name.into());
        let rank = |r: &Route| order.iter().position(|d| *d == r.destination);
        if let Some(route) = slot(app, a, p)?.into_iter().filter(|r| rank(r).is_some()).min_by_key(rank) {
            out.to = route.address();
            out.route = Some(route.json());
            break;
        }
    }
    Ok(out)
}

/// The agent and project a caller may change routes for.
fn check_slot(who: &Caller, agent: Option<&str>, project: Option<&str>) -> Result<()> {
    if !who.owner && agent != Some(&who.agent) {
        let text = format!("You can change routes only for yourself: pass agent='{}'.", who.agent);
        return Err(Error::forbidden(text));
    }
    if !who.owner && !who.in_scope(project) {
        return Err(Error::forbidden("This project is outside what your key may use."));
    }
    Ok(())
}

fn check_target(who: &Caller, route: &Route) -> Result<()> {
    if targets::allowed(who, &route.address().unwrap_or_default(), &[]) {
        Ok(())
    } else {
        Err(Error::forbidden("This target is outside what your key may use."))
    }
}

/// Writes a refusal to the audit log and passes it on.
fn refuse(app: &SharedApp, who: &Caller, tool: &str) -> impl FnOnce(Error) -> Error {
    let entry = audit::Entry::by(who, "routes", "tool_refused").target(tool);
    move |e| {
        audit::record(app, entry.outcome("refused", &e.message));
        e
    }
}

fn project_arg(app: &SharedApp, who: &Caller, project: Option<String>) -> Result<Option<String>> {
    project.filter(|p| !p.trim().is_empty()).map(|p| projects::require_visible(app, who, &p)).transpose()
}

#[derive(Deserialize)]
struct SetArgs {
    target: String,
    project: Option<String>,
    agent: Option<String>,
    defaults: Option<Value>,
    #[serde(default)]
    allow_override: bool,
    #[serde(default)]
    note: String,
}

/// Stores a route. `args` are those of `routes_set`; `target` must be a full address.
pub fn set(app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
    let a: SetArgs = crate::types::args(args)?;
    let agent = agent_arg(a.agent)?;
    let project = project_arg(app, who, a.project)?;
    check_slot(who, agent.as_deref(), project.as_deref()).map_err(refuse(app, who, "routes_set"))?;
    let (destination, target) = split_address(app, &a.target).map_err(refuse(app, who, "routes_set"))?;
    let mailbox = destination == MAILBOX;
    if mailbox {
        targets::require_agent(app, target["agent"].as_str().unwrap_or_default())?;
    }
    let mut route = Route {
        destination,
        agent,
        project,
        target,
        defaults: if mailbox { json!({}) } else { defaults(a.defaults)? },
        allow_override: a.allow_override,
        note: a.note.trim().into(),
        updated_by: actor(who),
        ..Default::default()
    };
    check_target(who, &route).map_err(refuse(app, who, "routes_set"))?;
    app.store.with(|c| write(c, &mut route))?;
    announce(app, who, "route_set", &route);
    Ok(route.json())
}

pub fn list(app: &SharedApp) -> Result<Vec<Value>> {
    Ok(app.store.with(|c| select(c, "ORDER BY id", []))?.iter().map(Route::json).collect())
}

#[derive(Deserialize)]
struct SlotArgs {
    project: Option<String>,
    agent: Option<String>,
    block: Option<String>,
}

impl SlotArgs {
    fn block(&self) -> Option<String> {
        self.block.as_deref().map(|b| b.trim().to_lowercase()).filter(|b| !b.is_empty())
    }
}

fn remove(app: &SharedApp, who: &Caller, a: SlotArgs) -> Result<Value> {
    let block = a.block();
    let agent = agent_arg(a.agent)?;
    let project = a.project.map(|p| projects::normalise(&p)).filter(|p| !p.is_empty());
    check_slot(who, agent.as_deref(), project.as_deref()).map_err(refuse(app, who, "routes_remove"))?;
    let mut found = slot(app, agent.as_deref(), project.as_deref())?;
    found.retain(|r| block.as_ref().is_none_or(|b| *b == r.destination));
    let route = match found.as_slice() {
        [] => return Err(Error::not_found("No route is stored for exactly this agent and project. See routes_list.")),
        [one] => one,
        many => {
            let names: Vec<&str> = many.iter().map(|r| r.destination.as_str()).collect();
            return Err(Error::conflict(format!("Several routes match. Pass block as one of: {}", names.join(", "))));
        }
    };
    check_target(who, route).map_err(refuse(app, who, "routes_remove"))?;
    app.store.with(|c| Ok(c.execute("DELETE FROM routes WHERE id=?1", [route.id])?))?;
    announce(app, who, "route_remove", route);
    Ok(json!({"removed": route.json()}))
}

/// Non-owners see the routes that can apply to them.
fn list_for(app: &SharedApp, who: &Caller) -> Result<Vec<Value>> {
    let rows = list(app)?;
    if who.owner {
        return Ok(rows);
    }
    let mut kept = vec![];
    for r in rows {
        let project = r["project"].as_str();
        let own = r["agent"].as_str().is_none_or(|a| a == who.agent);
        if own && who.in_scope(project) && !project.map_or(Ok(false), |p| projects::hidden(app, who, p))? {
            kept.push(r);
        }
    }
    Ok(kept)
}

fn resolve_tool(app: &SharedApp, who: &Caller, a: SlotArgs) -> Result<Value> {
    let block = a.block();
    if let Some(b) = block.as_deref().filter(|b| *b != MAILBOX) {
        app.block(b)?;
    }
    let agent = agent_arg(a.agent)?.unwrap_or_else(|| who.agent.clone());
    if !who.owner && agent != who.agent {
        let e = Error::forbidden("You can resolve routes only for your own agent.");
        return Err(refuse(app, who, "routes_resolve")(e));
    }
    let project = project_arg(app, who, a.project)?;
    let found = resolve(app, Some(&agent), project.as_deref(), block.as_deref())?;
    Ok(json!({"agent": agent, "project": project, "checked": found.checked, "route": found.route, "to": found.to}))
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, mut args: Value) -> Result<ToolOutput> {
    Ok(match tool {
        "routes_list" => json!({"routes": list_for(app, who)?}),
        "routes_set" => {
            let given = args["target"].as_str().unwrap_or_default().to_string();
            let address = targets::resolve(app, who, &given).await?;
            if let targets::Address::Agent { project: Some(_), .. } = address {
                return Err(Error::invalid("Name the mailbox as agent:<name> and give the project in `project`."));
            }
            args["target"] = address.text().into();
            set(app, who, args)?
        }
        "routes_remove" => remove(app, who, crate::types::args(args)?)?,
        "routes_resolve" => resolve_tool(app, who, crate::types::args(args)?)?,
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::{super::targets::fake::*, *};

    /// Blocks `beta` then `alpha` in config order, and a project `web`.
    fn setup(routes: Value) -> SharedApp {
        let cfg = json!({"routes": routes, "blocks": {"beta": {"use": "webhook"}, "alpha": {"use": "webhook"}}});
        let mut closed = block("closed", vec![]);
        closed.manifest.routable = false;
        let (app, _) = app(cfg, vec![block("alpha", vec![]), block("beta", vec![]), closed]);
        projects::create(&app, &owner(), "web", "Web", "", Value::Null, false).unwrap();
        projects::create(&app, &owner(), "secret", "Secret", "", Value::Null, true).unwrap();
        app
    }

    async fn tool(app: &SharedApp, who: &Caller, name: &str, args: Value) -> Result<Value> {
        call(app, who, name, args).await.map(|o| o.structured)
    }

    #[tokio::test]
    async fn a_route_has_the_documented_shape() {
        let app = setup(Value::Null);
        let args = json!({
            "target": "alpha:captain:Cap_1", "project": "project:WEB", "note": " x ",
            "defaults": {"delivery": "steer", "repos": ["Acme/App", "acme/app"], "mode": null, "other": 1},
        });
        let route = tool(&app, &owner(), "routes_set", args).await.unwrap();
        let want = json!({
            "id": 1, "destination": "alpha", "agent": null, "project": "web", "level": "project",
            "target": {"captain": "Cap_1"}, "defaults": {"repos": ["acme/app"], "delivery": "steer"},
            "allow_override": false, "note": "x", "updated_at": route["updated_at"], "updated_by": "owner",
        });
        assert_eq!(route.to_string(), want.to_string());
        assert_eq!(tool(&app, &owner(), "routes_list", json!({})).await.unwrap(), json!({"routes": [route]}));

        let args = json!({"project": "web", "agent": "claude"});
        let found = tool(&app, &owner(), "routes_resolve", args).await.unwrap();
        let want = json!({
            "agent": "claude", "project": "web", "checked": ["agent+project", "project"], "route": route,
            "to": "alpha:captain:Cap_1",
        });
        assert_eq!(found.to_string(), want.to_string());
    }

    #[test]
    fn precedence_is_level_then_config_order_then_mailbox() {
        let app = setup(json!([
            {"to": "agent:global"},
            {"match": {"agent": "claude"}, "to": "agent:by-agent"},
            {"match": {"project": "web"}, "to": "agent:by-project"},
            {"match": {"project": "web"}, "to": "alpha:captain:a"},
            {"match": {"project": "web"}, "to": "beta:captain:b"},
            {"match": {"agent": "claude", "project": "web"}, "to": "agent:both"},
        ]));
        seed(&app);
        let to = |agent, project, block| {
            let r = resolve(&app, agent, project, block).unwrap();
            (r.to.unwrap_or_default(), r.checked.join(","))
        };
        let is = |to: &str, checked: &str| (to.to_string(), checked.to_string());
        assert_eq!(to(Some("claude"), Some("web"), None), is("agent:both", "agent+project"));
        assert_eq!(to(Some("codex"), Some("web"), None), is("beta:captain:b", "agent+project,project"));
        assert_eq!(to(Some("codex"), Some("web"), Some("alpha")).0, "alpha:captain:a");
        assert_eq!(to(Some("codex"), Some("web"), Some("agent")).0, "agent:by-project");
        assert_eq!(to(Some("claude"), Some("other"), None), is("agent:by-agent", "agent+project,project,agent"));
        assert_eq!(to(Some("codex"), None, None), is("agent:global", "agent,global"));
        assert_eq!(to(None, None, Some("beta")), is("", "global"));
    }

    #[tokio::test]
    async fn config_seeds_a_slot_once() {
        let app = setup(json!([{"match": {"project": "web"}, "to": "agent:codex", "defaults": {"model": "m"}}]));
        seed(&app);
        let row = &list(&app).unwrap()[0];
        assert_eq!(row["target"], json!({"agent": "codex", "name": "agent:codex"}));
        assert_eq!((&row["defaults"], &row["updated_by"]), (&json!({}), &json!("config")));
        tool(&app, &owner(), "routes_remove", json!({"project": "web"})).await.unwrap();
        seed(&app);
        assert!(list(&app).unwrap().is_empty());

        for bad in [json!({"to": "captain"}), json!({"to": "alpha:captain:"}), json!({"match": {}})] {
            let app = setup(json!([bad, {"match": {"project": "web"}, "to": "agent:codex"}]));
            seed(&app);
            assert!(app.problems()[0].starts_with("routes[0] "), "{bad}");
            assert_eq!(list(&app).unwrap().len(), 1, "the other route is used");
        }
        let missing_block = setup(json!([{"to": "gone:captain:x"}]));
        seed(&missing_block);
        assert!(list(&missing_block).unwrap().is_empty());
    }

    #[tokio::test]
    async fn seeds_do_not_replace_a_stored_route() {
        let app = setup(json!([{"to": "alpha:captain:from-file"}]));
        set(&app, &owner(), json!({"target": "alpha:captain:mine"})).unwrap();
        seed(&app);
        assert_eq!(resolve(&app, None, None, None).unwrap().to.unwrap(), "alpha:captain:mine");
    }

    #[tokio::test]
    async fn removal_needs_a_block_when_two_hold_the_slot() {
        let app = setup(Value::Null);
        for target in ["alpha:captain:a", "beta:captain:b"] {
            set(&app, &owner(), json!({"target": target, "project": "web"})).unwrap();
        }
        let remove = async |args| tool(&app, &owner(), "routes_remove", args).await;
        assert_eq!(remove(json!({})).await.unwrap_err().code, "not_found");
        let e = remove(json!({"project": "web"})).await.unwrap_err();
        assert!(e.code == "conflict" && e.message.contains("alpha, beta"));
        let gone = remove(json!({"project": "web", "block": "beta"})).await.unwrap();
        assert_eq!(gone["removed"]["target"], json!({"captain": "b"}));
        remove(json!({"project": "web"})).await.unwrap();
        assert!(list(&app).unwrap().is_empty());
    }

    #[tokio::test]
    async fn others_change_only_their_own_routes() {
        let app = setup(Value::Null);
        let mut who = agent("claude");
        let set = async |who: &Caller, args: Value| tool(&app, who, "routes_set", args).await;
        let target = "alpha:captain:a";
        assert_eq!(set(&who, json!({"target": target})).await.unwrap_err().code, "forbidden");
        assert_eq!(set(&who, json!({"target": target, "agent": "codex"})).await.unwrap_err().code, "forbidden");
        let own = set(&who, json!({"target": target, "agent": "Claude"})).await.unwrap();
        assert_eq!(own["updated_by"], "key:claude");
        let private = set(&who, json!({"target": target, "agent": "claude", "project": "secret"})).await.unwrap_err();
        assert_eq!(
            private.message,
            projects::require(&app, "secret2").unwrap_err().message.replace("secret2", "secret")
        );

        who.limits.scopes = Some(vec!["general".into()]);
        assert!(set(&who, json!({"target": target, "agent": "claude", "project": "web"})).await.is_err());
        who.limits.targets = Some(vec!["alpha:captain:other".into()]);
        assert!(set(&who, json!({"target": target, "agent": "claude"})).await.is_err());
        assert!(tool(&app, &who, "routes_remove", json!({"agent": "claude"})).await.is_err());

        super::set(&app, &owner(), json!({"target": target, "agent": "codex"})).unwrap();
        super::set(&app, &owner(), json!({"target": target, "project": "secret"})).unwrap();
        let seen = tool(&app, &agent("claude"), "routes_list", json!({})).await.unwrap();
        assert_eq!(seen["routes"].as_array().unwrap().len(), 1);
        assert!(tool(&app, &agent("claude"), "routes_resolve", json!({"agent": "codex"})).await.is_err());
    }

    #[tokio::test]
    async fn unusable_targets_are_refused() {
        let app = setup(Value::Null);
        for target in ["owner", "project:web", "closed:captain:x", "alpha:robot:x", "agent:nobody-here", "agent:slack"]
        {
            assert!(tool(&app, &owner(), "routes_set", json!({"target": target})).await.is_err(), "{target}");
        }
        let bad = json!({"target": "alpha:captain:a", "defaults": {"mode": "sometimes"}});
        assert_eq!(set(&app, &owner(), bad).unwrap_err().code, "invalid_request");
        assert!(list(&app).unwrap().is_empty());
    }

    #[test]
    fn agents_can_be_renamed() {
        let app = setup(json!([{"match": {"agent": "codex"}, "to": "agent:helper"}, {"to": "agent:codex"}]));
        seed(&app);
        app.store.tx(|tx| rename_agent(tx, "codex", "coder")).unwrap();
        assert_eq!(resolve(&app, Some("coder"), None, None).unwrap().to.unwrap(), "agent:helper");
        assert_eq!(resolve(&app, None, None, None).unwrap().route.unwrap()["target"]["name"], "agent:coder");
    }
}
