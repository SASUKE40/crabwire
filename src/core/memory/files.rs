//! File-style tools. Their wording follows Anthropic's memory tool, which models know by heart.

use super::{
    entry::{self, Entry, MAX_TITLE, strip_envelope},
    grants::{self, check_change, check_write},
    place::{Place, Scope, check_key, check_namespace, is_id},
    read::{EntryRef, find},
    write::{change, check_general, done, duplicate},
};
use crate::{Error, Result, app::SharedApp, types::*, util};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_VIEW: usize = 16_000;
const CONTEXT_LINES: usize = 4;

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

fn numbered<'a>(lines: impl Iterator<Item = (usize, &'a str)>) -> String {
    lines.map(|(n, line)| format!("{n:>6}\t{line}")).collect::<Vec<_>>().join("\n")
}

/// Cuts at a line end where possible and says so.
fn cut(text: String, limit: usize) -> String {
    const MARK: &str = "\n[output cut; use view_range or a deeper path to see the rest]";
    if text.chars().count() <= limit {
        return text;
    }
    let room = limit.saturating_sub(MARK.len());
    let kept: String = text.chars().take(room).collect();
    let end = kept.rfind('\n').filter(|end| *end > kept.len() / 2).unwrap_or(kept.len());
    format!("{}{MARK}", &kept[..end])
}

pub fn view(app: &SharedApp, who: &Caller, path: &str, range: Option<&[i64]>) -> Result<String> {
    let place = Place::parse(path)?;
    if !matches!(place, Place::File { .. }) {
        if range.is_some() {
            return Err(Error::invalid("Error: Invalid `view_range` parameter: it applies to files, not to folders."));
        }
        return Ok(cut(view_folder(app, who, &place)?, MAX_VIEW));
    }
    let e = entry_at(app, who, path)?;
    let lines: Vec<&str> = e.body.split('\n').collect();
    let (start, end) = view_bounds(range, lines.len())?;
    let shown = lines.iter().enumerate().map(|(i, l)| (i + 1, *l)).skip(start - 1).take(end + 1 - start);
    let text = format!("Here's the content of {} with line numbers:\n{}", e.path(), numbered(shown));
    grants::audit_cross_read(app, who, None, std::slice::from_ref(&e.scope));
    grants::note_levels(app, who, [e.level]);
    if e.level == Trust::Owner {
        return Ok(cut(text, MAX_VIEW));
    }
    let overhead = e.framed("").chars().count();
    Ok(e.framed(&cut(text, MAX_VIEW.saturating_sub(overhead))))
}

