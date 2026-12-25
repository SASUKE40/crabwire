//! Sessions reported by hooks of local tools. The hook socket hands its parsed lines to [`Shared::hook_event`],
//! [`Shared::hook_memory`] and [`Shared::hook_subscribe`].

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, fail, manifest,
        proc::OnDrop,
        shared::{
            Prompt, Session, already_waiting, blocked, lock, native_key, prompt_action, session_events, valid_agent,
            valid_session,
        },
        unknown_action,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::Instant,
};

const QUEUE: usize = 64;
const SUBSCRIPTIONS: usize = 32;
const WRITE_LIMIT: Duration = Duration::from_millis(500);

/// One event line of the hook socket (section 10.3). Absent fields are empty; `text` and `conversation`
/// distinguish absent from empty.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HookEvent {
    pub harness: String,
    pub session_id: String,
    /// A native event name, or a word of the neutral format.
    pub hook_event_name: String,
    pub dir: String,
    pub name: String,
    pub notification_type: String,
    pub ade: String,
    pub pane_id: String,
    pub rex_block: String,
    pub text: Option<String>,
    pub conversation: Option<String>,
}

type Key = (String, String);

enum Item {
    Event(Box<HookEvent>, Instant),
    /// A finished `memory.sync` payload.
    Memory(Value),
    /// A subscription of this session was opened or closed.
    Reader(Key),
}

#[derive(Default)]
pub struct HookBus {
    state: Mutex<BusState>,
    ready: Notify,
}

#[derive(Default)]
struct BusState {
    queue: VecDeque<Item>,
    subscriptions: HashMap<Key, (u64, mpsc::Sender<WakeLine>)>,
    next: u64,
}

/// A line for a subscriber. Call [`WakeLine::written`] once it is on the socket; dropping it means it failed.
pub struct WakeLine {
    /// JSON without the line end.
    pub line: String,
    done: oneshot::Sender<()>,
}

impl WakeLine {
    pub fn written(self) {
        let _ = self.done.send(());
    }
}

/// An open `wakes` connection. Its `lines` end when the companion closes it; dropping it ends the subscription.
pub struct Subscription {
    pub lines: mpsc::Receiver<WakeLine>,
    shared: Arc<Shared>,
    key: Key,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.shared.hooks.close(&self.key, self.id);
    }
}

impl HookBus {
    /// Items wait here while the companion is not connected.
    fn push(&self, item: Item) -> bool {
        let mut state = lock(&self.state);
        if let Item::Reader(key) = &item {
            if state.queue.iter().any(|i| matches!(i, Item::Reader(k) if k == key)) {
                return true;
            }
        } else if state.queue.len() >= QUEUE {
            // The end of a turn may carry the answer to a message, so an older state makes room for it.
            let replaced = state.queue.iter().position(|i| matches!(i, Item::Event(e, _) if !ends_turn(e)));
            match (&item, replaced) {
                (Item::Event(event, _), Some(at)) if ends_turn(event) => state.queue.remove(at),
                _ => return false,
            };
        }
        state.queue.push_back(item);
        self.ready.notify_one();
        true
    }

    async fn pop(&self) -> Item {
        loop {
            if let Some(item) = lock(&self.state).queue.pop_front() {
                return item;
            }
            self.ready.notified().await;
        }
    }

    fn subscriber(&self, key: &Key) -> Option<(u64, mpsc::Sender<WakeLine>)> {
        lock(&self.state).subscriptions.get(key).cloned()
    }

    fn close(&self, key: &Key, id: u64) {
        let mut state = lock(&self.state);
        if state.subscriptions.get(key).is_some_and(|s| s.0 == id) {
            state.subscriptions.remove(key);
            drop(state);
            self.push(Item::Reader(key.clone()));
        }
    }
}

impl Shared {
    /// Queues a hook event. An error means that the queue is full and `hook_queue` was raised.
    pub fn hook_event(&self, event: HookEvent) -> Result<()> {
        self.queue_hook(Item::Event(Box::new(event), Instant::now()))
    }

    /// Queues a `memory.sync` payload.
    pub fn hook_memory(&self, payload: Value) -> Result<()> {
        self.queue_hook(Item::Memory(payload))
    }

    fn queue_hook(&self, item: Item) -> Result<()> {
        let queued = self.hooks.push(item);
        self.hook_overflow(!queued);
        if queued { Ok(()) } else { Err(fail("Too many hook events are waiting.")) }
    }

