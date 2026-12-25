//! The whole block against a stand-in for Slack that listens on a local port.

use super::{config::Identity, workspace::Live, *};
use crate::{
    app::App,
    config::test_config,
    core::{audit, claims, inbox, messaging, notices, projects},
};
use axum::{
    Form,
    body::{Body, Bytes},
    extract::{
        Request,
        ws::{Message, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use std::collections::HashMap;
use tower::ServiceExt;

const CHANNEL: &str = "C0000001";
const OTHER: &str = "C0000002";
const PRIVATE: &str = "G0000001";
const DM: &str = "D0000001";
const SITE: &str = "https://crabwire.example.com";

type Fields = HashMap<String, String>;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String, Fields)>>,
    /// Status and body that replace the usual answer of a method.
    answers: Mutex<HashMap<String, (u16, Value)>>,
    scopes: Mutex<String>,
    /// Requests to addresses other than the Web API: path, headers, body.
    hooks: Mutex<Vec<(String, HeaderMap, String)>>,
    hook_status: Mutex<u16>,
    /// Envelopes sent over the next WebSocket, and what came back.
    envelopes: Mutex<Vec<Value>>,
    acks: Mutex<Vec<Value>>,
    base: Mutex<String>,
}

impl Fake {
    async fn start() -> Arc<Self> {
        let fake = Arc::new(Self { hook_status: Mutex::new(204), ..Self::default() });
        *lock(&fake.scopes) = "chat:write,chat:write.customize".into();
        let routes = Router::new()
            .route("/api/{method}", post(web_api))
            .route("/socket", get(socket))
            .fallback(any(hook))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        *lock(&fake.base) = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await });
        fake
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", lock(&self.base))
    }
    fn answer(&self, method: &str, status: u16, body: Value) {
        lock(&self.answers).insert(method.into(), (status, body));
    }
    fn usual(&self, method: &str) {
        lock(&self.answers).remove(method);
    }
    fn calls(&self, method: &str) -> Vec<Fields> {
        lock(&self.calls).iter().filter(|(m, ..)| m == method).map(|(.., f)| f.clone()).collect()
    }
    fn posts(&self) -> Vec<Fields> {
        self.calls("chat.postMessage").into_iter().filter(|p| !p.contains_key("blocks")).collect()
    }
    fn cards(&self) -> Vec<Fields> {
        self.calls("chat.postMessage").into_iter().filter(|p| p.contains_key("blocks")).collect()
    }
    fn hooks(&self, path: &str) -> Vec<(HeaderMap, String)> {
        lock(&self.hooks).iter().filter(|(p, ..)| p == path).map(|(_, h, b)| (h.clone(), b.clone())).collect()
    }

    fn usual_answer(&self, method: &str, token: &str, f: &Fields) -> Value {
        let arg = |key: &str| f.get(key).cloned().unwrap_or_default();
        let channel = |id: &str, name: &str, private: bool| {
            json!({"id": id, "name": name, "is_private": private, "is_member": true, "num_members": 3,
                   "topic": {"value": "work"}})
        };
        let channels = [(CHANNEL, "dev", false), (OTHER, "ops", false), (PRIVATE, "secret", true)];
        match method {
            "auth.test" => {
                let mut out = json!({"team_id": "T1AA", "team": "Acme Inc", "url": "https://acme.slack.com/",
                                     "user_id": "UOWNER"});
                if token.starts_with("xoxb-") {
                    out["user_id"] = "UBOT".into();
                    out["bot_id"] = "BBOT".into();
                }
                out
            }
            "bots.info" => json!({"bot": {"name": "Other bot", "app_id": "A00000001"}}),
            "users.info" => json!({"user": {"name": match arg("user").as_str() {
                "UOWNER" => "Dana",
                "UBOT" => "crabwire",
                _ => "Eve",
            }, "profile": {"image_512": "https://img.example/bot.png"}}}),
            "conversations.list" => {
                let rows: Vec<Value> = channels.iter().map(|(id, name, private)| channel(id, name, *private)).collect();
                json!({"channels": rows})
            }
            "conversations.info" => match channels.iter().find(|(id, ..)| *id == arg("channel")) {
                Some((id, name, private)) => json!({"channel": channel(id, name, *private)}),
                None => json!({"ok": false, "error": "channel_not_found"}),
            },
            "conversations.open" => json!({"channel": {"id": "D0000009"}}),
            "chat.postMessage" => {
                let n = self.calls("chat.postMessage").len();
                json!({"channel": arg("channel"), "ts": format!("1800000000.{n:06}")})
            }
            "conversations.history" | "conversations.replies" => json!({"messages": []}),
            "search.messages" => json!({"messages": {"matches": [{
                "channel": {"id": CHANNEL, "name": "dev"}, "ts": "1700000000.000001", "user": "UEVE",
                "username": "eve", "text": "found it", "permalink": "https://acme.slack.com/x"}]}}),
            "apps.connections.open" => json!({"url": self.url("/socket").replace("http://", "ws://")}),
            _ => json!({}),
        }
    }
}

async fn web_api(
    State(fake): State<Arc<Fake>>,
    Path(method): Path<String>,
    headers: HeaderMap,
    Form(fields): Form<Fields>,
) -> Response {
    let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
    lock(&fake.calls).push((method.clone(), token.clone(), fields.clone()));
    let special = lock(&fake.answers).get(&method).cloned();
    let (status, mut body) = special.unwrap_or_else(|| (200, fake.usual_answer(&method, &token, &fields)));
    if body.get("ok").is_none() {
        body["ok"] = true.into();
    }
    let headers = [("x-oauth-scopes", lock(&fake.scopes).clone()), ("retry-after", "0".into())];
    (StatusCode::from_u16(status).unwrap(), headers, axum::Json(body)).into_response()
}

async fn hook(State(fake): State<Arc<Fake>>, request: Request) -> StatusCode {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    lock(&fake.hooks).push((parts.uri.path().into(), parts.headers, text));
    StatusCode::from_u16(*lock(&fake.hook_status)).unwrap()
}

async fn socket(State(fake): State<Arc<Fake>>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(async move |mut socket| {
        let envelopes = std::mem::take(&mut *lock(&fake.envelopes));
        for envelope in envelopes {
            socket.send(Message::Text(envelope.to_string().into())).await.unwrap();
        }
        while let Some(Ok(message)) = socket.recv().await {
            if let Message::Text(text) = message {
                lock(&fake.acks).push(serde_json::from_str(&text).unwrap());
            }
        }
    })
}

fn merge(into: &mut Value, more: Value) {
    match (into, more) {
        (Value::Object(a), Value::Object(b)) => {
            b.into_iter().for_each(|(k, v)| merge(a.entry(k).or_insert(Value::Null), v));
        }
        (a, b) => *a = b,
    }
}

struct Bench {
    app: SharedApp,
    slack: Arc<Slack>,
    fake: Arc<Fake>,
}

/// A connected workspace `acme` with a bot and the owner's account. `more` is merged into the block's settings.
async fn bench(more: Value) -> Bench {
    let bench = unconnected(more).await;
    let live = bench.live();
    for identity in live.ws.accounts.keys() {
        bench.slack.connect(&bench.app, live, *identity).await.unwrap();
    }
    bench
}

