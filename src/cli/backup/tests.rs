use super::{
    archive::{self, Source, TREES},
    restore::{self, Swap},
    *,
};
use crate::app::App;
use serde_json::json;
use std::{collections::BTreeMap, time::SystemTime};
use tar::{Builder, EntryType, Header};

/// An instance that ran once, with a row, keys, stored files and a Git tree.
fn instance() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("config")).unwrap();
    fs::write(root.path().join(archive::CONFIG), "blocks:\n  mcp: {}\n").unwrap();
    fs::write(root.path().join(".env"), "CRABWIRE_KEY_OWNER=owner-key-0123456789-0123456789\n").unwrap();
    let app = App::new(Config::load(Some(root.path())).unwrap()).unwrap();
    app.store.kv_set("test", "mark", "before").unwrap();
    let data = root.path().join("data");
    fs::create_dir_all(data.join("files/ab")).unwrap();
    fs::write(data.join("files/ab/one"), "file one").unwrap();
    fs::create_dir_all(data.join("memory-git/.git/refs")).unwrap();
    fs::write(data.join("memory-git/key-1"), "ssh key in use").unwrap();
    root
}

fn mark(root: &Path) -> Option<String> {
    let db = rusqlite::Connection::open(root.join("data").join(DATABASE)).unwrap();
    db.query_row("SELECT value FROM kv WHERE ns='test' AND key='mark'", [], |r| r.get(0)).ok()
}

fn set_mark(root: &Path, value: &str) {
    let db = rusqlite::Connection::open(root.join("data").join(DATABASE)).unwrap();
    db.execute("UPDATE kv SET value=?1 WHERE ns='test' AND key='mark'", [value]).unwrap();
}

fn dir(root: &Path) -> Dir {
    Dir { dir: Some(root.into()) }
}

async fn saved(root: &Path, env: bool) -> PathBuf {
    let out = root.join("copy.tar.gz");
    assert_eq!(backup(dir(root), Some(out.clone()), env).await.unwrap(), 0);
    out
}

