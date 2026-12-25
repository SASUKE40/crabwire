//! `/authorize`: request checks, the consent page and the redirect back to the client.

use super::{
    SCOPE,
    clients::{self, Client},
    known_resource, resource,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, agents},
    http::{
        guard::{self, ClientIp, Form, PublicUrl, escape},
        login::Owner,
    },
    util,
};
use axum::{
    Extension,
    body::Bytes,
    extract::State,
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, sync::LazyLock};
use url::{Url, form_urlencoded};

const REQUEST_TTL: f64 = 900.0;
const CODE_TTL: f64 = 300.0;

/// A checked request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Asked {
    client_id: String,
    redirect_uri: String,
    /// As sent; `Some("")` when the parameter was there but empty.
    state: Option<String>,
    challenge: String,
    resource: String,
}

/// The hidden `req` field: what the owner saw, sealed so that it cannot be changed or made up.
#[derive(Debug, Serialize, Deserialize)]
struct Consent {
    asked: Asked,
    agent: String,
    owner: String,
    expires_at: f64,
}

const SEAL: &str = "oauth-consent";

impl Consent {
    fn seal(&self, app: &SharedApp) -> Result<String> {
        Ok(util::b64url(app.sealer.seal(SEAL, &serde_json::to_vec(self)?)))
    }
    fn open(app: &SharedApp, text: &str, owner: &str) -> Option<Self> {
        let raw = app.sealer.open(SEAL, &util::b64url_decode(text)?).ok()?;
        let consent: Self = serde_json::from_slice(&raw).ok()?;
        (consent.owner == owner && util::now() <= consent.expires_at).then_some(consent)
    }
}

/// Answers a request that cannot continue: a page, never a redirect.
fn refuse_page(app: &SharedApp, ip: IpAddr, e: Error) -> Response {
    if e.status == 500 {
        return e.into_response();
    }
    guard::audit_refusal(app, ip, "oauth_refused", "/authorize", &format!("{}: {}", e.code, e.message));
    let status = if e.status == 503 { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::BAD_REQUEST };
    guard::message(app, status, "This app cannot sign in", &e.message)
}

pub async fn show(
    State(app): State<SharedApp>,
    PublicUrl(base): PublicUrl,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    parts: Parts,
) -> Response {
    let query = Form::parse(parts.uri.query().unwrap_or_default().as_bytes());
    let (client, redirect_uri) = match identify(&app, &query).await {
        Ok(found) => found,
        Err(e) => return refuse_page(&app, ip, e),
    };
    let asked = match check(&app, &base, &query, &client, redirect_uri.clone()) {
        Ok(asked) => asked,
        Err(e) => return refuse_redirect(&app, ip, &base, &redirect_uri, query.find("state"), e),
    };
    let Some(owner) = guard::page_owner(&app, &parts).await else { return guard::sign_in_first(&parts.uri) };
    consent_page(&app, &client, asked, &owner).unwrap_or_else(|e| refuse_page(&app, ip, e))
}

/// The client and the redirect URI. Until both are known nothing may be sent to the client.
async fn identify(app: &SharedApp, query: &Form) -> Result<(Client, String)> {
    let bad = |text: String| Error::new(400, "invalid_request", text);
    if let Some(name) = ["client_id", "redirect_uri"].into_iter().find(|n| query.repeats(n)) {
        return Err(bad(format!("The request has {name} more than once.")));
    }
    let id = query.get("client_id");
    let asked = query.find("redirect_uri").filter(|u| !u.is_empty());
    if let Some(uri) = asked.filter(|u| !clients::redirect_allowed(app, u)) {
        return Err(bad(format!(
            "The app asked to return to an address that is not allowed: {}",
            util::clip(uri, 300)
        )));
    }
    if let Some(client) = clients::resolve(app, id).await? {
        let uri = client.redirect_uri(asked).filter(|uri| clients::redirect_allowed(app, uri)).ok_or_else(|| {
            bad(match asked {
                Some(uri) => {
                    format!("The app did not register the address it wants to return to: {}", util::clip(uri, 300))
                }
                None => "The app did not say where to return to.".into(),
            })
        })?;
        return Ok((client, uri));
    }
    let uri = asked.ok_or_else(|| bad("This app is not registered here and did not say where to return to.".into()))?;
    let client = clients::implicit(id, uri)
        .ok_or_else(|| Error::new(400, "invalid_client", "The request has no usable client_id."))?;
    clients::room_for_another(app)?;
    Ok((client, uri.into()))
}

