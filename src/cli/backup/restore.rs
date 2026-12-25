//! Restore: everything is unpacked and checked beside the data first, then renamed into place.

use super::{Scratch, archive, as_failure, cannot, private_dir};
use crate::{
    Error, Result,
    config::{Address, Config, DATABASE, Options},
    util,
};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

/// What may be in a data directory that counts as empty.
const IGNORED: [&str; 3] = ["backups", ".updates", "lost+found"];

/// Returns the data directory. `named` tells whether `root` was given with `--dir`.
pub fn run(root: &Path, named: bool, file: &Path, force: bool) -> Result<PathBuf> {
    let current = Config::load(named.then_some(root));
    // Without a usable configuration the archive's own may still say where the data goes.
    let data = current.as_ref().map_or_else(|_| root.join("data"), Config::data_dir);
    into(&data, &Request { root, current: &current, file, force })
}

struct Request<'a> {
    root: &'a Path,
    current: &'a Result<Config>,
    file: &'a Path,
    force: bool,
}

fn into(data: &Path, request: &Request) -> Result<PathBuf> {
    let made = !data.exists();
    private_dir(data)?;
    let done = unpack(data, request);
    if made {
        // Only goes when it is still empty.
        let _ = fs::remove_dir(data);
    }
    done
}

fn unpack(data: &Path, request: &Request) -> Result<PathBuf> {
    let Request { root, current, file, force } = *request;
    let staging = Scratch::dir(data.join(format!(".restore-{}", util::new_id("", 12))))?;
    let new = staging.0.join("new");
    private_dir(&new)?;
    let manifest = archive::read(file, &new)?;

    let config = current.as_ref().ok().and_then(|c| c.file.clone()).unwrap_or_else(|| root.join(archive::CONFIG));
    if manifest.has(archive::CONFIG) {
        // The restored configuration decides where the data belongs.
        let options = Options { dir: Some(new.clone()), address: Address::Pending, ..Default::default() };
        let place = Config::load_with(&options).map_err(as_failure)?.data_dir();
        let place = place.strip_prefix(&new).map(|own| root.join(own)).unwrap_or(place);
        if place != data {
            drop(staging);
            return into(&place, request);
        }
    } else if let Err(e) = current {
        return Err(as_failure(e.clone()));
    }

    let targets = [
        (archive::CONFIG, config.clone()),
        (archive::OVERLAY, config.with_file_name("local.yaml")),
        (archive::ENV, root.join(".env")),
    ];
    let targets: Vec<_> = targets.into_iter().filter(|(name, _)| manifest.has(name)).collect();
    if !force {
        if let Some(name) = first_used(data, &staging.0)? {
            let text = format!("{} already holds {name}. Use --force to replace the data.", data.display());
            return Err(Error::conflict(text));
        }
        if let Some((_, path)) = targets.iter().find(|(_, path)| path.symlink_metadata().is_ok()) {
            return Err(Error::conflict(format!("{} already exists. Use --force to replace it.", path.display())));
        }
    }
    let lock = lock(&data.join(DATABASE))?;

    let old = staging.0.join("old");
    private_dir(&old)?;
    let mut swap = Swap::default();
    for name in replaced(data, &new.join("data"), &manifest.trees)? {
        swap.plan(data.join(&name), old.join(&name), new.join("data").join(&name));
    }
    let mut beside = vec![];
    for (name, path) in targets {
        let staged = Beside::new(&new.join(name), &path, name == archive::ENV)?;
        swap.plan(path, staged.old.0.clone(), staged.new.0.clone());
        beside.push(staged);
    }
    drop(lock);
    match swap.run() {
        Ok(()) => Ok(data.to_path_buf()),
        Err(Failed { error, undone: true }) => {
            Err(Error::conflict(format!("{} The earlier data is back in place.", error.message)))
        }
        Err(Failed { error, .. }) => {
            // The earlier files must outlive this command.
            let text = format!("{} Move the earlier files back from {}.", error.message, old.display());
            std::mem::forget((staging, beside));
            Err(Error::conflict(text))
        }
    }
}

fn first_used(data: &Path, staging: &Path) -> Result<Option<String>> {
    for item in fs::read_dir(data)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        if !IGNORED.contains(&name.as_str()) && item.path() != staging {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Names in the data directory that this restore replaces or removes: what the archive has, the present database with
/// its side files, the present keys, and the folders that the archive covers.
fn replaced(data: &Path, new: &Path, trees: &[String]) -> Result<Vec<String>> {
    let mut names = vec![];
    for dir in [new, data] {
        for item in fs::read_dir(dir)? {
            let name = item?.file_name().to_string_lossy().into_owned();
            let ours = dir == new
                || name == DATABASE
                || ["-wal", "-shm", "-journal"].iter().any(|end| name.strip_suffix(end) == Some(DATABASE))
                || archive::is_key_file(&name)
                || trees.contains(&name);
            if ours && !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(names)
}

/// Fails while a server has the database open. The returned connection keeps others out.
fn lock(path: &Path) -> Result<Option<Connection>> {
    if !path.is_file() {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::ZERO)?;
    match db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;") {
        Ok(()) => Ok(Some(db)),
        Err(e) if matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)) => {
            Err(Error::conflict("crabwire is running with this data. Stop it, then restore."))
        }
        // A damaged database is a good reason to restore.
        Err(_) => Ok(None),
    }
}

/// A new file and a place for the old one in the directory of `target`, which may be on another disk than the data.
struct Beside {
    new: Scratch,
    old: Scratch,
}

impl Beside {
    fn new(from: &Path, target: &Path, private: bool) -> Result<Self> {
        let parent = target.parent().ok_or_else(|| Error::internal("a file name is missing"))?;
        fs::create_dir_all(parent).map_err(|e| cannot("make", parent, &e))?;
        let id = util::new_id("", 12);
        let out = Self {
            new: Scratch(parent.join(format!(".crabwire-new.{id}"))),
            old: Scratch(parent.join(format!(".crabwire-old.{id}"))),
        };
        let write = || {
            let mut options = if private { util::private_file() } else { fs::OpenOptions::new() };
            let mut file = options.write(true).create_new(true).open(&out.new.0)?;
            std::io::copy(&mut fs::File::open(from)?, &mut file)?;
            file.sync_all()
        };
        write().map_err(|e| cannot("write to", parent, &e))?;
        Ok(out)
    }
}

/// Renames that happen together: when one fails, those before it are taken back.
#[derive(Default)]
pub(super) struct Swap {
    planned: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug)]
pub(super) struct Failed {
    error: Error,
    pub undone: bool,
}

impl Swap {
    /// `target` moves to `old`, then `new` takes its place. Either may be missing.
    pub fn plan(&mut self, target: PathBuf, old: PathBuf, new: PathBuf) {
        self.planned.extend([(target.clone(), old), (new, target)]);
    }

    pub fn run(self) -> Result<(), Failed> {
        let mut done: Vec<(PathBuf, PathBuf)> = vec![];
        for (from, to) in self.planned {
            match fs::rename(&from, &to) {
                Ok(()) => done.push((from, to)),
                Err(e) if e.kind() == ErrorKind::NotFound && from.symlink_metadata().is_err() => {}
                Err(e) => {
                    let failed = done.iter().rev().filter(|(from, to)| fs::rename(to, from).is_err()).count();
                    return Err(Failed { error: cannot("replace", &from, &e), undone: failed == 0 });
                }
            }
        }
        Ok(())
    }
}
