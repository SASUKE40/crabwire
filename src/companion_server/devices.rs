//! Paired devices in the database: declaration, grants, health problems, revocation.

use super::{Device, frame, manifest::Declaration, sessions, webhook};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    core::{audit, notices},
    types::Caller,
    util,
};
use rusqlite::{Connection, OptionalExtension, Row as SqlRow, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// A device that dropped still counts as online for this long.
const GRACE_S: f64 = 45.0;
/// An owner notice about the same problem is not repeated within this time.
const NOTICE_COOLDOWN_S: f64 = 1800.0;

#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    pub active: Vec<Value>,
    pub pending: Vec<Value>,
    /// Every capability id ever granted.
    pub granted: BTreeSet<String>,
    pub changed: bool,
    pub last_seen: Option<f64>,
    /// Public address the device last used.
    pub address: Option<String>,
}

pub fn ids(caps: &[Value]) -> Vec<String> {
    caps.iter().filter_map(|c| c["id"].as_str().map(str::to_string)).collect()
}

impl Row {
    fn read(r: &SqlRow) -> rusqlite::Result<Self> {
        fn list<T: serde::de::DeserializeOwned + Default>(raw: String) -> T {
            serde_json::from_str(&raw).unwrap_or_default()
        }
        Ok(Self {
            id: r.get("id")?,
            name: r.get("name")?,
            platform: r.get("platform")?,
            version: r.get("version")?,
            active: list(r.get("active")?),
            pending: list(r.get("pending")?),
            granted: list(r.get("granted")?),
            changed: r.get("changed")?,
            last_seen: r.get("last_seen")?,
            address: r.get("address")?,
        })
    }

    pub fn has(&self, capability: &str) -> bool {
        self.active.iter().any(|c| c["id"] == capability)
    }
    fn action(&self, capability: &str, action: &str) -> bool {
        let caps = self.active.iter().filter(|c| c["id"] == capability);
        caps.flat_map(|c| c["actions"].as_array()).flatten().any(|a| a["name"] == action)
    }
    /// Stream open, or seen a moment ago.
    pub fn online(&self, app: &SharedApp) -> bool {
        app.companion.hub.conn(&self.id).is_some() || self.last_seen.is_some_and(|t| util::now() - t < GRACE_S)
    }
    pub fn view(&self, app: &SharedApp) -> Device {
        Device {
            id: self.id.clone(),
            name: self.name.clone(),
            agent: self.id.clone(),
            online: self.online(app),
            grants: ids(&self.active),
            manifest: json!({"name": self.name, "platform": self.platform, "version": self.version,
                "capabilities": self.active}),
        }
    }
}

pub fn insert(c: &Connection, id: &str, key_hash: &str, d: &Declaration, address: Option<&str>) -> Result<()> {
    let granted: BTreeSet<_> = ids(&d.capabilities).into_iter().collect();
    c.execute(
        "INSERT INTO companions (id, key_hash, name, platform, version, active, pending, granted, created_at, address)
         VALUES (?1,?2,?3,?4,?5,?6,'[]',?7,?8,?9)",
        params![
            id,
            key_hash,
            d.name,
            d.platform,
            d.version,
            json!(d.capabilities).to_string(),
            json!(granted).to_string(),
            util::now(),
            address
        ],
    )?;
    Ok(())
}

fn read(c: &Connection, id: &str) -> Result<Option<Row>> {
    Ok(c.query_row("SELECT * FROM companions WHERE id=?1 AND revoked_at IS NULL", [id], Row::read).optional()?)
}

pub fn get(app: &SharedApp, id: &str) -> Result<Option<Row>> {
    app.store.with(|c| read(c, id))
}

/// Devices that are not revoked, oldest first.
pub fn all(app: &SharedApp) -> Result<Vec<Row>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT * FROM companions WHERE revoked_at IS NULL ORDER BY created_at, id")?;
        let rows = q.query_map([], Row::read)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// The device a key belongs to. Only the hash of the key is looked up.
pub fn by_key(app: &SharedApp, key: &str) -> Result<Option<Row>> {
    let secret = key.strip_prefix("cwd_").unwrap_or_default();
    if secret.len() != 43 || !secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Ok(None);
    }
    let sql = "SELECT * FROM companions WHERE key_hash=?1 AND revoked_at IS NULL";
    app.store.with(|c| Ok(c.query_row(sql, [util::sha256_hex(key)], Row::read).optional()?))
}

pub fn has_action(app: &SharedApp, device: &str, capability: &str, action: &str) -> Result<bool> {
    Ok(get(app, device)?.is_some_and(|d| d.action(capability, action)))
}

/// Refreshes last-seen. False when the device was revoked.
pub fn touch(app: &SharedApp, id: &str) -> Result<bool> {
    app.store.with(|c| {
        let sql = "UPDATE companions SET last_seen=?2 WHERE id=?1 AND revoked_at IS NULL";
        Ok(c.execute(sql, params![id, util::now()])? > 0)
    })
}

fn by_id(caps: &[Value]) -> BTreeMap<String, &Value> {
    caps.iter().filter_map(|c| Some((c["id"].as_str()?.to_string(), c))).collect()
}

