//! `reply`, `status`, `result`, `cancel`, and answers that come from a block's outside party.

use super::super::{
    audit, conversations,
    conversations::Conversation,
    files,
    files::FileRef,
    inbox,
    inbox::items::{self, Item},
    modes,
};
use super::{BlockReply, Found, Mail, find, mail, mail::Links, relay, sending, turns};
use crate::{Error, Result, app::SharedApp, blocks, types::*};
use rusqlite::Transaction;
use serde::Deserialize;
use serde_json::{Map, Value, json};

const NOTE_CHARS: usize = 4000;
const EXCERPT_CHARS: usize = 500;

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
pub(super) struct ReplyArgs {
    text: String,
    conversation: String,
    delivery: Option<String>,
    #[serde(rename = "final", default = "yes")]
    final_: bool,
    #[serde(default)]
    to_owner: bool,
    memory: Option<String>,
    #[serde(default)]
    files: Vec<Value>,
    capy_thread: Option<String>,
}

pub(super) async fn reply(app: &SharedApp, who: &Caller, a: ReplyArgs) -> Result<Value> {
    if a.text.trim().is_empty() {
        return Err(Error::invalid("text is empty"));
    }
    match find(app, who, &a.conversation)? {
        Found::Mailbox(c) if a.to_owner => note_for_owner(app, who, c, a).await,
        Found::Mailbox(c) => to_mailbox(app, who, c, a).await,
        _ if a.to_owner => Err(Error::invalid("to_owner works only in a restricted chat conversation")),
        Found::Block(c) => {
            let block = c.destination.clone();
            to_block(app, who, &block, &c.handle, Some(&c), a).await
        }
        Found::Raw { .. } if !a.files.is_empty() => Err(Error::invalid("files need an h_ conversation")),
        Found::Raw { block, id } => to_block(app, who, &block, &id, None, a).await,
    }
}

/// Only the agent a message was sent to may answer it.
fn check_recipient(who: &Caller, c: &Conversation) -> Result<()> {
    if c.owner == who.agent {
        return Ok(());
    }
    Err(Error::forbidden(match c.sender() == Some(&who.agent) {
        true => "You sent this message. Wait for the answer, or cancel it.",
        false => "Only the agent that received this message can answer it.",
    }))
}

fn turn_key(c: &Conversation) -> &str {
    c.origin["turn_key"].as_str().unwrap_or(c.root())
}

fn is_listening(c: &Conversation) -> bool {
    c.origin["mode"] == "listen" || c.origin["listen"] == true
}

async fn to_mailbox(app: &SharedApp, who: &Caller, c: Conversation, a: ReplyArgs) -> Result<Value> {
    check_recipient(who, &c)?;
    let assist = c.origin["mode"] == "assist" || is_listening(&c);
    if c.origin_block().is_some() {
        modes::check_answer(app, who, "reply", &c.handle)?;
    }
    let to = c.sender().map_or_else(|| c.ref_.clone().unwrap_or_default(), |s| format!("agent:{s}"));
    let undelivered = |status: &str| {
        json!({
            "conversation": c.handle, "in_reply_to": c.handle, "final": a.final_, "delivered": false,
            "status": status, "to": to, "mailbox": true,
        })
    };
    if c.status == "cancelled" {
        return Ok(undelivered("cancelled"));
    }
    if c.sender().is_none() && c.origin_block().is_none() {
        return Err(no_reader(app, &c)?);
    }
    if assist && a.final_ && c.status == "answered" {
        return Ok(undelivered("answered"));
    }
    turns::count_turn(app, turn_key(&c))?;
    let thread = sending::own_thread(app, who, a.capy_thread.as_deref())?;
    let limit = match assist {
        true => app.cfg.u64("modes.assist_max_chars", 1500) as usize,
        false => mail::MAX_TEXT,
    };
    let answer = Answer {
        text: a.text.chars().take(limit).collect(),
        final_: a.final_,
        provenance: mail::authored(app, who, &mail::chain_of(&c)),
        sender: who.agent.clone(),
        files: files::prepare(app, who, &a.files)?,
    };
    let placed = match answer.place(app, &c, thread.clone(), assist) {
        Ok(placed) => placed,
        Err(e) => {
            files::release(app, &answer.files);
            return if e.code == mail::CLOSED { Ok(undelivered(&e.message)) } else { Err(e) };
        }
    };
    answer.spread(app, &c).await?;
    let woken = mail::wake_place(app, &placed).await;
    let mut result = placed.result;
    result.extend(woken);
    result.insert("in_reply_to".into(), c.handle.clone().into());
    result.insert("final".into(), a.final_.into());
    if a.final_ || a.memory.is_some() {
        let project = c.project.as_deref();
        sending::save_memory(app, who, &c.handle, project, a.memory.as_deref(), &a.text, &mut result);
    }
    if let Some(t) = thread {
        result.insert("capy_thread".into(), t.into());
    }
    Ok(result.into())
}

