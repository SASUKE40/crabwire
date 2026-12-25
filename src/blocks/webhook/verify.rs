//! The ways an incoming request proves its origin (docs/spec/30 C.3). Everything is checked over the raw body.

use super::store::Inbound;
use crate::util;
use axum::http::{HeaderMap, HeaderName, header};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::Sha1;

const MAX_SIGNATURES: usize = 8;
const MAX_STRIPE_ITEMS: usize = 32;
pub const DEFAULT_HEADER: &str = "X-Signature-256";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scheme {
    Stripe,
    Linear,
    Sentry,
    Standard,
    HmacSha256,
    HmacSha1,
    Bearer,
    Path,
}

impl Scheme {
    pub fn parse(text: &str) -> Option<Self> {
        let name = text.trim().to_lowercase();
        match name.as_str() {
            "svix" | "standard-webhooks" => Some(Self::Standard),
            _ => serde_json::from_value(name.into()).ok(),
        }
    }
    /// A plain body signature whose header and encoding the owner describes.
    pub fn is_generic(self) -> bool {
        matches!(self, Self::HmacSha256 | Self::HmacSha1)
    }
    /// The secret is made here and sent as it is. Such requests carry nothing that tells a repeat from a new event.
    pub fn is_token(self) -> bool {
        matches!(self, Self::Bearer | Self::Path)
    }
    /// Seconds a signed timestamp may be off, for schemes that sign one.
    pub fn tolerance(self) -> Option<i64> {
        match self {
            Self::Stripe | Self::Standard => Some(300),
            Self::Linear => Some(60),
            _ => None,
        }
    }
}

/// One request as it came in.
pub struct Request<'a> {
    pub headers: &'a HeaderMap,
    /// Second segment of the path.
    pub segment: Option<&'a str>,
    pub body: &'a [u8],
}

impl Request<'_> {
    /// Trimmed value of a header; an empty or non-ASCII one counts as missing.
    pub fn header(&self, name: impl header::AsHeaderName) -> Option<&str> {
        self.headers.get(name)?.to_str().ok().map(str::trim).filter(|v| !v.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    MissingSignature,
    InvalidSignature,
    MissingTimestamp,
    OutsideTolerance,
    MissingDeliveryId,
    MissingToken,
    InvalidToken,
    /// Answered like a hook that does not exist.
    Path,
}

impl Failure {
    /// For the owner only: the sender gets the same answer for each.
    pub fn reason(self) -> &'static str {
        match self {
            Self::MissingSignature => "missing signature",
            Self::InvalidSignature => "invalid signature",
            Self::MissingTimestamp => "missing timestamp",
            Self::OutsideTolerance => "timestamp outside tolerance",
            Self::MissingDeliveryId => "missing delivery id",
            Self::MissingToken => "missing bearer token",
            Self::InvalidToken => "invalid bearer token",
            Self::Path => "wrong path secret",
        }
    }
    /// Another secret could have made the difference.
    fn depends_on_secret(self) -> bool {
        matches!(self, Self::InvalidSignature | Self::InvalidToken | Self::Path)
    }
}

/// What a verified request says about its identity.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Proof {
    /// Requests with the same key are one event.
    pub key: Option<String>,
    /// The provider's own id of the delivery.
    pub delivery: Option<String>,
}

/// `[!-~]{1,128}`
pub fn valid_delivery_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| (b'!'..=b'~').contains(&b))
}

/// Whether a secret can be used with this scheme at all.
pub fn is_usable(scheme: Scheme, secret: &str) -> bool {
    scheme != Scheme::Standard || standard_key(secret).is_some()
}

/// Tries each secret in turn, but only while the failure can be the fault of the secret. The first failure counts.
pub fn verify(hook: &Inbound, secrets: &[String], r: &Request, now_ms: i64) -> Result<Proof, Failure> {
    let mut first = None;
    for secret in secrets {
        match check(hook, secret, r, now_ms) {
            Ok(proof) => return Ok(proof),
            Err(e) if !e.depends_on_secret() => return Err(first.unwrap_or(e)),
            Err(e) => drop(first.get_or_insert(e)),
        }
    }
    Err(first.unwrap_or(Failure::MissingSignature))
}

