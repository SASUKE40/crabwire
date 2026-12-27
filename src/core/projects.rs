//! Projects and their links to counterparts in other systems.

use super::{access, agents, audit, memory, pairing, routes, targets, visibility};
use crate::{Error, Result, app::SharedApp, blocks::Block, bus::Event, store::Store, types::*, util};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
    time::Duration,
};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projects (
    slug TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL, links TEXT NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0, private INTEGER NOT NULL DEFAULT 0,
    created_at REAL NOT NULL, updated_at REAL NOT NULL
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["project_list", "project_create", "project_update", "project_sync"];

const MATCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MATCHES: usize = 10;
const MAX_LINK: usize = 300;

static REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9_][a-z0-9_.-]*/[a-z0-9_.-]+$").unwrap());

/// `^[a-z0-9][a-z0-9-]{0,47}$`, never `general`.
pub fn valid_slug(slug: &str) -> bool {
    (1..=48).contains(&slug.len())
        && !slug.starts_with('-')
        && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && slug != "general"
}

fn check_slug(slug: &str) -> Result<()> {
    if valid_slug(slug) {
        return Ok(());
    }
    Err(Error::invalid("A project slug has 1 to 48 lowercase letters, digits and dashes, and is not 'general'"))
}

/// `Project:Atlas ` and `atlas` both give `atlas`.
pub(super) fn normalise(slug: &str) -> String {
    let slug = slug.trim().to_lowercase();
    slug.strip_prefix("project:").map(|s| s.trim().to_string()).unwrap_or(slug)
}

fn missing(slug: &str) -> Error {
    Error::not_found(format!("no project '{slug}'; see project_list, or create it with project_create"))
}

fn from_row(r: &Row) -> rusqlite::Result<Value> {
    let slug: String = r.get(0)?;
    let links: String = r.get(3)?;
    Ok(json!({
        "slug": slug, "scope": format!("project:{slug}"),
        "name": r.get::<_, String>(1)?, "description": r.get::<_, String>(2)?,
        "links": serde_json::from_str::<Value>(&links).unwrap_or_else(|_| json!({})),
        "archived": r.get::<_, bool>(4)?, "private": r.get::<_, bool>(5)?,
        "created_at": util::iso(r.get(6)?), "updated_at": util::iso(r.get(7)?),
    }))
}

fn read(c: &Connection, slug: &str) -> Result<Option<Value>> {
    Ok(c.query_row("SELECT * FROM projects WHERE slug=?1", [slug], from_row).optional()?)
}

/// The project row as JSON (docs/spec/10-core.md 9.1).
pub fn get(app: &SharedApp, slug: &str) -> Result<Option<Value>> {
    let slug = normalise(slug);
    app.store.with(|c| read(c, &slug))
}

/// The display name of a project.
pub(super) fn name(app: &SharedApp, slug: &str) -> Option<String> {
    get(app, slug).ok()??["name"].as_str().map(str::to_string)
}

pub(super) fn exists(c: &Connection, slug: &str) -> Result<bool> {
    Ok(read(c, slug)?.is_some())
}

/// Normalises `project:<slug>` or `<slug>`, any case, and fails when it does not exist.
pub fn require(app: &SharedApp, slug: &str) -> Result<String> {
    let slug = normalise(slug);
    if get(app, &slug)?.is_some() { Ok(slug) } else { Err(missing(&slug)) }
}

/// Like [`require`]; a private project the caller may not see fails the same way as a missing one.
pub fn require_visible(app: &SharedApp, who: &Caller, slug: &str) -> Result<String> {
    let slug = normalise(slug);
    if visible(app, who, &slug)? { Ok(slug) } else { Err(missing(&slug)) }
}

pub fn all(app: &SharedApp, include_archived: bool) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT * FROM projects WHERE archived <= ?1 ORDER BY slug")?;
        Ok(q.query_map([include_archived], from_row)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// True when `who` may see the project (private ones need a named grant).
pub fn visible(app: &SharedApp, who: &Caller, slug: &str) -> Result<bool> {
    Ok(get(app, slug)?.is_some_and(|p| may_see(who, &p)))
}

/// True for an existing project that `who` must not learn about.
pub(super) fn hidden(app: &SharedApp, who: &Caller, slug: &str) -> Result<bool> {
    Ok(get(app, slug)?.is_some_and(|p| !may_see(who, &p)))
}

fn may_see(who: &Caller, project: &Value) -> bool {
    let named = |list: &Option<Vec<String>>| list.iter().flatten().any(|s| project["scope"] == s.as_str());
    who.owner
        || project["private"] != true
        || named(&who.limits.scopes)
        || named(&who.grants)
        || who.project.as_deref().is_some_and(|p| project["slug"] == p)
}

/// Lowercased, deduplicated and sorted `owner/name` entries.
pub(super) fn clean_repos(repos: Vec<String>) -> Result<Vec<String>> {
    let repos: BTreeSet<String> = repos.iter().map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty()).collect();
    match repos.iter().find(|r| !REPO.is_match(r)) {
        Some(bad) => Err(Error::invalid(format!("'{bad}' is not a repository: write owner/name"))),
        None => Ok(repos.into_iter().collect()),
    }
}

