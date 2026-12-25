//! Threads of the Codex app server.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::{Env, OnDrop},
        rpc::{self, CallError, Notes, Peer},
        shared::{
            Busy, Prompt, Session, Wake, already_waiting, blocked, list_action, listing, lock, native_key, not_running,
            prompt_action, session_events, unexpected, unreachable, valid_session,
        },
        unknown_action,
    },
};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

const CALL: Duration = Duration::from_secs(5);
const RECONCILE: Duration = Duration::from_secs(5);
/// How long to wait for the text of a turn that completed without any.
const EMPTY_GRACE: Duration = Duration::from_secs(5);

pub struct Codex {
    env: Env,
    shared: Arc<Shared>,
    /// The watcher's connection.
    live: Mutex<Option<Arc<Peer>>>,
    known: Mutex<HashMap<String, Session>>,
    /// Prompted turns by turn id.
    turns: Mutex<HashMap<String, Turn>>,
    busy: Mutex<BTreeSet<String>>,
    prompted: Notify,
}

#[derive(Clone)]
struct Turn {
    thread: String,
    wake: Arc<Wake>,
    answer: Answer,
    completed: Option<Instant>,
}

/// The best agent message seen so far.
#[derive(Clone, Default)]
struct Answer {
    text: String,
    last: bool,
}

impl Answer {
    /// Offers the next message in order: a final answer beats one without a phase, a later one an earlier one.
    fn offer(&mut self, item: &Value) {
        let last = match item["phase"].as_str() {
            Some("final_answer") => true,
            None => false,
            Some(_) => return,
        };
        let text = item["text"].as_str().unwrap_or_default();
        if item["type"] == "agentMessage" && !text.trim().is_empty() && (last || !self.last) {
            *self = Self { text: text.into(), last };
        }
    }
}

enum Status {
    Idle,
    Working,
    Blocked,
    Gone,
}

fn status(thread: &Value) -> Status {
    let status = &thread["status"];
    let flags = status["activeFlags"].as_array().into_iter().flatten().filter_map(Value::as_str);
    match status["type"].as_str().or(status.as_str()) {
        Some("active") if flags.into_iter().any(|f| ["waitingOnApproval", "waitingOnUserInput"].contains(&f)) => {
            Status::Blocked
        }
        Some("active") => Status::Working,
        Some("notLoaded") => Status::Gone,
        _ => Status::Idle,
    }
}

fn session(id: &str, thread: &Value) -> Session {
    let state = match status(thread) {
        Status::Working => "working",
        Status::Blocked => "blocked",
        Status::Gone => "ended",
        Status::Idle if thread["status"]["type"] == "idle" || thread["status"] == "idle" => "idle",
        Status::Idle => "unknown",
    };
    let text = |key: &str| thread[key].as_str().unwrap_or_default();
    Session::new("codex", id, "codex", state).name(text("name")).dir(text("cwd"))
}

fn refused(e: CallError) -> crate::Error {
    match e {
        CallError::Rpc { .. } => fail("Codex refused the request."),
        _ => unreachable("Codex"),
    }
}

