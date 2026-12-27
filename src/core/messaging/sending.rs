//! `send` and its relatives: resolving the target, checks, forwarding, and work from outside senders.

use super::super::{
    agents, audit, claims, conversations, conversations::Conversation, files, files::FileRef, inbox, inbox::items,
    memory, projects, routes, targets, targets::Address, wakes,
};
use super::{Inbound, Mail, mail, mail::Links, subject, turns};
use crate::{Error, Result, app::SharedApp, blocks::Outgoing, types::*};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const HANDOFF_CHARS: usize = 600;

#[derive(Deserialize)]
pub(super) struct SendArgs {
    pub task: String,
    pub to: Option<String>,
    pub project: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub files: Vec<Value>,
    pub new_conversation: Option<bool>,
    #[serde(default)]
    pub wait_s: f64,
    pub forward: Option<String>,
    pub memory: Option<String>,
    pub in_reply_to: Option<String>,
    pub capy_thread: Option<String>,
}

/// Where a message goes, once decided.
#[derive(Debug)]
pub(super) struct Destination {
    pub address: Address,
    /// For `message_trace`.
    pub route: Value,
    pub defaults: Value,
}

impl Destination {
    pub fn explicit(address: Address) -> Self {
        let route = json!({"block": block_of(&address), "to": address.text(), "level": "explicit"});
        Self { address, route, defaults: Value::Null }
    }
}

fn block_of(address: &Address) -> &str {
    match address {
        Address::Block { block, .. } => block,
        _ => "agent",
    }
}

/// What is sent, after all checks.
pub(super) struct Draft {
    pub text: String,
    pub subject: Option<String>,
    pub title: Option<String>,
    pub project: Option<String>,
    pub repos: Vec<String>,
    pub files: Vec<FileRef>,
    pub new_conversation: Option<bool>,
    pub provenance: Provenance,
    pub sender: String,
    pub origin: Value,
    pub handle: Option<String>,
    pub extra: Map<String, Value>,
    pub forwarded: Option<Conversation>,
    pub thread: Option<String>,
}

/// A stored or started message.
#[derive(Debug)]
pub(super) struct Sent {
    pub result: Map<String, Value>,
    pub handle: String,
    pub mailbox: bool,
    /// Wake members, which follow `memory_saved` in the result.
    pub wake: Map<String, Value>,
    pub woke: bool,
    pub reason: Option<String>,
}

pub(super) async fn send(app: &SharedApp, who: &Caller, a: SendArgs) -> Result<Value> {
    let to = a.to.clone().unwrap_or_default();
    let sent = checked_send(app, who, a).await;
    if let Err(e) = &sent
        && e.status == 403
    {
        audit::record(app, audit::Entry::by(who, "agent", "send_refused").target(to).outcome("refused", &e.message));
    }
    sent
}

/// What `send` decides before its checks.
struct Plan {
    original: Option<Conversation>,
    project: Option<String>,
    dest: Destination,
}

async fn plan(app: &SharedApp, who: &Caller, a: &SendArgs) -> Result<Plan> {
    let original = a.forward.as_deref().map(|h| forwardable(app, who, h)).transpose()?;
    let asked = a.project.as_deref().filter(|p| !p.trim().is_empty());
    let mut project = asked.map(|p| project_for(app, who, p)).transpose()?;
    if let Some(c) = &original {
        project = project.or_else(|| c.project.clone());
        if c.origin["bounded"] == true && project != c.project {
            return Err(Error::forbidden(format!(
                "this conversation is bounded to {}",
                c.project.as_deref().unwrap_or("general")
            )));
        }
    }
    let to = a.to.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let dest = destination(app, who, to, &mut project).await?;
    Ok(Plan { original, project, dest })
}

