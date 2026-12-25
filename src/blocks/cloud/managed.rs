//! Agents the provider runs completely: Amp and Antigravity. A message returns at once; the turn runs in the background
//! and ends with a `final` or an `error` item.

use super::{
    SPEAKS, base,
    http::{Fail, SMALL, call, id_of},
    keys::{self, Key},
    report_failure,
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::{Block, Level, Manifest, Outgoing, Reply},
    config::BlockCfg,
    core::{
        access,
        conversations::{self, Conversation},
        inbox, memory,
        messaging::{self, BlockReply},
    },
    types::*,
    util,
};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::time::Instant;

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ANSWER: usize = 8 * SMALL;
const MAX_PAGES: usize = 100;
const TARGET: (&str, &str) = ("session", "cloud");
const LAST_MESSAGE: &str = "Write your complete answer as your last message. crabwire passes on that message only.";
const RESTARTED: &str = "crabwire restarted before it received the answer. Send another message to go on.";
/// Where a block keeps what the next turn needs, inside `Conversation::data`.
const STATE: &str = "managed";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Provider {
    Amp,
    Antigravity,
}
use Provider::*;

impl Provider {
    fn title(self) -> &'static str {
        match self {
            Amp => "Amp",
            Antigravity => "Antigravity",
        }
    }
    fn env(self) -> &'static str {
        match self {
            Amp => "AMP_API_KEY",
            Antigravity => "GEMINI_API_KEY",
        }
    }
    fn base(self) -> &'static str {
        match self {
            Amp => "https://ampcode.com/api/v2",
            Antigravity => "https://generativelanguage.googleapis.com/v1beta",
        }
    }
    /// Pause between two looks and the longest wait.
    fn patience(self) -> (Duration, Duration) {
        match self {
            _ if cfg!(test) => (Duration::from_millis(10), Duration::from_millis(400)),
            Amp => (Duration::from_secs(2), Duration::from_secs(180)),
            Antigravity => (Duration::from_secs(5), Duration::from_secs(540)),
        }
    }
}

struct Managed {
    cfg: BlockCfg,
    provider: Provider,
}

pub(super) fn build(cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    let provider = if cfg.kind == "amp-cloud" { Amp } else { Antigravity };
    Ok(Arc::new(Managed { cfg, provider }))
}

/// One turn under way.
struct Turn {
    app: SharedApp,
    cfg: BlockCfg,
    provider: Provider,
    key: Key,
    handle: String,
}

impl Managed {
    fn key(&self, app: &SharedApp) -> Result<Key> {
        keys::load(app, self.provider.env()).ok_or_else(|| {
            let title = self.provider.title();
            Error::invalid(format!("{title} is not connected. connect(what=\"{}\") sets it up.", self.cfg.kind))
        })
    }

    fn check(&self, key: &Key, text: &str, has_files: bool) -> Result<()> {
        let title = self.provider.title();
        if has_files {
            return Err(Error::invalid(format!("{title} takes text only, no files and no repositories.")));
        }
        if text.trim().is_empty() {
            return Err(Error::invalid("text is empty"));
        }
        if text.contains(&key.value) {
            return Err(Error::invalid(format!("The text contains the {title} credential, so it was not sent.")));
        }
        Ok(())
    }

    fn run(&self, app: &SharedApp, key: Key, handle: &str, text: String) {
        let turn =
            Turn { app: app.clone(), cfg: self.cfg.clone(), provider: self.provider, key, handle: handle.into() };
        tokio::spawn(async move {
            if let Err(e) = turn.run(&text).await {
                tracing::error!(handle = turn.handle, "end of a cloud turn not stored: {e}");
            }
        });
    }

    /// The conversation, when it belongs to this block.
    fn conversation(&self, app: &SharedApp, handle: &str) -> Result<Conversation> {
        conversations::get(app, handle)?
            .filter(|c| c.destination == self.cfg.name)
            .ok_or_else(|| Error::not_found("Conversation not found."))
    }
}

/// Text of a reply as the provider's agent sees it. The core frames first messages only.
fn framed(app: &SharedApp, who: &Caller, text: &str) -> String {
    let influenced = who.trust == Trust::OwnerAgent && access::in_third_party_window(app, &who.agent);
    let trust = if influenced { Trust::Agent } else { who.trust };
    inbox::frame_from(&Provenance::of(who).from, trust.as_str(), text)
}

