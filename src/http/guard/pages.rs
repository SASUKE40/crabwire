//! Small server-rendered pages for the owner: sign-in, consent, claims, approvals. Style and scripts are files, so the
//! content security policy stays strict.

use crate::app::SharedApp;
use axum::{
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

/// `GET /claim-assets/{name}`
pub async fn asset(State(app): State<SharedApp>, Path(name): Path<String>) -> Response {
    let (kind, text) = match name.as_str() {
        "page.css" => ("text/css; charset=utf-8", format!("{}{}", accent(&app), include_str!("page.css"))),
        "login.js" => ("text/javascript; charset=utf-8", include_str!("../login/login.js").into()),
        _ => return (StatusCode::NOT_FOUND, "Not Found").into_response(),
    };
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "public, max-age=3600"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, text).into_response()
}

/// The colour of the brand as a custom property, when one is set.
fn accent(app: &SharedApp) -> String {
    let valid = |c: &&str| c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    let color = app.cfg.str("branding.accent_color").filter(valid);
    color.map(|c| format!(":root {{ --accent: {c}; }}\n")).unwrap_or_default()
}

/// Escapes text for element content and quoted attributes.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A complete page. `title` is text; `body` is HTML: escape every value in it. `form_action` is the CSP source list
/// for forms, `'none'` for pages without one.
pub fn page(app: &SharedApp, status: StatusCode, title: &str, body: &str, form_action: &str) -> Response {
    render(app, status, title, body, form_action, None)
}

/// [`page`] with one of our own scripts, which may call this server.
pub fn render(
    app: &SharedApp,
    status: StatusCode,
    title: &str,
    body: &str,
    form_action: &str,
    script: Option<&str>,
) -> Response {
    let scripts = if script.is_some() { "script-src 'self'; connect-src 'self'; " } else { "" };
    let csp = format!(
        "default-src 'none'; {scripts}style-src 'self'; font-src 'self'; img-src 'self'; \
         form-action {form_action}; frame-ancestors 'none'; base-uri 'none'"
    );
    // The first one applies the theme the owner chose in the console, before anything is drawn.
    let script = script.map(|s| {
        format!(
            "<script src=\"/app-assets/assets/theme.js\"></script><script src=\"/claim-assets/{s}\" defer></script>"
        )
    });
    let script = script.unwrap_or_default();
    let (title, brand) = (escape(title), escape(app.cfg.str("branding.display_name").unwrap_or("crabwire")));
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} · {brand}</title><link rel=\"stylesheet\" href=\"/claim-assets/page.css\">{script}</head>\
         <body><main><p class=\"brand\">{brand}</p><h1>{title}</h1>\n{body}\n</main></body></html>\n"
    );
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
        (header::CACHE_CONTROL, "no-store".into()),
        (header::CONTENT_SECURITY_POLICY, csp),
        (header::X_FRAME_OPTIONS, "DENY".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::REFERRER_POLICY, "same-origin".into()),
    ];
    (status, headers, [("x-robots-tag", "noindex, nofollow")], html).into_response()
}

/// A page that only says something.
pub fn message(app: &SharedApp, status: StatusCode, title: &str, text: &str) -> Response {
    page(app, status, title, &format!("<p>{}</p>", escape(text)), "'none'")
}
