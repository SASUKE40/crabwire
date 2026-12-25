//! The whole block against a local server that plays WeChat.

use super::*;
use crate::{
    app::App,
    bus::Event,
    config::test_config,
    core,
    http::{self, login::tests::sign_in},
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, Request, StatusCode},
};
use std::{collections::VecDeque, sync::Mutex};
use tower::ServiceExt;

type Queues = Vec<(&'static str, VecDeque<(u16, Value)>)>;

/// Answers by path, in order. When they run out the server is quiet, as WeChat is.
#[derive(Default)]
struct Script {
    answers: Mutex<Queues>,
    calls: Mutex<Vec<Call>>,
}

#[derive(Clone, Debug)]
struct Call {
    path: String,
    query: String,
    headers: HeaderMap,
    body: Value,
}

struct Fake {
    url: String,
    script: Arc<Script>,
}

async fn serve(
    State(s): State<Arc<Script>>,
    uri: OriginalUri,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, Json<Value>) {
    let path = uri.path().trim_start_matches("/ilink/bot/").to_string();
    let query = uri.query().unwrap_or_default().to_string();
    let codes = {
        let mut calls = s.calls.lock().unwrap();
        let body = serde_json::from_str(&body).unwrap_or(Value::Null);
        calls.push(Call { path: path.clone(), query, headers, body });
        calls.iter().filter(|c| c.path == "get_bot_qrcode").count()
    };
    let scripted = {
        let mut all = s.answers.lock().unwrap();
        all.iter_mut().find(|(p, _)| *p == path).and_then(|(_, queue)| queue.pop_front())
    };
    let (status, body) = match (scripted, path.as_str()) {
        (Some(answer), _) => answer,
        (None, "get_bot_qrcode") => {
            let content = format!("https://liteapp.weixin.qq.com/q/{codes}");
            (200, json!({"ret": 0, "qrcode": format!("code-{codes}"), "qrcode_img_content": content}))
        }
        (None, "get_qrcode_status" | "getupdates") => {
            tokio::time::sleep(Duration::from_millis(20)).await;
            (200, json!({"ret": 0, "status": "wait", "msgs": []}))
        }
        _ => (200, json!({"ret": 0})),
    };
    (StatusCode::from_u16(status).unwrap(), Json(body))
}

impl Fake {
    async fn start() -> Self {
        let script = Arc::new(Script::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes = Router::new().fallback(serve).with_state(script.clone());
        tokio::spawn(async move { axum::serve(listener, routes).await });
        Self { url, script }
    }

    fn then(&self, path: &'static str, status: u16, body: Value) {
        let mut all = self.script.answers.lock().unwrap();
        match all.iter_mut().find(|(p, _)| *p == path) {
            Some((_, queue)) => queue.push_back((status, body)),
            None => all.push((path, [(status, body)].into())),
        }
    }

    fn status(&self, status: &str) {
        self.then("get_qrcode_status", 200, json!({"status": status}));
    }

    fn confirm_as(&self, owner: &str) {
        let body = json!({"status": "confirmed", "bot_token": "tok-secret", "ilink_bot_id": "bot", "ilink_user_id": owner,
                          "baseurl": self.url});
        self.then("get_qrcode_status", 200, body);
    }

    fn updates(&self, messages: Value) {
        self.then("getupdates", 200, json!({"ret": 0, "msgs": messages, "get_updates_buf": "buf-1"}));
    }

    fn calls(&self, path: &str) -> Vec<Call> {
        self.script.calls.lock().unwrap().iter().filter(|c| c.path == path).cloned().collect()
    }

    fn app(&self) -> SharedApp {
        App::for_tests(test_config(json!({"blocks": {"wechat": {"api_url": self.url, "default_target": "claude"}}})))
    }

    /// An application with a session that was saved before it started.
    fn bound_app(&self) -> (SharedApp, Arc<Wechat>) {
        let app = self.app();
        binding::save(&app, "wechat", &self.binding()).unwrap();
        let block = again(&app);
        (app, block)
    }

    fn binding(&self) -> Binding {
        let text = |s: &str| s.to_string();
        Binding { token: text("tok-secret"), bot_id: text("bot"), owner_id: text("me"), base_url: self.url.clone() }
    }
}

/// The block as a restarted process builds it.
fn again(app: &SharedApp) -> Arc<Wechat> {
    let block = create(app, app.cfg.blocks().into_iter().find(|b| b.name == "wechat").unwrap()).unwrap();
    chat::register(app, block.clone());
    block
}

async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(found) = check() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}")
}

