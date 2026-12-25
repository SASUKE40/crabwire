//! The connection: signing in, fetching messages, and stepping back when another program receives them.

use super::{Bot, Group, Link, TOKEN, Telegram, api::Failure, inbound, lock, pause};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{audit, chat, notices},
    types::Caller,
    util,
};
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock},
};
use tokio::sync::broadcast::{self, error::RecvError};

/// Conflicts by block: `{token: <fingerprint>, detail}`.
const CONFLICT: &str = "telegram_conflict";
const CONFLICTS: usize = 3;
const CONFLICT_WINDOW_S: f64 = 600.0;
const CONFLICT_WAIT_S: f64 = 36.0;
/// Telegram may start new update ids after a week without updates.
const OFFSET_LIFE_S: f64 = 6.0 * 86_400.0;
const TOPIC_LIFE_S: f64 = 14.0 * 86_400.0;
const GROUP_CHECK_S: f64 = 60.0;
const ATTEMPTS: u32 = 3;

static USERNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_]{1,32}$").unwrap());

type Calls<T> = std::result::Result<T, Failure>;

/// Why a connection ended.
enum End {
    /// Sign in again with the same token.
    Reconnect,
    /// This token is of no more use.
    TokenSpent,
}

#[derive(Default)]
struct Backoff(f64);

impl Backoff {
    /// 1 s, doubling to 60 s, and never less than what Telegram asks for.
    async fn wait(&mut self, asked: Option<f64>) {
        self.0 = (self.0 * 2.0).clamp(1.0, 60.0);
        pause(self.0.max(asked.unwrap_or(0.0))).await;
    }
    fn reset(&mut self) {
        self.0 = 0.0;
    }
}

/// Times of the last conflicts. Successful polls in between do not matter.
#[derive(Default)]
struct Conflicts(VecDeque<f64>);

impl Conflicts {
    /// Adds one; true when there were too many lately.
    fn add(&mut self, now: f64) -> bool {
        self.0.push_back(now);
        self.0.retain(|t| now - t <= CONFLICT_WINDOW_S);
        self.0.len() >= CONFLICTS
    }
}

pub fn has_webhook(info: &Value) -> bool {
    info["url"].as_str().is_some_and(|url| !url.is_empty())
}

/// Keeps the block connected with whatever token is current.
pub async fn run(block: Arc<Telegram>, app: SharedApp) {
    let mut events = app.bus.subscribe();
    loop {
        let token = block.token(&app);
        *lock(&block.link) = Link { in_use: is_in_use(&block, &app), ..Link::default() };
        match &token {
            Some(token) if !lock(&block.link).in_use => {
                let end = tokio::select! {
                    end = session(&block, &app, token) => end,
                    () = changed(&block, &app, &mut events, Some(token)) => End::Reconnect,
                };
                lock(&block.link).connected = false;
                if matches!(end, End::TokenSpent) {
                    changed(&block, &app, &mut events, Some(token)).await;
                }
            }
            _ => changed(&block, &app, &mut events, token.as_deref()).await,
        }
    }
}

/// Resolves when another token than `known` is in use.
async fn changed(block: &Telegram, app: &SharedApp, events: &mut broadcast::Receiver<Event>, known: Option<&str>) {
    while block.token(app).as_deref() == known {
        loop {
            match events.recv().await {
                Ok(Event::Changed { topic: "tokens" }) | Err(RecvError::Lagged(_)) => break,
                Ok(_) => {}
                Err(RecvError::Closed) => std::future::pending().await,
            }
        }
    }
}

async fn session(block: &Arc<Telegram>, app: &SharedApp, token: &str) -> End {
    let mut backoff = Backoff::default();
    let bot = loop {
        match connect(block, app, token).await {
            Ok(Some(bot)) => break bot,
            Ok(None) => return End::TokenSpent,
            Err(f) => {
                failed(block, app);
                backoff.wait(f.retry_after).await;
            }
        }
    };
    tokio::select! {
        end = poll(block, app, token, &bot) => end,
        () = watch_groups(block, app, token) => End::Reconnect,
    }
}

fn failed(block: &Telegram, app: &SharedApp) {
    block.health.failed(app, &health_key(block), "Telegram");
}

fn health_key(block: &Telegram) -> String {
    format!("telegram:{}", block.name())
}

