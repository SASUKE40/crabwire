//! Posting: which thread a reply belongs in, and under whose name it appears.

use super::{
    cache::{Webhook, id_at},
    *,
};
use crate::core::chat::Persona;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use regex::{Captures, Regex};
use std::{sync::LazyLock, time::Instant};

/// UTF-16 code units in one message.
pub const MAX_TEXT: usize = 2000;
const MAX_NAME: usize = 80;
const MAX_THREAD_NAME: usize = 100;
/// What Discord calls the bot where nothing better is known.
const FALLBACK: &str = "crabwire";
const TYPING_EVERY_S: u64 = 8;
const TYPING_S: u64 = 600;

/// Where a post goes.
#[derive(Debug, Clone, PartialEq)]
struct Spot {
    /// Channel or thread that takes the message.
    id: String,
    /// Channel whose webhooks can write there.
    parent: String,
    guild: Option<String>,
    /// The message to answer, where no thread shows what a post belongs to.
    reference: Option<String>,
}

/// Name and picture of one webhook post.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Voice {
    pub name: String,
    pub avatar_url: Option<String>,
}

/// Cuts at 2000 UTF-16 code units, at a paragraph, line or word where there is one.
pub fn split(text: &str) -> Vec<String> {
    let (mut out, mut rest) = (vec![], text);
    while !rest.trim().is_empty() {
        let mut units = 0;
        let over = rest.char_indices().find(|(_, c)| {
            units += c.len_utf16();
            units > MAX_TEXT
        });
        let Some((limit, _)) = over else {
            out.push(rest.to_string());
            break;
        };
        let window = &rest[..limit];
        let boundary = ["\n\n", "\n", " "].iter().find_map(|sep| {
            let at = window.rfind(sep).filter(|at| !window[..*at].trim().is_empty())?;
            (*sep == " " || at >= limit / 3).then_some((at, at + sep.len()))
        });
        let (end, next) = boundary.unwrap_or((limit, limit));
        out.push(rest[..end].to_string());
        rest = &rest[next..];
    }
    out
}

/// Discord refuses webhook names with its own name or its old mascot's in them.
fn webhook_name(name: &str) -> String {
    static TAKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)discord|clyde").unwrap());
    let name: String = TAKEN.replace_all(name.trim(), FALLBACK).chars().take(MAX_NAME).collect();
    if name.trim().is_empty() { FALLBACK.into() } else { name }
}

