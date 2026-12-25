//! `/routines/claim/{code}` and `/routines/claim/owner/{registration}`: where the owner enters the token of a routine
//! that a session registered. `crabwire claim` posts to the same address with the owner key.

use super::{
    KIND_NAME, TOKEN_HINT, register,
    store::{self, Key, Registration},
    valid_token,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, audit, claims},
    http::{
        guard,
        login::{
            self, Client,
            page::{esc, page},
        },
    },
    types::Caller,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::collections::BTreeMap;

/// Shared with other checks of static keys, so guesses here count there too.
const KEY_FAILURE: &str = "bearer failure";

pub(super) fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/routines/claim/{code}", get(show_code).post(submit_code))
        .route("/routines/claim/owner/{registration}", get(show_id).post(submit_id))
}

async fn show_code(State(app): State<SharedApp>, client: Client, Path(code): Path<String>) -> Response {
    finish(&app, false, show(&app, &client, Key::Code(code)).await)
}
async fn show_id(State(app): State<SharedApp>, client: Client, Path(id): Path<String>) -> Response {
    finish(&app, false, show(&app, &client, Key::Id(id)).await)
}
async fn submit_code(State(app): State<SharedApp>, client: Client, Path(code): Path<String>, body: Bytes) -> Response {
    finish(&app, wants_json(&client), submit(&app, &client, Key::Code(code), &body).await)
}
async fn submit_id(State(app): State<SharedApp>, client: Client, Path(id): Path<String>, body: Bytes) -> Response {
    finish(&app, wants_json(&client), submit(&app, &client, Key::Id(id), &body).await)
}

fn wants_json(client: &Client) -> bool {
    client.headers.get(header::ACCEPT).is_some_and(|v| v == "application/json")
}

fn path(key: &Key) -> String {
    match key {
        Key::Code(code) => format!("/routines/claim/{code}"),
        Key::Id(id) => format!("/routines/claim/owner/{id}"),
    }
}

fn check_id(key: &Key) -> Result<()> {
    let hex = |id: &str| id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    match key {
        Key::Id(id) if !hex(id) => Err(Error::not_found("There is no such registration.")),
        _ => Ok(()),
    }
}

fn load(app: &SharedApp, key: &Key) -> Result<Registration> {
    let reg = app.store.with(|c| store::usable(app, c, key))?;
    // A block that was turned off since cannot take the token.
    reg.filter(|r| app.block(&r.block).is_ok_and(|b| b.cfg().kind == KIND_NAME)).ok_or_else(register::gone)
}

async fn show(app: &SharedApp, client: &Client, key: Key) -> Result<Response> {
    check_id(&key)?;
    let Some(who) = login::signed_in(app, client).await? else { return Ok(login::login_redirect(&path(&key))) };
    let reg = load(app, &key)?;
    Ok(page(app, StatusCode::OK, TITLE, &form(&reg, &login::csrf_token(app, &who.owner)?, None)))
}

const TITLE: &str = "Connect a Claude routine";

fn form(reg: &Registration, csrf: &str, error: Option<&str>) -> String {
    let mut html = error.map_or_else(String::new, |e| format!("<p class=\"error\" role=\"alert\">{}</p>", esc(e)));
    let project = match (&reg.project, reg.new_project.is_some()) {
        (Some(p), true) => format!("{} (new)", esc(p)),
        (Some(p), false) => esc(p),
        (None, _) => "none".into(),
    };
    html.push_str(&format!("<p>Routine: <strong>{}</strong><br>Project: {project}", esc(&reg.name)));
    if let Some(title) = &reg.title {
        html.push_str(&format!("<br>Claude Project: {}", esc(title)));
    }
    html.push_str(&format!("<br>Trigger: <code>{}</code></p>", esc(&reg.routine_id)));
    html.push_str(&format!(
        "<form method=\"post\" autocomplete=\"off\"><label for=\"token\">Token of the API trigger</label>\
         <input id=\"token\" name=\"token\" type=\"password\" autocomplete=\"off\" spellcheck=\"false\" required>\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button>Save</button></form>\
         <p class=\"note\">The token is stored encrypted and no agent sees it. This link works once and ends after \
         30 minutes.</p>"
    ));
    html
}

