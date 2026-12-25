//! Hook command, hook socket and hook installation into local tools (section 10).
//!
//! The forwarding forms run inside other programs' hooks: they print nothing and always succeed.

use crate::Result;

mod event;
mod install;
mod memory;
#[cfg(unix)]
pub mod socket;

pub use event::cut_answer;

const USAGE: &str = "\
Usage: crabwire hook NAME                        forward one JSON event from standard input
       crabwire hook antigravity EVENT           forward SessionStart, PreInvocation or Stop
       crabwire hook NAME --wakes SESSION        print messages for a session as they arrive
       crabwire hook amp|antigravity|openclaw --install-plugin

NAME is claude-code, codex, antigravity or the name of another agent. Other agents send
{\"event\":\"start|working|blocked|idle|done|ended\",\"session\":\"ID\",\"name\":\"\",\"dir\":\"\",\"text\":\"\",\"conversation\":\"\"}.
";

pub async fn run(args: Vec<String>) -> Result<i32> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        ["-h" | "--help", ..] | [_, "-h" | "--help"] => print!("{USAGE}"),
        [name @ ("amp" | "antigravity" | "openclaw"), "--install-plugin"] => return install::plugin(name).await,
        #[cfg(unix)]
        _ => {
            // An interrupt ends the hook as quietly as everything else.
            tokio::select! {
                _ = forward::run(&words) => {}
                () = super::client::terminated() => {}
            }
        }
        #[cfg(not(unix))]
        _ => {}
    }
    Ok(0)
}

#[cfg(unix)]
mod forward {
    use super::{event::Event, event::valid_agent, event::valid_session, memory::Memory, socket};
    use crate::companion::state;
    use serde_json::Value;
    use std::{path::Path, time::Duration};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

    const MAX_INPUT: usize = 1024 * 1024;
    const SILENCE: Duration = Duration::from_secs(2);

    pub async fn run(words: &[&str]) -> Option<()> {
        let dir = state::default_dir();
        let (name, event) = match *words {
            [name, "--wakes", session] => return print_wakes(&dir, name, session).await,
            ["antigravity", event @ ("SessionStart" | "PreInvocation" | "Stop")] => ("antigravity", Some(event)),
            [name] if name != "antigravity" && valid_agent(name) => (name, None),
            _ => return None,
        };
        let input = read_input(&mut tokio::io::stdin()).await?;
        let event = read_event(&dir, name, event, &input, &env)?;
        socket::send(&dir, &event).await
    }

    fn env(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }

    pub fn read_event(
        dir: &Path,
        name: &str,
        argument: Option<&str>,
        input: &Value,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Event> {
        if name != "claude-code" || input["hook_event_name"] != "PostToolUse" {
            return Event::from_input(name, argument, input, env);
        }
        let memory = Memory::from_input(input, env)?;
        state::load(dir).ok()??.memory_sync.then_some(())?;
        let event = Event {
            harness: name.into(),
            session_id: input["session_id"].as_str()?.into(),
            hook_event_name: "PostToolUse".into(),
            dir: super::event::safe_name(input["cwd"].as_str().unwrap_or_default()),
            memory: Some(memory),
            ..Event::default()
        };
        event.valid().then_some(event)
    }

    /// One JSON object. Some tools leave the pipe open, so a complete object counts without the end of input.
    pub async fn read_input(input: &mut (impl AsyncRead + Unpin)) -> Option<Value> {
        let mut bytes = vec![];
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let read = tokio::time::timeout(SILENCE, input.read(&mut chunk)).await.ok()?.ok()?;
            bytes.extend_from_slice(&chunk[..read]);
            if bytes.len() > MAX_INPUT {
                return None;
            }
            let complete = bytes.trim_ascii_end().ends_with(b"}");
            let value = complete.then(|| serde_json::from_slice::<Value>(&bytes).ok()).flatten();
            if value.is_some() || read == 0 {
                return value.filter(Value::is_object);
            }
        }
    }

    /// Copies wakes to standard output until the companion closes, the reader is gone or the parent has ended.
    async fn print_wakes(dir: &Path, name: &str, session: &str) -> Option<()> {
        if !valid_agent(name) || !valid_session(session) {
            return None;
        }
        let parent = std::os::unix::process::parent_id();
        let mut stream = socket::subscribe(dir, name, session).await?;
        let mut out = tokio::io::stdout();
        let mut chunk = vec![0; 8192];
        let mut check = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                read = stream.read(&mut chunk) => {
                    let read = read.ok().filter(|n| *n > 0)?;
                    out.write_all(&chunk[..read]).await.ok()?;
                    out.flush().await.ok()?;
                }
                _ = check.tick() => {
                    if std::os::unix::process::parent_id() != parent {
                        return None;
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[tokio::test]
        async fn input_ends_with_a_complete_object() {
            let (mut tool, mut hook) = tokio::io::duplex(64);
            let feed = tokio::spawn(async move {
                for part in ["{\"a\":{\"b\":1}", ",\"c\":\"h\u{e9}\"", "} \n"] {
                    tool.write_all(part.as_bytes()).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                tool
            });
            let value = tokio::time::timeout(Duration::from_secs(1), read_input(&mut hook)).await.unwrap();
            assert_eq!(value.unwrap(), json!({"a": {"b": 1}, "c": "h\u{e9}"}));
            drop(feed.await);
        }

        #[tokio::test]
        async fn bad_input_is_ignored() {
            for bad in [&b"[1]"[..], b"{\"a\":", b"{\"a\":\"\xff\"}", b"", b"{} x"] {
                assert!(read_input(&mut { bad }).await.is_none());
            }
            let object = |len: usize| [b"{\"a\":\"", vec![b'x'; len - 8].as_slice(), b"\"}"].concat();
            assert!(read_input(&mut &object(MAX_INPUT)[..]).await.is_some());
            assert!(read_input(&mut &object(MAX_INPUT + 1)[..]).await.is_none());
        }

        #[tokio::test]
        async fn a_silent_pipe_gives_up() {
            let (mut tool, mut hook) = tokio::io::duplex(64);
            tool.write_all(b"{\"a\":").await.unwrap();
            let started = std::time::Instant::now();
            assert!(read_input(&mut hook).await.is_none());
            assert!(started.elapsed() >= SILENCE && started.elapsed() < SILENCE * 2);
        }

        #[test]
        fn memory_needs_a_pairing_that_allows_it() {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("claude");
            let folder = config.join("projects/p/memory");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("a.md"), "x").unwrap();
            let input = json!({"session_id": "s", "hook_event_name": "PostToolUse", "tool_name": "Edit", "cwd": "/w/app",
                               "tool_input": {"file_path": folder.join("a.md")}});
            let env = |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| config.to_string_lossy().into_owned());
            let dir = root.path().join("crabwire");
            assert!(read_event(&dir, "claude-code", None, &input, &env).is_none());
            let mut pairing = state::sample("https://crabwire.example.com");
            state::save(&dir, &pairing).unwrap();
            let event = read_event(&dir, "claude-code", None, &input, &env).unwrap();
            assert_eq!((event.dir.as_str(), event.memory.unwrap().path.as_str()), ("app", "p/a.md"));
            state::clear(&dir, &pairing).unwrap();
            pairing.memory_sync = false;
            state::save(&dir, &pairing).unwrap();
            assert!(read_event(&dir, "claude-code", None, &input, &env).is_none());
        }
    }
}
