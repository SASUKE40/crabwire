use super::*;
use crate::{
    app::App,
    config::test_config,
    core::{agents, audit, claims, inbox, messaging, notices, pairing, projects, targets, visibility},
    http::router,
    util,
};
use axum::{
    body::{Body, to_bytes},
    extract::{ConnectInfo, State},
    http::{HeaderMap, Request, StatusCode},
};
use std::{net::SocketAddr, time::Duration};
use tower::ServiceExt;

const BASE: &str = "https://crabwire.example.com";
const SECRET: &str = "0123456789abcdef0123456789abcdef";
const OK: &str = r#"{"ok":true}"#;
const DUPLICATE: &str = r#"{"ok":true,"duplicate":true}"#;

fn app() -> SharedApp {
    App::for_tests(test_config(json!({"projects": {}})))
}

fn owner() -> Caller {
    Caller::system("console")
}

fn agent(name: &str) -> Caller {
    Caller { agent: name.into(), owner: false, auth: AuthKind::Key, trust: Trust::OwnerAgent, ..owner() }
}

async fn tool(app: &SharedApp, action: &str, args: Value) -> Result<Value> {
    let block = app.block("webhook").unwrap().clone();
    block.call_tool(app, &owner(), &format!("webhook_{action}"), args).await.map(|out| out.structured)
}

async fn refusal(app: &SharedApp, action: &str, args: Value) -> String {
    tool(app, action, args).await.unwrap_err().message
}

/// Creates an incoming hook for `claude` and returns its view.
async fn incoming(app: &SharedApp, name: &str, more: Value) -> Value {
    let mut args = json!({"name": name, "to": "agent:claude"});
    args.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap());
    tool(app, "create", args).await.unwrap()
}

/// Follows the step that lets a hook reach its target.
async fn admit(app: &SharedApp, view: &Value) {
    let step = view["next"].as_array().unwrap().iter().find(|s| s["call"].is_object()).unwrap();
    assert_eq!(step["call"]["tool"], "visibility_set");
    visibility::call(app, &owner(), "visibility_set", step["call"]["arguments"].clone()).await.unwrap();
}

fn hook(app: &SharedApp, name: &str) -> Hook {
    store::active(app, name).unwrap().unwrap()
}

fn path(view: &Value) -> String {
    view["url"].as_str().unwrap().strip_prefix(BASE).unwrap().replace("/<secret>", "")
}

struct Answer {
    status: u16,
    text: String,
    retry_after: Option<String>,
}

impl Answer {
    fn is(&self, status: u16, error: &str) -> bool {
        self.status == status && self.text == format!(r#"{{"error":"{error}"}}"#)
    }
}

async fn post_from(ip: &str, app: &SharedApp, path: &str, headers: &[(&str, &str)], body: Body) -> Answer {
    let mut request = Request::post(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(body).unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip.parse().unwrap(), 1)));
    let response = router(app.clone()).oneshot(request).await.unwrap();
    let retry_after = response.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    Answer { status, text: String::from_utf8(bytes.to_vec()).unwrap(), retry_after }
}

async fn post(app: &SharedApp, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    post_from("192.0.2.1", app, path, headers, Body::from(body.to_string())).await
}

/// Waits until nothing is left to dispatch.
async fn settle(app: &SharedApp) {
    for _ in 0..1000 {
        if store::unfinished(app).unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("dispatch did not finish");
}

fn items(app: &SharedApp, name: &str) -> Vec<Value> {
    inbox::after(app, &agent(name), 0, 100).unwrap()
}

fn last(app: &SharedApp, name: &str) -> (String, String) {
    let done = hook(app, name).last_dispatch;
    let text = |k: &str| done[k].as_str().unwrap_or_default().to_string();
    (text("outcome"), text("reason"))
}

fn dispatched(outcome: &str, reason: &str) -> (String, String) {
    (outcome.into(), reason.into())
}

fn hmac_hex(body: &str) -> String {
    hex::encode(util::hmac_sha256(SECRET.as_bytes(), body.as_bytes()))
}

fn keys(v: &Value) -> Vec<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}

fn count(app: &SharedApp, sql: &str) -> i64 {
    app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
}

// ---- Tools ----

const COMMON: [&str; 13] = [
    "name",
    "id",
    "direction",
    "verify",
    "secret",
    "events",
    "refused",
    "last_event_at",
    "last_refusal",
    "created_at",
    "rotated_at",
    "previous_until",
    "revoked_at",
];

