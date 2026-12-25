//! Agents the companion starts itself, through the Agent Client Protocol or, failing that, headless.

use super::{
    apps, report_apps,
    slots::{Key, Running, Slots},
    start_turn,
};
use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::{Env, OnDrop, RunError, Spec},
        rpc::{CallError, Notes, Peer},
        shared::{
            Busy, Prompt, Session, list_action, listing, lock, not_running, prompt_action, session_events, unreachable,
        },
        unknown_action,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

const HELLO: Duration = Duration::from_secs(7);
const OPENING: Duration = Duration::from_secs(20);
const TURN: Duration = Duration::from_secs(600);
/// A turn that has not failed by now has started.
const STARTED: Duration = Duration::from_secs(2);
const DRAIN: Duration = Duration::from_millis(200);
const ANSWER: usize = 12_000;
const TURNS: usize = 12;
const ROOTS: usize = 256;
const PER_ROOT: usize = 32;

struct App {
    name: &'static str,
    /// Alternatives; the first whose program is installed is used.
    commands: &'static [&'static [&'static str]],
}

const APPS: &[App] = &[
    App { name: "antigravity-cli", commands: &[&["agy", "acp"], &["gemini", "--acp"]] },
    App { name: "kiro", commands: &[&["kiro-cli", "acp", "--agent-engine=v3", "--workspace-trust=untrusted"]] },
    App { name: "cline", commands: &[&["cline", "--acp"]] },
    App { name: "copilot", commands: &[&["copilot", "--acp", "--stdio"]] },
    App { name: "fx", commands: &[&["fx", "acp", "--permission-mode", "ask"]] },
];

#[derive(Clone, Default)]
struct Remembered {
    session: Option<String>,
    headless: bool,
}

struct Conn {
    peer: Peer,
    notes: Mutex<Notes>,
    capabilities: Value,
    /// Sessions opened on this process.
    open: Mutex<BTreeSet<String>>,
    /// Text of the running turns by session.
    texts: Mutex<HashMap<String, String>>,
    used: Mutex<Instant>,
}

impl Running for Conn {
    fn closed(&self) -> bool {
        self.peer.closed()
    }
    fn stop(&self) {
        self.peer.kill();
    }
    fn idle_since(&self) -> Option<Instant> {
        lock(&self.texts).is_empty().then(|| *lock(&self.used))
    }
}

impl Conn {
    /// Sorts the updates received so far into the running turns. Those of other sessions, such as a replayed
    /// history, are dropped.
    fn drain(&self) {
        let (mut notes, mut texts) = (lock(&self.notes), lock(&self.texts));
        while let Ok(note) = notes.try_recv() {
            let (params, update) = (&note["params"], &note["params"]["update"]);
            let chunk = update["sessionUpdate"] == "agent_message_chunk" && update["content"]["type"] == "text";
            if note["method"] != "session/update" || !chunk {
                continue;
            }
            if let Some(text) = texts.get_mut(params["sessionId"].as_str().unwrap_or_default()) {
                let room = ANSWER.saturating_sub(text.chars().count());
                text.extend(update["content"]["text"].as_str().unwrap_or_default().chars().take(room));
            }
        }
    }

    async fn turn(&self, session: &str, text: &str) -> Result<String> {
        self.drain();
        lock(&self.texts).insert(session.into(), String::new());
        let _forget = OnDrop(|| {
            lock(&self.texts).remove(session);
            *lock(&self.used) = Instant::now();
        });
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]});
        let mut call = std::pin::pin!(self.peer.call("session/prompt", params, TURN));
        let result = loop {
            tokio::select! {
                result = &mut call => break result,
                () = tokio::time::sleep(DRAIN) => self.drain(),
            }
        };
        self.drain();
        if result == Err(CallError::Timeout) {
            self.peer.notify("session/cancel", json!({"sessionId": session}));
        }
        let answer = lock(&self.texts).get(session).cloned().unwrap_or_default();
        match result.map_err(refused)?["stopReason"].as_str() {
            Some("cancelled") => Ok(String::new()),
            _ => Ok(answer),
        }
    }
}

fn refused(e: CallError) -> crate::Error {
    match e {
        CallError::Rpc { code: -32000, .. } => sign_in(),
        CallError::Rpc { .. } => fail("The agent refused the message."),
        CallError::Timeout => fail("The agent took too long."),
        CallError::Closed => fail("The agent stopped unexpectedly."),
    }
}

fn sign_in() -> crate::Error {
    fail("Sign in to this agent on the computer first.")
}

