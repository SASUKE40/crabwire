//! Slack messages and `/crabwire` on their way in: what they are, who wrote them, and what the sender is told.

use super::{
    Slack,
    config::{Identity, is_channel_id, is_ts, is_user_id},
    events::{self, Audience},
    lock,
    poll::seconds,
    workspace::Live,
};
use crate::{
    Result,
    app::SharedApp,
    core::{
        chat::{self, Message, Outcome, Platform, Transport},
        modes::{self, Mode},
        notices,
    },
    text,
    types::Trust,
};
use serde_json::{Map, Value, json};
use std::{sync::Arc, time::Duration};
use url::Url;

pub const KINDS: &[&str] = &["watched", "mention", "dm"];
const SUBTYPES: &[&str] = &["bot_message", "thread_broadcast", "file_share", "me_message"];
const ANSWER: Duration = Duration::from_secs(10);
const REFUSED: &str = "Ask the owner to run this command here.";
/// Slack does not send a confirmed event again, so a failure is retried here.
const RETRIES: [u64; 2] = [2, 10];
const TRIGGERS: usize = 1000;

/// A Slack message that concerns crabwire.
struct Incoming {
    id: String,
    /// `None` when only a mode, a listen setting or its thread makes it interesting.
    kind: Option<&'static str>,
    channel: String,
    channel_name: Option<String>,
    ts: String,
    /// Root of the thread it is in.
    thread: Option<String>,
    user: String,
    user_name: String,
    is_bot: bool,
    /// Slack's name for a message that is not plain text.
    subtype: Option<String>,
    owner: bool,
    dm: bool,
    addressed: bool,
    text: String,
    truncated: bool,
    files: usize,
    link: Option<String>,
    mode: Option<Mode>,
}

pub async fn event(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, event: &Value) {
    let mut result = message(slack, app, live, event).await;
    for pause in RETRIES {
        if result.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(pause)).await;
        result = message(slack, app, live, event).await;
    }
    if let Err(e) = result {
        live.note_error("event", e.code);
        tracing::error!(space = live.label(), code = e.code, "Slack event not handled: {e}");
    }
}

/// Handles one message. After an error the same message may be given again.
pub async fn message(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, event: &Value) -> Result<()> {
    let Some(incoming) = classify(slack, app, live, event).await? else { return Ok(()) };
    let platform = slack.platform();
    let outcome = chat::handle(app, &platform, &live.ws.space, incoming.message(slack, live)).await?;
    if matches!(outcome.result.as_str(), "duplicate" | "consumed") {
        return Ok(());
    }
    settle(slack, app, live, &incoming, &outcome).await
}

