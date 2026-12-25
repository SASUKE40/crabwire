//! The wire protocol over HTTP, with a scripted device on the other side.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{messaging, visibility},
    util,
};
use axum::{
    body::{Body, BodyDataStream, to_bytes},
    http::{Request, Response, header},
};
use futures::StreamExt;
use std::time::Duration;
use tower::ServiceExt;

fn app() -> SharedApp {
    App::for_tests(test_config(json!({})))
}

fn cap(id: &str, actions: &[&str]) -> Value {
    json!({"id": id, "version": "1", "title": format!("The {id}"), "actions": actions})
}

async fn send(app: &SharedApp, method: &str, path: &str, key: Option<&str>, body: impl Into<Body>) -> Response<Body> {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(key) = key {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let req = req.body(body.into()).unwrap();
    routes().with_state(app.clone()).oneshot(req).await.unwrap()
}

async fn read(r: Response<Body>) -> (u16, Value) {
    let status = r.status().as_u16();
    let bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

struct Peer {
    app: SharedApp,
    id: String,
    key: String,
    stream: Option<BodyDataStream>,
}

impl Peer {
    async fn pair(app: &SharedApp, caps: Value) -> Self {
        let code = pairing::mint(app, &Caller::system("test")).unwrap()["code"].clone();
        let body =
            json!({"code": code, "name": "Laptop", "platform": "linux", "version": "1.0.0", "capabilities": caps});
        let (status, out) = read(send(app, "POST", "/companion/pair", None, body.to_string()).await).await;
        assert_eq!(status, 200, "{out}");
        let text = |k: &str| out[k].as_str().unwrap().to_string();
        Self { app: app.clone(), id: text("companion_id"), key: text("device_key"), stream: None }
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        read(send(&self.app, "POST", &format!("/companion/{path}"), Some(&self.key), body.to_string()).await).await
    }

    async fn hello(&self, caps: Value) -> (u16, Value) {
        self.post("hello", json!({"name": "Laptop", "platform": "linux", "capabilities": caps, "protocol": 1})).await
    }

    async fn open(&mut self) {
        let r = send(&self.app, "GET", "/companion/events", Some(&self.key), Body::empty()).await;
        assert_eq!(r.headers()[header::CONTENT_TYPE], "text/event-stream");
        assert_eq!(r.headers()["x-accel-buffering"], "no");
        self.stream = Some(r.into_body().into_data_stream());
        assert_eq!(self.frame().await.unwrap(), ("ping".to_string(), json!({})));
    }

    async fn frame(&mut self) -> Option<(String, Value)> {
        let next = tokio::time::timeout(Duration::from_secs(5), self.stream.as_mut().unwrap().next()).await.unwrap()?;
        let text = String::from_utf8(next.unwrap().to_vec()).unwrap();
        let (event, data) = text.strip_prefix("event: ").unwrap().split_once("\ndata: ").unwrap();
        Some((event.into(), serde_json::from_str(data.strip_suffix("\n\n").unwrap()).unwrap()))
    }

    async fn job(&mut self) -> Value {
        let (event, job) = self.frame().await.unwrap();
        assert_eq!(event, "job");
        job
    }

    fn invoke(&self, capability: &str, action: &str) -> tokio::task::JoinHandle<Result<Value>> {
        let args = json!({"companion": self.id, "capability": capability, "action": action, "timeout_s": 5});
        let app = self.app.clone();
        tokio::spawn(async move {
            let out = call(&app, &Caller::system("test"), "companion_invoke", args).await?;
            Ok(out.structured)
        })
    }

    async fn report(&self, capability: &str, session: Value) -> (u16, Value) {
        self.post(
            "emit",
            json!({"capability": capability, "kind": format!("{capability}.session"), "payload": session}),
        )
        .await
    }

    async fn answer(&self, capability: &str, session: &str, handle: &str, text: &str) -> u16 {
        let payload = json!({"session": session, "conversation": handle, "agent": "codex", "text": text});
        let kind = format!("{capability}.reply");
        self.post("emit", json!({"capability": capability, "kind": kind, "payload": payload})).await.0
    }
}

async fn tool(app: &SharedApp, name: &str, args: Value) -> Result<Value> {
    Ok(call(app, &Caller::system("test"), name, args).await?.structured)
}

#[tokio::test]
async fn failed_pairings_lock_an_address_out() {
    let app = app();
    for i in 0..10 {
        let body = if i % 2 == 0 { "[]" } else { r#"{"code":"AAAAA-AAAAA"}"# };
        let (status, _) = read(send(&app, "POST", "/companion/pair", None, body).await).await;
        assert_eq!(status, if i % 2 == 0 { 400 } else { 401 });
    }
    let r = send(&app, "POST", "/companion/pair", None, "{}").await;
    assert!(r.headers()[header::RETRY_AFTER].to_str().unwrap().parse::<u64>().unwrap() >= 1);
    assert_eq!(read(r).await, (429, json!({"error": "Too many failed pairing attempts."})));
}

#[tokio::test]
async fn wrong_keys_never_block_valid_ones() {
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    assert_eq!(device.hello(json!([])).await.0, 200);
    for key in [None, Some("claude-key-0123456789-0123456789")].iter().cycle().take(20) {
        let (status, body) = read(send(&app, "POST", "/companion/hello", *key, "{}").await).await;
        assert_eq!((status, &body["error"]), (401, &json!("invalid_token")));
    }
    let (status, body) = read(send(&app, "POST", "/companion/hello", Some("cwd_x"), "{}").await).await;
    assert_eq!((status, &body["error"]), (429, &json!("slow_down")));
    assert_eq!(device.hello(json!([])).await.0, 200);
}

#[tokio::test]
async fn a_device_can_ask_whether_its_key_is_valid() {
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    let ask = || async { read(send(&app, "GET", "/companion/hello", Some(&device.key), Body::empty()).await).await };
    assert_eq!(ask().await, (200, json!({"ok": true})));
    assert_eq!(device.post("revoke", json!({})).await.0, 200);
    let (status, body) = ask().await;
    assert_eq!((status, &body["error"]), (401, &json!("invalid_token")));
}

#[tokio::test]
async fn hello_checks_the_protocol() {
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    let hello = |extra: Value| {
        let mut body = json!({"name": "L", "platform": "linux", "capabilities": []});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        device.post("hello", body)
    };
    assert_eq!(hello(json!({})).await, (200, json!({"ok": true, "protocol": 1, "min_protocol": 1})));
    assert_eq!(hello(json!({"protocol": 2, "health_reports": 1})).await.1.get("problems"), None);
    assert_eq!(hello(json!({"health_reports": true})).await.1["problems"], json!([]));
    for bad in [json!(true), json!(1.0), json!("1"), json!(null)] {
        assert_eq!(hello(json!({"protocol": bad})).await.0, 400, "{bad}");
    }
    let (status, body) = hello(json!({"protocol": 0})).await;
    assert_eq!((status, &body["protocol"], &body["min_protocol"]), (426, &json!(1), &json!(1)));
}

#[tokio::test]
async fn new_capabilities_wait_for_the_owner() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("notify", &["show"])])).await;
    device.open().await;
    let both = json!([cap("notify", &["show"]), cap("codex", &["list"])]);
    assert_eq!(device.hello(both.clone()).await.0, 200);
    assert_eq!(device.invoke("codex", "list").await.unwrap().unwrap_err().message, "Companion action unavailable.");
    let session = json!({"harness": "codex", "session": "a", "state": "idle"});
    assert_eq!(
        device.report("codex", session.clone()).await,
        (403, json!({"error": "Companion capability unavailable."}))
    );

    let listed = tool(&app, "companion_list", json!({})).await.unwrap();
    let row = &listed["companions"][0];
    assert_eq!((&row["capabilities_changed"], &row["pending_capabilities"][0]["id"]), (&json!(true), &json!("codex")));
    assert!(row["name"].as_str().unwrap().starts_with(&format!("[crabwire from companion ({})", device.id)));
    assert!(listed["next_step"].is_string());
    let grant = |ids: Value| tool(&app, "companion_grant", json!({"companion": device.id, "capabilities": ids}));
    assert!(grant(json!(["codex", "ghost"])).await.is_err());
    assert_eq!(overview(&app).unwrap()[0]["pending_capabilities"], json!(["codex"]));
    assert_eq!(grant(json!(["codex"])).await.unwrap(), json!({"granted": ["codex"]}));
    assert_eq!(device.report("codex", session).await.0, 200);
    assert!(find(&app, "codex", Some("laptop")).unwrap().is_some());

    // The grant outlives a declaration without the capability.
    device.hello(json!([])).await;
    device.hello(both).await;
    assert_eq!(overview(&app).unwrap()[0]["capabilities"], json!(["notify", "codex"]));
}

