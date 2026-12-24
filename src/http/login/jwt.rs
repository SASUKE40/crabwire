//! Verification of signed tokens from an identity provider, with a small cache of its published documents.

use crate::{app::SharedApp, util};
use futures::{FutureExt, future::BoxFuture, future::Shared};
use jsonwebtoken::{Algorithm, DecodingKey, Header, Validation, jwk::Jwk};
use serde_json::Value;
use std::sync::Arc;

/// How long a document is reused.
const FRESH: f64 = 3600.0;
/// Least time between two requests for one document, whatever callers send.
const PAUSE: f64 = 30.0;

type Fetch = Shared<BoxFuture<'static, Option<Arc<Value>>>>;

pub struct Cached {
    started_at: f64,
    fetch: Fetch,
}

/// JSON document of an identity provider. It is fetched again when the cached copy is old or not `usable`;
/// parallel requests share one fetch.
pub async fn document(app: &SharedApp, url: &str, usable: impl Fn(&Value) -> bool) -> Option<Arc<Value>> {
    let cache = || app.login.documents.lock().unwrap_or_else(|e| e.into_inner());
    let now = util::now();
    let cached = cache().get(url).map(|c| (now - c.started_at, c.fetch.clone()));
    if let Some((age, fetch)) = cached
        && age < FRESH
    {
        let document = fetch.await.filter(|d| usable(d));
        if document.is_some() || age < PAUSE {
            return document;
        }
    }
    let fetch = {
        let mut cache = cache();
        match cache.get(url).filter(|c| now - c.started_at < PAUSE) {
            Some(running) => running.fetch.clone(),
            None => {
                let fetch = fetch(app.net.api.clone(), url.to_string()).boxed().shared();
                cache.insert(url.to_string(), Cached { started_at: now, fetch: fetch.clone() });
                fetch
            }
        }
    };
    fetch.await.filter(|d| usable(d))
}

async fn fetch(client: reqwest::Client, url: String) -> Option<Arc<Value>> {
    let res = client.get(&url).header("accept", "application/json").send().await.ok();
    let document = match res.filter(|r| r.status() == 200) {
        Some(res) => res.json().await.ok().map(Arc::new),
        None => None,
    };
    if document.is_none() {
        tracing::warn!(url, "identity provider document could not be read");
    }
    document
}

fn find_key(set: &Value, header: &Header) -> Option<Jwk> {
    let kty = if header.alg == Algorithm::ES256 { "EC" } else { "RSA" };
    let mut keys = set["keys"].as_array()?.iter().filter(|k| {
        k["kty"] == kty && k["use"] != "enc" && header.kid.as_ref().is_none_or(|kid| k["kid"] == kid.as_str())
    });
    let key = keys.next()?;
    // Without a key id the choice must be unambiguous.
    if header.kid.is_none() && keys.next().is_some() {
        return None;
    }
    serde_json::from_value(key.clone()).ok()
}

/// Claims of a token whose signature, issuer, audience and expiry are right.
pub async fn verify(
    app: &SharedApp,
    token: &str,
    jwks_url: &str,
    algorithms: &[Algorithm],
    issuer: &str,
    audience: &str,
) -> Option<Value> {
    let header = jsonwebtoken::decode_header(token).ok().filter(|h| algorithms.contains(&h.alg))?;
    let set = document(app, jwks_url, |set| find_key(set, &header).is_some()).await?;
    let key = DecodingKey::from_jwk(&find_key(&set, &header)?).ok()?;
    let mut rules = Validation::new(header.alg);
    rules.set_issuer(&[issuer]);
    rules.set_audience(&[audience]);
    rules.set_required_spec_claims(&["exp", "iss", "aud"]);
    rules.validate_nbf = true;
    rules.leeway = 30;
    Some(jsonwebtoken::decode::<Value>(token, &key, &rules).ok()?.claims)
}
