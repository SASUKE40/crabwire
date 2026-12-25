//! Messages from Discord, in the form `core::chat` takes.

use super::{cache::id_at, outbound::author_name, *};
use crate::core::chat::{Message, Outcome};
use regex::Regex;
use std::sync::LazyLock;

/// Ordinary messages, replies, and the output of other bots' commands. The rest are notes by Discord itself.
const MESSAGE_TYPES: [u64; 4] = [0, 19, 20, 23];
const FORWARD: u64 = 1;
const DM_USERS_KEPT: usize = 50;
/// First millisecond of Discord's ids.
const EPOCH_MS: u64 = 1_420_070_400_000;

/// Where something happened, in our terms.
pub(super) struct Place {
    pub space: Space,
    pub channel: Channel,
    pub thread: Option<String>,
    pub dm: bool,
}

/// When a Discord id was made.
fn made_at(id: &str) -> f64 {
    let id: u64 = id.parse().unwrap_or_default();
    ((id >> 22) + EPOCH_MS) as f64 / 1000.0
}

/// Removes one mention of the bot from the front.
fn without_mention<'a>(text: &'a str, bot: &str) -> &'a str {
    let start = text.trim_start();
    let rest = [format!("<@{bot}>"), format!("<@!{bot}>")].iter().find_map(|m| start.strip_prefix(m.as_str()));
    rest.map_or(text, str::trim_start)
}

fn mentions(raw: &Value, text: &str, bot: &str) -> bool {
    static USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<@!?([0-9]{1,20})>").unwrap());
    raw["mentions"].as_array().into_iter().flatten().any(|u| u["id"] == bot)
        || USER.captures_iter(text).any(|c| &c[1] == bot)
}

impl Discord {
    /// MESSAGE_CREATE. An error means that it may work on another attempt.
    pub(super) async fn message(self: &Arc<Self>, app: &SharedApp, raw: &Value) -> Result<()> {
        let author = &raw["author"];
        let ids = (id_at(raw, "id"), id_at(raw, "channel_id"), id_at(author, "id"));
        let (Some(id), Some(at), Some(user)) = ids else { return Ok(()) };
        if !raw["guild_id"].is_null() && id_at(raw, "guild_id").is_none() {
            return Ok(());
        }
        let Some(bot) = self.bot() else { return Ok(()) };
        if user == bot.id || self.is_ours(raw) || !raw["type"].as_u64().is_none_or(|t| MESSAGE_TYPES.contains(&t)) {
            return Ok(());
        }
        let is_bot = author["bot"] == true || !raw["webhook_id"].is_null();
        let reference = &raw["message_reference"];
        let reference_kind = reference["type"].as_u64().unwrap_or_default();
        let forwarded = !reference.is_null() && reference_kind == FORWARD;
        let content = if forwarded { &raw["message_snapshots"][0]["message"]["content"] } else { &raw["content"] };
        // Without text there is a file, or a message that we may not read.
        let content = content.as_str().unwrap_or_default();
        if content.trim().is_empty() {
            return Ok(());
        }

        let user_name = author_name(raw);
        let sender = (!is_bot).then_some((user.as_str(), user_name.as_str()));
        let Some(place) = self.place(app, &at, raw["guild_id"].as_str(), sender).await? else { return Ok(()) };
        let mentioned = mentions(raw, content, &bot.id);
        let same_channel = reference["channel_id"].is_null() || reference["channel_id"] == at.as_str();
        let reply_to = id_at(reference, "message_id").filter(|_| reference_kind == 0 && same_channel);
        let label = place.space.label.clone();
        let replied = match &reply_to {
            Some(to) => chat::find_post(app, &self.cfg.name, &label, &place.channel.id, to)?.is_some(),
            None => false,
        };
        let chat_kind = match () {
            _ if place.dm => "dm",
            _ if replied => "reply",
            _ if mentioned => "mention",
            _ => "listen",
        };
        let guild = place.channel.guild.as_deref().unwrap_or("@me");
        let message = Message {
            block: self.cfg.name.clone(),
            space: label,
            channel: place.channel.id.clone(),
            channel_name: Some(place.channel.name.clone()).filter(|n| !n.is_empty()),
            thread: place.thread.clone(),
            message_id: id.clone(),
            is_bot,
            text: without_mention(content, &bot.id).into(),
            chat_kind: chat_kind.into(),
            addressed: place.dm || mentioned || replied,
            forwarded,
            reply_to,
            link: Some(format!("https://discord.com/channels/{guild}/{at}/{id}")),
            at: made_at(&id),
            data: json!({"author": user, "author_name": user_name, "thread_name": self.name_from(raw)}),
            user,
            user_name,
            ..Message::default()
        };
        let outcome = chat::handle(app, &self.platform(), &place.space, message).await?;
        self.show(app, &at, &id, outcome).await;
        Ok(())
    }

    /// Our own posts, under whatever name.
    fn is_ours(&self, raw: &Value) -> bool {
        let application = self.application_id();
        let hook = id_at(raw, "webhook_id");
        (application.is_some() && id_at(raw, "application_id") == application)
            || hook.is_some_and(|hook| lock(&self.cache).webhooks.values().any(|w| w.id == hook))
    }

