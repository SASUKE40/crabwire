//! Mail for an agent that only has a local HTTP webhook: the device registers the route, the server wakes it.

use super::{device_caller, devices::Row, hub, prompts};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, agents::valid_name, audit, conversations, pairing},
    types::{AuthKind, Caller},
    util,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const MAX_ROUTES: usize = 32;
const WAKE_TIMEOUT_S: f64 = 40.0;

/// Checked payload of `webhook.routes`: agent to key.
fn parse(payload: &Value) -> Option<BTreeMap<&str, &str>> {
    let members = payload.as_object().filter(|m| m.len() == 1)?;
    let list = members.get("routes")?.as_array().filter(|l| l.len() <= MAX_ROUTES)?;
    let mut out = BTreeMap::new();
    for route in list {
        let route = route.as_object().filter(|m| m.len() == 2)?;
        let agent = route.get("agent")?.as_str().filter(|a| valid_name(a) && *a != "owner")?;
        if out.insert(agent, route.get("key")?.as_str()?).is_some() {
            return None;
        }
    }
    Some(out)
}

/// Replaces the device's routes. Answers with a status because a full refusal lists the refused names.
pub fn register(app: &SharedApp, device: &Row, payload: &Value) -> Result<(u16, Value)> {
    let routes = parse(payload).ok_or_else(|| {
        Error::invalid("Send routes as a list of at most 32 objects with a unique agent and its key.")
    })?;
    app.companion.hub.conn(&device.id).ok_or_else(|| Error::conflict("Open the companion event stream first."))?;
    let (mut accepted, mut refused) = (vec![], vec![]);
    for (agent, key) in &routes {
        let plausible = key.len() <= 128 && key.is_ascii();
        let paired = if plausible { pairing::lookup(app, key)? } else { None };
        match paired.filter(|k| k.agent == *agent) {
            Some(k) => accepted.push((agent.to_string(), k.id)),
            None => refused.push(agent.to_string()),
        }
    }
    let replaced = app.store.tx(|tx| replace(tx, &device.id, &accepted))?;
    let names: Vec<String> = accepted.into_iter().map(|(agent, _)| agent).collect();
    app.companion.hub.set_routes(&device.id, &names);
    for (list, outcome) in [(&names, "ok"), (&refused, "refused"), (&replaced, "replaced")] {
        for agent in list {
            let entry = audit::Entry::by(&device_caller(device, &device.id), "companion", "companion_webhook_route");
            let detail = if outcome == "refused" { "not an active key of this agent" } else { "" };
            audit::record(app, entry.target(agent).outcome(outcome, detail));
        }
    }
    if names.is_empty() && !refused.is_empty() {
        let error = "Use the active paired keys for the webhook routes.";
        return Ok((403, json!({"error": error, "refused": refused})));
    }
    Ok((200, json!({"ok": true, "accepted": names, "refused": refused})))
}

/// Returns the agents taken over from other devices.
fn replace(tx: &Transaction, device: &str, routes: &[(String, String)]) -> Result<Vec<String>> {
    release(tx, device)?;
    let mut replaced = vec![];
    for (agent, key_id) in routes {
        if tx.execute("DELETE FROM companion_webhook_routes WHERE agent=?1", [agent])? > 0 {
            replaced.push(agent.clone());
        }
        let row = params![agent, device, key_id, util::now()];
        tx.execute("INSERT INTO companion_webhook_routes VALUES (?1,?2,?3,?4)", row)?;
    }
    Ok(replaced)
}

pub fn release(tx: &Transaction, device: &str) -> Result<()> {
    tx.execute("DELETE FROM companion_webhook_routes WHERE companion=?1", [device])?;
    Ok(())
}

