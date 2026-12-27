use super::*;
use crate::{app::App, config, http::login::create_link};
use axum::body::Body;
use flate2::read::GzDecoder;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::PathBuf,
};
use tower::ServiceExt;

const BASE: &str = "https://crabwire.example.com";

fn app() -> SharedApp {
    App::for_tests(config::test_config(json!({})))
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

async fn call(app: &SharedApp, method: &str, path: &str, headers: &[(&str, &str)], body: String) -> Answer {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let res = crate::http::router(app.clone()).oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
    let (parts, body) = res.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap().to_vec();
    Answer { status: parts.status.as_u16(), headers: parts.headers, body }
}

async fn get(app: &SharedApp, path: &str, headers: &[(&str, &str)]) -> Answer {
    call(app, "GET", path, headers, String::new()).await
}

async fn sign_in(app: &SharedApp) -> String {
    let (url, _) = create_link(app).unwrap();
    let body = json!({"token": url.split("#t=").nth(1)}).to_string();
    let host = BASE.trim_start_matches("https://");
    let res = call(app, "POST", "/auth/link", &[("origin", BASE), ("host", host)], body).await;
    assert_eq!(res.status, 204);
    res.header("set-cookie").split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn answers_name_the_version_of_the_pages() {
    let app = app();
    let cookie = sign_in(&app).await;
    let page = get(&app, "/", &[("cookie", &cookie)]).await;
    for headers in [&[("cookie", cookie.as_str())][..], &[]] {
        let res = get(&app, "/api/inbox/count", headers).await;
        assert!(page.text().contains(&format!("/assets/{}/js/app.js", res.header("x-crabwire-pages"))));
    }
}

#[tokio::test]
async fn pages_need_the_owner() {
    let app = app();
    for (path, next) in [
        ("/", "%2F"),
        ("/inbox/h_0123456789abcdef?project=a&q=x%20y", "%2Finbox%2Fh_0123456789abcdef%3Fproject%3Da%26q%3Dx%2520y"),
        ("/projects/site", "%2Fprojects%2Fsite"),
        ("/connections", "%2Fconnections"),
        ("/agents/", "%2Fagents%2F"),
    ] {
        for headers in [&[][..], &[("authorization", "Bearer anything")]] {
            let res = get(&app, path, headers).await;
            assert_eq!((res.status, res.header("location")), (303, format!("/login?next={next}").as_str()));
            assert_eq!((res.header("cache-control"), res.header("referrer-policy")), ("no-store", "no-referrer"));
        }
    }
    let cookie = sign_in(&app).await;
    for path in [
        "/",
        "/agents",
        "/agents/routine:a:b",
        "/tokens/",
        "/inbox/x/y",
        "/memory",
        "/audit",
        "/settings",
        "/about",
        "/connections/slack",
        "/projects",
        "/projects/site",
    ] {
        let res = get(&app, path, &[("cookie", &cookie), ("accept-language", "de"), ("accept", "text/html")]).await;
        assert_eq!((res.status, res.header("content-type")), (200, "text/html; charset=utf-8"), "{path}");
        assert!(res.text().contains("<html lang=\"de\">") && !res.text().contains('{'));
        for (name, value) in [
            ("cache-control", "no-store"),
            ("content-security-policy", CSP),
            ("referrer-policy", "same-origin"),
            ("x-content-type-options", "nosniff"),
            ("x-frame-options", "DENY"),
            ("x-robots-tag", "noindex, nofollow"),
        ] {
            assert_eq!(res.header(name), value);
        }
        assert!(res.header("vary").contains("Cookie") && res.header("vary").contains("Accept-Language"));
    }
    assert_eq!(get(&app, "/nowhere", &[("cookie", &cookie)]).await.status, 404);
}

#[tokio::test]
async fn files_are_cached_for_ever_at_their_version() {
    let app = app();
    let cookie = sign_in(&app).await;
    let shell = get(&app, "/", &[("cookie", &cookie)]).await;
    let mut linked: Vec<_> = shell.text().split('"').filter(|part| part.starts_with("/a")).collect();
    linked.dedup();
    assert!(linked.len() > 30);
    for path in linked {
        let res = get(&app, path, &[]).await;
        assert_eq!((res.status, res.header("x-content-type-options")), (200, "nosniff"), "{path}");
        let cache = match path {
            "/app-assets/assets/theme.js" => CHECKED,
            _ if path.starts_with("/app-assets/") => FOREVER,
            _ => HOUR,
        };
        assert_eq!(res.header("cache-control"), cache, "{path}");
        let again = get(&app, path, &[("if-none-match", res.header("etag"))]).await;
        assert_eq!((again.status, again.body.len(), again.header("cache-control")), (304, 0, cache));
    }
    let style = format!("/app-assets/assets/{}/style.css", BUNDLE.version);
    let packed = get(&app, &style, &[("accept-encoding", "br, gzip;q=0.8")]).await;
    assert_eq!((packed.header("content-encoding"), packed.header("vary")), ("gzip", "Accept-Encoding"));
    let mut plain = String::new();
    GzDecoder::new(packed.body.as_slice()).read_to_string(&mut plain).unwrap();
    assert_eq!(plain, include_str!("../../../web/style.css"));
    assert_eq!(get(&app, &style, &[("accept-encoding", "gzip;q=0")]).await.header("content-encoding"), "");
}

#[tokio::test]
async fn other_files_are_not_served() {
    let app = app();
    for path in [
        "/app-assets/index.html",
        "/app-assets/assets/index.html",
        "/app-assets/assets/0000000000000000/style.css",
        "/app-assets/assets/{version}/index.html",
        "/app-assets/assets/{version}/../../../Cargo.toml",
        "/app-assets/assets/{version}/%2e%2e%2f%2e%2e%2fCargo.toml",
        "/assets/style.css",
        "/assets/..%2findex.html",
        "/provision",
    ] {
        let path = path.replace("{version}", &BUNDLE.version);
        assert_eq!(get(&app, &path, &[]).await.status, 404, "{path}");
    }
}

#[tokio::test]
async fn old_addresses_move() {
    let app = app();
    for (from, to) in [
        ("/classic", "/"),
        ("/classic/keys/x", "/agents"),
        ("/classic/approvals", "/inbox"),
        ("/classic/personas", "/agents"),
        ("/classic/what?notice=approved", "/"),
        ("/classic?notice=send-failed&x=1", "/inbox?notice=send-failed"),
        ("/classic?notice=avatar-refused", "/agents?notice=avatar-refused"),
        ("/classic?notice=//evil.example", "/"),
        ("/canvas/a/b", "/"),
    ] {
        for method in ["GET", "HEAD"] {
            let res = call(&app, method, from, &[], String::new()).await;
            assert_eq!((res.status, res.header("location"), res.body.len()), (308, to, 0), "{method} {from}");
        }
    }
}

/// Everything below `web/` that is meant to be served is embedded.
#[test]
fn nothing_is_left_out() {
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/web"));
    let (mut found, mut open) = (BTreeSet::new(), vec![root.clone()]);
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path);
            } else {
                found.insert(path.strip_prefix(&root).unwrap().to_str().unwrap().replace('\\', "/"));
            }
        }
    }
    found.retain(|name| !["index.html", "fonts/OFL.txt", "js/vendor/i18next-LICENSE.txt"].contains(&name.as_str()));
    assert_eq!(found, FILES.iter().map(|(name, _)| name.to_string()).collect());
}

