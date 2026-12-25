//! `/token` and `/revoke`: client authentication, code exchange, refresh rotation with replay detection.

use super::{
    SCOPE, accepted_audience, access_ttl,
    clients::{self, Client},
    known_resource, normal_resource, refresh_ttl, refused,
};
use crate::{
    Error, Result,
    app::SharedApp,
    bus::Event,
    http::guard::{ClientIp, Form, PublicUrl, reply},
    util,
};
use axum::{
    Extension,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// A client may repeat a refresh this long after it succeeded without losing its grant.
const REPLAY_GRACE: f64 = 60.0;
/// Expired rows stay this long, so that a late reuse is still recognised.
const KEEP_EXPIRED: f64 = 86_400.0;

fn invalid_grant(text: &str) -> Error {
    Error::new(400, "invalid_grant", text)
}

/// What a code or refresh token stands for.
struct Grant {
    client_id: String,
    agent: String,
    resource: String,
}

pub async fn token(
    State(app): State<SharedApp>,
    PublicUrl(_): PublicUrl,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match exchange(&app, &headers, &body).await {
        Ok(answer) => ([(header::PRAGMA, "no-cache")], reply(200, answer)).into_response(),
        Err(e) => challenge(refused(&app, ip, "/token", e)),
    }
}

pub async fn revoke(
    State(app): State<SharedApp>,
    PublicUrl(_): PublicUrl,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let done = || {
        let form = fields(&headers, &body)?;
        let claim = Claim::read(&headers, &form)?;
        // A client that holds tokens is stored, so nobody's document has to be fetched here.
        let client = claim.prove(clients::stored(&app, &claim.id)?, &form)?;
        let agents = app.store.tx(|tx| {
            let sql = "SELECT family FROM oauth_tokens WHERE hash=?1 AND client_id=?2";
            let hash = util::sha256_hex(form.get("token"));
            let family: Option<String> = tx.query_row(sql, params![hash, client.id], |r| r.get(0)).optional()?;
            family.map_or(Ok(vec![]), |family| delete_grants(tx, "family", &family))
        })?;
        announce(&app, &agents);
        Ok(())
    };
    match done() {
        Ok(()) => (StatusCode::OK, [(header::CACHE_CONTROL, "no-store")]).into_response(),
        Err(e) => challenge(refused(&app, ip, "/revoke", e)),
    }
}

fn challenge(mut res: Response) -> Response {
    if res.status() == StatusCode::UNAUTHORIZED {
        res.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Basic"));
    }
    res
}

/// The parameters of a form or JSON body.
fn fields(headers: &HeaderMap, body: &[u8]) -> Result<Form> {
    let kind = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !kind.to_ascii_lowercase().contains("json") {
        return Ok(Form::parse(body));
    }
    let object: Map<String, Value> =
        serde_json::from_slice(body).map_err(|_| Error::invalid("Send the parameters as a form or a JSON object."))?;
    Ok(Form(object.into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_string()))).collect()))
}

// ---- Client authentication ----

/// Who a request says it comes from.
struct Claim {
    id: String,
    /// Secret of an HTTP Basic header.
    basic: Option<String>,
}

impl Claim {
    fn read(headers: &HeaderMap, form: &Form) -> Result<Self> {
        let in_body = form.find("client_id").filter(|id| !id.is_empty());
        let Some(value) = headers.get(header::AUTHORIZATION) else {
            return Ok(Self { id: in_body.ok_or_else(unknown_client)?.into(), basic: None });
        };
        let (id, secret) = basic_credentials(value.to_str().unwrap_or_default()).ok_or_else(unknown_client)?;
        if in_body.is_some_and(|other| other != id) {
            return Err(unknown_client());
        }
        Ok(Self { id, basic: Some(secret) })
    }