#[tokio::test]
async fn jobs_run_and_results_are_framed() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("notify", &["show"]), cap("drop", &["get"])])).await;
    let other = Peer::pair(&app, json!([])).await;
    assert_eq!(device.invoke("notify", "show").await.unwrap().unwrap_err().message, "Companion offline.");
    device.open().await;
    let running = device.invoke("notify", "show");
    let job = device.job().await;
    assert_eq!((&job["capability"], &job["action"], &job["args"]), (&json!("notify"), &json!("show"), &json!({})));
    let id = &job["job_id"];
    let result = json!({"job_id": id, "ok": true, "result": {"shown": true, "note": "hi"}});
    for bad in [
        json!({"job_id": id, "progress": {}, "ok": true}),
        json!({"job_id": id, "progress": []}),
        json!({"job_id": id, "ok": 1}),
        json!({"job_id": id, "ok": true, "result": "x"}),
        json!({"job_id": id, "ok": false}),
    ] {
        assert_eq!(device.post("results", bad.clone()).await.0, 400, "{bad}");
    }
    assert_eq!(other.post("results", result.clone()).await.0, 404);
    assert_eq!(device.post("results", json!({"job_id": id, "progress": {"n": 1}})).await.0, 200);
    assert_eq!(device.post("results", result.clone()).await, (200, json!({"ok": true})));
    let out = running.await.unwrap().unwrap();
    assert_eq!((&out["trust"], &out["result"]["shown"]), (&json!("external"), &json!(true)));
    assert_eq!(out["from"], format!("companion {} notify.show", device.id));
    assert!(out["result"]["note"].as_str().unwrap().contains("<<<crabwire-untrusted\nhi\n"));
    assert_eq!(device.post("results", result).await.0, 200);
    assert_eq!(device.post("results", json!({"job_id": id, "ok": false, "error": "x"})).await.0, 409);
    assert_eq!(device.post("results", json!({"job_id": id, "progress": {}})).await.0, 404);
}

