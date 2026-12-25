use super::*;
use crate::{app::App, config::test_config};
use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
    response::Response,
};
use futures::FutureExt;
use tower::ServiceExt;

struct Fixture {
    app: SharedApp,
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let app = App::for_tests(test_config(json!({"data_dir": dir.path()})));
    Fixture { app, dir }
}

fn agent(name: &str) -> Caller {
    Caller {
        agent: name.into(),
        label: name.into(),
        auth: AuthKind::Key,
        client_id: format!("key:{name}"),
        owner: false,
        trust: Trust::OwnerAgent,
        ..Caller::system("mcp")
    }
}

impl Fixture {
    fn run(&self, who: &Caller, tool: &str, args: Value) -> Result<Value> {
        dispatch(&self.app, who, tool, args)
    }

    fn upload(&self, who: &Caller, name: &str, data: &[u8]) -> String {
        let out = self.run(who, "file_upload", json!({"name": name, "data_base64": util::b64(data)})).unwrap();
        out["file"]["id"].as_str().unwrap().to_string()
    }

    fn on_disk(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("files")).map_or(0, Iterator::count)
    }

    fn sql(&self, sql: &str) {
        self.app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    }

    async fn request(&self, request: Request<Body>) -> Response {
        routes().with_state(self.app.clone()).oneshot(request).await.unwrap()
    }

    async fn get(&self, url: &str) -> Response {
        self.request(Request::get(local(url)).body(Body::empty()).unwrap()).await
    }

    async fn put(&self, url: &str, body: impl Into<Body>) -> (StatusCode, Value) {
        let response = self.request(Request::put(local(url)).body(body.into()).unwrap()).await;
        (response.status(), serde_json::from_slice(&bytes(response).await).unwrap())
    }
}

fn local(url: &str) -> &str {
    url.strip_prefix("https://crabwire.example.com").unwrap()
}

async fn bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()
}

fn code(result: Result<Value>) -> &'static str {
    result.unwrap_err().code
}

#[test]
fn upload_then_read() {
    let f = fixture();
    let who = agent("claude");
    let out = f.run(&who, "file_upload", json!({"name": "hello.txt", "data_base64": "aGVsbG8="})).unwrap();
    let keys: Vec<_> = out["file"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["id", "name", "path", "size", "sha256", "media_type", "expires_at"]);
    assert_eq!(out["file"]["sha256"], util::sha256_hex("hello"));
    let id = out["file"]["id"].as_str().unwrap();
    assert!(id.len() == 26 && id.starts_with("f_"));

    let text = f.run(&who, "file_read", json!({"file": id, "encoding": "text"})).unwrap();
    assert_eq!((&text["text"], &text["next_offset"], &text["eof"]), (&json!("hello"), &json!(5), &json!(true)));
    let part = f.run(&who, "file_read", json!({"file": id, "offset": 1, "length": 3})).unwrap();
    assert_eq!((&part["data_base64"], &part["next_offset"], &part["eof"]), (&json!("ZWxs"), &json!(4), &json!(false)));
    assert_eq!(part["chunk_sha256"], util::sha256_hex("ell"));
    let end = f.run(&who, "file_read", json!({"file": id, "offset": 5})).unwrap();
    assert_eq!((&end["data_base64"], &end["eof"]), (&json!(""), &json!(true)));
    assert!(f.run(&who, "file_read", json!({"file": id, "offset": 6})).is_err());

    let stranger = f.run(&agent("codex"), "file_read", json!({"file": id})).unwrap_err();
    let missing = f.run(&agent("codex"), "file_read", json!({"file": "f_000000000000000000000000"})).unwrap_err();
    assert_eq!((stranger.code, &stranger.message), (missing.code, &missing.message));
    assert!(f.run(&Caller::system("console"), "file_read", json!({"file": id})).is_ok());
}

#[test]
fn text_is_cut_between_characters() {
    let f = fixture();
    let who = agent("claude");
    let id = f.upload(&who, "t.txt", "aé€z".as_bytes());
    let read = |offset: u64, length: u64| {
        f.run(&who, "file_read", json!({"file": id, "encoding": "text", "offset": offset, "length": length}))
    };
    let mut offset = 0;
    let mut seen = vec![];
    loop {
        let out = read(offset, 2).unwrap();
        seen.push(out["text"].as_str().unwrap().to_string());
        offset = out["next_offset"].as_u64().unwrap();
        if out["eof"] == true {
            break;
        }
    }
    assert_eq!(seen, ["a", "é", "€", "z"]);
    assert!(read(2, 2).is_err(), "starts inside a character");
    let binary = f.upload(&who, "b.bin", &[b'a', 0xff, b'b']);
    assert_eq!(code(f.run(&who, "file_read", json!({"file": binary, "encoding": "text"}))), "invalid_request");
    let cut = f.upload(&who, "c.bin", &"é".as_bytes()[..1]);
    assert!(f.run(&who, "file_read", json!({"file": cut, "encoding": "text"})).is_err());
}

