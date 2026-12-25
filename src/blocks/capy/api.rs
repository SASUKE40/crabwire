//! Requests to the Capy API: retries, key fallback, key health and file uploads.

use super::{
    Hub,
    config::{Key, READ_KEY, path_id},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, claims, delivery, notices},
    net,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_ANSWER: usize = 16 * 1024 * 1024;
pub(super) const ATTEMPTS: u32 = 3;
/// First pause between attempts; tests do not wait.
const PAUSE_S: f64 = if cfg!(test) { 0.005 } else { 1.0 };
const MAX_PAUSE_S: f64 = 10.0;
/// Sorts after every message id.
const LAST_ID: &str = "7ZZZZZZZZZZZZZZZZZZZZZZZZZ";
/// Names no message, so promoting it only tells whether the key may write.
const NO_MESSAGE: &str = "00000000000000000000000000";
const MAX_PAGES: usize = 50;
const KEYS_NS: &str = "capy_keys";

/// Why a request has no usable answer.
#[derive(Debug, Clone)]
pub(super) enum Failure {
    /// The request never left.
    Connect,
    /// It was sent, but the answer was lost or unreadable.
    Lost,
    Status {
        status: u16,
        /// `_tag` of the answer.
        tag: String,
        retry_after: Option<f64>,
    },
    /// A file did not get to its upload address, so nothing was posted.
    Upload,
    NoKey,
}

impl Failure {
    pub fn status(&self) -> u16 {
        match self {
            Self::Status { status, .. } => *status,
            _ => 0,
        }
    }
    /// True when Capy may have accepted the request, or may accept it later.
    pub fn is_unclear(&self) -> bool {
        matches!(self, Self::Connect | Self::Lost) || matches!(self.status(), 408 | 429 | 500..)
    }
    fn is_refusal(&self) -> bool {
        matches!(self.status(), 401 | 403)
    }
    /// What happened, in words that hold no text of the provider.
    pub fn text(&self) -> String {
        match self {
            Self::Connect => "Capy cannot be reached".into(),
            Self::Lost => "Capy gave no usable answer".into(),
            Self::Upload => "a file could not be uploaded to Capy".into(),
            Self::NoKey => "no Capy key is configured for this".into(),
            Self::Status { status, tag, .. } if tag.is_empty() => format!("Capy answered HTTP {status}"),
            Self::Status { status, tag, .. } => format!("Capy answered HTTP {status} ({tag})"),
        }
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        let text = format!("{}.", f.text());
        match (&f, f.status()) {
            (Failure::NoKey, _) => Error::invalid(text),
            (_, 401 | 403) => Error::forbidden(text),
            (_, 404) => Error::not_found(text),
            (_, 429) => Error::rate_limited(text),
            (_, 400 | 409) => Error::invalid(text),
            _ => Error::upstream(text),
        }
    }
}

/// Bytes to attach to a message.
#[derive(Debug, Clone)]
pub(super) struct Upload {
    pub name: String,
    pub media_type: String,
    pub bytes: bytes::Bytes,
}

/// What is known about a key.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum KeyState {
    Unchecked,
    Ok,
    Rejected,
    NoProjectAccess,
    NoDeviceAccess,
    Error,
}

