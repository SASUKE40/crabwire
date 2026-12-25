//! Handing a message to its target, and trying again when that failed.

use super::{Directory, ledger, notices, ports, reason, route};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        audit,
        conversations::{self, Conversation},
        files,
        messaging::Inbound,
        modes, wakes,
    },
    types::*,
    util,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const RETRY_S: f64 = 60.0;
const GIVE_UP_S: f64 = 6.0 * 3600.0;

/// How the target was chosen; a retry goes ahead only if the same choice would be made again.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Recheck {
    pub level: String,
    pub project: Option<String>,
    /// Where the target led; a project may get another route.
    pub routed: String,
}

/// What has to be done again: starting work, or passing a message on to work in progress.
const INBOUND: &str = "inbound";
const FOLLOW_UP: &str = "follow_up";

#[derive(Serialize, Deserialize)]
struct Stored {
    recheck: Recheck,
    sender: Value,
    to: String,
    project: Option<String>,
    subject: String,
    text: String,
    title: Option<String>,
    origin: Value,
    files: Value,
    extra: Map<String, Value>,
}

impl Stored {
    fn new(m: &Inbound, recheck: Recheck) -> Self {
        let s = &m.sender;
        Self {
            recheck,
            sender: json!({"id": s.id, "name": s.name, "block": s.block, "space": s.space, "place": s.place,
                           "trust": s.trust, "is_bot": s.is_bot}),
            to: m.to.clone(),
            project: m.project.clone(),
            subject: m.subject.clone(),
            text: m.text.clone(),
            title: m.title.clone(),
            origin: m.origin.clone(),
            files: files::summary(&m.files),
            extra: m.extra.clone(),
        }
    }

    fn sender(&self) -> Sender {
        let text = |key: &str| self.sender[key].as_str().unwrap_or_default().to_string();
        Sender {
            id: text("id"),
            name: text("name"),
            block: text("block"),
            space: text("space"),
            place: text("place"),
            trust: Trust::parse(&text("trust")),
            is_bot: self.sender["is_bot"] == true,
        }
    }

    fn inbound(&self, handle: &str) -> Inbound {
        let file = |f: &Value| {
            let text = |key: &str| f[key].as_str().unwrap_or_default().to_string();
            files::FileRef {
                id: text("id"),
                name: text("name"),
                path: text("path"),
                size: f["size"].as_u64().unwrap_or_default(),
                sha256: text("sha256"),
                media_type: f["media_type"].as_str().map(str::to_string),
            }
        };
        Inbound {
            sender: self.sender(),
            to: self.to.clone(),
            project: self.project.clone(),
            subject: self.subject.clone(),
            text: self.text.clone(),
            title: self.title.clone(),
            origin: self.origin.clone(),
            handle: Some(handle.into()),
            files: self.files.as_array().into_iter().flatten().map(file).collect(),
            extra: self.extra.clone(),
        }
    }
}

fn notice_key(block: &str, space: &str) -> String {
    format!("chat_delivery:{block}:{space}")
}

/// Hands a message to its target. A failure is kept for a retry and is no error here: the message was accepted.
pub async fn dispatch(app: &SharedApp, message: Inbound, recheck: Recheck) -> Result<Value> {
    let handle = message.handle.clone().unwrap_or_default();
    let stored = Stored::new(&message, recheck);
    match ports::inbound(app, message).await {
        Ok(sent) => {
            routed(app, &stored, &handle);
            Ok(sent)
        }
        Err(e) if undelivered(app, &stored, &handle, INBOUND, &e)? => Ok(json!({"handle": handle, "queued": true})),
        Err(_) => Ok(json!({"handle": handle, "outcome": "ambiguous"})),
    }
}

/// Passes a message on to open work, and keeps it after a failure as [`dispatch`] does. False when that work takes no
/// follow-ups. Answers go to the place of the message only once the work has taken it.
pub async fn follow_up(app: &SharedApp, open: &Conversation, message: &Inbound, recheck: Recheck) -> Result<bool> {
    let done = ports::follow_up(app, open, &message.text, &message.files).await;
    if matches!(done, Ok(false)) {
        return Ok(false);
    }
    let stored = Stored::new(message, recheck);
    match done {
        Ok(_) => {
            ports::set_origin(app, &open.handle, message.origin.clone())?;
            routed(app, &stored, &open.handle);
        }
        Err(e) => {
            undelivered(app, &stored, &open.handle, FOLLOW_UP, &e)?;
        }
    }
    Ok(true)
}

