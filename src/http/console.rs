//! Owner console shell and static assets, embedded from `web/`.

use super::guard;
use crate::app::SharedApp;
use axum::{
    Extension, Router,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Write, sync::LazyLock};

macro_rules! embed {
    ($($name:literal)*) => {
        &[$(($name, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/web/", $name)))),*]
    };
}

/// Everything in `web/` except the shell and the licences.
const FILES: &[(&str, &[u8])] = embed![
    "agents/amp.webp" "agents/antigravity.webp" "agents/bb.webp" "agents/capy.webp" "agents/chatgpt.webp"
    "agents/claude.webp" "agents/cline.webp" "agents/cloudflare.webp" "agents/cmux.webp" "agents/codex.webp"
    "agents/conductor.webp" "agents/copilot.webp" "agents/cue.webp" "agents/cursor.webp" "agents/deepseek.webp"
    "agents/discord.webp" "agents/dots.webp" "agents/drive.webp" "agents/duet.webp" "agents/emdash.webp" "agents/empires.webp"
    "agents/factory.webp" "agents/fx.webp" "agents/gemini.webp" "agents/github.webp" "agents/goose.webp"
    "agents/grok.webp" "agents/grokbot.webp" "agents/happy.webp" "agents/hark.webp" "agents/herdr.webp"
    "agents/imessage.webp" "agents/instinct.webp" "agents/kiro.webp" "agents/lark.webp" "agents/maestro.webp"
    "agents/matrix.webp" "agents/mcp.webp" "agents/muse.webp" "agents/omp.webp" "agents/openclaw.webp"
    "agents/opencode.webp" "agents/orca.webp" "agents/orchestrator.webp" "agents/paradev.webp" "agents/paseo.webp"
    "agents/notion.webp" "agents/pi.webp" "agents/qwen.webp" "agents/rex.webp" "agents/slack.webp" "agents/squad.webp"
    "agents/telegram.webp" "agents/traycer.webp" "agents/wechat.webp"
    "fonts/display-accents.woff2" "fonts/display-ext.woff2" "fonts/display-vi.woff2" "fonts/display.woff2"
    "fonts/text-ext.woff2" "fonts/text-vi.woff2" "fonts/text.woff2"
    "icons/apple-touch-icon.png" "icons/crabwire-512.png" "icons/crabwire.svg" "icons/favicon.ico" "icons/site.webmanifest"
    "js/api.js" "js/app.js" "js/backup.js" "js/cloud.js" "js/crab.js" "js/dom.js" "js/i18n.js" "js/icons.js" "js/identity.js" "js/lines.js" "js/links.js"
    "js/markdown.js" "js/modes.js" "js/names.js" "js/paged.js"
    "js/pages/about.js" "js/pages/agent.js" "js/pages/agents.js" "js/pages/audit.js" "js/pages/connection.js"
    "js/pages/inbox.js" "js/pages/memory.js" "js/pages/overview.js" "js/pages/project.js" "js/pages/projects.js" "js/pages/settings.js"
    "js/passkeys.js" "js/report.js" "js/sentences.js" "js/setup.js" "js/shape.js" "js/tips.js" "js/ui.js" "js/vendor/i18next.js" "js/write.js"
    "locales/ar.js" "locales/de.js" "locales/en.js" "locales/es.js" "locales/fr.js" "locales/hi.js" "locales/id.js" "locales/it.js" "locales/ja.js"
    "locales/ko.js" "locales/nl.js" "locales/pl.js" "locales/pt.js" "locales/ru.js" "locales/th.js" "locales/tr.js" "locales/uk.js" "locales/vi.js" "locales/zh-Hans.js" "locales/zh-Hant.js"
    "style.css" "theme.js"
];
const SHELL: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/web/index.html"));

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; \
                   img-src 'self' data:; manifest-src 'self'; connect-src 'self'; form-action 'self'; \
                   frame-ancestors 'none'; base-uri 'none'";
const FOREVER: &str = "public, max-age=31536000, immutable";
const HOUR: &str = "public, max-age=3600";
const CHECKED: &str = "no-cache";

struct Asset {
    kind: &'static str,
    etag: String,
    plain: &'static [u8],
    /// For text only; pictures and fonts are compressed already.
    gzip: Option<Vec<u8>>,
}

struct Bundle {
    assets: BTreeMap<&'static str, Asset>,
    /// Part of the address of every file, so that a new build is a new address.
    version: String,
    shell: String,
}

static BUNDLE: LazyLock<Bundle> = LazyLock::new(|| {
    let digest = |prefix: &str| {
        let mut hash = Sha256::new();
        for (name, bytes) in FILES.iter().filter(|(name, _)| name.starts_with(prefix)) {
            hash.update(name);
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        hex::encode(&hash.finalize()[..8])
    };
    let version = digest("");
    let base = format!("/app-assets/assets/{version}");
    let modules =
        FILES.iter().map(|(name, _)| name).filter(|name| name.starts_with("js/") || name.starts_with("locales/en"));
    let modules: String =
        modules.map(|name| format!("<link rel=\"modulepreload\" href=\"{base}/{name}\">\n")).collect();
    let shell = SHELL.replace("{icons}", &digest("icons/")).replace("{base}", &base).replace("{modules}", &modules);
    Bundle { assets: FILES.iter().map(|&(name, bytes)| (name, asset(name, bytes))).collect(), version, shell }
});

/// Names the pages of this program. An open page of another version sees it in every answer of `/api` and starts over.
pub fn version() -> HeaderValue {
    HeaderValue::from_str(&BUNDLE.version).expect("hex")
}

fn asset(name: &str, plain: &'static [u8]) -> Asset {
    let (kind, text) = match name.rsplit('.').next() {
        Some("js") => ("text/javascript; charset=utf-8", true),
        Some("css") => ("text/css; charset=utf-8", true),
        Some("svg") => ("image/svg+xml", true),
        Some("webmanifest") => ("application/manifest+json", true),
        Some("woff2") => ("font/woff2", false),
        Some("png") => ("image/png", false),
        Some("webp") => ("image/webp", false),
        Some("ico") => ("image/x-icon", false),
        _ => ("application/octet-stream", false),
    };
    let packed = || {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::best());
        gzip.write_all(plain).ok()?;
        gzip.finish().ok()
    };
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(plain)[..8]));
    Asset { kind, etag, plain, gzip: if text { packed() } else { None } }
}

pub fn routes() -> Router<SharedApp> {
    let mut r = Router::new()
        .route("/", get(shell))
        .route("/app-assets/assets/theme.js", get(theme))
        .route("/app-assets/assets/{version}/{*name}", get(versioned))
        .route("/assets/{name}", get(shared));
    for section in ["agents", "projects", "tokens", "inbox", "memory", "audit", "settings", "about", "connections"] {
        for path in [format!("/{section}"), format!("/{section}/"), format!("/{section}/{{*rest}}")] {
            r = r.route(&path, get(shell));
        }
    }
    for path in ["/classic", "/classic/", "/classic/{*rest}", "/canvas", "/canvas/", "/canvas/{*rest}"] {
        r = r.route(path, get(moved));
    }
    r
}

/// The page every section starts from, for the signed-in owner only.
async fn shell(State(app): State<SharedApp>, Extension(locale): Extension<guard::Locale>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    if guard::page_owner(&app, &parts).await.is_none() {
        return guard::sign_in_first(&parts.uri);
    }
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ];
    (headers, BUNDLE.shell.replace("{lang}", locale.0)).into_response()
}

