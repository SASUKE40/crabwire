//! Talking to local programs: JSON lines, JSON-RPC over pipes and WebSockets, server-sent events, local HTTP.

use super::{
    fail,
    proc::{Env, Group, RunError},
    shared::lock,
};
use crate::Result;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf},
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

pub const LINE_LIMIT: usize = 1 << 20;

/// The next line without its end; `None` at the end of input. A longer line than `max` is an error.
pub async fn read_line(reader: &mut (impl AsyncBufRead + Unpin), max: usize) -> std::io::Result<Option<Vec<u8>>> {
    resume_line(reader, &mut vec![], max).await
}

/// Like [`read_line`], keeping an unfinished line in `line` so that a cancelled read can be continued.
pub async fn resume_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok((!line.is_empty()).then(|| std::mem::take(line)));
        }
        let end = chunk.iter().position(|b| *b == b'\n');
        let take = end.unwrap_or(chunk.len());
        if line.len() + take > max {
            return Err(std::io::Error::other("line too long"));
        }
        line.extend_from_slice(&chunk[..take]);
        reader.consume(end.map_or(take, |e| e + 1));
        if end.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(std::mem::take(line)));
        }
    }
}

#[cfg(unix)]
pub type Socket = tokio::net::UnixStream;
#[cfg(not(unix))]
pub type Socket = tokio::io::DuplexStream;

#[cfg(unix)]
pub async fn connect(path: &Path) -> std::io::Result<Socket> {
    Socket::connect(path).await
}
#[cfg(not(unix))]
pub async fn connect(_path: &Path) -> std::io::Result<Socket> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn is_socket(path: &Path) -> bool {
    #[cfg(unix)]
    return std::fs::metadata(path).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()));
    #[cfg(not(unix))]
    return {
        let _ = path;
        false
    };
}

/// JSON lines over a socket.
pub struct Lines {
    reader: BufReader<ReadHalf<Socket>>,
    writer: WriteHalf<Socket>,
    partial: Vec<u8>,
}

