//! Small server-rendered pages. No scripts; the one style sheet is allowed by its hash.

use crate::{app::SharedApp, util};
use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

const STYLE: &str = "
:root{color-scheme:light dark;--bg:#f4f4f2;--card:#fff;--ink:#1c1d1f;--dim:#63666b;--line:#dcdcd8}
@media (prefers-color-scheme:dark){:root{--bg:#131416;--card:#1d1f22;--ink:#ececea;--dim:#a0a3a8;--line:#34373b}}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;display:grid;place-items:center;padding:1.5rem;background:var(--bg);color:var(--ink);
font:16px/1.55 system-ui,sans-serif}
main{width:100%;max-width:29rem;padding:1.75rem;background:var(--card);border:1px solid var(--line);
border-top:4px solid var(--accent);border-radius:10px}
.brand{margin:0 0 1rem;color:var(--dim);font-size:.85rem;letter-spacing:.04em}
h1{margin:0 0 .75rem;font-size:1.3rem;line-height:1.3}
p{margin:.6rem 0}
dl{margin:1.1rem 0;display:grid;grid-template-columns:auto 1fr;gap:.45rem 1rem}
dt{color:var(--dim)}
dd{margin:0;overflow-wrap:anywhere}
code{font:.92em ui-monospace,monospace;overflow-wrap:anywhere}
.dim{color:var(--dim);font-size:.9rem}
form{display:flex;flex-wrap:wrap;gap:.6rem;margin-top:1.3rem}
button{flex:1 1 8rem;padding:.65rem 1rem;border:1px solid var(--line);border-radius:7px;background:transparent;
color:inherit;font:inherit;cursor:pointer}
button.main{background:var(--ink);border-color:var(--ink);color:var(--card)}
button:focus-visible{outline:3px solid var(--accent);outline-offset:2px}
";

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

fn accent(app: &SharedApp) -> &str {
    let valid = |c: &&str| c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    app.cfg.str("branding.accent_color").filter(valid).unwrap_or("#64748b")
}

/// A complete page. `body` is trusted HTML: escape every value in it. `form_action` is the CSP source list for
/// forms, `'none'` for pages without one.
pub fn page(app: &SharedApp, status: StatusCode, title: &str, body: &str, form_action: &str) -> Response {
    let style = format!(":root{{--accent:{}}}{STYLE}", accent(app));
    let csp = format!(
        "default-src 'none'; style-src 'sha256-{}'; form-action {form_action}; frame-ancestors 'none'; base-uri 'none'",
        util::b64(Sha256::digest(&style))
    );
    let brand = escape(app.cfg.str("branding.display_name").unwrap_or("crabwire"));
    let title = escape(title);
    let html = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{title} · {brand}</title><style>{style}</style></head>\
         <body><main><p class=\"brand\">{brand}</p><h1>{title}</h1>{body}</main></body></html>\n"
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
