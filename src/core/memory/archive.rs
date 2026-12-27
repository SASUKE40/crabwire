//! The archive format: a manifest with everything, and one readable file per entry. Export and import.

use super::{
    entry::{self, Entry, Revision, content_trust},
    grants,
    place::{self, Scope, check_key, check_namespace, is_id},
    write::{check_title, done},
};
use crate::{Error, Result, app::SharedApp, core::access, text, types::*, util};
use chrono::Utc;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    io::{Cursor, Read, Write as _},
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

pub const MAX_ARCHIVE: usize = 50 * 1024 * 1024;
/// Bounds what a small archive can expand to.
const MAX_MANIFEST: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
const MAX_NAME: usize = 100;
const FORMAT: &str = "crabwire-memory";
const VERSION: u64 = 1;
pub const MANIFEST: &str = "manifest.json";

/// Every live entry with its history, oldest revision first, and the newest revision number.
pub struct Snapshot {
    pub entries: Vec<(Entry, Vec<Revision>)>,
    pub rev: i64,
    /// Time of that revision.
    pub at: f64,
}

pub fn snapshot(app: &SharedApp) -> Result<Snapshot> {
    app.store.with(|c| {
        let (rev, at) =
            c.query_row("SELECT coalesce(max(rev), 0), coalesce(max(at), 0.0) FROM memory_history", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let mut history: HashMap<String, Vec<Revision>> = HashMap::new();
        let mut q = c.prepare("SELECT * FROM memory_history ORDER BY rev")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            history.entry(r.get("entry")?).or_default().push(Revision::from_row(r)?);
        }
        let mut q = c.prepare("SELECT * FROM memory_entries WHERE deleted_at IS NULL ORDER BY scope, namespace, pk")?;
        let entries = q
            .query_map([], Entry::from_row)?
            .map(|row| {
                row.map(|e| {
                    let revisions = history.remove(&e.id).unwrap_or_default();
                    (e, revisions)
                })
            })
            .collect::<rusqlite::Result<_>>()?;
        Ok(Snapshot { entries, rev, at })
    })
}