async fn unconnected(more: Value) -> Bench {
    let fake = Fake::start().await;
    let mut raw = json!({
        "use": "slack", "api_url": fake.url("/api"),
        "agents": {"claude": {"workspaces": {"acme": ["bot", "user"]}}},
        "workspaces": {"acme": {
            "team_id": "T1AA", "intake": "none", "default_target": "claude", "approver_user_id": "UOWNER",
            "identities": {"bot": {"token_env": "BOT_TOKEN"}, "user": {"token_env": "USER_TOKEN"}},
        }},
    });
    merge(&mut raw, more);
    let cfg = test_config(json!({"blocks": {"slack": raw}}));
    let slack = Slack::new(&cfg, cfg.blocks().iter().find(|b| b.name == "slack").unwrap().clone()).unwrap();
    let block: Arc<dyn Block> = slack.clone();
    let app = App::for_tests_with(cfg, [("slack".to_string(), block)].into());
    chat::register(&app, slack.clone());
    for (name, value) in [("BOT_TOKEN", "xoxb-1"), ("USER_TOKEN", "xoxp-1"), ("APP_TOKEN", "xapp-1")] {
        claims::store_secret(&app, name, value).unwrap();
    }
    Bench { app, slack, fake }
}

fn agent(name: &str) -> Caller {
    let (auth, trust) = (AuthKind::Key, Trust::OwnerAgent);
    Caller { agent: name.into(), label: name.into(), auth, owner: false, trust, ..Caller::system("mcp") }
}

fn message(user: &str, channel: &str, ts: &str, text: &str) -> Value {
    json!({"type": "message", "channel": channel, "user": user, "ts": ts, "text": text})
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("did not happen: {what}");
}

impl Bench {
    fn live(&self) -> &Arc<Live> {
        self.slack.live("acme").unwrap()
    }
    async fn call(&self, who: &Caller, tool: &str, args: Value) -> Result<Value> {
        self.slack.call_tool(&self.app, who, tool, args).await.map(|out| out.structured)
    }
    async fn claude(&self, tool: &str, args: Value) -> Result<Value> {
        self.call(&agent("claude"), tool, args).await
    }
    async fn receive(&self, kind: &str, payload: Value) {
        socket::receive(&self.slack, &self.app, self.live(), kind, payload).await;
    }
    async fn event(&self, event: Value) {
        self.receive("events_api", json!({"team_id": "T1AA", "event": event})).await;
    }
    async fn events(&self) -> Vec<Value> {
        let rows = self.call(&Caller::system("test"), "slack_events", json!({})).await.unwrap();
        rows.as_array().unwrap().clone()
    }
    async fn post(&self, text: &str) -> Result<Value> {
        self.claude("slack_post", json!({"workspace": "acme", "channel": "#dev", "text": text})).await
    }
    /// A post that waits for the owner, once its card has arrived.
    async fn pending(&self, text: &str) -> String {
        let cards = self.fake.cards().len();
        let args = json!({"workspace": "acme", "channel": CHANNEL, "text": text});
        let id = self.claude("slack_request_write", args).await.unwrap()["request_id"].as_str().unwrap().to_string();
        until("card", || self.fake.cards().len() > cards && self.card_state(&id) == "sent").await;
        id
    }
    fn card_state(&self, id: &str) -> String {
        let sql = "SELECT card_state FROM slack_requests WHERE id=?1";
        self.app.store.with(|c| Ok(c.query_row(sql, [id], |r| r.get(0))?)).unwrap()
    }
    async fn click(&self, team: &str, user: &str, id: &str, action: &str) {
        let payload = json!({
            "type": "block_actions", "team": {"id": team}, "user": {"id": user},
            "response_url": self.fake.url("/actions/x"), "actions": [{"action_id": action, "value": id}],
        });
        self.receive("interactive", payload).await;
    }
    async fn status(&self, id: &str) -> String {
        let row = self.claude("slack_write_requests", json!({"request_id": id})).await.unwrap();
        row["status"].as_str().unwrap().into()
    }
    fn notices(&self, prefix: &str) -> Vec<String> {
        let open = notices::open(&self.app).unwrap();
        open.iter().map(|n| n["key"].as_str().unwrap().to_string()).filter(|k| k.starts_with(prefix)).collect()
    }
    fn audited(&self, action: &str) -> Vec<Value> {
        let all = audit::list(&self.app, &audit::Filter { limit: 200, ..Default::default() }).unwrap();
        all.into_iter().filter(|row| row["action"] == action).collect()
    }
    fn inbox(&self) -> Vec<Value> {
        inbox::after(&self.app, &agent("claude"), 0, 100).unwrap()
    }
    /// Delivers everything that is due for the first sink.
    async fn deliver(&self) -> f64 {
        loop {
            if let Some(pause) = self.slack.deliver_next(&self.app, &self.slack.outlets[0]).await.unwrap() {
                return pause;
            }
        }
    }
}

// ---- Messages in ----

#[tokio::test]
async fn a_mention_arrives_once_however_often_slack_sends_it() {
    let b = bench(json!({})).await;
    let mut event = message("UOWNER", CHANNEL, "1700000000.000001", "<@UBOT> look at  this\n");
    b.event(event.clone()).await;
    event["type"] = "app_mention".into();
    b.event(event).await;
    let events = b.events().await;
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e["id"], format!("T1AA:{CHANNEL}:1700000000.000001"));
    assert_eq!((&e["kind"], &e["trust"], &e["channel_name"]), (&json!("mention"), &json!("owner"), &json!("dev")));
    assert_eq!(
        (&e["user_name"], &e["target"], &e["addressed_to_us"]),
        (&json!("Dana"), &json!("claude"), &json!(true))
    );
    assert_eq!(e["raw_text"], "look at  this\n");
    assert_eq!(e["permalink"], format!("https://acme.slack.com/archives/{CHANNEL}/p1700000000000001"));
    let reactions = b.fake.calls("reactions.add");
    assert_eq!((reactions.len(), reactions[0]["name"].as_str()), (1, "eyes"));
    let items = b.inbox();
    assert_eq!(items.len(), 1);
    assert_eq!((&items[0]["kind"], &items[0]["slack_kind"]), (&json!("slack_event"), &json!("mention")));
}

#[tokio::test]
async fn own_posts_and_other_teams_are_ignored() {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["*"], "skip_user_ids": ["USKIP"]}}})).await;
    let post = |ts: &str, more: Value| {
        let mut event = message("UEVE", CHANNEL, ts, "hello");
        merge(&mut event, more);
        event
    };
    b.event(post("1700000000.000001", json!({"user": "UBOT"}))).await;
    b.event(post("1700000000.000002", json!({"user": null, "bot_id": "BBOT"}))).await;
    b.event(post("1700000000.000003", json!({"app_id": "A00000001"}))).await;
    b.event(post("1700000000.000004", json!({"bot_profile": {"app_id": "A00000001"}}))).await;
    b.event(post("1700000000.000005", json!({"user": "USKIP"}))).await;
    chat::record_post(&b.app, "slack", "acme", CHANNEL, None, "1700000000.000006", None, None).unwrap();
    b.event(post("1700000000.000006", json!({}))).await;
    for subtype in ["message_changed", "message_deleted", "channel_join"] {
        b.event(post("1700000000.000007", json!({"subtype": subtype}))).await;
    }
    b.receive("events_api", json!({"team_id": "T2BB", "event": post("1700000000.000008", json!({}))})).await;
    assert_eq!(b.events().await, Vec::<Value>::new());

    let other = json!({"user": null, "bot_id": "B0THER", "subtype": "bot_message", "username": "Helper",
                       "text": "<@UBOT> done"});
    b.event(post("1700000000.000009", other)).await;
    let events = b.events().await;
    assert_eq!((events.len(), &events[0]["is_bot"], &events[0]["kind"]), (1, &json!(true), &json!("mention")));
    assert_eq!(events[0]["user_name"], "Helper");
}

