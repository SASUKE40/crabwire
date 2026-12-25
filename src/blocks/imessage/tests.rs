//! The whole block against a scripted Mac companion that speaks the wire protocol.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core,
    http::login::tests::{BASE, sign_in},
};
use axum::{
    body::{Body, BodyDataStream, to_bytes},
    http::Request,
};
use futures::StreamExt;
use std::time::Duration;
use tower::ServiceExt;

const PHONE: &str = "+15551234567";
const MAIL: &str = "me@example.com";

fn app(raw: Value) -> SharedApp {
    App::for_tests(test_config(json!({"blocks": {"imessage": raw}})))
}

fn configured() -> SharedApp {
    app(json!({"handles": ["+1 (555) 123-4567", "Me@example.com"], "default_target": "claude"}))
}

/// The block of this application, started.
async fn started(app: &SharedApp) -> Arc<Imessage> {
    let block = again(app);
    block.clone().start(app.clone()).await.unwrap();
    block
}

fn again(app: &SharedApp) -> Arc<Imessage> {
    let block = create(app, app.cfg.blocks().into_iter().find(|b| b.name == "imessage").unwrap()).unwrap();
    chat::register(app, block.clone());
    block
}

/// A Mac with the companion.
struct Mac {
    app: SharedApp,
    key: String,
    id: String,
    stream: Option<BodyDataStream>,
}

async fn device_call(app: &SharedApp, method: &str, path: &str, key: &str, body: Value) -> Body {
    let request = Request::builder().method(method).uri(path).header("authorization", format!("Bearer {key}"));
    let request = request.body(Body::from(body.to_string())).unwrap();
    let answer = companion_server::routes().with_state(app.clone()).oneshot(request).await.unwrap();
    assert!(answer.status().is_success(), "{path}: {}", answer.status());
    answer.into_body()
}

async fn json_of(body: Body) -> Value {
    serde_json::from_slice(&to_bytes(body, usize::MAX).await.unwrap()).unwrap_or_default()
}

impl Mac {
    async fn pair(app: &SharedApp) -> Self {
        let owner = Caller::system("test");
        let code = companion_server::call(app, &owner, "companion_code", json!({})).await.unwrap().structured;
        let capability =
            json!({"id": "imessage", "version": "1", "title": "Messages", "actions": ["status", "watch", "send"]});
        let body = json!({"code": code["code"], "name": "Studio", "platform": "darwin", "version": "1.0.0",
                          "capabilities": [capability]});
        let paired = json_of(device_call(app, "POST", "/companion/pair", "", body).await).await;
        let text = |key: &str| paired[key].as_str().unwrap().to_string();
        Self { app: app.clone(), key: text("device_key"), id: text("companion_id"), stream: None }
    }

    async fn open(mut self) -> Self {
        let body = device_call(&self.app, "GET", "/companion/events", &self.key, Value::Null).await;
        self.stream = Some(body.into_data_stream());
        self
    }

    /// The next job for `action`. Others are answered with a plain success.
    async fn job(&mut self, action: &str) -> Value {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), self.stream.as_mut().unwrap().next()).await;
            let raw = next.expect(action).unwrap().unwrap();
            let text = std::str::from_utf8(&raw).unwrap();
            let Some(data) = text.strip_prefix("event: job\ndata: ") else { continue };
            let job: Value = serde_json::from_str(data.trim_end()).unwrap();
            if job["action"] == action {
                return job;
            }
            self.done(&job, json!({"ready": true, "cursor": 40})).await;
        }
    }

    async fn result(&self, job: &Value, key: &str, value: Value) {
        let mut body = json!({"job_id": job["job_id"]});
        body[key] = value;
        if key == "result" || key == "error" {
            body["ok"] = json!(key == "result");
        }
        drop(device_call(&self.app, "POST", "/companion/results", &self.key, body).await);
    }

    async fn done(&self, job: &Value, result: Value) {
        self.result(job, "result", result).await;
    }

    async fn message(&self, job: &Value, rowid: i64, handle: &str, text: &str) {
        let row = json!({"rowid": rowid, "guid": format!("guid-{rowid}"), "handle": handle, "chat_guid": "c",
                         "text": text, "date_unix": 1_700_000_000.5, "from_me": false, "service": "iMessage"});
        self.result(job, "progress", row).await;
    }
}

