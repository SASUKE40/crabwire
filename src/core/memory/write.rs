//! Changes to entries: write, edit, delete, move, promote and restore.

use super::{
    entry::{self, Entry, MAX_TITLE},
    grants::{self, check_change, check_write},
    place::{Scope, check_key, check_namespace},
    read::{EntryRef, find},
};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{access, audit},
    types::*,
    util,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
pub struct WriteArgs {
    pub scope: String,
    pub namespace: String,
    pub title: String,
    pub body: String,
    pub key: Option<String>,
    pub tags: Option<Vec<String>>,
    pub id: Option<String>,
    #[serde(default)]
    pub mode: Mode,
    pub project: Option<String>,
    #[serde(default)]
    pub confirm_general: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Replace,
    Append,
}

/// Audits a change and tells the console and the mirror about it.
pub fn done(app: &SharedApp, who: &Caller, action: &str, target: impl Into<String>) {
    audit::record(app, audit::Entry::by(who, "memory", action).target(target));
    app.bus.emit(Event::Changed { topic: "memory" });
}

pub fn check_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE {
        return Err(Error::invalid(format!("title must have 1 to {MAX_TITLE} characters")));
    }
    Ok(title)
}

pub fn check_general(scope: &Scope, confirmed: bool) -> Result<()> {
    if *scope == Scope::General && !confirmed {
        return Err(Error::invalid(
            "Notes about one project belong in project:<slug>. To store this for every project, ask the owner first \
             and pass confirm_general=true.",
        ));
    }
    Ok(())
}

/// Scope of a write from its `scope` and `project` arguments, which must agree.
pub fn target_scope(scope: &str, project: Option<&str>) -> Result<Scope> {
    let scope = Scope::parse(scope)?;
    if let (Scope::Project(_), Some(project)) = (&scope, project)
        && Scope::project(project)? != scope
    {
        return Err(Error::invalid(format!("project '{project}' does not match scope '{scope}'; pass one of them")));
    }
    Ok(scope)
}

pub fn duplicate(found: &Entry) -> Value {
    json!({"action": "duplicate", "id": found.id, "path": found.path()})
}

pub fn write(app: &SharedApp, who: &Caller, a: WriteArgs) -> Result<Value> {
    let scope = target_scope(&a.scope, a.project.as_deref())?;
    check_namespace(&a.namespace)?;
    a.key.as_deref().map_or(Ok(()), check_key)?;
    let title = check_title(&a.title)?;
    if a.body.trim().is_empty() {
        return Err(Error::invalid("body is empty"));
    }
    entry::check_body(&a.body)?;
    check_general(&scope, a.confirm_general)?;
    check_write(app, who, &scope)?;

    let tags = a.tags.as_deref().map(entry::clean_tags);
    let out = app.store.tx(|tx| {
        let found = match (&a.id, &a.key) {
            (Some(id), _) => Some(
                entry::by_id(tx, id)?
                    .filter(|e| e.deleted_at.is_none() && e.scope == scope.to_string())
                    .ok_or_else(grants::not_found)?,
            ),
            (None, Some(key)) => entry::by_slot(tx, &scope.to_string(), &a.namespace, key)?,
            (None, None) => {
                if let Some(found) = entry::by_content(tx, &scope.to_string(), &a.body)? {
                    return Ok(duplicate(&found));
                }
                None
            }
        };
        let (action, entry) = match found {
            Some(mut e) => {
                check_change(who, &e)?;
                let append = a.mode == Mode::Append;
                let body = if append { format!("{}\n\n{}", e.body, a.body) } else { a.body.clone() };
                entry::check_body(&body)?;
                e.set_body(who, body, append);
                e.title = title.into();
                e.namespace = a.namespace.clone();
                e.key = a.key.clone().or(e.key);
                if let Some(tags) = &tags {
                    let kept = if append { e.tags.as_slice() } else { &[] };
                    e.tags = entry::clean_tags(&[kept, tags].concat());
                }
                e.updated_at = util::now();
                (if append { "append" } else { "replace" }, e)
            }
            None => {
                let mut e = Entry::new(who, &scope, &a.namespace, a.key.as_deref(), title, &a.body);
                e.tags = tags.clone().unwrap_or_default();
                ("create", e)
            }
        };
        entry.save(tx, action, &who.agent)?;
        Ok(json!({
            "action": action, "id": entry.id, "path": entry.path(), "scope": entry.scope,
            "namespace": entry.namespace, "key": entry.key, "title": entry.title,
            "updated_at": util::iso(entry.updated_at), "source": entry.source,
        }))
    })?;
    if out["action"] != "duplicate" {
        done(app, who, "memory_write", out["path"].as_str().unwrap_or_default());
    }
    Ok(out)
}

