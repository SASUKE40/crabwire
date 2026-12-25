//! What the block remembers: deliveries, repositories it has met, its own writes, counters.

use super::event::{Author, Event};
use crate::{Result, app::SharedApp, core::conversations, util};
use rusqlite::{OptionalExtension, Row, Transaction, params};

const DAY_S: f64 = 86_400.0;
const MAX_OPEN: i64 = 1000;
const MAX_KNOWN: i64 = 100_000;
const MAX_UNROUTED: usize = 20;
/// How long a label or close event may take to arrive.
const ECHO_S: f64 = 60.0;

pub enum Accepted {
    New,
    Duplicate,
    Full,
}

pub struct Delivery {
    seq: i64,
    pub at: f64,
    pub handle: String,
    pub event: Event,
    pub bound: Option<String>,
    /// The sender rate has been charged, or the event is in the digest.
    pub counted: bool,
    /// The turn cap of its thread has been charged.
    pub turned: bool,
}

/// Remembers a delivery and queues it, unless it is known or too many wait.
pub fn accept(app: &SharedApp, ev: &Event) -> Result<Accepted> {
    let now = util::now();
    app.store.tx(|tx| {
        tx.execute("DELETE FROM github_deliveries WHERE at<?1 AND event IS NULL", [now - DAY_S])?;
        let known =
            tx.query_row("SELECT 1 FROM github_deliveries WHERE id=?1", [&ev.delivery], |_| Ok(())).optional()?;
        if known.is_some() {
            return Ok(Accepted::Duplicate);
        }
        let open: i64 =
            tx.query_row("SELECT COUNT(*) FROM github_deliveries WHERE event IS NOT NULL", [], |r| r.get(0))?;
        if open >= MAX_OPEN {
            return Ok(Accepted::Full);
        }
        tx.execute(
            "INSERT INTO github_deliveries (id, at, repo, handle, event) VALUES (?1,?2,?3,?4,?5)",
            params![
                ev.delivery,
                now,
                ev.repo.as_deref().unwrap_or_default(),
                conversations::new_handle(),
                serde_json::to_string(ev)?
            ],
        )?;
        let oldest = tx.last_insert_rowid() - MAX_KNOWN;
        tx.execute("DELETE FROM github_deliveries WHERE seq<=?1 AND event IS NULL", [oldest])?;
        Ok(Accepted::New)
    })
}

/// A delivery that waits for another attempt stays with its agent.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute(
        "UPDATE github_deliveries SET bound=json_set(bound, '$[0]', ?2)
         WHERE event IS NOT NULL AND json_extract(bound, '$[0]')=?1",
        [format!("agent:{from}"), format!("agent:{to}")],
    )?;
    Ok(())
}

