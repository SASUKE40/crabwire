//! Conversation records: one row per handle (docs/spec/10-core.md section 4).

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

#[derive(Debug, Clone, Default)]
pub struct Conversation {
    pub handle: String,
    /// Agent that receives its items; for a mailbox message, the recipient.
    pub owner: String,
    /// `mailbox` or a block name.
    pub destination: String,
    /// Mailbox: the sending agent. Block: the external id.
    pub ref_: Option<String>,
    pub project: Option<String>,
    pub title: Option<String>,
    /// Address it was sent to.
    pub target: Option<String>,
    pub status: String,
    pub open: bool,
    pub root: Option<String>,
    pub forward_of: Option<String>,
    pub in_reply_to: Option<String>,
    /// Where the work started when that was a chat, webhook or repository: `{block, ...}`. Drives `Block::relay`.
    pub origin: Value,
    /// Provenance `from` object of the sender.
    pub from: Value,
    /// Free-form block data.
    pub data: Value,
    pub created_at: f64,
    pub updated_at: f64,
}

pub fn new_handle() -> String {
    format!("h_{}", hex::encode(crate::util::random_bytes::<8>()))
}
/// Inserts the record; fills `handle` and times when empty.
pub fn create(_app: &SharedApp, _c: Conversation) -> Result<Conversation> {
    Err(todo("conversations::create"))
}
pub fn get(_app: &SharedApp, _handle: &str) -> Result<Option<Conversation>> {
    Ok(None)
}
/// Reads, changes and writes the record in one transaction, then emits `Event::Conversation`.
pub fn update(_app: &SharedApp, _handle: &str, _f: impl FnOnce(&mut Conversation)) -> Result<Conversation> {
    Err(todo("conversations::update"))
}
/// Newest conversation of a block with this external id.
pub fn by_ref(_app: &SharedApp, _destination: &str, _ref: &str) -> Result<Option<Conversation>> {
    Ok(None)
}
pub fn open_for(_app: &SharedApp, _destination: &str) -> Result<Vec<Conversation>> {
    Ok(vec![])
}
/// The record when `who` may read it, else the uniform `Conversation not found.` error.
pub fn readable(_app: &SharedApp, _who: &Caller, _handle: &str) -> Result<Conversation> {
    Err(Error::not_found("Conversation not found."))
}
/// Every handle linked by root, reply or forward, the given one included.
pub fn linked(_app: &SharedApp, handle: &str) -> Result<Vec<String>> {
    Ok(vec![handle.to_string()])
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
