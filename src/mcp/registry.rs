//! Tool definitions (`tools.json`): names, descriptions, annotations, input schemas; argument validation.
//!
//! A definition is only text. A tool exists for a caller when a core module implements it or an enabled block lists it
//! in its manifest, and `core::access::may_list` allows it.

use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Block,
    core::{self, access},
    types::Caller,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

/// What an agent sees at once. Every other tool is behind `more_tools`: long lists cost an agent its attention, and each
/// session the tokens. Tools of a block are only there while it is on.
const EVERYDAY: &[&str] = &[
    "crabwire_guide",
    MORE,
    "connect",
    "setup_test",
    "login_link",
    "inbox",
    "wait",
    "send",
    "reply",
    "result",
    "targets",
    "project_list",
    "project_create",
    "context_pack",
    "memory_search",
    "memory_read",
    "memory_list",
    "memory_write",
    "memory_delete",
    "file_upload",
    "files_list",
    "file_read",
    "slack_channels",
    "slack_search",
    "slack_history",
    "slack_thread",
    "slack_post",
    "slack_react",
    "discord_post",
    "telegram_post",
    "matrix_post",
    "lark_post",
    "github_reply",
    "github_comment",
    "github_label",
    "github_open_issue",
    "github_link_duplicate",
    "github_notify_owner",
    "routine_pickup",
    "capy_list",
    "capy_captains",
    "capy_captain_digest",
];

pub const MORE: &str = "more_tools";

struct Definitions {
    entries: Vec<Value>,
    index: HashMap<String, usize>,
}

/// The bundled file is checked by a test, so a parse error cannot reach a release.
static DEFINITIONS: LazyLock<Definitions> = LazyLock::new(|| {
    let mut entries: Vec<Value> = serde_json::from_str(include_str!("tools.json")).unwrap_or_else(|e| {
        tracing::error!("tools.json: {e}");
        vec![]
    });
    for entry in &mut entries {
        entry["outputSchema"] = json!({"type": "object", "additionalProperties": true});
    }
    let index = entries.iter().enumerate().map(|(i, e)| (name_of(e).to_string(), i)).collect();
    Definitions { entries, index }
});

fn name_of(entry: &Value) -> &str {
    entry["name"].as_str().unwrap_or_default()
}

fn lookup(name: &str) -> Option<&'static Value> {
    DEFINITIONS.entries.get(*DEFINITIONS.index.get(name)?)
}

/// Input schema of a bundled definition, before any policy.
pub(super) fn input_schema(tool: &str) -> Option<&'static Value> {
    lookup(tool).map(|e| &e["inputSchema"])
}

fn prefix(text: &str) -> String {
    text.replace('-', "_")
}

/// `tools/list` for this caller. A key that is limited to some tools gets just those.
pub fn shown(app: &SharedApp, who: &Caller) -> Vec<Value> {
    let mut out = list(app, who);
    if who.limits.tools.is_none() {
        out.retain(|e| is_everyday(app, name_of(e)));
    }
    out
}

fn is_everyday(app: &SharedApp, tool: &str) -> bool {
    let definition = lookup(tool).or_else(|| renamed(block_for(app, tool)?.as_ref(), tool));
    definition.is_some_and(|e| EVERYDAY.contains(&name_of(e)))
}

/// `more_tools` without arguments for a tool: the definition of `tool`, else what [`shown`] leaves out.
pub fn more(app: &SharedApp, who: &Caller, tool: Option<&str>) -> Result<Value> {
    let mut all = list(app, who);
    if let Some(tool) = tool {
        let found = all.iter_mut().find(|e| name_of(e) == tool).map(Value::take);
        let e = found.ok_or_else(|| Error::not_found(format!("Unknown tool: {tool}")))?;
        return Ok(json!({"name": tool, "description": e["description"], "inputSchema": e["inputSchema"]}));
    }
    all.retain(|e| !is_everyday(app, name_of(e)));
    let rows: Vec<Value> = all.iter().map(|e| json!({"name": e["name"], "description": e["description"]})).collect();
    Ok(json!({"tools": rows}))
}

/// The call that is meant: `more_tools` with a tool and its arguments stands for a call of that tool, with all its checks.
pub fn meant(name: String, args: Value) -> (String, Value) {
    if name == MORE
        && let Some(tool) = args["tool"].as_str()
    {
        // Some clients write nested objects as text.
        let inner = match &args["arguments"] {
            Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
            other => other.clone(),
        };
        if inner.is_object() && tool != MORE {
            return (tool.to_string(), inner);
        }
    }
    (name, args)
}

