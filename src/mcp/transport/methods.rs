//! The JSON-RPC methods of both eras.

use super::*;
use crate::{
    core::{guide, inbox},
    mcp::{call_result, events, tasks},
};
use serde_json::Map;

/// Tools that hold the request open. They end with it, so that nothing is marked read for a client that has left.
const LONG_POLLS: &[&str] = &["wait", "slack_wait", "capy_wait"];

impl Call {
    pub(super) async fn dispatch(&self, method: &str, params: &Value) -> Result<Reply, RpcError> {
        let modern = self.era == Era::Modern;
        let result = match method {
            "initialize" if !modern => self.initialize(params).await?,
            "ping" if !modern => json!({}),
            "server/discover" if modern => self.discover(),
            "tools/list" => json!({"tools": crate::mcp::registry::list(&self.app, &self.who)}),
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
            _ => self.extension(method, params).await?,
        };
        Ok(Reply::Result(result))
    }

    async fn extension(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let empty = json!({});
        let params = if params.is_null() { &empty } else { params };
        if method.starts_with("tasks/") {
            if self.era != Era::Modern || !tasks_enabled(&self.app) {
                return Err(RpcError::unknown_method(method));
            }
            if !client_has_tasks(params) {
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
        let sync = guide::memory_sync_line(&self.app).await;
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
            "resources": {"listChanged": live, "subscribe": live},
            "tools": {"listChanged": live},
            "extensions": {EVENTS: {}},
            "events": {},
        });
        merge(&mut out, events::capabilities(&self.app));
        if live && tasks_enabled(&self.app) {
            merge(&mut out, json!({"extensions": {TASKS: {}}}));
            merge(&mut out, tasks::capabilities(&self.app));
        }
        out
    }

    async fn tools_call(&self, params: &Value) -> Result<Reply, RpcError> {
        let Some(name) = params["name"].as_str().map(str::to_string) else { return Err(RpcError::params()) };
        let mut args = match &params["arguments"] {
            Value::Null => json!({}),
            Value::Object(m) => Value::Object(m.clone()),
            _ => return Err(RpcError::params()),
        };
        if LONG_POLLS.contains(&name.as_str()) {
            return Ok(tokio::select! {
                result = call_result(&self.app, &self.who, &name, args) => Reply::Result(result),
                () = revoked(&self.app, &self.who.agent, self.token.as_deref()) => {
                    Reply::Http(self.invalid_token("This credential was revoked."))
                }
            });
        }
        // With tasks the client follows the work itself, so `wait_s` must not hold the answer back.
        let as_task = name == "send" && self.era == Era::Modern && tasks_enabled(&self.app) && client_has_tasks(params);
        let wait_s = if as_task { args.as_object_mut().and_then(|a| a.remove("wait_s")) } else { None };

        // On its own task: work that has begun finishes even when the client hangs up.
        let (app, who) = (self.app.clone(), self.who.clone());
        let running = tokio::spawn(async move { call_result(&app, &who, &name, args).await });
        let result = running.await.map_err(|e| {
            tracing::error!("tool call ended early: {e}");
            RpcError::new(INTERNAL, "Internal error")
        })?;
        Ok(Reply::Result(if as_task { self.sent_as_task(result, params, wait_s).await } else { result }))
    }

    /// Turns a successful send to a Capy block into a task; any other send keeps its ordinary result.
    async fn sent_as_task(&self, mut result: Value, params: &Value, wait_s: Option<Value>) -> Value {
        let sent = &result["structuredContent"];
        let (Some(block), Some(handle)) =
            (sent["block"].as_str(), sent["conversation"].as_str().or(sent["handle"].as_str()))
        else {
            return result;
        };
        if self.app.blocks().get(block).is_some_and(|b| b.cfg().kind == "capy") {
            let get = json!({"taskId": handle, "_meta": params["_meta"]});
            return match tasks::method(&self.app, &self.who, None, "tasks/get", &get).await {
                Some(Ok(mut task)) if task["taskId"].is_string() => {
                    task["resultType"] = json!("task");
                    task
                }
                _ => result,
            };
        }
        let wait = wait_s.and_then(|w| w.as_f64()).unwrap_or(0.0);
        if wait > 0.0 {
            let (_, max) = inbox::wait_limits(&self.app, &self.who.agent);
            let handle = handle.to_string();
            if let Ok(got) = inbox::wait_for(&self.app, &self.who, Some(&handle), wait.min(max)).await {
                let sent = &mut result["structuredContent"];
                sent["replies"] = got["items"].clone();
                sent["cursor"] = got["cursor"].clone();
                sent["timed_out"] = got["timed_out"].clone();
                result["content"][0]["text"] = json!(result["structuredContent"].to_string());
            }
        }
        result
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
            let own = self.inbox_uri();
            let readable = token == "me" || crate::util::ct_eq(uri, &own);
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

fn tasks_enabled(app: &SharedApp) -> bool {
    app.blocks().values().any(|b| b.cfg().kind == "capy")
}

fn client_has_tasks(params: &Value) -> bool {
    params["_meta"][META_CAPABILITIES]["extensions"][TASKS].is_object()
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
