//! SQLite access. Every module owns its tables and contributes a schema fragment to [`SCHEMAS`].

use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::{path::Path, sync::Mutex, time::Duration};

/// Idempotent `CREATE ... IF NOT EXISTS` fragments, applied in order at startup.
pub const SCHEMAS: &[&str] = &[
    SCHEMA,
    crate::core::access::SCHEMA,
    crate::core::agents::SCHEMA,
    crate::core::audit::SCHEMA,
    crate::core::chat::SCHEMA,
    crate::core::claims::SCHEMA,
    crate::core::connect::SCHEMA,
    crate::core::conversations::SCHEMA,
    crate::core::delivery::SCHEMA,
    crate::core::files::SCHEMA,
    crate::core::guide::SCHEMA,
    crate::core::inbox::SCHEMA,
    crate::core::memory::SCHEMA,
    crate::core::messaging::SCHEMA,
    crate::core::modes::SCHEMA,
    crate::core::notices::SCHEMA,
    crate::core::pairing::SCHEMA,
    crate::core::projects::SCHEMA,
    crate::core::routes::SCHEMA,
    crate::core::status::SCHEMA,
    crate::core::targets::SCHEMA,
    crate::core::visibility::SCHEMA,
    crate::core::wakes::SCHEMA,
    crate::blocks::capy::SCHEMA,
    crate::blocks::claude_routine::SCHEMA,
    crate::blocks::cloud::SCHEMA,
    crate::blocks::discord::SCHEMA,
    crate::blocks::dots::SCHEMA,
    crate::blocks::github::SCHEMA,
    crate::blocks::grok_routine::SCHEMA,
    crate::blocks::imessage::SCHEMA,
    crate::blocks::lark::SCHEMA,
    crate::blocks::local::SCHEMA,
    crate::blocks::matrix::SCHEMA,
    crate::blocks::mcp_block::SCHEMA,
    crate::blocks::slack::SCHEMA,
    crate::blocks::telegram::SCHEMA,
    crate::blocks::webhook::SCHEMA,
    crate::blocks::wechat::SCHEMA,
    crate::http::guard::SCHEMA,
    crate::http::login::SCHEMA,
    crate::http::oauth::SCHEMA,
    crate::mcp::events::SCHEMA,
    crate::mcp::tasks::SCHEMA,
    crate::companion_server::SCHEMA,
];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv (
    ns TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, updated_at REAL NOT NULL,
    PRIMARY KEY (ns, key)
) WITHOUT ROWID;
";

pub(crate) fn kv_read(c: &Connection, ns: &str, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM kv WHERE ns=?1 AND key=?2", [ns, key], |r| r.get(0)).optional()?)
}

fn kv_write(c: &Connection, ns: &str, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO kv VALUES (?1,?2,?3,?4)
         ON CONFLICT(ns,key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        params![ns, key, value, crate::util::now()],
    )?;
    Ok(())
}

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Connects without a look at the tables. [`Store::migrate`] makes a store of the connection.
    pub fn connect(path: &Path) -> Result<Connection> {
        Self::prepare(Connection::open(path)?)
    }

    pub fn memory() -> Result<Self> {
        Self::migrate(Self::prepare(Connection::open_in_memory()?)?)
    }

    fn prepare(conn: Connection) -> Result<Connection> {
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    /// Adds the tables that are missing.
    pub fn migrate(conn: Connection) -> Result<Self> {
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

    /// Tables with a column of this name. By convention `agent` and `project` hold a name that can change, whichever
    /// module owns the table.
    pub fn tables_with(c: &Connection, column: &str) -> Result<Vec<String>> {
        let mut q = c.prepare(
            "SELECT t.name FROM sqlite_schema t JOIN pragma_table_info(t.name) c ON c.name=?1
             WHERE t.type='table' AND t.sql NOT LIKE 'CREATE VIRTUAL%'",
        )?;
        Ok(q.query_map([column], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn kv_get(&self, ns: &str, key: &str) -> Result<Option<String>> {
        self.with(|c| kv_read(c, ns, key))
    }

    pub fn kv_set(&self, ns: &str, key: &str, value: &str) -> Result<()> {
        self.with(|c| kv_write(c, ns, key, value))
    }

    /// Replaces a value by what `change` makes of it, with no other write in between. Returns whether it is different.
    pub fn kv_update(&self, ns: &str, key: &str, change: impl FnOnce(Option<&str>) -> Result<String>) -> Result<bool> {
        self.tx(|c| {
            let before = kv_read(c, ns, key)?;
            let after = change(before.as_deref())?;
            let changed = before.as_ref() != Some(&after);
            if changed {
                kv_write(c, ns, key, &after)?;
            }
            Ok(changed)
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
