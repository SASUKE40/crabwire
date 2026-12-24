//! Who may ask for a token: dynamic registration, metadata documents, unregistered public clients, redirect rules.

use super::REDIRECT_LIMITS;
use crate::{Error, Result, app::SharedApp, net, util};
use futures::StreamExt;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use std::{sync::LazyLock, time::Duration};
use url::{Host, Url};

const MAX_CLIENTS: i64 = 500;
const UNUSED_TTL: f64 = 7.0 * 86_400.0;
const DOCUMENT_TTL: f64 = 3600.0;
const DOCUMENT_LIMIT: usize = 64 * 1024;
const MAX_CACHED: usize = 500;
const GRANTS: [&str; 2] = ["authorization_code", "refresh_token"];

#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub id: String,
    /// `dynamic`, `document` or `implicit`.
    pub kind: &'static str,
    pub name: Option<String>,
    pub redirect_uris: Vec<String>,
    /// `none`, `client_secret_post` or `client_secret_basic`.
    pub auth_method: String,
    pub secret_hash: Option<String>,
}

impl Client {
    /// The redirect URI to use for a request, or `None` when the client did not register it.
    pub fn redirect_uri(&self, asked: Option<&str>) -> Option<String> {
        match (asked, &self.redirect_uris[..]) {
            (None, [only]) => Some(only.clone()),
            (None, _) => None,
            (Some(asked), known) => known.iter().any(|k| same_redirect(k, asked)).then(|| asked.to_string()),
        }
    }
}

fn invalid_client(text: impl Into<String>) -> Error {
    Error::new(401, "invalid_client", text)
}

// ---- Redirect URIs ----

