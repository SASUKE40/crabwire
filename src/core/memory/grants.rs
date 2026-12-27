//! Which scopes a caller may use, and which ones a read covers.

use super::{
    entry::Entry,
    place::{Scope, no_project},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, audit, projects},
    types::*,
};
use serde_json::Value;

pub fn not_found() -> Error {
    Error::not_found("memory not found")
}

/// The project row, private and archived ones included.
pub fn project(app: &SharedApp, slug: &str) -> Result<Option<Value>> {
    #[cfg(test)]
    if let Some(row) = app.memory.projects.lock().unwrap().iter().find(|p| p["slug"] == slug) {
        return Ok(Some(row.clone()));
    }
    projects::get(app, slug)
}

pub fn projects(app: &SharedApp) -> Result<Vec<String>> {
    let rows = projects::all(app, true)?;
    #[cfg(test)]
    let rows = [rows, app.memory.projects.lock().unwrap().clone()].concat();
    Ok(rows.iter().filter_map(|p| p["slug"].as_str().map(str::to_string)).collect())
}

fn flag(row: &Value, name: &str) -> bool {
    row[name].as_bool().unwrap_or(false)
}

/// Whether `who` holds a grant. A project that does not exist is granted to nobody.
pub fn granted(app: &SharedApp, who: &Caller, scope: &Scope) -> Result<bool> {
    let open = match scope {
        Scope::General => true,
        Scope::Agent(name) => *name == who.agent,
        Scope::Project(slug) => match project(app, slug)? {
            Some(row) => !flag(&row, "private"),
            None => return Ok(false),
        },
    };
    if who.owner {
        return Ok(true);
    }
    let named = |list: &[String]| list.iter().any(|s| *s == scope.to_string());
    Ok(match (&who.grants, &who.limits.scopes) {
        (None, None) => open,
        (Some(scopes), _) | (None, Some(scopes)) => {
            let own = who.grants.is_none() && matches!(scope, Scope::Agent(_));
            named(scopes) || (open && (own || scopes.iter().any(|s| s == "*")))
        }
    })
}

pub fn check_read(app: &SharedApp, who: &Caller, scope: &Scope) -> Result<()> {
    if granted(app, who, scope)? { Ok(()) } else { Err(not_found()) }
}

pub fn check_write(app: &SharedApp, who: &Caller, scope: &Scope) -> Result<()> {
    let granted = granted(app, who, scope)?;
    if let Scope::Project(slug) = scope {
        let row = project(app, slug)?.filter(|row| granted || !flag(row, "private")).ok_or_else(|| no_project(slug))?;
        if granted && flag(&row, "archived") {
            return Err(Error::conflict(format!(
                "project '{slug}' is archived, so its memory is read-only; restore it with project_update first"
            )));
        }
    }
    if granted {
        return Ok(());
    }
    Err(Error::forbidden(format!(
        "Your key cannot save memory in {scope}. Use a scope it was granted, or ask the owner."
    )))
}

/// Entries are changed by the credential that wrote them or with owner access.
pub fn check_change(who: &Caller, entry: &Entry) -> Result<()> {
    if who.owner || who.client_id == entry.writer {
        return Ok(());
    }
    Err(Error::forbidden(format!(
        "{} was written with another sign-in. Only its writer or the owner can change it; save yours under another key.",
        entry.path()
    )))
}

/// The scopes one read covers, in result order.
#[derive(Debug, Default)]
pub struct Selection {
    pub scopes: Vec<String>,
    /// Tells the caller which of the scopes it asked for were left out.
    pub note: Option<String>,
    /// Rows are ranked over all scopes together instead of scope by scope.
    pub mixed: bool,
}

pub fn select(
    app: &SharedApp,
    who: &Caller,
    project_arg: Option<&str>,
    include_general: bool,
    scopes: Option<&[String]>,
) -> Result<Selection> {
    let named = project_arg.map(Scope::project).transpose()?;
    if let Some(scope @ Scope::Project(slug)) = &named
        && !granted(app, who, scope)?
    {
        let hidden = project(app, slug)?.is_none_or(|row| flag(&row, "private"));
        return Err(if hidden { no_project(slug) } else { not_found() });
    }
    let out = match (scopes.filter(|s| !s.is_empty()), &named) {
        (Some(wanted), _) => select_named(app, who, wanted)?,
        (None, Some(scope)) => {
            let mut scopes = vec![scope.to_string()];
            if include_general && granted(app, who, &Scope::General)? {
                scopes.push("general".into());
            }
            Selection { scopes, ..Default::default() }
        }
        (None, None) => Selection { scopes: default_scopes(app, who)?, ..Default::default() },
    };
    audit_cross_read(app, who, named.as_ref(), &out.scopes);
    Ok(out)
}

