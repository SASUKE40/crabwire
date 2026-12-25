use super::*;
use crate::http::login::tests::{Answer, BASE, app, call, sign_in};

const OWNER_KEY: &str = "owner-key-0123456789-0123456789";

fn field(name: &str, kind: Kind) -> Field {
    Field { name: name.into(), label: format!("The {name}"), kind }
}

/// Makes a link and returns its path.
fn link(app: &SharedApp, fields: Vec<Field>, then: Then) -> String {
    let (url, expires) = create_link(app, "Save <it>", fields, then).unwrap();
    assert!((expires - util::now() - 1800.0).abs() < 5.0);
    let path = url.strip_prefix(BASE).unwrap().to_string();
    assert_eq!(path.len(), "/claim/".len() + 43);
    path
}

fn token_link(app: &SharedApp, name: &str) -> String {
    link(app, vec![field(name, Kind::Token)], Then::default())
}

/// Posts as `crabwire claim` does.
async fn script(app: &SharedApp, path: &str, key: &str, body: &str) -> Answer {
    let bearer = format!("Bearer {key}");
    call(app, "POST", path, &[("authorization", &bearer), ("accept", "application/json")], body).await
}

#[tokio::test]
async fn a_script_saves_a_value_once() {
    let app = app(json!({}));
    let path = token_link(&app, "SLACK_BOT_TOKEN");
    let wrong = script(&app, &path, "claude-key-0123456789-0123456789", "token=abc").await;
    assert_eq!((wrong.status, &wrong.json()["error"]), (403, &json!("claim_owner_key")));
    let bad = script(&app, &path, OWNER_KEY, "token=a%0Ab").await;
    assert_eq!((bad.status, &bad.json()["error"]), (400, &json!("claim_input")));
    assert_eq!(bad.header("cache-control"), "no-store");
    assert_eq!(secret(&app, "SLACK_BOT_TOKEN"), None);

    assert!(has_open_link(&app, "SLACK_BOT_TOKEN").unwrap());
    assert_eq!(script(&app, &path, OWNER_KEY, "token=+abc+").await.status, 200);
    assert!(!has_open_link(&app, "SLACK_BOT_TOKEN").unwrap());
    assert_eq!(secret(&app, "SLACK_BOT_TOKEN").as_deref(), Some("abc"));
    let again = script(&app, &path, OWNER_KEY, "token=def").await;
    assert_eq!((again.status, &again.json()["error"]), (410, &json!("claim_unavailable")));
    assert_eq!(script(&app, "/claim/unknown", OWNER_KEY, "token=def").await.status, 410);
    assert_eq!(secret(&app, "SLACK_BOT_TOKEN").as_deref(), Some("abc"));

    let raw: Vec<u8> =
        app.store.with(|c| Ok(c.query_row("SELECT value FROM claim_secrets", [], |r| r.get(0))?)).unwrap();
    assert!(!raw.windows(3).any(|w| w == b"abc"), "sealed at rest");
}

#[tokio::test]
async fn a_limited_owner_key_is_refused() {
    let app = app(json!({"auth": {"key_tools": {"owner": ["send"]}}}));
    store_secret(&app, "ANY", "x").unwrap();
    sign_in(&app).await;
    let path = token_link(&app, "TOKEN_A");
    assert_eq!(script(&app, &path, OWNER_KEY, "token=abc").await.status, 403);
}

#[tokio::test]
async fn the_page_for_a_signed_in_owner() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let path = token_link(&app, "TOKEN_A");
    let page = call(&app, "GET", &path, &[("cookie", &cookie)], "").await;
    assert_eq!(page.status, 200);
    assert!(page.text.contains(&csrf) && page.text.contains("Save &lt;it&gt;") && page.text.contains("name=\"token\""));
    assert!(!page.text.contains("<script") && !page.text.contains("owner_key"));
    let csp = page.header("content-security-policy");
    assert!(csp.contains("form-action 'self'") && !csp.contains("script-src") && !csp.contains("unsafe"));

    let headers = [("cookie", cookie.as_str()), ("origin", BASE)];
    assert_eq!(call(&app, "POST", &path, &headers, "token=abc").await.status, 403);
    let evil = [("cookie", cookie.as_str()), ("origin", "https://evil.example")];
    let good = format!("token=abc&csrf={csrf}");
    assert_eq!(call(&app, "POST", &path, &evil, &good).await.status, 403);
    let bad = call(&app, "POST", &path, &headers, &format!("token=&csrf={csrf}")).await;
    assert_eq!(bad.status, 400);
    assert!(bad.text.contains("role=\"alert\"") && bad.text.contains("name=\"token\""), "the form comes back");
    let done = call(&app, "POST", &path, &headers, &good).await;
    assert_eq!(done.status, 200);
    assert!(!done.text.contains("abc"));
    assert_eq!(call(&app, "GET", &path, &[("cookie", &cookie)], "").await.status, 410);
}

