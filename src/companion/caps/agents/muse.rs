//! Muse Code sessions, through its session protocol and, when no host can hold one, a headless run.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Job, NoJob, Shared, exact_args, fail, manifest,
        proc::{Env, Group, OnDrop, Spec, run_json},
        rpc::{CallError, Notes, Peer},
        shared::{
            Prompt, Session, WAKE_TTL, Wake, already_waiting, list_action, listing, lock, native_key, not_running,
            prompt_action, session_events, unexpected, unreachable, valid_uuid,
        },
        unknown_action,
    },
    util,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsString,
    io::Write,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

const NAME: &str = "Muse Code";
const AGENT: &str = "muse-code";
const CALL: Duration = Duration::from_secs(5);
const ADMISSION: Duration = Duration::from_secs(8);
const TURNS: usize = 8;

pub struct Muse {
    env: Env,
    shared: Arc<Shared>,
    /// Sessions with a turn of ours.
    active: Arc<Mutex<BTreeSet<String>>>,
}

struct Found {
    session: Session,
    workspace: String,
}

/// Frees the session when the turn is over, however it ends.
type Slot = OnDrop<Box<dyn FnMut() + Send>>;

/// Shows approvals to nobody: the receipt alone keeps them open for the user.
fn answer(method: &str, _params: &Value) -> Option<Result<Value, i64>> {
    Some(if method == "approval/request" { Ok(json!({})) } else { Err(-32601) })
}

