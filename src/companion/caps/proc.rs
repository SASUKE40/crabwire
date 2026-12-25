//! Environment lookups and child processes.

use super::fail;
use crate::Result;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

/// Variables every child may see.
const BASE: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SystemRoot",
    "APPDATA",
    "LOCALAPPDATA",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TEMP",
    "TMP",
];

/// A snapshot of environment variables.
#[derive(Clone, Default)]
pub struct Env(Arc<BTreeMap<String, String>>);

impl Env {
    pub fn process() -> Self {
        Self::from_pairs(std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))))
    }
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(Arc::new(pairs.into_iter().collect()))
    }
    /// The value, unless unset or empty.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str).filter(|v| !v.is_empty())
    }
    pub fn home(&self) -> PathBuf {
        self.get("HOME").or_else(|| self.get("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
    }
    /// `$XDG_CONFIG_HOME` when absolute, else `~/.config`.
    pub fn config_home(&self) -> PathBuf {
        let xdg = self.get("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
        xdg.unwrap_or_else(|| self.home().join(".config"))
    }
    /// Finds an executable by absolute path or on `PATH`. Windows batch files are refused: their argument
    /// parsing cannot be made safe.
    pub fn which(&self, name: &str) -> Option<PathBuf> {
        if Path::new(name).is_absolute() {
            return Some(PathBuf::from(name)).filter(|p| runnable(p));
        }
        if name.is_empty() || name.contains(['/', '\\']) {
            return None;
        }
        std::env::split_paths(self.get("PATH")?).filter(|d| d.is_absolute()).find_map(|dir| in_dir(&dir, name))
    }
    /// The variables a child gets: the base set, `XDG_*` and `extra`.
    pub fn child(&self, extra: &[&str]) -> Vec<(String, String)> {
        let keep = |k: &str| BASE.contains(&k) || k.starts_with("XDG_") || extra.contains(&k);
        self.0.iter().filter(|(k, _)| keep(k)).map(|(k, v)| (k.clone(), v.clone())).collect()
    }
    /// All variables but crabwire's own, for agents that find their credentials in the environment.
    pub fn user(&self) -> Vec<(String, String)> {
        self.0.iter().filter(|(k, _)| !k.starts_with("CRABWIRE_")).map(|(k, v)| (k.clone(), v.clone())).collect()
    }
    pub fn everything(&self) -> Vec<(String, String)> {
        self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// `name` in `dir`, with `.exe` or `.com` added on Windows.
pub fn in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let names = if cfg!(windows) {
        vec![name.into(), format!("{name}.exe"), format!("{name}.com")]
    } else {
        vec![name.to_string()]
    };
    names.into_iter().map(|n| dir.join(n)).find(|p| runnable(p))
}

fn runnable(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    if ["cmd", "bat"].contains(&ext.as_str()) || (cfg!(windows) && !["exe", "com"].contains(&ext.as_str())) {
        return false;
    }
    let Ok(meta) = std::fs::metadata(path) else { return false };
    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let executable = true;
    meta.is_file() && executable
}

/// One program run to completion.
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(String, String)>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    /// Most bytes accepted on standard output.
    pub limit: usize,
}

pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// The first 64 KiB, for recognising known failures only.
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RunError {
    Start,
    Timeout,
    TooLarge,
}

const STDERR_LIMIT: usize = 64 << 10;

impl Spec {
    pub fn new(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(OsString::from).collect(),
            env: vec![],
            stdin: None,
            timeout: Duration::from_secs(10),
            limit: 1 << 20,
        }
    }
    pub fn env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }
    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }
    pub fn timeout(mut self, seconds: f64) -> Self {
        self.timeout = Duration::from_secs_f64(seconds);
        self
    }
    pub fn limit(mut self, bytes: usize) -> Self {
        self.limit = bytes;
        self
    }

    pub async fn run(self) -> Result<Output, RunError> {
        let group = Group::spawn(&self.program, &self.args, &self.env, self.stdin.is_some(), true)?;
        let work = group.finish(self.stdin.as_deref(), self.limit);
        tokio::time::timeout(self.timeout, work).await.unwrap_or(Err(RunError::Timeout))
    }
}

async fn read_limited(pipe: Option<impl AsyncRead + Unpin>, limit: usize) -> Result<Vec<u8>, RunError> {
    let mut out = vec![];
    if let Some(pipe) = pipe {
        pipe.take(limit as u64 + 1).read_to_end(&mut out).await.map_err(|_| RunError::Start)?;
    }
    if out.len() > limit { Err(RunError::TooLarge) } else { Ok(out) }
}

/// Keeps the first `limit` bytes and discards the rest, so that the child never blocks.
async fn read_head(pipe: Option<impl AsyncRead + Unpin>, limit: usize) -> Result<Vec<u8>, RunError> {
    let mut out = vec![];
    if let Some(mut pipe) = pipe {
        (&mut pipe).take(limit as u64).read_to_end(&mut out).await.map_err(|_| RunError::Start)?;
        let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
    }
    Ok(out)
}

