//! Manifests that describe how an app's command line lists and prompts its sessions (12.5).

use crate::companion::caps::{
    data,
    shared::{printable, valid_agent},
};
use regex::Regex;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

/// Names that would hide an agent, a capability or a chat platform.
const TAKEN: &[&str] = &[
    // Agents, and names no agent may have.
    "claude",
    "claude-code",
    "chatgpt",
    "codex",
    "gemini",
    "gemini-cli",
    "grok",
    "cursor",
    "opencode",
    "amp",
    "goose",
    "qwen",
    "qwen-code",
    "kiro",
    "kiro-cli",
    "cline",
    "copilot",
    "fx",
    "antigravity",
    "antigravity-cli",
    "agy",
    "droid",
    "omp",
    "muse-code",
    "slack",
    "local",
    "mailbox",
    "agent",
    "auto",
    "admin",
    "config",
    "core",
    "memory",
    "owner",
    // Capabilities.
    "notify",
    "drop",
    "mcp",
    "webhook",
    "hooks",
    "herdr",
    "rex",
    "dsh",
    "ade",
    "happy",
    "muse",
    "acp",
    "pi",
    "imessage", // Chat platforms.
    "discord",
    "telegram",
    "lark",
    "matrix",
    "wechat",
    "github", // Drivers written here.
    "vibe-kanban",
];
const STATES: &[&str] = &["working", "blocked", "idle", "done", "ended", "unknown"];
const HOLES: &[&str] = &["session", "text", "caller", "receipt"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub available: Command,
    pub list: Command,
    pub send: Command,
    pub check: Option<Command>,
    pub wait: Option<Command>,
    pub read: Option<Command>,
    pub caller_env: Option<String>,
    pub caller_error: Option<String>,
    pub caller_session: Option<Command>,
    pub without_caller: Option<Alternative>,
    #[serde(default)]
    pub environment: Vec<String>,
    pub linux_executable: Option<String>,
}

/// How to send when the companion's own session is not known.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alternative {
    pub send: Command,
    /// Replaces the `reply` of `read`.
    pub reply: Option<Reply>,
}

/// A program call. Which fields may be set depends on what it is for.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Command {
    pub argv: Vec<Arg>,
    timeout: Option<f64>,
    /// Paths and the exact values the output must have there.
    pub expect: Map<String, Value>,
    pub output: Option<Format>,
    // `list`
    pub sessions: String,
    pub id: Option<String>,
    pub name: Option<String>,
    pub dir: Option<String>,
    pub state: Option<String>,
    pub states: BTreeMap<String, String>,
    #[serde(rename = "where")]
    pub filter: Map<String, Value>,
    pub present: Vec<String>,
    pub bind: BTreeMap<String, String>,
    // `send`
    pub stdin: Option<String>,
    pub receipt: Option<String>,
    /// Also in `read`.
    pub reply: Option<Reply>,
    // `caller_session`
    pub session: Option<String>,
    /// Seconds, filled in when the manifest is read.
    #[serde(skip)]
    pub seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Json,
    /// One JSON value per line; other lines are left out.
    Lines,
    None,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Arg {
    Plain(String),
    Option(Setting),
}

/// Passed as `<option>=<value>`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub option: String,
    pub value: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Reply {
    Path(String),
    Item(Box<Select>),
}

/// Picks one item of a transcript.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Select {
    items: String,
    text: String,
    #[serde(rename = "match")]
    matching: Map<String, Value>,
    #[serde(default)]
    after: Map<String, Value>,
    #[serde(default)]
    until: Map<String, Value>,
    #[serde(default)]
    first: bool,
}

/// Values of the placeholders of one call.
pub type Holes = BTreeMap<String, String>;

/// What a transcript says about the answer.
#[derive(Debug, PartialEq)]
pub enum Found {
    Text(String),
    NotYet,
    Never,
}

/// The name inside `{name}`, when that is all of `text`.
fn hole(text: &str) -> Option<&str> {
    static HOLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\{([a-z][a-z0-9_]*)\}\z").unwrap());
    Some(HOLE.captures(text)?.get(1)?.as_str())
}

fn fill(text: &str, holes: &Holes) -> Option<String> {
    hole(text).map_or_else(|| Some(text.into()), |name| holes.get(name).cloned())
}

