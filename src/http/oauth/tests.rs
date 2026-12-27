use super::{authorize::testing, clients::implicit, *};
use crate::{
    app::App,
    config::test_config,
    core::{access, agents},
    types::AuthKind,
};
use axum::{body::Body, http::Request};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const BASE: &str = "https://crabwire.example.com";
const VERIFIER: &str = "verifier-verifier-verifier-verifier-verifier";

struct Site {
    app: SharedApp,
    router: Router,
}

struct Answer {
    status: u16,
    headers: axum::http::HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_default()
    }
    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or_default().into()
    }
    fn location(&self) -> url::Url {
        url::Url::parse(self.headers["location"].to_str().unwrap()).unwrap()
    }
    fn param(&self, name: &str) -> Option<String> {
        self.location().query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
    }
}

impl Site {
    fn new(config: Value) -> Self {
        let app = App::for_tests(test_config(config));
        Self { router: crate::http::router(app.clone()), app }
    }
    async fn send(&self, req: Request<Body>) -> Answer {
        let (parts, body) = self.router.clone().oneshot(req).await.unwrap().into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        Answer { status: parts.status.as_u16(), headers: parts.headers, text: String::from_utf8_lossy(&body).into() }
    }
    async fn get(&self, path: &str) -> Answer {
        self.send(Request::get(path).body(Body::empty()).unwrap()).await
    }
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Answer {
        let body = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
        let req = Request::post(path).header("content-type", "application/x-www-form-urlencoded");
        self.send(req.body(Body::from(body)).unwrap()).await
    }
    /// Registers and approves client `demo`; returns the code.
    fn code(&self, base: &str) -> String {
        let client = implicit("demo", "https://a.example/cb").unwrap();
        let query = format!("{}&state=s", request("demo"));
        let res = testing::grant(&self.app, base, &client, &query, "demo");
        let location = url::Url::parse(res.headers()["location"].to_str().unwrap()).unwrap();
        location.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned()
    }
    async fn exchange(&self, code: &str, extra: &[(&str, &str)]) -> Answer {
        let mut form = vec![("grant_type", "authorization_code"), ("client_id", "demo"), ("code", code)];
        if !extra.iter().any(|(k, _)| *k == "code_verifier") {
            form.push(("code_verifier", VERIFIER));
        }
        form.extend(extra);
        self.post("/token", &form).await
    }
    async fn refresh(&self, token: &str, extra: &[(&str, &str)]) -> Answer {
        let mut form = vec![("grant_type", "refresh_token"), ("client_id", "demo"), ("refresh_token", token)];
        form.extend(extra);
        self.post("/token", &form).await
    }
    async fn tokens(&self) -> (String, String) {
        pair(&self.exchange(&self.code(BASE), &[]).await)
    }
    fn sql(&self, sql: &str) {
        self.app.store.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    }
}

fn pair(answer: &Answer) -> (String, String) {
    assert_eq!(answer.status, 200, "{}", answer.text);
    let body = answer.json();
    (body["access_token"].as_str().unwrap().into(), body["refresh_token"].as_str().unwrap().into())
}

fn request(client: &str) -> String {
    let challenge = util::b64url(Sha256::digest(VERIFIER));
    format!(
        "response_type=code&client_id={client}&redirect_uri=https%3A%2F%2Fa.example%2Fcb&code_challenge={challenge}\
         &code_challenge_method=S256"
    )
}

#[tokio::test]
async fn metadata_follows_the_host() {
    let site = Site::new(json!({"public_url_aliases": ["https://alias.example.com"]}));
    let at = async |host: &str, path: &str| {
        site.send(Request::get(path).header("host", host).body(Body::empty()).unwrap()).await.json()
    };
    let doc = at("crabwire.example.com:443", "/.well-known/oauth-authorization-server").await;
    assert_eq!(doc["issuer"], BASE);
    assert_eq!(doc["token_endpoint_auth_methods_supported"], json!(AUTH_METHODS));
    assert_eq!(doc, at("other.example", "/.well-known/openid-configuration").await);
    let doc = at("alias.example.com", "/.well-known/oauth-protected-resource/mcp").await;
    assert_eq!(doc["resource"], "https://alias.example.com/mcp");
    assert_eq!(doc["authorization_servers"], json!(["https://alias.example.com"]));
}

