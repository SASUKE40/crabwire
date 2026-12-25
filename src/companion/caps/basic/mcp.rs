//! Local MCP servers, as programs or loopback HTTP endpoints.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, action, exact_args, fail, manifest,
        proc::{Env, OnDrop},
        rpc::{self, CallError, Peer, Sse},
        shared::lock,
        unknown_action,
    },
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const CALL_LIMIT: Duration = Duration::from_secs(110);
const RESULT_LIMIT: usize = 1 << 20;
const PROTOCOL: &str = "2025-06-18";

/// One `NAME=COMMAND` or `NAME=URL` setting.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    pub name: String,
    target: Target,
}

#[derive(Debug, Clone, PartialEq)]
enum Target {
    Command(Vec<String>),
    Url(url::Url),
}

/// Checks the `--mcp` settings. The error never repeats the input, which may hold secrets.
pub fn parse_servers(specs: &[String]) -> Result<Vec<ServerSpec>> {
    let bad = || {
        fail(
            "Pass each MCP server as NAME=COMMAND or NAME=URL. Names must be unique, use letters, digits, '-' and '_', \
             and URLs must start with http://localhost, http://127.0.0.1 or http://[::1]. At most 16 servers.",
        )
    };
    let size = serde_json::to_string(specs)?.len();
    if specs.len() > 16 || size > 32 << 10 {
        return Err(bad());
    }
    let parsed: Option<Vec<_>> = specs.iter().map(|s| parse_server(s)).collect();
    let parsed = parsed.ok_or_else(bad)?;
    let names: BTreeSet<&str> = parsed.iter().map(|s| s.name.as_str()).collect();
    if names.len() == parsed.len() { Ok(parsed) } else { Err(bad()) }
}

fn parse_server(spec: &str) -> Option<ServerSpec> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_-]{0,47}\z").unwrap());
    let (name, target) = spec.split_once('=')?;
    let target = target.trim();
    if !NAME.is_match(name) || target.contains('\0') {
        return None;
    }
    let is_url = target.split_once("://").is_some_and(|(scheme, _)| scheme.bytes().all(|b| b.is_ascii_alphabetic()));
    let target = if is_url {
        let url = rpc::loopback_url(target, &["http"])?;
        if !["localhost", "127.0.0.1", "[::1]"].contains(&url.host_str()?) {
            return None;
        }
        Target::Url(url)
    } else {
        let words = shlex::split(target)?;
        words.first().filter(|w| !w.is_empty())?;
        Target::Command(words)
    };
    Some(ServerSpec { name: name.into(), target })
}

struct Server {
    spec: ServerSpec,
    /// Held for a whole call, which is what serialises calls per server.
    conn: tokio::sync::Mutex<Option<Conn>>,
    connected: AtomicBool,
}

enum Conn {
    Program(Peer),
    Http(HttpConn),
}

struct HttpConn {
    client: reqwest::Client,
    url: url::Url,
    session: Option<String>,
    next: AtomicU64,
}

type Servers = Arc<Vec<Server>>;

pub struct LocalMcp {
    env: Env,
    /// The servers in use and the settings they were made from.
    servers: Mutex<Option<(Vec<String>, Servers)>>,
}

enum Failure {
    /// The server answered with an error; the connection is fine.
    Tool(String),
    /// The connection is unusable.
    Broken(crate::Error),
}

impl From<CallError> for Failure {
    fn from(e: CallError) -> Self {
        match e {
            CallError::Rpc { message, .. } => Self::Tool(message),
            _ => Self::Broken(fail("The MCP server stopped answering. The call was not repeated.")),
        }
    }
}

impl LocalMcp {
    pub(crate) fn new(env: Env) -> Self {
        Self { env, servers: Mutex::default() }
    }

    fn servers(&self, ctx: &Ctx) -> Result<Servers> {
        let specs: Vec<String> = serde_json::from_value(ctx.settings["mcp_servers"].clone()).unwrap_or_default();
        let mut servers = lock(&self.servers);
        if let Some((_, current)) = servers.as_ref().filter(|s| s.0 == specs) {
            return Ok(current.clone());
        }
        let make = |spec| Server { spec, conn: Default::default(), connected: false.into() };
        let made: Servers = Arc::new(parse_servers(&specs)?.into_iter().map(make).collect());
        *servers = Some((specs, made.clone()));
        Ok(made)
    }