/// Reads an event. `None` for everything that is not a message for us to look at, our own posts among it.
async fn classify(slack: &Slack, app: &SharedApp, live: &Live, event: &Value) -> Result<Option<Incoming>> {
    let text = |key: &str| event[key].as_str().unwrap_or_default();
    let mentioned = text("type") == "app_mention";
    let subtype = event["subtype"].as_str().is_none_or(|s| SUBTYPES.contains(&s));
    if !(mentioned || text("type") == "message") || !subtype || event["hidden"] == true {
        return Ok(None);
    }
    let (channel, ts) = (text("channel"), text("ts"));
    if !is_channel_id(channel) || !is_ts(ts) {
        return Ok(None);
    }
    let bot_id = [&event["bot_id"], &event["bot_profile"]["id"]].into_iter().find_map(Value::as_str);
    let Some(user) = event["user"].as_str().filter(|u| !u.is_empty()).or(bot_id) else { return Ok(None) };
    if is_own(slack, app, live, event, user, bot_id).await? {
        return Ok(None);
    }
    let bot = live.account(Identity::Bot);
    let dm = event["channel_type"].as_str().map_or(channel.starts_with('D'), |t| t == "im");
    if dm && !live.ws.has_bot() {
        return Ok(None);
    }
    let owner = live.ws.space.owner_ids.iter().any(|id| id == user);
    if dm && !owner && live.ws.dms_off {
        chat::count_drop(app, &slack.cfg.name, live.label(), None, chat::reason::OFF)?;
        return Ok(None);
    }
    let known = if dm { None } else { Some(slack.channel(app, live, channel).await) };
    let channel_name = known.map(|c| c.name).filter(|n| !n.is_empty());
    let body = text("text");
    let names_us = bot.as_ref().is_some_and(|b| mentions(body, &b.user_id));
    let kind = if mentioned {
        Some("mention")
    } else if dm {
        Some("dm")
    } else if names_us {
        Some("mention")
    } else {
        is_watched(live, channel, channel_name.as_deref()).then_some("watched")
    };
    let thread = event["thread_ts"].as_str().filter(|root| *root != ts && is_ts(root));
    let to_bot = bot.as_ref().is_some_and(|b| event["parent_user_id"] == b.user_id.as_str());
    let addressed = matches!(kind, Some("mention" | "dm")) || (thread.is_some() && to_bot);
    let mode = if owner || dm { None } else { mode_of(slack, app, live, channel, channel_name.as_deref())? };
    let is_bot = bot_id.is_some() || text("subtype") == "bot_message";
    if kind.is_none() && thread.is_none() && mode.is_none() {
        let awaited = is_bot && chat::is_awaited(app, &slack.cfg.name, live.label(), channel, user)?;
        if !awaited {
            return Ok(None);
        }
    }
    let body = bot.map_or_else(|| body.to_string(), |b| without_mention(body, &b.user_id));
    let max = slack.set.max_text;
    let truncated = body.chars().count() > max;
    let user_name = match event["username"].as_str().or(event["bot_profile"]["name"].as_str()) {
        Some(name) if bot_id.is_some() => name.to_string(),
        _ => slack.user_name(app, live, user).await,
    };
    Ok(Some(Incoming {
        id: format!("{}:{channel}:{ts}", live.ws.team_id),
        kind,
        channel: channel.into(),
        channel_name,
        ts: ts.into(),
        thread: thread.map(str::to_string),
        user: user.into(),
        user_name: live.ws.space.known.get(user).cloned().unwrap_or(user_name),
        is_bot,
        subtype: event["subtype"].as_str().map(str::to_string),
        owner,
        dm,
        addressed,
        text: if truncated { body.chars().take(max).collect() } else { body },
        truncated,
        files: event["files"].as_array().map_or(0, Vec::len),
        link: live.permalink(channel, ts, thread),
        mode,
    }))
}

/// True for what crabwire itself posted, and for senders the settings leave out.
async fn is_own(
    slack: &Slack,
    app: &SharedApp,
    live: &Live,
    event: &Value,
    user: &str,
    bot_id: Option<&str>,
) -> Result<bool> {
    let skip = &live.ws.skip_user_ids;
    if skip.iter().any(|id| id == user || Some(id.as_str()) == bot_id) {
        return Ok(true);
    }
    if let Some(bot) = live.account(Identity::Bot)
        && (bot.user_id == user || (bot_id.is_some() && bot.bot_id.as_deref() == bot_id))
    {
        return Ok(true);
    }
    if let Some(app_id) = live.app_id()
        && [&event["app_id"], &event["bot_profile"]["app_id"]].into_iter().any(|v| *v == app_id.as_str())
    {
        return Ok(true);
    }
    let (channel, ts) = (event["channel"].as_str().unwrap_or_default(), event["ts"].as_str().unwrap_or_default());
    let recorded = || Ok(chat::find_post(app, &slack.cfg.name, live.label(), channel, ts)?.is_some());
    if recorded()? {
        return Ok(true);
    }
    if live.account(Identity::User).is_none_or(|a| a.user_id != user) {
        return Ok(false);
    }
    live.sent().await;
    recorded()
}

fn is_watched(live: &Live, id: &str, name: Option<&str>) -> bool {
    live.ws.watched.iter().any(|entry| match entry.strip_prefix('#') {
        Some(wanted) => name.is_some_and(|n| n.eq_ignore_ascii_case(wanted)),
        None => entry == "*" || entry == id,
    })
}

/// The mode for people other than the owner, when somebody chose one.
fn mode_of(slack: &Slack, app: &SharedApp, live: &Live, id: &str, name: Option<&str>) -> Result<Option<Mode>> {
    let hash = name.map(|n| format!("#{n}"));
    let names: Vec<&str> = std::iter::once(id).chain(hash.as_deref()).collect();
    let project = chat::mapped_project(&live.ws.space, &names);
    let mode = modes::effective(app, &slack.cfg.name, live.label(), &names, project.as_deref())?;
    Ok(modes::is_set(app, &mode).then_some(mode))
}

