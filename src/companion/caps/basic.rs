//! `notify`, `drop`, `mcp`, `webhook` (11.1 to 11.3, 11.14).

use super::Capability;
use std::sync::Arc;

pub fn all() -> Vec<Arc<dyn Capability>> {
    vec![]
}
