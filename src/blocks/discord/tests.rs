//! The whole block against a local Discord: a REST server that records calls, and a scripted gateway.

use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{chat::ports::fake::Fake as Core, notices},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method as Verb, StatusCode, Uri},
};
use futures::{SinkExt, StreamExt};
use std::collections::VecDeque;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_async,
    tungstenite::{Message as Frame, protocol::CloseFrame},
};

const BOT: &str = "900";
const APP_ID: &str = "901";
const OWNER: &str = "1";
const GUILD: &str = "10";
const CHANNEL: &str = "20";

fn token(tail: &str) -> String {
    format!("{}.abcdef.{tail:x>40}", "a".repeat(20))
}

type Call = (String, String, Value);

#[derive(Default)]
struct Server {
    calls: Mutex<Vec<Call>>,
    /// Answers by `METHOD path`. The last one stays.
    answers: Mutex<HashMap<String, VecDeque<(u16, Value)>>>,
    /// Paths that wait until told to go on.
    gates: Mutex<HashMap<String, Arc<Notify>>>,
    gateway: Mutex<String>,
    ids: Mutex<u64>,
}

impl Server {
    fn answer(&self, call: &str, answers: &[(u16, Value)]) {
        lock(&self.answers).insert(call.into(), answers.iter().cloned().collect());
    }
    fn gate(&self, path: &str) -> Arc<Notify> {
        lock(&self.gates).entry(path.into()).or_default().clone()
    }
    fn calls(&self, start: &str) -> Vec<Call> {
        let hit = |c: &&Call| format!("{} {}", c.0, c.1).starts_with(start);
        lock(&self.calls).iter().filter(hit).cloned().collect()
    }
    fn next_id(&self) -> String {
        let mut id = lock(&self.ids);
        *id += 1;
        (*id + 100_000).to_string()
    }

    fn usual(&self, call: &str) -> (u16, Value) {
        let parts: Vec<&str> = call.split(['/', ' ', '?']).filter(|p| !p.is_empty()).collect();
        let body = match parts.as_slice() {
            ["GET", "gateway", "bot"] => json!({"url": *lock(&self.gateway)}),
            ["GET", "users", "@me"] => json!({"id": BOT, "username": "crabwire", "avatar": "abc"}),
            ["GET", "oauth2", ..] => json!({"id": APP_ID, "owner": {"id": OWNER}}),
            ["POST", "users", "@me", "channels"] => json!({"id": "5000", "type": 1}),
            ["GET", "channels", _, "webhooks"] => json!([{"id": "8", "token": "x", "user": {"id": "77"}}]),
            ["POST", "channels", _, "webhooks"] => json!({"id": "700", "token": "hook-token", "user": {"id": BOT}}),
            ["POST", "channels", at, "messages", root, "threads"] => {
                json!({"id": root, "type": 11, "parent_id": at, "guild_id": GUILD, "name": "t"})
            }
            ["POST", "channels", _, "messages"] | ["POST", "webhooks", ..] => json!({"id": self.next_id()}),
            ["GET", "channels", ..] => return (404, json!({"code": 10003})),
            _ => json!({}),
        };
        (200, body)
    }
}

async fn serve(State(server): State<Arc<Server>>, method: Verb, uri: Uri, body: Bytes) -> (StatusCode, Json<Value>) {
    let (path, call) = (uri.to_string(), format!("{method} {uri}"));
    let body = serde_json::from_slice(&body).unwrap_or_default();
    lock(&server.calls).push((method.to_string(), path.clone(), body));
    let gate = lock(&server.gates).get(&path).cloned();
    if let Some(gate) = gate {
        gate.notified().await;
        lock(&server.gates).remove(&path);
    }
    let set = {
        let mut answers = lock(&server.answers);
        answers.get_mut(&call).and_then(|a| if a.len() > 1 { a.pop_front() } else { a.front().cloned() })
    };
    let (status, body) = set.unwrap_or_else(|| server.usual(&call));
    (StatusCode::from_u16(status).unwrap(), Json(body))
}

/// One connection of the bot, seen from Discord.
struct Line(WebSocketStream<TcpStream>);

