//! What the client commands print.

use serde_json::Value;
use std::fmt::Write;

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => line(s),
        other => other.to_string(),
    }
}

/// One line without control characters, so an answer cannot steer the terminal.
fn line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn entries(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}

/// `a, b`; an object such as `{"auth": "key"}` becomes `auth=key`.
pub fn list(v: &Value) -> String {
    let one = |v: &Value| match v.as_object() {
        Some(o) => o.iter().map(|(k, v)| format!("{}={}", line(k), text(v))).collect::<Vec<_>>().join(" "),
        None => text(v),
    };
    rows(v).iter().map(one).collect::<Vec<_>>().join(", ")
}

pub fn status(v: &Value) -> String {
    let mut out = format!("Status: {}\n", text(&v["status"]));
    if let Some(step) = address_step(&v["address_change"]) {
        out += &format!("{step}\n");
    }
    let problems: Vec<String> = rows(&v["problems"]).iter().map(text).collect();
    // Servers that already say so among the problems need no second line.
    if v["mcp_enabled"] == false && !problems.iter().any(|p| p.contains("MCP")) {
        out += "MCP is off, so agents cannot connect. Turn the MCP block on in the configuration.\n";
    }
    problems.iter().for_each(|p| out += &format!("{p}\n"));
    out += "Blocks:\n";
    for (name, block) in entries(&v["block_setup"]) {
        let state = if block["enabled"] == true { "on" } else { "off" };
        let missing = list(&block["missing_env"]);
        let missing = if missing.is_empty() { missing } else { format!(" (missing env: {missing})") };
        out += &format!("  - {}: {state}{missing}\n", line(name));
    }
    out += "Next steps:\n";
    match rows(&v["next_steps"]) {
        [] => out += "  None.\n",
        steps => steps.iter().for_each(|s| out += &format!("  - {}\n", text(s))),
    }
    out
}

/// Who still has to learn the new address. `None` when nobody does.
fn address_step(change: &Value) -> Option<String> {
    let who = [
        ("oauth_clients", "sign in again from"),
        ("webhooks", "change the URL at the senders of the webhooks"),
        ("routines", "change the connector of the routines"),
        ("companions", "connect these computers again:"),
    ];
    let steps: Vec<String> = who
        .iter()
        .map(|(key, what)| (what, list(&change[key])))
        .filter(|(_, names)| !names.is_empty())
        .map(|(what, names)| format!("{what} {names}"))
        .collect();
    let (from, to) = (text(&change["previous_url"]), text(&change["current_url"]));
    (!steps.is_empty()).then(|| format!("The address changed from {from} to {to}: {}.", steps.join("; ")))
}

pub fn connect(v: &Value) -> String {
    let state = text(&v["state"]);
    let mut out = text(&v["what"]);
    out += &if state.is_empty() { "\n".to_string() } else { format!(": {state}\n") };
    let done = rows(&v["done"]);
    if !done.is_empty() {
        out += if v["complete"] == true { "Done:\n" } else { "Progress:\n" };
        done.iter().for_each(|d| out += &format!("  - {}\n", text(d)));
    }
    let next = rows(&v["next"]);
    if !next.is_empty() {
        out += "Next steps:\n";
        next.iter().for_each(|s| step(&mut out, s));
    }
    out
}

fn step(out: &mut String, step: &Value) {
    let by = if step["by"] == "person" { "person" } else { "you" };
    let optional = if step["optional"] == true { " (optional)" } else { "" };
    let _ = writeln!(out, "  - {by}: {}{optional}", text(&step["do"]));
    if step["call"].is_object() {
        let _ = writeln!(out, "    Call: {}", step["call"]);
    }
    if !rows(&step["choices"]).is_empty() {
        let _ = writeln!(out, "    Choices: {}", list(&step["choices"]));
    }
    if step["link"].is_string() {
        let _ = writeln!(out, "    {}", text(&step["link"]));
    }
    for part in step["snippet"].as_str().unwrap_or_default().lines() {
        let part: String = part.chars().filter(|c| !c.is_control() || *c == '\t').collect();
        let _ = writeln!(out, "    {part}");
    }
}

pub fn trace(v: &Value) -> String {
    let mut out = format!("Conversation: {}\n", text(&v["conversation"]));
    let route = &v["route"];
    if route.is_object() {
        let _ = write!(out, "Route: {} ({}", text(&route["to"]), text(&route["level"]));
        // Conversations from before routes were stored show the route that matches now.
        let id = if route["id"].is_null() { &route["current_match"]["id"] } else { &route["id"] };
        out += &if id.is_null() { ")\n".to_string() } else { format!(", route {})\n", text(id)) };
    } else {
        out += "Route: not known\n";
    }
    out += "Delivery:\n";
    entries(&v["delivery"]).for_each(|(block, how)| out += &format!("  - {}: {}\n", line(block), text(how)));
    if entries(&v["delivery"]).next().is_none() {
        out += "  None.\n";
    }
    let wake = &v["routine_wake"];
    if wake.is_object() {
        let _ =
            write!(out, "Routine wake: {} at {}, {}", text(&wake["status"]), text(&wake["at"]), text(&wake["target"]));
        out += &if wake["reason"].is_null() { "\n".to_string() } else { format!(" ({})\n", text(&wake["reason"])) };
    }
    let mut section = |title: &str, items: Vec<String>| {
        if !items.is_empty() {
            let _ = writeln!(out, "{title}:");
            items.iter().for_each(|i| out += &format!("  - {i}\n"));
        }
    };
    let receipt = |r: &Value| format!("{} at {}", text(&r["transport"]), text(&r["at"]));
    section("Push receipts", rows(&v["push_receipts"]).iter().map(receipt).collect());
    if v["stuck"].is_object() {
        section("Stuck", vec![stuck(&v["stuck"])]);
    }
    let refusal =
        |r: &Value| format!("{} {} {}: {}", text(&r["at"]), text(&r["block"]), text(&r["action"]), text(&r["reason"]));
    section("Refusals", rows(&v["refusals"]).iter().map(refusal).collect());
    let event =
        |e: &Value| format!("{} {} {}: {}", text(&e["at"]), text(&e["block"]), text(&e["action"]), text(&e["outcome"]));
    section("Events", rows(&v["events"]).iter().map(event).collect());
    if v["more_events"] == true {
        out += "  There are more events. See crabwire log.\n";
    }
    out
}

