//! Private polling link for hosts that can run a small hook script but hold neither a stream nor a secret header.

use super::http;
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, inbox, messaging},
    types::{self, Caller, Provenance, ToolOutput},
    util,
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

pub const TOOLS: &[&str] = &["muse_hook_setup", "muse_hook_test", "muse_hook_status", "muse_hook_revoke"];

struct Hook {
    agent: String,
    interval: i64,
    created_at: f64,
    last_check: Option<f64>,
}

fn find(app: &SharedApp, column: &str, value: &str) -> Result<Option<Hook>> {
    let sql = format!("SELECT agent, interval, created_at, last_check FROM muse_hooks WHERE {column}=?1");
    app.store.with(|c| {
        Ok(c.query_row(&sql, [value], |r| {
            Ok(Hook { agent: r.get(0)?, interval: r.get(1)?, created_at: r.get(2)?, last_check: r.get(3)? })
        })
        .optional()?)
    })
}

/// Agents that have a hook, with the time it was made.
pub fn hooks(app: &SharedApp) -> Result<Vec<(String, f64)>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT agent, created_at FROM muse_hooks ORDER BY agent")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// `(pending, cursor)`: unread messages and the newest item.
fn state(app: &SharedApp, agent: &str) -> Result<(u64, i64)> {
    Ok((inbox::unread(app, agent)?, inbox::latest(app, agent)?))
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    Ok(match tool {
        "muse_hook_setup" => setup(app, who, args)?,
        "muse_hook_test" => test(app, who)?,
        "muse_hook_status" => status(app, who)?,
        "muse_hook_revoke" => {
            app.store.with(|c| Ok(c.execute("DELETE FROM muse_hooks WHERE agent=?1", [&who.agent])?))?;
            audit::record(app, audit::Entry::by(who, "mailbox", tool).target(&who.agent));
            json!({"revoked": true})
        }
        _ => return Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
    .into())
}

fn setup(app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
    #[derive(Deserialize)]
    struct Args {
        #[serde(default = "default_interval")]
        poll_interval_secs: i64,
    }
    fn default_interval() -> i64 {
        5
    }
    let interval = types::args::<Args>(args)?.poll_interval_secs;
    if !(5..=30).contains(&interval) {
        return Err(Error::invalid("Use a poll_interval_secs from 5 to 30."));
    }
    let base =
        app.cfg.public_url().ok_or_else(|| Error::invalid("Set public_url first; the hook needs an address."))?;
    let token = format!("cwh_{}", util::token(32));
    app.store.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO muse_hooks (agent, token_hash, interval, created_at) VALUES (?1,?2,?3,?4)",
            params![who.agent, util::sha256_hex(&token), interval, util::now()],
        )?;
        Ok(())
    })?;
    audit::record(app, audit::Entry::by(who, "mailbox", "muse_hook_setup").target(&who.agent));
    Ok(json!({
        "hook": {
            "id": "crabwire-wake", "script_path": SCRIPT_PATH, "poll_interval_secs": interval, "script_timeout_secs": 15,
            "delivery": "main",
            "prompt": "New crabwire mail is waiting. Call the crabwire inbox tool, handle each message and answer with reply.",
        },
        "script": SCRIPT.replace("{url}", &format!("{base}/hooks/muse/{token}/state")),
        "next": [
            format!("Save the script as {SCRIPT_PATH} with permissions only you can read, and make it executable."),
            "Create the hook from the hook member: run the script at that interval and send the prompt to the main chat \
             when it prints a line.",
            "Call muse_hook_test, then muse_hook_status to see that the hook checked in.",
        ],
        "note": "The link in the script is private and is shown only once. Setting up again replaces it; \
                 muse_hook_revoke turns it off.",
    }))
}

const SCRIPT_PATH: &str = "~/.config/crabwire/crabwire-wake.sh";
const SCRIPT: &str = r#"#!/bin/sh
# Prints one line when crabwire has mail that was not announced before.
umask 077
seen="${XDG_STATE_HOME:-$HOME/.local/state}/crabwire-wake"
mkdir -p "$(dirname "$seen")" || exit 1
answer=$(curl -fsS --max-time 10 '{url}') || exit 1
pending=$(printf '%s' "$answer" | sed -n 's/.*"pending": *\([0-9]*\).*/\1/p')
cursor=$(printf '%s' "$answer" | sed -n 's/.*"cursor": *\([0-9]*\).*/\1/p')
[ "${pending:-0}" -gt 0 ] || exit 0
[ "$cursor" = "$(cat "$seen" 2>/dev/null)" ] && exit 0
printf '%s' "$cursor" > "$seen"
echo "crabwire: $pending unread"
"#;

