//! Waking the agent `capy` for its mail: a message into the thread it named, else into its project's Captain.

use super::{
    AGENT, Hub,
    api::Failure,
    config::{self, Place},
    read::place_of,
};
use crate::{
    Result,
    app::SharedApp,
    core::{
        conversations, inbox, routes,
        wakes::{Fired, Routine, Wake, Waker},
    },
    text, util,
};
use async_trait::async_trait;
use regex::Regex;
use serde_json::json;
use std::sync::{Arc, LazyLock};

static BOUND: LazyLock<Regex> = LazyLock::new(|| Regex::new("^jam_[A-Za-z0-9]{10,40}$").unwrap());

/// Messages an answer may be away from the one that named the thread.
const MAX_STEPS: usize = 20;
const MAX_TEXT: usize = 60_000;

pub(super) struct CapyWaker(pub Arc<Hub>);

#[async_trait]
impl Waker for CapyWaker {
    /// Threads are no routines: where a message goes depends on the message.
    fn routines(&self, _app: &SharedApp) -> Result<Vec<Routine>> {
        Ok(vec![])
    }

    async fn place_for(
        &self,
        app: &SharedApp,
        agent: &str,
        handle: &str,
        project: Option<&str>,
    ) -> Result<Option<Routine>> {
        if agent != AGENT || self.0.settings.read_key(app).is_none() {
            return Ok(None);
        }
        let place = match self.0.bound_thread(app, handle).await? {
            Some(place) => Some(place),
            None => self.0.project_captain(app, project).await?,
        };
        Ok(place.map(|place| Routine {
            block: self.0.name().into(),
            name: format!("{}:{}", place.kind, place.id),
            agent: AGENT.into(),
            project: None,
            primary: false,
        }))
    }

    async fn fire(&self, app: &SharedApp, wake: &Wake) -> Fired {
        self.0.wake(app, wake).await
    }
}

impl Hub {
    /// The thread Capy named in the latest message of its own that this one answers.
    async fn bound_thread(&self, app: &SharedApp, handle: &str) -> Result<Option<Place>> {
        let mut next = conversations::get(app, handle)?.and_then(|c| c.in_reply_to);
        for _ in 0..MAX_STEPS {
            let Some(c) = next.as_deref().map(|h| conversations::get(app, h)).transpose()?.flatten() else { break };
            let named = c.data["capy_thread"].as_str().filter(|_| c.sender() == Some(AGENT));
            if let Some(id) = named.filter(|id| BOUND.is_match(id) || config::is_code(id)) {
                return Ok(match self.thread(app, id).await {
                    Ok(thread) => {
                        let id = thread["id"].as_str().filter(|id| config::path_id(id).is_ok());
                        id.map(|id| Place::new("thread", id))
                    }
                    Err(f) if matches!(f.status(), 400 | 403 | 404) => None,
                    // Not known right now. The attempt to write there tells more, but only an id can be written to.
                    Err(_) => (!config::is_code(id)).then(|| Place::new("thread", id)),
                });
            }
            next = c.in_reply_to;
        }
        Ok(None)
    }

    async fn project_captain(&self, app: &SharedApp, project: Option<&str>) -> Result<Option<Place>> {
        let Some(project) = project else { return Ok(None) };
        let own = |r: &serde_json::Value| {
            r["destination"] == self.name() && r["project"] == project && (r["agent"].is_null() || r["agent"] == AGENT)
        };
        let mut found: Vec<_> = routes::list(app)?.into_iter().filter(own).collect();
        // The one for Capy itself goes first.
        found.sort_by_key(|r| r["agent"].is_null());
        let Some(place) = found.iter().filter_map(place_of).find(|p| p.kind == "captain") else { return Ok(None) };
        let id = match config::recognise(&place.id) {
            Some(_) => place.id,
            None => match self.captain(app, &place.id).await {
                Ok(captain) => captain.id,
                Err(e) => {
                    tracing::debug!("no Captain to wake: {e}");
                    return Ok(None);
                }
            },
        };
        Ok(config::path_id(&id).ok().map(|id| Place::new("captain", id)))
    }

    /// One attempt. Capy drops a repeat with the same key, so a second attempt cannot wake twice.
    async fn wake(&self, app: &SharedApp, wake: &Wake) -> Fired {
        let failed =
            |reason: &str, retry_after, permanent| Fired::Failed { reason: reason.into(), retry_after, permanent };
        let Some((kind, id)) = wake.routine.name.split_once(':') else {
            return failed("provider refused the wake", None, true);
        };
        if self.is_capped(app) {
            return failed("daily cap reached", None, true);
        }
        let target = Place::new(kind, id).address(self.name());
        let delivery = if kind == "captain" { self.settings.captain_delivery.as_str() } else { "queue" };
        let body = json!({"text": compose(wake), "delivery": delivery, "clientKey": client_key(app, wake)});
        let sender = wake.from["agent"].as_str().unwrap_or(AGENT);
        match self.post(app, sender, &target, &format!("/threads/{id}/message"), &body, &[], 1).await {
            Ok(_) => Fired::Ok(json!({"routine": id, "wake_target": target, "thread_id": id})),
            Err(Failure::NoKey) => failed("credentials_unavailable", None, true),
            Err(Failure::Connect) => failed("connect_failed", None, false),
            Err(Failure::Upload) => failed("provider refused the wake", None, true),
            Err(Failure::Lost) => Fired::Ambiguous { reason: "request_unconfirmed".into() },
            Err(Failure::Status { status, retry_after, .. }) => match status {
                401 | 403 => failed("credentials_rejected", None, true),
                429 => failed("rate_limited", retry_after, false),
                503 => failed("provider_error", retry_after, false),
                408 | 500.. => Fired::Ambiguous { reason: "provider_error".into() },
                _ => failed("http_refused", None, true),
            },
        }
    }
}

/// `wake-<handle>`. A later message on the same handle is a wake of its own.
fn client_key(app: &SharedApp, wake: &Wake) -> String {
    if wake.is_digest() {
        return format!("wake-digest-{}", wake.cursor);
    }
    let first = inbox::items_of(app, std::slice::from_ref(&wake.handle), 0, 1).ok();
    let first = first.and_then(|items| items.first()?["cursor"].as_i64()).unwrap_or(wake.cursor);
    match first == wake.cursor {
        true => format!("wake-{}", wake.handle),
        false => format!("wake-{}-{}", wake.handle, wake.cursor),
    }
}

fn compose(wake: &Wake) -> String {
    let subject = wake.subject.trim();
    let message = match util::clip(&wake.text, MAX_TEXT) {
        // A frame that lost its end would let the note below pass for a part of it.
        cut if cut.len() < wake.text.len() && cut.contains(text::OPEN) && !cut.contains(text::CLOSE) => {
            format!("{cut}\n{}\n{}", text::CLOSE, text::FOOTER)
        }
        cut => cut,
    };
    let message = if subject.is_empty() { message } else { format!("{subject}\n\n{message}") };
    if wake.is_digest() {
        return message;
    }
    let named = ["label", "name", "agent", "id"].iter().filter_map(|k| wake.from[*k].as_str()).map(text::field);
    let from = util::clip(&named.into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into()), 120);
    let handle = &wake.handle;
    format!(
        "{message}\n\n---\nThis message came to your crabwire mailbox from {from} (trust {}). It belongs to conversation \
         {handle}. Answer it with the crabwire tool: reply(conversation=\"{handle}\", text=<answer>, final=true).",
        wake.trust
    )
}