/// Permission questions are cancelled: nobody is there to answer them.
fn answer(method: &str, _params: &Value) -> Option<Result<Value, i64>> {
    let cancelled = json!({"outcome": {"outcome": "cancelled"}});
    Some(if method == "session/request_permission" { Ok(cancelled) } else { Err(-32601) })
}

pub struct Acp {
    env: Env,
    shared: Arc<Shared>,
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    /// Processes by agent, and for `fx` also by root.
    conns: Slots<Conn>,
    /// What each root goes on with, least recently used first.
    roots: Mutex<Vec<(Key, Remembered)>>,
    active: Mutex<BTreeSet<String>>,
}

impl State {
    fn recall(&self, key: &Key) -> Remembered {
        lock(&self.roots).iter().find(|r| r.0 == *key).map(|r| r.1.clone()).unwrap_or_default()
    }

    fn remember(&self, key: &Key, value: Remembered) {
        let mut roots = lock(&self.roots);
        roots.retain(|r| r.0 != *key);
        if roots.len() >= ROOTS {
            roots.remove(0);
        }
        roots.push((key.clone(), value));
    }
}

/// Everything a turn needs, so that it can run detached.
#[derive(Clone)]
struct Runner {
    env: Env,
    state: Arc<State>,
    app: &'static App,
    key: Key,
}

impl Runner {
    fn command(&self) -> Option<(PathBuf, &'static [&'static str])> {
        command(&self.env, self.app)
    }

    async fn conn(&self) -> Result<Arc<Conn>> {
        let name = self.app.name;
        let key = if name == "fx" { self.key.clone() } else { (name, String::new()) };
        self.state.conns.get(key, PER_ROOT, |k| k.0 == name, self.start()).await
    }

    async fn start(&self) -> Result<Arc<Conn>> {
        let (program, args) = self.command().ok_or_else(not_running)?;
        let (peer, notes) =
            Peer::stdio(&program, args, &self.env.user(), answer).map_err(|_| unreachable("The agent"))?;
        let hello = json!({
            "protocolVersion": 1, "clientCapabilities": {},
            "clientInfo": {"name": "crabwire", "title": "crabwire", "version": env!("CARGO_PKG_VERSION")},
        });
        let mut reply = peer.call("initialize", hello, HELLO).await.map_err(|_| unreachable("The agent"))?;
        if reply["protocolVersion"] != 1 {
            return Err(unreachable("The agent"));
        }
        Ok(Arc::new(Conn {
            peer,
            notes: Mutex::new(notes),
            capabilities: reply["agentCapabilities"].take(),
            open: Mutex::default(),
            texts: Mutex::default(),
            used: Mutex::new(Instant::now()),
        }))
    }

    /// The remote session of this root: the open one, a restored one, or a new one.
    async fn session(&self, conn: &Conn) -> Result<String> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| self.env.home());
        let cwd = cwd.to_string_lossy();
        if let Some(id) = self.state.recall(&self.key).session {
            if lock(&conn.open).contains(&id) {
                return Ok(id);
            }
            let resume = &conn.capabilities["sessionCapabilities"]["resume"];
            let method = if !resume.is_null() && *resume != false {
                Some("session/resume")
            } else if conn.capabilities["loadSession"] == true {
                Some("session/load")
            } else {
                None
            };
            if let Some(method) = method {
                let params = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
                match conn.peer.call(method, params, OPENING).await {
                    Ok(_) => {
                        lock(&conn.open).insert(id.clone());
                        return Ok(id);
                    }
                    // The saved session is gone; a new one takes its place.
                    Err(CallError::Rpc { code, .. }) if code != -32000 => {}
                    Err(e) => return Err(refused(e)),
                }
            }
        }
        let created = conn.peer.call("session/new", json!({"cwd": cwd, "mcpServers": []}), OPENING).await;
        let id = created.map_err(refused)?["sessionId"].as_str().map(String::from);
        let id = id.ok_or_else(|| fail("The agent sent an unexpected answer."))?;
        lock(&conn.open).insert(id.clone());
        self.state.remember(&self.key, Remembered { session: Some(id.clone()), headless: false });
        Ok(id)
    }

    fn can_run_headless(&self) -> bool {
        let program = self.command().and_then(|(_, args)| args.first().copied());
        match self.app.name {
            "fx" => true,
            "antigravity-cli" => program == Some("acp"),
            _ => false,
        }
    }

    /// Runs one turn without the protocol and returns the answer.
    async fn headless(&self, text: &str) -> Result<String> {
        let previous = self.state.recall(&self.key).session;
        let (program, _) = self.command().ok_or_else(not_running)?;
        let fx = self.app.name == "fx";
        let mut args = if fx {
            vec!["ask", "--json", "--permission-mode", "ask"]
        } else {
            vec!["--input-format", "stream-json", "--output-format", "stream-json", "--disable-slash-commands"]
        };
        if let Some(id) = &previous {
            args.extend([if fx { "--resume" } else { "--conversation" }, id]);
        }
        let input = json!({"event": "user", "message": {"content": text}});
        let input = if fx { text.to_string() } else { format!("{input}\n") };
        let spec = Spec::new(program, &args).env(self.env.user()).stdin(input).timeout(TURN.as_secs_f64());
        let out = spec.run().await.map_err(|e| match e {
            RunError::Timeout => fail("The agent took too long."),
            _ => fail("The agent could not be run."),
        })?;
        let parsed = if fx { fx_answer(&out.stdout) } else { agy_answer(&out.stdout) };
        let Some((session, answer)) = parsed.filter(|_| out.code == Some(0)) else {
            return Err(explain(&out.stderr));
        };
        self.state.remember(&self.key, Remembered { session: session.or(previous), headless: true });
        Ok(answer)
    }

    async fn turn(&self, text: &str) -> Result<String> {
        if self.state.recall(&self.key).headless {
            return self.headless(text).await;
        }
        let conn = match tokio::time::timeout(OPENING, self.conn()).await {
            Ok(Ok(conn)) => conn,
            _ if self.can_run_headless() => {
                self.state.remember(&self.key, Remembered { session: None, headless: true });
                return self.headless(text).await;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(unreachable("The agent")),
        };
        let session = tokio::time::timeout(OPENING, self.session(&conn)).await;
        let session = session.map_err(|_| fail("The agent took too long."))??;
        conn.turn(&session, text).await
    }
}

