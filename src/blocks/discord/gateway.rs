//! The connection that delivers events: discovery, handshake, heartbeats, resuming, and the queue in front of the
//! handlers.

use super::{TITLE, cache::id_at, *};
use crate::{bus::Event, core::notices, http::guard};
use futures::{SinkExt, StreamExt};
use rand::Rng;
use std::time::Instant;
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Message as Frame,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use url::Url;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const GUILDS: u64 = 1 << 0;
const GUILD_MESSAGES: u64 = 1 << 9;
const DIRECT_MESSAGES: u64 = 1 << 12;
const MESSAGE_CONTENT: u64 = 1 << 15;

const QUEUE: usize = if cfg!(test) { 16 } else { 1024 };
const CONNECT_S: u64 = 15;
const HELLO_S: u64 = 15;
const READY_S: u64 = 30;
const SEND_S: u64 = 10;
const CLOSE_S: u64 = 2;
/// How long to wait for the first handled event of a session before giving the session up.
const FIRST_EVENT_S: f64 = 15.0;
const MAX_BACKOFF_S: f64 = 60.0;
/// We mean to resume.
const RESUMING: u16 = 4000;
pub(super) const BAD_TOKEN: u16 = 4004;
/// Waits between the attempts to handle one event.
const RETRY_S: [f64; 2] = [0.25, 1.0];

/// One gateway session. It survives connections.
struct Session {
    id: String,
    resume_url: Option<Url>,
    /// Last sequence number taken from the socket.
    received: Option<u64>,
    /// Last sequence number whose event was handled or skipped.
    processed: Arc<watch::Sender<Option<u64>>>,
}

/// An event waiting for its handler.
struct Item {
    seq: u64,
    kind: String,
    data: Value,
    processed: Arc<watch::Sender<Option<u64>>>,
}

/// Why a connection ended, as far as the next one is concerned.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// Nothing helps until the owner changes something.
    Fatal(u16),
    /// Try again after the usual growing wait.
    Backoff,
    /// Discord asked for a new connection.
    Now,
    /// Discord refused the session: wait a random moment.
    Refused,
    /// The handlers are behind.
    Full,
}

/// Fatal close codes: the last ones say that the bot is set up wrongly.
fn is_fatal(code: u16) -> bool {
    matches!(code, BAD_TOKEN | 4010..=4014)
}

/// Checks a gateway address and sets our query. `api` is the other REST address of a test server, whose own gateway is
/// accepted.
fn gateway_url(raw: &str, api: Option<&Url>) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let known = url.scheme() == "wss"
        && matches!(url.port(), None | Some(443))
        && host.strip_suffix(".discord.gg").and_then(|h| h.strip_prefix("gateway")).is_some_and(|rest| {
            let word = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
            rest.is_empty() || rest.strip_prefix('-').is_some_and(|r| r.split('-').all(word))
        });
    let local = api.is_some_and(|a| a.host_str() == Some(host)) && matches!(url.scheme(), "ws" | "wss");
    let clean = url.username().is_empty() && url.password().is_none() && url.fragment().is_none();
    if !(clean && (known || local)) {
        return None;
    }
    url.set_query(Some("v=10&encoding=json"));
    Some(url)
}

fn random(low: f64, high: f64) -> f64 {
    rand::rng().random_range(low..=high)
}

async fn send(socket: &mut Socket, payload: Value) -> bool {
    let sent = timeout(Duration::from_secs(SEND_S), socket.send(Frame::text(payload.to_string()))).await;
    matches!(sent, Ok(Ok(())))
}

/// Closes in a way that keeps the session, without waiting long for the other side.
async fn close(mut socket: Socket) {
    let frame = CloseFrame { code: CloseCode::from(RESUMING), reason: "".into() };
    let done = async {
        if socket.close(Some(frame)).await.is_ok() {
            while let Some(Ok(_)) = socket.next().await {}
        }
    };
    let _ = timeout(Duration::from_secs(CLOSE_S), done).await;
}

impl Discord {
    pub(super) fn intents(&self) -> u64 {
        GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | if self.set.message_content { MESSAGE_CONTENT } else { 0 }
    }

    /// Keeps the bot connected, and starts over with each new token.
    pub(super) async fn supervise(self: Arc<Self>, app: SharedApp) {
        let mut saved = self.token_saved.subscribe();
        loop {
            saved.borrow_and_update();
            self.forget();
            tokio::select! {
                () = self.clone().run(&app) => {
                    self.set_ready(&app, false);
                    if saved.changed().await.is_err() {
                        return;
                    }
                }
                changed = saved.changed() => if changed.is_err() { return },
            }
        }
    }