fn check(hook: &Inbound, secret: &str, r: &Request, now_ms: i64) -> Result<Proof, Failure> {
    if r.segment.is_some() && hook.verify != Scheme::Path {
        return Err(Failure::Path);
    }
    let tolerance = hook.tolerance_s.or(hook.verify.tolerance()).unwrap_or_default();
    match hook.verify {
        Scheme::Stripe => stripe(secret, r, now_ms / 1000, tolerance),
        Scheme::Linear => linear(secret, r, now_ms, tolerance),
        Scheme::Sentry => {
            check_hex(r, "sentry-hook-signature", secret)?;
            Ok(Proof { key: Some(body_key(r)), delivery: delivery_header(r, "request-id") })
        }
        Scheme::Standard => standard(secret, r, now_ms / 1000, tolerance),
        Scheme::HmacSha256 | Scheme::HmacSha1 => generic(hook, secret, r),
        Scheme::Bearer => bearer(secret, r),
        Scheme::Path => match r.segment {
            Some(given) if util::ct_eq(given, secret) => Ok(Proof::default()),
            _ => Err(Failure::Path),
        },
    }
}

fn body_key(r: &Request) -> String {
    format!("body:{}", util::sha256_hex(r.body))
}

fn id_key(id: &str) -> String {
    format!("id:{id}")
}

fn delivery_header(r: &Request, name: &'static str) -> Option<String> {
    r.header(name).filter(|id| valid_delivery_id(id)).map(str::to_string)
}

fn signed(parts: &[&str], body: &[u8]) -> Vec<u8> {
    let mut out = parts.concat().into_bytes();
    out.extend_from_slice(body);
    out
}

/// Seconds of a timestamp of 1 to 16 digits.
fn seconds(text: &str) -> Option<i64> {
    let digits = (1..=16).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| text.parse().ok()).flatten()
}

fn check_age(now: i64, at: i64, tolerance: i64) -> Result<(), Failure> {
    if now.abs_diff(at) <= tolerance.unsigned_abs() { Ok(()) } else { Err(Failure::OutsideTolerance) }
}

/// Looks at every candidate, so the time taken does not tell which one came close.
fn any_equal<'a>(candidates: impl Iterator<Item = &'a str>, expected: &str) -> Result<(), Failure> {
    let found = candidates.take(MAX_SIGNATURES).fold(false, |ok, c| ok | util::ct_eq(c, expected));
    if found { Ok(()) } else { Err(Failure::InvalidSignature) }
}

fn stripe(secret: &str, r: &Request, now: i64, tolerance: i64) -> Result<Proof, Failure> {
    let header = r.header("stripe-signature").ok_or(Failure::MissingSignature)?;
    let (mut timestamp, mut signatures) = (None, vec![]);
    for (name, value) in header.split(',').take(MAX_STRIPE_ITEMS).filter_map(|item| item.trim().split_once('=')) {
        match name {
            "t" => timestamp = Some(value),
            "v1" if !value.is_empty() => signatures.push(value),
            _ => {}
        }
    }
    if signatures.is_empty() {
        return Err(Failure::MissingSignature);
    }
    let timestamp = timestamp.ok_or(Failure::MissingTimestamp)?;
    let expected = hex::encode(util::hmac_sha256(secret.as_bytes(), &signed(&[timestamp, "."], r.body)));
    any_equal(signatures.into_iter(), &expected)?;
    check_age(now, seconds(timestamp).ok_or(Failure::MissingTimestamp)?, tolerance)?;
    let body: Value = serde_json::from_slice(r.body).unwrap_or_default();
    let id = body["id"].as_str().filter(|id| valid_delivery_id(id));
    let key = id.map_or_else(|| format!("{timestamp}:{}", body_key(r)), id_key);
    Ok(Proof { key: Some(key), delivery: id.map(str::to_string) })
}

