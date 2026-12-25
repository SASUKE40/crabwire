//! `/claim/{code}`: the page where the owner enters, approves or reads a value, and its scripted form.

use super::*;
use crate::http::{
    guard::{self, escape},
    login::Client,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use std::collections::BTreeMap;

/// A page with a form that posts back here.
fn page(app: &SharedApp, status: StatusCode, title: &str, body: &str) -> Response {
    guard::page(app, status, title, body, "'self'")
}

type Fields = BTreeMap<String, String>;

/// Shared with other checks of static keys, so guesses here count there too.
const KEY_FAILURE: &str = "bearer failure";

/// `/claim/{code}` pages and JSON.
pub fn routes() -> Router<SharedApp> {
    Router::new().route("/claim/{code}", get(show).post(submit))
}

/// What a page visitor must send to prove that they are the owner.
enum Proof {
    Csrf(String),
    OwnerKey,
}

async fn show(State(app): State<SharedApp>, client: Client, Path(code): Path<String>) -> Response {
    match view(&app, &client, &code).await {
        Ok(res) => res,
        Err(e) => refusal(&app, e, false),
    }
}

async fn view(app: &SharedApp, client: &Client, code: &str) -> Result<Response> {
    let proof = match login::signed_in(app, client).await? {
        Some(who) => Proof::Csrf(login::csrf_token(app, &who.owner)?),
        None if asks_for_key(app)? => Proof::OwnerKey,
        None => return Ok(login::login_redirect(&format!("/claim/{code}"))),
    };
    let link = app.store.with(|c| find(c, code))?.ok_or_else(unavailable)?;
    Ok(page(app, StatusCode::OK, &link.title, &form(&link, &proof, None)))
}

/// Without any way to sign in, the page takes the owner key itself.
fn asks_for_key(app: &SharedApp) -> Result<bool> {
    Ok(!login::has_method(app)? && owner_key(app).is_some())
}

fn unavailable() -> Error {
    Error::new(410, "claim_unavailable", "This link is unknown, used or expired. Ask for a new one.")
}

fn wrong_key() -> Error {
    Error::new(403, "claim_owner_key", "That is not the unrestricted owner key.")
}

fn form(link: &OpenLink, proof: &Proof, error: Option<&str>) -> String {
    let mut html = String::new();
    if let Some(error) = error {
        html.push_str(&format!("<p class=\"error\" role=\"alert\">{}</p>", escape(error)));
    }
    html.push_str("<form method=\"post\" autocomplete=\"off\">");
    let single = link.fields.len() == 1;
    for field in &link.fields {
        let name = if single { "token" } else { field.name.as_str() };
        html.push_str(&input(field, name));
    }
    match proof {
        Proof::Csrf(token) => html.push_str(&format!("<input type=\"hidden\" name=\"csrf\" value=\"{token}\">")),
        Proof::OwnerKey => html.push_str(
            "<label for=\"owner_key\">Owner key</label>\
             <input id=\"owner_key\" name=\"owner_key\" type=\"password\" autocomplete=\"off\" required>",
        ),
    }
    let (button, note) = if link.is(Kind::Approval) {
        ("Approve", "Approve only what you asked for.")
    } else if link.is(Kind::Reveal) {
        ("Show the value", "The value is shown once. Have the place ready where you want to paste it.")
    } else {
        ("Save", "The value is stored encrypted. The agent that sent you here does not see it.")
    };
    html.push_str(&format!(
        "<button>{button}</button></form><p class=\"note\">{note} This link works once and ends after 30 minutes.</p>"
    ));
    html
}

fn input(field: &Field, name: &str) -> String {
    let (name, label) = (escape(name), escape(&field.label));
    let labelled = |control: String| format!("<label for=\"{name}\">{label}</label>{control}");
    let line = |attributes: &str| {
        labelled(format!(
            "<input id=\"{name}\" name=\"{name}\" {attributes} autocomplete=\"off\" spellcheck=\"false\" required>"
        ))
    };
    match field.kind {
        Kind::Token => line("type=\"password\""),
        Kind::WebhookSecret | Kind::WebhookKey => line("type=\"password\" minlength=\"16\""),
        Kind::Id => line("type=\"text\" inputmode=\"numeric\" pattern=\"\\s*[0-9]+\\s*\""),
        Kind::Url | Kind::PrivateUrl => line("type=\"url\""),
        Kind::Pem | Kind::Json => labelled(format!(
            "<textarea id=\"{name}\" name=\"{name}\" autocomplete=\"off\" spellcheck=\"false\" required></textarea>"
        )),
        Kind::Approval => format!("<p>{label}</p><input type=\"hidden\" name=\"{name}\" value=\"approve\">"),
        Kind::Reveal => format!("<p>{label}</p>"),
    }
}

/// Renders a failure as JSON for scripts, else as a page.
fn refusal(app: &SharedApp, e: Error, json: bool) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        return e.into_response();
    }
    if json {
        let body = match e.code {
            "signed_out" | "csrf" => json!({"error": e.code}),
            code => json!({"error": code, "message": e.message}),
        };
        return (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response();
    }
    let title = match e.code {
        "claim_unavailable" => "This link cannot be used",
        "claim_input" => "Check the value",
        "slow_down" => "Too many tries",
        _ => "Not allowed",
    };
    page(app, status, title, &format!("<p>{}</p>", escape(&e.message)))
}