/// Signs in. None when the token cannot be used.
async fn connect(block: &Arc<Telegram>, app: &SharedApp, token: &str) -> Calls<Option<Bot>> {
    if !TOKEN.is_match(token) {
        block.token_refused(app, token);
        return Ok(None);
    }
    let me = match block.watched(app, token, "getMe", block.api(app, token).call("getMe", &json!({})).await) {
        Ok(me) => me,
        Err(f) if f.refuses_token("getMe") => return Ok(None),
        Err(f) => return Err(f),
    };
    let bot = read_bot(&me).ok_or(Failure { code: None, retry_after: None })?;
    if let Err(e) = chat::token_accepted(app, &block.cfg) {
        tracing::warn!(block = block.name(), "accepted token not recorded: {e}");
    }
    notices::clear(app, &block.token_notice());

    let info = block.api(app, token).call("getWebhookInfo", &json!({})).await;
    let info = match block.watched(app, token, "getWebhookInfo", info) {
        Ok(info) => info,
        Err(f) if f.refuses_token("getWebhookInfo") => return Ok(None),
        Err(f) => return Err(f),
    };
    if has_webhook(&info) {
        stop(block, app, token, "webhook");
        return Ok(None);
    }
    {
        let mut link = lock(&block.link);
        link.bot = Some(bot.clone());
        link.connected = true;
    }
    block.health.ok(app, &health_key(block));
    block.apply_avatar(app, token, &bot).await;
    let commands = json!({"commands": [
        {"command": "use", "description": "Choose who answers here"},
        {"command": "who", "description": "Show who answers here"},
        {"command": "agents", "description": "List who can answer"},
    ]});
    if let Err(f) = block.api(app, token).call("setMyCommands", &commands).await {
        tracing::warn!(block = block.name(), code = f.code, "command menu not set");
    }
    Ok(Some(bot))
}

fn read_bot(me: &Value) -> Option<Bot> {
    let username = me["username"].as_str().filter(|u| USERNAME.is_match(u))?.to_string();
    let name = inbound::full_name(me).unwrap_or_else(|| username.clone());
    Some(Bot { id: me["id"].as_i64()?, username, name, privacy_mode: me["can_read_all_group_messages"] == false })
}

async fn poll(block: &Arc<Telegram>, app: &SharedApp, token: &str, bot: &Bot) -> End {
    let mut offset = load_offset(app, block.name(), bot.id).unwrap_or_else(|e| {
        tracing::warn!(block = block.name(), "poll offset not read: {e}");
        None
    });
    let (mut backoff, mut conflicts, mut attempts) = (Backoff::default(), Conflicts::default(), 0);
    loop {
        let mut body = json!({"timeout": 50, "allowed_updates": ["message"]});
        if let Some(offset) = offset {
            body["offset"] = offset.into();
        }
        let answer = block.api(app, token).call("getUpdates", &body).await;
        let mut updates = match block.watched(app, token, "getUpdates", answer) {
            Ok(Value::Array(updates)) => updates,
            Ok(_) => vec![],
            Err(f) => {
                failed(block, app);
                match f.code {
                    Some(401) => return End::TokenSpent,
                    Some(404) => {
                        lock(&block.link).bot = None;
                        backoff.wait(None).await;
                        return End::Reconnect;
                    }
                    Some(409) => {
                        if receiver_conflict(block, app, token, &mut conflicts).await {
                            return End::TokenSpent;
                        }
                        pause(CONFLICT_WAIT_S).await;
                    }
                    _ => backoff.wait(f.retry_after).await,
                }
                continue;
            }
        };
        block.health.ok(app, &health_key(block));
        if updates.is_empty() {
            backoff.reset();
            pause(0.1).await;
            continue;
        }
        updates.sort_by_key(|u| u["update_id"].as_i64());
        for update in updates {
            let Some(id) = update["update_id"].as_i64() else { continue };
            attempts += 1;
            match receive(block, app, bot, update, id + 1, attempts >= ATTEMPTS).await {
                Ok(()) => {
                    offset = Some(id + 1);
                    attempts = 0;
                    backoff.reset();
                }
                // Telegram sends it again with the next poll.
                Err(e) => {
                    tracing::warn!(block = block.name(), update = id, attempts, "message not handled: {e}");
                    backoff.wait(None).await;
                    break;
                }
            }
        }
    }
}

/// Handles one update and moves the offset past it. A task of its own finishes both even when the token changes in the
/// meantime. With `last_try` the update is passed over if it fails again.
async fn receive(
    block: &Arc<Telegram>,
    app: &SharedApp,
    bot: &Bot,
    update: Value,
    next: i64,
    last_try: bool,
) -> Result<()> {
    let (block, app, bot) = (block.clone(), app.clone(), bot.clone());
    let task = async move {
        let (me, state, sender) = (block.clone(), app.clone(), bot.clone());
        // A panic must not end the connection either.
        let handled = tokio::spawn(async move { me.receive(&state, &sender, &update["message"]).await }).await;
        match handled.unwrap_or_else(|_| Err(Error::internal("the handler stopped"))) {
            Err(e) if last_try => tracing::error!(block = block.name(), update = next - 1, "message skipped: {e}"),
            result => result?,
        }
        save_offset(&app, block.name(), bot.id, next)
    };
    tokio::spawn(task).await.unwrap_or_else(|_| Err(Error::internal("the handler stopped")))
}

// ---- Conflicts ----

