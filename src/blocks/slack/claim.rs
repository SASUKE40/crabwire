//! Finishing a claim link: checks the tokens the owner entered, then makes a workspace out of them.

use super::{Slack, api::Failure};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    config,
    core::{agents, claims},
    util,
};
use serde_json::{Map, Value, json};

const APP: &str = "SLACK_APP_TOKEN";
const BOT: &str = "SLACK_BOT_TOKEN";
const USER: &str = "SLACK_USER_TOKEN";

/// What a token starts with, by the name of its field.
const PREFIXES: &[(&str, &[&str])] = &[(APP, &["xapp-"]), (BOT, &["xoxb-", "xoxe."]), (USER, &["xoxp-", "xoxe."])];

/// The account behind a bot or user token.
struct Found {
    /// As the settings have it when the workspace is connected already.
    team_id: String,
    team: String,
    user_id: String,
    is_bot: bool,
}

fn could_not_check(name: &str, failure: &Failure) -> Error {
    if failure.is_service_trouble() {
        return Error::new(503, "unavailable", "Slack could not check the tokens just now. Try again in a minute.");
    }
    let what = match name {
        APP => "app-level token. It needs the scope connections:write",
        BOT => "bot token",
        _ => "user token",
    };
    Error::invalid(format!("Slack did not accept the {what}."))
}

impl Slack {
    async fn whose(&self, app: &SharedApp, name: &str, token: &str) -> Result<Found> {
        let answer = self.api.call(app, token, "auth.test", &json!({})).await.map_err(|e| could_not_check(name, &e))?;
        let text = |key: &str| answer.body[key].as_str().unwrap_or_default().to_string();
        let known = (self.live.values().filter(|live| live.ws.is_meant_by(&answer.body)))
            .max_by_key(|live| live.ws.team_id == text("team_id"));
        let found = Found {
            team_id: known.map_or_else(|| text("team_id"), |live| live.ws.team_id.clone()),
            team: text("team"),
            user_id: text("user_id"),
            is_bot: answer.body["bot_id"].is_string(),
        };
        if found.team_id.is_empty() || found.is_bot != (name == BOT) {
            return Err(could_not_check(name, &Failure::Refused("not_allowed_token_type")));
        }
        Ok(found)
    }

    /// `__check_claim`: refuses tokens that Slack does not take, before they are saved.
    pub async fn check_claim(&self, app: &SharedApp, args: &Value) -> Result<Value> {
        let mut teams = vec![];
        for (name, value) in args["values"].as_object().into_iter().flatten() {
            let Some((name, prefixes)) = PREFIXES.iter().find(|(known, _)| known == name) else { continue };
            let token = value.as_str().unwrap_or_default().trim();
            if !prefixes.iter().any(|p| token.starts_with(p)) {
                return Err(Error::invalid(format!("{name} starts with {}.", prefixes.join(" or "))));
            }
            if *name == APP {
                let opened = self.api.call(app, token, "apps.connections.open", &json!({})).await;
                opened.map_err(|e| could_not_check(name, &e))?;
            } else {
                teams.push((*name, self.whose(app, name, token).await?.team_id));
            }
        }
        if teams.windows(2).any(|w| w[0].1 != w[1].1) {
            return Err(Error::invalid("The bot token and the user token belong to different workspaces."));
        }
        if let [(USER, team)] = teams.as_slice()
            && !self.live.values().any(|live| live.ws.team_id == *team)
        {
            return Err(Error::invalid("The user token belongs to a workspace that is not connected."));
        }
        Ok(json!({"ok": true}))
    }

    /// `__claimed`: saves the tokens under the workspace's own names and the workspace in the settings.
    pub async fn claimed(&self, app: &SharedApp, args: &Value) -> Result<Value> {
        let names: Vec<&str> = args["names"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let token = |name: &str| claims::secret(app, name).filter(|_| names.contains(&name));
        let (app_token, bot, user) = (token(APP), token(BOT), token(USER));
        let mut found = None;
        let mut owner = None;
        if let Some(token) = &bot {
            found = Some(self.whose(app, BOT, token).await?);
        }
        if let Some(token) = &user {
            let account = self.whose(app, USER, token).await?;
            owner = Some(account.user_id.clone());
            found = found.or(Some(account));
        }
        let Some(found) = found else { return Err(Error::invalid("No Slack token was entered.")) };
        let label = self.label_for(&found);
        let part = label.to_uppercase().replace('-', "_");
        let mut workspace = json!({"team_id": found.team_id});
        for (from, kind, value) in [(APP, "APP", app_token), (BOT, "BOT", bot), (USER, "USER", user)] {
            let Some(value) = value else { continue };
            let name = format!("SLACK_{part}_{kind}_TOKEN");
            claims::store_secret(app, &name, &value)?;
            claims::delete_secret(app, from)?;
            match kind {
                "APP" => {
                    workspace["app_token_env"] = name.into();
                    workspace["intake"] = "socket".into();
                }
                _ => workspace["identities"][kind.to_lowercase()] = json!({"token_env": name}),
            }
        }
        // The account the owner connected is the owner's, so it also decides about writes.
        if let Some(user) = owner {
            workspace["approver_user_id"] = user.into();
        }
        let mut settings = json!({"workspaces": {label.as_str(): workspace}});
        if let Some(agent) = args["data"]["agent"].as_str().filter(|a| agents::valid_name(a) && *a != "owner") {
            settings["agents"] = self.grant(agent, &label, &names);
        }
        config::save_block(app, &self.cfg.name, settings)?;
        // A new token under the same settings needs a restart of the connection as well.
        app.bus.emit(Event::Reload);
        Ok(json!({"workspace": label}))
    }

    /// The connecting agent's rights on the workspace, next to those it has.
    fn grant(&self, agent: &str, label: &str, names: &[&str]) -> Value {
        let has = self.set.agents.get(agent).and_then(|g| g.workspaces.get(label)).cloned().unwrap_or_default();
        let mut identities: Vec<&str> = has.iter().map(|i| i.as_str()).collect();
        for (name, identity) in [(BOT, "bot"), (USER, "user")] {
            if names.contains(&name) && !identities.contains(&identity) {
                identities.push(identity);
            }
        }
        let workspaces: Map<String, Value> = [(label.to_string(), json!(identities))].into_iter().collect();
        let grants: Map<String, Value> = [(agent.to_string(), json!({"workspaces": workspaces}))].into_iter().collect();
        grants.into()
    }

    /// The label a team has already, else one made from its name or id that no other team uses.
    fn label_for(&self, found: &Found) -> String {
        if let Some(live) = self.live.values().find(|live| live.ws.team_id == found.team_id) {
            return live.label().into();
        }
        let by_name: String = util::slugify(&found.team).chars().take(32).collect();
        let by_name = by_name.trim_end_matches('-').to_string();
        if by_name.is_empty() || self.live.contains_key(&by_name) {
            return found.team_id.to_lowercase().chars().take(32).collect();
        }
        by_name
    }
}