/// Stores a new declaration. Ids granted before become active, others wait for the owner. False when revoked.
pub fn hello(app: &SharedApp, who: &Caller, d: &Declaration, address: Option<&str>) -> Result<bool> {
    let changed = app.store.tx(|tx| {
        let Some(row) = read(tx, &who.agent)? else { return Ok(None) };
        let old: Vec<Value> = row.active.iter().chain(&row.pending).cloned().collect();
        let (old, new) = (by_id(&old), by_id(&d.capabilities));
        let changed =
            (old != new).then(|| json!({"old": old.keys().collect::<Vec<_>>(), "new": new.keys().collect::<Vec<_>>()}));
        let (active, pending): (Vec<_>, Vec<_>) =
            d.capabilities.iter().partition(|c| c["id"].as_str().is_some_and(|id| row.granted.contains(id)));
        tx.execute(
            "UPDATE companions SET name=?2, platform=?3, version=?4, active=?5, pending=?6, changed=changed OR ?7,
             last_seen=?8, address=COALESCE(?9, address) WHERE id=?1",
            params![
                row.id,
                d.name,
                d.platform,
                d.version,
                json!(active).to_string(),
                json!(pending).to_string(),
                changed.is_some(),
                util::now(),
                address
            ],
        )?;
        Ok(Some(changed))
    })?;
    let Some(changed) = changed else { return Ok(false) };
    if let Some(ids) = changed {
        let mut entry = audit::Entry::by(who, "companion", "companion_capabilities").target(&who.agent);
        entry.ref_ = ids.to_string();
        audit::record(app, entry);
        app.bus.emit(Event::Changed { topic: "connections" });
    }
    Ok(true)
}

/// Activates pending capabilities, all or none.
pub fn grant(app: &SharedApp, who: &Caller, device: &str, capabilities: &[String]) -> Result<Vec<String>> {
    let wanted: BTreeSet<String> = capabilities.iter().cloned().collect();
    let done = app.store.tx(|tx| {
        let mut row = read(tx, device)?.ok_or_else(unknown_device)?;
        let waiting: BTreeSet<_> = ids(&row.pending).into_iter().collect();
        if wanted.is_empty() || !wanted.is_subset(&waiting) {
            return Err(Error::invalid(
                "Name only capabilities listed under pending_capabilities for this companion; nothing was granted.",
            ));
        }
        let (now, later): (Vec<_>, Vec<_>) =
            row.pending.into_iter().partition(|c| c["id"].as_str().is_some_and(|id| wanted.contains(id)));
        row.active.extend(now);
        row.granted.extend(wanted.iter().cloned());
        tx.execute(
            "UPDATE companions SET active=?2, pending=?3, granted=?4 WHERE id=?1",
            params![device, json!(row.active).to_string(), json!(later).to_string(), json!(row.granted).to_string()],
        )?;
        Ok(())
    });
    let mut entry = audit::Entry::by(who, "companion", "companion_grant").target(audit_id(device));
    entry.ref_ = wanted.iter().filter(|id| super::manifest::slug(id)).cloned().collect::<Vec<_>>().join(",");
    if done.is_err() {
        entry = entry.outcome("refused", "not pending");
    }
    audit::record(app, entry);
    done?;
    app.bus.emit(Event::Changed { topic: "connections" });
    Ok(wanted.into_iter().collect())
}

pub fn unknown_device() -> Error {
    Error::not_found("No such companion; see companion_list for the ids.")
}

/// A companion id for the audit log, or nothing when a caller sent something else.
pub fn audit_id(id: &str) -> &str {
    let hex = id.strip_prefix("cmp_").unwrap_or_default();
    if hex.len() == 24 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { id } else { "" }
}

/// Kills the key and everything the device holds. False when it was gone already.
pub fn revoke(app: &SharedApp, who: &Caller, id: &str) -> Result<bool> {
    let open = app.store.tx(|tx| {
        let sql = "UPDATE companions SET revoked_at=?2 WHERE id=?1 AND revoked_at IS NULL";
        if tx.execute(sql, params![id, util::now()])? == 0 {
            return Ok(None);
        }
        let open = open_problems(tx, id)?;
        tx.execute("DELETE FROM companion_problems WHERE companion=?1", [id])?;
        sessions::release(tx, id)?;
        webhook::release(tx, id)?;
        Ok(Some(open))
    })?;
    let gone = open.is_some();
    if let Some(open) = open {
        app.companion.hub.revoke(id);
        app.companion.hub.set_routes(id, &[]);
        super::apps::unbind_device(app, id)?;
        for problem in open {
            notices::clear(app, &notice_key(id, &problem));
        }
        notices::clear(app, &notice_key(id, "update"));
        crate::core::targets::invalidate(app);
        app.bus.emit(Event::Changed { topic: "connections" });
    }
    let entry = audit::Entry::by(who, "companion", "companion_revoke").target(audit_id(id));
    audit::record(app, if gone { entry } else { entry.outcome("refused", "already disconnected") });
    Ok(gone)
}

pub fn notice_key(device: &str, problem: &str) -> String {
    format!("companion:{device}:{problem}")
}