/// Every live entry, without history.
pub fn live(app: &SharedApp) -> Result<Vec<Entry>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT * FROM memory_entries WHERE deleted_at IS NULL ORDER BY scope, namespace, pk")?;
        let rows = q.query_map([], Entry::from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Path inside an archive or mirror.
fn file_path(e: &Entry) -> String {
    e.path().trim_start_matches(place::ROOT).trim_start_matches('/').to_string()
}

fn manifest(app: &SharedApp, snapshot: &Snapshot, at: f64) -> Value {
    let entry = |(e, history): &(Entry, Vec<Revision>)| {
        let origin = e.origin.as_ref();
        let history: Vec<Value> = history
            .iter()
            .map(|r| {
                json!({
                    "rev": r.rev, "at": r.at, "source": r.source, "action": r.action, "title": r.title, "body": r.body,
                    "scope": r.scope, "namespace": r.namespace, "key": r.key, "tags": r.tags,
                    "trust": content_trust(r.level),
                })
            })
            .collect();
        json!({
            "id": e.id, "scope": e.scope, "namespace": e.namespace, "key": e.key, "title": e.title, "body": e.body,
            "tags": e.tags, "created_at": e.created_at, "updated_at": e.updated_at, "created_by": e.created_by,
            "content_by": e.content_by, "content_trust": content_trust(e.level),
            "content_hash": entry::content_hash(&e.body), "sync_source": origin.map(|o| &o.source),
            "sync_key": origin.map(|o| &o.key), "path": file_path(e), "history": history,
        })
    };
    json!({
        "format": FORMAT, "version": VERSION, "exported_at": util::iso(at), "instance": app.cfg.public_url(),
        "entries": snapshot.entries.iter().map(entry).collect::<Vec<_>>(),
    })
}

/// JSON strings are valid YAML, so quoting never depends on the text.
pub(super) fn markdown(e: &Entry) -> String {
    format!(
        "---\nid: {}\nscope: {}\nnamespace: {}\nkey: {}\nsource: {}\nupdated: {}\ntags: {}\n---\n\n# {}\n\n{}\n",
        json!(e.id),
        json!(e.scope),
        json!(e.namespace),
        json!(e.key),
        json!(e.source),
        json!(util::iso(e.updated_at)),
        json!(e.tags),
        e.title.split_whitespace().collect::<Vec<_>>().join(" "),
        e.body.trim_end_matches('\n'),
    )
}

/// `INDEX.md` and one file per entry, by relative path.
pub fn readable_files(entries: impl Iterator<Item = Entry>) -> BTreeMap<String, String> {
    let (mut index, mut scope, mut out) = (String::from("# Memory index\n"), String::new(), BTreeMap::new());
    for e in entries {
        if scope != e.scope {
            scope = e.scope.clone();
            let _ = write!(index, "\n## {scope}\n\n");
        }
        let path = file_path(&e);
        let title = text::field(&e.title).replace('[', "(");
        let _ = writeln!(index, "- [{title}]({path}) {}", &util::iso(e.updated_at)[..10]);
        out.insert(path, markdown(&e));
    }
    out.insert("INDEX.md".into(), index);
    out
}

/// All files of an archive. `at` is the export time written to the manifest.
pub fn files(app: &SharedApp, snapshot: Snapshot, at: f64) -> BTreeMap<String, String> {
    let manifest = format!("{:#}\n", manifest(app, &snapshot, at));
    let mut out = readable_files(snapshot.entries.into_iter().map(|(e, _)| e));
    out.insert(MANIFEST.into(), manifest);
    out
}

/// File name and bytes of a complete archive, and the number of entries in it.
pub fn export(app: &SharedApp, who: &Caller) -> Result<(String, Vec<u8>, usize)> {
    access::require_owner(who)?;
    let (bytes, count) = pack(app)?;
    done(app, who, "memory_export", format!("{count} entries"));
    Ok((format!("{}.zip", Utc::now().format("%Y%m%d")), bytes, count))
}

/// Bytes of a complete archive, and the number of entries in it.
pub(super) fn pack(app: &SharedApp) -> Result<(Vec<u8>, usize)> {
    let snapshot = snapshot(app)?;
    let count = snapshot.entries.len();
    let mut files = files(app, snapshot, util::now());
    let failed = |e: zip::result::ZipError| Error::internal(format!("zip: {e}"));
    let mut zip = ZipWriter::new(Cursor::new(vec![]));
    let options = SimpleFileOptions::default().unix_permissions(0o600);
    let manifest = files.remove(MANIFEST).map(|text| (MANIFEST.to_string(), text));
    for (path, text) in manifest.into_iter().chain(files) {
        zip.start_file(path, options).map_err(failed)?;
        zip.write_all(text.as_bytes())?;
    }
    Ok((zip.finish().map_err(failed)?.into_inner(), count))
}

fn refuse(why: impl std::fmt::Display) -> Error {
    Error::invalid(format!("This is not a usable memory archive: {why}."))
}

/// Reads the manifest of an archive after checking the names of all its files.
pub fn read_zip(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() > MAX_ARCHIVE {
        return Err(Error::new(413, "request_too_large", "The archive is larger than 50 MiB."));
    }
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| refuse("it is not a zip file"))?;
    // The reader keeps one file per name, so repeated names only show in the directory's own count.
    let declared = bytes.windows(4).rposition(|w| w == b"PK\x05\x06").and_then(|at| bytes.get(at + 10..at + 12));
    if declared.is_none_or(|n| usize::from(u16::from_le_bytes([n[0], n[1]])) != zip.len()) {
        return Err(refuse("a file name occurs twice or the file list is damaged"));
    }
    let mut seen = HashSet::new();
    for name in zip.file_names() {
        let parts = name.strip_suffix('/').unwrap_or(name).split('/');
        let unsafe_name = name.contains(['\\', ':', '\0']) || parts.into_iter().any(|p| matches!(p, "" | "." | ".."));
        if unsafe_name || !seen.insert(name.to_lowercase()) {
            return Err(refuse(format!("the file name '{}' is unsafe or occurs twice", text::field(name))));
        }
    }
    let file = zip.by_name(MANIFEST).map_err(|_| refuse("manifest.json is missing"))?;
    let mut out = vec![];
    file.take(MAX_MANIFEST + 1).read_to_end(&mut out).map_err(|_| refuse("manifest.json is damaged"))?;
    if out.len() as u64 > MAX_MANIFEST {
        return Err(refuse("manifest.json is too large"));
    }
    Ok(out)
}

/// An entry of a manifest that passed every check.
struct Incoming {
    entry: Entry,
    history: Vec<Revision>,
}

pub struct ImportOptions {
    pub trust_owner: bool,
    pub overwrite: bool,
}