/// Runs `f` on the present state of an entry found earlier, in one transaction, after checking the caller's rights.
pub fn change<T>(
    app: &SharedApp,
    who: &Caller,
    found: &Entry,
    f: impl FnOnce(&Connection, Entry) -> Result<T>,
) -> Result<T> {
    check_write(app, who, &Scope::parse(&found.scope)?)?;
    app.store.tx(|tx| {
        let e = entry::by_id(tx, &found.id)?.ok_or_else(grants::not_found)?;
        if e.scope != found.scope || e.deleted_at.is_some() != found.deleted_at.is_some() {
            return Err(Error::conflict(format!("memory {} was just moved or deleted; read it again", e.id)));
        }
        check_change(who, &e)?;
        f(tx, e)
    })
}

/// The owner's edit form: title, body and, when given, tags of one entry.
pub fn edit(
    app: &SharedApp,
    who: &Caller,
    id: &str,
    title: &str,
    body: &str,
    tags: Option<&[String]>,
) -> Result<Value> {
    let title = check_title(title)?;
    entry::check_body(body)?;
    let found = find(app, who, &EntryRef::id(id), false)?;
    let out = change(app, who, &found, |tx, mut e| {
        if e.body != body {
            e.set_body(who, body.into(), false);
        }
        e.title = title.into();
        if let Some(tags) = tags {
            e.tags = entry::clean_tags(tags);
        }
        e.updated_at = util::now();
        e.save(tx, "edit", &who.agent)?;
        Ok(e)
    })?;
    done(app, who, "memory_edit", out.path());
    Ok(out.json())
}

pub fn delete(app: &SharedApp, who: &Caller, target: &EntryRef) -> Result<Value> {
    let found = find(app, who, target, false)?;
    change(app, who, &found, |tx, mut e| {
        e.deleted_at = Some(util::now());
        e.deleted_by = Some(who.agent.clone());
        e.save(tx, "delete", &who.agent)
    })?;
    done(app, who, "memory_delete", found.path());
    Ok(json!({"deleted": found.id}))
}

pub fn move_to(app: &SharedApp, who: &Caller, id: &str, to: &str) -> Result<Value> {
    let to = Scope::parse(to)?;
    if to == Scope::General {
        return Err(Error::invalid("Entries reach general only with memory_promote, which the owner can call."));
    }
    relocate(app, who, id, &to, "move")
}

pub fn promote(app: &SharedApp, who: &Caller, id: &str) -> Result<Value> {
    access::require_owner(who)?;
    relocate(app, who, id, &Scope::General, "promote")
}

fn relocate(app: &SharedApp, who: &Caller, id: &str, to: &Scope, action: &str) -> Result<Value> {
    let found = find(app, who, &EntryRef::id(id), false)?;
    if found.scope == to.to_string() {
        return Err(Error::invalid(format!("memory {id} is already in {to}")));
    }
    check_write(app, who, to)?;
    let path = change(app, who, &found, |tx, mut e| {
        e.scope = to.to_string();
        e.updated_at = util::now();
        e.save(tx, action, &who.agent)?;
        Ok(e.path())
    })?;
    let entry = audit::Entry::by(who, "memory", &format!("memory_{action}")).target(path);
    audit::record(app, entry.outcome("ok", format!("from {}", found.scope)));
    app.bus.emit(Event::Changed { topic: "memory" });
    Ok(json!({"moved": found.id, "from": found.scope, "to": to.to_string()}))
}

/// Brings back the content of a revision, and the entry itself when it was deleted. Its place stays the present one.
/// Trust comes from the revision, so restoring never raises it.
pub fn restore(app: &SharedApp, who: &Caller, target: &EntryRef, rev: i64) -> Result<Value> {
    let owner: Option<String> = app.store.with(|c| {
        use rusqlite::OptionalExtension;
        Ok(c.query_row("SELECT entry FROM memory_history WHERE rev=?1", [rev], |r| r.get(0)).optional()?)
    })?;
    let owner = owner.ok_or_else(grants::not_found)?;
    let found = find(app, who, &EntryRef::id(&owner), true)?;
    let matches = match (&target.id, &target.path) {
        (Some(id), _) => *id == found.id,
        (None, Some(path)) => super::place::Place::parse(path)?.to_string() == found.path(),
        (None, None) => true,
    };
    if !matches {
        return Err(grants::not_found());
    }
    let path = change(app, who, &found, |tx, mut e| {
        let old = tx.query_row("SELECT * FROM memory_history WHERE rev=?1", [rev], entry::Revision::from_row)?;
        e.title = old.title;
        e.body = old.body;
        e.tags = old.tags;
        e.content_by = old.content_by;
        e.level = old.level;
        e.imported_by = old.imported_by;
        e.source = who.agent.clone();
        e.writer = who.client_id.clone();
        e.deleted_at = None;
        e.deleted_by = None;
        e.updated_at = util::now();
        e.save(tx, "restore", &who.agent)?;
        Ok(e.path())
    })?;
    done(app, who, "memory_restore", path.clone());
    Ok(json!({"id": found.id, "path": path, "restored": rev}))
}
