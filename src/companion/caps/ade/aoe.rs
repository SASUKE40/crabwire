//! Agent of Empires over the HTTP API of its daemon.

use super::{Answer, Driver, Fault, LastMessage, target};
use crate::{
    companion::caps::{
        fail,
        proc::Env,
        rpc,
        shared::{Marked, Prompt, Session, lock, unexpected, unreachable, valid_session},
    },
    util,
};
use futures::{FutureExt, StreamExt};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::client::IntoClientRequest};

const NAME: &str = "Agent of Empires";
const ID: &str = "agent-of-empires";
const EPOCH: &str = "aoe-runtime-epoch";
const CALL: Duration = Duration::from_secs(5);
const SEND: Duration = Duration::from_secs(9);
const CREATE: Duration = Duration::from_secs(140);
const BODY_LIMIT: usize = 8 << 20;

#[derive(Clone)]
enum Place {
    Socket(PathBuf),
    /// `http://host:port` without a final slash.
    Address(String),
}

#[derive(Clone)]
pub struct Aoe {
    place: Option<Place>,
    http: reqwest::Client,
    token: String,
    own: Option<String>,
    /// Changes when the daemon restarts; ids and sequence numbers of another run mean nothing.
    epoch: Arc<Mutex<Option<String>>>,
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

fn down() -> Fault {
    Fault::Down(unreachable(NAME))
}

fn find_place(env: &Env) -> Option<Place> {
    let folders = [env.config_home().join(ID), env.home().join(".agent-of-empires")];
    if let Some(socket) = folders.into_iter().map(|f| f.join("daemon/api.sock")).find(|s| trusted(s)) {
        return Some(Place::Socket(socket));
    }
    let address = env.get("AOE_DAEMON_URL").unwrap_or("http://127.0.0.1:8080");
    let url = rpc::loopback_url(address, &["http"])?;
    Some(Place::Address(url.origin().ascii_serialization()))
}

/// A socket only this user can reach, in folders nobody else can change.
#[cfg(unix)]
fn trusted(socket: &Path) -> bool {
    use crate::companion::caps::proc::{owned, private};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = |path: &Path| std::fs::symlink_metadata(path).ok();
    let Some(folder) = socket.parent() else { return false };
    let safe = |path: &Path| {
        // A sticky folder such as /tmp does not let others replace what is in it.
        std::fs::metadata(path)
            .is_ok_and(|m| (m.uid() == 0 || owned(&m)) && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0))
    };
    meta(socket).is_some_and(|m| m.file_type().is_socket() && private(&m, 0o600))
        && meta(folder).is_some_and(|m| m.is_dir() && private(&m, 0o700))
        && folder.ancestors().skip(1).all(safe)
}
#[cfg(not(unix))]
fn trusted(_socket: &Path) -> bool {
    false
}

impl Aoe {
    pub fn new(env: &Env, token: String) -> Self {
        let place = find_place(env);
        let builder = match &place {
            Some(Place::Socket(path)) => rpc::socket_http(path),
            _ => rpc::pin_localhost(rpc::local_http()),
        };
        Self {
            place,
            http: builder.build().unwrap_or_default(),
            token,
            own: env.get("AOE_SESSION_ID").map(Into::into),
            epoch: Arc::default(),
        }
    }

    fn base(&self) -> Result<&str, Fault> {
        match &self.place {
            Some(Place::Socket(_)) => Ok("http://localhost"),
            Some(Place::Address(address)) => Ok(address),
            None => Err(fail("AOE_DAEMON_URL must be an http address on this computer.").into()),
        }
    }

