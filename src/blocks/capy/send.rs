//! Handing work to a Captain, a project or a thread.

use super::{
    Hub, LINK_KEY,
    api::{ATTEMPTS, Failure, Upload},
    config::{self, Place},
    directory::Captain,
    follow::Note,
    read::Message,
    store::{self, Claim, Delivery, Follow, State},
};
use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Outgoing,
    core::{audit, conversations, files, files::FileRef, projects, routes},
    text,
    types::Caller,
    util,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// A request that started longer ago was cut off.
pub(super) const LONGEST_SEND_S: f64 = 600.0;
const MAX_TITLE: usize = 200;
/// Starts the note the core adds to a text with files. It names the handle, which differs with every send.
const FILE_NOTE: &str = "\n\n[crabwire files:";

/// A checked send.
struct Job {
    row: Follow,
    /// Fields of the request besides keys and files.
    body: Value,
    files: Vec<Upload>,
}

impl Hub {
    /// Reads files for Capy; the total is limited.
    pub fn uploads(&self, app: &SharedApp, refs: &[FileRef]) -> Result<Vec<Upload>> {
        let total: u64 = refs.iter().map(|f| f.size).sum();
        let max = self.settings.max_file_bytes;
        if total > max {
            return Err(Error::new(
                413,
                "too_large",
                format!("Capy takes at most {max} bytes of files in one message."),
            ));
        }
        let usable = |m: &&String| (1..=255).contains(&m.len()) && m.bytes().all(|b| (b' '..=b'~').contains(&b));
        refs.iter()
            .map(|f| {
                if f.size == 0 {
                    return Err(Error::invalid(format!("The file '{}' is empty.", f.name)));
                }
                let bytes = files::read_all(app, &f.id)?;
                let guess = if std::str::from_utf8(&bytes).is_ok() { "text/plain" } else { "application/octet-stream" };
                let media_type = f.media_type.as_ref().filter(usable).map_or(guess, |m| m).into();
                Ok(Upload { name: util::clip(&f.name, 200), media_type, bytes: bytes.into() })
            })
            .collect()
    }

    pub async fn send(self: &Arc<Self>, app: &SharedApp, who: &Caller, out: Outgoing) -> Result<Value> {
        let level =
            conversations::get(app, &out.handle)?.and_then(|c| c.data["route"]["level"].as_str().map(str::to_string));
        let (place, defaults) = self.destination(app, who, &out)?;
        let files = self.uploads(app, &out.files)?;
        let job = self.job(app, who, &out, place, &defaults, level.unwrap_or_else(|| "explicit".into()), files).await?;

        let (job, again) = match store::claim(app, &job.row, self.settings.duplicate_window_s)? {
            Claim::New => match self.check_cap(app) {
                Ok(()) => (job, false),
                Err(e) => {
                    store::remove(app, &out.handle)?;
                    return Err(e);
                }
            },
            Claim::Duplicate(first) => {
                let mut result = self.sent(app, &first)?;
                result["duplicate"] = true.into();
                return Ok(result);
            }
            Claim::Again(first) => (Job { row: *first, ..job }, true),
        };
        // On its own task: a caller that goes away must not leave a request without its outcome.
        let (hub, app) = (self.clone(), app.clone());
        let done = tokio::spawn(async move { hub.perform(&app, job, again).await }).await;
        done.map_err(|_| Error::internal("a Capy send ended early"))?
    }

    fn check_cap(&self, app: &SharedApp) -> Result<()> {
        let Some(cap) = self.settings.daily_cap else { return Ok(()) };
        if audit::count_today(app, self.name(), &["send", "wake"])? >= cap {
            return Err(Error::rate_limited(format!("daily cap reached: {} takes {cap} messages a day.", self.name())));
        }
        Ok(())
    }

    pub fn is_capped(&self, app: &SharedApp) -> bool {
        self.check_cap(app).is_err()
    }

