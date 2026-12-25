use super::*;
use crate::{app::App, config, core::pairing};
use axum::body::Body;
use ciborium::cbor;
use jsonwebtoken::{Algorithm, EncodingKey, encode};
use ring::{
    rand::SystemRandom,
    signature::{
        ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair, RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents,
    },
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

pub const BASE: &str = "https://crabwire.example.com";
/// An RSA key for the tests, made anew by every run.
pub static RSA_PEM: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| private_key(&["RSA", "-pkeyopt", "rsa_keygen_bits:2048"]));

/// A new PKCS #8 key in PEM form; `kind` is the algorithm and its options.
pub fn private_key(kind: &[&str]) -> String {
    let made = std::process::Command::new("openssl").args(["genpkey", "-algorithm"]).args(kind).output();
    String::from_utf8(made.expect("openssl makes the test keys").stdout).unwrap()
}

pub fn app(root: Value) -> SharedApp {
    App::for_tests(config::test_config(root))
}

fn app_with_env(root: Value, name: &str, value: &str) -> SharedApp {
    let mut cfg = config::test_config(root);
    cfg.env.insert(name.into(), value.into());
    App::for_tests(cfg)
}

/// One answer: status, headers and body.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub text: String,
}

impl Answer {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap()
    }
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
    /// `name=value` of a cookie that was set.
    pub fn set_cookie(&self, name: &str) -> String {
        let all = self.headers.get_all("set-cookie").iter().map(|v| v.to_str().unwrap());
        all.filter(|c| c.starts_with(&format!("{name}="))).map(|c| c.split(';').next().unwrap().into()).next().unwrap()
    }
}

