//! The bot's own name and picture: from the configuration, or set by the owner for all servers or for one.

use super::{outbound::Voice, *};
use crate::{core::chat::Persona, util};
use reqwest::header;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::UNIX_EPOCH};

/// Saved identities by block.
const SAVED: &str = "discord_identity";
/// SHA-256 of the configured avatar that was applied last, by `<block>:<bot id>`.
const APPLIED: &str = "discord_avatar";
const NOT_FOUND: &str = "avatar file not found";
const MAX_ICON: usize = 2 * 1024 * 1024;
const MAX_SIDE: u32 = 2048;
const MAX_NAME: usize = 32;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// Everywhere.
    bot: Look,
    /// Name the bot had before the owner changed it here.
    original_name: Option<String>,
    spaces: BTreeMap<String, Look>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Look {
    name: Option<String>,
    /// File in `<data dir>/avatars`.
    icon: Option<String>,
    /// Agents post under this identity instead of their own.
    post_every_agent: bool,
    /// Discord refused the picture for this server, so the bot's posts go through the webhook.
    webhook: bool,
}

/// Body of a change: `reset`, or at least one of the others.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Change {
    space: Option<String>,
    name: Option<String>,
    /// Base64 of a PNG.
    icon: Option<String>,
    reset: bool,
    post_every_agent: Option<bool>,
    /// Where Discord refuses a picture for one server, use it on webhook posts instead.
    fallback: bool,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(400, "invalid_identity", message)
}

/// Decodes the picture and checks that it is a PNG of a usable size.
fn read_icon(text: &str) -> Result<Vec<u8>> {
    let bad = |message: &str| Error::new(400, "invalid_icon", message);
    if text.len() > MAX_ICON.div_ceil(3) * 4 {
        return Err(bad("The picture is larger than 2 MiB."));
    }
    let png = util::b64_decode(text).ok_or_else(|| bad("The picture is not valid base64."))?;
    let side = |at: usize| png.get(at..at + 4).and_then(|b| b.try_into().ok()).map_or(0, u32::from_be_bytes);
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") || png.get(12..16) != Some(b"IHDR") {
        return Err(bad("Use a PNG picture."));
    }
    if [side(16), side(20)].iter().any(|s| !(1..=MAX_SIDE).contains(s)) {
        return Err(bad("The picture must be 1 to 2048 pixels wide and high."));
    }
    Ok(png)
}

fn data_uri(media_type: &str, bytes: &[u8]) -> String {
    format!("data:{media_type};base64,{}", util::b64(bytes))
}

/// Discord does not let this bot have a picture of its own in the server.
fn refuses_picture(refusal: &Refusal) -> bool {
    let Refusal::Status(400 | 403, body) = refusal else { return false };
    refusal.code() == 50101 || (refusal.code() == 50035 && body["errors"].get("avatar").is_some())
}

fn not_saved(refusal: Refusal) -> Error {
    match refusal.status() {
        Some(403) => Error::new(403, "missing_permission", "The bot may not change this. Open the invite link again."),
        _ => Error::new(502, "identity_not_saved", Error::from(refusal).message),
    }
}

