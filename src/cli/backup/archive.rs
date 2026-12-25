//! The archive format: which names it can hold, writing one, and reading one into a directory with every check.

use super::{Scratch, cannot, private_dir};
use crate::{Error, Result, config::DATABASE, core::status::PACKAGE_VERSION, util};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rusqlite::{Connection, OpenFlags, backup::Backup, backup::StepResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tar::{Archive, Builder, EntryType, Header};

/// Folders of the data directory that an archive can hold.
pub const TREES: [&str; 3] = ["avatars", "files", "memory-git"];
pub const CONFIG: &str = "config/crabwire.yaml";
pub const OVERLAY: &str = "config/local.yaml";
pub const ENV: &str = ".env";

const MANIFEST: &str = "manifest.json";
const FORMAT: &str = "crabwire-backup";
/// Rises when an older program could not use the tables any more.
const GENERATION: u32 = 1;
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Manifest {
    format: String,
    version: String,
    generation: u32,
    created_at: String,
    /// Folders whose whole content is here. Others are left alone by a restore.
    pub trees: Vec<String>,
    files: BTreeMap<String, String>,
}

impl Manifest {
    pub fn has(&self, name: &str) -> bool {
        self.files.contains_key(name)
    }
}

/// `claim-key`, `files-key`, `form-secret`, `owner-key` and whatever else holds a key of the instance.
pub fn is_key_file(name: &str) -> bool {
    ["-key", "-keys", "-secret"].iter().any(|end| name.strip_suffix(end).is_some_and(|stem| !stem.is_empty()))
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether an archive can hold this name. Everything else is refused, so nothing lands outside its place.
fn known(name: &str, dir: bool) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    let safe = |p: &&str| !matches!(*p, "" | "." | "..") && !p.contains(|c: char| c == '\\' || c.is_control());
    if !parts.iter().all(safe) {
        return false;
    }
    match parts.as_slice() {
        ["data", tree, ..] if TREES.contains(tree) => dir || parts.len() > 2,
        _ if dir => false,
        ["data", file] => *file == DATABASE || is_key_file(file),
        _ => [CONFIG, OVERLAY, ENV].contains(&name),
    }
}

pub struct Source<'a> {
    pub data: &'a Path,
    pub trees: &'a [&'a str],
    pub config: Vec<(&'static str, PathBuf)>,
}

/// Writes a complete archive to `out`, which appears only when it is finished.
pub fn write(source: &Source, out: &Path) -> Result<()> {
    let parent = out.parent().ok_or_else(|| Error::invalid("Name a file for the backup."))?;
    if out.is_dir() {
        return Err(Error::conflict(format!("{} is a directory. Name a file for the backup.", out.display())));
    }
    let scratch = Scratch::dir(source.data.join("backups").join(format!(".work-{}", util::new_id("", 12))))?;
    let database = scratch.0.join(DATABASE);
    copy_database(&source.data.join(DATABASE), &database)?;

    let temporary = Scratch(parent.join(format!(".crabwire-backup.{}", util::new_id("", 12))));
    let file = util::private_file().write(true).create_new(true).open(&temporary.0);
    let file = file.map_err(|e| cannot("write to", parent, &e))?;
    let written = pack(source, &database, &file).and_then(|()| Ok(file.sync_all()?));
    written.map_err(|e| Error::conflict(format!("The backup was not finished. {}", reason(&e))))?;
    fs::rename(&temporary.0, out).map_err(|e| cannot("write", out, &e))
}

/// Messages of `From<io::Error>` begin with a prefix that only makes sense in a log.
fn reason(e: &Error) -> String {
    e.message.strip_prefix("io: ").unwrap_or(&e.message).to_string()
}

