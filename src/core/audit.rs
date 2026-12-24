//! Audit log. Never holds secrets or message bodies beyond a short excerpt.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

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
}

/// Writes a row. Identical refusals are written once per 600 s. Never fails the caller: errors go to the log.
pub fn record(_app: &SharedApp, _entry: Entry) {}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub conversation: Option<String>,
    pub action: Option<String>,
    pub source: Option<String>,
    pub destination: Option<String>,
    pub outcome: Option<String>,
    pub text: Option<String>,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub before_id: Option<i64>,
    pub oldest_first: bool,
    pub limit: u32,
}

/// Rows as JSON objects with every column named in docs/spec/20-http-auth.md section 16.
pub fn list(_app: &SharedApp, _filter: &Filter) -> Result<Vec<Value>> {
    Ok(vec![])
}
/// Successful rows today for `(destination, action set)`, for `daily_cap`.
pub fn count_today(_app: &SharedApp, _destination: &str, _actions: &[&str]) -> Result<u64> {
    Ok(0)
}
