//! Cloudflare Access: the edge signs in the owner and passes a signed assertion with every request.

use super::{Client, is_owner_email, jwt, list_setting, record_refusal};
use crate::app::SharedApp;
use jsonwebtoken::Algorithm;

struct Access {
    issuer: String,
    certs_url: String,
    audience: String,
}

fn config(app: &SharedApp) -> Option<Access> {
    let team = app.cfg.str("auth.cloudflare_access.team_domain")?;
    let audience = app.cfg.str("auth.cloudflare_access.aud")?.to_string();
    if list_setting(app, "auth.owner_emails").is_empty() {
        return None;
    }
    let issuer = format!("https://{}", team.trim_start_matches("https://").trim_end_matches('/'));
    let api = app.cfg.str("auth.cloudflare_access.api_url").unwrap_or(&issuer);
    Some(Access { certs_url: format!("{api}/cdn-cgi/access/certs"), audience, issuer })
}

pub fn configured(app: &SharedApp) -> bool {
    config(app).is_some()
}

/// Email of the owner a valid assertion names. A bad one is noted and ignored.
pub async fn identify(app: &SharedApp, client: &Client) -> Option<String> {
    let access = config(app)?;
    let header = client.headers.get("cf-access-jwt-assertion").map(|v| v.to_str().unwrap_or_default());
    let token = header.or_else(|| client.cookie("CF_Authorization")).filter(|t| !t.is_empty())?;
    let claims =
        jwt::verify(app, token, &access.certs_url, &[Algorithm::RS256], &access.issuer, &access.audience).await;
    let email = claims.and_then(|c| Some(c["email"].as_str()?.to_lowercase())).filter(|e| is_owner_email(app, e));
    if email.is_none() {
        record_refusal(app, client, "auth_failure", "access_assertion_rejected");
    }
    email
}
