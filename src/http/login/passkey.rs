//! Passkeys: WebAuthn registration (attestation `none`) and assertion checks for ES256 and RS256 keys.

use super::{
    AuthError, AuthResult, Client, Owner, PASSKEY_FAILURE, PASSKEY_OPTIONS, check_attempts, csrf_key, open_session,
    record_refusal, set_cookie, signed_in_response,
};
use crate::{Result, app::SharedApp, http::guard, util};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State as AppState},
    http::StatusCode,
    response::{AppendHeaders, IntoResponse},
};
use ciborium::Value as Cbor;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

const CHALLENGE_COOKIE: &str = "__Host-crabwire_wa";
const CHALLENGE_LIFE: f64 = 120.0;
const ES256: i64 = -7;
const RS256: i64 = -257;

// Authenticator data flags.
const USER_PRESENT: u8 = 0x01;
const USER_VERIFIED: u8 = 0x04;
const HAS_CREDENTIAL: u8 = 0x40;
const HAS_EXTENSIONS: u8 = 0x80;

/// Relying party for the address in use: the configured one, else its host name.
fn rp_id(app: &SharedApp, base: Option<&str>) -> Option<String> {
    let configured = app.cfg.str("auth.passkey_rp_id").map(str::to_string);
    configured.or_else(|| Url::parse(base?).ok()?.host_str().map(str::to_string))
}

/// Relying party of passkeys that were saved without one.
fn primary_rp_id(app: &SharedApp) -> Option<String> {
    rp_id(app, app.cfg.public_url().as_deref())
}

pub fn count(app: &SharedApp) -> Result<u64> {
    app.store.with(|c| Ok(c.query_row("SELECT count(*) FROM login_passkeys", [], |r| r.get(0))?))
}

/// Passkeys that work on the address in use.
pub fn usable(app: &SharedApp, client: &Client) -> Result<usize> {
    Ok(credentials(app, rp_id(app, client.base.as_deref()))?.len())
}

