//! Every platform this server can connect, set up or not.

use super::kit::Answer;
use crate::{app::SharedApp, config, http::login::Owner};
use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/api/platforms", get(platforms))
}

/// Block type, title, direction and the settings that connect it. Building a block that is not configured only to
/// ask for its manifest would register it, so what the page needs is written down here.
const TYPES: &[(&str, &str, &str, &[&str])] = &[
    ("mcp", "MCP", "source", &[]),
    ("webhook", "Webhooks", "both", &["max_body_kb"]),
    ("slack", "Slack", "both", &["workspaces"]),
    ("discord", "Discord", "both", &["token_env", "spaces"]),
    ("telegram", "Telegram", "both", &["token_env", "spaces"]),
    ("lark", "Lark", "both", &["domain", "spaces"]),
    ("matrix", "Matrix", "both", &["homeserver", "token_env", "spaces"]),
    ("wechat", "WeChat", "both", &["connect", "project"]),
    ("imessage", "iMessage", "both", &["connect", "handles", "companion"]),
    ("github", "GitHub", "source", &["secret_env"]),
    ("capy", "Capy", "sink", &["send_key_env", "default_route"]),
    ("amp-cloud", "Amp in the cloud", "sink", &["project"]),
    ("antigravity-cloud", "Antigravity in the cloud", "sink", &[]),
    ("conductor", "Conductor", "sink", &["agent", "model"]),
    ("cloud-session", "Cloud sessions", "sink", &["cursor"]),
    ("claude-routine", "Claude routines", "sink", &["routines"]),
    ("grok-routine", "Grok routines", "sink", &["routines"]),
    ("dots", "ChatGPT dots", "sink", &["delivery", "workspace", "channel", "dots"]),
    ("local", "Local sessions", "both", &[]),
];

fn known(kind: &str) -> (&str, &'static str, &'static [&'static str]) {
    match TYPES.iter().find(|t| t.0 == kind) {
        Some((_, title, direction, keys)) => (title, direction, keys),
        None => (kind, "both", &[]),
    }
}

async fn platforms(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    let mut rows: BTreeMap<String, Value> = BTreeMap::new();
    let configured = app.cfg.blocks();
    for cfg in &configured {
        let Some(block) = app.blocks().get(&cfg.name) else { continue };
        let (manifest, health) = (block.manifest(), block.health(&app, true));
        let online = health["online"] == true;
        let status = match () {
            () if health["configured"] == false => "unconfigured",
            () if !online => "offline",
            () if health["problems"].as_array().is_some_and(|p| !p.is_empty()) => "degraded",
            () => "online",
        };
        let row = json!({
            "name": cfg.name, "use": cfg.kind, "title": manifest.title, "kind": manifest.kind,
            "config_keys": known(&cfg.kind).2, "status": status, "online": online,
        });
        rows.insert(cfg.name.clone(), row);
    }
    for kind in config::BLOCK_KINDS.iter().filter(|kind| !configured.iter().any(|b| b.kind == **kind)) {
        let (title, direction, keys) = known(kind);
        // Another block can have the name of a type that is not in use.
        rows.entry(kind.to_string()).or_insert_with(|| {
            json!({
                "name": kind, "use": kind, "title": title, "kind": direction, "config_keys": keys,
                "status": "unconfigured", "online": false,
            })
        });
    }
    Ok(Json(json!({"platforms": rows.into_values().collect::<Vec<_>>()})))
}

#[cfg(test)]
mod tests {
    use super::{super::testing::Console, *};
    use crate::app::App;

    #[tokio::test]
    async fn every_type_is_listed_once() {
        let app = App::for_tests(config::test_config(json!({"blocks": {"hooks": {"use": "webhook"}}})));
        let (status, body) = Console::new(&app).await.get("/platforms").await;
        assert_eq!(status, 200);
        let rows = body["platforms"].as_array().unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert!(names.is_sorted());
        assert_eq!(rows.len(), config::BLOCK_KINDS.len());
        let row = |name: &str| rows.iter().find(|r| r["name"] == name).unwrap();
        assert_eq!((&row("hooks")["use"], &row("hooks")["status"]), (&json!("webhook"), &json!("online")));
        assert_eq!((&row("matrix")["status"], &row("matrix")["title"]), (&json!("unconfigured"), &json!("Matrix")));
        assert!(!names.contains(&"webhook"));
    }

    #[test]
    fn no_type_is_forgotten() {
        assert!(config::BLOCK_KINDS.iter().all(|kind| TYPES.iter().any(|t| t.0 == *kind)));
    }
}