pub async fn call(app: &SharedApp, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let routes = routes().merge(claims_and_pairing()).with_state(app.clone());
    let res = routes.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let (parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Answer { status: parts.status.as_u16(), headers: parts.headers, text: String::from_utf8(bytes.to_vec()).unwrap() }
}

fn claims_and_pairing() -> Router<SharedApp> {
    crate::core::claims::routes().merge(pairing::routes())
}

/// Signs in with a one-time link. Returns the cookie header and the CSRF token.
pub async fn sign_in(app: &SharedApp) -> (String, String) {
    let (url, _) = create_link(app).unwrap();
    let body = json!({"token": url.split("#t=").nth(1)}).to_string();
    let res = call(app, "POST", "/auth/link", &[("origin", BASE)], &body).await;
    assert_eq!(res.status, 204);
    let cookie = res.set_cookie(SESSION_COOKIE);
    let info = call(app, "GET", "/auth/session", &[("cookie", &cookie)], "").await.json();
    (cookie, info["csrf"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn signed_out_session_info() {
    let res = call(&app(json!({})), "GET", "/auth/session", &[], "").await;
    assert_eq!(res.header("cache-control"), "no-store");
    assert_eq!(res.header("referrer-policy"), "same-origin");
    assert_eq!(res.header("content-security-policy"), "frame-ancestors 'none'");
    let want = json!({"signed_in": false, "via": null, "csrf": null,
        "methods": {"passkeys": 0, "oidc": null, "access": false}});
    assert_eq!(res.json(), want);
}

#[tokio::test]
async fn a_link_works_once() {
    let app = app(json!({}));
    let (url, life) = create_link(&app).unwrap();
    let token = url.strip_prefix("https://crabwire.example.com/login#t=").unwrap();
    assert_eq!((token.len(), life), (43, 300));
    let body = json!({"token": token}).to_string();
    let wrong = call(&app, "POST", "/auth/link", &[("origin", "https://evil.example")], &body).await;
    assert_eq!((wrong.status, wrong.json()), (403, json!({"error": "csrf"})));

    let (a, b) =
        tokio::join!(call(&app, "POST", "/auth/link", &[], &body), call(&app, "POST", "/auth/link", &[], &body));
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [204, 401]);
    let won = if a.status == 204 { &a } else { &b };
    let cookie = won.header("set-cookie");
    assert!(cookie.ends_with("; Path=/; Max-Age=2592000; HttpOnly; Secure; SameSite=Lax"), "{cookie}");

    let error = async |body: &str| call(&app, "POST", "/auth/link", &[], body).await.json()["error"].clone();
    assert_eq!(error(&body).await, "link_used");
    app.store.with(|c| Ok(c.execute("UPDATE login_links SET expires_at=1", [])?)).unwrap();
    assert_eq!(error(&body).await, "link_expired");
    assert_eq!(error("{\"token\":\"nope\"}").await, "link_invalid");
    assert_eq!(error("not json").await, "link_invalid");
}

#[tokio::test]
async fn failures_of_others_do_not_stop_the_owner() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let device = Authenticator::ec();
    assert_eq!(device.register(&app, &cookie, &csrf, 0).await.status, 201);
    for path in ["/auth/link", "/auth/passkey/login/verify"] {
        for _ in 0..10 {
            assert_eq!(call(&app, "POST", path, &[], "{}").await.status, 401);
        }
        let full = call(&app, "POST", path, &[], "{}").await;
        assert_eq!((full.status, full.json()), (429, json!({"error": "slow_down"})));
        assert!(full.header("retry-after").parse::<u64>().unwrap() >= 1);
    }
    sign_in(&app).await;
    assert_eq!(device.login(&app, 0).await.status, 204);
}

#[tokio::test]
async fn sessions_expire_and_end() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let signed_in =
        async || call(&app, "GET", "/auth/session", &[("cookie", &cookie)], "").await.json()["signed_in"] == true;
    assert!(signed_in().await);
    assert_eq!(csrf.len(), 64);
    let set = |column: &str, age: f64| {
        let sql = format!("UPDATE login_sessions SET {column}=?1");
        app.store.with(|c| Ok(c.execute(&sql, [util::now() - age])?)).unwrap();
    };
    set("seen_at", SESSION_IDLE - 5.0);
    assert!(signed_in().await, "just inside the idle limit");
    let seen: f64 =
        app.store.with(|c| Ok(c.query_row("SELECT seen_at FROM login_sessions", [], |r| r.get(0))?)).unwrap();
    assert!(util::now() - seen < 60.0, "use moves the idle limit");
    set("seen_at", SESSION_IDLE + 5.0);
    assert!(!signed_in().await);
    set("seen_at", 0.0);
    set("created_at", SESSION_LIFE + 5.0);
    assert!(!signed_in().await);
    set("created_at", 0.0);

    let headers = [("cookie", cookie.as_str()), ("x-csrf-token", &csrf)];
    let res = call(&app, "POST", "/auth/logout", &headers, "").await;
    assert_eq!((res.status, res.set_cookie(SESSION_COOKIE).as_str()), (204, "__Host-crabwire_session="));
    assert!(!signed_in().await);
}

#[tokio::test]
async fn a_new_sign_in_replaces_the_old_session() {
    let app = app(json!({}));
    let (cookie, _) = sign_in(&app).await;
    let (url, _) = create_link(&app).unwrap();
    let body = json!({"token": url.split("#t=").nth(1)}).to_string();
    assert_eq!(call(&app, "POST", "/auth/link", &[("cookie", &cookie)], &body).await.status, 204);
    assert_eq!(call(&app, "GET", "/auth/passkeys", &[("cookie", &cookie)], "").await.status, 401);
}

#[tokio::test]
async fn writes_need_the_token_of_their_session() {
    let app = app(json!({"public_url_aliases": ["https://alias.example.com"]}));
    let (cookie, csrf) = sign_in(&app).await;
    let (_, other_csrf) = sign_in(&app).await;
    let answer = async |headers: &[(&str, &str)]| {
        let res = call(&app, "DELETE", "/auth/passkeys/none", headers, "").await;
        (res.status, res.json()["error"].as_str().unwrap().to_string())
    };
    let refused = (403, "csrf".to_string());
    let c = ("cookie", cookie.as_str());
    let good = ("x-csrf-token", csrf.as_str());
    assert_eq!(answer(&[c, good]).await, (404, "not_found".into()), "a missing Origin passes");
    assert_eq!(answer(&[c, good, ("origin", BASE)]).await.0, 404);
    assert_eq!(answer(&[c]).await, refused);
    assert_eq!(answer(&[c, ("x-csrf-token", &other_csrf)]).await, refused);
    assert_eq!(answer(&[c, ("x-crabwire-csrf", &csrf)]).await, refused);
    for origin in ["null", "https://evil.example", "https://alias.example.com", "http://crabwire.example.com"] {
        assert_eq!(answer(&[c, good, ("origin", origin)]).await, refused, "{origin}");
    }
    assert_eq!(answer(&[c, good, ("origin", BASE), ("origin", "https://evil.example")]).await, refused);
    assert_eq!(answer(&[("origin", "https://evil.example")]).await, refused, "origin comes before sign-in");
    assert_eq!(answer(&[good]).await, (401, "signed_out".into()));
}

#[tokio::test]
async fn a_write_through_an_alias_uses_its_origin() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let send = async |origin: &str| {
        let req = Request::builder().method("DELETE").uri("/auth/passkeys/none").header("origin", origin);
        let req = req.header("cookie", &cookie).header("x-csrf-token", &csrf);
        let req = req.extension(Origin("https://alias.example.com".into())).body(Body::empty()).unwrap();
        routes().with_state(app.clone()).oneshot(req).await.unwrap().status().as_u16()
    };
    assert_eq!(send("https://alias.example.com").await, 404);
    assert_eq!(send(BASE).await, 403);
}