/// Name of the block that `send` would hand work with these arguments to.
pub async fn block_for(app: &SharedApp, who: &Caller, args: &Value) -> Option<String> {
    let a = crate::types::args(args.clone()).ok()?;
    match plan(app, who, &a).await.ok()?.dest.address {
        Address::Block { block, .. } => Some(block),
        _ => None,
    }
}

async fn checked_send(app: &SharedApp, who: &Caller, a: SendArgs) -> Result<Value> {
    if a.task.trim().is_empty() {
        return Err(Error::invalid("text is empty"));
    }
    if a.in_reply_to.is_some() {
        return Err(Error::invalid("use reply to answer a conversation"));
    }
    let Plan { original, project, dest } = plan(app, who, &a).await?;
    check(app, who, &dest.address, project.as_deref()).await?;
    let repos = linked_repos(app, project.as_deref(), &a.repos)?;
    let thread = own_thread(app, who, a.capy_thread.as_deref())?;

    let files = files::prepare(app, who, &a.files)?;
    let draft = Draft {
        text: a.task.clone(),
        subject: None,
        title: a.title,
        project: project.clone(),
        repos,
        files: files.clone(),
        new_conversation: a.new_conversation,
        provenance: mail::authored(app, who, &original.as_ref().map(mail::chain_of).unwrap_or_default()),
        sender: who.agent.clone(),
        origin: Value::Null,
        handle: None,
        extra: Map::new(),
        forwarded: original,
        thread: thread.clone(),
    };
    let sent = match dispatch(app, who, dest, draft).await {
        Ok(sent) => sent,
        Err(e) => {
            files::release(app, &files);
            return Err(e);
        }
    };
    let mut result = sent.result;
    save_memory(app, who, &sent.handle, project.as_deref(), a.memory.as_deref(), &a.task, &mut result);
    result.extend(sent.wake);
    if let Some(t) = thread {
        result.insert("capy_thread".into(), t.into());
    }
    if a.wait_s > 0.0 && !sent.mailbox {
        let (_, max) = inbox::wait_limits(app, &who.agent);
        let mut waited = inbox::wait_for(app, who, &sent.handle, a.wait_s.min(max)).await?;
        result.insert("replies".into(), waited["items"].take());
        result.insert("cursor".into(), waited["cursor"].take());
        result.insert("timed_out".into(), waited["timed_out"].take());
    }
    Ok(result.into())
}

/// The decision of [`send`] without its effects.
pub(super) async fn preview(app: &SharedApp, who: &Caller, a: SendArgs) -> Result<Value> {
    if a.task.trim().is_empty() {
        return Err(Error::invalid("text is empty"));
    }
    let asked = a.project.as_deref().filter(|p| !p.trim().is_empty());
    let mut project = asked.map(|p| project_for(app, who, p)).transpose()?;
    let to = a.to.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let dest = destination(app, who, to, &mut project).await?;
    check(app, who, &dest.address, project.as_deref()).await?;
    let address = match routine(app, &dest.address)? {
        Some(r) => wakes::routine_in_project(app, &r.address(), project.as_deref())?.unwrap_or(r).address(),
        None => dest.address.text(),
    };
    let block = match &dest.address {
        Address::Block { block, .. } => app.block(block)?.cfg().name.clone(),
        Address::Project { slug } => return Err(Error::invalid(format!("project '{slug}' has no route"))),
        _ => "agent".into(),
    };
    Ok(json!({
        "to": address, "block": block, "project": project, "route": dest.route["level"], "mode": dest.defaults["mode"],
    }))
}

/// Saves a handoff and notes it in the result. The message is out already, so a failure is only logged.
pub(super) fn save_memory(
    app: &SharedApp,
    who: &Caller,
    handle: &str,
    project: Option<&str>,
    memory: Option<&str>,
    fallback: &str,
    result: &mut Map<String, Value>,
) {
    let fallback: String = fallback.chars().take(HANDOFF_CHARS).collect();
    match memory::save_handoff(app, who, handle, project, memory, &fallback) {
        Ok(Some(saved)) => drop(result.insert("memory_saved".into(), saved)),
        Ok(None) => {}
        Err(e) => tracing::warn!(handle, "handoff not saved: {e}"),
    }
}