/// A header that holds the hex HMAC-SHA256 of the body, in any case.
fn check_hex(r: &Request, name: &'static str, secret: &str) -> Result<(), Failure> {
    let given = r.header(name).ok_or(Failure::MissingSignature)?.to_ascii_lowercase();
    any_equal([given.as_str()].into_iter(), &hex::encode(util::hmac_sha256(secret.as_bytes(), r.body)))
}

fn linear(secret: &str, r: &Request, now_ms: i64, tolerance: i64) -> Result<Proof, Failure> {
    check_hex(r, "linear-signature", secret)?;
    let body: Value = serde_json::from_slice(r.body).unwrap_or_default();
    let at = body["webhookTimestamp"].as_i64().ok_or(Failure::MissingTimestamp)?;
    check_age(now_ms, at, tolerance * 1000)?;
    Ok(Proof { key: Some(body_key(r)), delivery: delivery_header(r, "linear-delivery") })
}

/// Signing key of a Standard Webhooks secret: decoded after `whsec_`, else the text itself.
pub fn standard_key(secret: &str) -> Option<Vec<u8>> {
    match secret.strip_prefix("whsec_") {
        Some(encoded) => STANDARD.decode(encoded).ok().filter(|key| !key.is_empty()),
        None => Some(secret.as_bytes().to_vec()),
    }
}

fn standard(secret: &str, r: &Request, now: i64, tolerance: i64) -> Result<Proof, Failure> {
    let ours = r.headers.contains_key("webhook-signature");
    let names = if ours {
        ["webhook-id", "webhook-timestamp", "webhook-signature"]
    } else {
        ["svix-id", "svix-timestamp", "svix-signature"]
    };
    let [id, timestamp, signatures] = names.map(|n| r.header(n));
    let signatures = signatures.ok_or(Failure::MissingSignature)?;
    let id = id.filter(|id| valid_delivery_id(id)).ok_or(Failure::MissingDeliveryId)?;
    let timestamp = timestamp.ok_or(Failure::MissingTimestamp)?;
    let at = seconds(timestamp).ok_or(Failure::MissingTimestamp)?;
    let key = standard_key(secret).ok_or(Failure::InvalidSignature)?;
    let expected = util::b64(util::hmac_sha256(&key, &signed(&[id, ".", timestamp, "."], r.body)));
    any_equal(signatures.split_whitespace().filter_map(|s| s.strip_prefix("v1,")), &expected)?;
    check_age(now, at, tolerance)?;
    Ok(Proof { key: Some(id_key(id)), delivery: Some(id.to_string()) })
}

fn generic(hook: &Inbound, secret: &str, r: &Request) -> Result<Proof, Failure> {
    let name = hook.header.as_deref().unwrap_or(DEFAULT_HEADER);
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| Failure::MissingSignature)?;
    let given = r.header(name).ok_or(Failure::MissingSignature)?;
    let prefix = hook.prefix.as_deref().unwrap_or_default();
    // Header values are ASCII here, so the length of the prefix is a character boundary.
    let (head, given) = given.split_at_checked(prefix.len()).ok_or(Failure::InvalidSignature)?;
    if !head.eq_ignore_ascii_case(prefix) {
        return Err(Failure::InvalidSignature);
    }
    let given = if hook.base64 { given.to_string() } else { given.to_ascii_lowercase() };
    any_equal([given.as_str()].into_iter(), &body_mac(hook, secret, r.body))?;
    Ok(Proof { key: Some(body_key(r)), delivery: None })
}

