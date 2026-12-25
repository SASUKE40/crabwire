//! Paseo over its WebSocket.

use super::{Answer, Driver, Fault, LastMessage, target};
use crate::{
    Error,
    companion::caps::{
        fail,
        shared::{Prompt, Session, unexpected, unreachable, valid_session},
    },
    util,
};
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};

const NAME: &str = "Paseo";
const ID: &str = "paseo";
const ADDRESS: &str = "127.0.0.1:6767";
const CALL: Duration = Duration::from_secs(3);
const CREATE: Duration = Duration::from_secs(120);
const TURN: Duration = Duration::from_secs(600);
const PAGES: usize = 20;

pub struct Paseo {
    address: String,
    password: String,
}

struct Client {
    socket: WebSocketStream<TcpStream>,
    features: Value,
    /// Stream events that arrived while a response was awaited.
    events: Vec<Value>,
}

fn down() -> Fault {
    Fault::Down(unreachable(NAME))
}

fn wrong_password() -> Error {
    fail("Paseo asks for another password. Approve it again with the right one.")
}

/// The next message; an error is the close code, if there was one.
async fn receive(socket: &mut WebSocketStream<TcpStream>) -> Result<Value, Option<u16>> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Ok(value) = serde_json::from_str(&text) {
                    return Ok(value);
                }
            }
            Some(Ok(Message::Close(frame))) => return Err(frame.map(|f| f.code.into())),
            Some(Ok(_)) => {}
            _ => return Err(None),
        }
    }
}

fn new_id() -> String {
    hex::encode(util::random_bytes::<16>())
}

impl Client {
    async fn send(&mut self, message: Value) -> Result<(), Error> {
        let message = json!({"type": "session", "message": message});
        self.socket.send(Message::text(message.to_string())).await.map_err(|_| unreachable(NAME))
    }

    /// The payload of the next session message of a kind in `kinds` that answers `id`.
    async fn response(&mut self, kinds: &[&str], id: &str) -> Result<Value, Error> {
        loop {
            let mut envelope = receive(&mut self.socket).await.map_err(|_| unreachable(NAME))?;
            let mut message = envelope["message"].take();
            let kind = message["type"].as_str().unwrap_or_default().to_string();
            if kind == "agent_stream" {
                self.events.push(message["payload"].take());
            } else if message["payload"]["requestId"] == id || message["requestId"] == id {
                if kind == "rpc_error" {
                    return Err(fail("Paseo refused the request."));
                }
                if kinds.contains(&kind.as_str()) {
                    return Ok(message["payload"].take());
                }
            }
        }
    }

    async fn request(&mut self, mut message: Value, answer: &str, limit: Duration) -> Result<Value, Error> {
        let id = new_id();
        message["requestId"] = id.as_str().into();
        self.send(message).await?;
        let response = tokio::time::timeout(limit, self.response(&[answer], &id)).await;
        response.map_err(|_| fail("Paseo took too long."))?
    }

    /// The agents, with whether each waits for a permission.
    async fn agents(&mut self) -> Result<Vec<Session>, Error> {
        let (mut out, mut cursor): (Vec<Session>, _) = (vec![], Value::Null);
        for _ in 0..PAGES {
            let mut page = json!({"limit": 100});
            if !cursor.is_null() {
                page["cursor"] = cursor;
            }
            let request = json!({"type": "fetch_agents_request", "page": page});
            let mut reply = self.request(request, "fetch_agents_response", CALL).await?;
            let entries = reply["entries"].as_array().ok_or_else(|| unexpected(NAME))?;
            let agents = entries.iter().map(|e| if e["agent"].is_object() { &e["agent"] } else { e });
            out.extend(agents.filter_map(session));
            cursor = reply["pageInfo"]["nextCursor"].take();
            if reply["pageInfo"]["hasMore"] != true || cursor.is_null() {
                break;
            }
        }
        Ok(out)
    }

    /// Follows the turn that our message started or joined.
    async fn turn(mut self, agent: String, message: String) -> Option<String> {
        let mut turn = Turn { message, ours: false, id: Value::Null, answer: LastMessage::default() };
        let mut early = std::mem::take(&mut self.events).into_iter();
        loop {
            let payload = match early.next() {
                Some(payload) => payload,
                None => {
                    let mut envelope = receive(&mut self.socket).await.ok()?;
                    let mut message = envelope["message"].take();
                    if message["type"] != "agent_stream" {
                        continue;
                    }
                    message["payload"].take()
                }
            };
            if payload["agentId"] == *agent
                && let Some(end) = turn.event(&payload["event"])
            {
                return end;
            }
        }
    }
}

struct Turn {
    /// Our message's id.
    message: String,
    ours: bool,
    id: Value,
    answer: LastMessage,
}

