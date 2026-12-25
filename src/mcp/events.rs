//! MCP events extension (docs/spec/11-mcp.md section 5): signed webhooks that tell a subscriber about new messages.
//!
//! A subscription remembers the last inbox cursor it looked at, so nothing is lost between a message and its event,
//! whatever happens to the process. Events carry identifiers only.

use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{
        access, agents, audit, conversations,
        delivery::{self, Signing, Unanswered},
        inbox, notices,
    },
    net,
    types::{AuthKind, Caller, Trust},
    util,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, Semaphore, broadcast};
use url::Url;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event_subscriptions (
    id TEXT PRIMARY KEY, agent TEXT NOT NULL, client_id TEXT NOT NULL,
    caller TEXT NOT NULL,            -- the subscriber, checked again before every delivery
    mailbox TEXT NOT NULL, url TEXT NOT NULL,
    mode TEXT NOT NULL,              -- v1a, v1, dual
    secret BLOB, old_secret BLOB, old_secret_until REAL NOT NULL DEFAULT 0,
    seen INTEGER NOT NULL,           -- last inbox cursor turned into events
    active INTEGER NOT NULL DEFAULT 1, expires_at REAL NOT NULL, updated_at REAL NOT NULL,
    last_delivery_at REAL, last_error TEXT, failed_since REAL
);
CREATE TABLE IF NOT EXISTS event_queue (
    subscription TEXT NOT NULL REFERENCES event_subscriptions(id) ON DELETE CASCADE,
    cursor INTEGER NOT NULL, conversation TEXT NOT NULL, event_id TEXT NOT NULL, body TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0, next_at REAL NOT NULL, dead_at REAL,
    PRIMARY KEY (subscription, cursor)
);
CREATE INDEX IF NOT EXISTS event_queue_due ON event_queue(next_at) WHERE dead_at IS NULL;
CREATE TABLE IF NOT EXISTS event_callbacks (
    agent TEXT NOT NULL, client_id TEXT NOT NULL, url TEXT NOT NULL, verified_at REAL NOT NULL,
    PRIMARY KEY (agent, client_id, url)
);
";

const EVENT: &str = "switchboard.message.created";
const DAY: f64 = 86_400.0;
const MAX_LIFETIME: f64 = 7.0 * DAY;
const OLD_SECRET: f64 = 3_600.0;
const KEEP_DEAD: f64 = 30.0 * DAY;
const REPLAY: usize = 200;
const PAGE: u32 = 200;
/// Covers the whole attempt.
const TIMEOUT: Duration = Duration::from_secs(10);
const CHALLENGE_MAX: usize = 64 << 10;
/// Wait after each attempt. The last one only matters when the process dies during the fifth attempt.
const BACKOFF: [f64; 5] = [15.0, 60.0, 240.0, 540.0, 60.0];
const PARALLEL: usize = 32;
/// Unit tests deliver to a server on loopback.
const LOCAL: bool = cfg!(test);

pub struct State {
    /// Subscriptions being created, refreshed or removed right now.
    busy: Mutex<HashSet<String>>,
    /// Something new is due.
    wake: Arc<Notify>,
    slots: Arc<Semaphore>,
}

impl Default for State {
    fn default() -> Self {
        Self { busy: Default::default(), wake: Default::default(), slots: Arc::new(Semaphore::new(PARALLEL)) }
    }
}

fn unknown_event() -> Error {
    Error::new(404, "event_unknown", "NotFound")
}
fn no_access() -> Error {
    Error::new(403, "event_forbidden", "Forbidden")
}
/// `code` is `callback:<reason>`; `status` is the callback's own answer for `http_error`.
fn callback_error(code: &'static str, status: u16) -> Error {
    Error::new(status, code, "CallbackEndpointError")
}

/// The JSON-RPC error object for a failure of this extension or of tasks.
pub fn rpc_error(e: &Error) -> Value {
    if let Some(reason) = e.code.strip_prefix("callback:") {
        let mut data = json!({"reason": reason});
        if reason == "http_error" {
            data["status"] = e.status.into();
        }
        return json!({"code": -32015, "message": e.message, "data": data});
    }
    match e.code {
        "event_unknown" => json!({"code": -32023, "message": e.message, "data": {"kind": "event"}}),
        "event_forbidden" => json!({"code": -32024, "message": e.message}),
        "event_unsupported" => json!({"code": -32026, "message": e.message, "data": {"feature": "deliveryMode"}}),
        "signing_key_unavailable" => json!({"code": -32603, "message": "The stored signing key cannot be read."}),
        _ if e.status >= 500 => {
            tracing::error!(code = e.code, "{}", e.message);
            json!({"code": -32603, "message": "Internal error"})
        }
        _ => json!({"code": -32602, "message": e.message}),
    }
}

/// Handles a JSON-RPC method of this extension, or returns `None` when the method is not one of its own. Pass errors
/// through [`rpc_error`].
pub async fn method(
    app: &SharedApp,
    who: &Caller,
    _session: Option<&str>,
    method: &str,
    params: &Value,
) -> Option<Result<Value>> {
    Some(match method {
        "events/list" => list(who, params),
        "events/subscribe" => subscribe(app, who, params).await,
        "events/unsubscribe" => unsubscribe(app, who, params),
        _ => return None,
    })
}

