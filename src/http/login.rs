//! Owner sign-in: sessions, one-time links, passkeys, OIDC, Cloudflare Access, first setup.

use crate::{
    Error, Result,
    app::SharedApp,
    core::audit,
    http::guard::{self, ClientIp, Origin},
    types::Caller,
    util,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, FromRequest, FromRequestParts, Query, Request, State as AppState},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::map_response,
    response::{AppendHeaders, IntoResponse, Response},
    routing::{delete, get, post},
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Mutex, OnceLock, atomic::AtomicBool, atomic::Ordering::Relaxed},
};
use url::Url;

mod cloudflare;
mod jwt;
mod oidc;
pub mod page;
mod passkey;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS login_sessions (
    id TEXT PRIMARY KEY, via TEXT NOT NULL, passkey TEXT, created_at REAL NOT NULL, seen_at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS login_links (
    id TEXT PRIMARY KEY, expires_at REAL NOT NULL, used_at REAL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS login_challenges (
    id TEXT PRIMARY KEY, challenge TEXT NOT NULL, rp_id TEXT NOT NULL, session TEXT NOT NULL, expires_at REAL NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS login_passkeys (
    id TEXT PRIMARY KEY, credential TEXT NOT NULL UNIQUE, public_key BLOB NOT NULL, rp_id TEXT, name TEXT NOT NULL,
    sign_count INTEGER NOT NULL, created_at REAL NOT NULL, last_used_at REAL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS login_meta (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
";

const SESSION_COOKIE: &str = "__Host-crabwire_session";
const DAY: f64 = 86_400.0;
const SESSION_LIFE: f64 = 30.0 * DAY;
const SESSION_IDLE: f64 = 7.0 * DAY;
const LINK_LIFE: u64 = 300;

/// Attempt buckets of the guard (docs/spec/20-http-auth.md section 4).
const LINK_FAILURE: &str = "login link failure";
const SETUP_FAILURE: &str = "owner setup";
const SETUP_FAILURE_ALL: &str = "owner setup all";
const PASSKEY_OPTIONS: &str = "passkey options";
const PASSKEY_FAILURE: &str = "passkey failure";

#[derive(Default)]
pub struct State {
    csrf_key: OnceLock<Vec<u8>>,
    /// Set once this process knows that an owner has signed in before.
    owner_seen: AtomicBool,
    documents: Mutex<HashMap<String, jwt::Cached>>,
    refusals: Mutex<HashMap<(&'static str, &'static str), f64>>,
}

pub fn routes() -> Router<SharedApp> {
    let owner = Router::new()
        .route("/login", get(login_page))
        .route("/auth/session", get(session_info))
        .route("/auth/link", post(use_link))
        .route("/auth/setup", post(use_setup_code))
        .route("/auth/logout", post(logout))
        .route("/auth/passkeys", get(passkey::list))
        .route("/auth/passkeys/{id}", delete(passkey::remove))
        .route("/auth/passkey/login/options", post(passkey::login_options))
        .route("/auth/passkey/login/verify", post(passkey::login_verify))
        .route("/auth/passkey/register/options", post(passkey::register_options))
        .route("/auth/passkey/register/verify", post(passkey::register_verify))
        .route("/auth/oidc/start", get(oidc::start))
        .route("/auth/oidc/callback", get(oidc::callback))
        .layer(map_response(private_headers));
    owner.route("/claim-assets/{name}", get(crate::http::guard::asset))
}

async fn private_headers(mut res: Response) -> Response {
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
    ] {
        res.headers_mut().entry(name).or_insert(HeaderValue::from_static(value));
    }
    res
}

/// Failure on `/auth/*`: the body has only the `error` member.
pub(crate) struct AuthError {
    error: Error,
    retry_after: Option<u64>,
}

impl AuthError {
    fn new(status: u16, code: &'static str) -> Self {
        Error::new(status, code, code).into()
    }
}

/// Refuses while the address is locked out.
fn check_attempts(app: &SharedApp, bucket: &str, ip: IpAddr) -> AuthResult<()> {
    guard::attempt_allowed(app, bucket, ip)
        .map_err(|error| AuthError { error, retry_after: guard::retry_after(app, bucket, ip) })
}

impl From<Error> for AuthError {
    fn from(e: Error) -> Self {
        Self { error: e, retry_after: None }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        if self.error.status == 500 {
            return self.error.into_response();
        }
        let status = StatusCode::from_u16(self.error.status).unwrap_or(StatusCode::BAD_REQUEST);
        let mut res = (status, Json(json!({"error": self.error.code}))).into_response();
        if let Some(wait) = self.retry_after {
            res.headers_mut().insert(header::RETRY_AFTER, wait.into());
        }
        res
    }
}

type AuthResult<T = Response> = std::result::Result<T, AuthError>;

/// Where a request came from and which public address it used.
#[derive(Debug, Clone)]
pub struct Client {
    /// Public base URL matched by the guard, else the primary one.
    pub base: Option<String>,
    pub ip: IpAddr,
    /// TCP peer, ignoring forwarding headers.
    pub peer: IpAddr,
    pub headers: HeaderMap,
}

impl Client {
    fn from_parts(app: &SharedApp, parts: &Parts) -> Self {
        let ext = &parts.extensions;
        let peer = ext.get::<ConnectInfo<SocketAddr>>().map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| c.0.ip());
        Self {
            base: ext.get::<Origin>().map(|o| o.0.clone()).or_else(|| app.cfg.public_url()),
            ip: ext.get::<ClientIp>().map_or(peer, |ip| ip.0),
            peer,
            headers: parts.headers.clone(),
        }
    }

    fn origin(&self) -> Option<String> {
        Some(Url::parse(self.base.as_deref()?).ok()?.origin().ascii_serialization())
    }

    /// Every `Origin` header equals the origin of the address in use. A missing header passes.
    pub fn same_origin(&self) -> bool {
        let want = self.origin();
        self.headers.get_all(header::ORIGIN).iter().all(|o| want.as_ref().is_some_and(|w| o.as_bytes() == w.as_bytes()))
    }

    fn require_same_origin(&self, app: &SharedApp) -> AuthResult<()> {
        if self.same_origin() { Ok(()) } else { Err(csrf_refused(app, self)) }
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        cookie(&self.headers, name)
    }
}

impl FromRequestParts<SharedApp> for Client {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, app: &SharedApp) -> std::result::Result<Self, Infallible> {
        Ok(Self::from_parts(app, parts))
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let all = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok());
    all.flat_map(|v| v.split(';')).find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
}

fn set_cookie(name: &str, value: &str, max_age: f64) -> (HeaderName, String) {
    (header::SET_COOKIE, format!("{name}={value}; Path=/; Max-Age={max_age:.0}; HttpOnly; Secure; SameSite=Lax"))
}

/// 204 with a new session cookie. `also` clears another cookie of the flow.
fn signed_in_response(token: &str, also: Option<&str>) -> Response {
    let mut cookies = vec![set_cookie(SESSION_COOKIE, token, SESSION_LIFE)];
    cookies.extend(also.map(|name| set_cookie(name, "", 0.0)));
    (StatusCode::NO_CONTENT, AppendHeaders(cookies)).into_response()
}

fn record(app: &SharedApp, c: &Client, action: &str, outcome: &str, detail: &str) {
    audit::record(
        app,
        audit::Entry {
            origin: "console".into(),
            client: c.ip.to_string(),
            destination: "auth".into(),
            action: action.into(),
            outcome: outcome.into(),
            detail: detail.into(),
            ..Default::default()
        },
    );
}

/// Audits a refusal at most once a minute per reason, so that rotating addresses cannot flood the log.
fn record_refusal(app: &SharedApp, c: &Client, action: &'static str, detail: &'static str) {
    let now = util::now();
    {
        let mut seen = app.login.refusals.lock().unwrap_or_else(|e| e.into_inner());
        if seen.get(&(action, detail)).is_some_and(|at| now - at < 60.0) {
            return;
        }
        seen.insert((action, detail), now);
    }
    record(app, c, action, "refused", detail);
}

fn csrf_refused(app: &SharedApp, c: &Client) -> AuthError {
    record_refusal(app, c, "auth_failure", "csrf");
    AuthError::new(403, "csrf")
}

// ---- Sessions ----

/// A recognised owner and the method that proved it.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub owner: Owner,
    /// `link`, `passkey`, `oidc`, `setup` or `access`.
    pub via: String,
}

/// The owner behind a request: a Cloudflare Access assertion, else the session cookie.
pub async fn signed_in(app: &SharedApp, client: &Client) -> Result<Option<SignedIn>> {
    if let Some(email) = cloudflare::identify(app, client).await {
        note_owner_seen(app)?;
        return Ok(Some(SignedIn { owner: Owner { label: format!("access:{email}") }, via: "access".into() }));
    }
    session(app, &client.headers)
}

/// The session behind the cookie.
fn session(app: &SharedApp, headers: &HeaderMap) -> Result<Option<SignedIn>> {
    let Some(token) = cookie(headers, SESSION_COOKIE).filter(|t| !t.is_empty()) else { return Ok(None) };
    let id = util::sha256_hex(token);
    let now = util::now();
    let via: Option<String> = app.store.with(|c| {
        let row: Option<(String, f64)> = c
            .query_row(
                "SELECT via, seen_at FROM login_sessions WHERE id=?1 AND created_at>=?2 AND seen_at>=?3",
                params![id, now - SESSION_LIFE, now - SESSION_IDLE],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if row.as_ref().is_some_and(|(_, seen)| now - seen > 60.0) {
            c.execute("UPDATE login_sessions SET seen_at=?2 WHERE id=?1", params![id, now])?;
        }
        Ok(row.map(|(via, _)| via))
    })?;
    Ok(via.map(|via| SignedIn { owner: Owner { label: format!("session:{}", &id[..12]) }, via }))
}

/// Opens a session and ends the one the browser had. Returns the cookie value.
fn open_session(tx: &Transaction, client: &Client, via: &str, passkey: Option<&str>) -> Result<String> {
    let now = util::now();
    let old = client.cookie(SESSION_COOKIE).map(util::sha256_hex);
    tx.execute(
        "DELETE FROM login_sessions WHERE id=?1 OR created_at<?2 OR seen_at<?3",
        params![old, now - SESSION_LIFE, now - SESSION_IDLE],
    )?;
    let token = util::token(32);
    tx.execute(
        "INSERT INTO login_sessions (id, via, passkey, created_at, seen_at) VALUES (?1,?2,?3,?4,?4)",
        params![util::sha256_hex(&token), via, passkey, now],
    )?;
    mark_owner_seen(tx)?;
    Ok(token)
}

fn mark_owner_seen(c: &rusqlite::Connection) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO login_meta VALUES ('owner_seen', x'01')", [])?;
    Ok(())
}

fn owner_seen(c: &rusqlite::Connection) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM login_meta WHERE key='owner_seen')", [], |r| r.get(0))?)
}