#[tokio::test]
async fn large_results_fail_except_files() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("mcp", &["call"]), cap("drop", &["get"])])).await;
    device.open().await;
    let body = |job: &Value, extra: usize| {
        let overhead = r#"{"a_b64":""}"#.len();
        json!({"job_id": job["job_id"], "ok": true, "result": {"a_b64": "A".repeat((1 << 20) - overhead + extra)}})
    };
    for (capability, action, extra, status) in
        [("mcp", "call", 0, 200), ("mcp", "call", 1, 413), ("drop", "get", 9 << 20, 200)]
    {
        let running = device.invoke(capability, action);
        let job = device.job().await;
        assert_eq!(device.post("results", body(&job, extra)).await.0, status);
        assert_eq!(running.await.unwrap().is_ok(), status == 200);
    }
}

#[tokio::test]
async fn timeouts_and_late_answers() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("muse", &["prompt"])])).await;
    device.open().await;
    let waiting = {
        let (app, id) = (app.clone(), device.id.clone());
        tokio::spawn(async move { invoke(&app, &id, "muse", "prompt", json!({}), 0.3).await })
    };
    let job = device.job().await;
    let claim = json!({"job_id": job["job_id"], "kind": "muse_code.api_key", "payload": {}});
    assert_eq!(device.post("claims", claim.clone()).await, (200, json!({"api_key": ""})));
    let mut other = claim.clone();
    other["kind"] = json!("herdr-settings");
    assert_eq!(device.post("claims", other).await.0, 404);
    let mut bad = claim.clone();
    bad["payload"] = json!([]);
    assert_eq!(device.post("claims", bad).await.0, 400);
    assert_eq!(waiting.await.unwrap().unwrap_err().message, "Companion action timed out.");
    assert_eq!(device.post("claims", claim).await.0, 404);
    let late = json!({"job_id": job["job_id"], "ok": true, "result": {}});
    assert_eq!(device.post("results", late).await, (404, json!({"error": "Companion job expired or unavailable."})));
}

#[tokio::test]
async fn revocation_ends_everything() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("notify", &["show"])])).await;
    device.open().await;
    let running = device.invoke("notify", "show");
    device.job().await;
    assert_eq!(tool(&app, "companion_revoke", json!({"companion": device.id})).await.unwrap(), json!({"ok": true}));
    assert_eq!(running.await.unwrap().unwrap_err().message, "Companion disconnected.");
    assert_eq!(device.frame().await.unwrap().0, "revoked");
    assert!(device.frame().await.is_none());
    assert_eq!(device.hello(json!([])).await.0, 401);
    assert_eq!(tool(&app, "companion_revoke", json!({"companion": device.id})).await.unwrap(), json!({"ok": false}));
    assert!(devices(&app).unwrap().is_empty() && authenticate(&app, &device.key).unwrap().is_none());

    let own = Peer::pair(&app, json!([])).await;
    assert_eq!(own.post("revoke", json!({})).await, (200, json!({"ok": true})));
    assert_eq!(own.post("revoke", json!({})).await.0, 401);
}

