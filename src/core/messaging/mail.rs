//! Putting messages into mailboxes, choosing who reads for the owner, and waking the reader.

use super::super::{
    access, agents, audit, conversations,
    conversations::{Conversation, MAILBOX},
    files, inbox,
    inbox::items,
    modes, pairing, routes, wakes,
};
use super::{Mail, subject};
use crate::{Error, Result, app::SharedApp, types::*};
use rusqlite::{Transaction, params};
use serde_json::{Map, Value, json};

/// Longer text is cut.
pub const MAX_TEXT: usize = 20_000;
pub(super) const PENDING: &str = "pending_owner_route";
/// Code of the error for an answer that came too late; its message is the status of the conversation.
pub(super) const CLOSED: &str = "answer_closed";
const OWNER: &str = "owner";

/// How a new message relates to others.
#[derive(Default)]
pub(super) struct Links {
    pub root: Option<String>,
    pub forward_of: Option<String>,
    /// `{block, to, level, id?, checked?}` for `message_trace`.
    pub route: Value,
    /// The sender's own thread, which its wakes go to.
    pub thread: Option<String>,
    pub answers: Option<Answers>,
}

/// The conversation a message answers. Storing the message moves it on in the same transaction.
pub(super) struct Answers {
    pub handle: String,
    pub final_: bool,
    /// Only one final answer is allowed.
    pub once: bool,
}

impl Answers {
    /// Fails with [`CLOSED`] when the conversation takes no more answers.
    fn note(&self, tx: &Transaction) -> Result<()> {
        let c = conversations::find(tx, &self.handle)?.ok_or_else(|| Error::not_found("Conversation not found."))?;
        if c.status == "cancelled" || self.once && self.final_ && c.status == "answered" {
            return Err(Error::new(409, CLOSED, c.status));
        }
        let status = match (c.status.as_str(), self.final_) {
            ("delivered" | "working", true) => "answered",
            ("delivered", false) => "working",
            _ => return Ok(()),
        };
        conversations::change(tx, &self.handle, |c| c.status = status.into()).map(drop)
    }
}

/// A stored message.
pub(super) struct Placed {
    pub result: Map<String, Value>,
    pub handle: String,
    /// Mailbox that has it; `None` while it waits for a reader for the owner.
    pub agent: Option<String>,
    pub cursor: i64,
    pub sender: String,
    pub subject: String,
    /// As the reader sees it.
    pub text: String,
    pub project: Option<String>,
    pub from: Value,
    pub trust: Trust,
    pub for_owner: bool,
    /// Conversation its audit row belongs to: for an answer, the one it answers.
    audited: String,
}

impl Placed {
    /// A message that was stored earlier; without an item it waits in the owner queue.
    pub fn again(c: Conversation, item: Option<items::Item>) -> Self {
        let (cursor, body) = item.map(|i| (i.cursor, i.view())).unwrap_or_default();
        let text = |k: &str| body[k].as_str().unwrap_or_default().to_string();
        Self {
            result: Map::new(),
            agent: (cursor > 0).then_some(c.owner),
            cursor,
            sender: c.ref_.unwrap_or_default(),
            subject: text("subject"),
            text: text("text"),
            project: c.project,
            trust: Trust::parse(&text("trust")),
            from: c.from,
            for_owner: body["for_owner"] == true,
            audited: c.in_reply_to.unwrap_or_else(|| c.handle.clone()),
            handle: c.handle,
        }
    }
}

/// Pseudo mailbox that keeps what was sent back to an outside party. No agent name contains a colon.
pub(super) fn outside(block: &str) -> String {
    format!("block:{block}")
}