#[tokio::test]
async fn an_organisation_id_covers_its_workspaces() {
    let b = unconnected(json!({"workspaces": {"acme": {"team_id": "E1ORG"}}})).await;
    let account = json!({"team_id": "T1AA", "enterprise_id": "E1ORG", "user_id": "UBOT", "bot_id": "BBOT"});
    b.fake.answer("auth.test", 200, account);
    b.slack.connect(&b.app, b.live(), Identity::Bot).await.unwrap();
    let event = |ts: &str| message("UOWNER", CHANNEL, ts, "<@UBOT> hello");
    let by_grant = json!([{"team_id": "T1AA", "enterprise_id": "E1ORG"}]);
    for payload in [
        json!({"team_id": "T1AA", "enterprise_id": "E1ORG", "event": event("1700000000.000001")}),
        json!({"team_id": "T9XX", "authorizations": by_grant, "event": event("1700000000.000002")}),
        json!({"team_id": "T1AA", "enterprise_id": "E2ORG", "event": event("1700000000.000003")}),
        json!({"team_id": "T1AA", "event": event("1700000000.000004")}),
    ] {
        b.receive("events_api", payload).await;
    }
    assert_eq!(b.events().await.len(), 2);

    let command = json!({"command": "/crabwire", "team_id": "T1AA", "enterprise_id": "E1ORG", "user_id": "UOWNER",
                         "channel_id": CHANNEL, "text": "who", "trigger_id": "t1",
                         "response_url": b.fake.url("/commands/x")});
    b.receive("slash_commands", command).await;
    assert_eq!(b.fake.hooks("/commands/x").len(), 1);

    let id = b.pending("hello").await;
    let click = |enterprise: &str| {
        json!({"type": "block_actions", "team": {"id": "T1AA"}, "enterprise": {"id": enterprise},
               "user": {"id": "UOWNER"}, "response_url": b.fake.url("/actions/x"),
               "actions": [{"action_id": "switchboard_reject", "value": id}]})
    };
    b.receive("interactive", click("E2ORG")).await;
    assert_eq!(b.status(&id).await, "pending");
    b.receive("interactive", click("E1ORG")).await;
    assert_eq!(b.status(&id).await, "rejected");

    b.fake.answer("auth.test", 200, json!({"team_id": "T1AA", "enterprise_id": "E1ORG", "user_id": "UOWNER"}));
    b.slack.check_claim(&b.app, &json!({"values": {"SLACK_USER_TOKEN": "xoxp-9"}})).await.unwrap();
}

/// Another block that waits for the answers of one bot.
#[derive(Default)]
struct Waiting(Mutex<Vec<(String, Value)>>);
#[async_trait::async_trait]
impl chat::Consumer for Waiting {
    fn awaits(&self, _: &SharedApp, block: &str, space: &str, channel: &str, user: &str) -> Result<bool> {
        Ok((block, space, channel, user) == ("slack", "acme", PRIVATE, "UDOT"))
    }
    async fn take(&self, _: &SharedApp, msg: &chat::Message) -> Result<bool> {
        lock(&self.0).push((msg.message_id.clone(), msg.data["subtype"].clone()));
        Ok(msg.user == "UDOT")
    }
}

#[tokio::test]
async fn a_bot_that_another_block_waits_for_is_heard_everywhere() {
    let b = bench(json!({})).await;
    let waiting = Arc::new(Waiting::default());
    chat::register_consumer(&b.app, "waiting", waiting.clone());
    for (user, channel, ts, bot) in [
        ("UDOT", PRIVATE, "1700000000.000001", true),
        ("UDOT", PRIVATE, "1700000000.000001", true),
        ("UDOT", CHANNEL, "1700000000.000002", true),
        ("UBOT2", PRIVATE, "1700000000.000003", true),
        ("UEVE", PRIVATE, "1700000000.000004", false),
    ] {
        let mut event = message(user, channel, ts, "done");
        if bot {
            merge(&mut event, json!({"bot_id": "B0THER", "subtype": "bot_message"}));
        }
        b.event(event).await;
    }
    assert_eq!(*lock(&waiting.0), [("1700000000.000001".to_string(), json!("bot_message"))]);
    assert_eq!(b.events().await, Vec::<Value>::new());

    let mut changes = b.app.bus.subscribe();
    b.event(json!({"type": "team_join", "user": {"id": "UNEW"}})).await;
    let told = |e| matches!(e, crate::bus::Event::Changed { topic: "slack_users" });
    assert!(std::iter::from_fn(|| changes.try_recv().ok()).any(told));
}

#[tokio::test]
async fn an_own_post_is_known_although_its_event_comes_first() {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["*"]}}})).await;
    let sending = b.live().sending();
    let recorded = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        chat::record_post(&b.app, "slack", "acme", CHANNEL, None, "1700000000.000001", None, None).unwrap();
        drop(sending);
    };
    tokio::join!(b.event(message("UOWNER", CHANNEL, "1700000000.000001", "by crabwire")), recorded);
    assert_eq!(b.events().await.len(), 0);
}

#[tokio::test]
async fn a_star_covers_channels_but_not_direct_messages() {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["*", "#more"]}}})).await;
    b.event(message("UEVE", CHANNEL, "1700000000.000001", "public")).await;
    b.event(message("UEVE", PRIVATE, "1700000000.000002", "private")).await;
    b.event(message("UOWNER", DM, "1700000000.000003", "to the bot")).await;
    let kinds: Vec<Value> = b.events().await.iter().map(|e| e["kind"].clone()).collect();
    assert_eq!(kinds, ["dm", "watched", "watched"]);
    // Only the agent that got the owner's direct message sees it in the list.
    let seen = b.claude("slack_events", json!({"kind": "dm"})).await.unwrap();
    assert_eq!(seen.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn polling_starts_now_and_then_reads_in_order() {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["#dev"]}}})).await;
    b.slack.listing(&b.app, b.live(), Identity::Bot, 0.0).await.unwrap();
    let round = || poll::round(&b.slack, &b.app, b.live(), Duration::ZERO);
    let row = |ts: &str, text: &str| json!({"user": "UEVE", "ts": ts, "text": text});
    let messages = [row("1900000000.000002", "second"), row("1900000000.000001", "first")];
    b.fake.answer("conversations.history", 200, json!({"messages": messages}));
    round().await.unwrap();
    assert!(b.fake.calls("conversations.history").is_empty());
    round().await.unwrap();
    let texts: Vec<Value> = b.events().await.iter().map(|e| e["ts"].clone()).collect();
    assert_eq!(texts, ["1900000000.000002", "1900000000.000001"]);
    b.fake.usual("conversations.history");
    round().await.unwrap();
    let calls = b.fake.calls("conversations.history");
    let last = &calls[calls.len() - 1];
    assert_eq!((last["oldest"].as_str(), last["limit"].as_str()), ("1900000000.000002", "100"));
}

