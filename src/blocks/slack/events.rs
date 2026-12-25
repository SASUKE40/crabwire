//! The payload of an event, as sinks and `slack_events` show it, and the record of recent events.

use crate::{Result, app::SharedApp, util};
use rusqlite::params;
use serde_json::{Value, json};

/// Who may read a recorded event besides the owner.
pub enum Audience {
    /// Every agent with a grant for the workspace.
    Workspace,
    Agent(String),
    Owner,
}

/// Builds the payload from the members of an inbox item. Only what is named here leaves the server.
pub fn payload(item: &Value) -> Value {
    let from = &item["from"];
    let mut out = json!({
        "id": item["event_id"], "kind": item["slack_kind"], "workspace": from["workspace"], "team": from["team"],
        "channel": from["channel"], "channel_name": from["channel_name"], "user": from["user"],
        "user_name": from["user_name"], "is_bot": from["is_bot"], "addressed_to_us": item["addressed_to_us"],
        "ts": from["ts"], "thread_ts": from["thread_ts"], "text": item["text"], "truncated": item["truncated"],
        "files": item["files"], "permalink": from["permalink"], "target": item["target"],
        "target_kind": item["target_kind"], "trust": item["trust"],
        "sender": {"id": from["user"], "name": from["user_name"], "trust": item["trust"], "is_bot": from["is_bot"]},
        "subject": item["subject"],
    });
    for key in ["raw_text", "channel_mode", "context"] {
        if !item[key].is_null() {
            out[key] = item[key].clone();
        }
    }
    out
}

pub fn record(app: &SharedApp, block: &str, payload: &Value, audience: &Audience) -> Result<()> {
    let agent = match audience {
        Audience::Workspace => None,
        Audience::Agent(name) => Some(name.as_str()),
        Audience::Owner => Some(""),
    };
    let text = |key: &str| payload[key].as_str().unwrap_or_default();
    app.store.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO slack_events (block, workspace, id, kind, agent, payload, at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![block, text("workspace"), text("id"), text("kind"), agent, payload.to_string(), util::now()],
        )?;
        Ok(())
    })
}

/// Recorded events of some workspaces, newest first. `reader` is the agent that asks, `None` for the owner.
pub fn list(
    app: &SharedApp,
    block: &str,
    reader: Option<&str>,
    workspaces: &[String],
    kind: &str,
    since: f64,
    limit: usize,
) -> Result<Vec<Value>> {
    let workspaces = serde_json::to_string(workspaces)?;
    let rows: Vec<String> = app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT payload FROM slack_events WHERE block=?1 AND workspace IN (SELECT value FROM json_each(?2))
             AND (?3='' OR kind=?3) AND at>=?4 AND (?5 IS NULL OR agent IS NULL OR agent=?5)
             ORDER BY seq DESC LIMIT ?6",
        )?;
        let rows = q.query_map(params![block, workspaces, kind, since, reader, limit], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    rows.iter().map(|row| Ok(serde_json::from_str(row)?)).collect()
}

/// Deletes what is older than `event_retention_days`.
pub fn prune(app: &SharedApp, block: &str, keep_s: f64) -> Result<()> {
    let sql = "DELETE FROM slack_events WHERE block=?1 AND at<?2";
    app.store.with(|c| Ok(c.execute(sql, params![block, util::now() - keep_s])?)).map(drop)
}