#[tokio::test]
async fn without_a_public_url_oauth_is_off() {
    let site = Site::new(json!({"public_url": ""}));
    for path in ["/.well-known/oauth-authorization-server", "/authorize", "/.well-known/oauth-protected-resource"] {
        let answer = site.get(path).await;
        assert_eq!((answer.status, answer.error()), (404, "oauth disabled: public_url is not configured".into()));
    }
    assert_eq!(site.post("/token", &[]).await.status, 404);
    let mcp = site.get("/mcp").await;
    assert_eq!((mcp.status, mcp.headers["www-authenticate"].to_str().unwrap()), (401, "Bearer"));
}

#[tokio::test]
async fn authorize_shows_a_page_until_the_client_is_known() {
    let site = Site::new(json!({}));
    let registered = json!({"redirect_uris": ["https://a.example/cb"]}).to_string();
    let answer = site.send(Request::post("/register").body(Body::from(registered)).unwrap()).await;
    assert_eq!((answer.status, &answer.headers["cache-control"]), (201, &"no-store".parse().unwrap()));
    let id = answer.json()["client_id"].as_str().unwrap().to_string();

    let good = request(&id);
    for bad in [
        good.replace("a.example", "evil.example"),
        good.replace("https%3A%2F%2Fa.example%2Fcb", "javascript%3Aalert(1)"),
        good.replace(&id, "bad%20id"),
        format!("{good}&redirect_uri=https%3A%2F%2Fevil.example%2F"),
        request("new-client").replace("&redirect_uri=https%3A%2F%2Fa.example%2Fcb", ""),
        request("https%3A%2F%2F10.0.0.1%2Fclient.json"),
    ] {
        let answer = site.get(&format!("/authorize?{bad}")).await;
        assert_eq!(answer.status, 400, "{bad}");
        assert!(answer.text.starts_with("<!doctype html>") && !answer.headers.contains_key("location"));
    }
    let answer = site.get(&format!("/authorize?{}", good.replace("a.example", "evil.example"))).await;
    assert!(answer.text.contains("https://evil.example/cb"));

    let answer = site.get(&format!("/authorize?{good}&state=x%26y")).await;
    assert_eq!(answer.status, 303);
    let next = answer.headers["location"].to_str().unwrap().strip_prefix("/login?next=").unwrap().to_string();
    let next = percent_encoding::percent_decode_str(&next).decode_utf8().unwrap().into_owned();
    assert_eq!(next, format!("/authorize?{good}&state=x%26y"));
    assert_eq!(answer.headers["referrer-policy"], "no-referrer");
}

#[tokio::test]
async fn protocol_errors_go_back_to_the_client() {
    let site = Site::new(json!({}));
    let good = request("demo");
    for (query, error) in [
        (good.replace("response_type=code", "response_type=token"), "unsupported_response_type"),
        (good.replace("S256", "plain"), "invalid_request"),
        (good.replace("code_challenge=", "code_challenge=%20"), "invalid_request"),
        (format!("{good}&resource=https%3A%2F%2Fother.example"), "invalid_target"),
    ] {
        let answer = site.get(&format!("/authorize?{query}&state=")).await;
        assert_eq!((answer.status, answer.param("error").as_deref()), (302, Some(error)), "{query}");
        assert_eq!((answer.param("iss").as_deref(), answer.param("state").as_deref()), (Some(BASE), Some("")));
        assert_eq!(answer.location().host_str(), Some("a.example"));
    }
    assert_eq!(site.get(&format!("/authorize?{}", good.replace("S256", ""))).await.param("state"), None);
    let slash = format!("{good}&resource=https%3A%2F%2Fcrabwire.example.com%2F");
    assert_eq!(site.get(&format!("/authorize?{slash}")).await.status, 303);
}

