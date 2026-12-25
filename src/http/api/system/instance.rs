//! Health, settings, build information and prompts.

use super::kit::{Answer, Body, Failure};
use crate::{
    Result,
    app::SharedApp,
    core::{connect, guide, notices, status},
    http::{guard, login::Owner},
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/settings", get(settings))
        .route("/api/settings/locale", post(set_locale))
        .route("/api/about", get(about))
        .route("/api/prompts", get(prompts))
        .route("/api/prompts/{name}", get(prompt))
}

// ---- Health ----

async fn health(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    Ok(Json(health_of(&app)?))
}

fn health_of(app: &SharedApp) -> Result<Value> {
    let full = status::full(app, true)?;
    let mut out = Map::new();
    for key in ["status", "mirror", "static_keys", "turn_cap", "mcp_enabled", "owner_delivery", "fire_caps"] {
        out.insert(key.into(), full[key].clone());
    }
    if let Some(commit) = app.cfg.env("CRABWIRE_REVISION").map(str::trim).filter(|c| is_hex(c, 40..=40)) {
        out.insert("commit".into(), commit.to_ascii_lowercase().into());
    }
    let blocks: Map<String, Value> = (full["blocks"].as_object().into_iter().flatten())
        .map(|(name, row)| {
            let shown = ["use", "kind", "level", "online"].map(|key| (key.to_string(), row[key].clone()));
            (name.clone(), Value::Object(shown.into_iter().collect()))
        })
        .collect();
    let problems = problems(app, &full, &blocks)?;
    out.insert("blocks".into(), blocks.into());
    out.insert("problems".into(), problems.into());
    Ok(out.into())
}

/// Problems of the instance in full. A block's own text can quote its provider, so only the block is named.
fn problems(app: &SharedApp, full: &Value, blocks: &Map<String, Value>) -> Result<Vec<String>> {
    let raised = notices::open(app)?;
    let raised: BTreeSet<&str> = raised.iter().filter_map(|n| n["text"].as_str()).collect();
    let mut out: Vec<String> = vec![];
    for text in full["problems"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if raised.contains(text) {
            continue;
        }
        let block = text.split_once(": ").map(|(name, _)| name).filter(|name| blocks.contains_key(*name));
        let shown = match block {
            Some(name) if !app.cfg.problems.iter().any(|p| p == text) => format!("{name}: check block status"),
            _ => text.to_string(),
        };
        if !out.contains(&shown) {
            out.push(shown);
        }
    }
    Ok(out)
}

fn is_hex(text: &str, length: std::ops::RangeInclusive<usize>) -> bool {
    length.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

// ---- Settings ----

const PLATFORMS: [&str; 5] = ["fly", "render", "railway", "compose", "local"];
/// Stands for a key without showing how long it is.
const MASK: &str = "••••••••";

/// The kind of deployment, when it is one the console has a guide for.
pub fn deploy_platform(app: &SharedApp) -> Option<&'static str> {
    let named = app.cfg.env("CRABWIRE_DEPLOY_PLATFORM")?.trim();
    PLATFORMS.into_iter().find(|p| *p == named)
}

async fn settings(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    let cfg = &app.cfg;
    let base = cfg.public_url();
    let origin = base.as_deref().and_then(|b| url::Url::parse(b).ok()).map(|u| u.origin().ascii_serialization());
    let has_mcp = app.blocks().values().any(|b| b.cfg().kind == "mcp");
    let dir = cfg.data_dir();
    Ok(Json(json!({
        "version": status::version(&app),
        "mcp_url": has_mcp.then(|| format!("{}/mcp", base.unwrap_or_default())),
        "deploy_platform": deploy_platform(&app),
        "public_url": origin,
        "data_dir": std::path::absolute(&dir).unwrap_or(dir).display().to_string(),
        "owner_key_masked": has_owner_key(&app).then_some(MASK),
        "host": host(),
        "uptime_seconds": (util::now() - app.started_at).max(0.0) as u64,
    })))
}

/// An `owner` key that nothing limits.
fn has_owner_key(app: &SharedApp) -> bool {
    let limited = ["key_scopes", "key_tools", "key_targets"];
    app.cfg.static_keys().contains_key("owner")
        && !app.cfg.inbox_keys().contains_key("owner")
        && !limited.iter().any(|key| app.cfg.get(&format!("auth.{key}.owner")).is_some())
}

#[cfg(unix)]
fn host() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length; the last byte stays zero whatever is written.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(0);
    if status == 0 { String::from_utf8_lossy(&buffer[..end]).into_owned() } else { String::new() }
}