    /// Finds the space of a channel. `None` when the message has no place here; the owner may get a hint.
    pub(super) async fn place(
        &self,
        app: &SharedApp,
        at: &str,
        guild: Option<&str>,
        sender: Option<(&str, &str)>,
    ) -> Result<Option<Place>> {
        let Some(here) = self.look_up(app, at).await? else { return Ok(None) };
        self.owners_known().await;
        if here.is_dm() {
            if let Some((id, name)) = sender {
                self.remember_sender(app, id, name)?;
            }
            let Some(space) = self.space(&self.set.dm_space).filter(|s| !s.owner_ids.is_empty()) else {
                let text = format!(
                    "Somebody wrote to me in private, but space {} has no owner yet. Set owner_ids for it in \
                     blocks.{}.",
                    self.set.dm_space, self.cfg.name
                );
                self.hint(app, "dm", &text).await?;
                return Ok(None);
            };
            return Ok(Some(Place { space, channel: here, thread: None, dm: true }));
        }
        let Some(guild_id) = here.guild.clone().filter(|g| guild.is_none_or(|said| said == g)) else {
            return Ok(None);
        };
        let Some(space) = self.space_of(&guild_id).and_then(|label| self.space(&label)) else {
            if sender.is_some() {
                self.explain_server(app, &guild_id).await?;
            }
            return Ok(None);
        };
        if !here.is_thread() {
            return Ok(Some(Place { space, channel: here, thread: None, dm: false }));
        }
        let Some(parent) = &here.parent else { return Ok(None) };
        let parent = self.look_up(app, parent).await?.filter(|p| p.guild.as_ref() == Some(&guild_id));
        Ok(parent.map(|channel| Place { space, channel, thread: Some(here.id), dm: false }))
    }

    /// A channel, or `None` with a hint to the owner when Discord does not show it to the bot.
    async fn look_up(&self, app: &SharedApp, id: &str) -> Result<Option<Channel>> {
        match self.channel(app, id).await {
            Ok(channel) => Ok(Some(channel)),
            Err(e) if e.may_pass() => Err(e.into()),
            Err(e) => {
                tracing::warn!(block = self.cfg.name, channel = id, "channel not readable: {}", Error::from(e));
                let text =
                    "A message arrived in a Discord channel that I cannot open. Allow the bot to view that channel.";
                self.hint(app, "channel", text).await?;
                Ok(None)
            }
        }
    }

    async fn explain_server(&self, app: &SharedApp, guild: &str) -> Result<()> {
        // Right after connecting it is not known yet whose server it is.
        if self.set.auto_space().is_some() && self.auto_candidates().is_none() {
            return Ok(());
        }
        let name = lock(&self.cache).guilds.get(guild).map(|g| g.name.clone()).filter(|n| !n.is_empty());
        let text = format!(
            "The Discord server {} belongs to no space, so I do not answer there. Set guild_id: \"{guild}\" for a space \
             in blocks.{}, or have an agent call connect(what='discord').",
            name.map(|n| crate::text::field(&n)).unwrap_or_else(|| guild.to_string()),
            self.cfg.name
        );
        self.hint(app, "server", &text).await
    }

    /// Keeps the first people who wrote in private, so that the owner's id can be found.
    fn remember_sender(&self, app: &SharedApp, id: &str, name: &str) -> Result<()> {
        let mut users = self.dm_users(app)?;
        if users.len() < DM_USERS_KEPT && !users.iter().any(|u| u["id"] == id) {
            users.push(json!({"id": id, "name": name}));
            app.store.kv_set(DM_USERS, &self.cfg.name, &json!(users).to_string())?;
        }
        Ok(())
    }

    pub(super) fn dm_users(&self, app: &SharedApp) -> Result<Vec<Value>> {
        let saved = app.store.kv_get(DM_USERS, &self.cfg.name)?;
        Ok(saved.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
    }

    /// Shows the sender what became of a message. Failures here do not undo the routing.
    async fn show(self: &Arc<Self>, app: &SharedApp, at: &str, id: &str, outcome: Outcome) {
        if outcome.acknowledge {
            let (block, app, at, id) = (self.clone(), app.clone(), at.to_string(), id.to_string());
            self.spawn(async move { block.acknowledge(&app, &at, &id).await });
        }
        if outcome.result == "routed"
            && !outcome.away
            && let Some(conversation) = &outcome.conversation
        {
            self.type_until_reply(app, at, conversation);
        }
        let Some(notice) = outcome.notice else { return };
        for (part, text) in outbound::split(&notice).into_iter().enumerate() {
            let mut body = json!({"content": text, "allowed_mentions": {"parse": []}});
            if part == 0 {
                body["message_reference"] = json!({"message_id": id});
            }
            if let Err(e) = self.call(app, Method::POST, &format!("/channels/{at}/messages"), Some(&body)).await {
                tracing::warn!(block = self.cfg.name, "answer not posted: {}", Error::from(e));
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_of_the_bot() {
        let none = json!({});
        assert!(mentions(&none, "hi <@9>", "9") && mentions(&none, "<@!9>", "9"));
        assert!(mentions(&json!({"mentions": [{"id": "9"}]}), "hi", "9"));
        assert!(!mentions(&json!({"mentions": [{"id": "8"}]}), "<@99> <@&9> 9", "9"));
        assert_eq!(without_mention(" <@9>  <@9> go", "9"), "<@9> go");
        assert_eq!(without_mention("go <@9>", "9"), "go <@9>");
    }

    #[test]
    fn ids_carry_their_time() {
        assert_eq!(made_at("175928847299117063"), 1_462_015_105.796);
    }
}