/// Byte ranges of `<@ID>` and `<@ID|name>`.
fn mention_ranges(body: &str, id: &str) -> Vec<(usize, usize)> {
    let start = format!("<@{id}");
    let end = |at: usize| {
        let rest = &body[at + start.len()..];
        (rest.starts_with('>') || rest.starts_with('|')).then(|| rest.find('>').map(|n| at + start.len() + n + 1))?
    };
    body.match_indices(&start).filter_map(|(at, _)| Some((at, end(at)?))).collect()
}

fn mentions(body: &str, id: &str) -> bool {
    !id.is_empty() && !mention_ranges(body, id).is_empty()
}

/// The text without the bot's mention. Everything else stays as it was written.
fn without_mention(body: &str, id: &str) -> String {
    let mut out = String::new();
    let mut from = 0;
    for (start, end) in mention_ranges(body, id) {
        let before = &body[from..start];
        if out.is_empty() && before.trim().is_empty() {
            let rest = body[end..].trim_start_matches([':', ',']);
            from = body.len() - rest.trim_start().len();
        } else {
            out.push_str(before.strip_suffix(' ').unwrap_or(before));
            from = end;
        }
    }
    out + &body[from..]
}

impl Incoming {
    fn trust(&self) -> Trust {
        if self.owner { Trust::Owner } else { Trust::External }
    }

    fn kind(&self) -> &'static str {
        self.kind.unwrap_or("watched")
    }

    /// Members of the inbox item that are particular to Slack.
    fn details(&self, slack: &Slack, live: &Live) -> Value {
        let mut out = json!({
            "event_id": self.id, "slack_kind": self.kind(), "truncated": self.truncated, "files": self.files,
            "from": {
                "kind": "slack", "block": slack.cfg.name, "workspace": live.label(), "team": live.ws.team_id,
                "channel": self.channel, "channel_name": self.channel_name, "user": self.user,
                "user_name": self.user_name, "is_bot": self.is_bot, "trust": self.trust(), "ts": self.ts,
                "thread_ts": self.thread, "permalink": self.link,
            },
        });
        if let Some(mode) = &self.mode {
            out["channel_mode"] = json!({"mode": mode.mode, "project": mode.project, "target": mode.target,
                                         "actions": mode.actions, "permalink": self.link});
        }
        out
    }

    fn message(&self, slack: &Slack, live: &Live) -> Message {
        let chat_kind = match self.kind {
            Some(kind @ ("mention" | "dm")) => kind,
            _ if self.addressed => "reply",
            _ => "listen",
        };
        Message {
            block: slack.cfg.name.clone(),
            space: live.label().into(),
            channel: self.channel.clone(),
            channel_name: self.channel_name.clone(),
            thread: self.thread.clone(),
            message_id: self.ts.clone(),
            user: self.user.clone(),
            user_name: self.user_name.clone(),
            is_bot: self.is_bot,
            text: self.text.clone(),
            chat_kind: chat_kind.into(),
            addressed: self.addressed,
            link: self.link.clone(),
            at: seconds(&json!(self.ts)),
            data: json!({"event": self.details(slack, live), "subtype": self.subtype}),
            ..Message::default()
        }
    }

    /// The inbox item as it would be for a message that reached nobody's inbox.
    fn item(&self, slack: &Slack, live: &Live) -> Map<String, Value> {
        let place = match (&self.channel_name, self.dm) {
            (_, true) => live.label().to_string(),
            (name, false) => format!("{} #{}", live.label(), name.as_ref().unwrap_or(&self.channel)),
        };
        let trust = self.trust();
        let shown = if self.dm { String::new() } else { place.split_once(' ').map_or("", |(_, name)| name).into() };
        let stranger = (!self.owner).then_some("external");
        let mut item = json!({
            "addressed_to_us": self.addressed, "trust": trust,
            "subject": chat::subject(&self.user_name, stranger, "in Slack", &shown, "asks", &self.text),
            "text": text::frame(trust, &self.user_name, &self.user, &place, "", &self.text),
        });
        if self.owner {
            item["raw_text"] = self.text.as_str().into();
        }
        let (Value::Object(mut item), Value::Object(details)) = (item, self.details(slack, live)) else {
            return Map::new();
        };
        item.extend(details);
        item
    }
}

