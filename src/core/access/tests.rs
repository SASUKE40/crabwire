use super::*;
use crate::{app::App, config::test_config};

fn app(auth: Value) -> SharedApp {
    App::for_tests(test_config(json!({"auth": auth})))
}

fn key(name: &str) -> String {
    format!("{name}-key-0123456789-0123456789")
}

fn caller(app: &SharedApp, name: &str) -> Caller {
    authenticate(app, &key(name)).unwrap().unwrap()
}

fn code(result: Result<()>) -> &'static str {
    result.map_or_else(|e| e.code, |()| "ok")
}

#[test]
fn static_keys() {
    let app = app(json!({}));
    let owner = caller(&app, "owner");
    assert_eq!((owner.client_id.as_str(), owner.trust, owner.owner), ("key:owner", Trust::Owner, true));
    let claude = caller(&app, "claude");
    assert_eq!((claude.auth, claude.trust, claude.owner), (AuthKind::Key, Trust::OwnerAgent, true));
    assert!(authenticate(&app, "nope").unwrap().is_none());
    assert!(authenticate(&app, "").unwrap().is_none());
    assert!(authenticate(&app, "cwd_x").unwrap().is_none());
}

#[test]
fn inbox_keys_read_the_mapped_mailbox_only() {
    let app = app(json!({"inbox_keys": {"codex": "Claude_Code"}, "key_scopes": {"claude-code": ["general"]}}));
    let who = caller(&app, "codex");
    assert_eq!((who.auth, who.agent.as_str(), who.owner), (AuthKind::InboxKey, "claude-code", false));
    assert!(!who.limits.any() && !may_list(&app, &who, "inbox"));
    assert_eq!(authorize(&app, &who, "inbox", &json!({})).unwrap_err().message, "Sign in to call tools.");
    assert_eq!(inbox_agent(&app, "channel").as_deref(), Some("claude-code"));
}

#[test]
fn owner_access_precedence() {
    let on = |auth: Value, stored: Option<bool>| {
        let app = app(auth);
        if stored.is_some() {
            store_owner_access(&app, "claude", stored, "test").unwrap();
        }
        caller(&app, "claude").owner
    };
    assert!(on(json!({}), None));
    assert!(!on(json!({}), Some(false)));
    assert!(!on(json!({"agent_owner_access": false}), None));
    assert!(on(json!({"agent_owner_access": false}), Some(true)));
    assert!(on(json!({"owner_agents": "CLAUDE", "agent_owner_access": false}), Some(false)));
    assert!(!on(json!({"scoped_agents": ["claude"]}), Some(true)));
    assert!(!on(json!({"owner_agents": ["claude"], "key_tools": {"claude": ["send"]}}), None));
    assert!(!caller(&app(json!({"key_scopes": {"owner": ["general"]}})), "owner").owner);
}

#[test]
fn third_party_window_suspends_owner_access() {
    let app = app(json!({}));
    saw_third_party(&app, "claude");
    saw_third_party(&app, "owner");
    let who = caller(&app, "claude");
    assert_eq!((who.owner, who.trust), (false, Trust::Agent));
    assert_eq!(code(authorize(&app, &who, "project_create", &json!({}))), "forbidden");
    assert_eq!(code(authorize(&app, &who, "secrets_get", &json!({}))), "forbidden");
    assert_eq!(code(authorize(&app, &who, "send", &json!({}))), "ok");
    assert!(may_list(&app, &who, "project_create"));
    assert!(caller(&app, "owner").owner);
    assert!(!in_third_party_window(&app, "codex"));
    app.store.with(|c| Ok(c.execute("UPDATE third_party_seen SET at=at-901", [])?)).unwrap();
    assert!(caller(&app, "claude").owner);
}

