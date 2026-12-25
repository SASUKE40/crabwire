//! Agents of the Happy desktop daemon, over HTTP on its private socket.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, data, exact_args, fail, manifest,
        proc::Env,
        rpc,
        shared::{
            Prompt, Session, Wake, already_waiting, blocked, list_action, listing, native_key, not_running,
            prompt_action, session_events, unexpected, unreachable,
        },
        unknown_action,
    },
    util,
};
use regex::Regex;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};

const NAME: &str = "Happy";
const BODY_LIMIT: usize = 8 << 20;
const POLL: Duration = Duration::from_secs(10);
const REPLY_POLL: Duration = Duration::from_secs(3);

pub struct Happy {
    env: Env,
    shared: Arc<Shared>,
}

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    token: String,
}

impl Api {
    async fn send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<reqwest::Response> {
        let mut request = self.http.request(method, format!("http://localhost/v0/{path}")).bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(body);
        }
        request.send().await.map_err(|_| unreachable(NAME))
    }

    async fn get(&self, path: &str) -> Result<Value> {
        rpc::json_body(NAME, self.send(Method::GET, path, None).await?, BODY_LIMIT).await
    }

    /// The rows of one listing, which are the answer itself or sit under its name.
    async fn rows(&self, kind: &str) -> Result<Vec<Value>> {
        let response = self.send(Method::GET, kind, None).await?;
        if kind == "workspaces" && response.status() == StatusCode::SERVICE_UNAVAILABLE {
            return Ok(vec![]);
        }
        let mut page = rpc::json_body(NAME, response, BODY_LIMIT).await?;
        let rows = if page.is_array() { page.take() } else { page[kind].take() };
        if let Value::Array(rows) = rows { Ok(rows) } else { Err(unexpected(NAME)) }
    }

    async fn sessions(&self) -> Result<Vec<Session>> {
        let (projects, workspaces, bots, tasks) =
            tokio::try_join!(self.rows("projects"), self.rows("workspaces"), self.rows("bots"), self.rows("tasks"))?;
        let mut out: Vec<Session> = vec![];
        for row in [projects, workspaces, bots, tasks].iter().flatten().filter(|r| r["status"] == "active") {
            collect(row, &row["compute"]["path"], 0, &mut out);
        }
        Ok(out)
    }

    /// Whether the prompt with `id` was answered, and how; `None` while it runs.
    async fn outcome(&self, agent: &str, id: &str) -> Result<Option<String>> {
        let mut path = format!("agents/{agent}/messages?omitToolData=true");
        for _ in 0..3 {
            let page = self.get(&path).await?;
            let runs = page["runs"].as_array().ok_or_else(|| unexpected(NAME))?;
            if let Some(answer) = runs.iter().find_map(|run| run_answer(run, id)) {
                return Ok(answer);
            }
            let Some(first) = runs.first().and_then(|r| r["id"].as_str()).filter(|_| page["hasMore"] == true) else {
                break;
            };
            let before: String = url::form_urlencoded::byte_serialize(first.as_bytes()).collect();
            path = format!("agents/{agent}/messages?omitToolData=true&before={before}");
        }
        Ok(None)
    }
}

fn valid_id(id: &str) -> bool {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[a-z][a-z0-9]{1,95}\z").unwrap());
    ID.is_match(id)
}

/// Adds the agents of a row and of its subtasks.
fn collect(row: &Value, path: &Value, depth: usize, out: &mut Vec<Session>) {
    let path = if row["compute"]["path"].is_string() { &row["compute"]["path"] } else { path };
    let agents = row["agents"].as_array().into_iter().flatten().chain(row.get("agent"));
    for agent in agents {
        let hidden = agent["archived"] == true
            || !agent["archivedAt"].is_null()
            || agent["canSendMessages"] == false
            || agent["userVisible"] == false;
        let Some(id) = agent["id"].as_str().filter(|id| valid_id(id) && !hidden) else { continue };
        if out.iter().any(|s| s.session == id) {
            continue;
        }
        let name = [&agent["name"], &agent["title"], &row["name"], &row["title"]].into_iter().find_map(Value::as_str);
        let session = Session::new("happy", id, "happy", state(agent));
        out.push(session.name(name.unwrap_or_default()).dir(path.as_str().unwrap_or_default()));
    }
    for task in row["subtasks"].as_array().into_iter().flatten().filter(|_| depth < 8) {
        collect(task, path, depth + 1, out);
    }
}

fn state(agent: &Value) -> &'static str {
    let busy = |v: &Value| {
        let word = v["type"].as_str().or(v.as_str()).unwrap_or_default();
        ["thinking", "working", "generating_tools", "running_tools"].contains(&word)
    };
    if agent["pendingQuestionId"].is_string() {
        "blocked"
    } else if [&agent["status"], &agent["state"], &agent["activity"]].into_iter().any(busy) {
        "working"
    } else {
        "idle"
    }
}