/// What follows once a message was routed: the event list, sinks, a reaction and a private note.
async fn settle(slack: &Slack, app: &SharedApp, live: &Live, m: &Incoming, outcome: &Outcome) -> Result<()> {
    let ignored = outcome.result == "dropped" && outcome.reason.is_none();
    if m.kind.is_some() || !ignored {
        let mut item = m.item(slack, live);
        if let Some(address) = &outcome.target {
            let dir = chat::Directory::load(app, &slack.cfg).await?;
            let target = dir.lookup(address);
            item.insert("target".into(), target.map(chat::slug_of).into());
            item.insert("target_kind".into(), target.map(|t| t.kind.clone()).into());
        }
        if outcome.result == "context" {
            item.insert("context".into(), true.into());
        }
        let item = Value::Object(item);
        let agent = outcome.target.as_deref().and_then(|t| slack.agent_behind(app, t));
        let audience = match (m.dm, m.owner, agent) {
            (false, ..) => Audience::Workspace,
            (true, true, Some(agent)) => Audience::Agent(agent),
            _ => Audience::Owner,
        };
        events::record(app, &slack.cfg.name, &events::payload(&item), &audience)?;
        // The owner's own words in a watched channel wake nobody, but a sink may want them.
        if ignored && m.owner && !m.dm {
            slack.offer(app, &item, None).await?;
        }
    }
    if outcome.acknowledge {
        acknowledge(slack, app, live, m).await;
    }
    if let Some(notice) = outcome.notice.as_ref().filter(|_| !m.is_bot) {
        note(slack, app, live, m, notice).await;
    }
    Ok(())
}

/// The reaction that says a message was seen. Nobody is told when it fails.
async fn acknowledge(slack: &Slack, app: &SharedApp, live: &Live, m: &Incoming) {
    let (Some(name), Some(bot)) = (&live.ws.ack_reaction, live.account(Identity::Bot)) else { return };
    let params = json!({"channel": m.channel, "timestamp": m.ts, "name": name});
    if let Err(e) = slack.api.call(app, &bot.token, "reactions.add", &params).await {
        tracing::debug!(space = live.label(), code = e.code(), "reaction not added");
    }
}

/// Tells the sender something that nobody else sees.
async fn note(slack: &Slack, app: &SharedApp, live: &Live, m: &Incoming, text: &str) {
    let Some(bot) = live.account(Identity::Bot) else { return };
    let params = json!({"channel": m.channel, "user": m.user, "text": text, "thread_ts": m.thread});
    let limits = super::api::Limits { timeout: ANSWER, ..Default::default() };
    let sent = slack.api.call_with(app, &bot.token, "chat.postEphemeral", &params, limits).await;
    let key = format!("slack:note:{}", live.label());
    match sent {
        Ok(_) if m.owner => notices::clear(app, &key),
        Err(e) if m.owner => {
            let text = format!("Slack ({}) did not take a private note for you.", live.label());
            notices::raise(app, &key, &text, json!({"workspace": live.label(), "error": e.code()}));
        }
        _ => {}
    }
}

/// `/crabwire`.
pub async fn slash(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, payload: &Value) {
    let text = |key: &str| payload[key].as_str().unwrap_or_default();
    let (user, channel, trigger) = (text("user_id"), text("channel_id"), text("trigger_id"));
    let other_app = live.app_id().is_some_and(|id| !text("api_app_id").is_empty() && id != text("api_app_id"));
    let well_formed = is_user_id(user) && is_channel_id(channel) && !trigger.is_empty();
    if text("team_id") != live.ws.team_id || other_app || !well_formed || !slack.is_new(trigger) {
        return;
    }
    live.note_event();
    let answer = match command(slack, app, live, payload).await {
        Ok(answer) => answer,
        Err(e) => {
            live.note_error("/crabwire", e.code);
            tracing::error!(space = live.label(), code = e.code, "command not handled: {e}");
            Some("That did not work. Try again in a moment.".into())
        }
    };
    if let Some(answer) = answer
        && let Err(code) = respond(slack, app, live, text("response_url"), &answer).await
    {
        live.note_error("/crabwire answer", &code);
    }
}