#[tokio::test]
async fn a_proxy_header_does_not_hide_the_session() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let path = token_link(&app, "TOKEN_A");
    let proxy = format!("Basic {}", util::b64("me:proxy"));
    let headers = [("cookie", cookie.as_str()), ("origin", BASE), ("authorization", proxy.as_str())];
    for _ in 0..25 {
        assert_eq!(call(&app, "POST", &path, &headers, "token=abc").await.status, 403, "it still needs csrf");
    }
    assert_eq!(call(&app, "POST", &path, &headers, &format!("token=abc&csrf={csrf}")).await.status, 200);
    let path = token_link(&app, "TOKEN_B");
    for _ in 0..20 {
        let wrong = script(&app, &path, "wrong", "token=abc").await;
        assert_eq!((wrong.status, &wrong.json()["error"]), (403, &json!("claim_owner_key")));
    }
    assert_eq!(script(&app, &path, "wrong", "token=abc").await.status, 429);
    assert_eq!(script(&app, &path, OWNER_KEY, "token=abc").await.status, 200, "the right key still works");
}

#[tokio::test]
async fn without_sign_in_methods_the_page_asks_for_the_key() {
    let app = app(json!({}));
    let path = token_link(&app, "TOKEN_A");
    assert!(call(&app, "GET", &path, &[], "").await.text.contains("name=\"owner_key\""));
    let headers = [("accept", "application/json")];
    let wrong = call(&app, "POST", &path, &headers, "token=abc&owner_key=no").await;
    assert_eq!(wrong.json()["error"], "claim_owner_key");
    let evil = [("accept", "application/json"), ("origin", "https://evil.example")];
    let body = format!("token=abc&owner_key={OWNER_KEY}");
    assert_eq!(call(&app, "POST", &path, &evil, &body).await.json(), json!({"error": "csrf"}));
    assert_eq!(call(&app, "POST", &path, &headers, &body).await.status, 200);
}

#[tokio::test]
async fn with_a_sign_in_method_the_page_wants_a_session() {
    let app = app(json!({"auth": {
        "owner_emails": ["me@example.com"],
        "cloudflare_access": {"team_domain": "t.cloudflareaccess.com", "aud": "a"},
    }}));
    let path = token_link(&app, "TOKEN_A");
    let page = call(&app, "GET", &path, &[], "").await;
    assert_eq!(page.status, 303);
    assert_eq!(page.header("location"), format!("/login?next=%2Fclaim%2F{}", &path["/claim/".len()..]));
    let body = format!("token=abc&owner_key={OWNER_KEY}");
    let res = call(&app, "POST", &path, &[("accept", "application/json")], &body).await;
    assert_eq!((res.status, res.json()), (401, json!({"error": "signed_out"})));
}

#[tokio::test]
async fn a_group_is_saved_whole_or_not_at_all() {
    let app = app(json!({}));
    let path = link(&app, vec![field("APP_ID", Kind::Id), field("APP_KEY", Kind::Token)], Then::default());
    let bad = script(&app, &path, OWNER_KEY, "APP_ID=x1&APP_KEY=k").await;
    assert_eq!(bad.status, 400);
    assert!(bad.json()["message"].as_str().unwrap().starts_with("The APP_ID: "));
    assert_eq!(script(&app, &path, OWNER_KEY, "APP_ID=1").await.status, 400);
    assert!(!is_stored(&app, "APP_ID"));
    let json = call(
        &app,
        "POST",
        &path,
        &[("authorization", &format!("Bearer {OWNER_KEY}")), ("content-type", "application/json")],
        "{\"APP_ID\":\"1\",\"APP_KEY\":\"k\"}",
    )
    .await;
    assert_eq!(json.status, 200);
    assert_eq!((secret(&app, "APP_ID").as_deref(), secret(&app, "APP_KEY").as_deref()), (Some("1"), Some("k")));
}

