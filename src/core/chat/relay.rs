//! Posts: answers going back to the chat they belong to, and the post tool.

use super::{Directory, Outbound, Persona, Transport, ledger, notices, outbox::Place, ports};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Reply,
    core::{audit, modes},
    text,
    types::*,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Reads a member of an origin as text.
fn at<'a>(origin: &'a Value, key: &str) -> &'a str {
    origin[key].as_str().unwrap_or_default()
}

fn connected(app: &SharedApp, block: &str) -> Result<Arc<dyn Transport>> {
    super::transport(app, block).ok_or_else(|| Error::conflict(format!("{block} is not connected.")))
}

fn failure_key(block: &str, space: &str) -> String {
    format!("chat_reply:{block}:{space}")
}

/// Body of `Block::relay`: posts an answer into the thread its conversation came from.
///
/// Returns `{message, channel, root}`, or `{withheld: <why>}` when it may not be posted, `{skipped: "empty"}` when there
/// is nothing to post. `from` may carry the speaking agent as `agent`; the conversation's target is used otherwise.
pub async fn relay(app: &SharedApp, block: &str, origin: &Value, reply: Reply, from: &Value) -> Result<Value> {
    let body = text::unframe(&reply.text).trim();
    if body.is_empty() {
        return Ok(json!({"skipped": "empty"}));
    }
    let transport = connected(app, block)?;
    let result = Relay { app, block, origin, transport: transport.as_ref() }.run(body, from).await;
    let (space, handle) = (at(origin, "space"), at(origin, "handle"));
    let title = transport.platform().title;
    match &result {
        Ok(out) if out["withheld"].is_string() => {
            let text = format!("A reply in {title} ({space}) was withheld.");
            let data = json!({"block": block, "space": space, "conversation": handle, "reason": out["withheld"]});
            notices::raise(app, &failure_key(block, space), &text, data);
        }
        Ok(_) => notices::clear(app, &failure_key(block, space)),
        Err(e) => {
            let text = format!("A reply in {title} ({space}) could not be posted.");
            let data = json!({"block": block, "space": space, "conversation": handle, "error": e.code});
            notices::raise(app, &failure_key(block, space), &text, data);
        }
    }
    result
}

struct Relay<'a> {
    app: &'a SharedApp,
    block: &'a str,
    origin: &'a Value,
    transport: &'a dyn Transport,
}