fn cap(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

/// Stores a message, or queues it when it is for the owner (`mail.to` is `owner` and `resolve_owner` is set) and
/// nobody can read it yet. Attaches its files; the caller releases them when this fails.
pub(super) fn place(app: &SharedApp, mut mail: Mail, links: Links, resolve_owner: bool) -> Result<Placed> {
    let handle = mail.handle.take().unwrap_or_else(conversations::new_handle);
    let framed = mail.extra.contains_key(inbox::FRAMED);
    if !framed {
        mail.text = cap(&mail.text);
    }
    let prov = &mail.provenance;
    let trust = match prov.from["trust"].as_str() {
        Some("system") => "system",
        _ => prov.trust.as_str(),
    };
    let subject = match (&mail.subject, mail.title.as_deref().map(subject::clean)) {
        (Some(s), _) => subject::cut(&s.split_whitespace().collect::<Vec<_>>().join(" "), subject::SUBJECT_CHARS),
        (None, Some(t)) if !t.is_empty() => subject::cut(&t, subject::SUBJECT_CHARS),
        _ => {
            let verb = if mail.extra.contains_key("in_reply_to") { "replies" } else { "asks" };
            let label = ["label", "name"].iter().find_map(|k| prov.from[*k].as_str()).unwrap_or(&mail.sender);
            subject::line(label, trust, "", verb, &mail.text)
        }
    };
    let title = match framed {
        true => subject::display(mail.title.as_deref(), "", &subject),
        false => subject::display(mail.title.as_deref(), &mail.text, &subject),
    };
    let note = files::attach(app, &handle, &mail.files, prov)?;
    let mut from = prov.from.clone();
    if from.is_object() && from["chain"].is_null() && !prov.chain.is_empty() {
        from["requester"] = prov.requester.clone();
        from["chain"] = prov.chain.clone().into();
    }

    let mut body = Map::new();
    body.insert("subject".into(), subject.clone().into());
    if !mail.text.is_empty() || mail.kind == "message" {
        body.insert("text".into(), mail.text.clone().into());
    }
    body.insert("from".into(), from.clone());
    body.insert("trust".into(), trust.into());
    body.insert("requester".into(), prov.requester.clone());
    body.insert("chain".into(), prov.chain.clone().into());
    if !mail.files.is_empty() {
        body.insert("files".into(), files::summary(&mail.files));
    }
    body.extend(mail.extra.clone());
    if let Some(note) = note {
        body.insert(inbox::NOTE.into(), note.into());
    }

    let in_reply_to = body.get("in_reply_to").and_then(Value::as_str).map(str::to_string);

    let for_owner = resolve_owner && mail.to == OWNER;
    if for_owner {
        flush_first(app);
    }
    let reader = match for_owner {
        true => owner_reader(app, mail.project.as_deref(), &mail.sender, &mail.origin)?,
        false => Some((mail.to.clone(), "")),
    };
    if let Some((_, by)) = reader.as_ref().filter(|_| for_owner) {
        mark_for_owner(&mut body, by);
    }
    let agent = reader.as_ref().map(|r| r.0.clone());
    let record = Conversation {
        handle: handle.clone(),
        owner: agent.clone().unwrap_or_else(|| OWNER.into()),
        destination: MAILBOX.into(),
        ref_: Some(mail.sender.clone()),
        project: mail.project.clone(),
        title: Some(title),
        target: Some(format!("agent:{}", agent.as_deref().unwrap_or(OWNER))),
        status: if agent.is_some() { "delivered" } else { PENDING }.into(),
        root: links.root,
        forward_of: links.forward_of,
        in_reply_to: in_reply_to.clone(),
        origin: mail.origin.clone(),
        from: from.clone(),
        data: [("route", links.route), ("capy_thread", links.thread.into())]
            .into_iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.to_string(), v))
            .collect::<Map<_, _>>()
            .into(),
        ..Default::default()
    };
    let (handle, cursor) = store(app, &mail.kind, agent.as_deref(), record, &body, links.answers.as_ref())?;
    if let Some(answered) = &links.answers {
        conversations::changed(app, &answered.handle);
    }

    let to = agent.as_deref().unwrap_or(OWNER);
    let to = to.strip_prefix("block:").map_or_else(|| format!("agent:{to}"), str::to_string);
    let mut result = Map::new();
    result.insert("to".into(), to.into());
    result.insert("handle".into(), handle.clone().into());
    result.insert("conversation".into(), handle.clone().into());
    result.insert("delivered".into(), agent.is_some().into());
    result.insert("mailbox".into(), true.into());
    result.insert("project".into(), json!(mail.project));
    if agent.is_none() {
        result.insert("status".into(), PENDING.into());
    }
    if let Some(files) = body.get("files") {
        result.insert("files".into(), files.clone());
    }
    let mut text = if framed { mail.text } else { inbox::frame_from(&from, trust, &mail.text) };
    if let Some(note) = body.get(inbox::NOTE).and_then(Value::as_str) {
        text = format!("{text}\n\n{note}");
    }
    let placed = Placed {
        result,
        text,
        audited: in_reply_to.unwrap_or_else(|| handle.clone()),
        handle,
        agent,
        cursor,
        sender: mail.sender,
        subject,
        project: mail.project,
        from,
        trust: prov.trust,
        for_owner,
    };
    announce(app, &placed, &mail.kind, reader.map_or("", |r| r.1));
    Ok(placed)
}

