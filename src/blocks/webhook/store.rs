//! Hooks, their secrets, and the deliveries that wait for dispatch or are remembered to recognise repeats.

use super::verify::Scheme;
use crate::{Result, app::SharedApp, bus::Event, core::claims, util};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS webhooks (
    id TEXT PRIMARY KEY, name TEXT NOT NULL, project TEXT, settings TEXT NOT NULL,
    url BLOB,                       -- sealed receiver address of an outgoing hook
    events INTEGER NOT NULL DEFAULT 0, refused INTEGER NOT NULL DEFAULT 0, last_event_at REAL, last_refusal TEXT,
    last_dispatch TEXT, created_at REAL NOT NULL, rotated_at REAL, previous_until REAL, revoked_at REAL
);
CREATE UNIQUE INDEX IF NOT EXISTS webhooks_name ON webhooks(name) WHERE revoked_at IS NULL;
CREATE TABLE IF NOT EXISTS webhook_deliveries (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, hook TEXT NOT NULL, key TEXT, body_sha256 TEXT NOT NULL,
    handle TEXT NOT NULL,
    message TEXT,                   -- erased when dispatch finishes
    accepted_at REAL NOT NULL, done_at REAL, outcome TEXT, reason TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS webhook_deliveries_key ON webhook_deliveries(hook, key) WHERE key IS NOT NULL;
CREATE INDEX IF NOT EXISTS webhook_deliveries_open ON webhook_deliveries(hook, seq) WHERE done_at IS NULL;
CREATE INDEX IF NOT EXISTS webhook_deliveries_done ON webhook_deliveries(done_at) WHERE done_at IS NOT NULL;
";

/// Finished deliveries are remembered this long.
pub const MEMORY_S: f64 = 30.0 * 86_400.0;
const MAX_WAITING: i64 = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "direction", rename_all = "lowercase")]
pub enum Kind {
    In(Inbound),
    Out(Outbound),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Inbound {
    pub verify: Scheme,
    /// Full address of the target.
    pub to: String,
    pub header: Option<String>,
    pub prefix: Option<String>,
    #[serde(default)]
    pub base64: bool,
    pub tolerance_s: Option<i64>,
    #[serde(default)]
    pub fields: Vec<String>,
    pub template: Option<String>,
    pub event_field: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outbound {
    pub allow_private: bool,
    /// `agent:<name>`
    pub senders: Vec<String>,
    pub signing: Signing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signing {
    V1a,
    V1,
    /// Both kinds: hooks from before `v1a` existed.
    Dual,
}

#[derive(Debug, Clone)]
pub struct Hook {
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    pub kind: Kind,
    pub url: Option<Vec<u8>>,
    pub events: i64,
    pub refused: i64,
    pub last_event_at: Option<f64>,
    pub last_refusal: Option<String>,
    /// `{outcome, reason}`
    pub last_dispatch: Value,
    pub created_at: f64,
    pub rotated_at: Option<f64>,
    pub previous_until: Option<f64>,
    pub revoked_at: Option<f64>,
}

impl Hook {
    pub fn new(name: String, project: Option<String>, kind: Kind) -> Self {
        Self {
            id: format!("wh_{}", hex::encode(util::random_bytes::<16>())),
            name,
            project,
            kind,
            url: None,
            events: 0,
            refused: 0,
            last_event_at: None,
            last_refusal: None,
            last_dispatch: Value::Null,
            created_at: util::now(),
            rotated_at: None,
            previous_until: None,
            revoked_at: None,
        }
    }

    pub fn inbound(&self) -> Option<&Inbound> {
        match &self.kind {
            Kind::In(i) => Some(i),
            Kind::Out(_) => None,
        }
    }

    pub fn outbound(&self) -> Option<&Outbound> {
        match &self.kind {
            Kind::In(_) => None,
            Kind::Out(o) => Some(o),
        }
    }

    /// Credential name of the current shared secret. Reserved, so no tool can read it.
    pub fn secret_name(&self) -> String {
        format!("CRABWIRE_INTERNAL_{}", self.id.replacen("wh_", "webhook_", 1).to_uppercase())
    }
    fn previous_name(&self) -> String {
        format!("{}_PREVIOUS", self.secret_name())
    }

    pub fn has_secret(&self, app: &SharedApp) -> bool {
        self.outbound().is_some() || claims::is_stored(app, &self.secret_name())
    }

    /// The previous secret still counts.
    pub fn in_grace(&self) -> bool {
        self.previous_until.is_some_and(|t| t > util::now())
    }

    /// Current secret, then the previous one while its grace lasts. An unreadable current one gives an empty list.
    pub fn secrets(&self, app: &SharedApp) -> Vec<String> {
        let Some(current) = claims::internal_secret(app, &self.secret_name()) else { return vec![] };
        let previous = self.in_grace().then(|| claims::internal_secret(app, &self.previous_name())).flatten();
        [Some(current), previous].into_iter().flatten().collect()
    }

    /// Keeps the current secret for `grace` seconds beside a new one, or drops the older one. Returns when it ends.
    pub fn keep_previous(&self, app: &SharedApp, grace: i64) -> Result<Option<f64>> {
        match claims::internal_secret(app, &self.secret_name()).filter(|_| grace > 0) {
            Some(secret) => {
                claims::store_secret(app, &self.previous_name(), &secret)?;
                Ok(Some(util::now() + grace as f64))
            }
            None => {
                claims::delete_secret(app, &self.previous_name())?;
                Ok(None)
            }
        }
    }

    pub fn delete_secrets(&self, app: &SharedApp) -> Result<()> {
        for name in [self.secret_name(), self.previous_name()] {
            claims::delete_secret(app, &name)?;
        }
        claims::close_links(app, &self.secret_name())
    }

    fn url_context(&self) -> String {
        format!("webhook-url:{}", self.id)
    }
    pub fn seal_url(&mut self, app: &SharedApp, url: &str) {
        self.url = Some(app.sealer.seal(&self.url_context(), url.as_bytes()));
    }
    pub fn open_url(&self, app: &SharedApp) -> Option<String> {
        String::from_utf8(app.sealer.open(&self.url_context(), self.url.as_ref()?).ok()?).ok()
    }
}

const COLUMNS: &str = "id, name, project, settings, url, events, refused, last_event_at, last_refusal, last_dispatch, \
                       created_at, rotated_at, previous_until, revoked_at";

fn read(r: &Row) -> Result<Hook> {
    let project: Option<String> = r.get(2)?;
    let mut kind: Kind = serde_json::from_str(&r.get::<_, String>(3)?)?;
    // The core renames `project` columns; a hook for a project follows its column.
    if let (Kind::In(i), Some(slug)) = (&mut kind, &project)
        && i.to.starts_with("project:")
    {
        i.to = format!("project:{slug}");
    }
    Ok(Hook {
        id: r.get(0)?,
        name: r.get(1)?,
        project,
        kind,
        url: r.get(4)?,
        events: r.get(5)?,
        refused: r.get(6)?,
        last_event_at: r.get(7)?,
        last_refusal: r.get(8)?,
        last_dispatch: r.get::<_, Option<String>>(9)?.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default(),
        created_at: r.get(10)?,
        rotated_at: r.get(11)?,
        previous_until: r.get(12)?,
        revoked_at: r.get(13)?,
    })
}

/// A renamed agent stays the target of its incoming hooks and a sender of its outgoing ones.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    let (from, to) = (format!("agent:{from}"), format!("agent:{to}"));
    tx.execute(
        "UPDATE webhooks SET settings=json_set(settings, '$.to', ?2) WHERE json_extract(settings, '$.to')=?1",
        [&from, &to],
    )?;
    tx.execute(
        "UPDATE webhooks SET settings=json_set(settings, '$.senders', json((
             SELECT json_group_array(iif(value=?1, ?2, value)) FROM json_each(settings, '$.senders'))))
         WHERE EXISTS (SELECT 1 FROM json_each(settings, '$.senders') WHERE value=?1)",
        [&from, &to],
    )?;
    Ok(())
}