/// A project the caller may use. One it may not see reads the same as a missing one.
fn project_for(app: &SharedApp, who: &Caller, name: &str) -> Result<String> {
    let slug = projects::require(app, name)?;
    if !who.in_scope(Some(&slug)) {
        return Err(Error::forbidden("This key has no access to that project."));
    }
    if !who.owner && !projects::visible(app, who, &slug)? {
        return Err(Error::not_found(format!(
            "no project '{slug}'; see project_list, or create it with project_create"
        )));
    }
    Ok(slug)
}

/// Decides where a message goes. A project named inside `to` is stored in `project`.
async fn destination(
    app: &SharedApp,
    who: &Caller,
    to: Option<&str>,
    project: &mut Option<String>,
) -> Result<Destination> {
    if let Some(to) = to {
        let address = targets::resolve(app, who, to).await?;
        let named = match &address {
            Address::Agent { project: Some(p), .. } => Some(p),
            Address::Project { slug } => Some(slug),
            _ => None,
        };
        if let Some(named) = named {
            let slug = project_for(app, who, named)?;
            match project {
                Some(p) if *p != slug => {
                    return Err(Error::invalid(format!("to names project '{slug}', but project is '{p}'")));
                }
                _ => *project = Some(slug),
            }
        }
        if !matches!(address, Address::Project { .. }) {
            check_override(app, who, &address, project.as_deref())?;
            return Ok(Destination::explicit(address));
        }
    }
    let found = routes::resolve(app, Some(&who.agent), project.as_deref(), None)?;
    if let Some(to) = &found.to {
        let address = targets::resolve(app, who, to).await?;
        let row = found.route.unwrap_or_default();
        let route = json!({
            "block": block_of(&address), "to": address.text(), "level": row["level"], "id": row["id"],
            "checked": found.checked,
        });
        return Ok(Destination { address, route, defaults: row["defaults"].clone() });
    }
    let block = starter(app).ok_or_else(|| {
        Error::invalid("no route for this message; set one with routes_set, or name a recipient with to (see targets)")
    })?;
    let route = json!({"block": block, "to": block, "level": "global", "checked": found.checked});
    let address = Address::Block { block, kind: String::new(), id: String::new() };
    Ok(Destination { address, route, defaults: Value::Null })
}

/// The first configured block that starts work and brings back a result.
fn starter(app: &SharedApp) -> Option<String> {
    app.cfg.blocks().into_iter().map(|b| b.name).find(|name| {
        app.block(name).is_ok_and(|b| {
            let m = b.manifest();
            m.verbs.contains(&"send") && (m.speaks.is_empty() || m.speaks.contains(&"result"))
        })
    })
}

/// A block route with `allow_override: false` binds the callers it serves to its target.
fn check_override(app: &SharedApp, who: &Caller, address: &Address, project: Option<&str>) -> Result<()> {
    let Address::Block { block, .. } = address else { return Ok(()) };
    if matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal) {
        return Ok(());
    }
    let found = routes::resolve(app, Some(&who.agent), project, Some(block))?;
    let fixed = found.route.is_some_and(|r| r["allow_override"] == false);
    match found.to {
        Some(to) if fixed && !to.eq_ignore_ascii_case(&address.text()) => {
            Err(Error::forbidden(format!("The route for {block} allows no other target. Leave out to.")))
        }
        _ => Ok(()),
    }
}

