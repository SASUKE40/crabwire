//! The Drop folder: the only files the server can read or add.

use crate::{
    Result,
    companion::caps::{Capability, Ctx, action, exact_args, fail, manifest, proc::Env, unknown_action},
    util,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::LazyLock,
};

const FILE_LIMIT: usize = 10 << 20;
const TEMP: &str = ".crabwire-drop-";

pub struct DropFolder {
    env: Env,
}

impl DropFolder {
    pub(crate) fn new(env: Env) -> Self {
        Self { env }
    }

    /// `settings.drop_dir`, else `~/crabwire Drop`.
    fn path(&self, ctx: &Ctx) -> PathBuf {
        match ctx.settings["drop_dir"].as_str().filter(|p| !p.is_empty()) {
            Some(path) => path.into(),
            None => self.env.home().join("crabwire Drop"),
        }
    }
}

#[async_trait::async_trait]
impl Capability for DropFolder {
    fn name(&self) -> &'static str {
        "drop"
    }

    async fn unavailable(&self, ctx: &Ctx) -> Option<String> {
        let usable = std::fs::symlink_metadata(self.path(ctx)).map_or(true, |m| m.is_dir());
        (!usable).then(|| "The Drop folder must be a real folder, not a link or a file.".into())
    }

    async fn manifest(&self, ctx: &Ctx) -> Option<Value> {
        if self.unavailable(ctx).await.is_some() {
            return None;
        }
        let name = || json!({"type": "string", "minLength": 1, "maxLength": 255});
        let actions = json!({
            "list": action("List the files in the Drop folder.", json!({})),
            "get": action("Read a file from the Drop folder.", json!({"name": name()})),
            "put": action(
                "Save a file in the Drop folder. An existing file is kept and the new one gets another name.",
                json!({"name": name(), "content_b64": {"type": "string", "maxLength": encoded_limit()}}),
            ),
        });
        Some(manifest("1", "Drop folder", "Exchange files through one folder on this computer.", actions, &[]))
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        let path = self.path(ctx);
        let job: Box<dyn FnOnce() -> Result<Value> + Send> = match action {
            "list" => {
                exact_args(&args, &[])?;
                Box::new(move || list(path))
            }
            "get" => {
                let name = file_name(&exact_args(&args, &["name"])?["name"])?;
                Box::new(move || get(path, &name))
            }
            "put" => {
                let map = exact_args(&args, &["name", "content_b64"])?;
                let name = file_name(&map["name"])?;
                let data = decode(&map["content_b64"])?;
                Box::new(move || put(path, &name, &data))
            }
            _ => return Err(unknown_action()),
        };
        tokio::task::spawn_blocking(job).await.map_err(|_| unusable())?
    }
}

fn encoded_limit() -> usize {
    4 * FILE_LIMIT.div_ceil(3)
}

fn decode(value: &Value) -> Result<Vec<u8>> {
    let text = value.as_str().filter(|t| t.len() <= encoded_limit());
    let data = text.and_then(|t| STANDARD.decode(t).ok()).filter(|d| d.len() <= FILE_LIMIT);
    data.ok_or_else(|| fail("Pass content_b64 as base64 of a file of at most 10 MiB."))
}

fn file_name(value: &Value) -> Result<String> {
    let name = value.as_str().filter(|n| valid_name(n));
    name.map(Into::into).ok_or_else(|| fail("Use a plain file name with letters, numbers and simple punctuation."))
}

/// Names that are safe on every system and cannot imitate a trust frame.
fn valid_name(name: &str) -> bool {
    static CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[\p{L}\p{M}\p{N} _\-.()+\[\]@,'&#!]+\z").unwrap());
    static DEVICE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\A(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(COM|LPT)[1-9¹²³]) *(\.|\z)").unwrap());
    static MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)crabwire-untrusted|\[\s*crabwire\b").unwrap());
    name.len() <= 255
        && CHARS.is_match(name)
        && !name.contains("..")
        && !name.ends_with([' ', '.'])
        && !name.starts_with(TEMP)
        && !DEVICE.is_match(name)
        && !MARKER.is_match(name)
}

fn unusable() -> crate::Error {
    fail("The Drop folder cannot be used.")
}

fn list(path: PathBuf) -> Result<Value> {
    let folder = Folder::open(path).map_err(|_| unusable())?;
    let mut names: Vec<String> = std::fs::read_dir(&folder.path)
        .map_err(|_| unusable())?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    names.sort();
    let files = names.into_iter().filter_map(|name| Some(json!({"size": folder.size(&name)?, "name": name})));
    let files: Vec<Value> = files.map(|f| json!({"name": f["name"], "size": f["size"]})).collect();
    Ok(json!({"files": files}))
}

fn get(path: PathBuf, name: &str) -> Result<Value> {
    let folder = Folder::open(path).map_err(|_| unusable())?;
    let file = folder.read(name).ok_or_else(|| fail("There is no such file in the Drop folder."))?;
    let mut data = vec![];
    file.take(FILE_LIMIT as u64 + 1).read_to_end(&mut data).map_err(|_| fail("The file could not be read."))?;
    if data.len() > FILE_LIMIT {
        return Err(fail("The file is larger than 10 MiB."));
    }
    Ok(json!({"name": name, "content_b64": util::b64(data)}))
}

fn put(path: PathBuf, name: &str, data: &[u8]) -> Result<Value> {
    let folder = Folder::open(path).map_err(|_| unusable())?;
    let temp = format!("{TEMP}{}", hex::encode(util::random_bytes::<12>()));
    let published = folder.create(&temp).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()?;
        publish(&folder, &temp, name, data)
    });
    folder.remove(&temp);
    let name = published.map_err(|_| fail("The file could not be saved in the Drop folder."))?;
    Ok(json!({"name": name}))
}