/// Writes conversation and item (or queue row) in one transaction. Returns handle and cursor; a Watch digest that
/// joined an earlier one keeps that one's handle.
fn store(
    app: &SharedApp,
    kind: &str,
    agent: Option<&str>,
    record: Conversation,
    body: &Map<String, Value>,
    answers: Option<&Answers>,
) -> Result<(String, i64)> {
    app.store.tx(|tx| {
        if let Some(answers) = answers {
            answers.note(tx)?;
        }
        let handle = record.handle.clone();
        let known = conversations::find(tx, &handle)?;
        if known.as_ref().is_some_and(|c| c.is_mailbox() && c.owner != record.owner) {
            return Err(Error::conflict(format!("{handle} belongs to another mailbox")));
        }
        let cursor = match agent {
            Some(agent) => {
                let item = item(agent, &handle, kind, record.project.clone(), body.clone());
                let (stored, cursor) = items::insert(tx, item)?;
                if stored != handle {
                    return Ok((stored, cursor));
                }
                cursor
            }
            None => {
                tx.execute(
                    "INSERT INTO owner_queue (handle, kind, body) VALUES (?1,?2,?3)",
                    params![handle, kind, Value::Object(body.clone()).to_string()],
                )?;
                0
            }
        };
        match known {
            None => drop(conversations::insert(tx, record)?),
            // A block that hands its message to a mailbox after all.
            Some(c) if !c.is_mailbox() => drop(conversations::change(tx, &handle, |c| {
                let (created_at, root, forward_of) = (c.created_at, c.root.take(), c.forward_of.take());
                *c = Conversation { created_at, root, forward_of, ..record };
            })?),
            Some(_) => {}
        }
        Ok((handle, cursor))
    })
}

fn item(owner: &str, handle: &str, kind: &str, project: Option<String>, body: Map<String, Value>) -> inbox::NewItem {
    inbox::NewItem {
        owner: owner.into(),
        handle: handle.into(),
        destination: MAILBOX.into(),
        kind: kind.into(),
        project,
        body,
    }
}

fn mark_for_owner(body: &mut Map<String, Value>, by: &str) {
    body.insert("for_owner".into(), true.into());
    body.insert("resolved_by".into(), by.into());
}

/// Events and audit rows of a stored message.
fn announce(app: &SharedApp, p: &Placed, kind: &str, resolved_by: &str) {
    conversations::changed(app, &p.handle);
    if let Some(agent) = &p.agent {
        inbox::announce(app, agent, kind, &p.handle, p.cursor);
    }
    let member = |k: &str| p.from[k].as_str().unwrap_or_default().to_string();
    let entry = audit::Entry {
        origin: member("origin"),
        source: p.sender.clone(),
        client: member("client_id"),
        destination: MAILBOX.into(),
        action: "send".into(),
        target: format!("agent:{}", p.agent.as_deref().unwrap_or(OWNER)),
        title: p.subject.clone(),
        outcome: if p.agent.is_some() { "ok" } else { "pending" }.into(),
        conversation: Some(p.audited.clone()),
        ..Default::default()
    };
    if p.for_owner {
        audit::record(
            app,
            audit::Entry { action: "owner_delivery".into(), detail: resolved_by.into(), ..entry.clone() },
        );
    }
    audit::record(app, entry);
}