/// Capability members for the `initialize` result; merge `extensions` with those of other extensions.
pub fn capabilities(_app: &SharedApp) -> Value {
    json!({"extensions": {"io.modelcontextprotocol/events": {}}, "events": {}})
}

/// Signed in with a key of its own that may read an inbox.
fn may_use(who: &Caller) -> bool {
    matches!(who.auth, AuthKind::Key | AuthKind::Oauth | AuthKind::Connect)
        && who.limits.tools.as_ref().is_none_or(|t| t.iter().any(|t| t == "inbox"))
}

fn list(who: &Caller, params: &Value) -> Result<Value> {
    let first_page = match &params["cursor"] {
        Value::Null => true,
        Value::String(_) => false,
        _ => return Err(Error::invalid("cursor must be a string.")),
    };
    if !first_page || !may_use(who) {
        return Ok(json!({"events": []}));
    }
    let object = |names: &[&str]| {
        let properties: Map<_, _> = names.iter().map(|n| (n.to_string(), json!({"type": "string"}))).collect();
        json!({"type": "object", "properties": properties, "required": names, "additionalProperties": false})
    };
    Ok(json!({"events": [{
        "name": EVENT,
        "description": "A message arrived in a mailbox. The event names the message; read it with get_message.",
        "delivery": ["webhook"],
        "inputSchema": object(&["mailbox_id"]),
        "payloadSchema": object(&["mailbox_id", "message_id", "conversation", "kind"]),
    }]}))
}

/// The members that identify a subscription together with its caller.
struct Selector {
    mailbox: String,
    url: Url,
}

fn selector(params: &Value) -> Result<Selector> {
    let mailbox = event_mailbox(params)?;
    let url = params["delivery"]["url"].as_str().ok_or_else(|| Error::invalid("Give delivery.url as a string."))?;
    Ok(Selector { mailbox, url: callback_url(url)? })
}

fn event_mailbox(params: &Value) -> Result<String> {
    match &params["name"] {
        Value::String(name) if name == EVENT => {}
        Value::String(_) => return Err(unknown_event()),
        _ => return Err(Error::invalid("Give name as a string.")),
    }
    let mailbox = params["arguments"].as_object().filter(|a| a.len() == 1).and_then(|a| a.get("mailbox_id")?.as_str());
    mailbox.map(str::to_string).ok_or_else(|| Error::invalid("Give arguments with mailbox_id and nothing else."))
}

fn callback_url(url: &str) -> Result<Url> {
    if LOCAL && url.starts_with("http://127.0.0.1:") {
        return Url::parse(url).map_err(|_| Error::invalid("not a valid URL"));
    }
    // Hosts that are not public are reported as such, unlike addresses that no server could have.
    let parsed = delivery::check_url(url, true)?;
    delivery::check_url(url, false).map_err(|_| callback_error("callback:blocked_destination", 0))?;
    Ok(parsed)
}

/// Id of a new subscription.
fn new_id(who: &Caller, s: &Selector) -> String {
    let parts = json!([who.agent, who.client_id, s.url.as_str(), EVENT, {"mailbox_id": s.mailbox}]);
    format!("sub_{}", &util::sha256_hex(parts.to_string())[..32])
}

/// Id of the subscription that `s` names. One made before the agent was renamed keeps its id.
fn subscription_id(app: &SharedApp, who: &Caller, s: &Selector) -> Result<String> {
    let sql = "SELECT id FROM event_subscriptions WHERE agent=?1 AND client_id=?2 AND mailbox=?3 AND url=?4";
    let by = [&who.agent, &who.client_id, &s.mailbox, s.url.as_str()];
    let stored = app.store.with(|c| Ok(c.query_row(sql, by, |r| r.get(0)).optional()?))?;
    Ok(stored.unwrap_or_else(|| new_id(who, s)))
}

/// Moves subscriptions of and to a renamed agent. Runs inside the caller's transaction.
pub fn rename_agent(c: &Connection, from: &str, to: &str) -> Result<()> {
    c.execute("UPDATE event_subscriptions SET mailbox=?2 WHERE mailbox=?1", [from, to])?;
    c.execute("UPDATE event_subscriptions SET caller=json_set(caller, '$.agent', ?2) WHERE agent=?1", [from, to])?;
    Ok(())
}

/// Its own mailbox, or for the unrestricted owner that of any known agent.
fn may_watch(app: &SharedApp, who: &Caller, mailbox: &str) -> Result<bool> {
    Ok(may_use(who) && (mailbox == who.agent || (who.owner && agents::is_known(app, mailbox)?)))
}

#[derive(Debug, Clone, PartialEq)]
enum Wish {
    /// Nothing said: keep what is stored, `v1a` for a new subscription.
    Keep,
    V1a,
    V1,
    Dual(String),
}