async fn submit(State(app): State<SharedApp>, client: Client, Path(code): Path<String>, body: Bytes) -> Response {
    let json = client.headers.get(header::ACCEPT).is_some_and(|v| v == "application/json");
    let fields = read_fields(&client.headers, &body);
    match save(&app, &client, &code, &fields, json).await {
        Ok(res) => res,
        Err(e) => refusal(&app, e, json),
    }
}

fn read_fields(headers: &HeaderMap, body: &[u8]) -> Fields {
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !kind.starts_with("application/json") {
        return login::form_fields(body);
    }
    let Ok(Value::Object(members)) = serde_json::from_slice(body) else { return Fields::new() };
    members.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_string()))).collect()
}

/// Checks that the owner sent this. Returns their label for the audit log and how a form shown again proves it.
async fn authorize(app: &SharedApp, client: &Client, fields: &Fields) -> Result<(String, Proof)> {
    let check_key = |given: &str| {
        guard::attempt_allowed(app, KEY_FAILURE, client.ip)
            .map_err(|_| Error::new(429, "slow_down", "Too many wrong keys. Try again in ten minutes."))?;
        if is_owner_key(app, given)? {
            return Ok(("key:owner".to_string(), Proof::OwnerKey));
        }
        guard::attempt_failed(app, KEY_FAILURE, client.ip);
        Err(wrong_key())
    };
    // Other schemes belong to a proxy in front of crabwire.
    let header = client.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()?.split_once(' '));
    if let Some((_, key)) = header.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")) {
        return check_key(key.trim());
    }
    let csrf = || Error::new(403, "csrf", "Open the link again and send the form from that page.");
    if !client.same_origin() {
        return Err(csrf());
    }
    if let Some(who) = login::signed_in(app, client).await? {
        let sent = fields.get("csrf").map(String::as_str);
        if !login::csrf_ok(app, &who.owner, &client.headers, sent)? {
            return Err(csrf());
        }
        let proof = Proof::Csrf(login::csrf_token(app, &who.owner)?);
        return Ok((format!("admin:{}", who.owner.label), proof));
    }
    if asks_for_key(app)? {
        return check_key(fields.get("owner_key").map_or("", |k| k.trim()));
    }
    Err(Error::new(401, "signed_out", "Sign in, then open the link again."))
}