#[async_trait::async_trait]
impl Block for Managed {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.cfg.kind.clone(),
            title: format!("{} in the cloud", self.provider.title()),
            kind: "sink",
            level: Level { out: Some("L2"), in_: None },
            speaks: SPEAKS.to_vec(),
            verbs: vec!["send", "reply", "status", "result"],
            targets: vec![json!({"kind": TARGET.0})],
            needs: json!({"env": [self.provider.env()]}),
            config_schema: match self.provider {
                Amp => json!({"project": "Amp project for new threads, optional"}),
                Antigravity => Value::Null,
            },
            routable: true,
            ..Default::default()
        }
    }

    /// Turns do not survive the process that polled for them.
    async fn start(self: Arc<Self>, app: SharedApp) -> Result<()> {
        for c in conversations::open_for(&app, &self.cfg.name)?.iter().filter(|c| c.status == "working") {
            report_failure(&app, &c.handle, from(&self.cfg, self.provider), RESTARTED).await?;
        }
        Ok(())
    }

    fn health(&self, app: &SharedApp, _owner: bool) -> Value {
        let problem = keys::problem(app, &self.cfg, self.provider.env());
        let has_key = keys::load(app, self.provider.env()).is_some();
        let next = problem.as_ref().map(|_| format!("connect(what=\"{}\")", self.cfg.kind));
        json!({
            "online": problem.is_none(), "configured": has_key, "next_step": next,
            "problems": problem.into_iter().collect::<Vec<_>>(),
        })
    }

    async fn targets(&self, _app: &SharedApp) -> Result<Vec<Target>> {
        Ok(vec![Target {
            address: format!("{}:{}:{}", self.cfg.name, TARGET.0, TARGET.1),
            block: self.cfg.name.clone(),
            kind: TARGET.0.into(),
            id: TARGET.1.into(),
            name: format!("{} in the cloud", self.provider.title()),
            slugs: vec![self.cfg.name.clone()],
            level: Some("L2".into()),
            ..Default::default()
        }])
    }
    fn default_target(&self) -> Option<String> {
        Some(format!("{}:{}", TARGET.0, TARGET.1))
    }

    async fn send(&self, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        if (out.kind.as_str(), out.id.as_str()) != TARGET {
            return Err(Error::not_found(format!("Use {}:{}:{}.", self.cfg.name, TARGET.0, TARGET.1)));
        }
        let key = self.key(app)?;
        self.check(&key, &out.text, !(out.files.is_empty() && out.repos.is_empty()))?;
        let pack = memory::call(app, who, "context_pack", json!({"project": out.project})).await;
        let shown = |p: ToolOutput| p.structured.as_str().unwrap_or_default().replace(&key.value, "[credential]");
        let context = pack.map(shown).unwrap_or_else(|e| {
            tracing::warn!("no context for a cloud turn: {e}");
            String::new()
        });
        let text = [out.text.as_str(), context.trim(), LAST_MESSAGE];
        let text: Vec<&str> = text.into_iter().filter(|t| !t.is_empty()).collect();
        self.run(app, key, &out.handle, text.join("\n\n"));
        Ok(json!({
            "handle": out.handle, "conversation": out.handle, "status": "working",
            "to": format!("{}:{}:{}", self.cfg.name, out.kind, out.id),
        }))
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, conversation: &str, reply: Reply) -> Result<Value> {
        self.conversation(app, conversation)?;
        let key = self.key(app)?;
        self.check(&key, &reply.text, !reply.files.is_empty())?;
        let mut busy = false;
        conversations::update(app, conversation, |c| {
            busy = c.status == "working";
            c.status = "working".into();
            c.open = true;
        })?;
        if busy {
            return Err(Error::conflict("The agent is still working on the message before. Wait for its answer."));
        }
        self.run(app, key, conversation, format!("{}\n\n{LAST_MESSAGE}", framed(app, who, &reply.text)));
        Ok(json!({"conversation": conversation, "status": "working"}))
    }

    async fn status(&self, app: &SharedApp, _: &Caller, conversation: &str, _: u32, _: bool) -> Result<Value> {
        let c = self.conversation(app, conversation)?;
        Ok(json!({"conversation": c.handle, "status": c.status}))
    }

    async fn result(&self, app: &SharedApp, who: &Caller, conversation: &str, _: u32) -> Result<Value> {
        let c = self.conversation(app, conversation)?;
        let items = inbox::items_of(app, std::slice::from_ref(&c.handle), 0, 1000)?;
        // Only the last turn counts: an older answer says nothing about it.
        let last = items.iter().rev().find(|i| i["kind"] == "final" || i["kind"] == "error");
        if last.is_some() {
            access::saw_third_party(app, &who.agent);
        }
        let of = |kind: &str| last.filter(|i| i["kind"] == kind && c.status != "working").map(|i| i["text"].clone());
        Ok(json!({"conversation": c.handle, "status": c.status, "final": of("final"), "error": of("error")}))
    }
}