/// Ids of the problems that are raised now, sorted.
pub fn problems(app: &SharedApp, device: &str) -> Result<Vec<String>> {
    app.store.with(|c| open_problems(c, device))
}

fn open_problems(c: &Connection, device: &str) -> Result<Vec<String>> {
    let mut q = c.prepare("SELECT problem FROM companion_problems WHERE companion=?1 AND open ORDER BY problem")?;
    let rows = q.query_map([device], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Opens the owner notice. `about` names the agent and conversation when known. `data.notify` is false when the
/// owner heard of the same problem less than 30 minutes ago. A revoked device has no problems any more.
pub fn raise(app: &SharedApp, device: &str, problem: &str, about: &str) -> Result<()> {
    let what = match problem {
        "capability_loop" => "stopped watching one of its local programs and keeps retrying",
        "hook_queue" => "received more local agent events than it could handle",
        "progress_post" => "could not report progress of a job",
        "reply_retry" => "could not hand over an answer from a local session",
        "result_post" => "could not deliver the result of a job",
        "local_prompt" => "did not confirm a message for a local session",
        "local_reply" => "sent an answer that could not be passed on yet",
        _ => "reported a problem",
    };
    let now = util::now();
    let notify = app.store.tx(|tx| {
        let sql = "SELECT 1 FROM companions WHERE id=?1 AND revoked_at IS NULL";
        if tx.query_row(sql, [device], |_| Ok(())).optional()?.is_none() {
            return Ok(None);
        }
        let sql = "SELECT notified_at FROM companion_problems WHERE companion=?1 AND problem=?2";
        let last: Option<f64> = tx.query_row(sql, [device, problem], |r| r.get(0)).optional()?;
        let notify = last.is_none_or(|t| now - t >= NOTICE_COOLDOWN_S);
        tx.execute(
            "INSERT INTO companion_problems VALUES (?1,?2,1,?3)
             ON CONFLICT DO UPDATE SET open=1, notified_at=CASE WHEN ?4 THEN excluded.notified_at ELSE notified_at END",
            params![device, problem, now, notify],
        )?;
        Ok(Some(notify))
    })?;
    let Some(notify) = notify else { return Ok(()) };
    let about = if about.is_empty() { String::new() } else { format!(" ({about})") };
    let text = format!("Companion {device} {what}{about}.");
    notices::raise(
        app,
        &notice_key(device, problem),
        &text,
        json!({"companion": device, "problem": problem, "notify": notify}),
    );
    Ok(())
}

pub fn clear(app: &SharedApp, device: &str, problem: &str) -> Result<()> {
    let sql = "UPDATE companion_problems SET open=0 WHERE companion=?1 AND problem=?2 AND open";
    if app.store.with(|c| Ok(c.execute(sql, [device, problem])?))? > 0 {
        notices::clear(app, &notice_key(device, problem));
    }
    Ok(())
}

/// Rows of `GET /api/companions`; `framed` for `switchboard_status`, which agents read.
pub fn overview(app: &SharedApp, framed: bool) -> Result<Vec<Value>> {
    all(app)?
        .iter()
        .map(|d| {
            let text = |s: &str| if framed { frame::string(&d.id, s) } else { s.to_string() };
            let mut row = json!({"id": d.id, "name": text(&d.name), "platform": text(&d.platform), "online": d.online(app),
                "last_seen": d.last_seen.map(util::iso), "capabilities": ids(&d.active)});
            add_unless_empty(&mut row, "problems", problems(app, &d.id)?.into());
            add_unless_empty(&mut row, "pending_capabilities", ids(&d.pending).into());
            Ok(row)
        })
        .collect()
}

/// `companion_list`: the full picture, with everything a device wrote framed.
pub fn list(app: &SharedApp) -> Result<Value> {
    let rows = all(app)?;
    let waiting = rows.iter().any(|d| !d.pending.is_empty());
    let companions = rows
        .iter()
        .map(|d| {
            let caps = |list: &[Value]| list.iter().map(|c| frame::capability(&d.id, c)).collect::<Result<Vec<_>>>();
            let mut row = json!({"id": d.id, "name": frame::string(&d.id, &d.name),
                "platform": frame::string(&d.id, &d.platform), "online": d.online(app),
                "last_seen": d.last_seen.map(util::iso), "version": frame::version(&d.id, &d.version),
                "capabilities": caps(&d.active)?, "capabilities_changed": d.changed,
                "webhook_routes": webhook::agents(app, &d.id)?});
            add_unless_empty(&mut row, "problems", problems(app, &d.id)?.into());
            add_unless_empty(&mut row, "pending_capabilities", caps(&d.pending)?.into());
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut out = json!({"companions": companions, "trust": "external"});
    if waiting {
        out["next_step"] = NEXT_STEP.into();
    }
    Ok(out)
}

pub const NEXT_STEP: &str = "A companion offers capabilities that nobody approved yet. Check pending_capabilities with \
     the owner, then call companion_grant.";

fn add_unless_empty(row: &mut Value, key: &str, list: Value) {
    if list.as_array().is_some_and(|l| !l.is_empty()) {
        row[key] = list;
    }
}