/// Link keys a block fills in by itself.
fn block_link_keys(block: &dyn Block) -> Vec<String> {
    let provides = block.manifest().provides;
    let keys = provides["link_keys"].as_array().into_iter().flatten();
    keys.filter_map(|k| k.as_str().or_else(|| k["key"].as_str()).map(str::to_string)).collect()
}

/// `repos` and one `<name>_project` for each enabled block and registered agent.
pub fn link_keys(app: &SharedApp) -> BTreeSet<String> {
    let own = |name: &str| format!("{}_project", name.replace('-', "_"));
    let mut keys = BTreeSet::from(["repos".to_string()]);
    for (name, block) in app.blocks() {
        keys.insert(own(name));
        keys.extend(block_link_keys(block.as_ref()));
    }
    for agent in agents::registry(app) {
        keys.insert(own(&agent.name));
        keys.extend(agent.link_key);
    }
    keys
}

/// Checks links and brings them to their stored form; null marks a key to clear.
fn clean_links(app: &SharedApp, links: Value) -> Result<Map<String, Value>> {
    let links = match links {
        Value::Null => return Ok(Map::new()),
        Value::Object(links) => links,
        _ => return Err(Error::invalid("links is an object, e.g. {\"repos\": [\"owner/name\"]}")),
    };
    let known = link_keys(app);
    links.into_iter().map(|(key, value)| Ok((key.clone(), clean_link(&known, &key, value)?))).collect()
}

fn clean_link(known: &BTreeSet<String>, key: &str, value: Value) -> Result<Value> {
    if !known.contains(key) {
        let known: Vec<&str> = known.iter().map(String::as_str).collect();
        return Err(Error::invalid(format!("Unknown link '{key}'. Known links: {}", known.join(", "))));
    }
    if key == "repos" && !value.is_null() {
        let repos = clean_repos(
            serde_json::from_value(value).map_err(|_| Error::invalid("links.repos is a list of owner/name"))?,
        )?;
        return Ok(if repos.is_empty() { Value::Null } else { repos.into() });
    }
    match value {
        Value::Null => Ok(Value::Null),
        Value::String(s) if s.trim().is_empty() => Ok(Value::Null),
        Value::String(s) if s.chars().count() <= MAX_LINK && !s.trim().contains(char::is_control) => {
            Ok(s.trim().into())
        }
        _ => Err(Error::invalid(format!("links.{key} is one line of text, at most {MAX_LINK} characters"))),
    }
}

/// Applies `changes` over `links`: `repos` first, then the other keys by name.
fn merge_links(links: &Value, changes: Map<String, Value>) -> Value {
    let mut merged: BTreeMap<String, Value> = links.as_object().cloned().unwrap_or_default().into_iter().collect();
    merged.extend(changes);
    merged.retain(|_, v| !v.is_null());
    let repos = merged.remove_entry("repos");
    Value::Object(repos.into_iter().chain(merged).collect())
}

fn clean_name(name: &str) -> Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() { Err(Error::invalid("Give the project a name")) } else { Ok(name) }
}

fn announce(app: &SharedApp, who: &Caller, action: &str, slug: &str, detail: String) {
    let entry = audit::Entry::by(who, "projects", action).target(format!("project:{slug}")).outcome("ok", detail);
    audit::record(app, entry);
    app.bus.emit(Event::Changed { topic: "projects" });
}

pub fn create(
    app: &SharedApp,
    who: &Caller,
    slug: &str,
    name: &str,
    description: &str,
    links: Value,
    private: bool,
) -> Result<Value> {
    let slug = slug.trim();
    check_slug(slug)?;
    let name = clean_name(name)?;
    let links = merge_links(&Value::Null, clean_links(app, links)?);
    let project = app.store.tx(|tx| {
        let new = tx.execute(
            "INSERT OR IGNORE INTO projects VALUES (?1,?2,?3,?4,0,?5,?6,?6)",
            params![slug, name, description.trim(), links.to_string(), private, util::now()],
        )?;
        if new == 0 {
            return Err(taken(slug));
        }
        read(tx, slug)?.ok_or_else(|| missing(slug))
    })?;
    announce(app, who, "project_create", slug, if private { "private".into() } else { String::new() });
    Ok(project)
}

fn taken(slug: &str) -> Error {
    Error::conflict(format!("There is already a project '{slug}'"))
}

/// Merges links; used by routine registration.
pub fn set_link(app: &SharedApp, who: &Caller, slug: &str, key: &str, value: Value) -> Result<()> {
    write_link(app, slug, key, value)?;
    announce(app, who, "project_update", &normalise(slug), format!("links.{key}"));
    Ok(())
}