#[tokio::test]
async fn saving_closes_older_links_only() {
    let app = app(json!({}));
    let [first, second, third] = [1, 2, 3].map(|_| token_link(&app, "TOKEN_A"));
    let other = token_link(&app, "TOKEN_B");
    assert_eq!(script(&app, &second, OWNER_KEY, "token=2").await.status, 200);
    assert_eq!(script(&app, &first, OWNER_KEY, "token=1").await.status, 410);
    assert_eq!(script(&app, &third, OWNER_KEY, "token=3").await.status, 200);
    close_links(&app, "TOKEN_B").unwrap();
    assert_eq!(script(&app, &other, OWNER_KEY, "token=4").await.status, 410);
}

#[tokio::test]
async fn links_expire() {
    let app = app(json!({}));
    let path = token_link(&app, "TOKEN_A");
    assert_eq!(open_links(&app).unwrap().len(), 1);
    app.store.with(|c| Ok(c.execute("UPDATE claim_links SET expires_at=?1", [util::now() - 1.0])?)).unwrap();
    assert_eq!(script(&app, &path, OWNER_KEY, "token=1").await.status, 410);
    assert!(open_links(&app).unwrap().is_empty());
}

#[tokio::test]
async fn a_replacement_link_cannot_overwrite_a_newer_value() {
    let app = app(json!({}));
    store_secret(&app, "TOKEN_A", "old").unwrap();
    let make = || {
        let (url, _) =
            create_replacement_link(&app, "Replace", vec![field("TOKEN_A", Kind::Token)], Then::default()).unwrap();
        url.strip_prefix(BASE).unwrap().to_string()
    };
    let path = make();
    app.store.with(|c| put_secret(&app, c, "TOKEN_A", "newer")).unwrap();
    assert_eq!(script(&app, &path, OWNER_KEY, "token=late").await.status, 410);
    assert_eq!(secret(&app, "TOKEN_A").as_deref(), Some("newer"));
    assert_eq!(script(&app, &make(), OWNER_KEY, "token=newest").await.status, 200);
    assert_eq!(secret(&app, "TOKEN_A").as_deref(), Some("newest"));
}

#[tokio::test]
async fn a_reveal_shows_the_value_once() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    store_secret(&app, "CRABWIRE_INTERNAL_HOOK", "s<cret").unwrap();
    let path = link(&app, vec![field("CRABWIRE_INTERNAL_HOOK", Kind::Reveal)], Then::default());
    let headers = [("cookie", cookie.as_str())];
    assert!(!call(&app, "GET", &path, &headers, "").await.text.contains("cret"));
    let shown = call(&app, "POST", &path, &headers, &format!("csrf={csrf}")).await;
    assert!(shown.status == 200 && shown.text.contains("s&lt;cret"));
    assert_eq!(call(&app, "POST", &path, &headers, &format!("csrf={csrf}")).await.status, 410);
}

#[tokio::test]
async fn a_failed_approval_can_be_tried_again() {
    let app = app(json!({}));
    let then = Then { owner: "pairing".into(), data: json!({"request": "gone"}) };
    let path = link(&app, vec![field("approve", Kind::Approval)], then);
    assert_eq!(script(&app, &path, OWNER_KEY, "token=yes").await.status, 400);
    assert_eq!(script(&app, &path, OWNER_KEY, "token=approve").await.status, 400);
    assert!(has_open_link(&app, "approve").unwrap());
}

#[test]
fn messages_never_repeat_the_value() {
    let values = [("A".to_string(), "hunter2".to_string())];
    let leak = pages::input_error(&Error::invalid("hunter2 is wrong"), &values);
    assert!(leak.code == "claim_input" && !leak.message.contains("hunter2"));
    assert!(!pages::input_error(&Error::internal("db path"), &values).message.contains("db"));
    assert_eq!(pages::input_error(&Error::upstream("Use a bot token"), &values).message, "Use a bot token");
}

