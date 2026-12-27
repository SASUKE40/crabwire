//! Whole flows through the HTTP surface, as a browser, an app and two agents see it.

use axum::{
    Router,
    body::{Body, BodyDataStream},
    http::{HeaderMap, Request, header},
};
use crabwire::{
    app::{App, SharedApp},
    config, http, util,
};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tower::ServiceExt;

const BASE: &str = "https://crabwire.example.com";
const OWNER: &str = "owner-key-0123456789-0123456789";
const CLAUDE: &str = "claude-key-0123456789-0123456789";
const CODEX: &str = "codex-key-0123456789-0123456789";

struct Site {
    app: SharedApp,
    router: Router,
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("{} {}", self.status, self.text))
    }
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
    /// Value of a hidden form field.
    fn field(&self, name: &str) -> String {
        let start = format!("name=\"{name}\" value=\"");
        let rest = self.text.split(&start).nth(1).unwrap_or_else(|| panic!("no {name} in {}", self.text));
        rest.split('"').next().unwrap().into()
    }
}

fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new()).extend_pairs(fields).finish()
}

/// Path and query of a link to this server.
fn path(link: &str) -> &str {
    link.strip_prefix(BASE).unwrap_or(link)
}

fn query(link: &str, name: &str) -> Option<String> {
    url::Url::parse(link).unwrap().query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

impl Site {
    /// An instance on this data directory, as `serve` would open it.
    fn open(dir: &tempfile::TempDir) -> Self {
        let settings = json!({"data_dir": dir.path(), "auth": {"agent_owner_access": false}});
        let app = App::new(config::test_config(settings)).unwrap();
        Self { router: http::router(app.clone()), app }
    }

    async fn raw(&self, method: &str, path: &str, headers: &[(&str, &str)], body: String) -> axum::response::Response {
        let mut req = Request::builder().method(method).uri(path).header(header::HOST, "crabwire.example.com");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        self.router.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap()
    }
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: String) -> Answer {
        let (parts, body) = self.raw(method, path, headers, body).await.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 24).await.unwrap();
        Answer { status: parts.status.as_u16(), headers: parts.headers, text: String::from_utf8_lossy(&bytes).into() }
    }
    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Answer {
        self.send("GET", path, headers, String::new()).await
    }
    async fn post_form(&self, path: &str, cookie: &str, fields: &[(&str, &str)]) -> Answer {
        let headers = [("content-type", "application/x-www-form-urlencoded"), ("origin", BASE), ("cookie", cookie)];
        self.send("POST", path, &headers, form(fields)).await
    }

    /// Result of `tools/call`, or the bare answer when it is not a JSON-RPC result.
    async fn call(&self, key: &str, tool: &str, args: Value) -> Result<Value, Answer> {
        let bearer = format!("Bearer {key}");
        let headers = [
            ("authorization", bearer.as_str()),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-06-18"),
        ];
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args}});
        let answer = self.send("POST", "/mcp", &headers, body.to_string()).await;
        if answer.status == 200 { Ok(answer.json()["result"].clone()) } else { Err(answer) }
    }
    /// Structured content of a call that must succeed.
    async fn tool(&self, key: &str, tool: &str, args: Value) -> Value {
        let result = self.call(key, tool, args).await.unwrap_or_else(|a| panic!("{tool}: {} {}", a.status, a.text));
        assert_ne!(result["isError"], true, "{tool}: {result}");
        result["structuredContent"].clone()
    }
    async fn refused(&self, key: &str, tool: &str, args: Value) -> Value {
        let result = self.call(key, tool, args).await.unwrap_or_else(|a| panic!("{tool}: {} {}", a.status, a.text));
        assert_eq!(result["isError"], true, "{tool}: {result}");
        result
    }

    /// Signs the owner in with a link from the `login_link` tool; returns the cookie.
    async fn sign_in(&self) -> String {
        let link = self.tool(OWNER, "login_link", json!({})).await["url"].as_str().unwrap().to_string();
        let body = json!({"token": link.split("#t=").nth(1).unwrap()}).to_string();
        let answer = self.send("POST", "/auth/link", &[("origin", BASE)], body).await;
        assert_eq!(answer.status, 204, "{}", answer.text);
        answer.header("set-cookie").split(';').next().unwrap().to_string()
    }

    /// Pairs an agent with a code of the owner; returns its key.
    async fn pair(&self, agent: &str) -> String {
        let made = self.tool(OWNER, "connect_code", json!({"agent": agent})).await;
        let answer = self.send("POST", "/connect", &[], json!({"code": made["code"]}).to_string()).await;
        assert_eq!((answer.status, answer.json()["agent"].as_str()), (200, Some(agent)));
        let again = self.send("POST", "/connect", &[], json!({"code": made["code"]}).to_string()).await;
        assert_eq!((again.status, again.json()["error"].as_str()), (400, Some("invalid_grant")));
        answer.json()["key"].as_str().unwrap().to_string()
    }

    /// Server-sent events of an open stream.
    async fn events(&self, key: &str, query: &str) -> Events {
        let bearer = format!("Bearer {key}");
        let headers = [("authorization", bearer.as_str())];
        let res = self.raw("GET", &format!("/inbox/events{query}"), &headers, String::new()).await;
        assert_eq!(res.status(), 200);
        Events(res.into_body().into_data_stream())
    }
}

