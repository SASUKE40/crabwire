//! Long polling and what is done with each message.

use super::{
    Backoff, PLATFORM, SPACE, TITLE, Wechat,
    api::{Client, Fault, LONG, SHORT},
    binding::{self, Account, Binding},
};
use crate::{
    app::SharedApp,
    bus::Event,
    core::chat::{self, Message},
    http::guard,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{
        broadcast::{self, error::RecvError},
        watch,
    },
    time::sleep,
};

const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
const ATTEMPTS: u32 = 3;
const TEXT_ONLY: &str = "Send text to continue in WeChat.";

/// Things that end polling early.
struct Stops {
    account: watch::Receiver<()>,
    bus: broadcast::Receiver<Event>,
}

#[derive(PartialEq)]
enum Stop {
    /// Another session, or none.
    Account,
    /// This application is about to be replaced.
    Reload,
}

impl Stops {
    async fn wait(&mut self) -> Stop {
        let Self { account, bus } = self;
        let reload = async {
            loop {
                match bus.recv().await {
                    Ok(Event::Reload) | Err(RecvError::Closed) => return,
                    _ => {}
                }
            }
        };
        tokio::select! {
            _ = account.changed() => Stop::Account,
            () = reload => Stop::Reload,
        }
    }
}

/// A message of the owner to this bot.
struct Incoming {
    /// `<bot id>/<message id>`
    id: String,
    context: Option<String>,
    /// `None` for a picture, voice, file or video without words.
    text: Option<String>,
    at: f64,
}

impl Incoming {
    fn read(raw: &Value, binding: &Binding) -> Option<Self> {
        let mine = raw["message_type"] == 1
            && raw["from_user_id"] == binding.owner_id.as_str()
            && raw["to_user_id"] == binding.bot_id.as_str()
            && (raw["group_id"].is_null() || raw["group_id"] == "");
        let id = match &raw["message_id"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) if !s.is_empty() => s.clone(),
            _ => return None,
        };
        let items = || raw["item_list"].as_array().into_iter().flatten();
        let texts: Vec<&str> =
            items().filter(|i| i["type"] == 1).filter_map(|i| i["text_item"]["text"].as_str()).collect();
        let text = Some(texts.join("\n")).filter(|t| !t.trim().is_empty());
        let media = items().any(|i| matches!(i["type"].as_i64(), Some(2..=5)));
        (mine && (text.is_some() || media)).then(|| Self {
            id: format!("{}/{id}", binding.bot_id),
            context: raw["context_token"].as_str().filter(|c| !c.is_empty()).map(str::to_string),
            text,
            at: raw["create_time_ms"].as_f64().unwrap_or(0.0) / 1000.0,
        })
    }
}

impl Wechat {
    /// Polls whenever there is a working session, for as long as the application runs.
    pub async fn receive(self: Arc<Self>, app: SharedApp) {
        let mut stops = Stops { account: self.changed.subscribe(), bus: app.bus.subscribe() };
        loop {
            stops.account.borrow_and_update();
            match self.account() {
                Account::Bound { binding, ended: false } => self.poll(&app, &binding, &mut stops).await,
                _ => {
                    stops.wait().await;
                }
            }
        }
    }

    async fn poll(&self, app: &SharedApp, binding: &Binding, stops: &mut Stops) {
        // During an update the version before may still be the one that polls.
        while guard::is_updating(app) {
            sleep(PAUSE).await;
        }
        let client = Client { http: &app.net.api, base: &binding.base_url, token: Some(&binding.token) };
        if client.post("msg/notifystart", json!({}), SHORT).await == Err(Fault::Ended) {
            return self.end_session(app, binding);
        }
        let mut hold = LONG;
        let mut backoff = Backoff::new(2);
        let key = format!("{}:{SPACE}", self.cfg.name);
        let stop = loop {
            let pause = tokio::select! {
                stop = stops.wait() => break stop,
                answer = self.updates(app, &client, hold) => match answer {
                    Ok(answer) => {
                        self.health.ok(app, &key);
                        self.set_online(app, true);
                        backoff.reset();
                        hold = hold_of(&answer).unwrap_or(hold);
                        self.take(app, binding, &answer).await
                    }
                    Err(Fault::Timeout) => PAUSE,
                    Err(Fault::Ended) => return self.end_session(app, binding),
                    Err(fault) => {
                        tracing::warn!("WeChat polling: {fault:?}");
                        self.health.failed(app, &key, TITLE);
                        self.set_online(app, false);
                        backoff.next()
                    }
                },
            };
            tokio::select! {
                stop = stops.wait() => break stop,
                () = sleep(pause) => {}
            }
        };
        self.set_online(app, false);
        if !matches!(self.account(), Account::Bound { ended: true, .. }) {
            let _ = client.post("msg/notifystop", json!({}), SHORT).await;
        }
        if stop == Stop::Reload {
            // Normally this application ends now. If the new settings do not work it stays and goes on.
            sleep(LONG).await;
        }
    }

