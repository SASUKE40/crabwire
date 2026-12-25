//! A copy of the database and the keys before another version of the program opens them.

use super::{
    archive::{self, Source},
    free_name, private_dir,
};
use crate::{
    Error, Result,
    config::{Config, DATABASE},
    core::status::PACKAGE_VERSION,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Call before the database is opened. Does nothing when this version was the last to use it.
pub fn before_open(cfg: &Config) -> Result<()> {
    let data = cfg.data_dir();
    let Some((version, used_at)) = last_use(&data.join(DATABASE))? else { return Ok(()) };
    let major = |v: &str| v.split('.').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or_default();
    // A newer major version is refused right after this, so there is nothing to protect.
    if version == PACKAGE_VERSION || major(&version) > major(PACKAGE_VERSION) {
        return Ok(());
    }
    let dir = data.join("backups/auto");
    private_dir(&dir)?;
    let label: String = version.chars().filter(|c| c.is_ascii_alphanumeric() || ".-+".contains(*c)).take(40).collect();
    // A start that failed after its copy must not fill the folder with more of them.
    if copies(&dir)?.iter().any(|(made, _)| *made > used_at) {
        return Ok(());
    }
    let out = free_name(&dir, "crabwire-", &format!("-from-{label}"))?;
    // Stored files are not touched by an update, and can be large.
    archive::write(&Source { data: &data, trees: &[], config: vec![] }, &out).map_err(|e| {
        Error::conflict(format!("Version {PACKAGE_VERSION} needs a copy of the data before it starts. {}", e.message))
    })?;
    tracing::info!("saved a copy of the data of version {version}: {}", out.display());
    prune(&dir, cfg.u64("backup.keep", 7), cfg.u64("backup.max_age_days", 30))
}

/// The version that last opened this database and when. `None` for a new or foreign file.
fn last_use(path: &Path) -> Result<Option<(String, SystemTime)>> {
    if !path.is_file() {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(10))?;
    if !db.table_exists(None, "kv")? {
        return Ok(None);
    }
    let sql = "SELECT value, updated_at FROM kv WHERE ns='instance' AND key='version'";
    let row: Option<(String, f64)> = db.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let time = |at: f64| Duration::try_from_secs_f64(at).ok().and_then(|d| SystemTime::UNIX_EPOCH.checked_add(d));
    Ok(row.map(|(version, at)| (version, time(at).unwrap_or(SystemTime::UNIX_EPOCH))))
}

/// Finished copies with their time, newest first.
fn copies(dir: &Path) -> Result<Vec<(SystemTime, PathBuf)>> {
    let mut out = vec![];
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with("crabwire-") && name.ends_with(".tar.gz") && item.file_type()?.is_file() {
            out.push((item.metadata()?.modified()?, item.path()));
        }
    }
    out.sort_by(|a, b| b.cmp(a));
    Ok(out)
}

/// The newest copy always stays.
pub(super) fn prune(dir: &Path, keep: u64, days: u64) -> Result<()> {
    let oldest = SystemTime::now().checked_sub(Duration::from_secs(days.saturating_mul(86_400)));
    for (n, (made, path)) in copies(dir)?.into_iter().enumerate().skip(1) {
        if n as u64 >= keep || oldest.is_some_and(|oldest| made < oldest) {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}
