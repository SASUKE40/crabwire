//! Streams that tell a client that something changed, never what: `subscriptions/listen`, and the plain `GET` of clients
//! that know the handshake only.

use super::*;
use crate::{
    bus::Event,
    core::{conversations, inbox},
};
use futures::StreamExt;
use std::{convert::Infallible, time::Duration};
use tokio::{
    sync::{broadcast, mpsc},
    time::{Instant, MissedTickBehavior, interval_at},
};

const PING: Duration = Duration::from_secs(15);
/// The address of the caller's own inbox that stays the same after a restart.
pub(super) const INBOX: &str = "crabwire://inbox/me";

/// What this stream agreed to send.
#[derive(Default)]
struct Filter {
    tools: bool,
    prompts: bool,
    resources: bool,
    /// The caller's own inbox address, when subscribed.
    inbox: Option<String>,
}

impl Filter {
    fn accept(call: &Call, asked: &Value) -> Result<Self, RpcError> {
        if !asked.is_object() {
            return Err(RpcError::params());
        }
        let flag = |name: &str| match &asked[name] {
            Value::Null => Ok(false),
            Value::Bool(b) => Ok(*b),
            _ => Err(RpcError::params()),
        };
        let uris = match &asked["resourceSubscriptions"] {
            Value::Null => vec![],
            Value::Array(a) => a.iter().map(Value::as_str).collect::<Option<Vec<_>>>().ok_or_else(RpcError::params)?,
            _ => return Err(RpcError::params()),
        };
        let own = call.inbox_uri();
        // Other addresses are left out of the acknowledgement; they would never fire.
        let subscribed = call.may_read_inbox() && uris.iter().any(|u| crate::util::ct_eq(u, &own));
        Ok(Self {
            tools: flag("toolsListChanged")?,
            prompts: flag("promptsListChanged")?,
            resources: flag("resourcesListChanged")?,
            inbox: subscribed.then_some(own),
        })
    }

    fn to_json(&self) -> Value {
        let mut out = json!({});
        for (on, name) in [
            (self.tools, "toolsListChanged"),
            (self.prompts, "promptsListChanged"),
            (self.resources, "resourcesListChanged"),
        ] {
            if on {
                out[name] = json!(true);
            }
        }
        if let Some(uri) = &self.inbox {
            out["resourceSubscriptions"] = json!([uri]);
        }
        out
    }
}

fn frame(message: &Value) -> Bytes {
    Bytes::from(format!("event: message\ndata: {message}\n\n"))
}

struct Stream {
    app: SharedApp,
    who: Caller,
    token: Option<String>,
    /// The request that opened it. A `GET` has none, so nothing is acknowledged and no result ends the stream.
    id: Option<Value>,
    filter: Filter,
    out: mpsc::Sender<Bytes>,
}

impl Call {
    pub(super) fn listen(&self, id: &Value, params: &Value) -> Result<Response, RpcError> {
        let filter = Filter::accept(self, &params["notifications"])?;
        self.open(Some(id.clone()), filter)
            .ok_or_else(|| RpcError::new(INTERNAL, "Too many open streams. Try again later."))
    }

    /// Tells about new messages in the caller's own inbox. `None` when this caller has none, or no stream is free.
    pub(super) fn listen_inbox(&self) -> Option<Response> {
        let filter = Filter { inbox: Some(INBOX.into()), ..Filter::default() };
        if self.may_read_inbox() { self.open(None, filter) } else { None }
    }