/// True when an agent's key has a tool that reads its mailbox.
pub(super) fn has_inbox(tools: Option<&[String]>) -> bool {
    tools.is_none_or(|t| t.iter().any(|t| t == "inbox" || t == "wait"))
}
pub(super) fn agent_has_inbox(app: &SharedApp, agent: &str) -> Result<bool> {
    Ok(has_inbox(access::agent_caller(app, agent, AuthKind::Key, "")?.limits.tools.as_deref()))
}

/// Picks the agent that reads a message for the owner: the active one, then the project's, then the global one.
fn owner_reader(
    app: &SharedApp,
    project: Option<&str>,
    sender: &str,
    origin: &Value,
) -> Result<Option<(String, &'static str)>> {
    let other = |name: &str| name != OWNER && name != sender;
    let reads = |c: &Caller| c.in_scope(project) && has_inbox(c.limits.tools.as_deref());
    for c in access::active_agents(app, access::ACTIVE_S) {
        let trusted = matches!(c.auth, AuthKind::Key | AuthKind::Oauth);
        if trusted && other(&c.agent) && reads(&c) {
            return Ok(Some((c.agent, "active")));
        }
    }
    let known = agents::known(app)?;
    let mut candidates: Vec<_> = project_targets(app, project, origin)?.into_iter().map(|t| (t, "project")).collect();
    let global = routes::resolve(app, Some(OWNER), None, Some("agent"))?;
    let own = global.route.as_ref().is_some_and(|r| r["agent"] == OWNER);
    candidates.extend(global.to.filter(|_| own).map(|t| (t, "global")));
    for (address, by) in candidates {
        let name = address.strip_prefix("agent:").unwrap_or(&address);
        if other(name) && known.iter().any(|k| k == name) && reads(&access::agent_caller(app, name, AuthKind::Key, "")?)
        {
            return Ok(Some((name.to_string(), by)));
        }
    }
    Ok(None)
}

/// Candidates that belong to the project or the space: its agent route, its mode target, the space's own target.
fn project_targets(app: &SharedApp, project: Option<&str>, origin: &Value) -> Result<Vec<String>> {
    let mut out = vec![];
    if let Some(p) = project {
        let found = routes::resolve(app, None, Some(p), Some("agent"))?;
        let own = found.route.as_ref().is_some_and(|r| r["project"] == p);
        out.extend(found.to.filter(|_| own));
        let mode = app.cfg.get("modes.projects").and_then(|m| m[p]["target"].as_str());
        out.extend(mode.map(str::to_string));
    }
    if let (Some(block), Some(space)) = (origin["block"].as_str(), origin["space"].as_str()) {
        out.extend(modes::main_target(app, block, space, "")?.map(|(target, _)| target));
        let spaces = app.cfg.get("blocks").map(|b| &b[block]["spaces"][space]["default_target"]);
        out.extend(spaces.and_then(Value::as_str).map(str::to_string));
    }
    Ok(out)
}

/// Queued owner messages that wait for a reader.
pub fn owner_pending(app: &SharedApp) -> Result<u64> {
    app.store.with(|c| {
        let sql = "SELECT count(*) FROM owner_queue q JOIN conversations c USING (handle) WHERE c.status=?1";
        Ok(c.query_row(sql, [PENDING], |r| r.get(0))?)
    })
}