    /// Runs `requests` on the server's connection. The connection is taken out meanwhile, so an error, a timeout
    /// or a cancelled job leaves none behind.
    async fn with<T, F>(&self, server: &Server, requests: impl FnOnce(Conn) -> F) -> Result<T>
    where
        F: Future<Output = (Conn, Result<T, Failure>)>,
    {
        let work = async {
            let mut slot = server.conn.lock().await;
            let conn = match slot.take().filter(|c| !matches!(c, Conn::Program(p) if p.closed())) {
                Some(conn) => conn,
                None => {
                    server.connected.store(false, Ordering::Relaxed);
                    self.open(&server.spec).await?
                }
            };
            server.connected.store(true, Ordering::Relaxed);
            let lost = OnDrop(|| server.connected.store(false, Ordering::Relaxed));
            let (conn, result) = requests(conn).await;
            if !matches!(result, Err(Failure::Broken(_))) {
                std::mem::forget(lost);
                *slot = Some(conn);
            }
            result.map_err(|e| match e {
                Failure::Tool(message) => fail(safe_message(&message)),
                Failure::Broken(e) => e,
            })
        };
        let late = |_| Err(fail("The MCP server took too long. The call was not repeated."));
        tokio::time::timeout(CALL_LIMIT, work).await.unwrap_or_else(late)
    }

    async fn open(&self, spec: &ServerSpec) -> Result<Conn> {
        let hello = json!({
            "protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "crabwire", "version": env!("CARGO_PKG_VERSION")},
        });
        let failed = || fail("The MCP server could not be started.");
        let mut conn = match &spec.target {
            Target::Command(words) => {
                let program = program(&self.env, &words[0]).ok_or_else(failed)?;
                let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
                let env = self.env.child(&["SHELL", "TERM"]);
                let (peer, _notes) = Peer::stdio(&program, &args, &env, answer).map_err(|_| failed())?;
                Conn::Program(peer)
            }
            Target::Url(url) => {
                let client = rpc::pin_localhost(rpc::local_http()).build()?;
                Conn::Http(HttpConn { client, url: url.clone(), session: None, next: 1.into() })
            }
        };
        let ready = conn.request("initialize", hello).await;
        ready.map_err(|e| match e {
            Failure::Tool(_) => fail("The MCP server refused the connection."),
            Failure::Broken(e) => e,
        })?;
        conn.initialized().await?;
        Ok(conn)
    }
}

/// A command may also be a path relative to the working directory.
fn program(env: &Env, name: &str) -> Option<PathBuf> {
    env.which(name).or_else(|| {
        let relative = name.contains('/').then(|| std::path::absolute(name).ok())??;
        env.which(relative.to_str()?)
    })
}

fn answer(method: &str, _params: &Value) -> Option<Result<Value, i64>> {
    Some(if method == "ping" { Ok(json!({})) } else { Err(-32601) })
}

impl Conn {
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        match self {
            Self::Program(peer) => Ok(peer.call(method, params, CALL_LIMIT).await?),
            Self::Http(http) => http.request(method, params).await,
        }
    }

    async fn initialized(&self) -> Result<()> {
        match self {
            Self::Program(peer) => peer.notify("notifications/initialized", json!({})),
            Self::Http(http) => {
                http.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
            }
        }
        Ok(())
    }
}

impl HttpConn {
    async fn post(&self, message: &Value) -> Result<reqwest::Response> {
        let mut request = self.client.post(self.url.clone()).json(message);
        request = request.header("accept", "application/json, text/event-stream");
        if message["method"] != "initialize" {
            request = request.header("mcp-protocol-version", PROTOCOL);
        }
        if let Some(session) = &self.session {
            request = request.header("mcp-session-id", session);
        }
        let response = request.send().await.map_err(|_| fail("The MCP server cannot be reached."))?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(fail(format!("The MCP server answered with status {}.", response.status().as_u16())))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut reply = self.exchange(&message, id).await.map_err(Failure::Broken)?;
        match reply.get("error") {
            Some(e) if !e.is_null() => Err(Failure::Tool(e["message"].as_str().unwrap_or_default().into())),
            _ => Ok(reply["result"].take()),
        }
    }

    async fn exchange(&mut self, message: &Value, id: u64) -> Result<Value> {
        let unexpected = || fail("The MCP server sent an unexpected answer.");
        let response = self.post(message).await?;
        if let Some(session) = response.headers().get("mcp-session-id") {
            self.session = Some(session.to_str().map_err(|_| unexpected())?.into());
        }
        let kind = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !kind.to_ascii_lowercase().starts_with("text/event-stream") {
            let body = rpc::body(response, RESULT_LIMIT + 4096).await?;
            return serde_json::from_slice(&body).map_err(|_| unexpected());
        }
        let mut events = Sse::new(response);
        events.strict = true;
        while let Some(event) = events.next().await? {
            if event["id"] == id && event.get("method").is_none() {
                return Ok(event);
            }
        }
        Err(fail("The MCP server stopped answering. The call was not repeated."))
    }
}