#[cfg(not(unix))]
fn host() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocaleIn {
    locale: String,
}

/// `kv` place of the language the owner chose, for messages that reach them outside a browser.
pub const OWNER_LOCALE: (&str, &str) = ("owner", "locale");

async fn set_locale(
    State(app): State<SharedApp>,
    _owner: Owner,
    Body(body): Body<LocaleIn>,
) -> Result<StatusCode, Failure> {
    let locale = guard::supported_locale(&body.locale).ok_or_else(Failure::invalid)?;
    app.store.kv_set(OWNER_LOCALE.0, OWNER_LOCALE.1, locale)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- Build ----

const UNKNOWN: &str = "unknown";

async fn about(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    let env = |name: &str| app.cfg.env(name).map(str::trim);
    let commits = ["CRABWIRE_REVISION", "GIT_COMMIT"].into_iter().filter_map(env);
    let commit = commits.filter(|c| is_hex(c, 7..=64)).map(str::to_ascii_lowercase).next();
    let version = status::version(&app);
    let blocks = app.blocks().iter().filter(|(name, _)| is_configured(&app, name));
    let blocks: Vec<Value> =
        blocks.map(|(name, b)| json!({"name": name, "id": b.manifest().id, "version": version})).collect();
    Ok(Json(json!({
        "version": version, "commit": commit.as_deref().unwrap_or(UNKNOWN),
        "build_date": env("BUILD_DATE").filter(|d| is_date(d)).unwrap_or(UNKNOWN), "blocks": blocks,
    })))
}

fn is_configured(app: &SharedApp, name: &str) -> bool {
    app.cfg.blocks().iter().any(|b| b.name == name)
}

/// An ISO date, or a date and time.
fn is_date(text: &str) -> bool {
    let date = |t: &str| t.len() == 10 && chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").is_ok();
    let time = |t: &str| chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f").is_ok();
    date(text) || time(text) || chrono::DateTime::parse_from_rfc3339(text).is_ok()
}

// ---- Prompts ----

/// Name and text of the coordinator prompt and the setup prompts, sorted.
fn guides(app: &SharedApp) -> Vec<(String, String)> {
    let mut all: Vec<_> = connect::guides(app).into_iter().map(|(name, _, text)| (name, text)).collect();
    all.push(("coordinator".into(), guide::coordinator_prompt(app)));
    all.sort();
    all
}

async fn prompts(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    let names: Vec<String> = guides(&app).into_iter().map(|(name, _)| name).collect();
    Ok(Json(json!({"prompts": names})))
}

async fn prompt(State(app): State<SharedApp>, _owner: Owner, Path(name): Path<String>) -> Result<Response, Failure> {
    let found = guides(&app).into_iter().find(|(known, _)| *known == name);
    let (_, text) = found.ok_or_else(|| Failure::new(404, "prompt not found"))?;
    let headers = [(header::CONTENT_TYPE, "text/markdown; charset=utf-8"), (header::CACHE_CONTROL, "no-store")];
    Ok((headers, text).into_response())
}

#[cfg(test)]
mod tests {
    use super::{
        super::testing::{Console, error},
        *,
    };
    use crate::{app::App, blocks::Block, config, config::BlockCfg};
    use std::{collections::BTreeMap, sync::Arc};

    fn app(env: &[(&str, &str)]) -> SharedApp {
        let mut cfg = config::test_config(json!({}));
        cfg.env.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        App::for_tests(cfg)
    }

    struct Broken(BlockCfg);
    impl Block for Broken {
        fn cfg(&self) -> &BlockCfg {
            &self.0
        }
        fn manifest(&self) -> crate::blocks::Manifest {
            crate::blocks::Manifest { id: "slack".into(), kind: "both", ..Default::default() }
        }
        fn health(&self, _: &SharedApp, _: bool) -> Value {
            json!({"online": false, "configured": true, "next_step": null,
                   "problems": ["https://api.example/?token=hunter2 refused", "again"]})
        }
    }

    #[tokio::test]
    async fn health_names_blocks_without_their_errors() {
        let mut cfg = config::test_config(json!({"blocks": {"chat": {"use": "webhook"}}}));
        cfg.problems = vec!["chat: is an old name".into()];
        cfg.env.insert("CRABWIRE_REVISION".into(), "AB".repeat(20));
        let block = Broken(BlockCfg { name: "chat".into(), kind: "webhook".into(), raw: json!({}) });
        let extra = BTreeMap::from([("chat".to_string(), Arc::new(block) as Arc<dyn Block>)]);
        let app = App::for_tests_with(cfg, extra);
        notices::raise(&app, "k", "provider said hunter2", json!({}));
        let (status, body) = Console::new(&app).await.get("/health").await;
        assert_eq!((status, &body["status"]), (200, &json!("degraded")));
        assert_eq!(body["commit"], "ab".repeat(20));
        assert_eq!(
            body["blocks"]["chat"],
            json!({"use": "webhook", "kind": "both", "level": {"out": null, "in": null}, "online": false})
        );
        let problems = body["problems"].as_array().unwrap();
        assert!(
            problems.contains(&json!("chat: is an old name")) && problems.contains(&json!("chat: check block status"))
        );
        assert_eq!(problems.iter().filter(|p| **p == "chat: check block status").count(), 1);
        assert!(!body.to_string().contains("hunter2"), "{body}");
        for key in ["mirror", "static_keys", "turn_cap", "mcp_enabled", "owner_delivery", "fire_caps"] {
            assert!(body.get(key).is_some(), "{key}");
        }
    }

    #[tokio::test]
    async fn settings_show_no_key() {
        let app = app(&[("CRABWIRE_DEPLOY_PLATFORM", "fly"), ("CRABWIRE_KEY_OWNER", "a-long-secret-owner-key")]);
        let (status, body) = Console::new(&app).await.get("/settings").await;
        assert_eq!(status, 200);
        assert_eq!(body["mcp_url"], "https://crabwire.example.com/mcp");
        assert_eq!(
            (&body["deploy_platform"], &body["public_url"]),
            (&json!("fly"), &json!("https://crabwire.example.com"))
        );
        assert!(std::path::Path::new(body["data_dir"].as_str().unwrap()).is_absolute());
        assert!(body["uptime_seconds"].is_u64() && body["host"].is_string());
        let has_key = app.cfg.static_keys().contains_key("owner");
        assert_eq!(body["owner_key_masked"], if has_key { json!(MASK) } else { Value::Null });
        assert!(!body.to_string().contains("secret-owner"));
    }

    #[tokio::test]
    async fn locale_is_checked_and_kept() {
        let app = app(&[]);
        let console = Console::new(&app).await;
        assert_eq!(console.call("POST", "/settings/locale", json!({"locale": "zh-TW"})).await.0, 204);
        assert_eq!(app.store.kv_get(OWNER_LOCALE.0, OWNER_LOCALE.1).unwrap().as_deref(), Some("zh-Hant"));
        for bad in [json!({"locale": "tlh"}), json!({"locale": 1}), json!({"locale": "de", "x": 1}), json!({})] {
            assert_eq!(console.call("POST", "/settings/locale", bad).await, (400, error("invalid_request")));
        }
    }

    #[tokio::test]
    async fn about_checks_the_build_labels() {
        let app = app(&[("GIT_COMMIT", "ABCDEF1"), ("BUILD_DATE", "2026-12-01T10:00:00Z")]);
        let (_, body) = Console::new(&app).await.get("/about").await;
        assert_eq!((&body["commit"], &body["build_date"]), (&json!("abcdef1"), &json!("2026-12-01T10:00:00Z")));
        assert!(body["blocks"].as_array().unwrap().iter().any(|b| b["name"] == "mcp" && b["id"] == "mcp"));
        for (text, good) in
            [("2026-12-01", true), ("2026-13-01", false), ("today", false), ("2026-12-01T10:00:00", true), ("", false)]
        {
            assert_eq!(is_date(text), good, "{text}");
        }
        assert!(!is_hex("abc", 7..=64) && !is_hex("abcdefg", 7..=64));
    }

    #[tokio::test]
    async fn prompts_are_listed_and_served() {
        let app = app(&[]);
        let console = Console::new(&app).await;
        let names: Vec<String> = serde_json::from_value(console.get("/prompts").await.1["prompts"].clone()).unwrap();
        assert!(names.is_sorted() && names.contains(&"setup-slack".to_string()));
        let got = console.send(console.request("GET", "/prompts/setup-slack").body(Default::default()).unwrap()).await;
        assert!(got.headers["content-type"].to_str().unwrap().starts_with("text/markdown"));
        assert_eq!(got.headers["cache-control"], "no-store");
        assert_eq!(console.get("/prompts/setup-x").await, (404, error("prompt not found")));
        assert!(names.contains(&"coordinator".to_string()));
        let got = console.send(console.request("GET", "/prompts/coordinator").body(Default::default()).unwrap()).await;
        assert_eq!(got.status, 200);
        assert!(got.text.contains("https://crabwire.example.com/mcp") && got.text.contains("`send`"), "{}", got.text);
    }
}