/// Another program asked for messages too. True when this one gives way.
async fn receiver_conflict(block: &Telegram, app: &SharedApp, token: &str, conflicts: &mut Conflicts) -> bool {
    let info = block.api(app, token).call("getWebhookInfo", &json!({})).await;
    let detail = match info {
        Ok(info) if has_webhook(&info) => "webhook",
        _ if conflicts.add(util::now()) => "polling",
        _ => return false,
    };
    stop(block, app, token, detail);
    true
}

fn stop(block: &Telegram, app: &SharedApp, token: &str, detail: &str) {
    let record = json!({"token": util::sha256_hex(token), "detail": detail}).to_string();
    if let Err(e) = app.store.kv_set(CONFLICT, block.name(), &record) {
        tracing::error!(block = block.name(), "conflict not recorded: {e}");
    }
    let entry = audit::Entry::by(&Caller::system(block.name()), block.name(), "receiver_conflict");
    audit::record(app, entry.outcome("refused", detail));
    tracing::warn!(block = block.name(), detail, "another program receives the messages of this bot");
    *lock(&block.link) = Link { in_use: true, ..Link::default() };
}

/// True while the current token is one whose bot another program uses. A new token ends that.
fn is_in_use(block: &Telegram, app: &SharedApp) -> bool {
    let Ok(Some(record)) = app.store.kv_get(CONFLICT, block.name()) else { return false };
    let Some(token) = block.token(app) else { return false };
    let record: Value = serde_json::from_str(&record).unwrap_or_default();
    let same = util::ct_eq(util::sha256_hex(token), record["token"].as_str().unwrap_or_default());
    if !same && let Err(e) = app.store.kv_delete(CONFLICT, block.name()) {
        tracing::warn!(block = block.name(), "old conflict not removed: {e}");
    }
    same
}

// ---- Offsets ----

fn load_offset(app: &SharedApp, block: &str, bot: i64) -> Result<Option<i64>> {
    app.store.with(|c| {
        let sql = "SELECT next FROM telegram_offsets WHERE block=?1 AND bot=?2 AND at>?3";
        Ok(c.query_row(sql, params![block, bot, util::now() - OFFSET_LIFE_S], |r| r.get(0)).optional()?)
    })
}

fn save_offset(app: &SharedApp, block: &str, bot: i64, next: i64) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO telegram_offsets VALUES (?1,?2,?3,?4)",
            params![block, bot, next, util::now()],
        )?;
        Ok(())
    })
}

// ---- Groups ----

/// Looks at every configured group once a minute.
async fn watch_groups(block: &Telegram, app: &SharedApp, token: &str) {
    loop {
        for &id in block.groups.keys() {
            let answer = block.api(app, token).call("getChat", &json!({"chat_id": id})).await;
            let found = match block.watched(app, token, "getChat", answer) {
                Ok(chat) => {
                    let text = |key: &str| chat[key].as_str().unwrap_or_default().to_string();
                    Group { title: text("title"), kind: text("type"), reachable: true }
                }
                Err(f) if f.is_refusal() => Group::default(),
                // An outage says nothing about the group.
                Err(_) => continue,
            };
            lock(&block.link).groups.insert(id, found);
        }
        if let Err(e) = prune_topics(app, block.name()) {
            tracing::warn!(block = block.name(), "old topics not removed: {e}");
        }
        pause(GROUP_CHECK_S).await;
    }
}

fn prune_topics(app: &SharedApp, block: &str) -> Result<()> {
    app.store.with(|c| {
        for table in ["telegram_topics", "telegram_topic_messages"] {
            let sql = format!("DELETE FROM {table} WHERE block=?1 AND at<?2");
            c.execute(&sql, params![block, util::now() - TOPIC_LIFE_S])?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn three_conflicts_in_ten_minutes() {
        let mut c = Conflicts::default();
        assert!(!c.add(0.0) && !c.add(500.0));
        assert!(!c.add(601.0), "the first one is too old");
        assert!(c.add(900.0));
    }

    #[test]
    fn offsets_belong_to_a_bot_and_expire() {
        let app = App::for_tests(test_config(json!({})));
        save_offset(&app, "telegram", 1, 77).unwrap();
        assert_eq!(load_offset(&app, "telegram", 1).unwrap(), Some(77));
        assert_eq!(load_offset(&app, "telegram", 2).unwrap(), None);
        let age = |days: f64| {
            let at = util::now() - days * 86_400.0;
            app.store.with(|c| Ok(c.execute("UPDATE telegram_offsets SET at=?1", [at])?)).unwrap();
            load_offset(&app, "telegram", 1).unwrap()
        };
        assert_eq!((age(5.9), age(6.1)), (Some(77), None));
    }

    #[test]
    fn bots_are_checked() {
        let me = json!({"id": 7, "username": "crabwire_bot", "first_name": "Sw", "last_name": "B",
                        "can_read_all_group_messages": false});
        let bot = read_bot(&me).unwrap();
        assert_eq!((bot.name.as_str(), bot.privacy_mode), ("Sw B", true));
        assert_eq!(read_bot(&json!({"id": 7, "username": "a/b"})), None);
    }
}
