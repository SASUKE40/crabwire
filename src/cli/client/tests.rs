use super::{claim::Claim, *};
use crate::{
    app::{App, SharedApp},
    config,
    core::claims::{self, Field, Kind, Then},
    http,
};
use axum::{Router, http::StatusCode, response::IntoResponse, routing};

const OWNER_KEY: &str = "owner-key-0123456789-0123456789";

/// The real application on a local port.
async fn serve(root: Value) -> (SharedApp, Server) {
    let app = App::for_tests(config::test_config(root));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(http::serve(app.clone(), listener, std::future::pending()));
    (app, Server::new(url, OWNER_KEY.into()).unwrap())
}

/// A server that gives every request the same answer.
async fn fake(answer: impl Fn() -> axum::response::Response + Clone + Send + Sync + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let router = Router::new().fallback(routing::any(move || {
        let answer = answer();
        async move { answer }
    }));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server::new(url, OWNER_KEY.into()).unwrap()
}

fn pairs(list: &[&str]) -> Result<Map<String, Value>> {
    choices(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

#[test]
fn choose_pairs() {
    let out = pairs(&["agent=codex", "create_new=true", "primary=false", "url=https://a.example/?x=1", "n=1"]).unwrap();
    let want = json!({
        "agent": "codex", "create_new": true, "primary": false, "url": "https://a.example/?x=1", "n": "1",
    });
    assert_eq!(Value::Object(out), want);
    for bad in [&["a=1", "a=2"][..], &["primary=yes"], &["create_new="], &["=x"], &["a b=1"], &["secret-token"]] {
        let e = pairs(bad).unwrap_err();
        assert_eq!(e.status, 400, "{bad:?}");
        assert!(!e.message.contains("secret-token"));
    }
}

#[tokio::test]
async fn asks_the_real_server() {
    let (app, server) = serve(json!({})).await;
    let link = server.call("login_link", json!({})).await.unwrap();
    assert!(link["url"].as_str().unwrap().starts_with("https://crabwire.example.com/"));

    let out = show::status(&status(&server).await.unwrap());
    assert!(out.starts_with("Status: "), "{out}");
    assert!(out.contains("Blocks:\n") && out.contains("  - mcp: on\n") && out.contains("Next steps:\n"), "{out}");

    let unknown = server.call("connect", json!({"what": "no-such-app", "choose": {}})).await.unwrap();
    assert_eq!(unknown["what"], "unknown");
    assert!(show::list(&unknown["kinds"]).contains("slack"));

    let e = server.call("message_trace", json!({"conversation": "h_missing"})).await.unwrap_err();
    assert!(!e.message.starts_with("Error executing tool"), "{}", e.message);

    crate::core::pairing::issue(&app, "alpha", None, None, "owner").unwrap();
    let done = server.call("agent_rename", json!({"old": "alpha", "new": "builder"})).await.unwrap();
    assert_eq!((&done["old"], &done["new"]), (&json!("alpha"), &json!("builder")));
}

#[tokio::test]
async fn status_without_the_mcp_block() {
    let (_app, server) = serve(json!({"blocks": {"mcp": {"enabled": false}}})).await;
    let e = server.call("login_link", json!({})).await.unwrap_err();
    assert_eq!(e.code, server::NO_MCP);
    let answer = status(&server).await.unwrap();
    assert_eq!(answer["mcp_enabled"], false);
    assert!(show::status(&answer).contains("MCP"));
}

#[tokio::test]
async fn failures_name_the_cause() {
    let limited = |seconds: &'static str| {
        fake(move || (StatusCode::TOO_MANY_REQUESTS, [("retry-after", seconds)]).into_response())
    };
    for (seconds, text) in [
        ("1", "Slow down. Try again in 1 second."),
        ("12", "Slow down. Try again in 12 seconds."),
        ("soon", "Slow down. Try again shortly."),
    ] {
        assert_eq!(limited(seconds).await.call("x", json!({})).await.unwrap_err().message, text);
    }
    let refused = fake(|| StatusCode::UNAUTHORIZED.into_response()).await;
    assert!(refused.call("x", json!({})).await.unwrap_err().message.contains("refused the owner key"));
    let page = fake(|| "<html>hello</html>".into_response()).await;
    assert!(page.call("x", json!({})).await.unwrap_err().message.contains("does not answer like"));
    // Another site must not get the key through a redirect.
    let moved = fake(|| (StatusCode::FOUND, [("location", "https://evil.example/")]).into_response()).await;
    assert!(moved.call("x", json!({})).await.unwrap_err().message.contains("302"));
    let gone = Server::new("http://127.0.0.1:1/mcp".into(), OWNER_KEY.into()).unwrap();
    let e = gone.call("x", json!({})).await.unwrap_err();
    assert!(e.message.contains("Cannot reach crabwire") && !e.message.contains(OWNER_KEY));
}

#[tokio::test]
async fn the_key_is_cut_from_what_the_server_says() {
    let answer = || {
        let error = json!({"jsonrpc": "2.0", "id": 1, "error": {"message": format!("bad key {OWNER_KEY}")}});
        axum::Json(error).into_response()
    };
    let e = fake(answer).await.call("x", json!({})).await.unwrap_err();
    assert_eq!(e.message, "bad key [redacted]");
}

#[test]
fn claim_links() {
    let parse = |text: &str| Claim::parse(text).map_err(|e| e.status);
    let same = parse("Abc-_1").unwrap();
    assert_eq!(parse("https://other.example/claim/Abc-_1"), Ok(same));
    assert_ne!(parse("https://hub.example/routines/claim/Abc-_1"), parse("Abc-_1"));
    for bad in [
        "",
        "a/b",
        "a b",
        "/claim/Abc",
        "https://hub.example/claim/",
        "https://hub.example/claim/a/b",
        "https://hub.example/claim/Abc?x=1",
        "https://hub.example/claim/Abc#x",
        "https://hub.example/login/Abc",
        "ftp://hub.example/claim/Abc",
    ] {
        assert_eq!(parse(bad), Err(400), "{bad}");
    }
}

#[tokio::test]
async fn saves_a_claimed_token() {
    let (app, server) = serve(json!({})).await;
    let field = Field { name: "SLACK_BOT_TOKEN".into(), label: "Token".into(), kind: Kind::Token };
    let (link, _) = claims::create_link(&app, "Save it", vec![field], Then::default()).unwrap();
    // The link names another host than the server that gets the token.
    let claim = Claim::parse(&link).unwrap();
    assert_eq!(claim.save(&server, "").await.unwrap_err().message, "No token entered.");
    let done = claim.save(&server, "a&b=c +d").await.unwrap();
    assert_eq!(done, "Token saved. Run crabwire connect again to check the next step.");
    assert_eq!(claims::secret(&app, "SLACK_BOT_TOKEN").as_deref(), Some("a&b=c +d"));
    // The server explains why a used link no longer works.
    let again = claim.save(&server, "other").await.unwrap_err();
    assert!(!again.message.contains("HTTP"), "{}", again.message);
}

#[tokio::test]
async fn claim_errors_print_no_foreign_text() {
    let claim = Claim::parse("the-code").unwrap();
    let say = |status: u16, code: &'static str, message: String| {
        let claim = &claim;
        async move {
            let body = json!({"error": code, "message": message}).to_string();
            let status = StatusCode::from_u16(status).unwrap();
            let server = fake(move || (status, body.clone()).into_response()).await;
            claim.save(&server, "the-value").await.unwrap_err().message
        }
    };
    assert_eq!(say(400, "claim_input", "Paste it again.".into()).await, "Paste it again.");
    for (status, code, message) in [
        (400, "claim_unavailable", "Paste it again.".to_string()),
        (500, "claim_input", "Paste it again.".into()),
        (400, "claim_input", "bad value the-value".into()),
        (400, "claim_input", "bad code the-code".into()),
        (400, "claim_input", format!("bad key {OWNER_KEY}")),
        (400, "claim_input", "two\nlines".into()),
        (400, "claim_input", "x".repeat(301)),
    ] {
        let text = say(status, code, message).await;
        assert!(text.contains(&format!("HTTP {status}")), "{text}");
    }
}