/// Why an answer would reach nobody.
fn no_reader(app: &SharedApp, c: &Conversation) -> Result<Error> {
    let first = c.in_reply_to.as_deref().map(|h| conversations::get(app, h)).transpose()?.flatten();
    Ok(Error::invalid(match first.and_then(|c| c.target) {
        Some(target) => format!(
            "This is a copy of an answer, and nobody reads what you reply to it. Write to {target} with send instead."
        ),
        None => "This message is only for your information. Nobody reads what you reply to it.".into(),
    }))
}

/// An answer on its way to the author of a message, and further up when that message was handed on.
struct Answer {
    text: String,
    final_: bool,
    provenance: Provenance,
    /// `ref` of the new message: the answering agent or block.
    sender: String,
    files: Vec<FileRef>,
}

impl Answer {
    /// Puts the answer into the mailbox of whoever sent `c`. `once` allows only one final answer.
    fn place(&self, app: &SharedApp, c: &Conversation, thread: Option<String>, once: bool) -> Result<mail::Placed> {
        let to = match c.sender() {
            Some(agent) => agent.to_string(),
            None => mail::outside(c.ref_.as_deref().unwrap_or("unknown")),
        };
        let extra = [("in_reply_to", Value::from(c.handle.clone())), ("final", self.final_.into())];
        let message = Mail {
            to: to.clone(),
            subject: None,
            title: None,
            text: self.text.clone(),
            project: c.project.clone(),
            kind: "message".into(),
            provenance: self.provenance.clone(),
            sender: self.sender.clone(),
            origin: Value::Null,
            handle: None,
            files: self.files.clone(),
            extra: extra.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        };
        let route = json!({"block": "agent", "to": format!("agent:{to}"), "level": "explicit"});
        let answers = Some(mail::Answers { handle: c.handle.clone(), final_: self.final_, once });
        let links = Links { root: Some(c.root().to_string()), route, thread, answers, forward_of: None };
        mail::place(app, message, links, false)
    }

    /// Posts the answer where the work started, and passes a final one to everyone who handed the message on.
    async fn spread(&self, app: &SharedApp, c: &Conversation) -> Result<()> {
        if self.final_ || c.forward_of.is_none() {
            relay::queue(app, c, &self.text, self.final_, &self.files, &self.provenance.from)?;
        }
        if self.final_ { self.pass_up(app, c).await } else { Ok(()) }
    }

    /// The same answer for someone further up. A file belongs to one conversation, so each copy brings its own.
    async fn copy_to(&self, app: &SharedApp, original: &Conversation) -> Result<mail::Placed> {
        // An outside sender gets them with the post in the chat.
        let given = if original.sender().is_some() { self.files.as_slice() } else { &[] };
        let files = files::copies(app, &self.sender, given).await.unwrap_or_else(|e| {
            tracing::warn!(handle = original.handle, "answer passed on without its files: {e}");
            vec![]
        });
        let (text, provenance, sender) = (self.text.clone(), self.provenance.clone(), self.sender.clone());
        let copy = Self { text, final_: true, provenance, sender, files };
        copy.place(app, original, None, true).inspect_err(|_| files::release(app, &copy.files))
    }

