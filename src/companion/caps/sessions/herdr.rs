//! Agent panes of the Herdr terminal.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Job, NoJob, Shared, exact_args, fail, manifest,
        proc::Env,
        rpc::{self, Lines},
        shared::{
            Busy, Marked, Prompt, Session, Wake, already_waiting, blocked, list_action, listing, not_running,
            prompt_action, session_events, unexpected, unreachable, valid_pane,
        },
        unknown_action,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const EXCHANGE: Duration = Duration::from_secs(5);
const RELIST: Duration = Duration::from_secs(5);
/// Between two looks at the screen of a pane that finished without a marked answer.
const REREAD: Duration = Duration::from_secs(2);

pub struct Herdr {
    api: Api,
    shared: Arc<Shared>,
    busy: Mutex<BTreeSet<String>>,
}

#[derive(Clone)]
struct Api {
    env: Env,
}

fn turn_key(pane: &str) -> String {
    format!("herdr-turn:{pane}")
}

impl Api {
    fn socket(&self) -> Option<PathBuf> {
        if let Some(path) = self.env.get("HERDR_SOCKET_PATH") {
            return Some(path.into());
        }
        let base = self.env.home().join(".config/herdr");
        let Some(name) = self.env.get("HERDR_SESSION").filter(|n| *n != "default") else {
            return Some(base.join("herdr.sock"));
        };
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        let ok = name.len() <= 64 && name != "." && name != ".." && name.bytes().all(plain);
        ok.then(|| base.join("sessions").join(name).join("herdr.sock"))
    }

    fn installed(&self) -> bool {
        cfg!(unix)
            && self.socket().is_some_and(|s| {
                self.env.get("HERDR_SOCKET_PATH").is_some() || rpc::is_socket(&s) || self.env.which("herdr").is_some()
            })
    }

    /// One request on a new connection; only subscriptions go on using it.
    async fn call(&self, method: &str, params: Value, kind: &str) -> Result<(Value, Lines)> {
        let socket = self.socket().ok_or_else(|| unreachable("Herdr"))?;
        let request = json!({"id": "crabwire", "method": method, "params": params});
        let exchange = async {
            let mut lines = Lines::open(&socket).await?;
            Ok::<_, std::io::Error>((lines.exchange(&request, EXCHANGE).await?, lines))
        };
        let done = tokio::time::timeout(EXCHANGE, exchange).await.ok().and_then(|r| r.ok());
        let (mut reply, lines) = done.ok_or_else(|| unreachable("Herdr"))?;
        if let Some(code) = reply["error"]["code"].as_str() {
            return Err(match code {
                "agent_blocked" => blocked(),
                "agent_not_running" => not_running(),
                "agent_not_found" => fail("There is no such Herdr pane any more. List the sessions again."),
                _ => fail("Herdr refused the request."),
            });
        }
        if reply["id"] != "crabwire" || reply["result"]["type"] != kind {
            return Err(unexpected("Herdr"));
        }
        Ok((reply["result"].take(), lines))
    }

    async fn list(&self) -> Result<Vec<Session>> {
        let (result, _) = self.call("agent.list", json!({}), "agent_list").await?;
        let rows = result["agents"].as_array().ok_or_else(|| unexpected("Herdr"))?;
        Ok(rows.iter().filter_map(session).collect())
    }

    /// Subscribes to the end and the status of `panes`, and to new agents when `all`.
    async fn subscribe(&self, panes: &BTreeSet<String>, all: bool) -> Result<Lines> {
        let mut wanted = vec![json!({"type": "pane.exited"})];
        if all {
            wanted.push(json!({"type": "pane.agent_detected"}));
        }
        wanted.extend(panes.iter().map(|p| json!({"type": "pane.agent_status_changed", "pane_id": p})));
        let params = json!({"subscriptions": wanted});
        Ok(self.call("events.subscribe", params, "subscription_started").await?.1)
    }

    async fn prompt(&self, pane: &str, text: &str) -> Result<()> {
        let (result, _) = self.call("agent.prompt", json!({"target": pane, "text": text}), "agent_prompted").await?;
        if result["agent"]["pane_id"] == pane { Ok(()) } else { Err(unexpected("Herdr")) }
    }

    async fn screen(&self, pane: &str) -> Result<String> {
        let params =
            json!({"pane_id": pane, "source": "recent_unwrapped", "lines": 200, "format": "text", "strip_ansi": true});
        let (result, _) = self.call("pane.read", params, "pane_read").await?;
        result["read"]["text"].as_str().map(Into::into).ok_or_else(|| unexpected("Herdr"))
    }
}

