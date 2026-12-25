//! Sign-in through an OpenID Connect provider: authorization code flow with PKCE.

use super::{
    AuthResult, Client, SESSION_COOKIE, SESSION_LIFE, is_owner_email, jwt, list_setting, open_session, record_refusal,
    safe_next, see_other, set_cookie,
};
use crate::{app::SharedApp, core::claims, util};
use axum::{
    extract::{Query, State as AppState},
    response::{AppendHeaders, IntoResponse, Response},
};
use jsonwebtoken::Algorithm;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};
use url::{Host, Url};

const FLOW_COOKIE: &str = "__Host-crabwire_oidc";
const FLOW_LIFE: f64 = 300.0;
/// Browsers drop a cookie whose name and value are longer.
const COOKIE_LIMIT: usize = 4096;
const FLOW_PLACE: &str = "login:oidc-flow";

struct Provider {
    issuer: String,
    client_id: String,
    client_secret: String,
}

/// State of one sign-in, kept in a sealed cookie.
#[derive(Serialize, Deserialize)]
struct Flow {
    state: String,
    nonce: String,
    verifier: String,
    next: String,
    base: String,
    expires_at: f64,
}

impl Flow {
    fn seal(&self, app: &SharedApp) -> Step<String> {
        let plain = serde_json::to_vec(self).map_err(|_| "oidc_flow")?;
        Ok(util::b64url(app.sealer.seal(FLOW_PLACE, &plain)))
    }
}

/// Fixed text for the audit log; the browser only learns that sign-in failed.
type Step<T> = Result<T, &'static str>;

fn provider(app: &SharedApp) -> Option<Provider> {
    Some(Provider {
        issuer: app.cfg.str("auth.oidc.issuer")?.to_string(),
        client_id: app.cfg.str("auth.oidc.client_id")?.to_string(),
        client_secret: claims::secret(app, app.cfg.str("auth.oidc.client_secret_env")?)?,
    })
}

pub fn configured(app: &SharedApp) -> bool {
    provider(app).is_some()
}

/// Name shown on the sign-in button.
pub fn name(app: &SharedApp) -> Option<String> {
    let issuer = provider(app)?.issuer;
    let host = Url::parse(&issuer).ok().and_then(|u| u.host_str().map(str::to_string));
    app.cfg.str("auth.oidc.name").map(str::to_string).or(host).or(Some(issuer))
}

pub async fn start(
    AppState(app): AppState<SharedApp>,
    client: Client,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let next = safe_next(query.get("next").map(String::as_str));
    begin(&app, &client, next).await.unwrap_or_else(|why| failed(&app, &client, why))
}

pub async fn callback(
    AppState(app): AppState<SharedApp>,
    client: Client,
    Query(query): Query<HashMap<String, String>>,
) -> AuthResult {
    let next = match finish(&app, &client, &query).await {
        Ok(next) => next,
        Err(why) => return Ok(failed(&app, &client, why)),
    };
    let token = app.store.tx(|tx| open_session(tx, &client, "oidc", None))?;
    let cookies = [set_cookie(SESSION_COOKIE, &token, SESSION_LIFE), set_cookie(FLOW_COOKIE, "", 0.0)];
    Ok((AppendHeaders(cookies), see_other(&next, "same-origin")).into_response())
}

fn failed(app: &SharedApp, client: &Client, why: &'static str) -> Response {
    record_refusal(app, client, "auth_failure", why);
    let clear = AppendHeaders([set_cookie(FLOW_COOKIE, "", 0.0)]);
    (clear, see_other("/login?error=oidc_failed", "no-referrer")).into_response()
}

async fn begin(app: &SharedApp, client: &Client, next: String) -> Step<Response> {
    let provider = provider(app).ok_or("oidc_not_configured")?;
    let base = client.base.clone().ok_or("oidc_no_public_url")?;
    let discovery = discover(app, &provider).await.ok_or("oidc_discovery")?;
    let flow = Flow {
        state: util::token(32),
        nonce: util::token(32),
        verifier: util::token(32),
        next,
        expires_at: util::now() + FLOW_LIFE,
        base,
    };
    let mut url = endpoint(&discovery, "authorization_endpoint", &provider.issuer).ok_or("oidc_discovery")?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &provider.client_id),
        ("redirect_uri", &redirect_uri(&flow.base)),
        ("scope", "openid email"),
        ("state", &flow.state),
        ("nonce", &flow.nonce),
        ("code_challenge", &util::b64url(Sha256::digest(&flow.verifier))),
        ("code_challenge_method", "S256"),
    ]);
    let mut sealed = flow.seal(app)?;
    if FLOW_COOKIE.len() + sealed.len() > COOKIE_LIMIT {
        sealed = Flow { next: "/".into(), ..flow }.seal(app)?;
    }
    let cookie = set_cookie(FLOW_COOKIE, &sealed, FLOW_LIFE);
    Ok((AppendHeaders([cookie]), see_other(url.as_str(), "same-origin")).into_response())
}