    /// The client with this id, if the request holds its credentials.
    fn prove(&self, client: Option<Client>, form: &Form) -> Result<Client> {
        let client = client.ok_or_else(unknown_client)?;
        let secret = match client.auth_method.as_str() {
            "none" => return Ok(client),
            "client_secret_basic" => self.basic.as_deref(),
            _ if self.basic.is_some() => None,
            _ => form.find("client_secret"),
        };
        let matches = secret.zip(client.secret_hash.as_ref()).is_some_and(|(s, h)| util::ct_eq(util::sha256_hex(s), h));
        if matches { Ok(client) } else { Err(unknown_client()) }
    }
}

fn unknown_client() -> Error {
    Error::new(401, "invalid_client", "Unknown client, or its credentials are wrong.")
}

/// Id and secret of an HTTP Basic header, both form-decoded.
fn basic_credentials(value: &str) -> Option<(String, String)> {
    let (scheme, encoded) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let raw = String::from_utf8(util::b64_decode(encoded)?).ok()?;
    let (id, secret) = raw.split_once(':')?;
    let decode = |text: &str| -> Option<String> {
        let text = text.replace('+', " ");
        Some(percent_encoding::percent_decode_str(&text).decode_utf8().ok()?.into_owned())
    };
    Some((decode(id)?, decode(secret)?))
}

// ---- Grants ----

async fn exchange(app: &SharedApp, headers: &HeaderMap, body: &[u8]) -> Result<Value> {
    let form = fields(headers, body)?;
    let claim = Claim::read(headers, &form)?;
    let client = claim.prove(clients::resolve(app, &claim.id).await?, &form)?;
    match form.get("grant_type") {
        "authorization_code" => exchange_code(app, &client, &form),
        "refresh_token" => refresh(app, &client, &form),
        _ => Err(Error::new(400, "unsupported_grant_type", "Use authorization_code or refresh_token.")),
    }
}

fn exchange_code(app: &SharedApp, client: &Client, form: &Form) -> Result<Value> {
    static VERIFIER: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9._~-]{43,128}$").unwrap());
    let hash = util::sha256_hex(form.get("code"));
    // Any attempt uses the code up, so it cannot be tried with several verifiers.
    let row = app.store.with(|c| {
        Ok(c.query_row(
            "DELETE FROM oauth_codes WHERE hash=?1
             RETURNING client_id, agent, resource, redirect_uri, challenge, expires_at",
            [hash],
            |r| {
                let grant = Grant { client_id: r.get(0)?, agent: r.get(1)?, resource: r.get(2)? };
                Ok((grant, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, f64>(5)?))
            },
        )
        .optional()?)
    })?;
    let bad = || invalid_grant("The code is unknown, used or expired. Start the sign-in again.");
    let (grant, redirect_uri, challenge, expires_at) = row.ok_or_else(bad)?;
    if grant.client_id != client.id || util::now() > expires_at || known_resource(app, &grant.resource).is_none() {
        return Err(bad());
    }
    if form.find("redirect_uri").is_some_and(|uri| uri != redirect_uri) {
        return Err(invalid_grant("redirect_uri differs from the one that was authorized."));
    }
    let verifier = form.get("code_verifier");
    if !VERIFIER.is_match(verifier) || !util::ct_eq(util::b64url(Sha256::digest(verifier)), challenge) {
        return Err(invalid_grant("code_verifier does not fit the code challenge."));
    }
    check_target(form, &[&grant.resource])?;
    app.store.tx(|tx| issue(app, tx, &grant, &util::token(16)))
}

