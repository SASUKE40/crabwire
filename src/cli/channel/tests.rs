//! The channel against a small in-process server.

use super::*;
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use std::{collections::VecDeque, path::Path, sync::Mutex as StdMutex};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf, split};

const FAST: Pace = Pace(0.005);
const HASH_OF: fn(&str) -> String = |url| cursor::mailbox_hash(url, "claude-code");

#[derive(Default)]
struct Fake {
    /// Method and path with query, `Authorization`, body.
    seen: StdMutex<Vec<(String, String, Value)>>,
    /// Bodies of the next streams; without one the stream stays silent.
    streams: StdMutex<VecDeque<String>>,
    /// Answers for other paths, in order.
    answers: StdMutex<VecDeque<(u16, Value)>>,
    redirect: StdMutex<Option<String>>,
}

impl Fake {
    async fn start() -> (Arc<Self>, String) {
        let fake = Arc::new(Self::default());
        let router = Router::new().fallback(handle).with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (fake, url)
    }
    fn stream(&self, frames: &str) {
        self.streams.lock().unwrap().push_back(frames.into());
    }
    fn answer(&self, status: u16, body: Value) {
        self.answers.lock().unwrap().push_back((status, body));
    }
    fn paths(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|s| s.0.clone()).collect()
    }
    async fn until(&self, what: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            if what(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("it did not happen: {:?}", self.paths());
    }
}

