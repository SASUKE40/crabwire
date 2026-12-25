//! Sign-in with a QR code: the exchange with WeChat and the state that the console shows.

use super::{
    Backoff, Wechat,
    api::{Client, Fault, LONG, NORMAL},
    binding::{self, Account, Binding},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, notices},
    types::Caller,
};
use qrcode::{Color, QrCode};
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{sync::Notify, time};

const MAX_CODES: u32 = 3;
const TOTAL: Duration = Duration::from_secs(480);
const POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
const PIN_POLL: Duration = Duration::from_millis(if cfg!(test) { 60 } else { 3000 });

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum State {
    #[default]
    Idle,
    Waiting,
    Scanned,
    PinRequired,
    Confirmed,
    Reconnect,
    RefreshFailed,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Scanned => "scanned",
            Self::PinRequired => "pin_required",
            Self::Confirmed => "confirmed",
            Self::Reconnect => "reconnect",
            Self::RefreshFailed => "refresh_failed",
            Self::Error => "error",
        }
    }
}

#[derive(Default)]
pub struct Login {
    inner: Mutex<Inner>,
    pin_given: Notify,
}

#[derive(Default)]
struct Inner {
    state: State,
    running: bool,
    /// Number of the current QR code.
    generation: u64,
    /// PNG of the current code.
    qr: Option<Vec<u8>>,
    pin: Option<String>,
}

impl Login {
    pub fn new(state: State) -> Self {
        Self { inner: Mutex::new(Inner { state, ..Inner::default() }), pin_given: Notify::new() }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `login` of the block's setup. `possible` is false when a sign-in would be refused anyway.
    pub fn json(&self, possible: bool) -> Value {
        let now = self.lock();
        json!({"state": now.state.as_str(), "generation": now.generation, "has_qr": now.qr.is_some(),
               "can_start": possible && !now.running})
    }

    /// The picture of code number `generation`, while that is the current one.
    pub fn qr(&self, generation: u64) -> Option<Vec<u8>> {
        let now = self.lock();
        now.qr.clone().filter(|_| now.generation == generation)
    }

    /// Takes the PIN that WeChat shows on the phone. False when it is malformed, late or not wanted.
    pub fn give_pin(&self, pin: &str, generation: i64) -> bool {
        let mut now = self.lock();
        let digits = (1..=12).contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit());
        let current = u64::try_from(generation).is_ok_and(|g| g == now.generation);
        if !digits || !current || now.state != State::PinRequired {
            return false;
        }
        now.pin = Some(pin.into());
        now.state = State::Scanned;
        self.pin_given.notify_one();
        true
    }

    /// The session ended. A sign-in under way keeps its own state.
    pub fn session_ended(&self) {
        let mut now = self.lock();
        if !now.running {
            now.state = State::Reconnect;
        }
    }

    fn begin(&self) -> bool {
        let mut now = self.lock();
        let free = !now.running;
        if free {
            *now = Inner { state: State::Waiting, running: true, generation: now.generation, ..Inner::default() };
        }
        free
    }

    fn show(&self, qr: Option<Vec<u8>>) {
        let mut now = self.lock();
        now.state = State::Waiting;
        now.generation += 1;
        now.qr = qr;
        now.pin = None;
    }

    fn scanned(&self) {
        self.lock().state = State::Scanned;
    }

    /// Asks for the PIN, unless one was just given, and waits a moment for it.
    async fn pin(&self) -> Option<String> {
        {
            let mut now = self.lock();
            if let Some(pin) = now.pin.take() {
                return Some(pin);
            }
            now.state = State::PinRequired;
        }
        let _ = time::timeout(PIN_POLL, self.pin_given.notified()).await;
        self.lock().pin.take()
    }
}

/// Ends the running mark however the sign-in stops.
struct Running {
    block: Arc<Wechat>,
    end: State,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut now = self.block.login.lock();
        *now = Inner { state: self.end, generation: now.generation, ..Inner::default() };
    }
}

impl Wechat {
    /// Starts a sign-in in the background. The owner asks for it in the console; nothing else does.
    pub fn start_login(self: Arc<Self>, app: &SharedApp) -> Result<()> {
        if !self.connect {
            return Err(Error::conflict("connect is false for this block, so it does not sign in."));
        }
        if matches!(self.account(), Account::Unreadable) {
            return Err(Error::conflict(super::UNREADABLE));
        }
        if !self.login.begin() {
            return Err(Error::conflict("A sign-in is running already."));
        }
        let app = app.clone();
        tokio::spawn(async move {
            let mut running = Running { block: self.clone(), end: State::Error };
            running.end = time::timeout(TOTAL, self.sign_in(&app)).await.unwrap_or(State::RefreshFailed);
        });
        Ok(())
    }

    async fn sign_in(&self, app: &SharedApp) -> State {
        for _ in 0..MAX_CODES {
            let code = self.new_code(app).await;
            if let Some(end) = self.follow_code(app, &code).await {
                return end;
            }
        }
        State::RefreshFailed
    }

