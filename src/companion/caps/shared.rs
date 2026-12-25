//! Behaviour common to all session capabilities (section 9): reports, wakes, replies and prompt arguments.

use super::{Ctx, HookBus, Host, exact_args, fail};
use crate::{Error, Result, util};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;

pub const WAKE_TTL: Duration = Duration::from_secs(30 * 60);
const RESEND: Duration = Duration::from_secs(6 * 3600);
const SETTLE: Duration = Duration::from_secs(1);
const REPLY_LIMIT: usize = 12_000;
pub const TEXT_LIMIT: usize = 60_000;

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One session as reported to the server.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub harness: String,
    pub session: String,
    pub agent: String,
    pub name: String,
    pub dir: String,
    pub state: String,
    pub detail: String,
    pub reader: Option<bool>,
}

impl Session {
    /// Builds a report; every text is cleaned and cut here, so callers pass raw values.
    pub fn new(harness: &str, session: &str, agent: &str, state: &str) -> Self {
        Self {
            harness: harness.into(),
            session: session.into(),
            agent: tidy(agent, 32),
            state: known_state(state).into(),
            ..Self::default()
        }
    }
    pub fn name(mut self, name: &str) -> Self {
        self.name = tidy(name, 64);
        self
    }
    pub fn dir(mut self, path: &str) -> Self {
        self.dir = safe_dir(path);
        self
    }
    pub fn detail(mut self, detail: &str) -> Self {
        self.detail = tidy(detail, 120);
        self
    }
    pub fn payload(&self) -> Value {
        let mut out = json!({
            "harness": self.harness, "session": self.session, "agent": self.agent, "name": self.name,
            "dir": self.dir, "state": self.state, "detail": self.detail,
        });
        if let Some(reader) = self.reader {
            out["reader"] = reader.into();
        }
        out
    }
}

/// `{"sessions": [...]}`.
pub fn listing(sessions: &[Session]) -> Value {
    json!({"sessions": sessions.iter().map(Session::payload).collect::<Vec<_>>()})
}

fn known_state(state: &str) -> &str {
    match state {
        "working" | "blocked" | "idle" | "done" | "ended" => state,
        _ => "unknown",
    }
}

/// Printable characters only, trimmed, at most `max` characters.
pub fn tidy(text: &str, max: usize) -> String {
    let clean: String = text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
    clean.chars().filter(|c| printable_char(*c)).collect::<String>().trim().chars().take(max).collect()
}

/// The last component of a path; empty when it is not a safe folder name.
pub fn safe_dir(path: &str) -> String {
    let path = path.trim_end_matches(['/', '\\']);
    let last = path.rsplit(['/', '\\']).next().unwrap_or_default();
    if last.is_empty() || last == "." || last == ".." || last.contains(':') || !printable(last) {
        return String::new();
    }
    last.chars().take(64).collect()
}

fn printable_char(c: char) -> bool {
    static BAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{C}\p{Z}]$").unwrap());
    c == ' ' || (!c.is_ascii_control() && (c.is_ascii() || !BAD.is_match(c.encode_utf8(&mut [0; 4]))))
}

pub fn printable(text: &str) -> bool {
    text.chars().all(printable_char)
}

pub fn valid_session(id: &str) -> bool {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_-][A-Za-z0-9_.-]{0,159}\z").unwrap());
    PLAIN.is_match(id) || valid_pane(id)
}

pub fn valid_pane(id: &str) -> bool {
    static PANE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\Aw[0-9A-HJKMNP-TV-Z]{1,16}:p[0-9A-HJKMNP-TV-Z]{1,16}\z").unwrap());
    PANE.is_match(id)
}

pub fn valid_agent(name: &str) -> bool {
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    !name.is_empty() && name.len() <= 40 && !name.starts_with('-') && name.bytes().all(ok)
}

pub fn valid_uuid(text: &str) -> bool {
    static UUID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}\z").unwrap());
    UUID.is_match(text)
}

/// Validated arguments of a `prompt` action.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prompt {
    pub session: String,
    pub text: String,
    pub conversation: String,
    pub agent: String,
    /// `harness` or `root`, for the capabilities that take one.
    pub extra: String,
}