fn note_owner_seen(app: &SharedApp) -> Result<()> {
    if !app.login.owner_seen.load(Relaxed) {
        app.store.with(mark_owner_seen)?;
        app.login.owner_seen.store(true, Relaxed);
    }
    Ok(())
}

/// True when someone can sign in without a one-time link: a passkey, OIDC or Cloudflare Access.
pub fn has_method(app: &SharedApp) -> Result<bool> {
    Ok(access_configured(app) || oidc::configured(app) || passkey::count(app)? > 0)
}

pub fn access_configured(app: &SharedApp) -> bool {
    cloudflare::configured(app)
}

/// True once any owner has signed in, by any method.
pub fn ever_signed_in(app: &SharedApp) -> Result<bool> {
    app.store.with(owner_seen)
}

/// Reads a list setting that may also be written as one string.
fn list_setting(app: &SharedApp, path: &str) -> Vec<String> {
    let one = app.cfg.str(path).map(|s| vec![s.to_string()]);
    let list = one.or_else(|| app.cfg.strings(path)).unwrap_or_default();
    list.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn is_owner_email(app: &SharedApp, email: &str) -> bool {
    !email.is_empty() && list_setting(app, "auth.owner_emails").iter().any(|e| e.eq_ignore_ascii_case(email))
}

// ---- CSRF ----

/// Key for CSRF tokens, kept sealed so that tokens survive a restart.
fn csrf_key(app: &SharedApp) -> Result<&[u8]> {
    if let Some(key) = app.login.csrf_key.get() {
        return Ok(key);
    }
    const PLACE: &str = "login:csrf-key";
    let key = app.store.tx(|tx| {
        let sealed: Option<Vec<u8>> =
            tx.query_row("SELECT value FROM login_meta WHERE key='csrf_key'", [], |r| r.get(0)).optional()?;
        if let Some(key) = sealed.and_then(|s| app.sealer.open(PLACE, &s).ok()) {
            return Ok(key);
        }
        let key = util::random_bytes::<32>().to_vec();
        tx.execute("INSERT OR REPLACE INTO login_meta VALUES ('csrf_key', ?1)", [app.sealer.seal(PLACE, &key)])?;
        Ok(key)
    })?;
    Ok(app.login.csrf_key.get_or_init(|| key))
}

/// Token an owner page or the console must send back with every write. Bound to the session.
pub fn csrf_token(app: &SharedApp, owner: &Owner) -> Result<String> {
    Ok(hex::encode(util::hmac_sha256(csrf_key(app)?, format!("csrf:{}", owner.label).as_bytes())))
}

/// Checks the token of a write from the `X-CSRF-Token` header, else from the form field `csrf`.
pub fn csrf_ok(app: &SharedApp, owner: &Owner, headers: &HeaderMap, field: Option<&str>) -> Result<bool> {
    let sent = headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).or(field);
    let want = csrf_token(app, owner)?;
    Ok(sent.is_some_and(|sent| util::ct_eq(sent, want)))
}