#[tokio::test]
async fn a_workspace_without_a_bot_stays_quiet() {
    let fake = Fake::start().await;
    let mut settings = json!({"use": "slack", "api_url": fake.url("/api"), "agents": {"claude": {"workspaces": {"acme": ["user"]}}},
        "workspaces": {"acme": {"team_id": "T1AA", "user_only": true, "intake": "none", "watched": ["#dev"],
                 "approver_user_id": "UOWNER", "identities": {"user": {"token_env": "USER_TOKEN"}}}}});
    let parse = |raw: &Value| {
        let cfg = test_config(json!({"blocks": {"slack": raw}}));
        let own = cfg.blocks().into_iter().find(|b| b.name == "slack").unwrap();
        Slack::new(&cfg, own).map(|slack| (cfg, slack))
    };
    let (cfg, slack) = parse(&settings).unwrap();
    let app = App::for_tests_with(cfg, [("slack".to_string(), slack.clone() as Arc<dyn Block>)].into());
    chat::register(&app, slack.clone());
    claims::store_secret(&app, "USER_TOKEN", "xoxp-1").unwrap();
    let b = Bench { app, slack, fake };
    b.slack.connect(&b.app, b.live(), Identity::User).await.unwrap();
    b.event(message("UEVE", DM, "1700000000.000001", "private words")).await;
    b.event(message("UEVE", CHANNEL, "1700000000.000002", "in public")).await;
    assert_eq!(b.events().await.len(), 1);
    assert!(b.fake.calls("reactions.add").is_empty());
    let post = json!({"workspace": "acme", "channel": CHANNEL, "text": "hi", "persona": "claude"});
    assert!(b.claude("slack_post", post).await.is_err());
    settings["workspaces"]["acme"]["identities"]["user"]["write"] = "free".into();
    assert!(parse(&settings).is_err());
}

#[tokio::test]
async fn socket_mode_confirms_and_handles_envelopes() {
    let b = unconnected(json!({"workspaces": {"acme": {"intake": "socket", "app_token_env": "APP_TOKEN"}}})).await;
    let event = message("UOWNER", CHANNEL, "1700000000.000001", "<@UBOT> hello");
    *lock(&b.fake.envelopes) = vec![
        json!({"type": "hello"}),
        json!({"type": "events_api", "envelope_id": "e1", "payload": {"team_id": "T1AA", "event": event}}),
        json!({"type": "something_new", "envelope_id": "e2", "payload": {}}),
    ];
    b.slack.clone().start(b.app.clone()).await.unwrap();
    until("acknowledgements", || lock(&b.fake.acks).len() == 2).await;
    until("inbox item", || !b.inbox().is_empty()).await;
    assert_eq!(*lock(&b.fake.acks), [json!({"envelope_id": "e1"}), json!({"envelope_id": "e2"})]);
    let status = b.call(&Caller::system("test"), "slack_status", json!({})).await.unwrap();
    let ws = &status["workspaces"]["acme"];
    assert_eq!((&ws["intake_health"], &ws["connected"]), (&json!("connected"), &json!(true)));
    assert!(ws["last_event_at"].is_string() && !status.to_string().contains("xapp-1"));
}

#[tokio::test]
async fn a_refused_token_is_not_tried_again() {
    let b = unconnected(json!({})).await;
    b.fake.answer("auth.test", 200, json!({"ok": false, "error": "invalid_auth"}));
    b.slack.clone().run(b.app.clone(), b.live().clone()).await;
    assert_eq!(b.live().status(&b.app)["intake_health"], "unavailable");
    assert!(b.post("hello").await.is_err());
    b.fake.answer("auth.test", 200, json!({"team_id": "T2BB", "user_id": "UBOT", "bot_id": "BBOT"}));
    let failure = b.slack.connect(&b.app, b.live(), Identity::Bot).await.unwrap_err();
    assert_eq!((failure.code().as_str(), failure.is_terminal()), ("wrong_team", true));
}

#[tokio::test]
async fn commands_are_answered_at_slacks_own_addresses_only() {
    let b = bench(json!({})).await;
    let command = |trigger: &str, url: String| {
        json!({"command": "/crabwire", "team_id": "T1AA", "user_id": "UOWNER", "channel_id": CHANNEL, "text": "use claude",
               "trigger_id": trigger, "response_url": url})
    };
    let answers = || b.fake.hooks("/commands/x");
    b.receive("slash_commands", command("t1", b.fake.url("/commands/x"))).await;
    b.receive("slash_commands", command("t1", b.fake.url("/commands/x"))).await;
    assert_eq!(answers().len(), 1);
    let body: Value = serde_json::from_str(&answers()[0].1).unwrap();
    assert_eq!((&body["response_type"], &body["replace_original"]), (&json!("ephemeral"), &json!(false)));
    assert!(body["text"].as_str().unwrap().ends_with("answers here now."), "{body}");
    b.receive("slash_commands", command("t2", b.fake.url("/elsewhere"))).await;
    b.receive("slash_commands", command("t3", "https://other.slack.com/commands/x".into())).await;
    assert!(b.fake.hooks("/elsewhere").is_empty());
    let mut wrong_team = command("t4", b.fake.url("/commands/x"));
    wrong_team["team_id"] = "T2BB".into();
    b.receive("slash_commands", wrong_team).await;
    assert_eq!(answers().len(), 1);
}

#[tokio::test]
async fn a_reply_goes_to_the_thread_as_the_agent() {
    let b = bench(json!({"personas": {"claude": {"name": "Claude"}}})).await;
    b.event(message("UOWNER", CHANNEL, "1700000000.000001", "<@UBOT> status?")).await;
    let handle = b.inbox()[0]["handle"].clone();
    let args = json!({"conversation": handle, "text": "All good."});
    messaging::call(&b.app, &agent("claude"), "reply", args).await.unwrap();
    until("the post", || !b.fake.posts().is_empty()).await;
    let post = &b.fake.posts()[0];
    assert_eq!((post["thread_ts"].as_str(), post["text"].as_str()), ("1700000000.000001", "All good."));
    assert_eq!(post["username"], "Claude");
    until("the audit", || !b.audited("write_sent").is_empty()).await;
}

#[tokio::test]
async fn a_reply_that_needs_approval_is_posted_once_by_the_owner() {
    let b = bench(json!({"workspaces": {"acme": {"identities": {"bot": {"write": "approval"}}}}})).await;
    b.event(message("UOWNER", CHANNEL, "1700000000.000001", "<@UBOT> status?")).await;
    let handle = b.inbox()[0]["handle"].clone();
    let args = json!({"conversation": handle, "text": "All good."});
    messaging::call(&b.app, &agent("claude"), "reply", args).await.unwrap();
    until("the request", || pending_writes(&b.app).unwrap().len() == 1).await;
    let request = pending_writes(&b.app).unwrap().remove(0);
    assert_eq!((&request["thread_ts"], &request["text"]), (&json!("1700000000.000001"), &json!("All good.")));
    assert!(b.fake.posts().is_empty());
    decide(&b.app, &Caller::system("console"), request["id"].as_str().unwrap(), true).await.unwrap();
    assert_eq!(b.fake.posts().len(), 1);
    // The thread stays with the agent that answered.
    let target = chat::thread_target(&b.app, "slack", "acme", CHANNEL, "1700000000.000001").unwrap();
    assert_eq!(target.as_deref(), Some("agent:claude"));
}

#[tokio::test]
async fn a_limited_answer_is_withheld_instead_of_queued() {
    let b = bench(json!({"workspaces": {"acme": {"identities": {"bot": {"write": "approval"}}}}})).await;
    let out = chat::Outbound {
        space: "acme".into(),
        channel: CHANNEL.into(),
        root: Some("1700000000.000001".into()),
        text: "for a stranger".into(),
        data: json!({"restricted": true}),
        ..Default::default()
    };
    let e = chat::Transport::post(&*b.slack, &b.app, &out).await.unwrap_err();
    assert_eq!(e.code, "withheld");
    assert!(pending_writes(&b.app).unwrap().is_empty() && b.fake.posts().is_empty());
}

