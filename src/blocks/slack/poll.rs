//! Reading channels at intervals, for workspaces without Socket Mode.

use super::{
    Slack,
    api::Failure,
    config::{Identity, is_ts},
    intake,
    workspace::{IntakeState, Live},
};
use crate::{
    Result,
    app::SharedApp,
    core::{chat, modes},
    util,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const BETWEEN: Duration = Duration::from_secs(1);
/// Pages of 100 messages read in one go after a long break.
const PAGES: usize = 10;
const LISTING_FOR_S: f64 = 600.0;

struct Source {
    channel: String,
    identity: Identity,
    /// In a listen channel the owner talks to people, not to crabwire.
    listen: bool,
}

pub async fn run(slack: Arc<Slack>, app: SharedApp, live: Arc<Live>) {
    loop {
        match round(&slack, &app, &live, BETWEEN).await {
            Ok(()) => {}
            Err(e) if e.is_terminal() => {
                live.note_error("polling", &e.code());
                live.set_intake(IntakeState::Unavailable);
                return;
            }
            Err(e) => {
                live.note_error("polling", &e.code());
                live.set_intake(IntakeState::Retrying);
            }
        }
        tokio::time::sleep(Duration::from_secs(live.ws.poll_seconds)).await;
    }
}

/// Reads every channel once. An error means that no channel could be read.
pub async fn round(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, pause: Duration) -> Result<(), Failure> {
    let key = format!("{}:{}", slack.cfg.name, live.label());
    let mut failed = None;
    let sources = sources(slack, app, live).await;
    for (i, source) in sources.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(pause).await;
        }
        match channel(slack, app, live, source).await {
            Ok(()) => failed = None,
            // One channel that cannot be read says nothing about the others.
            Err(Failure::Refused(code)) if is_about_channel(code) => live.note_error("conversations.history", code),
            Err(e) if e.is_terminal() => return Err(e),
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        None => {
            live.poll.ok(app, &key);
            live.set_intake(IntakeState::Connected);
            Ok(())
        }
        Some(e) => {
            live.poll.failed(app, &key, "Slack");
            Err(e)
        }
    }
}

fn is_about_channel(code: &str) -> bool {
    !matches!(code, "invalid_auth" | "token_revoked" | "token_expired" | "account_inactive" | "not_authed")
}

async fn sources(slack: &Slack, app: &SharedApp, live: &Live) -> Vec<Source> {
    for identity in [Identity::Bot, Identity::User] {
        if live.account(identity).is_some()
            && let Err(e) = slack.listing(app, live, identity, LISTING_FOR_S).await
        {
            live.note_error("conversations.list", &e.code());
        }
    }
    let own = if live.account(Identity::User).is_some() { Identity::User } else { live.primary() };
    let mut out: Vec<Source> = vec![];
    let mut add = |id: String, identity, listen| {
        if !out.iter().any(|s| s.channel == id) {
            out.push(Source { channel: id, identity, listen });
        }
    };
    let listen = live.named(&live.ws.listen).0;
    for channel in live.named(&live.ws.watched).0 {
        let listens = listen.iter().any(|l| l.id == channel.id);
        add(channel.id, own, listens);
    }
    listen.into_iter().for_each(|c| add(c.id, own, true));
    for channel in moded(app, slack, live) {
        add(channel, live.primary(), false);
    }
    out
}

/// Channels whose mode makes crabwire read along.
fn moded(app: &SharedApp, slack: &Slack, live: &Live) -> Vec<String> {
    let (block, space) = (slack.cfg.name.as_str(), &live.ws.space);
    let own = space.raw["channels"].as_object().into_iter().flatten().map(|(name, _)| name.clone());
    let mut list: Vec<String> = own.collect();
    list.extend(modes::overridden(app, block, &space.label).unwrap_or_default().into_iter().filter(|c| !c.is_empty()));
    if live.ws.has_bot() {
        list.push("*".into());
    }
    let reads = |id: &str, name: &str| {
        let name = format!("#{name}");
        let names = [id, name.as_str()];
        let project = chat::mapped_project(space, &names);
        let mode = modes::effective(app, block, &space.label, &names, project.as_deref());
        mode.is_ok_and(|mode| modes::is_set(app, &mode) && mode.mode != "off")
    };
    live.named(&list).0.into_iter().filter(|c| reads(&c.id, &c.name)).map(|c| c.id).collect()
}

fn cursor(app: &SharedApp, key: [&str; 3]) -> Result<Option<String>> {
    let sql = "SELECT ts FROM slack_cursors WHERE block=?1 AND workspace=?2 AND channel=?3";
    app.store.with(|c| Ok(c.query_row(sql, key, |r| r.get(0)).optional()?))
}

fn set_cursor(app: &SharedApp, [block, workspace, channel]: [&str; 3], ts: &str) -> Result<()> {
    let sql = "INSERT OR REPLACE INTO slack_cursors VALUES (?1,?2,?3,?4)";
    app.store.with(|c| Ok(c.execute(sql, params![block, workspace, channel, ts])?)).map(drop)
}

async fn channel(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, source: &Source) -> Result<(), Failure> {
    let key = [slack.cfg.name.as_str(), live.label(), &source.channel];
    let stored = |e: crate::Error| {
        tracing::warn!(channel = source.channel, "poll cursor: {e}");
        Failure::Unknown
    };
    let Some(oldest) = cursor(app, key).map_err(stored)? else {
        return set_cursor(app, key, &format!("{:.6}", util::now())).map_err(stored);
    };
    let Some(account) = live.account(source.identity) else { return Err(Failure::Unreachable) };
    let params = json!({"channel": source.channel, "oldest": oldest, "inclusive": false, "limit": 100});
    let mut messages = slack.api.pages(app, &account.token, "conversations.history", params, "messages", PAGES).await?;
    messages.retain(|m| m["ts"].as_str().is_some_and(is_ts));
    messages.sort_by_key(|m| order(m["ts"].as_str().unwrap_or_default()));
    for mut message in messages {
        let ts = message["ts"].as_str().unwrap_or_default().to_string();
        message["channel"] = source.channel.as_str().into();
        message["type"] = "message".into();
        let owners = &live.ws.space.owner_ids;
        let own = source.listen && message["user"].as_str().is_some_and(|u| owners.iter().any(|o| o == u));
        if !own {
            live.note_event();
            // The cursor stays before a message that failed, so the next round brings it again.
            if let Err(e) = intake::message(slack, app, live, &message).await {
                tracing::warn!(channel = source.channel, code = e.code, "Slack message not handled: {e}");
                return Err(Failure::Unknown);
            }
        }
        set_cursor(app, key, &ts).map_err(stored)?;
    }
    Ok(())
}

/// Slack timestamps as numbers, exact.
pub fn order(ts: &str) -> (u64, u64) {
    let (seconds, rest) = ts.split_once('.').unwrap_or((ts, "0"));
    (seconds.parse().unwrap_or_default(), format!("{rest:0<9}").parse().unwrap_or_default())
}

/// Seconds since 1970 of a Slack timestamp.
pub fn seconds(ts: &Value) -> f64 {
    ts.as_str().and_then(|ts| ts.parse().ok()).unwrap_or_default()
}
