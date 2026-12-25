//! Notices for the owner: one open notice per key, closed when the cause goes away.

use super::{
    audit::{self, Entry},
    messaging,
};
use crate::{Result, app::SharedApp, bus::Event, types::*, util};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notices (
    key TEXT PRIMARY KEY, text TEXT NOT NULL, data TEXT NOT NULL, at REAL NOT NULL, open INTEGER NOT NULL,
    told_at REAL NOT NULL
) WITHOUT ROWID;
";

/// Key prefix of notices about event subscriptions, and the origin of their messages, which raise no event.
pub const EVENTS: &str = "events:";
pub const EVENTS_ORIGIN: &str = "event_notice";

/// The owner gets at most one message per key in this time.
const REPEAT_S: f64 = 3600.0;
/// A notice nobody raised again for this long is over.
const EXPIRES_S: f64 = 86_400.0;

/// Opens or refreshes a notice. `text` must hold no message content or secret.
/// The first time, and at most every 3600 s after, it also goes to the owner as a message, unless `data.notify` is
/// false.
pub fn raise(app: &SharedApp, key: &str, text: &str, data: Value) {
    match upsert(app, key, text, &data, util::now()) {
        Ok(change) => {
            if change.opened {
                note(app, "owner_notice", key, text);
            }
            if change.tell && data["notify"] != false {
                tell(app, key, text);
            }
        }
        Err(e) => tracing::error!(key, "notice not saved: {e}"),
    }
}

pub fn clear(app: &SharedApp, key: &str) {
    let closed = app.store.with(|c| Ok(c.execute("UPDATE notices SET open=0 WHERE key=?1 AND open=1", [key])? > 0));
    match closed {
        Ok(true) => note(app, "owner_notice_closed", key, ""),
        Ok(false) => {}
        Err(e) => tracing::error!(key, "notice not closed: {e}"),
    }
}

/// Open notices, newest first: `{key, text, data, at}`.
pub fn open(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT key,text,data,at FROM notices WHERE open=1 AND at>?1 ORDER BY at DESC, key")?;
        let rows = q.query_map([util::now() - EXPIRES_S], |r| {
            let data: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
            Ok(json!({
                "key": r.get::<_, String>(0)?, "text": r.get::<_, String>(1)?, "data": data, "at": util::iso(r.get(3)?),
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

struct Change {
    opened: bool,
    tell: bool,
}

fn upsert(app: &SharedApp, key: &str, text: &str, data: &Value, now: f64) -> Result<Change> {
    app.store.tx(|c| {
        c.execute("DELETE FROM notices WHERE at<=?1", [now - EXPIRES_S])?;
        let before: Option<(bool, f64)> = c
            .query_row("SELECT open,told_at FROM notices WHERE key=?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let opened = !before.is_some_and(|(open, _)| open);
        let told_at = before.map(|(_, told)| told).filter(|told| now - told < REPEAT_S);
        c.execute(
            "INSERT OR REPLACE INTO notices (key,text,data,at,open,told_at) VALUES (?1,?2,?3,?4,1,?5)",
            params![key, text, data.to_string(), now, told_at.unwrap_or(now)],
        )?;
        Ok(Change { opened, tell: told_at.is_none() })
    })
}

fn note(app: &SharedApp, action: &str, key: &str, text: &str) {
    let mut entry = Entry::by(&sender("notice"), "owner", action).target(key);
    entry.excerpt = text.into();
    audit::record(app, entry);
    app.bus.emit(Event::Changed { topic: "notices" });
}

/// The server as author. Names in a notice can come from outside, so agents get its text framed.
fn sender(origin: &str) -> Caller {
    Caller { agent: "crabwire".into(), label: "crabwire".into(), trust: Trust::Agent, ..Caller::system(origin) }
}

fn tell(app: &SharedApp, key: &str, text: &str) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let who = sender(if key.starts_with(EVENTS) { EVENTS_ORIGIN } else { "notice" });
    let (app, args) = (app.clone(), json!({"to": "agent:owner", "task": text, "title": "crabwire notice"}));
    runtime.spawn(async move {
        if let Err(e) = messaging::send(&app, &who, args).await {
            tracing::debug!("notice not delivered as a message: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    fn texts(app: &SharedApp) -> Vec<String> {
        open(app).unwrap().iter().map(|n| n["text"].as_str().unwrap().to_string()).collect()
    }

    #[tokio::test]
    async fn one_open_notice_per_key() {
        let app = App::for_tests(test_config(json!({})));
        raise(&app, "sink:a", "first", json!({"n": 1}));
        raise(&app, "sink:b", "other", Value::Null);
        raise(&app, "sink:a", "second", json!({"n": 2}));
        assert_eq!(texts(&app), ["second", "other"]);
        assert_eq!(open(&app).unwrap()[0]["data"], json!({"n": 2}));
        clear(&app, "sink:a");
        clear(&app, "sink:a");
        clear(&app, "unknown");
        assert_eq!(texts(&app), ["other"]);
        let rows = audit::list(&app, &audit::Filter { oldest_first: true, ..Default::default() }).unwrap();
        let actions: Vec<_> =
            rows.iter().map(|r| (r["action"].as_str().unwrap(), r["target"].as_str().unwrap())).collect();
        assert_eq!(
            actions,
            [("owner_notice", "sink:a"), ("owner_notice", "sink:b"), ("owner_notice_closed", "sink:a")]
        );
    }

    #[tokio::test]
    async fn a_quiet_notice_sends_no_message() {
        let app = App::for_tests(test_config(json!({})));
        let waiting = || crate::core::messaging::totals(&app).unwrap().owner_pending;
        raise(&app, "quiet", "text", json!({"notify": false}));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!((texts(&app).len(), waiting()), (1, 0));
        raise(&app, "loud", "text", Value::Null);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(waiting(), 1);
    }

    #[test]
    fn messages_are_spaced_and_old_notices_expire() {
        let app = App::for_tests(test_config(json!({})));
        let raise = |now: f64| upsert(&app, "k", "t", &Value::Null, now).unwrap();
        let start = util::now() - 100_000.0;
        let first = raise(start);
        assert!(first.opened && first.tell);
        clear(&app, "k");
        let again = raise(start + 1800.0);
        assert!(again.opened && !again.tell, "reopened without a second message");
        assert!(raise(start + 3600.0).tell);
        assert!(open(&app).unwrap().is_empty(), "not raised for a day");
    }
}