/// Protocol checks whose errors go back to the client.
fn check(app: &SharedApp, base: &str, query: &Form, client: &Client, redirect_uri: String) -> Result<Asked> {
    static CHALLENGE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9_-]{43,128}$").unwrap());
    if query.get("response_type") != "code" {
        return Err(Error::new(400, "unsupported_response_type", "Only response_type=code is supported."));
    }
    let challenge = query.get("code_challenge");
    if query.get("code_challenge_method") != "S256" || !CHALLENGE.is_match(challenge) {
        return Err(Error::invalid("PKCE is required: send code_challenge with code_challenge_method=S256."));
    }
    let resource = match query.find("resource") {
        Some(asked) => known_resource(app, asked)
            .ok_or_else(|| Error::new(400, "invalid_target", "resource does not name this server."))?,
        None => resource(base),
    };
    Ok(Asked {
        client_id: client.id.clone(),
        redirect_uri,
        state: query.find("state").map(str::to_string),
        challenge: challenge.into(),
        resource,
    })
}

fn refuse_redirect(app: &SharedApp, ip: IpAddr, base: &str, uri: &str, state: Option<&str>, e: Error) -> Response {
    let detail = format!("{}: {}", e.code, e.message);
    guard::audit_refusal(app, ip, "oauth_refused", "/authorize", &detail);
    let mut params = vec![("error", e.code), ("error_description", e.message.as_str()), ("iss", base)];
    params.extend(state.map(|s| ("state", s)));
    redirect(uri, &params)
}

/// 302 to the client. Query parameters of the redirect URI stay, except the ones set here.
fn redirect(uri: &str, params: &[(&str, &str)]) -> Response {
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let replaced = |pair: &str| {
        let name = form_urlencoded::parse(pair.as_bytes()).next().map(|(k, _)| k.into_owned());
        name.is_some_and(|n| params.iter().any(|(k, _)| *k == n))
    };
    let mut pairs: Vec<String> =
        query.split('&').filter(|p| !p.is_empty() && !replaced(p)).map(str::to_string).collect();
    pairs.push(form_urlencoded::Serializer::new(String::new()).extend_pairs(params).finish());
    let headers = [
        (header::LOCATION, format!("{path}?{}", pairs.join("&"))),
        (header::CACHE_CONTROL, "no-store".into()),
        (header::REFERRER_POLICY, "no-referrer".into()),
    ];
    (StatusCode::FOUND, headers).into_response()
}

// ---- Consent ----

/// The agent name this client would get now.
fn agent_name(app: &SharedApp, client: &Client, redirect_uri: &str) -> Result<String> {
    let name = agents::name_for_client(app, &client.id, client.name.as_deref(), redirect_uri)?;
    // `owner` is the owner's own mailbox address, never an app's.
    if name == "owner" { Ok(format!("owner-{}", &util::sha256_hex(&client.id)[..12])) } else { Ok(name) }
}

fn consent_page(app: &SharedApp, client: &Client, asked: Asked, owner: &Owner) -> Result<Response> {
    let agent = agent_name(app, client, &asked.redirect_uri)?;
    if client.kind == "implicit" && clients::stored(app, &client.id)?.is_none() {
        clients::add(app, client)?;
    }
    render(app, client, asked, agent, owner)
}

