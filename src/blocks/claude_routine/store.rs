//! Where Claude routines are kept: the config file, the table of added ones, primary marks and open registrations.

use super::{KIND_NAME, trigger_id};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::routines::{self, Listed},
    config::BlockCfg,
    core::{claims, wakes::Routine},
    util,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS claude_routines (
    block TEXT NOT NULL, name TEXT NOT NULL, routine_id TEXT NOT NULL, agent TEXT NOT NULL, project TEXT, title TEXT,
    token BLOB NOT NULL, created_by TEXT NOT NULL, created_at REAL NOT NULL, PRIMARY KEY (block, name)
);
CREATE TABLE IF NOT EXISTS claude_routine_primary (
    block TEXT NOT NULL, agent TEXT NOT NULL, project TEXT NOT NULL, name TEXT NOT NULL,
    PRIMARY KEY (block, agent, project)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS claude_registrations (
    id TEXT PRIMARY KEY, code TEXT NOT NULL UNIQUE, block TEXT NOT NULL, name TEXT NOT NULL, routine_id TEXT NOT NULL,
    project TEXT, new_project TEXT, title TEXT, is_primary INTEGER, replaces TEXT, requested_by TEXT NOT NULL,
    created_at REAL NOT NULL, expires_at REAL NOT NULL, closed_at REAL
);
CREATE TABLE IF NOT EXISTS claude_pickups (
    id INTEGER PRIMARY KEY, block TEXT NOT NULL, routine TEXT NOT NULL, handle TEXT NOT NULL, project TEXT,
    text TEXT NOT NULL, sender TEXT NOT NULL, trust TEXT NOT NULL, at REAL NOT NULL, UNIQUE (block, routine, handle)
);
";

/// A renamed agent keeps the registrations it asked for and the routines it added.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE claude_registrations SET requested_by=?2 WHERE requested_by=?1", [from, to])?;
    tx.execute("UPDATE claude_routines SET created_by=?2 WHERE created_by=?1", [from, to])?;
    Ok(())
}

pub(super) const LINK_LIFE: f64 = claims::LINK_LIFE;

/// Where the token is. Never shown.
#[derive(Clone)]
pub(super) enum Secret {
    /// Environment variable, or the claimed value of that name.
    Named(String),
    Sealed(Vec<u8>),
}

#[derive(Clone)]
pub(super) struct Entry {
    pub name: String,
    pub routine_id: Option<String>,
    pub agent: String,
    pub project: Option<String>,
    /// Title of the Claude Project it runs in.
    pub title: Option<String>,
    pub slugs: Vec<String>,
    pub secret: Secret,
    pub marked: bool,
    /// The marked one of its agent and project, else the first.
    pub primary: bool,
    pub created_by: Option<String>,
    pub created_at: Option<f64>,
}

impl Entry {
    pub fn is_stored(&self) -> bool {
        matches!(self.secret, Secret::Sealed(_))
    }

    pub fn token(&self, app: &SharedApp, block: &str) -> Option<String> {
        match &self.secret {
            Secret::Named(name) => claims::secret(app, name),
            Secret::Sealed(sealed) => unseal(app, block, &self.name, sealed),
        }
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && !t.contains(|c: char| c.is_control() || c.is_whitespace() || !c.is_ascii()))
    }

    /// Trigger id and token, when both are there.
    pub fn credentials(&self, app: &SharedApp, block: &str) -> Option<(String, String)> {
        Some((self.routine_id.clone()?, self.token(app, block)?))
    }

    pub fn routine(&self, block: &str) -> Routine {
        Routine {
            block: block.into(),
            name: self.name.clone(),
            agent: self.agent.clone(),
            project: self.project.clone(),
            primary: self.marked,
        }
    }

    pub fn listed(&self, block: &str) -> Listed {
        Listed { routine: self.routine(block), title: self.title.clone(), slugs: self.slugs.clone() }
    }
}

pub(super) fn default_env(name: &str) -> String {
    format!("CLAUDE_ROUTINE_TOKEN_{}", name.to_uppercase().replace('-', "_"))
}

/// Routines of the config, with their own primary marks.
pub(super) fn configured(cfg: &BlockCfg) -> Result<Vec<Entry>> {
    routines::rows(cfg)?.into_iter().map(|(name, path, row)| read_config(name, &path, &row)).collect()
}

