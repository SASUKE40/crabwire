//! Stored files and their limits.

use super::kit::{Answer, Body, Failure, Params};
use crate::{
    app::SharedApp,
    core::{conversations, files},
    http::login::Owner,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/api/files", get(list))
        .route("/api/files/{id}", axum::routing::delete(remove))
        .route("/api/files/{id}/content", get(content))
        .route("/api/settings/files", get(limits).post(set_limits))
}

async fn list(State(app): State<SharedApp>, _owner: Owner, q: Params) -> Answer {
    let conversation = q.text("conversation");
    if conversation.is_some_and(|h| !conversations::valid_handle(h)) {
        return Err(Failure::param("conversation"));
    }
    Ok(Json(json!({"files": files::list_all(&app, conversation)?})))
}

async fn content(
    State(app): State<SharedApp>,
    _owner: Owner,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    Ok(files::content(&app, &id, &headers).await?)
}

async fn remove(State(app): State<SharedApp>, owner: Owner, Path(id): Path<String>) -> Result<StatusCode, Failure> {
    files::delete(&app, &owner.caller(), &id).map_err(|e| match e.status {
        404 => Failure::new(404, "not_found"),
        _ => e.into(),
    })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn limits(State(app): State<SharedApp>, _owner: Owner) -> Answer {
    Ok(Json(json!(files::settings(&app)?)))
}

#[derive(Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
struct Limits {
    max_bundle_bytes: Option<u64>,
    max_file_bytes: Option<u64>,
    max_files: Option<u64>,
    retention_days: Option<u64>,
    url_ttl_seconds: Option<u64>,
}

async fn set_limits(State(app): State<SharedApp>, owner: Owner, Body(changes): Body<Limits>) -> Answer {
    let Value::Object(changes) = json!(changes) else { return Err(Failure::invalid()) };
    // Null marks a limit that was left out.
    let changes = changes.into_iter().filter(|(_, v)| !v.is_null()).collect();
    Ok(Json(json!(files::set_settings(&app, &owner.caller(), &changes)?)))
}

#[cfg(test)]
mod tests {
    use super::{
        super::testing::{Console, error},
        *,
    };
    use crate::{app::App, config::test_config};

    fn app() -> (SharedApp, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (App::for_tests(test_config(json!({"data_dir": dir.path()}))), dir)
    }

    #[tokio::test]
    async fn files_are_listed_read_and_deleted() {
        let (app, _dir) = app();
        let console = Console::new(&app).await;
        let file = files::store(&app, "codex", "note.txt", Some("text/plain"), b"hello").unwrap();
        let (status, body) = console.get("/files").await;
        assert_eq!((status, &body["files"][0]["id"], &body["files"][0]["size"]), (200, &json!(file.id), &json!(5)));
        assert_eq!(console.get("/files?conversation=h_0123456789abcdef").await.1, json!({"files": []}));
        assert_eq!(console.get("/files?conversation=x").await, (400, error("invalid conversation")));
        let path = format!("/files/{}/content", file.id);
        let got = console.send(console.request("GET", &path).body(Default::default()).unwrap()).await;
        assert_eq!((got.status, got.text.as_str()), (200, "hello"));
        assert!(got.headers["content-disposition"].to_str().unwrap().starts_with("attachment"));
        assert_eq!(got.headers["x-content-type-options"], "nosniff");
        let path = format!("/files/{}", file.id);
        assert_eq!(console.call("DELETE", &path, Value::Null).await.0, 204);
        assert_eq!(console.call("DELETE", &path, Value::Null).await, (404, error("not_found")));
        assert_eq!(console.get("/files/f_0/content").await, (404, error("not_found")));
    }

    #[tokio::test]
    async fn limits_change_one_by_one() {
        let (app, _dir) = app();
        let console = Console::new(&app).await;
        let (status, body) = console.call("POST", "/settings/files", json!({"max_files": 3})).await;
        assert_eq!((status, &body["max_files"], &body["retention_days"]), (200, &json!(3), &json!(30)));
        assert_eq!(console.get("/settings/files").await.1, body);
        for bad in [json!({"max_files": 0}), json!({"max_files": "3"}), json!({"x": 1}), json!({"url_ttl_seconds": 29})]
        {
            assert_eq!(console.call("POST", "/settings/files", bad).await, (400, error("invalid_request")));
        }
    }
}
