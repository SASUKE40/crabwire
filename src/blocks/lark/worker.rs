//! Background work: learning who the bot is, and handling queued events in order.

use super::{
    Credentials, Lark, SEEN_CHATS, SeenChat,
    messages::{self, Incoming},
};
use crate::{
    Result,
    app::SharedApp,
    bus::Event,
    core::chat::{self, Message, Outbound, Space, Transport},
};
use reqwest::Method;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::{
    broadcast::{Receiver, error::RecvError},
    mpsc,
};

const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(60)];
/// Attempts at one event before the ones after it get their turn.
const ATTEMPTS: u32 = 3;
const FOREVER: Duration = Duration::from_secs(365 * 86_400);

/// Keeps the bot identity current for as long as the application runs.
pub(super) async fn connect(block: Arc<Lark>, app: SharedApp) {
    let mut changes = app.bus.subscribe();
    let mut backoff = BACKOFF[0];
    let minutes = block.cfg.raw["refresh_minutes"].as_f64().unwrap_or(30.0).clamp(1.0, 1440.0);
    let refresh = Duration::from_secs_f64(minutes * 60.0);
    loop {
        let credentials = block.credentials(&app);
        let mut pause = FOREVER;
        if credentials.is_some() {
            let found = block.identify(&app).await;
            block.live().connected = found.is_ok();
            pause = match found {
                Ok(bot) => {
                    block.bot.send_replace(Some(bot));
                    backoff = BACKOFF[0];
                    refresh
                }
                Err(e) => {
                    tracing::warn!(block = block.cfg.name, "not connected, trying again in {backoff:?}: {e}");
                    let doubled = (backoff * 2).min(BACKOFF[1]);
                    std::mem::replace(&mut backoff, doubled)
                }
            };
        }
        if let Err(e) = messages::prune(&app) {
            tracing::warn!(block = block.cfg.name, "old messages not removed: {e}");
        }
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = block.other_credentials(&app, credentials.as_ref(), &mut changes) => {
                block.bot.send_replace(None);
                let mut live = block.live();
                (live.connected, live.refused, live.access) = (false, false, None);
                backoff = BACKOFF[0];
            }
        }
    }
}

pub(super) async fn handle(block: Arc<Lark>, app: SharedApp, mut events: mpsc::Receiver<Value>) {
    let mut bot = block.bot.subscribe();
    while let Some(event) = events.recv().await {
        // Without its id a mention cannot be told from other text. Meanwhile the queue fills and Lark waits.
        let Ok(Some(bot)) = bot.wait_for(Option::is_some).await.map(|b| b.clone()) else { return };
        let mut attempt = 1;
        while let Err(e) = block.take(&app, &event["event"], &bot.open_id).await {
            if attempt == ATTEMPTS {
                tracing::error!(block = block.cfg.name, "a message was skipped after {ATTEMPTS} attempts: {e}");
                break;
            }
            tokio::time::sleep(BACKOFF[0] * attempt).await;
            attempt += 1;
        }
    }
}

impl Lark {
    /// Resolves when other credentials are in use, or the same ones were saved again.
    async fn other_credentials(&self, app: &SharedApp, used: Option<&Credentials>, changes: &mut Receiver<Event>) {
        while self.credentials(app).as_ref() == used {
            loop {
                tokio::select! {
                    () = self.renewed.notified() => return,
                    event = changes.recv() => match event {
                        Ok(Event::Changed { topic: "tokens" }) | Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return std::future::pending().await,
                        Ok(_) => {}
                    },
                }
            }
        }
    }

    async fn take(&self, app: &SharedApp, event: &Value, bot: &str) -> Result<()> {
        let Some(m) = messages::read(event, bot) else { return Ok(()) };
        self.note_chat(app, &m)?;
        let space = if m.direct { self.direct_space() } else { self.space_of(&m.seen.chat) };
        let Some(space) = space else { return Ok(()) };
        messages::note(app, &self.cfg.name, &m.seen)?;
        let thread = m.seen.thread.as_ref().map(|_| m.seen.root.clone());
        let chat_kind = if m.direct {
            "dm"
        } else if m.mentioned {
            "mention"
        } else if self.answers(app, space, &m, thread.as_deref())? {
            "reply"
        } else {
            "listen"
        };
        let message = Message {
            block: self.cfg.name.clone(),
            space: space.label.clone(),
            channel: m.seen.chat.clone(),
            thread: thread.clone(),
            message_id: m.seen.id.clone(),
            user: m.user,
            text: m.text,
            chat_kind: chat_kind.into(),
            addressed: chat_kind != "listen",
            reply_to: m.reply_to,
            at: m.at,
            ..Message::default()
        };
        let outcome = chat::handle(app, &self.platform(), space, message).await?;
        if outcome.acknowledge {
            let path = format!("im/v1/messages/{}/reactions", m.seen.id);
            let body = json!({"reaction_type": {"emoji_type": "OK"}});
            if let Err(e) = self.call(app, Method::POST, &path, Some(&body)).await {
                tracing::debug!(block = self.cfg.name, "reaction not sent: {e}");
            }
        }
        if let Some(text) = outcome.notice {
            let out = Outbound {
                space: space.label.clone(),
                channel: m.seen.chat.clone(),
                thread,
                reply_to: Some(m.seen.id.clone()),
                text,
                ..Outbound::default()
            };
            // The message itself has been handled, so a failure here must not bring it back.
            match Transport::post(self, app, &out).await {
                Ok(id) => {
                    let (block, chat, root) = (&self.cfg.name, &m.seen.chat, &m.seen.root);
                    chat::record_post(app, block, &space.label, chat, Some(root), &id, None, None)?;
                }
                Err(e) => tracing::warn!(block = self.cfg.name, "answer to a command not sent: {e}"),
            }
        }
        Ok(())
    }

    fn note_chat(&self, app: &SharedApp, m: &Incoming) -> Result<()> {
        let owner = m.direct && self.spaces.iter().any(|s| s.owner_ids.contains(&m.user));
        let chat = SeenChat {
            id: m.seen.chat.clone(),
            kind: if m.direct { "p2p" } else { "group" }.into(),
            user_id: m.direct.then(|| m.user.clone()),
        };
        self.remember(app, |memory| {
            if owner {
                memory.dms.insert(m.user.clone(), chat.id.clone());
            }
            memory.seen_chats.retain(|c| c.id != chat.id);
            memory.seen_chats.push_front(chat);
            memory.seen_chats.truncate(SEEN_CHATS);
        })
    }

    /// True for a reply to the bot, or a message in a thread it wrote in.
    fn answers(&self, app: &SharedApp, space: &Space, m: &Incoming, thread: Option<&str>) -> Result<bool> {
        let (block, space, chat) = (self.cfg.name.as_str(), space.label.as_str(), m.seen.chat.as_str());
        if let Some(id) = &m.reply_to
            && chat::find_post(app, block, space, chat, id)?.is_some()
        {
            return Ok(true);
        }
        // Whoever names a thread for a post may use its own id or its first message.
        for thread in thread.into_iter().chain(m.seen.thread.as_deref()) {
            if chat::last_post(app, block, space, chat, thread)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