fn uuid_v7() -> String {
    let mut bytes = util::random_bytes::<16>();
    bytes[..6].copy_from_slice(&((util::now() * 1000.0) as u64).to_be_bytes()[2..]);
    bytes[6] = bytes[6] & 0x0f | 0x70;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = hex::encode(bytes);
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

fn refused(e: CallError) -> crate::Error {
    match e {
        CallError::Rpc { .. } => fail("Muse Code refused the request."),
        _ => unreachable(NAME),
    }
}

impl Muse {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, active: Arc::default() }
    }

    fn program(&self) -> Result<PathBuf> {
        self.env.which("muse").ok_or_else(|| fail("Muse Code is not installed."))
    }

    async fn connect(&self, args: &[&str]) -> Result<(Peer, Notes), CallError> {
        let program = self.program().map_err(|_| CallError::Closed)?;
        let (peer, notes) = Peer::stdio(&program, args, &self.env.child(&[]), answer).map_err(|_| CallError::Closed)?;
        let info = json!({"name": "crabwire", "title": "crabwire", "version": env!("CARGO_PKG_VERSION")});
        let hello = json!({"clientInfo": info, "capabilities": {"userInputDialogs": false}});
        let reply = match peer.call("initialize", hello, CALL).await {
            // Kept open so that the caller can look at the exit code.
            Err(CallError::Closed) => return Ok((peer, notes)),
            reply => reply?,
        };
        if !compatible(&reply["schema"]) {
            return Err(CallError::Rpc { code: 0, message: String::new() });
        }
        peer.notify("initialized", json!({}));
        Ok((peer, notes))
    }

    /// Saved sessions from a host of our own, and those held by other processes now.
    async fn discover(&self) -> Result<Vec<Found>> {
        let live = Spec::new(self.program()?, &["sessions", "--json"]).env(self.env.child(&[])).timeout(5.0);
        let saved = async {
            let (peer, _notes) = self.connect(&["serve"]).await?;
            peer.call("session/list", json!({"limit": 200}), CALL).await
        };
        let (live, saved) = tokio::join!(run_json(live, "Muse Code could not list its sessions."), saved);
        if let (Err(e), Err(_)) = (&live, &saved) {
            return Err(fail(e.message.clone()));
        }
        let (live, saved) = (live.unwrap_or_default(), saved.unwrap_or_default());
        let mut out: Vec<Found> = vec![];
        for (row, held) in rows(&live).map(|r| (r, true)).chain(rows(&saved).map(|r| (r, false))) {
            let text = |key: &str| row[key].as_str().unwrap_or_default();
            if !valid_uuid(text("sessionId")) || row["kind"] == "subagent" {
                continue;
            }
            if let Some(known) = out.iter_mut().find(|f| f.session.session == text("sessionId")) {
                known.workspace = text("workspaceRoot").into();
                continue;
            }
            let state = match text("status") {
                _ if held => "unknown",
                "notLoaded" | "idle" => "idle",
                "running" => "working",
                _ => "unknown",
            };
            let name = if text("name").is_empty() { text("title") } else { text("name") };
            let dir = if held { text("workspaceLabel") } else { text("workspaceRoot") };
            let session = Session::new(AGENT, text("sessionId"), AGENT, state).name(name).dir(dir);
            out.push(Found { session, workspace: text("workspaceRoot").into() });
        }
        Ok(out)
    }

    fn claim(&self, session: &str) -> Result<Slot> {
        let mut active = lock(&self.active);
        if active.contains(session) || self.shared.wake(&native_key(AGENT, session)).is_some() {
            return Err(already_waiting());
        }
        if active.len() >= TURNS {
            return Err(fail("Muse Code already works on 8 messages. Try again later."));
        }
        active.insert(session.into());
        let (set, session) = (self.active.clone(), session.to_string());
        Ok(OnDrop(Box::new(move || {
            lock(&set).remove(&session);
        })))
    }

    async fn prompt(&self, ctx: &Ctx, job: &dyn Job, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &[])?;
        if prompt.agent != AGENT {
            return Err(fail("Pass muse-code as the agent."));
        }
        if !valid_uuid(&prompt.session) {
            return Err(not_running());
        }
        let slot = self.claim(&prompt.session)?;
        let admitted = tokio::time::timeout(ADMISSION, self.admit(ctx, job, &prompt, slot)).await;
        admitted.map_err(|_| fail("Muse Code did not accept the message in time."))??;
        Ok(json!({"queued": true}))
    }

    async fn admit(&self, ctx: &Ctx, job: &dyn Job, prompt: &Prompt, slot: Slot) -> Result<()> {
        let found = self.discover().await?.into_iter().find(|f| f.session.session == prompt.session);
        let found = found.ok_or_else(not_running)?;
        let (peer, notes) = self.connect(&["attach", "--stdio", &prompt.session]).await.map_err(refused)?;
        match start(&peer, prompt).await {
            Ok(turn) => {
                let wake = self.register(prompt);
                let (shared, ctx) = (self.shared.clone(), ctx.clone());
                tokio::spawn(async move {
                    let _slot = slot;
                    match tokio::time::timeout(WAKE_TTL, collect(notes, &turn)).await {
                        Ok(Some(text)) => shared.answer(&ctx, &wake, &text),
                        _ => shared.consume(&wake),
                    }
                    drop(peer);
                });
                Ok(())
            }
            Err(Attach::Closed) if [Some(1), Some(4)].contains(&peer.exit_code(Duration::from_secs(1)).await) => {
                self.exec(ctx, job, prompt, &found.workspace, slot).await
            }
            Err(Attach::Closed) => Err(unreachable(NAME)),
            Err(Attach::Refused(e)) => Err(e),
        }
    }

    fn register(&self, prompt: &Prompt) -> Arc<Wake> {
        self.shared.register("muse", vec![native_key(AGENT, &prompt.session)], prompt)
    }

    /// Runs the message headless with the owner's API key.
    async fn exec(&self, ctx: &Ctx, job: &dyn Job, prompt: &Prompt, workspace: &str, slot: Slot) -> Result<()> {
        let missing = || fail("Muse Code is not running, and no Muse Code API key is saved for a headless run.");
        let claimed = job.claim("muse_code.api_key").await.map_err(|_| missing())?;
        let key = claimed["api_key"].as_str().filter(|k| !k.trim().is_empty()).ok_or_else(missing)?.to_string();
        if workspace.is_empty() {
            return Err(fail("The folder of this Muse Code session is not known."));
        }
        let file = PrivateFile::new(ctx, &prompt.text).map_err(|_| fail("The message could not be prepared."))?;
        let path = file.0.display().to_string();
        let args = ["exec", "--session-id", &prompt.session, "--workspace", workspace, "--prompt-file", &path];
        let args: Vec<OsString> = args.iter().chain(&["--api-key-stdin"]).map(OsString::from).collect();
        let group = Group::spawn(&self.program()?, &args, &self.env.child(&[]), true, false);
        let group = group.map_err(|_| unreachable(NAME))?;
        let wake = self.register(prompt);
        let (shared, ctx) = (self.shared.clone(), ctx.clone());
        tokio::spawn(async move {
            let (_slot, _file) = (slot, file);
            let run = group.finish(Some(key.as_bytes()), 1 << 20);
            match tokio::time::timeout(WAKE_TTL, run).await {
                Ok(Ok(out)) if out.code == Some(0) => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    // Output that repeats the key is worth nothing.
                    let safe = !text.contains(key.trim());
                    shared.answer(&ctx, &wake, if safe { text.trim() } else { "" });
                }
                _ => shared.consume(&wake),
            }
        });
        Ok(())
    }
}

