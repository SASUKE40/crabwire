//! Sessions of DeepSeek Harness, through the plugin that listens in the state directory.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::Env,
        rpc::{self, Lines},
        shared::{
            Busy, Prompt, Session, already_waiting, blocked, list_action, listing, lock, native_key, not_running,
            prompt_action, session_events, unexpected, unreachable, valid_session,
        },
        unknown_action,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

const EXCHANGE: Duration = Duration::from_secs(5);
const RECONCILE: Duration = Duration::from_secs(5);
const BUFFER: usize = 32;
const NAME: &str = "DeepSeek Harness";

pub struct Dsh {
    env: Env,
    shared: Arc<Shared>,
    busy: Mutex<BTreeSet<String>>,
    /// Receipt of the open prompt per session.
    receipts: Mutex<HashMap<String, String>>,
    /// Events that arrived while a prompt had no answer yet.
    early: Mutex<VecDeque<Value>>,
}

async fn request(ctx: &Ctx, message: Value) -> Result<(Value, Lines)> {
    let exchange = async {
        let mut lines = Lines::open(&ctx.dir.join("dsh.sock")).await.ok()?;
        Some((lines.exchange(&message, EXCHANGE).await.ok()?, lines))
    };
    let done = tokio::time::timeout(EXCHANGE, exchange).await.ok().flatten();
    let (mut reply, lines) = done.ok_or_else(|| unreachable(NAME))?;
    match reply["error"]["code"].as_str() {
        Some("agent_blocked") => return Err(blocked()),
        Some("agent_not_running") => return Err(not_running()),
        Some(_) => return Err(fail("DeepSeek Harness refused the request.")),
        None => {}
    }
    if reply["result"].is_object() { Ok((reply["result"].take(), lines)) } else { Err(unexpected(NAME)) }
}

async fn sessions(ctx: &Ctx) -> Result<Vec<Session>> {
    let (result, _) = request(ctx, json!({"method": "list"})).await?;
    let rows = result["sessions"].as_array().ok_or_else(|| unexpected(NAME))?;
    let session = |row: &Value| {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let id = Some(text("id")).filter(|id| valid_session(id))?;
        Some(Session::new("dsh", id, "dsh", text("state")).name(text("name")).dir(text("dir")))
    };
    Ok(rows.iter().filter_map(session).collect())
}

impl Dsh {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, busy: Mutex::default(), receipts: Mutex::default(), early: Mutex::default() }
    }

    fn installed(&self, ctx: &Ctx) -> bool {
        cfg!(unix) && (rpc::is_socket(&ctx.dir.join("dsh.sock")) || self.env.which("dsh").is_some())
    }

    async fn watch(&self, ctx: &Ctx) -> Result<()> {
        let (result, mut events) = request(ctx, json!({"method": "subscribe"})).await?;
        if result["subscribed"] != true {
            return Err(unexpected(NAME));
        }
        let mut known: HashMap<String, Session> = HashMap::new();
        let mut tick = tokio::time::interval(RECONCILE);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let now = sessions(ctx).await?;
                    self.shared.sync(ctx, "dsh", &now).await;
                    self.shared.healthy("dsh");
                    known = now.into_iter().map(|s| (s.session.clone(), s)).collect();
                    let busy = lock(&self.busy).clone();
                    let gone = |id: &str| known.get(id).is_none_or(|s| s.state == "ended") && !busy.contains(id);
                    let gone: Vec<String> = lock(&self.receipts).keys().filter(|id| gone(id)).cloned().collect();
                    gone.iter().for_each(|id| self.end(id));
                }
                event = events.next() => {
                    let event = event.map_err(|_| unreachable(NAME))?;
                    if let Some(session) = known.get_mut(event["session"].as_str().unwrap_or_default()) {
                        let state = event["state"].as_str().filter(|_| event["event"] == "state");
                        if let Some(state) = state {
                            session.state = Session::new("", "", "", state).state;
                            self.shared.report(ctx, "dsh", session).await;
                        }
                    }
                    self.event(ctx, event);
                }
            }
        }
    }

    /// Settles the open prompt an event belongs to, or keeps the event while a prompt is being sent.
    fn event(&self, ctx: &Ctx, event: Value) {
        let session = event["session"].as_str().unwrap_or_default().to_string();
        {
            // Held for the whole decision, so that no event slips past `prompt` while it stores the receipt.
            let mut early = lock(&self.early);
            if lock(&self.busy).contains(&session) && !lock(&self.receipts).contains_key(&session) {
                if early.len() >= BUFFER {
                    early.pop_front();
                }
                return early.push_back(event);
            }
        }
        self.settle(ctx, &session, &event);
    }

    fn settle(&self, ctx: &Ctx, session: &str, event: &Value) {
        let Some(receipt) = lock(&self.receipts).get(session).cloned() else { return };
        if event["event"] == "state" && event["state"] == "ended" {
            return self.end(session);
        }
        let ours = event["messageIds"].as_array().is_some_and(|ids| ids.iter().any(|id| *id == *receipt));
        if event["event"] == "final" && ours {
            if let Some(wake) = self.shared.wake(&native_key("dsh", session)) {
                self.shared.answer(ctx, &wake, event["text"].as_str().unwrap_or_default());
            }
            lock(&self.receipts).remove(session);
        }
    }

    fn end(&self, session: &str) {
        lock(&self.receipts).remove(session);
        if let Some(wake) = self.shared.wake(&native_key("dsh", session)) {
            self.shared.consume(&wake);
        }
    }

    async fn prompt(&self, ctx: &Ctx, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &[])?;
        let session = prompt.session.clone();
        let _busy = Busy::claim(&self.busy, &session)?;
        let key = native_key("dsh", &session);
        if self.shared.wake(&key).is_some() {
            return Err(already_waiting());
        }
        lock(&self.receipts).remove(&session);
        lock(&self.early).retain(|e| e["session"] != *session);
        let message = json!({"method": "prompt", "session": session, "text": prompt.text});
        let (result, _) = request(ctx, message).await?;
        let receipt = result["receipt"]["messageId"].as_str().ok_or_else(|| unexpected(NAME))?;
        self.shared.register("dsh", vec![key], &prompt);
        let early = {
            let mut early = lock(&self.early);
            lock(&self.receipts).insert(session.clone(), receipt.into());
            let all = std::mem::take(&mut *early).into_iter();
            let (ours, others): (Vec<Value>, _) = all.partition(|e| e["session"] == *session);
            *early = others.into();
            ours
        };
        early.iter().for_each(|event| self.settle(ctx, &session, event));
        Ok(json!({"delivered": true}))
    }
}

