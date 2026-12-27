//! The JSON-RPC methods of both eras.

use super::*;
use crate::{
    core::guide,
    mcp::{call_result, events, tasks},
};
use serde_json::Map;

/// Tools that hold the request open. They end with it, so that nothing is marked read for a client that has left.
const LONG_POLLS: &[&str] = &["wait"];

impl Call {
    pub(super) async fn dispatch(&self, method: &str, params: &Value) -> Result<Reply, RpcError> {
        let modern = self.era == Era::Modern;
        let result = match method {
            "initialize" if !modern => self.initialize(params).await?,
            "ping" if !modern => json!({}),
            "server/discover" if modern => self.discover(),
            "tools/list" => json!({"tools": crate::mcp::registry::shown(&self.app, &self.who)}),
            "tools/call" => return self.tools_call(params).await,
            "prompts/list" => self.prompts_list(),
            "prompts/get" => self.prompts_get(params)?,
            "resources/list" => self.resources_list(),
            "resources/templates/list" => json!({"resourceTemplates": [{
                "uriTemplate": "crabwire://inbox/{token}", "name": "inbox", "title": "Inbox signal",
                "description": "Changes when a new message arrives. Read crabwire://inbox/me for your own address.",
                "mimeType": "application/json",
            }]}),
            "resources/read" => self.resources_read(params)?,
            "resources/subscribe" | "resources/unsubscribe" if !modern => self.resources_subscribe(params)?,
            _ => self.extension(method, params).await?,
        };
        Ok(Reply::Result(result))
    }

    async fn extension(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let empty = json!({});
        let params = if params.is_null() { &empty } else { params };
        if method.starts_with("tasks/") {
            if self.era != Era::Modern || tasks::capabilities(&self.app).is_null() {
                return Err(RpcError::unknown_method(method));
            }
            if !tasks::declared(&params["_meta"][META_CAPABILITIES]) {
                return Err(RpcError::new(MISSING_CAPABILITY, "This method needs the tasks capability")
                    .data(json!({"requiredCapabilities": {"extensions": {TASKS: {}}}})));
            }
            if let Some(result) = tasks::method(&self.app, &self.who, None, method, params).await {
                return result.map_err(Into::into);
            }
        } else if let Some(result) = events::method(&self.app, &self.who, None, method, params).await {
            return result.map_err(Into::into);
        }
        Err(RpcError::unknown_method(method))
    }

