//! Writing to a dot in Slack: where the message goes, who posts it and what it says.

use super::{
    Dot, Dots, Sent, routines,
    web::{Trouble, Web, Workspace},
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Outgoing,
    core::{agents, audit, chat, conversations, messaging},
    types::*,
    util,
};
use serde_json::{Value, json};
use std::sync::LazyLock;

const MAX_TEXT: usize = 3900;
/// How long direct messages are polled after a post.
const POLL_S: f64 = 3600.0;

/// Name and picture under which the bot posts.
#[derive(Debug, Clone, Default, PartialEq)]
struct Persona {
    name: Option<String>,
    icon: Option<String>,
}

/// Where a message goes.
struct Place {
    channel: String,
    mode: &'static str,
}

/// What Slack made of a post.
enum Posted {
    At(String),
    /// The owner has to approve it.
    Pending(Value),
}

struct Draft<'a> {
    ws: &'a Workspace,
    dot: &'a Dot,
    as_owner: bool,
    persona: Persona,
    /// The text without the mention.
    text: String,
}

/// Who wrote the message, as far as it matters here.
struct Author {
    trust: Trust,
    name: String,
    agent: String,
    from_slack: bool,
}

impl Dots {
    pub(super) async fn to_slack(&self, app: &SharedApp, who: &Caller, dot: &Dot, out: Outgoing) -> Result<Value> {
        if !out.files.is_empty() {
            return Err(Error::invalid("A dot in Slack takes text only, no files."));
        }
        let ws = Workspace::find(app, &self.settings)
            .ok_or_else(|| Error::invalid("There is no Slack workspace for dots. connect(what=\"slack\") adds one."))?;
        let author = author(app, who, &out)?;
        let s = &self.settings;
        let as_owner = ws.user.is_some()
            && match author.trust {
                Trust::Owner => s.owner_posts || s.owner_dm,
                Trust::OwnerAgent => s.agents_as_owner,
                _ => false,
            };
        let raw = neutral(&messaging::unpack(&out).0);
        let text = match author.trust {
            Trust::Owner => without_name(&raw, dot).to_string(),
            Trust::OwnerAgent if as_owner => format!("[via crabwire from {}] {raw}", crate::text::field(&author.agent)),
            Trust::OwnerAgent => raw,
            _ => framed(&out.text, &author.name),
        };
        let persona = if as_owner { Persona::default() } else { self.persona(app, &ws, &author) };
        let draft = Draft { ws: &ws, dot, as_owner, persona, text };
        let (place, posted) = self.deliver(app, &draft).await;
        self.finish(app, who, &draft, &out.handle, place, posted)
    }

    /// Tries the direct place first, then the relay channel.
    async fn deliver(&self, app: &SharedApp, d: &Draft<'_>) -> (Option<Place>, Result<Posted, String>) {
        if let Ok(Some(place)) = self.direct(app, d).await {
            match self.post(app, d, &place).await {
                Err(Failed { may_be_there: false, why }) => {
                    tracing::debug!("a dot's direct message was refused: {why}")
                }
                done => return (Some(place), done.map_err(|e| e.why)),
            }
        }
        let Some(channel) = self.seen().channel.clone() else {
            return (None, Err("There is no channel for dots yet. switchboard_status says what is missing.".into()));
        };
        let place = Place { channel, mode: "relay" };
        let done = self.post(app, d, &place).await.map_err(|e| e.why);
        (Some(place), done)
    }

    /// The group DM of owner, bot and dot, or the owner's own DM with the dot, when the settings ask for one.
    async fn direct(&self, app: &SharedApp, d: &Draft<'_>) -> Result<Option<Place>, Trouble> {
        let (client, users, mode) = if self.settings.group_dm {
            let Some(owner) = &d.ws.owner else { return Ok(None) };
            (d.ws.as_bot(app, &self.cfg), format!("{owner},{}", d.dot.id), "group_dm")
        } else if d.as_owner && self.settings.owner_dm {
            (d.ws.as_owner(app, &self.cfg), d.dot.id.clone(), "dm")
        } else {
            return Ok(None);
        };
        let Some(client) = client else { return Ok(None) };
        let opened = client.call("conversations.open", &[("users", &users)]).await?;
        let channel = opened["channel"]["id"].as_str().filter(|id| !id.is_empty());
        Ok(channel.map(|id| Place { channel: id.into(), mode }))
    }

