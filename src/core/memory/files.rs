//! Entries by path: a folder listing for errors, and renaming.

use super::{
    entry::{self, Entry, MAX_TITLE},
    grants::{self, check_change, check_write},
    place::{Place, Scope, check_key, check_namespace, is_id},
    read::{EntryRef, find},
    write::done,
};
use crate::{Error, Result, app::SharedApp, types::*, util};
use serde_json::Value;
use std::collections::BTreeMap;

fn entry_at(app: &SharedApp, who: &Caller, path: &str) -> Result<Entry> {
    let place = Place::parse(path)?;
    if !matches!(place, Place::File { .. }) {
        return Err(match view_folder(app, who, &place) {
            Ok(_) => Error::invalid(format!("Error: {place} is a folder. Use the path of a file in it.")),
            Err(e) => e,
        });
    }
    find(app, who, &EntryRef::path(path), false).map_err(|e| if e.status == 404 { place.missing() } else { e })
}

/// Folders and files up to two levels below `base`, in tree order.
fn view_folder(app: &SharedApp, who: &Caller, base: &Place) -> Result<String> {
    // Keys are path segments, so a folder's content follows it directly. Folders have no size.
    let mut tree: BTreeMap<Vec<String>, Option<usize>> = BTreeMap::from([(vec![], None)]);
    let mut add = |path: &str, size: Option<usize>| {
        let parts: Vec<String> = path.split('/').map(str::to_string).collect();
        for n in 1..parts.len() {
            tree.entry(parts[..n].to_vec()).or_insert(None);
        }
        tree.insert(parts, size);
    };
    add("agents", None);
    add("projects", None);
    let scopes = grants::browsable(app, who)?;
    for scope in &scopes {
        add(&scope.folder(), None);
    }
    let names: Vec<String> = scopes.iter().map(Scope::to_string).collect();
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT scope, namespace, coalesce(key, id), length(CAST(body AS BLOB)) FROM memory_entries
             WHERE deleted_at IS NULL AND scope IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = q.query([Value::from(names).to_string()])?;
        while let Some(r) = rows.next()? {
            let folder = Scope::parse(&r.get::<_, String>(0)?)?.folder();
            add(&format!("{folder}/{}/{}.md", r.get::<_, String>(1)?, r.get::<_, String>(2)?), Some(r.get(3)?));
        }
        Ok(())
    })?;

    let shown = base.to_string();
    let root: Vec<&str> = shown.split('/').skip(2).collect();
    let inside = |path: &[String]| path.len() >= root.len() && path.iter().zip(&root).all(|(a, b)| a == b);
    if !tree.contains_key(&root.iter().map(|s| s.to_string()).collect::<Vec<_>>()) {
        return Err(base.missing());
    }
    let mut out = format!(
        "Here're the files and directories up to 2 levels deep in {shown}, excluding hidden items and node_modules:"
    );
    for (path, size) in &tree {
        let below = path.len().saturating_sub(root.len());
        let hidden = path.iter().skip(root.len()).any(|s| s.starts_with('.') || s == "node_modules");
        if !inside(path) || !(1..=2).contains(&below) || hidden {
            continue;
        }
        let size = size.map_or_else(|| "4.0K".to_string(), |s| s.to_string());
        out.push_str(&format!("\n{size}\t{}/{}", super::place::ROOT, path.join("/")));
    }
    Ok(out)
}

/// First Markdown heading, else the first line with text.
pub fn title_of(body: &str) -> Option<String> {
    let lines = || body.lines().map(str::trim).filter(|l| !l.is_empty());
    let heading = |l: &str| {
        let text = l.trim_start_matches('#');
        let level = l.len() - text.len();
        (matches!(level, 1..=6) && text.starts_with([' ', '\t'])).then(|| text.trim().to_string())
    };
    let title = lines().find_map(heading).filter(|t| !t.is_empty()).or_else(|| lines().next().map(str::to_string))?;
    Some(util::clip(&title, MAX_TITLE))
}