fn select_named(app: &SharedApp, who: &Caller, wanted: &[String]) -> Result<Selection> {
    let (mut scopes, mut skipped) = (vec![], vec![]);
    for text in wanted {
        let scope = Scope::parse(text)?;
        let list = if granted(app, who, &scope)? { &mut scopes } else { &mut skipped };
        if !list.contains(&scope.to_string()) {
            list.push(scope.to_string());
        }
    }
    if scopes.is_empty() {
        return Err(not_found());
    }
    let note = (!skipped.is_empty()).then(|| format!("Left out, because you have no access: {}.", skipped.join(", ")));
    Ok(Selection { scopes, note, mixed: false })
}

/// Like [`select`], but a call that names neither a project nor scopes covers all the caller may read: its own notes,
/// the general ones and every project that is neither private nor archived.
pub fn select_all(
    app: &SharedApp,
    who: &Caller,
    project_arg: Option<&str>,
    include_general: bool,
    scopes: Option<&[String]>,
) -> Result<Selection> {
    if project_arg.is_some() || scopes.is_some_and(|s| !s.is_empty()) {
        return select(app, who, project_arg, include_general, scopes);
    }
    let mut out = default_scopes(app, who)?;
    let mut all = vec![Scope::Agent(who.agent.clone())];
    for slug in projects(app)? {
        if project(app, &slug)?.is_some_and(|row| !flag(&row, "private") && !flag(&row, "archived")) {
            all.push(Scope::Project(slug));
        }
    }
    for scope in all {
        if !out.contains(&scope.to_string()) && granted(app, who, &scope)? {
            out.push(scope.to_string());
        }
    }
    out.retain(|scope| include_general || scope != "general");
    audit_cross_read(app, who, None, &out);
    Ok(Selection { scopes: out, note: None, mixed: true })
}

fn default_scopes(app: &SharedApp, who: &Caller) -> Result<Vec<String>> {
    let mut out = vec![];
    let Some(grants) = &who.grants else {
        if granted(app, who, &Scope::General)? {
            out.push("general".into());
        }
        return Ok(out);
    };
    for scope in grants.iter().filter_map(|s| Scope::parse(s).ok()) {
        let foreign = matches!(&scope, Scope::Agent(name) if *name != who.agent);
        if !foreign && scope != Scope::General && granted(app, who, &scope)? {
            out.push(scope.to_string());
        }
    }
    if granted(app, who, &Scope::General)? {
        out.push("general".into());
    }
    Ok(out)
}

/// Every scope the caller may browse, empty ones included.
pub fn browsable(app: &SharedApp, who: &Caller) -> Result<Vec<Scope>> {
    let with_entries: Vec<String> = app.store.with(|c| {
        let mut q = c.prepare("SELECT DISTINCT scope FROM memory_entries WHERE deleted_at IS NULL")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut all = vec![Scope::General, Scope::Agent(who.agent.clone())];
    all.extend(projects(app)?.into_iter().map(Scope::Project));
    all.extend(with_entries.iter().filter_map(|s| Scope::parse(s).ok()));
    let mut out: Vec<Scope> = vec![];
    for scope in all {
        if !out.contains(&scope) && granted(app, who, &scope)? {
            out.push(scope);
        }
    }
    Ok(out)
}

/// Notes reads of project memory outside the project the call, or the caller's key, is about.
pub fn audit_cross_read(app: &SharedApp, who: &Caller, named: Option<&Scope>, scopes: &[String]) {
    let home = named.map(Scope::to_string).or_else(|| who.project.as_ref().map(|p| format!("project:{p}")));
    let Some(home) = home else { return };
    let other: Vec<&str> =
        scopes.iter().map(String::as_str).filter(|s| s.starts_with("project:") && *s != home).collect();
    if !other.is_empty() {
        audit::record(app, audit::Entry::by(who, "memory", "cross_read").target(other.join(", ")));
    }
}

/// Reading text from below owner level opens the caller's third-party window.
pub fn note_levels(app: &SharedApp, who: &Caller, levels: impl IntoIterator<Item = Trust>) {
    if who.trust != Trust::Owner && levels.into_iter().any(|t| !t.is_owner_level()) {
        access::saw_third_party(app, &who.agent);
    }
}
