//! Name and picture of the bot. Both belong to the whole bot: Telegram has no identity per chat.

use super::{Bot, Telegram, api::Failure, lock, picture};
use crate::{Error, Result, app::SharedApp, core::audit, types::Caller, util};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Changes the owner made, by block and bot.
const SAVED: &str = "telegram_identity";
/// The configured picture that was applied last: `<sha256> <file>`, by block and bot.
const APPLIED: &str = "telegram_avatar";
const NAME_MAX: usize = 64;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    /// Name that replaced `original`.
    name: Option<String>,
    original: Option<String>,
    /// File in the picture directory.
    icon: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Change {
    space: Option<String>,
    name: Option<String>,
    icon: Option<String>,
    #[serde(default)]
    reset: bool,
    post_every_agent: Option<bool>,
}

fn invalid(what: &str) -> Error {
    Error::new(400, "invalid_identity", what)
}

/// Provider error of a change.
fn not_saved(f: Failure) -> Error {
    match f.code {
        Some(403) => Error::new(403, "missing_permission", "Telegram does not allow this change."),
        _ => Error::new(502, "identity_not_saved", Error::from(f).message),
    }
}

impl Change {
    fn check(&mut self) -> Result<()> {
        if self.space.is_some() {
            return Err(invalid("A Telegram bot has one name and picture for all chats."));
        }
        if self.post_every_agent.is_some() {
            return Err(invalid("post_every_agent needs a space."));
        }
        if self.reset == (self.name.is_some() || self.icon.is_some()) {
            return Err(invalid("Send either reset, or a new name or icon."));
        }
        if let Some(name) = &mut self.name {
            *name = name.trim().to_string();
            if !(1..=NAME_MAX).contains(&name.chars().count()) || name.chars().any(char::is_control) {
                return Err(invalid("The name must have 1 to 64 characters on one line."));
            }
        }
        Ok(())
    }
}

/// Converts away from the async threads.
async fn converted(bytes: Vec<u8>, convert: fn(&[u8]) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    let task = tokio::task::spawn_blocking(move || convert(&bytes));
    task.await.map_err(|_| Error::internal("a picture could not be converted"))?
}

fn pictures(app: &SharedApp) -> PathBuf {
    app.cfg.data_dir().join("avatars")
}

impl Telegram {
    fn bot_key(&self, bot: &Bot) -> String {
        format!("{}:{}", self.name(), bot.id)
    }

    fn saved(&self, app: &SharedApp, bot: &Bot) -> Result<Saved> {
        let text = app.store.kv_get(SAVED, &self.bot_key(bot))?;
        Ok(text.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default())
    }

    fn save(&self, app: &SharedApp, bot: &Bot, saved: &Saved) -> Result<()> {
        app.store.kv_set(SAVED, &self.bot_key(bot), &serde_json::to_string(saved)?)
    }

    async fn set_photo(&self, app: &SharedApp, token: &str, jpeg: Vec<u8>) -> std::result::Result<(), Failure> {
        let part = reqwest::multipart::Part::bytes(jpeg).file_name("avatar.jpg");
        let part = part.mime_str("image/jpeg").map_err(|_| Failure { code: None, retry_after: None })?;
        let photo = json!({"type": "static", "photo": "attach://p"}).to_string();
        let form = reqwest::multipart::Form::new().text("photo", photo).part("p", part);
        let result = self.api(app, token).upload("setMyProfilePhoto", form).await;
        self.watched(app, token, "setMyProfilePhoto", result).map(drop)
    }

    // ---- Picture from the settings ----

    /// Uploads the configured picture once for each content. A failure is shown in the status and not repeated.
    pub(super) async fn apply_avatar(&self, app: &SharedApp, token: &str, bot: &Bot) {
        let result = self.try_avatar(app, token, bot).await;
        lock(&self.link).avatar_error = result.err().map(|e| e.message);
    }

    async fn try_avatar(&self, app: &SharedApp, token: &str, bot: &Bot) -> Result<()> {
        let Some(file) = self.cfg.str("avatar") else { return Ok(()) };
        if self.saved(app, bot)?.icon.is_some() {
            return Ok(());
        }
        let missing = || Error::not_found("avatar file not found");
        // A name only: the setting must not reach files elsewhere.
        if Path::new(file).file_name() != Some(file.as_ref()) {
            return Err(missing());
        }
        let bytes = tokio::fs::read(pictures(app).join(file)).await.map_err(|_| missing())?;
        let mark = format!("{} {file}", util::sha256_hex(&bytes));
        if app.store.kv_get(APPLIED, &self.bot_key(bot))?.as_ref() == Some(&mark) {
            return Ok(());
        }
        self.set_photo(app, token, converted(bytes, picture::jpeg).await?).await?;
        app.store.kv_set(APPLIED, &self.bot_key(bot), &mark)
    }

    /// `{file, applied, error}`
    pub(super) fn avatar(&self, app: &SharedApp) -> Result<Value> {
        let file = self.cfg.str("avatar");
        let error = lock(&self.link).avatar_error.clone();
        let applied = match self.bot() {
            Some(bot) if self.saved(app, &bot)?.icon.is_some() => true,
            Some(bot) if error.is_none() => {
                let mark = app.store.kv_get(APPLIED, &self.bot_key(&bot))?.unwrap_or_default();
                mark.split_once(' ').is_some_and(|(_, applied)| Some(applied) == file)
            }
            _ => false,
        };
        Ok(json!({"file": file, "applied": applied, "error": error}))
    }

    // ---- Changes by the owner ----

