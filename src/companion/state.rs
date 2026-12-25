//! Device state on disk (section 3).

use crate::{Error, Result, util};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

pub const FILE: &str = "companion.json";
const LOCK: &str = "companion.lock";
const RUNTIME: &str = "companion.runtime";
const MAX_FILE: u64 = 64 * 1024;
const MAX_RUNTIME: u64 = 4096;

/// One pairing with a server. `Debug` leaves out everything secret.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Pairing {
    pub url: String,
    pub companion_id: String,
    pub device_key: String,
    /// Exactly what the user asked for; ids this build does not know are kept.
    pub enabled_caps: Vec<String>,
    pub drop_dir: String,
    /// Raw `NAME=COMMAND` or `NAME=URL` specs.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "yes")]
    pub memory_sync: bool,
}

fn yes() -> bool {
    true
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("url", &self.url)
            .field("companion_id", &self.companion_id)
            .field("enabled_caps", &self.enabled_caps)
            .finish_non_exhaustive()
    }
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix("cmp_").is_some_and(|h| h.len() == 24 && is_lower_hex(h))
}

pub fn valid_key(key: &str) -> bool {
    key.strip_prefix("cwd_")
        .is_some_and(|k| k.len() == 43 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
}

pub fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Pairing {
    fn valid(&self) -> bool {
        super::client::base_url(&self.url).is_ok_and(|url| url == self.url)
            && valid_id(&self.companion_id)
            && valid_key(&self.device_key)
            && Path::new(&self.drop_dir).is_absolute()
            && self.enabled_caps.iter().any(|c| c == "mcp") != self.mcp_servers.is_empty()
    }
}

/// `$CRABWIRE_COMPANION_HOME`, else the platform's place for it.
pub fn default_dir() -> PathBuf {
    match std::env::var_os("CRABWIRE_COMPANION_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => absolute(&expand_home(&dir.to_string_lossy())),
        None => standard_dir(),
    }
}

/// The directory used when nothing is set.
pub fn standard_dir() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("APPDATA").filter(|v| !v.is_empty()).map(PathBuf::from);
        return base.unwrap_or_else(|| home().join("AppData").join("Roaming")).join("crabwire");
    }
    home().join(".config").join("crabwire")
}

/// `$XDG_CONFIG_HOME` when absolute, else `~/.config`.
pub fn xdg_config() -> PathBuf {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    xdg.unwrap_or_else(|| home().join(".config"))
}

pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with(['/', '\\']) => home().join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

pub fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `None` when this device is not paired. A file that exists but cannot be trusted is an error.
pub fn load(dir: &Path) -> Result<Option<Pairing>> {
    let broken =
        || Error::internal("the saved pairing cannot be used; check companion.json in the companion directory");
    let parent = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(broken()),
    };
    if !parent.is_dir() {
        return Err(broken());
    }
    let Some(bytes) = read_private(&dir.join(FILE), MAX_FILE).map_err(|_| broken())? else { return Ok(None) };
    let pairing: Pairing = serde_json::from_slice(&bytes).map_err(|_| broken())?;
    if pairing.valid() { Ok(Some(pairing)) } else { Err(broken()) }
}

/// Reads a regular, private file of the current user without following links. `None` when it does not exist.
fn read_private(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let refused = || std::io::Error::from(ErrorKind::PermissionDenied);
    let before = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !before.is_file() || !private(&before) {
        return Err(refused());
    }
    let file = no_follow(OpenOptions::new().read(true)).open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || !private(&opened) || !same_file(&before, &opened) {
        return Err(refused());
    }
    read_limited(file, limit).map(Some)
}

fn read_limited(file: File, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![];
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit { Err(ErrorKind::FileTooLarge.into()) } else { Ok(bytes) }
}

/// Saves a new pairing. Never replaces an existing one.
pub fn save(dir: &Path, pairing: &Pairing) -> Result<()> {
    ensure_private_dir(dir)?;
    let temp =
        write_temp(dir, FILE, &serde_json::to_vec(pairing).map_err(|_| Error::internal("cannot save the pairing"))?)?;
    let linked = fs::hard_link(&temp, dir.join(FILE));
    let _ = fs::remove_file(&temp);
    linked.map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => already_paired(),
        _ => Error::internal("cannot save the pairing"),
    })
}

pub fn already_paired() -> Error {
    Error::conflict("this computer is already paired; run `crabwire companion disconnect` first")
}