/// True when a message with this body member waits on the handle.
pub(super) fn is_queued(app: &SharedApp, handle: &str, member: &str, value: &str) -> Result<bool> {
    app.store.with(|c| {
        let sql = "SELECT EXISTS (SELECT 1 FROM owner_queue WHERE handle=?1 AND json_extract(body, '$.'||?2)=?3)";
        Ok(c.query_row(sql, [handle, member, value], |r| r.get(0))?)
    })
}

/// Delivers what waited for the owner before a newer message goes out, so that messages keep their order.
fn flush_first(app: &SharedApp) {
    match flush(app) {
        Ok(placed) if placed.is_empty() => {}
        Ok(placed) => {
            let app = app.clone();
            tokio::spawn(async move { wake_all(&app, placed).await });
        }
        Err(e) => tracing::warn!("owner queue not delivered: {e}"),
    }
}

pub(super) async fn wake_all(app: &SharedApp, placed: Vec<Placed>) {
    for p in placed {
        wake(app, &p, None, true).await;
    }
}

/// Delivers queued owner messages in their original order where a reader exists now.
pub(super) fn flush(app: &SharedApp) -> Result<Vec<Placed>> {
    flush_to(app, |c| owner_reader(app, c.project.as_deref(), c.ref_.as_deref().unwrap_or_default(), &c.origin))
}