#[tokio::test]
async fn owner_forms_carry_the_token_in_a_field() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let parse = async |body: String| {
        let req = Request::builder().method("POST").header("cookie", &cookie).body(Body::from(body)).unwrap();
        OwnerForm::from_request(req, &app).await
    };
    let form = parse(format!("a=1+2&csrf={csrf}")).await.unwrap();
    assert_eq!(form.fields["a"], "1 2");
    assert!(form.owner.label.starts_with("session:") && form.owner.label.len() == 20);
    assert_eq!(parse("a=1".into()).await.unwrap_err().status(), 403);
}

#[test]
fn next_stays_on_this_site() {
    for good in ["/", "/inbox?x=1&y=2", "/projects/a#b", "/login-help"] {
        assert_eq!(safe_next(Some(good)), good);
    }
    for bad in
        ["//evil.com", "/\\evil.com", "https://evil.com", "", "evil", "/a b", "/a\nb", "/a\u{7f}", "/login", "/login?x"]
    {
        assert_eq!(safe_next(Some(bad)), "/", "{bad:?}");
    }
    assert_eq!(safe_next(None), "/");
    assert_eq!(safe_next(Some("/é")), "/%C3%A9");
    let res = login_redirect("/inbox?a=1&b=2");
    assert_eq!(res.status(), 303);
    assert_eq!(res.headers()["location"], "/login?next=%2Finbox%3Fa%3D1%26b%3D2");
    assert_eq!(res.headers()["referrer-policy"], "no-referrer");
}

#[tokio::test]
async fn login_page_and_assets() {
    let app = app(json!({"branding": {"display_name": "<b>"}}));
    let res = call(&app, "GET", "/login?error=oidc_failed", &[], "").await;
    assert_eq!(res.status, 200);
    assert!(res.text.contains("login-link") && res.text.contains("&lt;b&gt;") && !res.text.contains("<b>"));
    assert!(!res.header("content-security-policy").contains("unsafe-inline"));
    for (name, status) in [("page.css", 200), ("login.js", 200), ("../login.rs", 404), ("x", 404)] {
        let path = format!("/claim-assets/{}", name.replace('/', "%2F"));
        assert_eq!(call(&app, "GET", &path, &[], "").await.status, status, "{name}");
    }
}

