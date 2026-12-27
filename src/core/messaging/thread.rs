//! What the owner writes into a conversation that is already there.

use super::super::{agents, conversations, conversations::Conversation};
use super::{Mail, mail, mail::Links};
use crate::{Error, Result, app::SharedApp, types::Caller};
use serde_json::{Map, Value, json};

const OWNER: &str = "owner";

/// Mailbox messages of a thread that the owner did not archive, latest first.
fn messages(app: &SharedApp, root: &Conversation) -> Result<Vec<Conversation>> {
    let mut found = vec![];
    for handle in conversations::linked(app, &root.handle)? {
        if !conversations::is_archived(app, &handle)?
            && let Some(c) = conversations::get(app, &handle)?.filter(Conversation::is_mailbox)
        {
            found.push(c);
        }
    }
    found.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
    Ok(found)
}

/// Agents of a thread that can read what the owner writes to them. The one that spoke last comes first.
pub fn partners(app: &SharedApp, root: &Conversation) -> Result<Vec<String>> {
    let mut found: Vec<String> = vec![];
    if !root.is_mailbox() {
        return Ok(found);
    }
    for c in messages(app, root)? {
        for name in [c.sender(), Some(&c.owner)].into_iter().flatten() {
            let new = name != OWNER && !found.iter().any(|f| f == name);
            if new && agents::is_known(app, name)? && mail::agent_has_inbox(app, name)? {
                found.push(name.to_string());
            }
        }
    }
    Ok(found)
}

/// Sends the owner's text to an agent of the thread, or to the one that spoke last, and wakes it. The message joins the
/// thread; its answer comes back to the owner. It does not count as an automatic turn.
pub async fn write(app: &SharedApp, who: &Caller, root: &Conversation, to: Option<&str>, text: &str) -> Result<Value> {
    if !who.owner {
        return Err(Error::forbidden("Only the owner can write into a conversation of others."));
    }
    let partners = partners(app, root)?;
    let to = match to {
        Some(name) => partners.iter().find(|p| *p == name),
        None => partners.first(),
    };
    let to = to.ok_or_else(|| Error::invalid("no agent of this conversation can read an answer"))?;

    // What the agent last told the owner is what this answers. A message between agents is only named: an answer to it
    // would reach its sender.
    let thread = messages(app, root)?;
    let told = thread.iter().find(|c| c.owner == OWNER && c.sender() == Some(to));
    let known = thread.iter().find(|c| c.is_participant(to)).unwrap_or(root);
    let mut extra = Map::new();
    match told {
        Some(c) => {
            extra.insert("in_reply_to".into(), c.handle.clone().into());
            extra.insert("final".into(), true.into());
        }
        None => drop(extra.insert("follows".into(), known.handle.clone().into())),
    }
    let message = Mail {
        to: to.clone(),
        subject: None,
        title: None,
        text: text.to_string(),
        project: root.project.clone(),
        kind: "message".into(),
        provenance: mail::authored(app, who, &[]),
        sender: who.agent.clone(),
        origin: Value::Null,
        handle: None,
        files: vec![],
        extra,
    };
    let route = json!({"block": "agent", "to": format!("agent:{to}"), "level": "explicit"});
    let answers = told.map(|c| mail::Answers { handle: c.handle.clone(), final_: true, once: false });
    let links = Links { root: Some(root.root().to_string()), route, answers, ..Default::default() };
    let placed = mail::place(app, message, links, false)?;
    let woken = mail::wake(app, &placed, None, true).await;
    let mut result = placed.result;
    result.extend(woken.members);
    Ok(result.into())
}
