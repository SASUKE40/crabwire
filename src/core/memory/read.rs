//! Finding, listing and searching entries.

use super::{
    entry::{self, Entry, Revision, content_trust},
    grants::{self, Selection, check_read},
    place::{Place, Scope, check_namespace},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::agents,
    text,
    types::*,
    util::{self, clip},
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

const MAX_WORDS: usize = 12;
const MAX_FALLBACK_WORDS: usize = 6;
const SNIPPET_WORDS: usize = 24;
const MAX_EXCERPT: usize = 500;
const READ_HISTORY: i64 = 5;

/// Names one entry: by id, by path, or by scope, namespace and key.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EntryRef {
    pub id: Option<String>,
    pub path: Option<String>,
    pub scope: Option<String>,
    pub namespace: Option<String>,
    pub key: Option<String>,
}

impl EntryRef {
    pub fn id(id: &str) -> Self {
        Self { id: Some(id.into()), ..Self::default() }
    }
    pub fn path(path: &str) -> Self {
        Self { path: Some(path.into()), ..Self::default() }
    }
}

/// The entry when the caller may read it. A hidden entry gives the same error as a missing one.
pub fn find(app: &SharedApp, who: &Caller, target: &EntryRef, deleted: bool) -> Result<Entry> {
    let by_name = |scope: &Scope, namespace: &str, name: &str| {
        app.store.with(|c| entry::by_name(c, &scope.to_string(), namespace, name, deleted))
    };
    let found = match target {
        EntryRef { id: Some(id), .. } => app.store.with(|c| entry::by_id(c, id))?,
        EntryRef { path: Some(path), .. } => match Place::parse(path)? {
            Place::File { scope, namespace, name } => by_name(&scope, &namespace, &name)?,
            place => return Err(Error::invalid(format!("Error: {place} is a folder. Use the path of a file in it."))),
        },
        EntryRef { scope: Some(scope), namespace: Some(namespace), key: Some(key), .. } => {
            by_name(&Scope::parse(scope)?, namespace, key)?
        }
        _ => return Err(Error::invalid("provide id, path, or scope, namespace and key")),
    };
    let found = found.filter(|e| deleted || e.deleted_at.is_none()).ok_or_else(grants::not_found)?;
    check_read(app, who, &Scope::parse(&found.scope)?)?;
    Ok(found)
}

fn with_members(row: Value, members: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let mut row = row;
    for (name, value) in members {
        row[name] = value;
    }
    row
}

pub fn read(app: &SharedApp, who: &Caller, target: &EntryRef) -> Result<Value> {
    let e = find(app, who, target, false)?;
    grants::audit_cross_read(app, who, None, std::slice::from_ref(&e.scope));
    grants::note_levels(app, who, [e.level]);
    let history = brief_history(app, &e)?;
    Ok(with_members(e.json(), [("body", e.framed(&e.body).into()), ("history", history)]))
}

fn brief_history(app: &SharedApp, e: &Entry) -> Result<Value> {
    let revisions = app.store.with(|c| entry::revisions(c, &e.id, READ_HISTORY))?;
    Ok(revisions.iter().map(Revision::brief).collect())
}

pub fn history(app: &SharedApp, who: &Caller, target: &EntryRef, limit: i64) -> Result<Value> {
    let e = find(app, who, target, true)?;
    let mut shown = vec![];
    for r in app.store.with(|c| entry::revisions(c, &e.id, limit.clamp(1, 200)))? {
        // An entry may have come from a scope this caller must not hear about.
        if r.scope == e.scope || grants::granted(app, who, &Scope::parse(&r.scope)?)? {
            shown.push(r);
        }
    }
    grants::audit_cross_read(app, who, None, std::slice::from_ref(&e.scope));
    grants::note_levels(app, who, shown.iter().map(|r| r.level));
    let path = e.path();
    let rows = shown.iter().map(|r| {
        with_members(
            r.brief(),
            [
                ("title", json!(r.title)),
                ("scope", json!(r.scope)),
                ("namespace", json!(r.namespace)),
                ("key", json!(r.key)),
                ("trust", content_trust(r.level).into()),
                ("tags", json!(r.tags)),
                ("excerpt", r.framed(&path, &clip(&r.body, MAX_EXCERPT)).into()),
            ],
        )
    });
    Ok(json!({"id": e.id, "path": path, "history": rows.collect::<Vec<_>>()}))
}