async fn handle(State(fake): State<Arc<Fake>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let key = parts.headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let path = format!("{} {}", parts.method, parts.uri);
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    fake.seen.lock().unwrap().push((path.clone(), key, body.clone()));
    if let Some(to) = &*fake.redirect.lock().unwrap() {
        return Redirect::temporary(to).into_response();
    }
    if parts.uri.path() == "/inbox/events" {
        let first = fake.streams.lock().unwrap().pop_front().unwrap_or_default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<String, std::io::Error>>();
        let ends = first.ends_with("END");
        tx.send(Ok(first.trim_end_matches("END").to_string())).unwrap();
        if !ends {
            tokio::spawn(async move { tx.closed().await });
        }
        let body = Body::from_stream(tokio_stream::wrappers::UnboundedReceiverStream::new(rx));
        return ([("content-type", "text/event-stream")], body).into_response();
    }
    if parts.uri.path() == "/mcp" && body["method"] == "initialize" {
        let answer = json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18"}});
        return ([("mcp-session-id", "s1")], Json(answer)).into_response();
    }
    if body["method"] == "notifications/initialized" || parts.method == "DELETE" {
        return StatusCode::ACCEPTED.into_response();
    }
    let (status, body) = fake.answers.lock().unwrap().pop_front().unwrap_or((500, Value::Null));
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

struct Client {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    input: WriteHalf<DuplexStream>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Client {
    fn start(url: &str, state: &Path, paired: bool) -> Self {
        let settings = Settings {
            url: url.into(),
            key: "crabwire_secret".into(),
            agent: paired.then(|| "claude-code".into()),
            paired,
            state: state.into(),
        };
        let (ours, theirs) = tokio::io::duplex(1024 * 1024);
        let (read, write) = split(theirs);
        let task = tokio::spawn(serve(settings, BufReader::new(read), write, FAST));
        let (read, input) = split(ours);
        Self { lines: BufReader::new(read).lines(), input, task }
    }
    async fn send(&mut self, message: Value) {
        self.input.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }
    async fn next(&mut self) -> Value {
        let line =
            tokio::time::timeout(Duration::from_secs(10), self.lines.next_line()).await.expect("a message in time");
        serde_json::from_str(&line.unwrap().unwrap()).unwrap()
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": 9, "method": method, "params": params})).await;
        self.next().await
    }
    async fn initialized(&mut self) {
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    }
    async fn reply(&mut self, handle: &str, text: &str) -> (bool, String) {
        let arguments = json!({"handle": handle, "text": text});
        let result = self.call("tools/call", json!({"name": "reply", "arguments": arguments})).await["result"].take();
        (result["isError"] == false, result["content"][0]["text"].as_str().unwrap().to_string())
    }
}

fn ready(cursor: &str) -> String {
    format!("retry: 3000\nevent: ready\ndata: {{\"cursor\":{cursor},\"agent\":\"claude-code\"}}\n\n")
}

fn item(cursor: i64, handle: &str) -> String {
    let item =
        json!({"cursor": cursor, "handle": handle, "owner": "claude-code", "kind": "message", "text": "h\u{e9}llo"});
    format!("id: {cursor}\nevent: item\ndata: {item}\n\n")
}

#[tokio::test]
async fn follows_the_mailbox_from_the_head_and_resumes() {
    let (fake, url) = Fake::start().await;
    let state = tempfile::tempdir().unwrap();
    let mut client = Client::start(&url, state.path(), false);
    let hello = client.call("initialize", json!({"protocolVersion": "2025-06-18"})).await["result"].take();
    assert_eq!(hello["serverInfo"]["name"], "crabwire");
    assert_eq!(hello["capabilities"], json!({"experimental": {"claude/channel": {}}, "tools": {}}));
    assert_eq!(client.call("tools/list", json!({})).await["result"], json!({"tools": []}));
    assert_eq!(client.call("nope", json!({})).await["error"]["code"], -32601);
    assert!(fake.paths().is_empty(), "nothing starts before the client is ready");

    fake.stream(&ready("9007199254740992"));
    let big = 9_007_199_254_740_993;
    fake.stream(&(ready("9007199254740992") + &item(big, "h_1") + &item(big, "h_1") + &item(big + 1, "h_2") + "END"));
    client.initialized().await;
    let first = client.next().await;
    assert_eq!(first["method"], "notifications/claude/channel");
    assert_eq!(first["params"]["content"], "h\u{e9}llo", "no hint without a pairing");
    assert_eq!(first["params"]["meta"]["event_id"], format!("{}:{big}", HASH_OF(&url)));
    assert_eq!(client.next().await["params"]["meta"]["handle"], "h_2", "the repeated item is skipped");
    fake.until(|f| f.paths().len() == 3).await;
    let paths = fake.paths();
    assert_eq!(paths[0], "GET /inbox/events");
    assert_eq!(paths[1], "GET /inbox/events?agent=claude-code&after=9007199254740992");
    assert_eq!(paths[2], format!("GET /inbox/events?agent=claude-code&after={}", big + 1));
    assert_eq!(fake.seen.lock().unwrap()[0].1, "Bearer crabwire_secret");

    drop(client.input);
    drop(client.lines);
    client.task.await.unwrap().unwrap();
    let mut again = Client::start(&url, state.path(), true);
    again.initialized().await;
    fake.until(|f| f.paths().len() == 4).await;
    assert_eq!(fake.paths()[3], format!("GET /inbox/events?agent=claude-code&after={}&channel=claude-code", big + 1));
}

#[tokio::test]
async fn bad_streams_are_dropped_and_tried_again() {
    let (fake, url) = Fake::start().await;
    let state = tempfile::tempdir().unwrap();
    let unread = "event: ready\ndata: {\"cursor\":\"10\",\"unread_cursor\":7,\"agent\":\"claude-code\"}\n\n";
    fake.stream("event: item\ndata: {}\n\n");
    fake.stream(&ready("10").replace("claude-code", "codex"));
    fake.stream(unread);
    fake.stream(&(ready("7") + &item(8, "h_1").replace("claude-code", "codex")));
    fake.stream(&(ready("7") + &item(8, "h_1").replace("id: 8", "id: 08")));
    fake.stream(&(ready("7") + ": quiet\n\nevent: heartbeat\ndata: {}\n\n" + &item(8, "h_1")));
    let mut client = Client::start(&url, state.path(), true);
    client.initialized().await;
    assert_eq!(client.next().await["params"]["meta"]["cursor"], "8");
    let paths = fake.paths();
    assert_eq!(paths.len(), 6);
    assert!(
        paths[..3].iter().all(|p| !p.contains("after=")) && paths[3..].iter().all(|p| p.contains("after=7")),
        "{paths:?}"
    );
}

#[tokio::test]
async fn an_unwritable_state_directory_still_delivers() {
    let (fake, url) = Fake::start().await;
    let state = tempfile::tempdir().unwrap();
    let file = state.path().join("file");
    std::fs::write(&file, "x").unwrap();
    fake.stream(&ready("1"));
    fake.stream(&(ready("1") + &item(2, "h_1") + &item(3, "h_2")));
    let mut client = Client::start(&url, &file.join("sub"), true);
    client.initialized().await;
    client.next().await;
    assert_eq!(client.next().await["params"]["meta"]["cursor"], "3");
}

#[tokio::test]
async fn redirects_never_get_the_key() {
    let (other, other_url) = Fake::start().await;
    let (fake, url) = Fake::start().await;
    *fake.redirect.lock().unwrap() = Some(format!("{other_url}/inbox/events"));
    let state = tempfile::tempdir().unwrap();
    let mut client = Client::start(&url, state.path(), true);
    client.initialized().await;
    fake.until(|f| f.paths().len() >= 2).await;
    assert!(pairing::run(&url, None, state.path(), FAST).await.is_err());
    assert!(other.paths().is_empty());
}

#[tokio::test]
async fn replies_go_through_the_server_once() {
    let (fake, url) = Fake::start().await;
    let state = tempfile::tempdir().unwrap();
    fake.stream(&ready("1"));
    let late = item(4, "h_late").replace("\"kind\"", "\"in_reply_to\":\"h_0\",\"kind\"");
    fake.stream(&(ready("1") + &item(2, "h_1") + &late));
    let mut client = Client::start(&url, state.path(), true);
    let tools = client.call("tools/list", json!({})).await["result"]["tools"].take();
    assert_eq!(tools[0]["name"], "reply");
    client.initialized().await;
    assert!(client.next().await["params"]["content"].as_str().unwrap().contains("h_1"));
    assert!(!client.next().await["params"]["content"].as_str().unwrap().contains("h_late"));

    for (handle, text) in [("h_other", "x"), ("h_late", "x"), ("h_1", " \n"), ("h_1", &"x".repeat(20_001))] {
        let (ok, message) = client.reply(handle, text).await;
        assert!(!ok && message.starts_with("Invalid arguments"), "{message}");
    }
    let error = json!({"content": [{"type": "text", "text": "closed for crabwire_secret"}], "isError": true});
    fake.answer(200, json!({"jsonrpc": "2.0", "id": 2, "result": error}));
    assert_eq!(client.reply("h_1", "x").await, (false, "crabwire refused the reply. closed for [redacted]".into()));
    fake.answer(502, json!({}));
    assert!(client.reply("h_1", "x").await.1.contains("did not confirm"));
    fake.answer(200, json!({"jsonrpc": "2.0", "id": 2, "result": {"content": []}}));
    assert_eq!(client.reply("h_1", &"x".repeat(20_000)).await, (true, "Reply sent to crabwire.".into()));
    assert!(!client.reply("h_1", "again").await.0);
    let seen = fake.seen.lock().unwrap();
    let calls: Vec<_> = seen.iter().filter(|s| s.2["method"] == "tools/call").collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].2["params"]["arguments"], json!({"conversation": "h_1", "text": "x", "final": true}));
    assert_eq!(seen.iter().filter(|s| s.0.starts_with("DELETE")).count(), 3);
}

