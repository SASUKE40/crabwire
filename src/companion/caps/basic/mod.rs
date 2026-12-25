//! `notify`, `drop`, `mcp`, `webhook` (11.1 to 11.3, 11.14).

use super::{Capability, proc::Env};
use std::sync::Arc;

pub mod drop;
pub mod mcp;
pub mod notify;
pub mod webhook;

pub fn all() -> Vec<Arc<dyn Capability>> {
    let env = Env::process();
    vec![
        Arc::new(notify::Notify::new(env.clone())),
        Arc::new(drop::DropFolder::new(env.clone())),
        Arc::new(mcp::LocalMcp::new(env.clone())),
        Arc::new(webhook::Webhook::new(env, super::shared().clone())),
    ]
}