    async fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        let client = &params["clientInfo"];
        let Some(asked) = params["protocolVersion"].as_str() else { return Err(RpcError::params()) };
        if !params["capabilities"].is_object() || !client["name"].is_string() || !client["version"].is_string() {
            return Err(RpcError::params());
        }
        let version = if LEGACY.contains(&asked) { asked } else { LATEST_LEGACY };
        let sync = guide::memory_sync_line(&self.app);
        Ok(json!({
            "protocolVersion": version,
            "capabilities": self.capabilities(),
            "serverInfo": server_info(&self.app),
            "instructions": format!("{}\n\n{sync}", guide::instructions(&self.app, &self.who)),
        }))
    }

    fn discover(&self) -> Value {
        json!({
            "resultType": "complete",
            "supportedVersions": [MODERN],
            "capabilities": self.capabilities(),
            "instructions": guide::instructions(&self.app, &self.who),
        })
    }

    fn capabilities(&self) -> Value {
        let live = self.era == Era::Modern;
        let mut out = json!({
            "prompts": {"listChanged": live},
            "resources": {"listChanged": live, "subscribe": true},
            "tools": {"listChanged": live},
            "extensions": {EVENTS: {}},
            "events": {},
        });
        merge(&mut out, events::capabilities(&self.app));
        if live {
            merge(&mut out, tasks::capabilities(&self.app));
        }
        out
    }

    async fn tools_call(&self, params: &Value) -> Result<Reply, RpcError> {
        let Some(name) = params["name"].as_str().map(str::to_string) else { return Err(RpcError::params()) };
        let args = match &params["arguments"] {
            Value::Null => json!({}),
            Value::Object(m) => Value::Object(m.clone()),
            _ => return Err(RpcError::params()),
        };
        let (name, mut args) = crate::mcp::registry::meant(name, args);
        if LONG_POLLS.contains(&name.as_str()) {
            return Ok(tokio::select! {
                result = call_result(&self.app, &self.who, &name, args) => Reply::Result(result),
                () = revoked(&self.app, &self.who.agent, self.token.as_deref()) => {
                    Reply::Http(self.invalid_token("This credential was revoked."))
                }
            });
        }
        let as_task = name == "send" && self.era == Era::Modern && tasks::declared(&params["_meta"][META_CAPABILITIES]);
        if as_task {
            tasks::before_send(&self.app, &self.who, &mut args).await;
        }
        // On its own task: work that has begun finishes even when the client hangs up.
        let (app, who) = (self.app.clone(), self.who.clone());
        let running = tokio::spawn(async move { call_result(&app, &who, &name, args).await });
        let result = running.await.map_err(|e| {
            tracing::error!("tool call ended early: {e}");
            RpcError::new(INTERNAL, "Internal error")
        })?;
        let task = as_task.then(|| tasks::from_send(&self.app, &result["structuredContent"])).flatten();
        Ok(Reply::Result(task.unwrap_or(result)))
    }

    fn prompts_list(&self) -> Value {
        let prompts: Vec<Value> = guide::setup_guides(&self.app)
            .into_iter()
            .map(|(name, title, _)| json!({"name": name, "title": title, "description": format!("{title} step by step.")}))
            .collect();
        json!({"prompts": prompts})
    }

    fn prompts_get(&self, params: &Value) -> Result<Value, RpcError> {
        let name = params["name"].as_str().ok_or_else(RpcError::params)?;
        let (_, title, text) =
            guide::setup_guides(&self.app).into_iter().find(|(n, ..)| n == name).ok_or_else(|| {
                RpcError::new(INVALID_PARAMS, format!("Unknown prompt: {}", crate::util::clip(name, 100)))
            })?;
        Ok(json!({
            "description": title,
            "messages": [{"role": "user", "content": {"type": "text", "text": text}}],
        }))
    }

    fn resources_list(&self) -> Value {
        let resources: Vec<Value> = guide::setup_guides(&self.app)
            .into_iter()
            .map(|(name, title, _)| {
                json!({"uri": resource_uri(&name), "name": name, "title": title, "mimeType": "text/markdown"})
            })
            .collect();
        json!({"resources": resources})
    }

    fn resources_read(&self, params: &Value) -> Result<Value, RpcError> {
        let uri = params["uri"].as_str().ok_or_else(RpcError::params)?;
        let data = json!({"uri": uri});
        if let Some(token) = uri.strip_prefix("crabwire://inbox/") {
            // Clients of the handshake hear about `me` on their stream.
            let own = if self.era == Era::Modern { self.inbox_uri() } else { listen::INBOX.to_string() };
            let readable = token == "me" || crate::util::ct_eq(uri, self.inbox_uri());
            if !readable || !self.may_read_inbox() {
                return Err(RpcError::new(INTERNAL, "This inbox is not yours to read").data(data));
            }
            let text = json!({
                "uri": own, "mailbox": self.who.agent,
                "next": "Subscribe to this uri to learn about new messages. Call the inbox tool to read them.",
            });
            return Ok(json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": text.to_string()}]}));
        }
        let (.., text) = guide::setup_guides(&self.app)
            .into_iter()
            .find(|(name, ..)| resource_uri(name) == uri)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "Resource not found").data(data))?;
        Ok(json!({"contents": [{"uri": uri, "mimeType": "text/markdown", "text": text}]}))
    }

    /// `resources/subscribe` and its opposite. The stream reports the caller's inbox anyway, so nothing is kept.
    fn resources_subscribe(&self, params: &Value) -> Result<Value, RpcError> {
        let uri = params["uri"].as_str().ok_or_else(RpcError::params)?;
        let own = uri == listen::INBOX || crate::util::ct_eq(uri, self.inbox_uri());
        if own && self.may_read_inbox() {
            return Ok(json!({}));
        }
        Err(RpcError::new(INVALID_PARAMS, "Only crabwire://inbox/me can be subscribed to").data(json!({"uri": uri})))
    }

    /// Private address of the caller's own mailbox. Nobody else can derive it, and it changes with every start.
    pub(super) fn inbox_uri(&self) -> String {
        let mac = crate::util::hmac_sha256(&self.app.mcp.transport.salt, self.who.agent.as_bytes());
        format!("crabwire://inbox/{}", hex::encode(&mac[..16]))
    }

    pub(super) fn may_read_inbox(&self) -> bool {
        self.who.limits.tools.as_ref().is_none_or(|t| t.iter().any(|t| t == "inbox" || t == "wait"))
    }
}

/// `setup-slack` is `crabwire://setup/slack`.
fn resource_uri(name: &str) -> String {
    format!("crabwire://setup/{}", name.strip_prefix("setup-").unwrap_or(name))
}

/// Adds the members of `more` to `base`, object by object.
fn merge(base: &mut Value, more: Value) {
    match (base, more) {
        (Value::Object(base), Value::Object(more)) => {
            for (k, v) in more {
                merge(base.entry(k).or_insert_with(|| Value::Object(Map::new())), v);
            }
        }
        (_, Value::Null) => {}
        (base, more) => *base = more,
    }
}