impl Drop for HttpConn {
    fn drop(&mut self) {
        let (Some(session), Ok(runtime)) = (self.session.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        let request = self.client.delete(self.url.clone()).header("mcp-session-id", session);
        runtime.spawn(request.timeout(Duration::from_secs(2)).send());
    }
}

/// Passes a server's message on only when it is short, plain and cannot contain a credential.
fn safe_message(message: &str) -> String {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\A[A-Za-z0-9 ,.;:!?'"()_-]{1,160}\z"#).unwrap());
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        let words = "authorization|bearer|credential|(api)?key|password|secret|token";
        Regex::new(&format!(r"(?i)(\A|[^a-z])({words})s?(\z|[^a-z])")).unwrap()
    });
    let message = message.trim();
    if PLAIN.is_match(message) && !SECRET.is_match(message) {
        message.into()
    } else {
        "The MCP tool failed. Check the MCP server on this computer.".into()
    }
}

async fn list_tools(mut conn: Conn) -> (Conn, Result<Value, Failure>) {
    let mut tools = vec![];
    let mut seen = BTreeSet::new();
    let mut params = json!({});
    let result = loop {
        let page = match conn.request("tools/list", params).await {
            Ok(page) => page,
            Err(e) => break Err(e),
        };
        for tool in page["tools"].as_array().into_iter().flatten() {
            let Some(name) = tool["name"].as_str() else { continue };
            let description = tool["description"].as_str().unwrap_or_default();
            tools.push(json!({"name": name, "description": description, "inputSchema": tool["inputSchema"]}));
        }
        match page["nextCursor"].as_str() {
            None => break Ok(json!({"tools": tools})),
            Some(cursor) if seen.len() < 100 && seen.insert(cursor.to_string()) => params = json!({"cursor": cursor}),
            Some(_) => break Err(Failure::Broken(fail("The MCP server's tool list does not end."))),
        }
    };
    (conn, result)
}

async fn call_tool(mut conn: Conn, tool: &str, arguments: &Value) -> (Conn, Result<Value, Failure>) {
    let result = conn.request("tools/call", json!({"name": tool, "arguments": arguments})).await;
    let result = result.and_then(|mut result| {
        let Some(content) = result["content"].as_array().cloned() else {
            return Err(Failure::Broken(fail("The MCP server sent an unexpected answer.")));
        };
        if result["isError"] == true {
            let text = content.iter().find_map(|c| c["text"].as_str());
            return Err(Failure::Tool(text.unwrap_or_default().into()));
        }
        let mut out = json!({"content": content, "isError": false});
        if result["structuredContent"].is_object() {
            out["structuredContent"] = result["structuredContent"].take();
        }
        Ok(out)
    });
    (conn, result)
}

fn bounded(result: Value) -> Result<Value> {
    if result.to_string().len() > RESULT_LIMIT {
        return Err(fail("The result is larger than 1 MiB. Request less data."));
    }
    Ok(result)
}

async fn online(server: &Server) -> bool {
    let Target::Url(url) = &server.spec.target else {
        return match server.conn.try_lock() {
            Ok(conn) => matches!(&*conn, Some(Conn::Program(peer)) if !peer.closed()),
            Err(_) => server.connected.load(Ordering::Relaxed),
        };
    };
    let Ok(client) = rpc::pin_localhost(rpc::local_http()).build() else { return false };
    let probe = client.get(url.clone()).header("accept", "text/event-stream").send();
    tokio::time::timeout(Duration::from_secs(3), probe).await.is_ok_and(|r| r.is_ok())
}