fn view_bounds(range: Option<&[i64]>, count: usize) -> Result<(usize, usize)> {
    let Some(range) = range else { return Ok((1, count)) };
    let last = count as i64;
    match *range {
        [start, end] if (1..=last).contains(&start) && (end == -1 || end >= start) => {
            let end = if end == -1 { last } else { end.min(last) };
            Ok((start as usize, end as usize))
        }
        _ => Err(Error::invalid(format!(
            "Error: Invalid `view_range` parameter: {range:?}. Use [start, end] with start from 1 to {last}; end -1 is \
             the last line."
        ))),
    }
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

#[derive(Debug, Deserialize)]
pub struct CreateArgs {
    pub path: String,
    pub file_text: String,
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub confirm_general: bool,
    #[serde(default)]
    pub overwrite: bool,
}

pub fn create(app: &SharedApp, who: &Caller, a: CreateArgs) -> Result<Value> {
    let place = Place::parse(&a.path)?;
    let Place::File { scope, namespace, name } = &place else {
        return Err(Error::invalid(format!("Error: {place} is a folder. Give the file a name that ends in .md.")));
    };
    let body = strip_envelope(&a.file_text);
    entry::check_body(body)?;
    check_general(scope, a.confirm_general)?;
    check_write(app, who, scope)?;
    let title = title_of(body).unwrap_or_else(|| name.clone());
    let tags = a.tags.as_deref().map(entry::clean_tags);
    let duplicate = app.store.tx(|tx| {
        if let Some(mut e) = entry::by_name(tx, &scope.to_string(), namespace, name, false)? {
            if !a.overwrite {
                return Err(Error::conflict(format!("Error: File {place} already exists")));
            }
            check_change(who, &e)?;
            e.set_body(who, body.into(), false);
            e.title = title;
            e.tags = tags.unwrap_or(e.tags);
            e.updated_at = util::now();
            e.save(tx, "replace", &who.agent)?;
            return Ok(None);
        }
        check_key(name)?;
        if !body.trim().is_empty()
            && let Some(found) = entry::by_content(tx, &scope.to_string(), body)?
        {
            return Ok(Some(duplicate(&found)));
        }
        let mut e = Entry::new(who, scope, namespace, Some(name), &title, body);
        e.tags = tags.unwrap_or_default();
        e.save(tx, "create", &who.agent)?;
        Ok(None)
    })?;
    if let Some(found) = duplicate {
        return Ok(found);
    }
    done(app, who, "memory_write", place.to_string());
    Ok(format!("File created successfully at: {place}").into())
}

/// Byte offsets of every occurrence, overlapping ones included.
fn occurrences(text: &str, wanted: &str) -> Vec<usize> {
    text.char_indices().map(|(at, _)| at).filter(|at| text[*at..].starts_with(wanted)).collect()
}

pub fn str_replace(app: &SharedApp, who: &Caller, path: &str, old: &str, new: &str) -> Result<String> {
    let found = entry_at(app, who, path)?;
    let (old, new) = (strip_envelope(old), strip_envelope(new));
    if old.is_empty() {
        return Err(Error::invalid("No replacement was performed, because old_str is empty."));
    }
    let (e, line) = change(app, who, &found, |tx, mut e| {
        let line_of = |at: usize| e.body[..at].matches('\n').count() + 1;
        let at = match occurrences(&e.body, old).as_slice() {
            [] => {
                return Err(Error::invalid(format!(
                    "No replacement was performed, old_str `{old}` did not appear verbatim in {}.",
                    e.path()
                )));
            }
            [at] => *at,
            many => {
                let mut lines: Vec<usize> = many.iter().map(|at| line_of(*at)).collect();
                lines.dedup();
                let lines = lines.iter().map(usize::to_string).collect::<Vec<_>>().join(", ");
                return Err(Error::invalid(format!(
                    "No replacement was performed. Multiple occurrences of old_str `{old}` in lines: {lines}. Please \
                     ensure it is unique"
                )));
            }
        };
        let line = line_of(at);
        let body = format!("{}{new}{}", &e.body[..at], &e.body[at + old.len()..]);
        save_edit(tx, who, &mut e, body, "edit")?;
        Ok((e, line))
    })?;
    done(app, who, "memory_edit", e.path());
    let first = line.saturating_sub(CONTEXT_LINES + 1);
    let last = line + new.matches('\n').count() + CONTEXT_LINES;
    let lines = e.body.split('\n').enumerate().take(last).skip(first).map(|(i, l)| (i + 1, l));
    let text = numbered(lines);
    let shown = if e.level == Trust::Owner { text } else { e.framed(&text) };
    Ok(format!("The memory file has been edited.\n{shown}"))
}

fn save_edit(tx: &Connection, who: &Caller, e: &mut Entry, body: String, action: &str) -> Result<()> {
    entry::check_body(&body)?;
    e.set_body(who, body, true);
    e.updated_at = util::now();
    e.save(tx, action, &who.agent)?;
    Ok(())
}

pub fn insert(app: &SharedApp, who: &Caller, path: &str, line: i64, text: &str) -> Result<String> {
    let found = entry_at(app, who, path)?;
    let text = strip_envelope(text);
    let text = text.strip_suffix('\n').unwrap_or(text);
    let path = change(app, who, &found, |tx, mut e| {
        let mut lines: Vec<&str> = e.body.split('\n').collect();
        let at = usize::try_from(line).ok().filter(|at| *at <= lines.len()).ok_or_else(|| {
            Error::invalid(format!(
                "Error: Invalid `insert_line` parameter: {line}. It should be within the range of lines of the file: \
                 [0, {}]",
                lines.len()
            ))
        })?;
        lines.insert(at, text);
        let body = lines.join("\n");
        save_edit(tx, who, &mut e, body, "insert")?;
        Ok(e.path())
    })?;
    done(app, who, "memory_edit", path.clone());
    Ok(format!("The file {path} has been edited."))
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
            return Err(Error::invalid("Error: Entries reach general only with memory_promote."));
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
    fn overlapping_matches_count() {
        assert_eq!(occurrences("aaa", "aa"), [0, 1]);
        assert_eq!(occurrences("é é", "é"), [0, 3]);
        assert!(occurrences("abc", "x").is_empty());
    }

    #[test]
    fn titles() {
        assert_eq!(title_of("intro\n\n## The plan\nx").unwrap(), "The plan");
        assert_eq!(title_of("\n#hash tag\nx").unwrap(), "#hash tag");
        assert_eq!(title_of(" \n"), None);
        assert_eq!(title_of(&"x".repeat(300)).unwrap().chars().count(), MAX_TITLE);
    }
}
