//! What the owner sees of the connection, and what is left to do.

use super::{cache::Channel, *};
use crate::{core::modes, util};
use url::form_urlencoded;

const PORTAL: &str = "https://discord.com/developers/applications";
const NAMES: [(u64, &str); 4] =
    [(0, "GUILDS"), (9, "GUILD_MESSAGES"), (12, "DIRECT_MESSAGES"), (15, "MESSAGE_CONTENT")];

impl Discord {
    /// Link that adds the bot to a server with the permissions it needs.
    pub(super) fn invite_url(&self) -> Option<String> {
        let application = self.application_id()?;
        let optional = [(35, self.set.threads), (6, self.set.ack_reaction.is_some()), (29, self.set.personas)];
        let bits = [10, 11, 16, 26, 38].into_iter().chain(optional.iter().filter(|(_, on)| *on).map(|(bit, _)| *bit));
        let permissions = bits.fold(0u64, |sum, bit| sum | 1 << bit).to_string();
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("client_id", &application).append_pair("scope", "bot");
        query.append_pair("permissions", &permissions);
        if let (None, [guild]) = (self.set.auto_space(), self.set.guilds.keys().collect::<Vec<_>>().as_slice()) {
            query.append_pair("guild_id", guild).append_pair("disable_guild_select", "true");
        }
        Some(format!("https://discord.com/oauth2/authorize?{}", query.finish()))
    }

    /// Steps that are left, in order. Empty when the bot can work.
    pub(super) fn missing(&self, app: &SharedApp) -> Result<Vec<String>> {
        let (name, env) = (&self.cfg.name, chat::token_env(&self.cfg));
        let mut out = vec![];
        let token = chat::bot_token(app, &self.cfg).is_some();
        if !token {
            let tool = format!("{}_provision", name.replace('-', "_"));
            out.push(format!("Save the bot token: the owner opens the link that {tool} returns."));
        } else if chat::token_is_rejected(app, &self.cfg)? {
            out.push(format!("Replace the {env} credential for {name}."));
        }
        out.extend((*lock(&self.fatal)).and_then(|code| match code {
            4010 | 4011 => {
                Some("This bot is in too many servers for one connection. Use a bot of its own.".to_string())
            }
            4012 => Some("Update crabwire: Discord no longer takes this version of its gateway.".into()),
            4013 => Some("Discord refused the requested intents. Update crabwire.".into()),
            4014 => Some(format!(
                "Turn on Message Content Intent under Bot in the developer portal ({PORTAL}), then restart. Or set \
                 blocks.{name}.message_content to false."
            )),
            _ => None,
        }));
        let Some(url) = self.invite_url() else {
            out.push(format!("Let the bot connect once, or set blocks.{name}.application_id to its application ID."));
            return Ok(out);
        };
        for (guild, label) in &self.set.guilds {
            if !lock(&self.cache).guilds.contains_key(guild) {
                out.push(format!("Invite the bot to {label}: {url}"));
            }
        }
        let owners_tried = self.app_owner.borrow().tried;
        if let Some(label) = self.set.auto_space() {
            let joined = lock(&self.cache).guilds.keys().any(|g| !self.set.guilds.contains_key(g));
            match self.auto_candidates() {
                Some(found) if found.len() > 1 => {
                    let names: Vec<String> = found.iter().map(|g| format!("{} ({})", g.name, g.id)).collect();
                    let names = names.join(", ");
                    out.push(format!("Set blocks.{name}.spaces.{label}.guild_id to one of your servers: {names}."));
                }
                Some(found) if !found.is_empty() => {}
                // Servers we joined but know nothing of yet may still turn out to fit.
                None if joined => {}
                _ if joined && !owners_tried => {}
                _ => out.push(format!("Invite the bot to a server you own for space {label}: {url}")),
            }
        }
        if self.webhooks_refused.load(Relaxed) {
            out.push(format!("Re-open the invite URL to grant Manage Webhooks: {url}"));
        }
        if token && owners_tried {
            let without = self.spaces().into_iter().filter(|s| s.owner_ids.is_empty());
            out.extend(without.map(|s| {
                format!("Set blocks.{name}.spaces.{}.owner_ids to your Discord user ID: no owner is known.", s.label)
            }));
        }
        Ok(out)
    }

    pub(super) fn setup(&self, app: &SharedApp) -> Result<Value> {
        let bot = self.bot();
        let intents = self.intents();
        let mut steps = vec![format!("Create an application at {PORTAL} and open its Bot page.")];
        if self.set.message_content {
            steps.push("Turn on Message Content Intent there.".into());
        }
        steps.push("Reset the token and enter it on the page behind the link.".into());
        steps.push("Open the invite URL and add the bot to your server.".into());
        Ok(json!({
            "developer_portal_url": PORTAL, "invite_url": self.invite_url(), "application_id": self.application_id(),
            "bot_user_id": bot.as_ref().map(|b| &b.id), "bot_name": bot.as_ref().map(|b| &b.name),
            "token_source": chat::bot_token(app, &self.cfg).map(|t| t.source),
            "claim_pending": claims::has_open_link(app, &chat::token_env(&self.cfg))?,
            "intents": NAMES.iter().filter(|(bit, _)| intents >> bit & 1 == 1).map(|(_, n)| n).collect::<Vec<_>>(),
            "steps": steps,
        }))
    }