fn write_link(app: &SharedApp, slug: &str, key: &str, value: Value) -> Result<()> {
    let slug = normalise(slug);
    let change = Map::from_iter([(key.to_string(), clean_link(&link_keys(app), key, value)?)]);
    app.store.tx(|tx| {
        let project = read(tx, &slug)?.ok_or_else(|| missing(&slug))?;
        let links = merge_links(&project["links"], change).to_string();
        tx.execute("UPDATE projects SET links=?2, updated_at=?3 WHERE slug=?1", params![slug, links, util::now()])?;
        Ok(())
    })
}

/// Projects whose `links.repos` has this repository.
pub fn by_repo(app: &SharedApp, repo: &str) -> Result<Vec<String>> {
    let repo = repo.trim().to_lowercase();
    let has = |p: &Value| p["links"]["repos"].as_array().is_some_and(|r| r.iter().any(|r| *r == repo.as_str()));
    let slugs = all(app, false)?.into_iter().filter(has);
    Ok(slugs.filter_map(|p| p["slug"].as_str().map(str::to_string)).collect())
}

#[derive(Default, Deserialize)]
struct UpdateArgs {
    slug: String,
    name: Option<String>,
    description: Option<String>,
    links: Option<Value>,
    new_slug: Option<String>,
    archived: Option<bool>,
    private: Option<bool>,
    #[serde(default)]
    force: bool,
}

fn update(app: &SharedApp, who: &Caller, a: &UpdateArgs) -> Result<Value> {
    let old = normalise(&a.slug);
    let new = a.new_slug.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && *s != old);
    if let Some(new) = &new {
        check_slug(new)?;
    }
    let name = a.name.as_deref().map(clean_name).transpose()?;
    let links = clean_links(app, a.links.clone().unwrap_or_default())?;
    let mut changed: Vec<String> = links.keys().map(|k| format!("links.{k}")).collect();
    for (field, set) in [
        ("name", name.is_some()),
        ("description", a.description.is_some()),
        ("slug", new.is_some()),
        ("archived", a.archived.is_some()),
        ("private", a.private.is_some()),
    ] {
        changed.extend(set.then(|| field.to_string()));
    }
    let project = app.store.tx(|tx| {
        let project = read(tx, &old)?.ok_or_else(|| missing(&old))?;
        tx.execute(
            "UPDATE projects SET name=COALESCE(?2,name), description=COALESCE(?3,description), links=?4,
             archived=COALESCE(?5,archived), private=COALESCE(?6,private), updated_at=?7 WHERE slug=?1",
            params![
                old,
                name,
                a.description.as_ref().map(|d| d.trim()),
                merge_links(&project["links"], links).to_string(),
                a.archived,
                a.private,
                util::now()
            ],
        )?;
        if let Some(new) = &new {
            rename(tx, &old, new)?;
        }
        let slug = new.as_ref().unwrap_or(&old);
        read(tx, slug)?.ok_or_else(|| missing(slug))
    })?;
    let detail = match &new {
        Some(_) => format!("was {old}; {}", changed.join(", ")),
        None => changed.join(", "),
    };
    announce(app, who, "project_update", new.as_ref().unwrap_or(&old), detail);
    if let Some(new) = &new {
        targets::invalidate(app);
        access::project_renamed(app, new)?;
        for topic in ["routes", "memory", "connections", "visibility"] {
            app.bus.emit(Event::Changed { topic });
        }
    }
    Ok(project)
}

/// Moves a project and everything that names it, or nothing at all.
fn rename(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    if read(tx, to)?.is_some() {
        return Err(taken(to));
    }
    tx.execute("UPDATE projects SET slug=?2 WHERE slug=?1", [from, to])?;
    memory::rename_scope(tx, &format!("project:{from}"), &format!("project:{to}"))?;
    visibility::rename_project(tx, from, to)?;
    targets::rename_project(tx, from, to)?;
    super::modes::rename_project(tx, from, to)?;
    pairing::rename_grant(tx, &format!("project:{from}"), &format!("project:{to}"))?;
    access::rename_project(tx, from, to)?;
    for table in Store::tables_with(tx, "project")? {
        tx.execute(&format!("UPDATE \"{table}\" SET project=?2 WHERE project=?1"), [from, to])?;
    }
    Ok(())
}

