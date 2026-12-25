//! The MCP endpoint as a block: what it offers and what the owner still has to do. The transport is in [`crate::mcp`].

use super::{Block, Level, Manifest};
use crate::{
    Result,
    app::SharedApp,
    config::{BlockCfg, address},
    core::status,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub struct McpBlock {
    cfg: BlockCfg,
}

pub fn build(_app: &SharedApp, cfg: BlockCfg) -> Result<Arc<dyn Block>> {
    Ok(Arc::new(McpBlock { cfg }))
}

#[async_trait::async_trait]
impl Block for McpBlock {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn manifest(&self) -> Manifest {
        let seconds = |default: u32| json!({"type": "number", "minimum": 0, "default": default});
        Manifest {
            id: self.cfg.kind.clone(),
            title: "MCP".into(),
            kind: "source",
            level: Level { out: None, in_: Some("mcp") },
            speaks: vec!["message", "status", "question", "result", "error"],
            config_schema: json!({"type": "object", "properties": {
                "wait": {"type": "object", "properties": {
                    "default_s": seconds(60), "max_s": seconds(200),
                    "agents": {"type": "object", "additionalProperties": {"type": "object"}},
                }},
                "legacy_aliases": {"type": "boolean", "default": true},
            }}),
            ..Default::default()
        }
    }

    fn health(&self, app: &SharedApp, owner: bool) -> Value {
        let mut out = json!({"online": true, "configured": true, "next_step": null, "problems": []});
        let mut steps = vec![];
        if !hosted_apps_reach(app) {
            steps.push("Give crabwire a public HTTPS address so that hosted apps can connect.".to_string());
        }
        match if owner { status::address_change(app) } else { Ok(None) } {
            Ok(Some(change)) => {
                let apps: Vec<&str> =
                    change["oauth_clients"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if let (Some(url), false) = (app.cfg.public_url(), apps.is_empty()) {
                    steps.push(format!("Connect these apps again with {url}/mcp: {}.", apps.join(", ")));
                }
                out["address_change"] = change;
            }
            Ok(None) => {}
            Err(e) => tracing::error!("address change: {e}"),
        }
        out["manual_steps"] = json!(steps);
        out
    }
}

/// Apps in the cloud need HTTPS and a host that is not this computer.
fn hosted_apps_reach(app: &SharedApp) -> bool {
    app.cfg.public_url().is_some_and(|url| {
        url.starts_with("https://") && address::host_of(&url).is_some_and(|host| !address::is_loopback(&host))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn asks_for_a_public_address() {
        for (url, steps) in [("https://hub.example.com", 0), ("http://localhost:8870", 1), ("https://127.0.0.1", 1)] {
            let app = App::for_tests(test_config(json!({"public_url": url})));
            let row = status::full(&app, false).unwrap()["blocks"]["mcp"].clone();
            assert_eq!(row["manual_steps"].as_array().unwrap().len(), steps, "{url}");
            let keys: Vec<_> = row.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(keys, ["manual_steps", "use", "kind", "level", "online", "next_step"]);
            assert_eq!(row["level"], json!({"out": null, "in": "mcp"}));
        }
    }

    #[test]
    fn a_new_address_is_shown_to_the_owner_only() {
        let app = App::for_tests(test_config(json!({})));
        status::record_address(&app).unwrap();
        *app.cfg.public_url_override.write().unwrap() = Some("https://new.example.com".into());
        status::record_address(&app).unwrap();
        let block = app.block("mcp").unwrap();
        let change = &block.health(&app, true)["address_change"];
        assert_eq!(change["previous_url"], "https://crabwire.example.com");
        assert_eq!(change["current_url"], "https://new.example.com");
        assert!(block.health(&app, false).get("address_change").is_none());
    }
}
