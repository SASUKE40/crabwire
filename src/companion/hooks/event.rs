//! What a local tool tells the companion about one of its sessions (sections 10.2 and 10.3).

use super::memory::Memory;
use crate::companion::{
    client::printable,
    state::{expand_home, home},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::LazyLock;

static NATIVE_SESSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_.:-]{1,128}\z").unwrap());
static SESSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_-][A-Za-z0-9_.-]{0,159}\z").unwrap());
static PANE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Aw[0-9A-HJKMNP-TV-Z]{1,16}:p[0-9A-HJKMNP-TV-Z]{1,16}\z").unwrap());
static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\z").unwrap());

const MAX_ANSWER: usize = 12_000;

/// Desktop apps that run agents: name, variables that hold a label, variables that only show its presence.
const ADES: [(&str, &[&str], &[&str]); 3] = [
    ("conductor", &["CONDUCTOR_WORKSPACE_NAME", "CONDUCTOR_WORKSPACE_PATH"], &[]),
    ("paseo", &["PASEO_WORKTREE_PATH"], &["PASEO_WORKSPACE_ID", "PASEO_TERMINAL_ID", "PASEO_AGENT_ID"]),
    (
        "orca",
        &["ORCA_WORKSPACE_NAME", "ORCA_WORKTREE_PATH"],
        &["ORCA_PANE_KEY", "ORCA_TERMINAL_HANDLE", "ORCA_WORKTREE_ID"],
    ),
];

/// One line on `hooks.sock`. Nothing else of a tool's hook input leaves the hook process.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Event {
    pub harness: String,
    pub session_id: String,
    /// The tool's own event name, or a word of the neutral format.
    pub hook_event_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dir: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub notification_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ade: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pane_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rex_block: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Present but empty marks a turn that no wake asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
}

fn is_native(harness: &str) -> bool {
    ["claude-code", "codex", "antigravity"].contains(&harness)
}

pub fn valid_agent(name: &str) -> bool {
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    (1..=40).contains(&name.len()) && !name.starts_with('-') && name.bytes().all(ok)
}

pub fn valid_session(id: &str) -> bool {
    SESSION.is_match(id) || PANE.is_match(id)
}

impl Event {
    /// Reads a tool's hook input. `argument` is the event name when the tool passes it on the command line; `env`
    /// looks up non-empty variables. `None` for everything the companion has no use for.
    pub fn from_input(
        harness: &str,
        argument: Option<&str>,
        input: &Value,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let text = |key: &str| input[key].as_str().unwrap_or_default();
        let mut event = Self { harness: harness.into(), ..Self::default() };
        let mut folder = text("cwd");
        let mut answer = "";
        if let Some(argument) = argument {
            if argument == "Stop" && input["fullyIdle"] != true {
                return None;
            }
            event.hook_event_name = argument.into();
            event.session_id = text("conversationId").into();
            folder = input["workspacePaths"][0].as_str().unwrap_or_default();
        } else if input["hook_event_name"].is_string() && is_native(harness) {
            event.hook_event_name = text("hook_event_name").into();
            event.session_id = text("session_id").into();
            event.notification_type = text("notification_type").into();
            answer = text("last_assistant_message");
        } else {
            event.hook_event_name = input["event"].as_str()?.into();
            event.session_id = input["session"].as_str()?.into();
            event.name = safe_name(text("name"));
            folder = text("dir");
            answer = text("text");
            if event.hook_event_name == "done" {
                event.conversation = input["conversation"].as_str().map(str::to_string);
            }
        }
        event.dir = safe_name(folder);
        if event.state() == Some("done") && !answer.trim().is_empty() {
            event.text = cut_answer(answer).into();
        }
        event.add_place(env);
        event.valid().then_some(event)
    }

    /// Where the agent runs. Taken from the environment only: a tool's input could name any pane.
    fn add_place(&mut self, env: &dyn Fn(&str) -> Option<String>) {
        self.pane_id = env("HERDR_PANE_ID").filter(|p| PANE.is_match(p)).unwrap_or_default();
        let block = env("REX_BLOCK").map(|b| b.strip_prefix("block:").unwrap_or(&b).to_string());
        self.rex_block = block.filter(|b| UUID.is_match(b)).unwrap_or_default();
        for (ade, labels, signs) in ADES {
            let label = labels.iter().find_map(|name| env(name)).map(|label| safe_name(&label));
            if label.is_none() && !signs.iter().any(|name| env(name).is_some()) {
                continue;
            }
            self.ade = ade.into();
            let candidates = [label.unwrap_or_default(), std::mem::take(&mut self.name), self.dir.clone()];
            self.name = candidates.into_iter().find(|n| !n.is_empty()).unwrap_or_default();
            return;
        }
    }

