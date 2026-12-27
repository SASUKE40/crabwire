use super::*;
use crate::{app::App, bus::Event, config, types::Limits};
use futures::StreamExt;

fn caller(agent: &str) -> Caller {
    Caller { agent: agent.into(), auth: AuthKind::Key, client_id: agent.into(), ..Caller::system("mcp") }
}

fn call_as(who: Caller, headers: &HeaderMap) -> Call {
    let app = App::for_tests(config::test_config(json!({})));
    let base = app.cfg.public_url();
    Call { app, who, token: None, base, era: era_of(headers) }
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (k, v) in pairs {
        headers.append(header::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    headers
}

const JSON: (&str, &str) = ("content-type", "application/json");
const BOTH: (&str, &str) = ("accept", "application/json, text/event-stream");

async fn read(response: Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    (status, if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(json!(text)) })
}

async fn post(headers: &[(&str, &str)], body: impl ToString) -> (u16, Value) {
    let headers = header_map(headers);
    let call = call_as(caller("codex"), &headers);
    read(call.serve(&Method::POST, &headers, Body::from(body.to_string())).await).await
}

async fn legacy(method: &str, params: Value) -> (u16, Value) {
    post(&[JSON, BOTH], json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).await
}

fn meta() -> Value {
    json!({META_VERSION: MODERN, META_CAPABILITIES: {}, "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"}})
}

async fn modern_with(method: &str, mut params: Value, extra: &[(&str, &str)]) -> (u16, Value) {
    if params["_meta"].is_null() {
        params["_meta"] = meta();
    }
    let mut headers = vec![JSON, BOTH, ("mcp-protocol-version", MODERN), ("mcp-method", method)];
    headers.extend(extra);
    post(&headers, json!({"jsonrpc": "2.0", "id": "a", "method": method, "params": params})).await
}

fn code(answer: &(u16, Value)) -> (u16, i64) {
    (answer.0, answer.1["error"]["code"].as_i64().unwrap_or_default())
}

#[test]
fn the_version_header_picks_the_era() {
    assert_eq!(era_of(&header_map(&[])), Era::Handshake);
    assert_eq!(era_of(&header_map(&[("mcp-protocol-version", "2025-06-18")])), Era::Handshake);
    for v in [MODERN, "2030-01-01", ""] {
        assert_eq!(era_of(&header_map(&[("mcp-protocol-version", v)])), Era::Modern, "{v}");
    }
}

#[test]
fn accept_and_bearer_parsing() {
    let accepts = |v: &str| super::accepts(&header_map(&[("accept", v)]), "application/json");
    assert!(accepts("application/json") && accepts("*/*") && accepts("text/html, application/*;q=0.5"));
    assert!(!accepts("text/event-stream") && !accepts("application/json;q=0"));
    assert!(super::accepts(&header_map(&[]), "application/json"));
    let token = |v: &str| bearer_token(&header_map(&[("authorization", v)]));
    assert_eq!(token("bEaReR abc").as_deref(), Some("abc"));
    assert_eq!(token("abc").as_deref(), Some("abc"));
    assert_eq!(token("Basic abc"), None);
}

#[tokio::test]
async fn handshake_http_errors() {
    let headers = header_map(&[JSON, BOTH]);
    let call = call_as(caller("codex"), &headers);
    let plain = header_map(&[("accept", "application/json")]);
    let response = call.serve(&Method::GET, &plain, Body::empty()).await;
    assert_eq!(response.headers()[header::ALLOW], "POST");
    let answer = read(response).await;
    assert_eq!(code(&answer), (405, INVALID_REQUEST));
    assert!(answer.1["id"].is_null());

    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(code(&post(&[JSON, ("accept", "text/event-stream")], &ping).await), (406, INVALID_REQUEST));
    assert_eq!(post(&[BOTH], &ping).await.0, 400);
    assert_eq!(code(&post(&[JSON], "{").await), (400, PARSE_ERROR));
    for bad in [
        json!([ping]),
        json!({"id": 1, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": [1]}),
        json!({"jsonrpc": "2.0", "id": 1}),
    ] {
        assert_eq!(code(&post(&[JSON], &bad).await), (400, INVALID_REQUEST), "{bad}");
    }
    for silent in [
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 4, "result": {}}),
    ] {
        assert_eq!(post(&[JSON], &silent).await, (202, Value::Null), "{silent}");
    }
    assert_eq!(post(&[JSON], &ping).await, (200, json!({"jsonrpc": "2.0", "id": 1, "result": {}})));
}

