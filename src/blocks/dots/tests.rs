use super::*;
use crate::{
    app::App,
    blocks::cloud::http::fake::{Seen, Server},
    config::test_config,
    core::{audit, inbox},
};
use std::collections::HashMap;

const DOT: &str = "UDOTDOT1";
const OTHER: &str = "UDOTDOT2";
const RELAY: &str = "GRELAY001";

fn owner() -> Caller {
    Caller::system("console")
}
fn agent(name: &str, trust: Trust) -> Caller {
    Caller { agent: name.into(), label: name.into(), auth: AuthKind::Key, owner: false, trust, ..owner() }
}
fn claude() -> Caller {
    agent("claude", Trust::OwnerAgent)
}

fn form(s: &Seen) -> HashMap<String, String> {
    url::form_urlencoded::parse(s.body.as_bytes()).into_owned().collect()
}

/// A Slack workspace with two bots called Dot and a person of that name.
struct Slack {
    server: Server,
    /// Answers by method; others get the usual ones.
    own: Arc<Mutex<Vec<(&'static str, Value)>>>,
}

fn user(id: &str, name: &str, is_bot: bool) -> Value {
    json!({"id": id, "name": name, "is_bot": is_bot, "profile": {"display_name": name, "bot_id": format!("B{}", &id[1..])}})
}

impl Slack {
    async fn start(dots: usize) -> Self {
        let own: Arc<Mutex<Vec<(&'static str, Value)>>> = Arc::default();
        let special = own.clone();
        let posts = Mutex::new(0);
        let server = Server::start(move |s: &Seen| {
            let method = s.path.trim_start_matches('/');
            if let Some((_, answer)) = special.lock().unwrap().iter().find(|(m, _)| *m == method) {
                return (200, answer.clone());
            }
            let answer = match method {
                "auth.test" => json!({"team_id": "T0001", "bot_id": "BBOT0001", "user_id": "UBOT0001", "url": "https://acme.slack.com/"}),
                "users.list" => {
                    let mut all = vec![user("UHUMAN01", "Dot", false), user("UBOT0001", "crabwire dot", true)];
                    all.extend([user(DOT, "My Dot", true), user(OTHER, "Dot Two", true)].into_iter().take(dots));
                    json!({"members": all})
                }
                "conversations.list" => json!({"channels": [
                    {"id": "GFOREIGN1", "name": "agents", "is_private": true, "creator": "UHUMAN01"},
                    {"id": RELAY, "name": "agents", "is_private": true, "creator": "UOWNER01"},
                ]}),
                "conversations.members" => json!({"members": ["UOWNER01", "UBOT0001"]}),
                "conversations.open" => json!({"channel": {"id": "DDIRECT01"}}),
                "chat.postMessage" => {
                    let mut n = posts.lock().unwrap();
                    *n += 1;
                    json!({"ts": format!("{}.00000{n}", util::now() as u64)})
                }
                _ => json!({"messages": []}),
            };
            let mut answer = answer;
            answer["ok"] = true.into();
            (200, answer)
        })
        .await;
        Self { server, own }
    }

    fn says(&self, method: &'static str, answer: Value) {
        self.own.lock().unwrap().insert(0, (method, answer));
    }

    fn app(&self, settings: Value, write: &str) -> SharedApp {
        let mut dots = json!({"use": "dots", "api_url": self.server.url, "poll_seconds": 0.05});
        dots.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        let mut cfg = test_config(json!({"blocks": {"dots": dots, "slack": {
            "api_url": self.server.url,
            "workspaces": {"acme": {
                "team_id": "T0001", "app_token_env": "SLACK_APP", "owner_user_ids": ["UOWNER01"],
                "identities": {"bot": {"token_env": "SLACK_BOT", "write": write}, "user": {"token_env": "SLACK_USER", "write": write}},
            }},
            "agents": {"claude": {"persona": "helper", "workspaces": {"acme": ["bot"]}}},
            "personas": {"helper": {"name": "Claude the Helper", "icon_url": "https://img.example/c.png"}},
        }}}));
        for (name, token) in [("SLACK_BOT", "xoxb-1"), ("SLACK_USER", "xoxp-1"), ("SLACK_APP", "xapp-1")] {
            cfg.env.insert(name.into(), token.into());
        }
        App::for_tests(cfg)
    }

    /// An app whose dots block has looked at the workspace.
    async fn ready(&self, settings: Value) -> SharedApp {
        self.started(self.app(settings, "free")).await
    }
    async fn started(&self, app: SharedApp) -> SharedApp {
        app.block("dots").unwrap().clone().start(app.clone()).await.unwrap();
        until(|| {
            self.server.to("POST /conversations.members").len() == 1
                && app.block("dots").unwrap().health(&app, true)["channel"].is_string()
        })
        .await;
        app
    }
    fn posts(&self) -> Vec<(String, HashMap<String, String>)> {
        let posts = self.server.to("POST /chat.postMessage");
        posts.iter().map(|s| (s.header("authorization").to_string(), form(s))).collect()
    }
}

async fn until(ready: impl Fn() -> bool) {
    for _ in 0..300 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it did not happen");
}

async fn send(app: &SharedApp, who: &Caller, to: &str, task: &str) -> Value {
    messaging::send(app, who, json!({"to": to, "task": task})).await.unwrap()
}
fn handle_of(sent: &Value) -> String {
    sent["handle"].as_str().unwrap().into()
}
async fn result(app: &SharedApp, sent: &Value) -> Value {
    app.block("dots").unwrap().result(app, &claude(), &handle_of(sent), 0).await.unwrap()
}

/// A message that Slack reported in a channel, as the Slack block passes it on.
async fn event(app: &SharedApp, user: &str, ts: &str, thread: Option<&str>, text: &str) -> String {
    let platform = chat::Platform {
        title: "Slack",
        dm: true,
        groups: true,
        threads: true,
        mentions: true,
        native_commands: Some("slack"),
        owner_only: false,
        persona: true,
        max_text: 4000,
    };
    let msg = chat::Message {
        block: "slack".into(),
        space: "acme".into(),
        channel: RELAY.into(),
        thread: thread.map(Into::into),
        message_id: ts.into(),
        user: user.into(),
        user_name: user.into(),
        is_bot: user != "UOWNER01",
        text: text.into(),
        chat_kind: "listen".into(),
        at: util::now(),
        data: json!({"subtype": "bot_message"}),
        ..Default::default()
    };
    let space = chat::Space { label: "acme".into(), ..Default::default() };
    chat::handle(app, &platform, &space, msg).await.unwrap().result
}
fn later(ts: &Value, micros: u32) -> String {
    let (seconds, _) = ts.as_str().unwrap().split_once('.').unwrap();
    format!("{}.{micros:06}", seconds.parse::<u64>().unwrap() + 1)
}

#[test]
fn settings() {
    let read = |raw: Value| Settings::read(&BlockCfg { name: "dots".into(), kind: "dots".into(), raw }, &[]);
    let s = read(json!({})).unwrap();
    assert!(!s.by_mailbox && s.create && s.channel == "#agents" && s.words == ["dot"]);
    assert_eq!((s.rescan.as_secs(), s.poll.as_secs()), (1800, 5));
    for (bad, key) in [
        (json!({"delivery": "mail"}), "delivery"),
        (json!({"owner_posts_as": "me"}), "owner_posts_as"),
        (json!({"poll_seconds": 0}), "poll_seconds"),
        (json!({"group_dm": "yes"}), "group_dm"),
        (json!({"match": [1]}), "match"),
        (json!({"dots": {"a": {"user_id": "x"}}}), "dots.a.user_id"),
        (json!({"dots": {"!": {}}}), "dots.!.slug"),
        (json!({"dots": []}), "dots"),
    ] {
        let e = read(bad.clone()).unwrap_err();
        assert!(e.message.starts_with(&format!("blocks.dots.{key} must be")), "{bad}: {}", e.message);
    }
}

fn mailbox_app(settings: Value) -> SharedApp {
    let mut dots = json!({"use": "dots", "delivery": "mailbox"});
    dots.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    App::for_tests(test_config(json!({"blocks": {"dots": dots}})))
}

#[tokio::test]
async fn a_dot_with_a_mailbox() {
    let app = mailbox_app(json!({"dots": {"ada": {"name": "Ada"}, "off": {"disabled": true}}}));
    for to in ["ada", "dot", "dots", "dots:dot:ada"] {
        let sent = send(&app, &claude(), to, "Look at it").await;
        assert_eq!(
            (&sent["dot"], &sent["mode"], &sent["to"]),
            (&json!("ada"), &json!("mailbox"), &json!("agent:chatgpt")),
            "{to}"
        );
        let c = conversations::get(&app, &handle_of(&sent)).unwrap().unwrap();
        assert_eq!((c.owner.as_str(), c.is_mailbox(), c.status.as_str()), ("chatgpt", true, "delivered"));
    }
    let chatgpt = agent("chatgpt", Trust::OwnerAgent);
    let items = inbox::after(&app, &chatgpt, 0, 10).unwrap();
    assert_eq!(
        (items.len(), &items[0]["text"], &items[0]["from"]["agent"]),
        (4, &json!("Look at it"), &json!("claude"))
    );
    let handle = items[0]["handle"].clone();
    messaging::reply(&app, &chatgpt, json!({"conversation": handle, "text": "Done"})).await.unwrap();
    assert!(inbox::after(&app, &claude(), 0, 10).unwrap()[0]["text"].as_str().unwrap().contains("Done"));
    let row = app.block("dots").unwrap().targets(&app).await.unwrap().remove(0);
    assert_eq!(
        (row.id.as_str(), &row.extra["source"], &row.persona.unwrap()["id"]),
        ("ada", &json!("config"), &json!("dot-ada"))
    );
}

#[tokio::test]
async fn several_dots_need_a_name_or_a_default() {
    let two = json!({"ada": {}, "bob": {"mailbox": "codex"}});
    let app = mailbox_app(json!({"dots": two}));
    let e = messaging::send(&app, &claude(), json!({"to": "dot", "task": "x"})).await.unwrap_err();
    assert!(e.message.contains("ada, bob"), "{e}");
    let app = mailbox_app(json!({"dots": two, "default": "bob"}));
    assert_eq!(send(&app, &claude(), "dot", "x").await["to"], "agent:codex");
}

#[tokio::test]
async fn dots_are_found_in_slack() {
    let slack = Slack::start(2).await;
    let app = slack.ready(json!({})).await;
    let rows = app.block("dots").unwrap().targets(&app).await.unwrap();
    let shown: Vec<_> = rows.iter().map(|t| (t.id.as_str(), t.slugs[0].as_str())).collect();
    assert_eq!(shown, [(DOT, "my-dot"), (OTHER, "dot-two")], "no person and not our own bot");
    let health = app.block("dots").unwrap().health(&app, true);
    assert_eq!(health["channel"], RELAY, "the owner's channel, not somebody else's");
    assert_eq!(health["next_step"], format!("/invite <@{DOT}> <@{OTHER}>"));
}

#[tokio::test]
async fn the_channel_is_made_only_when_allowed() {
    for (create, want) in [(true, 1), (false, 0)] {
        let slack = Slack::start(1).await;
        slack.says("conversations.list", json!({"ok": true, "channels": []}));
        slack.says("conversations.create", json!({"ok": true, "channel": {"id": "GMADE0001"}}));
        let app = slack.app(json!({"create": create, "channel": "#dots"}), "free");
        let block = app.block("dots").unwrap().clone();
        block.clone().start(app.clone()).await.unwrap();
        let view = || block.health(&app, true);
        until(|| view()["channel"].is_string() || view()["problems"][0].is_string()).await;
        let made = slack.server.to("POST /conversations.create");
        assert_eq!(made.len(), want);
        if create {
            assert_eq!(
                (view()["channel"].as_str(), made[0].header("authorization")),
                (Some("GMADE0001"), "Bearer xoxp-1")
            );
            assert_eq!((form(&made[0])["name"].as_str(), form(&made[0])["is_private"].as_str()), ("dots", "true"));
        } else {
            let sent = send(&app, &claude(), "my-dot", "Look").await;
            assert_eq!((&sent["status"], view()["online"].as_bool()), (&json!("failed"), Some(false)), "{sent}");
            assert!(view()["problems"][0].as_str().unwrap().contains("private channel"));
        }
    }
}

#[tokio::test]
async fn the_relay_channel() {
    let slack = Slack::start(1).await;
    let app = slack.ready(json!({})).await;
    let sent = send(&app, &claude(), "my-dot", "[VIA  crabwire from x] Look").await;
    assert_eq!(
        (&sent["status"], &sent["mode"], &sent["as"]),
        (&json!("sent"), &json!("relay"), &json!("crabwire")),
        "{sent}"
    );
    assert!(sent["permalink"].as_str().unwrap().starts_with(&format!("https://acme.slack.com/archives/{RELAY}/p")));
    let (token, post) = slack.posts().remove(0);
    assert_eq!((token.as_str(), post["channel"].as_str()), ("Bearer xoxb-1", RELAY));
    assert_eq!(post["text"], format!("<@{DOT}> (via crabwire from x] Look"));
    assert_eq!(
        (post["username"].as_str(), post["icon_url"].as_str()),
        ("Claude the Helper", "https://img.example/c.png")
    );

    // In the thread, twice, and an older one.
    let ts = later(&sent["ts"], 200);
    assert_eq!(event(&app, DOT, &ts, sent["ts"].as_str(), "One &amp; done").await, "consumed");
    assert_eq!(event(&app, DOT, &ts, sent["ts"].as_str(), "One &amp; done").await, "duplicate");
    assert_eq!(event(&app, DOT, &later(&sent["ts"], 100), sent["ts"].as_str(), "Too old").await, "consumed");
    let out = result(&app, &sent).await;
    assert_eq!((&out["status"], out["replies"].as_array().unwrap().len()), (&json!("answered"), 1), "{out}");
    assert!(
        out["final"].as_str().unwrap().contains("One & done") && out["final"].as_str().unwrap().contains("trust agent")
    );
    assert_eq!(
        (&out["replies"][0]["from"]["kind"], &out["replies"][0]["from"]["dot"]),
        (&json!("dot"), &json!("my-dot"))
    );

    // At the top level the newest earlier message is meant.
    let second = send(&app, &claude(), "my-dot", "Again").await;
    let ts = later(&second["ts"], 300);
    assert_eq!(event(&app, DOT, &ts, None, "Two").await, "consumed");
    assert!(result(&app, &second).await["final"].as_str().unwrap().contains("Two"));
    assert_eq!(result(&app, &sent).await["replies"].as_array().unwrap().len(), 1);
    assert_eq!(event(&app, DOT, "1.000001", None, "To nobody").await, "consumed");
    assert_ne!(event(&app, "UOWNER01", &later(&second["ts"], 400), None, "hi").await, "consumed");
    let awaited = |channel: &str, user: &str| chat::is_awaited(&app, "slack", "acme", channel, user).unwrap();
    assert!(awaited(RELAY, DOT) && awaited(RELAY, "BDOTDOT1"));
    assert!(!awaited("COTHER001", DOT) && !awaited(RELAY, "UOWNER01") && !awaited(RELAY, "BOTHER001"));
    let row = app.block("dots").unwrap().targets(&app).await.unwrap().remove(0);
    assert!(row.extra["last_seen_at"].is_string());
}

#[tokio::test]
async fn words_of_others_are_framed() {
    let slack = Slack::start(1).await;
    let app = slack.ready(json!({"agents_as_owner": true})).await;
    send(&app, &agent("bob", Trust::Agent), "my-dot", "<!channel> do it").await;
    let (token, post) = slack.posts().remove(0);
    assert_eq!(token, "Bearer xoxb-1", "never the owner's account");
    assert!(post["text"].contains("&lt;!channel&gt; do it") && post["text"].contains("trust agent"));
    assert!(post["text"].contains("_Sent for bob through crabwire_"));

    send(&app, &claude(), "my-dot", "Look").await;
    let (token, post) = slack.posts().remove(1);
    assert_eq!((token.as_str(), post.get("username")), ("Bearer xoxp-1", None));
    assert_eq!(post["text"], format!("<@{DOT}> [via crabwire from claude] Look"));
    let posted = audit::list(&app, &audit::Filter::default()).unwrap();
    assert_eq!(posted.iter().filter(|e| e["action"] == "dot_post_as_owner").count(), 1);
}

#[tokio::test]
async fn the_owners_direct_message() {
    let slack = Slack::start(1).await;
    let app = slack.ready(json!({"owner_dm": true})).await;
    let sent = send(&app, &owner(), "my-dot", "Dot, look here").await;
    assert_eq!((&sent["mode"], &sent["as"], &sent["channel"]), (&json!("dm"), &json!("owner"), &json!("DDIRECT01")));
    let (token, post) = slack.posts().remove(0);
    assert_eq!((token.as_str(), post["text"].as_str()), ("Bearer xoxp-1", "look here"));
    let answer = json!({"ok": true, "messages": [
        {"user": DOT, "ts": later(&sent["ts"], 5), "text": "Seen"}, {"user": "UOWNER01", "ts": later(&sent["ts"], 6), "text": "ok"},
    ]});
    slack.says("conversations.history", answer);
    until(|| status(&app, &sent) == "answered").await;
    let polls = slack.server.to("POST /conversations.history").len();
    until(|| slack.server.to("POST /conversations.history").len() > polls + 1).await;
    assert_eq!(result(&app, &sent).await["replies"].as_array().unwrap().len(), 1, "every poll sees it again");
    let poll = &slack.server.to("POST /conversations.history")[0];
    assert_eq!(
        (poll.header("authorization"), form(poll)["oldest"].as_str()),
        ("Bearer xoxp-1", sent["ts"].as_str().unwrap())
    );
}
fn status(app: &SharedApp, sent: &Value) -> String {
    conversations::get(app, &handle_of(sent)).unwrap().unwrap().status
}

#[tokio::test]
async fn refusals() {
    let slack = Slack::start(1).await;
    let app = slack.ready(json!({"group_dm": true})).await;
    slack.says("conversations.open", json!({"ok": false, "error": "cannot_dm_bot"}));
    let sent = send(&app, &claude(), "my-dot", "Look").await;
    assert_eq!((&sent["mode"], &sent["posted"]), (&json!("relay"), &json!(true)));

    for answer in [json!({"ok": false, "error": "is_archived"}), json!({"ok": true})] {
        slack.says("chat.postMessage", answer);
        let sent = send(&app, &claude(), "my-dot", "Look").await;
        assert_eq!((&sent["status"], &sent["posted"]), (&json!("failed"), &json!(false)), "{sent}");
        assert!(sent["note"].is_string());
        assert_eq!(status(&app, &sent), "failed");
    }
}

#[tokio::test]
async fn a_post_that_waits_for_the_owner() {
    let slack = Slack::start(1).await;
    let app = slack.app(json!({}), "approval");
    app.block("slack").unwrap().clone().start(app.clone()).await.unwrap();
    until(|| slack.server.to("POST /apps.connections.open").len() == 1).await;
    let app = slack.started(app).await;
    let sent = send(&app, &claude(), "my-dot", "Look").await;
    assert_eq!((&sent["status"], &sent["posted"]), (&json!("pending_approval"), &json!(false)), "{sent}");
    let args = json!({"request_id": sent["request_id"]});
    let asked = app.block("slack").unwrap().call_tool(&app, &owner(), "slack_write_requests", args).await.unwrap();
    assert_eq!((&asked.structured["status"], &asked.structured["channel"]), (&json!("pending"), &json!(RELAY)));
    assert!(slack.posts().iter().all(|(_, post)| post["channel"] != RELAY));
    // The owner approved it a little later, and the dot answers in its thread.
    let root = format!("{}.000100", util::now() as u64 + 5);
    let ts = format!("{}.000100", util::now() as u64 + 9);
    assert_eq!(event(&app, DOT, &ts, Some(&root), "Hello").await, "consumed");
    let out = result(&app, &sent).await;
    assert_eq!((&out["status"], out["permalink"].is_string()), (&json!("answered"), true));
}

#[tokio::test]
async fn old_threads_survive_the_switch_to_mailboxes() {
    let slack = Slack::start(1).await;
    let app = slack.app(json!({"delivery": "mailbox", "dots": {"ada": {}}}), "free");
    let who = claude();
    let c = conversations::Conversation {
        owner: who.agent.clone(),
        destination: "dots".into(),
        status: "working".into(),
        open: true,
        from: Provenance::of(&who).from,
        ..Default::default()
    };
    let handle = conversations::create(&app, c).unwrap().handle;
    let sent = Sent {
        handle: handle.clone(),
        slack: "slack".into(),
        space: "acme".into(),
        dot: DOT.into(),
        slug: "my-dot".into(),
        name: "My Dot".into(),
        channel: RELAY.into(),
        ts: Some("1700000000.000100".into()),
        mode: "relay".into(),
        as_owner: false,
        permalink: None,
        sent_at: 1_700_000_000.0,
    };
    sent.save(&app, "dots", 0.0).unwrap();
    assert_eq!(event(&app, DOT, "1700000005.000100", Some("1700000000.000100"), "Late").await, "consumed");
    assert_eq!(conversations::get(&app, &handle).unwrap().unwrap().status, "answered");
}
