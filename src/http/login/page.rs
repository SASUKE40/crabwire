//! The sign-in page.

use super::Client;
use crate::{
    app::SharedApp,
    http::guard::{escape, render},
};
use axum::{http::StatusCode, response::Response};
use serde_json::Value;

/// It works without the console bundle; `login.js` runs the passkey and link steps.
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
        let href = escape(&format!("/auth/oidc/start?{query}"));
        body.push_str(&format!("<a class=\"button\" href=\"{href}\">Continue with {}</a>", escape(name)));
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
    render(app, StatusCode::OK, &format!("Sign in to {host}"), &body, "'self'", Some("login.js"))
}
