//! Small HTML pages for the owner: sign-in, claims, approvals. Styles and scripts are files, so the CSP stays strict.

use super::Client;
use crate::app::SharedApp;
use axum::{
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;

const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const LOGIN_CSP: &str = "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'self'; \
                         form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

pub async fn asset(Path(name): Path<String>) -> Response {
    let (kind, text) = match name.as_str() {
        "page.css" => ("text/css; charset=utf-8", include_str!("page.css")),
        "login.js" => ("text/javascript; charset=utf-8", include_str!("login.js")),
        _ => return (StatusCode::NOT_FOUND, "Not Found").into_response(),
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "public, max-age=3600"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, text).into_response()
}

/// Escapes text for element content and quoted attributes.
pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A complete page. `title` is text; `body` is HTML whose variable parts went through [`esc`].
pub fn page(app: &SharedApp, status: StatusCode, title: &str, body: &str) -> Response {
    render(app, status, title, body, "", CSP)
}

fn render(app: &SharedApp, status: StatusCode, title: &str, body: &str, head: &str, csp: &'static str) -> Response {
    let (title, brand) = (esc(title), esc(app.cfg.str("branding.display_name").unwrap_or("crabwire")));
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} · {brand}</title><link rel=\"stylesheet\" href=\"/claim-assets/page.css\">{head}</head>\
         <body><main><p class=\"brand\">{brand}</p><h1>{title}</h1>\n{body}\n</main></body></html>\n"
    );
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_SECURITY_POLICY, csp),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ];
    let mut res = (status, headers, html).into_response();
    res.headers_mut().insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));
    res
}

/// The sign-in page. It works without the console bundle; `login.js` runs the passkey and link steps.
pub fn login(app: &SharedApp, client: &Client, methods: &Value, next: &str, oidc_failed: bool) -> Response {
    let mut body = String::from("<p id=\"status\" role=\"status\">");
    if oidc_failed {
        body.push_str("That sign-in did not work. Try again or use another method.");
    }
    body.push_str("</p>\n<noscript><p>Turn on JavaScript to sign in with a link or a passkey.</p></noscript>\n");
    let (passkeys, oidc, setup) =
        (methods["passkeys"].as_u64().unwrap_or(0) > 0, methods["oidc"]["name"].as_str(), methods["setup"] == true);
    body.push_str("<div id=\"methods\">");
    if passkeys {
        body.push_str("<button id=\"passkey\" type=\"button\">Use a passkey</button>");
    }
    if let Some(name) = oidc {
        let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("next", next).finish();
        let href = esc(&format!("/auth/oidc/start?{query}"));
        body.push_str(&format!("<a class=\"button\" href=\"{href}\">Continue with {}</a>", esc(name)));
    }
    if setup {
        body.push_str(
            "<form id=\"setup\"><label for=\"code\">Setup code</label>\
             <input id=\"code\" name=\"code\" autocomplete=\"off\" minlength=\"44\" maxlength=\"64\" required>\
             <button>Finish setup</button></form>",
        );
    }
    if !passkeys && oidc.is_none() && !setup {
        body.push_str(
            "<p>Ask an agent that has your owner key for a sign-in link, or run this on the server:</p>\
             <pre><code>crabwire login-link</code></pre>",
        );
    }
    body.push_str(
        "</div>\n<div id=\"add-passkey\" hidden><p>Add a passkey to sign in faster next time.</p>\
         <label for=\"passkey-name\">Name</label><input id=\"passkey-name\" maxlength=\"100\" value=\"Passkey\">\
         <button id=\"add\" type=\"button\">Add a passkey</button>\
         <button id=\"skip\" type=\"button\" class=\"quiet\">Not now</button></div>",
    );
    let host = client.base.as_deref().and_then(|b| b.split("://").nth(1)).unwrap_or("this server");
    let head = "<script src=\"/claim-assets/login.js\" defer></script>";
    render(app, StatusCode::OK, &format!("Sign in to {host}"), &body, head, LOGIN_CSP)
}