impl Discord {
    fn saved(&self, app: &SharedApp) -> Result<Saved> {
        let saved = app.store.kv_get(SAVED, &self.cfg.name)?;
        Ok(saved.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }

    /// Name and picture for a webhook post in a space. `None` posts as the bot itself.
    pub(super) fn voice(&self, app: &SharedApp, space: &str, persona: Option<&Persona>) -> Result<Option<Voice>> {
        if !self.set.personas {
            return Ok(None);
        }
        let look = self.saved(app)?.spaces.remove(space).unwrap_or_default();
        if let Some(persona) = persona.filter(|p| !look.post_every_agent && !p.name.trim().is_empty()) {
            let avatar_url = self.persona_picture(app, persona);
            return Ok(Some(Voice { name: persona.name.clone(), avatar_url }));
        }
        Ok(look.webhook.then(|| Voice {
            name: look.name.or_else(|| Some(self.bot()?.name)).unwrap_or_default(),
            avatar_url: look.icon.and_then(|file| self.picture_url(app, &file)),
        }))
    }

    /// Public https address of a file in the avatar directory, with its age so that a new version is fetched.
    pub(super) fn picture_url(&self, app: &SharedApp, file: &str) -> Option<String> {
        let base = app.cfg.public_url().filter(|u| u.starts_with("https://"))?;
        let changed = std::fs::metadata(app.cfg.data_dir().join("avatars").join(file)).and_then(|m| m.modified());
        let version = changed.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let version = version.map(|v| format!("?v={}", v.as_nanos())).unwrap_or_default();
        Some(format!("{}/avatars/{file}{version}", base.trim_end_matches('/')))
    }

    // ---- Configured avatar ----

    pub(super) async fn apply_avatar(&self, app: &SharedApp) {
        let Some(file) = self.cfg.str("avatar") else { return };
        let Some(bot) = self.bot() else { return };
        let done = self.upload_avatar(app, file, &format!("{}:{}", self.cfg.name, bot.id)).await;
        *lock(&self.avatar) = match done {
            Ok(applied) => Avatar { applied, error: None },
            Err(e) => Avatar { applied: false, error: Some(e.message) },
        };
    }

    /// False when the owner's own choice stands.
    async fn upload_avatar(&self, app: &SharedApp, file: &str, key: &str) -> Result<bool> {
        if self.saved(app)?.bot.icon.is_some() {
            return Ok(false);
        }
        let path = app.cfg.data_dir().join("avatars").join(file);
        let bytes = tokio::fs::read(path).await.map_err(|_| Error::not_found(NOT_FOUND))?;
        let hash = util::sha256_hex(&bytes);
        if app.store.kv_get(APPLIED, key)?.as_ref() == Some(&hash) {
            return Ok(true);
        }
        let media_type = match file.rsplit('.').next() {
            Some("png") => "image/png",
            Some("gif") => "image/gif",
            _ => "image/jpeg",
        };
        let body = json!({"avatar": data_uri(media_type, &bytes)});
        self.call_once(app, Method::PATCH, "/users/@me", &body).await?;
        app.store.kv_set(APPLIED, key, &hash)?;
        Ok(true)
    }

    /// The bot's current picture: `{media_type, data}`.
    pub(super) async fn bot_picture(&self, app: &SharedApp) -> Result<Value> {
        let none = || Error::not_found("The bot has no picture.");
        let user = self.call(app, Method::GET, "/users/@me", None).await?;
        let (id, hash) = (cache::id_at(&user, "id").ok_or_else(none)?, user["avatar"].as_str().ok_or_else(none)?);
        if !hash.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(none());
        }
        let (http, base) = match &self.set.api {
            Some(api) => (&app.net.api, format!("{}/cdn", api.as_str().trim_end_matches('/'))),
            None => (&app.net.public, "https://cdn.discordapp.com".to_string()),
        };
        let answer = http.get(format!("{base}/avatars/{id}/{hash}.png?size=256")).send().await?;
        if !answer.status().is_success() {
            return Err(none());
        }
        let media_type = answer.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
        let media_type = media_type.filter(|t| t.starts_with("image/")).unwrap_or("image/png").to_string();
        Ok(json!({"media_type": media_type, "data": util::b64(answer.bytes().await?)}))
    }

    // ---- The owner's choices ----