    /// The target, and the defaults of the route that leads to it.
    fn destination(&self, app: &SharedApp, who: &Caller, out: &Outgoing) -> Result<(Place, Value)> {
        let own = self.settings.default_route.as_ref();
        let place = match (out.kind.is_empty(), own) {
            (false, _) => Place::new(&out.kind, &out.id),
            (true, Some((place, _))) => place.clone(),
            (true, None) => {
                return Err(Error::invalid(format!(
                    "No route leads to a Captain. Name one with to, or set a route: \
                     routes_set(target=\"{}:captain:<name>\").",
                    self.name()
                )));
            }
        };
        if !config::KINDS.contains(&place.kind.as_str()) {
            return Err(Error::invalid("Capy takes work for a captain, a project or a thread."));
        }
        if !out.route_defaults.is_null() {
            return Ok((place, out.route_defaults.clone()));
        }
        // A target that was named, but is where the route leads anyway.
        let routed = routes::resolve(app, Some(&who.agent), out.project.as_deref(), Some(self.name()))?.route;
        let same = |p: &Place| *p == place;
        if let Some(route) = routed.filter(|r| super::read::place_of(r).as_ref().is_some_and(same)) {
            return Ok((place, route["defaults"].clone()));
        }
        let defaults = own.filter(|(p, _)| same(p)).map(|(_, d)| d.clone()).unwrap_or_default();
        Ok((place, defaults))
    }

    #[allow(clippy::too_many_arguments)]
    async fn job(
        &self,
        app: &SharedApp,
        who: &Caller,
        out: &Outgoing,
        mut place: Place,
        defaults: &Value,
        route: String,
        files: Vec<Upload>,
    ) -> Result<Job> {
        let new_thread = out.new_conversation.unwrap_or(defaults["mode"] == "new_thread");
        let mut body = Map::new();
        let thread = match place.kind.as_str() {
            "captain" => {
                let captain = match self.captain(app, &place.id).await {
                    // An id is enough to write to a Captain while the list is not to be had.
                    Err(e) if e.status >= 429 && !new_thread && config::recognise(&place.id).is_some() => {
                        Captain { id: place.id.clone(), ..Default::default() }
                    }
                    found => found?,
                };
                if new_thread {
                    body.insert("captainId".into(), captain.id.clone().into());
                    body.extend(captain.project_id.map(|p| ("projectId".to_string(), p.into())));
                }
                place.id = captain.id.clone();
                // A Captain is a thread itself.
                (!new_thread).then_some(captain.id)
            }
            "project" => {
                place.id = self.project_id(app, &place.id).await?;
                body.insert("projectId".into(), place.id.clone().into());
                None
            }
            _ => {
                if config::is_code(&place.id) {
                    let thread = self.thread(app, &place.id).await?;
                    place.id = thread["id"].as_str().map(str::to_string).unwrap_or(place.id);
                }
                Some(place.id.clone())
            }
        };
        if let Some(thread) = &thread {
            config::path_id(thread)?;
            let delivery = defaults["delivery"].as_str().unwrap_or(&self.settings.captain_delivery);
            body.insert("delivery".into(), delivery.into());
        }
        if let Some(model) = defaults["model"].as_str().filter(|m| !m.trim().is_empty()) {
            body.insert("model".into(), json!({"modelId": model}));
        }
        // One line, and nothing in it can pass for a frame.
        let title = out.title.as_deref().map(|t| util::clip(&text::field(t), MAX_TITLE)).filter(|t| !t.is_empty());
        let message = self.compose(app, out, title.as_deref(), defaults)?;
        body.insert(if thread.is_some() { "text" } else { "message" }.into(), message.into());
        if thread.is_none() {
            body.extend(title.as_ref().map(|t| ("title".to_string(), t.clone().into())));
        }
        let target = place.address(self.name());
        let task = out.text.rsplit_once(FILE_NOTE).map_or(out.text.as_str(), |(task, _)| task);
        let digest = util::sha256_hex(json!([self.name(), who.agent, target, out.title, task]).to_string());
        let now = util::now();
        let client_keys = vec![format!("send-{}", out.handle), files_key(&out.handle)];
        let state = State {
            asked_at: now,
            agent: who.agent.clone(),
            target,
            route,
            new_thread: thread.is_none(),
            client_keys,
            ..Default::default()
        };
        let row = Follow {
            handle: out.handle.clone(),
            block: self.name().into(),
            thread,
            digest: Some(digest),
            open: true,
            cursor: None,
            created_at: now,
            state,
        };
        Ok(Job { row, body: body.into(), files })
    }