/// First line of a message as a thread name; empty when nothing is left of it.
pub(super) fn thread_name(raw: &Value, bot: &str, channel_name: impl Fn(&str) -> Option<String>) -> String {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<(@!?|@&|#)([0-9]{1,20})>").unwrap());
    let users = raw["mentions"].as_array();
    let user_name = |id: &str| {
        let user = users.into_iter().flatten().find(|u| u["id"] == id)?;
        [&user["member"]["nick"], &user["global_name"], &user["username"]].into_iter().find_map(Value::as_str)
    };
    let content = raw["content"].as_str().unwrap_or_default();
    let shown = MARKS.replace_all(content, |m: &Captures| match (&m[1], &m[2]) {
        ("@&", _) => String::new(),
        ("#", id) => channel_name(id).map(|n| format!("#{n}")).unwrap_or_default(),
        (_, id) if id == bot => String::new(),
        (_, id) => user_name(id).map(|n| format!("@{n}")).unwrap_or_default(),
    });
    let line = shown.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().take(MAX_THREAD_NAME).collect::<String>().trim_end().to_string()
}

/// What a thread for a message is called.
fn thread_title(name: &str, author: &str) -> String {
    match (name, author) {
        ("", "") => FALLBACK.into(),
        ("", author) => format!("Reply to {author}").chars().take(MAX_THREAD_NAME).collect(),
        (name, _) => name.into(),
    }
}

/// Name of a message's author as people see it there.
pub(super) fn author_name(raw: &Value) -> String {
    let author = &raw["author"];
    let names = [&raw["member"]["nick"], &author["global_name"], &author["username"]];
    names.into_iter().filter_map(Value::as_str).find(|n| !n.trim().is_empty()).unwrap_or_default().to_string()
}

impl Discord {
    /// Sends one part of a post.
    pub(super) async fn post_part(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        let spot = self.spot(app, out).await?;
        let mut body = json!({"content": out.text, "allowed_mentions": {"parse": []}});
        if let Some(message) = &spot.reference {
            body["message_reference"] = json!({"message_id": message});
        }
        if spot.reference.is_none()
            && spot.guild.is_some()
            && let Some(voice) = self.voice(app, &out.space, out.persona.as_ref())?
        {
            match self.post_as(app, &spot, &voice, &body).await {
                Ok(id) => {
                    self.webhooks_refused.store(false, Relaxed);
                    return Ok(id);
                }
                Err(e) if e.status() == Some(403) => self.webhooks_refused.store(true, Relaxed),
                Err(e) => return Err(e.into()),
            }
        }
        let sent = self.call(app, Method::POST, &format!("/channels/{}/messages", spot.id), Some(&body)).await?;
        Ok(id_at(&sent, "id").ok_or(Refusal::Transport)?)
    }

    async fn spot(&self, app: &SharedApp, out: &Outbound) -> Result<Spot> {
        let foreign = || Error::forbidden("The Discord channel does not belong to this space");
        let channel = self.channel(app, &out.channel).await?;
        // Parts after the first need no reference to show what they belong to.
        let answered = out.reply_to.clone().or_else(|| out.root.clone()).filter(|_| out.part == 0);
        if channel.is_dm() {
            // An answer may go to its requester's or an owner's direct messages from any space.
            if out.space != self.set.dm_space && out.conversation.is_none() {
                return Err(foreign());
            }
            return Ok(Spot { parent: channel.id.clone(), id: channel.id, guild: None, reference: answered });
        }
        let Some(guild) = channel.guild.clone() else { return Err(foreign()) };
        if self.set.auto_space() == Some(&out.space) {
            self.owners_known().await;
        }
        if self.space_of(&guild).as_ref() != Some(&out.space) {
            return Err(foreign());
        }
        let parent = channel.parent.clone().filter(|_| channel.is_thread()).unwrap_or_else(|| channel.id.clone());
        let spot = |id: &str, reference| Spot { id: id.into(), parent: parent.clone(), guild: Some(guild), reference };
        let Some(root) = out.thread.as_ref().or(out.root.as_ref()).filter(|_| !channel.is_thread()) else {
            return Ok(spot(&channel.id, None));
        };
        let makes_threads = self.set.threads && channel.starts_threads();
        if (makes_threads || out.thread.is_some())
            && let Some(thread) = self.thread(app, &channel, root, makes_threads.then_some(out)).await?
        {
            return Ok(spot(&thread, None));
        }
        Ok(spot(&channel.id, answered))
    }

    /// The thread of a message. With `create`, it is started when it does not exist.
    async fn thread(
        &self,
        app: &SharedApp,
        channel: &Channel,
        root: &str,
        create: Option<&Outbound>,
    ) -> Result<Option<String>> {
        if !is_id(root) {
            return Err(Error::invalid("thread must be the id of a Discord thread or message"));
        }
        let find = async || match self.channel(app, root).await {
            Ok(found) if found.is_thread() && found.parent.as_ref() == Some(&channel.id) => Ok(Some(found.id)),
            Ok(_) => Err(Error::invalid("The Discord thread does not belong to this channel")),
            Err(e) if e.status() == Some(404) => Ok(None),
            Err(e) => Err(e.into()),
        };
        if let Some(id) = find().await? {
            return Ok(Some(id));
        }
        let Some(out) = create else { return Ok(None) };
        let (name, author) = self.thread_start(app, channel, root, out).await;
        let path = format!("/channels/{}/messages/{root}/threads", channel.id);
        match self.call(app, Method::POST, &path, Some(&json!({"name": name}))).await {
            Ok(raw) => {
                if let Some(thread) = Channel::read(&raw, channel.guild.as_deref()) {
                    lock(&self.cache).channels.insert(thread.id.clone(), thread);
                }
            }
            // Another process may have been faster.
            Err(e) => {
                if find().await?.is_none() {
                    return Err(e.into());
                }
            }
        }
        if let Some(author) = author.filter(|a| self.bot().is_none_or(|b| b.id != *a)) {
            let path = format!("/channels/{root}/thread-members/{author}");
            if let Err(e) = self.call(app, Method::PUT, &path, None).await {
                tracing::debug!(block = self.cfg.name, "author not added to the thread: {}", Error::from(e));
            }
        }
        Ok(Some(root.to_string()))
    }

    /// Name for a new thread, and the author of the message it starts from.
    async fn thread_start(
        &self,
        app: &SharedApp,
        channel: &Channel,
        root: &str,
        out: &Outbound,
    ) -> (String, Option<String>) {
        let text = |key: &str| out.data[key].as_str().unwrap_or_default();
        if out.reply_to.as_deref() == Some(root) && out.data["thread_name"].is_string() {
            return (thread_title(text("thread_name"), text("author_name")), id_at(&out.data, "author"));
        }
        let path = format!("/channels/{}/messages/{root}", channel.id);
        match self.call(app, Method::GET, &path, None).await {
            Ok(raw) => {
                let name = self.name_from(&raw);
                (thread_title(&name, &author_name(&raw)), id_at(&raw["author"], "id"))
            }
            Err(_) => (FALLBACK.into(), None),
        }
    }

    pub(super) fn name_from(&self, raw: &Value) -> String {
        let cache = lock(&self.cache);
        let bot = cache.bot.as_ref().map(|b| b.id.as_str()).unwrap_or_default();
        thread_name(raw, bot, |id| cache.channels.get(id).map(|c| c.name.clone()))
    }

    // ---- Webhooks ----

    /// Posts under another name. A webhook that is gone is replaced once.
    async fn post_as(
        &self,
        app: &SharedApp,
        spot: &Spot,
        voice: &Voice,
        body: &Value,
    ) -> std::result::Result<String, Refusal> {
        let mut body = body.clone();
        body["username"] = webhook_name(&voice.name).into();
        if let Some(url) = &voice.avatar_url {
            body["avatar_url"] = url.as_str().into();
        }
        let thread = if spot.id == spot.parent { String::new() } else { format!("&thread_id={}", spot.id) };
        let mut retried = false;
        loop {
            let hook = self.webhook(app, &spot.parent).await?;
            let path = format!("/webhooks/{}/{}?wait=true{thread}", hook.id, hook.token);
            match self.rest.call(&app.net.api, Method::POST, &path, None, Some(&body)).await {
                Ok(sent) => return id_at(&sent, "id").ok_or(Refusal::Transport),
                Err(e) if !retried && matches!(e.status(), Some(401 | 404)) => {
                    lock(&self.cache).webhooks.remove(&spot.parent);
                    retried = true;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Our webhook of a channel, made on first use.
    async fn webhook(&self, app: &SharedApp, channel: &str) -> std::result::Result<Webhook, Refusal> {
        if let Some(hook) = lock(&self.cache).webhooks.get(channel) {
            return Ok(hook.clone());
        }
        let path = format!("/channels/{channel}/webhooks");
        let list = self.call(app, Method::GET, &path, None).await?;
        let (bot, application) = (self.bot().map(|b| b.id), self.application_id());
        let ours = |raw: &&Value| {
            let by = |mine: &Option<String>, id: &Value| mine.is_some() && mine.as_deref() == id.as_str();
            by(&bot, &raw["user"]["id"]) || by(&application, &raw["application_id"])
        };
        let hook = match list.as_array().into_iter().flatten().filter(ours).find_map(read_webhook) {
            Some(hook) => hook,
            None => {
                let made = self.call(app, Method::POST, &path, Some(&json!({"name": FALLBACK}))).await?;
                read_webhook(&made).ok_or(Refusal::Transport)?
            }
        };
        lock(&self.cache).webhooks.insert(channel.into(), hook.clone());
        Ok(hook)
    }

    /// Public address of a persona's picture. Discord loads only https.
    pub(super) fn persona_picture(&self, app: &SharedApp, persona: &Persona) -> Option<String> {
        let https = |url: Option<&str>| url.filter(|u| u.starts_with("https://")).map(str::to_string);
        if let Some(url) = https(persona.avatar_url.as_deref()).or_else(|| https(persona.persona["icon_url"].as_str()))
        {
            return Some(url);
        }
        let file = match persona.persona["avatar_file"].as_str() {
            Some(file) => file.to_string(),
            None => format!("{}.png", persona.persona["id"].as_str()?),
        };
        self.picture_url(app, &file)
    }

    // ---- Signs of life ----

    /// Shows that the message was seen.
    pub(super) async fn acknowledge(&self, app: &SharedApp, channel: &str, message: &str) {
        let Some(emoji) = &self.set.ack_reaction else { return };
        let emoji = utf8_percent_encode(emoji, NON_ALPHANUMERIC);
        let path = format!("/channels/{channel}/messages/{message}/reactions/{emoji}/@me");
        if let Err(e) = self.call(app, Method::PUT, &path, None).await {
            tracing::debug!(block = self.cfg.name, "no acknowledgement: {}", Error::from(e));
        }
    }

    /// Shows the typing indicator until the conversation is answered, for ten minutes at most.
    pub(super) fn type_until_reply(self: &Arc<Self>, app: &SharedApp, channel: &str, conversation: &str) {
        let (block, app, path) = (self.clone(), app.clone(), format!("/channels/{channel}/typing"));
        let started = Instant::now();
        let work = self.spawn(async move {
            while started.elapsed() < Duration::from_secs(TYPING_S) {
                if block.call(&app, Method::POST, &path, None).await.is_err_and(|e| !e.may_pass()) {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(TYPING_EVERY_S)).await;
            }
        });
        let mut typing = lock(&self.typing);
        typing.retain(|_, w| !w.is_finished());
        if let Some(before) = typing.insert(conversation.into(), work) {
            before.abort();
        }
    }
}

fn read_webhook(raw: &Value) -> Option<Webhook> {
    let token = raw["token"].as_str().filter(|t| !t.is_empty())?;
    let ok = token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
    if ok { Some(Webhook { id: id_at(raw, "id")?, token: token.into() }) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_by_utf16_units() {
        let text = format!("{}\u{1F600}b", "a".repeat(1999));
        let parts = split(&text);
        assert_eq!(parts, ["a".repeat(1999), "\u{1F600}b".to_string()]);
        let emojis = "\u{1F600}".repeat(2500);
        let parts = split(&emojis);
        assert_eq!(parts.iter().map(|p| p.encode_utf16().count()).collect::<Vec<_>>(), [2000, 2000, 1000]);
        assert_eq!(parts.concat(), emojis);
        assert_eq!(split(&format!("{} {}", "x".repeat(1500), "y".repeat(900))), ["x".repeat(1500), "y".repeat(900)]);
        assert_eq!(split(&"a".repeat(2000)).len(), 1);
        assert!(split(" \n ").is_empty());
    }

    #[test]
    fn webhook_names() {
        assert_eq!(webhook_name("Discord Clyde"), "crabwire crabwire");
        assert_eq!(webhook_name("myDISCORDbot"), "mycrabwirebot");
        assert_eq!(webhook_name("  "), "crabwire");
        assert_eq!(webhook_name(&"é".repeat(90)).chars().count(), 80);
    }

    #[test]
    fn thread_names() {
        let raw = |content: &str| {
            json!({"content": content, "mentions": [{"id": "9", "username": "bot"},
                                                    {"id": "5", "username": "dana", "global_name": "Dana"}]})
        };
        let name = |content: &str| thread_name(&raw(content), "9", |id| (id == "2").then(|| "dev".into()));
        assert_eq!(name("<@9> \n  ask  <@!5> about <#2> <@&7>\nmore"), "ask @Dana about #dev");
        assert_eq!(name("<@9>"), "");
        assert_eq!(name(&"x".repeat(150)).len(), 100);
        assert_eq!(thread_title("", "Dana"), "Reply to Dana");
        assert_eq!(thread_title("", ""), "crabwire");
    }
}