impl KeyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Ok => "ok",
            Self::Rejected => "rejected",
            Self::NoProjectAccess => "no_project_access",
            Self::NoDeviceAccess => "no_device_access",
            Self::Error => "error",
        }
    }
    fn is_bad(self) -> bool {
        matches!(self, Self::Rejected | Self::NoProjectAccess | Self::NoDeviceAccess)
    }
    fn of(failure: &Failure) -> Self {
        match failure {
            Failure::Status { status: 401, .. } => Self::Rejected,
            Failure::Status { status: 403, tag, .. } if tag.contains("Device") => Self::NoDeviceAccess,
            Failure::Status { status: 403, .. } => Self::NoProjectAccess,
            _ => Self::Error,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Known {
    version: String,
    state: KeyState,
}

fn tag_of(body: &Value) -> String {
    let plain = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-');
    body["_tag"].as_str().unwrap_or_default().chars().filter(plain).take(60).collect()
}

async fn read_body(mut response: reqwest::Response) -> Option<Vec<u8>> {
    let mut body = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER {
            return None;
        }
    }
    Some(body)
}

/// Replaces the key wherever the provider repeats it.
pub(super) fn scrub(key: &Key, text: String) -> String {
    if text.contains(&key.value) { text.replace(&key.value, "[credential]") } else { text }
}

impl Hub {
    async fn once(
        &self,
        app: &SharedApp,
        key: &Key,
        method: &Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, Failure> {
        let url = format!("{}{path}", self.settings.api_base);
        let mut request = app.net.api.request(method.clone(), url).timeout(TIMEOUT).bearer_auth(&key.value);
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) if e.is_connect() || e.is_builder() => return Err(Failure::Connect),
            Err(_) => return Err(Failure::Lost),
        };
        let (status, retry_after) = (response.status(), delivery::retry_after(response.headers()));
        let text = read_body(response).await.map(|b| scrub(key, String::from_utf8_lossy(&b).into_owned()));
        let answer = text.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok());
        if status.is_success() {
            return answer.ok_or(Failure::Lost);
        }
        let answer = answer.unwrap_or_default();
        let retry_after = retry_after.or(answer["retryAfterSeconds"].as_f64()).filter(|s| *s >= 0.0);
        Err(Failure::Status { status: status.as_u16(), tag: tag_of(&answer), retry_after })
    }

    /// Up to `attempts` tries. Only a 429 says for sure that nothing happened, so the rest is repeated only when a
    /// repeat does no harm.
    #[allow(clippy::too_many_arguments)]
    pub async fn request(
        &self,
        app: &SharedApp,
        key: &Key,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        repeatable: bool,
        attempts: u32,
    ) -> Result<Value, Failure> {
        let mut pause = PAUSE_S;
        for n in 1.. {
            let failure = match self.once(app, key, &method, path, query, body).await {
                Ok(answer) => return Ok(answer),
                Err(failure) => failure,
            };
            let again = failure.status() == 429 || (repeatable && failure.is_unclear());
            if n >= attempts || !again {
                return Err(failure);
            }
            let asked = match &failure {
                Failure::Status { retry_after, .. } => *retry_after,
                _ => None,
            };
            tokio::time::sleep(Duration::from_secs_f64(asked.unwrap_or(pause).min(MAX_PAUSE_S))).await;
            pause *= 2.0;
        }
        Err(Failure::Lost)
    }

    /// Reads with the read key.
    pub async fn get(&self, app: &SharedApp, path: &str, query: &[(&str, &str)]) -> Result<Value, Failure> {
        let key = self.settings.read_key(app).ok_or(Failure::NoKey)?;
        let answer = self.request(app, &key, Method::GET, path, query, None, true, ATTEMPTS).await;
        match &answer {
            Ok(_) => self.note_readable(app, &key),
            Err(f) if f.status() == 401 => self.note_key(app, &key, KeyState::Rejected),
            Err(_) => {}
        }
        answer
    }

    pub async fn thread(&self, app: &SharedApp, id: &str) -> Result<Value, Failure> {
        let id = path_id(id).map_err(|_| not_there())?;
        self.get(app, &format!("/threads/{id}"), &[]).await
    }

    /// The newest `limit` entries of a thread, oldest first.
    pub async fn tail(&self, app: &SharedApp, thread: &str, limit: usize) -> Result<Vec<Value>, Failure> {
        let path = format!("/threads/{}/messages", path_id(thread).map_err(|_| not_there())?);
        let count = limit.to_string();
        let mut items = match self.get(app, &path, &[("before", LAST_ID), ("limit", &count)]).await {
            Ok(page) => list(&page),
            Err(f) if f.status() == 400 => self.forward(app, &path, limit).await?,
            Err(f) => return Err(f),
        };
        let at = |m: Option<&Value>| m.and_then(|m| m["createdAt"].as_str()).unwrap_or_default().to_string();
        if at(items.first()) > at(items.last()) {
            items.reverse();
        }
        items.drain(..items.len().saturating_sub(limit));
        Ok(items)
    }

    async fn forward(&self, app: &SharedApp, path: &str, limit: usize) -> Result<Vec<Value>, Failure> {
        let (mut items, mut after) = (vec![], None::<String>);
        for _ in 0..MAX_PAGES {
            let mut query = vec![("limit", "100")];
            query.extend(after.as_deref().map(|a| ("after", a)));
            let page = self.get(app, path, &query).await?;
            items.extend(list(&page));
            items.drain(..items.len().saturating_sub(limit));
            let next = page["cursor"].as_str().map(str::to_string);
            // An unchanged cursor means that the rest has not settled yet.
            if next.is_none() || next == after {
                break;
            }
            after = next;
        }
        Ok(items)
    }

    /// Posts as an agent: each of its keys in turn until one is accepted. `files` are uploaded with the same key and
    /// become the `files` of the body.
    #[allow(clippy::too_many_arguments)]
    pub async fn post(
        &self,
        app: &SharedApp,
        agent: &str,
        target: &str,
        path: &str,
        body: &Value,
        files: &[Upload],
        attempts: u32,
    ) -> Result<Value, Failure> {
        let log = |action: &str, detail: &str, outcome: &str| {
            audit::record(
                app,
                audit::Entry {
                    origin: self.name().into(),
                    source: agent.into(),
                    destination: self.name().into(),
                    action: action.into(),
                    target: target.into(),
                    outcome: outcome.into(),
                    detail: detail.into(),
                    ..Default::default()
                },
            );
        };
        let mut last = Failure::NoKey;
        let mut keys = self.settings.send_keys(app, agent).into_iter().peekable();
        while let Some(key) = keys.next() {
            let sent = self.post_with(app, &key, path, body, files, attempts).await;
            let failure = match sent {
                Ok(answer) => {
                    self.note_key(app, &key, KeyState::Ok);
                    return Ok(answer);
                }
                Err(f) if !f.is_refusal() => return Err(f),
                Err(f) => f,
            };
            self.note_key(app, &key, KeyState::of(&failure));
            if let Some(next) = keys.peek() {
                log("send_key_fallback", &format!("{} to {}: {}", key.env, next.env, failure.text()), "ok");
            }
            last = failure;
        }
        log("send_refused", &last.text(), "refused");
        Err(last)
    }

    async fn post_with(
        &self,
        app: &SharedApp,
        key: &Key,
        path: &str,
        body: &Value,
        files: &[Upload],
        attempts: u32,
    ) -> Result<Value, Failure> {
        let mut body = body.clone();
        if !files.is_empty() {
            body["files"] = self.upload(app, key, files).await?;
        }
        let repeatable = ["clientKey", "requestId"].iter().any(|k| body[*k].is_string());
        self.request(app, key, Method::POST, path, &[], Some(&body), repeatable, attempts).await
    }

    async fn upload(&self, app: &SharedApp, key: &Key, files: &[Upload]) -> Result<Value, Failure> {
        let wanted: Vec<Value> = files
            .iter()
            .map(|f| json!({"name": f.name, "mediaType": f.media_type, "sizeBytes": f.bytes.len()}))
            .collect();
        let answer = self
            .request(app, key, Method::POST, "/files", &[], Some(&json!({"files": wanted})), false, ATTEMPTS)
            .await
            .map_err(|f| if f.is_refusal() { f } else { Failure::Upload })?;
        let targets = answer["targets"].as_array().filter(|t| t.len() == files.len()).ok_or(Failure::Upload)?;
        let mut out = vec![];
        for (file, target) in files.iter().zip(targets) {
            let (Some(url), Some(id)) = (target["url"].as_str(), target["fileId"].as_str()) else {
                return Err(Failure::Upload);
            };
            self.put(app, url, file).await?;
            out.push(json!({"fileId": id, "name": file.name}));
        }
        Ok(out.into())
    }

    /// The address is the provider's word, so it must be public unless it is the API's own host. It gets no key.
    async fn put(&self, app: &SharedApp, url: &str, file: &Upload) -> Result<(), Failure> {
        let parsed = Url::parse(url).map_err(|_| Failure::Upload)?;
        let own = Url::parse(&self.settings.api_base).is_ok_and(|base| base.origin() == parsed.origin());
        let client = match own {
            true => &app.net.api,
            false => net::check_public_url(url).map(|_| &app.net.public).map_err(|_| Failure::Upload)?,
        };
        let request = client.put(parsed).timeout(UPLOAD_TIMEOUT).header("content-type", &file.media_type);
        match request.body(file.bytes.clone()).send().await {
            Ok(r) if r.status().is_success() => Ok(()),
            _ => Err(Failure::Upload),
        }
    }

    // ---- Key health ----

    pub fn key_state(&self, app: &SharedApp, key: &Key) -> KeyState {
        let known = app.store.kv_get(KEYS_NS, &key.env).ok().flatten();
        let known = known.and_then(|text| serde_json::from_str::<Known>(&text).ok());
        known.filter(|k| k.version == key.version()).map_or(KeyState::Unchecked, |k| k.state)
    }

    /// An answered read proves the key, but says nothing about what it may write.
    fn note_readable(&self, app: &SharedApp, key: &Key) {
        if matches!(self.key_state(app, key), KeyState::Unchecked | KeyState::Rejected | KeyState::Error) {
            self.note_key(app, key, KeyState::Ok);
        }
    }

    /// Remembers the state of a key. The owner hears once about a value that Capy refuses, until it works again.
    pub fn note_key(&self, app: &SharedApp, key: &Key, state: KeyState) {
        let before = self.key_state(app, key);
        if before == state {
            return;
        }
        let row = json!(Known { version: key.version(), state }).to_string();
        if let Err(e) = app.store.kv_set(KEYS_NS, &key.env, &row) {
            tracing::warn!(key = key.env, "key state not saved: {e}");
        }
        let notice = format!("{}:key:{}", self.name(), key.env);
        if !state.is_bad() {
            if state == KeyState::Ok {
                notices::clear(app, &notice);
            }
            return;
        }
        audit::record(
            app,
            audit::Entry {
                origin: self.name().into(),
                destination: self.name().into(),
                action: "credential_rejected".into(),
                target: key.env.clone(),
                outcome: "failed".into(),
                detail: state.as_str().into(),
                ..Default::default()
            },
        );
        if before.is_bad() {
            return;
        }
        let what = match state {
            KeyState::NoDeviceAccess => "may not use the device of a thread it writes to",
            KeyState::NoProjectAccess => "has no access to a project it is used for",
            _ => "is not accepted any more",
        };
        let how = match self.replacement_link(app, &key.env) {
            Some(link) => format!("Enter a new one here: {link}"),
            None => "Enter a new one, or give it access in Capy.".into(),
        };
        notices::raise(app, &notice, &format!("The Capy key {} {what}. {how}", key.env), json!({"name": key.env}));
    }

    fn replacement_link(&self, app: &SharedApp, env: &str) -> Option<String> {
        let label = if env == READ_KEY { "Capy API key" } else { "Capy key for sending" };
        let field = claims::Field { name: env.into(), label: label.into(), kind: claims::Kind::Token };
        let then = claims::Then { owner: self.name().into(), data: json!({"key": env}) };
        match claims::create_replacement_link(app, label, vec![field], then) {
            Ok((url, _)) => Some(url),
            Err(e) => {
                tracing::debug!("no link for a refused key: {e}");
                None
            }
        }
    }

    /// Asks Capy about every key: the Captain list for all, and the right to write for those that send.
    pub async fn check_keys(&self, app: &SharedApp) {
        for key in self.settings.all_keys(app) {
            let path = "/captains";
            let listed = self.request(app, &key, Method::GET, path, &[("limit", "50")], None, true, ATTEMPTS).await;
            let state = match &listed {
                Err(f) => KeyState::of(f),
                Ok(_) if key.env == READ_KEY && !self.settings.personal => KeyState::Ok,
                Ok(page) => self.may_write(app, &key, page).await,
            };
            // An outage does not make a known state unknown.
            if state != KeyState::Error || !self.key_state(app, &key).is_bad() {
                self.note_key(app, &key, state);
            }
        }
    }

    async fn may_write(&self, app: &SharedApp, key: &Key, captains: &Value) -> KeyState {
        let routed = match self.routed(app, None, None) {
            Some(place) if place.kind == "captain" => self.captain(app, &place.id).await.ok().map(|c| c.id),
            Some(place) if place.kind == "thread" => Some(place.id),
            _ => None,
        };
        let first = || list(captains).iter().find_map(|c| c["id"].as_str().map(str::to_string));
        let Some(thread) = routed.or_else(first).filter(|id| path_id(id).is_ok()) else { return KeyState::Ok };
        let path = format!("/threads/{thread}/messages/{NO_MESSAGE}/send-now");
        match self.request(app, key, Method::POST, &path, &[], None, true, ATTEMPTS).await {
            Err(f) if f.is_refusal() => KeyState::of(&f),
            Err(f) if f.status() == 404 => KeyState::NoProjectAccess,
            Err(f) if f.is_unclear() => KeyState::Error,
            _ => KeyState::Ok,
        }
    }
}

fn not_there() -> Failure {
    Failure::Status { status: 404, tag: String::new(), retry_after: None }
}

pub(super) fn list(page: &Value) -> Vec<Value> {
    page["items"].as_array().cloned().unwrap_or_default()
}
