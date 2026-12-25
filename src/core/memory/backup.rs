//! Git backup of the archive: a private work tree in the data directory, pushed to a remote the owner names.

use super::{
    archive::{self, ImportOptions, MANIFEST},
    entry::{get_state, set_state},
    mirror::{self, Job, MANAGED},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        access, audit,
        claims::{self, Field, Kind, Then},
        notices,
    },
    types::*,
    util,
};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::LazyLock,
    time::Duration,
};
use tokio::process::Command;
use url::Url;

/// Reserved name, so `secrets_get` never returns it.
const CREDENTIAL: &str = "CRABWIRE_INTERNAL_MEMORY_BACKUP";
const NOTICE: &str = "memory-backup";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_SECONDS: [f64; 4] = [60.0, 300.0, 900.0, 3600.0];
const WORK_BRANCH: &str = "refs/heads/crabwire-backup";
/// For remotes that are not `git@...`.
const PROTOCOLS: &str = if cfg!(test) { "https:file" } else { "https" };

static SSH_REMOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^git@[A-Za-z0-9][A-Za-z0-9.-]{0,252}:[A-Za-z0-9._~/][A-Za-z0-9._~/+-]{0,500}$").unwrap()
});
static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9._/+-]{0,199}$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct State {
    enabled: bool,
    remote: String,
    branch: String,
    author_name: String,
    author_email: String,
    last_success_at: Option<f64>,
    last_attempt_at: Option<f64>,
    last_commit: Option<String>,
    last_error: Option<String>,
    next_retry_at: Option<f64>,
    failures: usize,
    /// Head of the remote branch as we left it. Anything else there means somebody else pushed.
    base: Option<String>,
    /// Newest revision in the last backup.
    rev: i64,
    credential_claimed_at: Option<f64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            enabled: false,
            remote: String::new(),
            branch: "main".into(),
            author_name: "crabwire".into(),
            author_email: "crabwire@localhost".into(),
            last_success_at: None,
            last_attempt_at: None,
            last_commit: None,
            last_error: None,
            next_retry_at: None,
            failures: 0,
            base: None,
            rev: 0,
            credential_claimed_at: None,
        }
    }
}

fn load(c: &Connection) -> Result<State> {
    Ok(get_state(c, "backup")?.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

fn update(app: &SharedApp, f: impl FnOnce(&mut State)) -> Result<State> {
    app.store.tx(|tx| {
        let mut state = load(tx)?;
        f(&mut state);
        set_state(tx, "backup", &serde_json::to_string(&state)?)?;
        Ok(state)
    })
}

fn pending(c: &Connection, state: &State) -> Result<u64> {
    Ok(c.query_row("SELECT count(*) FROM memory_history WHERE rev > ?1", [state.rev], |r| r.get(0))?)
}

fn search_path(app: &SharedApp) -> String {
    app.cfg.env("PATH").unwrap_or("/usr/local/bin:/usr/bin:/bin").to_string()
}

fn git_available(app: &SharedApp) -> bool {
    std::env::split_paths(&search_path(app)).any(|dir| dir.join("git").is_file())
}

fn credential(app: &SharedApp) -> Option<String> {
    claims::internal_secret(app, CREDENTIAL)
}

pub fn status(app: &SharedApp, who: &Caller) -> Result<Value> {
    access::require_owner(who)?;
    let saved = credential(app).is_some();
    if saved && claims::is_stored(app, CREDENTIAL) && app.store.with(load)?.credential_claimed_at.is_none() {
        update(app, |s| s.credential_claimed_at = Some(util::now()))?;
    }
    let (s, pending) = app.store.with(|c| {
        let state = load(c)?;
        let pending = pending(c, &state)?;
        Ok((state, pending))
    })?;
    let iso = |t: Option<f64>| t.map(util::iso);
    Ok(json!({
        "enabled": s.enabled, "remote": s.remote, "branch": s.branch, "author_name": s.author_name,
        "author_email": s.author_email, "last_success_at": iso(s.last_success_at),
        "last_attempt_at": iso(s.last_attempt_at), "last_commit": s.last_commit, "last_error": s.last_error,
        "pending_changes": pending, "next_retry_at": iso(s.next_retry_at), "git_available": git_available(app),
        "credential_saved": saved,
        "credential_claimed_at": if saved { iso(s.credential_claimed_at) } else { None },
    }))
}

/// Settings to change; absent ones stay. The console may also send a credential or ask for a link to enter one.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub enabled: Option<bool>,
    pub credential: Option<String>,
    pub claim: bool,
}

fn check_remote(remote: &str) -> Result<()> {
    let https = Url::parse(remote).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path().len() > 1
    });
    // The parser repairs addresses that Git would read in another way, so the text itself has to be plain.
    let plain = remote.strip_prefix("https://").is_some_and(|rest| {
        let authority = rest.split('/').next().unwrap_or_default();
        !authority.is_empty()
            && !authority.contains(['@', '%'])
            && !rest.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
    });
    if remote.is_empty() || SSH_REMOTE.is_match(remote) || (https && plain) {
        return Ok(());
    }
    Err(Error::invalid(
        "remote must be https://<host>/<path> or git@<host>:<path>, without a user name, password or token in it",
    ))
}