#[test]
fn approval_link_flow() {
    let app = app(json!({"agent_owner_access": false}));
    let who = caller(&app, "claude");
    assert!(may_list(&app, &who, "project_create"));
    let e = authorize(&app, &who, "project_create", &json!({})).unwrap_err();
    assert_eq!(e.code, "owner_required");
    let token = e.message.strip_prefix("https://crabwire.example.com/grant/").unwrap();
    app.store
        .with(|c| Ok(c.execute("UPDATE owner_grants SET status='once' WHERE hash=?1", [util::sha256_hex(token)])?))
        .unwrap();
    // The approval does not help while the agent handles outside content.
    saw_third_party(&app, "claude");
    assert_eq!(code(authorize(&app, &who, "project_create", &json!({}))), "forbidden");
    app.store.with(|c| Ok(c.execute("DELETE FROM third_party_seen", [])?)).unwrap();
    assert!(admit(&app, &who, "project_create", &json!({})).unwrap().owner);
    assert_eq!(code(authorize(&app, &who, "project_create", &json!({}))), "owner_required");
}

#[test]
fn a_login_link_is_never_lent() {
    let app = app(json!({"scoped_agents": ["claude"]}));
    let who = caller(&app, "claude");
    assert!(!may_list(&app, &who, "login_link") && may_list(&app, &who, "project_create"));
    let e = authorize(&app, &who, "login_link", &json!({})).unwrap_err();
    assert!(e.code == "forbidden" && !e.message.contains("/grant/"), "{}", e.message);
    // An approval from before this rule does not count either.
    grants::request(&app, &who, "login_link").unwrap();
    app.store.with(|c| Ok(c.execute("UPDATE owner_grants SET status='once'", [])?)).unwrap();
    assert_eq!(code(authorize(&app, &who, "login_link", &json!({}))), "forbidden");
    assert!(may_list(&app, &caller(&app, "codex"), "login_link"), "an agent with owner access keeps it");
}

#[test]
fn paired_and_limited_callers_get_a_plain_refusal() {
    let app = app(json!({"key_tools": {"codex": ["send", "inbox", "login_link"]}}));
    let paired = agent_caller(&app, "helper", AuthKind::Connect, "connect:ak_1").unwrap();
    assert!(!paired.owner && !may_list(&app, &paired, "login_link") && may_list(&app, &paired, "inbox"));
    let e = authorize(&app, &paired, "login_link", &json!({})).unwrap_err();
    assert!(e.code == "forbidden" && e.message.contains("helper"));

    let limited = caller(&app, "codex");
    assert!(!limited.owner && !may_list(&app, &limited, "login_link") && !may_list(&app, &limited, "wait"));
    let e = authorize(&app, &limited, "wait", &json!({})).unwrap_err();
    assert!(e.message.contains("inbox, send") && !e.message.contains("login_link."), "{}", e.message);
    assert_eq!(code(authorize(&app, &limited, "login_link", &json!({}))), "forbidden");
}

#[test]
fn unknown_tools_and_argument_rules() {
    let app = app(json!({"key_scopes": {"codex": ["project:web"]}}));
    let owner = caller(&app, "owner");
    assert!(!may_list(&app, &owner, "nope"));
    assert_eq!(authorize(&app, &owner, "nope", &json!({})).unwrap_err().message, "Unknown tool: nope");
    let who = caller(&app, "codex");
    let check = |tool: &str, args: Value| code(authorize(&app, &who, tool, &args));
    assert_eq!(check("send", json!({"project": "project:Web"})), "ok");
    assert_eq!(check("send", json!({"project": "other"})), "forbidden");
    assert_eq!(check("send", json!({"project": "general"})), "forbidden");
    assert_eq!(check("send", json!({})), "ok");
    assert_eq!(check("routes_set", json!({"target": "x"})), "forbidden");
    assert_eq!(check("routes_set", json!({"agent": "claude"})), "forbidden");
    assert_eq!(check("routes_set", json!({"agent": "codex"})), "ok");
    assert_eq!(check("files_settings", json!({"max_files": null})), "ok");
    assert_eq!(check("files_settings", json!({"max_files": 1})), "forbidden");
    assert_eq!(check("reply", json!({"conversation": "h_1", "handle": "h_2"})), "invalid_request");
}