impl Line {
    async fn send(&mut self, value: Value) {
        self.0.send(Frame::text(value.to_string())).await.unwrap();
    }
    async fn hello(&mut self, interval: u64) {
        self.send(json!({"op": 10, "d": {"heartbeat_interval": interval}})).await;
    }
    async fn event(&mut self, seq: u64, kind: &str, data: Value) {
        self.send(json!({"op": 0, "s": seq, "t": kind, "d": data})).await;
    }
    /// The next message with this op; the others are skipped.
    async fn expect(&mut self, op: u64) -> Value {
        let read = async {
            loop {
                match self.0.next().await {
                    Some(Ok(Frame::Text(text))) => {
                        let value: Value = serde_json::from_str(&text).unwrap();
                        if value["op"] == op {
                            return value["d"].clone();
                        }
                    }
                    Some(Ok(_)) => {}
                    other => panic!("closed while waiting for op {op}: {other:?}"),
                }
            }
        };
        timeout(Duration::from_secs(10), read).await.expect("no message in time")
    }
    async fn close(mut self, code: u16) {
        self.0.close(Some(CloseFrame { code: code.into(), reason: "".into() })).await.unwrap();
        while let Some(Ok(_)) = self.0.next().await {}
    }
    /// Waits for the bot to close and returns its code.
    async fn closed(mut self) -> Option<u16> {
        let read = async {
            loop {
                match self.0.next().await {
                    Some(Ok(Frame::Close(frame))) => return frame.map(|f| f.code.into()),
                    Some(Ok(_)) => {}
                    _ => return None,
                }
            }
        };
        timeout(Duration::from_secs(10), read).await.expect("not closed in time")
    }
}

struct Bench {
    app: SharedApp,
    block: Arc<Discord>,
    server: Arc<Server>,
    lines: mpsc::UnboundedReceiver<Line>,
    _dir: tempfile::TempDir,
}

fn agent(slug: &str, name: &str) -> Target {
    Target {
        address: format!("agent:{slug}"),
        block: "agent".into(),
        kind: "agent".into(),
        id: slug.into(),
        name: name.into(),
        slugs: vec![slug.into()],
        persona: Some(json!({"id": slug, "avatar_file": null, "icon_url": null})),
        ..Target::default()
    }
}

