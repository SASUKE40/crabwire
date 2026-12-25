//! Live state of one workspace: its accounts, the names behind ids, and the loop that keeps it connected.

use super::{
    Slack,
    api::{Answer, Failure, Limits},
    config::{Identity, Intake, Workspace, is_channel_id},
    lock, poll, socket,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{chat::Health, claims, modes::Place},
    util,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const NAMES_FOR_S: f64 = 6.0 * 3600.0;
const LISTING_FOR_S: f64 = 600.0;
/// A name that is not found reloads the listing, but not more often than this.
const RELOAD_AFTER_S: f64 = 30.0;
const LISTING_PAGES: usize = 20;
const ERRORS: usize = 5;
const CUSTOMIZE: &str = "chat:write.customize";
/// Slack may deliver the event of a post before the post call returns.
const OWN_POST_WAIT: Duration = Duration::from_secs(3);

/// Backoff between connection attempts: 1, 2, 4 ... 60 s.
#[derive(Debug, Default)]
pub struct Backoff(u32);

impl Backoff {
    pub fn next(&mut self) -> Duration {
        let pause = Duration::from_secs(1 << self.0.min(6)).min(Duration::from_secs(60));
        self.0 += 1;
        pause
    }
}

/// A token that Slack accepted.
#[derive(Debug, Clone, Default)]
pub struct Account {
    pub token: String,
    pub user_id: String,
    pub bot_id: Option<String>,
    /// May post under another name and picture.
    pub customize: bool,
    pub name: Option<String>,
    pub picture: Option<String>,
    /// The app has a picture of its own. Slack draws initials for one that has none.
    pub has_picture: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub private: bool,
    pub member: bool,
    pub members: Option<u64>,
    pub topic: String,
}

impl Channel {
    /// A channel about which nothing but the id is known.
    pub fn bare(id: &str) -> Self {
        let private = !id.starts_with('C');
        Self { id: id.into(), name: String::new(), private, member: false, members: None, topic: String::new() }
    }

    pub fn read(raw: &Value) -> Option<Self> {
        let id = raw["id"].as_str().filter(|id| is_channel_id(id))?;
        Some(Self {
            id: id.into(),
            name: raw["name"].as_str().unwrap_or_default().into(),
            private: raw["is_private"] == true || raw["is_group"] == true || id.starts_with('G'),
            member: raw["is_member"] == true,
            members: raw["num_members"].as_u64(),
            topic: raw["topic"]["value"].as_str().unwrap_or_default().into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IntakeState {
    #[default]
    Idle,
    Disabled,
    Connected,
    Retrying,
    Unavailable,
}

impl IntakeState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Disabled => "disabled",
            Self::Connected => "connected",
            Self::Retrying => "retrying",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Default)]
struct State {
    accounts: BTreeMap<Identity, Account>,
    /// Accounts whose token Slack refused for good.
    refused: BTreeMap<Identity, String>,
    team_name: Option<String>,
    team_url: Option<String>,
    app_id: Option<String>,
    intake: IntakeState,
    errors: VecDeque<Value>,
    last_event_at: Option<f64>,
    users: HashMap<String, (String, f64)>,
    channels: HashMap<String, (Channel, f64)>,
    listings: BTreeMap<Identity, (Arc<Vec<Channel>>, f64)>,
}

pub struct Live {
    pub ws: Workspace,
    pub poll: Health,
    state: Mutex<State>,
    /// Posts with the owner's own account that are on their way.
    sending: AtomicUsize,
}

/// Counts a post with the owner's account while it lives.
pub struct Sending<'a>(&'a AtomicUsize);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Live {
    pub fn new(ws: Workspace) -> Self {
        let app_id = ws.app_id.clone();
        let state = State { app_id, ..State::default() };
        Self { ws, poll: Health::default(), state: Mutex::new(state), sending: AtomicUsize::new(0) }
    }

    pub fn label(&self) -> &str {
        self.ws.label()
    }

    pub fn account(&self, identity: Identity) -> Option<Account> {
        lock(&self.state).accounts.get(&identity).cloned()
    }

    /// The account, or why it cannot be used.
    pub fn ready(&self, identity: Identity) -> Result<Account> {
        self.account(identity).ok_or_else(|| {
            let what = format!("The {} account of workspace '{}'", identity.as_str(), self.label());
            match lock(&self.state).refused.get(&identity) {
                Some(code) => Error::conflict(format!("{what} was refused by Slack ({code}). It needs a new token.")),
                None => Error::conflict(format!("{what} is not connected yet.")),
            }
        })
    }

    /// The bot, or the owner's account in a workspace without one.
    pub fn primary(&self) -> Identity {
        if self.ws.has_bot() { Identity::Bot } else { Identity::User }
    }

    pub fn app_id(&self) -> Option<String> {
        lock(&self.state).app_id.clone()
    }
    pub fn team_url(&self) -> Option<String> {
        lock(&self.state).team_url.clone()
    }
    pub fn team_name(&self) -> Option<String> {
        lock(&self.state).team_name.clone()
    }

    /// Address of a message in Slack's web client.
    pub fn permalink(&self, channel: &str, ts: &str, root: Option<&str>) -> Option<String> {
        let base = self.team_url()?;
        let link = format!("{base}/archives/{channel}/p{}", ts.replace('.', ""));
        Some(match root.filter(|root| *root != ts) {
            Some(root) => format!("{link}?thread_ts={root}&cid={channel}"),
            None => link,
        })
    }

    pub fn set_intake(&self, state: IntakeState) {
        lock(&self.state).intake = state;
    }
    pub fn is_connected(&self) -> bool {
        lock(&self.state).intake == IntakeState::Connected
    }
    /// Slack refused a token for good.
    pub fn is_refused(&self) -> bool {
        !lock(&self.state).refused.is_empty()
    }
    pub fn note_event(&self) {
        lock(&self.state).last_event_at = Some(util::now());
    }
    /// Keeps the last few problems for the status. `what` must hold nothing that Slack wrote.
    pub fn note_error(&self, what: &str, code: &str) {
        let mut state = lock(&self.state);
        state.errors.push_back(json!({"at": util::iso(util::now()), "what": what, "error": code}));
        while state.errors.len() > ERRORS {
            state.errors.pop_front();
        }
    }

    // ---- Posts with the owner's account ----

    pub fn sending(&self) -> Sending<'_> {
        self.sending.fetch_add(1, Ordering::SeqCst);
        Sending(&self.sending)
    }

    /// Waits until posts that are on their way are recorded.
    pub async fn sent(&self) {
        let until = tokio::time::Instant::now() + OWN_POST_WAIT;
        while self.sending.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // ---- Status ----

    pub fn missing_env(&self, app: &SharedApp) -> Vec<String> {
        let names = self.ws.accounts.values().map(|a| &a.token_env);
        let names = names.chain(self.ws.app_token_env.iter().filter(|_| self.ws.intake == Intake::Socket));
        names.filter(|name| claims::secret(app, name).is_none()).cloned().collect()
    }

    pub fn status(&self, app: &SharedApp) -> Value {
        let missing = self.missing_env(app);
        let (watched, unresolved) = self.named(&self.ws.watched);
        let state = lock(&self.state);
        let identities: Map<String, Value> = (self.ws.accounts.iter())
            .map(|(identity, account)| {
                let ready = state.accounts.get(identity);
                let row = json!({
                    "write": account.write.as_str(), "ready": ready.is_some(), "user_id": ready.map(|a| &a.user_id),
                    "error": state.refused.get(identity),
                });
                (identity.as_str().to_string(), row)
            })
            .collect();
        json!({
            "team_id": self.ws.team_id, "user_only": self.ws.user_only, "identities": identities,
            "missing_env": missing, "intake": self.ws.intake.as_str(),
            "connected": state.intake == IntakeState::Connected, "intake_health": state.intake.as_str(),
            "watched": watched.iter().map(|c| json!({"id": c.id, "name": c.name})).collect::<Vec<_>>(),
            "unresolved_watched": unresolved, "errors": state.errors,
            "last_event_at": state.last_event_at.map(util::iso),
        })
    }

    // ---- Names ----

    /// Channels of a configured list as far as they are known, and the names that match none.
    pub fn named(&self, list: &[String]) -> (Vec<Channel>, Vec<String>) {
        let state = lock(&self.state);
        let known = || state.listings.values().flat_map(|(rows, _)| rows.iter());
        let (mut found, mut unresolved): (Vec<Channel>, _) = (vec![], vec![]);
        for entry in list {
            let hits: Vec<Channel> = if entry == "*" {
                known().filter(|c| c.member).cloned().collect()
            } else {
                let name = entry.trim_start_matches('#');
                let hit = known().find(|c| c.id == *entry || c.name.eq_ignore_ascii_case(name)).cloned();
                let bare = || {
                    let seen = state.channels.get(entry).map(|(c, _)| c.clone());
                    seen.or_else(|| is_channel_id(entry).then(|| Channel::bare(entry)))
                };
                hit.or_else(bare).into_iter().collect()
            };
            if hits.is_empty() && entry != "*" {
                unresolved.push(entry.clone());
            }
            for hit in hits {
                if !found.iter().any(|c| c.id == hit.id) {
                    found.push(hit);
                }
            }
        }
        (found, unresolved)
    }

    /// Channels with a role here, for `modes_status`.
    pub fn places(&self, block: &str) -> Vec<Place> {
        let own = self.ws.space.raw["channels"].as_object().into_iter().flatten().map(|(name, _)| name.clone());
        let list: Vec<String> = self.ws.watched.iter().chain(&self.ws.listen).cloned().chain(own).collect();
        let place = |c: Channel| Place {
            block: block.into(),
            space: self.label().into(),
            project: crate::core::chat::mapped_project(&self.ws.space, &[&c.id, &format!("#{}", c.name)]),
            channel: c.id,
            name: c.name,
            kind: "channel".into(),
            ..Place::default()
        };
        self.named(&list).0.into_iter().map(place).collect()
    }

    pub fn forget_user(&self, id: &str, bot_name: Option<String>) {
        let mut state = lock(&self.state);
        state.users.remove(id);
        if let Some(bot) = state.accounts.get_mut(&Identity::Bot).filter(|a| a.user_id == id)
            && bot_name.is_some()
        {
            bot.name = bot_name;
        }
    }
}

/// Name a person goes by, from a `users.info` row.
pub fn user_label(user: &Value) -> Option<String> {
    let profile = &user["profile"];
    let names = [&profile["display_name"], &profile["real_name"], &user["real_name"], &user["name"]];
    names.into_iter().filter_map(Value::as_str).map(str::trim).find(|n| !n.is_empty()).map(str::to_string)
}

impl Slack {
    /// Token of any connected account, for reads that need no particular one.
    fn reader(&self, live: &Live) -> Option<Account> {
        live.account(Identity::Bot).or_else(|| live.account(Identity::User))
    }

    /// Display name of a person or bot; the id when Slack does not say.
    pub async fn user_name(&self, app: &SharedApp, live: &Live, id: &str) -> String {
        if let Some((name, at)) = lock(&live.state).users.get(id)
            && util::now() - at < NAMES_FOR_S
        {
            return name.clone();
        }
        let Some(account) = self.reader(live) else { return id.into() };
        let name = if id.starts_with('B') {
            let found = self.api.call(app, &account.token, "bots.info", &json!({"bot": id})).await;
            found.ok().and_then(|a| a.body["bot"]["name"].as_str().map(str::to_string))
        } else {
            let found = self.api.call(app, &account.token, "users.info", &json!({"user": id})).await;
            found.ok().and_then(|a| user_label(&a.body["user"]))
        };
        let Some(name) = name else { return id.into() };
        lock(&live.state).users.insert(id.into(), (name.clone(), util::now()));
        name
    }

    /// What is known about a channel; a bare row when Slack does not say.
    pub async fn channel(&self, app: &SharedApp, live: &Live, id: &str) -> Channel {
        if let Some((channel, at)) = lock(&live.state).channels.get(id)
            && util::now() - at < NAMES_FOR_S
        {
            return channel.clone();
        }
        let mut found = None;
        for identity in [Identity::Bot, Identity::User] {
            let Some(account) = live.account(identity) else { continue };
            let answer = self.api.call(app, &account.token, "conversations.info", &json!({"channel": id})).await;
            found = answer.ok().and_then(|a| Channel::read(&a.body["channel"]));
            if found.is_some() {
                break;
            }
        }
        let known = found.is_some();
        let channel = found.unwrap_or_else(|| Channel::bare(id));
        if known {
            lock(&live.state).channels.insert(id.into(), (channel.clone(), util::now()));
        }
        channel
    }

    /// Channels an account can see, read again when older than `max_age` seconds.
    pub async fn listing(
        &self,
        app: &SharedApp,
        live: &Live,
        identity: Identity,
        max_age: f64,
    ) -> Result<Arc<Vec<Channel>>, Failure> {
        if let Some((rows, at)) = lock(&live.state).listings.get(&identity)
            && util::now() - at < max_age
        {
            return Ok(rows.clone());
        }
        let Some(account) = live.account(identity) else { return Err(Failure::Unreachable) };
        let types = "public_channel,private_channel";
        let params = json!({"limit": 500, "exclude_archived": true, "types": types});
        let rows = self.api.pages(app, &account.token, "conversations.list", params, "channels", LISTING_PAGES).await?;
        let rows: Arc<Vec<Channel>> = Arc::new(rows.iter().filter_map(Channel::read).collect());
        let mut state = lock(&live.state);
        for channel in rows.iter() {
            state.channels.insert(channel.id.clone(), (channel.clone(), util::now()));
        }
        state.listings.insert(identity, (rows.clone(), util::now()));
        Ok(rows)
    }

    /// The channel a caller named by id, `name` or `#name`.
    pub async fn find_channel(&self, app: &SharedApp, live: &Live, identity: Identity, text: &str) -> Result<Channel> {
        let text = text.trim();
        if is_channel_id(text) {
            return Ok(self.channel(app, live, text).await);
        }
        let name = text.trim_start_matches('#');
        if name.is_empty() {
            return Err(Error::invalid("channel is empty"));
        }
        live.ready(identity)?;
        for max_age in [LISTING_FOR_S, RELOAD_AFTER_S] {
            let rows = self.listing(app, live, identity, max_age).await?;
            if let Some(found) = rows.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
                return Ok(found.clone());
            }
        }
        Err(Error::not_found(format!(
            "There is no channel #{name} that this account can see. A person must invite it to a private channel."
        )))
    }

    // ---- Connecting ----

    /// Checks one account and remembers what it can do. The token is not used before this succeeded.
    pub async fn connect(&self, app: &SharedApp, live: &Live, identity: Identity) -> Result<(), Failure> {
        let env = live.ws.accounts.get(&identity).map(|a| a.token_env.as_str()).unwrap_or_default();
        let Some(token) = claims::secret(app, env) else { return Err(Failure::Refused("not_authed")) };
        let limits = Limits { timeout: Duration::from_secs(15), ..Limits::default() };
        let Answer { body, scopes } = self.api.call_with(app, &token, "auth.test", &json!({}), limits).await?;
        let text = |key: &str| body[key].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let team = [text("team_id"), text("enterprise_id")];
        if !team.iter().flatten().any(|t| *t == live.ws.team_id) {
            return Err(Failure::Refused("wrong_team"));
        }
        let bot_id = text("bot_id");
        if (identity == Identity::Bot) != (bot_id.is_some() || token.starts_with("xoxb-")) {
            return Err(Failure::Refused("not_allowed_token_type"));
        }
        let mut account = Account {
            user_id: text("user_id").unwrap_or_default(),
            bot_id,
            customize: scopes.iter().any(|s| s == CUSTOMIZE),
            has_picture: true,
            token,
            ..Account::default()
        };
        if identity == Identity::Bot {
            self.describe_bot(app, live, &mut account).await;
        }
        let mut state = lock(&live.state);
        state.team_url = text("url").map(|u| u.trim_end_matches('/').to_string()).or(state.team_url.take());
        state.team_name = text("team").or(state.team_name.take());
        state.refused.remove(&identity);
        state.accounts.insert(identity, account);
        Ok(())
    }

    async fn describe_bot(&self, app: &SharedApp, live: &Live, bot: &mut Account) {
        if live.app_id().is_none()
            && let Some(id) = &bot.bot_id
            && let Ok(info) = self.api.call(app, &bot.token, "bots.info", &json!({"bot": id})).await
        {
            lock(&live.state).app_id = info.body["bot"]["app_id"].as_str().map(str::to_string);
        }
        if let Ok(info) = self.api.call(app, &bot.token, "users.info", &json!({"user": bot.user_id})).await {
            let profile = &info.body["user"]["profile"];
            bot.name = user_label(&info.body["user"]);
            bot.picture = profile["image_512"].as_str().or(profile["image_192"].as_str()).map(str::to_string);
            bot.has_picture = profile["is_custom_image"] == true || profile["image_original"].is_string();
        }
    }

    /// Connects an account, trying again until it works or Slack refuses the token. True when it is connected.
    async fn keep_connecting(&self, app: &SharedApp, live: &Live, identity: Identity) -> bool {
        let mut backoff = Backoff::default();
        let what = format!("auth.test ({})", identity.as_str());
        loop {
            match self.connect(app, live, identity).await {
                Ok(()) => return true,
                Err(e) if e.is_terminal() => {
                    live.note_error(&what, &e.code());
                    lock(&live.state).refused.insert(identity, e.code());
                    let (space, code) = (live.label(), e.code());
                    tracing::warn!(space, identity = identity.as_str(), code, "Slack refused a token");
                    return false;
                }
                Err(e) => {
                    live.note_error(&what, &e.code());
                    tokio::time::sleep(backoff.next()).await;
                }
            }
        }
    }

    /// Runs one workspace until the process ends or its token is refused.
    pub async fn run(self: Arc<Self>, app: SharedApp, live: Arc<Live>) {
        if live.ws.has_bot() && live.ws.accounts.contains_key(&Identity::User) {
            let (slack, app, live) = (self.clone(), app.clone(), live.clone());
            tokio::spawn(async move { slack.keep_connecting(&app, &live, Identity::User).await });
        }
        let primary = live.primary();
        if live.ws.intake != Intake::None {
            live.set_intake(IntakeState::Retrying);
        }
        if !self.keep_connecting(&app, &live, primary).await {
            live.set_intake(IntakeState::Unavailable);
            return;
        }
        if let Err(e) = self.listing(&app, &live, primary, LISTING_FOR_S).await {
            live.note_error("conversations.list", &e.code());
        }
        match live.ws.intake {
            Intake::Socket => socket::run(self, app, live).await,
            Intake::Poll => poll::run(self, app, live).await,
            Intake::None => live.set_intake(IntakeState::Disabled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_double_up_to_a_minute() {
        let mut backoff = Backoff::default();
        let pauses: Vec<u64> = (0..9).map(|_| backoff.next().as_secs()).collect();
        assert_eq!(pauses, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }
}