fn signing(delivery: &Value) -> Result<Wish> {
    match (&delivery["signing"], &delivery["secret"]) {
        (Value::Null, Value::Null) => Ok(Wish::Keep),
        (Value::Null, Value::String(secret)) => {
            let bytes = secret.strip_prefix("whsec_").and_then(util::b64_decode).map_or(0, |b| b.len());
            if (24..=64).contains(&bytes) {
                Ok(Wish::Dual(secret.clone()))
            } else {
                Err(Error::invalid("delivery.secret is whsec_ and the base64 form of 24 to 64 bytes."))
            }
        }
        (Value::String(s), Value::Null) if s == "v1a" => Ok(Wish::V1a),
        (Value::String(s), Value::Null) if s == "v1" => Ok(Wish::V1),
        _ => Err(Error::invalid("Give delivery.signing as v1a or v1, or a delivery.secret, not both.")),
    }
}

fn request_cursor(value: &Value) -> Result<Option<i64>> {
    let bad = || Error::invalid("cursor is 0 or a message id such as msg_12.");
    let text = match value {
        Value::Null => return Ok(None),
        Value::String(s) => s.strip_prefix("msg_").filter(|n| *n != "0").unwrap_or(s),
        _ => return Err(bad()),
    };
    let plain = text == "0" || (text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0'));
    text.parse().ok().filter(|_| plain).map(Some).ok_or_else(bad)
}

fn lifetime(value: &Value) -> Result<f64> {
    match value {
        Value::Null => Ok(DAY),
        v => match v.as_u64() {
            Some(ms) if ms > 0 => Ok((ms as f64 / 1000.0).min(MAX_LIFETIME)),
            _ => Err(Error::invalid("ttlMs is a positive whole number of milliseconds.")),
        },
    }
}

#[derive(Debug, Clone)]
struct Subscription {
    id: String,
    caller: Caller,
    mailbox: String,
    url: String,
    mode: String,
    secret: Option<Vec<u8>>,
    old_secret: Option<Vec<u8>>,
    old_secret_until: f64,
    seen: i64,
    active: bool,
    expires_at: f64,
    last_delivery_at: Option<f64>,
    last_error: Option<String>,
    failed_since: Option<f64>,
}

const COLUMNS: &str = "id, caller, mailbox, url, mode, secret, old_secret, old_secret_until, seen, active, expires_at, \
                       last_delivery_at, last_error, failed_since";

impl Subscription {
    fn read(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        let caller: String = r.get(1)?;
        Ok(Self {
            id: r.get(0)?,
            caller: serde_json::from_str(&caller)
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, e.into()))?,
            mailbox: r.get(2)?,
            url: r.get(3)?,
            mode: r.get(4)?,
            secret: r.get(5)?,
            old_secret: r.get(6)?,
            old_secret_until: r.get(7)?,
            seen: r.get(8)?,
            active: r.get(9)?,
            expires_at: r.get(10)?,
            last_delivery_at: r.get(11)?,
            last_error: r.get(12)?,
            failed_since: r.get(13)?,
        })
    }

    fn get(app: &SharedApp, id: &str) -> Result<Option<Self>> {
        let sql = format!("SELECT {COLUMNS} FROM event_subscriptions WHERE id=?1");
        app.store.with(|c| Ok(c.query_row(&sql, [id], Self::read).optional()?))
    }

    fn all_active(app: &SharedApp) -> Result<Vec<Self>> {
        let sql = format!("SELECT {COLUMNS} FROM event_subscriptions WHERE active");
        app.store.with(|c| {
            let mut q = c.prepare(&sql)?;
            let rows = q.query_map([], Self::read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    fn context(&self) -> String {
        format!("event-secret:{}", self.id)
    }

    fn open_secret(&self, app: &SharedApp, sealed: &[u8]) -> Result<String> {
        let plain = app.sealer.open(&self.context(), sealed).ok().and_then(|b| String::from_utf8(b).ok());
        plain.ok_or_else(|| Error::new(503, "signing_key_unavailable", "The secret of a subscription cannot be read."))
    }

    fn signing(&self, app: &SharedApp) -> Result<Signing> {
        let old = self.old_secret.iter().filter(|_| self.old_secret_until > util::now());
        let secrets = || self.secret.iter().chain(old).map(|s| self.open_secret(app, s)).collect::<Result<_>>();
        Ok(match self.mode.as_str() {
            "v1" => Signing::V1(secrets()?),
            "dual" => Signing::Dual(secrets()?),
            _ => Signing::V1a,
        })
    }

    /// Applies the wish of a request. Returns the secret when one was made here.
    fn set_signing(&mut self, app: &SharedApp, wish: Wish) -> Result<Option<String>> {
        let mut made = None;
        match wish {
            Wish::Keep => {}
            Wish::V1a => (self.mode, self.secret, self.old_secret) = ("v1a".into(), None, None),
            Wish::V1 => {
                self.mode = "v1".into();
                if self.secret.is_none() {
                    let secret = format!("whsec_{}", util::b64(util::random_bytes::<32>()));
                    self.secret = Some(app.sealer.seal(&self.context(), secret.as_bytes()));
                    made = Some(secret);
                }
            }
            Wish::Dual(secret) => {
                self.mode = "dual".into();
                let stored = self.secret.as_ref().map(|s| self.open_secret(app, s)).transpose()?;
                if !stored.is_some_and(|s| util::ct_eq(s, &secret)) {
                    self.old_secret = self.secret.take();
                    self.old_secret_until = util::now() + OLD_SECRET;
                    self.secret = Some(app.sealer.seal(&self.context(), secret.as_bytes()));
                }
            }
        }
        Ok(made)
    }

    /// State before a refresh, as the subscriber sees it.
    fn status(&self) -> Value {
        let mut out = json!({
            "active": self.active && self.expires_at > util::now(),
            "lastDeliveryAt": self.last_delivery_at.map(zulu), "lastError": self.last_error,
        });
        if let Some(at) = self.failed_since {
            out["failedSince"] = zulu(at).into();
        }
        out
    }

    fn save(&self, c: &Connection) -> Result<()> {
        c.execute(
            "INSERT INTO event_subscriptions (id, agent, client_id, caller, mailbox, url, mode, secret, old_secret,
                                              old_secret_until, seen, active, expires_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,1,?12,?13)
             ON CONFLICT(id) DO UPDATE SET caller=excluded.caller, mode=excluded.mode, secret=excluded.secret,
                old_secret=excluded.old_secret, old_secret_until=excluded.old_secret_until,
                seen=CASE active WHEN 1 THEN seen ELSE excluded.seen END, active=1,
                expires_at=excluded.expires_at, updated_at=excluded.updated_at",
            params![
                self.id,
                self.caller.agent,
                self.caller.client_id,
                serde_json::to_string(&self.caller)?,
                self.mailbox,
                self.url,
                self.mode,
                self.secret,
                self.old_secret,
                self.old_secret_until,
                self.seen,
                self.expires_at,
                util::now()
            ],
        )?;
        Ok(())
    }

    /// Keeps the caller's own rights while looking into the subscribed mailbox.
    fn viewer(&self) -> Caller {
        Caller { agent: self.mailbox.clone(), ..self.caller.clone() }
    }
}

/// Times of this extension end in `Z`.
fn zulu(ts: f64) -> String {
    util::iso(ts).replace("+00:00", "Z")
}

struct Busy<'a>(&'a SharedApp, String);

impl<'a> Busy<'a> {
    fn take(app: &'a SharedApp, id: &str) -> Result<Self> {
        if app.mcp.events.busy.lock().unwrap_or_else(|e| e.into_inner()).insert(id.into()) {
            return Ok(Self(app, id.into()));
        }
        Err(Error::new(403, "event_forbidden", "Another request is changing this subscription. Try again."))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.mcp.events.busy.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.1);
    }
}