struct Events(BodyDataStream);

impl Events {
    /// `(event, data)`, or `None` when the stream has ended.
    async fn next(&mut self) -> Option<(String, Value)> {
        let frame = tokio::time::timeout(Duration::from_secs(10), self.0.next()).await.expect("a frame in time")?;
        let text = String::from_utf8(frame.unwrap().to_vec()).unwrap();
        let line = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim().to_string();
        Some((line("event:"), serde_json::from_str(&line("data:")).unwrap()))
    }
}

#[tokio::test]
async fn the_owner_signs_in_with_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let page = site.get("/login", &[]).await;
    assert_eq!((page.status, page.header("cache-control")), (200, "no-store"));
    let cookie = site.sign_in().await;
    let session = site.get("/auth/session", &[("cookie", &cookie)]).await.json();
    assert_eq!((&session["signed_in"], &session["via"]), (&json!(true), &json!("link")));
    let csrf = session["csrf"].as_str().unwrap();
    let out = site.send("POST", "/auth/logout", &[("cookie", &cookie), ("origin", BASE)], String::new()).await;
    assert_eq!(out.status, 403, "signing out needs the token");
    let headers = [("cookie", cookie.as_str()), ("origin", BASE), ("x-csrf-token", csrf)];
    assert!(site.send("POST", "/auth/logout", &headers, String::new()).await.status < 300);
    assert_eq!(site.get("/auth/session", &[("cookie", &cookie)]).await.json()["signed_in"], false);
}