/// Deletes a project with its notes, and everything that depends on it. Messages, agents and what wakes them stay, no
/// longer tied to a project. The owner does this in the console; no tool does.
pub fn delete(app: &SharedApp, who: &Caller, slug: &str) -> Result<()> {
    access::require_owner(who)?;
    let slug = normalise(slug);
    let users = access::project_users(app, &slug)?;
    let notes = app.store.tx(|tx| {
        if tx.execute("DELETE FROM projects WHERE slug=?1", [&slug])? == 0 {
            return Err(missing(&slug));
        }
        let address = format!("project:{slug}");
        let notes = memory::delete_scope(tx, &address, &who.agent)?;
        visibility::remove_project(tx, &slug)?;
        targets::remove_project(tx, &slug)?;
        super::modes::remove_project(tx, &slug)?;
        pairing::remove_project(tx, &slug)?;
        access::remove_project(tx, &slug)?;
        // The seeds stay, or the next start would bring back a route of the configuration for a project that is gone.
        for table in Store::tables_with(tx, "project")?.iter().filter(|table| *table != "route_seeds") {
            let sql = "SELECT \"notnull\" FROM pragma_table_info(?1) WHERE name='project'";
            let change = if tx.query_row(sql, [table], |r| r.get(0))? {
                format!("DELETE FROM \"{table}\"")
            } else {
                format!("UPDATE \"{table}\" SET project=NULL")
            };
            tx.execute(&format!("{change} WHERE project=?1"), [&slug])?;
        }
        Ok(notes)
    })?;
    announce(app, who, "project_delete", &slug, format!("with {notes} notes"));
    targets::invalidate(app);
    users.into_iter().for_each(|agent| app.bus.emit(Event::Access { agent }));
    for topic in ["routes", "memory", "connections", "visibility"] {
        app.bus.emit(Event::Changed { topic });
    }
    Ok(())
}

/// True when some block still has to find its counterpart of this project.
fn has_open_links(app: &SharedApp, project: &Value) -> bool {
    app.blocks().values().flat_map(|b| block_link_keys(b.as_ref())).any(|key| project["links"].get(&key).is_none())
}

/// Asks every block that can link projects for the counterparts of `slugs`, and saves clear matches.
async fn sync(app: &SharedApp, who: &Caller, slugs: &[String], force: bool) -> Result<Value> {
    let mut results = vec![];
    for slug in slugs {
        for (name, block) in app.blocks() {
            let Some(project) = get(app, slug)? else { continue };
            let row = match sync_one(app, who, name, block.as_ref(), &project, force).await {
                Ok(row) => row,
                Err(e) => {
                    let text = util::clip(&targets::public_text(&e), 300);
                    Some(json!({"destination": name, "project": slug, "error": text, "changed": []}))
                }
            };
            results.extend(row);
        }
    }
    let changed: usize = results.iter().filter_map(|r| r["changed"].as_array()).map(Vec::len).sum();
    Ok(json!({"results": results, "changed": changed}))
}

async fn sync_one(
    app: &SharedApp,
    who: &Caller,
    name: &str,
    block: &dyn Block,
    project: &Value,
    force: bool,
) -> Result<Option<Value>> {
    let slug = project["slug"].as_str().unwrap_or_default();
    let keys = block_link_keys(block);
    if !keys.is_empty() {
        let health = block.health(app, true);
        if health["online"] == false {
            let why = health["next_step"].as_str().unwrap_or("This block is offline.");
            return Ok(Some(json!({"project": slug, "destination": name, "skipped": why, "changed": []})));
        }
    }
    let found = tokio::time::timeout(MATCH_TIMEOUT, block.match_project(app, project))
        .await
        .map_err(|_| Error::upstream("timed out"))??;
    if keys.is_empty() && found.is_none() {
        return Ok(None);
    }
    let found = found.unwrap_or_default();
    let changed = apply_match(app, who, name, project, &found, force)?;
    let candidates = match &found["candidates"] {
        Value::Object(map) => Value::Object(map.clone()),
        Value::Array(list) if !list.is_empty() => {
            json!({keys.first().map_or("captain", String::as_str): list})
        }
        _ => json!({}),
    };
    let notes = found["notes"].as_array().cloned().unwrap_or_default();
    Ok(Some(json!({
        "destination": name, "project": slug, "notes": notes, "candidates": candidates, "changed": changed,
    })))
}

/// Saves the link and route a block found. What is there already stays unless `force`.
fn apply_match(
    app: &SharedApp,
    who: &Caller,
    block: &str,
    project: &Value,
    found: &Value,
    force: bool,
) -> Result<Vec<Value>> {
    let slug = project["slug"].as_str().unwrap_or_default();
    let mut changed = vec![];
    for (key, given) in found["link"].as_object().into_iter().flatten() {
        let value = if given.is_object() { &given["value"] } else { given };
        let current = &project["links"][key];
        if value.is_null() || current == value || (!current.is_null() && !force) {
            continue;
        }
        write_link(app, slug, key, value.clone())?;
        announce(app, who, "auto_link", slug, format!("links.{key} from {block}"));
        let mut entry = json!({"link": key, "value": value});
        for member in ["name", "matched_by"] {
            let member_value = given.get(member).or_else(|| found.get(member)).filter(|v| !v.is_null());
            if let Some(v) = member_value {
                entry[member] = v.clone();
            }
        }
        changed.push(entry);
    }
    if let Some(address) = found["route"].as_str()
        && (force || routes::slot(app, None, Some(slug))?.is_empty())
        && let Some(route) = routes::set_auto(app, who, slug, address)?
    {
        changed.push(json!({"route": route}));
    }
    Ok(changed)
}