async fn login_state(block: &Wechat, want: &str) -> Value {
    until(want, || Some(block.login.json(true)).filter(|l| l["state"] == want)).await
}

fn message(id: Value, item: Value) -> Value {
    json!({"message_type": 1, "from_user_id": "me", "to_user_id": "bot", "message_id": id, "context_token": "ctx",
           "create_time_ms": 1_700_000_000_000u64, "item_list": [item]})
}

fn words(id: Value, text: &str) -> Value {
    message(id, json!({"type": 1, "text_item": {"text": text}}))
}

fn claude() -> Caller {
    Caller { agent: "claude".into(), auth: AuthKind::Key, owner: false, ..Caller::system("mcp") }
}

async fn inbox(app: &SharedApp) -> Vec<Value> {
    let out = core::call(app, &claude(), "inbox", json!({"peek": true})).await.unwrap().structured;
    out["items"].as_array().unwrap().clone()
}

async fn received(app: &SharedApp, count: usize) -> Vec<Value> {
    for _ in 0..500 {
        let items = inbox(app).await;
        if items.len() >= count {
            return items;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no message arrived")
}

async fn reply(block: &Wechat, app: &SharedApp, item: &Value, text: &str) -> Result<ToolOutput> {
    block.call_tool(app, &claude(), "wechat_reply", json!({"ref": item["handle"], "text": text})).await
}

/// The owner's browser.
struct Console {
    routes: Router,
    cookie: String,
    csrf: String,
}

impl Console {
    async fn open(app: &SharedApp, block: &Wechat) -> Self {
        let (cookie, csrf) = sign_in(app).await;
        Self { routes: block.routes().unwrap().with_state(app.clone()), cookie, csrf }
    }

    async fn call(&self, method: &str, path: &str, body: &str) -> (u16, HeaderMap, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/connections/wechat/{path}"))
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .header("origin", http::login::tests::BASE)
            .header("content-type", "application/json");
        let request = request.body(Body::from(body.to_string())).unwrap();
        let (parts, body) = self.routes.clone().oneshot(request).await.unwrap().into_parts();
        (parts.status.as_u16(), parts.headers, to_bytes(body, usize::MAX).await.unwrap().to_vec())
    }

    async fn status(&self, method: &str, path: &str, body: &str) -> u16 {
        self.call(method, path, body).await.0
    }
}

#[tokio::test]
async fn sign_in_then_talk() {
    let fake = Fake::start().await;
    let app = fake.app();
    let block = again(&app);
    block.clone().start(app.clone()).await.unwrap();
    let console = Console::open(&app, &block).await;
    assert_eq!(block.health(&app, true)["setup"]["login"]["state"], "idle");
    assert!(fake.calls("get_bot_qrcode").is_empty(), "nothing starts a sign-in but the owner");
    assert_eq!(console.status("GET", "qr?generation=0", "").await, 404);

    assert_eq!(console.status("POST", "login", "").await, 200);
    let shown = until("QR code", || Some(block.login.json(true)).filter(|l| l["has_qr"] == true)).await;
    assert_eq!(shown, json!({"state": "waiting", "generation": 1, "has_qr": true, "can_start": false}));
    assert_eq!(console.status("POST", "login", "").await, 409);
    let (status, headers, png) = console.call("GET", "qr?generation=1", "").await;
    assert_eq!(
        (status, &headers["content-type"], &headers["cache-control"]),
        (200, &"image/png".parse().unwrap(), &"no-store".parse().unwrap())
    );
    assert!(png.starts_with(b"\x89PNG"));
    assert_eq!(console.status("GET", "qr?generation=2", "").await, 404);

    fake.status("scaned");
    login_state(&block, "scanned").await;
    fake.updates(json!([words(json!(u64::MAX), "hello")]));
    fake.confirm_as("me");
    let done = login_state(&block, "confirmed").await;
    assert_eq!((&done["has_qr"], &done["can_start"]), (&json!(false), &json!(true)));

    let item = received(&app, 1).await.remove(0);
    assert_eq!((&item["trust"], item["text"].as_str().unwrap().contains("hello")), (&json!("owner"), true));
    reply(&block, &app, &item, "hi there").await.unwrap();
    let sent = until("answer", || fake.calls("sendmessage").pop()).await;
    let msg = &sent.body["msg"];
    assert_eq!((&msg["to_user_id"], &msg["context_token"]), (&json!("me"), &json!("ctx")));
    assert_eq!((&msg["message_type"], &msg["message_state"], &msg["from_user_id"]), (&json!(2), &json!(2), &json!("")));
    assert!(msg["item_list"][0]["text_item"]["text"].as_str().unwrap().contains("hi there"));
    let client = msg["client_id"].as_str().unwrap();
    assert!(client.starts_with("crabwire-") && hex::decode(&client["crabwire-".len()..]).is_ok());

    assert_eq!(sent.headers["authorization"], "Bearer tok-secret");
    assert_eq!(sent.headers["authorizationtype"], "ilink_bot_token");
    assert_eq!(sent.headers["ilink-app-id"], "bot");
    assert_eq!(sent.headers["ilink-app-clientversion"], "132106");
    assert!(sent.headers.contains_key("x-wechat-uin"));
    assert_eq!(sent.body["base_info"]["channel_version"], "2.4.10");
    let asked = &fake.calls("get_bot_qrcode")[0];
    assert_eq!((asked.query.as_str(), &asked.body), ("bot_type=3", &json!({"local_token_list": []})));
    assert!(!fake.calls("get_qrcode_status")[0].headers.contains_key("x-wechat-uin"));
    until("position", || fake.calls("getupdates").pop().filter(|c| c.body["get_updates_buf"] == "buf-1")).await;
    assert_eq!(fake.calls("msg/notifystart").len(), 1);

    let status = block.call_tool(&app, &Caller::system("test"), "wechat_status", json!({})).await.unwrap().structured;
    assert_eq!((&status["connected"], &status["missing"]), (&json!(true), &json!([])));
    assert_eq!(status["setup"]["owner_id"], "me");
    assert!(!status.to_string().contains("tok-secret"));

    app.bus.emit(Event::Reload);
    until("notifystop", || fake.calls("msg/notifystop").pop()).await;
}

#[tokio::test]
async fn a_pin_belongs_to_its_code() {
    let fake = Fake::start().await;
    let app = fake.app();
    let block = again(&app);
    let console = Console::open(&app, &block).await;
    let pin = async |body: &str| console.status("POST", "login/pin", body).await;
    assert_eq!(pin(r#"{"pin":"1234","generation":0}"#).await, 409, "no PIN is wanted");

    fake.status("expired");
    for _ in 0..200 {
        fake.status("need_verifycode");
    }
    assert_eq!(console.status("POST", "login", "").await, 200);
    let wanted = login_state(&block, "pin_required").await;
    assert_eq!(wanted["generation"], 2);
    for bad in [
        "",
        "[]",
        r#"{"pin":1234,"generation":2}"#,
        r#"{"pin":"1234","generation":"2"}"#,
        r#"{"pin":"1234"}"#,
        r#"{"pin":"1234","generation":2,"more":1}"#,
    ] {
        assert_eq!(pin(bad).await, 400, "{bad}");
    }
    for bad in [
        r#"{"pin":"12a4","generation":2}"#,
        r#"{"pin":"","generation":2}"#,
        r#"{"pin":"1234567890123","generation":2}"#,
        r#"{"pin":"1234","generation":1}"#,
        r#"{"pin":"1234","generation":-1}"#,
    ] {
        assert_eq!(pin(bad).await, 409, "{bad}");
    }
    assert_eq!(pin(r#"{"pin":"1234","generation":2}"#).await, 200);
    let polls = || fake.calls("get_qrcode_status");
    until("PIN", || polls().into_iter().find(|c| c.query == "qrcode=code-2&verify_code=1234")).await;
}

#[tokio::test]
async fn the_console_needs_the_owner() {
    let fake = Fake::start().await;
    let app = fake.app();
    let block = again(&app);
    let mut console = Console::open(&app, &block).await;
    console.csrf.clear();
    assert_eq!(console.status("POST", "login", "").await, 403);
    console.cookie.clear();
    for (method, path) in [("GET", "qr?generation=1"), ("POST", "login"), ("POST", "login/pin")] {
        assert_eq!(console.status(method, path, "").await, 401, "{path}");
    }
    assert!(fake.calls("get_bot_qrcode").is_empty());
}

#[tokio::test]
async fn three_codes_and_no_more() {
    let fake = Fake::start().await;
    let app = fake.app();
    let block = again(&app);
    for end in ["expired", "verify_code_blocked", "expired"] {
        fake.status(end);
    }
    block.clone().start_login(&app).unwrap();
    let end = login_state(&block, "refresh_failed").await;
    assert_eq!(end, json!({"state": "refresh_failed", "generation": 3, "has_qr": false, "can_start": true}));
    assert_eq!(fake.calls("get_bot_qrcode").len(), 3);
}

#[tokio::test]
async fn only_known_hosts_and_complete_answers_bind() {
    let fake = Fake::start().await;
    let app = fake.app();
    let block = again(&app);
    let full = json!({"status": "confirmed", "bot_token": "t", "ilink_bot_id": "bot", "ilink_user_id": "me"});
    let without = |key: &str| {
        let mut body = full.clone();
        body[key] = Value::Null;
        body
    };
    let mut foreign = full.clone();
    foreign["baseurl"] = json!("https://weixin.qq.com.evil.example");
    let redirect = json!({"status": "scaned_but_redirect", "redirect_host": "evil.example"});
    for bad in [without("bot_token"), without("ilink_bot_id"), without("ilink_user_id"), foreign, redirect] {
        fake.then("get_qrcode_status", 200, bad);
        block.clone().start_login(&app).unwrap();
        login_state(&block, "error").await;
        assert!(matches!(block.account(), Account::None));
    }
    let own = fake.url.trim_start_matches("http://");
    fake.then("get_qrcode_status", 200, json!({"status": "scaned_but_redirect", "redirect_host": own}));
    fake.then("get_qrcode_status", 200, full);
    block.clone().start_login(&app).unwrap();
    login_state(&block, "confirmed").await;
}

#[tokio::test]
async fn another_account_does_not_take_over() {
    let fake = Fake::start().await;
    let (app, _) = fake.bound_app();
    binding::set_ended(&app, "wechat").unwrap();
    let block = again(&app);
    block.clone().start(app.clone()).await.unwrap();
    fake.confirm_as("someone");
    block.clone().start_login(&app).unwrap();
    login_state(&block, "error").await;
    assert_eq!(block.owner_id().as_deref(), Some("me"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fake.calls("getupdates").is_empty() && fake.calls("msg/notifystart").is_empty());

    fake.confirm_as("me");
    block.clone().start_login(&app).unwrap();
    login_state(&block, "confirmed").await;
    until("polling", || fake.calls("getupdates").pop()).await;
}

#[tokio::test]
async fn an_ended_session_stays_ended() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    fake.then("getupdates", 200, json!({"ret": 0, "errcode": -14}));
    block.clone().start(app.clone()).await.unwrap();
    login_state(&block, "reconnect").await;
    let polls = fake.calls("getupdates").len();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!((fake.calls("getupdates").len(), fake.calls("msg/notifystop").len()), (polls, 0));
    let health = block.health(&app, false);
    assert_eq!((&health["state"], &health["online"]), (&json!("disconnected"), &json!(false)));
    assert!(health["next_step"].as_str().unwrap().contains("https://crabwire.example.com/connections/wechat"));

    let restarted = again(&app);
    assert_eq!(restarted.login.json(true)["state"], "reconnect");
    restarted.clone().start(app.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.calls("getupdates").len(), polls);
}

#[tokio::test]
async fn http_401_while_sending_ends_the_session() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    fake.then("sendmessage", 401, json!({}));
    let e = block.send_text(&app, &fake.binding(), "ctx", "x").await.unwrap_err();
    assert!(!e.message.contains("tok-secret"));
    assert_eq!(block.login.json(true)["state"], "reconnect");
    assert!(block.route_to(&app, "me", "bot/1").is_err());
}

#[tokio::test]
async fn a_busy_server_is_asked_once_more() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    fake.then("sendmessage", 429, json!({}));
    let id = block.send_text(&app, &fake.binding(), "ctx", "x").await.unwrap();
    let ids: Vec<_> = fake.calls("sendmessage").iter().map(|c| c.body["msg"]["client_id"].clone()).collect();
    assert_eq!(ids, [json!(id), json!(id)]);
    fake.then("sendmessage", 200, json!({"ret": 7, "errmsg": "text of the provider"}));
    let e = block.send_text(&app, &fake.binding(), "ctx", "x").await.unwrap_err();
    assert!(!e.message.contains("provider") && fake.calls("sendmessage").len() == 3);
}

#[tokio::test]
async fn media_without_words_gets_one_hint() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    let picture = message(json!("p1"), json!({"type": 2}));
    fake.updates(json!([picture]));
    fake.updates(json!([picture, words(json!("m2"), "words")]));
    block.start(app.clone()).await.unwrap();
    assert_eq!(received(&app, 1).await.len(), 1);
    let sent = fake.calls("sendmessage");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["msg"]["item_list"][0]["text_item"]["text"], "Send text to continue in WeChat.");
}

#[tokio::test]
async fn repeated_messages_arrive_once() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    fake.updates(json!([words(json!(7), "one")]));
    fake.updates(json!([words(json!(7), "one"), words(json!(8), "two")]));
    block.start(app.clone()).await.unwrap();
    received(&app, 2).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(inbox(&app).await.len(), 2);
}

#[tokio::test]
async fn answers_need_a_recent_message_of_the_owner() {
    let fake = Fake::start().await;
    let (app, block) = fake.bound_app();
    fake.updates(json!([words(json!(1), "question")]));
    block.clone().start(app.clone()).await.unwrap();
    let item = received(&app, 1).await.remove(0);
    let e = block.route_to(&app, "stranger", "bot/1").err().unwrap();
    assert!(e.message.contains("connected owner"));

    let codex = Caller { agent: "codex".into(), ..claude() };
    let args = json!({"ref": item["handle"], "text": "x"});
    let e = block.call_tool(&app, &codex, "wechat_reply", args).await.unwrap_err();
    assert_eq!(e.message, "You can reply only to conversations in your own inbox.");

    app.store.with(|c| Ok(c.execute("UPDATE wechat_contexts SET at=at-86401", [])?)).unwrap();
    let e = reply(&block, &app, &item, "late").await.unwrap_err();
    assert!(e.message.starts_with("Reply to a recent message from the WeChat owner"));
    assert!(fake.calls("sendmessage").is_empty());
}

#[tokio::test]
async fn an_unreadable_binding_blocks_the_sign_in() {
    let fake = Fake::start().await;
    let (app, _) = fake.bound_app();
    app.store.with(|c| Ok(c.execute("UPDATE wechat_bindings SET sealed=x'00'", [])?)).unwrap();
    let block = again(&app);
    let setup = &block.health(&app, true)["setup"];
    assert_eq!((&setup["login"]["state"], &setup["login"]["can_start"]), (&json!("error"), &json!(false)));
    let console = Console::open(&app, &block).await;
    assert_eq!(console.status("POST", "login", "").await, 409);
}

#[test]
fn settings_of_other_chats_are_refused() {
    let app = App::for_tests(test_config(json!({})));
    let make = |raw: Value| create(&app, BlockCfg { name: "wechat".into(), kind: "wechat".into(), raw });
    for key in REFUSED {
        let e = make(json!({key: ["x"]})).err().unwrap();
        assert!(e.message.contains(&format!("blocks.wechat.{key}")), "{}", e.message);
    }
    assert!(make(json!({"project": 1})).is_err());
    let off = make(json!({"connect": false})).unwrap();
    assert_eq!(off.setup()["login"]["can_start"], false);
}