/// Whether every path in `wanted` holds exactly the value given for it.
pub fn holds(document: &Value, wanted: &Map<String, Value>, holes: &Holes) -> bool {
    wanted.iter().all(|(path, value)| {
        let value = value.as_str().and_then(|v| fill(v, holes)).map_or_else(|| value.clone(), Value::String);
        data::at(document, path) == Some(&value)
    })
}

impl Reply {
    pub fn find(&self, document: &Value, holes: &Holes) -> Found {
        let text = match self {
            Self::Path(path) => data::text_at(document, path),
            Self::Item(select) => match select.find(document, holes) {
                Ok(text) => text,
                Err(()) => return Found::Never,
            },
        };
        text.filter(|t| !t.trim().is_empty()).map_or(Found::NotYet, Found::Text)
    }
}

impl Select {
    /// An error means that the turn is over without an answer.
    fn find(&self, document: &Value, holes: &Holes) -> Result<Option<String>, ()> {
        let Some(mut items) = data::at(document, &self.items).and_then(Value::as_array).map(Vec::as_slice) else {
            return Ok(None);
        };
        if !self.after.is_empty() {
            let Some(start) = items.iter().rposition(|i| holds(i, &self.after, holes)) else { return Ok(None) };
            items = &items[start + 1..];
        }
        if !self.until.is_empty() && items.iter().any(|i| holds(i, &self.until, holes)) {
            return Err(());
        }
        let mut matching = items.iter().filter(|i| holds(i, &self.matching, holes));
        let item = if self.first { matching.next() } else { matching.next_back() };
        Ok(item.and_then(|i| data::text_at(i, &self.text)))
    }
}

impl Command {
    /// The program and its arguments; `None` when a placeholder has no value.
    pub fn words(&self, holes: &Holes) -> Option<Vec<String>> {
        let word = |arg: &Arg| match arg {
            Arg::Plain(text) => fill(text, holes),
            Arg::Option(o) => Some(format!("{}={}", o.option, fill(&o.value, holes)?)),
        };
        self.argv.iter().map(word).collect()
    }

    /// Reads the output as this command declares it.
    pub fn parse(&self, stdout: &[u8]) -> Option<Value> {
        match self.output {
            Some(Format::Lines) => {
                let lines = stdout.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok());
                Some(Value::Array(lines.collect()))
            }
            _ => serde_json::from_slice(stdout).ok(),
        }
    }

    pub fn program(&self) -> &str {
        match self.argv.first() {
            Some(Arg::Plain(program)) => program,
            _ => "",
        }
    }

    /// Placeholders in the arguments, each with whether it may be bare.
    fn holes(&self) -> impl Iterator<Item = &str> {
        self.argv.iter().filter_map(|a| hole(a.value()))
    }
}

impl Arg {
    fn value(&self) -> &str {
        match self {
            Self::Plain(text) => text,
            Self::Option(o) => &o.value,
        }
    }
}

/// The fields a kind of command may have next to `argv`, `timeout` and `expect`, and its default and longest
/// time in seconds.
fn rules(kind: &str, answers: bool) -> (&'static [&'static str], f64, f64) {
    const LIST: &[&str] = &["sessions", "id", "name", "dir", "state", "states", "where", "present", "bind", "output"];
    match kind {
        "available" => (&[], 2.0, 3.0),
        "list" => (LIST, 3.0, 3.0),
        "check" => (&[], 2.0, 2.0),
        "send" if answers => (&["stdin", "receipt", "reply", "output"], 120.0, 600.0),
        "send" => (&["stdin", "receipt", "reply", "output"], 3.0, 15.0),
        "wait" => (&[], 3.0, 5.0),
        "read" => (&["reply"], 3.0, 5.0),
        _ => (&["session"], 3.0, 5.0),
    }
}

/// Reads a manifest; an error says what is wrong with it.
pub fn parse(text: &[u8]) -> Result<Manifest, &'static str> {
    let document = data::strict(text).ok_or("It is not JSON, or repeats a key.")?;
    let shape = |document: &Value| -> Option<()> {
        for kind in ["available", "list", "check", "send", "wait", "read", "caller_session"] {
            allowed(kind, document.get(kind))?;
        }
        allowed("send", document.pointer("/without_caller/send"))
    };
    shape(&document).ok_or("A command has a field it cannot have.")?;
    let mut manifest: Manifest = decode(document).ok_or("A field is missing, unknown or has the wrong type.")?;
    manifest.check()?;
    Ok(manifest)
}

