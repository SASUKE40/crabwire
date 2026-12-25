//! Bodies of `<block>_status` and `<block>_provision`, and the health of a connection.

use super::{Directory, ledger, notices, token};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{claims, modes},
    types::*,
    util,
};
use serde_json::{Map, Value, json};
use std::sync::Mutex;

/// Body of `<block>_status`. `own` holds what only the block knows: `connected`, `missing`, `setup`, `avatar`,
/// `refreshed_at`, `refresh_health` and platform extras. All of it is shown to the owner, `connected` and `state` to
/// everybody.
pub async fn status(app: &SharedApp, block: &str, who: &Caller, own: Value) -> Result<Value> {
    let transport = super::transport(app, block).ok_or_else(|| Error::conflict(format!("{block} is not running.")))?;
    let (cfg, platform) = (transport.cfg(), transport.platform());
    let granted = super::granted_spaces(app, cfg, who);
    let direct = platform.is_direct_only();
    let mut out = Map::new();
    out.insert("platform".into(), cfg.kind.as_str().into());
    out.insert("connected".into(), (own["connected"] == true).into());
    if who.owner {
        let dir = Directory::load(app, cfg).await?;
        let (dropped, reasons) = ledger::drops(app, block)?;
        out.insert("missing".into(), json!([]));
        out.insert("setup".into(), json!({}));
        let avatar = json!({"file": cfg.str("avatar"), "applied": false, "error": null});
        out.insert("avatar".into(), avatar);
        let space = |s: super::Space| {
            let row = json!({"owners": s.owner_ids.len(), "listen": s.listen, "default_target": s.default_target,
                             "project": s.project});
            (s.label, row)
        };
        out.insert("spaces".into(), transport.spaces().into_iter().map(space).collect::<Map<_, _>>().into());
        out.insert("targets".into(), dir.rows.len().into());
        out.insert("refreshed_at".into(), Value::Null);
        out.insert("refresh_health".into(), Health::default().json());
        out.insert("dropped".into(), dropped.into());
        out.insert("drop_reasons".into(), reasons);
        if let Value::Object(own) = own {
            out.extend(own);
        }
        if let Some(setup) = out.get_mut("setup").and_then(Value::as_object_mut) {
            setup.insert("claim_pending".into(), token::link_is_pending(app, cfg)?.into());
        }
    } else {
        let spaces = transport.spaces().into_iter().filter(|s| granted.contains(&s.label));
        let spaces: Map<_, _> = spaces.map(|s| (s.label, json!({"project": s.project}))).collect();
        out.insert("spaces".into(), spaces.into());
        if own["state"].is_string() {
            out.insert("state".into(), own["state"].clone());
        }
    }
    if !direct {
        out.insert("modes".into(), modes::block_status(app, who, block)?);
        out.insert("you".into(), json!({"agent": who.agent, "spaces": granted}));
    }
    Ok(out.into())
}

/// Body of `<block>_provision`: a one-time link where the owner enters the bot token. `missing` and `setup` are those
/// of the status.
pub fn provision(app: &SharedApp, block: &str, who: &Caller, missing: Vec<String>, mut setup: Value) -> Result<Value> {
    if !who.owner {
        return Err(Error::forbidden("provisioning is the owner's"));
    }
    if app.cfg.env("CRABWIRE_KEY_OWNER").is_none() && !token::has_access_sign_in(app) {
        return Err(Error::conflict(
            "token links need owner sign-in configured: set CRABWIRE_KEY_OWNER or Cloudflare Access sign-in",
        ));
    }
    let transport = super::transport(app, block).ok_or_else(|| Error::conflict(format!("{block} is not running.")))?;
    let (cfg, title) = (transport.cfg(), transport.platform().title);
    let field =
        claims::Field { name: token::token_env(cfg), label: format!("{title} bot token"), kind: claims::Kind::Token };
    let then = claims::Then { owner: block.into(), data: json!({"block": block, "secret": "bot_token"}) };
    let (link, expires_at) = claims::create_link(app, &format!("Connect {title}"), vec![field], then)?;
    token::note_link(app, cfg, expires_at)?;
    if let Some(setup) = setup.as_object_mut() {
        setup.insert("claim_pending".into(), true.into());
    }
    Ok(json!({
        "missing": missing, "setup": setup, "link": link, "expires_in_s": 1800, "secret": "bot_token",
        "next": format!("Ask the owner to open the link and enter the {title} bot token there. Never ask for it in a \
                         message. Then check {block}_status."),
    }))
}

const DEGRADED_AFTER_S: f64 = 120.0;

/// Health of one connection: `{last_success, error_since, degraded}`.
#[derive(Debug, Default)]
pub struct Health {
    state: Mutex<HealthState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct HealthState {
    last_success: Option<f64>,
    error_since: Option<f64>,
    noticed: bool,
}

impl Health {
    /// A call worked. `key` names the connection, e.g. `telegram:home`.
    pub fn ok(&self, app: &SharedApp, key: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let was =
            std::mem::replace(&mut *state, HealthState { last_success: Some(util::now()), ..HealthState::default() });
        drop(state);
        if was.noticed {
            notices::clear(app, &format!("chat_health:{key}"));
        }
    }

    /// A call failed. After 120 s without success the owner gets one notice; `title` is the platform's name.
    pub fn failed(&self, app: &SharedApp, key: &str, title: &str) {
        self.failed_at(app, key, title, util::now());
    }

    fn failed_at(&self, app: &SharedApp, key: &str, title: &str, now: f64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let since = *state.error_since.get_or_insert(now);
        let notice = !state.noticed && now - since >= DEGRADED_AFTER_S;
        state.noticed |= notice;
        drop(state);
        if notice {
            let text = format!("{title} has not answered for two minutes. Messages may be late.");
            notices::raise(app, &format!("chat_health:{key}"), &text, json!({"connection": key}));
        }
        notice
    }

    pub fn json(&self) -> Value {
        let state = *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let degraded = state.error_since.is_some_and(|t| util::now() - t >= DEGRADED_AFTER_S);
        json!({"last_success": state.last_success.map(util::iso), "error_since": state.error_since.map(util::iso),
               "degraded": degraded})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn degrades_once_after_two_minutes() {
        let app = App::for_tests(test_config(json!({})));
        let health = Health::default();
        let start = util::now() - 200.0;
        assert!(!health.failed_at(&app, "t", "Telegram", start));
        assert!(!health.failed_at(&app, "t", "Telegram", start + 119.0));
        assert!(health.failed_at(&app, "t", "Telegram", start + 121.0));
        assert!(!health.failed_at(&app, "t", "Telegram", start + 150.0));
        assert_eq!(health.json()["degraded"], true);
        health.ok(&app, "t");
        assert_eq!((&health.json()["degraded"], &health.json()["error_since"]), (&json!(false), &Value::Null));
    }
}
