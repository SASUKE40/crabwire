//! Installed version and latest release. The console only reports: a new version is installed by hand.

use super::{instance::deploy_platform, kit::Answer};
use crate::{
    Result,
    app::SharedApp,
    core::{audit, status},
    http::login::Owner,
    types::Caller,
    util,
};
use axum::{Json, Router, extract::State, routing::get};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// Where the last answer is kept.
const KEPT: (&str, &str) = ("updates", "latest");
const FRESH_S: f64 = 6.0 * 3600.0;
const RETRY_S: f64 = 900.0;

pub fn routes() -> Router<SharedApp> {
    Router::new().route("/api/update", get(show).post(check_now))
}

/// Outcome of the last look at the releases.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Checked {
    at: f64,
    /// Newest stable release, if there is any.
    latest: Option<String>,
    failed: bool,
}

type Version = [u64; 3];

fn version(text: &str) -> Option<Version> {
    let core = text.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let parts: Vec<u64> = core.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

async fn show(State(app): State<SharedApp>, owner: Owner) -> Answer {
    let kept = kept(&app)?;
    let stale = kept.as_ref().is_none_or(|c| util::now() - c.at > if c.failed { RETRY_S } else { FRESH_S });
    let checked = if stale && automatic(&app) { Some(check(&app, &owner.caller()).await?) } else { kept };
    Ok(Json(report(&app, checked.as_ref())))
}

async fn check_now(State(app): State<SharedApp>, owner: Owner) -> Answer {
    let checked = check(&app, &owner.caller()).await?;
    Ok(Json(report(&app, Some(&checked))))
}

fn automatic(app: &SharedApp) -> bool {
    app.cfg.bool("updates.automatic", true)
}

fn kept(app: &SharedApp) -> Result<Option<Checked>> {
    Ok(app.store.kv_get(KEPT.0, KEPT.1)?.and_then(|text| serde_json::from_str(&text).ok()))
}

async fn check(app: &SharedApp, who: &Caller) -> Result<Checked> {
    let found = latest(app).await;
    let checked = Checked { at: util::now(), failed: found.is_err(), latest: found.clone().unwrap_or_default() };
    app.store.kv_set(KEPT.0, KEPT.1, &serde_json::to_string(&checked)?)?;
    let entry = audit::Entry::by(who, "instance", "update_check").target(checked.latest.clone().unwrap_or_default());
    audit::record(app, if checked.failed { entry.outcome("failed", "check_failed") } else { entry });
    Ok(checked)
}

/// Newest stable release on GitHub: `Ok(None)` before the first one, `Err` when GitHub gave no usable answer.
async fn latest(app: &SharedApp) -> Result<Option<String>, ()> {
    let base = app.cfg.str("companion.api_url").unwrap_or("https://api.github.com");
    let repo = REPOSITORY.trim_start_matches("https://github.com/");
    let request = app.net.api.get(format!("{base}/repos/{repo}/releases/latest")).timeout(Duration::from_secs(8));
    let answer = request.header("accept", "application/vnd.github+json").send().await.map_err(drop)?;
    if answer.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let release: Value = answer.error_for_status().map_err(drop)?.json().await.map_err(drop)?;
    let tag = release["tag_name"].as_str().unwrap_or_default().trim_start_matches('v');
    if version(tag).is_none() || release["draft"] == true || release["prerelease"] == true {
        return Err(());
    }
    Ok(Some(tag.to_string()))
}

fn report(app: &SharedApp, checked: Option<&Checked>) -> Value {
    let current = status::version(app);
    let installed = version(&current).unwrap_or_default();
    let newer = checked.and_then(|c| c.latest.as_deref()).filter(|l| version(l).is_some_and(|l| l > installed));
    let reason = match (newer.and_then(version), checked) {
        (Some(new), _) => Some(match app.cfg.str("updates.channel") {
            Some(line) if line != "stable" && line != format!("{}.{}", new[0], new[1]) => "channel",
            _ if new[0] != installed[0] => "major",
            _ => "manual",
        }),
        (None, Some(c)) if c.failed => Some("check_failed"),
        (None, None) if !automatic(app) => Some("disabled"),
        _ => None,
    };
    let help = newer.map_or_else(|| format!("{REPOSITORY}/releases"), |v| format!("{REPOSITORY}/releases/tag/v{v}"));
    json!({
        "current": current, "available": newer, "action": newer.map(|_| action(app)), "action_key": null,
        "action_args": null, "reason": reason, "can_apply": false, "started": false, "help_url": help,
    })
}

/// How to install a new version here.
fn action(app: &SharedApp) -> String {
    match deploy_platform(app) {
        Some("compose") => "Run: docker compose pull && docker compose up -d".into(),
        Some("fly" | "render" | "railway") => {
            "Deploy the newest image, ghcr.io/sasuke40/crabwire, again. The data directory stays as it is.".into()
        }
        _ => format!("Install the new version, then restart crabwire: {REPOSITORY}#install"),
    }
}

#[cfg(test)]
mod tests {
    use super::{super::testing::Console, *};
    use crate::{app::App, config::test_config};
    use axum::http::StatusCode as Code;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn releases(answer: (Code, Value)) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let serve = move || {
            count.fetch_add(1, Ordering::Relaxed);
            let (status, body) = answer.clone();
            async move { (status, Json(body)) }
        };
        let router = Router::new().route("/repos/SASUKE40/crabwire/releases/latest", get(serve));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        (url, hits)
    }

    fn app(url: &str, extra: Value) -> SharedApp {
        let mut root = json!({"companion": {"api_url": url}});
        root.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let mut cfg = test_config(root);
        cfg.env.insert("CRABWIRE_RELEASE".into(), "1.4.2".into());
        App::without_blocks(cfg)
    }

    #[tokio::test]
    async fn a_new_release_is_reported_and_remembered() {
        let (url, hits) = releases((Code::OK, json!({"tag_name": "v1.5.0"}))).await;
        let console = Console::new(&app(&url, json!({}))).await;
        let (status, body) = console.get("/update").await;
        assert_eq!(status, 200);
        assert_eq!((&body["current"], &body["available"]), (&json!("1.4.2"), &json!("1.5.0")));
        assert_eq!(
            (&body["reason"], &body["can_apply"], &body["started"]),
            (&json!("manual"), &json!(false), &json!(false))
        );
        assert!(body["action"].is_string() && body["help_url"].as_str().unwrap().ends_with("/tag/v1.5.0"));
        assert_eq!(console.get("/update").await.1, body);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(console.call("POST", "/update", Value::Null).await, (200, body));
        assert_eq!(hits.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn failures_and_missing_releases() {
        let (url, _) = releases((Code::BAD_GATEWAY, json!({"message": "secret upstream text"}))).await;
        let body = Console::new(&app(&url, json!({}))).await.get("/update").await.1;
        assert_eq!(
            (&body["reason"], &body["available"], &body["action"]),
            (&json!("check_failed"), &Value::Null, &Value::Null)
        );
        assert!(!body.to_string().contains("secret"));
        let (url, _) = releases((Code::NOT_FOUND, json!({}))).await;
        assert_eq!(Console::new(&app(&url, json!({}))).await.get("/update").await.1["reason"], Value::Null);
        let (url, hits) = releases((Code::OK, json!({"tag_name": "v1.4.2"}))).await;
        let off = Console::new(&app(&url, json!({"updates": {"automatic": false}}))).await;
        assert_eq!(off.get("/update").await.1["reason"], "disabled");
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        assert_eq!(off.call("POST", "/update", Value::Null).await.1["reason"], Value::Null);
    }

    #[test]
    fn reasons() {
        let of = |latest: &str, extra: Value| {
            let checked = Checked { latest: Some(latest.into()), ..Default::default() };
            report(&app("http://127.0.0.1:1", extra), Some(&checked))
        };
        assert_eq!(of("2.0.0", json!({}))["reason"], "major");
        assert_eq!(of("1.5.0", json!({"updates": {"channel": "1.4"}}))["reason"], "channel");
        assert_eq!(of("1.4.3", json!({"updates": {"channel": "1.4"}}))["reason"], "manual");
        assert_eq!(of("1.4.1", json!({}))["available"], Value::Null);
        assert_eq!(version("v1.10.0-rc.1"), Some([1, 10, 0]));
        assert!(version("1.2").is_none() && version("nightly").is_none());
    }
}
