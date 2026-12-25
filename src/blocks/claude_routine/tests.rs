use super::{store::Key, *};
use crate::{
    app::App,
    blocks::routines::fake::Provider,
    config::test_config,
    core::{claims, inbox, notices, targets as core_targets},
    http::login::tests::sign_in,
};
use axum::{body::Body, http::Request};
use tower::ServiceExt;

const TOKEN: &str = concat!("sk-ant-oat01-", "first_token-0123456789");
const OTHER: &str = concat!("sk-ant-oat01-", "other_token-0123456789");
const PAUSED: (u16, &str, &str) = (403, "", "{\"error\":{\"message\":\"This project is paused.\"}}");

fn app_with(block: Value) -> SharedApp {
    App::for_tests(test_config(json!({"blocks": {"claude-routine": block}})))
}
fn app() -> SharedApp {
    app_with(json!({}))
}
fn owner() -> Caller {
    Caller { agent: "owner".into(), ..Caller::system("console") }
}
fn agent(name: &str) -> Caller {
    let trust = Trust::OwnerAgent;
    Caller { agent: name.into(), label: name.into(), auth: AuthKind::Key, owner: false, trust, ..Caller::system("mcp") }
}
async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<Value> {
    app.block(KIND_NAME)?.call_tool(app, who, tool, args).await.map(|o| o.structured)
}
async fn add(app: &SharedApp, args: Value) -> Value {
    let mut all = json!({"fire_url": "trig_A1", "token": TOKEN});
    all.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
    call(app, &owner(), "routine_add", all).await.unwrap()
}
async fn listed(app: &SharedApp) -> Value {
    call(app, &owner(), "routine_list", json!({})).await.unwrap()
}
async fn status_of(app: &SharedApp) -> String {
    listed(app).await["routines"][0]["status"].as_str().unwrap().into()
}
fn project(app: &SharedApp, slug: &str, name: &str, links: Value) {
    projects::create(app, &owner(), slug, name, "", links, false).unwrap();
}
async fn send(app: &SharedApp, who: &str, args: Value) -> Result<Value> {
    crate::core::messaging::send(app, &agent(who), args).await
}

// ---- Settings ----

#[test]
fn formats() {
    assert_eq!(trigger_id("curl https://api.example/v1/routines/trig_01AbC/fire -X POST").unwrap(), "trig_01AbC");
    assert_eq!(trigger_id("trig_"), None);
    assert!(valid_token(TOKEN) && valid_token("sk-ant-0123456789"));
    for bad in ["sk-ant-012345678", "sk-ant-0123456789!", "sk-0123456789012", "sk-ant-01234 56789"] {
        assert!(!valid_token(bad), "{bad}");
    }
    assert_eq!(store::default_env("claude-app"), "CLAUDE_ROUTINE_TOKEN_CLAUDE_APP");
}

#[test]
fn wrong_settings_are_refused_without_repeating_them() {
    for row in [
        json!({"token_env": TOKEN}),
        json!({"agent": "Not An Agent sk-ant-"}),
        json!({"project": "General sk-ant-"}),
        json!({"slugs": ["sk-ant- x"]}),
        json!({"primary": "sk-ant-"}),
        json!("sk-ant-"),
    ] {
        let cfg = BlockCfg { name: "cr".into(), kind: KIND_NAME.into(), raw: json!({"routines": {"app": row}}) };
        let e = store::configured(&cfg).map(drop).unwrap_err();
        assert!(e.message.starts_with("blocks.cr.routines.app") && !e.message.contains("sk-ant-"), "{}", e.message);
    }
}

#[tokio::test]
async fn config_routines_read_their_token_from_the_environment() {
    let mut cfg = test_config(json!({"blocks": {"claude-routine": {"routines": {
        "claude-app": {"routine_id": "https://x/trig_9/fire", "project": "app", "name": "App", "slugs": ["app-bot"]},
        "no-id": {"token_env": "OTHER"}, "no-token": {"routine_id": "trig_1"},
    }}}}));
    cfg.env.insert("CLAUDE_ROUTINE_TOKEN_CLAUDE_APP".into(), TOKEN.into());
    let app = App::for_tests(cfg);
    let rows = listed(&app).await;
    assert_eq!(
        rows["routines"][0],
        json!({
            "name": "claude-app", "routine_id": "trig_9", "agent": "claude", "project": "app", "kind": "project",
            "source": "config", "claude_project": "App", "primary": true, "slugs": ["claude-app", "app-bot"],
            "status": "untested", "visibility": "private",
        })
    );
    assert_eq!(rows["routines"][1]["status"], "no routine id");
    assert_eq!(rows["routines"][2]["status"], "no token");
    assert_eq!((&rows["routines"][1]["primary"], &rows["routines"][2]["primary"]), (&json!(true), &json!(false)));
    let health = app.block(KIND_NAME).unwrap().health(&app, true);
    assert_eq!(health["problems"].as_array().unwrap().len(), 2);
    assert_eq!(health["next_step"], Value::Null);

    for (tool, args) in [
        ("routine_add", json!({"fire_url": "trig_9", "token": TOKEN, "name": "no-id", "replace": true})),
        ("routine_remove", json!({"name": "no-id"})),
        (
            "routine_register",
            json!({"fire_url": "trig_9", "claude_project": "App", "project": "x", "create_new": true}),
        ),
    ] {
        let e = call(&app, &owner(), tool, args).await.unwrap_err();
        assert!(e.message.contains("config"), "{tool}: {}", e.message);
    }
}