impl Lines {
    pub async fn open(path: &Path) -> std::io::Result<Self> {
        let (reader, writer) = tokio::io::split(connect(path).await?);
        Ok(Self { reader: BufReader::new(reader), writer, partial: vec![] })
    }
    pub async fn send(&mut self, value: &Value) -> std::io::Result<()> {
        self.writer.write_all(format!("{value}\n").as_bytes()).await?;
        self.writer.flush().await
    }
    /// The next document; the end of the stream and malformed lines are errors. Safe to cancel.
    pub async fn next(&mut self) -> std::io::Result<Value> {
        let line = resume_line(&mut self.reader, &mut self.partial, LINE_LIMIT).await?;
        let line = line.ok_or(std::io::ErrorKind::UnexpectedEof)?;
        Ok(serde_json::from_slice(&line)?)
    }
    /// One request and its answer within `limit`.
    pub async fn exchange(&mut self, value: &Value, limit: Duration) -> std::io::Result<Value> {
        let both = async {
            self.send(value).await?;
            self.next().await
        };
        tokio::time::timeout(limit, both).await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    Rpc { code: i64, message: String },
    Closed,
    Timeout,
}

/// What to answer when the other side calls a method: `None` ignores it, an error is a JSON-RPC code.
pub type Answer = fn(&str, &Value) -> Option<Result<Value, i64>>;

/// Refuses every method.
pub fn refuse_all(_: &str, _: &Value) -> Option<Result<Value, i64>> {
    Some(Err(-32601))
}
/// Leaves every request unanswered.
pub fn ignore_all(_: &str, _: &Value) -> Option<Result<Value, i64>> {
    None
}

type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Result<Value, CallError>>>>>>;

/// One end of a JSON-RPC conversation. Dropping it ends the conversation and kills the child, if any.
pub struct Peer {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    jsonrpc: bool,
    group: Mutex<Option<Group>>,
    _tasks: JoinSet<()>,
}

/// Notifications from the other side, in order; ends with the connection.
pub type Notes = mpsc::UnboundedReceiver<Value>;

impl Peer {
    /// Starts a program that speaks JSON-RPC 2.0 lines on its standard streams.
    pub fn stdio(
        program: &Path,
        args: &[&str],
        env: &[(String, String)],
        answer: Answer,
    ) -> Result<(Self, Notes), RunError> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut group = Group::spawn(program, &args, env, true, false)?;
        let (Some(mut stdin), Some(stdout)) = (group.child.stdin.take(), group.child.stdout.take()) else {
            return Err(RunError::Start);
        };
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() {
                    return;
                }
            }
        });
        let input = futures::stream::unfold(BufReader::new(stdout), |mut reader| async move {
            let line = read_line(&mut reader, LINE_LIMIT).await.ok()??;
            Some((String::from_utf8_lossy(&line).into_owned(), reader))
        });
        let (mut peer, notes) = Self::over(out, input, true, answer, tasks);
        peer.group = Mutex::new(Some(group));
        Ok((peer, notes))
    }

    /// Speaks over an open WebSocket; messages carry no `jsonrpc` member.
    pub fn websocket<S>(socket: WebSocketStream<S>, heartbeat: Duration, answer: Answer) -> (Self, Notes)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, stream) = socket.split();
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut beat = tokio::time::interval(heartbeat);
            beat.tick().await;
            loop {
                let message = tokio::select! {
                    line = lines.recv() => match line {
                        Some(line) => Message::text(line),
                        None => return,
                    },
                    _ = beat.tick() => Message::Ping(Default::default()),
                };
                if sink.send(message).await.is_err() {
                    return;
                }
            }
        });
        let input = stream
            .take_while(|m| std::future::ready(m.as_ref().is_ok_and(|m| !m.is_close())))
            .filter_map(|m| std::future::ready(m.ok().and_then(|m| m.into_text().ok()).map(|t| t.to_string())));
        Self::over(out, input, false, answer, tasks)
    }

    fn over(
        out: mpsc::UnboundedSender<String>,
        input: impl futures::Stream<Item = String> + Send + 'static,
        jsonrpc: bool,
        answer: Answer,
        mut tasks: JoinSet<()>,
    ) -> (Self, Notes) {
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (notes, receiver) = mpsc::unbounded_channel();
        let (waiting, reply) = (pending.clone(), out.clone());
        tasks.spawn(async move {
            let mut input = std::pin::pin!(input);
            while let Some(text) = input.next().await {
                let Ok(mut message) = serde_json::from_str::<Value>(&text) else { continue };
                let id = message.get("id").cloned().unwrap_or_default();
                if message.get("method").is_none() {
                    let result = match message.get("error") {
                        Some(e) if !e.is_null() => Err(CallError::Rpc {
                            code: e["code"].as_i64().unwrap_or_default(),
                            message: e["message"].as_str().unwrap_or_default().into(),
                        }),
                        _ => Ok(message.get_mut("result").map(Value::take).unwrap_or_default()),
                    };
                    let waiter = id.as_u64().and_then(|id| lock(&waiting).as_mut()?.remove(&id));
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(result);
                    }
                } else if id.is_null() {
                    let _ = notes.send(message);
                } else if let Some(result) = answer(message["method"].as_str().unwrap_or_default(), &message["params"])
                {
                    let mut answer = match result {
                        Ok(result) => json!({"id": id, "result": result}),
                        Err(code) => json!({"id": id, "error": {"code": code, "message": "Not supported."}}),
                    };
                    if jsonrpc {
                        answer["jsonrpc"] = "2.0".into();
                    }
                    let _ = reply.send(answer.to_string());
                }
            }
            *lock(&waiting) = None;
        });
        let peer = Self { out, pending, next: AtomicU64::new(1), jsonrpc, group: Mutex::new(None), _tasks: tasks };
        (peer, receiver)
    }

    fn send(&self, mut message: Value) -> Result<(), CallError> {
        if self.jsonrpc {
            message["jsonrpc"] = "2.0".into();
        }
        self.out.send(message.to_string()).map_err(|_| CallError::Closed)
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.send(json!({"method": method, "params": params}));
    }

    pub async fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Value, CallError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).as_mut().ok_or(CallError::Closed)?.insert(id, tx);
        self.send(json!({"id": id, "method": method, "params": params}))?;
        match tokio::time::timeout(limit, rx).await {
            Ok(result) => result.unwrap_or(Err(CallError::Closed)),
            Err(_) => {
                lock(&self.pending).as_mut().map(|p| p.remove(&id));
                Err(CallError::Timeout)
            }
        }
    }

    pub fn closed(&self) -> bool {
        lock(&self.pending).is_none()
    }

    /// Kills the child, which ends the conversation for every holder.
    pub fn kill(&self) {
        lock(&self.group).take();
    }

    /// The child's exit code, if it exits within `limit`.
    pub async fn exit_code(&self, limit: Duration) -> Option<i32> {
        let mut group = lock(&self.group).take()?;
        tokio::time::timeout(limit, group.child.wait()).await.ok()?.ok()?.code()
    }
}

