//! `hooks.sock`: the side of the hook processes and the companion's receiver (sections 10.1, 10.3 and 10.4).

use super::event::{Event, valid_agent, valid_session};
use crate::{
    Error, Result,
    companion::{
        caps::{HookEvent, Shared, Subscription, WakeLine},
        state::{self, uid},
    },
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};

const NAME: &str = "hooks.sock";
const MAX_CONNECTIONS: usize = 64;
const MAX_EVENT: usize = 64 * 1024;
const MAX_MEMORY: usize = 128 * 1024;
const LIMIT: Duration = Duration::from_millis(500);

// Hook process.

/// Connects to a companion of the same user, or gives up quietly. Creates nothing.
async fn connect(dir: &Path) -> Option<UnixStream> {
    let mine = |path: &Path, mode: u32| {
        fs::symlink_metadata(path).ok().filter(|m| m.uid() == uid() && m.mode() & 0o7777 == mode)
    };
    mine(dir, 0o700).filter(|m| m.is_dir())?;
    let socket = dir.join(NAME);
    mine(&socket, 0o600).filter(|m| m.file_type().is_socket())?;
    UnixStream::connect(socket).await.ok()
}

/// Sends one event line. The whole exchange has half a second.
pub async fn send(dir: &Path, event: &Event) -> Option<()> {
    let line = serde_json::to_string(event).ok()? + "\n";
    let sent = async { connect(dir).await?.write_all(line.as_bytes()).await.ok() };
    timeout(LIMIT, sent).await.ok()?
}

/// Subscribes to the wakes of one session. The caller copies what arrives until the end.
pub async fn subscribe(dir: &Path, harness: &str, session: &str) -> Option<UnixStream> {
    let open = async {
        let mut stream = connect(dir).await?;
        let line = json!({"harness": harness, "wakes": session}).to_string() + "\n";
        stream.write_all(line.as_bytes()).await.ok()?;
        Some(stream)
    };
    timeout(LIMIT, open).await.ok()?
}

// Companion.

/// Receives what arrives on the socket.
pub trait Sink: Send + Sync + 'static {
    /// `false` when the queue is full; the sink raises `hook_queue` itself.
    fn event(&self, event: Event) -> bool;
    fn memory(&self, payload: Value) -> bool;
    /// The connection limit was reached.
    fn overloaded(&self);
    /// `None` when the session already has a subscription or there are too many.
    fn subscribe(&self, harness: &str, session: &str) -> Option<Box<dyn Feed>>;
}

/// Lines for one subscriber; dropping it ends the subscription.
#[async_trait::async_trait]
pub trait Feed: Send {
    /// The next line, or `None` when the companion closes the subscription.
    async fn next(&mut self) -> Option<String>;
    /// Confirms that the last line is on the socket.
    fn written(&mut self);
}

/// The `hooks` capability's queue.
pub struct Queue(pub Arc<Shared>);

impl Sink for Queue {
    fn event(&self, event: Event) -> bool {
        let event = HookEvent {
            harness: event.harness,
            session_id: event.session_id,
            hook_event_name: event.hook_event_name,
            dir: event.dir,
            name: event.name,
            notification_type: event.notification_type,
            ade: event.ade,
            pane_id: event.pane_id,
            rex_block: event.rex_block,
            text: (!event.text.is_empty()).then_some(event.text),
            conversation: event.conversation,
        };
        self.0.hook_event(event).is_ok()
    }
    fn memory(&self, payload: Value) -> bool {
        self.0.hook_memory(payload).is_ok()
    }
    fn overloaded(&self) {
        self.0.hook_overflow(true);
    }
    fn subscribe(&self, harness: &str, session: &str) -> Option<Box<dyn Feed>> {
        let lines = self.0.hook_subscribe(harness, session).ok()?;
        Some(Box::new(Wakes { lines, sending: None }))
    }
}

struct Wakes {
    lines: Subscription,
    sending: Option<WakeLine>,
}

#[async_trait::async_trait]
impl Feed for Wakes {
    async fn next(&mut self) -> Option<String> {
        let line = self.lines.lines.recv().await?;
        let text = line.line.clone();
        self.sending = Some(line);
        Some(text)
    }
    fn written(&mut self) {
        if let Some(line) = self.sending.take() {
            line.written();
        }
    }
}