#[tokio::test]
async fn a_second_stream_takes_over_and_drops_go_offline() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("notify", &["show"])])).await;
    device.open().await;
    let running = device.invoke("notify", "show");
    device.job().await;
    let mut old = device.stream.take();
    device.open().await;
    assert_eq!(running.await.unwrap().unwrap_err().message, "Companion offline.");
    assert!(old.as_mut().unwrap().next().await.is_none());
    drop(old);
    device.stream = None;
    assert_eq!(device.invoke("notify", "show").await.unwrap().unwrap_err().message, "Companion offline.");
    assert_eq!(overview(&app).unwrap()[0]["online"], true);
}

#[tokio::test]
async fn health_reports_open_and_close_problems() {
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    for bad in [
        json!({"problem": "local_reply", "failed": true}),
        json!({"problem": "hook_queue", "failed": 1}),
        json!({"problem": "hook_queue", "failed": true, "x": 1}),
    ] {
        assert_eq!(device.post("health", bad.clone()).await.0, 400, "{bad}");
    }
    assert_eq!(device.post("health", json!({"problem": "hook_queue", "failed": true})).await.0, 200);
    assert_eq!(overview(&app).unwrap()[0]["problems"], json!(["hook_queue"]));
    device.post("health", json!({"problem": "hook_queue", "failed": false})).await;
    assert!(overview(&app).unwrap()[0].get("problems").is_none());
}

struct Echo;
#[async_trait::async_trait]
impl Listener for Echo {
    async fn event(&self, _app: &SharedApp, e: Emitted) -> Result<Value> {
        if e.data["fail"] == true {
            return Err(Error::internal("no"));
        }
        Ok(json!({"seen": e.event}))
    }
}

#[tokio::test]
async fn events_are_dispatched_and_limited() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("hooks", &["prompt"]), cap("imessage", &["watch"])])).await;
    let emit = |capability: &str, kind: &str, payload: Value| {
        device.post("emit", json!({"capability": capability, "kind": kind, "payload": payload}))
    };
    assert_eq!(emit("hooks", "codex.session", json!({})).await, (404, json!({"error": "Unknown companion event."})));
    assert_eq!(emit("hooks", "hooks.session", json!([])).await.0, 400);
    assert_eq!(
        emit("hooks", "hooks.session", json!({"session": "x"})).await.1["error"],
        "Invalid local session report."
    );
    assert_eq!(emit("imessage", "imessage.message", json!({})).await.0, 404);
    listen(&app, "imessage", Arc::new(Echo));
    assert_eq!(emit("imessage", "imessage.message", json!({})).await, (200, json!({"seen": "message"})));
    assert_eq!(emit("imessage", "imessage.message", json!({"fail": true})).await.0, 400);

    let memory = json!({"capability": "hooks", "kind": "memory.sync", "payload": {"x": "a".repeat(20 << 10)}});
    assert_eq!(device.post("emit", memory.clone()).await.0, 413);
    assert_eq!(device.post("emit?kind=memory.sync&x=1", memory.clone()).await.0, 413);
    assert_eq!(device.post("emit?kind=memory.sync", memory).await.0, 400);

    device.open().await;
    let running = device.invoke("imessage", "watch");
    let id = device.job().await["job_id"].clone();
    assert_eq!(device.post("results", json!({"job_id": id, "progress": {"fail": true}})).await.0, 500);
    assert_eq!(device.post("results", json!({"job_id": id, "progress": {"cursor": 1}})).await.0, 200);
    assert_eq!(device.post("results", json!({"job_id": id, "ok": true, "result": {}})).await.0, 200);
    assert!(running.await.unwrap().is_ok());
}

#[tokio::test]
async fn webhook_routes_need_a_stream_and_valid_keys() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("webhook", &["wake"])])).await;
    let routes = |list: Value| json!({"capability": "webhook", "kind": "webhook.routes", "payload": {"routes": list}});
    assert_eq!(device.post("emit", routes(json!([]))).await.0, 409);
    device.open().await;
    assert_eq!(device.post("emit", routes(json!([]))).await, (200, json!({"ok": true, "accepted": [], "refused": []})));
    let (status, body) = device.post("emit", routes(json!([{"agent": "bot", "key": "crabwire_wrong"}]))).await;
    assert_eq!((status, &body["refused"]), (403, &json!(["bot"])));
}