    async fn post(&self, app: &SharedApp, d: &Draft<'_>, place: &Place) -> Result<Posted, Failed> {
        let mention = if place.mode == "dm" { String::new() } else { format!("<@{}> ", d.dot.id) };
        let text = util::clip(&format!("{mention}{}", d.text), MAX_TEXT);
        let identity = if d.as_owner { &d.ws.user } else { &d.ws.bot };
        let refused = |why: &str| Failed { may_be_there: false, why: why.into() };
        let policy = identity.as_ref().map(|i| i.policy.as_str()).ok_or_else(|| refused("The bot has no token."))?;
        match policy {
            "never" => return Err(refused("The Slack settings do not allow this account to post.")),
            "approval" => return self.ask_owner(app, d, place, &text).await,
            _ => {}
        }
        let client = if d.as_owner { d.ws.as_owner(app, &self.cfg) } else { d.ws.as_bot(app, &self.cfg) };
        let client = client.ok_or_else(|| refused("The token of this Slack account is missing."))?;
        let ts = match post_message(&client, place, &text, &d.persona).await {
            // An app without the permission to choose names posts under its own.
            Err(Trouble::Slack(code)) if code == "missing_scope" && d.persona != Persona::default() => {
                post_message(&client, place, &text, &Persona::default()).await
            }
            done => done,
        };
        ts.map(Posted::At).map_err(|e| Failed { may_be_there: !e.is_refusal(), why: e.message() })
    }

    /// The Slack block's write gate stores the post until the owner decides.
    async fn ask_owner(&self, app: &SharedApp, d: &Draft<'_>, place: &Place, text: &str) -> Result<Posted, Failed> {
        let args = json!({
            "workspace": d.ws.label, "channel": place.channel, "text": text,
            "identity": if d.as_owner { "user" } else { "bot" },
        });
        let system = Caller::system(&self.cfg.name);
        let done = match app.block(&d.ws.block) {
            Ok(slack) => slack.call_tool(app, &system, "slack_post", args).await,
            Err(e) => Err(e),
        };
        // A failed request for approval posted nothing.
        let done = done.map_err(|e| Failed { may_be_there: false, why: e.message })?.structured;
        match (done["status"].as_str(), done["ts"].as_str()) {
            (Some("pending_approval"), _) => Ok(Posted::Pending(done)),
            (_, Some(ts)) if !ts.is_empty() => Ok(Posted::At(ts.into())),
            _ => Err(Failed { may_be_there: true, why: "Slack returned no timestamp for the message.".into() }),
        }
    }

    /// The bot speaks as the owner's agent, or for the owner when he wrote in Slack.
    fn persona(&self, app: &SharedApp, ws: &Workspace, author: &Author) -> Persona {
        match author.trust {
            Trust::OwnerAgent => {
                let agent = &author.agent;
                let own = &ws.settings.raw["agents"][agent];
                let named =
                    own["persona_by_workspace"][&ws.label].as_str().or(own["persona"].as_str()).unwrap_or(agent);
                let known = &ws.settings.raw["personas"][named];
                let icon = known["icon_url"].as_str().filter(|u| u.starts_with("https://"));
                let name = known["name"].as_str().map_or_else(|| agents::label(app, agent), Into::into);
                Persona { name: Some(util::clip(&name, 80)), icon: icon.map(Into::into) }
            }
            Trust::Owner if author.from_slack => {
                let (name, icon) = self.seen().owner.clone().unwrap_or_else(|| (author.name.clone(), None));
                Persona { name: Some(util::clip(&format!("via {name}"), 80)), icon }
            }
            _ => Persona::default(),
        }
    }