async fn command(slack: &Slack, app: &SharedApp, live: &Live, payload: &Value) -> Result<Option<String>> {
    let text = |key: &str| payload[key].as_str().unwrap_or_default().to_string();
    let (user, channel) = (text("user_id"), text("channel_id"));
    let owner = live.ws.space.owner_ids.contains(&user);
    let dm = channel.starts_with('D');
    if dm && !owner {
        return Ok(Some(REFUSED.into()));
    }
    let channel_name = if dm { None } else { Some(slack.channel(app, live, &channel).await.name) };
    let user_name = slack.user_name(app, live, &user).await;
    let platform: Platform = slack.platform();
    let message = Message {
        block: slack.cfg.name.clone(),
        space: live.label().into(),
        channel_name: channel_name.filter(|n| !n.is_empty()),
        channel,
        message_id: text("trigger_id"),
        user,
        user_name,
        text: text("text"),
        chat_kind: if dm { "dm" } else { "mention" }.into(),
        addressed: true,
        native_command: true,
        ..Message::default()
    };
    let outcome = chat::handle(app, &platform, &live.ws.space, message).await?;
    if outcome.notice.is_some() || outcome.result == "duplicate" {
        return Ok(outcome.notice);
    }
    Ok(Some(match (outcome.result.as_str(), outcome.reason) {
        ("routed", _) => {
            let dir = chat::Directory::load(app, &slack.cfg).await?;
            let target = outcome.target.as_deref().and_then(|t| dir.lookup(t));
            format!("Sent to {}.", target.map_or_else(|| "its target".into(), chat::display))
        }
        (_, Some(reason)) if owner => format!("The message was not passed on: {reason}."),
        _ => REFUSED.into(),
    }))
}

impl Slack {
    /// False for a command that Slack delivered before.
    fn is_new(&self, trigger: &str) -> bool {
        let mut seen = lock(&self.triggers);
        if seen.iter().any(|t| t == trigger) {
            return false;
        }
        seen.push_back(trigger.into());
        if seen.len() > TRIGGERS {
            seen.pop_front();
        }
        true
    }
}

/// Answers a command or a click so that only the person who made it sees it. The error is a short code.
pub async fn respond(slack: &Slack, app: &SharedApp, live: &Live, url: &str, text: &str) -> Result<(), String> {
    let Some(url) = response_url(slack, live, url) else { return Err("bad_response_url".into()) };
    let body = json!({"response_type": "ephemeral", "replace_original": false, "text": super::api::escape(text)});
    match app.net.api.post(url).timeout(ANSWER).json(&body).send().await {
        Ok(answer) if answer.status().is_success() => Ok(()),
        Ok(answer) => Err(format!("http_{}", answer.status().as_u16())),
        Err(_) => Err("no_answer".into()),
    }
}

/// Only Slack's own addresses are called.
fn response_url(slack: &Slack, live: &Live, url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    let command = url.path().starts_with("/commands/");
    let host = url.host_str()?;
    let team = live.team_url().and_then(|u| Url::parse(&u).ok());
    let own_host = team.is_some_and(|t| t.host_str() == Some(host)) && host.ends_with(".slack.com");
    let slack_url =
        url.scheme() == "https" && url.port().is_none() && (host == "hooks.slack.com" || own_host && command);
    let stand_in = slack.api.is_stand_in(&url) && (command || url.path().starts_with("/actions/"));
    (slack_url || stand_in).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_leave_the_rest_alone() {
        let cut = |body| without_mention(body, "UBOT");
        assert_eq!(cut("<@UBOT> helper  check\n\nthis \n"), "helper  check\n\nthis \n");
        assert_eq!(cut(" <@UBOT|crabwire>: hello"), "hello");
        assert_eq!(cut("ask <@UBOT> about <@UBOT2>"), "ask about <@UBOT2>");
        assert_eq!(cut("no  mention "), "no  mention ");
        assert_eq!(cut("<@UBOT>"), "");
        assert!(mentions("x <@UBOT|n> y", "UBOT") && !mentions("x <@UBOT2> y", "UBOT"));
    }
}