#[test]
fn uploads_in_chunks() {
    let f = fixture();
    let who = agent("claude");
    let data: Vec<u8> = (0..(MIB as usize * 2 + 5)).map(|i| (i % 253) as u8).collect();
    let (a, b) = data.split_at(MIB as usize + 100);
    let first = f.run(&who, "file_upload", json!({"data_base64": util::b64(a), "final": false})).unwrap();
    assert_eq!(first["received_bytes"], a.len());
    let id = first["upload"].clone();
    assert!(f.run(&who, "file_read", json!({"file": id})).is_err(), "not finished");
    let other = f.run(&agent("codex"), "file_upload", json!({"data_base64": "", "upload": id, "name": "x"}));
    assert_eq!(code(other), "not_found");
    let sum = util::sha256_hex(&data);
    let nameless = json!({"data_base64": util::b64(b), "upload": id, "sha256": sum});
    assert!(f.run(&who, "file_upload", nameless.clone()).unwrap_err().message.contains("name"));
    let mut named = nameless;
    named["path"] = json!("out\\big.bin");
    let done = f.run(&who, "file_upload", named).unwrap();
    assert_eq!((&done["file"]["name"], &done["file"]["path"]), (&json!("big.bin"), &json!("out/big.bin")));
    assert_eq!((&done["file"]["size"], &done["file"]["sha256"]), (&json!(data.len()), &json!(sum)));
    assert!(read_all(&f.app, id.as_str().unwrap()).unwrap() == data);
}

#[test]
fn a_wrong_hash_leaves_nothing_behind() {
    let f = fixture();
    let args = json!({"name": "a", "data_base64": "aGk=", "sha256": "0".repeat(64)});
    assert_eq!(code(f.run(&agent("claude"), "file_upload", args)), "sha256_mismatch");
    assert_eq!(f.on_disk(), 0);
    assert!(list_all(&f.app, None).unwrap().is_empty());
}