fn check_ref(name: &str, what: &str) -> Result<()> {
    let bad_part = |p: &str| p.is_empty() || p.starts_with('.') || p.ends_with('.') || p.ends_with(".lock");
    if REF.is_match(name) && !name.contains("..") && !name.split('/').any(bad_part) {
        return Ok(());
    }
    Err(Error::invalid(format!("{what} is not a valid Git name")))
}

fn check_author(text: &str, what: &str) -> Result<()> {
    let bad = |c: char| c.is_control() || matches!(c, '<' | '>');
    if text.is_empty() || text.chars().count() > 200 || text.contains(bad) {
        return Err(Error::invalid(format!("{what} must have 1 to 200 characters without '<' or '>'")));
    }
    Ok(())
}

pub fn configure(app: &SharedApp, who: &Caller, a: Settings) -> Result<Value> {
    access::require_owner(who)?;
    let trim = |v: Option<String>| v.map(|s| s.trim().to_string());
    let (remote, branch) = (trim(a.remote), trim(a.branch));
    let (name, email) = (trim(a.author_name), trim(a.author_email));
    remote.as_deref().map_or(Ok(()), check_remote)?;
    branch.as_deref().map_or(Ok(()), |b| check_ref(b, "branch"))?;
    name.as_deref().map_or(Ok(()), |n| check_author(n, "author_name"))?;
    email.as_deref().map_or(Ok(()), |e| check_author(e, "author_email"))?;
    let now = app.store.with(load)?;
    let new_remote = remote.unwrap_or_else(|| now.remote.clone());
    if a.enabled == Some(true) && new_remote.is_empty() {
        return Err(Error::invalid("set a remote before you switch the backup on"));
    }
    if let Some(secret) = a.credential.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        claims::store_secret(app, CREDENTIAL, secret)?;
        claimed(app)?;
    }
    let state = update(app, |s| {
        let new_branch = branch.unwrap_or_else(|| s.branch.clone());
        if s.remote != new_remote || s.branch != new_branch {
            // Nothing is known about the new place yet, so all of memory counts as pending.
            (s.base, s.last_commit, s.rev) = (None, None, 0);
        }
        s.enabled = a.enabled.unwrap_or(s.enabled) && !new_remote.is_empty();
        s.remote = new_remote;
        s.branch = new_branch;
        s.author_name = name.unwrap_or_else(|| s.author_name.clone());
        s.author_email = email.unwrap_or_else(|| s.author_email.clone());
        (s.failures, s.next_retry_at, s.last_error) = (0, None, None);
    })?;
    notices::clear(app, NOTICE);
    super::write::done(app, who, "memory_backup_configure", state.remote.clone());
    let mut out = status(app, who)?;
    if a.claim {
        add_link(app, &state.remote, &mut out);
    }
    Ok(out)
}