/// Agents this device serves.
pub fn agents(app: &SharedApp, device: &str) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT agent FROM companion_webhook_routes WHERE companion=?1 ORDER BY agent")?;
        let rows = q.query_map([device], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Every routed agent.
pub fn routed(app: &SharedApp) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT agent FROM companion_webhook_routes")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

fn route(c: &Connection, agent: &str) -> Result<Option<(String, String)>> {
    let sql = "SELECT companion, key_id FROM companion_webhook_routes WHERE agent=?1";
    Ok(c.query_row(sql, [agent], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

/// The device that takes this agent's mail.
pub fn holder(app: &SharedApp, agent: &str) -> Result<Option<String>> {
    Ok(app.store.with(|c| route(c, agent))?.map(|(device, _)| device))
}

/// Drops the route when the key that proved it was revoked or now belongs to another name.
pub async fn recheck(app: &SharedApp, agent: &str) -> Result<()> {
    let Some((_, key_id)) = app.store.with(|c| route(c, agent))? else { return Ok(()) };
    let listed = pairing::call(app, &Caller::system("companion"), "connect_list", json!({})).await?.structured;
    let keys = listed["keys"].as_array().ok_or_else(|| Error::internal("connect_list returned no keys"))?;
    if !keys.iter().any(|k| k["id"] == *key_id && k["agent"] == *agent && k["revoked_at"].is_null()) {
        app.store.with(|c| {
            let sql = "DELETE FROM companion_webhook_routes WHERE agent=?1 AND key_id=?2";
            Ok(c.execute(sql, [agent, &key_id])?)
        })?;
        app.companion.hub.drop_route(agent);
    }
    Ok(())
}

/// The agent with the limits its own key has.
fn reader(app: &SharedApp, agent: &str) -> Result<Caller> {
    access::agent_caller(app, agent, AuthKind::Connect, "companion")
}

/// May it read its inbox, and mail of this project?
fn may_read(who: &Caller, project: Option<&str>) -> bool {
    who.limits.tools.as_ref().is_none_or(|tools| tools.iter().any(|t| t == "inbox")) && who.in_scope(project)
}

/// Sends one stored mailbox item to the agent's webhook. The message stays in the mailbox whatever happens.
pub async fn wake(app: &SharedApp, agent: &str, item: &Value) -> Result<()> {
    if holder(app, agent)?.is_none() || !may_read(&reader(app, agent)?, item["project"].as_str()) {
        return Ok(());
    }
    recheck(app, agent).await?;
    let Some(device) = holder(app, agent)? else { return Ok(()) };
    let handle = item["handle"].as_str().unwrap_or_default();
    if prompts::is_delivering(app, handle, &device)? {
        return Ok(());
    }
    let done = deliver(app, &device, agent, handle, item).await;
    let entry = audit::Entry::by(&Caller::system("companion"), "companion", "companion_webhook_wake");
    let entry = entry.target(agent).conversation(handle);
    audit::record(
        app,
        match done {
            Ok(_) => entry,
            Err(e) if matches!(e.code, "companion_offline" | "companion_busy") => entry.outcome("failed", e.message),
            Err(_) => entry.outcome("failed", "Webhook delivery failed."),
        },
    );
    Ok(())
}

pub(super) async fn deliver(app: &SharedApp, device: &str, agent: &str, handle: &str, item: &Value) -> Result<Value> {
    if !app.companion.hub.has_route(device, agent) {
        return Err(hub::offline());
    }
    let reader = reader(app, agent)?;
    let root = conversations::get(app, handle)?.and_then(|c| c.root);
    let root = root.filter(|r| conversations::readable(app, &reader, r).is_ok()).unwrap_or_else(|| handle.into());
    let text = |key: &str| item[key].as_str().unwrap_or_default();
    let args = json!({
        "agent": agent, "conversation": root, "handle": handle, "message_id": text("message_id"),
        "from": if item["from"].is_object() { item["from"].clone() } else { json!({}) },
        "subject": text("subject"), "text": text("text"),
    });
    let call = hub::Call {
        device,
        capability: "webhook",
        action: "wake",
        args,
        timeout_s: WAKE_TIMEOUT_S,
        route: Some(agent),
    };
    super::run(app, &Caller::system("companion"), call).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    #[test]
    fn routes_are_checked_strictly() {
        let route = |agent: &str| json!({"agent": agent, "key": "crabwire_x"});
        assert_eq!(parse(&json!({"routes": [route("bot"), route("other")]})).unwrap().len(), 2);
        assert!(parse(&json!({"routes": []})).unwrap().is_empty());
        for bad in [
            json!({}),
            json!({"routes": [], "x": 1}),
            json!({"routes": [route("bot"), route("bot")]}),
            json!({"routes": [route("owner")]}),
            json!({"routes": [route("Bot")]}),
            json!({"routes": [{"agent": "bot", "key": 1}]}),
            json!({"routes": [{"agent": "bot", "key": "k", "x": 1}]}),
            json!({"routes": (0..33).map(|i| route(&format!("a{i}"))).collect::<Vec<_>>()}),
        ] {
            assert!(parse(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_newest_device_takes_a_route() {
        let app = App::for_tests(test_config(json!({})));
        let bot = [("bot".to_string(), "ak_1".to_string())];
        let set = |device: &str, routes: &[(String, String)]| app.store.tx(|tx| replace(tx, device, routes)).unwrap();
        assert!(set("a", &bot).is_empty());
        assert!(set("a", &bot).is_empty());
        assert_eq!(set("b", &bot), ["bot"]);
        assert!(agents(&app, "a").unwrap().is_empty());
        assert_eq!(holder(&app, "bot").unwrap().as_deref(), Some("b"));
        set("b", &[]);
        assert!(routed(&app).unwrap().is_empty());
    }

    #[test]
    fn respects_the_limits_of_the_agent() {
        let cfg = json!({"auth": {"key_tools": {"My_Agent": ["send"]}, "key_scopes": {"b": ["project:x"]}}});
        let app = App::for_tests(test_config(cfg));
        app.store
            .with(|c| {
                let sql = "INSERT INTO agent_access (agent, scopes, tools, updated_at, updated_by)
                           VALUES ('d','[\"project:x\"]',NULL,0,'owner'), ('e',NULL,'[\"send\"]',0,'owner')";
                Ok(c.execute(sql, [])?)
            })
            .unwrap();
        let may = |agent: &str, project: Option<&str>| may_read(&reader(&app, agent).unwrap(), project);
        assert!(!may("my-agent", None) && !may("e", None));
        for agent in ["b", "d"] {
            assert!(may(agent, Some("x")) && !may(agent, None) && !may(agent, Some("y")), "{agent}");
        }
        assert!(may("c", None));
    }
}
