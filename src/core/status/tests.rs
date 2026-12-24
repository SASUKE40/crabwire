use super::*;
use crate::{
    app::App,
    blocks::{Level, Manifest},
    config::{BlockCfg, test_config},
};

fn app(root: Value) -> SharedApp {
    App::for_tests(test_config(root))
}

struct Fake(BlockCfg, &'static str);

impl Block for Fake {
    fn cfg(&self) -> &BlockCfg {
        &self.0
    }
    fn manifest(&self) -> Manifest {
        Manifest { kind: self.1, level: Level { out: Some("L1"), in_: None }, ..Default::default() }
    }
}

fn add(kind: &'static str, health: Value) -> Blocks {
    let mut out = Blocks::default();
    let cfg = BlockCfg { name: "main".into(), kind: "fake".into(), raw: json!({}) };
    out.add("main", &Fake(cfg, kind), health);
    out
}

#[test]
fn members_come_in_the_recorded_order() {
    let status = full(&app(json!({})), true).unwrap();
    let keys: Vec<&str> = status.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys.join(" "),
        "status problems owner_delivery stuck_handles next_steps mcp_enabled oauth blocks block_setup origins \
         destinations static_keys mirror turn_cap fire_caps version"
    );
    assert_eq!(status["static_keys"], json!(["claude", "codex", "owner"]));
    assert_eq!(status["turn_cap"], json!({"per_conversation": 200, "paused": 0}));
}

#[test]
fn others_see_less() {
    let app = app(json!({}));
    notices::raise(&app, "k", "private matter", Value::Null);
    let status = full(&app, false).unwrap();
    for key in ["owner_delivery", "stuck_handles", "address_change", "fire_caps"] {
        assert!(status.get(key).is_none(), "{key}");
    }
    assert_eq!(status["static_keys"], json!([]));
    assert_eq!(status["status"], "degraded");
    assert!(!status.to_string().contains("private matter"));
    let own = full(&app, true).unwrap();
    assert!(own["problems"].as_array().unwrap().contains(&"private matter".into()));
}

#[test]
fn block_rows() {
    let source = add("source", json!({"online": true, "configured": true, "next_step": null, "problems": [], "n": 1}));
    assert_eq!(
        serde_json::to_string(&source.rows["main"]).unwrap(),
        r#"{"n":1,"use":"fake","kind":"source","level":{"out":"L1","in":null},"online":true,"next_step":null}"#
    );
    assert!(source.destinations.is_empty() && source.problems.is_empty());

    let health =
        json!({"online": false, "configured": true, "state": "error", "next_step": "Do it.", "problems": ["bad"]});
    let both = add("both", health);
    assert_eq!(both.rows["main"].get("state"), None);
    assert_eq!(both.destinations["main"], json!({"online": false, "configured": true, "state": "error"}));
    assert_eq!((both.next_steps, both.problems), (vec!["Do it.".to_string()], vec!["main: bad".to_string()]));
    assert_eq!(both.origins.len(), 1);

    let sink = add("sink", json!({"online": false, "configured": false}));
    assert_eq!(sink.destinations["main"]["configured"], false);
    assert!(sink.origins.is_empty());
}

#[test]
fn setup_lists_missing_variables() {
    let mut cfg = test_config(json!({"blocks": {
        "slack": {"workspaces": {"w": {"identities": {"bot": {"token_env": "MY_TOKEN"}}}}}, "github": {},
    }}));
    cfg.missing_env.insert("grok-routine".into(), vec!["GROK_ROUTINE_URL".into()]);
    cfg.env.insert("GITHUB_WEBHOOK_SECRET".into(), "s".into());
    let setup = block_setup(&App::for_tests(cfg));
    let kinds: Vec<&str> = setup.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(kinds, discover::SETUP.iter().map(|(k, _)| *k).collect::<Vec<_>>());
    assert_eq!(setup["slack"], json!({"enabled": true, "missing_env": ["MY_TOKEN"]}));
    assert_eq!(setup["github"], json!({"enabled": true, "missing_env": []}));
    assert_eq!(setup["capy"], json!({"enabled": false, "missing_env": ["CAPY_API_KEY", "CAPY_API_KEY_SERVICE"]}));
    assert_eq!(setup["grok-routine"], json!({"enabled": false, "missing_env": ["GROK_ROUTINE_URL"]}));
}

