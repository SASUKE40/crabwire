//! `hooks`, `herdr`, `rex` and shared session behaviour (9, 11.4 to 11.6).

use super::Capability;
use std::sync::Arc;

pub fn all() -> Vec<Arc<dyn Capability>> {
    vec![]
}