fn credentials(app: &SharedApp, rp_id: Option<String>) -> Result<Vec<String>> {
    app.store.with(|c| {
        let mut q = c.prepare("SELECT credential FROM login_passkeys WHERE coalesce(rp_id, ?2)=?1")?;
        let rows = q.query_map(params![rp_id, primary_rp_id(app)], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

pub async fn list(AppState(app): AppState<SharedApp>, _owner: Owner) -> AuthResult {
    let rows: Vec<Value> = app.store.with(|c| {
        let mut q = c.prepare("SELECT id, name, created_at, last_used_at FROM login_passkeys ORDER BY created_at")?;
        let rows = q.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "created_at": util::iso(r.get(2)?),
                "last_used_at": r.get::<_, Option<f64>>(3)?.map(util::iso),
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    Ok(Json(rows).into_response())
}

/// Deletes a passkey and ends the sessions it started, unless nothing else could sign the owner in.
pub async fn remove(AppState(app): AppState<SharedApp>, _owner: Owner, Path(id): Path<String>) -> AuthResult {
    let other_method = super::access_configured(&app) || super::oidc::configured(&app);
    app.store.tx(|tx| {
        let (found, total): (bool, u64) = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM login_passkeys WHERE id=?1), (SELECT count(*) FROM login_passkeys)",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !found {
            return Err(crate::Error::not_found("no such passkey"));
        }
        if total == 1 && !other_method {
            return Err(crate::Error::new(409, "last_method", "this is the only way to sign in"));
        }
        tx.execute("DELETE FROM login_passkeys WHERE id=?1", [&id])?;
        tx.execute("DELETE FROM login_sessions WHERE passkey=?1", [&id])?;
        Ok(())
    })?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

struct Challenge {
    value: String,
    rp_id: String,
}

/// Stores a challenge and answers with the options that carry it. `session` ties a registration to its session.
fn offer(app: &SharedApp, client: &Client, session: &str, options: impl FnOnce(&Challenge) -> Value) -> AuthResult {
    let Some(rp_id) = rp_id(app, client.base.as_deref()) else { return Err(AuthError::new(401, "passkey_failed")) };
    let challenge = Challenge { value: util::token(32), rp_id };
    let ticket = util::token(32);
    let now = util::now();
    app.store.tx(|tx| {
        tx.execute("DELETE FROM login_challenges WHERE expires_at<?1", [now])?;
        tx.execute(
            "INSERT INTO login_challenges (id, challenge, rp_id, session, expires_at) VALUES (?1,?2,?3,?4,?5)",
            params![util::sha256_hex(&ticket), challenge.value, challenge.rp_id, session, now + CHALLENGE_LIFE],
        )?;
        Ok(())
    })?;
    let cookie = AppendHeaders([set_cookie(CHALLENGE_COOKIE, &ticket, CHALLENGE_LIFE)]);
    Ok((cookie, Json(json!({"publicKey": options(&challenge)}))).into_response())
}

/// Takes the challenge of this browser out of the store, so that every attempt needs a new one.
fn take_challenge(app: &SharedApp, client: &Client, session: &str) -> Result<Option<Challenge>> {
    let Some(ticket) = client.cookie(CHALLENGE_COOKIE) else { return Ok(None) };
    let row: Option<(Challenge, String, f64)> = app.store.with(|c| {
        Ok(c.query_row(
            "DELETE FROM login_challenges WHERE id=?1 RETURNING challenge, rp_id, session, expires_at",
            [util::sha256_hex(ticket)],
            |r| Ok((Challenge { value: r.get(0)?, rp_id: r.get(1)? }, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
    })?;
    Ok(row.filter(|(_, owner, expires)| owner == session && util::now() <= *expires).map(|(c, ..)| c))
}

pub async fn login_options(AppState(app): AppState<SharedApp>, client: Client) -> AuthResult {
    client.require_same_origin(&app)?;
    check_attempts(&app, PASSKEY_OPTIONS, client.ip)?;
    guard::attempt_failed(&app, PASSKEY_OPTIONS, client.ip);
    offer(&app, &client, "", |c| {
        json!({
            "challenge": c.value,
            "timeout": (CHALLENGE_LIFE * 1000.0) as u64,
            "rpId": c.rp_id,
            "allowCredentials": [],
            "userVerification": "required",
        })
    })
}

pub async fn register_options(AppState(app): AppState<SharedApp>, owner: Owner, client: Client) -> AuthResult {
    let user = util::hmac_sha256(csrf_key(&app)?, b"passkey-user");
    let known = credentials(&app, rp_id(&app, client.base.as_deref()))?;
    let known: Vec<Value> = known.iter().map(|id| json!({"type": "public-key", "id": id})).collect();
    offer(&app, &client, &owner.label, |c| {
        json!({
            "rp": {"id": c.rp_id, "name": "crabwire"},
            "user": {"id": util::b64url(user), "name": "owner", "displayName": "Owner"},
            "challenge": c.value,
            "pubKeyCredParams": [{"type": "public-key", "alg": ES256}, {"type": "public-key", "alg": RS256}],
            "timeout": (CHALLENGE_LIFE * 1000.0) as u64,
            "excludeCredentials": known,
            "authenticatorSelection": {
                "residentKey": "required", "requireResidentKey": true, "userVerification": "required",
            },
            "attestation": "none",
        })
    })
}

fn failed(app: &SharedApp, client: &Client, why: &'static str) -> AuthError {
    record_refusal(app, client, "auth_failure", why);
    AuthError::new(401, "passkey_failed")
}

pub async fn register_verify(
    AppState(app): AppState<SharedApp>,
    owner: Owner,
    client: Client,
    body: Bytes,
) -> AuthResult {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let challenge = take_challenge(&app, &client, &owner.label)?;
    let new = challenge.and_then(|c| verify_registration(&body["credential"], &c, &client.origin()?).map(|n| (n, c)));
    let refused = || failed(&app, &client, "passkey_registration");
    let Some((new, challenge)) = new else { return Err(refused()) };
    let name = util::clip(body["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("Passkey"), 100);
    let id = format!("pk_{}", hex::encode(util::random_bytes::<8>()));
    let added = app.store.with(|c| {
        Ok(c.execute(
            "INSERT OR IGNORE INTO login_passkeys (id, credential, public_key, rp_id, name, sign_count, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![id, new.credential, new.public_key, challenge.rp_id, name, new.sign_count, util::now()],
        )?)
    })?;
    if added == 0 {
        return Err(refused());
    }
    let clear = AppendHeaders([set_cookie(CHALLENGE_COOKIE, "", 0.0)]);
    Ok((StatusCode::CREATED, clear, Json(json!({"id": id}))).into_response())
}

pub async fn login_verify(AppState(app): AppState<SharedApp>, client: Client, body: Bytes) -> AuthResult {
    client.require_same_origin(&app)?;
    check_attempts(&app, PASSKEY_FAILURE, client.ip)?;
    match login(&app, &client, &body)? {
        Some(token) => Ok(signed_in_response(&token, Some(CHALLENGE_COOKIE))),
        None => {
            guard::attempt_failed(&app, PASSKEY_FAILURE, client.ip);
            Err(failed(&app, &client, "passkey_login"))
        }
    }
}

/// Checks an assertion and opens a session. `None` means that something about it is wrong.
fn login(app: &SharedApp, client: &Client, body: &[u8]) -> Result<Option<String>> {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let credential = &body["credential"];
    let Some(challenge) = take_challenge(app, client, "")? else { return Ok(None) };
    let Some(credential_id) = credential_id(credential) else { return Ok(None) };
    let known: Option<(String, Vec<u8>)> = app.store.with(|c| {
        Ok(c.query_row(
            "SELECT id, public_key FROM login_passkeys WHERE credential=?1 AND coalesce(rp_id, ?3)=?2",
            params![credential_id, challenge.rp_id, primary_rp_id(app)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
    })?;
    let Some((id, public_key)) = known else { return Ok(None) };
    let origin = client.origin().unwrap_or_default();
    let Some(count) = verify_assertion(credential, &challenge, &origin, &public_key) else { return Ok(None) };
    app.store.tx(|tx| {
        // A counter that does not move forward means a copied authenticator; 0 means that it has no counter.
        let moved = tx.execute(
            "UPDATE login_passkeys SET sign_count=?2, last_used_at=?3
             WHERE id=?1 AND (sign_count<?2 OR (sign_count=0 AND ?2=0))",
            params![id, count, util::now()],
        )?;
        if moved == 0 { Ok(None) } else { open_session(tx, client, "passkey", Some(&id)).map(Some) }
    })
}

/// Credential id in canonical base64url.
fn credential_id(credential: &Value) -> Option<String> {
    (credential["type"] == "public-key").then_some(())?;
    let raw = util::b64url_decode(credential["rawId"].as_str().or(credential["id"].as_str())?)?;
    (!raw.is_empty() && raw.len() <= 1023).then(|| util::b64url(raw))
}

fn response_field(credential: &Value, name: &str) -> Option<Vec<u8>> {
    util::b64url_decode(credential["response"][name].as_str()?)
}

/// The raw client data, when it answers our challenge from our origin.
fn client_data(credential: &Value, kind: &str, challenge: &Challenge, origin: &str) -> Option<Vec<u8>> {
    let raw = response_field(credential, "clientDataJSON")?;
    let data: Value = serde_json::from_slice(&raw).ok()?;
    let ok = data["type"] == kind
        && util::ct_eq(data["challenge"].as_str()?, &challenge.value)
        && data["origin"] == origin
        && data["crossOrigin"] != true;
    ok.then_some(raw)
}

struct AuthData<'a> {
    flags: u8,
    sign_count: u32,
    rest: &'a [u8],
}

/// Reads authenticator data made for this relying party with the user present and verified.
fn auth_data<'a>(raw: &'a [u8], rp_id: &str) -> Option<AuthData<'a>> {
    let (rp_hash, rest) = raw.split_at_checked(32)?;
    let (head, rest) = rest.split_first_chunk::<5>()?;
    let data = AuthData { flags: head[0], sign_count: u32::from_be_bytes([head[1], head[2], head[3], head[4]]), rest };
    let need = USER_PRESENT | USER_VERIFIED;
    (rp_hash == Sha256::digest(rp_id).as_slice() && data.flags & need == need).then_some(data)
}

struct NewPasskey {
    credential: String,
    /// COSE key as the authenticator sent it.
    public_key: Vec<u8>,
    sign_count: u32,
}

/// The attestation statement is ignored: we ask for none, and it would only name the maker of the device.
fn verify_registration(credential: &Value, challenge: &Challenge, origin: &str) -> Option<NewPasskey> {
    client_data(credential, "webauthn.create", challenge, origin)?;
    let attestation = response_field(credential, "attestationObject")?;
    let attestation: Cbor = ciborium::from_reader(attestation.as_slice()).ok()?;
    let raw = map_get(&attestation, "authData")?.as_bytes()?;
    let data = auth_data(raw, &challenge.rp_id)?;
    (data.flags & HAS_CREDENTIAL != 0).then_some(())?;
    // AAGUID (16 bytes), length of the credential id, the id, the key, extensions.
    let (length, rest) = data.rest.get(16..)?.split_first_chunk::<2>()?;
    let (id, key) = rest.split_at_checked(u16::from_be_bytes(*length).into())?;
    let mut tail = key;
    let cose: Cbor = ciborium::from_reader(&mut tail).ok()?;
    let id = util::b64url(id);
    let whole = tail.is_empty() || data.flags & HAS_EXTENSIONS != 0;
    (whole && credential_id(credential)? == id).then_some(())?;
    PublicKey::parse(&cose)?;
    let public_key = key[..key.len() - tail.len()].to_vec();
    Some(NewPasskey { credential: id, public_key, sign_count: data.sign_count })
}

/// Returns the new signature counter.
fn verify_assertion(credential: &Value, challenge: &Challenge, origin: &str, public_key: &[u8]) -> Option<u32> {
    let client = client_data(credential, "webauthn.get", challenge, origin)?;
    let raw = response_field(credential, "authenticatorData")?;
    let data = auth_data(&raw, &challenge.rp_id)?;
    let signed = [raw.as_slice(), &Sha256::digest(client)].concat();
    let cose: Cbor = ciborium::from_reader(public_key).ok()?;
    PublicKey::parse(&cose)?.verify(&signed, &response_field(credential, "signature")?)?;
    Some(data.sign_count)
}

fn map_get(map: &Cbor, key: impl Into<Cbor>) -> Option<&Cbor> {
    let key = key.into();
    map.as_map()?.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

enum PublicKey<'a> {
    /// Uncompressed P-256 point.
    Es256(Vec<u8>),
    Rs256 {
        n: &'a [u8],
        e: &'a [u8],
    },
}

impl<'a> PublicKey<'a> {
    /// Reads a COSE key (RFC 9053): 1 is the key type, 3 the algorithm, negative labels hold its parameters.
    fn parse(cose: &'a Cbor) -> Option<Self> {
        let int = |label: i64| i64::try_from(map_get(cose, label)?.as_integer()?).ok();
        let bytes = |label: i64| map_get(cose, label)?.as_bytes().map(Vec::as_slice);
        match (int(1)?, int(3)?) {
            (2, ES256) => {
                let (x, y) = (bytes(-2)?, bytes(-3)?);
                (int(-1)? == 1 && x.len() == 32 && y.len() == 32).then(|| Self::Es256([&[4], x, y].concat()))
            }
            (3, RS256) => {
                let (n, e) = (bytes(-1)?, bytes(-2)?);
                (n.len() >= 256).then_some(Self::Rs256 { n, e })
            }
            _ => None,
        }
    }

    fn verify(&self, message: &[u8], signature: &[u8]) -> Option<()> {
        match self {
            Self::Es256(point) => {
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, point).verify(message, signature)
            }
            Self::Rs256 { n, e } => {
                RsaPublicKeyComponents { n, e }.verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, signature)
            }
        }
        .ok()
    }
}