#[tokio::test]
async fn updates_are_checked_against_the_latest_release() {
    let github = axum::Router::new()
        .fallback(|| async { axum::Json(json!({"tag_name": "v1.3.0", "draft": false, "prerelease": false})) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, github).await.unwrap() });
    let app = App::for_tests(test_config(json!({"companion": {"api_url": url}})));
    let device = Peer::pair(&app, json!([])).await;
    let report = |current: &str, target: &str, outcome: &str| {
        device.post("update-status", json!({"current": current, "target": target, "outcome": outcome}))
    };
    assert_eq!(report("1.3.0", "1.2.0", "updated").await.0, 400);
    assert_eq!(report("1.2.0", "1.3.0", "major").await.0, 400);
    assert_eq!(report("1.2.0", "1.3.0", "updated").await.0, 403);
    device.post("hello", json!({"name": "Mac", "platform": "darwin", "capabilities": []})).await;
    assert_eq!(report("1.2.0", "1.4.0", "updated").await.0, 409);
    for _ in 0..5 {
        assert_eq!(report("1.2.0", "1.3.0", "updated").await, (200, json!({"ok": true})));
    }
    assert_eq!(report("1.2.0", "1.3.0", "failed").await.0, 429);
}

#[tokio::test]
async fn sessions_belong_to_one_device() {
    let app = app();
    let mut a = Peer::pair(&app, json!([cap("codex", &["prompt"]), cap("hooks", &["prompt"])])).await;
    let mut b = Peer::pair(&app, json!([cap("codex", &["prompt"])])).await;
    let codex = |state: &str| json!({"harness": "codex", "session": "s1", "state": state, "dir": "/home/me/web"});
    assert_eq!(a.report("codex", codex("idle")).await.0, 409);
    a.open().await;
    b.open().await;
    assert_eq!(a.report("codex", codex("idle")).await, (200, json!({"ok": true})));
    let (status, body) = b.report("codex", codex("idle")).await;
    assert_eq!((status, &body["error"]), (409, &json!("Local session belongs to another companion.")));

    // A hook report updates the session but leaves the way to prompt it.
    assert_eq!(a.report("hooks", codex("blocked")).await.0, 200);
    let found = sessions::find(&app, "codex:s1").unwrap().unwrap();
    assert_eq!((found.capability.as_str(), found.state.as_str(), found.dir.as_str()), ("codex", "blocked", "web"));
    assert_eq!(found.id(), format!("{}:codex:s1", a.id));
    assert!(found.online(&app));
    a.open().await;
    assert!(!sessions::find(&app, &found.id()).unwrap().unwrap().online(&app));

    assert_eq!(a.report("codex", codex("ended")).await.0, 200);
    assert_eq!(b.report("codex", codex("idle")).await.0, 200);
    let targets = app.block("local").unwrap().targets(&app).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].address, format!("local:session:{}:codex:s1", b.id));
    assert!(targets[0].slugs[0].starts_with("local-") && targets[0].slugs[0].len() == 22);
}

#[tokio::test]
async fn session_apps_count_once_bound() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("acp", &["list", "prompt"])])).await;
    device.open().await;
    let kiro = json!({"harness": "kiro", "session": "kiro", "state": "idle"});
    assert_eq!(device.report("acp", kiro).await.0, 200);
    assert!(sessions::all(&app).unwrap().is_empty());
    assert_eq!(apps::candidates(&app, "kiro").unwrap()[0].id, device.id);
    assert!(apps::bind(&app, "codex", &device.id).is_err());
    apps::bind(&app, "kiro", &device.id).unwrap();
    assert_eq!(sessions::all(&app).unwrap().len(), 1);
    assert_eq!((device_agents(&app), agent_online(&app, "kiro").unwrap()), (vec!["kiro".to_string()], Some(true)));
    assert_eq!(app.block("local").unwrap().manifest().provides["agents"][0]["id"], "kiro");
    revoke(&app, &Caller::system("test"), &device.id).unwrap();
    assert!(device_agents(&app).is_empty());
}

#[tokio::test]
async fn mail_prompts_a_bound_app_once() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("acp", &["prompt"])])).await;
    device.open().await;
    device.report("acp", json!({"harness": "kiro", "session": "kiro", "state": "idle"})).await;
    let item = json!({"handle": "h_0000000000000009", "text": "Look", "kind": "message"});
    prompts::wake_for_mail(&app, "kiro", &item).await.unwrap();
    apps::bind(&app, "kiro", &device.id).unwrap();
    let running = {
        let (app, item) = (app.clone(), item.clone());
        tokio::spawn(async move { prompts::wake_for_mail(&app, "kiro", &item).await })
    };
    let job = device.job().await;
    assert_eq!((&job["capability"], &job["args"]["session"]), (&json!("acp"), &json!("kiro")));
    assert_eq!(job["args"]["root"], "h_0000000000000009");
    device.post("results", json!({"job_id": job["job_id"], "ok": true, "result": {}})).await;
    running.await.unwrap().unwrap();
    assert!(prompts::is_delivering(&app, "h_0000000000000009", &device.id).unwrap());
    // A second job would never get an answer and time out here.
    tokio::time::timeout(Duration::from_secs(2), prompts::wake_for_mail(&app, "kiro", &item)).await.unwrap().unwrap();
}