#[tokio::test]
async fn first_setup() {
    let code = "ab".repeat(32);
    let app = app_with_env(json!({}), "CRABWIRE_SETUP_CODE", &code);
    let info = call(&app, "GET", "/auth/session", &[], "").await.json();
    assert_eq!(info["methods"]["setup"], true);
    let send = async |code: &str, headers: &[(&str, &str)]| {
        call(&app, "POST", "/auth/setup", headers, &json!({"code": code}).to_string()).await
    };
    let origin = [("origin", BASE)];
    assert_eq!(send(&code, &[]).await.status, 403, "Origin is required");
    assert_eq!(send(&"cd".repeat(32), &origin).await.json(), json!({"error": "setup_failed"}));
    assert_eq!(send(&code.to_uppercase(), &origin).await.status, 401);
    let base64 = util::b64(hex::decode(&code).unwrap());
    assert_eq!(send(&base64, &origin).await.status, 204, "both spellings of the same bytes work");
    let again = send(&code, &origin).await;
    assert_eq!((again.status, again.json()), (404, json!({"error": "setup_closed"})));
    assert!(call(&app, "GET", "/auth/session", &[], "").await.json()["methods"].get("setup").is_none());
}

#[tokio::test]
async fn any_sign_in_closes_setup() {
    let code = "ab".repeat(32);
    let app = app_with_env(json!({}), "CRABWIRE_SETUP_CODE", &code);
    sign_in(&app).await;
    let res = call(&app, "POST", "/auth/setup", &[("origin", BASE)], &json!({"code": code}).to_string()).await;
    assert_eq!(res.status, 404);
}

// ---- Passkeys ----

enum Key {
    Ec(EcdsaKeyPair),
    Rsa(RsaKeyPair),
}

/// A software authenticator.
struct Authenticator {
    key: Key,
    id: Vec<u8>,
    rp_id: &'static str,
    origin: &'static str,
    flags: u8,
}

impl Authenticator {
    fn new(key: Key) -> Self {
        Self { key, id: vec![7; 16], rp_id: "crabwire.example.com", origin: BASE, flags: 0x05 }
    }
    fn ec() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        Self::new(Key::Ec(pair))
    }
    fn rsa() -> Self {
        let der: String = RSA_PEM.lines().filter(|l| !l.starts_with('-')).collect();
        Self::new(Key::Rsa(RsaKeyPair::from_pkcs8(&util::b64_decode(&der).unwrap()).unwrap()))
    }

    fn cose(&self) -> Vec<u8> {
        let bytes = |b: &[u8]| ciborium::Value::Bytes(b.to_vec());
        let key = match &self.key {
            Key::Ec(pair) => {
                let point = pair.public_key().as_ref();
                cbor!({1 => 2, 3 => -7, -1 => 1, -2 => bytes(&point[1..33]), -3 => bytes(&point[33..])})
            }
            Key::Rsa(pair) => {
                let RsaPublicKeyComponents::<Vec<u8>> { n, e } = pair.public().into();
                cbor!({1 => 3, 3 => -257, -1 => bytes(&n), -2 => bytes(&e)})
            }
        };
        to_cbor(&key.unwrap())
    }

    fn data(&self, count: u32, extra: &[u8]) -> Vec<u8> {
        let flags = if extra.is_empty() { self.flags } else { self.flags | 0x40 };
        [Sha256::digest(self.rp_id).as_slice(), &[flags], &count.to_be_bytes(), extra].concat()
    }

    fn client_data(&self, kind: &str, options: &Value) -> Vec<u8> {
        let challenge = &options["publicKey"]["challenge"];
        json!({"type": kind, "challenge": challenge, "origin": self.origin, "crossOrigin": false})
            .to_string()
            .into_bytes()
    }

    fn create(&self, options: &Value, count: u32) -> Value {
        let length = (self.id.len() as u16).to_be_bytes();
        let data = self.data(count, &[&[0; 16], length.as_slice(), &self.id, &self.cose()].concat());
        let object = cbor!({"fmt" => "none", "attStmt" => {}, "authData" => ciborium::Value::Bytes(data)}).unwrap();
        self.credential(json!({
            "clientDataJSON": util::b64url(self.client_data("webauthn.create", options)),
            "attestationObject": util::b64url(to_cbor(&object)),
        }))
    }

    fn get(&self, options: &Value, count: u32) -> Value {
        let (client, data) = (self.client_data("webauthn.get", options), self.data(count, &[]));
        let signed = [data.as_slice(), &Sha256::digest(&client)].concat();
        let rng = SystemRandom::new();
        let signature = match &self.key {
            Key::Ec(pair) => pair.sign(&rng, &signed).unwrap().as_ref().to_vec(),
            Key::Rsa(pair) => {
                let mut out = vec![0; pair.public().modulus_len()];
                pair.sign(&RSA_PKCS1_SHA256, &rng, &signed, &mut out).unwrap();
                out
            }
        };
        self.credential(json!({
            "clientDataJSON": util::b64url(client),
            "authenticatorData": util::b64url(data),
            "signature": util::b64url(signature),
        }))
    }

    fn credential(&self, response: Value) -> Value {
        let id = util::b64url(&self.id);
        json!({"credential": {"id": id, "rawId": id, "type": "public-key", "response": response}, "name": " Laptop "})
    }

    async fn register(&self, app: &SharedApp, cookie: &str, csrf: &str, count: u32) -> Answer {
        let headers = [("cookie", cookie), ("x-csrf-token", csrf)];
        let options = call(app, "POST", "/auth/passkey/register/options", &headers, "").await;
        assert_eq!(options.status, 200);
        let cookies = format!("{cookie}; {}", options.set_cookie("__Host-crabwire_wa"));
        let headers = [("cookie", cookies.as_str()), ("x-csrf-token", csrf)];
        let body = self.create(&options.json(), count).to_string();
        call(app, "POST", "/auth/passkey/register/verify", &headers, &body).await
    }

    async fn login(&self, app: &SharedApp, count: u32) -> Answer {
        let options = call(app, "POST", "/auth/passkey/login/options", &[], "").await;
        assert_eq!(options.status, 200);
        let cookie = options.set_cookie("__Host-crabwire_wa");
        let body = self.get(&options.json(), count).to_string();
        call(app, "POST", "/auth/passkey/login/verify", &[("cookie", &cookie)], &body).await
    }
}

