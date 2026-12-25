//! Takes stored events to their target, one at a time per hook (docs/spec/30 C.9).

use super::{
    Hub, message,
    store::{self, Hook, Job, MEMORY_S, Outcome},
};
use crate::{
    Result,
    app::SharedApp,
    core::{
        agents, audit, conversations,
        conversations::{Conversation, MAILBOX},
        inbox, messaging, notices, routes, targets,
        targets::Address,
        visibility, wakes,
    },
    types::*,
    util,
};
use futures::FutureExt;
use serde_json::{Map, Value, json};
use std::{future::ready, panic::AssertUnwindSafe, sync::Arc, time::Duration};

const RETRY_MS: [u64; 3] = [250, 500, 1000];

/// Dispatches everything that waits for this hook, in order of arrival.
pub async fn drain(app: SharedApp, hub: Arc<Hub>, id: String) {
    let turn = hub.turn(&id);
    let _turn = turn.lock().await;
    if let Err(e) = work(&app, &hub, &id).await {
        // What is left waits for the next event of the hook or the next start.
        tracing::error!(hook = id, "webhook dispatch stopped: {e}");
    }
}

async fn work(app: &SharedApp, hub: &Hub, id: &str) -> Result<()> {
    while let Some(job) = persist(|| ready(store::next(app, id))).await? {
        let Some(hook) = persist(|| ready(store::get(app, id))).await? else { return Ok(()) };
        let done = AssertUnwindSafe(persist(|| dispatch(app, hub, &hook, &job))).catch_unwind().await;
        let outcome = match done {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => {
                tracing::error!(hook = id, "webhook dispatch: {e}");
                Outcome::new("failed", "dispatch storage is unavailable")
            }
            Err(_) => Outcome::new("failed", "dispatch failed"),
        };
        persist(|| ready(store::finish(app, id, job.seq, &outcome))).await?;
        report(app, hub, &hook, &job, &outcome);
    }
    Ok(())
}

/// Repeats work that the database refused for a moment.
async fn persist<T, F: Future<Output = Result<T>>>(attempt: impl Fn() -> F) -> Result<T> {
    for wait in RETRY_MS {
        match attempt().await {
            Err(e) if e.status == 500 => tokio::time::sleep(Duration::from_millis(wait)).await,
            done => return done,
        }
    }
    attempt().await
}

fn notice(hook: &str) -> String {
    format!("webhook:{hook}")
}

pub fn clear_notice(app: &SharedApp, hook: &str) {
    notices::clear(app, &notice(hook));
}

fn report(app: &SharedApp, hub: &Hub, hook: &Hook, job: &Job, done: &Outcome) {
    let reason = done.reason.as_deref().unwrap_or_default();
    let entry = audit::Entry {
        origin: hub.block.clone(),
        source: message::sender_id(&hook.name),
        destination: hub.block.clone(),
        action: "webhook".into(),
        title: job.message.title.clone(),
        ..Default::default()
    };
    let outcome = if done.outcome == "woke" { "ok" } else { &done.outcome };
    audit::record(app, entry.target(&hook.name).outcome(outcome, reason).conversation(&job.handle));
    if done.outcome == "woke" {
        clear_notice(app, &hook.id);
    } else if done.is_problem() && matches!(store::get(app, &hook.id), Ok(Some(h)) if h.revoked_at.is_none()) {
        // A hook revoked during dispatch has no notice: nothing would ever close it.
        let text = format!("An event of the webhook {} did not reach its target: {reason}.", hook.name);
        notices::raise(app, &notice(&hook.id), &text, json!({"webhook": hook.name, "reason": reason}));
    }
}

/// The provider behind a hook, as visibility rules and readers see it.
pub fn sender(hub: &Hub, hook: &str) -> Sender {
    let id = message::sender_id(hook);
    Sender {
        name: id.clone(),
        id,
        block: hub.block.clone(),
        space: format!("webhook-{hook}"),
        place: format!("webhook {hook}"),
        trust: Trust::External,
        is_bot: true,
    }
}

/// Visibility name of a hook as a place that events come from.
pub fn channel(hook: &str) -> String {
    format!("channel:webhook/{hook}")
}

/// Where a hook leads now, with the names its visibility rule may have.
pub struct Reach {
    pub address: Address,
    pub names: Vec<String>,
}

/// `None` when the target is gone, not an agent anyone knows, or a webhook again.
pub async fn reach(app: &SharedApp, hub: &Hub, to: &str) -> Result<Option<Reach>> {
    let address = match targets::resolve(app, &Caller::system(&hub.block), to).await {
        Ok(address) => address,
        Err(e) if e.status == 500 => return Err(e),
        Err(_) => return Ok(None),
    };
    let usable = match &address {
        Address::Agent { name, .. } => agents::is_known(app, name)?,
        Address::Block { block, .. } => *block != hub.block,
        Address::Owner | Address::Project { .. } => true,
    };
    if !usable {
        return Ok(None);
    }
    let text = address.text();
    let row = targets::find(app, &text).await?;
    let names = row.map_or_else(|| vec![format!("target:{text}")], |row| visibility::target_names(&row, None));
    Ok(Some(Reach { address, names }))
}

