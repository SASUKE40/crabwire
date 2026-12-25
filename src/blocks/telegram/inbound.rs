//! From a Bot API message to a `core::chat` message.

use super::{Bot, Telegram};
use crate::{
    Result,
    app::SharedApp,
    core::chat::{self, Message, Outcome, Platform},
    util,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{ops::Range, sync::Arc};

/// Chats kept for `setup.seen_chats`.
const SEEN: usize = 20;
const TOPIC_NAME_MAX: usize = 128;

pub const PLATFORM: Platform = Platform {
    title: "Telegram",
    dm: true,
    groups: true,
    threads: true,
    mentions: true,
    native_commands: Some("telegram"),
    owner_only: false,
    persona: false,
    max_text: 4096,
};

/// Where a message came from, for what is sent back.
#[derive(Debug, Clone)]
pub struct Place {
    pub chat: i64,
    pub message: i64,
    pub topic: Option<i64>,
}

/// First and last name.
pub fn full_name(user: &Value) -> Option<String> {
    let parts = ["first_name", "last_name"].into_iter().filter_map(|k| user[k].as_str());
    let name = parts.flat_map(str::split_whitespace).collect::<Vec<_>>().join(" ");
    (!name.is_empty()).then_some(name)
}

/// Forum topic of a message. Replies outside forums carry a thread id as well, and topic 1 is the group itself.
fn topic_of(m: &Value) -> Option<i64> {
    m["message_thread_id"].as_i64().filter(|id| *id > 1 && m["is_topic_message"] == true)
}

/// Id of the message this one answers. In a forum every message "answers" the one that opened its topic.
fn reply_to(m: &Value) -> Option<i64> {
    let replied = &m["reply_to_message"];
    let id = replied["message_id"].as_i64()?;
    let opens_topic = replied["forum_topic_created"].is_object() || (topic_of(m) == Some(id));
    (!opens_topic).then_some(id)
}

/// Byte range of a span given in UTF-16 units.
fn utf16_range(text: &str, offset: usize, length: usize) -> Option<Range<usize>> {
    let mut units = 0;
    let (mut start, mut end) = (None, None);
    for (at, c) in text.char_indices().chain([(text.len(), '\0')]) {
        if units == offset {
            start = Some(at);
        }
        if units == offset + length {
            end = Some(at);
        }
        units += c.len_utf16();
    }
    Some(start?..end?)
}

/// `/command[@bot]` at the start, and what follows it.
fn slash(text: &str) -> Option<(&str, Option<&str>, &str)> {
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let word = text[..end].strip_prefix('/')?;
    let (command, handle) = word.split_once('@').map_or((word, None), |(c, h)| (c, Some(h)));
    let plain = (1..=32).contains(&command.len()) && command.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    plain.then_some((command, handle, &text[end..]))
}

/// Text without the part that names the bot, and whether a part did.
fn address(text: &str, entities: &Value, bot: &Bot) -> (String, bool) {
    if let Some((command, handle, rest)) = slash(text) {
        let ours = handle.is_some_and(|h| h.eq_ignore_ascii_case(&bot.username));
        if command.eq_ignore_ascii_case("crabwire") && (ours || handle.is_none()) {
            return (rest.trim_start().into(), true);
        }
        if ours {
            return (format!("/{command}{rest}"), true);
        }
    }
    let mut named = false;
    let mut out = text;
    for entity in entities.as_array().into_iter().flatten() {
        let number = |key: &str| entity[key].as_u64().and_then(|n| usize::try_from(n).ok());
        let Some(span) = number("offset").zip(number("length")).and_then(|(o, l)| utf16_range(text, o, l)) else {
            continue;
        };
        let ours = match entity["type"].as_str() {
            Some("mention") => {
                text[span.clone()].strip_prefix('@').is_some_and(|name| name.eq_ignore_ascii_case(&bot.username))
            }
            Some("text_mention") => entity["user"]["id"] == bot.id,
            _ => false,
        };
        if ours {
            named = true;
            if text[..span.start].trim().is_empty() {
                out = text[span.end..].trim_start();
            }
        }
    }
    (out.into(), named)
}

/// Link to a message. Only supergroups have one.
fn permalink(kind: &str, chat: i64, message: i64) -> Option<String> {
    let id = chat.to_string();
    let id = id.strip_prefix("-100").filter(|_| kind == "supergroup")?;
    Some(format!("https://t.me/c/{id}/{message}"))
}

impl Telegram {
    /// Handles one message. An error leaves it to be fetched again.
    pub(super) async fn receive(self: &Arc<Self>, app: &SharedApp, bot: &Bot, m: &Value) -> Result<()> {
        let (from, kind) = (&m["from"], m["chat"]["type"].as_str().unwrap_or_default());
        let ids = (from["id"].as_i64(), m["chat"]["id"].as_i64(), m["message_id"].as_i64());
        let (Some(user), Some(chat), Some(message)) = ids else { return Ok(()) };
        let private = kind == "private";
        if user == bot.id || !matches!(kind, "private" | "group" | "supergroup") || (private && chat != user) {
            return Ok(());
        }
        let place = Place { chat, message, topic: topic_of(m) };
        let name = full_name(from).or_else(|| from["username"].as_str().map(str::to_string));
        let name = name.unwrap_or_else(|| user.to_string());
        let title = if private { name.clone() } else { m["chat"]["title"].as_str().unwrap_or_default().to_string() };
        let label = if private { Some(&self.dm_space) } else { self.groups.get(&chat) };
        if private || label.is_none() {
            note_seen(app, self.name(), chat, &title, kind)?;
        }
        note_topic(app, self.name(), &place, topic_name(m))?;
        let Some(space) = label.and_then(|l| self.space(l)) else { return Ok(()) };
        let (text, entities) = match (m["text"].as_str(), m["caption"].as_str()) {
            (Some(text), _) => (text, &m["entities"]),
            (None, Some(caption)) => (caption, &m["caption_entities"]),
            _ => return Ok(()),
        };

        let forwarded = m["forward_origin"].is_object() || !m["forward_date"].is_null();
        let (text, named) = if forwarded { (text.to_string(), false) } else { address(text, entities, bot) };
        let answers_bot = reply_to(m).is_some() && m["reply_to_message"]["from"]["id"] == bot.id;
        let chat_kind = match () {
            () if private => "dm",
            () if named => "mention",
            () if answers_bot => "reply",
            () => "listen",
        };
        let data = match place.topic {
            Some(topic) => {
                json!({"scope": topic.to_string(), "scope_name": stored_topic_name(app, self.name(), chat, topic)?})
            }
            None => json!({}),
        };
        let message = Message {
            block: self.name().into(),
            space: space.label.clone(),
            channel: chat.to_string(),
            channel_name: (!private && !title.is_empty()).then_some(title),
            message_id: message.to_string(),
            user: user.to_string(),
            user_name: name,
            is_bot: from["is_bot"] == true,
            text,
            chat_kind: chat_kind.into(),
            addressed: private || named || answers_bot,
            forwarded,
            reply_to: reply_to(m).map(|id| id.to_string()),
            link: permalink(kind, chat, message),
            at: m["date"].as_f64().unwrap_or_default(),
            data,
            ..Message::default()
        };
        let outcome = chat::handle(app, &PLATFORM, space, message).await?;
        self.respond(app, outcome, space.label.clone(), place);
        Ok(())
    }

    /// Reaction, notice and typing indicator. None of them may hold up the next message.
    fn respond(self: &Arc<Self>, app: &SharedApp, outcome: Outcome, space: String, place: Place) {
        if outcome.result == "routed"
            && !outcome.away
            && let Some(handle) = &outcome.conversation
        {
            self.start_typing(app, handle.clone(), &place);
        }
        if !outcome.acknowledge && outcome.notice.is_none() {
            return;
        }
        let (me, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            if outcome.acknowledge {
                me.acknowledge(&app, &place).await;
            }
            if let Some(notice) = outcome.notice
                && let Err(e) = me.answer(&app, &space, &place, &notice).await
            {
                tracing::debug!(block = me.name(), "notice not posted: {e}");
            }
        });
    }
}