#[tokio::test]
async fn management_answers_as_recorded() {
    let app = app();
    let made = incoming(&app, "alerts", json!({"direction": "in", "verify": "svix"})).await;
    let own = ["url", "to", "project", "last_dispatch", "tolerance_s"];
    assert_eq!(keys(&made), [&COMMON[..], &own, &["next"]].concat());
    assert_eq!(
        (&made["verify"], &made["secret"], &made["tolerance_s"]),
        (&json!("standard"), &json!("waiting"), &json!(300))
    );
    let next = made["next"].as_array().unwrap();
    assert_eq!(next.iter().map(|s| s["by"].as_str().unwrap()).collect::<Vec<_>>(), ["person", "person", "you", "you"]);
    assert!(next[0]["link"].as_str().unwrap().starts_with(&format!("{BASE}/claim/")));
    assert!(next[1]["do"].as_str().unwrap().contains(made["url"].as_str().unwrap()));
    let want = json!({"resource": "target:claude", "visibility": ["workspace:webhook-alerts"]});
    assert_eq!(next[2]["call"], json!({"tool": "visibility_set", "arguments": want}));
    assert_eq!(visibility::rule(&app, &["channel:webhook/alerts".into()]).unwrap(), "shared");

    let out = tool(&app, "create", json!({"name": "out1", "direction": "out", "url": "https://hooks.example.com/x"}));
    let out = out.await.unwrap();
    assert_eq!(keys(&out), [&COMMON[..], &["address", "allow_private", "senders", "signing"]].concat());
    assert_eq!(
        (&out["secret"], &out["address"], &out["signing"]),
        (&json!("set"), &json!("webhook:out:out1"), &json!("v1a"))
    );

    let list = tool(&app, "list", json!({})).await.unwrap();
    assert_eq!(list["webhooks"].as_array().unwrap().len(), 2);
    assert!(!list.to_string().contains("hooks.example.com"));
    assert!(refusal(&app, "test", json!({"name": "alerts"})).await.contains("'alerts'"));

    let rotated = tool(&app, "rotate", json!({"name": "alerts"})).await.unwrap();
    assert!(rotated["rotated_at"].is_string() && rotated["previous_until"].is_null());
    assert_eq!(rotated["next"].as_array().unwrap().len(), 1);
    assert_eq!(claims::open_links(&app).unwrap().len(), 1, "older links are closed");

    let status = app.block("webhook").unwrap().health(&app, true);
    assert_eq!(
        (&status["inbound"], &status["outbound"], &status["waiting"]),
        (&json!(1), &json!(1), &json!(["alerts"]))
    );
    assert!(app.block("webhook").unwrap().health(&app, false).get("inbound").is_none());

    let done = tool(&app, "revoke", json!({"name": "alerts"})).await.unwrap();
    assert_eq!(done, json!({"ok": true, "name": "alerts", "revoked": true}));
    assert_eq!(tool(&app, "revoke", json!({"name": "alerts"})).await.unwrap(), done);
    assert!(claims::open_links(&app).unwrap().is_empty());
    assert_eq!(tool(&app, "list", json!({})).await.unwrap()["webhooks"].as_array().unwrap().len(), 1);
    let all = tool(&app, "list", json!({"include_revoked": true})).await.unwrap();
    assert!(all["webhooks"][0]["revoked_at"].is_string());
    let again = incoming(&app, "alerts", json!({"verify": "standard"})).await;
    assert_ne!(again["id"], made["id"]);
}

#[tokio::test]
async fn only_the_owner_manages() {
    let app = app();
    let block = app.block("webhook").unwrap().clone();
    for action in ACTIONS {
        let args = json!({"name": "x"});
        assert_eq!(
            block.call_tool(&app, &agent("claude"), &format!("webhook_{action}"), args).await.unwrap_err().status,
            403
        );
    }
    assert_eq!(block.call_tool(&app, &agent("claude"), "__check_claim", json!({})).await.unwrap_err().status, 404);
    assert_eq!(block.manifest().speaks, ["event", "message"]);
}

#[tokio::test]
async fn settings_are_checked() {
    let app = app();
    let long = "x".repeat(301);
    let paths: Vec<String> = (0..21).map(|i| format!("f{i}")).collect();
    for bad in [
        json!({"verify": null}),
        json!({"verify": "md5"}),
        json!({"to": ""}),
        json!({"to": "agent:nobody"}),
        json!({"to": "webhook:out:other"}),
        json!({"project": "missing"}),
        json!({"url": "https://hooks.example.com"}),
        json!({"signing": "v1"}),
        json!({"senders": []}),
        json!({"allow_private": false}),
        json!({"header": "X-Sig"}),
        json!({"encoding": "hex"}),
        json!({"tolerance_s": 0}),
        json!({"tolerance_s": 3601}),
        json!({"verify": "sentry", "tolerance_s": 10}),
        json!({"verify": "hmac-sha256", "header": "Content-Type"}),
        json!({"verify": "hmac-sha256", "header": "a b"}),
        json!({"verify": "hmac-sha256", "prefix": "a b"}),
        json!({"verify": "hmac-sha256", "prefix": "x".repeat(33)}),
        json!({"fields": []}),
        json!({"fields": ["a..b"]}),
        json!({"fields": paths}),
        json!({"template": "two\nlines"}),
        json!({"template": long}),
        json!({"event_field": "a b"}),
        json!({"name": "-x"}),
        json!({"name": "a_b"}),
        json!({"name": "x".repeat(41)}),
    ] {
        let mut args = json!({"name": "hook", "verify": "stripe", "to": "agent:claude"});
        args.as_object_mut().unwrap().extend(bad.as_object().cloned().unwrap());
        assert!(tool(&app, "create", args).await.is_err(), "{bad}");
    }
    for bad in [
        json!({}),
        json!({"url": "http://hooks.example.com"}),
        json!({"url": "https://hooks.example.com:8443"}),
        json!({"url": "https://crabwire.example.com/x"}),
        json!({"url": "https://hooks.example.com", "verify": "stripe"}),
        json!({"url": "https://hooks.example.com", "project": "x"}),
        json!({"url": "https://hooks.example.com", "signing": "dual"}),
        json!({"url": "https://hooks.example.com", "senders": ["claude"]}),
        json!({"url": "https://hooks.example.com", "senders": ["agent:nobody"]}),
    ] {
        let mut args = json!({"name": "hook", "direction": "out"});
        args.as_object_mut().unwrap().extend(bad.as_object().cloned().unwrap());
        assert!(tool(&app, "create", args).await.is_err(), "{bad}");
    }
    assert_eq!(count(&app, "SELECT (SELECT count(*) FROM webhooks) + (SELECT count(*) FROM claim_secrets)"), 0);

    let more = json!({
        "verify": "HMAC-SHA1", "prefix": "sha1=", "fields": ["b", "a", "b"], "template": "{a}", "event_field": "kind",
    });
    let made = incoming(&app, " Hook ", more).await;
    let own = ["header", "prefix", "encoding", "fields", "template", "event_field"].map(|k| made[k].clone());
    let want = ["X-Signature-256".into(), "sha1=".into(), "hex".into(), json!(["b", "a"]), "{a}".into(), "kind".into()];
    assert_eq!((own, &made["name"]), (want, &json!("hook")));
    assert!(
        refusal(&app, "create", json!({"name": "hook", "verify": "path", "to": "claude"})).await.contains("already")
    );
    for bad in [json!({"grace_s": 604_801}), json!({"grace_s": -1}), json!({"senders": []}), json!({"url": "x"})] {
        let mut args = json!({"name": "hook"});
        args.as_object_mut().unwrap().extend(bad.as_object().cloned().unwrap());
        assert!(tool(&app, "rotate", args).await.is_err(), "{bad}");
    }
    assert_eq!(tool(&app, "revoke", json!({"name": "other"})).await.unwrap_err().status, 404);
}