fn from(cfg: &BlockCfg, provider: Provider) -> Value {
    json!({"kind": cfg.kind, "id": TARGET.1, "label": provider.title()})
}

/// Why a turn has no answer, for the person who asked.
type Reason = String;

impl Turn {
    async fn run(&self, text: &str) -> Result<()> {
        let done = match self.provider {
            Amp => self.amp(text).await,
            Antigravity => self.antigravity(text).await,
        };
        match done {
            Ok(answer) => {
                let reply = BlockReply {
                    handle: self.handle.clone(),
                    text: answer,
                    final_: true,
                    from: from(&self.cfg, self.provider),
                    trust: Some(Trust::Agent),
                    ..Default::default()
                };
                messaging::block_reply(&self.app, reply).await.map(drop)
            }
            Err(reason) => report_failure(&self.app, &self.handle, from(&self.cfg, self.provider), &reason).await,
        }
    }

    fn address(&self, path: &str) -> String {
        format!("{}/{path}", base(&self.cfg, "api_url", self.provider.base()))
    }

    async fn call(&self, request: RequestBuilder) -> Result<Value, Fail> {
        let done = call(request.timeout(TIMEOUT), &self.key.value, MAX_ANSWER).await;
        self.key.note(&self.app, &self.cfg, self.provider.title(), &done);
        done
    }

    fn reason(&self, e: Fail) -> Reason {
        e.message(self.provider.title())
    }
    fn unusable(&self) -> Reason {
        self.reason(Fail::Unreadable)
    }

    /// What earlier turns left.
    fn state(&self) -> Result<Value, Reason> {
        match conversations::get(&self.app, &self.handle) {
            Ok(Some(c)) => Ok(c.data[STATE].clone()),
            Ok(None) => Err("The conversation is gone.".into()),
            Err(e) => Err(unsaved(e)),
        }
    }
    fn keep(&self, state: Value) -> Result<(), Reason> {
        let set = |c: &mut Conversation| {
            if !c.data.is_object() {
                c.data = json!({});
            }
            c.data[STATE] = state;
        };
        conversations::update(&self.app, &self.handle, set).map(drop).map_err(unsaved)
    }

    // ---- Amp ----

    fn amp_get(&self, path: &str) -> RequestBuilder {
        self.app.net.api.get(self.address(path)).bearer_auth(&self.key.value)
    }

    async fn amp(&self, text: &str) -> Result<String, Reason> {
        let earlier = self.state()?["thread"].as_str().map(str::to_string);
        let path = earlier.as_ref().map_or("threads".to_string(), |t| format!("threads/{t}/messages"));
        let mut body = json!({"message": text});
        if let Some(project) = self.cfg.str("project").filter(|_| earlier.is_none()) {
            body["project"] = project.into();
        }
        let request = self.app.net.api.post(self.address(&path)).bearer_auth(&self.key.value).json(&body);
        let answer = self.call(request).await.map_err(|e| self.reason(e))?;
        let thread = answer["thread"]["id"].as_str().filter(|id| is_thread(id)).map(str::to_string);
        let thread = match (thread, earlier) {
            (Some(new), Some(old)) if new != old => return Err(self.unusable()),
            (Some(new), None) => {
                self.keep(json!({"thread": new}))?;
                new
            }
            (_, Some(old)) => old,
            (None, None) => return Err(self.unusable()),
        };
        // A new thread has one message of ours, so its id is not needed there.
        let prompt = id_of(&answer["messageID"]);
        let (pause, limit) = self.provider.patience();
        let end = Instant::now() + limit;
        while Instant::now() < end {
            tokio::time::sleep(pause).await;
            let found = match self.call(self.amp_get(&format!("threads/{thread}/metadata"))).await {
                Ok(found) => found,
                Err(e) if is_passing(&e) => continue,
                Err(e) => return Err(self.reason(e)),
            };
            let state = &found["agentState"];
            match state["state"].as_str() {
                _ if found["archived"] == true => return Err("The Amp thread is archived.".into()),
                Some("error") => return Err("Amp stopped with an error.".into()),
                Some("awaiting_approval") => return Err("Amp waits for an approval in its own thread.".into()),
                Some("idle") => {
                    let messages = self.amp_messages(&thread).await?;
                    if let Some(answer) = amp_answer(&messages, prompt.as_deref(), time(&state["updatedAt"])) {
                        return Ok(answer);
                    }
                }
                _ => {}
            }
        }
        Err("Amp did not finish in time. Its thread is kept, so another message continues there.".into())
    }

