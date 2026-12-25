//! Authenticated encryption for secrets at rest (AES-256-GCM, instance key file with mode 0600).

use crate::{
    error::{Error, Result},
    util,
};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
};

pub struct Sealer {
    cipher: Aes256Gcm,
}

impl Sealer {
    pub fn from_key(key: &[u8; 32]) -> Self {
        Self { cipher: Aes256Gcm::new(key.into()) }
    }

    /// Loads the key file, creating it on first use.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match Self::load(path)? {
            Some(sealer) => Ok(sealer),
            None => {
                create_key(path)?;
                Self::load(path)?.ok_or_else(|| Error::internal(format!("{} was removed", path.display())))
            }
        }
    }

    fn load(path: &Path) -> Result<Option<Self>> {
        let raw = match fs::read(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            raw => raw?,
        };
        let key: [u8; 32] = raw.try_into().map_err(|_| {
            Error::internal(format!(
                "{} is not a 32 byte key. Restore it from a backup; if crabwire never ran here before, delete it.",
                path.display()
            ))
        })?;
        Ok(Some(Self::from_key(&key)))
    }

    /// `context` binds the ciphertext to its place, so a sealed value cannot be moved to another record.
    pub fn seal(&self, context: &str, plain: &[u8]) -> Vec<u8> {
        let nonce = util::random_bytes::<12>();
        let body = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad: context.as_bytes() })
            .expect("AES-GCM encryption is infallible for in-memory buffers");
        [nonce.as_slice(), &body].concat()
    }

    pub fn open(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        let bad = || Error::internal("stored secret cannot be decrypted with this instance key");
        if sealed.len() < 12 {
            return Err(bad());
        }
        let (nonce, body) = sealed.split_at(12);
        self.cipher.decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: context.as_bytes() }).map_err(|_| bad())
    }
}

/// Makes a key file unless there is one. It appears under its name only when it is whole, so an interrupted first start
/// leaves nothing that a later one trips over.
fn create_key(path: &Path) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", util::token(8)));
    let written = (|| {
        let mut file = util::private_file().write(true).create_new(true).open(&temp)?;
        file.write_all(&util::random_bytes::<32>())?;
        file.sync_all()?;
        match fs::hard_link(&temp, path) {
            // Not every file system has hard links.
            Err(_) if !path.try_exists()? => fs::rename(&temp, path),
            Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    })();
    let _ = fs::remove_file(&temp);
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|_| written.is_ok()) {
        // Some file systems cannot sync a directory; the key is good all the same.
        let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seals_are_bound_to_context() {
        let s = Sealer::from_key(&[7; 32]);
        let sealed = s.seal("token:slack", b"hello");
        assert_eq!(s.open("token:slack", &sealed).unwrap(), b"hello");
        assert!(s.open("token:discord", &sealed).is_err());
        assert!(s.open("token:slack", b"short").is_err());
    }

    #[test]
    fn the_key_file_appears_whole_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claim-key");
        let made: Vec<Sealer> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..16).map(|_| s.spawn(|| Sealer::load_or_create(&path).unwrap())).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let sealed = made[0].seal("x", b"hello");
        assert!(made.iter().all(|s| s.open("x", &sealed).is_ok()), "every start uses the same key");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "nothing else is left behind");

        fs::write(&path, b"short").unwrap();
        let e = Sealer::load_or_create(&path).err().unwrap();
        assert!(e.message.contains("claim-key is not a 32 byte key"), "{}", e.message);
        assert_eq!(fs::read(&path).unwrap(), b"short", "a damaged key is never replaced");
    }
}
