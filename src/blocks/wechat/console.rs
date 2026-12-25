//! What the console's WeChat page calls: the QR code, starting a sign-in, the PIN.

use super::Wechat;
use crate::{
    app::SharedApp,
    http::{guard::reply, login::Owner},
};
use axum::{
    Extension, Json, Router,
    extract::{Query, State, rejection::JsonRejection},
    http::header,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

pub fn routes(block: Arc<Wechat>) -> Router<SharedApp> {
    Router::new()
        .route("/api/connections/wechat/qr", get(qr))
        .route("/api/connections/wechat/login", post(login))
        .route("/api/connections/wechat/login/pin", post(pin))
        .layer(Extension(block))
}

async fn qr(_: Owner, Extension(block): Extension<Arc<Wechat>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let picture = q.get("generation").and_then(|g| g.parse().ok()).and_then(|g| block.login.qr(g));
    match picture {
        Some(png) => ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], png).into_response(),
        None => reply(404, json!({"error": "not_found"})),
    }
}

async fn login(_: Owner, State(app): State<SharedApp>, Extension(block): Extension<Arc<Wechat>>) -> Response {
    match block.start_login(&app) {
        Ok(()) => reply(200, json!({"ok": true})),
        Err(e) => reply(e.status, json!({"error": "login_unavailable", "detail": e.message})),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    pin: String,
    generation: i64,
}

async fn pin(_: Owner, Extension(block): Extension<Arc<Wechat>>, body: Result<Json<Pin>, JsonRejection>) -> Response {
    match body {
        Err(_) => reply(400, json!({"error": "invalid_request"})),
        Ok(Json(body)) if block.login.give_pin(&body.pin, body.generation) => reply(200, json!({"ok": true})),
        Ok(_) => reply(409, json!({"error": "pin_not_accepted"})),
    }
}