/// What a run says about our message: outer `None` when it is not in it or still runs, an empty answer when
/// there will be none.
fn run_answer(run: &Value, id: &str) -> Option<Option<String>> {
    let messages = run["messages"].as_array()?;
    let users: Vec<&Value> = messages.iter().filter(|m| m["role"] == "user").collect();
    users.iter().find(|m| m["id"] == id)?;
    match run["status"].as_str() {
        _ if users.len() > 1 => return Some(Some(String::new())),
        Some("aborted" | "failed") => return Some(Some(String::new())),
        Some("completed") => {}
        _ => return None,
    }
    let blocks = messages.iter().filter(|m| m["role"] == "agent").flat_map(|m| {
        let blocks = m["blocks"].as_array().or(m["content"].as_array());
        blocks.into_iter().flatten().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str())
    });
    let text: Vec<&str> = blocks.filter(|t| !t.trim().is_empty()).collect();
    Some(Some(text.join("\n\n")))
}

/// The same conversation always gives the same id, so that a repeated prompt is not a second message.
fn message_id(conversation: &str) -> String {
    format!("a{}", &util::sha256_hex(conversation)[..23])
}

impl Happy {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared }
    }

    fn folder(&self) -> PathBuf {
        let home = self.env.get("HAPPY_HOME_DIR").map(PathBuf::from);
        home.unwrap_or_else(|| self.env.home().join(".happy")).join("agent")
    }

    fn api(&self) -> Result<Api> {
        let token = data::read_small(&self.folder().join("token"), 256).and_then(|t| String::from_utf8(t).ok());
        let ok = |t: &str| t.len() == 43 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let token = token.map(|t| t.trim().to_string()).filter(|t| ok(t)).ok_or_else(|| unreachable(NAME))?;
        let http = rpc::socket_http(&self.folder().join("server.sock")).timeout(Duration::from_secs(10)).build()?;
        Ok(Api { http, token })
    }

    fn installed(&self) -> bool {
        cfg!(unix) && rpc::is_socket(&self.folder().join("server.sock")) && self.api().is_ok()
    }

    async fn poll(&self, ctx: &Ctx) -> Result<()> {
        loop {
            let sessions = self.api()?.sessions().await?;
            self.shared.sync(ctx, "happy", &sessions).await;
            self.shared.healthy("happy");
            tokio::time::sleep(POLL).await;
        }
    }

    async fn prompt(&self, ctx: &Ctx, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &[])?;
        let agent = prompt.session.as_str();
        if !valid_id(agent) {
            return Err(not_running());
        }
        let key = native_key("happy", agent);
        let pending = self.shared.wake(&key);
        if pending.as_ref().is_some_and(|w| w.conversation != prompt.conversation) {
            return Err(already_waiting());
        }
        let api = self.api()?;
        let session = api.sessions().await?.into_iter().find(|s| s.session == agent).ok_or_else(not_running)?;
        if session.state == "blocked" {
            return Err(blocked());
        }
        let mode = self.mode(&api, agent).await?;
        let id = message_id(&prompt.conversation);
        let body = json!({"id": id, "text": prompt.text, "mode": mode});
        let sent = api.send(Method::POST, &format!("agents/{agent}/send"), Some(&body)).await?;
        if sent.status() != StatusCode::ACCEPTED {
            return Err(fail("Happy refused the message."));
        }
        if pending.is_none() {
            let wake = self.shared.register("happy", vec![key], &prompt);
            tokio::spawn(follow(api, self.shared.clone(), ctx.clone(), wake, id));
        }
        Ok(json!({"delivered": true}))
    }

    async fn mode(&self, api: &Api, agent: &str) -> Result<Value> {
        let mut mode = api.get(&format!("agents/{agent}/mode")).await?["mode"].take();
        if mode.is_null() {
            mode = api.get("config").await?["defaults"].take();
            if mode.is_object() {
                mode["serviceTier"] = Value::Null;
            }
        }
        let fields = ["providerId", "modelId", "effort", "permissionMode", "serviceTier"];
        let chosen: Option<serde_json::Map<_, _>> =
            fields.iter().map(|k| Some((k.to_string(), mode.get(*k)?.clone()))).collect();
        chosen.map(Value::Object).ok_or_else(|| fail("Choose a model for this Happy agent first."))
    }
}

async fn follow(api: Api, shared: Arc<Shared>, ctx: Ctx, wake: Arc<Wake>, id: String) {
    while shared.alive(&wake) {
        tokio::time::sleep(REPLY_POLL).await;
        if let Ok(Some(text)) = api.outcome(&wake.session, &id).await {
            return shared.answer(&ctx, &wake, &text);
        }
    }
}