#[test]
fn problems_of_the_instance() {
    let found = |cfg: config::Config| instance_problems(&App::for_tests(cfg), &Default::default()).unwrap();
    assert_eq!(found(test_config(json!({"public_url": "http://localhost:1"}))), [""; 0]);
    let mut cfg = test_config(json!({"public_url": null, "blocks": {"mcp": {"enabled": false}}}));
    cfg.env.remove("SWB_KEY_OWNER");
    cfg.problems.push("one more".into());
    assert_eq!(found(cfg).len(), 4);
    let limited = json!({"auth": {"key_tools": {"owner": ["targets"]}}});
    assert_eq!(found(test_config(limited)).len(), 1, "a limited owner key cannot sign in");
    let totals = messaging::Totals { owner_pending: 1, stuck: 2, ..Default::default() };
    let texts = instance_problems(&app(json!({})), &totals).unwrap();
    assert!(texts[0].starts_with("1 message ") && texts[1].starts_with("2 messages "));
}

#[test]
fn a_database_keeps_its_version_and_key() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(json!({}));
    opened(&app.store, &app.sealer, dir.path()).unwrap();
    assert!(seal_matches(&app).unwrap());
    let other = Sealer::from_key(&[7; 32]);
    app.store.kv_set(NS, SEAL_CHECK, &util::b64(other.seal(SEAL_CHECK, b"ok"))).unwrap();
    assert!(!seal_matches(&app).unwrap());
    app.store.kv_set(NS, "version", "999.0.0").unwrap();
    assert!(opened(&app.store, &app.sealer, dir.path()).is_err());
}

#[test]
fn the_original_database_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("swb.db"), "original").unwrap();
    std::fs::write(dir.path().join("claim-key"), "a key in another format, longer than 32 bytes").unwrap();
    App::new(test_config(json!({"data_dir": dir.path()}))).unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join("swb.db")).unwrap(), "original");
    assert!(std::fs::read_to_string(dir.path().join("claim-key")).unwrap().starts_with("a key in"));
    use std::os::unix::fs::PermissionsExt;
    for name in [config::DATABASE, "crabwire-claim-key", "files-key"] {
        let mode = std::fs::metadata(dir.path().join(name)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

#[test]
fn address_changes_are_remembered() {
    let app = app(json!({"public_url": "https://a.example.com"}));
    let go = |url: &str| {
        *app.cfg.public_url_override.write().unwrap() = Some(url.into());
        record_address(&app).unwrap()
    };
    assert!(!go("https://a.example.com"), "the first address is not a change");
    assert!(go("https://b.example.com") && !go("https://b.example.com"));
    assert_eq!(earlier_addresses(&app).unwrap(), ["https://a.example.com"]);
    let change = full(&app, true).unwrap()["address_change"].clone();
    assert_eq!(
        (&change["previous_url"], &change["current_url"]),
        (&"https://a.example.com".into(), &"https://b.example.com".into())
    );
    assert!(go("https://a.example.com"));
    assert_eq!(earlier_addresses(&app).unwrap(), ["https://b.example.com"], "the current one is not an earlier one");
    let rows = audit::list(&app, &audit::Filter { action: Some("public_url_changed".into()), ..Default::default() });
    assert_eq!(rows.unwrap().len(), 2);
}

#[tokio::test]
async fn the_tool_answers_owner_and_limited_agents() {
    let app = app(json!({}));
    let mut who = Caller::system("mcp");
    who.agent = "codex".into();
    who.owner = false;
    who.limits.targets = Some(vec!["agent:claude".into()]);
    let out = call(&app, &who, "switchboard_status", json!({})).await.unwrap().structured;
    assert_eq!(out["agents"], json!(["claude", "codex"]));
    assert_eq!(out["you"]["agent"], "codex");
    assert_eq!(out["connected"], json!([]));
    assert!(out.get("companions").is_none() && out.get("version").is_none());

    who.owner = true;
    let out = call(&app, &who, "switchboard_status", json!({})).await.unwrap().structured;
    let keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys[..3], ["you", "wait", "capy_wait"]);
    let place = |k: &str| keys.iter().position(|x| *x == k).unwrap();
    assert_eq!(place("companions"), place("static_keys") + 1);
    assert_eq!(keys[keys.len() - 2..], ["agents", "connected"]);
}
