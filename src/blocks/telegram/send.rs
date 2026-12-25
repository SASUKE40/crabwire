//! Messages, reactions and the typing indicator.

use super::{
    CHAT_ID, Telegram,
    inbound::{self, PLATFORM, Place},
    lock, pause,
};
use crate::{
    Error, Result,
    app::SharedApp,
    config::BlockCfg,
    core::{
        chat::{self, Outbound, Platform, Space, Transport},
        conversations, modes, wakes,
    },
};
use serde_json::{Value, json};
use std::sync::Arc;

const TYPING_EVERY_S: f64 = 4.5;
const TYPING_LONGEST_S: f64 = 600.0;

/// One `sendMessage`.
struct Post<'a> {
    chat: i64,
    text: &'a str,
    html: bool,
    reply_to: Option<i64>,
    topic: Option<i64>,
    /// Fails when the answered message is gone, instead of standing alone.
    attached: bool,
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match entity(c) {
            Some(entity) => out.push_str(entity),
            None => out.push(c),
        }
    }
    out
}

fn entity(c: char) -> Option<&'static str> {
    Some(match c {
        '&' => "&amp;",
        '<' => "&lt;",
        '>' => "&gt;",
        '"' => "&quot;",
        '\'' => "&#39;",
        _ => return None,
    })
}

/// Where the text exceeds `max` characters once escaped.
fn limit(text: &str, max: usize) -> Option<usize> {
    let mut used = 0;
    let over = |(at, c): (usize, char)| {
        used += entity(c).map_or(1, str::len);
        (used > max).then_some(at)
    };
    text.char_indices().find_map(over)
}

/// The name in bold and the text below it, as HTML messages of at most `max` characters with no entity cut.
fn html_chunks(name: &str, text: &str, max: usize) -> Vec<String> {
    let mut lead = format!("<b>{}</b>\n", escape(&crate::util::clip(name, 200)));
    let (mut out, mut rest) = (vec![], text);
    while !rest.trim().is_empty() {
        let (end, next) = match limit(rest, max - lead.chars().count()) {
            None => (rest.len(), rest.len()),
            Some(limit) => {
                let boundary = ["\n\n", "\n", " "].iter().find_map(|sep| {
                    let at = rest[..limit].rfind(sep).filter(|at| *at >= limit / 3)?;
                    Some((at, at + sep.len()))
                });
                boundary.unwrap_or((limit, limit))
            }
        };
        if !rest[..end].trim().is_empty() {
            out.push(std::mem::take(&mut lead) + &escape(&rest[..end]));
        }
        rest = &rest[next..];
    }
    out
}

fn message_id(text: &str) -> Result<i64> {
    let id = text.parse().ok().filter(|id: &i64| *id > 0);
    id.ok_or_else(|| Error::invalid(format!("'{text}' is not a Telegram message id")))
}

fn chat_id(text: &str) -> Result<i64> {
    text.parse().map_err(|_| Error::invalid("channel must be a telegram channel or chat id"))
}

impl Telegram {
    async fn send_message(&self, app: &SharedApp, post: Post<'_>) -> Result<String> {
        if post.text.trim().is_empty() {
            return Err(Error::invalid("text is empty"));
        }
        let mut body = json!({
            "chat_id": post.chat, "text": post.text, "link_preview_options": {"is_disabled": true},
        });
        if let Some(id) = post.reply_to {
            body["reply_parameters"] = json!({"message_id": id, "allow_sending_without_reply": !post.attached});
        }
        if let Some(topic) = post.topic {
            body["message_thread_id"] = topic.into();
        }
        if post.html {
            body["parse_mode"] = "HTML".into();
        }
        let sent = self.call(app, "sendMessage", body).await?;
        let id = sent["message_id"].as_i64().ok_or_else(|| Error::upstream("Telegram did not name the message."))?;
        let place = Place { chat: post.chat, message: id, topic: post.topic };
        if let Err(e) = inbound::note_own_message(app, self.name(), &place) {
            tracing::warn!(block = self.name(), "topic of a message not recorded: {e}");
        }
        Ok(id.to_string())
    }