#[async_trait::async_trait]
impl Capability for LocalMcp {
    fn name(&self) -> &'static str {
        "mcp"
    }

    async fn unavailable(&self, ctx: &Ctx) -> Option<String> {
        match self.servers(ctx) {
            Ok(servers) if servers.is_empty() => Some("Add a local MCP server with --mcp NAME=COMMAND.".into()),
            Ok(_) => None,
            Err(e) => Some(e.message),
        }
    }

    async fn manifest(&self, ctx: &Ctx) -> Option<Value> {
        if self.unavailable(ctx).await.is_some() {
            return None;
        }
        let text = || json!({"type": "string"});
        let actions = json!({
            "servers": action("List the MCP servers on this computer.", json!({})),
            "tools": action("List the tools of one MCP server.", json!({"server": text()})),
            "call": action(
                "Call a tool of an MCP server on this computer.",
                json!({"server": text(), "tool": text(), "arguments": {"type": "object"}}),
            ),
        });
        Some(manifest("1", "Local MCP", "Use MCP servers that run on this computer.", actions, &[]))
    }

    /// Connections live as long as the event stream.
    async fn run(&self, _ctx: Ctx) -> Result<()> {
        let _close = OnDrop(|| *lock(&self.servers) = None);
        std::future::pending().await
    }

    async fn invoke(&self, ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        let servers = self.servers(ctx)?;
        let find = |name: &Value| {
            let server = name.as_str().and_then(|n| servers.iter().find(|s| s.spec.name == n));
            server.ok_or_else(|| fail("There is no local MCP server with this name. List the servers first."))
        };
        match action {
            "servers" => {
                exact_args(&args, &[])?;
                let states = futures::future::join_all(servers.iter().map(online)).await;
                let rows = servers.iter().zip(states).map(|(server, online)| {
                    let kind = if matches!(server.spec.target, Target::Url(_)) { "http" } else { "stdio" };
                    json!({"name": server.spec.name, "kind": kind, "online": online})
                });
                Ok(json!({"servers": rows.collect::<Vec<_>>()}))
            }
            "tools" => {
                let map = exact_args(&args, &["server"])?;
                bounded(self.with(find(&map["server"])?, list_tools).await?)
            }
            "call" => {
                let map = exact_args(&args, &["server", "tool", "arguments"])?;
                let server = find(&map["server"])?;
                let tool = map["tool"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| fail("Pass a tool name."))?;
                if !map["arguments"].is_object() {
                    return Err(fail("Pass arguments as an object."));
                }
                bounded(self.with(server, |conn| call_tool(conn, tool, &map["arguments"])).await?)
            }
            _ => Err(unknown_action()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, until};
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };

    const SERVER: &str = r#"#!/usr/bin/env python3
import json, os, sys
open(os.environ["HOME"] + "/starts", "a").write("x")
def reply(m, **k): print(json.dumps({"jsonrpc": "2.0", "id": m["id"], **k}), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    method, p = m["method"], m.get("params") or {}
    if method == "initialize": reply(m, result={"protocolVersion": p["protocolVersion"], "capabilities": {}})
    elif method == "tools/list":
        if "cursor" in p: reply(m, result={"tools": [{"name": "two", "inputSchema": {"type": "object"}, "x": 1}]})
        else: reply(m, result={"tools": [{"name": "one", "description": "d", "inputSchema": {}}], "nextCursor": "c"})
    elif method == "tools/call":
        a = p["arguments"]
        if p["name"] == "crash": open(os.environ["HOME"] + "/crashes", "a").write("x"); sys.exit(1)
        if p["name"] == "fail": reply(m, result={"isError": True, "content": [{"type": "text", "text": a["m"]}]})
        elif p["name"] == "big": reply(m, result={"content": [{"type": "text", "text": "x" * 1048576}]})
        else: reply(m, result={"content": [{"type": "text", "text": a["m"]}], "structuredContent": {"n": 1}})
"#;

    #[test]
    fn specs() {
        let parse = |s: &[&str]| parse_servers(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        for ok in ["a=npx 'x y'", "A-1_b=http://localhost:3000/mcp", "a=http://[::1]:1/", "a=/bin/x --url=http://x"] {
            assert!(parse(&[ok]).is_ok(), "{ok}");
        }
        for bad in [
            "npx",
            "=x",
            "a=",
            "a b=x",
            "a='x",
            "a=http://127.0.0.2/",
            "a=http://127.1/",
            "a=http://localhost.example/",
            "a=https://localhost/",
            "a=http://u:hunter2@localhost/",
            "a=http://[::ffff:7f00:1]/",
            "-a=x",
        ] {
            let error = parse(&[bad]).unwrap_err();
            assert!(!error.message.contains("hunter2"), "{bad}");
        }
        assert!(parse(&["a=x", "a=y"]).is_err());
        assert!(parse(&vec!["a=x"; 17]).is_err());
        assert!(parse(&[&format!("a={}", "x".repeat(32 << 10))]).is_err());
    }

    #[test]
    fn only_harmless_messages_pass() {
        assert_eq!(safe_message("File not found: a.txt"), "File not found: a.txt");
        assert_eq!(safe_message("monkeys"), "monkeys");
        for hidden in ["bad token", "API_KEY missing", "Tokens!", "see /home/x", "a\nb", "", &"a".repeat(161)] {
            assert!(safe_message(hidden).starts_with("The MCP tool failed"), "{hidden}");
        }
    }

    #[tokio::test]
    async fn stdio_servers() {
        let bed = Bed::new();
        bed.program("server", SERVER);
        let cap = LocalMcp::new(bed.env(&[]));
        let ctx = bed.ctx(json!({"mcp_servers": ["one=server"]}));
        let call = |tool: &str, m: &str| {
            cap.invoke(&ctx, "call", json!({"server": "one", "tool": tool, "arguments": {"m": m}}))
        };
        let servers = || cap.invoke(&ctx, "servers", json!({}));
        assert_eq!(servers().await.unwrap(), json!({"servers": [{"name": "one", "kind": "stdio", "online": false}]}));
        let tools = cap.invoke(&ctx, "tools", json!({"server": "one"})).await.unwrap();
        assert_eq!(
            tools["tools"],
            json!([{"name": "one", "description": "d", "inputSchema": {}},
                {"name": "two", "description": "", "inputSchema": {"type": "object"}}])
        );
        assert_eq!(servers().await.unwrap()["servers"][0]["online"], true);
        assert_eq!(
            call("say", "hi").await.unwrap(),
            json!({"content": [{"type": "text", "text": "hi"}], "isError": false, "structuredContent": {"n": 1}})
        );
        assert_eq!(call("fail", "No such row").await.unwrap_err().message, "No such row");
        assert!(!call("fail", "bad token abc").await.unwrap_err().message.contains("abc"));
        assert_eq!(bed.read("starts"), "x", "one connection is reused");
        assert!(call("crash", "").await.is_err());
        assert_eq!(bed.read("crashes"), "x", "never replayed");
        assert!(call("say", "again").await.is_ok());
        assert_eq!(bed.read("starts"), "xx");
        assert!(call("big", "").await.is_err());
        assert!(cap.invoke(&ctx, "tools", json!({"server": "two"})).await.is_err());

        assert!(call("say", "again").await.is_ok());
        let mut run = cap.run(ctx.clone());
        assert!(futures::poll!(&mut run).is_pending());
        drop(run);
        assert_eq!(servers().await.unwrap()["servers"][0]["online"], false);
    }

    #[tokio::test]
    async fn http_servers() {
        static DELETED: AtomicBool = AtomicBool::new(false);
        async fn mcp(headers: HeaderMap, Json(m): Json<Value>) -> axum::response::Response {
            let reply = |result: Value| json!({"jsonrpc": "2.0", "id": m["id"], "result": result});
            if m["method"] == "initialize" {
                return ([("mcp-session-id", "s1")], Json(reply(json!({})))).into_response();
            }
            if headers["mcp-session-id"] != "s1" {
                return StatusCode::NOT_FOUND.into_response();
            }
            match m["params"]["name"].as_str() {
                None => StatusCode::ACCEPTED.into_response(),
                Some("move") => (StatusCode::FOUND, [("location", "http://example.com/")], "secret").into_response(),
                Some(_) => {
                    let text = format!(
                        "data: {{\"method\":\"notifications/progress\"}}\n\ndata: {}\n\n",
                        reply(json!({"content": []}))
                    );
                    ([("content-type", "text/event-stream")], text).into_response()
                }
            }
        }
        let app = Router::new().route("/mcp", post(mcp).delete(|| async { DELETED.store(true, Ordering::SeqCst) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async { axum::serve(listener, app).await });
        let bed = Bed::new();
        let cap = LocalMcp::new(bed.env(&[]));
        let ctx =
            bed.ctx(json!({"mcp_servers": [format!("w=http://localhost:{port}/mcp"), "off=http://127.0.0.1:1/"]}));
        let servers = cap.invoke(&ctx, "servers", json!({})).await.unwrap();
        assert_eq!(servers["servers"][0], json!({"name": "w", "kind": "http", "online": true}));
        assert_eq!(servers["servers"][1]["online"], false);
        let call = |tool: &str| cap.invoke(&ctx, "call", json!({"server": "w", "tool": tool, "arguments": {}}));
        assert_eq!(call("x").await.unwrap(), json!({"content": [], "isError": false}));
        assert_eq!(call("move").await.unwrap_err().message, "The MCP server answered with status 302.");
        until(|| DELETED.load(Ordering::SeqCst)).await;
    }
}
