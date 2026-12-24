//! What a device sends on its own: events (`emit`), health problems and update reports.

use super::{Emitted, device_caller, devices, devices::Row, manifest::printable, prompts, sessions, webhook};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{audit, memory, notices, projects},
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MAX_PAYLOAD: usize = 16 << 10;
const MAX_MEMORY: usize = 128 << 10;
const MEMORY_SOURCE: &str = "claude-code-auto-memory";
const RELEASE_TTL: Duration = Duration::from_secs(300);

/// Handles `POST /companion/emit`.
pub async fn emit(app: &SharedApp, device: &Row, body: &Value) -> Result<(u16, Value)> {
    let (Some(capability), Some(kind)) = (body["capability"].as_str(), body["kind"].as_str()) else {
        return Err(Error::invalid("Send capability, kind and payload."));
    };
    if !device.has(capability) {
        return Err(Error::forbidden("Companion capability unavailable."));
    }
    let event = kind.strip_prefix(capability).and_then(|k| k.strip_prefix('.')).unwrap_or(kind);
    let session_event = sessions::is_session_capability(capability) && kind != event;
    let listener = app.companion.listener(capability);
    let known = match (capability, kind) {
        ("hooks", "memory.sync") | ("webhook", "webhook.routes") => true,
        _ => session_event && matches!(event, "session" | "reply") || listener.is_some(),
    };
    if !known {
        return Err(unknown_event());
    }
    let payload = body.get("payload").filter(|p| p.is_object());
    let payload = payload.ok_or_else(|| Error::invalid("The payload must be a JSON object."))?;
    let limit = if kind == "memory.sync" { MAX_MEMORY } else { MAX_PAYLOAD };
    if payload.to_string().len() > limit {
        return Err(Error::new(413, "request_too_large", format!("Event payloads are limited to {limit} bytes.")));
    }
    match (event, listener) {
        ("memory.sync", _) if capability == "hooks" => sync_memory(app, device, payload).map(ok),
        ("routes", _) if capability == "webhook" => webhook::register(app, device, payload),
        ("session", _) if session_event => {
            sessions::report(app, device, capability, payload).map(|()| ok(json!({"ok": true})))
        }
        ("reply", _) if session_event => {
            prompts::reply(app, device, capability, payload).await.map(|()| ok(json!({"ok": true})))
        }
        (_, Some(listener)) => {
            let emitted = Emitted {
                device: device.view(app),
                capability: capability.into(),
                event: event.into(),
                data: payload.clone(),
            };
            let answer = listener.event(app, emitted).await.map_err(as_rejection)?;
            Ok(ok(if answer.is_object() { answer } else { json!({"ok": true}) }))
        }
        _ => Err(unknown_event()),
    }
}

fn ok(body: Value) -> (u16, Value) {
    (200, body)
}
pub fn unknown_event() -> Error {
    Error::not_found("Unknown companion event.")
}
/// A handler that fails without choosing a client status rejected the payload.
fn as_rejection(e: Error) -> Error {
    if e.status == 503 || e.status < 500 { e } else { Error::invalid("The companion event was not accepted.") }
}

struct MemoryFile<'a> {
    dir: &'a str,
    source_key: &'a str,
    item: &'a Value,
}

fn memory_file(payload: &Value) -> Option<MemoryFile<'_>> {
    let exact = |v: &Value, keys: &[&str]| {
        v.as_object().is_some_and(|m| m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)))
    };
    let within =
        |v: &Value, min: usize, max: usize| v.as_str().is_some_and(|s| (min..=max).contains(&s.chars().count()));
    let [item] = payload["items"].as_array()?.as_slice() else { return None };
    let fine = exact(payload, &["source", "dir", "items"])
        && payload["source"] == MEMORY_SOURCE
        && exact(item, &["source_key", "title", "body", "tags"])
        && within(&item["source_key"], 1, 512)
        && within(&item["title"], 1, 200)
        && within(&item["body"], 0, 20_000);
    let tags = item["tags"].as_array()?;
    let dir = payload["dir"].as_str().filter(|d| d.chars().count() <= 64 && !d.contains(['/', '\\']))?;
    let source_key = item["source_key"].as_str()?;
    let (folder, file) = source_key.split_once('/')?;
    let stem = file.strip_suffix(".md")?;
    let reserved = ["memory.md", "claude.md", "claude.local.md", "agents.md"].contains(&file.to_lowercase().as_str());
    let path_ok = printable(source_key) && !source_key.contains('\\') && !file.contains('/') && !folder.is_empty();
    let tags_ok = tags.len() <= 1 && tags.iter().all(|t| t.as_str().is_some_and(printable));
    (fine && path_ok && tags_ok && !stem.is_empty() && !file.starts_with('.') && !reserved).then_some(MemoryFile {
        dir,
        source_key,
        item,
    })
}