/// A child in its own process group; dropping it kills the whole group.
pub struct Group {
    pub child: Child,
    #[cfg(unix)]
    pid: Option<i32>,
}

impl Group {
    pub fn spawn(
        program: &Path,
        args: &[OsString],
        env: &[(String, String)],
        stdin: bool,
        stderr: bool,
    ) -> Result<Self, RunError> {
        let pipe = |on| if on { Stdio::piped() } else { Stdio::null() };
        let mut command = Command::new(program);
        command.args(args).env_clear().envs(env.iter().cloned());
        command.stdin(pipe(stdin)).stdout(Stdio::piped()).stderr(pipe(stderr)).kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn().map_err(|_| RunError::Start)?;
        #[cfg(unix)]
        let pid = child.id().and_then(|p| i32::try_from(p).ok());
        Ok(Self {
            child,
            #[cfg(unix)]
            pid,
        })
    }
}

impl Group {
    /// Writes `stdin`, reads all output, of which `limit` bytes are accepted, and waits for the end.
    pub async fn finish(mut self, stdin: Option<&[u8]>, limit: usize) -> Result<Output, RunError> {
        let pipe = self.child.stdin.take();
        let feed = async {
            if let (Some(mut pipe), Some(data)) = (pipe, stdin) {
                // A program may exit without reading everything.
                let _ = pipe.write_all(data).await;
            }
            Ok(())
        };
        let ((), stdout, stderr) = tokio::try_join!(
            feed,
            read_limited(self.child.stdout.take(), limit),
            read_head(self.child.stderr.take(), STDERR_LIMIT)
        )?;
        let status = self.child.wait().await.map_err(|_| RunError::Start)?;
        Ok(Output { code: status.code(), stdout, stderr: String::from_utf8_lossy(&stderr).into_owned() })
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        // While the child is not reaped its pid, and so the group id, cannot be reused.
        if let (Some(pid), Ok(None)) = (self.pid, self.child.try_wait()) {
            // SAFETY: plain system call on a group this process created.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
        }
    }
}

/// Runs `spec`, which must exit 0 and print one JSON document.
pub async fn run_json(spec: Spec, failed: &str) -> Result<serde_json::Value> {
    let out = spec.run().await.map_err(|_| fail(failed))?;
    if out.code != Some(0) {
        return Err(fail(failed));
    }
    serde_json::from_slice(&out.stdout).map_err(|_| fail(failed))
}

/// Runs its closure when dropped, also when a future is cancelled.
pub struct OnDrop<F: FnMut()>(pub F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// True when `path` is owned by this user and has exactly `mode`.
#[cfg(unix)]
pub fn private(meta: &std::fs::Metadata, mode: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    owned(meta) && meta.mode() & 0o7777 == mode
}

#[cfg(unix)]
pub fn owned(meta: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    std::os::unix::fs::MetadataExt::uid(meta) == unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::super::testing::Bed;
    use super::*;

    #[tokio::test]
    async fn limits_time_and_output() {
        let bed = Bed::new();
        let sh = |script: &str| Spec::new("/bin/sh", &["-c", script]).env(bed.env(&[]).child(&[]));
        let out = sh("cat; exit 3").stdin("hi").run().await.unwrap();
        assert_eq!((out.code, out.stdout.as_slice()), (Some(3), b"hi".as_slice()));
        assert_eq!(sh("sleep 5").timeout(0.1).run().await.err(), Some(RunError::Timeout));
        assert_eq!(sh("echo 12345").limit(3).run().await.err(), Some(RunError::TooLarge));
        assert_eq!(Spec::new("/nonexistent", &[]).run().await.err(), Some(RunError::Start));
    }

    #[tokio::test]
    async fn a_timeout_kills_grandchildren() {
        let bed = Bed::new();
        let marker = bed.path("late");
        let script = format!("(sleep 0.6; touch {}) & wait", marker.display());
        let spec = Spec::new("/bin/sh", &["-c", &script]).env(bed.env(&[]).child(&[])).timeout(0.2);
        assert_eq!(spec.run().await.err(), Some(RunError::Timeout));
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!marker.exists());
    }

    #[test]
    fn finds_programs_and_filters_variables() {
        let bed = Bed::new();
        bed.program("tool", "#!/bin/sh\n");
        std::fs::write(bed.path("bin").join("plain"), "x").unwrap();
        bed.program("bad.cmd", "#!/bin/sh\n");
        let env = bed.env(&[("SECRET", "s"), ("XDG_CONFIG_HOME", "relative")]);
        assert_eq!(env.which("tool"), Some(bed.path("bin").join("tool")));
        for missing in ["plain", "bad.cmd", "../bin/tool", ""] {
            assert_eq!(env.which(missing), None, "{missing}");
        }
        assert_eq!(env.config_home(), bed.path(".config"));
        assert!(env.child(&[]).iter().all(|(k, _)| k != "SECRET"));
        assert!(env.child(&["SECRET"]).iter().any(|(k, _)| k == "SECRET"));
    }
}