    /// `{block, platform, identity, spaces}`
    pub(super) fn identity(&self, app: &SharedApp) -> Result<Value> {
        let bot = self.bot();
        let saved = bot.as_ref().map(|b| self.saved(app, b)).transpose()?.unwrap_or_default();
        let identity = json!({
            "name": bot.as_ref().map(|b| &b.name),
            "icon_url": saved.icon.as_ref().map(|file| format!("/avatars/{file}")),
            "can_edit_icon": bot.is_some(),
            "can_edit": bot.is_some(),
            "permissions_url": null,
            "overridden": saved.name.is_some() || saved.icon.is_some(),
        });
        Ok(json!({"block": self.name(), "platform": self.cfg.kind, "identity": identity, "spaces": []}))
    }

    pub(super) async fn change_identity(&self, app: &SharedApp, who: &Caller, mut change: Change) -> Result<Value> {
        change.check()?;
        let icon = match &change.icon {
            Some(icon) if icon.len() > picture::ICON_MAX_BYTES.div_ceil(3) * 4 + 4 => {
                return Err(Error::new(400, "invalid_icon", "The picture can have at most 2 MiB."));
            }
            Some(icon) => {
                let bytes = util::b64_decode(icon)
                    .ok_or_else(|| Error::new(400, "invalid_icon", "Send the picture as base64."))?;
                Some(converted(bytes, picture::icon).await?)
            }
            None => None,
        };
        let unavailable = || Error::new(404, "identity_unavailable", "Connect the bot first.");
        let bot = self.bot().ok_or_else(unavailable)?;
        let token = self.usable_token(app).map_err(|_| unavailable())?;
        let reset = change.reset;
        let result = if reset {
            self.restore(app, &token, &bot).await
        } else {
            self.replace(app, &token, &bot, change.name, icon).await
        };
        let action = if reset { "bot_identity.reset" } else { "bot_identity.set" };
        let entry = audit::Entry::by(who, self.name(), action);
        audit::record(
            app,
            match &result {
                Ok(()) => entry,
                Err(e) => entry.outcome("failed", e.code),
            },
        );
        result?;
        self.identity(app)
    }

    async fn rename(&self, app: &SharedApp, token: &str, name: &str) -> Result<()> {
        let result = self.api(app, token).call("setMyName", &json!({"name": name})).await;
        self.watched(app, token, "setMyName", result).map_err(not_saved)?;
        if let Some(bot) = &mut lock(&self.link).bot {
            bot.name = name.into();
        }
        Ok(())
    }

    /// Saves each part as soon as Telegram has it.
    async fn replace(
        &self,
        app: &SharedApp,
        token: &str,
        bot: &Bot,
        name: Option<String>,
        icon: Option<Vec<u8>>,
    ) -> Result<()> {
        let mut saved = self.saved(app, bot)?;
        if let Some(name) = name {
            self.rename(app, token, &name).await?;
            saved.original.get_or_insert_with(|| bot.name.clone());
            saved.name = Some(name);
            self.save(app, bot, &saved)?;
        }
        if let Some(icon) = icon {
            self.set_photo(app, token, converted(icon.clone(), picture::jpeg).await?).await.map_err(not_saved)?;
            // The name covers block and bot, so that a file never has two users.
            let id = util::sha256_hex([self.bot_key(bot).as_bytes(), &icon].concat());
            let file = format!("bot-{}.png", &id[..48]);
            let dir = pictures(app);
            util::private_dir(&dir)?;
            tokio::fs::write(dir.join(&file), &icon).await?;
            let before = saved.icon.replace(file);
            self.save(app, bot, &saved)?;
            if before != saved.icon {
                remove_icon(app, before).await;
            }
            lock(&self.link).avatar_error = None;
        }
        Ok(())
    }

    async fn restore(&self, app: &SharedApp, token: &str, bot: &Bot) -> Result<()> {
        let mut saved = self.saved(app, bot)?;
        if let Some(original) = saved.original.take() {
            self.rename(app, token, &original).await?;
            saved.name = None;
            self.save(app, bot, &saved)?;
        }
        if saved.icon.is_some() {
            let result = self.api(app, token).call("removeMyProfilePhoto", &json!({})).await;
            self.watched(app, token, "removeMyProfilePhoto", result).map_err(not_saved)?;
            remove_icon(app, saved.icon.take()).await;
        }
        app.store.kv_delete(SAVED, &self.bot_key(bot))?;
        app.store.kv_delete(APPLIED, &self.bot_key(bot))?;
        self.apply_avatar(app, token, bot).await;
        Ok(())
    }

    /// The bot's picture as Telegram shows it, a JPEG.
    pub(super) async fn current_picture(&self, app: &SharedApp) -> Result<Vec<u8>> {
        let none = || Error::not_found("The bot has no picture.");
        let bot = self.bot().ok_or_else(none)?;
        let token = self.usable_token(app)?;
        let photos = self.call_once(app, "getUserProfilePhotos", json!({"user_id": bot.id, "limit": 1})).await?;
        let sizes = photos["photos"][0].as_array().ok_or_else(none)?;
        let largest = sizes.iter().max_by_key(|s| s["width"].as_u64()).ok_or_else(none)?;
        let file = self.call_once(app, "getFile", json!({"file_id": largest["file_id"]})).await?;
        let path = file["file_path"].as_str().ok_or_else(none)?;
        Ok(self.api(app, &token).download(path).await?)
    }
}

async fn remove_icon(app: &SharedApp, file: Option<String>) {
    if let Some(file) = file
        && let Err(e) = tokio::fs::remove_file(pictures(app).join(file)).await
    {
        tracing::debug!("old icon not removed: {e}");
    }
}