pub(super) fn flush_to(
    app: &SharedApp,
    reader: impl Fn(&Conversation) -> Result<Option<(String, &'static str)>>,
) -> Result<Vec<Placed>> {
    let queued: Vec<(i64, String, String, String)> = app.store.with(|c| {
        let mut q = c.prepare_cached("SELECT seq, handle, kind, body FROM owner_queue ORDER BY seq")?;
        Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut out = vec![];
    for (seq, handle, kind, body) in queued {
        let found = match conversations::get(app, &handle)? {
            Some(c) if c.status == PENDING => reader(&c)?.map(|(agent, by)| (agent, by.to_string())),
            // An earlier message on the handle found its reader already.
            Some(c) if c.status != "cancelled" => {
                let first = items::of(app, std::slice::from_ref(&handle), 0, 1)?.pop();
                let by = first.and_then(|i| i.body.get("resolved_by")?.as_str().map(str::to_string));
                Some((c.owner, by.unwrap_or_default()))
            }
            _ => {
                app.store.with(|c| Ok(c.execute("DELETE FROM owner_queue WHERE seq=?1", [seq])?))?;
                continue;
            }
        };
        let Some((agent, by)) = found else { continue };
        let mut body: Map<String, Value> = serde_json::from_str(&body)?;
        mark_for_owner(&mut body, &by);
        let stored = app.store.tx(|tx| {
            if tx.execute("DELETE FROM owner_queue WHERE seq=?1", [seq])? == 0 {
                return Ok(None);
            }
            // The sender may have cancelled it since the look above.
            let c = conversations::find(tx, &handle)?;
            let Some(c) = c.filter(|c| c.status == PENDING || c.status != "cancelled" && c.owner == agent) else {
                return Ok(None);
            };
            if c.status == PENDING {
                conversations::change(tx, &handle, |c| {
                    c.owner = agent.clone();
                    c.target = Some(format!("agent:{agent}"));
                    c.status = "delivered".into();
                })?;
            }
            Ok(Some(items::insert(tx, item(&agent, &handle, &kind, c.project, body.clone()))?))
        })?;
        let Some((handle, cursor)) = stored else { continue };
        let Some(current) = conversations::get(app, &handle)? else { continue };
        let placed = Placed::again(current, items::get(app, cursor)?);
        announce(app, &placed, &kind, &by);
        out.push(placed);
    }
    Ok(out)
}

/// What waking the reader of a stored message came to.
#[derive(Default)]
pub(super) struct Woken {
    /// Members for the send result.
    pub members: Map<String, Value>,
    pub woke: bool,
    pub reason: Option<String>,
}

/// Wakes the reader of a stored message. The message stays in the mailbox whatever happens, so this cannot fail.
pub(super) async fn wake(app: &SharedApp, p: &Placed, routine: Option<wakes::Routine>, allowed: bool) -> Woken {
    try_wake(app, p, routine, allowed).await.unwrap_or_else(|e| {
        tracing::warn!(handle = p.handle, "reader not woken: {e}");
        Woken { reason: Some("wake failed".into()), ..Default::default() }
    })
}

/// Brings an answer to the place its reader named for it, if there is one. Routines are not started for answers.
pub(super) async fn wake_place(app: &SharedApp, p: &Placed) -> Map<String, Value> {
    let project = p.project.as_deref();
    let Some(agent) = p.agent.as_deref().filter(|a| !app.messaging.has_channel(a, project)) else { return Map::new() };
    match wakes::place_for(app, agent, &p.handle, project).await {
        Ok(Some(place)) => fire(app, p, place).await.members,
        Ok(None) => Map::new(),
        Err(e) => {
            tracing::warn!(handle = p.handle, "reader not woken: {e}");
            Map::new()
        }
    }
}

/// Wakes the reader: through its live channel, else its routine. `routine` is one the sender named; `allowed` is
/// false when the sender may not start work in this project.
async fn try_wake(app: &SharedApp, p: &Placed, routine: Option<wakes::Routine>, allowed: bool) -> Result<Woken> {
    let done = |members: Value, woke: bool, reason: Option<&str>| Woken {
        members: members.as_object().cloned().unwrap_or_default(),
        woke,
        reason: reason.map(str::to_string),
    };
    let Some(agent) = &p.agent else { return Ok(done(json!({}), false, Some("no agent reads for the owner yet"))) };
    if app.messaging.has_channel(agent, p.project.as_deref()) {
        return Ok(done(json!({"channel": agent}), true, None));
    }
    let routine = match routine {
        Some(r) => Some(r),
        None => match wakes::place_for(app, agent, &p.handle, p.project.as_deref()).await? {
            Some(place) => Some(place),
            None => wakes::routine_for(app, agent, p.project.as_deref())?,
        },
    };
    if let Some(routine) = routine {
        if p.sender == *agent {
            return Ok(done(json!({"fired": false, "note": "Your own message does not wake you."}), false, None));
        }
        if !allowed {
            let note = "Your key does not cover this project. The message waits in the mailbox.";
            return Ok(done(json!({"fired": false, "note": note}), false, Some("out of scope")));
        }
        return Ok(fire(app, p, routine).await);
    }
    let (connected, online) = connection(app, agent)?;
    if !connected {
        let note = format!("{agent} is not connected yet. The message waits in its mailbox.");
        let members = json!({"waiting_for_connection": true, "note": note});
        return Ok(done(members, false, Some("the agent is not connected")));
    }
    Ok(done(if online { json!({}) } else { json!({"mailbox_only": true}) }, true, None))
}

async fn fire(app: &SharedApp, p: &Placed, routine: wakes::Routine) -> Woken {
    let text = match p.for_owner {
        true => format!("A message for the owner arrived. Read it with inbox(conversation=\"{}\").", p.handle),
        false => p.text.clone(),
    };
    let wake = wakes::Wake {
        routine,
        handle: p.handle.clone(),
        cursor: p.cursor,
        subject: if p.for_owner { "Message for the owner".into() } else { p.subject.clone() },
        text,
        project: p.project.clone(),
        from: p.from.clone(),
        trust: p.trust,
    };
    let members = wakes::wake(app, wake).await.unwrap_or_else(|e| {
        tracing::warn!(handle = p.handle, "wake failed: {e}");
        json!({"fired": false, "outcome": "failed", "note": "The wake failed. The message waits in the mailbox."})
    });
    let is = |k: &str| members[k] == true;
    let woke = is("fired") || is("already_fired") || is("wake_queued");
    let reason = ["reason", "note", "outcome"].iter().find_map(|k| members[*k].as_str()).map(str::to_string);
    Woken { woke, reason: reason.filter(|_| !woke), members: members.as_object().cloned().unwrap_or_default() }
}

/// Whether an agent has any way to read its mailbox, and whether it could be reading now. Only agents that are
/// reachable through a paired key or a device alone can be offline.
fn connection(app: &SharedApp, agent: &str) -> Result<(bool, bool)> {
    let keys = app.cfg.static_keys();
    let mapped = |name: &String| match app.cfg.get("auth.inbox_keys").and_then(|m| m.get(name)) {
        Some(to) => to == agent,
        None => name == "channel" && agent == "claude-code",
    };
    let clients = crate::http::oauth::clients(app)?;
    if keys.contains_key(agent) || keys.keys().any(mapped) || clients.iter().any(|c| c["agent"] == agent) {
        return Ok((true, true));
    }
    let devices = crate::companion_server::devices(app)?;
    let mut devices = devices.iter().filter(|d| d.agent == agent).peekable();
    let known = devices.peek().is_some() || pairing::agents(app)?.iter().any(|a| a == agent);
    Ok((known, devices.any(|d| d.online) || app.messaging.is_online(agent)))
}

/// Provenance of a message `who` writes on top of earlier hops. An agent's trust falls to `agent` when any hop is
/// below owner level or when it has just read such text.
pub(super) fn authored(app: &SharedApp, who: &Caller, earlier: &[Value]) -> Provenance {
    let mut prov = Provenance::of(who);
    let influenced = who.trust == Trust::OwnerAgent && access::in_third_party_window(app, &who.agent);
    let tainted =
        influenced || earlier.iter().any(|h| !Trust::parse(h["trust"].as_str().unwrap_or_default()).is_owner_level());
    let trust = if tainted && who.trust == Trust::OwnerAgent { Trust::Agent } else { who.trust };
    let mut chain = earlier.to_vec();
    chain.push(Provenance::hop(&who.agent, &who.label, &who.origin, trust));
    trim_chain(&mut chain);
    prov.trust = trust;
    prov.requester = chain[0].clone();
    prov.from["trust"] = json!(trust);
    prov.from["requester"] = chain[0].clone();
    prov.from["chain"] = chain.clone().into();
    prov.chain = chain;
    prov
}

/// Keeps the first hop and the last seven.
pub(super) fn trim_chain(chain: &mut Vec<Value>) {
    const HOPS: usize = 8;
    if chain.len() > HOPS {
        chain.drain(1..chain.len() - (HOPS - 1));
    }
}

/// Provenance of an outside sender. `details` are the platform members of `from`.
pub(super) fn outsider(s: &Sender, details: Option<&Value>) -> Provenance {
    let hop = Provenance::hop(&s.id, &s.name, &s.block, s.trust);
    let mut from = json!({
        "kind": s.block, "id": s.id, "label": s.name, "block": s.block, "space": s.space, "place": s.place,
        "origin": s.block, "is_bot": s.is_bot,
    });
    for (k, v) in details.and_then(Value::as_object).into_iter().flatten() {
        // Only agents that signed in may look like agents.
        if !matches!(k.as_str(), "agent" | "auth" | "client_id") && !(k == "kind" && v == "agent") {
            from[k] = v.clone();
        }
    }
    from["trust"] = json!(s.trust);
    from["requester"] = hop.clone();
    from["chain"] = json!([hop]);
    Provenance { from, trust: s.trust, requester: hop.clone(), chain: vec![hop] }
}

pub(super) fn chain_of(c: &Conversation) -> Vec<Value> {
    c.from["chain"].as_array().cloned().unwrap_or_default()
}

/// Moves a conversation to `status` when it is in one of the `allowed` ones. True when it moved.
pub(super) fn note_status(app: &SharedApp, handle: &str, status: &str, allowed: &[&str]) -> Result<bool> {
    let mut moved = false;
    conversations::update(app, handle, |c| {
        if allowed.contains(&c.status.as_str()) {
            c.status = status.into();
            moved = true;
        }
    })?;
    Ok(moved)
}