#[test]
fn the_body_limit_is_a_config_value() {
    let app = app();
    let cfg = |raw: Value| BlockCfg { name: "webhook".into(), kind: "webhook".into(), raw };
    for bad in [json!(0), json!(1025), json!("64"), json!(1.5)] {
        assert!(build(&app, cfg(json!({"max_body_kb": bad}))).is_err());
    }
    assert!(build(&app, cfg(json!({"max_body_kb": 1024}))).is_ok());
}

#[tokio::test]
async fn only_one_block_serves_hooks() {
    let blocks = json!({"first": {"use": "webhook"}, "second": {"use": "webhook"}});
    let app = App::for_tests(test_config(json!({ "blocks": blocks })));
    let tools = |name: &str| app.block(name).unwrap().manifest().tools;
    assert_eq!((tools("first").len(), tools("second").len()), (5, 0));
    assert_eq!(app.block("second").unwrap().health(&app, true)["configured"], false);
    assert!(post(&app, "/hooks/wh_1", &[], "").await.is(404, "unknown webhook"));
}

// ---- Intake ----

#[tokio::test]
async fn a_bearer_event_wakes_its_target() {
    let app = app();
    let made = incoming(&app, "ci", json!({"verify": "bearer"})).await;
    let secret = made["signing_secret"].as_str().unwrap();
    assert_eq!((secret.len(), &made["secret"]), (64, &json!("set")));
    assert_eq!(made["next"].as_array().unwrap().len(), 3);
    let auth = format!("Bearer {secret}");
    let (path, headers) = (path(&made), [("authorization", auth.as_str())]);

    assert_eq!(post(&app, &path, &headers, r#"{"type":"build.failed","n":1}"#).await.text, OK);
    settle(&app).await;
    assert_eq!(last(&app, "ci"), dispatched("context", "target access restricted"));
    let notes = items(&app, "claude");
    assert_eq!((notes.len(), &notes[0]["kind"], &notes[0]["trust"]), (1, &json!("context"), &json!("external")));

    admit(&app, &made).await;
    assert_eq!(
        post(&app, &path, &headers, r#"{"type":"build.failed","n":1}"#).await.text,
        OK,
        "equal bodies are new events"
    );
    settle(&app).await;
    assert_eq!(last(&app, "ci"), dispatched("woke", ""));
    let woken = &items(&app, "claude")[1];
    assert_eq!((&woken["kind"], &woken["subject"]), (&json!("message"), &json!("Webhook ci (external): build.failed")));
    let text = woken["text"].as_str().unwrap();
    assert!(text.contains(r#"{"type":"build.failed","n":1}"#) && text.contains("Webhook ci delivery d_"), "{text}");
    assert_eq!(text.matches("<<<crabwire-untrusted").count(), 1, "{text}");
    assert_ne!(woken["handle"], notes[0]["handle"]);
    let reply = json!({"conversation": woken["handle"], "text": "fixed", "final": true});
    messaging::call(&app, &agent("claude"), "reply", reply).await.unwrap();
    let c = conversations::get(&app, woken["handle"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(c.status, "answered");

    let seen = hook(&app, "ci");
    assert_eq!((seen.events, seen.refused, seen.last_event_at.is_some()), (2, 0, true));
    assert_eq!(count(&app, "SELECT count(*) FROM webhook_deliveries WHERE message IS NOT NULL"), 0);
}

#[tokio::test]
async fn tokens_in_header_and_path() {
    let app = app();
    let bearer = incoming(&app, "b", json!({"verify": "bearer"})).await;
    for headers in [&[][..], &[("authorization", "Bearer no")], &[("authorization", "")]] {
        assert!(post(&app, &path(&bearer), headers, "{}").await.is(401, "invalid signature"));
    }
    assert_eq!(hook(&app, "b").refused, 3);
    let segment = format!("{}/{}", path(&bearer), bearer["signing_secret"].as_str().unwrap());
    assert!(post(&app, &segment, &[], "{}").await.is(404, "unknown webhook"));

    let made = incoming(&app, "p", json!({"verify": "path"})).await;
    let secret = made["signing_secret"].as_str().unwrap();
    assert!(made["url"].as_str().unwrap().ends_with("/<secret>"));
    assert!(!tool(&app, "list", json!({})).await.unwrap().to_string().contains(secret));
    let base = path(&made);
    assert_eq!(post(&app, &format!("{base}/{secret}"), &[], "").await.text, OK);
    for wrong in [base.clone(), format!("{base}/nope"), format!("{base}/%ff")] {
        assert!(post(&app, &wrong, &[], "{}").await.is(404, "unknown webhook"), "{wrong}");
    }
    let rows = audit::list(&app, &Default::default()).unwrap();
    assert!(rows.iter().any(|r| r["detail"] == "wrong path secret" && r["target"] == "p"));
    assert!(!json!(rows).to_string().contains(secret));
}

#[tokio::test]
async fn request_ids_tell_repeats_from_mistakes() {
    let app = app();
    let made = incoming(&app, "b", json!({"verify": "bearer"})).await;
    let auth = format!("Bearer {}", made["signing_secret"].as_str().unwrap());
    let go = async |id: &str, body: &str| {
        post(&app, &path(&made), &[("authorization", &auth), ("idempotency-key", id)], body).await
    };
    assert_eq!(go("r1", "a").await.text, OK);
    assert_eq!(go("r1", "a").await.text, DUPLICATE);
    assert!(go("r1", "b").await.is(409, "request id already used"));
    assert_eq!(go(&"r".repeat(128), "a").await.text, OK);
    for bad in ["", "two words", &"r".repeat(129)] {
        assert!(go(bad, "a").await.is(400, "invalid request id"));
    }
    assert!(go("r2", "{").await.is(400, "invalid body"));
    assert_eq!(go("r2", "{}").await.text, OK, "a refused request may be corrected");
    settle(&app).await;
    let seen = hook(&app, "b");
    assert_eq!((seen.events, seen.refused, seen.last_refusal.as_deref()), (3, 6, Some("invalid body")));
    assert!(items(&app, "claude")[0]["text"].as_str().unwrap().contains("Webhook b delivery r1."));

    app.store.with(|c| Ok(c.execute("UPDATE webhook_deliveries SET done_at=done_at-2592001", [])?)).unwrap();
    assert_eq!(go("r1", "a").await.text, OK, "forgotten after 30 days");
}

/// Saves a secret as the claim page does.
async fn claim(app: &SharedApp, view: &Value, secret: &str) -> u16 {
    let link = view["next"][0]["link"].as_str().unwrap().strip_prefix(BASE).unwrap();
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("token", secret);
    let request = Request::post(link)
        .header("authorization", "Bearer owner-key-0123456789-0123456789")
        .header("accept", "application/json")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.finish()));
    router(app.clone()).oneshot(request.unwrap()).await.unwrap().status().as_u16()
}

#[tokio::test]
async fn a_provider_secret_comes_through_its_link() {
    let app = app();
    let made = incoming(&app, "gh", json!({"verify": "hmac-sha256", "header": "X-Sig", "prefix": "sha256="})).await;
    let sum = format!("sha256={}", hmac_hex("{}"));
    let go = async |body: &str| post(&app, &path(&made), &[("x-sig", &sum), ("idempotency-key", "a b")], body).await;
    assert!(go("{}").await.is(503, "secret not set"));
    for weak in ["short-secret-of-20ch", &"ab".repeat(20)] {
        assert_eq!(claim(&app, &made, weak).await, 400);
    }
    assert_eq!(claim(&app, &made, SECRET).await, 200);
    assert_eq!(go("{}").await.text, OK);
    assert_eq!(go("{}").await.text, DUPLICATE);
    assert!(go("{} ").await.is(401, "invalid signature"));
    assert_eq!(tool(&app, "list", json!({})).await.unwrap()["webhooks"][0]["secret"], "set");

    // The same body on another hook is another event.
    let other = incoming(&app, "gh2", json!({"verify": "hmac-sha256", "header": "X-Sig", "prefix": "sha256="})).await;
    assert_eq!(claim(&app, &other, SECRET).await, 200);
    assert_eq!(post(&app, &path(&other), &[("x-sig", &sum)], "{}").await.text, OK);

    let standard = incoming(&app, "std", json!({"verify": "standard"})).await;
    assert_eq!(claim(&app, &standard, "whsec_not*base64*at*all").await, 400);
    claims::store_secret(&app, &hook(&app, "std").secret_name(), "whsec_not*base64").unwrap();
    assert!(post(&app, &path(&standard), &[], "{}").await.is(503, "secret unusable"));
    let late = incoming(&app, "late", json!({"verify": "stripe"})).await;
    tool(&app, "revoke", json!({"name": "late"})).await.unwrap();
    assert_eq!(claim(&app, &late, SECRET).await, 410);
}

#[tokio::test]
async fn a_signed_again_stripe_event_is_a_repeat() {
    let app = app();
    let made = incoming(&app, "pay", json!({"verify": "stripe"})).await;
    claims::store_secret(&app, &hook(&app, "pay").secret_name(), SECRET).unwrap();
    let body = r#"{"id":"evt_1","type":"invoice.paid"}"#;
    let now = util::now() as i64;
    let go = async |t: i64| {
        let mac = hmac_hex(&format!("{t}.{body}"));
        post(&app, &path(&made), &[("stripe-signature", &format!("t={t},v1=old,v1={mac}"))], body).await
    };
    assert_eq!(go(now - 100).await.text, OK);
    assert_eq!(go(now).await.text, DUPLICATE);
    assert_eq!(go(now).await.text, DUPLICATE);
    assert!(go(now - 400).await.is(401, "invalid signature"));
    let seen = hook(&app, "pay");
    assert_eq!((seen.refused, seen.last_refusal.as_deref()), (3, Some("timestamp outside tolerance")));
    let rows = audit::list(&app, &Default::default()).unwrap();
    let of = |outcome: &str| rows.iter().filter(|r| r["action"] == "webhook" && r["outcome"] == outcome).count();
    assert_eq!((of("duplicate"), of("refused")), (1, 1));
}

#[tokio::test]
async fn failures_are_limited_by_hook_and_client() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    let other = incoming(&app, "b", json!({"verify": "bearer"})).await;
    for _ in 0..20 {
        assert_eq!(post(&app, &path(&made), &[], "{}").await.status, 401);
    }
    let locked = post(&app, &path(&made), &[], "{}").await;
    assert!(locked.is(429, "rate limit") && locked.retry_after.unwrap().parse::<u64>().unwrap() >= 1);
    let auth = format!("Bearer {}", made["signing_secret"].as_str().unwrap());
    assert_eq!(post(&app, &path(&made), &[("authorization", &auth)], "{}").await.text, OK);
    assert_eq!(post(&app, &path(&other), &[], "{}").await.status, 401);
    assert_eq!(post_from("192.0.2.2", &app, &path(&made), &[], Body::empty()).await.status, 401);
}

#[tokio::test]
async fn unknown_and_revoked_hooks() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    tool(&app, "create", json!({"name": "o", "direction": "out", "url": "https://hooks.example.com/"})).await.unwrap();
    let outgoing = format!("/hooks/{}", hook(&app, "o").id);
    let unknown = format!("/hooks/wh_{}", "0".repeat(32));
    for wrong in ["/hooks/x", "/hooks/muse", &unknown, &outgoing] {
        assert!(post(&app, wrong, &[], "").await.is(404, "unknown webhook"), "{wrong}");
    }
    for name in ["a", "o"] {
        tool(&app, "revoke", json!({ "name": name })).await.unwrap();
    }
    assert!(post(&app, &outgoing, &[], "").await.is(410, "revoked webhook"));
    for _ in 0..15 {
        assert!(post(&app, &path(&made), &[], "").await.is(410, "revoked webhook"));
    }
    assert!(post(&app, &unknown, &[], "").await.is(429, "rate limit"));
    assert_eq!(count(&app, "SELECT count(*) FROM claim_secrets"), 0);
}

#[tokio::test]
async fn bodies_have_a_limit() {
    let app = App::for_tests(test_config(json!({"blocks": {"webhook": {"max_body_kb": 1}}})));
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    let auth = format!("Bearer {}", made["signing_secret"].as_str().unwrap());
    let headers = [("authorization", auth.as_str())];
    assert_eq!(post(&app, &path(&made), &headers, &"x".repeat(1024)).await.text, OK);
    assert!(post(&app, &path(&made), &headers, &"x".repeat(1025)).await.is(413, "body too large"));
    let chunks = futures::stream::iter((0..5).map(|_| Ok::<_, std::io::Error>("x".repeat(300))));
    let chunked = post_from("192.0.2.1", &app, &path(&made), &headers, Body::from_stream(chunks)).await;
    assert!(chunked.is(413, "body too large"));
    let broken = futures::stream::iter([Ok("x"), Err(std::io::Error::other("gone"))]);
    let broken = post_from("192.0.2.1", &app, &path(&made), &headers, Body::from_stream(broken)).await;
    assert!(broken.is(400, "invalid body"));
    assert_eq!(hook(&app, "a").refused, 3);
}

#[tokio::test]
async fn a_full_queue_refuses_for_a_while() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    let id = hook(&app, "a").id;
    let sql = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000)
               INSERT INTO webhook_deliveries (hook, body_sha256, handle, message, accepted_at)
               SELECT ?1, '', 'h_'||i, '{\"subject\":\"\",\"text\":\"\",\"title\":\"\",\"event\":null}', 0 FROM n";
    app.store.with(|c| Ok(c.execute(sql, [&id])?)).unwrap();
    let auth = format!("Bearer {}", made["signing_secret"].as_str().unwrap());
    let full = post(&app, &path(&made), &[("authorization", &auth), ("idempotency-key", "k")], "{}").await;
    assert!(full.is(503, "delivery queue full") && full.retry_after.as_deref() == Some("5"));
    app.store.with(|c| Ok(c.execute("DELETE FROM webhook_deliveries WHERE handle<>'h_1'", [])?)).unwrap();
    let later = post(&app, &path(&made), &[("authorization", &auth), ("idempotency-key", "k")], "{}").await;
    assert_eq!(later.text, OK);
    settle(&app).await;
    let reasons =
        count(&app, "SELECT count(*) FROM webhook_deliveries WHERE reason='delivery expired' AND outcome='dropped'");
    assert_eq!((reasons, last(&app, "a")), (1, dispatched("context", "target access restricted")));
}

// ---- Dispatch ----

/// Accepts an event without dispatching it, as a process that stops right after its answer.
fn accept(app: &SharedApp, name: &str, text: &str) -> String {
    let handle = conversations::new_handle();
    let message = store::Message { subject: text.into(), text: text.into(), title: text.into(), event: None };
    let (hook, message) = (&hook(app, name).id, &message);
    let new = store::NewDelivery { hook, key: None, strict: false, body_sha256: "", handle: &handle, message };
    assert!(matches!(store::add(app, new).unwrap(), store::Added::New(_)));
    handle
}

async fn restart(app: &SharedApp) {
    app.block("webhook").unwrap().clone().start(app.clone()).await.unwrap();
    settle(app).await;
}

#[tokio::test]
async fn waiting_events_survive_a_restart_and_wake_once() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    admit(&app, &made).await;
    let handles = [accept(&app, "a", "first"), accept(&app, "a", "second")];
    restart(&app).await;
    let got: Vec<String> = items(&app, "claude").iter().map(|i| i["handle"].as_str().unwrap().into()).collect();
    assert_eq!(got, handles, "in order, with the handles chosen at intake");

    // It stopped after the message was stored but before the outcome was.
    app.store
        .with(|c| {
            let sql = "UPDATE webhook_deliveries SET done_at=NULL, message=?1 WHERE handle=?2";
            let message = r#"{"subject":"second","text":"second","title":"second","event":null}"#;
            Ok(c.execute(sql, [message, &handles[1]])?)
        })
        .unwrap();
    restart(&app).await;
    assert_eq!((items(&app, "claude").len(), last(&app, "a")), (2, dispatched("woke", "")));
}