fn command(env: &Env, app: &App) -> Option<(PathBuf, &'static [&'static str])> {
    app.commands.iter().find_map(|c| Some((env.which(c[0])?, &c[1..])))
}

/// The single result event, when it reports success.
fn agy_answer(stdout: &[u8]) -> Option<(Option<String>, String)> {
    let lines = stdout.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok());
    let mut results = lines.filter(|e| e["event"] == "result");
    let (Some(event), None) = (results.next(), results.next()) else { return None };
    let result = &event["result"];
    (result["status"] == "SUCCESS").then_some(())?;
    Some((result["conversation_id"].as_str().map(Into::into), result["response"].as_str()?.into()))
}

fn fx_answer(stdout: &[u8]) -> Option<(Option<String>, String)> {
    let out: Value = serde_json::from_slice(stdout).ok()?;
    Some((out["session_id"].as_str().map(Into::into), out["final_output"].as_str()?.into()))
}

/// Turns known failure messages into a sentence; anything else is not repeated.
fn explain(stderr: &str) -> crate::Error {
    let text = stderr.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if has(&["sign in", "sign-in", "log in", "login", "not authenticated", "unauthenticated", "authentication"]) {
        sign_in()
    } else if has(&["permission denied", "permission was denied", "denied permission", "permission_denied"]) {
        fail("The agent needed a permission that nobody could give. Allow it on the computer first.")
    } else {
        fail("The agent could not finish the message.")
    }
}

impl Acp {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, state: Arc::default() }
    }

    fn installed(&self) -> Vec<Session> {
        apps(APPS.iter().filter(|a| command(&self.env, a).is_some()).map(|a| a.name))
    }

    async fn prompt(&self, ctx: &Ctx, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, Some("root"), &[])?;
        let app = APPS.iter().find(|a| a.name == prompt.session && a.name == prompt.agent).ok_or_else(not_running)?;
        if prompt.extra.chars().count() > 160 {
            return Err(fail("Pass root as at most 160 characters."));
        }
        if command(&self.env, app).is_none() {
            return Err(fail("This agent is not installed."));
        }
        let key = (app.name, prompt.extra.clone());
        let slot = format!("{} {}", key.0, key.1);
        if lock(&self.state.active).len() >= TURNS {
            return Err(fail("Too many agents are working. Try again later."));
        }
        // Checked here for a clear refusal; the turn itself holds the claim.
        drop(Busy::claim(&self.state.active, &slot)?);
        let runner = Runner { env: self.env.clone(), state: self.state.clone(), app, key };
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        let turn = async move {
            let state = runner.state.clone();
            let _busy = Busy::claim(&state.active, &slot)?;
            let text = runner.turn(&prompt.text).await?;
            if !text.trim().is_empty() {
                let wake = shared.register("acp", vec![format!("acp:{slot}:{}", prompt.conversation)], &prompt);
                shared.answer(&ctx, &wake, &text);
            }
            Ok(())
        };
        start_turn(turn, STARTED).await?;
        Ok(json!({"delivered": true}))
    }
}

