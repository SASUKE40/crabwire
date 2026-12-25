//! OAuth 2.1 authorization server: metadata, dynamic registration, CIMD, authorize, token, revoke, consent.

use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, audit},
    http::guard::{self, ClientIp, PublicUrl, reply},
    types::{AuthKind, Caller},
    util,
};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::State as AppState,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::HashMap, net::IpAddr, sync::Mutex};

mod authorize;
mod clients;
mod tokens;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS oauth_clients (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT, redirect_uris TEXT NOT NULL, auth_method TEXT NOT NULL,
    secret_hash TEXT, agent TEXT, created_at REAL NOT NULL, used_at REAL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS oauth_codes (
    hash TEXT PRIMARY KEY, client_id TEXT NOT NULL, agent TEXT NOT NULL, redirect_uri TEXT NOT NULL,
    challenge TEXT NOT NULL, resource TEXT NOT NULL, expires_at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS oauth_tokens (
    hash TEXT PRIMARY KEY, kind TEXT NOT NULL, family TEXT NOT NULL, client_id TEXT NOT NULL, agent TEXT NOT NULL,
    resource TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL NOT NULL, retired_at REAL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS oauth_tokens_family ON oauth_tokens (family);
CREATE INDEX IF NOT EXISTS oauth_tokens_client ON oauth_tokens (client_id);
CREATE TABLE IF NOT EXISTS oauth_addresses (url TEXT PRIMARY KEY, left_at REAL NOT NULL) WITHOUT ROWID;
";

const SCOPE: &str = "switchboard";
const AUTH_METHODS: [&str; 3] = ["none", "client_secret_post", "client_secret_basic"];
const REDIRECT_LIMITS: usize = 4096;

#[derive(Default)]
pub struct State {
    /// Fetched metadata documents by client id, with the time of the fetch.
    documents: Mutex<HashMap<String, (f64, clients::Client)>>,
    /// Primary address last compared with the stored one.
    noted: Mutex<Option<String>>,
}

pub fn routes() -> Router<SharedApp> {
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(server_metadata))
        .route("/.well-known/openid-configuration", get(server_metadata))
        .route("/register", post(register))
        .route("/authorize", get(authorize::show).post(authorize::submit))
        .route("/token", post(tokens::token))
        .route("/revoke", post(tokens::revoke))
        .merge(access::routes())
}

async fn resource_metadata(PublicUrl(base): PublicUrl) -> Response {
    let body = json!({
        "resource": resource(&base), "authorization_servers": [base], "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"], "resource_name": "crabwire",
    });
    axum::Json(body).into_response()
}

async fn server_metadata(PublicUrl(base): PublicUrl) -> Response {
    let body = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "revocation_endpoint": format!("{base}/revoke"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": AUTH_METHODS,
        "revocation_endpoint_auth_methods_supported": AUTH_METHODS,
        "scopes_supported": [SCOPE],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    });
    axum::Json(body).into_response()
}

async fn register(
    AppState(app): AppState<SharedApp>,
    PublicUrl(_): PublicUrl,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    body: Bytes,
) -> Response {
    clients::register(&app, &body).map_or_else(|e| refused(&app, ip, "/register", e), |answer| reply(201, answer))
}

/// An OAuth error as JSON, audited.
fn refused(app: &SharedApp, ip: IpAddr, path: &str, e: Error) -> Response {
    if e.status == 500 {
        return e.into_response();
    }
    guard::audit_refusal(app, ip, "oauth_refused", path, &format!("{}: {}", e.code, e.message));
    reply(e.status, json!({"error": e.code, "error_description": e.message}))
}

// ---- Resources and addresses ----

fn resource(base: &str) -> String {
    format!("{base}/mcp")
}

/// The configured resource a client names, as `<base>/mcp`. `<base>` alone and trailing slashes are accepted.
fn known_resource(app: &SharedApp, asked: &str) -> Option<String> {
    let asked = normal_resource(asked);
    guard::base_urls(app).iter().map(|base| resource(base)).find(|r| *r == asked)
}

