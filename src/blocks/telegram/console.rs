//! Console endpoints of this block (docs/spec/33-chat-others.md section 10).

use super::{Telegram, identity::Change, lock, status};
use crate::{
    Error, Result,
    app::SharedApp,
    http::{guard, login::Owner},
};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::State,
    http::{HeaderValue, header},
    middleware::map_response,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::sync::Arc;

type Me = Extension<Arc<Telegram>>;

pub fn routes(block: Arc<Telegram>) -> Router<SharedApp> {
    let identities = format!("/api/bot-identities/{}", block.name());
    let mut routes = Router::new().route(&identities, get(identity).post(change_identity));
    if block.first {
        routes = routes
            .route("/api/connections/telegram", get(connection))
            .route("/api/connections/telegram/avatar", get(avatar));
    }
    routes.layer(Extension(block)).layer(map_response(private))
}

/// Keeps every answer, refusals included, out of caches.
async fn private(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn answer(result: Result<Value>) -> Response {
    match result {
        Ok(body) => guard::reply(200, body),
        // Internal detail stays in the log.
        Err(e) if e.status == 500 => e.into_response(),
        Err(e) => guard::reply(e.status, json!({"error": e.code, "message": e.message})),
    }
}

async fn identity(State(app): State<SharedApp>, _owner: Owner, Extension(block): Me) -> Response {
    answer(block.identity(&app))
}

async fn change_identity(State(app): State<SharedApp>, owner: Owner, Extension(block): Me, body: Bytes) -> Response {
    let change = serde_json::from_slice::<Change>(&body)
        .map_err(|_| Error::new(400, "invalid_identity", "Send a JSON object with name, icon or reset."));
    match change {
        Ok(change) => answer(block.change_identity(&app, &owner.caller(), change).await),
        Err(e) => answer(Err(e)),
    }
}

async fn avatar(State(app): State<SharedApp>, _owner: Owner, Extension(block): Me) -> Response {
    match block.current_picture(&app).await {
        Ok(jpeg) => {
            let headers = [(header::CONTENT_TYPE, "image/jpeg"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")];
            (headers, jpeg).into_response()
        }
        Err(e) => {
            tracing::debug!(block = block.name(), "no picture to show: {e}");
            guard::reply(404, json!({"error": "not_found"}))
        }
    }
}

async fn connection(State(app): State<SharedApp>, _owner: Owner, Extension(block): Me) -> Response {
    let details = details(&block, &app);
    answer(details.map(|details| {
        json!({"platform": "telegram", "block": block.name(), "state": status::state(&block, &app), "details": details})
    }))
}

fn details(block: &Telegram, app: &SharedApp) -> Result<Value> {
    let mut owner_ids: Vec<&String> = block.spaces.iter().flat_map(|s| &s.owner_ids).collect();
    owner_ids.sort();
    owner_ids.dedup();
    let mut out = json!({
        "bot_name": block.bot().map(|b| b.name),
        "owner_ids": owner_ids,
        "chats": chats(block, app)?,
        "avatar": picture(block, app)?,
    });
    if let Some(issue) = status::receiver_issue(block, app) {
        let suffix = if status::has_env_token(block, app) { "Env" } else { "" };
        out["receiver_issue"] = issue.into();
        out["receiver_issue_key"] = format!("connections.telegram.receiverConflict{suffix}").into();
        out["receiver_issue_args"] = json!({"tool": block.tool("provision")});
    }
    Ok(out)
}

fn chats(block: &Telegram, app: &SharedApp) -> Result<Vec<Value>> {
    let groups = lock(&block.link).groups.clone();
    let mut out = vec![];
    for (&id, label) in &block.groups {
        let group = groups.get(&id).cloned().unwrap_or_default();
        let listens = match block.space(label) {
            Some(space) => status::listens(block, app, id, space, &group.title)?,
            None => false,
        };
        out.push(json!({
            "id": id.to_string(),
            "title": if group.title.is_empty() { id.to_string() } else { group.title },
            "type": if group.kind.is_empty() { "group".into() } else { group.kind },
            "space": label,
            "listen": if listens { "listening" } else { "unlisted" },
        }));
    }
    for (id, title, kind) in status::unassigned(block, app)? {
        let private = kind == "private";
        out.push(json!({
            "id": id.to_string(), "title": title, "type": kind, "space": private.then_some(&block.dm_space),
            "listen": if private { "direct" } else { "unlisted" },
        }));
    }
    Ok(out)
}

/// `{file, state, url}`
fn picture(block: &Telegram, app: &SharedApp) -> Result<Value> {
    let avatar = block.avatar(app)?;
    let state = match () {
        () if avatar["applied"] == true => "applied",
        () if !avatar["error"].is_null() => "failed",
        () if avatar["file"].is_null() => "not_configured",
        () => "pending",
    };
    let url = block.bot().map(|_| "/api/connections/telegram/avatar");
    Ok(json!({"file": avatar["file"], "state": state, "url": url}))
}
