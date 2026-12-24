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
pub fn unpack(mut file: SealedFile, store: impl FnMut(String, &mut dyn Read) -> Result<()>) -> Result<()> {
    let mut magic = [0; 4];
    file.rewind()?;
    let known = file.read_exact(&mut magic).is_ok();
    file.rewind()?;
    if known && [b"PK\x03\x04", b"PK\x05\x06"].contains(&&magic) {
        unpack_zip(file, store)
    } else {
        unpack_tar(file, store)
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

fn unpack_zip(mut file: SealedFile, mut store: impl FnMut(String, &mut dyn Read) -> Result<()>) -> Result<()> {
    let directory = ZipArchive::new(&mut file).map_err(unreadable)?.central_directory_start();
    let listed = count_entries(&mut file, directory)?;
    file.rewind()?;
    let mut zip = ZipArchive::new(file).map_err(unreadable)?;
    // The reader keeps only one of several entries with the same name.
    if listed != zip.len() {
        return Err(Error::invalid("The archive lists a file twice. Nothing was unpacked."));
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

fn unpack_tar(file: SealedFile, mut store: impl FnMut(String, &mut dyn Read) -> Result<()>) -> Result<()> {
    let mut tar = tar::Archive::new(file);
    let mut seen = HashSet::new();
    for entry in tar.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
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