fn select(app: &SharedApp, tail: &str, args: impl rusqlite::Params) -> Result<Vec<Hook>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!("SELECT {COLUMNS} FROM webhooks {tail}"))?;
        let mut rows = q.query(args)?;
        let mut out = vec![];
        while let Some(row) = rows.next()? {
            out.push(read(row)?);
        }
        Ok(out)
    })
}

/// By name, then creation.
pub fn list(app: &SharedApp, revoked: bool) -> Result<Vec<Hook>> {
    select(app, "WHERE ?1 OR revoked_at IS NULL ORDER BY name, created_at, rowid", [revoked])
}
pub fn get(app: &SharedApp, id: &str) -> Result<Option<Hook>> {
    Ok(select(app, "WHERE id=?1", [id])?.pop())
}
pub fn active(app: &SharedApp, name: &str) -> Result<Option<Hook>> {
    Ok(select(app, "WHERE name=?1 AND revoked_at IS NULL", [name])?.pop())
}
/// Whether a hook of this name existed, revoked or not.
pub fn existed(app: &SharedApp, name: &str) -> Result<bool> {
    Ok(!select(app, "WHERE name=?1 LIMIT 1", [name])?.is_empty())
}

/// False when an active hook has the name.
pub fn insert(app: &SharedApp, hook: &Hook) -> Result<bool> {
    let settings = serde_json::to_string(&hook.kind)?;
    let added = app.store.with(|c| {
        Ok(c.execute(
            "INSERT INTO webhooks (id, name, project, settings, url, created_at) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT DO NOTHING",
            params![hook.id, hook.name, hook.project, settings, hook.url, hook.created_at],
        )?)
    })?;
    changed(app);
    Ok(added > 0)
}