    /// Checked by the hook process and again by the companion, which does not trust the sender.
    pub fn valid(&self) -> bool {
        let is_memory = self.memory.is_some() && self.harness == "claude-code" && self.hook_event_name == "PostToolUse";
        let session = if is_native(&self.harness) {
            NATIVE_SESSION.is_match(&self.session_id)
        } else {
            valid_session(&self.session_id)
        };
        let done = self.state() == Some("done");
        valid_agent(&self.harness)
            && session
            && (is_memory || (self.state().is_some() && self.memory.is_none()))
            && self.memory.as_ref().is_none_or(Memory::valid)
            && [&self.dir, &self.name].iter().all(|n| **n == safe_name(n))
            && (self.ade.is_empty() || ADES.iter().any(|(ade, _, _)| *ade == self.ade))
            && (self.pane_id.is_empty() || PANE.is_match(&self.pane_id))
            && (self.rex_block.is_empty() || UUID.is_match(&self.rex_block))
            && (done || (self.text.is_empty() && self.conversation.is_none()))
            && cut_answer(&self.text) == self.text
            && self.conversation.as_ref().is_none_or(|c| printable(c) && c.chars().count() <= 200)
    }

    /// `working`, `blocked`, `idle`, `done` or `ended`; `None` for events that say nothing about the session.
    pub fn state(&self) -> Option<&'static str> {
        let event = self.hook_event_name.as_str();
        Some(match (self.harness.as_str(), event) {
            ("claude-code" | "codex" | "antigravity", "SessionStart") => "idle",
            ("claude-code", "StopFailure") | ("codex", "Interrupt") => "idle",
            ("claude-code" | "codex", "UserPromptSubmit" | "PreToolUse") | ("antigravity", "PreInvocation") => {
                "working"
            }
            ("claude-code" | "codex", "PermissionRequest") => "blocked",
            ("claude-code" | "codex" | "antigravity", "Stop") => "done",
            ("claude-code" | "codex", "SessionEnd") => "ended",
            ("claude-code", "Notification") => match self.notification_type.as_str() {
                "permission_prompt" | "elicitation_dialog" | "agent_needs_input" => "blocked",
                "idle_prompt" => "idle",
                _ => return None,
            },
            (_, "start" | "idle") => "idle",
            (_, "working") => "working",
            (_, "blocked") => "blocked",
            (_, "done") => "done",
            (_, "ended") => "ended",
            _ => return None,
        })
    }
}

/// Last component of a path or name, at most 64 characters; empty when it is not safe to show.
pub fn safe_name(path: &str) -> String {
    let last = path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().trim();
    if last == "." || last == ".." || last.contains(':') || !printable(last) {
        return String::new();
    }
    last.chars().take(64).collect::<String>().trim_end().to_string()
}

/// The longest prefix of at most 12 000 characters whose JSON form, without quotes, is at most 12 000 bytes.
pub fn cut_answer(text: &str) -> &str {
    let mut size = 0;
    for (at, c) in text.char_indices() {
        size += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        };
        if size > MAX_ANSWER {
            return &text[..at];
        }
    }
    text
}