#[tokio::test]
async fn the_client_repeats_when_told_and_never_joins() {
    let b = bench(json!({})).await;
    b.fake.answer("reactions.add", 429, json!({"ok": false}));
    let failure = b.slack.api.call(&b.app, "xoxb-1", "reactions.add", &json!({})).await.unwrap_err();
    assert_eq!((failure.code().as_str(), b.fake.calls("reactions.add").len()), ("ratelimited", 4));
    for method in ["conversations.join", "conversations.invite", "admin.conversations.invite"] {
        assert!(b.slack.api.call(&b.app, "xoxb-1", method, &json!({})).await.is_err());
        assert!(b.fake.calls(method).is_empty());
    }
}

// ---- Reads ----

#[tokio::test]
async fn reads_need_a_grant() {
    let b = bench(json!({"agents": {"claude": {"workspaces": {"acme": ["bot"]}}}})).await;
    let e = b.call(&agent("codex"), "slack_history", json!({"workspace": "acme", "channel": "dev"})).await.unwrap_err();
    assert!(e.message.contains("no Slack access"), "{e}");
    let e = b.claude("slack_search", json!({"workspace": "acme", "query": "x"})).await.unwrap_err();
    assert!(e.message.contains("may not use"), "{e}");
    assert_eq!(b.audited("slack_search")[0]["destination"], "slack");
    assert!(b.claude("slack_nothing", json!({})).await.is_err());
}

#[tokio::test]
async fn reads_have_the_documented_shape() {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["#dev", "#gone"]}}})).await;
    let list = b.claude("slack_workspaces", json!({})).await.unwrap();
    assert_eq!(list["you"]["workspaces"], json!({"acme": ["bot", "user"]}));
    assert_eq!(list["workspaces"][0]["identities"]["user"], json!({"write": "approval", "ready": true}));
    let watched = b.claude("slack_watched", json!({})).await.unwrap();
    assert_eq!(watched["acme"], json!({"channels": [{"id": CHANNEL, "name": "dev"}], "unresolved": ["#gone"]}));
    let args = json!({"workspace": "acme", "include_private": false});
    let channels = b.claude("slack_channels", args).await.unwrap();
    assert_eq!(channels.as_array().unwrap().len(), 2);
    assert_eq!((&channels[0]["name"], &channels[0]["watched"]), (&json!("dev"), &json!(true)));
    let messages = json!({"messages": [{"user": "UEVE", "ts": "1700000000.000001", "text": "hi", "reply_count": 2,
        "files": [{"name": "a.txt"}], "reactions": [{"name": "eyes", "count": 3}]}],
        "response_metadata": {"next_cursor": "more"}});
    b.fake.answer("conversations.history", 200, messages.clone());
    b.fake.answer("conversations.replies", 200, messages);
    let history = b.claude("slack_history", json!({"workspace": "acme", "channel": "#dev"})).await.unwrap();
    assert_eq!((&history["channel"], &history["next_cursor"]), (&json!(CHANNEL), &json!("more")));
    let row = json!({"ts": "1700000000.000001", "user": "UEVE", "user_name": "Eve", "text": "hi", "reply_count": 2,
                     "files": ["a.txt"], "reactions": {"eyes": 3}});
    assert_eq!(history["messages"][0], row);
    let args = json!({"workspace": "acme", "channel": CHANNEL, "thread_ts": "1700000000.000001"});
    assert_eq!(b.claude("slack_thread", args).await.unwrap()["messages"][0], row);
    let found = b.claude("slack_search", json!({"workspace": "acme", "query": "it"})).await.unwrap();
    assert_eq!((&found[0]["text"], &found[0]["channel_name"]), (&json!("found it"), &json!("dev")));
    let targets = b.claude("slack_targets", json!({})).await.unwrap();
    assert_eq!(targets["defaults"], json!({"acme": "claude"}));
}

#[tokio::test]
async fn targets_are_shown_only_to_those_who_may_know_them() {
    let b = bench(json!({
        "target_aliases": {"merger": "project:secret-merger", "helper": "agent:claude"},
        "agents": {"codex": {"workspaces": {"acme": ["bot"]}}},
        "workspaces": {"acme": {"default_target": "secret-merger"}},
    }))
    .await;
    let owner = Caller::system("test");
    projects::create(&b.app, &owner, "secret-merger", "Secret Merger", "", Value::Null, true).unwrap();
    for tool in ["slack_targets", "slack_personas"] {
        let e = b.call(&agent("nogrant"), tool, json!({})).await.unwrap_err();
        assert!(e.message.contains("no Slack access"), "{tool}: {e}");
    }

    let shown = b.call(&owner, "slack_targets", json!({})).await.unwrap();
    assert!(shown["targets"].as_array().unwrap().iter().any(|t| t["address"] == "project:secret-merger"));
    assert_eq!(
        (&shown["defaults"]["acme"], &shown["aliases"]["merger"]),
        (&json!("secret-merger"), &json!("project:secret-merger"))
    );
    let codex = Caller { trust: Trust::Agent, ..agent("codex") };
    let shown = b.call(&codex, "slack_targets", json!({})).await.unwrap();
    assert!(!shown.to_string().to_lowercase().contains("merger"), "{shown}");
    assert_eq!(shown["aliases"], json!({"helper": "agent:claude"}));

    let mut limited = codex;
    limited.limits.targets = Some(vec!["agent:claude".into()]);
    let shown = b.call(&limited, "slack_targets", json!({})).await.unwrap();
    let rows: Vec<&Value> = shown["targets"].as_array().unwrap().iter().map(|t| &t["address"]).collect();
    assert_eq!(rows, ["agent:claude"]);
    let shown = b.call(&limited, "slack_personas", json!({})).await.unwrap();
    let ids: Vec<&Value> = shown["personas"].as_array().unwrap().iter().map(|p| &p["id"]).collect();
    assert_eq!((ids, &shown["default_for_agent"]), (vec![&json!("claude"), &json!("codex")], &json!("codex")));
}

// ---- The write gate ----

#[tokio::test]
async fn a_free_policy_posts_at_once() {
    let b = bench(json!({"personas": {"claude": {"name": "Claude", "emoji": ":robot:"}}})).await;
    let sent = b.post("hello <@UEVE>").await.unwrap();
    let ts = sent["ts"].as_str().unwrap();
    let link = format!("https://acme.slack.com/archives/{CHANNEL}/p{}", ts.replace('.', ""));
    assert_eq!(sent, json!({"status": "sent", "channel": CHANNEL, "ts": ts, "permalink": link}));
    let post = &b.fake.posts()[0];
    assert_eq!((post["text"].as_str(), post["username"].as_str()), ("hello <@UEVE>", "Claude"));
    assert_eq!(post["icon_emoji"], ":robot:");
    assert!(b.post("  ").await.is_err());
    let args = json!({"workspace": "acme", "channel": CHANNEL, "ts": "1700000000.000001", "name": ":eyes:"});
    b.fake.answer("reactions.add", 200, json!({"ok": false, "error": "already_reacted"}));
    assert_eq!(b.claude("slack_react", args).await.unwrap()["reaction"], "eyes");
}

#[tokio::test]
async fn never_and_missing_personas_are_refused() {
    let b = bench(json!({"workspaces": {"acme": {"identities": {"user": {"write": "never"}}}}})).await;
    let args = json!({"workspace": "acme", "channel": CHANNEL, "text": "secret words", "identity": "user"});
    let e = b.claude("slack_post", args).await.unwrap_err();
    assert!(e.message.contains("policy: never"));
    assert_eq!(b.audited("write_refused")[0]["source"], "agent:claude");
    let args = json!({"workspace": "acme", "channel": CHANNEL, "text": "x", "persona": "boss"});
    assert_eq!(b.claude("slack_post", args).await.unwrap_err().status, 403);
    assert!(b.fake.posts().is_empty());
}