impl Prompt {
    /// `forbidden` lists the characters this capability refuses on top of control characters.
    pub fn parse(args: &Value, extra: Option<&str>, forbidden: &[char]) -> Result<Self> {
        let mut keys = vec!["session", "text", "conversation", "agent"];
        keys.extend(extra);
        let map = exact_args(args, &keys)?;
        let get = |key: &str| map.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        for key in keys.iter().filter(|k| **k != "text") {
            let value = get(key);
            if value.trim().is_empty() || !printable(&value) || value.chars().count() > 200 {
                return Err(fail(format!("Pass {key} as a short printable text.")));
            }
        }
        let text = get("text");
        let allowed = |c: char| !forbidden.contains(&c) && (!c.is_control() || matches!(c, '\n' | '\t' | '\r'));
        if text.trim().is_empty() || text.chars().count() > TEXT_LIMIT || !text.chars().all(allowed) {
            return Err(fail(format!("Pass text of 1 to {TEXT_LIMIT} characters without control characters.")));
        }
        Ok(Self {
            session: get("session"),
            text,
            conversation: get("conversation"),
            agent: get("agent"),
            extra: extra.map(get).unwrap_or_default(),
        })
    }
}

/// Manifest entry of a `prompt` action.
pub fn prompt_action(extra: Option<&str>) -> Value {
    let mut properties = json!({
        "session": {"type": "string"},
        "text": {"type": "string", "maxLength": TEXT_LIMIT},
        "conversation": {"type": "string"},
        "agent": {"type": "string"},
    });
    if let Some(extra) = extra {
        properties[extra] = json!({"type": "string"});
    }
    super::action("Send a message to a local agent session.", properties)
}

pub fn list_action() -> Value {
    super::action("List local agent sessions.", json!({}))
}

/// Manifest events of a session capability.
pub fn session_events(cap: &str) -> Vec<String> {
    vec![format!("{cap}.session"), format!("{cap}.reply")]
}

/// Cuts an answer to 12 000 characters whose JSON-escaped form is at most 12 000 bytes.
pub fn cut_reply(text: &str) -> String {
    let mut used = 0;
    let fits = |c: &char| {
        used += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c.is_ascii_control() && *c != '\u{7f}' => 6,
            c => c.len_utf8(),
        };
        used <= REPLY_LIMIT
    };
    text.chars().take(REPLY_LIMIT).take_while(fits).collect()
}

/// A prompt waiting for its answer.
#[derive(Debug)]
pub struct Wake {
    id: u64,
    pub cap: &'static str,
    pub session: String,
    pub conversation: String,
    pub agent: String,
    pub at: Instant,
    keys: Vec<String>,
    sending: AtomicBool,
}

/// Wake key that a hook of the same agent and session may answer.
pub fn native_key(agent: &str, session: &str) -> String {
    format!("native:{agent}:{session}")
}

struct Report {
    payload: Value,
    state: String,
    /// When the server last accepted it on this connection.
    sent: Option<Instant>,
}

#[derive(Default)]
pub struct Shared {
    host: RwLock<Option<Arc<dyn Host>>>,
    wakes: Mutex<HashMap<String, Arc<Wake>>>,
    next: AtomicU64,
    reports: Mutex<HashMap<(String, String, String), Report>>,
    problems: Mutex<BTreeSet<(&'static str, &'static str)>>,
    pub(super) hooks: HookBus,
}

impl Shared {
    pub fn attach(&self, host: Arc<dyn Host>) {
        *self.host.write().unwrap_or_else(PoisonError::into_inner) = Some(host);
    }

    pub async fn emit(&self, ctx: &Ctx, cap: &str, kind: &str, payload: Value) -> Result<Value> {
        let host = self.host.read().unwrap_or_else(PoisonError::into_inner).clone();
        match host {
            Some(host) => host.emit(cap, kind, payload).await,
            None => {
                let event = (cap.to_string(), kind.to_string(), payload);
                ctx.emit.send(event).await.map_err(|_| Error::upstream("The companion is not connected."))?;
                Ok(json!({"ok": true}))
            }
        }
    }

    /// Raises or clears a health problem of one capability.
    pub fn problem(&self, cap: &'static str, key: &'static str, failed: bool) {
        let mut problems = lock(&self.problems);
        if failed {
            problems.insert((cap, key));
        } else {
            problems.remove(&(cap, key));
        }
    }

