//! Everything `send` can reach, slugs, aliases and address resolution (docs/spec/10-core.md section 7).

use super::{agents, audit, avatars, projects, routes};
use crate::{Error, Result, app::SharedApp, blocks::Block, bus::Event, types::*, util};
use futures::future::join_all;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS target_aliases (
    alias TEXT PRIMARY KEY, target TEXT NOT NULL, set_by TEXT NOT NULL, set_at REAL NOT NULL
) WITHOUT ROWID;
";

pub const TOOLS: &[&str] = &["targets"];

const TTL: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const USAGE: &str =
    "send(task, to=<slug or address>) starts work there. Leave out `to` and your route picks the target.";

/// Chat platforms and local plumbing: they may own a mailbox name but are never targets.
const PLUMBING: [&str; 8] = ["slack", "local", "discord", "telegram", "lark", "matrix", "wechat", "imessage"];

pub(super) fn is_plumbing(name: &str) -> bool {
    PLUMBING.contains(&name)
}

#[derive(Default)]
pub struct State {
    /// Last listing by block name.
    blocks: Mutex<BTreeMap<String, Listing>>,
}

#[derive(Clone, Default)]
struct Listing {
    /// When it was read; `None` makes the next use read it again.
    at: Option<Instant>,
    /// Last good rows.
    rows: Vec<Target>,
    error: Option<String>,
}

/// Where a `to` leads.
#[derive(Debug, Clone, PartialEq)]
pub enum Address {
    Agent {
        name: String,
        project: Option<String>,
    },
    /// The owner rules of docs/spec/10-core.md 5.4.
    Owner,
    Block {
        block: String,
        kind: String,
        id: String,
    },
    Project {
        slug: String,
    },
}

impl Address {
    pub fn text(&self) -> String {
        match self {
            Self::Agent { name, .. } => format!("agent:{name}"),
            Self::Owner => "agent:owner".into(),
            Self::Block { block, kind, id } => format!("{block}:{kind}:{id}"),
            Self::Project { slug } => format!("project:{slug}"),
        }
    }

    fn block(block: &str, kind: &str, id: &str) -> Self {
        Self::Block { block: block.into(), kind: kind.into(), id: id.into() }
    }

    fn of(row: &Target) -> Self {
        match row.block.as_str() {
            "agent" if row.id == "owner" => Self::Owner,
            "agent" => Self::Agent { name: row.id.clone(), project: None },
            "project" => Self::Project { slug: row.id.clone() },
            _ => Self::block(&row.block, &row.kind, &row.id),
        }
    }
}