    /// Shows a new QR code and returns its id. Tries until it gets one; the caller limits the time.
    async fn new_code(&self, app: &SharedApp) -> String {
        let base = self.hosts.home();
        let client = Client { http: &app.net.api, base: &base, token: None };
        let mut backoff = Backoff::new(1);
        loop {
            match client.post("get_bot_qrcode?bot_type=3", json!({"local_token_list": []}), NORMAL).await {
                Ok(answer) => {
                    let text = |key: &str| answer[key].as_str().filter(|s| !s.is_empty());
                    let picture = text("qrcode_img_content").and_then(|content| png(content.as_bytes()));
                    if let (Some(id), Some(picture)) = (text("qrcode"), picture) {
                        self.login.show(Some(picture));
                        return id.into();
                    }
                    tracing::warn!("WeChat sent no usable QR code");
                }
                Err(fault) => tracing::warn!("no WeChat QR code: {fault:?}"),
            }
            time::sleep(backoff.next()).await;
        }
    }

    /// Polls until the code is used up (`None`) or the sign-in ends.
    async fn follow_code(&self, app: &SharedApp, code: &str) -> Option<State> {
        let mut base = self.hosts.home();
        let mut pin: Option<String> = None;
        let mut backoff = Backoff::new(1);
        loop {
            let client = Client { http: &app.net.api, base: &base, token: None };
            let mut query = vec![("qrcode", code)];
            query.extend(pin.as_deref().map(|pin| ("verify_code", pin)));
            let answer = match client.get("get_qrcode_status", &query, LONG).await {
                Ok(answer) => answer,
                Err(Fault::Timeout) => {
                    time::sleep(POLL).await;
                    continue;
                }
                Err(fault) => {
                    tracing::warn!("WeChat sign-in: {fault:?}");
                    time::sleep(backoff.next()).await;
                    continue;
                }
            };
            backoff.reset();
            pin = None;
            match answer["status"].as_str().unwrap_or_default() {
                "scaned" => self.login.scanned(),
                "scaned_but_redirect" => {
                    self.login.scanned();
                    let Some(next) = answer["redirect_host"].as_str().and_then(|host| self.hosts.redirect(host)) else {
                        tracing::warn!("WeChat sign-in: the redirect names a host that is not WeChat's");
                        return Some(State::Error);
                    };
                    base = next;
                }
                "need_verifycode" | "confirmed_but_need_verifycode" => {
                    pin = self.login.pin().await;
                    continue;
                }
                "verify_code_blocked" | "expired" => return None,
                "confirmed" => return Some(self.confirm(app, &answer)),
                _ => {}
            }
            time::sleep(POLL).await;
        }
    }

    fn confirm(&self, app: &SharedApp, answer: &Value) -> State {
        let done = self.bind(app, answer);
        let entry = audit::Entry::by(&Caller::system(&self.cfg.name), &self.cfg.name, "wechat_login");
        match done {
            Ok(()) => {
                audit::record(app, entry);
                State::Confirmed
            }
            Err(e) => {
                tracing::warn!("WeChat sign-in refused: {}", e.message);
                audit::record(app, entry.outcome("refused", e.message));
                State::Error
            }
        }
    }

    /// Replaces the session. Only the account that is bound already may do so.
    fn bind(&self, app: &SharedApp, answer: &Value) -> Result<()> {
        let text = |key: &str| {
            let value = answer[key].as_str().map(str::trim).filter(|v| !v.is_empty());
            value.map(str::to_string).ok_or_else(|| Error::upstream(format!("WeChat sent no {key}.")))
        };
        let base_url = match answer["baseurl"].as_str().filter(|b| !b.is_empty()) {
            None => self.hosts.home(),
            Some(raw) => self.hosts.base(raw).ok_or_else(|| Error::upstream("The new address is not WeChat's."))?,
        };
        let binding = Binding {
            token: text("bot_token")?,
            bot_id: text("ilink_bot_id")?,
            owner_id: text("ilink_user_id")?,
            base_url,
        };
        match self.account() {
            Account::Unreadable => return Err(Error::conflict(super::UNREADABLE)),
            Account::Bound { binding: old, .. } if old.owner_id != binding.owner_id => {
                return Err(Error::forbidden("Another WeChat account confirmed the code."));
            }
            _ => {}
        }
        binding::save(app, &self.cfg.name, &binding)?;
        self.set_account(app, Account::Bound { binding, ended: false });
        notices::clear(app, &self.notice_key());
        Ok(())
    }
}

/// Draws a QR code as an 8-bit grey PNG.
pub fn png(content: &[u8]) -> Option<Vec<u8>> {
    const SCALE: usize = 8;
    const MARGIN: usize = 4;
    let code = QrCode::new(content).ok()?;
    let side = (code.width() + 2 * MARGIN) * SCALE;
    let dark = |x: usize, y: usize| {
        let at = |v: usize| (v / SCALE).checked_sub(MARGIN).filter(|v| *v < code.width());
        at(x).zip(at(y)).is_some_and(|(x, y)| code[(x, y)] == Color::Dark)
    };
    let mut pixels = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default());
    for y in 0..side {
        // Each row starts with its filter type.
        let row: Vec<u8> = std::iter::once(0).chain((0..side).map(|x| if dark(x, y) { 0 } else { 255 })).collect();
        pixels.write_all(&row).ok()?;
    }
    let side = u32::try_from(side).ok()?.to_be_bytes();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &[&side[..], &side, &[8, 0, 0, 0, 0]].concat());
    chunk(&mut out, b"IDAT", &pixels.finish().ok()?);
    chunk(&mut out, b"IEND", &[]);
    Some(out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let mut crc = flate2::Crc::new();
    crc.update(kind);
    crc.update(data);
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(kind);
    out.extend(data);
    out.extend(crc.sum().to_be_bytes());
}
