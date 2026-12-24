//! Authenticated encryption for secrets at rest (AES-256-GCM, instance key file with mode 0600).

use crate::{
    error::{Error, Result},
    util,
};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub struct Sealer {
    cipher: Aes256Gcm,
}

impl Sealer {
    pub fn from_key(key: &[u8; 32]) -> Self {
        Self { cipher: Aes256Gcm::new(key.into()) }
    }

    /// Loads the key file, creating it on first use.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(raw) => {
                let key: [u8; 32] = raw
                    .try_into()
                    .map_err(|_| Error::internal(format!("{} is not a 32 byte key", path.display())))?;
                Ok(Self::from_key(&key))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let key = util::random_bytes::<32>();
                let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
                f.write_all(&key)?;
                f.sync_all()?;
                Ok(Self::from_key(&key))
            }
            Err(e) => Err(e.into()),
        }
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
        self.cipher
            .decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: context.as_bytes() })
            .map_err(|_| bad())
    }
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
}