async fn dispatch(app: &SharedApp, hub: &Hub, hook: &Hook, job: &Job) -> Result<Outcome> {
    let Some(settings) = hook.inbound().filter(|_| hook.revoked_at.is_none()) else {
        return Ok(Outcome::new("dropped", "webhook revoked"));
    };
    if util::now() - job.accepted_at > MEMORY_S {
        return Ok(Outcome::new("dropped", "delivery expired"));
    }
    let sender = sender(hub, &hook.name);
    if !visibility::allows(app, &sender, &[channel(&hook.name)])? {
        return Ok(Outcome::new("dropped", "channel access restricted"));
    }
    let Some(reach) = reach(app, hub, &settings.to).await? else {
        return noted(app, &sender, hook, job, None, Outcome::new("failed", "target is unavailable"));
    };
    if !visibility::allows(app, &sender, &reach.names)? {
        let done = Outcome::new("context", "target access restricted");
        return noted(app, &sender, hook, job, Some(&reach.address), done);
    }
    match send(app, &sender, hook, job, &reach.address).await? {
        Some(sent) if sent["woke"] == true => Ok(Outcome::new("woke", "")),
        Some(_) => Ok(Outcome::new("not_woken", "target did not wake")),
        None => noted(app, &sender, hook, job, Some(&reach.address), Outcome::new("failed", "target delivery failed")),
    }
}

/// `None` when the target refused the message.
async fn send(app: &SharedApp, from: &Sender, hook: &Hook, job: &Job, to: &Address) -> Result<Option<Value>> {
    let begun = conversations::get(app, &job.handle)?;
    if begun.is_some_and(|c| !c.is_mailbox()) {
        // The process stopped while a block was sending this. It may have gone out, so it is not sent again.
        return Ok(None);
    }
    let sent = messaging::inbound(
        app,
        messaging::Inbound {
            sender: from.clone(),
            to: to.text(),
            project: hook.project.clone(),
            subject: job.message.subject.clone(),
            text: job.message.text.clone(),
            title: Some(job.message.title.clone()),
            // Nothing goes back to a webhook, but the event may be answered to finish it.
            origin: json!({"block": from.block, "space": from.space, "place": from.place}),
            handle: Some(job.handle.clone()),
            files: vec![],
            extra: Map::new(),
        },
    )
    .await;
    match sent {
        Ok(sent) => Ok(Some(sent)),
        // A mailbox message is stored once however often it is tried.
        Err(e) if e.status == 500 && matches!(to, Address::Agent { .. } | Address::Owner) => Err(e),
        Err(e) => {
            tracing::warn!(hook = hook.name, "webhook event not sent: {e}");
            Ok(None)
        }
    }
}

// ---- Context notes ----

/// The agent that reads what this address receives, if there is one.
fn reader(app: &SharedApp, to: &Address) -> Result<Option<String>> {
    let address = match to {
        Address::Project { slug } => routes::resolve(app, None, Some(slug), None)?.to.unwrap_or_default(),
        other => other.text(),
    };
    let name = match address.splitn(3, ':').collect::<Vec<_>>()[..] {
        ["agent", name] => name.to_string(),
        [block, "routine", id] => match wakes::routine_named(app, id)?.filter(|r| r.block == block) {
            Some(routine) => routine.agent,
            None => return Ok(None),
        },
        // A persona or a device may stand for an agent of the same name.
        [_, _, id] => id.to_string(),
        _ => return Ok(None),
    };
    Ok(if agents::is_known(app, &name)? { Some(name) } else { None })
}

/// Leaves the event with the reader as a passive note that wakes nobody.
fn noted(
    app: &SharedApp,
    from: &Sender,
    hook: &Hook,
    job: &Job,
    to: Option<&Address>,
    done: Outcome,
) -> Result<Outcome> {
    let agent = to.map(|to| reader(app, to)).transpose()?.flatten();
    note(app, from, hook, job, agent.as_deref().unwrap_or("owner"))?;
    Ok(done)
}

fn note(app: &SharedApp, from: &Sender, hook: &Hook, job: &Job, agent: &str) -> Result<()> {
    let project = hook.project.clone();
    // Notes of one hook share a conversation per reader and project.
    let place = format!("{}|{agent}|{}", hook.id, project.as_deref().unwrap_or_default());
    let handle = format!("h_{}", &util::sha256_hex(place)[..16]);
    let hop = Provenance::hop(&from.id, &from.name, &from.block, from.trust);
    let author = json!({
        "kind": from.block, "id": from.id, "label": from.name, "block": from.block, "space": from.space,
        "place": from.place, "origin": from.block, "is_bot": from.is_bot, "trust": from.trust, "requester": hop,
        "chain": [hop],
    });
    if conversations::get(app, &handle)?.is_none() {
        let record = Conversation {
            handle: handle.clone(),
            owner: agent.into(),
            destination: MAILBOX.into(),
            ref_: Some(from.block.clone()),
            project: project.clone(),
            title: Some(format!("Webhook {}", hook.name)),
            target: Some(format!("agent:{agent}")),
            status: "delivered".into(),
            from: author.clone(),
            ..Default::default()
        };
        conversations::create(app, record)?;
    }
    let text = format!("{}\n\nThis event is background information. It asks nothing of you.", job.message.text);
    let body = json!({
        "subject": job.message.subject, "text": text, "from": author, "trust": from.trust, "requester": hop,
        "chain": [hop], inbox::FRAMED: true,
    });
    let item = inbox::NewItem {
        owner: agent.into(),
        handle,
        destination: MAILBOX.into(),
        kind: "context".into(),
        project,
        body: body.as_object().cloned().unwrap_or_default(),
    };
    inbox::push(app, item).map(|_| ())
}
