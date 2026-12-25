//! Reading messages: one long `watch` job after another, with its frames handled in order.

use super::{ACTION_GONE, CAPABILITY, Imessage, PLATFORM, SPACE, TITLE, store};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    companion_server::{self, Device, Emitted, Listener},
    core::chat::{self, Message},
    http::guard,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep, sleep_until},
};

const WATCH_S: u64 = 840;
const WATCH_TIMEOUT_S: f64 = 870.0;
const STATUS_TIMEOUT_S: f64 = 30.0;
const FIRST_WAIT: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 5000 });
const MAX_WAIT: Duration = Duration::from_secs(60);
/// A watch that ends sooner is followed by a pause.
const QUICK: Duration = Duration::from_secs(5);
const ATTEMPTS: u32 = 3;
const NOT_READY: &str =
    "Open crabwire Companion on your Mac and check that it has Full Disk Access; it cannot read messages now.";

/// A progress frame and the companion it came from.
pub struct Frame {
    companion: String,
    data: Value,
}

/// Puts frames in the queue. The companion waits for the answer, so nothing else happens here.
pub struct Queue(pub mpsc::UnboundedSender<Frame>);

#[async_trait::async_trait]
impl Listener for Queue {
    async fn event(&self, _app: &SharedApp, event: Emitted) -> Result<Value> {
        if event.event != "watch.progress" {
            return Err(Error::invalid(format!("Unknown iMessage event: {}", event.event)));
        }
        let frame = Frame { companion: event.device.id, data: event.data };
        self.0.send(frame).map_err(|_| Error::new(503, "stopping", "crabwire is stopping."))?;
        Ok(json!({"ok": true}))
    }
}

#[derive(Deserialize)]
struct Row {
    rowid: i64,
    #[serde(default)]
    guid: String,
    handle: String,
    text: String,
    #[serde(default)]
    date_unix: f64,
}

/// How one round with a companion ended.
#[derive(PartialEq)]
enum Round {
    /// The watch ran its time, or the handles changed.
    Again,
    Wait,
}

impl Imessage {
    pub async fn receive(self: Arc<Self>, app: SharedApp, mut frames: mpsc::UnboundedReceiver<Frame>) {
        let mut changed = self.changed.subscribe();
        let mut bus = app.bus.subscribe();
        let mut wait = FIRST_WAIT;
        loop {
            changed.borrow_and_update();
            // During an update the version before may still be the one that reads.
            if !guard::is_updating(&app) && !self.handles().is_empty() {
                match self.companion(&app) {
                    Ok(Some(device)) => {
                        let begun = Instant::now();
                        let next = self.round(&app, &device, &mut frames, &mut changed).await;
                        if next == Round::Again || begun.elapsed() > MAX_WAIT {
                            wait = FIRST_WAIT;
                        }
                        if next == Round::Again {
                            continue;
                        }
                    }
                    Ok(None) => self.set_online(&app, false),
                    Err(e) => tracing::warn!("iMessage companion: {}", e.message),
                }
            }
            let until = Instant::now() + wait;
            wait = (wait * 2).min(MAX_WAIT);
            let mut away = !self.present(&app);
            loop {
                tokio::select! {
                    () = sleep_until(until) => break,
                    _ = changed.changed() => {
                        wait = FIRST_WAIT;
                        break;
                    }
                    Ok(Event::Changed { topic: "connections" }) = bus.recv() => {
                        let present = self.present(&app);
                        if away && present {
                            // The companion came back, so the rest of a long pause is not needed.
                            wait = FIRST_WAIT;
                            break;
                        }
                        away = !present;
                    }
                }
            }
        }
    }

    fn present(&self, app: &SharedApp) -> bool {
        matches!(self.companion(app), Ok(Some(_)))
    }

