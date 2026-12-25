//! Zip and tar: packing the files of a conversation and unpacking an uploaded archive.

use super::{SealedFile, clean_path};
use crate::{Error, Result};
use std::{
    collections::HashSet,
    io::{self, Read, Seek, SeekFrom},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

/// Files from this size on need the 64-bit zip fields; compression can add a little.
const ZIP64_FROM: u64 = u32::MAX as u64 - (64 << 20);

pub fn pack_zip(files: Vec<(String, SealedFile)>, out: SealedFile) -> io::Result<SealedFile> {
    let mut zip = ZipWriter::new(out);
    for (path, mut file) in files {
        // The default date is the first of January 1980.
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644)
            .large_file(file.len() >= ZIP64_FROM);
        zip.start_file(path, options)?;
        io::copy(&mut file, &mut zip)?;
    }
    Ok(zip.finish()?)
}

pub fn pack_tar(files: Vec<(String, SealedFile)>, out: SealedFile) -> io::Result<SealedFile> {
    let mut tar = tar::Builder::new(out);
    for (path, file) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(file.len());
        header.set_mode(0o644);
        tar.append_data(&mut header, path, file)?;
    }
    tar.into_inner()
}

/// Hands every regular file to `store` with its checked path. The first problem ends the whole archive.
/// `max_entries` counts folders too.
pub fn unpack(
    mut file: SealedFile,
    max_entries: u64,
    store: impl FnMut(String, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut magic = [0; 4];
    file.rewind()?;
    let known = file.read_exact(&mut magic).is_ok();
    file.rewind()?;
    if known && [b"PK\x03\x04", b"PK\x05\x06"].contains(&&magic) {
        unpack_zip(file, max_entries, store)
    } else {
        unpack_tar(file, max_entries, store)
    }
}

fn unreadable(_: impl std::error::Error) -> Error {
    Error::invalid("This is not a zip or tar archive that can be read. Nothing was unpacked.")
}

fn refused(path: &str, why: &str) -> Error {
    Error::invalid(format!("'{path}' {why}. Nothing was unpacked."))
}

fn check_path(seen: &mut HashSet<String>, raw: &str) -> Result<String> {
    let path = clean_path(raw)?;
    if !seen.insert(path.clone()) {
        return Err(refused(&path, "is in the archive twice"));
    }
    Ok(path)
}

fn too_many(max_entries: u64) -> Error {
    Error::new(413, "too_large", format!("The archive has over {max_entries} entries. Nothing was unpacked."))
}

fn unpack_zip(
    mut file: SealedFile,
    max_entries: u64,
    mut store: impl FnMut(String, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    check_zip64(&mut file, max_entries.max(u16::MAX.into()))?;
    file.rewind()?;
    let directory = ZipArchive::new(&mut file).map_err(unreadable)?.central_directory_start();
    let listed = count_entries(&mut file, directory)?;
    file.rewind()?;
    let mut zip = ZipArchive::new(file).map_err(unreadable)?;
    // The reader keeps only one of several entries with the same name.
    if listed != zip.len() {
        return Err(Error::invalid("The archive lists a file twice. Nothing was unpacked."));
    }
    if zip.len() as u64 > max_entries {
        return Err(too_many(max_entries));
    }
    let mut seen = HashSet::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| match e {
            zip::result::ZipError::UnsupportedArchive(_) => {
                Error::invalid("The archive is encrypted or uses an unusual compression. Nothing was unpacked.")
            }
            e => unreadable(e),
        })?;
        let path = check_path(&mut seen, entry.name())?;
        let kind = entry.unix_mode().unwrap_or_default() & 0o170000;
        if ![0, 0o100000, 0o040000].contains(&kind) {
            return Err(refused(&path, "is a link or a device"));
        }
        if !entry.is_dir() {
            store(path, &mut entry)?;
        }
    }
    Ok(())
}

/// Refuses a zip64 end record that announces over `max` entries: the reader takes memory for all of them at once. It may
/// fall back to an earlier end record, so every one in the file counts. Other archives end at 65535 entries.
fn check_zip64(file: &mut SealedFile, max: u64) -> Result<()> {
    const RECORD: usize = 40;
    let number = |bytes: &[u8]| bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
    let mut window = vec![];
    let mut start = 0;
    while file.take(1 << 20).read_to_end(&mut window)? > 0 {
        for (i, record) in window.windows(RECORD).enumerate().filter(|(_, w)| w.starts_with(b"PK\x06\x06")) {
            // A record that does not fit is no record, but compressed data that looks like its first bytes.
            let end = number(&record[4..12]).saturating_add(start + i as u64 + 12);
            if end <= file.len() && number(&record[32..40]) > max {
                return Err(too_many(max));
            }
        }
        let done = window.len().saturating_sub(RECORD - 1);
        window.drain(..done);
        start += done as u64;
    }
    Ok(())
}

/// Number of headers in the central directory.
fn count_entries(file: &mut SealedFile, start: u64) -> io::Result<usize> {
    file.seek(SeekFrom::Start(start))?;
    let mut count = 0;
    let mut header = [0; 46];
    while file.read_exact(&mut header).is_ok() && header.starts_with(b"PK\x01\x02") {
        let variable: i64 =
            [28, 30, 32].iter().map(|&i| i64::from(u16::from_le_bytes([header[i], header[i + 1]]))).sum();
        file.seek(SeekFrom::Current(variable))?;
        count += 1;
    }
    Ok(count)
}

fn unpack_tar(
    file: SealedFile,
    max_entries: u64,
    mut store: impl FnMut(String, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut tar = tar::Archive::new(file);
    let mut seen = HashSet::new();
    for (entry, before) in tar.entries().map_err(unreadable)?.zip(0..) {
        let mut entry = entry.map_err(unreadable)?;
        if before >= max_entries {
            return Err(too_many(max_entries));
        }
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let raw = String::from_utf8(entry.path_bytes().into_owned()).map_err(unreadable)?;
        // Archives of a whole folder start with the folder itself.
        if kind.is_dir() && matches!(raw.as_str(), "." | "./") {
            continue;
        }
        let path = check_path(&mut seen, &raw)?;
        if kind.is_file() || kind.is_contiguous() {
            store(path, &mut entry)?;
        } else if !kind.is_dir() {
            return Err(refused(&path, "is a link or a device"));
        }
    }
    Ok(())
}