async fn subscribe(app: &SharedApp, who: &Caller, params: &Value) -> Result<Value> {
    if !may_use(who) {
        return Err(no_access());
    }
    let mailbox = event_mailbox(params)?;
    if !may_watch(app, who, &mailbox)? {
        return Err(no_access());
    }
    match &params["delivery"]["mode"] {
        Value::String(mode) if mode == "webhook" => {}
        Value::String(_) => return Err(Error::new(400, "event_unsupported", "Unsupported")),
        _ => return Err(Error::invalid("Give delivery with mode webhook and a url.")),
    }
    let wish = signing(&params["delivery"])?;
    let cursor = request_cursor(&params["cursor"])?;
    let lifetime = lifetime(&params["ttlMs"])?;
    let selector = selector(params)?;
    let id = subscription_id(app, who, &selector)?;
    let _busy = Busy::take(app, &id)?;

    let before = Subscription::get(app, &id)?;
    let newest = inbox::latest(app, &mailbox)?;
    let mut now = before.clone().unwrap_or_else(|| Subscription {
        id: id.clone(),
        caller: who.clone(),
        mailbox,
        url: selector.url.to_string(),
        mode: "v1a".into(),
        secret: None,
        old_secret: None,
        old_secret_until: 0.0,
        seen: newest,
        active: false,
        expires_at: 0.0,
        last_delivery_at: None,
        last_error: None,
        failed_since: None,
    });
    let live = now.active && now.expires_at > util::now();
    now.caller = who.clone();
    now.expires_at = util::now() + lifetime;
    let secret = now.set_signing(app, wish)?;
    if let Err((e, reason)) = check_callback(app, &now, &selector.url).await {
        if before.is_some() {
            note_failure(app, &id, reason)?;
        }
        return Err(e);
    }

    // Items after `seen` reach the queue by themselves; only older ones are replayed.
    if !live {
        now.seen = newest;
    }
    let replay = cursor.map(|after| replay(app, &now, after)).transpose()?;
    app.store.tx(|c| {
        if !live {
            c.execute("DELETE FROM event_queue WHERE subscription=?1", [&id])?;
            c.execute("UPDATE event_subscriptions SET active=0 WHERE id=?1", [&id])?;
        }
        now.save(c)?;
        replay.iter().flat_map(|r| &r.items).try_for_each(|item| enqueue(c, &now, item))
    })?;
    app.mcp.events.wake.notify_one();
    audit::record(app, audit::Entry::by(who, "mcp", "events_subscribe").target(&id));

    let mut out = json!({
        "id": id, "refreshBefore": zulu(now.expires_at),
        "cursor": replay.as_ref().and_then(|r| r.last).map(|n| format!("msg_{n}")),
        "truncated": replay.is_some_and(|r| r.truncated),
    });
    if let Some(secret) = secret {
        out["secret"] = secret.into();
    }
    if let Some(before) = before {
        out["deliveryStatus"] = before.status();
    }
    Ok(out)
}

