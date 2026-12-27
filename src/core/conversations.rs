//! Conversation records: one row per handle (docs/spec/10-core.md section 4).

use crate::{Error, Result, app::SharedApp, bus::Event, types::*};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::Value;
use std::collections::BTreeSet;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS conversations (
    handle TEXT PRIMARY KEY, owner TEXT NOT NULL, destination TEXT NOT NULL, ref TEXT, project TEXT, title TEXT,
    target TEXT, status TEXT NOT NULL, open INTEGER NOT NULL, root TEXT, forward_of TEXT, in_reply_to TEXT,
    origin TEXT NOT NULL, sender TEXT NOT NULL, data TEXT NOT NULL, created_at REAL NOT NULL, updated_at REAL NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS conversations_ref ON conversations (destination, ref);
CREATE INDEX IF NOT EXISTS conversations_open ON conversations (destination) WHERE open = 1;
CREATE INDEX IF NOT EXISTS conversations_root ON conversations (root);
CREATE INDEX IF NOT EXISTS conversations_forward ON conversations (forward_of);
CREATE INDEX IF NOT EXISTS conversations_reply ON conversations (in_reply_to);
CREATE INDEX IF NOT EXISTS conversations_updated ON conversations (updated_at);
";

pub const MAILBOX: &str = "mailbox";

#[derive(Debug, Clone, Default)]
pub struct Conversation {
    pub handle: String,
    /// Agent that receives its items; for a mailbox message, the recipient.
    pub owner: String,
    /// `mailbox` or a block name.
    pub destination: String,
    /// Mailbox: the sending agent. Block: the external id.
    pub ref_: Option<String>,
    pub project: Option<String>,
    pub title: Option<String>,
    /// Address it was sent to.
    pub target: Option<String>,
    pub status: String,
    pub open: bool,
    /// First handle of the thread; `create` fills in the handle itself.
    pub root: Option<String>,
    pub forward_of: Option<String>,
    pub in_reply_to: Option<String>,
    /// Where the work started when that was a chat, webhook or repository: `{block, ...}`. Drives `Block::relay`.
    pub origin: Value,
    /// Provenance `from` object of the sender.
    pub from: Value,
    /// Free-form block data. The core keeps `route` and `capy_thread` here.
    pub data: Value,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Conversation {
    pub fn is_mailbox(&self) -> bool {
        self.destination == MAILBOX
    }
    /// The agent that sent a mailbox message; `None` when an outside sender did.
    pub fn sender(&self) -> Option<&str> {
        let by_agent = self.is_mailbox() && self.from["kind"] == "agent";
        self.ref_.as_deref().filter(|_| by_agent)
    }
    pub fn is_participant(&self, agent: &str) -> bool {
        self.owner == agent || self.sender() == Some(agent)
    }
    /// Block that relays answers to where the work started.
    pub fn origin_block(&self) -> Option<&str> {
        self.origin["block"].as_str()
    }
    pub fn root(&self) -> &str {
        self.root.as_deref().unwrap_or(&self.handle)
    }
}

pub fn new_handle() -> String {
    format!("h_{}", hex::encode(crate::util::random_bytes::<8>()))
}

/// `h_[A-Za-z0-9_-]{1,80}`
pub fn valid_handle(text: &str) -> bool {
    text.strip_prefix("h_").is_some_and(|t| {
        (1..=80).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

const COLUMNS: &str = "handle, owner, destination, ref, project, title, target, status, open, root, forward_of, \
                       in_reply_to, origin, sender, data, created_at, updated_at";

fn read(r: &Row) -> rusqlite::Result<Conversation> {
    let json = |i| Ok::<_, rusqlite::Error>(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or_default());
    Ok(Conversation {
        handle: r.get(0)?,
        owner: r.get(1)?,
        destination: r.get(2)?,
        ref_: r.get(3)?,
        project: r.get(4)?,
        title: r.get(5)?,
        target: r.get(6)?,
        status: r.get(7)?,
        open: r.get(8)?,
        root: r.get(9)?,
        forward_of: r.get(10)?,
        in_reply_to: r.get(11)?,
        origin: json(12)?,
        from: json(13)?,
        data: json(14)?,
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    })
}

fn select(app: &SharedApp, clause: &str, params: impl rusqlite::Params) -> Result<Vec<Conversation>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(&format!("SELECT {COLUMNS} FROM conversations {clause}"))?;
        Ok(q.query_map(params, read)?.collect::<rusqlite::Result<_>>()?)
    })
}

pub(super) fn find(c: &Connection, handle: &str) -> Result<Option<Conversation>> {
    let sql = format!("SELECT {COLUMNS} FROM conversations WHERE handle=?1");
    Ok(c.prepare_cached(&sql)?.query_row([handle], read).optional()?)
}

/// Inserts or replaces the row. Keeps the archive mark.
fn write(c: &Connection, v: &Conversation) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO conversations (handle, owner, destination, ref, project, title, target, status, open, root,
             forward_of, in_reply_to, origin, sender, data, created_at, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
         ON CONFLICT(handle) DO UPDATE SET owner=?2, destination=?3, ref=?4, project=?5, title=?6, target=?7,
             status=?8, open=?9, root=?10, forward_of=?11, in_reply_to=?12, origin=?13, sender=?14, data=?15,
             created_at=?16, updated_at=?17",
    )?
    .execute(params![
        v.handle,
        v.owner,
        v.destination,
        v.ref_,
        v.project,
        v.title,
        v.target,
        v.status,
        v.open,
        v.root,
        v.forward_of,
        v.in_reply_to,
        v.origin.to_string(),
        v.from.to_string(),
        v.data.to_string(),
        v.created_at,
        v.updated_at,
    ])?;
    Ok(())
}

pub(super) fn insert(c: &Connection, mut v: Conversation) -> Result<Conversation> {
    if v.handle.is_empty() {
        v.handle = new_handle();
    }
    if find(c, &v.handle)?.is_some() {
        return Err(Error::conflict(format!("{} already exists", v.handle)));
    }
    let now = crate::util::now();
    for t in [&mut v.created_at, &mut v.updated_at] {
        if *t == 0.0 {
            *t = now;
        }
    }
    v.root.get_or_insert_with(|| v.handle.clone());
    write(c, &v)?;
    // The thread moves up with every message in it.
    c.prepare_cached("UPDATE conversations SET updated_at=max(updated_at, ?2) WHERE handle=?1")?
        .execute(params![v.root, v.updated_at])?;
    Ok(v)
}

/// Changes a record inside the caller's transaction. The caller emits `Event::Conversation`.
pub(super) fn change(c: &Connection, handle: &str, f: impl FnOnce(&mut Conversation)) -> Result<Conversation> {
    let mut v = find(c, handle)?.ok_or_else(missing)?;
    f(&mut v);
    v.handle = handle.to_string();
    v.updated_at = crate::util::now();
    write(c, &v)?;
    Ok(v)
}

fn missing() -> Error {
    Error::not_found("Conversation not found.")
}

pub(super) fn changed(app: &SharedApp, handle: &str) {
    app.bus.emit(Event::Conversation { handle: handle.to_string() });
}

/// Inserts the record; fills `handle` and times when empty.
pub fn create(app: &SharedApp, c: Conversation) -> Result<Conversation> {
    let made = app.store.tx(|tx| insert(tx, c))?;
    changed(app, &made.handle);
    Ok(made)
}

/// Drops a record whose message was never sent.
pub(super) fn remove(app: &SharedApp, handle: &str) -> Result<()> {
    app.store.with(|c| Ok(c.execute("DELETE FROM conversations WHERE handle=?1", [handle])?))?;
    changed(app, handle);
    Ok(())
}

pub fn get(app: &SharedApp, handle: &str) -> Result<Option<Conversation>> {
    app.store.with(|c| find(c, handle))
}

/// Reads, changes and writes the record in one transaction, then emits `Event::Conversation`.
pub fn update(app: &SharedApp, handle: &str, f: impl FnOnce(&mut Conversation)) -> Result<Conversation> {
    let v = app.store.tx(|tx| change(tx, handle, f))?;
    changed(app, handle);
    Ok(v)
}

/// Newest conversation of a block with this external id.
pub fn by_ref(app: &SharedApp, destination: &str, ref_: &str) -> Result<Option<Conversation>> {
    let clause = "WHERE destination=?1 AND ref=?2 ORDER BY created_at DESC LIMIT 1";
    Ok(select(app, clause, [destination, ref_])?.pop())
}

pub fn open_for(app: &SharedApp, destination: &str) -> Result<Vec<Conversation>> {
    select(app, "WHERE destination=?1 AND open=1 ORDER BY created_at", [destination])
}

/// Open block conversations an agent started, newest first, at most 20 for each block.
pub(super) fn open_of(app: &SharedApp, agent: &str) -> Result<Vec<Conversation>> {
    let clause = "WHERE owner=?1 AND open=1 AND archived=0 AND destination<>'mailbox' AND handle IN (
            SELECT handle FROM (SELECT handle, row_number() OVER (PARTITION BY destination ORDER BY created_at DESC) n
                FROM conversations WHERE owner=?1 AND open=1 AND archived=0) WHERE n<=20)
        ORDER BY created_at DESC";
    select(app, clause, [agent])
}