    /// Raises or clears `hook_queue`; also for the connection limit of the socket.
    pub fn hook_overflow(&self, failed: bool) {
        self.problem("hooks", "hook_queue", failed);
    }

    /// Opens the only subscription of a session.
    pub fn hook_subscribe(self: &Arc<Self>, harness: &str, session: &str) -> Result<Subscription> {
        if !valid_agent(harness) || !valid_session(session) {
            return Err(fail("The agent or session name is not valid."));
        }
        let key = (harness.to_string(), session.to_string());
        let (sender, lines) = mpsc::channel(1);
        let mut state = lock(&self.hooks.state);
        if state.subscriptions.len() >= SUBSCRIPTIONS || state.subscriptions.contains_key(&key) {
            return Err(fail("This session already waits for messages, or too many sessions do."));
        }
        state.next += 1;
        let id = state.next;
        state.subscriptions.insert(key.clone(), (id, sender));
        drop(state);
        self.hooks.push(Item::Reader(key.clone()));
        Ok(Subscription { lines, shared: self.clone(), key, id })
    }
}

fn stream_key((harness, session): &Key) -> String {
    format!("stream:{harness}:{session}")
}

/// The state an event stands for; `None` drops it.
fn state_of(event: &HookEvent) -> Option<&'static str> {
    let name = event.hook_event_name.as_str();
    let native = match (event.harness.as_str(), name) {
        ("claude-code" | "codex" | "antigravity", "SessionStart") => Some("idle"),
        ("claude-code", "StopFailure") | ("codex", "Interrupt") => Some("idle"),
        ("claude-code" | "codex", "UserPromptSubmit" | "PreToolUse") => Some("working"),
        ("antigravity", "PreInvocation") => Some("working"),
        ("claude-code" | "codex", "PermissionRequest") => Some("blocked"),
        ("claude-code" | "codex" | "antigravity", "Stop") => Some("done"),
        ("claude-code" | "codex", "SessionEnd") => Some("ended"),
        ("claude-code", "Notification") => match event.notification_type.as_str() {
            "permission_prompt" | "elicitation_dialog" | "agent_needs_input" => Some("blocked"),
            "idle_prompt" => Some("idle"),
            _ => None,
        },
        _ => None,
    };
    native.or(match name {
        "start" | "idle" => Some("idle"),
        "working" => Some("working"),
        "blocked" => Some("blocked"),
        "done" => Some("done"),
        "ended" => Some("ended"),
        _ => None,
    })
}

fn ends_turn(event: &HookEvent) -> bool {
    state_of(event) == Some("done")
}

pub struct Hooks {
    shared: Arc<Shared>,
    /// The latest report of every session that has not ended.
    sessions: Mutex<HashMap<Key, Session>>,
}