struct Replay {
    items: Vec<Value>,
    last: Option<i64>,
    truncated: bool,
}

/// The oldest items after the request's cursor, up to where live delivery starts.
fn replay(app: &SharedApp, sub: &Subscription, after: i64) -> Result<Replay> {
    let viewer = sub.viewer();
    let mut items = vec![];
    let mut position = after;
    while items.len() <= REPLAY {
        let page = inbox::after(app, &viewer, position, PAGE)?;
        let Some(last) = page.last().and_then(cursor_of) else { break };
        items.extend(page.into_iter().filter(|i| cursor_of(i).is_some_and(|n| n <= sub.seen) && notifies(sub, i)));
        if last <= position || last >= sub.seen {
            break;
        }
        position = last;
    }
    let truncated = items.len() > REPLAY;
    items.truncate(REPLAY);
    let last = items.last().and_then(cursor_of).or(Some(after).filter(|n| *n > 0));
    Ok(Replay { items, last, truncated })
}

fn cursor_of(item: &Value) -> Option<i64> {
    item["cursor"].as_i64()
}

/// Background items, what the mailbox's own agent wrote and notices about events that failed raise no event.
fn notifies(sub: &Subscription, item: &Value) -> bool {
    !matches!(item["kind"].as_str(), Some("context" | "watch_digest"))
        && item["from"]["agent"].as_str() != Some(sub.mailbox.as_str())
        && item["from"]["origin"] != notices::EVENTS_ORIGIN
}

fn enqueue(c: &Connection, sub: &Subscription, item: &Value) -> Result<()> {
    let Some(cursor) = cursor_of(item) else { return Ok(()) };
    let event_id = format!("crabwire_evt_{}", &util::sha256_hex(format!("{}:{cursor}", sub.id))[..24]);
    let message = format!("msg_{cursor}");
    let conversation = item["handle"].as_str().unwrap_or_default();
    let at = item["at"].as_str().and_then(util::parse_iso).unwrap_or_else(util::now);
    // Members are in sorted order and hold identifiers only, so the text is ASCII.
    let body = json!({
        "cursor": message,
        "data": {
            "conversation": conversation, "kind": item["kind"], "mailbox_id": sub.mailbox, "message_id": message,
        },
        "eventId": event_id, "name": EVENT, "timestamp": zulu(at),
    });
    c.execute(
        "INSERT INTO event_queue (subscription, cursor, conversation, event_id, body, next_at)
         VALUES (?1,?2,?3,?4,?5,?6)
         ON CONFLICT DO UPDATE SET attempts=0, next_at=excluded.next_at, dead_at=NULL WHERE dead_at IS NOT NULL",
        params![sub.id, cursor, conversation, event_id, body.to_string(), util::now()],
    )?;
    Ok(())
}

fn unsubscribe(app: &SharedApp, who: &Caller, params: &Value) -> Result<Value> {
    let given = match &params["id"] {
        Value::Null => None,
        Value::String(id) if is_subscription_id(id) => Some(id.clone()),
        _ => return Err(Error::invalid("id is the subscription id that events/subscribe returned.")),
    };
    let named = ["name", "arguments", "delivery"].iter().any(|k| !params[*k].is_null());
    let derived = if named { Some(subscription_id(app, who, &selector(params)?)?) } else { None };
    let id = match (given, derived) {
        (Some(a), Some(b)) if a != b => return Err(Error::invalid("id and the other members name two subscriptions.")),
        (Some(id), _) | (None, Some(id)) => id,
        (None, None) => return Err(Error::invalid("Give id, or name, arguments and delivery.")),
    };
    let _busy = Busy::take(app, &id)?;
    let removed = app.store.with(|c| {
        Ok(c.execute(
            "DELETE FROM event_subscriptions WHERE id=?1 AND agent=?2 AND client_id=?3",
            [&id, &who.agent, &who.client_id],
        )?)
    })?;
    if removed > 0 {
        notices::clear(app, &notice_key(&id));
        audit::record(app, audit::Entry::by(who, "mcp", "events_unsubscribe").target(id));
    }
    Ok(json!({}))
}

fn is_subscription_id(id: &str) -> bool {
    id.strip_prefix("sub_")
        .is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn client(app: &SharedApp) -> &reqwest::Client {
    if LOCAL { &app.net.api } else { &app.net.public }
}

/// How an attempt failed: `lastError` for the subscriber.
fn last_error(e: Unanswered) -> &'static str {
    match e {
        Unanswered::Timeout => "timeout",
        Unanswered::Tls => "tls_error",
        Unanswered::Blocked | Unanswered::Unreachable => "connection_refused",
    }
}

fn status_error(status: u16) -> &'static str {
    match status {
        500.. => "http_5xx",
        400.. => "http_4xx",
        _ => "callback_unreadable",
    }
}