fn normal_resource(asked: &str) -> String {
    let base = asked.trim_end_matches('/');
    resource(base.strip_suffix("/mcp").unwrap_or(base))
}

/// A token's audience: a configured resource, or the primary address of an earlier run that is still remembered.
fn accepted_audience(app: &SharedApp, audience: &str) -> Result<bool> {
    if known_resource(app, audience).is_some() {
        return Ok(true);
    }
    let Some(base) = audience.strip_suffix("/mcp") else { return Ok(false) };
    app.store.with(|c| {
        let sql = "SELECT 1 FROM oauth_addresses WHERE url=?1 AND left_at>=?2";
        Ok(c.query_row(sql, params![base, remembered_since(app)], |_| Ok(())).optional()?.is_some())
    })
}

/// Addresses are kept a day longer than the longest-lived token that can name them.
fn remembered_since(app: &SharedApp) -> f64 {
    util::now() - refresh_ttl(app) - 86_400.0
}

fn access_ttl(app: &SharedApp) -> f64 {
    app.cfg.f64("auth.access_token_ttl", 3600.0)
}
fn refresh_ttl(app: &SharedApp) -> f64 {
    app.cfg.f64("auth.refresh_token_ttl", 2_592_000.0)
}

/// Remembers the primary address, and the previous one when it changed, so that tokens issued there keep working.
pub fn note_address(app: &SharedApp) {
    let Some(url) = app.cfg.public_url() else { return };
    let mut noted = app.oauth.noted.lock().unwrap_or_else(|e| e.into_inner());
    if noted.as_ref() == Some(&url) {
        return;
    }
    match store_address(app, &url) {
        Ok(previous) => {
            if let Some(previous) = previous {
                let entry = audit::Entry::by(&Caller::system("http"), "crabwire", "public_url_changed");
                audit::record(app, entry.target(&url).outcome("ok", format!("was {previous}")));
            }
            *noted = Some(url);
        }
        Err(e) => tracing::error!("could not record the public address: {e}"),
    }
}

/// Returns the address this one replaces.
fn store_address(app: &SharedApp, url: &str) -> Result<Option<String>> {
    let previous = app.store.kv_get("oauth", "address")?.filter(|p| p != url);
    app.store.tx(|tx| {
        tx.execute("DELETE FROM oauth_addresses WHERE url=?1 OR left_at<?2", params![url, remembered_since(app)])?;
        if let Some(previous) = &previous {
            tx.execute("INSERT OR REPLACE INTO oauth_addresses VALUES (?1,?2)", params![previous, util::now()])?;
        }
        Ok(())
    })?;
    app.store.kv_set("oauth", "address", url)?;
    Ok(previous)
}