    fn compose(&self, app: &SharedApp, out: &Outgoing, title: Option<&str>, defaults: &Value) -> Result<String> {
        // The words of an outsider stay inside their frame, the title too.
        let framed = text::unframe(&out.text).len() != out.text.len();
        let mut parts: Vec<String> = title.filter(|_| !framed).map(str::to_string).into_iter().collect();
        parts.push(out.text.clone());
        let listed = defaults["repos"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let repos: Vec<&str> = match out.repos.as_slice() {
            [] => listed.collect(),
            given => given.iter().map(String::as_str).collect(),
        };
        let mut facts = vec![];
        if !repos.is_empty() {
            facts.push(format!("Repos: {}", repos.join(", ")));
        }
        if let Some(slug) = &out.project
            && let Some(project) = projects::get(app, slug)?
            && let Some(id) = project["links"][LINK_KEY].as_str()
        {
            facts.push(format!("Capy project: {}", text::field(id)));
        }
        if !facts.is_empty() {
            parts.push(facts.join("\n"));
        }
        Ok(parts.join("\n\n"))
    }

    async fn perform(self: &Arc<Self>, app: &SharedApp, mut job: Job, again: bool) -> Result<Value> {
        let handle = job.row.handle.clone();
        let sent = match job.row.thread.clone() {
            Some(thread) => {
                if !again {
                    // Answers count from here. A repeat keeps the first cursor: its message may be there already.
                    match self.tail(app, &thread, 50).await {
                        Ok(items) => job.row.cursor = newest(&items),
                        Err(f) => {
                            store::remove(app, &handle)?;
                            return Err(f.into());
                        }
                    }
                    store::update(app, &handle, |f| f.cursor = job.row.cursor.clone())?;
                    conversations::update(app, &handle, |c| {
                        c.ref_ = Some(thread.clone());
                        c.status = "pending".into();
                    })?;
                }
                job.body["clientKey"] = job.row.state.client_keys[0].clone().into();
                let path = format!("/threads/{thread}/message");
                let row = &job.row;
                self.post(app, &row.state.agent, &row.state.target, &path, &job.body, &job.files, ATTEMPTS).await
            }
            None => {
                let digest = util::sha256_hex(format!("{}{handle}", job.row.digest.as_deref().unwrap_or_default()));
                job.body["requestId"] = uuid(&digest).into();
                let row = &job.row;
                self.post(app, &row.state.agent, &row.state.target, "/threads", &job.body, &[], ATTEMPTS)
                    .await
                    .and_then(|t| {
                        if t["id"].as_str().is_some_and(|id| config::path_id(id).is_ok()) {
                            Ok(t)
                        } else {
                            Err(Failure::Lost)
                        }
                    })
            }
        };
        match sent {
            Ok(answer) => self.delivered(app, job, &answer).await,
            Err(f) if f.is_unclear() => {
                let row = store::update(app, &handle, |f| {
                    // The stream may have shown it already.
                    if f.state.delivery == Delivery::Sending {
                        f.state.delivery = Delivery::Pending;
                    }
                })?
                .unwrap_or(job.row);
                if row.state.delivery == Delivery::Pending {
                    conversations::update(app, &handle, |c| {
                        if c.open && c.status == "working" {
                            c.status = "pending".into();
                        }
                    })?;
                }
                if let Some(thread) = &row.thread {
                    self.follow(app, thread);
                }
                let mut result = self.sent(app, &row)?;
                result["note"] = format!(
                    "{}. Capy may have accepted the message. Send exactly the same task again to be sure; it is not \
                     started twice.",
                    f.text()
                )
                .into();
                Ok(result)
            }
            Err(f) => {
                store::update(app, &handle, |f| {
                    f.open = false;
                    f.state.delivery = Delivery::Failed;
                })?;
                conversations::update(app, &handle, |c| {
                    c.status = "failed".into();
                    c.open = false;
                })?;
                Err(f.into())
            }
        }
    }

    async fn delivered(self: &Arc<Self>, app: &SharedApp, job: Job, answer: &Value) -> Result<Value> {
        let handle = &job.row.handle.clone();
        let id = answer["id"].as_str().unwrap_or_default().to_string();
        let new_thread = job.row.state.new_thread;
        let row = store::update(app, handle, |f| {
            f.state.delivery =
                if f.state.delivery == Delivery::Cancelled { Delivery::Cancelled } else { Delivery::Sent };
            match new_thread {
                true => f.thread = Some(id.clone()),
                false if !id.is_empty() => f.state.message_ids.push(id.clone()),
                false => {}
            }
        })?
        .unwrap_or(job.row);
        if new_thread {
            conversations::update(app, handle, |c| c.ref_ = Some(id.clone()))?;
        }
        self.confirm(app, handle)?;
        let mut failed = None;
        if new_thread && !job.files.is_empty() {
            failed = self.attach(app, &row, &id, &job.files).await.err();
        }
        if let Some(thread) = &row.thread {
            self.follow(app, thread);
        }
        if let Some(f) = &failed {
            let note = Note {
                kind: "error",
                text: format!("Capy has the task, but not its files: {}.", f.text()),
                from: json!({"kind": "capy_thread", "thread_id": id}),
                extra: Map::from_iter([("error".to_string(), "attachments_failed".into())]),
                ..Default::default()
            };
            self.file(app, &row, note, |_| {}).await?;
        }
        let mut result = self.sent(app, &row)?;
        if failed.is_some() {
            result["attachment_status"] = "failed".into();
        }
        Ok(result)
    }

    /// Files cannot come with the message that starts a thread.
    async fn attach(&self, app: &SharedApp, row: &Follow, thread: &str, files: &[Upload]) -> Result<(), Failure> {
        let names: Vec<String> = files.iter().map(|f| text::field(&f.name)).collect();
        let body = json!({
            "text": format!("Files for this task: {}", names.join(", ")), "delivery": "steer",
            "clientKey": files_key(&row.handle),
        });
        let path = format!("/threads/{thread}/message");
        self.post(app, &row.state.agent, &row.state.target, &path, &body, files, ATTEMPTS).await.map(drop)
    }

    /// Capy has the message: an open question about that is settled.
    pub fn confirm(&self, app: &SharedApp, handle: &str) -> Result<()> {
        conversations::update(app, handle, |c| {
            if c.open && c.status == "pending" {
                c.status = "working".into();
            }
        })?;
        Ok(())
    }

    fn sent(&self, app: &SharedApp, row: &Follow) -> Result<Value> {
        let status = conversations::get(app, &row.handle)?.map(|c| c.status);
        Ok(json!({
            "handle": row.handle, "conversation": row.handle, "thread_id": row.thread, "target": row.state.target,
            "route": row.state.route, "mode": row.mode(), "status": status,
            "next": format!("Call wait(conversation=\"{}\") for the answer.", row.handle),
        }))
    }
}

fn files_key(handle: &str) -> String {
    format!("files-{handle}")
}

/// Id of the last message. Tool entries have ids of another kind, which are no cursors.
pub(super) fn newest(items: &[Value]) -> Option<String> {
    let mut messages = items.iter().rev().filter_map(Message::parse);
    messages.find(|m| m.source != "tool" && !m.id.is_empty()).map(|m| m.id)
}

/// A version 8 UUID from the start of a hex digest.
fn uuid(digest: &str) -> String {
    let variant = match digest.as_bytes().get(16) {
        Some(b) => ["8", "9", "a", "b"][usize::from(*b) % 4],
        None => "8",
    };
    format!("{}-{}-8{}-{variant}{}-{}", &digest[..8], &digest[8..12], &digest[13..16], &digest[17..20], &digest[20..32])
}