impl Turn {
    /// `Some` when the turn is over.
    fn event(&mut self, event: &Value) -> Option<Option<String>> {
        let item = &event["item"];
        let same = |id: &Value| self.id.is_null() || id.is_null() || self.id == *id;
        match event["type"].as_str()? {
            "timeline" if item["type"] == "user_message" => {
                if item["clientMessageId"] == *self.message {
                    self.ours = true;
                    self.id = event["turnId"].clone();
                    self.answer = LastMessage::default();
                }
            }
            "timeline" if self.ours && same(&event["turnId"]) => {
                if item["type"] == "assistant_message" {
                    self.answer.push(&item["messageId"], item["text"].as_str().unwrap_or_default());
                } else {
                    self.answer.interrupt();
                }
            }
            "turn_completed" if self.ours && same(&event["turnId"]) => {
                return Some(Some(std::mem::take(&mut self.answer).text));
            }
            "turn_failed" | "turn_canceled" if self.ours && same(&event["turnId"]) => return Some(None),
            _ => {}
        }
        None
    }
}

fn session(agent: &Value) -> Option<Session> {
    let id = agent["id"].as_str().filter(|id| valid_session(id))?;
    let pending = agent["pendingPermissions"].as_array().is_some_and(|p| !p.is_empty());
    let state = match agent["status"].as_str() {
        _ if !agent["archivedAt"].is_null() => return None,
        _ if pending => "blocked",
        Some("idle") => "idle",
        Some("running" | "initializing") => "working",
        Some("closed") => "ended",
        _ => "unknown",
    };
    let text = |key: &str| agent[key].as_str().unwrap_or_default();
    Some(Session::new(ID, id, ID, state).name(text("title")).dir(text("cwd")).detail(text("provider")))
}

impl Paseo {
    pub fn new(password: String) -> Self {
        Self { address: ADDRESS.into(), password }
    }

    async fn connect(&self) -> Result<Client, Fault> {
        tokio::time::timeout(CALL, self.hello()).await.unwrap_or_else(|_| Err(down()))
    }

    async fn hello(&self) -> Result<Client, Fault> {
        let stream = TcpStream::connect(&self.address).await.map_err(|_| down())?;
        let url = format!("ws://{}/ws", self.address);
        let config = WebSocketConfig::default().max_message_size(Some(8 << 20));
        let (mut socket, _) =
            tokio_tungstenite::client_async_with_config(url, stream, Some(config)).await.map_err(|_| down())?;
        let mut hello = json!({
            "type": "hello", "clientId": format!("crabwire-{}", new_id()), "clientType": "cli", "protocolVersion": 1,
        });
        if !self.password.is_empty() {
            hello["auth"] = json!({"kind": "password", "password": self.password});
        }
        socket.send(Message::text(hello.to_string())).await.map_err(|_| down())?;
        loop {
            let mut message = match receive(&mut socket).await {
                Ok(message) => message,
                Err(Some(4003)) => return Err(wrong_password().into()),
                Err(_) => return Err(down()),
            };
            if message["type"] == "hello.rejected" {
                let password = message["reason"].as_str().is_some_and(|r| r.contains("password") || r.contains("auth"));
                return Err(if password { wrong_password() } else { fail("Paseo refused the connection.") }.into());
            }
            let status = &mut message["message"];
            if status["type"] == "status" && status["payload"]["status"] == "server_info" {
                let features = status["payload"]["features"].take();
                return Ok(Client { socket, features, events: vec![] });
            }
        }
    }
}

#[async_trait::async_trait]
impl Driver for Paseo {
    fn name(&self) -> &str {
        ID
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        Ok(self.connect().await?.agents().await?)
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let mut client = self.connect().await?;
        if client.features["nonAgentMessageQueue"] != true {
            return Err(fail("Update Paseo to send messages to its agents.").into());
        }
        target(&client.agents().await?, prompt, &[])?;
        let agent = prompt.session.clone();
        if client.features["selectiveAgentTimeline"] == true {
            let subscribe = json!({"type": "agent.timeline.set_subscription.request", "agentIds": [agent]});
            client.request(subscribe, "agent.timeline.set_subscription.response", CALL).await?;
        }
        let message = new_id();
        let send = json!({
            "type": "send_agent_message_request", "agentId": agent, "text": prompt.text, "messageId": message,
            "activeTurnBehavior": "queue",
        });
        if client.request(send, "send_agent_message_response", CALL * 2).await?["accepted"] != true {
            return Err(fail("Paseo did not accept the message.").into());
        }
        let turn = client.turn(agent, message);
        Ok(Answer::Later(async move { tokio::time::timeout(TURN, turn).await.ok()? }.boxed()))
    }

