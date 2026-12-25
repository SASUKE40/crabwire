//! Verification of signed tokens from an identity provider, with a small cache of its published documents.

use crate::{app::SharedApp, util};
use futures::{FutureExt, future::BoxFuture, future::Shared};
use jsonwebtoken::{Algorithm, DecodingKey, Header, Validation, jwk::Jwk};
use serde_json::Value;
use std::sync::Arc;

/// How long a document is reused.
const FRESH: f64 = 3600.0;
/// How long a document still serves while a newer one cannot be had.
const STALE: f64 = 86_400.0;
/// Least time between two requests for one document, whatever callers send.
const PAUSE: f64 = 30.0;

type Fetch = Shared<BoxFuture<'static, Option<Arc<Value>>>>;

pub struct Cached {
    started_at: f64,
    fetch: Fetch,
    /// The last document that arrived, and when it was asked for.
    good: Option<(f64, Arc<Value>)>,
}

/// JSON document of an identity provider. It is fetched again when the cached copy is old or not `usable`; parallel
/// requests share one fetch. A failed fetch leaves the earlier copy in use.
pub async fn document(app: &SharedApp, url: &str, usable: impl Fn(&Value) -> bool) -> Option<Arc<Value>> {
    let cache = || app.login.documents.lock().unwrap_or_else(|e| e.into_inner());
    let now = util::now();
    let good = |max_age: f64| {
        let (at, document) = cache().get(url)?.good.clone()?;
        (now - at < max_age && usable(&document)).then_some(document)
    };
    if let Some(document) = good(FRESH) {
        return Some(document);
    }
    let (started_at, fetch) = {
        let mut cache = cache();
        let last = cache.get(url);
        match last.filter(|c| now - c.started_at < PAUSE) {
            Some(running) => (running.started_at, running.fetch.clone()),
            None => {
                let good = last.and_then(|c| c.good.clone());
                let fetch = fetch(app.net.api.clone(), url.to_string()).boxed().shared();
                cache.insert(url.to_string(), Cached { started_at: now, fetch: fetch.clone(), good });
                (now, fetch)
            }
        }
    };
    if let Some(document) = fetch.await
        && let Some(cached) = cache().get_mut(url)
        && cached.good.as_ref().is_none_or(|(at, _)| *at < started_at)
    {
        cached.good = Some((started_at, document));
    }
    good(STALE)
}

async fn fetch(client: reqwest::Client, url: String) -> Option<Arc<Value>> {
    let res = client.get(&url).header("accept", "application/json").send().await.ok();
    let document = match res.filter(|r| r.status() == 200) {
        Some(res) => res.json().await.ok(),
        None => None,
    };
    // An error page in JSON must not take the place of a good document.
    let document = document.filter(|d: &Value| d["keys"].is_array() || d["issuer"].is_string()).map(Arc::new);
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

#[cfg(test)]
mod tests {
    use super::{super::tests, *};
    use axum::{Json, Router, http::StatusCode, routing::get};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_good_copy() {
        let up = Arc::new(AtomicBool::new(true));
        let answer = {
            let up = up.clone();
            async move || match up.load(Relaxed) {
                true => Ok(Json(json!({"keys": [{"kid": "k1"}]}))),
                false => Err(StatusCode::BAD_GATEWAY),
            }
        };
        let url = tests::serve(Router::new().route("/", get(answer))).await;
        let app = tests::app(json!({}));
        let has = async |kid: &str| document(&app, &url, |d| d["keys"][0]["kid"] == kid).await.is_some();
        let pass = |seconds: f64| {
            let mut all = app.login.documents.lock().unwrap();
            let cached = all.get_mut(&url).unwrap();
            cached.started_at -= seconds;
            cached.good.as_mut().unwrap().0 -= seconds;
        };
        assert!(has("k1").await);
        up.store(false, Relaxed);
        pass(PAUSE);
        assert!(!has("made-up").await);
        assert!(has("k1").await, "the failed refresh did no harm");
        pass(FRESH);
        assert!(has("k1").await, "an old copy is better than none");
        pass(STALE);
        assert!(!has("k1").await);
        up.store(true, Relaxed);
        pass(PAUSE);
        assert!(has("k1").await);
    }
}
