//! What dots answer in Slack. Messages in channels come from the Slack block through the core; direct messages are read
//! here. An answer is stored as an item with its timestamp, and that item is what keeps it from counting twice.

use super::{
    Dots, Sent, sends,
    web::{Trouble, Web, Workspace},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        chat::{Consumer, Message},
        conversations, inbox,
        messaging::{self, BlockReply},
        notices,
    },
    types::*,
    util,
};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::time::Instant;

/// Kinds of Slack messages that carry an answer; a plain message has none.
const SUBTYPES: [&str; 2] = ["bot_message", "thread_broadcast"];

/// One message of a dot.
#[derive(Debug, Clone, Default)]
pub(super) struct Said {
    pub space: String,
    pub channel: String,
    /// User id or bot id.
    pub user: String,
    pub bot: Option<String>,
    pub ts: String,
    /// First message of the thread it is in.
    pub thread: Option<String>,
    pub text: String,
}

/// Seconds and microseconds, which a float would not keep apart.
fn order(ts: &str) -> (u64, u64) {
    let (seconds, rest) = ts.split_once('.').unwrap_or((ts, "0"));
    (seconds.parse().unwrap_or(0), rest.parse().unwrap_or(0))
}

/// A dot as an answer names it.
struct Speaker {
    user: String,
    slug: String,
    name: String,
}

fn plain(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").trim().to_string()
}

fn is_slack(app: &SharedApp, block: &str) -> bool {
    app.block(block).is_ok_and(|b| b.cfg().kind == "slack")
}

#[async_trait::async_trait]
impl Consumer for Dots {
    fn awaits(&self, app: &SharedApp, block: &str, space: &str, channel: &str, user: &str) -> Result<bool> {
        let said = Said { space: space.into(), channel: channel.into(), user: user.into(), ..Said::default() };
        Ok(is_slack(app, block) && self.concerns(app, &said)?.is_some())
    }

    async fn take(&self, app: &SharedApp, msg: &Message) -> Result<bool> {
        if !is_slack(app, &msg.block) {
            return Ok(false);
        }
        let said = Said {
            space: msg.space.clone(),
            channel: msg.channel.clone(),
            user: msg.user.clone(),
            bot: msg.data["bot_id"].as_str().map(Into::into),
            ts: msg.message_id.clone(),
            thread: msg.thread.clone(),
            text: msg.text.clone(),
        };
        let is_answer = msg.data["subtype"].as_str().is_none_or(|s| SUBTYPES.contains(&s));
        self.hear(app, said, is_answer).await
    }
}

impl Dots {
    /// True when the message is one of a dot in a channel of ours, answer or not.
    pub(super) async fn hear(&self, app: &SharedApp, said: Said, is_answer: bool) -> Result<bool> {
        let Some((speaker, here)) = self.concerns(app, &said)? else { return Ok(false) };
        if is_answer && !said.text.trim().is_empty() {
            let _one = self.storing.lock().await;
            if let Some(sent) = self.asked(app, &said, &speaker, here)? {
                self.store(app, &sent, &said, &speaker).await?;
            }
        }
        Ok(true)
    }

    /// The dot that speaks and our messages to that channel, when it is a channel of ours.
    fn concerns(&self, app: &SharedApp, said: &Said) -> Result<Option<(Speaker, Vec<Sent>)>> {
        let Some(speaker) = self.speaker(app, said)? else { return Ok(None) };
        let args: [&(dyn rusqlite::ToSql + Sync); 2] = [&said.space, &said.channel];
        let here = sends(app, &self.cfg.name, "space=?2 AND channel=?3", &args)?;
        let seen = self.seen();
        let is_relay = seen.workspace == said.space && seen.channel.as_ref() == Some(&said.channel);
        Ok((is_relay || !here.is_empty()).then_some((speaker, here)))
    }