/// Saves what a rotation changes. False when the hook was revoked meanwhile.
pub fn save_rotation(app: &SharedApp, hook: &Hook) -> Result<bool> {
    let settings = serde_json::to_string(&hook.kind)?;
    let saved = app.store.with(|c| {
        Ok(c.execute(
            "UPDATE webhooks SET settings=?2, url=?3, rotated_at=?4, previous_until=?5 WHERE id=?1 AND revoked_at IS NULL",
            params![hook.id, settings, hook.url, hook.rotated_at, hook.previous_until],
        )?)
    })?;
    changed(app);
    Ok(saved > 0)
}

pub fn revoke(app: &SharedApp, id: &str) -> Result<()> {
    app.store.with(|c| {
        let sql = "UPDATE webhooks SET revoked_at=?2, url=NULL, previous_until=NULL WHERE id=?1 AND revoked_at IS NULL";
        Ok(c.execute(sql, params![id, util::now()])?)
    })?;
    changed(app);
    Ok(())
}

fn changed(app: &SharedApp) {
    app.bus.emit(Event::Changed { topic: "webhooks" });
}

pub fn count_refusal(app: &SharedApp, id: &str, reason: &str) -> Result<()> {
    app.store.with(|c| refuse(c, id, reason))
}

fn refuse(c: &Connection, id: &str, reason: &str) -> Result<()> {
    c.execute("UPDATE webhooks SET refused=refused+1, last_refusal=?2 WHERE id=?1", [id, reason])?;
    Ok(())
}

fn count(c: &Connection, id: &str, now: f64) -> Result<()> {
    c.execute("UPDATE webhooks SET events=events+1, last_event_at=?2 WHERE id=?1", params![id, now])?;
    Ok(())
}

pub fn count_event(app: &SharedApp, id: &str) -> Result<()> {
    app.store.with(|c| count(c, id, util::now()))
}

// ---- Deliveries ----

/// An accepted event, ready to send.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub subject: String,
    pub text: String,
    pub title: String,
    pub event: Option<String>,
}

pub struct NewDelivery<'a> {
    pub hook: &'a str,
    /// Requests with the same key are one event.
    pub key: Option<&'a str>,
    /// The key was chosen by the client: another body under it is a mistake, not a repeat.
    pub strict: bool,
    pub body_sha256: &'a str,
    pub handle: &'a str,
    pub message: &'a Message,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    New(i64),
    Duplicate,
    /// Same key, other body.
    Conflict,
    Full,
}

