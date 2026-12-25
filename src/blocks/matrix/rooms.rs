//! What is known about rooms: members, encryption, direct chats, typing.

use super::{
    Matrix, TITLE,
    api::{Api, Failure},
};
use crate::{Error, Result, app::SharedApp, core::chat::Space};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::task::AbortHandle;

const KV: &str = "matrix_account";
const TYPING_EVERY: Duration = Duration::from_secs(25);
const TYPING_FOR: Duration = Duration::from_secs(600);

/// User id to display name.
pub(super) type Members = BTreeMap<String, Option<String>>;

/// State of the connection.
#[derive(Default)]
pub(super) struct Live {
    pub connected: bool,
    pub bot: Option<String>,
    /// `kv` key of `memory`; empty before the first sync.
    account: String,
    pub memory: Memory,
    members: HashMap<String, Arc<Members>>,
    pub typing: HashMap<String, AbortHandle>,
}

/// What must survive a restart, per account.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Memory {
    pub since: Option<String>,
    /// Rooms whose invitation was marked direct.
    pub direct: BTreeSet<String>,
    /// `m.direct` of the account: user to rooms.
    pub listed: BTreeMap<String, Vec<String>>,
    pub encrypted: BTreeSet<String>,
    /// Encrypted rooms the owner was told about.
    pub noticed: BTreeSet<String>,
    /// Invitations nobody could accept yet.
    pub invites: BTreeMap<String, Invite>,
    /// Private rooms used to write to a person first.
    dms: BTreeMap<String, Dm>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Invite {
    pub by: String,
    pub direct: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Dm {
    room: String,
    /// The bot opened it.
    ours: bool,
}

impl Memory {
    /// True for a private room with one of `users`.
    pub fn is_direct_with(&self, room: &str, users: &[String]) -> bool {
        users.iter().any(|user| self.dms.get(user).is_some_and(|dm| dm.room == room))
    }

    /// The bot left. Encryption is for good, so what is known about that stays.
    pub fn forget_room(&mut self, room: &str) {
        self.direct.remove(room);
        self.invites.remove(room);
        self.dms.retain(|_, dm| dm.room != room);
    }
}

impl Matrix {
    /// Do not hold it across an await.
    pub(super) fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Loads what is stored for the account the token belongs to.
    pub(super) fn sign_in(&self, app: &SharedApp, bot: &str) -> Result<()> {
        let account = format!("{}|{}|{bot}", self.cfg.name, self.homeserver);
        let stored = app.store.kv_get(KV, &account)?;
        let memory = stored.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
        let mut live = self.live();
        *live = Live {
            account,
            memory,
            bot: Some(bot.into()),
            typing: std::mem::take(&mut live.typing),
            ..Live::default()
        };
        Ok(())
    }

    /// Changes the stored memory. It is written only when something is different.
    pub(super) fn remember<T>(&self, app: &SharedApp, change: impl FnOnce(&mut Memory) -> T) -> Result<T> {
        let (out, write) = {
            let mut live = self.live();
            let before = live.memory.clone();
            let out = change(&mut live.memory);
            let changed = live.memory != before && !live.account.is_empty();
            (out, changed.then(|| (live.account.clone(), live.memory.clone())))
        };
        if let Some((account, memory)) = write {
            app.store.kv_set(KV, &account, &serde_json::to_string(&memory)?)?;
        }
        Ok(out)
    }

    /// Joined members, cached until [`Self::members_changed`]. Empty for a room the bot is not in.
    pub(super) async fn members(&self, api: &Api, room: &str) -> Result<Arc<Members>> {
        if let Some(known) = self.live().members.get(room) {
            return Ok(known.clone());
        }
        let joined = match api.get(&["rooms", room, "joined_members"]).await {
            Err(e) if e.is(&[400, 403, 404]) => return Ok(Arc::default()),
            answer => answer?,
        };
        let entries = joined["joined"].as_object().into_iter().flatten();
        let name = |m: &Value| m["display_name"].as_str().map(str::to_string);
        let members: Arc<Members> = Arc::new(entries.map(|(user, m)| (user.clone(), name(m))).collect());
        self.live().members.insert(room.into(), members.clone());
        Ok(members)
    }

    pub(super) fn members_changed(&self, room: &str) {
        self.live().members.remove(room);
    }

    /// Asks the homeserver unless the room is known to be encrypted. Encryption cannot be turned off again.
    pub(super) async fn is_encrypted(&self, app: &SharedApp, api: &Api, room: &str) -> Result<bool> {
        if self.live().memory.encrypted.contains(room) {
            return Ok(true);
        }
        match api.get(&["rooms", room, "state", "m.room.encryption"]).await {
            Ok(_) => self.remember(app, |m| m.encrypted.insert(room.into())).map(|_| true),
            Err(Failure::Status { status: 404, code, .. }) if code == "M_NOT_FOUND" => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn is_direct(&self, room: &str, space: &Space, members: &Members) -> bool {
        let live = self.live();
        let marked =
            live.memory.direct.contains(room) || live.memory.listed.values().flatten().any(|listed| listed == room);
        let familiar = |user: &String| {
            space.owner_ids.contains(user) || space.command_senders.contains(user) || space.known.contains_key(user)
        };
        marked || (members.len() == 2 && members.keys().any(|user| Some(user) != live.bot.as_ref() && familiar(user)))
    }

    /// An unencrypted room with this person alone, created when there is none. `None` when the homeserver encrypts
    /// new rooms by itself.
    pub(super) async fn direct_room(&self, app: &SharedApp, api: &Api, user: &str) -> Result<Option<String>> {
        let bot = self.live().bot.clone().ok_or_else(|| Error::conflict(format!("{TITLE} is not connected yet.")))?;
        let memory = self.live().memory.clone();
        if let Some(dm) = memory.dms.get(user)
            && self.is_there(api, &dm.room, user).await?
            && self.members(api, &dm.room).await?.len() <= 2
        {
            match self.is_encrypted(app, api, &dm.room).await? {
                false => return Ok(Some(dm.room.clone())),
                true if dm.ours => return Ok(None),
                true => {}
            }
        }
        for room in memory.listed.get(user).into_iter().flatten().chain(&memory.direct) {
            let members = self.members(api, room).await?;
            let alone = members.len() == 2 && members.contains_key(user) && members.contains_key(&bot);
            if alone && !self.is_encrypted(app, api, room).await? {
                self.remember(app, |m| m.dms.insert(user.into(), Dm { room: room.clone(), ours: false }))?;
                return Ok(Some(room.clone()));
            }
        }
        let new = json!({"preset": "private_chat", "is_direct": true, "invite": [user]});
        let made = api.create(&["createRoom"], &new).await?;
        let room = made["room_id"].as_str().ok_or_else(|| Error::upstream("Matrix did not say which room it made."))?;
        self.remember(app, |m| {
            m.direct.insert(room.into());
            m.dms.insert(user.into(), Dm { room: room.into(), ours: true });
        })?;
        Ok((!self.is_encrypted(app, api, room).await?).then(|| room.to_string()))
    }

    /// True when the person is in the room or invited to it.
    async fn is_there(&self, api: &Api, room: &str, user: &str) -> Result<bool> {
        match api.get(&["rooms", room, "state", "m.room.member", user]).await {
            Ok(state) => Ok(matches!(state["membership"].as_str(), Some("join" | "invite"))),
            Err(e) if e.is(&[403, 404]) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Shows the typing indicator until [`Self::stop_typing`], at most 600 s.
    pub(super) fn start_typing(&self, api: &Api, room: &str) {
        let Some(bot) = self.live().bot.clone() else { return };
        let (api, place) = (api.clone(), room.to_string());
        let task = tokio::spawn(tokio::time::timeout(TYPING_FOR, async move {
            loop {
                let state = json!({"typing": true, "timeout": 30_000});
                // Nobody misses the indicator when it cannot be shown.
                let _ = api.put(&["rooms", &place, "typing", &bot], &state).await;
                tokio::time::sleep(TYPING_EVERY).await;
            }
        }));
        let earlier = self.live().typing.insert(room.into(), task.abort_handle());
        earlier.inspect(AbortHandle::abort);
    }

    pub(super) fn stop_typing(&self, room: &str) {
        let running = self.live().typing.remove(room);
        running.inspect(AbortHandle::abort);
    }
}
