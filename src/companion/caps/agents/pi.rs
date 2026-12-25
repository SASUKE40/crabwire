//! Pi and Oh My Pi, one process per conversation root.

use super::{
    apps, report_apps,
    slots::{Running, Slots},
};
use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::{Env, Group, OnDrop},
        rpc::{LINE_LIMIT, resume_line},
        shared::{
            Prompt, Session, list_action, listing, lock, not_running, prompt_action, session_events, unreachable,
        },
        unknown_action,
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    time::Instant,
};

const READY: Duration = Duration::from_secs(7);
const ACCEPT: Duration = Duration::from_secs(5);
const TURN: Duration = Duration::from_secs(600);
const IDLE: Duration = Duration::from_secs(3600);
const TICK: Duration = Duration::from_secs(5);
const PROCESSES: usize = 12;
const HEADING: &str = "Message from crabwire:";
const AGENTS: &[&str] = &["pi", "omp"];

struct Process {
    input: mpsc::UnboundedSender<String>,
    state: Mutex<State>,
    group: Mutex<Option<Group>>,
}

struct State {
    closed: bool,
    /// Conversations that get the next answer.
    batch: Vec<Prompt>,
    /// Who waits for the response with an id.
    waiting: HashMap<String, oneshot::Sender<Value>>,
    text: String,
    aborted: bool,
    /// When the turn, or without one the idle time, began.
    since: Instant,
}

impl Running for Process {
    fn closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// Kills the process; whatever waits for it gets nothing.
    fn stop(&self) {
        lock(&self.group).take();
        let mut state = lock(&self.state);
        state.closed = true;
        state.batch.clear();
        state.waiting.clear();
    }

    fn idle_since(&self) -> Option<Instant> {
        let state = lock(&self.state);
        state.batch.is_empty().then_some(state.since)
    }
}

impl Process {
    /// Starts an agent and waits until it answers.
    async fn start(env: &Env, agent: &'static str, shared: Arc<Shared>, ctx: Ctx) -> Result<Arc<Self>> {
        let program = env.which(agent).ok_or_else(not_running)?;
        let mut args: Vec<OsString> = ["--mode", "rpc", "--no-session"].map(Into::into).into();
        if agent == "omp" {
            args.push("--no-ui".into());
        }
        let failed = |_| unreachable("The agent");
        let mut group = Group::spawn(&program, &args, &env.user(), true, false).map_err(failed)?;
        let (Some(mut stdin), Some(stdout)) = (group.child.stdin.take(), group.child.stdout.take()) else {
            return Err(unreachable("The agent"));
        };
        let (input, mut lines) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        let state = State {
            closed: false,
            batch: vec![],
            waiting: HashMap::new(),
            text: String::new(),
            aborted: false,
            since: Instant::now(),
        };
        let process = Arc::new(Self { input, state: Mutex::new(state), group: Mutex::new(Some(group)) });
        let reading = process.clone();
        tokio::spawn(async move {
            reading.read(BufReader::new(stdout), &shared, &ctx).await;
            reading.stop();
        });
        let ready = process.ask("ready", json!({"id": "ready", "type": "get_state"}));
        match tokio::time::timeout(READY, ready).await {
            Ok(Some(_)) => Ok(process),
            _ => {
                process.stop();
                Err(unreachable("The agent"))
            }
        }
    }

    /// Sends a command and waits for the response with its id.
    async fn ask(&self, id: &str, message: Value) -> Option<Value> {
        let (done, response) = oneshot::channel();
        {
            let mut state = lock(&self.state);
            if state.closed {
                return None;
            }
            state.waiting.insert(id.into(), done);
        }
        self.input.send(format!("{message}\n")).ok()?;
        response.await.ok()
    }

    async fn read(&self, mut out: BufReader<impl tokio::io::AsyncRead + Unpin>, shared: &Arc<Shared>, ctx: &Ctx) {
        let mut partial = vec![];
        loop {
            match tokio::time::timeout(TICK, resume_line(&mut out, &mut partial, LINE_LIMIT)).await {
                Ok(Ok(Some(line))) => {
                    if let Ok(event) = serde_json::from_slice::<Value>(&line) {
                        self.event(&event, shared, ctx);
                    }
                }
                Ok(_) => return,
                Err(_) => {
                    let state = lock(&self.state);
                    let limit = if state.batch.is_empty() { IDLE } else { TURN };
                    if state.since.elapsed() > limit {
                        return;
                    }
                }
            }
        }
    }