    /// The dot behind a user id or bot id. Dots of earlier messages stay known, also in mailbox mode.
    fn speaker(&self, app: &SharedApp, said: &Said) -> Result<Option<Speaker>> {
        let ids = |id: &str| id == said.user || Some(id) == said.bot.as_deref();
        let seen = self.seen();
        let found = seen.found.iter().filter(|_| seen.workspace == said.space);
        let user = found.clone().find(|f| ids(&f.user) || f.bot.as_deref().is_some_and(ids)).map(|f| f.user.clone());
        let user = user.unwrap_or_else(|| said.user.clone());
        if let Some(dot) = self.discovered().into_iter().find(|d| d.id == user && seen.workspace == said.space) {
            return Ok(Some(Speaker { user, slug: dot.slug, name: dot.name }));
        }
        let args: [&(dyn rusqlite::ToSql + Sync); 2] = [&said.space, &user];
        let earlier = sends(app, &self.cfg.name, "space=?2 AND dot=?3", &args)?.into_iter().next();
        Ok(earlier.map(|s| Speaker { user, slug: s.slug, name: s.name }))
    }

    /// The message that is answered: the first one of the thread, else the newest earlier one to this dot.
    fn asked(&self, app: &SharedApp, said: &Said, speaker: &Speaker, here: Vec<Sent>) -> Result<Option<Sent>> {
        let before = |s: &Sent, ts: &str| match &s.ts {
            Some(own) => order(own) < order(ts),
            None => s.sent_at < order(ts).0 as f64 + 1.0,
        };
        let Some(root) = said.thread.as_deref().filter(|t| *t != said.ts) else {
            return Ok(here.into_iter().find(|s| s.dot == speaker.user && before(s, &said.ts)));
        };
        if let Some(sent) = here.iter().find(|s| s.ts.as_deref() == Some(root)) {
            return Ok(Some(sent.clone()));
        }
        // A post that waited for the owner has no timestamp here until its first answer.
        let approved = here.into_iter().find(|s| s.ts.is_none() && s.dot == speaker.user && before(s, root));
        let Some(mut sent) = approved else { return Ok(None) };
        sent.ts = Some(root.into());
        sent.permalink = self.seen().permalink(&sent.channel, root);
        app.store.with(|c| {
            let sql = "UPDATE dot_sends SET ts=?2, permalink=?3 WHERE handle=?1";
            Ok(c.execute(sql, rusqlite::params![sent.handle, sent.ts, sent.permalink]).map(drop)?)
        })?;
        Ok(Some(sent))
    }

    async fn store(&self, app: &SharedApp, sent: &Sent, said: &Said, speaker: &Speaker) -> Result<()> {
        if conversations::get(app, &sent.handle)?.is_none() {
            return Ok(());
        }
        let items = inbox::items_of(app, std::slice::from_ref(&sent.handle), 0, 10_000)?;
        let last = items.iter().filter_map(|i| i["from"]["ts"].as_str()).map(order).max();
        if last.is_some_and(|last| order(&said.ts) <= last) {
            return Ok(());
        }
        let reply = BlockReply {
            handle: sent.handle.clone(),
            text: plain(&said.text),
            final_: true,
            trust: Some(Trust::Agent),
            from: json!({
                "kind": super::KIND, "dot": speaker.slug, "user": speaker.user, "name": speaker.name,
                "workspace": said.space, "ts": said.ts, "thread_ts": said.thread, "mode": sent.mode,
            }),
            ..Default::default()
        };
        let notice = format!("dots:reply:{}", sent.handle);
        if let Err(e) = messaging::block_reply(app, reply).await {
            let text = format!("An answer of the dot {} for {} could not be passed on.", speaker.slug, sent.handle);
            notices::raise(app, &notice, &text, json!({"conversation": sent.handle}));
            return Err(e);
        }
        notices::clear(app, &notice);
        app.store.with(|c| {
            let sql = "UPDATE dot_sends SET answered_at=?2 WHERE handle=?1";
            Ok(c.execute(sql, rusqlite::params![sent.handle, util::now()]).map(drop)?)
        })
    }
}

// ---- Direct messages ----

/// Reads the conversations of recent messages until their time is over.
pub(super) async fn run(block: Arc<Dots>, app: SharedApp) {
    let mut paused = HashMap::new();
    loop {
        tokio::time::sleep(block.settings.poll).await;
        if let Err(e) = block.poll(&app, &mut paused).await {
            tracing::warn!("answers of dots: {e}");
        }
    }
}