/// Thread roots the owner did not archive, latest activity first.
pub fn roots(app: &SharedApp) -> Result<Vec<Conversation>> {
    select(app, "WHERE root=handle AND archived=0 ORDER BY updated_at DESC, handle DESC", [])
}

/// The record when `who` may read it, else the uniform `Conversation not found.` error.
pub fn readable(app: &SharedApp, who: &Caller, handle: &str) -> Result<Conversation> {
    if !valid_handle(handle) || is_archived(app, handle)? {
        return Err(missing());
    }
    let c = get(app, handle)?.ok_or_else(missing)?;
    let allowed = who.owner || (c.is_participant(&who.agent) && who.in_scope(c.project.as_deref()));
    if allowed { Ok(c) } else { Err(missing()) }
}

/// Hides a conversation from every tool, cursor and trace, or shows it again. False when it does not exist.
pub fn set_archived(app: &SharedApp, handle: &str, archived: bool) -> Result<bool> {
    let n = app
        .store
        .with(|c| Ok(c.execute("UPDATE conversations SET archived=?2 WHERE handle=?1", params![handle, archived])?))?;
    changed(app, handle);
    Ok(n > 0)
}
pub fn is_archived(app: &SharedApp, handle: &str) -> Result<bool> {
    app.store.with(|c| {
        let mut q = c.prepare_cached("SELECT archived FROM conversations WHERE handle=?1")?;
        Ok(q.query_row([handle], |r| r.get(0)).optional()?.unwrap_or(false))
    })
}

