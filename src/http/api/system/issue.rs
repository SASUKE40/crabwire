//! Prefilled issue forms and the drafts agents left. The owner files the issue; the server sends nothing.

use super::{
    instance::deploy_platform,
    kit::{Answer, Body, Failure, Params},
};
use crate::{
    app::SharedApp,
    core::{
        connect::issue::{self, Fields},
        status,
    },
    http::login::Owner,
    util,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

const MAX_NOTICE: usize = 200;

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/issue-report", get(show))
        .route("/api/issue-report/url", post(form))
        .route("/api/issue-report/drafts/{id}/close", post(close))
}

async fn show(State(app): State<SharedApp>, _owner: Owner, q: Params) -> Answer {
    let notice = q.text("notice").map(|n| util::clip(issue::redact(n.trim()).trim(), MAX_NOTICE));
    let kinds: BTreeSet<String> = app.blocks().values().map(|b| b.cfg().kind.clone()).collect();
    let fields = json!({
        "version": status::version(&app), "platform": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        "deploy_platform": deploy_platform(&app), "blocks": kinds, "notice": notice.filter(|n| !n.is_empty()),
    });
    Ok(Json(json!({
        "repo_url": env!("CARGO_PKG_REPOSITORY"),
        "diagnostics": {"text": issue::diagnostics(&app), "fields": fields},
        "drafts": issue::drafts(&app)?,
    })))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Report {
    title: String,
    summary: String,
    what_happened: String,
    expected: String,
    steps: String,
    notes: String,
    notice: Option<String>,
    draft_id: Option<String>,
}

async fn form(State(app): State<SharedApp>, _owner: Owner, Body(r): Body<Report>) -> Answer {
    if let Some(id) = &r.draft_id
        && !issue::exists(&app, id)?
    {
        return Err(Failure::new(404, "not_found"));
    }
    let Report { title, summary, what_happened, expected, steps, notes, notice, .. } = r;
    let fields = Fields { title, what_happened, expected, steps, summary, notes, notice };
    Ok(Json(json!(issue::form(&app, fields))))
}

async fn close(State(app): State<SharedApp>, _owner: Owner, Path(id): Path<String>) -> Result<StatusCode, Failure> {
    if issue::close(&app, &id)? { Ok(StatusCode::NO_CONTENT) } else { Err(Failure::new(404, "not_found")) }
}

#[cfg(test)]
mod tests {
    use super::{
        super::testing::{Console, error},
        *,
    };
    use crate::{app::App, config::test_config, types::Caller};
    use serde_json::Value;

    #[tokio::test]
    async fn drafts_become_forms() {
        let app = App::for_tests(test_config(json!({})));
        let console = Console::new(&app).await;
        let args = json!({"title": "Send fails", "what_happened": "Error 500", "expected": "It is sent"});
        let made = crate::core::call(&app, &Caller::system("codex"), "report_issue", args).await.unwrap().structured;
        let id = made["draft_id"].as_str().unwrap();

        let (status, body) = console.get("/issue-report?notice=mail%20jo.doe@example.org").await;
        assert_eq!(status, 200);
        assert_eq!(body["drafts"][0]["id"], id);
        assert!(body["drafts"][0]["created_at"].is_f64() && body["diagnostics"]["text"].is_string());
        assert_eq!(body["diagnostics"]["fields"]["notice"], "mail [email]");
        assert!(body["repo_url"].as_str().unwrap().starts_with("https://github.com/"));

        let report = json!({"title": "Send fails", "steps": "key sk-abcdefgh12345678", "draft_id": id});
        let (status, form) = console.call("POST", "/issue-report/url", report).await;
        assert_eq!((status, &form["trimmed"]), (200, &json!(false)));
        assert!(form["url"].as_str().unwrap().starts_with("https://github.com/"));
        assert!(!form.to_string().contains("abcdefgh"));
        assert_eq!(console.call("POST", "/issue-report/url", json!({})).await.0, 200);
        for (bad, status, code) in [
            (json!({"draft_id": "ir_none"}), 404, "not_found"),
            (json!({"title": 1}), 400, "invalid_request"),
            (json!({"other": ""}), 400, "invalid_request"),
        ] {
            assert_eq!(console.call("POST", "/issue-report/url", bad).await, (status, error(code)));
        }

        let path = format!("/issue-report/drafts/{id}/close");
        assert_eq!(console.call("POST", &path, Value::Null).await.0, 204);
        assert_eq!(console.call("POST", &path, Value::Null).await, (404, error("not_found")));
    }
}