    fn set_ready(&self, app: &SharedApp, on: bool) {
        if self.ready.swap(on, Relaxed) != on {
            app.bus.emit(Event::Changed { topic: "connections" });
        }
    }

    fn stop_for(&self, app: &SharedApp, code: u16) {
        tracing::error!(block = self.cfg.name, code, "Discord closed the gateway for good");
        *lock(&self.fatal) = Some(code);
        app.bus.emit(Event::Changed { topic: "connections" });
    }

    /// Runs one token's connections. Returns when it has none or Discord refuses it.
    async fn run(self: Arc<Self>, app: &SharedApp) {
        // During an update the old instance still holds the connection.
        while guard::is_updating(app) {
            tokio::time::sleep(pause(1.0)).await;
        }
        let Some(token) = chat::bot_token(app, &self.cfg) else { return };
        if !valid_token(&token.value) {
            self.token_refused(app, &token.value);
            return self.stop_for(app, BAD_TOKEN);
        }
        let (queue, items) = mpsc::channel(QUEUE);
        self.spawn(self.clone().work(app.clone(), items));
        let mut session: Option<Session> = None;
        let mut wait = 1.0;
        loop {
            if let Some(s) = &session {
                // Without a handled event there is no sequence number to resume from.
                let mut processed = s.processed.subscribe();
                let first = timeout(pause(FIRST_EVENT_S), processed.wait_for(Option::is_some));
                if s.received.is_none() || first.await.is_err() {
                    session = None;
                }
            }
            let resume = session.as_ref().and_then(|s| s.resume_url.clone());
            let url = match resume {
                Some(url) => Ok(url),
                None => self.discover(app).await,
            };
            let end = match url {
                Ok(url) => self.connect(app, &token.value, &url, &mut session, &queue).await,
                Err(end) => end,
            };
            if self.ready.load(Relaxed) {
                wait = 1.0;
            }
            self.set_ready(app, false);
            match end {
                End::Fatal(code) => {
                    if code == BAD_TOKEN {
                        self.token_refused(app, &token.value);
                    }
                    return self.stop_for(app, code);
                }
                End::Now => {}
                End::Refused => tokio::time::sleep(pause(random(1.0, 5.0))).await,
                End::Full => {
                    while queue.capacity() < QUEUE.div_ceil(2) {
                        tokio::time::sleep(pause(0.1)).await;
                    }
                }
                End::Backoff => {
                    self.transport_health.failed(app, &self.cfg.name, TITLE);
                    tokio::time::sleep(pause(random(wait / 2.0, wait))).await;
                    wait = f64::min(wait * 2.0, MAX_BACKOFF_S);
                }
            }
        }
    }

    async fn discover(&self, app: &SharedApp) -> std::result::Result<Url, End> {
        let answer = self.call(app, Method::GET, "/gateway/bot", None).await;
        let answer = answer.map_err(|e| if e.status() == Some(401) { End::Fatal(BAD_TOKEN) } else { End::Backoff })?;
        gateway_url(answer["url"].as_str().unwrap_or_default(), self.set.api.as_ref()).ok_or_else(|| {
            tracing::warn!(block = self.cfg.name, "Discord named a gateway that is not its own");
            End::Backoff
        })
    }

    /// One connection from opening to its end. `session` holds what the next one can resume.
    async fn connect(
        &self,
        app: &SharedApp,
        token: &str,
        url: &Url,
        session: &mut Option<Session>,
        queue: &mpsc::Sender<Item>,
    ) -> End {
        // Redirects are errors here: anything but 101 is.
        let opened = timeout(Duration::from_secs(CONNECT_S), connect_async(url.as_str())).await;
        let Ok(Ok((mut socket, _))) = opened else {
            // The resume address may be gone; the next attempt asks for a current one.
            if let Some(session) = session {
                session.resume_url = None;
            }
            return End::Backoff;
        };
        let end = self.converse(app, token, &mut socket, session, queue).await;
        if !matches!(end, End::Fatal(_)) {
            close(socket).await;
        }
        end
    }