impl Relay<'_> {
    fn at(&self, key: &str) -> &str {
        at(self.origin, key)
    }

    fn withheld(&self, why: &str) -> Result<Value> {
        let who = Caller::system(self.block);
        let target = format!("{}/{}", self.at("space"), self.at("channel"));
        let entry = audit::Entry::by(&who, self.block, "reply").target(target).outcome("withheld", why);
        audit::record(self.app, audit::Entry { conversation: self.handle(), ..entry });
        Ok(json!({"withheld": why}))
    }

    fn handle(&self) -> Option<String> {
        Some(self.at("handle")).filter(|h| !h.is_empty()).map(str::to_string)
    }

    fn sender(&self) -> Sender {
        let slack = self.transport.platform().native_commands == Some("slack");
        let user = self.at("user");
        Sender {
            id: if slack { user.into() } else { format!("{}:{user}", self.transport.cfg().kind) },
            name: self.at("user_name").into(),
            block: self.block.into(),
            space: self.at("space").into(),
            place: self.at("place").into(),
            trust: Trust::parse(self.at("trust")),
            is_bot: false,
        }
    }

    async fn run(&self, body: &str, from: &Value) -> Result<Value> {
        let (space, channel, root) = (self.at("space"), self.at("channel"), self.at("root"));
        let slack = self.transport.platform().native_commands == Some("slack");
        let settings = super::space_settings(self.app, self.block, space)
            .ok_or_else(|| Error::not_found(format!("no space '{space}' in {}", self.block)))?;
        let dir = Directory::load(self.app, self.transport.cfg()).await?;
        let target = dir.lookup(self.at("target_address")).cloned();
        let place = Place::of(self.origin);
        let sender = self.sender();
        let stranger = sender.trust != Trust::Owner;
        let restricted = self.origin["mode"].is_string();

        let mut body = body.to_string();
        if restricted {
            let now = place.mode(self.app, self.block)?;
            let was: Vec<&str> =
                self.origin["actions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !now.is_restricted() || !now.allows("reply") || !was.contains(&"reply") {
                return self.withheld("The channel mode no longer allows a reply.");
            }
            if slack && now.mode != self.at("mode") {
                return self.withheld("The channel mode changed.");
            }
            if self.at("mode") == "assist" || now.mode == "assist" {
                body = limit(&body, modes::assist_limit(self.app), slack);
            }
        }
        let hidden = stranger && self.at("chat_kind") != "dm" && {
            let gone = || vec![format!("target:{}", self.at("target"))];
            let names = target.as_ref().map_or_else(gone, |t| super::target_resources(t, None));
            let private = ports::is_private(self.app, &names)? && !ports::is_private(self.app, &place.resources())?;
            let unseen =
                || Ok::<_, Error>(!place.visible(self.app, &sender)? || !ports::allows(self.app, &sender, &names)?);
            private || (restricted && slack && unseen()?)
        };
        let persona = self.speaker(&dir, target.as_ref(), from);
        let mut out = Outbound {
            space: space.into(),
            channel: channel.into(),
            thread: self.origin["thread"].as_str().map(str::to_string),
            root: Some(root.to_string()).filter(|r| !r.is_empty()),
            reply_to: Some(self.at("message").to_string()).filter(|m| !m.is_empty()),
            text: body,
            persona: Some(persona),
            conversation: self.handle(),
            data: self.origin["data"].clone(),
            ..Outbound::default()
        };
        if hidden {
            if restricted {
                return self.withheld("The target is private now.");
            }
            let owner = settings.owner_ids.first();
            let direct = match owner {
                Some(owner) => self.transport.direct(self.app, space, owner).await?,
                None => None,
            };
            let Some(direct) = direct else { return self.withheld("The target is private now.") };
            let name = out.persona.as_ref().map(|p| p.name.clone()).unwrap_or_default();
            out.text = format!("Reply from {name} to a message in a shared channel\n\n{}", out.text);
            out = Outbound { channel: direct, thread: None, root: None, reply_to: None, data: Value::Null, ..out };
        } else if !self.is_counted(from)?
            && !ledger::count_turn(self.app, &ledger::turn_key([self.block, space, channel, root]))?
        {
            return Err(ledger::paused_error(self.handle().as_deref().unwrap_or("This thread")));
        }
        let sent = publish(self.app, self.transport, &settings, out).await?;
        self.app.store.kv_delete(super::AWAY, &format!("{}:{}", self.block, self.at("target_address")))?;
        if self.at("mode") == "triage" {
            let entry = audit::Entry::by(&Caller::system(self.block), self.block, "triage.reply");
            let entry = entry.target(format!("{space}/{channel}"));
            audit::record(self.app, audit::Entry { conversation: self.handle(), ..entry });
        }
        Ok(sent)
    }

    /// Messaging counts what the recipient of a mailbox message answers, but not the answers of blocks, nor those that
    /// come back from where the message was handed on.
    fn is_counted(&self, from: &Value) -> Result<bool> {
        let c = ports::conversation(self.app, self.at("handle"))?;
        Ok(c.is_some_and(|c| c.is_mailbox() && from["agent"] == c.owner))
    }

    /// The target the conversation was sent to; for one that is gone, the agent that answered.
    fn speaker(&self, dir: &Directory, target: Option<&Target>, from: &Value) -> Persona {
        if let Some(target) = target {
            return super::persona_of(dir, target);
        }
        let agent = from["agent"].as_str().unwrap_or_default();
        if let Some(target) = dir.lookup(&format!("agent:{agent}")) {
            return super::persona_of(dir, target);
        }
        let name = [self.at("target_name"), agent, "crabwire"].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
        Persona {
            address: self.at("target_address").into(),
            slug: name.into(),
            name: name.into(),
            ..Persona::default()
        }
    }
}

fn limit(body: &str, max: usize, mark: bool) -> String {
    if mark { crate::util::clip(body, max) } else { body.chars().take(max).collect() }
}

