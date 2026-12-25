//! What is stored: the bot session, the polling position and the context tokens that answers need.

use crate::{Error, Result, app::SharedApp, util};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS wechat_bindings (
    block TEXT PRIMARY KEY, sealed BLOB NOT NULL, position TEXT NOT NULL DEFAULT '', ended INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS wechat_contexts (
    id INTEGER PRIMARY KEY, block TEXT NOT NULL, message TEXT NOT NULL, sealed BLOB NOT NULL,
    hinted INTEGER NOT NULL DEFAULT 0, at REAL NOT NULL, UNIQUE (block, message)
);
";

const CONTEXT_TTL_S: f64 = 86_400.0;
const MAX_CONTEXTS: i64 = 512;

/// A signed-in bot. Has no `Debug`, because it holds the token.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub token: String,
    pub bot_id: String,
    /// The account that confirmed the QR code.
    pub owner_id: String,
    pub base_url: String,
}

/// The stored binding, if any.
#[derive(Clone)]
pub enum Account {
    None,
    /// Stored, but not readable with this instance's key.
    Unreadable,
    Bound {
        binding: Binding,
        /// WeChat ended the session.
        ended: bool,
    },
}

fn seal_context(block: &str) -> String {
    format!("wechat:binding:{block}")
}

pub fn load(app: &SharedApp, block: &str) -> Result<Account> {
    let sql = "SELECT sealed, ended FROM wechat_bindings WHERE block=?1";
    let row = app.store.with(|c| {
        Ok(c.query_row(sql, [block], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, bool>(1)?))).optional()?)
    })?;
    let Some((sealed, ended)) = row else { return Ok(Account::None) };
    let plain = app.sealer.open(&seal_context(block), &sealed).ok();
    Ok(match plain.and_then(|raw| serde_json::from_slice(&raw).ok()) {
        Some(binding) => Account::Bound { binding, ended },
        None => Account::Unreadable,
    })
}

/// Stores a new session. Context tokens of another bot go.
pub fn save(app: &SharedApp, block: &str, binding: &Binding) -> Result<()> {
    let raw = serde_json::to_vec(binding).map_err(|e| Error::internal(format!("wechat binding: {e}")))?;
    let sealed = app.sealer.seal(&seal_context(block), &raw);
    app.store.tx(|tx| {
        tx.execute("INSERT OR REPLACE INTO wechat_bindings (block, sealed) VALUES (?1,?2)", params![block, sealed])?;
        let of_bot = "DELETE FROM wechat_contexts WHERE block=?1 AND substr(message, 1, length(?2))<>?2";
        tx.execute(of_bot, [block, &format!("{}/", binding.bot_id)])?;
        Ok(())
    })
}

pub fn set_ended(app: &SharedApp, block: &str) -> Result<()> {
    let sql = "UPDATE wechat_bindings SET ended=1 WHERE block=?1";
    app.store.with(|c| Ok(c.execute(sql, [block])?)).map(drop)
}

/// `get_updates_buf` of the last answer.
pub fn position(app: &SharedApp, block: &str) -> Result<String> {
    let sql = "SELECT position FROM wechat_bindings WHERE block=?1";
    app.store.with(|c| Ok(c.query_row(sql, [block], |r| r.get(0)).optional()?.unwrap_or_default()))
}

pub fn set_position(app: &SharedApp, block: &str, position: &str) -> Result<()> {
    let sql = "UPDATE wechat_bindings SET position=?2 WHERE block=?1";
    app.store.with(|c| Ok(c.execute(sql, [block, position])?)).map(drop)
}

fn message_context(block: &str, message: &str) -> String {
    format!("wechat:context:{block}:{message}")
}

