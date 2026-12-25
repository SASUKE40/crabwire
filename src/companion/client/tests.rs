//! The companion against a small in-process server.

use super::{
    probe::Enabled,
    runner::{End, Runner},
    *,
};
use crate::companion::caps::{Capability, Ctx, Host, Job};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

const FAST: Pace = Pace(0.01);

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    query: Option<String>,
    key: String,
    body: Value,
    raw: Bytes,
}

/// Answers from a script per path, else like a healthy server. Streams send what the test pushes.
#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Seen>>,
    script: Mutex<HashMap<&'static str, VecDeque<(u16, Value)>>>,
    /// Overrides the answer of a path for good.
    always: Mutex<HashMap<&'static str, (u16, Value)>>,
    stream: Mutex<Option<mpsc::UnboundedSender<Result<String, std::io::Error>>>>,
    streams: AtomicUsize,
    arrived: Notify,
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

impl Fake {
    async fn start() -> (Arc<Self>, String) {
        let fake = Arc::new(Self::default());
        let router = Router::new().fallback(answer).with_state(fake.clone());
        (fake, serve(router).await)
    }

    fn script(&self, path: &'static str, answers: &[(u16, Value)]) {
        self.script.lock().unwrap().insert(path, answers.iter().cloned().collect());
    }
    fn always(&self, path: &'static str, status: u16, body: Value) {
        self.always.lock().unwrap().insert(path, (status, body));
    }
    fn send(&self, frame: &str) {
        let stream = self.stream.lock().unwrap();
        let _ = stream.as_ref().expect("a stream is open").send(Ok(frame.to_string()));
    }
    fn job(&self, id: u32, capability: &str, action: &str, args: Value) {
        let job = json!({"job_id": job_id(id), "capability": capability, "action": action, "args": args});
        self.send(&format!("event: job\ndata: {job}\n\n"));
    }
    fn drop_stream(&self) {
        *self.stream.lock().unwrap() = None;
    }
    fn at(&self, path: &str) -> Vec<Seen> {
        self.seen.lock().unwrap().iter().filter(|s| s.path == path).cloned().collect()
    }
    async fn until(&self, what: impl Fn(&Self) -> bool) {
        let wait = async {
            loop {
                let arrived = self.arrived.notified();
                if what(self) {
                    return;
                }
                let _ = tokio::time::timeout(Duration::from_millis(20), arrived).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the companion did not do it in time");
    }
    async fn connected(&self, count: usize) {
        self.until(|f| f.streams.load(Ordering::SeqCst) >= count && f.stream.lock().unwrap().is_some()).await;
    }
    fn result(&self, id: u32) -> Option<Value> {
        let id = job_id(id);
        self.at("results").into_iter().map(|s| s.body).find(|b| b["job_id"] == id && b.get("ok").is_some())
    }
}

fn job_id(id: u32) -> String {
    format!("cj_{id:032x}")
}

async fn answer(State(fake): State<Arc<Fake>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let raw = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let path = parts.uri.path().trim_start_matches("/companion/").to_string();
    let key = parts.headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let query = parts.uri.query().map(str::to_string);
    let body = serde_json::from_slice(&raw).unwrap_or_default();
    fake.seen.lock().unwrap().push(Seen { path: path.clone(), query, key, body, raw });
    let scripted = fake.script.lock().unwrap().get_mut(path.as_str()).and_then(VecDeque::pop_front);
    let scripted = scripted.or_else(|| fake.always.lock().unwrap().get(path.as_str()).cloned());
    fake.arrived.notify_waiters();
    if let Some((status, body)) = scripted {
        return (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
    }
    match path.as_str() {
        "hello" => Json(json!({"ok": true, "protocol": 1, "min_protocol": 1, "problems": []})).into_response(),
        "events" => {
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(Ok("event: ping\ndata: {}\n\n".to_string())).unwrap();
            *fake.stream.lock().unwrap() = Some(tx);
            fake.streams.fetch_add(1, Ordering::SeqCst);
            let body = Body::from_stream(tokio_stream::wrappers::UnboundedReceiverStream::new(rx));
            ([("content-type", "text/event-stream; charset=utf-8")], body).into_response()
        }
        _ => Json(json!({"ok": true})).into_response(),
    }
}

#[derive(Default)]
struct Toy {
    running: AtomicUsize,
    most: AtomicUsize,
    started: AtomicUsize,
    release: Notify,
    fail_loop: bool,
    health: Mutex<Value>,
    id: Option<&'static str>,
}

#[async_trait::async_trait]
impl Capability for Toy {
    fn name(&self) -> &'static str {
        self.id.unwrap_or("toy")
    }
    async fn manifest(&self, _: &Ctx) -> Option<Value> {
        let actions = ["echo", "slow", "claim", "crash", "secret", "progress"];
        let actions: serde_json::Map<_, _> =
            actions.iter().map(|a| (a.to_string(), json!({"description": "", "schema": {"type": "object"}}))).collect();
        Some(json!({"title": "Toy", "description": "", "actions": actions, "events": []}))
    }
    async fn run(&self, _: Ctx) -> crate::Result<()> {
        if self.fail_loop { Err(Error::upstream("gone")) } else { std::future::pending().await }
    }
    async fn invoke(&self, _: &Ctx, _: &str, _: Value) -> crate::Result<Value> {
        unreachable!("the client passes the job along")
    }
    async fn health(&self, _: &Ctx) -> Value {
        self.health.lock().unwrap().clone()
    }
    async fn invoke_job(&self, _: &Ctx, job: &dyn Job, action: &str, args: Value) -> crate::Result<Value> {
        self.started.fetch_add(1, Ordering::SeqCst);
        match action {
            "slow" => {
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                self.release.notified().await;
                self.running.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({}))
            }
            "claim" => job.claim("herdr-settings").await,
            "progress" => job.progress(json!({"cursor": 1})).await.map(|()| json!({})),
            "crash" => panic!("secret detail"),
            "secret" => Err(Error::internal("secret detail")),
            _ if args["fail"] == true => Err(Error::invalid("Give a name.")),
            _ => Ok(args),
        }
    }
}

struct Rig {
    fake: Arc<Fake>,
    toy: Arc<Toy>,
    emit: mpsc::Sender<Event>,
    host: Arc<dyn Host>,
    dir: tempfile::TempDir,
    pairing: Pairing,
    task: tokio::task::JoinHandle<Option<End>>,
    stop: Arc<Notify>,
}

impl Rig {
    async fn end(self) -> Option<End> {
        tokio::time::timeout(Duration::from_secs(20), self.task).await.expect("the companion did not end").unwrap()
    }
    async fn stop(self) {
        self.stop.notify_one();
        assert_eq!(self.end().await, None);
    }
}

async fn rig(prepare: impl FnOnce(&Fake), toy: Toy) -> Rig {
    let (fake, url) = Fake::start().await;
    prepare(&fake);
    let dir = tempfile::tempdir().unwrap();
    state::ensure_private_dir(dir.path()).unwrap();
    let pairing = state::sample(&url);
    let toy = Arc::new(toy);
    let (emit, events) = mpsc::channel(8);
    let ctx = Ctx { dir: dir.path().into(), settings: json!({}), emit: emit.clone() };
    let manifest = toy.manifest(&ctx).await.unwrap();
    let caps = vec![Enabled::new(toy.clone(), ctx, &manifest).unwrap()];
    let running = Running::start(dir.path(), &pairing.companion_id).unwrap();
    let declaration = json!({"name": "Test", "platform": "linux", "capabilities": []});
    let api = Api::new(&url, Some(&pairing.device_key)).unwrap();
    let runner = Runner::new(api, running, caps, declaration, FAST);
    let host = runner.host();
    let stop = Arc::new(Notify::new());
    let stopped = stop.clone();
    let task = tokio::spawn(async move { runner.run(events, async move { stopped.notified().await }).await });
    Rig { fake, toy, emit, host, dir, pairing, task, stop }
}

#[tokio::test]
async fn jobs_run_once_and_answer() {
    let rig = rig(|f| f.script("claims", &[(200, json!({"approved": true})), (404, json!({}))]), Toy::default()).await;
    let fake = &rig.fake;
    fake.connected(1).await;
    let hello = &fake.at("hello")[0];
    assert_eq!(hello.key, format!("Bearer {}", rig.pairing.device_key));
    assert_eq!((&hello.body["protocol"], &hello.body["health_reports"]), (&json!(1), &json!(true)));

    fake.send("event: job\ndata: {\"job_id\":\"bad\"}\n\nevent: news\ndata: {}\n\n");
    fake.job(1, "toy", "echo", json!({"a": 1}));
    fake.job(1, "toy", "echo", json!({"a": 1}));
    fake.job(2, "toy", "echo", json!({"fail": true}));
    fake.job(3, "toy", "crash", json!({}));
    fake.job(4, "toy", "secret", json!({}));
    fake.job(5, "other", "echo", json!({}));
    fake.job(6, "toy", "missing", json!({}));
    fake.job(7, "toy", "progress", json!({}));
    fake.until(|f| (1..=7).all(|id| f.result(id).is_some())).await;
    fake.job(8, "toy", "claim", json!({}));
    fake.until(|f| f.result(8).is_some()).await;
    fake.job(9, "toy", "claim", json!({}));
    fake.until(|f| f.result(9).is_some()).await;

    assert_eq!(fake.result(1).unwrap(), json!({"job_id": job_id(1), "ok": true, "result": {"a": 1}}));
    assert_eq!(fake.result(2).unwrap(), json!({"job_id": job_id(2), "ok": false, "error": "Give a name."}));
    assert_eq!(fake.result(3).unwrap()["error"], fake.result(4).unwrap()["error"]);
    assert!(!fake.result(3).unwrap().to_string().contains("secret"));
    assert_eq!(fake.result(5).unwrap()["error"], fake.result(6).unwrap()["error"]);
    assert_eq!(fake.result(8).unwrap()["result"], json!({"approved": true}));
    assert_eq!(fake.result(9).unwrap()["ok"], false);
    assert_eq!(fake.at("claims")[0].body, json!({"job_id": job_id(8), "kind": "herdr-settings", "payload": {}}));
    assert!(fake.at("results").iter().any(|s| s.body == json!({"job_id": job_id(7), "progress": {"cursor": 1}})));

    fake.drop_stream();
    fake.connected(2).await;
    let before = rig.toy.started.load(Ordering::SeqCst);
    fake.job(1, "toy", "echo", json!({"a": 1}));
    fake.job(10, "toy", "echo", json!({}));
    fake.until(|f| f.result(10).is_some()).await;
    assert_eq!(rig.toy.started.load(Ordering::SeqCst), before + 1, "a known job id does not run again");
    rig.stop().await;
}

#[tokio::test]
async fn four_jobs_at_once_and_a_dropped_stream_cancels_them() {
    let rig = rig(|_| {}, Toy::default()).await;
    rig.fake.connected(1).await;
    (1..=5).for_each(|id| rig.fake.job(id, "toy", "slow", json!({})));
    rig.fake.until(|_| rig.toy.running.load(Ordering::SeqCst) == 4).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.toy.most.load(Ordering::SeqCst), 4);
    rig.toy.release.notify_one();
    rig.fake.until(|_| rig.toy.started.load(Ordering::SeqCst) == 5).await;
    rig.fake.drop_stream();
    rig.fake.connected(2).await;
    rig.toy.release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.fake.at("results").len(), 1, "cancelled jobs send nothing");
    rig.stop().await;
}