/// Scope, target and recipient checks.
async fn check(app: &SharedApp, who: &Caller, address: &Address, project: Option<&str>) -> Result<()> {
    let routine = routine(app, address)?;
    let mailbox = routine.is_some() || !matches!(address, Address::Block { .. });
    if !mailbox && project.is_none() && who.limits.scopes.as_ref().is_some_and(|s| !s.iter().any(|x| x == "*")) {
        return Err(Error::forbidden("This key is limited to certain projects. Name the project."));
    }
    if let Some(allowed) = &who.limits.targets
        && !target_allowed(app, who, allowed, address).await
    {
        return Err(Error::forbidden("This key has no access to that target."));
    }
    if let Address::Agent { name, .. } = address {
        if !agents::is_known(app, name)? {
            let known = agents::connected(app)?;
            return Err(Error::not_found(format!("unknown agent '{name}'; known agents: {}", known.join(", "))));
        }
        if *name == who.agent {
            return Err(Error::invalid("you cannot send to yourself; setup_test makes a test message"));
        }
        if !mail::agent_has_inbox(app, name)? {
            return Err(Error::invalid(format!("{name} can only send; its key does not read messages")));
        }
    }
    Ok(())
}

/// Whether an entry of a key's target limit names this address, also by slug or alias.
pub async fn target_allowed(app: &SharedApp, who: &Caller, allowed: &[String], address: &Address) -> bool {
    let full = address.text();
    let bare = full.strip_prefix("agent:").unwrap_or(&full);
    if allowed.iter().any(|a| a == "*" || a.eq_ignore_ascii_case(&full) || a.eq_ignore_ascii_case(bare)) {
        return true;
    }
    // Entries may be slugs or aliases.
    for entry in allowed {
        if targets::resolve(app, who, entry).await.is_ok_and(|a| a.text() == full) {
            return true;
        }
    }
    false
}

fn linked_repos(app: &SharedApp, project: Option<&str>, repos: &[String]) -> Result<Vec<String>> {
    if repos.is_empty() {
        return Ok(vec![]);
    }
    let slug = project.ok_or_else(|| Error::invalid("repos needs a project"))?;
    let row = projects::get(app, slug)?.unwrap_or_default();
    let linked: Vec<&str> = row["links"]["repos"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    repos
        .iter()
        .map(|r| {
            let found = linked.iter().find(|l| l.eq_ignore_ascii_case(r.trim()));
            found.map(|l| l.to_string()).ok_or_else(|| Error::invalid(format!("{r} is not linked to project {slug}")))
        })
        .collect()
}

/// The caller's own thread at the block of the same name, so that answers can wake it. Anything else is ignored.
pub(super) fn own_thread(app: &SharedApp, who: &Caller, thread: Option<&str>) -> Result<Option<String>> {
    let Some(thread) = thread.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    let Ok(block) = app.block(&who.agent) else { return Ok(None) };
    let code = thread.split_once('-').is_some_and(|(team, n)| {
        (2..=10).contains(&team.len())
            && team.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && (1..=9).contains(&n.len())
            && n.bytes().all(|b| b.is_ascii_digit())
    });
    Ok((code || block.recognise(thread).is_some()).then(|| thread.to_string()))
}

/// The conversation behind `forward`, when this caller may hand it on.
fn forwardable(app: &SharedApp, who: &Caller, handle: &str) -> Result<Conversation> {
    let c = conversations::readable(app, who, handle.trim())?;
    if !c.is_mailbox() || c.owner != who.agent {
        return Err(Error::forbidden("You can forward only a message that you received."));
    }
    let restricted = matches!(c.origin["mode"].as_str(), Some("watch" | "assist" | "triage" | "listen"));
    let message = items::of(app, std::slice::from_ref(&c.handle), 0, 1)?.first().is_none_or(|i| i.kind == "message");
    if restricted || !message {
        return Err(Error::forbidden("This conversation can only be answered with reply."));
    }
    let owned = |v: &Value| Trust::parse(v["trust"].as_str().unwrap_or_default()).is_owner_level();
    let chain = mail::chain_of(&c);
    let ours = owned(&c.from) && !chain.is_empty() && chain.iter().all(owned);
    if !ours || !mail::authored(app, who, &[]).trust.is_owner_level() {
        return Err(Error::forbidden("can only forward an owner-trust conversation"));
    }
    if who.limits.targets.is_some() {
        return Err(Error::forbidden("This key is limited to certain targets and cannot forward."));
    }
    if c.status == "cancelled" {
        return Err(Error::invalid(format!("{} was cancelled", c.handle)));
    }
    Ok(c)
}

/// Marks the original as forwarded, once, until the guard is dropped without `keep`.
struct ForwardMark<'a> {
    app: &'a SharedApp,
    handle: String,
    keep: bool,
}