/// Applies the loop guard, signs, splits, sends and records one post.
async fn publish(app: &SharedApp, transport: &dyn Transport, space: &super::Space, mut out: Outbound) -> Result<Value> {
    let block = &transport.cfg().name;
    let guarded = !transport.has_write_gate();
    let allowed = |root: &str| {
        let thread = ledger::thread_key(&out.channel, root);
        ledger::allow_post(app, block, &space.label, &thread, space.bot_posts_per_hour)
    };
    if let (true, Some(root)) = (guarded, &out.root)
        && !allowed(root)?
    {
        return Err(Error::rate_limited(format!(
            "The loop guard stopped this post: the thread already has {} posts from crabwire in the last hour.",
            space.bot_posts_per_hour
        )));
    }
    let persona = out.persona.clone().unwrap_or_default();
    let mut body = out.text.clone();
    if !transport.platform().persona && !persona.name.is_empty() {
        // Outside threads the channel is the conversation people read.
        let thread = out.thread.as_ref().and(out.root.as_deref()).unwrap_or(&out.channel);
        let last = ledger::speaker(app, block, &space.label, &out.channel, thread)?;
        if last.as_deref() != Some(&persona.name) {
            body = transport.sign(&persona.name, &body);
        }
        ledger::set_speaker(app, [block, &space.label, &out.channel, thread], &persona.name)?;
    }
    let mut ids: Vec<String> = vec![];
    let target = Some(persona.address.as_str()).filter(|a| !a.is_empty());
    for (part, text) in transport.split(&body).into_iter().enumerate() {
        out = Outbound { text, part, previous: ids.last().cloned(), ..out };
        let id = transport.post(app, &out).await?;
        let root = out.root.clone().unwrap_or_else(|| ids.first().unwrap_or(&id).clone());
        let conversation = out.conversation.as_deref();
        ledger::record_post(app, block, &space.label, &out.channel, Some(&root), &id, target, conversation)?;
        ids.push(id);
    }
    if let (true, None, Some(first)) = (guarded, &out.root, ids.first()) {
        // A post without a thread starts one and is the first of its hourly number.
        let thread = ledger::thread_key(&out.channel, first);
        ledger::allow_post(app, block, &space.label, &thread, space.bot_posts_per_hour)?;
    }
    let root = out.root.or_else(|| ids.first().cloned());
    let message = if ids.len() == 1 { json!(ids[0]) } else { json!(ids) };
    Ok(json!({"message": message, "channel": out.channel, "root": root}))
}

#[derive(Deserialize)]
struct PostArgs {
    space: String,
    channel: String,
    text: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    persona: String,
    /// Conversation of a limited wake.
    #[serde(default)]
    conversation: Option<String>,
}

/// Body of `<block>_post`: `{space, channel, text, thread, persona}` to `{message, channel, root}`.
pub async fn post(app: &SharedApp, block: &str, who: &Caller, args: Value) -> Result<Value> {
    let a: PostArgs = crate::types::args(args)?;
    let transport = connected(app, block)?;
    let cfg = transport.cfg();
    let title = transport.platform().title;
    if !who.trust.is_owner_level() {
        return Err(Error::forbidden(format!("Posting to {title} needs a key with owner trust.")));
    }
    let (space, channel) = (a.space.trim(), a.channel.trim());
    if !super::granted_spaces(app, cfg, who).iter().any(|s| s == space) {
        return Err(Error::forbidden(format!("agent {} has no grant on {block} space '{space}'", who.agent)));
    }
    let settings = super::space_settings(app, block, space)
        .ok_or_else(|| Error::not_found(format!("no space '{space}' in {block}")))?;
    if !transport.is_channel(channel) {
        return Err(Error::invalid(format!("channel must be a {} channel or chat id", title.to_lowercase())));
    }
    let body = a.text.trim();
    if body.is_empty() {
        return Err(Error::invalid("text is empty"));
    }
    let thread = Some(a.thread.trim().to_string()).filter(|t| !t.is_empty());
    modes::check_action(app, who, block, "comment", a.conversation.as_deref())?;
    let limited = match a.conversation {
        Some(handle) if modes::restriction(app, &handle)?.is_some() => Some(handle),
        _ => None,
    };
    if let Some(handle) = &limited {
        check_place(app, handle, [block, space, channel], thread.as_deref())?;
    }
    if let Some(cap) = cfg.raw["daily_cap"].as_u64()
        && audit::count_today(app, block, &["post", "reply"])? >= cap
    {
        return Err(Error::rate_limited(format!("{block} reached its daily_cap of {cap} posts.")));
    }
    if let Some(root) = &thread
        && !ledger::count_turn(app, &ledger::turn_key([block, space, channel, root]))?
    {
        return Err(ledger::paused_error("This thread"));
    }
    let dir = Directory::load(app, cfg).await?;
    let persona = match a.persona.trim() {
        "" => own_persona(&dir, who),
        slug => dir
            .by_slug(slug)
            .map(|t| super::persona_of(&dir, t))
            .ok_or_else(|| Error::not_found(format!("persona: no target '{slug}'; see targets")))?,
    };
    let out = Outbound {
        space: space.into(),
        channel: channel.into(),
        root: thread.clone(),
        thread,
        text: body.into(),
        persona: Some(persona),
        conversation: limited.clone(),
        ..Outbound::default()
    };
    let result = publish(app, transport.as_ref(), &settings, out).await;
    let entry = audit::Entry::by(who, block, "post").target(format!("{space}/{channel}"));
    if let (Some(handle), Ok(_)) = (limited, &result) {
        audit::record(app, audit::Entry { action: "triage.comment".into(), ..entry.clone() }.conversation(handle));
    }
    audit::record(
        app,
        match &result {
            Ok(_) => entry,
            Err(e) => entry.outcome("failed", e.code),
        },
    );
    result
}