#[tokio::test]
async fn results_are_retried_unchanged_and_survive_a_dropped_stream() {
    let busy = (503, json!({}));
    let prepare = |f: &Fake| f.script("results", &vec![busy.clone(); 4]);
    let rig = rig(prepare, Toy::default()).await;
    let fake = &rig.fake;
    fake.connected(1).await;
    fake.job(1, "toy", "echo", json!({"a": 1}));
    fake.until(|f| !f.at("results").is_empty()).await;
    fake.drop_stream();
    fake.until(|f| f.at("results").len() == 5).await;
    let bodies: Vec<_> = fake.at("results").into_iter().map(|s| s.raw).collect();
    assert!(bodies.iter().all(|b| *b == bodies[0]));

    fake.connected(2).await;
    fake.script("results", &[(404, json!({}))]);
    fake.job(2, "toy", "echo", json!({}));
    fake.until(|f| f.at("results").len() == 6).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.at("results").len(), 6, "an expired job is not retried");
    assert!(fake.at("health").iter().all(|s| s.body["failed"] == false));

    fake.script("results", &vec![busy; 5]);
    fake.script("health", &[(500, json!({}))]);
    fake.job(3, "toy", "echo", json!({}));
    let failed = json!({"problem": "result_post", "failed": true});
    fake.until(|f| f.at("health").iter().filter(|s| s.body == failed).count() == 2).await;
    fake.until(|_| {
        state::runtime(rig.dir.path(), &rig.pairing.companion_id) == ("Connected".into(), vec!["result_post".into()])
    })
    .await;
    fake.job(4, "toy", "echo", json!({}));
    let recovered = json!({"problem": "result_post", "failed": false});
    fake.until(|f| f.at("health").last().is_some_and(|s| s.body == recovered)).await;
    rig.stop().await;
}