#[test]
fn precedence_and_reserved_names() {
    let mut cfg = crate::config::test_config(json!({}));
    cfg.env.insert("A_TOKEN".into(), "env".into());
    cfg.env.insert("CRABWIRE_INTERNAL_X".into(), "hidden".into());
    let app = crate::app::App::for_tests(cfg);
    assert_eq!((secret(&app, "A_TOKEN").as_deref(), is_stored(&app, "A_TOKEN")), (Some("env"), false));
    store_secret(&app, "A_TOKEN", "stored").unwrap();
    assert_eq!((secret(&app, "A_TOKEN").as_deref(), is_stored(&app, "A_TOKEN")), (Some("stored"), true));
    assert!(delete_secret(&app, "A_TOKEN").unwrap() && !delete_secret(&app, "A_TOKEN").unwrap());
    assert_eq!(secret(&app, "A_TOKEN").as_deref(), Some("env"));
    assert_eq!(secret(&app, "CRABWIRE_INTERNAL_X"), None);
    assert_eq!(internal_secret(&app, "CRABWIRE_INTERNAL_X").as_deref(), Some("hidden"));

    store_secret(&app, "A_TOKEN", "stored").unwrap();
    app.store
        .with(|c| Ok(c.execute("UPDATE claim_secrets SET value=x'00112233445566778899aabbccddeeff'", [])?))
        .unwrap();
    assert_eq!(secret(&app, "A_TOKEN").as_deref(), Some("env"), "an unreadable value counts as missing");
}

#[test]
fn field_lists_are_checked() {
    let app = app(json!({}));
    let long = "a".repeat(129);
    for fields in [
        vec![],
        vec![field("1A", Kind::Token)],
        vec![field("a-b", Kind::Token)],
        vec![field(&long, Kind::Token)],
        vec![field("csrf", Kind::Token)],
        vec![field("A", Kind::Token), field("A", Kind::Id)],
        vec![field("A", Kind::Token), field("B", Kind::Reveal)],
    ] {
        assert!(create_link(&app, "t", fields, Then::default()).is_err());
    }
    let keyless =
        crate::app::App::for_tests(crate::config::Config::from_value(json!({"public_url": BASE}), Default::default()));
    let e = create_link(&keyless, "t", vec![field("A", Kind::Token)], Then::default()).unwrap_err();
    assert!(e.message.starts_with("token links need owner sign-in configured"));
}

#[tokio::test]
async fn agents_collect_only_their_own_secrets() {
    let app = app(json!({}));
    deliver_to_agent(&app, "claude", "GITHUB_TOKEN", "one").unwrap();
    deliver_to_agent(&app, "claude", "pairing:ak_1", "two").unwrap();
    deliver_to_agent(&app, "codex", "GITHUB_TOKEN", "three").unwrap();
    let who = |agent: &str, auth| Caller { agent: agent.into(), auth, ..Caller::system("mcp") };
    let get = async |who: Caller, args: Value| Ok::<_, Error>(call_tool(&app, &who, args).await?.structured);
    let claude = || who("claude", AuthKind::Key);
    assert_eq!(
        get(claude(), json!({})).await.unwrap(),
        json!({"secrets": {"GITHUB_TOKEN": "one", "pairing:ak_1": "two"}})
    );
    assert_eq!(
        get(claude(), json!({"name": "GITHUB_TOKEN"})).await.unwrap(),
        json!({"secrets": {"GITHUB_TOKEN": "one"}}),
        "reading again works"
    );
    assert!(get(claude(), json!({"name": "OTHER"})).await.is_err());
    assert_eq!(get(who("new", AuthKind::Connect), json!({"name": null})).await.unwrap(), json!({"secrets": {}}));
    for auth in [AuthKind::OwnerSession, AuthKind::InboxKey, AuthKind::Companion, AuthKind::Internal] {
        assert_eq!(get(who("claude", auth), json!({})).await.unwrap_err().status, 403);
    }
    app.store.tx(|tx| withdraw(tx, "pairing:ak_1")).unwrap();
    assert_eq!(waiting_for(&app, "claude").unwrap(), ["GITHUB_TOKEN"]);
}

async fn call_tool(app: &SharedApp, who: &Caller, args: Value) -> Result<ToolOutput> {
    super::call(app, who, "secrets_get", args).await
}