/// Repositories with unfinished deliveries.
pub fn open_repos(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT DISTINCT repo FROM github_deliveries WHERE event IS NOT NULL")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

pub fn next(app: &SharedApp, repo: &str) -> Result<Option<Delivery>> {
    let read = |r: &Row| {
        let event = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default();
        let (seq, at, handle) = (r.get(0)?, r.get(1)?, r.get(2)?);
        Ok(Delivery { seq, at, handle, event, bound: r.get(4)?, counted: r.get(5)?, turned: r.get(6)? })
    };
    app.store.with(|c| {
        let sql = "SELECT seq, at, handle, event, bound, counted, turned FROM github_deliveries
                   WHERE repo=?1 AND event IS NOT NULL ORDER BY seq LIMIT 1";
        Ok(c.query_row(sql, [repo], read).optional()?)
    })
}

/// Saves what a later attempt must not do again.
pub fn save(app: &SharedApp, d: &Delivery) -> Result<()> {
    app.store.with(|c| {
        c.execute(
            "UPDATE github_deliveries SET bound=?2, counted=?3, turned=?4 WHERE seq=?1",
            params![d.seq, d.bound, d.counted, d.turned],
        )?;
        Ok(())
    })
}

pub fn finish(app: &SharedApp, d: &Delivery) -> Result<()> {
    app.store.with(|c| Ok(c.execute("UPDATE github_deliveries SET event=NULL WHERE seq=?1", [d.seq]).map(drop)?))
}

// ---- Repositories ----

pub fn note_placed(app: &SharedApp, repo: &str) -> Result<()> {
    app.store.with(|c| {
        let sql = "INSERT INTO github_repos VALUES (?1,?2,NULL)
                   ON CONFLICT(repo) DO UPDATE SET placed_at=excluded.placed_at, unrouted_at=NULL";
        Ok(c.execute(sql, params![repo, util::now()]).map(drop)?)
    })
}

/// Remembers a repository whose event had no place. True when it had one before.
pub fn note_unrouted(app: &SharedApp, repo: &str) -> Result<bool> {
    app.store.tx(|tx| {
        let sql = "INSERT INTO github_repos VALUES (?1,NULL,?2)
                   ON CONFLICT(repo) DO UPDATE SET unrouted_at=excluded.unrouted_at";
        tx.execute(sql, params![repo, util::now()])?;
        // Anybody who can send events can name repositories, so only the latest strangers are kept.
        tx.execute(
            "DELETE FROM github_repos WHERE placed_at IS NULL AND repo NOT IN
             (SELECT repo FROM github_repos WHERE unrouted_at IS NOT NULL ORDER BY unrouted_at DESC LIMIT ?1)",
            [MAX_UNROUTED],
        )?;
        Ok(tx.query_row("SELECT placed_at IS NOT NULL FROM github_repos WHERE repo=?1", [repo], |r| r.get(0))?)
    })
}

/// The latest repositories without a place, newest first.
pub fn unrouted(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let sql = "SELECT repo FROM github_repos WHERE unrouted_at IS NOT NULL ORDER BY unrouted_at DESC LIMIT ?1";
        Ok(c.prepare(sql)?.query_map([MAX_UNROUTED], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Every repository that sent an event which was kept.
pub fn seen(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT repo FROM github_repos ORDER BY repo")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

// ---- Counters ----

/// Counts a webhook that was refused or an event that did not reach anybody it should have.
pub fn count_refused(app: &SharedApp) {
    let sql = "INSERT INTO github_counts VALUES ('refused',1) ON CONFLICT(name) DO UPDATE SET n=n+1";
    if let Err(e) = app.store.with(|c| Ok(c.execute(sql, [])?)) {
        tracing::warn!("refused GitHub events are not counted: {e}");
    }
}

pub fn refused(app: &SharedApp) -> Result<u64> {
    let sql = "SELECT n FROM github_counts WHERE name='refused'";
    app.store.with(|c| Ok(c.query_row(sql, [], |r| r.get(0)).optional()?.unwrap_or_default()))
}

// ---- Own writes ----

/// A change this server made, whose webhook must not wake anybody.
pub enum Echo<'a> {
    /// Issue, comment or review reply, by its id. Ids of different kinds do not overlap in one event type.
    Created {
        event: &'static str,
        id: i64,
    },
    Label {
        number: i64,
        name: &'a str,
        account: i64,
    },
    Close {
        number: i64,
        reason: &'static str,
        account: i64,
    },
}

pub fn expect(app: &SharedApp, repo: &str, echo: Echo) -> Result<()> {
    let now = util::now();
    let (kind, number, value, account, life) = match echo {
        Echo::Created { event, id } => (event, None, id.to_string(), None, DAY_S),
        Echo::Label { number, name, account } => ("labeled", Some(number), name.to_string(), Some(account), ECHO_S),
        Echo::Close { number, reason, account } => ("closed", Some(number), reason.to_string(), Some(account), ECHO_S),
    };
    app.store.tx(|tx| {
        tx.execute("DELETE FROM github_echoes WHERE until<?1", [now - DAY_S])?;
        tx.execute(
            "INSERT INTO github_echoes (repo, kind, number, value, account, until) VALUES (?1,?2,?3,?4,?5,?6)",
            params![repo, kind, number, value, account, now + life],
        )?;
        Ok(())
    })
}

/// True when the event reports a change made here. Labels and closing are matched once each, so the same change made
/// again by hand counts as a real event.
pub fn is_echo(app: &SharedApp, repo: &str, ev: &Event, at: f64) -> Result<bool> {
    if let Some(id) = ev.change.created {
        return app.store.with(|c| {
            let sql = "SELECT 1 FROM github_echoes WHERE repo=?1 AND kind=?2 AND value=?3 AND until>=?4";
            let found = c.query_row(sql, params![repo, ev.event, id.to_string(), at], |_| Ok(())).optional()?;
            Ok(found.is_some())
        });
    }
    let value = match (ev.event.as_str(), ev.action.as_deref()) {
        ("issues" | "pull_request", Some("labeled")) => ev.change.label.as_deref(),
        ("issues", Some("closed")) => ev.change.state_reason.as_deref(),
        // Pull requests are closed the same way, but their events give no reason.
        ("pull_request", Some("closed")) if ev.merged != Some(true) => Some(super::tools::DUPLICATE_REASON),
        _ => None,
    };
    let (Some(value), Author { id: Some(account), .. }) = (value, ev.sender) else { return Ok(false) };
    app.store.with(|c| {
        let sql = "DELETE FROM github_echoes WHERE id=(SELECT id FROM github_echoes WHERE repo=?1 AND kind=?2
                   AND number=?3 AND value=?4 AND account=?5 AND until>=?6 ORDER BY id LIMIT 1)";
        Ok(c.execute(sql, params![repo, ev.action, ev.number, value, account, at])? > 0)
    })
}