/// The bound socket; removed when dropped.
#[derive(Debug)]
pub struct Receiver {
    listener: UnixListener,
    path: PathBuf,
    /// Lock on the directory: one receiver at a time.
    _lock: File,
    memory_sync: bool,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Receiver {
    /// Replaces a socket that a crashed companion left behind, but never anything else.
    pub fn bind(dir: &Path, memory_sync: bool) -> Result<Self> {
        state::ensure_private_dir(dir)?;
        let lock = File::open(dir)?;
        lock.try_lock().map_err(|_| Error::conflict("another companion already receives local agent hooks"))?;
        let path = dir.join(NAME);
        if let Ok(old) = fs::symlink_metadata(&path) {
            if !old.file_type().is_socket() || old.uid() != uid() {
                return Err(Error::conflict("hooks.sock in the companion directory is not a socket; remove it"));
            }
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let receiver = Self { listener, path, _lock: lock, memory_sync };
        state::set_mode(&receiver.path, 0o600)?;
        Ok(receiver)
    }

    /// Serves until dropped, or until the socket fails.
    pub async fn run(&self, sink: Arc<dyn Sink>) -> Result<()> {
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut open = JoinSet::new();
        loop {
            let (stream, _) = tokio::select! {
                accepted = self.listener.accept() => accepted?,
                Some(_) = open.join_next() => continue,
            };
            if stream.peer_cred().is_ok_and(|peer| peer.uid() != uid()) {
                continue;
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                sink.overloaded();
                continue;
            };
            let (sink, memory_sync) = (sink.clone(), self.memory_sync);
            open.spawn(async move {
                let mut stream = stream;
                let Some(line) = timeout(LIMIT, read_line(&mut stream)).await.ok().flatten() else { return };
                if let Some(feed) = accept(&*sink, &line, memory_sync) {
                    // A subscription may stay for days; it has its own limit.
                    drop(slot);
                    copy(feed, stream).await;
                }
            });
        }
    }
}

/// Up to the first line feed; `None` when it does not come or is too far away.
async fn read_line(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut line = vec![];
    let mut chunk = [0; 8192];
    loop {
        let read = stream.read(&mut chunk).await.ok().filter(|n| *n > 0)?;
        if let Some(end) = chunk[..read].iter().position(|b| *b == b'\n') {
            line.extend_from_slice(&chunk[..end]);
            return (line.len() <= MAX_MEMORY).then_some(line);
        }
        line.extend_from_slice(&chunk[..read]);
        if line.len() > MAX_MEMORY {
            return None;
        }
    }
}

/// Handles one line. Returns a feed when it was a subscription.
fn accept(sink: &dyn Sink, line: &[u8], memory_sync: bool) -> Option<Box<dyn Feed>> {
    let value: Value = serde_json::from_slice(line).ok()?;
    if let Some(session) = value.get("wakes") {
        let (harness, session) = (value["harness"].as_str()?, session.as_str()?);
        return if valid_agent(harness) && valid_session(session) { sink.subscribe(harness, session) } else { None };
    }
    let mut event: Event = serde_json::from_value(value).ok().filter(Event::valid)?;
    match event.memory.take() {
        Some(memory) if memory_sync => {
            sink.memory(memory.payload(&event.dir));
        }
        None if line.len() <= MAX_EVENT => {
            sink.event(event);
        }
        _ => {}
    }
    None
}

/// Writes wakes until either side closes. A line that cannot be written at once ends the subscription.
async fn copy(mut feed: Box<dyn Feed>, mut stream: UnixStream) {
    let mut ignored = [0; 64];
    loop {
        tokio::select! {
            line = feed.next() => {
                let Some(line) = line else { return };
                if !matches!(timeout(LIMIT, stream.write_all((line + "\n").as_bytes())).await, Ok(Ok(()))) {
                    return;
                }
                feed.written();
            }
            read = stream.read(&mut ignored) => {
                if !matches!(read, Ok(1..)) {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::{io::AsyncBufReadExt, sync::mpsc};

    #[derive(Default)]
    struct Log {
        events: Mutex<Vec<Event>>,
        memories: Mutex<Vec<Value>>,
        overloads: AtomicUsize,
        feeds: Mutex<Vec<mpsc::Sender<String>>>,
        written: Arc<AtomicUsize>,
    }

    struct Lines(mpsc::Receiver<String>, Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl Feed for Lines {
        async fn next(&mut self) -> Option<String> {
            self.0.recv().await
        }
        fn written(&mut self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Sink for Log {
        fn event(&self, event: Event) -> bool {
            self.events.lock().unwrap().push(event);
            true
        }
        fn memory(&self, payload: Value) -> bool {
            self.memories.lock().unwrap().push(payload);
            true
        }
        fn overloaded(&self) {
            self.overloads.fetch_add(1, Ordering::SeqCst);
        }
        fn subscribe(&self, _: &str, _: &str) -> Option<Box<dyn Feed>> {
            let (tx, rx) = mpsc::channel(1);
            self.feeds.lock().unwrap().push(tx);
            Some(Box::new(Lines(rx, self.written.clone())))
        }
    }

    async fn until(what: impl Fn() -> bool) {
        for _ in 0..500 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it did not happen");
    }

    fn start() -> (tempfile::TempDir, Arc<Log>, tokio::task::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        let receiver = Receiver::bind(dir.path(), true).unwrap();
        let log = Arc::new(Log::default());
        let sink = log.clone();
        let task = tokio::spawn(async move { receiver.run(sink).await.unwrap() });
        (dir, log, task)
    }

    fn event() -> Event {
        Event { harness: "amp".into(), session_id: "T-1".into(), hook_event_name: "idle".into(), ..Event::default() }
    }

    #[tokio::test]
    async fn events_and_memory_arrive_once_checked() {
        let (dir, log, task) = start();
        assert!(send(dir.path(), &event()).await.is_some());
        assert!(send(dir.path(), &Event { dir: "/etc/x".into(), ..event() }).await.is_some());
        let memory = super::super::memory::Memory {
            path: "p/a.md".into(),
            content: "x".repeat(20_000),
            kind: "auto-memory".into(),
        };
        let with_memory = Event {
            harness: "claude-code".into(),
            session_id: "s".into(),
            hook_event_name: "PostToolUse".into(),
            dir: "app".into(),
            memory: Some(memory),
            ..Event::default()
        };
        assert!(send(dir.path(), &with_memory).await.is_some());
        until(|| log.memories.lock().unwrap().len() == 1 && log.events.lock().unwrap().len() == 1).await;
        assert_eq!(log.events.lock().unwrap()[0], event());
        assert_eq!(log.memories.lock().unwrap()[0]["dir"], "app");
        task.abort();
        let _ = task.await;
        assert!(!dir.path().join(NAME).exists(), "the socket is removed on exit");
        assert!(send(dir.path(), &event()).await.is_none());
    }

    #[tokio::test]
    async fn idle_subscriptions_leave_room_for_events() {
        let (dir, log, _task) = start();
        let mut open = vec![];
        for n in 0..32 {
            open.push(subscribe(dir.path(), "amp", &format!("T-{n}")).await.unwrap());
        }
        until(|| log.feeds.lock().unwrap().len() == 32).await;
        let idle: Vec<_> = futures::future::join_all((0..MAX_CONNECTIONS).map(|_| connect(dir.path()))).await;
        until(|| idle.iter().all(Option::is_some)).await;
        assert_eq!(log.overloads.load(Ordering::SeqCst), 0);
        let _one_more = connect(dir.path()).await;
        until(|| log.overloads.load(Ordering::SeqCst) == 1).await;
        // A silent connection gives its place back after half a second.
        until(|| idle.iter().flatten().all(|s| matches!(s.try_read(&mut [0; 1]), Ok(0)))).await;
        assert!(send(dir.path(), &event()).await.is_some());
        until(|| log.events.lock().unwrap().len() == 1).await;

        let feed = log.feeds.lock().unwrap()[0].clone();
        feed.send("{\"text\":\"hi\"}".into()).await.unwrap();
        let mut lines = tokio::io::BufReader::new(open.remove(0)).lines();
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "{\"text\":\"hi\"}");
        until(|| log.written.load(Ordering::SeqCst) == 1).await;
        drop(lines);
        until(|| feed.is_closed()).await;
    }

    #[tokio::test]
    async fn only_a_stale_socket_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("crabwire");
        let first = Receiver::bind(&dir, true).unwrap();
        assert!(Receiver::bind(&dir, true).is_err(), "one receiver at a time");
        assert_eq!(fs::metadata(dir.join(NAME)).unwrap().mode() & 0o777, 0o600);
        drop(first);
        drop(std::os::unix::net::UnixListener::bind(dir.join(NAME)).unwrap());
        drop(Receiver::bind(&dir, true).unwrap());
        fs::write(dir.join(NAME), "mine").unwrap();
        assert!(Receiver::bind(&dir, true).is_err());
        assert_eq!(fs::read_to_string(dir.join(NAME)).unwrap(), "mine");
        symlink(&dir, root.path().join("link")).unwrap();
        assert!(Receiver::bind(&root.path().join("link"), true).is_err());
    }

    #[tokio::test]
    async fn an_open_socket_is_not_trusted() {
        let (dir, _log, _task) = start();
        state::set_mode(&dir.path().join(NAME), 0o666).unwrap();
        assert!(connect(dir.path()).await.is_none());
        state::set_mode(&dir.path().join(NAME), 0o600).unwrap();
        state::set_mode(dir.path(), 0o750).unwrap();
        assert!(connect(dir.path()).await.is_none());
        state::set_mode(dir.path(), 0o700).unwrap();
        assert!(connect(dir.path()).await.is_some());
    }
}
