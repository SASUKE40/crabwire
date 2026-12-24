//! Which capabilities this computer can offer, and how they are declared (sections 1, 2.1 and 4).

use super::{printable, runner::Event};
use crate::{
    Error, Result,
    companion::{
        caps::{self, Capability, Ctx},
        state::Pairing,
    },
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, LazyLock},
};
use tokio::sync::mpsc;
use url::Url;

/// Choices of `--cap`.
pub const IDS: [&str; 16] = [
    "notify", "drop", "mcp", "hooks", "herdr", "rex", "codex", "opencode", "dsh", "ade", "happy", "muse", "acp", "pi",
    "webhook", "imessage",
];
const ACP_PROGRAMS: [&str; 6] = ["agy", "kiro-cli", "cline", "copilot", "fx", "gemini"];
const PI_PROGRAMS: [&str; 2] = ["pi", "omp"];

static SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z][a-z0-9_-]{0,31}$").unwrap());
static MCP_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9_-]{0,47}$").unwrap());

/// Choices the owner of the device makes while pairing.
pub struct Choices {
    pub enabled: Vec<String>,
    pub drop_dir: String,
    pub mcp_servers: Vec<String>,
    pub memory_sync: bool,
}

impl From<&Pairing> for Choices {
    fn from(pairing: &Pairing) -> Self {
        Self {
            enabled: pairing.enabled_caps.clone(),
            drop_dir: pairing.drop_dir.clone(),
            mcp_servers: pairing.mcp_servers.clone(),
            memory_sync: pairing.memory_sync,
        }
    }
}

impl Choices {
    fn settings(&self, id: &str) -> Value {
        match id {
            "drop" => json!({"drop_dir": self.drop_dir}),
            "mcp" => json!({"mcp_servers": self.mcp_servers}),
            "hooks" => json!({"memory_sync": self.memory_sync}),
            _ => json!({}),
        }
    }

    /// What was asked for plus what is on by default here, without repeats.
    fn ids(&self) -> Vec<String> {
        let mut ids = self.enabled.clone();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let on_path = |names: &[&str]| names.iter().any(|name| find_program(name).is_some());
            ids.extend(on_path(&ACP_PROGRAMS).then(|| "acp".to_string()));
            ids.extend(on_path(&PI_PROGRAMS).then(|| "pi".to_string()));
        }
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        ids
    }
}

/// A capability that is ready to run.
pub struct Enabled {
    pub cap: Arc<dyn Capability>,
    pub ctx: Ctx,
    declared: Value,
}

impl Enabled {
    pub fn new(cap: Arc<dyn Capability>, ctx: Ctx, manifest: &Value) -> Option<Self> {
        let declared = declare(cap.name(), manifest)?;
        Some(Self { cap, ctx, declared })
    }
    pub fn id(&self) -> &'static str {
        self.cap.name()
    }
    pub fn title(&self) -> &str {
        self.declared["title"].as_str().unwrap_or_default()
    }
    pub fn has_action(&self, name: &str) -> bool {
        self.declared["actions"].as_array().is_some_and(|actions| actions.iter().any(|a| a["name"] == name))
    }
}

#[derive(Default)]
pub struct Probe {
    pub enabled: Vec<Enabled>,
    /// One sentence per capability that is missing something.
    pub reasons: Vec<String>,
}

impl Probe {
    /// `after_install`: the background app gets its permissions later, so what lacks only them is declared.
    pub async fn run(choices: &Choices, dir: &Path, emit: &mpsc::Sender<Event>, after_install: bool) -> Self {
        Self::with(caps::all(), choices, dir, emit, after_install).await
    }