/// Gives the finished file the first free name.
fn publish(folder: &Folder, temp: &str, name: &str, data: &[u8]) -> io::Result<String> {
    for n in 1..=10_000 {
        let candidate = numbered(name, n);
        let mut result = folder.link(temp, &candidate);
        // Some file systems have no hard links; creating the file exclusively is the next best thing.
        if result.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::AlreadyExists) {
            result = folder.create(&candidate).and_then(|mut file| file.write_all(data));
        }
        match result {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            other => return other.map(|()| candidate),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// `a.png`, `a (2).png`, ... kept within 255 bytes.
fn numbered(name: &str, n: usize) -> String {
    if n == 1 {
        return name.into();
    }
    let dot = name.rfind('.').filter(|i| *i > 0).unwrap_or(name.len());
    let (stem, ext) = name.split_at(dot);
    let suffix = format!(" ({n})");
    let mut end = stem.len().min(255usize.saturating_sub(suffix.len() + ext.len()));
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{ext}", &stem[..end])
}

/// An open folder; files are reached relative to the handle, never through links.
#[cfg(unix)]
struct Folder {
    path: PathBuf,
    dir: std::fs::File,
}

#[cfg(unix)]
impl Folder {
    fn open(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Err(e) = std::fs::symlink_metadata(&path) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
        }
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(&path)?;
        Ok(Self { path, dir })
    }

    fn open_at(&self, name: &str, flags: i32) -> io::Result<std::fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let name = std::ffi::CString::new(name)?;
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `name` is a valid C string and the descriptor is open; a returned descriptor is ours alone.
        unsafe {
            let fd = libc::openat(self.dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_uint);
            if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(std::fs::File::from_raw_fd(fd)) }
        }
    }

    /// `(device, inode, size)` of a regular file with a single link.
    fn stat(&self, name: &str) -> Option<(u64, u64, u64)> {
        use std::os::fd::AsRawFd;
        let name = std::ffi::CString::new(name).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        // SAFETY: valid descriptor, C string and output buffer, which is read only after success.
        let stat = unsafe {
            if libc::fstatat(self.dir.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), flags) != 0 {
                return None;
            }
            stat.assume_init()
        };
        let plain = stat.st_mode & libc::S_IFMT == libc::S_IFREG && stat.st_nlink == 1;
        plain.then_some((stat.st_dev as u64, stat.st_ino as u64, stat.st_size as u64))
    }

    fn size(&self, name: &str) -> Option<u64> {
        self.stat(name).map(|s| s.2)
    }

    fn read(&self, name: &str) -> Option<std::fs::File> {
        use std::os::unix::fs::MetadataExt;
        // Without O_NONBLOCK opening a named pipe would hang.
        let file = self.open_at(name, libc::O_RDONLY | libc::O_NONBLOCK).ok()?;
        let meta = file.metadata().ok()?;
        let (dev, ino, _) = self.stat(name)?;
        (meta.is_file() && meta.nlink() == 1 && (meta.dev(), meta.ino()) == (dev, ino)).then_some(file)
    }

    fn create(&self, name: &str) -> io::Result<std::fs::File> {
        self.open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
    }

    fn link(&self, from: &str, to: &str) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let (from, to, dir) = (std::ffi::CString::new(from)?, std::ffi::CString::new(to)?, self.dir.as_raw_fd());
        // SAFETY: valid descriptor and C strings.
        match unsafe { libc::linkat(dir, from.as_ptr(), dir, to.as_ptr(), 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn remove(&self, name: &str) {
        use std::os::fd::AsRawFd;
        if let Ok(name) = std::ffi::CString::new(name) {
            // SAFETY: valid descriptor and C string.
            unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) };
        }
    }
}

#[cfg(not(unix))]
struct Folder {
    path: PathBuf,
}