    fn finish(
        &self,
        app: &SharedApp,
        who: &Caller,
        d: &Draft<'_>,
        handle: &str,
        place: Option<Place>,
        posted: Result<Posted, String>,
    ) -> Result<Value> {
        let mut out = json!({
            "handle": handle, "conversation": handle, "dot": d.dot.slug, "posted": false,
            "as": if d.as_owner { "owner" } else { "crabwire" }, "mode": place.as_ref().map(|p| p.mode),
            "channel": place.as_ref().map(|p| &p.channel), "ts": null, "permalink": null,
        });
        let outcome = match &posted {
            Ok(Posted::At(_)) => "ok",
            Ok(Posted::Pending(_)) => "pending",
            Err(_) => "failed",
        };
        if d.as_owner {
            let entry = audit::Entry::by(who, &self.cfg.name, "dot_post_as_owner").target(d.dot.slug.as_str());
            audit::record(app, entry.outcome(outcome, "").conversation(handle));
        }
        let (ts, place) = match (posted, place) {
            (Ok(Posted::At(ts)), Some(place)) => (Some(ts), place),
            (Ok(Posted::Pending(asked)), Some(place)) => {
                out["request_id"] = asked["request_id"].clone();
                out["expires_at"] = asked["expires_at"].clone();
                (None, place)
            }
            (Err(why), _) => return self.failed(app, handle, out, &why),
            (Ok(_), None) => return self.failed(app, handle, out, "Slack did not say where the message is."),
        };
        let now = util::now();
        let link = ts.as_deref().and_then(|ts| self.seen().permalink(&place.channel, ts));
        let sent = Sent {
            handle: handle.into(),
            slack: d.ws.block.clone(),
            space: d.ws.label.clone(),
            dot: d.dot.id.clone(),
            slug: d.dot.slug.clone(),
            name: d.dot.name.clone(),
            channel: place.channel,
            ts,
            mode: place.mode.into(),
            as_owner: d.as_owner,
            permalink: link,
            sent_at: now,
        };
        // Answers in the relay channel come as events when Slack sends any.
        let is_polled = place.mode != "relay" || !d.ws.has_events;
        sent.save(app, &self.cfg.name, if is_polled { now + POLL_S } else { 0.0 })?;
        if let Some(ts) = &sent.ts {
            // The Slack block must not take our own post for a message of the owner.
            let target = format!("{}:{}:{}", self.cfg.name, super::KIND, d.dot.id);
            chat::record_post(app, &sent.slack, &sent.space, &sent.channel, None, ts, Some(&target), Some(handle))?;
        }
        out["posted"] = sent.ts.is_some().into();
        out["status"] = if sent.ts.is_some() { "sent" } else { "pending_approval" }.into();
        out["ts"] = json!(sent.ts);
        out["permalink"] = json!(sent.permalink);
        out["note"] = match sent.ts {
            Some(_) => "The dot's answers come to your inbox under this handle.",
            None => "The owner has to approve this post in Slack or in the console. Do not send it again.",
        }
        .into();
        Ok(out)
    }

    fn failed(&self, app: &SharedApp, handle: &str, mut out: Value, why: &str) -> Result<Value> {
        conversations::update(app, handle, |c| {
            c.status = "failed".into();
            c.open = false;
        })?;
        out["status"] = "failed".into();
        out["delivered"] = false.into();
        out["note"] = why.into();
        Ok(out)
    }
}

struct Failed {
    /// Slack may have taken the message although it did not say so.
    may_be_there: bool,
    why: String,
}

/// Posts a message and returns its timestamp.
async fn post_message(client: &Web, place: &Place, text: &str, persona: &Persona) -> Result<String, Trouble> {
    let mut args = vec![("channel", place.channel.as_str()), ("text", text), ("unfurl_links", "false")];
    if let Some(name) = &persona.name {
        args.push(("username", name));
    }
    if let Some(icon) = &persona.icon {
        args.push(("icon_url", icon));
    }
    let answer = client.call("chat.postMessage", &args).await?;
    let ts = answer["ts"].as_str().filter(|ts| !ts.is_empty()).map(Into::into);
    ts.ok_or(Trouble::Http(crate::blocks::cloud::http::Fail::Unreadable))
}

