//! bb servers: pairing this instance as a device, DPoP proofs (RFC 9449) and messages to threads.

use super::{
    http::{Fail, SMALL, call, failed, id_of, unavailable, unclear},
    register::is_test_server,
    wake::{Job, TIMEOUT},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{claims, wakes::Fired},
    util,
};
use reqwest::{Method, RequestBuilder};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TITLE: &str = "bb";
/// Access that ends sooner is renewed before it is used.
const SPARE_S: f64 = 30.0;

/// What a paired device keeps, sealed as one credential.
#[derive(Serialize, Deserialize)]
struct Access {
    /// PKCS#8, Base64.
    key: String,
    token: String,
    /// Unix seconds.
    expires_at: f64,
}

fn broken(_: impl std::fmt::Debug) -> Error {
    Error::internal("the key of a paired bb device cannot be used")
}

struct Device {
    pair: EcdsaKeyPair,
    pkcs8: Vec<u8>,
}

impl Device {
    fn new() -> Result<Self> {
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(broken)?;
        Self::load(key.as_ref().to_vec())
    }

    fn load(pkcs8: Vec<u8>) -> Result<Self> {
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).map_err(broken)?;
        Ok(Self { pair, pkcs8 })
    }

    /// A proof for one request. `htu` is the address without query and fragment.
    fn proof(&self, method: &Method, htu: &str, token: Option<&str>, now: f64) -> Result<String> {
        // Uncompressed point: 0x04, x, y.
        let point = self.pair.public_key().as_ref();
        let (x, y) = point.get(1..65).ok_or_else(|| broken("point"))?.split_at(32);
        let jwk = json!({"kty": "EC", "crv": "P-256", "x": util::b64url(x), "y": util::b64url(y)});
        let header = json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": jwk});
        let mut claims = json!({"jti": util::token(16), "htm": method.as_str(), "htu": htu, "iat": now as i64});
        if let Some(token) = token {
            claims["ath"] = util::b64url(Sha256::digest(token)).into();
        }
        let signed = format!("{}.{}", util::b64url(header.to_string()), util::b64url(claims.to_string()));
        let signature = self.pair.sign(&SystemRandom::new(), signed.as_bytes()).map_err(broken)?;
        Ok(format!("{signed}.{}", util::b64url(signature.as_ref())))
    }

    /// The access in an answer: `accessToken` and `accessTokenExpiresAt` in milliseconds.
    fn access(&self, answer: &Value) -> Option<Access> {
        let token = answer["accessToken"].as_str().filter(|t| t.bytes().all(|b| b.is_ascii_graphic()))?;
        let expires_at = answer["accessTokenExpiresAt"].as_f64()? / 1000.0;
        Some(Access { key: util::b64(&self.pkcs8), token: token.into(), expires_at })
    }
}

/// Redeems a pairing code with a new key. Returns the credential to store.
pub(super) async fn pair(app: &SharedApp, url: &str, code: &str, agent: &str) -> Result<String> {
    let device = Device::new()?;
    let to = format!("{url}/api/v1/access/pairings/redeem");
    let proof = device.proof(&Method::POST, &to, None, util::now())?;
    let body = json!({"kind": "device", "code": code, "label": format!("crabwire ({agent})")});
    let request = app.net.public.post(&to).timeout(TIMEOUT).header("DPoP", proof).json(&body);
    let answer = call(request, code, SMALL).await.map_err(|e| match &e {
        Fail::Status { status: 429, .. } => Error::rate_limited("bb got too many wrong codes. Wait a few minutes."),
        Fail::Status { status: 400..=404, .. } => {
            Error::invalid("bb did not accept this pairing code. Make a new one and try again.")
        }
        _ => Error::upstream(e.message(TITLE)),
    })?;
    let access = device.access(&answer).ok_or_else(|| Error::upstream(Fail::Unreadable.message(TITLE)))?;
    Ok(serde_json::to_string(&access)?)
}

/// A connection to one bb server for one wake.
struct Connection<'a> {
    job: &'a Job<'a>,
    device: Device,
    token: String,
    url: &'a str,
}

/// Why nothing was sent.
enum Refused {
    Request(Fail),
    /// The stored access is unusable.
    Access,
}

impl Refused {
    fn fired(&self) -> Fired {
        match self {
            Self::Request(e) => e.before_work(),
            Self::Access => unavailable(),
        }
    }
}

impl<'a> Connection<'a> {
    async fn open(job: &'a Job<'a>, url: &'a str) -> Result<Self, Refused> {
        let access: Access = serde_json::from_str(&job.key.value).map_err(|_| Refused::Access)?;
        let key = util::b64_decode(&access.key).ok_or(Refused::Access)?;
        let device = Device::load(key).map_err(|_| Refused::Access)?;
        let mut out = Self { job, device, token: access.token, url };
        if access.expires_at - util::now() < SPARE_S {
            out.renew().await?;
        }
        Ok(out)
    }