/// Reads the `data` of server-sent events. Events above `LINE_LIMIT` are skipped, or an error when `strict`.
pub struct Sse {
    pub strict: bool,
    response: reqwest::Response,
    buffer: Vec<u8>,
    data: Vec<u8>,
    skip: bool,
}

impl Sse {
    pub fn new(response: reqwest::Response) -> Self {
        Self { strict: false, response, buffer: vec![], data: vec![], skip: false }
    }

    /// `None` at the end of the stream.
    pub async fn next(&mut self) -> Result<Option<Value>> {
        loop {
            while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let line = line.strip_suffix(b"\n").unwrap_or(&line);
                if let Some(event) = self.line(line.strip_suffix(b"\r").unwrap_or(line)) {
                    return Ok(Some(event));
                }
            }
            if self.buffer.len() + self.data.len() > LINE_LIMIT {
                self.buffer.clear();
                self.skip = true;
            }
            if self.skip && self.strict {
                return Err(fail("The local program sent too much data."));
            }
            match self.response.chunk().await? {
                Some(chunk) => self.buffer.extend_from_slice(&chunk),
                None => return Ok(None),
            }
        }
    }

    fn line(&mut self, line: &[u8]) -> Option<Value> {
        if line.is_empty() {
            let data = std::mem::take(&mut self.data);
            let skip = std::mem::take(&mut self.skip);
            return serde_json::from_slice(&data).ok().filter(|_| !skip);
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(rest.strip_prefix(b" ").unwrap_or(rest));
            if self.data.len() > LINE_LIMIT {
                self.data.clear();
                self.skip = true;
            }
        }
        None
    }
}

/// Builder for clients of programs on this computer: no proxy, no redirects.
pub fn local_http() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("crabwire/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
}

/// A client whose every request goes to the socket at `path`.
#[cfg(unix)]
pub fn socket_http(path: &Path) -> reqwest::ClientBuilder {
    local_http().unix_socket(path)
}
#[cfg(not(unix))]
pub fn socket_http(_path: &Path) -> reqwest::ClientBuilder {
    local_http()
}

/// Reads a body of at most `max` bytes.
pub async fn body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut out = vec![];
    while let Some(chunk) = response.chunk().await? {
        if out.len() + chunk.len() > max {
            return Err(fail("The local program sent too much data."));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Reads a JSON answer; any status but 2xx is an error naming only the number.
pub async fn json_body(program: &str, response: reqwest::Response, max: usize) -> Result<Value> {
    let status = response.status();
    if !status.is_success() {
        return Err(fail(format!("{program} answered with status {}.", status.as_u16())));
    }
    serde_json::from_slice(&body(response, max).await?).map_err(|_| super::shared::unexpected(program))
}

/// An address on this computer: `localhost` or a loopback literal, without credentials, fragment, backslash or
/// white space.
pub fn loopback_url(raw: &str, schemes: &[&str]) -> Option<url::Url> {
    if raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\' || c == '#') {
        return None;
    }
    // The parser rewrites numeric forms such as `127.1`, so the host is taken from the text itself.
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?']).next()?;
    if authority.contains('@') || !schemes.contains(&scheme) {
        return None;
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?.0,
        None => authority.split(':').next()?,
    };
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let url = url::Url::parse(raw).ok()?;
    (loopback && url.port_or_known_default()? != 0).then_some(url)
}

/// Pins `localhost` to the loopback addresses, whatever the resolver says.
pub fn pin_localhost(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 0));
    builder.resolve_to_addrs("localhost", &[v4, v6])
}