/// The settings are saved at this point, so a missing link is reported in the result and not as a failure.
fn add_link(app: &SharedApp, remote: &str, out: &mut Value) {
    (out["link"], out["link_expires_at"]) = (Value::Null, Value::Null);
    if remote.is_empty() {
        return;
    }
    let (kind, label) =
        if remote.starts_with("git@") { (Kind::Pem, "SSH private key") } else { (Kind::Token, "Git access token") };
    let field = Field { name: CREDENTIAL.into(), label: label.into(), kind };
    let then = Then { owner: "memory".into(), data: json!({}) };
    match claims::create_link(app, "Memory backup", vec![field], then) {
        Ok((link, expires)) => {
            out["link"] = link.into();
            out["link_expires_at"] = util::iso(expires).into();
        }
        Err(e) => out["link_error"] = e.message.into(),
    }
}

/// Notes that the owner entered a credential, and tries again at once when a backup is waiting.
pub fn claimed(app: &SharedApp) -> Result<()> {
    update(app, |s| {
        s.credential_claimed_at = Some(util::now());
        (s.failures, s.next_retry_at) = (0, None);
    })?;
    app.bus.emit(crate::bus::Event::Changed { topic: "memory" });
    Ok(())
}

fn configured(app: &SharedApp) -> Result<State> {
    let state = app.store.with(load)?;
    if state.remote.is_empty() {
        return Err(Error::invalid("no Git remote is set; call memory_backup_configure(remote=...) first"));
    }
    if !git_available(app) {
        return Err(Error::invalid("the git program is not installed on this machine"));
    }
    Ok(state)
}

pub async fn now(app: &SharedApp, who: &Caller) -> Result<Value> {
    access::require_owner(who)?;
    configured(app)?;
    run(app, "memory_backup_now", who).await?;
    status(app, who)
}

/// One backup attempt, with its result kept for the status and the next retry.
async fn run(app: &SharedApp, action: &str, who: &Caller) -> Result<()> {
    let _turn = app.memory.git.lock().await;
    let state = configured(app)?;
    let entry = audit::Entry::by(who, "memory", action).target(state.remote.clone());
    let error = match push(app, &state).await {
        Ok(()) => {
            notices::clear(app, NOTICE);
            audit::record(app, entry);
            return Ok(());
        }
        Err(e) => e,
    };
    let text = if error.status == 500 {
        tracing::error!("memory backup: {error}");
        "The backup could not be written on this machine. The server log has the details.".to_string()
    } else {
        error.message
    };
    let now = util::now();
    update(app, |s| {
        s.last_attempt_at = Some(now);
        s.last_error = Some(text.clone());
        s.next_retry_at = s.enabled.then(|| now + RETRY_SECONDS[s.failures.min(RETRY_SECONDS.len() - 1)]);
        s.failures += 1;
    })?;
    notices::raise(app, NOTICE, &format!("The memory backup failed. {text}"), json!({}));
    let failed = audit::Entry { action: "memory_backup_failed".into(), ..entry };
    audit::record(app, failed.outcome("failed", text.clone()));
    Err(failure(text))
}

fn failure(text: impl Into<String>) -> Error {
    Error::new(502, "memory_backup_failed", text)
}

fn changed() -> Error {
    failure(
        "The remote branch changed outside crabwire. Call memory_backup_restore to take in what is there, or choose another \
         branch.",
    )
}