/// A comment allowed by a limited conversation belongs where that conversation is.
fn check_place(app: &SharedApp, handle: &str, place: [&str; 3], thread: Option<&str>) -> Result<()> {
    let origin = ports::conversation(app, handle)?.map(|c| c.origin).unwrap_or_default();
    let here = ["block", "space", "channel"].iter().zip(place).all(|(key, given)| origin[key] == given);
    let same_thread = thread.is_none_or(|t| origin["root"] == t || origin["thread"] == t);
    if here && same_thread {
        return Ok(());
    }
    Err(Error::forbidden("This conversation allows comments only in its own channel and thread."))
}

fn own_persona(dir: &Directory, who: &Caller) -> Persona {
    let address = format!("agent:{}", who.agent);
    match dir.lookup(&address) {
        Some(target) => super::persona_of(dir, target),
        None => {
            let name = if who.label.is_empty() { &who.agent } else { &who.label };
            Persona { address, slug: who.agent.clone(), name: name.clone(), ..Persona::default() }
        }
    }
}

/// Body of `<block>_reply`: `reference` is a handle or `<space>:<channel>[:<root>]`. Returns `{message, channel, root}`.
pub async fn reply_ref(
    app: &SharedApp,
    block: &str,
    who: &Caller,
    reference: &str,
    text: &str,
    final_: bool,
) -> Result<Value> {
    let transport = connected(app, block)?;
    let not_yours = || Error::forbidden("You can reply only to conversations in your own inbox.");
    let reference = reference.trim();
    let mine = |handle: &str| -> Result<Option<Value>> {
        let found = ports::conversation(app, handle)?;
        Ok(found.filter(|c| c.owner == who.agent && c.origin["block"] == block).map(|c| c.origin))
    };
    let (handle, origin) = if reference.starts_with("h_") {
        (reference.to_string(), mine(reference)?.ok_or_else(not_yours)?)
    } else {
        let (space, rest) = reference.split_once(':').filter(|(_, rest)| !rest.is_empty()).ok_or_else(|| {
            Error::invalid("ref: use a handle, or <space>:<channel>[:<root>]; a space alone is not enough")
        })?;
        let (channel, root) = transport.split_ref(rest);
        let mut found = None;
        for handle in ledger::handles_at(app, block, space, &channel, root.as_deref())? {
            if let Some(origin) = mine(&handle)? {
                found = Some((handle, origin));
                break;
            }
        }
        found.ok_or_else(not_yours)?
    };
    let args = json!({"conversation": handle, "text": text, "final": final_});
    let sent = ports::reply(app, who, args).await?;
    let (space, channel, root) = (at(&origin, "space"), at(&origin, "channel"), at(&origin, "root"));
    let message = match &sent["message"] {
        Value::Null => ledger::last_post(app, block, space, channel, root)?.map(|p| p.message).into(),
        message => message.clone(),
    };
    Ok(json!({"message": message, "channel": channel, "root": root}))
}