    fn event(&self, event: &Value, shared: &Arc<Shared>, ctx: &Ctx) {
        let mut state = lock(&self.state);
        match event["type"].as_str().unwrap_or_default() {
            "ready" => {
                if let Some(waiter) = state.waiting.remove("ready") {
                    let _ = waiter.send(Value::Null);
                }
            }
            "response" => {
                let waiter = event["id"].as_str().and_then(|id| state.waiting.remove(id));
                if let Some(waiter) = waiter {
                    let _ = waiter.send(event.clone());
                }
            }
            "message_end" if event["message"]["role"] == "assistant" => {
                state.text = message_text(&event["message"]);
                state.aborted = event["message"]["stopReason"] == "aborted";
            }
            "prompt_result" if event["status"] != "completed" => {
                state.batch.retain(|p| event["id"] != *p.conversation);
            }
            "agent_settled" | "session_settled" => {
                let batch = std::mem::take(&mut state.batch);
                let text = std::mem::take(&mut state.text);
                let aborted = std::mem::take(&mut state.aborted);
                state.since = Instant::now();
                drop(state);
                for prompt in batch.iter().filter(|_| !aborted && !text.trim().is_empty()) {
                    let key = format!("pi:{} {}:{}", prompt.agent, prompt.extra, prompt.conversation);
                    let wake = shared.register("pi", vec![key], prompt);
                    shared.answer(ctx, &wake, &text);
                }
            }
            _ => {}
        }
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<()> {
        let id = prompt.conversation.clone();
        let mut message = json!({"id": id, "type": "prompt", "message": format!("{HEADING}\n\n{}", prompt.text)});
        {
            let mut state = lock(&self.state);
            if state.batch.iter().any(|p| p.conversation == id) {
                return Err(fail("This conversation is still waiting for its answer."));
            }
            if state.batch.is_empty() {
                state.since = Instant::now();
                state.text.clear();
            } else {
                message["streamingBehavior"] = "steer".into();
            }
            // Before sending, as the answer may be quick.
            state.batch.push(prompt.clone());
        }
        let response = tokio::time::timeout(ACCEPT, self.ask(&id, message)).await.ok().flatten();
        let response = response.unwrap_or_default();
        let accepted = response["command"] == "prompt"
            && response["success"] == true
            && response["data"]["disposition"] != "handled"
            && response["data"]["agentInvoked"] != false;
        if accepted {
            return Ok(());
        }
        let mut state = lock(&self.state);
        state.waiting.remove(&id);
        state.batch.retain(|p| p.conversation != id);
        Err(fail("The agent did not accept the message."))
    }
}

fn message_text(message: &Value) -> String {
    if let Some(text) = message["content"].as_str() {
        return text.into();
    }
    let parts = message["content"].as_array().into_iter().flatten().filter(|p| p["type"] == "text");
    let parts: Vec<&str> = parts.filter_map(|p| p["text"].as_str()).filter(|t| !t.trim().is_empty()).collect();
    parts.join("\n")
}

pub struct Pi {
    env: Env,
    shared: Arc<Shared>,
    processes: Slots<Process>,
}

impl Pi {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, processes: Slots::default() }
    }

    fn installed(&self) -> Vec<Session> {
        apps(AGENTS.iter().copied().filter(|a| self.env.which(a).is_some()))
    }

    async fn prompt(&self, ctx: &Ctx, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, Some("root"), &[])?;
        let agent = AGENTS.iter().copied().find(|a| *a == prompt.session && *a == prompt.agent);
        let agent = agent.filter(|a| self.env.which(a).is_some()).ok_or_else(not_running)?;
        if prompt.extra.chars().count() > 160 {
            return Err(fail("Pass root as at most 160 characters."));
        }
        let start = Process::start(&self.env, agent, self.shared.clone(), ctx.clone());
        let process = self.processes.get((agent, prompt.extra.clone()), PROCESSES, |_| true, start).await?;
        process.prompt(&prompt).await?;
        Ok(json!({"delivered": true}))
    }
}