fn compatible(schema: &Value) -> bool {
    static PRINT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\Asha256:[0-9a-f]{64}\z").unwrap());
    let epoch = schema["compatibilityEpoch"].as_i64();
    schema["version"] == 1
        && (epoch == Some(0) || schema["compatibilityEpoch"].is_null())
        && schema["fingerprint"].as_str().is_some_and(|f| PRINT.is_match(f))
}

fn rows(listing: &Value) -> impl Iterator<Item = &Value> {
    listing["sessions"].as_array().into_iter().flatten()
}

enum Attach {
    Closed,
    Refused(crate::Error),
}

impl From<CallError> for Attach {
    fn from(e: CallError) -> Self {
        if e == CallError::Closed { Self::Closed } else { Self::Refused(refused(e)) }
    }
}

/// Resumes the session and queues the message; returns the turn's id.
async fn start(peer: &Peer, prompt: &Prompt) -> Result<String, Attach> {
    let resume = json!({"commandId": uuid_v7(), "sessionId": prompt.session, "excludeItems": true});
    peer.call("session/resume", resume, CALL).await?;
    let turn = json!({
        "commandId": uuid_v7(), "sessionId": prompt.session, "ifBusy": "queue",
        "input": [{"type": "text", "text": prompt.text}],
    });
    let reply = peer.call("turn/start", turn, CALL).await?;
    let placed = reply["disposition"] == "started" || reply["disposition"] == "queued";
    match reply["turnId"].as_str() {
        Some(id) if placed && reply["status"] == "accepted" => Ok(id.into()),
        _ => Err(Attach::Refused(unexpected(NAME))),
    }
}

/// The messages of a turn until it completes; `None` when it ends otherwise.
async fn collect(mut notes: Notes, turn: &str) -> Option<String> {
    let mut texts: Vec<String> = vec![];
    let mut seen = HashSet::new();
    while let Some(note) = notes.recv().await {
        let params = &note["params"];
        match note["method"].as_str().unwrap_or_default() {
            "turn/completed" if params["turnId"] == turn => {
                return (params["terminal"] == "completed").then(|| texts.join("\n\n"));
            }
            "item/completed" => {
                let item = &params["item"];
                let ours = item["turnId"].as_str().or(params["turnId"].as_str()) == Some(turn);
                let answer = item["kind"] == "agentMessage" && item["messagePhase"] != "commentary";
                let text = item["text"].as_str().unwrap_or_default();
                if ours && answer && !text.trim().is_empty() && seen.insert(item["itemId"].to_string()) {
                    texts.push(text.into());
                }
            }
            _ => {}
        }
    }
    None
}

/// A file only this user can read, removed when dropped.
struct PrivateFile(PathBuf);

