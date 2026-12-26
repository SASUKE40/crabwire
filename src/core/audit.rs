//! Audit log. Never holds secrets or message bodies beyond a short excerpt.

use crate::{Result, app::SharedApp, types::*, util};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT, at REAL NOT NULL, day TEXT NOT NULL,
    origin TEXT NOT NULL, source TEXT NOT NULL, client TEXT NOT NULL, destination TEXT NOT NULL,
    action TEXT NOT NULL, target TEXT NOT NULL, ref TEXT NOT NULL, title TEXT NOT NULL, excerpt TEXT NOT NULL,
    outcome TEXT NOT NULL, detail TEXT NOT NULL, conversation TEXT
);
CREATE INDEX IF NOT EXISTS audit_at ON audit(at);
CREATE INDEX IF NOT EXISTS audit_action ON audit(action, id);
CREATE INDEX IF NOT EXISTS audit_day ON audit(day, destination, action);
CREATE INDEX IF NOT EXISTS audit_conversation ON audit(conversation, id) WHERE conversation IS NOT NULL;
CREATE INDEX IF NOT EXISTS audit_refused ON audit(action, client, at) WHERE outcome = 'refused';
";

const COLUMNS: &str =
    "id,at,day,origin,source,client,destination,action,target,ref,title,excerpt,outcome,detail,conversation";
/// Identical refusals within this many seconds are one row.
const REPEAT_S: f64 = 600.0;
const RETENTION_DAYS: u64 = 365;
/// Old rows are deleted each time this many new ones were written.
const PRUNE_EVERY: i64 = 1000;
const DEFAULT_LIMIT: u32 = 50;

#[derive(Debug, Clone, Default)]
pub struct Entry {
    pub origin: String,
    pub source: String,
    pub client: String,
    pub destination: String,
    pub action: String,
    pub target: String,
    pub ref_: String,
    pub title: String,
    pub excerpt: String,
    /// `ok`, `refused`, `failed`, `dropped`, ... Empty means `ok`.
    pub outcome: String,
    pub detail: String,
    pub conversation: Option<String>,
}

impl Entry {
    /// Entry for something `who` did.
    pub fn by(who: &Caller, destination: &str, action: &str) -> Self {
        Self {
            origin: who.origin.clone(),
            source: who.agent.clone(),
            client: who.client_id.clone(),
            destination: destination.into(),
            action: action.into(),
            ..Default::default()
        }
    }
    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = target.into();
        self
    }
    pub fn outcome(mut self, outcome: &str, detail: impl Into<String>) -> Self {
        self.outcome = outcome.into();
        self.detail = detail.into();
        self
    }
    pub fn conversation(mut self, handle: impl Into<String>) -> Self {
        self.conversation = Some(handle.into());
        self
    }

    fn trimmed(mut self) -> Self {
        for (field, max) in [
            (&mut self.client, 200),
            (&mut self.excerpt, 300),
            (&mut self.title, 300),
            (&mut self.target, 1000),
            (&mut self.detail, 1000),
            (&mut self.ref_, 4000),
        ] {
            *field = util::clip(field, max);
        }
        if self.outcome.is_empty() {
            self.outcome = "ok".into();
        }
        self
    }
}

/// Writes a row. Identical refusals are written once per 600 s. Never fails the caller: errors go to the log.
pub fn record(app: &SharedApp, entry: Entry) {
    let action = entry.action.clone();
    if let Err(e) = write(app, entry.trimmed(), util::now()) {
        tracing::error!(action, "audit row not written: {e}");
    }
}

/// Returns whether a row was written.
fn write(app: &SharedApp, e: Entry, now: f64) -> Result<bool> {
    let day = app.cfg.day(now);
    let keep_from = now - app.cfg.u64("audit.retention_days", RETENTION_DAYS) as f64 * 86_400.0;
    app.store.tx(|c| {
        if e.outcome == "refused" && repeated(c, &e, now)? {
            return Ok(false);
        }
        c.execute(
            "INSERT INTO audit (at,day,origin,source,client,destination,action,target,ref,title,excerpt,outcome,detail,
             conversation) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                now,
                day,
                e.origin,
                e.source,
                e.client,
                e.destination,
                e.action,
                e.target,
                e.ref_,
                e.title,
                e.excerpt,
                e.outcome,
                e.detail,
                e.conversation
            ],
        )?;
        if c.last_insert_rowid() % PRUNE_EVERY == 0 {
            c.execute("DELETE FROM audit WHERE at < ?1", [keep_from])?;
        }
        Ok(true)
    })
}