    /// `null`, or `{code, message, codes}`; `codes` lists every problem key of section 7 that is raised.
    pub fn health(&self, cap: &str) -> Value {
        let codes: Vec<&str> = lock(&self.problems).iter().filter(|p| p.0 == cap).map(|p| p.1).collect();
        let Some(code) = codes.first() else { return Value::Null };
        let message = match *code {
            "capability_loop" => "The local program cannot be reached; trying again.",
            "reply_retry" => "An answer could not be delivered.",
            "hook_queue" => "Too many hook events arrived at once.",
            _ => "Something needs attention.",
        };
        json!({"code": code, "message": message, "codes": codes})
    }

    // Session reports.

    /// Every session will be reported again; call it when a connection starts.
    pub fn forget_reports(&self, cap: &str) {
        lock(&self.reports).iter_mut().filter(|(k, _)| k.0 == cap).for_each(|(_, r)| r.sent = None);
    }

    /// Sends a report unless the server already has it.
    pub async fn report(&self, ctx: &Ctx, cap: &str, session: &Session) {
        let key = (cap.to_string(), session.harness.clone(), session.session.clone());
        let payload = session.payload();
        if let Some(Report { payload: old, state, sent: Some(at) }) = lock(&self.reports).get(&key) {
            let wait = if *old == payload { RESEND } else { SETTLE };
            if at.elapsed() < wait && *state == session.state {
                return;
            }
        }
        self.report_now(ctx, cap, session).await;
    }

    /// Sends a report whatever was sent before.
    pub async fn report_now(&self, ctx: &Ctx, cap: &str, session: &Session) {
        let key = (cap.to_string(), session.harness.clone(), session.session.clone());
        let payload = session.payload();
        if self.emit(ctx, cap, &format!("{cap}.session"), payload.clone()).await.is_ok() {
            let report = Report { payload, state: session.state.clone(), sent: Some(Instant::now()) };
            let mut reports = lock(&self.reports);
            reports.retain(|_, r| r.state != "ended" || r.sent.is_some_and(|at| at.elapsed() < RESEND));
            reports.insert(key, report);
        }
    }

    /// Reports a complete list; sessions of `cap` that are no longer in it have ended.
    pub async fn sync(&self, ctx: &Ctx, cap: &str, sessions: &[Session]) {
        self.sync_covered(ctx, cap, sessions, |_| true).await;
    }

    /// Like `sync`, in the background, for a caller that has to answer soon. Sessions of a harness that
    /// `covered` rejects have not ended.
    pub fn sync_later(
        self: &Arc<Self>,
        ctx: &Ctx,
        cap: &'static str,
        sessions: Vec<Session>,
        covered: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) {
        let (this, ctx) = (self.clone(), ctx.clone());
        tokio::spawn(async move { this.sync_covered(&ctx, cap, &sessions, covered).await });
    }

    async fn sync_covered(&self, ctx: &Ctx, cap: &str, sessions: &[Session], covered: impl Fn(&str) -> bool) {
        for session in sessions {
            self.report(ctx, cap, session).await;
        }
        let gone: Vec<(String, String, Value)> = lock(&self.reports)
            .iter()
            .filter(|(k, r)| k.0 == cap && r.state != "ended" && covered(&k.1))
            .filter(|(k, _)| !sessions.iter().any(|s| s.harness == k.1 && s.session == k.2))
            .map(|(k, r)| (k.1.clone(), k.2.clone(), r.payload.clone()))
            .collect();
        for (harness, session, payload) in gone {
            let text = |key: &str| payload[key].as_str().unwrap_or_default();
            let mut last = Session::new(&harness, &session, text("agent"), "ended");
            last.name = text("name").into();
            last.dir = text("dir").into();
            last.detail = text("detail").into();
            last.reader = payload["reader"].as_bool();
            self.report(ctx, cap, &last).await;
        }
    }

    // Wakes.