/// One consistent state of a database that a server may be writing to.
fn copy_database(from: &Path, to: &Path) -> Result<()> {
    drop(util::private_file().write(true).create_new(true).open(to)?);
    let source = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    source.busy_timeout(Duration::from_secs(10))?;
    let mut target = Connection::open(to)?;
    let backup = Backup::new(&source, &mut target)?;
    // All pages in one step: with several, every write of the server would start the copy again.
    for _ in 0..100 {
        match backup.step(-1)? {
            StepResult::Done => return Ok(()),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err(Error::conflict("The database is busy. Try again."))
}

fn pack(source: &Source, database: &Path, out: &File) -> Result<()> {
    let mut tar = Packer {
        tar: Builder::new(GzEncoder::new(BufWriter::new(out), Compression::default())),
        files: BTreeMap::new(),
    };
    tar.file(&format!("data/{DATABASE}"), database)?;
    for item in fs::read_dir(source.data)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        if is_key_file(&name) && item.path().is_file() {
            tar.file(&format!("data/{name}"), &item.path())?;
        }
    }
    for tree in source.trees {
        tar.tree(&format!("data/{tree}"), &source.data.join(tree))?;
    }
    for (name, path) in &source.config {
        tar.file(name, path)?;
    }
    let manifest = Manifest {
        format: FORMAT.into(),
        version: PACKAGE_VERSION.into(),
        generation: GENERATION,
        created_at: util::iso(util::now()),
        trees: source.trees.iter().map(|t| t.to_string()).collect(),
        files: tar.files,
    };
    let text = serde_json::to_vec_pretty(&manifest)?;
    tar.tar.append_data(&mut header(EntryType::Regular, text.len() as u64), MANIFEST, text.as_slice())?;
    let gzip = tar.tar.into_inner()?;
    gzip.finish()?.flush()?;
    Ok(())
}

fn header(kind: EntryType, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(if kind == EntryType::Directory { 0o700 } else { 0o600 });
    header.set_mtime(util::now() as u64);
    header.set_size(size);
    header
}

struct Packer<W: Write> {
    tar: Builder<W>,
    files: BTreeMap<String, String>,
}

impl<W: Write> Packer<W> {
    /// A file that went away since it was listed is left out.
    fn file(&mut self, name: &str, path: &Path) -> Result<()> {
        let file = match File::open(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            file => file.map_err(|e| cannot("read", path, &e))?,
        };
        let size = file.metadata()?.len();
        // What is appended meanwhile is not part of the copy.
        let mut content = Hashing::new(BufReader::new(file).take(size));
        self.tar.append_data(&mut header(EntryType::Regular, size), name, &mut content)?;
        if content.length != size {
            return Err(Error::conflict(format!("{} changed while it was read. Try again.", path.display())));
        }
        self.files.insert(name.into(), content.finish());
        Ok(())
    }

    /// Links are left out. Folders are stored too, because Git needs its empty ones.
    fn tree(&mut self, name: &str, path: &Path) -> Result<()> {
        let mut items = match fs::read_dir(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            items => items.map_err(|e| cannot("read", path, &e))?.collect::<io::Result<Vec<_>>>()?,
        };
        items.sort_by_key(|i| i.file_name());
        self.tar.append_data(&mut header(EntryType::Directory, 0), name, io::empty())?;
        for item in items {
            let own = item.file_name();
            let Some(own) = own.to_str() else { continue };
            let child = format!("{name}/{own}");
            // `memory-git/key-...` exists only while Git runs.
            if child.starts_with("data/memory-git/key-") {
                continue;
            }
            match item.file_type()? {
                t if t.is_dir() => self.tree(&child, &item.path())?,
                t if t.is_file() => self.file(&child, &item.path())?,
                _ => {}
            }
        }
        Ok(())
    }
}

struct Hashing<R> {
    inner: R,
    sum: Sha256,
    length: u64,
}

impl<R: Read> Hashing<R> {
    fn new(inner: R) -> Self {
        Self { inner, sum: Sha256::new(), length: 0 }
    }
    fn finish(self) -> String {
        hex::encode(self.sum.finalize())
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.sum.update(&buf[..n]);
        self.length += n as u64;
        Ok(n)
    }
}

fn unusable(why: impl std::fmt::Display) -> Error {
    Error::conflict(format!("This is not a usable backup: {why}. Nothing was changed."))
}

/// Unpacks into the empty directory `to` and checks everything: names, kinds, checksums, completeness and version.
pub fn read(file: &Path, to: &Path) -> Result<Manifest> {
    let source = File::open(file).map_err(|e| cannot("read", file, &e))?;
    let broken = |e: io::Error| match e.kind() {
        ErrorKind::StorageFull | ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => {
            cannot("unpack to", to, &e)
        }
        _ => unusable("it is damaged or cut off"),
    };
    let mut archive = Archive::new(GzDecoder::new(BufReader::new(source)));
    let mut manifest: Option<Manifest> = None;
    let (mut found, mut seen) = (BTreeMap::new(), BTreeSet::new());
    for entry in archive.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let name = String::from_utf8(entry.path_bytes().into_owned());
        let name = name.map_err(|_| unusable("a name in it is not UTF-8"))?;
        let dir = entry.header().entry_type() == EntryType::Directory;
        let name = if dir { name.trim_end_matches('/').to_string() } else { name };
        if !dir && entry.header().entry_type() != EntryType::Regular {
            return Err(unusable("it holds a link or a special file"));
        }
        if !seen.insert(name.clone()) {
            return Err(unusable("a name occurs twice"));
        }
        if name == MANIFEST && !dir {
            let mut text = vec![];
            (&mut entry).take(MAX_MANIFEST).read_to_end(&mut text).map_err(broken)?;
            let parsed: Manifest =
                serde_json::from_slice(&text).map_err(|_| unusable("its manifest cannot be read"))?;
            check_version(&parsed)?;
            manifest = Some(parsed);
            continue;
        }
        if !known(&name, dir) {
            return Err(unusable("it holds a file that does not belong there"));
        }
        let path = to.join(&name);
        if dir {
            private_dir(&path)?;
            continue;
        }
        private_dir(path.parent().unwrap_or(to))?;
        let mut out = util::private_file().write(true).create_new(true).open(&path).map_err(broken)?;
        let mut content = Hashing::new(&mut entry);
        io::copy(&mut content, &mut out).and_then(|_| out.sync_all()).map_err(broken)?;
        found.insert(name, content.finish());
    }
    let manifest = manifest.ok_or_else(|| unusable("it has no manifest"))?;
    check_content(&manifest, &found, &seen)?;
    Ok(manifest)
}