fn decode<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

fn allowed(kind: &str, command: Option<&Value>) -> Option<()> {
    let extra = rules(kind, false).0;
    let ok = |k: &String| ["argv", "timeout", "expect"].contains(&k.as_str()) || extra.contains(&k.as_str());
    command.and_then(Value::as_object).is_none_or(|c| c.keys().all(ok)).then_some(())
}

fn valid_variable(name: &str) -> bool {
    let ok = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
    !name.is_empty() && name.bytes().all(ok) && !name.as_bytes()[0].is_ascii_digit() && !name.starts_with("CRABWIRE_")
}

fn valid_program(name: &str) -> bool {
    let bare = !name.contains(['/', '\\']) && !name.starts_with('-');
    !name.is_empty() && printable(name) && hole(name).is_none() && (bare || Path::new(name).is_absolute())
}

impl Manifest {
    fn check(&mut self) -> Result<(), &'static str> {
        let ensure = |ok: bool, problem| if ok { Ok(()) } else { Err(problem) };
        ensure(valid_agent(&self.name), "The name is not valid.")?;
        let variables = || self.environment.iter().chain(&self.caller_env);
        ensure(self.environment.len() <= 8 && variables().all(|v| valid_variable(v)), "A variable name is not valid.")?;
        let message = self.caller_error.as_ref();
        ensure(message.is_none_or(|m| printable(m) && (1..=200).contains(&m.len())), "caller_error is not valid.")?;
        ensure(
            self.caller_env.is_some()
                || (message.is_none() && self.caller_session.is_none() && self.without_caller.is_none()),
            "The caller fields need caller_env.",
        )?;
        ensure(self.linux_executable.as_deref().is_none_or(valid_program), "linux_executable is not valid.")?;
        ensure(self.wait.is_none() || self.read.is_some(), "wait needs read.")?;

        let known_caller = self.caller_env.is_some() && self.caller_error.is_some();
        let bound: BTreeSet<String> = self.list.bind.keys().cloned().collect();
        let receipt = self.send.receipt.is_some();
        let alternative = self.without_caller.as_ref();
        let either = known_caller || (self.caller_env.is_some() && alternative.is_some());
        let set = |names: &[(&str, bool)], bind: bool| -> BTreeSet<String> {
            let names = names.iter().filter(|n| n.1).map(|n| n.0.to_string());
            names.chain(bound.iter().filter(|_| bind).cloned()).collect()
        };
        let sending = set(&[("session", true), ("text", true), ("caller", either)], true);
        let plain = set(&[("session", true), ("text", true), ("caller", known_caller)], true);
        let checking = set(&[("session", true), ("caller", known_caller)], true);
        let after = set(&[("session", true), ("caller", known_caller), ("receipt", receipt)], true);
        let listing = set(&[("caller", known_caller)], false);

        ensure(
            self.list.bind.keys().all(|k| hole(&format!("{{{k}}}")).is_some() && !HOLES.contains(&k.as_str())),
            "A bound name is not valid.",
        )?;
        ensure(self.list.id.is_some(), "list needs id.")?;
        ensure(self.list.states.values().all(|s| STATES.contains(&s.as_str())), "A state is not known.")?;
        ensure(self.list.filter.len() <= 12 && self.list.present.len() <= 12, "list has too many conditions.")?;
        ensure(self.list.output != Some(Format::None), "list needs output.")?;

        self.available.check("available", &BTreeSet::new())?;
        self.list.check("list", &listing)?;
        self.send.check("send", &sending)?;
        self.send.check_text()?;
        self.check.iter_mut().try_for_each(|c| c.check("check", &checking))?;
        self.wait.iter_mut().try_for_each(|c| c.check("wait", &after))?;
        self.caller_session.iter_mut().try_for_each(|c| {
            ensure(c.session.is_some(), "caller_session needs session.")?;
            c.check("caller_session", &BTreeSet::from(["caller".into()]))
        })?;
        let reads = self.read.is_some();
        ensure(!reads || self.send.reply.is_none(), "Only one of send and read can have reply.")?;
        if let Some(read) = &mut self.read {
            read.check("read", &after)?;
            ensure(read.reply.is_some(), "read needs reply.")?;
        }
        if let Some(other) = &mut self.without_caller {
            other.send.check("send", &plain)?;
            other.send.check_text()?;
            ensure(other.reply.is_none() || reads, "without_caller.reply needs read.")?;
            ensure(!receipt || other.send.receipt.is_some(), "Both send commands need a receipt.")?;
        }
        let other = self.without_caller.iter().flat_map(|o| [&o.reply, &o.send.reply]);
        let mut replies = other.chain([&self.send.reply]).chain(self.read.iter().map(|r| &r.reply)).flatten();
        let mut names = after;
        names.insert("text".into());
        ensure(replies.all(|r| r.valid(&names)), "A reply is not valid.")
    }
}