    async fn pass_up(&self, app: &SharedApp, c: &Conversation) -> Result<()> {
        let mut next = c.forward_of.clone();
        while let Some(handle) = next {
            let Some(original) = conversations::get(app, &handle)? else { break };
            match self.copy_to(app, &original).await {
                Ok(placed) => {
                    mail::wake_place(app, &placed).await;
                    relay::queue(app, &original, &self.text, true, &self.files, &self.provenance.from)?;
                }
                Err(e) if e.code == mail::CLOSED && e.message == "cancelled" => break,
                Err(e) if e.code == mail::CLOSED => {}
                Err(e) => return Err(e),
            }
            next = original.forward_of;
        }
        Ok(())
    }
}

/// A private note for the owner instead of a public answer.
async fn note_for_owner(app: &SharedApp, who: &Caller, c: Conversation, a: ReplyArgs) -> Result<Value> {
    check_recipient(who, &c)?;
    let triage = c.origin["mode"] == "triage";
    let listed = c.origin["actions"].as_array().is_some_and(|l| l.iter().any(|x| x == "notify_owner"));
    if !is_listening(&c) && !(triage && listed) {
        return Err(Error::forbidden("This conversation does not allow notes to the owner."));
    }
    if a.text.chars().count() > NOTE_CHARS {
        return Err(Error::invalid(format!("A note for the owner has at most {NOTE_CHARS} characters.")));
    }
    let short = |delivered: bool, status: Option<&str>| {
        let mut out = json!({
            "conversation": c.handle, "in_reply_to": c.handle, "to_owner": true, "delivered": delivered,
            "final": a.final_,
        });
        if let Some(s) = status {
            out["status"] = s.into();
        }
        out
    };
    if c.status == "cancelled" {
        return Ok(short(false, Some("cancelled")));
    }
    if triage && c.origin_block().is_some() {
        modes::check_answer(app, who, "notify_owner", &c.handle)?;
    }
    turns::count_turn(app, turn_key(&c))?;

    let mut text = a.text.trim().to_string();
    let member = |k: &str| c.from[k].as_str().unwrap_or_default();
    let mut about = format!("About a message from {} in {}", member("label"), member("place"));
    if !triage && let Some(first) = items::of(app, std::slice::from_ref(&c.handle), 0, 1)?.first() {
        let raw = ["raw_text", "text"].iter().find_map(|k| first.body.get(*k)?.as_str()).unwrap_or_default();
        about = format!("{about}:\n{}", crate::util::clip(crate::text::unframe(raw), EXCERPT_CHARS));
    }
    for part in [about.as_str(), c.origin["permalink"].as_str().unwrap_or_default()] {
        if !part.is_empty() {
            text = format!("{text}\n\n{part}");
        }
    }
    let note = Mail {
        to: "owner".into(),
        subject: None,
        title: None,
        text,
        project: c.project.clone(),
        kind: "triage_note".into(),
        provenance: mail::authored(app, who, &mail::chain_of(&c)),
        sender: who.agent.clone(),
        origin: json!({"note_of": c.handle}),
        handle: None,
        files: vec![],
        extra: Map::new(),
    };
    let route = json!({"block": "agent", "to": "agent:owner", "level": "explicit"});
    let answers = (!triage).then(|| mail::Answers { handle: c.handle.clone(), final_: a.final_, once: false });
    let links = Links { root: Some(c.root().to_string()), route, answers, ..Default::default() };
    let placed = match mail::place(app, note, links, true) {
        Err(e) if e.code == mail::CLOSED => return Ok(short(false, Some(&e.message))),
        placed => placed?,
    };
    mail::wake(app, &placed, None, true).await;
    let pending = placed.agent.is_none().then_some(mail::PENDING);
    if !triage {
        return Ok(short(pending.is_none(), pending));
    }
    let mut out = json!({"ok": true});
    for k in ["handle", "conversation", "to", "delivered", "mailbox", "project", "status"] {
        if let Some(v) = placed.result.get(k) {
            out[k] = v.clone();
        }
    }
    Ok(out)
}