/// Extractor: the signed-in owner. Rejects with `401 {"error":"signed_out"}`. Mutating console requests also pass
/// the CSRF check here. HTML forms that carry the token in a field use [`OwnerForm`].
#[derive(Debug, Clone)]
pub struct Owner {
    pub label: String,
}

impl Owner {
    pub fn caller(&self) -> Caller {
        crate::core::access::owner_session(&self.label)
    }

    /// True when a passkey started this browser session; pairing a companion requires that.
    pub fn used_passkey(&self, app: &SharedApp) -> Result<bool> {
        let Some(id) = self.label.strip_prefix("session:") else { return Ok(false) };
        let sql = "SELECT EXISTS (SELECT 1 FROM login_sessions WHERE substr(id, 1, 12)=?1 AND via='passkey')";
        app.store.with(|c| Ok(c.query_row(sql, [id], |r| r.get(0))?))
    }

    /// `field` is the token found in a form body.
    async fn check(app: &SharedApp, method: &Method, client: &Client, field: Option<&str>) -> AuthResult<Self> {
        let write = !matches!(*method, Method::GET | Method::HEAD);
        if write {
            client.require_same_origin(app)?;
        }
        let Some(SignedIn { owner, .. }) = signed_in(app, client).await? else {
            return Err(AuthError::new(401, "signed_out"));
        };
        if write && !csrf_ok(app, &owner, &client.headers, field)? {
            return Err(csrf_refused(app, client));
        }
        Ok(owner)
    }
}