impl Reply {
    fn valid(&self, names: &BTreeSet<String>) -> bool {
        let Self::Item(select) = self else { return true };
        let known = |v: &Value| v.as_str().and_then(hole).is_none_or(|name| names.contains(name));
        !select.matching.is_empty()
            && [&select.matching, &select.after, &select.until].iter().all(|m| m.len() <= 12 && m.values().all(known))
    }
}

impl Command {
    /// Checks what all commands share and fills in the time limit. `names` are the placeholders allowed here.
    fn check(&mut self, kind: &str, names: &BTreeSet<String>) -> Result<(), &'static str> {
        let (_, usual, longest) = rules(kind, self.reply.is_some());
        self.seconds = self.timeout.unwrap_or(usual);
        if !(self.seconds > 0.0 && self.seconds <= longest) {
            return Err("A timeout is not in range.");
        }
        if !(1..=64).contains(&self.argv.len()) || !valid_program(self.program()) {
            return Err("A command needs a program and at most 64 words.");
        }
        if self.expect.len() > 12 {
            return Err("A command can check at most 12 values.");
        }
        // A placeholder is a whole value, so nothing it holds can add words or change others.
        let partial = |text: &str| hole(text).is_none() && names.iter().any(|n| text.contains(&format!("{{{n}}}")));
        if !self.holes().all(|n| names.contains(n)) || self.argv.iter().any(|a| partial(a.value())) {
            return Err("A placeholder is not known here, or is only a part of a word.");
        }
        let option = |o: &str| o.starts_with('-') && o.len() > 1 && !o.contains(['=', '{', ' ']) && printable(o);
        let options =
            self.argv.iter().all(|a| matches!(a, Arg::Plain(_)) || matches!(a, Arg::Option(s) if option(&s.option)));
        options.then_some(()).ok_or("An option name is not valid.")
    }

    /// Checks how a `send` passes the session and the text.
    fn check_text(&self) -> Result<(), &'static str> {
        let count = |name: &str| self.holes().filter(|n| *n == name).count();
        if self.stdin.as_deref().is_some_and(|s| s != "text") {
            return Err("stdin can only be text.");
        }
        if count("session") != 1 || count("text") + usize::from(self.stdin.is_some()) != 1 {
            return Err("send must use the session and the text once each.");
        }
        let is = |arg: &Arg, text: &str| matches!(arg, Arg::Plain(t) if t == text);
        let end = self.argv.iter().position(|a| is(a, "--")).unwrap_or(usize::MAX);
        if self.argv.iter().position(|a| is(a, "{text}")).is_some_and(|at| at < end) {
            return Err("A bare {text} must follow --.");
        }
        if self.output == Some(Format::Lines) {
            return Err("send can only have json or no output.");
        }
        let reads = self.receipt.is_some() || self.reply.is_some() || !self.expect.is_empty();
        if reads && self.output == Some(Format::None) {
            return Err("send needs json output for what it reads.");
        }
        Ok(())
    }
}