/// Polls until the condition holds.
async fn until(what: &str, mut test: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if test() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

async fn bench(settings: Value) -> Bench {
    let server = Arc::new(Server::default());
    let rest = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", rest.local_addr().unwrap());
    let router = Router::new().fallback(serve).with_state(server.clone());
    tokio::spawn(async move { axum::serve(rest, router).await });

    let sockets = TcpListener::bind("127.0.0.1:0").await.unwrap();
    *lock(&server.gateway) = format!("ws://{}", sockets.local_addr().unwrap());
    let (tx, lines) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = sockets.accept().await {
            if let Ok(socket) = accept_async(stream).await {
                let _ = tx.send(Line(socket));
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut raw = json!({"use": "discord", "api_url": api, "agents": {"claude": "*"}});
    raw.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    let mut config = test_config(json!({"data_dir": dir.path(), "blocks": {"discord": raw}}));
    config.env.insert("DISCORD_BOT_TOKEN".into(), token("one"));
    let app = App::for_tests(config);
    *app.chat.fake.lock().unwrap() =
        Some(Core { targets: vec![agent("codex", "Discord Codex"), agent("claude", "Claude")], ..Core::default() });
    let block = create(&app, chat::block_cfg(&app, "discord").unwrap()).unwrap();
    Bench { app, block, server, lines, _dir: dir }
}

fn channels() -> Value {
    json!([{"id": CHANNEL, "type": 0, "name": "dev"}, {"id": "21", "type": 2, "name": "voice"},
           {"id": "22", "type": 15, "name": "asks"}])
}

fn guild(id: &str, owner: &str) -> Value {
    json!({"id": id, "name": format!("Guild {id}"), "owner_id": owner,
           "channels": if id == GUILD { channels() } else { json!([]) }})
}

fn said(id: u64, text: &str) -> Value {
    json!({"id": id.to_string(), "channel_id": CHANNEL, "guild_id": GUILD, "type": 0, "content": text,
           "author": {"id": OWNER, "username": "dana", "global_name": "Dana"}, "mentions": []})
}

fn asked(id: u64, text: &str) -> Value {
    said(id, &format!("<@{BOT}> {text}"))
}

impl Bench {
    async fn line(&mut self) -> Line {
        timeout(Duration::from_secs(10), self.lines.recv()).await.expect("no connection in time").unwrap()
    }
    /// Starts the block and brings one session up with one server. Its events have the numbers 1 and 2.
    async fn up(&mut self) -> Line {
        self.block.clone().start(self.app.clone()).await.unwrap();
        self.session("s1").await
    }
    async fn session(&mut self, id: &str) -> Line {
        let mut line = self.line().await;
        line.hello(60_000).await;
        line.expect(2).await;
        let resume = lock(&self.server.gateway).clone();
        line.event(
            1,
            "READY",
            json!({"session_id": id, "resume_gateway_url": resume, "guilds": [{"id": GUILD}],
            "user": {"id": BOT, "username": "crabwire-bot", "global_name": null}, "application": {"id": APP_ID}}),
        )
        .await;
        line.event(2, "GUILD_CREATE", guild(GUILD, OWNER)).await;
        let block = self.block.clone();
        until("bound", || block.guild_of("default").is_some() || block.guild_of("home").is_some()).await;
        line
    }
    fn core<T>(&self, f: impl FnOnce(&mut Core) -> T) -> T {
        f(self.app.chat.fake.lock().unwrap().as_mut().unwrap())
    }
    fn routed(&self) -> usize {
        self.core(|c| c.sent.len())
    }
    async fn wait_routed(&self, count: usize) {
        until("routed", || self.routed() >= count).await;
        assert_eq!(self.routed(), count);
    }
    fn origin(&self) -> Value {
        self.core(|c| c.sent.last().unwrap().origin.clone())
    }
    async fn answer(&self, text: &str) -> Result<Value> {
        let reply = Reply { text: text.into(), final_: true, ..Reply::default() };
        self.block.relay(&self.app, &self.origin(), reply, &Value::Null).await
    }
    async fn status(&self) -> Value {
        let out = self.block.call_tool(&self.app, &Caller::system("test"), "discord_status", json!({})).await;
        out.unwrap().structured
    }
    async fn hidden(&self, tool: &str, args: Value) -> Result<Value> {
        let out = self.block.call_tool(&self.app, &Caller::system("console"), tool, args).await;
        out.map(|o| o.structured)
    }
    fn notices(&self) -> Vec<Value> {
        notices::open(&self.app).unwrap()
    }
}

fn target() -> Value {
    json!({"spaces": {"default": {"default_target": "codex"}}})
}

// ---- Gateway ----

#[tokio::test]
async fn connects_and_reports_itself() {
    let mut b = bench(target()).await;
    b.block.clone().start(b.app.clone()).await.unwrap();
    let mut line = b.line().await;
    line.hello(60_000).await;
    let identify = line.expect(2).await;
    assert_eq!(identify["intents"], (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15));
    assert_eq!((&identify["token"], &identify["properties"]["browser"]), (&json!(token("one")), &json!("crabwire")));
    assert_eq!(b.status().await["connected"], false);
    line.event(
        1,
        "READY",
        json!({"session_id": "s", "guilds": [{"id": GUILD}], "user": {"id": BOT, "username": "x"},
        "application": {"id": APP_ID}}),
    )
    .await;
    line.event(2, "GUILD_CREATE", guild(GUILD, OWNER)).await;
    until("commands", || b.server.calls(&format!("POST /applications/{APP_ID}/commands")).len() == 3).await;
    until("bound", || b.block.guild_of("default").is_some()).await;

    let status = b.status().await;
    assert_eq!(
        (&status["platform"], &status["connected"], &status["missing"]),
        (&json!("discord"), &json!(true), &json!([]))
    );
    assert_eq!(status["spaces"]["default"]["owners"], 1);
    assert_eq!(status["setup"]["token_source"], "env");
    assert_eq!(status["discovered"]["application_owner_ids"], json!([OWNER]));
    let found = &status["discovered"]["guilds"][0];
    assert_eq!((&found["space"], &found["channels"][0]["name"]), (&json!("default"), &json!("asks")));
    assert!(!status.to_string().contains(&token("one")));
    let page = b.hidden("__connection", json!({})).await.unwrap();
    assert_eq!(
        (&page["state"], &page["details"]["guilds"][0]["channels"][1]["name"]),
        (&json!("connected"), &json!("dev"))
    );
}

#[tokio::test]
async fn heartbeats_use_the_received_and_resuming_the_processed_number() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    let gate = b.server.gate("/channels/777");
    b.server.answer("GET /channels/777", &[(200, json!({"id": "777", "type": 0, "guild_id": GUILD, "name": "slow"}))]);
    let mut slow = asked(3001, "one");
    slow["channel_id"] = "777".into();
    line.event(3, "MESSAGE_CREATE", slow.clone()).await;
    line.event(4, "MESSAGE_CREATE", asked(3002, "two")).await;
    until("handling", || !b.server.calls("GET /channels/777").is_empty()).await;
    line.send(json!({"op": 1})).await;
    assert_eq!(line.expect(1).await, 4);
    line.close(1006 - 6).await;

    let mut line = b.line().await;
    line.hello(60_000).await;
    let resume = line.expect(6).await;
    assert_eq!((&resume["session_id"], &resume["seq"]), (&json!("s1"), &json!(2)));
    line.event(3, "MESSAGE_CREATE", slow).await;
    line.event(4, "MESSAGE_CREATE", asked(3002, "two")).await;
    line.event(5, "RESUMED", json!({})).await;
    gate.notify_one();
    b.wait_routed(2).await;
    assert_eq!(b.server.calls("GET /channels/777").len(), 1, "replayed events are not handled twice");
}

#[tokio::test]
async fn a_full_queue_loses_nothing() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    let gate = b.server.gate("/channels/777");
    b.server.answer("GET /channels/777", &[(404, json!({}))]);
    let mut slow = asked(4000, "x");
    slow["channel_id"] = "777".into();
    line.event(3, "MESSAGE_CREATE", slow).await;
    until("handling", || !b.server.calls("GET /channels/777").is_empty()).await;
    let events: Vec<Value> = (0..24).map(|i| asked(4001 + i, "go")).collect();
    for (seq, event) in (4..).zip(&events) {
        line.event(seq, "MESSAGE_CREATE", event.clone()).await;
    }
    assert_eq!(line.closed().await, Some(4000));
    gate.notify_one();
    // Discord repeats everything after the number we name, as often as it takes.
    while b.routed() < events.len() {
        let mut line = b.line().await;
        line.hello(60_000).await;
        let from = line.expect(6).await["seq"].as_u64().unwrap();
        assert!(from >= 2);
        for (seq, event) in (4u64..).zip(&events).filter(|(seq, _)| *seq > from) {
            line.event(seq, "MESSAGE_CREATE", event.clone()).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(b.routed(), events.len());
}

#[tokio::test]
async fn invalid_sessions_resume_only_on_true() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    line.send(json!({"op": 9, "d": true})).await;
    let mut line = b.line().await;
    line.hello(60_000).await;
    line.expect(6).await;
    line.send(json!({"op": 9, "d": "true"})).await;
    let mut line = b.session("s2").await;
    line.send(json!({"op": 7})).await;
    let mut line = b.line().await;
    line.hello(60_000).await;
    assert_eq!(line.expect(6).await["session_id"], "s2");
    line.close(4009).await;
    b.session("s3").await.close(4007).await;
    b.session("s4").await;
}

#[tokio::test]
async fn a_silent_connection_is_replaced() {
    let mut b = bench(target()).await;
    b.block.clone().start(b.app.clone()).await.unwrap();
    let mut line = b.line().await;
    line.hello(40).await;
    line.expect(2).await;
    line.event(1, "READY", json!({"session_id": "s", "user": {"id": BOT}, "guilds": []})).await;
    for _ in 0..3 {
        line.expect(1).await;
        line.send(json!({"op": 11})).await;
    }
    line.expect(1).await;
    assert_eq!(line.closed().await, Some(4000));
    let mut line = b.line().await;
    line.hello(60_000).await;
    line.expect(6).await;
}

#[tokio::test]
async fn fatal_codes_stop_until_a_new_token() {
    let mut b = bench(target()).await;
    b.up().await.close(4014).await;
    until("stopped", || lock(&b.block.fatal).is_some()).await;
    let missing = b.status().await["missing"].to_string();
    assert!(missing.contains("Message Content Intent"), "{missing}");
    assert!(timeout(Duration::from_millis(300), b.lines.recv()).await.is_err(), "no new connection");

    b.hidden("__claimed", json!({})).await.unwrap();
    b.session("s2").await.close(4004).await;
    until("refused", || lock(&b.block.fatal).is_some()).await;
    let status = b.status().await;
    let missing = &status["missing"][0];
    assert_eq!(missing, "Replace the DISCORD_BOT_TOKEN credential for discord.");
    assert!(!status.to_string().contains("abcdef"));
    assert!(claims::has_open_link(&b.app, "DISCORD_BOT_TOKEN").unwrap(), "the owner gets a link for a new one");
    assert_eq!(messaging::owner_pending(&b.app).unwrap(), 1);

    claims::store_secret(&b.app, "DISCORD_BOT_TOKEN", &token("two")).unwrap();
    b.hidden("__claimed", json!({})).await.unwrap();
    let mut line = b.line().await;
    line.hello(60_000).await;
    assert_eq!(line.expect(2).await["token"], token("two").as_str());
    // News about the old token are no longer about ours.
    b.block.token_refused(&b.app, &token("one"));
    assert!(!chat::token_is_rejected(&b.app, &b.block.cfg).unwrap());
}

#[tokio::test]
async fn a_refused_token_never_reaches_the_gateway() {
    let mut b = bench(target()).await;
    b.server.answer("GET /gateway/bot", &[(401, json!({}))]);
    b.block.clone().start(b.app.clone()).await.unwrap();
    until("stopped", || *lock(&b.block.fatal) == Some(4004)).await;
    assert!(b.lines.try_recv().is_err());
    let health = b.block.health(&b.app, true);
    assert!(health["next_step"].as_str().unwrap().starts_with("Replace the DISCORD_BOT_TOKEN"));
}

#[tokio::test]
async fn a_failing_event_is_skipped_after_three_attempts() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    b.server.answer("GET /channels/778", &[(500, json!({}))]);
    let mut bad = asked(3001, "my secret plan");
    bad["channel_id"] = "778".into();
    line.event(3, "MESSAGE_CREATE", bad).await;
    until("attempts", || b.server.calls("GET /channels/778").len() == 3).await;
    let notice = b.notices().into_iter().find(|n| n["text"] == "Discord dispatch failed").unwrap();
    assert_eq!(
        (&notice["data"]["sequence"], &notice["data"]["message"]),
        (&json!("Gateway sequence 3"), &json!("3001"))
    );
    assert!(!notice.to_string().contains("secret"));
    line.event(4, "MESSAGE_CREATE", asked(3002, "next")).await;
    b.wait_routed(1).await;
    until("cleared", || b.notices().is_empty()).await;
}

// ---- Servers and spaces ----

#[tokio::test]
async fn the_auto_space_follows_ownership() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    let bound = |b: &Bench, to: Option<&str>| {
        let (block, to) = (b.block.clone(), to.map(str::to_string));
        async move { until("binding", || block.guild_of("default") == to).await }
    };
    line.event(3, "GUILD_DELETE", json!({"id": GUILD, "unavailable": true})).await;
    line.event(4, "GUILD_CREATE", guild("11", "555")).await;
    until("second", || lock(&b.block.cache).guilds.len() == 2).await;
    bound(&b, Some(GUILD)).await;
    line.event(5, "GUILD_CREATE", guild("12", OWNER)).await;
    bound(&b, None).await;
    assert!(b.status().await["missing"][0].as_str().unwrap().contains("spaces.default.guild_id"));
    line.event(6, "GUILD_DELETE", json!({"id": GUILD})).await;
    bound(&b, Some("12")).await;
    line.event(7, "GUILD_UPDATE", json!({"id": "12", "name": "x", "owner_id": "555"})).await;
    bound(&b, None).await;
    let missing = b.status().await["missing"][0].as_str().unwrap().to_string();
    assert!(missing.starts_with("Invite the bot to a server you own for space default: https://discord.com/oauth2"));
}