fn read_config(name: String, path: &str, row: &Value) -> Result<Entry> {
    let agent = routines::text_of(row, "agent", path)?.unwrap_or_else(|| super::AGENT.into()).to_lowercase();
    if !crate::core::agents::valid_name(&agent) {
        return Err(Error::invalid(format!("{path}.agent must be an agent name")));
    }
    let slugs = match row.get("slugs") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(one)) => vec![one.trim().to_lowercase()],
        Some(Value::Array(list)) => list.iter().map(|s| s.as_str().unwrap_or_default().trim().to_lowercase()).collect(),
        _ => vec![String::new()],
    };
    if !slugs.iter().all(|s| routines::valid_name(s)) {
        return Err(Error::invalid(format!(
            "{path}.slugs must be a list of names with 1 to 40 lowercase letters, digits and dashes"
        )));
    }
    let primary = routines::flag_of(row, "primary", path)?;
    Ok(Entry {
        routine_id: routines::text_of(row, "routine_id", path)?.as_deref().and_then(trigger_id),
        agent,
        project: routines::project_of(row, path)?,
        title: routines::text_of(row, "name", path)?,
        slugs,
        secret: Secret::Named(routines::env_name(row, "token_env", path)?.unwrap_or_else(|| default_env(&name))),
        marked: primary,
        primary,
        created_by: None,
        created_at: None,
        name,
    })
}

/// Every routine of a block: config order, then the order they were added in.
pub(super) fn entries(app: &SharedApp, cfg: &BlockCfg) -> Result<Vec<Entry>> {
    app.store.with(|c| entries_in(c, cfg))
}