#[async_trait::async_trait]
impl Capability for Dsh {
    fn name(&self) -> &'static str {
        "dsh"
    }

    async fn unavailable(&self, ctx: &Ctx) -> Option<String> {
        (!self.installed(ctx)).then(|| "Install DeepSeek Harness and its crabwire plugin.".into())
    }

    async fn manifest(&self, ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        let about = "See and message DeepSeek Harness sessions.";
        self.installed(ctx).then(|| manifest("1", NAME, about, actions, &session_events("dsh")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("dsh");
        self.shared.watch("dsh", true, || self.watch(&ctx)).await;
        Ok(())
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&sessions(ctx).await?))
            }
            "prompt" => self.prompt(ctx, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("dsh")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, LineOut, prompt, serve_lines, until};

    #[derive(Default)]
    struct World {
        sessions: Vec<Value>,
        subscribers: Vec<LineOut>,
        prompts: Vec<LineOut>,
        /// Leave prompts open so that the test answers them.
        hold: bool,
        error: Option<&'static str>,
    }

    fn setup() -> (Bed, Arc<Dsh>, Ctx, Arc<Mutex<World>>) {
        let bed = Bed::new();
        let row = json!({"id": "s1", "name": "n", "dir": "/a/repo", "state": "idle"});
        let world = Arc::new(Mutex::new(World { sessions: vec![row], ..Default::default() }));
        let state = world.clone();
        serve_lines(&bed.path("dsh.sock"), move |m, out| {
            let mut w = state.lock().unwrap();
            let reply = match m["method"].as_str().unwrap() {
                "list" => json!({"result": {"sessions": w.sessions}}),
                "subscribe" => {
                    w.subscribers.push(out.clone());
                    json!({"result": {"subscribed": true}})
                }
                _ if w.hold => return w.prompts.push(out.clone()),
                _ => match w.error {
                    Some(code) => json!({"error": {"code": code}}),
                    None => json!({"result": {"receipt": {"messageId": "m1"}}}),
                },
            };
            let _ = out.send(reply);
        });
        let cap = Arc::new(Dsh::new(bed.env(&[]), bed.shared.clone()));
        let ctx = bed.ctx(Value::Null);
        let (running, context) = (cap.clone(), ctx.clone());
        tokio::spawn(async move { running.run(context).await });
        (bed, cap, ctx, world)
    }

    fn tell(world: &Mutex<World>, event: Value) {
        for out in &world.lock().unwrap().subscribers {
            let _ = out.send(event.clone());
        }
    }

    #[tokio::test]
    async fn finals_answer_the_receipt() {
        let (bed, cap, ctx, world) = setup();
        assert!(cap.manifest(&ctx).await.is_some());
        assert_eq!(bed.host.wait("dsh.session", 1).await[0]["dir"], "repo");
        cap.invoke(&ctx, "prompt", prompt("s1", "dsh", "do")).await.unwrap();
        assert!(cap.invoke(&ctx, "prompt", prompt("s1", "dsh", "do")).await.is_err());
        tell(&world, json!({"event": "state", "session": "s1", "state": "working"}));
        assert_eq!(bed.host.wait("dsh.session", 2).await[1]["state"], "working");
        tell(&world, json!({"event": "final", "session": "s1", "text": "other", "messageIds": ["m0"]}));
        tell(&world, json!({"event": "final", "session": "s1", "text": "done", "messageIds": ["m0", "m1"]}));
        assert_eq!(bed.host.wait("dsh.reply", 1).await[0]["text"], "done");
        until(|| bed.shared.wake("native:dsh:s1").is_none()).await;
        cap.invoke(&ctx, "prompt", prompt("s1", "dsh", "do")).await.unwrap();
        tell(&world, json!({"event": "state", "session": "s1", "state": "ended"}));
        until(|| bed.shared.wake("native:dsh:s1").is_none()).await;
        world.lock().unwrap().error = Some("agent_blocked");
        assert!(cap.invoke(&ctx, "prompt", prompt("s1", "dsh", "do")).await.is_err());
    }

    #[tokio::test]
    async fn a_final_may_come_before_the_receipt() {
        let (bed, cap, ctx, world) = setup();
        bed.host.wait("dsh.session", 1).await;
        world.lock().unwrap().hold = true;
        let sending = tokio::spawn(async move { cap.invoke(&ctx, "prompt", prompt("s1", "dsh", "do")).await });
        until(|| !world.lock().unwrap().prompts.is_empty()).await;
        tell(&world, json!({"event": "final", "session": "s1", "text": "fast", "messageIds": ["m1"]}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = world.lock().unwrap().prompts[0].send(json!({"result": {"receipt": {"messageId": "m1"}}}));
        sending.await.unwrap().unwrap();
        assert_eq!(bed.host.wait("dsh.reply", 1).await[0]["text"], "fast");
    }
}