    /// Registers a wake under `keys`, replacing whatever they held.
    pub fn register(&self, cap: &'static str, keys: Vec<String>, prompt: &Prompt) -> Arc<Wake> {
        let wake = Arc::new(Wake {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            cap,
            session: prompt.session.clone(),
            conversation: prompt.conversation.clone(),
            agent: prompt.agent.clone(),
            at: Instant::now(),
            keys: keys.clone(),
            sending: AtomicBool::new(false),
        });
        for key in &keys {
            if let Some(old) = self.wake(key) {
                self.consume(&old);
            }
        }
        let mut wakes = lock(&self.wakes);
        wakes.retain(|_, w| w.at.elapsed() < WAKE_TTL);
        wakes.extend(keys.into_iter().map(|k| (k, wake.clone())));
        wake
    }

    pub fn wake(&self, key: &str) -> Option<Arc<Wake>> {
        lock(&self.wakes).get(key).filter(|w| w.at.elapsed() < WAKE_TTL).cloned()
    }

    pub fn alive(&self, wake: &Wake) -> bool {
        wake.at.elapsed() < WAKE_TTL && lock(&self.wakes).values().any(|w| w.id == wake.id)
    }

    pub fn consume(&self, wake: &Wake) {
        let mut wakes = lock(&self.wakes);
        for key in &wake.keys {
            if wakes.get(key).is_some_and(|w| w.id == wake.id) {
                wakes.remove(key);
            }
        }
    }

    /// Sends the final answer in the background and consumes the wake once the server has it or refuses it for
    /// good, for example because the agent answered with a tool. A blank answer only consumes the wake.
    pub fn answer(self: &Arc<Self>, ctx: &Ctx, wake: &Arc<Wake>, text: &str) {
        if text.trim().is_empty() {
            return self.consume(wake);
        }
        if wake.sending.swap(true, Ordering::SeqCst) {
            return;
        }
        let payload = json!({
            "session": wake.session, "conversation": wake.conversation, "agent": wake.agent, "text": cut_reply(text),
        });
        let (this, ctx, wake) = (self.clone(), ctx.clone(), wake.clone());
        tokio::spawn(async move {
            let kind = format!("{}.reply", wake.cap);
            let mut delay = 1;
            while this.alive(&wake) {
                let sent = this.emit(&ctx, wake.cap, &kind, payload.clone()).await;
                if sent.map_or_else(|e| refused_for_good(&e), |_| true) {
                    this.consume(&wake);
                    this.problem(wake.cap, "reply_retry", false);
                    return;
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(60);
            }
            this.consume(&wake);
            this.problem(wake.cap, "reply_retry", true);
        });
    }

    // Loops.

    /// Keeps a watcher of a local program running: waits 1, 2, 4 ... 30 s after each end, starting over after
    /// 30 s of running. With `mark`, `capability_loop` is raised while it is down.
    pub async fn watch<F: Future<Output = Result<()>>>(
        &self,
        cap: &'static str,
        mark: bool,
        mut once: impl FnMut() -> F,
    ) {
        let mut delay = 1;
        loop {
            let started = Instant::now();
            let _ = once().await;
            if started.elapsed() >= Duration::from_secs(30) {
                delay = 1;
            }
            self.problem(cap, "capability_loop", mark);
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(30);
        }
    }

    /// Called by a watcher once it works.
    pub fn healthy(&self, cap: &'static str) {
        self.problem(cap, "capability_loop", false);
    }
}

/// Whether sending the same again is pointless.
fn refused_for_good(error: &Error) -> bool {
    (400..500).contains(&error.status) && ![408, 429].contains(&error.status)
}

/// Marks a session as being prompted; dropping it frees the session again.
pub struct Busy<'a> {
    set: &'a Mutex<BTreeSet<String>>,
    key: String,
}

impl<'a> Busy<'a> {
    pub fn claim(set: &'a Mutex<BTreeSet<String>>, key: &str) -> Result<Self> {
        if lock(set).insert(key.into()) {
            Ok(Self { set, key: key.into() })
        } else {
            Err(fail("This session is already being prompted. Try again later."))
        }
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        lock(self.set).remove(&self.key);
    }
}

pub fn blocked() -> crate::Error {
    fail("The agent is waiting for an answer on this computer. Answer it there first.")
}
pub fn not_running() -> crate::Error {
    fail("This session is not running. List the sessions again.")
}
pub fn already_waiting() -> crate::Error {
    fail("This session is still working on an earlier message.")
}
pub fn unreachable(program: &str) -> crate::Error {
    fail(format!("{program} cannot be reached on this computer."))
}
pub fn unexpected(program: &str) -> crate::Error {
    fail(format!("{program} sent an unexpected answer."))
}