#[tokio::test]
async fn events_that_may_not_or_cannot_be_delivered() {
    let app = app();
    projects::create(&app, &owner(), "example", "Example", "", json!({}), false).unwrap();
    let made = incoming(&app, "a", json!({"verify": "bearer", "project": "example"})).await;
    let channel = "channel:webhook/a";
    visibility::put(&app, channel, Some("private".into())).unwrap();
    accept(&app, "a", "one");
    restart(&app).await;
    assert_eq!(last(&app, "a"), dispatched("dropped", "channel access restricted"));
    assert!(items(&app, "claude").is_empty() && hook(&app, "a").refused == 0);
    visibility::put(&app, channel, Some("shared".into())).unwrap();

    // The target disappears.
    let sql = "UPDATE webhooks SET settings=replace(settings, 'agent:claude', ?1)";
    app.store.with(|c| Ok(c.execute(sql, ["agent:gone"])?)).unwrap();
    accept(&app, "a", "two");
    accept(&app, "a", "three");
    restart(&app).await;
    assert_eq!(last(&app, "a"), dispatched("failed", "target is unavailable"));
    let notes = items(&app, "owner");
    let notes: Vec<_> = notes.iter().filter(|i| i["kind"] == "context").collect();
    assert_eq!(notes.len(), 2);
    assert_eq!((&notes[0]["handle"], &notes[0]["project"]), (&notes[1]["handle"], &json!("example")));
    assert_eq!((hook(&app, "a").refused, hook(&app, "a").last_refusal.as_deref()), (2, Some("target is unavailable")));
    let open = notices::open(&app).unwrap();
    assert_eq!((open.len(), &open[0]["data"]["webhook"]), (1, &json!("a")));

    // The next event that arrives closes the notice.
    let sql = "UPDATE webhooks SET settings=replace(settings, 'agent:gone', ?1)";
    app.store.with(|c| Ok(c.execute(sql, ["agent:claude"])?)).unwrap();
    admit(&app, &made).await;
    accept(&app, "a", "four");
    restart(&app).await;
    assert_eq!(last(&app, "a"), dispatched("woke", ""));
    assert!(notices::open(&app).unwrap().is_empty());
    assert_eq!(items(&app, "claude")[0]["project"], "example");

    let id = hook(&app, "a").id;
    accept(&app, "a", "five");
    tool(&app, "revoke", json!({"name": "a"})).await.unwrap();
    restart(&app).await;
    let done = store::get(&app, &id).unwrap().unwrap().last_dispatch;
    assert_eq!(done, json!({"outcome": "dropped", "reason": "webhook revoked"}));
}

