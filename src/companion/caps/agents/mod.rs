//! `codex`, `opencode`, `dsh`, `happy`, `muse`, `acp`, `pi` (11.7 to 11.13).

use super::{Capability, Ctx, Shared, proc::Env, shared, shared::Session};
use crate::Result;
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

pub mod acp;
pub mod codex;
pub mod dsh;
pub mod happy;
pub mod muse;
pub mod opencode;
pub mod pi;
mod slots;

pub fn all() -> Vec<Arc<dyn Capability>> {
    let env = Env::process();
    let shared = shared();
    vec![
        Arc::new(codex::Codex::new(env.clone(), shared.clone())),
        Arc::new(opencode::OpenCode::new(env.clone(), shared.clone())),
        Arc::new(dsh::Dsh::new(env.clone(), shared.clone())),
        Arc::new(happy::Happy::new(env.clone(), shared.clone())),
        Arc::new(muse::Muse::new(env.clone(), shared.clone())),
        Arc::new(acp::Acp::new(env.clone(), shared.clone())),
        Arc::new(pi::Pi::new(env, shared.clone())),
    ]
}

/// Installed agents that the companion starts itself: one idle session per agent, named like it.
fn apps(names: impl IntoIterator<Item = &'static str>) -> Vec<Session> {
    names.into_iter().map(|n| Session::new(n, n, n, "idle")).collect()
}

/// Reports the installed agents every 10 s.
async fn report_apps(shared: &Shared, ctx: &Ctx, cap: &str, installed: impl Fn() -> Vec<Session>) {
    shared.forget_reports(cap);
    loop {
        shared.sync(ctx, cap, &installed()).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Runs a turn in the background. An error within the first moments is returned, so that a turn that cannot
/// start is not acknowledged.
async fn start_turn(turn: impl Future<Output = Result<()>> + Send + 'static, wait: Duration) -> Result<()> {
    let (done, early) = oneshot::channel();
    tokio::spawn(async move {
        let _ = done.send(turn.await);
    });
    match tokio::time::timeout(wait, early).await {
        Ok(Ok(result)) => result,
        _ => Ok(()),
    }
}

/// A new process for every line of this script would be slow, so fake agents are one Python file each.
#[cfg(test)]
const FAKE: &str = "#!/usr/bin/env python3\nimport json, os, sys, time\nHOME = os.environ['HOME']\n\
    def say(m): print(json.dumps(m), flush=True)\n\
    def note(name, text): open(HOME + '/' + name, 'a').write(text + '\\n')\n";