/// Project named like the folder, or the only one with a repository of that name.
fn project_for(app: &SharedApp, dir: &str) -> Result<Option<Value>> {
    let dir = dir.to_lowercase();
    if dir.is_empty() {
        return Ok(None);
    }
    if let Some(project) = projects::get(app, &dir)? {
        return Ok(Some(project));
    }
    let mut found = projects::all(app, false)?;
    found.retain(|p| {
        let repos = p["links"]["repos"].as_array().into_iter().flatten().filter_map(Value::as_str);
        repos.map(str::to_lowercase).any(|r| r.rsplit('/').next() == Some(&dir))
    });
    Ok(if found.len() == 1 { found.pop() } else { None })
}

fn sync_memory(app: &SharedApp, device: &Row, payload: &Value) -> Result<Value> {
    let file = memory_file(payload).ok_or_else(|| Error::invalid("Send one auto-memory file."))?;
    let answer = |action: &Value| json!({"items": [{"source_key": file.source_key, "action": action}]});
    let project = project_for(app, file.dir)?;
    if project.as_ref().is_some_and(|p| p["private"] == true) {
        return Ok(answer(&"skipped".into()));
    }
    let mut args = json!({"source": MEMORY_SOURCE, "items": [file.item]});
    match project.as_ref().and_then(|p| p["slug"].as_str()) {
        Some(slug) => args["project"] = slug.into(),
        None => args["scope"] = "agent:claude-code".into(),
    }
    let done = memory::sync(app, &device_caller(device, "claude-code"), args).map_err(as_rejection)?;
    // With sync turned off the tool explains that instead of listing items.
    let action = done["items"].get(0).map(|item| &item["action"]).filter(|a| a.is_string());
    action.map(answer).ok_or_else(|| Error::forbidden("The owner turned memory sync off."))
}

/// Handles `POST /companion/health`.
pub fn health(app: &SharedApp, device: &Row, body: &Value) -> Result<()> {
    const REPORTABLE: &[&str] = &["capability_loop", "hook_queue", "progress_post", "reply_retry", "result_post"];
    let exact = body.as_object().is_some_and(|m| m.len() == 2);
    let (Some(problem), Some(failed), true) = (body["problem"].as_str(), body["failed"].as_bool(), exact) else {
        return Err(Error::invalid("Send exactly problem and failed."));
    };
    if !REPORTABLE.contains(&problem) {
        return Err(Error::invalid("Unknown companion problem."));
    }
    if failed { devices::raise(app, &device.id, problem, "") } else { devices::clear(app, &device.id, problem) }
}