    pub(super) fn identities(&self, app: &SharedApp) -> Result<Value> {
        let saved = self.saved(app)?;
        let bot = self.bot().map(|b| b.name);
        let online = self.ready.load(Relaxed);
        let view = |look: &Look, name: Option<&String>, can_edit: bool, permissions_url: Option<String>| {
            json!({
                "name": look.name.as_ref().or(name),
                "icon_url": format!("/avatars/{}", look.icon.as_deref().unwrap_or("crabwire.png")),
                "can_edit": can_edit, "can_edit_icon": can_edit, "permissions_url": permissions_url,
                "overridden": look.name.is_some() || look.icon.is_some(),
            })
        };
        let spaces = self.set.spaces.iter().map(|space| {
            let look = saved.spaces.get(&space.label).cloned().unwrap_or_default();
            let guild = self.guild_of(&space.label);
            let known = guild.and_then(|g| lock(&self.cache).guilds.get(&g).map(|g| g.name.clone()));
            let base = saved.bot.name.as_ref().or(bot.as_ref());
            let mut identity = view(&look, base, online && known.is_some(), self.invite_url());
            if look.icon.is_none() && saved.bot.icon.is_some() {
                identity["icon_url"] = view(&saved.bot, None, false, None)["icon_url"].clone();
            }
            identity["post_every_agent"] = look.post_every_agent.into();
            let name = known.filter(|n| !n.is_empty()).unwrap_or_else(|| space.label.clone());
            json!({"id": space.label, "name": name, "identity": identity})
        });
        Ok(json!({
            "block": self.cfg.name, "platform": self.cfg.kind,
            "identity": view(&saved.bot, bot.as_ref(), online, None), "spaces": spaces.collect::<Vec<_>>(),
        }))
    }

    /// Changes the bot's name or picture and answers like [`Self::identities`]. `args` is a [`Change`].
    pub(super) async fn set_identity(&self, app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
        let change: Change = serde_json::from_value(args).map_err(|_| invalid("The change has a wrong member."))?;
        let changes = change.name.is_some() || change.icon.is_some() || change.post_every_agent.is_some();
        if change.reset == changes {
            return Err(invalid("Send either reset or a change."));
        }
        if change.post_every_agent.is_some() && change.space.is_none() {
            return Err(invalid("post_every_agent needs a space."));
        }
        if let Some(space) = &change.space
            && !self.set.spaces.iter().any(|s| s.label == *space)
        {
            return Err(invalid(format!("no space '{space}'")));
        }
        let name = change.name.as_deref().map(str::trim).map(str::to_string);
        let least = if change.space.is_some() { 1 } else { 2 };
        if name.as_ref().is_some_and(|n| !(least..=MAX_NAME).contains(&n.chars().count())) {
            return Err(invalid(format!("The name needs {least} to {MAX_NAME} characters.")));
        }
        let icon = change.icon.as_deref().map(read_icon).transpose()?;
        let Some(bot) = self.bot() else {
            return Err(Error::new(404, "identity_unavailable", "Connect the Discord bot first."));
        };
        let guild = match &change.space {
            Some(space) => Some(self.guild_of(space).ok_or_else(|| {
                Error::new(404, "identity_unavailable", format!("Connect a Discord server to space {space} first."))
            })?),
            None => None,
        };

        let mut saved = self.saved(app)?;
        let mut look = match &change.space {
            Some(space) => saved.spaces.remove(space).unwrap_or_default(),
            None => saved.bot.clone(),
        };
        let avatar = icon.as_ref().map(|png| data_uri("image/png", png));
        match &guild {
            Some(guild) => look.webhook = self.dress_for(app, guild, &change, &name, avatar, look.webhook).await?,
            None => {
                let mut body = Map::new();
                if change.reset {
                    body.insert("avatar".into(), Value::Null);
                    body.extend(saved.original_name.clone().map(|n| ("username".to_string(), n.into())));
                }
                body.extend(name.clone().map(|n| ("username".to_string(), n.into())));
                body.extend(avatar.map(|a| ("avatar".to_string(), a.into())));
                self.call_once(app, Method::PATCH, "/users/@me", &body.into()).await.map_err(not_saved)?;
                // The configured avatar is no longer what the bot shows.
                app.store.kv_delete(APPLIED, &format!("{}:{}", self.cfg.name, bot.id))?;
                if change.reset {
                    saved.original_name = None;
                } else if name.is_some() {
                    saved.original_name.get_or_insert(bot.name);
                }
            }
        }
        if change.reset {
            look = Look::default();
        }
        look.name = name.or(look.name);
        if let Some(png) = &icon {
            look.icon = Some(store_icon(app, png)?);
        }
        look.post_every_agent = change.post_every_agent.unwrap_or(look.post_every_agent);
        match &change.space {
            Some(space) if look != Look::default() => drop(saved.spaces.insert(space.clone(), look)),
            Some(_) => {}
            None => saved.bot = look,
        }
        app.store.kv_set(SAVED, &self.cfg.name, &serde_json::to_string(&saved)?)?;
        let action = if change.reset { "bot_identity.reset" } else { "bot_identity.set" };
        let entry = audit::Entry::by(who, &self.cfg.name, action);
        audit::record(app, entry.target(change.space.unwrap_or_else(|| "bot".into())));
        self.identities(app)
    }