impl<'a> ForwardMark<'a> {
    fn set(app: &'a SharedApp, original: &str) -> Result<Self> {
        let mut free = false;
        conversations::update(app, original, |c| {
            free = c.data["forwarded"] != true;
            if !c.data.is_object() {
                c.data = json!({});
            }
            c.data["forwarded"] = true.into();
        })?;
        match free {
            true => Ok(Self { app, handle: original.to_string(), keep: false }),
            false => Err(Error::conflict(format!("{original} was already forwarded"))),
        }
    }
}

impl Drop for ForwardMark<'_> {
    fn drop(&mut self) {
        if !self.keep
            && let Err(e) = conversations::update(self.app, &self.handle, |c| c.data["forwarded"] = false.into())
        {
            tracing::warn!(handle = self.handle, "forward mark not removed: {e}");
        }
    }
}

/// The routine an address names, if it names one.
fn routine(app: &SharedApp, address: &Address) -> Result<Option<wakes::Routine>> {
    match address {
        Address::Block { block, id, .. } if !id.is_empty() => {
            Ok(wakes::routine_named(app, id)?.filter(|r| r.block == *block))
        }
        _ => Ok(None),
    }
}

/// Sends a checked draft. The caller releases the files when this fails.
pub(super) async fn dispatch(app: &SharedApp, who: &Caller, dest: Destination, draft: Draft) -> Result<Sent> {
    let mark = draft.forwarded.as_ref().map(|c| ForwardMark::set(app, &c.handle)).transpose()?;
    let sent = match routine(app, &dest.address)? {
        Some(r) => {
            // A general routine gives way to the project's own one.
            let r = wakes::routine_in_project(app, &r.address(), draft.project.as_deref())?.unwrap_or(r);
            to_mailbox(app, who, r.agent.clone(), Some(r), dest.route, draft).await
        }
        None => match dest.address {
            Address::Agent { name, .. } => to_mailbox(app, who, name, None, dest.route, draft).await,
            Address::Owner => to_mailbox(app, who, "owner".into(), None, dest.route, draft).await,
            Address::Block { block, kind, id } => {
                to_block(app, who, (block, kind, id), dest.route, dest.defaults, draft).await
            }
            Address::Project { slug } => Err(Error::invalid(format!("project '{slug}' has no route"))),
        },
    }?;
    if let Some(mut mark) = mark {
        mark.keep = true;
    }
    Ok(sent)
}

async fn to_mailbox(
    app: &SharedApp,
    who: &Caller,
    agent: String,
    routine: Option<wakes::Routine>,
    route: Value,
    draft: Draft,
) -> Result<Sent> {
    let handle = draft.handle.unwrap_or_else(conversations::new_handle);
    let root = draft.forwarded.as_ref().map(|c| c.root().to_string());
    if !draft.origin["turn_key"].is_string() {
        turns::count_turn(app, root.as_deref().unwrap_or(&handle))?;
    }
    let mut extra = draft.extra;
    if !draft.repos.is_empty() {
        extra.insert("repos".into(), json!(draft.repos));
    }
    let allowed = who.in_scope(draft.project.as_deref());
    let message = Mail {
        to: agent,
        subject: draft.subject,
        title: draft.title,
        text: draft.text,
        project: draft.project,
        kind: "message".into(),
        provenance: draft.provenance,
        sender: draft.sender,
        origin: draft.origin,
        handle: Some(handle),
        files: draft.files,
        extra,
    };
    let links =
        Links { root, forward_of: draft.forwarded.map(|c| c.handle), route, thread: draft.thread, answers: None };
    let placed = mail::place(app, message, links, true)?;
    let woken = mail::wake(app, &placed, routine, allowed).await;
    Ok(Sent {
        result: placed.result,
        handle: placed.handle,
        mailbox: true,
        wake: woken.members,
        woke: woken.woke,
        reason: woken.reason,
    })
}

