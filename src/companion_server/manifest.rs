//! What a device declares about itself in `pair` and `hello`.

use crate::{Error, Result};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

pub const MAX_DEPTH: usize = 64;

/// A checked declaration. Capabilities are normalised: `{id, version, title, actions: [{name, description?, schema?}]}`.
#[derive(Debug)]
pub struct Declaration {
    pub name: String,
    pub platform: String,
    pub version: String,
    pub capabilities: Vec<Value>,
}

/// Capability ids and action names.
pub fn slug(s: &str) -> bool {
    s.len() <= 32
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// No control, format, private-use or line-separator characters, and no space but the plain one.
pub fn printable(s: &str) -> bool {
    s.chars().all(|c| c == ' ' || !(c.is_control() || c.is_whitespace() || invisible(c)))
}

fn invisible(c: char) -> bool {
    matches!(c as u32,
        0xAD | 0x61C | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xE000..=0xF8FF | 0xFEFF
        | 0xFFF0..=0xFFFB | 0xFFFE..=0xFFFF | 0xE0000..=0x10FFFF)
}

/// True when containers are nested at most `max` deep.
pub fn within_depth(v: &Value, max: usize) -> bool {
    match v {
        Value::Array(a) => max > 0 && a.iter().all(|v| within_depth(v, max - 1)),
        Value::Object(m) => max > 0 && m.values().all(|v| within_depth(v, max - 1)),
        _ => true,
    }
}

pub fn parse(body: &Value) -> Result<Declaration> {
    let name = text(body, "name", 120)?.trim().to_string();
    if name.is_empty() {
        return Err(bad("name", "must not be empty"));
    }
    let list = array(body, "capabilities")?;
    let mut seen = HashSet::new();
    let capabilities = list.iter().map(|c| capability(c, &mut seen)).collect::<Result<_>>()?;
    let version = match body.get("version") {
        None => String::new(),
        Some(_) => text(body, "version", 32)?.to_string(),
    };
    Ok(Declaration { name, platform: text(body, "platform", 64)?.to_string(), version, capabilities })
}

fn capability(v: &Value, seen: &mut HashSet<String>) -> Result<Value> {
    let id = unique(v.get("id"), seen, "capability id")?;
    let (version, title) = (filled(v, "version", 32)?, filled(v, "title", 80)?);
    let mut names = HashSet::new();
    let actions = array(v, "actions")?.iter().map(|a| action(a, &mut names)).collect::<Result<Vec<_>>>()?;
    Ok(json!({"id": id, "version": version, "title": title, "actions": actions}))
}

fn action(v: &Value, seen: &mut HashSet<String>) -> Result<Value> {
    if v.is_string() {
        return Ok(json!({"name": unique(Some(v), seen, "action name")?}));
    }
    let mut out = Map::new();
    out.insert("name".into(), unique(v.get("name"), seen, "action name")?.into());
    if let Some(d) = v.get("description") {
        let text = d.as_str().filter(|d| d.chars().count() <= 240);
        out.insert("description".into(), text.ok_or_else(|| bad("description", "takes up to 240 characters"))?.into());
    }
    if let Some(s) = v.get("schema") {
        if !s.is_object() || !within_depth(s, MAX_DEPTH) {
            return Err(bad("schema", "must be a JSON object that is not nested too deeply"));
        }
        out.insert("schema".into(), s.clone());
    }
    Ok(out.into())
}

fn unique(v: Option<&Value>, seen: &mut HashSet<String>, what: &str) -> Result<String> {
    let id = v.and_then(Value::as_str).filter(|s| slug(s)).ok_or_else(|| bad(what, "is missing or malformed"))?;
    if !seen.insert(id.to_string()) {
        return Err(bad(what, "is used twice"));
    }
    Ok(id.to_string())
}

fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v.get(key).and_then(Value::as_array).filter(|a| a.len() <= 32).ok_or_else(|| bad(key, "must list at most 32 items"))
}

fn text<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| printable(s) && s.chars().count() <= max)
        .ok_or_else(|| bad(key, &format!("must be printable text of at most {max} characters")))
}

fn filled<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    Some(text(v, key, max)?).filter(|s| !s.trim().is_empty()).ok_or_else(|| bad(key, "must not be empty"))
}

fn bad(what: &str, why: &str) -> Error {
    Error::invalid(format!("Companion declaration: {what} {why}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declare(caps: Value) -> Value {
        json!({"name": " Laptop ", "platform": "linux", "capabilities": caps})
    }

    #[test]
    fn normalises_actions_and_drops_unknown_fields() {
        let d = parse(&declare(json!([{"id": "notify", "version": "1", "title": "Notifications", "extra": 1,
            "actions": ["ping", {"name": "show", "description": "", "schema": {"type": "object"}, "x": 2}]}])))
        .unwrap();
        assert_eq!((d.name.as_str(), d.version.as_str()), ("Laptop", ""));
        assert_eq!(
            d.capabilities[0],
            json!({"id": "notify", "version": "1", "title": "Notifications",
                "actions": [{"name": "ping"}, {"name": "show", "description": "", "schema": {"type": "object"}}]})
        );
    }

    #[test]
    fn refuses_bad_declarations() {
        let cap = |id: &str, actions: Value| json!({"id": id, "version": "1", "title": "T", "actions": actions});
        let mut deep = json!({});
        for _ in 0..MAX_DEPTH {
            deep = json!({"a": deep});
        }
        for caps in [
            json!(null),
            json!([cap("Notify", json!([]))]),
            json!([cap("a", json!([])), cap("a", json!([]))]),
            json!([cap("a", json!(["x", "x"]))]),
            json!([cap("a", json!([{"name": "x", "schema": []}]))]),
            json!([cap("a", json!([{"name": "x", "schema": deep}]))]),
            json!([cap("a", json!([{"name": "x", "description": "d".repeat(241)}]))]),
            json!([{"id": "a", "version": "", "title": "T", "actions": []}]),
            json!((0..33).map(|i| cap(&format!("c{i}"), json!([]))).collect::<Vec<_>>()),
        ] {
            assert_eq!(parse(&declare(caps.clone())).unwrap_err().status, 400, "{caps}");
        }
        for (key, value) in [("name", json!("  ")), ("name", json!("a\u{202e}b")), ("platform", json!("p".repeat(65)))]
        {
            let mut body = declare(json!([]));
            body[key] = value;
            assert!(parse(&body).is_err(), "{key}");
        }
    }
}