fn render(app: &SharedApp, client: &Client, asked: Asked, agent: String, owner: &Owner) -> Result<Response> {
    let (place, form_action) = destination(&asked.redirect_uri);
    let consent = Consent { asked, agent, owner: owner.label.clone(), expires_at: util::now() + REQUEST_TTL };
    let name = client.name.as_deref().unwrap_or(&client.id);
    let body = format!(
        "<p>An app that calls itself <strong>{}</strong> wants to use this server as an agent. The name is its own \
         claim and is not verified.</p>\
         <dl><dt>Returns to</dt><dd><code>{}</code></dd><dt>Mailbox</dt><dd><code>agent:{}</code></dd>\
         <dt>Access</dt><dd><code>{SCOPE}</code>: messages, shared memory, files and tools</dd>\
         <dt>Signed in as</dt><dd><code>{}</code></dd></dl>\
         <p class=\"note\">Allow this only if you started the sign-in yourself. You can limit or remove the agent later.</p>\
         <form method=\"post\" action=\"/authorize\"><input type=\"hidden\" name=\"req\" value=\"{}\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <button name=\"decision\" value=\"approve\">Allow</button>\
         <button class=\"quiet\" name=\"decision\" value=\"deny\">Cancel</button></form>",
        escape(name),
        escape(&place),
        escape(&consent.agent),
        escape(&owner.label),
        consent.seal(app)?,
        guard::csrf_field(app, owner),
    );
    Ok(guard::page(app, StatusCode::OK, "Connect this app?", &body, &form_action))
}

/// Where the browser goes afterwards, for the owner to read, and the form targets the page must allow: browsers apply
/// `form-action` to the redirect as well.
fn destination(redirect_uri: &str) -> (String, String) {
    let web = "'self' https: http://localhost:* http://127.0.0.1:*";
    let Ok(url) = Url::parse(redirect_uri) else { return (redirect_uri.into(), "'self'".into()) };
    match (url.scheme(), url.host_str()) {
        ("https", Some(host)) => (host.into(), web.into()),
        // An IPv6 literal has no spelling in a source list, so its scheme is allowed.
        ("http", Some("[::1]")) => ("[::1] (this computer)".into(), format!("{web} http:")),
        ("http", Some(host)) => (format!("{host} (this computer)"), web.into()),
        (scheme, _) => (format!("{scheme}: (an app on this device)"), format!("{web} {scheme}:")),
    }
}

pub async fn submit(
    State(app): State<SharedApp>,
    PublicUrl(base): PublicUrl,
    Extension(ClientIp(ip)): Extension<ClientIp>,
    parts: Parts,
    body: Bytes,
) -> Response {
    let form = Form::parse(&body);
    let owner = match guard::form_owner(&app, &parts, form.get("csrf")).await {
        Ok(owner) => owner,
        Err(refusal) => return refusal,
    };
    let stale = |text: &str| Error::invalid(format!("{text} Go back to the app and start the sign-in again."));
    let Some(consent) = Consent::open(&app, form.get("req"), &owner.label) else {
        return refuse_page(&app, ip, stale("This request has expired or was changed."));
    };
    match form.get("decision") {
        "deny" => {
            let Asked { redirect_uri, state, .. } = &consent.asked;
            let e = Error::new(400, "access_denied", "The owner declined.");
            refuse_redirect(&app, ip, &base, redirect_uri, state.as_deref(), e)
        }
        "approve" => {
            let current = async {
                let client = clients::resolve(&app, &consent.asked.client_id).await?;
                let client = client.filter(|c| c.redirect_uri(Some(&consent.asked.redirect_uri)).is_some());
                let client = client.ok_or_else(|| stale("The app's registration has changed."))?;
                let agent = agent_name(&app, &client, &consent.asked.redirect_uri)?;
                if agent != consent.agent {
                    return Err(stale("The agent name shown to you is no longer the one this app would get."));
                }
                approve(&app, &base, &client, &consent, &owner)
            };
            current.await.unwrap_or_else(|e| refuse_page(&app, ip, e))
        }
        _ => refuse_page(&app, ip, Error::invalid("Choose Allow or Cancel.")),
    }
}

/// Issues the code and sends the browser back.
fn approve(app: &SharedApp, base: &str, client: &Client, consent: &Consent, owner: &Owner) -> Result<Response> {
    let (code, asked) = (util::token(32), &consent.asked);
    let first = app.store.tx(|tx| {
        clients::save(tx, client)?;
        let sql = "SELECT agent FROM oauth_clients WHERE id=?1";
        let known: Option<Option<String>> = tx.query_row(sql, [&client.id], |r| r.get(0)).optional()?;
        tx.execute("UPDATE oauth_clients SET agent=?2 WHERE id=?1", params![client.id, consent.agent])?;
        tx.execute(
            "INSERT INTO oauth_codes (hash, client_id, agent, redirect_uri, challenge, resource, expires_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                util::sha256_hex(&code),
                client.id,
                consent.agent,
                asked.redirect_uri,
                asked.challenge,
                asked.resource,
                util::now() + CODE_TTL
            ],
        )?;
        Ok(known.flatten().is_none())
    })?;
    if first {
        access::note_new_agent(app, &owner.caller(), &consent.agent)?;
    }
    let mut params = vec![("code", code.as_str()), ("iss", base)];
    params.extend(asked.state.as_deref().filter(|s| !s.is_empty()).map(|s| ("state", s)));
    Ok(redirect(&asked.redirect_uri, &params))
}