#[tokio::test]
async fn without_the_scope_no_name_is_sent() {
    let more = json!({"personas": {"claude": {"name": "Claude"}}});
    let b = unconnected(more).await;
    *lock(&b.fake.scopes) = "chat:write,chat:write.customize.x".into();
    b.slack.connect(&b.app, b.live(), Identity::Bot).await.unwrap();
    b.post("hello").await.unwrap();
    let post = &b.fake.posts()[0];
    assert!(!post.contains_key("username") && !post.contains_key("icon_url") && !post.contains_key("icon_emoji"));
}

#[tokio::test]
async fn the_loop_guard_counts_the_root() {
    let b = bench(json!({"workspaces": {"acme": {"bot_thread_posts_per_hour": 3}}})).await;
    let root = b.post("root").await.unwrap()["ts"].clone();
    let answer = |channel: &str| {
        let args = json!({"workspace": "acme", "channel": channel, "text": "more", "thread_ts": root});
        async { b.claude("slack_post", args).await.unwrap() }
    };
    assert_eq!(answer(CHANNEL).await["status"], "sent");
    assert_eq!(answer(CHANNEL).await["status"], "sent");
    let held = answer(CHANNEL).await;
    assert_eq!(held["status"], "pending_approval");
    assert!(held["reason"].as_str().unwrap().starts_with("loop guard:"));
    assert_eq!(answer(OTHER).await["status"], "sent");
    assert_eq!(b.audited("loop_guard").len(), 1);
}

#[tokio::test]
async fn the_owner_approves_with_a_button() {
    let b = bench(json!({})).await;
    let id = b.pending("ship <it> & go").await;
    assert!(id.starts_with("wr_") && b.fake.posts().is_empty());
    let card = &b.fake.cards()[0];
    let blocks: Value = serde_json::from_str(&card["blocks"]).unwrap();
    assert_eq!(b.fake.calls("conversations.open")[0]["users"], "UOWNER");
    assert_eq!(blocks[1]["text"], json!({"type": "plain_text", "text": "ship <it> & go", "emoji": false}));
    let buttons = &blocks[2]["elements"];
    assert_eq!((&buttons[0]["action_id"], &buttons[0]["value"]), (&json!("switchboard_approve"), &json!(id)));
    assert_eq!((&buttons[1]["action_id"], &buttons[1]["style"]), (&json!("switchboard_reject"), &json!("danger")));
    assert!(blocks[3]["elements"][0]["text"].as_str().unwrap().contains("<!date^"));

    b.click("T1AA", "UEVE", &id, "switchboard_approve").await;
    b.click("T2BB", "UOWNER", &id, "switchboard_approve").await;
    assert_eq!((b.status(&id).await.as_str(), b.audited("decision_refused").len()), ("pending", 1));
    let e = decide(&b.app, &agent("claude"), &id, true).await.unwrap_err();
    assert_eq!((e.status, e.code), (409, "decision_refused"));

    b.click("T1AA", "UOWNER", &id, "switchboard_approve").await;
    assert_eq!(b.status(&id).await, "sent");
    assert_eq!(b.fake.posts()[0]["text"], "ship <it> & go");
    until("the card is closed", || b.card_state(&id) == "closed").await;
    assert!(b.fake.calls("chat.update")[0]["text"].contains("Approved and sent"));
    let answers = b.fake.hooks("/actions/x").len();
    b.click("T1AA", "UOWNER", &id, "switchboard_reject").await;
    let last = b.fake.hooks("/actions/x").pop().unwrap();
    assert!(b.fake.hooks("/actions/x").len() == answers + 1 && last.1.contains("already sent"));
    assert_eq!(b.fake.posts().len(), 1);
    assert_eq!(b.audited("write_approved")[0]["source"], "slack:UOWNER");
}

#[tokio::test]
async fn an_expired_request_cannot_be_approved() {
    let b = bench(json!({})).await;
    let id = b.pending("late").await;
    let sql = "UPDATE slack_requests SET expires_at=1 WHERE id=?1";
    b.app.store.with(|c| Ok(c.execute(sql, [&id])?)).unwrap();
    let e = decide(&b.app, &Caller::system("console"), &id, true).await.unwrap_err();
    assert!(e.message.contains("already expired"), "{e}");
    assert_eq!((b.status(&id).await.as_str(), b.audited("write_expired").len()), ("expired", 1));
    assert!(b.fake.posts().is_empty() && pending_writes(&b.app).unwrap().is_empty());
}

#[tokio::test]
async fn a_card_with_an_unknown_outcome_is_not_repeated() {
    let b = bench(json!({})).await;
    b.fake.answer("chat.postMessage", 500, json!({"ok": false}));
    let args = json!({"workspace": "acme", "channel": CHANNEL, "text": "hidden words"});
    let id = b.claude("slack_request_write", args).await.unwrap()["request_id"].as_str().unwrap().to_string();
    until("the notice", || !b.notices("slack:approval:").is_empty()).await;
    b.slack.sweep(&b.app).await.unwrap();
    assert_eq!(b.fake.cards().len(), 1);
    assert_eq!(b.notices("slack:approval:"), [format!("slack:approval:{id}:open")]);
    assert!(!json!(notices::open(&b.app).unwrap()).to_string().contains("hidden words"));
    b.fake.usual("chat.postMessage");
    decide(&b.app, &Caller::system("console"), &id, false).await.unwrap();
    assert!(b.notices("slack:approval:").is_empty());
}

#[tokio::test]
async fn the_console_lists_and_decides() {
    let b = bench(json!({})).await;
    let id = b.pending("from the console").await;
    let rows = pending_writes(&b.app).unwrap();
    assert_eq!((rows.len(), &rows[0]["id"], &rows[0]["platform"]), (1, &json!(id), &json!("slack")));
    assert_eq!((&rows[0]["text"], &rows[0]["action"]), (&json!("from the console"), &json!("post")));
    let done = decide(&b.app, &Caller::system("console"), &id, true).await.unwrap();
    assert_eq!(done, json!({"id": id, "status": "sent"}));
    let e = decide(&b.app, &Caller::system("console"), &id, true).await.unwrap_err();
    assert_eq!((e.status, e.code), (409, "decision_refused"));
    assert_eq!(decide(&b.app, &Caller::system("console"), "wr_none", true).await.unwrap_err().status, 404);
    // Another agent does not see the request.
    let mine = b.claude("slack_write_requests", json!({"status": "sent"})).await.unwrap();
    assert_eq!(mine.as_array().unwrap().len(), 1);
    let theirs = b.call(&agent("codex"), "slack_write_requests", json!({"request_id": id})).await;
    assert_eq!(theirs.unwrap_err().status, 404);
}

#[tokio::test]
async fn a_restart_during_a_post_does_not_repeat_it() {
    let b = bench(json!({})).await;
    let id = b.pending("once").await;
    let sql = "UPDATE slack_requests SET status='approved' WHERE id=?1";
    b.app.store.with(|c| Ok(c.execute(sql, [&id])?)).unwrap();
    b.slack.fail_interrupted(&b.app).unwrap();
    assert_eq!(b.status(&id).await, "failed");
    assert!(b.fake.posts().is_empty());
}