/// Filters shared by lists.
#[derive(Debug, Default, Clone, Copy)]
pub struct Filter<'a> {
    pub namespace: Option<&'a str>,
    pub since: Option<f64>,
    /// Newest first over all scopes instead of scope by scope.
    pub mixed: bool,
}

const IN_NAMESPACE: &str = "(?2 IS NULL OR e.namespace=?2 OR substr(e.namespace, 1, length(?2)+1) = ?2||'/')";

/// Live entries: scopes in the given order, newest first in each.
pub fn entries(c: &Connection, scopes: &[String], filter: Filter, limit: i64, offset: i64) -> Result<Vec<Entry>> {
    let mut q = c.prepare_cached(&format!(
        "SELECT e.* FROM json_each(?1) s JOIN memory_entries e ON e.scope = s.value
         WHERE e.deleted_at IS NULL AND {IN_NAMESPACE} AND (?3 IS NULL OR e.updated_at >= ?3)
         ORDER BY CASE WHEN ?4 THEN 0 ELSE s.key END, e.updated_at DESC, e.pk DESC LIMIT ?5 OFFSET ?6"
    ))?;
    let scopes = json!(scopes).to_string();
    let rows =
        q.query_map(params![scopes, filter.namespace, filter.since, filter.mixed, limit, offset], Entry::from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

type Counts = BTreeMap<String, BTreeMap<String, u64>>;

/// Entries per scope and namespace; scopes without entries are left out.
fn counts(c: &Connection, scopes: &[String]) -> Result<Counts> {
    let mut q = c.prepare(
        "SELECT scope, namespace, count(*) FROM memory_entries
         WHERE deleted_at IS NULL AND scope IN (SELECT value FROM json_each(?1)) GROUP BY scope, namespace",
    )?;
    let mut rows = q.query([json!(scopes).to_string()])?;
    let mut out = Counts::new();
    while let Some(r) = rows.next()? {
        out.entry(r.get(0)?).or_default().insert(r.get(1)?, r.get(2)?);
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct ListArgs {
    project: Option<String>,
    include_general: bool,
    namespace: Option<String>,
    limit: i64,
    offset: i64,
    scopes: Option<Vec<String>>,
    since: Option<String>,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self { project: None, include_general: true, namespace: None, limit: 50, offset: 0, scopes: None, since: None }
    }
}

fn add_note(mut out: Value, note: Option<String>) -> Value {
    if let Some(note) = note {
        out["note"] = note.into();
    }
    out
}

fn next_offset<T>(rows: &mut Vec<T>, limit: i64, offset: i64) -> Option<i64> {
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    more.then_some(offset + limit)
}

pub fn list(app: &SharedApp, who: &Caller, a: ListArgs) -> Result<Value> {
    a.namespace.as_deref().map_or(Ok(()), check_namespace)?;
    let since = a.since.as_deref().map(|text| {
        util::parse_iso(text).ok_or_else(|| Error::invalid("since must be an ISO date or time, like 2026-01-31"))
    });
    let sel = grants::select_all(app, who, a.project.as_deref(), a.include_general, a.scopes.as_deref())?;
    let filter = Filter { namespace: a.namespace.as_deref(), since: since.transpose()?, mixed: sel.mixed };
    let (limit, offset) = (a.limit.clamp(1, 200), a.offset.max(0));
    let (counts, mut rows) =
        app.store.with(|c| Ok((counts(c, &sel.scopes)?, entries(c, &sel.scopes, filter, limit + 1, offset)?)))?;
    let next = next_offset(&mut rows, limit, offset);
    let items: Vec<Value> = rows.iter().map(Entry::json).collect();
    Ok(add_note(json!({"scopes": counts, "items": items, "next_offset": next}), sel.note))
}

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    query: String,
    project: Option<String>,
    #[serde(default = "yes")]
    include_general: bool,
    namespace: Option<String>,
    #[serde(default = "ten")]
    limit: i64,
    scopes: Option<Vec<String>>,
}

fn yes() -> bool {
    true
}
fn ten() -> i64 {
    10
}

pub fn search(app: &SharedApp, who: &Caller, a: SearchArgs) -> Result<Value> {
    a.namespace.as_deref().map_or(Ok(()), check_namespace)?;
    let sel = grants::select_all(app, who, a.project.as_deref(), a.include_general, a.scopes.as_deref())?;
    let hits = app.store.with(|c| search_scopes(c, &sel, &a.query, a.namespace.as_deref(), a.limit.clamp(1, 50)))?;
    grants::note_levels(app, who, hits.iter().map(|(e, _)| e.level));
    let items: Vec<Value> =
        hits.iter().map(|(e, snippet)| with_members(e.json(), [("snippet", e.framed(snippet).into())])).collect();
    Ok(add_note(json!({"scopes": sel.scopes, "items": items}), sel.note))
}

/// Entries with every word, as prefixes: scope by scope, best match first. When the index has none, substrings count.
fn search_scopes(
    c: &Connection,
    sel: &Selection,
    query: &str,
    namespace: Option<&str>,
    limit: i64,
) -> Result<Vec<(Entry, String)>> {
    if query.trim().is_empty() {
        return Err(Error::invalid("query is empty; pass one or more words to look for"));
    }
    let words: Vec<&str> =
        query.split(|c: char| c.is_whitespace() || c == '\0').filter(|w| w.contains(char::is_alphanumeric)).collect();
    if words.is_empty() {
        return Err(Error::invalid("query has no searchable words"));
    }
    // Quoted, so operators and punctuation in the query are plain text to the index.
    let phrase = |w: &&str| format!("\"{}\"*", w.replace('"', "\"\""));
    let matching = words.iter().take(MAX_WORDS).map(phrase).collect::<Vec<_>>().join(" ");
    let mut q = c.prepare_cached(&format!(
        "SELECT e.*, snippet(memory_fts, 1, '', '', '…', {SNIPPET_WORDS}) AS snippet
         FROM json_each(?1) s JOIN memory_entries e ON e.scope = s.value JOIN memory_fts ON memory_fts.rowid = e.pk
         WHERE memory_fts MATCH ?3 AND e.deleted_at IS NULL AND {IN_NAMESPACE}
         ORDER BY CASE WHEN ?5 THEN 0 ELSE s.key END, bm25(memory_fts, 4.0, 1.0, 2.0, 1.0), e.updated_at DESC, e.pk DESC LIMIT ?4"
    ))?;
    let list = json!(sel.scopes).to_string();
    let hits = q
        .query_map(params![list, namespace, matching, limit, sel.mixed], |r| {
            Ok((Entry::from_row(r)?, r.get("snippet")?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if hits.is_empty() { search_substrings(c, &list, &words, namespace, limit) } else { Ok(hits) }
}

fn search_substrings(
    c: &Connection,
    scopes: &str,
    words: &[&str],
    namespace: Option<&str>,
    limit: i64,
) -> Result<Vec<(Entry, String)>> {
    let words: Vec<String> = words.iter().take(MAX_FALLBACK_WORDS).map(|w| w.to_lowercase()).collect();
    let mut q = c.prepare_cached(&format!(
        "SELECT e.* FROM json_each(?1) s JOIN memory_entries e ON e.scope = s.value
         WHERE e.deleted_at IS NULL AND {IN_NAMESPACE} ORDER BY e.updated_at DESC, e.pk DESC"
    ))?;
    let mut rows = q.query(params![scopes, namespace])?;
    let mut hits = vec![];
    while let Some(r) = rows.next()? {
        let e = Entry::from_row(r)?;
        let all = format!("{}\n{}\n{}\n{}", e.title, e.body, e.tags.join(" "), e.namespace).to_lowercase();
        if words.iter().all(|w| all.contains(w.as_str())) {
            let snippet = excerpt_around(&e.body, &words[0]);
            hits.push((e, snippet));
        }
        if hits.len() as i64 == limit {
            break;
        }
    }
    Ok(hits)
}

/// About as many words as an index snippet, starting shortly before the first hit.
fn excerpt_around(body: &str, word: &str) -> String {
    const MAX_CHARS: usize = 240;
    let words: Vec<&str> = body.split_whitespace().collect();
    let hit = words.iter().position(|w| w.to_lowercase().contains(word)).unwrap_or(0);
    let start = hit.saturating_sub(SNIPPET_WORDS / 4);
    let end = (start + SNIPPET_WORDS).min(words.len());
    // Text without spaces is one long word, so the hit is looked up inside it as well.
    let shown = words[start..end].join(" ");
    let at = shown.to_lowercase().find(word).map_or(0, |at| shown.to_lowercase()[..at].chars().count());
    let skip = if at > MAX_CHARS / 2 { at - MAX_CHARS / 4 } else { 0 };
    let cut: String = shown.chars().skip(skip).collect();
    let lead = if start > 0 || skip > 0 { "…" } else { "" };
    let trail = if end < words.len() { "…" } else { "" };
    format!("{lead}{}{trail}", clip(&cut, MAX_CHARS))
}

#[derive(Debug, Deserialize)]
pub struct SummaryArgs {
    project: Option<String>,
    scopes: Option<Vec<String>>,
    #[serde(default = "summary_limit")]
    limit_chars: usize,
}

fn summary_limit() -> usize {
    6000
}

pub fn summary(app: &SharedApp, who: &Caller, a: SummaryArgs) -> Result<String> {
    let Selection { mut scopes, note, .. } = grants::select(app, who, a.project.as_deref(), true, a.scopes.as_deref())?;
    scopes.sort();
    let rows = app.store.with(|c| entries(c, &scopes, Filter::default(), i64::MAX, 0))?;
    let (mut out, mut heading, mut shown) = (String::new(), "", 0);
    for e in &rows {
        let gap = if out.is_empty() { "" } else { "\n" };
        let head = if heading == e.scope { String::new() } else { format!("{gap}{}\n", e.scope) };
        let date = &util::iso(e.updated_at)[..10];
        let (title, by) = (text::field(&e.title), text::field(&e.content_by));
        let line = format!("{head}- {} | {title} | {date} | by {by}\n", e.path());
        if out.chars().count() + line.chars().count() > a.limit_chars {
            out.push_str(&format!("({} more; see memory_list)\n", rows.len() - shown));
            break;
        }
        out.push_str(&line);
        heading = &e.scope;
        shown += 1;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let filled = rows.iter().map(|e| &e.scope).collect::<BTreeSet<_>>().len();
    let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    out.push_str(&format!(
        "{} in {}.\nMemory sync is {}.",
        plural(rows.len(), "entry", "entries"),
        plural(filled, "scope", "scopes"),
        if super::sync_enabled(app)? { "on" } else { "off" },
    ));
    if let Some(note) = note {
        out.push_str(&format!("\n{note}"));
    }
    Ok(out)
}

// For the owner console: text as stored, without frames.

#[derive(Debug, Default)]
pub struct ConsoleQuery {
    pub scope: Option<String>,
    pub namespace: Option<String>,
    pub limit: i64,
    pub offset: i64,
    pub q: Option<String>,
}

/// `GET /api/memory` without an entry: counts for every known scope and one page of rows.
pub fn console_list(app: &SharedApp, who: &Caller, a: &ConsoleQuery) -> Result<Value> {
    if a.namespace.as_deref().is_some_and(|n| check_namespace(n).is_err()) {
        return Err(Error::invalid("invalid namespace"));
    }
    let mut known: Vec<String> = grants::browsable(app, who)?.iter().map(Scope::to_string).collect();
    known.extend(agents::known(app)?.iter().map(|name| format!("agent:{name}")));
    known.sort();
    known.dedup();
    let scopes = match &a.scope {
        Some(scope) if known.contains(scope) => vec![scope.clone()],
        Some(_) => return Err(Error::not_found("scope not found")),
        None => known.clone(),
    };
    let (limit, namespace) = (a.limit.clamp(1, 200), a.namespace.as_deref());
    let mut next = None;
    let (counts, hits) = app.store.with(|c| {
        let hits = if let Some(q) = &a.q {
            let sel = Selection { scopes: scopes.clone(), mixed: true, ..Default::default() };
            let hits = search_scopes(c, &sel, q, namespace, limit)?;
            hits.into_iter().map(|(e, snippet)| (e, Some(snippet))).collect()
        } else {
            let filter = Filter { namespace, since: None, mixed: true };
            let mut rows = entries(c, &scopes, filter, limit + 1, a.offset.max(0))?;
            next = next_offset(&mut rows, limit, a.offset.max(0));
            rows.into_iter().map(|e| (e, None)).collect::<Vec<_>>()
        };
        Ok((counts(c, &known)?, hits))
    })?;
    let row = |(e, snippet): (Entry, Option<String>)| {
        with_members(console_row(app, &e), snippet.map(|s| ("snippet", s.into())))
    };
    let items: Vec<Value> = hits.into_iter().map(row).collect();
    let scopes: Map<String, Value> =
        known.into_iter().map(|s| (s.clone(), json!(counts.get(&s).cloned().unwrap_or_default()))).collect();
    let mirror = super::mirror::dir(app).map(|d| d.display().to_string());
    Ok(json!({"scopes": scopes, "items": items, "next_offset": next, "mirror": mirror}))
}

/// `{"entry": {...}}` of `GET /api/memory`. With an id, `scope` must be the entry's own when given.
pub fn console_entry(app: &SharedApp, who: &Caller, target: &EntryRef) -> Result<Value> {
    let e = find(app, who, target, false).map_err(|e| {
        if e.message.starts_with("provide id") { Error::invalid("provide id or scope, namespace and key") } else { e }
    })?;
    if target.scope.as_ref().is_some_and(|s| *s != e.scope) {
        return Err(grants::not_found());
    }
    let history = brief_history(app, &e)?;
    Ok(json!({"entry": with_members(console_row(app, &e), [("body", e.body.clone().into()), ("history", history)])}))
}

fn console_row(app: &SharedApp, e: &Entry) -> Value {
    let mut row = e.json();
    if let Some(row) = row.as_object_mut() {
        row.shift_remove("deleted_by");
        row.shift_remove("deleted_at");
    }
    let author = e.content_by.split('/').next().unwrap_or_default();
    let kind = if author == "owner" { "owner" } else { "agent" };
    let line = e.body.split_whitespace().take(60).collect::<Vec<_>>().join(" ");
    with_members(
        row,
        [("summary", clip(&line, 200).into()), ("writer", json!({"kind": kind, "name": agents::label(app, author)}))],
    )
}

/// Live entries in a scope, for the board.
pub fn count(app: &SharedApp, scope: &str) -> Result<u64> {
    app.store.with(|c| {
        let sql = "SELECT count(*) FROM memory_entries WHERE scope=?1 AND deleted_at IS NULL";
        Ok(c.query_row(sql, [scope], |r| r.get(0))?)
    })
}

/// Newest entries of a scope as `{id, key, title, updated_at, by}`, for the board.
pub fn recent(app: &SharedApp, scope: &str, limit: i64) -> Result<Vec<Value>> {
    let rows = app.store.with(|c| entries(c, &[scope.to_string()], Filter::default(), limit, 0))?;
    let row = |e: &Entry| json!({"id": e.id, "key": e.key, "title": e.title, "updated_at": util::iso(e.updated_at), "by": e.content_by});
    Ok(rows.iter().map(row).collect())
}

/// Who wrote the entries of a scope, first and last.
pub fn writers(app: &SharedApp, scope: &str) -> Result<BTreeSet<String>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT created_by FROM memory_entries WHERE scope=?1 AND deleted_at IS NULL
             UNION SELECT content_by FROM memory_entries WHERE scope=?1 AND deleted_at IS NULL",
        )?;
        let rows = q.query_map([scope], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_show_the_hit() {
        let body = format!("{} needle {}", "a ".repeat(100), "b ".repeat(100));
        let out = excerpt_around(&body, "needle");
        assert!(out.contains("needle") && out.starts_with('…') && out.ends_with('…'));
        let packed = format!("{}針{}", "字".repeat(1000), "字".repeat(1000));
        assert!(excerpt_around(&packed, "針").contains('針'));
    }
}