/// Imports a manifest in one transaction. Entries that cannot be taken are reported, the rest is imported.
pub fn import(app: &SharedApp, who: &Caller, manifest: &[u8], options: &ImportOptions, action: &str) -> Result<Value> {
    access::require_owner(who)?;
    if options.trust_owner && who.trust != Trust::Owner {
        return Err(Error::forbidden(
            "Only the owner in person can import text with owner trust. Leave out trust_owner.",
        ));
    }
    let manifest: Value = serde_json::from_slice(manifest).map_err(|_| refuse("manifest.json is not valid JSON"))?;
    if manifest["format"] != FORMAT || manifest["version"] != VERSION {
        return Err(refuse(format!("format must be {FORMAT}, version {VERSION}")));
    }
    let rows = manifest["entries"].as_array().ok_or_else(|| refuse("it has no entries"))?;
    if rows.len() > MAX_ENTRIES {
        return Err(refuse(format!("it has more than {MAX_ENTRIES} entries")));
    }
    check_places(rows)?;

    let mut scopes: HashMap<String, Option<String>> = HashMap::new();
    let mut ready = vec![];
    let mut report = Report::default();
    for row in rows {
        let taken = parse(row, who, options.trust_owner).and_then(|item| {
            let scope = &item.entry.scope;
            if !scopes.contains_key(scope) {
                let refusal = grants::check_write(app, who, &Scope::parse(scope)?).err().map(|e| e.message);
                scopes.insert(scope.clone(), refusal);
            }
            scopes[scope].clone().map_or(Ok(item), |why| Err(Error::invalid(why)))
        });
        match taken {
            Ok(item) => ready.push(item),
            Err(e) => report.add(&row["id"], "skipped", Some(e.message)),
        }
    }
    app.store.tx(|tx| {
        for item in ready {
            let id = json!(item.entry.id);
            let (outcome, reason) = store(tx, who, item, options.overwrite)?;
            report.add(&id, outcome, reason);
        }
        Ok(())
    })?;
    let out = report.json();
    done(app, who, action, format!("{} created, {} updated", out["created"], out["updated"]));
    Ok(out)
}

#[derive(Default)]
struct Report {
    counts: BTreeMap<&'static str, u64>,
    problems: Vec<Value>,
}

impl Report {
    fn add(&mut self, id: &Value, outcome: &'static str, reason: Option<String>) {
        *self.counts.entry(outcome).or_default() += 1;
        if let Some(reason) = reason {
            self.problems.push(json!({"id": id, "action": outcome, "reason": reason}));
        }
    }

    fn json(self) -> Value {
        let count = |name: &str| self.counts.get(name).copied().unwrap_or(0);
        let mut out: Map<String, Value> = ["created", "updated", "unchanged", "conflict", "skipped"]
            .into_iter()
            .map(|name| (name.to_string(), count(name).into()))
            .collect();
        out.insert("problems".into(), self.problems.into());
        out.into()
    }
}

/// Unsafe or repeated paths and ids mean the archive was tampered with, so nothing of it is used.
fn check_places(rows: &[Value]) -> Result<()> {
    let (mut paths, mut ids) = (HashSet::new(), HashSet::new());
    for row in rows {
        if let Some(path) = row["path"].as_str() {
            let full = format!("{}/{}", place::ROOT, path.strip_prefix("/memories/").unwrap_or(path));
            let place = place::Place::parse(&full).map_err(|_| refuse("an entry has an unsafe path"))?;
            if !paths.insert(place.to_string()) {
                return Err(refuse("two entries have the same path"));
            }
        }
        if let Some(id) = row["id"].as_str()
            && !ids.insert(id)
        {
            return Err(refuse("two entries have the same id"));
        }
    }
    Ok(())
}

fn text_member(row: &Value, name: &str) -> Result<String> {
    row[name].as_str().map(str::to_string).ok_or_else(|| Error::invalid(format!("{name} is missing")))
}

fn name_member(row: &Value, name: &str) -> String {
    row[name].as_str().map_or_else(|| "unknown".into(), |s| util::clip(&text::field(s), MAX_NAME))
}