#[test]
fn paths_stay_inside() {
    assert_eq!(clean_path("a\\b//./c.txt").unwrap(), "a/b/c.txt");
    assert_eq!(clean_path("cafe\u{301}").unwrap(), "café");
    let deep = vec!["d"; 33].join("/");
    let long = "x".repeat(256);
    let very_long = vec!["x".repeat(200); 6].join("/");
    for bad in [
        "",
        ".",
        "..",
        "../x",
        "a/../../x",
        "/etc",
        "\\x",
        "C:\\x",
        "c:x",
        "./C:/x",
        ".//C:x",
        ".\\C:\\x",
        "a\nb",
        "a\u{0}",
        &deep,
        &long,
        &very_long,
    ] {
        assert!(clean_path(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn damage_on_disk_is_reported() {
    let f = fixture();
    let who = agent("claude");
    let id = f.upload(&who, "a.txt", b"hello");
    std::fs::write(f.dir.path().join("files").join(&id), b"junk").unwrap();
    assert_eq!(code(f.run(&who, "file_read", json!({"file": id}))), "integrity_failed");
    assert_eq!(read_all(&f.app, &id).unwrap_err().status, 409);
}

#[test]
fn settings_are_checked() {
    let f = fixture();
    let owner = Caller::system("console");
    let all = f.run(&agent("claude"), "files_settings", json!({"max_files": null})).unwrap();
    assert_eq!(
        all.to_string(),
        "{\"max_bundle_bytes\":209715200,\"max_file_bytes\":209715200,\"max_files\":2000,\"retention_days\":30,\"url_ttl_seconds\":300}"
    );
    assert_eq!(code(f.run(&agent("claude"), "files_settings", json!({"max_files": 1}))), "forbidden");
    for bad in [
        json!({"max_files": 0}),
        json!({"retention_days": 3651}),
        json!({"url_ttl_seconds": 29.5}),
        json!({"max_file_bytes": 5}),
    ] {
        assert_eq!(code(f.run(&owner, "files_settings", bad)), "invalid_request");
    }
    let changed = f.run(&owner, "files_settings", json!({"retention_days": 5, "url_ttl_seconds": 60})).unwrap();
    assert_eq!(
        (&changed["retention_days"], &changed["url_ttl_seconds"], &changed["max_files"]),
        (&json!(5), &json!(60), &json!(2000))
    );
}

#[test]
fn limits_and_quota() {
    let f = fixture();
    let who = agent("claude");
    set_settings(
        &f.app,
        &Caller::system("console"),
        json!({"max_file_bytes": MIB, "max_files": 1}).as_object().unwrap(),
    )
    .unwrap();
    let big = json!({"name": "a", "data_base64": util::b64(vec![0; MIB as usize + 1])});
    assert_eq!(code(f.run(&who, "file_upload", big)), "too_large");
    let huge = json!({"name": "a", "data_base64": util::b64(vec![0; INLINE_MAX + 1])});
    assert_eq!(code(f.run(&who, "file_upload", huge)), "too_large");
    f.upload(&who, "a", b"1");
    f.upload(&who, "b", b"2");
    assert_eq!(code(f.run(&who, "file_upload", json!({"name": "c", "data_base64": ""}))), "quota_exceeded");
    f.upload(&agent("codex"), "c", b"");
    assert_eq!(f.on_disk(), 3);
}

fn provenance(trust: Trust) -> Provenance {
    Provenance::of(&Caller { trust, ..agent("codex") })
}

#[test]
fn files_travel_with_a_message() {
    let f = fixture();
    let who = agent("claude");
    let id = f.upload(&who, "a.txt", b"hello");
    let given = [json!({"id": id}), json!({"name": "b.txt", "text": "bbb", "path": "dir/b.txt"})];
    let files = prepare(&f.app, &who, &given).unwrap();
    assert_eq!(summary(&files)[1]["path"], "dir/b.txt");
    assert_eq!(prepare(&f.app, &who, &given[..1]).unwrap_err().code, "conflict", "held by the first message");

    // A failed send: the upload can be used again, the inline file is gone.
    release(&f.app, &files);
    assert_eq!(f.on_disk(), 1);
    let files = prepare(&f.app, &who, &given).unwrap();
    let note = attach(&f.app, "h_1", &files, &provenance(Trust::Agent)).unwrap().unwrap();
    assert!(note.starts_with("[crabwire files: 2 attached, 1 KB. Call files_list with conversation h_1 "), "{note}");
    assert!(!note.contains('\n'));
    assert_eq!(prepare(&f.app, &who, &given[..1]).unwrap_err().code, "conflict");

    let rows = attached(&f.app, &["h_1".into()]).unwrap();
    let record = rows[0].record();
    assert_eq!(
        (&record["id"], &record["conversation"], &record["trust"]),
        (&json!(id), &json!("h_1"), &json!("agent"))
    );
    assert_eq!(record["from"], json!({"label": "codex", "agent": "codex", "origin": "mcp", "trust": "agent"}));
    assert!(record.contains_key("note") && record.contains_key("requester") && record.contains_key("chain"));
    assert_eq!(rows[1].path, "dir/b.txt");
    // The uploader alone no longer decides; participation does, and nobody takes part in this handle.
    assert_eq!(code(f.run(&who, "file_read", json!({"file": id}))), "forbidden");

    let console = list_all(&f.app, Some("h_1")).unwrap();
    assert_eq!(
        (console.len(), &console[0]["status"], &console[0]["uploader"]),
        (2, &json!("attached"), &json!("claude"))
    );
    assert!(list_all(&f.app, Some("h_2")).unwrap().is_empty());

    // Undoing an attachment, as after a delivery that failed late.
    release(&f.app, &files);
    assert!(f.run(&who, "file_read", json!({"file": id})).is_ok());
    assert_eq!(f.on_disk(), 1);
}

#[test]
fn a_bad_file_in_a_message_stores_nothing() {
    let f = fixture();
    let who = agent("claude");
    let good = json!({"name": "a", "text": "x"});
    for bad in [
        json!({"id": "f_1"}),
        json!({"name": "a"}),
        json!({"text": "a"}),
        json!({"name": "a", "text": "x", "base64": "eA=="}),
        json!({"name": "a", "base64": "???"}),
        json!({"name": "../a", "text": "x"}),
        json!({"name": "a", "text": "x".repeat(INLINE_MAX)}),
    ] {
        assert!(prepare(&f.app, &who, &[good.clone(), bad]).is_err());
        assert_eq!(f.on_disk(), 0);
    }
    assert!(prepare(&f.app, &who, &[]).unwrap().is_empty());
    assert_eq!(attach(&f.app, "h_1", &[], &provenance(Trust::Owner)).unwrap(), None);
}

#[test]
fn note_sizes() {
    assert_eq!([0, 1624, 900 << 10].map(file_size), ["1 KB", "2 KB", "900 KB"]);
    assert_eq!(file_size(MIB * 5 / 2), "2.5 MB");
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(io::Cursor::new(vec![]));
    for (name, data) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn tar_of(entries: &[(&str, &[u8], tar::EntryType)]) -> Vec<u8> {
    let mut out = tar::Builder::new(vec![]);
    for (name, data, kind) in entries {
        let mut header = tar::Header::new_gnu();
        // Written raw, because the builder refuses unsafe names.
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_entry_type(*kind);
        header.set_cksum();
        out.append(&header, *data).unwrap();
    }
    out.into_inner().unwrap()
}

#[test]
fn unpacks_zip_and_tar() {
    let f = fixture();
    let who = agent("claude");
    let file = tar::EntryType::Regular;
    let archives = [
        zip_of(&[("docs/", b""), ("docs/a.txt", b"one"), ("b.txt", b"two")]),
        tar_of(&[("./", b"", tar::EntryType::Directory), ("docs/a.txt", b"one", file), ("./b.txt", b"two", file)]),
    ];
    for (i, archive) in archives.iter().enumerate() {
        let out = f.run(&who, "file_upload", json!({"data_base64": util::b64(archive), "unpack": true})).unwrap();
        assert_eq!(
            (&out["count"], &out["files"][0]["path"], &out["files"][0]["name"]),
            (&json!(2), &json!("docs/a.txt"), &json!("a.txt"))
        );
        assert_eq!(read_all(&f.app, out["files"][1]["id"].as_str().unwrap()).unwrap(), b"two");
        assert_eq!(f.on_disk(), 2 * (i + 1), "the archive itself is not kept");
    }
}

#[test]
fn unsafe_archives_are_refused_whole() {
    let f = fixture();
    let who = agent("claude");
    set_settings(&f.app, &Caller::system("console"), json!({"max_bundle_bytes": MIB}).as_object().unwrap()).unwrap();
    let file = tar::EntryType::Regular;
    let mut twins = zip_of(&[("a.txt", b"one"), ("b.txt", b"two")]);
    while let Some(at) = twins.windows(5).position(|w| w == b"b.txt") {
        twins[at] = b'a';
    }
    let mut link = zip_of(&[("a", b"x")]);
    let central = link.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    link[central + 38..central + 42].copy_from_slice(&(0o120777u32 << 16).to_le_bytes());
    let zeros = vec![0; MIB as usize * 2];
    let mut damaged = zip_of(&[("a.txt", b"one")]);
    damaged[35] ^= 0xff;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("traversal", zip_of(&[("ok", b"1"), ("../x", b"2")])),
        ("absolute", tar_of(&[("ok", b"1", file), ("/etc/x", b"2", file)])),
        ("drive letter", zip_of(&[("./C:/x", b"1")])),
        ("same after normalising", zip_of(&[("a/b", b"1"), ("a\\b", b"2")])),
        ("same name twice", twins),
        ("zip link", link),
        ("tar link", tar_of(&[("ok", b"1", file), ("l", b"", tar::EntryType::Symlink)])),
        ("hard link", tar_of(&[("l", b"", tar::EntryType::Link)])),
        ("device", tar_of(&[("d", b"", tar::EntryType::Char)])),
        ("bomb", zip_of(&[("ok", b"1"), ("zeros", &zeros)])),
        ("damaged", damaged),
        ("empty", zip_of(&[])),
        ("not an archive", b"hello".to_vec()),
    ];
    for (what, archive) in cases {
        let out = f.run(&who, "file_upload", json!({"data_base64": util::b64(archive), "unpack": true}));
        assert!(out.is_err(), "{what}");
        assert_eq!(f.on_disk(), 0, "{what}");
        assert!(list_all(&f.app, None).unwrap().is_empty(), "{what}");
    }
}

#[test]
fn bundles() {
    let f = fixture();
    let who = agent("codex");
    for (handle, text) in [("h_1", "one"), ("h_2", "two")] {
        let given = [json!({"name": "a.txt", "text": text}), json!({"name": format!("{handle}.txt"), "text": text})];
        let files = prepare(&f.app, &agent("claude"), &given).unwrap();
        attach(&f.app, handle, &files, &provenance(Trust::External)).unwrap();
    }
    let rows = attached(&f.app, &["h_2".into(), "h_1".into()]).unwrap();
    let want = ["h_1/a.txt", "h_1.txt", "h_2/a.txt", "h_2.txt"];
    let read = |out: &Value| f.run(&who, "file_read", json!({"file": out["file"]["id"]})).unwrap();

    let out = bundle(&f.app, &who, "h_2", &rows, Format::Zip).unwrap();
    assert_eq!((&out["count"], &out["format"], &out["file"]["name"]), (&json!(4), &json!("zip"), &json!("h_2.zip")));
    assert_eq!(out["file"]["media_type"], "application/zip");
    let data = util::b64_decode(read(&out)["data_base64"].as_str().unwrap()).unwrap();
    let mut zip = zip::ZipArchive::new(io::Cursor::new(data)).unwrap();
    assert_eq!(zip.file_names().collect::<Vec<_>>(), want);
    let entry = zip.by_index(2).unwrap();
    assert_eq!(entry.unix_mode().unwrap() & 0o777, 0o644);
    assert_eq!(entry.last_modified().unwrap().year(), 1980);
    assert_eq!(io::read_to_string(entry).unwrap(), "two");

    let out = bundle(&f.app, &who, "h_2", &rows, Format::Tar).unwrap();
    let data = util::b64_decode(read(&out)["data_base64"].as_str().unwrap()).unwrap();
    let mut tar = tar::Archive::new(data.as_slice());
    let names: Vec<_> = tar.entries().unwrap().map(|e| e.unwrap().path().unwrap().display().to_string()).collect();
    assert_eq!(names, want);

    assert_eq!(code(f.run(&agent("claude"), "file_read", json!({"file": out["file"]["id"]}))), "forbidden");
    assert!(bundle(&f.app, &who, "h_3", &[], Format::Zip).is_err());
}

#[test]
fn expiry_and_deletion() {
    let f = fixture();
    let who = agent("claude");
    let (a, b) = (f.upload(&who, "a", b"1"), f.upload(&who, "b", b"2"));
    assert_eq!(code(f.run(&agent("codex"), "file_delete", json!({"file": a}))), "forbidden");
    assert_eq!(f.run(&who, "file_delete", json!({"file": a})).unwrap(), json!({"deleted": a}));
    assert_eq!(f.on_disk(), 1);
    f.sql("UPDATE files SET expires_at=1");
    assert!(f.run(&who, "file_read", json!({"file": b})).is_err());
    expire(&f.app).unwrap();
    assert_eq!(f.on_disk(), 0);

    let kept = f.upload(&who, "c", b"3");
    std::fs::write(f.dir.path().join("files/f_orphan"), b"x").unwrap();
    remove_orphans(&f.app).unwrap();
    assert_eq!(f.on_disk(), 1);
    assert_eq!(read_all(&f.app, &kept).unwrap(), b"3");
}

#[test]
fn provider_files_keep_a_usable_name() {
    let f = fixture();
    let file = store(&f.app, "slack", "../..//re\u{7}port.pdf", Some("application/pdf"), b"%PDF").unwrap();
    assert_eq!((file.name.as_str(), file.media_type.as_deref()), ("report.pdf", Some("application/pdf")));
    assert_eq!(read_all(&f.app, &file.id).unwrap(), b"%PDF");
    assert_eq!(provider_name(".."), "file");
    assert_eq!(provider_name(&"é".repeat(200)).len(), 254);
}

#[tokio::test]
async fn download_links_work_once() {
    let f = fixture();
    let who = agent("claude");
    let id = f.upload(&who, "we\"ird é.txt", b"hello world");
    let link = |who: &Caller| {
        let out = f.run(who, "file_url", json!({"file": id})).unwrap();
        assert_eq!(
            (&out["method"], &out["expires_in"], &out["single_use"]),
            (&json!("GET"), &json!(300), &json!(true))
        );
        out["url"].as_str().unwrap().to_string()
    };
    let url = link(&who);
    let head = f.request(Request::head(local(&url)).body(Body::empty()).unwrap()).await;
    assert_eq!(head.status(), 405, "a preview must not use the link up");
    let response = f.get(&url).await;
    assert_eq!(response.status(), 200);
    let header = |name: &str| response.headers()[name].to_str().unwrap().to_string();
    assert_eq!(header("content-type"), "application/octet-stream");
    assert_eq!(header("content-length"), "11");
    assert_eq!(header("x-crabwire-sha256"), util::sha256_hex("hello world"));
    assert_eq!(header("content-disposition"), "attachment; filename=\"weird .txt\"");
    assert_eq!(header("cache-control"), "no-store");
    assert_eq!(header("referrer-policy"), "no-referrer");
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(bytes(response).await, b"hello world");
    let again = f.get(&url).await;
    assert_eq!(again.status(), 404);
    assert_eq!(serde_json::from_slice::<Value>(&bytes(again).await).unwrap()["error"], "link_closed");

    let ranged = Request::get(local(&link(&who)).to_string()).header("range", "bytes=6-").body(Body::empty()).unwrap();
    let ranged = f.request(ranged).await;
    assert_eq!(
        (ranged.status().as_u16(), &ranged.headers()["content-range"]),
        (206, &"bytes 6-10/11".parse().unwrap())
    );
    assert_eq!(bytes(ranged).await, b"world");

    // A changed signature, another file, another method, an expired link, a revoked key, bytes changed on disk.
    let url = link(&who);
    let other = f.upload(&who, "b", b"b");
    let (start, end) = url.split_at(url.len() - 3);
    for bad in [
        format!("{start}{}", if end == "AAA" { "BBB" } else { "AAA" }),
        url.replace(&format!("/get/{id}"), &format!("/get/{other}")),
        format!("https://crabwire.example.com/files/get/{id}"),
        format!("https://crabwire.example.com/files/get/{id}?t=x.y"),
    ] {
        assert_eq!(f.get(&bad).await.status(), 404);
    }
    assert_eq!(f.put(&url.replace("/get/", "/put/"), "x").await.0, 404);
    let gone = Caller { agent: "gone".into(), client_id: "key:gone".into(), owner: true, ..who.clone() };
    assert_eq!(f.get(&link(&gone)).await.status(), 404);
    assert_eq!(f.get(&url).await.status(), 200, "failed attempts leave the link alone");
    let url = link(&who);
    std::fs::write(f.dir.path().join("files").join(&id), b"junk").unwrap();
    assert_eq!(f.get(&url).await.status(), 409);
}

#[tokio::test]
async fn upload_links() {
    let f = fixture();
    let who = agent("claude");
    let link = |args: Value| {
        let out = f.run(&who, "file_upload_url", args).unwrap();
        assert_eq!(out["method"], "PUT");
        (out["upload"].as_str().unwrap().to_string(), out["url"].as_str().unwrap().to_string())
    };
    let data = vec![9; MIB as usize + 9];
    let (id, url) = link(json!({"name": "big.bin", "size": data.len(), "sha256": util::sha256_hex(&data)}));
    assert!(f.run(&who, "file_read", json!({"file": id})).is_err());
    let (status, out) = f.put(&url, data.clone()).await;
    assert_eq!((status.as_u16(), &out["file"]["id"], &out["file"]["size"]), (200, &json!(id), &json!(data.len())));
    assert!(read_all(&f.app, &id).unwrap() == data);
    assert_eq!(f.put(&url, "again").await.0, 404);

    for (args, body, want) in [
        (json!({"name": "a", "size": 2}), "abc", 413),
        (json!({"name": "a", "size": 4}), "abc", 422),
        (json!({"name": "a", "sha256": "0".repeat(64)}), "abc", 422),
    ] {
        let (_, url) = link(args);
        let (status, out) = f.put(&url, body).await;
        assert_eq!((status.as_u16(), &out["error"]), (want, &json!("upload_refused")));
        assert!(out["detail"].is_string());
        assert_eq!(f.on_disk(), 1);
    }
    let (_, url) = link(json!({"name": "a", "size": 2}));
    let streamed = futures::stream::iter(["ab", "c"].map(Ok::<_, io::Error>));
    assert_eq!(f.put(&url, Body::from_stream(streamed)).await.0, 413);
    let (_, url) = link(json!({"name": "a"}));
    let broken = futures::stream::iter([Ok("ab"), Err(io::Error::other("gone"))]);
    assert_eq!(f.put(&url, Body::from_stream(broken)).await.0, 422);
    assert_eq!(f.on_disk(), 1);
    assert!(f.run(&who, "file_upload_url", json!({"name": "a", "size": 200 * MIB + 1})).is_err());
    assert!(f.run(&who, "file_upload_url", json!({"name": "../a"})).is_err());
}

#[tokio::test]
async fn console_content_and_ranges() {
    let f = fixture();
    let id = f.upload(&agent("claude"), "a.bin", &vec![5; MIB as usize + 1]);
    let get = async |range: Option<&str>| {
        let headers: HeaderMap = range.map(|r| ("range".parse().unwrap(), r.parse().unwrap())).into_iter().collect();
        let response = content(&f.app, &id, &headers).await.unwrap();
        (response.status().as_u16(), bytes(response).await.len())
    };
    let size = MIB as usize + 1;
    assert_eq!(get(None).await, (200, size));
    assert_eq!(get(Some("bytes=0-0")).await, (206, 1));
    assert_eq!(get(Some("bytes=-3")).await, (206, 3));
    assert_eq!(get(Some("bytes=1048570-99999999")).await, (206, 7));
    assert_eq!(get(Some("bytes=1048577-")).await, (416, 0));
    for ignored in ["bytes=5-1", "bytes=0-1,3-4", "items=0-1", "bytes=-"] {
        assert_eq!(get(Some(ignored)).await, (200, size), "{ignored}");
    }
    assert_eq!(content(&f.app, "f_0", &HeaderMap::new()).await.unwrap_err().status, 404);
}

/// Asks until `done`, for work that goes on in another task.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out: {what}");
}

impl Fixture {
    fn limits(&self, changes: Value) {
        set_settings(&self.app, &Caller::system("console"), changes.as_object().unwrap()).unwrap();
    }

    fn count(&self, sql: &str) -> u64 {
        self.app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
    }

    fn put_link(&self, who: &Caller) -> String {
        self.run(who, "file_upload_url", json!({"name": "a"})).unwrap()["url"].as_str().unwrap().into()
    }

    /// Starts a PUT that sends `data` and then keeps the connection open.
    fn open_put(&self, url: &str, data: Vec<u8>) -> tokio::task::JoinHandle<Response> {
        let start = futures::stream::iter([Ok::<_, io::Error>(data)]);
        let body = Body::from_stream(futures::StreamExt::chain(start, futures::stream::pending()));
        let request = Request::put(local(url)).body(body).unwrap();
        tokio::spawn(routes().with_state(self.app.clone()).oneshot(request).map(Result::unwrap))
    }
}

#[tokio::test]
async fn unfinished_uploads_count() {
    let f = fixture();
    let who = agent("claude");
    f.limits(json!({"max_bundle_bytes": MIB}));
    let (first, second) = (f.put_link(&who), f.put_link(&who));
    let open = f.open_put(&first, vec![1; MIB as usize * 3 / 2]);
    until("bytes counted", || f.count("SELECT MAX(size) FROM files") >= MIB * 3 / 2).await;
    assert_eq!(f.put(&second, vec![2; MIB as usize]).await.0, 413);
    let chunk = json!({"name": "b", "data_base64": util::b64(vec![0; MIB as usize]), "final": false});
    assert_eq!(code(f.run(&who, "file_upload", chunk.clone())), "quota_exceeded");

    // The client goes away: nothing of its upload stays.
    open.abort();
    until("upload removed", || f.count("SELECT COUNT(*) FROM files") == 0 && f.on_disk() == 0).await;
    f.run(&who, "file_upload", chunk.clone()).unwrap();
    f.run(&who, "file_upload", chunk.clone()).unwrap();
    assert_eq!(code(f.run(&who, "file_upload", chunk)), "quota_exceeded");
}

#[tokio::test]
async fn an_agent_has_few_uploads_at_once() {
    let f = fixture();
    let who = agent("claude");
    let open: Vec<_> = (0..8).map(|_| f.open_put(&f.put_link(&who), vec![1])).collect();
    until("all running", || f.count("SELECT COUNT(*) FROM files WHERE size>0") == 8).await;
    let url = f.put_link(&who);
    assert_eq!(f.put(&url, "x").await.0, 429);
    assert_eq!(f.put(&f.put_link(&agent("codex")), "x").await.0, 200);
    open.iter().for_each(tokio::task::JoinHandle::abort);
    until("uploads gone", || f.on_disk() == 1).await;
    assert_eq!(f.put(&url, "x").await.0, 200, "the refusal leaves the link usable");
}

#[tokio::test]
async fn a_silent_upload_ends() {
    let f = fixture();
    let url = f.put_link(&agent("claude"));
    let open = f.open_put(&url, vec![1]);
    until("running", || f.count("SELECT COUNT(*) FROM files WHERE size>0") == 1).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    assert_eq!(open.await.unwrap().status(), 422);
    assert_eq!(f.on_disk(), 0);
}

#[test]
fn archives_with_too_many_entries_are_refused() {
    let f = fixture();
    let who = agent("claude");
    let unpack = |data: &[u8]| f.run(&who, "file_upload", json!({"data_base64": util::b64(data), "unpack": true}));

    // One entry, and a zip64 end record that announces three million.
    let mut zip = zip_of(&[(&"a".repeat(3000), &vec![1; 4 << 20])]);
    let end = zip.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
    let start = zip.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap() as u64;
    let tail = zip.split_off(end);
    let mut record = b"PK\x06\x06".to_vec();
    record.extend(44u64.to_le_bytes());
    record.extend([45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    for n in [3_000_000, 3_000_000, end as u64 - start, start] {
        record.extend(n.to_le_bytes());
    }
    record.extend(b"PK\x06\x07\0\0\0\0");
    record.extend((end as u64).to_le_bytes());
    record.extend(1u32.to_le_bytes());
    zip.extend(record);
    zip.extend(&tail);
    let at = zip.len() - tail.len();
    zip[at + 8..at + 20].fill(0xff);
    assert_eq!(unpack(&zip).unwrap_err().status, 413);

    f.limits(json!({"max_files": 1}));
    let names: Vec<_> = (0..3).map(|n| format!("d{n}/")).collect();
    let mut entries: Vec<_> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
    entries.insert(0, ("a", b"1"));
    let kind = |name: &str| if name == "a" { tar::EntryType::Regular } else { tar::EntryType::Directory };
    let as_tar: Vec<_> = entries.iter().map(|(name, data)| (*name, *data, kind(name))).collect();
    for archive in [zip_of(&entries), tar_of(&as_tar)] {
        assert_eq!(unpack(&archive).unwrap_err().status, 413);
    }
    assert_eq!(f.on_disk(), 0);
}

#[test]
fn bundles_stay_what_they_are() {
    let f = fixture();
    let who = agent("claude");
    for (at, trust) in [Trust::Agent, Trust::External].into_iter().enumerate() {
        let files = prepare(&f.app, &who, &[json!({"name": format!("{at}.txt"), "text": "x"})]).unwrap();
        attach(&f.app, "h_1", &files, &provenance(trust)).unwrap();
    }
    let rows = attached(&f.app, &["h_1".into()]).unwrap();
    let out = bundle(&f.app, &who, "h_1", &rows, Format::Zip).unwrap();
    let id = &out["file"]["id"];
    let trust = || f.app.store.with(|c| Row::select(c, id.as_str().unwrap())).unwrap().unwrap().provenance;
    assert_eq!(trust(), json!({"trust": "external"}));
    assert!(prepare(&f.app, &who, &[json!({"id": id}), json!({"id": "f_1"})]).unwrap_err().message.contains("bundle"));
    assert_eq!(trust(), json!({"trust": "external"}));
    f.run(&who, "file_read", json!({"file": id})).unwrap();
    assert!(access::in_third_party_window(&f.app, "claude"));
}

#[test]
fn a_forward_does_not_share_the_first_files() {
    let f = fixture();
    let (claude, codex, kiro) = (agent("claude"), agent("codex"), agent("kiro"));
    let mail = |handle: &str, from: &str, to: &str, forward_of: Option<&str>, in_reply_to: Option<&str>| {
        let c = conversations::Conversation {
            handle: handle.into(),
            owner: to.into(),
            destination: conversations::MAILBOX.into(),
            ref_: Some(from.into()),
            status: "delivered".into(),
            root: Some("h_1".into()),
            forward_of: forward_of.map(Into::into),
            in_reply_to: in_reply_to.map(Into::into),
            from: json!({"kind": "agent"}),
            ..Default::default()
        };
        conversations::create(&f.app, c).unwrap();
    };
    mail("h_1", "claude", "codex", None, None);
    mail("h_2", "codex", "claude", None, Some("h_1"));
    mail("h_3", "codex", "kiro", Some("h_1"), None);
    mail("h_4", "kiro", "codex", None, Some("h_3"));
    let mut ids = vec![];
    for handle in ["h_1", "h_3"] {
        let files = prepare(&f.app, &claude, &[json!({"name": format!("{handle}.txt"), "text": "x"})]).unwrap();
        attach(&f.app, handle, &files, &provenance(Trust::OwnerAgent)).unwrap();
        ids.push(files[0].id.clone());
    }
    let names = |who: &Caller, handle: &str| {
        let out = f.run(who, "files_list", json!({"conversation": handle})).unwrap();
        out["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    for handle in ["h_3", "h_4"] {
        assert_eq!(names(&kiro, handle), ["h_3.txt"], "{handle}");
        assert_eq!(f.run(&kiro, "files_bundle", json!({"conversation": handle})).unwrap()["count"], 1);
    }
    assert_eq!(code(f.run(&kiro, "file_read", json!({"file": ids[0]}))), "forbidden");
    assert!(f.run(&kiro, "file_read", json!({"file": ids[1]})).is_ok());
    for who in [&claude, &codex] {
        assert_eq!(names(who, "h_2"), ["h_1.txt"]);
        assert!(f.run(who, "file_read", json!({"file": ids[0]})).is_ok());
    }
}
