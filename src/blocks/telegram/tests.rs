//! The block against a Bot API served from this process.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{conversations, messaging},
    http::login::tests::{BASE, sign_in},
};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Request, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use std::collections::VecDeque;
use tower::ServiceExt;

const GROUP: i64 = -1001234;
const OWNER: i64 = 42;

fn token(n: u32) -> String {
    format!("{}:{}", 10_000 + n, "t".repeat(35))
}

#[derive(Debug, Clone)]
struct Call {
    token: String,
    method: String,
    body: Value,
    raw: Vec<u8>,
}

/// A Bot API that keeps every call. Updates stay until an offset confirms them, as at Telegram.
#[derive(Default)]
struct Api {
    calls: Mutex<Vec<Call>>,
    updates: Mutex<Vec<Value>>,
    /// Answers for the next calls of a method, before the usual one.
    scripted: Mutex<HashMap<String, VecDeque<(u16, Value)>>>,
    refused: Mutex<Vec<String>>,
    webhook: Mutex<String>,
    privacy: Mutex<bool>,
}

async fn serve(State(api): State<Arc<Api>>, uri: Uri, raw: Bytes) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("file/") {
        return b"jpeg".into_response();
    }
    let (token, method) = path.strip_prefix("bot").and_then(|p| p.split_once('/')).unwrap();
    let body: Value = serde_json::from_slice(&raw).unwrap_or_default();
    lock(&api.calls).push(Call { token: token.into(), method: method.into(), body: body.clone(), raw: raw.to_vec() });
    let (status, answer) = api.answer(token, method, &body);
    if method == "getUpdates" {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    (StatusCode::from_u16(status).unwrap(), axum::Json(answer)).into_response()
}

impl Api {
    fn answer(&self, token: &str, method: &str, body: &Value) -> (u16, Value) {
        let failure = |code: u16| (code, json!({"ok": false, "error_code": code, "description": "no"}));
        if lock(&self.refused).iter().any(|t| t == token) {
            return failure(401);
        }
        if let Some(answer) = lock(&self.scripted).get_mut(method).and_then(VecDeque::pop_front) {
            return answer;
        }
        let result = match method {
            "getMe" => {
                json!({"id": token.split(':').next().unwrap().parse::<i64>().unwrap(), "username": "crabwire_bot",
                              "first_name": "crabwire", "can_read_all_group_messages": !*lock(&self.privacy)})
            }
            "getWebhookInfo" => json!({"url": *lock(&self.webhook)}),
            "getUpdates" => {
                let mut updates = lock(&self.updates);
                let offset = body["offset"].as_i64().unwrap_or(0);
                updates.retain(|u| u["update_id"].as_i64().unwrap() >= offset);
                json!(*updates)
            }
            "getChat" => json!({"id": body["chat_id"], "title": "Team", "type": "supergroup"}),
            "sendMessage" => json!({"message_id": 500 + self.of("sendMessage").len()}),
            "getUserProfilePhotos" => json!({"photos": [[{"file_id": "s", "width": 1}, {"file_id": "l", "width": 9}]]}),
            "getFile" => json!({"file_path": format!("photos/{}.jpg", body["file_id"].as_str().unwrap())}),
            _ => json!(true),
        };
        (200, json!({"ok": true, "result": result}))
    }

    fn of(&self, method: &str) -> Vec<Call> {
        lock(&self.calls).iter().filter(|c| c.method == method).cloned().collect()
    }
    fn script(&self, method: &str, answers: impl IntoIterator<Item = (u16, Value)>) {
        lock(&self.scripted).entry(method.into()).or_default().extend(answers);
    }
    fn sent(&self) -> Vec<Value> {
        self.of("sendMessage").into_iter().map(|c| c.body).collect()
    }
}

fn conflict() -> (u16, Value) {
    (409, json!({"ok": false, "error_code": 409}))
}

struct Bench {
    app: SharedApp,
    api: Arc<Api>,
}

/// Waits until `f` answers.
async fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1000 {
        if let Some(found) = f() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing happened: {what}");
}