#[tokio::test]
async fn an_unassigned_server_gets_the_owner_one_hint() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    line.event(
        3,
        "GUILD_CREATE",
        json!({"id": "11", "name": "Other", "owner_id": "555",
        "channels": [{"id": "30", "type": 0, "name": "x"}]}),
    )
    .await;
    for id in 0..2 {
        let mut message = asked(3001 + id, "hello?");
        message["channel_id"] = "30".into();
        message["guild_id"] = "11".into();
        line.event(4 + id, "MESSAGE_CREATE", message).await;
    }
    line.event(6, "MESSAGE_CREATE", asked(3005, "go")).await;
    b.wait_routed(1).await;
    let hints = b.server.calls("POST /channels/5000/messages");
    assert_eq!(hints.len(), 1);
    let text = hints[0].2["content"].as_str().unwrap();
    assert!(text.contains("Other") && text.contains("\"11\"") && !text.contains("hello"), "{text}");
}

#[test]
fn invite_links() {
    let block = |raw: Value| {
        let app = App::for_tests(test_config(json!({})));
        create(&app, BlockCfg { name: "discord".into(), kind: "discord".into(), raw }).unwrap()
    };
    assert_eq!(block(json!({})).invite_url(), None);
    let all = [10, 11, 16, 26, 38, 35, 6, 29].iter().fold(0u64, |sum, bit| sum | 1 << bit);
    assert_eq!(
        block(json!({"application_id": "5", "spaces": {"a": {"guild_id": "7"}}})).invite_url().unwrap(),
        format!(
            "https://discord.com/oauth2/authorize?client_id=5&scope=bot&permissions={all}&guild_id=7&\
             disable_guild_select=true"
        )
    );
    let few = [10, 11, 16, 26, 38].iter().fold(0u64, |sum, bit| sum | 1 << bit);
    let off = json!({"application_id": "5", "threads": false, "personas": false, "ack_reaction": null});
    assert!(block(off).invite_url().unwrap().ends_with(&format!("permissions={few}")));
}