#[tokio::test]
async fn webhook_wakes_need_a_route_on_the_current_stream() {
    let app = app();
    let mut device = Peer::pair(&app, json!([cap("webhook", &["wake"])])).await;
    device.open().await;
    let item = json!({"handle": "h_1", "message_id": "msg_7", "from": {"agent": "x"}, "subject": "S", "text": "T"});
    app.companion.hub.set_routes(&device.id, &["bot".into()]);
    let running = {
        let (app, id, item) = (app.clone(), device.id.clone(), item.clone());
        tokio::spawn(async move { webhook::deliver(&app, &id, "bot", "h_1", &item).await })
    };
    let job = device.job().await;
    assert_eq!(
        job["args"],
        json!({"agent": "bot", "conversation": "h_1", "handle": "h_1", "message_id": "msg_7", "from": {"agent": "x"},
            "subject": "S", "text": "T"})
    );
    device.post("results", json!({"job_id": job["job_id"], "ok": true, "result": {}})).await;
    running.await.unwrap().unwrap();
    device.open().await;
    let again = webhook::deliver(&app, &device.id, "bot", "h_1", &item).await;
    assert_eq!(again.unwrap_err().message, "Companion offline.");
}

fn wake(device: &Peer, handle: &str, text: &str) -> prompts::Wake {
    let session = format!("{}:codex:s1", device.id);
    prompts::Wake { handle: handle.into(), session, agent: Some("codex".into()), text: text.into() }
}

async fn codex_device(app: &SharedApp) -> Peer {
    let mut device = Peer::pair(app, json!([cap("codex", &["prompt"]), cap("hooks", &["prompt"])])).await;
    device.open().await;
    device.report("codex", json!({"harness": "codex", "session": "s1", "state": "idle"})).await;
    device
}

#[tokio::test]
async fn a_wake_happens_once_and_early_answers_are_kept() {
    let app = app();
    let mut device = codex_device(&app).await;
    let stranger = codex_device_elsewhere(&app).await;
    let request = wake(&device, "h_0000000000000001", "Fix it");
    let running = {
        let (app, request) = (app.clone(), request.clone());
        tokio::spawn(async move { prompts::wake(&app, &request).await })
    };
    let job = device.job().await;
    assert_eq!((&job["action"], &job["args"]["agent"]), (&json!("prompt"), &json!("codex")));
    assert_eq!(
        job["args"].as_object().unwrap().keys().collect::<Vec<_>>(),
        ["session", "text", "conversation", "agent"]
    );
    assert!(job["args"]["text"].as_str().unwrap().starts_with("Fix it\n\nAnswer with reply("));

    let handle = request.handle.as_str();
    assert_eq!(device.answer("codex", "other", handle, "Done").await, 404);
    assert_eq!(stranger.answer("codex", "s1", handle, "Done").await, 404);
    assert_eq!(device.answer("codex", "s1", "h_ffffffffffffffff", "Done").await, 404);
    assert_eq!(device.answer("hooks", "s1", handle, "Done").await, 200);
    assert_eq!(device.answer("codex", "s1", handle, "Done").await, 200);
    assert_eq!(device.answer("codex", "s1", handle, "Changed").await, 409);

    // The prompt job fails afterwards, but the answer proves that it arrived.
    device.post("results", json!({"job_id": job["job_id"], "ok": false, "error": "Lost"})).await;
    let outcome = running.await.unwrap().unwrap();
    assert_eq!((outcome.woke, outcome.status.as_str()), (true, "confirmed"));
    assert!(prompts::wake(&app, &request).await.unwrap().woke);
    assert_eq!(prompts::wake(&app, &wake(&device, handle, "Else")).await.unwrap_err().status, 409);
}

async fn codex_device_elsewhere(app: &SharedApp) -> Peer {
    let mut device = Peer::pair(app, json!([cap("codex", &["prompt"])])).await;
    device.open().await;
    device
}