#[tokio::test]
async fn pairing_waits_for_the_owner() {
    let (fake, url) = Fake::start().await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("channel");
    let request = |poll: &str| json!({"poll_url": poll, "poll_token": "poll-secret", "approve_link": "https://crabwire/claim/X", "expires_in_s": 1800});
    let poll = format!("{url}/connect/register/0AF9");
    for bad in ["https://evil.example/connect/register/0AF9", &format!("{poll}/../x"), &format!("{poll}?x")] {
        fake.answer(200, request(bad));
        assert!(pairing::run(&url, None, &dir, FAST).await.is_err());
    }
    assert_eq!(fake.paths().len(), 3, "the poll token was sent nowhere");
    for stop in [410, 404] {
        fake.answer(200, request(&poll));
        fake.answer(202, json!({"status": "pending"}));
        fake.answer(stop, json!({}));
        assert!(pairing::run(&url, None, &dir, FAST).await.is_err());
    }
    for (agent, ok) in [("codex", false), ("claude-code", true)] {
        fake.answer(200, request(&poll));
        fake.answer(200, json!({"status": "approved", "code": "ABCDE-FGHJK"}));
        fake.answer(200, json!({"agent": agent, "key": "crabwire_new"}));
        assert_eq!(pairing::run(&url, Some("atlas".into()), &dir, FAST).await.is_ok(), ok);
    }
    let seen = fake.seen.lock().unwrap();
    let last = &seen[seen.len() - 3..];
    assert_eq!(
        last[0].2,
        json!({"agent": "claude-code", "client": "crabwire Claude Code channel", "project": "atlas"})
    );
    assert_eq!((last[1].1.as_str(), &last[2].2), ("Bearer poll-secret", &json!({"code": "ABCDE-FGHJK"})));
    let settings = Settings::load(&|_| None, &dir).unwrap();
    assert_eq!((settings.url, settings.key), (url, "crabwire_new".into()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(dir.join("pairing.json")).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }
}