impl FromRequestParts<SharedApp> for Owner {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &SharedApp) -> std::result::Result<Self, Response> {
        let client = Client::from_parts(app, parts);
        Self::check(app, &parts.method, &client, None).await.map_err(IntoResponse::into_response)
    }
}

/// Extractor: the signed-in owner and the fields of the HTML form they posted, CSRF token checked.
#[derive(Debug, Clone)]
pub struct OwnerForm {
    pub owner: Owner,
    pub fields: BTreeMap<String, String>,
}

impl FromRequest<SharedApp> for OwnerForm {
    type Rejection = Response;
    async fn from_request(req: Request, app: &SharedApp) -> std::result::Result<Self, Response> {
        let (parts, body) = req.into_parts();
        let client = Client::from_parts(app, &parts);
        let method = parts.method.clone();
        let body = Bytes::from_request(Request::from_parts(parts, body), app).await;
        let fields = form_fields(&body.map_err(IntoResponse::into_response)?);
        let owner = Owner::check(app, &method, &client, fields.get("csrf").map(String::as_str)).await;
        Ok(Self { owner: owner.map_err(IntoResponse::into_response)?, fields })
    }
}

/// Decodes `application/x-www-form-urlencoded`; the last of several equal names wins.
pub fn form_fields(body: &[u8]) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