fn claude() -> Caller {
    Caller { agent: "claude".into(), auth: AuthKind::Key, owner: false, ..Caller::system("mcp") }
}

async fn received(app: &SharedApp, count: usize) -> Vec<Value> {
    for _ in 0..500 {
        let out = core::call(app, &claude(), "inbox", json!({"peek": true})).await.unwrap().structured;
        let items = out["items"].as_array().unwrap().clone();
        if items.len() >= count {
            return items;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no message arrived")
}

async fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..500 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}")
}

async fn reply(block: &Imessage, app: &SharedApp, who: &Caller, item: &Value) -> Result<ToolOutput> {
    block.call_tool(app, who, "imessage_reply", json!({"ref": item["handle"], "text": "hi there"})).await
}

/// `PATCH /api/connections/imessage/handles` from the owner's browser.
async fn patch_handles(app: &SharedApp, block: &Imessage, cookie: &str, csrf: &str, body: &str) -> (u16, Value) {
    let request = Request::builder()
        .method("PATCH")
        .uri("/api/connections/imessage/handles")
        .header("cookie", cookie)
        .header("x-csrf-token", csrf)
        .header("origin", BASE)
        .header("content-type", "application/json");
    let request = request.body(Body::from(body.to_string())).unwrap();
    let answer = block.routes().unwrap().with_state(app.clone()).oneshot(request).await.unwrap();
    (answer.status().as_u16(), json_of(answer.into_body()).await)
}

#[tokio::test]
async fn a_message_and_its_answer() {
    let app = configured();
    let block = started(&app).await;
    let mut mac = Mac::pair(&app).await.open().await;
    let watch = mac.job("watch").await;
    assert_eq!(watch["args"], json!({"after": 0, "handles": [PHONE, MAIL], "max_s": 840}));
    until("online", || block.connected()).await;

    mac.result(&watch, "progress", json!({"cursor": 41})).await;
    mac.message(&watch, 41, PHONE, "old").await;
    mac.message(&watch, 42, "+15550000000", "stranger").await;
    mac.message(&watch, 43, PHONE, "  ").await;
    mac.message(&watch, 44, PHONE, "hello").await;
    let items = received(&app, 1).await;
    assert_eq!(items.len(), 1);
    assert!(items[0]["text"].as_str().unwrap().contains("hello") && items[0]["trust"] == "owner");

    let codex = Caller { agent: "codex".into(), ..claude() };
    let e = reply(&block, &app, &codex, &items[0]).await.unwrap_err();
    assert_eq!(e.message, "You can reply only to conversations in your own inbox.");
    reply(&block, &app, &claude(), &items[0]).await.unwrap();
    let send = mac.job("send").await;
    assert_eq!(send["args"]["handle"], PHONE);
    assert!(send["args"]["text"].as_str().unwrap().contains("hi there"));
    mac.done(&send, json!({"sent": true})).await;

    let status = block.call_tool(&app, &Caller::system("test"), "imessage_status", json!({})).await.unwrap().structured;
    assert_eq!((&status["connected"], &status["missing"]), (&json!(true), &json!([])));
    let setup = json!({"companion_name": "Studio", "handles": [PHONE, MAIL], "last_message_at": 1_700_000_000.5});
    assert_eq!(block.setup(&app), setup);
    assert_eq!(status["setup"]["handles"], setup["handles"]);
}

#[tokio::test]
async fn reading_goes_on_where_it_stopped() {
    let app = configured();
    let block = started(&app).await;
    let mut mac = Mac::pair(&app).await.open().await;
    let watch = mac.job("watch").await;
    mac.message(&watch, 50, "+15550000000", "stranger").await;
    mac.done(&watch, json!({"cursor": 52})).await;
    let second = mac.job("watch").await;
    assert_eq!(second["args"]["after"], 52);
    mac.done(&second, json!({"cursor": 7})).await;
    assert_eq!(mac.job("watch").await["args"]["after"], 52, "never back");
    drop(mac);
    until("offline", || !block.connected()).await;
    let missing = &block.health(&app, false)["problems"];
    assert_eq!(missing, &json!(["Start crabwire Companion with the iMessage capability on your Mac."]));
}