async fn push(app: &SharedApp, state: &State) -> Result<()> {
    let git = Git::new(app, state)?;
    let head = git.remote_head(state).await?;
    if state.base.is_some() && head.is_some() && head != state.base {
        return Err(changed());
    }
    let (dir, source) = (git.dir.clone(), app.clone());
    if let Some(head) = &head {
        git.fetch(state).await?;
        git.run(&["symbolic-ref", "HEAD", WORK_BRANCH]).await?;
        git.run(&["reset", "-q", "--hard", head]).await?;
    } else {
        git.start_over().await?;
    }
    let rev = tokio::task::spawn_blocking(move || write_work_tree(&source, &dir))
        .await
        .map_err(|e| Error::internal(format!("backup writer: {e}")))??;
    // Forced, because a .gitignore in the remote must not hide entries.
    git.run(&["add", "-A", "-f", "."]).await?;
    if !git.run(&["status", "--porcelain"]).await?.is_empty() || head.is_none() {
        git.run(&["commit", "-q", "--no-verify", "--allow-empty", "-m", "Memory backup"]).await?;
    }
    let commit = git.line(&["rev-parse", "HEAD"]).await?;
    if head.as_ref() != Some(&commit) {
        let target = format!("HEAD:refs/heads/{}", state.branch);
        git.run(&["push", "-q", "--", &state.remote, &target]).await?;
    }
    let now = util::now();
    update(app, |s| {
        // Unless the owner chose another place meanwhile.
        if s.remote == state.remote && s.branch == state.branch {
            (s.base, s.last_commit, s.rev) = (Some(commit.clone()), Some(commit), rev);
            (s.last_success_at, s.last_attempt_at) = (Some(now), Some(now));
            (s.last_error, s.next_retry_at, s.failures) = (None, None, 0);
        }
    })?;
    Ok(())
}

/// Fills the work tree and returns the newest revision in it. Files of others next to ours stay.
fn write_work_tree(app: &SharedApp, dir: &Path) -> Result<i64> {
    let snapshot = archive::snapshot(app)?;
    let (rev, at) = (snapshot.rev, snapshot.at);
    for name in MANAGED.iter().chain(&[MANIFEST, "INDEX.md"]) {
        let path = dir.join(name);
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => fs::remove_dir_all(path)?,
            Ok(_) => fs::remove_file(path)?,
            Err(_) => {}
        }
    }
    // Dated by the last change, so that a backup without changes makes no commit.
    mirror::write_tree(dir, &archive::files(app, snapshot, at))?;
    Ok(rev)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RestoreArgs {
    #[serde(rename = "ref")]
    pub ref_: Option<String>,
    pub trust_owner: bool,
    pub overwrite: bool,
}

/// Imports the manifest of the branch, or of an older commit, branch or tag in the remote.
pub async fn restore(app: &SharedApp, who: &Caller, a: RestoreArgs) -> Result<Value> {
    access::require_owner(who)?;
    a.ref_.as_deref().map_or(Ok(()), |r| check_ref(r, "ref"))?;
    let _turn = app.memory.git.lock().await;
    let state = configured(app)?;
    let git = Git::new(app, &state)?;
    let head = git.remote_head(&state).await?;
    let commit = match &a.ref_ {
        None => head.clone().ok_or_else(|| failure(format!("The remote has no branch '{}' yet.", state.branch)))?,
        Some(name) => {
            if head.is_some() {
                git.fetch(&state).await?;
            }
            git.find(&state, name).await?
        }
    };
    if a.ref_.is_none() {
        git.fetch(&state).await?;
    }
    let manifest = git
        .run(&["cat-file", "blob", &format!("{commit}:{MANIFEST}")])
        .await
        .map_err(|_| failure("That commit has no memory backup in it."))?;
    let (source, caller) = (app.clone(), who.clone());
    let options = ImportOptions { trust_owner: a.trust_owner, overwrite: a.overwrite };
    let import = move || archive::import(&source, &caller, &manifest, &options, "memory_backup_restore");
    let out = tokio::task::spawn_blocking(import).await.map_err(|e| Error::internal(format!("restore: {e}")))??;
    // The owner has now seen what the branch holds, so the next backup may build on it.
    update(app, |s| s.base = head)?;
    Ok(out)
}

