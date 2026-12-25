//! `up --tunnel runta`: the server runs on <https://runta.com>, not on this computer.

use crate::{Error, Result, config};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncWriteExt, process::Command};

/// The same script that people can pipe into a shell.
const SCRIPT: &str = include_str!("../../../runta.sh");

/// Sets crabwire up in a Runta runtime, or updates it there. Returns the exit code.
pub(super) async fn up(shell: impl AsRef<Path>) -> Result<i32> {
    let shell = shell.as_ref();
    let mut child = Command::new(shell)
        .arg("-s")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| Error::upstream(format!("Could not start {}: {e}. On Windows, use WSL.", shell.display())))?;
    if let Some(mut input) = child.stdin.take() {
        // A shell that stops early closes its input; its exit code says why.
        let _ = input.write_all(SCRIPT.as_bytes()).await;
    }
    Ok(child.wait().await?.code().unwrap_or(1))
}

/// The options that describe a server on this computer mean nothing there.
pub(super) fn check(dir: bool, host: bool, public_url: bool) -> Result<()> {
    if dir || host || public_url {
        return Err(config::error("--tunnel runta takes no --dir, --host or --public-url: the server runs on Runta."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_options_are_refused() {
        assert!(check(false, false, false).is_ok());
        for (dir, host, url) in [(true, false, false), (false, true, false), (false, false, true)] {
            assert_eq!(check(dir, host, url).unwrap_err().status, 400);
        }
    }

    #[tokio::test]
    async fn a_missing_shell_is_an_error() {
        let e = up("/nowhere/sh").await.unwrap_err();
        assert!(e.message.starts_with("Could not start /nowhere/sh"), "{}", e.message);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_shell_gets_the_script_and_its_code_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (shell, copy) = (dir.path().join("sh"), dir.path().join("copy"));
        std::fs::write(&shell, format!("#!/bin/sh\ncat > '{}'\nexit 7\n", copy.display())).unwrap();
        std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(up(&shell).await.unwrap(), 7);
        assert_eq!(std::fs::read_to_string(copy).unwrap(), SCRIPT);
    }
}