impl Codex {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self {
            env,
            shared,
            live: Mutex::default(),
            known: Mutex::default(),
            turns: Mutex::default(),
            busy: Mutex::default(),
            prompted: Notify::new(),
        }
    }

    fn socket(&self) -> PathBuf {
        rpc::socket_path(&self.env, "CRABWIRE_CODEX_SOCKET", || {
            let home = self.env.get("CODEX_HOME").map(PathBuf::from);
            home.unwrap_or_else(|| self.env.home().join(".codex")).join("app-server-control/app-server-control.sock")
        })
    }

    fn installed(&self) -> bool {
        cfg!(unix)
            && (self.env.get("CRABWIRE_CODEX_SOCKET").is_some()
                || rpc::is_socket(&self.socket())
                || self.env.which("codex").is_some())
    }

    async fn connect(&self) -> Result<(Peer, Notes)> {
        let open = async {
            let socket = rpc::connect(&self.socket()).await.ok()?;
            Some(tokio_tungstenite::client_async("ws://localhost/rpc", socket).await.ok()?.0)
        };
        let socket = tokio::time::timeout(CALL, open).await.ok().flatten().ok_or_else(|| unreachable("Codex"))?;
        // Requests from the server are approvals; they stay with the user.
        let (peer, notes) = Peer::websocket(socket, Duration::from_secs(15), rpc::ignore_all);
        let info = json!({"name": "crabwire", "title": "crabwire", "version": env!("CARGO_PKG_VERSION")});
        let hello = json!({"clientInfo": info, "capabilities": {"experimentalApi": true}});
        peer.call("initialize", hello, CALL).await.map_err(refused)?;
        peer.notify("initialized", json!({}));
        Ok((peer, notes))
    }

    /// The watcher's connection, else a new one.
    async fn peer(&self) -> Result<Arc<Peer>> {
        let live = lock(&self.live).clone().filter(|p| !p.closed());
        match live {
            Some(peer) => Ok(peer),
            None => Ok(Arc::new(self.connect().await?.0)),
        }
    }

    async fn read(&self, peer: &Peer, id: &str) -> Result<Value, CallError> {
        let mut result = peer.call("thread/read", json!({"threadId": id, "includeTurns": false}), CALL).await?;
        Ok(result["thread"].take())
    }

    async fn sessions(&self, peer: &Peer) -> Result<Vec<Session>> {
        let mut ids: Vec<String> = vec![];
        let mut params = json!({});
        for _ in 0..32 {
            let page = peer.call("thread/loaded/list", params, CALL).await.map_err(refused)?;
            let rows = page["data"].as_array().ok_or_else(|| unexpected("Codex"))?;
            ids.extend(rows.iter().filter_map(Value::as_str).filter(|id| valid_session(id)).map(Into::into));
            let Some(cursor) = page["nextCursor"].as_str() else { break };
            params = json!({"cursor": cursor});
        }
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        let read = |id: String| async move {
            let thread = self.read(peer, &id).await;
            (id, thread)
        };
        let threads: Vec<_> = stream::iter(ids).map(read).buffered(8).collect().await;
        if peer.closed() {
            return Err(unreachable("Codex"));
        }
        let mut known = lock(&self.known);
        // A thread that cannot be read keeps its last report.
        let last = |id: &str| known.get(id).cloned();
        let sessions: Vec<Session> = threads
            .into_iter()
            .filter_map(|(id, thread)| thread.map(|t| session(&id, &t)).ok().or_else(|| last(&id)))
            .collect();
        *known = sessions.iter().map(|s| (s.session.clone(), s.clone())).collect();
        Ok(sessions)
    }

    async fn watch(&self, ctx: &Ctx) -> Result<()> {
        let (peer, mut notes) = self.connect().await?;
        let peer = Arc::new(peer);
        *lock(&self.live) = Some(peer.clone());
        let _clear = OnDrop(|| *lock(&self.live) = None);
        let mut tick = tokio::time::interval(RECONCILE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => self.reconcile(ctx, &peer).await?,
                () = self.prompted.notified() => self.check_turns(ctx, &peer).await,
                note = notes.recv() => {
                    let note = note.ok_or_else(|| unreachable("Codex"))?;
                    self.note(ctx, &peer, &note).await?;
                }
            }
        }
    }

    async fn reconcile(&self, ctx: &Ctx, peer: &Peer) -> Result<()> {
        let sessions = self.sessions(peer).await?;
        self.shared.sync(ctx, "codex", &sessions).await;
        self.shared.healthy("codex");
        self.check_turns(ctx, peer).await;
        Ok(())
    }

    async fn note(&self, ctx: &Ctx, peer: &Peer, note: &Value) -> Result<()> {
        let params = &note["params"];
        match note["method"].as_str().unwrap_or_default() {
            "thread/status/changed" | "thread/closed" => self.reconcile(ctx, peer).await?,
            "item/completed" => {
                let id = params["turnId"].as_str().unwrap_or_default();
                if let Some(turn) = lock(&self.turns).get_mut(id).filter(|t| params["threadId"] == *t.thread) {
                    turn.answer.offer(&params["item"]);
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                let id = turn["id"].as_str().unwrap_or_default();
                self.settle(ctx, peer, id, turn["status"].as_str().unwrap_or_default()).await;
            }
            _ => {}
        }
        Ok(())
    }

    /// Looks up every open turn, for whatever notifications were missed.
    async fn check_turns(&self, ctx: &Ctx, peer: &Peer) {
        let turns: Vec<(String, Turn)> = lock(&self.turns).iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (id, turn) in turns {
            if !self.shared.alive(&turn.wake) {
                lock(&self.turns).remove(&id);
            } else if let Ok(Some((row, _))) = self.locate(peer, &turn.thread, &id).await {
                self.settle(ctx, peer, &id, row["status"].as_str().unwrap_or_default()).await;
            }
        }
    }

    async fn settle(&self, ctx: &Ctx, peer: &Peer, id: &str, status: &str) {
        let Some(mut turn) = lock(&self.turns).get(id).cloned() else { return };
        match status {
            "completed" => {
                if turn.answer.text.is_empty() {
                    turn.answer.text = self.history(peer, &turn.thread, id).await.unwrap_or_default();
                }
                let since = *lock(&self.turns)
                    .get_mut(id)
                    .map_or(&mut None, |t| &mut t.completed)
                    .get_or_insert_with(Instant::now);
                if turn.answer.text.is_empty() && since.elapsed() < EMPTY_GRACE {
                    return;
                }
                self.shared.answer(ctx, &turn.wake, &turn.answer.text);
            }
            "failed" | "interrupted" => self.shared.consume(&turn.wake),
            _ => return,
        }
        lock(&self.turns).remove(id);
    }

    /// The row of one turn, newest first, and the cursor that leads back to it.
    async fn locate(&self, peer: &Peer, thread: &str, id: &str) -> Result<Option<(Value, Value)>, CallError> {
        let mut params = json!({"threadId": thread, "limit": 1, "itemsView": "notLoaded"});
        for _ in 0..8 {
            let mut page = peer.call("thread/turns/list", params.clone(), CALL).await?;
            if page["data"][0]["id"] == id {
                return Ok(Some((page["data"][0].take(), page["backwardsCursor"].take())));
            }
            if !page["nextCursor"].is_string() {
                break;
            }
            params["cursor"] = page["nextCursor"].take();
        }
        Ok(None)
    }

    /// The answer of a completed turn from the saved history.
    async fn history(&self, peer: &Peer, thread: &str, id: &str) -> Result<String, CallError> {
        let mut answer = Answer::default();
        if self.read(peer, thread).await?["historyMode"] == "legacy" {
            let cursor = self.locate(peer, thread, id).await?.map(|t| t.1).filter(|c| c.is_string());
            let Some(cursor) = cursor else { return Ok(answer.text) };
            let params = json!({
                "threadId": thread, "cursor": cursor, "limit": 1, "sortDirection": "asc", "itemsView": "full",
            });
            let page = peer.call("thread/turns/list", params, CALL).await?;
            let turn = page["data"].as_array().into_iter().flatten().find(|t| t["id"] == id);
            turn.and_then(|t| t["items"].as_array()).into_iter().flatten().for_each(|item| answer.offer(item));
            return Ok(answer.text);
        }
        let mut params = json!({"threadId": thread, "turnId": id, "limit": 16, "sortDirection": "desc"});
        for _ in 0..8 {
            let mut page = peer.call("thread/items/list", params.clone(), CALL).await?;
            for row in page["data"].as_array().into_iter().flatten() {
                let mut found = Answer::default();
                found.offer(row.get("item").unwrap_or(row));
                // Newest first, so only a final answer may still replace what was found.
                if found.last {
                    return Ok(found.text);
                }
                if answer.text.is_empty() {
                    answer = found;
                }
            }
            if !page["nextCursor"].is_string() {
                break;
            }
            params["cursor"] = page["nextCursor"].take();
        }
        Ok(answer.text)
    }

    async fn prompt(&self, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &[])?;
        let thread = prompt.session.as_str();
        if !valid_session(thread) {
            return Err(not_running());
        }
        let _busy = Busy::claim(&self.busy, thread)?;
        let key = native_key("codex", thread);
        if self.shared.wake(&key).is_some() {
            return Err(already_waiting());
        }
        let peer = self.peer().await?;
        let now = self.read(&peer, thread).await.map_err(|e| match e {
            CallError::Rpc { .. } => not_running(),
            e => refused(e),
        })?;
        let input = json!([{"type": "text", "text": prompt.text, "text_elements": []}]);
        let turn = match status(&now) {
            Status::Gone => return Err(not_running()),
            Status::Blocked => return Err(blocked()),
            Status::Idle => {
                let started = peer.call("turn/start", json!({"threadId": thread, "input": input}), CALL).await;
                started.map_err(refused)?["turn"]["id"].take()
            }
            Status::Working => self.steer(&peer, thread, input).await?,
        };
        let turn = turn.as_str().ok_or_else(|| unexpected("Codex"))?.to_string();
        let wake = self.shared.register("codex", vec![key], &prompt);
        let open = Turn { thread: thread.into(), wake, answer: Answer::default(), completed: None };
        lock(&self.turns).insert(turn, open);
        self.prompted.notify_one();
        Ok(json!({"delivered": true}))
    }

    /// Adds the message to the turn that is running now.
    async fn steer(&self, peer: &Peer, thread: &str, input: Value) -> Result<Value> {
        let params = json!({"threadId": thread, "limit": 1, "itemsView": "notLoaded"});
        let mut page = peer.call("thread/turns/list", params, CALL).await.map_err(refused)?;
        let turn = page["data"][0].take();
        if turn["status"] != "inProgress" || !turn["id"].is_string() {
            return Err(fail("The Codex turn just ended. Try again."));
        }
        let params = json!({"threadId": thread, "expectedTurnId": turn["id"], "input": input});
        let steered = peer.call("turn/steer", params, CALL).await.map_err(refused)?;
        if steered["turnId"] == turn["id"] { Ok(turn["id"].clone()) } else { Err(unexpected("Codex")) }
    }
}

