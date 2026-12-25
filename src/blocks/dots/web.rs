//! The Slack workspace the dots live in, as the Slack block's settings describe it, and the few Web API calls that
//! dots need.

use super::Settings;
use crate::{
    app::SharedApp,
    blocks::cloud::http::{Fail, SMALL, call},
    config::BlockCfg,
    core::claims,
};
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://slack.com/api";
const TIMEOUT: Duration = Duration::from_secs(15);
const PAGES: usize = 20;

/// One of the two accounts crabwire has in a workspace.
#[derive(Debug, Clone)]
pub(super) struct Identity {
    token_env: String,
    /// `free`, `approval` or `never`.
    pub policy: String,
}

#[derive(Debug, Clone)]
pub(super) struct Workspace {
    /// Name of the Slack block.
    pub block: String,
    pub label: String,
    pub bot: Option<Identity>,
    pub user: Option<Identity>,
    /// Slack account of the owner.
    pub owner: Option<String>,
    /// Slack sends events, so answers in channels arrive by themselves.
    pub has_events: bool,
    /// Settings of the whole Slack block.
    pub settings: BlockCfg,
}

impl Workspace {
    /// The configured workspace, else the first one.
    pub fn find(app: &SharedApp, s: &Settings) -> Option<Self> {
        Self::named(app, None, s.workspace.as_deref())
    }

    pub fn named(app: &SharedApp, block: Option<&str>, label: Option<&str>) -> Option<Self> {
        let mut slack = app.cfg.blocks().into_iter().filter(|b| b.kind == "slack");
        slack.find_map(|cfg| {
            let all = cfg.get("workspaces")?.as_object()?;
            let (label, row) = match label {
                Some(label) => all.get_key_value(label)?,
                None => all.iter().next()?,
            };
            (block.is_none_or(|b| b == cfg.name)).then(|| Self::read(label, row, &cfg))
        })
    }

    fn read(label: &str, row: &Value, cfg: &BlockCfg) -> Self {
        let identity = |id: &str, usual: &str| {
            let raw = &row["identities"][id];
            let policy = raw["write"].as_str().unwrap_or(usual).to_string();
            Some(Identity { token_env: raw["token_env"].as_str()?.into(), policy })
        };
        let approver = row["approver_user_id"].as_str().or_else(|| cfg.str("approvals.approver_user_id"));
        let intake = row["intake"].as_str();
        Self {
            block: cfg.name.clone(),
            label: label.into(),
            bot: identity("bot", "free").filter(|_| row["user_only"] != true),
            user: identity("user", "approval"),
            owner: row["owner_user_ids"][0].as_str().or(approver).map(Into::into),
            has_events: intake.map_or(row["app_token_env"].is_string(), |i| i == "socket"),
            settings: cfg.clone(),
        }
    }

    pub fn as_bot(&self, app: &SharedApp, cfg: &BlockCfg) -> Option<Web> {
        Web::new(app, cfg, self.bot.as_ref()?)
    }
    pub fn as_owner(&self, app: &SharedApp, cfg: &BlockCfg) -> Option<Web> {
        Web::new(app, cfg, self.user.as_ref()?)
    }
}

/// Our own code for a relay channel that is neither there nor may be made.
pub(super) const NO_CHANNEL: &str = "no_relay_channel";

#[derive(Debug)]
pub(super) enum Trouble {
    /// Slack's own error code.
    Slack(String),
    Http(Fail),
}

impl Trouble {
    /// Slack certainly did not do what it was asked.
    pub fn is_refusal(&self) -> bool {
        match self {
            Self::Slack(code) => !matches!(code.as_str(), "fatal_error" | "internal_error" | "request_timeout"),
            Self::Http(Fail::Connect) => true,
            Self::Http(Fail::Status { status, .. }) => *status < 500 && *status != 408,
            Self::Http(_) => false,
        }
    }
    pub fn pause(&self) -> Option<f64> {
        match self {
            Self::Http(Fail::Status { status: 429, retry_after, .. }) => Some(retry_after.unwrap_or(30.0)),
            _ => None,
        }
    }
    pub fn message(&self) -> String {
        match self {
            Self::Slack(code) if code == NO_CHANNEL => {
                "there is no private channel of the owner for dots; make one, or set `channel` to its id".into()
            }
            Self::Slack(code) => format!("Slack refused: {code}."),
            Self::Http(e) => e.message("Slack"),
        }
    }
}

/// The Web API with one token.
pub(super) struct Web {
    app: SharedApp,
    base: String,
    token: String,
}

impl Web {
    fn new(app: &SharedApp, cfg: &BlockCfg, id: &Identity) -> Option<Self> {
        let token = claims::secret(app, &id.token_env)?.trim().to_string();
        let base = cfg.str("api_url").unwrap_or(BASE).trim_end_matches('/').to_string();
        (!token.is_empty()).then(|| Self { app: app.clone(), base, token })
    }

    pub async fn call(&self, method: &str, args: &[(&str, &str)]) -> Result<Value, Trouble> {
        let request = self.app.net.api.post(format!("{}/{method}", self.base)).timeout(TIMEOUT);
        let answer = call(request.bearer_auth(&self.token).form(args), &self.token, 8 * SMALL).await;
        let answer = answer.map_err(Trouble::Http)?;
        if answer["ok"] == true {
            return Ok(answer);
        }
        let code: String = answer["error"].as_str().unwrap_or("no_reason_given").chars().take(60).collect();
        let is_code = code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        Err(Trouble::Slack(if is_code { code } else { "unknown_error".into() }))
    }

    /// The rows below `key` of every page.
    pub async fn list(&self, method: &str, key: &str, args: &[(&str, &str)]) -> Result<Vec<Value>, Trouble> {
        let (mut rows, mut cursor) = (vec![], String::new());
        for _ in 0..PAGES {
            let mut args = args.to_vec();
            args.push(("limit", "200"));
            if !cursor.is_empty() {
                args.push(("cursor", &cursor));
            }
            let mut page = self.call(method, &args).await?;
            if let Value::Array(more) = page[key].take() {
                rows.extend(more);
            }
            let next = page["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if next.is_empty() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(rows)
    }
}