/// Proves that whoever runs the callback wants the events. The error comes with the `lastError` it leaves behind.
async fn check_callback(app: &SharedApp, sub: &Subscription, url: &Url) -> Result<(), (Error, &'static str)> {
    let internal = |e: Error| (e, "callback_unreadable");
    let who = &sub.caller;
    let known = app
        .store
        .with(|c| {
            let sql = "SELECT 1 FROM event_callbacks WHERE agent=?1 AND client_id=?2 AND url=?3 AND verified_at>?4";
            Ok(c.prepare(sql)?.exists(params![who.agent, who.client_id, url.as_str(), util::now() - DAY])?)
        })
        .map_err(internal)?;
    if known {
        return check_address(url).await.map_err(|e| (e, "connection_refused"));
    }
    match tokio::time::timeout(TIMEOUT, challenge(app, sub, url)).await {
        Ok(result) => result?,
        Err(_) => return Err((callback_error("callback:timeout", 0), "timeout")),
    }
    app.store
        .with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO event_callbacks VALUES (?1,?2,?3,?4)",
                params![who.agent, who.client_id, url.as_str(), util::now()],
            )?;
            Ok(())
        })
        .map_err(internal)
}

async fn check_address(url: &Url) -> Result<()> {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    let lookup = tokio::net::lookup_host((host, url.port_or_known_default().unwrap_or(443)));
    match tokio::time::timeout(TIMEOUT, lookup).await {
        Err(_) => Err(callback_error("callback:timeout", 0)),
        Ok(Err(_)) => Err(callback_error("callback:unreachable", 0)),
        Ok(Ok(mut found)) => {
            let public = LOCAL || found.all(|a| net::is_public(a.ip()));
            if public { Ok(()) } else { Err(callback_error("callback:blocked_destination", 0)) }
        }
    }
}

async fn challenge(app: &SharedApp, sub: &Subscription, url: &Url) -> Result<(), (Error, &'static str)> {
    let secret = util::token(32);
    let body = json!({"challenge": secret, "type": "verification"}).to_string();
    let id = format!("msg_verification_{}", hex::encode(util::random_bytes::<12>()));
    let headers = signed_headers(app, sub, &id, "verification", body.as_bytes());
    let headers = headers.map_err(|e| (e, "callback_unreadable"))?;
    let answer = delivery::post(client(app), url.clone(), headers, body.into_bytes(), TIMEOUT).await;
    let mut answer = answer.map_err(|e| {
        let code = match e {
            Unanswered::Timeout => "callback:timeout",
            Unanswered::Blocked => "callback:blocked_destination",
            Unanswered::Tls | Unanswered::Unreachable => "callback:unreachable",
        };
        (callback_error(code, 0), last_error(e))
    })?;
    let status = answer.status();
    if status.is_redirection() {
        return Err((callback_error("callback:redirect", 0), "callback_unreadable"));
    }
    if !status.is_success() {
        return Err((callback_error("callback:http_error", status.as_u16()), status_error(status.as_u16())));
    }
    let failed = |reason| (callback_error("callback:challenge_failed", 0), reason);
    let mut text = vec![];
    while let Some(chunk) = answer.chunk().await.map_err(|_| failed("callback_unreadable"))? {
        text.extend_from_slice(&chunk);
        if text.len() > CHALLENGE_MAX {
            return Err(failed("callback_unreadable"));
        }
    }
    let answer: Value = serde_json::from_slice(&text).map_err(|_| failed("callback_unreadable"))?;
    if answer["challenge"].as_str().is_some_and(|c| util::ct_eq(c, &secret)) {
        Ok(())
    } else {
        Err(failed("challenge_failed"))
    }
}

/// Logs the body for `event_get` and signs it with a fresh time.
fn signed_headers(
    app: &SharedApp,
    sub: &Subscription,
    id: &str,
    kind: &str,
    body: &[u8],
) -> Result<Vec<(String, String)>> {
    let signing = sub.signing(app)?;
    delivery::log(app, id, kind, Some(&sub.caller.agent), Trust::OwnerAgent, body)?;
    let mut headers = delivery::sign(app, &signing, id, util::now() as i64, body)?;
    for (name, value) in [
        ("content-type", "application/json"),
        ("x-mcp-subscription-id", sub.id.as_str()),
        ("accept-encoding", "identity"),
        ("user-agent", "crabwire-Webhook"),
    ] {
        headers.push((name.into(), value.into()));
    }
    Ok(headers)
}

/// One queued event, claimed for one attempt.
#[derive(Debug, Clone)]
struct Job {
    subscription: String,
    cursor: i64,
    conversation: String,
    event_id: String,
    body: String,
    /// This attempt included.
    attempts: u32,
}

