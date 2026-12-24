//! Write-only copy of the live entries as Markdown files, and the timer shared with the Git backup.

use super::archive::readable_files;
use crate::{Error, Result, app::App, app::SharedApp, bus::Event};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::broadcast::{Receiver, error::RecvError},
    time::Instant,
};

/// Folders this program manages below a mirror or backup folder. Files elsewhere are left alone.
pub const MANAGED: [&str; 3] = ["general", "projects", "agents"];

/// Where the mirror goes, or `None` when it is switched off.
pub fn dir(app: &App) -> Option<PathBuf> {
    if !app.cfg.bool("memory.mirror", true) {
        return None;
    }
    Some(match (app.cfg.str("memory.mirror_dir").map(PathBuf::from), &app.cfg.dir) {
        (Some(dir), Some(base)) if dir.is_relative() => base.join(dir),
        (Some(dir), _) => dir,
        // An instance that lives in memory only has no data directory, and gets none from here.
        (None, _) => Some(app.cfg.data_dir()).filter(|d| d.is_dir())?.join("memory"),
    })
}

/// Writes every live entry below `dir` and returns their number.
pub fn write(app: &SharedApp, dir: &Path) -> Result<usize> {
    let entries = super::archive::live(app)?;
    let count = entries.len();
    write_tree(dir, &readable_files(entries.into_iter()))?;
    Ok(count)
}

/// Makes the managed folders hold exactly these files. Unchanged files are not touched.
pub fn write_tree(dir: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    let make = |path: &Path| fs::DirBuilder::new().recursive(true).mode(0o700).create(path);
    make(dir)?;
    for (name, text) in files {
        let path = dir.join(name);
        if fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        let parent = path.parent().ok_or_else(|| Error::internal("memory file without a folder"))?;
        make(parent)?;
        let temp = parent.join(".swb-write.tmp");
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temp)?;
        file.write_all(text.as_bytes())?;
        fs::rename(&temp, &path)?;
    }
    for name in MANAGED {
        remove_stale(dir, Path::new(name), files)?;
    }
    Ok(())
}

fn remove_stale(root: &Path, folder: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    let path = root.join(folder);
    // Symbolic links are never followed.
    if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    for item in fs::read_dir(&path)? {
        let item = item?;
        let name = folder.join(item.file_name());
        if item.file_type()?.is_dir() {
            remove_stale(root, &name, files)?;
        } else if name.extension().is_some_and(|e| e == "md") && !files.contains_key(&*name.to_string_lossy()) {
            fs::remove_file(item.path())?;
        }
    }
    let _ = fs::remove_dir(&path); // only succeeds when empty
    Ok(())
}

/// Work to do some time after memory changed.
pub trait Job: Send + Sync + 'static {
    /// Waits this long after a change; under constant changes at most the second value.
    fn delays(&self, app: &SharedApp) -> (Duration, Duration);
    /// Runs the job. Returns when to run again without a new change.
    fn run(&self, app: SharedApp) -> impl Future<Output = Option<Duration>> + Send;
}

pub struct Mirror;

impl Job for Mirror {
    fn delays(&self, app: &SharedApp) -> (Duration, Duration) {
        let delay = app.cfg.f64("memory.mirror_debounce_s", 2.0).clamp(0.0, 86_400.0);
        (Duration::from_secs_f64(delay), Duration::from_secs_f64(delay * 10.0))
    }

    async fn run(&self, app: SharedApp) -> Option<Duration> {
        let dir = dir(&app)?;
        match tokio::task::spawn_blocking(move || write(&app, &dir)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("memory mirror: {e}"),
            Err(e) => tracing::warn!("memory mirror stopped: {e}"),
        }
        None
    }
}

/// Runs `job` once at start and then after changes, until the application goes away or is reloaded.
pub fn spawn(app: &SharedApp, job: impl Job) {
    let (weak, events) = (Arc::downgrade(app), app.bus.subscribe());
    tokio::spawn(watch(weak, events, job));
}

async fn watch(app: Weak<App>, mut events: Receiver<Event>, job: impl Job) {
    let mut first_change = Some(Instant::now());
    let mut due = Some(Instant::now());
    loop {
        let timer = async {
            match due {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let changed = tokio::select! {
            event = events.recv() => match event {
                // Renaming a project or an agent moves its entries.
                Ok(Event::Changed { topic: "memory" | "projects" | "agents" | "tokens" } | Event::Access { .. })
                | Err(RecvError::Lagged(_)) => true,
                Ok(Event::Reload) | Err(RecvError::Closed) => return,
                Ok(_) => continue,
            },
            () = timer => false,
        };
        let Some(app) = app.upgrade() else { return };
        if changed {
            let (delay, max) = job.delays(&app);
            let now = Instant::now();
            let first = *first_change.get_or_insert(now);
            due = Some((now + delay).min(first + max.max(delay)));
        } else {
            first_change = None;
            due = job.run(app).await.map(|wait| Instant::now() + wait);
        }
    }
}