/// Runs `git` in the private work tree with a private configuration.
struct Git {
    dir: PathBuf,
    env: Vec<(String, String)>,
    key_file: Option<PathBuf>,
}

impl Drop for Git {
    fn drop(&mut self) {
        if let Some(path) = &self.key_file {
            let _ = fs::remove_file(path);
        }
    }
}

fn env(name: &str, value: impl Into<String>) -> (String, String) {
    (name.into(), value.into())
}

impl Git {
    fn new(app: &SharedApp, state: &State) -> Result<Self> {
        let home = app.cfg.data_dir().join("memory-git");
        let dir = home.join("tree");
        fs::create_dir_all(&dir)?;
        util::restrict_dir(&home)?;
        let home = fs::canonicalize(home)?;
        let dir = home.join("tree");
        remove_locks(&dir.join(".git"))?;
        let mut vars = vec![
            env("PATH", search_path(app)),
            env("HOME", home.to_string_lossy()),
            env("LC_ALL", "C"),
            env("GIT_DIR", dir.join(".git").to_string_lossy()),
            env("GIT_WORK_TREE", dir.to_string_lossy()),
            env("GIT_CONFIG_NOSYSTEM", "1"),
            env("GIT_CONFIG_GLOBAL", "/dev/null"),
            env("GIT_TERMINAL_PROMPT", "0"),
            env("GIT_ALLOW_PROTOCOL", if state.remote.starts_with("git@") { "ssh" } else { PROTOCOLS }),
            env("GIT_AUTHOR_NAME", &state.author_name),
            env("GIT_AUTHOR_EMAIL", &state.author_email),
            env("GIT_COMMITTER_NAME", &state.author_name),
            env("GIT_COMMITTER_EMAIL", &state.author_email),
        ];
        for name in ["https_proxy", "HTTPS_PROXY", "no_proxy", "NO_PROXY", "SSL_CERT_FILE", "GIT_SSL_CAINFO"] {
            vars.extend(app.cfg.env(name).map(|value| env(name, value)));
        }
        let mut config = vec![
            env("core.hooksPath", "/dev/null"),
            env("core.autocrlf", "false"),
            env("core.symlinks", "false"),
            env("core.fsmonitor", "false"),
            env("commit.gpgSign", "false"),
            env("gc.auto", "0"),
            env("http.followRedirects", "false"),
            env("submodule.recurse", "false"),
        ];
        let mut key_file = None;
        let secret = credential(app);
        if state.remote.starts_with("git@") {
            let (ssh, file) = ssh_command(&home, secret.as_deref())?;
            vars.push(env("GIT_SSH_COMMAND", ssh));
            key_file = file;
        } else if let (Some(secret), Ok(url)) = (secret, Url::parse(&state.remote)) {
            // In the environment and not among the arguments, which other users of the machine can list.
            let login = if secret.contains(':') { secret } else { format!("x-access-token:{secret}") };
            let place = format!("http.{}/.extraHeader", url.origin().ascii_serialization());
            config.push((place, format!("Authorization: Basic {}", util::b64(login))));
        }
        vars.push(env("GIT_CONFIG_COUNT", config.len().to_string()));
        for (i, (name, value)) in config.into_iter().enumerate() {
            vars.push((format!("GIT_CONFIG_KEY_{i}"), name));
            vars.push((format!("GIT_CONFIG_VALUE_{i}"), value));
        }
        Ok(Self { dir, env: vars, key_file })
    }

    async fn output(&self, args: &[&str]) -> Result<std::process::Output> {
        if !self.dir.join(".git").exists() && args != ["init", "-q"] {
            Box::pin(self.run(&["init", "-q"])).await?;
        }
        let mut command = Command::new("git");
        command.args(args).current_dir(&self.dir).env_clear().envs(self.env.iter().map(|(k, v)| (k, v)));
        command.stdin(Stdio::null()).kill_on_drop(true);
        tokio::time::timeout(COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| failure("Git got no answer in 30 seconds. Check the connection to the remote."))?
            .map_err(|e| Error::internal(format!("git: {e}")))
    }