impl PrivateFile {
    fn new(ctx: &Ctx, text: &str) -> std::io::Result<Self> {
        let file = Self(ctx.dir.join(format!("muse-{}.txt", hex::encode(util::random_bytes::<12>()))));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&file.0)?.write_all(text.as_bytes())?;
        Ok(file)
    }
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[async_trait::async_trait]
impl Capability for Muse {
    fn name(&self) -> &'static str {
        "muse"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        self.program().is_err().then(|| "Install Muse Code to use its sessions.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        self.program().ok()?;
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        Some(manifest("1", NAME, "See and message Muse Code sessions.", actions, &session_events("muse")))
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        self.invoke_job(ctx, &NoJob, action, args).await
    }

    async fn invoke_job(&self, ctx: &Ctx, job: &dyn Job, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                let sessions: Vec<Session> = self.discover().await?.into_iter().map(|f| f.session).collect();
                let list = listing(&sessions);
                self.shared.sync_later(ctx, "muse", sessions, |_| true);
                Ok(list)
            }
            "prompt" => self.prompt(ctx, job, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn run(&self, _ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("muse");
        std::future::pending().await
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("muse")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{super::FAKE, *};
    use crate::companion::caps::testing::{Bed, FakeJob, prompt, until};

    const S1: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const S2: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const MUSE: &str = r#"
S1, S2 = "0f8fad5b-d9cb-469f-a165-70867728950e", "7c9e6679-7425-40de-944b-e07fc1f90ae7"
offline = os.path.exists(HOME + "/offline")
if sys.argv[1] == "sessions":
    say({"sessions": [{"sessionId": S2, "name": "live", "workspaceLabel": "live-dir"}, {"sessionId": "x"}]})
    sys.exit()
if sys.argv[1] == "exec":
    a = sys.argv
    note("exec", " ".join(a[2:6]) + " " + open(a[a.index("--prompt-file") + 1]).read())
    key = sys.stdin.read()
    print("the key is " + key if os.path.exists(HOME + "/leak") else "  headless answer\n")
    sys.exit()
if sys.argv[1] == "attach" and offline: sys.exit(4)
for line in sys.stdin:
    m = json.loads(line); method = m.get("method"); p = m.get("params", {})
    ok = lambda r: say({"jsonrpc": "2.0", "id": m["id"], "result": r})
    if method == "initialize":
        ok({"schema": {"version": 1, "compatibilityEpoch": int(os.path.exists(HOME + "/newer")), "fingerprint": "sha256:" + "a" * 64}})
    elif method == "session/list":
        ok({"sessions": [{"sessionId": S1, "title": "t", "workspaceRoot": "/a/repo", "status": "notLoaded"},
            {"sessionId": S2, "workspaceRoot": "/a/b", "status": "running"}]})
    elif method == "session/resume": ok({})
    elif method == "turn/start":
        note("turns", p["commandId"] + " " + p["ifBusy"] + " " + p["input"][0]["text"])
        ok({"status": "accepted", "disposition": "queued", "turnId": "u1"})
        say({"id": 9, "method": "approval/request", "params": {}})
        note("receipt", json.dumps(json.loads(sys.stdin.readline())["result"]))
        def item(turn, phase, text, id):
            say({"method": "item/completed", "params": {"item": {"kind": "agentMessage", "itemId": id, "turnId": turn, "messagePhase": phase, "text": text}}})
        item("u0", "finalAnswer", "other turn", "1"); item("u1", "commentary", "hm", "2"); item("u1", "finalAnswer", "42", "3")
        say({"method": "turn/completed", "params": {"turnId": "u1", "terminal": p["input"][0]["text"]}})
"#;

    fn setup() -> (Bed, Muse, Ctx) {
        let bed = Bed::new();
        bed.program("muse", &format!("{FAKE}{MUSE}"));
        let cap = Muse::new(bed.env(&[]), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        (bed, cap, ctx)
    }

    #[tokio::test]
    async fn lists_saved_and_live_sessions() {
        let (bed, cap, ctx) = setup();
        assert!(cap.manifest(&ctx).await.is_some());
        let list = cap.invoke(&ctx, "list", json!({})).await.unwrap();
        assert_eq!(
            list["sessions"],
            json!([
                {"harness": "muse-code", "session": S2, "agent": "muse-code", "name": "live", "dir": "live-dir",
                    "state": "unknown", "detail": ""},
                {"harness": "muse-code", "session": S1, "agent": "muse-code", "name": "t", "dir": "repo",
                    "state": "idle", "detail": ""},
            ])
        );
        bed.host.wait("muse.session", 2).await;
        std::fs::write(bed.path("newer"), "").unwrap();
        assert_eq!(cap.invoke(&ctx, "list", json!({})).await.unwrap()["sessions"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_turn_is_answered_with_its_messages() {
        let (bed, cap, ctx) = setup();
        let done = cap.invoke(&ctx, "prompt", prompt(S1, "muse-code", "completed")).await.unwrap();
        assert_eq!(done, json!({"queued": true}));
        assert_eq!(bed.host.wait("muse.reply", 1).await[0]["text"], "42");
        assert_eq!(bed.read("receipt").trim(), "{}");
        let turn = bed.read("turns");
        assert_eq!(&turn[14..15], "7");
        assert!(valid_uuid(&turn[..36]) && turn.ends_with(" queue completed\n"));
        until(|| lock(&cap.active).is_empty() && bed.shared.wake(&native_key(AGENT, S1)).is_none()).await;
        cap.invoke(&ctx, "prompt", prompt(S1, "muse-code", "failed")).await.unwrap();
        until(|| lock(&cap.active).is_empty() && bed.shared.wake(&native_key(AGENT, S1)).is_none()).await;
        assert_eq!(bed.host.of("muse.reply").len(), 1);
        assert!(cap.invoke(&ctx, "prompt", prompt(S1, "claude", "x")).await.is_err());
        assert!(cap.invoke(&ctx, "prompt", prompt(&S1.to_uppercase(), "muse-code", "x")).await.is_err());
    }

    #[tokio::test]
    async fn an_offline_host_falls_back_to_a_headless_run() {
        let (bed, cap, ctx) = setup();
        std::fs::write(bed.path("offline"), "").unwrap();
        let args = || prompt(S1, "muse-code", "do it");
        assert!(cap.invoke(&ctx, "prompt", args()).await.is_err(), "no key");
        let job = FakeJob { claim: json!({"api_key": "mk-1234"}), ..Default::default() };
        cap.invoke_job(&ctx, &job, "prompt", args()).await.unwrap();
        assert_eq!(*job.claimed.lock().unwrap(), ["muse_code.api_key"]);
        assert_eq!(bed.host.wait("muse.reply", 1).await[0]["text"], "headless answer");
        assert_eq!(bed.read("exec"), format!("--session-id {S1} --workspace /a/repo do it\n"));
        until(|| lock(&cap.active).is_empty() && bed.shared.wake(&native_key(AGENT, S1)).is_none()).await;
        std::fs::write(bed.path("leak"), "").unwrap();
        cap.invoke_job(&ctx, &job, "prompt", args()).await.unwrap();
        until(|| lock(&cap.active).is_empty() && bed.shared.wake(&native_key(AGENT, S1)).is_none()).await;
        assert_eq!(bed.host.of("muse.reply").len(), 1, "output with the key is dropped");
        let left = std::fs::read_dir(&ctx.dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok());
        assert_eq!(left.filter(|n| n.starts_with("muse-")).count(), 0);
    }

    #[test]
    fn schemas() {
        let schema = |v: Value, e: Value| {
            compatible(
                &json!({"version": v, "compatibilityEpoch": e, "fingerprint": format!("sha256:{}", "0".repeat(64))}),
            )
        };
        assert!(schema(json!(1), json!(0)) && schema(json!(1), Value::Null));
        assert!(!schema(json!(2), json!(0)) && !schema(json!(1), json!(1)));
        assert!(!compatible(&json!({"version": 1, "compatibilityEpoch": 0, "fingerprint": "sha256:x"})));
    }
}