    /// The whole thread, oldest first.
    async fn amp_messages(&self, thread: &str) -> Result<Vec<Value>, Reason> {
        let (mut all, mut seen, mut cursor) = (vec![], HashSet::new(), None::<String>);
        for _ in 0..MAX_PAGES {
            let mut request = self.amp_get(&format!("threads/{thread}/messages")).query(&[("limit", "100")]);
            if let Some(cursor) = &cursor {
                request = request.query(&[("cursor", cursor)]);
            }
            let mut page = self.call(request).await.map_err(|e| self.reason(e))?;
            let Value::Array(rows) = page["messages"].take() else { return Err(self.unusable()) };
            all.extend(rows);
            let next = page["nextCursor"].as_str().filter(|c| !c.is_empty()).map(str::to_string);
            let Some(next) = next else { return Ok(all) };
            if !seen.insert(next.clone()) {
                return Err(self.unusable());
            }
            cursor = Some(next);
        }
        Err("The Amp thread is too long to read.".into())
    }

    // ---- Antigravity ----

    fn gemini(&self, request: RequestBuilder) -> RequestBuilder {
        request.header("x-goog-api-key", &self.key.value).header("Api-Revision", "2026-05-20")
    }

    async fn antigravity(&self, text: &str) -> Result<String, Reason> {
        let before = self.state()?;
        let environment = before["environment"].as_str().unwrap_or("remote");
        let mut body = json!({
            "agent": "antigravity-preview-09-2026", "input": text, "environment": environment, "background": true,
        });
        if let Some(previous) = before["interaction"].as_str() {
            body["previous_interaction_id"] = previous.into();
        }
        let request = self.gemini(self.app.net.api.post(self.address("interactions"))).json(&body);
        let mut answer = self.call(request).await.map_err(|e| self.reason(e))?;
        let id = id_of(&answer["id"]).ok_or_else(|| self.unusable())?;
        let (pause, limit) = self.provider.patience();
        let end = Instant::now() + limit;
        loop {
            match answer["status"].as_str() {
                Some("completed") => break,
                Some(
                    end @ ("failed"
                    | "cancelled"
                    | "incomplete"
                    | "budget_exceeded"
                    | "requires_action"
                    | "requires_continuation"),
                ) => return Err(format!("Antigravity ended without an answer. Its status is {end}.")),
                Some("queued" | "in_progress") | None => {}
                Some(_) => return Err(self.unusable()),
            }
            if Instant::now() >= end {
                return Err("Antigravity did not finish in time.".into());
            }
            tokio::time::sleep(pause).await;
            let look = self.gemini(self.app.net.api.get(self.address(&format!("interactions/{id}"))));
            answer = match self.call(look).await {
                Ok(answer) => answer,
                Err(e) if is_passing(&e) => Value::Null,
                Err(e) => return Err(self.reason(e)),
            };
        }
        // Only a turn that worked is one to continue from.
        let environment = id_of(&answer["environment_id"]).or_else(|| before["environment"].as_str().map(Into::into));
        self.keep(json!({"interaction": id, "environment": environment}))?;
        model_output(&answer["steps"]).ok_or_else(|| "Antigravity finished without a text answer.".into())
    }
}

fn unsaved(e: Error) -> Reason {
    tracing::error!("cloud turn: {e}");
    "crabwire could not save the state of this conversation.".into()
}

/// Worth another look at the next poll.
fn is_passing(e: &Fail) -> bool {
    matches!(e, Fail::Connect | Fail::Unconfirmed | Fail::Status { status: 408 | 429 | 500.., .. })
}

