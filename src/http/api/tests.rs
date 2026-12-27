use super::testing::{Console, error, raw};
use crate::{
    Result,
    app::{App, SharedApp},
    blocks::{Block, Manifest, Outgoing},
    config::{BlockCfg, test_config},
    core::{access, audit, chat, claims, conversations, inbox, memory, messaging, pairing, projects},
    http,
    types::{Caller, Target},
};
use async_trait::async_trait;
use axum::{body::Body, http::Request};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// A block with fixed targets.
struct Fake {
    cfg: BlockCfg,
    targets: Vec<Target>,
    online: bool,
}

#[async_trait]
impl Block for Fake {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }
    fn manifest(&self) -> Manifest {
        Manifest { id: self.cfg.kind.clone(), kind: "both", verbs: vec!["send"], routable: true, ..Default::default() }
    }
    fn health(&self, _: &SharedApp, _: bool) -> Value {
        json!({"online": self.online, "configured": true})
    }
    async fn targets(&self, _: &SharedApp) -> Result<Vec<Target>> {
        Ok(self.targets.clone())
    }
    async fn send(&self, _: &SharedApp, _: &Caller, out: Outgoing) -> Result<Value> {
        match out.id.as_str() {
            "jam_2" => Err(crate::Error::upstream("https://provider.example/?token=secret said no")),
            _ => Ok(json!({"thread_id": "th_1", "status": "running", "internal": 1})),
        }
    }
}

fn target(kind: &str, id: &str, name: &str) -> Target {
    Target { kind: kind.into(), id: id.into(), name: name.into(), ..Default::default() }
}

fn fake(name: &str, online: bool, targets: Vec<Target>) -> (String, Arc<dyn Block>) {
    let cfg = BlockCfg { name: name.into(), kind: name.into(), raw: json!({}) };
    (name.into(), Arc::new(Fake { cfg, targets, online }))
}

fn captains() -> Vec<Target> {
    vec![target("captain", "jam_1", "Ada"), target("captain", "jam_2", "Bob")]
}

fn app_with(cfg: Value, extra: Vec<(String, Arc<dyn Block>)>) -> SharedApp {
    App::for_tests_with(test_config(cfg), extra.into_iter().collect::<BTreeMap<_, _>>())
}

/// Projects `web` and `api`, and a block with two Captains.
fn setup() -> SharedApp {
    let app = app_with(json!({}), vec![fake("capy", true, captains())]);
    for (slug, name) in [("web", "Web"), ("api", "Api")] {
        projects::create(&app, &access::owner_session("t"), slug, name, "", Value::Null, false).unwrap();
    }
    app
}

fn agent(app: &SharedApp, name: &str) -> Caller {
    access::authenticate(app, &format!("{name}-key-0123456789-0123456789")).unwrap().unwrap()
}

/// Sends as an agent and returns the handle.
async fn mail(app: &SharedApp, from: &str, to: &str, text: &str) -> String {
    let input = json!({"task": text, "to": format!("agent:{to}")});
    let sent = messaging::send(app, &agent(app, from), input).await.unwrap();
    sent["handle"].as_str().unwrap().to_string()
}

fn handles(body: &Value) -> Vec<&str> {
    body["conversations"].as_array().unwrap().iter().map(|c| c["handle"].as_str().unwrap()).collect()
}

fn has_none(text: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(!text.contains(secret), "leaked {secret}");
    }
}

// ---- Conventions ----