/// Renames a file or a topic folder with everything in it, or changes nothing.
pub fn rename(app: &SharedApp, who: &Caller, old: &str, new: &str) -> Result<String> {
    let (from, to) = (Place::parse(old)?, Place::parse(new)?);
    let unchanged = || if from == to { Err(taken(&to)) } else { Ok(()) };
    match (&from, &to) {
        (Place::File { .. }, Place::File { scope, namespace, name }) => {
            let found = entry_at(app, who, old)?;
            unchanged()?;
            let key = if *name == found.id && found.key.is_none() { None } else { Some(name.clone()) };
            key.as_deref().map_or(Ok(()), check_key)?;
            let moves = vec![(found, namespace.clone(), key)];
            rename_all(app, who, moves, scope, &to)?;
        }
        (
            Place::Folder { scope: source, namespace: Some(old_ns) },
            Place::Folder { scope, namespace: Some(new_ns) },
        ) => {
            grants::check_read(app, who, source).map_err(|_| from.missing())?;
            let entries = in_folder(app, source, old_ns)?;
            if entries.is_empty() {
                return Err(from.missing());
            }
            unchanged()?;
            let moves = entries
                .into_iter()
                .map(|e| {
                    let namespace = format!("{new_ns}{}", &e.namespace[old_ns.len()..]);
                    check_namespace(&namespace)?;
                    let key = e.key.clone();
                    Ok((e, namespace, key))
                })
                .collect::<Result<_>>()?;
            rename_all(app, who, moves, scope, &to)?;
        }
        _ => {
            return Err(Error::invalid(
                "Error: Rename a file to a file path that ends in .md, or a topic folder to a topic folder.",
            ));
        }
    }
    done(app, who, "memory_rename", to.to_string());
    Ok(format!("Successfully renamed {from} to {to}"))
}

fn taken(place: &Place) -> Error {
    Error::conflict(format!("Error: The destination {place} already exists"))
}

fn in_folder(app: &SharedApp, scope: &Scope, namespace: &str) -> Result<Vec<Entry>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT * FROM memory_entries WHERE scope=?1 AND deleted_at IS NULL
                 AND (namespace=?2 OR substr(namespace, 1, length(?2)+1) = ?2||'/')",
        )?;
        let rows = q.query_map([&scope.to_string(), namespace], Entry::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

fn rename_all(
    app: &SharedApp,
    who: &Caller,
    moves: Vec<(Entry, String, Option<String>)>,
    to: &Scope,
    shown: &Place,
) -> Result<()> {
    let source = moves[0].0.scope.clone();
    check_write(app, who, &Scope::parse(&source)?)?;
    if source != to.to_string() {
        if *to == Scope::General {
            return Err(Error::invalid("Error: Entries reach general only when the owner moves them there."));
        }
        check_write(app, who, to)?;
    }
    app.store.tx(|tx| {
        let mut moved = vec![];
        for (seen, namespace, key) in moves {
            let e = entry::by_id(tx, &seen.id)?.filter(|e| e.deleted_at.is_none() && e.path() == seen.path());
            let e = e.ok_or_else(|| Error::conflict("Error: The folder just changed; view it and try again"))?;
            check_change(who, &e)?;
            // Parked under its id, so that entries of one folder cannot get in each other's way.
            tx.execute("UPDATE memory_entries SET namespace='~', key=NULL WHERE id=?1", [&e.id])?;
            moved.push(Entry { scope: to.to_string(), namespace, key, updated_at: util::now(), ..e });
        }
        for e in moved {
            let name = e.key.as_deref().unwrap_or(&e.id);
            if entry::by_name(tx, &e.scope, &e.namespace, name, false)?.is_some() {
                return Err(taken(&match shown {
                    Place::File { .. } => shown.clone(),
                    _ => Place::File { scope: to.clone(), namespace: e.namespace.clone(), name: name.into() },
                }));
            }
            e.save(tx, "rename", &who.agent)?;
        }
        Ok(())
    })
}

/// The console renames by id and keeps the entry in its scope.
pub fn rename_id(app: &SharedApp, who: &Caller, id: &str, path: &str) -> Result<Value> {
    let found = find(app, who, &EntryRef::id(id), false)?;
    match Place::parse(path)? {
        Place::File { scope, name, .. } if scope.to_string() == found.scope && (!is_id(&name) || name == found.id) => {}
        _ => return Err(Error::invalid("Error: Keep the file in the folder of its scope and end its name in .md.")),
    }
    let message = rename(app, who, &found.path(), path)?;
    Ok(serde_json::json!({"renamed": found.id, "message": message}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(title_of("intro\n\n## The plan\nx").unwrap(), "The plan");
        assert_eq!(title_of("\n#hash tag\nx").unwrap(), "#hash tag");
        assert_eq!(title_of(" \n"), None);
        assert_eq!(title_of(&"x".repeat(300)).unwrap().chars().count(), MAX_TITLE);
    }
}
