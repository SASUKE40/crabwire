//! Reading threads, answering in them, and who may do so.

use super::{Hub, api::Failure, config, config::Place, store, store::Follow};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Reply,
    core::{conversations, inbox, messaging, projects, routes, targets},
    types::*,
    util,
};
use futures::future::join_all;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::{Arc, LazyLock};

static PULL_REQUEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://github\.com/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/pull/[0-9]+").unwrap());

const MAX_LATEST: usize = 1500;
const MAX_FILES: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Attachment {
    pub id: String,
    pub name: String,
    pub media_type: Option<String>,
    pub size: Option<u64>,
    pub title: Option<String>,
}

/// One entry of a transcript.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Message {
    pub id: String,
    /// `user`, `assistant` or `tool`.
    pub source: String,
    pub text: String,
    pub client_key: Option<String>,
    pub author: Option<String>,
    pub sender: Value,
    pub attachments: Vec<Attachment>,
    pub at: Option<String>,
}

impl Message {
    /// `None` when this is not a transcript entry.
    pub fn parse(v: &Value) -> Option<Self> {
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let attachment = |a: &Value| {
            let file = &a["file"];
            Some(Attachment {
                id: text(&file["fileId"])?,
                name: text(&file["name"]).unwrap_or_else(|| "file".into()),
                media_type: text(&file["mediaType"]),
                size: file["sizeBytes"].as_f64().map(|n| n as u64),
                title: text(&a["title"]),
            })
        };
        Some(Self {
            id: text(&v["id"]).unwrap_or_default(),
            source: text(&v["source"])?,
            text: text(&v["text"]).unwrap_or_default(),
            client_key: text(&v["clientKey"]),
            author: text(&v["authorName"]),
            sender: v["sender"].clone(),
            attachments: v["attachments"].as_array().into_iter().flatten().filter_map(attachment).collect(),
            at: text(&v["createdAt"]),
        })
    }

    fn view(&self) -> Value {
        let mut out = json!({
            "from": self.author.as_ref().unwrap_or(&self.source), "source": self.source, "at": self.at,
            "text": util::clip(&self.text, MAX_LATEST),
        });
        if !self.attachments.is_empty() {
            out["attachments"] = self.attachments.iter().map(|a| a.name.clone()).collect();
        }
        out
    }
}