/// Whether a user's manifest may have this name.
pub fn free_name(name: &str) -> bool {
    !TAKEN.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "name": "demo",
            "available": {"argv": ["demo", "--version"]},
            "list": {"argv": ["demo", "ls"], "id": "id", "bind": {"pane": "pane"}},
            "send": {"argv": ["demo", "send", "{session}", "--", "{text}"]},
        })
    }

    fn problem(change: impl FnOnce(&mut Value)) -> Option<&'static str> {
        let mut manifest = sample();
        change(&mut manifest);
        parse(manifest.to_string().as_bytes()).err()
    }

    #[test]
    fn commands_are_checked() {
        assert_eq!(problem(|_| {}), None);
        let bad_sends = [
            json!({"argv": ["demo", "{session}", "{text}"]}),
            json!({"argv": ["demo", "{session}", "--", "say {text}"]}),
            json!({"argv": ["demo", "{session}", "{session}", "--", "{text}"]}),
            json!({"argv": ["demo", "{session}"]}),
            json!({"argv": ["demo", "{session}", "--", "{text}"], "stdin": "text"}),
            json!({"argv": ["demo", "{other}", "{session}"], "stdin": "text"}),
            json!({"argv": ["{session}"], "stdin": "text"}),
            json!({"argv": ["./demo", "{session}"], "stdin": "text"}),
            json!({"argv": ["demo", "{session}", "{caller}"], "stdin": "text"}),
            json!({"argv": ["demo", {"option": "to", "value": "{session}"}], "stdin": "text"}),
            json!({"argv": ["demo", "{session}"], "stdin": "text", "timeout": 16}),
            json!({"argv": ["demo", "{session}"], "stdin": "text", "id": "x"}),
            json!({"argv": ["demo", "{session}"], "stdin": "text", "receipt": "id", "output": "none"}),
        ];
        for send in bad_sends {
            assert!(problem(|m| m["send"] = send.clone()).is_some(), "{send}");
        }
        for send in [
            json!({"argv": ["demo", {"option": "--to", "value": "{session}"}, {"option": "--text", "value": "{text}"}]}),
            json!({"argv": ["/opt/demo", "{session}", "{pane}"], "stdin": "text", "timeout": 15}),
            json!({"argv": ["demo", "{session}"], "stdin": "text", "timeout": 600, "reply": "answer"}),
        ] {
            assert_eq!(problem(|m| m["send"] = send.clone()), None, "{send}");
        }
    }

    #[test]
    fn manifests_are_checked() {
        assert!(problem(|m| m["surprise"] = json!(1)).is_some());
        assert!(problem(|m| m["name"] = json!("Bad")).is_some());
        assert!(problem(|m| m["wait"] = json!({"argv": ["demo", "wait"]})).is_some());
        assert!(problem(|m| m["read"] = json!({"argv": ["demo", "log", "{session}"]})).is_some());
        assert!(problem(|m| m["read"] = json!({"argv": ["demo", "log", "{receipt}"], "reply": "x"})).is_some());
        assert!(problem(|m| m["list"]["states"] = json!({"x": "sleeping"})).is_some());
        assert!(problem(|m| m["list"]["bind"] = json!({"text": "x"})).is_some());
        assert!(problem(|m| m["caller_error"] = json!("Run it inside Demo.")).is_some());
        assert!(problem(|m| m["environment"] = json!(["A", "B", "C", "D", "E", "F", "G", "H", "I"])).is_some());
        let many: Map<String, Value> = (0..13).map(|i| (i.to_string(), json!(1))).collect();
        assert!(problem(|m| m["check"] = json!({"argv": ["demo"], "expect": many})).is_some());
        let twice = sample().to_string().replacen('{', r#"{"name":"demo","#, 1);
        assert!(parse(twice.as_bytes()).is_err());
    }

    #[test]
    fn a_reply_is_the_last_match_after_the_prompt() {
        let select = |extra: Value| {
            let mut s =
                json!({"items": "log", "text": "t", "match": {"by": "agent"}, "after": {"by": "me", "t": "{text}"}});
            s.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            decode::<Reply>(s).unwrap()
        };
        let holes = Holes::from([("text".to_string(), "do".to_string())]);
        let log = |items: &[(&str, &str)]| json!({"log": items.iter().map(|(by, t)| json!({"by": by, "t": t})).collect::<Vec<_>>()});
        let done = log(&[("agent", "old"), ("me", "do"), ("agent", "a"), ("agent", "b")]);
        assert_eq!(select(json!({})).find(&done, &holes), Found::Text("b".into()));
        assert_eq!(select(json!({"first": true})).find(&done, &holes), Found::Text("a".into()));
        assert_eq!(select(json!({})).find(&log(&[("agent", "old"), ("me", "do")]), &holes), Found::NotYet);
        assert_eq!(select(json!({})).find(&log(&[("agent", "old")]), &holes), Found::NotYet);
        let mixed = log(&[("me", "do"), ("agent", "a"), ("me", "other")]);
        assert_eq!(select(json!({"until": {"by": "me"}})).find(&mixed, &holes), Found::Never);
        assert!(!holds(&json!({"n": 1}), &Map::from_iter([("n".into(), json!("1"))]), &holes), "types count");
    }
}
