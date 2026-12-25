//! The event webhook: signature, decryption, checks, queue.

use super::{Credentials, Lark};
use crate::{Error, Result, app::SharedApp, util};
use aes::Aes256;
use axum::{Json, http::HeaderMap};
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_AGE_S: f64 = 300.0;
const EVENTS: usize = 4096;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).map(|v| v.to_str().unwrap_or_default())
}

/// Refuses an old timestamp or a wrong signature. False when the request carries no signature.
fn check_signature(headers: &HeaderMap, key: &str, body: &[u8]) -> Result<bool> {
    let time = header(headers, "x-lark-request-timestamp");
    if let Some(time) = time {
        let digits = (1..=16).contains(&time.len()) && time.bytes().all(|b| b.is_ascii_digit());
        let sent = time.parse::<f64>().ok().filter(|_| digits);
        if !sent.is_some_and(|t| (util::now() - t).abs() <= MAX_AGE_S) {
            return Err(Error::forbidden("The request is too old, or its time is missing."));
        }
    }
    let Some(signature) = header(headers, "x-lark-signature") else { return Ok(false) };
    let nonce = header(headers, "x-lark-request-nonce");
    let (Some(time), Some(nonce)) = (time, nonce) else {
        return Err(Error::forbidden("The signature is incomplete."));
    };
    let signed = Sha256::new().chain_update(time).chain_update(nonce).chain_update(key).chain_update(body).finalize();
    if util::ct_eq(hex::encode(signed), signature) {
        Ok(true)
    } else {
        Err(Error::forbidden("The signature is wrong."))
    }
}

/// Opens base64 of an IV and AES-256-CBC data.
fn open(key: &str, sealed: &str) -> Option<Vec<u8>> {
    let sealed = util::b64_decode(sealed)?;
    let (iv, data) = sealed.split_at_checked(16)?;
    let cipher = cbc::Decryptor::<Aes256>::new_from_slices(&Sha256::digest(key), iv).ok()?;
    cipher.decrypt_padded_vec_mut::<Pkcs7>(data).ok()
}

/// The event inside `{"encrypt": "..."}`.
fn decrypt(key: &str, body: &[u8]) -> Option<Value> {
    let body: Value = serde_json::from_slice(body).ok()?;
    serde_json::from_slice(&open(key, body["encrypt"].as_str()?)?).ok()
}

/// Token of an event, in either schema.
fn has_token(event: &Value, credentials: &Credentials) -> bool {
    let token = event["header"]["token"].as_str().or(event["token"].as_str());
    token.is_some_and(|t| util::ct_eq(t, &credentials.verification_token))
}

impl Lark {
    pub(super) fn receive(&self, app: &SharedApp, headers: &HeaderMap, body: &[u8]) -> Result<Json<Value>> {
        let unavailable = |why| Error::new(503, "unavailable", why);
        let credentials = self.credentials(app).filter(|_| self.connects());
        let credentials = credentials.ok_or_else(|| unavailable("This connection is not set up."))?;
        let signed = check_signature(headers, &credentials.encrypt_key, body)?;
        let event = decrypt(&credentials.encrypt_key, body);
        let event = event.ok_or_else(|| Error::forbidden("The event is not encrypted with the saved encrypt key."))?;
        if !has_token(&event, &credentials) {
            return Err(Error::forbidden("The verification token is wrong."));
        }
        if event["type"] == "url_verification" {
            self.remember(app, |m| m.verified = true)?;
            return Ok(Json(json!({"challenge": event["challenge"]})));
        }
        if !signed {
            return Err(Error::forbidden("The signature is missing."));
        }
        let done = Ok(Json(json!({})));
        let head = &event["header"];
        if event["schema"] != "2.0" || head["event_type"] != "im.message.receive_v1" {
            return done;
        }
        if head["app_id"] != credentials.app_id.as_str() {
            return Err(Error::forbidden("The event is for another application."));
        }
        let id = head["event_id"].as_str().filter(|id| (1..=128).contains(&id.chars().count()));
        let id = id.ok_or_else(|| Error::invalid("The event has no usable id."))?.to_string();
        self.remember(app, |m| m.verified = true)?;

        let mut live = self.live();
        if live.events.contains(&id) {
            return done;
        }
        // An event that finds no room is not noted, so Lark can send it again.
        self.queue.try_send(event).map_err(|_| unavailable("Too many events are waiting. Send this one again."))?;
        if live.events.len() == EVENTS {
            live.events.pop_front();
        }
        live.events.push_back(id);
        done
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn opens_the_example_of_the_platform_documentation() {
        let sealed = "P37w+VZImNgPEO1RBhJ6RtKl7n6zymIbEG1pReEzghk=";
        assert_eq!(super::open("test key", sealed).unwrap(), b"hello world");
        assert_eq!(super::open("another key", sealed), None);
        assert_eq!(super::open("test key", "c2hvcnQ="), None);
    }
}
