//! `crabwire channel-pair` (section B3).

use super::config::{PAIRED_AGENT, PAIRING_FILE, PairingFile};
use crate::{
    Error, Result,
    companion::{
        client::{api::http_client, api::user_agent, base_url, problems::Pace},
        state,
    },
    util,
};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(15);
const POLL_EVERY: f64 = 2.0;
const MAX_WAIT: f64 = 900.0;

/// Asks the owner for approval, waits for it and saves the key in `dir`.
pub async fn run(url: &str, project: Option<String>, dir: &Path, pace: Pace) -> Result<()> {
    let url = base_url(url)?;
    let http = http_client(user_agent(), TIMEOUT)?;
    let code = approved_code(&http, &url, project, pace).await?;
    let (status, paired) = send(http.post(format!("{url}/connect")).json(&json!({"code": code}))).await?;
    let key = paired["key"].as_str().filter(|k| !k.is_empty()).unwrap_or_default();
    if !status.is_success() || key.is_empty() {
        return Err(refused(status));
    }
    if paired["agent"] != PAIRED_AGENT {
        return Err(Error::upstream("the server paired another agent; run the command again and approve claude-code"));
    }
    let file = serde_json::to_vec(&PairingFile { url, key: key.into() })?;
    state::ensure_private_dir(dir)?;
    state::write_atomic(dir, PAIRING_FILE, &file)
}

async fn approved_code(http: &Client, url: &str, project: Option<String>, pace: Pace) -> Result<String> {
    let body = json!({"agent": PAIRED_AGENT, "client": "crabwire Claude Code channel", "project": project});
    let (status, request) = send(http.post(format!("{url}/connect/register")).json(&body)).await?;
    if !status.is_success() {
        return Err(refused(status));
    }
    let text = |name: &str| request[name].as_str().unwrap_or_default();
    let (poll_url, poll_token, link) = (text("poll_url"), text("poll_token"), text("approve_link"));
    // The token goes only to the server the user named, never to an address from its answer.
    let id = poll_url.strip_prefix(&format!("{url}/connect/register/")).unwrap_or_default();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)) || poll_token.is_empty() {
        return Err(Error::upstream(
            "the server's pairing answer names another address; check --url and its public URL",
        ));
    }
    if link.is_empty() || link.chars().any(|c| c.is_control() || c.is_whitespace()) || link.contains(poll_token) {
        return Err(Error::upstream("the server sent no usable approval link"));
    }
    println!("Open this link and approve claude-code:\n  {link}");

    let seconds = request["expires_in_s"].as_f64().unwrap_or(MAX_WAIT).clamp(0.0, MAX_WAIT);
    let deadline = tokio::time::Instant::now() + pace.secs(seconds);
    while tokio::time::Instant::now() < deadline {
        // A dropped connection says nothing about the request, so only answers of the server end the wait.
        if let Ok((status, body)) = send(http.get(poll_url).bearer_auth(poll_token)).await {
            match status {
                StatusCode::ACCEPTED | StatusCode::TOO_MANY_REQUESTS => {}
                StatusCode::OK => {
                    let code = body["code"].as_str().filter(|c| !c.is_empty());
                    return code.map(str::to_string).ok_or_else(|| refused(status));
                }
                StatusCode::GONE => {
                    return Err(Error::forbidden("the request was refused or has expired; run the command again"));
                }
                StatusCode::NOT_FOUND => {
                    return Err(Error::not_found(
                        "the server does not know this request any more; run the command again",
                    ));
                }
                s if s.is_server_error() => {}
                s => return Err(refused(s)),
            }
        }
        tokio::time::sleep(pace.secs(POLL_EVERY)).await;
    }
    Err(Error::forbidden("nobody approved the request in time; run the command again"))
}

async fn send(request: RequestBuilder) -> Result<(StatusCode, Value)> {
    let response = request.timeout(TIMEOUT).send().await;
    let response =
        response.map_err(|_| Error::upstream("the server cannot be reached; check that it runs and check --url"))?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or_default()))
}

fn refused(status: StatusCode) -> Error {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Error::rate_limited("Slow down. Try again shortly.");
    }
    Error::upstream(util::clip(&format!("the server did not complete the pairing (HTTP {})", status.as_u16()), 200))
}
