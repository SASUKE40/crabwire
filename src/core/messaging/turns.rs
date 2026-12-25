//! Turn cap: automatic turns per root conversation before a pause (docs/spec/10-core.md 5.5).

use super::super::{audit, conversations, notices};
use crate::{Error, Result, app::SharedApp, bus::Event, types::Caller, util};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

/// Configured cap; `None` when switched off with 0 or null.
pub fn turn_cap(app: &SharedApp) -> Option<u64> {
    match app.cfg.root.get("turn_cap") {
        None => Some(200),
        Some(v) => v.as_u64().filter(|n| *n > 0),
    }
}

/// Counts one turn of a root conversation (or a chat thread key). The turn that passes the cap pauses the root;
/// that one and all later ones fail until the owner resumes it.
pub fn count_turn(app: &SharedApp, root: &str) -> Result<()> {
    let Some(cap) = turn_cap(app) else { return Ok(()) };
    let (paused, newly) = app.store.tx(|tx| {
        let (turns, paused_at): (u64, Option<f64>) = tx
            .query_row("SELECT turns, paused_at FROM turn_counts WHERE root=?1", [root], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_default();
        if paused_at.is_some() {
            return Ok((true, false));
        }
        let over = turns >= cap;
        tx.execute(
            "INSERT INTO turn_counts (root, turns, paused_at) VALUES (?1,?2,?3)
             ON CONFLICT(root) DO UPDATE SET turns=excluded.turns, paused_at=excluded.paused_at",
            params![root, turns + 1, over.then(util::now)],
        )?;
        Ok((over, over))
    })?;
    if newly {
        audit::record(
            app,
            audit::Entry { source: "crabwire".into(), ref_: root.into(), ..entry("core", "turn_cap", root) }
                .outcome("refused", format!("paused after {cap} turns")),
        );
        let text = format!("{root} was paused after {cap} turns. Resume it in the console's inbox.");
        notices::raise(app, &notice_key(root), &text, json!({"root": root, "turns": cap + 1}));
        app.bus.emit(Event::Changed { topic: "pauses" });
    }
    if paused {
        let text = format!("{root} is paused: it reached the turn cap. Only the owner can resume it, in the console.");
        return Err(Error::new(409, "paused", text));
    }
    Ok(())
}

fn entry(origin: &str, action: &str, root: &str) -> audit::Entry {
    let conversation = conversations::valid_handle(root).then(|| root.to_string());
    audit::Entry {
        origin: origin.into(),
        destination: conversations::MAILBOX.into(),
        action: action.into(),
        conversation,
        ..Default::default()
    }
}

fn notice_key(root: &str) -> String {
    format!("turn_cap:{root}")
}

/// Paused roots, latest first: `{root, turns, paused_at, conversation}`.
pub fn pauses(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare_cached(
            "SELECT t.root, t.turns, t.paused_at, c.handle FROM turn_counts t
             LEFT JOIN conversations c ON c.handle=t.root AND c.archived=0
             WHERE t.paused_at IS NOT NULL ORDER BY t.paused_at DESC",
        )?;
        let rows = q.query_map([], |r| {
            Ok(json!({
                "root": r.get::<_, String>(0)?, "turns": r.get::<_, u64>(1)?, "paused_at": util::iso(r.get(2)?),
                "conversation": r.get::<_, Option<String>>(3)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Sets a paused root's count back to 0. False when it is not paused.
pub fn resume(app: &SharedApp, who: &Caller, root: &str) -> Result<bool> {
    let n = app.store.with(|c| {
        Ok(c.execute("UPDATE turn_counts SET turns=0, paused_at=NULL WHERE root=?1 AND paused_at IS NOT NULL", [root])?)
    })?;
    if n > 0 {
        notices::clear(app, &notice_key(root));
        let e = entry(&who.origin, "conversation_resume", root);
        audit::record(
            app,
            audit::Entry { source: who.agent.clone(), client: who.client_id.clone(), ref_: root.into(), ..e },
        );
        app.bus.emit(Event::Changed { topic: "pauses" });
    }
    Ok(n > 0)
}