/// Settings of one space with an owner and a group.
fn home(more: Value) -> Value {
    let mut out = json!({"spaces": {"home": {"owner_ids": ["42"], "chats": [GROUP], "default_target": "codex"}}});
    for (key, value) in more.as_object().unwrap() {
        out[key] = value.clone();
    }
    out
}

async fn bench_with(root: Value, env: Option<String>) -> Bench {
    let api = Arc::new(Api::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(serve).with_state(api.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let mut root = root;
    root["blocks"]["telegram"]["api_url"] = url.into();
    let mut cfg = test_config(root);
    cfg.env.extend(env.map(|t| (TOKEN_ENV.to_string(), t)));
    Bench { app: App::for_tests(cfg), api }
}

async fn bench(settings: Value) -> Bench {
    bench_with(json!({"blocks": {"telegram": settings}}), Some(token(1))).await
}

async fn running(settings: Value) -> Bench {
    let b = bench(settings).await;
    b.start().await;
    until("connected", || b.block().health(&b.app, true)["online"].as_bool().filter(|on| *on)).await;
    b
}

impl Bench {
    fn block(&self) -> Arc<dyn Block> {
        self.app.block("telegram").unwrap().clone()
    }
    async fn start(&self) {
        self.block().start(self.app.clone()).await.unwrap();
    }
    async fn status(&self) -> Value {
        let who = Caller::system("console");
        self.block().call_tool(&self.app, &who, "telegram_status", json!({})).await.unwrap().structured
    }
    async fn state(&self, want: &str) -> Value {
        until(want, || Some(self.block().health(&self.app, true)).filter(|h| h["state"] == want)).await
    }

    /// Adds an update and waits until the block is past it.
    async fn update(&self, id: i64, message: Value) {
        lock(&self.api.updates).push(json!({"update_id": id, "message": message}));
        self.confirmed(id + 1).await;
    }
    async fn confirmed(&self, offset: i64) {
        let last = || self.api.of("getUpdates").last().and_then(|c| c.body["offset"].as_i64());
        until("update confirmed", || last().filter(|o| *o >= offset)).await;
    }
    async fn sends(&self, count: usize) -> Vec<Value> {
        until("messages sent", || Some(self.api.sent()).filter(|s| s.len() >= count)).await
    }

    fn conversations(&self) -> Vec<conversations::Conversation> {
        let mut found: Vec<_> = conversations::roots(&self.app).unwrap();
        found.retain(|c| c.origin["block"] == "telegram");
        found
    }
    async fn answer(&self, handle: &str, text: &str) -> Result<Value> {
        messaging::reply(&self.app, &agent("codex"), json!({"conversation": handle, "text": text})).await
    }
    fn audits(&self, action: &str) -> Vec<(String, String)> {
        let sql = "SELECT outcome, detail FROM audit WHERE action=?1";
        let read = |c: &rusqlite::Connection| {
            let mut q = c.prepare(sql)?;
            Ok(q.query_map([action], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
        };
        self.app.store.with(|c| read(c)).unwrap()
    }
}

fn agent(name: &str) -> Caller {
    let trust = Trust::OwnerAgent;
    Caller { agent: name.into(), label: name.into(), auth: AuthKind::Key, owner: false, trust, ..Caller::system("mcp") }
}

fn private(id: i64, text: &str) -> Value {
    json!({"message_id": id, "date": 1_700_000_000, "text": text, "chat": {"id": OWNER, "type": "private"},
           "from": {"id": OWNER, "is_bot": false, "first_name": "Ann"}})
}

fn group(id: i64, text: &str) -> Value {
    let mut m = private(id, text);
    m["chat"] = json!({"id": GROUP, "type": "supergroup", "title": "Team"});
    m
}

// ---- Settings ----

#[tokio::test]
async fn settings_are_checked() {
    let app = App::for_tests(test_config(json!({})));
    let build = |raw: Value| {
        build(&app, BlockCfg { name: "telegram".into(), kind: "telegram".into(), raw }).map(drop).map_err(|e| e.message)
    };
    build(json!({})).unwrap();
    build(home(json!({"dm_space": "home", "ack_reaction": null, "persona_prefix": false}))).unwrap();
    for (raw, key) in [
        (json!({"dm_space": "nowhere"}), "blocks.telegram.dm_space"),
        (json!({"ack_reaction": 1}), "blocks.telegram.ack_reaction"),
        (json!({"persona_prefix": "yes"}), "blocks.telegram.persona_prefix"),
        (json!({"spaces": {"a": {"chats": [5]}}}), "blocks.telegram.spaces.a.chats"),
        (json!({"spaces": {"a": {"chats": [-5]}, "b": {"chats": [-5]}}}), "blocks.telegram.spaces.b.chats"),
        (json!({"spaces": {"a": {"owner_ids": ["-5"]}}}), "blocks.telegram.spaces.a.owner_ids"),
    ] {
        let message = build(raw).unwrap_err();
        assert!(message.starts_with(key), "{message}");
    }
}

// ---- Connecting ----

#[tokio::test]
async fn connects_and_reports() {
    let b = running(home(json!({}))).await;
    until("group looked up", || b.api.of("getChat").pop()).await;
    let commands = until("menu", || b.api.of("setMyCommands").pop()).await.body;
    let names: Vec<_> = commands["commands"].as_array().unwrap().iter().map(|c| c["command"].clone()).collect();
    assert_eq!(names, ["use", "who", "agents"]);
    let poll = until("poll", || b.api.of("getUpdates").pop()).await;
    assert_eq!(poll.body, json!({"timeout": 50, "allowed_updates": ["message"]}));
    let status = b.status().await;
    assert_eq!((&status["connected"], &status["missing"]), (&json!(true), &json!([])));
    let setup = &status["setup"];
    assert_eq!(setup["add_to_group_url"], "https://t.me/crabwire_bot?startgroup=crabwire");
    assert_eq!(setup["bot"], json!({"id": 10_001, "username": "crabwire_bot", "name": "crabwire"}));
    assert_eq!((&setup["privacy_mode"], &setup["token_source"]), (&json!(false), &json!("env")));
    assert!(!status.to_string().contains(&token(1)));
}

#[tokio::test]
async fn nothing_connects_without_a_token_or_when_told_not_to() {
    let b = bench_with(json!({"blocks": {"telegram": {}}}), None).await;
    b.start().await;
    let status = b.status().await;
    let missing = status["missing"].as_array().unwrap();
    assert_eq!(missing[0], "no bot token: open the link from connect(what=\"telegram\")");
    let owner =
        "set blocks.telegram.spaces.default.owner_ids (DM the bot and look up your id with connect(what=\"telegram\"))";
    assert_eq!(missing[1], owner);
    let off = bench(home(json!({"connect": false}))).await;
    off.start().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(lock(&b.api.calls).is_empty() && lock(&off.api.calls).is_empty());
}

#[tokio::test]
async fn a_refused_token_waits_for_a_new_one() {
    let b = bench(home(json!({}))).await;
    lock(&b.api.refused).push(token(1));
    b.start().await;
    until("refusal", || b.audits("credential_rejected").pop()).await;
    assert_eq!(b.status().await["missing"][0], "Replace the TELEGRAM_BOT_TOKEN credential for telegram.");
    let notices = notices::open(&b.app).unwrap();
    let text = json!(notices).to_string();
    assert!(text.contains("https://crabwire.example.com/claim/") && !text.contains(&token(1)), "{text}");
    let calls = lock(&b.api.calls).len();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(lock(&b.api.calls).len(), calls, "polling stopped");

    claims::store_secret(&b.app, TOKEN_ENV, &token(2)).unwrap();
    b.state("connected").await;
    assert_eq!(b.status().await["missing"], json!([]));
    assert!(notices::open(&b.app).unwrap().is_empty());
    assert_eq!(b.api.of("getMe").last().unwrap().token, token(2));
}

#[tokio::test]
async fn a_late_refusal_of_the_old_token_is_ignored() {
    let b = bench(home(json!({}))).await;
    let cfg = b.block().cfg().clone();
    let block = Telegram::new(&b.app, cfg.clone()).unwrap();
    block.token_refused(&b.app, &token(7));
    assert!(!chat::token_is_rejected(&b.app, &cfg).unwrap());
    block.token_refused(&b.app, &token(1));
    assert!(chat::token_is_rejected(&b.app, &cfg).unwrap());
}

#[tokio::test]
async fn an_entered_token_is_tried_first() {
    let b = bench(home(json!({}))).await;
    let check = async |value: String| {
        let args = json!({"names": [TOKEN_ENV], "data": {}, "values": {TOKEN_ENV: value}});
        let who = Caller::system("console");
        b.block().call_tool(&b.app, &who, "__check_claim", args).await.map(drop).map_err(|e| (e.status, e.message))
    };
    assert!(check("nonsense".into()).await.unwrap_err().1.starts_with("Use a bot token"));
    assert!(lock(&b.api.calls).is_empty());
    check(token(3)).await.unwrap();
    b.api.script("getWebhookInfo", [(404, json!({})), (500, json!({}))]);
    check(token(3)).await.unwrap();
    let later = "Try the token link again when Telegram is available.";
    assert_eq!(check(token(3)).await.unwrap_err(), (400, later.into()));
    *lock(&b.api.webhook) = "https://other.example/hook".into();
    assert_eq!(check(token(3)).await.unwrap_err(), (400, status::IN_USE.into()));
    let outsider = b.block().call_tool(&b.app, &agent("codex"), "__check_claim", json!({})).await;
    assert_eq!(outsider.unwrap_err().status, 404);
}

// ---- Conflicts ----

#[tokio::test]
async fn three_conflicts_stop_polling_until_there_is_a_new_token() {
    let b = bench(home(json!({}))).await;
    let empty = || (200, json!({"ok": true, "result": []}));
    b.api.script("getUpdates", [conflict(), empty(), conflict(), empty(), conflict()]);
    b.start().await;
    b.state("in_use_elsewhere").await;
    assert_eq!(b.api.of("getUpdates").len(), 5);
    assert_eq!(b.audits("receiver_conflict"), [("refused".to_string(), "polling".to_string())]);
    let status = b.status().await;
    let text =
        format!("{} Open a new token link from connect(what=\"telegram\") and save the new token.", status::IN_USE);
    assert_eq!((&status["state"], &status["missing"]), (&json!("in_use_elsewhere"), &json!([text])));

    // The same token after a restart.
    let calls = lock(&b.api.calls).len();
    let again = Telegram::new(&b.app, b.block().cfg().clone()).unwrap();
    again.clone().start(b.app.clone()).await.unwrap();
    until("still stopped", || Some(()).filter(|()| status::state(&again, &b.app) == "in_use_elsewhere")).await;
    assert_eq!(lock(&b.api.calls).len(), calls);
    claims::store_secret(&b.app, TOKEN_ENV, &token(2)).unwrap();
    until("connected", || Some(()).filter(|()| status::state(&again, &b.app) == "connected")).await;
}

#[tokio::test]
async fn a_webhook_stops_at_once_and_is_left_alone() {
    let b = running(home(json!({}))).await;
    *lock(&b.api.webhook) = "https://other.example/hook".into();
    b.api.script("getUpdates", [conflict()]);
    b.state("in_use_elsewhere").await;
    assert_eq!(b.audits("receiver_conflict"), [("refused".to_string(), "webhook".to_string())]);
    assert!(lock(&b.api.calls).iter().all(|c| !matches!(c.method.as_str(), "deleteWebhook" | "setWebhook")));
}

// ---- Messages ----

#[tokio::test]
async fn a_direct_message_is_answered() {
    let b = running(home(json!({}))).await;
    b.update(10, private(7, "hello there")).await;
    let found = b.conversations();
    assert_eq!(found.len(), 1);
    let origin = &found[0].origin;
    assert_eq!((&origin["space"], &origin["channel"], &origin["root"]), (&json!("home"), &json!("42"), &json!("7")));
    let reaction = until("reaction", || b.api.of("setMessageReaction").pop()).await.body;
    let want = json!({"chat_id": 42, "message_id": 7, "reaction": [{"type": "emoji", "emoji": ACK}]});
    assert_eq!(reaction, want);
    until("typing", || b.api.of("sendChatAction").pop()).await;

    b.answer(&found[0].handle, "1 < 2 & \"3\"").await.unwrap();
    let sent = b.sends(1).await;
    assert_eq!(sent[0]["text"], "<b>Codex</b>\n1 &lt; 2 &amp; &quot;3&quot;");
    assert_eq!((&sent[0]["parse_mode"], &sent[0]["chat_id"]), (&json!("HTML"), &json!(42)));
    assert_eq!(sent[0]["reply_parameters"], json!({"message_id": 7, "allow_sending_without_reply": true}));
    assert_eq!(sent[0]["link_preview_options"], json!({"is_disabled": true}));
    // The same speaker again, without a name and without markup.
    b.answer(&found[0].handle, "a < b").await.unwrap();
    let sent = b.sends(2).await;
    assert_eq!((&sent[1]["text"], &sent[1]["parse_mode"]), (&json!("a < b"), &Value::Null));
}

#[tokio::test]
async fn an_answer_stops_the_typing_indicator() {
    let b = running(home(json!({}))).await;
    b.update(10, private(7, "hello there")).await;
    until("typing", || Some(()).filter(|()| b.api.of("sendChatAction").len() >= 2)).await;
    b.answer(&b.conversations()[0].handle, "done").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let count = b.api.of("sendChatAction").len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(b.api.of("sendChatAction").len(), count);
}

#[tokio::test]
async fn a_message_is_routed_once_and_the_offset_is_kept() {
    let b = running(home(json!({}))).await;
    b.update(10, private(7, "hello")).await;
    b.update(11, private(7, "hello")).await;
    assert_eq!(b.conversations().len(), 1);
    let next: i64 =
        b.app.store.with(|c| Ok(c.query_row("SELECT next FROM telegram_offsets", [], |r| r.get(0))?)).unwrap();
    assert_eq!(next, 12);
}

#[tokio::test]
async fn groups_need_the_bots_name() {
    let b = running(home(json!({}))).await;
    b.update(1, group(1, "/crabwire@OtherBot check")).await;
    let mut forwarded = group(2, "/crabwire check");
    forwarded["forward_origin"] = json!({"type": "user"});
    b.update(2, forwarded).await;
    b.update(3, group(3, "@crabwire_bot check")).await;
    assert!(b.conversations().is_empty());
    let mut caption = group(4, "");
    caption.as_object_mut().unwrap().remove("text");
    caption["caption"] = "\u{1F600} @crabwire_bot look".into();
    caption["caption_entities"] = json!([{"type": "mention", "offset": 3, "length": 13}]);
    b.update(4, caption).await;
    // Both belong to the conversation the owner has open here.
    assert_eq!(b.conversations()[0].origin["root"], "4");
    b.update(5, group(5, "/crabwire check")).await;
    assert_eq!(b.conversations()[0].origin["root"], "5");
}

#[tokio::test]
async fn a_message_that_keeps_failing_is_passed_over() {
    let b = running(home(json!({}))).await;
    let trigger = "CREATE TRIGGER broken BEFORE INSERT ON telegram_seen WHEN NEW.title='Bad'
                   BEGIN SELECT RAISE(ABORT, 'disk full'); END";
    b.app.store.with(|c| Ok(c.execute_batch(trigger)?)).unwrap();
    let mut bad = private(1, "never");
    bad["from"]["first_name"] = "Bad".into();
    lock(&b.api.updates).push(json!({"update_id": 2, "message": private(2, "next")}));
    b.update(1, bad).await;
    b.confirmed(3).await;
    let found = b.conversations();
    assert_eq!((found.len(), &found[0].origin["root"]), (1, &json!("2")));
}

#[tokio::test]
async fn commands_are_answered_in_the_chat() {
    let b = running(home(json!({}))).await;
    b.update(1, group(1, "/who@crabwire_bot")).await;
    let sent = b.sends(1).await;
    assert_eq!((&sent[0]["chat_id"], &sent[0]["reply_parameters"]["message_id"]), (&json!(GROUP), &json!(1)));
    assert!(sent[0]["text"].as_str().unwrap().to_lowercase().contains("codex"), "{sent:?}");
    assert!(sent[0]["parse_mode"].is_null() && b.conversations().is_empty());
}

#[tokio::test]
async fn answers_stay_in_their_topic() {
    let b = running(home(json!({}))).await;
    let mut created = group(5, "");
    created.as_object_mut().unwrap().remove("text");
    created["forum_topic_created"] = json!({"name": "Builds"});
    (created["message_thread_id"], created["is_topic_message"]) = (json!(5), json!(true));
    b.update(1, created.clone()).await;
    let mut m = group(9, "/crabwire check");
    (m["message_thread_id"], m["is_topic_message"]) = (json!(5), json!(true));
    m["reply_to_message"] = created;
    b.update(2, m).await;
    let c = b.conversations().remove(0);
    assert_eq!(c.origin["root"], "9");
    b.answer(&c.handle, "fine").await.unwrap();
    let sent = b.sends(1).await;
    assert_eq!((&sent[0]["message_thread_id"], &sent[0]["reply_parameters"]["message_id"]), (&json!(5), &json!(9)));
    let places = chat::transport(&b.app, "telegram").unwrap().places(&b.app);
    let topic = places.iter().find(|p| p.kind == "topic").unwrap();
    assert_eq!((topic.channel.as_str(), topic.name.as_str()), ("-1001234:5", "Builds"));
}

#[tokio::test]
async fn unknown_groups_are_listed_and_not_read() {
    let b = running(home(json!({}))).await;
    let mut m = group(1, "/crabwire hello");
    m["chat"] = json!({"id": -77, "type": "group", "title": "New"});
    b.update(1, m).await;
    b.update(2, json!({"message_id": 2, "text": "x", "chat": {"id": -5, "type": "channel"}, "from": {"id": 1}})).await;
    assert!(b.conversations().is_empty());
    let seen = &b.status().await["setup"]["seen_chats"];
    assert_eq!(*seen, json!([{"id": -77, "title": "New", "type": "group"}]));
}

#[tokio::test]
async fn an_answer_to_a_deleted_message_fails_in_assist() {
    let b = running(home(json!({}))).await;
    b.update(10, private(7, "hello")).await;
    let handle = b.conversations()[0].handle.clone();
    conversations::update(&b.app, &handle, |c| c.origin["mode"] = "assist".into()).unwrap();
    let transport = chat::transport(&b.app, "telegram").unwrap();
    let out = |handle: Option<&str>| chat::Outbound {
        space: "home".into(),
        channel: "42".into(),
        root: Some("7".into()),
        text: "hi".into(),
        conversation: handle.map(Into::into),
        ..Default::default()
    };
    transport.post(&b.app, &out(Some(&handle))).await.unwrap();
    transport.post(&b.app, &out(None)).await.unwrap();
    let strict: Vec<_> =
        b.api.sent().iter().map(|s| s["reply_parameters"]["allow_sending_without_reply"].clone()).collect();
    assert_eq!(strict, [false, true]);
    b.api.script("sendMessage", [(400, json!({"ok": false, "error_code": 400}))]);
    let refused = transport.post(&b.app, &out(Some(&handle))).await.unwrap_err();
    assert_eq!((refused.status, refused.message.as_str()), (502, "API error 400"));
}

#[tokio::test]
async fn a_rate_limit_is_waited_for_once() {
    let b = running(home(json!({}))).await;
    let limited = || (429, json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 2}}));
    let transport = chat::transport(&b.app, "telegram").unwrap();
    let out = chat::Outbound { space: "home".into(), channel: "42".into(), text: "hi".into(), ..Default::default() };
    b.api.script("sendMessage", [limited()]);
    transport.post(&b.app, &out).await.unwrap();
    b.api.script("sendMessage", [limited(), limited()]);
    assert_eq!(transport.post(&b.app, &out).await.unwrap_err().message, "API error 429");
    assert_eq!(b.api.sent().len(), 4);
}

#[tokio::test]
async fn posts_stay_in_their_space() {
    let settings = home(json!({}));
    let b = running(settings).await;
    let post = async |space: &str, channel: String| {
        let args = json!({"space": space, "channel": channel, "text": "hi"});
        b.block().call_tool(&b.app, &Caller::system("console"), "telegram_post", args).await
    };
    let sent = post("home", GROUP.to_string()).await.unwrap().structured;
    assert_eq!(sent["channel"], GROUP.to_string());
    assert_eq!(b.api.sent()[0]["chat_id"], GROUP);
    assert!(post("other", GROUP.to_string()).await.unwrap_err().message.contains("does not belong"));
}

// ---- Steps left ----

#[tokio::test]
async fn privacy_mode_matters_where_the_bot_listens() {
    let settings = home(json!({}));
    let b = bench_with(json!({"blocks": {"telegram": settings}}), Some(token(1))).await;
    *lock(&b.api.privacy) = true;
    b.api.script("getChat", [(400, json!({"ok": false, "error_code": 400}))]);
    b.start().await;
    b.state("connected").await;
    until("group looked up", || b.api.of("getChat").pop()).await;
    let expected = json!([format!("add the bot to home chat {GROUP}")]);
    until("step", || Some(()).filter(|()| b.block().health(&b.app, true)["missing"] == expected)).await;
    b.app
        .store
        .with(|c| {
            let sql = "INSERT INTO mode_overrides (block, space, channel, mode, updated_at, updated_by) VALUES
                       ('telegram','home',?1,'watch',0,'')";
            Ok(c.execute(sql, [format!("{GROUP}:5")])?)
        })
        .unwrap();
    let missing = b.status().await["missing"].clone();
    assert!(missing[0].as_str().unwrap().starts_with("in @BotFather: /setprivacy"), "{missing}");
}

// ---- Console ----

async fn http(b: &Bench, method: &str, path: &str, cookie: &(String, String), body: Value) -> (u16, String) {
    let req = Request::builder().method(method).uri(path).header("cookie", &cookie.0).header("origin", BASE);
    let req = req.header("x-csrf-token", &cookie.1).header("content-type", "application/json");
    let req = req.header("host", "crabwire.example.com").body(axum::body::Body::from(body.to_string())).unwrap();
    let res = b.block().routes().unwrap().with_state(b.app.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.headers()["cache-control"], "no-store", "{path}");
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into())
}