/// Removes the pairing if the file still holds this one. Returns whether it did.
pub fn clear(dir: &Path, pairing: &Pairing) -> Result<bool> {
    let Some(current) = load(dir)? else { return Ok(false) };
    let same = current.url == pairing.url
        && current.companion_id == pairing.companion_id
        && util::ct_eq(&current.device_key, &pairing.device_key);
    if same {
        fs::remove_file(dir.join(FILE))?;
    }
    Ok(same)
}

/// Creates `dir` with mode 0700, or tightens an existing one that belongs to the user.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
        _ => {}
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || !owned(&meta) {
        return Err(Error::forbidden("the companion directory must be a real folder that belongs to you"));
    }
    if !private(&meta) {
        set_mode(dir, 0o700)?;
    }
    Ok(())
}

/// Writes `bytes` to a new private file next to `name` and returns its path.
fn write_temp(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let temp = dir.join(format!(".{name}.{}.tmp", util::new_id("", 12)));
    let written = create_private(&temp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    Ok(temp)
}

fn create_private(path: &Path) -> std::io::Result<File> {
    private_mode(OpenOptions::new().write(true).create_new(true)).open(path)
}

/// Replaces `dir/name` atomically with a private file.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let temp = write_temp(dir, name, bytes)?;
    fs::rename(&temp, dir.join(name)).map_err(|e| {
        let _ = fs::remove_file(&temp);
        e.into()
    })
}

/// Held for as long as a companion runs; also owns the runtime file.
#[derive(Debug)]
pub struct Running {
    dir: PathBuf,
    id: String,
    lock: File,
}

impl Running {
    pub fn start(dir: &Path, companion_id: &str) -> Result<Self> {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || !owned(&meta) || !private(&meta) {
            return Err(Error::forbidden("the companion directory must be private and belong to you"));
        }
        let mut options = OpenOptions::new();
        let lock = no_follow(private_mode(options.read(true).write(true).create(true).truncate(false)))
            .open(dir.join(LOCK))
            .map_err(|_| Error::forbidden("cannot open the companion lock file"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { dir: dir.into(), id: companion_id.into(), lock }),
            Err(TryLockError::WouldBlock) => Err(already_running()),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Tells `status` how things are. A failed write is ignored.
    pub fn publish(&self, connection: &str, problems: &[String]) {
        let state = json!({"id": self.id, "connection": connection, "problems": problems});
        let _ = write_atomic(&self.dir, RUNTIME, state.to_string().as_bytes());
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join(RUNTIME));
        // A child process that is just starting still shares the open file, so closing it is not enough.
        let _ = self.lock.unlock();
    }
}

pub fn already_running() -> Error {
    Error::conflict("a companion is already running on this computer")
}

/// Whether a companion holds the lock. Never creates the file.
pub fn is_running(dir: &Path) -> bool {
    no_follow(OpenOptions::new().read(true))
        .open(dir.join(LOCK))
        .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

/// `(connection, problem keys)` as the running companion last published them.
pub fn runtime(dir: &Path, companion_id: &str) -> (String, Vec<String>) {
    let read = || -> Option<(String, Vec<String>)> {
        let state: Value = serde_json::from_slice(&read_private(&dir.join(RUNTIME), MAX_RUNTIME).ok()??).ok()?;
        let connection = state["connection"].as_str()?;
        if state["id"] != companion_id || !["Connecting", "Connected", "Reconnecting"].contains(&connection) {
            return None;
        }
        let problems = state["problems"].as_array()?.iter().filter_map(|p| Some(p.as_str()?.to_string())).collect();
        Some((connection.to_string(), problems))
    };
    read().unwrap_or_else(|| ("Starting".into(), vec![]))
}

#[cfg(unix)]
mod os {
    use super::*;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    pub fn uid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }
    pub fn owned(meta: &Metadata) -> bool {
        meta.uid() == uid()
    }
    pub fn private(meta: &Metadata) -> bool {
        owned(meta) && meta.mode() & 0o077 == 0
    }
    pub fn same_file(a: &Metadata, b: &Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
    }
    pub fn private_mode(options: &mut OpenOptions) -> &mut OpenOptions {
        options.mode(0o600)
    }
    pub fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
}

#[cfg(not(unix))]
mod os {
    use super::*;

    pub fn owned(_: &Metadata) -> bool {
        true
    }
    /// Access is governed by the profile folder's ACL.
    pub fn private(_: &Metadata) -> bool {
        true
    }
    pub fn same_file(a: &Metadata, b: &Metadata) -> bool {
        a.len() == b.len() && a.created().ok() == b.created().ok()
    }
    #[cfg(windows)]
    pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        std::os::windows::fs::OpenOptionsExt::custom_flags(options, FILE_FLAG_OPEN_REPARSE_POINT)
    }
    #[cfg(not(windows))]
    pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
        options
    }
    pub fn private_mode(options: &mut OpenOptions) -> &mut OpenOptions {
        options
    }
    pub fn set_mode(_: &Path, _: u32) -> std::io::Result<()> {
        Ok(())
    }
}
pub use os::*;