/// `<handle> <agent> [project] <age>s (reason)`
pub fn stuck(v: &Value) -> String {
    let words = [text(&v["handle"]), text(&v["agent"]), text(&v["project"])];
    let words: Vec<String> = words.into_iter().filter(|w| !w.is_empty()).collect();
    format!("{} {}s ({})", words.join(" "), text(&v["age"]), text(&v["reason"]).replace('_', " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_layout() {
        let v = json!({
            "status": "ok", "problems": [], "next_steps": [], "mcp_enabled": true,
            "block_setup": {
                "slack": {"enabled": true, "missing_env": []},
                "github": {"enabled": false, "missing_env": ["GITHUB_WEBHOOK_SECRET"]},
            },
        });
        assert_eq!(
            status(&v),
            "Status: ok\nBlocks:\n  - slack: on\n  - github: off (missing env: GITHUB_WEBHOOK_SECRET)\nNext steps:\n  \
             None.\n"
        );
        let v = json!({
            "status": "degraded", "problems": ["First\nproblem.", "Second."], "next_steps": ["Do this."],
            "mcp_enabled": false, "block_setup": {},
            "address_change": {
                "previous_url": "https://a.example", "current_url": "https://b.example", "oauth_clients": ["claude"],
                "webhooks": [], "routines": ["daily"], "companions": [],
            },
        });
        let out = status(&v);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "Status: degraded");
        assert_eq!(
            lines[1],
            "The address changed from https://a.example to https://b.example: sign in again from claude; change the \
             connector of the routines daily."
        );
        assert!(lines[2].starts_with("MCP is off"));
        assert_eq!(lines[3..], ["First problem.", "Second.", "Blocks:", "Next steps:", "  - Do this."]);
    }

    #[test]
    fn connect_layout() {
        let v = json!({
            "what": "slack", "complete": false, "done": ["The block is on."],
            "next": [
                {"by": "person", "do": "Open this link.", "link": "https://hub.example/claim/x"},
                {"by": "you", "do": "Choose.", "call": {"tool": "connect", "arguments": {"what": "slack"}},
                 "choices": [{"auth": "key"}, "b"], "snippet": "one\n  two\u{1b}[2J", "optional": true},
            ],
        });
        assert_eq!(
            connect(&v),
            "slack\nProgress:\n  - The block is on.\nNext steps:\n  - person: Open this link.\n    \
             https://hub.example/claim/x\n  - you: Choose. (optional)\n    \
             Call: {\"tool\":\"connect\",\"arguments\":{\"what\":\"slack\"}}\n    Choices: auth=key, b\n    one\n      \
             two[2J\n"
        );
        let done =
            json!({"what": "codex", "state": "connected", "complete": true, "done": ["Key exists."], "next": []});
        assert_eq!(connect(&done), "codex: connected\nDone:\n  - Key exists.\n");
    }

    #[test]
    fn trace_shows_every_part() {
        let v = json!({
            "conversation": "h_1", "route": {"block": "agent", "to": "agent:codex", "level": "project", "id": 7},
            "delivery": {"mailbox": "ok"},
            "refusals": [{"at": "T1", "block": "mailbox", "action": "send", "reason": "out of scope"}],
            "events": [{"at": "T0", "block": "mailbox", "action": "send", "outcome": "ok"}], "more_events": true,
            "routine_wake": {"status": "failed", "at": "T2", "target": "r:routine:x", "reason": "rate_limited"},
            "push_receipts": [{"transport": "sse", "at": "T3"}],
            "stuck": {"handle": "h_1", "agent": "codex", "project": "web", "age": 950, "reason": "no_pickup"},
        });
        assert_eq!(
            trace(&v),
            "Conversation: h_1\nRoute: agent:codex (project, route 7)\nDelivery:\n  - mailbox: ok\nRoutine wake: failed \
             at T2, r:routine:x (rate_limited)\nPush receipts:\n  - sse at T3\nStuck:\n  - h_1 codex web 950s (no \
             pickup)\nRefusals:\n  - T1 mailbox send: out of scope\nEvents:\n  - T0 mailbox send: ok\n  There are more \
             events. See crabwire log.\n"
        );
        assert!(
            trace(&json!({"conversation": "h_1", "route": null})).contains("Route: not known\nDelivery:\n  None.\n")
        );
    }
}