    /// Sends the credential only over TCP; the socket itself proves who the owner is.
    fn bearer(&self) -> Option<&str> {
        let tcp = matches!(self.place, Some(Place::Address(_))) && !self.token.is_empty();
        tcp.then_some(self.token.as_str())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        limit: Duration,
    ) -> Result<(StatusCode, Value), Fault> {
        let mut request = self.http.request(method, format!("{}/api/{path}", self.base()?)).timeout(limit);
        if let Some(token) = self.bearer() {
            request = request.bearer_auth(token);
        }
        if let Some(epoch) = lock(&self.epoch).as_deref() {
            request = request.header(EPOCH, epoch);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response =
            request.send().await.map_err(|e| if e.is_connect() { down() } else { Fault::Failed(unreachable(NAME)) })?;
        let epoch = response.headers().get(EPOCH).and_then(|v| v.to_str().ok()).map(String::from);
        if let Some(epoch) = epoch {
            let mut known = lock(&self.epoch);
            if known.as_ref().is_some_and(|k| *k != epoch) {
                return Err(fail("Agent of Empires was restarted. Try again.").into());
            }
            *known = Some(epoch);
        }
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(fail("Agent of Empires asks for another credential. Approve it again.").into());
        }
        Ok((status, rpc::json_body(NAME, response, BODY_LIMIT).await?))
    }

    async fn get(&self, path: &str) -> Result<Value, Fault> {
        Ok(self.request(Method::GET, path, None, CALL).await?.1)
    }

    async fn rows(&self) -> Result<Vec<Value>, Fault> {
        let mut reply = self.get("sessions?state=live").await?;
        let rows = if reply.is_array() { reply.take() } else { reply["sessions"].take() };
        let Value::Array(rows) = rows else { return Err(unexpected(NAME).into()) };
        let own = |row: &Value| self.own.as_ref().is_some_and(|own| row["id"] == **own);
        Ok(rows.into_iter().filter(|r| !own(r)).collect())
    }

    async fn structured(&self, row: &Value, id: &str) -> bool {
        if let Some(view) = row["view"].as_str() {
            return view == "structured";
        }
        self.get(&format!("sessions/{id}/surfaces")).await.is_ok_and(|s| s["runtime"] == "worker")
    }

    async fn prompt_structured(&self, id: &str, text: &str) -> Result<Answer, Fault> {
        let marker = hex::encode(util::random_bytes::<16>());
        let body = json!({"text": text, "prompt_id": marker, "no_revive": true});
        let (status, reply) =
            self.request(Method::POST, &format!("sessions/{id}/acp/prompt"), Some(body), SEND).await?;
        if status != StatusCode::ACCEPTED {
            return Err(unexpected(NAME).into());
        }
        let disposition = reply["disposition"].as_str().unwrap_or("sent");
        if !["sent", "queued"].contains(&disposition) {
            return Ok(Answer::Unknown);
        }
        let ours = disposition == "sent";
        let turn = Turn { marker, ours, message: LastMessage::default() };
        // The receipt may count the prompt itself.
        let since = reply["seq"].as_u64().unwrap_or_default().saturating_sub(1);
        let (this, id) = (self.clone(), id.to_string());
        Ok(Answer::Later(async move { this.replay(&id, since, turn).await }.boxed()))
    }