    async fn converse(
        &self,
        app: &SharedApp,
        token: &str,
        socket: &mut Socket,
        session: &mut Option<Session>,
        queue: &mpsc::Sender<Item>,
    ) -> End {
        let Ok(hello) = timeout(Duration::from_secs(HELLO_S), next(socket)).await else { return End::Backoff };
        let hello = match hello {
            Ok(hello) => hello,
            Err(code) => return closed(code, session),
        };
        let interval = hello["d"]["heartbeat_interval"].as_f64().filter(|ms| ms.is_finite() && *ms > 0.0);
        let (true, Some(interval)) = (hello["op"] == 10, interval) else { return End::Backoff };
        // Bounded, so that no value overflows the clock.
        let interval = Duration::from_secs_f64((interval / 1000.0).clamp(0.001, 86_400.0));
        let greeting = match session {
            Some(s) => {
                let seq = *s.processed.borrow();
                json!({"op": 6, "d": {"token": token, "session_id": s.id, "seq": seq}})
            }
            None => json!({"op": 2, "d": {
                "token": token, "intents": self.intents(),
                "properties": {"os": std::env::consts::OS, "browser": "crabwire", "device": "crabwire"},
            }}),
        };
        if !send(socket, greeting).await {
            return End::Backoff;
        }

        let ready_by = tokio::time::Instant::now() + Duration::from_secs(READY_S);
        let mut beat_at = tokio::time::Instant::now() + interval.mul_f64(random(0.0, 1.0));
        let mut acknowledged = true;
        let mut ready = false;
        let beat = |s: &Option<Session>| json!({"op": 1, "d": s.as_ref().and_then(|s| s.received)});
        loop {
            let message = tokio::select! {
                message = next(socket) => message,
                () = tokio::time::sleep_until(beat_at) => {
                    if !acknowledged || !send(socket, beat(session)).await {
                        return End::Backoff;
                    }
                    acknowledged = false;
                    beat_at = tokio::time::Instant::now() + interval;
                    continue;
                }
                () = tokio::time::sleep_until(ready_by), if !ready => return End::Backoff,
            };
            let message = match message {
                Ok(message) => message,
                Err(code) => return closed(code, session),
            };
            match message["op"].as_u64() {
                Some(0) => {
                    let Some(seq) = message["s"].as_u64() else { continue };
                    let kind = message["t"].as_str().unwrap_or_default();
                    if kind == "READY" {
                        let Some(id) = message["d"]["session_id"].as_str() else { return End::Backoff };
                        let resume_url = message["d"]["resume_gateway_url"].as_str();
                        *session = Some(Session {
                            id: id.into(),
                            resume_url: resume_url.and_then(|u| gateway_url(u, self.set.api.as_ref())),
                            received: None,
                            processed: Arc::default(),
                        });
                    }
                    let Some(session) = session else { continue };
                    if session.received.is_none_or(|last| seq > last) {
                        let item = Item {
                            seq,
                            kind: kind.into(),
                            data: message["d"].clone(),
                            processed: session.processed.clone(),
                        };
                        if queue.try_send(item).is_err() {
                            tracing::warn!(block = self.cfg.name, "Discord sends events faster than they are handled");
                            return End::Full;
                        }
                        session.received = Some(seq);
                    }
                    if !ready && matches!(kind, "READY" | "RESUMED") {
                        ready = true;
                        self.transport_health.ok(app, &self.cfg.name);
                        if let Err(e) = chat::token_accepted(app, &self.cfg) {
                            tracing::error!(block = self.cfg.name, "accepted token not recorded: {e}");
                        }
                        self.set_ready(app, true);
                    }
                }
                Some(1) => {
                    if !send(socket, beat(session)).await {
                        return End::Backoff;
                    }
                }
                Some(7) => return if ready { End::Now } else { End::Backoff },
                Some(9) => {
                    if message["d"] != true {
                        *session = None;
                    }
                    return End::Refused;
                }
                Some(11) => {
                    acknowledged = true;
                    self.transport_health.ok(app, &self.cfg.name);
                }
                _ => {}
            }
        }
    }

    /// Handles events one at a time, in order.
    async fn work(self: Arc<Self>, app: SharedApp, mut items: mpsc::Receiver<Item>) {
        while let Some(item) = items.recv().await {
            self.attempt(&app, &item).await;
            item.processed.send_modify(|p| *p = (*p).max(Some(item.seq)));
        }
    }