/// Turns new messages into events and sends what is due. Ends with the application.
pub fn start(app: &SharedApp) {
    let (weak, wake) = (Arc::downgrade(app), app.mcp.events.wake.clone());
    let mut changes = app.bus.subscribe();
    tokio::spawn(async move {
        while let Some(app) = weak.upgrade() {
            if let Err(e) = sweep(&app).and_then(|()| collect(&app)).and_then(|()| dispatch(&app)) {
                tracing::warn!("events: {e}");
            }
            let wait = next_due(&app);
            drop(app);
            tokio::select! {
                open = new_item(&mut changes) => if !open { return },
                () = wake.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    });
}

/// Returns at the next inbox item, or after some may have been missed. False when the application is gone.
async fn new_item(changes: &mut broadcast::Receiver<Event>) -> bool {
    loop {
        match changes.recv().await {
            Ok(Event::Item { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => return false,
            Ok(_) => {}
        }
    }
}

/// Time until something is due. With every slot taken, the end of a delivery wakes the loop.
fn next_due(app: &SharedApp) -> Duration {
    const IDLE: f64 = 30.0;
    let due = app.store.with(|c| {
        Ok(c.query_row("SELECT MIN(next_at) FROM event_queue WHERE dead_at IS NULL", [], |r| {
            r.get::<_, Option<f64>>(0)
        })?)
    });
    let wait = due.ok().flatten().map_or(IDLE, |at| (at - util::now()).clamp(0.0, IDLE));
    let busy = app.mcp.events.slots.available_permits() == 0;
    Duration::from_secs_f64(if busy { IDLE } else { wait.max(0.05) })
}

/// Ends subscriptions that ran out and forgets old dead letters.
fn sweep(app: &SharedApp) -> Result<()> {
    let now = util::now();
    app.store.tx(|c| {
        c.execute(
            "DELETE FROM event_queue WHERE dead_at IS NULL AND subscription IN
             (SELECT id FROM event_subscriptions WHERE active AND expires_at<=?1)",
            [now],
        )?;
        c.execute("UPDATE event_subscriptions SET active=0, updated_at=?1 WHERE active AND expires_at<=?1", [now])?;
        c.execute("DELETE FROM event_queue WHERE dead_at<=?1", [now - KEEP_DEAD])?;
        c.execute("DELETE FROM event_subscriptions WHERE NOT active AND updated_at<=?1", [now - KEEP_DEAD])?;
        c.execute("DELETE FROM event_callbacks WHERE verified_at<=?1", [now - DAY])?;
        Ok(())
    })
}

/// Queues events for the items that arrived since each subscription last looked.
fn collect(app: &SharedApp) -> Result<()> {
    for mut sub in Subscription::all_active(app)? {
        let Some(caller) = access::current(app, &sub.caller)? else {
            deactivate(app, &sub.id)?;
            continue;
        };
        sub.caller = caller;
        let viewer = sub.viewer();
        let mut seen = sub.seen;
        loop {
            let page = inbox::after(app, &viewer, seen, PAGE)?;
            let Some(last) = page.last().and_then(cursor_of).filter(|n| *n > seen) else { break };
            app.store.tx(|c| {
                let moved = c.execute(
                    "UPDATE event_subscriptions SET seen=?2 WHERE id=?1 AND active AND seen<?2",
                    params![sub.id, last],
                )?;
                let new = page.iter().filter(|i| moved > 0 && notifies(&sub, i));
                new.into_iter().try_for_each(|item| enqueue(c, &sub, item))
            })?;
            seen = last;
        }
    }
    Ok(())
}

/// Starts one task per due event, as many as there are free slots.
fn dispatch(app: &SharedApp) -> Result<()> {
    while let Ok(slot) = app.mcp.events.slots.clone().try_acquire_owned() {
        let Some(job) = claim(app)? else { break };
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = deliver(&app, &job).await {
                tracing::warn!(subscription = job.subscription, "event not delivered: {e}");
            }
            drop(slot);
            app.mcp.events.wake.notify_one();
        });
    }
    Ok(())
}

/// Takes the event that has waited longest. The time of the next attempt is stored first, so that a crash cannot cause
/// a tight loop. Events whose attempts were all used up that way become dead letters here.
fn claim(app: &SharedApp) -> Result<Option<Job>> {
    let now = util::now();
    let spent = app.store.with(|c| {
        let mut q = c.prepare(
            "UPDATE event_queue SET dead_at=?1 WHERE dead_at IS NULL AND next_at<=?1 AND attempts>=5
             RETURNING subscription",
        )?;
        Ok(q.query_map([now], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?)
    })?;
    spent.iter().for_each(|id| raise_notice(app, id));
    app.store.tx(|c| {
        let job = c
            .query_row(
                "SELECT subscription, cursor, conversation, event_id, body, attempts FROM event_queue
                 WHERE dead_at IS NULL AND next_at<=?1 ORDER BY next_at, cursor LIMIT 1",
                [now],
                |r| {
                    Ok(Job {
                        subscription: r.get(0)?,
                        cursor: r.get(1)?,
                        conversation: r.get(2)?,
                        event_id: r.get(3)?,
                        body: r.get(4)?,
                        attempts: r.get::<_, u32>(5)? + 1,
                    })
                },
            )
            .optional()?;
        if let Some(job) = &job {
            let next = now + BACKOFF[(job.attempts as usize - 1).min(BACKOFF.len() - 1)];
            c.execute(
                "UPDATE event_queue SET attempts=?3, next_at=?4 WHERE subscription=?1 AND cursor=?2",
                params![job.subscription, job.cursor, job.attempts, next],
            )?;
        }
        Ok(job)
    })
}

async fn deliver(app: &SharedApp, job: &Job) -> Result<()> {
    let Some(sub) = Subscription::get(app, &job.subscription)?.filter(|s| s.active) else {
        return forget(app, job);
    };
    let Some(caller) = access::current(app, &sub.caller)? else {
        return deactivate(app, &sub.id);
    };
    if !may_watch(app, &caller, &sub.mailbox)? {
        // The third-party window takes owner rights away for a while, not for good.
        if sub.mailbox != caller.agent && access::in_third_party_window(app, &caller.agent) {
            return postpone(app, job);
        }
        return deactivate(app, &sub.id);
    }
    match conversations::readable(app, &caller, &job.conversation) {
        Ok(_) => attempt(app, &sub, job).await,
        // Trouble with the store is no answer about access; the event stays queued.
        Err(e) if e.status >= 500 => Err(e),
        Err(_) => forget(app, job),
    }
}

async fn attempt(app: &SharedApp, sub: &Subscription, job: &Job) -> Result<()> {
    let url = Url::parse(&sub.url).map_err(|_| Error::internal("a stored callback address is not valid"))?;
    let body = job.body.as_bytes();
    let headers = signed_headers(app, sub, &job.event_id, "event", body)?;
    match delivery::post(client(app), url, headers, body.to_vec(), TIMEOUT).await {
        Ok(answer) if answer.status().is_success() => delivered(app, sub, job),
        Ok(answer) => {
            let status = answer.status().as_u16();
            note_failure(app, &sub.id, status_error(status))?;
            match status {
                410 => gone(app, sub),
                408 | 429 | 500.. if job.attempts < 5 => Ok(()),
                _ => bury(app, job),
            }
        }
        Err(e) => {
            note_failure(app, &sub.id, last_error(e))?;
            if e != Unanswered::Blocked && job.attempts < 5 { Ok(()) } else { bury(app, job) }
        }
    }
}

fn delivered(app: &SharedApp, sub: &Subscription, job: &Job) -> Result<()> {
    forget(app, job)?;
    app.store.with(|c| {
        c.execute(
            "UPDATE event_subscriptions SET last_delivery_at=?2, last_error=NULL, failed_since=NULL WHERE id=?1",
            params![sub.id, util::now()],
        )?;
        Ok(())
    })?;
    inbox::receipt(app, job.cursor, "mcp_events");
    notices::clear(app, &notice_key(&sub.id));
    Ok(())
}

fn note_failure(app: &SharedApp, id: &str, error: &str) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "UPDATE event_subscriptions SET last_error=?2, failed_since=COALESCE(failed_since,?3) WHERE id=?1",
            params![id, error, util::now()],
        )?;
        Ok(())
    })
}