async fn to_block(
    app: &SharedApp,
    who: &Caller,
    (name, kind, id): (String, String, String),
    route: Value,
    defaults: Value,
    draft: Draft,
) -> Result<Sent> {
    let block = app.block(&name)?.clone();
    let handle = draft.handle.unwrap_or_else(conversations::new_handle);
    let address = Address::Block { block: name.clone(), kind: kind.clone(), id: id.clone() }.text();
    let prov = &draft.provenance;
    let framed = draft.extra.contains_key(inbox::FRAMED);
    let raw: String = draft.text.chars().take(mail::MAX_TEXT).collect();
    let mut text = match framed {
        true => draft.text.clone(),
        false => inbox::frame_from(&prov.from, prov.trust.as_str(), &raw),
    };
    let title = subject::display(
        draft.title.as_deref(),
        if framed { "" } else { &raw },
        draft.subject.as_deref().unwrap_or(&name),
    );
    // Work for a block is not counted, but handing on a message is, and so is what ends up in a mailbox after all.
    let counted = !draft.origin["turn_key"].is_string();
    let root = draft.forwarded.as_ref().map(|c| c.root().to_string());
    if let Some(root) = root.as_deref().filter(|_| counted) {
        turns::count_turn(app, root)?;
    }
    let is_new = conversations::get(app, &handle)?.is_none();
    if is_new {
        conversations::create(
            app,
            Conversation {
                handle: handle.clone(),
                owner: who.agent.clone(),
                destination: name.clone(),
                project: draft.project.clone(),
                title: Some(title.clone()),
                target: Some(address.clone()),
                status: "working".into(),
                open: true,
                root: root.clone(),
                forward_of: draft.forwarded.as_ref().map(|c| c.handle.clone()),
                origin: draft.origin,
                from: prov.from.clone(),
                data: json!({"route": route}),
                ..Default::default()
            },
        )?;
    }
    let files = draft.files.clone();
    let audited = |outcome: &str, detail: &str| {
        audit::Entry { title: title.clone(), ..audit::Entry::by(who, &name, "send") }
            .target(address.as_str())
            .outcome(outcome, detail)
            .conversation(handle.as_str())
    };
    let started = async {
        if let Some(note) = files::attach(app, &handle, &draft.files, prov)? {
            text = format!("{text}\n\n{note}");
        }
        let mut repos = draft.repos;
        if repos.is_empty() {
            repos.extend(
                defaults["repos"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string),
            );
        }
        let out = Outgoing {
            handle: handle.clone(),
            kind,
            id,
            text,
            title: draft.title,
            project: draft.project,
            repos,
            files: draft.files,
            new_conversation: draft.new_conversation,
            route_defaults: defaults,
        };
        block.send(app, who, out).await
    };
    let own = match started.await {
        Ok(v) => v,
        Err(e) => {
            audit::record(app, audited("error", e.code));
            // A block that closed the conversation itself wants the failure kept.
            if is_new && conversations::get(app, &handle)?.is_some_and(|c| c.open) {
                conversations::remove(app, &handle)?;
            }
            return Err(e);
        }
    };
    // The block recognised a repeat and answers for the conversation of the first send.
    if let Some(first) = own["handle"].as_str().filter(|h| *h != handle && is_new && own["mailbox"] != true) {
        audit::record(app, audited("duplicate", first));
        files::release(app, &files);
        conversations::remove(app, &handle)?;
    } else {
        audit::record(app, audited("ok", ""));
    }
    let own = own.as_object().cloned().unwrap_or_default();
    // A block may have put the work into a mailbox itself.
    let mailbox = own.get("mailbox") == Some(&true.into());
    if mailbox
        && counted
        && root.is_none()
        && let Err(e) = turns::count_turn(app, &handle)
    {
        tracing::warn!(handle, "first turn not counted: {e}");
    }
    let not = |k: &str| own.get(k) == Some(&false.into());
    let woke = !not("fired") && !not("delivered");
    let reason = ["reason", "note"].iter().find_map(|k| own.get(*k)?.as_str()).map(str::to_string);
    let mut result = Map::new();
    if !mailbox {
        result.insert("block".into(), name.clone().into());
        result.insert("conversation".into(), handle.clone().into());
        result.insert("handle".into(), handle.clone().into());
    }
    result.extend(own);
    let handle = result.get("handle").and_then(Value::as_str).unwrap_or(&handle).to_string();
    Ok(Sent { result, handle, mailbox, wake: Map::new(), woke, reason: reason.filter(|_| !woke) })
}