    /// The members of `<block>_status` that only this block knows.
    pub(super) fn own_status(&self, app: &SharedApp) -> Result<Value> {
        let avatar = lock(&self.avatar).clone();
        let transport = self.transport_health.json();
        let mut out = json!({
            "connected": self.ready.load(Relaxed),
            "missing": self.missing(app)?,
            "setup": self.setup(app)?,
            "avatar": {"file": self.cfg.str("avatar"), "applied": avatar.applied, "error": avatar.error},
            "refreshed_at": lock(&self.cache).updated_at.map(util::iso),
            "refresh_health": transport,
            "discovered": self.discovered(app)?,
            "transport_health": transport,
            "owner_lookup_health": self.owner_health.json(),
        });
        if self.webhooks_refused.load(Relaxed) {
            out["personas"] = "missing Manage Webhooks".into();
        }
        Ok(out)
    }

    fn discovered(&self, app: &SharedApp) -> Result<Value> {
        let guilds = self.guilds(|_, c| json!({"id": c.id, "name": c.name, "type": c.kind}));
        Ok(json!({
            "application_owner_ids": self.app_owner.borrow().id.iter().collect::<Vec<_>>(),
            "guilds": guilds, "dm_users": self.dm_users(app)?,
        }))
    }

    /// Joined servers with their space and channels. Threads are left out.
    fn guilds(&self, channel: impl Fn(Option<&Space>, &Channel) -> Value) -> Vec<Value> {
        let guilds: Vec<Guild> = lock(&self.cache).guilds.values().cloned().collect();
        let row = |g: Guild| {
            let space = self.space_of(&g.id).and_then(|label| self.space(&label));
            let channels = lock(&self.cache).channels_of(&g.id);
            json!({
                "id": g.id, "name": g.name, "owner_id": g.owner, "space": space.as_ref().map(|s| &s.label),
                "channels": channels.iter().map(|c| channel(space.as_ref(), c)).collect::<Vec<_>>(),
            })
        };
        guilds.into_iter().map(row).collect()
    }

    /// `{state, details}` for the console's connection page.
    pub(super) fn connection(&self, app: &SharedApp) -> Result<Value> {
        let state = match (self.ready.load(Relaxed), chat::bot_token(app, &self.cfg)) {
            (true, _) => "connected",
            (_, Some(_)) => "disconnected",
            _ => "not_configured",
        };
        let guilds = self.guilds(|space, c| {
            let hash = format!("#{}", c.name);
            let names = [c.id.as_str(), &hash];
            let project = space.and_then(|s| chat::mapped_project(s, &names));
            let listening = space.is_some_and(|s| {
                let mode = modes::effective(app, &self.cfg.name, &s.label, &names, project.as_deref());
                mode.is_ok_and(|m| modes::is_listen_channel(app, &self.cfg.name, &s.label, &names, &m))
            });
            json!({"id": c.id, "name": c.name, "project": project, "listening": listening})
        });
        let mut owners: Vec<String> = self.spaces().into_iter().flat_map(|s| s.owner_ids).collect();
        owners.sort();
        owners.dedup();
        let (file, avatar) = (self.cfg.str("avatar"), lock(&self.avatar).clone());
        let applied = match (file, avatar) {
            (None, _) => "not_configured",
            (_, Avatar { applied: true, .. }) => "applied",
            (_, Avatar { error: Some(_), .. }) => "failed",
            _ => "pending",
        };
        Ok(json!({"state": state, "details": {
            "bot_name": self.bot().map(|b| b.name), "invite_url": self.invite_url(), "owner_ids": owners,
            "guilds": guilds,
            "avatar": {"file": file, "state": applied, "url": format!("/api/connections/{}/avatar", self.cfg.kind)},
        }}))
    }

    pub(super) fn block_health(&self, app: &SharedApp, owner: bool) -> Value {
        let ready = self.ready.load(Relaxed);
        let configured = chat::bot_token(app, &self.cfg).is_some();
        if !owner {
            return json!({"online": ready, "configured": configured, "next_step": null, "problems": []});
        }
        let missing = self.missing(app).unwrap_or_else(|e| {
            tracing::error!(block = self.cfg.name, "status not readable: {e}");
            vec![]
        });
        let state = if ready { "connected" } else { "disconnected" };
        json!({
            "online": ready, "configured": configured, "state": state, "next_step": missing.first(),
            "problems": missing, "transport_health": self.transport_health.json(),
        })
    }
}