    async fn renew(&mut self) -> Result<(), Refused> {
        let request = self.request(Method::POST, "access/token").ok_or(Refused::Access)?;
        let answer = self.job.call(request).await.map_err(Refused::Request)?;
        let access = self.device.access(&answer).ok_or(Refused::Request(Fail::Unreadable))?;
        let saved = serde_json::to_string(&access).map_err(Error::from);
        // Unsaved access still works for this wake; the next one renews again.
        if let Err(e) = saved.and_then(|text| claims::store_secret(self.job.app, &self.job.key.env, &text)) {
            tracing::warn!("renewed bb access not saved: {e}");
        }
        self.token = access.token;
        Ok(())
    }

    /// `None` when the key cannot sign.
    fn request(&self, method: Method, path: &str) -> Option<RequestBuilder> {
        let to = format!("{}/api/v1/{path}", self.url);
        let proof = self.device.proof(&method, &to, Some(&self.token), util::now()).ok()?;
        let request = self.job.app.net.public.request(method, to).timeout(TIMEOUT);
        Some(request.header("Authorization", format!("DPoP {}", self.token)).header("DPoP", proof))
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, Refused> {
        let request = self.request(Method::POST, path).ok_or(Refused::Access)?;
        let request = request.header("Idempotency-Key", self.job.idempotency()).json(&body);
        self.job.call(request).await.map_err(Refused::Request)
    }
}

pub(super) async fn wake(job: &Job<'_>) -> Fired {
    let r = job.registration;
    let Some(url) = r.url.as_deref().filter(|u| u.starts_with("https://") || is_test_server(u)) else {
        return failed("http_refused");
    };
    let bb = match Connection::open(job, url).await {
        Ok(bb) => bb,
        Err(e) => return e.fired(),
    };
    let input = json!([{"type": "text", "text": job.text, "mentions": []}]);
    let (path, body) = match &r.session {
        Some(thread) => {
            let Some(look) = bb.request(Method::GET, &format!("threads/{thread}")) else { return unavailable() };
            if let Err(e) = job.call(look).await {
                return e.before_work();
            }
            (format!("threads/{thread}/send"), json!({"input": input, "mode": "queue-if-active"}))
        }
        None => {
            let mut body = json!({
                "input": input, "projectId": r.workspace, "origin": "sdk", "environment": {"type": "project-default"},
            });
            if let Some(provider) = &r.provider {
                body["providerId"] = provider.as_str().into();
            }
            ("threads".to_string(), body)
        }
    };
    let answer = match bb.post(&path, body).await {
        Ok(answer) => answer,
        Err(Refused::Request(e)) => return e.fired(false),
        Err(Refused::Access) => return unavailable(),
    };
    match r.session.clone().or_else(|| id_of(&answer["id"]).or_else(|| id_of(&answer["thread"]["id"]))) {
        Some(thread) => {
            if r.session.is_none() {
                job.keep(&thread);
            }
            Fired::Ok(json!({"session": thread}))
        }
        None => unclear("provider_error"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

    /// Checks a proof the way RFC 9449 asks a server to. Returns the public key's `x`.
    pub fn check(proof: &str, method: &str, htu: &str, token: Option<&str>) -> String {
        let parts: Vec<&str> = proof.split('.').collect();
        let part = |n: usize| util::b64url_decode(parts[n]).unwrap();
        let (header, claims): (Value, Value) =
            (serde_json::from_slice(&part(0)).unwrap(), serde_json::from_slice(&part(1)).unwrap());
        assert_eq!((&header["typ"], &header["alg"]), (&json!("dpop+jwt"), &json!("ES256")));
        assert!(header["jwk"].get("d").is_none());
        assert_eq!((claims["htm"].as_str(), claims["htu"].as_str()), (Some(method), Some(htu)));
        assert!((claims["iat"].as_f64().unwrap() - util::now()).abs() < 60.0 && claims["jti"].is_string());
        let ath = token.map(|t| util::b64url(Sha256::digest(t)));
        assert_eq!(claims["ath"].as_str(), ath.as_deref());
        let coordinate = |k: &str| util::b64url_decode(header["jwk"][k].as_str().unwrap()).unwrap();
        let point = [vec![4], coordinate("x"), coordinate("y")].concat();
        let signed = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point).verify(signed.as_bytes(), &part(2)).unwrap();
        header["jwk"]["x"].as_str().unwrap().into()
    }

    #[test]
    fn proofs_verify_and_survive_storage() {
        let device = Device::new().unwrap();
        let proof = |d: &Device| d.proof(&Method::GET, "https://bb.example.com/a", Some("tok"), util::now()).unwrap();
        let first = check(&proof(&device), "GET", "https://bb.example.com/a", Some("tok"));
        let again = Device::load(device.pkcs8.clone()).unwrap();
        assert_eq!(check(&proof(&again), "GET", "https://bb.example.com/a", Some("tok")), first);
        let answer = json!({"accessToken": "tok", "accessTokenExpiresAt": 1_900_000_000_000_i64});
        assert_eq!(device.access(&answer).unwrap().expires_at, 1_900_000_000.0);
    }
}