#[async_trait::async_trait]
impl Capability for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        (!self.installed()).then(|| "Install Codex to use its threads.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        let about = "See and message Codex threads on this computer.";
        self.installed().then(|| manifest("1.0.0", "Codex", about, actions, &session_events("codex")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("codex");
        self.shared.watch("codex", true, || self.watch(&ctx)).await;
        Ok(())
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&self.sessions(&*self.peer().await?).await?))
            }
            "prompt" => self.prompt(&args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("codex")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, LineOut, prompt, serve_ws, until};

    #[derive(Default)]
    struct World {
        status: Value,
        mode: &'static str,
        turn_status: &'static str,
        items: Vec<Value>,
        calls: Vec<(String, Value)>,
        outs: Vec<LineOut>,
        broken: bool,
    }

    struct Fake {
        bed: Bed,
        cap: Arc<Codex>,
        ctx: Ctx,
        world: Arc<Mutex<World>>,
    }

    fn respond(w: &mut World, method: &str, p: &Value) -> Result<Value, i64> {
        Ok(match method {
            "initialize" => json!({}),
            "thread/loaded/list" if p["cursor"].is_null() => json!({"data": ["t1"], "nextCursor": "more"}),
            "thread/loaded/list" => json!({"data": ["t1", "t2"], "nextCursor": null}),
            "thread/read" if p["threadId"] == "t2" || w.broken => return Err(-32600),
            "thread/read" => {
                json!({"thread": {"id": "t1", "name": "fix", "cwd": "/a/repo", "status": w.status, "historyMode": w.mode}})
            }
            "turn/start" => json!({"turn": {"id": "u1"}}),
            "turn/steer" => json!({"turnId": p["expectedTurnId"]}),
            "thread/turns/list" => {
                let items = if p["itemsView"] == "full" { w.items.clone() } else { vec![] };
                assert!(items.is_empty() || p["cursor"] == "back");
                json!({"data": [{"id": "u1", "status": w.turn_status, "items": items}], "backwardsCursor": "back"})
            }
            "thread/items/list" => {
                json!({"data": w.items.iter().rev().map(|i| json!({"item": i})).collect::<Vec<_>>()})
            }
            _ => return Err(-32601),
        })
    }

    impl Fake {
        fn new() -> Self {
            let bed = Bed::new();
            let world = World { status: json!({"type": "idle"}), turn_status: "inProgress", ..Default::default() };
            let world = Arc::new(Mutex::new(world));
            let path = bed.path(".codex/app-server-control/app-server-control.sock");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let listener = tokio::net::UnixListener::bind(path).unwrap();
            let state = world.clone();
            let handle = Arc::new(move |m: Value, out: &LineOut| {
                assert!(m.get("jsonrpc").is_none());
                let mut w = state.lock().unwrap();
                let method = m["method"].as_str().unwrap().to_string();
                w.calls.push((method.clone(), m["params"].clone()));
                if m["id"].is_null() {
                    return w.outs.push(out.clone());
                }
                let _ = out.send(match respond(&mut w, &method, &m["params"]) {
                    Ok(result) => json!({"id": m["id"], "result": result}),
                    Err(code) => json!({"id": m["id"], "error": {"code": code, "message": "no"}}),
                });
            });
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve_ws(socket, handle.clone()));
                }
            });
            let cap = Arc::new(Codex::new(bed.env(&[]), bed.shared.clone()));
            let ctx = bed.ctx(Value::Null);
            let (running, context) = (cap.clone(), ctx.clone());
            tokio::spawn(async move { running.run(context).await });
            Self { ctx, cap, bed, world }
        }
        fn tell(&self, method: &str, params: Value) {
            self.world.lock().unwrap().outs.retain(|o| o.send(json!({"method": method, "params": params})).is_ok());
        }
        fn item(&self, phase: Value, text: &str) {
            let item = json!({"type": "agentMessage", "phase": phase, "text": text});
            self.tell("item/completed", json!({"threadId": "t1", "turnId": "u1", "item": item}));
        }
        fn complete(&self, status: &str) {
            self.tell("turn/completed", json!({"threadId": "t1", "turn": {"id": "u1", "status": status}}));
        }
        async fn send(&self) -> Result<Value> {
            self.cap.invoke(&self.ctx, "prompt", prompt("t1", "codex", "do")).await
        }
        fn called(&self, method: &str) -> Vec<Value> {
            let world = self.world.lock().unwrap();
            world.calls.iter().filter(|c| c.0 == method).map(|c| c.1.clone()).collect()
        }
        fn pending(&self) -> bool {
            self.bed.shared.wake("native:codex:t1").is_some()
        }
    }

    #[tokio::test]
    async fn a_new_turn_is_answered_with_its_final_message() {
        let f = Fake::new();
        assert_eq!(f.cap.manifest(&f.ctx).await.unwrap()["version"], "1.0.0");
        let reports = f.bed.host.wait("codex.session", 1).await;
        assert_eq!(
            reports[0],
            json!({"harness": "codex", "session": "t1", "agent": "codex", "name": "fix", "dir": "repo",
                "state": "idle", "detail": ""})
        );
        assert_eq!(f.send().await.unwrap(), json!({"delivered": true}));
        assert_eq!(
            f.called("turn/start"),
            [json!({"threadId": "t1", "input": [{"type": "text", "text": "do", "text_elements": []}]})]
        );
        assert!(f.send().await.is_err(), "one wake per thread");
        f.item(json!("commentary"), "thinking");
        f.item(json!("final_answer"), "42");
        f.item(Value::Null, "later");
        f.complete("completed");
        assert_eq!(f.bed.host.wait("codex.reply", 1).await[0]["text"], "42");
        until(|| !f.pending()).await;
    }

    #[tokio::test]
    async fn a_running_turn_is_steered() {
        let f = Fake::new();
        f.bed.host.wait("codex.session", 1).await;
        f.world.lock().unwrap().status = json!({"type": "active", "activeFlags": []});
        f.send().await.unwrap();
        assert_eq!(f.called("turn/steer")[0]["expectedTurnId"], "u1");
        assert!(f.called("turn/start").is_empty());
        f.complete("interrupted");
        until(|| !f.pending()).await;
        assert!(f.bed.host.of("codex.reply").is_empty());
        f.world.lock().unwrap().turn_status = "completed";
        assert!(f.send().await.is_err(), "no turn to steer");
    }

    #[tokio::test]
    async fn blocked_and_unloaded_threads_are_refused() {
        let f = Fake::new();
        for status in [json!({"type": "active", "activeFlags": ["waitingOnApproval"]}), json!({"type": "notLoaded"})] {
            f.world.lock().unwrap().status = status;
            assert!(f.send().await.is_err());
        }
        assert!(f.cap.invoke(&f.ctx, "prompt", prompt("t2", "codex", "do")).await.is_err());
    }

    #[tokio::test]
    async fn an_answer_missing_from_the_events_comes_from_history() {
        for mode in ["paginated", "legacy"] {
            let f = Fake::new();
            f.bed.host.wait("codex.session", 1).await;
            let message = |phase: Value, text: &str| json!({"type": "agentMessage", "phase": phase, "text": text});
            f.world.lock().unwrap().items = vec![message(json!("final_answer"), "saved"), message(Value::Null, "x")];
            f.world.lock().unwrap().mode = mode;
            f.send().await.unwrap();
            f.complete("completed");
            assert_eq!(f.bed.host.wait("codex.reply", 1).await[0]["text"], "saved", "{mode}");
        }
    }

    #[tokio::test]
    async fn a_reconnect_resumes_the_turn() {
        let f = Fake::new();
        f.bed.host.wait("codex.session", 1).await;
        f.send().await.unwrap();
        {
            let mut w = f.world.lock().unwrap();
            w.turn_status = "completed";
            w.items = vec![json!({"type": "agentMessage", "text": "after"})];
            for out in w.outs.drain(..) {
                let _ = out.send(Value::Null);
            }
        }
        assert_eq!(f.bed.host.wait("codex.reply", 1).await[0]["text"], "after");
    }

    #[tokio::test]
    async fn an_unreadable_thread_keeps_its_report() {
        let f = Fake::new();
        let list = || f.cap.invoke(&f.ctx, "list", json!({}));
        let before = list().await.unwrap();
        f.world.lock().unwrap().broken = true;
        assert_eq!(list().await.unwrap(), before);
    }
}