// ---- Handlers ----

/// Path to continue at after sign-in; anything that could leave this site becomes `/`.
pub fn safe_next(raw: Option<&str>) -> String {
    let next = raw.unwrap_or("/");
    let local = next.starts_with('/') && !next.starts_with("//");
    let clean = !next.chars().any(|c| c == '\\' || c <= ' ' || c == '\u{7f}');
    let loops = next.split(['?', '#']).next() == Some("/login");
    if local && clean && !loops {
        percent_encoding::utf8_percent_encode(next, percent_encoding::CONTROLS).to_string()
    } else {
        "/".into()
    }
}

/// 303 to the sign-in page, returning to `path_and_query` afterwards.
pub fn login_redirect(path_and_query: &str) -> Response {
    let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("next", path_and_query).finish();
    see_other(&format!("/login?{query}"), "no-referrer")
}

fn see_other(location: &str, referrer: &'static str) -> Response {
    let headers = [
        (header::LOCATION, HeaderValue::from_str(location).unwrap_or(HeaderValue::from_static("/"))),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        (header::REFERRER_POLICY, HeaderValue::from_static(referrer)),
    ];
    (StatusCode::SEE_OTHER, headers).into_response()
}

async fn login_page(
    AppState(app): AppState<SharedApp>,
    client: Client,
    Query(query): Query<HashMap<String, String>>,
) -> AuthResult {
    let next = safe_next(query.get("next").map(String::as_str));
    if cloudflare::identify(&app, &client).await.is_some() {
        return Ok(see_other(&next, "same-origin"));
    }
    let failed = query.get("error").is_some_and(|e| e == "oidc_failed");
    Ok(page::login(&app, &client, &methods(&app, &client)?, &next, failed))
}

fn methods(app: &SharedApp, client: &Client) -> Result<Value> {
    let mut methods = json!({
        "passkeys": passkey::usable(app, client)?,
        "oidc": oidc::name(app).map(|name| json!({"name": name})),
        "access": access_configured(app),
    });
    if setup_code(app)?.is_some() {
        methods["setup"] = json!(true);
    }
    Ok(methods)
}

async fn session_info(AppState(app): AppState<SharedApp>, client: Client) -> AuthResult {
    let who = signed_in(&app, &client).await?;
    let csrf = who.as_ref().map(|w| csrf_token(&app, &w.owner)).transpose()?;
    let body = json!({
        "signed_in": who.is_some(),
        "via": who.map(|w| w.via),
        "csrf": csrf,
        "methods": methods(&app, &client)?,
    });
    Ok(Json(body).into_response())
}

fn body_field(body: &[u8], name: &str) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    body[name].as_str().unwrap_or_default().trim().to_string()
}

/// One-time sign-in link: `(url, expires_in_seconds)`. The caller audits `login_link_minted`.
pub fn create_link(app: &SharedApp) -> Result<(String, u64)> {
    let base = app.cfg.public_url().ok_or_else(|| Error::invalid("Set public_url before you make a sign-in link."))?;
    let token = util::token(32);
    let now = util::now();
    app.store.tx(|tx| {
        // Kept for a day so that late visitors hear "expired" rather than "invalid".
        tx.execute("DELETE FROM login_links WHERE expires_at<?1", [now - DAY])?;
        tx.execute(
            "INSERT INTO login_links (id, expires_at) VALUES (?1,?2)",
            params![util::sha256_hex(&token), now + LINK_LIFE as f64],
        )?;
        Ok(())
    })?;
    Ok((format!("{base}/login#t={token}"), LINK_LIFE))
}