fn tag_list(row: &Value) -> Vec<String> {
    let tags: Vec<String> =
        row["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(str::to_string)).collect();
    entry::clean_tags(&tags)
}

/// Epoch numbers, or ISO text; never in the future.
fn time_member(row: &Value, name: &str) -> f64 {
    let now = util::now();
    let at = row[name].as_f64().or_else(|| row[name].as_str().and_then(util::parse_iso));
    at.filter(|t| (0.0..=now).contains(t)).unwrap_or(now)
}

fn imported_level(trust: &Value, trust_owner: bool) -> Trust {
    match trust.as_str() {
        Some("owner") if trust_owner => Trust::Owner,
        Some("external") => Trust::External,
        Some("known") if trust_owner => Trust::Known,
        _ => Trust::Agent,
    }
}

fn parse(row: &Value, who: &Caller, trust_owner: bool) -> Result<Incoming> {
    let id = text_member(row, "id")?;
    if !is_id(&id) {
        return Err(Error::invalid("the id is not a memory id"));
    }
    let scope = Scope::parse(&text_member(row, "scope")?)?;
    let namespace = text_member(row, "namespace")?;
    check_namespace(&namespace)?;
    let key = row["key"].as_str();
    key.map_or(Ok(()), check_key)?;
    let body = text_member(row, "body")?;
    entry::check_body(&body)?;
    let created_by = name_member(row, "created_by");
    let title = text_member(row, "title")?;
    let entry = Entry {
        id,
        tags: tag_list(row),
        created_by: created_by.clone(),
        source: created_by,
        content_by: name_member(row, "content_by"),
        level: imported_level(&row["content_trust"], trust_owner),
        imported_by: Some(who.agent.clone()),
        created_at: time_member(row, "created_at"),
        updated_at: time_member(row, "updated_at"),
        ..Entry::new(who, &scope, &namespace, key, check_title(&title)?, &body)
    };
    if row["path"].as_str().is_some_and(|p| p.trim_start_matches("/memories/") != file_path(&entry)) {
        return Err(Error::invalid("its path does not match its scope, namespace and key"));
    }
    let history = row["history"].as_array().into_iter().flatten();
    let history = history.filter_map(|r| parse_revision(r, &entry, trust_owner)).collect();
    Ok(Incoming { entry, history })
}

/// Revisions that do not fit are left out; the entry itself matters more.
fn parse_revision(row: &Value, e: &Entry, trust_owner: bool) -> Option<Revision> {
    let body = row["body"].as_str().filter(|b| entry::check_body(b).is_ok())?;
    let scope = Scope::parse(row["scope"].as_str()?).ok()?;
    let namespace = row["namespace"].as_str().filter(|n| check_namespace(n).is_ok())?;
    Some(Revision {
        rev: 0,
        at: time_member(row, "at"),
        source: name_member(row, "source"),
        action: name_member(row, "action"),
        title: util::clip(row["title"].as_str()?, entry::MAX_TITLE),
        body: body.into(),
        scope: scope.to_string(),
        namespace: namespace.into(),
        key: row["key"].as_str().filter(|k| check_key(k).is_ok()).map(str::to_string),
        tags: tag_list(row),
        content_by: name_member(row, "source"),
        level: imported_level(&row["trust"], trust_owner),
        imported_by: e.imported_by.clone(),
    })
}

fn same(a: &Entry, b: &Entry) -> bool {
    a.title == b.title && a.body == b.body && a.tags == b.tags
}

fn store(tx: &Connection, who: &Caller, item: Incoming, overwrite: bool) -> Result<(&'static str, Option<String>)> {
    let Incoming { entry: new, history } = item;
    let by_id = entry::by_id(tx, &new.id)?;
    let live = match (&by_id, &new.key) {
        (Some(e), _) if e.deleted_at.is_none() => by_id.clone(),
        (_, Some(key)) => entry::by_slot(tx, &new.scope, &new.namespace, key)?,
        (_, None) => entry::by_content(tx, &new.scope, &new.body)?,
    };
    if let Some(mut old) = live {
        if same(&old, &new) || (new.key.is_none() && old.id != new.id) {
            return Ok(("unchanged", None));
        }
        if !overwrite {
            return Ok((
                "conflict",
                Some(format!("{} has other content; pass overwrite=true to replace it", old.path())),
            ));
        }
        old.title = new.title;
        old.body = new.body;
        old.tags = new.tags;
        old.source = who.agent.clone();
        old.content_by = new.content_by;
        old.level = new.level;
        old.imported_by = new.imported_by;
        old.writer = new.writer;
        old.updated_at = util::now();
        old.save(tx, "import", &who.agent)?;
        return Ok(("updated", None));
    }
    if by_id.is_none() {
        for r in &history {
            r.insert(tx, &new.id)?;
        }
    }
    new.save(tx, "import", &who.agent)?;
    Ok(("created", None))
}
