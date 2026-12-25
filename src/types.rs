//! Vocabulary shared by every module. Frozen: change only together with all users.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt;

/// How a caller proved who it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuthKind {
    /// Static `CRABWIRE_KEY_<NAME>`.
    Key,
    Oauth,
    /// Paired key (`crabwire_...`).
    Connect,
    OwnerSession,
    /// Static key that may only read one inbox.
    InboxKey,
    /// Device key (`cwd_...`).
    Companion,
    /// The server itself or a block acting for a chat sender.
    Internal,
}

impl AuthKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Oauth => "oauth",
            Self::Connect => "connect",
            Self::OwnerSession => "owner_session",
            Self::InboxKey => "inbox_key",
            Self::Companion => "companion",
            Self::Internal => "internal",
        }
    }
}

/// `None` means unlimited.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub scopes: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub targets: Option<Vec<String>>,
}

impl Limits {
    pub fn any(&self) -> bool {
        self.scopes.is_some() || self.tools.is_some() || self.targets.is_some()
    }
}

/// An authenticated principal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Caller {
    /// Mailbox name, e.g. `claude`.
    pub agent: String,
    pub label: String,
    pub auth: AuthKind,
    /// `key:<name>`, `connect:<key id>`, the OAuth client id, or `admin:<label>`.
    pub client_id: String,
    /// Where the call came in: `mcp`, `console`, or a block name.
    pub origin: String,
    pub limits: Limits,
    /// Memory scopes granted to a paired key. `None` for every other kind.
    pub grants: Option<Vec<String>>,
    /// Project a paired key was made for.
    pub project: Option<String>,
    /// Unrestricted owner right now (third-party window already applied).
    pub owner: bool,
    /// Trust its messages carry.
    pub trust: Trust,
}

impl Caller {
    /// The server acting on the owner's behalf.
    pub fn system(origin: &str) -> Self {
        Self {
            agent: "owner".into(),
            label: "Owner".into(),
            auth: AuthKind::Internal,
            client_id: format!("system:{origin}"),
            origin: origin.into(),
            limits: Limits::default(),
            grants: None,
            project: None,
            owner: true,
            trust: Trust::Owner,
        }
    }

    /// Conversation scope check: `None` is the general scope.
    pub fn in_scope(&self, project: Option<&str>) -> bool {
        let Some(scopes) = &self.limits.scopes else { return true };
        let want = project.map_or_else(|| "general".to_string(), |p| format!("project:{p}"));
        scopes.iter().any(|s| s == "*" || *s == want)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trust {
    Owner,
    OwnerAgent,
    Known,
    Agent,
    External,
}

impl Trust {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::OwnerAgent => "owner-agent",
            Self::Known => "known",
            Self::Agent => "agent",
            Self::External => "external",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "owner" => Self::Owner,
            "owner-agent" => Self::OwnerAgent,
            "known" => Self::Known,
            "agent" => Self::Agent,
            _ => Self::External,
        }
    }
    /// Owner or an agent acting with owner rights: text is not framed.
    pub fn is_owner_level(self) -> bool {
        matches!(self, Self::Owner | Self::OwnerAgent)
    }
}

impl fmt::Display for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who wrote a message and through whom it came. Serialised as `from`, `trust`, `requester`, `chain`.
#[derive(Debug, Clone)]
pub struct Provenance {
    pub from: Value,
    pub trust: Trust,
    pub requester: Value,
    pub chain: Vec<Value>,
}

impl Provenance {
    /// One hop as it appears in `requester` and `chain`.
    pub fn hop(id: &str, label: &str, origin: &str, trust: Trust) -> Value {
        json!({"id": id, "label": label, "origin": origin, "trust": trust})
    }

    /// Provenance of a message written by the caller itself.
    pub fn of(who: &Caller) -> Self {
        let hop = Self::hop(&who.agent, &who.label, &who.origin, who.trust);
        let from = json!({
            "kind": "agent", "agent": who.agent, "label": who.label, "auth": who.auth.as_str(),
            "client_id": who.client_id, "origin": who.origin, "trust": who.trust,
            "requester": hop, "chain": [hop],
        });
        Self { from, trust: who.trust, requester: hop.clone(), chain: vec![hop] }
    }
}

/// A person or bot on a chat platform, or a webhook, that is not an authenticated caller.
#[derive(Debug, Clone)]
pub struct Sender {
    /// `telegram:123`, a raw Slack id, `github:42`, `webhook:payments`.
    pub id: String,
    pub name: String,
    /// Block that received it.
    pub block: String,
    /// Space label; `workspace:<space>` is its visibility entry.
    pub space: String,
    /// Human-readable place, e.g. `slack acme #agents`.
    pub place: String,
    pub trust: Trust,
    pub is_bot: bool,
}

/// Something `send` can reach.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Target {
    pub address: String,
    pub block: String,
    pub kind: String,
    pub id: String,
    pub name: String,
    pub slugs: Vec<String>,
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routed_to: Option<String>,
    /// Block-specific members, merged into the row.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// What a tool returns. `structured` becomes `structuredContent`; strings are wrapped as `{"result": ...}`.
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub structured: Value,
    /// Extra MCP content blocks (embedded resources) after the text block.
    pub content: Vec<Value>,
}

impl From<Value> for ToolOutput {
    fn from(structured: Value) -> Self {
        Self { structured, content: vec![] }
    }
}
impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Value::String(text).into()
    }
}

/// Parses validated tool arguments. Nulls count as absent so `#[serde(default)]` applies.
pub fn args<T: serde::de::DeserializeOwned>(mut v: Value) -> crate::Result<T> {
    if let Value::Object(m) = &mut v {
        m.retain(|_, x| !x.is_null());
    }
    if v.is_null() {
        v = json!({});
    }
    serde_json::from_value(v).map_err(|e| crate::Error::invalid(format!("Check the arguments: {e}")))
}