fn to_cbor(value: &ciborium::Value) -> Vec<u8> {
    let mut out = vec![];
    ciborium::into_writer(value, &mut out).unwrap();
    out
}

#[tokio::test]
async fn passkeys_register_and_sign_in() {
    for device in [Authenticator::ec(), Authenticator::rsa()] {
        let app = app(json!({}));
        let (cookie, csrf) = sign_in(&app).await;
        let made = device.register(&app, &cookie, &csrf, 0).await;
        assert_eq!(made.status, 201);
        let id = made.json()["id"].as_str().unwrap().to_string();
        assert_eq!(device.register(&app, &cookie, &csrf, 0).await.status, 401, "the same credential twice");

        let info = call(&app, "GET", "/auth/session", &[], "").await.json();
        assert_eq!(info["methods"]["passkeys"], 1);
        let session = device.login(&app, 0).await;
        assert_eq!(session.status, 204);
        let passkey_cookie = session.set_cookie(SESSION_COOKIE);
        let headers = [("cookie", passkey_cookie.as_str())];
        assert_eq!(call(&app, "GET", "/auth/session", &headers, "").await.json()["via"], "passkey");
        let owner = |cookie: &str| {
            let headers = HeaderMap::from_iter([(header::COOKIE, HeaderValue::from_str(cookie).unwrap())]);
            super::session(&app, &headers).unwrap().unwrap().owner
        };
        assert!(owner(&passkey_cookie).used_passkey(&app).unwrap() && !owner(&cookie).used_passkey(&app).unwrap());
        let list = call(&app, "GET", "/auth/passkeys", &headers, "").await.json();
        assert_eq!((&list[0]["id"], &list[0]["name"]), (&json!(id), &json!("Laptop")));
        assert!(list[0]["last_used_at"].is_string());

        let write = [("cookie", cookie.as_str()), ("x-csrf-token", csrf.as_str())];
        let path = format!("/auth/passkeys/{id}");
        let last = call(&app, "DELETE", &path, &write, "").await;
        assert_eq!((last.status, last.json()), (409, json!({"error": "last_method"})));
        let mut second = Authenticator::ec();
        second.id = vec![9; 16];
        assert_eq!(second.register(&app, &cookie, &csrf, 0).await.status, 201);
        assert_eq!(call(&app, "DELETE", &path, &write, "").await.status, 204);
        assert_eq!(call(&app, "DELETE", &path, &write, "").await.status, 404);
        assert_eq!(call(&app, "GET", "/auth/passkeys", &headers, "").await.status, 401, "its sessions end");
        assert_eq!(device.login(&app, 0).await.status, 401);
    }
}