fn forget(app: &SharedApp, job: &Job) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "DELETE FROM event_queue WHERE subscription=?1 AND cursor=?2",
            params![job.subscription, job.cursor],
        )?;
        Ok(())
    })
}

/// Tries again in a minute without counting this attempt.
fn postpone(app: &SharedApp, job: &Job) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "UPDATE event_queue SET attempts=attempts-1, next_at=?3 WHERE subscription=?1 AND cursor=?2",
            params![job.subscription, job.cursor, util::now() + 60.0],
        )?;
        Ok(())
    })
}

/// Keeps the event as a dead letter and tells the owner.
fn bury(app: &SharedApp, job: &Job) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "UPDATE event_queue SET dead_at=?3 WHERE subscription=?1 AND cursor=?2",
            params![job.subscription, job.cursor, util::now()],
        )?;
        Ok(())
    })?;
    raise_notice(app, &job.subscription);
    Ok(())
}

/// The receiver said it is gone for good.
fn gone(app: &SharedApp, sub: &Subscription) -> Result<()> {
    app.store.tx(|c| {
        let now = util::now();
        c.execute("UPDATE event_subscriptions SET active=0, updated_at=?2 WHERE id=?1", params![sub.id, now])?;
        c.execute("UPDATE event_queue SET dead_at=?2 WHERE subscription=?1 AND dead_at IS NULL", params![sub.id, now])?;
        Ok(())
    })?;
    raise_notice(app, &sub.id);
    Ok(())
}

/// Ends a subscription whose caller lost access. Nobody is told.
fn deactivate(app: &SharedApp, id: &str) -> Result<()> {
    app.store.tx(|c| {
        c.execute("UPDATE event_subscriptions SET active=0, updated_at=?2 WHERE id=?1", params![id, util::now()])?;
        c.execute("DELETE FROM event_queue WHERE subscription=?1 AND dead_at IS NULL", [id])?;
        Ok(())
    })
}

fn notice_key(id: &str) -> String {
    format!("{}{id}", notices::EVENTS)
}

fn raise_notice(app: &SharedApp, id: &str) {
    let Ok(Some(sub)) = Subscription::get(app, id) else { return };
    let host = Url::parse(&sub.url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    let text = format!("Events for the mailbox {} do not reach {host}. Check the receiver.", sub.mailbox);
    notices::raise(app, &notice_key(id), &text, json!({"subscription": id, "error": sub.last_error}));
    let entry = audit::Entry::by(&sub.caller, "mcp", "events_dead_letter").target(id);
    audit::record(app, entry.outcome("failed", sub.last_error.unwrap_or_default()));
}

#[cfg(test)]
mod tests;