fn is_loopback(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Exact match, or the same loopback address with any port.
fn same_redirect(known: &str, asked: &str) -> bool {
    if known == asked {
        return true;
    }
    let (Ok(known), Ok(asked)) = (Url::parse(known), Url::parse(asked)) else { return false };
    let bare = |u: &Url| u.username().is_empty() && u.password().is_none() && u.fragment().is_none();
    is_loopback(&known)
        && is_loopback(&asked)
        && bare(&known)
        && bare(&asked)
        && known.host() == asked.host()
        && known.path() == asked.path()
        && known.query() == asked.query()
}

/// Whether a client may name this redirect URI at all.
pub fn redirect_allowed(app: &SharedApp, uri: &str) -> bool {
    const REFUSED: &[&str] = &["javascript", "data", "vbscript", "file", "blob", "about", "filesystem"];
    let clean = !uri.contains(|c: char| c.is_control() || c.is_whitespace()) && uri.len() <= REDIRECT_LIMITS;
    let Some(url) = Url::parse(uri).ok().filter(|u| clean && u.fragment().is_none()) else { return false };
    let safe = match url.scheme() {
        "https" => url.has_host(),
        "http" => is_loopback(&url),
        scheme => !REFUSED.contains(&scheme),
    };
    let patterns = app.cfg.strings("auth.redirect_uris").or(app.cfg.str("auth.redirect_uris").map(|s| vec![s.into()]));
    safe && patterns.is_none_or(|list| list.iter().any(|p| matches_pattern(p, &url)))
}

/// An exact value, or a prefix ending in `/*`. Loopback patterns match any port.
fn matches_pattern(pattern: &str, url: &Url) -> bool {
    let (base, prefix) = pattern.strip_suffix("/*").map_or((pattern, false), |p| (p, true));
    let Ok(base) = Url::parse(base) else { return false };
    let loopback = is_loopback(&base) && is_loopback(url);
    let same_place = base.scheme() == url.scheme()
        && base.host() == url.host()
        && base.username() == url.username()
        && base.password() == url.password()
        && (loopback || base.port_or_known_default() == url.port_or_known_default());
    let same_path = if prefix {
        url.path().strip_prefix(base.path().trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
    } else {
        base.path() == url.path() && base.query() == url.query()
    };
    same_place && same_path
}

// ---- Stored clients ----

fn from_row(r: &Row) -> rusqlite::Result<Client> {
    let uris: String = r.get("redirect_uris")?;
    let kind: String = r.get("kind")?;
    Ok(Client {
        id: r.get("id")?,
        kind: ["document", "implicit"].into_iter().find(|k| *k == kind).unwrap_or("dynamic"),
        name: r.get("name")?,
        redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
        auth_method: r.get("auth_method")?,
        secret_hash: r.get("secret_hash")?,
    })
}

pub fn stored(app: &SharedApp, id: &str) -> Result<Option<Client>> {
    app.store.with(|c| Ok(c.query_row("SELECT * FROM oauth_clients WHERE id=?1", [id], from_row).optional()?))
}

/// Inserts or refreshes a row. `used_at` and the creation time of an existing row stay.
pub fn save(c: &Connection, client: &Client) -> Result<()> {
    c.execute(
        "INSERT INTO oauth_clients (id, kind, name, redirect_uris, auth_method, secret_hash, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name, redirect_uris=excluded.redirect_uris",
        params![
            client.id,
            client.kind,
            client.name,
            json!(client.redirect_uris).to_string(),
            client.auth_method,
            client.secret_hash,
            util::now()
        ],
    )?;
    Ok(())
}

/// Makes room by dropping registrations nobody used, then fails when the instance is still full.
fn check_room(c: &Connection) -> Result<()> {
    c.execute(
        "DELETE FROM oauth_clients WHERE kind!='document' AND used_at IS NULL AND created_at<?1",
        [util::now() - UNUSED_TTL],
    )?;
    let count: i64 = c.query_row("SELECT count(*) FROM oauth_clients WHERE kind!='document'", [], |r| r.get(0))?;
    if count >= MAX_CLIENTS {
        let text = "This server has reached its limit of registered clients. Try again later.";
        return Err(Error::new(503, "temporarily_unavailable", text));
    }
    Ok(())
}

/// The client behind an id that is already known: a stored row, or a metadata document.
pub async fn resolve(app: &SharedApp, id: &str) -> Result<Option<Client>> {
    if id.starts_with("https://") { document(app, id).await.map(Some) } else { stored(app, id) }
}

/// A new public client that is bound to the redirect URI of its first request. Not stored yet.
pub fn implicit(id: &str, redirect_uri: &str) -> Option<Client> {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$").unwrap());
    ID.is_match(id).then(|| Client {
        id: id.into(),
        kind: "implicit",
        name: None,
        redirect_uris: vec![redirect_uri.into()],
        auth_method: "none".into(),
        secret_hash: None,
    })
}

pub fn room_for_another(app: &SharedApp) -> Result<()> {
    app.store.tx(|tx| check_room(tx))
}

/// Stores a new client unless the instance is full.
pub fn add(app: &SharedApp, client: &Client) -> Result<()> {
    app.store.tx(|tx| {
        check_room(tx)?;
        save(tx, client)
    })
}

// ---- Dynamic registration ----

/// `POST /register`: the client and the answer to send.
pub fn register(app: &SharedApp, body: &[u8]) -> Result<Value> {
    let body: Map<String, Value> = serde_json::from_slice(body)
        .map_err(|_| Error::new(400, "invalid_client_metadata", "Send the client metadata as a JSON object."))?;
    let texts = |name: &str| -> Vec<String> {
        let items = body.get(name).and_then(Value::as_array).into_iter().flatten();
        items.filter_map(|v| v.as_str().map(str::to_string)).collect()
    };
    let mut redirect_uris = texts("redirect_uris");
    redirect_uris.retain(|uri| redirect_allowed(app, uri));
    if redirect_uris.is_empty() {
        let text = "None of the redirect URIs can be used. Send an https, loopback http or app-scheme URI.";
        return Err(Error::new(400, "invalid_redirect_uri", text));
    }
    let method = body.get("token_endpoint_auth_method").and_then(Value::as_str).unwrap_or("none");
    let method = super::AUTH_METHODS.into_iter().find(|m| *m == method).unwrap_or("none");
    let asked = texts("grant_types");
    let mut grants: Vec<&str> = GRANTS.into_iter().filter(|g| asked.iter().any(|a| a == g)).collect();
    if grants.is_empty() {
        grants = GRANTS.to_vec();
    }
    let name = body.get("client_name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty());
    let name: Option<String> = name.map(|n| n.chars().take(100).collect());
    let secret = (method != "none").then(|| util::token(32));
    let client = Client {
        id: format!("cb_{}", util::token(18)),
        kind: "dynamic",
        name,
        redirect_uris,
        auth_method: method.into(),
        secret_hash: secret.as_ref().map(util::sha256_hex),
    };
    add(app, &client)?;
    let mut answer = json!({
        "client_id": client.id, "client_id_issued_at": util::now() as i64, "redirect_uris": client.redirect_uris,
        "token_endpoint_auth_method": method, "grant_types": grants, "response_types": ["code"],
    });
    if let Some(name) = client.name {
        answer["client_name"] = name.into();
    }
    if let Some(secret) = secret {
        answer["client_secret"] = secret.into();
        answer["client_secret_expires_at"] = 0.into();
    }
    Ok(answer)
}

// ---- Client ID metadata documents ----

/// Checks a metadata document address without contacting anything.
fn document_url(app: &SharedApp, id: &str) -> Result<Url> {
    let refuse = |why: &str| invalid_client(format!("The client id cannot be used: {why}."));
    let url = net::check_public_url(id).map_err(|e| refuse(&e.message))?;
    if url.path() == "/" {
        return Err(refuse("the URL needs a path"));
    }
    if let Some(Host::Domain(host)) = url.host() {
        let host = host.trim_end_matches('.');
        if ["lan", "home.arpa"].iter().any(|s| within(host, s)) {
            return Err(refuse("the URL must point at a public host"));
        }
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let allowed = app.cfg.strings("auth.cimd_hosts").or(app.cfg.str("auth.cimd_hosts").map(|s| vec![s.into()]));
    if allowed.is_some_and(|list| !list.iter().any(|entry| within(host, &entry.to_lowercase()))) {
        return Err(refuse("its host is not on the allow list"));
    }
    Ok(url)
}

/// `host` equals `domain` or is a subdomain of it.
pub fn within(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.'))
}

async fn document(app: &SharedApp, id: &str) -> Result<Client> {
    let url = document_url(app, id)?;
    let now = util::now();
    let cached = {
        let cache = app.oauth.documents.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(id).filter(|(at, _)| (0.0..DOCUMENT_TTL).contains(&(now - at))).map(|(_, client)| client.clone())
    };
    if let Some(client) = cached {
        return Ok(client);
    }
    let mut client = fetch_document(&app.net.public, url, id)
        .await
        .map_err(|why| invalid_client(format!("The client's metadata document cannot be used: {why}.")))?;
    client.redirect_uris.retain(|uri| redirect_allowed(app, uri));
    if client.redirect_uris.is_empty() {
        return Err(invalid_client("The client's metadata document lists no usable redirect URI."));
    }
    let mut cache = app.oauth.documents.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CACHED {
        cache.clear();
    }
    cache.insert(id.into(), (now, client.clone()));
    Ok(client)
}

async fn fetch_document(http: &reqwest::Client, url: Url, id: &str) -> Result<Client, &'static str> {
    let request = http.get(url).header("accept", "application/json").timeout(Duration::from_secs(5));
    let res = request.send().await.map_err(|_| "it could not be fetched")?;
    if res.status() != 200 {
        return Err("the answer was not status 200");
    }
    let mut body = vec![];
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk.map_err(|_| "it could not be read")?);
        if body.len() > DOCUMENT_LIMIT {
            return Err("it is larger than 64 KiB");
        }
    }
    let doc: Map<String, Value> = serde_json::from_slice(&body).map_err(|_| "it is not a JSON object")?;
    if doc.get("client_id").and_then(Value::as_str) != Some(id) {
        return Err("its client_id is not its own address");
    }
    let uris = doc.get("redirect_uris").and_then(Value::as_array).into_iter().flatten();
    let name = doc.get("client_name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty());
    Ok(Client {
        id: id.into(),
        kind: "document",
        name: name.map(|n| n.chars().take(100).collect()),
        redirect_uris: uris.filter_map(|v| v.as_str().map(str::to_string)).collect(),
        auth_method: "none".into(),
        secret_hash: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config};
    use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};

    fn app(auth: Value) -> SharedApp {
        App::for_tests(test_config(json!({"auth": auth})))
    }

    #[test]
    fn redirect_rules() {
        let open = app(json!({}));
        for ok in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:5000/cb",
            "http://127.0.0.1/cb",
            "http://[::1]:9/cb",
            "cursor://anysphere.cursor-mcp/oauth/callback",
            "https://app.example.com/cb?x=1",
        ] {
            assert!(redirect_allowed(&open, ok), "{ok}");
        }
        for bad in [
            "https://a.example/cb#frag",
            "https://a.example/cb#",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "blob:https://a.example/x",
            "about:blank",
            "http://example.com/cb",
            "http://localhost.evil.com/cb",
            "http://localhost@evil.com/cb",
            "https://",
            "https://a.example/c b",
            "https://a.example/\ncb",
            "not a url",
        ] {
            assert!(!redirect_allowed(&open, bad), "{bad}");
        }
    }

    #[test]
    fn redirect_allow_list() {
        let app =
            app(json!({"redirect_uris": ["https://a.example/cb", "https://b.example/oauth/*", "http://localhost/*"]}));
        for ok in ["https://a.example/cb", "https://b.example/oauth/x/y", "http://localhost:4444/any"] {
            assert!(redirect_allowed(&app, ok), "{ok}");
        }
        for bad in [
            "https://a.example/cb/x",
            "https://a.example/cb?x=1",
            "https://b.example/oauthx",
            "https://b.example/oauth/../admin",
            "https://b.example.evil.com/oauth/x",
            "https://b.example:444/oauth/x",
            "https://u@b.example/oauth/x",
            "http://127.0.0.1/any",
        ] {
            assert!(!redirect_allowed(&app, bad), "{bad}");
        }
    }

    #[test]
    fn requests_match_registered_uris() {
        let client = |uris: &[&str]| Client {
            redirect_uris: uris.iter().map(|u| u.to_string()).collect(),
            ..implicit("x", "y").unwrap()
        };
        let one = client(&["http://localhost:5000/cb"]);
        assert_eq!(one.redirect_uri(None).unwrap(), "http://localhost:5000/cb");
        assert_eq!(one.redirect_uri(Some("http://localhost:6000/cb")).unwrap(), "http://localhost:6000/cb");
        for bad in ["http://localhost:6000/other", "http://127.0.0.1:5000/cb", "http://localhost.evil.com/cb"] {
            assert!(one.redirect_uri(Some(bad)).is_none(), "{bad}");
        }
        let two = client(&["https://a.example/cb", "https://b.example/cb"]);
        assert!(two.redirect_uri(None).is_none());
        assert!(two.redirect_uri(Some("https://a.example:8443/cb")).is_none());
    }

    #[test]
    fn registration_filters_and_defaults() {
        let app = app(json!({}));
        let register = |v: Value| register(&app, v.to_string().as_bytes());
        let a = register(json!({
            "redirect_uris": ["http://evil.com/x", "https://ok.example/cb", 7], "client_name": format!(" {} ", "n".repeat(120)),
            "token_endpoint_auth_method": "private_key_jwt", "grant_types": ["implicit", "authorization_code"],
        }))
        .unwrap();
        assert_eq!(a["redirect_uris"], json!(["https://ok.example/cb"]));
        assert_eq!(a["token_endpoint_auth_method"], "none");
        assert_eq!(a["grant_types"], json!(["authorization_code"]));
        assert_eq!(a["client_name"].as_str().unwrap().len(), 100);
        assert!(a["client_id"].as_str().unwrap().starts_with("cb_") && a.get("client_secret").is_none());

        let b = register(json!({
            "redirect_uris": ["https://ok.example/cb"], "token_endpoint_auth_method": "client_secret_basic"
        }))
        .unwrap();
        assert_eq!(b["client_secret"].as_str().unwrap().len(), 43);
        assert_eq!(b["client_secret_expires_at"], 0);
        assert_eq!(b["grant_types"], json!(GRANTS));
        let row = stored(&app, b["client_id"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!(row.secret_hash.unwrap(), util::sha256_hex(b["client_secret"].as_str().unwrap()));

        assert_eq!(register(json!([1])).unwrap_err().code, "invalid_client_metadata");
        assert_eq!(register(json!({"redirect_uris": ["http://x.com/"]})).unwrap_err().code, "invalid_redirect_uri");
    }

    #[test]
    fn the_client_cap_drops_stale_registrations_first() {
        let app = app(json!({}));
        app.store
            .tx(|tx| {
                (0..MAX_CLIENTS).try_for_each(|i| save(tx, &implicit(&format!("c{i}"), "https://a.example/").unwrap()))
            })
            .unwrap();
        let next = implicit("next", "https://a.example/").unwrap();
        assert_eq!(add(&app, &next).unwrap_err().status, 503);
        app.store
            .with(|c| Ok(c.execute("UPDATE oauth_clients SET created_at=created_at-700000 WHERE id='c1'", [])?))
            .unwrap();
        add(&app, &next).unwrap();
        assert!(stored(&app, "c1").unwrap().is_none());
    }

    #[test]
    fn unsafe_document_addresses_are_refused_without_a_request() {
        let any = app(json!({}));
        assert!(document_url(&any, "https://claude.ai/oauth/claude-code-client-metadata").is_ok());
        for bad in [
            "https://example.com",
            "https://example.com/",
            "https://example.com/c#x",
            "https://u:p@example.com/c",
            "https://localhost/c",
            "https://a.localhost/c",
            "https://host/c",
            "https://nas.lan/c",
            "https://nas.home.arpa/c",
            "https://a.internal/c",
            "https://10.0.0.1/c",
            "https://[fd00::1]/c",
        ] {
            assert_eq!(document_url(&any, bad).unwrap_err().code, "invalid_client", "{bad}");
        }
        let listed = app(json!({"cimd_hosts": ["example.com"]}));
        assert!(document_url(&listed, "https://a.example.com/c").is_ok());
        assert!(document_url(&listed, "https://badexample.com/c").is_err());
    }

    #[tokio::test]
    async fn document_fetching() {
        let doc = |id: &str| json!({"client_id": id, "client_name": "Demo", "redirect_uris": ["https://a.example/cb"]});
        let padded = |n: usize| {
            let mut text = doc("id").to_string();
            text.push_str(&" ".repeat(n - text.len()));
            text
        };
        let (exact, big) = (padded(DOCUMENT_LIMIT), padded(DOCUMENT_LIMIT + 1));
        let routes = Router::new()
            .route("/ok", get(move || async move { doc("id").to_string() }))
            .route("/exact", get(move || async move { exact }))
            .route("/big", get(move || async move { big }))
            .route("/moved", get(|| async { (StatusCode::FOUND, [("location", "/ok")]).into_response() }))
            .route("/list", get(|| async { "[]" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await });
        let net = net::Net::new().unwrap();
        let fetch = async |path: &str, id: &str| {
            fetch_document(&net.api, Url::parse(&format!("{base}{path}")).unwrap(), id).await
        };
        let client = fetch("/ok", "id").await.unwrap();
        assert_eq!((client.name.as_deref(), client.auth_method.as_str()), (Some("Demo"), "none"));
        assert!(fetch("/exact", "id").await.is_ok());
        assert!(fetch("/ok", "other").await.is_err());
        for path in ["/big", "/moved", "/list", "/missing"] {
            assert!(fetch(path, "id").await.is_err(), "{path}");
        }
    }
}