#[tokio::test]
async fn the_last_passkey_can_go_when_oidc_works() {
    let app = app_with_env(oidc_config("https://id.example.com"), "OIDC_SECRET", "s");
    let (cookie, csrf) = sign_in(&app).await;
    let id = Authenticator::ec().register(&app, &cookie, &csrf, 0).await.json()["id"].as_str().unwrap().to_string();
    let write = [("cookie", cookie.as_str()), ("x-csrf-token", csrf.as_str())];
    assert_eq!(call(&app, "DELETE", &format!("/auth/passkeys/{id}"), &write, "").await.status, 204);
}

#[tokio::test]
async fn passkey_counters_must_move() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let device = Authenticator::ec();
    assert_eq!(device.register(&app, &cookie, &csrf, 5).await.status, 201);
    for (count, status) in [(5, 401), (4, 401), (0, 401), (6, 204), (6, 401), (7, 204)] {
        assert_eq!(device.login(&app, count).await.status, status, "{count}");
    }
}

#[tokio::test]
async fn bad_assertions_are_refused() {
    let app = app(json!({}));
    let (cookie, csrf) = sign_in(&app).await;
    let mut device = Authenticator::ec();
    assert_eq!(device.register(&app, &cookie, &csrf, 0).await.status, 201);
    let good = (device.origin, device.rp_id, device.flags);
    for (origin, rp_id, flags) in [
        ("https://evil.example", good.1, good.2),
        (good.0, "evil.example", good.2),
        (good.0, good.1, 0x01),
        (good.0, good.1, 0x04),
    ] {
        (device.origin, device.rp_id, device.flags) = (origin, rp_id, flags);
        assert_eq!(device.login(&app, 0).await.json(), json!({"error": "passkey_failed"}));
    }
    (device.origin, device.rp_id, device.flags) = good;
    let mut impostor = Authenticator::ec();
    impostor.id = device.id.clone();
    assert_eq!(impostor.login(&app, 0).await.status, 401, "another key with the same credential id");

    let options = call(&app, "POST", "/auth/passkey/login/options", &[], "").await;
    let headers_cookie = options.set_cookie("__Host-crabwire_wa");
    let headers = [("cookie", headers_cookie.as_str())];
    let body = device.get(&options.json(), 0).to_string();
    assert_eq!(call(&app, "POST", "/auth/passkey/login/verify", &headers, "{}").await.status, 401);
    let late = call(&app, "POST", "/auth/passkey/login/verify", &headers, &body).await;
    assert_eq!(late.status, 401, "any attempt uses the challenge up");

    let options = call(&app, "POST", "/auth/passkey/login/options", &[], "").await;
    let login_challenge = options.set_cookie("__Host-crabwire_wa");
    let cookies = format!("{cookie}; {login_challenge}");
    let headers = [("cookie", cookies.as_str()), ("x-csrf-token", csrf.as_str())];
    let mut other = Authenticator::ec();
    other.id = vec![1; 16];
    let body = other.create(&options.json(), 0).to_string();
    let res = call(&app, "POST", "/auth/passkey/register/verify", &headers, &body).await;
    assert_eq!(res.status, 401, "a sign-in challenge cannot register a passkey");
}

// ---- Identity providers ----

fn jwks() -> Value {
    let Authenticator { key: Key::Rsa(pair), .. } = Authenticator::rsa() else { unreachable!() };
    let RsaPublicKeyComponents::<Vec<u8>> { n, e } = pair.public().into();
    let (n, e) = (util::b64url(n), util::b64url(e));
    json!({"keys": [{"kty": "RSA", "kid": "k1", "alg": "RS256", "use": "sig", "n": n, "e": e}]})
}

fn sign(claims: &Value) -> String {
    let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
    header.kid = Some("k1".into());
    encode(&header, claims, &EncodingKey::from_rsa_pem(RSA_PEM.as_bytes()).unwrap()).unwrap()
}

