//! SQLite access. Every module owns its tables and contributes a schema fragment to [`SCHEMAS`].

use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::{path::Path, sync::Mutex, time::Duration};

/// Idempotent `CREATE ... IF NOT EXISTS` fragments, applied in order at startup.
pub const SCHEMAS: &[&str] = &[SCHEMA];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv (
    ns TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, updated_at REAL NOT NULL,
    PRIMARY KEY (ns, key)
) WITHOUT ROWID;
";

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        for schema in SCHEMAS {
            conn.execute_batch(schema)?;
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    /// Runs one read or a single statement. Never hold the guard across an await.
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.conn.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Runs `f` in an immediate transaction. An error rolls everything back.
    pub fn tx<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn kv_get(&self, ns: &str, key: &str) -> Result<Option<String>> {
        self.with(|c| {
            Ok(c.query_row("SELECT value FROM kv WHERE ns=?1 AND key=?2", [ns, key], |r| r.get(0)).optional()?)
        })
    }

    pub fn kv_set(&self, ns: &str, key: &str, value: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO kv VALUES (?1,?2,?3,?4)
                 ON CONFLICT(ns,key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                params![ns, key, value, crate::util::now()],
            )?;
            Ok(())
        })
    }

    pub fn kv_delete(&self, ns: &str, key: &str) -> Result<bool> {
        self.with(|c| Ok(c.execute("DELETE FROM kv WHERE ns=?1 AND key=?2", [ns, key])? > 0))
    }

    pub fn kv_list(&self, ns: &str) -> Result<Vec<(String, String)>> {
        self.with(|c| {
            let mut q = c.prepare("SELECT key, value FROM kv WHERE ns=?1 ORDER BY key")?;
            let rows = q.query_map([ns], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
