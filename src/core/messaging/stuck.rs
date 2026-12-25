//! Messages nobody picked up: the recipient hears first, the owner after another window.

use super::super::{agents, conversations, conversations::MAILBOX, inbox, inbox::items, notices, wakes};
use crate::{Result, app::SharedApp, util::now};
use rusqlite::params;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const WINDOW_S: f64 = 900.0;

pub(super) const REASONS: [&str; 6] =
    ["no_pickup", "wake_pending", "wake_failed", "wake_ambiguous", "wake_out_of_scope", "inbox_listener_failed"];

fn window(app: &SharedApp) -> Option<f64> {
    match app.cfg.root.get("stuck_handle_s") {
        None => Some(WINDOW_S),
        Some(v) => v.as_f64().filter(|n| *n > 0.0),
    }
}

fn reason(app: &SharedApp, handle: &str) -> Result<&'static str> {
    let record = wakes::record_for(app, handle)?;
    Ok(match record.as_ref().and_then(|r| r["status"].as_str()) {
        Some("pending" | "queued") => "wake_pending",
        Some("failed") => "wake_failed",
        Some("ambiguous") => "wake_ambiguous",
        Some("skipped") => "wake_out_of_scope",
        _ => "no_pickup",
    })
}

fn key(handle: &str) -> String {
    format!("stuck:{handle}")
}

/// One pass over all unread messages.
pub(super) async fn check(app: &SharedApp) -> Result<()> {
    let Some(window) = window(app) else { return Ok(()) };
    let stuck = items::not_picked_up(app, now() - window)?;
    let gone: Vec<String> = app.store.tx(|tx| {
        for i in &stuck {
            tx.execute(
                "INSERT OR IGNORE INTO stuck_messages (cursor, handle, agent, project, since, reason)
                 VALUES (?1,?2,?3,?4,?5,'no_pickup')",
                params![i.cursor, i.handle, i.owner, i.project, i.at],
            )?;
        }
        let cursors = json!(stuck.iter().map(|i| i.cursor).collect::<Vec<_>>()).to_string();
        let mut q = tx.prepare(
            "DELETE FROM stuck_messages WHERE cursor NOT IN (SELECT value FROM json_each(?1)) RETURNING handle",
        )?;
        Ok(q.query_map([cursors], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })?;
    gone.iter().for_each(|h| notices::clear(app, &key(h)));

    let mut first: BTreeMap<&str, Vec<&items::Item>> = BTreeMap::new();
    for i in &stuck {
        let why = reason(app, &i.handle)?;
        let (agent_told, owner_told): (Option<f64>, Option<f64>) = app.store.with(|c| {
            c.execute("UPDATE stuck_messages SET reason=?2 WHERE cursor=?1", params![i.cursor, why])?;
            let sql = "SELECT agent_told_at, owner_told_at FROM stuck_messages WHERE cursor=?1";
            Ok(c.query_row(sql, [i.cursor], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })?;
        match (agent_told, owner_told) {
            (None, _) => first.entry(&i.owner).or_default().push(i),
            (Some(told), None) if told <= now() - window => {
                let text = format!("{} has not read a message ({}, {why}).", agents::label(app, &i.owner), i.handle);
                notices::raise(app, &key(&i.handle), &text, describe(i, why));
                mark(app, "owner_told_at", i.cursor)?;
            }
            _ => {}
        }
    }
    for (agent, waiting) in first {
        tell(app, agent, &waiting)?;
        for i in waiting {
            mark(app, "agent_told_at", i.cursor)?;
        }
    }
    Ok(())
}

fn mark(app: &SharedApp, column: &str, cursor: i64) -> Result<()> {
    let sql = format!("UPDATE stuck_messages SET {column}=?2 WHERE cursor=?1");
    app.store.with(|c| Ok(c.execute(&sql, params![cursor, now()])?))?;
    Ok(())
}

fn describe(i: &items::Item, reason: &str) -> Value {
    json!({
        "handle": i.handle, "agent": i.owner, "project": i.project, "age": (now() - i.at) as i64, "reason": reason,
    })
}

/// A system item in the recipient's mailbox. It is no conversation message, so it cannot get stuck itself.
fn tell(app: &SharedApp, agent: &str, waiting: &[&items::Item]) -> Result<()> {
    let handles: Vec<&str> = waiting.iter().map(|i| i.handle.as_str()).collect();
    let project = waiting[0].project.clone().filter(|p| waiting.iter().all(|i| i.project.as_ref() == Some(p)));
    let (noun, one) = if handles.len() == 1 { ("message", "It waits") } else { ("messages", "They wait") };
    let body = json!({
        "subject": format!("crabwire: {} unread {noun}", handles.len()),
        "text": format!("{one} in your inbox. Read with inbox and answer with reply: {}", handles.join(", ")),
        "from": {"kind": "system", "label": "crabwire", "trust": "system"},
        "trust": "system", "handles": handles,
    });
    let item = inbox::NewItem {
        owner: agent.to_string(),
        handle: conversations::new_handle(),
        destination: MAILBOX.into(),
        kind: "message".into(),
        project,
        body: body.as_object().cloned().unwrap_or_else(Map::new),
    };
    inbox::push(app, item)?;
    Ok(())
}

/// Messages that are stuck now: `{handle, agent, project, age, reason}`.
pub fn stuck_handles(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q =
            c.prepare_cached("SELECT handle, agent, project, since, reason FROM stuck_messages ORDER BY since")?;
        let rows = q.query_map([], |r| {
            Ok(json!({
                "handle": r.get::<_, String>(0)?, "agent": r.get::<_, String>(1)?,
                "project": r.get::<_, Option<String>>(2)?, "age": (now() - r.get::<_, f64>(3)?) as i64,
                "reason": r.get::<_, String>(4)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}