#[cfg(test)]
pub(crate) fn sample(url: &str) -> Pairing {
    Pairing {
        url: url.into(),
        companion_id: format!("cmp_{}", "0a".repeat(12)),
        device_key: format!("cwd_{}", "k".repeat(43)),
        enabled_caps: vec!["notify".into(), "future-cap".into(), "muse".into()],
        drop_dir: "/tmp/drop".into(),
        mcp_servers: vec![],
        name: None,
        memory_sync: true,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn setup() -> (tempfile::TempDir, PathBuf, Pairing) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("crabwire");
        let pairing = sample("https://crabwire.example.com");
        save(&dir, &pairing).unwrap();
        (root, dir, pairing)
    }

    #[test]
    fn round_trip_is_private_and_never_overwritten() {
        let (_root, dir, pairing) = setup();
        assert_eq!(load(&dir).unwrap().unwrap(), pairing);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(dir.join(FILE)).unwrap().mode() & 0o777, 0o600);
        assert!(save(&dir, &pairing).unwrap_err().message.contains("disconnect"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        assert!(!format!("{pairing:?}").contains("cwd_"));
    }

    #[test]
    fn untrusted_files_are_errors_not_unpaired() {
        let (root, dir, pairing) = setup();
        let file = dir.join(FILE);
        assert!(load(&root.path().join("missing")).unwrap().is_none());

        let link = root.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(load(&link).is_err());

        set_mode(&file, 0o644).unwrap();
        assert!(load(&dir).is_err());
        set_mode(&file, 0o600).unwrap();

        let mut padded = serde_json::to_vec(&pairing).unwrap();
        padded.resize(MAX_FILE as usize, b' ');
        fs::write(&file, &padded).unwrap();
        assert!(load(&dir).is_ok());
        padded.push(b' ');
        fs::write(&file, &padded).unwrap();
        assert!(load(&dir).is_err());

        let real = root.path().join("real.json");
        fs::write(&file, serde_json::to_vec(&pairing).unwrap()).unwrap();
        fs::rename(&file, &real).unwrap();
        symlink(&real, &file).unwrap();
        assert!(load(&dir).is_err());
    }

    #[test]
    fn mcp_needs_servers_and_the_reverse() {
        let (_root, dir, mut pairing) = setup();
        pairing.enabled_caps.push("mcp".into());
        fs::write(dir.join(FILE), serde_json::to_vec(&pairing).unwrap()).unwrap();
        assert!(load(&dir).is_err());
        pairing.mcp_servers = vec!["notes=notes-mcp".into()];
        fs::write(dir.join(FILE), serde_json::to_vec(&pairing).unwrap()).unwrap();
        assert!(load(&dir).is_ok());
    }

    #[test]
    fn clear_leaves_another_pairing_alone() {
        let (_root, dir, mut pairing) = setup();
        let mut other = pairing.clone();
        other.device_key = format!("cwd_{}", "z".repeat(43));
        assert!(!clear(&dir, &other).unwrap());
        assert!(dir.join(FILE).exists());
        pairing.name = Some("renamed".into());
        assert!(clear(&dir, &pairing).unwrap());
        assert!(load(&dir).unwrap().is_none());
    }

    #[test]
    fn one_runner_and_its_status() {
        let (_root, dir, pairing) = setup();
        assert!(!is_running(&dir));
        assert!(!dir.join(LOCK).exists(), "a status check creates nothing");
        let running = Running::start(&dir, &pairing.companion_id).unwrap();
        assert_eq!(Running::start(&dir, &pairing.companion_id).unwrap_err().message, already_running().message);
        assert!(is_running(&dir));
        assert_eq!(runtime(&dir, &pairing.companion_id).0, "Starting");
        running.publish("Connected", &["result_post".into()]);
        assert_eq!(runtime(&dir, &pairing.companion_id), ("Connected".into(), vec!["result_post".into()]));
        assert_eq!(runtime(&dir, "cmp_other").0, "Starting");
        drop(running);
        assert!(!is_running(&dir) && !dir.join(RUNTIME).exists());
        set_mode(&dir, 0o755).unwrap();
        assert!(Running::start(&dir, &pairing.companion_id).is_err());
    }
}