/// The socket path in `variable`, or `default`.
pub fn socket_path(env: &Env, variable: &str, default: impl FnOnce() -> std::path::PathBuf) -> std::path::PathBuf {
    env.get(variable).map(Into::into).unwrap_or_else(default)
}

#[cfg(test)]
mod tests {
    use super::super::testing::Bed;
    use super::*;

    #[tokio::test]
    async fn lines_are_bounded() {
        let mut input = BufReader::with_capacity(3, &b"ab\r\nlonger\nend"[..]);
        assert_eq!(read_line(&mut input, 6).await.unwrap(), Some(b"ab".to_vec()));
        assert!(read_line(&mut BufReader::new(&b"longer\n"[..]), 5).await.is_err());
        assert_eq!(read_line(&mut input, 6).await.unwrap(), Some(b"longer".to_vec()));
        assert_eq!(read_line(&mut input, 6).await.unwrap(), Some(b"end".to_vec()));
        assert_eq!(read_line(&mut input, 6).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_stdio_peer_calls_and_is_called() {
        let bed = Bed::new();
        let program = bed.program(
            "peer",
            r#"#!/usr/bin/env python3
import json, sys
def say(m): print(json.dumps(m), flush=True)
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "echo":
        say({"method": "note", "params": {"n": 1}})
        say({"id": "q", "method": "may I", "params": {}})
        refusal = json.loads(sys.stdin.readline())
        say({"id": m["id"], "result": refusal["error"]["code"]})
    elif m.get("method") == "bad":
        say({"id": m["id"], "error": {"code": -5, "message": "no"}})
    elif m.get("method") == "die":
        sys.exit(4)
"#,
        );
        let (peer, mut notes) = Peer::stdio(&program, &[], &bed.env(&[]).child(&[]), refuse_all).unwrap();
        let limit = Duration::from_secs(10);
        assert_eq!(peer.call("echo", json!({}), limit).await, Ok(json!(-32601)));
        assert_eq!(notes.recv().await.unwrap()["params"]["n"], 1);
        assert_eq!(peer.call("bad", json!({}), limit).await, Err(CallError::Rpc { code: -5, message: "no".into() }));
        assert_eq!(peer.call("slow", json!({}), Duration::from_millis(50)).await, Err(CallError::Timeout));
        assert_eq!(peer.call("die", json!({}), limit).await, Err(CallError::Closed));
        assert!(peer.closed() && notes.recv().await.is_none());
        assert_eq!(peer.exit_code(limit).await, Some(4));
    }

    #[test]
    fn loopback_addresses_only() {
        let http = &["http", "https"][..];
        for ok in ["http://localhost:4096", "https://127.0.0.1/x", "http://[::1]:1/", "http://127.0.0.2/"] {
            assert!(loopback_url(ok, http).is_some(), "{ok}");
        }
        for bad in [
            "http://127.1/",
            "http://localhost.example/",
            "http://user@localhost/",
            "http://[::ffff:127.0.0.1]/",
            "http://localhost/#x",
            "http://localhost:0/",
            "ftp://localhost/",
            "http://10.0.0.1/",
            "http://localhost\\@evil/",
            "http://local host/",
        ] {
            assert!(loopback_url(bad, http).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn events_are_parsed_and_large_ones_skipped() {
        let big = "x".repeat(LINE_LIMIT + 10);
        let text = format!(": hi\r\ndata: {{\"a\":\r\ndata: 1}}\r\n\r\ndata: \"{big}\"\n\nevent: x\ndata:2\n\n");
        let app = axum::Router::new().route("/", axum::routing::get(|| async { text }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async { axum::serve(listener, app).await });
        let mut sse = Sse::new(local_http().build().unwrap().get(url).send().await.unwrap());
        assert_eq!(sse.next().await.unwrap(), Some(json!({"a": 1})));
        assert_eq!(sse.next().await.unwrap(), Some(json!(2)));
        assert_eq!(sse.next().await.unwrap(), None);
    }
}
