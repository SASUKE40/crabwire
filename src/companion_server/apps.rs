//! What the owner approved for local apps through `connect`: direct app access, the device that runs a session
//! app, the Happy session that takes mail. The claims a running job may make read from here.

use super::{Device, devices, sessions};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{claims, targets},
};
use serde_json::{Map, Value, json};

const APPROVED: &str = "companion.approved";
const BOUND: &str = "companion.app";
const HAPPY: &str = "happy";

/// Apps whose direct API needs the owner's approval.
pub const DIRECT: &[&str] = &["cmux", "paseo", "agent-of-empires"];

fn credential_name(app_name: &str) -> String {
    format!("CRABWIRE_INTERNAL_COMPANION_{}", app_name.to_uppercase().replace('-', "_"))
}

/// Reads the agents that exist only on a device into memory, where `Block::manifest` finds them without a query.
pub fn load(app: &SharedApp) -> Result<()> {
    let agents = app.store.kv_list(BOUND)?.into_iter().map(|(agent, _)| agent).collect();
    *app.companion.device_agents.write().unwrap_or_else(|e| e.into_inner()) = agents;
    Ok(())
}

fn changed(app: &SharedApp) -> Result<()> {
    load(app)?;
    targets::invalidate(app);
    app.bus.emit(Event::Changed { topic: "connections" });
    Ok(())
}

/// Records the owner's approval for `herdr` or one of [`DIRECT`], with the app's credential if it has one.
pub fn approve(app: &SharedApp, name: &str, credential: Option<&str>) -> Result<()> {
    if name != "herdr" && !DIRECT.contains(&name) {
        return Err(Error::invalid(format!("'{name}' is not an app that takes an approval.")));
    }
    if let Some(value) = credential {
        claims::store_secret(app, &credential_name(name), value)?;
    }
    app.store.kv_set(APPROVED, name, "1")
}
pub fn withdraw(app: &SharedApp, name: &str) -> Result<bool> {
    claims::delete_secret(app, &credential_name(name))?;
    app.store.kv_delete(APPROVED, name)
}
pub fn approved(app: &SharedApp, name: &str) -> Result<bool> {
    Ok(app.store.kv_get(APPROVED, name)?.is_some())
}

/// Devices that run this session app (`copilot`, `pi`, ...). `connect` picks the only one or asks.
pub fn candidates(app: &SharedApp, agent: &str) -> Result<Vec<Device>> {
    let Some(capability) = sessions::app_capability(agent) else { return Ok(vec![]) };
    let running = sessions::reporting(app, agent)?;
    let rows = devices::all(app)?.into_iter().filter(|d| d.has(capability) && running.contains(&d.id));
    Ok(rows.map(|d| d.view(app)).collect())
}
/// Lets one device run the session app for mail to `agent:<agent>`.
pub fn bind(app: &SharedApp, agent: &str, device: &str) -> Result<()> {
    let capability = sessions::app_capability(agent)
        .ok_or_else(|| Error::invalid(format!("'{agent}' is not an app that a companion can run.")))?;
    let row = devices::get(app, device)?.ok_or_else(devices::unknown_device)?;
    if !row.has(capability) {
        return Err(Error::invalid(format!("That companion does not offer '{capability}', or it is not granted.")));
    }
    app.store.kv_set(BOUND, agent, device)?;
    changed(app)
}
pub fn unbind(app: &SharedApp, agent: &str) -> Result<bool> {
    let gone = app.store.kv_delete(BOUND, agent)?;
    changed(app)?;
    Ok(gone)
}
pub fn bound(app: &SharedApp, agent: &str) -> Result<Option<String>> {
    app.store.kv_get(BOUND, agent)
}
/// `(agent, device)` of every bound session app.
pub fn bindings(app: &SharedApp) -> Result<Vec<(String, String)>> {
    Ok(app.store.kv_list(BOUND)?.into_iter().filter(|(agent, _)| agent != HAPPY).collect())
}
pub fn unbind_device(app: &SharedApp, device: &str) -> Result<()> {
    for (agent, holder) in app.store.kv_list(BOUND)? {
        if holder == device || holder.starts_with(&format!("{device}:")) {
            app.store.kv_delete(BOUND, &agent)?;
        }
    }
    load(app)
}

/// Chooses the Happy session that takes mail to `agent:happy`; `target` is a local session address or id.
pub fn choose_happy(app: &SharedApp, target: &str) -> Result<()> {
    let id = target.rsplit_once("session:").map_or(target, |(_, id)| id);
    let session = sessions::find(app, id)?.filter(|s| s.harness == HAPPY);
    let session = session.ok_or_else(|| Error::invalid("Choose one of the Happy sessions listed by targets."))?;
    app.store.kv_set(BOUND, HAPPY, &session.id())?;
    changed(app)
}
pub fn happy_session(app: &SharedApp) -> Result<Option<String>> {
    app.store.kv_get(BOUND, HAPPY)
}

/// Answers `POST /companion/claims` for a job that runs `capability.action`.
pub fn claim(app: &SharedApp, capability: &str, action: &str, kind: &str) -> Result<Value> {
    match (kind, capability, action) {
        ("ade-settings", "ade", _) => {
            let mut out = Map::new();
            for name in DIRECT {
                if approved(app, name)? {
                    let secret = claims::internal_secret(app, &credential_name(name));
                    out.insert((*name).into(), secret.map_or_else(|| json!({}), |s| json!({"credential": s})));
                }
            }
            Ok(out.into())
        }
        ("herdr-settings", "herdr", "prompt") => Ok(json!({"approved": approved(app, "herdr")?})),
        ("muse_code.api_key", "muse", "prompt") => {
            Ok(json!({"api_key": claims::secret(app, "MUSE_CODE_API_KEY").unwrap_or_default()}))
        }
        _ => Err(super::expired_job()),
    }
}