/// Keeps the token that an answer to `message` needs. A message that comes again keeps its row.
pub fn note_context(app: &SharedApp, block: &str, message: &str, token: &str) -> Result<()> {
    let sealed = app.sealer.seal(&message_context(block, message), token.as_bytes());
    app.store.tx(|tx| {
        tx.execute("DELETE FROM wechat_contexts WHERE at<=?1", [util::now() - CONTEXT_TTL_S])?;
        tx.execute(
            "INSERT OR IGNORE INTO wechat_contexts (block, message, sealed, at) VALUES (?1,?2,?3,?4)",
            params![block, message, sealed, util::now()],
        )?;
        let newest = "DELETE FROM wechat_contexts WHERE block=?1 AND id NOT IN
                      (SELECT id FROM wechat_contexts WHERE block=?1 ORDER BY id DESC LIMIT ?2)";
        tx.execute(newest, params![block, MAX_CONTEXTS])?;
        Ok(())
    })
}

pub fn context(app: &SharedApp, block: &str, message: &str) -> Result<Option<String>> {
    let sql = "SELECT sealed FROM wechat_contexts WHERE block=?1 AND message=?2 AND at>?3";
    let since = util::now() - CONTEXT_TTL_S;
    let sealed: Option<Vec<u8>> =
        app.store.with(|c| Ok(c.query_row(sql, params![block, message, since], |r| r.get(0)).optional()?))?;
    let plain = sealed.and_then(|raw| app.sealer.open(&message_context(block, message), &raw).ok());
    Ok(plain.and_then(|raw| String::from_utf8(raw).ok()))
}

/// True the first time it is asked for a message whose context is stored.
pub fn claim_hint(app: &SharedApp, block: &str, message: &str) -> Result<bool> {
    let sql = "UPDATE wechat_contexts SET hinted=1 WHERE block=?1 AND message=?2 AND hinted=0";
    app.store.with(|c| Ok(c.execute(sql, [block, message])? > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    fn binding(bot: &str) -> Binding {
        Binding {
            token: "bot-token-1".into(),
            bot_id: bot.into(),
            owner_id: "me".into(),
            base_url: "https://ilinkai.weixin.qq.com".into(),
        }
    }

    #[test]
    fn secrets_are_sealed_and_a_foreign_seal_is_unreadable() {
        let app = App::for_tests(test_config(json!({})));
        assert!(matches!(load(&app, "wechat").unwrap(), Account::None));
        save(&app, "wechat", &binding("bot")).unwrap();
        set_position(&app, "wechat", "buf").unwrap();
        set_ended(&app, "wechat").unwrap();
        assert!(
            matches!(load(&app, "wechat").unwrap(), Account::Bound { ended: true, binding: b } if b == binding("bot"))
        );
        let sealed: Vec<u8> =
            app.store.with(|c| Ok(c.query_row("SELECT sealed FROM wechat_bindings", [], |r| r.get(0))?)).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("bot-token-1"));

        save(&app, "wechat", &binding("bot")).unwrap();
        assert_eq!(position(&app, "wechat").unwrap(), "");
        app.store.with(|c| Ok(c.execute("UPDATE wechat_bindings SET sealed=x'00'", [])?)).unwrap();
        assert!(matches!(load(&app, "wechat").unwrap(), Account::Unreadable));
    }

    #[test]
    fn contexts_expire_and_are_limited() {
        let app = App::for_tests(test_config(json!({})));
        for n in 0..514 {
            note_context(&app, "wechat", &format!("bot/{n}"), &format!("ctx-{n}")).unwrap();
        }
        let get = |message: &str| context(&app, "wechat", message).unwrap();
        assert_eq!((get("bot/1"), get("bot/2").as_deref()), (None, Some("ctx-2")));
        let age = "UPDATE wechat_contexts SET at=at-86401 WHERE message='bot/3'";
        app.store.with(|c| Ok(c.execute(age, [])?)).unwrap();
        assert_eq!(get("bot/3"), None);

        assert!(claim_hint(&app, "wechat", "bot/4").unwrap());
        assert!(!claim_hint(&app, "wechat", "bot/4").unwrap());
        save(&app, "wechat", &binding("bot")).unwrap();
        assert!(get("bot/5").is_some());
        save(&app, "wechat", &binding("bot2")).unwrap();
        assert_eq!(get("bot/5"), None);
    }
}