/// Every handle linked by root, reply or forward, the given one included.
pub fn linked(app: &SharedApp, handle: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(
            "WITH RECURSIVE l(h) AS (
                 VALUES (?1)
                 UNION SELECT b.handle FROM l JOIN conversations a ON a.handle=l.h JOIN conversations b ON b.root=a.root
                 UNION SELECT c.handle FROM l JOIN conversations c ON c.in_reply_to=l.h
                 UNION SELECT c.handle FROM l JOIN conversations c ON c.forward_of=l.h
                 UNION SELECT c.in_reply_to FROM l JOIN conversations c ON c.handle=l.h WHERE c.in_reply_to NOT NULL
                 UNION SELECT c.forward_of FROM l JOIN conversations c ON c.handle=l.h WHERE c.forward_of NOT NULL
                 UNION SELECT i.handle FROM l JOIN inbox_items i ON i.in_reply_to=l.h
             ) SELECT h FROM l",
        )?;
        Ok(q.query_map([handle], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
}

/// Gives every conversation of an agent its new name. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, old: &str, new: &str) -> Result<()> {
    tx.execute("UPDATE conversations SET owner=?2 WHERE owner=?1", [old, new])?;
    tx.execute(
        "UPDATE conversations SET ref=?2 WHERE ref=?1 AND destination='mailbox'
             AND json_extract(sender, '$.kind')='agent'",
        [old, new],
    )?;
    tx.execute("UPDATE conversations SET target='agent:'||?2 WHERE target='agent:'||?1", [old, new])?;
    Ok(())
}
/// Follows a target that got another address, for work that came from a chat.
pub(super) fn rename_target(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    let sql = "UPDATE conversations SET origin=json_set(origin, '$.target_address', ?2)
               WHERE json_extract(origin, '$.target_address')=?1";
    tx.execute(sql, [from, to])?;
    Ok(())
}
/// Agents that sent or got a message in a project.
pub fn correspondents(app: &SharedApp, project: &str) -> Result<BTreeSet<String>> {
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT owner FROM conversations WHERE project=?1 AND destination=?2
             UNION SELECT ref FROM conversations WHERE project=?1 AND destination=?2 AND ref IS NOT NULL",
        )?;
        let rows = q.query_map([project, MAILBOX], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    fn app() -> SharedApp {
        App::for_tests(test_config(json!({})))
    }
    fn caller(agent: &str, scopes: Option<&[&str]>) -> Caller {
        Caller {
            agent: agent.into(),
            owner: false,
            limits: Limits { scopes: scopes.map(|s| s.iter().map(|x| x.to_string()).collect()), ..Default::default() },
            ..Caller::system("mcp")
        }
    }
    fn mail(handle: &str, from: &str, to: &str) -> Conversation {
        Conversation {
            handle: handle.into(),
            owner: to.into(),
            destination: MAILBOX.into(),
            ref_: Some(from.into()),
            project: Some("atlas".into()),
            status: "delivered".into(),
            from: json!({"kind": "agent"}),
            ..Default::default()
        }
    }

    #[test]
    fn records_round_trip_and_updates_emit() {
        let app = app();
        let mut rx = app.bus.subscribe();
        let c =
            create(&app, Conversation { status: "working".into(), open: true, ..mail("", "claude", "codex") }).unwrap();
        assert!(valid_handle(&c.handle) && c.handle.len() == 18);
        assert_eq!(c.root(), c.handle);
        assert!(create(&app, mail(&c.handle, "x", "y")).is_err(), "a handle is never reused");
        update(&app, &c.handle, |c| {
            c.data = json!({"a": [1]});
            c.open = false;
        })
        .unwrap();
        let got = get(&app, &c.handle).unwrap().unwrap();
        assert_eq!((got.data, got.open, got.ref_.as_deref()), (json!({"a": [1]}), false, Some("claude")));
        let want = Event::Conversation { handle: c.handle.clone() };
        assert_eq!((rx.try_recv().unwrap(), rx.try_recv().unwrap()), (want.clone(), want));
        assert!(update(&app, "h_nope", |_| {}).is_err());
    }

    #[test]
    fn only_participants_in_scope_can_read() {
        let app = app();
        create(&app, mail("h_1", "claude", "codex")).unwrap();
        let read = |who: &Caller| readable(&app, who, "h_1").map(|c| c.handle).map_err(|e| e.message);
        for ok in [caller("claude", None), caller("codex", Some(&["project:atlas"])), Caller::system("console")] {
            assert_eq!(read(&ok).unwrap(), "h_1");
        }
        for no in [caller("grok", None), caller("codex", Some(&["general"]))] {
            assert_eq!(read(&no).unwrap_err(), "Conversation not found.");
        }
        assert_eq!(readable(&app, &caller("codex", None), "h_2").unwrap_err().message, "Conversation not found.");
        assert!(set_archived(&app, "h_1", true).unwrap());
        assert!(read(&Caller::system("console")).is_err());
    }

    #[test]
    fn a_block_name_is_no_participant() {
        let app = app();
        create(&app, Conversation { from: json!({"kind": "slack"}), ..mail("h_1", "capy", "codex") }).unwrap();
        assert!(readable(&app, &caller("capy", None), "h_1").is_err());
    }

    #[test]
    fn links_are_followed_both_ways() {
        let app = app();
        create(&app, mail("h_a", "a", "b")).unwrap();
        create(&app, Conversation { in_reply_to: Some("h_a".into()), ..mail("h_b", "b", "a") }).unwrap();
        create(&app, Conversation { forward_of: Some("h_b".into()), ..mail("h_c", "a", "c") }).unwrap();
        create(&app, mail("h_other", "a", "b")).unwrap();
        for start in ["h_a", "h_b", "h_c"] {
            let mut all = linked(&app, start).unwrap();
            all.sort();
            assert_eq!(all, ["h_a", "h_b", "h_c"]);
        }
        assert_eq!(linked(&app, "h_unknown").unwrap(), ["h_unknown"]);
    }

    #[test]
    fn open_lists_are_per_block() {
        let app = app();
        for i in 0..25 {
            let c = Conversation {
                destination: "capy".into(),
                open: true,
                ref_: Some("jam_1".into()),
                ..mail("", "", "claude")
            };
            create(&app, Conversation { created_at: f64::from(i + 1), handle: format!("h_{i}"), ..c }).unwrap();
        }
        create(&app, Conversation { destination: "dots".into(), open: true, ..mail("h_d", "", "claude") }).unwrap();
        assert_eq!(open_for(&app, "capy").unwrap().len(), 25);
        assert_eq!(open_of(&app, "claude").unwrap().len(), 21);
        assert_eq!(by_ref(&app, "capy", "jam_1").unwrap().unwrap().handle, "h_24");
    }
}