#[cfg(test)]
pub mod testing {
    //! The signed-in half of the flow, for tests that have no owner session.
    use super::*;

    /// Approves a request and returns the redirect.
    pub fn grant(app: &SharedApp, base: &str, client: &Client, query: &str, agent: &str) -> Response {
        let query = Form::parse(query.as_bytes());
        let uri = client.redirect_uri(query.find("redirect_uri")).unwrap();
        let asked = check(app, base, &query, client, uri).unwrap();
        let owner = Owner { label: "session:test".into() };
        let consent = Consent { asked, agent: agent.into(), owner: owner.label.clone(), expires_at: util::now() + 9.0 };
        approve(app, base, client, &consent, &owner).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use serde_json::json;

    fn asked() -> Asked {
        Asked {
            client_id: "demo".into(),
            redirect_uri: "https://a.example/cb".into(),
            state: Some(String::new()),
            challenge: "c".repeat(43),
            resource: "https://crabwire.example.com/mcp".into(),
        }
    }

    fn location(res: Response) -> String {
        res.headers()[header::LOCATION].to_str().unwrap().into()
    }

    #[test]
    fn redirects_replace_only_their_own_parameters() {
        let to = |uri| location(redirect(uri, &[("code", "a b"), ("iss", "https://x")]));
        assert_eq!(to("https://a.example/cb"), "https://a.example/cb?code=a+b&iss=https%3A%2F%2Fx");
        assert_eq!(
            to("https://a.example/cb?code=old&keep=%20x&c%6Fde=2"),
            "https://a.example/cb?keep=%20x&code=a+b&iss=https%3A%2F%2Fx"
        );
        assert_eq!(to("cursor://cb"), "cursor://cb?code=a+b&iss=https%3A%2F%2Fx");
    }

    #[test]
    fn consent_is_sealed_to_owner_and_time() {
        let app = App::for_tests(test_config(json!({})));
        let make = |expires_at| Consent { asked: asked(), agent: "demo".into(), owner: "session:1".into(), expires_at };
        let good = make(util::now() + 60.0).seal(&app).unwrap();
        assert_eq!(Consent::open(&app, &good, "session:1").unwrap().asked, asked());
        assert!(Consent::open(&app, &good, "session:2").is_none());
        assert!(Consent::open(&app, &format!("A{}", &good[1..]), "session:1").is_none());
        assert!(Consent::open(&app, &make(util::now() - 1.0).seal(&app).unwrap(), "session:1").is_none());
    }

    #[test]
    fn pages_name_the_place_and_allow_the_redirect() {
        let (place, csp) = destination("http://localhost:5000/cb");
        assert!(place.starts_with("localhost") && csp.contains("http://localhost:*"));
        assert!(destination("cursor://x/cb").1.ends_with("cursor:"));
        assert_eq!(destination("https://claude.ai/cb").0, "claude.ai");
    }

    #[tokio::test]
    async fn consent_page_escapes_the_client_name() {
        let app = App::for_tests(test_config(json!({})));
        let mut client = clients::implicit("demo", "https://a.example/cb").unwrap();
        client.name = Some("<script>x</script>".into());
        let owner = Owner { label: "session:1".into() };
        let res = render(&app, &client, asked(), "demo".into(), &owner).unwrap();
        let csp = res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_string();
        assert!(csp.contains("form-action 'self' https:") && !csp.contains("unsafe-inline"));
        let html = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let html = String::from_utf8_lossy(&html);
        assert!(!html.contains("<script") && html.contains("agent:demo") && html.contains("a.example"));
        assert!(html.contains("name=\"req\"") && html.contains("name=\"csrf\""));
    }
}