#[tokio::test]
async fn send_names_the_tools_that_write() {
    let b = bench(json!({})).await;
    let e = b.slack.send(&b.app, &agent("claude"), Default::default()).await.unwrap_err();
    for tool in ["slack_post", "slack_request_write", "slack_write_requests"] {
        assert!(e.message.contains(tool));
    }
    let tools = b.slack.manifest().tools;
    let defined: Value = serde_json::from_str(include_str!("../../mcp/tools.json")).unwrap();
    assert!(tools.len() == 15 && tools.iter().all(|t| defined.to_string().contains(&format!("\"{t}\""))));
}

// ---- Pages ----

impl Bench {
    async fn http(&self, method: &str, path: &str, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let router = crate::http::router(self.app.clone());
        router.oneshot(request.body(Body::from(body.into())).unwrap()).await.unwrap()
    }
    /// Cookie and CSRF token of a new owner session.
    async fn sign_in(&self) -> (String, String) {
        let (url, _) = crate::http::login::create_link(&self.app).unwrap();
        let token = json!({"token": url.split("#t=").nth(1)}).to_string();
        let answer = self.http("POST", "/auth/link", &[("origin", SITE)], token).await;
        let cookie = answer.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        let session = body_of(self.http("GET", "/auth/session", &[("cookie", &cookie)], "").await).await;
        (cookie, session["csrf"].as_str().unwrap().into())
    }
}

