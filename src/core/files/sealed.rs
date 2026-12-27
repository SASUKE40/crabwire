//! A random-access file encrypted in 1 MiB parts. One part is in memory at a time, whatever the size of the file.

use crate::{seal::Sealer, util};
use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::Path,
};

pub const PART: u64 = 1 << 20;
/// Nonce before and tag after each part.
const OVERHEAD: u64 = 12 + 16;
const SLOT: u64 = PART + OVERHEAD;

pub struct SealedFile {
    file: File,
    sealer: Sealer,
    id: String,
    len: u64,
    pos: u64,
    part: Option<u64>,
    buf: Vec<u8>,
    dirty: bool,
}

impl SealedFile {
    pub fn create(path: &Path, key: &[u8; 32], id: &str) -> io::Result<Self> {
        let file = util::private_file().read(true).write(true).create_new(true).open(path)?;
        Ok(Self::new(file, key, id, 0))
    }

    /// `len` is the plain length; the caller keeps it, so a shortened file is noticed.
    pub fn open(path: &Path, key: &[u8; 32], id: &str, len: u64) -> io::Result<Self> {
        Ok(Self::new(OpenOptions::new().read(true).write(true).open(path)?, key, id, len))
    }

    fn new(file: File, key: &[u8; 32], id: &str, len: u64) -> Self {
        Self { file, sealer: Sealer::from_key(key), id: id.into(), len, pos: 0, part: None, buf: vec![], dirty: false }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// Writes everything out to the disk.
    pub fn sync(&mut self) -> io::Result<()> {
        self.flush()?;
        self.file.sync_data()
    }

    fn context(&self, part: u64) -> String {
        format!("{}:{part}", self.id)
    }

    fn load(&mut self, part: u64) -> io::Result<()> {
        if self.part == Some(part) {
            return Ok(());
        }
        self.flush()?;
        self.part = None;
        self.buf.clear();
        let start = part * PART;
        if start < self.len {
            let mut raw = vec![0; ((self.len - start).min(PART) + OVERHEAD) as usize];
            self.file.seek(SeekFrom::Start(part * SLOT))?;
            self.file.read_exact(&mut raw)?;
            self.buf = self.sealer.open(&self.context(part), &raw).map_err(|_| ErrorKind::InvalidData)?;
        }
        self.part = Some(part);
        Ok(())
    }
}

impl Read for SealedFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        self.load(self.pos / PART)?;
        let n = (&self.buf[(self.pos % PART) as usize..]).read(out)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for SealedFile {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.pos > self.len {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.load(self.pos / PART)?;
        let at = (self.pos % PART) as usize;
        let data = &data[..data.len().min(PART as usize - at)];
        let end = at + data.len();
        if self.buf.len() < end {
            self.buf.resize(end, 0);
        }
        self.buf[at..end].copy_from_slice(data);
        self.dirty |= !data.is_empty();
        self.pos += data.len() as u64;
        self.len = self.len.max(self.pos);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(part) = self.part.filter(|_| self.dirty) {
            self.file.seek(SeekFrom::Start(part * SLOT))?;
            self.file.write_all(&self.sealer.seal(&self.context(part), &self.buf))?;
            self.dirty = false;
        }
        Ok(())
    }
}

impl Seek for SealedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        };
        self.pos = pos.ok_or(ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_across_parts_and_after_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let data: Vec<u8> = (0..PART as usize * 2 + 77).map(|i| (i % 251) as u8).collect();
        let mut f = SealedFile::create(&path, &[1; 32], "f_1").unwrap();
        f.write_all(&data).unwrap();
        f.seek(SeekFrom::Start(PART - 2)).unwrap();
        f.write_all(b"abcd").unwrap();
        f.sync().unwrap();
        assert_eq!(f.len(), data.len() as u64);

        let mut want = data;
        want[PART as usize - 2..PART as usize + 2].copy_from_slice(b"abcd");
        let mut got = vec![];
        SealedFile::open(&path, &[1; 32], "f_1", want.len() as u64).unwrap().read_to_end(&mut got).unwrap();
        assert!(got == want);
        // Long enough that sealed bytes are never the same by chance.
        assert!(!std::fs::read(&path).unwrap().windows(16).any(|w| w == &want[..16]), "stored in the clear");
    }

    #[test]
    fn notices_changes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let mut f = SealedFile::create(&path, &[1; 32], "f_1").unwrap();
        f.write_all(&vec![7; PART as usize * 2]).unwrap();
        f.sync().unwrap();
        let open = |id: &str| {
            let mut out = vec![];
            SealedFile::open(&path, &[1; 32], id, PART * 2).unwrap().read_to_end(&mut out)
        };
        assert!(open("f_1").is_ok());
        assert_eq!(open("f_2").unwrap_err().kind(), ErrorKind::InvalidData);
        let mut raw = std::fs::read(&path).unwrap();
        let (a, b) = raw.split_at_mut(SLOT as usize);
        a.swap_with_slice(b);
        std::fs::write(&path, &raw).unwrap();
        assert!(open("f_1").is_err(), "parts swapped");
        std::fs::write(&path, &raw[..SLOT as usize]).unwrap();
        assert!(open("f_1").is_err(), "file cut");
    }
}