// ---- Messages ----

#[tokio::test]
async fn a_mention_is_answered_in_a_thread_as_the_agent() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    line.event(3, "MESSAGE_CREATE", asked(3001, "check the canary\nplease")).await;
    b.wait_routed(1).await;
    let sent = b.core(|c| c.sent[0].clone());
    assert!(sent.text.starts_with("Dana in Discord #dev asks: check the canary"), "{}", sent.text);
    assert_eq!(sent.extra["from"]["link"], format!("https://discord.com/channels/{GUILD}/{CHANNEL}/3001"));
    until("acknowledged", || {
        !b.server.calls(&format!("PUT /channels/{CHANNEL}/messages/3001/reactions/%F0%9F%91%80/@me")).is_empty()
    })
    .await;
    until("typing", || !b.server.calls(&format!("POST /channels/{CHANNEL}/typing")).is_empty()).await;

    let long = format!("{} {}", "a".repeat(1900), "b".repeat(900));
    let out = b.answer(&long).await.unwrap();
    assert_eq!((&out["channel"], &out["root"]), (&json!(CHANNEL), &json!("3001")));
    assert_eq!(out["message"].as_array().unwrap().len(), 2);
    let made = b.server.calls(&format!("POST /channels/{CHANNEL}/messages/3001/threads"));
    assert_eq!((made.len(), &made[0].2), (1, &json!({"name": "check the canary"})));
    assert_eq!(b.server.calls(&format!("PUT /channels/3001/thread-members/{OWNER}")).len(), 1);
    let posts = b.server.calls("POST /webhooks/700/hook-token?wait=true&thread_id=3001");
    assert_eq!(posts.len(), 2);
    let body = &posts[0].2;
    assert_eq!((&body["username"], &body["allowed_mentions"]), (&json!("crabwire Codex"), &json!({"parse": []})));
    assert_eq!(body["avatar_url"], "https://crabwire.example.com/avatars/codex.png");
    assert!(lock(&b.block.typing).is_empty());

    // A reply to the second part, in the thread, belongs to the same conversation.
    let mut reply = said(3010, "and now?");
    reply["channel_id"] = "3001".into();
    reply["message_reference"] = json!({"type": 0, "channel_id": "3001", "message_id": out["message"][1]});
    line.event(4, "MESSAGE_CREATE", reply).await;
    b.wait_routed(2).await;
    let origin = b.origin();
    assert_eq!(
        (&origin["root"], &origin["thread"], &origin["channel"]),
        (&json!("3001"), &json!("3001"), &json!(CHANNEL))
    );
}

