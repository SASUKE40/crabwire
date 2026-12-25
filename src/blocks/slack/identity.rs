//! The name and picture the bot posts under, as saved in the console for the whole block or for one workspace.

use super::{
    Slack,
    config::Identity,
    pictures,
    workspace::{Account, Live},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::audit,
    http::{guard, login::Owner},
    types::Caller,
    util,
};
use axum::{
    Extension,
    body::Bytes,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

const STORED: &str = "slack_identity";

/// One to 80 printable characters.
pub fn is_name(name: &str) -> bool {
    let length = name.chars().count();
    (1..=80).contains(&length) && !name.trim().is_empty() && !name.chars().any(char::is_control)
}

/// A saved identity. The one for the whole block has the empty label.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub name: Option<String>,
    /// File name below `/avatars/`.
    pub icon: Option<String>,
    pub post_every_agent: bool,
}

impl Saved {
    pub fn load(app: &SharedApp, block: &str, label: &str) -> Result<Self> {
        let saved = app.store.kv_get(STORED, &format!("{block}/{label}"))?;
        Ok(saved.map(|text| serde_json::from_str(&text)).transpose()?.unwrap_or_default())
    }

    fn save(&self, app: &SharedApp, block: &str, label: &str) -> Result<()> {
        let key = format!("{block}/{label}");
        if *self == Self::default() {
            return app.store.kv_delete(STORED, &key).map(drop);
        }
        app.store.kv_set(STORED, &key, &serde_json::to_string(self)?)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Change {
    space: Option<String>,
    name: Option<String>,
    /// Picture in base64.
    icon: Option<String>,
    reset: bool,
    post_every_agent: Option<bool>,
}

fn invalid(why: &str) -> Error {
    Error::new(400, "invalid_identity", why)
}

impl Slack {
    fn bots(&self) -> impl Iterator<Item = &Arc<Live>> {
        self.live.values().filter(|live| live.ws.has_bot())
    }

    /// Body of `GET /api/bot-identities/<block>`.
    pub fn identities(&self, app: &SharedApp) -> Result<Value> {
        let first = self.bots().next();
        let unavailable = || Error::new(404, "identity_unavailable", "No Slack workspace with a bot is connected.");
        let main = self.identity(app, first.ok_or_else(unavailable)?, false)?;
        let space = |live: &Arc<Live>| -> Result<Value> {
            let name = live.team_name().unwrap_or_else(|| live.label().into());
            Ok(json!({"id": live.label(), "name": name, "identity": self.identity(app, live, true)?}))
        };
        let spaces: Vec<Value> = self.bots().map(space).collect::<Result<_>>()?;
        Ok(json!({"block": self.cfg.name, "platform": "slack", "identity": main, "spaces": spaces}))
    }

    /// What a post without a persona shows, and what can be changed about it.
    fn identity(&self, app: &SharedApp, live: &Live, of_space: bool) -> Result<Value> {
        let everywhere = Saved::load(app, &self.cfg.name, "")?;
        let here = if of_space { Saved::load(app, &self.cfg.name, live.label())? } else { everywhere.clone() };
        let bot = live.account(Identity::Bot);
        let default = live.ws.default_identity.as_ref().filter(|_| of_space);
        let own = |f: fn(&Account) -> Option<String>| bot.as_ref().and_then(f);
        let name =
            here.name.clone().or(everywhere.name).or_else(|| default?.name.clone()).or_else(|| own(|b| b.name.clone()));
        let icon = here.icon.clone().or(everywhere.icon).and_then(|file| self.pictures.path(&app.cfg, &file));
        let icon = icon.or_else(|| default?.icon_url.clone()).or_else(|| own(|b| b.picture.clone()));
        let can_edit = if of_space { can_edit(live) } else { self.bots().any(|live| can_edit(live)) };
        let page = live.app_id().map_or_else(String::new, |id| format!("/{id}/oauth"));
        let mut out = json!({
            "name": name, "icon_url": icon, "can_edit": can_edit,
            "can_edit_icon": can_edit && self.set.public_base.is_some(),
            "permissions_url": (!can_edit).then(|| format!("https://api.slack.com/apps{page}")),
            "overridden": here != Saved::default(),
        });
        if of_space {
            out["post_every_agent"] = here.post_every_agent.into();
        }
        Ok(out)
    }

    /// Body of `POST /api/bot-identities/<block>`.
    pub async fn change_identity(&self, app: &SharedApp, who: &Caller, change: Change) -> Result<Value> {
        let changes = change.name.is_some() || change.icon.is_some() || change.post_every_agent.is_some();
        if change.reset == changes {
            return Err(invalid("Send either reset or at least one change."));
        }
        if self.bots().next().is_none() {
            return self.identities(app);
        }
        let label = change.space.as_deref().unwrap_or_default();
        let live = self.live.get(label).filter(|live| live.ws.has_bot());
        if live.is_none() && change.space.is_some() {
            return Err(invalid("There is no such workspace with a bot."));
        }
        if live.is_none() && change.post_every_agent.is_some() {
            return Err(invalid("post_every_agent needs a workspace in space."));
        }
        let allowed = live.map_or_else(|| self.bots().any(|live| can_edit(live)), |live| can_edit(live));
        if changes && !allowed {
            let text = "The Slack app lacks the scope chat:write.customize. Add it and install the app again.";
            return Err(Error::new(403, "missing_permission", text));
        }
        let mut saved = if change.reset { Saved::default() } else { Saved::load(app, &self.cfg.name, label)? };
        if let Some(name) = change.name {
            if !is_name(&name) {
                return Err(invalid("A name has 1 to 80 printable characters."));
            }
            saved.name = Some(name);
        }
        if let Some(icon) = change.icon {
            saved.icon = Some(self.save_icon(app, icon).await?);
        }
        saved.post_every_agent = change.post_every_agent.unwrap_or(saved.post_every_agent);
        let failed = |e: Error| {
            tracing::error!("bot identity: {e}");
            Error::new(502, "identity_not_saved", "The identity could not be saved. Try again.")
        };
        saved.save(app, &self.cfg.name, label).map_err(failed)?;
        let action = if change.reset { "bot_identity.reset" } else { "bot_identity.set" };
        audit::record(app, audit::Entry::by(who, &self.cfg.name, action).target(label));
        self.identities(app)
    }

    async fn save_icon(&self, app: &SharedApp, icon: String) -> Result<String> {
        if self.set.public_base.is_none() {
            let text = "Slack fetches pictures from this server, so public_base_url must be set first.";
            return Err(Error::new(400, "invalid_icon", text));
        }
        let app = app.clone();
        let save = move || {
            let bytes = util::b64_decode(&icon);
            let bytes = bytes.ok_or_else(|| Error::new(400, "invalid_icon", "Send the picture in base64."))?;
            let (name, png) = pictures::icon(&bytes)?;
            pictures::save_icon(&app.cfg, &name, &png).map_err(|e| {
                tracing::error!("bot icon: {e}");
                Error::new(502, "identity_not_saved", "The picture could not be saved. Try again.")
            })?;
            Ok(name)
        };
        tokio::task::spawn_blocking(save).await.map_err(|_| Error::internal("picture conversion stopped"))?
    }
}

fn can_edit(live: &Live) -> bool {
    live.account(Identity::Bot).is_some_and(|bot| bot.customize)
}

fn answer(result: Result<Value>) -> Response {
    match result {
        Ok(body) => guard::reply(200, body),
        // Internal detail stays in the log.
        Err(e) if e.status == 500 => e.into_response(),
        Err(e) => guard::reply(e.status, json!({"error": e.code, "detail": e.message})),
    }
}

pub async fn show(State(app): State<SharedApp>, _owner: Owner, Extension(slack): Extension<Arc<Slack>>) -> Response {
    answer(slack.identities(&app))
}

pub async fn change(
    State(app): State<SharedApp>,
    owner: Owner,
    Extension(slack): Extension<Arc<Slack>>,
    body: Bytes,
) -> Response {
    match serde_json::from_slice::<Change>(&body) {
        Ok(change) => answer(slack.change_identity(&app, &owner.caller(), change).await),
        Err(_) => answer(Err(invalid("Send a JSON object with name, icon, post_every_agent or reset."))),
    }
}