#[tokio::test]
async fn an_agent_that_never_connected_is_not_woken() {
    let app = app();
    let name =
        agents::known(&app).unwrap().into_iter().find(|n| !["claude", "codex", "owner"].contains(&n.as_str())).unwrap();
    let made = incoming(&app, "a", json!({"verify": "bearer", "to": format!("agent:{name}")})).await;
    admit(&app, &made).await;
    accept(&app, "a", "one");
    restart(&app).await;
    assert_eq!(last(&app, "a"), dispatched("not_woken", "target did not wake"));
    assert_eq!((hook(&app, "a").refused, notices::open(&app).unwrap().len()), (1, 1));
}

#[tokio::test]
async fn a_hook_for_a_project_follows_its_route() {
    let app = app();
    projects::create(&app, &owner(), "example", "Example", "", json!({}), false).unwrap();
    let route = json!({"target": "agent:codex", "project": "example"});
    crate::core::routes::set(&app, &owner(), route).unwrap();
    let made = incoming(&app, "a", json!({"verify": "bearer", "to": "project:example"})).await;
    assert_eq!((&made["to"], &made["project"]), (&json!("project:example"), &json!("example")));
    accept(&app, "a", "one");
    restart(&app).await;
    assert_eq!(items(&app, "codex")[0]["kind"], "context");
    admit(&app, &made).await;
    accept(&app, "a", "two");
    restart(&app).await;
    assert_eq!((last(&app, "a"), &items(&app, "codex")[1]["kind"]), (dispatched("woke", ""), &json!("message")));
}

