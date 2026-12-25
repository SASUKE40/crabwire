//! Signed sample events, built the way each provider builds its own.

use super::{
    store::Inbound,
    verify::{self, Scheme},
};
use crate::{Error, Result, util};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use serde_json::json;

pub struct Sample {
    pub headers: HeaderMap,
    /// Second path segment of a `path` hook.
    pub segment: Option<String>,
    pub body: String,
}

pub fn build(hook: &Inbound, secret: &str, now_ms: i64) -> Result<Sample> {
    let id = util::new_id("", 24);
    let text = "This is a test event from crabwire.";
    let body = match hook.verify {
        Scheme::Stripe => json!({"id": format!("evt_test_{id}"), "type": "crabwire.test", "data": {"text": text}}),
        Scheme::Linear => json!({
            "type": "Test", "action": "create", "webhookTimestamp": now_ms, "data": {"id": id, "text": text},
        }),
        Scheme::Sentry => json!({"action": "triggered", "data": {"id": id, "text": text}}),
        _ => json!({"type": "crabwire.test", "id": id, "data": {"text": text}}),
    };
    let body = body.to_string();
    let mut sample = Sample { headers: HeaderMap::new(), segment: None, body };
    sample.add(header::CONTENT_TYPE, "application/json")?;
    sample.sign(hook, secret, &id, now_ms / 1000)?;
    Ok(sample)
}

impl Sample {
    fn add(&mut self, name: HeaderName, value: &str) -> Result<()> {
        let value = HeaderValue::from_str(value).map_err(|_| Error::invalid("The secret does not fit in a header."))?;
        self.headers.insert(name, value);
        Ok(())
    }

    fn sign(&mut self, hook: &Inbound, secret: &str, id: &str, now: i64) -> Result<()> {
        let named = HeaderName::from_static;
        let hex = |content: &str| hex::encode(util::hmac_sha256(secret.as_bytes(), content.as_bytes()));
        match hook.verify {
            Scheme::Stripe => {
                let mac = hex(&format!("{now}.{}", self.body));
                self.add(named("stripe-signature"), &format!("t={now},v1={mac}"))
            }
            Scheme::Linear => {
                let mac = hex(&self.body);
                self.add(named("linear-delivery"), id)?;
                self.add(named("linear-signature"), &mac)
            }
            Scheme::Sentry => {
                let mac = hex(&self.body);
                self.add(named("request-id"), id)?;
                self.add(named("sentry-hook-resource"), "event_alert")?;
                self.add(named("sentry-hook-signature"), &mac)
            }
            Scheme::Standard => {
                let key =
                    verify::standard_key(secret).ok_or_else(|| Error::invalid("The secret cannot be decoded."))?;
                let content = format!("msg_{id}.{now}.{}", self.body);
                let mac = util::b64(util::hmac_sha256(&key, content.as_bytes()));
                self.add(named("webhook-id"), &format!("msg_{id}"))?;
                self.add(named("webhook-timestamp"), &now.to_string())?;
                self.add(named("webhook-signature"), &format!("v1,{mac}"))
            }
            Scheme::HmacSha256 | Scheme::HmacSha1 => {
                let name = hook.header.as_deref().unwrap_or(verify::DEFAULT_HEADER);
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| Error::invalid("The signature header is not usable."))?;
                let mac = verify::body_mac(hook, secret, self.body.as_bytes());
                self.add(name, &format!("{}{mac}", hook.prefix.as_deref().unwrap_or_default()))
            }
            Scheme::Bearer => self.add(header::AUTHORIZATION, &format!("Bearer {secret}")),
            Scheme::Path => {
                self.segment = Some(secret.to_string());
                Ok(())
            }
        }
    }
}