#[tokio::test]
async fn the_console_shows_the_connection() {
    let b = running(home(json!({}))).await;
    b.update(1, private(1, "hello")).await;
    until("group looked up", || Some(()).filter(|()| lock_groups(&b))).await;
    let nobody = (String::new(), String::new());
    assert_eq!(http(&b, "GET", "/api/connections/telegram", &nobody, Value::Null).await.0, 401);
    let cookie = sign_in(&b.app).await;
    let (status, body) = http(&b, "GET", "/api/connections/telegram", &cookie, Value::Null).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((status, &body["state"]), (200, &json!("connected")));
    let details = &body["details"];
    assert_eq!((&details["bot_name"], &details["owner_ids"]), (&json!("crabwire"), &json!(["42"])));
    let chats = json!([
        {"id": GROUP.to_string(), "title": "Team", "type": "supergroup", "space": "home", "listen": "unlisted"},
        {"id": "42", "title": "Ann", "type": "private", "space": "home", "listen": "direct"},
    ]);
    assert_eq!(details["chats"], chats);
    assert_eq!(details["avatar"]["state"], "not_configured");
    let (status, picture) = http(&b, "GET", "/api/connections/telegram/avatar", &cookie, Value::Null).await;
    assert_eq!((status, picture.as_str()), (200, "jpeg"));
}

