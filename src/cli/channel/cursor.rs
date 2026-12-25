//! Position in the inbox stream, kept across restarts (section B6).

use super::log;
use crate::{
    companion::state::{ensure_private_dir, write_atomic},
    util,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// `0`, or up to 19 digits without a leading zero, within 64 bits.
pub fn parse(text: &str) -> Option<i64> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (digits && (text == "0" || !text.starts_with('0'))).then(|| text.parse().ok()).flatten()
}

/// A cursor in JSON: number or string.
pub fn from_json(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => parse(text),
        Value::Number(number) => number.as_i64().filter(|n| *n >= 0),
        _ => None,
    }
}

/// Identifies a mailbox of a server in file names and event ids.
pub fn mailbox_hash(url: &str, agent: &str) -> String {
    util::sha256_hex(json!([url, agent]).to_string())
}

pub struct Cursor {
    dir: PathBuf,
    file: PathBuf,
    position: Option<i64>,
    warned: bool,
    /// The saved position was unusable: start at the head and leave older items alone.
    pub lost: bool,
}

impl Cursor {
    pub fn open(dir: &Path, hash: &str) -> Self {
        let file = dir.join(format!("cursor-{hash}"));
        migrate(dir, &file);
        let mut cursor = Self { dir: dir.into(), file, position: None, warned: false, lost: false };
        cursor.refresh();
        cursor
    }

    pub fn position(&self) -> Option<i64> {
        self.position
    }

    /// Takes over a larger position that another process saved. Returns `false` when the file was corrupt.
    pub fn refresh(&mut self) -> bool {
        let Ok(text) = fs::read(&self.file).map(|b| String::from_utf8_lossy(&b).into_owned()) else { return true };
        if let Some(saved) = parse(text.strip_suffix('\n').unwrap_or(&text)) {
            self.position = self.position.max(Some(saved));
            return true;
        }
        let aside = format!("{}.corrupt-{}", self.file.display(), uuid());
        let _ = fs::rename(&self.file, aside);
        log("The saved position was damaged and has been set aside.");
        self.lost = self.position.is_none();
        false
    }

    /// Moves forward. A position that cannot be saved is still kept in memory.
    pub fn advance(&mut self, to: i64) {
        self.position = self.position.max(Some(to));
        self.lost = false;
        let text = format!("{}\n", self.position.unwrap_or(to));
        let name = self.file.file_name().unwrap_or_default().to_string_lossy();
        let saved = ensure_private_dir(&self.dir).and_then(|()| write_atomic(&self.dir, &name, text.as_bytes()));
        if saved.is_err() && !std::mem::replace(&mut self.warned, true) {
            log("The position cannot be saved; after a restart, messages may be missed or repeated.");
        }
    }
}

/// Older versions had one file for every server, and an older plugin name had its own data folder.
fn migrate(dir: &Path, file: &Path) {
    let has_cursor = fs::read_dir(dir)
        .is_ok_and(|entries| entries.flatten().any(|e| e.file_name().to_string_lossy().starts_with("cursor-")));
    if has_cursor {
        return;
    }
    let renamed = dir
        .file_name()
        .is_some_and(|n| n == "crabwire-crabwire")
        .then(|| dir.with_file_name("switchboard-switchboard"));
    for old in [Some(dir.to_path_buf()), renamed].into_iter().flatten().map(|d| d.join("cursor")) {
        let Some(position) = fs::read_to_string(&old).ok().and_then(|text| parse(text.trim())) else { continue };
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let saved = ensure_private_dir(dir).and_then(|()| write_atomic(dir, &name, format!("{position}\n").as_bytes()));
        if saved.is_ok() {
            match fs::rename(&old, old.with_extension("migrated")) {
                Err(e) if e.kind() != ErrorKind::NotFound => log("The old position file could not be renamed."),
                _ => {}
            }
        }
        return;
    }
}

fn uuid() -> String {
    let mut bytes = util::random_bytes::<16>();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = hex::encode(bytes);
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_are_64_bit_decimals() {
        assert_eq!(parse("0"), Some(0));
        assert_eq!(parse("9223372036854775807"), Some(i64::MAX));
        assert!(parse("9007199254740993") > parse("9007199254740992"));
        for bad in ["", "007", "-1", "+1", "1.0", " 1", "9223372036854775808", "10000000000000000000"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        assert_eq!((from_json(&json!(42)), from_json(&json!("42"))), (Some(42), Some(42)));
        assert_eq!((from_json(&json!(-1)), from_json(&json!(1.5)), from_json(&Value::Null)), (None, None, None));
    }

    #[test]
    fn positions_survive_and_only_grow() {
        let dir = tempfile::tempdir().unwrap();
        let hash = mailbox_hash("https://crabwire.example.com", "claude-code");
        assert_eq!(hash, util::sha256_hex(r#"["https://crabwire.example.com","claude-code"]"#));
        let mut cursor = Cursor::open(dir.path(), &hash);
        assert_eq!(cursor.position(), None);
        cursor.advance(5);
        assert_eq!(fs::read_to_string(dir.path().join(format!("cursor-{hash}"))).unwrap(), "5\n");
        let mut other = Cursor::open(dir.path(), &hash);
        other.advance(9);
        assert!(cursor.refresh());
        assert_eq!(cursor.position(), Some(9));
        cursor.advance(7);
        assert_eq!(Cursor::open(dir.path(), &hash).position(), Some(9));
        assert_eq!(Cursor::open(dir.path(), &mailbox_hash("https://other", "claude-code")).position(), None);
    }

    #[test]
    fn a_damaged_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cursor-h"), "12x\n").unwrap();
        let mut cursor = Cursor::open(dir.path(), "h");
        assert!(cursor.lost && cursor.position().is_none());
        let names: Vec<_> =
            fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        assert!(names.len() == 1 && names[0].starts_with("cursor-h.corrupt-"), "{names:?}");
        cursor.advance(3);
        fs::write(dir.path().join("cursor-h"), "").unwrap();
        assert!(!cursor.refresh());
        assert!(!cursor.lost && cursor.position() == Some(3), "the position in memory is still good");
    }

    #[test]
    fn older_files_are_taken_over_once() {
        let root = tempfile::tempdir().unwrap();
        let (dir, old) = (root.path().join("crabwire-crabwire"), root.path().join("switchboard-switchboard"));
        fs::create_dir(&old).unwrap();
        fs::write(old.join("cursor"), "17\n").unwrap();
        assert_eq!(Cursor::open(&dir, "h").position(), Some(17));
        assert!(old.join("cursor.migrated").exists() && !old.join("cursor").exists());
        fs::write(dir.join("cursor"), "99\n").unwrap();
        assert_eq!(Cursor::open(&dir, "h2").position(), None, "newer files exist, so the old one is ignored");
    }
}