#[tokio::test]
async fn an_app_signs_in_and_out() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let discovery = site.send("POST", "/mcp", &[], String::new()).await;
    assert_eq!(discovery.status, 401);
    assert!(discovery.header("www-authenticate").contains("/.well-known/oauth-protected-resource"));

    let app = json!({"client_name": "Note Taker", "redirect_uris": ["https://notes.example/cb"],
        "token_endpoint_auth_method": "none"});
    let client = site.send("POST", "/register", &[("content-type", "application/json")], app.to_string()).await;
    assert_eq!(client.status, 201);
    let id = client.json()["client_id"].as_str().unwrap().to_string();
    let verifier = "v".repeat(50);
    let challenge = util::b64url(Sha256::digest(&verifier));
    let ask = [
        ("response_type", "code"),
        ("client_id", &id),
        ("redirect_uri", "https://notes.example/cb"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", "s1"),
        ("resource", "https://crabwire.example.com/mcp"),
    ];
    let authorize = format!("/authorize?{}", form(&ask));
    let first = site.get(&authorize, &[]).await;
    assert_eq!(first.status, 303);
    assert!(first.header("location").starts_with("/login?next=%2Fauthorize"));

    let cookie = site.sign_in().await;
    let consent = async || site.get(&authorize, &[("cookie", &cookie)]).await;
    let page = consent().await;
    assert_eq!(page.status, 200);
    assert!(page.text.contains("agent:note-taker") && page.text.contains("notes.example"));
    let decide = async |page: &Answer, decision: &str| {
        let fields = [("req", page.field("req")), ("csrf", page.field("csrf")), ("decision", decision.into())];
        let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
        site.post_form("/authorize", &cookie, &fields).await.header("location").to_string()
    };
    let denied = decide(&page, "deny").await;
    assert_eq!(query(&denied, "error").as_deref(), Some("access_denied"));

    let token = async |fields: &[(&str, &str)]| {
        let fields: Vec<_> = [("client_id", id.as_str())].into_iter().chain(fields.iter().copied()).collect();
        site.post_form("/token", "", &fields).await
    };
    let approve = async || {
        let back = decide(&consent().await, "approve").await;
        assert_eq!((query(&back, "state").as_deref(), query(&back, "iss").as_deref()), (Some("s1"), Some(BASE)));
        query(&back, "code").unwrap()
    };
    let exchange = async |code: &str| {
        let redirect = ("redirect_uri", "https://notes.example/cb");
        token(&[("grant_type", "authorization_code"), ("code", code), redirect, ("code_verifier", &verifier)]).await
    };
    let text = |answer: &Answer, name: &str| answer.json()[name].as_str().unwrap().to_string();

    let code = approve().await;
    let (good, replayed) = (exchange(&code).await, exchange(&code).await);
    assert_eq!((good.status, replayed.status), (200, 400), "a code works once");
    assert_eq!(good.header("cache-control"), "no-store");

    let good = exchange(&approve().await).await;
    let (access, refresh) = (text(&good, "access_token"), text(&good, "refresh_token"));
    let sent = site.tool(&access, "send", json!({"to": "codex", "task": "hello"})).await;
    assert_eq!(sent["delivered"], true);
    let seen = site.tool(CODEX, "inbox", json!({})).await;
    assert_eq!(seen["items"][0]["from"]["agent"], "note-taker");

    let renewed = token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]).await;
    assert_eq!(renewed.status, 200);
    let (access, second) = (text(&renewed, "access_token"), text(&renewed, "refresh_token"));
    site.tool(&access, "inbox", json!({})).await;

    site.tool(OWNER, "agent_rename", json!({"old": "note-taker", "new": "notes"})).await;
    site.tool(&access, "send", json!({"to": "codex", "task": "again"})).await;
    let seen = site.tool(CODEX, "inbox", json!({})).await;
    assert_eq!(seen["items"][0]["from"]["agent"], "notes", "it stays signed in");
    assert!(consent().await.text.contains("agent:notes"), "a client keeps the name it was given");

    // A stolen refresh token used late ends the whole grant.
    site.app
        .store
        .with(|c| Ok(c.execute("UPDATE oauth_tokens SET retired_at=retired_at-60 WHERE retired_at IS NOT NULL", [])?))
        .unwrap();
    let replay = token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)]).await;
    assert_eq!((replay.status, replay.json()["error"].as_str()), (400, Some("invalid_grant")));
    assert_eq!(site.call(&access, "inbox", json!({})).await.unwrap_err().status, 401);
    assert_eq!(token(&[("grant_type", "refresh_token"), ("refresh_token", &second)]).await.status, 400);

    let access = text(&exchange(&approve().await).await, "access_token");
    site.tool(&access, "inbox", json!({})).await;
    assert_eq!(site.post_form("/revoke", "", &[("client_id", &id), ("token", &access)]).await.status, 200);
    let refused = site.call(&access, "inbox", json!({})).await.unwrap_err();
    assert_eq!(refused.status, 401);
    assert!(refused.header("www-authenticate").contains("invalid_token"));
}

#[tokio::test]
async fn agents_pair_by_code_or_by_asking() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let key = site.pair("helper").await;
    assert_eq!(site.tool(&key, "setup_test", json!({})).await["to"], "helper");
    let refused = site.refused(&key, "login_link", json!({})).await;
    assert!(refused["structuredContent"]["approval_link"].is_null(), "a paired key never acts as the owner");

    let ask = json!({"agent": "asker", "client": "tests"}).to_string();
    let asked = site.send("POST", "/connect/register", &[], ask).await.json();
    let bearer = format!("Bearer {}", asked["poll_token"].as_str().unwrap());
    let poll = async || site.get(path(asked["poll_url"].as_str().unwrap()), &[("authorization", &bearer)]).await;
    assert_eq!((poll().await.status, poll().await.json()["status"].as_str()), (202, Some("pending")));
    let cookie = site.sign_in().await;
    let link = path(asked["approve_link"].as_str().unwrap()).to_string();
    let page = site.get(&link, &[("cookie", &cookie)]).await;
    assert!(page.text.contains("agent:asker"));
    let done = site.post_form(&link, &cookie, &[("csrf", &page.field("csrf")), ("token", "approve")]).await;
    assert_eq!(done.status, 200, "{}", done.text);
    let code = poll().await.json()["code"].clone();
    let made = site.send("POST", "/connect", &[], json!({"code": code}).to_string()).await.json();
    let asker = made["key"].as_str().unwrap().to_string();
    site.tool(&asker, "inbox", json!({})).await;

    let mut stream = site.events(&asker, "").await;
    assert_eq!(stream.next().await.unwrap().0, "ready");
    let csrf = site.get("/auth/session", &[("cookie", &cookie)]).await.json()["csrf"].clone();
    let headers = [("cookie", cookie.as_str()), ("origin", BASE), ("x-csrf-token", csrf.as_str().unwrap())];
    let revoke = format!("/api/pairing/keys/{}/revoke", made["key_id"].as_str().unwrap());
    assert_eq!(site.send("POST", &revoke, &headers, String::new()).await.status, 200);
    assert!(stream.next().await.is_none(), "a revoked key hears nothing more");
    assert_eq!(site.call(&asker, "inbox", json!({})).await.unwrap_err().status, 401);
}