#[tokio::test]
async fn new_handles_start_over() {
    let app = configured();
    let block = started(&app).await;
    let (cookie, csrf) = sign_in(&app).await;
    let mut mac = Mac::pair(&app).await.open().await;
    let watch = mac.job("watch").await;
    mac.message(&watch, 60, MAIL, "before").await;
    let item = received(&app, 1).await.remove(0);
    until("position", || store::cursor(&app, "imessage", &mac.id, &block.handles()).unwrap() == 60).await;

    for bad in ["", "{}", r#"{"handles":"x"}"#, r#"{"handles":["nobody"]}"#, r#"{"handles":[],"x":1}"#] {
        assert_eq!(patch_handles(&app, &block, &cookie, &csrf, bad).await.0, 400, "{bad}");
    }
    assert_eq!(patch_handles(&app, &block, &cookie, "", r#"{"handles":[]}"#).await.0, 403);
    assert_eq!(patch_handles(&app, &block, "", "", r#"{"handles":[]}"#).await.0, 401);
    let set = patch_handles(&app, &block, &cookie, &csrf, r#"{"handles":["1 555 123 4567"]}"#).await;
    assert_eq!(set, (200, json!({"handles": [PHONE]})));

    let watch = mac.job("watch").await;
    assert_eq!((&watch["args"]["after"], &watch["args"]["handles"]), (&json!(0), &json!([PHONE])));
    let e = reply(&block, &app, &claude(), &item).await.unwrap_err();
    assert!(e.message.contains("owner handles"));
    assert_eq!(again(&app).handles(), [PHONE], "saved handles win over the configured ones");
}

#[tokio::test]
async fn missing_permissions_are_named() {
    let app = configured();
    let block = started(&app).await;
    let mut mac = Mac::pair(&app).await.open().await;
    let watch = mac.job("watch").await;
    mac.message(&watch, 1, PHONE, "hello").await;
    let item = received(&app, 1).await.remove(0);
    reply(&block, &app, &claude(), &item).await.unwrap();
    let send = mac.job("send").await;
    mac.result(&send, "error", json!("Allow Automation for Messages. secret-text")).await;
    until("problem", || block.problem().is_some()).await;
    assert!(block.missing(&app)[0].contains("Automation permission") && !block.missing(&app)[0].contains("secret"));

    reply(&block, &app, &claude(), &item).await.unwrap();
    let send = mac.job("send").await;
    mac.done(&send, json!({"sent": true})).await;
    until("solved", || block.problem().is_none()).await;
}

#[tokio::test]
async fn a_companion_that_is_not_ready_is_not_watched() {
    let app = configured();
    let block = started(&app).await;
    let mut mac = Mac::pair(&app).await.open().await;
    let status = mac.job("status").await;
    mac.done(&status, json!({"ready": false, "reason": "needs Full Disk Access"})).await;
    until("reason", || block.problem().is_some()).await;
    assert!(block.missing(&app)[0].contains("Full Disk Access") && !block.connected());
    mac.job("watch").await;
    until("solved", || block.problem().is_none()).await;
}

#[tokio::test]
async fn answers_wait_for_no_companion() {
    let app = configured();
    let block = again(&app);
    let e = block.send_text(&app, PHONE, "x").await.unwrap_err();
    assert_eq!(e.message, START_COMPANION);
    let e = block.send_text(&app, "+15550000000", "x").await.unwrap_err();
    assert!(e.message.contains("owner handles"));
}

#[test]
fn settings_are_checked() {
    let app = App::for_tests(test_config(json!({})));
    let make = |raw: Value| create(&app, BlockCfg { name: "imessage".into(), kind: "imessage".into(), raw });
    for bad in [
        json!({"spaces": {}}),
        json!({"handles": "x"}),
        json!({"handles": [1]}),
        json!({"handles": ["12"]}),
        json!({"companion": 1}),
    ] {
        let e = make(bad.clone()).err().unwrap();
        assert!(e.message.contains("blocks.imessage."), "{bad}: {}", e.message);
    }
    let empty = make(json!({})).unwrap();
    let health = empty.health(&app, false);
    assert_eq!((&health["state"], &health["next_step"]), (&json!("not_configured"), &json!(SET_HANDLES)));
    assert_eq!(empty.missing(&app), [START_COMPANION], "connect reads anything else as a missing permission");
}
