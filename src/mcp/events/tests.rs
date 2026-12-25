use super::*;
use crate::{app::App, config::test_config, types::Limits};
use axum::{Router, body::Bytes, extract::State as Shared, http::HeaderMap, response::IntoResponse, routing::post};
use std::sync::atomic::{AtomicU16, Ordering};

/// A receiver that answers challenges and keeps what it gets.
#[derive(Default)]
struct Receiver {
    /// Status for everything but challenges; 0 means 200.
    status: AtomicU16,
    challenges: AtomicU16,
    /// How to answer a challenge: `ok`, `wrong`, `huge`, `redirect`, `http`.
    manner: Mutex<&'static str>,
    got: Mutex<Vec<(HeaderMap, Bytes)>>,
}

async fn receive(Shared(r): Shared<Arc<Receiver>>, headers: HeaderMap, body: Bytes) -> axum::response::Response {
    let json: Value = serde_json::from_slice(&body).unwrap();
    if json["type"] == "verification" {
        r.challenges.fetch_add(1, Ordering::SeqCst);
        assert!(headers["webhook-id"].to_str().unwrap().starts_with("msg_verification_"));
        let manner = *r.manner.lock().unwrap();
        return match manner {
            "wrong" => json!({"challenge": "x"}).to_string().into_response(),
            "huge" => {
                json!({"challenge": json["challenge"], "pad": "x".repeat(CHALLENGE_MAX)}).to_string().into_response()
            }
            "redirect" => (axum::http::StatusCode::FOUND, [("location", "/")]).into_response(),
            "http" => axum::http::StatusCode::IM_A_TEAPOT.into_response(),
            _ => json!({"challenge": json["challenge"], "extra": 1}).to_string().into_response(),
        };
    }
    r.got.lock().unwrap().push((headers, body));
    let status = match r.status.load(Ordering::SeqCst) {
        0 => 200,
        n => n,
    };
    axum::http::StatusCode::from_u16(status).unwrap().into_response()
}

struct Fixture {
    app: SharedApp,
    receiver: Arc<Receiver>,
    url: String,
}

