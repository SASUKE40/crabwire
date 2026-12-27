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

#[cfg(unix)]
mod runta {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

    const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/runta.sh");

    fn program(path: &Path, text: &str) {
        fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs the script where there is no Runta CLI. Returns its exit code and all it said.
    fn run(home: &Path, system: &str, machine: &str, checksum: &str) -> (Option<i32>, String) {
        let bin = home.join("fake");
        fs::create_dir_all(home.join("package/bin")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        program(
            &home.join("package/bin/runta"),
            r#"[ "$1" = --version ] || { echo '{"error": {"code": "MISSING_TOKEN"}}'; exit 1; }"#,
        );
        let packed = Command::new("tar").current_dir(home).args(["-czf", "runta.tgz", "package"]).status().unwrap();
        assert!(packed.success());
        program(&bin.join("uname"), &format!("[ \"$1\" = -s ] && echo {system} || echo {machine}"));
        program(&bin.join("sysctl"), "echo 0");
        program(&bin.join("sha512sum"), &format!("echo '{checksum}  -'"));
        program(
            &bin.join("curl"),
            r#"while [ "$1" != -o ]; do shift; done; echo "$3" >>"$HOME/asked"; cp "$HOME/runta.tgz" "$2""#,
        );
        let out = Command::new("sh")
            .arg(SCRIPT)
            .env_clear()
            .env("HOME", home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(said).unwrap())
    }

    /// The checksum in the script for one package.
    fn checksum(package: &str) -> String {
        let script = fs::read_to_string(SCRIPT).unwrap();
        let (_, rest) = script.split_once(&format!("package={package}\n")).unwrap();
        let sum = rest.trim_start().strip_prefix("want=").unwrap().lines().next().unwrap();
        assert!(sum.len() == 128 && sum.bytes().all(|b| b.is_ascii_hexdigit()), "{sum}");
        sum.to_string()
    }

    #[test]
    fn a_missing_cli_is_installed_once() {
        for (system, machine, package) in [
            ("Linux", "x86_64", "runta-linux-x64"),
            ("Linux", "aarch64", "runta-linux-arm64"),
            ("Darwin", "arm64", "runta-darwin-arm64"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let cli = home.path().join(".local/bin/runta");
            for _ in 0..2 {
                // Nobody is signed in and there is no terminal, so it ends there.
                let (code, said) = run(home.path(), system, machine, &checksum(package));
                assert_eq!(code, Some(1), "{said}");
                assert!(said.contains(&format!("sign in with \"{} login\"", cli.display())), "{said}");
                assert!(cli.is_file());
            }
            let asked = fs::read_to_string(home.path().join("asked")).unwrap();
            assert!(asked.starts_with(&format!("https://registry.npmjs.org/{package}/-/{package}-")), "{asked}");
            assert_eq!(asked.lines().count(), 1, "{asked}");
        }
    }

    #[test]
    fn a_cli_with_another_checksum_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let (code, said) = run(home.path(), "Linux", "x86_64", &"0".repeat(128));
        assert_eq!(code, Some(1));
        assert!(said.contains("does not match"), "{said}");
        assert!(!home.path().join(".local/bin/runta").exists());
    }

    #[test]
    fn a_computer_without_a_build_gets_instructions() {
        let home = tempfile::tempdir().unwrap();
        let (code, said) = run(home.path(), "Darwin", "x86_64", "");
        assert_eq!(code, Some(1));
        assert!(said.contains("brew install runta-dev/tap/runta"), "{said}");
        assert!(!home.path().join("asked").exists());
    }
}