    async fn round(
        &self,
        app: &SharedApp,
        device: &Device,
        frames: &mut mpsc::UnboundedReceiver<Frame>,
        changed: &mut watch::Receiver<()>,
    ) -> Round {
        if let Err(problem) = self.ready(app, device).await {
            self.failed(app, problem);
            return Round::Wait;
        }
        let handles = self.handles();
        let name = &self.cfg.name;
        let after = match store::cursor(app, name, &device.id, &handles) {
            Ok(after) => after,
            Err(e) => {
                tracing::warn!("iMessage position: {}", e.message);
                return Round::Wait;
            }
        };
        // Frames of an earlier watch belong to an earlier position.
        while frames.try_recv().is_ok() {}
        let begun = Instant::now();
        let args = json!({"after": after, "handles": handles, "max_s": WATCH_S});
        let job = companion_server::invoke(app, &device.id, CAPABILITY, "watch", args, WATCH_TIMEOUT_S);
        tokio::pin!(job);
        self.set_problem(app, None);
        self.set_online(app, true);
        let mut reader = Reader { block: self, app, device, handles: &handles, position: after };
        let ended = loop {
            tokio::select! {
                biased;
                _ = changed.changed() => return Round::Again,
                Some(frame) = frames.recv() => reader.take(frame).await,
                ended = &mut job => break ended,
            }
        };
        while let Ok(frame) = frames.try_recv() {
            reader.take(frame).await;
        }
        match ended {
            Ok(end) => {
                if let Some(cursor) = end["cursor"].as_i64() {
                    reader.advance(cursor);
                }
                self.health.ok(app, &self.health_key());
                if begun.elapsed() < QUICK { Round::Wait } else { Round::Again }
            }
            Err(e) => {
                self.failed(app, self.explain(&e));
                Round::Wait
            }
        }
    }

    /// Asks the companion whether it can read messages. Its reason otherwise, or `None` when it did not say.
    async fn ready(&self, app: &SharedApp, device: &Device) -> Result<(), Option<String>> {
        match companion_server::invoke(app, &device.id, CAPABILITY, "status", json!({}), STATUS_TIMEOUT_S).await {
            Ok(answer) if answer["ready"] == false => {
                let reason = answer["reason"].as_str().unwrap_or_default();
                Err(Some(super::permission(reason).unwrap_or_else(|| NOT_READY.into())))
            }
            Ok(_) => Ok(()),
            Err(e) if e.code == ACTION_GONE => Ok(()),
            Err(e) => Err(self.explain(&e)),
        }
    }

    fn failed(&self, app: &SharedApp, problem: Option<String>) {
        if self.present(app) {
            self.health.failed(app, &self.health_key(), TITLE);
        }
        self.set_problem(app, problem);
        self.set_online(app, false);
    }

    fn health_key(&self) -> String {
        format!("{}:{SPACE}", self.cfg.name)
    }
}

/// Handles the frames of one watch.
struct Reader<'a> {
    block: &'a Imessage,
    app: &'a SharedApp,
    device: &'a Device,
    handles: &'a [String],
    position: i64,
}

impl Reader<'_> {
    async fn take(&mut self, frame: Frame) {
        if frame.companion != self.device.id {
            return;
        }
        if let Some(cursor) = frame.data["cursor"].as_i64() {
            return self.advance(cursor);
        }
        let Some(rowid) = frame.data["rowid"].as_i64().filter(|id| *id > self.position) else { return };
        match serde_json::from_value(frame.data) {
            Ok(row) => self.message(row).await,
            Err(_) => tracing::warn!("iMessage: unreadable message from the companion"),
        }
        self.advance(rowid);
    }

    fn advance(&mut self, position: i64) {
        if position <= self.position {
            return;
        }
        self.position = position;
        if let Err(e) = store::advance(self.app, &self.block.cfg.name, &self.device.id, self.handles, position) {
            tracing::warn!("iMessage position not stored: {}", e.message);
        }
    }

    async fn message(&self, row: Row) {
        let Some(handle) = store::normalise(&row.handle).filter(|h| self.handles.contains(h)) else { return };
        if row.text.trim().is_empty() {
            return;
        }
        let (block, app) = (self.block, self.app);
        let id = if row.guid.is_empty() { format!("{}:{}", self.device.id, row.rowid) } else { row.guid };
        let incoming = Message {
            block: block.cfg.name.clone(),
            space: SPACE.into(),
            channel: handle.clone(),
            message_id: id,
            user: handle.clone(),
            user_name: "Owner".into(),
            text: row.text,
            chat_kind: "dm".into(),
            addressed: true,
            at: row.date_unix,
            ..Message::default()
        };
        if let Err(e) = store::note_message(app, &block.cfg.name, row.date_unix) {
            tracing::warn!("iMessage time not stored: {}", e.message);
        }
        for attempt in 1..=ATTEMPTS {
            match chat::handle(app, &PLATFORM, &block.space(), incoming.clone()).await {
                Ok(outcome) => {
                    if let Some(notice) = outcome.notice
                        && let Err(e) = block.send_text(app, &handle, &notice).await
                    {
                        tracing::warn!("iMessage notice not sent: {}", e.message);
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(attempt, "iMessage message not handled: {}", e.message);
                    sleep(FIRST_WAIT * attempt / 5).await;
                }
            }
        }
    }
}