/// Everything below `root` but the backups, with its content.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(path: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for item in fs::read_dir(path).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                out.insert(path.clone(), None);
                walk(&path, out);
            } else {
                out.insert(path.clone(), Some(fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

#[tokio::test]
async fn a_restore_without_an_owner_key_says_how_to_get_one() {
    let old = instance();
    let new = tempfile::tempdir().unwrap();
    let root = new.path();
    let file = saved(old.path(), false).await;
    assert_eq!(restore(dir(root), file, false).await.unwrap(), 0);
    let hint = missing_key(&dir(root)).unwrap();
    let at = format!("--dir {}", root.display());
    for command in ["init", "up", "login-link"] {
        assert!(hint.contains(&format!("crabwire {command} {at}")), "{hint}");
    }
    // `init` refuses to touch a configuration that is there.
    fs::create_dir_all(root.join("config")).unwrap();
    fs::write(root.join(archive::CONFIG), "version: 2\n").unwrap();
    let hint = missing_key(&dir(root)).unwrap();
    assert!(hint.contains("CRABWIRE_KEY_OWNER") && !hint.contains("crabwire init"), "{hint}");
    fs::write(root.join(archive::ENV), "CRABWIRE_KEY_OWNER=owner-key-0123456789-0123456789\n").unwrap();
    assert_eq!(missing_key(&dir(root)), None);
}

#[tokio::test]
async fn moves_an_instance_to_an_empty_place() {
    let old = instance();
    let file = saved(old.path(), true).await;
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
    assert_eq!(fs::read_dir(old.path().join("data/backups")).unwrap().count(), 0, "no working files stay");

    let new = tempfile::tempdir().unwrap();
    assert_eq!(restore(dir(new.path()), file, false).await.unwrap(), 0);
    assert_eq!(mark(new.path()).as_deref(), Some("before"));
    for name in ["data/claim-key", "data/files-key", "data/files/ab/one", archive::CONFIG, ".env"] {
        assert_eq!(fs::read(new.path().join(name)).unwrap(), fs::read(old.path().join(name)).unwrap(), "{name}");
    }
    assert!(new.path().join("data/memory-git/.git/refs").is_dir());
    assert!(!new.path().join("data/memory-git/key-1").exists());
    assert!(!tree(new.path()).keys().any(|p| p.to_string_lossy().contains("restore")));
    // The restored instance opens with its keys.
    App::new(Config::load(Some(new.path())).unwrap()).unwrap();
}

#[tokio::test]
async fn the_restored_configuration_names_the_data_directory() {
    let old = tempfile::tempdir().unwrap();
    fs::create_dir(old.path().join("config")).unwrap();
    fs::write(old.path().join(archive::CONFIG), "data_dir: store\nblocks:\n  mcp: {}\n").unwrap();
    App::new(Config::load(Some(old.path())).unwrap()).unwrap();
    let new = tempfile::tempdir().unwrap();
    restore(dir(new.path()), saved(old.path(), true).await, false).await.unwrap();
    assert!(new.path().join("store").join(DATABASE).is_file());
    assert!(!new.path().join("data").exists());
}

#[tokio::test]
async fn needs_force_to_replace_data() {
    let root = instance();
    let file = saved(root.path(), false).await;
    set_mark(root.path(), "after");
    fs::write(root.path().join("data/files/ab/two"), "later").unwrap();
    fs::write(root.path().join("data/unknown"), "kept").unwrap();
    let before = tree(&root.path().join("data"));
    let e = restore(dir(root.path()), file.clone(), false).await.unwrap_err();
    assert!(e.message.contains("--force"), "{}", e.message);
    assert_eq!(tree(&root.path().join("data")), before);

    restore(dir(root.path()), file, true).await.unwrap();
    assert_eq!(mark(root.path()).as_deref(), Some("before"));
    assert!(!root.path().join("data/files/ab/two").exists());
    assert!(root.path().join("data/unknown").exists());
}

#[tokio::test]
async fn refuses_while_a_server_has_the_data() {
    let root = instance();
    let file = saved(root.path(), false).await;
    let app = App::new(Config::load(Some(root.path())).unwrap()).unwrap();
    let e = restore(dir(root.path()), file.clone(), true).await.unwrap_err();
    assert!(e.message.contains("running"), "{}", e.message);
    drop(app);
    restore(dir(root.path()), file, true).await.unwrap();
}

#[tokio::test]
async fn a_damaged_database_can_be_replaced() {
    let root = instance();
    let file = saved(root.path(), false).await;
    fs::write(root.path().join("data").join(DATABASE), "no database at all, but long enough to be read as one")
        .unwrap();
    restore(dir(root.path()), file, true).await.unwrap();
    assert_eq!(mark(root.path()).as_deref(), Some("before"));
}

/// Unpacks an archive, lets `change` edit its entries, and packs them again.
fn forge(file: &Path, change: impl FnOnce(&mut Vec<(Header, String, Vec<u8>)>)) -> PathBuf {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(file).unwrap()));
    let mut entries: Vec<_> = archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let mut body = vec![];
            std::io::Read::read_to_end(&mut entry, &mut body).unwrap();
            (entry.header().clone(), entry.path().unwrap().to_string_lossy().into_owned(), body)
        })
        .collect();
    change(&mut entries);
    let out = file.with_file_name("forged.tar.gz");
    let gzip = flate2::write::GzEncoder::new(fs::File::create(&out).unwrap(), flate2::Compression::fast());
    let mut tar = Builder::new(gzip);
    for (mut header, name, body) in entries {
        header.set_size(body.len() as u64);
        // Written by hand, because the library refuses the names that this test needs.
        let field = &mut header.as_old_mut().name;
        field.fill(0);
        field[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        tar.append(&header, body.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap();
    out
}

fn edit_manifest(entries: &mut [(Header, String, Vec<u8>)], edit: impl FnOnce(&mut serde_json::Value)) {
    let body = &mut entries.iter_mut().find(|e| e.1 == "manifest.json").unwrap().2;
    let mut manifest = serde_json::from_slice(body).unwrap();
    edit(&mut manifest);
    *body = manifest.to_string().into_bytes();
}

#[tokio::test]
async fn refuses_forged_archives_before_any_change() {
    type Entries = Vec<(Header, String, Vec<u8>)>;
    type Change = Box<dyn FnOnce(&mut Entries)>;
    let root = instance();
    let file = saved(root.path(), false).await;
    let extra = |name: &'static str, kind: EntryType| {
        move |entries: &mut Entries| {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(0o600);
            if kind == EntryType::Symlink {
                header.set_link_name("/etc/passwd").unwrap();
            }
            entries.push((header, name.into(), if kind == EntryType::Regular { b"x".to_vec() } else { vec![] }));
        }
    };
    let cases: Vec<(&str, Change)> = vec![
        ("checksum", Box::new(|e| e.iter_mut().find(|e| e.1 == "data/files/ab/one").unwrap().2[0] ^= 1)),
        ("missing", Box::new(|e| e.retain(|e| e.1 != "data/claim-key"))),
        ("does not list", Box::new(extra("data/other-key", EntryType::Regular))),
        ("does not belong", Box::new(extra("data/../../escaped", EntryType::Regular))),
        ("does not belong", Box::new(extra("/data/claim-key", EntryType::Regular))),
        ("link", Box::new(extra("data/files/link", EntryType::Symlink))),
        ("link", Box::new(extra("data/files/hard", EntryType::Link))),
        ("link", Box::new(extra("data/files/device", EntryType::Char))),
        ("twice", Box::new(extra("data/claim-key", EntryType::Regular))),
        ("no manifest", Box::new(|e| e.retain(|e| e.1 != "manifest.json"))),
        ("another program", Box::new(|e| edit_manifest(e, |m| m["format"] = json!("other")))),
        ("Install that version", Box::new(|e| edit_manifest(e, |m| m["version"] = json!("999.0.0")))),
        ("Install that version", Box::new(|e| edit_manifest(e, |m| m["generation"] = json!(999)))),
        ("folders", Box::new(|e| edit_manifest(e, |m| m["trees"] = json!([])))),
    ];
    let before = tree(&root.path().join("data"));
    for (reason, change) in cases {
        let forged = forge(&file, change);
        let e = restore(dir(root.path()), forged, true).await.unwrap_err();
        assert!(e.message.contains(reason), "{reason}: {}", e.message);
        assert_eq!(tree(&root.path().join("data")), before, "{reason}");
    }
    let bytes = fs::read(&file).unwrap();
    let cut = root.path().join("cut.tar.gz");
    fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    assert!(restore(dir(root.path()), cut, true).await.is_err());
    assert_eq!(tree(&root.path().join("data")), before);
    assert!(!root.path().parent().unwrap().join("escaped").exists());
}

#[test]
fn a_failed_swap_is_taken_back() {
    let root = tempfile::tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    for name in ["a", "a.new", "b", "b.new"] {
        fs::write(path(name), name).unwrap();
    }
    let before = tree(root.path());
    let mut swap = Swap::default();
    swap.plan(path("a"), path("a.old"), path("a.new"));
    swap.plan(path("b"), path("no-such-directory/b"), path("b.new"));
    assert!(swap.run().unwrap_err().undone);
    assert_eq!(tree(root.path()), before);
}

#[test]
fn copies_before_another_version_opens_the_data() {
    let root = instance();
    let open = || App::new(Config::load(Some(root.path())).unwrap()).map(drop);
    let auto = root.path().join("data/backups/auto");
    open().unwrap();
    assert!(!auto.exists(), "the same version needs no copy");

    let version = |v: &str, age: f64| {
        let db = rusqlite::Connection::open(root.path().join("data").join(DATABASE)).unwrap();
        let sql = "UPDATE kv SET value=?1, updated_at=?2 WHERE ns='instance' AND key='version'";
        assert_eq!(db.execute(sql, rusqlite::params![v, util::now() - age]).unwrap(), 1);
    };
    let count = || fs::read_dir(&auto).map_or(0, Iterator::count);
    version("0.0.1", 60.0);
    open().unwrap();
    assert_eq!(count(), 1);
    let file = fs::read_dir(&auto).unwrap().next().unwrap().unwrap().path();
    assert!(file.to_string_lossy().ends_with("-from-0.0.1.tar.gz"));
    let to = tempfile::tempdir().unwrap();
    let manifest = archive::read(&file, to.path()).unwrap();
    assert!(manifest.has("data/claim-key") && manifest.trees.is_empty());
    let db = rusqlite::Connection::open(to.path().join("data").join(DATABASE)).unwrap();
    let old: String =
        db.query_row("SELECT value FROM kv WHERE ns='instance' AND key='version'", [], |r| r.get(0)).unwrap();
    assert_eq!(old, "0.0.1", "the copy is from before the update");

    // The start after a failed one does not copy the same data again.
    version("0.0.1", 60.0);
    open().unwrap();
    assert_eq!(count(), 1);
}

#[test]
fn old_copies_go_but_the_newest_stays() {
    let root = tempfile::tempdir().unwrap();
    let days = |n: u64| SystemTime::now() - std::time::Duration::from_secs(n * 86_400);
    let make = |name: &str, age: u64| {
        let file = fs::File::create(root.path().join(format!("crabwire-{name}.tar.gz"))).unwrap();
        file.set_modified(days(age)).unwrap();
    };
    let left = || tree(root.path()).len();
    (0..5).for_each(|n| make(&n.to_string(), n));
    fs::write(root.path().join("notes.txt"), "").unwrap();
    auto::prune(root.path(), 3, 30).unwrap();
    assert_eq!(left(), 3 + 1);
    auto::prune(root.path(), 3, 1).unwrap();
    assert_eq!(left(), 1 + 1, "one is a day old, another two");
    auto::prune(root.path(), 0, 0).unwrap();
    assert_eq!(left(), 1 + 1);
}

#[test]
fn a_running_server_does_not_disturb_the_copy() {
    let root = instance();
    let app = App::new(Config::load(Some(root.path())).unwrap()).unwrap();
    app.store.kv_set("test", "mark", "only in the log so far").unwrap();
    let data = root.path().join("data");
    let out = root.path().join("x.tar.gz");
    archive::write(&Source { data: &data, trees: &TREES, config: vec![] }, &out).unwrap();
    let to = tempfile::tempdir().unwrap();
    archive::read(&out, to.path()).unwrap();
    assert_eq!(mark(to.path()).as_deref(), Some("only in the log so far"));
    assert!(matches!(restore::run(root.path(), true, &out, true), Err(e) if e.message.contains("running")));
}