// ---- Chats and topics ----

fn note_seen(app: &SharedApp, block: &str, chat: i64, title: &str, kind: &str) -> Result<()> {
    app.store.tx(|c| {
        let title = util::clip(title, 128);
        c.execute(
            "INSERT OR REPLACE INTO telegram_seen VALUES (?1,?2,?3,?4,?5)",
            params![block, chat, title, kind, util::now()],
        )?;
        c.execute(
            "DELETE FROM telegram_seen WHERE block=?1 AND chat NOT IN
             (SELECT chat FROM telegram_seen WHERE block=?1 ORDER BY at DESC LIMIT ?2)",
            params![block, SEEN],
        )?;
        Ok(())
    })
}

/// The last chats that wrote to the bot, newest first: `(id, title, type)`.
pub fn seen_chats(app: &SharedApp, block: &str) -> Result<Vec<(i64, String, String)>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT chat, title, type FROM telegram_seen WHERE block=?1 ORDER BY at DESC")?;
        let rows = q.query_map([block], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Name that a message gives its topic, or that the message it answers gave it.
fn topic_name(m: &Value) -> Option<String> {
    let sources = [&m["forum_topic_edited"], &m["forum_topic_created"], &m["reply_to_message"]["forum_topic_created"]];
    let name = sources.into_iter().find_map(|s| s["name"].as_str())?;
    Some(name.chars().filter(|c| !c.is_control()).take(TOPIC_NAME_MAX).collect())
}

/// Remembers the topic of a message, and the topic's name when the message tells it.
fn note_topic(app: &SharedApp, block: &str, place: &Place, name: Option<String>) -> Result<()> {
    let Some(topic) = place.topic else { return Ok(()) };
    app.store.tx(|c| {
        let now = util::now();
        c.execute(
            "INSERT OR REPLACE INTO telegram_topic_messages VALUES (?1,?2,?3,?4,?5)",
            params![block, place.chat, place.message, topic, now],
        )?;
        c.execute(
            "UPDATE telegram_topics SET at=?4 WHERE block=?1 AND chat=?2 AND topic=?3",
            params![block, place.chat, topic, now],
        )?;
        if let Some(name) = name {
            let sql = "INSERT OR REPLACE INTO telegram_topics VALUES (?1,?2,?3,?4,?5)";
            c.execute(sql, params![block, place.chat, topic, name, now])?;
        }
        Ok(())
    })
}

pub fn note_own_message(app: &SharedApp, block: &str, place: &Place) -> Result<()> {
    note_topic(app, block, place, None)
}

/// Topic of a message seen or sent in the last 14 days.
pub fn topic_of_message(app: &SharedApp, block: &str, chat: i64, message: i64) -> Result<Option<i64>> {
    app.store.with(|c| {
        let sql = "SELECT topic FROM telegram_topic_messages WHERE block=?1 AND chat=?2 AND message=?3";
        Ok(c.query_row(sql, params![block, chat, message], |r| r.get(0)).optional()?)
    })
}

fn stored_topic_name(app: &SharedApp, block: &str, chat: i64, topic: i64) -> Result<Option<String>> {
    app.store.with(|c| {
        let sql = "SELECT name FROM telegram_topics WHERE block=?1 AND chat=?2 AND topic=?3";
        Ok(c.query_row(sql, params![block, chat, topic], |r| r.get(0)).optional()?)
    })
}

/// Known topics of a group: `(id, name)`.
pub fn topics(app: &SharedApp, block: &str, chat: i64) -> Result<Vec<(i64, String)>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT topic, name FROM telegram_topics WHERE block=?1 AND chat=?2 ORDER BY topic")?;
        let rows = q.query_map(params![block, chat], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot() -> Bot {
        Bot { id: 7, username: "crabwire_bot".into(), name: "crabwire".into(), privacy_mode: false }
    }

    fn addressed(text: &str, entities: Value) -> (String, bool) {
        address(text, &entities, &bot())
    }

    #[test]
    fn commands_that_name_the_bot() {
        let none = || json!([]);
        assert_eq!(addressed("/crabwire  check this", none()), ("check this".into(), true));
        assert_eq!(addressed("/CrabWire@crabwire_Bot check", none()), ("check".into(), true));
        assert_eq!(addressed("/use@crabwire_bot codex", none()), ("/use codex".into(), true));
        assert_eq!(addressed("/deploy@CRABWIRE_BOT\nnow", none()), ("/deploy\nnow".into(), true));
        for text in [
            "/crabwire@OtherBot x",
            "/use@other codex",
            "/use codex",
            "/crabwirex y",
            "//crabwire x",
            "@crabwire_bot hi",
            "x /crabwire",
        ] {
            assert_eq!(addressed(text, none()), (text.into(), false), "{text}");
        }
    }

    #[test]
    fn mentions_count_in_utf16_units() {
        let mention = |offset, length| json!([{"type": "mention", "offset": offset, "length": length}]);
        assert_eq!(addressed("@crabwire_Bot hi", mention(0, 13)), ("hi".into(), true));
        // The emoji takes two units.
        assert_eq!(
            addressed("\u{1F600} @crabwire_bot hi", mention(3, 13)),
            ("\u{1F600} @crabwire_bot hi".into(), true)
        );
        assert_eq!(
            addressed("\u{1F600} @crabwire_bot hi", mention(1, 13)),
            ("\u{1F600} @crabwire_bot hi".into(), false)
        );
        assert!(!addressed("@crabwire_bots hi", mention(0, 14)).1);
        assert!(!addressed("@crabwire_bot", mention(0, 900)).1);
        let by_id = |id: i64| json!([{"type": "text_mention", "offset": 0, "length": 8, "user": {"id": id}}]);
        assert_eq!(addressed("crabwire hi", by_id(7)), ("hi".into(), true));
        assert_eq!(addressed("crabwire hi", by_id(8)), ("crabwire hi".into(), false));
    }

    #[test]
    fn topics_and_replies() {
        let m = json!({"message_thread_id": 5, "is_topic_message": true,
                       "reply_to_message": {"message_id": 5, "forum_topic_created": {"name": "Builds"}}});
        assert_eq!((topic_of(&m), reply_to(&m), topic_name(&m)), (Some(5), None, Some("Builds".into())));
        let m = json!({"message_thread_id": 5, "is_topic_message": true, "reply_to_message": {"message_id": 9}});
        assert_eq!((topic_of(&m), reply_to(&m)), (Some(5), Some(9)));
        assert_eq!(topic_of(&json!({"message_thread_id": 5})), None);
        assert_eq!(topic_of(&json!({"message_thread_id": 1, "is_topic_message": true})), None);
    }

    #[test]
    fn links_exist_for_supergroups() {
        assert_eq!(permalink("supergroup", -1001234, 9).as_deref(), Some("https://t.me/c/1234/9"));
        assert_eq!(permalink("group", -1234, 9), None);
        assert_eq!(permalink("private", 1234, 9), None);
    }
}
