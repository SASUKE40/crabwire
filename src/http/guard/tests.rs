use super::*;
use crate::{app::App, config::test_config, core::access};
use axum::routing::{any, post};
use tower::ServiceExt;

fn app(config: Value) -> SharedApp {
    App::for_tests(test_config(config))
}

async fn panics() -> StatusCode {
    panic!("boom")
}

fn echo(app: &SharedApp) -> Router {
    let routes = Router::new()
        .route("/echo", post(|b: Bytes| async move { b.len().to_string() }))
        .route("/auth/setup", post(|b: Bytes| async move { b.len().to_string() }))
        .route("/panic", any(panics))
        .route("/api/fails", any(|| async { Error::internal("secret detail") }))
        .route("/fails", any(|| async { Error::internal("secret detail") }))
        .fallback(not_found);
    layers(app.clone(), routes).with_state(app.clone())
}

async fn send(router: &Router, req: Request) -> (StatusCode, HeaderMap, String) {
    let res = router.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    (parts.status, parts.headers, String::from_utf8_lossy(&body).into_owned())
}

fn get(path: &str, headers: &[(&str, &str)]) -> Request {
    let mut req = Request::builder().uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.body(Body::empty()).unwrap()
}

fn chunked(path: &str, size: usize) -> Request {
    let chunks = vec![vec![b'x'; size / 2], vec![b'x'; size - size / 2]];
    let body = Body::from_stream(futures::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>)));
    Request::post(path).body(body).unwrap()
}

#[tokio::test]
async fn body_limits() {
    let app = app(json!({}));
    let r = echo(&app);
    let declared = |n: &str| Request::post("/echo").header("content-length", n).body(Body::empty()).unwrap();
    let mib = MIB as usize;
    assert_eq!(send(&r, Request::post("/echo").body(Body::from(vec![0; mib])).unwrap()).await.2, mib.to_string());
    assert_eq!(send(&r, chunked("/echo", mib)).await.2, mib.to_string());
    for req in [
        Request::post("/echo").body(Body::from(vec![0; mib + 1])).unwrap(),
        chunked("/echo", mib + 1),
        declared("1048577"),
        declared("abc"),
        declared("-1"),
    ] {
        let (status, _, body) = send(&r, req).await;
        assert_eq!(status, 413);
        assert!(body.contains("request_too_large") && body.contains("limited to 1048576 bytes"), "{body}");
    }
    assert!(send(&r, chunked("/auth/setup", 1025)).await.2.contains("1024 bytes"));
}

#[test]
fn body_limit_per_path() {
    let limit = |m: Method, p: &'static str| body_limit(&m, &Uri::from_static(p));
    assert_eq!(limit(Method::POST, "/mcp/x"), 16 * MIB);
    assert_eq!(limit(Method::POST, "/mcpx"), MIB);
    assert_eq!(limit(Method::POST, "/github/webhook"), 25 * MIB);
    assert_eq!(limit(Method::POST, "/companion/emit"), 16 * KIB + 256);
    assert_eq!(limit(Method::POST, "/companion/emit?kind=memory.sync"), 128 * KIB + 256);
    assert_eq!(limit(Method::POST, "/companion/emit?kind=memory.sync&x=1"), 16 * KIB + 256);
    assert_eq!(limit(Method::PUT, "/files/put/f_1?t=x"), 20_000 * MIB);
    assert_eq!(limit(Method::GET, "/files/put/f_1"), MIB);
    assert_eq!(limit(Method::POST, "/api/memory/import"), 50 * MIB + 64 * KIB);
}