fn session(row: &Value) -> Option<Session> {
    let text = |key: &str| row[key].as_str().unwrap_or_default();
    let pane = Some(text("pane_id")).filter(|p| valid_pane(p))?;
    let state = Some(text("agent_status")).filter(|s| *s != "ended").unwrap_or_default();
    let dir = if text("foreground_cwd").is_empty() { text("cwd") } else { text("foreground_cwd") };
    Some(Session::new("herdr", pane, text("agent"), state).name(text("name")).dir(dir))
}

/// What happened to the pane of an approved turn.
enum Change {
    Status(bool),
    Exited,
    Other,
}

fn change(event: &Value, pane: &str) -> Change {
    let data = &event["data"];
    if data["pane_id"] != pane {
        return Change::Other;
    }
    match event["event"].as_str().unwrap_or_default().replace('.', "_").as_str() {
        "pane_exited" => Change::Exited,
        "pane_agent_status_changed" => Change::Status(settled(data["agent_status"].as_str().unwrap_or_default())),
        _ => Change::Other,
    }
}

fn settled(status: &str) -> bool {
    ["done", "idle"].contains(&status)
}

/// Follows an approved turn until its marked answer is on the screen.
struct Turn {
    api: Api,
    shared: Arc<Shared>,
    ctx: Ctx,
    wake: Arc<Wake>,
    marked: Marked,
}

impl Turn {
    async fn follow(self, mut events: Option<Lines>) {
        let mut done = false;
        while self.shared.alive(&self.wake) {
            if done && self.read().await {
                return;
            }
            let Some(lines) = &mut events else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                match self.resume().await {
                    Some((lines, state)) => (events, done) = (Some(lines), state),
                    None if self.gone().await => break,
                    None => {}
                }
                continue;
            };
            match tokio::time::timeout(if done { REREAD } else { RELIST }, lines.next()).await {
                Ok(Ok(event)) => match change(&event, &self.wake.session) {
                    Change::Status(state) => done = state,
                    Change::Exited => break,
                    Change::Other => {}
                },
                Ok(Err(_)) => events = None,
                Err(_) => {}
            }
        }
        self.shared.consume(&self.wake);
    }

    async fn read(&self) -> bool {
        let screen = self.api.screen(&self.wake.session).await.unwrap_or_default();
        let answer = self.marked.find(&screen);
        if let Some(answer) = &answer {
            self.shared.answer(&self.ctx, &self.wake, answer);
        }
        answer.is_some()
    }

    /// A new subscription and whether the agent has finished meanwhile.
    async fn resume(&self) -> Option<(Lines, bool)> {
        let lines = self.api.subscribe(&BTreeSet::from([self.wake.session.clone()]), false).await.ok()?;
        let now = self.api.list().await.ok()?.into_iter().find(|s| s.session == self.wake.session)?;
        Some((lines, settled(&now.state)))
    }

    async fn gone(&self) -> bool {
        self.api.list().await.is_ok_and(|l| l.iter().all(|s| s.session != self.wake.session))
    }
}

impl Herdr {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { api: Api { env }, shared, busy: Mutex::default() }
    }

    async fn watch(&self, ctx: &Ctx) -> Result<()> {
        let mut panes = BTreeSet::new();
        loop {
            let mut events = self.api.subscribe(&panes, true).await?;
            loop {
                let sessions = self.api.list().await?;
                self.shared.sync(ctx, "herdr", &sessions).await;
                self.shared.healthy("herdr");
                let now: BTreeSet<String> = sessions.into_iter().map(|s| s.session).collect();
                for wake in panes.difference(&now).filter_map(|p| self.shared.wake(&format!("herdr:{p}"))) {
                    self.shared.consume(&wake);
                }
                if now != panes {
                    panes = now;
                    break;
                }
                if let Ok(event) = tokio::time::timeout(RELIST, events.next()).await {
                    event.map_err(|_| unreachable("Herdr"))?;
                }
            }
        }
    }

    async fn prompt(&self, ctx: &Ctx, job: &dyn Job, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &['\t', '\r'])?;
        let pane = prompt.session.as_str();
        if !valid_pane(pane) {
            return Err(fail("Pass the id of a Herdr pane."));
        }
        let _busy = Busy::claim(&self.busy, pane)?;
        if self.shared.wake(&turn_key(pane)).is_some() {
            return Err(already_waiting());
        }
        let approved = job.claim("herdr-settings").await.is_ok_and(|s| s["approved"] == true);
        if !approved {
            self.api.prompt(pane, &prompt.text).await?;
            self.shared.register("herdr", vec![format!("herdr:{pane}")], &prompt);
            return Ok(json!({"delivered": true}));
        }
        let marked = Marked::new();
        let events = self.api.subscribe(&BTreeSet::from([pane.to_string()]), false).await?;
        self.api.prompt(pane, &marked.request(&prompt.text)).await?;
        let wake = self.shared.register("herdr", vec![turn_key(pane)], &prompt);
        let turn = Turn { api: self.api.clone(), shared: self.shared.clone(), ctx: ctx.clone(), wake, marked };
        tokio::spawn(turn.follow(Some(events)));
        Ok(json!({"delivered": true}))
    }
}