#[tokio::test]
async fn an_owner_tool_needs_an_approval() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let create = json!({"slug": "atlas", "name": "Atlas"});
    let refused = site.refused(CLAUDE, "project_create", create.clone()).await;
    let link = refused["structuredContent"]["approval_link"].as_str().unwrap().to_string();
    let link = path(&link);
    assert_eq!(site.get(link, &[]).await.status, 303);

    let cookie = site.sign_in().await;
    let page = site.get(link, &[("cookie", &cookie)]).await;
    assert!(page.text.contains("agent:claude") && page.text.contains("project_create"));
    let csrf = page.field("csrf");
    let forged = site.post_form(link, &cookie, &[("csrf", "x"), ("decision", "once")]).await;
    assert_eq!(forged.status, 403);
    let allowed = site.post_form(link, &cookie, &[("csrf", &csrf), ("decision", "once")]).await;
    assert_eq!(allowed.status, 200, "{}", allowed.text);
    site.refused(CODEX, "project_create", create.clone()).await;
    site.refused(CLAUDE, "agent_rename", json!({"old": "a", "new": "b"})).await;
    site.tool(CLAUDE, "project_create", create).await;
    let second = json!({"slug": "borealis", "name": "Borealis"});
    site.refused(CLAUDE, "project_create", second).await;
    assert_eq!(site.get(link, &[("cookie", &cookie)]).await.status, 410);
}

#[tokio::test]
async fn two_agents_work_together() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    site.tool(OWNER, "project_create", json!({"slug": "atlas", "name": "Atlas"})).await;
    let upload = json!({"name": "plan.md", "data_base64": util::b64("step one")});
    let file = site.tool(CLAUDE, "file_upload", upload).await["file"]["id"].clone();
    site.refused(CODEX, "file_read", json!({"file": file})).await;

    let send = json!({"to": "codex", "project": "atlas", "task": "Carry out the plan", "files": [{"id": file}]});
    let sent = site.tool(CLAUDE, "send", send).await;
    let handle = sent["handle"].clone();
    let got = site.tool(CODEX, "inbox", json!({})).await["items"][0].clone();
    assert_eq!((&got["handle"], &got["project"]), (&handle, &json!("atlas")));
    let read = site.tool(CODEX, "file_read", json!({"file": file, "encoding": "text"})).await;
    assert_eq!(read["text"], "step one", "{read}");

    // The sender waits while the other one works.
    let waiting = site.tool(CLAUDE, "wait", json!({"conversation": handle, "timeout_s": 10}));
    let work = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let answer = json!({"conversation": handle, "text": "Done", "memory": "The plan is carried out.",
            "files": [{"name": "log.txt", "text": "all well"}]});
        site.tool(CODEX, "reply", answer).await
    };
    let (heard, _) = tokio::join!(waiting, work);
    assert_eq!(heard["timed_out"], false);
    let answer = &heard["items"][0];
    assert_eq!((&answer["final"], &answer["from"]["agent"]), (&json!(true), &json!("codex")));
    let shown = answer["text"].as_str().unwrap();
    assert!(shown.starts_with("Done\n\n[") && shown.ends_with(']') && shown.contains("files_list"), "{shown}");
    let log = &answer["files"][0]["id"];
    assert_eq!(site.tool(CLAUDE, "file_read", json!({"file": log, "encoding": "text"})).await["text"], "all well");
    let pack = site.tool(CLAUDE, "context_pack", json!({"project": "atlas"})).await;
    assert!(pack.to_string().contains("The plan is carried out."), "{pack}");
    let trace = site.tool(OWNER, "message_trace", json!({"conversation": handle})).await;
    assert_eq!(trace["delivery"]["mailbox"], "ok");
}