#[tokio::test]
async fn a_hook_for_the_owner_reaches_whoever_reads_for_them() {
    let app = app();
    let route = json!({"target": "agent:codex", "agent": "owner"});
    crate::core::routes::set(&app, &owner(), route).unwrap();
    let made = incoming(&app, "a", json!({"verify": "bearer", "to": "owner"})).await;
    accept(&app, "a", "one");
    restart(&app).await;
    assert_eq!(items(&app, "owner")[0]["kind"], "context");
    admit(&app, &made).await;
    accept(&app, "a", "two");
    restart(&app).await;
    assert_eq!((last(&app, "a"), &items(&app, "codex")[0]["for_owner"]), (dispatched("woke", ""), &json!(true)));
}

// ---- Rotation, revocation, samples ----

#[tokio::test]
async fn the_old_secret_works_while_its_grace_lasts() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    let go = async |view: &Value| {
        let auth = format!("Bearer {}", view["signing_secret"].as_str().unwrap());
        post(&app, &path(&made), &[("authorization", &auth)], "{}").await.status
    };
    let second = tool(&app, "rotate", json!({"name": "a", "grace_s": 60})).await.unwrap();
    assert!(second["previous_until"].is_string() && second["signing_secret"] != made["signing_secret"]);
    assert_eq!((go(&made).await, go(&second).await), (200, 200));
    app.store.with(|c| Ok(c.execute("UPDATE webhooks SET previous_until=1", [])?)).unwrap();
    assert_eq!((go(&made).await, go(&second).await), (401, 200));
    assert!(tool(&app, "list", json!({})).await.unwrap()["webhooks"][0]["previous_until"].is_null());
    let third = tool(&app, "rotate", json!({"name": "a"})).await.unwrap();
    assert_eq!((go(&second).await, go(&third).await), (401, 200));

    // A provider keeps its secret until the new one is saved.
    let signed = incoming(&app, "s", json!({"verify": "hmac-sha256"})).await;
    claims::store_secret(&app, &hook(&app, "s").secret_name(), SECRET).unwrap();
    let signed_post =
        async |body: &str| post(&app, &path(&signed), &[("x-signature-256", &hmac_hex(body))], body).await.status;
    let rotated = tool(&app, "rotate", json!({"name": "s", "grace_s": 60})).await.unwrap();
    assert_eq!((signed_post("1").await, &rotated["secret"]), (200, &json!("set")));
    assert_eq!(claim(&app, &rotated, "another-secret-0123456789-abcdef-xyz").await, 200);
    assert_eq!(signed_post("2").await, 200);
    app.store.with(|c| Ok(c.execute("UPDATE webhooks SET previous_until=1", [])?)).unwrap();
    assert_eq!(signed_post("3").await, 401);
}

#[tokio::test]
async fn revoking_leaves_no_rule_behind() {
    let app = app();
    let made = incoming(&app, "a", json!({"verify": "bearer"})).await;
    admit(&app, &made).await;
    visibility::put(&app, "target:codex", Some(json!(["workspace:acme", "workspace:webhook-a"]))).unwrap();
    let rule = |name: &str| visibility::rule(&app, &[name.to_string()]).unwrap();
    assert_eq!(rule("target:claude"), json!(["workspace:webhook-a"]));
    tool(&app, "revoke", json!({"name": "a"})).await.unwrap();
    assert_eq!((rule("target:claude"), rule("target:codex")), (json!("private"), json!(["workspace:acme"])));
    assert!(visibility::overrides(&app).unwrap().iter().all(|(name, _)| !name.starts_with("channel:webhook/")));
}

