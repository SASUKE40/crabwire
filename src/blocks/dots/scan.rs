//! Finding dots among the bots of a Slack workspace, and the private channel where crabwire writes to them.

use super::{
    Dots, Settings, changed,
    web::{NO_CHANNEL, Trouble, Web, Workspace},
};
use crate::{Result, app::SharedApp, bus::Event, config::BlockCfg, util};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::broadcast::error::RecvError;

const SAVED: &str = "dots_seen";
/// The Slack block reports new and changed accounts of a workspace under this topic.
pub(super) const TOPIC: &str = "slack_users";
/// Several accounts often change together.
const SETTLE: Duration = Duration::from_secs(2);

/// A bot that is a dot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Found {
    pub user: String,
    pub bot: Option<String>,
    pub name: String,
    pub icon: Option<String>,
}

/// What the last look at the workspace showed. Kept, so dots are there right after a restart.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Scan {
    pub workspace: String,
    /// Address of the workspace, with a slash at the end.
    pub url: String,
    pub bot: String,
    /// The owner's name and picture.
    pub owner: Option<(String, Option<String>)>,
    /// The relay channel.
    pub channel: Option<String>,
    /// Accounts that are not in the relay channel.
    pub missing: Vec<String>,
    pub found: Vec<Found>,
    pub problem: Option<String>,
}