#[derive(Deserialize)]
pub(super) struct AgentSendArgs {
    to: String,
    text: String,
    project: Option<String>,
    in_reply_to: Option<String>,
    forward: Option<String>,
}

/// The older mailbox-only form of `send`.
pub(super) async fn agent_send(app: &SharedApp, who: &Caller, a: AgentSendArgs) -> Result<Value> {
    if a.in_reply_to.is_some() || a.forward.is_some() {
        return Err(Error::invalid("agent_send cannot answer or forward; use reply, or send with forward"));
    }
    let name = a.to.trim().trim_start_matches("agent:").to_lowercase();
    let input = json!({"task": a.text, "to": format!("agent:{name}"), "project": a.project});
    let mut out = send(app, who, args(input)?).await?;
    bare_recipient(&mut out);
    Ok(out)
}

fn bare_recipient(result: &mut Value) {
    if let Some(name) = result["to"].as_str().and_then(|t| t.strip_prefix("agent:")).map(str::to_string) {
        result["to"] = name.into();
    }
}

pub(super) fn setup_test(app: &SharedApp, who: &Caller) -> Result<Value> {
    let test = Mail {
        to: who.agent.clone(),
        subject: None,
        title: Some("crabwire setup test".into()),
        text: "This is a test message. If you can read it, your crabwire inbox works.".into(),
        project: None,
        kind: "message".into(),
        provenance: mail::authored(app, who, &[]),
        sender: who.agent.clone(),
        origin: Value::Null,
        handle: None,
        files: vec![],
        extra: Map::new(),
    };
    let route = json!({"block": "agent", "to": format!("agent:{}", who.agent), "level": "explicit"});
    let placed = mail::place(app, test, Links { route, ..Default::default() }, false)?;
    let mut out = Value::from(placed.result);
    bare_recipient(&mut out);
    out["next"] = "Find this test with inbox or get_message, then answer it: call reply with its handle.".into();
    let secrets = claims::waiting_for(app, &who.agent)?;
    if !secrets.is_empty() {
        out["secrets"] = json!(secrets);
    }
    Ok(out)
}

pub(super) async fn inbound(app: &SharedApp, m: Inbound) -> Result<Value> {
    let files = m.files.clone();
    let sent = inbound_sent(app, m).await;
    if sent.is_err() {
        files::release(app, &files);
    }
    let sent = sent?;
    let mut out = Value::from(sent.result);
    for (k, v) in sent.wake {
        out[k] = v;
    }
    out["woke"] = sent.woke.into();
    out["reason"] = json!(sent.reason);
    Ok(out)
}