/// Names of the fields that fit `hint`, and whether one of them equals it.
fn match_hint(project: &Value, hint: &str) -> Option<(Vec<String>, bool)> {
    let mut fields = vec![("slug", &project["slug"]), ("name", &project["name"])];
    fields.extend(project["links"].as_object().into_iter().flatten().map(|(k, v)| (k.as_str(), v)));
    let (mut matched, mut exact) = (vec![], false);
    for (field, value) in fields {
        let values = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
        let values: Vec<String> = values.iter().filter_map(Value::as_str).map(str::to_lowercase).collect();
        let near = |v: &String| v.contains(hint) || (v.chars().count() >= 3 && hint.contains(v.as_str()));
        if values.iter().any(near) {
            matched.push(field.to_string());
            exact |= values.iter().any(|v| v == hint);
        }
    }
    (!matched.is_empty()).then_some((matched, exact))
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    include_archived: bool,
    hint: Option<String>,
}

async fn list(app: &SharedApp, who: &Caller, a: ListArgs) -> Result<Value> {
    let hint = a.hint.map(|h| normalise(&h)).filter(|h| !h.is_empty());
    let mut projects = all(app, a.include_archived || hint.is_some())?;
    projects.retain(|p| may_see(who, p));
    let pending = pending(app).await?;
    let Some(hint) = hint else { return Ok(json!({"projects": projects, "pending_projects": pending})) };
    let mut matches: Vec<Value> = projects
        .into_iter()
        .filter_map(|mut p| {
            let (matched, exact) = match_hint(&p, &hint)?;
            p["matched"] = matched.into();
            p["exact"] = exact.into();
            Some(p)
        })
        .collect();
    matches.sort_by_key(|p| (p["exact"] != true, p["archived"] == true));
    matches.truncate(MAX_MATCHES);
    Ok(json!({"matches": matches, "pending_projects": pending}))
}

/// Slugs of projects that will be created when an open routine registration is completed.
async fn pending(app: &SharedApp) -> Result<Vec<String>> {
    const TOOL: &str = "routine_list";
    let mut out = BTreeSet::new();
    for block in app.blocks().values().filter(|b| b.manifest().tools.iter().any(|t| t == TOOL)) {
        let Ok(answer) = block.call_tool(app, &Caller::system("projects"), TOOL, json!({})).await else { continue };
        for row in answer.structured["pending"].as_array().into_iter().flatten() {
            if let Some(slug) = row["project"].as_str()
                && get(app, slug)?.is_none()
            {
                out.insert(slug.to_string());
            }
        }
    }
    Ok(out.into_iter().collect())
}

#[derive(Deserialize)]
struct CreateArgs {
    slug: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    links: Value,
    #[serde(default)]
    private: bool,
}