impl Hooks {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self { shared, sessions: Mutex::default() }
    }

    async fn event(&self, ctx: &Ctx, event: HookEvent, at: Instant) {
        if !valid_agent(&event.harness) || !valid_session(&event.session_id) {
            return;
        }
        let Some(state) = state_of(&event) else { return };
        if state == "done" {
            self.settle(ctx, &event, at);
        }
        let key = (event.harness.clone(), event.session_id.clone());
        let mut detail: Vec<String> = vec![];
        if !event.ade.is_empty() {
            detail.push(format!("ade: {}", event.ade));
        }
        if event.hook_event_name == "StopFailure" {
            detail.push("API error".into());
        }
        let mut session = Session::new(&event.harness, &event.session_id, &event.harness, state)
            .name(&event.name)
            .dir(&event.dir)
            .detail(&detail.join(", "));
        {
            let mut sessions = lock(&self.sessions);
            if let Some(last) = sessions.get(&key) {
                let keep = |new: &mut String, old: &String| {
                    if new.is_empty() {
                        new.clone_from(old);
                    }
                };
                keep(&mut session.name, &last.name);
                keep(&mut session.dir, &last.dir);
                session.reader = last.reader.map(|_| false);
            }
            if self.shared.hooks.subscriber(&key).is_some() {
                session.reader = Some(true);
            }
            if state == "ended" {
                sessions.remove(&key);
            } else if sessions.len() < 1024 || sessions.contains_key(&key) {
                sessions.insert(key, session.clone());
            }
        }
        self.shared.report(ctx, "hooks", &session).await;
    }

    /// Matches a finished turn with a waiting wake.
    fn settle(&self, ctx: &Ctx, event: &HookEvent, at: Instant) {
        let text = event.text.as_deref().filter(|t| !t.trim().is_empty());
        let own = stream_key(&(event.harness.clone(), event.session_id.clone()));
        if let Some(wake) = self.shared.wake(&own) {
            let ours = event.conversation.as_ref().map(|c| *c == wake.conversation);
            if at < wake.at || ours == Some(false) {
                return;
            }
            match text {
                Some(text) => self.shared.answer(ctx, &wake, text),
                None if ours == Some(true) => self.shared.consume(&wake),
                None => {}
            }
            return;
        }
        let (Some(text), None) = (text, &event.conversation) else { return };
        let block = event.rex_block.strip_prefix("block:").unwrap_or(&event.rex_block);
        let keys =
            [native_key(&event.harness, &event.session_id), format!("herdr:{}", event.pane_id), format!("rex:{block}")];
        let wake = keys.iter().filter_map(|k| self.shared.wake(k)).find(|w| w.agent == event.harness && at >= w.at);
        if let Some(wake) = wake {
            self.shared.answer(ctx, &wake, text);
        }
    }

    async fn reader_changed(&self, ctx: &Ctx, key: Key) {
        let open = self.shared.hooks.subscriber(&key).is_some();
        let session = lock(&self.sessions).get_mut(&key).map(|s| {
            s.reader = Some(open);
            s.clone()
        });
        if let Some(session) = session {
            // The state is the same, so the one-second rule would swallow this change.
            self.shared.report_now(ctx, "hooks", &session).await;
        }
    }

    async fn prompt(&self, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, Some("harness"), &[])?;
        let key = (prompt.extra.clone(), prompt.session.clone());
        let closed = || fail("This session is not waiting for messages.");
        let (id, lines) = self.shared.hooks.subscriber(&key).ok_or_else(closed)?;
        if lock(&self.sessions).get(&key).is_some_and(|s| s.state == "blocked") {
            return Err(blocked());
        }
        if self.shared.wake(&stream_key(&key)).is_some() {
            return Err(already_waiting());
        }
        let wake = self.shared.register("hooks", vec![stream_key(&key)], &prompt);
        let undo = OnDrop(|| {
            self.shared.consume(&wake);
            self.shared.hooks.close(&key, id);
        });
        let (done, written) = oneshot::channel();
        let line = json!({"text": prompt.text, "conversation": prompt.conversation}).to_string();
        let sent = async {
            lines.send(WakeLine { line, done }).await.ok()?;
            written.await.ok()
        };
        match tokio::time::timeout(WRITE_LIMIT, sent).await {
            Ok(Some(())) => {
                std::mem::forget(undo);
                Ok(json!({}))
            }
            _ => Err(closed()),
        }
    }
}