/// True once the group's title is known.
fn lock_groups(b: &Bench) -> bool {
    let places = chat::transport(&b.app, "telegram").unwrap().places(&b.app);
    places.iter().any(|p| p.name == "Team")
}

#[tokio::test]
async fn the_owner_changes_and_restores_the_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = json!({"data_dir": dir.path(), "blocks": {"telegram": home(json!({}))}});
    let b = bench_with(root, Some(token(1))).await;
    let cookie = sign_in(&b.app).await;
    let path = "/api/bot-identities/telegram";
    let change = async |body: Value| {
        let (status, body) = http(&b, "POST", path, &cookie, body).await;
        (status, serde_json::from_str::<Value>(&body).unwrap())
    };
    let (status, body) = change(json!({"name": "New"})).await;
    assert_eq!((status, &body["error"]), (404, &json!("identity_unavailable")));
    b.start().await;
    b.state("connected").await;
    for bad in [
        json!({}),
        json!({"reset": true, "name": "x"}),
        json!({"name": " "}),
        json!({"name": "x".repeat(65)}),
        json!({"space": "home", "name": "x"}),
        json!({"name": "x", "post_every_agent": true}),
    ] {
        let (status, body) = change(bad.clone()).await;
        assert_eq!((status, &body["error"]), (400, &json!("invalid_identity")), "{bad}");
    }
    assert_eq!(change(json!({"icon": "AAAA"})).await.1["error"], "invalid_icon");

    let icon = util::b64(picture::tests::png(64, 64));
    let (status, body) = change(json!({"name": "New", "icon": icon})).await;
    assert_eq!(
        (status, &body["identity"]["name"], &body["identity"]["overridden"]),
        (200, &json!("New"), &json!(true))
    );
    let url = body["identity"]["icon_url"].as_str().unwrap();
    let file = dir.path().join(url.trim_start_matches('/'));
    assert!(url.starts_with("/avatars/bot-") && file.exists());
    assert_eq!(b.api.of("setMyName")[0].body, json!({"name": "New"}));
    let upload = String::from_utf8_lossy(&b.api.of("setMyProfilePhoto")[0].raw).to_string();
    assert!(upload.contains("attach://p") && upload.contains("avatar.jpg"));

    let (_, body) = change(json!({"reset": true})).await;
    assert_eq!((&body["identity"]["name"], &body["identity"]["overridden"]), (&json!("crabwire"), &json!(false)));
    assert!(!file.exists() && b.api.of("removeMyProfilePhoto").len() == 1);
    assert_eq!((b.audits("bot_identity.set").len(), b.audits("bot_identity.reset").len()), (1, 1));
    b.api.script("setMyName", [(429, json!({})), (403, json!({}))]);
    let (status, body) = change(json!({"name": "New"})).await;
    assert_eq!((status, &body["error"]), (502, &json!("identity_not_saved")));
    assert_eq!(change(json!({"name": "New"})).await.0, 403);
}

#[tokio::test]
async fn the_configured_picture_is_uploaded_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("avatars")).unwrap();
    let root = json!({"data_dir": dir.path(), "blocks": {"telegram": home(json!({"avatar": "bot.png"}))}});
    let b = bench_with(root, Some(token(1))).await;
    let connect = async || {
        let block = Telegram::new(&b.app, b.block().cfg().clone()).unwrap();
        block.clone().start(b.app.clone()).await.unwrap();
        until("menu", || Some(()).filter(|()| lock(&block.link).groups.contains_key(&GROUP))).await;
        block.avatar(&b.app).unwrap()
    };
    assert_eq!(connect().await["error"], "avatar file not found");
    std::fs::write(dir.path().join("avatars/bot.png"), picture::tests::png(8, 8)).unwrap();
    let applied = json!({"file": "bot.png", "applied": true, "error": null});
    assert_eq!(connect().await, applied);
    assert_eq!(connect().await, applied);
    assert_eq!(b.api.of("setMyProfilePhoto").len(), 1);
}