#[tokio::test]
async fn a_problem_known_to_the_server_is_cleared_after_a_restart() {
    let problems = json!(["progress_post", "reply_retry", "result_post"]);
    let hello = json!({"ok": true, "protocol": 1, "min_protocol": 1, "problems": problems});
    let rig = rig(|f| f.always("hello", 200, hello), Toy::default()).await;
    rig.fake.connected(1).await;
    // The capabilities are fine now; whether results get through shows only with the next job.
    rig.fake.until(|f| !f.at("health").is_empty()).await;
    rig.fake.job(1, "toy", "echo", json!({}));
    rig.fake.until(|f| f.at("health").len() == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let posts: Vec<_> = rig.fake.at("health").into_iter().map(|s| s.body).collect();
    let solved = |key: &str| json!({"problem": key, "failed": false});
    assert_eq!(posts, [solved("reply_retry"), solved("result_post")]);
    rig.stop().await;
}

#[tokio::test]
async fn failing_loops_are_reported_and_restarted() {
    let rig = rig(|_| {}, Toy { fail_loop: true, ..Toy::default() }).await;
    let failed = json!({"problem": "capability_loop", "failed": true});
    rig.fake.until(|f| f.at("health").iter().any(|s| s.body == failed)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.fake.at("health").len(), 1, "a problem is posted once");
    rig.stop().await;
}

#[tokio::test]
async fn the_server_can_end_the_program() {
    for (path, end) in [
        ("hello", End::Revoked),
        ("events", End::Revoked),
        ("results", End::Revoked),
        ("claims", End::Revoked),
        ("emit", End::Revoked),
        ("health", End::Revoked),
    ] {
        let rig = rig(
            |f| f.always(path, 401, json!({"error": "invalid_token"})),
            Toy { fail_loop: path == "health", ..Toy::default() },
        )
        .await;
        if !["hello", "events"].contains(&path) {
            rig.fake.connected(1).await;
        }
        match path {
            "results" => rig.fake.job(1, "toy", "echo", json!({})),
            "claims" => rig.fake.job(1, "toy", "claim", json!({})),
            "emit" => rig.emit.send(("toy".into(), "toy.other".into(), json!({}))).await.unwrap(),
            _ => {}
        }
        assert_eq!(rig.end().await, Some(end), "{path}");
    }
    let newer = json!({"ok": true, "protocol": 2, "min_protocol": 2});
    for (status, body, end) in
        [(403, json!({}), End::PairAgain), (200, newer.clone(), End::Outdated), (426, newer, End::Outdated)]
    {
        let rig = rig(|f| f.always("hello", status, body), Toy::default()).await;
        assert_eq!(rig.end().await, Some(end));
    }
    let rig = rig(|_| {}, Toy::default()).await;
    rig.fake.connected(1).await;
    rig.fake.send("event: revoked\ndata: {}\n\n");
    assert_eq!(rig.end().await, Some(End::Revoked));
}

#[tokio::test]
async fn a_stream_of_another_type_is_a_failure() {
    let prepare = |f: &Fake| {
        f.script("events", &[(200, json!({})), (500, json!({}))]);
        f.script("hello", &[(500, json!({}))]);
    };
    let rig = rig(prepare, Toy::default()).await;
    rig.fake.connected(1).await;
    assert_eq!((rig.fake.at("hello").len(), rig.fake.at("events").len()), (4, 3));
    rig.stop().await;
}

#[tokio::test]
async fn events_and_health_of_capabilities() {
    let rig = rig(|f| f.script("emit", &[(409, json!({})), (200, json!({"accepted": ["a"]}))]), Toy::default()).await;
    let fake = &rig.fake;
    fake.connected(1).await;
    let session = json!({"harness": "toy", "session": "s", "state": "idle"});
    assert!(rig.host.emit("toy", "toy.session", session.clone()).await.is_err());
    assert_eq!(rig.host.emit("toy", "toy.session", session.clone()).await.unwrap(), json!({"accepted": ["a"]}));
    rig.emit.send(("toy".into(), "memory.sync".into(), json!({"items": []}))).await.unwrap();
    fake.until(|f| f.at("emit").len() == 3).await;
    let posts = fake.at("emit");
    assert_eq!(posts[1].body, json!({"capability": "toy", "kind": "toy.session", "payload": session}));
    assert_eq!((posts[1].query.as_deref(), posts[2].query.as_deref()), (None, Some("kind=memory.sync")));

    let codes = json!({"code": "hook_queue", "message": "", "codes": ["hook_queue", "reply_retry", "internal"]});
    *rig.toy.health.lock().unwrap() = codes;
    fake.until(|f| f.at("health").len() == 2).await;
    *rig.toy.health.lock().unwrap() = json!({"code": "hook_queue", "message": ""});
    fake.until(|f| f.at("health").len() == 3).await;
    let posts: Vec<_> = fake.at("health").into_iter().map(|s| s.body).collect();
    assert_eq!(posts[0], json!({"problem": "hook_queue", "failed": true}));
    assert_eq!(posts[2], json!({"problem": "reply_retry", "failed": false}));
    rig.stop().await;
}

#[tokio::test]
async fn a_problem_that_ends_while_disconnected_is_cleared() {
    let rig = rig(|_| {}, Toy::default()).await;
    let fake = &rig.fake;
    let posted = |f: &Fake, key: &str, failed: bool| {
        f.at("health").iter().any(|s| s.body == json!({"problem": key, "failed": failed}))
    };
    let codes = ["reply_retry", "capability_loop"];
    *rig.toy.health.lock().unwrap() = json!({"codes": codes});
    fake.until(|f| codes.iter().all(|k| posted(f, k, true))).await;
    let hello = json!({"ok": true, "protocol": 1, "min_protocol": 1, "problems": codes});
    fake.script("hello", &[(503, json!({})), (200, hello)]);
    fake.drop_stream();
    fake.until(|f| f.at("hello").len() == 2).await;
    *rig.toy.health.lock().unwrap() = Value::Null;
    fake.until(|f| codes.iter().all(|k| posted(f, k, false))).await;
    rig.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn local_hooks_reach_the_companion_while_it_runs() {
    use std::os::unix::net::UnixStream;
    let rig = rig(|_| {}, Toy { id: Some("hooks"), ..Toy::default() }).await;
    let socket = rig.dir.path().join("hooks.sock");
    rig.fake.connected(1).await;
    rig.fake.until(|_| UnixStream::connect(&socket).is_ok()).await;
    rig.fake.drop_stream();
    rig.fake.connected(2).await;
    assert!(UnixStream::connect(&socket).is_ok(), "a reconnect does not close the socket");
    let dir = rig.dir.path().to_path_buf();
    rig.stop.notify_one();
    assert_eq!(rig.task.await.unwrap(), None);
    assert!(!dir.join("hooks.sock").exists());
}

fn connect_args(args: &[&str]) -> ConnectArgs {
    let args = ["companion", "connect"].iter().chain(args);
    match Cli::try_parse_from(args).unwrap().action {
        Action::Connect(args) => args,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn pairing_checks_everything_before_it_sends() {
    let (fake, url) = Fake::start().await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("crabwire");
    let code = ["--code", "ABCDE-FGHJK", "--no-run"];
    for bad in [
        vec!["http://crabwire.example.com"],
        vec![&url, "--name", " "],
        vec![&url, "--name", "a\nb"],
        vec![&url, "--cap", "mcp"],
        vec![&url, "--mcp", "a=b"],
        vec![&url, "--cap", "mcp", "--mcp", "secret spec"],
        vec![&url, "--code", " "],
    ] {
        let args: Vec<&str> = if bad.contains(&"--code") { bad.clone() } else { [&bad[..], &code].concat() };
        let error = connect(&dir, connect_args(&args)).await.unwrap_err();
        assert!(!error.message.contains("secret") && error.status != 400, "{bad:?}");
    }
    assert!(fake.seen.lock().unwrap().is_empty() && !dir.exists());

    let pair = |body: Value| fake.script("pair", &[(200, body)]);
    pair(json!({"companion_id": "cmp_1", "device_key": "cwd_short"}));
    let error = connect(&dir, connect_args(&[&[url.as_str()], &code[..]].concat())).await.unwrap_err();
    assert!(!error.message.contains("cwd_") && !dir.exists());

    let sample = state::sample(&url);
    pair(json!({"companion_id": sample.companion_id, "device_key": sample.device_key}));
    let args = [&[url.as_str(), "--name", " Laptop "], &code[..]].concat();
    assert_eq!(connect(&dir, connect_args(&args)).await.unwrap(), 0);
    let sent = fake.at("pair").pop().unwrap();
    assert_eq!((sent.key.as_str(), &sent.body["code"], &sent.body["name"]), ("", &json!(code[1]), &json!("Laptop")));
    assert_eq!(state::load(&dir).unwrap().unwrap().name.as_deref(), Some("Laptop"));

    // Only the server's own words end an existing pairing.
    for (status, body) in [(401, json!({"error": "other"})), (500, json!({})), (405, json!({}))] {
        fake.script("hello", &[(status, body)]);
        assert!(connect(&dir, connect_args(&args)).await.is_err());
        assert!(state::load(&dir).unwrap().is_some());
    }
    fake.script("hello", &[(401, json!({"error": "invalid_token"}))]);
    pair(json!({"companion_id": sample.companion_id, "device_key": sample.device_key}));
    assert_eq!(connect(&dir, connect_args(&args)).await.unwrap(), 0);

    fake.script("revoke", &[(500, json!({}))]);
    assert!(disconnect(&dir).await.is_err() && state::load(&dir).unwrap().is_some());
    fake.script("revoke", &[(401, json!({}))]);
    assert_eq!(disconnect(&dir).await.unwrap(), 0);
    assert!(state::load(&dir).unwrap().is_none());
    assert_eq!(disconnect(&dir).await.unwrap(), 0);
}

#[tokio::test]
async fn a_revoked_computer_pairs_again_with_the_real_server() {
    use crate::{app::App, companion_server as server, config::test_config, types::Caller};
    let app = App::for_tests(test_config(json!({})));
    let url = serve(server::routes().with_state(app.clone())).await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("crabwire");
    let owner = Caller::system("test");
    let pair = || async {
        let code = server::call(&app, &owner, "companion_code", json!({})).await.unwrap().structured["code"]
            .as_str()
            .unwrap()
            .to_string();
        connect(&dir, connect_args(&[&url, "--code", &code, "--no-run"])).await
    };
    assert_eq!(pair().await.unwrap(), 0);
    let first = state::load(&dir).unwrap().unwrap().companion_id;
    assert_eq!(pair().await.unwrap_err().message, state::already_paired().message);
    server::revoke(&app, &owner, &first).unwrap();
    assert_eq!(pair().await.unwrap(), 0);
    assert_ne!(state::load(&dir).unwrap().unwrap().companion_id, first);
}

#[tokio::test]
async fn exit_codes_when_the_server_refuses() {
    let (fake, url) = Fake::start().await;
    let dir = tempfile::tempdir().unwrap();
    let pairing = state::sample(&url);
    state::save(dir.path(), &pairing).unwrap();
    fake.always("hello", 403, json!({}));
    assert_eq!(start(dir.path(), pairing.clone(), false).await.unwrap(), 1);
    assert_eq!(background(dir.path()).await.unwrap(), 0);
    assert!(state::load(dir.path()).unwrap().is_some());
    fake.always("hello", 401, json!({"error": "invalid_token"}));
    assert_eq!(start(dir.path(), pairing, false).await.unwrap(), 0);
    assert!(state::load(dir.path()).unwrap().is_none());
    assert_eq!(background(dir.path()).await.unwrap(), 0, "an unpaired service ends quietly");
}