fn refresh(app: &SharedApp, client: &Client, form: &Form) -> Result<Value> {
    let hash = util::sha256_hex(form.get("refresh_token"));
    let bad = || invalid_grant("The refresh token is unknown, used or expired. Sign in again.");
    let now = util::now();
    let row = app.store.with(|c| {
        Ok(c.query_row(
            "SELECT client_id, agent, resource, family, expires_at, retired_at FROM oauth_tokens
             WHERE hash=?1 AND kind='refresh' AND client_id=?2",
            params![hash, client.id],
            |r| {
                let grant = Grant { client_id: r.get(0)?, agent: r.get(1)?, resource: r.get(2)? };
                Ok((grant, r.get::<_, String>(3)?, r.get::<_, f64>(4)?, r.get::<_, Option<f64>>(5)?))
            },
        )
        .optional()?)
    })?;
    let (old, family, expires_at, retired_at) = row.ok_or_else(bad)?;
    if let Some(retired_at) = retired_at {
        if now - retired_at > REPLAY_GRACE {
            // Somebody holds a copy: end the grant for both.
            let agents = app.store.tx(|tx| delete_grants(tx, "family", &family))?;
            announce(app, &agents);
        }
        return Err(bad());
    }
    if now > expires_at || !accepted_audience(app, &old.resource)? {
        return Err(bad());
    }
    let resource =
        known_resource(app, &old.resource).or_else(|| app.cfg.public_url().map(|base| super::resource(&base)));
    let resource = resource.ok_or_else(bad)?;
    check_target(form, &[&resource, &old.resource])?;
    app.store.tx(|tx| {
        let sql = "UPDATE oauth_tokens SET retired_at=?2 WHERE hash=?1 AND retired_at IS NULL";
        if tx.execute(sql, params![hash, now])? == 0 {
            return Err(bad());
        }
        issue(app, tx, &Grant { resource, ..old }, &family)
    })
}

fn check_target(form: &Form, accepted: &[&str]) -> Result<()> {
    match form.find("resource") {
        Some(asked) if !accepted.contains(&normal_resource(asked).as_str()) => {
            Err(Error::new(400, "invalid_target", "resource differs from the one this grant is for."))
        }
        _ => Ok(()),
    }
}

/// Stores a new token pair and returns the answer for the client.
fn issue(app: &SharedApp, c: &Connection, grant: &Grant, family: &str) -> Result<Value> {
    let (access, refresh, now) = (util::token(32), util::token(48), util::now());
    c.execute("DELETE FROM oauth_tokens WHERE expires_at<?1", [now - KEEP_EXPIRED])?;
    c.execute("DELETE FROM oauth_codes WHERE expires_at<?1", [now])?;
    c.execute("UPDATE oauth_clients SET used_at=?2 WHERE id=?1", params![grant.client_id, now])?;
    let ttl = access_ttl(app);
    for (kind, token, ttl) in [("access", &access, ttl), ("refresh", &refresh, refresh_ttl(app))] {
        c.execute(
            "INSERT INTO oauth_tokens (hash, kind, family, client_id, agent, resource, created_at, expires_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                util::sha256_hex(token),
                kind,
                family,
                grant.client_id,
                grant.agent,
                grant.resource,
                now,
                now + ttl
            ],
        )?;
    }
    Ok(json!({
        "access_token": access, "token_type": "Bearer", "expires_in": ttl as u64, "refresh_token": refresh,
        "scope": SCOPE,
    }))
}

/// Deletes every token whose `column` (`family` or `client_id`) has this value; returns the agents that lost one.
pub fn delete_grants(c: &Connection, column: &'static str, value: &str) -> Result<Vec<String>> {
    let mut q = c.prepare(&format!("DELETE FROM oauth_tokens WHERE {column}=?1 RETURNING agent"))?;
    let mut agents = q.query_map([value], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    agents.sort();
    agents.dedup();
    Ok(agents)
}

/// Tells open streams that credentials of these agents ended.
pub fn announce(app: &SharedApp, agents: &[String]) {
    for agent in agents {
        app.bus.emit(Event::Access { agent: agent.clone() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_header_is_form_decoded() {
        let header = |text: &str| format!("bAsIc {}", util::b64(text));
        let (id, secret) = basic_credentials(&header("my%3Aclient:p%25w+d%2B")).unwrap();
        assert_eq!((id.as_str(), secret.as_str()), ("my:client", "p%w d+"));
        assert!(basic_credentials("Bearer x").is_none());
        assert!(basic_credentials(&header("no-colon")).is_none());
        assert!(basic_credentials("Basic ???").is_none());
    }
}
