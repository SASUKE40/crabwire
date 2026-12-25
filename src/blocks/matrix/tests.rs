//! The block against a scripted homeserver.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{chat::ports::fake::Fake, claims, messaging::Inbound},
};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};

const BOT: &str = "@crabwire:m.example";
const OWNER: &str = "@dana:m.example";
const ROOM_A: &str = "!a:m.example";
const PRIVATE: &str = "!new:m.example";
const TOKEN: &str = "syt_first";

#[derive(Default)]
struct Home {
    /// `METHOD path` and body, without syncs.
    log: Mutex<Vec<(String, Value)>>,
    syncs: Mutex<VecDeque<Value>>,
    /// Queries of the syncs.
    asked: Mutex<Vec<String>>,
    more: Notify,
    accepts: Mutex<String>,
    encrypted: Mutex<HashSet<String>>,
    /// Answers for the next requests whose path contains the text.
    failures: Mutex<VecDeque<(&'static str, u16, Value)>>,
}

fn answer(status: u16, body: Value) -> Response {
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

async fn serve(State(home): State<Arc<Home>>, request: Request) -> Response {
    let auth = request.headers()["authorization"].to_str().unwrap().to_string();
    if auth != format!("Bearer {}", home.accepts.lock().unwrap()) {
        return answer(401, json!({"errcode": "M_UNKNOWN_TOKEN", "error": auth}));
    }
    let uri = request.uri().clone();
    let path = uri.path().trim_start_matches("/base/_matrix/client/v3").to_string();
    if path == "/sync" {
        home.asked.lock().unwrap().push(uri.query().unwrap_or_default().to_string());
        loop {
            let next = home.syncs.lock().unwrap().pop_front();
            match next {
                Some(batch) => return answer(if batch["errcode"].is_string() { 400 } else { 200 }, batch),
                None => home.more.notified().await,
            }
        }
    }
    let line = format!("{} {path}", request.method());
    let body = axum::body::to_bytes(request.into_body(), 1 << 20).await.unwrap();
    home.log.lock().unwrap().push((line, serde_json::from_slice(&body).unwrap_or_default()));
    let failure = {
        let mut failures = home.failures.lock().unwrap();
        let at = failures.iter().position(|(part, ..)| path.contains(part));
        at.and_then(|at| failures.remove(at))
    };
    if let Some((_, status, body)) = failure {
        return answer(status, body);
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["account", "whoami"] => answer(200, json!({"user_id": BOT})),
        ["createRoom"] => answer(200, json!({"room_id": PRIVATE})),
        ["rooms", _, "state", "m.room.member", _] => answer(200, json!({"membership": "invite"})),
        ["rooms", room, "state", "m.room.encryption"] => {
            let encrypted = home.encrypted.lock().unwrap().contains(*room);
            if encrypted { answer(200, json!({})) } else { answer(404, json!({"errcode": "M_NOT_FOUND"})) }
        }
        ["rooms", _, "joined_members"] => {
            let name = |n: &str| json!({"display_name": n});
            answer(200, json!({"joined": {BOT: name("Crab"), OWNER: name("Dana"), "@eve:m.example": name("Eve")}}))
        }
        ["rooms", _, "send", ..] => answer(200, json!({"event_id": format!("$sent{}", home.calls("/send/").len())})),
        _ => answer(200, json!({})),
    }
}

impl Home {
    fn push(&self, batch: Value) {
        self.syncs.lock().unwrap().push_back(batch);
        self.more.notify_one();
    }
    fn fail(&self, part: &'static str, status: u16, body: Value) {
        self.failures.lock().unwrap().push_back((part, status, body));
    }
    /// Logged requests whose line contains `part`.
    fn calls(&self, part: &str) -> Vec<(String, Value)> {
        self.log.lock().unwrap().iter().filter(|(line, _)| line.contains(part)).cloned().collect()
    }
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
    home: Arc<Home>,
    block: Arc<Matrix>,
}

async fn bench(settings: Value) -> Bench {
    let home = Arc::new(Home { accepts: Mutex::new(TOKEN.into()), ..Home::default() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new().fallback(serve).with_state(home.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let mut raw = json!({
        "use": "matrix", "homeserver": format!("http://127.0.0.1:{port}/base/"), "default_target": "claude",
        "agents": {"claude": "*"}, "spaces": {"home": {"owner_ids": [OWNER]}},
    });
    raw.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    let mut config = test_config(json!({"blocks": {"matrix": raw}}));
    config.env.insert("MATRIX_BOT_TOKEN".into(), TOKEN.into());
    let app = App::for_tests(config);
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
    let block = Arc::new(Matrix::new(chat::block_cfg(&app, "matrix").unwrap()).unwrap());
    chat::register(&app, block.clone());
    Bench { app, home, block }
}

impl Bench {
    async fn connect(&self) {
        self.block.clone().start(self.app.clone()).await.unwrap();
        self.home.push(json!({"next_batch": "s0"}));
        self.synced("s0").await;
    }
    async fn synced(&self, next: &str) {
        until(next, || self.block.live().memory.since.as_deref() == Some(next)).await;
    }
    async fn batch(&self, next: &str, rooms: Value) {
        self.home.push(json!({"next_batch": next, "rooms": rooms}));
        self.synced(next).await;
    }
    /// Delivers events of one room and waits until they are handled.
    async fn room(&self, next: &str, room: &str, events: Value) {
        self.batch(next, json!({"join": {room: {"timeline": {"events": events}}}})).await;
    }
    fn sent(&self) -> Vec<Inbound> {
        self.app.chat.fake.lock().unwrap().as_ref().unwrap().sent.clone()
    }
    async fn tool(&self, tool: &str, args: Value) -> Result<Value> {
        self.block.call_tool(&self.app, &Caller::system("test"), tool, args).await.map(|out| out.structured)
    }
    async fn post(&self, room: &str, thread: &str) -> Result<Value> {
        self.tool("matrix_post", json!({"space": "home", "channel": room, "text": "x", "thread": thread})).await
    }
}

fn message(id: &str, from: &str, body: &str) -> Value {
    json!({"type": "m.room.message", "event_id": id, "sender": from, "origin_server_ts": 1_700_000_000_000u64,
           "content": {"msgtype": "m.text", "body": body}})
}

fn in_thread(mut event: Value, root: &str) -> Value {
    event["content"]["m.relates_to"] = json!({"rel_type": "m.thread", "event_id": root});
    event
}

fn cfg(raw: Value) -> BlockCfg {
    BlockCfg { name: "matrix".into(), kind: "matrix".into(), raw }
}

#[test]
fn settings_are_checked() {
    let ok = "https://m.example";
    let refused = |raw: Value, key: &str| {
        let e = Matrix::new(cfg(raw)).err().unwrap_or_else(|| panic!("{key} was accepted"));
        assert!(e.message.contains(key), "{key}: {}", e.message);
    };
    refused(json!({}), "blocks.matrix.homeserver");
    for bad in
        ["http://m.example", "https://u:p@m.example", "https://m.example/?x", "ftp://localhost", "https://m.ex a"]
    {
        refused(json!({"homeserver": bad}), "blocks.matrix.homeserver");
    }
    refused(json!({"homeserver": ok, "project": "Not A Slug"}), "blocks.matrix.project");
    refused(json!({"homeserver": ok, "spaces": {"a": {"owner_ids": ["!room:x"]}}}), "spaces.a.owner_ids");
    refused(json!({"homeserver": ok, "spaces": {"a": {"rooms": ["#alias:x"]}}}), "spaces.a.rooms");
    refused(json!({"homeserver": ok, "spaces": {"a": {"rooms": ["!r:x"]}, "b": {"rooms": ["!r:x"]}}}), "listed twice");
    for good in ["http://localhost:8008", "http://127.0.0.1", "http://[::1]:1/", "https://m.example/base/"] {
        assert!(Matrix::new(cfg(json!({"homeserver": good}))).is_ok(), "{good}");
    }
}

#[test]
fn rooms_belong_to_spaces() {
    let space = |spaces: Value, room: &str| {
        let block = Matrix::new(cfg(json!({"homeserver": "https://m.example", "project": "web", "spaces": spaces})));
        block.unwrap().space_of(room).map(|s| (s.label.clone(), s.project.clone().unwrap()))
    };
    let found = |label: &str, project: &str| Some((label.to_string(), project.to_string()));
    let listed = json!({"a": {"rooms": ["!a:x"], "project": "own"}, "b": {}});
    assert_eq!(space(listed.clone(), "!a:x"), found("a", "own"));
    assert_eq!(space(listed, "!z:x"), found("b", "web"));
    assert_eq!(space(json!({"a": {}, "b": {}}), "!z:x"), None);
    assert_eq!(space(json!({}), "!z:x"), found("default", "web"));
}

#[test]
fn references_keep_the_port_of_the_server() {
    let block = Matrix::new(cfg(json!({"homeserver": "https://m.example"}))).unwrap();
    assert_eq!(block.split_ref("!a:host:8448:$root"), ("!a:host:8448".into(), Some("$root".into())));
    assert_eq!(block.split_ref("!a:host:8448"), ("!a:host:8448".into(), None));
}

#[test]
fn long_texts_fit_into_events() {
    let block = Matrix::new(cfg(json!({"homeserver": "https://m.example"}))).unwrap();
    let text = "日".repeat(16_000) + &"🦀".repeat(16_000);
    let parts = block.split(&text);
    assert!(parts.iter().all(|p| p.len() <= MAX_PART_BYTES), "{:?}", parts.iter().map(String::len).collect::<Vec<_>>());
    assert_eq!(parts.concat(), text);
    let short = edited("$e", "new");
    assert_eq!((&short["body"], &short["m.new_content"]["body"]), (&json!("* new"), &json!("new")));
    assert_eq!(short["m.relates_to"], json!({"rel_type": "m.replace", "event_id": "$e"}));
    assert_eq!(edited("$e", &"x".repeat(20_000))["body"], "* Message edited.");
}

#[tokio::test]
async fn a_message_is_answered_in_its_thread() {
    let b = bench(json!({})).await;
    b.connect().await;
    let event = in_thread(message("$q", OWNER, "Crab: is main green?"), "$root");
    let others = [message("$own", BOT, "Crab: mine"), message("$x", "@eve:m.example", "hm")];
    b.room("s1", ROOM_A, json!([event, others[0], others[1]])).await;
    b.room("s2", ROOM_A, json!([event])).await;

    let sent = b.sent();
    assert_eq!(sent.len(), 1, "once, and nothing for the bot's own or an unaddressed message");
    assert_eq!((sent[0].extra["raw_text"].as_str(), sent[0].to.as_str()), (Some("is main green?"), "agent:claude"));
    let origin = &sent[0].origin;
    assert_eq!([&origin["user_name"], &origin["channel"], &origin["root"]], ["Dana", ROOM_A, "$root"]);

    until("typing", || !b.home.calls("/typing/").is_empty()).await;
    let acks = b.home.calls("/send/m.reaction/");
    assert_eq!(acks[0].1["m.relates_to"], json!({"rel_type": "m.annotation", "event_id": "$q", "key": "👀"}));

    let reply = Reply { text: "Yes.".into(), final_: true, delivery: None, files: vec![] };
    let out = b.block.relay(&b.app, origin, reply, &json!({"agent": "claude"})).await.unwrap();
    assert_eq!(out["root"], "$root");
    assert!(b.block.live().typing.is_empty());
    let posts = b.home.calls("/send/m.room.message/");
    assert!(posts[0].1["body"].as_str().unwrap().ends_with("Yes."));
    assert_eq!(
        posts[0].1["m.relates_to"],
        json!({"rel_type": "m.thread", "event_id": "$root", "is_falling_back": true,
               "m.in_reply_to": {"event_id": "$q"}})
    );

    // The bot wrote in this thread, so nobody has to name it there.
    b.room("s3", ROOM_A, json!([in_thread(message("$q2", OWNER, "and staging?"), "$root")])).await;
    assert_eq!(b.sent()[1].origin["chat_kind"], "reply");
}

#[tokio::test]
async fn commands_are_answered_in_the_room() {
    let b = bench(json!({})).await;
    b.connect().await;
    b.room("s1", ROOM_A, json!([message("$q", OWNER, "Crab /agents")])).await;
    let posts = b.home.calls("/send/m.room.message/");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1["m.relates_to"], json!({"m.in_reply_to": {"event_id": "$q"}}));
    assert!(chat::find_post(&b.app, "matrix", "home", ROOM_A, "$sent1").unwrap().is_some());
}

#[tokio::test]
async fn the_place_in_the_sync_is_kept_and_can_expire() {
    let b = bench(json!({})).await;
    b.connect().await;
    b.home.push(json!({"errcode": "M_UNKNOWN_POS"}));
    b.home.push(json!({"next_batch": "n0"}));
    b.synced("n0").await;
    let asked = b.home.asked.lock().unwrap().clone();
    assert!(!asked[0].contains("since=") && asked[0].contains("timeout=0"));
    assert!(asked[1].contains("since=s0") && asked[1].contains("timeout=30000"));
    assert!(!asked[2].contains("since="));

    let again = Matrix::new(chat::block_cfg(&b.app, "matrix").unwrap()).unwrap();
    again.sign_in(&b.app, BOT).unwrap();
    assert_eq!(again.live().memory.since.as_deref(), Some("n0"));
    again.sign_in(&b.app, "@other:m.example").unwrap();
    assert_eq!(again.live().memory.since, None);
}

#[tokio::test]
async fn an_outage_loses_no_message() {
    let b = bench(json!({})).await;
    b.connect().await;
    b.home.fail("/joined_members", 502, json!({}));
    let batch = json!({"next_batch": "s1", "rooms": {"join": {ROOM_A: {"timeline": {
        "events": [message("$q", OWNER, "Crab: hello")]}}}}});
    b.home.push(batch.clone());
    until("the end of the first attempt", || !b.block.live().connected).await;
    assert!(b.sent().is_empty());
    b.home.push(batch);
    b.synced("s1").await;
    assert_eq!(b.sent().len(), 1);
    assert!(b.home.asked.lock().unwrap()[2].contains("since=s0"));
}

#[tokio::test]
async fn a_refused_token_is_reported_until_another_is_saved() {
    let b = bench(json!({})).await;
    *b.home.accepts.lock().unwrap() = "syt_second".into();
    b.block.clone().start(b.app.clone()).await.unwrap();
    until("a refusal", || b.block.missing(&b.app).unwrap().len() == 2).await;
    let status = b.tool("matrix_status", json!({})).await.unwrap();
    assert_eq!(status["missing"][1], "Replace the MATRIX_BOT_TOKEN credential for matrix.");
    assert_eq!((&status["connected"], &status["setup"]["bot_user_id"]), (&json!(false), &Value::Null));
    assert!(!status.to_string().contains(TOKEN));

    let check = |token: &str| json!({"names": [], "data": {}, "values": {"MATRIX_BOT_TOKEN": token}});
    assert_eq!(b.tool("__check_claim", check("two words")).await.unwrap_err().status, 400);
    b.tool("__check_claim", check("syt_second")).await.unwrap();
    claims::store_secret(&b.app, "MATRIX_BOT_TOKEN", "syt_second").unwrap();
    b.home.push(json!({"next_batch": "s0"}));
    until("connection", || b.block.live().connected).await;
    assert_eq!(b.block.missing(&b.app).unwrap(), Vec::<String>::new());
    let health = b.block.health(&b.app, false);
    assert_eq!((&health["online"], &health["configured"], health.get("setup")), (&json!(true), &json!(true), None));
}

#[tokio::test]
async fn invitations_need_an_owner() {
    let b = bench(json!({})).await;
    b.connect().await;
    let invite = |by: &str| {
        let content = json!({"membership": "invite", "is_direct": true});
        let event = json!({"type": "m.room.member", "state_key": BOT, "sender": by, "content": content});
        json!({"invite_state": {"events": [event]}})
    };
    b.batch("s1", json!({"invite": {"!evil:x": invite("@eve:m.example"), "!dm:x": invite(OWNER)}})).await;
    let joins: Vec<String> = b.home.calls("/join/").into_iter().map(|(line, _)| line).collect();
    assert_eq!(joins, ["POST /join/!dm:x"]);

    b.room("s2", "!dm:x", json!([message("$d", OWNER, "hello")])).await;
    assert_eq!(b.sent()[0].origin["chat_kind"], "dm");
}

#[tokio::test]
async fn encrypted_rooms_are_explained_once_and_never_used() {
    let b = bench(json!({})).await;
    b.connect().await;
    let secret = json!({"type": "m.room.encrypted", "event_id": "$e", "sender": OWNER, "content": {}});
    b.room("s1", ROOM_A, json!([secret, message("$plain", OWNER, "Crab: read this")])).await;
    b.room("s2", ROOM_A, json!([secret, message("$later", OWNER, "Crab: and this")])).await;
    assert!(b.sent().is_empty());
    let posts = b.home.calls("/send/");
    assert_eq!(posts.len(), 1);
    assert!(posts[0].0.contains(PRIVATE));
    assert_eq!(posts[0].1, json!({"msgtype": "m.notice", "body": sync::ENCRYPTED}));
    let made = b.home.calls("/createRoom");
    assert_eq!(made[0].1, json!({"preset": "private_chat", "is_direct": true, "invite": [OWNER]}));

    b.home.encrypted.lock().unwrap().insert("!b:x".into());
    for room in [ROOM_A, "!b:x"] {
        assert_eq!(b.post(room, "").await.unwrap_err().message, sync::ENCRYPTED);
    }
}

#[tokio::test]
async fn posts_are_tried_again_with_the_same_transaction() {
    let b = bench(json!({"spaces": {"home": {"owner_ids": [OWNER], "rooms": [ROOM_A]}}})).await;
    b.home.fail("/send/", 502, json!({}));
    let out = b.post(ROOM_A, "$t").await.unwrap();
    assert_eq!([&out["message"], &out["root"]], ["$sent2", "$t"]);
    b.home.fail("/send/", 429, json!({"errcode": "M_LIMIT_EXCEEDED", "retry_after_ms": 5}));
    b.post(ROOM_A, "$t").await.unwrap();
    let lines: Vec<String> = b.home.calls("/send/").into_iter().map(|(line, _)| line).collect();
    assert_eq!((lines.len(), &lines[0], &lines[2]), (4, &lines[1], &lines[3]));
    assert_ne!(lines[0], lines[2]);

    b.home.fail("/send/", 403, json!({"errcode": "M_FORBIDDEN", "error": "secret detail"}));
    assert_eq!(b.post(ROOM_A, "$t").await.unwrap_err().message, "Matrix API error 403");
    assert_eq!(b.post("!other:x", "").await.unwrap_err().message, "Choose a Matrix room in this space.");
    assert_eq!(b.post(ROOM_A, "1234").await.unwrap_err().status, 400);
}

#[tokio::test]
async fn sent_messages_can_be_edited() {
    let b = bench(json!({})).await;
    b.block.edit(&b.app, "home", ROOM_A, "$e", "better").await.unwrap();
    assert_eq!(b.home.calls("/send/m.room.message/")[0].1["m.new_content"]["body"], "better");
}

#[tokio::test]
async fn a_disabled_connection_makes_no_calls() {
    let b = bench(json!({"connect": false})).await;
    b.block.clone().start(b.app.clone()).await.unwrap();
    assert_eq!(b.post(ROOM_A, "").await.unwrap_err().status, 409);
    assert!(b.home.log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn provisioning_gives_the_owner_a_link() {
    let b = bench(json!({})).await;
    let out = b.tool("matrix_provision", json!({})).await.unwrap();
    assert!(out["link"].as_str().unwrap().starts_with("https://crabwire.example.com/"));
    assert_eq!(out["setup"]["claim_pending"], true);
    let agent = Caller { owner: false, ..Caller::system("test") };
    assert_eq!(b.block.call_tool(&b.app, &agent, "matrix_provision", json!({})).await.unwrap_err().status, 403);
}