async fn to_block(
    app: &SharedApp,
    who: &Caller,
    block: &str,
    id: &str,
    c: Option<&Conversation>,
    a: ReplyArgs,
) -> Result<Value> {
    let files = files::prepare(app, who, &a.files)?;
    let prov = mail::authored(app, who, &c.map(mail::chain_of).unwrap_or_default());
    let text: String = a.text.chars().take(mail::MAX_TEXT).collect();
    let mut text = inbox::frame_from(&prov.from, prov.trust.as_str(), &text);
    let sent = async {
        if let Some(note) = files::attach(app, id, &files, &prov)? {
            text = format!("{text}\n\n{note}");
        }
        let reply = blocks::Reply { text, final_: a.final_, delivery: a.delivery.clone(), files: files.clone() };
        app.block(block)?.reply(app, who, id, reply).await
    }
    .await;
    let entry = audit::Entry::by(who, block, "reply").target(id);
    let entry = match c {
        Some(c) => entry.conversation(c.handle.as_str()),
        None => entry,
    };
    match sent {
        Ok(mut out) => {
            audit::record(app, entry);
            if let (Some(c), Some(map)) = (c, out.as_object_mut())
                && a.memory.is_some()
            {
                sending::save_memory(app, who, &c.handle, c.project.as_deref(), a.memory.as_deref(), "", map);
            }
            Ok(out)
        }
        Err(e) => {
            files::release(app, &files);
            audit::record(app, entry.outcome("error", e.code));
            Err(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct StatusArgs {
    conversation: String,
    messages: Option<u32>,
    #[serde(default)]
    include_tools: bool,
}

pub(super) async fn status(app: &SharedApp, who: &Caller, a: StatusArgs) -> Result<Value> {
    let messages = a.messages.unwrap_or(5);
    if !(1..=20).contains(&messages) {
        return Err(Error::invalid("Use messages from 1 to 20."));
    }
    let c = match find(app, who, &a.conversation)? {
        Found::Block(c) => {
            return app.block(&c.destination)?.status(app, who, &c.handle, messages, a.include_tools).await;
        }
        Found::Raw { block, id } => return app.block(&block)?.status(app, who, &id, messages, a.include_tools).await,
        Found::Mailbox(c) => c,
    };
    let mut out = json!({"conversation": c.handle, "from": c.from, "status": c.status, "project": c.project});
    if c.owner == who.agent && matches!(c.status.as_str(), "delivered" | "working") {
        out["note"] = "This message waits for your answer. Send it with reply.".into();
    }
    Ok(out)
}

#[derive(Deserialize)]
pub(super) struct ResultArgs {
    conversation: String,
    #[serde(default)]
    tail: u32,
}

pub(super) async fn result(app: &SharedApp, who: &Caller, a: ResultArgs) -> Result<Value> {
    if a.tail > 30 {
        return Err(Error::invalid("Use a tail from 0 to 30."));
    }
    let c = match find(app, who, &a.conversation)? {
        Found::Block(c) => return app.block(&c.destination)?.result(app, who, &c.handle, a.tail).await,
        Found::Raw { block, id } => return app.block(&block)?.result(app, who, &id, a.tail).await,
        Found::Mailbox(c) => c,
    };
    let answers = items::answers(app, &c.handle)?;
    let is_final = |i: &Item| i.body.get("final") == Some(&true.into());
    let last = answers.iter().rposition(is_final);
    let keep = if a.tail == 0 { 10 } else { a.tail as usize };
    let shown = inbox::hand_over(app, who, &answers);
    let entries: Vec<Value> = shown
        .iter()
        .map(|i| {
            json!({
                "text": i["text"], "final": i["final"], "from": i["from"], "at": i["at"], "trust": i["trust"],
                "requester": i["requester"], "chain": i["chain"],
            })
        })
        .collect();
    Ok(json!({
        "conversation": c.handle, "status": c.status, "final": last.map(|i| &entries[i]),
        "replies": entries[entries.len().saturating_sub(keep)..],
    }))
}

#[derive(Deserialize)]
pub(super) struct CancelArgs {
    conversation: String,
}

pub(super) async fn cancel(app: &SharedApp, who: &Caller, a: CancelArgs) -> Result<Value> {
    let owner_at_console = matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal) && who.owner;
    let c = match find(app, who, &a.conversation)? {
        Found::Block(c) => {
            if c.owner != who.agent && !who.owner {
                return Err(Error::forbidden("Only the agent that started this work can cancel it."));
            }
            let out = app.block(&c.destination)?.cancel(app, who, &c.handle).await?;
            if c.open || c.status != "cancelled" {
                conversations::update(app, &c.handle, |c| {
                    c.status = "cancelled".into();
                    c.open = false;
                })?;
            }
            audit::record(app, audit::Entry::by(who, &c.destination, "cancel").conversation(c.handle.as_str()));
            return Ok(match out.is_object() {
                true => out,
                false => json!({"conversation": c.handle, "status": "cancelled"}),
            });
        }
        Found::Raw { block, id } => return app.block(&block)?.cancel(app, who, &id).await,
        Found::Mailbox(c) => c,
    };
    if c.sender() != Some(&who.agent) && !owner_at_console {
        return Err(Error::forbidden("Only the sender of a message can cancel it."));
    }
    if mail::note_status(app, &c.handle, "cancelled", &["delivered", "working", mail::PENDING])? {
        audit::record(app, audit::Entry::by(who, conversations::MAILBOX, "cancel").conversation(c.handle.as_str()));
    }
    let status = conversations::get(app, &c.handle)?.map(|c| c.status);
    Ok(json!({"conversation": c.handle, "status": status}))
}

pub(super) async fn from_block(
    app: &SharedApp,
    r: BlockReply,
    also: impl FnOnce(&Transaction) -> Result<()>,
) -> Result<i64> {
    let c = conversations::get(app, &r.handle)?.ok_or_else(|| Error::not_found("Conversation not found."))?;
    if c.status == "cancelled" {
        return Ok(0);
    }
    let trust = r.trust.unwrap_or(Trust::External);
    let member = |keys: &[&str]| {
        keys.iter().find_map(|k| r.from[*k].as_str().filter(|s| !s.is_empty())).unwrap_or(&c.destination).to_string()
    };
    let name = member(&["label", "name", "author", "title", "user_name"]);
    let hop = Provenance::hop(&member(&["id", "dot", "user", "thread_id", "session"]), &name, &c.destination, trust);
    let mut chain = mail::chain_of(&c);
    chain.push(hop.clone());
    mail::trim_chain(&mut chain);
    let requester = chain[0].clone();
    let mut from = if r.from.is_object() { r.from.clone() } else { json!({"kind": c.destination, "label": name}) };
    from["trust"] = json!(trust);
    let kind = match r.kind.as_str() {
        "" if r.final_ => "final",
        "" => "reply",
        kind => kind,
    };
    let text: String = match r.extra.contains_key(inbox::FRAMED) {
        true => r.text.clone(),
        false => r.text.chars().take(mail::MAX_TEXT).collect(),
    };
    let mut body = Map::new();
    let subject = super::subject::line(&name, trust.as_str(), "", "replies", crate::text::unframe(&text));
    body.insert("subject".into(), subject.into());
    body.insert("text".into(), text.clone().into());
    body.insert("from".into(), from.clone());
    body.insert("trust".into(), json!(trust));
    body.insert("requester".into(), requester.clone());
    body.insert("chain".into(), chain.clone().into());
    body.insert("final".into(), r.final_.into());
    body.extend(r.extra.clone());

    // The item and the status that says it arrived must not come apart.
    let cursor = app.store.tx(|tx| {
        let item = inbox::NewItem {
            owner: c.owner.clone(),
            handle: c.handle.clone(),
            destination: c.destination.clone(),
            kind: kind.to_string(),
            project: c.project.clone(),
            body,
        };
        let (_, cursor) = items::insert(tx, item)?;
        conversations::change(tx, &c.handle, |c| match (r.status.is_empty(), r.final_) {
            _ if c.status == "cancelled" => {}
            (false, _) => c.status = r.status.clone(),
            (true, true) => {
                c.status = "answered".into();
                c.open = false;
            }
            (true, false) if c.status != "answered" => c.status = "working".into(),
            _ => {}
        })?;
        also(tx)?;
        Ok(cursor)
    })?;
    conversations::changed(app, &c.handle);
    inbox::announce(app, &c.owner, kind, &c.handle, cursor);

    if r.final_ || matches!(kind, "message" | "reply") {
        let answer = Answer {
            text,
            final_: r.final_,
            provenance: Provenance { from, trust, requester, chain },
            sender: c.destination.clone(),
            files: vec![],
        };
        answer.spread(app, &c).await?;
    }
    Ok(cursor)
}