/// `^[a-z0-9][a-z0-9-]{0,39}$`
fn valid_slug(slug: &str) -> bool {
    (1..=40).contains(&slug.len())
        && !slug.starts_with('-')
        && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Error text that may be shown to a caller.
pub(super) fn public_text(e: &Error) -> String {
    if e.status == 500 { "internal error".into() } else { e.message.clone() }
}

async fn block_listing(app: &SharedApp, name: &str, block: &dyn Block, refresh: bool) -> Listing {
    let lock = || app.targets.blocks.lock().unwrap_or_else(|e| e.into_inner());
    let last = lock().get(name).cloned().unwrap_or_default();
    if !refresh && last.at.is_some_and(|t| t.elapsed() < TTL) {
        return last;
    }
    let mut fresh = Listing { at: Some(Instant::now()), rows: last.rows, error: None };
    match tokio::time::timeout(LIST_TIMEOUT, block.targets(app)).await {
        Ok(Ok(rows)) => {
            let level = block.manifest().level.out;
            fresh.rows = rows.into_iter().map(|row| complete(row, name, level)).collect();
        }
        Ok(Err(e)) => fresh.error = Some(util::clip(&public_text(&e), 300)),
        Err(_) => fresh.error = Some("timed out".into()),
    }
    lock().insert(name.into(), fresh.clone());
    fresh
}

/// Fills in what a block leaves to the core: address, block, level and a slug.
fn complete(mut row: Target, block: &str, level: Option<&str>) -> Target {
    row.address = format!("{block}:{}:{}", row.kind, row.id);
    row.block = block.into();
    row.level = row.level.or_else(|| level.map(str::to_string));
    if row.slugs.is_empty() {
        let slug: String = util::slugify(&row.name).chars().take(40).collect();
        row.slugs.push(slug.trim_end_matches('-').to_string());
    }
    row.slugs.iter_mut().for_each(|s| s.make_ascii_lowercase());
    row.slugs.retain(|s| valid_slug(s));
    row
}

fn agent_rows(app: &SharedApp) -> Result<Vec<Target>> {
    let names = agents::connected(app)?.into_iter().filter(|n| !is_plumbing(n));
    Ok(names
        .map(|name| {
            let avatar = avatar(app, &name);
            let mut row = Target {
                address: format!("agent:{name}"),
                block: "agent".into(),
                kind: "agent".into(),
                name: agents::label(app, &name),
                slugs: vec![name.clone()],
                level: Some("L0".into()),
                persona: Some(json!({"id": name, "avatar_file": avatar.as_ref().map(|a| &a.0), "icon_url": null})),
                avatar_url: avatar.and_then(|a| a.1),
                id: name,
                ..Default::default()
            };
            if row.avatar_url.is_none() {
                row.extra.insert("avatar_url".into(), Value::Null);
            }
            row
        })
        .collect())
}

/// File name and public address of an agent's picture.
fn avatar(app: &SharedApp, agent: &str) -> Option<(String, Option<String>)> {
    let (file, path) = avatars::of_agent(app, agent)?;
    Some((file, app.cfg.public_url().map(|base| format!("{base}{path}"))))
}

fn project_rows(app: &SharedApp) -> Result<Vec<Target>> {
    let mut rows = vec![];
    for project in projects::all(app, false)? {
        let slug = project["slug"].as_str().unwrap_or_default().to_string();
        let mut row = Target {
            address: format!("project:{slug}"),
            block: "project".into(),
            kind: "project".into(),
            name: project["name"].as_str().unwrap_or(&slug).into(),
            slugs: vec![slug.clone()],
            routed_to: routes::resolve(app, None, Some(&slug), None)?.to,
            id: slug,
            ..Default::default()
        };
        if row.routed_to.is_none() {
            row.extra.insert("routed_to".into(), Value::Null);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Sorts rows by rank and leaves every slug with the first row that claims it.
fn rank(rows: &mut [Target], priority: &[String]) {
    let priority: Vec<String> = priority
        .iter()
        .map(|p| p.trim().trim_end_matches('*').trim_end_matches(':').to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    let place = |row: &Target| {
        let address = row.address.to_lowercase();
        let fits = |p: &String| address.strip_prefix(p.as_str()).is_some_and(|r| r.is_empty() || r.starts_with(':'));
        let group = match row.block.as_str() {
            "agent" => 1,
            "project" => 2,
            _ => 0,
        };
        (priority.iter().position(fits).unwrap_or(priority.len()), group, row.address.clone())
    };
    rows.sort_by_cached_key(place);
    let mut taken = BTreeSet::new();
    for row in rows {
        row.slugs.retain(|s| taken.insert(s.clone()));
    }
}

/// Moves every alias to the row it names. The first alias of a name wins; reserved names stay as they are.
fn apply_aliases(rows: &mut [Target], aliases: &[(String, String)], reserved: &[String]) {
    let mut placed: Vec<(usize, &String)> = vec![];
    for (alias, target) in aliases {
        let known = reserved.contains(alias) || placed.iter().any(|(_, a)| *a == alias);
        let target = target.to_lowercase();
        let row = rows.iter().position(|r| r.address.to_lowercase() == target || r.slugs.contains(&target));
        if let Some(i) = row.filter(|_| !known && valid_slug(alias)) {
            placed.push((i, alias));
        }
    }
    for (i, alias) in placed {
        rows.iter_mut().for_each(|r| r.slugs.retain(|s| s != alias));
        rows[i].slugs.push(alias.clone());
    }
}

/// All targets, ranked, unfiltered, plus errors by block. Cached for 60 s unless `refresh`.
pub async fn all(app: &SharedApp, refresh: bool) -> Result<(Vec<Target>, BTreeMap<String, String>)> {
    let listings = app
        .blocks()
        .iter()
        .map(|(name, b)| async move { (name.clone(), block_listing(app, name, b.as_ref(), refresh).await) });
    let (mut rows, mut errors) = (vec![], BTreeMap::new());
    for (name, listing) in join_all(listings).await {
        rows.extend(listing.rows);
        errors.extend(listing.error.map(|e| (name, e)));
    }
    let agents = agent_rows(app)?;
    let mut reserved: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
    reserved.extend(["captain", "owner"].map(String::from));
    rows.extend(agents);
    rows.extend(project_rows(app)?);
    rank(&mut rows, &app.cfg.strings("targets.priority").unwrap_or_default());
    let mut aliases = config_aliases(app, "targets.aliases");
    aliases.extend(stored_aliases(app)?);
    apply_aliases(&mut rows, &aliases, &reserved);
    Ok((rows, errors))
}

fn config_aliases(app: &SharedApp, path: &str) -> Vec<(String, String)> {
    let map = app.cfg.get(path).and_then(Value::as_object);
    map.into_iter().flatten().filter_map(|(k, v)| Some((k.trim().to_lowercase(), v.as_str()?.trim().into()))).collect()
}

fn stored_aliases(app: &SharedApp) -> Result<Vec<(String, String)>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached("SELECT alias, target FROM target_aliases ORDER BY alias")?;
        Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// What an alias stands for: those of the chat block the caller comes from, then config, then stored ones.
fn alias_target(app: &SharedApp, who: &Caller, alias: &str) -> Result<Option<String>> {
    let alias = alias.to_lowercase();
    let own = format!("blocks.{}.target_aliases", who.origin);
    let configured = [own.as_str(), "targets.aliases"].into_iter().flat_map(|path| config_aliases(app, path));
    if let Some((_, target)) = configured.into_iter().find(|(a, _)| *a == alias) {
        return Ok(Some(target));
    }
    Ok(stored_aliases(app)?.into_iter().find(|(a, _)| *a == alias).map(|(_, target)| target))
}

/// Aliases saved by the owner, as `{alias, target, set_by, set_at}`.
pub fn aliases(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT alias, target, set_by, set_at FROM target_aliases ORDER BY alias")?;
        let rows = q.query_map([], |r| {
            let (alias, target, by): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok(json!({"alias": alias, "target": target, "set_by": by, "set_at": util::iso(r.get(3)?)}))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Saves an alias for a full address that exists now. Names in use are refused, even for the same target.
pub async fn set_alias(app: &SharedApp, who: &Caller, alias: &str, target: &str) -> Result<Value> {
    let alias = alias.trim().to_lowercase();
    if !valid_slug(&alias) {
        return Err(Error::new(400, "invalid_alias", "An alias has 1 to 40 lowercase letters, digits and dashes"));
    }
    let (rows, _) = all(app, false).await?;
    let taken = || Error::new(409, "alias_taken", format!("'{alias}' is already in use; remove it first to change it"));
    if alias == "captain" || alias_target(app, who, &alias)?.is_some() || rows.iter().any(|r| r.slugs.contains(&alias))
    {
        return Err(taken());
    }
    let target = target.trim();
    let Some(row) = rows.iter().find(|r| r.address.eq_ignore_ascii_case(target)) else {
        return Err(Error::new(400, "target_not_found", format!("There is no target with the address '{target}'")));
    };
    let (by, at) = (routes::actor(who), util::now());
    let new = app.store.with(|c| {
        Ok(c.execute("INSERT OR IGNORE INTO target_aliases VALUES (?1,?2,?3,?4)", params![alias, row.address, by, at])?)
    })?;
    if new == 0 {
        return Err(taken());
    }
    audit::record(app, audit::Entry::by(who, "targets", "alias_set").target(&row.address).outcome("ok", &alias));
    app.bus.emit(Event::Changed { topic: "aliases" });
    Ok(json!({"alias": alias, "target": row.address, "set_by": by, "set_at": util::iso(at)}))
}

pub fn remove_alias(app: &SharedApp, who: &Caller, alias: &str) -> Result<Value> {
    let alias = alias.trim().to_lowercase();
    let target: Option<String> = app.store.with(|c| {
        Ok(c.query_row("DELETE FROM target_aliases WHERE alias=?1 RETURNING target", [&alias], |r| r.get(0))
            .optional()?)
    })?;
    let Some(target) = target else {
        return Err(Error::new(404, "alias_not_found", format!("There is no saved alias '{alias}'")));
    };
    audit::record(app, audit::Entry::by(who, "targets", "alias_remove").target(target).outcome("ok", &alias));
    app.bus.emit(Event::Changed { topic: "aliases" });
    Ok(json!({"alias": alias, "removed": true}))
}

/// Keeps aliases of a renamed project. Runs inside the caller's transaction.
pub(super) fn rename_project(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename_address(tx, &format!("project:{from}"), &format!("project:{to}"))
}

/// Keeps aliases of a renamed agent. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    rename_address(tx, &format!("agent:{from}"), &format!("agent:{to}"))
}

pub(super) fn remove_project(tx: &Transaction, slug: &str) -> Result<()> {
    tx.execute("DELETE FROM target_aliases WHERE target=?1", [format!("project:{slug}")])?;
    Ok(())
}

/// Drops the aliases of an agent. Runs inside the caller's transaction.
pub(super) fn remove_agent(tx: &Transaction, agent: &str) -> Result<()> {
    tx.execute("DELETE FROM target_aliases WHERE target=?1", [format!("agent:{agent}")])?;
    Ok(())
}

fn rename_address(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE target_aliases SET target=?2 WHERE target=?1", [from, to])?;
    Ok(())
}

/// Whether the target limit of a key covers an address, given in full or by one of its slugs.
pub fn allowed(who: &Caller, address: &str, slugs: &[String]) -> bool {
    let Some(limit) = &who.limits.targets else { return true };
    let address = address.to_lowercase();
    limit
        .iter()
        .map(|t| t.trim().to_lowercase())
        .any(|t| t == "*" || t == address || slugs.contains(&t) || address.strip_prefix("agent:") == Some(t.as_str()))
}

/// Rows `who` must not learn about: those of private projects, and those whose `senders` leave it out.
fn is_hidden(app: &SharedApp, who: &Caller, row: &Target) -> Result<bool> {
    if who.owner {
        return Ok(false);
    }
    let sender = format!("agent:{}", who.agent);
    let refused = |list: &Vec<Value>| !list.iter().any(|s| *s == sender.as_str());
    if row.extra.get("senders").and_then(Value::as_array).is_some_and(refused) {
        return Ok(true);
    }
    let project = if row.block == "project" { Some(&row.id) } else { row.project.as_ref() };
    project.map_or(Ok(false), |p| projects::hidden(app, who, p))
}

/// Whether the list of targets shows this row to the caller.
pub fn is_shown(app: &SharedApp, who: &Caller, row: &Target) -> Result<bool> {
    Ok(allowed(who, &row.address, &row.slugs) && !is_hidden(app, who, row)?)
}

fn no_target(to: &str) -> Error {
    Error::not_found(format!(
        "Nothing is called '{to}'. Call targets() to see the choices, or use an address such as agent:claude or \
         <block>:<kind>:<id>."
    ))
}

/// Fails with the known names when no agent of this name has a mailbox.
pub(super) fn require_agent(app: &SharedApp, name: &str) -> Result<()> {
    if !is_plumbing(name) && agents::is_known(app, name)? {
        return Ok(());
    }
    let known = agents::connected(app)?.into_iter().filter(|n| !is_plumbing(n));
    let known: Vec<String> = known.map(|n| agents::label(app, &n)).collect();
    Err(Error::not_found(format!("There is no agent '{name}'. Known agents: {}", known.join(", "))))
}

/// Resolves text to an address. Does not check permissions. The error says no such target.
pub async fn resolve(app: &SharedApp, who: &Caller, to: &str) -> Result<Address> {
    let to = to.trim();
    let lower = to.to_lowercase();
    if lower == "owner" || lower.starts_with("agent:") {
        // Mailboxes need no listing, so a slow block cannot hold up plain messages.
        return Finder { app, who, rows: &[] }.fixed(to)?.ok_or_else(|| no_target(to));
    }
    let mut rows = vec![];
    for row in all(app, false).await?.0 {
        if !is_hidden(app, who, &row)? {
            rows.push(row);
        }
    }
    let finder = Finder { app, who, rows: &rows };
    if let Some(found) = finder.fixed(to)? {
        return Ok(found);
    }
    let alias = alias_target(app, who, to)?;
    if let Some(target) = &alias {
        // The target of an alias is the owner's business: others only learn that the name leads nowhere.
        let found = finder.fixed(target).map_err(|e| if who.owner { e } else { no_target(to) })?;
        if let Some(found) = found {
            return Ok(found);
        }
    }
    if let Some(found) = finder.by_slug(alias.as_deref().unwrap_or(to)) {
        return Ok(found);
    }
    let named = agents::by_label(app, to)?.filter(|name| !is_plumbing(name));
    named.map(|name| Address::Agent { name, project: None }).ok_or_else(|| no_target(to))
}

struct Finder<'a> {
    app: &'a SharedApp,
    who: &'a Caller,
    rows: &'a [Target],
}

impl Finder<'_> {
    fn by_slug(&self, text: &str) -> Option<Address> {
        let slug = text.to_lowercase();
        self.rows.iter().find(|r| r.slugs.contains(&slug)).map(Address::of)
    }

    /// Everything but slugs and aliases. `Ok(None)` lets the search go on; an error ends it.
    fn fixed(&self, text: &str) -> Result<Option<Address>> {
        let lower = text.to_lowercase();
        match lower.as_str() {
            "" => return Err(Error::invalid("Name a target")),
            "captain" => return self.captain().map(Some),
            "owner" | "agent:owner" => return Ok(Some(Address::Owner)),
            _ => {}
        }
        let found = match text.split_once(':') {
            Some((head, rest)) => self.qualified(&head.trim().to_lowercase(), rest.trim(), text)?,
            None => self.bare(&lower)?,
        };
        Ok(found.or_else(|| self.recognised(text)))
    }

    /// `<head>:<rest>`: an address, an agent with a project, or a bare kind of target.
    fn qualified(&self, head: &str, rest: &str, text: &str) -> Result<Option<Address>> {
        if rest.is_empty() {
            return Err(no_target(text));
        }
        match head {
            "agent" => {
                let mut name = rest.to_lowercase();
                if !agents::is_known(self.app, &name)? {
                    name = agents::by_label(self.app, rest)?.unwrap_or(name);
                }
                require_agent(self.app, &name)?;
                return Ok(Some(Address::Agent { name, project: None }));
            }
            "project" => return self.project(rest).map(Some),
            _ => {}
        }
        if let Some((name, block)) = self.app.blocks().get_key_value(head) {
            return self.in_block(name, block.as_ref(), rest).map(Some).ok_or_else(|| no_target(text));
        }
        if head == "owner" {
            return Err(Error::invalid("Send to 'owner' and give the project in `project`"));
        }
        if !is_plumbing(head) && agents::is_known(self.app, head)? {
            let project = projects::require_visible(self.app, self.who, rest)?;
            return Ok(Some(Address::Agent { name: head.into(), project: Some(project) }));
        }
        if matches!(head, "captain" | "thread")
            && let Some(block) = self.only_block_with(head)
        {
            return Ok(Some(self.named(&block, head, rest)));
        }
        Ok(None)
    }

    /// A block or agent name on its own.
    fn bare(&self, name: &str) -> Result<Option<Address>> {
        if let Some((block, b)) = self.app.blocks().get_key_value(name)
            && let Some(target) = b.default_target()
        {
            let rest = target.strip_prefix(&format!("{block}:")).unwrap_or(&target);
            return self.in_block(block, b.as_ref(), rest).map(Some).ok_or_else(|| no_target(name));
        }
        if is_plumbing(name) || !agents::is_known(self.app, name)? {
            return Ok(None);
        }
        let routine = self.rows.iter().find(|r| r.kind == "routine" && r.id == name);
        Ok(Some(routine.map_or_else(|| Address::Agent { name: name.into(), project: None }, Address::of)))
    }

    /// A raw provider id or older form that a block knows.
    fn recognised(&self, text: &str) -> Option<Address> {
        let mut blocks = self.app.blocks().iter();
        blocks.find_map(|(name, b)| b.recognise(text).map(|(kind, id)| Address::block(name, &kind, &id)))
    }

    fn project(&self, rest: &str) -> Result<Address> {
        let missing = match projects::require_visible(self.app, self.who, rest) {
            Ok(slug) => return Ok(Address::Project { slug }),
            Err(e) if e.status == 404 => e,
            Err(e) => return Err(e),
        };
        self.only_block_with("project").map(|block| self.named(&block, "project", rest)).ok_or(missing)
    }

    fn only_block_with(&self, kind: &str) -> Option<String> {
        let mut blocks = self.app.blocks().iter().filter(|(name, b)| self.kinds(name, b.as_ref()).contains(kind));
        blocks.next().filter(|_| blocks.next().is_none()).map(|(name, _)| name.clone())
    }

    /// Kinds a block declares or lists.
    fn kinds(&self, name: &str, block: &dyn Block) -> BTreeSet<String> {
        let declared = block.manifest().targets.into_iter().filter_map(|t| Some(t["kind"].as_str()?.to_string()));
        declared.chain(self.rows.iter().filter(|r| r.block == name).map(|r| r.kind.clone())).collect()
    }

    /// `<kind>:<id>` or `<id>` inside one block.
    fn in_block(&self, name: &str, block: &dyn Block, rest: &str) -> Option<Address> {
        let kinds = self.kinds(name, block);
        if let Some((kind, id)) = rest.split_once(':') {
            let (kind, id) = (kind.trim().to_lowercase(), id.trim());
            if kinds.contains(&kind) {
                return (!id.is_empty()).then(|| self.named(name, &kind, id));
            }
        }
        if let Some(row) = self.row(name, None, rest) {
            return Some(Address::of(row));
        }
        if let Some((kind, id)) = block.recognise(rest) {
            return Some(Address::block(name, &kind, &id));
        }
        let only = kinds.first().filter(|_| kinds.len() == 1 && !rest.contains(':'))?;
        Some(Address::block(name, only, rest))
    }

    /// The row's own id when one fits, else the id as given: a block may accept more than it lists.
    fn named(&self, block: &str, kind: &str, id: &str) -> Address {
        self.row(block, Some(kind), id).map_or_else(|| Address::block(block, kind, id), Address::of)
    }

    fn row(&self, block: &str, kind: Option<&str>, id: &str) -> Option<&Target> {
        let rows = || self.rows.iter().filter(|r| r.block == block && kind.is_none_or(|k| k == r.kind));
        let slug = id.to_lowercase();
        rows()
            .find(|r| r.id == id)
            .or_else(|| rows().find(|r| r.id.eq_ignore_ascii_case(id)))
            .or_else(|| rows().find(|r| r.slugs.contains(&slug)))
    }

    /// The only Captain, else the one on the global route.
    fn captain(&self) -> Result<Address> {
        let captains: Vec<&Target> = self.rows.iter().filter(|r| r.kind == "captain").collect();
        if let [one] = captains.as_slice() {
            return Ok(Address::of(one));
        }
        for route in routes::slot(self.app, None, None)? {
            if let Some(id) = route.target["captain"].as_str()
                && self.app.block(&route.destination).is_ok()
            {
                return Ok(Address::block(&route.destination, "captain", id));
            }
        }
        let choices: Vec<String> = captains.iter().map(|c| format!("{} ({})", c.address, c.name)).collect();
        Err(Error::new(
            400,
            "captain_target",
            match choices.as_slice() {
                [] if self.who.owner => "There is no Captain to send to.".into(),
                list if self.who.owner => format!("Choose a Captain by alias or address: {}", list.join(", ")),
                _ => "'captain' does not name one target here. Ask the owner for an alias or a full address.".into(),
            },
        ))
    }
}

/// The listed row for an address, if any.
pub async fn find(app: &SharedApp, address: &str) -> Result<Option<Target>> {
    Ok(all(app, false).await?.0.into_iter().find(|t| t.address == address))
}

/// Makes the next listing ask every block again.
pub fn invalidate(app: &SharedApp) {
    let mut blocks = app.targets.blocks.lock().unwrap_or_else(|e| e.into_inner());
    blocks.values_mut().for_each(|listing| listing.at = None);
}

#[derive(Deserialize)]
struct ListArgs {
    block: Option<String>,
    kind: Option<String>,
    query: Option<String>,
    #[serde(default)]
    refresh: bool,
}

async fn list(app: &SharedApp, who: &Caller, a: ListArgs) -> Result<Value> {
    let lower = |s: Option<String>| s.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let (block, kind, query) = (lower(a.block), lower(a.kind), lower(a.query));
    let (rows, mut errors) = all(app, a.refresh).await?;
    let mut out = vec![];
    for mut row in rows {
        let fits = |q: &String| {
            row.address.to_lowercase().contains(q)
                || row.name.to_lowercase().contains(q)
                || row.slugs.iter().any(|s| s.contains(q))
        };
        // What wakes an agent is part of the agent. It is only listed when somebody asks for the kind.
        let part = row.kind == "routine" && kind.is_none();
        if !part
            && block.as_ref().is_none_or(|b| *b == row.block)
            && kind.as_ref().is_none_or(|k| *k == row.kind)
            && query.as_ref().is_none_or(fits)
            && is_shown(app, who, &row)?
        {
            row.extra.remove("senders");
            out.push(row);
        }
    }
    errors.retain(|name, _| block.as_ref().is_none_or(|b| b == name));
    Ok(json!({"targets": out, "errors": errors, "usage": USAGE}))
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    match tool {
        "targets" => Ok(list(app, who, crate::types::args(args)?).await?.into()),
        _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
}

/// A block for tests of this directory.
#[cfg(test)]
pub(super) mod fake {
    use super::*;
    use crate::{app::App, blocks::Manifest, config::BlockCfg, config::test_config};
    use std::sync::{Arc, atomic::*};

    pub struct Fake {
        pub cfg: BlockCfg,
        pub manifest: Manifest,
        pub rows: Mutex<Result<Vec<Target>>>,
        pub listed: AtomicUsize,
        pub online: AtomicBool,
        pub found: Mutex<Result<Option<Value>>>,
        pub main: Option<String>,
    }

    #[async_trait::async_trait]
    impl Block for Fake {
        fn cfg(&self) -> &BlockCfg {
            &self.cfg
        }
        fn manifest(&self) -> Manifest {
            self.manifest.clone()
        }
        fn health(&self, _: &SharedApp, _: bool) -> Value {
            json!({"online": self.online.load(Ordering::Relaxed), "next_step": "Plug it in."})
        }
        async fn targets(&self, _: &SharedApp) -> Result<Vec<Target>> {
            self.listed.fetch_add(1, Ordering::Relaxed);
            self.rows.lock().unwrap().clone()
        }
        fn default_target(&self) -> Option<String> {
            self.main.clone()
        }
        fn recognise(&self, text: &str) -> Option<(String, String)> {
            text.starts_with("jam_").then(|| ("thread".into(), text.into()))
        }
        async fn call_tool(&self, _: &SharedApp, _: &Caller, _: &str, _: Value) -> Result<ToolOutput> {
            Ok(json!({"pending": [{"project": "soon"}, {"project": "atlas"}, {"project": null}]}).into())
        }
        async fn match_project(&self, _: &SharedApp, _: &Value) -> Result<Option<Value>> {
            self.found.lock().unwrap().clone()
        }
    }

    pub fn row(kind: &str, id: &str, name: &str, slugs: &[&str]) -> Target {
        let slugs = slugs.iter().map(|s| s.to_string()).collect();
        Target { kind: kind.into(), id: id.into(), name: name.into(), slugs, ..Default::default() }
    }

    /// Takes routes to captains, projects and threads.
    pub fn block(name: &str, rows: Vec<Target>) -> Fake {
        let targets = ["captain", "project", "thread"].map(|k| json!({"kind": k})).to_vec();
        let mut manifest = Manifest { id: name.into(), routable: true, targets, ..Default::default() };
        manifest.level.out = Some("L4");
        Fake {
            cfg: BlockCfg { name: name.into(), kind: name.into(), raw: json!({}) },
            manifest,
            rows: Mutex::new(Ok(rows)),
            listed: Default::default(),
            online: true.into(),
            found: Mutex::new(Ok(None)),
            main: None,
        }
    }

    pub fn app(cfg: Value, blocks: Vec<Fake>) -> (SharedApp, Vec<Arc<Fake>>) {
        let blocks: Vec<Arc<Fake>> = blocks.into_iter().map(Arc::new).collect();
        let named = blocks.iter().map(|b| (b.cfg.name.clone(), b.clone() as Arc<dyn Block>)).collect();
        (App::for_tests_with(test_config(cfg), named), blocks)
    }

    pub fn owner() -> Caller {
        Caller::system("test")
    }
    /// A key without owner access.
    pub fn agent(name: &str) -> Caller {
        Caller { agent: name.into(), auth: AuthKind::Key, owner: false, trust: Trust::Agent, ..owner() }
    }
}

#[cfg(test)]
mod tests {
    use super::{fake::*, *};
    use std::sync::atomic::Ordering;

    async fn to(app: &SharedApp, who: &Caller, text: &str) -> String {
        resolve(app, who, text).await.map_or_else(|e| format!("{}: {}", e.code, e.message), |a| a.text())
    }

    fn project(app: &SharedApp, slug: &str, private: bool) {
        projects::create(app, &owner(), slug, slug, "", Value::Null, private).unwrap();
    }

    #[tokio::test]
    async fn rows_have_address_level_and_order() {
        let (app, _) = app(
            json!({"targets": {"priority": ["beta:captain"]}}),
            vec![
                block("alpha", vec![row("captain", "c1", "Atlas One!", &[])]),
                block("beta", vec![row("captain", "c2", "Second", &["atlas-one", "second"])]),
            ],
        );
        project(&app, "second", false);
        let out = call(&app, &owner(), "targets", json!({})).await.unwrap().structured;
        let rows: Vec<&Value> = out["targets"].as_array().unwrap().iter().filter(|r| r["block"] != "agent").collect();
        assert_eq!(
            json!(rows).to_string(),
            json!([
                {"address": "beta:captain:c2", "block": "beta", "kind": "captain", "id": "c2", "name": "Second",
                 "slugs": ["atlas-one", "second"], "level": "L4"},
                {"address": "alpha:captain:c1", "block": "alpha", "kind": "captain", "id": "c1", "name": "Atlas One!",
                 "slugs": [], "level": "L4"},
                {"address": "project:second", "block": "project", "kind": "project", "id": "second", "name": "second",
                 "slugs": [], "level": null, "routed_to": null},
            ])
            .to_string()
        );
        assert_eq!(out["errors"], json!({}));
        assert!(out["usage"].is_string());
    }

    #[tokio::test]
    async fn lists_are_cached_and_survive_a_failure() {
        let (app, blocks) = app(json!({}), vec![block("alpha", vec![row("captain", "c1", "One", &[])])]);
        let count = || blocks[0].listed.load(Ordering::Relaxed);
        all(&app, false).await.unwrap();
        all(&app, false).await.unwrap();
        assert_eq!(count(), 1);
        invalidate(&app);
        all(&app, false).await.unwrap();
        assert_eq!(count(), 2);

        *blocks[0].rows.lock().unwrap() = Err(Error::upstream("x".repeat(400)));
        let (rows, errors) = all(&app, true).await.unwrap();
        assert!(rows.iter().any(|r| r.address == "alpha:captain:c1"));
        assert_eq!(errors["alpha"].chars().count(), 300);
        *blocks[0].rows.lock().unwrap() = Err(Error::internal("disk path"));
        assert_eq!(all(&app, true).await.unwrap().1["alpha"], "internal error");
    }

    #[tokio::test]
    async fn filters_apply_together() {
        let rows = vec![row("captain", "c1", "One", &["first"]), row("thread", "t1", "Two", &[])];
        let (app, _) = app(json!({}), vec![block("alpha", rows)]);
        let addresses = async |who: Caller, args: Value| -> Vec<String> {
            let out = call(&app, &who, "targets", args).await.unwrap().structured;
            out["targets"].as_array().unwrap().iter().map(|r| r["address"].as_str().unwrap().into()).collect()
        };
        assert_eq!(addresses(owner(), json!({"block": "Alpha", "query": "FIRS"})).await, ["alpha:captain:c1"]);
        assert_eq!(addresses(owner(), json!({"kind": "thread"})).await, ["alpha:thread:t1"]);
        let mut limited = agent("claude");
        limited.limits.targets = Some(vec!["alpha:thread:t1".into()]);
        assert_eq!(addresses(limited.clone(), json!({})).await, ["alpha:thread:t1"]);
        limited.limits.targets = Some(vec!["codex".into()]);
        assert!(addresses(limited.clone(), json!({"block": "alpha"})).await.is_empty());
        assert!(allowed(&limited, "agent:codex", &[]) && !allowed(&limited, "agent:codex-2", &[]));
    }

    #[test]
    fn clashes_and_aliases() {
        let make = |block: &str, id: &str, slugs: &[&str]| Target {
            address: format!("{block}:x:{id}"),
            block: block.into(),
            ..row("x", id, id, slugs)
        };
        let base = || {
            vec![
                make("project", "p", &["same", "p"]),
                make("agent", "a", &["same", "codex"]),
                make("zed", "z", &["same", "z"]),
            ]
        };
        let mut rows = base();
        rank(&mut rows, &[]);
        assert_eq!(rows.iter().map(|r| r.slugs.join(" ")).collect::<Vec<_>>(), ["same z", "codex", "p"]);
        let mut rows = base();
        rank(&mut rows, &["project".into(), "agent:*".into(), "ze".into()]);
        assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["p", "a", "z"]);

        let alias = |a: &str, t: &str| (a.to_string(), t.to_string());
        let list = [alias("same", "zed:x:z"), alias("same", "p"), alias("codex", "z"), alias("short", "P")];
        apply_aliases(&mut rows, &list, &["codex".into()]);
        assert_eq!(rows.iter().map(|r| r.slugs.join(" ")).collect::<Vec<_>>(), ["p short", "codex", "z same"]);
    }

    #[tokio::test]
    async fn captain_needs_one_choice() {
        let (app, blocks) = app(json!({}), vec![block("alpha", vec![])]);
        assert!(to(&app, &owner(), "captain").await.starts_with("captain_target:"));
        let set = |ids: &[&str]| {
            *blocks[0].rows.lock().unwrap() = Ok(ids.iter().map(|i| row("captain", i, i, &[])).collect());
            invalidate(&app);
        };
        set(&["c1"]);
        assert_eq!(to(&app, &agent("claude"), "Captain").await, "alpha:captain:c1");
        set(&["c1", "c2"]);
        assert!(to(&app, &owner(), "captain").await.contains("alpha:captain:c2"));
        let other = to(&app, &agent("claude"), "captain").await;
        assert!(other.starts_with("captain_target:") && !other.contains("alpha"));
        routes::set(&app, &owner(), json!({"target": "alpha:captain:c2"})).unwrap();
        assert_eq!(to(&app, &agent("claude"), "captain").await, "alpha:captain:c2");
    }

    #[tokio::test]
    async fn addresses_resolve_in_order() {
        let rows = vec![row("captain", "Cap_1", "Atlas", &["atlas"]), row("thread", "t1", "Night", &["night"])];
        let mut alpha = block("alpha", rows);
        alpha.main = Some("captain:Cap_1".into());
        let cfg =
            json!({"targets": {"aliases": {"boss": "ATLAS", "deep": "alpha:thread:unlisted", "captain": "night"}}});
        let (app, _) = app(cfg, vec![alpha]);
        project(&app, "web", false);
        project(&app, "secret", true);
        let who = agent("claude");
        for (text, want) in [
            ("owner", "agent:owner"),
            ("Agent:Owner", "agent:owner"),
            ("alpha:captain:cap_1", "alpha:captain:Cap_1"),
            ("ALPHA:cap_1", "alpha:captain:Cap_1"),
            ("alpha:Atlas", "alpha:captain:Cap_1"),
            ("alpha:thread:t99", "alpha:thread:t99"),
            ("alpha:jam_7", "alpha:thread:jam_7"),
            ("alpha", "alpha:captain:Cap_1"),
            ("project:Web", "project:web"),
            ("project:project_9", "alpha:project:project_9"),
            ("project:secret", "alpha:project:secret"),
            ("captain:atlas", "alpha:captain:Cap_1"),
            ("thread:T1", "alpha:thread:t1"),
            ("jam_12", "alpha:thread:jam_12"),
            ("web", "project:web"),
            ("NIGHT", "alpha:thread:t1"),
            ("boss", "alpha:captain:Cap_1"),
            ("deep", "alpha:thread:unlisted"),
            ("captain", "alpha:captain:Cap_1"),
        ] {
            assert_eq!(to(&app, &who, text).await, want, "{text}");
        }
        for text in ["nobody-here", "alpha:", "alpha:robot:1", "secret", "agent:nobody-here", "nobody:web"] {
            assert!(to(&app, &who, text).await.starts_with("not_found:"), "{text}");
        }
        assert_eq!(to(&app, &owner(), "secret").await, "project:secret");
        assert!(to(&app, &who, " ").await.starts_with("invalid_request:"));
    }

    #[tokio::test]
    async fn several_blocks_with_projects_leave_the_name_open() {
        let (app, _) = app(json!({}), vec![block("alpha", vec![]), block("beta", vec![])]);
        assert!(to(&app, &owner(), "project:x").await.starts_with("not_found:"));
        assert!(to(&app, &owner(), "captain:x").await.starts_with("not_found:"));
    }

    #[tokio::test]
    async fn rows_with_senders_are_hidden_from_others() {
        let mut hook = row("captain", "h", "Hook", &["hook"]);
        hook.extra.insert("senders".into(), json!(["agent:claude"]));
        let (app, _) = app(json!({}), vec![block("alpha", vec![hook])]);
        assert_eq!(to(&app, &agent("claude"), "hook").await, "alpha:captain:h");
        assert!(to(&app, &agent("codex"), "hook").await.starts_with("not_found:"));
        let list =
            async |who| list(&app, &who, args(json!({"block": "alpha"})).unwrap()).await.unwrap()["targets"].clone();
        assert_eq!(list(agent("codex")).await, json!([]));
        assert!(list(agent("claude")).await[0].get("senders").is_none());
    }

    #[tokio::test]
    async fn saved_aliases() {
        let (app, _) = app(
            json!({"targets": {"aliases": {"fixed": "alpha:captain:c1"}}}),
            vec![block("alpha", vec![row("captain", "c1", "One", &["one"])])],
        );
        let set = async |alias: &str, target: &str| set_alias(&app, &owner(), alias, target).await;
        let saved = set(" Uno ", "alpha:captain:c1").await.unwrap();
        assert_eq!(saved["alias"], "uno");
        assert_eq!(aliases(&app).unwrap(), [saved]);
        assert_eq!(to(&app, &agent("claude"), "uno").await, "alpha:captain:c1");
        for taken in ["uno", "one", "fixed", "captain"] {
            assert_eq!(set(taken, "alpha:captain:c1").await.unwrap_err().code, "alias_taken", "{taken}");
        }
        assert_eq!(set("no good", "alpha:captain:c1").await.unwrap_err().code, "invalid_alias");
        assert_eq!(set("two", "one").await.unwrap_err().code, "target_not_found");
        assert_eq!(remove_alias(&app, &owner(), "UNO").unwrap(), json!({"alias": "uno", "removed": true}));
        assert_eq!(remove_alias(&app, &owner(), "uno").unwrap_err().code, "alias_not_found");
    }
}
