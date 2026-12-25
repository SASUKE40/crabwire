//! MCP server over Streamable HTTP: transport and sessions, tool registry, events and tasks extensions.

use crate::{
    Error, Result,
    app::SharedApp,
    core::{self, access},
    types::{Caller, ToolOutput},
};
use axum::Router;
use serde_json::{Value, json};

pub mod events;
pub mod registry;
pub mod tasks;
pub mod transport;

#[derive(Default)]
pub struct State {
    pub transport: transport::State,
    pub events: events::State,
    pub tasks: tasks::State,
}

pub fn routes() -> Router<SharedApp> {
    transport::routes()
}

/// The single path by which any tool runs: schema validation, policy, dispatch to core or block, activity note.
/// The console and the CLI-facing server code use it too.
pub async fn call_tool(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    let args = registry::prepare(app, tool, args)?;
    let who = &access::admit(app, who, tool, &args)?;
    run(app, who, tool, args).await
}

/// Dispatch of prepared and authorised arguments.
async fn run(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    let out = if core::has_tool(tool) {
        core::call(app, who, tool, args).await?
    } else if let Some(block) = registry::block_for(app, tool) {
        block.call_tool(app, who, tool, args).await?
    } else {
        return Err(Error::not_found(format!("Unknown tool: {tool}")));
    };
    access::note_active(app, who);
    Ok(out)
}

/// `tools/call` result for an MCP client. Every failure is a result with `isError`, never a protocol error.
async fn call_result(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Value {
    let admitted =
        registry::prepare(app, tool, args).and_then(|args| access::admit(app, who, tool, &args).map(|who| (who, args)));
    match admitted {
        Err(e) => failure(tool, &e, false),
        Ok((who, args)) => match run(app, &who, tool, args).await {
            Ok(out) => success(tool, out),
            Err(e) => failure(tool, &e, true),
        },
    }
}

fn success(tool: &str, out: ToolOutput) -> Value {
    let (text, structured) = match out.structured {
        Value::Object(m) => {
            let v = Value::Object(m);
            (compact_text(tool, &v), v)
        }
        Value::String(s) => (s.clone(), json!({"result": s})),
        other => {
            let v = json!({"result": other});
            (v.to_string(), v)
        }
    };
    let mut content = vec![json!({"type": "text", "text": text})];
    content.extend(out.content);
    let mut result = json!({"content": content, "isError": false});
    // The archive travels as an embedded resource; the tool declares no output schema.
    if tool != "memory_export" {
        result["structuredContent"] = structured;
    }
    result
}

/// The object as compact JSON. A file fetched from a device is named rather than repeated.
fn compact_text(tool: &str, v: &Value) -> String {
    if tool == "companion_invoke" && v["result"]["content_b64"].is_string() {
        let mut short = v.clone();
        short["result"]["content_b64"] = json!("(see result.content_b64 in the structured content)");
        return short.to_string();
    }
    v.to_string()
}

/// Refusals that say the same whether a thing is missing or merely not readable.
const UNIFORM: &[&str] = &["Conversation not found.", "message not found", "memory not found", "Delivery unavailable."];

/// `ran` tells a failure inside the tool from a refusal before it started.
fn failure(tool: &str, e: &Error, ran: bool) -> Value {
    if e.code == "owner_required"
        && let Some(link) = e.message.split_whitespace().find(|w| w.starts_with("http") && w.contains("/grant/"))
    {
        let text = if e.message.trim() == link {
            format!(
                "Only the owner can use {tool}. Ask the owner to open this link and allow it, then call {tool} again: {link}"
            )
        } else {
            e.message.clone()
        };
        return json!({
            "content": [{"type": "text", "text": text}], "isError": true,
            "structuredContent": {"error": "owner_required", "approval_link": link},
        });
    }
    let message = if e.status == 500 {
        tracing::error!(tool, "{}", e.message);
        "Something went wrong inside the server. Try again; if it keeps failing, call report_issue."
    } else {
        e.message.as_str()
    };
    let bare = !ran
        || e.status == 403
        || e.code == "owner_required"
        || UNIFORM.contains(&message)
        || core::memory::TOOLS.contains(&tool);
    let text = if bare { message.to_string() } else { format!("Error executing tool {tool}: {message}") };
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: &Value) -> &str {
        v["content"][0]["text"].as_str().unwrap()
    }

    #[test]
    fn results_are_wrapped_by_shape() {
        let object = success("status", json!({"a": 1, "b": [true]}).into());
        assert_eq!(text(&object), r#"{"a":1,"b":[true]}"#);
        assert_eq!(object["structuredContent"], json!({"a": 1, "b": [true]}));
        assert_eq!(object["isError"], false);
        let string = success("context_pack", String::from("# Atlas").into());
        assert_eq!((text(&string), &string["structuredContent"]), ("# Atlas", &json!({"result": "# Atlas"})));
        let list = success("slack_channels", json!([{"id": "C1"}]).into());
        assert_eq!(list["structuredContent"], json!({"result": [{"id": "C1"}]}));
    }

    #[test]
    fn exports_carry_an_embedded_file_and_no_structured_content() {
        let resource =
            json!({"type": "resource", "resource": {"uri": "crabwire://memory/export/20260105.zip", "blob": "UEs="}});
        let out =
            success("memory_export", ToolOutput { structured: json!("1 entry"), content: vec![resource.clone()] });
        assert_eq!(out["content"], json!([{"type": "text", "text": "1 entry"}, resource]));
        assert!(out.get("structuredContent").is_none());
    }

    #[test]
    fn device_files_are_only_in_structured_content() {
        let out = success("companion_invoke", json!({"result": {"name": "a", "content_b64": "QUJD"}}).into());
        assert!(!text(&out).contains("QUJD"));
        assert_eq!(out["structuredContent"]["result"]["content_b64"], "QUJD");
    }

    #[test]
    fn errors_get_the_prefix_only_when_the_tool_ran() {
        let msg = |tool: &str, e: Error, ran| text(&failure(tool, &e, ran)).to_string();
        assert_eq!(msg("send", Error::invalid("text is empty"), true), "Error executing tool send: text is empty");
        assert_eq!(msg("send", Error::invalid("Check task."), false), "Check task.");
        assert_eq!(msg("routes_set", Error::forbidden("not yours"), true), "not yours");
        assert_eq!(msg("status", Error::not_found("Conversation not found."), true), "Conversation not found.");
        assert_eq!(msg("memory_write", Error::invalid("bad namespace"), true), "bad namespace");
        assert!(!msg("send", Error::internal("no such table: x"), true).contains("table"));
    }

    #[test]
    fn owner_only_refusal_carries_the_approval_link() {
        let link = "https://crabwire.example.com/grant/abc";
        let v = failure("connect_code", &Error::new(403, "owner_required", link), false);
        assert_eq!(v["structuredContent"], json!({"error": "owner_required", "approval_link": link}));
        assert!(text(&v).contains(link));
        let v = failure("connect_code", &Error::new(403, "owner_required", "Ask the owner."), false);
        assert!(v.get("structuredContent").is_none());
    }
}
