//! The program itself, and the files that are shipped with it.

use std::{fs, path::Path, process::Command};

#[cfg(unix)]
mod hook {
    use std::{
        io::Write,
        process::{Child, Command, ExitStatus, Stdio},
        time::{Duration, Instant},
    };

    fn start(home: &tempfile::TempDir) -> Child {
        Command::new(env!("CARGO_BIN_EXE_crabwire"))
            .args(["hook", "claude-code"])
            .env("CRABWIRE_COMPANION_HOME", home.path().join("companion"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn end(mut child: Child) -> ExitStatus {
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(15) {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.kill().unwrap();
        panic!("the hook waits for input that never ends");
    }

    #[test]
    fn ends_although_its_input_stays_open() {
        for text in ["", "{\"session_id\": "] {
            let home = tempfile::tempdir().unwrap();
            let mut child = start(&home);
            let mut input = child.stdin.take().unwrap();
            input.write_all(text.as_bytes()).unwrap();
            assert!(end(child).success(), "{text:?}");
        }
    }
}

#[test]
fn every_skill_has_a_readable_header() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/claude-code/skills");
    let mut seen = 0;
    for dir in fs::read_dir(root).unwrap() {
        let dir = dir.unwrap();
        let text = fs::read_to_string(dir.path().join("SKILL.md")).unwrap();
        let header = text.strip_prefix("---\n").and_then(|t| t.split_once("\n---\n")).expect("a header").0;
        let header: serde_json::Value = serde_yaml_ng::from_str(header).unwrap_or_else(|e| panic!("{dir:?}: {e}"));
        assert_eq!(header["name"].as_str(), dir.file_name().to_str());
        assert!(header["description"].as_str().is_some_and(|d| !d.is_empty()));
        seen += 1;
    }
    assert_eq!(seen, 3);
}

#[cfg(unix)]
#[test]
fn the_installer_takes_plain_http_from_this_computer_only() {
    let refusal = |base: &str| {
        let out = Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
            .env("CRABWIRE_BASE_URL", base)
            // Stops an address that is accepted before anything is fetched.
            .env("CRABWIRE_VERSION", "no version")
            .output()
            .unwrap();
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    for base in
        ["http://localhost", "http://localhost:8000/x", "http://127.0.0.1:1", "http://[::1]:80", "https://a.example"]
    {
        assert!(refusal(base).contains("CRABWIRE_VERSION"), "{base}");
    }
    for base in [
        "http://localhost:@evil.example:80",
        "http://localhost:1@evil.example:80",
        "http://127.0.0.1:x@evil.example:80/a",
        "http://[::1]:@evil.example:80",
        "http://localhost.evil.example:80",
        "http://evil.example",
        "http://localhost:",
    ] {
        assert!(refusal(base).contains("must use https"), "{base}");
    }
}
