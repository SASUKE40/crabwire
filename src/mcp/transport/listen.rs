//! `subscriptions/listen`: a stream that tells a client that something changed, never what.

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
    id: Value,
    filter: Filter,
    out: mpsc::Sender<Bytes>,
}

impl Call {
    pub(super) fn listen(&self, id: &Value, params: &Value) -> Result<Response, RpcError> {
        let filter = Filter::accept(self, &params["notifications"])?;
        let permit = self
            .app
            .mcp
            .transport
            .streams
            .clone()
            .try_acquire_owned()
            .map_err(|_| RpcError::new(INTERNAL, "Too many open streams. Try again later."))?;
        // Before the acknowledgement, so that nothing falls between it and the first notification.
        let events = self.app.bus.subscribe();
        let (out, frames) = mpsc::channel(64);
        let stream = Stream {
            app: self.app.clone(),
            who: self.who.clone(),
            token: self.token.clone(),
            id: id.clone(),
            filter,
            out,
        };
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
        Ok((headers, Body::from_stream(body)).into_response())
    }
}

impl Stream {
    async fn run(self, mut events: broadcast::Receiver<Event>) {
        if !self
            .notify("notifications/subscriptions/acknowledged", json!({"notifications": self.filter.to_json()}))
            .await
        {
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

    async fn notify(&self, method: &str, mut params: Value) -> bool {
        params["_meta"] = json!({META_SUBSCRIPTION: self.id});
        self.out.send(frame(&json!({"jsonrpc": "2.0", "method": method, "params": params}))).await.is_ok()
    }

    /// Settings changed and the server starts anew: lists may differ, and the stream ends in good order.
    async fn finish(&self) {
        for (on, list) in
            [(self.filter.tools, "tools"), (self.filter.prompts, "prompts"), (self.filter.resources, "resources")]
        {
            if on && !self.notify(&format!("notifications/{list}/list_changed"), json!({})).await {
                return;
            }
        }
        let meta = json!({META_SUBSCRIPTION: self.id, META_SERVER: server_info(&self.app)});
        let result = json!({"resultType": "complete", "_meta": meta});
        let _ = self.out.send(frame(&json!({"jsonrpc": "2.0", "id": self.id, "result": result}))).await;
    }
}