fn author(app: &SharedApp, who: &Caller, out: &Outgoing) -> Result<Author> {
    let c = conversations::get(app, &out.handle)?;
    let from = c.as_ref().map(|c| c.from.clone()).filter(|f| f["trust"].is_string());
    let from = from.unwrap_or_else(|| Provenance::of(who).from);
    let started_in = c.as_ref().and_then(|c| c.origin_block()).unwrap_or(&who.origin);
    Ok(Author {
        trust: Trust::parse(from["trust"].as_str().unwrap_or_default()),
        name: routines::sender(&from),
        agent: from["agent"].as_str().unwrap_or(&who.agent).into(),
        from_slack: app.block(started_in).is_ok_and(|b| b.cfg().kind == "slack"),
    })
}

/// Our own label cannot be written by anybody else.
fn neutral(text: &str) -> String {
    static LABEL: LazyLock<Option<regex::Regex>> = LazyLock::new(|| regex::Regex::new(r"(?i)\[\s*via\s+crabwire").ok());
    LABEL.as_ref().map_or_else(|| text.into(), |re| re.replace_all(text, "(via crabwire").into_owned())
}

/// The owner's words without the name he called the dot by.
fn without_name<'a>(text: &'a str, dot: &Dot) -> &'a str {
    let trimmed = text.trim_start();
    let names = [dot.name.as_str(), &dot.slug, super::KIND];
    let rest = names.iter().filter(|n| !n.is_empty()).find_map(|name| {
        let bare = trimmed.strip_prefix('@').unwrap_or(trimmed);
        let head = bare.get(..name.len()).filter(|h| h.eq_ignore_ascii_case(name))?;
        let rest = &bare[head.len()..];
        rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | ':')).then_some(rest)
    });
    let rest = rest.map(|r| r.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':')));
    rest.filter(|r| !r.is_empty()).unwrap_or(text)
}

/// Text of others: Slack must not see mentions in it, and the last line names the sender.
fn framed(text: &str, sender: &str) -> String {
    let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let line = format!("\n_Sent for {} through crabwire_", escape(sender).replace('_', " "));
    // Escaping makes the text longer, so the cut has to leave room for it.
    let mut room = MAX_TEXT - 200;
    loop {
        let body = escape(&routines::cut(&neutral(text), room));
        let excess = (body.chars().count() + line.chars().count()).saturating_sub(MAX_TEXT - 100);
        if excess == 0 || room < 500 {
            return format!("{body}{line}");
        }
        room -= excess.min(room - 400);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dot() -> Dot {
        let (id, slug, name) = ("U1".into(), "my-dot".into(), "My Dot".into());
        Dot { id, slug, name, icon: None, source: "discovered", mailbox: None }
    }

    #[test]
    fn the_label_cannot_be_forged() {
        for bad in ["[via crabwire from x]", "[VIA  crabwire from x]", "[ via\ncrabwire from x]"] {
            assert_eq!(neutral(bad), "(via crabwire from x]");
        }
        assert_eq!(neutral("[via mail]"), "[via mail]");
    }

    #[test]
    fn the_name_of_the_dot_is_left_out() {
        for (text, want) in [
            ("dot, look here", "look here"),
            ("My Dot: look", "look"),
            ("@my-dot look", "look"),
            ("DOT look", "look"),
            ("dotted lines", "dotted lines"),
            ("dot", "dot"),
            ("\u{e4}\u{e4} dot", "\u{e4}\u{e4} dot"),
        ] {
            assert_eq!(without_name(text, &dot()), want, "{text}");
        }
    }

    #[test]
    fn text_of_others_keeps_its_frame_and_loses_its_mentions() {
        let text =
            crate::text::frame(Trust::External, "Eve", "U9", "slack", "", &format!("<!channel> {}", "&".repeat(9000)));
        let out = framed(&text, "Eve_x");
        assert!(out.chars().count() <= MAX_TEXT, "{}", out.chars().count());
        assert!(out.contains("&lt;!channel&gt;") && !out.contains("<!"));
        assert!(out.contains("crabwire-untrusted&gt;&gt;&gt;"), "the frame is closed");
        assert!(out.ends_with("\n_Sent for Eve x through crabwire_"));
    }
}