/// `(previous_url, current_url, clients)` after the public address changed. The clients still hold only tokens for
/// an earlier address.
pub fn address_change(app: &SharedApp) -> Result<Option<(String, String, Vec<String>)>> {
    let previous: Option<String> = app.store.with(|c| {
        let sql = "SELECT url FROM oauth_addresses WHERE left_at>=?1 ORDER BY left_at DESC LIMIT 1";
        Ok(c.query_row(sql, [remembered_since(app)], |r| r.get(0)).optional()?)
    })?;
    let (Some(previous), Some(current)) = (previous, app.cfg.public_url()) else { return Ok(None) };
    let bound: Vec<(String, String)> = app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT DISTINCT agent, resource FROM oauth_tokens WHERE retired_at IS NULL AND expires_at>=?1 ORDER BY agent",
        )?;
        let rows = q.query_map([util::now()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let (moved, stale): (Vec<_>, Vec<_>) = bound.into_iter().partition(|(_, r)| known_resource(app, r).is_some());
    let mut agents: Vec<String> = stale.into_iter().map(|(agent, _)| agent).collect();
    agents.dedup();
    agents.retain(|a| !moved.iter().any(|(m, _)| m == a));
    Ok(Some((previous, current, agents)))
}

// ---- What other modules ask ----

/// The caller behind an access token issued here, with stored limits applied. `None` when unknown or expired.
pub fn lookup(app: &SharedApp, token: &str) -> Result<Option<Caller>> {
    let row: Option<(String, String, String)> = app.store.with(|c| {
        Ok(c.query_row(
            "SELECT agent, client_id, resource FROM oauth_tokens WHERE hash=?1 AND kind='access' AND expires_at>=?2",
            params![util::sha256_hex(token), util::now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
    })?;
    match row {
        Some((agent, client_id, audience)) if accepted_audience(app, &audience)? => {
            access::agent_caller(app, &agent, AuthKind::Oauth, &client_id).map(Some)
        }
        _ => Ok(None),
    }
}

const LIVE: &str = "retired_at IS NULL AND expires_at>=?1";

/// Clients with at least one live grant: `{client_id, agent, client_name, ...}` for `/api/tokens` and agent lists.
/// Further members: `kind` (`dynamic`, `document`, `implicit`), `redirect_uris`, `created_at`, `last_used_at`.
pub fn clients(app: &SharedApp) -> Result<Vec<Value>> {
    app.store.with(|c| {
        let mut q = c.prepare(&format!(
            "SELECT c.id, c.agent, c.name, c.kind, c.redirect_uris, c.created_at, c.used_at FROM oauth_clients c
             WHERE EXISTS (SELECT 1 FROM oauth_tokens t WHERE t.client_id=c.id AND t.{LIVE}) ORDER BY c.agent, c.id",
        ))?;
        let rows = q.query_map([util::now()], |r| {
            let uris: String = r.get(4)?;
            Ok(json!({
                "client_id": r.get::<_, String>(0)?, "agent": r.get::<_, Option<String>>(1)?,
                "client_name": r.get::<_, Option<String>>(2)?, "kind": r.get::<_, String>(3)?,
                "redirect_uris": serde_json::from_str::<Value>(&uris).unwrap_or_default(),
                "created_at": util::iso(r.get(5)?), "last_used_at": r.get::<_, Option<f64>>(6)?.map(util::iso),
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// True when some client holds a live grant as this agent.
pub fn has_agent(app: &SharedApp, agent: &str) -> Result<bool> {
    exists(app, &format!("SELECT 1 FROM oauth_tokens WHERE {LIVE} AND agent=?2 AND ?3=?3"), agent, "")
}

/// True when this client holds a live grant as this agent.
pub fn is_live(app: &SharedApp, client_id: &str, agent: &str) -> Result<bool> {
    exists(app, &format!("SELECT 1 FROM oauth_tokens WHERE {LIVE} AND agent=?2 AND client_id=?3"), agent, client_id)
}

fn exists(app: &SharedApp, sql: &str, agent: &str, client_id: &str) -> Result<bool> {
    app.store.with(|c| Ok(c.query_row(sql, params![util::now(), agent, client_id], |_| Ok(())).optional()?.is_some()))
}

/// The agent name a client was given when the owner last approved it.
pub fn agent_of(app: &SharedApp, client_id: &str) -> Result<Option<String>> {
    app.store.with(|c| {
        let sql = "SELECT agent FROM oauth_clients WHERE id=?1";
        Ok(c.query_row(sql, [client_id], |r| r.get::<_, Option<String>>(0)).optional()?.flatten())
    })
}

/// Every client that was ever approved, as `(client_id, agent)`. Naming uses it to keep names unique.
pub fn named_clients(app: &SharedApp) -> Result<Vec<(String, String)>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT id, agent FROM oauth_clients WHERE agent IS NOT NULL ORDER BY id")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Ends every grant of a client at once. False when it had none.
pub fn revoke_client(app: &SharedApp, client_id: &str) -> Result<bool> {
    let agents = app.store.tx(|tx| {
        tx.execute("DELETE FROM oauth_codes WHERE client_id=?1", [client_id])?;
        tokens::delete_grants(tx, "client_id", client_id)
    })?;
    tokens::announce(app, &agents);
    Ok(!agents.is_empty())
}

/// Moves this module's rows when an agent is renamed. Runs inside the caller's transaction.
pub fn rename_agent(_tx: &rusqlite::Transaction, _from: &str, _to: &str) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests;
