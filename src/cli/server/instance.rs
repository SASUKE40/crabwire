//! Files of an instance: `config/crabwire.yaml`, `.env`, `data/` and the owner key of hosted deployments.

use super::DEFAULT_PORT;
use crate::{
    Error, Result,
    config::{self, env},
    util,
};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

pub struct Files {
    pub config: PathBuf,
    pub env: PathBuf,
    data: PathBuf,
}

impl Files {
    pub fn new(root: &Path) -> Self {
        Self { config: root.join("config/crabwire.yaml"), env: root.join(".env"), data: root.join("data") }
    }

    /// The first file that `init` would replace. A dangling link counts.
    pub fn existing(&self) -> Option<&Path> {
        [&self.config, &self.env].into_iter().find(|p| p.symlink_metadata().is_ok()).map(PathBuf::as_path)
    }

    /// Writes all files from scratch, with a new owner key.
    pub fn create(&self, public_url: Option<&str>, port: u16) -> Result<()> {
        fs::create_dir_all(&self.data)?;
        util::restrict_dir(&self.data)?;
        self.write_config(public_url)?;
        write_atomic(&self.env, new_lines("", port, None)?.as_bytes(), util::private_file())
    }

    /// First `up`: adds what is missing. Lines of an existing `.env` stay, and so does an owner key from `key`.
    pub fn complete(&self, public_url: Option<&str>, port: u16, key: Option<&str>) -> Result<()> {
        if let Some(root) = self.env.parent() {
            fs::create_dir_all(root)?;
        }
        let mut text = match fs::read_to_string(&self.env) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(config::error(format!("Cannot read {}: {}.", self.env.display(), e.kind()))),
        };
        let added = new_lines(&text, port, key)?;
        if !added.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            write_atomic(&self.env, (text + &added).as_bytes(), util::private_file())?;
        }
        self.write_config(public_url)
    }

    fn write_config(&self, public_url: Option<&str>) -> Result<()> {
        let mut text = "# Settings of this crabwire instance. Restart after a change.\nversion: 2\n".to_string();
        if let Some(url) = public_url {
            // A JSON string is a valid YAML scalar whatever it holds.
            text += &format!("public_url: {}\n", serde_json::Value::from(url));
        }
        if let Some(parent) = self.config.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&self.config, text.as_bytes(), OpenOptions::new())
    }
}

/// `.env` lines that `text` lacks.
fn new_lines(text: &str, port: u16, key: Option<&str>) -> Result<String> {
    let present = env::parse(text)?;
    let missing = |name: &str| env::get(&present, name).is_none();
    let mut out = String::new();
    if missing("CRABWIRE_KEY_OWNER") && missing("SWITCHBOARD_KEY_OWNER") {
        let key = key.map_or_else(new_key, str::to_string);
        out += &env::line("CRABWIRE_KEY_OWNER", key.trim())?;
    }
    if port != DEFAULT_PORT && ["PORT", "CRABWIRE_PORT", "SWITCHBOARD_PORT"].into_iter().all(missing) {
        out += &env::line("CRABWIRE_PORT", &port.to_string())?;
    }
    Ok(out)
}

fn new_key() -> String {
    hex::encode(util::random_bytes::<32>())
}

/// Owner key of a deployment that sets none: made on the first start, then kept in the data directory.
pub fn hosted_owner_key(data: &Path) -> Result<String> {
    let path = data.join("owner-key");
    match fs::read_to_string(&path) {
        Ok(text) => {
            let key = text.trim();
            let valid = key.len() == 64 && key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            valid.then(|| key.to_string()).ok_or_else(|| {
                config::error(format!(
                    "{} does not hold a valid key. Restore it, or delete it to get a new key.",
                    path.display()
                ))
            })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(data)?;
            util::restrict_dir(data)?;
            let key = new_key();
            write_atomic(&path, format!("{key}\n").as_bytes(), util::private_file())?;
            tracing::info!("Made an owner key: {}", path.display());
            Ok(key)
        }
        Err(e) => Err(config::error(format!("Cannot read {}: {}.", path.display(), e.kind()))),
    }
}

/// Writes a temporary file beside `path` and renames it. A link at `path` is replaced, not followed.
fn write_atomic(path: &Path, bytes: &[u8], mut options: OpenOptions) -> Result<()> {
    let name = path.file_name().ok_or_else(|| Error::internal("a file name is missing"))?.to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}", util::new_id("", 12)));
    let mut write = || -> std::io::Result<()> {
        let mut file = options.write(true).create_new(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&temporary);
        Error::conflict(format!("Cannot write {}: {}.", path.display(), e.kind()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn read(path: &Path) -> env::Env {
        env::parse(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn create_makes_private_files_and_a_new_key_each_time() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path());
        assert!(files.existing().is_none());
        files.create(Some("https://hub.example.com"), 9000).unwrap();
        assert_eq!((mode(&files.config), mode(&files.env), mode(&files.data)), (0o644, 0o600, 0o700));
        let first = read(&files.env);
        assert_eq!((first["CRABWIRE_KEY_OWNER"].len(), first["CRABWIRE_PORT"].as_str()), (64, "9000"));
        assert!(
            fs::read_to_string(&files.config).unwrap().contains("version: 2\npublic_url: \"https://hub.example.com\"")
        );
        assert_eq!(files.existing(), Some(files.config.as_path()));
        files.create(None, DEFAULT_PORT).unwrap();
        let second = read(&files.env);
        assert_ne!(first["CRABWIRE_KEY_OWNER"], second["CRABWIRE_KEY_OWNER"]);
        assert!(!second.contains_key("CRABWIRE_PORT"));
    }

    #[test]
    fn complete_makes_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(&dir.path().join("new/instance"));
        files.complete(None, DEFAULT_PORT, None).unwrap();
        assert!(files.env.is_file() && files.config.is_file());
    }

    #[test]
    fn links_are_replaced_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path());
        let outside = dir.path().join("outside");
        fs::write(&outside, "keep me").unwrap();
        std::os::unix::fs::symlink(&outside, &files.env).unwrap();
        assert_eq!(files.existing(), Some(files.env.as_path()));
        files.create(None, DEFAULT_PORT).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep me");
        assert!(files.env.symlink_metadata().unwrap().is_file());
    }

    #[test]
    fn complete_keeps_existing_lines() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path());
        fs::write(&files.env, "# mine\nDISCORD_BOT_TOKEN='x y'").unwrap();
        let key = "from-the-environment-0123456789";
        files.complete(None, DEFAULT_PORT, Some(key)).unwrap();
        let text = fs::read_to_string(&files.env).unwrap();
        assert_eq!(text, format!("# mine\nDISCORD_BOT_TOKEN='x y'\nCRABWIRE_KEY_OWNER={key}\n"));
        files.complete(None, DEFAULT_PORT, None).unwrap();
        assert_eq!(fs::read_to_string(&files.env).unwrap(), text, "nothing to add");
        assert!(!files.data.exists(), "the server makes the data directory itself");
    }

    #[test]
    fn hosted_key_is_reused_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let key = hosted_owner_key(&data).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(hosted_owner_key(&data).unwrap(), key);
        assert_eq!(mode(&data.join("owner-key")), 0o600);
        fs::write(data.join("owner-key"), "secret-but-wrong").unwrap();
        let e = hosted_owner_key(&data).unwrap_err();
        assert!(e.status == 400 && !e.message.contains("secret-but-wrong"));
    }
}