/// Records a failure and keeps the message for a retry. False when it may have arrived: the other side may have acted,
/// and trying again could do the work twice.
fn undelivered(app: &SharedApp, stored: &Stored, handle: &str, kind: &str, e: &Error) -> Result<bool> {
    if e.code == "ambiguous" {
        failed(app, stored, handle, "ambiguous", e.code);
        return Ok(false);
    }
    failed(app, stored, handle, "queued", e.code);
    let payload = serde_json::to_string(stored)?;
    let now = util::now();
    app.store.with(|c| {
        let sql = "INSERT INTO chat_retries (handle, kind, payload, first_at, next_at) VALUES (?1,?2,?3,?4,?5)";
        Ok(c.execute(sql, params![handle, kind, payload, now, now + RETRY_S])?)
    })?;
    Ok(true)
}

fn entry(stored: &Stored, handle: &str, outcome: &str, detail: &str) -> audit::Entry {
    let sender = stored.sender();
    audit::Entry {
        origin: sender.block.clone(),
        source: sender.id,
        destination: stored.to.split(':').next().unwrap_or_default().into(),
        action: "routed".into(),
        target: stored.to.clone(),
        outcome: outcome.into(),
        detail: detail.into(),
        conversation: Some(handle.into()),
        ..Default::default()
    }
}

fn routed(app: &SharedApp, stored: &Stored, handle: &str) {
    let sender = stored.sender();
    notices::clear(app, &notice_key(&sender.block, &sender.space));
    notices::clear(app, &format!("chat_target:{}:{}:{}", sender.block, sender.space, text(&stored.origin, "channel")));
    audit::record(app, entry(stored, handle, "ok", ""));
}