fn test(app: &SharedApp, who: &Caller) -> Result<Value> {
    if find(app, "agent", &who.agent)?.is_none() {
        return Err(Error::invalid("Call muse_hook_setup first."));
    }
    let sent = messaging::deliver(
        app,
        messaging::Mail {
            to: who.agent.clone(),
            subject: Some("crabwire hook test".into()),
            title: Some("crabwire hook test".into()),
            text: "This is a test of your crabwire hook. If it woke you, the hook works; no answer is needed.".into(),
            project: None,
            kind: "message".into(),
            provenance: Provenance::of(who),
            sender: who.agent.clone(),
            origin: Value::Null,
            handle: None,
            files: vec![],
            extra: Default::default(),
        },
    )?;
    Ok(json!({"sent": true, "conversation": sent["conversation"]}))
}

fn status(app: &SharedApp, who: &Caller) -> Result<Value> {
    let Some(hook) = find(app, "agent", &who.agent)? else { return Ok(json!({"configured": false})) };
    let (pending, cursor) = state(app, &who.agent)?;
    let now = util::now();
    let age = hook.last_check.map(|t| (now - t).max(0.0) as i64);
    let mut out = json!({
        "configured": true, "created_at": util::iso(hook.created_at), "last_check": hook.last_check.map(util::iso),
        "last_check_age_s": age, "pending": pending, "cursor": cursor,
    });
    // Missing a few polls is normal; a minute without any is not.
    let silent = now - hook.last_check.unwrap_or(hook.created_at) > (hook.interval * 3 + 60) as f64;
    if silent {
        out["problem"] = match hook.last_check {
            None => "The hook never checked in. Check that the script is saved and the hook is on.",
            Some(_) => "The hook stopped checking in. Check that it is still on.",
        }
        .into();
    }
    Ok(out)
}

/// `GET /hooks/muse/{token}/state`
pub async fn poll(State(app): State<SharedApp>, Path(token): Path<String>, req: Request) -> Response {
    let ip = http::client_ip(&req);
    let mut answer = answer(&app, &token, &ip, req.headers().get(header::IF_NONE_MATCH)).unwrap_or_else(|e| {
        let code = if e.status == 500 { "internal_server_error" } else { "not_found" };
        http::json(e.status, &json!({"error": code}))
    });
    let headers = answer.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    answer
}

fn answer(app: &SharedApp, token: &str, ip: &str, known: Option<&HeaderValue>) -> Result<Response> {
    let slow = |wait| http::retry_after(http::json(429, &json!({"error": "slow_down"})), wait);
    let well_formed = token
        .strip_prefix("cwh_")
        .is_some_and(|t| t.len() == 43 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
    let hook = if well_formed { find(app, "token_hash", &util::sha256_hex(token))? } else { None };
    let Some(hook) = hook else {
        if let Some(wait) = app.companion.hook_failures.blocked(ip) {
            return Ok(slow(wait));
        }
        app.companion.hook_failures.hit(ip);
        return Err(Error::not_found("not_found"));
    };
    if let Some(wait) = app.companion.hook_polls.blocked(&hook.agent) {
        return Ok(slow(wait));
    }
    app.companion.hook_polls.hit(&hook.agent);
    app.store.with(|c| {
        Ok(c.execute("UPDATE muse_hooks SET last_check=?2 WHERE agent=?1", params![hook.agent, util::now()])?)
    })?;
    let (pending, cursor) = state(app, &hook.agent)?;
    let etag = format!("\"{cursor}.{pending}\"");
    let same = known
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').map(|t| t.trim().trim_start_matches("W/")).any(|t| t == etag || t == "*"));
    let mut out = match same {
        true => StatusCode::NOT_MODIFIED.into_response(),
        false => http::json(200, &json!({"pending": pending, "cursor": cursor})),
    };
    if let Ok(value) = HeaderValue::from_str(&etag) {
        out.headers_mut().insert(header::ETAG, value);
    }
    Ok(out)
}
