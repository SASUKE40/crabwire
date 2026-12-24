//! Everything `send` can reach, slugs, aliases and address resolution (docs/spec/10-core.md section 7).

use crate::{Error, Result, app::SharedApp, types::*};
use serde_json::Value;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "";

pub const TOOLS: &[&str] = &["targets"];

#[derive(Default)]
pub struct State {}

/// Where a `to` leads.
#[derive(Debug, Clone, PartialEq)]
pub enum Address {
    Agent {
        name: String,
        project: Option<String>,
    },
    /// The owner rules of docs/spec/10-core.md 5.4.
    Owner,
    Block {
        block: String,
        kind: String,
        id: String,
    },
    Project {
        slug: String,
    },
}

impl Address {
    pub fn text(&self) -> String {
        match self {
            Self::Agent { name, .. } => format!("agent:{name}"),
            Self::Owner => "agent:owner".into(),
            Self::Block { block, kind, id } => format!("{block}:{kind}:{id}"),
            Self::Project { slug } => format!("project:{slug}"),
        }
    }
}

/// All targets, ranked, unfiltered, plus errors by block. Cached for 60 s unless `refresh`.
pub async fn all(
    _app: &SharedApp,
    _refresh: bool,
) -> Result<(Vec<Target>, std::collections::BTreeMap<String, String>)> {
    Ok(Default::default())
}
/// Resolves text to an address. Does not check permissions. The error says no such target.
pub async fn resolve(_app: &SharedApp, _who: &Caller, _to: &str) -> Result<Address> {
    Err(todo("targets::resolve"))
}
/// The listed row for an address, if any.
pub async fn find(app: &SharedApp, address: &str) -> Result<Option<Target>> {
    Ok(all(app, false).await?.0.into_iter().find(|t| t.address == address))
}
pub fn invalidate(_app: &SharedApp) {}

pub async fn call(_app: &SharedApp, _who: &Caller, tool: &str, _args: Value) -> Result<ToolOutput> {
    Err(todo(tool))
}

fn todo(what: &str) -> Error {
    Error::new(501, "not_implemented", format!("{what} is not implemented"))
}
