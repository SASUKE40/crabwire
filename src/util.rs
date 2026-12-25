//! Time, identifiers, hashing and signing helpers shared by every module.

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use rand::{RngCore, distr::Alphanumeric, distr::SampleString};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Unix time in seconds, with fractions. Every timestamp column in the database uses this.
pub fn now() -> f64 {
    Utc::now().timestamp_micros() as f64 / 1e6
}

/// RFC 3339 in UTC, whole seconds, `+00:00` offset: the form every JSON answer uses.
pub fn iso(ts: f64) -> String {
    DateTime::<Utc>::from_timestamp_micros((ts * 1e6) as i64)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Parses an ISO date or date-time to Unix seconds.
pub fn parse_iso(text: &str) -> Option<f64> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.timestamp_micros() as f64 / 1e6);
    }
    if let Ok(t) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S") {
        return Some(t.and_utc().timestamp() as f64);
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp() as f64)
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rand::rng().fill_bytes(&mut out);
    out
}

/// URL-safe secret with `bytes` bytes of entropy.
pub fn token(bytes: usize) -> String {
    let mut out = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut out);
    URL_SAFE_NO_PAD.encode(out)
}

/// Public identifier: `prefix` followed by `len` alphanumeric characters.
pub fn new_id(prefix: &str, len: usize) -> String {
    format!("{prefix}{}", Alphanumeric.sample_string(&mut rand::rng(), len))
}

pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Constant-time comparison for secrets and signatures.
pub fn ct_eq(a: impl AsRef<[u8]>, b: impl AsRef<[u8]>) -> bool {
    a.as_ref().ct_eq(b.as_ref()).into()
}

pub fn b64(data: impl AsRef<[u8]>) -> String {
    STANDARD.encode(data)
}
pub fn b64_decode(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text.trim()).ok()
}
pub fn b64url(data: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(data)
}
pub fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim().trim_end_matches('=')).ok()
}

/// Truncates on a character boundary, adding an ellipsis when something was cut.
pub fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Lowercase slug: runs of anything but letters and digits become one hyphen.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Options for a file that only its owner can read (mode 0600 where the system has modes).
pub fn private_file() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Creates a directory and its parents, readable only by the owner.
pub fn private_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(path)
}

/// Takes the access of everyone but the owner from an existing directory, where the system has modes. One that belongs
/// to another user, such as a mounted volume, stays as it is.
pub fn restrict_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::{fs, io, os::unix::fs::PermissionsExt};
        if fs::metadata(path)?.permissions().mode() & 0o777 == 0o700 {
            return Ok(());
        }
        match fs::set_permissions(path, PermissionsExt::from_mode(0o700)) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                tracing::warn!("{} belongs to another user, so others may be able to open it", path.display());
            }
            other => other.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?,
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trips() {
        assert_eq!(iso(0.0), "1970-01-01T00:00:00+00:00");
        assert_eq!(parse_iso("2026-12-24T01:02:03Z").map(iso).unwrap(), "2026-12-24T01:02:03+00:00");
        assert!(parse_iso("yesterday").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_of_another_user_is_left_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755)).unwrap();
        restrict_dir(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(restrict_dir(&dir.path().join("gone")).is_err());
        // Nobody may change a mode in here, root included.
        #[cfg(target_os = "linux")]
        restrict_dir(std::path::Path::new("/proc/self")).unwrap();
    }

    #[test]
    fn slugs_and_clips() {
        assert_eq!(slugify("  My App: v2! "), "my-app-v2");
        assert_eq!(clip("héllo", 5), "héllo");
        assert_eq!(clip("héllo!", 5), "héll…");
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert!(hex::encode(mac).starts_with("5bdcc146bf60754e6a042426089575c7"));
    }
}