/// Who posted, for the audit log, and the CSRF token of a page to show again.
struct Poster {
    who: Caller,
    csrf: Option<String>,
}

/// The unrestricted owner key of a script, else the signed-in owner. `None` when the browser has to sign in first.
async fn poster(app: &SharedApp, client: &Client, fields: &BTreeMap<String, String>) -> Result<Option<Poster>> {
    if let Some(value) = client.headers.get(header::AUTHORIZATION) {
        guard::attempt_allowed(app, KEY_FAILURE, client.ip)?;
        let (scheme, key) = value.to_str().unwrap_or_default().split_once(' ').unwrap_or_default();
        if !scheme.eq_ignore_ascii_case("bearer") || !claims::is_owner_key(app, key.trim())? {
            guard::attempt_failed(app, KEY_FAILURE, client.ip);
            return Err(Error::new(403, "claim_owner_key", "That is not the unrestricted owner key."));
        }
        let who = Caller { client_id: "key:owner".into(), ..access::owner_session("owner") };
        return Ok(Some(Poster { who, csrf: None }));
    }
    let csrf = || Error::new(403, "csrf", "Open the link again and send the form from that page.");
    if !client.same_origin() {
        return Err(csrf());
    }
    let Some(session) = login::signed_in(app, client).await? else { return Ok(None) };
    if !login::csrf_ok(app, &session.owner, &client.headers, fields.get("csrf").map(String::as_str))? {
        return Err(csrf());
    }
    Ok(Some(Poster { who: session.owner.caller(), csrf: Some(login::csrf_token(app, &session.owner)?) }))
}

async fn submit(app: &SharedApp, client: &Client, key: Key, body: &[u8]) -> Result<Response> {
    check_id(&key)?;
    let (fields, json) = (login::form_fields(body), wants_json(client));
    let Some(Poster { who, csrf }) = poster(app, client, &fields).await? else {
        return match json {
            true => Err(Error::new(401, "signed_out", "Sign in, then open the link again.")),
            false => Ok(login::login_redirect(&path(&key))),
        };
    };
    let reg = load(app, &key)?;
    let refused = |e: &Error| {
        let entry = audit::Entry::by(&who, &reg.block, "routine_claim").outcome("refused", e.code);
        audit::record(app, entry.target(crate::blocks::routines::address(&reg.block, &reg.name)));
    };
    let token = fields.get("token").map_or("", |t| t.trim());
    if !valid_token(token) {
        let e = Error::new(400, "claim_input", TOKEN_HINT);
        refused(&e);
        return match csrf.filter(|_| !json) {
            Some(csrf) => Ok(page(app, StatusCode::BAD_REQUEST, TITLE, &form(&reg, &csrf, Some(&e.message)))),
            None => Err(e),
        };
    }
    let block = app.block(&reg.block)?.clone();
    register::finish(app, block.cfg(), &who, &reg, token).inspect_err(refused)?;
    if json {
        return Ok(no_store(StatusCode::OK, json!({"ok": true, "message": "Routine saved."})));
    }
    let text = format!(
        "<p>Routine saved. Agents can now reach it as <strong>{}</strong>.</p>\
         <p class=\"note\">You can close this page.</p>",
        esc(&reg.name)
    );
    Ok(page(app, StatusCode::OK, "Done", &text))
}

fn no_store(status: StatusCode, body: serde_json::Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn finish(app: &SharedApp, json: bool, done: Result<Response>) -> Response {
    let e = match done {
        Ok(response) => return response,
        Err(e) if e.status == 500 => return e.into_response(),
        Err(e) => e,
    };
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if json {
        let body = match e.code {
            "signed_out" | "csrf" => json!({"error": e.code}),
            code => json!({"error": code, "message": e.message}),
        };
        return no_store(status, body);
    }
    let title = if status == StatusCode::GONE { "This link cannot be used" } else { "Not saved" };
    page(app, status, title, &format!("<p>{}</p>", esc(&e.message)))
}
