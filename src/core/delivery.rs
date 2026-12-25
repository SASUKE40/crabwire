//! Outbound webhook signing keys (Ed25519 v1a), the delivery log behind `event_get`/`event_verify`, and signed POSTs.

use super::{access, audit};
use crate::{Error, Result, app::SharedApp, net, types::*, util};
use axum::{
    Json, Router,
    extract::State as Shared,
    http::{HeaderMap, header},
    response::IntoResponse,
    routing::get,
};
use chrono::{DateTime, NaiveDateTime};
use ed25519_dalek::{Signer, SigningKey};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use url::{Host, Url};

/// Tables of this module; idempotent.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS webhook_keys (
    kid TEXT PRIMARY KEY, public BLOB NOT NULL,
    sealed BLOB,                    -- private seed; removed at rotation
    created_at INTEGER NOT NULL,
    not_after INTEGER               -- null for the current key
);
CREATE UNIQUE INDEX IF NOT EXISTS webhook_keys_current ON webhook_keys((1)) WHERE not_after IS NULL;
CREATE TABLE IF NOT EXISTS delivery_log (
    webhook_id TEXT PRIMARY KEY, kind TEXT NOT NULL, agent TEXT, trust TEXT NOT NULL,
    body BLOB, body_sha256 TEXT NOT NULL, sent_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS delivery_log_sent ON delivery_log(sent_at);
";

pub const TOOLS: &[&str] = &["event_get", "event_verify", "webhook_keys"];

const FRESH: f64 = 300.0;
const VERIFY_LIMIT: usize = 120;
const VERIFY_WINDOW: Duration = Duration::from_secs(60);
const MAX_OVERLAP: i64 = 2_592_000;

#[derive(Default)]
pub struct State {
    /// Recent `event_verify` calls by agent.
    verifies: Mutex<HashMap<String, VecDeque<Instant>>>,
}

/// Starts the expiry of logged deliveries and the delivery of MCP events.
pub fn start(app: &SharedApp) {
    let weak = Arc::downgrade(app);
    tokio::spawn(async move {
        while let Some(app) = weak.upgrade() {
            if let Err(e) = expire(&app) {
                tracing::warn!("delivery log: {e}");
            }
            drop(app);
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
    crate::mcp::events::start(app);
}

/// How a delivery is signed.
#[derive(Debug, Clone)]
pub enum Signing {
    /// Instance Ed25519 key.
    V1a,
    /// Shared `whsec_` secrets; more than one during rotation.
    V1(Vec<String>),
    Dual(Vec<String>),
}

/// Standard Webhooks headers for exactly these body bytes: `webhook-id`, `webhook-timestamp`, `webhook-signature`, and
/// `webhook-key-id` when the instance key signs.
pub fn sign(
    app: &SharedApp,
    signing: &Signing,
    id: &str,
    timestamp: i64,
    body: &[u8],
) -> Result<Vec<(String, String)>> {
    let content = [format!("{id}.{timestamp}.").as_bytes(), body].concat();
    let (instance, secrets) = match signing {
        Signing::V1a => (true, &[][..]),
        Signing::V1(secrets) => (false, &secrets[..]),
        Signing::Dual(secrets) => (true, &secrets[..]),
    };
    let key = if instance { Some(current_key(app)?) } else { None };
    let mut signatures: Vec<String> = key.iter().map(|k| sign_v1a(&k.key, &content)).collect();
    for secret in secrets {
        signatures.push(sign_v1(secret, &content)?);
    }
    let mut headers = vec![
        ("webhook-id".into(), id.into()),
        ("webhook-timestamp".into(), timestamp.to_string()),
        ("webhook-signature".into(), signatures.join(" ")),
    ];
    headers.extend(key.map(|k| ("webhook-key-id".into(), k.kid)));
    Ok(headers)
}

fn sign_v1a(key: &SigningKey, content: &[u8]) -> String {
    format!("v1a,{}", util::b64(key.sign(content).to_bytes()))
}

fn sign_v1(secret: &str, content: &[u8]) -> Result<String> {
    let key = match secret.strip_prefix("whsec_") {
        Some(encoded) => {
            util::b64_decode(encoded).ok_or_else(|| Error::invalid("The webhook secret cannot be decoded."))?
        }
        None => secret.as_bytes().to_vec(),
    };
    Ok(format!("v1,{}", util::b64(util::hmac_sha256(&key, content))))
}

struct InstanceKey {
    kid: String,
    created_at: i64,
    key: SigningKey,
}

fn key_id(public: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    util::b64url(Sha256::digest(public)).chars().take(16).collect()
}

/// The key that signs now, made on first use. One that cannot be opened is an error, never replaced silently.
fn current_key(app: &SharedApp) -> Result<InstanceKey> {
    let (kid, public, sealed, created_at) = app.store.tx(|c| {
        let find = |c: &Connection| {
            c.query_row("SELECT kid, public, sealed, created_at FROM webhook_keys WHERE not_after IS NULL", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, Option<Vec<u8>>>(2)?, r.get(3)?))
            })
            .optional()
        };
        if let Some(found) = find(c)? {
            return Ok(found);
        }
        insert_key(app, c)?;
        find(c)?.ok_or_else(|| Error::internal("a new signing key is missing"))
    })?;
    let unusable = || {
        Error::new(
            503,
            "signing_key_unavailable",
            "The webhook signing key cannot be opened. Rotate it with webhook_keys.",
        )
    };
    let seed = sealed.and_then(|s| app.sealer.open(&key_context(&kid), &s).ok()).ok_or_else(unusable)?;
    let key = SigningKey::from_bytes(&seed.try_into().map_err(|_| unusable())?);
    if key.verifying_key().as_bytes()[..] != public[..] {
        return Err(unusable());
    }
    Ok(InstanceKey { kid, created_at, key })
}

fn key_context(kid: &str) -> String {
    format!("webhook-key:{kid}")
}

fn insert_key(app: &SharedApp, c: &Connection) -> Result<()> {
    let seed = util::random_bytes::<32>();
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let kid = key_id(&public);
    let sealed = app.sealer.seal(&key_context(&kid), &seed);
    c.execute(
        "INSERT INTO webhook_keys (kid, public, sealed, created_at) VALUES (?1,?2,?3,?4)",
        params![kid, public, sealed, util::now() as i64],
    )?;
    Ok(())
}

/// Public keys that receivers accept: the current one, then unexpired previous ones, newest first.
fn public_keys(app: &SharedApp) -> Result<Vec<Value>> {
    current_key(app)?;
    app.store.with(|c| {
        let mut q = c.prepare(
            "SELECT kid, public, not_after FROM webhook_keys WHERE not_after IS NULL OR not_after>?1
             ORDER BY not_after IS NOT NULL, created_at DESC, rowid DESC",
        )?;
        let rows = q.query_map([util::now()], |r| {
            let (kid, public, not_after): (String, Vec<u8>, Option<i64>) = (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok(json!({
                "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": kid, "x": util::b64url(&public),
                "whpk": format!("whpk_{}", util::b64(&public)),
                "status": if not_after.is_none() { "current" } else { "previous" }, "not_after": not_after,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Signs with a new key from now on. Receivers can still fetch the old public key for `overlap` seconds.
fn rotate(app: &SharedApp, overlap: i64) -> Result<()> {
    let now = util::now() as i64;
    app.store.tx(|c| {
        c.execute("UPDATE webhook_keys SET sealed=NULL, not_after=?1 WHERE not_after IS NULL", [now + overlap])?;
        c.execute("DELETE FROM webhook_keys WHERE not_after<=?1", [now])?;
        insert_key(app, c)
    })
}

#[derive(Deserialize)]
struct KeysArgs {
    #[serde(default)]
    action: Action,
    #[serde(default = "week")]
    overlap_s: i64,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    #[default]
    Status,
    Rotate,
}

fn week() -> i64 {
    604_800
}

fn webhook_keys(app: &SharedApp, who: &Caller, a: KeysArgs) -> Result<Value> {
    access::require_owner(who)?;
    if a.action == Action::Rotate {
        if !(0..=MAX_OVERLAP).contains(&a.overlap_s) {
            return Err(Error::invalid(format!("Use an overlap_s from 0 to {MAX_OVERLAP}.")));
        }
        rotate(app, a.overlap_s)?;
    }
    let key = current_key(app)?;
    if a.action == Action::Rotate {
        audit::record(app, audit::Entry::by(who, "webhook", "webhook_keys").target(&key.kid));
    }
    Ok(json!({"kid": key.kid, "created_at": key.created_at, "keys": public_keys(app)?}))
}

/// Logs a body before it is sent, so its receiver can fetch it with `event_get`. `agent` may read it. Logging the same
/// body again, as a retry does, only renews the time; another body under the same id is refused by the log and audited.
pub fn log(
    app: &SharedApp,
    webhook_id: &str,
    kind: &str,
    agent: Option<&str>,
    trust: Trust,
    body: &[u8],
) -> Result<()> {
    let sum = util::sha256_hex(body);
    let stored = app.store.with(|c| {
        Ok(c.execute(
            "INSERT INTO delivery_log VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(webhook_id) DO UPDATE SET sent_at=excluded.sent_at, body=excluded.body
             WHERE body_sha256=excluded.body_sha256",
            params![webhook_id, kind, agent, trust.as_str(), body, sum, util::now()],
        )?)
    })?;
    if stored == 0 {
        let entry = audit::Entry::by(&Caller::system("webhook"), "webhook", "event_reused").target(webhook_id);
        audit::record(app, entry.outcome("refused", "a webhook id was used again with another body"));
    }
    Ok(())
}

/// Seconds that bodies and then hashes are kept.
fn retention(app: &SharedApp) -> (f64, f64) {
    (app.cfg.f64("delivery_log.body_seconds", 3600.0), app.cfg.f64("delivery_log.hash_seconds", 604_800.0))
}

fn expire(app: &SharedApp) -> Result<()> {
    let (body, hash) = retention(app);
    let now = util::now();
    app.store.with(|c| {
        c.execute("DELETE FROM delivery_log WHERE sent_at<=?1", [now - hash])?;
        c.execute("UPDATE delivery_log SET body=NULL WHERE sent_at<=?1 AND body IS NOT NULL", [now - body])?;
        c.execute("DELETE FROM webhook_keys WHERE not_after<=?1", [now])?;
        Ok(())
    })
}

struct Logged {
    kind: String,
    agent: Option<String>,
    trust: Trust,
    body: Option<Vec<u8>>,
    body_sha256: String,
    sent_at: f64,
}

fn logged(app: &SharedApp, webhook_id: &str) -> Result<Option<Logged>> {
    let (keep_body, keep_hash) = retention(app);
    let now = util::now();
    app.store.with(|c| {
        let sql = "SELECT kind, agent, trust, body, body_sha256, sent_at FROM delivery_log
                   WHERE webhook_id=?1 AND sent_at>?2";
        let read = |r: &rusqlite::Row| {
            let sent_at: f64 = r.get(5)?;
            Ok(Logged {
                kind: r.get(0)?,
                agent: r.get(1)?,
                trust: Trust::parse(&r.get::<_, String>(2)?),
                body: r.get::<_, Option<Vec<u8>>>(3)?.filter(|_| sent_at > now - keep_body),
                body_sha256: r.get(4)?,
                sent_at,
            })
        };
        Ok(c.query_row(sql, params![webhook_id, now - keep_hash], read).optional()?)
    })
}

#[derive(Deserialize)]
struct EventArgs {
    webhook_id: String,
    body_sha256: Option<String>,
    body: Option<String>,
}

fn event_get(app: &SharedApp, who: &Caller, a: EventArgs) -> Result<Value> {
    let found = logged(app, &a.webhook_id)?.filter(|l| who.owner || l.agent.as_ref() == Some(&who.agent));
    let found = found.ok_or_else(|| Error::forbidden("Delivery unavailable."))?;
    let mut out = json!({"webhook_id": a.webhook_id, "kind": found.kind, "sent_at": util::iso(found.sent_at)});
    match found.body {
        Some(body) => {
            if !found.trust.is_owner_level() {
                access::saw_third_party(app, &who.agent);
            }
            out["payload"] = serde_json::from_slice(&body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
        }
        None => {
            out["expired"] = true.into();
            out["body_sha256"] = found.body_sha256.into();
        }
    }
    Ok(out)
}

fn event_verify(app: &SharedApp, who: &Caller, a: EventArgs) -> Result<Value> {
    count_verify(app, &who.agent)?;
    let sum = match (a.body_sha256, a.body) {
        (Some(sum), None) if sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()) => sum.to_ascii_lowercase(),
        (Some(_), None) => return Err(Error::invalid("body_sha256 is 64 hexadecimal digits.")),
        (None, Some(body)) => util::sha256_hex(body),
        _ => return Err(Error::invalid("Give exactly one of body_sha256 and body.")),
    };
    Ok(match logged(app, &a.webhook_id)?.filter(|l| util::ct_eq(&l.body_sha256, &sum)) {
        Some(l) => json!({
            "authentic": true, "fresh": (0.0..=FRESH).contains(&(util::now() - l.sent_at)), "kind": l.kind,
            "sent_at": util::iso(l.sent_at),
        }),
        None => json!({"authentic": false}),
    })
}

fn count_verify(app: &SharedApp, agent: &str) -> Result<()> {
    let now = Instant::now();
    let mut all = app.delivery.verifies.lock().unwrap_or_else(|e| e.into_inner());
    let recent = all.entry(agent.to_string()).or_default();
    while recent.front().is_some_and(|t| now.duration_since(*t) >= VERIFY_WINDOW) {
        recent.pop_front();
    }
    if recent.len() >= VERIFY_LIMIT {
        return Err(Error::rate_limited("event_verify takes 120 calls a minute. Wait a moment and try again."));
    }
    recent.push_back(now);
    Ok(())
}

/// Moves logged deliveries when an agent is renamed. Runs inside the caller's transaction.
pub fn rename_agent(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    tx.execute("UPDATE delivery_log SET agent=?2 WHERE agent=?1", [from, to])?;
    Ok(())
}

/// Whether an address passes the outbound URL rules of docs/spec/30 B.3.
pub fn check_url(url: &str, allow_private: bool) -> Result<Url> {
    let bad = |why: &str| Err(Error::invalid(format!("Use another webhook address: {why}.")));
    if url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\' || c == '#') {
        return bad("it has spaces, control characters, a backslash or a fragment");
    }
    let Ok(parsed) = Url::parse(url) else { return bad("it is not a valid URL") };
    if parsed.scheme() != "https" {
        return bad("it must start with https://");
    }
    // The parser adds missing slashes, skips extra ones, decodes `%` in hosts and drops an empty user name, so these
    // are checked in the text.
    let rest = url.split_at_checked(8).filter(|(scheme, _)| scheme.eq_ignore_ascii_case("https://"));
    let authority = rest.map_or("", |(_, rest)| rest).split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() {
        return bad("it must start with https:// and a host");
    }
    if authority.contains(['@', '%']) {
        return bad("it must not contain a user name or an encoded host");
    }
    if parsed.port() == Some(0) {
        return bad("port 0 cannot be used");
    }
    let public = match parsed.host() {
        Some(Host::Ipv4(ip)) => net::is_public(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => net::is_public(IpAddr::V6(ip)),
        Some(Host::Domain(name)) if name.trim_end_matches('.').is_empty() => return bad("it has no host"),
        Some(Host::Domain(name)) => public_name(name.trim_end_matches('.')),
        None => return bad("it has no host"),
    };
    if public || allow_private { Ok(parsed) } else { bad("it must point at a public host") }
}

fn public_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let last = name.rsplit('.').next().unwrap_or_default();
    name.contains('.')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && !last.bytes().all(|b| b.is_ascii_digit())
        && ![".localhost", ".local", ".internal", ".home.arpa"].iter().any(|s| name.ends_with(s))
}

/// Why a POST got no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswered {
    Timeout,
    /// A name with an address that is not public.
    Blocked,
    Tls,
    Unreachable,
}

/// One attempt: no redirects, `timeout` for everything up to the response headers. Callers read the body themselves.
pub async fn post(
    client: &reqwest::Client,
    url: Url,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    timeout: Duration,
) -> Result<reqwest::Response, Unanswered> {
    let mut request = client.post(url).timeout(timeout).body(body);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request.send().await.map_err(|e| {
        if e.is_timeout() {
            return Unanswered::Timeout;
        }
        let causes = std::iter::successors(std::error::Error::source(&e), |e| e.source());
        let text: String = causes.map(|c| c.to_string().to_lowercase() + "\n").collect();
        if text.contains("not a public address") {
            Unanswered::Blocked
        } else if ["certificate", "tls", "handshake"].iter().any(|w| text.contains(w)) {
            Unanswered::Tls
        } else {
            Unanswered::Unreachable
        }
    })
}

/// Seconds asked for by `Retry-After`: a whole number or an HTTP date, which is UTC when it names no zone.
pub fn retry_after(headers: &HeaderMap) -> Option<f64> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let at = DateTime::parse_from_rfc2822(value).map(|t| t.timestamp()).ok().or_else(|| {
        ["%a, %d %b %Y %H:%M:%S", "%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
            .map(|t| t.and_utc().timestamp())
    })?;
    Some((at as f64 - util::now()).max(0.0))
}

/// `/.well-known/crabwire-webhook-keys`.
pub fn routes() -> Router<SharedApp> {
    Router::new().route("/.well-known/crabwire-webhook-keys", get(well_known))
}

async fn well_known(Shared(app): Shared<SharedApp>) -> Result<impl IntoResponse> {
    Ok(([(header::CACHE_CONTROL, "public, max-age=300")], Json(json!({"keys": public_keys(&app)?}))))
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, raw: Value) -> Result<ToolOutput> {
    let out = match tool {
        "event_get" => event_get(app, who, args(raw)?),
        "event_verify" => event_verify(app, who, args(raw)?),
        "webhook_keys" => webhook_keys(app, who, args(raw)?),
        _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
    };
    Ok(out?.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use tower::ServiceExt;

    fn app() -> SharedApp {
        App::for_tests(test_config(json!({})))
    }

    fn agent(name: &str) -> Caller {
        Caller { agent: name.into(), owner: false, trust: Trust::OwnerAgent, ..Caller::system("mcp") }
    }

    async fn run(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<Value> {
        Ok(call(app, who, tool, args).await?.structured)
    }

    fn age(app: &SharedApp, id: &str, seconds: f64) {
        app.store
            .with(|c| {
                Ok(c.execute("UPDATE delivery_log SET sent_at=sent_at-?2 WHERE webhook_id=?1", params![id, seconds])?)
            })
            .unwrap();
    }

    #[test]
    fn signature_vectors() {
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8);
        let key = SigningKey::from_bytes(&seed);
        let public = key.verifying_key().to_bytes();
        assert_eq!(util::b64url(public), "A6EHv_POEL4dcN0Y50vAmWfk1jCbpQ1fHdyGZBJVMbg");
        assert_eq!(key_id(&public), "Vkdap1RjR0wChd9d");
        assert_eq!(
            sign_v1a(&key, "evt_123.1700000000.{\"message\":\"café\"}".as_bytes()),
            "v1a,3tGzEFg4rVvU57t793hMlrErIJqZjKJTvppkGa7YpL0+Y1jKHWGPwQ3kOiVlD7kb15I2wpnJBQJx3l2KOK5cAg=="
        );
        let secret = concat!("whsec_", "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");
        let signed = sign(
            &app(),
            &Signing::V1(vec![secret.into(), "plain".into()]),
            "msg_1",
            1_700_000_000,
            br#"{"id":"evt_1","type":"invoice.paid"}"#,
        )
        .unwrap();
        assert_eq!(signed.len(), 3);
        assert!(signed[2].1.starts_with("v1,to16Mzm4/TY63XmwE+YR2/y5x0pwADouY97Cov+jd+w= v1,"));
        assert!(sign(&app(), &Signing::V1(vec!["whsec_***".into()]), "m", 1, b"").is_err());
    }

    #[tokio::test]
    async fn keys_rotate_and_are_published() {
        let app = app();
        let owner = Caller::system("console");
        let first = run(&app, &owner, "webhook_keys", json!({})).await.unwrap();
        let headers = sign(&app, &Signing::Dual(vec!["s".into()]), "m", 1, b"x").unwrap();
        assert!(headers[2].1.starts_with("v1a,") && headers[2].1.contains(" v1,"));
        assert_eq!(headers[3], ("webhook-key-id".into(), first["kid"].as_str().unwrap().into()));

        let second = run(&app, &owner, "webhook_keys", json!({"action": "rotate"})).await.unwrap();
        assert_ne!(first["kid"], second["kid"]);
        let keys = second["keys"].as_array().unwrap();
        assert_eq!((keys.len(), &keys[0]["status"], &keys[1]["status"]), (2, &json!("current"), &json!("previous")));
        assert_eq!(keys[1]["kid"], first["kid"]);
        assert!(keys[1]["not_after"].as_i64().unwrap() > util::now() as i64 + 604_000);

        let third = run(&app, &owner, "webhook_keys", json!({"action": "rotate", "overlap_s": 0})).await.unwrap();
        let kids: Vec<_> = third["keys"].as_array().unwrap().iter().map(|k| &k["kid"]).collect();
        assert_eq!(kids, [&third["kid"], &first["kid"]]);
        let bad = run(&app, &owner, "webhook_keys", json!({"action": "rotate", "overlap_s": 2_592_001})).await;
        assert_eq!(bad.unwrap_err().code, "invalid_request");
        assert_eq!(run(&app, &agent("codex"), "webhook_keys", json!({})).await.unwrap_err().status, 403);

        let request =
            axum::http::Request::get("/.well-known/crabwire-webhook-keys").body(axum::body::Body::empty()).unwrap();
        let response = routes().with_state(app).oneshot(request).await.unwrap();
        assert_eq!(response.headers()["cache-control"], "public, max-age=300");
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({"keys": third["keys"]}));
    }

    #[test]
    fn a_damaged_signing_key_is_not_replaced() {
        let app = app();
        let before = current_key(&app).unwrap().kid;
        app.store.with(|c| Ok(c.execute("UPDATE webhook_keys SET sealed=x'00'", [])?)).unwrap();
        assert_eq!(sign(&app, &Signing::V1a, "m", 1, b"").unwrap_err().code, "signing_key_unavailable");
        rotate(&app, 60).unwrap();
        assert_ne!(current_key(&app).unwrap().kid, before);
    }

    #[tokio::test]
    async fn logged_deliveries_are_read_by_their_agent() {
        let app = app();
        let body = "{\"a\": 1}";
        log(&app, "m1", "event", Some("codex"), Trust::External, body.as_bytes()).unwrap();
        let codex = agent("codex");
        let got = run(&app, &codex, "event_get", json!({"webhook_id": "m1"})).await.unwrap();
        assert_eq!((&got["kind"], &got["payload"]), (&json!("event"), &json!({"a": 1})));
        for (who, id) in [(agent("claude"), "m1"), (codex.clone(), "m2")] {
            let e = run(&app, &who, "event_get", json!({"webhook_id": id})).await.unwrap_err();
            assert_eq!(e.message, "Delivery unavailable.");
        }
        assert!(run(&app, &Caller::system("console"), "event_get", json!({"webhook_id": "m1"})).await.is_ok());

        // Another body under the same id does not replace the first.
        log(&app, "m1", "event", Some("claude"), Trust::Owner, b"other").unwrap();
        assert_eq!(run(&app, &codex, "event_get", json!({"webhook_id": "m1"})).await.unwrap()["payload"]["a"], 1);

        age(&app, "m1", 3601.0);
        let got = run(&app, &codex, "event_get", json!({"webhook_id": "m1"})).await.unwrap();
        assert_eq!((&got["expired"], &got["body_sha256"]), (&json!(true), &json!(util::sha256_hex(body))));
        assert!(got.get("payload").is_none());
        expire(&app).unwrap();
        age(&app, "m1", 604_800.0);
        assert!(run(&app, &codex, "event_get", json!({"webhook_id": "m1"})).await.is_err());
    }

    #[tokio::test]
    async fn verifies_exact_bytes() {
        let app = app();
        log(&app, "m1", "webhook", None, Trust::Owner, b"{\"a\": 1}").unwrap();
        let who = agent("codex");
        let verify = |args: Value| run(&app, &who, "event_verify", args);
        let hash = util::sha256_hex("{\"a\": 1}").to_uppercase();
        let ok = verify(json!({"webhook_id": "m1", "body_sha256": hash})).await.unwrap();
        assert_eq!((&ok["authentic"], &ok["fresh"], &ok["kind"]), (&json!(true), &json!(true), &json!("webhook")));
        assert_eq!(
            verify(json!({"webhook_id": "m1", "body": "{\"a\":1}"})).await.unwrap(),
            json!({"authentic": false})
        );
        assert_eq!(verify(json!({"webhook_id": "m9", "body": "x"})).await.unwrap(), json!({"authentic": false}));
        assert!(verify(json!({"webhook_id": "m1"})).await.is_err());
        assert!(verify(json!({"webhook_id": "m1", "body": "x", "body_sha256": hash})).await.is_err());
        assert!(verify(json!({"webhook_id": "m1", "body_sha256": "ab"})).await.is_err());
        age(&app, "m1", 301.0);
        assert_eq!(verify(json!({"webhook_id": "m1", "body": "{\"a\": 1}"})).await.unwrap()["fresh"], false);
        for _ in 0..VERIFY_LIMIT - 7 {
            verify(json!({"webhook_id": "m1", "body": "x"})).await.unwrap();
        }
        assert_eq!(verify(json!({"webhook_id": "m1", "body": "x"})).await.unwrap_err().code, "rate_limited");
        assert!(run(&app, &agent("claude"), "event_verify", json!({"webhook_id": "m1", "body": "x"})).await.is_ok());
    }

    #[test]
    fn webhook_addresses() {
        for ok in ["https://hooks.example.com/x?y=%20", "https://example.com:8443/", "https://1.1.1.1/"] {
            assert!(check_url(ok, false).is_ok(), "{ok}");
        }
        let private = [
            "https://localhost/",
            "https://intranet/",
            "https://a.home.arpa/",
            "https://a.internal./",
            "https://10.0.0.1/",
            "https://[::ffff:127.0.0.1]/",
            "https://169.254.169.254/",
            "https://100.64.0.1/",
            "https://224.0.0.1/",
        ];
        for url in private {
            assert!(check_url(url, false).is_err(), "{url}");
            assert!(check_url(url, true).is_ok(), "{url}");
        }
        for bad in [
            "http://example.com/",
            "https://example.com/#f",
            "https://example.com/a b",
            "https://example.com\\x",
            "https://u:p@example.com/",
            "https://@example.com/",
            "https://exa%6dple.com/",
            "https://example.com:0/",
            "https:///",
            "https:///u:p@example.com/",
            "https:u:p@example.com/",
            "https:/example.com/",
            "https:///ex%61mple.com/",
            "nonsense",
        ] {
            assert!(check_url(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn retry_after_forms() {
        let parse = |v: &str| retry_after(&HeaderMap::from_iter([(header::RETRY_AFTER, v.parse().unwrap())]));
        assert_eq!(parse("120"), Some(120.0));
        assert_eq!(parse("Sun, 06 Nov 1994 08:49:37 GMT"), Some(0.0));
        assert_eq!(parse("Sunday, 06-Nov-94 08:49:37 GMT"), Some(0.0));
        assert_eq!(parse("Sun Nov  6 08:49:37 1994"), Some(0.0));
        let soon = DateTime::from_timestamp(util::now() as i64 + 100, 0).unwrap().format("%a, %d %b %Y %H:%M:%S");
        assert!((95.0..=100.0).contains(&parse(&soon.to_string()).unwrap()));
        for bad in ["", "-1", "1.5", "soon"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn private_names_are_blocked_when_dialled() {
        let client = net::Net::new().unwrap().public;
        let url = Url::parse("https://localhost:9/").unwrap();
        let answer = post(&client, url, vec![], vec![], Duration::from_secs(5)).await;
        assert_eq!(answer.unwrap_err(), Unanswered::Blocked);
    }
}
