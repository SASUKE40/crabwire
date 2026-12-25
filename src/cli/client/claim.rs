//! `crabwire claim`: saves a token through a claim link without a browser.

use super::server::Server;
use crate::{Error, Result};
use reqwest::header;
use serde_json::Value;

/// Answers whose text is written for the person at the keyboard.
const EXPLAINED: [(u16, &str); 3] = [(400, "claim_input"), (403, "claim_owner_key"), (410, "claim_unavailable")];

pub async fn run(server: &Server, link: &str) -> Result<&'static str> {
    let claim = Claim::parse(link)?;
    let value = rpassword::prompt_password("Token: ").map_err(|_| {
        Error::conflict("The token is typed without showing it, so this command needs a terminal. Or open the link.")
    })?;
    claim.save(server, value.trim()).await
}

#[derive(Debug, PartialEq)]
pub struct Claim {
    code: String,
    routine: bool,
}

impl Claim {
    /// A code or a link. Only the code of a link counts: the owner key never goes to the host it names.
    pub fn parse(text: &str) -> Result<Self> {
        let bad = || Error::invalid("Give the claim link or its code, without a query.");
        let text = text.trim();
        let (path, bare) = match url::Url::parse(text) {
            Ok(url) if ["http", "https"].contains(&url.scheme()) => {
                if url.query().is_some() || url.fragment().is_some() {
                    return Err(bad());
                }
                (url.path().to_string(), false)
            }
            _ => (text.to_string(), true),
        };
        let (code, routine) = match (path.strip_prefix("/routines/claim/"), path.strip_prefix("/claim/")) {
            _ if bare => (path.as_str(), false),
            (Some(code), _) => (code, true),
            (_, Some(code)) => (code, false),
            _ => return Err(bad()),
        };
        let valid = (1..=256).contains(&code.len())
            && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if valid { Ok(Self { code: code.into(), routine }) } else { Err(bad()) }
    }

    pub async fn save(&self, server: &Server, value: &str) -> Result<&'static str> {
        if value.is_empty() {
            return Err(Error::conflict("No token entered."));
        }
        let folder = if self.routine { "routines/claim" } else { "claim" };
        let request = server.http().post(format!("{}/{folder}/{}", server.base, self.code));
        let form = url::form_urlencoded::Serializer::new(String::new()).append_pair("token", value).finish();
        let request = request
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form);
        let response = server.send(request).await?;
        let status = response.status().as_u16();
        let answer: Value = response.json().await.unwrap_or_default();
        if status == 200 && answer["ok"] == true {
            return Ok(if self.routine {
                "Routine saved."
            } else {
                "Token saved. Run crabwire connect again to check the next step."
            });
        }
        let known = answer["error"].as_str().is_some_and(|code| EXPLAINED.contains(&(status, code)));
        let message = answer["message"].as_str().filter(|m| known && self.printable(server, m, value));
        Err(Error::upstream(match message {
            Some(message) => message.to_string(),
            None => format!("The server did not save the token (HTTP {status}). Ask for a new link and try again."),
        }))
    }

    /// Short plain text that repeats no secret.
    fn printable(&self, server: &Server, message: &str, value: &str) -> bool {
        (1..=300).contains(&message.chars().count())
            && !message.contains(char::is_control)
            && !message.contains(value)
            && !message.contains(&self.code)
            && server.redact(message) == message
    }
}