#[async_trait::async_trait]
impl Capability for Hooks {
    fn name(&self) -> &'static str {
        "hooks"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        (!cfg!(unix)).then(|| "Local agent hooks need Linux or macOS.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let mut events = session_events("hooks");
        events.push("memory.sync".into());
        let actions = json!({"prompt": prompt_action(Some("harness"))});
        cfg!(unix)
            .then(|| manifest("1", "Local agent hooks", "See agent sessions through their hooks.", actions, &events))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("hooks");
        let known: Vec<Session> = lock(&self.sessions).values().cloned().collect();
        for session in known {
            self.shared.report(&ctx, "hooks", &session).await;
        }
        loop {
            match self.shared.hooks.pop().await {
                Item::Event(event, at) => self.event(&ctx, *event, at).await,
                Item::Memory(payload) => {
                    let _ = self.shared.emit(&ctx, "hooks", "memory.sync", payload).await;
                }
                Item::Reader(key) => self.reader_changed(&ctx, key).await,
            }
        }
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "prompt" => self.prompt(&args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("hooks")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, until};

    fn event(harness: &str, name: &str, extra: Value) -> HookEvent {
        let mut value = json!({"harness": harness, "session_id": "s1", "hook_event_name": name});
        value.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        serde_json::from_value(value).unwrap()
    }

    fn start(bed: &Bed) -> (Arc<Hooks>, tokio::task::JoinHandle<Result<()>>) {
        let cap = Arc::new(Hooks::new(bed.shared.clone()));
        let (running, ctx) = (cap.clone(), bed.ctx(Value::Null));
        (cap, tokio::spawn(async move { running.run(ctx).await }))
    }

    #[test]
    fn states() {
        for (harness, name, kind, want) in [
            ("claude-code", "SessionStart", "", Some("idle")),
            ("claude-code", "StopFailure", "", Some("idle")),
            ("claude-code", "PermissionRequest", "", Some("blocked")),
            ("claude-code", "Notification", "elicitation_dialog", Some("blocked")),
            ("claude-code", "Notification", "idle_prompt", Some("idle")),
            ("claude-code", "Notification", "auth_success", None),
            ("claude-code", "PostToolUse", "", None),
            ("codex", "Interrupt", "", Some("idle")),
            ("codex", "StopFailure", "", None),
            ("antigravity", "PreInvocation", "", Some("working")),
            ("antigravity", "SessionEnd", "", None),
            ("amp", "Stop", "", None),
            ("amp", "start", "", Some("idle")),
            ("amp", "done", "", Some("done")),
        ] {
            let e = event(harness, name, json!({"notification_type": kind}));
            assert_eq!(state_of(&e), want, "{harness} {name} {kind}");
        }
    }

    #[tokio::test]
    async fn events_become_reports() {
        let bed = Bed::new();
        let (_cap, task) = start(&bed);
        let details = json!({"dir": "work", "name": "fix", "ade": "orca"});
        bed.shared.hook_event(event("claude-code", "UserPromptSubmit", details)).unwrap();
        bed.shared.hook_event(event("claude-code", "StopFailure", json!({}))).unwrap();
        let sent = bed.host.wait("hooks.session", 2).await;
        assert_eq!(
            sent[0],
            json!({"harness": "claude-code", "session": "s1", "agent": "claude-code", "name": "fix", "dir": "work",
                "state": "working", "detail": "ade: orca"})
        );
        assert_eq!((&sent[1]["detail"], &sent[1]["dir"]), (&json!("API error"), &json!("work")));
        bed.shared.hook_memory(json!({"source": "x"})).unwrap();
        assert_eq!(bed.host.wait("memory.sync", 1).await, [json!({"source": "x"})]);

        task.abort();
        let _ = task.await;
        let subscription = bed.shared.hook_subscribe("claude-code", "s1").unwrap();
        assert!(bed.shared.hook_subscribe("claude-code", "s1").is_err());
        let cap = Hooks::new(bed.shared.clone());
        lock(&cap.sessions)
            .insert(("claude-code".into(), "s1".into()), Session::new("claude-code", "s1", "claude-code", "idle"));
        let ctx = bed.ctx(Value::Null);
        tokio::spawn(async move { cap.run(ctx).await });
        let reader = || bed.host.of("hooks.session").last().unwrap()["reader"].clone();
        until(|| reader() == true).await;
        drop(subscription);
        until(|| reader() == false).await;
    }

    #[tokio::test]
    async fn the_queue_is_bounded() {
        let bed = Bed::new();
        for _ in 0..QUEUE {
            bed.shared.hook_event(event("amp", "idle", json!({}))).unwrap();
        }
        assert!(bed.shared.hook_event(event("amp", "idle", json!({}))).is_err());
        assert_eq!(bed.shared.health("hooks")["code"], "hook_queue");
        for _ in 0..QUEUE {
            bed.shared.hook_event(event("amp", "done", json!({}))).expect("the end of a turn replaces a state");
        }
        assert!(bed.shared.hook_event(event("amp", "done", json!({}))).is_err());
        bed.shared.hooks.pop().await;
        bed.shared.hook_event(event("amp", "idle", json!({}))).unwrap();
        assert_eq!(bed.shared.health("hooks"), Value::Null);
    }

    #[tokio::test]
    async fn answers_given_while_disconnected_are_sent_later() {
        let bed = Bed::new();
        let (cap, task) = start(&bed);
        bed.shared.hook_event(event("codex", "UserPromptSubmit", json!({}))).unwrap();
        bed.host.wait("hooks.session", 1).await;
        let prompt =
            Prompt { session: "s1".into(), conversation: "h_1".into(), agent: "codex".into(), ..Default::default() };
        bed.shared.register("codex", vec![native_key("codex", "s1")], &prompt);
        task.abort();
        let _ = task.await;
        bed.shared.hook_event(event("codex", "Stop", json!({"text": "the answer"}))).unwrap();
        let ctx = bed.ctx(Value::Null);
        tokio::spawn(async move { cap.run(ctx).await });
        assert_eq!(bed.host.wait("codex.reply", 1).await[0]["text"], "the answer");
        until(|| bed.host.of("hooks.session").last().is_some_and(|s| s["state"] == "done")).await;
    }

    #[tokio::test]
    async fn prompts_go_through_the_subscription() {
        let bed = Bed::new();
        let (cap, _task) = start(&bed);
        let ctx = bed.ctx(Value::Null);
        let args = json!({"session": "s1", "text": "do", "conversation": "h_1", "agent": "amp", "harness": "amp"});
        assert!(cap.invoke(&ctx, "prompt", args.clone()).await.is_err(), "no subscription");
        let mut subscription = bed.shared.hook_subscribe("amp", "s1").unwrap();
        let read = tokio::spawn(async move {
            let line = subscription.lines.recv().await.unwrap();
            let text = line.line.clone();
            line.written();
            (text, subscription)
        });
        bed.shared.hook_event(event("amp", "done", json!({"text": "too early"}))).unwrap();
        bed.host.wait("hooks.session", 1).await;
        assert_eq!(cap.invoke(&ctx, "prompt", args.clone()).await.unwrap(), json!({}));
        let (line, subscription) = read.await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({"text": "do", "conversation": "h_1"}));
        assert!(cap.invoke(&ctx, "prompt", args.clone()).await.is_err(), "still pending");
        let done = |extra: Value| bed.shared.hook_event(event("amp", "done", extra)).unwrap();
        done(json!({"text": "unrelated", "conversation": ""}));
        done(json!({"text": "answer", "conversation": "h_1"}));
        let replies = bed.host.wait("hooks.reply", 1).await;
        assert_eq!(replies, [json!({"session": "s1", "conversation": "h_1", "agent": "amp", "text": "answer"})]);

        until(|| bed.shared.wake("stream:amp:s1").is_none()).await;
        let mut subscription = subscription;
        let refused = tokio::spawn(async move {
            drop(subscription.lines.recv().await);
            subscription
        });
        assert!(cap.invoke(&ctx, "prompt", args.clone()).await.is_err());
        assert!(bed.shared.wake("stream:amp:s1").is_none(), "a failed write withdraws the wake");
        let mut subscription = refused.await.unwrap();
        assert!(subscription.lines.recv().await.is_none(), "and closes the stream");
    }