async fn inbound_sent(app: &SharedApp, m: Inbound) -> Result<Sent> {
    if let Some(sent) = repeated(app, &m).await? {
        return Ok(sent);
    }
    let who = Caller {
        agent: mail::outside(&m.sender.block),
        label: m.sender.name.clone(),
        client_id: m.sender.id.clone(),
        owner: false,
        trust: m.sender.trust,
        ..Caller::system(&m.sender.block)
    };
    // The block has already decided that this sender may reach the target.
    let resolver = Caller::system(&m.sender.block);
    let mut project = m.project.clone();
    let mut dest = Destination::explicit(targets::resolve(app, &resolver, &m.to).await?);
    if let Address::Agent { project: Some(p), .. } = &dest.address {
        project.get_or_insert_with(|| p.clone());
    }
    if let Address::Project { slug } = &dest.address {
        project = Some(slug.clone());
        dest = destination(app, &resolver, Some(&m.to), &mut project).await?;
    }
    if let Address::Agent { name, .. } = &dest.address
        && !agents::is_known(app, name)?
    {
        return Err(Error::not_found(format!("unknown agent '{name}'")));
    }
    dispatch(app, &who, dest, inbound_draft(m, project)).await
}

/// Hidden member of an item from outside that tells a repeated delivery from another message on the same handle.
const INBOUND: &str = "_inbound";

fn inbound_key(m: &Inbound) -> String {
    let event = m.extra.get("event_id").and_then(Value::as_str).unwrap_or_default();
    crate::util::sha256_hex([event, &m.subject, &m.text].join("\0"))
}

pub(super) fn inbound_draft(m: Inbound, project: Option<String>) -> Draft {
    let key = inbound_key(&m);
    let mut extra = m.extra;
    extra.insert(INBOUND.into(), key.into());
    let details = extra.shift_remove("from");
    extra.insert(inbox::FRAMED.into(), true.into());
    Draft {
        text: m.text,
        subject: Some(m.subject).filter(|s| !s.trim().is_empty()),
        title: m.title,
        project,
        repos: vec![],
        files: m.files,
        new_conversation: None,
        provenance: mail::outsider(&m.sender, details.as_ref()),
        sender: m.sender.block,
        origin: m.origin,
        handle: m.handle,
        extra,
        forwarded: None,
        thread: None,
    }
}

/// The result for a delivery that was already stored, for example before a restart. Its wake is tried again; one
/// that went out is not repeated.
async fn repeated(app: &SharedApp, m: &Inbound) -> Result<Option<Sent>> {
    let Some(handle) = &m.handle else { return Ok(None) };
    let Some(c) = conversations::get(app, handle)?.filter(Conversation::is_mailbox) else { return Ok(None) };
    let stored = items::of(app, std::slice::from_ref(handle), 0, 100)?;
    let key = inbound_key(m);
    let found = stored.into_iter().find(|i| i.body.get(INBOUND).and_then(Value::as_str) == Some(&key));
    let queued = found.is_none() && mail::is_queued(app, handle, INBOUND, &key)?;
    if found.is_none() && !queued {
        return Ok(None);
    }
    let address = c.data["route"]["to"].as_str().unwrap_or_default().splitn(3, ':').collect::<Vec<_>>();
    let named = match address[..] {
        [block, "routine", id] => wakes::routine_named(app, id)?.filter(|r| r.block == block),
        _ => None,
    };
    let result = json!({
        "to": c.target, "handle": handle, "conversation": handle, "delivered": !queued, "mailbox": true,
        "project": c.project,
    });
    let woken = mail::wake(app, &mail::Placed::again(c, found), named, true).await;
    Ok(Some(Sent {
        result: result.as_object().cloned().unwrap_or_default(),
        handle: handle.clone(),
        mailbox: true,
        wake: woken.members,
        woke: woken.woke,
        reason: woken.reason,
    }))
}