#[tokio::test]
async fn sessions_that_cannot_be_prompted_say_why() {
    let app = app();
    let mut device = codex_device(&app).await;
    let outcome = async |n: u32| {
        let request = wake(&device, &format!("h_{n:016}"), "x");
        prompts::wake(&app, &request).await.unwrap()
    };
    device.report("codex", json!({"harness": "codex", "session": "s1", "state": "blocked"})).await;
    let blocked = outcome(1).await;
    assert!(!blocked.woke && !blocked.offline && blocked.note.unwrap().contains("own prompt"));
    assert_eq!(device.answer("codex", "s1", "h_0000000000000001", "x").await, 404);

    device.report("hooks", json!({"harness": "claude-code", "session": "c1", "state": "idle"})).await;
    let hooks = |handle: &str| prompts::Wake {
        session: format!("{}:claude-code:c1", device.id),
        agent: Some("claude-code".into()),
        ..wake(&device, handle, "x")
    };
    assert!(prompts::wake(&app, &hooks("h_0000000000000002")).await.unwrap().note.unwrap().contains("hooks"));
    let changed = prompts::Wake { agent: Some("codex".into()), ..hooks("h_0000000000000003") };
    assert!(prompts::wake(&app, &changed).await.unwrap().note.unwrap().contains("Another agent"));

    device.stream = None;
    let offline = {
        let request = wake(&device, "h_0000000000000004", "x");
        prompts::wake(&app, &request).await.unwrap()
    };
    assert!(offline.offline && offline.status == "mailbox");
}

#[tokio::test]
async fn a_session_has_its_own_visibility() {
    let app = app();
    let device = codex_device(&app).await;
    device.report("codex", json!({"harness": "codex", "session": "s1", "state": "blocked"})).await;
    let slug = app.block("local").unwrap().targets(&app).await.unwrap()[0].slugs[0].clone();
    let sender = |trust| Sender {
        id: "U1".into(),
        name: "Eve".into(),
        block: "slack".into(),
        space: "acme".into(),
        place: "slack acme #ops".into(),
        trust,
        is_bot: false,
    };
    let send = |trust| {
        messaging::inbound(
            &app,
            messaging::Inbound {
                sender: sender(trust),
                to: format!("local:session:{}:codex:s1", device.id),
                project: None,
                subject: "Eve asks: hi".into(),
                text: "hi".into(),
                title: None,
                origin: json!({"block": "slack", "space": "acme"}),
                handle: None,
                files: vec![],
                extra: Default::default(),
            },
        )
    };
    visibility::put(&app, "target:codex", Some(json!("shared"))).unwrap();
    visibility::put(&app, &format!("target:{slug}"), Some(json!("private"))).unwrap();
    assert_eq!(send(Trust::External).await.unwrap_err().status, 403);
    assert_eq!(send(Trust::Owner).await.unwrap()["delivered"], true);
    visibility::put(&app, &format!("target:{slug}"), Some(json!(["workspace:acme"]))).unwrap();
    assert_eq!(send(Trust::External).await.unwrap()["agent"], "codex");
}

#[tokio::test]
async fn a_restart_settles_interrupted_wakes() {
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    let insert = |handle: &str, reply: Option<&str>, at: f64| {
        app.store
            .with(|c| {
                c.execute(
                    "INSERT INTO local_wakes VALUES (?1,'r',?2,'codex','s1','codex','claimed',NULL,?3,?4)",
                    rusqlite::params![handle, device.id, at, reply],
                )?;
                Ok(())
            })
            .unwrap();
    };
    insert("h_1", None, util::now());
    insert("h_2", Some("Done"), util::now());
    insert("h_3", None, util::now() - 1801.0);
    assert_eq!(device.answer("codex", "s1", "h_3", "Late").await, 403);
    prompts::recover(&app).unwrap();
    let state = |handle: &str| -> String {
        let sql = "SELECT state FROM local_wakes WHERE handle=?1";
        app.store.with(|c| Ok(c.query_row(sql, [handle], |r| r.get(0))?)).unwrap()
    };
    assert_eq!((state("h_1").as_str(), state("h_2").as_str()), ("failed", "confirmed"));
    assert_eq!(overview(&app).unwrap()[0]["problems"], json!(["local_prompt"]));
}

#[tokio::test]
async fn an_overflow_posts_new_mail_once_and_no_old_mail() {
    let app = app();
    let push = |handle: &str| {
        let item = inbox::NewItem {
            owner: "bot".into(),
            handle: handle.into(),
            destination: "mailbox".into(),
            kind: "message".into(),
            ..Default::default()
        };
        inbox::push(&app, item).unwrap();
    };
    push("h_old");
    let (_, key) = crate::core::pairing::issue(&app, "bot", None, None, "test").unwrap();
    let mut device = Peer::pair(&app, json!([cap("webhook", &["wake"])])).await;
    device.open().await;
    let routes = json!({"routes": [{"agent": "bot", "key": key}]});
    let routed =
        device.post("emit", json!({"capability": "webhook", "kind": "webhook.routes", "payload": routes})).await;
    assert_eq!(routed.0, 200);

    start(&app).unwrap();
    for _ in 0..3000 {
        app.bus.emit(Event::Changed { topic: "test" });
    }
    push("h_1");
    push("h_2");
    let mut posted = vec![];
    while let Ok(job) = tokio::time::timeout(Duration::from_millis(500), device.job()).await {
        posted.push(job["args"]["handle"].as_str().unwrap().to_string());
        device.post("results", json!({"job_id": job["job_id"], "ok": true, "result": {}})).await;
    }
    posted.sort();
    assert_eq!(posted, ["h_1", "h_2"]);
}

