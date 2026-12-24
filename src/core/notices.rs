//! Notices for the owner: one open notice per key, closed when the cause goes away.

use crate::{Result, app::SharedApp};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

/// Opens or refreshes a notice. `text` must hold no message content or secret.
pub fn raise(_app: &SharedApp, _key: &str, _text: &str, _data: Value) {}
pub fn clear(_app: &SharedApp, _key: &str) {}
/// Open notices, newest first: `{key, text, data, at}`.
pub fn open(_app: &SharedApp) -> Result<Vec<Value>> {
    Ok(vec![])
}