async fn body_of(answer: Response) -> Value {
    let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn the_form_route_redirects_to_the_inbox() {
    let b = bench(json!({})).await;
    let id = b.pending("by form").await;
    let path = format!("/slack/requests/{id}/approve");
    let (cookie, csrf) = b.sign_in().await;
    let form = "application/x-www-form-urlencoded";
    let headers = [("cookie", cookie.as_str()), ("origin", SITE), ("content-type", form)];
    assert_eq!(b.http("POST", &path, &headers, "csrf=wrong").await.status(), 403);
    assert_eq!(b.status(&id).await, "pending");
    let to = |r: &Response| (r.status().as_u16(), r.headers()[header::LOCATION].to_str().unwrap().to_string());
    let body = format!("csrf={csrf}");
    let answer = b.http("POST", &path, &headers, body.clone()).await;
    assert_eq!(to(&answer), (303, "/inbox".into()));
    let answer = b.http("POST", &path, &headers, body).await;
    assert_eq!(to(&answer), (303, "/inbox?notice=decide-refused".into()));
}

#[tokio::test]
async fn saved_identities_fill_each_others_gaps() {
    let b = bench(json!({"public_base_url": SITE, "personas": {"claude": {"name": "Claude"}}})).await;
    let (cookie, csrf) = b.sign_in().await;
    let headers = [
        ("cookie", cookie.as_str()),
        ("origin", SITE),
        ("x-csrf-token", csrf.as_str()),
        ("content-type", "application/json"),
    ];
    let path = "/api/bot-identities/slack";
    let change = async |body: Value| {
        let answer = b.http("POST", path, &headers, body.to_string()).await;
        (answer.status().as_u16(), body_of(answer).await)
    };
    assert_eq!(b.http("GET", path, &[], "").await.status(), 401);
    let mut png = std::io::Cursor::new(vec![]);
    image::RgbaImage::new(8, 8).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let (status, _) = change(json!({"icon": util::b64(png.into_inner())})).await;
    assert_eq!(status, 200);
    let (status, body) = change(json!({"space": "acme", "name": "Acme helper"})).await;
    assert_eq!((status, &body["spaces"][0]["identity"]["name"]), (200, &json!("Acme helper")));
    let icon = body["spaces"][0]["identity"]["icon_url"].as_str().unwrap().to_string();
    assert!(icon.contains("/avatars/bot-"), "{icon}");
    let picture = b.http("GET", &icon[icon.find("/avatars/").unwrap()..], &[], "").await;
    assert_eq!(
        (picture.status().as_u16(), &picture.headers()[header::CONTENT_TYPE]),
        (200, &"image/png".parse().unwrap())
    );

    b.post("as claude").await.unwrap();
    change(json!({"space": "acme", "post_every_agent": true})).await;
    b.post("as the bot").await.unwrap();
    let posts = b.fake.posts();
    assert_eq!((posts[0]["username"].as_str(), posts[1]["username"].as_str()), ("Claude", "Acme helper"));
    assert!(posts[1]["icon_url"].starts_with(&format!("{SITE}/avatars/bot-")));
    assert_eq!(change(json!({"reset": true, "name": "x"})).await.1["error"], "invalid_identity");
    assert_eq!(change(json!({"icon": "bm90IGEgcGljdHVyZQ=="})).await.1["error"], "invalid_icon");
    let (_, body) = change(json!({"space": "acme", "reset": true})).await;
    assert_eq!(body["spaces"][0]["identity"]["overridden"], false);
    assert_eq!(b.http("GET", "/avatars/..%2Fconfig.yaml", &[], "").await.status(), 404);
    assert_eq!(b.http("GET", "/avatars/claude.png", &[], "").await.status(), 200);
}

// ---- Sinks ----

async fn with_sink(sink: Value) -> Bench {
    let b = bench(json!({"workspaces": {"acme": {"watched": ["#dev"], "sinks": [sink]}}})).await;
    claims::store_secret(&b.app, "HOOK_URL", &b.fake.url("/hook")).unwrap();
    b
}

fn owner_says(n: u32) -> Value {
    message("UOWNER", CHANNEL, &format!("1700000000.{n:06}"), "<@UBOT> note")
}

#[tokio::test]
async fn a_sink_takes_the_place_of_dispatch() {
    let b = with_sink(json!({"name": "team", "url_env": "HOOK_URL"})).await;
    b.event(owner_says(1)).await;
    b.event(message("UOWNER", DM, "1700000000.000002", "private")).await;
    b.deliver().await;
    let hooks = b.fake.hooks("/hook");
    assert_eq!(hooks.len(), 1);
    let (headers, body) = &hooks[0];
    let id = format!("T1AA:{CHANNEL}:1700000000.000001");
    assert_eq!(headers["idempotency-key"], format!("slackgate:acme:{id}"));
    assert_eq!(headers["webhook-id"], id);
    assert!(headers["webhook-signature"].to_str().unwrap().starts_with("v1a,"));
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!((&body["type"], &body["target"]), (&json!("slackgate.event"), &json!("claude")));
}

#[tokio::test]
async fn a_sink_without_an_address_leaves_the_event_to_crabwire() {
    let b = with_sink(json!({"name": "team", "url_env": "NOT_SET"})).await;
    b.event(owner_says(1)).await;
    assert_eq!(b.inbox().len(), 1);
    assert_eq!(b.notices("slack:sink:"), ["slack:sink:acme:team:setup:missing-or-invalid-destination-URL"]);
    let status = &b.slack.sink_status(&b.app).unwrap()[0];
    assert_eq!((&status["configured"], &status["queued"]), (&json!(false), &json!(0)));
}

#[tokio::test]
async fn one_notice_stands_for_many_failures() {
    let b = with_sink(json!({"name": "team", "url_env": "HOOK_URL"})).await;
    let key = ["slack:sink:acme:team:delivery:rejected"];
    *lock(&b.fake.hook_status) = 403;
    for n in 1..4 {
        b.event(owner_says(n)).await;
    }
    b.deliver().await;
    assert_eq!((b.fake.hooks("/hook").len(), b.notices("slack:sink:")), (3, key.map(String::from).to_vec()));
    let status = &b.slack.sink_status(&b.app).unwrap()[0];
    assert_eq!((&status["failed"], &status["last_failure"]["reason"]), (&json!(3), &json!("rejected")));
    *lock(&b.fake.hook_status) = 204;
    b.event(owner_says(4)).await;
    b.deliver().await;
    assert!(b.notices("slack:sink:").is_empty());
    *lock(&b.fake.hook_status) = 403;
    b.event(owner_says(5)).await;
    b.deliver().await;
    assert_eq!(b.notices("slack:sink:"), key);
}

#[tokio::test]
async fn a_batch_survives_a_restart_but_not_a_new_address() {
    let b = with_sink(json!({"name": "team", "url_env": "HOOK_URL", "coalesce_seconds": 60, "max_batch": 2})).await;
    *lock(&b.fake.hook_status) = 503;
    b.event(owner_says(1)).await;
    let pause = b.deliver().await;
    assert!(pause > 50.0 && b.fake.hooks("/hook").is_empty());
    b.event(owner_says(2)).await;
    assert_eq!(b.deliver().await, 1.0);
    let again = Slack::new(&b.app.cfg, b.slack.cfg.clone()).unwrap();
    let due = || b.app.store.with(|c| Ok(c.execute("UPDATE slack_deliveries SET next_at=0", [])?)).unwrap();
    due();
    assert_eq!(again.deliver_next(&b.app, &again.outlets[0]).await.unwrap(), Some(2.0));
    let hooks = b.fake.hooks("/hook");
    let id = format!("batch:T1AA:{CHANNEL}:1700000000.000001:T1AA:{CHANNEL}:1700000000.000002:2");
    assert_eq!((hooks.len(), &hooks[0].1), (2, &hooks[1].1));
    assert_eq!(hooks[0].0["idempotency-key"], format!("slackgate:acme:{id}"));
    assert_eq!(
        (&hooks[1].0["idempotency-key"], &hooks[1].0["webhook-id"]),
        (&hooks[0].0["idempotency-key"], &id.parse().unwrap())
    );
    claims::store_secret(&b.app, "HOOK_URL", &b.fake.url("/new")).unwrap();
    due();
    b.deliver().await;
    assert!(b.fake.hooks("/new").is_empty());
    assert_eq!(b.slack.sink_status(&b.app).unwrap()[0]["last_failure"]["reason"], "destination-changed");
}

#[tokio::test]
async fn signatures_cover_the_exact_body() {
    let sink = json!({"name": "team", "url_env": "HOOK_URL", "secret_env": "SECRET", "signature_envelope": "body"});
    let b = with_sink(sink).await;
    claims::store_secret(&b.app, "SECRET", "shared").unwrap();
    b.event(owner_says(1)).await;
    b.deliver().await;
    let (headers, body) = b.fake.hooks("/hook").remove(0);
    let sign = |at: &str, body: &str| {
        format!("v1={}", hex::encode(util::hmac_sha256(b"shared", format!("{at}.{body}").as_bytes())))
    };
    let at = headers["x-crabwire-timestamp"].to_str().unwrap();
    assert_eq!(headers["x-crabwire-signature"], sign(at, &body));
    assert_eq!(headers["x-switchboard-signature"], headers["x-crabwire-signature"]);
    let outer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(outer["webhook_signature"], sign(at, outer["payload"].as_str().unwrap()));
}

#[tokio::test]
async fn a_managed_secret_overlaps_with_the_one_before() {
    let b = with_sink(json!({"name": "team", "url_env": "HOOK_URL", "signature": "standard"})).await;
    let args = |action: &str| json!({"workspace": "acme", "name": "team", "action": action});
    let owner = Caller::system("test");
    assert_eq!(b.claude("slack_sink_secret", args("mint")).await.unwrap_err().status, 403);
    assert_eq!(b.call(&owner, "slack_sink_secret", args("rotate")).await.unwrap_err().status, 409);
    let first = b.call(&owner, "slack_sink_secret", args("mint")).await.unwrap()["secret"].clone();
    assert_eq!(b.call(&owner, "slack_sink_secret", args("mint")).await.unwrap_err().status, 409);
    let made = b.call(&owner, "slack_sink_secret", args("rotate")).await.unwrap();
    assert_eq!(made["rotation_state"], "overlap");
    let status = b.call(&owner, "slack_sink_secret", args("status")).await.unwrap();
    assert!(status["secret"].is_null() && status["previous_valid_until"].is_string());
    b.event(owner_says(1)).await;
    b.deliver().await;
    let (headers, body) = b.fake.hooks("/hook").remove(0);
    let header = |name: &str| headers[name].to_str().unwrap().to_string();
    let signed = format!("{}.{}.{body}", header("webhook-id"), header("webhook-timestamp"));
    for secret in [&first, &made["secret"]] {
        let key = util::b64_decode(secret.as_str().unwrap().strip_prefix("whsec_").unwrap()).unwrap();
        let signature = format!("v1,{}", util::b64(util::hmac_sha256(&key, signed.as_bytes())));
        assert!(header("webhook-signature").split(' ').any(|s| s == signature));
    }
}

// ---- Claim links ----

#[tokio::test]
async fn a_claim_makes_a_workspace() {
    let fake = Fake::start().await;
    let cfg = test_config(json!({"blocks": {"slack": {"use": "slack", "api_url": fake.url("/api")}}}));
    let app = App::for_tests(cfg);
    let slack = app.block("slack").unwrap();
    let system = Caller::system("claims");
    assert!(slack.health(&app, true)["next_step"].as_str().unwrap().contains("connect"));
    let check = async |values: Value| slack.call_tool(&app, &system, "__check_claim", json!({"values": values})).await;
    let good = json!({"SLACK_APP_TOKEN": "xapp-9", "SLACK_BOT_TOKEN": "xoxb-9", "SLACK_USER_TOKEN": "xoxp-9"});
    check(good.clone()).await.unwrap();
    assert_eq!(check(json!({"SLACK_BOT_TOKEN": "xoxp-9"})).await.unwrap_err().status, 400);
    fake.answer("auth.test", 503, json!({}));
    assert_eq!(check(good.clone()).await.unwrap_err().status, 503);
    fake.usual("auth.test");
    for (name, value) in good.as_object().unwrap() {
        claims::store_secret(&app, name, value.as_str().unwrap()).unwrap();
    }
    let args =
        json!({"names": ["SLACK_APP_TOKEN", "SLACK_BOT_TOKEN", "SLACK_USER_TOKEN"], "data": {"agent": "claude"}});
    assert_eq!(slack.call_tool(&app, &agent("claude"), "__claimed", args.clone()).await.unwrap_err().status, 404);
    let made = slack.call_tool(&app, &system, "__claimed", args).await.unwrap().structured;
    assert_eq!(made["workspace"], "acme-inc");
    assert_eq!(claims::secret(&app, "SLACK_ACME_INC_BOT_TOKEN").as_deref(), Some("xoxb-9"));
    assert!(!claims::is_stored(&app, "SLACK_BOT_TOKEN"));
    let saved: Value = serde_json::from_str(&app.store.kv_list("block").unwrap()[0].1).unwrap();
    let ws = &saved["workspaces"]["acme-inc"];
    assert_eq!(
        (&ws["team_id"], &ws["intake"], &ws["approver_user_id"]),
        (&json!("T1AA"), &json!("socket"), &json!("UOWNER"))
    );
    assert_eq!(ws["app_token_env"], "SLACK_ACME_INC_APP_TOKEN");
    assert_eq!(saved["agents"], json!({"claude": {"workspaces": {"acme-inc": ["bot", "user"]}}}));
}