// ---- Tools ----

#[tokio::test]
async fn without_routines() {
    let app = app();
    assert_eq!(listed(&app).await, json!({"routines": [], "pending": []}));
    let health = app.block(KIND_NAME).unwrap().health(&app, true);
    assert!(health["next_step"].is_string() && health.get("routines").is_none());
    let e = send(&app, "codex", json!({"task": "hello"})).await.unwrap_err();
    assert_eq!(e.message, "There is no Claude routine for this project and mailbox.");
}

#[tokio::test]
async fn adding_replacing_and_removing() {
    let app = app();
    project(&app, "app", "App", Value::Null);
    let row = add(&app, json!({"project": "app"})).await;
    assert_eq!(
        (&row["name"], &row["status"], &row["source"]),
        (&json!("claude-app"), &json!("untested"), &json!("stored"))
    );
    assert_eq!(row["slugs"], json!(["claude-app"]));
    assert!(!listed(&app).await.to_string().contains("sk-ant-"));
    let sealed: Vec<u8> =
        app.store.with(|c| Ok(c.query_row("SELECT token FROM claude_routines", [], |r| r.get(0))?)).unwrap();
    assert!(!sealed.windows(6).any(|w| w == b"sk-ant"));

    let e =
        call(&app, &owner(), "routine_add", json!({"fire_url": "trig_B", "token": TOKEN, "name": "claude-app"})).await;
    assert_eq!(e.unwrap_err().code, "conflict");
    let row = add(&app, json!({"fire_url": "trig_B", "name": "claude-app", "replace": true})).await;
    assert_eq!((&row["routine_id"], &row["project"]), (&json!("trig_B"), &Value::Null));
    assert_eq!(add(&app, json!({"fire_url": "trig_C", "project": "app"})).await["name"], "claude-app-2");

    for bad in [json!({"token": "nope"}), json!({"fire_url": "x"}), json!({"project": "none"}), json!({"name": "A b"})]
    {
        let mut args = json!({"fire_url": "trig_D", "token": TOKEN});
        args.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
        assert!(call(&app, &owner(), "routine_add", args).await.is_err(), "{bad}");
    }
    let gone = |name: &'static str| {
        let app = app.clone();
        async move { call(&app, &owner(), "routine_remove", json!({"name": name})).await }
    };
    assert_eq!(gone("claude-app").await.unwrap(), json!({"removed": true}));
    assert_eq!(gone("claude-app").await.unwrap(), json!({"removed": false}));
}

#[tokio::test]
async fn only_the_owner_adds_and_never_a_paired_agent() {
    let app = app();
    let args = json!({"fire_url": "trig_A", "token": TOKEN});
    assert!(call(&app, &agent("claude"), "routine_add", args.clone()).await.is_err());
    // A one-time approval lends the owner's rights, but a paired agent would still have seen the token.
    let paired = Caller { auth: AuthKind::Connect, owner: true, ..agent("claude") };
    let e = call(&app, &paired, "routine_add", args).await.unwrap_err();
    assert_eq!((e.status, listed(&app).await["routines"].as_array().unwrap().len()), (403, 0));
    assert!(call(&app, &agent("claude"), "routine_remove", json!({"name": "x"})).await.is_err());
    assert!(
        call(&app, &agent("codex"), "routine_register", json!({"fire_url": "trig_A", "claude_project": "A"}))
            .await
            .is_err()
    );
}

// ---- Choosing ----