/// Request for the final answer between two marker lines, for programs that only show a terminal.
pub struct Marked {
    start: String,
    end: String,
}

impl Marked {
    pub fn new() -> Self {
        let id = hex::encode(util::random_bytes::<8>());
        Self { start: format!("CRABWIRE-{id}-START"), end: format!("CRABWIRE-{id}-END") }
    }
    /// The text with the request appended. Both markers share a line with other words, so an echo of the
    /// prompt never looks like an answer.
    pub fn request(&self, text: &str) -> String {
        format!(
            "{text}\n\nWhen you are finished, print your final answer once between two extra lines: first a line with only \
             {} and nothing else, after the answer a line with only {} and nothing else.",
            self.start, self.end
        )
    }
    pub fn find(&self, screen: &str) -> Option<String> {
        let lines: Vec<&str> = screen.lines().collect();
        let end = lines.iter().rposition(|l| l.trim() == self.end)?;
        let start = lines[..end].iter().rposition(|l| l.trim() == self.start)?;
        let answer = lines[start + 1..end].iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n");
        Some(answer.trim().to_string()).filter(|a| !a.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Bed, until};
    use super::*;

    fn a_prompt() -> Prompt {
        Prompt { session: "s1".into(), conversation: "h_1".into(), agent: "codex".into(), ..Prompt::default() }
    }

    #[test]
    fn folders_and_names_are_safe() {
        for (path, want) in [
            ("/home/a/repo/", "repo"),
            (r"C:\work\repo", "repo"),
            ("/home/a/..", ""),
            (".", ""),
            ("C:", ""),
            ("/x/a\u{202e}b", ""),
            ("/", ""),
        ] {
            assert_eq!(safe_dir(path), want, "{path}");
        }
        let s = Session::new("codex", "s", "codex", "dancing").name(&"é".repeat(70)).detail("a\nb\u{7}");
        assert_eq!((s.state.as_str(), s.name.chars().count(), s.detail.as_str()), ("unknown", 64, "a b"));
    }

    #[test]
    fn session_ids() {
        for ok in ["abc", "_a.b-c", "wA1:p2"] {
            assert!(valid_session(ok), "{ok}");
        }
        for bad in ["", ".hidden", "..", "w1:", "a b", "abc\n", "w1:pI", &"a".repeat(161)] {
            assert!(!valid_session(bad), "{bad:?}");
        }
    }

    #[test]
    fn prompt_arguments() {
        let args = json!({"session": "s", "text": "a\n\tb", "conversation": "h", "agent": "x"});
        assert!(Prompt::parse(&args, None, &[]).is_ok());
        assert!(Prompt::parse(&args, None, &['\t']).is_err());
        assert!(Prompt::parse(&args, Some("harness"), &[]).is_err());
        for (key, value) in [("session", " "), ("conversation", "a\nb"), ("text", "\u{1b}[0m"), ("text", " \n")] {
            let mut bad = args.clone();
            bad[key] = value.into();
            assert!(Prompt::parse(&bad, None, &[]).is_err(), "{key} {value:?}");
        }
        let mut long = args.clone();
        long["text"] = "é".repeat(TEXT_LIMIT).into();
        assert!(Prompt::parse(&long, None, &[]).is_ok());
        long["text"] = "é".repeat(TEXT_LIMIT + 1).into();
        assert!(Prompt::parse(&long, None, &[]).is_err());
    }

    #[test]
    fn replies_are_cut_by_escaped_size() {
        let escaped = |t: &str| serde_json::to_string(t).unwrap().len() - 2;
        for sample in ["😀", "\"", "\u{1}", "a", "é\n"] {
            let cut = cut_reply(&sample.repeat(13_000));
            assert!(escaped(&cut) <= 12_000 && escaped(&cut) > 11_990, "{sample:?} {}", escaped(&cut));
        }
        assert_eq!(cut_reply("short"), "short");
    }

    #[tokio::test(start_paused = true)]
    async fn reports_are_deduplicated() {
        let bed = Bed::new();
        let ctx = bed.ctx(Value::Null);
        let count = || bed.host.of("codex.session").len();
        let idle = Session::new("codex", "s1", "codex", "idle");
        bed.shared.report(&ctx, "codex", &idle).await;
        bed.shared.report(&ctx, "codex", &idle).await;
        assert_eq!(count(), 1);
        bed.shared.report(&ctx, "codex", &idle.clone().name("new")).await;
        assert_eq!(count(), 1, "same state within a second");
        tokio::time::advance(Duration::from_secs(2)).await;
        bed.shared.report(&ctx, "codex", &idle.clone().name("new")).await;
        bed.shared.report(&ctx, "codex", &Session::new("codex", "s1", "codex", "working")).await;
        assert_eq!(count(), 3, "a new state is sent at once");
        bed.shared.report(&ctx, "codex", &idle).await;
        tokio::time::advance(Duration::from_secs(6 * 3600)).await;
        bed.shared.report(&ctx, "codex", &idle).await;
        assert_eq!(count(), 5);
        bed.shared.forget_reports("codex");
        bed.host.refuse(502, 1);
        bed.shared.report(&ctx, "codex", &idle).await;
        assert_eq!(count(), 5);
        bed.shared.report(&ctx, "codex", &idle).await;
        assert_eq!(count(), 6, "a refused report is not remembered");
        bed.shared.sync(&ctx, "codex", &[]).await;
        bed.shared.sync(&ctx, "codex", &[]).await;
        assert_eq!(bed.host.of("codex.session")[6]["state"], "ended");
        assert_eq!(count(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn answers_are_retried_and_sent_once() {
        let bed = Bed::new();
        let ctx = bed.ctx(Value::Null);
        let wake = bed.shared.register("codex", vec!["k".into(), "k2".into()], &a_prompt());
        bed.host.refuse(502, 3);
        bed.shared.answer(&ctx, &wake, "done");
        bed.shared.answer(&ctx, &wake, "again");
        let sent = bed.host.wait("codex.reply", 1).await;
        assert_eq!(sent, [json!({"session": "s1", "conversation": "h_1", "agent": "codex", "text": "done"})]);
        until(|| bed.shared.wake("k").is_none() && bed.shared.wake("k2").is_none()).await;
        assert!(wake.at.elapsed() >= Duration::from_secs(7));
        assert_eq!(bed.shared.health("codex"), Value::Null);
    }

    #[tokio::test(start_paused = true)]
    async fn answers_the_server_refuses_for_good_are_dropped() {
        for (status, last) in [(404, true), (409, true), (408, false), (429, false), (503, false)] {
            let bed = Bed::new();
            let ctx = bed.ctx(Value::Null);
            let wake = bed.shared.register("codex", vec!["k".into()], &a_prompt());
            bed.host.refuse(status, usize::MAX);
            bed.shared.answer(&ctx, &wake, "done");
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(bed.shared.alive(&wake), !last, "{status}");
            assert_eq!(bed.shared.health("codex"), Value::Null, "{status}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn answers_stop_when_the_wake_is_replaced() {
        let bed = Bed::new();
        let ctx = bed.ctx(Value::Null);
        let wake = bed.shared.register("codex", vec!["k".into()], &a_prompt());
        bed.host.refuse(502, usize::MAX);
        bed.shared.answer(&ctx, &wake, "done");
        tokio::time::sleep(Duration::from_secs(4)).await;
        let next = bed.shared.register("codex", vec!["k".into()], &a_prompt());
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(bed.shared.health("codex")["code"], "reply_retry");
        assert!(bed.shared.alive(&next) && !bed.shared.alive(&wake));
        tokio::time::sleep(WAKE_TTL).await;
        assert!(bed.shared.wake("k").is_none());
        let blank = bed.shared.register("codex", vec!["k".into()], &a_prompt());
        bed.shared.answer(&ctx, &blank, " \n");
        assert!(!bed.shared.alive(&blank));
    }

    #[test]
    fn marked_answers() {
        let marked = Marked::new();
        let prompt = marked.request("hello");
        assert_eq!(marked.find(&prompt), None);
        let screen = format!("{prompt}\n  {}  \nline 1\nline 2  \n{}\n> ", marked.start, marked.end);
        assert_eq!(marked.find(&screen).as_deref(), Some("line 1\nline 2"));
        assert_eq!(marked.find(&format!("{}\nhalf", marked.start)), None);
    }
}