#[tokio::test]
async fn our_own_posts_and_notes_by_discord_are_ignored() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    let with = |id: u64, key: &str, value: Value| {
        let mut m = asked(id, "x");
        m[key] = value;
        m
    };
    let own = with(3001, "author", json!({"id": BOT, "username": "x", "bot": true}));
    let mut webhook = with(3002, "application_id", APP_ID.into());
    webhook["webhook_id"] = "700".into();
    let ignored =
        [own, webhook, with(3003, "type", 7.into()), with(3004, "id", "0".into()), with(3005, "content", "".into())];
    let count = ignored.len() as u64;
    for (seq, event) in (3..).zip(ignored) {
        line.event(seq, "MESSAGE_CREATE", event).await;
    }
    // A reference into another channel is not a reply, and nobody else was addressed.
    let mut elsewhere = said(3006, "see there");
    elsewhere["message_reference"] = json!({"channel_id": "99", "message_id": "98"});
    line.event(3 + count, "MESSAGE_CREATE", elsewhere).await;
    line.event(4 + count, "MESSAGE_CREATE", asked(3007, "go")).await;
    b.wait_routed(1).await;
    assert_eq!(b.origin()["root"], "3007");
}

#[tokio::test]
async fn direct_messages_go_to_their_space_and_are_answered_by_the_bot() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    b.server.answer("GET /channels/60", &[(200, json!({"id": "60", "type": 1}))]);
    let dm = |id: u64, user: &str, text: &str| json!({"id": id.to_string(), "channel_id": "60", "content": text, "author": {"id": user, "username": user}});
    line.event(3, "MESSAGE_CREATE", dm(3001, "42", "let me in")).await;
    line.event(4, "MESSAGE_CREATE", dm(3002, OWNER, "hello")).await;
    b.wait_routed(1).await;
    assert_eq!(b.origin()["link"], "https://discord.com/channels/@me/60/3002");
    b.answer("hi").await.unwrap();
    let posts = b.server.calls("POST /channels/60/messages");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].2["message_reference"], json!({"message_id": "3002"}));
    assert_eq!(posts[0].2["username"], Value::Null);
    let users = b.status().await["discovered"]["dm_users"].clone();
    assert_eq!(users[0], json!({"id": "42", "name": "42"}));
}

// ---- Posting ----

#[tokio::test]
async fn without_the_webhook_permission_the_bot_posts() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    line.event(3, "MESSAGE_CREATE", asked(3001, "go")).await;
    b.wait_routed(1).await;
    b.server.answer(&format!("GET /channels/{CHANNEL}/webhooks"), &[(403, json!({"code": 50013})), (200, json!([]))]);
    b.answer("one").await.unwrap();
    assert_eq!(b.server.calls("POST /channels/3001/messages").len(), 1);
    let status = b.status().await;
    assert_eq!(status["personas"], "missing Manage Webhooks");
    assert!(
        status["missing"][0].as_str().unwrap().starts_with("Re-open the invite URL to grant Manage Webhooks: https")
    );
    // The webhook is gone the first time, and made again.
    b.server.answer(
        "POST /webhooks/700/hook-token?wait=true&thread_id=3001",
        &[(404, json!({})), (200, json!({"id": "9"}))],
    );
    assert_eq!(b.answer("two").await.unwrap()["message"], "9");
    assert_eq!(b.status().await.get("personas"), None);
    assert_eq!(b.server.calls(&format!("POST /channels/{CHANNEL}/webhooks")).len(), 2);
}