#[tokio::test]
async fn code_exchange() {
    let site = Site::new(json!({}));
    let code = site.code(BASE);
    let answer = site.exchange(&code, &[("redirect_uri", "https://a.example/cb"), ("resource", BASE)]).await;
    let body = answer.json();
    assert_eq!(
        (&body["token_type"], &body["expires_in"], &body["scope"]),
        (&json!("Bearer"), &json!(3600), &json!(SCOPE))
    );
    assert_eq!(
        (&answer.headers["cache-control"], &answer.headers["pragma"]),
        (&"no-store".parse().unwrap(), &"no-cache".parse().unwrap())
    );
    let (access, refresh) = pair(&answer);
    assert_eq!((access.len(), refresh.len()), (43, 64));
    let who = access::authenticate(&site.app, &access).unwrap().unwrap();
    assert_eq!(
        (who.auth, who.agent.as_str(), who.client_id.as_str(), who.owner),
        (AuthKind::Oauth, "demo", "demo", true)
    );
    assert!(lookup(&site.app, &refresh).unwrap().is_none());
    assert_eq!(site.exchange(&code, &[]).await.error(), "invalid_grant");

    let refused: [(&[(&str, &str)], &str); 4] = [
        (&[("redirect_uri", "https://a.example/other")], "invalid_grant"),
        (&[("code_verifier", "wrong-wrong-wrong-wrong-wrong-wrong-wrong-wrong")], "invalid_grant"),
        (&[("code_verifier", "short")], "invalid_grant"),
        (&[("resource", "https://other.example/mcp")], "invalid_target"),
    ];
    for (extra, error) in refused {
        let code = site.code(BASE);
        let answer = site.exchange(&code, extra).await;
        assert_eq!((answer.status, answer.error().as_str()), (400, error));
        assert_eq!(site.exchange(&code, &[]).await.error(), "invalid_grant", "the attempt burns the code");
    }
    let code = site.code(BASE);
    site.sql("UPDATE oauth_codes SET expires_at=expires_at-301");
    assert_eq!(site.exchange(&code, &[]).await.error(), "invalid_grant");
    let answer = site.post("/token", &[("grant_type", "password"), ("client_id", "demo")]).await;
    assert_eq!(answer.error(), "unsupported_grant_type");
}

#[tokio::test]
async fn json_bodies_work() {
    let site = Site::new(json!({}));
    let body = json!({
        "grant_type": "authorization_code", "client_id": "demo", "code": site.code(BASE), "code_verifier": VERIFIER
    });
    let req = Request::post("/token").header("content-type", "application/json; charset=utf-8");
    pair(&site.send(req.body(Body::from(body.to_string())).unwrap()).await);
}

#[tokio::test]
async fn refresh_rotates_and_detects_replay() {
    let site = Site::new(json!({}));
    let (_, first) = site.tokens().await;
    let (access, second) = pair(&site.refresh(&first, &[]).await);
    site.sql("UPDATE oauth_tokens SET retired_at=retired_at-59 WHERE retired_at IS NOT NULL");
    assert_eq!(site.refresh(&first, &[]).await.error(), "invalid_grant");
    assert!(lookup(&site.app, &access).unwrap().is_some(), "a quick repeat is only refused");
    site.sql("UPDATE oauth_tokens SET retired_at=retired_at-2 WHERE retired_at IS NOT NULL");
    assert_eq!(site.refresh(&first, &[]).await.error(), "invalid_grant");
    assert!(lookup(&site.app, &access).unwrap().is_none(), "a late one ends the family");
    assert_eq!(site.refresh(&second, &[]).await.error(), "invalid_grant");
}

#[tokio::test]
async fn expiry_and_foreign_clients() {
    let site = Site::new(json!({"auth": {"access_token_ttl": 60}}));
    let (access, refresh) = site.tokens().await;
    let form = [("grant_type", "refresh_token"), ("client_id", "other"), ("refresh_token", refresh.as_str())];
    clients::add(&site.app, &implicit("other", "https://b.example/").unwrap()).unwrap();
    assert_eq!(site.post("/token", &form).await.error(), "invalid_grant");
    site.sql("UPDATE oauth_tokens SET expires_at=expires_at-61 WHERE kind='access'");
    assert!(lookup(&site.app, &access).unwrap().is_none());
    pair(&site.refresh(&refresh, &[]).await);
}

#[tokio::test]
async fn tokens_survive_a_recorded_address_change_only() {
    let site = Site::new(json!({"public_url_aliases": ["https://alias.example.com"]}));
    let (access, refresh) = site.tokens().await;
    status::record_address(&site.app).unwrap();
    *site.app.cfg.public_url_override.write().unwrap() = Some("https://new.example.com".into());
    assert!(lookup(&site.app, &access).unwrap().is_none());
    status::record_address(&site.app).unwrap();
    assert!(lookup(&site.app, &access).unwrap().is_some());
    let clients = || status::full(&site.app, true).unwrap()["address_change"]["oauth_clients"].clone();
    assert_eq!(clients(), json!(["demo"]));
    let answer = site.refresh(&refresh, &[("resource", "https://crabwire.example.com/mcp")]).await;
    let (access, refresh) = pair(&answer);
    assert_eq!(clients(), json!([]));
    assert_eq!(site.refresh(&refresh, &[("resource", BASE)]).await.error(), "invalid_target");
    site.sql("UPDATE oauth_tokens SET resource='https://never.example/mcp'");
    assert!(lookup(&site.app, &access).unwrap().is_none());
    assert_eq!(site.refresh(&refresh, &[]).await.error(), "invalid_grant");
}

