//! Fakes shared by the capability tests.

use super::{Ctx, Host, Job, Shared, proc::Env};
use crate::{Error, Result};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

pub type Event = (String, Value);

/// Records events, except for those it is told to refuse.
#[derive(Default)]
pub struct FakeHost {
    pub events: Mutex<Vec<Event>>,
    refusals: AtomicUsize,
    status: AtomicU16,
}

#[async_trait::async_trait]
impl Host for FakeHost {
    async fn emit(&self, _capability: &str, kind: &str, payload: Value) -> Result<Value> {
        if self.refusals.load(Ordering::SeqCst) > 0 {
            self.refusals.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::new(self.status.load(Ordering::SeqCst), "refused", "refused"));
        }
        self.events.lock().unwrap().push((kind.into(), payload));
        Ok(json!({"ok": true}))
    }
}

impl FakeHost {
    /// Refuses the next `times` events.
    pub fn refuse(&self, status: u16, times: usize) {
        self.status.store(status, Ordering::SeqCst);
        self.refusals.store(times, Ordering::SeqCst);
    }
    pub fn of(&self, kind: &str) -> Vec<Value> {
        self.events.lock().unwrap().iter().filter(|e| e.0 == kind).map(|e| e.1.clone()).collect()
    }
    /// Waits until `n` events of `kind` were accepted.
    pub async fn wait(&self, kind: &str, n: usize) -> Vec<Value> {
        for _ in 0..1000 {
            if self.of(kind).len() >= n {
                return self.of(kind);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {n} x {kind}: {:?}", self.events.lock().unwrap());
    }
}

/// Answers every claim with `claim` and records progress.
#[derive(Default)]
pub struct FakeJob {
    pub claim: Value,
    pub claimed: Mutex<Vec<String>>,
    pub frames: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl Job for FakeJob {
    async fn claim(&self, kind: &str) -> Result<Value> {
        self.claimed.lock().unwrap().push(kind.into());
        Ok(self.claim.clone())
    }
    async fn progress(&self, frame: Value) -> Result<()> {
        self.frames.lock().unwrap().push(frame);
        Ok(())
    }
}

/// A home directory with a `bin` in front of `PATH`.
pub struct Bed {
    pub tmp: tempfile::TempDir,
    pub host: Arc<FakeHost>,
    pub shared: Arc<Shared>,
}

impl Bed {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("bin")).unwrap();
        let host = Arc::new(FakeHost::default());
        let shared = Arc::new(Shared::default());
        shared.attach(host.clone());
        Self { tmp, host, shared }
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }
    pub fn env(&self, extra: &[(&str, &str)]) -> Env {
        let home = self.tmp.path().display().to_string();
        let path = format!("{home}/bin:/usr/local/bin:/usr/bin:/bin");
        let base = [("HOME".to_string(), home), ("PATH".to_string(), path)];
        Env::from_pairs(base.into_iter().chain(extra.iter().map(|(k, v)| (k.to_string(), v.to_string()))))
    }
    pub fn ctx(&self, settings: Value) -> Ctx {
        Ctx { dir: self.tmp.path().into(), settings, emit: tokio::sync::mpsc::channel(1).0 }
    }
    /// Installs an executable. A child writes the file: a write handle in this process could be inherited by a
    /// concurrent fork and make the program busy.
    pub fn program(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path("bin").join(name);
        write_program(&path, text);
        path
    }
    pub fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }
}

fn write_program(path: &Path, text: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
}

pub fn prompt(session: &str, agent: &str, text: &str) -> Value {
    json!({"session": session, "text": text, "conversation": "h_1", "agent": agent})
}

/// Polls until `check` holds.
pub async fn until(mut check: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

/// What a fake line server can do with one connection: send now, or keep the sender and send later.
pub type LineOut = tokio::sync::mpsc::UnboundedSender<Value>;

/// A JSON-lines server on a Unix socket; `handle` sees every line.
pub fn serve_lines(path: &Path, handle: impl Fn(Value, &LineOut) + Send + Sync + 'static) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    let handle = Arc::new(handle);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let handle = handle.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                let (out, mut queue) = tokio::sync::mpsc::unbounded_channel::<Value>();
                loop {
                    tokio::select! {
                        line = lines.next_line() => match line {
                            Ok(Some(line)) => handle(serde_json::from_str(&line).unwrap(), &out),
                            _ => return,
                        },
                        Some(value) = queue.recv() => {
                            if value.is_null() || writer.write_all(format!("{value}\n").as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
}

/// Serves one WebSocket; `handle` sees every text message.
pub async fn serve_ws<S>(stream: S, handle: Arc<impl Fn(Value, &LineOut) + Send + Sync + 'static>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
    let (out, mut queue) = tokio::sync::mpsc::unbounded_channel::<Value>();
    loop {
        tokio::select! {
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => handle(serde_json::from_str(&text).unwrap(), &out),
                Some(Ok(_)) => {}
                _ => return,
            },
            Some(value) = queue.recv() => {
                if value.is_null() {
                    return;
                }
                let _ = socket.send(Message::text(value.to_string())).await;
            }
        }
    }
}

/// Serves `app` on a free loopback port.
pub async fn serve_http(app: axum::Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async { axum::serve(listener, app).await });
    port
}