pub async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    base
}

#[tokio::test]
async fn cloudflare_access() {
    let certs = serve(Router::new().route("/cdn-cgi/access/certs", get(|| async { Json(jwks()) }))).await;
    let app = app(json!({"auth": {
        "owner_emails": ["me@example.com"],
        "cloudflare_access": {"team_domain": "team.cloudflareaccess.com", "aud": "aud1", "api_url": certs},
    }}));
    let claims = |change: Value| {
        let mut all = json!({"iss": "https://team.cloudflareaccess.com", "aud": ["aud1"], "email": "Me@Example.com",
            "exp": util::now() as u64 + 60});
        for (k, v) in change.as_object().unwrap() {
            all[k] = v.clone();
        }
        all.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        sign(&all)
    };
    let good = claims(json!({}));
    let header = [("cf-access-jwt-assertion", good.as_str())];
    let info = call(&app, "GET", "/auth/session", &header, "").await.json();
    assert_eq!((&info["via"], &info["methods"]["access"]), (&json!("access"), &json!(true)));
    let cookie = format!("CF_Authorization={good}");
    assert_eq!(call(&app, "GET", "/auth/passkeys", &[("cookie", &cookie)], "").await.status, 200);
    let res = call(&app, "GET", "/login?next=/inbox", &header, "").await;
    assert_eq!((res.status, res.header("location")), (303, "/inbox"));
    let write = async |csrf: &str| {
        let headers = [header[0], ("x-csrf-token", csrf)];
        call(&app, "POST", "/auth/logout", &headers, "").await.status
    };
    assert_eq!(write(info["csrf"].as_str().unwrap()).await, 204);
    assert_eq!(write("00").await, 403);

    let past = util::now() as u64 - 3600;
    let (session, _) = sign_in(&app).await;
    for change in [
        json!({"exp": null}),
        json!({"exp": past}),
        json!({"aud": ["other"]}),
        json!({"iss": "https://other.cloudflareaccess.com"}),
        json!({"email": "you@example.com"}),
        json!({"email": null}),
    ] {
        let bad = claims(change.clone());
        let header = ("cf-access-jwt-assertion", bad.as_str());
        assert_eq!(call(&app, "GET", "/auth/passkeys", &[header], "").await.status, 401, "{change}");
        let info = call(&app, "GET", "/auth/session", &[header, ("cookie", &session)], "").await.json();
        assert_eq!(info["via"], "link", "the session still counts");
    }
}

fn oidc_config(issuer: &str) -> Value {
    json!({"auth": {
        "owner_emails": ["me@example.com"],
        "oidc": {"issuer": issuer, "client_id": "client 1", "client_secret_env": "OIDC_SECRET", "name": "Example",
            "owner_subjects": "sub-1"},
    }})
}

/// A provider whose ID token holds `claims`.
async fn oidc_provider(claims: Arc<Mutex<Value>>) -> String {
    let discovery = async |headers: HeaderMap| {
        let base = format!("http://{}", headers["host"].to_str().unwrap());
        Json(json!({"issuer": base, "authorization_endpoint": format!("{base}/authorize?x=1"),
            "token_endpoint": format!("{base}/token"), "jwks_uri": format!("{base}/jwks")}))
    };
    let token = async move |headers: HeaderMap, body: String| {
        let fields = form_fields(body.as_bytes());
        // Both parts are form-encoded first.
        assert_eq!(headers["authorization"], format!("Basic {}", util::b64("client+1:s%3Aecret")));
        assert_eq!(fields["redirect_uri"], "https://crabwire.example.com/auth/oidc/callback");
        assert_eq!(fields["code_verifier"].len(), 43);
        Json(json!({"id_token": sign(&claims.lock().unwrap())}))
    };
    let router = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(|| async { Json(jwks()) }))
        .route("/token", post(token));
    serve(router).await
}

