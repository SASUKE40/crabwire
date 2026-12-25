//! The block against a scripted open platform.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{chat::ports::fake::Fake, messaging::Inbound},
    types::Target,
    util,
};
use aes::Aes256;
use axum::{
    Json,
    body::Body,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tower::ServiceExt;

const BOT: &str = "ou_bot";
const OWNER: &str = "ou_dana";
const GROUP: &str = "oc_team";
const DIRECT: &str = "oc_direct";
const KEY: &str = "encrypt key";
const TOKEN: &str = "verify me";

fn values() -> Value {
    json!({"app_id": "cli_app", "app_secret": "top secret", "verification_token": TOKEN, "encrypt_key": KEY})
}

#[derive(Default)]
struct Platform {
    /// `METHOD path?query` and body.
    log: Mutex<Vec<(String, Value)>>,
    /// Answers for the next requests whose path contains the text.
    failures: Mutex<VecDeque<(&'static str, u16, Value)>>,
}

impl Platform {
    fn calls(&self, part: &str) -> Vec<(String, Value)> {
        self.log.lock().unwrap().iter().filter(|(line, _)| line.contains(part)).cloned().collect()
    }
    fn fail(&self, part: &'static str, status: u16, body: Value) {
        self.failures.lock().unwrap().push_back((part, status, body));
    }
}

fn answer(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), [("x-ogw-ratelimit-reset", "0")], Json(body)).into_response()
}

async fn serve(State(platform): State<Arc<Platform>>, request: Request) -> Response {
    let path = request.uri().to_string().trim_start_matches("/open-apis/").to_string();
    let line = format!("{} {path}", request.method());
    let auth = request.headers().get("authorization").map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(request.into_body(), 1 << 20).await.unwrap();
    platform.log.lock().unwrap().push((line.clone(), serde_json::from_slice(&body).unwrap_or_default()));
    let failure = {
        let mut failures = platform.failures.lock().unwrap();
        let at = failures.iter().position(|(part, ..)| path.contains(part));
        at.and_then(|at| failures.remove(at))
    };
    if let Some((_, status, body)) = failure {
        return answer(status, body);
    }
    if path == "auth/v3/tenant_access_token/internal" {
        let number = platform.calls("tenant_access_token").len();
        return answer(200, json!({"code": 0, "tenant_access_token": format!("t-{number}"), "expire": 7200}));
    }
    assert!(auth.is_some_and(|a| a.starts_with("Bearer t-")), "{line} without a token");
    let data = match path.as_str() {
        "bot/v3/info" => return answer(200, json!({"code": 0, "bot": {"open_id": BOT, "app_name": "Crab"}})),
        "im/v1/messages/om_other" => json!({"items": [{"message_id": "om_other", "chat_id": "oc_else"}]}),
        "im/v1/messages/om_old" => {
            json!({"items": [{"message_id": "om_old", "chat_id": GROUP, "thread_id": "omt_old", "root_id": "om_first"}]})
        }
        _ => json!({"message_id": format!("om_sent{}", platform.log.lock().unwrap().len())}),
    };
    answer(200, json!({"code": 0, "data": data}))
}

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..1000 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

struct Bench {
    app: SharedApp,
    platform: Arc<Platform>,
    block: Arc<Lark>,
}