#[async_trait::async_trait]
impl Capability for Herdr {
    fn name(&self) -> &'static str {
        "herdr"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        (!self.api.installed()).then(|| "Install Herdr to use its panes.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        let about = "See and message the agents in Herdr panes.";
        self.api.installed().then(|| manifest("1", "Herdr", about, actions, &session_events("herdr")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("herdr");
        self.shared.watch("herdr", true, || self.watch(&ctx)).await;
        Ok(())
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        self.invoke_job(ctx, &NoJob, action, args).await
    }

    async fn invoke_job(&self, ctx: &Ctx, job: &dyn Job, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&self.api.list().await?))
            }
            "prompt" => self.prompt(ctx, job, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("herdr")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, FakeJob, LineOut, prompt, serve_lines, until};

    #[derive(Default)]
    struct World {
        panes: Vec<Value>,
        screen: String,
        prompts: Vec<String>,
        streams: Vec<LineOut>,
        subscriptions: Vec<Value>,
        error: Option<&'static str>,
    }

    struct Fake {
        bed: Bed,
        cap: Herdr,
        ctx: Ctx,
        world: Arc<Mutex<World>>,
    }

    fn pane(id: &str, status: &str) -> Value {
        json!({"pane_id": id, "agent": "codex", "name": "n", "cwd": "/a/b", "foreground_cwd": "/a/c",
            "agent_status": status})
    }

    impl Fake {
        fn new() -> Self {
            let bed = Bed::new();
            let world = Arc::new(Mutex::new(World { panes: vec![pane("w1:p1", "idle")], ..Default::default() }));
            let state = world.clone();
            serve_lines(&bed.path(".config/herdr/herdr.sock"), move |m, out| {
                let mut w = state.lock().unwrap();
                let params = &m["params"];
                let result = match m["method"].as_str().unwrap() {
                    "agent.list" => json!({"type": "agent_list", "agents": w.panes}),
                    "agent.prompt" => {
                        if let Some(code) = w.error {
                            let _ = out.send(json!({"id": "crabwire", "error": {"code": code}}));
                            return;
                        }
                        w.prompts.push(params["text"].as_str().unwrap().into());
                        json!({"type": "agent_prompted", "agent": {"pane_id": params["target"]}})
                    }
                    "events.subscribe" => {
                        w.streams.push(out.clone());
                        w.subscriptions.push(params["subscriptions"].clone());
                        json!({"type": "subscription_started"})
                    }
                    "pane.read" => json!({"type": "pane_read", "read": {"text": w.screen}}),
                    _ => unreachable!(),
                };
                let _ = out.send(json!({"id": "crabwire", "result": result}));
            });
            let cap = Herdr::new(bed.env(&[]), bed.shared.clone());
            Self { ctx: bed.ctx(Value::Null), cap, bed, world }
        }
        fn tell(&self, event: &str, data: Value) {
            for stream in &self.world.lock().unwrap().streams {
                let _ = stream.send(json!({"event": event, "data": data}));
            }
        }
        async fn send(&self, approved: bool) -> Result<Value> {
            let job = FakeJob { claim: json!({"approved": approved}), ..Default::default() };
            let result = self.cap.invoke_job(&self.ctx, &job, "prompt", prompt("w1:p1", "codex", "do")).await;
            assert_eq!(*job.claimed.lock().unwrap(), ["herdr-settings"]);
            result
        }
    }