#[tokio::test]
async fn a_thread_that_somebody_else_made_is_used() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    line.event(3, "MESSAGE_CREATE", asked(3001, "")).await;
    b.wait_routed(1).await;
    let thread = json!({"id": "3001", "type": 11, "parent_id": CHANNEL, "guild_id": GUILD});
    b.server.answer("GET /channels/3001", &[(404, json!({})), (200, thread)]);
    let create = format!("POST /channels/{CHANNEL}/messages/3001/threads");
    b.server.answer(&create, &[(400, json!({"code": 160004}))]);
    b.answer("done").await.unwrap();
    assert_eq!(b.server.calls(&create)[0].2, json!({"name": "Reply to Dana"}));
    assert_eq!(b.server.calls("POST /webhooks/700/hook-token?wait=true&thread_id=3001").len(), 1);
}

#[tokio::test]
async fn posts_stay_in_their_space() {
    let mut b = bench(target()).await;
    let _line = b.up().await;
    let post = async |channel: &str, thread: &str| {
        let args = json!({"space": "default", "channel": channel, "text": "hi", "thread": thread, "persona": "claude"});
        b.block.call_tool(&b.app, &Caller::system("test"), "discord_post", args).await.map(|o| o.structured)
    };
    b.server.answer("GET /channels/31", &[(200, json!({"id": "31", "type": 0, "guild_id": "11"}))]);
    assert_eq!(post("31", "").await.unwrap_err().message, "The Discord channel does not belong to this space");
    b.server
        .answer("GET /channels/32", &[(200, json!({"id": "32", "type": 11, "parent_id": "31", "guild_id": GUILD}))]);
    assert!(post(CHANNEL, "32").await.unwrap_err().message.contains("does not belong to this channel"));
    assert!(post("general", "").await.unwrap_err().message.starts_with("channel must be a discord channel"));
    let refused = b.block.reply(&b.app, &Caller::system("test"), "default", Reply::default()).await;
    assert!(refused.unwrap_err().message.contains("a space alone is not enough"));
    let out = post(CHANNEL, "").await.unwrap();
    assert_eq!(out["message"], out["root"]);
    assert_eq!(b.server.calls("POST /webhooks/700/hook-token?wait=true")[0].2["username"], "Claude");
}

// ---- Commands ----

fn interaction(id: u64, user: &str, kind: u64, data: Value) -> Value {
    json!({"id": id.to_string(), "token": "tok.en", "type": kind, "channel_id": CHANNEL, "guild_id": GUILD,
           "member": {"nick": "D", "user": {"id": user, "username": "u"}}, "data": data})
}

#[tokio::test]
async fn slash_commands_answer_in_private() {
    let mut b = bench(target()).await;
    let mut line = b.up().await;
    let option = |value: &str| json!([{"name": "agent", "type": 3, "value": value, "focused": true}]);
    line.event(
        3,
        "INTERACTION_CREATE",
        interaction(3001, OWNER, 2, json!({"name": "use", "options": option("claude")})),
    )
    .await;
    line.event(4, "INTERACTION_CREATE", interaction(3002, "42", 2, json!({"name": "use", "options": option("codex")})))
        .await;
    line.event(5, "INTERACTION_CREATE", interaction(3003, OWNER, 4, json!({"name": "use", "options": option("cla")})))
        .await;
    line.event(6, "INTERACTION_CREATE", interaction(3004, "42", 4, json!({"name": "use", "options": option("")})))
        .await;
    line.event(7, "INTERACTION_CREATE", interaction(3005, OWNER, 2, json!({"name": "who"}))).await;
    let answer = |id: u64| b.server.calls(&format!("POST /interactions/{id}/tok.en/callback")).pop().map(|c| c.2);
    until("answers", || answer(3005).is_some()).await;
    let used = answer(3001).unwrap();
    assert_eq!((&used["type"], &used["data"]["flags"]), (&json!(4), &json!(64)));
    assert_eq!(used["data"]["content"], "Claude answers here now.");
    assert_eq!(answer(3002).unwrap()["data"]["content"], "Ask the owner to run this command here.");
    let names = json!([{"name": "default", "value": "default"}, {"name": "Claude", "value": "claude"}]);
    assert_eq!(answer(3003).unwrap(), json!({"type": 8, "data": {"choices": names}}));
    assert_eq!(answer(3004).unwrap()["data"]["choices"], json!([]));
    assert_eq!(answer(3005).unwrap()["data"]["content"], "Claude answers here.");
    assert_eq!(b.routed(), 0);
}

// ---- Tokens, avatar and identity ----