    async fn with(
        caps: Vec<Arc<dyn Capability>>,
        choices: &Choices,
        dir: &Path,
        emit: &mpsc::Sender<Event>,
        after_install: bool,
    ) -> Self {
        let mut probe = Self::default();
        for id in choices.ids() {
            let Some(cap) = caps.iter().find(|c| c.name() == id).cloned() else {
                probe.reasons.push(format!("{id}: not supported by this version."));
                continue;
            };
            let ctx = Ctx { dir: dir.into(), settings: choices.settings(&id), emit: emit.clone() };
            let enabled = match cap.manifest(&ctx).await {
                Some(manifest) => Enabled::new(cap.clone(), ctx.clone(), &manifest),
                None => None,
            };
            let reason = cap.unavailable(&ctx).await.filter(|m| printable(m)).map(|m| format!("{id}: {m}"));
            let blocked = reason.is_some() && !after_install;
            match (enabled, reason) {
                (Some(enabled), None) => probe.enabled.push(enabled),
                (Some(enabled), Some(reason)) => {
                    probe.reasons.push(reason);
                    probe.enabled.extend((!blocked).then_some(enabled));
                }
                (None, reason) => {
                    probe.reasons.push(reason.unwrap_or_else(|| format!("{id}: not available on this computer.")));
                }
            }
        }
        probe
    }

    pub fn declaration(&self, name: &str) -> Value {
        let platform = match std::env::consts::OS {
            "" => "unknown",
            "macos" => "darwin",
            os => os,
        };
        let capabilities: Vec<&Value> = self.enabled.iter().map(|e| &e.declared).collect();
        json!({"name": name, "platform": platform, "capabilities": capabilities})
    }
}

/// Turns a manifest into the wire form. `None` when it breaks a limit of the server.
fn declare(id: &str, manifest: &Value) -> Option<Value> {
    let text = |value: &Value, max: usize| {
        value.as_str().filter(|s| printable(s) && s.chars().count() <= max).map(str::to_string)
    };
    let actions = manifest["actions"].as_object()?;
    let actions: Option<Vec<Value>> = actions
        .iter()
        .map(|(name, action)| {
            let schema = action.get("schema").filter(|s| s.is_object()).cloned();
            let described = text(&action["description"], 240)?;
            let schema = schema.unwrap_or_else(|| json!({"type": "object"}));
            SLUG.is_match(name).then(|| json!({"name": name, "description": described, "schema": schema}))
        })
        .collect();
    let actions = actions.filter(|a| a.len() <= 32)?;
    let version = text(&manifest["version"], 32).unwrap_or_else(|| if id == "codex" { "1.0.0" } else { "1" }.into());
    let title = text(&manifest["title"], 80).filter(|t| !t.is_empty())?;
    SLUG.is_match(id).then(|| json!({"id": id, "version": version, "title": title, "actions": actions}))
}

pub fn find_program(name: &str) -> Option<std::path::PathBuf> {
    let suffixes: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| suffixes.iter().map(move |s| dir.join(format!("{name}{s}"))))
        .find(|file| is_executable(file))
}

fn is_executable(file: &Path) -> bool {
    let Ok(meta) = file.metadata() else { return false };
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::mode(&meta) & 0o111 == 0 {
        return false;
    }
    meta.is_file()
}

/// Checks `NAME=COMMAND` and `NAME=URL` specs before anything is asked or sent. The error never repeats them.
pub fn check_mcp(specs: &[String]) -> Result<()> {
    let mut names = HashSet::new();
    let ok = specs.len() <= 16
        && json!(specs).to_string().len() <= 32 * 1024
        && specs.iter().all(|spec| {
            spec.split_once('=')
                .is_some_and(|(name, target)| MCP_NAME.is_match(name) && names.insert(name) && mcp_target(target))
        });
    if ok {
        return Ok(());
    }
    Err(Error::new(
        422,
        "invalid_mcp",
        "give each --mcp as NAME=COMMAND or NAME=http://localhost:PORT/PATH, with unique names",
    ))
}