#[tokio::test]
async fn new_items_arrive_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let bearer = format!("Bearer {CODEX}");
    let mut stream = site.events(CODEX, "").await;
    let ready = stream.next().await.unwrap();
    assert_eq!((ready.0.as_str(), &ready.1["agent"]), ("ready", &json!("codex")));

    let headers = [("authorization", bearer.as_str())];
    let poll = site.get("/inbox/poll?timeout=10", &headers);
    let send = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        site.tool(CLAUDE, "send", json!({"to": "codex", "task": "one"})).await
    };
    let (polled, sent) = tokio::join!(poll, send);
    let polled = polled.json();
    assert_eq!((&polled["timed_out"], &polled["items"][0]["handle"]), (&json!(false), &sent["handle"]));
    let (event, item) = stream.next().await.unwrap();
    assert_eq!((event.as_str(), &item["handle"]), ("item", &sent["handle"]));

    // From a cursor nothing is lost, and nothing was marked as read.
    let old = format!("?after={}", polled["cursor"].as_i64().unwrap() - 1);
    let mut late = site.events(CODEX, &old).await;
    late.next().await.unwrap();
    assert_eq!(late.next().await.unwrap().1["handle"], sent["handle"]);
    assert_eq!(site.tool(CODEX, "inbox", json!({})).await["items"].as_array().unwrap().len(), 1);
    assert_eq!(site.get("/inbox/poll?timeout=0&agent=claude", &headers).await.status, 403);
}

#[tokio::test]
async fn a_restart_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    site.app.start().await;
    let key = site.pair("helper").await;
    let cookie = site.sign_in().await;
    let upload = json!({"name": "a.txt", "data_base64": util::b64("kept")});
    let file = site.tool(&key, "file_upload", upload).await["file"]["id"].clone();
    let note = json!({"scope": "agent:helper", "namespace": "notes", "key": "k", "title": "T", "body": "B"});
    site.tool(&key, "memory_write", note).await;
    let sent = site.tool(CLAUDE, "send", json!({"to": "helper", "task": "one"})).await;
    let refused = site.refused(CLAUDE, "project_create", json!({"slug": "atlas", "name": "Atlas"})).await;
    drop(site);

    let site = Site::open(&dir);
    site.app.start().await;
    assert_eq!(site.get("/auth/session", &[("cookie", &cookie)]).await.json()["signed_in"], true);
    let inbox = site.tool(&key, "inbox", json!({})).await;
    assert_eq!(inbox["items"][0]["handle"], sent["handle"]);
    let read = site.tool(&key, "file_read", json!({"file": file, "encoding": "text"})).await;
    assert_eq!(read["text"], "kept");
    let note = json!({"scope": "agent:helper", "namespace": "notes", "key": "k"});
    assert_eq!(site.tool(&key, "memory_read", note).await["title"], "T");
    let link = refused["structuredContent"]["approval_link"].as_str().unwrap();
    assert_eq!(site.get(path(link), &[("cookie", &cookie)]).await.status, 200);
    let answer = json!({"conversation": sent["handle"], "text": "done"});
    site.tool(&key, "reply", answer).await;
    assert_eq!(site.tool(CLAUDE, "result", json!({"conversation": sent["handle"]})).await["final"]["text"], "done");
}

#[tokio::test]
async fn new_names_for_an_agent_and_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let site = Site::open(&dir);
    let key = site.pair("helper").await;
    site.tool(OWNER, "project_create", json!({"slug": "atlas", "name": "Atlas"})).await;
    let send = |to: &str, project: &str| json!({"to": to, "project": project, "task": "work"});
    let sent = site.tool(CLAUDE, "send", send("helper", "atlas")).await;
    let note = json!({"scope": "project:atlas", "namespace": "notes", "key": "k", "title": "T", "body": "B"});
    site.tool(CLAUDE, "memory_write", note).await;
    let mut stream = site.events(&key, "").await;
    stream.next().await.unwrap();

    site.tool(OWNER, "agent_rename", json!({"old": "helper", "new": "aide"})).await;
    assert!(stream.next().await.is_none(), "a stream for the old mailbox ends, so that the client reconnects");
    site.tool(OWNER, "project_update", json!({"slug": "atlas", "new_slug": "globe"})).await;

    let item = site.tool(&key, "inbox", json!({})).await["items"][0].clone();
    assert_eq!((&item["handle"], &item["project"]), (&sent["handle"], &json!("globe")));
    site.tool(&key, "reply", json!({"conversation": sent["handle"], "text": "done"})).await;
    let answer = site.tool(CLAUDE, "result", json!({"conversation": sent["handle"]})).await;
    assert_eq!(answer["final"]["text"], "done");
    let note = site.tool(CLAUDE, "memory_read", json!({"scope": "project:globe", "namespace": "notes", "key": "k"}));
    assert_eq!(note.await["title"], "T");
    site.refused(CLAUDE, "send", send("helper", "globe")).await;
    site.tool(CLAUDE, "send", send("aide", "globe")).await;
}