#[tokio::test]
async fn the_stored_mark_wins_over_the_config() {
    let app = app_with(
        json!({"routines": {"one": {"routine_id": "trig_1"}, "two": {"routine_id": "trig_2", "primary": true}}}),
    );
    project(&app, "app", "App", Value::Null);
    let chosen = |project: Option<&str>| wakes::routine_for(&app, "claude", project).unwrap().unwrap().name;
    assert_eq!(chosen(None), "two");
    add(&app, json!({"name": "three", "primary": true})).await;
    assert_eq!(chosen(None), "three");
    let done = console_primary(&app, &owner(), "one", None).unwrap();
    assert_eq!((done, chosen(None)), (json!({"name": "one", "primary": true}), "one".into()));
    add(&app, json!({"name": "three", "primary": true})).await;
    add(&app, json!({"name": "three", "primary": false})).await;
    assert_eq!(chosen(None), "two");

    assert_eq!(chosen(Some("app")), "two");
    add(&app, json!({"name": "four", "fire_url": "trig_4", "project": "app"})).await;
    add(&app, json!({"name": "five", "fire_url": "trig_5", "project": "app", "primary": true})).await;
    assert_eq!(chosen(Some("app")), "five");
    let rows = core_targets::all(&app, true).await.unwrap().0;
    let slugs = |name: &str| rows.iter().find(|t| t.id == name).unwrap().slugs.clone();
    assert_eq!((slugs("five"), slugs("four")), (vec!["five".into(), "claude-app".into()], vec!["four".to_string()]));
    // A routine that moves to another project leaves its mark behind.
    add(&app, json!({"name": "five", "fire_url": "trig_5"})).await;
    assert_eq!(chosen(Some("app")), "four");
}

#[tokio::test]
async fn a_named_general_routine_gives_way_to_the_projects_own() {
    let provider = Provider::start(vec![]).await;
    let app = app_with(json!({"api_url": provider.url}));
    project(&app, "app", "App", Value::Null);
    project(&app, "web", "Web", Value::Null);
    add(&app, json!({"name": "general"})).await;
    add(&app, json!({"name": "second", "fire_url": "trig_2"})).await;
    add(&app, json!({"name": "own", "fire_url": "trig_3", "project": "app"})).await;
    let routine = |to: &str, project: &str| {
        let (app, args) = (app.clone(), json!({"to": to, "project": project, "task": "go"}));
        async move { send(&app, "codex", args).await.map(|v| v["routine"].clone()) }
    };
    assert_eq!(routine("second", "app").await.unwrap(), "own");
    assert_eq!(routine("second", "web").await.unwrap(), "second");
    assert_eq!(routine("claude", "web").await.unwrap(), "general");
    assert_eq!(routine("claude-app", "app").await.unwrap(), "own");
    assert!(routine("own", "web").await.is_err());
}

// ---- Firing ----