#[cfg(not(unix))]
impl Folder {
    fn open(path: PathBuf) -> io::Result<Self> {
        if !path.exists() {
            std::fs::create_dir_all(&path)?;
        }
        if std::fs::symlink_metadata(&path)?.is_dir() {
            Ok(Self { path })
        } else {
            Err(io::ErrorKind::NotADirectory.into())
        }
    }
    fn size(&self, name: &str) -> Option<u64> {
        std::fs::symlink_metadata(self.path.join(name)).ok().filter(|m| m.is_file()).map(|m| m.len())
    }
    fn read(&self, name: &str) -> Option<std::fs::File> {
        self.size(name)?;
        std::fs::File::open(self.path.join(name)).ok()
    }
    fn create(&self, name: &str) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new().write(true).create_new(true).open(self.path.join(name))
    }
    fn link(&self, from: &str, to: &str) -> io::Result<()> {
        std::fs::hard_link(self.path.join(from), self.path.join(to))
    }
    fn remove(&self, name: &str) {
        let _ = std::fs::remove_file(self.path.join(name));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::Bed;

    fn setup() -> (Bed, DropFolder, Ctx) {
        let bed = Bed::new();
        let cap = DropFolder::new(bed.env(&[]));
        let ctx = bed.ctx(json!({"drop_dir": bed.path("d")}));
        (bed, cap, ctx)
    }

    #[test]
    fn names() {
        for ok in ["a.png", "été (1) [x] @ #1, it's & more!.txt", ".env", "console.txt", "日本.txt", "a[b"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "NUL",
            "nul.txt",
            "com1.log",
            "COM¹",
            "a..b",
            "note:x",
            r"C:\x",
            "a/b",
            "a ",
            "a.",
            ".crabwire-drop-1",
            "CRABWIRE-Untrusted.txt",
            "[ crabwire from x]",
            "a\nb",
            "a\u{202e}b",
            "aux .txt",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name(&"é".repeat(127)) && !valid_name(&"é".repeat(128)));
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered(".env", 2), ".env (2)");
        assert!(valid_name(&numbered(&format!("{}.txt", "é".repeat(125)), 10_000)));
    }

    #[tokio::test]
    async fn put_list_get() {
        let (bed, cap, ctx) = setup();
        assert!(cap.manifest(&ctx).await.is_some());
        assert!(!bed.path("d").exists(), "probing creates nothing");
        let put = |name: &str, data: &[u8]| {
            let args = json!({"name": name, "content_b64": util::b64(data)});
            cap.invoke(&ctx, "put", args)
        };
        let results = tokio::join!(put("a.txt", b"1"), put("a.txt", b"2"), put("a.txt", b"3"), put("a.txt", b"4"));
        let mut names: Vec<String> = [results.0, results.1, results.2, results.3]
            .into_iter()
            .map(|r| r.unwrap()["name"].as_str().unwrap().into())
            .collect();
        names.sort();
        assert_eq!(names, ["a (2).txt", "a (3).txt", "a (4).txt", "a.txt"]);
        let listed = cap.invoke(&ctx, "list", json!({})).await.unwrap();
        assert_eq!(listed["files"][3], json!({"name": "a.txt", "size": 1}));
        let one = cap.invoke(&ctx, "get", json!({"name": "a.txt"})).await.unwrap();
        assert_eq!(util::b64_decode(one["content_b64"].as_str().unwrap()).unwrap().len(), 1);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(bed.path("d")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(bed.path("d")).unwrap().count(), 4, "no temporary file is left");
    }

    #[tokio::test]
    async fn links_and_folders_are_invisible() {
        let (bed, cap, ctx) = setup();
        let d = bed.path("d");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(bed.path("secret"), "s").unwrap();
        std::os::unix::fs::symlink(bed.path("secret"), d.join("link")).unwrap();
        std::fs::hard_link(bed.path("secret"), d.join("hard")).unwrap();
        std::fs::create_dir(d.join("folder")).unwrap();
        std::fs::write(d.join("bad:name"), "x").unwrap();
        assert_eq!(cap.invoke(&ctx, "list", json!({})).await.unwrap(), json!({"files": []}));
        for name in ["link", "hard", "folder", "missing"] {
            assert!(cap.invoke(&ctx, "get", json!({"name": name})).await.is_err(), "{name}");
        }
        std::os::unix::fs::symlink(&d, bed.path("e")).unwrap();
        let linked = bed.ctx(json!({"drop_dir": bed.path("e")}));
        assert!(cap.manifest(&linked).await.is_none());
        assert!(cap.invoke(&linked, "list", json!({})).await.is_err());
    }

    #[tokio::test]
    async fn sizes_and_encoding() {
        let (_bed, cap, ctx) = setup();
        let full = util::b64(vec![7u8; FILE_LIMIT]);
        let put = |content: String| cap.invoke(&ctx, "put", json!({"name": "big", "content_b64": content}));
        assert!(put(full.clone()).await.is_ok());
        assert!(put(util::b64(vec![7u8; FILE_LIMIT + 1])).await.is_err());
        for bad in ["YQ", "YQ==\n", "Y-Q=", "YR=="] {
            assert!(put(bad.into()).await.is_err(), "{bad:?}");
        }
        let got = cap.invoke(&ctx, "get", json!({"name": "big"})).await.unwrap();
        assert_eq!(got["content_b64"].as_str().unwrap().len(), full.len());
    }
}