fn scripts() -> impl Iterator<Item = (&'static str, &'static str)> {
    FILES
        .iter()
        .filter(|(name, _)| name.ends_with(".js"))
        .map(|(name, code)| (*name, std::str::from_utf8(code).unwrap()))
}

#[test]
fn every_import_leads_to_a_file() {
    let import = regex::Regex::new(r#"(?:from|import)\s*\(?"(\.[^"]+)""#).unwrap();
    let mut seen = 0;
    for (name, code) in scripts() {
        let at = url::Url::parse("http://x/").unwrap().join(name).unwrap();
        for found in import.captures_iter(code) {
            let to = at.join(&found[1]).unwrap();
            assert!(BUNDLE.assets.contains_key(to.path().trim_start_matches('/')), "{name} imports {}", &found[1]);
            seen += 1;
        }
    }
    assert!(seen > 50);
}

#[test]
fn every_message_exists() {
    let messages = std::str::from_utf8(BUNDLE.assets["locales/en.js"].plain).unwrap();
    let key = regex::Regex::new(r#"(?m)(?:^|[ ,{])"?([\w.\-]+)"?: ""#).unwrap();
    let known = key.captures_iter(messages).map(|c| c.get(1).unwrap().as_str());
    let known: BTreeSet<_> = known.map(|key| key.strip_suffix("_other").unwrap_or(key)).collect();
    let used = regex::Regex::new(r#"\b(?:t|rich)\("([\w.\-]+)""#).unwrap();
    for (name, code) in scripts() {
        for found in used.captures_iter(code) {
            assert!(known.contains(&found[1]), "{name} uses {}", &found[1]);
        }
    }
}

/// Each language has every message, with the same arguments, and the server knows the same languages.
#[test]
fn every_language_is_complete() {
    let entry = regex::Regex::new(r#"(?:^|[ ,{])"?([\w.\-]+)"?: "((?:[^"\\]|\\.)*)""#).unwrap();
    let argument = regex::Regex::new(r"\{\w+\}").unwrap();
    let messages = |tag: &str| -> BTreeMap<String, BTreeSet<String>> {
        let text = std::str::from_utf8(BUNDLE.assets[format!("locales/{tag}.js").as_str()].plain).unwrap();
        let mut all: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for found in text.lines().flat_map(|line| entry.captures_iter(line)) {
            assert!(!found[2].trim().is_empty(), "{tag}: {} is empty", &found[1]);
            let plural = ["_zero", "_one", "_two", "_few", "_many", "_other"];
            let key = plural.iter().find_map(|form| found[1].strip_suffix(form)).unwrap_or(&found[1]);
            let arguments = argument.find_iter(&found[2]).map(|m| m.as_str().to_string());
            all.entry(key.to_string()).or_default().extend(arguments);
        }
        all
    };
    let english = messages("en");
    assert!(english.len() > 500);
    for tag in guard::LANGUAGES {
        assert_eq!(messages(tag), english, "{tag}");
    }
    let code = std::str::from_utf8(BUNDLE.assets["js/i18n.js"].plain).unwrap();
    let names = code.split("NAMES = {").nth(1).unwrap().split("};").next().unwrap();
    let named: BTreeSet<_> = entry.captures_iter(names).map(|c| c.get(1).unwrap().as_str()).collect();
    assert_eq!(named, guard::LANGUAGES.iter().copied().collect());
}

/// Text of agents and providers only ever becomes text.
#[test]
fn nothing_is_parsed_as_html() {
    for (name, code) in scripts() {
        for way in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function"] {
            assert!(!code.contains(way), "{name} uses {way}");
        }
    }
}