async fn versioned(Path((version, name)): Path<(String, String)>, headers: HeaderMap) -> Response {
    let current = version == BUNDLE.version;
    file(current.then_some(name.as_str()), FOREVER, &headers)
}

/// Not versioned: the sign-in page loads it too, and it has to be current.
async fn theme(headers: HeaderMap) -> Response {
    file(Some("theme.js"), CHECKED, &headers)
}

async fn shared(Path(name): Path<String>, headers: HeaderMap) -> Response {
    let found = match name.as_str() {
        "theme.js" => Some("theme.js".to_string()),
        "favicon.ico" | "apple-touch-icon.png" | "site.webmanifest" | "crabwire.svg" | "crabwire-512.png" => {
            Some(format!("icons/{name}"))
        }
        "display.woff2" | "text.woff2" | "text-ext.woff2" => Some(format!("fonts/{name}")),
        _ => None,
    };
    file(found.as_deref(), HOUR, &headers)
}

fn file(name: Option<&str>, cache: &'static str, asked: &HeaderMap) -> Response {
    let Some(asset) = name.and_then(|name| BUNDLE.assets.get(name)) else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let listed = |name| asked.get_all(name).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    let mut res = if listed(header::IF_NONE_MATCH).any(|tag| tag.trim() == asset.etag || tag.trim() == "*") {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let gzip = listed(header::ACCEPT_ENCODING).any(|e| {
            let mut parts = e.split(';').map(str::trim);
            parts.next() == Some("gzip") && !parts.any(|q| matches!(q, "q=0" | "q=0.0" | "q=0.00" | "q=0.000"))
        });
        let mut res = match &asset.gzip {
            Some(packed) if gzip => ([(header::CONTENT_ENCODING, "gzip")], packed.as_slice()).into_response(),
            _ => asset.plain.into_response(),
        };
        res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.kind));
        res
    };
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if asset.gzip.is_some() {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Ok(etag) = HeaderValue::from_str(&asset.etag) {
        headers.insert(header::ETAG, etag);
    }
    res
}

/// Addresses of earlier consoles.
async fn moved(uri: Uri) -> Response {
    let path = uri.path().trim_end_matches('/');
    let to = if path == "/classic" {
        let query = uri.query().unwrap_or_default();
        let notice =
            url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "notice").map(|(_, value)| value);
        match notice.as_deref() {
            Some(n @ ("approved" | "rejected" | "send-failed" | "decide-refused")) => format!("/inbox?notice={n}"),
            Some(n @ ("avatar-saved" | "avatar-refused")) => format!("/agents?notice={n}"),
            _ => "/".into(),
        }
    } else {
        let section = path.strip_prefix("/classic/").and_then(|rest| rest.split('/').next());
        match section {
            Some("inbox" | "requests" | "approvals") => "/inbox",
            Some("agents" | "avatars" | "personas" | "tokens" | "pairing" | "keys") => "/agents",
            _ => "/",
        }
        .into()
    };
    (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, to)]).into_response()
}

#[cfg(test)]
mod tests;