#[tokio::test]
async fn a_sample_goes_the_whole_way_for_every_scheme() {
    let app = app();
    for verify in ["stripe", "linear", "sentry", "standard", "hmac-sha256", "hmac-sha1", "bearer", "path"] {
        let made = incoming(&app, verify, json!({ "verify": verify })).await;
        if made["secret"] == "waiting" {
            claims::store_secret(&app, &hook(&app, verify).secret_name(), SECRET).unwrap();
        }
        admit(&app, &made).await;
        for _ in 0..2 {
            let done = tool(&app, "test", json!({ "name": verify })).await.unwrap();
            assert_eq!(keys(&done), ["ok", "status", "outcome", "delivery", "conversation"], "{verify}: {done}");
            assert_eq!((&done["ok"], &done["status"], &done["outcome"]), (&json!(true), &json!(200), &json!("woke")));
        }
        assert_eq!(hook(&app, verify).events, 2);
    }
    let subjects: Vec<_> = items(&app, "claude").iter().map(|i| i["subject"].as_str().unwrap().to_string()).collect();
    for event in [
        "stripe (external): crabwire.test",
        "linear (external): Test.create",
        "sentry (external): event_alert.triggered",
    ] {
        assert!(subjects.contains(&format!("Webhook {event}")), "{event}");
    }
    incoming(&app, "alone", json!({"verify": "bearer"})).await;
    let done = tool(&app, "test", json!({"name": "alone"})).await.unwrap();
    assert_eq!((&done["ok"], &done["reason"]), (&json!(false), &json!("target access restricted")));
}

// ---- Outgoing ----

type Seen = Arc<Mutex<Vec<(HeaderMap, String)>>>;

/// A receiver on this machine that gives these answers in turn and keeps the last one.
async fn receiver(answers: &'static [u16]) -> (String, Seen) {
    let seen = Seen::default();
    let handler = move |State(seen): State<Seen>, headers: HeaderMap, body: String| async move {
        let mut seen = seen.lock().unwrap();
        let status = answers[seen.len().min(answers.len() - 1)];
        seen.push((headers, body));
        (StatusCode::from_u16(status).unwrap(), [("location", "http://127.0.0.1:1/")])
    };
    let routes = Router::new().route("/in", axum::routing::post(handler)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/in", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (url, seen)
}

async fn outgoing(app: &SharedApp, name: &str, url: &str, more: Value) -> Value {
    let mut args = json!({"name": name, "direction": "out", "url": url, "allow_private": true});
    args.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap());
    tool(app, "create", args).await.unwrap()
}