#[tokio::test]
async fn client_authentication() {
    let site = Site::new(json!({}));
    let register = async |method: &str| {
        let body = json!({"redirect_uris": ["https://a.example/cb"], "token_endpoint_auth_method": method}).to_string();
        let body = site.send(Request::post("/register").body(Body::from(body)).unwrap()).await.json();
        (body["client_id"].as_str().unwrap().to_string(), body["client_secret"].as_str().unwrap_or("").to_string())
    };
    // An unknown token still gives 200 to a client that proved itself.
    let revoke = async |basic: Option<(&str, &str)>, form: &str| {
        let mut req = Request::post("/revoke");
        if let Some((id, secret)) = basic {
            req = req.header("authorization", format!("Basic {}", util::b64(format!("{id}:{secret}"))));
        }
        site.send(req.body(Body::from(format!("token=x&{form}"))).unwrap()).await
    };
    let (id, secret) = register("client_secret_basic").await;
    let answer = revoke(Some((&id, &secret)), "").await;
    assert_eq!((answer.status, answer.text.as_str()), (200, ""));
    let answer = revoke(Some((&id, "wrong")), "").await;
    assert_eq!((answer.status, answer.error()), (401, "invalid_client".into()));
    assert_eq!(answer.headers["www-authenticate"], "Basic");
    assert_eq!(revoke(None, &format!("client_id={id}&client_secret={secret}")).await.status, 401);
    assert_eq!(revoke(Some((&id, &secret)), "client_id=other").await.status, 401);

    let (id, secret) = register("client_secret_post").await;
    assert_eq!(revoke(None, &format!("client_id={id}&client_secret={secret}")).await.status, 200);
    assert_eq!(revoke(None, &format!("client_id={id}")).await.status, 401);
    assert_eq!(revoke(Some((&id, &secret)), "").await.status, 401);

    let (id, _) = register("none").await;
    assert_eq!(revoke(Some((&id, "ignored")), "").await.status, 200);
    assert_eq!(revoke(None, "client_id=unknown").await.status, 401);
}

#[tokio::test]
async fn revocation() {
    let site = Site::new(json!({}));
    let (access, refresh) = site.tokens().await;
    assert_eq!(clients(&site.app).unwrap()[0]["agent"], "demo");
    assert!(has_agent(&site.app, "demo").unwrap() && is_live(&site.app, "demo", "demo").unwrap());
    assert_eq!(site.post("/revoke", &[("client_id", "demo"), ("token", &access)]).await.status, 200);
    assert!(lookup(&site.app, &access).unwrap().is_none());
    assert_eq!(site.refresh(&refresh, &[]).await.error(), "invalid_grant");
    assert!(clients(&site.app).unwrap().is_empty());

    site.tokens().await;
    let (access, refresh) = site.tokens().await;
    let remove = || site.app.store.tx(|tx| remove_agent(tx, "demo")).unwrap();
    assert!(remove());
    assert!(!remove());
    assert!(lookup(&site.app, &access).unwrap().is_none());
    assert_eq!(site.refresh(&refresh, &[]).await.error(), "invalid_grant");
}

#[tokio::test]
async fn revocation_reads_no_client_document() {
    let site = Site::new(json!({}));
    let id = "https://client.example/app.json";
    let stranger = site.post("/revoke", &[("client_id", id), ("token", "x")]).await;
    assert_eq!((stranger.status, stranger.error()), (401, "invalid_client".into()));
    assert!(!stranger.text.contains("document"), "{}", stranger.text);

    let client = clients::Client { kind: "document", ..implicit("demo", "https://a.example/cb").unwrap() };
    let client = clients::Client { id: id.into(), ..client };
    let res = testing::grant(&site.app, BASE, &client, &request("demo"), "demo");
    let location = url::Url::parse(res.headers()["location"].to_str().unwrap()).unwrap();
    let code = location.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();
    let documents = || site.app.oauth.documents.lock().unwrap();
    documents().insert(id.into(), (util::now(), client));
    let form = [("grant_type", "authorization_code"), ("client_id", id), ("code", &code), ("code_verifier", VERIFIER)];
    let (access, refresh) = pair(&site.post("/token", &form).await);
    documents().clear();
    assert_eq!(site.post("/revoke", &[("client_id", id), ("token", &refresh)]).await.status, 200);
    assert!(lookup(&site.app, &access).unwrap().is_none());
}