#[derive(Deserialize)]
struct SyncArgs {
    slug: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn create_and_sync(app: &SharedApp, who: &Caller, a: CreateArgs) -> Result<Value> {
    let slug = create(app, who, &a.slug, &a.name, &a.description, a.links, a.private)?["slug"].clone();
    with_sync(app, who, slug.as_str().unwrap_or_default(), false).await
}

/// Syncs one project and returns it as it is afterwards, with the outcome as `auto`.
async fn with_sync(app: &SharedApp, who: &Caller, slug: &str, force: bool) -> Result<Value> {
    let auto = sync(app, who, &[slug.to_string()], force).await?;
    let mut project = get(app, slug)?.ok_or_else(|| missing(slug))?;
    project["auto"] = auto;
    Ok(project)
}

async fn update_and_sync(app: &SharedApp, who: &Caller, a: UpdateArgs) -> Result<Value> {
    let project = update(app, who, &a)?;
    let linked = a.links.as_ref().and_then(Value::as_object).is_some_and(|l| l.keys().any(|k| k != "repos"));
    if project["archived"] == true || !(a.force || linked || has_open_links(app, &project)) {
        return Ok(project);
    }
    with_sync(app, who, project["slug"].as_str().unwrap_or_default(), a.force).await
}

async fn sync_tool(app: &SharedApp, who: &Caller, a: SyncArgs) -> Result<Value> {
    let slugs = match a.slug.filter(|s| !s.trim().is_empty()) {
        Some(slug) => {
            let slug = require(app, &slug)?;
            if get(app, &slug)?.is_some_and(|p| p["archived"] == true) {
                return Err(Error::invalid(format!("Project '{slug}' is archived; restore it before you sync it")));
            }
            vec![slug]
        }
        None => all(app, false)?.iter().filter_map(|p| p["slug"].as_str().map(str::to_string)).collect(),
    };
    sync(app, who, &slugs, a.force).await
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    Ok(match tool {
        "project_list" => list(app, who, crate::types::args(args)?).await?,
        "project_create" => {
            super::access::require_owner(who)?;
            create_and_sync(app, who, crate::types::args(args)?).await?
        }
        "project_update" => {
            super::access::require_owner(who)?;
            update_and_sync(app, who, crate::types::args(args)?).await?
        }
        "project_sync" => {
            super::access::require_owner(who)?;
            sync_tool(app, who, crate::types::args(args)?).await?
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::{super::targets::fake::*, *};
    use std::sync::{Arc, atomic::Ordering};

    fn setup() -> (SharedApp, Arc<Fake>) {
        let mut alpha = block("alpha", vec![]);
        alpha.manifest.provides = json!({"link_keys": ["alpha_project"]});
        alpha.manifest.tools = vec!["routine_list".into()];
        let (app, mut blocks) = app(json!({}), vec![alpha]);
        (app, blocks.remove(0))
    }

    async fn tool(app: &SharedApp, who: &Caller, name: &str, args: Value) -> Result<Value> {
        call(app, who, name, args).await.map(|o| o.structured)
    }

    fn make(app: &SharedApp, slug: &str, links: Value, private: bool) -> Value {
        create(app, &owner(), slug, slug, "", links, private).unwrap()
    }

    #[tokio::test]
    async fn create_returns_the_row_and_the_sync_outcome() {
        let (app, _) = app(json!({}), vec![]);
        let args = json!({"slug": "atlas", "name": " Atlas  App ", "links": {"repos": ["Acme/B", "acme/a", "acme/b"]}});
        let row = tool(&app, &owner(), "project_create", args.clone()).await.unwrap();
        let want = json!({
            "slug": "atlas", "scope": "project:atlas", "name": "Atlas App", "description": "",
            "links": {"repos": ["acme/a", "acme/b"]}, "archived": false, "private": false,
            "created_at": row["created_at"], "updated_at": row["updated_at"], "auto": {"results": [], "changed": 0},
        });
        assert_eq!(row.to_string(), want.to_string());
        assert_eq!(tool(&app, &owner(), "project_create", args).await.unwrap_err().code, "conflict");
        for slug in ["Bad Slug!", "general", "", "-x", &"x".repeat(49)] {
            let args = json!({"slug": slug, "name": "x"});
            assert!(tool(&app, &owner(), "project_create", args).await.is_err(), "{slug}");
        }
        assert!(tool(&app, &agent("claude"), "project_create", json!({"slug": "x", "name": "x"})).await.is_err());
        let row = tool(&app, &owner(), "project_update", json!({"slug": "atlas", "description": "d"})).await.unwrap();
        assert!(row.get("auto").is_none());
        assert_eq!(row["description"], "d");
    }

    #[tokio::test]
    async fn links_merge_and_clear() {
        let (app, _) = setup();
        make(&app, "atlas", json!({"alpha_project": "p1", "repos": ["a/b"]}), false);
        let links = json!({"links": {"repos": [], "alpha_project": " p2 "}, "slug": "Project:ATLAS"});
        let row = tool(&app, &owner(), "project_update", links).await.unwrap();
        assert_eq!(row["links"], json!({"alpha_project": "p2"}));
        assert!(row["auto"].is_object());
        set_link(&app, &owner(), "atlas", "alpha_project", json!("")).unwrap();
        assert_eq!(get(&app, "atlas").unwrap().unwrap()["links"], json!({}));
        for bad in
            [json!({"nope": "x"}), json!({"repos": "a/b"}), json!({"repos": ["ab"]}), json!({"alpha_project": 5})]
        {
            let args = json!({"slug": "atlas", "links": bad});
            assert_eq!(tool(&app, &owner(), "project_update", args).await.unwrap_err().code, "invalid_request");
        }
        assert!(set_link(&app, &owner(), "atlas", "alpha_project", json!("two\nlines")).is_err());
    }

    #[test]
    fn repositories_find_their_projects() {
        let (app, _) = setup();
        make(&app, "a", json!({"repos": ["acme/app"]}), false);
        make(&app, "b", json!({"repos": ["acme/app", "acme/web"]}), false);
        assert_eq!(by_repo(&app, "Acme/App").unwrap(), ["a", "b"]);
        assert_eq!(by_repo(&app, "acme/web").unwrap(), ["b"]);
        assert!(by_repo(&app, "acme").unwrap().is_empty());
    }

    #[tokio::test]
    async fn private_projects_need_a_named_grant() {
        let (app, _) = setup();
        make(&app, "secret", Value::Null, true);
        make(&app, "web", Value::Null, false);
        let mut who = agent("claude");
        let sees = |who: &Caller| visible(&app, who, "secret").unwrap();
        assert!(!sees(&who) && visible(&app, &who, "web").unwrap() && !visible(&app, &who, "gone").unwrap());
        assert_eq!(
            require_visible(&app, &who, "secret").unwrap_err().message.replace("secret", "gone"),
            require(&app, "gone").unwrap_err().message
        );
        let slugs = |v: Value| -> Vec<String> {
            v.as_array().unwrap().iter().map(|p| p["slug"].as_str().unwrap().into()).collect()
        };
        let list = tool(&app, &who, "project_list", json!({})).await.unwrap();
        assert_eq!(slugs(list["projects"].clone()), ["web"]);
        let list = tool(&app, &who, "project_list", json!({"hint": "secret"})).await.unwrap();
        assert_eq!(list["matches"], json!([]));
        who.limits.scopes = Some(vec!["*".into()]);
        assert!(!sees(&who));
        who.limits.scopes = Some(vec!["project:secret".into()]);
        assert!(sees(&who));
        assert!(sees(&Caller { grants: Some(vec!["project:secret".into()]), ..agent("x") }));
        assert!(sees(&owner()));
    }

    #[tokio::test]
    async fn hints_rank_exact_matches_first() {
        let (app, _) = setup();
        make(&app, "a-app", json!({"repos": ["acme/app-tools"]}), false);
        make(&app, "b", json!({"repos": ["acme/app"]}), false);
        make(&app, "old", json!({"repos": ["acme/app"]}), false);
        tool(&app, &owner(), "project_update", json!({"slug": "old", "archived": true})).await.unwrap();
        let out = tool(&app, &agent("x"), "project_list", json!({"hint": " ACME/App "})).await.unwrap();
        let rows: Vec<_> = out["matches"].as_array().unwrap().iter().map(|m| (&m["slug"], &m["exact"])).collect();
        assert_eq!(json!(rows), json!([["b", true], ["old", true], ["a-app", false]]));
        assert_eq!(out["matches"][0]["matched"], json!(["repos"]));
        assert_eq!(out["pending_projects"], json!(["atlas", "soon"]));
        let by_url = json!({"hint": "https://git.example.com/acme/app.git"});
        let out = tool(&app, &agent("x"), "project_list", by_url).await.unwrap();
        assert_eq!(out["matches"][0]["slug"], "b");
    }

    #[tokio::test]
    async fn sync_links_and_routes_only_open_slots() {
        let (app, alpha) = setup();
        make(&app, "atlas", Value::Null, false);
        let find = |id: &str| json!({"link": {"alpha_project": id}, "name": "Atlas", "matched_by": "repo", "route": format!("alpha:captain:{id}")});
        *alpha.found.lock().unwrap() = Ok(Some(find("p1")));
        let out = tool(&app, &owner(), "project_sync", json!({})).await.unwrap();
        let route = &out["results"][0]["changed"][1]["route"];
        let want = json!({"results": [{
            "destination": "alpha", "project": "atlas", "notes": [], "candidates": {}, "changed": [
                {"link": "alpha_project", "value": "p1", "name": "Atlas", "matched_by": "repo"}, {"route": route}],
        }], "changed": 2});
        assert_eq!(out.to_string(), want.to_string());
        assert_eq!((&route["project"], &route["target"]), (&json!("atlas"), &json!({"captain": "p1"})));

        *alpha.found.lock().unwrap() = Ok(Some(find("p2")));
        let out = tool(&app, &owner(), "project_sync", json!({"slug": "atlas"})).await.unwrap();
        assert_eq!(out["changed"], 0);
        let out = tool(&app, &owner(), "project_sync", json!({"slug": "atlas", "force": true})).await.unwrap();
        assert_eq!(out["changed"], 2);
        assert_eq!(get(&app, "atlas").unwrap().unwrap()["links"], json!({"alpha_project": "p2"}));
    }

    #[tokio::test]
    async fn sync_reports_what_it_could_not_do() {
        let (app, alpha) = setup();
        make(&app, "atlas", Value::Null, false);
        let sync = async || tool(&app, &owner(), "project_sync", json!({})).await.unwrap()["results"][0].to_string();
        *alpha.found.lock().unwrap() = Ok(Some(json!({"candidates": [{"id": "p1"}, {"id": "p2"}]})));
        assert!(sync().await.contains(r#""candidates":{"alpha_project":[{"id":"p1"},{"id":"p2"}]},"changed":[]"#));
        *alpha.found.lock().unwrap() = Err(Error::upstream("no answer"));
        assert_eq!(sync().await, r#"{"destination":"alpha","project":"atlas","error":"no answer","changed":[]}"#);
        alpha.online.store(false, Ordering::Relaxed);
        assert_eq!(sync().await, r#"{"project":"atlas","destination":"alpha","skipped":"Plug it in.","changed":[]}"#);
        assert!(tool(&app, &owner(), "project_sync", json!({"slug": "gone"})).await.is_err());
        tool(&app, &owner(), "project_update", json!({"slug": "atlas", "archived": true})).await.unwrap();
        assert_eq!(
            tool(&app, &owner(), "project_sync", json!({})).await.unwrap(),
            json!({"results": [], "changed": 0})
        );
    }

    #[tokio::test]
    async fn a_new_slug_moves_everything_or_nothing() {
        let (app, _) = setup();
        make(&app, "atlas", Value::Null, false);
        make(&app, "web", Value::Null, false);
        routes::set(&app, &owner(), json!({"target": "alpha:captain:c", "project": "atlas"})).unwrap();
        visibility::put(&app, "memory:project:atlas", Some("shared".into())).unwrap();
        targets::set_alias(&app, &owner(), "main", "project:atlas").await.unwrap();
        app.store
            .with(|c| Ok(c.execute_batch("CREATE TABLE other (project TEXT); INSERT INTO other VALUES ('atlas')")?))
            .unwrap();
        let other = || {
            app.store.with(|c| Ok(c.query_row("SELECT project FROM other", [], |r| r.get::<_, String>(0))?)).unwrap()
        };

        let args = json!({"slug": "atlas", "new_slug": "web", "name": "Changed"});
        assert_eq!(tool(&app, &owner(), "project_update", args).await.unwrap_err().code, "conflict");
        assert_eq!(get(&app, "atlas").unwrap().unwrap()["name"], "atlas");
        assert_eq!(other(), "atlas");

        let row = tool(&app, &owner(), "project_update", json!({"slug": "atlas", "new_slug": "globe"})).await.unwrap();
        assert_eq!((&row["slug"], &row["scope"]), (&json!("globe"), &json!("project:globe")));
        assert!(get(&app, "atlas").unwrap().is_none());
        assert_eq!(other(), "globe");
        assert_eq!(routes::list(&app).unwrap()[0]["project"], "globe");
        assert_eq!(visibility::overrides(&app).unwrap()[0].0, "memory:project:globe");
        assert_eq!(targets::aliases(&app).unwrap()[0]["target"], "project:globe");
    }

    #[tokio::test]
    async fn deleting_takes_the_notes_and_keeps_the_rest() {
        let (app, _) = setup();
        make(&app, "atlas", Value::Null, false);
        make(&app, "web", Value::Null, false);
        let note = async |slug: &str| {
            let args =
                json!({"scope": format!("project:{slug}"), "namespace": "facts", "title": "Colour", "body": "Blue"});
            memory::call(&app, &owner(), "memory_write", args).await.unwrap();
        };
        note("atlas").await;
        note("web").await;
        routes::set(&app, &owner(), json!({"target": "alpha:captain:c", "project": "atlas"})).unwrap();
        visibility::put(&app, "memory:project:atlas", Some("shared".into())).unwrap();
        targets::set_alias(&app, &owner(), "main", "project:atlas").await.unwrap();
        let sql = "CREATE TABLE other (project TEXT); INSERT INTO other VALUES ('atlas'), ('web');
            INSERT INTO pair_codes (code, agent, project, created_by, expires_at) VALUES ('c', 'cue', 'atlas', 'owner', 9e9);
            INSERT INTO pair_keys (id, token, agent, project, grants, created_by, created_at)
                VALUES ('k', 't', 'cue', 'atlas', '[\"agent:cue\",\"project:atlas\"]', 'owner', 0);
            INSERT INTO agent_access (agent, scopes, updated_at, updated_by) VALUES ('hark', '[\"project:atlas\"]', 0, 'owner')";
        app.store.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
        let count = |sql: &str| app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)).unwrap();

        let guest = Caller { owner: false, ..owner() };
        assert!(delete(&app, &guest, "atlas").is_err());
        assert!(get(&app, "atlas").unwrap().is_some());

        delete(&app, &owner(), "atlas").unwrap();
        assert!(get(&app, "atlas").unwrap().is_none() && get(&app, "web").unwrap().is_some());
        assert_eq!(count("SELECT count(*) FROM memory_entries WHERE deleted_at IS NULL AND scope='project:web'"), 1);
        assert_eq!(count("SELECT count(*) FROM memory_entries WHERE deleted_at IS NULL"), 1);
        assert_eq!(count("SELECT count(*) FROM other WHERE project IS NULL"), 1);
        assert!(routes::list(&app).unwrap().is_empty() && targets::aliases(&app).unwrap().is_empty());
        assert!(visibility::overrides(&app).unwrap().is_empty());
        // A code for this project must not turn into one for everything, nor a limit into no limit.
        assert_eq!(count("SELECT count(*) FROM pair_codes"), 0);
        assert_eq!(count("SELECT count(*) FROM pair_keys WHERE project IS NULL AND grants='[\"agent:cue\"]'"), 1);
        assert_eq!(count("SELECT count(*) FROM agent_access WHERE scopes='[]'"), 1);
        assert_eq!(delete(&app, &owner(), "atlas").unwrap_err().code, "not_found");
    }
}