/// Every tool this caller may use, in a stable order.
pub fn list(app: &SharedApp, who: &Caller) -> Vec<Value> {
    let mut out: Vec<Value> = DEFINITIONS
        .entries
        .iter()
        .filter(|e| exists(app, name_of(e)) && access::may_list(app, who, name_of(e)))
        .cloned()
        .collect();
    // Tools of a block whose config name differs from its type.
    for (block, tool) in app.blocks().values().flat_map(|b| b.manifest().tools.into_iter().map(move |t| (b, t))) {
        if lookup(&tool).is_none()
            && let Some(def) = renamed(block.as_ref(), &tool)
            && access::may_list(app, who, &tool)
        {
            let mut entry = def.clone();
            entry["name"] = json!(tool);
            out.push(entry);
        }
    }
    out
}

/// Definition behind a tool named after the block's own name: `<name>_post` of a `telegram` block is `telegram_post`.
fn renamed(block: &dyn Block, tool: &str) -> Option<&'static Value> {
    let cfg = block.cfg();
    let action = tool.strip_prefix(&prefix(&cfg.name))?.strip_prefix('_')?;
    lookup(&format!("{}_{action}", prefix(&cfg.kind)))
}

fn exists(app: &SharedApp, tool: &str) -> bool {
    core::has_tool(tool) || block_for(app, tool).is_some()
}

/// The enabled block that lists `tool` in its manifest.
pub fn block_for<'a>(app: &'a SharedApp, tool: &str) -> Option<&'a Arc<dyn Block>> {
    app.blocks().values().find(|b| b.manifest().tools.iter().any(|t| t == tool))
}

/// Checks arguments against the tool's input schema. Unknown extra members are ignored.
pub fn validate(app: &SharedApp, tool: &str, args: &Value) -> Result<()> {
    prepare(app, tool, args.clone()).map(drop)
}

/// Validates arguments and returns them ready for the tool: unknown members dropped, `handle` and `conversation`
/// treated as one name, defaults filled in, whole numbers written as integers.
pub fn prepare(app: &SharedApp, tool: &str, args: Value) -> Result<Value> {
    let unknown = || Error::not_found(format!("Unknown tool: {tool}"));
    if !exists(app, tool) {
        return Err(unknown());
    }
    let entry = lookup(tool).or_else(|| renamed(block_for(app, tool)?.as_ref(), tool)).ok_or_else(unknown)?;
    check_args(tool, &entry["inputSchema"], args)
}

fn check_args(tool: &str, schema: &Value, args: Value) -> Result<Value> {
    let mut args = match args {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => return Err(Error::invalid("Check arguments.")),
    };
    let known = schema["properties"].as_object();
    let declares = |name: &str| known.is_some_and(|p| p.contains_key(name));
    if let (Some(a), Some(b)) = (given(&args, "conversation"), given(&args, "handle"))
        && a != b
        && (declares("conversation") || declares("handle"))
    {
        return Err(Error::invalid("conversation and handle differ. Pass the handle once."));
    }
    for (name, other) in [("conversation", "handle"), ("handle", "conversation")] {
        if declares(name)
            && given(&args, name).is_none()
            && let Some(v) = given(&args, other).cloned()
        {
            args.insert(name.into(), v);
        }
    }
    args.retain(|k, _| declares(k));

    let mut args = Value::Object(args);
    let mut found = Problems::default();
    check(schema, schema, &mut args, &mut vec![], &mut found);
    match found.message(tool, &args) {
        Some(text) => Err(Error::invalid(text)),
        None => Ok(args),
    }
}

fn given<'a>(args: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    args.get(name).filter(|v| !v.is_null())
}

#[derive(Default)]
struct Problems {
    missing: Vec<String>,
    bad: Vec<String>,
}