#[tokio::test]
async fn success_redirect_has_no_empty_state() {
    let site = Site::new(json!({}));
    let client = implicit("demo", "https://a.example/cb").unwrap();
    let res = testing::grant(&site.app, BASE, &client, &format!("{}&state=", request("demo")), "demo");
    let location = res.headers()["location"].to_str().unwrap();
    assert!(res.status() == 302 && location.contains("iss=") && !location.contains("state"));
}

#[tokio::test]
async fn grant_links_and_consent_posts_need_the_owner() {
    let site = Site::new(json!({"auth": {"agent_owner_access": false}}));
    assert_eq!(site.get("/grant/unknown").await.status, 410);
    let who = access::authenticate(&site.app, "claude-key-0123456789-0123456789").unwrap().unwrap();
    let link = access::authorize(&site.app, &who, "project_create", &json!({})).unwrap_err().message;
    let path = link.strip_prefix(BASE).unwrap();
    assert_eq!(site.get(path).await.status, 303);
    assert_eq!(site.post(path, &[("decision", "once")]).await.status, 401);
    assert_eq!(site.post("/authorize", &[("decision", "approve")]).await.error(), "signed_out");
}

#[tokio::test]
async fn a_renamed_app_keeps_its_name() {
    let site = Site::new(json!({}));
    let token = site.exchange(&site.code(BASE), &[]).await.json();
    let access = token["access_token"].as_str().unwrap().to_string();
    let agent = |token: &str| access::authenticate(&site.app, token).unwrap().unwrap().agent;
    assert_eq!(agent(&access), "demo");
    let owner = access::owner_session("t");
    let args = json!({"old": "demo", "new": "grok-bot"});
    crate::core::pairing::call(&site.app, &owner, "agent_rename", args).await.unwrap();
    assert_eq!(agent(&access), "grok-bot", "it stays signed in");
    let fresh = site.refresh(token["refresh_token"].as_str().unwrap(), &[]).await.json();
    assert_eq!(agent(fresh["access_token"].as_str().unwrap()), "grok-bot");
    for (id, redirect, want) in [
        ("demo", "https://a.example/cb", "grok-bot"),
        ("demo", "https://claude.ai/cb", "grok-bot"),
        ("other", "https://a.example/cb", "demo"),
    ] {
        let name = crate::core::agents::name_for_client(&site.app, id, Some("Demo"), redirect).unwrap();
        assert_eq!(name, want, "{id} {redirect}");
    }
}

/// An app whose first sign-in stopped halfway keeps its name when it registers again. Others do not get it.
#[tokio::test]
async fn a_second_try_keeps_the_name() {
    let site = Site::new(json!({}));
    let add = |id: &str, name: &str, uri: &str, used: &str| {
        site.sql(&format!(
            "INSERT INTO oauth_clients VALUES ('{id}','dynamic','{name}','[\"{uri}\"]','none',NULL,NULL,1,{used})"
        ));
    };
    let name = |id: &str, name: &str, uri: &str| agents::name_for_client(&site.app, id, Some(name), uri).unwrap();
    let web = "https://hark.example/cb";
    add("one", "Hark", web, "NULL");
    assert_eq!(name("one", "Hark", web), "hark");
    site.sql("UPDATE oauth_clients SET agent='hark' WHERE id='one'");
    add("elsewhere", "Hark", "https://other.example/cb", "NULL");
    assert_ne!(name("elsewhere", "Hark", "https://other.example/cb"), "hark");
    add("two", "Hark", web, "NULL");
    assert_eq!(name("two", "Hark", web), "hark");
    assert_eq!(name("two", "Hark", web), "hark");
    site.sql("UPDATE oauth_clients SET agent='hark', used_at=2 WHERE id='two'");
    add("three", "Hark", web, "NULL");
    assert_ne!(name("three", "Hark", web), "hark", "a finished sign-in keeps its name");
    let local = "http://localhost:1/cb";
    add("four", "Tool", local, "NULL");
    assert_eq!(name("four", "Tool", local), "tool");
    site.sql("UPDATE oauth_clients SET agent='tool' WHERE id='four'");
    add("five", "Tool", local, "NULL");
    assert_ne!(name("five", "Tool", local), "tool");
}