/// With saved credentials, not yet connected.
async fn bench(settings: Value) -> Bench {
    let platform = Arc::new(Platform::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new().fallback(serve).with_state(platform.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let mut raw = json!({
        "use": "lark", "api_url": format!("http://127.0.0.1:{port}"), "default_target": "claude",
        "agents": {"claude": "*"}, "spaces": {"home": {"owner_ids": [OWNER]}},
    });
    raw.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    let app = App::for_tests(test_config(json!({"blocks": {"lark": raw}})));
    let claude = Target {
        address: "agent:claude".into(),
        block: "agent".into(),
        kind: "agent".into(),
        id: "claude".into(),
        name: "Claude".into(),
        slugs: vec!["claude".into()],
        ..Target::default()
    };
    *app.chat.fake.lock().unwrap() = Some(Fake { targets: vec![claude], ..Fake::default() });
    let settings = Settings::read(chat::block_cfg(&app, "lark").unwrap()).unwrap();
    let block = Arc::new_cyclic(|me| Lark::new(settings, Memory::default(), me.clone()));
    chat::register(&app, block.clone());
    block.save(&app, &Caller::system("test"), &values()).unwrap();
    Bench { app, platform, block }
}

fn seal(event: &Value) -> String {
    let iv = [7u8; 16];
    let cipher = cbc::Encryptor::<Aes256>::new_from_slices(&Sha256::digest(KEY), &iv).unwrap();
    let data = cipher.encrypt_padded_vec_mut::<Pkcs7>(event.to_string().as_bytes());
    let sealed = base64::engine::general_purpose::STANDARD.encode([iv.as_slice(), &data].concat());
    json!({"encrypt": sealed}).to_string()
}

fn event(id: &str, message: Value) -> Value {
    let header = json!({"event_id": id, "event_type": "im.message.receive_v1", "token": TOKEN, "app_id": "cli_app"});
    let sender = json!({"sender_type": "user", "sender_id": {"open_id": OWNER}});
    json!({"schema": "2.0", "header": header, "event": {"sender": sender, "message": message}})
}

fn text(id: &str, chat: &str, body: &str) -> Value {
    json!({"message_id": id, "chat_id": chat, "chat_type": if chat == DIRECT { "p2p" } else { "group" },
           "create_time": "1700000000000", "message_type": "text", "content": json!({"text": body}).to_string(),
           "mentions": [{"key": "@_user_1", "id": {"open_id": BOT}, "name": "Crab"}]})
}

impl Bench {
    async fn connect(&self) {
        self.block.clone().start(self.app.clone()).await.unwrap();
        until("connection", || self.block.live().connected).await;
    }
    async fn request(&self, headers: &[(&str, String)], body: String) -> (u16, Value) {
        let mut request = Request::post("/lark/lark/events");
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let router = self.block.routes().unwrap().with_state(self.app.clone());
        let response = router.oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }
    /// Sends an event signed `age` seconds ago.
    async fn signed(&self, body: String, age: i64) -> u16 {
        let time = (util::now() as i64 - age).to_string();
        let signature = hex::encode(Sha256::digest(format!("{time}nonce{KEY}{body}")));
        let headers = [
            ("X-Lark-Request-Timestamp", time),
            ("X-Lark-Request-Nonce", "nonce".into()),
            ("X-Lark-Signature", signature),
        ];
        self.request(&headers, body).await.0
    }
    async fn deliver(&self, id: &str, message: Value) {
        assert_eq!(self.signed(seal(&event(id, message)), 0).await, 200);
    }
    fn sent(&self) -> Vec<Inbound> {
        self.app.chat.fake.lock().unwrap().as_ref().unwrap().sent.clone()
    }
    async fn tool(&self, tool: &str, args: Value) -> Result<Value> {
        self.block.call_tool(&self.app, &Caller::system("test"), tool, args).await.map(|out| out.structured)
    }
    async fn post(&self, chat: &str, thread: &str) -> Result<Value> {
        self.tool("lark_post", json!({"space": "home", "channel": chat, "text": "x", "thread": thread})).await
    }
    fn verified(&self) -> bool {
        self.block.memory().verified
    }
}

#[test]
fn settings_are_checked() {
    let read = |raw: Value| Settings::read(BlockCfg { name: "lark".into(), kind: "lark".into(), raw });
    let refused = |raw: Value, key: &str| {
        let e = read(raw).err().unwrap_or_else(|| panic!("{key} was accepted"));
        assert!(e.message.contains(key), "{key}: {}", e.message);
    };
    refused(json!({"domain": "other"}), "blocks.lark.domain");
    refused(json!({"dm_space": "b", "spaces": {"a": {}}}), "blocks.lark.dm_space");
    refused(json!({"spaces": {"a": {"owner_ids": ["oc_x"]}}}), "spaces.a.owner_ids");
    refused(json!({"spaces": {"a": {"chats": ["ou_x"]}}}), "spaces.a.chats");
    refused(json!({"spaces": {"a": {"chats": ["oc_x"]}, "b": {"chats": ["oc_x"]}}}), "listed twice");
    let feishu = read(json!({"domain": "feishu"})).unwrap();
    assert_eq!((feishu.base.as_str(), feishu.dm_space.as_str()), ("https://open.feishu.cn/", "default"));

    let settings = read(json!({"dm_space": "b", "spaces": {"a": {"chats": ["oc_x"]}, "b": {}}})).unwrap();
    let block = Arc::new_cyclic(|me| Lark::new(settings, Memory::default(), me.clone()));
    assert_eq!(block.space_of("oc_x").unwrap().label, "a");
    assert!(block.space_of("oc_y").is_none(), "with two spaces every group must be listed");
    assert_eq!(block.direct_space().unwrap().label, "b");
}

#[tokio::test]
async fn only_genuine_events_are_taken() {
    let b = bench(json!({})).await;
    let good = event("e1", text("om_1", GROUP, "hi"));
    let changed = |path: &str, value: Value| {
        let mut event = good.clone();
        *event.pointer_mut(path).unwrap() = value;
        seal(&event)
    };
    assert_eq!(b.request(&[], "{}".into()).await.0, 403, "not encrypted");
    assert_eq!(b.signed(good.to_string(), 0).await, 403, "signed but not encrypted");
    assert_eq!(b.request(&[], seal(&good)).await.0, 403, "not signed");
    let challenge = |token: &str| seal(&json!({"type": "url_verification", "token": token, "challenge": "c-1"}));
    assert_eq!(b.request(&[], challenge("wrong")).await.0, 403);
    assert!(!b.verified());
    assert_eq!(b.request(&[], challenge(TOKEN)).await, (200, json!({"challenge": "c-1"})));
    assert!(b.verified());

    assert_eq!(b.signed(seal(&good), 301).await, 403, "old");
    assert_eq!(b.signed(seal(&good), -301).await, 403, "from the future");
    let time = ("X-Lark-Request-Timestamp", (util::now() as i64).to_string());
    let forged = [time, ("X-Lark-Request-Nonce", "n".into()), ("X-Lark-Signature", "00".repeat(32))];
    assert_eq!(b.request(&forged, seal(&good)).await.0, 403);
    assert_eq!(b.signed(changed("/header/token", json!("wrong")), 0).await, 403);
    assert_eq!(b.signed(changed("/header/app_id", json!("cli_other")), 0).await, 403);
    assert_eq!(b.signed(changed("/header/event_id", json!("")), 0).await, 400);
    assert_eq!(b.signed(changed("/header/event_type", json!("im.chat.updated_v1")), 0).await, 200);
    assert_eq!(b.signed(seal(&good), 299).await, 200);
    assert_eq!(b.block.queue.capacity(), QUEUE - 1);
}

#[tokio::test]
async fn a_full_queue_asks_for_the_event_again() {
    let b = bench(json!({})).await;
    let send = |id: String| b.signed(seal(&event(&id, text("om_1", GROUP, "hi"))), 0);
    for n in 0..QUEUE {
        assert_eq!(send(format!("e{n}")).await, 200);
    }
    assert_eq!(send("late".into()).await, 503);
    assert_eq!(send("e0".into()).await, 200, "a known event needs no room");
    let mut waiting = b.block.waiting.lock().unwrap().take().unwrap();
    waiting.recv().await.unwrap();
    assert_eq!(send("late".into()).await, 200);
    assert_eq!(waiting.len(), QUEUE);
}

#[tokio::test]
async fn a_message_is_answered_as_a_reply() {
    let b = bench(json!({})).await;
    // Events that arrive before the bot knows its own id wait for it.
    b.deliver("e1", text("om_1", GROUP, "@_user_1 is main green, @_user_12?")).await;
    b.deliver("e1", text("om_1", GROUP, "@_user_1 is main green, @_user_12?")).await;
    b.connect().await;
    until("a message", || !b.sent().is_empty()).await;
    let first = b.sent()[0].clone();
    assert_eq!(
        (first.extra["raw_text"].as_str(), first.to.as_str()),
        (Some("is main green, @_user_12?"), "agent:claude")
    );
    until("a reaction", || !b.platform.calls("/reactions").is_empty()).await;
    assert_eq!(b.platform.calls("/reactions")[0].1, json!({"reaction_type": {"emoji_type": "OK"}}));

    let reply = |text: &str| Reply { text: text.into(), final_: true, delivery: None, files: vec![] };
    let from = json!({"agent": "claude"});
    b.block.relay(&b.app, &first.origin, reply("Yes."), &from).await.unwrap();
    let posts = b.platform.calls("/om_1/reply");
    assert_eq!(posts[0].1["reply_in_thread"], false);
    let content: Value = serde_json::from_str(posts[0].1["content"].as_str().unwrap()).unwrap();
    assert!(content["text"].as_str().unwrap().ends_with("Yes."));

    // Inside a thread the answer stays there.
    let mut inside = text("om_3", GROUP, "@_user_1 more");
    inside["thread_id"] = "omt_1".into();
    inside["root_id"] = "om_1".into();
    b.deliver("e2", inside).await;
    until("the second message", || b.sent().len() == 2).await;
    let second = b.sent()[1].clone();
    assert_eq!([&second.origin["thread"], &second.origin["root"]], ["om_1", "om_1"]);
    b.block.relay(&b.app, &second.origin, reply("Done."), &from).await.unwrap();
    assert_eq!(b.platform.calls("/om_3/reply")[0].1["reply_in_thread"], true);
    b.post(GROUP, "omt_1").await.unwrap();
    assert_eq!(b.platform.calls("/om_1/reply")[1].1["reply_in_thread"], true);

    // Without a mention, in the thread the post above named by its own id.
    let mut plain = text("om_4", GROUP, "thanks");
    plain["mentions"] = json!([]);
    plain["thread_id"] = "omt_1".into();
    plain["root_id"] = "om_1".into();
    b.deliver("e3", plain).await;
    until("the third message", || b.sent().len() == 3).await;
    assert_eq!(b.sent()[2].origin["chat_kind"], "reply");
}

#[tokio::test]
async fn direct_chats_show_the_owner_their_id() {
    let b = bench(json!({"spaces": {"home": {}}})).await;
    b.connect().await;
    b.deliver("e1", text("om_1", DIRECT, "hello")).await;
    until("the chat", || !b.block.memory().seen_chats.is_empty()).await;
    let status = b.tool("lark_status", json!({})).await.unwrap();
    assert_eq!(status["setup"]["seen_chats"], json!([{"id": DIRECT, "type": "p2p", "user_id": OWNER}]));
    assert_eq!([&status["setup"]["credentials_saved"], &status["setup"]["request_verified"]], [true, true]);
    assert_eq!(status["setup"]["request_url"], "https://crabwire.example.com/lark/lark/events");
    assert_eq!(status["missing"].as_array().unwrap().len(), 1);
    assert!(!status.to_string().contains("secret") && !status.to_string().contains(KEY));
    assert_eq!(b.block.direct(&b.app, "home", OWNER).await.unwrap().as_deref(), Some(DIRECT));
    b.post(DIRECT, "").await.unwrap();
}

#[tokio::test]
async fn posts_stay_in_the_chats_of_the_space() {
    let b = bench(json!({"spaces": {"home": {"owner_ids": [OWNER], "chats": [GROUP]}}})).await;
    b.post(GROUP, "").await.unwrap();
    let sent = b.platform.calls("receive_id_type=chat_id");
    assert_eq!(sent[0].1, json!({"receive_id": GROUP, "msg_type": "text", "content": sent[0].1["content"]}));
    assert_eq!(b.post("oc_else", "").await.unwrap_err().message, "Choose a Lark chat in this space.");
    assert_eq!(b.post(GROUP, "om_other").await.unwrap_err().status, 400);
    assert_eq!(b.post(GROUP, "omt_unknown").await.unwrap_err().status, 400);
    assert_eq!(b.post(GROUP, "123").await.unwrap_err().status, 400);
    b.post(GROUP, "om_old").await.unwrap();
    assert_eq!(b.platform.calls("/om_old/reply")[0].1["reply_in_thread"], true);
    b.block.edit(&b.app, "om_old", "better").await.unwrap();
    assert_eq!(b.platform.calls("PUT im/v1/messages/om_old")[0].1["msg_type"], "text");
}

#[tokio::test]
async fn limits_and_expired_tokens_are_handled() {
    let b = bench(json!({})).await;
    b.platform.fail("receive_id_type", 400, json!({"code": 99991663, "msg": "expired"}));
    b.platform.fail("receive_id_type", 200, json!({"code": 230020}));
    b.platform.fail("receive_id_type", 429, json!({}));
    b.post(GROUP, "").await.unwrap();
    assert_eq!((b.platform.calls("receive_id_type").len(), b.platform.calls("tenant_access_token").len()), (4, 2));
    for _ in 0..3 {
        b.platform.fail("receive_id_type", 400, json!({"code": 99991400}));
    }
    assert_eq!(b.post(GROUP, "").await.unwrap_err().message, "Lark API error 99991400");
    b.platform.fail("receive_id_type", 400, json!({"code": 230002, "msg": "private detail"}));
    assert_eq!(b.post(GROUP, "").await.unwrap_err().message, "Lark API error 230002");
}

#[tokio::test]
async fn new_credentials_start_over() {
    let b = bench(json!({})).await;
    b.platform.fail("tenant_access_token", 200, json!({"code": 10014, "msg": "app secret invalid"}));
    b.block.clone().start(b.app.clone()).await.unwrap();
    until("a refusal", || b.block.missing(&b.app)[0].starts_with("Lark refused")).await;
    b.block.remember(&b.app, |m| m.verified = true).unwrap();

    let save = |values: Value| save_credentials(&b.app, Some("lark"), values);
    let mut bad = values();
    bad["app_id"] = "app".into();
    assert_eq!(save(bad).await.unwrap_err().status, 400);
    assert_eq!(save(json!({"app_id": "cli_app"})).await.unwrap_err().status, 400);
    assert_eq!(save_credentials(&b.app, Some("other"), values()).await.unwrap_err().status, 404);
    save(values()).await.unwrap();
    let mut other = values();
    other["app_secret"] = "another".into();
    b.block.save(&b.app, &Caller::system("test"), &other).unwrap();
    until("connection", || b.block.live().connected).await;
    assert!(!b.verified());
    assert!(!format!("{:?}", b.app.store.kv_get(KV, "lark")).contains("another"));
    let agent = Caller { auth: AuthKind::Key, ..Caller::system("test") };
    assert_eq!(b.block.call_tool(&b.app, &agent, SAVE, values()).await.unwrap_err().status, 404);
}

#[tokio::test]
async fn without_credentials_or_connection_nothing_is_accepted() {
    let b = bench(json!({"connect": false})).await;
    assert_eq!(b.signed(seal(&event("e", text("om_1", GROUP, "hi"))), 0).await, 503);
    assert_eq!(b.post(GROUP, "").await.unwrap_err().status, 409);
    let b = bench(json!({})).await;
    claims::delete_secret(&b.app, "LARK_CREDENTIALS").unwrap();
    assert_eq!(b.signed(seal(&event("e", text("om_1", GROUP, "hi"))), 0).await, 503);
    let out = b.tool("lark_provision", json!({})).await.unwrap();
    assert_eq!(out["link"], "https://crabwire.example.com/connections/lark");
    assert_eq!(out["setup"]["credentials_saved"], false);
    let agent = Caller { owner: false, ..Caller::system("test") };
    let refused = b.block.call_tool(&b.app, &agent, "lark_provision", json!({})).await.unwrap_err();
    assert_eq!((refused.status, refused.message.as_str()), (403, "provisioning is the owner's"));
}

#[test]
fn rich_text_is_flattened() {
    let post = json!({"title": "Plan", "content": [
        [{"tag": "at", "user_id": "@_user_1"}, {"tag": "text", "text": " read "}, {"tag": "a", "text": "this", "href": "https://x"}],
        [{"tag": "img", "image_key": "k"}, {"tag": "text", "text": "today"}],
    ]});
    for content in [post.clone(), json!({"en_us": post})] {
        let mut message = text("om_1", GROUP, "");
        message["message_type"] = "post".into();
        message["content"] = content.to_string().into();
        message["parent_id"] = "om_0".into();
        let m = messages::read(&event("e", message)["event"], BOT).unwrap();
        assert_eq!((m.text.as_str(), m.mentioned), ("Plan\nread this\ntoday", true));
        assert_eq!((m.reply_to.as_deref(), m.seen.thread, m.at), (Some("om_0"), None, 1_700_000_000.0));
    }
    let mut bot = event("e", text("om_1", GROUP, "hi"));
    bot["event"]["sender"]["sender_type"] = "app".into();
    assert_eq!(messages::read(&bot["event"], BOT), None);
    let mut image = event("e", text("om_1", GROUP, "hi"));
    image["event"]["message"]["message_type"] = "image".into();
    assert_eq!(messages::read(&image["event"], BOT), None);
}