    /// Tries an event three times, then gives up on it.
    async fn attempt(self: &Arc<Self>, app: &SharedApp, item: &Item) {
        let key = format!("discord_dispatch:{}", self.cfg.name);
        for attempt in 1..=RETRY_S.len() + 1 {
            let started = Instant::now();
            match self.dispatch(app, &item.kind, &item.data).await {
                Ok(relevant) => {
                    if relevant && self.event_failed.swap(false, Relaxed) {
                        notices::clear(app, &key);
                    }
                    return;
                }
                Err(e) => {
                    let took = started.elapsed().as_millis();
                    tracing::warn!(block = self.cfg.name, seq = item.seq, attempt, took, "event failed: {}", e.code);
                    if !self.event_failed.swap(true, Relaxed) {
                        let data = json!({
                            "block": self.cfg.name, "attempt": attempt, "sequence": format!("Gateway sequence {}", item.seq),
                            "message": id_at(&item.data, "id"),
                        });
                        notices::raise(app, &key, "Discord dispatch failed", data);
                    }
                }
            }
            if let Some(wait) = RETRY_S.get(attempt - 1) {
                tokio::time::sleep(pause(*wait)).await;
            }
        }
    }

    /// False for events we have no use for.
    async fn dispatch(self: &Arc<Self>, app: &SharedApp, kind: &str, data: &Value) -> Result<bool> {
        match kind {
            "READY" => {
                lock(&self.cache).ready(data);
                let work = self.clone().settle_in(app.clone());
                let new = self.spawn(work);
                if let Some(old) = lock(&self.settling).replace(new) {
                    old.abort();
                }
            }
            "MESSAGE_CREATE" => self.message(app, data).await?,
            "INTERACTION_CREATE" => self.interaction(app, data).await?,
            _ => {
                let relevant = lock(&self.cache).apply(kind, data);
                if relevant {
                    app.bus.emit(Event::Changed { topic: "connections" });
                }
                return Ok(relevant);
            }
        }
        Ok(true)
    }

    /// What a new session starts with. None of it stops the connection when it fails.
    async fn settle_in(self: Arc<Self>, app: SharedApp) {
        tokio::join!(self.clone().find_app_owner(app.clone()), self.apply_avatar(&app), self.register_commands(&app),);
        app.bus.emit(Event::Changed { topic: "connections" });
    }
}

/// The next JSON message. `Err` when the connection is over, with the close code if there was one.
async fn next(socket: &mut Socket) -> std::result::Result<Value, Option<u16>> {
    loop {
        match socket.next().await {
            Some(Ok(Frame::Text(text))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    return Ok(value);
                }
            }
            Some(Ok(Frame::Close(frame))) => return Err(frame.map(|f| f.code.into())),
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return Err(None),
        }
    }
}

fn closed(code: Option<u16>, session: &mut Option<Session>) -> End {
    match code {
        Some(code) if is_fatal(code) => return End::Fatal(code),
        Some(4007 | 4009) => *session = None,
        _ => {}
    }
    End::Backoff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_discords_gateway_is_dialled() {
        for (raw, host) in [
            ("wss://gateway.discord.gg", "gateway.discord.gg"),
            ("wss://gateway-us-east1-b.discord.gg:443/?v=9&x=1", "gateway-us-east1-b.discord.gg"),
        ] {
            let url = gateway_url(raw, None).unwrap();
            assert_eq!((url.host_str(), url.query()), (Some(host), Some("v=10&encoding=json")));
        }
        for bad in [
            "ws://gateway.discord.gg",
            "wss://gateway.discord.gg.evil.com",
            "wss://evilgateway.discord.gg",
            "wss://gateway-.discord.gg",
            "wss://gatewayx.discord.gg",
            "wss://a.gateway.discord.gg",
            "wss://user@gateway.discord.gg",
            "wss://gateway.discord.gg:8443",
            "wss://gateway.discord.gg/#x",
            "ws://127.0.0.1:9/",
            "",
        ] {
            assert_eq!(gateway_url(bad, None), None, "{bad}");
        }
        let api = Url::parse("http://127.0.0.1:1234/api").unwrap();
        assert!(gateway_url("ws://127.0.0.1:9/", Some(&api)).is_some());
        assert!(gateway_url("ws://10.0.0.1:9/", Some(&api)).is_none());
    }

    #[test]
    fn close_codes() {
        let session = || Some(Session { id: "s".into(), resume_url: None, received: None, processed: Arc::default() });
        for code in [4004, 4010, 4011, 4012, 4013, 4014] {
            assert_eq!(closed(Some(code), &mut session()), End::Fatal(code));
        }
        for (code, kept) in
            [(Some(4007), false), (Some(4009), false), (Some(4000), true), (Some(1006), true), (None, true)]
        {
            let mut s = session();
            assert_eq!(closed(code, &mut s), End::Backoff);
            assert_eq!(s.is_some(), kept, "{code:?}");
        }
    }

    #[tokio::test]
    async fn tls_has_a_crypto_provider() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { drop(listener.accept().await) });
        assert!(connect_async(url).await.is_err());
    }
}