#[tokio::test]
async fn oidc_sign_in() {
    let claims = Arc::new(Mutex::new(Value::Null));
    let issuer = oidc_provider(claims.clone()).await;
    let app = app_with_env(oidc_config(&issuer), "OIDC_SECRET", "s:ecret");
    let info = call(&app, "GET", "/auth/session", &[], "").await.json();
    assert_eq!(info["methods"]["oidc"], json!({"name": "Example"}));

    let run = async |change: Value, query: &str| {
        let started = call(&app, "GET", "/auth/oidc/start?next=/inbox", &[], "").await;
        assert_eq!(started.status, 303);
        let cookie = started.set_cookie("__Host-crabwire_oidc");
        let url = Url::parse(started.header("location")).unwrap();
        let sent: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!((sent["x"].as_str(), sent["code_challenge_method"].as_str()), ("1", "S256"));
        let mut all = json!({"iss": issuer, "aud": "client 1", "sub": "sub-1", "nonce": sent["nonce"],
            "exp": util::now() as u64 + 60});
        for (k, v) in change.as_object().unwrap() {
            all[k] = v.clone();
        }
        *claims.lock().unwrap() = all;
        let path = format!("/auth/oidc/callback?{}", query.replace("STATE", &sent["state"]));
        let res = call(&app, "GET", &path, &[("cookie", &cookie)], "").await;
        assert_eq!(res.status, 303);
        (res.header("location").to_string(), res.headers.get_all("set-cookie").iter().count())
    };
    let ok = ("/inbox".to_string(), 2);
    let failed = ("/login?error=oidc_failed".to_string(), 1);
    let query = "code=c&state=STATE";
    assert_eq!(run(json!({}), query).await, ok);
    assert_eq!(run(json!({}), &format!("{query}&iss={issuer}")).await, ok);
    assert_eq!(run(json!({"sub": "x", "email": "ME@example.com", "email_verified": true}), query).await, ok);
    assert_eq!(run(json!({"aud": ["client 1", "b"], "azp": "client 1"}), query).await, ok);
    for change in [
        json!({"sub": "x"}),
        json!({"sub": "x", "email": "me@example.com"}),
        json!({"nonce": "other"}),
        json!({"aud": "other"}),
        json!({"aud": ["client 1", "b"]}),
        json!({"azp": "other"}),
        json!({"iss": "https://other"}),
        json!({"exp": 1}),
    ] {
        assert_eq!(run(change.clone(), query).await, failed, "{change}");
    }
    for query in ["code=c&state=x", "code=c", "error=denied&state=STATE", "code=c&state=STATE&iss=https://other"] {
        assert_eq!(run(json!({}), query).await, failed, "{query}");
    }
    let res = call(&app, "GET", "/auth/oidc/callback?code=c&state=x", &[], "").await;
    assert_eq!(res.header("location"), failed.0, "no flow cookie");
}

#[tokio::test]
async fn a_long_way_back_does_not_break_the_flow_cookie() {
    let issuer = oidc_provider(Arc::default()).await;
    let app = app_with_env(oidc_config(&issuer), "OIDC_SECRET", "s:ecret");
    let next = async |length: usize| {
        let started = call(&app, "GET", &format!("/auth/oidc/start?next=/{}", "a".repeat(length)), &[], "").await;
        assert!(started.header("location").starts_with(&issuer));
        let cookie = started.set_cookie("__Host-crabwire_oidc");
        assert!(cookie.len() <= 4096, "{}", cookie.len());
        let sealed = util::b64url_decode(cookie.split_once('=').unwrap().1).unwrap();
        let flow: Value = serde_json::from_slice(&app.sealer.open("login:oidc-flow", &sealed).unwrap()).unwrap();
        flow["next"].as_str().unwrap().len()
    };
    assert_eq!((next(1000).await, next(5000).await), (1001, 1));
}

#[tokio::test]
async fn oidc_needs_https_endpoints() {
    let doc = json!({"token_endpoint": "http://127.0.0.1/token"});
    assert!(oidc::endpoint(&doc, "token_endpoint", "https://id.example.com").is_none());
    assert!(oidc::endpoint(&doc, "token_endpoint", "http://localhost:1").is_some());
    let doc = json!({"token_endpoint": "https://id.example.com/token"});
    assert!(oidc::endpoint(&doc, "token_endpoint", "https://id.example.com").is_some());
}