/// What the generic schemes put behind the prefix.
pub fn body_mac(hook: &Inbound, secret: &str, body: &[u8]) -> String {
    let mac = match hook.verify {
        Scheme::HmacSha1 => hmac_sha1(secret.as_bytes(), body),
        _ => util::hmac_sha256(secret.as_bytes(), body),
    };
    if hook.base64 { util::b64(mac) } else { hex::encode(mac) }
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn bearer(secret: &str, r: &Request) -> Result<Proof, Failure> {
    let value = r.header(header::AUTHORIZATION).ok_or(Failure::MissingToken)?;
    let (scheme, token) = value.split_once(char::is_whitespace).unwrap_or((value, ""));
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Failure::MissingToken);
    }
    if util::ct_eq(token, secret) { Ok(Proof::default()) } else { Err(Failure::InvalidToken) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"{"id":"evt_1","type":"invoice.paid"}"#;
    const STRIPE: &str = "4aa90aa69730f112c87accbf54203d1076675eae3b18a5cb82b5ab9e7f5cd5bc";
    const STANDARD_SECRET: &str = concat!("whsec_", "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=");
    const STANDARD_SIGNATURE: &str = "v1,to16Mzm4/TY63XmwE+YR2/y5x0pwADouY97Cov+jd+w=";
    const SHA256: &str = "f871ae8a02cccd9b2c4ea67bac9055664f949f089a0b12c17a03a40e6ba5e1b3";
    const T: i64 = 1_700_000_000;

    fn hook(verify: Scheme) -> Inbound {
        Inbound {
            verify,
            to: "agent:claude".into(),
            header: None,
            prefix: None,
            base64: false,
            tolerance_s: None,
            fields: vec![],
            template: None,
            event_field: None,
        }
    }

    fn headers(list: &[(&'static str, &str)]) -> HeaderMap {
        list.iter().map(|(k, v)| (HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    fn run(
        hook: &Inbound,
        secrets: &[&str],
        list: &[(&'static str, &str)],
        body: &str,
        now: i64,
    ) -> Result<Proof, Failure> {
        let secrets: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
        verify(hook, &secrets, &Request { headers: &headers(list), segment: None, body: body.as_bytes() }, now * 1000)
    }

    #[test]
    fn stripe_signatures() {
        let hook = hook(Scheme::Stripe);
        let go = |value: &str, body: &str, now| run(&hook, &["whsec_test"], &[("stripe-signature", value)], body, now);
        let good = format!("t={T},v1={STRIPE}");
        let proof = go(&good, BODY, T).unwrap();
        assert_eq!((proof.key.as_deref(), proof.delivery.as_deref()), (Some("id:evt_1"), Some("evt_1")));
        assert!(go(&format!("t=1, t={T} , v0=x, v1=bad,v1={STRIPE}"), BODY, T).is_ok(), "the last t and any v1 count");
        for now in [T - 300, T + 300] {
            assert!(go(&good, BODY, now).is_ok());
        }
        for now in [T - 301, T + 301] {
            assert_eq!(go(&good, BODY, now), Err(Failure::OutsideTolerance));
        }
        assert_eq!(go(&good, &BODY.replace('1', "2"), T), Err(Failure::InvalidSignature));
        assert_eq!(go(&format!("t={T},v1={}", STRIPE.to_uppercase()), BODY, T), Err(Failure::InvalidSignature));
        let ninth = format!("t={T},{}v1={STRIPE}", "v1=bad,".repeat(8));
        assert_eq!(go(&ninth, BODY, T), Err(Failure::InvalidSignature));
        assert_eq!(go(&format!("t={T},{}v1={STRIPE}", "x=1,".repeat(31)), BODY, T), Err(Failure::MissingSignature));
        assert_eq!(go("", BODY, T), Err(Failure::MissingSignature));
        assert_eq!(go(&format!("v1={STRIPE}"), BODY, T), Err(Failure::MissingTimestamp));
        assert_eq!(run(&hook, &["whsec_test"], &[], BODY, T), Err(Failure::MissingSignature));
        // Without an event id the timestamp is part of the key.
        let mac = hex::encode(util::hmac_sha256(b"whsec_test", format!("{T}.{{}}").as_bytes()));
        let proof = go(&format!("t={T},v1={mac}"), "{}", T).unwrap();
        assert!(proof.key.unwrap().starts_with("1700000000:body:") && proof.delivery.is_none());
    }

    #[test]
    fn standard_signatures() {
        let hook = hook(Scheme::Standard);
        let t = T.to_string();
        let go = |prefix: &str, signature: &str, now| {
            let names = if prefix == "svix" {
                ["svix-id", "svix-timestamp", "svix-signature"]
            } else {
                ["webhook-id", "webhook-timestamp", "webhook-signature"]
            };
            let list = [(names[0], "msg_1"), (names[1], t.as_str()), (names[2], signature)];
            run(&hook, &[STANDARD_SECRET], &list, BODY, now)
        };
        for prefix in ["webhook", "svix"] {
            let proof = go(prefix, STANDARD_SIGNATURE, T).unwrap();
            assert_eq!((proof.key.as_deref(), proof.delivery.as_deref()), (Some("id:msg_1"), Some("msg_1")));
        }
        assert!(go("svix", &format!("v1a,zzz v2,x v1,bad {STANDARD_SIGNATURE}"), T + 300).is_ok());
        assert_eq!(go("svix", STANDARD_SIGNATURE, T + 301), Err(Failure::OutsideTolerance));
        assert_eq!(go("svix", &STANDARD_SIGNATURE.replace("v1,", "v1a,"), T), Err(Failure::InvalidSignature));
        assert_eq!(
            go("svix", &format!("{}{STANDARD_SIGNATURE}", "v1,x ".repeat(8)), T),
            Err(Failure::InvalidSignature)
        );

        let svix = ("svix-signature", STANDARD_SIGNATURE);
        let (id, at) = (("svix-id", "msg_1"), ("svix-timestamp", t.as_str()));
        let secret = [STANDARD_SECRET];
        // The prefixes are never mixed: `webhook-id` alone changes nothing.
        assert!(run(&hook, &secret, &[id, at, svix, ("webhook-id", "msg_9")], BODY, T).is_ok());
        let mixed = [id, at, ("webhook-signature", STANDARD_SIGNATURE)];
        assert_eq!(run(&hook, &secret, &mixed, BODY, T), Err(Failure::MissingDeliveryId));
        assert_eq!(run(&hook, &secret, &[id, svix], BODY, T), Err(Failure::MissingTimestamp));
        let long = [id, ("svix-timestamp", "17000000000000000"), svix];
        assert_eq!(run(&hook, &secret, &long, BODY, T), Err(Failure::MissingTimestamp));

        let raw = util::b64(util::hmac_sha256(b"plain secret", format!("msg_1.{T}.{BODY}").as_bytes()));
        let signature = format!("v1,{raw}");
        assert!(run(&hook, &["plain secret"], &[id, at, ("svix-signature", &signature)], BODY, T).is_ok());
        assert!(is_usable(Scheme::Standard, STANDARD_SECRET) && is_usable(Scheme::Standard, "plain"));
        assert!(!is_usable(Scheme::Standard, "whsec_***") && is_usable(Scheme::Stripe, "whsec_***"));
    }

    #[test]
    fn linear_signatures() {
        let hook = hook(Scheme::Linear);
        let secret = "lin_secret";
        let body = r#"{"type":"Issue","action":"create","webhookTimestamp":1700000000000}"#;
        let good = "4f5b899cecdd462e6382afe3cb613db6b834ece216727416c53738abb9161fea";
        let list = [("linear-signature", good), ("linear-delivery", "d-1")];
        assert_eq!(run(&hook, &[secret], &list, body, T + 60).unwrap().delivery.as_deref(), Some("d-1"));
        assert!(run(&hook, &[secret], &[("linear-signature", &good.to_uppercase())], body, T - 60).is_ok());
        for now in [T - 61, T + 61] {
            assert_eq!(run(&hook, &[secret], &list, body, now), Err(Failure::OutsideTolerance));
        }
        assert_eq!(run(&hook, &["other"], &list, body, T), Err(Failure::InvalidSignature));
        for stamp in [r#""1700000000000""#, "1700000000000.0", "true", "null"] {
            let body = format!(r#"{{"webhookTimestamp":{stamp}}}"#);
            let mac = hex::encode(util::hmac_sha256(secret.as_bytes(), body.as_bytes()));
            let got = run(&hook, &[secret], &[("linear-signature", &mac)], &body, T);
            assert_eq!(got, Err(Failure::MissingTimestamp), "{stamp}");
        }
    }

    #[test]
    fn body_signatures() {
        let sentry = [("sentry-hook-signature", SHA256), ("request-id", "a b")];
        let proof = run(&hook(Scheme::Sentry), &["topsecret"], &sentry, BODY, 0).unwrap();
        assert_eq!((proof.key.unwrap(), proof.delivery), (format!("body:{}", util::sha256_hex(BODY)), None));

        let plain = hook(Scheme::HmacSha256);
        assert!(run(&plain, &["topsecret"], &[("x-signature-256", &SHA256.to_uppercase())], BODY, 0).is_ok());
        let prefixed = Inbound { header: Some("X-Hub-Sig".into()), prefix: Some("sha256=".into()), ..plain.clone() };
        let go = |value: &str| run(&prefixed, &["topsecret"], &[("x-hub-sig", value)], BODY, 0);
        assert!(go(&format!("SHA256={SHA256}")).is_ok());
        for bad in [SHA256, "sha256=", "sha", "sha256=00"] {
            assert_eq!(go(bad), Err(Failure::InvalidSignature), "{bad}");
        }
        assert_eq!(go(""), Err(Failure::MissingSignature));

        let sha1 = Inbound { base64: true, ..hook(Scheme::HmacSha1) };
        let go = |value: &str| run(&sha1, &["topsecret"], &[("x-signature-256", value)], BODY, 0);
        assert!(go("+Hl6N2TNFpRNGTTWHDHgtU9+LRc=").is_ok());
        assert_eq!(go("+hl6N2TNFpRNGTTWHDHgtU9+LRc="), Err(Failure::InvalidSignature));
    }

    #[test]
    fn tokens() {
        let bearer = hook(Scheme::Bearer);
        let go = |value: &str| run(&bearer, &["s3cret"], &[("authorization", value)], BODY, 0);
        assert_eq!(go("bEARER   s3cret "), Ok(Proof::default()));
        assert_eq!(go("Bearer nope"), Err(Failure::InvalidToken));
        for missing in ["", "Bearer", "Basic s3cret"] {
            assert_eq!(go(missing), Err(Failure::MissingToken), "{missing}");
        }
        let path = |verify, segment| {
            let r = Request { headers: &headers(&[("authorization", "Bearer s")]), segment, body: b"" };
            super::verify(&hook(verify), &["s".into()], &r, 0)
        };
        assert!(path(Scheme::Path, Some("s")).is_ok());
        for segment in [None, Some("x"), Some("")] {
            assert_eq!(path(Scheme::Path, segment), Err(Failure::Path));
        }
        assert_eq!(path(Scheme::Bearer, Some("s")), Err(Failure::Path));
    }

    #[test]
    fn the_previous_secret_is_tried_only_when_the_secret_was_wrong() {
        let hook = hook(Scheme::Stripe);
        let good = format!("t={T},v1={STRIPE}");
        let go = |value: &str, now| run(&hook, &["new", "whsec_test"], &[("stripe-signature", value)], BODY, now);
        assert!(go(&good, T).is_ok());
        assert_eq!(go("t=1", T), Err(Failure::MissingSignature));
        assert_eq!(go(&good, T + 999), Err(Failure::InvalidSignature), "the first failure is the one told");
    }

    #[test]
    fn scheme_names() {
        assert_eq!(Scheme::parse(" Svix "), Some(Scheme::Standard));
        assert_eq!(Scheme::parse("standard-webhooks"), Some(Scheme::Standard));
        assert_eq!(Scheme::parse("HMAC-SHA1"), Some(Scheme::HmacSha1));
        assert_eq!(Scheme::parse("hmac-sha256"), Some(Scheme::HmacSha256));
        assert_eq!(Scheme::parse("md5"), None);
    }
}