    fn open(&self, id: Option<Value>, filter: Filter) -> Option<Response> {
        let permit = self.app.mcp.transport.streams.clone().try_acquire_owned().ok()?;
        // Before the acknowledgement, so that nothing falls between it and the first notification.
        let events = self.app.bus.subscribe();
        let (out, frames) = mpsc::channel(64);
        let stream =
            Stream { app: self.app.clone(), who: self.who.clone(), token: self.token.clone(), id, filter, out };
        tokio::spawn(async move {
            let _permit = permit;
            stream.run(events).await;
        });
        let body = tokio_stream::wrappers::ReceiverStream::new(frames).map(Ok::<_, Infallible>);
        let headers = [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-store"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ];
        Some((headers, Body::from_stream(body)).into_response())
    }
}

impl Stream {
    async fn run(self, mut events: broadcast::Receiver<Event>) {
        let open = match &self.id {
            Some(_) => {
                let accepted = json!({"notifications": self.filter.to_json()});
                self.notify("notifications/subscriptions/acknowledged", accepted).await
            }
            None => self.greet().await,
        };
        if !open {
            return;
        }
        // On a clock of its own: the bus carries the events of everybody, and expiry of a token is not among them.
        let mut ping = interval_at(Instant::now() + PING, PING);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let event = tokio::select! {
                () = self.out.closed() => return,
                _ = ping.tick() => {
                    if self.signed_out() || self.out.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        return;
                    }
                    continue;
                }
                event = events.recv() => event,
            };
            let alive = match event {
                Ok(Event::Item { owner, cursor, handle, kind }) if owner == self.who.agent => {
                    match &self.filter.inbox {
                        Some(uri) if self.concerns(cursor, &handle, &kind) => {
                            self.notify("notifications/resources/updated", json!({"uri": uri})).await
                        }
                        _ => true,
                    }
                }
                Ok(Event::Access { agent }) if agent == self.who.agent => {
                    if self.signed_out() {
                        return;
                    }
                    !self.filter.tools || self.notify("notifications/tools/list_changed", json!({})).await
                }
                Ok(Event::Reload) => return self.finish().await,
                Ok(_) => true,
                // Too far behind to know what was missed: the client reads its inbox and listens again.
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => return self.finish().await,
            };
            if !alive {
                return;
            }
        }
    }

    /// The credential was revoked, or its agent now has another name.
    fn signed_out(&self) -> bool {
        self.token.as_deref().is_some_and(|t| match access::authenticate(&self.app, t) {
            Ok(who) => who.is_none_or(|w| w.agent != self.who.agent),
            Err(_) => false,
        })
    }

    /// Background notes, the caller's own words and other projects do not wake anybody.
    fn concerns(&self, cursor: i64, handle: &str, kind: &str) -> bool {
        if kind == "context" {
            return false;
        }
        let item = inbox::item(&self.app, cursor).ok().flatten().unwrap_or_default();
        if item["from"]["kind"] == "agent" && item["from"]["agent"] == self.who.agent.as_str() {
            return false;
        }
        let project = match item["project"].as_str() {
            Some(p) => Some(p.to_string()),
            None => conversations::get(&self.app, handle).ok().flatten().and_then(|c| c.project),
        };
        self.who.in_scope(project.as_deref())
    }

    /// The first bytes, so that the client knows it is connected, and word of what came while it was away.
    async fn greet(&self) -> bool {
        let waiting = inbox::unread(&self.app, &self.who.agent).unwrap_or(0) > 0;
        self.out.send(Bytes::from_static(b": ping\n\n")).await.is_ok()
            && (!waiting || self.notify("notifications/resources/updated", json!({"uri": INBOX})).await)
    }

    async fn notify(&self, method: &str, mut params: Value) -> bool {
        if let Some(id) = &self.id {
            params["_meta"] = json!({META_SUBSCRIPTION: id});
        }
        self.out.send(frame(&json!({"jsonrpc": "2.0", "method": method, "params": params}))).await.is_ok()
    }

    /// Settings changed and the server starts anew: lists may differ, and the stream ends in good order.
    async fn finish(&self) {
        let Some(id) = &self.id else { return };
        for (on, list) in
            [(self.filter.tools, "tools"), (self.filter.prompts, "prompts"), (self.filter.resources, "resources")]
        {
            if on && !self.notify(&format!("notifications/{list}/list_changed"), json!({})).await {
                return;
            }
        }
        let meta = json!({META_SUBSCRIPTION: id, META_SERVER: server_info(&self.app)});
        let result = json!({"resultType": "complete", "_meta": meta});
        let _ = self.out.send(frame(&json!({"jsonrpc": "2.0", "id": id, "result": result}))).await;
    }
}