#[tokio::test]
async fn failures_never_show_their_cause() {
    let app = app(json!({}));
    let r = echo(&app);
    let (status, _, body) = send(&r, get("/api/fails", &[])).await;
    assert_eq!((status.as_u16(), body.as_str()), (500, r#"{"error":"internal_server_error"}"#));
    assert_eq!(send(&r, get("/fails", &[])).await.2, "Internal Server Error");
    assert_eq!(send(&r, get("/panic", &[])).await.0, 500);
    let (_, headers, body) = send(&r, get("/fails", &[("accept", "text/html")])).await;
    assert!(headers["content-type"].to_str().unwrap().starts_with("text/html") && !body.contains("detail"));
}

#[tokio::test]
async fn unknown_paths_and_languages() {
    let app = app(json!({}));
    let r = echo(&app);
    let (status, headers, body) = send(&r, get("/nope", &[])).await;
    assert_eq!((status.as_u16(), body.as_str()), (404, "Not Found"));
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let (status, headers, body) = send(&r, get("/nope?lang=de", &[("accept", "text/html,*/*")])).await;
    assert!(status == 404 && body.starts_with("<!doctype html>"));
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["set-cookie"], "crabwire-locale=de; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
    assert!(headers["vary"].to_str().unwrap().contains("Cookie"));
    assert_eq!(send(&r, get("/api/nope", &[("accept", "text/html")])).await.2, "Not Found");
}

#[tokio::test]
async fn updates_block_everything_but_health() {
    let app = app(json!({}));
    let r = crate::http::router(app.clone());
    set_updating(&app, true);
    let (status, headers, body) = send(&r, get("/authorize", &[])).await;
    assert_eq!((status.as_u16(), body.as_str()), (503, r#"{"error":"update_in_progress"}"#));
    assert_eq!(
        (&headers["retry-after"], &headers["cache-control"]),
        (&"10".parse().unwrap(), &"no-store".parse().unwrap())
    );
    assert_eq!(send(&r, get("/healthz", &[])).await.0, 200);
}

#[tokio::test]
async fn bearer_gate() {
    let app = app(json!({"trusted_proxies": ["10.0.0.0/8"]}));
    let r = crate::http::router(app.clone());
    let from = |ip: &str, auth: &str| {
        let mut req = get("/mcp", if auth.is_empty() { &[] } else { std::slice::from_ref(&("x-test", "1")) });
        if !auth.is_empty() {
            req.headers_mut().insert("authorization", auth.parse().unwrap());
        }
        req.headers_mut().insert("x-forwarded-for", ip.parse().unwrap());
        req.extensions_mut().insert(ConnectInfo("10.0.0.1:9".parse::<SocketAddr>().unwrap()));
        req
    };
    let resource = "resource_metadata=\"https://crabwire.example.com/.well-known/oauth-protected-resource\"";
    for _ in 0..25 {
        let (status, headers, body) = send(&r, from("1.1.1.1", "")).await;
        assert!(status == 401 && body.contains("\"unauthorized\""));
        assert_eq!(headers["www-authenticate"], format!("Bearer {resource}, scope=\"switchboard\""));
    }
    for i in 0..20 {
        let auth = if i % 2 == 0 { "Bearer Bearer claude-key-0123456789-0123456789" } else { "cwd_x" };
        let (status, headers, body) = send(&r, from("1.1.1.1", auth)).await;
        assert!(status == 401 && body.contains("invalid_token"), "{status} {body}");
        assert!(headers["www-authenticate"].to_str().unwrap().ends_with(", error=\"invalid_token\""));
    }
    let (status, headers, body) = send(&r, from("1.1.1.1", "wrong")).await;
    assert!(status == 429 && body.contains("slow_down"));
    assert!(headers["retry-after"].to_str().unwrap().parse::<u64>().unwrap() >= 1);
    // Many clients can share the address, so a valid key still works there.
    let good = "bearer claude-key-0123456789-0123456789";
    assert!(![401, 429].contains(&send(&r, from("1.1.1.1", good)).await.0.as_u16()));
    assert_eq!(send(&r, from("1.1.1.1", "")).await.0, 401);
    // Another client behind the same proxy has a count of its own.
    assert_eq!(send(&r, from("2.2.2.2", "wrong")).await.0, 401);
    assert_ne!(send(&r, from("2.2.2.2", good.strip_prefix("bearer ").unwrap())).await.0, 401);
}

#[tokio::test]
async fn special_keys_on_the_wrong_path() {
    let mut cfg = test_config(json!({}));
    cfg.env.insert("CRABWIRE_KEY_CHANNEL".into(), "channel-key-0123456789-0123456789".into());
    let app = App::for_tests(cfg);
    let r = crate::http::router(app);
    let auth = [("authorization", "Bearer channel-key-0123456789-0123456789")];
    let (status, _, body) = send(&r, get("/mcp", &auth)).await;
    assert!(status == 403 && body.contains("insufficient_scope"));
    assert!(![401, 403].contains(&send(&r, get("/inbox/poll?timeout=0", &auth)).await.0.as_u16()));
    let (status, headers, _) = send(&r, get("/healthz", &[("authorization", "Bearer cwd_abc")])).await;
    assert_eq!(status, 401);
    assert_eq!(headers["www-authenticate"], "Bearer error=\"invalid_token\"");
}

/// `(target, detail)` of every audit row.
fn audited(app: &SharedApp) -> Vec<(String, String)> {
    let read = |r: &rusqlite::Row| Ok((r.get(0)?, r.get(1)?));
    let rows = app.store.with(|c| {
        let mut q = c.prepare("SELECT target, detail FROM audit ORDER BY id")?;
        Ok(q.query_map([], read)?.collect::<rusqlite::Result<_>>()?)
    });
    rows.unwrap()
}

#[tokio::test]
async fn a_large_github_delivery_leaves_a_trace() {
    let app = app(json!({}));
    let r = crate::http::router(app.clone());
    let large = Request::post("/github/webhook").header("content-length", "99999999").body(Body::empty()).unwrap();
    assert_eq!(send(&r, large).await.0, 413);
    let rows = audited(&app);
    assert!(rows.len() == 1 && rows[0].0 == "/github/webhook" && rows[0].1.contains("limited to"), "{rows:?}");
}

#[tokio::test]
async fn made_up_paths_do_not_fill_the_audit_log() {
    let app = app(json!({}));
    let r = crate::http::router(app.clone());
    for i in 0..30 {
        let device = send(&r, get(&format!("/x{i}"), &[("authorization", "Bearer cwd_abc")])).await;
        assert_eq!(device.0, 401);
        for area in ["hooks", "companion"] {
            let large = Request::post(format!("/{area}/x{i}")).header("content-length", "99999999");
            assert_eq!(send(&r, large.body(Body::empty()).unwrap()).await.0, 413);
        }
        let guess = send(&r, get(&format!("/mcp/x{i}"), &[("authorization", "Bearer wrong")])).await;
        assert_eq!(guess.0, if i < 20 { 401 } else { 429 });
    }
    let rows = audited(&app);
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(rows.iter().filter(|(target, _)| target == "/mcp").count(), 2);
}

#[tokio::test]
async fn the_audit_log_holds_no_secret_paths() {
    let app = app(json!({}));
    let r = crate::http::router(app.clone());
    let paths = ["/claim/s3cret", "/hooks/wh_1/s3cret", "/routines/claim/owner/s3cret"];
    for (i, path) in paths.into_iter().enumerate() {
        let mut req = get(path, &[("authorization", "Bearer cwd_abc")]);
        req.extensions_mut().insert(ConnectInfo(SocketAddr::from(([9, 9, 9, i as u8], 1))));
        assert_eq!(send(&r, req).await.0, 401);
    }
    let foreign = Request::post("/grant/s3cret").header("origin", "https://evil.example");
    assert_eq!(send(&r, foreign.body(Body::empty()).unwrap()).await.0, 403);
    let targets: Vec<String> = audited(&app).into_iter().map(|(target, _)| target).collect();
    let want = ["/claim/[redacted]", "/hooks/wh_1/[redacted]", "/routines/claim/[redacted]", "/grant/[redacted]"];
    assert_eq!(targets, want);
}

#[tokio::test]
async fn mcp_is_not_gated_when_its_block_is_off() {
    let app = app(json!({"blocks": {"mcp": {"enabled": false}}}));
    let r = crate::http::router(app);
    assert_eq!(send(&r, get("/mcp", &[])).await.0, 404);
    assert_eq!(send(&r, get("/inbox/poll", &[])).await.0, 401);
}

#[tokio::test]
async fn endpoint_rate_limits() {
    let app = app(json!({}));
    let r = crate::http::router(app);
    let register = || Request::post("/register").body(Body::from("[]")).unwrap();
    for _ in 0..20 {
        assert_eq!(send(&r, register()).await.0, 400);
    }
    let (status, headers, body) = send(&r, register()).await;
    assert!(status == 429 && body.contains("slow_down") && headers.contains_key("retry-after"));
    assert_eq!(send(&r, get("/authorize", &[])).await.0, 400);
}

#[tokio::test]
async fn form_checks_run_in_order() {
    let app = app(json!({}));
    let parts = |origin: Option<&str>| {
        let mut req = Request::post("/authorize");
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let mut parts = req.body(()).unwrap().into_parts().0;
        parts.extensions.insert(Origin("https://crabwire.example.com".into()));
        parts
    };
    assert_eq!(form_owner(&app, &parts(Some("https://evil.example")), "").await.unwrap_err().status(), 403);
    assert_eq!(form_owner(&app, &parts(Some("null")), "").await.unwrap_err().status(), 403);
    assert_eq!(form_owner(&app, &parts(Some("https://crabwire.example.com")), "").await.unwrap_err().status(), 401);
    assert_eq!(form_owner(&app, &parts(None), "").await.unwrap_err().status(), 401);
}

#[test]
fn csrf_fields_belong_to_one_owner_session() {
    let app = app(json!({}));
    let owner = |label: &str| Owner { label: label.into() };
    let field = csrf_field(&app, &owner("session:1"));
    assert!(csrf_matches(&app, &owner("session:1"), &field));
    assert!(!csrf_matches(&app, &owner("session:2"), &field));
    assert!(!csrf_matches(&app, &owner("session:1"), ""));
}

#[test]
fn logs_hide_secret_paths() {
    assert_eq!(redact("/grant/abc"), "/grant/[redacted]");
    assert_eq!(redact("/routines/claim/owner/abc"), "/routines/claim/[redacted]");
    assert_eq!(redact("/hooks/muse/cwh_x/state"), "/hooks/muse/[redacted]");
    assert_eq!(redact("/hooks/wh_1/s3cret"), "/hooks/wh_1/[redacted]");
    assert_eq!(redact("/hooks/wh_1"), "/hooks/wh_1");
    assert_eq!(redact("/mcp"), "/mcp");
}

#[tokio::test]
async fn health_shows_details_only_to_the_owner() {
    let app = app(json!({"auth": {"key_scopes": {"claude": ["general"]}}}));
    let r = crate::http::router(app.clone());
    let minimal = format!(r#"{{"status":"ok","version":"{}"}}"#, env!("CARGO_PKG_VERSION"));
    let claude = [("authorization", "Bearer claude-key-0123456789-0123456789")];
    for headers in [&[][..], &claude[..], &[("authorization", "Bearer wrong")][..]] {
        assert_eq!(send(&r, get("/healthz", headers)).await.2, minimal);
    }
    assert!(!access::authenticate(&app, "claude-key-0123456789-0123456789").unwrap().unwrap().owner);
    let owner = [("authorization", "Bearer owner-key-0123456789-0123456789")];
    let (status, headers, body) = send(&r, get("/healthz", &owner)).await;
    assert!(status == 200 && body.contains("version") && headers["cache-control"] == "no-store");
    for _ in 0..25 {
        assert_eq!(send(&r, get("/healthz", &[("authorization", "Bearer wrong")])).await.2, minimal);
    }
    assert_ne!(send(&r, get("/healthz", &owner)).await.2, minimal);
    assert_eq!(send(&r, get("/mcp", &[("authorization", "Bearer wrong")])).await.0, 429);
}