async fn use_link(AppState(app): AppState<SharedApp>, client: Client, body: Bytes) -> AuthResult {
    client.require_same_origin(&app)?;
    check_attempts(&app, LINK_FAILURE, client.ip)?;
    let id = util::sha256_hex(body_field(&body, "token"));
    let now = util::now();
    let opened = app.store.tx(|tx| {
        let link: Option<(f64, Option<f64>)> = tx
            .query_row("SELECT expires_at, used_at FROM login_links WHERE id=?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(match link {
            None => Err("link_invalid"),
            Some((expires, _)) if now > expires => Err("link_expired"),
            Some((_, Some(_))) => Err("link_used"),
            Some(_) => {
                tx.execute("UPDATE login_links SET used_at=?2 WHERE id=?1", params![id, now])?;
                Ok(open_session(tx, &client, "link", None)?)
            }
        })
    })?;
    match opened {
        Ok(token) => {
            record(&app, &client, "login_link_used", "ok", "");
            Ok(signed_in_response(&token, None))
        }
        Err(code) => {
            guard::attempt_failed(&app, LINK_FAILURE, client.ip);
            record_refusal(&app, &client, "login_link_used", code);
            Err(AuthError::new(401, code))
        }
    }
}

/// Hash of the setup code while first setup is open.
fn setup_code(app: &SharedApp) -> Result<Option<String>> {
    let code = app.cfg.env("CRABWIRE_SETUP_CODE").and_then(|c| decode_setup_code(c.trim()));
    if code.is_none() || access_configured(app) || oidc::configured(app) || ever_signed_in(app)? {
        return Ok(None);
    }
    Ok(code.map(util::sha256_hex))
}

/// 32 bytes as 64 lowercase hex digits or as 44 characters of standard Base64.
fn decode_setup_code(text: &str) -> Option<Vec<u8>> {
    let bytes = match text.len() {
        64 if !text.bytes().any(|b| b.is_ascii_uppercase()) => hex::decode(text).ok()?,
        44 => util::b64_decode(text)?,
        _ => return None,
    };
    (bytes.len() == 32).then_some(bytes)
}

async fn use_setup_code(AppState(app): AppState<SharedApp>, client: Client, body: Bytes) -> AuthResult {
    if !client.headers.contains_key(header::ORIGIN) {
        return Err(csrf_refused(&app, &client));
    }
    client.require_same_origin(&app)?;
    let Some(want) = setup_code(&app)? else { return Err(AuthError::new(404, "setup_closed")) };
    let sent = decode_setup_code(&body_field(&body, "code")).map(util::sha256_hex);
    if !sent.is_some_and(|sent| util::ct_eq(sent, want)) {
        // Only wrong codes are limited: the right one works even from an address under attack.
        let everyone = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        for (bucket, ip) in [(SETUP_FAILURE, client.peer), (SETUP_FAILURE_ALL, everyone)] {
            check_attempts(&app, bucket, ip)?;
            guard::attempt_failed(&app, bucket, ip);
        }
        record_refusal(&app, &client, "owner_setup", "setup_failed");
        return Err(AuthError::new(401, "setup_failed"));
    }
    let token = app
        .store
        .tx(|tx| if owner_seen(tx)? { Ok(None) } else { open_session(tx, &client, "setup", None).map(Some) })?;
    let token = token.ok_or(AuthError::new(409, "setup_closed"))?;
    record(&app, &client, "owner_setup", "ok", "");
    Ok(signed_in_response(&token, None))
}

async fn logout(AppState(app): AppState<SharedApp>, _owner: Owner, client: Client) -> AuthResult {
    if let Some(token) = client.cookie(SESSION_COOKIE) {
        let id = util::sha256_hex(token);
        app.store.with(|c| Ok(c.execute("DELETE FROM login_sessions WHERE id=?1", [id])?))?;
    }
    Ok((StatusCode::NO_CONTENT, AppendHeaders([set_cookie(SESSION_COOKIE, "", 0.0)])).into_response())
}

#[cfg(test)]
pub(crate) mod tests;