async fn finish(app: &SharedApp, client: &Client, query: &HashMap<String, String>) -> Step<String> {
    let provider = provider(app).ok_or("oidc_not_configured")?;
    let flow = open_flow(app, client).ok_or("oidc_flow")?;
    if !query.get("state").is_some_and(|s| util::ct_eq(s, &flow.state)) {
        return Err("oidc_state");
    }
    if query.get("iss").is_some_and(|iss| *iss != provider.issuer) {
        return Err("oidc_issuer");
    }
    let code = query.get("code").ok_or("oidc_provider_refused")?;
    let discovery = discover(app, &provider).await.ok_or("oidc_discovery")?;
    let id_token = exchange(app, &provider, &discovery, &flow, code).await.ok_or("oidc_exchange")?;
    let jwks = endpoint(&discovery, "jwks_uri", &provider.issuer).ok_or("oidc_discovery")?;
    let algorithms = [Algorithm::RS256, Algorithm::ES256];
    let claims = jwt::verify(app, &id_token, jwks.as_str(), &algorithms, &provider.issuer, &provider.client_id)
        .await
        .ok_or("oidc_id_token")?;
    if !claims["nonce"].as_str().is_some_and(|n| util::ct_eq(n, &flow.nonce)) {
        return Err("oidc_nonce");
    }
    if !authorized_party_ok(&claims, &provider.client_id) {
        return Err("oidc_authorized_party");
    }
    if is_owner(app, &claims) { Ok(flow.next) } else { Err("oidc_not_owner") }
}

fn open_flow(app: &SharedApp, client: &Client) -> Option<Flow> {
    let sealed = util::b64url_decode(client.cookie(FLOW_COOKIE)?)?;
    let flow: Flow = serde_json::from_slice(&app.sealer.open(FLOW_PLACE, &sealed).ok()?).ok()?;
    (util::now() <= flow.expires_at && client.base.as_ref() == Some(&flow.base)).then_some(flow)
}

fn redirect_uri(base: &str) -> String {
    format!("{base}/auth/oidc/callback")
}

async fn discover(app: &SharedApp, provider: &Provider) -> Option<Arc<Value>> {
    let url = format!("{}/.well-known/openid-configuration", provider.issuer.trim_end_matches('/'));
    jwt::document(app, &url, |doc| doc["issuer"] == provider.issuer.as_str()).await
}

/// An endpoint of the discovery document. It must use HTTPS, except for a provider on this very machine.
pub(super) fn endpoint(discovery: &Value, name: &str, issuer: &str) -> Option<Url> {
    let url = Url::parse(discovery[name].as_str()?).ok()?;
    let local = || Url::parse(issuer).is_ok_and(|i| is_local_http(&i)) && is_local_http(&url);
    (url.scheme() == "https" || local()).then_some(url)
}

fn is_local_http(url: &Url) -> bool {
    url.scheme() == "http"
        && match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(name)) => name == "localhost",
            None => false,
        }
}

async fn exchange(app: &SharedApp, provider: &Provider, discovery: &Value, flow: &Flow, code: &str) -> Option<String> {
    let url = endpoint(discovery, "token_endpoint", &provider.issuer)?;
    let redirect_uri = redirect_uri(&flow.base);
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &redirect_uri),
        ("code_verifier", &flow.verifier),
    ];
    let request = app.net.api.post(url).header("accept", "application/json");
    let methods = discovery["token_endpoint_auth_methods_supported"].as_array();
    // Basic is the default of the specification when the provider lists nothing.
    let request = if methods.is_none_or(|m| m.iter().any(|m| m == "client_secret_basic")) {
        let encode = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        request.basic_auth(encode(&provider.client_id), Some(encode(&provider.client_secret)))
    } else {
        form.extend([("client_id", provider.client_id.as_str()), ("client_secret", &provider.client_secret)]);
        request
    };
    let res = request.form(&form).send().await.ok().filter(|r| r.status() == 200)?;
    let body: Value = res.json().await.ok()?;
    Some(body["id_token"].as_str()?.to_string())
}

/// `azp` names the client the token was made for; it is required when the token has several audiences.
fn authorized_party_ok(claims: &Value, client_id: &str) -> bool {
    match claims.get("azp") {
        Some(azp) => azp == client_id,
        None => claims["aud"].as_array().is_none_or(|aud| aud.len() == 1),
    }
}

fn is_owner(app: &SharedApp, claims: &Value) -> bool {
    let subject = claims["sub"].as_str().unwrap_or_default();
    let by_subject = !subject.is_empty() && list_setting(app, "auth.oidc.owner_subjects").iter().any(|s| s == subject);
    let email = claims["email"].as_str().filter(|_| claims["email_verified"] == true);
    by_subject || email.is_some_and(|e| is_owner_email(app, e))
}