    /// Answers a command, or tells the sender something, in the chat itself.
    pub(super) async fn answer(&self, app: &SharedApp, space: &str, place: &Place, text: &str) -> Result<()> {
        let mut first = None;
        for text in &chat::split(text, PLATFORM.max_text) {
            let post = Post {
                chat: place.chat,
                text,
                html: false,
                reply_to: Some(place.message),
                topic: place.topic,
                attached: false,
            };
            let id = self.send_message(app, post).await?;
            let root = first.get_or_insert_with(|| id.clone());
            chat::record_post(app, self.name(), space, &place.chat.to_string(), Some(root), &id, None, None)?;
        }
        Ok(())
    }

    pub(super) async fn acknowledge(&self, app: &SharedApp, place: &Place) {
        let Some(emoji) = &self.ack else { return };
        let body = json!({
            "chat_id": place.chat, "message_id": place.message, "reaction": [{"type": "emoji", "emoji": emoji}],
        });
        if let Err(e) = self.call_once(app, "setMessageReaction", body).await {
            tracing::debug!(block = self.name(), "no reaction: {e}");
        }
    }

    // ---- Typing ----

    /// Shows the bot as typing until the conversation has its final answer.
    pub(super) fn start_typing(self: &Arc<Self>, app: &SharedApp, handle: String, place: &Place) {
        let mut body = json!({"chat_id": place.chat, "action": "typing"});
        if let Some(topic) = place.topic {
            body["message_thread_id"] = topic.into();
        }
        let (me, app, conversation) = (self.clone(), app.clone(), handle.clone());
        let mut typing = lock(&self.typing);
        let task = tokio::spawn(async move {
            for _ in 0..(TYPING_LONGEST_S / TYPING_EVERY_S) as u32 {
                let waiting = conversations::get(&app, &conversation);
                if !waiting.is_ok_and(|c| c.is_some_and(|c| !wakes::is_finished(&c.status))) {
                    break;
                }
                if let Err(e) = me.call_once(&app, "sendChatAction", body.clone()).await {
                    tracing::debug!(block = me.name(), "no typing indicator: {e}");
                }
                pause(TYPING_EVERY_S).await;
            }
        });
        typing.retain(|_, task| !task.is_finished());
        if let Some(earlier) = typing.insert(handle, task.abort_handle()) {
            earlier.abort();
        }
    }

    pub(super) fn stop_typing(&self, handle: &str) {
        if let Some(task) = lock(&self.typing).remove(handle) {
            task.abort();
        }
    }

    // ---- Where to ----

    /// A grant for one space does not reach the groups of another.
    pub(super) fn check_group(&self, args: &Value) -> Result<()> {
        let text = |key: &str| args[key].as_str().unwrap_or_default().trim();
        let owner = text("channel").parse().ok().and_then(|id: i64| self.groups.get(&id));
        match owner.filter(|label| *label != text("space")) {
            Some(_) => {
                Err(Error::invalid(format!("chat {} does not belong to space '{}'", text("channel"), text("space"))))
            }
            None => Ok(()),
        }
    }

    /// Answers of a limited conversation must stay with the message they answer.
    fn is_assist(&self, app: &SharedApp, out: &Outbound) -> Result<bool> {
        let Some(handle) = &out.conversation else { return Ok(false) };
        Ok(conversations::get(app, handle)?.is_some_and(|c| c.origin["mode"] == "assist"))
    }
}

#[async_trait::async_trait]
impl Transport for Telegram {
    fn cfg(&self) -> &BlockCfg {
        &self.cfg
    }

    fn platform(&self) -> Platform {
        PLATFORM
    }

    fn spaces(&self) -> Vec<Space> {
        self.spaces.clone()
    }

