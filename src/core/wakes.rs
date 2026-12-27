//! Wake routines: leases, fire caps, retries and coalescing shared by blocks that start a run elsewhere
//! (docs/spec/30-webhooks-github-routines.md part G).
//!
//! The message is always in the mailbox before a wake starts, so nothing here can lose one. Each conversation has one
//! row that moves `pending` -> `fired | failed | ambiguous`, or waits as `queued` or `skipped`. Whoever holds the row's
//! lease may call the provider; `called` tells whether it did, which decides what an expired lease means.

use super::{audit, conversations, modes, notices};
use crate::{Error, Result, app::SharedApp, bus::Event, types::*, util};
use chrono::TimeZone;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS wakes (
    handle TEXT PRIMARY KEY, block TEXT NOT NULL, routine TEXT NOT NULL, agent TEXT NOT NULL, routine_project TEXT,
    is_primary INTEGER NOT NULL DEFAULT 0, cursor INTEGER NOT NULL, status TEXT NOT NULL, reason TEXT,
    lease TEXT, lease_until REAL NOT NULL DEFAULT 0, called INTEGER NOT NULL DEFAULT 0,
    digest INTEGER NOT NULL DEFAULT 0, payload TEXT NOT NULL, follow_up TEXT, result TEXT,
    created_at REAL NOT NULL, updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS wakes_by_status ON wakes(status, block, routine);
CREATE INDEX IF NOT EXISTS wakes_by_lease ON wakes(lease);
CREATE TABLE IF NOT EXISTS wake_fires (token TEXT PRIMARY KEY, target TEXT NOT NULL, at REAL NOT NULL);
CREATE INDEX IF NOT EXISTS wake_fires_by_target ON wake_fires(target, at);
";

const LEASE_S: f64 = 300.0;
/// A started session counts as busy this long unless it sends its final answer first.
const OPEN_S: f64 = 900.0;
const DAY_S: f64 = 86_400.0;
const KEEP_S: f64 = 30.0 * DAY_S;
const ATTEMPTS: u32 = 3;
const MAX_PAUSE_S: f64 = 5.0;
const DIGEST_RETRY_S: f64 = 60.0;
const CAPS_NS: &str = "fire_caps";

pub const EXPIRED: &str = "expired in-flight lease";
pub const CANCELLED: &str = "attempt cancelled";
pub const OUT_OF_SCOPE: &str = "wake out of scope";
pub const FINISHED: &str = "conversation is finished";

#[derive(Default)]
pub struct State {
    /// In registration order.
    wakers: RwLock<Vec<(String, Arc<dyn Waker>)>>,
}

/// Starts the loops that recover leases, send digests and wake again after a final answer.
pub fn start(app: &SharedApp) {
    let ticker = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = tick(&ticker).await {
                tracing::warn!("wake maintenance: {e}");
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    let (app, mut events) = (app.clone(), app.bus.subscribe());
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match events.recv().await {
                Ok(Event::Conversation { handle }) => {
                    if let Err(e) = conversation_changed(&app, &handle).await {
                        tracing::warn!("follow-up wake: {e}");
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// A routine that wakes an agent or serves a project.
#[derive(Debug, Clone)]
pub struct Routine {
    pub block: String,
    pub name: String,
    pub agent: String,
    pub project: Option<String>,
    pub primary: bool,
}

impl Routine {
    /// `<block>:routine:<name>`
    pub fn address(&self) -> String {
        // A place outside the list of routines names its own kind: `captain:<id>`.
        if self.name.contains(':') {
            return format!("{}:{}", self.block, self.name);
        }
        format!("{}:routine:{}", self.block, self.name)
    }
}

/// One wake to perform. The message is already in the mailbox of `routine.agent`.
#[derive(Debug, Clone)]
pub struct Wake {
    pub routine: Routine,
    /// Empty for a digest of held messages, which has no conversation of its own.
    pub handle: String,
    pub cursor: i64,
    pub subject: String,
    pub text: String,
    pub project: Option<String>,
    pub from: Value,
    pub trust: Trust,
}

impl Wake {
    /// True for the `Inbox digest` wake that stands for messages held by a cap.
    pub fn is_digest(&self) -> bool {
        self.handle.is_empty()
    }

    fn payload(&self) -> String {
        json!({"cursor": self.cursor, "subject": self.subject, "text": self.text, "project": self.project,
               "from": self.from, "trust": self.trust})
        .to_string()
    }

    fn from_payload(routine: Routine, handle: &str, payload: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(payload)?;
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_string();
        Ok(Self {
            routine,
            handle: handle.into(),
            cursor: v["cursor"].as_i64().unwrap_or_default(),
            subject: text("subject"),
            text: text("text"),
            project: v["project"].as_str().map(str::to_string),
            from: v["from"].clone(),
            trust: Trust::parse(&text("trust")),
        })
    }
}

/// Outcome of the block's own attempt.
#[derive(Debug, Clone)]
pub enum Fired {
    /// Extra result members, e.g. `session_url`.
    Ok(Value),
    /// Certainly not started. `retry_after` seconds when the provider asked for it.
    Failed { reason: String, retry_after: Option<f64>, permanent: bool },
    /// The provider may have started it; never retried automatically.
    Ambiguous { reason: String },
}

/// Implemented by routine blocks and registered from `Block::start` or `build`.
///
/// `fire` makes one attempt. Repeating it, waiting and recording belong to this module.
#[async_trait::async_trait]
pub trait Waker: Send + Sync {
    fn routines(&self, app: &SharedApp) -> Result<Vec<Routine>>;
    async fn fire(&self, app: &SharedApp, wake: &Wake) -> Fired;
    /// A run for this one message when it has a place of its own, such as a thread its reader named earlier. Its
    /// `name` is whatever `fire` needs to find that place again.
    async fn place_for(
        &self,
        _app: &SharedApp,
        _agent: &str,
        _handle: &str,
        _project: Option<&str>,
    ) -> Result<Option<Routine>> {
        Ok(None)
    }
}

pub fn register(app: &SharedApp, block: &str, waker: Arc<dyn Waker>) {
    let mut wakers = app.wakes.wakers.write().unwrap_or_else(|e| e.into_inner());
    match wakers.iter_mut().find(|(name, _)| name == block) {
        Some(slot) => slot.1 = waker,
        None => wakers.push((block.to_string(), waker)),
    }
}

fn wakers(app: &SharedApp) -> Vec<(String, Arc<dyn Waker>)> {
    app.wakes.wakers.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Every registered routine. A block that cannot list its own is skipped and logged.
pub fn routines(app: &SharedApp) -> Vec<Routine> {
    let list = |(block, waker): (String, Arc<dyn Waker>)| {
        waker.routines(app).unwrap_or_else(|e| {
            tracing::warn!(block, "listing routines: {e}");
            vec![]
        })
    };
    wakers(app).into_iter().flat_map(list).collect()
}

/// The marked one, else the first.
fn primary(routines: &[Routine], agent: Option<&str>, project: Option<&str>) -> Option<Routine> {
    let fits = |r: &&Routine| agent.is_none_or(|a| r.agent == a) && r.project.as_deref() == project;
    routines.iter().filter(fits).find(|r| r.primary).or_else(|| routines.iter().find(fits)).cloned()
}

/// The routine that wakes this agent: the one of the project, else the general one, else whichever it has. A project
/// limits nobody, so that last one works as a general routine.
pub fn routine_for(app: &SharedApp, agent: &str, project: Option<&str>) -> Result<Option<Routine>> {
    let all = routines(app);
    let own = project.and_then(|p| primary(&all, Some(agent), Some(p))).or_else(|| primary(&all, Some(agent), None));
    let any = || {
        let mine = || all.iter().filter(|r| r.agent == agent);
        let found = mine().find(|r| r.primary).or_else(|| mine().next())?;
        Some(Routine { project: None, ..found.clone() })
    };
    Ok(own.or_else(any))
}

/// The place a block has for this very message; it goes before the routines that serve its reader.
pub async fn place_for(app: &SharedApp, agent: &str, handle: &str, project: Option<&str>) -> Result<Option<Routine>> {
    for (_, waker) in wakers(app) {
        if let Some(found) = waker.place_for(app, agent, handle, project).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The primary routine of a project, whichever agent runs it.
pub fn project_primary(app: &SharedApp, project: &str) -> Option<Routine> {
    primary(&routines(app), None, Some(project))
}

/// A routine by name or address; `<agent>-<project>` also names a project's primary when no routine has that name.
pub fn routine_named(app: &SharedApp, name: &str) -> Result<Option<Routine>> {
    let all = routines(app);
    if let Some(found) = all.iter().find(|r| r.name == name || r.address() == name) {
        return Ok(Some(found.clone()));
    }
    let alias = |r: &&Routine| r.project.as_ref().is_some_and(|p| name == format!("{}-{p}", r.agent));
    let Some(r) = all.iter().find(alias) else { return Ok(None) };
    Ok(primary(&all, Some(&r.agent), r.project.as_deref()))
}

/// The routine to use when `name` was chosen for work in `project`: a general routine gives way to the project's
/// primary, and a routine of another project is refused.
pub fn routine_in_project(app: &SharedApp, name: &str, project: Option<&str>) -> Result<Option<Routine>> {
    let Some(named) = routine_named(app, name)? else { return Ok(None) };
    match (named.project.as_deref(), project) {
        (Some(own), Some(asked)) if own != asked => {
            Err(Error::invalid(format!("Routine '{}' belongs to project '{own}', not '{asked}'.", named.name)))
        }
        (None, Some(asked)) => Ok(primary(&routines(app), Some(&named.agent), Some(asked)).or(Some(named))),
        _ => Ok(Some(named)),
    }
}

/// Takes the lease, applies caps, fires and records. Returns members for the send result: `fired`, `routine`,
/// `outcome`, `reason`, `note`, ...
///
/// Repeating a handle never starts a second run. A newer message (higher `cursor`) on a handle whose run is still open
/// is remembered and wakes the routine again after its final answer.
pub async fn wake(app: &SharedApp, wake: Wake) -> Result<Value> {
    let finished = conversations::get(app, &wake.handle)?.is_some_and(|c| is_finished(&c.status));
    let claim = app.store.tx(|tx| claim(app, tx, &wake, finished, util::now()))?;
    match claim {
        Claim::Answer { result, held } => {
            if let Some(held) = held {
                note_held(app, &wake, held);
            }
            Ok(result)
        }
        Claim::Go(token) => perform(app, wake, token).await,
    }
}

/// Leaves the message in the mailbox and records why nobody was woken, e.g. because the sender's rights do not
/// cover the project.
pub fn skip(app: &SharedApp, wake: &Wake, reason: &str) -> Result<Value> {
    app.store.with(|c| store_row(c, wake, "skipped", Some(reason), None, util::now()))?;
    Ok(answer(&wake.routine, "skipped", Some(reason), Value::Null))
}

/// Wakes again for a handle whose wake failed or was skipped, with the newest message. Fired, queued and unclear wakes
/// are only reported, and finished work is left alone unless a message came after it had begun.
pub async fn retry(app: &SharedApp, handle: &str) -> Result<Value> {
    let (row, noted) = app.store.with(|c| Ok((load(c, handle)?, noted(c, handle)?)))?;
    let row = row.ok_or_else(|| Error::not_found("No routine was woken for this conversation."))?;
    if !matches!(row.status.as_str(), "failed" | "skipped") {
        return wake(app, Wake::from_payload(row.routine, handle, &row.payload)?).await;
    }
    let status = conversations::get(app, handle)?.map(|c| c.status).unwrap_or_default();
    if status == "cancelled" || (is_finished(&status) && noted.is_none()) {
        app.store.with(|c| {
            let sql = "UPDATE wakes SET status='skipped', reason=?2, follow_up=NULL, updated_at=?3 WHERE handle=?1";
            Ok(c.execute(sql, params![handle, FINISHED, util::now()])?)
        })?;
        return Ok(answer(&row.routine, "skipped", Some(FINISHED), Value::Null));
    }
    wake(app, Wake::from_payload(row.routine, handle, noted.as_deref().unwrap_or(&row.payload))?).await
}

/// Handles whose last wake failed, oldest first.
pub fn failed_handles(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| strings(c, "SELECT handle FROM wakes WHERE status='failed' ORDER BY created_at", params![]))
}

/// Wake record for `message_trace` and stuck detection.
pub fn record_for(app: &SharedApp, handle: &str) -> Result<Option<Value>> {
    let Some(row) = app.store.with(|c| load(c, handle))? else { return Ok(None) };
    let mut out = json!({"status": row.status, "at": util::iso(row.updated_at), "target": row.routine.address()});
    if let Some(reason) = row.reason {
        out["reason"] = reason.into();
    }
    Ok(Some(out))
}

pub(crate) fn is_finished(status: &str) -> bool {
    matches!(status, "answered" | "cancelled" | "failed" | "expired" | "done" | "closed" | "completed")
}

// ---- Rows ----

struct Record {
    routine: Routine,
    status: String,
    reason: Option<String>,
    cursor: i64,
    lease_until: f64,
    called: bool,
    payload: String,
    result: Option<String>,
    updated_at: f64,
}

fn load(c: &Connection, handle: &str) -> Result<Option<Record>> {
    let read = |r: &Row| {
        Ok(Record {
            routine: Routine {
                block: r.get("block")?,
                name: r.get("routine")?,
                agent: r.get("agent")?,
                project: r.get("routine_project")?,
                primary: r.get("is_primary")?,
            },
            status: r.get("status")?,
            reason: r.get("reason")?,
            cursor: r.get("cursor")?,
            lease_until: r.get("lease_until")?,
            called: r.get("called")?,
            payload: r.get("payload")?,
            result: r.get("result")?,
            updated_at: r.get("updated_at")?,
        })
    };
    Ok(c.query_row("SELECT * FROM wakes WHERE handle=?1", [handle], read).optional()?)
}

/// The newest message that arrived while the wake for an earlier one was open.
fn noted(c: &Connection, handle: &str) -> Result<Option<String>> {
    let sql = "SELECT follow_up FROM wakes WHERE handle=?1";
    Ok(c.query_row(sql, [handle], |r| r.get(0)).optional()?.flatten())
}

fn strings(c: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<String>> {
    Ok(c.prepare(sql)?.query_map(args, |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

fn store_row(
    c: &Connection,
    wake: &Wake,
    status: &str,
    reason: Option<&str>,
    lease: Option<&str>,
    now: f64,
) -> Result<()> {
    let r = &wake.routine;
    c.execute(
        "INSERT INTO wakes (handle, block, routine, agent, routine_project, is_primary, cursor, status, reason, lease,
             lease_until, payload, created_at, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?13)
         ON CONFLICT(handle) DO UPDATE SET block=excluded.block, routine=excluded.routine, agent=excluded.agent,
             routine_project=excluded.routine_project, is_primary=excluded.is_primary, cursor=excluded.cursor,
             status=excluded.status, reason=excluded.reason, lease=excluded.lease, lease_until=excluded.lease_until,
             called=0, digest=0, payload=excluded.payload, follow_up=NULL, result=NULL, updated_at=excluded.updated_at",
        params![
            wake.handle,
            r.block,
            r.name,
            r.agent,
            r.project,
            r.primary,
            wake.cursor,
            status,
            reason,
            lease,
            if lease.is_some() { now + LEASE_S } else { 0.0 },
            wake.payload(),
            now
        ],
    )?;
    Ok(())
}

fn answer(routine: &Routine, outcome: &str, reason: Option<&str>, extra: Value) -> Value {
    let note = match outcome {
        "fired" => "The routine was started. Its answer arrives on this conversation.",
        "failed" => "The routine did not start. The message is in the mailbox.",
        "ambiguous" => "The routine may have started. The message is in the mailbox and the wake is not repeated.",
        "queued" => "A fire cap holds this wake. The routine gets one digest when the cap allows it.",
        "superseded" => "Another attempt is waking the routine for this conversation.",
        _ => "The routine was not woken. The message is in the mailbox.",
    };
    let mut out = Map::from_iter([
        ("fired".to_string(), json!(outcome == "fired")),
        ("routine".into(), json!(routine.name)),
        ("routine_project".into(), json!(routine.project)),
        ("wake_target".into(), json!(routine.address())),
        ("outcome".into(), json!(outcome)),
    ]);
    if let Some(reason) = reason {
        out.insert("reason".into(), reason.into());
    }
    out.insert("note".into(), note.into());
    if outcome == "queued" {
        out.insert("wake_queued".into(), true.into());
    }
    if let Value::Object(extra) = extra {
        out.extend(extra);
    }
    Value::Object(out)
}

// ---- Claiming ----

#[derive(Clone, Copy, PartialEq, Debug)]
enum Held {
    Burst,
    Daily,
}

impl Held {
    fn action(self) -> &'static str {
        match self {
            Self::Burst => "fire_coalesced",
            Self::Daily => "fire_deferred",
        }
    }
    fn reason(self) -> &'static str {
        match self {
            Self::Burst => "burst cap reached",
            Self::Daily => "daily cap reached",
        }
    }
}

enum Claim {
    /// Lease token.
    Go(String),
    Answer {
        result: Value,
        held: Option<Held>,
    },
}

fn claim(app: &SharedApp, c: &Connection, wake: &Wake, finished: bool, now: f64) -> Result<Claim> {
    let told = |result| Ok(Claim::Answer { result, held: None });
    if let Some(row) = load(c, &wake.handle)? {
        let newer = wake.cursor > row.cursor;
        let old = |outcome: &str, extra| answer(&row.routine, outcome, row.reason.as_deref(), extra);
        let note = || c.execute("UPDATE wakes SET follow_up=?2 WHERE handle=?1", params![wake.handle, wake.payload()]);
        match row.status.as_str() {
            "fired" | "ambiguous" if newer && !finished && now < row.updated_at + OPEN_S => {
                note()?;
                return told(old(
                    &row.status,
                    json!({"fired": false, "already_fired": true,
                           "note": "The routine is still working here. It is woken again after its answer."}),
                ));
            }
            "fired" if !newer => {
                let mut extra: Value = row.result.as_deref().map_or(Ok(json!({})), serde_json::from_str)?;
                extra["already_fired"] = true.into();
                return told(old("fired", extra));
            }
            "ambiguous" if !newer => return told(old("ambiguous", Value::Null)),
            "queued" => return told(old("queued", Value::Null)),
            "pending" if row.lease_until > now => {
                if newer {
                    note()?;
                }
                return told(old("superseded", Value::Null));
            }
            "pending" if row.called => {
                if newer {
                    note()?;
                }
                c.execute(
                    "UPDATE wakes SET status='ambiguous', reason=?2, lease=NULL, updated_at=?3 WHERE handle=?1",
                    params![wake.handle, EXPIRED, now],
                )?;
                return told(answer(&row.routine, "ambiguous", Some(EXPIRED), Value::Null));
            }
            _ => {}
        }
    }
    if let (Some(own), Some(asked)) = (&wake.routine.project, &wake.project)
        && own != asked
    {
        store_row(c, wake, "skipped", Some(OUT_OF_SCOPE), None, now)?;
        return told(answer(&wake.routine, "skipped", Some(OUT_OF_SCOPE), Value::Null));
    }
    if wake.trust != Trust::Owner
        && let Some(held) = held(app, c, &wake.routine, now)?
    {
        store_row(c, wake, "queued", Some(held.reason()), None, now)?;
        let result = answer(&wake.routine, "queued", Some(held.reason()), Value::Null);
        return Ok(Claim::Answer { result, held: Some(held) });
    }
    let token = util::token(16);
    store_row(c, wake, "pending", None, Some(&token), now)?;
    count_fire(c, &token, &wake.routine, now)?;
    Ok(Claim::Go(token))
}

fn count_fire(c: &Connection, token: &str, routine: &Routine, now: f64) -> Result<()> {
    c.execute("INSERT INTO wake_fires VALUES (?1,?2,?3)", params![token, routine.address(), now])?;
    Ok(())
}

fn note_held(app: &SharedApp, wake: &Wake, held: Held) {
    let address = wake.routine.address();
    audit::record(
        app,
        audit::Entry {
            origin: wake.routine.block.clone(),
            source: wake.routine.agent.clone(),
            destination: wake.routine.block.clone(),
            action: held.action().into(),
            target: address.clone(),
            outcome: "pending".into(),
            conversation: Some(wake.handle.clone()),
            ..Default::default()
        },
    );
    if held == Held::Daily {
        let day = util::iso(day_start(app, util::now()));
        notices::raise(
            app,
            &format!("wake:{address}:daily:{day}"),
            &format!("Routine {} reached its daily limit. Its messages wait in the inbox.", wake.routine.name),
            json!({"target": address}),
        );
    }
}

// ---- Firing ----

/// Runs on its own task, so a caller that goes away does not leave the outcome unrecorded.
async fn perform(app: &SharedApp, wake: Wake, token: String) -> Result<Value> {
    let (task_app, task_token) = (app.clone(), token.clone());
    let routine = wake.routine.clone();
    match tokio::spawn(async move { attempt(&task_app, &wake, &task_token).await }).await {
        Ok(done) => done,
        Err(_) => {
            let reason = "cancelled in flight";
            settle(app, &routine, &token, &Fired::Ambiguous { reason: reason.into() })?;
            Ok(answer(&routine, "ambiguous", Some(reason), Value::Null))
        }
    }
}

async fn attempt(app: &SharedApp, wake: &Wake, token: &str) -> Result<Value> {
    let waker = wakers(app).into_iter().find(|(block, _)| *block == wake.routine.block).map(|(_, w)| w);
    let mut fired = Fired::Failed { reason: "credentials_unavailable".into(), retry_after: None, permanent: true };
    if let Some(waker) = waker {
        for n in 0..ATTEMPTS {
            if !mark_called(app, token, true)? {
                return Ok(answer(&wake.routine, "superseded", None, Value::Null));
            }
            fired = waker.fire(app, wake).await;
            let Fired::Failed { retry_after, permanent: false, .. } = fired else { break };
            let pause = retry_after.unwrap_or(0.25 * f64::from(1 << n)).max(0.0);
            if n + 1 == ATTEMPTS || pause > MAX_PAUSE_S {
                break;
            }
            mark_called(app, token, false)?;
            tokio::time::sleep(Duration::from_secs_f64(pause)).await;
        }
    }
    settle(app, &wake.routine, token, &fired)?;
    record(app, wake, &fired);
    Ok(match fired {
        Fired::Ok(extra) => answer(&wake.routine, "fired", None, extra),
        Fired::Failed { reason, .. } => answer(&wake.routine, "failed", Some(&reason), Value::Null),
        Fired::Ambiguous { reason } => answer(&wake.routine, "ambiguous", Some(&reason), Value::Null),
    })
}

/// Notes that the provider is about to be called (or certainly was not) and renews the lease. False when it was lost.
fn mark_called(app: &SharedApp, token: &str, called: bool) -> Result<bool> {
    app.store.with(|c| {
        let n = c.execute(
            "UPDATE wakes SET called=?2, lease_until=?3 WHERE lease=?1 AND status='pending'",
            params![token, called, util::now() + LEASE_S],
        )?;
        Ok(n > 0)
    })
}

/// Records the outcome on every row under the lease: one conversation, or all that a digest stands for.
fn settle(app: &SharedApp, routine: &Routine, token: &str, fired: &Fired) -> Result<()> {
    let now = util::now();
    let (status, reason, result) = match fired {
        Fired::Ok(extra) => ("fired", None, Some(extra.to_string())),
        Fired::Failed { reason, .. } => ("failed", Some(reason), None),
        Fired::Ambiguous { reason } => ("ambiguous", Some(reason), None),
    };
    let noted = app.store.tx(|tx| {
        let noted = strings(tx, "SELECT handle FROM wakes WHERE lease=?1 AND follow_up IS NOT NULL", [token])?;
        if status != "failed" {
            for handle in strings(tx, "SELECT handle FROM wakes WHERE lease=?1", [token])? {
                modes::renew(tx, &handle)?;
            }
        } else {
            tx.execute("DELETE FROM wake_fires WHERE token=?1", [token])?;
            tx.execute(
                "UPDATE wakes SET status='queued', lease=NULL, lease_until=?2, called=0, digest=0
                 WHERE lease=?1 AND digest=1",
                params![token, now + DIGEST_RETRY_S],
            )?;
        }
        tx.execute(
            "UPDATE wakes SET status=?2, reason=?3, result=?4, lease=NULL, lease_until=0, digest=0, updated_at=?5
             WHERE lease=?1",
            params![token, status, reason, result, now],
        )?;
        Ok(noted)
    })?;
    // The final answer may have come before this, when a noted message could not wake anybody yet.
    for handle in noted {
        app.bus.emit(Event::Conversation { handle });
    }
    if status == "fired" {
        notices::clear(app, &failure_key(&routine.address()));
    }
    Ok(())
}

fn failure_key(address: &str) -> String {
    format!("wake:{address}:failed")
}

fn record(app: &SharedApp, wake: &Wake, fired: &Fired) {
    let (outcome, detail) = match fired {
        Fired::Ok(_) => ("ok", ""),
        Fired::Failed { reason, .. } => ("failed", reason.as_str()),
        Fired::Ambiguous { reason } => ("ambiguous", reason.as_str()),
    };
    audit::record(
        app,
        audit::Entry {
            origin: wake.routine.block.clone(),
            source: wake.routine.agent.clone(),
            destination: wake.routine.block.clone(),
            action: "wake".into(),
            target: wake.routine.address(),
            title: wake.subject.clone(),
            outcome: outcome.into(),
            detail: detail.into(),
            conversation: (!wake.is_digest()).then(|| wake.handle.clone()),
            ..Default::default()
        },
    );
}

// ---- Fire caps ----

/// Limits of one routine. `None` means unlimited.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Caps {
    /// Fires per window, and the window in seconds.
    pub burst: Option<(u64, f64)>,
    pub daily: Option<u64>,
}

impl Caps {
    const NONE: Self = Self { burst: None, daily: None };
    const STANDARD: Self = Self { burst: Some((300, 600.0)), daily: Some(5000) };

    /// Applies `{burst?, daily?}`: an absent member keeps the limit, null lifts it.
    fn apply(mut self, rules: &Value) -> Self {
        match rules.get("burst") {
            Some(Value::Null) => self.burst = None,
            Some(b) => {
                let (count, window) = self.burst.or(Self::STANDARD.burst).unwrap_or((300, 600.0));
                self.burst = Some((
                    b.get("count").and_then(Value::as_u64).unwrap_or(count),
                    b.get("window_seconds").and_then(Value::as_f64).unwrap_or(window).clamp(1.0, DAY_S),
                ));
            }
            None => {}
        }
        match rules.get("daily") {
            Some(Value::Null) => self.daily = None,
            Some(n) => self.daily = n.as_u64().or(self.daily),
            None => {}
        }
        self
    }
}

/// Limits in force: what the owner set at run time, else the config's entry for the address, the name, or everyone.
pub fn caps(app: &SharedApp, routine: &Routine) -> Result<Caps> {
    let stored = app.store.kv_get(CAPS_NS, &routine.address())?;
    configured_caps(app, routine, stored)
}

fn configured_caps(app: &SharedApp, routine: &Routine, stored: Option<String>) -> Result<Caps> {
    let mut caps = match app.cfg.root.get("fire_caps") {
        None => Caps::STANDARD,
        Some(Value::Null) => Caps::NONE,
        Some(rules) => {
            let mut caps = Caps::STANDARD.apply(rules);
            for key in [&routine.name, &routine.address()] {
                match rules.get("routines").and_then(|r| r.get(key)) {
                    Some(Value::Null) => caps = Caps::NONE,
                    Some(own) => caps = caps.apply(own),
                    None => {}
                }
            }
            caps
        }
    };
    if let Some(stored) = stored {
        caps = caps.apply(&serde_json::from_str(&stored)?);
    }
    Ok(caps)
}

/// Sets a routine's limits at run time; they win over the config. `None` means no limit.
pub fn set_caps(app: &SharedApp, routine: &Routine, burst_count: Option<u64>, daily: Option<u64>) -> Result<Value> {
    if [burst_count, daily].into_iter().flatten().any(|n| !(1..=i32::MAX as u64).contains(&n)) {
        return Err(Error::invalid("Use a limit from 1 to 2147483647, or null for no limit."));
    }
    let rules = json!({"burst": burst_count.map(|count| json!({"count": count})), "daily": daily});
    app.store.kv_set(CAPS_NS, &routine.address(), &rules.to_string())?;
    caps_status(app, routine)
}

/// `{burst: {count, window_seconds} | null, daily, burst_used, daily_used, pending}`
pub fn caps_status(app: &SharedApp, routine: &Routine) -> Result<Value> {
    let caps = caps(app, routine)?;
    let now = util::now();
    let window = caps.burst.map_or(600.0, |(_, w)| w);
    let (burst_used, daily_used, pending) = app.store.with(|c| {
        Ok((used(c, routine, now - window)?, used(c, routine, day_start(app, now))?, waiting(c, routine)?))
    })?;
    Ok(json!({
        "burst": caps.burst.map(|(count, w)| json!({"count": count, "window_seconds": w as u64})),
        "daily": caps.daily, "burst_used": burst_used, "daily_used": daily_used, "pending": pending,
    }))
}

/// `caps_status` of every routine by address, as `switchboard_status` shows it.
pub fn all_caps(app: &SharedApp) -> Result<Value> {
    routines(app)
        .iter()
        .map(|r| Ok((r.address(), caps_status(app, r)?)))
        .collect::<Result<Map<_, _>>>()
        .map(Value::from)
}

/// Moves this module's rows when an agent is renamed. Runs inside the caller's transaction.
pub fn rename_agent(tx: &rusqlite::Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE wakes SET agent=?2 WHERE agent=?1", [from, to])?;
    Ok(())
}

fn used(c: &Connection, routine: &Routine, since: f64) -> Result<u64> {
    let sql = "SELECT COUNT(*) FROM wake_fires WHERE target=?1 AND at>?2";
    Ok(c.query_row(sql, params![routine.address(), since], |r| r.get(0))?)
}

fn waiting(c: &Connection, routine: &Routine) -> Result<u64> {
    let sql = "SELECT COUNT(*) FROM wakes WHERE status='queued' AND block=?1 AND routine=?2";
    Ok(c.query_row(sql, [&routine.block, &routine.name], |r| r.get(0))?)
}

/// Why a fire must wait now. Called inside the claiming transaction, so concurrent wakes cannot pass a cap together.
fn held(app: &SharedApp, c: &Connection, routine: &Routine, now: f64) -> Result<Option<Held>> {
    if let Some(reason) = over_cap(app, c, routine, now)? {
        return Ok(Some(reason));
    }
    Ok((waiting(c, routine)? > 0).then_some(Held::Burst))
}

fn over_cap(app: &SharedApp, c: &Connection, routine: &Routine, now: f64) -> Result<Option<Held>> {
    let sql = "SELECT value FROM kv WHERE ns=?1 AND key=?2";
    let stored = c.query_row(sql, [CAPS_NS, &routine.address()], |r| r.get(0)).optional()?;
    let caps = configured_caps(app, routine, stored)?;
    if let Some(limit) = caps.daily
        && used(c, routine, day_start(app, now))? >= limit
    {
        return Ok(Some(Held::Daily));
    }
    if let Some((limit, window)) = caps.burst
        && used(c, routine, now - window)? >= limit
    {
        return Ok(Some(Held::Burst));
    }
    Ok(None)
}

/// Unix time of the last midnight in the instance's time zone.
fn day_start(app: &SharedApp, now: f64) -> f64 {
    let zone: chrono_tz::Tz = app.cfg.str("timezone").and_then(|t| t.parse().ok()).unwrap_or(chrono_tz::UTC);
    let local = zone.timestamp_opt(now as i64, 0).earliest().map(|t| t.date_naive());
    // Where the clock jumps over midnight, the day starts at the first full hour that exists.
    let start =
        local.and_then(|day| (0..4).find_map(|h| zone.from_local_datetime(&day.and_hms_opt(h, 0, 0)?).earliest()));
    start.map_or(now - DAY_S, |t| t.timestamp() as f64)
}

// ---- Maintenance ----

async fn tick(app: &SharedApp) -> Result<()> {
    let now = util::now();
    recover_leases(app, now)?;
    let due = |sql: &str, at: f64| app.store.with(|c| strings(c, sql, [at]));
    // A lease that ran out before the provider was called is the one failure that repeats itself.
    let cancelled =
        format!("SELECT handle FROM wakes WHERE status='failed' AND reason='{CANCELLED}' AND updated_at<=?1");
    for handle in due(&cancelled, now)? {
        retry(app, &handle).await?;
    }
    for handle in due("SELECT handle FROM wakes WHERE follow_up IS NOT NULL AND updated_at<=?1", now - OPEN_S)? {
        follow_up(app, &handle).await?;
    }
    for routine in waiting_routines(app, now)? {
        send_digest(app, routine).await?;
    }
    report_failures(app, now)?;
    app.store.with(|c| {
        c.execute("DELETE FROM wakes WHERE updated_at<?1 AND status NOT IN ('pending','queued')", [now - KEEP_S])?;
        c.execute("DELETE FROM wake_fires WHERE at<?1", [now - 2.0 * DAY_S])?;
        Ok(())
    })
}

fn recover_leases(app: &SharedApp, now: f64) -> Result<()> {
    app.store.tx(|tx| {
        let expired = "status='pending' AND lease_until<=?1";
        tx.execute(
            &format!(
                "UPDATE wakes SET status='ambiguous', reason=?2, lease=NULL, digest=0, updated_at=?1
                      WHERE {expired} AND called=1"
            ),
            params![now, EXPIRED],
        )?;
        tx.execute(
            &format!("DELETE FROM wake_fires WHERE token IN (SELECT lease FROM wakes WHERE {expired} AND called=0)"),
            [now],
        )?;
        tx.execute(
            &format!("UPDATE wakes SET status='queued', lease=NULL, digest=0 WHERE {expired} AND digest=1"),
            [now],
        )?;
        tx.execute(
            &format!("UPDATE wakes SET status='failed', reason=?2, lease=NULL, updated_at=?1 WHERE {expired}"),
            params![now, CANCELLED],
        )?;
        Ok(())
    })
}

/// Raises one owner notice per routine whose failures have lasted.
fn report_failures(app: &SharedApp, now: f64) -> Result<()> {
    let patience = app.cfg.f64("stuck_handle_s", 900.0);
    let failing = app.store.with(|c| {
        strings(
            c,
            "SELECT DISTINCT block||':routine:'||routine FROM wakes w WHERE status='failed' AND updated_at<?1
             AND created_at>?2 AND NOT EXISTS (SELECT 1 FROM wakes f WHERE f.block=w.block AND f.routine=w.routine
                 AND f.status='fired' AND f.updated_at>w.updated_at)",
            [now - patience, now - DAY_S],
        )
    })?;
    for address in failing {
        let text = "A routine cannot be started. Check its credential and address; its messages wait in the inbox.";
        notices::raise(app, &failure_key(&address), text, json!({"target": address}));
    }
    Ok(())
}

async fn conversation_changed(app: &SharedApp, handle: &str) -> Result<()> {
    let noted = app.store.with(|c| noted(c, handle))?;
    if noted.is_some()
        && conversations::get(app, handle)?.is_some_and(|c| is_finished(&c.status) && c.status != "cancelled")
    {
        follow_up(app, handle).await?;
    }
    Ok(())
}

/// Wakes the routine for the newest message that arrived while it was working.
async fn follow_up(app: &SharedApp, handle: &str) -> Result<()> {
    let next = app.store.tx(|tx| {
        let (row, payload) = (load(tx, handle)?, noted(tx, handle)?);
        // Ageing the row ends its open period, so the claim below is allowed.
        let sql = "UPDATE wakes SET follow_up=NULL, updated_at=MIN(updated_at, ?2) WHERE handle=?1";
        tx.execute(sql, params![handle, util::now() - OPEN_S])?;
        Ok(row.zip(payload))
    })?;
    let cancelled = conversations::get(app, handle)?.is_some_and(|c| c.status == "cancelled");
    if let Some((row, payload)) = next.filter(|_| !cancelled) {
        wake(app, Wake::from_payload(row.routine, handle, &payload)?).await?;
    }
    Ok(())
}

fn waiting_routines(app: &SharedApp, now: f64) -> Result<Vec<Routine>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT block, routine, agent, routine_project, MAX(is_primary) FROM wakes WHERE status='queued'
             GROUP BY block, routine HAVING MAX(lease_until)<=?1",
        )?;
        let read = |r: &Row| {
            Ok(Routine { block: r.get(0)?, name: r.get(1)?, agent: r.get(2)?, project: r.get(3)?, primary: r.get(4)? })
        };
        Ok(q.query_map([now], read)?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Sends one wake for everything a routine's caps held back, when they allow it.
async fn send_digest(app: &SharedApp, routine: Routine) -> Result<()> {
    let (token, now) = (util::token(16), util::now());
    let count = app.store.tx(|tx| {
        if over_cap(app, tx, &routine, now)?.is_some() {
            return Ok(0);
        }
        count_fire(tx, &token, &routine, now)?;
        Ok(tx.execute(
            "UPDATE wakes SET status='pending', reason=NULL, lease=?1, lease_until=?2, called=0, digest=1
             WHERE status='queued' AND block=?3 AND routine=?4",
            params![token, now + LEASE_S, routine.block, routine.name],
        )?)
    })?;
    if count == 0 {
        return Ok(());
    }
    let messages = if count == 1 { "1 message is".to_string() } else { format!("{count} messages are") };
    let wake = Wake {
        handle: String::new(),
        cursor: 0,
        subject: "Inbox digest".into(),
        text: format!("{messages} waiting in your inbox. Call inbox() to read what is new."),
        project: routine.project.clone(),
        from: json!({"kind": "system", "label": "Crabwire"}),
        trust: Trust::OwnerAgent,
        routine,
    };
    perform(app, wake, token).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use std::sync::Mutex;

    struct Fake {
        routines: Vec<Routine>,
        /// Answers in order; `Ok` when used up.
        script: Mutex<Vec<Fired>>,
        seen: Mutex<Vec<Wake>>,
        delay_ms: u64,
    }

    #[async_trait::async_trait]
    impl Waker for Fake {
        fn routines(&self, _app: &SharedApp) -> Result<Vec<Routine>> {
            Ok(self.routines.clone())
        }
        async fn fire(&self, _app: &SharedApp, wake: &Wake) -> Fired {
            self.seen.lock().unwrap().push(wake.clone());
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            let mut script = self.script.lock().unwrap();
            if script.is_empty() { Fired::Ok(json!({"session_id": "s1"})) } else { script.remove(0) }
        }
    }

    fn routine(name: &str, project: Option<&str>, primary: bool) -> Routine {
        Routine {
            block: "rt".into(),
            name: name.into(),
            agent: "claude".into(),
            project: project.map(Into::into),
            primary,
        }
    }

    fn setup(cfg: Value, script: Vec<Fired>, delay_ms: u64) -> (SharedApp, Arc<Fake>) {
        let app = App::for_tests(test_config(cfg));
        let fake = Arc::new(Fake {
            routines: vec![
                routine("main", None, false),
                routine("app-one", Some("app"), false),
                routine("app-two", Some("app"), true),
            ],
            script: Mutex::new(script),
            seen: Mutex::default(),
            delay_ms,
        });
        register(&app, "rt", fake.clone());
        (app, fake)
    }

    fn message(handle: &str, cursor: i64, trust: Trust) -> Wake {
        Wake {
            routine: routine("main", None, false),
            handle: handle.into(),
            cursor,
            subject: "Codex asks: look".into(),
            text: "look".into(),
            project: None,
            from: json!({"agent": "codex"}),
            trust,
        }
    }

    fn failed(reason: &str, retry_after: Option<f64>, permanent: bool) -> Fired {
        Fired::Failed { reason: reason.into(), retry_after, permanent }
    }

    fn status(app: &SharedApp, handle: &str) -> String {
        record_for(app, handle).unwrap().unwrap()["status"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn chooses_routines() {
        let (app, _) = setup(json!({}), vec![], 0);
        assert_eq!(routine_for(&app, "claude", Some("app")).unwrap().unwrap().name, "app-two");
        assert_eq!(routine_for(&app, "claude", Some("other")).unwrap().unwrap().name, "main");
        assert!(routine_for(&app, "grok", None).unwrap().is_none());
        assert_eq!(routine_named(&app, "claude-app").unwrap().unwrap().name, "app-two");
        assert_eq!(routine_named(&app, "rt:routine:app-one").unwrap().unwrap().name, "app-one");
        assert_eq!(routine_in_project(&app, "main", Some("app")).unwrap().unwrap().name, "app-two");
        assert_eq!(routine_in_project(&app, "main", Some("x")).unwrap().unwrap().name, "main");
        assert!(routine_in_project(&app, "app-one", Some("x")).is_err());
    }

    #[tokio::test]
    async fn one_handle_fires_once() {
        let (app, fake) = setup(json!({}), vec![], 0);
        let first = wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap();
        assert_eq!((&first["fired"], &first["outcome"]), (&json!(true), &json!("fired")));
        assert_eq!(first["wake_target"], "rt:routine:main");
        assert_eq!(first["session_id"], "s1");
        let again = wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap();
        assert_eq!(again["already_fired"], true);
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        assert_eq!(status(&app, "h_1"), "fired");
    }

    #[tokio::test]
    async fn concurrent_wakes_of_one_handle_make_one_request() {
        let (app, fake) = setup(json!({}), vec![], 50);
        let (a, b) =
            tokio::join!(wake(&app, message("h_1", 1, Trust::Owner)), wake(&app, message("h_1", 1, Trust::Owner)));
        let mut outcomes = [a.unwrap()["outcome"].to_string(), b.unwrap()["outcome"].to_string()];
        outcomes.sort();
        assert_eq!(outcomes, ["\"fired\"", "\"superseded\""]);
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn retries_only_what_certainly_did_not_start() {
        let busy = || failed("provider_error", None, false);
        for (script, calls, outcome) in [
            (vec![busy(), busy()], 3, "fired"),
            (vec![busy(), busy(), busy()], 3, "failed"),
            (vec![failed("rate_limited", Some(6.0), false)], 1, "failed"),
            (vec![failed("rate_limited", Some(0.01), false)], 2, "fired"),
            (vec![failed("http_refused", None, true)], 1, "failed"),
            (vec![Fired::Ambiguous { reason: "request_unconfirmed".into() }], 1, "ambiguous"),
        ] {
            let (app, fake) = setup(json!({}), script, 0);
            let out = wake(&app, message("h_1", 1, Trust::Owner)).await.unwrap();
            assert_eq!((out["outcome"].as_str(), fake.seen.lock().unwrap().len()), (Some(outcome), calls));
            let out = retry(&app, "h_1").await.unwrap();
            let expected = if outcome == "ambiguous" { "ambiguous" } else { "fired" };
            assert_eq!(out["outcome"], expected, "after {outcome}");
        }
    }

    #[tokio::test]
    async fn expired_leases() {
        let (app, fake) = setup(json!({}), vec![], 0);
        for (handle, called) in [("h_before", false), ("h_after", true)] {
            let w = message(handle, 1, Trust::OwnerAgent);
            app.store
                .tx(|tx| {
                    store_row(tx, &w, "pending", None, Some(handle), util::now() - 400.0)?;
                    tx.execute("UPDATE wakes SET called=?2 WHERE handle=?1", params![handle, called])?;
                    Ok(())
                })
                .unwrap();
        }
        tick(&app).await.unwrap();
        assert_eq!(status(&app, "h_before"), "fired");
        assert_eq!(status(&app, "h_after"), "ambiguous");
        assert_eq!(record_for(&app, "h_after").unwrap().unwrap()["reason"], EXPIRED);
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
    }

    fn conversation(app: &SharedApp, handle: &str, status: &str) {
        let c = conversations::Conversation {
            handle: handle.into(),
            owner: "claude".into(),
            destination: "mailbox".into(),
            status: status.into(),
            ..Default::default()
        };
        conversations::create(app, c).unwrap();
    }

    fn answered(app: &SharedApp, handle: &str) {
        conversations::update(app, handle, |c| c.status = "answered".into()).unwrap();
    }

    fn cursors(fake: &Fake) -> Vec<i64> {
        fake.seen.lock().unwrap().iter().map(|w| w.cursor).collect()
    }

    #[tokio::test]
    async fn a_message_during_the_provider_call_gets_its_own_wake() {
        let (app, fake) = setup(json!({}), vec![], 50);
        conversation(&app, "h_1", "delivered");
        let (_, second) =
            tokio::join!(wake(&app, message("h_1", 1, Trust::Owner)), wake(&app, message("h_1", 2, Trust::Owner)));
        assert_eq!(second.unwrap()["outcome"], "superseded");
        answered(&app, "h_1");
        conversation_changed(&app, "h_1").await.unwrap();
        assert_eq!(cursors(&fake), [1, 2]);

        // The same when the lease had run out during the call.
        conversation(&app, "h_2", "delivered");
        let first = message("h_2", 1, Trust::Owner);
        app.store
            .tx(|tx| {
                store_row(tx, &first, "pending", None, Some("lost"), util::now() - 400.0)?;
                Ok(tx.execute("UPDATE wakes SET called=1 WHERE handle='h_2'", [])?)
            })
            .unwrap();
        assert_eq!(wake(&app, message("h_2", 2, Trust::Owner)).await.unwrap()["outcome"], "ambiguous");
        answered(&app, "h_2");
        conversation_changed(&app, "h_2").await.unwrap();
        assert_eq!(cursors(&fake), [1, 2, 2]);
    }

    #[tokio::test]
    async fn an_answer_that_outruns_the_provider_still_lets_the_next_message_wake() {
        let (app, fake) = setup(json!({}), vec![], 100);
        start(&app);
        conversation(&app, "h_1", "delivered");
        let first = tokio::spawn({
            let app = app.clone();
            async move { wake(&app, message("h_1", 1, Trust::Owner)).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        wake(&app, message("h_1", 2, Trust::Owner)).await.unwrap();
        answered(&app, "h_1");
        first.await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(cursors(&fake), [1, 2]);
    }

    #[tokio::test]
    async fn a_retry_sends_the_newest_message() {
        let (app, fake) = setup(json!({}), vec![failed("http_refused", None, true)], 50);
        conversation(&app, "h_1", "delivered");
        let (first, _) =
            tokio::join!(wake(&app, message("h_1", 1, Trust::Owner)), wake(&app, message("h_1", 2, Trust::Owner)));
        assert_eq!(first.unwrap()["outcome"], "failed");
        assert_eq!(retry(&app, "h_1").await.unwrap()["outcome"], "fired");
        assert_eq!(cursors(&fake), [1, 2]);
    }

    #[tokio::test]
    async fn finished_work_is_not_woken_again() {
        for status in ["answered", "cancelled"] {
            let (app, fake) = setup(json!({}), vec![failed("http_refused", None, true)], 0);
            conversation(&app, "h_1", "delivered");
            wake(&app, message("h_1", 1, Trust::Owner)).await.unwrap();
            conversations::update(&app, "h_1", |c| c.status = status.into()).unwrap();
            assert_eq!(retry(&app, "h_1").await.unwrap()["outcome"], "skipped", "{status}");
            assert_eq!(cursors(&fake), [1]);
            assert!(failed_handles(&app).unwrap().is_empty());
        }

        // A message noted for later is dropped with a cancelled conversation.
        let (app, fake) = setup(json!({}), vec![], 0);
        conversation(&app, "h_1", "delivered");
        for cursor in [1, 2] {
            wake(&app, message("h_1", cursor, Trust::Owner)).await.unwrap();
        }
        conversations::update(&app, "h_1", |c| c.status = "cancelled".into()).unwrap();
        app.store.with(|c| Ok(c.execute("UPDATE wakes SET updated_at=updated_at-1000", [])?)).unwrap();
        tick(&app).await.unwrap();
        assert_eq!(cursors(&fake), [1]);
        let noted = "SELECT count(*) FROM wakes WHERE follow_up IS NOT NULL";
        assert_eq!(app.store.with(|c| Ok(c.query_row(noted, [], |r| r.get::<_, i64>(0))?)).unwrap(), 0);
    }

    #[tokio::test]
    async fn a_late_wake_starts_with_its_full_restriction() {
        let (app, _) = setup(json!({}), vec![failed("http_refused", None, true)], 0);
        let mode = modes::Mode { mode: "assist".into(), ..Default::default() };
        modes::restrict(&app, "claude", "h_1", &mode).unwrap();
        let until = |set: Option<f64>| {
            app.store
                .with(|c| {
                    if let Some(at) = set {
                        c.execute("UPDATE mode_restrictions SET until=?1", [at])?;
                    }
                    Ok(c.query_row("SELECT until FROM mode_restrictions", [], |r| r.get::<_, f64>(0))?)
                })
                .unwrap()
        };
        until(Some(1.0));
        wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap();
        assert_eq!(until(None), 1.0);
        assert_eq!(retry(&app, "h_1").await.unwrap()["outcome"], "fired");
        assert!(until(None) > util::now() + 3000.0);
    }

    #[tokio::test]
    async fn another_project_is_out_of_scope() {
        let (app, fake) = setup(json!({}), vec![], 0);
        let mut w = message("h_1", 1, Trust::Owner);
        w.routine = routine("app-one", Some("app"), false);
        w.project = Some("other".into());
        let out = wake(&app, w).await.unwrap();
        assert_eq!((&out["outcome"], &out["fired"]), (&json!("skipped"), &json!(false)));
        assert!(fake.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn burst_cap_holds_agents_but_not_the_owner_and_sends_one_digest() {
        let (app, fake) = setup(
            json!({"fire_caps": {"routines": {"main": {"burst": {"count": 1, "window_seconds": 60}}}}}),
            vec![],
            0,
        );
        assert_eq!(wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap()["outcome"], "fired");
        for h in ["h_2", "h_3"] {
            let out = wake(&app, message(h, 2, Trust::OwnerAgent)).await.unwrap();
            assert_eq!((&out["outcome"], &out["wake_queued"]), (&json!("queued"), &json!(true)));
        }
        assert_eq!(wake(&app, message("h_4", 4, Trust::Owner)).await.unwrap()["outcome"], "fired");
        let main = routine("main", None, false);
        let usage = caps_status(&app, &main).unwrap();
        assert_eq!((&usage["burst_used"], &usage["pending"]), (&json!(2), &json!(2)));

        tick(&app).await.unwrap();
        assert_eq!(status(&app, "h_2"), "queued");
        app.store.with(|c| Ok(c.execute("UPDATE wake_fires SET at=at-61", [])?)).unwrap();
        tick(&app).await.unwrap();
        assert_eq!((status(&app, "h_2"), status(&app, "h_3")), ("fired".into(), "fired".into()));
        let seen = fake.seen.lock().unwrap();
        let digest = seen.last().unwrap();
        assert_eq!((seen.len(), digest.is_digest(), digest.subject.as_str()), (3, true, "Inbox digest"));
        assert!(digest.text.starts_with("2 messages"));
    }

    #[tokio::test]
    async fn a_failed_digest_waits_again() {
        let caps = json!({"fire_caps": {"burst": {"count": 1, "window_seconds": 60}}});
        let (app, _) = setup(caps, vec![Fired::Ok(json!({})), failed("http_refused", None, true)], 0);
        wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap();
        wake(&app, message("h_2", 2, Trust::OwnerAgent)).await.unwrap();
        app.store.with(|c| Ok(c.execute("UPDATE wake_fires SET at=at-61", [])?)).unwrap();
        tick(&app).await.unwrap();
        assert_eq!(status(&app, "h_2"), "queued");
        app.store.with(|c| Ok(c.execute("UPDATE wakes SET lease_until=0", [])?)).unwrap();
        tick(&app).await.unwrap();
        assert_eq!(status(&app, "h_2"), "fired");
    }

    #[tokio::test]
    async fn caps_from_config_and_run_time() {
        let main = routine("main", None, false);
        let read = |cfg: Value| caps(&App::for_tests(test_config(cfg)), &main).unwrap();
        assert_eq!(read(json!({})), Caps::STANDARD);
        assert_eq!(read(json!({"fire_caps": null})), Caps::NONE);
        assert_eq!(read(json!({"fire_caps": {"daily": null}})), Caps { burst: Some((300, 600.0)), daily: None });
        let both = json!({"fire_caps": {"routines": {"main": {"daily": 1}, "rt:routine:main": {"daily": 2}}}});
        assert_eq!(read(both.clone()).daily, Some(2));

        let app = App::for_tests(test_config(both));
        let out = set_caps(&app, &main, Some(7), None).unwrap();
        assert_eq!(out["burst"], json!({"count": 7, "window_seconds": 600}));
        assert_eq!(out["daily"], Value::Null);
        assert!(set_caps(&app, &main, Some(0), None).is_err());
    }

    #[tokio::test]
    async fn daily_cap_counts_from_local_midnight() {
        let app = App::for_tests(test_config(json!({"timezone": "America/New_York"})));
        let at = |t: &str| util::parse_iso(t).unwrap();
        assert_eq!(util::iso(day_start(&app, at("2026-01-02T03:00:00Z"))), "2026-01-01T05:00:00+00:00");
        // The clock changed at 02:00 that morning, so midnight still had winter time.
        assert_eq!(util::iso(day_start(&app, at("2026-03-08T20:00:00Z"))), "2026-03-08T05:00:00+00:00");

        let (app, _) = setup(json!({"fire_caps": {"daily": 1}}), vec![], 0);
        wake(&app, message("h_1", 1, Trust::OwnerAgent)).await.unwrap();
        let held = wake(&app, message("h_2", 2, Trust::OwnerAgent)).await.unwrap();
        assert_eq!(held["reason"], "daily cap reached");
        app.store.with(|c| Ok(c.execute("UPDATE wake_fires SET at=at-86401", [])?)).unwrap();
        tick(&app).await.unwrap();
        assert_eq!(status(&app, "h_2"), "fired");
    }

    #[tokio::test]
    async fn a_later_message_wakes_again_after_the_open_period() {
        let (app, fake) = setup(json!({}), vec![], 0);
        wake(&app, message("h_1", 1, Trust::Owner)).await.unwrap();
        let noted = wake(&app, message("h_1", 2, Trust::Owner)).await.unwrap();
        assert_eq!((&noted["fired"], &noted["already_fired"]), (&json!(false), &json!(true)));
        tick(&app).await.unwrap();
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        app.store.with(|c| Ok(c.execute("UPDATE wakes SET updated_at=updated_at-901", [])?)).unwrap();
        tick(&app).await.unwrap();
        tick(&app).await.unwrap();
        let seen = fake.seen.lock().unwrap();
        assert_eq!((seen.len(), seen[1].cursor), (2, 2));
    }
}
