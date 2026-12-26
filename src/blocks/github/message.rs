//! Wake text and sink body of an event. Only fixed words, names and numbers stand outside a trust frame.

use super::{
    config::Place,
    event::{Author, Event},
};
use crate::{
    core::chat,
    text::{self, neutralise},
    types::*,
};
use serde_json::{Map, Value, json};

/// One event as it is told to agents and sinks.
pub struct Message {
    pub sender: Sender,
    /// True when the account that caused the event is the owner, whoever wrote the texts in it.
    pub by_owner: bool,
    /// Event, action, conclusion and number, e.g. `Pull request opened #8`.
    pub what: String,
    pub subject: String,
    pub title: Option<String>,
    /// Key and text of each part; everything below owner trust is framed.
    pub parts: Vec<(&'static str, String)>,
}

fn capitalised(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn sender_id(author: Option<Author>) -> String {
    author.and_then(|a| a.id).map(|id| format!("github:{id}")).unwrap_or_default()
}

impl Message {
    pub fn new(ev: &Event, place: &Place, block: &str) -> Self {
        let is_owner = |a: &Author| !a.bot && a.id.is_some_and(|id| place.is_owner(id));
        let repo = place.repo.as_str();
        let located = format!("GitHub {repo}");
        let texts = [
            ("title", &ev.title, ev.title_author, ev.title_edited),
            ("body", &ev.body, ev.body_author, ev.body_edited),
            ("issue_body", &ev.issue_body, ev.parent_author, false),
            ("pull_request_body", &ev.pull_request_body, ev.parent_author, false),
        ];

        let by_owner = is_owner(&ev.sender);
        let (mut all, mut any) = (by_owner, by_owner);
        let framed = |author: Option<Author>, text: &str| {
            text::frame(Trust::External, "", &sender_id(author), &located, "", text)
        };
        let mut parts = vec![("metadata", framed(Some(ev.sender), &metadata(ev).to_string()))];
        for (key, value, author, edited) in texts {
            let Some(value) = value else { continue };
            // An edited text is the owner's only if the owner both wrote and edited it.
            let author = if edited && !by_owner { Some(ev.sender) } else { author };
            let owned = author.as_ref().is_some_and(is_owner);
            all &= owned;
            any |= owned;
            parts.push((key, if owned { neutralise(value) } else { framed(author, value) }));
        }

        let name = match ev.sender.id {
            _ if any && !all => "Mixed authors".to_string(),
            Some(id) => format!("User {id}"),
            None => "Unknown sender".to_string(),
        };
        let trust = if all { Trust::Owner } else { Trust::External };
        let what = what(ev);
        let subject = chat::subject(&name, (!all).then_some("external"), "on GitHub", repo, "", &what);
        let first_line = ev.body.as_deref().and_then(|b| b.lines().find(|l| !l.trim().is_empty()));
        let title = [ev.title.as_deref(), first_line, Some(&what)].into_iter().flatten().find_map(chat::title);
        let sender = Sender {
            id: sender_id(Some(ev.sender)),
            name,
            block: block.into(),
            space: place.space.clone(),
            place: located.clone(),
            trust,
            is_bot: ev.sender.bot,
        };
        Self { sender, by_owner, what, subject, title, parts }
    }

    /// The parts, each under its name.
    pub fn body(&self) -> String {
        let parts: Vec<String> = self.parts.iter().map(|(key, v)| format!("{}\n{v}", capitalised(key))).collect();
        parts.join("\n\n")
    }

    /// Subject, parts and what follows them.
    pub fn text(&self, tail: &str) -> String {
        chat::join(&[&self.subject, &self.body(), tail])
    }

    /// The JSON that sinks get.
    pub fn sink_body(&self, ev: &Event) -> Value {
        let mut out = public_fields(ev);
        out.extend(self.parts.iter().map(|(key, text)| (key.to_string(), json!(text))));
        out.insert("subject".into(), json!(self.subject));
        out.insert("text".into(), json!(self.text(&delivery_line(ev))));
        out.insert("trust".into(), json!(self.sender.trust));
        out.into()
    }
}

/// Last line of every wake text.
pub fn delivery_line(ev: &Event) -> String {
    format!("GitHub delivery {}.", neutralise(&ev.delivery))
}

fn what(ev: &Event) -> String {
    let name = if ev.event == "issues" { "issue" } else { &ev.event };
    let mut words = vec![capitalised(name)];
    words.extend([ev.known_action(), ev.known_conclusion()].into_iter().flatten().map(|w| w.replace('_', " ")));
    words.extend(ev.number.map(|n| format!("#{n}")));
    words.join(" ")
}

fn present(fields: Vec<(&str, Value)>) -> Map<String, Value> {
    fields.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.to_string(), v)).collect()
}

/// What may stand outside a frame.
fn public_fields(ev: &Event) -> Map<String, Value> {
    present(vec![
        ("delivery", json!(neutralise(&ev.delivery))),
        ("event", json!(ev.event)),
        ("action", json!(ev.known_action())),
        ("repo", json!(ev.repo)),
        ("number", json!(ev.number)),
        ("conclusion", json!(ev.known_conclusion())),
    ])
}

/// Everything else that is no text of its own.
fn metadata(ev: &Event) -> Value {
    let unknown = |v: &Option<String>, known: Option<&str>| json!(v.as_ref().filter(|_| known.is_none()));
    present(vec![
        ("action", unknown(&ev.action, ev.known_action())),
        ("url", json!(ev.url)),
        ("actor", json!(ev.actor)),
        ("is_bot", json!(ev.sender.bot)),
        ("state", json!(ev.state)),
        ("merged", json!(ev.merged)),
        ("draft", json!(ev.draft)),
        ("head_sha", json!(ev.head_sha)),
        ("base_ref", json!(ev.base_ref)),
        ("head_ref", json!(ev.head_ref)),
        ("check", json!(ev.check)),
        ("conclusion", unknown(&ev.conclusion, ev.known_conclusion())),
        ("review_state", json!(ev.review_state)),
        ("ref", json!(ev.git_ref)),
        ("commits", json!(ev.commits)),
    ])
    .into()
}