/// Remembers a delivery and counts the event, unless it is a repeat or too many wait.
pub fn add(app: &SharedApp, d: NewDelivery) -> Result<Added> {
    let now = util::now();
    let message = serde_json::to_string(d.message)?;
    app.store.tx(|c| {
        c.execute("DELETE FROM webhook_deliveries WHERE done_at<=?1", [now - MEMORY_S])?;
        if let Some(key) = d.key {
            let sql = "SELECT body_sha256 FROM webhook_deliveries WHERE hook=?1 AND key=?2";
            let known: Option<String> = c.query_row(sql, [d.hook, key], |r| r.get(0)).optional()?;
            if let Some(sum) = known {
                return Ok(if d.strict && sum != d.body_sha256 { Added::Conflict } else { Added::Duplicate });
            }
        }
        let sql = "SELECT count(*) FROM webhook_deliveries WHERE hook=?1 AND done_at IS NULL";
        if c.query_row(sql, [d.hook], |r| r.get::<_, i64>(0))? >= MAX_WAITING {
            return Ok(Added::Full);
        }
        c.execute(
            "INSERT INTO webhook_deliveries (hook, key, body_sha256, handle, message, accepted_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![d.hook, d.key, d.body_sha256, d.handle, message, now],
        )?;
        let seq = c.last_insert_rowid();
        count(c, d.hook, now)?;
        Ok(Added::New(seq))
    })
}

/// A delivery that waits for dispatch.
#[derive(Debug, Clone)]
pub struct Job {
    pub seq: i64,
    pub handle: String,
    pub message: Message,
    pub accepted_at: f64,
}

pub fn next(app: &SharedApp, hook: &str) -> Result<Option<Job>> {
    app.store.with(|c| {
        let sql = "SELECT seq, handle, message, accepted_at FROM webhook_deliveries
                   WHERE hook=?1 AND done_at IS NULL ORDER BY seq LIMIT 1";
        let row = c.query_row(sql, [hook], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?)));
        let Some((seq, handle, message, accepted_at)) = row.optional()? else { return Ok(None) };
        Ok(Some(Job { seq, handle, message: serde_json::from_str(&message)?, accepted_at }))
    })
}

/// Hooks with deliveries that a stopped process left behind.
pub fn unfinished(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT DISTINCT hook FROM webhook_deliveries WHERE done_at IS NULL")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// How dispatch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// `woke`, `not_woken`, `context`, `dropped` or `failed`.
    pub outcome: String,
    pub reason: Option<String>,
}

impl Outcome {
    pub fn new(outcome: &str, reason: &str) -> Self {
        Self { outcome: outcome.into(), reason: Some(reason.to_string()).filter(|r| !r.is_empty()) }
    }
    /// The target did not get what it should have.
    pub fn is_problem(&self) -> bool {
        matches!(self.outcome.as_str(), "failed" | "not_woken")
    }
}

/// Erases the message and notes the outcome.
pub fn finish(app: &SharedApp, hook: &str, seq: i64, done: &Outcome) -> Result<()> {
    let last = serde_json::json!({"outcome": done.outcome, "reason": done.reason}).to_string();
    app.store.tx(|c| {
        c.execute(
            "UPDATE webhook_deliveries SET message=NULL, done_at=?2, outcome=?3, reason=?4 WHERE seq=?1",
            params![seq, util::now(), done.outcome, done.reason],
        )?;
        c.execute("UPDATE webhooks SET last_dispatch=?2 WHERE id=?1", [hook, &last])?;
        if done.is_problem() {
            refuse(c, hook, done.reason.as_deref().unwrap_or_default())?;
        }
        Ok(())
    })?;
    changed(app);
    Ok(())
}

pub fn outcome(app: &SharedApp, seq: i64) -> Result<Option<Outcome>> {
    app.store.with(|c| {
        let sql = "SELECT outcome, reason FROM webhook_deliveries WHERE seq=?1 AND done_at IS NOT NULL";
        Ok(c.query_row(sql, [seq], |r| Ok(Outcome { outcome: r.get(0)?, reason: r.get(1)? })).optional()?)
    })
}