#[async_trait::async_trait]
impl Capability for Acp {
    fn name(&self) -> &'static str {
        "acp"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        let reason = "Install one of agy, gemini, kiro-cli, cline, copilot or fx.";
        self.installed().is_empty().then(|| reason.into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(Some("root"))});
        let about = "Run command line agents that speak the Agent Client Protocol.";
        let usable = !self.installed().is_empty();
        usable.then(|| manifest("1", "Agent Client Protocol", about, actions, &session_events("acp")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        let _stop = OnDrop(|| self.state.conns.stop_all());
        report_apps(&self.shared, &ctx, "acp", || self.installed()).await;
        Ok(())
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&self.installed()))
            }
            "prompt" => self.prompt(ctx, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("acp")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{super::FAKE, *};
    use crate::companion::caps::testing::{Bed, prompt, until};

    const AGENT: &str = r#"
note("starts", " ".join(sys.argv[1:]))
if len(sys.argv) > 1 and sys.argv[1] in ("ask", "--input-format"):
    text = sys.stdin.read()
    if "login" in text: sys.stderr.write("Please log in with secret abc"); sys.exit(1)
    if sys.argv[1] == "ask": say({"session_id": "h1", "final_output": "headless " + text})
    else: say({"event": "progress"}); say({"event": "result", "result": {"status": "SUCCESS", "conversation_id": "c1", "response": "agy " + json.loads(text)["message"]["content"]}})
    sys.exit()
if os.path.exists(HOME + "/no-acp"): sys.exit(1)
caps = json.loads(open(HOME + "/caps").read()) if os.path.exists(HOME + "/caps") else {}
for line in sys.stdin:
    m = json.loads(line); method = m.get("method"); p = m.get("params", {})
    ok = lambda r: say({"jsonrpc": "2.0", "id": m["id"], "result": r})
    def chunk(text, s=None): say({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": s or p["sessionId"], "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
    if method: note("calls", method + " " + p.get("sessionId", ""))
    if method == "initialize": ok({"protocolVersion": 1, "agentCapabilities": caps})
    elif method == "session/new": ok({"sessionId": "s%d" % os.getpid()})
    elif method == "session/load": chunk("replayed"); ok({})
    elif method == "session/resume": ok({})
    elif method == "session/prompt":
        text = p["prompt"][0]["text"]
        if text == "login": say({"id": m["id"], "error": {"code": -32000, "message": "auth"}}); continue
        if text == "crash": sys.exit(1)
        if text == "ask":
            say({"id": 77, "method": "session/request_permission", "params": {}})
            chunk(json.loads(sys.stdin.readline())["result"]["outcome"]["outcome"])
        chunk("other", "elsewhere"); chunk("echo "); chunk(text)
        ok({"stopReason": "end_turn"})
"#;

    fn setup(programs: &[&str]) -> (Bed, Acp, Ctx) {
        let bed = Bed::new();
        programs.iter().for_each(|p| {
            bed.program(p, &format!("{FAKE}{AGENT}"));
        });
        let cap = Acp::new(bed.env(&[]), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        (bed, cap, ctx)
    }

    fn args(agent: &str, text: &str, root: &str) -> Value {
        let mut args = prompt(agent, agent, text);
        args["root"] = root.into();
        args
    }

    #[tokio::test]
    async fn one_root_keeps_one_session() {
        let (bed, cap, ctx) = setup(&["cline"]);
        let send = |text: &'static str, root: &'static str| cap.invoke(&ctx, "prompt", args("cline", text, root));
        assert_eq!(cap.invoke(&ctx, "list", json!({})).await.unwrap()["sessions"][0]["session"], "cline");
        assert_eq!(send("a", "r1").await.unwrap(), json!({"delivered": true}));
        assert_eq!(
            bed.host.wait("acp.reply", 1).await[0],
            json!({"session": "cline", "agent": "cline", "conversation": "h_1", "text": "echo a"})
        );
        send("ask", "r1").await.unwrap();
        assert_eq!(bed.host.wait("acp.reply", 2).await[1]["text"], "cancelledecho ask");
        assert_eq!(bed.read("calls").matches("session/new").count(), 1);
        send("b", "r2").await.unwrap();
        assert_eq!(bed.read("calls").matches("session/new").count(), 2);
        assert_eq!(bed.read("starts").lines().count(), 1, "one process per agent");
        let error = send("login", "r1").await.unwrap_err();
        assert!(error.message.starts_with("Sign in"));
        assert!(cap.invoke(&ctx, "prompt", args("kiro", "a", "r")).await.is_err(), "not installed");
        let mut mixed = args("cline", "a", "r");
        mixed["agent"] = "kiro".into();
        assert!(cap.invoke(&ctx, "prompt", mixed).await.is_err());
    }

    #[tokio::test]
    async fn a_crash_restores_the_session() {
        for (caps, method) in [
            (json!({"sessionCapabilities": {"resume": {}}, "loadSession": true}), "session/resume"),
            (json!({"loadSession": true}), "session/load"),
            (json!({}), "session/new"),
        ] {
            let (bed, cap, ctx) = setup(&["cline"]);
            std::fs::write(bed.path("caps"), caps.to_string()).unwrap();
            cap.invoke(&ctx, "prompt", args("cline", "a", "r")).await.unwrap();
            bed.host.wait("acp.reply", 1).await;
            assert!(cap.invoke(&ctx, "prompt", args("cline", "crash", "r")).await.is_err());
            cap.invoke(&ctx, "prompt", args("cline", "b", "r")).await.unwrap();
            assert_eq!(bed.host.wait("acp.reply", 2).await[1]["text"], "echo b", "no replayed text");
            let calls = bed.read("calls");
            let after = calls.split("session/prompt").nth(2).unwrap();
            assert!(after.contains(method), "{method}: {after}");
        }
    }

    #[tokio::test]
    async fn headless_is_sticky() {
        let (bed, cap, ctx) = setup(&["fx", "agy"]);
        std::fs::write(bed.path("no-acp"), "").unwrap();
        for (i, (agent, answer)) in [("fx", "headless a"), ("antigravity-cli", "agy a")].into_iter().enumerate() {
            cap.invoke(&ctx, "prompt", args(agent, "a", "r")).await.unwrap();
            assert_eq!(bed.host.wait("acp.reply", i + 1).await[i]["text"], answer);
        }
        std::fs::remove_file(bed.path("no-acp")).unwrap();
        cap.invoke(&ctx, "prompt", args("fx", "b", "r")).await.unwrap();
        bed.host.wait("acp.reply", 3).await;
        let error = cap.invoke(&ctx, "prompt", args("antigravity-cli", "login", "r")).await.unwrap_err();
        assert!(error.message.starts_with("Sign in"));
        let starts = bed.read("starts");
        let starts: Vec<&str> = starts.lines().collect();
        assert_eq!(starts[4], "ask --json --permission-mode ask --resume h1");
        assert!(starts[5].ends_with("--disable-slash-commands --conversation c1"));
    }

    #[tokio::test]
    async fn a_disconnect_stops_the_processes() {
        let (bed, cap, ctx) = setup(&["fx"]);
        let mut run = cap.run(ctx.clone());
        assert!(futures::poll!(&mut run).is_pending());
        for root in ["r1", "r2"] {
            cap.invoke(&ctx, "prompt", args("fx", "a", root)).await.unwrap();
        }
        assert_eq!(bed.read("starts").lines().count(), 2, "fx has a process per root");
        let never = async { Err(not_running()) };
        let conn = cap.state.conns.get(("fx", "r1".into()), 2, |_| true, never).await.unwrap();
        drop(run);
        until(|| conn.closed()).await;
        assert!(cap.state.conns.is_empty());
        assert_eq!(bed.host.of("acp.session")[0]["state"], "idle");
    }

    #[test]
    fn results() {
        assert_eq!(agy_answer(b"{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"response\":\"x\"}}"), None);
        let ok = r#"{"event":"result","result":{"status":"SUCCESS","response":"x"}}"#;
        assert_eq!(agy_answer(ok.as_bytes()), Some((None, "x".into())));
        assert_eq!(agy_answer(format!("{ok}\n{ok}").as_bytes()), None);
        assert!(explain("Permission denied: secret").message.contains("permission"));
        assert!(!explain("boom secret").message.contains("secret"));
    }
}