impl Problems {
    fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.bad.is_empty()
    }

    fn message(&self, tool: &str, args: &Value) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        if tool == "inbox" && self.missing.is_empty() && self.bad == ["limit"] && args["limit"].is_i64() {
            return Some("Use a limit from 1 to 50.".into());
        }
        let part = |verb: &str, names: &[String]| {
            (!names.is_empty())
                .then(|| format!("{verb} {}.", names.iter().take(20).cloned().collect::<Vec<_>>().join(", ")))
        };
        Some(
            [part("Provide", &self.missing), part("Check", &self.bad)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// Checks `value` against the subset of JSON Schema that `tools.json` uses, filling defaults and converting whole
/// floats on the way.
fn check(root: &Value, schema: &Value, value: &mut Value, path: &mut Vec<String>, out: &mut Problems) {
    if let Some(target) = schema["$ref"].as_str() {
        match target.strip_prefix('#').and_then(|p| root.pointer(p)) {
            Some(target) => check(root, target, value, path, out),
            None => out.bad.push(path.join(".")),
        }
        return;
    }
    if let Some(options) = schema["anyOf"].as_array() {
        return check_any(root, options, value, path, out);
    }
    if !has_type(schema["type"].as_str(), value) || !in_bounds(schema, value) {
        out.bad.push(path.join("."));
        return;
    }
    match value {
        Value::Number(_) if schema["type"] == "integer" => {
            if value.as_i64().is_none()
                && let Some(f) = value.as_f64()
                && f.abs() < 9.0e15
            {
                *value = json!(f as i64);
            }
        }
        Value::Array(items) => {
            if schema["items"].is_object() {
                for (i, item) in items.iter_mut().enumerate() {
                    path.push(i.to_string());
                    check(root, &schema["items"], item, path, out);
                    path.pop();
                }
            }
        }
        Value::Object(members) => check_object(root, schema, members, path, out),
        _ => {}
    }
}

fn check_object(
    root: &Value,
    schema: &Value,
    members: &mut Map<String, Value>,
    path: &mut Vec<String>,
    out: &mut Problems,
) {
    let empty = Map::new();
    let known = schema["properties"].as_object().unwrap_or(&empty);
    let extra = &schema["additionalProperties"];
    for name in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !members.contains_key(name) {
            path.push(name.into());
            out.missing.push(path.join("."));
            path.pop();
        }
    }
    for (name, member) in members.iter_mut() {
        let schema = match known.get(name) {
            Some(s) => s,
            None if extra.is_object() || *extra == false => extra,
            None => continue,
        };
        path.push(crate::util::clip(name, 80));
        if schema.is_object() {
            check(root, schema, member, path, out);
        } else {
            out.bad.push(path.join("."));
        }
        path.pop();
    }
    for (name, schema) in known {
        if !members.contains_key(name)
            && let Some(default) = schema.get("default").filter(|d| !d.is_null())
        {
            members.insert(name.clone(), default.clone());
        }
    }
}

fn check_any(root: &Value, options: &[Value], value: &mut Value, path: &mut Vec<String>, out: &mut Problems) {
    let mut nested = None;
    for option in options {
        let (mut candidate, mut found) = (value.clone(), Problems::default());
        check(root, option, &mut candidate, path, &mut found);
        if found.is_empty() {
            *value = candidate;
            return;
        }
        // Problems inside a member say more than "this value fits no alternative".
        let here = path.join(".");
        if found.bad.iter().all(|p| *p != here) {
            nested = Some(found);
        }
    }
    match nested {
        Some(found) => {
            out.missing.extend(found.missing);
            out.bad.extend(found.bad);
        }
        None => out.bad.push(path.join(".")),
    }
}

fn has_type(kind: Option<&str>, value: &Value) -> bool {
    match kind {
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("number") => value.is_number(),
        Some("integer") => value.is_i64() || value.as_f64().is_some_and(|f| f.fract() == 0.0 && f.abs() < 9.0e15),
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("null") => value.is_null(),
        _ => true,
    }
}

fn in_bounds(schema: &Value, value: &Value) -> bool {
    let limit = |key: &str| schema[key].as_f64();
    let size = value.as_array().map_or(0.0, |a| a.len() as f64);
    let number = value.as_f64();
    schema["enum"].as_array().is_none_or(|all| all.contains(value))
        && schema.get("const").is_none_or(|c| c == value)
        && number.is_none_or(|n| {
            limit("minimum").is_none_or(|min| n >= min)
                && limit("maximum").is_none_or(|max| n <= max)
                && limit("exclusiveMinimum").is_none_or(|min| n > min)
        })
        && (!value.is_array()
            || (limit("minItems").is_none_or(|min| size >= min) && limit("maxItems").is_none_or(|max| size <= max)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};

    fn fixture() -> Vec<Value> {
        serde_json::from_str(include_str!("../../tests/fixtures/tools-interface.json")).unwrap()
    }

    /// Removes prose, so that only what a client depends on is compared.
    fn bare(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, v)| *k != "description" || !v.is_string())
                    .map(|(k, v)| (k.clone(), bare(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(bare).collect()),
            _ => v.clone(),
        }
    }

    fn args(tool: &str, given: Value) -> Result<Value> {
        check_args(tool, &lookup(tool).expect(tool)["inputSchema"], given)
    }

    fn refusal(tool: &str, given: Value) -> String {
        args(tool, given).expect_err(tool).message
    }

    #[test]
    fn definitions_match_the_published_interface() {
        for want in fixture() {
            let name = name_of(&want);
            let have = lookup(name).unwrap_or_else(|| panic!("no definition of {name}"));
            assert_eq!(have["annotations"], want["annotations"], "{name}");
            let (mut have, mut want) = (bare(&have["inputSchema"]), bare(&want["inputSchema"]));
            // Links of blocks and agents added at run time pass here; `projects` refuses unknown ones.
            for s in [&mut have, &mut want] {
                if let Some(links) = s.pointer_mut("/$defs/Links") {
                    links["additionalProperties"] = Value::Null;
                }
                if let Some(Value::Array(r)) = s.get_mut("required") {
                    r.sort_by_key(|v| v.to_string());
                }
            }
            assert_eq!(have, want, "{name}");
        }
    }

    #[test]
    fn every_definition_is_complete() {
        assert_eq!(DEFINITIONS.entries.len(), 88);
        assert_eq!(DEFINITIONS.index.len(), 88);
        for e in &DEFINITIONS.entries {
            let name = name_of(e);
            assert!(e["title"].as_str().is_some_and(|t| !t.is_empty()), "{name}");
            assert!(e["description"].as_str().is_some_and(|t| t.len() > 20), "{name}");
            assert_eq!(e["annotations"].as_object().map(Map::len), Some(4), "{name}");
            for (p, s) in e["inputSchema"]["properties"].as_object().unwrap() {
                assert!(s["description"].is_string(), "{name}.{p}");
            }
            assert!(e["outputSchema"].is_object(), "{name}");
        }
    }

    #[test]
    fn every_tool_of_the_core_has_a_definition() {
        for tools in [
            core::messaging::TOOLS,
            core::inbox::TOOLS,
            core::memory::TOOLS,
            core::projects::TOOLS,
            core::targets::TOOLS,
            core::visibility::TOOLS,
            core::files::TOOLS,
            core::pairing::TOOLS,
            core::claims::TOOLS,
            core::delivery::TOOLS,
            core::connect::TOOLS,
            core::guide::TOOLS,
            core::status::TOOLS,
            core::access::TOOLS,
            crate::companion_server::TOOLS,
        ] {
            for tool in tools {
                assert!(lookup(tool).is_some(), "{tool}");
            }
        }
    }

    #[test]
    fn argument_errors_name_the_arguments() {
        assert_eq!(refusal("send", json!({"task": 5})), "Check task.");
        assert_eq!(refusal("send", json!({})), "Provide task.");
        assert_eq!(
            refusal("memory_write", json!({"scope": "general", "tags": "x"})),
            "Provide namespace, title, body. Check tags."
        );
        assert_eq!(refusal("inbox", json!({"limit": 0})), "Use a limit from 1 to 50.");
        assert_eq!(refusal("inbox", json!({"limit": 51})), "Use a limit from 1 to 50.");
        assert_eq!(refusal("inbox", json!({"limit": "9"})), "Check limit.");
        assert_eq!(refusal("send", json!({"task": "x", "files": [{"id": 1}]})), "Check files.0.id.");
        assert_eq!(refusal("memory_sync", json!({"source": "other", "items": [{}]})), "Provide items.0.source_key.");
        assert_eq!(refusal("companion_grant", json!({"companion": "c", "capabilities": []})), "Check capabilities.");
        assert_eq!(refusal("visibility_set", json!({"resource": "a", "visibility": 1})), "Check visibility.");
        assert_eq!(refusal("memory_move", json!({"id": "a"})), "Provide to_scope.");
        assert_eq!(refusal("targets", json!([1])), "Check arguments.");
    }

    #[test]
    fn numbers_and_booleans_are_not_mixed_up() {
        assert_eq!(refusal("inbox", json!({"peek": 1})), "Check peek.");
        assert_eq!(refusal("send", json!({"task": "x", "wait_s": true})), "Check wait_s.");
        assert_eq!(refusal("wait", json!({"timeout_s": -1})), "Check timeout_s.");
        assert_eq!(refusal("inbox", json!({"since_cursor": 1.5})), "Check since_cursor.");
        assert_eq!(args("inbox", json!({"since_cursor": 7.0})).unwrap()["since_cursor"], json!(7));
        assert_eq!(
            refusal("companion_invoke", json!({"companion": "c", "capability": "a", "action": "b", "timeout_s": 0})),
            "Check timeout_s."
        );
    }

    #[test]
    fn defaults_are_filled_and_unknown_arguments_dropped() {
        let got = args("inbox", json!({"bogus": 1, "project": null})).unwrap();
        assert_eq!(got, json!({"project": null, "limit": 50, "peek": false}));
        assert_eq!(args("targets", Value::Null).unwrap(), json!({"refresh": false}));
        let item =
            &args("memory_sync", json!({"source": "other", "items": [{"source_key": "a"}]})).unwrap()["items"][0];
        assert_eq!(*item, json!({"source_key": "a", "title": "", "body": "", "deleted": false}));
        // The event body must arrive as the exact string.
        let body = "{\"a\": 1}";
        assert_eq!(args("event_verify", json!({"webhook_id": "w", "body": body})).unwrap()["body"], body);
    }

    #[test]
    fn handle_and_conversation_are_one_name() {
        assert_eq!(args("reply", json!({"handle": "h_1", "text": "x"})).unwrap()["conversation"], "h_1");
        assert_eq!(args("github_reply", json!({"conversation": "h_1", "text": "x"})).unwrap()["handle"], "h_1");
        assert!(args("status", json!({"handle": "h_1", "conversation": "h_1"})).is_ok());
        assert!(
            refusal("status", json!({"handle": "h_1", "conversation": "h_2"}))
                .starts_with("conversation and handle differ")
        );
        assert_eq!(refusal("status", json!({})), "Provide conversation.");
    }

    #[test]
    fn only_tools_that_exist_here_are_accepted() {
        let app = App::for_tests(test_config(json!({})));
        for tool in ["nope", "slack_post", "matrix_post"] {
            assert_eq!(validate(&app, tool, &json!({})).unwrap_err().message, format!("Unknown tool: {tool}"));
        }
    }

    #[test]
    fn a_short_list_and_the_way_to_the_rest() {
        assert!(EVERYDAY.iter().all(|name| lookup(name).is_some()));
        let app = App::for_tests(test_config(json!({"blocks": {"family": {"use": "telegram"}}})));
        let mut who = Caller::system("test");
        let names = |rows: &[Value]| rows.iter().map(|e| name_of(e).to_string()).collect::<Vec<_>>();
        let short = names(&shown(&app, &who));
        assert!(short.len() <= 25 && short.iter().any(|n| n == "family_post"), "{short:?}");
        let rest = names(more(&app, &who, None).unwrap()["tools"].as_array().unwrap());
        assert!(rest.iter().any(|n| n == "memory_move") && !rest.iter().any(|n| short.contains(n)));
        assert_eq!(short.len() + rest.len(), list(&app, &who).len());
        let one = more(&app, &who, Some("status")).unwrap();
        assert!(one["inputSchema"]["properties"]["conversation"].is_object());
        assert!(more(&app, &who, Some("nope")).is_err());

        who.limits.tools = Some(vec!["inbox".into(), "memory_move".into()]);
        who.owner = false;
        assert_eq!(names(&shown(&app, &who)), ["memory_move", "inbox"]);
    }

    #[test]
    fn more_tools_stands_for_the_tool_it_names() {
        let meant = |args: Value| meant(MORE.into(), args);
        let call = ("status".to_string(), json!({"conversation": "h_1"}));
        assert_eq!(meant(json!({"tool": "status", "arguments": {"conversation": "h_1"}})), call);
        assert_eq!(meant(json!({"tool": "status", "arguments": "{\"conversation\": \"h_1\"}"})), call);
        for asks in [json!({}), json!({"tool": "status"}), json!({"tool": MORE, "arguments": {}})] {
            assert_eq!(meant(asks.clone()), (MORE.to_string(), asks));
        }
    }

    #[test]
    fn list_holds_exactly_what_the_policy_allows() {
        let app = App::for_tests(test_config(json!({})));
        let who = Caller::system("test");
        let listed: Vec<String> = list(&app, &who).iter().map(|e| name_of(e).to_string()).collect();
        for e in &DEFINITIONS.entries {
            let name = name_of(e);
            let want = exists(&app, name) && access::may_list(&app, &who, name);
            assert_eq!(listed.iter().any(|n| n == name), want, "{name}");
        }
    }
}