    /// Standard output of a command that must succeed. Git's own message can hold addresses, so it is only classified.
    async fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.output(args).await?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        tracing::debug!(command = args[0], "git exited with {}", out.status);
        Err(explain(args[0], &stderr))
    }

    async fn line(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run(args).await?).trim().to_string())
    }

    async fn remote_head(&self, state: &State) -> Result<Option<String>> {
        let branch = format!("refs/heads/{}", state.branch);
        let out = self.line(&["ls-remote", "--heads", "--", &state.remote, &branch]).await?;
        Ok(out.lines().find_map(|l| l.strip_suffix(&format!("\t{branch}")).map(str::to_string)))
    }

    async fn fetch(&self, state: &State) -> Result<()> {
        let from = format!("+refs/heads/{}:refs/crabwire/remote", state.branch);
        self.run(&["fetch", "-q", "--no-tags", "--", &state.remote, &from]).await?;
        Ok(())
    }

    /// The commit a name stands for: in the fetched history, else as a branch or tag of the remote.
    async fn find(&self, state: &State, name: &str) -> Result<String> {
        let unknown = || failure(format!("The remote has no commit, branch or tag '{name}'."));
        if name.len() >= 7 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            let commit = format!("{name}^{{commit}}");
            if let Ok(found) = self.line(&["rev-parse", "-q", "--verify", "--end-of-options", &commit]).await {
                return Ok(found);
            }
        }
        let from = format!("+{name}:refs/crabwire/ref");
        self.run(&["fetch", "-q", "--no-tags", "--", &state.remote, &from]).await.map_err(|_| unknown())?;
        self.line(&["rev-parse", "-q", "--verify", "refs/crabwire/ref^{commit}"]).await.map_err(|_| unknown())
    }

    /// An empty repository, for a remote without the branch.
    async fn start_over(&self) -> Result<()> {
        fs::remove_dir_all(&self.dir)?;
        fs::create_dir_all(&self.dir)?;
        self.run(&["init", "-q"]).await?;
        self.run(&["symbolic-ref", "HEAD", WORK_BRANCH]).await?;
        Ok(())
    }
}