    #[tokio::test]
    async fn panes_are_watched() {
        let f = Fake::new();
        assert!(f.cap.manifest(&f.ctx).await.is_some());
        assert_eq!(f.cap.invoke(&f.ctx, "list", json!({})).await.unwrap()["sessions"][0]["dir"], "c");
        let run = f.cap.run(f.ctx.clone());
        let check = async {
            let first = f.bed.host.wait("herdr.session", 1).await;
            assert_eq!((&first[0]["session"], &first[0]["state"]), (&json!("w1:p1"), &json!("idle")));
            until(|| f.world.lock().unwrap().subscriptions.len() == 2).await;
            assert_eq!(f.world.lock().unwrap().subscriptions[1].as_array().unwrap().len(), 3);
            f.world.lock().unwrap().panes = vec![pane("w1:p1", "ended"), pane("bad", "idle")];
            f.tell("pane.agent_status_changed", json!({"pane_id": "w1:p1"}));
            assert_eq!(f.bed.host.wait("herdr.session", 2).await[1]["state"], "unknown");
            assert_eq!(f.send(false).await.unwrap(), json!({"delivered": true}));
            assert!(f.bed.shared.wake("herdr:w1:p1").is_some());
            f.world.lock().unwrap().panes.clear();
            f.tell("pane.exited", json!({"pane_id": "w1:p1"}));
            assert_eq!(f.bed.host.wait("herdr.session", 3).await[2]["state"], "ended");
            until(|| f.bed.shared.wake("herdr:w1:p1").is_none()).await;
        };
        tokio::select! { _ = run => unreachable!(), () = check => {} }
    }

    #[tokio::test]
    async fn an_approved_turn_reads_the_marked_answer() {
        let f = Fake::new();
        assert_eq!(f.send(true).await.unwrap(), json!({"delivered": true}));
        assert!(f.bed.shared.wake("herdr:w1:p1").is_none(), "hooks must not answer it");
        assert!(f.cap.invoke(&f.ctx, "prompt", prompt("w1:p1", "codex", "do")).await.is_err(), "turn outstanding");
        let text = f.world.lock().unwrap().prompts[0].clone();
        let mark = |end: &str| {
            let word = |w: &&str| w.starts_with("CRABWIRE-") && w.ends_with(end);
            text.split_whitespace().find(word).unwrap().to_string()
        };
        f.world.lock().unwrap().screen = text.clone();
        f.tell("pane.agent_status_changed", json!({"pane_id": "w1:p1", "agent_status": "done"}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(f.bed.host.of("herdr.reply").is_empty(), "the echoed prompt is not an answer");
        f.world.lock().unwrap().screen = format!("{text}\n{}\n42\n{}\n", mark("START"), mark("END"));
        f.tell("pane.agent_status_changed", json!({"pane_id": "w1:p1", "agent_status": "idle"}));
        assert_eq!(
            f.bed.host.wait("herdr.reply", 1).await,
            [json!({"session": "w1:p1", "conversation": "h_1", "agent": "codex", "text": "42"})]
        );
    }

    #[tokio::test]
    async fn an_approved_turn_ends_with_its_pane() {
        let f = Fake::new();
        f.send(true).await.unwrap();
        f.tell("pane.exited", json!({"pane_id": "w9:p9"}));
        f.tell("pane.exited", json!({"pane_id": "w1:p1"}));
        until(|| f.bed.shared.wake("herdr-turn:w1:p1").is_none()).await;
        assert!(f.bed.host.of("herdr.reply").is_empty());
    }

    #[tokio::test]
    async fn refusals() {
        let f = Fake::new();
        f.world.lock().unwrap().error = Some("agent_blocked");
        assert!(f.send(false).await.unwrap_err().message.contains("waiting for an answer"));
        for bad in [prompt("w1", "codex", "do"), prompt("w1:p1", "codex", "a\tb"), prompt("w1:p1", "codex", "a\rb")] {
            assert!(f.cap.invoke(&f.ctx, "prompt", bad).await.is_err());
        }
        assert!(f.world.lock().unwrap().prompts.is_empty());
    }

    #[test]
    fn socket_paths() {
        let bed = Bed::new();
        let socket = |env: &[(&str, &str)]| Api { env: bed.env(env) }.socket();
        assert_eq!(socket(&[("HERDR_SOCKET_PATH", "/x")]), Some("/x".into()));
        assert_eq!(socket(&[("HERDR_SESSION", "default")]), Some(bed.path(".config/herdr/herdr.sock")));
        assert_eq!(socket(&[("HERDR_SESSION", "a.b")]), Some(bed.path(".config/herdr/sessions/a.b/herdr.sock")));
        assert_eq!(socket(&[("HERDR_SESSION", "..")]), None);
        assert!(!Api { env: bed.env(&[]) }.installed());
    }
}