impl Dots {
    /// One round. `paused` holds the accounts Slack asked to wait, by workspace and identity.
    pub(super) async fn poll(&self, app: &SharedApp, paused: &mut HashMap<(String, bool), Instant>) -> Result<()> {
        for sent in sends(app, &self.cfg.name, "poll_until>?2", &[&util::now()])? {
            let account = (sent.space.clone(), sent.as_owner);
            if paused.get(&account).is_some_and(|until| *until > Instant::now()) {
                continue;
            }
            match self.read(app, &sent).await {
                Ok(()) => {}
                Err(Missed::Slack(e)) => {
                    if let Some(seconds) = e.pause() {
                        let pause = std::time::Duration::from_secs_f64(seconds.clamp(1.0, 3600.0));
                        paused.insert(account, Instant::now() + pause);
                    }
                    tracing::debug!(handle = sent.handle, "answers of a dot not read: {}", e.message());
                }
                // One message must not keep the others from being read.
                Err(Missed::Here(e)) => tracing::warn!(handle = sent.handle, "answer of a dot not stored: {e}"),
            }
        }
        Ok(())
    }

    async fn read(&self, app: &SharedApp, sent: &Sent) -> Result<(), Missed> {
        let Some(ws) = Workspace::named(app, Some(&sent.slack), Some(&sent.space)) else { return Ok(()) };
        // The owner's own DM is closed to the bot, and the group DM and the relay channel are the bot's.
        let client = if sent.mode == "dm" { ws.as_owner(app, &self.cfg) } else { ws.as_bot(app, &self.cfg) };
        let Some(client) = client else { return Ok(()) };
        let since = sent.ts.clone().unwrap_or_else(|| format!("{:.6}", sent.sent_at));
        let mut messages =
            messages(&client, "conversations.history", &[("channel", &sent.channel), ("oldest", &since)]).await?;
        if let Some(ts) = &sent.ts {
            messages.extend(
                self::messages(&client, "conversations.replies", &[("channel", &sent.channel), ("ts", ts)]).await?,
            );
        }
        messages.sort_by_key(|m| order(m["ts"].as_str().unwrap_or_default()));
        for m in &messages {
            let said = Said {
                space: sent.space.clone(),
                channel: sent.channel.clone(),
                user: m["user"].as_str().or(m["bot_id"].as_str()).unwrap_or_default().into(),
                bot: m["bot_id"].as_str().map(Into::into),
                ts: m["ts"].as_str().unwrap_or_default().into(),
                thread: m["thread_ts"].as_str().map(Into::into),
                text: text_of(m),
            };
            let is_answer = m["subtype"].as_str().is_none_or(|s| SUBTYPES.contains(&s));
            self.hear(app, said, is_answer).await.map_err(Missed::Here)?;
        }
        Ok(())
    }
}

/// Why answers were not read.
enum Missed {
    Slack(Trouble),
    Here(Error),
}
impl From<Trouble> for Missed {
    fn from(e: Trouble) -> Self {
        Self::Slack(e)
    }
}

async fn messages(client: &Web, method: &str, args: &[(&str, &str)]) -> Result<Vec<Value>, Trouble> {
    client.list(method, "messages", args).await
}

/// Text of a message, or of its attachments when it has none itself.
fn text_of(m: &Value) -> String {
    let own = m["text"].as_str().unwrap_or_default();
    if !own.trim().is_empty() {
        return own.into();
    }
    let parts = m["attachments"].as_array().into_iter().flatten();
    let texts = parts.filter_map(|a| a["text"].as_str().or(a["fallback"].as_str()));
    texts.collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_keep_their_order() {
        assert!(order("1700000000.000200") < order("1700000000.000201"));
        assert!(order("1700000000.999999") < order("1700000001.000000"));
        assert_eq!(order("junk"), (0, 0));
    }

    #[test]
    fn texts() {
        assert_eq!(text_of(&json!({"text": " ", "attachments": [{"text": "a"}, {"fallback": "b"}]})), "a\nb");
        assert_eq!(plain("a &lt;b&gt; &amp;lt; "), "a <b> &lt;");
    }
}