async fn fixture() -> Fixture {
    let receiver = Arc::new(Receiver::default());
    let router = Router::new().route("/hook", post(receive)).with_state(receiver.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/hook", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Fixture { app: App::for_tests(test_config(json!({}))), receiver, url }
}

fn agent(name: &str) -> Caller {
    Caller {
        agent: name.into(),
        auth: AuthKind::Key,
        client_id: format!("key:{name}"),
        owner: false,
        ..Caller::system("mcp")
    }
}

impl Fixture {
    async fn call(&self, who: &Caller, name: &str, params: Value) -> Result<Value, Value> {
        method(&self.app, who, None, name, &params).await.unwrap().map_err(|e| rpc_error(&e))
    }

    fn request(&self, delivery: Value) -> Value {
        let mut out = json!({
            "name": EVENT, "arguments": {"mailbox_id": "codex"}, "delivery": {"mode": "webhook", "url": self.url},
        });
        out["delivery"].as_object_mut().unwrap().extend(delivery.as_object().unwrap().clone());
        out
    }

    async fn subscribe(&self, delivery: Value) -> Result<Value, Value> {
        self.call(&agent("codex"), "events/subscribe", self.request(delivery)).await
    }

    fn sub(&self, id: &Value) -> Subscription {
        Subscription::get(&self.app, id.as_str().unwrap()).unwrap().unwrap()
    }

    fn queue(&self, sub: &Subscription, cursors: &[i64]) {
        self.app
            .store
            .tx(|c| {
                cursors.iter().try_for_each(|n| {
                    let item = json!({
                        "cursor": n, "handle": "h_0f3a9c1be27d4456", "kind": "message", "at": "2026-01-05T10:00:03+00:00",
                    });
                    enqueue(c, sub, &item)
                })
            })
            .unwrap();
    }

    fn sql(&self, sql: &str) {
        self.app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    }

    fn count(&self, filter: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM event_queue WHERE {filter}");
        self.app.store.with(|c| Ok(c.query_row(&sql, [], |r| r.get(0))?)).unwrap()
    }

    fn got(&self) -> Vec<(HeaderMap, Bytes)> {
        std::mem::take(&mut *self.receiver.got.lock().unwrap())
    }
}

#[tokio::test]
async fn lists_the_event_for_callers_with_an_inbox() {
    let f = fixture().await;
    let list = async |who: &Caller, params: Value| {
        f.call(who, "events/list", params).await.unwrap()["events"].as_array().unwrap().len()
    };
    assert_eq!(list(&agent("codex"), json!({})).await, 1);
    assert_eq!(list(&agent("codex"), json!({"cursor": "x"})).await, 0);
    let limited = |tools: &[&str]| Caller {
        limits: Limits { tools: Some(tools.iter().map(|t| t.to_string()).collect()), ..Default::default() },
        ..agent("codex")
    };
    assert_eq!(list(&limited(&["send"]), json!({})).await, 0);
    assert_eq!(list(&limited(&["inbox"]), json!({})).await, 1);
    assert_eq!(list(&Caller { auth: AuthKind::Companion, ..agent("codex") }, json!({})).await, 0);
    assert!(method(&f.app, &agent("codex"), None, "tools/list", &json!({})).await.is_none());
}

#[tokio::test]
async fn refusals_have_their_codes() {
    let f = fixture().await;
    let codex = agent("codex");
    let check = async |change: Value, code: i64| {
        let mut request = f.request(json!({}));
        request.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        let e = f.call(&codex, "events/subscribe", request).await.unwrap_err();
        assert_eq!(e["code"], code, "{change}: {e}");
        e
    };
    assert_eq!(check(json!({"name": "other"}), -32023).await["data"], json!({"kind": "event"}));
    check(json!({"name": 5}), -32602).await;
    check(json!({"arguments": {}}), -32602).await;
    check(json!({"arguments": {"mailbox_id": "codex", "x": 1}}), -32602).await;
    assert_eq!(check(json!({"arguments": {"mailbox_id": "claude"}}), -32024).await["message"], "Forbidden");
    let url = f.url.clone();
    let mode = check(json!({"delivery": {"mode": "poll", "url": url}}), -32026).await;
    assert_eq!((&mode["message"], &mode["data"]), (&json!("Unsupported"), &json!({"feature": "deliveryMode"})));
    for delivery in [
        json!({"url": url}),
        json!({"mode": "webhook"}),
        json!({"mode": "webhook", "url": url, "signing": "v2"}),
        json!({"mode": "webhook", "url": url, "secret": "whsec_c2hvcnQ="}),
        json!({"mode": "webhook", "url": url, "signing": "v1", "secret": format!("whsec_{}", util::b64([1; 32]))}),
        json!({"mode": "webhook", "url": "http://example.com/"}),
        json!({"mode": "webhook", "url": "https://example.com:0/"}),
        json!({"mode": "webhook", "url": "https://u@example.com/"}),
    ] {
        check(json!({"delivery": delivery}), -32602).await;
    }
    for cursor in [json!("x"), json!("-1"), json!("msg_0"), json!("msg_01"), json!(5), json!("99999999999999999999")] {
        check(json!({"cursor": cursor}), -32602).await;
    }
    for ttl in [json!(0), json!(-1), json!(1.5), json!(true), json!("1")] {
        check(json!({"ttlMs": ttl}), -32602).await;
    }
    let blocked = check(json!({"delivery": {"mode": "webhook", "url": "https://127.0.0.1/"}}), -32015).await;
    assert_eq!(
        (&blocked["message"], &blocked["data"]),
        (&json!("CallbackEndpointError"), &json!({"reason": "blocked_destination"}))
    );
    check(json!({"delivery": {"mode": "webhook", "url": "http://127.0.0.1:1/"}}), -32015).await;
    let no_inbox = Caller { auth: AuthKind::InboxKey, ..codex.clone() };
    assert_eq!(f.call(&no_inbox, "events/subscribe", f.request(json!({}))).await.unwrap_err()["code"], -32024);
    assert_eq!(f.receiver.challenges.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_callback_must_answer_the_challenge() {
    let f = fixture().await;
    for (manner, data) in [
        ("wrong", json!({"reason": "challenge_failed"})),
        ("huge", json!({"reason": "challenge_failed"})),
        ("redirect", json!({"reason": "redirect"})),
        ("http", json!({"reason": "http_error", "status": 418})),
    ] {
        *f.receiver.manner.lock().unwrap() = manner;
        let e = f.subscribe(json!({})).await.unwrap_err();
        assert_eq!((&e["code"], &e["data"]), (&json!(-32015), &data));
    }
    assert!(Subscription::all_active(&f.app).unwrap().is_empty());
}

#[tokio::test]
async fn subscribing_twice_refreshes() {
    let f = fixture().await;
    let first = f.subscribe(json!({})).await.unwrap();
    assert!(is_subscription_id(first["id"].as_str().unwrap()));
    assert!(first["refreshBefore"].as_str().unwrap().ends_with('Z'));
    assert_eq!((&first["cursor"], &first["truncated"]), (&Value::Null, &json!(false)));
    assert!(first.get("deliveryStatus").is_none() && first.get("secret").is_none());

    let mut long = f.request(json!({}));
    long["ttlMs"] = json!(u64::MAX);
    long["cursor"] = json!("7");
    let second = f.call(&agent("codex"), "events/subscribe", long).await.unwrap();
    assert_eq!((&second["id"], &second["cursor"]), (&first["id"], &json!("msg_7")));
    assert_eq!(second["deliveryStatus"], json!({"active": true, "lastDeliveryAt": null, "lastError": null}));
    assert_eq!(f.receiver.challenges.load(Ordering::SeqCst), 1);
    let left = f.sub(&first["id"]).expires_at - util::now();
    assert!((MAX_LIFETIME - 60.0..=MAX_LIFETIME).contains(&left));

    // Another caller has a subscription of its own and cannot remove this one.
    let owner = Caller { owner: true, ..agent("claude") };
    assert!(f.call(&owner, "events/unsubscribe", json!({"id": first["id"]})).await.is_ok());
    f.sub(&first["id"]);
    let mismatch = json!({"id": format!("sub_{}", "0".repeat(32)), "name": EVENT, "arguments": {"mailbox_id": "codex"},
                          "delivery": {"mode": "webhook", "url": f.url}});
    assert_eq!(f.call(&agent("codex"), "events/unsubscribe", mismatch).await.unwrap_err()["code"], -32602);
    assert_eq!(f.call(&agent("codex"), "events/unsubscribe", json!({})).await.unwrap_err()["code"], -32602);
    for _ in 0..2 {
        assert_eq!(f.call(&agent("codex"), "events/unsubscribe", f.request(json!({}))).await.unwrap(), json!({}));
    }
    assert!(Subscription::all_active(&f.app).unwrap().is_empty());
}

#[tokio::test]
async fn delivers_a_signed_event_once() {
    let f = fixture().await;
    let id = f.subscribe(json!({"signing": "v1"})).await.unwrap();
    let secret = id["secret"].as_str().unwrap().to_string();
    let sub = f.sub(&id["id"]);
    f.queue(&sub, &[4182]);
    f.queue(&sub, &[4182]);
    let job = claim(&f.app).unwrap().unwrap();
    assert!(claim(&f.app).unwrap().is_none(), "one event, claimed once");
    attempt(&f.app, &sub, &job).await.unwrap();

    let (headers, body) = f.got().remove(0);
    let event_id = headers["webhook-id"].to_str().unwrap();
    assert!(event_id.starts_with("crabwire_evt_") && event_id.len() == "crabwire_evt_".len() + 24);
    let want = format!(
        "{{\"cursor\":\"msg_4182\",\"data\":{{\"conversation\":\"h_0f3a9c1be27d4456\",\"kind\":\"message\",\
         \"mailbox_id\":\"codex\",\"message_id\":\"msg_4182\"}},\"eventId\":\"{event_id}\",\
         \"name\":\"switchboard.message.created\",\"timestamp\":\"2026-01-05T10:00:03Z\"}}"
    );
    assert_eq!(body, want);
    assert_eq!(headers["accept-encoding"], "identity");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-mcp-subscription-id"], sub.id);
    let at = headers["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    let expected = delivery::sign(&f.app, &Signing::V1(vec![secret]), event_id, at, &body).unwrap();
    assert_eq!(headers["webhook-signature"], expected[2].1);
    assert!(headers.get("webhook-key-id").is_none());

    assert_eq!(f.count("1"), 0);
    assert!(f.sub(&id["id"]).last_delivery_at.is_some());
    let read = delivery::call(&f.app, &agent("codex"), "event_get", json!({"webhook_id": event_id})).await.unwrap();
    assert_eq!((&read.structured["kind"], &read.structured["payload"]["eventId"]), (&json!("event"), &json!(event_id)));
}

#[tokio::test]
async fn a_changed_secret_overlaps_for_an_hour() {
    let f = fixture().await;
    let secret = |n: u8| format!("whsec_{}", util::b64([n; 32]));
    let id = f.subscribe(json!({"secret": secret(1)})).await.unwrap()["id"].clone();
    let signatures = || {
        let headers = signed_headers(&f.app, &f.sub(&id), &util::new_id("m", 9), "event", b"{}").unwrap();
        headers[2].1.split(' ').map(|s| s.split(',').next().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(signatures(), ["v1a", "v1"]);
    let again = f.subscribe(json!({"secret": secret(2)})).await.unwrap();
    assert!(again.get("secret").is_none());
    assert_eq!(signatures(), ["v1a", "v1", "v1"]);
    f.subscribe(json!({})).await.unwrap();
    assert_eq!(signatures(), ["v1a", "v1", "v1"], "nothing said keeps the mode");
    f.sql("UPDATE event_subscriptions SET old_secret_until=1");
    assert_eq!(signatures(), ["v1a", "v1"]);
    let v1 = f.subscribe(json!({"signing": "v1"})).await.unwrap();
    assert!(v1.get("secret").is_none(), "the stored secret stays");
    assert_eq!(signatures(), ["v1"]);
    f.subscribe(json!({"signing": "v1a"})).await.unwrap();
    assert_eq!(signatures(), ["v1a"]);
}

#[tokio::test]
async fn failures_are_retried_then_buried() {
    let f = fixture().await;
    let id = f.subscribe(json!({})).await.unwrap()["id"].clone();
    let sub = f.sub(&id);
    f.queue(&sub, &[1]);
    f.receiver.status.store(503, Ordering::SeqCst);
    for (n, wait) in BACKOFF.iter().enumerate() {
        let before = util::now();
        let job = claim(&f.app).unwrap().unwrap();
        assert_eq!(job.attempts as usize, n + 1);
        assert!(claim(&f.app).unwrap().is_none(), "the next attempt is already planned");
        let next: f64 =
            f.app.store.with(|c| Ok(c.query_row("SELECT next_at FROM event_queue", [], |r| r.get(0))?)).unwrap();
        assert!((next - before - wait).abs() < 1.0);
        attempt(&f.app, &sub, &job).await.unwrap();
        assert_eq!(f.count("dead_at IS NOT NULL"), i64::from(n == 4));
        f.sql("UPDATE event_queue SET next_at=0");
    }
    assert!(claim(&f.app).unwrap().is_none());
    let got = f.got();
    assert_eq!(got.len(), 5);
    assert!(got.iter().all(|(h, b)| *b == got[0].1 && h["webhook-id"] == got[0].0["webhook-id"]));
    let sub = f.sub(&id);
    assert!(sub.active && sub.failed_since.is_some());
    assert_eq!(sub.last_error.as_deref(), Some("http_5xx"));
    let status = &f.subscribe(json!({})).await.unwrap()["deliveryStatus"];
    assert_eq!(status["lastError"], "http_5xx");
    assert!(status["failedSince"].as_str().unwrap().ends_with('Z'));

    // Asking for a replay brings a dead letter back.
    f.queue(&sub, &[1]);
    assert_eq!(f.count("dead_at IS NULL AND attempts=0"), 1);
}

#[tokio::test]
async fn attempts_lost_to_crashes_count() {
    let f = fixture().await;
    let sub = f.sub(&f.subscribe(json!({})).await.unwrap()["id"]);
    f.queue(&sub, &[1]);
    f.sql("UPDATE event_queue SET attempts=5");
    assert!(claim(&f.app).unwrap().is_none());
    assert_eq!(f.count("dead_at IS NOT NULL"), 1);
    assert!(f.got().is_empty());
}

#[tokio::test]
async fn final_answers_end_an_event_or_the_subscription() {
    let f = fixture().await;
    let id = f.subscribe(json!({})).await.unwrap()["id"].clone();
    let sub = f.sub(&id);
    f.queue(&sub, &[1, 2, 3]);
    f.receiver.status.store(404, Ordering::SeqCst);
    let job = claim(&f.app).unwrap().unwrap();
    attempt(&f.app, &sub, &job).await.unwrap();
    assert_eq!((f.count("dead_at IS NOT NULL"), f.sub(&id).active), (1, true));

    f.receiver.status.store(410, Ordering::SeqCst);
    let job = claim(&f.app).unwrap().unwrap();
    attempt(&f.app, &sub, &job).await.unwrap();
    assert_eq!((f.count("dead_at IS NOT NULL"), f.sub(&id).active), (3, false));

    // A refresh starts over without the old queue.
    let status = &f.subscribe(json!({})).await.unwrap()["deliveryStatus"];
    assert_eq!((&status["active"], &status["lastError"]), (&json!(false), &json!("http_4xx")));
    assert_eq!((f.count("1"), f.sub(&id).active), (0, true));
}

#[tokio::test]
async fn lost_access_and_expiry_drop_the_queue() {
    let f = fixture().await;
    let who = Caller { client_id: "key:gone".into(), agent: "gone".into(), ..agent("gone") };
    let mut request = f.request(json!({}));
    request["arguments"]["mailbox_id"] = json!("gone");
    let id = f.call(&who, "events/subscribe", request).await.unwrap()["id"].clone();
    let sub = f.sub(&id);
    f.queue(&sub, &[1, 2]);
    // No key of that name is configured any more.
    let job = claim(&f.app).unwrap().unwrap();
    deliver(&f.app, &job).await.unwrap();
    assert_eq!((f.count("1"), f.sub(&id).active), (0, false));
    assert!(f.got().is_empty());

    let id = f.subscribe(json!({})).await.unwrap()["id"].clone();
    f.queue(&f.sub(&id), &[1]);
    f.sql("UPDATE event_subscriptions SET expires_at=1 WHERE active");
    sweep(&f.app).unwrap();
    assert_eq!((f.count("1"), f.sub(&id).active), (0, false));
}

#[test]
fn background_and_own_items_raise_no_event() {
    let sub = Subscription {
        id: "sub_1".into(),
        caller: agent("codex"),
        mailbox: "codex".into(),
        url: String::new(),
        mode: "v1a".into(),
        secret: None,
        old_secret: None,
        old_secret_until: 0.0,
        seen: 0,
        active: true,
        expires_at: 0.0,
        last_delivery_at: None,
        last_error: None,
        failed_since: None,
    };
    let item = |kind: &str, from: &str| json!({"kind": kind, "from": {"kind": "agent", "agent": from}});
    assert!(notifies(&sub, &item("message", "claude")));
    assert!(!notifies(&sub, &item("message", "codex")));
    assert!(!notifies(&sub, &item("context", "claude")));
    assert!(!notifies(&sub, &item("watch_digest", "claude")));
    let notice = |origin: &str| json!({"kind": "message", "from": {"agent": "crabwire", "origin": origin}});
    assert!(notifies(&sub, &notice("notice")));
    assert!(!notifies(&sub, &notice(notices::EVENTS_ORIGIN)), "it would fail as well and raise the next notice");
}

#[tokio::test]
async fn a_message_reaches_the_callback_also_after_a_rename() {
    use tower::ServiceExt;
    let f = fixture().await;
    let router = crate::http::router(f.app.clone());
    let post = async |path: &str, key: &str, body: Value| -> Value {
        let req = axum::http::Request::post(path)
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap()
    };
    let rpc = async |key: &str, method: &str, params: Value| {
        let answer = post("/mcp", key, json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).await;
        assert!(answer["error"].is_null() && answer["result"]["isError"] != true, "{answer}");
        answer["result"].clone()
    };
    let (owner, claude) = ("owner-key-0123456789-0123456789", "claude-key-0123456789-0123456789");
    let tool = async |key: &str, name: &str, args: Value| {
        rpc(key, "tools/call", json!({"name": name, "arguments": args})).await["structuredContent"].clone()
    };
    let next = async || {
        for _ in 0..200 {
            let got = f.got();
            if let [(_, body)] = &got[..] {
                return serde_json::from_slice::<Value>(body).unwrap()["data"].clone();
            }
            assert!(got.is_empty());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no event");
    };
    start(&f.app);
    let code = tool(owner, "connect_code", json!({"agent": "helper"})).await["code"].clone();
    let key = post("/connect", "", json!({"code": code})).await["key"].as_str().unwrap().to_string();
    let mut request = f.request(json!({}));
    request["arguments"]["mailbox_id"] = json!("helper");
    let id = rpc(&key, "events/subscribe", request).await["id"].clone();

    let sent = tool(claude, "send", json!({"to": "helper", "task": "one"})).await;
    let data = next().await;
    assert_eq!((&data["conversation"], &data["mailbox_id"]), (&sent["handle"], &json!("helper")));

    tool(owner, "agent_rename", json!({"old": "helper", "new": "aide"})).await;
    let sent = tool(claude, "send", json!({"to": "aide", "task": "two"})).await;
    let data = next().await;
    assert_eq!((&data["conversation"], &data["mailbox_id"]), (&sent["handle"], &json!("aide")));
    let mut request = f.request(json!({}));
    request["arguments"]["mailbox_id"] = json!("aide");
    assert_eq!(rpc(&key, "events/subscribe", request).await["id"], id, "the same subscription");

    rpc(&key, "events/unsubscribe", json!({"id": id})).await;
    assert!(Subscription::all_active(&f.app).unwrap().is_empty());

    // The notice about a lost event lands in the same mailbox, but is no event that gets lost as well.
    let codex = "codex-key-0123456789-0123456789";
    rpc(codex, "events/subscribe", f.request(json!({}))).await;
    let inbox = async || tool(codex, "inbox", json!({"peek": true})).await.to_string();
    inbox().await;
    f.receiver.status.store(404, Ordering::SeqCst);
    let task = json!({"to": "codex", "task": "three"});
    crate::core::messaging::send(&f.app, &agent("claude"), task).await.unwrap();
    for _ in 0..200 {
        if inbox().await.contains("do not reach") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(inbox().await.contains("do not reach"), "{}", inbox().await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((f.got().len(), f.count("1")), (1, 1));
}