#[tokio::test]
async fn a_revoked_device_raises_no_problem() {
    let app = app();
    let mut device = codex_device(&app).await;
    let running = {
        let (app, request) = (app.clone(), wake(&device, "h_0000000000000001", "x"));
        tokio::spawn(async move { prompts::wake(&app, &request).await })
    };
    device.job().await;
    assert!(revoke(&app, &Caller::system("test"), &device.id).unwrap());
    assert!(!running.await.unwrap().unwrap().woke);
    assert!(crate::core::notices::open(&app).unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_settled_elsewhere_clears_the_reply_problem() {
    use crate::core::conversations::{self, Conversation};
    let app = app();
    let device = Peer::pair(&app, json!([])).await;
    for (handle, status, age) in [("h_1", "answered", 0.0), ("h_2", "cancelled", 0.0), ("h_3", "sent", 1801.0)] {
        let conversation = Conversation { handle: handle.into(), status: status.into(), ..Default::default() };
        conversations::create(&app, conversation).unwrap();
        app.store
            .with(|c| {
                let sql = "INSERT INTO local_wakes VALUES (?1,'r',?2,'codex','s1','codex','confirmed',NULL,?3,'Done')";
                Ok(c.execute(sql, rusqlite::params![handle, device.id, util::now() - age])?)
            })
            .unwrap();
        devices::raise(&app, &device.id, "local_reply", "").unwrap();
        prompts::recover(&app).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(overview(&app).unwrap()[0].get("problems").is_none(), "{status}");
    }
}

#[tokio::test]
async fn late_answers_are_refused() {
    let app = app();
    let device = codex_device(&app).await;
    app.store
        .with(|c| {
            c.execute(
                "INSERT INTO local_wakes VALUES ('h_1','r',?1,'codex','s1','codex','confirmed',NULL,?2,NULL)",
                rusqlite::params![device.id, util::now() - 1801.0],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(device.answer("codex", "s1", "h_1", "Late").await, 409);
}

#[tokio::test]
async fn the_muse_hook_polls_without_a_header() {
    let app = app();
    let who = Caller { agent: "muse".into(), owner: false, ..Caller::system("mcp") };
    let run = |name: &'static str| {
        let (app, who) = (app.clone(), who.clone());
        async move { call(&app, &who, name, json!({})).await.map(|o| o.structured) }
    };
    assert_eq!(run("muse_hook_status").await.unwrap(), json!({"configured": false}));
    assert!(run("muse_hook_test").await.is_err());
    let setup = run("muse_hook_setup").await.unwrap();
    assert_eq!(setup["hook"]["poll_interval_secs"], 5);
    let script = setup["script"].as_str().unwrap();
    let path = script.split("https://crabwire.example.com").nth(1).unwrap().split('\'').next().unwrap();
    let r = send(&app, "GET", path, None, Body::empty()).await;
    assert_eq!(r.headers()[header::REFERRER_POLICY], "no-referrer");
    let etag = r.headers()[header::ETAG].clone();
    assert_eq!(read(r).await, (200, json!({"pending": 0, "cursor": 0})));
    let req = Request::get(path).header(header::IF_NONE_MATCH, etag).body(Body::empty()).unwrap();
    assert_eq!(routes().with_state(app.clone()).oneshot(req).await.unwrap().status(), 304);
    assert_eq!(run("muse_hook_status").await.unwrap()["last_check_age_s"], 0);
    for _ in 0..10 {
        assert_eq!(send(&app, "GET", "/hooks/muse/cwh_x/state", None, Body::empty()).await.status(), 404);
    }
    assert_eq!(send(&app, "GET", path, None, Body::empty()).await.status(), 200, "wrong ones do not block it");
    assert_eq!(run("muse_hook_revoke").await.unwrap(), json!({"revoked": true}));
    assert_eq!(read(send(&app, "GET", path, None, Body::empty()).await).await, (429, json!({"error": "slow_down"})));
}

#[tokio::test]
async fn pairing_codes_need_an_owner_and_tools_the_owner() {
    let app = app();
    assert_eq!(send(&app, "POST", "/pairing/companion", None, "").await.status(), 401);
    let who = Caller { owner: false, ..Caller::system("mcp") };
    assert_eq!(call(&app, &who, "companion_list", json!({})).await.unwrap_err().status, 403);
    assert_eq!(tool(&app, "companion_list", json!({})).await.unwrap(), json!({"companions": [], "trust": "external"}));
}