#[tokio::test]
async fn a_message_is_signed_and_sent_again_after_a_failure() {
    let app = app();
    let (url, seen) = receiver(&[500, 204]).await;
    outgoing(&app, "ops", &url, json!({"senders": ["agent:claude"]})).await;
    let args = json!({"to": "webhook:out:ops", "task": "Déjà vu", "title": "Hello"});
    let sent = messaging::send(&app, &agent("claude"), args).await.unwrap();
    assert_eq!((&sent["delivered"], &sent["status"], &sent["webhook"]), (&json!(true), &json!(204), &json!("ops")));

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    let ((first, body), (second, again)) = (&seen[0], &seen[1]);
    assert_eq!((body, &first["webhook-id"]), (again, &second["webhook-id"]));
    assert_eq!(
        (&first["content-type"], &first["user-agent"]),
        (&"application/json".parse().unwrap(), &"crabwire-Webhook".parse().unwrap())
    );
    assert!(first["webhook-signature"].to_str().unwrap().starts_with("v1a,") && first.contains_key("webhook-key-id"));
    assert!(body.contains("Déjà vu"));
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(keys(&body), ["id", "type", "data", "timestamp"]);
    let data = ["subject", "text", "from", "trust", "project", "requester", "chain", "conversation"];
    assert_eq!((keys(&body["data"]), &body["type"]), (data.to_vec(), &json!("crabwire.message")));
    assert_eq!(keys(&body["data"]["from"]), ["agent", "label", "origin", "trust", "requester", "chain"]);
    assert_eq!((&body["id"], &body["data"]["from"]["agent"]), (&sent["id"], &json!("claude")));
    assert_eq!((&body["data"]["conversation"], &body["data"]["subject"]), (&sent["conversation"], &json!("Hello")));

    let c = conversations::get(&app, sent["conversation"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!((c.status.as_str(), c.open), ("delivered", false));
    let seen = hook(&app, "ops");
    assert_eq!((seen.events, seen.refused), (1, 0));
    let id = json!({"webhook_id": sent["id"]});
    let logged = crate::core::delivery::call(&app, &agent("claude"), "event_get", id).await.unwrap().structured;
    assert_eq!(logged["payload"], body);
}

#[tokio::test]
async fn hooks_follow_a_renamed_agent() {
    let app = app();
    pairing::issue(&app, "helper", None, None, "owner").unwrap();
    incoming(&app, "alerts", json!({"to": "agent:helper", "verify": "standard"})).await;
    incoming(&app, "others", json!({"verify": "standard"})).await;
    let (url, _) = receiver(&[204]).await;
    outgoing(&app, "ops", &url, json!({"senders": ["agent:claude", "agent:helper"]})).await;
    let args = json!({"old": "helper", "new": "aide"});
    pairing::call(&app, &owner(), "agent_rename", args).await.unwrap();
    let target = |name: &str| hook(&app, name).inbound().unwrap().to.clone();
    assert_eq!((target("alerts"), target("others")), ("agent:aide".into(), "agent:claude".into()));
    assert_eq!(hook(&app, "ops").outbound().unwrap().senders, ["agent:claude", "agent:aide"]);
    let args = json!({"to": "webhook:out:ops", "task": "Hello"});
    assert_eq!(messaging::send(&app, &agent("aide"), args).await.unwrap()["delivered"], true);
}

#[tokio::test]
async fn shared_secrets_sign_for_both_sides_of_a_rotation() {
    let app = app();
    let (url, seen) = receiver(&[200]).await;
    let made = outgoing(&app, "ops", &url, json!({"signing": "v1"})).await;
    let old = made["signing_secret"].as_str().unwrap();
    assert_eq!(util::b64_decode(old.strip_prefix("whsec_").unwrap()).unwrap().len(), 32);
    let rotated =
        tool(&app, "rotate", json!({"name": "ops", "grace_s": 60, "senders": ["agent:codex"]})).await.unwrap();
    let new = rotated["signing_secret"].as_str().unwrap();
    assert_eq!((&rotated["signing"], &rotated["senders"]), (&json!("v1"), &json!(["agent:codex"])));

    let done = tool(&app, "test", json!({"name": "ops"})).await.unwrap();
    assert_eq!(keys(&done), ["ok", "delivered", "status", "webhook", "id"]);
    let (headers, body) = seen.lock().unwrap()[0].clone();
    let text = |name: &str| headers[name].to_str().unwrap().to_string();
    let content = format!("{}.{}.{body}", text("webhook-id"), text("webhook-timestamp"));
    let sign = |secret: &str| {
        let key = util::b64_decode(secret.strip_prefix("whsec_").unwrap()).unwrap();
        format!("v1,{}", util::b64(util::hmac_sha256(&key, content.as_bytes())))
    };
    assert_eq!(text("webhook-signature"), format!("{} {}", sign(new), sign(old)));
    assert!(!headers.contains_key("webhook-key-id"));
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((&body["type"], &body["data"]["webhook"]), (&json!("crabwire.test"), &json!("ops")));

    // Hooks from before instance keys sign both ways until the owner chooses one.
    let sql = r#"UPDATE webhooks SET settings=replace(settings, '"v1"', '"dual"')"#;
    app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    tool(&app, "test", json!({"name": "ops"})).await.unwrap();
    let signatures = seen.lock().unwrap()[1].0["webhook-signature"].to_str().unwrap().to_string();
    let kinds: Vec<_> = signatures.split(' ').map(|s| s.split(',').next().unwrap()).collect();
    assert_eq!(kinds, ["v1a", "v1", "v1"]);
    let rotated = tool(&app, "rotate", json!({"name": "ops", "signing": "v1a"})).await.unwrap();
    assert!(rotated.get("signing_secret").is_none() && rotated["signing"] == "v1a");
    assert_eq!(count(&app, "SELECT count(*) FROM claim_secrets"), 0);
}

#[tokio::test]
async fn a_final_refusal_is_not_repeated() {
    let app = app();
    for (name, answers) in [("moved", &[302][..]), ("bad", &[400])] {
        let (url, seen) = receiver(answers).await;
        outgoing(&app, name, &url, json!({})).await;
        let args = json!({"to": format!("webhook-{name}"), "task": "x"});
        let sent = messaging::send(&app, &owner(), args).await.unwrap();
        assert_eq!((&sent["ok"], &sent["status"]), (&json!(false), &json!(answers[0])));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(hook(&app, name).last_refusal, Some(format!("receiver status {}", answers[0])));
        let c = conversations::get(&app, sent["conversation"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!((c.status.as_str(), c.open), ("failed", false));
    }
}

#[tokio::test]
async fn a_silent_receiver_is_tried_four_times() {
    let app = app();
    let (url, seen) = receiver(&[429]).await;
    outgoing(&app, "busy", &url, json!({})).await;
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    outgoing(&app, "gone", &format!("http://{closed}/"), json!({})).await;
    let started = std::time::Instant::now();
    let (busy, gone) =
        tokio::join!(tool(&app, "test", json!({"name": "busy"})), tool(&app, "test", json!({"name": "gone"})));
    assert!(started.elapsed() >= Duration::from_millis(3500));
    assert_eq!((&busy.unwrap()["status"], seen.lock().unwrap().len()), (&json!(429), 4));
    let gone = gone.unwrap();
    assert_eq!((&gone["ok"], &gone["status"]), (&json!(false), &Value::Null));
    assert_eq!(hook(&app, "gone").last_refusal.as_deref(), Some("receiver unreachable"));
}

#[tokio::test]
async fn names_of_hooks_cannot_be_probed() {
    let app = app();
    let (url, seen) = receiver(&[200]).await;
    outgoing(&app, "ops", &url, json!({"senders": ["agent:claude"]})).await;
    let mut errors = vec![];
    for name in ["ops", "invented"] {
        let args = json!({"to": format!("webhook:out:{name}"), "task": "x"});
        let e = messaging::send(&app, &agent("codex"), args).await.unwrap_err();
        errors.push((e.status, e.message));
    }
    assert_eq!(errors, [(403, "No such target.".to_string()), (403, "No such target.".to_string())]);
    assert!(seen.lock().unwrap().is_empty());
    let listed = async |who: Caller| {
        let out = targets::call(&app, &who, "targets", json!({"block": "webhook"})).await.unwrap().structured;
        out["targets"].as_array().unwrap().clone()
    };
    assert!(listed(agent("codex")).await.is_empty());
    let row = &listed(agent("claude")).await[0];
    assert_eq!((&row["address"], &row["slugs"]), (&json!("webhook:out:ops"), &json!(["webhook-ops"])));
    assert!(!row.to_string().contains("127.0.0.1") && row.get("senders").is_none());
}

#[tokio::test]
async fn a_receiver_that_became_unsafe_is_refused() {
    let app = app();
    let (url, seen) = receiver(&[200]).await;
    outgoing(&app, "ops", &url, json!({})).await;
    app.store
        .with(|c| {
            Ok(c.execute("UPDATE webhooks SET settings=replace(settings, 'private\":true', 'private\":false')", [])?)
        })
        .unwrap();
    let e = tool(&app, "test", json!({"name": "ops"})).await.unwrap_err();
    assert_eq!(e.message, "Choose an approved webhook receiver.");
    assert_eq!((hook(&app, "ops").refused, hook(&app, "ops").last_refusal), (1, Some(e.message)));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_daily_cap_counts_messages() {
    let app = App::for_tests(test_config(json!({"blocks": {"webhook": {"daily_cap": 1}}})));
    let (url, _) = receiver(&[200]).await;
    outgoing(&app, "ops", &url, json!({})).await;
    let args = json!({"to": "webhook:out:ops", "task": "x"});
    assert!(messaging::send(&app, &owner(), args.clone()).await.is_ok());
    assert_eq!(messaging::send(&app, &owner(), args).await.unwrap_err().status, 429);
}