fn entries_in(c: &Connection, cfg: &BlockCfg) -> Result<Vec<Entry>> {
    let mut out = configured(cfg)?;
    let mut q = c.prepare(
        "SELECT name, routine_id, agent, project, title, token, created_by, created_at FROM claude_routines
         WHERE block=?1 ORDER BY created_at, rowid",
    )?;
    let added = q.query_map([&cfg.name], |r| {
        Ok(Entry {
            name: r.get(0)?,
            routine_id: r.get(1)?,
            agent: r.get(2)?,
            project: r.get(3)?,
            title: r.get(4)?,
            slugs: vec![],
            secret: Secret::Sealed(r.get(5)?),
            marked: false,
            primary: false,
            created_by: r.get(6)?,
            created_at: r.get(7)?,
        })
    })?;
    for entry in added {
        let entry = entry?;
        if !out.iter().any(|e| e.name == entry.name) {
            out.push(entry);
        }
    }
    let mut q = c.prepare("SELECT agent, project, name FROM claude_routine_primary WHERE block=?1")?;
    let marks = q.query_map([&cfg.name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    for mark in marks {
        let (agent, project, name): (String, String, String) = mark?;
        let group = |e: &Entry| e.agent == agent && e.project.as_deref().unwrap_or_default() == project;
        if out.iter().any(|e| group(e) && e.name == name) {
            out.iter_mut().filter(|e| group(e)).for_each(|e| e.marked = e.name == name);
        }
    }
    let primary = routines::settle_primary(out.iter().map(|e| (e.agent.as_str(), e.project.as_deref(), e.marked)));
    out.iter_mut().zip(primary).for_each(|(e, primary)| e.primary = primary);
    Ok(out)
}

pub(super) fn find(app: &SharedApp, cfg: &BlockCfg, name: &str) -> Result<Option<Entry>> {
    Ok(entries(app, cfg)?.into_iter().find(|e| e.name == name))
}

fn context(block: &str, name: &str) -> String {
    format!("{KIND_NAME}:{block}:{name}")
}

fn unseal(app: &SharedApp, block: &str, name: &str, sealed: &[u8]) -> Option<String> {
    let plain = app.sealer.open(&context(block, name), sealed);
    if plain.is_err() {
        tracing::error!(block, name, "the stored routine token cannot be read with this instance key");
    }
    String::from_utf8(plain.ok()?).ok()
}

/// What `routine_add` and a finished registration save.
pub(super) struct Added<'a> {
    pub name: &'a str,
    pub routine_id: &'a str,
    pub project: Option<&'a str>,
    pub title: Option<&'a str>,
    pub token: &'a str,
    /// `None` leaves the mark as it is.
    pub primary: Option<bool>,
    pub by: &'a str,
}

/// Adds a routine or changes the stored one of that name. Refuses the name of another routine unless `replace` is set.
pub(super) fn save(app: &SharedApp, c: &Connection, cfg: &BlockCfg, new: &Added, replace: bool) -> Result<()> {
    if configured(cfg)?.iter().any(|e| e.name == new.name) {
        return Err(Error::conflict(format!(
            "Routine {} is set in the config file. Change it there, or choose another name.",
            new.name
        )));
    }
    let other: Option<String> = c
        .query_row("SELECT routine_id FROM claude_routines WHERE block=?1 AND name=?2", [&cfg.name, new.name], |r| {
            r.get(0)
        })
        .optional()?;
    if other.is_some_and(|id| id != new.routine_id) && !replace {
        return Err(Error::conflict(format!(
            "Another routine is already called {}. Choose another name, or pass replace=true.",
            new.name
        )));
    }
    let sealed = app.sealer.seal(&context(&cfg.name, new.name), new.token.as_bytes());
    c.execute(
        "INSERT INTO claude_routines VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT (block, name) DO UPDATE SET routine_id=excluded.routine_id, project=excluded.project,
             title=CASE WHEN routine_id=excluded.routine_id THEN coalesce(excluded.title, title) ELSE excluded.title END,
             token=excluded.token",
        params![
            cfg.name,
            new.name,
            new.routine_id,
            super::AGENT,
            new.project,
            new.title,
            sealed,
            new.by,
            util::now()
        ],
    )?;
    let project = new.project.unwrap_or_default();
    // A mark does not follow a routine into another project.
    c.execute(
        "DELETE FROM claude_routine_primary WHERE block=?1 AND name=?2 AND (project<>?3 OR ?4=0)",
        params![cfg.name, new.name, project, new.primary.unwrap_or(true)],
    )?;
    if new.primary == Some(true) {
        mark(c, &cfg.name, super::AGENT, project, new.name)?;
    }
    Ok(())
}

/// Gives a stored routine another token and changes nothing else.
pub(super) fn replace_token(app: &SharedApp, c: &Connection, block: &str, name: &str, token: &str) -> Result<()> {
    let sealed = app.sealer.seal(&context(block, name), token.as_bytes());
    c.execute("UPDATE claude_routines SET token=?3 WHERE block=?1 AND name=?2", params![block, name, sealed])?;
    Ok(())
}

/// Makes a routine the primary one of its agent and project.
pub(super) fn mark(c: &Connection, block: &str, agent: &str, project: &str, name: &str) -> Result<()> {
    c.execute("INSERT OR REPLACE INTO claude_routine_primary VALUES (?1,?2,?3,?4)", [block, agent, project, name])?;
    Ok(())
}

/// Removes a stored routine with everything that belongs to it. False when there is none.
pub(super) fn remove(app: &SharedApp, block: &str, name: &str) -> Result<bool> {
    app.store.tx(|tx| {
        let removed = tx.execute("DELETE FROM claude_routines WHERE block=?1 AND name=?2", [block, name])? > 0;
        if removed {
            tx.execute("DELETE FROM claude_routine_primary WHERE block=?1 AND name=?2", [block, name])?;
            tx.execute("DELETE FROM claude_pickups WHERE block=?1 AND routine=?2", [block, name])?;
            tx.execute(
                "UPDATE claude_registrations SET closed_at=?3
                 WHERE block=?1 AND name=?2 AND replaces IS NOT NULL AND closed_at IS NULL",
                params![block, name, util::now()],
            )?;
        }
        Ok(removed)
    })
}

// ---- Registrations ----

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct NewProject {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// A routine whose token the owner still has to enter.
#[derive(Debug, Clone)]
pub(super) struct Registration {
    /// Names it in the console; opening it needs the owner's session.
    pub id: String,
    pub block: String,
    pub name: String,
    pub routine_id: String,
    pub project: Option<String>,
    /// Set when the project is created with the routine.
    pub new_project: Option<NewProject>,
    pub title: Option<String>,
    pub primary: Option<bool>,
    /// Version of the credentials it may replace, for a rejected token.
    pub replaces: Option<String>,
    pub requested_by: String,
    pub created_at: f64,
    pub expires_at: f64,
}

const REGISTRATION: &str = "SELECT id, block, name, routine_id, project, new_project, title, is_primary, replaces, \
     requested_by, created_at, expires_at FROM claude_registrations WHERE closed_at IS NULL AND expires_at>?1";

fn read_registration(r: &Row) -> rusqlite::Result<Registration> {
    let new_project: Option<String> = r.get(5)?;
    Ok(Registration {
        id: r.get(0)?,
        block: r.get(1)?,
        name: r.get(2)?,
        routine_id: r.get(3)?,
        project: r.get(4)?,
        new_project: new_project.map(|text| serde_json::from_str(&text).unwrap_or_default()),
        title: r.get(6)?,
        primary: r.get(7)?,
        replaces: r.get(8)?,
        requested_by: r.get(9)?,
        created_at: r.get(10)?,
        expires_at: r.get(11)?,
    })
}

/// Saves a registration and returns the secret code of its link.
pub(super) fn open(c: &Connection, reg: &Registration) -> Result<String> {
    let code = util::token(32);
    c.execute("DELETE FROM claude_registrations WHERE expires_at<?1", [util::now() - 86_400.0])?;
    c.execute(
        "INSERT INTO claude_registrations VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,NULL)",
        params![
            reg.id,
            util::sha256_hex(&code),
            reg.block,
            reg.name,
            reg.routine_id,
            reg.project,
            reg.new_project.as_ref().map(serde_json::to_string).transpose()?,
            reg.title,
            reg.primary,
            reg.replaces,
            reg.requested_by,
            reg.created_at,
            reg.expires_at
        ],
    )?;
    Ok(code)
}

/// Usable registrations, oldest first. Links that replace a rejected token come only from [`usable`].
pub(super) fn pending(c: &Connection, block: Option<&str>) -> Result<Vec<Registration>> {
    let sql = format!("{REGISTRATION} AND replaces IS NULL AND (?2 IS NULL OR block=?2) ORDER BY created_at, rowid");
    Ok(c.prepare(&sql)?.query_map(params![util::now(), block], read_registration)?.collect::<rusqlite::Result<_>>()?)
}

#[derive(Debug, Clone)]
pub(super) enum Key {
    Code(String),
    Id(String),
}

/// The registration behind a link, while it can be used.
pub(super) fn usable(app: &SharedApp, c: &Connection, key: &Key) -> Result<Option<Registration>> {
    let (column, value) = match key {
        Key::Code(code) => ("code", util::sha256_hex(code)),
        Key::Id(id) => ("id", id.clone()),
    };
    let sql = format!("{REGISTRATION} AND {column}=?2");
    let found = c.query_row(&sql, params![util::now(), value], read_registration).optional()?;
    let Some(reg) = found else { return Ok(None) };
    let current = match reg.replaces {
        Some(_) => stored_version(app, c, &reg.block, &reg.name)?,
        None => None,
    };
    Ok(Some(reg).filter(|r| r.replaces == current))
}

/// Version of the credentials that a stored routine has now.
fn stored_version(app: &SharedApp, c: &Connection, block: &str, name: &str) -> Result<Option<String>> {
    let sql = "SELECT routine_id, token FROM claude_routines WHERE block=?1 AND name=?2";
    let row: Option<(String, Vec<u8>)> = c.query_row(sql, [block, name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((id, sealed)) = row else { return Ok(None) };
    Ok(unseal(app, block, name, &sealed).map(|token| routines::version(&[&id, &token])))
}

/// The usable link that replaces these rejected credentials, if there is one.
pub(super) fn replacement(c: &Connection, block: &str, name: &str, version: &str) -> Result<Option<Registration>> {
    let sql = format!("{REGISTRATION} AND block=?2 AND name=?3 AND replaces=?4");
    Ok(c.query_row(&sql, params![util::now(), block, name, version], read_registration).optional()?)
}

/// Closes a registration. False when somebody was faster.
pub(super) fn close(c: &Connection, id: &str) -> Result<bool> {
    let sql = "UPDATE claude_registrations SET closed_at=?2 WHERE id=?1 AND closed_at IS NULL AND expires_at>?2";
    Ok(c.execute(sql, params![id, util::now()])? > 0)
}