#[async_trait::async_trait]
impl Capability for Pi {
    fn name(&self) -> &'static str {
        "pi"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        self.installed().is_empty().then(|| "Install pi or omp.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(Some("root"))});
        let usable = !self.installed().is_empty();
        usable.then(|| manifest("1", "Pi", "Run the Pi coding agents.", actions, &session_events("pi")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        let _stop = OnDrop(|| self.processes.stop_all());
        report_apps(&self.shared, &ctx, "pi", || self.installed()).await;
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
        self.shared.health("pi")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{super::FAKE, *};
    use crate::companion::caps::testing::{Bed, prompt, until};

    const AGENT: &str = r#"
note("starts", " ".join(sys.argv[1:]))
omp = "--no-ui" in sys.argv
if omp: say({"type": "ready"})
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "get_state":
        if not omp: say({"type": "response", "command": "get_state", "id": m["id"], "success": True})
        continue
    note("prompts", json.dumps(m))
    text = m["message"].split("\n\n", 1)[1]
    data = {"handled": {"disposition": "handled"}, "idle": {"agentInvoked": False}}.get(text, {"disposition": "started"})
    say({"type": "response", "command": "prompt", "id": m["id"], "success": text != "no", "data": data})
    if text in ("handled", "idle", "no", "first"): continue
    if text == "crash": sys.exit(1)
    if omp: say({"type": "prompt_result", "id": "h_1", "status": "failed"})
    end = lambda t, r: say({"type": "message_end", "message": {"role": "assistant", "stopReason": r, "content": [{"type": "text", "text": t}]}})
    end("draft", "toolUse"); end("answer to " + text, "aborted" if text == "abort" else "stop")
    say({"type": "session_settled" if omp else "agent_settled"})
"#;

    fn setup() -> (Bed, Pi, Ctx) {
        let bed = Bed::new();
        for name in AGENTS {
            bed.program(name, &format!("{FAKE}{AGENT}"));
        }
        let cap = Pi::new(bed.env(&[]), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        (bed, cap, ctx)
    }

    fn args(agent: &str, text: &str, root: &str, conversation: &str) -> Value {
        let mut args = prompt(agent, agent, text);
        args["root"] = root.into();
        args["conversation"] = conversation.into();
        args
    }

    #[tokio::test]
    async fn a_batch_gets_one_answer() {
        let (bed, cap, ctx) = setup();
        let send = |text: &'static str, id: &'static str| cap.invoke(&ctx, "prompt", args("pi", text, "r", id));
        assert_eq!(send("first", "h_1").await.unwrap(), json!({"delivered": true}));
        assert!(send("first", "h_1").await.is_err(), "already waiting");
        send("second", "h_2").await.unwrap();
        let replies = bed.host.wait("pi.reply", 2).await;
        assert!(replies.iter().all(|r| r["text"] == "answer to second" && r["session"] == "pi"));
        let prompts = bed.read("prompts");
        let prompts: Vec<Value> = prompts.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(prompts[0], json!({"id": "h_1", "type": "prompt", "message": format!("{HEADING}\n\nfirst")}));
        assert_eq!(prompts[1]["streamingBehavior"], "steer");
        assert_eq!(bed.read("starts"), "--mode rpc --no-session\n");
        send("abort", "h_3").await.unwrap();
        for refused in ["handled", "idle", "no"] {
            assert!(send(refused, "h_4").await.is_err(), "{refused}");
        }
        send("crash", "h_5").await.unwrap();
        send("again", "h_6").await.ok();
        cap.invoke(&ctx, "prompt", args("pi", "x", "r", "h_7")).await.unwrap();
        let last = bed.host.wait("pi.reply", 3).await;
        assert!(last.iter().all(|r| r["conversation"] != "h_3" && r["conversation"] != "h_5"));
    }

    #[tokio::test]
    async fn omp_drops_failed_conversations() {
        let (bed, cap, ctx) = setup();
        cap.invoke(&ctx, "prompt", args("omp", "first", "r", "h_1")).await.unwrap();
        cap.invoke(&ctx, "prompt", args("omp", "second", "r", "h_2")).await.unwrap();
        assert_eq!(bed.host.wait("pi.reply", 1).await[0]["conversation"], "h_2");
        assert_eq!(bed.read("starts"), "--mode rpc --no-session --no-ui\n");
    }

    #[tokio::test]
    async fn a_disconnect_stops_the_processes() {
        let (bed, cap, ctx) = setup();
        let mut run = cap.run(ctx.clone());
        assert!(futures::poll!(&mut run).is_pending());
        cap.invoke(&ctx, "prompt", args("pi", "first", "r", "h_1")).await.unwrap();
        drop(run);
        until(|| cap.processes.is_empty()).await;
        assert_eq!(bed.host.of("pi.session").len(), 2);
        assert!(cap.invoke(&ctx, "prompt", args("claude", "x", "r", "h")).await.is_err());
    }
}