/// `X.Y.Z` without suffixes or leading zeros.
fn version(v: &Value) -> Option<[u32; 3]> {
    let parts: Vec<u32> =
        v.as_str()?.split('.').map(|p| p.parse().ok().filter(|n: &u32| n.to_string() == p)).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// Handles `POST /companion/update-status`. `Err` with 429 carries no wait time; the caller adds it.
pub async fn update_status(app: &SharedApp, device: &Row, body: &Value) -> Result<()> {
    let exact = body.as_object().is_some_and(|m| m.len() == 3);
    let (Some(current), Some(target), Some(outcome), true) =
        (version(&body["current"]), version(&body["target"]), body["outcome"].as_str(), exact)
    else {
        return Err(Error::invalid("Send exactly current, target and outcome with X.Y.Z versions."));
    };
    let known = matches!(outcome, "updated" | "failed" | "rolled_back" | "unavailable" | "major" | "disabled");
    if !known || current >= target || (outcome == "major") != (current[0] != target[0]) {
        return Err(Error::invalid("The versions and the outcome do not fit together."));
    }
    if !matches!(device.platform.as_str(), "darwin" | "macos") {
        return Err(Error::forbidden("Only the macOS companion reports updates."));
    }
    if app.companion.updates.blocked(&device.id).is_some() {
        return Err(Error::rate_limited("Too many update reports."));
    }
    app.companion.updates.hit(&device.id);
    let target = target.map(|n| n.to_string()).join(".");
    if latest_release(app).await.as_deref() != Some(target.as_str()) {
        return Err(Error::conflict("The target is not the latest published release."));
    }
    let mut entry = audit::Entry::by(&device_caller(device, &device.id), "companion", "companion_update");
    entry.ref_ = target.clone();
    let failed = matches!(outcome, "failed" | "rolled_back" | "unavailable");
    audit::record(app, entry.target(&device.id).outcome(if failed { "failed" } else { "ok" }, outcome));
    let key = devices::notice_key(&device.id, "update");
    let what = match outcome {
        "updated" => {
            notices::clear(app, &key);
            return Ok(());
        }
        "failed" => "could not install the update; update it by hand",
        "rolled_back" => "went back to the old version after the update failed",
        "unavailable" => "cannot update itself; update it by hand",
        "major" => "needs you to install this new major version by hand",
        _ => "has automatic updates turned off; update it by hand",
    };
    let text = format!("Companion {} {what} (version {target}).", device.id);
    notices::raise(app, &key, &text, json!({"companion": device.id, "outcome": outcome, "target": target}));
    Ok(())
}

/// Version of the newest stable release on GitHub, remembered for 300 s.
async fn latest_release(app: &SharedApp) -> Option<String> {
    let cache = || app.companion.release.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, version)) = cache().as_ref().filter(|(at, _)| at.elapsed() < RELEASE_TTL) {
        return Some(version.clone());
    }
    let base = app.cfg.str("companion.api_url").unwrap_or("https://api.github.com");
    let repo = env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/");
    let request = app.net.api.get(format!("{base}/repos/{repo}/releases/latest"));
    let answer = request.header("accept", "application/vnd.github+json").send().await.ok()?;
    let release: Value = answer.error_for_status().ok()?.json().await.ok()?;
    if release["draft"] == true || release["prerelease"] == true {
        return None;
    }
    let tag = release["tag_name"].as_str()?.trim_start_matches('v').to_string();
    *cache() = Some((Instant::now(), tag.clone()));
    Some(tag)
}

/// Feeds progress of a job to the capability's listener, if there is one.
pub async fn progress(app: &SharedApp, device: &Row, capability: String, action: &str, data: Value) -> Result<()> {
    let Some(listener) = app.companion.listener(&capability) else { return Ok(()) };
    let event = format!("{action}.progress");
    listener.event(app, Emitted { device: device.view(app), capability, event, data }).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(key: &str) -> Value {
        json!({"source": MEMORY_SOURCE, "dir": "web", "items": [
            {"source_key": key, "title": "T", "body": "B", "tags": ["user"]}]})
    }

    #[test]
    fn memory_files_are_checked() {
        assert!(memory_file(&sync("-home-me-web/notes.md")).is_some());
        for key in
            ["notes.md", "a/b/c.md", "a/.md", "a/.hidden.md", "a/MEMORY.md", "a/Claude.Local.md", "a/x.txt", "/x.md"]
        {
            assert!(memory_file(&sync(key)).is_none(), "{key}");
        }
        let change = |f: fn(&mut Value)| {
            let mut v = sync("a/x.md");
            f(&mut v);
            v
        };
        for bad in [
            change(|v| v["items"].as_array_mut().unwrap().push(json!({}))),
            change(|v| v["extra"] = json!(1)),
            change(|v| v["dir"] = json!("a/b")),
            change(|v| v["items"][0]["deleted"] = json!(true)),
            change(|v| v["items"][0]["tags"] = json!(["a", "b"])),
            change(|v| v["items"][0]["title"] = json!("")),
            change(|v| v["items"][0]["body"] = json!("x".repeat(20_001))),
        ] {
            assert!(memory_file(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn versions_are_stable_triples() {
        assert_eq!(version(&json!("1.20.3")), Some([1, 20, 3]));
        for bad in [json!("1.2"), json!("1.2.3-rc1"), json!("01.2.3"), json!("1.2.3.4"), json!("+1.2.3"), json!(1)] {
            assert_eq!(version(&bad), None, "{bad}");
        }
    }
}
