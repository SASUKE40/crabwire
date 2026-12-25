//! Tunnels: `cloudflared` and `tailscale funnel` as child processes.

use crate::{Error, Result, config::env};
use regex::Regex;
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::mpsc,
};

const START_LIMIT: Duration = Duration::from_secs(30);
/// Variables a tunnel program gets. Never keys.
const PASSED: &[&str] =
    &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "TMPDIR", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR"];
/// The same on Windows, where programs cannot open a socket without `SystemRoot`.
const PASSED_ON_WINDOWS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
];

fn passes(name: &str, windows: bool) -> bool {
    if windows { PASSED_ON_WINDOWS.iter().any(|n| n.eq_ignore_ascii_case(name)) } else { PASSED.contains(&name) }
}

pub struct Tunnel {
    pub url: String,
    program: &'static str,
    child: Child,
}

struct Kind {
    program: &'static str,
    args: Vec<String>,
    address: &'static str,
    install: &'static str,
}

fn kind(name: &str, port: u16) -> Kind {
    if name == "tailscale" {
        Kind {
            program: "tailscale",
            args: vec!["funnel".into(), port.to_string()],
            address: r"https://[a-z0-9-]+(?:\.[a-z0-9-]+)*\.ts\.net(?::\d+)?",
            install: "curl -fsSL https://tailscale.com/install.sh | sh",
        }
    } else {
        Kind {
            program: "cloudflared",
            args: ["tunnel", "--no-autoupdate", "--url", &format!("http://localhost:{port}")].map(String::from).into(),
            address: r"https://[a-z0-9]+(?:-[a-z0-9]+)+\.trycloudflare\.com",
            install: if cfg!(target_os = "macos") {
                "brew install cloudflared"
            } else {
                "see https://developers.cloudflare.com/tunnel/downloads/"
            },
        }
    }
}

/// Starts the program and waits for its public address.
pub async fn start(name: &str, port: u16) -> Result<Tunnel> {
    launch(kind(name, port), START_LIMIT).await
}

async fn launch(kind: Kind, limit: Duration) -> Result<Tunnel> {
    let program = kind.program;
    let mut child = Command::new(program)
        .args(&kind.args)
        .env_clear()
        .envs(env::process().into_iter().filter(|(name, _)| passes(name, cfg!(windows))))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::not_found(format!("{program} is not installed. To install it: {}", kind.install))
            }
            _ => Error::conflict(format!("{program} did not start: {e}.")),
        })?;

    let pattern = Regex::new(kind.address).map_err(|e| Error::internal(e.to_string()))?;
    let (found, mut address) = mpsc::channel(1);
    let last = Arc::new(Mutex::new(VecDeque::new()));
    if let Some(out) = child.stdout.take() {
        tokio::spawn(watch(out, pattern.clone(), found.clone(), last.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(watch(err, pattern, found, last.clone()));
    }
    let reason = tokio::select! {
        biased;
        // The channel closes when both outputs end, which means that the program is gone.
        url = address.recv() => match url {
            Some(url) => return Ok(Tunnel { url, program, child }),
            None => format!("{program} ended before it gave an address."),
        },
        _ = tokio::time::sleep(limit) => format!("{program} gave no address within {} seconds.", limit.as_secs()),
    };
    let _ = child.kill().await;
    let said: Vec<String> = last.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    Err(Error::upstream([vec![reason], said].concat().join("\n  ")))
}

/// Reads one output to its end, so that the program never blocks on a full pipe.
async fn watch(
    output: impl AsyncRead + Unpin,
    pattern: Regex,
    found: mpsc::Sender<String>,
    last: Arc<Mutex<VecDeque<String>>>,
) {
    let mut found = Some(found);
    let mut lines = BufReader::new(output).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(sender) = &found
            && let Some(url) = pattern.find(&line)
        {
            let _ = sender.try_send(url.as_str().to_string());
            found = None;
        }
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if last.len() == 5 {
            last.pop_front();
        }
        last.push_back(line);
    }
}

/// Resolves when the program ends by itself; never without a tunnel.
pub async fn ended(tunnel: &mut Option<Tunnel>) -> Error {
    match tunnel {
        Some(t) => {
            let _ = t.child.wait().await;
            Error::upstream(format!("{} ended, so the public address no longer works.", t.program))
        }
        None => std::future::pending().await,
    }
}

pub async fn stop(tunnel: Option<Tunnel>) {
    if let Some(mut t) = tunnel {
        let _ = t.child.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Kind {
        Kind { program: "sh", args: vec!["-c".into(), script.into()], ..kind("cloudflare", 1) }
    }

    #[tokio::test]
    async fn finds_the_address_and_stops_the_child() {
        let script = "echo 'POST https://api.trycloudflare.com/tunnel' >&2; echo '| https://two-words.trycloudflare.com |' >&2; exec sleep 60";
        let t = launch(shell(script), START_LIMIT).await.unwrap();
        assert_eq!(t.url, "https://two-words.trycloudflare.com");
        let pid = t.child.id().unwrap() as i32;
        stop(Some(t)).await;
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    }

    #[tokio::test]
    async fn failures_say_what_happened() {
        let e = launch(shell("echo no network >&2; exit 3"), START_LIMIT).await.err().unwrap();
        assert!(e.message.contains("ended before") && e.message.contains("no network"), "{}", e.message);
        let e = launch(shell("exec sleep 60"), Duration::from_millis(50)).await.err().unwrap();
        assert!(e.message.contains("no address within"));
        let missing = Kind { program: "crabwire-no-such-program", ..kind("tailscale", 1) };
        assert!(launch(missing, START_LIMIT).await.err().unwrap().message.contains("tailscale.com/install"));
    }

    #[tokio::test]
    async fn children_get_basic_variables_only() {
        let script = "env | cut -d= -f1 | grep -v -x -e PWD -e SHLVL -e _ -e OLDPWD | tr '\\n' ' '; exit 1";
        let e = launch(shell(script), START_LIMIT).await.err().unwrap();
        let names: Vec<&str> = e.message.lines().nth(1).unwrap().split_whitespace().collect();
        assert!(names.contains(&"PATH") && names.iter().all(|n| PASSED.contains(n)), "{names:?}");
    }

    #[test]
    fn windows_names_have_any_case() {
        for name in ["Path", "SYSTEMROOT", "SystemRoot", "LocalAppData"] {
            assert!(passes(name, true) && !passes(name, false), "{name}");
        }
        for name in ["CRABWIRE_KEY_OWNER", "DISCORD_BOT_TOKEN"] {
            assert!(!passes(name, true) && !passes(name, false), "{name}");
        }
    }

    #[test]
    fn tailscale_addresses() {
        let re = Regex::new(kind("tailscale", 1).address).unwrap();
        assert_eq!(re.find("https://box.tail1234.ts.net/").unwrap().as_str(), "https://box.tail1234.ts.net");
    }
}
