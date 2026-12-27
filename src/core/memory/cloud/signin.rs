//! The owner's sign-in at Notion or Google, and the tokens it gives.

use super::{Fail, Service, State, Step, address, claims, copy_now, done, update};
use crate::{Error, Result, app::SharedApp, core::access, types::*, util};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

const CLIENT: &str = "CRABWIRE_INTERNAL_CLOUD_DRIVE_CLIENT";
const FLOW_LIFE: f64 = 900.0;
pub(super) const NOTION: &str = "mcp.notion.com";
const GOOGLE_TOKENS: &str = "oauth2.googleapis.com";
/// Only files that crabwire made itself.
const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

/// How the service knows this instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tokens {
    client: Client,
    access: String,
    refresh: Option<String>,
    expires_at: Option<f64>,
}

/// A sign-in the owner has started. The newest one counts.
pub struct Flow {
    service: Service,
    state: String,
    verifier: String,
    redirect: String,
    client: Client,
    until: f64,
}

pub fn secret_name(service: Service) -> String {
    format!("CRABWIRE_INTERNAL_CLOUD_{}", service.id().to_uppercase())
}

pub fn redirect_uri(base: &str) -> String {
    format!("{}/api/memory/cloud/callback", base.trim_end_matches('/'))
}

/// The owner's own client at Google, entered once.
pub fn drive_client(app: &SharedApp) -> Option<Client> {
    serde_json::from_str(&claims::internal_secret(app, CLIENT)?).ok()
}

fn upstream(service: Service, what: &str) -> Error {
    Error::upstream(format!("{} {what}", service.label()))
}

/// Address where the owner signs in. `given` is a client for Google Drive to keep.
pub async fn begin(
    app: &SharedApp,
    who: &Caller,
    service: Service,
    base: &str,
    given: Option<Client>,
) -> Result<String> {
    access::require_owner(who)?;
    let redirect = redirect_uri(base);
    let client = match service {
        Service::Notion => register(app, &redirect).await?,
        Service::Drive => {
            if let Some(client) = &given {
                let plain = |s: &str| !s.is_empty() && s.len() <= 500 && s.chars().all(|c| c.is_ascii_graphic());
                if !plain(&client.id) || !client.secret.as_deref().is_some_and(plain) {
                    return Err(Error::invalid("Enter the client ID and the client secret."));
                }
                claims::store_secret(app, CLIENT, &serde_json::to_string(client)?)?;
            }
            drive_client(app).ok_or_else(|| Error::invalid("Enter the client ID and the client secret."))?
        }
    };
    let flow = Flow {
        service,
        state: util::token(32),
        verifier: util::token(32),
        redirect,
        client,
        until: util::now() + FLOW_LIFE,
    };
    let page = match service {
        Service::Notion => address(app, NOTION, "/authorize"),
        Service::Drive => address(app, "accounts.google.com", "/o/oauth2/v2/auth"),
    };
    let mut url = Url::parse(&page).map_err(|_| Error::internal("sign-in address"))?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &flow.client.id),
        ("redirect_uri", &flow.redirect),
        ("state", &flow.state),
        ("code_challenge", &util::b64url(Sha256::digest(&flow.verifier))),
        ("code_challenge_method", "S256"),
    ]);
    match service {
        Service::Notion => url.query_pairs_mut().append_pair("resource", &address(app, NOTION, "/mcp")),
        Service::Drive => url.query_pairs_mut().extend_pairs([
            ("scope", GOOGLE_SCOPE),
            // Google gives a lasting token only when asked in this way.
            ("access_type", "offline"),
            ("prompt", "consent"),
        ]),
    };
    *app.memory.flow.lock().unwrap_or_else(|e| e.into_inner()) = Some(flow);
    Ok(url.into())
}

/// Notion lets an MCP client introduce itself, so the owner needs no keys.
async fn register(app: &SharedApp, redirect: &str) -> Result<Client> {
    let service = Service::Notion;
    let body = json!({
        "client_name": "Crabwire", "redirect_uris": [redirect], "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"], "token_endpoint_auth_method": "none",
    });
    let response = app.net.api.post(address(app, NOTION, "/register")).json(&body).send().await;
    let response = response.map_err(|_| upstream(service, "could not be reached. Check the connection."))?;
    if !response.status().is_success() {
        return Err(upstream(service, "does not accept this address. It needs a public https address."));
    }
    let answer: Value = response.json().await.map_err(|_| upstream(service, "sent an unexpected answer."))?;
    let text = |name: &str| answer[name].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let id = text("client_id").ok_or_else(|| upstream(service, "sent an unexpected answer."))?;
    Ok(Client { id, secret: text("client_secret") })
}