/// Links to pull requests in a text, sorted and without repeats.
pub(super) fn pull_requests(text: &str) -> Vec<String> {
    let mut found: Vec<String> = PULL_REQUEST.find_iter(text).map(|m| m.as_str().to_string()).collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// The open question of a thread: `(key, text)`.
pub(super) fn question(thread: &Value) -> Option<(String, String)> {
    if thread["needsYou"] != true {
        return None;
    }
    let ask = &thread["ask"];
    let text = ask["text"].as_str().map(str::trim).filter(|t| !t.is_empty());
    let shown = match (text, ask["kind"].as_str()) {
        (Some(text), _) => text.to_string(),
        (None, Some(kind)) => format!("Capy needs something from you in this thread ({kind}). Open it in Capy."),
        (None, None) => "Capy needs an answer from you in this thread. Open it in Capy.".into(),
    };
    let key = ["key", "id"].iter().find_map(|k| ask[*k].as_str()).unwrap_or(&shown).to_string();
    Some((key, shown))
}

/// Status members of a thread, as every tool shows them.
pub(super) fn overview(thread: &Value) -> Map<String, Value> {
    let pick = |keys: &[&str]| keys.iter().map(|k| &thread[*k]).find(|v| !v.is_null()).cloned();
    let ask = question(thread).map(|(_, text)| text);
    let members = [
        ("id", pick(&["id"])),
        ("title", pick(&["title"])),
        ("status", pick(&["status"])),
        ("needs_you", Some((thread["needsYou"] == true).into())),
        ("ask", ask.map(Value::from)),
        ("project_id", pick(&["projectId"])),
        ("captain", Some(thread["captain"]["name"].clone())),
        ("last_activity_at", pick(&["lastActivityAt", "updatedAt"])),
        ("credits", Some(thread["usage"]["totalCredits"].clone())),
    ];
    members.into_iter().map(|(k, v)| (k.to_string(), v.unwrap_or_default())).collect()
}

/// A thread the caller may use, with its own handle there if it has one.
pub(super) struct Access {
    pub thread: String,
    pub follow: Option<Follow>,
}

impl Hub {
    /// `id` is a handle or a thread id. Allowed are threads with a conversation the caller may read, and those of a
    /// Captain, project or thread that a route of the caller names.
    pub async fn access(&self, app: &SharedApp, who: &Caller, id: &str) -> Result<Access> {
        let id = id.trim();
        if id.starts_with("h_") {
            let c = conversations::readable(app, who, id)?;
            let missing = || Error::not_found("Conversation not found.");
            if c.destination != self.name() {
                return Err(missing());
            }
            let follow = store::get(app, id)?;
            let thread = c.ref_.or_else(|| follow.as_ref()?.thread.clone());
            let thread = thread.ok_or_else(|| Error::conflict("Capy has not confirmed a thread for this work yet."))?;
            return Ok(Access { thread, follow });
        }
        config::path_id(id)?;
        for follow in store::of_thread(app, self.name(), id)? {
            if conversations::readable(app, who, &follow.handle).is_ok() {
                return Ok(Access { thread: id.into(), follow: Some(follow) });
            }
        }
        let refused =
            || Error::forbidden("You can use only Capy threads that you started or that a route of yours leads to.");
        // A Captain's own thread also belongs to its project, which does not open the Captain to a limited key.
        if who.limits.targets.is_some()
            && self.captains(app).await?.iter().any(|c| c.id == id)
            && !self.is_in_limit(app, who, &Place::new("captain", id)).await
        {
            return Err(refused());
        }
        let routed = self.routed_places(app, who).await?;
        let named = |kind: &str, id: &str| routed.iter().any(|p| p.kind == kind && p.id == id);
        if named("thread", id) || named("captain", id) {
            return Ok(Access { thread: id.into(), follow: None });
        }
        if !routed.iter().any(|p| p.kind != "thread") {
            return Err(refused());
        }
        let thread = match self.thread(app, id).await {
            Ok(thread) => thread,
            // Whether a foreign thread exists is not the caller's business.
            Err(f) if matches!(f.status(), 400 | 403 | 404) => return Err(refused()),
            Err(f) => return Err(f.into()),
        };
        let of = |v: &Value, kind: &str| v.as_str().is_some_and(|id| named(kind, id));
        let captain = &thread["captain"];
        if of(&captain["jamId"], "captain") || of(&captain["id"], "captain") || of(&thread["projectId"], "project") {
            return Ok(Access { thread: thread["id"].as_str().unwrap_or(id).into(), follow: None });
        }
        Err(refused())
    }

    /// Whether the target limit of the caller's key covers a place.
    pub async fn is_in_limit(&self, app: &SharedApp, who: &Caller, place: &Place) -> bool {
        let Some(limit) = &who.limits.targets else { return true };
        let (block, kind, id) = (self.name().into(), place.kind.clone(), place.id.clone());
        messaging::target_allowed(app, who, limit, &targets::Address::Block { block, kind, id }).await
    }

    /// Targets of the routes that can apply to the caller and that its key may use, with Captains by id.
    pub async fn routed_places(&self, app: &SharedApp, who: &Caller) -> Result<Vec<Place>> {
        let mut places = vec![];
        for route in routes::list(app)? {
            let mine = route["agent"].as_str().is_none_or(|a| who.owner || a == who.agent);
            let project = route["project"].as_str();
            if route["destination"] != self.name() || !mine {
                continue;
            }
            if let Some(p) = project
                && !(who.owner || (who.in_scope(Some(p)) && projects::visible(app, who, p)?))
            {
                continue;
            }
            places.extend(place_of(&route));
        }
        places.extend(self.settings.default_route.as_ref().map(|(p, _)| p.clone()));
        let mut usable = vec![];
        for mut place in places {
            if place.kind == "captain"
                && let Ok(captain) = self.captain(app, &place.id).await
            {
                place.id = captain.id;
            }
            if self.is_in_limit(app, who, &place).await {
                usable.push(place);
            }
        }
        Ok(usable)
    }

    /// Where the routes send this agent's work for a project, else the block's own default.
    pub fn routed(&self, app: &SharedApp, agent: Option<&str>, project: Option<&str>) -> Option<Place> {
        let found = routes::resolve(app, agent, project, Some(self.name())).ok()?;
        found.route.as_ref().and_then(place_of).or_else(|| self.settings.default_route.as_ref().map(|(p, _)| p.clone()))
    }

    pub async fn status(
        &self,
        app: &SharedApp,
        who: &Caller,
        id: &str,
        messages: u32,
        include_tools: bool,
    ) -> Result<Value> {
        let access = self.access(app, who, id).await?;
        let count = messages.clamp(1, 20) as usize;
        // Tool entries outnumber the messages between them.
        let window = if include_tools { count } else { 100 };
        let (thread, items) =
            futures::try_join!(self.thread(app, &access.thread), self.tail(app, &access.thread, window))?;
        let mut latest: Vec<Message> = items.iter().filter_map(Message::parse).collect();
        latest.retain(|m| include_tools || m.source != "tool");
        latest.drain(..latest.len().saturating_sub(count));
        let mut out = overview(&thread);
        out.insert("pull_requests".into(), links(access.follow.as_ref(), &latest).into());
        out.insert("latest".into(), latest.iter().map(Message::view).collect());
        Ok(out.into())
    }

    pub async fn result(&self, app: &SharedApp, who: &Caller, id: &str, tail: u32) -> Result<Value> {
        let access = self.access(app, who, id).await?;
        let read = futures::try_join!(self.thread(app, &access.thread), self.tail(app, &access.thread, 100));
        let stored = access.follow.as_ref().and_then(|f| f.state.answer.clone());
        let (thread, items) = match read {
            Ok((thread, items)) => (thread, items),
            // A finished answer does not depend on Capy being up.
            Err(f) if stored.is_some() => {
                tracing::debug!("thread not read for a result: {}", f.text());
                (json!({"id": access.thread, "status": access.follow.as_ref().map(|f| &f.state.status)}), vec![])
            }
            Err(f) => return Err(f.into()),
        };
        let mut said: Vec<Message> = items.iter().filter_map(Message::parse).collect();
        said.retain(|m| m.source != "tool");
        // In a shared thread the last answer may belong to somebody else.
        let last = || said.iter().rev().find(|m| m.source == "assistant" && !m.text.is_empty());
        let (reply, attachments) = match (&access.follow, stored) {
            (_, Some(answer)) => (Some(answer.text), answer.attachments),
            (Some(f), None) if !f.state.new_thread => (None, vec![]),
            _ => last().map_or((None, vec![]), |m| (Some(m.text.clone()), m.attachments.clone())),
        };
        let mut out = overview(&thread);
        let shown = &said[said.len().saturating_sub(tail as usize)..];
        out.insert("pull_requests".into(), links(access.follow.as_ref(), &said).into());
        let busy = thread["status"] == "working" || access.follow.as_ref().is_some_and(|f| f.open);
        if busy {
            out.insert("note".into(), "Capy still works on this, so the answer may change.".into());
        }
        out.insert("final_reply".into(), json!(reply));
        out.insert("attachments".into(), self.downloads(app, &access.thread, &attachments).await.into());
        out.insert("transcript_tail".into(), shown.iter().map(Message::view).collect());
        Ok(out.into())
    }

    async fn downloads(&self, app: &SharedApp, thread: &str, files: &[Attachment]) -> Vec<Value> {
        let one = async |file: &Attachment| {
            let found = match config::path_id(&file.id) {
                Ok(id) => self.get(app, &format!("/threads/{thread}/attachments/{id}/download"), &[]).await,
                Err(_) => Err(Failure::Lost),
            };
            match found {
                Ok(link) => json!({
                    "name": file.name, "media_type": file.media_type, "size": file.size, "title": file.title,
                    "url": link["url"], "expires_at": link["expiresAt"],
                }),
                Err(f) => json!({"name": file.name, "error": f.text()}),
            }
        };
        join_all(files.iter().take(MAX_FILES).map(one)).await
    }

    pub async fn reply(self: &Arc<Self>, app: &SharedApp, who: &Caller, id: &str, reply: Reply) -> Result<Value> {
        let delivery = reply.delivery.as_deref().unwrap_or("steer");
        if !config::DELIVERIES.contains(&delivery) {
            return Err(Error::invalid(format!("Use one of these as delivery: {}.", config::DELIVERIES.join(", "))));
        }
        if reply.text.trim().is_empty() {
            return Err(Error::invalid("text is empty"));
        }
        let access = self.access(app, who, id).await?;
        let files = self.uploads(app, &reply.files)?;
        let client_key = format!("reply-{}", util::token(16));
        // Known before the message shows up in the stream, so that the answers to it are the handle's again.
        let owner = |f: &Follow| conversations::get(app, &f.handle).ok().flatten().map(|c| c.owner);
        let mine = access.follow.filter(|f| f.open && owner(f).as_ref() == Some(&who.agent));
        if let Some(f) = &mine {
            store::update(app, &f.handle, |f| f.state.client_keys.push(client_key.clone()))?;
        }
        let provenance = Provenance::of(who);
        let text = inbox::frame_from(&provenance.from, provenance.trust.as_str(), &reply.text);
        let body = json!({"text": text, "delivery": delivery, "clientKey": client_key});
        let path = format!("/threads/{}/message", config::path_id(&access.thread)?);
        let target = Place::new("thread", &access.thread).address(self.name());
        let sent = self.post(app, &who.agent, &target, &path, &body, &files, super::api::ATTEMPTS).await;
        let receipt = sent.map_err(|f| match f.is_unclear() {
            true => Error::upstream(format!("{}. The message may have arrived; check with status.", f.text())),
            false => f.into(),
        })?;
        let mut out = json!({"thread_id": access.thread, "message_id": receipt["id"], "delivery": delivery});
        match mine {
            Some(f) => self.follow(app, f.thread.as_deref().unwrap_or(&access.thread)),
            None => out["note"] = "Nothing waits for the answer here. Read it later with status or result.".into(),
        }
        Ok(out)
    }
}

/// Pull requests of the handle, or of the shown messages when there is no handle.
fn links(follow: Option<&Follow>, messages: &[Message]) -> Vec<String> {
    match follow {
        Some(f) if !f.state.new_thread || !f.state.pull_requests.is_empty() => f.state.pull_requests.clone(),
        _ => pull_requests(&messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>().join("\n")),
    }
}

/// Target of a route row.
pub(super) fn place_of(route: &Value) -> Option<Place> {
    let (kind, id) = route["target"].as_object()?.iter().next()?;
    Some(Place::new(kind, id.as_str()?))
}
