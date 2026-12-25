//! One row per handle: what was sent, how to recognise it in the thread, and how far the thread was read.

use crate::{Result, app::SharedApp, util};
use rusqlite::{Connection, OptionalExtension, Params, Row, params};
use serde::{Deserialize, Serialize};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS capy_follows (
    handle TEXT PRIMARY KEY, block TEXT NOT NULL, thread TEXT, digest TEXT, open INTEGER NOT NULL,
    cursor TEXT, created_at REAL NOT NULL, state TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS capy_follows_thread ON capy_follows (block, thread);
CREATE INDEX IF NOT EXISTS capy_follows_digest ON capy_follows (digest) WHERE digest NOT NULL;
CREATE INDEX IF NOT EXISTS capy_follows_open ON capy_follows (block) WHERE open = 1;
";

/// Message ids kept to recognise one that arrives twice.
const SEEN: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Delivery {
    /// A request is under way.
    #[default]
    Sending,
    /// Capy may have it.
    Pending,
    Sent,
    Failed,
    Cancelled,
}

/// The last answer that belongs to the handle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Answer {
    pub text: String,
    pub from: serde_json::Value,
    pub attachments: Vec<super::read::Attachment>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct State {
    pub delivery: Delivery,
    /// Time of the last request; tells a request under way from one that a restart cut off.
    pub asked_at: f64,
    pub agent: String,
    /// `capy:captain:<id>`
    pub target: String,
    /// Level of the route, or `explicit`.
    pub route: String,
    /// The handle started the thread, so everything the thread says answers it.
    pub new_thread: bool,
    pub client_keys: Vec<String>,
    pub message_ids: Vec<String>,
    /// The latest message to the thread is one of the handle's own.
    pub owned: bool,
    /// Thread status the handle knows of.
    pub status: String,
    /// The last question passed on.
    pub ask: Option<String>,
    pub answer: Option<Answer>,
    pub pull_requests: Vec<String>,
    pub seen: Vec<String>,
    /// Its agent was told that following stopped, and nothing came since.
    pub reported: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Follow {
    pub handle: String,
    pub block: String,
    pub thread: Option<String>,
    pub digest: Option<String>,
    pub open: bool,
    pub cursor: Option<String>,
    pub created_at: f64,
    pub state: State,
}

impl Follow {
    pub fn owns_output(&self) -> bool {
        self.state.new_thread || self.state.owned
    }
    pub fn mode(&self) -> &'static str {
        if self.state.new_thread { "new_thread" } else { "message" }
    }
    pub fn mark_seen(&mut self, id: &str) {
        let seen = &mut self.state.seen;
        if !id.is_empty() && !seen.iter().any(|s| s == id) {
            seen.push(id.into());
            seen.drain(..seen.len().saturating_sub(SEEN));
        }
    }
    /// Cursors only move forward.
    pub fn advance(&mut self, id: Option<&str>) {
        if let Some(id) = id.filter(|id| self.cursor.as_deref().is_none_or(|c| *id > c)) {
            self.cursor = Some(id.into());
        }
    }
    pub fn add_pull_requests(&mut self, links: Vec<String>) {
        self.state.pull_requests.extend(links);
        self.state.pull_requests.sort_unstable();
        self.state.pull_requests.dedup();
    }
    /// True while a request may still be running.
    pub fn is_sending(&self, now: f64) -> bool {
        self.state.delivery == Delivery::Sending && now - self.state.asked_at < super::send::LONGEST_SEND_S
    }
}

fn read(r: &Row) -> rusqlite::Result<Follow> {
    let state: String = r.get("state")?;
    let state = serde_json::from_str(&state)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?;
    Ok(Follow {
        handle: r.get("handle")?,
        block: r.get("block")?,
        thread: r.get("thread")?,
        digest: r.get("digest")?,
        open: r.get("open")?,
        cursor: r.get("cursor")?,
        created_at: r.get("created_at")?,
        state,
    })
}

pub(super) fn select(c: &Connection, clause: &str, args: impl Params) -> Result<Vec<Follow>> {
    let mut q = c.prepare_cached(&format!("SELECT * FROM capy_follows {clause}"))?;
    Ok(q.query_map(args, read)?.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn save(c: &Connection, f: &Follow) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO capy_follows (handle, block, thread, digest, open, cursor, created_at, state)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(handle) DO UPDATE SET block=?2, thread=?3, digest=?4, open=?5, cursor=?6, created_at=?7, state=?8",
    )?
    .execute(params![
        f.handle,
        f.block,
        f.thread,
        f.digest,
        f.open,
        f.cursor,
        f.created_at,
        serde_json::to_string(&f.state)?,
    ])?;
    Ok(())
}

pub(super) fn find(c: &Connection, handle: &str) -> Result<Option<Follow>> {
    Ok(c.prepare_cached("SELECT * FROM capy_follows WHERE handle=?1")?.query_row([handle], read).optional()?)
}

pub(super) fn get(app: &SharedApp, handle: &str) -> Result<Option<Follow>> {
    app.store.with(|c| find(c, handle))
}

/// Changes a row inside the caller's transaction. A row that is gone stays gone.
pub(super) fn change(c: &Connection, handle: &str, f: impl FnOnce(&mut Follow)) -> Result<Option<Follow>> {
    let Some(mut row) = find(c, handle)? else { return Ok(None) };
    f(&mut row);
    save(c, &row)?;
    Ok(Some(row))
}

pub(super) fn update(app: &SharedApp, handle: &str, f: impl FnOnce(&mut Follow)) -> Result<Option<Follow>> {
    app.store.tx(|tx| change(tx, handle, f))
}

/// Forgets a send that never went out.
pub(super) fn remove(app: &SharedApp, handle: &str) -> Result<()> {
    app.store.with(|c| Ok(c.execute("DELETE FROM capy_follows WHERE handle=?1", [handle])?)).map(drop)
}

/// Open handles of a thread, oldest first.
pub(super) fn open_in(app: &SharedApp, block: &str, thread: &str) -> Result<Vec<Follow>> {
    let clause = "WHERE block=?1 AND thread=?2 AND open=1 ORDER BY created_at, handle";
    app.store.with(|c| select(c, clause, [block, thread]))
}

pub(super) fn all_open(app: &SharedApp, block: &str) -> Result<Vec<Follow>> {
    app.store.with(|c| select(c, "WHERE block=?1 AND open=1 ORDER BY created_at, handle", [block]))
}

/// Every handle of a thread, newest first.
pub(super) fn of_thread(app: &SharedApp, block: &str, thread: &str) -> Result<Vec<Follow>> {
    app.store.with(|c| select(c, "WHERE block=?1 AND thread=?2 ORDER BY created_at DESC, handle", [block, thread]))
}

pub(super) fn newest(app: &SharedApp, block: &str, limit: u32) -> Result<Vec<Follow>> {
    let clause = "WHERE block=?1 AND thread NOT NULL ORDER BY created_at DESC, handle LIMIT ?2";
    app.store.with(|c| select(c, clause, params![block, limit]))
}

/// What a send may do, decided in one transaction so that two equal sends cannot both go out.
pub(super) enum Claim {
    New,
    /// An equal send has it already.
    Duplicate(Box<Follow>),
    /// An equal send may not have arrived: repeat that one.
    Again(Box<Follow>),
}

pub(super) fn claim(app: &SharedApp, new: &Follow, window_s: f64) -> Result<Claim> {
    let now = util::now();
    app.store.tx(|tx| {
        let clause = "WHERE digest=?1 AND created_at>?2 ORDER BY created_at DESC";
        let same = select(tx, clause, params![new.digest, now - window_s])?;
        let counts = |f: &Follow| !matches!(f.state.delivery, Delivery::Failed | Delivery::Cancelled);
        let Some(mut first) = same.into_iter().find(counts) else {
            save(tx, new)?;
            return Ok(Claim::New);
        };
        if !first.open || first.state.delivery == Delivery::Sent || first.is_sending(now) {
            return Ok(Claim::Duplicate(Box::new(first)));
        }
        first.state.delivery = Delivery::Sending;
        first.state.asked_at = now;
        save(tx, &first)?;
        Ok(Claim::Again(Box::new(first)))
    })
}