impl Scan {
    pub fn saved(app: &SharedApp, cfg: &BlockCfg) -> Result<Self> {
        let text = app.store.kv_get(SAVED, &cfg.name)?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    /// The one line that brings everybody into the relay channel. crabwire invites nobody by itself.
    pub fn invite(&self) -> Option<String> {
        let who: Vec<String> = self.missing.iter().map(|id| format!("<@{id}>")).collect();
        (!who.is_empty()).then(|| format!("/invite {}", who.join(" ")))
    }

    pub fn permalink(&self, channel: &str, ts: &str) -> Option<String> {
        let digits: String = ts.chars().filter(char::is_ascii_digit).collect();
        self.url
            .starts_with("https://")
            .then(|| format!("{}/archives/{channel}/p{digits}", self.url.trim_end_matches('/')))
    }
}

/// Looks at start, when accounts change, and from time to time.
pub(super) async fn run(block: Arc<Dots>, app: SharedApp) {
    let mut events = app.bus.subscribe();
    let mut warned = false;
    loop {
        match Workspace::find(&app, &block.settings) {
            Some(ws) => {
                if let Err(e) = block.scan(&app, &ws).await {
                    tracing::warn!("looking for dots: {e}");
                }
            }
            None if !warned => {
                warned = true;
                let known = "blocks.dots delivers in Slack, but there is no such Slack workspace";
                tracing::warn!("{known}; set blocks.dots.delivery to mailbox to go without Slack");
                block.keep(&app, Scan { problem: Some("no Slack workspace is set up".into()), ..Scan::default() });
            }
            None => {}
        }
        let next = tokio::time::sleep(block.settings.rescan);
        tokio::pin!(next);
        loop {
            tokio::select! {
                () = &mut next => break,
                event = events.recv() => match event {
                    Ok(Event::Changed { topic: TOPIC }) => {
                        tokio::time::sleep(SETTLE).await;
                        events = events.resubscribe();
                        break;
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
        }
    }
}

impl Dots {
    fn keep(&self, app: &SharedApp, scan: Scan) {
        let before = self.seen();
        if *before == scan {
            return;
        }
        let saved = serde_json::to_string(&scan).map_err(Into::into);
        if let Err(e) = saved.and_then(|text| app.store.kv_set(SAVED, &self.cfg.name, &text)) {
            tracing::warn!("list of dots not saved: {e}");
        }
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(scan);
        changed(app);
    }

    /// Reads the workspace. What cannot be read now keeps its last state.
    pub(super) async fn scan(&self, app: &SharedApp, ws: &Workspace) -> Result<()> {
        let old = self.seen();
        let mut new = if old.workspace == ws.label { (*old).clone() } else { Scan::default() };
        new.workspace = ws.label.clone();
        new.problem = match ws.as_bot(app, &self.cfg) {
            None => Some(format!("the bot of Slack workspace {} has no token", ws.label)),
            Some(bot) => self.look(app, ws, &bot, &mut new).await.err().map(|e| e.message()),
        };
        self.keep(app, new);
        Ok(())
    }

    async fn look(&self, app: &SharedApp, ws: &Workspace, bot: &Web, new: &mut Scan) -> Result<(), Trouble> {
        let me = bot.call("auth.test", &[]).await?;
        new.bot = me["user_id"].as_str().unwrap_or_default().into();
        new.url = me["url"].as_str().unwrap_or_default().into();
        let users = bot.list("users.list", "members", &[]).await?;
        let mut found: Vec<Found> =
            users.iter().filter(|u| is_dot(u, &self.settings, &new.bot)).filter_map(read).collect();
        found.sort_by(|a, b| a.user.cmp(&b.user));
        new.found = found;
        let owner = users.iter().find(|u| ws.owner.as_deref().is_some_and(|id| u["id"] == id));
        new.owner = owner.and_then(read).map(|o| (o.name, o.icon));
        let channel = self.relay_channel(ws, bot, ws.as_owner(app, &self.cfg).as_ref(), new.channel.as_deref()).await?;
        let members = bot.list("conversations.members", "members", &[("channel", &channel)]).await;
        new.missing = match members {
            Ok(members) => {
                let is_there = |id: &String| members.iter().any(|m| m == id.as_str());
                new.wanted().filter(|id| !is_there(id)).cloned().collect()
            }
            // Slack hides a private channel from a bot that is not in it.
            Err(Trouble::Slack(code)) if matches!(code.as_str(), "channel_not_found" | "not_in_channel") => {
                new.wanted().cloned().collect()
            }
            Err(e) => return Err(e),
        };
        new.channel = Some(channel);
        Ok(())
    }

    /// The configured id, else the owner's private channel of that name, else a new one of the owner's.
    async fn relay_channel(
        &self,
        ws: &Workspace,
        bot: &Web,
        owner: Option<&Web>,
        known: Option<&str>,
    ) -> Result<String, Trouble> {
        let want = &self.settings.channel;
        if is_channel_id(want) {
            return Ok(want.clone());
        }
        let name = want.trim_start_matches('#').to_lowercase();
        let missing = || Trouble::Slack(NO_CHANNEL.into());
        let owner_id = ws.owner.as_deref().ok_or_else(missing)?;
        // Somebody else's channel of the same name could have anybody in it.
        let args = [("types", "private_channel"), ("exclude_archived", "true")];
        let all = owner.unwrap_or(bot).list("conversations.list", "channels", &args).await?;
        let fits = |c: &&Value| c["name"] == name.as_str() && c["is_private"] != false && c["creator"] == owner_id;
        let same = all.iter().filter(fits).filter_map(|c| c["id"].as_str());
        let mut same: Vec<&str> = same.collect();
        same.sort_by_key(|id| Some(*id) != known);
        if let Some(id) = same.first() {
            return Ok(id.to_string());
        }
        let Some(owner) = owner.filter(|_| self.settings.create) else { return Err(missing()) };
        let made = owner.call("conversations.create", &[("name", &name), ("is_private", "true")]).await?;
        made["channel"]["id"].as_str().map(Into::into).ok_or_else(missing)
    }
}

impl Scan {
    /// Who has to be in the relay channel.
    fn wanted(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.bot).chain(self.found.iter().map(|f| &f.user)).filter(|id| !id.is_empty())
    }
}

/// `[CG][A-Z0-9]{6,}`
fn is_channel_id(text: &str) -> bool {
    text.len() >= 7
        && matches!(text.as_bytes()[0], b'C' | b'G')
        && text.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn names(user: &Value) -> impl Iterator<Item = &str> {
    let p = &user["profile"];
    [&p["display_name"], &p["real_name"], &user["real_name"], &user["name"]]
        .into_iter()
        .filter_map(|n| n.as_str().map(str::trim).filter(|n| !n.is_empty()))
}

/// Only bots count: a person can be called Dot.
fn is_dot(user: &Value, s: &Settings, own: &str) -> bool {
    let id = user["id"].as_str().unwrap_or_default();
    if user["is_bot"] != true || user["deleted"] == true || id.is_empty() || id == own || id == "USLACKBOT" {
        return false;
    }
    let app = user["profile"]["api_app_id"].as_str().unwrap_or_default();
    s.entries.iter().any(|e| e.user_id.as_deref() == Some(id))
        || s.app_ids.iter().any(|a| a == app)
        || names(user).map(str::to_lowercase).any(|n| s.words.iter().any(|w| n.contains(w)))
}

fn read(user: &Value) -> Option<Found> {
    let profile = &user["profile"];
    let icon = ["image_192", "image_72", "image_48"].iter().find_map(|k| profile[*k].as_str());
    Some(Found {
        user: user["id"].as_str()?.into(),
        bot: profile["bot_id"].as_str().map(Into::into),
        name: util::clip(&crate::text::field(names(user).next()?), 80),
        icon: icon.filter(|i| i.starts_with("https://")).map(Into::into),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_bots_are_dots() {
        let settings = |raw: Value| {
            let cfg = BlockCfg { name: "dots".into(), kind: "dots".into(), raw };
            Settings::read(&cfg, &[]).unwrap()
        };
        let usual = settings(json!({}));
        let dot = json!({"id": "U1", "is_bot": true, "name": "x", "profile": {"display_name": "My DOT"}});
        assert!(is_dot(&dot, &usual, "UME"));
        assert!(!is_dot(&dot, &usual, "U1"));
        for (key, value) in [("is_bot", json!(false)), ("deleted", json!(true)), ("id", json!("USLACKBOT"))] {
            let mut other = dot.clone();
            other[key] = value;
            assert!(!is_dot(&other, &usual, "UME"), "{key}");
        }
        let helper = json!({"id": "U2", "is_bot": true, "name": "helper", "profile": {"api_app_id": "A1"}});
        assert!(!is_dot(&helper, &usual, "UME"));
        assert!(is_dot(&helper, &settings(json!({"app_ids": ["A1"]})), "UME"));
        assert!(is_dot(&helper, &settings(json!({"match": "HELP"})), "UME"));
        let mut named = helper.clone();
        named["id"] = json!("U2XX");
        assert!(is_dot(&named, &settings(json!({"dots": {"h": {"user_id": "U2XX"}}})), "UME"));
    }

    #[test]
    fn links_and_invitations() {
        let scan =
            Scan { url: "https://acme.slack.com/".into(), missing: vec!["U1".into(), "U2".into()], ..Scan::default() };
        assert_eq!(scan.invite().as_deref(), Some("/invite <@U1> <@U2>"));
        let link = scan.permalink("C1", "1700000000.000200");
        assert_eq!(link.as_deref(), Some("https://acme.slack.com/archives/C1/p1700000000000200"));
        assert_eq!(Scan::default().invite(), None);
    }
}
