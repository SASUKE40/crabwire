//! Backup archives, restore and automatic copies (docs/spec/22-config-cli.md section 10).
//!
//! An archive is a gzip tar. The files of the data directory are below `data/`; the configuration keeps its place in the
//! instance directory. `manifest.json` lists the SHA-256 of every file and the folders that the archive covers.

use super::Dir;
use crate::{
    Error, Result,
    config::{Address, Config, DATABASE, Options},
    util,
};
use archive::{Source, TREES};
use std::{
    fs,
    path::{Path, PathBuf},
};

mod archive;
mod auto;
mod restore;

pub use auto::before_open;

pub async fn backup(dir: Dir, out: Option<PathBuf>, include_env: bool) -> Result<i32> {
    let (root, cfg) = instance(&dir)?;
    let data = cfg.data_dir();
    if !data.join(DATABASE).is_file() {
        let text = format!("There is no database in {}. Name the instance with --dir.", data.display());
        return Err(Error::not_found(text));
    }
    let backups = data.join("backups");
    private_dir(&backups)?;
    let out = match out {
        Some(out) => root_of(&Dir::default())?.join(out),
        None => free_name(&backups, "crabwire-", "")?,
    };
    let config = if include_env { config_files(&root, cfg.file.as_deref()) } else { vec![] };
    archive::write(&Source { data: &data, trees: &TREES, config }, &out)?;
    println!("Backup saved at {}.", out.display());
    if !include_env {
        println!("The configuration and .env are not in it. Use --include-env to add them.");
    }
    Ok(0)
}

pub async fn restore(dir: Dir, file: PathBuf, force: bool) -> Result<i32> {
    let data = restore::run(&root_of(&dir)?, dir.dir.is_some(), &file, force)?;
    println!("Backup restored to {}.", data.display());
    if let Some(text) = missing_key(&dir) {
        println!("{text}");
    }
    Ok(0)
}

/// What to do when the restored instance has no owner key, without which nobody can sign in.
fn missing_key(dir: &Dir) -> Option<String> {
    let options = Options { dir: dir.dir.clone(), address: Address::Pending, ..Default::default() };
    let cfg = Config::load_with(&options).ok()?;
    // Hosted deployments make a key when they start.
    if cfg.env("CRABWIRE_KEY_OWNER").or(cfg.env("CRABWIRE_DEPLOY_PLATFORM")).is_some() {
        return None;
    }
    let (root, at) = (root_of(dir).ok()?, dir.option());
    // `init` does not touch files that are there.
    let first = if [archive::CONFIG, archive::ENV].iter().any(|name| root.join(name).exists()) {
        format!("add CRABWIRE_KEY_OWNER with at least 24 characters to {}", root.join(archive::ENV).display())
    } else {
        format!("run crabwire init{at}")
    };
    Some(format!(
        "There is no owner key, so nobody can sign in yet. First {first}. Then run crabwire up{at} and, while it runs, \
         crabwire login-link{at}."
    ))
}

/// A configuration problem is a plain failure for these commands, not a usage error.
fn as_failure(e: Error) -> Error {
    Error { status: 409, ..e }
}

fn root_of(dir: &Dir) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    Ok(dir.dir.as_ref().map_or(cwd.clone(), |d| cwd.join(d)))
}

fn instance(dir: &Dir) -> Result<(PathBuf, Config)> {
    Ok((root_of(dir)?, Config::load(dir.dir.as_deref()).map_err(as_failure)?))
}

/// `(name in the archive, path)` of the configuration, its overlay and `.env`, where they exist.
fn config_files(root: &Path, config: Option<&Path>) -> Vec<(&'static str, PathBuf)> {
    let overlay = config.map(|c| c.with_file_name("local.yaml"));
    let all = [
        (archive::CONFIG, config.map(Path::to_path_buf)),
        (archive::OVERLAY, overlay),
        (archive::ENV, Some(root.join(".env"))),
    ];
    all.into_iter().filter_map(|(name, path)| Some((name, path?))).filter(|(_, path)| path.is_file()).collect()
}

fn private_dir(path: &Path) -> Result<()> {
    util::private_dir(path).map_err(|e| cannot("make", path, &e))
}

fn cannot(what: &str, path: &Path, e: &std::io::Error) -> Error {
    Error::conflict(format!("Cannot {what} {}: {}.", path.display(), e.kind()))
}

/// `<prefix><UTC stamp><suffix>.tar.gz`, with a number when that second already has one.
fn free_name(dir: &Path, prefix: &str, suffix: &str) -> Result<PathBuf> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let names = (1..100).map(|n| match n {
        1 => format!("{prefix}{stamp}{suffix}.tar.gz"),
        n => format!("{prefix}{stamp}{suffix}-{n}.tar.gz"),
    });
    let free = names.map(|name| dir.join(name)).find(|path| path.symlink_metadata().is_err());
    free.ok_or_else(|| Error::conflict("There are too many backups of this second. Try again."))
}

/// A private directory or file that goes away with the value.
struct Scratch(PathBuf);

impl Scratch {
    fn dir(path: PathBuf) -> Result<Self> {
        private_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() { fs::remove_dir_all(&self.0) } else { fs::remove_file(&self.0) };
    }
}

#[cfg(test)]
mod tests;
