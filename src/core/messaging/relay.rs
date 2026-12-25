//! Posting answers back to the chat, webhook or repository where the work started. Each answer is tried once, in
//! order, also across restarts.

use super::{super::audit, super::conversations, presence::lock};
use crate::{
    Result,
    app::SharedApp,
    blocks::Reply,
    core::{conversations::Conversation, files::FileRef},
    types::Caller,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

/// Queues an answer for the conversation's origin, when it has one, and starts posting.
pub(super) fn queue(
    app: &SharedApp,
    c: &Conversation,
    text: &str,
    final_: bool,
    files: &[FileRef],
    from: &Value,
) -> Result<()> {
    if c.origin_block().is_none() || (text.trim().is_empty() && files.is_empty()) {
        return Ok(());
    }
    let reply = json!({"text": text, "final": final_, "files": super::super::files::summary(files), "from": from});
    app.store.with(|db| {
        let sql = "INSERT INTO relays (conversation, reply) VALUES (?1,?2)";
        Ok(db.execute(sql, params![c.handle, reply.to_string()])?)
    })?;
    start(app, &c.handle);
    Ok(())
}

/// Continues with answers that were queued but not tried before the process ended.
pub(super) fn resume(app: &SharedApp) {
    let open = app.store.with(|c| {
        c.execute("DELETE FROM relays WHERE claimed=1", [])?;
        let mut q = c.prepare("SELECT DISTINCT conversation FROM relays")?;
        Ok(q.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
    });
    match open {
        Ok(handles) => handles.iter().for_each(|h| start(app, h)),
        Err(e) => tracing::warn!("queued answers not resumed: {e}"),
    }
}

/// One task for each conversation, so its answers stay in order.
fn start(app: &SharedApp, handle: &str) {
    if !lock(&app.messaging.relaying).insert(handle.to_string()) {
        return;
    }
    let (app, handle) = (app.clone(), handle.to_string());
    tokio::spawn(async move {
        while let Some((seq, reply)) = next(&app, &handle) {
            post(&app, &handle, reply).await;
            let done = app.store.with(|c| Ok(c.execute("DELETE FROM relays WHERE seq=?1", [seq])?));
            if let Err(e) = done {
                tracing::warn!(handle, "relayed answer not removed: {e}");
            }
        }
    });
}

/// Claims the next answer. Leaves the running set under its lock when there is none, so that a queued answer always
/// has a task.
fn next(app: &SharedApp, handle: &str) -> Option<(i64, Value)> {
    let mut running = lock(&app.messaging.relaying);
    let claimed = app.store.tx(|tx| {
        let sql = "SELECT seq, reply FROM relays WHERE conversation=?1 AND claimed=0 ORDER BY seq LIMIT 1";
        let row: Option<(i64, String)> = tx.query_row(sql, [handle], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((seq, _)) = &row {
            tx.execute("UPDATE relays SET claimed=1 WHERE seq=?1", [seq])?;
        }
        Ok(row)
    });
    match claimed {
        Ok(Some((seq, reply))) => return Some((seq, serde_json::from_str(&reply).unwrap_or_default())),
        Ok(None) => {}
        Err(e) => tracing::warn!(handle, "queued answer not read: {e}"),
    }
    running.remove(handle);
    None
}

async fn post(app: &SharedApp, handle: &str, reply: Value) {
    let Ok(Some(c)) = conversations::get(app, handle) else { return };
    let Some(block) = c.origin_block() else { return };
    let out = Reply {
        text: reply["text"].as_str().unwrap_or_default().to_string(),
        final_: reply["final"] == true,
        delivery: None,
        files: reply["files"].as_array().into_iter().flatten().map(file).collect(),
    };
    let result = match app.block(block) {
        Ok(b) => b.relay(app, &c.origin, out, &reply["from"]).await,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        tracing::warn!(handle, block, code = e.code, "answer not posted to its origin");
        let who =
            Caller { agent: reply["from"]["agent"].as_str().unwrap_or("crabwire").into(), ..Caller::system("core") };
        let entry = audit::Entry::by(&who, block, "reply_relay").outcome("error", e.code).conversation(handle);
        audit::record(app, entry);
    }
}

fn file(v: &Value) -> FileRef {
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    FileRef {
        id: text("id"),
        name: text("name"),
        path: text("path"),
        size: v["size"].as_u64().unwrap_or(0),
        sha256: text("sha256"),
        media_type: v["media_type"].as_str().map(str::to_string),
    }
}