    async fn updates(&self, app: &SharedApp, client: &Client<'_>, hold: Duration) -> Result<Value, Fault> {
        let position = binding::position(app, &self.cfg.name).map_err(|e| Fault::Failed(e.message))?;
        client.post("getupdates", json!({"get_updates_buf": position}), hold).await
    }

    /// Handles one answer and returns how long to wait before the next request.
    async fn take(&self, app: &SharedApp, binding: &Binding, answer: &Value) -> Duration {
        let messages = answer["msgs"].as_array().map(Vec::as_slice).unwrap_or_default();
        for message in messages.iter().filter_map(|raw| Incoming::read(raw, binding)) {
            self.one(app, binding, message).await;
        }
        if let Some(position) = answer["get_updates_buf"].as_str().filter(|p| !p.is_empty())
            && let Err(e) = binding::set_position(app, &self.cfg.name, position)
        {
            tracing::warn!("WeChat position not stored: {}", e.message);
        }
        if messages.is_empty() { PAUSE } else { Duration::ZERO }
    }

    async fn one(&self, app: &SharedApp, binding: &Binding, message: Incoming) {
        let block = &self.cfg.name;
        if let Some(context) = &message.context
            && let Err(e) = binding::note_context(app, block, &message.id, context)
        {
            tracing::warn!("WeChat context not stored: {}", e.message);
        }
        let Some(text) = message.text else {
            if binding::claim_hint(app, block, &message.id).unwrap_or(false) {
                self.answer(app, binding, message.context.as_deref(), TEXT_ONLY).await;
            }
            return;
        };
        let incoming = Message {
            block: block.clone(),
            space: SPACE.into(),
            channel: binding.owner_id.clone(),
            message_id: message.id,
            user: binding.owner_id.clone(),
            user_name: "Owner".into(),
            text,
            chat_kind: "dm".into(),
            addressed: true,
            at: message.at,
            ..Message::default()
        };
        for attempt in 1..=ATTEMPTS {
            match chat::handle(app, &PLATFORM, &self.space(), incoming.clone()).await {
                Ok(outcome) => {
                    if let Some(notice) = outcome.notice {
                        self.answer(app, binding, message.context.as_deref(), &notice).await;
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(attempt, "WeChat message not handled: {}", e.message);
                    sleep(PAUSE * attempt).await;
                }
            }
        }
    }

    /// A short answer from crabwire itself.
    async fn answer(&self, app: &SharedApp, binding: &Binding, context: Option<&str>, text: &str) {
        let Some(context) = context else { return };
        if let Err(e) = self.send_text(app, binding, context, text).await {
            tracing::warn!("WeChat notice not sent: {}", e.message);
        }
    }

    pub(super) fn set_online(&self, app: &SharedApp, online: bool) {
        if self.online.swap(online, Ordering::Relaxed) != online {
            app.bus.emit(Event::Changed { topic: "connections" });
        }
    }
}

/// How long the server wants the next poll to stay open.
fn hold_of(answer: &Value) -> Option<Duration> {
    let ms = answer["longpolling_timeout_ms"].as_u64()?;
    (1000..=120_000).contains(&ms).then(|| Duration::from_millis(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> Binding {
        Binding { token: "t".into(), bot_id: "bot".into(), owner_id: "me".into(), base_url: String::new() }
    }

    #[test]
    fn only_words_of_the_owner_count() {
        let good = json!({"message_type": 1, "from_user_id": "me", "to_user_id": "bot", "message_id": 18_446_744_073_709_551_615u64,
                          "context_token": "c", "create_time_ms": 1500, "group_id": "",
                          "item_list": [{"type": 1, "text_item": {"text": "a"}}, {"type": 2}, {"type": 1, "text_item": {"text": "b"}}]});
        let read = Incoming::read(&good, &binding()).unwrap();
        assert_eq!((read.id.as_str(), read.text.as_deref(), read.at), ("bot/18446744073709551615", Some("a\nb"), 1.5));
        for (key, value) in [
            ("message_type", json!(2)),
            ("from_user_id", json!("you")),
            ("to_user_id", json!("other")),
            ("group_id", json!("g1")),
            ("group_id", json!(7)),
            ("message_id", Value::Null),
            ("item_list", json!([{"type": 1, "text_item": {"text": " "}}])),
            ("item_list", json!([{"type": 9}])),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(Incoming::read(&bad, &binding()).is_none(), "{key}");
        }
        for kind in 2..=5 {
            let mut media = good.clone();
            media["item_list"] = json!([{"type": kind}]);
            assert_eq!(Incoming::read(&media, &binding()).unwrap().text, None);
        }
    }

    #[test]
    fn the_server_sets_the_hold_within_limits() {
        let hold = |ms: i64| hold_of(&json!({"longpolling_timeout_ms": ms}));
        assert_eq!(hold(1000), Some(Duration::from_secs(1)));
        assert_eq!((hold(999), hold(120_001), hold(-1)), (None, None, None));
    }
}