    async fn create(&self, cwd: &str, provider: &str) -> Result<Session, Fault> {
        let parts = provider.split_once('/').filter(|(p, m)| !p.is_empty() && !m.is_empty());
        let (provider, model) = parts.ok_or_else(|| fail("Pass provider as <provider>/<model>."))?;
        let mut client = self.connect().await?;
        let id = new_id();
        let config = json!({"provider": provider, "cwd": cwd, "model": model});
        client.send(json!({"type": "create_agent_request", "requestId": id, "config": config, "labels": {}})).await?;
        let created = tokio::time::timeout(CREATE, client.response(&["status"], &id)).await;
        let created = created.map_err(|_| fail("Paseo took too long."))??;
        if created["status"] != "agent_created" {
            return Err(fail("Paseo could not start the session.").into());
        }
        Ok(session(&created["agent"]).ok_or_else(|| unexpected(NAME))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::serve_ws;
    use std::sync::{Arc, Mutex};

    type Out = crate::companion::caps::testing::LineOut;

    /// A daemon with the password `pw`, one idle agent and one that waits for a permission.
    async fn daemon() -> (Paseo, Arc<Mutex<Vec<Value>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let sent = Arc::new(Mutex::new(vec![]));
        let seen = sent.clone();
        let handle = Arc::new(move |m: Value, out: &Out| answer(&m, out, &seen));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_ws(stream, handle.clone()));
            }
        });
        (Paseo { address, password: "pw".into() }, sent)
    }

    fn answer(m: &Value, out: &Out, sent: &Mutex<Vec<Value>>) {
        let say = |kind: &str, payload: Value| {
            out.send(json!({"type": "session", "message": {"type": kind, "payload": payload}})).unwrap();
        };
        if m["type"] == "hello" {
            if m["auth"]["password"] != "pw" {
                out.send(json!({"type": "hello.rejected", "reason": "password_invalid"})).unwrap();
                return;
            }
            let features = json!({"nonAgentMessageQueue": true, "selectiveAgentTimeline": true});
            return say("status", json!({"status": "server_info", "features": features}));
        }
        let m = &m["message"];
        let id = &m["requestId"];
        match m["type"].as_str().unwrap() {
            "fetch_agents_request" if m["page"]["cursor"].is_null() => say(
                "fetch_agents_response",
                json!({
                    "requestId": id, "pageInfo": {"hasMore": true, "nextCursor": "c"},
                    "entries": [{"agent": {"id": "a1", "status": "idle", "title": "one", "cwd": "/a/repo", "provider": "codex",
                        "pendingPermissions": []}}],
                }),
            ),
            "fetch_agents_request" => say(
                "fetch_agents_response",
                json!({
                    "requestId": id, "pageInfo": {"hasMore": false},
                    "entries": [{"agent": {"id": "a2", "status": "idle", "pendingPermissions": [{}]}}],
                }),
            ),
            "agent.timeline.set_subscription.request" => {
                say("agent.timeline.set_subscription.response", json!({"requestId": id}));
            }
            "send_agent_message_request" => {
                sent.lock().unwrap().push(m.clone());
                let event = |event: Value| say("agent_stream", json!({"agentId": "a1", "event": event}));
                let item = |turn: &str, item: Value| event(json!({"type": "timeline", "turnId": turn, "item": item}));
                let said = |id: &str, text: &str| json!({"type": "assistant_message", "messageId": id, "text": text});
                item("t0", said("m0", "earlier turn"));
                event(json!({"type": "turn_completed", "turnId": "t0"}));
                item("t1", json!({"type": "user_message", "clientMessageId": m["messageId"], "text": m["text"]}));
                say("send_agent_message_response", json!({"requestId": id, "accepted": true}));
                item("t1", said("m1", "looking"));
                item("t1", json!({"type": "tool_call"}));
                item("t1", said("m2", "all "));
                item("t1", said("m2", "done"));
                event(json!({"type": "turn_completed", "turnId": "t1"}));
            }
            "create_agent_request" => {
                assert_eq!(m["config"], json!({"provider": "codex", "model": "o/x", "cwd": "/a/new"}));
                let agent = json!({"id": "a9", "status": "initializing", "cwd": "/a/new"});
                say("status", json!({"requestId": id, "status": "agent_created", "agent": agent}));
            }
            other => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn the_last_message_of_the_turn_is_the_answer() {
        let (paseo, sent) = daemon().await;
        let states: Vec<String> = paseo.list().await.unwrap().into_iter().map(|s| s.state).collect();
        assert_eq!(states, ["idle", "blocked"]);
        let prompt = |session: &str| Prompt { session: session.into(), text: "do it".into(), ..Prompt::default() };
        assert!(paseo.prompt(&prompt("a2")).await.is_err());
        let Ok(Answer::Later(answer)) = paseo.prompt(&prompt("a1")).await else { panic!() };
        assert_eq!(answer.await.as_deref(), Some("all done"));
        assert_eq!(sent.lock().unwrap()[0]["activeTurnBehavior"], "queue");
        assert_eq!(paseo.create("/a/new", "codex/o/x").await.unwrap().state, "working");
        assert!(paseo.create("/a/new", "codex").await.is_err());
    }

    #[tokio::test]
    async fn a_wrong_password_is_not_a_connection_failure() {
        let (mut paseo, _) = daemon().await;
        paseo.password = "other".into();
        assert!(matches!(paseo.list().await, Err(Fault::Failed(e)) if e.message.contains("password")));
        paseo.address = "127.0.0.1:1".into();
        assert!(matches!(paseo.list().await, Err(Fault::Down(_))));
    }
}