    async fn post(&self, app: &SharedApp, out: &Outbound) -> Result<String> {
        let chat = chat_id(&out.channel)?;
        let root = out.root.as_deref().map(message_id).transpose()?;
        let known = out.data["scope"].as_str().and_then(|s| s.parse().ok()).filter(|_| root.is_some());
        let topic = match (known, root) {
            (None, Some(root)) => inbound::topic_of_message(app, self.name(), chat, root)?,
            (known, _) => known,
        };
        let marked = out.text.strip_prefix(&self.mark);
        let post = Post {
            chat,
            text: marked.unwrap_or(&out.text),
            html: marked.is_some(),
            reply_to: root,
            topic,
            attached: self.is_assist(app, out)?,
        };
        self.send_message(app, post).await
    }

    /// The direct chat with a user has the user's id.
    async fn direct(&self, _app: &SharedApp, _space: &str, user: &str) -> Result<Option<String>> {
        Ok(Some(user.to_string()))
    }

    fn caps(&self) -> Value {
        json!({"edit": true, "reactions": true, "attachments_in": false, "attachments_out": false, "typing": true})
    }

    fn places(&self, app: &SharedApp) -> Vec<modes::Place> {
        let known = lock(&self.link).groups.clone();
        let mut out = vec![];
        for (&chat, space) in &self.groups {
            let group = known.get(&chat).cloned().unwrap_or_default();
            let place = modes::Place {
                block: self.name().into(),
                space: space.clone(),
                channel: chat.to_string(),
                name: if group.title.is_empty() { chat.to_string() } else { group.title },
                kind: "group".into(),
                ..modes::Place::default()
            };
            for (topic, name) in inbound::topics(app, self.name(), chat).unwrap_or_default() {
                let channel = format!("{chat}:{topic}");
                let parent = Some(place.channel.clone());
                out.push(modes::Place { channel, parent, name, kind: "topic".into(), ..place.clone() });
            }
            out.push(place);
        }
        out.sort_by(|a, b| (&a.space, &a.channel).cmp(&(&b.space, &b.channel)));
        out
    }

    fn is_channel(&self, channel: &str) -> bool {
        CHAT_ID.is_match(channel)
    }

    fn sign(&self, name: &str, text: &str) -> String {
        if self.persona_prefix {
            format!("{}{}\n{text}", self.mark, name.replace(['\n', '\r'], " "))
        } else {
            text.into()
        }
    }

    fn split(&self, text: &str) -> Vec<String> {
        match text.strip_prefix(&self.mark).and_then(|signed| signed.split_once('\n')) {
            Some((name, body)) => {
                html_chunks(name, body, PLATFORM.max_text).into_iter().map(|c| format!("{}{c}", self.mark)).collect()
            }
            None => chat::split(text, PLATFORM.max_text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_text_is_cut_between_entities() {
        let chunks = html_chunks("A&B", &"&".repeat(3000), 4096);
        assert!(chunks[0].starts_with("<b>A&amp;B</b>\n&amp;"));
        assert!(chunks.iter().all(|c| c.chars().count() <= 4096 && c.ends_with("&amp;")));
        assert_eq!(chunks.concat().matches("&amp;").count(), 3001);
        assert!(chunks[1..].iter().all(|c| !c.contains("<b>") && c.starts_with("&amp;")));
    }

    #[test]
    fn chunks_prefer_boundaries_and_lose_nothing() {
        let words = "word \u{1F600}<x> ".repeat(900);
        let chunks = html_chunks("n", words.trim(), 4096);
        assert!(chunks.len() > 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4096 && (c.ends_with("&gt;") || c.ends_with("word"))));
        let joined = chunks.join(" ").replace("<b>n</b>\n", "");
        assert_eq!(joined, escape(words.trim()));
        assert_eq!(html_chunks("n", "  hi \n", 4096), ["<b>n</b>\n  hi \n"]);
        assert!(html_chunks("n", " \n ", 4096).is_empty());
    }

    #[test]
    fn ids_are_checked() {
        assert_eq!(message_id("12").unwrap(), 12);
        for bad in ["", "-1", "0", "x1"] {
            assert!(message_id(bad).is_err(), "{bad}");
        }
    }
}