fn failed(app: &SharedApp, stored: &Stored, handle: &str, outcome: &str, code: &str) {
    let sender = stored.sender();
    let what = format!("A chat message from {} could not be passed on to its target.", sender.space);
    let data = json!({"block": sender.block, "space": sender.space, "conversation": handle});
    notices::raise(app, &notice_key(&sender.block, &sender.space), &what, data);
    audit::record(app, entry(stored, handle, outcome, code));
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Tries failed messages and failed wakes of chat conversations again.
pub async fn retry(app: &SharedApp) -> Result<()> {
    retry_at(app, util::now()).await?;
    let since = util::now() - GIVE_UP_S;
    let known = "SELECT 1 FROM chat_handles WHERE handle=?1 AND at>?2";
    for handle in wakes::failed_handles(app)? {
        if app.store.with(|c| Ok(c.prepare_cached(known)?.exists(params![handle, since])?))?
            && let Err(e) = wakes::retry(app, &handle).await
        {
            tracing::warn!(handle, "waking again: {e}");
        }
    }
    Ok(())
}

struct Waiting {
    id: i64,
    handle: String,
    kind: String,
    payload: String,
    first_at: f64,
    next_at: f64,
}

pub(super) async fn retry_at(app: &SharedApp, now: f64) -> Result<()> {
    let rows: Vec<Waiting> = app.store.with(|c| {
        let mut q = c.prepare("SELECT * FROM chat_retries ORDER BY first_at, id")?;
        let read = |r: &rusqlite::Row| {
            Ok(Waiting {
                id: r.get("id")?,
                handle: r.get("handle")?,
                kind: r.get("kind")?,
                payload: r.get("payload")?,
                first_at: r.get("first_at")?,
                next_at: r.get("next_at")?,
            })
        };
        Ok(q.query_map([], read)?.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut held = HashSet::new();
    for row in rows {
        // Messages of one conversation keep their order, so a later one waits for those before it.
        if row.next_at > now || held.contains(&row.handle) {
            held.insert(row.handle);
            continue;
        }
        let mut stored: Stored = serde_json::from_str(&row.payload)?;
        let done = if !unchanged(app, &stored).await? {
            drop_with(app, &stored, reason::ROUTE_CHANGED)?;
            true
        } else {
            match send_again(app, &mut stored, &row).await {
                Ok(handle) => {
                    routed(app, &stored, &handle);
                    true
                }
                Err(e) if e.code == "ambiguous" => {
                    failed(app, &stored, &row.handle, "ambiguous", e.code);
                    true
                }
                Err(e) if now - row.first_at >= GIVE_UP_S => {
                    failed(app, &stored, &row.handle, "failed", e.code);
                    drop_with(app, &stored, reason::FAILED)?;
                    true
                }
                Err(_) => false,
            }
        };
        app.store.with(|c| {
            Ok(match done {
                true => c.execute("DELETE FROM chat_retries WHERE id=?1", [row.id])?,
                false => c.execute("UPDATE chat_retries SET next_at=?2 WHERE id=?1", params![row.id, now + RETRY_S])?,
            })
        })?;
        if !done {
            held.insert(row.handle);
        }
    }
    Ok(())
}

/// Returns the conversation the message went to: its own, or a new one when the work it was meant for is over.
async fn send_again(app: &SharedApp, stored: &mut Stored, row: &Waiting) -> Result<String> {
    if row.kind == FOLLOW_UP {
        let message = stored.inbound(&row.handle);
        if let Some(open) = ports::conversation(app, &row.handle)?.filter(|c| !wakes::is_finished(&c.status))
            && ports::follow_up(app, &open, &message.text, &message.files).await?
        {
            ports::set_origin(app, &row.handle, message.origin)?;
            return Ok(row.handle.clone());
        }
        let handle = conversations::new_handle();
        stored.origin["handle"] = handle.as_str().into();
        ports::inbound(app, stored.inbound(&handle)).await?;
        let at = |key: &str| text(&stored.origin, key);
        ledger::note_handle(app, &handle, at("block"), at("space"), at("channel"), at("root"))?;
        ledger::set_rolling(app, &route::rolling_key(&stored.origin, &stored.recheck.routed), &handle)?;
        return Ok(handle);
    }
    // A limited wake that starts late is limited by the rules of now, and for its full time.
    if stored.origin["mode"].is_string()
        && let Some((agent, _)) = modes::restriction(app, &row.handle)?
    {
        let mode = Place::of(&stored.origin).mode(app, text(&stored.origin, "block"))?;
        modes::restrict(app, &agent, &row.handle, &mode)?;
    }
    ports::inbound(app, stored.inbound(&row.handle)).await?;
    Ok(row.handle.clone())
}

fn drop_with(app: &SharedApp, stored: &Stored, why: &str) -> Result<()> {
    let sender = stored.sender();
    let channel = (stored.origin["chat_kind"] != "dm").then(|| text(&stored.origin, "channel"));
    ledger::count_drop(app, &sender.block, &sender.space, channel, why)
}

/// True when the message would still go from the same kind of sender to the same target.
async fn unchanged(app: &SharedApp, stored: &Stored) -> Result<bool> {
    let (origin, sender) = (&stored.origin, stored.sender());
    let Some(cfg) = super::block_cfg(app, &sender.block) else { return Ok(false) };
    let Some(space) = super::space_settings(app, &sender.block, &sender.space) else { return Ok(false) };
    let owner = space.owner_ids.iter().any(|id| id == text(origin, "user"));
    if owner != (sender.trust == Trust::Owner) {
        return Ok(false);
    }
    let dir = Directory::load(app, &cfg).await?;
    let Some(target) = dir.lookup(&stored.to) else { return Ok(false) };
    if super::destination(target) != stored.recheck.routed {
        return Ok(false);
    }
    let place = Place::of(origin);
    if !owner && !(place.visible(app, &sender)? && ports::allows(app, &sender, &super::target_resources(target, None))?)
    {
        return Ok(false);
    }
    if let Some(mode) = origin["mode"].as_str() {
        let now = place.mode(app, &sender.block)?;
        if now.mode != mode || now.project.as_deref() != origin["project"].as_str() {
            return Ok(false);
        }
        let channel = text(origin, "channel");
        return Ok(stored.recheck.level == "explicit"
            || route::mode_target(app, &dir, &now, [&sender.block, &sender.space, channel])?
                .is_ok_and(|t| t.address == target.address));
    }
    let names: Vec<&str> = place.names.iter().map(String::as_str).collect();
    let project = super::mapped_project(&space, &names);
    if project != stored.recheck.project {
        return Ok(false);
    }
    if !matches!(stored.recheck.level.as_str(), "chat" | "space" | "project" | "instance") {
        return Ok(true);
    }
    let now = route::standing(app, &cfg, &dir, &space, text(origin, "channel"), project.as_deref())?;
    Ok(matches!(now, route::Pick::Found(t, _) if t.address == target.address))
}

/// The chat an origin points to, looked at again under the settings of now.
pub(super) struct Place {
    space: String,
    channel: String,
    parent: Option<String>,
    name: Option<String>,
    names: Vec<String>,
}

impl Place {
    pub fn of(origin: &Value) -> Self {
        let own = |key: &str| origin[key].as_str().map(str::to_string);
        let (channel, parent) = (text(origin, "channel").to_string(), own("parent_channel"));
        let name = own("channel_name").filter(|_| origin["chat_kind"] != "dm");
        let names = super::place_names(&channel, text(origin, "scope"), parent.as_deref(), name.as_deref());
        Self { space: text(origin, "space").into(), channel, parent, name, names }
    }

    pub fn resources(&self) -> Vec<String> {
        super::channel_resources(&self.space, &self.channel, self.parent.as_deref(), self.name.as_deref())
    }

    pub fn visible(&self, app: &SharedApp, sender: &Sender) -> Result<bool> {
        ports::allows(app, sender, &self.resources())
    }

    pub fn mode(&self, app: &SharedApp, block: &str) -> Result<modes::Mode> {
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let project = super::channel_project(app, block, &self.space, &names);
        modes::effective(app, block, &self.space, &names, project.as_deref())
    }
}