    async fn replay(&self, id: &str, mut since: u64, mut turn: Turn) -> Option<String> {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let page = match self.get(&format!("sessions/{id}/acp/replay?since={since}&limit=500")).await {
                Ok(page) => page,
                Err(_) if self.restarted().await => return None,
                Err(_) => continue,
            };
            if page["lost"] == true {
                return None;
            }
            for frame in page["frames"].as_array().into_iter().flatten() {
                since = since.max(frame["seq"].as_u64().unwrap_or_default());
                if let Some(end) = turn.event(&frame["event"]) {
                    return end;
                }
            }
            since = since.max(page["next_cursor"].as_u64().unwrap_or_default());
        }
    }

    /// Whether another run of the daemon answers now.
    async fn restarted(&self) -> bool {
        let known = lock(&self.epoch).clone();
        let fresh = Self { epoch: Arc::default(), ..self.clone() };
        fresh.rows().await.is_ok() && known.is_some() && *lock(&fresh.epoch) != known
    }

    async fn prompt_terminal(&self, id: &str, text: &str) -> Result<Answer, Fault> {
        let marked = Marked::new();
        let body = json!({"message": marked.request(text), "revive": false});
        self.request(Method::POST, &format!("sessions/{id}/send"), Some(body), SEND).await?;
        let (this, id) = (self.clone(), id.to_string());
        Ok(Answer::Later(async move { this.watch(&id, &marked).await }.boxed()))
    }

    /// Looks at the terminal when the runtime stream reports a change, and now and then without it.
    async fn watch(&self, id: &str, marked: &Marked) -> Option<String> {
        let mut stream = None;
        loop {
            if stream.is_none() {
                stream = self.stream().await;
            }
            let changed = async {
                match &mut stream {
                    Some(stream) => stream.next().await.is_some_and(|m| m.is_ok()),
                    None => std::future::pending().await,
                }
            };
            if tokio::time::timeout(CALL, changed).await == Ok(false) {
                stream = None;
            }
            match self.get(&format!("sessions/{id}/output?lines=2000&format=text")).await {
                Ok(screen) => {
                    if let Some(answer) = screen["content"].as_str().and_then(|t| marked.find(t)) {
                        return Some(answer);
                    }
                }
                Err(_) if self.restarted().await => return None,
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn stream(&self) -> Option<WebSocketStream<Box<dyn Stream>>> {
        let base = self.base().ok()?.strip_prefix("http://")?;
        let mut request = format!("ws://{base}/api/runtime/ws").into_client_request().ok()?;
        if let Some(token) = self.bearer() {
            request.headers_mut().insert("authorization", format!("Bearer {token}").parse().ok()?);
        }
        let open = async {
            let stream: Box<dyn Stream> = match self.place.as_ref()? {
                Place::Socket(path) => Box::new(rpc::connect(path).await.ok()?),
                Place::Address(_) => Box::new(tokio::net::TcpStream::connect(base).await.ok()?),
            };
            Some(tokio_tungstenite::client_async(request, stream).await.ok()?.0)
        };
        tokio::time::timeout(CALL, open).await.ok()?
    }
}

/// The part of a transcript that belongs to our prompt.
struct Turn {
    marker: String,
    ours: bool,
    message: LastMessage,
}

impl Turn {
    /// `Some` when the turn is over. Events are objects with their kind as the only key.
    fn event(&mut self, event: &Value) -> Option<Option<String>> {
        let (kind, data) = event.as_object()?.iter().next()?;
        match kind.as_str() {
            "UserPromptSent" if data["prompt_id"] == *self.marker => {
                self.ours = true;
                self.message = LastMessage::default();
            }
            // Another prompt joined the turn, so its answer is not only for ours.
            "UserPromptSent" if self.ours => return Some(None),
            "AgentMessageChunk" if self.ours => {
                self.message.push(&data["message_id"], data["text"].as_str().unwrap_or_default());
            }
            "Stopped" if self.ours => {
                return Some((data["reason"] == "end_turn").then(|| std::mem::take(&mut self.message).text));
            }
            _ if kind.contains("Tool") => self.message.interrupt(),
            _ => {}
        }
        None
    }
}

fn session(row: &Value) -> Option<Session> {
    let id = row["id"].as_str().filter(|id| valid_session(id))?;
    let state = match row["status"].as_str() {
        Some("Running" | "Starting" | "Creating") => "working",
        Some("Waiting") => "blocked",
        Some("Idle") => "idle",
        Some("Stopped" | "Deleting") => "ended",
        _ => "unknown",
    };
    let text = |keys: &[&str]| keys.iter().find_map(|k| row[*k].as_str()).unwrap_or_default();
    let session = Session::new(ID, id, ID, state).name(text(&["title"]));
    Some(session.dir(text(&["project_path", "path"])).detail(text(&["tool"])))
}

#[async_trait::async_trait]
impl Driver for Aoe {
    fn name(&self) -> &str {
        ID
    }

    async fn list(&self) -> Result<Vec<Session>, Fault> {
        Ok(self.rows().await?.iter().filter_map(session).collect())
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<Answer, Fault> {
        let rows = self.rows().await?;
        let sessions: Vec<Session> = rows.iter().filter_map(session).collect();
        target(&sessions, prompt, &[])?;
        let id = prompt.session.as_str();
        let row = rows.iter().find(|r| r["id"] == *id).unwrap_or(&Value::Null);
        let sent = if self.structured(row, id).await {
            self.prompt_structured(id, &prompt.text).await
        } else {
            self.prompt_terminal(id, &prompt.text).await
        };
        // The daemon answered before, so this is not the moment for another driver.
        sent.map_err(|e| Fault::Failed(e.into()))
    }

    async fn create(&self, cwd: &str, provider: &str) -> Result<Session, Fault> {
        let body = json!({"path": cwd, "tool": provider});
        let (_, reply) = self.request(Method::POST, "sessions?wait=ready", Some(body), CREATE).await?;
        let row = if reply["session"].is_object() { &reply["session"] } else { &reply };
        Ok(session(row).ok_or_else(|| unexpected(NAME))?)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, serve_http};
    use axum::{
        Json, Router,
        extract::{Path as Part, State},
        http::{HeaderMap, Uri},
        response::{IntoResponse, Response},
    };

    #[derive(Default)]
    struct World {
        epoch: u32,
        disposition: String,
        posts: Vec<(String, Value)>,
        polls: u32,
    }

    async fn answer(
        State(world): State<Arc<Mutex<World>>>,
        headers: HeaderMap,
        uri: Uri,
        Part(path): Part<String>,
        body: Option<Json<Value>>,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer cred");
        let mut w = world.lock().unwrap();
        let mut status = StatusCode::OK;
        if let Some(Json(body)) = &body {
            w.posts.push((path.clone(), body.clone()));
        }
        let reply = match path.as_str() {
            "sessions" if body.is_some() => json!({"id": "n1", "status": "Idle", "project_path": "/a/new"}),
            "sessions" => {
                assert_eq!(uri.query(), Some("state=live"));
                json!({"sessions": [
                    {"id": "s1", "status": "Idle", "title": "one", "project_path": "/a/repo", "view": "structured"},
                    {"id": "s2", "status": "Idle", "title": "two"}, {"id": "s3", "status": "Running"},
                    {"id": "me", "status": "Running"}]})
            }
            "sessions/s2/surfaces" => json!({"runtime": "pane"}),
            "sessions/s1/acp/prompt" => {
                status = StatusCode::ACCEPTED;
                json!({"disposition": w.disposition, "seq": 5})
            }
            "sessions/s1/acp/replay" => {
                w.polls += 1;
                let marker = w.posts.last().unwrap().1["prompt_id"].clone();
                let chunk = |id: &str, text: &str| json!({"AgentMessageChunk": {"text": text, "message_id": id}});
                let events = match w.polls {
                    1 => vec![json!({"UserPromptSent": {"text": "x", "prompt_id": marker}}), chunk("a", "hm")],
                    _ => vec![chunk("b", "do"), chunk("b", "ne"), json!({"Stopped": {"reason": "end_turn"}})],
                };
                let first = 5 + u64::from(w.polls) * 10;
                let frames = events.into_iter().enumerate().map(|(i, e)| json!({"seq": first + i as u64, "event": e}));
                json!({"frames": frames.collect::<Vec<_>>(), "lost": false, "has_more": false})
            }
            "sessions/s2/send" => json!({"sent": true}),
            "sessions/s2/output" => {
                let text = w.posts.last().unwrap().1["message"].as_str().unwrap().to_string();
                let id = text.split("CRABWIRE-").nth(1).unwrap().split('-').next().unwrap().to_string();
                json!({"content": format!("> {text}\nCRABWIRE-{id}-START\nseen\nCRABWIRE-{id}-END\n")})
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        (status, [(EPOCH, w.epoch.to_string())], Json(reply)).into_response()
    }

    async fn setup(disposition: &str) -> (Aoe, Arc<Mutex<World>>) {
        let bed = Bed::new();
        let world = Arc::new(Mutex::new(World { disposition: disposition.into(), ..World::default() }));
        let app = Router::new().route("/api/{*path}", axum::routing::any(answer)).with_state(world.clone());
        let address = format!("http://127.0.0.1:{}", serve_http(app).await);
        let env = bed.env(&[("AOE_DAEMON_URL", &address), ("AOE_SESSION_ID", "me")]);
        (Aoe::new(&env, "cred".into()), world)
    }

    fn a_prompt(session: &str) -> Prompt {
        Prompt { session: session.into(), text: "do it".into(), ..Prompt::default() }
    }

    #[tokio::test]
    async fn structured_and_terminal_sessions_answer() {
        let (aoe, world) = setup("sent").await;
        let states: Vec<_> = aoe.list().await.unwrap().into_iter().map(|s| (s.session, s.state)).collect();
        let want = [("s1", "idle"), ("s2", "idle"), ("s3", "working")].map(|(a, b)| (a.to_string(), b.to_string()));
        assert_eq!(states, want);
        let Ok(Answer::Later(answer)) = aoe.prompt(&a_prompt("s1")).await else { panic!() };
        assert_eq!(answer.await.as_deref(), Some("done"));
        let Ok(Answer::Later(answer)) = aoe.prompt(&a_prompt("s2")).await else { panic!() };
        assert_eq!(answer.await.as_deref(), Some("seen"));
        assert_eq!(world.lock().unwrap().posts[1].1["revive"], false);
        assert_eq!(aoe.create("/a/new", "claude").await.unwrap().session, "n1");
        world.lock().unwrap().epoch += 1;
        assert!(matches!(aoe.list().await, Err(Fault::Failed(_))), "restarted");
    }

    #[tokio::test]
    async fn a_steered_prompt_has_no_answer_of_its_own() {
        let (aoe, _) = setup("steered").await;
        assert!(matches!(aoe.prompt(&a_prompt("s1")).await, Ok(Answer::Unknown)));
        let mut turn = Turn { marker: "p".into(), ours: true, message: LastMessage::default() };
        assert_eq!(turn.event(&json!({"UserPromptSent": {"prompt_id": "p"}})), None);
        assert_eq!(turn.event(&json!({"UserPromptSent": {"prompt_id": "q"}})), Some(None));
        assert_eq!(turn.event(&json!({"Stopped": {"reason": "cancelled"}})), Some(None));
    }

    #[test]
    fn only_loopback_addresses_and_private_sockets() {
        use std::os::unix::fs::PermissionsExt;
        let bed = Bed::new();
        let place = |address: &str| find_place(&bed.env(&[("AOE_DAEMON_URL", address)]));
        assert!(matches!(place("http://localhost:9/x"), Some(Place::Address(a)) if a == "http://localhost:9"));
        assert!(place("http://example.com").is_none() && place("https://127.0.0.1").is_none());
        let folder = bed.path(".config/agent-of-empires/daemon");
        std::fs::create_dir_all(&folder).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(folder.join("api.sock")).unwrap();
        let mode = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        mode(&folder, 0o700);
        mode(&folder.join("api.sock"), 0o666);
        assert!(!trusted(&folder.join("api.sock")));
        mode(&folder.join("api.sock"), 0o600);
        assert!(trusted(&folder.join("api.sock")));
        mode(folder.parent().unwrap(), 0o777);
        assert!(!trusted(&folder.join("api.sock")));
    }
}