    #[tokio::test]
    async fn silent_and_foreign_answers() {
        let bed = Bed::new();
        let cap = Hooks::new(bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        let prompt =
            Prompt { session: "w1:p1".into(), conversation: "h_1".into(), agent: "codex".into(), ..Default::default() };
        let early = Instant::now();
        let stream = bed.shared.register("hooks", vec!["stream:codex:s1".into()], &prompt);
        cap.settle(&ctx, &event("codex", "done", json!({"conversation": "h_1"})), early);
        assert!(bed.shared.alive(&stream), "received before the wake");
        cap.settle(&ctx, &event("codex", "done", json!({"conversation": "h_1"})), Instant::now());
        assert!(!bed.shared.alive(&stream));

        let pane = bed.shared.register("herdr", vec!["herdr:w1:p1".into()], &prompt);
        let stop = |harness: &str, extra: Value| cap.settle(&ctx, &event(harness, "Stop", extra), Instant::now());
        stop("claude-code", json!({"text": "x", "pane_id": "w1:p1"}));
        stop("codex", json!({"text": "x", "pane_id": "w1:p1", "conversation": ""}));
        stop("codex", json!({"text": "x", "pane_id": "w1:p2"}));
        assert!(bed.shared.alive(&pane));
        stop("codex", json!({"text": "from the pane", "pane_id": "w1:p1"}));
        assert_eq!(bed.host.wait("herdr.reply", 1).await[0]["session"], "w1:p1");

        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        for (n, block) in [id.to_string(), format!("block:{id}")].iter().enumerate() {
            bed.shared.register("rex", vec![format!("rex:{id}")], &prompt);
            stop("codex", json!({"text": "x", "rex_block": block}));
            bed.host.wait("rex.reply", n + 1).await;
            until(|| bed.shared.wake(&format!("rex:{id}")).is_none()).await;
        }
    }
}
