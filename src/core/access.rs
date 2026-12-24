//! Who a credential belongs to and what it may do: key lookup, owner access, third-party window, approval links, tool policy.

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["login_link"];

#[derive(Default)]
pub struct State {}

/// Resolves a bearer token of any kind (static, inbox-only, paired, OAuth, companion). `None` when unknown.
pub fn authenticate(_app: &SharedApp, _token: &str) -> Result<Option<Caller>> {
    Ok(None)
}

/// The signed-in owner in the console.
pub fn owner_session(label: &str) -> Caller {
    Caller {
        auth: AuthKind::OwnerSession,
        client_id: format!("admin:{label}"),
        origin: "console".into(),
        ..Caller::system("console")
    }
}

/// True when `tool` should be listed for, and may be called by, this caller. Unknown tools are refused.
pub fn may_list(_app: &SharedApp, _who: &Caller, _tool: &str) -> bool {
    false
}

/// Full check before dispatch. Consumes a one-time approval. An owner-only tool gives an error with code
/// `owner_required` and the approval link as its message when the caller may ask for one.
pub fn authorize(_app: &SharedApp, _who: &Caller, tool: &str, _args: &Value) -> Result<()> {
    Err(todo(tool))
}

/// Refuses anyone but the unrestricted owner.
pub fn require_owner(who: &Caller) -> Result<()> {
    if who.owner { Ok(()) } else { Err(Error::forbidden("Use the owner's sign-in.")) }
}

/// Opens or extends the third-party window of an agent that just read text below owner level.
pub fn saw_third_party(_app: &SharedApp, _agent: &str) {}
pub fn in_third_party_window(_app: &SharedApp, _agent: &str) -> bool {
    false
}

/// Notes a successful call by an agent holding an owner-trusted credential (`agent:owner` resolution uses it).
pub fn note_active(_app: &SharedApp, _who: &Caller) {}
/// Agents active within `seconds`, most recent first, whose credential still works.
pub fn active_agents(_app: &SharedApp, _seconds: f64) -> Vec<Caller> {
    vec![]
}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
