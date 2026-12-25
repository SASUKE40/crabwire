//! `message_trace`: what happened to one conversation, without its content.

use super::super::{access, audit, conversations, inbox::items, routes, wakes};
use super::stuck;
use crate::{Error, Result, app::SharedApp, types::*};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const EVENTS: usize = 100;

/// Reasons that are fixed words of this program. Anything else could carry content.
const SAFE: [&str; 17] = [
    "connect_failed",
    "rate_limited",
    "provider_error",
    "request_unconfirmed",
    "http_refused",
    "credentials_rejected",
    "credentials_unavailable",
    "forbidden",
    "invalid_request",
    "not_found",
    "conflict",
    "paused",
    "upstream_error",
    "unauthorized",
    "owner_required",
    "loop guard",
    "out of scope",
];

fn safe(reason: &str) -> &str {
    let known = SAFE.contains(&reason) || stuck::REASONS.contains(&reason);
    if known { reason } else { "refused; see the audit log" }
}

#[derive(Deserialize)]
pub(super) struct TraceArgs {
    conversation: String,
}

pub(super) fn trace(app: &SharedApp, who: &Caller, a: TraceArgs) -> Result<Value> {
    access::require_owner(who)?;
    let handle = a.conversation.trim();
    if !conversations::valid_handle(handle) {
        return Err(Error::invalid("message_trace needs an h_ handle."));
    }
    let filter = audit::Filter {
        conversation: Some(handle.into()),
        oldest_first: true,
        limit: EVENTS as u32 + 1,
        ..Default::default()
    };
    let mut rows = audit::list(app, &filter)?;
    let record = conversations::get(app, handle)?;
    if conversations::is_archived(app, handle)? || (record.is_none() && rows.is_empty()) {
        return Err(Error::not_found("No conversation has this handle."));
    }
    let more = rows.len() > EVENTS;
    rows.truncate(EVENTS);
    // Reading or writing memory for a conversation is not a part of its delivery.
    rows.retain(|r| r["destination"] != "memory");

    let mut delivery = Map::new();
    let mut refusals = vec![];
    let mut events = vec![];
    for row in &rows {
        let block = row["destination"].as_str().unwrap_or_default();
        events.push(json!({"at": row["at"], "block": block, "action": row["action"], "outcome": row["outcome"]}));
        if row["outcome"] == "refused" {
            let reason = safe(row["detail"].as_str().unwrap_or_default());
            refusals.push(json!({"at": row["at"], "block": block, "action": row["action"], "reason": reason}));
        } else if !block.is_empty() && !matches!(row["action"].as_str(), Some("owner_delivery" | "cancel")) {
            delivery.insert(block.into(), row["outcome"].clone());
        }
    }
    let route = record.as_ref().map(|c| route(app, c)).transpose()?;
    let mut out = json!({
        "conversation": handle, "route": route, "delivery": delivery, "refusals": refusals, "events": events,
        "more_events": more,
    });
    if !record.is_some_and(|c| c.is_mailbox()) {
        return Ok(out);
    }
    if let Some(wake) = wakes::record_for(app, handle)? {
        let mut shown = Map::new();
        for k in ["status", "at", "target"] {
            if let Some(v) = wake.get(k) {
                shown.insert(k.into(), v.clone());
            }
        }
        if let Some(reason) = wake["reason"].as_str() {
            shown.insert("reason".into(), safe(reason).into());
        }
        out["routine_wake"] = shown.into();
    }
    if let Some(s) = stuck::stuck_handles(app)?.into_iter().find(|s| s["handle"] == handle) {
        out["stuck"] = s;
    }
    let mut receipts = items::receipts(app, handle)?;
    receipts.retain(|r| matches!(r["transport"].as_str(), Some("sse" | "poll" | "mcp_events")));
    if !receipts.is_empty() {
        out["push_receipts"] = receipts.into();
    }
    Ok(out)
}

fn route(app: &SharedApp, c: &conversations::Conversation) -> Result<Value> {
    if c.data["route"].is_object() {
        return Ok(c.data["route"].clone());
    }
    let block = if c.is_mailbox() { "agent" } else { &c.destination };
    let mut out = json!({"block": block, "to": c.target, "level": "explicit"});
    if !c.is_mailbox() {
        let now = routes::resolve(app, Some(&c.owner), c.project.as_deref(), Some(block))?;
        if let Some(row) = now.route {
            out["level"] = row["level"].clone();
            out["current_match"] = json!({"id": row["id"], "checked": now.checked});
        }
    }
    Ok(out)
}