/// Claude Code's configuration folder.
pub fn claude_config(env: &dyn Fn(&str) -> Option<String>) -> std::path::PathBuf {
    env("CLAUDE_CONFIG_DIR").map_or_else(|| home().join(".claude"), |dir| expand_home(&dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn no_env(_: &str) -> Option<String> {
        None
    }
    fn read(harness: &str, input: Value) -> Option<Event> {
        Event::from_input(harness, None, &input, &no_env)
    }

    #[test]
    fn native_events_keep_only_listed_fields() {
        let event = read(
            "claude-code",
            json!({"session_id": "abc", "hook_event_name": "Stop", "cwd": "/home/me/work/", "last_assistant_message": "Fixed.",
                   "transcript_path": "/home/me/secret", "prompt": "secret", "pane_id": "w1:p2", "text": "secret"}),
        );
        assert_eq!(
            serde_json::to_value(event.unwrap()).unwrap(),
            json!({"harness": "claude-code", "session_id": "abc", "hook_event_name": "Stop", "dir": "work", "text": "Fixed."})
        );
        let state = |harness: &str, event: &str, kind: &str| {
            let input = json!({"session_id": "s", "hook_event_name": event, "notification_type": kind});
            read(harness, input).and_then(|e| e.state())
        };
        assert_eq!(state("claude-code", "StopFailure", ""), Some("idle"));
        assert_eq!(state("codex", "Interrupt", ""), Some("idle"));
        assert_eq!(state("codex", "StopFailure", ""), None);
        assert_eq!(state("claude-code", "PostToolUse", ""), None);
        assert_eq!(state("claude-code", "Notification", "permission_prompt"), Some("blocked"));
        assert_eq!(state("claude-code", "Notification", "idle_prompt"), Some("idle"));
        assert_eq!(state("claude-code", "Notification", "auth_success"), None);
        assert_eq!(state("codex", "Notification", "idle_prompt"), None);
        assert!(read("claude-code", json!({"session_id": "a b", "hook_event_name": "Stop"})).is_none());
    }

    #[test]
    fn neutral_events() {
        let event = read(
            "amp",
            json!({"event": "done", "session": "T-1", "dir": r"C:\work\repo", "text": "ok", "conversation": ""}),
        );
        let event = event.unwrap();
        assert_eq!((event.state(), event.dir.as_str(), event.text.as_str()), (Some("done"), "repo", "ok"));
        assert_eq!(serde_json::to_value(&event).unwrap()["conversation"], "");
        let working =
            read("amp", json!({"event": "working", "session": "T-1", "text": "x", "conversation": "h"})).unwrap();
        assert_eq!((working.text.as_str(), working.conversation), ("", None));
        assert_eq!(read("amp", json!({"event": "start", "session": "T-1"})).unwrap().state(), Some("idle"));
        assert!(read("amp", json!({"event": "done"})).is_none());
        assert!(read("amp", json!({"event": "paused", "session": "T-1"})).is_none());
        assert!(read("Amp", json!({"event": "done", "session": "T-1"})).is_none());
    }

    #[test]
    fn antigravity_takes_its_event_from_the_command_line() {
        let read = |event: &str, idle: bool| {
            let input = json!({"conversationId": "c1", "workspacePaths": ["/w/app", "/w/b"], "fullyIdle": idle});
            Event::from_input("antigravity", Some(event), &input, &no_env)
        };
        assert_eq!(read("PreInvocation", false).unwrap().state(), Some("working"));
        assert_eq!(read("Stop", true).unwrap().dir, "app");
        assert!(read("Stop", false).is_none());
        assert!(read("Other", true).is_none());
    }

    #[test]
    fn places_come_from_the_environment() {
        let uuid = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let place = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let env = move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            let input = json!({"session_id": "s", "hook_event_name": "Stop", "cwd": "/w/app"});
            Event::from_input("codex", None, &input, &env).unwrap()
        };
        let event = place(&[("HERDR_PANE_ID", "w1:p2"), ("REX_BLOCK", &format!("block:{uuid}"))]);
        assert_eq!((event.pane_id.as_str(), event.rex_block.as_str()), ("w1:p2", uuid));
        assert_eq!(place(&[("REX_BLOCK", uuid)]).rex_block, uuid);
        assert_eq!(place(&[("REX_BLOCK", &uuid.to_uppercase()), ("HERDR_PANE_ID", "x")]), place(&[]));
        let conductor = place(&[("CONDUCTOR_WORKSPACE_PATH", "/c/berlin"), ("ORCA_PANE_KEY", "1")]);
        assert_eq!((conductor.ade.as_str(), conductor.name.as_str()), ("conductor", "berlin"));
        let orca = place(&[("ORCA_PANE_KEY", "1")]);
        assert_eq!((orca.ade.as_str(), orca.name.as_str()), ("orca", "app"));
    }

    #[test]
    fn names_and_answers_are_cut_safely() {
        for (path, want) in [
            ("/a/repo/", "repo"),
            (r"C:\a\repo\", "repo"),
            ("/a/..", ""),
            ("C:", ""),
            ("/a/x\u{202e}y", ""),
            ("", ""),
            ("/", ""),
        ] {
            assert_eq!(safe_name(path), want, "{path}");
        }
        assert_eq!(safe_name(&"\u{e9}".repeat(70)).chars().count(), 64);
        for (unit, each) in [("\u{1f980}", 4), ("\u{1}", 6), ("\"", 2), ("a", 1), ("\u{e9}", 2)] {
            let cut = cut_answer(&unit.repeat(13_000)).to_string();
            assert_eq!(cut.chars().count(), MAX_ANSWER / each);
            assert!(serde_json::to_string(&cut).unwrap().len() - 2 <= MAX_ANSWER);
        }
    }

    #[test]
    fn the_receiver_checks_again() {
        let good = Event {
            harness: "amp".into(),
            session_id: "T-1".into(),
            hook_event_name: "done".into(),
            ..Event::default()
        };
        assert!(good.valid());
        for bad in [
            Event { harness: "../x".into(), ..good.clone() },
            Event { dir: "/etc/passwd".into(), ..good.clone() },
            Event { ade: "other".into(), ..good.clone() },
            Event { rex_block: "block:x".into(), ..good.clone() },
            Event { hook_event_name: "working".into(), text: "x".into(), ..good.clone() },
            Event { text: "\"".repeat(6_001), ..good.clone() },
            Event { conversation: Some("a\nb".into()), ..good },
        ] {
            assert!(!bad.valid(), "{bad:?}");
        }
    }
}
