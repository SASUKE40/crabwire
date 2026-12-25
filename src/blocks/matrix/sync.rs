//! The sync loop: signing in, invitations, and passing room messages to the chat layer.

use super::{
    Matrix, TITLE, USER,
    api::{self, Api},
    events::{self, Incoming},
    rooms::{Invite, Members},
};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{
        chat::{self, Message, Space, Transport},
        notices,
    },
    util,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub(super) const ENCRYPTED: &str = "Create the Matrix room with encryption off to use crabwire.";

const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(60)];
/// Attempts at one message before the ones after it get their turn.
const ATTEMPTS: u32 = 3;
/// Strangers can invite the bot as often as they like.
const MAX_INVITES: usize = 200;
const ACK: &str = "👀";

/// Runs for as long as the application.
pub(super) async fn run(block: Arc<Matrix>, app: SharedApp) {
    let mut changes = app.bus.subscribe();
    let mut backoff = BACKOFF[0];
    loop {
        let token = chat::bot_token(&app, &block.cfg).map(|t| t.value);
        let api = match block.usable(&app, token.as_deref()) {
            Ok(true) => block.api(&app),
            Ok(false) => {
                block.live().connected = false;
                block.other_token(&app, token.as_deref(), &mut changes).await;
                continue;
            }
            Err(e) => Err(e),
        };
        let ended = async {
            let Err(e) = block.session(&app, api?, &mut backoff).await;
            Err::<(), _>(e)
        };
        tokio::select! {
            Err(e) = ended => {
                block.live().connected = false;
                if chat::token_is_rejected(&app, &block.cfg).unwrap_or(false) {
                    continue;
                }
                block.health.failed(&app, &block.cfg.name, TITLE);
                tracing::warn!(block = block.cfg.name, "sync stopped, trying again in {backoff:?}: {e}");
            }
            () = block.other_token(&app, token.as_deref(), &mut changes) => {
                backoff = BACKOFF[0];
                continue;
            }
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(BACKOFF[1]),
            () = block.other_token(&app, token.as_deref(), &mut changes) => backoff = BACKOFF[0],
        }
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

impl Matrix {
    /// False while there is no token to connect with.
    fn usable(&self, app: &SharedApp, token: Option<&str>) -> Result<bool> {
        let Some(token) = token else { return Ok(false) };
        if !api::is_token(token) {
            chat::reject_token(app, &self.cfg, token)?;
        }
        Ok(!chat::token_is_rejected(app, &self.cfg)?)
    }

    /// Resolves when the block should connect with another token, or with the same one once more.
    async fn other_token(&self, app: &SharedApp, token: Option<&str>, changes: &mut Receiver<Event>) {
        loop {
            tokio::select! {
                () = self.renewed.notified() => return,
                event = changes.recv() => match event {
                    Ok(Event::Changed { topic: "tokens" }) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return std::future::pending().await,
                    Ok(_) => continue,
                },
            }
            if chat::bot_token(app, &self.cfg).map(|t| t.value).as_deref() != token {
                return;
            }
        }
    }

    /// Syncs until something fails.
    async fn session(&self, app: &SharedApp, api: Api, backoff: &mut Duration) -> Result<std::convert::Infallible> {
        let me = api.get(&["account", "whoami"]).await?;
        let bot = me["user_id"].as_str().filter(|id| USER.is_match(id));
        self.sign_in(app, bot.ok_or_else(|| Error::upstream("Matrix did not say whose token this is."))?)?;
        api.accepted()?;
        loop {
            let since = self.live().memory.since.clone();
            let batch = match api.sync(since.as_deref()).await {
                Err(e) if e.is(&[400]) && since.is_some() => {
                    tracing::warn!(block = self.cfg.name, "the stored place in the sync is not known any more");
                    self.remember(app, |m| m.since = None)?;
                    continue;
                }
                answer => answer?,
            };
            let next = batch["next_batch"].as_str().map(str::to_string);
            let next = next.ok_or_else(|| Error::upstream("Matrix sent an incomplete sync."))?;
            self.live().connected = true;
            self.health.ok(app, &self.cfg.name);
            *backoff = BACKOFF[0];
            self.take(app, &api, &batch).await?;
            self.remember(app, |m| m.since = Some(next))?;
        }
    }

    async fn take(&self, app: &SharedApp, api: &Api, batch: &Value) -> Result<()> {
        for event in list(&batch["account_data"]["events"]).filter(|e| e["type"] == "m.direct") {
            let rooms = |v: &Value| list(v).filter_map(|r| r.as_str().map(str::to_string)).collect();
            let listed: BTreeMap<String, Vec<String>> =
                entries(&event["content"]).map(|(user, v)| (user.clone(), rooms(v))).collect();
            self.remember(app, |m| m.listed = listed)?;
        }
        for room in entries(&batch["rooms"]["leave"]).map(|(room, _)| room) {
            self.members_changed(room);
            self.stop_typing(room);
            self.remember(app, |m| m.forget_room(room))?;
        }
        for (room, data) in entries(&batch["rooms"]["invite"]) {
            self.invited(app, room, data)?;
        }
        self.accept(app, api).await?;
        for (room, data) in entries(&batch["rooms"]["join"]) {
            self.joined(app, api, room, data).await?;
        }
        Ok(())
    }

    fn invited(&self, app: &SharedApp, room: &str, data: &Value) -> Result<()> {
        let bot = self.live().bot.clone().unwrap_or_default();
        let own = |e: &&Value| {
            e["type"] == "m.room.member" && e["state_key"] == bot.as_str() && e["content"]["membership"] == "invite"
        };
        let Some(event) = list(&data["invite_state"]["events"]).find(own) else { return Ok(()) };
        let Some(by) = event["sender"].as_str() else { return Ok(()) };
        let invite = Invite { by: by.into(), direct: event["content"]["is_direct"] == true };
        self.remember(app, |m| {
            if m.invites.len() < MAX_INVITES || m.invites.contains_key(room) {
                m.invites.insert(room.into(), invite);
            }
        })
    }

    /// Joins the rooms an owner invited the bot to. Other invitations wait: their sender may be named owner later.
    async fn accept(&self, app: &SharedApp, api: &Api) -> Result<()> {
        let invites = self.live().memory.invites.clone();
        for (room, invite) in invites {
            if !self.space_of(&room).is_some_and(|s| s.owner_ids.contains(&invite.by)) {
                continue;
            }
            match api.create(&["join", &room], &json!({})).await {
                Err(e) if !e.is(&[403, 404]) => {
                    tracing::warn!(block = self.cfg.name, "joining a room failed: {}", Error::from(e));
                    continue;
                }
                joined => self.remember(app, |m| {
                    m.invites.remove(&room);
                    if joined.is_ok() && invite.direct {
                        m.direct.insert(room.clone());
                    }
                })?,
            }
        }
        Ok(())
    }

    async fn joined(&self, app: &SharedApp, api: &Api, room: &str, data: &Value) -> Result<()> {
        let timeline = &data["timeline"];
        let all = || list(&data["state"]["events"]).chain(list(&timeline["events"]));
        if timeline["limited"] == true || all().any(|e| e["type"] == "m.room.member") {
            self.members_changed(room);
        }
        if all().any(|e| e["type"] == "m.room.encryption" || e["type"] == "m.room.encrypted") {
            self.remember(app, |m| m.encrypted.insert(room.into()))?;
            self.explain_encryption(app, api, room).await?;
        }
        if self.live().memory.encrypted.contains(room) {
            return Ok(());
        }
        let Some(space) = self.space_of(room) else { return Ok(()) };
        let messages: Vec<&Value> = list(&timeline["events"]).filter(|e| e["type"] == "m.room.message").collect();
        if messages.is_empty() {
            return Ok(());
        }
        // Without the homeserver nothing is skipped: the batch comes again.
        let members = self.members(api, room).await?;
        for event in messages {
            let mut attempt = 1;
            while let Err(e) = self.receive(app, api, space, room, &members, event).await {
                if attempt == ATTEMPTS {
                    tracing::error!(block = self.cfg.name, "a message was skipped after {ATTEMPTS} attempts: {e}");
                    break;
                }
                tokio::time::sleep(BACKOFF[0] * attempt).await;
                attempt += 1;
            }
        }
        Ok(())
    }

    /// Tells the owner once per room why nobody answers there.
    async fn explain_encryption(&self, app: &SharedApp, api: &Api, room: &str) -> Result<()> {
        if self.live().memory.noticed.contains(room) {
            return Ok(());
        }
        let Some(owner) = self.space_of(room).and_then(|s| s.owner_ids.first()) else { return Ok(()) };
        let told = match self.direct_room(app, api, owner).await {
            Ok(Some(direct)) => {
                let note = json!({"msgtype": "m.notice", "body": ENCRYPTED});
                let transaction = format!("crabwire-encrypted-{}", &util::sha256_hex(room)[..32]);
                api.send(&direct, "m.room.message", &transaction, &note).await.map(drop)
            }
            Ok(None) => {
                let text = format!("crabwire cannot read an encrypted Matrix room. {ENCRYPTED}");
                notices::raise(app, &format!("matrix_encrypted:{}", self.cfg.name), &text, json!({"room": room}));
                Ok(())
            }
            Err(e) => Err(e),
        };
        match told {
            Ok(()) => self.remember(app, |m| m.noticed.insert(room.into())).map(drop),
            // The next encrypted message tries again.
            Err(e) => {
                tracing::warn!(block = self.cfg.name, "notice about an encrypted room not sent: {e}");
                Ok(())
            }
        }
    }

    async fn receive(
        &self,
        app: &SharedApp,
        api: &Api,
        space: &Space,
        room: &str,
        members: &Members,
        event: &Value,
    ) -> Result<()> {
        let bot = self.live().bot.clone().unwrap_or_default();
        let Some(m) = events::read(event, &bot, members.get(&bot).and_then(Option::as_deref)) else { return Ok(()) };
        let dm = self.is_direct(room, space, members);
        let chat_kind = if dm {
            "dm"
        } else if m.mentioned {
            "mention"
        } else if self.answers(app, space, room, &m)? {
            "reply"
        } else {
            "listen"
        };
        let message = Message {
            block: self.cfg.name.clone(),
            space: space.label.clone(),
            channel: room.into(),
            thread: m.thread.clone(),
            message_id: m.id.clone(),
            user_name: members.get(&m.sender).cloned().flatten().unwrap_or_default(),
            user: m.sender,
            text: m.text,
            chat_kind: chat_kind.into(),
            addressed: dm || m.mentioned,
            reply_to: m.reply_to,
            at: m.at,
            ..Message::default()
        };
        let outcome = chat::handle(app, &self.platform(), space, message).await?;
        let root = m.thread.as_deref().unwrap_or(&m.id);
        if let Err(e) = self.respond(app, api, space, [room, root, &m.id], m.thread.as_deref(), outcome).await {
            tracing::warn!(block = self.cfg.name, "answering a message in the room failed: {e}");
        }
        Ok(())
    }

    /// True for a reply to the bot, or a message in a thread it wrote in.
    fn answers(&self, app: &SharedApp, space: &Space, room: &str, m: &Incoming) -> Result<bool> {
        let place = [self.cfg.name.as_str(), &space.label, room];
        let [block, space, room] = place;
        if let Some(id) = &m.reply_to
            && chat::find_post(app, block, space, room, id)?.is_some()
        {
            return Ok(true);
        }
        let Some(thread) = &m.thread else { return Ok(false) };
        Ok(chat::last_post(app, block, space, room, thread)?.is_some())
    }

    /// Everything the sender sees at once: reaction, typing, answers to commands.
    async fn respond(
        &self,
        app: &SharedApp,
        api: &Api,
        space: &Space,
        [room, root, message]: [&str; 3],
        thread: Option<&str>,
        outcome: chat::Outcome,
    ) -> Result<()> {
        if outcome.acknowledge {
            let relation = json!({"rel_type": "m.annotation", "event_id": message, "key": ACK});
            let transaction = format!("crabwire-ack-{}", &util::sha256_hex(format!("{room} {message}"))[..32]);
            let sent = api.send(room, "m.reaction", &transaction, &json!({"m.relates_to": relation})).await;
            if let Err(e) = sent {
                tracing::debug!(block = self.cfg.name, "reaction not sent: {e}");
            }
        }
        if outcome.result == "routed" && !outcome.away {
            self.start_typing(api, room);
        }
        let Some(text) = outcome.notice else { return Ok(()) };
        let out = chat::Outbound {
            space: space.label.clone(),
            channel: room.into(),
            thread: thread.map(str::to_string),
            reply_to: Some(message.into()),
            text,
            ..chat::Outbound::default()
        };
        let id = Transport::post(self, app, &out).await?;
        chat::record_post(app, &self.cfg.name, &space.label, room, Some(root), &id, None, None)
    }
}
