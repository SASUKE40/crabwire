//! `hooks`, `herdr`, `rex` (9, 11.4 to 11.6).

use super::{Capability, proc::Env, shared};
use std::sync::Arc;

pub mod herdr;
pub mod hooks;
pub mod rex;

pub fn all() -> Vec<Arc<dyn Capability>> {
    let env = Env::process();
    vec![
        Arc::new(hooks::Hooks::new(shared().clone())),
        Arc::new(herdr::Herdr::new(env.clone(), shared().clone())),
        Arc::new(rex::Rex::new(env, shared().clone())),
    ]
}