fn repeated(c: &Connection, e: &Entry, now: f64) -> Result<bool> {
    let row = c.query_row(
        "SELECT 1 FROM audit WHERE outcome='refused' AND action=?1 AND client=?2 AND at>?3 AND at<=?4 AND origin=?5
         AND destination=?6 AND target=?7 AND detail=?8 LIMIT 1",
        params![e.action, e.client, now - REPEAT_S, now, e.origin, e.destination, e.target, e.detail],
        |_| Ok(()),
    );
    Ok(row.optional()?.is_some())
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub conversation: Option<String>,
    /// One action or a comma-separated list. `send` also finds `agent_send`.
    pub action: Option<String>,
    pub origin: Option<String>,
    pub source: Option<String>,
    pub destination: Option<String>,
    pub outcome: Option<String>,
    /// Case-insensitive part of any text column.
    pub text: Option<String>,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub before_id: Option<i64>,
    /// A further condition over the columns of `audit`, with its arguments.
    pub also: Option<(String, Vec<String>)>,
    pub oldest_first: bool,
    /// 0 means 50.
    pub limit: u32,
}

/// Rows as flat JSON objects with every column named in docs/spec/20-http-auth.md section 16, always in that order.
/// Only `conversation` can be null.
pub fn list(app: &SharedApp, filter: &Filter) -> Result<Vec<Value>> {
    let (condition, args) = filter.sql();
    let order = if filter.oldest_first { "ASC" } else { "DESC" };
    let limit = if filter.limit == 0 { DEFAULT_LIMIT } else { filter.limit };
    let sql = format!("SELECT {COLUMNS} FROM audit WHERE {condition} ORDER BY id {order} LIMIT {limit}");
    app.store.with(|c| {
        let mut q = c.prepare_cached(&sql)?;
        let rows = q.query_map(params_from_iter(args), row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

impl Filter {
    fn sql(&self) -> (String, Vec<Sql>) {
        let mut parts = vec!["1".to_string()];
        let mut args: Vec<Sql> = vec![];
        for (column, value) in [
            ("conversation", &self.conversation),
            ("origin", &self.origin),
            ("source", &self.source),
            ("destination", &self.destination),
            ("outcome", &self.outcome),
        ] {
            if let Some(value) = value {
                parts.push(format!("{column}=?"));
                args.push(value.clone().into());
            }
        }
        if let Some(actions) = &self.action {
            let mut names: Vec<&str> = actions.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
            if names.contains(&"send") {
                names.push("agent_send");
            }
            parts.push(format!("action IN ({})", vec!["?"; names.len()].join(",")));
            args.extend(names.into_iter().map(|n| n.to_string().into()));
        }
        for (test, bound) in [("at>=?", self.since), ("at<?", self.until)] {
            if let Some(bound) = bound {
                parts.push(test.into());
                args.push(bound.into());
            }
        }
        if let Some(id) = self.before_id {
            parts.push("id<?".into());
            args.push(id.into());
        }
        if let Some(text) = self.text.as_deref().filter(|t| !t.is_empty()) {
            // `instr` has no wildcards, so `%` and `_` stay ordinary characters.
            let columns = "source||' '||client||' '||destination||' '||action||' '||target||' '||ref||' '||title||' '
                ||excerpt||' '||detail||' '||coalesce(conversation,'')";
            parts.push(format!("instr(lower({columns}), lower(?)) > 0"));
            args.push(text.to_string().into());
        }
        if let Some((condition, values)) = &self.also {
            parts.push(format!("({condition})"));
            args.extend(values.iter().map(|v| v.clone().into()));
        }
        (parts.join(" AND "), args)
    }
}

fn row(r: &Row) -> rusqlite::Result<Value> {
    let text = |i: usize| r.get::<_, String>(i);
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "at": util::iso(r.get(1)?), "day": text(2)?, "origin": text(3)?,
        "source": text(4)?, "client": text(5)?, "destination": text(6)?, "action": text(7)?, "target": text(8)?,
        "ref": text(9)?, "title": text(10)?, "excerpt": text(11)?, "outcome": text(12)?, "detail": text(13)?,
        "conversation": r.get::<_, Option<String>>(14)?,
    }))
}

/// Successful rows today for `(destination, action set)`, for `daily_cap`.
pub fn count_today(app: &SharedApp, destination: &str, actions: &[&str]) -> Result<u64> {
    let marks = vec!["?"; actions.len()].join(",");
    let sql =
        format!("SELECT count(*) FROM audit WHERE day=? AND destination=? AND outcome='ok' AND action IN ({marks})");
    let today = app.cfg.day(util::now());
    let args = [today.as_str(), destination].into_iter().chain(actions.iter().copied());
    app.store.with(|c| Ok(c.query_row(&sql, params_from_iter(args), |r| r.get::<_, i64>(0))? as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    fn app(root: Value) -> SharedApp {
        App::for_tests(test_config(root))
    }

    fn entry(action: &str, target: &str) -> Entry {
        Entry::by(&Caller::system("console"), "github", action).target(target)
    }

    fn ids(app: &SharedApp, filter: Filter) -> Vec<i64> {
        list(app, &filter).unwrap().iter().map(|r| r["id"].as_i64().unwrap()).collect()
    }

    #[test]
    fn rows_are_flat_and_clipped() {
        let app = app(json!({}));
        let mut e = entry("send", "x").conversation("h_1");
        e.excerpt = "e".repeat(400);
        e.client = "c".repeat(400);
        record(&app, e);
        let rows = list(&app, &Filter::default()).unwrap();
        let row = rows[0].as_object().unwrap();
        assert_eq!(row.keys().map(String::as_str).collect::<Vec<_>>().join(","), COLUMNS);
        assert!(row.values().all(|v| !v.is_object() && !v.is_array()));
        assert_eq!((row["excerpt"].as_str().unwrap().chars().count(), row["outcome"].as_str()), (300, Some("ok")));
        assert_eq!(row["client"].as_str().unwrap().chars().count(), 200);
        assert_eq!(row["conversation"], "h_1");
    }

    #[test]
    fn identical_refusals_are_written_once_per_window() {
        let app = app(json!({}));
        let refused = |detail: &str| entry("tool_refused", "t").outcome("refused", detail).trimmed();
        assert!(write(&app, refused("a"), 1000.0).unwrap());
        assert!(!write(&app, refused("a"), 1599.0).unwrap());
        assert!(write(&app, refused("b"), 1599.0).unwrap(), "another detail is another refusal");
        assert!(write(&app, refused("a"), 1600.0).unwrap(), "the window counts from the row that was written");
        assert!(!write(&app, refused("a"), 2100.0).unwrap());
        let done = || entry("send", "t").trimmed();
        assert!(write(&app, done(), 1.0).unwrap() && write(&app, done(), 1.0).unwrap());
    }

    #[test]
    fn filters() {
        let app = app(json!({}));
        for (n, (action, target)) in
            [("send", "a_b"), ("agent_send", "a%b"), ("webhook", "axb"), ("route_set", "Zed")].into_iter().enumerate()
        {
            let mut e = entry(action, target).trimmed();
            e.origin = if n % 2 == 0 { "mcp" } else { "console" }.into();
            write(&app, e, 100.0 * (n + 1) as f64).unwrap();
        }
        let f = Filter::default;
        assert_eq!(ids(&app, f()), [4, 3, 2, 1]);
        assert_eq!(ids(&app, Filter { action: Some("send".into()), ..f() }), [2, 1]);
        assert_eq!(ids(&app, Filter { action: Some("webhook, route_set".into()), ..f() }), [4, 3]);
        assert_eq!(ids(&app, Filter { action: Some(" , ".into()), ..f() }), [0i64; 0]);
        assert_eq!(ids(&app, Filter { text: Some("%".into()), ..f() }), [2]);
        assert_eq!(ids(&app, Filter { text: Some("a_".into()), ..f() }), [1]);
        assert_eq!(ids(&app, Filter { text: Some("ZED".into()), ..f() }), [4]);
        assert_eq!(ids(&app, Filter { origin: Some("mcp".into()), ..f() }), [3, 1]);
        assert_eq!(ids(&app, Filter { since: Some(200.0), until: Some(400.0), ..f() }), [3, 2]);
        assert_eq!(ids(&app, Filter { before_id: Some(3), limit: 1, ..f() }), [2]);
        assert_eq!(ids(&app, Filter { oldest_first: true, limit: 2, ..f() }), [1, 2]);
        assert_eq!(ids(&app, Filter { source: Some("nobody".into()), ..f() }), [0i64; 0]);
    }

    #[test]
    fn days_follow_the_time_zone_and_caps_count_successes() {
        let app = app(json!({"timezone": "Pacific/Auckland"}));
        write(&app, entry("post", "").trimmed(), 1_798_110_000.0).unwrap(); // 2026-12-24T11:00Z
        assert_eq!(list(&app, &Filter::default()).unwrap()[0]["day"], "2026-12-25");
        assert_eq!(
            count_today(&app, "github", &["post"]).unwrap(),
            if app.cfg.day(util::now()) == "2026-12-25" { 1 } else { 0 }
        );
        let before = count_today(&app, "github", &["post", "reply"]).unwrap();
        record(&app, entry("post", ""));
        record(&app, entry("reply", ""));
        record(&app, entry("post", "").outcome("failed", "x"));
        assert_eq!(count_today(&app, "github", &["post", "reply"]).unwrap(), before + 2);
        assert_eq!(count_today(&app, "slack", &["post"]).unwrap(), 0);
    }

    #[test]
    fn old_rows_are_deleted() {
        let app = app(json!({"audit": {"retention_days": 1}}));
        write(&app, entry("old", "").trimmed(), 1.0).unwrap();
        app.store.with(|c| Ok(c.execute("UPDATE sqlite_sequence SET seq=999", [])?)).unwrap();
        write(&app, entry("new", "").trimmed(), util::now()).unwrap();
        assert_eq!(ids(&app, Filter::default()), [1000]);
    }
}
