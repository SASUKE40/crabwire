//! What the owner sees about the connection, and what is left to do.

use super::{Bot, Telegram, inbound, lock};
use crate::{
    Result,
    app::SharedApp,
    core::{chat, claims, modes},
};
use serde_json::{Value, json};

const BOT_FATHER: &str = "https://t.me/BotFather";
pub const IN_USE: &str =
    "This bot already sends messages to another program. Create a new bot for crabwire in BotFather.";

pub fn has_env_token(block: &Telegram, app: &SharedApp) -> bool {
    app.cfg.env(&block.token_env()).is_some()
}

/// Why the bot receives nothing, while another program has its messages.
pub fn receiver_issue(block: &Telegram, app: &SharedApp) -> Option<String> {
    lock(&block.link).in_use.then(|| match has_env_token(block, app) {
        true => format!("{IN_USE} Open a new token link from {} and save the new token.", block.tool("provision")),
        false => IN_USE.to_string(),
    })
}

/// `connected`, `in_use_elsewhere`, `not_configured` or `disconnected`.
pub fn state(block: &Telegram, app: &SharedApp) -> &'static str {
    let (in_use, connected) = {
        let link = lock(&block.link);
        (link.in_use, link.connected)
    };
    match () {
        () if in_use => "in_use_elsewhere",
        () if connected => "connected",
        () if block.token(app).is_none() => "not_configured",
        () => "disconnected",
    }
}

/// True when people other than the owner are read in this group or in one of its topics, without a mention.
pub fn listens(block: &Telegram, app: &SharedApp, chat: i64, space: &chat::Space, title: &str) -> Result<bool> {
    let id = chat.to_string();
    let topics = format!("{id}:");
    let mut places = vec![];
    places.extend(space.raw["channels"].as_object().into_iter().flatten().map(|(key, _)| key.clone()));
    places.extend(modes::overridden(app, block.name(), &space.label)?);
    places.extend(space.listen.iter().cloned());
    places.retain(|place| place.starts_with(&topics));
    let hash = format!("#{title}");
    let general: Vec<&str> = if title.is_empty() { vec![&id] } else { vec![&id, &hash] };
    let project = chat::mapped_project(space, &general);
    let reads = |names: &[&str]| -> Result<bool> {
        let mode = modes::effective(app, block.name(), &space.label, names, project.as_deref())?;
        Ok(matches!(mode.mode.as_str(), "watch" | "assist" | "triage"))
    };
    for place in &places {
        let names: Vec<&str> = std::iter::once(place.as_str()).chain(general.iter().copied()).collect();
        if reads(&names)? {
            return Ok(true);
        }
    }
    reads(&general)
}

/// Steps left for the owner, in order. Empty when nothing is.
pub fn missing(block: &Telegram, app: &SharedApp) -> Result<Vec<String>> {
    if let Some(issue) = receiver_issue(block, app) {
        return Ok(vec![issue]);
    }
    let (bot, groups) = {
        let link = lock(&block.link);
        (link.bot.clone(), link.groups.clone())
    };
    let mut out = vec![];
    if block.token(app).is_none() {
        out.push(format!("no bot token: open the link from {}", block.tool("provision")));
    } else if chat::token_is_rejected(app, &block.cfg)? {
        out.push(format!("Replace the {} credential for {}.", block.token_env(), block.name()));
    }
    if bot.is_some_and(|b| b.privacy_mode) {
        for (&chat, label) in &block.groups {
            let title = groups.get(&chat).map_or("", |g| g.title.as_str());
            if let Some(space) = block.space(label)
                && listens(block, app, chat, space, title)?
            {
                out.push(
                    "in @BotFather: /setprivacy, choose the bot, Disable, then remove and re-add the bot to the group"
                        .into(),
                );
                break;
            }
        }
    }
    for (chat, label) in &block.groups {
        if groups.get(chat).is_some_and(|g| !g.reachable) {
            out.push(format!("add the bot to {label} chat {chat}"));
        }
    }
    for space in block.spaces.iter().filter(|s| s.owner_ids.is_empty()) {
        out.push(format!(
            "set blocks.{}.spaces.{}.owner_ids (DM the bot and look up your id in {})",
            block.name(),
            space.label,
            block.tool("status")
        ));
    }
    Ok(out)
}

pub fn setup(block: &Telegram, app: &SharedApp) -> Result<Value> {
    let bot = block.bot();
    let url = bot.as_ref().map(|b| format!("https://t.me/{}", b.username));
    let token = chat::bot_token(app, &block.cfg);
    let seen: Vec<Value> = unassigned(block, app)?
        .into_iter()
        .map(|(id, title, kind)| json!({"id": id, "title": title, "type": kind}))
        .collect();
    Ok(json!({
        "bot_father_url": BOT_FATHER,
        "bot_url": url,
        "add_to_group_url": url.as_ref().map(|url| format!("{url}?startgroup=crabwire")),
        "bot": bot.as_ref().map(|Bot { id, username, name, .. }| json!({"id": id, "username": username, "name": name})),
        "privacy_mode": bot.as_ref().map(|b| b.privacy_mode),
        "token_source": token.map(|t| t.source),
        "claim_pending": claims::has_open_link(app, &block.token_env())?,
        "seen_chats": seen,
        "steps": [
            format!("Open {BOT_FATHER}, send /newbot and answer its questions."),
            format!("Save the token on the page that {} links to.", block.tool("provision")),
            "Write to the bot, so that your account can be set as the owner.",
            "Add the bot to a group and name it there with @ to reach an agent.",
        ],
    }))
}

/// Chats seen lately that no space lists: private ones, and groups to assign.
pub fn unassigned(block: &Telegram, app: &SharedApp) -> Result<Vec<(i64, String, String)>> {
    let mut seen = inbound::seen_chats(app, block.name())?;
    seen.retain(|(id, ..)| !block.groups.contains_key(id));
    Ok(seen)
}

/// The members of `<block>_status` that only this block knows.
pub fn own(block: &Telegram, app: &SharedApp) -> Result<Value> {
    let mut out = json!({
        "connected": lock(&block.link).connected,
        "missing": missing(block, app)?,
        "setup": setup(block, app)?,
        "avatar": block.avatar(app)?,
        "transport_health": block.health.json(),
    });
    if lock(&block.link).in_use {
        out["state"] = "in_use_elsewhere".into();
    }
    Ok(out)
}

pub fn health(block: &Telegram, app: &SharedApp, owner: bool) -> Value {
    let state = state(block, app);
    let missing = missing(block, app).unwrap_or_else(|e| {
        tracing::warn!(block = block.name(), "open steps not worked out: {e}");
        vec![]
    });
    let transport = block.health.json();
    let mut problems: Vec<String> = receiver_issue(block, app).into_iter().collect();
    if chat::token_is_rejected(app, &block.cfg).unwrap_or(false) {
        problems.push(format!("Telegram refused the bot token of {}.", block.name()));
    }
    if transport["degraded"] == true {
        problems.push("Telegram has not answered for two minutes.".into());
    }
    let mut out = json!({
        "online": state == "connected" && transport["degraded"] == false,
        "configured": state != "not_configured",
        "state": state,
        "next_step": missing.first(),
        "problems": problems,
    });
    if owner {
        out["missing"] = json!(missing);
        out["transport_health"] = transport;
    }
    out
}