#[test]
fn listing_and_dispatch_agree() {
    let app = app(json!({"key_tools": {"codex": ["send", "memory_import"]}}));
    let paired = agent_caller(&app, "helper", AuthKind::Connect, "connect:ak_1").unwrap();
    for who in [caller(&app, "owner"), caller(&app, "claude"), caller(&app, "codex"), paired] {
        for tool in ["send", "inbox", "memory_import", "login_link", "routes_set", "companion_code", "nope"] {
            let args = json!({"agent": who.agent});
            assert_eq!(may_list(&app, &who, tool), authorize(&app, &who, tool, &args).is_ok(), "{} {tool}", who.agent);
        }
    }
}

#[test]
fn activity_lists_trusted_live_agents_newest_first() {
    let app = app(json!({"scoped_agents": ["codex"]}));
    for name in ["owner", "codex", "claude"] {
        note_active(&app, &caller(&app, name));
    }
    note_active(&app, &agent_caller(&app, "gone", AuthKind::Key, "key:gone").unwrap());
    let names = |s| active_agents(&app, s).into_iter().map(|c| c.agent).collect::<Vec<_>>();
    assert_eq!(names(1800.0), ["claude"]);
    app.store.with(|c| Ok(c.execute("UPDATE agent_activity SET at=at-2000", [])?)).unwrap();
    assert!(names(1800.0).is_empty());
}

#[test]
fn an_agent_that_comes_back_is_announced_once() {
    let app = app(json!({}));
    let mut news = app.bus.subscribe();
    let mut announced = || {
        note_active(&app, &caller(&app, "codex"));
        let all = std::iter::from_fn(|| news.try_recv().ok());
        all.filter(|e| matches!(e, Event::Changed { topic: "connections" })).count()
    };
    assert_eq!((announced(), announced()), (1, 0));
    app.store.with(|c| Ok(c.execute("UPDATE agent_activity SET at=at-2000", [])?)).unwrap();
    assert_eq!(announced(), 1);
}

#[test]
fn access_settings() {
    let app = app(json!({"key_tools": {"claude": ["send"]}, "owner_agents": ["codex"]}));
    let by = owner_session("session:1");
    let set = |agent: &str, patch: Value| change(&app, &by, agent, patch.as_object().unwrap());
    let err = |agent: &str, patch: Value| set(agent, patch).map_err(|e| (e.code, e.message)).unwrap_err();

    let view = set("claude", json!({"scopes": ["general", "general", "agent:codex"]})).unwrap();
    assert_eq!(view["scopes"], json!(["general", "agent:codex"]));
    assert_eq!(view["source"], json!({"scopes": "stored", "tools": "config", "targets": null}));
    assert_eq!(view["owner_access_applies"], false);
    assert_eq!(caller(&app, "claude").limits.scopes.unwrap().len(), 2);
    assert_eq!(set("claude", json!({"scopes": null})).unwrap()["scopes"], Value::Null);

    assert_eq!(err("claude", json!({"tools": null})), ("access_from_config", "tools".into()));
    assert_eq!(err("codex", json!({"scopes": ["general"], "owner_access": true})).1, "owner_access");
    assert_eq!(describe(&app, "codex").unwrap()["scopes"], Value::Null);
    assert_eq!(err("codex", json!({"targets": ["a b"]})), ("invalid_access", "targets".into()));
    assert_eq!(err("codex", json!({"scopes": ["project:none"]})).0, "invalid_access");
    for bad in [json!({}), json!({"x": 1}), json!({"scopes": []}), json!({"scopes": "x"}), json!({"tools": [1]})] {
        assert_eq!(err("codex", bad).0, "invalid_request");
    }
    assert_eq!(err("owner", json!({"scopes": null})).0, "invalid_agent");
    assert_eq!(err("mailbox", json!({"scopes": null})).0, "invalid_agent");
}