fn mcp_target(target: &str) -> bool {
    if target.contains('\0') {
        return false;
    }
    let scheme = target.split_once("://").map(|(s, _)| s).filter(|s| s.bytes().all(|b| b.is_ascii_alphabetic()));
    if scheme.is_none() {
        let words = shlex::split(target).unwrap_or_default();
        let native = |p: &str| p.to_ascii_lowercase().ends_with(".exe") || p.to_ascii_lowercase().ends_with(".com");
        return words.first().is_some_and(|program| !program.is_empty() && (!cfg!(windows) || native(program)));
    }
    let bad = |c: char| c == '\\' || c == '#' || c.is_whitespace() || c.is_control();
    let Ok(url) = Url::parse(target) else { return false };
    let authority = target.split(['/', '?']).nth(2).unwrap_or_default();
    // The host must be typed as one of three names: `127.1` parses to the same address but is refused.
    let host =
        authority.rsplit_once(':').filter(|(h, _)| !h.ends_with(':') && !h.is_empty()).map_or(authority, |(h, _)| h);
    let host = if authority.ends_with(']') { authority } else { host };
    url.scheme() == "http"
        && !target.contains(bad)
        && ["localhost", "127.0.0.1", "[::1]"].iter().any(|h| host.eq_ignore_ascii_case(h))
        && url.port() != Some(0)
}

/// Server names for `status`; never the command or the URL.
pub fn mcp_names(specs: &[String]) -> impl Iterator<Item = &str> {
    specs.iter().filter_map(|spec| Some(spec.split_once('=')?.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_specs() {
        let check = |spec: &str| check_mcp(&[spec.to_string()]);
        for good in [
            "notes=notes-mcp --db 'my file'",
            "web=http://localhost:3000/mcp",
            "a=http://127.0.0.1/",
            "b=http://[::1]:80/x",
            "c=http://[::1]",
        ] {
            assert!(check(good).is_ok(), "{good}");
        }
        for bad in [
            "notes",
            "=cmd",
            "no tes=cmd",
            "a=",
            "a='open",
            "a=https://localhost/",
            "a=http://127.0.0.2/",
            "a=http://127.1/",
            "a=http://localhost.example/",
            "a=http://user@localhost/",
            "a=http://localhost:0/",
            "a=http://localhost/#x",
            "a=http://[::ffff:127.0.0.1]/",
            "a=ftp://localhost/",
        ] {
            let error = check(bad).unwrap_err();
            assert!(!error.message.contains(bad), "{bad}");
        }
        assert!(check_mcp(&["a=x".into(), "a=y".into()]).is_err());
        assert!(check_mcp(&(0..17).map(|i| format!("s{i}=x")).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn declarations_follow_the_server_limits() {
        let manifest = json!({"title": "Notifications", "actions": {"show": {"description": "Show one."}}});
        assert_eq!(
            declare("notify", &manifest).unwrap(),
            json!({"id": "notify", "version": "1", "title": "Notifications",
                   "actions": [{"name": "show", "description": "Show one.", "schema": {"type": "object"}}]})
        );
        assert_eq!(declare("codex", &manifest).unwrap()["version"], "1.0.0");
        assert!(declare("notify", &json!({"title": "a\nb", "actions": {}})).is_none());
        assert!(declare("notify", &json!({"title": "a", "actions": {"Bad Name": {"description": ""}}})).is_none());
    }

    #[tokio::test]
    async fn unavailable_capabilities_are_left_out_with_a_reason() {
        let (emit, _events) = mpsc::channel(1);
        let choices = Choices {
            enabled: vec!["notify".into(), "notify".into(), "future".into()],
            drop_dir: "/x".into(),
            mcp_servers: vec![],
            memory_sync: true,
        };
        let probe = Probe::with(vec![], &choices, Path::new("/x"), &emit, true).await;
        assert!(probe.enabled.is_empty());
        assert!(probe.reasons.iter().filter(|r| r.starts_with("notify:")).count() == 1);
        assert!(probe.reasons.iter().any(|r| r.starts_with("future:")));
    }
}
