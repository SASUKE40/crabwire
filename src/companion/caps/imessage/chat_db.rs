//! The database of the Messages app, opened read-only for each look.

use super::normal_handle;
use crate::util;
use rusqlite::{Connection, ErrorCode, OpenFlags, Row};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const BATCH: usize = 256;
/// Seconds between the Unix epoch and 2001-01-01.
const EPOCH: i64 = 978_307_200;
/// How long a message may stay without a chat before it is given up.
const SETTLE_S: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReadError {
    /// Locked for now.
    Busy,
    Denied,
}

impl From<rusqlite::Error> for ReadError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::SchemaChanged) => Self::Busy,
            _ => Self::Denied,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Message {
    pub rowid: i64,
    pub guid: String,
    pub text: String,
    /// The sender of a received message.
    pub handle: String,
    pub service: String,
    pub date_unix: i64,
    pub from_me: bool,
    pub reaction: bool,
    /// The own address used in this conversation.
    pub account: String,
    pub chat_guid: String,
    pub chat: String,
    pub group: bool,
}

pub struct Batch {
    pub messages: Vec<Message>,
    /// The last row looked at.
    pub cursor: i64,
    pub more: bool,
    /// The next row is not complete yet.
    pub unfinished: bool,
    pub accounts: Vec<String>,
}

type FileStamp = Option<(u64, u64, Option<std::time::SystemTime>)>;

#[derive(Clone)]
pub struct Database(PathBuf);

impl Database {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// Changes whenever the database may have new rows.
    pub fn stamp(&self) -> [FileStamp; 2] {
        let mut log = self.0.clone().into_os_string();
        log.push("-wal");
        [stamp(&self.0), stamp(Path::new(&log))]
    }

    async fn read<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, ReadError> {
        let path = self.0.clone();
        let work = move || {
            let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.busy_timeout(Duration::from_millis(250))?;
            Ok(query(&db)?)
        };
        tokio::task::spawn_blocking(work).await.unwrap_or(Err(ReadError::Denied))
    }

    pub async fn newest(&self) -> Result<i64, ReadError> {
        self.read(|db| db.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| r.get(0))).await
    }

    /// The addresses the user has in Messages.
    pub async fn accounts(&self) -> Result<Vec<String>, ReadError> {
        self.read(accounts).await
    }

    /// The next messages after `cursor`, of all chats.
    pub async fn after(&self, cursor: i64) -> Result<Batch, ReadError> {
        self.read(move |db| {
            let mut query = db.prepare(
                "SELECT m.ROWID, m.guid, m.text, m.attributedBody, h.id, m.service, m.date, m.is_from_me,
                        m.associated_message_type, m.item_type, m.destination_caller_id,
                        c.guid, c.chat_identifier, c.style,
                        (SELECT COUNT(*) FROM chat_handle_join p WHERE p.chat_id = c.ROWID)
                 FROM message m
                 LEFT JOIN handle h ON h.ROWID = m.handle_id
                 LEFT JOIN chat c ON c.ROWID =
                     (SELECT MIN(j.chat_id) FROM chat_message_join j WHERE j.message_id = m.ROWID)
                 WHERE m.ROWID > ?1 ORDER BY m.ROWID LIMIT ?2",
            )?;
            let rows = query.query_map((cursor, BATCH as i64), message)?.collect::<rusqlite::Result<Vec<_>>>()?;
            let count = rows.len();
            // Messages adds a row to its chat a moment later.
            let fresh = |m: &Message| m.chat_guid.is_empty() && util::now() - (m.date_unix as f64) < SETTLE_S;
            let messages: Vec<Message> = rows.into_iter().take_while(|m| !fresh(m)).collect();
            Ok(Batch {
                cursor: messages.last().map_or(cursor, |m| m.rowid),
                more: count == BATCH && messages.len() == BATCH,
                unfinished: messages.len() < count,
                messages,
                accounts: accounts(db)?,
            })
        })
        .await
    }
}

fn stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.len(), inode, meta.modified().ok()))
}

fn accounts(db: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut query = db.prepare(
        "SELECT account_login FROM chat WHERE account_login IS NOT NULL
         UNION SELECT last_addressed_handle FROM chat WHERE last_addressed_handle IS NOT NULL",
    )?;
    let rows = query.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    // Logins look like `E:me@example.com` and `P:+15550100`.
    let plain = |login: &String| normal_handle(login.strip_prefix("E:").or(login.strip_prefix("P:")).unwrap_or(login));
    let mut out: Vec<String> = rows.iter().filter_map(plain).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

fn message(row: &Row) -> rusqlite::Result<Message> {
    let text = |i: usize| Ok::<_, rusqlite::Error>(row.get::<_, Option<String>>(i)?.unwrap_or_default());
    let number = |i: usize| Ok::<_, rusqlite::Error>(row.get::<_, Option<i64>>(i)?.unwrap_or_default());
    let mut body = text(2)?;
    if body.is_empty() {
        body = row.get::<_, Option<Vec<u8>>>(3)?.and_then(|b| typed_stream_text(&b)).unwrap_or_default();
    }
    const DIRECT: i64 = 45;
    Ok(Message {
        rowid: row.get(0)?,
        guid: text(1)?,
        text: body,
        handle: text(4)?,
        service: text(5)?,
        date_unix: unix_time(number(6)?),
        from_me: number(7)? == 1,
        reaction: number(8)? != 0 || number(9)? != 0,
        account: text(10)?,
        chat_guid: text(11)?,
        chat: text(12)?,
        group: number(13)? != DIRECT || number(14)? > 1,
    })
}

fn unix_time(date: i64) -> i64 {
    let seconds = if date >= 1_000_000_000_000 { date / 1_000_000_000 } else { date };
    seconds.saturating_add(EPOCH)
}

/// The string of an archived `NSAttributedString`: the first `NSString` object, whose bytes follow the type
/// code `+` and a length.
pub fn typed_stream_text(blob: &[u8]) -> Option<String> {
    const CLASS: &[u8] = b"NSString";
    const BYTES: &[u8] = &[0x84, 0x01, b'+'];
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let rest = &blob[find(blob, CLASS)? + CLASS.len()..];
    let rest = &rest[find(&rest[..rest.len().min(16)], BYTES)? + BYTES.len()..];
    let (length, rest) = match rest {
        [0x81, a, b, rest @ ..] => (u16::from_le_bytes([*a, *b]) as usize, rest),
        [0x82, a, b, c, d, rest @ ..] => (u32::from_le_bytes([*a, *b, *c, *d]) as usize, rest),
        [n, rest @ ..] if *n < 0x80 => (*n as usize, rest),
        _ => return None,
    };
    Some(String::from_utf8_lossy(rest.get(..length)?).into_owned())
}