fn check_version(manifest: &Manifest) -> Result<()> {
    let major = |version: &str| version.split('.').next().and_then(|n| n.parse::<u64>().ok());
    let own = major(PACKAGE_VERSION).unwrap_or_default();
    if manifest.format != FORMAT {
        return Err(unusable("another program made it"));
    }
    let theirs = major(&manifest.version).ok_or_else(|| unusable("its version cannot be read"))?;
    if theirs > own || manifest.generation > GENERATION {
        let text = format!("Version {} made this backup. Install that version or a newer one.", manifest.version);
        return Err(Error::conflict(text));
    }
    Ok(())
}

fn check_content(manifest: &Manifest, found: &BTreeMap<String, String>, seen: &BTreeSet<String>) -> Result<()> {
    if let Some(name) = manifest.files.keys().find(|name| !found.contains_key(*name)) {
        return Err(unusable(format!("{name:?} is missing")));
    }
    for (name, sum) in found {
        match manifest.files.get(name) {
            None => return Err(unusable(format!("its manifest does not list {name:?}"))),
            Some(listed) if listed != sum => return Err(unusable(format!("{name:?} does not match its checksum"))),
            Some(_) => {}
        }
    }
    if !manifest.has(&format!("data/{DATABASE}")) {
        return Err(unusable("it has no database"));
    }
    let covered = |name: &String| {
        let tree = name.strip_prefix("data/").and_then(|n| n.split('/').next()).filter(|t| TREES.contains(t));
        tree.is_none_or(|tree| manifest.trees.iter().any(|t| t == tree))
    };
    if !seen.iter().all(covered) || !manifest.trees.iter().all(|t| TREES.contains(&t.as_str())) {
        return Err(unusable("its folders do not match its manifest"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for good in ["data/crabwire.db", "data/claim-key", "data/form-secret", "data/files/f_1", ".env", CONFIG] {
            assert!(known(good, false), "{good}");
        }
        for bad in [
            "../data/claim-key",
            "/data/claim-key",
            "data/../.env",
            "data/files/../../x",
            "data/files/a\\b",
            "data/files",
            "data/other",
            "data/-key",
            "data/crabwire.db-wal",
            "config/x.yaml",
            "data//claim-key",
            "",
        ] {
            assert!(!known(bad, false), "{bad}");
        }
        assert!(known("data/memory-git/tree/.git/refs", true) && known("data/files", true));
        assert!(!known("data", true) && !known("data/claim-key", true) && !known("config", true));
    }
}