#[tokio::test]
async fn initialize() {
    let params =
        |v: &str| json!({"protocolVersion": v, "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}});
    let (status, out) = legacy("initialize", params("2025-03-26")).await;
    let result = &out["result"];
    assert_eq!((status, &result["protocolVersion"]), (200, &json!("2025-03-26")));
    assert_eq!(result["serverInfo"]["name"], "crabwire");
    assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
    assert!(result["capabilities"]["extensions"][EVENTS].is_object());
    assert!(result["capabilities"]["extensions"][TASKS].is_null());
    assert!(result["instructions"].as_str().unwrap().contains("Memory sync is o"));
    assert_eq!(legacy("initialize", params("1999-01-01")).await.1["result"]["protocolVersion"], LATEST_LEGACY);
    assert_eq!(code(&legacy("initialize", json!({"protocolVersion": "2025-03-26"})).await), (200, INVALID_PARAMS));
}

#[tokio::test]
async fn methods_belong_to_an_era() {
    for method in ["server/discover", "tasks/get", "logging/setLevel", "nope"] {
        let answer = legacy(method, json!({})).await;
        assert_eq!(code(&answer), (200, METHOD_NOT_FOUND), "{method}");
        assert_eq!(answer.1["error"]["data"], method);
    }
    for method in ["initialize", "ping", "tasks/get", "nope"] {
        assert_eq!(code(&modern_with(method, json!({}), &[]).await), (404, METHOD_NOT_FOUND), "{method}");
    }
}

#[tokio::test]
async fn modern_results_carry_their_metadata() {
    let (status, out) = modern_with("server/discover", json!({}), &[]).await;
    let result = &out["result"];
    assert_eq!((status, &result["supportedVersions"]), (200, &json!([MODERN])));
    assert_eq!((&result["ttlMs"], &result["cacheScope"]), (&json!(0), &json!("private")));
    assert_eq!(result["_meta"][META_SERVER]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["capabilities"]["resources"]["subscribe"], true);
    let list = modern_with("tools/list", json!({}), &[]).await.1;
    assert!(list["result"]["tools"].is_array());
    assert_eq!(list["result"]["resultType"], "complete");
}

#[tokio::test]
async fn modern_envelope_errors() {
    let headers = header_map(&[("mcp-protocol-version", MODERN)]);
    let call = call_as(caller("codex"), &headers);
    let response = call.serve(&Method::GET, &headers, Body::empty()).await;
    assert_eq!(response.headers()[header::ALLOW], "POST");
    assert_eq!(read(response).await, (405, Value::Null));

    let version = ("mcp-protocol-version", MODERN);
    assert_eq!(post(&[version, ("accept", "text/html")], "{}").await, (406, Value::Null));
    assert_eq!(code(&post(&[version], "{").await), (400, PARSE_ERROR));
    let note = json!({"jsonrpc": "2.0", "method": "notifications/cancelled"});
    assert_eq!(post(&[version], &note).await, (202, Value::Null));
    assert_eq!(code(&post(&[("mcp-protocol-version", "2030-01-01")], &note).await), (400, UNSUPPORTED_VERSION));

    // Header twice, before anything in the body is looked at.
    let twice = modern_with("tools/list", json!({}), &[("mcp-method", "tools/list")]).await;
    assert_eq!(code(&twice), (400, HEADER_MISMATCH));
    let missing = modern_with("tools/list", json!({"_meta": {META_VERSION: MODERN}}), &[]).await;
    assert_eq!(code(&missing), (400, INVALID_PARAMS));
    let text = missing.1["error"]["message"].as_str().unwrap();
    assert!(text.contains(META_CAPABILITIES) && !text.contains(META_VERSION));

    let other =
        modern_with("tools/list", json!({"_meta": {META_VERSION: "2030-01-01", META_CAPABILITIES: {}}}), &[]).await;
    assert_eq!(code(&other), (400, HEADER_MISMATCH));
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": {"_meta": {META_VERSION: "2030-01-01", META_CAPABILITIES: {}}}});
    let unsupported = post(&[("mcp-protocol-version", "2030-01-01"), ("mcp-method", "tools/list")], &body).await;
    assert_eq!(code(&unsupported), (400, UNSUPPORTED_VERSION));
    assert_eq!(unsupported.1["error"]["data"], json!({"supported": [MODERN], "requested": "2030-01-01"}));
}

#[tokio::test]
async fn the_name_header_mirrors_the_body() {
    let uri = json!({"uri": "crabwire://setup/slack"});
    assert_eq!(code(&modern_with("resources/read", uri.clone(), &[]).await), (400, HEADER_MISMATCH));
    let wrong = modern_with("resources/read", uri.clone(), &[("mcp-name", "crabwire://setup/github")]).await;
    assert!(wrong.1["error"]["message"].as_str().unwrap().contains("mcp-name"));
    let encoded = format!("=?base64?{}?=", crate::util::b64("crabwire://setup/slack".as_bytes()));
    for name in ["crabwire://setup/slack", &encoded] {
        let ok = modern_with("resources/read", uri.clone(), &[("mcp-name", name)]).await;
        assert_eq!(ok.1["result"]["contents"][0]["mimeType"], "text/markdown", "{name}");
    }
}

#[test]
fn annotated_arguments_need_their_header() {
    let schema = json!({"properties": {"region": {"type": "string", "x-mcp-header": "Region"},
        "n": {"properties": {"count": {"x-mcp-header": "Count"}}}}});
    let check = |headers: &[(&str, &str)], args: Value| check_annotated(&header_map(headers), &schema, &args).is_ok();
    assert!(check(&[], json!({})));
    assert!(check(&[("mcp-param-region", "eu"), ("mcp-param-count", "2")], json!({"region": "eu", "n": {"count": 2}})));
    assert!(!check(&[], json!({"region": "eu"})));
    assert!(!check(&[("mcp-param-region", "us")], json!({"region": "eu"})));
    assert!(!check(&[("mcp-param-region", "eu")], json!({})));
}

#[tokio::test]
async fn some_credentials_are_refused() {
    let headers = header_map(&[JSON]);
    let answer = |auth| {
        let call = call_as(Caller { auth, ..caller("codex") }, &headers);
        let headers = headers.clone();
        async move { call.serve(&Method::POST, &headers, Body::empty()).await }
    };
    let (status, body) = read(answer(AuthKind::InboxKey).await).await;
    assert_eq!((status, &body["error"]), (403, &json!("insufficient_scope")));
    let device = answer(AuthKind::Companion).await;
    let challenge = device.headers()[header::WWW_AUTHENTICATE].to_str().unwrap().to_string();
    assert!(
        challenge.starts_with("Bearer resource_metadata=\"https://crabwire.example.com/.well-known/"),
        "{challenge}"
    );
    assert_eq!(read(device).await.0, 401);
}

#[tokio::test]
async fn an_oversized_body_is_refused() {
    let answer = post(&[JSON], " ".repeat(MAX_BODY + 1)).await;
    assert_eq!((answer.0, &answer.1["error"]), (413, &json!("request_too_large")));
}

#[tokio::test]
async fn prompts_and_resources() {
    let prompts = legacy("prompts/list", json!({})).await.1;
    assert!(prompts["result"]["prompts"].as_array().unwrap().iter().any(|p| p["name"] == "setup-github"));
    let prompt = legacy("prompts/get", json!({"name": "setup-github"})).await.1;
    assert!(prompt["result"]["messages"][0]["content"]["text"].as_str().unwrap().contains("connect(what=\"github\")"));
    assert_eq!(code(&legacy("prompts/get", json!({"name": "x"})).await), (200, INVALID_PARAMS));
    let unknown = legacy("resources/read", json!({"uri": "crabwire://setup/x"})).await;
    assert_eq!(
        (code(&unknown), &unknown.1["error"]["data"]["uri"]),
        ((200, INVALID_PARAMS), &json!("crabwire://setup/x"))
    );
}

#[test]
fn an_inbox_is_readable_by_its_owner_only() {
    let mut call = call_as(caller("codex"), &header_map(&[("mcp-protocol-version", MODERN)]));
    let read = |call: &Call, uri: &str| {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        match runtime.block_on(call.dispatch("resources/read", &json!({"uri": uri}))) {
            Ok(Reply::Result(r)) => {
                Ok(serde_json::from_str::<Value>(r["contents"][0]["text"].as_str().unwrap()).unwrap())
            }
            Ok(Reply::Http(_)) => panic!("unexpected"),
            Err(e) => Err(e.code),
        }
    };
    let own = read(&call, "crabwire://inbox/me").unwrap();
    let uri = own["uri"].as_str().unwrap().to_string();
    assert_eq!((uri.len(), &own["mailbox"]), ("crabwire://inbox/".len() + 32, &json!("codex")));
    assert_eq!(read(&call, &uri).unwrap(), own);
    call.who.limits = Limits { tools: Some(vec!["memory_search".into()]), ..Limits::default() };
    assert_eq!(read(&call, "crabwire://inbox/me"), Err(INTERNAL));
    call.who = caller("claude");
    assert_eq!(read(&call, &uri), Err(INTERNAL));
}

#[tokio::test]
async fn bad_tool_calls() {
    assert_eq!(code(&legacy("tools/call", json!({})).await), (200, INVALID_PARAMS));
    assert_eq!(code(&legacy("tools/call", json!({"name": "inbox", "arguments": [1]})).await), (200, INVALID_PARAMS));
    let unknown = legacy("tools/call", json!({"name": "nope", "arguments": {}})).await.1;
    assert_eq!(unknown["result"]["isError"], true);
    assert_eq!(unknown["result"]["content"][0]["text"], "Unknown tool: nope");
}

#[test]
fn extension_errors_keep_their_codes() {
    let convert = |status, code, text: &str| RpcError::from(crate::Error::new(status, code, text));
    let e = convert(503, "callback:http_error", "CallbackEndpointError");
    assert_eq!((e.code, e.data), (-32015, Some(json!({"reason": "http_error", "status": 503}))));
    assert_eq!(convert(404, "event_unknown", "NotFound").code, -32023);
    assert_eq!(convert(403, "event_forbidden", "Forbidden").code, -32024);
    assert_eq!(convert(400, "invalid_request", "x").code, INVALID_PARAMS);
    let e = convert(500, "internal", "path /secret");
    assert_eq!((e.code, e.message.as_str()), (INTERNAL, "Internal error"));
}

struct Frames(axum::body::BodyDataStream);

impl Frames {
    async fn next(&mut self) -> Option<Value> {
        let wait = tokio::time::timeout(std::time::Duration::from_secs(5), self.0.next());
        let bytes = wait.await.expect("a frame in time")?.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        Some(serde_json::from_str(text.strip_prefix("event: message\ndata: ").unwrap().trim_end()).unwrap())
    }
}

async fn listen(call: &Call, notifications: Value) -> Response {
    let headers = header_map(&[JSON, BOTH, ("mcp-protocol-version", MODERN), ("mcp-method", "subscriptions/listen")]);
    let body = json!({"jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen",
        "params": {"_meta": meta(), "notifications": notifications}});
    call.serve(&Method::POST, &headers, Body::from(body.to_string())).await
}

#[tokio::test]
async fn a_stream_reports_new_messages_and_ends_with_a_result() {
    let headers = header_map(&[("mcp-protocol-version", MODERN)]);
    let call = call_as(caller("codex"), &headers);
    let own = call.inbox_uri();
    let asked = json!({"toolsListChanged": true, "resourceSubscriptions": [own, "crabwire://inbox/0123"]});
    let response = listen(&call, asked).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    let mut frames = Frames(response.into_body().into_data_stream());
    let ack = frames.next().await.unwrap();
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"]["notifications"], json!({"toolsListChanged": true, "resourceSubscriptions": [own]}));
    assert_eq!(ack["params"]["_meta"][META_SUBSCRIPTION], 7);

    let item = |owner: &str, kind: &str| Event::Item {
        owner: owner.into(),
        cursor: 1,
        handle: "h_1".into(),
        kind: kind.into(),
    };
    call.app.bus.emit(item("claude", "message"));
    call.app.bus.emit(item("codex", "context"));
    call.app.bus.emit(item("codex", "message"));
    let update = frames.next().await.unwrap();
    assert_eq!((&update["method"], &update["params"]["uri"]), (&json!("notifications/resources/updated"), &json!(own)));

    call.app.bus.emit(Event::Reload);
    assert_eq!(frames.next().await.unwrap()["method"], "notifications/tools/list_changed");
    let last = frames.next().await.unwrap();
    assert_eq!((&last["id"], &last["result"]["resultType"]), (&json!(7), &json!("complete")));
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn a_plain_get_reports_new_messages() {
    let headers = header_map(&[("accept", "text/event-stream"), ("mcp-protocol-version", "2025-06-18")]);
    let mut call = call_as(caller("codex"), &headers);
    let get = async |call: &Call| call.serve(&Method::GET, &headers, Body::empty()).await;
    let response = get(&call).await;
    assert_eq!(
        (response.status().as_u16(), &response.headers()[header::CONTENT_TYPE]),
        (200, &"text/event-stream".parse().unwrap())
    );
    let mut body = response.into_body().into_data_stream();
    assert_eq!(body.next().await.unwrap().unwrap(), ": ping\n\n");
    let mut frames = Frames(body);
    for (owner, kind) in [("claude", "message"), ("codex", "context"), ("codex", "message")] {
        call.app.bus.emit(Event::Item { owner: owner.into(), cursor: 1, handle: "h_1".into(), kind: kind.into() });
    }
    let update = json!({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": "crabwire://inbox/me"}});
    assert_eq!(frames.next().await.unwrap(), update);
    call.app.bus.emit(Event::Reload);
    assert!(frames.next().await.is_none(), "no result ends it");

    // What came while nobody listened is reported at once.
    crate::core::messaging::call(&call.app, &caller("codex"), "setup_test", json!({})).await.unwrap();
    let mut body = get(&call).await.into_body().into_data_stream();
    body.next().await.unwrap().unwrap();
    assert_eq!(Frames(body).next().await.unwrap(), update);

    for (uri, known) in [("crabwire://inbox/me", true), ("crabwire://inbox/0123", false)] {
        assert_eq!(call.dispatch("resources/subscribe", &json!({"uri": uri})).await.is_ok(), known, "{uri}");
    }
    let all = call.app.mcp.transport.streams.clone().acquire_many_owned(MAX_STREAMS as u32 - 1).await.unwrap();
    let _last = get(&call).await;
    assert_eq!(get(&call).await.status(), 405);
    drop(all);
    call.who.limits = Limits { tools: Some(vec!["memory_search".into()]), ..Limits::default() };
    assert_eq!(get(&call).await.status(), 405);
}

#[tokio::test]
async fn streams_need_their_type_and_are_limited() {
    let headers = header_map(&[("mcp-protocol-version", MODERN)]);
    let call = call_as(caller("codex"), &headers);
    let plain = header_map(&[("accept", "application/json"), ("mcp-protocol-version", MODERN)]);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen"}).to_string();
    assert_eq!(call.serve(&Method::POST, &plain, Body::from(body)).await.status(), 406);
    assert_eq!(code(&read(listen(&call, json!({"toolsListChanged": 1})).await).await), (200, INVALID_PARAMS));

    let all = call.app.mcp.transport.streams.clone().acquire_many_owned(MAX_STREAMS as u32).await.unwrap();
    assert_eq!(code(&read(listen(&call, json!({})).await).await), (200, INTERNAL));
    drop(all);
    assert_eq!(listen(&call, json!({})).await.status(), 200);
}

#[tokio::test(start_paused = true)]
async fn a_busy_bus_does_not_hold_back_pings_and_checks() {
    let headers = header_map(&[("mcp-protocol-version", MODERN)]);
    let mut call = call_as(caller("codex"), &headers);
    let bus = call.app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            bus.bus.emit(Event::Changed { topic: "routes" });
        }
    });
    let limit = std::time::Duration::from_secs(20);
    let mut frames = listen(&call, json!({})).await.into_body().into_data_stream();
    frames.next().await.unwrap().unwrap();
    let ping = tokio::time::timeout(limit, frames.next()).await.expect("a ping in time").unwrap().unwrap();
    assert_eq!(ping, ": ping\n\n");

    call.token = Some("expired".into());
    let mut frames = listen(&call, json!({})).await.into_body().into_data_stream();
    frames.next().await.unwrap().unwrap();
    assert!(tokio::time::timeout(limit, frames.next()).await.expect("an end in time").is_none());
}
