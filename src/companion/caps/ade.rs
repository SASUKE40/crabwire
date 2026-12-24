//! Drivers for agent desktop apps (section 12).

use super::Capability;
use std::sync::Arc;

pub fn all() -> Vec<Arc<dyn Capability>> {
    vec![]
}