    /// Applies a change for one server. Returns whether the bot's posts there need the webhook to show the picture.
    async fn dress_for(
        &self,
        app: &SharedApp,
        guild: &str,
        change: &Change,
        name: &Option<String>,
        avatar: Option<String>,
        before: bool,
    ) -> Result<bool> {
        let path = format!("/guilds/{guild}/members/@me");
        if change.reset {
            let body = json!({"nick": null, "avatar": null});
            self.call_once(app, Method::PATCH, &path, &body).await.map_err(not_saved)?;
            return Ok(false);
        }
        let mut body = Map::new();
        body.extend(name.clone().map(|n| ("nick".to_string(), n.into())));
        let has_picture = avatar.is_some();
        body.extend(avatar.map(|a| ("avatar".to_string(), a.into())));
        if body.is_empty() {
            return Ok(before);
        }
        let Err(refusal) = self.call_once(app, Method::PATCH, &path, &body.clone().into()).await else {
            return Ok(before && !has_picture);
        };
        let https = app.cfg.public_url().is_some_and(|u| u.starts_with("https://"));
        if !(has_picture && refuses_picture(&refusal) && change.fallback && self.set.personas && https) {
            return Err(not_saved(refusal));
        }
        body.shift_remove("avatar");
        if !body.is_empty() {
            self.call_once(app, Method::PATCH, &path, &body.into()).await.map_err(not_saved)?;
        }
        Ok(true)
    }
}

/// Saves a picture under a name made from its content.
fn store_icon(app: &SharedApp, png: &[u8]) -> Result<String> {
    let dir = app.cfg.data_dir().join("avatars");
    let file = format!("bot-{}.png", &util::sha256_hex(png)[..48]);
    std::fs::create_dir_all(&dir)?;
    let unfinished = dir.join(format!(".{file}.{}", util::token(6)));
    std::fs::write(&unfinished, png)?;
    std::fs::rename(unfinished, dir.join(&file))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_are_checked() {
        let png = |w: u32, h: u32| {
            let mut out = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            out.extend(w.to_be_bytes());
            out.extend(h.to_be_bytes());
            util::b64(out)
        };
        assert!(read_icon(&png(512, 512)).is_ok());
        for bad in [png(0, 5), png(5, 2049), "???".into(), util::b64("GIF89a"), "A".repeat(3 << 20)] {
            assert_eq!(read_icon(&bad).unwrap_err().code, "invalid_icon");
        }
    }

    #[test]
    fn refused_pictures() {
        let refused = |status, body| refuses_picture(&Refusal::Status(status, body));
        assert!(refused(400, json!({"code": 50101})) && refused(403, json!({"code": 50101})));
        assert!(refused(400, json!({"code": 50035, "errors": {"avatar": {}}})));
        assert!(!refused(400, json!({"code": 50035, "errors": {"nick": {}}})));
        assert!(!refused(500, json!({"code": 50101})) && !refused(403, json!({"code": 50013})));
    }
}