/// Removes the locks of a git that was killed. Only one backup runs at a time, so none of them is in use.
fn remove_locks(git: &Path) -> Result<()> {
    let mut folders = vec![git.to_path_buf(), git.join("refs")];
    while let Some(folder) = folders.pop() {
        let items = match fs::read_dir(&folder) {
            Ok(items) => items,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for item in items {
            let item = item?;
            if item.file_type()?.is_dir() {
                if folder != git {
                    folders.push(item.path());
                }
            } else if item.path().extension().is_some_and(|e| e == "lock") {
                fs::remove_file(item.path())?;
            }
        }
    }
    Ok(())
}

/// `ssh` with the saved key only. The key file lives as long as the [`Git`] value.
fn ssh_command(home: &Path, key: Option<&str>) -> Result<(String, Option<PathBuf>)> {
    let quoted = |path: &Path| {
        let text = path.to_string_lossy();
        shlex::try_quote(&text).map(|q| q.into_owned()).map_err(|_| Error::internal("unusable data directory name"))
    };
    let mut command = format!(
        "ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={}",
        quoted(&home.join("known_hosts"))?
    );
    let Some(key) = key else { return Ok((command, None)) };
    let path = home.join(format!("key-{}", util::token(9)));
    let mut file = util::private_file().write(true).create_new(true).open(&path)?;
    writeln!(file, "{}", key.trim())?;
    command.push_str(&format!(" -o IdentitiesOnly=yes -i {}", quoted(&path)?));
    Ok((command, Some(path)))
}

/// One readable sentence for what went wrong.
fn explain(command: &str, stderr: &str) -> Error {
    let text = stderr.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has(&["non-fast-forward", "fetch first", "[rejected]", "stale info"]) {
        return changed();
    }
    if has(&[
        "authentication failed",
        "could not read username",
        "could not read password",
        "permission denied",
        "invalid credentials",
        "write access",
        "error: 401",
        "error: 403",
    ]) {
        return failure("The remote refused the credential. Save a new one that may write to the repository.");
    }
    if has(&[
        "repository not found",
        "error: 404",
        "does not appear to be a git repository",
        "does not exist",
        "not found",
    ]) {
        return failure("The remote repository was not found. Check the address and that the credential may see it.");
    }
    if has(&[
        "could not resolve",
        "unable to access",
        "failed to connect",
        "connection",
        "timed out",
        "could not read from remote",
        "host key verification",
    ]) {
        return failure("The remote could not be reached. Check the address and the connection.");
    }
    Error::internal(format!("git {command} failed"))
}

/// Backs up some time after a change while the backup is on.
pub struct Backup;

impl Job for Backup {
    fn delays(&self, app: &SharedApp) -> (Duration, Duration) {
        let seconds = |path: &str, default| Duration::from_secs_f64(app.cfg.f64(path, default).clamp(0.0, 86_400.0));
        (seconds("memory.backup.debounce_s", 30.0), seconds("memory.backup.max_delay_s", 300.0))
    }

    async fn run(&self, app: SharedApp) -> Option<Duration> {
        let wait = |at: f64| Duration::from_secs_f64((at - util::now()).clamp(1.0, 3600.0));
        let state = app.store.with(load).ok()?;
        let pending = app.store.with(|c| pending(c, &state)).unwrap_or(0);
        if !state.enabled || pending == 0 {
            return None;
        }
        if let Some(at) = state.next_retry_at.filter(|at| *at > util::now()) {
            return Some(wait(at));
        }
        if run(&app, "memory_backup_now", &Caller::system("memory")).await.is_ok() {
            return None;
        }
        app.store.with(load).ok()?.next_retry_at.map(wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_and_refs() {
        for good in
            ["", "https://git.example.com/me/memory.git", "https://git.example.com:8443/x", "git@example.com:me/x"]
        {
            assert!(check_remote(good).is_ok(), "{good}");
        }
        for bad in [
            "http://example.com/x",
            "https://token@example.com/x",
            "https://a:b@example.com/x",
            "https://example.com/x?token=1",
            "https://example.com",
            "ssh://example.com/x",
            "file:///tmp/x",
            "/tmp/x",
            "git@-oProxyCommand=x:y",
            "git@example.com:-x",
            "git@example.com:x y",
            "ext::sh -c id",
            "https:git.example.com/me/memory",
            "https:/git.example.com/x",
            "https:///git.example.com/x",
            "https://good.example\\@evil.example/x",
            "https://@example.com/x",
            "https://ex%61mple.com/x",
        ] {
            assert!(check_remote(bad).is_err(), "{bad}");
        }
        assert!(check_ref("feature/x", "ref").is_ok());
        for bad in ["", "-x", "a..b", "a//b", "a/", "x.lock", "a b", "a~1", "a:b"] {
            assert!(check_ref(bad, "ref").is_err(), "{bad}");
        }
    }

    #[test]
    fn git_messages_become_sentences() {
        let secret = "fatal: unable to access 'https://git.example.com/x/': Could not resolve host: git.example.com";
        let text = explain("push", secret).message;
        assert!(text.contains("could not be reached") && !text.contains("example.com"));
        assert!(explain("push", "remote: Permission denied\nerror: 403").message.contains("credential"));
        assert!(explain("push", " ! [rejected] HEAD -> main (fetch first)").message.contains("changed"));
        assert!(explain("ls-remote", "remote: Repository not found.").message.contains("not found"));
    }
}