#[tokio::test]
async fn the_owner_check_comes_before_routing() {
    let app = setup();
    let console = Console::new(&app).await;
    let router = http::router(app.clone());
    for path in ["/api/board", "/api/nothing", "/api", "/api/", "/api/projects/web/x"] {
        let got = raw(&router, Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!((got.status, &got.body), (401, &error("signed_out")), "{path}");
        assert_eq!(got.headers["cache-control"], "no-store");
        assert_eq!(got.headers["x-content-type-options"], "nosniff");
        let key = Request::get(path).header("authorization", "Bearer owner-key-0123456789-0123456789");
        assert_eq!(raw(&router, key.body(Body::empty()).unwrap()).await.status, 401, "{path}");
    }
    assert_eq!(console.get("/nothing").await, (404, error("not_found")));
    assert_eq!(console.get("/board/").await, (404, error("not_found")));
    assert_eq!(console.call("DELETE", "/board", Value::Null).await, (405, error("method_not_allowed")));
    let got = console.send(console.request("GET", "/nothing").body(Body::empty()).unwrap()).await;
    assert_eq!(got.headers["cache-control"], "no-store");
    assert_eq!(got.headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn writes_need_csrf_and_strict_json() {
    let app = setup();
    let console = Console::new(&app).await;
    let body = || Body::from(json!({"task": "hi", "to": "agent:claude", "dry_run": true}).to_string());
    let post = |kind: &str| console.request("POST", "/send").header("content-type", kind);
    let mut bare = post("application/json").body(body()).unwrap();
    bare.headers_mut().remove("x-csrf-token");
    let got = console.send(bare).await;
    assert_eq!((got.status, got.body), (403, error("csrf")));
    let foreign = post("application/json").header("origin", "https://evil.example").body(body()).unwrap();
    assert_eq!(console.send(foreign).await.status, 403);
    assert_eq!(console.send(post("text/plain").body(body()).unwrap()).await.body, error("invalid_request"));
    assert_eq!(console.send(post("Application/JSON; charset=utf-8").body(body()).unwrap()).await.status, 200);
    for body in [
        json!({"task": "hi", "extra": 1}),
        json!({"task": "hi", "dry_run": "true"}),
        json!({"task": 1}),
        json!({"task": " \n"}),
        json!({}),
        json!(["hi", null, null, null, true]),
    ] {
        assert_eq!(console.call("POST", "/send", body.clone()).await, (400, error("invalid_request")), "{body}");
    }
    let large = json!({"task": "x".repeat(1 << 20)});
    let got = console.call("POST", "/send", large).await;
    assert_eq!((got.0, &got.1["error"]), (413, &json!("request_too_large")));
}

#[tokio::test]
async fn integers_in_queries_are_plain_digits() {
    let app = setup();
    let console = Console::new(&app).await;
    let handle = mail(&app, "claude", "codex", "hello").await;
    for limit in ["0", "201", "%2B5", "+5", "-1", "5.0", "", "12345678901234567890"] {
        let got = console.get(&format!("/conversations/{handle}?limit={limit}")).await;
        assert_eq!(got, (400, error("invalid limit")), "{limit}");
    }
    assert_eq!(console.get("/inbox?limit=101").await, (400, error("invalid limit")));
    assert_eq!(console.get(&format!("/conversations/{handle}?cursor=x")).await, (400, error("invalid cursor")));
}

// ---- Messages ----

#[tokio::test]
async fn inbox_filters_and_validates() {
    let app = setup();
    let console = Console::new(&app).await;
    let plain = mail(&app, "claude", "codex", "Look at the build").await;
    let percent = mail(&app, "codex", "claude", "Coverage is 90% now").await;
    let owners = conversations::create(
        &app,
        conversations::Conversation {
            owner: "owner".into(),
            destination: "mailbox".into(),
            ref_: Some("claude".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .handle;
    let (status, all) = console.get("/inbox").await;
    assert_eq!((status, handles(&all)), (200, vec![percent.as_str(), plain.as_str()]));
    assert_eq!((&all["next_cursor"], &all["turn_cap"]), (&Value::Null, &json!(200)));
    let row = &all["conversations"][1];
    assert_eq!(
        (&row["owner"], &row["ref"], &row["target"]),
        (&json!("claude"), &json!("claude"), &json!("agent:codex"))
    );
    assert_eq!((&row["kind"], &row["unread"], &row["target_kind"]), (&json!("message"), &json!(true), &json!("agent")));
    assert_eq!((&row["first_sender"]["kind"], &row["first_sender"]["agent"]), (&json!("agent"), &json!("claude")));
    assert!(row["first_sender"].get("chain").is_none() && row["first_sender"].get("requester").is_none());
    assert_eq!((&row["destination"], &row["destination_kind"]), (&json!("mailbox"), &json!("mailbox")));
    assert!(row["title"].as_str().is_some_and(|t| !t.is_empty()));

    for (query, hits) in [
        ("q=%25", vec![&percent]),
        ("q=_", vec![]),
        ("q=BUILD", vec![&plain]),
        ("sender=CLAU", vec![&plain]),
        ("recipient=clau", vec![&percent]),
        ("kind=message&status=delivered", vec![&percent, &plain]),
        ("kind=conversation", vec![]),
        ("block=mailbox&sort=oldest", vec![&plain, &percent]),
        ("project=web", vec![]),
        ("unread=0", vec![]),
        ("unread=1", vec![&percent, &plain]),
        ("channel=general", vec![]),
    ] {
        let (status, body) = console.get(&format!("/inbox?{query}")).await;
        assert_eq!((status, handles(&body)), (200, hits.iter().map(|h| h.as_str()).collect()), "{query}");
    }
    let long = "x".repeat(201);
    for (query, code) in [
        ("cursor=nan:h_x", "cursor"),
        ("cursor=inf:h_x", "cursor"),
        ("cursor=1.5:", "cursor"),
        ("cursor=1e3:h_x", "cursor"),
        ("cursor=1.5", "cursor"),
        ("project=Web!", "project"),
        ("sort=up", "sort"),
        ("unread=true", "unread"),
        ("q=a%00", "q"),
        ("status=%00", "status"),
        (&format!("sender={long}"), "sender"),
        (&format!("block={long}"), "block"),
    ] {
        let got = console.get(&format!("/inbox?{query}")).await;
        assert_eq!(got, (400, error(&format!("invalid {code}"))), "{query}");
    }
    assert_eq!(console.get(&format!("/conversations/{owners}")).await, (404, error("conversation not found")));
    conversations::set_archived(&app, &plain, true).unwrap();
    assert_eq!(handles(&console.get("/inbox").await.1), [percent.as_str()]);
    assert_eq!(console.get(&format!("/conversations/{plain}")).await.0, 404);
}

#[tokio::test]
async fn pages_lose_and_repeat_nothing() {
    let app = setup();
    let console = Console::new(&app).await;
    let mut want = vec![];
    for i in 0..5 {
        // Two of them share a time across the first page break.
        let at = [100.5, 200.25, 200.25, 200.25, 300.0][i];
        let c = conversations::Conversation {
            handle: format!("h_{i:016x}"),
            owner: "codex".into(),
            destination: "mailbox".into(),
            ref_: Some("claude".into()),
            status: "delivered".into(),
            created_at: at,
            updated_at: at,
            ..Default::default()
        };
        want.push(conversations::create(&app, c).unwrap().handle);
    }
    for sort in ["oldest", "newest"] {
        let (mut got, mut cursor) = (vec![], String::new());
        loop {
            let (_, page) = console.get(&format!("/inbox?limit=2&sort={sort}&cursor={cursor}")).await;
            got.extend(handles(&page).into_iter().map(str::to_string));
            match page["next_cursor"].as_str() {
                Some(next) => cursor = next.into(),
                None => break,
            }
        }
        assert_eq!(got, want, "{sort}");
        want.reverse();
    }
}

#[tokio::test]
async fn a_child_opens_its_thread_and_reading_changes_nothing() {
    let app = setup();
    let console = Console::new(&app).await;
    let root = mail(&app, "claude", "codex", "first").await;
    let answer = json!({"conversation": root, "text": "second"});
    messaging::reply(&app, &agent(&app, "codex"), answer).await.unwrap();
    let handles = conversations::linked(&app, &root).unwrap();
    let child = handles.iter().find(|h| **h != root).unwrap();
    let (status, thread) = console.get(&format!("/conversations/{child}")).await;
    assert_eq!((status, &thread["conversation"]["handle"]), (200, &json!(root)));
    let texts: Vec<&str> = thread["items"].as_array().unwrap().iter().map(|i| i["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["first", "second"]);
    assert_eq!((&thread["items"][1]["in_reply_to"], &thread["conversation"]["unread"]), (&json!(root), &json!(true)));
    assert!(thread["items"][0].get("in_reply_to").is_none());
    let after = thread["items"][0]["cursor"].as_i64().unwrap();
    let (_, rest) = console.get(&format!("/conversations/{root}?cursor={after}&limit=1")).await;
    assert_eq!((rest["items"].as_array().unwrap().len(), &rest["cursor"]), (1, &thread["cursor"]));
    let (_, none) = console.get(&format!("/conversations/{root}?cursor={}", thread["cursor"])).await;
    assert_eq!((&none["items"], &none["cursor"]), (&json!([]), &thread["cursor"]));
    assert!(inbox::is_unread(&app, &root).unwrap());
    assert_eq!(console.get("/conversations/h_unknown").await, (404, error("conversation not found")));
}

#[tokio::test]
async fn send_and_dry_run() {
    let app = setup();
    let console = Console::new(&app).await;
    let send = |body: Value| console.call("POST", "/send", body);
    let (status, plan) = send(json!({"task": "hi", "to": "ada", "project": "web", "dry_run": true})).await;
    assert_eq!(status, 200, "{plan}");
    assert_eq!(
        plan,
        json!({"dry_run": true, "to": "capy:captain:jam_1", "block": "capy", "project": "web",
                            "route": "explicit"})
    );
    assert_eq!(handles(&console.get("/inbox").await.1), Vec::<&str>::new());
    let (status, sent) = send(json!({"task": "hi", "to": "capy:captain:jam_1", "title": null})).await;
    assert_eq!((status, &sent["thread_id"], &sent["block"]), (200, &json!("th_1"), &json!("capy")));
    assert!(sent.get("internal").is_none() && sent["handle"].is_string());
    let (status, sent) = send(json!({"task": "hi", "to": "agent:claude"})).await;
    assert_eq!((status, &sent["to"], &sent["mailbox"]), (200, &json!("agent:claude"), &json!(true)));
    for body in [
        json!({"task": "hi", "to": "nobody"}),
        json!({"task": "hi", "to": "agent:nobody"}),
        json!({"task": "hi", "project": "nope"}),
        json!({"task": "hi", "to": "bob"}),
    ] {
        let (status, got) = send(body.clone()).await;
        assert_eq!((status, &got["error"]), (400, &json!("send_refused")), "{body}");
        has_none(&got.to_string(), &["provider.example", "secret"]);
    }
    for to in ["captain", "capy:captain:gone"] {
        let (status, got) = send(json!({"task": "hi", "to": to})).await;
        assert_eq!((status, &got["error"]), (400, &json!("captain_target")), "{to}");
        assert!(got["detail"].is_string());
    }
}

#[tokio::test]
async fn the_owner_writes_and_counts() {
    let app = setup();
    let console = Console::new(&app).await;
    let count = async || console.get("/inbox/count").await.1;
    let (_, sent) = console.call("POST", "/send", json!({"task": "Find a table", "to": "claude"})).await;
    let root = sent["handle"].as_str().unwrap().to_string();
    assert_eq!(count().await, json!({"unread": 0, "waiting": 0}), "own words are no news");

    let answer = async |to: &str, text: &str| {
        messaging::reply(&app, &agent(&app, "claude"), json!({"conversation": to, "text": text})).await.unwrap();
    };
    answer(&root, "At eight?").await;
    assert_eq!(count().await["unread"], 1);
    let row = console.get("/inbox?unread=1").await.1["conversations"][0].clone();
    assert_eq!((&row["handle"], &row["unread"]), (&json!(root), &json!(true)));
    let thread = async || console.get(&format!("/conversations/{root}")).await.1;
    let seen = thread().await;
    assert_eq!(seen["partners"].as_array().unwrap().iter().map(|p| &p["agent"]).collect::<Vec<_>>(), ["claude"]);
    let read = json!({"action": "read", "handles": [root], "cursor": seen["cursor"]});
    assert_eq!(console.call("POST", "/inbox/actions", read).await, (200, json!({"updated": [root]})));
    assert_eq!(count().await["unread"], 0);

    let write = |body: Value| console.call("POST", format!("/conversations/{root}/messages"), body);
    let (status, sent) = write(json!({"text": "Yes, for four"})).await;
    assert_eq!((status, &sent["to"], &sent["delivered"]), (200, &json!("agent:claude"), &json!(true)));
    let next = sent["handle"].as_str().unwrap().to_string();
    let texts = |t: &Value| t["items"].as_array().unwrap().iter().map(|i| i["text"].clone()).collect::<Vec<_>>();
    assert_eq!(texts(&thread().await), ["Find a table", "At eight?", "Yes, for four"]);
    let later = mail(&app, "claude", "codex", "Something else").await;
    assert_eq!(handles(&console.get("/inbox").await.1), [later.as_str(), root.as_str()], "still one conversation");
    let got = crate::core::call(&app, &agent(&app, "claude"), "inbox", json!({})).await.unwrap().structured;
    let last = got["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!((&last["handle"], &last["trust"]), (&json!(next), &json!("owner")));
    assert!(last["in_reply_to"].is_string());
    answer(&next, "Booked").await;
    assert_eq!(texts(&thread().await).len(), 4);
    assert_eq!(handles(&console.get("/inbox").await.1), [root.as_str(), later.as_str()], "an answer moves it up");
    assert_eq!(count().await["unread"], 2);

    for body in [json!({"text": " "}), json!({"text": "x", "from": "claude"}), json!({})] {
        assert_eq!(write(body.clone()).await, (400, error("invalid_request")), "{body}");
    }
    let (status, got) = write(json!({"text": "x", "to": "codex"})).await;
    assert_eq!((status, &got["error"]), (400, &json!("send_refused")));
    let gone = console.call("POST", "/conversations/h_unknown/messages", json!({"text": "x"})).await;
    assert_eq!(gone, (404, error("conversation not found")));
}

#[tokio::test]
async fn the_owner_joins_a_conversation_of_agents() {
    let app = setup();
    let console = Console::new(&app).await;
    let root = mail(&app, "claude", "codex", "Look at the build").await;
    let write = |to: &str| json!({"text": format!("for {to}"), "to": to});
    for to in ["codex", "claude"] {
        let (status, sent) = console.call("POST", format!("/conversations/{root}/messages"), write(to)).await;
        assert_eq!((status, &sent["to"]), (200, &json!(format!("agent:{to}"))));
    }
    // What the owner tells one agent is no answer for the other.
    let wait = json!({"conversation": root});
    let got = messaging::call(&app, &agent(&app, "claude"), "result", wait).await.unwrap().structured;
    assert_eq!(got["replies"], json!([]));
    let read = crate::core::call(&app, &agent(&app, "codex"), "inbox", json!({})).await.unwrap().structured;
    let items = read["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{read}");
    assert_eq!((&items[1]["follows"], items[1].get("in_reply_to")), (&json!(root), None));
    let (_, thread) = console.get(&format!("/conversations/{root}")).await;
    assert_eq!((thread["items"].as_array().unwrap().len(), thread["partners"].as_array().unwrap().len()), (3, 2));
}

#[tokio::test]
async fn marking_read() {
    let app = setup();
    let console = Console::new(&app).await;
    let handle = mail(&app, "claude", "codex", "one").await;
    let act = |body: Value| console.call("POST", "/inbox/actions", body);
    let many: Vec<String> = (0..51).map(|i| format!("h_{i}")).collect();
    for body in [
        json!({"action": "read", "handles": ["h_a", "h_b"], "cursor": 1}),
        json!({"action": "read", "handles": ["h_a"], "count": 1}),
        json!({"action": "read", "handles": ["h_a"], "cursor": 0}),
        json!({"action": "read", "handles": ["h_a"], "cursor": 1, "count": -1}),
        json!({"action": "read", "handles": many}),
        json!({"action": "read", "handles": []}),
        json!({"action": "read", "handles": [""]}),
        json!({"action": "read", "handles": ["x".repeat(257)]}),
        json!({"action": "archive", "handles": ["h_a"]}),
    ] {
        assert_eq!(act(body.clone()).await, (400, error("invalid_request")), "{body}");
    }
    let old = inbox::latest(&app, "codex").unwrap();
    let item = |text: &str| inbox::NewItem {
        owner: "codex".into(),
        handle: handle.clone(),
        destination: "mailbox".into(),
        kind: "message".into(),
        project: None,
        body: serde_json::Map::from_iter([("text".into(), text.into())]),
    };
    inbox::push(&app, item("two")).unwrap();
    let read = |cursor: Value| json!({"action": "read", "handles": [handle, handle], "cursor": cursor});
    assert_eq!(act(read(json!(old))).await, (200, json!({"updated": [handle]})));
    let unread = |body: Value| body["conversations"][0]["unread"].clone();
    assert_eq!(unread(console.get("/inbox").await.1), true);
    let both = json!({"action": "read", "handles": ["h_unknown", handle]});
    assert_eq!(act(both.clone()).await, (200, json!({"updated": [handle]})));
    assert_eq!(unread(console.get("/inbox").await.1), false);
    assert_eq!(act(both).await, (200, json!({"updated": []})));

    // The agent still gets what the owner has looked at.
    assert_eq!(inbox::unread(&app, "codex").unwrap(), 2);
    let got = crate::core::call(&app, &agent(&app, "codex"), "inbox", json!({})).await.unwrap().structured;
    assert_eq!(got["items"].as_array().unwrap().len(), 2, "{got}");
    let late = mail(&app, "claude", "codex", "three").await;
    crate::core::call(&app, &agent(&app, "codex"), "inbox", json!({})).await.unwrap();
    assert!(!inbox::is_unread(&app, &late).unwrap(), "read by its agent, so nothing waits for the owner");

    // Reading the owner's own mail is the owner's to do.
    let mut mine = item("three");
    (mine.owner, mine.handle) = ("owner".into(), late.clone());
    inbox::push(&app, mine).unwrap();
    assert_eq!(act(json!({"action": "read", "handles": [late]})).await.0, 200);
    assert_eq!(inbox::unread(&app, "owner").unwrap(), 0);
}

#[tokio::test]
async fn pauses_are_listed_and_resumed() {
    let app = app_with(json!({"turn_cap": 1}), vec![]);
    let console = Console::new(&app).await;
    let handle = mail(&app, "claude", "codex", "one").await;
    messaging::count_turn(&app, &handle).unwrap_err();
    assert!(chat::count_turn(&app, "discord:g:c:m").unwrap());
    assert!(!chat::count_turn(&app, "discord:g:c:m").unwrap());
    let (_, page) = console.get("/inbox").await;
    let mut roots: Vec<_> =
        page["pauses"].as_array().unwrap().iter().map(|p| (&p["root"], &p["conversation"])).collect();
    roots.sort_by_key(|r| r.0.to_string());
    assert_eq!(roots, [(&json!("discord:g:c:m"), &Value::Null), (&json!(handle), &json!(handle))]);
    let (_, later) = console.get("/inbox?cursor=9999999999:h_zz").await;
    assert_eq!((&later["pauses"], &later["pending_writes"]), (&json!([]), &json!([])));
    for root in [handle.as_str(), "discord:g:c:m"] {
        let path = format!("/inbox/pauses/{root}/resume");
        assert_eq!(console.call("POST", &path, Value::Null).await, (200, json!({"root": root, "resumed": true})));
        assert_eq!(console.call("POST", &path, Value::Null).await, (404, error("pause_not_found")));
    }
    let resumed = audit::Filter { action: Some("conversation_resume".into()), ..Default::default() };
    assert_eq!(audit::list(&app, &resumed).unwrap().len(), 2);
}

#[tokio::test]
async fn slack_requests() {
    let workspace = json!({"team_id": "T1AA", "intake": "none", "identities": {"bot": {"token_env": "NONE"}}});
    let app = app_with(json!({"blocks": {"slack": {"workspaces": {"acme": workspace}}}}), vec![]);
    let write = json!({
        "workspace": "acme", "identity": "bot", "channel": "C1", "channel_name": "general", "action": "post",
        "text": "hi", "thread_ts": null, "reply_broadcast": false, "persona": null, "agent": "claude",
        "label": "Claude", "client_id": "ak_1", "target": null, "conversation": null,
    });
    let now = crate::util::now();
    for (id, status, until) in [("wr_1", "pending", 60.0), ("wr_2", "pending", 60.0), ("wr_old", "pending", -1.0)] {
        let sql = "INSERT INTO slack_requests(id, block, agent, write, status, created_at, expires_at)
                   VALUES(?1, 'slack', 'claude', ?2, ?3, ?4, ?5)";
        let row = rusqlite::params![id, write.to_string(), status, now, now + until];
        app.store.with(|c| Ok(c.execute(sql, row)?)).unwrap();
    }
    let console = Console::new(&app).await;
    let (_, page) = console.get("/inbox").await;
    let waiting = page["pending_writes"].as_array().unwrap();
    assert_eq!(waiting.len(), 2);
    let first = &waiting[0];
    assert_eq!((&first["platform"], &first["id"], &first["text"]), (&json!("slack"), &json!("wr_1"), &json!("hi")));
    assert_eq!((&first["key_id"], &first["sender"]["agent"]), (&json!("ak_1"), &json!("claude")));
    let decide = |id: &str, verb: &str| console.call("POST", format!("/slack/requests/{id}/{verb}"), Value::Null);
    assert_eq!(decide("wr_1", "reject").await, (200, json!({"id": "wr_1", "status": "rejected"})));
    assert_eq!(decide("wr_1", "approve").await, (409, error("decision_refused")));
    assert_eq!(decide("wr_old", "approve").await, (409, error("decision_refused")));
    // The agent has no permission to write by now, so the approved write is not sent.
    assert_eq!(decide("wr_2", "approve").await, (200, json!({"id": "wr_2", "status": "failed"})));
    assert_eq!(decide("wr_none", "approve").await, (404, error("not_found")));
    assert_eq!(decide("wr_1", "delete").await, (404, error("not_found")));
    assert_eq!(console.get("/inbox").await.1["pending_writes"], json!([]));
    let without = Console::new(&setup()).await;
    assert_eq!(without.call("POST", "/slack/requests/wr_1/approve", Value::Null).await, (404, error("not_found")));
}

// ---- Tokens and pairing ----

#[tokio::test]
async fn tokens_show_no_values() {
    let mut cfg = test_config(json!({"blocks": {
        "telegram": {}, "github": {}, "claude-routine": {"routines": {}},
    }}));
    cfg.env.insert("TELEGRAM_BOT_TOKEN".into(), "env-value-1".into());
    let app = App::for_tests(cfg);
    let console = Console::new(&app).await;
    claims::store_secret(&app, "TELEGRAM_BOT_TOKEN", "stored-value-1").unwrap();
    claims::store_secret(&app, "GITHUB_WEBHOOK_SECRET", "stored-value-2").unwrap();
    let (key_id, key) = pairing::issue(&app, "scout", None, Some("cli"), "owner").unwrap();
    let field = |name: &str, kind| claims::Field { name: name.into(), label: "Key".into(), kind };
    let link = |title: &str, f| claims::create_link(&app, title, vec![f], Default::default()).unwrap().0;
    let open = link("Connect Capy", field("CAPY_API_KEY", claims::Kind::Token));
    link("Approve this", field("approve", claims::Kind::Approval));
    let (status, body) = console.get("/tokens").await;
    assert_eq!(status, 200);
    let digest = crate::util::sha256_hex(&key);
    let code = open.rsplit('/').next().unwrap();
    has_none(&body.to_string(), &["env-value-1", "stored-value", &key, &digest, code]);

    let waiting = body["waiting"].as_array().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!((&waiting[0]["name"], &waiting[0]["label"]), (&json!("Connect Capy"), &json!("CAPY_API_KEY")));
    let stored = |id: &str| {
        let hits: Vec<&Value> = body["stored"].as_array().unwrap().iter().filter(|r| r["id"] == id).collect();
        assert_eq!(hits.len(), 1, "{id}");
        hits[0].clone()
    };
    let both = stored("credential:TELEGRAM_BOT_TOKEN");
    assert_eq!((&both["added_by"], &both["added_at"], &both["registrant"]), (&Value::Null, &Value::Null, &Value::Null));
    assert_eq!((&both["used_by"], &both["name"]), (&json!(["telegram"]), &json!("Telegram bot token")));
    let saved = stored("credential:GITHUB_WEBHOOK_SECRET");
    assert_eq!((&saved["added_by"], &saved["registrant"]["kind"]), (&json!("you"), &json!("owner")));
    assert!(saved["added_at"].is_string() && saved["revoke_id"].is_null());
    let paired = stored(&key_id);
    assert_eq!((&paired["name"], &paired["label"]), (&json!("Agent access key"), &json!("scout")));
    assert_eq!((&paired["revoke_id"], &paired["memory_scopes"]), (&json!(key_id), &json!(["agent:scout"])));
}

#[tokio::test]
async fn pairing_codes_and_keys() {
    let app = setup();
    let console = Console::new(&app).await;
    let code = |body: Value| console.call("POST", "/pairing/codes", body);
    let (status, made) = code(json!({"agent": "scout", "project": "web", "client": null})).await;
    assert_eq!((status, &made["agent"], &made["project"]), (200, &json!("scout"), &json!("web")));
    assert!(made["code"].is_string() && made["expires_in_s"].is_number() && made.get("curl").is_none());
    assert_eq!(code(json!({"agent": "scout", "deliver": 1})).await, (400, error("invalid_body")));
    assert_eq!(code(json!({"project": "web"})).await, (400, error("invalid_body")));
    let (status, bad) = code(json!({"agent": "No good"})).await;
    assert_eq!((status, &bad["error"], bad["detail"].is_string()), (400, &json!("code_not_created"), true));

    let (status, given) = code(json!({"agent": "claude", "deliver": true})).await;
    assert_eq!(status, 200);
    let mut keys: Vec<&str> = given.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["agent", "client", "key_id", "project", "secret"]);
    let id = given["key_id"].as_str().unwrap();
    assert_eq!(given["secret"], format!("pairing:{id}"));

    let remove =
        |scope: &str| console.call("POST", format!("/pairing/keys/{id}/memory/remove"), json!({"scope": scope}));
    let done = remove("agent:claude").await;
    assert_eq!(done, (200, json!({"id": id, "scopes": [], "removed": true})));
    assert_eq!(remove("agent:claude").await.1["removed"], false);
    assert_eq!(remove("everything").await, (400, error("invalid_request")));
    let revoke = |id: &str| console.call("POST", format!("/pairing/keys/{id}/revoke"), Value::Null);
    assert_eq!(revoke(id).await, (200, json!({"id": id, "revoked": true})));
    assert_eq!(revoke(id).await, (404, error("key_not_found")));
    assert_eq!(remove("general").await, (404, error("key_not_found")));
    assert_eq!(revoke("%20").await, (404, error("key_not_found")));
    assert_eq!(revoke("ak_none").await, (404, error("key_not_found")));

    crate::companion_server::muse::call(&app, &agent(&app, "claude"), "muse_hook_setup", json!({})).await.unwrap();
    let (_, tokens) = console.get("/tokens").await;
    assert!(tokens["stored"].as_array().unwrap().iter().any(|r| r["revoke_id"] == "hook:claude"));
    assert_eq!(revoke("hook:claude").await.0, 200);
    assert_eq!(revoke("hook:claude").await, (404, error("key_not_found")));
}

// ---- Access ----

#[tokio::test]
async fn access_policy() {
    let app = app_with(json!({"auth": {"scoped_agents": ["codex"]}}), vec![]);
    projects::create(&app, &access::owner_session("t"), "web", "Web", "", Value::Null, false).unwrap();
    let console = Console::new(&app).await;
    let put = |agent: &str, body: Value| console.call("PUT", format!("/agents/{agent}/access"), body);
    let (status, first) = console.get("/agents/claude/access").await;
    assert_eq!((status, &first["scopes"], &first["source"]["scopes"]), (200, &Value::Null, &Value::Null));
    assert!(first["tool_choices"].as_array().is_some_and(|t| !t.is_empty()));
    let scopes = json!(["general", "project:web", "general"]);
    let (status, set) = put("claude", json!({"scopes": scopes, "tools": ["inbox"]})).await;
    assert_eq!((status, &set["scopes"]), (200, &json!(["general", "project:web"])));
    assert_eq!((&set["source"]["scopes"], &set["source"]["targets"]), (&json!("stored"), &Value::Null));
    let (_, cleared) = put("claude", json!({"scopes": null})).await;
    assert_eq!((&cleared["scopes"], &cleared["tools"]), (&Value::Null, &json!(["inbox"])));

    let field = |code: &str, detail: &str| (400, json!({"error": code, "detail": detail}));
    assert_eq!(put("claude", json!({"scopes": []})).await, (400, error("invalid_request")));
    assert_eq!(put("claude", json!({})).await, (400, error("invalid_request")));
    assert_eq!(put("claude", json!({"owner_access": null})).await, (400, error("invalid_request")));
    assert_eq!(put("claude", json!({"scopes": ["project:none"]})).await, field("invalid_access", "scopes"));
    assert_eq!(put("claude", json!({"targets": ["a b"]})).await, field("invalid_access", "targets"));
    assert_eq!(put("owner", json!({"tools": null})).await, (400, error("invalid_agent")));
    assert_eq!(console.get("/agents/Bad!/access").await, (400, error("invalid_agent")));
    let (_, before) = console.get("/agents/codex/access").await;
    assert_eq!(before["owner_access_source"], "config");
    let mixed = put("codex", json!({"scopes": ["general"], "owner_access": true})).await;
    assert_eq!(mixed, field("access_from_config", "owner_access"));
    assert_eq!(console.get("/agents/codex/access").await.1, before);
}

// ---- Agents ----

fn routine_config() -> Value {
    let routine =
        |id: &str| json!({"routine_id": id, "token_env": "ROUTINE_TOKEN", "agent": "claude", "project": "web"});
    let block = |id: &str| json!({"use": "claude-routine", "routines": {"nightly": routine(id)}});
    json!({"blocks": {"one": block("trig_01AAAAAAAAAAAAAAAAAAAAAA"), "two": block("trig_01BBBBBBBBBBBBBBBBBBBBBB")}})
}

#[tokio::test]
async fn agents_and_their_details() {
    let app = app_with(routine_config(), vec![fake("capy", true, captains())]);
    let console = Console::new(&app).await;
    pairing::issue(&app, "scout", None, None, "claude").unwrap();
    let (status, all) = console.get("/agents").await;
    assert_eq!(status, 200);
    assert_eq!((all["routines"].as_array().unwrap().len(), all["captains"].as_array().unwrap().len()), (2, 2));
    assert_eq!(all["static_keys"], json!(["claude", "codex", "owner"]));
    let key = &all["keys"][0];
    assert_eq!((&key["agent"], &key["registrant"]["name"].is_string()), (&json!("scout"), &true));
    assert_eq!(key["access"], json!({"scopes": null, "tools": null, "targets": null}));
    let captain = &all["captains"][0];
    assert_eq!(
        (&captain["id"], &captain["online"], &captain["visibility"]),
        (&json!("jam_1"), &json!(true), &json!("private"))
    );

    // An app that signed in through the browser has no key.
    assert_eq!(all["clients"], json!([]));
    let sql = "INSERT INTO oauth_clients VALUES ('c','dynamic','Muse','[]','none',NULL,'muse',0,60);
         INSERT INTO oauth_clients VALUES ('d','dynamic','Muse','[]','none',NULL,NULL,0,NULL);
         INSERT INTO oauth_tokens VALUES ('h','refresh','f','c','muse','https://crabwire.example.com/mcp',0,1e12,NULL)";
    app.store.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
    let signed_in = |seen: &str| json!({"agent": "muse", "client": "Muse", "created_at": "1970-01-01T00:00:00+00:00", "last_used_at": seen});
    assert_eq!(console.get("/agents").await.1["clients"], json!([signed_in("1970-01-01T00:01:00+00:00")]));
    app.store.with(|c| Ok(c.execute("INSERT INTO agent_activity VALUES ('muse','oauth','c',120)", [])?)).unwrap();
    assert_eq!(console.get("/agents").await.1["clients"], json!([signed_in("1970-01-01T00:02:00+00:00")]));
    let muse = console.get("/agents/detail?kind=mailbox&id=muse").await.1["agent"].clone();
    assert_eq!((&muse["client"], &muse["last_used_at"]), (&json!("Muse"), &json!("1970-01-01T00:02:00+00:00")));

    let detail = |query: &str| console.get(format!("/agents/detail?{query}"));
    assert_eq!(detail("kind=routine&id=nightly").await, (409, error("ambiguous_agent")));
    let (status, one) = detail("kind=routine&id=nightly&block=two").await;
    assert_eq!((status, &one["agent"]["block"], one["fire_caps"].is_object()), (200, &json!("two"), true));
    assert_eq!(detail("kind=captain&id=jam_2").await.1["agent"]["name"], "Bob");
    assert_eq!(detail("kind=key&id=scout").await.1["keys"].as_array().unwrap().len(), 1);
    let long = "x".repeat(201);
    for query in ["kind=routine", "id=nightly", "kind=robot&id=x", &format!("kind=key&id={long}")] {
        assert_eq!(detail(query).await, (400, error("invalid_agent")), "{query}");
    }
    assert_eq!(detail("kind=dot&id=none").await, (404, error("agent_not_found")));
    let (status, scout) = console.get("/agents/scout").await;
    assert_eq!((status, &scout["kind"]), (200, &json!("mailbox")));
    assert_eq!(scout["memory"], json!({"recall": "proactive", "save": "proactive"}));
    assert_eq!(console.get("/agents/ada").await.1["kind"], "captain");
    assert_eq!(console.get("/agents/nobody").await, (404, error("agent_not_found")));

    let caps = |query: &str, body: Value| console.call("PUT", format!("/agents/nightly/fire-caps{query}"), body);
    let limits = json!({"burst_count": 3, "daily": null});
    assert_eq!(caps("", limits.clone()).await, (409, error("ambiguous_agent")));
    let (status, set) = caps("?block=one", limits).await;
    assert_eq!((status, &set["burst"]["count"], &set["daily"]), (200, &json!(3), &Value::Null));
    for body in [
        json!({"burst_count": 3}),
        json!({"burst_count": 0, "daily": 1}),
        json!({"burst_count": 1, "daily": 2147483648u64}),
    ] {
        assert_eq!(caps("?block=one", body.clone()).await, (400, error("invalid_request")), "{body}");
    }
    assert_eq!(caps("?block=none", json!({"burst_count": 1, "daily": 1})).await, (404, error("agent_not_found")));
    let post = |path: &'static str| console.call("POST", path, Value::Null);
    let (status, refused) = post("/routines/nightly/remove?block=one").await;
    assert_eq!((status, &refused["error"]), (400, &json!("routine_not_removed")));
    assert_eq!(post("/routines/none/remove").await, (404, error("routine_not_found")));
    assert_eq!(post("/routines/none/primary").await, (404, error("routine_not_found")));
    assert_eq!(post("/grok-routines/none/remove").await, (404, error("routine_not_found")));
    let primary = post("/routines/nightly/primary?block=one").await;
    assert_eq!(primary, (200, json!({"name": "nightly", "primary": true})));
}

#[tokio::test]
async fn added_routines_can_be_removed() {
    let app = app_with(json!({"blocks": {"claude-routine": {}, "grok-routine": {"routines": {"daily": {}}}}}), vec![]);
    let sql = "INSERT INTO claude_routines VALUES
               ('claude-routine', 'app', 'trig_01AAAAAAAAAAAAAAAAAAAAAA', 'claude', NULL, NULL, x'00', 'owner', 1)";
    app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    let grok = json!({"use": "grok-routine", "routines": {"daily": {}}});
    crate::config::save_block(&app, "grok-routine", grok).unwrap();
    let console = Console::new(&app).await;
    for (path, name) in [("/routines/app/remove", "app"), ("/grok-routines/daily/remove", "daily")] {
        assert_eq!(console.call("POST", path, Value::Null).await, (200, json!({"name": name, "removed": true})));
    }
    let again = console.call("POST", "/routines/app/remove", Value::Null).await;
    assert_eq!(again, (404, error("routine_not_found")));
}

#[tokio::test]
async fn a_removed_agent_has_no_way_in() {
    let app = setup();
    let console = Console::new(&app).await;
    let owner = access::owner_session("t");
    let remove = |agent: &str| console.call("POST", format!("/agents/{agent}/remove"), Value::Null);
    let keys = [(); 2].map(|()| pairing::issue(&app, "scout", None, None, "owner").unwrap().1);
    let (_, other) = pairing::issue(&app, "ranger", None, None, "owner").unwrap();
    projects::create(&app, &owner, "trip", "Trip", "", Value::Null, false).unwrap();
    for (to, project) in [("agent:scout", "trip"), ("agent:ranger", "web")] {
        crate::core::routes::set(&app, &owner, json!({"target": to, "project": project})).unwrap();
    }
    let alias = json!({"alias": "guide", "target": "agent:scout"});
    assert_eq!(console.call("POST", "/aliases", alias).await.0, 200);
    let made = pairing::call(&app, &owner, "connect_code", json!({"agent": "scout"})).await.unwrap();
    assert!(made.structured["code"].is_string());
    messaging::send(&app, &agent(&app, "codex"), json!({"task": "hi", "to": "agent:scout"})).await.unwrap();

    assert_eq!(remove("scout").await, (200, json!({"agent": "scout", "removed": true})));
    for key in &keys {
        assert!(access::authenticate(&app, key).unwrap().is_none());
    }
    assert!(access::authenticate(&app, &other).unwrap().is_some());
    let (_, all) = console.get("/agents").await;
    let left: Vec<&Value> = all["keys"].as_array().unwrap().iter().map(|k| &k["agent"]).collect();
    assert_eq!(left, ["ranger"]);
    let count = |sql: &str| app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!(count("SELECT count(*) FROM routes"), 1);
    assert_eq!(count("SELECT count(*) FROM target_aliases"), 0);
    assert_eq!(count("SELECT count(*) FROM pair_codes WHERE agent='scout'"), 0);
    assert_eq!(count("SELECT count(*) FROM inbox_items WHERE owner='scout'"), 1);
    assert_eq!(count("SELECT count(*) FROM audit WHERE action='agent_remove' AND target='scout'"), 1);

    assert_eq!(remove("scout").await, (404, error("agent_not_found")));
    assert_eq!(remove("claude").await, (409, error("agent_from_config")));
    assert_eq!(remove("owner").await, (409, error("agent_from_config")));
    assert!(pairing::issue(&app, "scout", None, None, "owner").is_ok());
}

#[tokio::test]
async fn agent_settings_and_setup() {
    let app = setup();
    let console = Console::new(&app).await;
    pairing::issue(&app, "scout", None, None, "owner").unwrap();
    let level = |body: Value| console.call("PATCH", "/agents/memory", body);
    let set = level(json!({"agent": "scout", "recall": "lazy"})).await;
    assert_eq!(set, (200, json!({"agent": "scout", "recall": "lazy", "save": "proactive"})));
    assert_eq!(level(json!({"agent": "scout", "save": "never"})).await, (400, error("invalid_request")));
    assert_eq!(level(json!({"agent": "scout", "save": null})).await, (400, error("invalid_request")));
    let rename =
        |agent: &str, name: String| console.call("POST", format!("/agents/{agent}/rename"), json!({"name": name}));
    assert_eq!(rename("scout", "x".repeat(101)).await, (400, error("invalid_request")));
    let (status, fixed) = rename("claude", "clyde".into()).await;
    assert_eq!((status, &fixed["error"], fixed["detail"].is_string()), (400, &json!("agent_not_renamed"), true));
    assert_eq!(rename("scout", "ranger".into()).await, (200, json!({"old": "scout", "new": "ranger", "keys": 1})));

    let (status, setup) = console.get("/agents/setup").await;
    assert_eq!((status, &setup["public_origin"]), (200, &json!("https://crabwire.example.com")));
    assert_eq!(setup["chatgpt"]["connector_url"], "https://crabwire.example.com/mcp");
    assert!(setup["prompts"]["slack"].is_string() && setup["any"]["prompt"].is_string());
    assert!(setup["local_drivers"].as_array().unwrap().contains(&json!("codex")));
    for row in setup["coding_agents"].as_array().unwrap() {
        assert!(!row["snippet"].as_str().unwrap().contains("{url}"));
        assert!(row["auth"] == "oauth" || row["auth"] == "key");
    }
}

// ---- Board ----

#[tokio::test]
async fn the_board_shows_each_agent_once() {
    let mut cfg = routine_config();
    cfg["blocks"].as_object_mut().unwrap().shift_remove("two");
    let app =
        app_with(cfg, vec![fake("capy", true, captains()), fake("away", false, vec![target("captain", "c", "Cy")])]);
    let owner = access::owner_session("t");
    for slug in ["web", "old"] {
        let links = json!({"repos": ["acme/web"], "claude_project": "https://user:pw@claude.example"});
        projects::create(&app, &owner, slug, slug, "", links, false).unwrap();
    }
    let console = Console::new(&app).await;
    pairing::issue(&app, "claude", Some("web"), None, "owner").unwrap();
    pairing::issue(&app, "scout", Some("web"), None, "claude").unwrap();
    let route = |to: &str| json!({"target": to, "project": "web"});
    for to in ["agent:claude", "capy:captain:jam_1"] {
        crate::core::routes::set(&app, &owner, route(to)).unwrap();
    }
    memory::call(
        &app,
        &owner,
        "memory_write",
        json!({"title": "Note", "body": "text", "scope": "project:web", "namespace": "notes", "key": "note"}),
    )
    .await
    .unwrap();
    let archived = json!({"slug": "old", "archived": true});
    projects::call(&app, &owner, "project_update", archived).await.unwrap();

    let (status, board) = console.get("/board").await;
    assert_eq!(status, 200);
    assert_eq!(
        (&board["runtime"]["mcp_url"], &board["runtime"]["online"]),
        (&json!("https://crabwire.example.com/mcp"), &json!(true))
    );
    let list = board["projects"].as_array().unwrap();
    assert_eq!((list.len(), &list[0]["slug"], &list[0]["memory_count"]), (1, &json!("web"), &json!(1)));
    let items: Vec<_> =
        list[0]["agents"].as_array().unwrap().iter().map(|a| (&a["id"], &a["role"], &a["state"])).collect();
    assert_eq!(
        items,
        [
            (&json!("one:routine:nightly"), &json!("primary routine"), &json!("off")),
            (&json!("capy:captain:jam_1"), &json!("captain"), &json!("on")),
            (&json!("agent:scout"), &json!("MCP client"), &Value::Null),
        ]
    );
    assert_eq!(list[0]["agents"][0]["by"]["id"], "config");
    assert_eq!(
        (&list[0]["agents"][1]["by"]["id"], &list[0]["agents"][1]["by"]["identity"]["kind"]),
        (&json!("owner"), &json!("owner"))
    );
    let loose: Vec<&Value> =
        board["unassigned"].as_array().unwrap().iter().filter(|i| i["role"] == "captain").map(|i| &i["id"]).collect();
    assert_eq!(loose, [&json!("away:captain:c"), &json!("capy:captain:jam_2")]);
    let away = board["unassigned"].as_array().unwrap().iter().find(|i| i["id"] == "away:captain:c").unwrap();
    assert_eq!(away["state"], "off");

    let (status, web) = console.get("/projects/web").await;
    assert_eq!((status, &web), (200, &console.get("/board/projects/web").await.1));
    assert_eq!(web["routes"][0]["from"]["id"], "any-agent");
    assert_eq!((web["routes"].as_array().unwrap().len(), web["memory"].as_array().unwrap().len()), (2, 1));
    let actions: Vec<&Value> = web["history"].as_array().unwrap().iter().map(|h| &h["action"]).collect();
    assert_eq!(actions, ["route_set", "route_set"]);
    assert_eq!(console.get("/projects/old").await.1["project"]["archived"], true);
    for slug in ["none", "Bad!"] {
        assert_eq!(console.get(&format!("/projects/{slug}")).await, (404, error("project not found")));
    }
    let (_, all) = console.get("/projects").await;
    assert_eq!(all["projects"].as_array().unwrap().len(), 2);
    let row = all["projects"].as_array().unwrap().iter().find(|p| p["slug"] == "web").unwrap();
    assert_eq!(row["links"], json!({"repos": ["acme/web"]}));
    assert!(all["systems"].as_array().unwrap().iter().any(|s| s["systems"]["repos"] == "acme/web"));
}

#[tokio::test]
async fn projects_get_their_slug_from_the_name() {
    let app = setup();
    let console = Console::new(&app).await;
    for (name, slug) in [("  Trip to  Porto! ", "trip-to-porto"), ("旅行", "project-1"), ("General", "project-2")] {
        assert_eq!(console.call("POST", "/projects", json!({"name": name})).await, (200, json!({"slug": slug})));
    }
    assert_eq!(console.get("/projects/trip-to-porto").await.1["project"]["name"], "Trip to Porto!");
    for name in ["trip to porto", " "] {
        let (status, body) = console.call("POST", "/projects", json!({"name": name})).await;
        assert_eq!((status, &body["error"], body["detail"].is_string()), (400, &json!("project_not_created"), true));
    }
    let extra = json!({"name": "a", "private": true});
    assert_eq!(console.call("POST", "/projects", extra).await, (400, error("invalid_request")));
}

#[tokio::test]
async fn a_project_shows_who_is_active_in_it() {
    // The test adds a picture, which must not be there the next time.
    let dir = tempfile::tempdir().unwrap();
    let app = app_with(json!({"data_dir": dir.path()}), vec![]);
    let owner = access::owner_session("t");
    for slug in ["trip", "other"] {
        projects::create(&app, &owner, slug, slug, "", Value::Null, false).unwrap();
    }
    for (name, slug) in [("muse", "trip"), ("late", "other")] {
        let (id, key) = pairing::issue(&app, name, Some(slug), None, "owner").unwrap();
        let who = access::authenticate(&app, &key).unwrap().unwrap();
        let note = json!({
            "title": "Note", "body": "text", "scope": format!("project:{slug}"), "namespace": "notes", "key": name,
        });
        memory::call(&app, &who, "memory_write", note).await.unwrap();
        pairing::call(&app, &owner, "connect_revoke", json!({"key_id": id})).await.unwrap();
        pairing::issue(&app, name, None, None, "owner").unwrap();
    }
    let note = json!({"title": "Mine", "body": "text", "scope": "project:trip", "namespace": "notes", "key": "mine"});
    memory::call(&app, &owner, "memory_write", note).await.unwrap();
    let message = json!({"task": "hi", "to": "agent:claude", "project": "trip"});
    messaging::send(&app, &agent(&app, "codex"), message).await.unwrap();
    let console = Console::new(&app).await;
    let agents = console.get("/projects/trip").await.1["agents"].clone();
    let found: Vec<_> = agents.as_array().unwrap().iter().map(|a| (&a["id"], &a["role"])).collect();
    let active = json!("active");
    assert_eq!(
        found,
        [(&json!("agent:claude"), &active), (&json!("agent:codex"), &active), (&json!("agent:muse"), &active)]
    );
    // A drawing gives way to the logo in the console, a picture of the owner does not.
    assert!(agents.as_array().unwrap().iter().all(|a| a.get("avatar_url").is_none_or(Value::is_null)));
    let folder = app.cfg.data_dir().join("avatars");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("muse.png"), b"mine").unwrap();
    let agents = console.get("/projects/trip").await.1["agents"].clone();
    assert!(agents[2]["avatar_url"].as_str().unwrap().starts_with("/avatars/muse.png?v="));
    let board = console.get("/board").await.1;
    let trip = board["projects"].as_array().unwrap().iter().find(|p| p["slug"] == "trip").unwrap();
    assert_eq!(trip["agents"], agents);
}

#[tokio::test]
async fn slack_channels_and_direct_messages_are_sources() {
    let space = |team: &str| json!({"team_id": team, "intake": "none", "identities": {"bot": {"token_env": "NONE"}}});
    let app = app_with(
        json!({"blocks": {"slack": {
            "workspaces": {"acme": space("T1AA"), "side": space("T2BB")},
            "workspace_projects": {"side": "web"}, "channel_projects": {"acme": {"C77": "web"}},
        }}}),
        vec![],
    );
    projects::create(&app, &access::owner_session("t"), "web", "Web", "", Value::Null, false).unwrap();
    let console = Console::new(&app).await;
    let (_, board) = console.get("/board").await;
    let ids = |list: &Value| -> Vec<String> {
        list.as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(ids(&board["projects"][0]["sources"]), ["slack:acme:C77", "slack:side:dm"]);
    assert_eq!(ids(&board["unassigned"]), ["slack:acme:dm"]);
    assert_eq!(console.get("/projects").await.1["systems"][0]["systems"]["slack channels"], "C77");
}

#[tokio::test]
async fn a_removed_target_has_no_state() {
    let app = setup();
    let owner = access::owner_session("t");
    for (to, project) in [("capy:captain:gone", "web"), ("agent:claude", "api")] {
        crate::core::routes::set(&app, &owner, json!({"target": to, "project": project})).unwrap();
    }
    let console = Console::new(&app).await;
    let (_, board) = console.get("/board").await;
    let state = |slug: &str| {
        let list = board["projects"].as_array().unwrap();
        list.iter().find(|p| p["slug"] == slug).unwrap()["agents"][0]["state"].clone()
    };
    assert_eq!((state("web"), state("api")), (Value::Null, json!("on")));
}

#[tokio::test]
async fn channels_and_repositories_are_sources() {
    let discord =
        json!({"token_env": "NONE", "spaces": {"home": {"guild_id": "1", "channels": {"77": {"project": "web"}}}}});
    let repos = json!({"spaces": {"site": {"repo": "acme/site", "project": "web"}, "lib": {"repo": "acme/lib"}}});
    let app = app_with(json!({"blocks": {"discord": discord, "github": repos}}), vec![]);
    let owner = access::owner_session("t");
    projects::create(&app, &owner, "web", "Web", "", json!({"repos": ["acme/site", "acme/docs"]}), false).unwrap();
    crate::core::routes::set(&app, &owner, json!({"target": "agent:claude", "project": "web"})).unwrap();
    let console = Console::new(&app).await;
    let (status, board) = console.get("/board").await;
    assert_eq!(status, 200);
    let sources = board["projects"][0]["sources"].as_array().unwrap();
    let repos = sources.iter().find(|s| s["id"] == "github").unwrap();
    assert_eq!((&repos["label"], &repos["detail"]), (&json!("2 repos"), &json!("acme/site, acme/docs")));
    assert!(board["unassigned"].as_array().unwrap().iter().any(|i| i["id"] == "github:acme/lib"));
    let channel = sources.iter().find(|s| s["id"] == "discord:home:77").unwrap();
    assert_eq!((&channel["label"], &channel["detail"]), (&json!("#77"), &json!("home")));
    let ids = |page: Value| -> Vec<String> {
        page["routes"].as_array().unwrap().iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect()
    };
    assert_eq!(ids(console.get("/projects/web").await.1), Vec::<String>::new());
    let (listen, reply) = ("listen:discord:home:77:agent:claude", "reply:agent:claude:discord:home:77");
    for (mode, want) in [("assist", vec![listen, reply]), ("watch", vec![listen])] {
        let set = json!({"block": "discord", "space": "home", "channel": "77", "mode": mode});
        assert_eq!(console.call("POST", "/modes", set).await.0, 200);
        assert_eq!(ids(console.get("/projects/web").await.1), want);
    }
}

// ---- Routing ----

#[tokio::test]
async fn aliases_and_targets() {
    let app = setup();
    let console = Console::new(&app).await;
    let add = |alias: &str, target: &str| console.call("POST", "/aliases", json!({"alias": alias, "target": target}));
    let (status, row) = add(" Boss ", "capy:captain:jam_1").await;
    assert_eq!((status, &row["alias"], &row["target"]), (200, &json!("boss"), &json!("capy:captain:jam_1")));
    for (alias, target, status, code) in [
        ("boss", "capy:captain:jam_1", 409, "alias_taken"),
        ("captain", "capy:captain:jam_1", 409, "alias_taken"),
        ("ada", "capy:captain:jam_2", 409, "alias_taken"),
        ("no good", "capy:captain:jam_1", 400, "invalid_alias"),
        ("fresh", "capy:captain:none", 400, "target_not_found"),
        ("fresh", "ada", 400, "target_not_found"),
    ] {
        assert_eq!(add(alias, target).await, (status, error(code)), "{alias} {target}");
    }
    assert_eq!(console.get("/aliases").await.1["aliases"].as_array().unwrap().len(), 1);
    let (_, targets) = console.get("/targets").await;
    let ada = targets["targets"].as_array().unwrap().iter().find(|t| t["id"] == "jam_1").unwrap();
    assert_eq!((&ada["slugs"], &ada["console_avatar_url"]), (&json!(["ada", "boss"]), &Value::Null));
    let remove = || console.call("DELETE", "/aliases/boss", Value::Null);
    assert_eq!(remove().await, (200, json!({"alias": "boss", "removed": true})));
    assert_eq!(remove().await, (404, error("alias_not_found")));
}

#[tokio::test]
async fn routes_are_replaced_and_removed() {
    let app = setup();
    let console = Console::new(&app).await;
    let set = |body: Value| console.call("POST", "/routes", body);
    let to = |id: &str| json!({"destination": "capy", "target": {"captain": id}, "project": "web", "defaults": {"model": "m"}});
    let (status, first) = set(to("jam_1")).await;
    assert_eq!((status, first["id"].is_i64()), (200, true));
    assert_eq!(set(to("jam_2")).await, (200, first.clone()));
    let (_, all) = console.get("/routes").await;
    assert_eq!(all["routes"].as_array().unwrap().len(), 1);
    let row = &all["routes"][0];
    assert_eq!(row["target"], json!({"destination": "capy", "kind": "captain", "id": "jam_2", "name": "Bob"}));
    assert_eq!((&row["defaults"], &row["updated_by"]), (&json!({"model": "m"}), &json!("owner")));
    assert_eq!(set(json!({"destination": "agent", "target": {"agent": "claude"}, "agent": "codex"})).await.0, 200);
    for body in [
        json!({"destination": "capy"}),
        json!({"destination": "capy", "target": {}}),
        json!({"destination": "capy", "target": {"captain": 1}}),
        json!({"destination": "capy", "target": {"captain": "a", "thread": "b"}}),
        json!({"destination": "capy", "target": {"captain": "jam_1"}, "defaults": {"speed": 1}}),
    ] {
        assert_eq!(set(body.clone()).await, (400, error("invalid_request")), "{body}");
    }
    for (body, code) in [(to("gone"), "captain_target"), (to("captain"), "captain_target")] {
        let (status, got) = set(body).await;
        assert_eq!((status, &got["error"], got["detail"].is_string()), (400, &json!(code), true));
    }
    let unsaved = json!({"destination": "capy", "target": {"captain": "jam_1"}, "project": "none"});
    assert_eq!(set(unsaved).await.1["error"], "route_not_saved");
    assert_eq!(set(json!({"destination": "gone", "target": {"captain": "jam_1"}})).await.1["error"], "route_not_saved");
    let path = format!("/routes/{}", first["id"]);
    assert_eq!(console.call("DELETE", &path, Value::Null).await, (200, json!({"id": first["id"], "removed": true})));
    for path in [path.as_str(), "/routes/abc", "/routes/+1"] {
        assert_eq!(console.call("DELETE", path, Value::Null).await, (404, error("route_not_found")));
    }
}

#[tokio::test]
async fn visibility_modes_and_main_agents() {
    let discord = json!({"token_env": "NONE", "spaces": {"home": {"guild_id": "1"}}});
    let repos = json!({"spaces": {"site": {"repo": "acme/site"}}});
    let app = app_with(json!({"blocks": {"discord": discord, "github": repos}}), vec![fake("capy", true, captains())]);
    let console = Console::new(&app).await;
    let show = |body: Value| console.call("POST", "/visibility", body);
    let shared = json!({"resource": "target:ada", "visibility": "shared"});
    assert_eq!(show(shared.clone()).await, (200, shared));
    assert_eq!(show(json!({"resource": "target:ada", "visibility": ["telegram:12"]})).await.0, 200);
    for body in [json!({"resource": "target:ada", "visibility": false}), json!({"resource": "target:ada"})] {
        assert_eq!(show(body).await, (400, error("invalid_request")));
    }
    for body in [
        json!({"resource": "target:ada", "visibility": "public"}),
        json!({"resource": "robot:ada", "visibility": "shared"}),
        json!({"resource": "tool:send", "visibility": "shared"}),
        json!({"resource": "target:nobody", "visibility": "shared"}),
    ] {
        assert_eq!(show(body.clone()).await.1["error"], "visibility_not_saved", "{body}");
    }
    let (_, all) = console.get("/visibility").await;
    let ada = all["resources"].as_array().unwrap().iter().find(|r| r["resource"] == "target:ada").unwrap();
    assert_eq!(
        (&ada["visibility"], &ada["source"], &ada["fixed"]),
        (&json!(["telegram:12"]), &json!("override"), &json!(false))
    );
    assert_eq!(all["defaults"]["tool"], "private");

    let (status, modes) = console.get("/modes").await;
    assert_eq!((status, &modes["schema"]["dm_modes"]), (200, &json!(["off", "watch"])));
    let set = |body: Value| console.call("POST", "/modes", body);
    let place = |mode: Value| json!({"block": "github", "space": "site", "mode": mode});
    for mode in [json!(false), json!("loud"), Value::Null] {
        assert_eq!(set(place(mode)).await, (400, error("invalid_request")));
    }
    let (status, saved) = set(place(json!("watch"))).await;
    assert_eq!(
        (status, &saved["space"]["mode"], &saved["space"]["source"]),
        (200, &json!("watch"), &json!("override"))
    );
    let (status, reset) = set(place(json!("inherit"))).await;
    assert_eq!((status, reset["space"]["source"] != "override"), (200, true));
    assert_eq!(set(place(json!("inherit"))).await.0, 200);
    let mut triage = place(json!("triage"));
    triage["actions"] = json!(["shout"]);
    assert_eq!(set(triage).await, (400, error("invalid_request")));
    let lost = json!({"block": "github", "space": "none", "mode": "watch"});
    assert_eq!(set(lost).await.1["error"], "mode_not_saved");
    let mut nobody = place(json!("assist"));
    nobody["target"] = "captain".into();
    assert_eq!(set(nobody).await.1["error"], "captain_target");

    let (status, mains) = console.get("/chat-routing").await;
    assert_eq!((status, mains["blocks"].is_array(), mains["targets"].is_array()), (200, true, true));
    let main = |body: Value| console.call("PUT", "/chat-routing", body);
    assert_eq!(main(json!({"block": "discord", "space": "home", "chat": ""})).await, (400, error("invalid_request")));
    let lost = json!({"block": "nochat", "space": "home", "chat": "", "target": "ada"});
    assert_eq!(main(lost).await.1["error"], "chat_main_not_saved");
}

#[tokio::test]
async fn a_grok_routine_asks_for_its_webhook() {
    let mut cfg = test_config(json!({"blocks": {"grok-routine": {"routines": {"daily": {"auth": "key"}}}}}));
    cfg.env.insert("CRABWIRE_PUBLIC_URL".into(), "https://crabwire.example.com".into());
    let app = App::for_tests(cfg);
    let console = Console::new(&app).await;
    let (status, made) = console.call("POST", "/grok-routines/daily/webhook", json!({})).await;
    assert_eq!(status, 200, "{made}");
    assert!(made["link"].as_str().unwrap().starts_with("/claim/"), "{made}");
    assert_eq!(console.call("POST", "/grok-routines/other/webhook", json!({})).await.0, 404);
    for (name, value) in [("URL", "https://example.com/hook"), ("SECRET", "s")] {
        crate::core::claims::store_secret(&app, &format!("GROK_ROUTINE_DAILY_{name}"), value).unwrap();
    }
    let (status, why) = console.call("POST", "/grok-routines/daily/webhook", json!({})).await;
    assert_eq!((status, &why["error"]), (409, &json!("webhook_complete")));
}