/// The owner is back from the service with `code`, or without one after saying no.
pub async fn finish(app: &SharedApp, who: &Caller, state: &str, code: Option<&str>) -> Result<Service> {
    access::require_owner(who)?;
    let flow = {
        let mut open = app.memory.flow.lock().unwrap_or_else(|e| e.into_inner());
        let ours = |f: &Flow| util::ct_eq(&f.state, state) && util::now() <= f.until;
        if !open.as_ref().is_some_and(ours) {
            return Err(Error::invalid("This sign-in is too old. Start again."));
        }
        open.take()
    };
    let flow = flow.ok_or_else(|| Error::invalid("This sign-in is too old. Start again."))?;
    let service = flow.service;
    let code = code.ok_or_else(|| Error::invalid("The sign-in was cancelled."))?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &flow.redirect),
        ("code_verifier", &flow.verifier),
    ];
    let answer = match ask(app, service, &flow.client, &form).await {
        Ok(answer) => answer,
        Err(why) => {
            if service == Service::Drive && why.as_deref() == Some("invalid_client") {
                claims::delete_secret(app, CLIENT)?;
                return Err(upstream(service, "does not know this client. Check the client ID and the client secret."));
            }
            return Err(upstream(service, "refused the sign-in. Start again."));
        }
    };
    let tokens = read(flow.client, &answer, None).ok_or_else(|| upstream(service, "sent an unexpected answer."))?;
    claims::store_secret(app, &secret_name(service), &serde_json::to_string(&tokens)?)?;
    update(app, service, |s| {
        // The same place goes on; if it belongs to another account, the copy notices that and starts over.
        let (root, parts) = (s.root.take(), std::mem::take(&mut s.parts));
        *s = State { connected_at: Some(util::now()), root, parts, ..State::default() };
    })?;
    done(app, who, "memory_cloud_connect", service.label());
    copy_now(app, who, service)?;
    Ok(service)
}

/// One request for tokens. An error carries the code the service gave.
async fn ask(
    app: &SharedApp,
    service: Service,
    client: &Client,
    form: &[(&str, &str)],
) -> std::result::Result<Value, Option<String>> {
    let mut form = form.to_vec();
    form.push(("client_id", &client.id));
    if let Some(secret) = &client.secret {
        form.push(("client_secret", secret));
    }
    let resource = address(app, NOTION, "/mcp");
    let url = match service {
        Service::Notion => {
            form.push(("resource", &resource));
            address(app, NOTION, "/token")
        }
        Service::Drive => address(app, GOOGLE_TOKENS, "/token"),
    };
    let response =
        app.net.api.post(url).header("accept", "application/json").form(&form).send().await.map_err(|_| None)?;
    let good = response.status().is_success();
    let answer: Value = response.json().await.map_err(|_| None)?;
    if good { Ok(answer) } else { Err(Some(answer["error"].as_str().unwrap_or("refused").into())) }
}

/// A service that sends no new refresh token means the old one still counts.
fn read(client: Client, answer: &Value, old: Option<String>) -> Option<Tokens> {
    Some(Tokens {
        client,
        access: answer["access_token"].as_str().filter(|t| !t.is_empty())?.into(),
        refresh: answer["refresh_token"].as_str().map(str::to_string).or(old),
        expires_at: answer["expires_in"].as_f64().map(|life| util::now() + life),
    })
}

/// A token for requests, renewed shortly before it ends or when `fresh` asks for it.
pub async fn token(app: &SharedApp, service: Service, fresh: bool) -> Step<String> {
    let name = secret_name(service);
    let text = claims::internal_secret(app, &name).ok_or(Fail::SignIn)?;
    let tokens: Tokens = serde_json::from_str(&text).map_err(|_| Fail::SignIn)?;
    if !fresh && tokens.expires_at.is_none_or(|at| at > util::now() + 60.0) {
        return Ok(tokens.access);
    }
    let refresh = tokens.refresh.ok_or(Fail::SignIn)?;
    let form = [("grant_type", "refresh_token"), ("refresh_token", refresh.as_str())];
    let answer = match ask(app, service, &tokens.client, &form).await {
        Ok(answer) => answer,
        Err(Some(why)) if ["invalid_grant", "invalid_client", "unauthorized_client"].contains(&why.as_str()) => {
            return Err(Fail::SignIn);
        }
        Err(_) => return Err(Fail::Broken(format!("{} could not be reached. Check the connection.", service.label()))),
    };
    let new = read(tokens.client, &answer, Some(refresh)).ok_or(Fail::SignIn)?;
    // Disconnected while the service was thinking: the new token must not come back to life here.
    if claims::internal_secret(app, &name).is_none() {
        return Err(Fail::Stopped);
    }
    let sealed = serde_json::to_string(&new).map_err(Error::from)?;
    claims::store_secret(app, &name, &sealed)?;
    Ok(new.access)
}