#[tokio::test]
async fn a_new_token_is_checked_first() {
    let b = bench(json!({})).await;
    let check = async |value: &str| {
        b.hidden("__check_claim", json!({"names": ["DISCORD_BOT_TOKEN"], "values": {"DISCORD_BOT_TOKEN": value}})).await
    };
    let e = check("no-token").await.unwrap_err();
    assert!(e.status == 400 && e.message.starts_with("Use a bot token"));
    assert!(check(&token("new")).await.is_ok());
    b.server.answer("GET /users/@me", &[(401, json!({})), (500, json!({}))]);
    assert_eq!(check(&token("bad")).await.unwrap_err().status, 400);
    assert!(!chat::token_is_rejected(&b.app, &b.block.cfg).unwrap());
    assert!(check(&token("new")).await.is_ok(), "an outage does not block a new token");
    let agent = Caller { auth: AuthKind::Key, ..Caller::system("x") };
    assert_eq!(b.block.call_tool(&b.app, &agent, "__claimed", json!({})).await.unwrap_err().status, 404);
}

#[tokio::test]
async fn the_configured_avatar_is_uploaded_once() {
    let mut b = bench(json!({"avatar": "face.png"})).await;
    let dir = b.app.cfg.data_dir().join("avatars");
    let line = b.up().await;
    until("missing file", || lock(&b.block.avatar).error.is_some()).await;
    assert_eq!(
        b.status().await["avatar"],
        json!({"file": "face.png", "applied": false, "error": "avatar file not found"})
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("face.png"), "pixels").unwrap();
    line.close(4009).await;
    let line = b.session("s2").await;
    until("applied", || lock(&b.block.avatar).applied).await;
    line.close(4009).await;
    let _line = b.session("s3").await;
    until("applied", || lock(&b.block.avatar).applied).await;
    let uploads = b.server.calls("PATCH /users/@me");
    assert_eq!((uploads.len(), &uploads[0].2), (1, &json!({"avatar": "data:image/png;base64,cGl4ZWxz"})));
}

#[tokio::test]
async fn the_owner_can_dress_the_bot() {
    let mut b = bench(target()).await;
    let set = async |b: &Bench, args: Value| b.hidden("__identity_set", args).await;
    assert_eq!(set(&b, json!({"name": "Helper"})).await.unwrap_err().code, "identity_unavailable");
    let _line = b.up().await;
    for bad in [
        json!({}),
        json!({"reset": true, "name": "ab"}),
        json!({"name": "a"}),
        json!({"post_every_agent": true}),
        json!({"space": "nope", "name": "ab"}),
        json!({"colour": 1}),
    ] {
        assert_eq!(set(&b, bad.clone()).await.unwrap_err().code, "invalid_identity", "{bad}");
    }
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend([0, 0, 2, 0, 0, 0, 2, 0]);
    let icon = crate::util::b64(&png);
    let member = format!("PATCH /guilds/{GUILD}/members/@me");
    b.server.answer(&member, &[(400, json!({"code": 50101}))]);
    let change = json!({"space": "default", "icon": icon});
    assert_eq!(set(&b, change.clone()).await.unwrap_err().code, "identity_not_saved");
    b.server.answer(&member, &[(403, json!({"code": 50013}))]);
    assert_eq!(set(&b, change).await.unwrap_err().code, "missing_permission");

    b.server.answer(&member, &[(400, json!({"code": 50101})), (200, json!({}))]);
    let change =
        json!({"space": "default", "name": "Helper", "icon": icon, "fallback": true, "post_every_agent": true});
    let out = set(&b, change).await.unwrap();
    let identity = &out["spaces"][0]["identity"];
    assert_eq!((&identity["name"], &identity["post_every_agent"]), (&json!("Helper"), &json!(true)));
    let url = identity["icon_url"].as_str().unwrap();
    assert!(regex::Regex::new(r"^/avatars/(?:crabwire|bot-[0-9a-f]{48})\.png$").unwrap().is_match(url), "{url}");
    assert_eq!(b.server.calls(&member).pop().unwrap().2, json!({"nick": "Helper"}));

    // Agents now post as the bot, whose picture only the webhook can show.
    let args = json!({"space": "default", "channel": CHANNEL, "text": "hi", "persona": "claude"});
    b.block.call_tool(&b.app, &Caller::system("test"), "discord_post", args.clone()).await.unwrap();
    let post = b.server.calls("POST /webhooks/700/hook-token").pop().unwrap().2;
    assert_eq!(post["username"], "Helper");
    assert!(post["avatar_url"].as_str().unwrap().starts_with(&format!("https://crabwire.example.com{url}?v=")));

    set(&b, json!({"space": "default", "reset": true})).await.unwrap();
    assert_eq!(b.server.calls(&member).pop().unwrap().2, json!({"nick": null, "avatar": null}));
    b.block.call_tool(&b.app, &Caller::system("test"), "discord_post", args).await.unwrap();
    assert_eq!(b.server.calls("POST /webhooks/700/hook-token").pop().unwrap().2["username"], "Claude");

    set(&b, json!({"name": "Helper"})).await.unwrap();
    set(&b, json!({"reset": true})).await.unwrap();
    let last = b.server.calls("PATCH /users/@me").pop().unwrap().2;
    assert_eq!(last, json!({"avatar": null, "username": "crabwire-bot"}));
}