/// `T-[A-Za-z0-9_-]{1,200}`
fn is_thread(id: &str) -> bool {
    id.strip_prefix("T-").is_some_and(|rest| {
        (1..=200).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Unix seconds of an ISO time or of a number of milliseconds.
fn time(value: &Value) -> Option<f64> {
    value.as_str().and_then(util::parse_iso).or_else(|| value.as_f64().map(|ms| ms / 1000.0))
}

fn text_parts(content: &Value) -> String {
    let parts = content.as_array().into_iter().flatten().filter(|p| p["type"] == "text");
    parts.filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// The last assistant text after our prompt and before the next user message. `None` while the turn is not over: the
/// thread can still be idle from the turn before.
fn amp_answer(messages: &[Value], prompt: Option<&str>, idle_since: Option<f64>) -> Option<String> {
    let is_user = |m: &Value| m["role"] == "user" && !text_parts(&m["content"]).is_empty();
    let start = match prompt {
        Some(id) => messages.iter().position(|m| m["messageID"] == id)?,
        None => messages.iter().position(is_user)?,
    };
    if let (Some(asked), Some(idle)) = (time(&messages[start]["createdAt"]), idle_since)
        && asked > idle
    {
        return None;
    }
    let uses_tool = |m: &Value| {
        let mut parts = m["content"].as_array().into_iter().flatten();
        parts.any(|p| p["type"].as_str().is_some_and(|t| t.starts_with("tool") && !t.contains("result")))
    };
    let is_whole = |m: &&Value| {
        m["role"] == "assistant"
            && !matches!(m["stopReason"].as_str(), Some("tool_use" | "cancelled"))
            && !uses_tool(m)
            && !text_parts(&m["content"]).is_empty()
    };
    let turn = messages[start + 1..].iter().take_while(|m| !is_user(m));
    turn.filter(is_whole).last().map(|m| text_parts(&m["content"]))
}

/// The trailing run of model output, without the thoughts in between.
fn model_output(steps: &Value) -> Option<String> {
    let mut texts = vec![];
    for step in steps.as_array().into_iter().flatten().rev() {
        match step["type"].as_str() {
            Some("model_output") => {
                texts.push(step["text"].as_str().map_or_else(|| text_parts(&step["content"]), Into::into))
            }
            Some("thought") => {}
            _ => break,
        }
    }
    texts.retain(|t| !t.is_empty());
    texts.reverse();
    Some(texts.join("\n").trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, role: &str, text: &str, stop: &str, at: &str) -> Value {
        json!({
            "messageID": id, "role": role, "content": [{"type": "text", "text": text}], "stopReason": stop,
            "createdAt": at,
        })
    }

    #[test]
    fn the_answer_belongs_to_our_prompt() {
        let at = |s: u32| format!("2026-01-05T10:00:{s:02}Z");
        let mut thread = vec![
            message("m1", "user", "old", "", &at(1)),
            message("m2", "assistant", "old answer", "end_turn", &at(2)),
            message("m3", "user", "new", "", &at(10)),
        ];
        let idle = |s: u32| util::parse_iso(&at(s));
        assert_eq!(amp_answer(&thread, Some("m3"), idle(20)), None);
        thread.push(message("m4", "assistant", "looking", "tool_use", &at(11)));
        thread.push(json!({"messageID": "m5", "role": "user", "content": [{"type": "tool_result", "text": "x"}]}));
        thread.push(message("m6", "assistant", "new answer", "end_turn", &at(12)));
        thread.push(message("m7", "user", "someone else", "", &at(13)));
        thread.push(message("m8", "assistant", "not ours", "end_turn", &at(14)));
        assert_eq!(amp_answer(&thread, Some("m3"), idle(20)).as_deref(), Some("new answer"));
        assert_eq!(amp_answer(&thread, Some("m3"), idle(5)), None, "idle since before our prompt");
        assert_eq!(amp_answer(&thread, None, idle(20)).as_deref(), Some("old answer"));
        assert_eq!(amp_answer(&thread, Some("gone"), idle(20)), None);
    }

    #[test]
    fn only_the_last_run_of_output_is_the_answer() {
        let steps = json!([
            {"type": "user_input", "content": [{"type": "text", "text": "q"}]},
            {"type": "model_output", "content": [{"type": "text", "text": "first"}]},
            {"type": "function_call"},
            {"type": "model_output", "content": [{"type": "text", "text": "a"}]},
            {"type": "thought", "content": [{"type": "text", "text": "secret"}]},
            {"type": "model_output", "content": [{"type": "text", "text": "b"}]},
        ]);
        assert_eq!(model_output(&steps).as_deref(), Some("a\nb"));
        assert_eq!(model_output(&json!([{"type": "model_output", "text": "x"}, {"type": "user_input"}])), None);
    }

    #[test]
    fn thread_ids() {
        assert!(is_thread("T-ab_1-2"));
        for bad in ["", "T-", "t-a", "T-a/b", "T-a b"] {
            assert!(!is_thread(bad), "{bad}");
        }
    }
}