async fn save(app: &SharedApp, client: &Client, code: &str, fields: &Fields, json: bool) -> Result<Response> {
    let (who, proof) = authorize(app, client, fields).await?;
    let link = app.store.with(|c| find(c, code))?.ok_or_else(unavailable)?;
    if link.is(Kind::Reveal) {
        return reveal(app, &who, code, &link, json).await;
    }
    let values = match accept(app, &link, fields).await {
        Ok(values) => values,
        Err(e) => {
            record(app, &who, "token_claim", &link, "refused", e.code);
            if json || e.code != "claim_input" {
                return Err(e);
            }
            let body = form(&link, &proof, Some(&e.message));
            return Ok(page(app, StatusCode::BAD_REQUEST, &link.title, &body));
        }
    };
    if !redeem(app, code, &link, &values)? {
        return Err(unavailable());
    }
    if !values.is_empty() {
        saved(app);
    }
    let finished = call_owner(app, &link, "__claimed", Map::new()).await;
    let message = match finished {
        Err(e) if !link.stores() => {
            reopen(app, &link)?;
            record(app, &who, "token_claim", &link, "failed", e.code);
            return Err(input_error(&e, &values));
        }
        Err(e) => format!("Saved, but the next step failed: {}", input_error(&e, &values).message),
        Ok(_) if link.stores() => "Saved.".to_string(),
        Ok(_) => "Approved.".to_string(),
    };
    record(app, &who, "token_claim", &link, "ok", "");
    if json {
        let body = Json(json!({"ok": true, "message": message}));
        return Ok(([(header::CACHE_CONTROL, "no-store")], body).into_response());
    }
    let body = format!("<p>{}</p><p class=\"note\">You can close this page.</p>", escape(&message));
    Ok(page(app, StatusCode::OK, "Done", &body))
}

/// Validates every field, then lets the owner of the claim test the values. Nothing is stored yet.
async fn accept(app: &SharedApp, link: &OpenLink, fields: &Fields) -> Result<Vec<(String, String)>> {
    let single = link.fields.len() == 1;
    let mut values = vec![];
    for field in &link.fields {
        let raw = fields.get("token").filter(|_| single).or_else(|| fields.get(&field.name));
        let value = rules::check(field.kind, raw.map_or("", String::as_str)).map_err(|e| {
            if single { e } else { Error::new(e.status, e.code, format!("{}: {}", field.label, e.message)) }
        })?;
        if field.kind.stores() {
            values.push((field.name.clone(), value));
        }
    }
    if !values.is_empty() {
        let given: Map<String, Value> = values.iter().map(|(n, v)| (n.clone(), v.clone().into())).collect();
        let args = Map::from_iter([("values".to_string(), Value::Object(given))]);
        call_owner(app, link, "__check_claim", args).await.map_err(|e| input_error(&e, &values))?;
    }
    Ok(values)
}

/// The reason a handler gave, unless it is internal or repeats a value.
pub(super) fn input_error(e: &Error, values: &[(String, String)]) -> Error {
    let leaks = values.iter().any(|(_, value)| e.message.contains(value.as_str()));
    let message = if e.status == 500 || leaks { "The value could not be checked. Try again." } else { &e.message };
    Error::new(400, "claim_input", message)
}

async fn reveal(app: &SharedApp, who: &str, code: &str, link: &OpenLink, json: bool) -> Result<Response> {
    if json {
        return Err(Error::new(400, "claim_input", "Open this link in a browser to see the value."));
    }
    let mut body = String::new();
    for field in &link.fields {
        let value = internal_secret(app, &field.name).ok_or_else(unavailable)?;
        body.push_str(&format!("<p>{}</p><pre><code>{}</code></pre>", escape(&field.label), escape(&value)));
    }
    if !redeem(app, code, link, &[])? {
        return Err(unavailable());
    }
    record(app, who, "secret_reveal", link, "ok", "");
    if let Err(e) = call_owner(app, link, "__claimed", Map::new()).await {
        tracing::warn!(owner = link.then.owner, "follow-up of a shown secret failed: {}", e.code);
    }
    body.push_str("<p class=\"note\">Copy it now. This page cannot show it again.</p>");
    Ok(page(app, StatusCode::OK, &link.title, &body))
}

fn record(app: &SharedApp, who: &str, action: &str, link: &OpenLink, outcome: &str, detail: &str) {
    let owner = &link.then.owner;
    let entry = audit::Entry {
        origin: "console".into(),
        source: "owner".into(),
        client: who.into(),
        destination: if owner.is_empty() { "core".into() } else { owner.clone() },
        action: action.into(),
        target: link.names().join(", "),
        title: link.title.clone(),
        ..Default::default()
    };
    audit::record(app, entry.outcome(outcome, detail));
}
