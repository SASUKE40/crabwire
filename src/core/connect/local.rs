//! Optional steps that let the companion on the owner's computer start or prompt an app.

use super::*;
use crate::companion_server::{self, Device};

/// Companion capabilities and the apps each of them reaches.
const CAPABILITIES: &[(&str, &[&str])] = &[
    ("acp", &["antigravity-cli", "kiro", "cline", "copilot", "fx"]),
    ("pi", &["pi", "omp"]),
    (
        "ade",
        &[
            "agent-of-empires",
            "bb",
            "claude-squad",
            "cmux",
            "emdash",
            "maestro",
            "orca",
            "orchestrator",
            "paradev",
            "paseo",
            "traycer",
        ],
    ),
    ("herdr", &["herdr"]),
    ("happy", &["happy"]),
    ("rex", &["rex"]),
    ("dsh", &["dsh"]),
    ("codex", &["codex"]),
    ("opencode", &["opencode"]),
    ("webhook", &["openclaw"]),
];

/// The companion capability that reaches an app.
fn capability(app: &str) -> Option<&'static str> {
    CAPABILITIES.iter().find(|(_, apps)| apps.contains(&app)).map(|(capability, _)| *capability)
}

/// Apps that the companion on the owner's computer can start or prompt.
pub fn drivers() -> Vec<&'static str> {
    CAPABILITIES.iter().flat_map(|(_, apps)| apps.iter().copied()).collect()
}

impl Setup<'_> {
    pub(super) fn companion_steps(&self, plan: &mut Plan, app: &str) -> Result<()> {
        let Some(capability) = capability(app) else { return Ok(()) };
        let wanted = self.text("companion")?;
        let session = self.text("session")?;
        let devices = companion_server::devices(self.app)?;
        let able: Vec<&Device> = devices.iter().filter(|d| d.grants.iter().any(|g| g == capability)).collect();
        let device = match &wanted {
            Some(name) => {
                let found = able.iter().find(|d| d.id == *name || d.name.eq_ignore_ascii_case(name));
                Some(*found.ok_or_else(|| {
                    Error::invalid(format!("No companion with that name may use {capability}. Check choose.companion."))
                })?)
            }
            None => able.first().filter(|_| able.len() == 1).copied(),
        };
        let saved = self.block("local").and_then(|b| b.cfg().get(&format!("apps.{app}")).cloned()).unwrap_or_default();

        // Coding agents work without a companion, so it is not brought up before the owner has one.
        if self.what == "coding-agent" && devices.is_empty() {
            return Ok(());
        }
        let Some(device) = device else {
            plan.next(if able.is_empty() {
                Step::person(format!(
                    "To let messages wake {app}, run crabwire Companion on that computer with this capability. It asks for a \
                     code from {}/connections. Then grant the capability there.",
                    self.base()
                ))
                .snippet(format!("crabwire companion connect {} --cap {capability}", self.base()))
                .optional()
            } else {
                Step::you(format!("Several computers can reach {app}. Ask which one to use."))
                    .again(self, json!({"companion": "<name>"}))
                    .set("choices", able.iter().map(|d| d.name.clone()).collect::<Vec<_>>())
                    .optional()
            });
            return Ok(());
        };
        // These report their own sessions and need no choice by the owner.
        if !matches!(capability, "acp" | "pi" | "ade" | "herdr" | "happy") {
            plan.done(format!("crabwire Companion reaches {app} on {}.", device.name));
            return Ok(());
        }
        let bound = saved["approved"] == true && (wanted.is_none() || saved["companion"] == device.id.as_str());
        if bound && (session.is_none() || saved["session"] == session.as_deref().unwrap_or_default()) {
            plan.done(format!("Messages may wake {app} on {}.", device.name));
            return Ok(());
        }
        if app == "happy" && session.is_none() {
            plan.next(
                Step::you("Pick the Happy session that messages should wake. targets(block=\"local\") lists them.")
                    .again(self, json!({"session": "<local target>"}))
                    .optional(),
            );
            return Ok(());
        }
        let mut entry = json!({"approved": true, "companion": device.id});
        if let Some(session) = session {
            if !session.starts_with("local:session:") || session.contains(char::is_whitespace) {
                return Err(Error::invalid(
                    "choose.session must be a target such as local:session:<device>:happy:<id>.",
                ));
            }
            entry["session"] = json!(session);
        }
        let title = format!("Let messages wake {app} on {}", device.name);
        let link = self.approval("local", &title, json!({"apps": {app: entry}}))?;
        plan.next(
            Step::person(format!("Open this link to let messages wake {app} on {}.", device.name))
                .link(link)
                .optional(),
        );
        Ok(())
    }
}