#[async_trait::async_trait]
impl Capability for Happy {
    fn name(&self) -> &'static str {
        "happy"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        (!self.installed()).then(|| "Start Happy on this computer.".into())
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        let about = "See and message Happy agents.";
        self.installed().then(|| manifest("1", NAME, about, actions, &session_events("happy")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("happy");
        self.shared.watch("happy", true, || self.poll(&ctx)).await;
        Ok(())
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&self.api()?.sessions().await?))
            }
            "prompt" => self.prompt(ctx, &args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("happy")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, prompt, until};
    use axum::{
        Json, Router,
        extract::{Path, State},
        http::HeaderMap,
        response::{IntoResponse, Response},
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct World {
        mode: Value,
        runs: Vec<Value>,
        sent: Vec<Value>,
    }
    type Shared = Arc<Mutex<World>>;

    async fn answer(
        State(world): State<Shared>,
        headers: HeaderMap,
        Path(path): Path<String>,
        body: Option<Json<Value>>,
    ) -> Response {
        assert_eq!(headers["authorization"], format!("Bearer {}", "t".repeat(43)));
        let mut w = world.lock().unwrap();
        Json(match path.as_str() {
            "projects" => json!({"projects": [
                {"status": "active", "name": "web", "compute": {"path": "/a/web"}, "agents": [
                    {"id": "a1", "status": "running_tools"}, {"id": "a2", "archived": true},
                    {"id": "a3", "canSendMessages": false}, {"id": "BAD"}]},
                {"status": "archived", "agents": [{"id": "a4"}]}]}),
            "workspaces" => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            "bots" => {
                json!({"bots": [{"status": "active", "agent": {"id": "b1", "name": "bot", "pendingQuestionId": "q"}}]})
            }
            "tasks" => json!([{"status": "active", "compute": {"path": "/a/t"}, "agent": {"id": "t1"},
                "subtasks": [{"agent": {"id": "t2"}}]}]),
            "config" => {
                json!({"defaults": {"providerId": "p", "modelId": "m", "effort": "high", "permissionMode": "ask",
                "serviceTier": "fast", "other": 1}})
            }
            "agents/t1/mode" => json!({"mode": w.mode}),
            "agents/t1/send" => {
                w.sent.push(body.unwrap().0);
                return StatusCode::ACCEPTED.into_response();
            }
            "agents/t1/messages" => json!({"runs": w.runs, "hasMore": false}),
            _ => return StatusCode::NOT_FOUND.into_response(),
        })
        .into_response()
    }

    fn setup() -> (Bed, Happy, Ctx, Shared) {
        let bed = Bed::new();
        let folder = bed.path(".happy/agent");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("token"), "t".repeat(43)).unwrap();
        let world = Shared::default();
        let app = Router::new().route("/v0/{*path}", axum::routing::any(answer)).with_state(world.clone());
        let listener = tokio::net::UnixListener::bind(folder.join("server.sock")).unwrap();
        tokio::spawn(async { axum::serve(listener, app).await });
        let cap = Happy::new(bed.env(&[]), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        (bed, cap, ctx, world)
    }

    #[tokio::test]
    async fn lists_visible_agents() {
        let (_bed, cap, ctx, _) = setup();
        assert!(cap.manifest(&ctx).await.is_some());
        let sessions = cap.invoke(&ctx, "list", json!({})).await.unwrap()["sessions"].take();
        let rows: Vec<_> =
            sessions.as_array().unwrap().iter().map(|s| [&s["session"], &s["state"], &s["dir"], &s["name"]]).collect();
        assert_eq!(
            json!(rows),
            json!([
                ["a1", "working", "web", "web"],
                ["b1", "blocked", "", "bot"],
                ["t1", "idle", "t", ""],
                ["t2", "idle", "t", ""]
            ])
        );
    }

    #[tokio::test]
    async fn a_repeated_prompt_has_the_same_id() {
        let (bed, cap, ctx, world) = setup();
        for _ in 0..2 {
            cap.invoke(&ctx, "prompt", prompt("t1", "happy", "do")).await.unwrap();
        }
        let sent = world.lock().unwrap().sent.clone();
        assert_eq!(sent[0], sent[1]);
        let id = sent[0]["id"].as_str().unwrap().to_string();
        assert_eq!(id, format!("a{}", &util::sha256_hex("h_1")[..23]));
        assert_eq!(
            sent[0]["mode"],
            json!({"providerId": "p", "modelId": "m", "effort": "high", "permissionMode": "ask", "serviceTier": null})
        );
        let mut other = prompt("t1", "happy", "do");
        other["conversation"] = "h_2".into();
        assert!(cap.invoke(&ctx, "prompt", other).await.is_err());
        assert!(cap.invoke(&ctx, "prompt", prompt("b1", "happy", "do")).await.is_err(), "blocked");
        let text = |t: &str| json!({"role": "agent", "blocks": [{"type": "text", "text": t}, {"type": "tool"}]});
        world.lock().unwrap().runs = vec![
            json!({"id": "r1", "status": "completed", "messages": [{"role": "user", "id": id}, text("a"), text("b")]}),
        ];
        assert_eq!(bed.host.wait("happy.reply", 1).await[0]["text"], "a\n\nb");
        until(|| bed.shared.wake("native:happy:t1").is_none()).await;
    }

    #[test]
    fn runs() {
        let run = |status: &str, users: &[&str]| {
            let messages: Vec<Value> = users.iter().map(|u| json!({"role": "user", "id": u})).collect();
            run_answer(&json!({"status": status, "messages": messages}), "m")
        };
        let silent = Some(Some(String::new()));
        assert_eq!(run("running", &["m"]), None);
        assert_eq!(run("completed", &["x"]), None);
        assert_eq!(run("completed", &["m", "x"]), silent);
        assert_eq!(run("aborted", &["m"]), silent);
    }
}