#[tokio::test]
async fn a_message_starts_a_session() {
    let body = "{\"claude_code_session_id\":\"s1\",\"claude_code_session_url\":\"https://claude.example/s1\"}";
    let provider = Provider::start(vec![(200, "", body), (200, "", "not json")]).await;
    let app = app_with(json!({"api_url": provider.url}));
    project(&app, "app", "App", Value::Null);
    add(&app, json!({"project": "app"})).await;
    let sent = send(&app, "codex", json!({"to": "claude-app", "task": "Look at this\nplease"})).await.unwrap();
    assert_eq!((&sent["fired"], &sent["outcome"], &sent["mailbox"]), (&json!(true), &json!("fired"), &json!(true)));
    assert_eq!((&sent["session_id"], &sent["session_url"]), (&json!("s1"), &json!("https://claude.example/s1")));
    assert_eq!(sent["wake_target"], "claude-routine:routine:claude-app");

    let seen = provider.last();
    assert!(seen.head.starts_with("POST /v1/claude_code/routines/trig_A1/fire HTTP/1.1"), "{}", seen.head);
    assert_eq!(seen.header("authorization"), Some(format!("Bearer {TOKEN}").as_str()));
    assert_eq!(seen.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(seen.json().as_object().unwrap().len(), 1);
    let text = seen.json()["text"].as_str().unwrap().to_string();
    let (message, note) = text.split_once("\n\n---\n").unwrap();
    assert!(message.ends_with("\n\nLook at this\nplease"), "{message}");
    let handle = sent["conversation"].as_str().unwrap();
    assert!(
        note.contains("codex")
            && note.contains(&format!("reply(conversation=\"{handle}\", text=<answer>, final=true)"))
    );
    assert!(note.contains("crabwire_guide(trigger=\"message\")") && note.contains("project is app"));

    assert_eq!(status_of(&app).await, "tested");
    let row = &console_rows(&app).unwrap()[0];
    assert!(row["last_seen_at"].is_string() && row["address"] == "claude-routine:routine:claude-app");
    let again = send(&app, "codex", json!({"to": "claude-app", "task": "again"})).await.unwrap();
    assert_eq!((&again["fired"], again.get("session_id")), (&json!(true), None));
    add(&app, json!({"project": "app", "token": OTHER})).await;
    assert_eq!(status_of(&app).await, "untested");
}

#[tokio::test]
async fn a_send_without_target_goes_to_the_general_routine() {
    let provider = Provider::start(vec![]).await;
    let app = app_with(json!({"api_url": provider.url}));
    add(&app, json!({})).await;
    let sent = send(&app, "codex", json!({"task": "hello"})).await.unwrap();
    assert_eq!((&sent["fired"], &sent["routine"], &sent["mailbox"]), (&json!(true), &json!("claude"), &json!(true)));
    let items = inbox::after(&app, &agent("claude"), 0, 10).unwrap();
    assert_eq!((items.len(), &items[0]["text"], &items[0]["handle"]), (1, &json!("hello"), &sent["conversation"]));
    // Its own message does not start it.
    let own = send(&app, "claude", json!({"task": "note to self"})).await.unwrap();
    assert_eq!((&own["fired"], provider.count()), (&json!(false), 1));
}

#[tokio::test]
async fn listened_channels_and_digests_get_their_own_text() {
    let app = app();
    add(&app, json!({})).await;
    let cfg = app.block(KIND_NAME).unwrap().cfg().clone();
    let entry = store::find(&app, &cfg, "claude").unwrap().unwrap();
    let handle = crate::core::conversations::new_handle();
    crate::core::conversations::create(
        &app,
        crate::core::conversations::Conversation {
            handle: handle.clone(),
            owner: "claude".into(),
            destination: "mailbox".into(),
            origin: json!({"block": "slack", "mode": "listen"}),
            ..Default::default()
        },
    )
    .unwrap();
    let mut wake = Wake {
        routine: entry.routine(&cfg.name),
        handle,
        cursor: 1,
        subject: "Dana".into(),
        text: "lunch?".into(),
        project: None,
        from: json!({"label": "Dana"}),
        trust: Trust::External,
    };
    let text = fire::compose(&app, &wake, &entry);
    assert!(text.contains("information only") && text.contains("to_owner=true") && text.contains("stay silent"));
    wake.handle.clear();
    assert_eq!(fire::compose(&app, &wake, &entry), "Dana\n\nlunch?");
}

#[tokio::test]
async fn what_is_repeated_and_what_is_not() {
    for (script, requests, outcome, status) in [
        (vec![(503, "", ""), (503, "", "")], 3, "fired", "tested"),
        (vec![(503, "", ""), (503, "", ""), (503, "", "")], 3, "failed", "failed: HTTP 503"),
        (vec![(429, "retry-after: 6\r\n", "")], 1, "failed", "failed: HTTP 429"),
        (vec![(429, "retry-after: 0\r\n", "")], 2, "fired", "tested"),
        (vec![(500, "", "")], 1, "ambiguous", "ambiguous: HTTP 500"),
        (vec![(0, "", "")], 1, "ambiguous", "ambiguous: no answer"),
        (vec![(403, "", "no access")], 1, "failed", "failed: HTTP 403"),
        (vec![(302, "location: http://127.0.0.1:1/\r\n", "")], 1, "failed", "failed: HTTP 302"),
    ] {
        let provider = Provider::start(script).await;
        let app = app_with(json!({"api_url": provider.url}));
        add(&app, json!({})).await;
        let sent = send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
        assert_eq!((sent["outcome"].as_str(), provider.count()), (Some(outcome), requests), "{status}");
        assert_eq!(status_of(&app).await, status);
    }
    let app = app_with(json!({"api_url": "http://127.0.0.1:1"}));
    add(&app, json!({})).await;
    let sent = send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
    assert_eq!(
        (&sent["reason"], status_of(&app).await),
        (&json!("connect_failed"), "failed: connection failed".into())
    );
}

#[tokio::test]
async fn a_missing_token_makes_no_request() {
    let provider = Provider::start(vec![]).await;
    let app = app_with(json!({"api_url": provider.url, "routines": {"claude": {"routine_id": "trig_1"}}}));
    let sent = send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
    assert_eq!((&sent["reason"], provider.count()), (&json!("credentials_unavailable"), 0));
}

// ---- Paused projects ----

#[tokio::test]
async fn a_paused_project_is_woken_without_text() {
    let provider = Provider::start(vec![PAUSED]).await;
    let app = app_with(json!({"api_url": provider.url}));
    project(&app, "app", "App", Value::Null);
    add(&app, json!({"project": "app"})).await;
    let sent = send(&app, "codex", json!({"to": "claude-app", "task": "secret plan"})).await.unwrap();
    assert_eq!((&sent["fired"], &sent["woken_without_text"]), (&json!(true), &json!(true)));
    assert_eq!((provider.count(), provider.last().body.as_str()), (2, "{}"));

    let pickup = |who: &str, args: Value| {
        let (app, who) = (app.clone(), agent(who));
        async move { call(&app, &who, "routine_pickup", args).await.unwrap() }
    };
    let nothing = pickup("codex", json!({})).await;
    assert!(nothing["conversation"].is_null() && nothing["note"].is_string());
    assert!(pickup("claude", json!({"project": "other"})).await["conversation"].is_null());
    assert!(pickup("claude", json!({"routine": "TRIG_a1", "claude_project": "x"})).await["conversation"].is_null());
    let got = pickup("claude", json!({"routine": "TRIG_a1", "project": "APP"})).await;
    assert_eq!((&got["conversation"], &got["routine"]), (&sent["conversation"], &json!("claude-app")));
    assert_eq!((&got["project"], &got["trust"]), (&json!("app"), &json!("owner-agent")));
    assert!(got["text"].as_str().unwrap().contains("secret plan") && got["memory"]["next"].is_string());
    assert!(got["from"]["agent"] == "codex" && got["requester"]["id"] == "codex" && got["chain"].is_array());
    assert!(pickup("claude", json!({})).await["conversation"].is_null(), "handed out once");
}

#[tokio::test]
async fn a_second_refusal_forgets_the_text_and_a_lost_answer_keeps_it() {
    for (second, outcome, kept) in [(PAUSED, "failed", false), ((0, "", ""), "ambiguous", true)] {
        let provider = Provider::start(vec![PAUSED, second]).await;
        let app = app_with(json!({"api_url": provider.url}));
        add(&app, json!({})).await;
        let sent = send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
        assert_eq!((sent["outcome"].as_str(), provider.count()), (Some(outcome), 2));
        let got = call(&app, &agent("claude"), "routine_pickup", json!({})).await.unwrap();
        assert_eq!(got["conversation"].is_string(), kept);
    }
}

#[tokio::test]
async fn texts_wait_for_a_day() {
    let provider = Provider::start(vec![PAUSED]).await;
    let app = app_with(json!({"api_url": provider.url}));
    add(&app, json!({})).await;
    send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
    app.store.with(|c| Ok(c.execute("UPDATE claude_pickups SET at=at-86401", [])?)).unwrap();
    assert!(call(&app, &agent("claude"), "routine_pickup", json!({})).await.unwrap()["conversation"].is_null());
}

// ---- Rejected tokens ----

fn notice(app: &SharedApp) -> Option<String> {
    let open = notices::open(app).unwrap();
    open.iter().find_map(|n| n["text"].as_str().filter(|t| t.contains("rejected the token")).map(str::to_string))
}

#[tokio::test]
async fn a_rejected_token_gets_one_link_that_replaces_only_it() {
    let provider = Provider::start(vec![(401, "", ""), (401, "", "")]).await;
    let app = app_with(json!({"api_url": provider.url}));
    project(&app, "app", "App", Value::Null);
    add(&app, json!({"project": "app", "primary": true})).await;
    let sent = send(&app, "codex", json!({"to": "claude-app", "task": "go"})).await.unwrap();
    assert_eq!(sent["reason"], "credentials_rejected");
    let text = notice(&app).unwrap();
    let path = text[text.find("/routines/claim/owner/").unwrap()..].to_string();
    assert!(!text.contains("sk-ant-"));
    send(&app, "codex", json!({"to": "claude-app", "task": "go again"})).await.unwrap();
    assert_eq!(notice(&app).unwrap(), text);
    assert_eq!(listed(&app).await["pending"], json!([]), "it is not a registration");

    let (cookie, csrf) = sign_in(&app).await;
    let done = web(&app, "POST", &path, &[("cookie", &cookie)], &format!("csrf={csrf}&token={OTHER}")).await;
    assert_eq!(done.0, 200, "{}", done.2);
    assert_eq!(notice(&app), None);
    let row = &listed(&app).await["routines"][0];
    assert_eq!((&row["status"], &row["project"], &row["primary"]), (&json!("untested"), &json!("app"), &json!(true)));
    assert_eq!(web(&app, "GET", &path, &[("cookie", &cookie)], "").await.0, 410);
}

#[tokio::test]
async fn a_replacement_link_ends_when_the_token_changes_another_way() {
    let provider = Provider::start(vec![(401, "", "")]).await;
    let app = app_with(json!({"api_url": provider.url}));
    add(&app, json!({})).await;
    send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
    let text = notice(&app).unwrap();
    let id = text.rsplit('/').next().unwrap().to_string();
    let usable = || app.store.with(|c| store::usable(&app, c, &Key::Id(id.clone()))).unwrap().is_some();
    assert!(usable());
    add(&app, json!({"token": OTHER})).await;
    assert!(!usable());
}

#[tokio::test]
async fn a_rejected_config_token_is_replaced_by_a_claim() {
    let provider = Provider::start(vec![(401, "", "")]).await;
    let mut cfg = test_config(json!({"blocks": {"claude-routine": {
        "api_url": provider.url, "routines": {"claude": {"routine_id": "trig_1", "token_env": "MY_TOKEN"}},
    }}}));
    cfg.env.insert("MY_TOKEN".into(), TOKEN.into());
    let app = App::for_tests(cfg);
    send(&app, "codex", json!({"to": "claude", "task": "go"})).await.unwrap();
    assert!(claims::has_open_link(&app, "MY_TOKEN").unwrap());
    let text = notice(&app).unwrap();
    let path = text[text.find("/claim/").unwrap()..].to_string();
    let key = [("authorization", "Bearer owner-key-0123456789-0123456789"), ("accept", "application/json")];
    assert_eq!(web(&app, "POST", &path, &key, "token=wrong").await.0, 400);
    assert_eq!(web(&app, "POST", &path, &key, &format!("token={OTHER}")).await.0, 200);
    assert_eq!((notice(&app), status_of(&app).await), (None, "untested".into()));
}

// ---- Registration ----

async fn register(app: &SharedApp, args: Value) -> Result<Value> {
    let mut all = json!({"fire_url": "https://api.example/trig_R1/fire", "claude_project": "My App"});
    all.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
    call(app, &agent("claude"), "routine_register", all).await
}

#[tokio::test]
async fn an_unclear_project_gives_candidates() {
    let app = app();
    project(&app, "my-app", "Shop", Value::Null);
    project(&app, "billing", "Billing", Value::Null);
    projects::create(&app, &owner(), "hidden", "My App", "", Value::Null, true).unwrap();
    let out = register(&app, json!({})).await.unwrap();
    assert_eq!(out["pending"], false);
    assert_eq!(out["candidates"], json!([{"slug": "my-app", "name": "Shop", "links": {}, "score": 1.0}]));
    assert!(out["reason"].is_string() && out["rule"].is_string());
    assert!(out["routine_prompt"].as_str().unwrap().contains("Your crabwire project is <project>."));

    let similar = register(&app, json!({"project": "myapp-2"})).await.unwrap();
    assert_eq!((&similar["pending"], &similar["candidates"][0]["slug"]), (&json!(false), &json!("my-app")));
    let new = register(&app, json!({"project": "myapp-2", "create_new": true})).await.unwrap();
    assert_eq!((&new["creates_project"], &new["name"]), (&json!(true), &json!("claude-myapp-2")));
    let waiting = register(&app, json!({"claude_project": "myapp 2 docs"})).await.unwrap();
    let pending = waiting["candidates"].as_array().unwrap().iter().find(|c| c["slug"] == "myapp-2").unwrap();
    assert_eq!((&pending["pending"], &pending["score"]), (&json!(true), &json!(0.9)));
    let joined = register(&app, json!({"project": "myapp-2", "claude_project": "Docs"})).await.unwrap();
    assert_eq!((&joined["creates_project"], &joined["name"]), (&json!(true), &json!("claude-myapp-2-docs")));

    for bad in ["general", "Bad Slug", "hidden", &"x".repeat(49)] {
        assert!(register(&app, json!({"project": bad, "create_new": true})).await.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_linked_title_finds_its_project() {
    let app = app();
    project(&app, "web", "Web", json!({"claude_project": "my app"}));
    let out = register(&app, json!({})).await.unwrap();
    assert_eq!(out["project"], "web");
    let keys: Vec<_> = out.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "pending",
            "link",
            "expires_in_s",
            "name",
            "routine_id",
            "project",
            "creates_project",
            "claude_project",
            "primary",
            "next",
            "routine_prompt",
            "rule"
        ]
    );
    assert!(out["link"].as_str().unwrap().starts_with("https://crabwire.example.com/routines/claim/"));
    assert_eq!((&out["expires_in_s"], &out["routine_id"]), (&json!(1800), &json!("trig_R1")));
    let pending = &listed(&app).await["pending"][0];
    assert_eq!((&pending["requested_by"], &pending["project"]), (&json!("claude"), &json!("web")));
    project(&app, "two", "Two", json!({"claude_project": "My App"}));
    assert_eq!(register(&app, json!({})).await.unwrap()["pending"], false, "two projects have the title");
}

#[tokio::test]
async fn registering_again_closes_the_earlier_link() {
    let app = app();
    project(&app, "web", "Web", Value::Null);
    let first = register(&app, json!({"project": "web"})).await.unwrap();
    let second = register(&app, json!({"project": "web", "claude_project": "my-app"})).await.unwrap();
    assert_eq!((&second["superseded"], &second["name"]), (&json!(["claude-web"]), &json!("claude-web")));
    let code = |v: &Value| Key::Code(v["link"].as_str().unwrap().rsplit('/').next().unwrap().into());
    let usable = |v: &Value| app.store.with(|c| store::usable(&app, c, &code(v))).unwrap().is_some();
    assert!(!usable(&first) && usable(&second));

    // Somebody else's registration stays, and its name is taken.
    app.store.with(|c| Ok(c.execute("UPDATE claude_registrations SET requested_by='codex'", [])?)).unwrap();
    let third = register(&app, json!({"project": "web"})).await.unwrap();
    assert_eq!((third.get("superseded"), &third["name"]), (None, &json!("claude-web-my-app")));
    assert!(register(&app, json!({"project": "web", "claude_project": "X", "name": "claude-web"})).await.is_err());
}

#[tokio::test]
async fn ten_registrations_can_wait() {
    let app = app();
    project(&app, "web", "Web", Value::Null);
    for n in 0..10 {
        register(&app, json!({"project": "web", "claude_project": format!("Title {n}")})).await.unwrap();
    }
    let e = register(&app, json!({"project": "web", "claude_project": "One more"})).await.unwrap_err();
    assert_eq!(e.status, 429);
    register(&app, json!({"project": "web", "claude_project": "Title 3"})).await.unwrap();
}

// ---- Pages ----

async fn web(
    app: &SharedApp,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(path).header("host", "crabwire.example.com");
    req = req.header("content-type", "application/x-www-form-urlencoded");
    if method == "POST" && !headers.iter().any(|(k, _)| *k == "authorization") {
        req = req.header("origin", "https://crabwire.example.com");
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let response =
        crate::http::router(app.clone()).oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status.as_u16(), parts.headers, String::from_utf8(bytes.to_vec()).unwrap())
}

fn path_of(out: &Value) -> String {
    out["link"].as_str().unwrap().strip_prefix("https://crabwire.example.com").unwrap().into()
}

#[tokio::test]
async fn the_owner_completes_a_registration() {
    let app = app();
    let args = json!({"project": "new-app", "project_name": "New <App>", "description": "Text", "primary": true});
    let path = path_of(&register(&app, args).await.unwrap());
    let signed_out = web(&app, "GET", &path, &[], "").await;
    assert_eq!(signed_out.0, 303);
    assert!(signed_out.1["location"].to_str().unwrap().starts_with("/login?next="));
    assert_eq!(web(&app, "POST", &path, &[], &format!("token={TOKEN}")).await.0, 303);

    let (cookie, csrf) = sign_in(&app).await;
    let cookie = [("cookie", cookie.as_str())];
    let page = web(&app, "GET", &path, &cookie, "").await;
    assert_eq!(page.0, 200);
    assert!(page.2.contains(&csrf) && page.2.contains("new-app (new)") && page.2.contains("trig_R1"));
    assert_eq!(web(&app, "POST", &path, &cookie, &format!("token={TOKEN}")).await.0, 403);
    let wrong = web(&app, "POST", &path, &cookie, &format!("csrf={csrf}&token=nope")).await;
    assert_eq!((wrong.0, wrong.2.contains("role=\"alert\"")), (400, true));
    assert!(projects::get(&app, "new-app").unwrap().is_none(), "nothing happened yet");

    let done = web(&app, "POST", &path, &cookie, &format!("csrf={csrf}&token=+{TOKEN}+")).await;
    assert_eq!((done.0, done.2.contains("sk-ant-oat01")), (200, false));
    let made = projects::get(&app, "new-app").unwrap().unwrap();
    assert_eq!((&made["name"], &made["links"]["claude_project"]), (&json!("New <App>"), &json!("My App")));
    let list = listed(&app).await;
    assert_eq!(
        (&list["routines"][0]["name"], &list["routines"][0]["status"]),
        (&json!("claude-new-app"), &json!("untested"))
    );
    assert_eq!((&list["routines"][0]["claude_project"], &list["pending"]), (&json!("My App"), &json!([])));
    for method in ["GET", "POST"] {
        assert_eq!(web(&app, method, &path, &cookie, &format!("csrf={csrf}&token={OTHER}")).await.0, 410);
    }
    let actions =
        audit::list(&app, &audit::Filter { action: Some("routine_claim".into()), ..Default::default() }).unwrap();
    let outcomes: Vec<_> = actions.iter().map(|a| a["outcome"].as_str().unwrap()).collect();
    assert_eq!(outcomes, ["ok", "refused"]);
}

#[tokio::test]
async fn the_console_opens_registrations_by_id() {
    let app = app();
    project(&app, "web", "Web", Value::Null);
    register(&app, json!({"project": "web"})).await.unwrap();
    let row = console_pending(&app).unwrap().remove(0);
    let path = row["claim_url"].as_str().unwrap();
    assert_eq!((&row["name"], &row["new_project"], path.len()), (&json!("claude-web"), &json!(false), 22 + 32));
    let (cookie, csrf) = sign_in(&app).await;
    let cookie = [("cookie", cookie.as_str())];
    assert_eq!(web(&app, "GET", path, &cookie, "").await.0, 200);
    assert_eq!(web(&app, "GET", "/routines/claim/owner/XYZ", &cookie, "").await.0, 404);
    assert_eq!(web(&app, "GET", &format!("/routines/claim/owner/{}", "0".repeat(32)), &cookie, "").await.0, 410);
    assert_eq!(web(&app, "POST", path, &cookie, &format!("csrf={csrf}&token={TOKEN}")).await.0, 200);
    assert_eq!(projects::get(&app, "web").unwrap().unwrap()["links"]["claude_project"], "My App");
}

#[tokio::test]
async fn a_script_uses_the_owner_key() {
    let app = app();
    project(&app, "web", "Web", Value::Null);
    let path = path_of(&register(&app, json!({"project": "web"})).await.unwrap());
    let post = |key: &'static str, body: String| {
        let (app, path) = (app.clone(), path.clone());
        async move {
            let (status, _, text) =
                web(&app, "POST", &path, &[("authorization", key), ("accept", "application/json")], &body).await;
            (status, serde_json::from_str::<Value>(&text).unwrap())
        }
    };
    let (owner, claude) = ("Bearer owner-key-0123456789-0123456789", "Bearer claude-key-0123456789-0123456789");
    let refused = post(claude, format!("token={TOKEN}")).await;
    assert_eq!((refused.0, &refused.1["error"]), (403, &json!("claim_owner_key")));
    for _ in 1..20 {
        assert_eq!(post(claude, String::new()).await.0, 403);
    }
    assert_eq!(post(claude, String::new()).await.0, 429);
    let wrong = post(owner, "token=x".into()).await;
    assert_eq!((wrong.0, &wrong.1["error"]), (400, &json!("claim_input")));
    assert_eq!(post(owner, format!("token={TOKEN}")).await, (200, json!({"ok": true, "message": "Routine saved."})));
    let again = post(owner, format!("token={TOKEN}")).await;
    assert_eq!((again.0, &again.1["error"]), (410, &json!("claim_unavailable")));
}

#[tokio::test]
async fn a_name_taken_meanwhile_leaves_the_link_usable() {
    let app = app();
    project(&app, "web", "Web", Value::Null);
    let path = path_of(&register(&app, json!({"project": "web"})).await.unwrap());
    add(&app, json!({"name": "claude-web", "fire_url": "trig_X"})).await;
    let key = [("authorization", "Bearer owner-key-0123456789-0123456789"), ("accept", "application/json")];
    assert_eq!(web(&app, "POST", &path, &key, &format!("token={TOKEN}")).await.0, 409);
    call(&app, &owner(), "routine_remove", json!({"name": "claude-web"})).await.unwrap();
    assert_eq!(web(&app, "POST", &path, &key, &format!("token={TOKEN}")).await.0, 200);
}

// ---- Console and several blocks ----

#[tokio::test]
async fn equal_names_in_two_blocks() {
    let app = App::for_tests(test_config(json!({"blocks": {
        "claude-routine": {"routines": {"same": {"routine_id": "trig_1"}}},
        "more": {"use": "claude-routine", "routines": {"same": {"routine_id": "trig_2"}, "other": {}}},
    }})));
    let who = owner();
    for e in [console_primary(&app, &who, "same", None).unwrap_err(), routines::find(&app, "same", None).unwrap_err()] {
        assert_eq!((e.status, e.code), (409, "ambiguous_agent"));
    }
    assert_eq!(console_primary(&app, &who, "same", Some("more")).unwrap()["primary"], true);
    assert_eq!(routines::find(&app, "same", Some("more")).unwrap().block, "more");
    assert_eq!(routines::find(&app, "none", None).unwrap_err().code, "agent_not_found");
    let code = |r: Result<Value>| r.unwrap_err().code;
    assert_eq!(code(console_remove(&app, &who, "none", None)), "routine_not_found");
    assert_eq!(code(console_remove(&app, &who, "other", None)), "routine_not_removed");
    assert!(console_primary(&app, &agent("claude"), "other", None).is_err());
    assert_eq!(console_rows(&app).unwrap().len(), 3);
    // Only one of them serves the pages, else the router could not be built.
    assert_eq!(web(&app, "GET", "/routines/claim/x", &[], "").await.0, 303);
}

#[tokio::test]
async fn the_console_removes_stored_routines() {
    let app = app();
    add(&app, json!({})).await;
    let row = &console_rows(&app).unwrap()[0];
    assert_eq!(
        (&row["block"], &row["created_by"], &row["visibility_resource"]),
        (&json!("claude-routine"), &json!("owner"), &json!("target:claude"))
    );
    assert!(row["created_at"].is_string() && row["last_seen_at"].is_null() && row["aliases"] == json!([]));
    assert_eq!(console_remove(&app, &owner(), "claude", None).unwrap(), json!({"name": "claude", "removed": true}));
    assert!(console_rows(&app).unwrap().is_empty());
}
